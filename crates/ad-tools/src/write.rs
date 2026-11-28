//! `write`: create or fully replace a text file.

use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;

use ad_core::{CancellationToken, Tool, ToolContext, ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::args::Args;
use crate::{ABORTED, Failure, atomic, blocking, diff, finish, paths};

pub(crate) const GUIDANCE: &str =
    "Read an existing file before overwriting it with write and prefer edit for targeted changes.";

/// Above this size an overwrite reports no diff.
const DIFF_BASIS_MAX_BYTES: u64 = 10 * 1024 * 1024;

pub struct WriteTool;

#[async_trait]
impl Tool for WriteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write".into(),
            description: "Create or fully replace a UTF-8 text file.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "file_path": {
                        "type": "string",
                        "description": "Path to write; a relative path resolves against the working directory. Provide `file_path` before `content` in the arguments.",
                    },
                    "content": { "type": "string", "description": "Full UTF-8 text content to write." },
                },
                "required": ["file_path", "content"],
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
    let content = args.str("content")?.to_string();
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
    blocking(move || replace(&ctx, &spelled, &target, &content, &cancel)).await
}

fn replace(
    ctx: &ToolContext,
    spelled: &Path,
    target: &Path,
    content: &str,
    cancel: &CancellationToken,
) -> Result<ToolOutput, Failure> {
    // Before anything, so a cancelled call does not even create folders.
    if cancel.is_cancelled() {
        return Err(ABORTED.into());
    }
    let shown = paths::show(target);
    let existing = match fs::metadata(target) {
        Ok(info) if info.is_file() => Some(info),
        Ok(_) => return Err(format!("cannot write \"{shown}\": not a regular file")),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(format!("cannot write \"{shown}\": {error}")),
    };
    let before = existing
        .as_ref()
        .filter(|info| {
            info.len() < DIFF_BASIS_MAX_BYTES && (content.len() as u64) < DIFF_BASIS_MAX_BYTES
        })
        .and_then(|_| diff_basis(target));
    commit(
        ctx,
        spelled,
        target,
        content.as_bytes(),
        existing.as_ref(),
        cancel,
    )
    .map_err(|error| commit_failure("write", &shown, error))?;

    let operation = if existing.is_some() {
        "update"
    } else {
        "create"
    };
    let verb = if existing.is_some() {
        "Updated"
    } else {
        "Created"
    };
    let diffs = before
        .map(|before| diff::hunks_for(target, &before, &content.replace("\r\n", "\n")))
        .unwrap_or_default();
    let mut output = ToolOutput::text(format!(
        "<path>{shown}</path>\n<type>file</type>\n<content>\n{verb} file\n</content>"
    ));
    output.details = Some(json!({ "operation": operation, "path": shown, "diffs": diffs }));
    Ok(output)
}

/// The previous text, when it is text; a diff is optional, the write is not.
fn diff_basis(target: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    fs::File::open(target)
        .ok()?
        .take(DIFF_BASIS_MAX_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.contains(&0) {
        return None;
    }
    Some(String::from_utf8(bytes).ok()?.replace("\r\n", "\n"))
}

pub(crate) fn commit_failure(verb: &str, shown: &str, error: Failure) -> Failure {
    if error == ABORTED {
        error
    } else {
        format!("cannot {verb} \"{shown}\": {error}")
    }
}

/// Writes atomically, checking cancellation and permission once more right
/// before the change becomes visible. The second resolution narrows the window
/// in which a concurrently created link could redirect the write.
pub(crate) fn commit(
    ctx: &ToolContext,
    spelled: &Path,
    target: &Path,
    content: &[u8],
    existing: Option<&fs::Metadata>,
    cancel: &CancellationToken,
) -> Result<(), Failure> {
    atomic::write(target, content, existing, || {
        if cancel.is_cancelled() {
            return Err(ABORTED.into());
        }
        if paths::real_path(spelled)? != target {
            return Err("the path changed while the file was being written; retry".into());
        }
        paths::check_write(ctx, target)
    })
}
