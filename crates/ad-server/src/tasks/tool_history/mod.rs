//! Rpi's result archive. Only an agent in the same session can ask this instance for a record.
//! Nothing here is included in the cross-conversation history search.

mod recall;
mod sources;
mod storage;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::Arc;

use ad_agent::ToolHistory;
use ad_core::{ContentBlock, ToolArchive, ToolResultMessage};
use async_trait::async_trait;
use serde_json::Value;

use super::{Store, blocking};
pub(super) use storage::delete;
use storage::{Entry, Files};

const MAX_TEXT: usize = ad_ptc::ARCHIVE_LIMIT;
const MAX_IMAGES: usize = 5 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct History {
    files: Files,
    ptc: bool,
    aggressive: bool,
}

impl History {
    pub(super) fn preview_hint(&self) -> Option<&'static str> {
        self.aggressive.then_some("Archived output over 2048 Unicode characters shows the first 1024 and last 512, plus up to 3 diagnostics. Print selectively.")
    }

    pub fn runner(
        sandbox: &Arc<ad_sandbox::SandboxRunner>,
        history: Option<&Self>,
    ) -> Arc<ad_sandbox::SandboxRunner> {
        if history.is_some() {
            Arc::new(sandbox.with_output_limit(MAX_TEXT))
        } else {
            sandbox.clone()
        }
    }

    pub fn open(
        store: &Store,
        session: &str,
        ptc: bool,
        policy: Option<ad_agent::PrunePolicy>,
    ) -> Option<Self> {
        Some(Self {
            files: Files::new(store.tool_history_path(session).ok()?),
            ptc,
            aggressive: policy == Some(super::run::LOCAL_AGGRESSIVE_PRUNE),
        })
    }
}

/// Skip the whole snapshot rather than advertise a redacted log as complete. Never archive
/// raw commands, arbitrary structured tool metadata or environment dumps as metadata.
fn sensitive(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "-----begin private key",
        " private key-----",
        "authorization:",
        "bearer ",
        "set-cookie:",
        "cookie:",
        "github_pat_",
        "ghp_",
        "sk-proj-",
        "sk-ant-",
        "xoxb-",
        "xoxp-",
    ]
    .iter()
    .any(|s| lower.contains(s))
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
            .any(|word| {
                (word.starts_with("sk-") && word.len() >= 20)
                    || (word.starts_with("akia") && word.len() == 20)
                    || (word.starts_with("eyj") && word.len() >= 24)
            })
        || lower.split(['=', ':']).any(|field| {
            let key = field
                .trim_end_matches([' ', '\t', '\'', '"'])
                .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
                .next()
                .unwrap_or_default();
            [
                "token",
                "password",
                "passwd",
                "secret",
                "api_key",
                "apikey",
                "api-key",
                "access_key_id",
                "authorization",
                "cookie",
            ]
            .iter()
            .any(|end| key.ends_with(end))
        })
}

fn private_path(path: &str) -> bool {
    let name = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    name.starts_with(".env")
        || name.starts_with("id_rsa")
        || name.starts_with("id_ed25519")
        || name.ends_with(".pem")
        || name.ends_with(".key")
        || matches!(
            name.as_str(),
            ".npmrc" | ".netrc" | "credentials" | "credentials.json" | "auth.json"
        )
}

/// Coordinates in the archived output, not the source file: one JS cell can print several
/// files, line numbers, or transformed text. These mirror recall.read's split_inclusive('\n').
struct Gap {
    from: usize,
    lines: usize,
    offset: usize,
}

impl Gap {
    fn new(head: &str, omitted: &str) -> Self {
        Self {
            from: head.matches('\n').count() + 1,
            lines: omitted.split_inclusive('\n').count(),
            offset: head.rsplit('\n').next().unwrap_or_default().chars().count(),
        }
    }
}

enum Marker {
    Preview(Option<Gap>),
    Evicted,
}

impl Entry {
    fn capture(result: &ToolResultMessage, args: &Value, mut details: Value) -> Option<Self> {
        let tool = result.tool_name.as_str();
        // Skill and team instructions are control messages, not logs. A recalled page must
        // never start another archive/recall cycle (also when printed by a JS cell).
        if !matches!(
            tool,
            "js" | "pwsh" | "bash" | "grep" | "glob" | "ls" | "read" | "web_search"
        ) && !tool.starts_with("mcp__")
        {
            return None;
        }
        if tool.starts_with("mcp__agent-team__")
            || details["ops"]["recall"].as_u64().unwrap_or(0) > 0
            || details["archiveIncomplete"] == true
        {
            return None;
        }
        let source = if tool == "read" {
            let path = args["file_path"].as_str()?;
            if private_path(path) {
                return None;
            }
            let start = args["offset"].as_u64().unwrap_or(1);
            Some(format!(
                "{}:{start}",
                path.chars().take(256).collect::<String>()
            ))
        } else {
            None
        };
        let mut full = if matches!(tool, "js" | "pwsh" | "bash" | "grep") {
            details
                .as_object_mut()
                .and_then(|d| d.remove("archiveText"))
                .and_then(|value| match value {
                    Value::String(text) => Some(text),
                    _ => None,
                })
        } else {
            None
        };
        if matches!(tool, "pwsh" | "bash") && details["truncated"] == true && full.is_none() {
            return None;
        }
        let mut exit = details["exitCode"].as_i64();
        let mut text = String::new();
        let mut images = Vec::new();
        let mut image_bytes = 0;
        for block in &result.content {
            match block {
                ContentBlock::Text { text: part } => {
                    if part.starts_with("<system-reminder>") {
                        continue;
                    }
                    let original = full.take();
                    let part = original.as_deref().unwrap_or(part);
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    if text.len().saturating_add(part.len()) > MAX_TEXT {
                        return None;
                    }
                    text.push_str(part);
                }
                ContentBlock::Image { data, .. } => {
                    image_bytes += data.len();
                    if image_bytes > MAX_IMAGES {
                        return None;
                    }
                    images.push(block.clone());
                }
                _ => return None,
            }
        }
        // A JS cell itself succeeds when sh reports a nonzero exit. If the command text
        // was returned, surface the shell's terminal marker in recall.errors() too.
        let mut shell_failed = false;
        if tool == "js" && details["ops"]["sh"].as_u64().unwrap_or(0) > 0 {
            let last = text.lines().next_back().unwrap_or_default();
            shell_failed =
                matches!(last, "[aborted]" | "[killed]") || last.starts_with("[timed out after ");
            exit = last
                .strip_prefix("[exit ")
                .and_then(|n| n.strip_suffix(']'))
                .and_then(|n| n.parse().ok());
        }
        let failed = result.is_error
            || shell_failed
            || exit.is_some_and(|n| n != 0)
            || details["timedOut"] == true;
        if images.is_empty()
            && (text.is_empty()
                || (!failed
                    && text.len() < 1024
                    && !matches!(tool, "pwsh" | "bash" | "grep" | "web_search")))
        {
            return None;
        }
        if sensitive(&text) {
            return None;
        }
        let source = if tool == "js" {
            sources::label(&details["archiveSources"], &text)
        } else {
            source
        };
        Some(Entry {
            tool: tool.into(),
            failed,
            exit,
            source,
            text,
            images,
        })
    }

    // Keep the tool's first view unless it already clipped the original or the user
    // explicitly selected the smaller local-model limit.
    fn preview(&self, id: &str, ptc: bool, restored: bool, aggressive: bool) -> Option<String> {
        if !aggressive && !restored {
            return None;
        }
        if !aggressive && self.tool != "js" {
            return Some(self.marker(id, ptc, Marker::Preview(None)));
        }
        let count = self.text.chars().count();
        let (head, tail) = if aggressive {
            let policy = super::run::LOCAL_AGGRESSIVE_PRUNE;
            (policy.head_chars, policy.tail_chars)
        } else {
            // worker.mjs clips at 30,000 UTF-16 units (60:40). recall offsets are
            // Unicode scalars, and a boundary must not bisect a surrogate pair.
            let fit = |mut units: usize, reverse: bool| {
                let fits = |c: &char| {
                    if c.len_utf16() > units {
                        return false;
                    }
                    units -= c.len_utf16();
                    true
                };
                if reverse {
                    self.text.chars().rev().take_while(fits).count()
                } else {
                    self.text.chars().take_while(fits).count()
                }
            };
            (fit(18_000, false), fit(12_000, true))
        };
        if (aggressive && count <= super::run::LOCAL_AGGRESSIVE_PRUNE.threshold_chars)
            || head + tail >= count
        {
            return restored.then(|| {
                format!(
                    "{}\n{}",
                    self.text,
                    self.marker(id, ptc, Marker::Preview(None))
                )
            });
        }
        let start = self.text.char_indices().nth(head)?.0;
        let end = self
            .text
            .char_indices()
            .rev()
            .nth(tail.saturating_sub(1))?
            .0;
        let gap = Gap::new(&self.text[..start], &self.text[start..end]);
        let mut excerpt = self.text[..start].to_string();
        excerpt.push_str(&format!(
            "\n[... omitted chars {}-{} of {count}; output lines {}-{} ...]\n",
            head + 1,
            count - tail,
            gap.from,
            gap.from + gap.lines - 1
        ));
        if self.failed || matches!(self.tool.as_str(), "pwsh" | "bash" | "js") {
            for line in self.text[start..end]
                .lines()
                .filter(|line| {
                    let line = line
                        .chars()
                        .take(180)
                        .collect::<String>()
                        .to_ascii_lowercase();
                    ["error", "failed", "exception", "panic", "エラー"]
                        .iter()
                        .any(|s| line.contains(s))
                })
                .take(3)
            {
                excerpt.extend(line.chars().take(180));
                excerpt.push('\n');
            }
        }
        excerpt.push_str(&self.text[end..]);
        excerpt.push('\n');
        excerpt.push_str(&self.marker(id, ptc, Marker::Preview(Some(gap))));
        (restored || excerpt.chars().count() < count).then_some(excerpt)
    }

    fn marker(&self, id: &str, ptc: bool, stage: Marker) -> String {
        let status = match self.exit {
            Some(code) => format!("exit {code}"),
            None if self.failed => "failed".into(),
            _ => "completed".into(),
        };
        let mut hints = Vec::new();
        if let Some(source) = &self.source {
            if self.tool != "js" {
                hints.push(format!("snapshot {source}; read again for current content"));
            } else if matches!(stage, Marker::Evicted) {
                hints.push(format!("snapshot {source}"));
            }
        }
        let gap = match stage {
            Marker::Preview(gap) => gap,
            Marker::Evicted => None,
        };
        if !self.text.is_empty() {
            hints.push(match (ptc, gap) {
                (true, Some(g)) => format!(
                    "await recall.read('{id}', {}, {}, {})",
                    g.from, g.lines, g.offset
                ),
                (false, Some(g)) => format!(
                    "recall action=read id={id} from={} count={} offset={}",
                    g.from, g.lines, g.offset
                ),
                (true, None) => format!("await recall.read('{id}')"),
                (false, None) => format!("recall action=read id={id}"),
            });
        }
        if !self.images.is_empty() {
            hints.push(if ptc {
                format!("await recall.image('{id}')")
            } else {
                format!("recall action=image id={id}")
            });
        }
        format!("[{} {status}; archived: {}]", self.tool, hints.join("; "))
    }
}

#[async_trait]
impl ToolHistory for History {
    async fn record(
        &self,
        result: &mut ToolResultMessage,
        arguments: &Value,
        details: Option<Value>,
    ) {
        let details = details.unwrap_or_default();
        let restored = details["archiveText"].is_string();
        let Some(mut entry) = Entry::capture(result, arguments, details) else {
            return;
        };
        let files = self.files.clone();
        let ptc = self.ptc;
        let aggressive = self.aggressive;
        let Ok((id, preview)) = blocking(move || {
            let id = files.save(&mut entry)?;
            let preview = entry.preview(&id, ptc, restored, aggressive);
            Ok((id, preview))
        })
        .await
        else {
            tracing::debug!(target: "ad_agent::context", "archive unavailable; keeping result");
            return;
        };
        if let Some(preview) = preview {
            // Only shorten tool text. Project instructions are separate blocks and images
            // must reach the model at least once before the age-based policy can touch them.
            let mut preview = Some(preview);
            result.content.retain_mut(|block| {
                if let ContentBlock::Text { text } = block
                    && !text.starts_with("<system-reminder>")
                {
                    let Some(short) = preview.take() else {
                        return false;
                    };
                    if restored && !aggressive && result.tool_name != "js" {
                        // Native grep and shell already have a bounded presentation.
                        text.push('\n');
                        text.push_str(&short);
                    } else {
                        *text = short;
                    }
                }
                true
            });
        }
        result.archive = Some(ToolArchive {
            id,
            evicted_at: None,
            evicted_tokens: None,
        });
    }

    async fn markers(&self, ids: Vec<String>) -> HashMap<String, String> {
        let files = self.files.clone();
        let ptc = self.ptc;
        blocking(move || {
            Ok(ids
                .into_iter()
                .filter_map(|id| {
                    // Check for a lost or unreadable file *before* discarding the in-context copy.
                    let entry = files.load(&id).ok()?;
                    // Non-zero shell exits can be failures without setting is_error.
                    if entry.failed {
                        return None;
                    }
                    let marker = entry.marker(&id, ptc, Marker::Evicted);
                    Some((id, marker))
                })
                .collect())
        })
        .await
        .unwrap_or_default()
    }
}
