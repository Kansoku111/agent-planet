//! Agent Planet Browser. One task owns one session; native and stdio use the same tools.
mod actions;
mod diagnostics;
mod events;
mod files;
mod input;
mod inspect;
mod launch;
mod page;
mod product;
mod state;
mod wire;

use ad_core::{CancellationToken, PermissionMode, ToolOutput, ToolSpec};
use anyhow::{Context, Result, bail, ensure};
use files::Files;
use page::Pages;
pub use product::*;
use serde_json::{Value, json};
pub use state::Config;
use std::{path::Path, sync::LazyLock, time::Duration};
use tokio::{sync::Mutex, time::timeout};
use wire::Wire;

pub struct Definition {
    pub spec: ToolSpec,
    pub read_only: bool,
}
// Snapshot of chrome-devtools-mcp 1.10.1's tools/list with our options. See THIRD_PARTY_NOTICES.
pub static TOOLS: LazyLock<Vec<Definition>> = LazyLock::new(|| {
    let defs: Vec<Value> =
        serde_json::from_str(include_str!("tools.json")).expect("browser schema");
    defs.into_iter().map(definition).collect()
});

fn definition(mut item: Value) -> Definition {
    let mut description = item["description"].as_str().unwrap().to_owned();
    if matches!(item["name"].as_str(), Some("new_page" | "select_page")) {
        description.push_str(" Only if the user asks to leave a non-isolated tab open when the task ends, pass keepOpen: true.");
    }
    Definition {
        spec: ToolSpec {
            name: item["name"].as_str().unwrap().into(),
            description,
            parameters: item["inputSchema"].take(),
        },
        read_only: item["annotations"]["readOnlyHint"] == true,
    }
}

fn validate(schema: &Value, v: &Value, name: &str) -> Result<()> {
    match schema["type"].as_str() {
        Some("object") => {
            ensure!(v.is_object(), "{name}: expected object");
            for key in schema["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                ensure!(v.get(key).is_some(), "Missing {key}")
            }
            for (key, rule) in schema["properties"].as_object().into_iter().flatten() {
                if let Some(value) = v.get(key) {
                    validate(rule, value, key)?
                }
            }
        }
        Some("array") => {
            for item in v
                .as_array()
                .with_context(|| format!("{name}: expected array"))?
            {
                validate(&schema["items"], item, name)?
            }
        }
        Some("boolean") => ensure!(v.is_boolean(), "{name}: expected boolean"),
        Some("string") => ensure!(v.is_string(), "{name}: expected string"),
        Some(kind @ ("number" | "integer")) => {
            let n = v
                .as_f64()
                .with_context(|| format!("{name}: expected number"))?;
            ensure!(
                kind != "integer" || n.fract() == 0.0,
                "{name}: expected integer"
            );
            ensure!(
                schema["minimum"].as_f64().is_none_or(|min| n >= min)
                    && schema["maximum"].as_f64().is_none_or(|max| n <= max)
                    && schema["exclusiveMinimum"]
                        .as_f64()
                        .is_none_or(|min| n > min),
                "Invalid {name}"
            );
        }
        _ => {}
    }
    ensure!(
        schema["enum"]
            .as_array()
            .is_none_or(|options| options.contains(v)),
        "Invalid {name}"
    );
    Ok(())
}
fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().with_context(|| format!("Missing {key}"))
}
fn flag(v: &Value, key: &str) -> bool {
    v[key] == true
}
fn text(s: impl Into<String>) -> ToolOutput {
    ToolOutput::text(s)
}

#[derive(Default)]
struct Connection {
    wire: Option<Wire>,
    launch: Option<tokio::task::JoinHandle<Result<Wire>>>,
    pages: Pages,
    interrupted: bool,
}

pub struct Browser {
    pub config: Config,
    inner: Mutex<Connection>,
}
impl Browser {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            inner: Mutex::default(),
        }
    }
    pub async fn call(
        &self,
        name: &str,
        args: Value,
        cwd: &Path,
        mode: PermissionMode,
        cancel: CancellationToken,
    ) -> ToolOutput {
        let limit = args["timeout"]
            .as_u64()
            .filter(|&n| n > 0)
            .unwrap_or(60000)
            .min(600000);
        let run = async {
            let spec = &TOOLS
                .iter()
                .find(|d| d.spec.name == name)
                .context("Unknown browser tool")?
                .spec;
            validate(&spec.parameters, &args, name)?;
            let files = Files { cwd, mode };
            // Check destinations before script execution, a navigation or a recording can have side effects.
            for key in [
                "filePath",
                "outputDirPath",
                "requestFilePath",
                "responseFilePath",
            ] {
                if let Some(s) = args[key].as_str() {
                    files.path(s, true)?;
                }
            }
            let mut connection = self.inner.lock().await;
            let Connection {
                wire,
                pages,
                interrupted,
                launch,
            } = &mut *connection;
            if *interrupted || wire.as_ref().is_none_or(Wire::closed) {
                *wire = None;
                let task = launch.get_or_insert_with(|| {
                    let config = self.config.clone();
                    tokio::spawn(async move {
                        timeout(Duration::from_secs(30), config.connect()).await?
                    })
                });
                let result = task.await;
                *launch = None;
                let next = wire.insert(result??);
                *interrupted = true;
                pages.reconnect(next).await?;
            }
            // A dropped future must not leave a running capture or a stale element usable.
            *interrupted = !matches!(
                name,
                "wait_for" | "list_pages" | "take_snapshot" | "take_screenshot"
            );
            let result = pages.run(wire.as_ref().unwrap(), name, &args, &files).await;
            *interrupted = false;
            result
        };
        tokio::select! {biased;
            _=cancel.cancelled()=>ToolOutput::error("中断しました。操作は再送していません。"),
            result=timeout(Duration::from_millis(limit),run)=>match result {
                Ok(Ok(out))=>out,
                Ok(Err(e))=>ToolOutput::error(format!("{name}: {e:#}")),
                Err(_)=>ToolOutput::error(format!("{name} timed out after {limit} ms. Check the page before retrying.")),
            }
        }
    }
    pub async fn close(&self) {
        let mut conn = self.inner.lock().await;
        let Connection {
            wire,
            pages,
            launch,
            ..
        } = &mut *conn;
        // If cancellation raced launch, only the positively identified startup tab is ours.
        if let Some(task) = launch.take()
            && let Ok(Ok(started)) = task.await
            && let Some(id) = &started.startup
        {
            let _ = timeout(
                Duration::from_secs(2),
                started.root("Target.closeTarget", json!({"targetId":id})),
            )
            .await;
        }
        if let Some(wire) = wire.take() {
            let _ = timeout(Duration::from_secs(3), pages.close(&wire)).await;
        }
        *conn = Connection::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn invalid_arguments_and_cancelled_calls_do_not_start_a_browser() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let profile = home.join("unused");
        let b = Browser::new(Config {
            product: Product {
                program: home.join("missing"),
                kind: "chrome".into(),
            },
            state: home.join("state"),
            profile: profile.clone(),
            headless: false,
        });
        let cancel = CancellationToken::new();
        assert!(
            b.call(
                "fill_form",
                json!({"pageId":1,"elements":[{"uid":"x"}]}),
                home,
                PermissionMode::ReadOnly,
                cancel.clone()
            )
            .await
            .is_error
        );
        cancel.cancel();
        assert!(
            b.call(
                "list_pages",
                json!({}),
                home,
                PermissionMode::ReadOnly,
                cancel
            )
            .await
            .is_error
        );
        assert!(!profile.exists());
        assert_eq!(TOOLS.len(), 30);
    }
}
