//! Leftovers: things Claude Code sessions start and then forget — background
//! shells, test servers and headless browsers left running on their own,
//! docker containers of test environments. They keep eating memory (and a
//! leftover shell keeps the session looking busy). mem-watch looks for them
//! every hour and asks the session they belong to to stop the ones it no
//! longer uses; `ccfarm keep <key>` marks one that must stay up. The pure
//! parts live here; reading /proc, asking docker and sending the message
//! live in `suspend`.

use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

/// Something running for longer than this is worth asking about.
pub const STALE_SECS: u64 = 3 * 3600;
/// Not while the conversation is in use: it may well need them.
pub const QUIET_SECS: u64 = 3600;
/// The same thing is asked about again only after this long.
pub const RENOTIFY_SECS: u64 = 24 * 3600;
/// How often mem-watch looks.
pub const EVERY_SECS: u64 = 3600;
/// Suspended sessions woken per look to be asked: waking many at once would
/// cost the memory this is meant to free.
pub const MAX_WAKES: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    /// A Claude Code Bash tool shell still alive under its `claude`.
    Shell,
    /// A process detached from any session (reparented to systemd) that
    /// works in a session's folder or scratchpad.
    Process,
    /// A running docker container of a session's folder.
    Container,
}

/// Something a session left running.
#[derive(Debug, Clone, PartialEq)]
pub struct Leftover {
    pub kind: Kind,
    /// pid or container name.
    pub id: String,
    pub age_secs: u64,
    /// The command, or the container's image and folder.
    pub what: String,
    /// What it is remembered by, and what `ccfarm keep` takes.
    pub key: String,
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
    Some(one_line(&cmd))
}

/// A command line on one line, shortened to 160 characters.
pub fn one_line(cmd: &str) -> String {
    let s = cmd.split(|c: char| c.is_whitespace() || c == '\0').filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
    if s.chars().count() <= 160 {
        s
    } else {
        format!("{}…", s.chars().take(160).collect::<String>())
    }
}

/// Of the processes that matched, the outermost ones: a child of one of
/// them is part of the same thing.
pub fn outermost(matched: &[u32], parents: &HashMap<u32, u32>) -> Vec<u32> {
    matched
        .iter()
        .copied()
        .filter(|pid| parents.get(pid).map_or(true, |pp| !matched.contains(pp)))
        .collect()
}

/// The name Claude Code gives a folder in its own paths (projects,
/// scratchpads): every character other than an ASCII letter or digit
/// becomes '-'.
pub fn encode(dir: &str) -> String {
    dir.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// Which session (index into `dirs`, their folders) `paths` belong to: the
/// one whose folder, or whose Claude scratch folder under `tmp_root`
/// (`/tmp/claude-<uid>`), holds one of them, the deepest folder winning.
/// The home folder itself never owns anything: it holds everything.
pub fn owner_by_path(paths: &[&str], dirs: &[String], tmp_root: &str, home: &str) -> Option<usize> {
    let under = |path: &str, dir: &str| path == dir || path.strip_prefix(dir).map_or(false, |r| r.starts_with('/'));
    let home = home.trim_end_matches('/');
    let mut best: Option<(usize, usize)> = None; // (depth, index)
    for (i, dir) in dirs.iter().enumerate() {
        let dir = dir.trim_end_matches('/');
        if dir.is_empty() || dir == home {
            continue;
        }
        let scratch = format!("{}/{}", tmp_root.trim_end_matches('/'), encode(dir));
        if paths.iter().any(|p| under(p, dir) || under(p, &scratch)) {
            let depth = dir.len();
            if best.map_or(true, |(d, _)| depth > d) {
                best = Some((depth, i));
            }
        }
    }
    best.map(|(_, i)| i)
}

/// Which session a container belongs to by its name alone, for one with
/// no compose folder or bind mount to go by: a word of its name (4+
/// letters) that one session folder's name starts with, or the other way
/// round. None when no session, or more than one, fits.
pub fn owner_by_name(container: &str, dirs: &[String]) -> Option<usize> {
    let norm = |s: &str| s.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
    let words: Vec<String> = container
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(|w| w.trim_end_matches(|c: char| c.is_ascii_digit()).to_lowercase())
        .filter(|w| w.len() >= 4)
        .collect();
    let mut found: Vec<usize> = Vec::new();
    for (i, dir) in dirs.iter().enumerate() {
        let base = norm(dir.trim_end_matches('/').rsplit('/').next().unwrap_or(""));
        if base.len() < 4 {
            continue;
        }
        if words.iter().any(|w| base.starts_with(w.as_str()) || w.starts_with(base.as_str())) {
            found.push(i);
        }
    }
    match found.as_slice() {
        [one] => Some(*one),
        _ => None,
    }
}

/// A running container, from one line of
/// `docker inspect --format '{{.Name}}|{{.State.StartedAt}}|{{.Config.Image}}|{{index .Config.Labels "com.docker.compose.project.working_dir"}}|{{range .Mounts}}{{.Source}};{{end}}'`.
#[derive(Debug, Clone, PartialEq)]
pub struct Container {
    pub name: String,
    pub started: Option<SystemTime>,
    pub image: String,
    pub compose_dir: Option<String>,
    pub mounts: Vec<String>,
}

pub fn parse_container(line: &str) -> Option<Container> {
    let f: Vec<&str> = line.trim_end().splitn(5, '|').collect();
    if f.len() < 5 {
        return None;
    }
    let name = f[0].trim_start_matches('/').to_string();
    if name.is_empty() {
        return None;
    }
    Some(Container {
        name,
        started: crate::transcripts::parse_stamp(f[1]),
        image: f[2].to_string(),
        compose_dir: Some(f[3].to_string()).filter(|d| !d.is_empty()),
        mounts: f[4].split(';').filter(|m| !m.is_empty()).map(String::from).collect(),
    })
}

/// Whether a detached process (by its name and NUL-separated command line)
/// may be a leftover at all: terminals, tmux and ccfarm's own processes are
/// the desktop at work, not something a session forgot.
pub fn could_be_leftover(comm: &str, cmdline: &str) -> bool {
    const DESKTOP: [&str; 12] = [
        "kgx", "gnome-terminal", "ptyxis", "konsole", "xterm", "alacritty", "kitty", "wezterm", "foot", "tilix", "terminator", "tmux",
    ];
    let exe = cmdline.split('\0').next().unwrap_or("").rsplit('/').next().unwrap_or("");
    let desktop = DESKTOP.iter().any(|d| comm.starts_with(d) || exe.starts_with(d));
    let ccfarm = cmdline.split('\0').any(|a| a.rsplit('/').next() == Some("ccfarm"));
    !desktop && !ccfarm && comm != "systemd" && !comm.starts_with("(sd-")
}

/// Whether a thing (by its `key`) should be asked about at `now`: not kept,
/// and never asked before or asked more than RENOTIFY_SECS ago.
pub fn due(key: &str, now: u64, asked: &HashMap<String, u64>, kept: &HashSet<String>) -> bool {
    !kept.contains(key) && asked.get(key).map_or(true, |t| now.saturating_sub(*t) >= RENOTIFY_SECS)
}

/// Seconds as "45m", "3h05m" or "2d04h".
pub fn age(secs: u64) -> String {
    match secs {
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86400 => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
        s => format!("{}d{:02}h", s / 86400, s % 86400 / 3600),
    }
}

/// The message for a session about its leftovers.
pub fn message(items: &[Leftover]) -> String {
    let list: Vec<String> = items
        .iter()
        .map(|it| {
            let what = match it.kind {
                Kind::Shell => format!("background shell, pid {}", it.id),
                Kind::Process => format!("process, pid {}", it.id),
                Kind::Container => format!("docker container {}", it.id),
            };
            format!("- {}, running {}: {} [key: {}]", what, age(it.age_secs), it.what, it.key)
        })
        .collect();
    format!(
        "[ccfarm: automatic notice from mem-watch, not from the user; no reply needed] \
         You have left these running for hours, and they look like leftovers (test environments, \
         servers, headless browsers, wait loops):\n{}\n\
         Stop the ones you no longer use: kill <pid> (or from the shells list, ↓ to manage), \
         docker stop/rm <name>, or docker compose down in its folder. They take memory, and a \
         leftover shell makes ccfarm see you as busy. If one must stay up, run `ccfarm keep <key>` \
         and you will not be asked about it again. Beware of wait loops built on \
         `pgrep -f \"<pattern>\"`: the pattern is in the loop's own command line, so pgrep always \
         finds it and the loop never ends.",
        list.join("\n")
    )
}

/// The record of when each thing was last asked about: one "key<TAB>epoch"
/// per line. Entries old enough not to matter are dropped on save.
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

/// The keys `ccfarm keep` recorded, one per line.
pub fn parse_kept(text: &str) -> HashSet<String> {
    text.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()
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
    fn a_child_counts_as_its_parent() {
        let parents: HashMap<u32, u32> = [(10, 1), (11, 10), (20, 1)].into_iter().collect();
        assert_eq!(outermost(&[10, 11, 20], &parents), vec![10, 20]);
    }

    #[test]
    fn folders_are_encoded_like_claude_code_does() {
        assert_eq!(encode("/home/u/proyectos/dfx-plugins/wareferry"), "-home-u-proyectos-dfx-plugins-wareferry");
        assert_eq!(encode("/home/u/proyectos/davefx.com"), "-home-u-proyectos-davefx-com");
    }

    fn dirs() -> Vec<String> {
        vec![
            "/home/u/proyectos/dfx-plugins".into(),
            "/home/u/proyectos/dfx-plugins/wareferry".into(),
            "/home/u/proyectos/factutronic".into(),
            "/home/u".into(),
            "/home/u/proyectos/dfx-plugins/dfx-prayer-intentions".into(),
        ]
    }

    #[test]
    fn a_path_belongs_to_the_deepest_session_folder_holding_it() {
        let d = dirs();
        let o = |p: &str| owner_by_path(&[p], &d, "/tmp/claude-1000", "/home/u");
        assert_eq!(o("/home/u/proyectos/dfx-plugins/wareferry/sub"), Some(1));
        assert_eq!(o("/home/u/proyectos/dfx-plugins/other"), Some(0));
        assert_eq!(o("/home/u/proyectos/factutronic"), Some(2));
        assert_eq!(o("/home/u/proyectos/factutronic-old/x"), None);
    }

    #[test]
    fn the_home_session_owns_nothing() {
        assert_eq!(owner_by_path(&["/home/u/Documentos/x"], &dirs(), "/tmp/claude-1000", "/home/u"), None);
    }

    #[test]
    fn a_scratchpad_belongs_to_its_session() {
        let p = "/tmp/claude-1000/-home-u-proyectos-factutronic/abc/scratchpad/srv.pem";
        assert_eq!(owner_by_path(&[p], &dirs(), "/tmp/claude-1000", "/home/u"), Some(2));
    }

    #[test]
    fn any_of_several_paths_will_do() {
        let o = owner_by_path(&["/", "node", "/home/u/proyectos/factutronic/mock.js"], &dirs(), "/tmp/claude-1000", "/home/u");
        assert_eq!(o, Some(2));
    }

    #[test]
    fn a_container_name_points_to_its_session() {
        assert_eq!(owner_by_name("factutronic-dev-pg", &dirs()), Some(2));
        assert_eq!(owner_by_name("dfxpray-test-db", &dirs()), Some(4));
        assert_eq!(owner_by_name("buildx_buildkit_wareferry0", &dirs()), Some(1));
    }

    #[test]
    fn an_unknown_or_ambiguous_container_name_points_nowhere() {
        assert_eq!(owner_by_name("redis-cache-1", &dirs()), None);
        assert_eq!(owner_by_name("dfx-test-db", &dirs()), None);
    }

    #[test]
    fn docker_inspect_lines_are_read() {
        let c = parse_container("/cuentamo-db-1|2026-07-01T10:00:00.123456789Z|postgres:16|/home/u/proyectos/cuentamo|/home/u/proyectos/cuentamo/db;/var/lib/docker/volumes/x;").unwrap();
        assert_eq!(c.name, "cuentamo-db-1");
        assert_eq!(c.image, "postgres:16");
        assert_eq!(c.compose_dir.as_deref(), Some("/home/u/proyectos/cuentamo"));
        assert_eq!(c.mounts, vec!["/home/u/proyectos/cuentamo/db", "/var/lib/docker/volumes/x"]);
        let secs = c.started.unwrap().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(secs, 1782900000);
    }

    #[test]
    fn docker_inspect_lines_without_compose_or_mounts() {
        let c = parse_container("/factutronic-dev-pg|2026-11-29T08:00:00Z|postgres:16||").unwrap();
        assert_eq!(c.compose_dir, None);
        assert!(c.mounts.is_empty());
        assert_eq!(parse_container("garbage"), None);
    }

    #[test]
    fn a_thing_is_asked_about_once_a_day_at_most_and_never_once_kept() {
        let asked: HashMap<String, u64> = [("a".to_string(), 1_000_000)].into_iter().collect();
        let kept: HashSet<String> = ["k".to_string()].into_iter().collect();
        assert!(due("b", 1_000_000, &asked, &kept));
        assert!(!due("a", 1_000_000 + 2 * 3600, &asked, &kept));
        assert!(due("a", 1_000_000 + 25 * 3600, &asked, &kept));
        assert!(!due("k", 1_000_000, &asked, &kept));
    }

    #[test]
    fn ages_read_easily() {
        assert_eq!(age(45 * 60), "45m");
        assert_eq!(age(3 * 3600 + 5 * 60), "3h05m");
        assert_eq!(age(2 * 86400 + 4 * 3600), "2d04h");
    }

    #[test]
    fn the_message_lists_each_thing_with_its_key() {
        let m = message(&[
            Leftover { kind: Kind::Shell, id: "42".into(), age_secs: 2 * 86400, what: "npx astro preview".into(), key: "pid:42:7".into() },
            Leftover { kind: Kind::Process, id: "43".into(), age_secs: 3 * 3600, what: "node mock/server.mjs".into(), key: "pid:43:9".into() },
            Leftover { kind: Kind::Container, id: "x-db-1".into(), age_secs: 86400, what: "postgres:16".into(), key: "container:x-db-1".into() },
        ]);
        assert!(m.starts_with("[ccfarm: automatic notice"));
        assert!(m.contains("background shell, pid 42, running 2d00h: npx astro preview [key: pid:42:7]"));
        assert!(m.contains("process, pid 43, running 3h00m: node mock/server.mjs [key: pid:43:9]"));
        assert!(m.contains("docker container x-db-1, running 1d00h: postgres:16 [key: container:x-db-1]"));
        assert!(m.contains("ccfarm keep <key>"));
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

    #[test]
    fn terminals_and_ccfarm_itself_are_no_leftovers() {
        assert!(!could_be_leftover("kgx", "kgx\0-T\0ccfarm\0--\0/home/u/.local/bin/ccfarm\0view\0ccfarm\0"));
        assert!(!could_be_leftover("gnome-terminal-", "/usr/libexec/gnome-terminal-server\0"));
        assert!(!could_be_leftover("ccfarm", "/home/u/.local/bin/ccfarm\0flush\0x\0"));
        assert!(!could_be_leftover("tmux: server", "tmux\0"));
        assert!(could_be_leftover("node", "node\0mock/server.mjs\0"));
        assert!(could_be_leftover("python3", "python3\0-m\0http.server\08931\0"));
    }

    #[test]
    fn kept_keys_are_read_one_per_line() {
        let k = parse_kept("container:a\n\n  pid:1:2 \n");
        assert!(k.contains("container:a") && k.contains("pid:1:2") && k.len() == 2);
    }
}
