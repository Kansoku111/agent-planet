//! The hooks given to every Claude Code this starts, and what their reports say
//! about the task (the old server/terminal-helpers.js).

use std::path::Path;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::EFFORTS;

/// How long a question can wait for its answer in chat (Claude Code's own
/// dialog stays usable throughout).
pub const QUESTION_WAIT_SECS: u64 = 7 * 24 * 60 * 60;

/// Work reported as running whose end never came stops counting after this.
pub const BACKGROUND_STALE: Duration = Duration::from_secs(6 * 60 * 60);

const LABEL_MAX: usize = 300;

/// The subcommands of the server that the hooks run (see `hook_client`).
pub const HOOK_COMMAND: &str = "claude-hook";
pub const QUESTION_COMMAND: &str = "claude-question-hook";
pub const EFFORT_COMMAND: &str = "claude-subagent-effort-hook";

const EVENTS: [&str; 10] = [
    "SessionStart",
    "UserPromptSubmit",
    "PostToolUse",
    // A tool that failed after its approval runs no PostToolUse, which would
    // leave the task "waiting for approval".
    "PostToolUseFailure",
    "Notification",
    "Stop",
    // A turn that ended on an API error (rate limit, overload) runs no Stop.
    "StopFailure",
    "PostModelSwitch",
    // A turn ends (Stop) while its background agents go on working.
    "SubagentStart",
    "SubagentStop",
];

/// Reports that must arrive in order: an old prompt could otherwise be taken
/// for the turn a later failure ended.
const ORDERED: [&str; 6] = [
    "UserPromptSubmit",
    "SubagentStart",
    "SubagentStop",
    "Stop",
    "StopFailure",
    "Notification",
];

#[derive(Debug, Clone, Default)]
pub struct HookOptions<'a> {
    /// Agents Claude Code must not use (see `launch::unrouted_agents`).
    pub denied_agents: &'a [String],
    /// Give Claude Code's subagents a reasoning level.
    pub subagent_effort: bool,
    /// A team's leader starts in bypass mode without the warning dialog.
    pub team_leader: bool,
}

/// One command line that runs `server <subcommand>`. Claude Code runs hooks
/// with Git Bash on Windows, so forward slashes keep the quoting simple.
fn hook_command(server: &Path, subcommand: &str) -> String {
    format!(
        "\"{}\" {subcommand}",
        server.to_string_lossy().replace('\\', "/")
    )
}

/// The `--settings` file: the hooks, and a constant scroll step per wheel event
/// (Claude Code speeds up a quick run of them, which makes a swipe jump).
pub fn settings(server: &Path, options: &HookOptions) -> Value {
    let forward = hook_command(server, HOOK_COMMAND);
    let mut hooks = Map::new();
    for event in EVENTS {
        hooks.insert(
            event.into(),
            json!([{ "hooks": [{ "type": "command", "command": forward, "timeout": 10,
                "async": !ORDERED.contains(&event) }] }]),
        );
    }
    // Waits until the question is answered in chat. Claude Code shows its own
    // dialog meanwhile and ends the hook when it is answered or cancelled there.
    hooks.insert(
        "PermissionRequest".into(),
        json!([{ "matcher": "AskUserQuestion", "hooks": [{ "type": "command",
            "command": hook_command(server, QUESTION_COMMAND), "timeout": QUESTION_WAIT_SECS }] }]),
    );
    let mut before = Vec::new();
    if options.subagent_effort {
        // The reply changes the Agent call before it runs.
        before.push(
            json!({ "matcher": "Agent|Task", "hooks": [{ "type": "command",
            "command": hook_command(server, EFFORT_COMMAND), "timeout": 10 }] }),
        );
    }
    // Claude Code reads these settings at launch. A handoff needs a synchronous
    // veto without restarting it or changing permissions on other turns.
    if !options.team_leader {
        before.push(json!({ "hooks": [{ "type": "command", "command": forward, "timeout": 10 }] }));
    }
    if !before.is_empty() {
        hooks.insert("PreToolUse".into(), Value::Array(before));
    }
    let mut settings = json!({ "wheelScrollAccelerationEnabled": false, "hooks": hooks });
    if !options.denied_agents.is_empty() {
        let deny: Vec<String> = options
            .denied_agents
            .iter()
            .map(|name| format!("Agent({name})"))
            .collect();
        settings["permissions"] = json!({ "deny": deny });
    }
    if options.team_leader {
        settings["skipDangerousModePermissionPrompt"] = true.into();
    }
    settings
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Activity {
    Idle,
    Running,
    Approval,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Work {
    pub id: String,
    pub label: String,
}

/// What a report says about work that goes on after the turn ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackgroundChange {
    pub started: Option<Work>,
    pub stopped: Option<String>,
    /// No agent is running any more.
    pub agents_idle: bool,
    /// Every background task (not agent) running now.
    pub running: Option<Vec<Work>>,
}

impl BackgroundChange {
    fn is_empty(&self) -> bool {
        *self == BackgroundChange::default()
    }
}

/// What a report says about the task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effect {
    pub activity: Activity,
    /// The session Claude Code reports at its start.
    pub session: Option<String>,
    pub transcript: Option<String>,
    /// The conversation moved on.
    pub touched: bool,
    pub finished: bool,
    pub failed: bool,
    /// The model and level in use now (also after a `/model`).
    pub model: Option<String>,
    pub effort: Option<String>,
    pub background: Option<BackgroundChange>,
}

fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key).and_then(Value::as_str)
}

pub fn event_name(input: &Value) -> &str {
    text(input, "hook_event_name").unwrap_or_default()
}

/// A permission or question notification, for reports without a type.
fn mentions_approval(message: &str) -> bool {
    let message = message.to_lowercase();
    ["permission", "approval", "許可"]
        .iter()
        .any(|word| message.contains(word))
}

pub fn effect(input: &Value, activity: Activity) -> Effect {
    let event = event_name(input);
    let mut effect = Effect {
        activity,
        session: None,
        transcript: None,
        touched: false,
        finished: false,
        failed: false,
        model: None,
        effort: input
            .pointer("/effort/level")
            .and_then(Value::as_str)
            .filter(|level| EFFORTS.contains(level))
            .map(str::to_string),
        background: Some(background_change(input, event)).filter(|change| !change.is_empty()),
    };
    match event {
        "SessionStart" => {
            effect.session = text(input, "session_id").map(str::to_string);
            effect.transcript = text(input, "transcript_path").map(str::to_string);
            // Compaction starts a "session" in the middle of a turn.
            if text(input, "source") != Some("compact") {
                effect.activity = Activity::Idle;
            }
            effect.model = text(input, "model").map(str::to_string);
        }
        "UserPromptSubmit" => {
            effect.activity = Activity::Running;
            effect.touched = true;
        }
        "PostToolUse" | "PostToolUseFailure" => {
            if activity == Activity::Approval {
                effect.activity = Activity::Running;
            }
        }
        "Notification" => {
            let kind = text(input, "notification_type").unwrap_or_default();
            if kind == "permission_prompt"
                || kind == "elicitation_dialog"
                || (kind.is_empty()
                    && mentions_approval(text(input, "message").unwrap_or_default()))
            {
                effect.activity = Activity::Approval;
            }
        }
        "Stop" | "StopFailure" => {
            effect.activity = Activity::Idle;
            effect.touched = true;
            effect.finished = true;
            effect.failed = event == "StopFailure";
        }
        "PostModelSwitch" => effect.model = text(input, "to_model").map(str::to_string),
        _ => {}
    }
    effect
}

/// Background work that counts: real workers with an explicit active status.
const WORKERS: [&str; 6] = [
    "shell",
    "monitor",
    "workflow",
    "teammate",
    "cloud session",
    "MCP task",
];
const ACTIVE: [&str; 4] = ["running", "pending", "queued", "in_progress"];

/// Agents and background tasks have separate ids, so agents are followed only
/// by their own start and stop. `TaskCompleted` is about Claude's task list,
/// not background work.
fn background_change(input: &Value, event: &str) -> BackgroundChange {
    let agent = text(input, "agent_id").filter(|id| !id.is_empty());
    let mut change = BackgroundChange::default();
    if event == "SubagentStart"
        && let Some(id) = agent
    {
        let kind = text(input, "agent_type").unwrap_or_default();
        change.started = Some(Work {
            id: id.to_string(),
            label: kind.chars().take(LABEL_MAX).collect(),
        });
    }
    if event == "SubagentStop" {
        change.stopped = agent.map(str::to_string);
    }
    // Claude Code holds back idle_prompt while any background agent runs, so it
    // repairs a missed end of an agent.
    change.agents_idle = event == "Notification"
        && text(input, "notification_type") == Some("idle_prompt")
        && agent.is_none();
    if matches!(event, "Stop" | "StopFailure" | "SubagentStop")
        && let Some(tasks) = input.get("background_tasks").and_then(Value::as_array)
    {
        change.running = Some(
            tasks
                .iter()
                .filter_map(|task| {
                    let kind = text(task, "type").filter(|kind| WORKERS.contains(kind))?;
                    let id = text(task, "id").filter(|id| !id.is_empty())?;
                    let status = text(task, "status").unwrap_or_default().to_lowercase();
                    ACTIVE.contains(&status.as_str()).then(|| Work {
                        id: id.to_string(),
                        label: task_label(task, kind),
                    })
                })
                .collect(),
        );
    }
    change
}

/// What the user sees for a background task: what it was started for, else what
/// it runs.
fn task_label(task: &Value, kind: &str) -> String {
    let tool = [text(task, "server"), text(task, "tool")]
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let label = [
        text(task, "description"),
        text(task, "command"),
        text(task, "name"),
        Some(tool.as_str()),
    ]
    .into_iter()
    .flatten()
    .find(|label| !label.trim().is_empty())
    .unwrap_or(kind);
    label.trim().chars().take(LABEL_MAX).collect()
}

#[derive(Debug, Clone)]
struct Running {
    key: String,
    label: String,
    /// Milliseconds since the epoch, shown to the user.
    since: i64,
    seen: Instant,
}

/// The background work of one running Claude Code, in the order it started.
#[derive(Debug, Default)]
pub struct Background {
    work: Vec<Running>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackgroundWork {
    pub label: String,
    pub since: i64,
}

impl Background {
    /// Drops what has not been heard of for too long.
    pub fn prune(&mut self, now: Instant) {
        self.work
            .retain(|work| now.saturating_duration_since(work.seen) <= BACKGROUND_STALE);
    }

    pub fn len(&self, now: Instant) -> usize {
        self.work
            .iter()
            .filter(|work| now.saturating_duration_since(work.seen) <= BACKGROUND_STALE)
            .count()
    }

    pub fn list(&self, now: Instant) -> Vec<BackgroundWork> {
        self.work
            .iter()
            .filter(|work| now.saturating_duration_since(work.seen) <= BACKGROUND_STALE)
            .map(|work| BackgroundWork {
                label: work.label.clone(),
                since: work.since,
            })
            .collect()
    }

    fn keys(&self) -> Vec<String> {
        self.work.iter().map(|work| work.key.clone()).collect()
    }

    fn put(&mut self, work: Running) {
        match self.work.iter_mut().find(|other| other.key == work.key) {
            Some(other) => *other = work,
            None => self.work.push(work),
        }
    }

    /// Applies a report; true when what runs changed.
    pub fn apply(&mut self, change: &BackgroundChange, now: Instant, now_ms: i64) -> bool {
        self.prune(now);
        let before = self.keys();
        if change.agents_idle {
            self.work.retain(|work| !work.key.starts_with("agent:"));
        }
        if let Some(agent) = &change.started {
            // Ordered reports allow a resumed agent to use its id again.
            self.put(Running {
                key: format!("agent:{}", agent.id),
                label: agent.label.clone(),
                since: now_ms,
                seen: now,
            });
        }
        if let Some(id) = &change.stopped {
            let key = format!("agent:{id}");
            self.work.retain(|work| work.key != key);
        }
        if let Some(running) = &change.running {
            // A list of the other tasks only: it never replaces the agents.
            let (tasks, agents): (Vec<Running>, Vec<Running>) = std::mem::take(&mut self.work)
                .into_iter()
                .partition(|work| work.key.starts_with("task:"));
            self.work = agents;
            for task in running {
                let key = format!("task:{}", task.id);
                let since = tasks
                    .iter()
                    .find(|work| work.key == key)
                    .map_or(now_ms, |work| work.since);
                self.put(Running {
                    key,
                    label: task.label.clone(),
                    since,
                    seen: now,
                });
            }
        }
        self.keys() != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn effect_of(input: Value, activity: Activity) -> Effect {
        effect(&input, activity)
    }

    #[test]
    fn the_settings_run_the_server_for_each_event() {
        let settings = settings(
            Path::new(r"C:\Program Files\Agent Planet\ad-server.exe"),
            &HookOptions::default(),
        );
        assert_eq!(settings["wheelScrollAccelerationEnabled"], false);
        let hooks = settings["hooks"].as_object().unwrap();
        assert_eq!(hooks.len(), 12);
        assert!(hooks["PreToolUse"][0]["hooks"][0].get("async").is_none());
        let stop = &hooks["Stop"][0]["hooks"][0];
        assert_eq!(
            stop["command"],
            "\"C:/Program Files/Agent Planet/ad-server.exe\" claude-hook"
        );
        assert_eq!(stop["async"], false);
        assert_eq!(stop["timeout"], 10);
        assert_eq!(hooks["PostToolUse"][0]["hooks"][0]["async"], true);
        assert_eq!(hooks["SessionStart"][0]["hooks"][0]["async"], true);
        let question = &hooks["PermissionRequest"][0];
        assert_eq!(question["matcher"], "AskUserQuestion");
        assert_eq!(question["hooks"][0]["timeout"], 604_800);
        assert!(question["hooks"][0].get("async").is_none());
        assert!(settings.get("permissions").is_none());
        assert!(settings.get("skipDangerousModePermissionPrompt").is_none());

        let denied = vec!["ocx-gpt".to_string()];
        let full = super::settings(
            Path::new("/opt/ad-server"),
            &HookOptions {
                denied_agents: &denied,
                subagent_effort: true,
                team_leader: true,
            },
        );
        assert_eq!(full["permissions"]["deny"], json!(["Agent(ocx-gpt)"]));
        assert_eq!(full["skipDangerousModePermissionPrompt"], true);
        assert_eq!(full["hooks"]["PreToolUse"][0]["matcher"], "Agent|Task");
    }

    #[test]
    fn each_event_moves_the_task() {
        use Activity::*;
        let started = effect_of(
            json!({ "hook_event_name": "SessionStart", "session_id": "s", "transcript_path": "t",
                "model": "claude-x", "effort": { "level": "high" } }),
            Running,
        );
        assert_eq!(started.activity, Idle);
        assert_eq!(started.session.as_deref(), Some("s"));
        assert_eq!(started.transcript.as_deref(), Some("t"));
        assert_eq!(started.model.as_deref(), Some("claude-x"));
        assert_eq!(started.effort.as_deref(), Some("high"));
        let compacted = effect_of(
            json!({ "hook_event_name": "SessionStart", "source": "compact" }),
            Running,
        );
        assert_eq!(compacted.activity, Running);

        let prompt = effect_of(json!({ "hook_event_name": "UserPromptSubmit" }), Idle);
        assert!(prompt.touched && prompt.activity == Running);
        for event in ["PostToolUse", "PostToolUseFailure"] {
            let input = json!({ "hook_event_name": event, "effort": { "level": "turbo" } });
            assert_eq!(effect_of(input.clone(), Approval).activity, Running);
            assert_eq!(effect_of(input.clone(), Idle).activity, Idle);
            assert_eq!(effect_of(input, Idle).effort, None);
        }
        let notification = |fields: Value| {
            let mut input = json!({ "hook_event_name": "Notification" });
            input
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            effect_of(input, Running).activity
        };
        assert_eq!(
            notification(json!({ "notification_type": "permission_prompt" })),
            Approval
        );
        assert_eq!(
            notification(json!({ "notification_type": "elicitation_dialog" })),
            Approval
        );
        assert_eq!(
            notification(json!({ "notification_type": "idle_prompt", "message": "permission" })),
            Running
        );
        assert_eq!(
            notification(json!({ "message": "Claude needs your Permission" })),
            Approval
        );
        assert_eq!(
            notification(json!({ "message": "許可してください" })),
            Approval
        );
        assert_eq!(notification(json!({ "message": "done" })), Running);

        let stop = effect_of(json!({ "hook_event_name": "Stop" }), Approval);
        assert!(stop.finished && !stop.failed && stop.activity == Idle);
        let failure = effect_of(json!({ "hook_event_name": "StopFailure" }), Running);
        assert!(failure.finished && failure.failed);
        let switched = effect_of(
            json!({ "hook_event_name": "PostModelSwitch", "to_model": "claude-y" }),
            Idle,
        );
        assert_eq!(switched.model.as_deref(), Some("claude-y"));
        assert_eq!(
            effect_of(json!({ "hook_event_name": "Other" }), Running).activity,
            Running
        );
    }

    #[test]
    fn background_work_is_followed_until_it_is_reported_done() {
        let mut background = Background::default();
        let now = Instant::now();
        let apply = |background: &mut Background, input: Value, at: i64| {
            let change = effect(&input, Activity::Running).background;
            change.is_some_and(|change| background.apply(&change, now, at))
        };
        assert!(apply(
            &mut background,
            json!({ "hook_event_name": "SubagentStart", "agent_id": "a1", "agent_type": "Explore" }),
            1
        ));
        // The parent's Stop lists tasks; agents stay.
        let stop = json!({ "hook_event_name": "Stop", "background_tasks": [
            { "id": "b1", "type": "shell", "status": "running", "command": "npm run dev" },
            { "id": "b2", "type": "MCP task", "status": "Queued", "server": "s", "tool": "t" },
            { "id": "b3", "type": "subagent", "status": "running" },
            { "id": "b4", "type": "shell", "status": "completed" },
            { "id": "b5", "type": "monitor", "status": "pending" },
            { "type": "shell", "status": "running" },
        ] });
        assert!(apply(&mut background, stop.clone(), 2));
        let labels = |background: &Background| -> Vec<(String, i64)> {
            background
                .list(now)
                .into_iter()
                .map(|work| (work.label, work.since))
                .collect()
        };
        assert_eq!(
            labels(&background),
            [
                ("Explore".to_string(), 1),
                ("npm run dev".to_string(), 2),
                ("s t".to_string(), 2),
                ("monitor".to_string(), 2)
            ]
        );
        // The same list again changes nothing and keeps when each started.
        assert!(!apply(&mut background, stop, 9));
        assert_eq!(labels(&background)[1].1, 2);
        assert!(apply(
            &mut background,
            json!({ "hook_event_name": "Notification", "notification_type": "idle_prompt" }),
            3
        ));
        assert_eq!(background.len(now), 3);
        // A report without a list says nothing about tasks.
        assert!(!apply(
            &mut background,
            json!({ "hook_event_name": "Stop" }),
            4
        ));
        assert!(apply(
            &mut background,
            json!({ "hook_event_name": "SubagentStart", "agent_id": "a2" }),
            5
        ));
        assert!(apply(
            &mut background,
            json!({ "hook_event_name": "SubagentStop", "agent_id": "a2", "background_tasks": [] }),
            6
        ));
        assert_eq!(background.len(now), 0);

        apply(
            &mut background,
            json!({ "hook_event_name": "SubagentStart", "agent_id": "a3" }),
            7,
        );
        let later = now + BACKGROUND_STALE + Duration::from_secs(1);
        assert_eq!(background.len(later), 0);
        background.prune(later);
        assert!(background.list(now).is_empty());
    }
}
