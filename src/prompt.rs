//! The question a session waits on, read from its screen: a permission
//! prompt, a question with options or the folder trust check. It is read
//! from the pane's text, like rc-watch's checks, so it depends on Claude
//! Code's wording and layout.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Choice {
    pub number: u32,
    pub label: String,
    /// The one the cursor is on.
    pub selected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Pending {
    /// What is asked, as on screen (title, command or text, warnings).
    pub text: String,
    pub options: Vec<Choice>,
    /// Identifies this question, to check it is still the one on screen
    /// when the answer arrives.
    pub fingerprint: String,
}

/// A rule across the screen, the line Claude Code draws above a dialog.
fn is_rule(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('─') && t.chars().filter(|c| *c == '─').count() >= 20
}

/// "1. Yes" or "❯ 2. No": its number, label and whether the cursor is on it.
fn option(line: &str) -> Option<(u32, String, bool)> {
    let t = line.trim();
    let selected = t.starts_with('❯');
    let t = t.trim_start_matches('❯').trim_start();
    let (n, label) = t.split_once(". ")?;
    if n.is_empty() || n.len() > 2 || !n.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((n.parse().ok()?, label.trim().to_string(), selected))
}

/// The question on `screen`, if Claude Code is waiting on one: a dialog
/// under a rule, numbered options, and the key hints ("esc to cancel") as
/// the last thing on screen but for the window's bottom border.
pub fn parse(screen: &str) -> Option<Pending> {
    let lines: Vec<&str> = screen.lines().collect();
    let filled: Vec<usize> = (0..lines.len()).filter(|&i| !lines[i].trim().is_empty()).collect();
    let hint = *filled
        .iter()
        .rev()
        .take(3)
        .find(|&&i| lines[i].to_lowercase().contains("esc to cancel"))?;

    // Options, from the hints up to option 1; the lines between two of them
    // describe the one above.
    let mut options: Vec<Choice> = Vec::new();
    let mut described: Vec<String> = Vec::new();
    let mut first = None;
    for i in (0..hint).rev() {
        let l = lines[i].trim();
        if l.is_empty() {
            continue;
        }
        match option(lines[i]) {
            Some((number, mut label, selected)) => {
                if !described.is_empty() {
                    described.reverse();
                    label = format!("{} — {}", label, described.join(" "));
                    described.clear();
                }
                options.push(Choice { number, label, selected });
                if number == 1 {
                    first = Some(i);
                    break;
                }
            }
            None => described.push(l.to_string()),
        }
    }
    let first = first?;
    options.reverse();
    let start = (0..first).rev().find(|&i| is_rule(lines[i]))?;
    let text = lines[start + 1..first]
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.chars().all(|c| c == '╌'))
        .collect::<Vec<_>>()
        .join("\n");
    let labels = options.iter().map(|o| format!("{}. {}", o.number, o.label)).collect::<Vec<_>>().join("\n");
    let fingerprint = crate::longmsg::key(&format!("{}\n{}", text, labels));
    Some(Pending { text, options, fingerprint })
}

/// The keys that pick `option` on `screen`, provided the question there is
/// the one `fingerprint` names.
pub fn plan(screen: &str, option: u32, fingerprint: &str) -> Result<Vec<&'static str>, String> {
    let p = parse(screen).ok_or("there is no question on its screen now")?;
    if p.fingerprint != fingerprint {
        return Err("the question on its screen is no longer the one asked about: read it again".into());
    }
    let target = p.options.iter().position(|o| o.number == option).ok_or(format!("the question has no option {}", option))?;
    let label = p.options[target].label.to_lowercase();
    if label.starts_with("type something") || label.starts_with("other") {
        return Err("answers with free text are not supported yet".into());
    }
    let at = p.options.iter().position(|o| o.selected).unwrap_or(0);
    let mut keys = Vec::new();
    if target > at {
        keys.extend(std::iter::repeat("Down").take(target - at));
    } else {
        keys.extend(std::iter::repeat("Up").take(at - target));
    }
    keys.push("Enter");
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(name: &str) -> String {
        std::fs::read_to_string(format!("{}/tests/screens/{}", env!("CARGO_MANIFEST_DIR"), name)).unwrap()
    }

    #[test]
    fn a_permission_prompt_gives_its_command_warnings_and_options() {
        let p = parse(&screen("permission-bash.txt")).expect("a question");
        assert!(p.text.starts_with("Bash command\nInstalar dependencias"), "{}", p.text);
        assert!(p.text.contains("refs/heads/fix/guardar-casa"));
        assert!(p.text.contains("Rule Bash(git push:*) from shared project settings overrides auto mode."));
        assert!(p.text.ends_with("Do you want to proceed?"), "{}", p.text);
        assert!(!p.text.contains("Reproduciendo fallo"), "the conversation above is not part of it");
        assert!(!p.text.contains('╌'));
        assert_eq!(
            p.options,
            vec![
                Choice { number: 1, label: "Yes".into(), selected: true },
                Choice { number: 2, label: "No".into(), selected: false },
            ]
        );
        assert_eq!(p.fingerprint.len(), 16);
    }

    #[test]
    fn a_question_keeps_each_option_with_its_description() {
        let p = parse(&screen("question.txt")).expect("a question");
        assert_eq!(p.text, "☐ Despliegue\n¿Despliego ahora o espero a mañana?");
        assert_eq!(p.options.len(), 3);
        assert_eq!(p.options[0].label, "Ahora — Despliega en cuanto pasen las pruebas.");
        assert_eq!(p.options[1].label, "Mañana — Lo deja preparado para mañana a primera hora.");
        assert_eq!(p.options[2].label, "Type something.");
        assert!(p.options[0].selected && !p.options[1].selected);
    }

    #[test]
    fn the_folder_trust_check_is_a_question_too() {
        let p = parse(&screen("trust.txt")).expect("a question");
        assert!(p.text.contains("/home/davefx/proyectos/radbodo"));
        assert_eq!(p.options[0].label, "Yes, I trust this folder");
        assert_eq!(p.options[1].label, "No, exit");
    }

    #[test]
    fn a_free_prompt_or_options_quoted_in_the_conversation_are_no_question() {
        let free = "● Opciones:\n 1. Yes\n 2. No\n esc to cancel, dice la pantalla\n● Listo.\n──────────\n❯ \n──────────\n  ⏵⏵ auto mode on\n";
        assert_eq!(parse(free), None);
    }

    #[test]
    fn the_same_question_keeps_its_fingerprint_and_another_does_not() {
        let a = parse(&screen("permission-bash.txt")).unwrap();
        let moved = screen("permission-bash.txt").replace("❯ 1. Yes\n   2. No", "  1. Yes\n ❯ 2. No");
        assert_eq!(parse(&moved).unwrap().fingerprint, a.fingerprint, "moving the cursor is the same question");
        let other = screen("permission-bash.txt").replace("guardar-casa", "otra-rama");
        assert_ne!(parse(&other).unwrap().fingerprint, a.fingerprint);
    }

    #[test]
    fn answering_moves_to_the_option_and_confirms_it() {
        let s = screen("permission-bash.txt");
        let fp = parse(&s).unwrap().fingerprint;
        assert_eq!(plan(&s, 1, &fp), Ok(vec!["Enter"]));
        assert_eq!(plan(&s, 2, &fp), Ok(vec!["Down", "Enter"]));
        let q = screen("question.txt");
        let qfp = parse(&q).unwrap().fingerprint;
        assert_eq!(plan(&q, 2, &qfp), Ok(vec!["Down", "Enter"]));
    }

    #[test]
    fn no_answer_goes_to_another_question_a_missing_option_or_a_free_text_one() {
        let s = screen("permission-bash.txt");
        let fp = parse(&s).unwrap().fingerprint;
        assert!(plan(&s, 1, "0000000000000000").unwrap_err().contains("no longer"));
        assert!(plan(&s, 3, &fp).unwrap_err().contains("no option 3"));
        let q = screen("question.txt");
        let qfp = parse(&q).unwrap().fingerprint;
        assert!(plan(&q, 3, &qfp).unwrap_err().contains("free text"));
        assert!(plan("❯ \n", 1, &fp).unwrap_err().contains("no question"));
    }
}
