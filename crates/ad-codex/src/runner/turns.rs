//! Turns: starting a run, the run itself against the app-server, and more instructions for it.

use super::*;

impl Runner {
    // ------------------------------------------------------------- turns

    /// Starts a turn. `context` is sent before `text` but is not shown as the user's message.
    pub fn run(
        &self,
        id: &str,
        text: &str,
        images: Vec<Image>,
        context: &str,
    ) -> anyhow::Result<Value> {
        self.start_run(id, text, images, context, false)
            .map(|(summary, _)| summary)
    }

    /// A turn-scoped sandbox: do not change the task's saved permissions.
    pub fn request_handoff(&self, id: &str, text: &str) -> anyhow::Result<()> {
        self.start_run(id, text, Vec::new(), "", true).map(|_| ())
    }

    /// Like `run`, and returns once Codex has taken the turn.
    pub async fn run_to_start(
        &self,
        id: &str,
        text: &str,
        images: Vec<Image>,
        context: &str,
    ) -> anyhow::Result<()> {
        let (_, ready) = self.start_run(id, text, images, context, false)?;
        wait_ready(ready)
            .await
            .map(|_| ())
            .map_err(|error| anyhow!(error))
    }

    fn start_run(
        &self,
        id: &str,
        text: &str,
        images: Vec<Image>,
        context: &str,
        handoff: bool,
    ) -> anyhow::Result<(Value, Ready)> {
        let (summary, run, ready) = {
            let _writing = lock(&self.writing);
            let loaded = match self.state().entries.get(id) {
                None => bail!("Codex タスクが見つかりません"),
                Some(entry) => entry.turns.is_some(),
            };
            let from_disk = if loaded {
                None
            } else {
                Some(self.files.load_turns(id)?)
            };
            self.publish(|state, events| {
                if state.closing {
                    bail!("アプリを終了しています");
                }
                if state.live.contains_key(id) {
                    return Err(Busy::Running.into());
                }
                if state.configuring.contains(id) {
                    return Err(Busy::Configuring.into());
                }
                if text.trim().is_empty() && images.is_empty() {
                    bail!("メッセージが空です");
                }
                state.next_run += 1;
                let run = state.next_run;
                let entry = state
                    .entries
                    .get_mut(id)
                    .context("Codex タスクが見つかりません")?;
                if entry.turns.is_none() {
                    entry.turns = from_disk;
                }
                let turns = entry.turns.get_or_insert_default();
                let key = Uuid::new_v4().to_string();
                let baseline_known = turns.is_empty() || !entry.meta.token_total.is_null();
                let accounting = Accumulator::new(&entry.meta.token_total, baseline_known);
                let mut context = context.to_string();
                if let Some(note) =
                    ad_core::handoff::Handoff::first_context(&entry.meta.extra, turns)
                {
                    context.insert_str(0, &note);
                }
                turns.push(new_turn(&key, text, &images));
                entry.meta.updated_at = now();
                entry.meta.status = "running".into();
                if entry.meta.title == NEW_TITLE {
                    let line = text.trim().split('\n').next().unwrap_or("").trim_end();
                    let line = if line.is_empty() {
                        "画像付きタスク"
                    } else {
                        line
                    };
                    entry.meta.title = clip(line, 120);
                }
                entry.changed();
                let (ready, receiver) = watch::channel(None);
                state.live.insert(
                    id.to_string(),
                    Live {
                        run,
                        turn_key: key,
                        codex_turn: None,
                        acknowledged: false,
                        handoff,
                        early_completion: None,
                        ended: false,
                        stopping: false,
                        ready,
                        done: CancellationToken::new(),
                        accounting,
                        baseline_known,
                        usage: None,
                        timing: Timing::default(),
                        context,
                        refusal: None,
                        publish_scheduled: false,
                    },
                );
                state.task_event(id, events);
                state.turn_event(id, events);
                let summary = state.summary(id).context("Codex タスクが見つかりません")?;
                Ok((summary, run, receiver))
            })?
        };
        let (runner, task) = (self.arc(), id.to_string());
        tokio::spawn(async move {
            if let Err(error) = runner.execute(&task, run).await {
                let stopping = runner
                    .state()
                    .live_run(&task, run)
                    .is_some_and(|live| live.stopping);
                let status = if stopping {
                    Status::Stopped
                } else {
                    Status::Error
                };
                runner.finish(&task, run, status, Some(format!("{error:#}")));
            }
        });
        Ok((summary, ready))
    }

    /// Sends a message: a new turn, or more instructions for the running one. Returns once
    /// Codex has taken it.
    pub async fn send(&self, id: &str, text: &str, images: Vec<Image>) -> anyhow::Result<()> {
        if text.trim().is_empty() && images.is_empty() {
            bail!("メッセージが空か形式が不正です");
        }
        if self.running(id) {
            if !self.steer(id, text, images).await? {
                bail!("追加指示を送信できませんでした");
            }
            return Ok(());
        }
        self.run_to_start(id, text, images, "").await
    }

    fn phase(&self, id: &str, run: u64) -> Phase {
        match self.state().live_run(id, run) {
            None => Phase::Ended,
            Some(live) if live.ended => Phase::Ended,
            Some(live) if live.stopping => Phase::Stopping,
            Some(_) => Phase::Going,
        }
    }

    /// Whether to go on starting the turn; ends a run that was asked to stop.
    fn keep_going(&self, id: &str, run: u64) -> bool {
        match self.phase(id, run) {
            Phase::Going => true,
            Phase::Ended => false,
            Phase::Stopping => {
                self.finish(id, run, Status::Stopped, None);
                false
            }
        }
    }

    async fn execute(&self, id: &str, run: u64) -> anyhow::Result<()> {
        self.save(id).await?;
        let (meta, turn_key, text, images, context, reload, handoff) = {
            let mut state = self.state();
            let Some(live) = state.live_run(id, run) else {
                return Ok(());
            };
            let (key, context, handoff) =
                (live.turn_key.clone(), live.context.clone(), live.handoff);
            let entry = state.entries.get_mut(id).context("no task")?;
            let reload = std::mem::take(&mut entry.reload);
            let meta = entry.meta.clone();
            let user = entry.live_turn().context("no turn")?["user"].clone();
            let images: Vec<Image> = serde_json::from_value(user["images"].clone())?;
            let text = user["text"].as_str().unwrap_or("").to_string();
            (meta, key, text, images, context, reload, handoff)
        };
        // Until the conversation is loaded again, a turn that ends early (stopped, no model,
        // a failed request) hands the reload on to the next one.
        let mut reload = Reload {
            runner: self,
            id,
            pending: reload,
        };
        // Held for the whole turn, so that the server stays up.
        let _lease = self.server.lease().await?;
        if !self.keep_going(id, run) {
            return Ok(());
        }
        let mut input = input::build(
            &self.server,
            &text,
            &images,
            &self.attachments,
            &meta.workspace,
        )
        .await;
        if !context.is_empty() {
            input.insert(0, input::context_item(&context));
        }
        // The model and its account are read together: never authorize with another read.
        let choice = self
            .selection(meta.model.as_deref(), meta.effort.as_deref())
            .await?;
        if meta.session_id.is_some() && meta.account_key.is_none() {
            bail!("Codex のサインイン先を照合できません。新しいタスクを作成してください。");
        }
        if meta.account_key.is_some() && choice.account_key != meta.account_key {
            bail!("Codex のサインイン先が変わりました。新しいタスクを作成してください。");
        }
        // GP's Fast toggle was removed: a task saved with it on, or a thread started with the
        // priority tier, gets the standard tier for every turn, never a faster and costlier
        // one the user cannot see.
        let standard_tier = !meta.is_team() && !meta.is_subagent() && choice.fast;
        if !self.keep_going(id, run) {
            return Ok(());
        }
        let model = meta.model.clone();
        let effort = meta.effort.clone().filter(|effort| !effort.is_empty());
        let params = self.thread_params(&meta);
        let resume = |thread: &str| {
            let mut params = params.clone();
            params["threadId"] = thread.into();
            params["excludeTurns"] = true.into();
            params
        };
        let mut result = match &meta.session_id {
            Some(thread) => self.server.request("thread/resume", resume(thread)).await?,
            None => {
                let mut params = params.clone();
                params["ephemeral"] = false.into();
                params["serviceName"] = "agent_desk_tasks".into();
                let result = self.server.request("thread/start", params).await?;
                // A catalog refresh can replace an unavailable mode with the model default.
                if effort.as_deref() == Some("persistent")
                    && result["reasoningEffort"] != "persistent"
                {
                    bail!("Codex が持続モードを適用しなかったため、送信を中止しました。");
                }
                // A new conversation reads the MCP servers anyway.
                reload.pending = false;
                result
            }
        };
        // A conversation still loaded keeps the config it was loaded with and ignores the
        // resume's, so a changed level would reach the model only as a weak update in the
        // middle of the conversation, and changed MCP servers not at all. Unloading it first
        // makes the resume apply them.
        if let Some(thread) = &meta.session_id {
            let stale = |result: &Value| {
                effort
                    .as_ref()
                    .is_some_and(|effort| result["reasoningEffort"].as_str() != Some(effort))
            };
            if reload.pending || stale(&result) {
                self.server
                    .request("thread/unsubscribe", json!({ "threadId": thread }))
                    .await?;
                result = self.server.request("thread/resume", resume(thread)).await?;
                reload.pending = false;
                if stale(&result) {
                    bail!(
                        "Codex の会話に選択した推論レベルを反映できませんでした。新しいタスクを作成してください。"
                    );
                }
            }
        }
        if matches!(self.phase(id, run), Phase::Ended) {
            return Ok(());
        }
        let thread = result["thread"]["id"]
            .as_str()
            .filter(|thread| !thread.is_empty())
            .context("Codex の会話IDを取得できませんでした")?
            .to_string();
        if meta
            .session_id
            .as_ref()
            .is_some_and(|known| *known != thread)
        {
            bail!("Codex の会話IDが一致しません。新規会話へ切り替えず停止しました。");
        }
        {
            let mut state = self.state();
            state.sessions.insert(thread.clone(), id.to_string());
            let entry = state.entries.get_mut(id).context("no task")?;
            entry.meta.session_id = Some(thread.clone());
            entry.changed();
        }
        self.save(id).await?;
        if !self.keep_going(id, run) {
            return Ok(());
        }
        let mut turn_params = json!({
            "threadId": thread, "clientUserMessageId": turn_key, "input": input,
            "model": model, "effort": effort, "cwd": meta.workspace,
            "approvalPolicy": approval_policy(&meta),
            "sandboxPolicy": sandbox_policy(&meta.permission_mode, &meta.workspace),
        });
        if handoff {
            turn_params["approvalPolicy"] = "never".into();
            turn_params["sandboxPolicy"] = sandbox_policy("read-only", &meta.workspace);
        }
        if standard_tier {
            turn_params["serviceTierForTurn"] = "default".into();
        }
        let response = self.server.request("turn/start", turn_params).await?;
        let accepted = now();
        let turn_id = response["turn"]["id"]
            .as_str()
            .filter(|turn| !turn.is_empty())
            .map(str::to_string);
        let (early, stopping, done, received) = {
            let mut state = self.state();
            let Some(live) = state.live_run(id, run).filter(|live| !live.ended) else {
                return Ok(());
            };
            let turn_id = turn_id.context("Codex のターンIDを取得できませんでした")?;
            if live
                .codex_turn
                .as_ref()
                .is_some_and(|known| *known != turn_id)
            {
                bail!("Codex のターンIDが一致しません");
            }
            live.codex_turn = Some(turn_id.clone());
            live.acknowledged = true;
            live.timing.start(accepted);
            live.ready.send_if_modified(|ready| {
                let first = ready.is_none();
                if first {
                    *ready = Some(Ok(turn_id.clone()));
                }
                first
            });
            (
                live.early_completion.take(),
                live.stopping.then_some(turn_id),
                live.done.clone(),
                state
                    .entries
                    .get_mut(id)
                    .is_some_and(Entry::received_handoff),
            )
        };
        if received {
            self.schedule_save(id, SAVE_DELAY);
        }
        if let Some(completion) = early {
            self.notification("turn/completed", &completion);
        }
        self.publish(|state, events| state.task_event(id, events));
        if let Some(turn_id) = stopping
            && !matches!(self.phase(id, run), Phase::Ended)
        {
            self.server
                .request(
                    "turn/interrupt",
                    json!({ "threadId": thread, "turnId": turn_id }),
                )
                .await?;
        }
        done.cancelled().await;
        Ok(())
    }

    /// The parameters `thread/start` and `thread/resume` share.
    fn thread_params(&self, meta: &Meta) -> Value {
        let mut instructions = vec![(self.instructions)(meta), meta.instructions.clone()];
        instructions.extend(
            self.mcp_guidance
                .iter()
                .filter(|(name, _)| meta.mcp_servers.contains_key(name))
                .map(|(_, text)| text.clone()),
        );
        instructions.retain(|text| !text.is_empty());
        let mut config = json!({
            "mcp_servers": meta.mcp_servers,
            // Background workers report to their owner: they must not wait for a form nobody
            // sees.
            "features.default_mode_request_user_input": !meta.is_subagent() && !meta.is_team_child(),
            "features.multi_agent": false, "features.goals": false, "features.hooks": false,
            "features.plugins": false, "web_search": "cached", "features.shell_tool": true,
            "features.unified_exec": true,
        });
        // The chosen level must be the conversation's own: sent only with turn/start, it
        // reaches the model as a mid-conversation update that applies weakly (measured with
        // the old app: max behaved like medium to high). It is not saved with the
        // conversation, so every resume passes it.
        if let Some(effort) = meta.effort.as_ref().filter(|effort| !effort.is_empty()) {
            config["model_reasoning_effort"] = effort.as_str().into();
        }
        json!({
            "model": meta.model, "cwd": meta.workspace, "sandbox": meta.permission_mode,
            "approvalPolicy": approval_policy(meta),
            "developerInstructions": instructions.join("\n\n"), "config": config,
        })
    }

    /// Adds instructions to the running turn; false when there is none to add them to.
    pub async fn steer(&self, id: &str, text: &str, images: Vec<Image>) -> anyhow::Result<bool> {
        let (run, ready, workspace, thread_of) = {
            let state = self.state();
            let Some(live) = state.live.get(id) else {
                return Ok(false);
            };
            if live.ended || live.stopping {
                return Ok(false);
            }
            let entry = state
                .entries
                .get(id)
                .context("Codex タスクが見つかりません")?;
            (
                live.run,
                live.ready.subscribe(),
                entry.meta.workspace.clone(),
                id.to_string(),
            )
        };
        let _lease = self.server.lease().await?;
        let input = input::build(&self.server, text, &images, &self.attachments, &workspace).await;
        let Ok(turn_id) = wait_ready(ready).await else {
            return Ok(false);
        };
        let (thread, turn_key) = {
            let mut state = self.state();
            let thread = state
                .entries
                .get(&thread_of)
                .and_then(|entry| entry.meta.session_id.clone());
            match (state.live_run(id, run), thread) {
                (Some(live), Some(thread)) if !live.ended && !live.stopping => {
                    (thread, live.turn_key.clone())
                }
                _ => return Ok(false),
            }
        };
        // Our ID lets Codex tell this message apart. A failure is never retried: it may have
        // arrived.
        let message = Uuid::new_v4().to_string();
        self.server
            .request(
                "turn/steer",
                json!({
                    "threadId": thread, "expectedTurnId": turn_id,
                    "clientUserMessageId": message, "input": input,
                }),
            )
            .await?;
        let item =
            json!({ "type": "steer", "id": message, "text": text, "images": images, "at": now() });
        self.add_item(id, &turn_key, item)?;
        self.save(id).await?;
        Ok(true)
    }

    /// Adds an item to a turn and shows it. The turn may have ended meanwhile.
    fn add_item(&self, id: &str, turn_key: &str, item: Value) -> anyhow::Result<()> {
        let _writing = lock(&self.writing);
        let loaded = match self.state().entries.get(id) {
            None => return Ok(()),
            Some(entry) => entry.turns.is_some(),
        };
        let from_disk = if loaded {
            None
        } else {
            Some(self.files.load_turns(id)?)
        };
        self.publish(|state, events| {
            let Some(entry) = state.entries.get_mut(id) else {
                return;
            };
            if entry.turns.is_none() {
                entry.turns = from_disk;
            }
            let Some(turn) = entry
                .turns
                .as_mut()
                .and_then(|turns| turns.iter_mut().rev().find(|turn| turn["id"] == turn_key))
            else {
                return;
            };
            if let Some(items) = turn["items"].as_array_mut() {
                items.push(item);
                events.push(Event::Turn {
                    task_id: id.to_string(),
                    turn: turn.clone(),
                });
                entry.changed();
            }
        });
        Ok(())
    }
}

/// A task's `Entry::reload`, taken by a turn: put back if the turn ends before it loads the
/// conversation again, so that the changed MCP servers still reach a later turn.
struct Reload<'a> {
    runner: &'a Runner,
    id: &'a str,
    pending: bool,
}

impl Drop for Reload<'_> {
    fn drop(&mut self) {
        if self.pending
            && let Some(entry) = self.runner.state().entries.get_mut(self.id)
        {
            entry.reload = true;
        }
    }
}
