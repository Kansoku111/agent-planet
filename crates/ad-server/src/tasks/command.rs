//! Commands the user types in the composer that the app carries out itself.

use super::model::Payload;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// `/compact [instructions]`: summarize the older conversation now. The old app had this
    /// only inside dsh, where its window could not reach it.
    Compact { instructions: Option<String> },
}

/// The rest of a message that starts with `/name`, in any case, followed by space or nothing.
fn after<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let rest = text.trim_start().strip_prefix('/')?;
    let (word, rest) = match rest.find(char::is_whitespace) {
        Some(at) => rest.split_at(at),
        None => (rest, ""),
    };
    word.eq_ignore_ascii_case(name).then(|| rest.trim())
}

/// A message that is a command; one with attachments is a message to the model.
pub fn parse(payload: &Payload) -> Option<Command> {
    if !payload.images.is_empty() {
        return None;
    }
    let instructions = after(&payload.text, "compact")?;
    Some(Command::Compact {
        instructions: Some(instructions.to_string()).filter(|text| !text.is_empty()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::model::FileRef;

    fn text(text: &str) -> Option<Command> {
        parse(&Payload {
            text: text.into(),
            images: Vec::new(),
        })
    }

    #[test]
    fn only_a_message_that_starts_with_the_name_is_a_command() {
        let compact = |instructions: Option<&str>| {
            Some(Command::Compact {
                instructions: instructions.map(str::to_string),
            })
        };
        assert_eq!(text("/compact"), compact(None));
        assert_eq!(
            text("  /Compact\nkeep the paths "),
            compact(Some("keep the paths"))
        );
        for other in ["/compacted", "please /compact", "compact", "/"] {
            assert_eq!(text(other), None, "{other}");
        }
        let attached = Payload {
            text: "/compact".into(),
            images: vec![FileRef {
                file: "a.png".into(),
                mime_type: String::new(),
                name: String::new(),
            }],
        };
        assert_eq!(parse(&attached), None);
    }
}
