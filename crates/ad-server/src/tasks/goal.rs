//! Goals: with `/goal`, the user asks for work that goes on by itself until it is done. When
//! the model would stop while the goal is active and armed, the app sends it the next round
//! in the same turn.
//!
//! Only the user starts a goal: the model has no tool for it, only `get_goal` and
//! `update_goal`. Whether the app continues a goal (armed) is never saved, so nothing runs
//! on by itself after a restart; a stop, an error or a cut-off answer disarms it too.
//!
//! The rules and the texts are the old app's, which used DeepSeek Harness (dsh-goal,
//! dsh-goal-round-driver, dsh-tool-goal; MIT) with its own `/goal` command and guidance.

use std::sync::{Arc, Mutex, PoisonError};

use ad_agent::EndDecision;
use ad_core::{
    CancellationToken, ContentBlock, Message, StopReason, Tool, ToolContext, ToolOutput, ToolSpec,
    UserMessage,
};
use anyhow::bail;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Tasks;

/// Rounds after which a goal is blocked, so that it cannot run forever.
const MAX_ROUNDS: u32 = 256;
/// A goal round may report `blocked` only from this round on.
const BLOCKED_AFTER: u32 = 3;

const UPDATE_GUIDANCE: &str = "For update_goal, pause/resume/complete need only goal_id, revision, and action. Do not copy the current objective or round cap into these calls. Omit unused objective, max_goal_rounds, and blocked_reason; if all fields are required, use objective=\"\", max_goal_rounds=0, blocked_reason=\"\". Only edit may replace objective/max_goal_rounds; only blocked uses blocked_reason.";

/// What every task is told about goals, after the tool guidance.
pub fn guidance() -> String {
    format!(
        "Only the user starts a goal, with the /goal command; there is no tool to create one, so do not try or suggest a workaround. After session resume or fork, an active goal is disarmed: when a human asks to continue or resume in any wording or language, use update_goal action resume to rearm it. Mark complete only when the objective is actually achieved. Mark blocked only after the same blocking condition persists for at least {BLOCKED_AFTER} consecutive goal rounds, and report that concrete condition in blocked_reason; difficulty, uncertainty, or useful remaining work is not blocked. {UPDATE_GUIDANCE}"
    )
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Active,
    Paused,
    Blocked,
    Complete,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Phase::Active => "active",
            Phase::Paused => "paused",
            Phase::Blocked => "blocked",
            Phase::Complete => "complete",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BlockReason {
    pub code: String,
    pub message: String,
}

/// A task's goal, as `threads.json` keeps it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Goal {
    pub id: String,
    /// Changes with every change of phase or text; `update_goal` names the one it saw.
    pub revision: u64,
    pub objective: String,
    pub phase: Phase,
    pub rounds_started: u32,
    pub max_goal_rounds: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<BlockReason>,
    /// Whether the app continues it on its own. Never saved.
    #[serde(skip)]
    pub armed: bool,
}

/// The objective of a message that starts with `/goal`, in any case. `None` for other
/// messages. Only the user's own messages are read this way.
pub fn command(text: &str) -> Option<anyhow::Result<String>> {
    let text = text.trim();
    let head = text.get(..5)?;
    let rest = &text[5..];
    if !head.eq_ignore_ascii_case("/goal")
        || !(rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        return None;
    }
    Some(match rest.trim() {
        "" => Err(anyhow::anyhow!("使い方: /goal 達成したい目標")),
        objective => Ok(objective.to_string()),
    })
}

/// A goal not complete yet is changed through the conversation, never overwritten.
pub fn check_replaceable(current: Option<&Goal>) -> anyhow::Result<()> {
    if current.is_some_and(|goal| goal.phase != Phase::Complete) {
        bail!(
            "既存の目標があります。現在の目標の再開・変更・終了を会話で依頼してください。/goalでは上書きしません。"
        );
    }
    Ok(())
}

impl Goal {
    pub fn new(objective: String) -> Self {
        Goal {
            id: format!("goal-{}", uuid::Uuid::new_v4()),
            revision: 1,
            objective,
            phase: Phase::Active,
            rounds_started: 0,
            max_goal_rounds: MAX_ROUNDS,
            blocked_reason: None,
            armed: true,
        }
    }

    /// What the model is told with the `/goal` message.
    pub fn instruction(&self) -> String {
        let data = json!({
            "id": self.id,
            "revision": self.revision,
            "objective": self.objective,
            "maxGoalRounds": self.max_goal_rounds,
        });
        format!(
            "[Agent Desk /goal]\nThe app has already created and armed this session's goal: {data}. Do not create another goal. Work toward this objective within the user's approved scope and the existing workflow rules. Before claiming completion, verify the whole objective, use get_goal, and mark it complete. If work remains, leave it active. Respect questions, approvals, stops, and the configured goal-tool policy; do not invent extra work just to continue."
        )
    }

    fn round_prompt(&self) -> String {
        format!(
            "<goal_round>\nObjective: {}\nRound: {}/{}\n\nContinue working toward the objective in this same session. Treat the current workspace, tool results, and durable session state as authoritative; inspect them instead of assuming earlier narration is still current. Make concrete progress and verify the result. Before claiming completion, gather evidence that the whole objective is achieved, read the current goal, and mark it complete. If work remains, leave the goal active for the next round. Follow the configured goal-tool policy before reporting a blocker.\n</goal_round>",
            Value::from(self.objective.as_str()),
            self.rounds_started,
            self.max_goal_rounds
        )
    }

    fn view(&self) -> Value {
        let mut goal = json!({
            "id": self.id,
            "revision": self.revision,
            "objective": self.objective,
            "phase": self.phase,
            "roundsStarted": self.rounds_started,
            "maxGoalRounds": self.max_goal_rounds,
        });
        if let Some(reason) = &self.blocked_reason {
            goal["blockedReason"] = json!(reason);
        }
        let activation = if self.armed { "armed" } else { "disarmed" };
        json!({ "goal": goal, "activation": activation })
    }

    /// A change of phase, which drops an earlier blocker.
    fn set_phase(&mut self, phase: Phase, armed: bool) {
        self.phase = phase;
        self.armed = armed;
        self.blocked_reason = None;
        self.revision += 1;
    }
}

fn view(goal: Option<&Goal>) -> Value {
    goal.map_or_else(|| json!({ "goal": null }), Goal::view)
}

/// The closing instruction after a goal round marks the goal complete or blocked, so that
/// the model still reports to the user before the turn ends.
fn wrap_up(objective: &str, blocked: Option<&str>) -> String {
    const GROUNDING: &str = "Report only what earlier rounds and tool results in this session actually establish; when a detail is not in the session, say so instead of inventing it. ";
    let objective = Value::from(objective);
    match blocked {
        None => format!(
            "<goal_complete>\nObjective: {objective}\nThe goal is marked complete and this autonomous run is ending. Write the closing message to the user now: state the outcome, summarize what was done and how it was verified, and point to the concrete results (files, commits, or other artifacts). {GROUNDING}Note anything the user should review or do next. Address the user directly. Do not call any more tools in this run; further work waits for the user's next instruction.\n</goal_complete>"
        ),
        Some(reason) => format!(
            "<goal_blocked>\nObjective: {objective}\nBlocked: {}\nThe goal is marked blocked and this autonomous run is ending. Write the closing message to the user now: state what has been completed so far, describe the concrete blocking condition and what you tried, and say exactly what you need from the user to continue. {GROUNDING}Address the user directly. Do not call any more tools in this run; further work waits for the user's next instruction.\n</goal_blocked>",
            Value::from(reason)
        ),
    }
}

/// A goal round the app sent.
#[derive(Clone, Debug, PartialEq)]
struct Round {
    goal_id: String,
    revision: u64,
    number: u32,
    prompt: String,
}

/// Who asked for what the model is doing now.
#[derive(Debug)]
struct Origin {
    /// The user in person: the turn's message, or an instruction added since the last
    /// goal round or the app's message that started the turn.
    direct: bool,
    /// The latest goal round of this turn.
    round: Option<Round>,
    /// The message that started the turn, when the app wrote it (a team's report, say):
    /// until the user adds an instruction, the model may close the goal but not change it.
    opening: Option<Vec<ContentBlock>>,
}

impl Default for Origin {
    fn default() -> Self {
        Origin {
            direct: true,
            round: None,
            opening: None,
        }
    }
}

impl Origin {
    /// Reads a request's messages: after a goal round or the app's message, only a message
    /// the user added since makes the work theirs again; `from_team` tells the subagents'
    /// messages, which do not. (The app adds instructions only to tasks without goals: a
    /// team's children and a preset's workers.) A round or a message that was summarized
    /// away stays the app's.
    fn observe(&mut self, messages: &[Message], from_team: impl Fn(&UserMessage) -> bool) {
        let anchor = |message: &Message| match (&self.round, &self.opening) {
            (Some(round), _) => first_text(message) == Some(&round.prompt),
            // A note the app puts before it (run.rs, for ptc) does not count.
            (None, Some(opening)) => {
                matches!(message, Message::User(user) if user.content.ends_with(opening))
            }
            (None, None) => false,
        };
        if self.round.is_none() && self.opening.is_none() {
            return;
        }
        self.direct = messages.iter().rposition(anchor).is_some_and(|at| {
            messages[at + 1..]
                .iter()
                .any(|message| matches!(message, Message::User(user) if !from_team(user)))
        });
    }
}

fn first_text(message: &Message) -> Option<&str> {
    match message {
        Message::User(user) => user.content.iter().find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        }),
        _ => None,
    }
}

/// The goal of the task whose turn is running.
pub struct GoalRun {
    tasks: Arc<Tasks>,
    thread_id: String,
    origin: Mutex<Origin>,
    /// Whether this turn has the goal tools (`run::goals_offered`).
    offered: bool,
}

impl GoalRun {
    /// `from_app`: the content of the message that started the turn, when the app wrote it.
    pub fn new(
        tasks: Arc<Tasks>,
        thread_id: &str,
        offered: bool,
        from_app: Option<Vec<ContentBlock>>,
    ) -> Arc<Self> {
        let origin = match from_app {
            Some(opening) => Origin {
                direct: false,
                round: None,
                opening: Some(opening),
            },
            None => Origin::default(),
        };
        Arc::new(GoalRun {
            tasks,
            thread_id: thread_id.to_string(),
            origin: Mutex::new(origin),
            offered,
        })
    }

    pub fn tools(self: &Arc<Self>) -> Vec<Arc<dyn Tool>> {
        vec![
            Arc::new(GetGoal(self.clone())),
            Arc::new(UpdateGoal(self.clone())),
        ]
    }

    fn origin(&self) -> std::sync::MutexGuard<'_, Origin> {
        self.origin.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Called with each request's messages, before the model can act on them.
    pub fn observe(&self, messages: &[Message], from_team: impl Fn(&UserMessage) -> bool) {
        self.origin().observe(messages, from_team);
    }

    pub(super) fn parked(&self) -> bool {
        self.tasks
            .owner()
            .is_some_and(|owner| owner.goal_parked(&self.thread_id))
    }

    /// The model would stop here: the next round, while the goal goes on.
    ///
    /// It does not wait between changing the goal and answering, so that an instruction
    /// that arrives meanwhile cannot leave a round counted but not sent.
    pub fn next_round(&self, stop: StopReason, cancel: &CancellationToken) -> EndDecision {
        if cancel.is_cancelled() {
            return EndDecision::Finish;
        }
        if stop == StopReason::Length {
            self.tasks.disarm_goal(&self.thread_id);
            return EndDecision::Finish;
        }
        // A model without the goal tools could never mark the goal done: every round would run
        // until the cap (and on a cloud model, be paid for). The goal waits, armed, for a turn
        // that has them.
        if !self.offered {
            return EndDecision::Finish;
        }
        // A team's leader waiting for reports takes no round; the goal stays armed.
        if self.parked() {
            return EndDecision::Finish;
        }
        enum Next {
            Round(Round),
            Limit(u32),
        }
        let next = self.tasks.edit(&self.thread_id, |thread| {
            let goal = thread.goal.as_mut()?;
            if goal.phase != Phase::Active || !goal.armed {
                return None;
            }
            if goal.rounds_started >= goal.max_goal_rounds {
                let limit = goal.max_goal_rounds;
                goal.set_phase(Phase::Blocked, false);
                goal.blocked_reason = Some(BlockReason {
                    code: "round-limit".into(),
                    message: format!("Goal reached its configured limit of {limit} rounds."),
                });
                return Some(Next::Limit(limit));
            }
            goal.rounds_started += 1;
            Some(Next::Round(Round {
                goal_id: goal.id.clone(),
                revision: goal.revision,
                number: goal.rounds_started,
                prompt: goal.round_prompt(),
            }))
        });
        match next.flatten() {
            Some(Next::Round(round)) => {
                let message = UserMessage {
                    content: vec![ContentBlock::text(round.prompt.clone())],
                    timestamp: ad_core::now_ms(),
                };
                *self.origin() = Origin {
                    direct: false,
                    round: Some(round),
                    opening: None,
                };
                self.tasks.goal_changed(&self.thread_id);
                EndDecision::Continue(vec![message])
            }
            Some(Next::Limit(limit)) => {
                self.tasks.notice(
                    &self.thread_id,
                    "warning",
                    &format!("目標は上限の {limit} ラウンドに達したので止めました。"),
                );
                self.tasks.goal_changed(&self.thread_id);
                EndDecision::Finish
            }
            None => EndDecision::Finish,
        }
    }

    fn read(&self) -> Value {
        view(self.tasks.goal_of(&self.thread_id).as_ref())
    }

    /// `update_goal`: the result for the model, or the reason it is refused.
    fn update(&self, arguments: &Value) -> Result<Vec<ContentBlock>, String> {
        let request = Request::parse(arguments)?;
        let (direct, round) = {
            let origin = self.origin();
            (origin.direct, origin.round.clone())
        };
        let applied = self
            .tasks
            .edit(&self.thread_id, |thread| {
                apply(&mut thread.goal, &request, direct, round.as_ref())
            })
            .ok_or("this task is gone")??;
        self.tasks.goal_changed(&self.thread_id);
        Ok(applied)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    Edit,
    Pause,
    Resume,
    Complete,
    Blocked,
}

/// The arguments of `update_goal`. Empty strings and a cap of 0 are fillers some models
/// send for fields they do not use.
#[derive(Debug)]
struct Request {
    goal_id: String,
    revision: u64,
    action: Action,
    objective: Option<String>,
    max_goal_rounds: Option<f64>,
    blocked_reason: Option<String>,
}

impl Request {
    fn parse(arguments: &Value) -> Result<Self, String> {
        const REF: &str = "goal_id must be non-empty and revision must be a positive safe integer";
        let goal_id = arguments["goal_id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.trim() == *id)
            .ok_or(REF)?;
        let revision = arguments["revision"]
            .as_f64()
            .filter(|value| *value >= 1.0 && value.fract() == 0.0 && *value < 9e15)
            .ok_or(REF)?;
        let action = match arguments["action"].as_str() {
            Some("edit") => Action::Edit,
            Some("pause") => Action::Pause,
            Some("resume") => Action::Resume,
            Some("complete") => Action::Complete,
            Some("blocked") => Action::Blocked,
            _ => return Err("action must be one of edit, pause, resume, complete, blocked".into()),
        };
        let text = |name: &str| {
            arguments[name]
                .as_str()
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        Ok(Request {
            goal_id: goal_id.to_string(),
            revision: revision as u64,
            action,
            objective: text("objective"),
            max_goal_rounds: arguments["max_goal_rounds"]
                .as_f64()
                .filter(|value| *value != 0.0),
            blocked_reason: text("blocked_reason"),
        })
    }
}

/// The authority checks and the change of one `update_goal` call.
fn apply(
    goal: &mut Option<Goal>,
    request: &Request,
    direct: bool,
    round: Option<&Round>,
) -> Result<Vec<ContentBlock>, String> {
    // Whether the call comes from the round of this very goal, which may close it.
    let in_round = !direct
        && round.is_some_and(|round| {
            goal.as_ref().is_some_and(|goal| {
                goal.id == round.goal_id
                    && goal.revision == round.revision
                    && goal.rounds_started == round.number
            })
        });
    // Neither the user's nor a round: a turn the app started, such as a team's report to its
    // leader, which must be able to end the goal.
    let from_app = !direct && round.is_none();
    let closing = matches!(request.action, Action::Complete | Action::Blocked);
    if !direct && !(closing && (in_round || from_app)) {
        return Err(if closing {
            "complete and blocked require a direct human turn or the current goal round".into()
        } else {
            "this goal operation requires a direct human turn on a top-level agent".into()
        });
    }
    let reason = request
        .blocked_reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty());
    if request.action == Action::Blocked {
        if reason.is_none() {
            return Err("blocked_reason is required with action blocked".into());
        }
        let started = goal.as_ref().map_or(0, |goal| goal.rounds_started);
        if in_round && started < BLOCKED_AFTER {
            return Err(format!(
                "blocked requires at least {BLOCKED_AFTER} consecutive goal rounds; current round is {started}"
            ));
        }
    }
    let goal = goal.as_mut().ok_or("no current goal")?;
    if goal.id != request.goal_id || goal.revision != request.revision {
        return Err(format!(
            "stale goal ref \"{}\" revision {}; current is \"{}\" revision {}",
            request.goal_id, request.revision, goal.id, goal.revision
        ));
    }
    let wrong_phase = |goal: &Goal, operation: &str, allowed: &str| {
        format!(
            "cannot {operation} goal \"{}\" from phase \"{}\"; expected {allowed}",
            goal.id,
            goal.phase.name()
        )
    };
    match request.action {
        Action::Edit => {
            if request.objective.is_none() && request.max_goal_rounds.is_none() {
                return Err("goal edit requires objective and/or maxGoalRounds".into());
            }
            let objective = match &request.objective {
                Some(text) if text.trim().is_empty() => {
                    return Err("goal objective must be a non-empty string".into());
                }
                Some(text) => Some(text.trim().to_string()),
                None => None,
            };
            let cap = match request.max_goal_rounds {
                Some(cap) if cap >= 1.0 && cap.fract() == 0.0 && cap <= f64::from(u32::MAX) => {
                    Some(cap as u32)
                }
                Some(_) => return Err("maxGoalRounds must be a positive safe integer".into()),
                None => None,
            };
            if let Some(objective) = objective {
                goal.objective = objective;
            }
            if let Some(cap) = cap {
                goal.max_goal_rounds = cap;
            }
            goal.revision += 1;
        }
        Action::Pause => {
            if goal.phase != Phase::Active {
                return Err(wrong_phase(goal, "pause", "active"));
            }
            goal.set_phase(Phase::Paused, false);
        }
        Action::Resume => {
            match goal.phase {
                Phase::Paused => {
                    return Err(
                        "the model cannot resume a paused goal; the user must resume it".into(),
                    );
                }
                Phase::Complete => {
                    return Err(wrong_phase(goal, "resume", "active or paused or blocked"));
                }
                Phase::Active if goal.armed => {
                    return Err(format!("goal \"{}\" is already active and armed", goal.id));
                }
                Phase::Active | Phase::Blocked => {}
            }
            if goal.rounds_started >= goal.max_goal_rounds {
                return Err(format!(
                    "goal \"{}\" exhausted {} goal rounds; increase maxGoalRounds before resuming",
                    goal.id, goal.max_goal_rounds
                ));
            }
            goal.set_phase(Phase::Active, true);
        }
        Action::Complete => {
            if goal.phase == Phase::Complete {
                return Err(wrong_phase(goal, "complete", "active or paused or blocked"));
            }
            goal.set_phase(Phase::Complete, false);
        }
        Action::Blocked => {
            if goal.phase != Phase::Active {
                return Err(wrong_phase(goal, "block", "active"));
            }
            goal.set_phase(Phase::Blocked, false);
            goal.blocked_reason = Some(BlockReason {
                code: "model-reported".into(),
                message: reason.unwrap_or_default().to_string(),
            });
        }
    }
    let mut content = vec![ContentBlock::text(goal.view().to_string())];
    if closing && in_round {
        let blocked = (request.action == Action::Blocked).then(|| reason.unwrap_or_default());
        content.push(ContentBlock::text(wrap_up(&goal.objective, blocked)));
    }
    Ok(content)
}

struct GetGoal(Arc<GoalRun>);

#[async_trait]
impl Tool for GetGoal {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "get_goal".into(),
            description: "Read the current session goal, including the id and revision that update_goal requires.".into(),
            parameters: json!({ "type": "object", "properties": {} }),
        }
    }

    async fn execute(
        &self,
        _call_id: &str,
        _arguments: Value,
        _ctx: &ToolContext,
        _cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        ToolOutput::text(self.0.read().to_string())
    }
}

struct UpdateGoal(Arc<GoalRun>);

#[async_trait]
impl Tool for UpdateGoal {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "update_goal".into(),
            description: format!("Update the current goal. {UPDATE_GUIDANCE}"),
            parameters: json!({
                "type": "object",
                "properties": {
                    "goal_id": { "type": "string", "description": "Exact id returned by get_goal." },
                    "revision": { "type": "number", "description": "Exact positive revision returned by get_goal." },
                    "action": {
                        "type": "string",
                        "enum": ["edit", "pause", "resume", "complete", "blocked"],
                        "description": "edit, pause, and resume require a direct top-level human request. complete and blocked are also allowed during an automatic continuation of this goal, where blocked is rejected before the configured minimum round count, and in a turn started by a message from the app.",
                    },
                    "objective": { "type": "string", "description": "Replacement objective for edit only. Otherwise omit it, or use an empty string if all fields are required. Do not copy the current objective." },
                    "max_goal_rounds": { "type": "number", "description": "Replacement positive safe-integer cap for edit only. Otherwise omit it, or use 0 if all fields are required. Do not copy the current round cap." },
                    "blocked_reason": { "type": "string", "description": "Required with blocked: the concrete condition that persisted across rounds and blocks progress. Otherwise omit it, or use an empty string if all fields are required." },
                },
                "required": ["goal_id", "revision", "action"],
            }),
        }
    }

    async fn execute(
        &self,
        _call_id: &str,
        arguments: Value,
        _ctx: &ToolContext,
        _cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        match self.0.update(&arguments) {
            Ok(content) => ToolOutput {
                content,
                is_error: false,
                details: None,
            },
            Err(message) => ToolOutput::error(message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_message_that_starts_with_goal_names_an_objective() {
        let objective = |text: &str| command(text).map(|found| found.map_err(|e| e.to_string()));
        assert_eq!(objective("  /Goal\n ship it "), Some(Ok("ship it".into())));
        assert_eq!(
            objective("/goal   "),
            Some(Err("使い方: /goal 達成したい目標".into()))
        );
        for other in ["/goals", "please /goal x", "goal", "/goa", "ゴール"] {
            assert_eq!(objective(other), None, "{other}");
        }
        assert!(check_replaceable(None).is_ok());
        let mut goal = Goal::new("a".into());
        assert!(check_replaceable(Some(&goal)).is_err());
        goal.phase = Phase::Complete;
        assert!(check_replaceable(Some(&goal)).is_ok());
    }

    fn call(goal: &Option<Goal>, action: &str) -> Value {
        let goal = goal.as_ref().unwrap();
        json!({
            "goal_id": goal.id, "revision": goal.revision, "action": action,
            "objective": "", "max_goal_rounds": 0, "blocked_reason": "",
        })
    }

    fn run(
        goal: &mut Option<Goal>,
        arguments: Value,
        direct: bool,
        round: Option<&Round>,
    ) -> Result<Vec<ContentBlock>, String> {
        apply(goal, &Request::parse(&arguments)?, direct, round)
    }

    /// One call without the optional fields.
    fn act(
        goal: &mut Option<Goal>,
        action: &str,
        direct: bool,
        round: Option<&Round>,
    ) -> Result<Vec<ContentBlock>, String> {
        let arguments = call(goal, action);
        run(goal, arguments, direct, round)
    }

    fn round_of(goal: &mut Option<Goal>) -> Round {
        let goal = goal.as_mut().unwrap();
        goal.rounds_started += 1;
        Round {
            goal_id: goal.id.clone(),
            revision: goal.revision,
            number: goal.rounds_started,
            prompt: goal.round_prompt(),
        }
    }

    #[test]
    fn a_goal_round_may_close_the_goal_but_not_change_it() {
        let mut goal = Some(Goal::new("tests pass".into()));
        let round = round_of(&mut goal);
        assert!(
            round
                .prompt
                .contains("Objective: \"tests pass\"\nRound: 1/256\n")
        );
        for action in ["edit", "pause", "resume"] {
            let refused = act(&mut goal, action, false, Some(&round)).unwrap_err();
            assert!(
                refused.contains("requires a direct human turn"),
                "{refused}"
            );
        }
        let mut blocked = call(&goal, "blocked");
        let refused = run(&mut goal, blocked.clone(), false, Some(&round)).unwrap_err();
        assert_eq!(refused, "blocked_reason is required with action blocked");
        blocked["blocked_reason"] = "no key".into();
        let refused = run(&mut goal, blocked.clone(), false, Some(&round)).unwrap_err();
        assert_eq!(
            refused,
            "blocked requires at least 3 consecutive goal rounds; current round is 1"
        );
        round_of(&mut goal);
        let third = round_of(&mut goal);
        let content = run(&mut goal, blocked, false, Some(&third)).unwrap();
        assert_eq!(content.len(), 2, "the result and the closing instruction");
        let ContentBlock::Text { text } = &content[1] else {
            panic!("not text");
        };
        assert!(
            text.starts_with("<goal_blocked>\nObjective: \"tests pass\"\nBlocked: \"no key\"\n")
        );
        let goal_now = goal.as_ref().unwrap();
        assert_eq!(goal_now.phase, Phase::Blocked);
        assert!(!goal_now.armed);
        assert_eq!(
            goal_now.blocked_reason.as_ref().unwrap().code,
            "model-reported"
        );
        // The round's revision is spent: it cannot act again.
        let refused = act(&mut goal, "complete", false, Some(&third)).unwrap_err();
        assert_eq!(
            refused,
            "complete and blocked require a direct human turn or the current goal round"
        );
    }

    #[test]
    fn the_user_in_person_may_do_anything_but_the_model_cannot_resume_a_pause() {
        let mut goal = Some(Goal::new("a".into()));
        goal.as_mut().unwrap().armed = false;
        let content = act(&mut goal, "resume", true, None).unwrap();
        assert_eq!(content.len(), 1);
        assert!(goal.as_ref().unwrap().armed);
        let again = act(&mut goal, "resume", true, None).unwrap_err();
        assert!(again.ends_with("is already active and armed"), "{again}");

        let mut edit = call(&goal, "edit");
        let nothing = run(&mut goal, edit.clone(), true, None).unwrap_err();
        assert_eq!(nothing, "goal edit requires objective and/or maxGoalRounds");
        edit["max_goal_rounds"] = 5.into();
        run(&mut goal, edit.clone(), true, None).unwrap();
        assert_eq!(goal.as_ref().unwrap().max_goal_rounds, 5);
        let stale = run(&mut goal, edit, true, None).unwrap_err();
        assert!(stale.starts_with("stale goal ref"), "{stale}");

        act(&mut goal, "pause", true, None).unwrap();
        let refused = act(&mut goal, "resume", true, None).unwrap_err();
        assert_eq!(
            refused,
            "the model cannot resume a paused goal; the user must resume it"
        );
        let done = act(&mut goal, "complete", true, None).unwrap();
        assert_eq!(
            done.len(),
            1,
            "no closing instruction in the user's own turn"
        );
        assert_eq!(goal.as_ref().unwrap().phase, Phase::Complete);

        assert_eq!(view(None), json!({ "goal": null }));
        let shown = view(goal.as_ref());
        assert_eq!(shown["activation"], "disarmed");
        assert_eq!(shown["goal"]["phase"], "complete");
        let missing = json!({ "goal_id": "g", "revision": 1.5, "action": "complete" });
        assert!(
            Request::parse(&missing)
                .unwrap_err()
                .starts_with("goal_id must be")
        );
    }

    #[test]
    fn a_turn_the_app_starts_may_close_the_goal_until_the_user_adds_an_instruction() {
        let mut goal = Some(Goal::new("a".into()));
        goal.as_mut().unwrap().armed = false;
        for action in ["edit", "pause", "resume"] {
            let refused = act(&mut goal, action, false, None).unwrap_err();
            assert_eq!(
                refused,
                "this goal operation requires a direct human turn on a top-level agent"
            );
        }
        let mut blocked = call(&goal, "blocked");
        blocked["blocked_reason"] = "no key".into();
        let content = run(&mut goal.clone(), blocked, false, None).unwrap();
        assert_eq!(
            content.len(),
            1,
            "no round count and no closing instruction"
        );
        let content = act(&mut goal, "complete", false, None).unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(goal.as_ref().unwrap().phase, Phase::Complete);

        let user = |content: Vec<ContentBlock>| {
            Message::User(UserMessage {
                content,
                timestamp: 0,
            })
        };
        let text = |text: &str| vec![ContentBlock::text(text)];
        let opening = text("report");
        let mut origin = Origin {
            direct: false,
            round: None,
            opening: Some(opening.clone()),
        };
        let mut observe = |messages: &[Message]| {
            origin.observe(messages, |message| {
                first_text(&Message::User(message.clone()))
                    == Some("Background subagent a finished.")
            });
            origin.direct
        };
        let noted = [ContentBlock::text("[ptc note]"), opening[0].clone()];
        assert!(!observe(&[user(text("earlier")), user(noted.to_vec())]));
        assert!(
            !observe(&[
                user(opening.clone()),
                user(text("Background subagent a finished."))
            ]),
            "a subagent's notice is not the user's"
        );
        assert!(observe(&[user(noted.to_vec()), user(text("change it"))]));
        assert!(
            !observe(&[user(text("summary"))]),
            "the message was summarized away"
        );
    }

    #[test]
    fn armed_is_not_saved() {
        let saved = serde_json::to_string(&Goal::new("a".into())).unwrap();
        assert!(!saved.contains("armed"), "{saved}");
        let loaded: Goal = serde_json::from_str(&saved).unwrap();
        assert!(!loaded.armed);
    }

    #[test]
    fn instructions_after_a_round_make_the_users_turn_again() {
        let user = |text: &str| {
            Message::User(UserMessage {
                content: vec![ContentBlock::text(text)],
                timestamp: 0,
            })
        };
        let round = Round {
            goal_id: "g".into(),
            revision: 1,
            number: 1,
            prompt: "<goal_round>1".into(),
        };
        let mut origin = Origin {
            direct: false,
            round: Some(round),
            opening: None,
        };
        let mut observe = |messages: &[Message]| {
            origin.observe(messages, |message| {
                first_text(&Message::User(message.clone()))
                    == Some("Background subagent a finished.")
            });
            origin.direct
        };
        assert!(!observe(&[user("hi"), user("<goal_round>1")]));
        assert!(observe(&[user("<goal_round>1"), user("stop soon")]));
        assert!(
            !observe(&[
                user("<goal_round>1"),
                user("Background subagent a finished.")
            ]),
            "a subagent's notice is not the user's"
        );
        assert!(
            !observe(&[user("summary")]),
            "the round was summarized away"
        );
    }
}
