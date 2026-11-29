//! Moving work off a Claude Code task whose usage limit is used up, and the hidden task a
//! switch to Claude Code starts (the old terminals.js and normal-fallback-handoff.js).
//!
//! The server decides where the work goes and carries it over. The manager keeps the state:
//! it reports the limit, and each step of the switch asks here whether the source is still as
//! it was when the limit stopped it. Anything the user does with the source meanwhile calls
//! the switch off. Once the source is retired it is never started again: the message may
//! have reached the new task even when something after it failed.

use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use serde_json::Value;

use super::{Event, Live, Manager, State, not_found};
use crate::hooks::Activity;
use crate::usage_limit::is_usage_limit;

pub(super) const PREPARING: &str = "切り替え先を準備中です";
pub(super) const HANDED_OVER: &str = "このタスクは切り替え済みです。切り替え先で続けてください";
const CHANGED: &str = "元のClaude Codeが作業中か状態が変わったため切り替えを中止しました";
const STILL_RUNNING: &str = "元のClaude Codeの終了を確認できません";
const NOT_SAVED: &str = "切り替えを保存できませんでした";
/// How long the source gets to end before the switch is given up.
const RETIRE_WAIT: Duration = Duration::from_secs(5);

/// The turn a usage limit stopped, as it was when sent.
#[derive(Debug, Clone, PartialEq)]
pub struct LimitedTurn {
    /// Names this switch in the later calls.
    pub ticket: u64,
    pub workspace: String,
    /// The model the process ran (`None`: Claude Code's default).
    pub model: Option<String>,
    pub permission_mode: Option<String>,
    /// SHA-256 (hex) of the trimmed prompt the turn was given.
    pub prompt_hash: Option<String>,
    /// The user's fallback routes (`[{model, effort}]`) as they were when it was sent.
    pub routes: Value,
}

/// What Claude Code was last asked to do, kept while that turn can still stop on a limit.
pub(super) struct UsageTurn {
    pub number: u64,
    pub session_id: String,
    pub hash: Option<String>,
    pub permission_mode: Option<String>,
    /// The app wrote it for a switch: it never leads to another one.
    pub automatic: bool,
    pub routes: Value,
    pub attempted: bool,
}

/// A switch being made from a task.
pub(super) struct Switch {
    ticket: u64,
    pub(super) cancelled: bool,
    generation: u64,
    usage_turn: u64,
    input_ms: i64,
    session_id: String,
    /// The source's process was told to end for it.
    retired: bool,
}

impl State {
    /// Anything the user does with a task calls off a switch from it.
    pub(super) fn call_off_switch(&mut self, id: &str) {
        if let Some(switch) = self.switches.get_mut(id) {
            switch.cancelled = true;
        }
    }

    /// Refuses a hidden task still being prepared, whose ID no window knows yet.
    pub(super) fn refuse_preparing(&self, id: &str) -> anyhow::Result<()> {
        if self
            .record(id)
            .is_some_and(|record| record.usage_fallback_pending)
        {
            bail!(PREPARING);
        }
        Ok(())
    }

    /// Refuses work in a task whose work went to another one.
    pub(super) fn refuse_handed_over(&self, id: &str) -> anyhow::Result<()> {
        self.refuse_preparing(id)?;
        if self
            .record(id)
            .is_some_and(|record| record.fallback_to.is_some())
        {
            bail!(HANDED_OVER);
        }
        Ok(())
    }
}

/// Starts watching the turn a prompt begins.
pub(super) fn turn_started(state: &mut State, id: &str, input: &Value, routes: Value) {
    state.call_off_switch(id);
    state.usage_turns += 1;
    let number = state.usage_turns;
    let session_id = state
        .record(id)
        .map(|record| record.session_id.clone())
        .unwrap_or_default();
    let text = |name: &str| input[name].as_str().map(str::to_string);
    if let Some(live) = state.live.get_mut(id) {
        live.usage_turn = Some(UsageTurn {
            number,
            session_id,
            hash: text("usage_fallback_hash"),
            permission_mode: text("permission_mode"),
            automatic: input["usage_fallback_auto"] == true,
            routes,
            attempted: false,
        });
    }
}

impl Manager {
    /// A turn ended in an error. On a used up limit, the host hears of it once.
    pub(super) fn limit_reported(&self, state: &mut State, id: &str, input: &Value) {
        let error = serde_json::json!({ "error": input["error"],
            "error_details": input["error_details"], "message": input["message"] });
        if state.closing || state.switches.contains_key(id) || !is_usage_limit(&error.to_string()) {
            return;
        }
        let Some(record) = state.record(id) else {
            return;
        };
        // A team moves its own work.
        if record.extra.get("team").is_some_and(|team| !team.is_null())
            || record.fallback_to.is_some()
            || record.usage_fallback_pending
        {
            return;
        }
        let (workspace, chosen) = (record.workspace.clone(), record.model.clone());
        let ticket = state.usage_turns + 1;
        let Some(live) = state.live.get_mut(id) else {
            return;
        };
        let (generation, input_ms) = (live.generation, live.input_ms);
        let model = live.model.clone().or(chosen);
        let Some(turn) = live.usage_turn.as_mut() else {
            return;
        };
        if turn.automatic || turn.attempted {
            return;
        }
        turn.attempted = true;
        let limited = LimitedTurn {
            ticket,
            workspace,
            model,
            permission_mode: turn.permission_mode.clone(),
            prompt_hash: turn.hash.clone(),
            routes: turn.routes.clone(),
        };
        let switch = Switch {
            ticket,
            cancelled: false,
            generation,
            usage_turn: turn.number,
            input_ms,
            session_id: turn.session_id.clone(),
            retired: false,
        };
        state.usage_turns = ticket;
        state.switches.insert(id.to_string(), switch);
        self.options().host.event(Event::UsageLimit {
            id: id.to_string(),
            turn: Box::new(limited),
        });
    }

    fn check_locked(&self, state: &State, id: &str, ticket: u64) -> anyhow::Result<()> {
        let unchanged = || {
            let switch = state.switches.get(id).filter(|s| s.ticket == ticket)?;
            let record = state.record(id)?;
            let live = state.live.get(id)?;
            let turn = live.usage_turn.as_ref()?;
            let as_it_was = !switch.cancelled
                && !state.closing
                && live.generation == switch.generation
                && turn.number == switch.usage_turn
                && live.input_ms == switch.input_ms
                && record.session_id == switch.session_id
                && !record.archived
                && live.background.len(Instant::now()) == 0;
            let process = if switch.retired {
                !live.alive
            } else {
                live.alive
                    && live.activity == Activity::Idle
                    && !live.replacing
                    && !live.stop_requested
            };
            (as_it_was && process).then_some(())
        };
        unchanged().ok_or_else(|| anyhow!(CHANGED))
    }

    /// Fails when the source of the switch `ticket` is no longer as it was.
    pub fn check_switch(&self, id: &str, ticket: u64) -> anyhow::Result<()> {
        self.check_locked(&self.state(), id, ticket)
    }

    /// The point of no return: the source is marked as moved to `target` (`{kind, id}`),
    /// saved, and its Claude Code ended.
    pub async fn retire_for_switch(
        &self,
        id: &str,
        ticket: u64,
        target: Value,
    ) -> anyhow::Result<()> {
        {
            let mut state = self.state();
            self.check_locked(&state, id, ticket)?;
            let record = state.record_mut(id).ok_or_else(not_found)?;
            record.fallback_to = Some(target);
            record.usage_fallback_preparing = true;
            self.save(&state);
        }
        self.flush_checked().await.context(NOT_SAVED)?;
        let mut exited = {
            let mut guard = self.state();
            let state: &mut State = &mut guard;
            self.check_locked(state, id, ticket)?;
            if let Some(switch) = state.switches.get_mut(id) {
                switch.retired = true;
            }
            let live = state.live.get_mut(id).ok_or_else(not_found)?;
            tracing::info!("terminal {id}: ending Claude Code: its work moves to another task");
            live.stop_requested = true;
            live.process.kill();
            live.exited.subscribe()
        };
        let _ = tokio::time::timeout(RETIRE_WAIT, exited.wait_for(|exited| *exited)).await;
        let state = self.state();
        if state.live.get(id).is_some_and(|live: &Live| live.alive) {
            bail!(STILL_RUNNING);
        }
        self.check_locked(&state, id, ticket)
    }

    /// Ends the switch `ticket`. `error` says why it failed, for the source to show; a
    /// switch the user called off says nothing.
    pub fn end_switch(&self, id: &str, ticket: u64, error: Option<&str>) {
        let mut state = self.state();
        let Some(switch) = state.switches.get(id).filter(|s| s.ticket == ticket) else {
            return;
        };
        let cancelled = switch.cancelled;
        state.switches.remove(id);
        let closing = state.closing;
        let Some(record) = state.record_mut(id) else {
            return;
        };
        let was_preparing = std::mem::take(&mut record.usage_fallback_preparing);
        let shown = error.filter(|_| !cancelled && !closing);
        if let Some(error) = shown {
            record.usage_fallback_error = Some(error.to_string());
        }
        if was_preparing || shown.is_some() {
            self.save(&state);
            if !closing {
                self.changed(&state, id);
            }
        }
    }

    /// Shows the hidden task a switch made: from now on it is a task like any other.
    pub async fn reveal(&self, id: &str) -> anyhow::Result<()> {
        {
            let mut state = self.state();
            let record = state.record_mut(id).ok_or_else(not_found)?;
            if !record.usage_fallback_pending {
                return Ok(());
            }
            record.usage_fallback_pending = false;
            self.save(&state);
        }
        if let Err(error) = self.flush_checked().await {
            let mut state = self.state();
            if let Some(record) = state.record_mut(id) {
                record.usage_fallback_pending = true;
            }
            return Err(error.context(NOT_SAVED));
        }
        self.changed(&self.state(), id);
        Ok(())
    }
}
