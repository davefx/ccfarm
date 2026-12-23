use crate::{paths, transcripts};
use anyhow::Result;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Mark meaning "this session already exists on disk", so we know whether
/// to create it (`claude -n`) or resume it (`claude --resume`).
/// A one-shot request (`ccfarm restart --fork`) to start the session next
/// time as a copy of its conversation (`--fork-session`): same history, a
/// new session id. Claude Code ties some state to the id, such as the tool
/// list a claude.ai connector gave the conversation when it first loaded
/// it, which survives restarts and reconnecting the connector.
pub fn fork_flag(dir: &Path, name: &str) -> PathBuf {
    let mut p = marker(dir, name).into_os_string();
    p.push(".fork");
    PathBuf::from(p)
}

/// The `claude` to run: the first on the PATH, else the native
/// installer's `~/.local/bin/claude`, which a PATH set up without a login
/// shell (a tmux server started over ssh) lacks. Else the bare name, so the
/// error says what is missing.
fn claude_program(path: Option<&str>, home: &std::path::Path) -> std::path::PathBuf {
    let on_path = path
        .unwrap_or_default()
        .split(':')
        .filter(|d| !d.is_empty())
        .map(|d| std::path::Path::new(d).join("claude"))
        .find(|p| p.is_file());
    let local = home.join(".local/bin/claude");
    on_path
        .or_else(|| local.is_file().then_some(local))
        .unwrap_or_else(|| std::path::PathBuf::from("claude"))
}

/// The arguments for `claude`: resume the conversation `found` (by id),
/// or by name when there is a mark of one but no transcript, or create it.
/// `fork` resumes a copy of it instead; only by id, the only sure way.
fn claude_args(found: Option<&str>, resume: bool, name: &str, model: Option<&str>, fork: bool) -> Vec<String> {
    let mut args: Vec<String> = match found {
        Some(id) if fork => vec!["--resume".into(), id.into(), "--fork-session".into()],
        Some(id) => vec!["--resume".into(), id.into()],
        None if resume => vec!["--resume".into(), name.into()],
        None => vec!["-n".into(), name.into()],
    };
    // Passed through untouched: `claude --model` takes an alias ("opus")
    // or a full id ("claude-opus-4-8"), and which names are valid is for
    // Claude Code to decide. Absent means Claude Code picks its default.
    if let Some(m) = model {
        args.push("--model".into());
        args.push(m.into());
    }
    args
}

/// Whether to start with `--resume`: the conversation was found by id, or
/// the session ran before (`marked`) and some conversation is left in its
/// folder that `--resume <name>` may still match. With none left, Claude
/// Code would open an empty picker and wait there: create it anew.
fn should_resume(found: bool, marked: bool, any_left: bool) -> bool {
    found || (marked && any_left)
}

/// Adds Claude in Chrome on or off, when the session says which.
fn with_chrome(mut args: Vec<String>, chrome: Option<bool>) -> Vec<String> {
    match chrome {
        Some(true) => args.push("--chrome".into()),
        Some(false) => args.push("--no-chrome".into()),
        None => {}
    }
    args
}

fn marker(dir: &Path, name: &str) -> PathBuf {
    let key: String = format!("{}#{}", dir.display(), name)
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    paths::state_dir().join(key)
}

/// Waits `seconds` while watching the keyboard; returns true if 'q' was
/// pressed. poll(2) is used so no thread is left blocked on stdin, which
/// would then compete with Claude for the input.
fn wait_for_key(seconds: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        let mut pfd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        let ms = remaining.as_millis().min(i32::MAX as u128) as i32;
        let r = unsafe { libc::poll(&mut pfd, 1, ms) };
        if r <= 0 {
            return false;
        }
        let mut buf = [0u8; 1];
        if std::io::stdin().read(&mut buf).unwrap_or(0) == 0 {
            return false;
        }
        if buf[0] == b'q' || buf[0] == b'Q' {
            return true;
        }
    }
}

fn shell() -> ! {
    let sh = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into());
    let err = Command::new(&sh).arg("-i").exec();
    eprintln!("Could not open the shell: {}", err);
    std::process::exit(1);
}

pub fn run(dir: &Path, name: &str, model: Option<&str>, chrome: Option<bool>) -> Result<()> {
    std::env::set_current_dir(dir)?;
    std::fs::create_dir_all(paths::state_dir()).ok();

    let link = paths::agent_link();
    if link.exists() {
        std::env::set_var("SSH_AUTH_SOCK", &link);
    }

    crate::suspend::awake(name);

    let marker = marker(dir, name);
    let cwd = std::env::current_dir().unwrap_or_else(|_| dir.to_path_buf());
    let mut failed: Vec<String> = Vec::new();
    let mut delay: u64 = 2;

    loop {
        // Resume by id when a transcript carries this exact name: `claude
        // --resume <name>` matches loosely and opens its picker as soon as
        // several conversations look alike. The bare name is only the
        // fallback when no transcript is found.
        let found = transcripts::find_session(&cwd, name, &failed);
        let any_left = transcripts::has_conversations(&transcripts::project_dir(&cwd));
        let resume = should_resume(found.is_some(), marker.exists(), any_left);
        if !resume && marker.exists() {
            println!("[ccfarm] '{}': its conversation is gone (purged); starting a new one.", name);
            let _ = std::fs::remove_file(&marker);
        }
        // A fork is asked for once: the copy carries the session's name, so
        // later starts resume it like any other.
        let flag = fork_flag(dir, name);
        let fork = found.is_some() && flag.exists();
        if fork {
            let _ = std::fs::remove_file(&flag);
            println!("[ccfarm] '{}': starting as a copy of its conversation (new session id).", name);
        }
        let args = with_chrome(claude_args(found.as_deref(), resume, name, model, fork), chrome);

        let start = Instant::now();
        // Force session persistence on every start and restart, so Remote
        // Control can always reconnect to the session ccfarm keeps alive.
        let program = claude_program(std::env::var("PATH").ok().as_deref(), &crate::paths::home());
        let rc = match Command::new(&program)
            .args(&args)
            .env("CLAUDE_CODE_FORCE_SESSION_PERSISTENCE", "1")
            .spawn()
        {
            Err(e) => {
                eprintln!("[ccfarm] could not run 'claude': {}", e);
                -1
            }
            Ok(mut child) => {
                // The mark is written as soon as the session has been alive
                // for a while, not when it ends: if the machine reboots
                // abruptly, next time it must be resumed, not recreated.
                let mut marked = marker.exists();
                loop {
                    match child.try_wait() {
                        Ok(Some(st)) => break st.code().unwrap_or(-1),
                        Ok(None) => {
                            if !marked && start.elapsed() >= Duration::from_secs(10) {
                                let _ = std::fs::write(&marker, "");
                                marked = true;
                            }
                            std::thread::sleep(Duration::from_millis(500));
                        }
                        Err(e) => {
                            eprintln!("[ccfarm] error waiting for claude: {}", e);
                            break -1;
                        }
                    }
                }
            }
        };
        let dur = start.elapsed().as_secs();

        // A --resume that fails outright: purged transcript or ambiguous
        // name. Start over instead of insisting on nothing.
        if resume && rc != 0 && dur < 15 {
            if let Some(id) = found {
                println!("[ccfarm] '{}': could not resume {}; trying the next match.", name, id);
                failed.push(id);
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            println!("[ccfarm] '{}': could not resume; a new session will be created.", name);
            let _ = std::fs::remove_file(&marker);
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }

        if dur >= 10 {
            delay = 2;
        } else {
            delay = (delay * 2).min(60); // brake against restart loops
        }

        println!();
        println!("[ccfarm] {}: exited with code {} after {}s.", name, rc, dur);
        println!("[ccfarm] Restarting in {}s — press 'q' + Enter to stay in the shell.", delay);
        if wait_for_key(delay) {
            println!("[ccfarm] Stopped. Run 'exit' to close the window.");
            shell();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_is_found_on_the_path_first_then_in_the_installers_folder() {
        let tmp = std::env::temp_dir().join(format!("ccfarm-claude-{}", std::process::id()));
        let bin = tmp.join("bin");
        let home = tmp.join("home");
        let local = home.join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(local.join("claude"), "").unwrap();
        // Not on the PATH: the native installer's folder.
        assert_eq!(claude_program(Some(bin.to_str().unwrap()), &home), local.join("claude"));
        // On the PATH: that one.
        std::fs::write(bin.join("claude"), "").unwrap();
        assert_eq!(claude_program(Some(bin.to_str().unwrap()), &home), bin.join("claude"));
        // Nowhere: the bare name, for the error to say so.
        std::fs::remove_file(local.join("claude")).unwrap();
        std::fs::remove_file(bin.join("claude")).unwrap();
        assert_eq!(claude_program(Some(bin.to_str().unwrap()), &home), std::path::PathBuf::from("claude"));
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn resumes_by_id() {
        assert_eq!(claude_args(Some("abc"), true, "laudanza", None, false), vec!["--resume", "abc"]);
    }

    #[test]
    fn a_fork_resumes_a_copy_by_id() {
        assert_eq!(claude_args(Some("abc"), true, "laudanza", None, true), vec!["--resume", "abc", "--fork-session"]);
    }

    #[test]
    fn without_an_id_there_is_no_fork() {
        assert_eq!(claude_args(None, true, "laudanza", None, true), vec!["--resume", "laudanza"]);
        assert_eq!(claude_args(None, false, "laudanza", None, true), vec!["-n", "laudanza"]);
    }

    #[test]
    fn a_name_is_resumed_only_if_some_conversation_is_left_to_resume() {
        // Found by id: resumed.
        assert!(should_resume(true, false, true));
        // Ran before, and conversations remain (maybe one without a title).
        assert!(should_resume(false, true, true));
        // Ran before, but its transcripts are gone (Claude Code purges old
        // ones): `--resume <name>` would sit in an empty picker forever.
        assert!(!should_resume(false, true, false));
        // Never ran: created.
        assert!(!should_resume(false, false, true));
    }

    #[test]
    fn chrome_is_turned_on_or_off_only_when_asked() {
        assert_eq!(with_chrome(vec!["-n".into()], Some(true)), vec!["-n", "--chrome"]);
        assert_eq!(with_chrome(vec!["-n".into()], Some(false)), vec!["-n", "--no-chrome"]);
        assert_eq!(with_chrome(vec!["-n".into()], None), vec!["-n"]);
    }

    #[test]
    fn the_model_goes_last() {
        assert_eq!(
            claude_args(Some("abc"), true, "x", Some("opus"), true),
            vec!["--resume", "abc", "--fork-session", "--model", "opus"]
        );
    }

    #[test]
    fn the_fork_request_is_its_own_file() {
        let d = Path::new("/home/u/p");
        assert_ne!(fork_flag(d, "x"), marker(d, "x"));
        assert!(fork_flag(d, "x").to_string_lossy().ends_with(".fork"));
    }
}
