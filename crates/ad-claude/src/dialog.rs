//! Reading the choice Claude Code shows on its screen (an approval, a question)
//! so it can be answered from the chat view (the old server/terminal-helpers.js).

use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;

use crate::screen::ScreenRow;

macro_rules! pattern {
    ($name:ident, $source:expr) => {
        static $name: LazyLock<Regex> =
            LazyLock::new(|| Regex::new($source).expect("a valid pattern"));
    };
}

pattern!(OPTION, r"^\s*(❯\s*)?([0-9]{1,2})\.\s+(\S.*?)\s*$");
pattern!(RULE, r"^\s*[─━]{12,}\s*$");
pattern!(GOES_ON, r"^\s{4,}\S");
pattern!(DASHES, r"^[╌┄-]+$");
pattern!(COUNTDOWN, r"(automatically block this request in )[^,]*,");

/// How many lines above a list are shown with it.
const TEXT_MAX: usize = 30;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DialogOption {
    pub key: String,
    pub label: String,
    pub detail: String,
    pub selected: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ParsedDialog {
    pub text: Vec<String>,
    pub options: Vec<DialogOption>,
}

/// The screen as lines, with a row the terminal wrapped joined to the one
/// before it. Claude Code pads its rows with spaces to the full width, which
/// leaves the next row marked as a wrap too; only a row whose last cell holds
/// text really runs on. A full-width rule never runs on either.
pub fn join_screen_rows(rows: &[ScreenRow]) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut previous_filled = false;
    for row in rows {
        match lines.last_mut() {
            Some(line) if row.wrapped && previous_filled && !RULE.is_match(line) => {
                line.push_str(&row.text);
            }
            _ => lines.push(row.text.clone()),
        }
        previous_filled = row.filled;
    }
    lines
}

/// The lines that tell one dialog from another. Claude Code counts down to an
/// automatic block every second (an unattended session); that countdown is not
/// a different dialog, and keeping it would refuse every click as stale.
pub fn identity_lines(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .map(|line| COUNTDOWN.replace(line, "${1}…,").into_owned())
        .collect()
}

/// The last numbered list with one entry picked (❯) and the text above it back
/// to the rule over the dialog. `None` when the screen shows none.
pub fn parse_dialog(lines: &[String]) -> Option<ParsedDialog> {
    let last = lines.iter().rposition(|line| OPTION.is_match(line))?;
    // Up through the list: entries, the indented lines that go on one (its
    // description), and a rule that sets its last entries apart (a question's
    // "Chat about this").
    let goes_on = |line: &str| GOES_ON.is_match(line);
    let mut first = last;
    for index in (0..last).rev() {
        let line = &lines[index];
        if OPTION.is_match(line) {
            first = index;
        } else if RULE.is_match(line)
            && index > 0
            && (OPTION.is_match(&lines[index - 1]) || goes_on(&lines[index - 1]))
        {
            continue;
        } else if !goes_on(line) {
            break;
        }
    }
    let mut options: Vec<DialogOption> = Vec::new();
    for (index, line) in lines.iter().enumerate().skip(first) {
        if index > last && !goes_on(line) {
            break;
        }
        if let Some(found) = OPTION.captures(line) {
            options.push(DialogOption {
                key: found[2].to_string(),
                label: found[3].to_string(),
                detail: String::new(),
                selected: found.get(1).is_some(),
            });
        } else if !RULE.is_match(line)
            && let Some(option) = options.last_mut()
        {
            let more = line.trim();
            if !more.is_empty() {
                if !option.detail.is_empty() {
                    option.detail.push(' ');
                }
                option.detail.push_str(more);
            }
        }
    }
    let numbered = options
        .iter()
        .enumerate()
        .all(|(index, option)| option.key == (index + 1).to_string());
    if !numbered || !options.iter().any(|option| option.selected) {
        return None;
    }
    let mut text = Vec::new();
    for line in lines[..first].iter().rev() {
        if RULE.is_match(line) || text.len() >= TEXT_MAX {
            break;
        }
        let line = line.trim();
        if !line.is_empty() && !DASHES.is_match(line) && !line.starts_with("Tip:") {
            text.push(line.to_string());
        }
    }
    text.reverse();
    Some(ParsedDialog { text, options })
}

/// Whether the screen shows Claude Code asking whether the folder is trusted,
/// or refusing to start because it is not.
pub fn asks_for_trust(lines: &[String]) -> bool {
    let compact: String = lines
        .iter()
        .flat_map(|line| line.chars())
        .filter(|ch| !ch.is_whitespace())
        .collect();
    (compact.contains("Quicksafetycheck:Isthisaproject")
        && compact.contains("Yes,Itrustthisfolder"))
        || compact.contains("ClaudeCodedidn'tstartbecausethisfolderisn'ttrusted.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.split('\n').map(str::to_string).collect()
    }

    fn row(text: &str, wrapped: bool, filled: bool) -> ScreenRow {
        ScreenRow {
            text: text.to_string(),
            wrapped,
            filled,
        }
    }

    #[test]
    fn an_approval_is_read_with_its_text_and_choices() {
        let dialog = parse_dialog(&lines(concat!(
            "⏺ Bash(npm test)\n",
            "──────────────────────────────\n",
            " Bash command\n",
            "\n",
            "   npm test\n",
            "   Run the tests\n",
            "╌╌╌╌╌╌╌╌\n",
            " Do you want to proceed?\n",
            " ❯ 1. Yes\n",
            "   2. Yes, and don't ask again for npm test commands in\n",
            "      F:\\project\n",
            "   3. No, and tell Claude what to do differently (esc)\n",
            "\n",
            " Tip: press tab",
        )))
        .unwrap();
        assert_eq!(
            dialog.text,
            [
                "Bash command",
                "npm test",
                "Run the tests",
                "Do you want to proceed?"
            ]
        );
        assert_eq!(dialog.options.len(), 3);
        assert!(dialog.options[0].selected);
        assert_eq!(dialog.options[1].detail, "F:\\project");
        assert_eq!(
            dialog.options[2].label,
            "No, and tell Claude what to do differently (esc)"
        );
    }

    #[test]
    fn a_rule_inside_a_list_keeps_the_entries_below_it() {
        let dialog = parse_dialog(&lines(concat!(
            "────────────────\n",
            "Which one?\n",
            "  1. A\n",
            "     The first one\n",
            "❯ 2. B\n",
            "────────────────\n",
            "  3. Chat about this\n",
        )))
        .unwrap();
        let labels: Vec<&str> = dialog.options.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(labels, ["A", "B", "Chat about this"]);
        assert_eq!(dialog.options[0].detail, "The first one");
        assert_eq!(dialog.text, ["Which one?"]);
    }

    #[test]
    fn a_list_without_a_picked_entry_or_with_gaps_is_no_dialog() {
        assert_eq!(parse_dialog(&lines("1. one\n2. two")), None);
        assert_eq!(parse_dialog(&lines("❯ 2. two\n3. three")), None);
        assert_eq!(parse_dialog(&lines("no list here")), None);
        assert_eq!(parse_dialog(&[]), None);
    }

    #[test]
    fn only_rows_that_really_run_on_are_joined() {
        let rows = [
            row("full to the edge", false, true),
            row(" and on", true, false),
            row("padded", false, false),
            row("not joined", true, false),
            row("────────────", false, true),
            row("after a rule", true, false),
        ];
        assert_eq!(
            join_screen_rows(&rows),
            [
                "full to the edge and on",
                "padded",
                "not joined",
                "────────────",
                "after a rule"
            ]
        );
    }

    #[test]
    fn the_countdown_does_not_make_a_new_dialog() {
        let at = |seconds: u32| {
            identity_lines(&lines(&format!(
                "I will automatically block this request in {seconds}s, unless you answer"
            )))
        };
        assert_eq!(at(59), at(2));
    }

    #[test]
    fn the_trust_question_is_recognized_across_wrapping() {
        assert!(asks_for_trust(&lines(
            "Quick safety check: Is this a project you\ncreated?\n❯ 1. Yes, I trust this\n folder"
        )));
        assert!(asks_for_trust(&lines(
            "Claude Code didn't start because this folder isn't trusted."
        )));
        assert!(!asks_for_trust(&lines("Yes, I trust this folder")));
    }
}
