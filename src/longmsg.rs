//! Long messages travel as a file. A message over `THRESHOLD` characters,
//! or with line breaks, is saved whole in a text file on the receiving
//! host, and the session gets one line pointing at it: typing a huge text
//! into Claude Code is the fragile part of a delivery, and typing turns
//! line breaks into spaces, which ruins lists, code and tables.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// Longer than this (in characters), a message goes as a file.
pub const THRESHOLD: usize = 2000;
/// Message files older than this are removed.
pub const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);

pub fn dir() -> PathBuf {
    crate::paths::state_dir().join("messages")
}

/// Whether `text` should travel as a file.
pub fn needs_file(text: &str) -> bool {
    text.chars().count() > THRESHOLD || text.contains('\n')
}

/// A short fingerprint of `text`, the same however its whitespace was
/// typed: the pointer line carries it, so a reply to the message can still
/// be matched to it (FNV-1a, 64 bits; stable across builds and hosts).
pub fn key(text: &str) -> String {
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut h: u64 = 0xcbf29ce484222325;
    for b in words.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", h)
}

/// Saves `text` in `dir`, readable only by its owner; returns the file.
pub fn store(dir: &Path, text: &str, now_nanos: u128) -> std::io::Result<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("{}-{}.txt", now_nanos, key(text)));
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
    f.write_all(text.as_bytes())?;
    Ok(path)
}

/// The line typed into the session instead of the message. `from_user`:
/// the message is the user's own words (relayed with --as-user).
pub fn pointer(path: &Path, text: &str, from_user: bool) -> String {
    let n = text.chars().count();
    if from_user {
        format!(
            "[ccfarm: your user's message is long ({} characters, ref {}), so it was saved whole in a file. Read all of it and take it as typed by your user: {}]",
            n,
            key(text),
            path.display()
        )
    } else {
        format!(
            "[ccfarm: the message is long ({} characters, ref {}), so it was saved whole in a file. Read all of it before answering: {}]",
            n,
            key(text),
            path.display()
        )
    }
}

/// Removes the message files in `dir` older than `keep`.
pub fn purge(dir: &Path, keep: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map_or(false, |age| age > keep);
        if old && e.path().extension().map_or(false, |x| x == "txt") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ccfarm-longmsg-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn long_or_multiline_messages_go_as_a_file() {
        assert!(!needs_file("corto"));
        assert!(!needs_file(&"x".repeat(THRESHOLD)));
        assert!(needs_file(&"x".repeat(THRESHOLD + 1)));
        assert!(needs_file(&"ñ".repeat(THRESHOLD + 1)), "characters, not bytes");
        assert!(!needs_file(&"ñ".repeat(THRESHOLD)), "characters, not bytes");
        assert!(needs_file("uno\ndos"));
    }

    #[test]
    fn the_key_ignores_how_whitespace_was_typed() {
        assert_eq!(key("uno\ndos  tres"), key("uno dos tres"));
        assert_ne!(key("uno dos tres"), key("uno dos cuatro"));
        assert_eq!(key("x").len(), 16);
    }

    #[test]
    fn the_file_holds_the_whole_message_with_its_line_breaks_and_only_its_owner_reads_it() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("store");
        let text = "Primera línea\n\n- punto uno\n- punto dos\n".to_string() + &"z".repeat(5000);
        let p = store(&d, &text, 42).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        let line = pointer(&p, &text, false);
        assert!(line.contains(&p.display().to_string()), "{}", line);
        assert!(line.contains(&key(&text)), "{}", line);
        assert!(line.contains(&format!("{} characters", text.chars().count())), "{}", line);
        assert!(!line.contains('\n'));
        assert!(pointer(&p, &text, true).contains("your user"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn old_message_files_are_purged_and_recent_ones_kept() {
        let d = tmp("purge");
        let old = store(&d, "viejo", 1).unwrap();
        let new = store(&d, "nuevo", 2).unwrap();
        let other = d.join("notes.md");
        std::fs::write(&other, "no es un mensaje").unwrap();
        let past = std::time::SystemTime::now() - Duration::from_secs(8 * 24 * 3600);
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(past).unwrap();
        std::fs::File::options().write(true).open(&other).unwrap().set_modified(past).unwrap();
        purge(&d, KEEP);
        assert!(!old.exists());
        assert!(new.exists());
        assert!(other.exists(), "only message files are removed");
        let _ = std::fs::remove_dir_all(&d);
    }
}
