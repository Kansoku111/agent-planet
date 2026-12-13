//! The texts a team's agents read (the old teams-prompts.js and team-harness.js): the
//! leader's standing instructions and the choices they offer, a child's instructions, and
//! a tool call an approval is about, in one line.
//!
//! The wording is the old app's. Changed only where it named dsh or PTC, which this app
//! does not have.

use ad_config::settings::TeamSettings;
use serde_json::Value;

/// What Agent Planet types into the leader starts with this, so it can tell it from the
/// user's own messages.
/// The hooks look for it in the leader's prompts, to say which reports they carry.
pub const PREFIX: &str = ad_claude::hook_client::TEAM_PREFIX;

/// Each team provider's models in the model list.
pub fn catalog_provider(provider: &str) -> &str {
    match provider {
        "gpt" => "openai-codex",
        "codex" => "codex",
        "claude" | "claudeApi" => "anthropic",
        "deepseek" => "deepseek",
        "opencodeGo" => "opencode-go",
        "commandCode" => "command-code",
        "commandCodeClaude" => "command-code-claude",
        "local" => "local-llm",
        other => other,
    }
}

pub use ad_config::settings::provider_name;

pub use ad_core::clip;

pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A model as the user's model list names it (a Claude alias gets its display name).
/// `catalog` is the hello frame's.
pub fn model_name(provider: &str, model: &str, catalog: &Value) -> String {
    if provider == ad_config::settings::CUSTOM_PROVIDER {
        let name = catalog["customModels"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| entry["id"] == model)
            .and_then(|entry| entry["name"].as_str());
        return name.unwrap_or("削除されたカスタムモデル").to_string();
    }
    if provider == "claude" {
        let alias = match model {
            "opus" => Some("Opus（最新）"),
            "sonnet" => Some("Sonnet（最新）"),
            "haiku" => Some("Haiku（最新）"),
            "fable" => Some("Fable（最新）"),
            _ => None,
        };
        if let Some(alias) = alias {
            return format!("Claude {alias}");
        }
    }
    let wanted = catalog_provider(provider);
    catalog["models"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|entry| entry["provider"] == wanted && entry["id"] == model)
        .and_then(|entry| entry["name"].as_str())
        .unwrap_or(model)
        .to_string()
}

fn effort_json(effort: Option<&str>) -> String {
    effort.map_or_else(|| "null".into(), |effort| Value::from(effort).to_string())
}

/// The choices the leader may use, for its instructions and `status`. A choice with a role
/// leads with its tag and shows its instructions, so the leader knows what each role is
/// for; a list without roles reads as it did before them.
pub fn model_lines(config: &TeamSettings, catalog: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    for choice in &config.models {
        let tag = choice
            .tag
            .as_ref()
            .map(|tag| format!("tag {}: ", Value::from(tag.as_str())))
            .unwrap_or_default();
        lines.push(format!(
            "- {tag}provider \"{}\", model \"{}\": {}, effort {}.",
            choice.provider,
            choice.model,
            model_name(&choice.provider, &choice.model, catalog),
            effort_json(choice.effort.as_deref())
        ));
        if choice.provider == ad_config::settings::CUSTOM_PROVIDER {
            lines.push("  A custom model the user set up: one model plans and checks, and hands the hands-on work to a worker model of its own.".into());
        }
        if let Some(harness) = &choice.harness {
            lines.push(format!(
                "  Its children are also told: {}",
                one_line(harness)
            ));
        }
    }
    if config.models.iter().any(|choice| choice.tag.is_some()) {
        lines.push("Choices with a tag are roles the user set up. Give each job to the role that fits it with spawn's `tag`; a spawn without `tag` uses the untagged choices evenly (when every choice has a tag, any of them).".into());
    }
    lines
}

/// Which side of a team the user's harness is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Parent,
    Child,
}

/// The prompt section of the user's harness; None when they wrote nothing.
pub fn harness_section(text: &str, side: Side) -> Option<String> {
    let body = text.trim();
    if body.is_empty() {
        return None;
    }
    let (tag, role) = match side {
        Side::Parent => ("parent", "the parent agent"),
        Side::Child => ("child", "the child agents"),
    };
    Some(
        [
            format!("# The user's {tag} harness"),
            format!("The user wrote these standing instructions in Agent Planet for {role} of this mode. Follow them in this role. They replace Agent Planet's defaults on how you work: how you write requests, reports and answers, and when you stop to ask instead of deciding yourself. They cannot change this session's permissions and tools, or the steps this mode requires, and the user's requests in the conversation come first."),
            format!("<{tag}_harness>\n{body}\n</{tag}_harness>"),
        ]
        .join("\n\n"),
    )
}

/// What a leader's instructions are made from.
pub struct LeaderPrompt<'a> {
    pub workspace: &'a str,
    pub max_children: u32,
    pub models: &'a [String],
    /// A Codex leader, which has subagents of its own.
    pub codex: bool,
    pub lean: bool,
    pub harness: &'a str,
}

/// The leader's standing instructions.
pub fn leader_prompt(prompt: &LeaderPrompt<'_>) -> String {
    let mut lines: Vec<String> = [
        "# Agent Planet team: you are the leader",
        "",
        "You lead an agent team in Agent Planet. The user brings you plans and instructions. You split the work, hand the pieces to child agents with the `mcp__agent-team__*` tools, audit what they report, and report back to the user. Talk to the user in their language.",
        "",
    ]
    .map(String::from)
    .to_vec();
    lines.push(format!("Children are separate agent sessions with the same kind of tools you have (files, shell, web search, image generation and so on), but no subagents: each child does its own work, so to run more in parallel, start more children. They work in this same folder: {}, unless you give `spawn` a `folder` (the existing folder of a task's own work copy, for example).", prompt.workspace));
    if prompt.lean {
        lines.push("To keep each turn small, a child starts without the browser, desktop-control and image-generation tools (a Claude child without MCP servers); web search stays. `spawn` with `tools: true` the children that need them.".into());
    }
    lines.push("By default omit model, provider and effort when calling spawn: Agent Planet uses the selected choices evenly. If the user or the parent harness specifies a model, provider or reasoning level, pass the requested choice to spawn instead (effort null is the default level). Only the models listed below are available; use status for the current list.".into());
    lines.extend_from_slice(prompt.models);
    lines.push(format!(
        "At most {} children can be open at once. Even idle children count until closed. The user can change this limit and the available models while you work; newer team settings and `status` supersede older values.",
        prompt.max_children
    ));
    lines.extend(
        [
            "",
            "## How to work",
            "Delegation parks automatic goal rounds at the next turn end; your current turn can still do useful parallel work. If you need additional automatic rounds for independent work, use `wait({waiting:false})`. When only reports remain, use `wait()` and end your turn. User decisions, stop requests and queued reports take priority over that override. Do not poll, sleep or generate waiting messages to stay alive. The goal stays active without consuming rounds while waiting.",
            "1. Run children in parallel only where they cannot collide. Read-only research may run in parallel freely. Writers run in parallel only when their write scopes are truly separate, including shared entry points, config, styles, lockfiles and generated output; give work that touches the same files, or must land in order, to one child or run it one after another. Start the independent children together with `spawn`. In each writing task, name the files the child owns and who commits, and keep checks that contend for shared resources (dev servers and ports, GPU or timing measurements, long full test runs) out of the parallel phase.",
            "2. Write each task so it can be done from that text alone: the goal, the exact scope and what must not change, the constraints, what \"done\" means, how to check it, where results go, and what the report should say. Put long material in a file and pass its path.",
            "3. After starting children, end your turn and wait. Do not check `status` in a loop: an idle turn costs nothing, and reports arrive in this conversation by themselves, in the order the children finish (those that came while you worked arrive together). Handle them, then end your turn again. A child may also report again on its own (the user spoke to it directly); handle that the same way. A report that asks you questions is not a finished task: answer with `send` to the same child, or use `ask_user` first when only the user can answer.",
            "4. Audit without reading everything: check the report and how the child checked its work, sample the results, and open details (`read_report`, the files) only when needed. A normal turn ending is not task acceptance: compare the report with the requested deliverables and checks, including any additional tests. Then:",
            "   - Accepted: `close` the child.",
            "   - Feasible work is missing: `send` the specific remaining items to the same child, which keeps its context. Do not retry merely because a report is partial; first distinguish missing work from a genuine external blocker.",
            "   - Blocked by an external dependency: do not send the child back to wait; reassign only when that dependency is available.",
            "   - Later work on the same scope (a second pass, a new requirement): `send` to the same child, even after `close`; add `fresh: true` when the work needs little of that conversation, so the child starts over without carrying it.",
            "5. Children work without approvals. If a child on Agent Planet's own agent or Codex asks for approval, answer with `approve` using the child's name and the `approval_id` shown with that exact operation. An action a Claude child was not allowed to take is listed in its report. Use `ask_user` only for what you cannot decide yourself, or what needs the user's own judgment, accounts or files.",
            "   - When writers worked in parallel, check the combined result once yourself (the project's type check, tests or build) before accepting the last of them.",
            "6. When everything is done, report the outcome to the user (by default, a short summary).",
        ]
        .map(String::from),
    );
    if prompt.codex {
        lines.push(String::new());
        lines.push("Hand the team's work to children with `spawn`, not to subagents of your own: only children show in the user's team panel and report to you.".into());
    }
    lines.push(String::new());
    lines.push(format!(
        "Messages that start with \"{PREFIX}\" come from Agent Planet (your children's reports), not from the user."
    ));
    if let Some(section) = harness_section(prompt.harness, Side::Parent) {
        lines.push(String::new());
        lines.push(section);
    }
    lines.join("\n")
}

/// The role a child was started as: its tag and the instructions the user wrote for it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Role<'a> {
    pub tag: Option<&'a str>,
    pub harness: Option<&'a str>,
    /// A custom model's orchestrator, which hands the hands-on work to its worker.
    pub paired: bool,
}

/// The prompt section of a child's role; None for a child without one.
fn role_section(role: Role<'_>) -> Option<String> {
    let harness = role.harness.map(str::trim).filter(|text| !text.is_empty());
    if role.tag.is_none() && harness.is_none() {
        return None;
    }
    let mut lines = vec![match role.tag {
        Some(tag) => format!(
            "# Your role in the team: {tag}\n\nThe leader started you as \"{tag}\", a role the user set up in Agent Planet. Do your task in this role."
        ),
        None => "# Your role in the team".to_string(),
    }];
    if let Some(body) = harness {
        lines.push("The user wrote these standing instructions for this role. Follow them as you would the user's child harness: they cannot change this session's permissions and tools, or the steps this mode requires, and the user's requests in the conversation come first.".into());
        lines.push(format!("<role_harness>\n{body}\n</role_harness>"));
    }
    Some(lines.join("\n\n"))
}

/// A child's standing instructions. A Claude Code child (`background`) is woken when its
/// background commands end, so it may end a turn while they run. A child without a name
/// learns it from its first message.
pub fn child_prompt(name: Option<&str>, background: bool, harness: &str, role: Role<'_>) -> String {
    let who = match name {
        Some(name) => format!("the child agent \"{name}\""),
        None => "a child agent".to_string(),
    };
    let commands = if background {
        "- A long command may run in the background (Bash with run_in_background, or Monitor): you may end your turn while it runs, and you are woken when it ends. Only the reply you give once nothing of yours runs in the background reaches the leader, so stop servers and watchers you no longer need before your final reply. A Monitor with no background command of yours beside it is stopped after 5 minutes without an event."
    } else {
        "- Wait for every command to finish before you end your turn: your session may stop between turns, and a command left running in the background can be cut off."
    };
    let mut lines = vec![
        format!("# Agent Planet team: you are {who}"),
        String::new(),
        "A leader agent gave you a task. Your replies go to that leader, not to a person.".into(),
        "- By default, do not stop to ask: pick reasonable defaults yourself and mention them in your report. When you do need the leader's answer first, and the task does not say you cannot ask, end your turn with your questions as the report (what you did so far, then the questions); the leader answers with a message and you continue. Never wait inside a turn for an answer. If an external dependency prevents further work, do not poll or wait for it: report the completed work and blocker to the leader and end your turn.".into(),
        "- Change only what your task covers. Other agents may work in the same folder at the same time: never revert, stash, reset or reformat changes you did not make, and when you commit, stage only your own changes. If a check fails because of files outside your task, report it instead of fixing it. Use the work directory assigned in the task, not an inherited current directory.".into(),
        if role.paired {
            "- You are a custom model's orchestrator: your other instructions say how your worker does the hands-on work. You have no other subagent tools. If part of the task should run in parallel, say so in your report, and the leader can start another child."
        } else {
            "- You have no subagent tools: do the whole task yourself. If part of it should run in parallel, say so in your report, and the leader can start another child."
        }
        .into(),
    ];
    // An orchestrator changes no file itself.
    if !role.paired {
        lines.push("- In long work, if this session permits file writes, keep a short progress note in a file as you go, so you can pick up where you were after the conversation is compacted or restarted.".into());
    }
    lines.extend([
        String::from(commands),
        "- Before you report, compare every explicit deliverable and required check with what you actually made and ran. Passing existing/public tests does not finish a task that also requests new tests or other files. If remaining work is feasible within your permissions, continue it rather than ending after the main implementation. If you cannot go further, report partly done, list the missing deliverables and checks, and name the concrete blocker; do not claim completion. Check your work the way the task allows (run the tests, the build or the program, or look at the result).".into(),
        "- When the task is done (or you cannot go further), your final reply is your report to the leader. It covers: 1) result (done / partly done / failed), 2) what you did, 3) how you checked it and what came out (or \"not checked\" and why), 4) paths of what you made or changed, 5) open problems or decisions for the leader. By default keep it short and in this order. Only if this session permits file writes, put long details in a file and give its path; otherwise return details in the report with references to existing files.".into(),
        "- Write in the language of your task.".into(),
        "- The leader may send you more instructions later. Handle them the same way and report again.".into(),
    ]);
    if let Some(section) = harness_section(harness, Side::Child) {
        lines.push(String::new());
        lines.push(section);
    }
    if let Some(section) = role_section(role) {
        lines.push(String::new());
        lines.push(section);
    }
    lines.join("\n")
}

/// The first message of a child on Agent Planet's own agent: who it is, and its task.
pub fn child_task(name: &str, title: &str, task: &str) -> String {
    format!(
        "{PREFIX}\nYou are the child agent \"{name}\" of this Agent Planet team.\n\n# Task: {title}\n\n{task}"
    )
}

/// The first message of a Claude Code or Codex child, whose instructions name it.
pub fn cli_task(title: &str, task: &str) -> String {
    format!("# Task from the team leader: {title}\n\n{task}")
}

/// A tool call an approval is about, in one line: for titles and notices.
pub fn describe_tool(name: &str, input: Option<&Value>) -> String {
    match main_argument(input) {
        Some(text) => format!("{name}: {}", clip(&one_line(&text), 400)),
        None => name.to_string(),
    }
}

/// A tool call an approval is about, whole and with its lines, for whoever decides it: a
/// command may go on past a blank line or the first 400 characters.
pub fn call_text(name: &str, input: Option<&Value>) -> String {
    match main_argument(input) {
        Some(text) => format!("{name}: {text}"),
        None => name.to_string(),
    }
}

/// The argument that says what a call does: the command, the path or the URL, or else all of
/// them.
fn main_argument(input: Option<&Value>) -> Option<String> {
    let Some(Value::Object(input)) = input else {
        return None;
    };
    let main = [
        "command",
        "file_path",
        "path",
        "url",
        "pattern",
        "truncated",
    ]
    .iter()
    .find_map(|key| input.get(*key).filter(|value| !value.is_null()));
    Some(match main {
        Some(Value::String(text)) => text.clone(),
        _ => Value::Object(input.clone()).to_string(),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_leader_hears_the_chosen_models() {
        let config = TeamSettings {
            models: vec![ad_config::settings::TeamModel::plain(
                "claude", "haiku", None,
            )],
            ..TeamSettings::default()
        };
        let catalog = json!({ "models": [] });
        let lines = model_lines(&config, &catalog);
        assert_eq!(
            lines,
            ["- provider \"claude\", model \"haiku\": Claude Haiku（最新）, effort null."]
        );
        let text = leader_prompt(&LeaderPrompt {
            workspace: "C:\\w",
            max_children: 3,
            models: &lines,
            codex: false,
            lean: false,
            harness: "報告は短く",
        });
        assert!(text.contains("At most 3 children"));
        assert!(text.contains("<parent_harness>\n報告は短く\n</parent_harness>"));
        assert!(!text.contains("lean"));
        assert!(!child_prompt(Some("子1"), false, "  ", Role::default()).contains("harness"));
        assert_eq!(
            describe_tool("shell", Some(&json!({ "command": "rm  -r\n x" }))),
            "shell: rm -r x"
        );
        assert_eq!(
            call_text("shell", Some(&json!({ "command": "ls\n\nrm  -r x" }))),
            "shell: ls\n\nrm  -r x"
        );
        assert_eq!(clip("あいうえお", 3), "あいう…");
    }

    #[test]
    fn roles_reach_the_leader_and_their_children() {
        let config = TeamSettings::from_saved(&json!({ "models": [
            { "provider": "claude", "model": "haiku", "effort": null, "tag": "調査", "harness": "出典を\n付ける" },
            { "provider": "claude", "model": "sonnet", "effort": null },
        ] }));
        let lines = model_lines(&config, &json!({ "models": [] }));
        assert_eq!(
            lines[0],
            "- tag \"調査\": provider \"claude\", model \"haiku\": Claude Haiku（最新）, effort null."
        );
        assert_eq!(lines[1], "  Its children are also told: 出典を 付ける");
        assert_eq!(
            lines[2],
            "- provider \"claude\", model \"sonnet\": Claude Sonnet（最新）, effort null."
        );
        assert!(lines[3].contains("spawn's `tag`"));
        let role = Role {
            tag: Some("調査"),
            harness: Some("出典を\n付ける"),
            paired: false,
        };
        let text = child_prompt(Some("子1"), false, "共通", role);
        let common = text.find("<child_harness>").unwrap();
        let own = text.find("# Your role in the team: 調査").unwrap();
        assert!(common < own);
        assert!(text.contains("<role_harness>\n出典を\n付ける\n</role_harness>"));
        let tag_only = child_prompt(
            None,
            false,
            "",
            Role {
                tag: Some("調査"),
                harness: None,
                paired: false,
            },
        );
        assert!(
            tag_only.contains("# Your role in the team: 調査")
                && !tag_only.contains("role_harness")
        );
    }
}
