//! Running the app (docs/spec/features.md 段 7): usage and costs, and the model lists.

pub mod models;
pub mod usage;

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::backend::Backend;
use crate::config::AppPaths;
use crate::hub::Hub;
use models::ModelUpdates;
use usage::Usage;

/// Where the services this part reaches are. Tests point everything at this PC.
pub struct OpsOptions {
    /// The origin of the Admin API; only Anthropic, or a server on this machine.
    pub anthropic_api: String,
}

impl Default for OpsOptions {
    fn default() -> Self {
        OpsOptions {
            anthropic_api: usage::claude_cost::ANTHROPIC_API.to_string(),
        }
    }
}

impl OpsOptions {
    /// No service at all: nothing listens on this port.
    pub fn offline() -> Self {
        OpsOptions {
            anthropic_api: "http://127.0.0.1:9".to_string(),
        }
    }
}

pub struct Ops {
    pub usage: Arc<Usage>,
    pub models: ModelUpdates,
}

impl Ops {
    pub fn open(
        paths: &AppPaths,
        options: OpsOptions,
        backend: &Arc<Backend>,
        hub: Arc<Hub>,
    ) -> anyhow::Result<Arc<Ops>> {
        let usage = Usage::open(
            &paths.home,
            &options.anthropic_api,
            backend.credentials.clone(),
            hub,
        )?;
        let models = ModelUpdates::open(&paths.home, backend.clone());
        Ok(Arc::new(Ops { usage, models }))
    }

    /// What runs whenever the server does. What reaches out on its own is started by the app
    /// itself (src/main.rs), so that no test does it.
    pub fn start(&self, closing: CancellationToken) {
        self.usage.start(closing);
    }

    /// After the tasks have stopped: what they used last is saved.
    pub fn shutdown(&self) {
        self.usage.flush();
    }
}
