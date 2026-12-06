//! A custom model's worker (設定 → カスタムモデル): the tool its orchestrator hands work with.
//!
//! The orchestrator's brief goes out in a fixed English layout, and each call runs one child of
//! the app's own agent on the worker model, through the same panel and permissions as a
//! subagent. The answer carries what the folder looks like afterwards (from snapshots in the
//! app's own repository, never the folder's git) and the user's check command, so that the
//! orchestrator checks the work instead of trusting the report. Calls per request are capped
//! here, in one place; nothing here does the work in the worker's place when it fails.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Weak};

use ad_config::settings::CustomModel;
use ad_core::{
    CancellationToken, ContentBlock, PermissionMode, Tool, ToolContext, ToolOutput, ToolSpec,
};
use ad_tools::{ShellKind, ShellTool};
use async_trait::async_trait;
use serde_json::{Value, json};

use super::route::{self, Kind, Target};
use super::{Assigned, Bridge, CLOSING, Parent};
use crate::presets::model::Baseline;
use crate::tasks::subagents::{BridgeTools, WorkerContext};

pub const TOOL: &str = "worker";
/// Bytes of the diff the orchestrator reads; it can open the files for the rest.
const DIFF_MAX: usize = 24_000;
/// Bytes of the check command's output, from the end, where failures are reported.
const CHECK_MAX: usize = 8_000;
const CHECK_TIMEOUT_MS: u64 = 600_000;

const WORKER_NOTE: &str = "You are the worker in a pair of models the user runs as one model in Agent Planet. Another model, the orchestrator, plans the work, writes your brief and checks what you did. Carry out the brief in the working folder with your tools: follow its steps in order and stay within its scope. You cannot ask questions. If something blocks you or the brief looks wrong, stop and explain it in your report instead of improvising a different change. End with a short report in English: what you changed (files), how you checked it, and anything left undone or uncertain.";

const REPORT_ASK: &str = "Reply with what you changed (files), how you checked it, and anything left undone or uncertain.";

const DO_NOT_TAKE_OVER: &str = "Do not do this work yourself. Send a corrected brief, or tell the user what changed, what failed and what is left.";

pub(super) fn tools(bridge: &Arc<Bridge>, context: WorkerContext) -> BridgeTools {
    let target = Target::Ordinary {
        model_value: context.custom.worker.clone(),
        effort: Some(context.custom.worker_effort.clone()).filter(|effort| !effort.is_empty()),
    };
    let label = route::child(&target, (None, None)).label;
    let checking = !context.custom.check_command.is_empty();
    let read_only = context.mode == PermissionMode::ReadOnly;
    let tool = WorkerTool {
        bridge: Arc::downgrade(bridge),
        description: description(&label, &context, checking),
        parent: Parent {
            kind: Kind::Ordinary,
            id: context.thread_id,
            workspace: context.workspace,
            mode: context.mode,
            model: None,
            effort: None,
            described: None,
        },
        target,
        max_calls: context.custom.max_calls.max(1),
        check_command: context.custom.check_command.clone(),
        used: AtomicU32::new(0),
    };
    BridgeTools {
        tools: vec![Arc::new(tool)],
        guidance: Some(guidance(&label, &context.custom, checking, read_only)),
    }
}

fn description(label: &str, context: &WorkerContext, checking: bool) -> String {
    let check = if checking {
        ", and the result of the user's check command"
    } else {
        ""
    };
    format!(
        "Hand one focused piece of work to the worker model ({label}). It works in {} with this task's permissions and its own tools, starts with no memory of this conversation, and returns its report with the files that changed and their diff{check}. Write every field in English, concrete and complete: exact files, functions, commands and expected results.",
        context.workspace.display()
    )
}

fn guidance(label: &str, custom: &CustomModel, checking: bool, read_only: bool) -> String {
    let check = if checking {
        ", and the result of the check command the user set"
    } else {
        ""
    };
    let read_only = if read_only {
        "\n- This task is read-only, so the worker cannot change files either. Use it to investigate, or tell the user that changes need a mode that allows writing."
    } else {
        ""
    };
    format!(
        "You are the orchestrator of a custom model in Agent Planet: the user runs you and a worker model ({label}) as one model. You talk with the user, investigate, plan, brief the worker with the `{TOOL}` tool and check its results; the worker does the hands-on work.
- Do not change files yourself or run commands that change anything, not even small fixes: every change goes to the worker. Reading files and running commands that change nothing, to plan and to check, is fine.
- The worker may be a smaller model and knows nothing of this conversation. Brief it in English with a concrete plan: the exact files and functions, the steps in order, and how to tell it is done. One focused job per call; split large work into several calls.
- Each call returns the worker's report, the changed files and the diff{check}. Check them yourself before trusting the report; if something is wrong or missing, send a corrective brief.
- One request may call the worker at most {} times; each result says how many calls are left.
- If the worker keeps failing or the calls run out, do not finish the work yourself: tell the user what changed, what failed and what is left.
- Answer questions that need no change yourself, without the worker.{read_only}
- Reply to the user in Japanese unless they write in another language. Your final answer says what was done, how it was checked, and anything left.",
        custom.max_calls.max(1)
    )
}

struct WorkerTool {
    bridge: Weak<Bridge>,
    description: String,
    parent: Parent,
    target: Target,
    max_calls: u32,
    check_command: String,
    /// Calls of this request: the tool is made for each turn.
    used: AtomicU32,
}

fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "goal": { "type": "string", "description": "What the worker must achieve, in one or two sentences." },
            "context": { "type": "string", "description": "What it needs to know: the relevant files, functions, conventions and constraints." },
            "steps": { "type": "array", "items": { "type": "string" },
                "description": "The steps in order, each concrete enough to follow without guessing." },
            "doneWhen": { "type": "string", "description": "How the worker can tell it is finished: the commands to run and the results to expect." },
        },
        "required": ["goal", "steps"],
    })
}

/// The brief in the app's fixed layout.
fn brief(arguments: &Value) -> Result<String, &'static str> {
    let text = |key: &str| {
        arguments[key]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    let goal = text("goal");
    if goal.is_empty() {
        return Err("goal is required");
    }
    let steps: Vec<String> = arguments["steps"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|step| !step.is_empty())
        .enumerate()
        .map(|(index, step)| format!("{}. {step}", index + 1))
        .collect();
    if steps.is_empty() {
        return Err("steps is required: list at least one step");
    }
    let mut parts = vec![format!("# Goal\n{goal}")];
    let context = text("context");
    if !context.is_empty() {
        parts.push(format!("# Context\n{context}"));
    }
    parts.push(format!("# Steps\n{}", steps.join("\n")));
    let done = text("doneWhen");
    if !done.is_empty() {
        parts.push(format!("# Done when\n{done}"));
    }
    parts.push(format!("# Report\n{REPORT_ASK}"));
    Ok(parts.join("\n\n"))
}

/// The start of `text` within `max` bytes, cut at a character.
fn head(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The end of `text` within `max` bytes, cut at a character.
fn tail(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// A name git takes for a reference: one pair per task, replaced at each call.
fn snapshot_name(task: &str, which: &str) -> String {
    let safe: String = task
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("custom/{safe}/{which}")
}

impl WorkerTool {
    /// What changed in the folder during the call, or why that is unknown.
    async fn changes(&self, bridge: &Bridge, before: anyhow::Result<Baseline>) -> String {
        let workspace = self.parent.workspace.to_string_lossy().into_owned();
        let before = match before {
            Ok(before) => before,
            Err(error) => {
                return format!(
                    "## Changed files\n(unknown: the folder could not be recorded before the call: {error:#})"
                );
            }
        };
        let after = match bridge
            .snapshots
            .snapshot(&workspace, &snapshot_name(&self.parent.id, "after"))
            .await
        {
            Ok(after) => after,
            Err(error) => {
                return format!(
                    "## Changed files\n(unknown: the folder could not be recorded after the call: {error:#})"
                );
            }
        };
        let mut omitted = before.omitted.clone();
        omitted.extend(after.omitted.clone());
        let diff = match bridge
            .snapshots
            .diff(&workspace, &before.commit, &after.commit, &omitted)
            .await
        {
            Ok(diff) => diff,
            Err(error) => return format!("## Changed files\n(unknown: {error:#})"),
        };
        if diff.files.is_empty() {
            let mut text = "## Changed files\nNo files changed.".to_string();
            if let Some(warning) = diff.warning {
                text.push_str(&format!("\n({warning})"));
            }
            return text;
        }
        let files: Vec<String> = diff
            .files
            .iter()
            .map(|file| {
                format!(
                    "{} {}",
                    file["status"].as_str().unwrap_or("?"),
                    file["path"].as_str().unwrap_or_default()
                )
            })
            .collect();
        let patch = String::from_utf8_lossy(&diff.patch);
        let shown = head(&patch, DIFF_MAX);
        let mut text = format!("## Changed files\n{}\n\n## Diff\n{shown}", files.join("\n"));
        if shown.len() < patch.len() {
            text.push_str(&format!(
                "\n[diff cut at {} KB of {} KB; read the files for the rest]",
                DIFF_MAX / 1000,
                patch.len().div_ceil(1000)
            ));
        }
        if let Some(warning) = diff.warning {
            text.push_str(&format!("\n({warning})"));
        }
        text
    }

    /// The user's check command, run like the task's own shell commands.
    async fn check(&self, ctx: &ToolContext, cancel: CancellationToken) -> String {
        let shell = ShellTool::new(ShellKind::platform());
        let arguments = json!({
            "description": "The check command from the custom model's settings",
            "command": self.check_command,
            "timeoutMs": CHECK_TIMEOUT_MS,
        });
        let output = shell.execute("check", arguments, ctx, cancel, None).await;
        let text: String = output
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let shown = tail(&text, CHECK_MAX);
        let cut = if shown.len() < text.len() {
            "[earlier output cut]\n"
        } else {
            ""
        };
        let failed = if output.is_error {
            " (could not run)"
        } else {
            ""
        };
        format!("## Check: `{}`{failed}\n{cut}{shown}", self.check_command)
    }
}

#[async_trait]
impl Tool for WorkerTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: TOOL.into(),
            description: self.description.clone(),
            parameters: parameters(),
        }
    }

    /// The worker changes the folder, and the diff of one call must not take in another's.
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
        let brief = match brief(&arguments) {
            Ok(brief) => brief,
            Err(error) => return ToolOutput::error(error),
        };
        let Some(bridge) = self.bridge.upgrade() else {
            return ToolOutput::error(CLOSING);
        };
        let call = self.used.fetch_add(1, Ordering::SeqCst) + 1;
        if call > self.max_calls {
            return ToolOutput::error(format!(
                "The worker calls for this request are used up ({0} of {0}), so nothing ran. Do not do the work yourself: tell the user what changed, what failed and what is left.",
                self.max_calls
            ));
        }
        let workspace = self.parent.workspace.to_string_lossy().into_owned();
        let before = bridge
            .snapshots
            .snapshot(&workspace, &snapshot_name(&self.parent.id, "before"))
            .await;
        let assigned = Assigned {
            target: self.target.clone(),
            note: WORKER_NOTE.to_string(),
        };
        let answer = bridge
            .call_assigned(self.parent.clone(), assigned, brief, cancel.clone())
            .await;
        if cancel.is_cancelled() {
            return ToolOutput::error("The worker was stopped.");
        }
        let left = self.max_calls - call;
        let mut parts = vec![format!(
            "Worker call {call} of {} ({left} left).",
            self.max_calls
        )];
        let failed = answer.is_err();
        match answer {
            Ok(report) => parts.push(format!("## Worker report\n{report}")),
            Err(error) => parts.push(format!("## The worker failed\n{error}\n{DO_NOT_TAKE_OVER}")),
        }
        parts.push(self.changes(&bridge, before).await);
        if !self.check_command.is_empty() {
            parts.push(self.check(ctx, cancel).await);
        }
        let text = parts.join("\n\n");
        if failed {
            ToolOutput::error(text)
        } else {
            ToolOutput::text(text)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_brief_keeps_the_fixed_layout_and_needs_a_goal_and_steps() {
        let text = brief(&json!({
            "goal": "Add a greeting.",
            "steps": ["Open a.txt", " ", "Write hello"],
            "doneWhen": "a.txt says hello",
        }))
        .unwrap();
        assert_eq!(
            text,
            format!(
                "# Goal\nAdd a greeting.\n\n# Steps\n1. Open a.txt\n2. Write hello\n\n# Done when\na.txt says hello\n\n# Report\n{REPORT_ASK}"
            )
        );
        assert!(brief(&json!({ "goal": "x", "steps": [] })).is_err());
        assert!(brief(&json!({ "steps": ["x"] })).is_err());
    }

    #[test]
    fn cuts_keep_whole_characters() {
        assert_eq!(head("あいう", 4), "あ");
        assert_eq!(tail("あいう", 4), "う");
        assert_eq!(snapshot_name("a/b c", "before"), "custom/a_b_c/before");
    }
}
