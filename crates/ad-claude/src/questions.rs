//! AskUserQuestion's questions as the chat form shows them, and the user's
//! answers (the old server/terminal-helpers.js).

use serde::Serialize;
use serde_json::{Map, Value, json};

const TEXT_MAX: usize = 8000;
const QUESTIONS_MAX: usize = 10;
const OPTIONS_MAX: usize = 20;
const DECLINED: &str = "The user dismissed these questions without answering. Continue without the answers, or ask in your reply if they are essential.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QuestionOption {
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Question {
    pub question: String,
    pub header: String,
    pub multi_select: bool,
    pub options: Vec<QuestionOption>,
}

fn text(value: Option<&Value>) -> String {
    let text = value.and_then(Value::as_str).unwrap_or_default();
    text.chars()
        .take(TEXT_MAX)
        .collect::<String>()
        .trim()
        .to_string()
}

/// `None` when the input is not shaped as expected (Claude Code's own dialog
/// still asks the questions).
pub fn questions_from(input: &Value) -> Option<Vec<Question>> {
    let list = input.get("questions")?.as_array()?;
    if list.is_empty() || list.len() > QUESTIONS_MAX {
        return None;
    }
    let mut questions: Vec<Question> = Vec::new();
    for entry in list {
        let question = text(entry.get("question"));
        // The answers are keyed by the question's text.
        if question.is_empty() || questions.iter().any(|other| other.question == question) {
            return None;
        }
        let options = entry
            .get("options")
            .and_then(Value::as_array)
            .map(|options| {
                options
                    .iter()
                    .take(OPTIONS_MAX)
                    .map(|option| QuestionOption {
                        label: text(option.get("label")),
                        description: text(option.get("description")),
                    })
                    .filter(|option| !option.label.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        questions.push(Question {
            question,
            header: text(entry.get("header")),
            multi_select: entry.get("multiSelect") == Some(&Value::Bool(true)),
            options,
        });
    }
    Some(questions)
}

/// A character an answer may not have: control characters except a newline.
pub fn is_forbidden_control(ch: char) -> bool {
    ch != '\n' && ch.is_control()
}

/// One non-empty answer for each question.
pub fn checked_answers(
    questions: &[Question],
    answers: &Value,
) -> Result<Map<String, Value>, &'static str> {
    let answers = answers.as_object().ok_or("回答の形式が正しくありません")?;
    let mut checked = Map::new();
    for Question { question, .. } in questions {
        let answer = answers
            .get(question)
            .and_then(Value::as_str)
            .filter(|answer| !answer.trim().is_empty())
            .ok_or("すべての質問に答えてください")?;
        if answer.chars().count() > TEXT_MAX || answer.chars().any(is_forbidden_control) {
            return Err("回答は制御文字を含まない8000文字以内のテキストにしてください");
        }
        checked.insert(question.clone(), answer.trim().into());
    }
    Ok(checked)
}

/// The hook's decision for answers given in chat; `input` is the tool's input
/// as the hook sent it.
pub fn allow(input: &Value, answers: Map<String, Value>) -> Value {
    let mut updated = input.as_object().cloned().unwrap_or_default();
    updated.insert("answers".into(), answers.into());
    json!({ "behavior": "allow", "updatedInput": updated })
}

/// The decision when the user dismisses the questions.
pub fn deny() -> Value {
    json!({ "behavior": "deny", "message": DECLINED })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn questions_are_read_and_bad_input_is_left_to_claude_code() {
        let input = json!({ "questions": [{
            "question": " Which color? ", "header": "Color", "multiSelect": true,
            "options": [{ "label": "Red", "description": "warm" }, { "label": "  " }, {}],
        }] });
        let questions = questions_from(&input).unwrap();
        assert_eq!(
            serde_json::to_value(&questions).unwrap(),
            json!([{ "question": "Which color?", "header": "Color", "multiSelect": true,
                "options": [{ "label": "Red", "description": "warm" }] }])
        );
        for bad in [
            json!({}),
            json!({ "questions": [] }),
            json!({ "questions": [{ "question": "" }] }),
            json!({ "questions": [{ "question": "a" }, { "question": "a " }] }),
            json!({ "questions": vec![json!({ "question": "a" }); 11] }),
        ] {
            assert_eq!(questions_from(&bad), None, "{bad}");
        }
    }

    #[test]
    fn every_question_needs_a_clean_answer() {
        let input =
            json!({ "questions": [{ "question": "A?" }, { "question": "B?" }], "other": 1 });
        let questions = questions_from(&input).unwrap();
        let ok = checked_answers(
            &questions,
            &json!({ "A?": " yes ", "B?": "two\nlines", "C?": 1 }),
        )
        .unwrap();
        assert_eq!(
            Value::Object(ok.clone()),
            json!({ "A?": "yes", "B?": "two\nlines" })
        );
        assert_eq!(
            allow(&input, ok),
            json!({ "behavior": "allow", "updatedInput": { "questions": input["questions"], "other": 1,
                "answers": { "A?": "yes", "B?": "two\nlines" } } })
        );
        let error = |answers: Value| checked_answers(&questions, &answers).unwrap_err();
        assert_eq!(error(json!([])), "回答の形式が正しくありません");
        assert_eq!(
            error(json!({ "A?": "yes" })),
            "すべての質問に答えてください"
        );
        assert_eq!(
            error(json!({ "A?": "yes", "B?": "  " })),
            "すべての質問に答えてください"
        );
        let control = "回答は制御文字を含まない8000文字以内のテキストにしてください";
        assert_eq!(error(json!({ "A?": "\u{1b}[2J", "B?": "b" })), control);
        assert_eq!(error(json!({ "A?": "x".repeat(8001), "B?": "b" })), control);
    }
}
