//! A handoff asks only the current task for a note. Unlike a delegation, it has no
//! worker, verification or automatic delivery. Only a fresh user message starts work.
use std::time::Duration;

use ad_core::handoff::Handoff;
use anyhow::{Context as _, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::{
    Presets, Source, SourceKind, lifecycle, protocol, source_key, validate_model, worker_levels,
};
use crate::app::App;
use crate::bridge::{self, route::Kind};
use crate::tasks::{model, owner::OwnedTask};

const MISSING: &str = "引き継ぎ元のタスクが見つかりません";
const BAD_MODEL: &str = "同じ実行方式で利用できるモデルを選んでください";
const NO_ANSWER: &str =
    "引き継ぎ文の作成を確認できなかったため、新しいセッションは作成していません。";

#[derive(Deserialize)]
pub struct Request {
    source: Source,
    choice: Option<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    model: Option<String>,
    effort: Option<String>,
}

pub(super) struct Waiting {
    pub id: String,
    pub submitted: bool,
    done: Option<oneshot::Sender<bool>>,
}

impl Waiting {
    pub(super) fn finish(&mut self, failed: bool) {
        if let Some(done) = self.done.take() {
            let _ = done.send(!failed && self.submitted);
        }
    }
}

/// Release the source even when preparation fails or the request is dropped.
struct Reservation<'a> {
    presets: &'a Presets,
    key: String,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.presets.lock().handoffs.remove(&self.key);
        self.presets.publish_handoffs();
    }
}

impl Presets {
    pub(crate) fn handoffs(&self) -> Vec<String> {
        self.lock().handoffs.keys().cloned().collect()
    }

    pub(crate) fn handing_off(&self, kind: SourceKind, id: &str) -> bool {
        let key = source_key(&Source {
            kind,
            id: id.to_owned(),
        });
        self.lock().handoffs.contains_key(&key)
    }

    fn publish_handoffs(&self) {
        if let Ok(app) = self.app() {
            let _order = super::lock(&self.publishing);
            app.hub
                .broadcast("handoffs", json!({"handoffs":self.handoffs()}));
        }
    }

    pub(super) fn finish_handoff(&self, kind: SourceKind, task: &str, failed: bool) {
        let key = source_key(&Source {
            kind,
            id: task.to_owned(),
        });
        if let Some(waiting) = self.lock().handoffs.get_mut(&key) {
            waiting.finish(failed);
        }
    }

    pub fn handoff_text(&self, source: Source) -> anyhow::Result<Value> {
        let app = self.app()?;
        let id = &source.id;
        let note = match source.kind {
            SourceKind::Thread => app.tasks.record(id).and_then(|t| Handoff::load(&t.extra)),
            SourceKind::Terminal => app.claude.handoff(id),
            SourceKind::Codex => app.gp.runner.meta(id).and_then(|t| Handoff::load(&t.extra)),
            SourceKind::Agy => app.agy_tasks.meta(id).and_then(|t| Handoff::load(&t.extra)),
        }
        .context("引き継ぎ内容が見つかりません")?;
        Ok(json!(note))
    }

    pub async fn handoff(&self, request: Request) -> anyhow::Result<Value> {
        let app = self.app()?;
        let source = request.source;
        let parent = self.parent(&source)?;
        parent.assert_free()?;
        self.guard_parent(&source)?;
        let target = Target::prepare(&app, &source, request.choice).await?;
        let id = uuid::Uuid::new_v4().to_string();
        let prompt = format!(
            "[Agent Desk: 引き継ぎ / {id}]\nこの会話を新しいセッションに引き継ぐため、参考情報をまとめてください。今回の依頼は文章作成のみです。ツール使用、調査、ファイル変更、実装、委託、目標の作成・続行はしないでください。\n現在の段階（相談・設計、調査、実装、検証、判断待ち、完了など）とユーザーの目的・要望の変更、制約、合意した事項と理由、未承認の提案、進捗、変更箇所、検証結果、却下案・失敗した方法、未解決事項と次の候補を、該当する範囲で簡潔に記録してください。承認済みと未決を厳密に分け、相談や未完了事項を作業指示に変えないでください。秘密情報は含めず、引き継ぎ文だけを返してください。"
        );
        let (done, receive) = oneshot::channel();
        let key = source_key(&source);
        {
            let mut state = self.lock();
            ensure!(!state.closing, super::CLOSING);
            ensure!(!state.handoffs.contains_key(&key), "引き継ぎ文を作成中です");
            state.handoffs.insert(
                key.clone(),
                Waiting {
                    id: id.clone(),
                    submitted: source.kind != SourceKind::Terminal,
                    done: Some(done),
                },
            );
        }
        let _reservation = Reservation { presets: self, key };
        self.publish_handoffs();
        let turn_id = self.ask_parent(&id, &source, &prompt, true).await?;
        let ok = tokio::time::timeout(Duration::from_secs(600), receive)
            .await
            .context(NO_ANSWER)?
            .context(NO_ANSWER)?;
        ensure!(ok, NO_ANSWER);
        // The terminal's transcript can lag behind its Stop hook. Require this exact
        // request, not just whatever happened to be the last reply in the window.
        for wait in lifecycle::ANSWER_WAITS_MS {
            tokio::time::sleep(Duration::from_millis(wait)).await;
            let Some(turn) = self.parent_turns(&source).await?.pop() else {
                continue;
            };
            let matches = match source.kind {
                SourceKind::Thread => turn.message_id.as_deref() == Some(&id),
                SourceKind::Terminal => protocol::matches_prompt(&turn.text, &prompt),
                _ => turn_id.as_deref() == Some(&turn.id) && turn.text == prompt,
            };
            if !matches || !turn.done || turn.answer.trim().is_empty() {
                continue;
            }
            let current = self.parent(&source)?;
            current.assert_free()?;
            ensure!(
                !self.lock().closing
                    && (parent.session.is_none() || parent.session == current.session)
                    && parent.model == current.model
                    && (parent.model_in_use.is_none()
                        || parent.model_in_use == current.model_in_use),
                NO_ANSWER
            );
            let note = Handoff {
                from: source.id,
                text: turn.answer,
            };
            return target.create(&app, note).await;
        }
        bail!(NO_ANSWER)
    }
}

// No client-provided workspace, permission, tool mode or destination harness.
enum Target {
    Thread(OwnedTask),
    Terminal(ad_claude::manager::NewTask),
    Codex(ad_codex::NewTask),
    Agy(ad_claude::agy_tasks::NewTask),
}

fn split(
    app: &App,
    kind: Kind,
    model: Option<String>,
) -> anyhow::Result<(Option<String>, Option<String>)> {
    if let Some(custom) = model.as_deref().filter(|id| id.starts_with("custom:")) {
        let (lead, _) =
            bridge::orchestrator(&app.backend.settings.get(), kind, custom).context(BAD_MODEL)?;
        Ok((Some(lead), model))
    } else {
        Ok((model, None))
    }
}

impl Target {
    async fn prepare(app: &App, source: &Source, choice: Option<Choice>) -> anyhow::Result<Self> {
        let id = &source.id;
        match source.kind {
            SourceKind::Thread => {
                let task = app.tasks.record(id).context(MISSING)?;
                let tool_mode = model::tool_mode_of(&task);
                let Choice { model, effort } = choice.unwrap_or(Choice {
                    model: task.model,
                    effort: Some(task.effort),
                });
                let model = model.context(BAD_MODEL)?;
                let (lead, _) = split(app, Kind::Ordinary, Some(model.clone()))?;
                let lead = lead.context(BAD_MODEL)?;
                ensure!(app.setup.offers(&lead), BAD_MODEL);
                let effort = effort.unwrap_or_default();
                let selection = app.setup.select(&model, &effort)?;
                let effort = selection.model.reasoning.unwrap_or_default();
                Ok(Self::Thread(OwnedTask {
                    workspace: task.workspace,
                    model,
                    effort,
                    mode: task.permission_mode,
                    tool_mode,
                    mark: ("handoff", Value::Null),
                }))
            }
            SourceKind::Terminal => {
                let task = app.claude.summary(id)?;
                // Preserve the CLI default and aliases. A reported runtime name need
                // not be a legal --model argument.
                let Choice { model, effort } = choice.unwrap_or_else(|| Choice {
                    model: task.custom.or(task.model.clone()),
                    effort: task.effort,
                });
                let (model, custom) = split(app, Kind::Claude, model)?;
                ad_claude::manager::check_choice(model.as_deref(), effort.as_deref())?;
                if let Some(name) = &model {
                    let key = format!("claude:{name}");
                    if model != task.model {
                        validate_model(app, &key)?;
                    }
                    if let Some(level) = &effort
                        && let Some(levels) = worker_levels(&app.catalog(), &key)
                    {
                        ensure!(levels.contains(level), "この推論レベルは指定できません");
                    }
                }
                Ok(Self::Terminal(ad_claude::manager::NewTask {
                    workspace: task.workspace,
                    model: Some(model),
                    effort: Some(effort),
                    custom,
                    ..Default::default()
                }))
            }
            SourceKind::Codex => {
                let task = app.gp.runner.meta(id).context(MISSING)?;
                ensure!(!task.is_ab() && !task.is_team(), MISSING);
                let Choice { model, effort } = choice.unwrap_or(Choice {
                    model: task.custom.or(task.model),
                    effort: task.effort,
                });
                let (model, custom) = split(app, Kind::Codex, model)?;
                let models = app.gp.runner.models(false).await?;
                let selected = models
                    .iter()
                    .find(|entry| Some(&entry.id) == model.as_ref())
                    .context(BAD_MODEL)?;
                ensure!(
                    effort
                        .as_ref()
                        .is_none_or(|level| selected.efforts.contains(level)),
                    "この推論レベルは指定できません"
                );
                Ok(Self::Codex(ad_codex::NewTask {
                    workspace: task.workspace,
                    model,
                    custom,
                    effort,
                    permission_mode: Some(task.permission_mode),
                    ..Default::default()
                }))
            }
            SourceKind::Agy => {
                let task = app.agy_tasks.meta(id).context(MISSING)?;
                let Choice { model, effort } = choice.unwrap_or(Choice {
                    model: task.custom.or(task.model),
                    effort: None,
                });
                ensure!(effort.is_none(), "AGY の推論レベルはモデルで選んでください");
                let (model, custom) = split(app, Kind::Agy, model)?;
                if let Some(name) = &model {
                    validate_model(app, &format!("agy:{name}"))?;
                }
                Ok(Self::Agy(ad_claude::agy_tasks::NewTask {
                    workspace: task.workspace,
                    model,
                    custom,
                    mode: Some(task.mode),
                    ..Default::default()
                }))
            }
        }
    }

    async fn create(self, app: &App, note: Handoff) -> anyhow::Result<Value> {
        match self {
            Self::Thread(mut new) => {
                new.mark.1 = json!(note);
                let id = app.tasks.create_owned(new, model::NEW_TITLE).await?;
                Ok(json!({"thread":app.tasks.summary_of(&id)}))
            }
            Self::Terminal(mut new) => {
                new.handoff = Some(note);
                Ok(json!({"terminal":app.claude.create(new)?}))
            }
            Self::Codex(mut new) => {
                new.handoff = Some(note);
                Ok(json!({"codex":app.gp.runner.create(new).await?}))
            }
            Self::Agy(mut new) => {
                new.handoff = Some(note);
                Ok(json!({"agy":app.agy_tasks.create(new)?}))
            }
        }
    }
}
