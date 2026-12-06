//! Sessions stuck on a question: a folder trust dialog, a permission prompt
//! or a question waits for an answer nobody may be there to give (a session
//! restarted by ccfarm, the user away), and meanwhile queued messages wait
//! too. mem-watch looks every minute and, once one has waited for a few
//! minutes, tells the always-on sessions (the concierge) and the desktop.
//! The pure parts live here.

use std::collections::{HashMap, HashSet};

/// How long a session must have been waiting before anyone is told.
pub const STUCK_SECS: u64 = 300;
/// How often mem-watch looks.
pub const EVERY_SECS: u64 = 60;

/// What the session waits on, if it waits for an answer: read from its
/// screen.
pub fn awaiting(screen: &str) -> Option<&'static str> {
    if screen.contains("Is this a project you created or one you trust") {
        Some("the folder trust question")
    } else if screen.contains("Do you want to proceed?") {
        Some("a permission prompt")
    } else if screen.contains("Esc to cancel") {
        Some("a question")
    } else {
        None
    }
}

/// Which waiting sessions have been told about, and since when each waits.
#[derive(Default)]
pub struct Watch {
    since: HashMap<String, u64>,
    told: HashSet<String>,
}

impl Watch {
    /// Records whether `window` waits at `now`; true exactly once per wait,
    /// when it has lasted STUCK_SECS.
    pub fn step(&mut self, window: &str, waiting: bool, now: u64) -> bool {
        if !waiting {
            self.since.remove(window);
            self.told.remove(window);
            return false;
        }
        let since = *self.since.entry(window.to_string()).or_insert(now);
        if now.saturating_sub(since) >= STUCK_SECS && !self.told.contains(window) {
            self.told.insert(window.to_string());
            return true;
        }
        false
    }
}

/// The message for the concierge.
pub fn message(name: &str, what: &str, secs: u64) -> String {
    format!(
        "[ccfarm: automatic notice from mem-watch, not from the user] The session \"{}\" has been \
         stuck on {} for {} min: it cannot go on, nor take queued messages, until someone answers. \
         Tell the user (it is theirs to answer), and look at its screen with \
         `tmux capture-pane -p -t cc:<its window>` to say what it asks.",
        name,
        what,
        secs / 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const BAR: &str = "────────────────────────────────";

    #[test]
    fn the_trust_dialog_is_recognised() {
        let s = format!(" Accessing workspace:\n /home/u/p\n Quick safety check: Is this a project you created or one you trust? (Like your own code)\n ❯ No, exit\n   Yes, I trust this folder\n Enter to confirm · Esc to cancel");
        assert_eq!(awaiting(&s), Some("the folder trust question"));
    }

    #[test]
    fn a_permission_prompt_and_a_question_are_recognised() {
        assert_eq!(awaiting("Bash command\n rm -rf x\n Do you want to proceed?\n ❯ 1. Yes\n   2. No\n Esc to cancel"), Some("a permission prompt"));
        assert_eq!(awaiting("Which one?\n ❯ 1. A\n   2. B\n Enter to select · Esc to cancel"), Some("a question"));
    }

    #[test]
    fn the_prompt_waiting_for_orders_is_not_a_question() {
        let s = format!("● Hecho.\n{}\n❯ \n{}\n  ⏵⏵ auto mode on (shift+tab to cycle)", BAR, BAR);
        assert_eq!(awaiting(&s), None);
    }

    #[test]
    fn told_once_after_five_minutes_of_waiting() {
        let mut w = Watch::default();
        assert!(!w.step("a", true, 1000));
        assert!(!w.step("a", true, 1000 + 240));
        assert!(w.step("a", true, 1000 + 300));
        assert!(!w.step("a", true, 1000 + 600));
    }

    #[test]
    fn an_answer_resets_the_wait() {
        let mut w = Watch::default();
        assert!(!w.step("a", true, 1000));
        assert!(!w.step("a", false, 1200));
        assert!(!w.step("a", true, 1400));
        assert!(!w.step("a", true, 1600));
        assert!(w.step("a", true, 1700));
        assert!(!w.step("a", false, 1800));
        assert!(!w.step("a", true, 1900));
        assert!(w.step("a", true, 2200));
    }

    #[test]
    fn sessions_are_watched_apart() {
        let mut w = Watch::default();
        w.step("a", true, 0);
        assert!(!w.step("b", true, 300));
        assert!(w.step("a", true, 300));
    }

    #[test]
    fn the_message_names_the_session_and_what_it_waits_on() {
        let m = message("Keep MCP", "the folder trust question", 420);
        assert!(m.starts_with("[ccfarm: automatic notice from mem-watch, not from the user]"));
        assert!(m.contains("\"Keep MCP\""));
        assert!(m.contains("the folder trust question"));
        assert!(m.contains("7 min"));
    }
}
