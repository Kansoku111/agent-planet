//! Permission modes and the approval card, as the old app (dsh) did them: a call that the mode
//! blocks is retried with `sandbox_permissions` (a wider mode) and `justification`, and the
//! user is asked. Approval holds for that one call with those arguments only; nothing widens
//! the task's mode.
//!
//! MCP tools are not asked about and not limited by the mode, as in the old app: their servers
//! run outside the sandbox.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use ad_core::CancellationToken;
use ad_core::{ContentBlock, PermissionMode, Tool, ToolContext, ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::model::{PermissionKind, PermissionOption, mode_name, parse_mode};

pub const PERMISSIONS_ARG: &str = "sandbox_permissions";
pub const JUSTIFICATION_ARG: &str = "justification";
const DENIAL_MARKER: &str = "[sandbox: file access denied under ";

/// The tools that change files or run commands, and what dsh called one of their calls.
pub fn subject(tool: &str) -> Option<&'static str> {
    match tool {
        "write" | "edit" => Some("operation"),
        "pwsh" | "bash" => Some("command"),
        _ => None,
    }
}

fn rank(mode: PermissionMode) -> u8 {
    match mode {
        PermissionMode::ReadOnly => 0,
        PermissionMode::WorkspaceWrite => 1,
        PermissionMode::FullAccess => 2,
    }
}

/// The wider mode a call asks for, if it needs the user's approval. The errors are dsh's, so
/// that models keep their habits. Under full access the arguments are ignored.
pub fn requested_mode(
    arguments: &Value,
    mode: PermissionMode,
) -> Result<Option<PermissionMode>, String> {
    if mode == PermissionMode::FullAccess {
        return Ok(None);
    }
    let present = |name: &str| arguments.get(name).filter(|value| !value.is_null());
    let justification = present(JUSTIFICATION_ARG);
    let Some(permissions) = present(PERMISSIONS_ARG) else {
        return match justification {
            Some(_) => Err(
                "invalid escalation: justification is only valid together with sandbox_permissions"
                    .into(),
            ),
            None => Ok(None),
        };
    };
    match justification {
        None => {
            return Err("invalid escalation: sandbox_permissions requires a justification".into());
        }
        Some(value) if value.as_str().is_none_or(|text| text.trim().is_empty()) => {
            return Err("invalid justification: expected a non-empty sentence".into());
        }
        Some(_) => {}
    }
    let target = permissions
        .as_str()
        .and_then(parse_mode)
        .filter(|target| *target != PermissionMode::ReadOnly)
        .ok_or_else(|| {
            "invalid sandbox_permissions: expected \"workspace-write\" or \"danger-full-access\""
                .to_string()
        })?;
    if target == mode {
        return Ok(None);
    }
    if rank(target) < rank(mode) {
        return Err(format!(
            "sandbox escalation to \"{}\" is not strictly wider than this call's current \"{}\" mode",
            mode_name(target),
            mode_name(mode)
        ));
    }
    Ok(Some(target))
}

pub fn rejected_text(subject: &str, target: PermissionMode) -> String {
    format!(
        "the user rejected escalating this {subject} to \"{}\"; it stays denied, so stop and explain instead of working around it",
        mode_name(target)
    )
}

pub fn cancelled_text(target: PermissionMode) -> String {
    format!(
        "approval for escalating to \"{}\" was cancelled",
        mode_name(target)
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Allowed,
    Rejected,
    Cancelled,
}

const ALLOW_ONCE: &str = "allow-once";
const REJECT_ONCE: &str = "reject-once";

/// The choices on the card. An approval holds for its one call, so there is no "always".
pub fn options() -> Vec<PermissionOption> {
    let option = |id: &str, name: &str, kind| PermissionOption {
        option_id: id.into(),
        name: name.into(),
        kind,
    };
    vec![
        option(ALLOW_ONCE, "Allow once", PermissionKind::AllowOnce),
        option(REJECT_ONCE, "Reject", PermissionKind::RejectOnce),
    ]
}

/// The answer behind the card's `optionId`; none is a question closed without one.
/// `None` for a choice the card did not offer.
pub fn answer_of(option_id: Option<&str>) -> Option<Answer> {
    match option_id {
        Some(ALLOW_ONCE) => Some(Answer::Allowed),
        Some(REJECT_ONCE) => Some(Answer::Rejected),
        None => Some(Answer::Cancelled),
        Some(_) => None,
    }
}

/// A question for the user, sent to the task's run.
pub struct Ask {
    pub call_id: String,
    pub reply: oneshot::Sender<Answer>,
}

struct Grant {
    mode: PermissionMode,
    arguments: Value,
}

/// Approvals given and not used yet, by call ID.
#[derive(Default)]
pub struct Grants(Mutex<HashMap<String, Grant>>);

impl Grants {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Grant>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take(&self, call_id: &str) -> Option<Grant> {
        self.lock().remove(call_id)
    }

    /// Asks the user about one call. Cancelling the run drops this future, which closes the
    /// question.
    pub async fn ask(
        &self,
        asks: &mpsc::UnboundedSender<Ask>,
        call_id: &str,
        arguments: &Value,
        target: PermissionMode,
    ) -> Answer {
        let (reply, answer) = oneshot::channel();
        let ask = Ask {
            call_id: call_id.to_string(),
            reply,
        };
        if asks.send(ask).is_err() {
            return Answer::Cancelled;
        }
        let answer = answer.await.unwrap_or(Answer::Cancelled);
        if answer == Answer::Allowed {
            self.lock().insert(
                call_id.to_string(),
                Grant {
                    mode: target,
                    arguments: arguments.clone(),
                },
            );
        }
        answer
    }
}

/// A built-in tool that changes files or runs commands, with the escalation arguments.
pub struct Escalatable {
    inner: Arc<dyn Tool>,
    subject: &'static str,
    /// Whether the arguments are offered to the model (not under full access).
    offer: bool,
    grants: Arc<Grants>,
}

impl Escalatable {
    /// Wraps the tools that need it and returns the others unchanged.
    pub fn wrap(tool: Arc<dyn Tool>, mode: PermissionMode, grants: &Arc<Grants>) -> Arc<dyn Tool> {
        match subject(&tool.spec().name) {
            Some(subject) => Arc::new(Escalatable {
                inner: tool,
                subject,
                offer: mode != PermissionMode::FullAccess,
                grants: grants.clone(),
            }),
            None => tool,
        }
    }

    fn escalation_hint(&self) -> String {
        format!(
            "[sandbox: escalation available — retry this exact {} once with sandbox_permissions (the narrowest wider mode that suffices) + justification; the approval prompt asks the user]",
            self.subject
        )
    }

    /// Adds dsh's hint to a result the sandbox refused.
    fn hint(&self, mut output: ToolOutput, mode: PermissionMode) -> ToolOutput {
        if mode == PermissionMode::FullAccess {
            return output;
        }
        let text = output.content.iter().find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        });
        let Some(text) = text else { return output };
        let mut added = Vec::new();
        if output.is_error && text.contains(DENIAL_MARKER) {
            added.push(self.escalation_hint());
        } else if self.subject == "command" && denied_command(&output, text) {
            added.push(format!("{DENIAL_MARKER}{} mode]", mode_name(mode)));
            added.push(self.escalation_hint());
        }
        if !added.is_empty() {
            output.content.push(ContentBlock::text(added.join("\n")));
        }
        output
    }
}

/// dsh's test for a command the sandbox refused: it failed and its output says so. The
/// Japanese texts are what Windows prints on a Japanese system.
fn denied_command(output: &ToolOutput, text: &str) -> bool {
    let failed = output
        .details
        .as_ref()
        .and_then(|details| details["exitCode"].as_i64())
        .is_some_and(|code| code != 0);
    failed && looks_denied(text)
}

/// The same hint for a command of a PTC cell (`sh`), which takes the escalation arguments as
/// its options rather than as tool arguments.
pub fn sh_denial_hint(text: &str, exit_code: Option<i32>, mode: PermissionMode) -> Option<String> {
    let failed = exit_code.is_some_and(|code| code != 0);
    (mode != PermissionMode::FullAccess && failed && looks_denied(text)).then(|| {
        format!(
            "{DENIAL_MARKER}{} mode]\n[sandbox: escalation available — run this exact command once more with sh(command, {{sandbox_permissions, justification}}) (the narrowest wider mode that suffices); the approval prompt asks the user]",
            mode_name(mode)
        )
    })
}

fn looks_denied(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "access is denied",
        "access to the path",
        "permission denied",
        "operation not permitted",
        "read-only file system",
        "アクセスが拒否されました",
        "アクセスは拒否されました",
    ]
    .iter()
    .any(|sign| lower.contains(sign))
}

#[async_trait]
impl Tool for Escalatable {
    fn spec(&self) -> ToolSpec {
        let mut spec = self.inner.spec();
        if self.offer
            && let Some(properties) = spec.parameters["properties"].as_object_mut()
        {
            properties.insert(
                PERMISSIONS_ARG.into(),
                json!({
                    "type": "string",
                    "enum": ["workspace-write", "danger-full-access"],
                    "description": format!(
                        "The narrowest wider sandbox mode for a one-shot retry of the exact {} the sandbox just denied; the retry asks the user for approval.",
                        self.subject
                    ),
                }),
            );
            let exact = if self.subject == "command" {
                "this exact command"
            } else {
                "this exact file operation"
            };
            properties.insert(
                JUSTIFICATION_ARG.into(),
                json!({
                    "type": "string",
                    "description": format!(
                        "Required with sandbox_permissions: one sentence for the user explaining why {exact} needs the wider access. Use the language of the user’s current request."
                    ),
                }),
            );
        }
        spec
    }

    fn mutates(&self) -> bool {
        self.inner.mutates()
    }

    async fn execute(
        &self,
        call_id: &str,
        arguments: Value,
        ctx: &ToolContext,
        cancel: CancellationToken,
        on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        let grant = self.grants.take(call_id);
        let target = match requested_mode(&arguments, ctx.mode) {
            Ok(target) => target,
            Err(message) => return ToolOutput::error(format!("Error: {message}")),
        };
        let mut ctx = ctx.clone();
        if let Some(target) = target {
            match grant {
                Some(grant) if grant.mode == target && grant.arguments == arguments => {
                    ctx.mode = grant.mode;
                }
                // Never run with more than was approved.
                _ => return ToolOutput::error(format!("Error: {}", cancelled_text(target))),
            }
        }
        let mut arguments = arguments;
        if let Some(object) = arguments.as_object_mut() {
            object.remove(PERMISSIONS_ARG);
            object.remove(JUSTIFICATION_ARG);
        }
        let output = self
            .inner
            .execute(call_id, arguments, &ctx, cancel, on_update)
            .await;
        self.hint(output, ctx.mode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn only_a_wider_mode_with_a_reason_asks() {
        use PermissionMode::{FullAccess, ReadOnly, WorkspaceWrite};
        let ask = |mode: &str, why: &str| json!({ PERMISSIONS_ARG: mode, JUSTIFICATION_ARG: why });
        assert_eq!(requested_mode(&json!({}), ReadOnly), Ok(None));
        assert_eq!(
            requested_mode(&ask("workspace-write", "why"), ReadOnly),
            Ok(Some(WorkspaceWrite))
        );
        assert_eq!(
            requested_mode(&ask("danger-full-access", "why"), WorkspaceWrite),
            Ok(Some(FullAccess))
        );
        assert_eq!(
            requested_mode(&ask("workspace-write", "why"), WorkspaceWrite),
            Ok(None)
        );
        assert_eq!(requested_mode(&ask("nonsense", ""), FullAccess), Ok(None));
        assert!(requested_mode(&ask("danger-full-access", " "), ReadOnly).is_err());
        assert!(requested_mode(&ask("read-only", "why"), WorkspaceWrite).is_err());
        assert!(requested_mode(&json!({ PERMISSIONS_ARG: "workspace-write" }), ReadOnly).is_err());
        assert!(requested_mode(&json!({ JUSTIFICATION_ARG: "why" }), ReadOnly).is_err());
    }

    /// Records the mode each call ran under.
    struct Probe;

    #[async_trait]
    impl Tool for Probe {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "write".into(),
                description: String::new(),
                parameters: json!({ "type": "object", "properties": {} }),
            }
        }

        async fn execute(
            &self,
            _call_id: &str,
            arguments: Value,
            ctx: &ToolContext,
            _cancel: CancellationToken,
            _on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
        ) -> ToolOutput {
            ToolOutput::text(format!("{} {arguments}", mode_name(ctx.mode)))
        }
    }

    struct NoRunner;

    #[async_trait]
    impl ad_core::CommandRunner for NoRunner {
        async fn run(
            &self,
            _request: ad_core::CommandRequest,
            _mode: PermissionMode,
            _cancel: CancellationToken,
            _on_output: Option<ad_core::OutputCallback>,
        ) -> anyhow::Result<ad_core::CommandResult> {
            anyhow::bail!("not used")
        }
    }

    #[tokio::test]
    async fn approval_widens_only_the_approved_call() {
        let grants = Arc::new(Grants::default());
        let tool = Escalatable::wrap(Arc::new(Probe), PermissionMode::ReadOnly, &grants);
        assert!(tool.spec().parameters["properties"][PERMISSIONS_ARG].is_object());
        let ctx = ToolContext {
            cwd: PathBuf::from("."),
            mode: PermissionMode::ReadOnly,
            runner: Arc::new(NoRunner),
        };
        let arguments = json!({ "file_path": "a", PERMISSIONS_ARG: "workspace-write",
                                 JUSTIFICATION_ARG: "need it" });
        let run = |call_id: &'static str, arguments: Value| {
            let (tool, ctx) = (tool.clone(), ctx.clone());
            async move {
                let output = tool
                    .execute(call_id, arguments, &ctx, CancellationToken::new(), None)
                    .await;
                super::super::transcript::output_text(&output)
            }
        };
        // Without an approval the call does not run at all.
        assert!(
            run("c1", arguments.clone())
                .await
                .starts_with("Error: approval")
        );

        let (asks, mut questions) = mpsc::unbounded_channel();
        let answering = tokio::spawn(async move {
            let question: Ask = questions.recv().await.unwrap();
            question.reply.send(Answer::Allowed).unwrap();
        });
        let answer = grants
            .ask(&asks, "c1", &arguments, PermissionMode::WorkspaceWrite)
            .await;
        answering.await.unwrap();
        assert_eq!(answer, Answer::Allowed);
        // Other arguments, other calls and a second use get nothing.
        let mut other = arguments.clone();
        other["file_path"] = "b".into();
        assert!(run("c1", other).await.starts_with("Error: approval"));
        assert!(
            run("c1", arguments.clone())
                .await
                .starts_with("Error: approval")
        );

        let (asks, mut questions) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let question: Ask = questions.recv().await.unwrap();
            question.reply.send(Answer::Allowed).unwrap();
        });
        grants
            .ask(&asks, "c2", &arguments, PermissionMode::WorkspaceWrite)
            .await;
        assert_eq!(
            run("c2", arguments.clone()).await,
            r#"workspace-write {"file_path":"a"}"#
        );
        assert!(run("c2", arguments).await.starts_with("Error: approval"));
        assert_eq!(
            run("c3", json!({ "file_path": "a" })).await,
            r#"read-only {"file_path":"a"}"#
        );
    }
}
