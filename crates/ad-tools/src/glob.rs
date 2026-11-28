//! `glob`: files whose paths match a pattern, as `rg --files --no-ignore
//! --hidden --sort=modified --glob=<pattern>` listed them for dsh.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use ad_core::{CancellationToken, Tool, ToolContext, ToolOutput, ToolSpec};
use async_trait::async_trait;
use ignore::overrides::{Override, OverrideBuilder};
use ignore::{WalkBuilder, WalkState};
use serde_json::{Value, json};

use crate::args::{Args, invalid};
use crate::search::{self, Root, Stop};
use crate::{Failure, blocking, finish, paths};

pub(crate) const GUIDANCE: &str = "Use the glob tool — not shell find — to discover files by path pattern. Start with a relevant directory and a specific filename or extension pattern; expand only as needed. A bare * searches recursively, not just the root. Discover a path before assuming it exists. Partial results do not establish absence: narrow the search instead of repeating the same broad request.";

const MAX_RESULTS: usize = 100;
/// Sorting needs every match in memory.
const MAX_COLLECTED: usize = 100_000;
const MAX_DETAILS_BYTES: usize = 64 * 1024;
/// Version control stores are never listed, even when searched directly.
const VCS: [&str; 6] = [".git", ".svn", ".hg", ".bzr", ".jj", ".sl"];

pub struct GlobTool;

#[async_trait]
impl Tool for GlobTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "glob".into(),
            description: format!(
                "Find files, not directories, whose paths match a glob pattern, including hidden and ignored files. Returns up to {MAX_RESULTS} paths in modification-time order; a larger result keeps the first paths and reports the total. If the search limit is reached, it returns explicitly partial results with an unknown total; narrow the search to continue."
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Glob pattern to match file paths against (e.g. \"**/*.ts\", \"src/**/*.test.js\"). A pattern with no \"/\" matches the basename at any depth, so \"*\" and \"*.ts\" both search the whole tree; include a separator to anchor the depth." },
                    "path": { "type": "string", "description": "Directory to search in. Defaults to the session workspace; a relative path resolves against it." },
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

async fn run(
    arguments: Value,
    cwd: PathBuf,
    cancel: CancellationToken,
) -> Result<ToolOutput, Failure> {
    let args = Args::new(&arguments)?;
    let pattern = args
        .non_blank("pattern")
        .map_err(|_| invalid("pattern must be a non-empty string"))?
        .to_string();
    let path = args.optional_path("path")?.map(str::to_string);
    blocking(move || {
        let root = search::root(&cwd, path.as_deref(), "glob")?;
        let stop = Stop::new(cancel);
        let found = walk(&root, &pattern, path.is_some(), &stop, MAX_COLLECTED)?;
        stop.check("glob")?;
        Ok(render(found, stop.is_full()))
    })
    .await
}

fn overrides(base: &Path, globs: &[String]) -> Result<Override, Failure> {
    let reject = |error: ignore::Error| format!("glob pattern rejected by ripgrep: {error}");
    let mut builder = OverrideBuilder::new(base);
    for glob in globs {
        builder.add(glob).map_err(reject)?;
    }
    builder.build().map_err(reject)
}

/// The leading directories a pattern names literally: nothing outside them can
/// match, so the walk need not enter anything else.
fn literal_directories(pattern: &str) -> Vec<String> {
    if pattern.starts_with('!') {
        return Vec::new();
    }
    let mut parts: Vec<&str> = pattern.split('/').collect();
    parts.pop();
    parts
        .into_iter()
        .take_while(|part| {
            !matches!(*part, "" | "." | "..")
                && !part.contains(['*', '?', '[', ']', '{', '}', '\\'])
        })
        .map(str::to_string)
        .collect()
}

#[derive(Default)]
struct Found {
    /// Matches with the pattern anchored at the workspace, as ripgrep did.
    anchored: Vec<(SystemTime, PathBuf)>,
    /// Matches with the pattern anchored at `path`. Used only when `anchored`
    /// is empty: ripgrep answered "No files found" to `path: "src"` with
    /// `components/*.tsx`, which reads as "there are none".
    rooted: Vec<(SystemTime, PathBuf)>,
}

fn walk(
    root: &Root,
    pattern: &str,
    path_given: bool,
    stop: &Stop,
    max: usize,
) -> Result<Vec<String>, Failure> {
    let mut globs = vec![pattern.to_string()];
    for name in VCS {
        globs.push(format!("!**/{name}"));
        globs.push(format!("!**/{name}/**"));
    }
    let anchored = overrides(&root.cwd, &globs)?;
    let rooted = (path_given
        && root.is_dir
        && root.start != root.cwd
        && pattern.contains('/')
        && !pattern.starts_with('!'))
    .then(|| overrides(&root.start, &globs[..1]))
    .transpose()?;
    let prefix = if path_given {
        Vec::new()
    } else {
        literal_directories(pattern)
    };

    let mut builder = WalkBuilder::new(&root.start);
    builder
        .standard_filters(false)
        .follow_links(false)
        .threads(search::threads());
    {
        let anchored = anchored.clone();
        builder.filter_entry(move |entry| {
            if entry.depth() == 0 || !entry.file_type().is_some_and(|kind| kind.is_dir()) {
                return true;
            }
            if let Some(wanted) = prefix.get(entry.depth() - 1)
                && entry.file_name().to_str() != Some(wanted)
            {
                return false;
            }
            !anchored.matched(entry.path(), true).is_ignore()
        });
    }

    let found = Mutex::new(Found::default());
    let count = AtomicUsize::new(0);
    builder.build_parallel().run(|| {
        Box::new(|entry| {
            if stop.halted() {
                return WalkState::Quit;
            }
            // Unreadable folders are skipped rather than failing the search.
            let Ok(entry) = entry else {
                return WalkState::Continue;
            };
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                return WalkState::Continue;
            }
            let path = entry.path();
            let is_anchored = !anchored.matched(path, false).is_ignore();
            let is_rooted = !is_anchored
                && rooted.as_ref().is_some_and(|rooted| {
                    rooted.matched(path, false).is_whitelist() && !inside_vcs(path, &root.cwd)
                });
            if !is_anchored && !is_rooted {
                return WalkState::Continue;
            }
            if count.fetch_add(1, Ordering::Relaxed) >= max {
                stop.fill();
                return WalkState::Quit;
            }
            let modified = entry
                .metadata()
                .ok()
                .and_then(|info| info.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let mut found = found
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let list = if is_anchored {
                &mut found.anchored
            } else {
                &mut found.rooted
            };
            list.push((modified, path.to_path_buf()));
            WalkState::Continue
        })
    });

    let found = found
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut list = if found.anchored.is_empty() {
        found.rooted
    } else {
        found.anchored
    };
    // Oldest first, like `rg --sort=modified`.
    list.sort();
    Ok(list
        .into_iter()
        .map(|(_, path)| paths::relative_display(&path, &root.cwd))
        .collect())
}

fn inside_vcs(path: &Path, cwd: &Path) -> bool {
    path.strip_prefix(cwd)
        .unwrap_or(path)
        .components()
        .any(|part| {
            part.as_os_str()
                .to_str()
                .is_some_and(|name| VCS.contains(&name))
        })
}

fn render(mut found: Vec<String>, partial: bool) -> ToolOutput {
    let total = found.len();
    found.truncate(MAX_RESULTS);
    let body = found.join("\n");
    let text = if partial {
        search::partial_text(&body, found.len(), "paths")
    } else if total == 0 {
        "No files found".to_string()
    } else if total <= MAX_RESULTS {
        body
    } else {
        format!(
            "{body}\n\n(Showing {} of {total} paths. The complete result could not be saved; narrow pattern or path to see more.)",
            found.len()
        )
    };
    let mut output = ToolOutput::text(text);
    output.details = Some(if partial {
        json!({ "partial": true })
    } else {
        let mut truncated = total > found.len();
        let mut bytes = 0;
        let keep = found
            .iter()
            .take_while(|path| {
                bytes += path.len() + 3;
                bytes <= MAX_DETAILS_BYTES
            })
            .count();
        if keep < found.len() {
            found.truncate(keep.max(1));
            truncated = true;
        }
        json!({ "shape": "paths", "paths": found, "truncated": truncated, "total": total })
    });
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_directory_prefixes() {
        assert_eq!(literal_directories("src/web/**/*.ts"), ["src", "web"]);
        assert_eq!(literal_directories("src/*/a.ts"), ["src"]);
        assert!(literal_directories("**/*.ts").is_empty());
        assert!(literal_directories("*.ts").is_empty());
        assert!(literal_directories("/src/a").is_empty());
        assert!(literal_directories("!src/a").is_empty());
        assert!(literal_directories("{a,b}/c").is_empty());
    }

    #[test]
    fn stopping_at_the_limit_gives_an_explicitly_partial_result() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..20 {
            std::fs::write(dir.path().join(format!("{index}.txt")), "x").unwrap();
        }
        let root = search::root(dir.path(), None, "glob").unwrap();
        let stop = Stop::new(CancellationToken::new());
        let found = walk(&root, "*.txt", false, &stop, 5).unwrap();
        assert!(stop.is_full());
        assert!(found.len() <= 5);
        let output = render(found, true);
        let ad_core::ContentBlock::Text { text } = &output.content[0] else {
            panic!()
        };
        assert!(text.starts_with("Partial search: output limit reached"));
    }
}
