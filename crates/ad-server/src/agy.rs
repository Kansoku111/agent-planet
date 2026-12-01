//! Antigravity's `agy` as the app offers it: whether the user has it, its version, and the models
//! of their plan. Sessions run on the headless runners of the features that use them
//! (`ad_claude::agy`).
//!
//! AGY is a choice the user makes per feature, never a fallback: nothing switches to it, and its
//! models are not in the catalog, so the ordinary tasks' own agent never runs on them (the
//! Antigravity terms forbid turning its harness into another agent loop's model).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ad_claude::agy::{self, AgyModel};
use serde_json::{Value, json};

use crate::claude::ClaudeOptions;
use crate::hub::Hub;

/// How a model is saved where a feature keeps its choice.
pub const PREFIX: &str = "agy:";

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
}

impl Agy {
    pub fn new(claude: &ClaudeOptions) -> Arc<Agy> {
        Arc::new(Agy {
            claude: claude.clone(),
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
        json!(self.models())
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
            Status::Failed => Some("Antigravity のモデル一覧を取得できませんでした。agy を確かめて、アプリを再起動してください。".into()),
            Status::Ready if !self.offers(&format!("{PREFIX}{id}")) => Some(format!(
                "Antigravity のモデル「{id}」は、いまのプランで使えません。選び直してください。"
            )),
            Status::Ready => None,
        }
    }

    /// Why a read-only run cannot start: its limits were checked on one version of agy.
    pub fn read_only_refusal(&self) -> Option<String> {
        let (major, minor, patch) = agy::TESTED_VERSION;
        match self.lock().version {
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

    fn frame(&self) -> Value {
        json!({ "models": self.view(), "status": self.status().name() })
    }

    /// Asks the user's agy for its version and models once, in the background, and tells the
    /// windows.
    pub fn start(self: &Arc<Self>, hub: Arc<Hub>) {
        let env = (self.claude.environment)();
        let Some(program) = (self.claude.find_agy)(&env) else {
            self.lock().status = Status::Missing;
            hub.broadcast("agyModels", self.frame());
            return;
        };
        let agy = self.clone();
        tokio::spawn(async move {
            let version = match agy::version(&program, env.clone()).await {
                Ok(text) => agy::parse_version(&text),
                Err(error) => {
                    tracing::warn!("cannot read Antigravity's version: {error:#}");
                    None
                }
            };
            let listed = agy::list_models(&program, env).await;
            {
                let mut state = agy.lock();
                state.version = version;
                match listed {
                    Ok(models) => {
                        state.status = Status::Ready;
                        state.models = models;
                    }
                    Err(error) => {
                        tracing::warn!("cannot list Antigravity's models: {error:#}");
                        state.status = Status::Failed;
                    }
                }
            }
            hub.broadcast("agyModels", agy.frame());
        });
    }
}
