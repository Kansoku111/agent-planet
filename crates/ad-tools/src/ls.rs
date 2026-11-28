//! `ls`: the direct children of a directory. dsh had no such tool; the output
//! uses the envelope of `read` and the limits of pi's `ls`.

use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

use ad_core::{CancellationToken, Tool, ToolContext, ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::args::Args;
use crate::{ABORTED, Failure, blocking, finish, paths};

const DEFAULT_LIMIT: u64 = 500;
const MAX_BYTES: usize = 50 * 1024;
/// A directory with more entries than this is not read to its end.
const MAX_SCANNED: usize = 100_000;

pub struct LsTool;

#[async_trait]
impl Tool for LsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ls".into(),
            description: format!(
                "List the files and directories directly inside a directory, including hidden ones, sorted by name. Directory names end with \"/\". Returns up to {DEFAULT_LIMIT} entries unless limit is given."
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Directory to list. Defaults to the working directory; a relative path resolves against it." },
                    "limit": { "type": "number", "description": format!("Maximum number of entries to return. Defaults to {DEFAULT_LIMIT}.") },
                },
                "required": [],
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
    let path = args.optional_path("path")?.unwrap_or(".").to_string();
    let limit = args
        .optional_positive_integer("limit")?
        .unwrap_or(DEFAULT_LIMIT) as usize;
    blocking(move || {
        list(
            &paths::real_path(&paths::spell(&cwd, &path)?)?,
            limit,
            &cancel,
        )
    })
    .await
}

fn list(
    target: &std::path::Path,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<ToolOutput, Failure> {
    let shown = paths::show(target);
    let describe = |error: std::io::Error| match error.kind() {
        ErrorKind::NotFound => format!("cannot list \"{shown}\": not found"),
        _ => format!("cannot list \"{shown}\": {error}"),
    };
    if !fs::metadata(target).map_err(describe)?.is_dir() {
        return Err(format!("cannot list \"{shown}\": not a directory"));
    }
    let mut names = Vec::new();
    let mut stopped = false;
    for entry in fs::read_dir(target).map_err(describe)? {
        if cancel.is_cancelled() {
            return Err(ABORTED.into());
        }
        if names.len() == MAX_SCANNED {
            stopped = true;
            break;
        }
        let entry = entry.map_err(describe)?;
        let mut name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = entry.file_type().is_ok_and(|kind| {
            // A link counts as what it points at.
            kind.is_dir() || (kind.is_symlink() && entry.path().is_dir())
        });
        if is_dir {
            name.push('/');
        }
        names.push(name);
    }
    names.sort_by_cached_key(|name| (name.to_lowercase(), name.clone()));

    let total = names.len();
    let mut shown_names: Vec<&str> = Vec::new();
    let mut bytes = 0;
    for name in names.iter().take(limit) {
        bytes += name.len() + 1;
        if bytes > MAX_BYTES {
            break;
        }
        shown_names.push(name);
    }
    let count = shown_names.len();
    let footer = if stopped {
        format!(
            "(Showing {count} entries. The directory has more than {MAX_SCANNED} entries; use glob with a specific pattern.)"
        )
    } else if count < total {
        format!(
            "(Showing {count} of {total} entries. Use a larger limit, or glob with a specific pattern.)"
        )
    } else if total == 1 {
        "(1 entry)".to_string()
    } else {
        format!("({total} entries)")
    };
    let body = if shown_names.is_empty() {
        footer
    } else {
        format!("{}\n\n{footer}", shown_names.join("\n"))
    };
    let mut output = ToolOutput::text(format!(
        "<path>{shown}</path>\n<type>directory</type>\n<content>\n{body}\n</content>"
    ));
    output.details =
        Some(json!({ "path": shown, "total": total, "truncated": stopped || count < total }));
    Ok(output)
}
