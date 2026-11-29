//! Running the app (docs/spec/features.md 段 7): usage and costs, the model lists, and phones.

pub mod models;
pub mod remote;
pub mod usage;

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::backend::Backend;
use crate::config::AppPaths;
use crate::hub::Hub;
use models::ModelUpdates;
use remote::{RemoteAccess, RemoteOptions};
use usage::Usage;

/// Child programs run without a console window of their own (windows-sys is not needed for one
/// flag).
#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Where the services this part reaches are. Tests point everything at this PC.
pub struct OpsOptions {
    /// The origin of the Admin API; only Anthropic, or a server on this machine.
    pub anthropic_api: String,
    pub remote: RemoteOptions,
}

impl Default for OpsOptions {
    fn default() -> Self {
        OpsOptions {
            anthropic_api: usage::claude_cost::ANTHROPIC_API.to_string(),
            remote: RemoteOptions::system(remote::DEFAULT_PORT),
        }
    }
}

impl OpsOptions {
    /// No service at all: nothing listens on this port.
    pub fn offline() -> Self {
        OpsOptions {
            anthropic_api: "http://127.0.0.1:9".to_string(),
            remote: RemoteOptions::offline(),
        }
    }
}

pub struct Ops {
    pub usage: Arc<Usage>,
    pub models: ModelUpdates,
    pub remote: Arc<RemoteAccess>,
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
            hub.clone(),
        )?;
        let models = ModelUpdates::open(&paths.home, backend.clone());
        let remote = RemoteAccess::open(&paths.home, options.remote, hub);
        Ok(Arc::new(Ops {
            usage,
            models,
            remote,
        }))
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
