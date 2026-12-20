//! What the windows ask of a task: create it, send to it, steer its turn, change it.

use super::*;

impl Tasks {
    /// `thread.create`: makes a task and sends its first message. With a creation key, a
    /// repeated request returns the task already made (protocol.md §2.4).
    pub async fn create(self: &Arc<Self>, new: NewTask) -> anyhow::Result<Value> {
        let _creating = self.creating.lock().await;
        if self.closing.is_cancelled() {
            bail!(CLOSING);
        }
        let workspace = resolve_workspace(&new.workspace).await?;
        let mode = match new.permission_mode.as_deref() {
            Some(name) => model::parse_mode(name).context("不明な権限モードです")?,
            None => PermissionMode::WorkspaceWrite,
        };
        let tool_mode = self.tool_mode(new.tool_mode.as_deref())?;
        check_not_empty(&new.payload)?;
        if let Some(objective) = goal::command(&new.payload.text) {
            objective?;
        }
        let hash = creation_hash(&workspace, &new)?;
        if let Some(create_id) = &new.create_id {
            let receipt = lock(&self.index)
                .create_receipts
                .iter()
                .find(|receipt| receipt.create_id == *create_id)
                .cloned();
            if let Some(receipt) = receipt {
                if receipt.payload_hash != hash {
                    bail!("同じ初回作成キーに異なる内容は使えません");
                }
                let id = receipt.thread_id;
                if receipt.deleted || self.thread(&id).is_none() {
                    return Ok(json!({ "removed": true }));
                }
                // The app may have stopped between making the task and sending.
                if self.message_status(&id, create_id).await?["status"] == "missing" {
                    self.send(&id, new.payload, create_id.clone()).await?;
                }
                let thread = self.summary(&id).context(NOT_FOUND)?;
                return Ok(json!({ "thread": thread }));
            }
        }
        let now = now_ms();
        let id = uuid::Uuid::new_v4().to_string();
        let thread = Thread {
            id: id.clone(),
            title: NEW_TITLE.into(),
            workspace: workspace.to_string_lossy().into_owned(),
            model: new.model.clone().filter(|model| !model.is_empty()),
            effort: new.effort.clone().unwrap_or_default(),
            permission_mode: mode,
            tool_mode: tool_mode.into(),
            session_id: None,
            created_at: now,
            updated_at: now,
            archived: false,
            pinned: None,
            usage: None,
            goal: None,
            failed: false,
            side_chat_of: None,
            extra: Map::new(),
        };
        {
            let mut index = lock(&self.index);
            index.threads.push(thread);
            if let Some(create_id) = &new.create_id {
                index.create_receipts.push(CreateReceipt {
                    create_id: create_id.clone(),
                    payload_hash: hash,
                    thread_id: id.clone(),
                    deleted: false,
                });
            }
        }
        if let Err(error) = self.save_index().await {
            self.forget_creation(&id);
            return Err(error.context("タスクを保存できませんでした"));
        }
        let message_id = new
            .create_id
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        if let Err(error) = self.send(&id, new.payload, message_id.clone()).await {
            let missing = self
                .message_status(&id, &message_id)
                .await
                .is_ok_and(|status| status["status"] == "missing");
            if missing {
                // Nothing was accepted: the task goes, so that a retry makes a new one.
                self.forget_creation(&id);
                if let Err(error) = self.save_index().await {
                    tracing::warn!("cannot save the task list: {error:#}");
                }
                if let Err(error) = self.store.delete(&id, None) {
                    tracing::warn!("{error:#}");
                }
                let _order = lock(&self.publishing);
                self.hub.broadcast("removed", json!({ "threadId": id }));
            }
            return Err(error);
        }
        let thread = self.summary(&id).context(NOT_FOUND)?;
        Ok(json!({ "thread": thread }))
    }

    pub(super) fn forget_creation(&self, id: &str) {
        let mut index = lock(&self.index);
        index.threads.retain(|thread| thread.id != id);
        index
            .create_receipts
            .retain(|receipt| receipt.thread_id != id);
    }

    /// `thread.send`: accepts a message, saves it, then runs the turn (protocol.md §2.5).
    pub async fn send(
        self: &Arc<Self>,
        id: &str,
        payload: Payload,
        message_id: String,
    ) -> anyhow::Result<Value> {
        self.send_with(id, payload, message_id, Origin::User).await
    }

    pub(super) async fn send_with(
        self: &Arc<Self>,
        id: &str,
        payload: Payload,
        message_id: String,
        origin: Origin,
    ) -> anyhow::Result<Value> {
        let operation = self.operation(id);
        let _operation = operation.lock().await;
        self.send_locked(id, payload, message_id, origin).await
    }

    /// The caller holds the task's operation lock.
    pub(super) async fn send_locked(
        self: &Arc<Self>,
        id: &str,
        payload: Payload,
        message_id: String,
        origin: Origin,
    ) -> anyhow::Result<Value> {
        let thread = self.check_open(id)?;
        if let Some(live) = self.live_task(id) {
            if let Some(receipt) = live.lock().transcript.receipt(&message_id) {
                return replay(receipt, &payload);
            }
            return Err(Busy.into());
        }
        let previous = self.transcript_of(id).await?;
        if let Some(receipt) = previous.receipt(&message_id) {
            return replay(receipt, &payload);
        }
        check_not_empty(&payload)?;
        let from_user = matches!(origin, Origin::User);
        let from_app = matches!(origin, Origin::App | Origin::Handoff);
        if let Some(owner) = self.owner() {
            owner.guard(&thread)?;
        }
        // A side chat takes no commands: its questions go to the model as they are. Nor
        // does a message the app writes, which must never start a goal.
        let side = thread.side_chat_of.is_some();
        let command = command::parse(&payload).filter(|_| from_user && !side);
        let started = match goal::command(&payload.text).filter(|_| from_user && !side) {
            Some(objective) => {
                let objective = objective?;
                if owner::is_team_child(&thread) {
                    bail!("/goalは通常のタスクとTMのリーダーで使えます。子では使えません。");
                }
                goal::check_replaceable(thread.goal.as_ref())?;
                Some(goal::Goal::new(objective))
            }
            None => None,
        };
        let Some(model) = &thread.model else {
            bail!("モデルを選択してください");
        };
        // Without the goal tools the model could never mark the goal done (run::goals_offered).
        // A model that cannot be chosen fails with its own reason when the turn starts.
        if started.is_some() {
            let selected = self.setup.select(model, &thread.effort);
            if let Ok(provider) = selected.map(|selected| selected.model.provider)
                && !run::goals_offered(self, &thread, &provider)
            {
                if run::local_llm_for(self.setup.as_ref(), &provider).is_some() {
                    bail!(
                        "このローカル LLM では /goal がオフです。設定の「ローカル LLM」で「目標（/goal）」をオンにしてください。"
                    );
                }
                bail!("このタスクでは /goal を使えません。");
            }
        }
        // A command is not sent to the model.
        let mut content = match command {
            Some(_) => Vec::new(),
            None => self.user_content(&thread.workspace, &payload).await?,
        };
        if let Some(goal) = &started {
            content.push(ContentBlock::text(goal.instruction()));
        }
        if let Origin::SideChat { context } = &origin {
            content.insert(0, ContentBlock::text(context.clone()));
        }

        let turn_id = format!("turn-{}", uuid::Uuid::new_v4());
        let turn = Turn {
            id: turn_id.clone(),
            started_at: now_ms(),
            ended_at: None,
            status: TurnStatus::Running,
            stop_reason: None,
            error: None,
            user: UserInput {
                text: payload.text.clone(),
                images: payload.images.clone(),
                message_id: Some(message_id.clone()),
                extra: Map::new(),
            },
            items: Vec::new(),
            usage: None,
            output_speed: None,
            timing: None,
            extra: Map::new(),
        };
        let receipt = Receipt {
            message_id,
            payload: payload.clone(),
            status: ReceiptStatus::Accepted,
            kind: SendKind::Send,
            turn_id: turn_id.clone(),
        };
        let reply = receipt.reply();
        let mut transcript = previous.clone();
        let earlier_turns = !transcript.turns.is_empty();
        transcript.turns.push(turn);
        transcript.receipts.push(receipt);
        let live = Arc::new(LiveTask {
            thread_id: id.to_string(),
            side_chat: thread.side_chat_of.clone(),
            turn_id,
            cancel: CancellationToken::new(),
            state: Mutex::new(LiveState {
                transcript,
                recorder: Recorder::counting(
                    self.usage.get().cloned(),
                    Some(self.paths.attachments.clone()),
                ),
                approvals: HashMap::new(),
                // A command runs no conversation that a steer could join.
                agent: match command {
                    Some(_) => AgentSlot::Closing,
                    None => AgentSlot::Preparing(Vec::new()),
                },
            }),
            changed: Notify::new(),
            saving: tokio::sync::Mutex::new(()),
            steering: tokio::sync::Mutex::new(()),
            done: watch::Sender::new(false),
            input: Arc::default(),
            team: OnceLock::new(),
        });
        lock(&self.live).insert(id.to_string(), live.clone());
        if self.closing.is_cancelled() {
            lock(&self.live).remove(id);
            bail!(CLOSING);
        }
        self.edit(id, |thread| {
            thread.updated_at = now_ms();
            thread.failed = false;
            if let Some(goal) = started {
                thread.goal = Some(goal);
            }
            if !earlier_turns {
                thread.title = title_of(&payload);
            }
        });
        let saved = match self.save_conversation(&live).await {
            Ok(()) => self.save_index().await,
            Err(error) => Err(error),
        };
        if let Err(error) = saved {
            lock(&self.live).remove(id);
            self.edit(id, |entry| *entry = thread.clone());
            // Without this the message would count as received.
            let (store, id) = (self.store.clone(), id.to_string());
            let mut previous = previous;
            previous.revision = live.lock().transcript.revision + 1;
            if let Err(error) = blocking(move || store.save_transcript(&id, &previous)).await {
                tracing::warn!("cannot restore the conversation: {error:#}");
            }
            return Err(error.context("送信内容を保存できませんでした"));
        }
        self.publish_thread(id);
        self.publish_turn(&live);
        let job = Job {
            thread: self.thread(id).context(NOT_FOUND)?,
            content,
            earlier_turns,
            command,
            from_app,
            handoff: matches!(origin, Origin::Handoff),
        };
        tokio::spawn(run::run(self.clone(), live, job));
        if from_user {
            self.tell_owner(owner::Heard::UserWrote {
                thread_id: id.to_string(),
            });
        }
        Ok(reply)
    }

    /// `thread.steer`: adds an instruction to the running turn. `{steered:false}` when there is
    /// no turn to add it to (the UI then sends it as the next message).
    pub async fn steer(
        &self,
        id: &str,
        payload: Payload,
        message_id: String,
    ) -> anyhow::Result<Value> {
        self.steer_with(id, payload, message_id, true).await
    }

    /// `from_user`: written in a window, rather than by the app.
    pub(super) async fn steer_with(
        &self,
        id: &str,
        payload: Payload,
        message_id: String,
        from_user: bool,
    ) -> anyhow::Result<Value> {
        let operation = self.operation(id);
        let _operation = operation.lock().await;
        self.steer_locked(id, payload, message_id, from_user).await
    }

    /// `thread.steerQueued`: moves a follow-up kept on the server into the running turn.
    pub async fn steer_queued(
        self: &Arc<Self>,
        id: &str,
        message_id: &str,
    ) -> anyhow::Result<Value> {
        let operation = self.operation(id);
        let _operation = operation.lock().await;
        let thread = self.check_open(id)?;
        if let Some(owner) = self.owner() {
            owner.guard(&thread)?;
        }
        let Some(entry) = thread
            .queued()
            .into_iter()
            .find(|entry| entry.id == message_id)
        else {
            return Ok(json!({ "steered": false }));
        };
        let reply = self
            .steer_locked(id, entry.payload.clone(), entry.id.clone(), true)
            .await?;
        if reply["steered"] == Value::Bool(true) {
            // Delivered: the entry goes. If removing it cannot be saved, the turn's receipt
            // still makes the drain drop it later without starting it a second time.
            self.remove_queued(id, message_id).await;
        }
        Ok(reply)
    }

    /// The caller holds the task's operation lock.
    async fn steer_locked(
        &self,
        id: &str,
        payload: Payload,
        message_id: String,
        from_user: bool,
    ) -> anyhow::Result<Value> {
        let thread = self.check_open(id)?;
        if let Some(owner) = self.owner() {
            owner.guard(&thread)?;
        }
        let not_steered = json!({ "steered": false });
        // A command waits for the turn to end and then goes as a message of its own.
        if command::parse(&payload).is_some() || goal::command(&payload.text).is_some() {
            return Ok(not_steered);
        }
        let Some(live) = self.live_task(id) else {
            return match self.transcript_of(id).await?.receipt(&message_id) {
                Some(receipt) => steer_replay(receipt, &payload),
                None => Ok(not_steered),
            };
        };
        let _steering = live.steering.lock().await;
        if let Some(receipt) = live.lock().transcript.receipt(&message_id) {
            return steer_replay(receipt, &payload);
        }
        check_not_empty(&payload)?;
        let workspace = self.thread(id).context(NOT_FOUND)?.workspace;
        let content = self.user_content(&workspace, &payload).await?;
        if live.cancel.is_cancelled() || matches!(live.lock().agent, AgentSlot::Closing) {
            return Ok(not_steered);
        }
        let item_id = format!("steer-{}", uuid::Uuid::new_v4());
        {
            let mut state = live.lock();
            state.turn().items.push(Item::Steer(SteerItem {
                id: item_id.clone(),
                text: payload.text.clone(),
                images: payload.images.clone(),
                at: now_ms(),
                message_id: Some(message_id.clone()),
                delivery: None,
                extra: Map::new(),
            }));
            state.transcript.receipts.push(Receipt {
                message_id: message_id.clone(),
                payload: payload.clone(),
                status: ReceiptStatus::Pending,
                kind: SendKind::Steer,
                turn_id: live.turn_id.clone(),
            });
        }
        let withdraw = |live: &LiveTask| {
            let mut state = live.lock();
            state
                .turn()
                .items
                .retain(|item| !matches!(item, Item::Steer(steer) if steer.id == item_id));
            state
                .transcript
                .receipts
                .retain(|receipt| receipt.message_id != message_id);
        };
        // Saved as pending before it is handed over, so that a crash cannot lose that it may
        // have arrived.
        if let Err(error) = self.save_conversation(&live).await {
            withdraw(&live);
            return Err(error.context("指示を保存できませんでした"));
        }
        let delivered = live.lock().agent.deliver(UserMessage {
            content,
            timestamp: ad_core::now_ms(),
        });
        if !delivered {
            withdraw(&live);
            if let Err(error) = self.save_conversation(&live).await {
                tracing::warn!("cannot save the conversation: {error:#}");
            }
            return Ok(not_steered);
        }
        live.input.arrive();
        set_receipt_status(&live, &message_id, ReceiptStatus::Accepted);
        let reply = match self.save_conversation(&live).await {
            Ok(()) => json!({
                "status": "accepted", "turnId": live.turn_id, "kind": "steer", "steered": true,
            }),
            Err(error) => {
                tracing::warn!("cannot record the delivered steer: {error:#}");
                set_receipt_status(&live, &message_id, ReceiptStatus::Pending);
                let mut state = live.lock();
                for item in &mut state.turn().items {
                    if let Item::Steer(steer) = item
                        && steer.id == item_id
                    {
                        steer.delivery = Some("uncertain".into());
                    }
                }
                json!({ "status": "uncertain", "steered": true })
            }
        };
        self.publish_turn(&live);
        live.changed.notify_one();
        if from_user {
            self.tell_owner(owner::Heard::UserWrote {
                thread_id: id.to_string(),
            });
        }
        Ok(reply)
    }

    /// `thread.messageStatus`.
    pub async fn message_status(&self, id: &str, message_id: &str) -> anyhow::Result<Value> {
        let thread = self.thread(id).context(NOT_FOUND)?;
        let receipt = if let Some(live) = self.live_task(id) {
            live.lock().transcript.receipt(message_id).cloned()
        } else {
            match self.transcript_of(id).await {
                Ok(transcript) => transcript.receipt(message_id).cloned(),
                Err(error) => {
                    tracing::warn!("cannot read the conversation: {error:#}");
                    return Ok(json!({ "status": "uncertain" }));
                }
            }
        };
        if let Some(receipt) = receipt {
            return Ok(receipt.reply());
        }
        if thread.queued().iter().any(|entry| entry.id == message_id) {
            // Waiting on the server: the window can forget its copy.
            return Ok(json!({ "status": "accepted", "kind": "send", "queued": true }));
        }
        Ok(json!({ "status": "missing" }))
    }

    /// `thread.cancel`.
    pub fn cancel(&self, id: &str) {
        if let Some(live) = self.live_task(id) {
            live.cancel.cancel();
        }
    }

    /// `thread.update`.
    pub async fn update(self: &Arc<Self>, id: &str, changes: Changes) -> anyhow::Result<Value> {
        let operation = self.operation(id);
        let _operation = operation.lock().await;
        let thread = self.check_open(id)?;
        // A preset's worker runs as the start screen chose it.
        let preset = thread
            .extra
            .get("preset")
            .is_some_and(|mark| !mark.is_null());
        if preset
            && (changes.permission_mode.is_some()
                || changes.model.is_some()
                || changes.effort.is_some())
        {
            bail!("委託担当のモデルと実行設定は変更できません");
        }
        if let Some(mode) = changes.permission_mode
            && mode != thread.permission_mode
            && self.live_task(id).is_some()
        {
            bail!("実行中は権限モードを変更できません");
        }
        let tool_mode = match changes.tool_mode.as_deref() {
            Some(name) if name != model::tool_mode_of(&thread) => {
                if self.live_task(id).is_some() {
                    bail!("実行中は PTC を切り替えられません");
                }
                if thread.side_chat_of.is_some() || preset {
                    bail!("このタスクでは PTC を切り替えられません");
                }
                // A team's tasks follow the team (`team.update`), as in the old app.
                if owner::team_of(&thread).is_some() {
                    bail!("PTCはチームの設定から変更してください");
                }
                Some(self.tool_mode(Some(name))?)
            }
            _ => None,
        };
        self.edit(id, |thread| {
            if let Some(title) = changes.title {
                let title: String = title.trim().chars().take(MAX_RENAME_CHARS).collect();
                if !title.is_empty() {
                    thread.title = title;
                }
            }
            if let Some(archived) = changes.archived {
                thread.archived = archived;
            }
            if let Some(pinned) = changes.pinned {
                thread.pinned = Some(pinned);
            }
            if let Some(model) = changes.model.filter(|model| !model.is_empty()) {
                thread.model = Some(model);
            }
            if let Some(effort) = changes.effort {
                thread.effort = effort;
            }
            if let Some(mode) = changes.permission_mode {
                thread.permission_mode = mode;
            }
            if let Some(tool_mode) = tool_mode {
                thread.tool_mode = tool_mode.into();
            }
        });
        if let Err(error) = self.save_index().await {
            self.edit(id, |entry| *entry = thread);
            return Err(error.context("変更を保存できませんでした"));
        }
        // A running turn still owns its tabs. It will release them when it stops.
        if changes.archived == Some(true)
            && self.live_task(id).is_none()
            && let Some(host) = self.builtin_mcp.get()
        {
            host.close_browser(id).await;
        }
        // Back to the built-in tools: the engine has nothing more to do.
        if tool_mode == Some(model::NATIVE) {
            self.ptc.close(id);
        }
        self.publish_thread(id);
        let thread = self.summary(id).context(NOT_FOUND)?;
        Ok(json!({ "thread": thread }))
    }

    /// `app.ptc` of the hello frame.
    pub fn ptc_state(&self) -> Value {
        match self.ptc.setup() {
            Ok(setup) => json!({ "available": true, "nodeVersion": setup.node_version }),
            Err(reason) => json!({ "available": false, "reason": reason }),
        }
    }

    /// The `toolMode` a request asks for, as saved. PTC needs Node: without it the request
    /// fails with the reason rather than quietly running native (docs/ptc.md).
    pub fn tool_mode(&self, requested: Option<&str>) -> anyhow::Result<&'static str> {
        match requested {
            None | Some(model::NATIVE) => Ok(model::NATIVE),
            Some(model::PTC) => match self.ptc.setup() {
                Ok(_) => Ok(model::PTC),
                Err(reason) => bail!("PTC を使えません: {reason}"),
            },
            Some(other) => bail!("不明なツールモードです: {other}"),
        }
    }
}
