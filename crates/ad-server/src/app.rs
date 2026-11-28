//! What every request handler can reach. Features add their managers here.

use tokio_util::sync::CancellationToken;

use crate::config::AppPaths;
use crate::hub::Hub;

pub struct App {
    pub paths: AppPaths,
    pub code_stamp: String,
    pub ui_build: String,
    /// The secret the window's URL carries.
    pub token: String,
    pub hub: Hub,
    /// Cancelled once: connections close and the server stops.
    pub shutdown: CancellationToken,
}

impl App {
    /// Whether an agent is working: the app must not exit or be replaced then.
    /// Nothing runs yet; agent integration must report running turns here.
    pub fn busy(&self) -> bool {
        false
    }
}
