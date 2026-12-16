//! What the app-server sends: notifications, and the requests it asks the user to answer.

use super::*;

impl Runner {
    // ------------------------------------------------------------- from Codex

    pub(super) fn notification(&self, method: &str, params: &Value) {
        enum After {
            Nothing,
            Save(String),
            Complete(Completion),
            Interrupt {
                id: String,
                run: u64,
                refusal: String,
            },
        }
        let after = self.publish(|state, events| {
            let Some(id) = params["threadId"]
                .as_str()
                .and_then(|thread| state.sessions.get(thread))
                .cloned()
            else {
                return After::Nothing;
            };
            let Some(live) = state.live.get_mut(&id).filter(|live| !live.ended) else {
                return After::Nothing;
            };
            let run = live.run;
            let incoming = params["turnId"]
                .as_str()
                .or_else(|| params["turn"]["id"].as_str());
            if let (Some(ours), Some(theirs)) = (&live.codex_turn, incoming)
                && ours != theirs
            {
                return After::Nothing;
            }
            let model = state.entries.get(&id).and_then(|entry| entry.meta.model.clone());
            match method {
                "turn/started" => {
                    if let Some(turn) = params["turn"]["id"].as_str() {
                        live.timing.start(now());
                        live.codex_turn = Some(turn.to_string());
                        let turn = turn.to_string();
                        live.ready.send_if_modified(|ready| {
                            let first = ready.is_none();
                            if first {
                                *ready = Some(Ok(turn));
                            }
                            first
                        });
                        if state.entries.get_mut(&id).is_some_and(Entry::received_handoff) {
                            return After::Save(id);
                        }
                    }
                    After::Nothing
                }
                "thread/tokenUsage/updated" => {
                    live.timing.response_done(now);
                    if live.accounting.observe(&params["tokenUsage"]) {
                        live.usage = Some(params["tokenUsage"].clone());
                        // Each response of the turn moves the ring; the end saves it.
                        if let Some(context) = usage::context(&params["tokenUsage"])
                            && let Some(entry) = state.entries.get_mut(&id)
                            && entry.meta.usage.as_ref() != Some(&context)
                        {
                            entry.meta.usage = Some(context);
                            state.task_event(&id, events);
                        }
                    }
                    After::Nothing
                }
                "model/rerouted" if params["toModel"].as_str() != model.as_deref() => {
                    // The user chose this model: no silent change to another.
                    let refusal = format!(
                        "Codex が別のモデル（{}）へ切り替えたため停止しました。モデルを確認してから再開してください。",
                        params["toModel"].as_str().unwrap_or("不明")
                    );
                    live.refusal = Some(refusal.clone());
                    if let Some(entry) = state.entries.get_mut(&id) {
                        if let Some(items) = entry
                            .live_turn()
                            .and_then(|turn| turn["items"].as_array_mut())
                        {
                            items.push(json!({
                                "type": "notice", "id": Uuid::new_v4().to_string(),
                                "level": "warning", "text": refusal,
                            }));
                            entry.changed();
                        }
                        state.turn_event(&id, events);
                    }
                    After::Interrupt { id, run, refusal }
                }
                "serverRequest/resolved" => {
                    let key = request_key(&params["requestId"]);
                    if let Some(at) = state.permissions.iter().position(|permission| permission.key == key) {
                        let permission = state.permissions.remove(at);
                        live.timing.approval(permission.since, now());
                    }
                    state.task_event(&id, events);
                    After::Nothing
                }
                "turn/completed" => {
                    if !live.acknowledged {
                        live.early_completion = Some(params.clone());
                        return After::Nothing;
                    }
                    let (refusal, stopping) = (live.refusal.clone(), live.stopping);
                    if let Some(items) = params["turn"]["items"].as_array()
                        && let Some(turn_items) = state
                            .entries
                            .get_mut(&id)
                            .and_then(Entry::live_turn)
                            .and_then(|turn| turn["items"].as_array_mut())
                    {
                        for item in items {
                            items::apply(turn_items, "item/completed", &json!({ "item": item }), now());
                        }
                    }
                    let reported = params["turn"]["status"].as_str();
                    let status = if refusal.is_some() {
                        Status::Error
                    } else if stopping || reported == Some("interrupted") {
                        Status::Stopped
                    } else if reported == Some("completed") {
                        Status::Done
                    } else {
                        Status::Error
                    };
                    let message = refusal.or_else(|| {
                        params["turn"]["error"]["message"].as_str().map(str::to_string)
                    });
                    match self.begin_finish(state, &id, run, status, message) {
                        Some(completion) => After::Complete(completion),
                        None => After::Nothing,
                    }
                }
                "error" if params["willRetry"] == true => {
                    live.timing.retry(now());
                    After::Nothing
                }
                "error" if params["willRetry"] != true => {
                    let message = params["error"]["message"]
                        .as_str()
                        .unwrap_or("Codex でエラーが発生しました")
                        .to_string();
                    match self.begin_finish(state, &id, run, Status::Error, Some(message)) {
                        Some(completion) => After::Complete(completion),
                        None => After::Nothing,
                    }
                }
                _ => {
                    let Some(entry) = state.entries.get_mut(&id) else {
                        return After::Nothing;
                    };
                    let at = now();
                    let applied = entry
                        .live_turn()
                        .and_then(|turn| turn["items"].as_array_mut())
                        .is_some_and(|turn_items| items::apply(turn_items, method, params, at));
                    if !applied {
                        return After::Nothing;
                    }
                    entry.changed();
                    if let Some(live) = state.live.get_mut(&id) {
                        live.timing.observe(method, params, at);
                        self.schedule_publish(&id, live);
                    }
                    After::Save(id)
                }
            }
        });
        match after {
            After::Nothing => {}
            After::Save(id) => self.schedule_save(&id, SAVE_DELAY),
            After::Complete(completion) => self.spawn_completion(completion),
            After::Interrupt { id, run, refusal } => {
                let runner = self.arc();
                let interrupt =
                    json!({ "threadId": params["threadId"], "turnId": params["turnId"] });
                tokio::spawn(async move {
                    if let Err(error) = runner.server.request("turn/interrupt", interrupt).await {
                        runner.finish(&id, run, Status::Error, Some(format!("{refusal} {error}")));
                    }
                });
            }
        }
    }

    /// A request from the work server: approvals, questions and anything else it may ask.
    pub(super) fn client_request(
        &self,
        server: &AppServer,
        request: Value,
        method: &str,
        params: &Value,
    ) {
        let answer = self.publish(|state, events| {
            let id = params["threadId"]
                .as_str()
                .and_then(|thread| state.sessions.get(thread))
                .cloned();
            let meta = id
                .as_ref()
                .and_then(|id| state.entries.get(id))
                .map(|entry| &entry.meta);
            let live = id.as_ref().and_then(|id| state.live.get(id));
            let current = live.is_some_and(|live| {
                !live.ended
                    && !live.handoff
                    && !live.stopping
                    && live
                        .codex_turn
                        .as_ref()
                        .is_none_or(|turn| params["turnId"].as_str() == Some(turn))
            });
            let key = request_key(&request);
            if method == "item/tool/requestUserInput" {
                // Background workers report blockers to their owner; they must not wait for a
                // hidden form.
                let background = meta.is_none_or(|meta| meta.is_subagent() || meta.is_team_child());
                let (Some(id), false) = (id, background || !current) else {
                    return Some(Ok(json!({ "answers": {} })));
                };
                state.permissions.retain(|permission| permission.key != key);
                state.permissions.push(Permission {
                    view: json!({
                        "requestId": key, "kind": "user-input", "title": "Codex からの質問",
                        "questions": params["questions"],
                    }),
                    key,
                    raw: request.clone(),
                    task: id.clone(),
                    kind: Kind::UserInput,
                    since: now(),
                });
                state.task_event(&id, events);
                events.push(Event::Approval { task_id: id });
                return None;
            }
            // Codex asks before an MCP tool call outside full access; Agent Planet's own tools
            // are already the user's choice.
            if method == "mcpServer/elicitation/request"
                && params["_meta"]["codex_approval_kind"] == "mcp_tool_call"
                && params["serverName"]
                    .as_str()
                    .is_some_and(|name| self.trusted_mcp.iter().any(|trusted| trusted == name))
                && live.is_some_and(|live| !live.ended && !live.stopping && !live.handoff)
                && meta.is_some_and(|meta| !meta.is_subagent())
            {
                return Some(Ok(json!({ "action": "accept" })));
            }
            let kind = match method {
                "item/commandExecution/requestApproval" => Kind::Command,
                "item/fileChange/requestApproval" => Kind::File,
                _ => return Some(Err("Agent Planet does not expose this client operation")),
            };
            let refused = !current
                || meta.is_none_or(|meta| {
                    meta.permission_mode == "read-only" || meta.permission_policy == "deny"
                });
            let (Some(id), false) = (id, refused) else {
                return Some(Ok(json!({ "decision": "decline" })));
            };
            let text = |key: &str| params[key].as_str().filter(|text| !text.is_empty());
            let title = text("command").unwrap_or(if kind == Kind::File {
                "ファイル変更の承認"
            } else {
                "コマンドの承認"
            });
            let details = params["reason"]
                .as_str()
                .or_else(|| params["cwd"].as_str())
                .unwrap_or("");
            state.permissions.retain(|permission| permission.key != key);
            state.permissions.push(Permission {
                view: json!({
                    "requestId": key,
                    "kind": if kind == Kind::File { "file" } else { "command" },
                    "title": title, "details": details,
                }),
                key,
                raw: request.clone(),
                task: id.clone(),
                kind,
                since: now(),
            });
            state.task_event(&id, events);
            events.push(Event::Approval { task_id: id });
            None
        });
        let sent = match answer {
            None => return,
            Some(Ok(result)) => server.respond(&request, result),
            Some(Err(message)) => server.reject(&request, -32601, message),
        };
        if let Err(error) = sent {
            tracing::warn!("cannot answer Codex: {error}");
        }
    }

    pub fn respond_permission(
        &self,
        id: &str,
        request_id: &str,
        decision: &str,
    ) -> anyhow::Result<()> {
        if !["accept", "decline", "cancel"].contains(&decision) {
            bail!("承認の選択が不正です");
        }
        self.publish(|state, events| {
            let at = self.open_request(state, id, request_id, "この承認はすでに終了しています")?;
            if state.permissions[at].kind == Kind::UserInput {
                bail!("この質問には回答を送信してください");
            }
            let meta = &state
                .entries
                .get(id)
                .context("Codex タスクが見つかりません")?
                .meta;
            if meta.permission_mode == "read-only" || meta.permission_policy == "deny" {
                bail!("この担当では権限を拡張できません");
            }
            let since = state.permissions[at].since;
            self.server
                .respond(&state.permissions[at].raw, json!({ "decision": decision }))?;
            state.permissions.remove(at);
            if let Some(live) = state.live.get_mut(id) {
                live.timing.approval(since, now());
            }
            state.task_event(id, events);
            Ok(())
        })
    }

    /// The pending request of a task, if it can still be answered.
    fn open_request(
        &self,
        state: &State,
        id: &str,
        request_id: &str,
        gone: &'static str,
    ) -> anyhow::Result<usize> {
        let at = state
            .permissions
            .iter()
            .position(|permission| permission.key == request_id && permission.task == id);
        let open = state
            .live
            .get(id)
            .is_some_and(|live| !live.ended && !live.stopping);
        match at {
            Some(at) if open => Ok(at),
            _ => bail!(gone),
        }
    }

    /// Answers a question. An empty map dismisses the whole prompt; anything else must answer
    /// every question. Answers are not saved: some are secrets.
    pub fn respond_user_input(
        &self,
        id: &str,
        request_id: &str,
        answers: &Value,
    ) -> anyhow::Result<()> {
        const GONE: &str = "この質問はすでに終了しています";
        self.publish(|state, events| {
            let at = self.open_request(state, id, request_id, GONE)?;
            let since = state.permissions[at].since;
            let permission = &state.permissions[at];
            if permission.kind != Kind::UserInput {
                bail!(GONE);
            }
            let answers = answers.as_object().context("回答の形式が不正です")?;
            let questions = permission.view["questions"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if !answers.is_empty()
                && (answers.len() != questions.len()
                    || !questions
                        .iter()
                        .all(|question| valid_answer(question, answers)))
            {
                bail!("すべての質問に有効な回答を入力してください");
            }
            let response: Map<String, Value> = answers
                .iter()
                .map(|(key, value)| (key.clone(), json!({ "answers": value["answers"] })))
                .collect();
            self.server
                .respond(&permission.raw, json!({ "answers": response }))?;
            state.permissions.remove(at);
            if let Some(live) = state.live.get_mut(id) {
                live.timing.approval(since, now());
            }
            state.task_event(id, events);
            Ok(())
        })
    }
}

fn valid_answer(question: &Value, answers: &Map<String, Value>) -> bool {
    let Some(given) = question["id"]
        .as_str()
        .and_then(|id| answers.get(id))
        .and_then(|answer| answer["answers"].as_array())
    else {
        return false;
    };
    let [answer] = given.as_slice() else {
        return false;
    };
    let Some(answer) = answer.as_str().filter(|answer| !answer.trim().is_empty()) else {
        return false;
    };
    match question["options"].as_array() {
        Some(options) if !options.is_empty() && question["isOther"] != true => {
            options.iter().any(|option| option["label"] == answer)
        }
        _ => true,
    }
}
