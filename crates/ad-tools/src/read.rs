//! `read`: a bounded, line-numbered window of a text file, or an image.

use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::Path;

use ad_core::{CancellationToken, Tool, ToolContext, ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::args::{Args, invalid};
use crate::{ABORTED, Failure, blocking, finish, image_read, paths};

pub(crate) const GUIDANCE: &str = "Use the read tool — not shell commands like cat, sed, head, or tail — to inspect text files. Use offset and limit to read a line range or continue a large file.";

/// Default and largest number of lines of one call.
const MAX_LINES: u64 = 2000;
/// Characters shown of one line.
const MAX_LINE_CHARS: usize = 2000;
/// Bytes of file text in one result.
const MAX_BYTES: usize = 50 * 1024;
/// A NUL in this much of the start means a binary file.
const BINARY_SAMPLE: usize = 8192;
const CHUNK: usize = 64 * 1024;

pub struct ReadTool;

#[async_trait]
impl Tool for ReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description: "Read a UTF-8 text file and return line-numbered content. A PNG/JPEG/WebP/GIF file is returned as the image itself; large images are downscaled automatically, so do not install image libraries or create thumbnails to inspect one.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "file_path": { "type": "string", "description": "Path to read; a relative path resolves against the working directory." },
                    "offset": { "type": "number", "description": "1-based first line to return. Defaults to 1." },
                    // Saying the cap matters: told only the default, a model asked
                    // for 10000 lines and had to redo its work when that failed.
                    "limit": { "type": "number", "description": format!("Maximum number of lines to return. Defaults to {MAX_LINES}, which is also the largest value accepted; continue a longer file with offset.") },
                },
                "required": ["file_path"],
            }),
        }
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
    let offset = args.optional_positive_integer("offset")?.unwrap_or(1);
    let limit = args
        .optional_positive_integer("limit")?
        .unwrap_or(MAX_LINES);
    if limit > MAX_LINES {
        return Err(invalid(format!(
            "limit must be less than or equal to {MAX_LINES}"
        )));
    }
    blocking(move || {
        let target = paths::real_path(&paths::spell(&ctx.cwd, &file_path)?)?;
        let shown = paths::show(&target);
        let file = open_regular(&target, &shown)?;
        if image_read::looks_like_image(&target) {
            return image_read::read(file, &shown, &cancel);
        }
        let window = scan(file, offset, limit as usize, &cancel).map_err(|error| match error {
            ScanError::Binary => format!("cannot read \"{shown}\": binary file"),
            ScanError::NotUtf8 => format!("cannot read \"{shown}\": invalid UTF-8 text"),
            ScanError::Aborted => ABORTED.to_string(),
            ScanError::Io(error) => format!("cannot read \"{shown}\": {error}"),
        })?;
        render(&target, &shown, offset, window)
    })
    .await
}

fn open_regular(target: &Path, shown: &str) -> Result<File, Failure> {
    let describe = |error: std::io::Error| match error.kind() {
        ErrorKind::NotFound => format!("cannot read \"{shown}\": not found"),
        _ => format!("cannot read \"{shown}\": {error}"),
    };
    // Checked before opening: opening a FIFO would block.
    if !fs::metadata(target).map_err(describe)?.is_file() {
        return Err(format!("cannot read \"{shown}\": not a regular file"));
    }
    File::open(target).map_err(describe)
}

enum ScanError {
    Binary,
    NotUtf8,
    Aborted,
    Io(std::io::Error),
}

struct Window {
    lines: Vec<(u64, String)>,
    total_lines: u64,
    capped: bool,
}

/// Collects the requested lines while still counting every line, holding at most
/// one chunk and one bounded line in memory whatever the file's size.
struct Collector {
    offset: u64,
    limit: usize,
    window: Window,
    bytes: usize,
    line: Vec<u8>,
}

/// Enough bytes to prove that a line is longer than `MAX_LINE_CHARS`.
const LINE_BUFFER: usize = (MAX_LINE_CHARS + 1) * 4;

impl Collector {
    fn extend(&mut self, segment: &[u8]) {
        let room = LINE_BUFFER.saturating_sub(self.line.len());
        self.line
            .extend_from_slice(&segment[..segment.len().min(room)]);
    }

    fn flush(&mut self) {
        let window = &mut self.window;
        window.total_lines += 1;
        if !window.capped && window.total_lines >= self.offset && window.lines.len() < self.limit {
            let mut bytes = self.line.as_slice();
            if bytes.len() < LINE_BUFFER {
                bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
            }
            // The buffer may end inside a character; the stream was validated.
            let text = match std::str::from_utf8(bytes) {
                Ok(text) => text,
                Err(error) => {
                    std::str::from_utf8(&bytes[..error.valid_up_to()]).unwrap_or_default()
                }
            };
            let text = match text.char_indices().nth(MAX_LINE_CHARS) {
                Some((end, _)) => format!(
                    "{}... (line truncated to {MAX_LINE_CHARS} chars)",
                    &text[..end]
                ),
                None => text.to_string(),
            };
            let cost = text.len() + usize::from(!window.lines.is_empty());
            if self.bytes + cost > MAX_BYTES {
                window.capped = true;
            } else {
                self.bytes += cost;
                window.lines.push((window.total_lines, text));
            }
        }
        self.line.clear();
    }
}

/// Validates UTF-8 across chunk boundaries. `carry` holds a split character.
fn validate_utf8(carry: &mut Vec<u8>, chunk: &[u8]) -> bool {
    let mut rest = chunk;
    while !carry.is_empty() {
        let Some((&byte, tail)) = rest.split_first() else {
            return true;
        };
        carry.push(byte);
        rest = tail;
        match std::str::from_utf8(carry) {
            Ok(_) => carry.clear(),
            Err(error) if error.error_len().is_some() => return false,
            Err(_) => {}
        }
    }
    match std::str::from_utf8(rest) {
        Ok(_) => true,
        Err(error) if error.error_len().is_some() => false,
        Err(error) => {
            carry.extend_from_slice(&rest[error.valid_up_to()..]);
            true
        }
    }
}

/// Fills `buffer` as far as the source allows.
fn read_chunk(source: &mut impl Read, buffer: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match source.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

fn scan(
    mut source: impl Read,
    offset: u64,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Window, ScanError> {
    let mut collector = Collector {
        offset,
        limit,
        window: Window {
            lines: Vec::new(),
            total_lines: 0,
            capped: false,
        },
        bytes: 0,
        line: Vec::new(),
    };
    let mut buffer = vec![0u8; CHUNK];
    let mut carry = Vec::new();
    let mut first = true;
    loop {
        if cancel.is_cancelled() {
            return Err(ScanError::Aborted);
        }
        let count = read_chunk(&mut source, &mut buffer).map_err(ScanError::Io)?;
        if count == 0 {
            break;
        }
        let mut chunk = &buffer[..count];
        if first && chunk[..chunk.len().min(BINARY_SAMPLE)].contains(&0) {
            return Err(ScanError::Binary);
        }
        if !validate_utf8(&mut carry, chunk) {
            return Err(ScanError::NotUtf8);
        }
        if first {
            chunk = chunk.strip_prefix(b"\xef\xbb\xbf").unwrap_or(chunk);
            first = false;
        }
        let mut pieces = chunk.split(|&byte| byte == b'\n').peekable();
        while let Some(piece) = pieces.next() {
            collector.extend(piece);
            if pieces.peek().is_some() {
                collector.flush();
            }
        }
    }
    if !carry.is_empty() {
        return Err(ScanError::NotUtf8);
    }
    if !collector.line.is_empty() {
        collector.flush();
    }
    Ok(collector.window)
}

fn render(target: &Path, shown: &str, offset: u64, window: Window) -> Result<ToolOutput, Failure> {
    let total = window.total_lines;
    if !window.capped && offset > total && !(total == 0 && offset == 1) {
        return Err(format!(
            "offset {offset} is out of range for \"{shown}\" ({total} lines)"
        ));
    }
    let end = window
        .lines
        .last()
        .map_or(offset - 1, |(number, _)| *number);
    let footer = if window.capped {
        format!(
            "(Output capped. Showing lines {offset}-{end}. Use offset={} to continue.)",
            end + 1
        )
    } else if end < total {
        format!(
            "(Showing lines {offset}-{end} of {total}. Use offset={} to continue.)",
            end + 1
        )
    } else {
        format!("(End of file - total {total} lines)")
    };
    let mut body: String = window
        .lines
        .iter()
        .map(|(number, text)| format!("{number}: {text}\n"))
        .collect();
    if !body.is_empty() {
        body.push('\n');
    }
    body.push_str(&footer);
    let mut output = ToolOutput::text(format!(
        "<path>{shown}</path>\n<type>file</type>\n<content>\n{body}\n</content>"
    ));
    // dsh's metadata also repeated every line; the text above already holds
    // them, and transcripts are kept in memory and on disk.
    let mut details = json!({
        "path": shown,
        "offset": offset,
        "lineCount": window.lines.len(),
        "totalLines": total,
    });
    if let Some(extension) = target.extension() {
        details["lang"] = json!(extension.to_string_lossy().to_lowercase());
    }
    output.details = Some(details);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hands out a few bytes at a time, to split characters and lines.
    struct Trickle<'a>(&'a [u8]);

    impl Read for Trickle<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let count = self.0.len().min(1).min(buffer.len());
            buffer[..count].copy_from_slice(&self.0[..count]);
            self.0 = &self.0[count..];
            Ok(count)
        }
    }

    #[test]
    fn utf8_is_validated_across_chunk_boundaries() {
        let text = "日本語のテキスト\r\n二行目 🎉\n".as_bytes();
        for split in 0..text.len() {
            let mut carry = Vec::new();
            assert!(validate_utf8(&mut carry, &text[..split]), "{split}");
            assert!(validate_utf8(&mut carry, &text[split..]), "{split}");
            assert!(carry.is_empty());
        }
        let mut carry = Vec::new();
        assert!(!validate_utf8(&mut carry, b"ok \xff"));
        let mut carry = Vec::new();
        assert!(validate_utf8(&mut carry, b"\xe6"));
        assert!(!validate_utf8(&mut carry, b"x"));
    }

    #[test]
    fn short_reads_give_the_same_lines() {
        let window = scan(
            Trickle("a\r\né\n\nz".as_bytes()),
            1,
            10,
            &CancellationToken::new(),
        )
        .ok()
        .unwrap();
        assert_eq!(window.total_lines, 4);
        let lines: Vec<&str> = window.lines.iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(lines, ["a", "é", "", "z"]);
    }
}
