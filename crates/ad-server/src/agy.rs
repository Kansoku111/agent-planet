//! Antigravity's `agy` as the app offers it: whether the user has it, and the models of their plan.
//! Sessions run on the headless runners of the features that use them (`ad_claude::agy`).
//!
//! AGY is a choice the user makes per feature, never a fallback: nothing switches to it, and its
//! models are not in the catalog, so the ordinary tasks' own agent never runs on them (the
//! Antigravity terms forbid turning its harness into another agent loop's model).

use std::sync::{Arc, Mutex, PoisonError};

use ad_claude::agy::{self, AgyModel};
use serde_json::{Value, json};

use crate::claude::ClaudeOptions;
use crate::hub::Hub;

/// How a model is saved where a feature keeps its choice.
pub const PREFIX: &str = "agy:";

pub struct Agy {
    claude: ClaudeOptions,
    /// None until `agy models` answered; empty when there is no agy.
    models: Mutex<Option<Vec<AgyModel>>>,
}

impl Agy {
    pub fn new(claude: &ClaudeOptions) -> Arc<Agy> {
        Arc::new(Agy {
            claude: claude.clone(),
            models: Mutex::new(None),
        })
    }

    /// The models for the pickers (`agyModels`); empty hides AGY from them.
    pub fn models(&self) -> Vec<AgyModel> {
        let models = self.models.lock().unwrap_or_else(PoisonError::into_inner);
        models.clone().unwrap_or_default()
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

    /// The model's name in the views.
    pub fn name_of(&self, id: &str) -> String {
        let found = self.models().into_iter().find(|model| model.id == id);
        found.map_or_else(|| id.to_string(), |model| model.name)
    }

    /// Asks the user's agy for its models once, in the background, and tells the windows.
    pub fn start(self: &Arc<Self>, hub: Arc<Hub>) {
        let env = (self.claude.environment)();
        let Some(program) = (self.claude.find_agy)(&env) else {
            *self.models.lock().unwrap_or_else(PoisonError::into_inner) = Some(Vec::new());
            return;
        };
        let agy = self.clone();
        tokio::spawn(async move {
            let models = match agy::list_models(&program, env).await {
                Ok(models) => models,
                Err(error) => {
                    tracing::warn!("cannot list Antigravity's models: {error:#}");
                    Vec::new()
                }
            };
            *agy.models.lock().unwrap_or_else(PoisonError::into_inner) = Some(models);
            hub.broadcast("agyModels", json!({ "models": agy.view() }));
        });
    }
}
