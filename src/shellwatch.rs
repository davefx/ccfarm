//! shell-watch: background shells that Claude Code sessions start and then
//! forget (a preview server, a headless browser, a wait loop that never
//! ends) keep eating memory and keep the session looking busy. mem-watch
//! looks for them every hour and asks the session that owns them to stop
//! the ones it no longer uses. The pure parts live here; reading /proc and
//! sending the message live in `suspend`.

use std::collections::HashMap;

/// A shell older than this is worth asking about.
pub const STALE_SECS: u64 = 3 * 3600;
/// Not while the conversation is in use: it may well need them.
pub const QUIET_SECS: u64 = 3600;
/// The same shell is asked about again only after this long.
pub const RENOTIFY_SECS: u64 = 24 * 3600;
/// How often mem-watch looks.
pub const EVERY_SECS: u64 = 3600;

/// A live background shell of a session.
#[derive(Debug, Clone, PartialEq)]
pub struct Shell {
    pub pid: u32,
    pub age_secs: u64,
    pub command: String,
}

/// The command a Claude Code Bash tool shell runs, from its NUL-separated
/// /proc cmdline, or None when the process is not such a shell (it sources
/// Claude Code's shell snapshot and then `eval`s the command).
pub fn tool_command(cmdline: &str) -> Option<String> {
    if !cmdline.contains("/shell-snapshots/") {
        return None;
    }
    let script = cmdline.split('\0').filter(|a| !a.is_empty()).last().unwrap_or(cmdline);
    let cmd = match script.find("eval '") {
        Some(i) => {
            let rest = &script[i + 6..];
            let end = rest.rfind("' && pwd -P").or_else(|| rest.rfind('\'')).unwrap_or(rest.len());
            rest[..end].replace("'\"'\"'", "'")
        }
        None => script.to_string(),
    };
    let one_line = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(shorten(&one_line, 160))
}

fn shorten(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

/// Of the processes that matched, the outermost ones: a subshell forked by
/// a tool shell carries the same command line and is the same task.
pub fn outermost(matched: &[u32], parents: &HashMap<u32, u32>) -> Vec<u32> {
    matched
        .iter()
        .copied()
        .filter(|pid| parents.get(pid).map_or(true, |pp| !matched.contains(pp)))
        .collect()
}

/// Whether a shell (by its `key`) should be asked about at `now`: never
/// asked before, or asked more than RENOTIFY_SECS ago.
pub fn due(key: &str, now: u64, asked: &HashMap<String, u64>) -> bool {
    asked.get(key).map_or(true, |t| now.saturating_sub(*t) >= RENOTIFY_SECS)
}

/// Seconds as "45m", "3h05m" or "2d04h".
pub fn age(secs: u64) -> String {
    match secs {
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86400 => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
        s => format!("{}d{:02}h", s / 86400, s % 86400 / 3600),
    }
}

/// The message for a session about its stale shells.
pub fn message(shells: &[Shell]) -> String {
    let list: Vec<String> = shells
        .iter()
        .map(|s| format!("- pid {}, running {}: {}", s.pid, age(s.age_secs), s.command))
        .collect();
    format!(
        "[ccfarm: automatic notice from mem-watch, not from the user; no reply needed] \
         These background shells of yours have been running for hours:\n{}\n\
         Stop the ones you no longer use (kill <pid>, or from the shells list, ↓ to manage): \
         they take memory and make ccfarm see you as busy. Keep any you still need. \
         Beware of wait loops built on `pgrep -f \"<pattern>\"`: the pattern is in the loop's \
         own command line, so pgrep always finds it and the loop never ends.",
        list.join("\n")
    )
}

/// The record of when each shell was last asked about: one "key<TAB>epoch"
/// per line. Entries older than a renotify period are dropped on save.
pub fn parse_asked(text: &str) -> HashMap<String, u64> {
    text.lines()
        .filter_map(|l| {
            let (k, t) = l.split_once('\t')?;
            Some((k.to_string(), t.trim().parse().ok()?))
        })
        .collect()
}

pub fn format_asked(asked: &HashMap<String, u64>, now: u64) -> String {
    let mut keys: Vec<&String> = asked.keys().collect();
    keys.sort();
    keys.into_iter()
        .filter(|k| now.saturating_sub(asked[*k]) < 2 * RENOTIFY_SECS)
        .map(|k| format!("{}\t{}\n", k, asked[k]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SNAP: &str = "/bin/bash\0-c\0source /home/u/.claude/shell-snapshots/snapshot-bash-1.sh 2>/dev/null || true && eval 'until grep -q done /tmp/x.out; do sleep 5; done' && pwd -P >| /tmp/claude-ab-cwd\0";

    #[test]
    fn extracts_the_command_of_a_tool_shell() {
        assert_eq!(tool_command(SNAP).as_deref(), Some("until grep -q done /tmp/x.out; do sleep 5; done"));
    }

    #[test]
    fn unescapes_single_quotes_in_the_command() {
        let c = "/bin/bash\0-c\0source /h/.claude/shell-snapshots/s.sh && eval 'echo '\"'\"'hi'\"'\"'' && pwd -P >| /tmp/c\0";
        assert_eq!(tool_command(c).as_deref(), Some("echo 'hi'"));
    }

    #[test]
    fn other_processes_are_not_tool_shells() {
        assert_eq!(tool_command("node\0server.js\0"), None);
        assert_eq!(tool_command("/bin/bash\0-c\0sleep 5\0"), None);
    }

    #[test]
    fn long_commands_are_shortened_on_one_line() {
        let long = format!("/bin/bash\0-c\0source /h/.claude/shell-snapshots/s.sh && eval 'echo {}\n  next' && pwd -P\0", "x".repeat(300));
        let c = tool_command(&long).unwrap();
        assert!(!c.contains('\n'));
        assert_eq!(c.chars().count(), 161);
        assert!(c.ends_with('…'));
    }

    #[test]
    fn a_subshell_counts_as_its_parent_shell() {
        let parents: HashMap<u32, u32> = [(10, 1), (11, 10), (20, 1)].into_iter().collect();
        assert_eq!(outermost(&[10, 11, 20], &parents), vec![10, 20]);
    }

    #[test]
    fn a_shell_is_asked_about_once_a_day_at_most() {
        let asked: HashMap<String, u64> = [("a".to_string(), 1_000_000)].into_iter().collect();
        assert!(due("b", 1_000_000, &asked));
        assert!(!due("a", 1_000_000 + 2 * 3600, &asked));
        assert!(due("a", 1_000_000 + 25 * 3600, &asked));
    }

    #[test]
    fn ages_read_easily() {
        assert_eq!(age(45 * 60), "45m");
        assert_eq!(age(3 * 3600 + 5 * 60), "3h05m");
        assert_eq!(age(2 * 86400 + 4 * 3600), "2d04h");
    }

    #[test]
    fn the_message_lists_each_shell_and_says_it_is_automatic() {
        let m = message(&[Shell { pid: 42, age_secs: 2 * 86400, command: "npx astro preview".into() }]);
        assert!(m.starts_with("[ccfarm: automatic notice"));
        assert!(m.contains("- pid 42, running 2d00h: npx astro preview"));
        assert!(m.contains("kill <pid>"));
    }

    #[test]
    fn the_record_round_trips_and_forgets_old_entries() {
        let now = 10_000_000;
        let asked: HashMap<String, u64> =
            [("new".to_string(), now - 3600), ("old".to_string(), now - 3 * 86400)].into_iter().collect();
        let back = parse_asked(&format_asked(&asked, now));
        assert_eq!(back.get("new"), Some(&(now - 3600)));
        assert_eq!(back.get("old"), None);
    }
}
