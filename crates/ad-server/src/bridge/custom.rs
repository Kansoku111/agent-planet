//! A custom model's worker (設定 → カスタムモデル): the tool its orchestrator hands work with.
//!
//! The orchestrator's brief goes out in a fixed layout, and each call runs one child on
//! the worker model, through the same panel and permissions as a subagent. The answer carries
//! what the folder looks like afterwards (from snapshots in the app's own repository, never the
//! folder's git) and, when files changed, the user's check command, so that the orchestrator
//! checks the work instead of trusting the report. Calls per request are capped here, in one
//! place; nothing here does the work in the worker's place when it fails.
//!
//! The orchestrator runs in its own harness's loop: an ordinary task gets the tool as a tool of
//! its agent, a Claude Code, Codex or AGY task as an MCP server the app serves ([`WORKER_SERVER`]).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use ad_builtin_mcp::{CallContext, ServerSpec, ToolDef, ToolServer};
use ad_claude::agy_tasks;
use ad_config::Settings;
use ad_config::model_value::{Harness, harness_of};
use ad_config::settings::CustomModel;
use ad_core::{
    CancellationToken, ContentBlock, PermissionMode, Tool, ToolContext, ToolOutput, ToolSpec,
};
use ad_tools::{ShellKind, ShellTool};
use anyhow::Context as _;
use async_trait::async_trait;
use serde_json::{Value, json};

use super::route::{self, Kind, Target};
use super::{Assigned, Bridge, CLOSING, Mounted, Parent, TOOL_TIMEOUT, lock};
use crate::presets::model::Baseline;
use crate::tasks::model::parse_mode;
use crate::tasks::subagents::{BridgeTools, WorkerContext};

/// The MCP server a harness's orchestrator gets the tool from.
pub const WORKER_SERVER: &str = "agent-desk-worker";
pub const TOOL: &str = "worker";
/// Bytes of the diff the orchestrator reads; it can open the files for the rest.
const DIFF_MAX: usize = 24_000;
/// Bytes of the check command's output, from the end, where failures are reported.
const CHECK_MAX: usize = 8_000;
const CHECK_TIMEOUT_MS: u64 = 600_000;

const WORKER_NOTE: &str = "You are the worker in a pair of models the user runs as one model in Agent Planet. Another model, the orchestrator, plans the work, writes your brief and checks what you did. Carry out the brief in the working folder with your tools: follow its steps in order and stay within its scope. You cannot ask questions. When the brief asks for an investigation, change nothing and report the answer, the file paths and line numbers (or log lines) it rests on, and what you did not check. If something blocks you or the brief looks wrong, stop and explain it in your report instead of improvising a different change. End with a short report: what you found or changed (files), how you checked it, and anything left undone, unchecked or uncertain.";

const REPORT_ASK: &str = "Reply with what you found or changed (files, with line numbers for findings), how you checked it, and anything left undone, unchecked or uncertain.";

const DO_NOT_TAKE_OVER: &str = "Do not do this work yourself. If no retries remain, tell the user what changed, what failed and what is left.";
/// The tool named one worker; the settings now name another, or none.
const CUSTOM_CHANGED: &str = "The custom model's settings changed after this tool was described, so nothing ran. Tell the user to choose the model again (the new setting applies from the task's next start or turn).";

/// How each kind of orchestrator calls the tool.
fn tool_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Ordinary => "the `worker` tool",
        Kind::Claude => "the `mcp__agent-desk-worker__worker` tool",
        Kind::Codex => {
            "the worker tool of the agent_desk_worker MCP server (in exec: await tools.mcp__agent_desk_worker__worker({ goal, steps }))"
        }
        Kind::Agy => "the `worker` tool of the agent-desk-worker MCP server",
    }
}

/// The custom model `value` names, when its orchestrator belongs to `kind` of task: the model
/// that task runs, and the settings of the pair.
pub fn orchestrator(settings: &Settings, kind: Kind, value: &str) -> Option<(String, CustomModel)> {
    let custom = settings.custom_model(value)?;
    let model = match (kind, harness_of(&custom.orchestrator)?) {
        (Kind::Ordinary, Harness::App) => custom.orchestrator.clone(),
        (Kind::Claude, Harness::Claude(model))
        | (Kind::Codex, Harness::Codex(model))
        | (Kind::Agy, Harness::Agy(model)) => model.to_string(),
        _ => return None,
    };
    Some((model, custom.clone()))
}

fn worker_target(custom: &CustomModel) -> Target {
    let effort = Some(custom.worker_effort.clone()).filter(|effort| !effort.is_empty());
    match harness_of(&custom.worker) {
        Some(Harness::Claude(model)) => Target::Claude {
            model: model.to_string(),
            effort,
        },
        Some(Harness::Codex(model)) => Target::Codex {
            model: Some(model.to_string()),
            effort,
        },
        // AGY's model ID carries its level.
        Some(Harness::Agy(model)) => Target::Agy {
            model: model.to_string(),
        },
        // Saved roles are checked; anything else fails as a model the app does not have.
        Some(Harness::App) | None => Target::Ordinary {
            model_value: custom.worker.clone(),
            effort,
        },
    }
}

fn label_of(target: &Target) -> String {
    route::child(target, (None, None)).label
}

/// The calls one task's orchestrator has made for the request it works on.
#[derive(Default)]
pub struct Request {
    /// Each call points to its first call, so revising a revision or switching
    /// between assignments cannot reset that assignment's allowance.
    assignments: Mutex<Vec<usize>>,
    /// One hand-off at a time: the diff of one must not take in another's.
    running: tokio::sync::Mutex<()>,
}

impl Request {
    /// Reserve before running: failures cost a call, rejected briefs do not.
    fn reserve(
        &self,
        revision_of: &Value,
        max_calls: u32,
        max_revisions: u32,
    ) -> Result<String, String> {
        let mut calls = lock(&self.assignments);
        let max_calls = max_calls.max(1) as usize;
        if calls.len() >= max_calls {
            return Err(format!(
                "The worker calls for this request are used up ({max_calls} of {max_calls}), so nothing ran. {DO_NOT_TAKE_OVER}"
            ));
        }
        let call = calls.len() + 1;
        let first = if revision_of.is_null() {
            call
        } else {
            revision_of.as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .and_then(|n| n.checked_sub(1))
                .and_then(|index| calls.get(index).copied())
                .ok_or("revisionOf must be a previous worker call number from this request; nothing ran.")?
        };
        let revision = calls.iter().filter(|&&root| root == first).count();
        if revision > max_revisions as usize {
            return Err(format!(
                "Assignment {first} has reached its limit of {max_revisions} revisions; nothing ran. Do not reissue this work as new. {DO_NOT_TAKE_OVER}"
            ));
        }
        calls.push(first);
        let left = max_calls - call;
        let remaining = left.min(max_revisions as usize - revision);
        let mut status = format!(
            "Worker call {call} of {max_calls} ({left} left). Assignment {first}: {remaining} revisions left."
        );
        if remaining > 0 {
            status.push_str(&format!(" For corrections use revisionOf: {first}."));
        }
        Ok(status)
    }
}

pub(super) fn tools(bridge: &Arc<Bridge>, context: WorkerContext) -> BridgeTools {
    let target = worker_target(&context.custom);
    let label = label_of(&target);
    let checking = !context.custom.check_command.is_empty();
    let read_only = context.mode == PermissionMode::ReadOnly;
    let tool = WorkerTool {
        bridge: Arc::downgrade(bridge),
        description: description(&label, &context.workspace, checking),
        job: Job {
            parent: parent(
                Kind::Ordinary,
                context.thread_id,
                context.workspace,
                context.mode,
            ),
            target,
            custom: context.custom.clone(),
            // The tool is made for each turn.
            request: Arc::default(),
        },
    };
    BridgeTools {
        tools: vec![Arc::new(tool)],
        guidance: Some(guidance(Kind::Ordinary, &label, &context.custom, read_only)),
    }
}

fn parent(kind: Kind, id: String, workspace: PathBuf, mode: PermissionMode) -> Parent {
    Parent {
        kind,
        id,
        workspace,
        mode,
        model: None,
        effort: None,
        described: None,
    }
}

fn description(label: &str, workspace: &Path, checking: bool) -> String {
    let check = if checking {
        ", and the result of the user's check command when files changed"
    } else {
        ""
    };
    format!(
        "Hand one focused piece of work to the worker model ({label}): a change, or an investigation that reports findings. It works in {} with this task's permissions and its own tools, starts with no memory of this conversation, and returns its report with the files that changed and their diff{check}. Write every field concrete and complete: for a change, exact files, functions, commands and expected results; for an investigation, the question, the clues, where to look and what answer ends it.",
        workspace.display()
    )
}

fn guidance(kind: Kind, label: &str, custom: &CustomModel, read_only: bool) -> String {
    let check = if custom.check_command.is_empty() {
        ""
    } else {
        ", and the result of the check command the user set (run only when files changed)"
    };
    let read_only = if read_only {
        "\n- This task is read-only, so the worker cannot change files either. Use it to investigate, or tell the user that changes need a mode that allows writing."
    } else {
        ""
    };
    let own_agents = if kind == Kind::Ordinary {
        ""
    } else {
        "\n- Hand work over only with that tool: do not use your own subagents or other ways to delegate."
    };
    format!(
        "You are the orchestrator of a custom model in Agent Planet: the user runs you and a worker model ({label}) as one model. You talk with the user, investigate, plan, brief the worker with {} and check its results; the worker does the hands-on work, longer investigation included.
- Do not change files yourself or run commands that change anything, not even small fixes: every change goes to the worker.
- The worker is there to spend the tokens. Hand it investigation whose target is clear but large: searching the codebase, listing callers or references, reading many files, summarizing logs or test output. Ask for findings, not changes. Read the source yourself where judgment is needed: what the request means, which of several causes is the real one, and anything where a wrong conclusion would change what gets fixed.
- The worker may be a smaller model and knows nothing of this conversation. Brief a change with a concrete plan: the exact files and functions, the steps in order, and how to tell it is done. Brief an investigation with the question, the clues you have, where to look and what answer ends it; you need not know the files yet. One focused job per call; split large work into several calls, but when you already know what to fix and how to tell it works, one brief can find the place and make the change: do not split it into an investigation and a change by habit.
- Each call returns the worker's report, the changed files and the diff{check}. Check them yourself before trusting the report; if something is wrong or missing, send a corrective brief. For a finding, read the lines it rests on. A claim that something is absent (unused, never called, not set) needs one check of your own, such as a search, since the lines a report cites cannot show what it missed.
- One request may call the worker at most {} times in total, including corrections. Each assignment allows at most {} revisions after the initial call. For a correction or retry, set revisionOf to the assignment number in the worker result and include the relevant findings in the brief. Omit revisionOf only for new work. If no revisions remain and the work is still wrong, stop and report it; never resubmit it as new.
- If the worker keeps failing or the calls run out, do not finish the work yourself: tell the user what changed, what failed and what is left.
- Answer questions yourself when a quick look settles them; when one needs a long investigation, have the worker investigate and answer from its findings.{own_agents}{read_only}
- Reply to the user in Japanese unless they write in another language. Your final answer says what was done, how it was checked, and anything left.",
        tool_name(kind),
        custom.max_calls.max(1),
        custom.max_revisions
    )
}

/// One orchestrator's way to its worker.
struct Job {
    parent: Parent,
    target: Target,
    custom: CustomModel,
    request: Arc<Request>,
}

struct WorkerTool {
    bridge: Weak<Bridge>,
    description: String,
    job: Job,
}

fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "goal": { "type": "string", "description": "What the worker must achieve, in one or two sentences: the change, or the question an investigation must answer." },
            "revisionOf": { "type": "integer", "minimum": 1, "description": "For a correction or retry, the prior worker call number for this assignment in this request. Omit for new work." },
            "context": { "type": "string", "description": "What it needs to know: the relevant files, functions, conventions and constraints." },
            "steps": { "type": "array", "items": { "type": "string" },
                "description": "The steps in order, each concrete enough to follow without guessing." },
            "doneWhen": { "type": "string", "description": "How the worker can tell it is finished: the commands to run and the results to expect, or what an investigation must establish." },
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

impl Job {
    /// What changed in the folder during the call, or why that is unknown, and whether anything
    /// may have changed (false only when the snapshots show nothing did).
    async fn changes(&self, bridge: &Bridge, before: anyhow::Result<Baseline>) -> (String, bool) {
        let workspace = self.parent.workspace.to_string_lossy().into_owned();
        let before = match before {
            Ok(before) => before,
            Err(error) => {
                return (
                    format!(
                        "## Changed files\n(unknown: the folder could not be recorded before the call: {error:#})"
                    ),
                    true,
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
                return (
                    format!(
                        "## Changed files\n(unknown: the folder could not be recorded after the call: {error:#})"
                    ),
                    true,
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
            Err(error) => return (format!("## Changed files\n(unknown: {error:#})"), true),
        };
        if diff.files.is_empty() {
            let mut text = "## Changed files\nNo files changed.".to_string();
            // A warning means the snapshots left something out, so a change may be unseen.
            let unsure = diff.warning.is_some();
            if let Some(warning) = diff.warning {
                text.push_str(&format!("\n({warning})"));
            }
            return (text, unsure);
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
        (text, true)
    }

    /// The user's check command, run like the task's own shell commands.
    async fn check(&self, ctx: &ToolContext, cancel: CancellationToken) -> String {
        let shell = ShellTool::new(ShellKind::platform());
        let arguments = json!({
            "description": "The check command from the custom model's settings",
            "command": self.custom.check_command,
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
        format!(
            "## Check: `{}`{failed}\n{cut}{shown}",
            self.custom.check_command
        )
    }

    /// One hand-off: the brief, the worker's run, what changed and the check.
    async fn hand_off(
        &self,
        bridge: &Arc<Bridge>,
        arguments: &Value,
        ctx: &ToolContext,
        cancel: CancellationToken,
    ) -> ToolOutput {
        let brief = match brief(arguments) {
            Ok(brief) => brief,
            Err(error) => return ToolOutput::error(error),
        };
        let _alone = self.request.running.lock().await;
        let status = match self.request.reserve(
            &arguments["revisionOf"],
            self.custom.max_calls,
            self.custom.max_revisions,
        ) {
            Ok(status) => status,
            Err(error) => return ToolOutput::error(error),
        };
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
        let mut parts = vec![status];
        let failed = answer.is_err();
        match answer {
            Ok(report) => parts.push(format!("## Worker report\n{report}")),
            Err(error) => parts.push(format!("## The worker failed\n{error}\n{DO_NOT_TAKE_OVER}")),
        }
        let (changes, changed) = self.changes(bridge, before).await;
        parts.push(changes);
        // A call that changed nothing (an investigation) leaves the check nothing to judge, so it
        // would only spend time and the orchestrator's tokens. A diff that is unknown or leaves
        // files out may hide a change, so that still runs it.
        if !self.custom.check_command.is_empty() {
            if changed {
                parts.push(self.check(ctx, cancel).await);
            } else {
                parts.push(format!(
                    "## Check: `{}`\nNot run: no files changed in this call.",
                    self.custom.check_command
                ));
            }
        }
        let text = parts.join("\n\n");
        if failed {
            ToolOutput::error(text)
        } else {
            ToolOutput::text(text)
        }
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

    /// The worker changes the folder.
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
        let Some(bridge) = self.bridge.upgrade() else {
            return ToolOutput::error(CLOSING);
        };
        self.job.hand_off(&bridge, &arguments, ctx, cancel).await
    }
}

/// The task a worker's MCP server serves.
enum Boss {
    /// Its custom model and folder are those of the one start it was granted for.
    Claude {
        workspace: PathBuf,
        custom: String,
    },
    Codex,
    Agy,
}

/// The MCP server of one Claude Code, Codex or AGY orchestrator.
struct WorkerServer {
    bridge: Weak<Bridge>,
    task: String,
    boss: Boss,
    /// The worker the tool list last named.
    listed: Mutex<Option<Target>>,
}

/// How far an AGY task's mode lets its worker go: its other modes ask before they leave the
/// folder, which a worker cannot.
fn agy_mode(mode: &str) -> PermissionMode {
    match mode {
        "plan" => PermissionMode::ReadOnly,
        agy_tasks::FULL_ACCESS => PermissionMode::FullAccess,
        _ => PermissionMode::WorkspaceWrite,
    }
}

impl WorkerServer {
    /// The task and its pair as they are now; None once either is gone.
    fn job(&self, bridge: &Bridge) -> Option<Job> {
        let (kind, workspace, mode, custom) = match &self.boss {
            // Claude Code has no sandbox here: it works with full access.
            Boss::Claude { workspace, custom } => (
                Kind::Claude,
                workspace.clone(),
                PermissionMode::FullAccess,
                custom.clone(),
            ),
            Boss::Codex => {
                let meta = bridge.gp.runner.meta(&self.task)?;
                (
                    Kind::Codex,
                    PathBuf::from(&meta.workspace),
                    parse_mode(&meta.permission_mode)?,
                    meta.custom?,
                )
            }
            Boss::Agy => {
                let meta = bridge.agy_tasks.meta(&self.task)?;
                (
                    Kind::Agy,
                    PathBuf::from(&meta.workspace),
                    agy_mode(&meta.mode),
                    meta.custom?,
                )
            }
        };
        let (_, custom) = orchestrator(&bridge.backend.settings.get(), kind, &custom)?;
        Some(Job {
            parent: parent(kind, self.task.clone(), workspace, mode),
            target: worker_target(&custom),
            custom,
            request: bridge.request(&self.task),
        })
    }
}

#[async_trait]
impl ToolServer for WorkerServer {
    fn server_name(&self) -> &str {
        WORKER_SERVER
    }

    async fn list_tools(&self) -> Vec<ToolDef> {
        let Some(job) = self.bridge.upgrade().and_then(|bridge| self.job(&bridge)) else {
            return Vec::new();
        };
        *lock(&self.listed) = Some(job.target.clone());
        vec![ToolDef::new(
            TOOL,
            description(
                &label_of(&job.target),
                &job.parent.workspace,
                !job.custom.check_command.is_empty(),
            ),
            parameters(),
        )]
    }

    async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        context: CallContext,
    ) -> Option<ToolOutput> {
        if name != TOOL {
            return None;
        }
        let Some(bridge) = self.bridge.upgrade() else {
            return Some(ToolOutput::error(CLOSING));
        };
        let listed = lock(&self.listed).clone();
        let Some(job) = self
            .job(&bridge)
            .filter(|job| listed.is_none_or(|listed| listed == job.target))
        else {
            return Some(ToolOutput::error(CUSTOM_CHANGED));
        };
        let Some(tasks) = bridge.tasks.upgrade() else {
            return Some(ToolOutput::error(CLOSING));
        };
        // The check command runs like a command of the task itself.
        let ctx = ToolContext {
            cwd: job.parent.workspace.clone(),
            mode: job.parent.mode,
            runner: tasks.command_runner(),
        };
        Some(
            job.hand_off(&bridge, &arguments, &ctx, context.cancel)
                .await,
        )
    }
}

impl Bridge {
    fn request(&self, task: &str) -> Arc<Request> {
        lock(&self.requests)
            .entry(task.to_string())
            .or_default()
            .clone()
    }

    /// The user gave a task something new to do: its worker calls count from zero again.
    pub fn new_request(&self, task: &str) {
        if let Some(request) = lock(&self.requests).get(task) {
            lock(&request.assignments).clear();
        }
    }

    fn worker_server(
        self: &Arc<Self>,
        task: &str,
        boss: Boss,
    ) -> anyhow::Result<(String, ServerSpec)> {
        let server = WorkerServer {
            bridge: Arc::downgrade(self),
            task: task.to_string(),
            boss,
            listed: Mutex::default(),
        };
        let (grant, spec) = self.builtin_mcp.grant(WORKER_SERVER, Arc::new(server))?;
        Ok((grant.id, spec.with_tool_timeout(TOOL_TIMEOUT)))
    }

    /// What one start of a Claude Code orchestrator gets: the model it runs, what it is told,
    /// and the server of its worker, whose grant the caller revokes when that start ends.
    pub fn claude_worker(
        self: &Arc<Self>,
        task: &str,
        custom: &str,
        workspace: &Path,
    ) -> anyhow::Result<(String, String, String, ServerSpec)> {
        let (model, pair) = orchestrator(&self.backend.settings.get(), Kind::Claude, custom)
            .context(NOT_THIS_KIND)?;
        let (grant, spec) = self.worker_server(
            task,
            Boss::Claude {
                workspace: workspace.to_path_buf(),
                custom: custom.to_string(),
            },
        )?;
        let told = guidance(Kind::Claude, &label_of(&worker_target(&pair)), &pair, false);
        Ok((model, told, grant, spec))
    }

    /// A Codex or AGY task's server, made once per run of the app: its key is not saved with
    /// the task.
    fn mounted_worker(self: &Arc<Self>, task: &str, kind: Kind) -> anyhow::Result<ServerSpec> {
        if let Some(mounted) = lock(&self.workers).get(task) {
            return Ok(mounted.spec.clone());
        }
        let boss = match kind {
            Kind::Agy => Boss::Agy,
            _ => Boss::Codex,
        };
        let (grant, spec) = self.worker_server(task, boss)?;
        lock(&self.workers).insert(
            task.to_string(),
            Mounted {
                grant,
                spec: spec.clone(),
            },
        );
        Ok(spec)
    }

    pub(super) fn codex_worker(self: &Arc<Self>, task: &str) -> anyhow::Result<ServerSpec> {
        self.mounted_worker(task, Kind::Codex)
    }

    /// What a Codex or AGY orchestrator is told, added to its standing instructions.
    fn told(&self, kind: Kind, custom: Option<&str>, mode: PermissionMode) -> String {
        custom
            .and_then(|custom| orchestrator(&self.backend.settings.get(), kind, custom))
            .map(|(_, pair)| {
                guidance(
                    kind,
                    &label_of(&worker_target(&pair)),
                    &pair,
                    mode == PermissionMode::ReadOnly,
                )
            })
            .unwrap_or_default()
    }

    pub fn codex_guidance(&self, meta: &ad_codex::store::Meta) -> String {
        let mode = parse_mode(&meta.permission_mode).unwrap_or(PermissionMode::ReadOnly);
        self.told(Kind::Codex, meta.custom.as_deref(), mode)
    }

    pub fn agy_guidance(&self, meta: &agy_tasks::Meta) -> String {
        self.told(Kind::Agy, meta.custom.as_deref(), agy_mode(&meta.mode))
    }

    /// Before the user's message to an AGY task: gives a custom model's orchestrator its
    /// worker, or takes it back from a task that is one no longer.
    pub async fn mount_agy(self: &Arc<Self>, task: &str) -> anyhow::Result<()> {
        let runner = &self.agy_tasks;
        let meta = runner.meta(task).context("AGY タスクが見つかりません")?;
        // A leader has its team's tools; a working task takes no message.
        if meta.team.is_some() || runner.running(task) {
            return Ok(());
        }
        let mut servers = meta.mcp_servers.clone();
        servers.retain(|server| server["name"] != WORKER_SERVER);
        let mut model = None;
        if let Some(custom) = &meta.custom {
            let (chosen, _) = orchestrator(&self.backend.settings.get(), Kind::Agy, custom)
                .context(NOT_THIS_KIND)?;
            if let Some(reason) = self.agy.unusable(&chosen) {
                anyhow::bail!(reason);
            }
            servers.push(crate::agy_tasks::mcp_entry(
                &self.mounted_worker(task, Kind::Agy)?,
            ));
            model = Some(chosen).filter(|chosen| meta.model.as_deref() != Some(chosen));
        }
        self.new_request(task);
        if servers == meta.mcp_servers && model.is_none() {
            return Ok(());
        }
        let patch = agy_tasks::Patch {
            model,
            mcp_servers: Some(servers),
            ..agy_tasks::Patch::default()
        };
        runner.update(task, patch).await?;
        Ok(())
    }
}

pub(super) const NOT_THIS_KIND: &str = "このカスタムモデルは削除されたか、指揮役が変わっています。設定 → カスタムモデルを確かめるか、モデルを選び直してください。";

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
    fn corrections_share_the_original_assignment_limit_and_count_toward_the_total() {
        let request = Request::default();
        let call = |prior: Value| request.reserve(&prior, 7, 3);
        for invalid in [json!(0), json!(1), json!(1.5), json!("1")] {
            assert!(call(invalid).is_err());
        }
        assert!(
            call(Value::Null)
                .unwrap()
                .contains("Assignment 1: 3 revisions left")
        );
        assert!(call(json!(1)).is_ok());
        assert!(call(json!(2)).is_ok());
        assert!(
            call(json!(1))
                .unwrap()
                .contains("Assignment 1: 0 revisions left")
        );
        assert!(call(json!(4)).is_err());
        assert!(
            call(Value::Null)
                .unwrap()
                .contains("Assignment 5: 2 revisions left")
        );
        assert!(call(json!(1)).is_err());
        assert!(call(json!(5)).is_ok());
        assert!(call(json!(6)).is_ok());
        assert!(call(Value::Null).unwrap_err().contains("used up"));
    }

    #[test]
    fn zero_revisions_still_allows_new_work() {
        let request = Request::default();
        assert!(request.reserve(&Value::Null, 2, 0).is_ok());
        assert!(request.reserve(&json!(1), 2, 0).is_err());
        assert!(request.reserve(&Value::Null, 2, 0).is_ok());
    }

    #[test]
    fn cuts_keep_whole_characters() {
        assert_eq!(head("あいう", 4), "あ");
        assert_eq!(tail("あいう", 4), "う");
        assert_eq!(snapshot_name("a/b c", "before"), "custom/a_b_c/before");
    }
}
