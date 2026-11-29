//! Usage and costs (設定 → 使用量): the sums of what this app used, what the Claude
//! organization was billed, and the Claude subscription's limit windows. The ChatGPT
//! allowance is read by GP (src/gp.rs).

pub mod claude_cost;
pub mod history;
pub mod limits;

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ad_config::CredentialFile;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::hub::Hub;
use claude_cost::ClaudeCost;
use history::History;
pub use history::Response;
use limits::ClaudeLimits;

/// Responses that arrive close together are saved and shown once.
const SAVE_AFTER: Duration = Duration::from_secs(1);
/// Billed costs show up in the Admin API a few minutes after the requests.
const COST_AFTER_USE: Duration = Duration::from_secs(6 * 60);
/// At startup the costs read this recently are shown as they are.
const COST_AT_STARTUP: Duration = Duration::from_secs(30 * 60);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct Usage {
    hub: Arc<Hub>,
    history: Mutex<History>,
    pub cost: ClaudeCost,
    limits: Mutex<ClaudeLimits>,
    /// The sums changed.
    changed: Notify,
    /// Claude's API was used, so the bill will grow.
    billed: Notify,
    /// Orders the frames, so that an older state never arrives after a newer one.
    publishing: Mutex<()>,
    /// A damaged history was moved aside at startup.
    pub notice: Option<String>,
}

impl Usage {
    pub fn open(
        home: &Path,
        anthropic_api: &str,
        credentials: Arc<CredentialFile>,
        hub: Arc<Hub>,
    ) -> anyhow::Result<Arc<Usage>> {
        let (history, notice) = History::open(home);
        Ok(Arc::new(Usage {
            hub,
            history: Mutex::new(history),
            cost: ClaudeCost::open(home, anthropic_api, credentials)?,
            limits: Mutex::new(ClaudeLimits::open(home)),
            changed: Notify::new(),
            billed: Notify::new(),
            publishing: Mutex::default(),
            notice,
        }))
    }

    /// Counts one response. Cheap: saving and telling the windows happen later.
    pub fn record(&self, response: &Response) {
        lock(&self.history).record(response);
        self.changed.notify_one();
        if response.provider == "anthropic" {
            self.billed.notify_one();
        }
    }

    /// Takes over the old app's `usage-history.json`; see [`History::import_old`].
    pub fn import_old(&self, label: &str, old: &Value) -> anyhow::Result<usize> {
        let days = lock(&self.history).import_old(label, old)?;
        self.changed.notify_one();
        Ok(days)
    }

    /// `UsageState` in web/src/types.ts.
    pub fn state(&self) -> Value {
        json!({
            "local": lock(&self.history).summary(ad_core::now_ms()),
            "claude": self.cost.state(),
        })
    }

    /// Tells every window the current totals.
    pub fn publish(&self) {
        let _order = lock(&self.publishing);
        let usage = self.state();
        self.hub.broadcast("usage", json!({ "usage": usage }));
    }

    /// Reads the Claude costs unless they are younger than `max_age`.
    pub async fn refresh_cost(&self, max_age: Option<Duration>) {
        if self.cost.refresh(max_age).await {
            self.publish();
        }
    }

    /// The `claudeLimits` of the hello frame; null until Claude Code reported them.
    pub fn claude_limits(&self) -> Value {
        json!(lock(&self.limits).current())
    }

    /// For whoever runs Claude Code: the `rate_limit_info` of its `rate_limit_event`.
    pub fn claude_limits_reading(&self, info: &Value) {
        let _order = lock(&self.publishing);
        let reading = lock(&self.limits).reading(info);
        if let Some(reading) = reading {
            self.hub
                .broadcast("claudeLimits", json!({ "limits": reading }));
        }
    }

    /// Writes what is not saved yet.
    pub fn flush(&self) {
        lock(&self.history).save();
    }

    /// Saves and publishes the sums as they change, and reads the bill after Claude was used.
    pub(crate) fn start(self: &Arc<Self>, closing: CancellationToken) {
        let usage = self.clone();
        let stop = closing.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = usage.changed.notified() => {}
                    _ = stop.cancelled() => return,
                }
                tokio::select! {
                    _ = tokio::time::sleep(SAVE_AFTER) => {}
                    // The last flush saves what is left.
                    _ = stop.cancelled() => return,
                }
                let saving = usage.clone();
                let saved = tokio::task::spawn_blocking(move || saving.flush()).await;
                if let Err(error) = saved {
                    tracing::warn!("saving the usage history stopped: {error}");
                }
                usage.publish();
            }
        });
        let usage = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = usage.billed.notified() => {}
                    _ = closing.cancelled() => return,
                }
                // Each further use starts the wait again.
                loop {
                    tokio::select! {
                        _ = usage.billed.notified() => {}
                        _ = tokio::time::sleep(COST_AFTER_USE) => break,
                        _ = closing.cancelled() => return,
                    }
                }
                usage.refresh_cost(None).await;
            }
        });
    }

    /// What the app does with the costs once when it starts.
    pub async fn read_cost_at_startup(&self) {
        self.refresh_cost(Some(COST_AT_STARTUP)).await;
    }
}
