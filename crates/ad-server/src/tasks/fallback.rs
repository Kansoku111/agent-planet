//! When a usage limit stops an ordinary task, it can go on with a model the user chose for
//! that (設定「利用上限の切り替え先」; the old shared/usage-fallback.js and threads.js).
//!
//! The task keeps its conversation: the chosen model reads all of it, and then a message that
//! tells it of the switch and repeats the last request. Only a route the user listed is taken,
//! the first one at another provider. A 429 alone is not a limit (it is often a short
//! throttle, and changing who is billed for that would surprise). A turn the app sent for a
//! switch never switches again.
//!
//! The switch is saved step by step on the turn that failed (`usageFallback`), so that one
//! the app's end cut off is shown as such and never carried on by itself.
//!
//! A route to Claude Code (`claude:…`) is refused: handing a task over to a CL task (the old
//! normal-fallback-handoff.js) is not here yet.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use ad_config::model_value::parse_model_value;
use ad_config::settings::FallbackRoute;
use anyhow::{Context as _, bail};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::model::{Item, Payload, Thread, Transcript, Turn, TurnError};
use super::{CLOSING, LiveTask, Origin, Tasks, blocking, errors, lock};
use crate::attachments;

/// The routes saved with a user's message, as they were then.
pub(super) const ROUTES: &str = "usageFallbackRoutes";
/// On a turn that failed: the switch made for it. On the turn sent for a switch: where it
/// came from.
const STATE: &str = "usageFallback";

const CHANGED: &str = "実行中にモデルまたは推論レベルが変更されたため、自動切り替えしません。選択と作業状態を確認してください。";
const CUT_OFF_SWITCH: &str =
    "切り替え中にアプリが終了しました。自動再開せず、現在のモデルと作業状態を確認してください。";
const STOPPED_SWITCH: &str = "切り替えを中止しました。現在のモデルと作業状態を確認してください。";
const PROMPT: &str = "[Agent Desk] 利用上限のため指定されたモデルへ切り替えました。途中の作業を続けてください。変更済みのファイルや実行済み・完了が不明な外部操作を確認し、重複実行しないでください。\n\n直前の入力:\n";

/// Providers whose history can hold the pictures of the conversation.
const TAKE_PICTURES: [&str; 2] = ["openai-codex", "anthropic"];

/// Whether an error says that a subscription's or a plan's usage is used up.
fn is_usage_limit(error: &TurnError) -> bool {
    is_limit_text(&format!(
        "{}\n{}",
        error.message,
        error.detail.as_deref().unwrap_or_default()
    ))
}

/// The same of an error's text. Teams judge their leader's failure with it too.
pub(crate) fn is_limit_text(text: &str) -> bool {
    let text = text.to_lowercase();
    [
        "subscription_sharing_usage_limit_exceeded",
        "subscription sharing usage limit",
        "usage_limit_reached",
        "usage_limit_exceeded",
        "you've hit your usage limit",
        "you've hit your limit",
        "you have hit your usage limit",
        "you have hit your limit",
    ]
    .iter()
    .any(|sign| text.contains(sign))
}

/// Who answers, and is paid for, a model. Claude Code and the Anthropic API are separate
/// sign-in and billing routes.
fn provider_of(model: &str) -> Option<String> {
    if model.starts_with("claude:") {
        return Some("claude-code".into());
    }
    parse_model_value(model).map(|(provider, _)| provider)
}

/// The first of the user's routes at another provider than `current`'s.
fn choose<'a>(routes: &'a [FallbackRoute], current: &str) -> Option<&'a FallbackRoute> {
    let current = provider_of(current)?;
    routes
        .iter()
        .find(|route| provider_of(&route.model).is_some_and(|provider| provider != current))
}

/// A conversation cannot show that a goal is over, so one that ever had a goal is not moved.
fn has_goal_history(turns: &[Turn]) -> bool {
    let command = |text: &str| {
        let text = text.trim_start();
        text.get(..5)
            .is_some_and(|word| word.eq_ignore_ascii_case("/goal"))
            && text[5..].chars().next().is_none_or(char::is_whitespace)
    };
    // The old app's models could make goals themselves, also from PTC programs.
    let made = |item: &Item| {
        let Item::Tool(tool) = item else { return false };
        let name = tool.name.to_lowercase();
        let named = name
            .strip_suffix("create_goal")
            .is_some_and(|before| before.is_empty() || before.ends_with(['.', '_', '/']));
        let code = tool
            .input
            .as_ref()
            .and_then(|input| input["code"].as_str())
            .unwrap_or_default();
        named || (code.contains("tools") && code.contains("create_goal"))
    };
    turns
        .iter()
        .any(|turn| command(&turn.user.text) || turn.items.iter().any(made))
}

/// Closes a switch that the app's end cut off, as a conversation is read.
pub(super) fn close_interrupted(turn: &mut Turn) {
    mark_unfinished(turn, CUT_OFF_SWITCH);
}

/// A switch still waiting becomes interrupted, with a line saying why.
fn mark_unfinished(turn: &mut Turn, why: &str) -> bool {
    let waiting = turn
        .extra
        .get_mut(STATE)
        .filter(|state| state["status"] == "pending");
    let Some(state) = waiting else { return false };
    state["status"] = "interrupted".into();
    let id = format!("fallback-interrupted-{}", turn.id);
    turn.items.push(notice(id, "warning", why));
    true
}

fn notice(id: String, level: &str, text: &str) -> Item {
    let mut item = Item::notice(level, text);
    if let Item::Notice(line) = &mut item {
        line.id = id;
    }
    item
}

fn state(status: &str, route: &FallbackRoute) -> Value {
    json!({ "status": status, "model": route.model, "effort": route.effort })
}

/// A switch decided as a turn ended.
pub(super) struct Planned {
    /// The turn that the limit stopped.
    turn_id: String,
    /// The model it ran on, and the level selected as it ended.
    from: String,
    effort: String,
    to: FallbackRoute,
}

/// What a turn that just ended leads to. A selection the user changed meanwhile is left
/// alone, with a line in the turn saying so. `selected` is the task's model and level now.
pub(super) fn plan(
    turn: &mut Turn,
    live: &LiveTask,
    selected: Option<(Option<String>, String)>,
) -> Option<Planned> {
    let error = turn.error.as_ref()?;
    if turn.extra.contains_key(STATE) || !is_usage_limit(error) {
        return None;
    }
    let routes: Vec<FallbackRoute> =
        serde_json::from_value(turn.extra.get(ROUTES)?.clone()).ok()?;
    if routes.is_empty() {
        return None;
    }
    let (model, effort) = selected?;
    if model.as_deref() != Some(live.model.as_str()) || live.reselected() {
        let id = format!("fallback-source-{}", turn.id);
        turn.items.push(notice(id, "warning", CHANGED));
        return None;
    }
    let to = choose(&routes, &live.model)?.clone();
    Some(Planned {
        turn_id: turn.id.clone(),
        from: live.model.clone(),
        effort,
        to,
    })
}

impl Tasks {
    /// Starts a planned switch. The caller has put `cancel` into `switching`.
    ///
    /// Not `async`: a switch sends a message, whose turn can plan a switch again, and a
    /// future cannot contain its own type.
    pub(super) fn spawn_switch(
        self: &Arc<Self>,
        id: String,
        planned: Planned,
        cancel: CancellationToken,
    ) {
        let switch: Pin<Box<dyn Future<Output = ()> + Send>> =
            Box::pin(self.clone().switch_model(id, planned, cancel));
        tokio::spawn(switch);
    }

    /// Makes a planned switch, unless the task changes first.
    async fn switch_model(
        self: Arc<Self>,
        id: String,
        planned: Planned,
        cancel: CancellationToken,
    ) {
        {
            let operation = self.operation(&id);
            let _operation = operation.lock().await;
            let switched = self.try_switch(&id, &planned, &cancel).await;
            let closing = self.closing.is_cancelled();
            let settled = match switched {
                // A switch cut off by the app's end is closed by the next start.
                _ if closing => Ok(()),
                Ok(()) => {
                    self.amend(&id, &planned.turn_id, |turn| {
                        mark_unfinished(turn, STOPPED_SWITCH)
                    })
                    .await
                }
                Err(error) => {
                    let why = format!(
                        "フォールバックできませんでした: {}",
                        errors::first_line(&format!("{error:#}"))
                    );
                    self.amend(&id, &planned.turn_id, |turn| {
                        turn.extra
                            .insert(STATE.into(), state("failed", &planned.to));
                        let id = format!("fallback-error-{}", turn.id);
                        turn.items.push(notice(id, "warning", &why));
                        true
                    })
                    .await
                }
            };
            if let Err(error) = settled {
                tracing::warn!("cannot record the switch of models: {error:#}");
            }
        }
        lock(&self.switching).remove(&id);
    }

    /// The task and its conversation, if the failed turn is still its last and it has
    /// `model` and `effort` selected. The caller holds the task's operation lock.
    async fn unchanged(
        &self,
        id: &str,
        planned: &Planned,
        (model, effort): (&str, &str),
        cancel: &CancellationToken,
    ) -> anyhow::Result<Option<(Thread, Transcript)>> {
        if cancel.is_cancelled() || self.closing.is_cancelled() || self.live_task(id).is_some() {
            return Ok(None);
        }
        let Some(thread) = self.thread(id) else {
            return Ok(None);
        };
        if thread.archived || thread.model.as_deref() != Some(model) || thread.effort != effort {
            return Ok(None);
        }
        let transcript = self.transcript_of(id).await?;
        let last = transcript.turns.last().map(|turn| turn.id.as_str());
        Ok((last == Some(planned.turn_id.as_str())).then_some((thread, transcript)))
    }

    /// `Ok` without a new turn: the switch was called off.
    async fn try_switch(
        self: &Arc<Self>,
        id: &str,
        planned: &Planned,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        let before = (planned.from.as_str(), planned.effort.as_str());
        let Some((thread, transcript)) = self.unchanged(id, planned, before, cancel).await? else {
            return Ok(());
        };
        let to = &planned.to;
        let after = (to.model.as_str(), to.effort.as_str());
        if has_goal_history(&transcript.turns) {
            bail!("ゴールの状態を確認できないため自動では切り替えません");
        }
        if to.model.starts_with("claude:") {
            bail!("Claude Codeへの切り替えを利用できません");
        }
        let provider = provider_of(&to.model).unwrap_or_default();
        let pictured = transcript.turns.iter().any(|turn| {
            turn.user
                .images
                .iter()
                .any(|image| attachments::is_image_file(&image.file))
        });
        if pictured && !TAKE_PICTURES.contains(&provider.as_str()) {
            bail!("画像を含む会話をこの接続先へ引き継げません");
        }
        if !self.setup.offers(&to.model) {
            bail!("モデルを選び直してください");
        }
        // A route without its key or sign-in is refused before anything changes.
        self.setup.select(&to.model, &to.effort)?;

        let name = self.model_name(&to.model);
        self.amend(id, &planned.turn_id, |turn| {
            turn.extra.insert(STATE.into(), state("pending", to));
            let id = format!("fallback-{}", turn.id);
            let text = format!("利用上限のため {name} に切り替えて続けます。");
            turn.items.push(notice(id, "info", &text));
            true
        })
        .await?;
        if self.unchanged(id, planned, before, cancel).await?.is_none() {
            return Ok(());
        }
        self.edit(id, |entry| {
            entry.model = Some(to.model.clone());
            entry.effort = to.effort.clone();
        })
        .context(super::NOT_FOUND)?;
        if let Err(error) = self.save_index().await {
            self.edit(id, |entry| {
                entry.model = thread.model.clone();
                entry.effort = thread.effort.clone();
            });
            return Err(error.context("変更を保存できませんでした"));
        }
        self.publish_thread(id);
        let Some((_, transcript)) = self.unchanged(id, planned, after, cancel).await? else {
            return Ok(());
        };
        let Some(failed) = transcript.turns.last() else {
            return Ok(());
        };
        if self.closing.is_cancelled() {
            bail!(CLOSING);
        }
        let request = Payload {
            text: format!("{PROMPT}{}", failed.user.text),
            images: failed.user.images.clone(),
        };
        let origin = Origin::Switch {
            from: planned.turn_id.clone(),
            to: to.clone(),
        };
        let message_id = uuid::Uuid::new_v4().to_string();
        self.send_locked(id, request, message_id, origin).await?;
        // A stop that arrived before the new turn could take it.
        if cancel.is_cancelled() {
            self.cancel(id);
        }
        Ok(())
    }

    /// Changes a turn of a task that is not running, saves it and tells the windows when
    /// `change` says it did something. The caller holds the task's operation lock.
    async fn amend(
        &self,
        id: &str,
        turn_id: &str,
        change: impl FnOnce(&mut Turn) -> bool,
    ) -> anyhow::Result<()> {
        // While a turn runs, its conversation is in memory; the switch was called off then.
        if self.live_task(id).is_some() || self.thread(id).is_none() {
            return Ok(());
        }
        let mut transcript = self.transcript_of(id).await?;
        let Some(turn) = transcript.turns.iter_mut().find(|turn| turn.id == turn_id) else {
            return Ok(());
        };
        if !change(turn) {
            return Ok(());
        }
        let turn = turn.clone();
        transcript.revision += 1;
        let (store, owner) = (self.store.clone(), id.to_string());
        blocking(move || store.save_transcript(&owner, &transcript)).await?;
        self.publish_other_turn(id, &turn);
        Ok(())
    }

    /// A model's name as the picker shows it.
    fn model_name(&self, value: &str) -> String {
        let catalog = self.setup.catalog();
        let found = catalog["models"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|model| model["value"] == value);
        let Some(model) = found else {
            return value.to_string();
        };
        let name = model["name"].as_str().unwrap_or(value);
        let provider = model["provider"].as_str().unwrap_or_default();
        match catalog["providers"][provider].as_str() {
            Some(provider) => format!("{name}（{provider}）"),
            None => name.to_string(),
        }
    }
}

/// On the turn sent for a switch, so that it never leads to another one.
pub(super) fn mark_continuation(turn: &mut Turn, from: &str, to: &FallbackRoute) {
    turn.extra.insert(
        STATE.into(),
        json!({ "sourceTurnId": from, "model": to.model, "effort": to.effort }),
    );
}

/// On the failed turn, saved together with the turn that continues it.
pub(super) fn mark_started(turns: &mut [Turn], from: &str, to: &FallbackRoute) -> Option<Turn> {
    let turn = turns.iter_mut().find(|turn| turn.id == from)?;
    turn.extra.insert(STATE.into(), state("started", to));
    Some(turn.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(message: &str, detail: &str) -> TurnError {
        TurnError {
            message: message.into(),
            detail: Some(detail.into()),
        }
    }

    #[test]
    fn only_a_used_up_plan_is_a_limit() {
        for detail in [
            "HTTP error 429: subscription_sharing_usage_limit_exceeded: x",
            r#"429 {"type":"usage_limit_reached"}"#,
            "You've hit your usage limit. Try again later.",
            "Subscription Sharing usage limit",
        ] {
            assert!(is_usage_limit(&error("失敗", detail)), "{detail}");
        }
        for detail in [
            "429 Too Many Requests",
            "rate_limit_exceeded: slow down",
            "insufficient_quota",
        ] {
            assert!(
                !is_usage_limit(&error("利用上限に達しました。", detail)),
                "{detail}"
            );
        }
    }

    #[test]
    fn the_first_route_at_another_provider_is_taken() {
        let route = |model: &str| FallbackRoute {
            model: model.into(),
            effort: "low".into(),
        };
        let routes = [
            route(r#"["openai-codex","a"]"#),
            route("nonsense"),
            route("claude:haiku"),
            route(r#"["anthropic","b"]"#),
        ];
        let at = |current: &str| choose(&routes, current).map(|route| route.model.as_str());
        assert_eq!(at(r#"["openai-codex","z"]"#), Some("claude:haiku"));
        assert_eq!(at("claude:opus"), Some(r#"["openai-codex","a"]"#));
        assert_eq!(at("nonsense"), None);
        assert_eq!(choose(&routes[..1], r#"["openai-codex","z"]"#), None);
    }

    #[test]
    fn a_goal_anywhere_in_the_conversation_counts() {
        let turn = |text: &str, items: Value| -> Turn {
            serde_json::from_value(json!({
                "id": "t", "startedAt": 1, "status": "done", "user": { "text": text }, "items": items,
            }))
            .unwrap()
        };
        let tool = |name: &str, input: Value| {
            json!([{ "type": "tool", "id": "c", "name": name, "kind": "other",
                     "status": "completed", "input": input }])
        };
        for yes in [
            turn("  /Goal 直して", json!([])),
            turn("x", tool("mcp__a__create_goal", json!({}))),
            turn(
                "x",
                tool("code", json!({ "code": "await tools.create_goal({})" })),
            ),
        ] {
            assert!(has_goal_history(&[yes]));
        }
        for no in [
            turn("/goals", json!([])),
            turn("about /goal", tool("recreate_goal", json!({}))),
            turn("あ", tool("get_goal", json!({}))),
        ] {
            assert!(!has_goal_history(&[no]));
        }
    }
}
