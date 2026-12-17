use crate::{paths, tmux};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// Claude Code messages that signal a failure recoverable with
/// /remote-control.
const FAILURE: &[&str] = &[
    "run /remote-control to reconnect",
    "could not reach the remote control server",
    "previous session is unavailable",
    "couldn't reconnect to your remote control session",
    "could not verify the signed-in account",
];

/// Cases where reconnecting would STEAL the session from another device.
/// The documentation is explicit: it must only be done on purpose.
const SKIP: &[&str] = &[
    "took over",
    "taken over",
    "ended or archived",
    "can't find the session",
    "cannot find the session",
    "remote control not started here",
];

/// The command, as Claude Code echoes it in the conversation once typed.
const ECHO: &str = "❯ /remote-control";

fn contains_any(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| text.contains(n))
}

/// What a pane needs.
#[derive(Debug)]
pub enum Step {
    Nothing,
    /// Disconnected, but Claude Code is mid-turn or waiting for an answer:
    /// typing now would land in the middle of it.
    Busy,
    TakenOver,
    Reconnect,
    /// The /remote-control menu is open; while it is, nothing can be typed
    /// in (queued messages included).
    MenuOpen,
}

/// The /remote-control menu is on screen: its key hints are the last line,
/// with its "Disconnect this session" entry just above. The same words
/// quoted higher up in a conversation do not count.
fn menu_open(screen: &str) -> bool {
    let lines: Vec<&str> = screen.lines().filter(|l| !l.trim().is_empty()).rev().take(12).collect();
    lines.first().map_or(false, |l| l.to_lowercase().contains("esc to close"))
        && lines.iter().any(|l| l.trim().trim_start_matches('❯').trim() == "Disconnect this session")
}

/// Claude Code is mid-turn or waits for an answer on screen.
fn busy_on_screen(screen: &str) -> bool {
    crate::stuck::awaiting(screen).is_some()
        || screen.lines().filter(|l| !l.trim().is_empty()).rev().take(6).any(|l| l.contains("esc to interrupt"))
}

/// Decides what the pane needs from its screen and, when known, whether its
/// session file says Remote Control is on. Only what came after the last
/// /remote-control typed counts: an old disconnect still on screen above
/// it was already answered, and retyping the command would open the menu
/// on a session that is connected.
fn step(screen: &str, active: Option<bool>) -> Step {
    if menu_open(screen) {
        return Step::MenuOpen;
    }
    if active == Some(true) {
        return Step::Nothing;
    }
    // Claude Code's own status lines start with '∷' and the command it
    // echoes with '❯' at the margin; the same words quoted in a reply or a
    // tool's output do not count.
    let lines: Vec<&str> = screen.lines().collect();
    let after = lines.iter().rposition(|l| l.trim_end() == ECHO).map_or(0, |i| i + 1);
    let tail = lines[after..]
        .iter()
        .filter(|l| l.trim_start().starts_with('∷'))
        .map(|l| l.to_lowercase())
        .collect::<Vec<_>>()
        .join("\n");
    if !contains_any(&tail, FAILURE) {
        return Step::Nothing;
    }
    if contains_any(&tail, SKIP) {
        return Step::TakenOver;
    }
    if busy_on_screen(screen) {
        return Step::Busy;
    }
    Step::Reconnect
}

/// Whether a Claude Code session file (~/.claude/sessions/<pid>.json) says
/// Remote Control is on: it carries the bridge session only while it is.
fn bridge_active(json: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(json)
        .ok()
        .and_then(|v| v.get("bridgeSessionId")?.as_str().map(|s| !s.is_empty()))
        .unwrap_or(false)
}

/// Remote Control state of the Claude Code running under `pid`, from its
/// session file; None when there is no such file to go by.
fn rc_active(pid: u32, parents: &HashMap<u32, u32>) -> Option<bool> {
    let dir = paths::home().join(".claude/sessions");
    let mut stack = vec![pid];
    while let Some(p) = stack.pop() {
        if let Ok(json) = std::fs::read_to_string(dir.join(format!("{}.json", p))) {
            return Some(bridge_active(&json));
        }
        stack.extend(parents.iter().filter(|(_, pp)| **pp == p).map(|(c, _)| *c));
    }
    None
}

/// After typing /remote-control, checks the pane ends up as it should: no
/// menu left open, and Remote Control on. Says how it went.
fn verify(window: &str, pid: u32) -> String {
    std::thread::sleep(Duration::from_secs(10));
    let mut closed = false;
    if tmux::capture_pane(window, 0).map_or(false, |s| menu_open(&s)) {
        tmux::send_escape(window);
        closed = true;
        std::thread::sleep(Duration::from_secs(2));
    }
    let still_menu = tmux::capture_pane(window, 0).map_or(false, |s| menu_open(&s));
    let state = match rc_active(pid, &crate::suspend::parents()) {
        Some(true) => "Remote Control is on",
        Some(false) => "Remote Control is STILL OFF",
        None => "no session file to confirm it",
    };
    format!(
        "{}{}{}",
        state,
        if closed { "; closed the menu it opened" } else { "" },
        if still_menu { "; the menu is STILL OPEN" } else { "" }
    )
}

/// What run would do with each window right now, without doing it.
pub fn dry_run(session: &str) {
    let parents = crate::suspend::parents();
    for pane in tmux::panes_full(session) {
        let Some(screen) = tmux::capture_pane(&pane.window_id, 120) else { continue };
        let active = rc_active(pane.pid, &parents);
        println!("{:<45} rc={:<5} {:?}", pane.window_name, active.map_or("?".into(), |a| a.to_string()), step(&screen, active));
    }
}

/// WARNING: this is a heuristic. Claude Code does not publish the Remote
/// Control state in a way that is readable from outside, so the pane text
/// is read, together with the session file where there is one. If
/// Anthropic changes the wording, detection stops working.
pub fn run(session: &str) {
    let interval = std::env::var("CCFARM_RC_INTERVAL")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(90u64);
    let cooldown = std::env::var("CCFARM_RC_COOLDOWN")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300u64);

    std::fs::create_dir_all(paths::state_dir()).ok();
    println!("[rc-watch] Watching '{}' every {}s.", session, interval);

    let mut last: HashMap<String, Instant> = HashMap::new();
    // Panes whose menu was open on the previous pass, and panes already
    // reported as taken over (said once, not every pass).
    let mut menus: HashSet<String> = HashSet::new();
    let mut told: HashSet<String> = HashSet::new();

    loop {
        std::thread::sleep(Duration::from_secs(interval));
        if !tmux::has_session(session) {
            continue;
        }
        let parents = crate::suspend::parents();
        let mut menus_now = HashSet::new();

        for pane in tmux::panes_full(session) {
            if matches!(pane.window_name.as_str(), "rc-watch" | "mem-watch") {
                continue;
            }
            let id = pane.window_id.clone();
            let Some(screen) = tmux::capture_pane(&id, 120) else { continue };
            let s = step(&screen, rc_active(pane.pid, &parents));
            if !matches!(s, Step::TakenOver) {
                told.remove(&id);
            }
            match s {
                Step::Nothing | Step::Busy => {}
                Step::TakenOver => {
                    if told.insert(id.clone()) {
                        println!("[rc-watch] {}: another device took it over; not reconnecting.", pane.window_name);
                    }
                }
                Step::MenuOpen => {
                    // Open on two passes in a row: nobody is using it, and
                    // it blocks the session. Esc closes it and leaves
                    // Remote Control as it is.
                    if menus.contains(&id) {
                        tmux::send_escape(&id);
                        println!("[rc-watch] {}: closed the Remote Control menu left open.", pane.window_name);
                    } else {
                        menus_now.insert(id);
                    }
                }
                Step::Reconnect => {
                    if last.get(&id).map_or(false, |t| t.elapsed() < Duration::from_secs(cooldown)) {
                        continue;
                    }
                    println!("[rc-watch] {}: reactivating Remote Control.", pane.window_name);
                    tmux::send_keys(&id, "/remote-control");
                    last.insert(id.clone(), Instant::now());
                    println!("[rc-watch] {}: {}.", pane.window_name, verify(&id, pane.pid));
                }
            }
        }
        menus = menus_now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROMPT: &str = "──────\n❯ \n──────\n  ⏵⏵ auto mode on (shift+tab to cycle)\n";

    #[test]
    fn a_disconnect_already_answered_with_remote_control_is_not_retyped() {
        let screen = format!(
            "● hecho\n∷ Remote Control disconnected — Couldn't reconnect to your Remote Control session. — run /remote-control to reconnect\n❯ /remote-control\n{}",
            PROMPT
        );
        assert!(matches!(step(&screen, None), Step::Nothing));
    }

    #[test]
    fn a_fresh_disconnect_at_a_free_prompt_is_reconnected() {
        let screen = format!(
            "● hecho\n∷ Remote Control disconnected — run /remote-control to reconnect\n{}",
            PROMPT
        );
        assert!(matches!(step(&screen, None), Step::Reconnect));
        assert!(matches!(step(&screen, Some(false)), Step::Reconnect));
    }

    #[test]
    fn a_session_whose_state_says_connected_is_left_alone() {
        let screen = format!("∷ Remote Control disconnected — run /remote-control to reconnect\n{}", PROMPT);
        assert!(matches!(step(&screen, Some(true)), Step::Nothing));
    }

    #[test]
    fn a_busy_session_is_not_typed_into() {
        let screen = "∷ Remote Control disconnected — run /remote-control to reconnect\n· Roosting… (4s)\n──────\n❯ \n──────\n  ⏵⏵ auto mode on · esc to interrupt\n";
        assert!(matches!(step(screen, None), Step::Busy));
    }

    #[test]
    fn a_session_taken_over_by_another_device_is_not_stolen_back() {
        let screen = format!(
            "∷ Remote Control disconnected — run /remote-control to reconnect\n❯ /remote-control\n∷ Remote Control disconnected — another connection took over this session (code 4090) — run /remote-control to reconnect\n{}",
            PROMPT
        );
        assert!(matches!(step(&screen, Some(false)), Step::TakenOver));
    }

    #[test]
    fn the_remote_control_menu_left_open_is_noticed() {
        let screen = "  Remote Control\n\n  This session is available in the Claude mobile app.\n\n    Disconnect this session\n    Show QR code\n  ❯ Continue\n\n  ↑/↓ to navigate · enter to select · esc to close\n";
        assert!(matches!(step(screen, Some(true)), Step::MenuOpen));
        assert!(menu_open(screen));
        assert!(!menu_open(PROMPT));
    }

    #[test]
    fn the_session_file_tells_whether_remote_control_is_on() {
        assert!(bridge_active(r#"{"pid":1,"bridgeSessionId":"session_01abc"}"#));
        assert!(!bridge_active(r#"{"pid":1}"#));
        assert!(!bridge_active(r#"{"pid":1,"bridgeSessionId":""}"#));
        assert!(!bridge_active("not json"));
    }

    #[test]
    fn the_menu_quoted_in_the_conversation_is_not_the_menu() {
        let screen = format!(
            "● En pantalla estaba:\n    Disconnect this session\n  ↑/↓ to navigate · enter to select · esc to close\n● Lo he cerrado.\n{}",
            PROMPT
        );
        assert!(!menu_open(&screen));
        assert!(matches!(step(&screen, None), Step::Nothing));
    }

    #[test]
    fn a_disconnect_quoted_in_the_conversation_is_not_a_disconnect() {
        let screen = format!(
            "  ⎿  ∷ Remote Control disconnected — run /remote-control to reconnect\n● El mensaje decía «run /remote-control to reconnect».\n{}",
            PROMPT
        );
        assert!(matches!(step(&screen, Some(false)), Step::Nothing));
    }
}
