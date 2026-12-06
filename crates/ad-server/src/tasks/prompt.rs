//! The base system prompt of an ordinary task. The old app used dsh's; this keeps the parts
//! that decide behavior: the workspace, the shell, the permission mode and how to ask for
//! more, and each tool's guidance. Project instruction files are added after it.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use ad_agent::ProjectInstructions;
use ad_core::{PermissionMode, Tool};

/// The end every agent's prompt shares (a task's turn, a subagent, a one-shot run), in this
/// order: the project's instruction files, the skill catalog, and `user` (the user's standing
/// instructions as [`user_instructions`] words them) last.
pub fn finish(
    mut system: String,
    instructions: Option<&Mutex<ProjectInstructions>>,
    catalog: Option<String>,
    user: Option<String>,
) -> String {
    if let Some(instructions) = instructions {
        system = instructions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .system_prompt(&system);
    }
    for text in [catalog, user].into_iter().flatten() {
        system = format!("{system}\n\n{text}");
    }
    system
}

/// The user's standing instructions, which come last so that nothing later restates over
/// them. The wording is the old app's (instructions-plugin.js).
pub fn user_instructions(body: &str) -> Option<String> {
    let body = body.trim();
    (!body.is_empty()).then(|| {
        format!(
            "# User instructions\n\n\
             The user wrote these standing instructions in Agent Planet's settings. Read them before you start any task and follow them in every reply and action. A request the user makes in the conversation takes precedence when the two conflict.\n\n\
             <user_instructions>\n{body}\n</user_instructions>"
        )
    })
}

/// Combines optional global and local-LLM-only standing instructions into a single
/// [`user_instructions`] section.
pub fn combine_instructions(global: Option<&str>, local: Option<&str>) -> Option<String> {
    let parts: Vec<&str> = [global, local]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    user_instructions(&parts.join("\n\n"))
}

/// Shorter base system prompt for local LLMs. When `has_tools` is false (pure chat mode),
/// omits workspace, shell and permission instructions entirely.
pub fn compact_system_prompt(
    cwd: &Path,
    mode: PermissionMode,
    shell: &str,
    has_tools: bool,
    can_ask: bool,
) -> String {
    let date = chrono::Local::now().format("%Y-%m-%d");
    if !has_tools {
        return format!(
            "You are a helpful assistant in Agent Planet. Reply in the language of the user's latest message.\n\
             Today's date: {date}"
        );
    }
    let platform = match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        other => other,
    };
    let (permissions, asking) = match mode {
        PermissionMode::ReadOnly => (
            "read-only",
            " (retry once with `sandbox_permissions` and `justification` to request access)",
        ),
        PermissionMode::WorkspaceWrite => (
            "workspace-write",
            " (retry once with `sandbox_permissions` and `justification` to request access)",
        ),
        PermissionMode::FullAccess => ("danger-full-access", ""),
    };
    let asking = if can_ask { asking } else { "" };
    format!(
        "You are a coding agent in Agent Planet. Reply in the language of the user's latest message. Verify your work with tools before finishing.\n\
         Workspace: {} ({platform}, {shell}, {date})\n\
         Permissions: {permissions}{asking}",
        cwd.display()
    )
}

/// `shell` names what the shell tool runs, e.g. "Windows PowerShell 5.1". `can_ask`: the
/// agent may ask the user for a wider mode (a subagent cannot).
pub fn system_prompt(
    cwd: &Path,
    mode: PermissionMode,
    shell: &str,
    tools: &[Arc<dyn Tool>],
    can_ask: bool,
) -> String {
    let platform = match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        other => other,
    };
    let (permissions, asking) = match mode {
        PermissionMode::ReadOnly => (
            "read-only: files cannot be changed and commands cannot write anything.",
            " When the task needs a change, retry that exact call once with `sandbox_permissions` (the narrowest wider mode that suffices) and `justification`; the user is asked to approve it.",
        ),
        PermissionMode::WorkspaceWrite => (
            "workspace-write: files can be changed only inside the working directory (and temporary folders); commands are sandboxed the same way.",
            " When the task needs more, retry that exact call once with `sandbox_permissions` and `justification`; the user is asked to approve it.",
        ),
        PermissionMode::FullAccess => (
            "danger-full-access: files and commands are not sandboxed. Be careful with anything destructive or irreversible.",
            "",
        ),
    };
    let asking = if can_ask { asking } else { "" };
    let date = chrono::Local::now().format("%Y-%m-%d");
    let mut prompt = format!(
        "You are a coding agent in Agent Planet, a desktop app. You work in the user's workspace with the tools provided.\n\
         - Reply in the language of the user's latest message.\n\
         - Keep going until the task is done, and check your work with the tools before saying it is done.\n\
         - Report what you did and what you could not do. Never claim a step succeeded without seeing it succeed.\n\
         - Do only what was asked; ask before anything destructive or hard to undo.\n\
         \n\
         Environment:\n\
         - Working directory: {}\n\
         - Platform: {platform}\n\
         - Shell: {shell}\n\
         - Today's date: {date}\n\
         \n\
         Permission mode: {permissions}{asking}",
        cwd.display()
    );
    let guidance: Vec<&str> = tools
        .iter()
        .filter_map(|tool| ad_tools::prompt_guidance(&tool.spec().name))
        .collect();
    if !guidance.is_empty() {
        prompt.push_str("\n\nTool guidance:");
        for line in guidance {
            prompt.push_str("\n- ");
            prompt.push_str(line);
        }
    }
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shared_end_keeps_the_user_instructions_last() {
        let user = user_instructions("短く答えて");
        let prompt = finish("base".into(), None, Some("# Skills".into()), user.clone());
        assert_eq!(prompt, format!("base\n\n# Skills\n\n{}", user.unwrap()));
        assert_eq!(finish("base".into(), None, None, None), "base");
    }
}
