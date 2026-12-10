//! `edit`: replace literal text, once by default.
//!
//! Matching ignores the difference between CRLF and LF, as dsh did. Unlike
//! dsh, only the replaced regions are rewritten: a file with mixed line endings
//! keeps every untouched byte, and a UTF-8 byte order mark survives.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use ad_core::{CancellationToken, Tool, ToolContext, ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::args::{Args, invalid};
use crate::{ABORTED, Failure, atomic, blocking, diff, finish, paths, write};

pub(crate) const GUIDANCE: &str =
    "Read a file before editing it unless you just created or edited it in this session.";

const BOM: &str = "\u{feff}";

pub struct EditTool;

struct Request {
    old: String,
    new: String,
    replace_all: bool,
}

#[async_trait]
impl Tool for EditTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit".into(),
            description: "Edit an existing UTF-8 text file by replacing literal text.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "file_path": {
                        "type": "string",
                        "description": "Path to edit; a relative path resolves against the working directory. Provide `file_path` before `old_string` and `new_string` in the arguments.",
                    },
                    "old_string": { "type": "string", "description": "Literal text to replace." },
                    "new_string": { "type": "string", "description": "Literal replacement text. Use an empty string to delete the match." },
                    "replace_all": { "type": "boolean", "description": "Replace all matches. Defaults to false; when false, old_string must appear exactly once." },
                },
                "required": ["file_path", "old_string", "new_string"],
            }),
        }
    }

    fn mutates(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        _call_id: &str,
        arguments: Value,
        ctx: &ToolContext,
        cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        finish(run(arguments, ctx.clone(), cancel).await)
    }
}

async fn run(
    arguments: Value,
    ctx: ToolContext,
    cancel: CancellationToken,
) -> Result<ToolOutput, Failure> {
    let args = Args::new(&arguments)?;
    let file_path = args.non_blank("file_path")?.to_string();
    let old = args.str("old_string")?;
    let new = args.str("new_string")?;
    if old.is_empty() {
        return Err(invalid("old_string must be a non-empty string"));
    }
    if old == new {
        return Err(invalid("old_string and new_string must differ"));
    }
    let request = Request {
        old: old.replace("\r\n", "\n"),
        new: new.replace("\r\n", "\n"),
        replace_all: args.optional_bool("replace_all")?.unwrap_or(false),
    };
    let spelled = paths::spell(&ctx.cwd, &file_path)?;
    let (spelled, target) = blocking(move || {
        let target = paths::real_path(&spelled)?;
        Ok((spelled, target))
    })
    .await?;
    paths::check_write(&ctx, &target)?;
    let _guard = tokio::select! {
        guard = atomic::lock(&target) => guard,
        () = cancel.cancelled() => return Err(ABORTED.into()),
    };
    blocking(move || apply(&ctx, &spelled, &target, &request, &cancel)).await
}

fn apply(
    ctx: &ToolContext,
    spelled: &Path,
    target: &Path,
    request: &Request,
    cancel: &CancellationToken,
) -> Result<ToolOutput, Failure> {
    if cancel.is_cancelled() {
        return Err(ABORTED.into());
    }
    let shown = paths::show(target);
    let info = match fs::metadata(target) {
        Ok(info) if info.is_file() => info,
        Ok(_) => return Err(format!("cannot edit \"{shown}\": not a regular file")),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Err(format!("cannot edit \"{shown}\": not found"));
        }
        Err(error) => return Err(format!("cannot edit \"{shown}\": {error}")),
    };
    let bytes = fs::read(target).map_err(|error| format!("cannot edit \"{shown}\": {error}"))?;
    if bytes.contains(&0) {
        return Err(format!("cannot edit \"{shown}\": binary file"));
    }
    let raw = String::from_utf8(bytes)
        .map_err(|_| format!("cannot edit \"{shown}\": invalid UTF-8 text"))?;
    let (bom, raw) = match raw.strip_prefix(BOM) {
        Some(rest) => (BOM, rest),
        None => ("", raw.as_str()),
    };

    let text = Normalized::new(raw);
    let found: Vec<usize> = text
        .lf
        .match_indices(&request.old)
        .map(|(at, _)| at)
        .collect();
    if found.is_empty() {
        return Err(not_found(&shown, &text.lf, &request.old));
    }
    if !request.replace_all {
        // Counted with overlaps: in "\n\n\n", "\n\n" starts at two places, which
        // `match_indices` (taking each match after the last) sees as one.
        let starts = every_start(&text.lf, &request.old);
        if starts.len() > 1 {
            return Err(ambiguous(&shown, &text.lf, &starts));
        }
    }

    let replacement = if uses_crlf(raw) {
        request.new.replace('\n', "\r\n")
    } else {
        request.new.clone()
    };
    let mut written = String::with_capacity(bom.len() + raw.len());
    written.push_str(bom);
    let mut copied = 0;
    for &at in &found {
        written.push_str(&raw[copied..text.raw_offset(at)]);
        written.push_str(&replacement);
        copied = text.raw_offset(at + request.old.len());
    }
    written.push_str(&raw[copied..]);

    write::commit(
        ctx,
        spelled,
        target,
        written.as_bytes(),
        Some(&info),
        cancel,
    )
    .map_err(|error| write::commit_failure("edit", &shown, error))?;

    let after = text.lf.replace(&request.old, &request.new);
    let mut output = ToolOutput::text(if request.replace_all {
        format!("The file {shown} has been updated. All occurrences were successfully replaced.")
    } else {
        format!("The file {shown} has been updated successfully.")
    });
    output.details =
        Some(json!({ "path": shown, "diffs": diff::hunks_for(target, &text.lf, &after) }));
    Ok(output)
}

/// A file's text with CRLF folded to LF, remembering where each CR was.
struct Normalized {
    lf: String,
    /// Offsets in `lf` of every `\n` that had a `\r` before it.
    folded: Vec<usize>,
}

impl Normalized {
    fn new(raw: &str) -> Self {
        let mut lf = String::with_capacity(raw.len());
        let mut folded = Vec::new();
        for (index, piece) in raw.split("\r\n").enumerate() {
            if index > 0 {
                folded.push(lf.len());
                lf.push('\n');
            }
            lf.push_str(piece);
        }
        Normalized { lf, folded }
    }

    /// The offset in the original text of offset `at` in `lf`. A position on a
    /// folded newline maps to its `\r`, so a range never splits a CRLF pair.
    fn raw_offset(&self, at: usize) -> usize {
        at + self.folded.partition_point(|&position| position < at)
    }
}

/// The style of replacement text: the majority near the start, as dsh decided.
fn uses_crlf(raw: &str) -> bool {
    let mut end = raw.len().min(4096);
    while !raw.is_char_boundary(end) {
        end -= 1;
    }
    let sample = &raw[..end];
    let crlf = sample.matches("\r\n").count();
    let lf = sample.matches('\n').count() - crlf;
    crlf > lf
}

fn line_of(text: &str, at: usize) -> usize {
    text[..at].matches('\n').count() + 1
}

/// Where `old` starts in `text`, overlapping matches included.
fn every_start(text: &str, old: &str) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find(old).map(|at| from + at) {
        starts.push(at);
        // On to the next character after this start.
        from = at + text[at..].chars().next().map_or(1, char::len_utf8);
    }
    starts
}

fn ambiguous(shown: &str, text: &str, found: &[usize]) -> Failure {
    let mut lines: Vec<String> = found
        .iter()
        .take(10)
        .map(|&at| line_of(text, at).to_string())
        .collect();
    if found.len() > lines.len() {
        lines.push("…".into());
    }
    format!(
        "old_string matched {} times in \"{shown}\"; provide a more specific old_string or set replace_all to true\n(matches start at lines {})",
        found.len(),
        lines.join(", ")
    )
}

/// dsh's message, plus the likely reason when one can be recognized. Nothing is
/// ever replaced on a loose match: the hints only say what to fix.
fn not_found(shown: &str, text: &str, old: &str) -> Failure {
    let message = format!("old_string was not found in \"{shown}\"");
    if let Some(stripped) = strip_line_numbers(old)
        && text.contains(&stripped)
    {
        return format!(
            "{message}\nHint: old_string starts its lines with the \"N: \" numbers that read adds; remove them."
        );
    }
    if let Some(line) = find_ignoring_whitespace(text, old) {
        return format!(
            "{message}\nHint: the text at line {line} differs only in whitespace or indentation; copy it exactly (read the file again)."
        );
    }
    format!("{message}\nHint: read the file again and copy the text exactly; it may have changed.")
}

fn strip_line_numbers(old: &str) -> Option<String> {
    let lines: Option<Vec<&str>> = old
        .split('\n')
        .enumerate()
        .map(|(index, line)| {
            if line.is_empty() && index > 0 {
                return Some(line);
            }
            let (number, rest) = line
                .split_once(": ")
                .or_else(|| line.strip_suffix(':').map(|n| (n, "")))?;
            (!number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())).then_some(rest)
        })
        .collect();
    lines.map(|lines| lines.join("\n"))
}

/// The first line of a block that equals `old` once every line is trimmed.
fn find_ignoring_whitespace(text: &str, old: &str) -> Option<usize> {
    let wanted: Vec<&str> = old
        .trim_end_matches('\n')
        .split('\n')
        .map(str::trim)
        .collect();
    if wanted.iter().all(|line| line.is_empty()) {
        return None;
    }
    let lines: Vec<&str> = text.split('\n').map(str::trim).collect();
    // Bounded so that a failed edit of a huge file stays cheap.
    lines
        .windows(wanted.len())
        .take(100_000)
        .position(|window| window == wanted)
        .map(|index| index + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_map_back_through_folded_newlines() {
        let text = Normalized::new("a\r\nb\nc\r\nd");
        assert_eq!(text.lf, "a\nb\nc\nd");
        assert_eq!(text.raw_offset(0), 0);
        // The first newline maps to its CR, the character after it past the LF.
        assert_eq!(text.raw_offset(1), 1);
        assert_eq!(text.raw_offset(2), 3);
        assert_eq!(text.raw_offset(5), 6);
        assert_eq!(text.raw_offset(7), 9);
    }

    #[test]
    fn recognizes_copied_line_numbers() {
        assert_eq!(
            strip_line_numbers("12: foo\n13: \n14:\n").as_deref(),
            Some("foo\n\n\n")
        );
        assert_eq!(strip_line_numbers("key: value"), None);
    }
}
