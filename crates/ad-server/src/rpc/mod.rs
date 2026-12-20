//! The request table behind the WebSocket. A frame `{ id, type, ...params }` calls the handler
//! registered for `type`; its result or error goes back as `{ id, ok, result | error }`
//! (web/src/rpc-client.ts).
//!
//! To add a feature: write a module with `pub fn register(router: &mut Router)`, call it from
//! [`router`].

mod accounts;
mod agy;
mod codex;
mod files;
mod history;
mod models;
mod presets;
mod remote;
mod settings;
mod side_chat;
mod skills;
mod state;
mod subagents;
mod system;
mod teams;
mod terminals;
mod threads;
mod updates;
mod usage;

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::bail;
use futures::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::app::App;
use crate::hub::Client;

// A message the app sends on its own passes the same checks as one from a window.
pub(crate) use accounts::refresh_local;
pub(crate) use agy::continue_with as continue_agy;
pub(crate) use codex::continue_with as continue_codex;
pub(crate) use terminals::continue_with as continue_terminal;

#[derive(Clone)]
pub struct Ctx {
    pub app: Arc<App>,
    /// The window that asked, for frames only it should get (terminal output).
    pub client: Client,
    /// For what must reach that window after the reply.
    pub after_reply: AfterReply,
}

type Work = Box<dyn FnOnce() + Send>;

/// Work to run once the request's reply is queued for its window.
#[derive(Clone, Default)]
pub struct AfterReply(Arc<Mutex<Vec<Work>>>);

impl AfterReply {
    pub fn add(&self, work: impl FnOnce() + Send + 'static) {
        let mut waiting = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        waiting.push(Box::new(work));
    }

    pub fn run(&self) {
        let waiting = std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
        for work in waiting {
            work();
        }
    }
}

/// Only an explicit model selection takes the preset. Restoring the last choice or
/// continuing a task must keep any level the user chose afterwards.
fn custom_effort(app: &App, value: Option<&str>) -> Option<String> {
    let settings = app.backend.settings.get();
    let level = &settings.custom_model(value?)?.orchestrator_effort;
    (!level.is_empty()).then(|| level.clone())
}

/// `Err`'s message is shown to the user.
pub type Reply = anyhow::Result<Value>;

type Handler = Box<dyn Fn(Ctx, Value) -> BoxFuture<'static, Reply> + Send + Sync>;

#[derive(Default)]
pub struct Router {
    handlers: HashMap<&'static str, Handler>,
}

impl Router {
    /// Registers one method. A handler runs up to its first `.await` before the next frame of the
    /// same window is read, so work done before it keeps the order the window sent it in.
    pub fn add<F, Fut>(&mut self, method: &'static str, handler: F)
    where
        F: Fn(Ctx, Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Reply> + Send + 'static,
    {
        let previous = self.handlers.insert(
            method,
            Box::new(move |ctx, params| Box::pin(handler(ctx, params))),
        );
        assert!(previous.is_none(), "{method} is registered twice");
    }

    pub fn call(&self, method: &str, ctx: Ctx, params: Value) -> BoxFuture<'static, Reply> {
        match self.handlers.get(method) {
            Some(handler) => handler(ctx, params),
            // The UI recognizes this prefix and says the running server is older than the window.
            None => {
                let method = method.to_string();
                Box::pin(async move { bail!("unknown request: {method}") })
            }
        }
    }

    pub fn has(&self, method: &str) -> bool {
        self.handlers.contains_key(method)
    }

    pub fn methods(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.handlers.keys().copied()
    }
}

/// A request's parameters (the frame without `id` and `type`) as a typed struct.
pub fn parse<T: DeserializeOwned>(params: Value) -> anyhow::Result<T> {
    serde_json::from_value(params)
        .map_err(|error| anyhow::anyhow!("リクエストの内容が不正です: {error}"))
}

pub fn router() -> Router {
    let mut router = Router::default();
    accounts::register(&mut router);
    agy::register(&mut router);
    codex::register(&mut router);
    files::register(&mut router);
    history::register(&mut router);
    models::register(&mut router);
    presets::register(&mut router);
    updates::register(&mut router);
    remote::register(&mut router);
    settings::register(&mut router);
    skills::register(&mut router);
    state::register(&mut router);
    subagents::register(&mut router);
    side_chat::register(&mut router);
    system::register(&mut router);
    teams::register(&mut router);
    terminals::register(&mut router);
    threads::register(&mut router);
    usage::register(&mut router);
    router
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashSet};
    use std::path::Path;

    /// Every `"area.method"` string in the UI's sources must have a handler, so that no button
    /// reaches "unknown request".
    #[test]
    fn every_method_the_ui_names_is_registered() {
        let registered: HashSet<&str> = super::router().methods().collect();
        let areas: HashSet<&str> = registered
            .iter()
            .filter_map(|method| method.split('.').next())
            .collect();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/src");
        let mut named = BTreeSet::new();
        scan(&source, &areas, &mut named);
        assert!(
            named.len() > 100,
            "the scan found only {} methods",
            named.len()
        );
        let missing: Vec<_> = named
            .iter()
            .filter(|method| !registered.contains(method.as_str()))
            .collect();
        assert!(
            missing.is_empty(),
            "the UI calls methods without a handler: {missing:?}"
        );
    }

    fn scan(dir: &Path, areas: &HashSet<&str>, named: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                scan(&path, areas, named);
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            // Each quote may open a literal; a name is letters and dots up to the same quote.
            for (at, quote) in text.char_indices().filter(|(_, c)| matches!(c, '\'' | '"')) {
                let rest = &text[at + 1..];
                let end = rest
                    .find(|c: char| !(c.is_ascii_alphabetic() || c == '.'))
                    .unwrap_or(rest.len());
                let (word, after) = rest.split_at(end);
                let parts: Vec<_> = word.split('.').collect();
                if after.starts_with(quote)
                    && parts.len() > 1
                    && parts.iter().all(|part| !part.is_empty())
                    && areas.contains(parts[0])
                {
                    named.insert(word.to_string());
                }
            }
        }
    }
}
