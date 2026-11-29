//! Keeping the model lists current, and what 設定 → 情報 shows of it (`ModelUpdate` in
//! web/src/types.ts).
//!
//! The old app also added models from newer pi-ai releases. This app has no pi-ai: its models are
//! bundled with it, and the ChatGPT, OpenCode Go and Command Code lists follow the services
//! (ad-config's catalog). So `latest`, `source` and `models` stay empty.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ad_config::ApiKeyKind;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::app::App;
use crate::backend::{Backend, Lists};
use crate::tasks::store::write_atomic;

const FILE: &str = "model-updates.json";
/// The lists whose new models the windows announce, with the name of their service.
const ANNOUNCED: [(&str, &str); 2] = [("openai-codex", "ChatGPT"), ("opencode-go", "OpenCode Go")];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AddedModel {
    pub provider: String,
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LastAdded {
    pub at: i64,
    pub source: String,
    pub models: Vec<AddedModel>,
}

/// The ChatGPT account's list.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Account {
    /// `ok`, `signed-out` or `error`; None before the first try.
    status: Option<String>,
    checked_at: Option<i64>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Saved {
    checked_at: Option<i64>,
    last_added: Option<LastAdded>,
    account: Account,
}

#[derive(Default)]
struct State {
    saved: Saved,
    /// Why the last reads of this run failed, by provider.
    failures: BTreeMap<&'static str, String>,
    checking: bool,
    checking_command_code: bool,
}

pub struct ModelUpdates {
    file: PathBuf,
    backend: Arc<Backend>,
    state: Mutex<State>,
    /// One check at a time.
    running: tokio::sync::Mutex<()>,
}

impl ModelUpdates {
    pub fn open(home: &Path, backend: Arc<Backend>) -> ModelUpdates {
        let file = home.join(FILE);
        // Only what is shown: a damaged file starts empty.
        let saved = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        ModelUpdates {
            file,
            backend,
            state: Mutex::new(State {
                saved,
                ..State::default()
            }),
            running: tokio::sync::Mutex::new(()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `ModelUpdate` in web/src/types.ts.
    pub fn view(&self) -> Value {
        let command_code = self.backend.catalog.command_code_status();
        let auto = self.backend.settings.get().model_auto_update;
        let opencode_keyed = self
            .backend
            .credentials
            .has_api_key(ApiKeyKind::OpencodeGo)
            .unwrap_or(false);
        let opencode_checked = self.backend.catalog.fetched_at("opencode-go");
        let state = self.lock();
        let error = state
            .failures
            .values()
            .cloned()
            .collect::<Vec<_>>()
            .join(" / ");
        json!({
            "phase": if state.checking { "checking" } else { "idle" },
            "checkedAt": state.saved.checked_at,
            "latest": null,
            "source": null,
            "error": (!error.is_empty()).then_some(error),
            "lastAdded": state.saved.last_added,
            "models": [],
            "account": {
                "status": state.saved.account.status,
                "checkedAt": state.saved.account.checked_at,
                "retired": [],
            },
            "commandCode": {
                "checkedAt": command_code.checked_at,
                "error": command_code.failed,
                "skipped": command_code.skipped,
                "checking": state.checking_command_code,
                // The list is used as soon as it was read: there is nothing to restart.
                "applied": command_code.checked_at.is_some(),
                "applyError": false,
            },
            "opencodeGo": (opencode_keyed && auto).then(|| json!({
                "checkedAt": opencode_checked,
                "error": state.failures.contains_key("opencode-go"),
                "hidden": [],
                "missing": [],
            })),
        })
    }

    /// The models the announced lists offer now, by provider. None for a list never read: its
    /// first reading adds nothing new.
    fn offered(&self, app: &App) -> BTreeMap<&'static str, Option<BTreeSet<String>>> {
        let catalog = app.catalog();
        ANNOUNCED
            .iter()
            .map(|(provider, _)| {
                let ids = self
                    .backend
                    .catalog
                    .fetched_at(provider)
                    .map(|_| models_of(&catalog, provider).map(|(id, _)| id).collect());
                (*provider, ids)
            })
            .collect()
    }

    fn publish(&self, app: &App) {
        let _order = app
            .publishing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let view = self.view();
        app.hub
            .broadcast("modelUpdate", json!({ "modelUpdate": view }));
    }

    /// Reads the wanted lists, tells the windows what changed and remembers what is new.
    pub async fn check(&self, app: &App, wanted: Lists) {
        let _one = self.running.lock().await;
        let due = self.backend.due_lists(wanted);
        // The screen also says when there is no ChatGPT sign-in to follow.
        let signed_in = self
            .backend
            .credentials
            .chatgpt_account()
            .is_ok_and(|account| account.signed_in);
        let asked_account = matches!(wanted, Lists::All | Lists::Of("openai-codex"));
        if due.is_empty() && !asked_account {
            return;
        }
        let before = app.config_view();
        let offered = self.offered(app);
        {
            let mut state = self.lock();
            state.checking = true;
            state.checking_command_code = due.contains(&"command-code");
        }
        self.publish(app);
        let mut results = Vec::new();
        for provider in &due {
            results.push((*provider, self.backend.read_list(provider).await));
        }
        let now = ad_core::now_ms();
        let after = self.offered(app);
        let added = self.added(app, &offered, &after, now);
        {
            let mut state = self.lock();
            state.checking = false;
            state.checking_command_code = false;
            state.saved.checked_at = Some(now);
            if !signed_in {
                state.failures.remove("openai-codex");
                state.saved.account = Account {
                    status: Some("signed-out".into()),
                    checked_at: Some(now),
                };
            }
            for (provider, result) in results {
                if provider == "openai-codex" {
                    let status = if result.is_ok() { "ok" } else { "error" };
                    state.saved.account = Account {
                        status: Some(status.into()),
                        checked_at: Some(now),
                    };
                }
                match result {
                    Ok(_) => {
                        state.failures.remove(provider);
                    }
                    Err(error) => {
                        tracing::warn!("{error:#}");
                        state.failures.insert(provider, format!("{error:#}"));
                    }
                }
            }
            if let Some(added) = added {
                state.saved.last_added = Some(added);
            }
            self.save(&state.saved);
        }
        app.publish_config(&before);
        self.publish(app);
    }

    /// What the lists offer now and did not before. Only one service is named at a time: the
    /// windows show one notice.
    fn added(
        &self,
        app: &App,
        before: &BTreeMap<&'static str, Option<BTreeSet<String>>>,
        after: &BTreeMap<&'static str, Option<BTreeSet<String>>>,
        now: i64,
    ) -> Option<LastAdded> {
        let catalog = app.catalog();
        let mut models = Vec::new();
        let mut sources = Vec::new();
        for (provider, service) in ANNOUNCED {
            let (Some(Some(old)), Some(Some(new))) = (before.get(provider), after.get(provider))
            else {
                continue;
            };
            // A list that was empty (signed out, no key) gains nothing new.
            if old.is_empty() {
                continue;
            }
            let fresh: Vec<AddedModel> = models_of(&catalog, provider)
                .filter(|(id, _)| new.contains(id) && !old.contains(id))
                .map(|(id, name)| AddedModel {
                    provider: provider.to_string(),
                    id,
                    name,
                })
                .collect();
            if !fresh.is_empty() {
                sources.push(service);
                models.extend(fresh);
            }
        }
        (!models.is_empty()).then(|| LastAdded {
            at: now,
            source: sources.join("・"),
            models,
        })
    }

    fn save(&self, saved: &Saved) {
        let result = serde_json::to_vec(saved)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| write_atomic(&self.file, &bytes));
        if let Err(error) = result {
            tracing::warn!("cannot save the model update state: {error:#}");
        }
    }
}

/// `(id, name)` of a provider's models in a `Catalog`.
fn models_of<'a>(
    catalog: &'a Value,
    provider: &'a str,
) -> impl Iterator<Item = (String, String)> + 'a {
    catalog["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(move |model| model["provider"] == provider)
        .filter_map(|model| {
            let id = model["id"].as_str()?;
            let name = model["name"].as_str().unwrap_or(id);
            Some((id.to_string(), name.to_string()))
        })
}
