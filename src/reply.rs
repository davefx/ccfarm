//! What a session answered: the exchanges of a transcript, each a prompt
//! and the text Claude wrote back, without the tool calls in between (only
//! counted). Used by the MCP server to hand a session's reply to a client.

use serde_json::Value;
use std::time::SystemTime;

#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct Exchange {
    pub prompt: String,
    /// The assistant's text blocks, in order, joined by blank lines.
    pub reply: String,
    /// Tools used during the turn, by name, in order of first use, with counts.
    pub tools: Vec<(String, usize)>,
    /// When the prompt was written (seconds since the epoch).
    pub at: Option<u64>,
    /// The turn closed: its last assistant record ended with `end_turn`.
    pub done: bool,
    /// Messages sent while the turn ran, which Claude Code read within it
    /// (the turn answers them too), with when each came in.
    #[serde(default)]
    pub absorbed: Vec<(String, Option<u64>)>,
}

/// The text of a user record that is a prompt, not a tool result, a slash
/// command, a compaction summary or other local bookkeeping.
fn prompt_of(rec: &Value) -> Option<String> {
    if rec.get("isMeta").and_then(Value::as_bool) == Some(true)
        || rec.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let content = rec.pointer("/message/content")?;
    let text = match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => {
            if blocks.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")) {
                return None;
            }
            let parts: Vec<&str> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect();
            if parts.is_empty() {
                return None;
            }
            parts.join("\n")
        }
        _ => return None,
    };
    // A background task finishing: Claude carries on with the same turn.
    if text.trim_start().starts_with("<task-notification>") {
        return None;
    }
    let local = ["<command-name>", "<local-command-stdout>", "<local-command-caveat>", "[Request interrupted by user"];
    if local.iter().any(|m| text.contains(m)) {
        return None;
    }
    Some(text)
}

/// A message typed while a turn ran, which Claude Code read within that
/// turn: it leaves no user record, only a queued_command attachment.
fn absorbed_of(rec: &Value) -> Option<String> {
    let a = rec.get("attachment")?;
    if a.get("type").and_then(Value::as_str) != Some("queued_command") {
        return None;
    }
    if a.get("commandMode").and_then(Value::as_str).map_or(false, |m| m != "prompt") {
        return None;
    }
    let text = a.get("prompt").and_then(Value::as_str)?;
    if text.trim().is_empty() || text.trim_start().starts_with("<task-notification>") {
        return None;
    }
    Some(text.to_string())
}

fn stamp(rec: &Value) -> Option<u64> {
    let t = crate::transcripts::parse_stamp(rec.get("timestamp")?.as_str()?)?;
    Some(t.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs())
}

/// The exchanges of a transcript, oldest first. Lines that are not JSON,
/// or belong to subagents (sidechains), are skipped.
pub fn exchanges<I: IntoIterator<Item = S>, S: AsRef<str>>(lines: I) -> Vec<Exchange> {
    let mut out: Vec<Exchange> = Vec::new();
    for line in lines {
        let Ok(rec) = serde_json::from_str::<Value>(line.as_ref()) else { continue };
        if rec.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        match rec.get("type").and_then(Value::as_str) {
            Some("user") => {
                if let Some(prompt) = prompt_of(&rec) {
                    out.push(Exchange { prompt, at: stamp(&rec), ..Default::default() });
                }
            }
            Some("attachment") => {
                let Some(prompt) = absorbed_of(&rec) else { continue };
                match out.last_mut().filter(|ex| !ex.done) {
                    Some(ex) => ex.absorbed.push((prompt, stamp(&rec))),
                    None => out.push(Exchange { prompt, at: stamp(&rec), ..Default::default() }),
                }
            }
            Some("assistant") => {
                let Some(ex) = out.last_mut() else { continue };
                let blocks = rec.pointer("/message/content").and_then(Value::as_array).cloned().unwrap_or_default();
                for b in &blocks {
                    match b.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            let t = b.get("text").and_then(Value::as_str).unwrap_or("").trim();
                            if !t.is_empty() {
                                if !ex.reply.is_empty() {
                                    ex.reply.push_str("\n\n");
                                }
                                ex.reply.push_str(t);
                            }
                        }
                        Some("tool_use") => {
                            let name = b.get("name").and_then(Value::as_str).unwrap_or("?").to_string();
                            match ex.tools.iter_mut().find(|(n, _)| *n == name) {
                                Some((_, c)) => *c += 1,
                                None => ex.tools.push((name, 1)),
                            }
                        }
                        _ => {}
                    }
                }
                ex.done = rec.pointer("/message/stop_reason").and_then(Value::as_str) == Some("end_turn");
            }
            _ => {}
        }
    }
    out
}

/// The exchanges that took a message at `since` or later: begun then, or
/// begun before but reading a message sent since (absorbed mid-turn).
pub fn from(all: Vec<Exchange>, since: u64) -> Vec<Exchange> {
    let after = |at: Option<u64>| at.map_or(false, |t| t >= since);
    all.into_iter().filter(|e| after(e.at) || e.absorbed.iter().any(|(_, at)| after(*at))).collect()
}

/// "Edit ×3, Bash ×2": the tools of a turn, for a reply read aloud.
pub fn tools_summary(tools: &[(String, usize)]) -> String {
    tools
        .iter()
        .map(|(n, c)| if *c == 1 { n.clone() } else { format!("{} ×{}", n, c) })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Cuts `text` to at most `max` characters, on a char boundary, saying how
/// much was left out.
pub fn truncate(text: &str, max: usize) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max).collect();
    format!("{}\n[… {} more characters]", kept, total - max)
}

/// The exchange that answers `prompt`, sent at `since` or later: the first
/// one from then on whose prompt contains it. A message sent from outside
/// may arrive wrapped (a header before it), hence "contains".
pub fn answer_to<'a>(all: &'a [Exchange], prompt: &str, since: u64) -> Option<&'a Exchange> {
    // Typed into a terminal, line breaks may arrive as spaces: compare
    // the words only.
    let needle = words(prompt);
    // A long message went as a file: the session saw a line with its ref.
    let by_ref = crate::longmsg::needs_file(prompt).then(|| format!("ref {})", crate::longmsg::key(prompt)));
    let matches = |text: &str, at: Option<u64>| {
        at.map_or(false, |t| t >= since)
            && (words(text).contains(&needle) || by_ref.as_ref().map_or(false, |r| text.contains(r.as_str())))
    };
    all.iter().find(|e| matches(&e.prompt, e.at) || e.absorbed.iter().any(|(p, at)| matches(p, *at)))
}

/// `s` with every run of whitespace made one space, trimmed.
fn words(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: [&str; 9] = [
        r#"{"type":"user","timestamp":"2026-12-10T09:43:59Z","message":{"content":"redirige alexna.es"}}"#,
        r#"{"type":"assistant","timestamp":"2026-12-10T09:44:01Z","message":{"stop_reason":"tool_use","content":[{"type":"thinking","thinking":"x"}]}}"#,
        r#"{"type":"assistant","timestamp":"2026-12-10T09:44:02Z","message":{"stop_reason":"tool_use","content":[{"type":"text","text":"Lo miro."}]}}"#,
        r#"{"type":"assistant","timestamp":"2026-12-10T09:44:04Z","message":{"stop_reason":"tool_use","content":[{"type":"tool_use","name":"Bash","input":{}}]}}"#,
        r#"{"type":"user","timestamp":"2026-12-10T09:44:06Z","message":{"content":[{"type":"tool_result","content":"ok"}]}}"#,
        r#"{"type":"assistant","timestamp":"2026-12-10T09:44:07Z","isSidechain":true,"message":{"stop_reason":"end_turn","content":[{"type":"text","text":"subagente"}]}}"#,
        r#"{"type":"assistant","timestamp":"2026-12-10T09:44:08Z","message":{"stop_reason":"tool_use","content":[{"type":"tool_use","name":"Bash","input":{}},{"type":"tool_use","name":"Edit","input":{}}]}}"#,
        r#"{"type":"assistant","timestamp":"2026-12-10T09:44:10Z","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"Hecho: redirige."}]}}"#,
        r#"{"type":"user","timestamp":"2026-12-10T10:00:00Z","isMeta":true,"message":{"content":"<command-name>/clear</command-name>"}}"#,
    ];

    #[test]
    fn a_long_message_that_went_as_a_file_is_matched_by_its_ref() {
        let long = "punto uno\npunto dos ".to_string() + &"x".repeat(3000);
        let p = std::path::Path::new("/s/messages/1-k.txt");
        let typed = format!("[ccfarm: header] {}", crate::longmsg::pointer(p, &long, true));
        let ex = Exchange { prompt: typed, reply: "Hecho.".into(), at: Some(2000), ..Default::default() };
        let all = vec![ex];
        assert_eq!(answer_to(&all, &long, 1000).map(|e| e.reply.as_str()), Some("Hecho."));
        assert!(answer_to(&all, "otro mensaje distinto", 1000).is_none());
    }

    #[test]
    fn one_exchange_with_its_text_and_tools() {
        let ex = exchanges(T);
        assert_eq!(ex.len(), 1);
        let e = &ex[0];
        assert_eq!(e.prompt, "redirige alexna.es");
        assert_eq!(e.reply, "Lo miro.\n\nHecho: redirige.");
        assert_eq!(e.tools, vec![("Bash".to_string(), 2), ("Edit".to_string(), 1)]);
        assert!(e.done);
        assert_eq!(e.at, Some(1796895839));
    }

    #[test]
    fn a_turn_still_running_is_not_done() {
        let ex = exchanges(&T[..4]);
        assert!(!ex[0].done);
        assert_eq!(ex[0].reply, "Lo miro.");
    }

    #[test]
    fn tool_results_commands_and_compaction_summaries_are_not_prompts() {
        let lines = [
            r#"{"type":"user","timestamp":"2026-12-10T09:00:00Z","isCompactSummary":true,"message":{"content":"This session is being continued"}}"#,
            r#"{"type":"user","timestamp":"2026-12-10T09:00:01Z","message":{"content":"<local-command-stdout>x</local-command-stdout>"}}"#,
            r#"{"type":"user","timestamp":"2026-12-10T09:00:02Z","message":{"content":[{"type":"tool_result","content":"y"}]}}"#,
            r#"not json"#,
            r#"{"type":"user","timestamp":"2026-12-10T09:00:03Z","message":{"content":[{"type":"text","text":"hola"}]}}"#,
        ];
        let ex = exchanges(lines);
        assert_eq!(ex.len(), 1);
        assert_eq!(ex[0].prompt, "hola");
    }

    #[test]
    fn task_notifications_are_not_prompts_and_their_replies_join_the_turn() {
        let lines = [
            r#"{"type":"user","timestamp":"2026-12-10T09:00:00Z","message":{"content":"lanza los tests"}}"#,
            r#"{"type":"assistant","timestamp":"2026-12-10T09:00:01Z","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"Lanzados."}]}}"#,
            r#"{"type":"user","timestamp":"2026-12-10T09:05:00Z","message":{"content":"<task-notification> <task-id>b1</task-id> <status>completed</status>"}}"#,
            r#"{"type":"assistant","timestamp":"2026-12-10T09:05:01Z","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"Pasan todos."}]}}"#,
        ];
        let ex = exchanges(lines);
        assert_eq!(ex.len(), 1);
        assert_eq!(ex[0].reply, "Lanzados.\n\nPasan todos.");
        assert!(ex[0].done);
    }

    #[test]
    fn a_message_absorbed_mid_turn_is_answered_by_the_turn_that_took_it() {
        // Sent while the session was busy, Claude Code reads it within the
        // running turn: no user record, only a queued_command attachment.
        let all = exchanges([
            r#"{"type":"user","timestamp":"2026-12-24T10:13:46Z","message":{"content":"¿Qué tareas quedan?"}}"#,
            r#"{"type":"assistant","timestamp":"2026-12-24T10:13:50Z","message":{"content":[{"type":"tool_use","name":"Bash"}],"stop_reason":"tool_use"}}"#,
            r#"{"type":"queue-operation","operation":"enqueue","timestamp":"2026-12-24T10:14:05Z","content":"Aclaración: solo la lista."}"#,
            r#"{"type":"attachment","timestamp":"2026-12-24T10:14:05Z","attachment":{"type":"queued_command","prompt":"Aclaración: solo la lista.","commandMode":"prompt"}}"#,
            r#"{"type":"assistant","timestamp":"2026-12-24T10:14:40Z","message":{"content":[{"type":"text","text":"Quedan 11 tareas."}],"stop_reason":"end_turn"}}"#,
        ]);
        assert_eq!(all.len(), 1);
        let since = 1798107240; // 2026-12-24T10:14:00Z
        let ex = answer_to(&all, "Aclaración: solo la lista.", since).expect("the absorbed message is found");
        assert_eq!(ex.reply, "Quedan 11 tareas.");
        assert!(ex.done);
        // The first message is still answered by that same turn.
        assert!(answer_to(&all, "¿Qué tareas quedan?", since - 60).is_some());
    }

    #[test]
    fn a_turn_begun_before_the_send_counts_if_it_took_the_message_after() {
        let all = exchanges([
            r#"{"type":"user","timestamp":"2026-12-23T15:19:15Z","message":{"content":"Mira el correo del servidor."}}"#,
            r#"{"type":"assistant","timestamp":"2026-12-23T15:20:00Z","message":{"content":[{"type":"tool_use","name":"Bash"}],"stop_reason":"tool_use"}}"#,
            r#"{"type":"attachment","timestamp":"2026-12-23T15:25:38Z","attachment":{"type":"queued_command","prompt":"La clave aún no está.","commandMode":"prompt"}}"#,
            r#"{"type":"assistant","timestamp":"2026-12-23T15:27:00Z","message":{"content":[{"type":"text","text":"Entendido."}],"stop_reason":"end_turn"}}"#,
            r#"{"type":"user","timestamp":"2026-12-23T15:10:00Z","message":{"content":"otra anterior"}}"#,
        ]);
        let since = 1798039506; // 2026-12-23T15:25:06Z
        let kept = from(all, since);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].prompt, "Mira el correo del servidor.");
        assert!(answer_to(&kept, "La clave aún no está.", since).is_some());
    }

    #[test]
    fn a_task_notification_absorbed_mid_turn_is_not_a_message() {
        let all = exchanges([
            r#"{"type":"user","timestamp":"2026-12-24T10:13:46Z","message":{"content":"lanza los tests"}}"#,
            r#"{"type":"attachment","timestamp":"2026-12-24T10:14:05Z","attachment":{"type":"queued_command","prompt":"<task-notification> <task-id>b1</task-id>","commandMode":"task-notification"}}"#,
        ]);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].prompt, "lanza los tests");
    }

    #[test]
    fn assistant_records_before_any_prompt_are_ignored() {
        let ex = exchanges([T[7]]);
        assert!(ex.is_empty());
    }

    #[test]
    fn tools_read_aloud() {
        assert_eq!(tools_summary(&[("Edit".into(), 3), ("Bash".into(), 1)]), "Edit ×3, Bash");
        assert_eq!(tools_summary(&[]), "");
    }

    #[test]
    fn truncation_counts_characters_not_bytes() {
        assert_eq!(truncate("ñandú", 10), "ñandú");
        assert_eq!(truncate("ñandú", 3), "ñan\n[… 2 more characters]");
    }

    #[test]
    fn the_answer_is_the_first_matching_exchange_from_the_send_on() {
        let mut a = Exchange { prompt: "hola".into(), at: Some(100), ..Default::default() };
        let b = Exchange { prompt: "[ccfarm: message from X] hola".into(), at: Some(200), ..Default::default() };
        let c = Exchange { prompt: "hola".into(), at: Some(300), ..Default::default() };
        a.reply = "old".into();
        let all = vec![a, b, c];
        assert_eq!(answer_to(&all, "hola", 150).unwrap().at, Some(200));
        assert_eq!(answer_to(&all, " hola\n", 250).unwrap().at, Some(300));
        assert!(answer_to(&all, "adiós", 0).is_none());
    }

    #[test]
    fn a_message_whose_line_breaks_were_typed_as_spaces_is_still_found() {
        let typed = Exchange { prompt: "<pasted_content>\nPor favor: 1. Mira.  2. Arregla.\n</pasted_content>".into(), at: Some(100), ..Default::default() };
        let all = vec![typed];
        assert!(answer_to(&all, "Por favor:\n1. Mira.\n\n2. Arregla.", 0).is_some());
        assert!(answer_to(&all, "Por favor:\n1. Mira.\n3. Otra.", 0).is_none());
    }
}
