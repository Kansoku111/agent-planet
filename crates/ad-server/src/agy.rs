//! Antigravity's `agy` as the app offers it: whether the user has it, its version, and the models
//! of their plan. Sessions run on the headless runners of the features that use them
//! (`ad_claude::agy`).
//!
//! AGY is a choice the user makes per feature, never a fallback: nothing switches to it on its
//! own (a team's leader moves to it only when the user picks it), and its models are not in the
//! catalog, so the ordinary tasks' own agent never runs on them (the Antigravity terms forbid
//! turning its harness into another agent loop's model).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ad_claude::agy::{self, AgyModel};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use crate::claude::ClaudeOptions;
use crate::hub::Hub;

/// How a model is saved where a feature keeps its choice.
pub const PREFIX: &str = "agy:";

/// Whether agy's error says the plan's quota for the model is used up, in agy's own words (read
/// from agy 1.x). A busy model ("model capacity") is no usage limit: it passes on its own.
pub fn is_limit_text(text: &str) -> bool {
    let text = text.to_lowercase();
    // "You've reached your quota limit." and "You've reached your <plan> quota limit. Resets …".
    (text.contains("reached your") && text.contains("quota limit"))
        || [
            "quota limit reached",
            "you have exhausted your quota",
            // "5-hour usage limit reached", also of third-party models.
            "usage limit reached",
            "individual quota reached",
        ]
        .iter()
        .any(|sign| text.contains(sign))
}

/// Where the app is with the user's agy, for the views (`agyStatus`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Loading,
    /// No agy where the app looks.
    Missing,
    /// agy is there, but did not list its models.
    Failed,
    Ready,
}

impl Status {
    pub fn name(self) -> &'static str {
        match self {
            Status::Loading => "loading",
            Status::Missing => "missing",
            Status::Failed => "failed",
            Status::Ready => "ready",
        }
    }
}

struct State {
    status: Status,
    models: Vec<AgyModel>,
    /// What `agy --version` said, when it said a version.
    version: Option<(u64, u64, u64)>,
}

pub struct Agy {
    claude: ClaudeOptions,
    state: Mutex<State>,
    checking: AsyncMutex<()>,
}

impl Agy {
    pub fn new(claude: &ClaudeOptions) -> Arc<Agy> {
        Arc::new(Agy {
            claude: claude.clone(),
            checking: AsyncMutex::new(()),
            state: Mutex::new(State {
                status: Status::Loading,
                models: Vec::new(),
                version: None,
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The models for the pickers (`agyModels`); empty hides AGY from them.
    pub fn models(&self) -> Vec<AgyModel> {
        self.lock().models.clone()
    }

    pub fn status(&self) -> Status {
        self.lock().status
    }

    pub fn view(&self) -> Value {
        let state = self.lock();
        let version = state.version.map(|(a, b, c)| format!("{a}.{b}.{c}"));
        json!({ "models": state.models, "status": state.status.name(), "version": version })
    }

    /// Whether `agy:<id>` is one of the plan's models now.
    pub fn offers(&self, value: &str) -> bool {
        let Some(id) = value.strip_prefix(PREFIX) else {
            return false;
        };
        self.models().iter().any(|model| model.id == id)
    }

    /// Why a model cannot run now; None when it can.
    pub fn unusable(&self, id: &str) -> Option<String> {
        if id.is_empty() {
            return Some("Antigravity のモデルが選ばれていません。設定で選んでください。".into());
        }
        match self.status() {
            Status::Loading => Some("Antigravity のモデル一覧を読み込み中です。少し待ってからもう一度試してください。".into()),
            Status::Missing => Some("Antigravity の agy が見つかりません。".into()),
            Status::Failed => Some("Antigravity のモデル一覧を取得できませんでした。agy を確かめて、設定 → 情報から再確認してください。".into()),
            Status::Ready if !self.offers(&format!("{PREFIX}{id}")) => Some(format!(
                "Antigravity のモデル「{id}」は、いまのプランで使えません。選び直してください。"
            )),
            Status::Ready => None,
        }
    }

    /// Why a read-only run cannot start: its limits were checked on one version of agy.
    pub async fn read_only_refusal(&self) -> Option<String> {
        // agy can update itself while Agent Planet stays open. The version displayed in
        // Settings is not proof that the executable about to run has the same tool limits.
        let env = (self.claude.environment)();
        let version = match (self.claude.find_agy)(&env) {
            Some(program) => agy::version(&program, env).await.ok(),
            None => None,
        };
        let (major, minor, patch) = agy::TESTED_VERSION;
        match version.as_deref().and_then(agy::parse_version) {
            Some(version) if agy::read_only_tested(version) => None,
            found => Some(format!(
                "読み取り専用の制限は agy {major}.{minor}.{patch} 以降の {major}.x で確かめています。この agy（{}）では読み取り専用で起動しません。",
                found.map_or_else(
                    || "版が不明".to_string(),
                    |(a, b, c)| format!("{a}.{b}.{c}")
                )
            )),
        }
    }

    /// Why AGY may not start now: it would spend the user's AI credits after the plan's quota.
    pub fn credits_refusal(&self) -> Option<String> {
        let env = (self.claude.environment)();
        agy::credits_on(&env).then(|| agy::CREDITS_ON.to_string())
    }

    /// The model's name in the views.
    pub fn name_of(&self, id: &str) -> String {
        let found = self.models().into_iter().find(|model| model.id == id);
        found.map_or_else(|| id.to_string(), |model| model.name)
    }

    /// Refreshes the installed version and plan models. A model-list failure must not hide
    /// an installed CLI or its version (the CLI can still pick its own default model).
    pub async fn refresh(&self, hub: &Hub) {
        let _checking = self.checking.lock().await;
        let env = (self.claude.environment)();
        let next = if let Some(program) = (self.claude.find_agy)(&env) {
            let (version, listed) = tokio::join!(
                agy::version(&program, env.clone()),
                agy::list_models(&program, env),
            );
            let version = match version {
                Ok(text) => agy::parse_version(&text),
                Err(error) => {
                    tracing::warn!("cannot read Antigravity's version: {error:#}");
                    None
                }
            };
            let (status, models) = match listed {
                Ok(models) => (Status::Ready, models),
                Err(error) => {
                    tracing::warn!("cannot list Antigravity's models: {error:#}");
                    (Status::Failed, Vec::new())
                }
            };
            State {
                status,
                models,
                version,
            }
        } else {
            State {
                status: Status::Missing,
                models: Vec::new(),
                version: None,
            }
        };
        *self.lock() = next;
        hub.broadcast("agyModels", self.view());
    }
}

#[cfg(test)]
mod tests {
    use super::is_limit_text;

    #[test]
    fn agys_own_words_for_a_used_quota_are_a_usage_limit() {
        for text in [
            "You've reached your quota limit. Resets 3h.",
            "You’ve reached your Google AI Pro quota limit.",
            "You have exhausted your quota on this model.",
            "5-hour third-party usage limit reached",
            "individual quota reached",
        ] {
            assert!(is_limit_text(text), "{text}");
        }
        for text in ["model capacity exhausted", "HTTP 429", "停止しました"] {
            assert!(!is_limit_text(text), "{text}");
        }
    }
}
