//! What `glob` and `grep` share: the search root, the time limit, and the text
//! for a search that had to stop early.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ad_core::CancellationToken;

use crate::{ABORTED, Failure, paths};

/// dsh's budget for one search.
const TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) struct Stop {
    cancel: CancellationToken,
    deadline: Instant,
    full: AtomicBool,
}

impl Stop {
    pub fn new(cancel: CancellationToken) -> Self {
        Stop {
            cancel,
            deadline: Instant::now() + TIMEOUT,
            full: AtomicBool::new(false),
        }
    }

    /// The result limit was reached; what was collected is partial.
    pub fn fill(&self) {
        self.full.store(true, Ordering::Relaxed);
    }

    pub fn is_full(&self) -> bool {
        self.full.load(Ordering::Relaxed)
    }

    pub fn halted(&self) -> bool {
        self.is_full() || self.cancel.is_cancelled() || Instant::now() >= self.deadline
    }

    /// Why an unfinished search is an error rather than a partial result.
    pub fn check(&self, tool: &str) -> Result<(), Failure> {
        if self.cancel.is_cancelled() {
            return Err(ABORTED.into());
        }
        if !self.is_full() && Instant::now() >= self.deadline {
            return Err(format!(
                "{tool} was aborted before completion (it did not finish within {} seconds); narrow the pattern or path and retry",
                TIMEOUT.as_secs()
            ));
        }
        Ok(())
    }
}

pub(crate) struct Root {
    /// The workspace, which relative globs and result paths are anchored at.
    pub cwd: PathBuf,
    /// Where the search starts, spelled consistently with `cwd`.
    pub start: PathBuf,
    pub is_dir: bool,
}

pub(crate) fn root(cwd: &Path, requested: Option<&str>, tool: &str) -> Result<Root, Failure> {
    // A `\\?\` workspace would not share a prefix with an ordinary absolute path.
    let cwd = paths::spell(dunce::simplified(cwd), ".")?;
    let start = match requested {
        Some(path) => paths::spell(&cwd, path)?,
        None => cwd.clone(),
    };
    let info = std::fs::metadata(&start).map_err(|error| {
        let reason = match error.kind() {
            std::io::ErrorKind::NotFound => "not found".to_string(),
            _ => error.to_string(),
        };
        format!(
            "{tool} search failed: \"{}\": {reason}",
            paths::show(&start)
        )
    })?;
    Ok(Root {
        cwd,
        start,
        is_dir: info.is_dir(),
    })
}

pub(crate) fn threads() -> usize {
    std::thread::available_parallelism()
        .map_or(2, |count| count.get())
        .min(12)
}

pub(crate) fn partial_text(body: &str, shown: usize, noun: &str) -> String {
    let mut parts = vec![
        "Partial search: output limit reached; the search was stopped before completion. The total is unknown, and no complete result was saved.".to_string(),
        "Narrow pattern, path, or include and search again. Do not infer that a file or match is absent from these partial results.".to_string(),
        format!("Showing {shown} retained {noun}."),
    ];
    if !body.is_empty() {
        parts.push(body.to_string());
    }
    parts.join("\n\n")
}
