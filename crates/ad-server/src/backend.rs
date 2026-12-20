//! The data folder's settings, accounts, model list and providers (ad-config), and what keeps
//! them current. Tasks reach it through [`Setup`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ad_config::catalog::{Billing, Endpoints};
use ad_config::factory::ProviderEndpoints;
use ad_config::model_value::{Harness, custom_model_id, harness_of, parse_model_value};
use ad_config::settings::{CustomModel, LocalLlmSettings, ToolMode};
use ad_config::{
    Accounts, ApiKeyKind, BuildError, Catalog, CredentialFile, ProviderFactory, Settings,
    SettingsStore, Snapshot, accounts_view,
};
use ad_core::{CancellationToken, PermissionMode};
use ad_mcp::McpServerConfig;
use anyhow::{Context as _, bail};
use serde_json::{Value, json};

use crate::config::AppPaths;
use crate::key_check::{KeyChecker, KeyEndpoints};
use crate::setup::{Price, Selection, Setup};
use crate::tasks::subagents::SubagentSettings;

/// The old app read the service model lists again after six hours.
pub const LIST_MAX_AGE: Duration = Duration::from_secs(6 * 60 * 60);
/// `{"mcpServers": {...}}` in the data folder: MCP servers every task gets.
const MCP_FILE: &str = "mcp.json";
/// The reasoning level of a task that names none.
const DEFAULT_EFFORT: &str = "medium";

/// Opens a sign-in page. Its URL can carry an ID token hint, so it is never logged or sent to
/// the windows.
pub type OpenUrl = Arc<dyn Fn(&str) -> anyhow::Result<()> + Send + Sync>;

/// Where the services are and how pages are opened. Tests point everything at this PC.
pub struct BackendOptions {
    /// None: the official model lists.
    pub lists: Option<Endpoints>,
    pub providers: ProviderEndpoints,
    /// Where API keys are checked.
    pub key_checks: KeyEndpoints,
    /// The Codex executable of GP. None: the bundled one (src/gp.rs).
    pub codex: Option<ad_codex::ProgramSource>,
    pub open_url: OpenUrl,
}

impl Default for BackendOptions {
    fn default() -> Self {
        BackendOptions {
            lists: None,
            providers: ProviderEndpoints::default(),
            key_checks: KeyEndpoints::default(),
            codex: None,
            open_url: Arc::new(crate::browser::open_external),
        }
    }
}

/// The ChatGPT sign-in as the windows see it (`LoginState` in web/src/types.ts).
#[derive(Default)]
pub struct Login {
    pub state: Option<Value>,
    /// Set while a sign-in is waiting.
    pub running: Option<Attempt>,
}

/// One sign-in attempt.
#[derive(Clone, Default)]
pub struct Attempt {
    /// Cancelling ends the attempt.
    pub cancel: CancellationToken,
    /// Cancelled once the attempt is over and saves nothing anymore.
    pub finished: CancellationToken,
}

/// Which service model lists to read now.
#[derive(Clone, Copy, Debug)]
pub enum Lists {
    /// Every list older than this.
    OlderThan(Duration),
    /// This provider's list, whatever its age (after its key changed).
    Of(&'static str),
    /// Every list, whatever its age (the user asked to check now).
    All,
}

pub struct Backend {
    home: PathBuf,
    my_pc: PathBuf,
    pub settings: SettingsStore,
    pub local_sync: tokio::sync::Mutex<()>,
    pub credentials: Arc<CredentialFile>,
    pub catalog: Arc<Catalog>,
    pub factory: ProviderFactory,
    pub key_checks: KeyChecker,
    pub open_url: OpenUrl,
    login: Mutex<Login>,
    /// A damaged settings file was moved aside at startup.
    pub recovery: Option<String>,
}

impl Backend {
    pub fn open(paths: &AppPaths, options: BackendOptions) -> anyhow::Result<Arc<Self>> {
        let (settings, recovery) =
            SettingsStore::open(&paths.home, Settings::for_new_install(&paths.my_pc))?;
        // Saved settings may list projects that never got a color.
        let my_pc = paths.my_pc.to_string_lossy();
        if let Err(error) = settings.mutate(|settings| {
            settings.assign_project_color(&my_pc);
            Ok(())
        }) {
            tracing::warn!(%error, "project colors were not saved");
        }
        let credentials = Arc::new(CredentialFile::new(&paths.home));
        let mut catalog = Catalog::new(&paths.home);
        if let Some(lists) = options.lists {
            catalog = catalog.with_endpoints(lists);
        }
        let catalog = Arc::new(catalog);
        let factory = ProviderFactory::with_endpoints(
            credentials.clone(),
            catalog.clone(),
            options.providers,
        )?;
        Ok(Arc::new(Backend {
            home: paths.home.clone(),
            my_pc: paths.my_pc.clone(),
            settings,
            local_sync: Default::default(),
            credentials,
            catalog,
            factory,
            key_checks: KeyChecker::new(options.key_checks)?,
            open_url: options.open_url,
            login: Mutex::default(),
            recovery: recovery.map(|recovery| recovery.message()),
        }))
    }

    pub fn login(&self) -> MutexGuard<'_, Login> {
        self.login.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn login_state(&self) -> Value {
        self.login()
            .state
            .clone()
            .unwrap_or_else(|| json!({ "phase": "idle" }))
    }

    pub fn settings_json(&self) -> Value {
        // Settings holds only JSON-compatible values.
        serde_json::to_value(&*self.settings.get()).unwrap_or_else(|error| {
            tracing::error!("cannot encode the settings: {error}");
            Value::Null
        })
    }

    /// The accounts this keeps. [`crate::app::App::accounts_json`] adds the Codex sign-in.
    pub fn accounts_json(&self) -> Value {
        accounts_view(&self.credentials, &self.settings.get(), &self.catalog)
    }

    /// With a damaged credential file, only the models that need no key are listed; `accounts`
    /// says why.
    fn snapshot(&self) -> Snapshot {
        let accounts = Accounts::read(&self.credentials).unwrap_or_default();
        self.catalog.snapshot(&self.settings.get(), &accounts)
    }

    /// The wanted service model lists of the accounts that are set up. With the sync of
    /// 設定 → モデル off, OpenCode Go is left alone, and Command Code is read only when asked for.
    pub fn due_lists(&self, wanted: Lists) -> Vec<&'static str> {
        let accounts = match Accounts::read(&self.credentials) {
            Ok(accounts) => accounts,
            Err(error) => {
                tracing::warn!("cannot refresh the model lists: {error}");
                return Vec::new();
            }
        };
        let signed_in = self
            .credentials
            .chatgpt_account()
            .is_ok_and(|account| account.signed_in);
        let auto = self.settings.get().model_auto_update;
        let due = |provider: &str| match wanted {
            Lists::All => true,
            Lists::Of(one) => one == provider,
            Lists::OlderThan(max_age) => {
                let max_age = i64::try_from(max_age.as_millis()).unwrap_or(i64::MAX);
                self.catalog
                    .fetched_at(provider)
                    .is_none_or(|at| ad_core::now_ms().saturating_sub(at) >= max_age)
            }
        };
        let command_code_asked = !matches!(wanted, Lists::OlderThan(_));
        [
            (
                "openai-codex",
                accounts.chatgpt_identity.is_some() && signed_in,
            ),
            (
                "opencode-go",
                accounts.keys.contains(&ApiKeyKind::OpencodeGo) && auto,
            ),
            (
                "command-code",
                accounts.keys.contains(&ApiKeyKind::CommandCode) && (auto || command_code_asked),
            ),
        ]
        .into_iter()
        .filter(|(provider, connected)| *connected && due(provider))
        .map(|(provider, _)| provider)
        .collect()
    }

    /// Reads one list of [`Self::due_lists`]; true when it changed. A failed read keeps the
    /// previous list.
    pub async fn read_list(&self, provider: &str) -> anyhow::Result<bool> {
        match provider {
            "openai-codex" => {
                let accounts = Accounts::read(&self.credentials)?;
                let identity = accounts
                    .chatgpt_identity
                    .context("ChatGPT にサインインしていません")?;
                let codex = self.factory.chatgpt_provider()?;
                let changed = self.catalog.refresh_chatgpt(&codex, &identity).await?;
                // Rates for models the app has no price for. The registry is asked only with
                // automatic model updates, which already allow reading public lists.
                if self.settings.get().model_auto_update
                    && let Err(error) = self.catalog.refresh_openai_prices().await
                {
                    tracing::warn!("{error}");
                }
                Ok(changed)
            }
            "opencode-go" => {
                let key = self
                    .credentials
                    .api_key(ApiKeyKind::OpencodeGo)?
                    .context("OpenCode Go のキーがありません")?;
                Ok(self.catalog.refresh_opencode_go(&key).await?)
            }
            "command-code" => Ok(self.catalog.refresh_command_code().await?),
            _ => bail!("不明なモデル一覧です: {provider}"),
        }
    }

    /// What the old app saved after creating a task, so the next one starts the same way.
    pub fn remember_task(
        &self,
        workspace: &str,
        model: Option<&str>,
        effort: Option<&str>,
        mode: Option<PermissionMode>,
        tool_mode: Option<ToolMode>,
    ) -> anyhow::Result<()> {
        let my_pc = self.my_pc.to_string_lossy();
        self.settings.mutate(|settings| {
            settings.last_workspace = Some(workspace.to_string());
            if let Some(model) = model.filter(|model| !model.is_empty()) {
                settings.default_model = Some(model.to_string());
            }
            if let Some(effort) = effort.filter(|effort| !effort.is_empty()) {
                settings.default_effort = effort.to_string();
            }
            if let Some(mode) = mode {
                settings.default_permission_mode = mode;
            }
            if let Some(tool_mode) = tool_mode {
                settings.default_tool_mode = tool_mode;
            }
            if workspace != my_pc && !settings.workspaces.iter().any(|entry| entry == workspace) {
                settings.workspaces.insert(0, workspace.to_string());
            }
            Ok(())
        })?;
        Ok(())
    }

    /// What the old app saved after a task's model, effort or permission mode changed; this app
    /// keeps the tool mode the same way.
    pub fn remember_choices(
        &self,
        model: Option<&str>,
        effort: Option<&str>,
        mode: Option<PermissionMode>,
        tool_mode: Option<ToolMode>,
    ) -> anyhow::Result<()> {
        self.settings.mutate(|settings| {
            if let Some(model) = model.filter(|model| !model.is_empty()) {
                settings.default_model = Some(model.to_string());
            }
            if let Some(effort) = effort {
                settings.default_effort = effort.to_string();
            }
            if let Some(mode) = mode {
                settings.default_permission_mode = mode;
            }
            if let Some(tool_mode) = tool_mode {
                settings.default_tool_mode = tool_mode;
            }
            Ok(())
        })?;
        Ok(())
    }

    /// A project known only through its tasks stays listed when one of them is deleted.
    pub fn keep_project(&self, workspace: &str) -> anyhow::Result<()> {
        let my_pc = self.my_pc.to_string_lossy();
        self.settings.mutate(|settings| {
            if workspace != my_pc && !settings.workspaces.iter().any(|entry| entry == workspace) {
                settings.workspaces.push(workspace.to_string());
            }
            Ok(())
        })?;
        Ok(())
    }

    pub fn my_pc(&self) -> &Path {
        &self.my_pc
    }
}

impl Setup for Backend {
    fn catalog(&self) -> Value {
        self.snapshot().to_json()
    }

    fn web_search(&self) -> Option<Arc<dyn ad_core::Tool>> {
        // Searching needs the plan's use allowed, as a GPT task's request does.
        let account = self.credentials.chatgpt_account().ok()?;
        if !(account.signed_in && account.plan_enabled) {
            return None;
        }
        let codex = self.factory.chatgpt_provider().ok()?;
        Some(crate::web_search::WebSearchTool::shared(Arc::new(codex)))
    }

    fn select(&self, model: &str, effort: &str) -> anyhow::Result<Selection> {
        let settings = self.settings.get();
        // A custom model's own turns run on its orchestrator; its worker is a tool of them.
        // Saved orchestrators are never custom, so this goes one level only.
        let model = match settings.custom_model(model) {
            Some(custom) if harness_of(&custom.orchestrator) == Some(Harness::App) => {
                custom.orchestrator.as_str()
            }
            // Its harness runs a loop of its own: it is never turned into a model of this one.
            Some(custom) => bail!(
                "カスタムモデル「{}」の指揮役は通常タスクのモデルではありません。指揮役のタスク（Claude Code・Codex・Antigravity）で選んでください。",
                custom.name
            ),
            None if custom_model_id(model).is_some() => {
                bail!(
                    "このカスタムモデルは削除されています。設定 → カスタムモデルを確かめるか、モデルを選び直してください。"
                )
            }
            None => model,
        };
        let accounts = Accounts::read(&self.credentials)?;
        let snapshot = self.catalog.snapshot(&settings, &accounts);
        let Some(info) = snapshot.find_value(model) else {
            if let Some((provider, id)) = parse_model_value(model)
                && provider == "local-llm"
            {
                let (profile, raw) = ad_config::local_llm::split_model(&id);
                let label = settings
                    .local_connection(profile)
                    .map_or("ローカル LLM", LocalLlmSettings::label);
                bail!(
                    "{label} の {raw} は利用できません。サーバーを起動してモデル一覧を開くか、モデルを選び直してください。"
                );
            }
            // A route whose models are listed only with its key: say that the key is missing.
            if let Some((provider, _)) = parse_model_value(model)
                && provider != "local-llm"
                && let Some(kind) = ApiKeyKind::for_provider(&provider)
                && !accounts.keys.contains(&kind)
            {
                bail!(BuildError::MissingKey(kind));
            }
            bail!("このモデルは利用できません: {model}。モデルの一覧から選び直してください。");
        };
        // As in the old app, no wish means the usual level, except at Command Code, where
        // it leaves the choice to the service.
        let wanted = match effort {
            "" if info.provider.starts_with("command-code") => None,
            "" => Some(DEFAULT_EFFORT),
            effort => Some(effort),
        };
        let model = info.model_ref(wanted, &settings);
        let provider = self.factory.build(&model, &settings)?;
        let price = info.pricing.clone().map(|pricing| Price {
            pricing,
            metered: info.billing() == Billing::PerToken,
        });
        Ok(Selection {
            provider,
            model,
            price,
        })
    }

    /// Read every turn, so that an edit applies without a restart.
    fn mcp_servers(&self) -> anyhow::Result<Vec<McpServerConfig>> {
        let path = self.home.join(MCP_FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(error).with_context(|| format!("{} を読めません", path.display()));
            }
        };
        // The parse error is left out: it can quote a value, which may be a secret.
        let value: Value = serde_json::from_str(&text)
            .map_err(|_| anyhow::anyhow!("{} は JSON ではありません", path.display()))?;
        Ok(ad_mcp::parse_mcp_servers(&value)?)
    }

    fn custom_instructions(&self, model: &str) -> String {
        self.settings.get().custom_instructions(false, Some(model))
    }

    fn custom_model(&self, value: &str) -> Option<CustomModel> {
        self.settings.get().custom_model(value).cloned()
    }

    fn local_llm(&self, model: &str) -> Option<LocalLlmSettings> {
        let (id, _) = ad_config::local_llm::split_model(model);
        self.settings.get().local_connection(id).cloned()
    }

    fn subagents(&self) -> SubagentSettings {
        let settings = self.settings.get();
        SubagentSettings {
            enabled: settings.subagents_enabled,
            route: settings.subagent_routes.rpi.clone(),
        }
    }

    /// A model hidden in 設定 → モデル is not offered either.
    fn offers(&self, model: &str) -> bool {
        self.settings.get().model_visibility.get(model) != Some(&false)
            && self
                .snapshot()
                .find_value(model)
                .is_some_and(|info| info.listed)
    }

    fn close_session(&self, session_id: &str) {
        self.factory.close_session(session_id);
    }

    fn shutdown(&self) {
        self.factory.close_connections();
    }
}
