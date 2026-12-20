//! The models the app offers: their ids and names, reasoning levels, context and
//! reply limits, image input and prices. The sources are the data bundled with
//! the app and the lists the services give ([`lists`]), as in the old app.

mod builtin;
mod lists;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use ad_core::{ModelRef, Usage};
use ad_provider_chat::local::normalize_base_url;
use ad_provider_openai::{CodexModel, CodexProvider, PERSISTENT, PERSISTENT_MODEL};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub use builtin::nearest_effort;
pub use lists::{Endpoints, ListError};

pub(crate) use builtin::{Definition, EFFORT_ORDER};

use crate::credentials::{ApiKeyKind, CredentialError, CredentialFile};
use crate::model_value::{current_provider_id, model_value, parse_model_value};
use crate::pricing::{CostTable, Pricing, deepseek_pricing};
use crate::settings::{LocalLlmThinking, Settings};
use lists::{CommandCodeModel, Endpoint, Lists, OpenAiPrices};

/// Provider ids and the names the UI shows (the old app's `PROVIDER_LABELS`;
/// `openai` is new: an OpenAI API key, billed per token).
pub const PROVIDER_LABELS: [(&str, &str); 8] = [
    ("openai-codex", "ChatGPT"),
    ("openai", "OpenAI"),
    ("anthropic", "Claude"),
    ("deepseek", "DeepSeek"),
    ("opencode-go", "OpenCode Go"),
    ("command-code", "Command Code"),
    ("command-code-claude", "Command Code（Claude）"),
    ("local-llm", "ローカル LLM"),
];

/// The reply limit of the ChatGPT route.
pub const CHATGPT_MAX_OUTPUT: u64 = 32_768;
/// The window of the bundled ChatGPT list; the account's own list may say more.
const CHATGPT_DEFAULT_CONTEXT: u64 = 272_000;
const DEEPSEEK_CONTEXT: u64 = 1_048_576;
const DEEPSEEK_MAX_OUTPUT: u64 = 256_000;
/// A server address of Strata's gateway, whose one model takes `reasoning_effort`.
const STRATA_BASE_URL: &str = "http://127.0.0.1:47831/v1";
const STRATA_REASONING_MODEL: &str = "gyro-gyro-s-abliterated-huihui";
/// Command Code models without a known reply limit.
const COMMAND_CODE_UNKNOWN_OUTPUT: u64 = 8192;
const COMMAND_CODE_IMAGE_MODELS: [&str; 2] = [
    "deepseek/deepseek-v4.1-flash",
    "deepseek/deepseek-v4-flash-vision-exp",
];

/// Which wire protocol a model speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Api {
    /// OpenAI Responses.
    Responses,
    /// Anthropic Messages.
    Messages,
    /// OpenAI Chat Completions.
    Chat,
}

/// How use of a model is paid for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Billing {
    /// A plan with usage limits (ChatGPT, OpenCode Go, Command Code).
    Subscription,
    /// Billed per token to the user's API key.
    PerToken,
    /// The user's own server.
    Local,
}

pub fn billing(provider: &str) -> Billing {
    match provider {
        "openai-codex" | "opencode-go" | "command-code" | "command-code-claude" => {
            Billing::Subscription
        }
        "local-llm" => Billing::Local,
        _ => Billing::PerToken,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelInfo {
    pub provider: String,
    pub id: String,
    pub name: String,
    pub api: Api,
    /// The window used unless the user chose another size.
    pub context_window: u64,
    /// The largest window the user may choose.
    pub max_context_window: u64,
    pub max_output: u64,
    pub supports_images: bool,
    /// Lightest first; empty when the model has no choice of level.
    pub reasoning_efforts: Vec<String>,
    pub pricing: Option<Pricing>,
    /// Whether the picker shows it (older and dated ids are only for saved choices).
    pub listed: bool,
}

impl ModelInfo {
    /// The UI's name for the model.
    pub fn value(&self) -> String {
        model_value(&self.provider, &self.id)
    }

    pub fn billing(&self) -> Billing {
        billing(&self.provider)
    }

    /// What to send to the provider. `effort` is mapped to the nearest level the
    /// model offers; `None` leaves the server's default. A chosen context size
    /// (設定) also limits the reply so the conversation still has room.
    pub fn model_ref(&self, effort: Option<&str>, settings: &Settings) -> ModelRef {
        let (mut context_window, mut max_output) = (self.context_window, self.max_output);
        if let Some(chosen) = settings.context_limits.for_model(&self.provider, &self.id) {
            context_window = chosen.min(self.max_context_window.max(self.context_window));
            if context_window < self.context_window {
                // Small local windows can't reserve the usual 8192-token floor.
                let floor = 8192.min(context_window / 4);
                max_output = max_output.min(floor.max(context_window / 5));
            }
        }
        ModelRef {
            provider: self.provider.clone(),
            id: self.id.clone(),
            reasoning: effort.and_then(|wanted| nearest_effort(wanted, &self.reasoning_efforts)),
            context_window,
            max_output,
            supports_images: self.supports_images,
        }
    }

    /// The (equivalent) price of one request, at `at_ms`.
    pub fn cost_usd(&self, usage: &Usage, at_ms: Option<i64>) -> Option<f64> {
        self.pricing.as_ref()?.cost_usd(usage, at_ms)
    }
}

/// Which accounts are set up, which decides the models offered.
#[derive(Clone, Debug, Default)]
pub struct Accounts {
    pub keys: BTreeSet<ApiKeyKind>,
    /// `client_id:subject` of the ChatGPT sign-in, which owns the cached list.
    pub chatgpt_identity: Option<String>,
}

impl Accounts {
    pub fn read(credentials: &CredentialFile) -> Result<Accounts, CredentialError> {
        let keys = credentials.masked_keys()?.into_keys().collect();
        let chatgpt_identity = credentials
            .chatgpt()?
            .filter(|c| !c.subject.is_empty())
            .map(|c| format!("{}:{}", c.client_id, c.subject));
        Ok(Accounts {
            keys,
            chatgpt_identity,
        })
    }

    fn has(&self, kind: ApiKeyKind) -> bool {
        self.keys.contains(&kind)
    }
}

/// The models available now.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub models: Vec<ModelInfo>,
}

impl Snapshot {
    pub fn find(&self, provider: &str, id: &str) -> Option<&ModelInfo> {
        let provider = current_provider_id(provider);
        self.models
            .iter()
            .find(|m| m.provider == provider && m.id == id)
    }

    /// By the UI's `["provider","id"]`.
    pub fn find_value(&self, value: &str) -> Option<&ModelInfo> {
        let (provider, id) = parse_model_value(value)?;
        self.find(&provider, &id)
    }

    /// The `Catalog` of web/src/types.ts.
    pub fn to_json(&self) -> Value {
        let effort = |level: &str| {
            let mut name = level.to_owned();
            if let Some(first) = name.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            json!({"value": level, "name": name})
        };
        let providers: Map<String, Value> = PROVIDER_LABELS
            .iter()
            .map(|(id, label)| ((*id).to_owned(), json!(label)))
            .collect();
        let listed = || self.models.iter().filter(|m| m.listed);
        let models: Vec<Value> = listed()
            .map(|m| {
                json!({
                    "value": m.value(), "provider": m.provider, "id": m.id,
                    "name": m.name, "description": null,
                    "contextWindow": m.context_window, "maxContextWindow": m.max_context_window,
                })
            })
            .collect();
        let efforts: Map<String, Value> = listed()
            .map(|m| {
                let levels: Vec<Value> = m.reasoning_efforts.iter().map(|l| effort(l)).collect();
                (m.value(), Value::Array(levels))
            })
            .collect();
        json!({
            "providers": providers,
            "models": models,
            "contextOptions": crate::settings::CONTEXT_CHOICES,
            "effortsByModel": efforts,
            "fallbackEfforts": [effort("low"), effort("medium"), effort("high")],
        })
    }
}

/// State of the Command Code list, for 設定 → アカウント.
#[derive(Clone, Debug, PartialEq)]
pub struct ListStatus {
    pub checked_at: Option<i64>,
    pub failed: bool,
    pub skipped: u32,
}

/// The catalog of one data folder, with the cached service lists.
pub struct Catalog {
    home: PathBuf,
    endpoints: Endpoints,
    loopback: bool,
    lists: Mutex<Lists>,
    /// One list read at a time, so an older answer cannot replace a newer one.
    refreshing: tokio::sync::Mutex<()>,
}

impl Catalog {
    pub fn new(home: &Path) -> Catalog {
        Catalog {
            home: home.to_path_buf(),
            endpoints: Endpoints::default(),
            loopback: false,
            lists: Mutex::new(Lists::load(home)),
            refreshing: tokio::sync::Mutex::new(()),
        }
    }

    /// For tests: the lists come from a fake server on this machine.
    pub fn with_endpoints(mut self, endpoints: Endpoints) -> Catalog {
        self.endpoints = endpoints;
        self.loopback = true;
        self
    }

    fn lists(&self) -> MutexGuard<'_, Lists> {
        self.lists.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn client(&self, service: &'static str) -> Result<reqwest::Client, ListError> {
        lists::http_client(self.loopback).map_err(|error| ListError::Fetch {
            service,
            reason: error.to_string(),
        })
    }

    /// Reads the ChatGPT account's models; true when the list changed.
    pub async fn refresh_chatgpt(
        &self,
        codex: &CodexProvider,
        identity: &str,
    ) -> Result<bool, ListError> {
        let _one = self.refreshing.lock().await;
        let list = lists::fetch_chatgpt(codex, identity).await?;
        lists::save(&self.home, lists::CHATGPT_FILE, "ChatGPT", &list)?;
        let mut cached = self.lists();
        let changed = cached.chatgpt.as_ref().is_none_or(|old| {
            old.identity != list.identity || json!(old.models) != json!(list.models)
        });
        cached.chatgpt = Some(list);
        Ok(changed)
    }

    /// Reads what OpenCode Go serves (with the user's key); true when it changed.
    pub async fn refresh_opencode_go(&self, key: &str) -> Result<bool, ListError> {
        let _one = self.refreshing.lock().await;
        let client = self.client("OpenCode Go")?;
        let previous = self.lists().opencode_definitions.clone();
        let (served, definitions) =
            lists::fetch_opencode(&client, &self.endpoints, key, &previous).await?;
        lists::save(
            &self.home,
            lists::OPENCODE_DEFINITIONS_FILE,
            "OpenCode Go",
            &definitions,
        )?;
        lists::save(&self.home, lists::OPENCODE_FILE, "OpenCode Go", &served)?;
        let mut cached = self.lists();
        let changed = cached
            .opencode
            .as_ref()
            .is_none_or(|old| old.ids != served.ids)
            || cached.opencode_definitions.models != definitions.models;
        cached.opencode = Some(served);
        cached.opencode_definitions = definitions;
        Ok(changed)
    }

    /// Reads Command Code's public list; true when it changed.
    pub async fn refresh_command_code(&self) -> Result<bool, ListError> {
        let _one = self.refreshing.lock().await;
        let client = self.client("Command Code")?;
        let previous = self.lists().command_code.clone();
        let result = lists::fetch_command_code(&client, &self.endpoints, previous.as_ref()).await;
        let (list, registry) = match result {
            Ok(read) => read,
            Err(error) => {
                self.lists().command_code_failed = true;
                return Err(error);
            }
        };
        lists::save(&self.home, lists::COMMAND_CODE_FILE, "Command Code", &list)?;
        let mut cached = self.lists();
        let changed = previous.is_none_or(|old| old.models != list.models);
        cached.command_code = Some(list);
        cached.command_code_failed = false;
        // Already read for the list, so taking prices from it asks nothing more.
        if let Some(registry) = registry {
            self.keep_openai_prices(&mut cached, &registry);
        }
        Ok(changed)
    }

    /// Reads OpenAI's rates for listed ChatGPT and Command Code models the bundled data has
    /// no price for. Asks only when such a model has not been looked up yet, or once a day;
    /// true when it asked and kept what it found. A failed read keeps the last rates.
    pub async fn refresh_openai_prices(&self) -> Result<bool, ListError> {
        const DAY_MS: i64 = 24 * 60 * 60 * 1000;
        let _one = self.refreshing.lock().await;
        {
            let lists = self.lists();
            let wanted = unpriced_openai_ids(&lists);
            let known = &lists.openai_prices;
            let fresh = ad_core::now_ms().saturating_sub(known.checked_at) < DAY_MS;
            if wanted.is_empty() || (fresh && wanted.is_subset(&known.checked)) {
                return Ok(false);
            }
        }
        let client = self.client("OpenCode")?;
        let registry = lists::fetch_registry(&client, &self.endpoints).await?;
        self.keep_openai_prices(&mut self.lists(), &registry);
        Ok(true)
    }

    fn keep_openai_prices(&self, cached: &mut Lists, registry: &Value) {
        let checked = unpriced_openai_ids(cached);
        let prices = OpenAiPrices {
            models: checked
                .iter()
                .filter_map(|id| Some((id.clone(), lists::registry_openai_price(registry, id)?)))
                .collect(),
            checked,
            checked_at: ad_core::now_ms(),
        };
        // Only a cache: when it cannot be saved the rates still apply until the app ends.
        if let Err(error) = lists::save(&self.home, lists::OPENAI_PRICES_FILE, "OpenAI", &prices) {
            tracing::warn!("{error}");
        }
        cached.openai_prices = prices;
    }

    /// The API reference price of a ChatGPT or GP model: the bundled official rates, else
    /// the registry's.
    pub fn chatgpt_pricing(&self, id: &str) -> Option<Pricing> {
        openai_pricing(&self.lists(), id)
    }

    pub fn command_code_status(&self) -> ListStatus {
        let lists = self.lists();
        ListStatus {
            checked_at: lists.command_code.as_ref().map(|l| l.checked_at),
            failed: lists.command_code_failed,
            skipped: lists.command_code.as_ref().map_or(0, |l| l.skipped),
        }
    }

    /// When each list was last read: `openai-codex`, `opencode-go`,
    /// `command-code`. The old app re-read them after six hours.
    pub fn fetched_at(&self, provider: &str) -> Option<i64> {
        let lists = self.lists();
        match provider {
            "openai-codex" => lists.chatgpt.as_ref().map(|l| l.fetched_at),
            "opencode-go" => lists.opencode.as_ref().map(|l| l.fetched_at),
            "command-code" => lists.command_code.as_ref().map(|l| l.checked_at),
            _ => None,
        }
    }

    /// The models available with these settings and accounts. ChatGPT and
    /// Claude are always offered (a missing sign-in or key shows when used);
    /// the others once their key or server is set up.
    pub fn snapshot(&self, settings: &Settings, accounts: &Accounts) -> Snapshot {
        let lists = self.lists();
        let mut models = chatgpt_models(&lists, accounts);
        models.extend(bundled("anthropic"));
        if accounts.has(ApiKeyKind::OpenAi) {
            models.extend(bundled("openai"));
        }
        if accounts.has(ApiKeyKind::DeepSeek) {
            models.extend(deepseek_models());
        }
        if accounts.has(ApiKeyKind::OpencodeGo) {
            models.extend(opencode_models(&lists, settings.model_auto_update));
        }
        if accounts.has(ApiKeyKind::CommandCode)
            && let Some(list) = &lists.command_code
        {
            models.extend(list.models.iter().map(|m| command_code_model(m, &lists)));
        }
        let multiple = settings.local_servers().count() > 1;
        for (profile, local) in settings.local_servers() {
            models.extend(local_models(profile, local, multiple));
        }
        Snapshot { models }
    }

    /// The levels of a ChatGPT model, from the account's list or the bundled one.
    pub(crate) fn chatgpt_efforts(&self, id: &str) -> Option<Vec<String>> {
        let cached = self.lists().chatgpt.as_ref().and_then(|list| {
            let model = list.models.iter().find(|m| m.id == id)?;
            Some(model.reasoning_efforts.clone())
        });
        cached
            .or_else(|| builtin::definition("openai-codex", id).map(builtin::low_to_max_efforts))
            .filter(|efforts| !efforts.is_empty())
    }

    /// Whether Command Code's list has this model on the protocol that its
    /// provider id (`command-code` or `command-code-claude`) speaks.
    pub(crate) fn command_code_serves(&self, provider: &str, id: &str) -> bool {
        self.lists().command_code.as_ref().is_some_and(|list| {
            list.models.iter().any(|m| {
                m.id == id
                    && (m.endpoint == Endpoint::Messages) == (provider == "command-code-claude")
            })
        })
    }

    /// The bundled definition behind an OpenCode Go model.
    pub(crate) fn opencode_definition(&self, id: &str) -> Option<Definition> {
        builtin::definition("opencode-go", id).cloned().or_else(|| {
            self.lists()
                .opencode_definitions
                .models
                .iter()
                .find(|m| m.id == id)
                .cloned()
        })
    }
}

fn per_token(cost: &CostTable) -> Option<Pricing> {
    Some(Pricing::PerToken(cost.clone()))
}

fn dated(id: &str) -> bool {
    id.rsplit_once('-')
        .is_some_and(|(_, date)| date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()))
}

/// Anthropic and OpenAI API models.
fn bundled(provider: &'static str) -> Vec<ModelInfo> {
    builtin::definitions(provider)
        .iter()
        .map(|model| ModelInfo {
            provider: provider.into(),
            id: model.id.clone(),
            name: model.name.clone(),
            api: model.api,
            context_window: model.context_window,
            max_context_window: model.context_window,
            max_output: model.max_tokens,
            supports_images: model.images,
            reasoning_efforts: {
                let mut levels = builtin::low_to_max_efforts(model);
                // A Responses API mode, not a wire effort or a capability of every Astra route.
                if provider == "openai" && model.id == PERSISTENT_MODEL {
                    levels.push(PERSISTENT.into());
                }
                levels
            },
            pricing: per_token(&model.cost),
            listed: match provider {
                "openai" => builtin::is_current_gpt(&model.id),
                _ => !dated(&model.id),
            },
        })
        .collect()
}

/// The bundled Standard API reference price by model ID, independent of the account's picker.
fn bundled_openai_pricing(id: &str) -> Option<Pricing> {
    builtin::published_openai_model(id)
        .or_else(|| builtin::definition("openai-codex", id))
        .or_else(|| builtin::definition("openai", id))
        .and_then(|model| per_token(&model.cost))
}

/// The bundled price, else the registry's. The registry only fills gaps: a price already
/// bundled never changes.
fn openai_pricing(lists: &Lists, id: &str) -> Option<Pricing> {
    bundled_openai_pricing(id).or_else(|| registry_pricing(lists, id))
}

fn registry_pricing(lists: &Lists, id: &str) -> Option<Pricing> {
    lists.openai_prices.models.get(id).and_then(per_token)
}

/// Listed ChatGPT and Command Code (chat) models with no bundled price.
fn unpriced_openai_ids(lists: &Lists) -> BTreeSet<String> {
    let chatgpt = lists
        .chatgpt
        .iter()
        .flat_map(|list| &list.models)
        .map(|model| &model.id)
        .filter(|id| bundled_openai_pricing(id).is_none());
    let command_code = lists
        .command_code
        .iter()
        .flat_map(|list| &list.models)
        .filter(|model| model.endpoint == Endpoint::Chat && command_code_bundled(model).is_none())
        .map(|model| &model.id);
    chatgpt.chain(command_code).cloned().collect()
}

/// The account's own list when it was read for the signed-in account, else the
/// bundled one.
fn chatgpt_models(lists: &Lists, accounts: &Accounts) -> Vec<ModelInfo> {
    let cached = lists
        .chatgpt
        .as_ref()
        .filter(|list| accounts.chatgpt_identity.as_deref() == Some(list.identity.as_str()));
    if let Some(list) = cached {
        return list
            .models
            .iter()
            .map(|model| account_model(model, lists))
            .collect();
    }
    builtin::definitions("openai-codex")
        .iter()
        .map(|model| ModelInfo {
            provider: "openai-codex".into(),
            id: model.id.clone(),
            name: model.name.clone(),
            api: Api::Responses,
            context_window: CHATGPT_DEFAULT_CONTEXT.min(model.context_window),
            max_context_window: model.context_window,
            max_output: CHATGPT_MAX_OUTPUT,
            supports_images: model.images,
            reasoning_efforts: builtin::low_to_max_efforts(model),
            pricing: openai_pricing(lists, &model.id),
            listed: true,
        })
        .collect()
}

fn account_model(model: &CodexModel, lists: &Lists) -> ModelInfo {
    ModelInfo {
        provider: "openai-codex".into(),
        id: model.id.clone(),
        name: model.name.clone(),
        api: Api::Responses,
        context_window: model.context_window,
        max_context_window: model.max_context_window.max(model.context_window),
        max_output: model.max_output.min(CHATGPT_MAX_OUTPUT),
        supports_images: model.supports_images,
        reasoning_efforts: model.reasoning_efforts.clone(),
        pricing: openai_pricing(lists, &model.id),
        listed: model.listed,
    }
}

/// DeepSeek's own API (the models of the old app's DeepSeek route).
fn deepseek_models() -> Vec<ModelInfo> {
    [
        ("deepseek-flash", "DeepSeek-V4.1-Flash", true),
        ("deepseek-v4-pro", "DeepSeek-V4-Pro", false),
    ]
    .into_iter()
    .map(|(id, name, images)| ModelInfo {
        provider: "deepseek".into(),
        id: id.into(),
        name: name.into(),
        api: Api::Chat,
        context_window: DEEPSEEK_CONTEXT,
        max_context_window: DEEPSEEK_CONTEXT,
        max_output: DEEPSEEK_MAX_OUTPUT,
        supports_images: images,
        reasoning_efforts: ["off", "low", "high", "max"].map(str::to_owned).to_vec(),
        pricing: deepseek_pricing(id),
        listed: true,
    })
    .collect()
}

/// The bundled OpenCode Go models, limited to what the service serves now when
/// automatic model updates are on, plus served models the registry describes.
fn opencode_models(lists: &Lists, auto_update: bool) -> Vec<ModelInfo> {
    let served: Option<BTreeSet<&str>> = lists
        .opencode
        .as_ref()
        .filter(|_| auto_update)
        .map(|list| list.ids.iter().map(String::as_str).collect());
    let additions = lists
        .opencode_definitions
        .models
        .iter()
        .filter(|m| served.is_some() && builtin::definition("opencode-go", &m.id).is_none());
    builtin::definitions("opencode-go")
        .iter()
        .chain(additions)
        .filter(|model| {
            served
                .as_ref()
                .is_none_or(|ids| ids.contains(model.id.as_str()))
        })
        .map(opencode_model)
        .collect()
}

fn opencode_model(model: &Definition) -> ModelInfo {
    ModelInfo {
        provider: "opencode-go".into(),
        id: model.id.clone(),
        name: model.name.clone(),
        api: model.api,
        context_window: model.context_window,
        max_context_window: model.context_window,
        max_output: model.max_tokens,
        supports_images: model.images,
        reasoning_efforts: builtin::supported_levels(model),
        pricing: per_token(&model.cost),
        listed: true,
    }
}

/// The old app's `contextOutputBudget`: room stays for the conversation when a
/// model's reply limit is large.
fn context_output_budget(context: u64) -> u64 {
    1.max(context / 4).max(context.saturating_sub(131_072))
}

/// The native API price of the same id, else Command Code's own table.
fn command_code_bundled(model: &CommandCodeModel) -> Option<&'static CostTable> {
    let provider = match model.endpoint {
        Endpoint::Messages => "command-code-claude",
        Endpoint::Chat => "command-code",
    };
    let native = match model.endpoint {
        Endpoint::Messages => builtin::definition("anthropic", &model.id),
        Endpoint::Chat => builtin::published_openai_model(&model.id)
            .or_else(|| builtin::definition("openai-codex", &model.id)),
    };
    native
        .map(|m| &m.cost)
        .or_else(|| builtin::command_code_pricing(provider, &model.id))
}

fn command_code_model(model: &CommandCodeModel, lists: &Lists) -> ModelInfo {
    let messages = model.endpoint == Endpoint::Messages;
    let (provider, api) = if messages {
        ("command-code-claude", Api::Messages)
    } else {
        ("command-code", Api::Chat)
    };
    let fits = |limit: Option<u64>| limit.filter(|n| *n > 0 && *n <= model.context_window);
    let output = fits(model.max_tokens)
        .or_else(|| fits(builtin::command_code_output_limit(&model.id)))
        .unwrap_or(COMMAND_CODE_UNKNOWN_OUTPUT);
    // The registry's `openai` entry of the same id is OpenAI's own model, whose rates
    // Command Code's chat route stands for.
    let pricing = match command_code_bundled(model) {
        Some(cost) => per_token(cost),
        None if !messages => registry_pricing(lists, &model.id),
        None => None,
    };
    ModelInfo {
        provider: provider.into(),
        id: model.id.clone(),
        name: model.name.clone(),
        api,
        context_window: model.context_window,
        max_context_window: model.context_window,
        max_output: output.min(context_output_budget(model.context_window)),
        supports_images: !messages && COMMAND_CODE_IMAGE_MODELS.contains(&model.id.as_str()),
        reasoning_efforts: builtin::command_code_efforts(&model.id, messages),
        pricing,
        listed: true,
    }
}

fn local_models(
    profile: &str,
    local: &crate::settings::LocalLlmSettings,
    multiple: bool,
) -> Vec<ModelInfo> {
    let Some(base_url) = local.base_url.as_deref() else {
        return Vec::new();
    };
    let strata = normalize_base_url(base_url).is_ok_and(|url| url == STRATA_BASE_URL);
    local
        .models
        .iter()
        .map(|model| {
            let efforts: &[&str] = match local.thinking {
                LocalLlmThinking::None if strata && model.id == STRATA_REASONING_MODEL => {
                    &["off", "low", "medium", "high"]
                }
                LocalLlmThinking::None => &[],
                LocalLlmThinking::ReasoningEffort => &["off", "low", "medium", "high"],
                LocalLlmThinking::Qwen
                | LocalLlmThinking::QwenChatTemplate
                | LocalLlmThinking::Deepseek => &["off", "high"],
            };
            let effective = ad_provider_chat::local::LocalModel {
                // A local server may have allocated less than the configured size.
                context_window: match (local.context_window, model.context_window) {
                    (Some(limit), Some(reported)) => Some(limit.min(reported)),
                    (limit, reported) => limit.or(reported),
                },
                ..model.clone()
            };
            let context_window = effective.context_window_or_default();
            let max_output = match local.max_output {
                Some(limit) => limit.min(context_window),
                None => effective.max_output(),
            };
            ModelInfo {
                provider: "local-llm".into(),
                id: if profile == "main" {
                    model.id.clone()
                } else {
                    format!("@{profile}:{}", model.id)
                },
                name: if multiple {
                    format!("{} / {}", local.label(), model.id)
                } else {
                    model.id.clone()
                },
                api: Api::Chat,
                context_window,
                max_context_window: context_window,
                max_output,
                supports_images: local.supports_images,
                reasoning_efforts: efforts.iter().map(|l| (*l).to_owned()).collect(),
                pricing: None,
                listed: true,
            }
        })
        .collect()
}
