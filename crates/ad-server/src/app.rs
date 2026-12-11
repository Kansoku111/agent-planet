//! What every request handler can reach. Features add their managers here.

use std::sync::{Arc, Mutex, PoisonError};

use ad_claude::auth::Auth;
use ad_claude::manager::Manager;
use ad_codex::Gp;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::backend::Backend;
use crate::bridge::Bridge;
use crate::builtin_mcp::BuiltinMcp;
use crate::config::AppPaths;
use crate::desktop::Desktop;
use crate::gp;
use crate::hub::Hub;
use crate::ops::Ops;
use crate::presets::Presets;
use crate::setup::Setup;
use crate::side_copies::SideCopies;
use crate::skills::translate::Translator;
use crate::tasks::Tasks;
use crate::teams::Teams;

pub struct App {
    pub paths: AppPaths,
    pub code_stamp: String,
    pub ui_build: String,
    /// The secret the window's URL carries.
    pub token: String,
    pub hub: Arc<Hub>,
    /// Settings, accounts and models of the data folder.
    pub backend: Arc<Backend>,
    /// What tasks run on: the backend, or a scripted model in tests.
    pub setup: Arc<dyn Setup>,
    /// Ordinary tasks.
    pub tasks: Arc<Tasks>,
    /// Agent teams, whose leaders and children are tasks of the kinds above.
    pub teams: Arc<Teams>,
    /// Task presets: a worker started from a task, and its report back to it.
    pub presets: Arc<Presets>,
    /// Usage and costs.
    pub ops: Arc<Ops>,
    /// Claude Code tasks.
    pub claude: Manager,
    /// Antigravity's `agy` without a window: a worker, a subagent or a team's child.
    pub agy: Arc<crate::agy::Agy>,
    /// AGY tasks: Antigravity's own agent over ACP, with this app as its window.
    pub agy_tasks: Arc<ad_claude::agy_tasks::Runner>,
    /// The user's consent to how Claude Code runs without a terminal are paid.
    pub claude_auth: Arc<Auth>,
    /// GP (Codex) tasks, the Codex sign-in and image generation.
    pub gp: Arc<Gp>,
    /// Subagents that run as another kind of task.
    pub bridge: Arc<Bridge>,
    /// What the side chats of GP, CL and AG tasks run on.
    pub side_copies: Arc<SideCopies>,
    /// Local, browser-initiated conversation search; not exposed to the model's history MCP.
    pub history: ad_builtin_mcp::history::HistoryStore,
    /// The task files 「セッションのデータ」 read last, while they stay the same.
    pub session_turns: ad_builtin_mcp::history::TurnCache,
    /// The built-in MCP servers, and those the app serves itself.
    pub builtin_mcp: Arc<BuiltinMcp>,
    /// Japanese descriptions of skills, made when the user asks.
    pub translator: Translator,
    /// What improving a skill or AGENTS.md reads, writes and puts back; asks no model.
    pub improver: Arc<crate::skills::improve::Improver>,
    /// The PC's dialogs and programs behind the file actions.
    pub desktop: Arc<dyn Desktop>,
    /// Cancelled once: connections close and the server stops.
    pub shutdown: CancellationToken,
    /// Orders the frames about the configuration, so that an older state never arrives last.
    pub publishing: Mutex<()>,
}

/// What the windows know of the configuration, to send only what a change altered.
#[derive(PartialEq)]
pub struct ConfigView {
    settings: Value,
    accounts: Value,
    catalog: Value,
    model_update: Value,
}

impl App {
    /// Whether an agent is working: the app must not exit or be replaced then.
    pub fn busy(&self) -> bool {
        self.tasks.busy()
            || self.teams.busy()
            || self.presets.busy()
            || self.claude.busy()
            || self.gp.busy()
            || self.agy_tasks.busy()
            || self.bridge.busy()
            || self.side_copies.busy()
    }

    /// The hello frame's `accounts`.
    pub fn accounts_json(&self) -> Value {
        let mut accounts = self.backend.accounts_json();
        accounts["codex"] = json!(self.gp.account.current());
        accounts
    }

    /// The models the windows offer: those of ordinary tasks, then the Codex account's.
    pub fn catalog(&self) -> Value {
        let mut catalog = self.setup.catalog();
        gp::add_models(&mut catalog, &self.gp.runner.cached_models());
        catalog
    }

    /// The model list with the custom models' names, which the teams show for a child of one
    /// (`teams::prompts::model_name`). The windows read those from the settings.
    pub fn team_catalog(&self) -> Value {
        let mut catalog = self.catalog();
        let customs: Vec<Value> = self
            .backend
            .settings
            .get()
            .custom_models
            .iter()
            .map(|custom| json!({ "id": custom.id, "name": custom.name }))
            .collect();
        catalog["customModels"] = Value::from(customs);
        catalog
    }

    pub fn config_view(&self) -> ConfigView {
        ConfigView {
            settings: self.backend.settings_json(),
            accounts: self.accounts_json(),
            catalog: self.catalog(),
            model_update: self.ops.models.view(),
        }
    }

    /// Tells every window what differs from `before`, taken before a change.
    pub fn publish_config(&self, before: &ConfigView) {
        let _order = self
            .publishing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let now = self.config_view();
        if now.settings != before.settings {
            self.hub
                .broadcast("settings", json!({ "settings": now.settings }));
        }
        if now.accounts != before.accounts {
            self.hub
                .broadcast("accounts", json!({ "accounts": now.accounts }));
        }
        if now.catalog != before.catalog {
            self.hub
                .broadcast("catalog", json!({ "catalog": now.catalog }));
        }
        // Which lists are followed depends on the keys and the sync setting.
        if now.model_update != before.model_update {
            self.hub
                .broadcast("modelUpdate", json!({ "modelUpdate": now.model_update }));
        }
    }

    /// Damaged files moved aside at startup, which the user should hear of.
    pub fn notices(&self) -> Vec<String> {
        let recovered = [
            self.backend.recovery.as_deref(),
            self.tasks.recovery(),
            self.ops.usage.notice.as_deref(),
            self.claude.recovery(),
            self.teams.recovery(),
            self.presets.recovery(),
        ];
        recovered
            .into_iter()
            .flatten()
            .map(str::to_string)
            .chain(self.gp.runner.damaged())
            .collect()
    }
}
