use crate::{paths, tmux};
use std::process::{Command, Stdio};

#[derive(PartialEq, Debug, Clone, Copy)]
pub enum Mode {
    Tmux,
    Gui,
}

/// An incoming SSH connection never opens graphical windows, even if there
/// is a DISPLAY through X11 forwarding.
pub fn mode() -> Mode {
    match std::env::var("CCFARM_UI").as_deref() {
        Ok("gui") => return Mode::Gui,
        Ok("tmux") => return Mode::Tmux,
        _ => {}
    }
    let ssh = std::env::var("SSH_CONNECTION").is_ok() || std::env::var("SSH_TTY").is_ok();
    let graphical =
        std::env::var("DISPLAY").is_ok() || std::env::var("WAYLAND_DISPLAY").is_ok();
    if ssh || !graphical {
        Mode::Tmux
    } else {
        Mode::Gui
    }
}

/// A desktop to open tabs on, whoever asks: a session woken up from an
/// SSH connection (or by mem-watch) gets its tab back all the same.
pub fn desktop() -> bool {
    std::env::var("DISPLAY").is_ok() || std::env::var("WAYLAND_DISPLAY").is_ok()
}

/// The variables a process needs to open windows on the user's desktop,
/// from `systemctl --user show-environment`: GNOME and other desktops
/// import them into the user manager when the graphical session starts.
/// Nothing when no graphical session is up.
pub fn desktop_vars(env: &str) -> Vec<(String, String)> {
    const WANTED: [&str; 4] = ["WAYLAND_DISPLAY", "DISPLAY", "DBUS_SESSION_BUS_ADDRESS", "XDG_CURRENT_DESKTOP"];
    let vars: Vec<(String, String)> = env
        .lines()
        .filter_map(|l| l.split_once('='))
        .filter(|(k, _)| WANTED.contains(k))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    if vars.iter().any(|(k, _)| k == "WAYLAND_DISPLAY" || k == "DISPLAY") {
        vars
    } else {
        Vec::new()
    }
}

/// A process started without the desktop's variables (over ssh, or by a
/// tmux server started from ssh) takes them from the user manager, so a
/// session woken up there still gets its tab on that host's desktop.
pub fn borrow_desktop_env() {
    if desktop() {
        return;
    }
    let Ok(out) = Command::new("systemctl").args(["--user", "show-environment"]).output() else { return };
    for (k, v) in desktop_vars(&String::from_utf8_lossy(&out.stdout)) {
        if std::env::var_os(&k).is_none() {
            std::env::set_var(k, v);
        }
    }
}

fn exists(prog: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {}", prog)])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Supported terminal emulators, in order of preference.
pub const TERMINALS: [&str; 6] = ["kgx", "ptyxis", "gnome-terminal", "konsole", "xfce4-terminal", "kitty"];

/// Ptyxis: the first tab opens a window of its own, the rest join the
/// active one, which by then is that window.
fn ptyxis_args(first: bool, title: &str, exe: &str, window: &str) -> Vec<String> {
    let mode = if first { "--new-window" } else { "--tab" };
    [mode, "-T", title, "--", exe, "view", window].iter().map(|s| s.to_string()).collect()
}

pub fn detect_terminal() -> Option<String> {
    let mut cands: Vec<String> = Vec::new();
    if let Ok(t) = std::env::var("CCFARM_TERM") {
        cands.push(t);
    }
    for t in TERMINALS {
        cands.push(t.to_string());
    }
    cands.into_iter().find(|t| exists(t))
}

fn running(prog: &str) -> bool {
    Command::new("pgrep")
        .args(["-x", "-u", &unsafe { libc::getuid() }.to_string(), prog])
        .stdout(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Clicks the close button of the GNOME Console tabs titled `title`,
/// through AT-SPI (python3-gi). kgx keeps a tab open, showing "process
/// exited", when its command ends, and has no option or command to close
/// one. The tabs are found while their title is still the session's name:
/// once the process exits kgx renames them "Tab N". The script then waits
/// for a line on stdin, sent once the tab's `ccfarm view` has quit (on a
/// live tab kgx would ask for confirmation), and clicks.
const CLOSE_TAB: &str = r#"
import sys, time, gi
gi.require_version('Atspi', '2.0')
from gi.repository import Atspi
def find(o, role, name=None):
    out = []
    def walk(o):
        try:
            r, n = o.get_role_name(), o.get_name()
        except Exception:
            return
        if r == role and (name is None or n == name):
            out.append(o)
            return
        for i in range(o.get_child_count()):
            c = o.get_child_at_index(i)
            if c:
                walk(c)
    walk(o)
    return out
def tabs():
    out = []
    d = Atspi.get_desktop(0)
    for i in range(d.get_child_count()):
        app = d.get_child_at_index(i)
        if app and app.get_name() == 'kgx':
            out += find(app, 'page tab')
    return out
before = tabs()
mine = [i for i, t in enumerate(before) if t.get_name() == sys.argv[1]]
print(len(mine), flush=True)
# kgx replaces a tab's accessible when it renames it, so it is found
# again by position, provided no other tab came or went meanwhile.
if mine and sys.stdin.readline():
    after = tabs()
    if len(after) == len(before):
        for i in mine:
            for b in find(after[i], 'button'):
                a = b.get_action_iface()
                if a:
                    a.do_action(0)
                    break
    # kgx may still list the view's tmux client as running, long after it
    # quit, and ask before closing: confirm, but only a dialog whose
    # processes are all that very client.
    want = '=view-' + sys.argv[2]
    deadline = time.time() + 3
    while time.time() < deadline:
        done = False
        d = Atspi.get_desktop(0)
        for i in range(d.get_child_count()):
            app = d.get_child_at_index(i)
            if not (app and app.get_name() == 'kgx'):
                continue
            for al in find(app, 'alert'):
                items = [x.get_name().split() for x in find(al, 'list item')]
                if items and all(want in it for it in items):
                    buttons = find(al, 'button')
                    a = buttons[-1].get_action_iface() if buttons else None
                    if a:
                        a.do_action(0)
                        done = True
        if done:
            break
        time.sleep(0.2)
"#;

/// The accessibility bus address in what `gdbus call ... org.a11y.Bus.GetAddress`
/// prints: `('unix:path=...',)`.
fn a11y_address(gdbus_out: &str) -> Option<String> {
    let rest = gdbus_out.trim().strip_prefix("('")?;
    let end = rest.find('\'')?;
    Some(rest[..end].to_string()).filter(|a| !a.is_empty())
}

/// Where the accessibility bus is, asked of the session bus. Started from
/// tmux or a service, AT-SPI may fail to find it on its own and abort, and
/// the tab would be left open showing "process exited".
fn a11y_bus() -> Option<String> {
    if let Ok(a) = std::env::var("AT_SPI_BUS_ADDRESS") {
        return Some(a);
    }
    let out = Command::new("gdbus")
        .args(["call", "--session", "--dest", "org.a11y.Bus", "--object-path", "/org/a11y/bus", "--method", "org.a11y.Bus.GetAddress"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    a11y_address(&String::from_utf8_lossy(&out.stdout))
}

/// Closes the tab that shows `window`: kills its view session, which makes
/// `ccfarm view` quit, and with GNOME Console also closes the tab it
/// leaves behind.
pub fn close_view(title: &str, window: &str) {
    let kill = || {
        tmux::kill_session(&format!("view-{}", window));
    };
    if !desktop() || detect_terminal().as_deref() != Some("kgx") || !running("kgx") {
        return kill();
    }
    use std::io::{BufRead, Write};
    let mut cmd = Command::new("timeout");
    cmd.args(["20", "python3", "-I", "-c", CLOSE_TAB, title, window]);
    if let Some(a) = a11y_bus() {
        cmd.env("AT_SPI_BUS_ADDRESS", a);
    }
    let child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return kill() };
    let mut line = String::new();
    if let Some(out) = child.stdout.take() {
        let _ = std::io::BufReader::new(out).read_line(&mut line);
    }
    kill();
    if line.trim().parse::<u32>().unwrap_or(0) > 0 {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while view_running(window) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(b"go\n");
        }
    }
    drop(child.stdin.take());
    let _ = child.wait();
}

/// Some `ccfarm view <window>`, or its tmux client, is still running.
fn view_running(window: &str) -> bool {
    let Ok(dir) = std::fs::read_dir("/proc") else { return false };
    dir.flatten().any(|e| {
        let cmd = std::fs::read(e.path().join("cmdline")).unwrap_or_default();
        let args: Vec<&[u8]> = cmd.split(|b| *b == 0).filter(|a| !a.is_empty()).collect();
        let client = format!("=view-{}", window);
        (args.len() >= 3 && args[args.len() - 2] == b"view" && args[args.len() - 1] == window.as_bytes())
            || (args.contains(&&b"attach"[..]) && args.last() == Some(&client.as_bytes()))
    })
}

fn launch(cmd: &mut Command) {
    let _ = cmd.stdout(Stdio::null()).stderr(Stdio::null()).spawn();
}

/// A tab to open. `title` is what the user sees on the tab — the human
/// session name, spaces and international characters intact. `window` is the
/// sanitized tmux window the tab is a view onto, and the identifier the
/// `view` subcommand needs; it must stay ASCII.
pub struct Tab {
    pub title: String,
    pub window: String,
}

/// Single-quote a token for a POSIX shell, so gnome-terminal's `-e` (which
/// parses its argument with g_shell_parse_argv) receives it as one word.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn sh_join(parts: &[&str]) -> String {
    parts.iter().map(|p| sh_quote(p)).collect::<Vec<_>>().join(" ")
}

/// Opens one tab per session. Each tab is only a VIEW onto its tmux
/// window: closing it kills nothing, and the work stays reachable over
/// SSH from anywhere else.
pub fn open_tabs(term: &str, tabs: &[Tab]) {
    let exe = paths::self_exe();
    let exe = exe.to_string_lossy().to_string();

    // Skip sessions that already have a tab open, so re-running `up` does not
    // pile up duplicates.
    let pending: Vec<&Tab> = tabs
        .iter()
        .filter(|t| {
            let open = tmux::has_clients(&format!("view-{}", t.window));
            if open {
                eprintln!("Session '{}' already has a tab open.", t.title);
            }
            !open
        })
        .collect();
    if pending.is_empty() {
        return;
    }

    // gnome-terminal is a single-instance app: a separate `--tab` invocation
    // lands the tab in whichever window has focus — usually the one ccfarm was
    // launched from, not the new window the first tab created. Building the
    // whole window in ONE invocation (one `--window` group followed by N
    // `--tab` groups) puts every tab in that new window, deterministically and
    // with no focus race, so the 400 ms pause below is not needed here either.
    if term == "gnome-terminal" {
        let mut c = Command::new("gnome-terminal");
        for (i, t) in pending.iter().enumerate() {
            // gnome-terminal 3.x cannot chain several `-- COMMAND` groups in
            // one invocation: the first `--` swallows the rest of the command
            // line, so only one tab is created and it runs garbage. A
            // multi-tab window must give each tab its command through `-e`.
            // `-e` is deprecated (the notice goes to stderr, which launch()
            // discards) but it is the only per-tab command option that works.
            c.arg(if i == 0 { "--window" } else { "--tab" })
                .arg(format!("--title={}", t.title))
                .arg("-e")
                .arg(sh_join(&[exe.as_str(), "view", t.window.as_str()]));
        }
        launch(&mut c);
        return;
    }

    // With kgx already open, even the first tab joins its window.
    let mut first = !(term == "kgx" && running("kgx"));
    for t in &pending {
        let w = t.window.as_str();
        let title = t.title.as_str();
        match term {
            // GNOME Console: the first call opens a new window and `--tab`
            // adds to the focused one, which by then is that new window.
            "kgx" => {
                let mut c = Command::new("kgx");
                if !first {
                    c.arg("--tab");
                }
                c.args(["-T", title, "--", &exe, "view", w]);
                launch(&mut c);
                if first {
                    // Let the new window appear and take focus.
                    std::thread::sleep(std::time::Duration::from_millis(1000));
                }
            }
            "ptyxis" => {
                let mut c = Command::new("ptyxis");
                c.args(ptyxis_args(first && !running("ptyxis"), title, &exe, w));
                launch(&mut c);
                if first {
                    std::thread::sleep(std::time::Duration::from_millis(1000));
                }
            }
            "konsole" => {
                let mut c = Command::new("konsole");
                if !first {
                    c.arg("--new-tab");
                }
                c.args(["-p", &format!("tabtitle={}", title), "-e", &exe, "view", w]);
                launch(&mut c);
            }
            "xfce4-terminal" => {
                let mut c = Command::new("xfce4-terminal");
                if !first {
                    c.arg("--tab");
                }
                c.args(["-T", title, "-x", &exe, "view", w]);
                launch(&mut c);
            }
            "kitty" => {
                if first {
                    let mut c = Command::new("kitty");
                    c.args(["--title", title, &exe, "view", w]);
                    launch(&mut c);
                } else {
                    let remote = Command::new("kitty")
                        .args(["@", "launch", "--type=tab", "--tab-title", title, &exe, "view", w])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false);
                    if !remote {
                        let mut c = Command::new("kitty");
                        c.args(["--title", title, &exe, "view", w]);
                        launch(&mut c);
                    }
                }
            }
            other => {
                eprintln!("Emulator '{}' is not supported; use CCFARM_UI=tmux.", other);
                return;
            }
        }
        first = false;
        // kgx/konsole/xfce4 add the tab to the most recently focused window;
        // the pause reduces the races.
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
}

#[cfg(test)]
mod desktop_env_tests {
    use super::*;

    #[test]
    fn the_graphical_session_variables_are_taken_from_the_user_manager() {
        let text = "HOME=/home/u\nWAYLAND_DISPLAY=wayland-0\nDISPLAY=:0\nDBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus\nXDG_CURRENT_DESKTOP=ubuntu:GNOME\nLANG=es_ES.UTF-8\n";
        assert_eq!(
            desktop_vars(text),
            [
                ("WAYLAND_DISPLAY".to_string(), "wayland-0".to_string()),
                ("DISPLAY".to_string(), ":0".to_string()),
                ("DBUS_SESSION_BUS_ADDRESS".to_string(), "unix:path=/run/user/1000/bus".to_string()),
                ("XDG_CURRENT_DESKTOP".to_string(), "ubuntu:GNOME".to_string()),
            ]
        );
    }

    #[test]
    fn no_graphical_session_means_nothing_to_borrow() {
        assert!(desktop_vars("HOME=/home/u\nDBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus\n").is_empty());
    }
}

#[cfg(test)]
mod ptyxis_tests {
    use super::*;

    #[test]
    fn ptyxis_opens_a_window_first_then_tabs_in_it() {
        assert_eq!(
            ptyxis_args(true, "Emaús", "/bin/ccfarm", "Ema_s"),
            ["--new-window", "-T", "Emaús", "--", "/bin/ccfarm", "view", "Ema_s"]
        );
        assert_eq!(
            ptyxis_args(false, "x", "/bin/ccfarm", "x"),
            ["--tab", "-T", "x", "--", "/bin/ccfarm", "view", "x"]
        );
    }

    #[test]
    fn ptyxis_is_a_known_terminal() {
        assert!(TERMINALS.contains(&"ptyxis"));
    }
}

#[cfg(test)]
mod a11y_tests {
    use super::*;

    #[test]
    fn the_accessibility_bus_address_is_read_from_gdbus() {
        let out = "('unix:path=/run/user/1000/at-spi/bus,guid=55f1',)\n";
        assert_eq!(a11y_address(out).as_deref(), Some("unix:path=/run/user/1000/at-spi/bus,guid=55f1"));
        assert_eq!(a11y_address(""), None);
        assert_eq!(a11y_address("Error: GDBus.Error:org.freedesktop.DBus.Error.ServiceUnknown"), None);
    }
}
