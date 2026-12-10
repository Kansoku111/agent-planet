//! Tool calls a model wrote out as text in the Qwen XML format, which the
//! server left unparsed:
//!
//! ```text
//! <tool_call>
//! <function=NAME>
//! <parameter=KEY>
//! VALUE
//! </parameter>
//! </function>
//! </tool_call>
//! ```
//!
//! Strata returns such a call as text when its name is not one of the offered
//! tools. The reply then has no call and ended the task, with the markup as
//! its report (a local 35B model calling `powerShell` for `pwsh`, 2026-12-08).
//! Read as calls, a wrong name gets the agent's "not found" result instead and
//! the model can correct it.

use serde_json::{Map, Value};

/// When `text` ends in one or more complete calls in that format: the text
/// before them and the calls, as names and argument objects. Calls written in
/// the middle of a text are not taken.
pub(crate) fn trailing_calls(text: &str) -> Option<(&str, Vec<(String, Value)>)> {
    let text = text.trim_end();
    if !text.ends_with(CLOSE) {
        return None;
    }
    // The first opening tag after which only calls follow.
    let mut from = 0;
    while let Some(found) = text[from..].find(OPEN) {
        let at = from + found;
        if let Some(calls) = calls(&text[at..]) {
            return Some((&text[..at], calls));
        }
        from = at + OPEN.len();
    }
    None
}

const OPEN: &str = "<tool_call>";
const CLOSE: &str = "</tool_call>";

/// `text` made only of calls (and whitespace between them).
fn calls(mut text: &str) -> Option<Vec<(String, Value)>> {
    let mut calls = Vec::new();
    loop {
        text = text.trim_start();
        if text.is_empty() {
            return (!calls.is_empty()).then_some(calls);
        }
        let body = text.strip_prefix(OPEN)?;
        let end = body.find(CLOSE)?;
        calls.push(call(&body[..end])?);
        text = &body[end + CLOSE.len()..];
    }
}

fn call(body: &str) -> Option<(String, Value)> {
    let body = body.trim().strip_prefix("<function=")?;
    let close = body.find('>')?;
    let name = body[..close].trim();
    if name.is_empty() || name.contains(char::is_whitespace) {
        return None;
    }
    let rest = body[close + 1..].trim_end().strip_suffix("</function>")?;
    // Parameters that cannot be read leave the call without arguments: the
    // tool then reports what is missing and the model can write the call
    // again. Taken as text, the reply would end the task (a local 35B model
    // wrote `<parameter=docs/index.html` with no key, 2026-12-10).
    let arguments = parameters(rest).unwrap_or_default();
    Some((name.to_owned(), Value::Object(arguments)))
}

fn parameters(mut rest: &str) -> Option<Map<String, Value>> {
    let mut arguments = Map::new();
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return Some(arguments);
        }
        let param = rest.strip_prefix("<parameter=")?;
        let close = param.find('>')?;
        let key = param[..close].trim();
        if key.is_empty() || key.contains(char::is_whitespace) || key.contains('<') {
            return None;
        }
        let value_and_rest = &param[close + 1..];
        let end = value_and_rest.find("</parameter>")?;
        arguments.insert(key.to_owned(), value(&value_and_rest[..end]));
        rest = &value_and_rest[end + "</parameter>".len()..];
    }
}

/// The template writes a string as is and anything else as JSON, each between
/// newlines.
fn value(raw: &str) -> Value {
    let raw = raw.strip_prefix('\n').unwrap_or(raw);
    let raw = raw.strip_suffix('\n').unwrap_or(raw);
    match serde_json::from_str::<Value>(raw) {
        Ok(parsed) if !parsed.is_string() => parsed,
        _ => Value::String(raw.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn calls_at_the_end_of_a_reply_are_read() {
        let text = "Checking history.\n<tool_call>\n<function=powerShell>\n<parameter=command>\ngit log --oneline -20\n</parameter>\n<parameter=limit>\n20\n</parameter>\n</function>\n</tool_call>\n<tool_call>\n<function=read>\n<parameter=file_path>\na.ts\n</parameter>\n</function>\n</tool_call>\n";
        let (prose, calls) = trailing_calls(text).unwrap();
        assert_eq!(prose, "Checking history.\n");
        assert_eq!(
            calls,
            vec![
                (
                    "powerShell".to_owned(),
                    json!({ "command": "git log --oneline -20", "limit": 20 })
                ),
                ("read".to_owned(), json!({ "file_path": "a.ts" })),
            ]
        );
    }

    #[test]
    fn calls_in_the_middle_or_cut_off_are_not_read() {
        let middle = "Use <tool_call>\n<function=read>\n</function>\n</tool_call> like this.";
        assert!(trailing_calls(middle).is_none());
        let cut = "<tool_call>\n<function=read>\n<parameter=file_path>\na.ts";
        assert!(trailing_calls(cut).is_none());
        assert!(trailing_calls("<tool_call>\n</tool_call>").is_none());
        assert!(trailing_calls("plain text").is_none());
    }

    #[test]
    fn a_call_with_garbled_parameters_is_read_without_arguments() {
        let text = "<tool_call>\n<function=read>\n<parameter=docs/index.html\n</parameter>\n</function>\n</tool_call><tool_call>\n<function=read>\n<parameter=file_path>\na.ts\n</parameter>\n</function>\n</tool_call>";
        let (prose, calls) = trailing_calls(text).unwrap();
        assert_eq!(prose, "");
        assert_eq!(
            calls,
            vec![
                ("read".to_owned(), json!({})),
                ("read".to_owned(), json!({ "file_path": "a.ts" })),
            ]
        );
    }

    #[test]
    fn a_mention_before_the_real_calls_stays_in_the_prose() {
        let text = "I wrote <tool_call> by mistake.\n<tool_call>\n<function=read>\n</function>\n</tool_call>";
        let (prose, calls) = trailing_calls(text).unwrap();
        assert_eq!(prose, "I wrote <tool_call> by mistake.\n");
        assert_eq!(calls, vec![("read".to_owned(), json!({}))]);
    }
}
