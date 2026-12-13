//! `grep`: ripgrep's own libraries with its default rules (ignore files apply,
//! hidden and binary files are skipped, `include` overrides ignore rules),
//! producing dsh's grouped output.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use ad_core::{CancellationToken, Tool, ToolContext, ToolOutput, ToolSpec};
use async_trait::async_trait;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkMatch};
use ignore::overrides::OverrideBuilder;
use ignore::{WalkBuilder, WalkState};
use serde_json::{Value, json};

use crate::args::{Args, invalid};
use crate::search::{self, Root, Stop};
use crate::{Failure, blocking, finish, paths};

pub(crate) const GUIDANCE: &str = "Use the grep tool — not shell grep or rg — to search file contents. Start in the relevant directory with an appropriate include filter, then expand only as needed. Omit include when unused; do not pass an empty string. Partial results do not establish absence: narrow the search instead of repeating the same broad request. Use read on a matched file when you need surrounding context.";

const MAX_SHOWN: usize = 250;
const MAX_LINE_BYTES: usize = 2000;
/// The search stops here and reports a partial result.
const MAX_COLLECTED: usize = 5000;
const MAX_COLLECTED_BYTES: usize = 1024 * 1024;
const MAX_DETAILS_BYTES: usize = 64 * 1024;
/// The longest line a file may have to be searched. A line is read whole, so a file of one
/// huge line (minified JSON of gigabytes) would otherwise take that much memory of the app.
const MAX_LINE_BUFFER: usize = 64 * 1024 * 1024;

pub struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "grep".into(),
            description: format!(
                "Search file contents with a ripgrep regular expression. Returns matching lines with line numbers, grouped by file. Returns up to {MAX_SHOWN} matches; a larger result reports how many were found. If the search output limit is reached, it returns explicitly partial results with an unknown total; narrow the search to continue."
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Regular expression to search for (ripgrep syntax)." },
                    "path": { "type": "string", "description": "File or directory to search. Defaults to the session workspace; a relative path resolves against it." },
                    "include": { "type": "string", "description": "One glob filter for which files to search (e.g. \"*.ts\", \"*.{js,jsx}\"). Not a list; negation is not supported." },
                },
                "required": ["pattern"],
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
        finish(run(arguments, ctx.cwd.clone(), cancel).await)
    }
}

/// `include` is one positive glob; a comma is allowed only inside braces.
fn check_include(include: &str) -> Result<(), Failure> {
    if include.trim().is_empty() {
        return Err(invalid("include must be a non-empty glob when given"));
    }
    if include.starts_with('!') {
        return Err(invalid(
            "include must be a positive glob filter; negated patterns (\"!…\") are not supported",
        ));
    }
    let mut depth = 0u32;
    for c in include.chars() {
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                return Err(invalid(
                    "include must be one glob, not a comma-separated list (use {a,b} alternation instead)",
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

async fn run(
    arguments: Value,
    cwd: PathBuf,
    cancel: CancellationToken,
) -> Result<ToolOutput, Failure> {
    let args = Args::new(&arguments)?;
    // Whitespace is a legitimate expression, so only emptiness is refused.
    let pattern = args.str("pattern")?.to_string();
    if pattern.is_empty() {
        return Err(invalid("pattern must be a non-empty string"));
    }
    let path = args.optional_path("path")?.map(str::to_string);
    let include = args
        .optional_str("include")?
        .filter(|include| !include.is_empty())
        .map(str::to_string);
    if let Some(include) = &include {
        check_include(include)?;
    }
    blocking(move || {
        let matcher = RegexMatcherBuilder::new()
            .line_terminator(Some(b'\n'))
            .build(&pattern)
            .map_err(|error| format!("grep pattern rejected by ripgrep: {error}"))?;
        let root = search::root(&cwd, path.as_deref(), "grep")?;
        let stop = Stop::new(cancel);
        let (files, skipped) = walk(&root, &matcher, include.as_deref(), &stop, MAX_LINE_BUFFER)?;
        stop.check("grep")?;
        Ok(render(files, stop.is_full(), &skipped))
    })
    .await
}

struct Match {
    line_number: u64,
    line: String,
}

struct FileMatches {
    path: PathBuf,
    shown: String,
    matches: Vec<Match>,
}

#[derive(Default)]
struct Totals {
    matches: AtomicUsize,
    bytes: AtomicUsize,
}

struct Collect<'a> {
    stop: &'a Stop,
    totals: &'a Totals,
    matches: Vec<Match>,
}

impl Sink for Collect<'_> {
    type Error = io::Error;

    fn matched(&mut self, _searcher: &Searcher, found: &SinkMatch<'_>) -> Result<bool, io::Error> {
        if self.stop.halted() {
            return Ok(false);
        }
        let mut bytes = found.bytes();
        if let Some(rest) = bytes.strip_suffix(b"\n") {
            bytes = rest.strip_suffix(b"\r").unwrap_or(rest);
        }
        let line = preview(bytes);
        if self.totals.matches.fetch_add(1, Ordering::Relaxed) >= MAX_COLLECTED
            || self.totals.bytes.fetch_add(line.len(), Ordering::Relaxed) >= MAX_COLLECTED_BYTES
        {
            self.stop.fill();
            return Ok(false);
        }
        self.matches.push(Match {
            line_number: found.line_number().unwrap_or(0),
            line,
        });
        Ok(true)
    }
}

fn preview(bytes: &[u8]) -> String {
    let Ok(line) = std::str::from_utf8(bytes) else {
        return "(line is not valid UTF-8)".into();
    };
    if line.len() <= MAX_LINE_BYTES {
        return line.to_string();
    }
    let mut end = MAX_LINE_BYTES;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{} (line truncated)", &line[..end])
}

/// Lets a long search of a file without matches be interrupted.
struct Interruptible<'a> {
    file: File,
    stop: &'a Stop,
}

impl Read for Interruptible<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.stop.halted() {
            return Err(io::Error::other("search stopped"));
        }
        self.file.read(buffer)
    }
}

fn searcher(explicit: bool, line_limit: usize) -> Searcher {
    SearcherBuilder::new()
        .line_number(true)
        .heap_limit(Some(line_limit))
        // A file named directly is searched even if binary; found files are not.
        .binary_detection(if explicit {
            BinaryDetection::convert(0)
        } else {
            BinaryDetection::quit(0)
        })
        .build()
}

/// The files with matches, and those skipped for a line over `line_limit`.
fn walk(
    root: &Root,
    matcher: &RegexMatcher,
    include: Option<&str>,
    stop: &Stop,
    line_limit: usize,
) -> Result<(Vec<FileMatches>, Vec<String>), Failure> {
    let mut builder = WalkBuilder::new(&root.start);
    builder
        .add_custom_ignore_filename(".rgignore")
        .threads(search::threads());
    if let Some(include) = include {
        let reject = |error: ignore::Error| format!("grep pattern rejected by ripgrep: {error}");
        let mut overrides = OverrideBuilder::new(&root.cwd);
        overrides.add(include).map_err(reject)?;
        builder.overrides(overrides.build().map_err(reject)?);
    }

    let totals = Totals::default();
    let results = Mutex::new(Vec::new());
    let failure = Mutex::new(None);
    let skipped = Mutex::new(Vec::new());
    builder.build_parallel().run(|| {
        // Each worker has its own searcher and reuses its buffers.
        let mut walked = searcher(false, line_limit);
        let (totals, results, failure, skipped) = (&totals, &results, &failure, &skipped);
        Box::new(move |entry| {
            if stop.halted() {
                return WalkState::Quit;
            }
            let Ok(entry) = entry else {
                return WalkState::Continue;
            };
            let explicit = entry.depth() == 0;
            let kind = entry.file_type();
            // A named path may be a link to a file; found links are skipped.
            // Only regular files: opening a FIFO would block.
            let searchable = if explicit {
                entry.path().is_file()
            } else {
                kind.is_some_and(|kind| kind.is_file())
            };
            if !searchable {
                return WalkState::Continue;
            }
            let mut sink = Collect {
                stop,
                totals,
                matches: Vec::new(),
            };
            let searched = File::open(entry.path()).and_then(|file| {
                let reader = Interruptible { file, stop };
                if explicit {
                    searcher(true, line_limit).search_reader(matcher, reader, &mut sink)
                } else {
                    walked.search_reader(matcher, reader, &mut sink)
                }
            });
            if let Err(error) = &searched
                && error.to_string().contains("configured allocation limit")
            {
                // Skipped whole, and said so: matches before the long line are not all.
                sink.matches.clear();
                skipped
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(paths::relative_display(entry.path(), &root.cwd));
            } else if let Err(error) = searched
                && explicit
                && !stop.halted()
            {
                *failure
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error.to_string());
            }
            if !sink.matches.is_empty() {
                results
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(FileMatches {
                        path: entry.path().to_path_buf(),
                        shown: paths::relative_display(entry.path(), &root.cwd),
                        matches: sink.matches,
                    });
            }
            WalkState::Continue
        })
    });

    if let Some(reason) = failure
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
    {
        return Err(format!(
            "grep search failed: \"{}\": {reason}",
            paths::show(&root.start)
        ));
    }
    let mut files = results
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Workers finish in any order; sorted output is the same on every run.
    files.sort_by(|a, b| Path::cmp(&a.path, &b.path));
    let mut skipped = skipped
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    skipped.sort();
    Ok((files, skipped))
}

fn render(files: Vec<FileMatches>, partial: bool, skipped: &[String]) -> ToolOutput {
    let total: usize = files.iter().map(|file| file.matches.len()).sum();
    let mut left = MAX_SHOWN;
    let mut sections = Vec::new();
    let mut groups = Vec::new();
    for file in &files {
        if left == 0 {
            break;
        }
        let shown = &file.matches[..file.matches.len().min(left)];
        left -= shown.len();
        let rows: Vec<String> = shown
            .iter()
            .map(|found| format!("Line {}: {}", found.line_number, found.line))
            .collect();
        sections.push(format!("{}\n{}", file.shown, rows.join("\n")));
        groups.push(json!({
            "path": file.shown,
            "matches": shown.iter().map(|found| json!({ "lineNumber": found.line_number, "line": found.line })).collect::<Vec<_>>(),
        }));
    }
    let shown = MAX_SHOWN - left;
    let body = sections.join("\n\n");
    let text = if partial {
        search::partial_text(&body, shown, "matches")
    } else if total == 0 {
        "No matches found".to_string()
    } else if total <= MAX_SHOWN {
        let noun = if total == 1 { "match" } else { "matches" };
        format!("Found {total} {noun}\n\n{body}")
    } else {
        format!(
            "Found {shown} of {total} matches\n\n{body}\n\n(The complete result could not be saved; narrow pattern, path, or include to see more.)"
        )
    };
    let text = match skipped {
        [] => text,
        skipped => format!(
            "{text}\n\n(Not searched, a line longer than {} MB: {})",
            MAX_LINE_BUFFER / (1024 * 1024),
            skipped.join(", ")
        ),
    };
    let mut output = ToolOutput::text(text);
    output.details = Some(if partial {
        json!({ "partial": true })
    } else {
        let mut truncated = total > shown;
        let mut bytes = 0;
        let keep = groups
            .iter()
            .take_while(|group| {
                bytes += group.to_string().len() + 1;
                bytes <= MAX_DETAILS_BYTES
            })
            .count();
        if keep < groups.len() {
            groups.truncate(keep.max(1));
            truncated = true;
        }
        json!({ "shape": "matches", "files": groups, "truncated": truncated, "total": total })
    });
    // Preserve matches already collected beyond the UI's first 250, without relaxing the
    // search limits. Partial results still say so, even in the archived version.
    if total > shown
        && let Some(details) = output.details.as_mut()
    {
        use std::fmt::Write as _;
        let mut body = String::new();
        'groups: for file in &files {
            let _ = writeln!(body, "{}", file.shown);
            for found in &file.matches {
                let _ = writeln!(body, "Line {}: {}", found.line_number, found.line);
                if body.len() > MAX_COLLECTED_BYTES {
                    break 'groups;
                }
            }
        }
        if body.len() <= MAX_COLLECTED_BYTES {
            let mut full = if partial {
                search::partial_text(&body, total, "matches")
            } else {
                format!("Found {total} matches\n\n{body}")
            };
            if !skipped.is_empty() {
                full.push_str(&format!("\n(Not searched: {})", skipped.join(", ")));
            }
            details["archiveText"] = Value::String(full);
        } else {
            details["archiveIncomplete"] = Value::Bool(true);
        }
    }
    if let (false, Some(details)) = (skipped.is_empty(), output.details.as_mut()) {
        details["skipped"] = json!(skipped);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(output: &ToolOutput) -> String {
        match &output.content[0] {
            ad_core::ContentBlock::Text { text, .. } => text.clone(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_file_with_a_line_too_long_is_skipped_and_said_to_be() {
        let folder = std::env::temp_dir().join(format!("ad-grep-long-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("long.json"),
            format!("needle {}\n", "x".repeat(5000)),
        )
        .unwrap();
        std::fs::write(folder.join("short.txt"), "a\nneedle here\nb\n").unwrap();
        let cwd = folder.to_string_lossy().into_owned();
        let root = search::root(Path::new(&cwd), None, "grep").unwrap();
        let matcher = RegexMatcherBuilder::new()
            .line_terminator(Some(b'\n'))
            .build("needle")
            .unwrap();
        let stop = Stop::new(CancellationToken::new());

        let (files, skipped) = walk(&root, &matcher, None, &stop, 1024).unwrap();
        assert_eq!(skipped, ["long.json"]);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].matches[0].line_number, 2);
        let output = render(files, false, &skipped);
        let text = text_of(&output);
        assert!(text.starts_with("Found 1 match"), "{text}");
        assert!(
            text.contains("Not searched") && text.contains("long.json"),
            "{text}"
        );
        assert_eq!(output.details.unwrap()["skipped"], json!(["long.json"]));

        // Under the real limit both are searched, as before.
        let (files, skipped) = walk(&root, &matcher, None, &stop, MAX_LINE_BUFFER).unwrap();
        assert!(skipped.is_empty());
        assert_eq!(files.len(), 2);
        assert!(!text_of(&render(files, false, &skipped)).contains("Not searched"));
        let _ = std::fs::remove_dir_all(&folder);
    }
}
