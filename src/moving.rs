//! `ccfarm move`: a suspended session changes host. Its folder and its
//! conversation are copied over with rsync, the copy left behind is
//! marked, the placement is updated on every host, and the session is set
//! up on the new host as it was here (awake or suspended).

use std::path::Path;

/// Left in the old copy of a moved session's folder.
pub const MOVED_MARK: &str = ".ccfarm-moved";

/// rsync of a folder onto the same path on another host. The old copy is
/// the truth: what the destination has and the source lacks goes
/// (`--delete`), except the mark of a move, which never travels.
pub fn rsync_argv(src: &Path, address: &str) -> Vec<String> {
    let s = format!("{}/", src.display().to_string().trim_end_matches('/'));
    vec![
        "rsync".into(),
        "-a".into(),
        "--delete".into(),
        // Paths go to the remote side as they are, spaces included.
        "--protect-args".into(),
        format!("--exclude=/{}", MOVED_MARK),
        "-e".into(),
        "ssh -o BatchMode=yes".into(),
        s.clone(),
        format!("{}:{}", address, s),
    ]
}

/// Whether `text` names the folder `dir` itself or something inside it,
/// and not merely a folder whose name starts the same.
fn names(text: &str, dir: &str) -> bool {
    text.match_indices(dir).any(|(i, _)| {
        text[i + dir.len()..].chars().next().map_or(true, |c| !(c.is_alphanumeric() || c == '-' || c == '_' || c == '.'))
    })
}

/// What outside the session's folder names it and stays behind on the
/// old host: crontab lines, systemd user units and Claude scheduled
/// tasks. `units` and `tasks` are (name, text) pairs.
pub fn ties(dir: &Path, home: &Path, crontab: &str, units: &[(String, String)], tasks: &[(String, String)]) -> Vec<String> {
    let full = dir.display().to_string();
    let short = dir.strip_prefix(home).ok().map(|r| format!("~/{}", r.display()));
    let hit = |t: &str| names(t, &full) || short.as_deref().map_or(false, |s| names(t, s));
    let mut out: Vec<String> = crontab
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#') && hit(l))
        .map(|l| format!("crontab: {}", l))
        .collect();
    out.extend(units.iter().filter(|(_, t)| hit(t)).map(|(n, _)| format!("systemd user unit: {}", n)));
    out.extend(tasks.iter().filter(|(_, t)| hit(t)).map(|(n, _)| format!("Claude scheduled task: {}", n)));
    out
}

/// The other sessions working in the same folder. Moving one alone would
/// leave each host with its own copy, drifting apart.
pub fn sharing(name: &str, dir: &Path, all: &[(String, std::path::PathBuf)]) -> Vec<String> {
    all.iter().filter(|(n, d)| n != name && d == dir).map(|(n, _)| n.clone()).collect()
}

/// Sessions that share a folder with one being moved but are not being
/// moved themselves.
pub fn left_behind(moving: &[String], all: &[(String, std::path::PathBuf)]) -> Vec<String> {
    let mut out = Vec::new();
    for n in moving {
        let Some((_, dir)) = all.iter().find(|(x, _)| x == n) else { continue };
        for s in sharing(n, dir, all) {
            if !moving.contains(&s) && !out.contains(&s) {
                out.push(s);
            }
        }
    }
    out
}

/// The folders being moved, each once with its sessions, in the order
/// first named.
pub fn folders(moving: &[String], all: &[(String, std::path::PathBuf)]) -> Vec<(std::path::PathBuf, Vec<String>)> {
    let mut out: Vec<(std::path::PathBuf, Vec<String>)> = Vec::new();
    for n in moving {
        let Some((_, dir)) = all.iter().find(|(x, _)| x == n) else { continue };
        match out.iter_mut().find(|(d, _)| d == dir) {
            Some((_, v)) => v.push(n.clone()),
            None => out.push((dir.clone(), vec![n.clone()])),
        }
    }
    out
}

/// The text of the mark left in the old copy.
pub fn moved_note(host: &str, when: &str) -> String {
    format!(
        "This session moved to the host \"{}\" on {}.\nThis folder is the copy left behind: work on that host, not here.\n",
        host, when
    )
}

/// `~/.claude.json` after taking `entry` (a project's settings from the
/// old host) for `dir`: the folder is trusted, so the session does not
/// stop on the trust question; settings already there are kept, the old
/// host's fill the gaps.
pub fn adopt_project(claude_json: &str, dir: &str, entry: Option<&serde_json::Value>) -> anyhow::Result<String> {
    use serde_json::{Map, Value};
    let mut root: Value = if claude_json.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str(claude_json).map_err(|e| anyhow::anyhow!("~/.claude.json is not valid JSON: {}", e))?
    };
    let Some(obj) = root.as_object_mut() else { anyhow::bail!("~/.claude.json is not a JSON object") };
    let projects = obj.entry("projects").or_insert_with(|| Value::Object(Map::new()));
    let Some(projects) = projects.as_object_mut() else { anyhow::bail!("\"projects\" in ~/.claude.json is not an object") };
    let p = projects.entry(dir.to_string()).or_insert_with(|| Value::Object(Map::new()));
    let Some(p) = p.as_object_mut() else { anyhow::bail!("the entry of {} in ~/.claude.json is not an object", dir) };
    if let Some(Value::Object(e)) = entry {
        for (k, v) in e {
            p.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    p.insert("hasTrustDialogAccepted".into(), Value::Bool(true));
    Ok(serde_json::to_string_pretty(&root)?)
}

/// A project's entry in `~/.claude.json`, if it has one.
pub fn project_entry(claude_json: &str, dir: &str) -> Option<serde_json::Value> {
    let root: serde_json::Value = serde_json::from_str(claude_json).ok()?;
    root.get("projects")?.get(dir).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sessions_sharing_a_folder_move_together_or_not_at_all() {
        let all = vec![
            ("A".to_string(), std::path::PathBuf::from("/p/a")),
            ("A2".to_string(), std::path::PathBuf::from("/p/a")),
            ("B".to_string(), std::path::PathBuf::from("/p/b")),
        ];
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(left_behind(&names(&["A", "A2"]), &all).is_empty());
        assert!(left_behind(&names(&["B"]), &all).is_empty());
        assert_eq!(left_behind(&names(&["A", "B"]), &all), ["A2"]);
        // Folders, each once, in the order first named.
        assert_eq!(
            folders(&names(&["B", "A2", "A"]), &all),
            vec![
                (std::path::PathBuf::from("/p/b"), names(&["B"])),
                (std::path::PathBuf::from("/p/a"), names(&["A2", "A"])),
            ]
        );
    }

    #[test]
    fn sessions_sharing_the_folder_are_found() {
        let all = vec![
            ("Ledger".to_string(), std::path::PathBuf::from("/p/ledger")),
            ("Ledger + Docs".to_string(), std::path::PathBuf::from("/p/ledger")),
            ("Docs".to_string(), std::path::PathBuf::from("/p/docs")),
        ];
        assert_eq!(sharing("Ledger", Path::new("/p/ledger"), &all), ["Ledger + Docs"]);
        assert!(sharing("Docs", Path::new("/p/docs"), &all).is_empty());
    }

    #[test]
    fn rsync_copies_the_folder_onto_the_same_path_minus_the_mark() {
        let a = rsync_argv(Path::new("/home/u/projects/app"), "192.0.2.11");
        assert_eq!(a[0], "rsync");
        assert!(a.contains(&"-a".to_string()));
        assert!(a.contains(&"--delete".to_string()));
        assert!(a.contains(&format!("--exclude=/{}", MOVED_MARK)));
        // The trailing slashes copy the contents onto the same folder.
        assert_eq!(&a[a.len() - 2..], ["/home/u/projects/app/", "192.0.2.11:/home/u/projects/app/"]);
    }

    #[test]
    fn paths_with_spaces_reach_the_other_side_whole() {
        let a = rsync_argv(Path::new("/home/u/my app"), "h");
        assert!(a.contains(&"--protect-args".to_string()));
        assert_eq!(a.last().unwrap(), "h:/home/u/my app/");
    }

    #[test]
    fn ties_outside_the_folder_are_found() {
        let dir = Path::new("/home/u/projects/app");
        let cron = "# comment /home/u/projects/app\n0 5 * * * /home/u/projects/app/backup.sh\n0 6 * * * /home/u/projects/application/x\n";
        let units = vec![
            ("app-news.service".to_string(), "[Service]\nWorkingDirectory=/home/u/projects/app\n".to_string()),
            ("other.service".to_string(), "ExecStart=/usr/bin/true\n".to_string()),
        ];
        let tasks = vec![("app-check".to_string(), "Run in ~/projects/app every day".to_string())];
        let t = ties(dir, Path::new("/home/u"), cron, &units, &tasks);
        assert_eq!(
            t,
            [
                "crontab: 0 5 * * * /home/u/projects/app/backup.sh",
                "systemd user unit: app-news.service",
                "Claude scheduled task: app-check",
            ]
        );
    }

    #[test]
    fn the_mark_says_where_the_session_went() {
        let n = moved_note("beta", "2026-12-09 15:00");
        assert!(n.contains("beta"));
        assert!(n.contains("2026-12-09 15:00"));
    }

    #[test]
    fn the_new_host_trusts_the_folder_and_keeps_its_own_settings() {
        let here = json!({"projects": {"/p": {"hasTrustDialogAccepted": true, "allowedTools": ["Bash"], "disabledMcpServers": ["x"]}}});
        let there = json!({"numStartups": 3, "projects": {"/p": {"allowedTools": ["Read"]}, "/q": {}}});
        let entry = project_entry(&here.to_string(), "/p");
        let out: serde_json::Value = serde_json::from_str(&adopt_project(&there.to_string(), "/p", entry.as_ref()).unwrap()).unwrap();
        assert_eq!(out["numStartups"], 3);
        assert_eq!(out["projects"]["/p"]["hasTrustDialogAccepted"], true);
        assert_eq!(out["projects"]["/p"]["allowedTools"], json!(["Read"]));
        assert_eq!(out["projects"]["/p"]["disabledMcpServers"], json!(["x"]));
        assert!(out["projects"]["/q"].is_object());
    }

    #[test]
    fn a_host_that_never_ran_claude_gets_a_file_that_trusts_the_folder() {
        let out: serde_json::Value = serde_json::from_str(&adopt_project("", "/p", None).unwrap()).unwrap();
        assert_eq!(out["projects"]["/p"]["hasTrustDialogAccepted"], true);
    }

    #[test]
    fn a_broken_file_is_not_overwritten() {
        assert!(adopt_project("{not json", "/p", None).is_err());
    }
}
