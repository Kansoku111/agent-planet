//! The hunk list `write` and `edit` put in `details`: one entry per changed
//! region with three lines of context, in the shape of dsh's diff metadata.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use similar::{Algorithm, ChangeTag, TextDiff};

const CONTEXT: usize = 3;

/// Diffing two unrelated large files is quadratic; past this the diff gets
/// coarser instead of stalling the tool call.
const DEADLINE: Duration = Duration::from_secs(1);

/// Both texts are LF-normalized. `oldText` is `null` for a pure insertion.
pub(crate) fn hunks(path: &str, before: &str, after: &str) -> Vec<Value> {
    let diff = TextDiff::configure()
        .algorithm(Algorithm::Myers)
        .timeout(DEADLINE)
        .diff_lines(before, after);
    diff.grouped_ops(CONTEXT)
        .iter()
        .map(|group| {
            let mut old = Vec::new();
            let mut new = Vec::new();
            for change in group.iter().flat_map(|op| diff.iter_changes(op)) {
                let line = change.value();
                let line = line.strip_suffix('\n').unwrap_or(line);
                match change.tag() {
                    ChangeTag::Delete => old.push(line),
                    ChangeTag::Insert => new.push(line),
                    ChangeTag::Equal => {
                        old.push(line);
                        new.push(line);
                    }
                }
            }
            let old_text = (!old.is_empty()).then(|| old.join("\n"));
            json!({ "path": path, "oldText": old_text, "newText": new.join("\n") })
        })
        .collect()
}

/// The display path stamped on hunks.
pub(crate) fn hunks_for(path: &Path, before: &str, after: &str) -> Vec<Value> {
    hunks(&crate::paths::show(path), before, after)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separate_changes_become_separate_hunks() {
        let before: String = (1..=30).map(|n| format!("line {n}\n")).collect();
        let after = before
            .replace("line 3\n", "three\n")
            .replace("line 25\n", "twenty five\n");
        let hunks = hunks("f", &before, &after);
        assert_eq!(hunks.len(), 2);
        assert_eq!(
            hunks[0]["oldText"],
            "line 1\nline 2\nline 3\nline 4\nline 5\nline 6"
        );
        assert_eq!(
            hunks[0]["newText"],
            "line 1\nline 2\nthree\nline 4\nline 5\nline 6"
        );
        assert_eq!(hunks[1]["path"], "f");
    }

    #[test]
    fn insertion_into_empty_text_has_no_old_side() {
        let hunks = hunks("f", "", "a\nb\n");
        assert_eq!(hunks.len(), 1);
        assert!(hunks[0]["oldText"].is_null());
        assert_eq!(hunks[0]["newText"], "a\nb");
    }

    #[test]
    fn identical_texts_have_no_hunks() {
        assert!(hunks("f", "same\n", "same\n").is_empty());
    }
}
