//! The platform shell tool: `pwsh` on Windows and `bash` elsewhere, as dsh
//! offered it. Running and sandboxing belong to the [`CommandRunner`]; this
//! tool checks the arguments and renders the result.
//!
//! [`CommandRunner`]: ad_core::CommandRunner

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ad_core::{
    CancellationToken, CommandRequest, CommandResult, PermissionMode, Tool, ToolContext,
    ToolOutput, ToolSpec,
};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::args::{Args, invalid};
use crate::{ABORTED, Failure, blocking, finish, paths};

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
/// Bytes of output the model gets, from the end. The runner is expected to cap
/// output itself; this keeps a runner that does not from flooding the context.
const MAX_OUTPUT_BYTES: usize = 64_000;
const UPDATE_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellKind {
    Bash,
    Pwsh,
}

impl ShellKind {
    /// The shell a [`ad_core::CommandRunner`] is expected to use here.
    pub fn platform() -> Self {
        if cfg!(windows) {
            ShellKind::Pwsh
        } else {
            ShellKind::Bash
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            ShellKind::Bash => "bash",
            ShellKind::Pwsh => "pwsh",
        }
    }

    pub(crate) fn guidance(self) -> &'static str {
        match self {
            ShellKind::Bash => {
                "Check the [exit code: N] marker on every bash result; investigate failures before moving on."
            }
            ShellKind::Pwsh => {
                "Non-zero exits are reported as `[exit code: N]` markers; investigate failures before moving on. On Windows a killed process settles as `[exit code: 1]` without a signal marker; treat a bare exit 1 after an interruption as a termination, not a command failure."
            }
        }
    }

    fn description(self, windows_powershell: bool) -> String {
        const SAFETY: &str = "Provide `description` before `command` in the arguments. Before any delete or move, verify that the resolved absolute target path is the intended one; never run it against a computed path you have not checked. ";
        const SANDBOX: &str = "Commands may run under a file sandbox; a file operation it blocks fails with an access error. That is a permission policy: do not retry another way.";
        // Not in dsh, which only ran PowerShell 7. A model writes 7 syntax
        // unless told otherwise.
        const LEGACY: &str = " Here the shell is Windows PowerShell 5.1, not PowerShell 7: `&&`, `||`, `?:`, `??` and `?.` are parse errors, so chain with `;` and test `$?` or `$LASTEXITCODE`. Unless given `-Encoding utf8`, `>` and `Out-File` write UTF-16 and `Set-Content` writes the ANSI code page.";
        let base = match self {
            ShellKind::Bash => format!(
                "Execute a bash command (`bash -c`) and return its stdout/stderr. Each call runs in a fresh shell; pass `workdir` instead of using `cd`. Long output is truncated to its tail. {SAFETY}An unset variable expands to an empty string, so guard variables in such paths with `${{VAR:?}}`. {SANDBOX}"
            ),
            ShellKind::Pwsh => {
                let (program, process) = if windows_powershell {
                    ("powershell", "PowerShell")
                } else {
                    ("pwsh", "pwsh")
                };
                format!(
                    "Execute a PowerShell command (`{program} -Command`) and return its stdout/stderr. Each call runs in a fresh {process} process; pass `workdir` instead of using `cd`. Paths use native Windows form (`C:\\...`); read environment variables with `$env:NAME`. Long output is truncated to its tail. On Windows a force-killed command settles as `[exit code: 1]` without a signal marker — treat it as an interruption, not a command failure. {SAFETY}Do not assign to automatic variables such as `$HOME`; variable names are case-insensitive, so `$home` is the same read-only variable. {SANDBOX}"
                )
            }
        };
        if windows_powershell && self == ShellKind::Pwsh {
            base + LEGACY
        } else {
            base
        }
    }
}

pub struct ShellTool {
    kind: ShellKind,
    windows_powershell: bool,
}

impl ShellTool {
    pub fn new(kind: ShellKind) -> Self {
        ShellTool {
            kind,
            windows_powershell: false,
        }
    }

    /// Pass true when the runner's PowerShell is Windows PowerShell 5.1, which
    /// can differ between permission modes. Only the description changes: the
    /// tool stays `pwsh`, the name the UI and old conversations use. No effect
    /// on `bash`.
    pub fn windows_powershell(mut self, yes: bool) -> Self {
        self.windows_powershell = yes;
        self
    }
}

#[async_trait]
impl Tool for ShellTool {
    fn spec(&self) -> ToolSpec {
        let command = match self.kind {
            ShellKind::Bash => "The bash command to execute.",
            ShellKind::Pwsh => "The PowerShell command to execute.",
        };
        ToolSpec {
            name: self.kind.name().into(),
            description: self.kind.description(self.windows_powershell),
            parameters: json!({
                "type": "object",
                "properties": {
                    "description": { "type": "string", "description": "Clear, concise description of what this command does in active voice, 5-10 words (shown in the UI). Examples: \"ls\" → \"List files in current directory\"; \"git status\" → \"Show working tree status\"; \"npm install\" → \"Install package dependencies\"." },
                    "command": { "type": "string", "description": command },
                    "timeoutMs": { "type": "number", "description": format!("Timeout in milliseconds. Defaults to {DEFAULT_TIMEOUT_MS}, at most {MAX_TIMEOUT_MS}; the command is killed on expiry.") },
                    "workdir": { "type": "string", "description": "Working directory for this command. Defaults to the session workspace; a relative path is resolved against it." },
                },
                "required": ["description", "command"],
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
        on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        finish(run(self.kind, arguments, ctx.clone(), cancel, on_update).await)
    }
}

/// Where the command runs, and which further folders it may write.
///
/// A runner lets a command write below its working directory in
/// workspace-write mode, so a `workdir` outside the workspace would widen the
/// permission to wherever the model pointed.
fn working_directory(
    ctx: &ToolContext,
    workdir: Option<&str>,
) -> Result<(PathBuf, Vec<PathBuf>), Failure> {
    let Some(workdir) = workdir else {
        return Ok((ctx.cwd.clone(), Vec::new()));
    };
    let spelled = paths::spell(&ctx.cwd, workdir)?;
    if !spelled.is_dir() {
        return Err(format!(
            "workdir \"{}\" is not a directory",
            paths::show(&spelled)
        ));
    }
    if ctx.mode != PermissionMode::WorkspaceWrite {
        return Ok((spelled, Vec::new()));
    }
    let real = paths::real_path(&spelled)?;
    let root = paths::real_path(&paths::spell(&ctx.cwd, ".")?)?;
    if !paths::is_within(&real, &root) {
        return Err(paths::denied(
            ctx.mode,
            &format!(
                "workdir \"{}\" is outside the workspace \"{}\"; omit workdir or choose a folder inside the workspace.",
                paths::show(&real),
                paths::show(&root)
            ),
        ));
    }
    // The workspace stays writable while the command runs in a subfolder.
    let extra = if real == root {
        Vec::new()
    } else {
        vec![ctx.cwd.clone()]
    };
    Ok((PathBuf::from(paths::show(&real)), extra))
}

/// The last `max` bytes of `text`, cut at a character boundary.
fn tail_of(text: &str, max: usize) -> &str {
    let mut start = text.len().saturating_sub(max);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

struct Live {
    tail: String,
    sent: Option<Instant>,
}

/// Turns the runner's output chunks into updates that each carry everything so
/// far (its tail), at a rate a UI can follow.
fn forward(on_update: Box<dyn Fn(ToolOutput) + Send + Sync>) -> Box<dyn Fn(&str) + Send + Sync> {
    let live = Mutex::new(Live {
        tail: String::new(),
        sent: None,
    });
    Box::new(move |chunk| {
        let mut live = live.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        live.tail.push_str(chunk);
        if live.tail.len() > 2 * MAX_OUTPUT_BYTES {
            live.tail = tail_of(&live.tail, MAX_OUTPUT_BYTES).to_string();
        }
        if live
            .sent
            .is_none_or(|sent| sent.elapsed() >= UPDATE_INTERVAL)
        {
            live.sent = Some(Instant::now());
            on_update(ToolOutput::text(tail_of(&live.tail, MAX_OUTPUT_BYTES)));
        }
    })
}

async fn run(
    kind: ShellKind,
    arguments: Value,
    ctx: ToolContext,
    cancel: CancellationToken,
    on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
) -> Result<ToolOutput, Failure> {
    let args = Args::new(&arguments)?;
    let command = args.str("command")?;
    if command.trim().is_empty() {
        return Err(invalid("invalid command: expected a non-empty string"));
    }
    if args.str("description")?.trim().is_empty() {
        return Err(invalid("invalid description: expected a non-empty string"));
    }
    let timeout_ms = args
        .optional_positive_number("timeoutMs")?
        .map_or(DEFAULT_TIMEOUT_MS, |ms| {
            (ms.ceil() as u64).min(MAX_TIMEOUT_MS)
        });
    let workdir = args.optional_path("workdir")?.map(str::to_string);
    let command = command.to_string();
    let (cwd, writable_roots) = {
        let ctx = ctx.clone();
        blocking(move || working_directory(&ctx, workdir.as_deref())).await?
    };
    if cancel.is_cancelled() {
        return Err(ABORTED.into());
    }
    let request = CommandRequest {
        command,
        cwd: cwd.clone(),
        env: Vec::new(),
        timeout_ms: Some(timeout_ms),
        writable_roots,
    };
    let result = ctx
        .runner
        .run(request, ctx.mode, cancel.clone(), on_update.map(forward))
        .await
        .map_err(|error| {
            if cancel.is_cancelled() {
                ABORTED.to_string()
            } else {
                format!("{}: {error:#}", kind.name())
            }
        })?;
    if result.aborted {
        return Err(ABORTED.into());
    }
    let mut output = ToolOutput::text(render(&result, timeout_ms, MAX_OUTPUT_BYTES));
    output.details = Some(json!({
        "cwd": paths::show(&cwd),
        "exitCode": result.exit_code,
        "timedOut": result.timed_out,
        "truncated": result.truncated || result.output.len() > MAX_OUTPUT_BYTES,
    }));
    // The history hook will consume this before the smaller preview enters the session.
    // Never label a tail as the original, even when the sandbox itself reached its limit.
    if !result.truncated
        && result.output.len() > MAX_OUTPUT_BYTES
        && result.output.len() <= 1024 * 1024
    {
        output.details.as_mut().expect("shell details")["archiveText"] =
            Value::String(render(&result, timeout_ms, result.output.len()));
    }
    Ok(output)
}

/// dsh's rendering: the output, then markers with the exit status last. A
/// non-zero exit is reported, not an error: the model decides what it means.
fn render(result: &CommandResult, timeout_ms: u64, max: usize) -> String {
    let kept = tail_of(&result.output, max);
    let mut body = kept.to_string();
    if result.truncated || kept.len() < result.output.len() {
        body.push_str("\n[output truncated; full output: (unavailable)]");
    }
    if body.is_empty() {
        body.push_str("(no output)");
    }
    let mut markers = Vec::new();
    if result.timed_out {
        markers.push(format!("[timed out after {timeout_ms}ms]"));
    }
    match result.exit_code {
        Some(0) => {}
        Some(code) => markers.push(format!("[exit code: {code}]")),
        None if result.timed_out => {}
        None => markers.push("[killed by signal: (unknown)]".to_string()),
    }
    if markers.is_empty() {
        return body;
    }
    if !body.ends_with('\n') {
        body.push('\n');
    }
    body + &markers.join("\n")
}
