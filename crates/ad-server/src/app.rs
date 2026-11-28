//! What every request handler can reach. Features add their managers here.

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::config::AppPaths;
use crate::hub::Hub;
use crate::setup::Setup;
use crate::tasks::Tasks;

pub struct App {
    pub paths: AppPaths,
    pub code_stamp: String,
    pub ui_build: String,
    /// The secret the window's URL carries.
    pub token: String,
    pub hub: Arc<Hub>,
    /// Models and their providers.
    pub setup: Arc<dyn Setup>,
    /// Ordinary tasks.
    pub tasks: Arc<Tasks>,
    /// Cancelled once: connections close and the server stops.
    pub shutdown: CancellationToken,
}

impl App {
    /// Whether an agent is working: the app must not exit or be replaced then.
    pub fn busy(&self) -> bool {
        self.tasks.busy()
    }
}
