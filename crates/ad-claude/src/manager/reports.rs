//! What the hooks report, and the checks for turns that end without a report.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

use super::{Event, HookReport, Manager, State, now_ms, same_secret};
use crate::hooks::{self, Activity};
use crate::transcript::TurnStatus;

/// Claude Code's session IDs are UUIDs.
fn is_session_id(text: &str) -> bool {
    text.len() == 36 && text.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '-')
}

/// Esc is looked for this many times.
const ESC_TRIES: u32 = 136;
const ESC_FAST_TRIES: u32 = 16;
/// A session file's start may be a little before the process was recorded.
const START_SLACK_MS: i64 = 5000;

/// When Claude Code's own session file (`sessions/<pid>.json`) says this
/// task's process went idle after the turn began. `None` while it works, or
/// when no file says anything about it: the folder also holds files of other
/// sessions and of processes that ended.
fn claude_idle_since(home: &Path, session: &str, started_ms: i64, running_ms: i64) -> Option<i64> {
    let number = |value: &Value| value.as_i64().or_else(|| value.as_f64().map(|n| n as i64));
    let (_, mine) = std::fs::read_dir(home.join("sessions"))
        .ok()?
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".json"))
        .filter_map(|entry| {
            let info: Value = serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok()?;
            let started = number(&info["startedAt"])?;
            (info["sessionId"] == session && started >= started_ms - START_SLACK_MS)
                .then_some((started, info))
        })
        .max_by_key(|(started, _)| *started)?;
    number(&mine["statusUpdatedAt"])
        .filter(|updated| mine["status"] == "idle" && *updated > running_ms)
}

fn still_for(file: &Path, quiet: Duration) -> bool {
    quiet.is_zero()
        || std::fs::metadata(file)
            .and_then(|stat| stat.modified())
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|still| still >= quiet)
}

/// What a hook's report says of a turn, if it says anything of one.
fn turn_report(event: &str, input: &Value) -> Option<HookReport> {
    let marks = |name: &str| -> Vec<String> {
        input[name]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    };
    match event {
        "UserPromptSubmit" => Some(HookReport::Prompt {
            team_marks: marks("team_marks"),
            preset_marks: marks("task_preset_marks"),
        }),
        "Stop" => Some(HookReport::Stopped { error: None }),
        "StopFailure" => {
            let error = json!({ "error": input["error"],
                "error_details": input["error_details"], "message": input["message"] });
            Some(HookReport::Stopped {
                error: Some(error.to_string()),
            })
        }
        _ => None,
    }
}

/// What a check of one turn started from; a turn begun meanwhile is another.
#[derive(Clone)]
struct Checked {
    generation: u64,
    running_ms: i64,
    cancelled: bool,
}

impl Manager {
    /// A report from the hook of a task's Claude Code. `false` when it does not
    /// come from the task's current process.
    pub fn hook(&self, id: &str, secret: &str, input: &Value) -> bool {
        let mut guard = self.state();
        let state: &mut State = &mut guard;
        if state.record(id).is_none() || !input.is_object() {
            return false;
        }
        let Some(live) = state
            .live
            .get_mut(id)
            .filter(|live| live.alive && same_secret(secret, &live.secret))
        else {
            return false;
        };
        let mut effect = hooks::effect(input, live.activity);
        let event = hooks::event_name(input);
        // Claude Code reports its session before it takes the prompt it
        // started with.
        if live.prompt_pending && event == "SessionStart" {
            effect.activity = live.activity;
        }
        let turn_event = matches!(event, "UserPromptSubmit" | "Stop" | "StopFailure");
        if turn_event {
            live.prompt_pending = false;
        }
        let reported = effect
            .model
            .as_ref()
            .is_some_and(|model| Some(model) != live.model.as_ref())
            || effect
                .effort
                .as_ref()
                .is_some_and(|effort| Some(effort) != live.effort.as_ref());
        if effect.model.is_some() {
            live.model = effect.model;
        }
        if effect.effort.is_some() {
            live.effort = effect.effort;
        }
        let mut cleared_trust = false;
        if event == "SessionStart" {
            cleared_trust = live.trust_required;
            live.session = Some(Instant::now());
            live.trust_required = false;
        }
        // A question answered in Claude Code's own dialog, or left behind by
        // its turn.
        if turn_event
            || (event.starts_with("PostToolUse") && input["tool_name"] == "AskUserQuestion")
        {
            super::prompts::end(live, None);
        }
        let before = live.activity;
        live.activity = effect.activity;
        if live.activity == Activity::Running
            && (before != Activity::Running || event == "UserPromptSubmit")
        {
            live.running_ms = now_ms();
        }
        let activity = live.activity;
        let background_changed = effect
            .background
            .is_some_and(|change| live.background.apply(&change, Instant::now(), now_ms()));
        let mut save = false;
        let mut title = String::new();
        // A switch's hidden task: no window knows it, so nothing is announced of its end.
        let mut hidden = false;
        if let Some(record) = state.record_mut(id) {
            if let Some(session) = effect.session
                && is_session_id(&session)
                && session != record.session_id
            {
                record.session_id = session;
                save = true;
            }
            if let Some(transcript) = effect.transcript
                && record.transcript_path.as_deref() != Some(transcript.as_str())
            {
                record.transcript_path = Some(transcript);
                save = true;
            }
            if effect.touched {
                record.updated_at = now_ms();
                save = true;
            }
            title = record.title.clone();
            hidden = record.usage_fallback_pending;
        }
        if event == "UserPromptSubmit" {
            let routes = self.options().host.settings().usage_fallback_routes;
            super::fallback::turn_started(state, id, input, routes);
            if let Some(record) = state.record_mut(id)
                && record.usage_fallback_error.take().is_some()
            {
                save = true;
            }
        } else if event == "Stop"
            && let Some(live) = state.live.get_mut(id)
        {
            live.usage_turn = None;
        }
        if save {
            self.save(state);
        }
        // Told first: a team tells a report its leader took from a prompt of the user's
        // own, and hears of a failed turn before the idle leader takes the next report.
        if !hidden && let Some(report) = turn_report(event, input) {
            self.options().host.event(Event::Hook {
                id: id.to_string(),
                report,
            });
        }
        if save || reported || background_changed || cleared_trust || before != activity {
            self.changed(state, id);
        }
        if activity == Activity::Approval && before != Activity::Approval {
            self.options().host.event(Event::ApprovalNeeded {
                id: id.to_string(),
                title: title.clone(),
            });
        }
        if effect.finished {
            self.refresh_score(id);
            self.options().host.turn_ended();
            if before != Activity::Idle && !hidden {
                self.options().host.event(Event::TurnFinished {
                    id: id.to_string(),
                    title,
                    failed: effect.failed,
                });
            }
        }
        if event == "StopFailure" {
            self.limit_reported(state, id, input);
        }
        true
    }

    /// A backup for a turn whose Stop hook never came: when the conversation
    /// file has been still for `quiet` and says the last turn ended, the task is
    /// marked idle. A turn stopped before Claude Code answered leaves nothing in
    /// that file either; Claude Code's own report that it went idle ends it
    /// then. `cancelled`: after an Esc, which also ends a waiting approval
    /// without a hook. Whether the task is idle now.
    pub async fn settle(&self, id: &str, quiet: Duration, cancelled: bool) -> bool {
        let (checked, started_ms, session, transcript, scores) = {
            let state = self.state();
            let (Some(record), Some(live)) = (
                state.record(id),
                state.live.get(id).filter(|live| live.alive),
            ) else {
                return false;
            };
            let open = live.activity == Activity::Running
                || (cancelled && live.activity == Activity::Approval);
            if !open {
                return live.activity == Activity::Idle;
            }
            (
                Checked {
                    generation: live.generation,
                    running_ms: live.running_ms,
                    cancelled,
                },
                live.started_ms,
                record.session_id.clone(),
                record.transcript_path.clone(),
                record.response_scores.clone(),
            )
        };
        let manager = self.clone();
        let name = session.clone();
        let ended_in_file = tokio::task::spawn_blocking(move || {
            let file: Option<PathBuf> = manager.transcript_file(transcript.as_deref(), &name);
            file.filter(|file| still_for(file, quiet))
                .is_some_and(|file| {
                    manager
                        .inner
                        .transcripts
                        .last_turn(&file, &scores, manager.options().pricer.as_ref())
                        .ok()
                        .flatten()
                        .is_some_and(|status| status != TurnStatus::Running)
                })
        })
        .await
        .unwrap_or(false);
        if ended_in_file && self.mark_idle(id, &checked, "the conversation file") {
            return true;
        }
        let home = self.options().claude_home.clone();
        let running_ms = checked.running_ms;
        let idle_since = tokio::task::spawn_blocking(move || {
            claude_idle_since(&home, &session, started_ms, running_ms)
        })
        .await
        .ok()
        .flatten();
        let grace = i64::try_from(self.timing().idle_grace.as_millis()).unwrap_or(i64::MAX);
        idle_since.is_some_and(|since| now_ms() - since >= grace)
            && self.mark_idle(id, &checked, "Claude Code's session file")
    }

    /// Marks the checked turn ended, unless another one began meanwhile.
    fn mark_idle(&self, id: &str, checked: &Checked, source: &str) -> bool {
        let mut guard = self.state();
        let state: &mut State = &mut guard;
        let Some(live) = state
            .live_mut(id, checked.generation)
            .filter(|live| live.alive && live.running_ms == checked.running_ms)
        else {
            return false;
        };
        let open = live.activity == Activity::Running
            || (checked.cancelled && live.activity == Activity::Approval);
        if !open {
            return false;
        }
        live.activity = Activity::Idle;
        live.prompt_pending = false;
        super::prompts::end(live, None);
        tracing::info!(
            "terminal {id}: its turn ended without a Stop hook; marked idle from {source}"
        );
        self.changed(state, id);
        self.refresh_score(id);
        self.options().host.turn_ended();
        true
    }

    /// Looks for the end of a turn an Esc may have caused; quickly at first, as
    /// a long command can take a while to write that it was stopped.
    pub(super) fn settle_after_esc(&self, id: &str, generation: u64) {
        let weak = self.weak();
        let id = id.to_string();
        let (fast, slow) = (self.timing().esc_fast, self.timing().esc_slow);
        self.inner.runtime.spawn(async move {
            for tries in 0..ESC_TRIES {
                tokio::time::sleep(if tries < ESC_FAST_TRIES { fast } else { slow }).await;
                let Some(manager) = Manager::upgrade(&weak) else {
                    return;
                };
                let alive = manager
                    .state()
                    .live_mut(&id, generation)
                    .is_some_and(|live| live.alive);
                if !alive || manager.settle(&id, Duration::ZERO, true).await {
                    return;
                }
            }
        });
    }

    /// Checks working tasks for turns that ended without their Stop hook. A
    /// turn dropped before any answer runs no hook at all, which left the task
    /// "working" in the old app until someone pressed Esc.
    pub(super) fn spawn_watchdog(&self) {
        let weak = self.weak();
        let (every, quiet) = (self.timing().watchdog_every, self.timing().watchdog_quiet);
        let task = self.inner.runtime.spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                let Some(manager) = Manager::upgrade(&weak) else {
                    return;
                };
                let running: Vec<String> = manager
                    .state()
                    .live
                    .iter()
                    .filter(|(_, live)| {
                        live.alive
                            && !live.prompt_pending
                            && live.activity == Activity::Running
                            && now_ms() - live.running_ms
                                >= i64::try_from(quiet.as_millis()).unwrap_or(i64::MAX)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in running {
                    manager.settle(&id, quiet, false).await;
                }
            }
        });
        self.keep(task.abort_handle());
    }

    /// A first prompt that never became a turn (no hooks) must not keep the
    /// task working for good.
    pub(super) fn limit_prompt_start(&self, id: &str, generation: u64) {
        let weak = self.weak();
        let id = id.to_string();
        let limit = self.timing().prompt_start_limit;
        self.inner.runtime.spawn(async move {
            tokio::time::sleep(limit).await;
            let Some(manager) = Manager::upgrade(&weak) else {
                return;
            };
            let mut guard = manager.state();
            let state: &mut State = &mut guard;
            let Some(live) = state.live_mut(&id, generation) else {
                return;
            };
            if !live.prompt_pending {
                return;
            }
            live.prompt_pending = false;
            if live.alive && live.activity == Activity::Running {
                live.activity = Activity::Idle;
                manager.changed(state, &id);
            }
        });
    }
}
