//! The built-in MCP servers (ad-builtin-mcp) in the app: which ones a task gets, following the
//! switches in Settings → General, the shared browser, and the local address where the app
//! serves MCP servers of its own.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use ad_browser::{Browser, Config, Definition, TOOLS};
use ad_builtin_mcp::{
    BuiltinRequest, CHROME, HttpGrant, HttpHost, ServerSpec, ToolServer, ToolSwitches, Transport,
    builtin_servers,
};
use ad_config::Settings;
use ad_core::{CancellationToken, Tool, ToolContext, ToolOutput, ToolSpec};
use ad_mcp::{McpServerConfig, McpTransport, normalize_server_name};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::backend::Backend;

pub struct BuiltinMcp {
    backend: Arc<Backend>,
    home: PathBuf,
    /// Where this server listens.
    base: String,
    program: OnceLock<PathBuf>,
    browsers: Mutex<BTreeMap<String, Arc<Browser>>>,
    /// MCP servers the app serves itself, at `/mcp/{id}` (src/http.rs).
    pub http: HttpHost,
}

/// The built-in servers of one turn.
#[derive(Default)]
pub struct TurnBuiltins {
    /// Tools the settings ask for that this turn does not get, and why.
    pub notices: Vec<String>,
    browser: Option<Arc<Browser>>,
}

const ADVANCED_BROWSER: &str = "mcp__chrome__advanced";
// Keep navigation, inspection and interaction visible so the model can check a UI without
// being told to use a browser. The remaining DevTools actions are still callable.
const BASIC_BROWSER_TOOLS: &[&str] = &[
    "click",
    "close_page",
    "drag",
    "evaluate_script",
    "fill",
    "fill_form",
    "handle_dialog",
    "hover",
    "list_pages",
    "navigate_page",
    "new_page",
    "press_key",
    "resize_page",
    "select_page",
    "take_screenshot",
    "take_snapshot",
    "type_text",
    "upload_file",
    "wait_for",
];

impl TurnBuiltins {
    /// Keeps Chrome lazy and sends only the advanced tools' names up front. Looking up a
    /// schema returns it in a tool result rather than changing the cacheable tool list.
    pub fn wrap(&self, tools: Vec<Arc<dyn Tool>>) -> Vec<Arc<dyn Tool>> {
        let Some(browser) = &self.browser else {
            return tools;
        };
        let mut offered = tools;
        let mut advanced = BTreeMap::new();
        for def in TOOLS.iter() {
            let tool: Arc<dyn Tool> = Arc::new(BrowserTool {
                def,
                browser: browser.clone(),
            });
            if BASIC_BROWSER_TOOLS.contains(&def.spec.name.as_str()) {
                offered.push(tool)
            } else {
                advanced.insert(def.spec.name.clone(), tool);
            }
        }
        if !advanced.is_empty() {
            offered.push(Arc::new(AdvancedBrowser(advanced)));
        }
        offered
    }
}

struct AdvancedBrowser(BTreeMap<String, Arc<dyn Tool>>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdvancedCall {
    name: String,
    arguments: Option<Map<String, Value>>,
}

#[async_trait]
impl Tool for AdvancedBrowser {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: ADVANCED_BROWSER.into(),
            description: "Look up or run advanced Chrome DevTools actions (console, network, CSS, emulation, Lighthouse, performance and memory). Omit arguments to see the selected action's description and argument schema. Pass arguments ({} if none) to run it. For ordinary browsing, use the dedicated navigation and interaction tools.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "enum": self.0.keys().collect::<Vec<_>>() },
                    "arguments": { "type": "object" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn mutates(&self) -> bool {
        // The agent schedules calls by tool, not by the selected action.
        self.0.values().any(|tool| tool.mutates())
    }

    async fn execute(
        &self,
        call_id: &str,
        arguments: Value,
        context: &ToolContext,
        cancel: CancellationToken,
        on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        let call: AdvancedCall = match serde_json::from_value(arguments) {
            Ok(call) => call,
            Err(error) => {
                return ToolOutput::error(format!("Invalid browser tool arguments: {error}"));
            }
        };
        let Some(tool) = self.0.get(&call.name) else {
            return ToolOutput::error(format!("Unknown advanced browser action: {:?}", call.name));
        };
        match call.arguments {
            Some(arguments) => {
                tool.execute(
                    call_id,
                    Value::Object(arguments),
                    context,
                    cancel,
                    on_update,
                )
                .await
            }
            None => {
                let mut spec = tool.spec();
                spec.name = call.name;
                ToolOutput::text(json!(spec).to_string())
            }
        }
    }
}

struct BrowserTool {
    def: &'static Definition,
    browser: Arc<Browser>,
}
#[async_trait]
impl Tool for BrowserTool {
    fn spec(&self) -> ToolSpec {
        let mut spec = self.def.spec.clone();
        spec.name = format!("mcp__{CHROME}__{}", spec.name);
        spec
    }
    fn mutates(&self) -> bool {
        !self.def.read_only
    }
    async fn execute(
        &self,
        _call_id: &str,
        args: Value,
        context: &ToolContext,
        cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        self.browser
            .call(
                &self.def.spec.name,
                args,
                &context.cwd,
                context.mode,
                cancel,
            )
            .await
    }
}

fn switches(settings: &Settings) -> ToolSwitches {
    ToolSwitches {
        browser: settings.browser_tool,
        browser_headless: settings.browser_headless,
        browser_kind: settings.browser_kind.as_str(),
        desktop: settings.desktop_tool,
        history: settings.history_tool,
    }
}

/// A server as ordinary tasks (ad-mcp) take it.
pub fn mcp_config(spec: ServerSpec) -> McpServerConfig {
    let transport = match spec.transport {
        Transport::Stdio { command, args, env } => McpTransport::Stdio {
            command,
            args,
            env,
            cwd: None,
        },
        Transport::Http { url, headers } => McpTransport::Http { url, headers },
    };
    let mut config = McpServerConfig::new(spec.name, transport);
    config.tool_timeout = spec.tool_timeout;
    config
}

impl BuiltinMcp {
    pub fn new(
        backend: Arc<Backend>,
        home: PathBuf,
        port: u16,
        shutdown: CancellationToken,
    ) -> Arc<Self> {
        Arc::new(BuiltinMcp {
            backend,
            home,
            base: format!("http://127.0.0.1:{port}"),
            program: OnceLock::new(),
            browsers: Mutex::default(),
            http: HttpHost::new(shutdown),
        })
    }

    /// Offers the built-in servers to tasks, run by `program`: this server's executable, which
    /// serves `mcp <name>`. Until this is called tasks get none, so a process that is not the
    /// server executable (a test) never starts itself.
    pub fn enable(&self, program: PathBuf) {
        let _ = self.program.set(program);
    }

    /// Serves `server` to one agent at the app's address, until `http.revoke(&grant.id)`.
    pub fn grant(
        &self,
        name: &str,
        server: Arc<dyn ToolServer>,
    ) -> anyhow::Result<(HttpGrant, ServerSpec)> {
        let grant = self.http.grant(server)?;
        let spec = grant.spec(name, &self.base);
        Ok((grant, spec))
    }

    /// The browser server alone, as entries of a headless Claude Code's `mcpServers` (a
    /// preset's worker whose start screen asked for the browser). Claude Code starts the
    /// browser itself.
    pub fn browser_for_claude(&self, workspace: &Path, read_only: bool) -> Map<String, Value> {
        let Some(program) = self.program.get() else {
            return Map::new();
        };
        let mut browser = switches(&self.backend.settings.get());
        browser.desktop = false;
        browser.history = false;
        let built = builtin_servers(&BuiltinRequest {
            program,
            home: &self.home,
            workspace,
            switches: browser,
            read_only,
        });
        built
            .servers
            .iter()
            .map(|spec| (spec.name.clone(), spec.claude_entry()))
            .collect()
    }

    /// The built-in servers of a Claude Code task, as entries of its `mcpServers`: only the
    /// desktop tool, as in the old app, which gave Claude Code neither the browser tool nor the
    /// history search. (Image generation is added by src/claude; the subagent bridge is not
    /// ported yet.)
    pub fn for_claude(&self, workspace: &Path) -> Map<String, Value> {
        let Some(program) = self.program.get() else {
            return Map::new();
        };
        let desktop = ToolSwitches {
            desktop: switches(&self.backend.settings.get()).desktop,
            ..ToolSwitches::default()
        };
        // Without the browser this writes and starts nothing: the manager may hold its lock.
        let built = builtin_servers(&BuiltinRequest {
            program,
            home: &self.home,
            workspace,
            switches: desktop,
            read_only: false,
        });
        built
            .servers
            .iter()
            .map(|spec| (spec.name.clone(), spec.claude_entry()))
            .collect()
    }

    /// Adds the built-in servers of a task in `workspace` to `servers`, the user's own. A name
    /// the user's list already uses is left to the user's server (two servers of one name
    /// would cost the task all its MCP tools). `browser_only`: of them the browser alone.
    pub async fn add_to(
        &self,
        workspace: &Path,
        servers: &mut Vec<McpServerConfig>,
        browser_only: bool,
        task: &str,
    ) -> TurnBuiltins {
        let mut turn = TurnBuiltins::default();
        let Some(program) = self.program.get().cloned() else {
            return turn;
        };
        let mut switches = switches(&self.backend.settings.get());
        if browser_only {
            switches.desktop = false;
            switches.history = false;
        }
        let browser = switches.browser;
        switches.browser = false;
        let built = builtin_servers(&BuiltinRequest {
            program: &program,
            home: &self.home,
            workspace,
            switches,
            read_only: false,
        });
        let taken: Vec<String> = servers
            .iter()
            .filter_map(|server| normalize_server_name(&server.name).ok())
            .collect();
        for spec in built.servers {
            if taken.contains(&spec.name) {
                turn.notices.push(conflict(&spec.name));
            } else {
                servers.push(mcp_config(spec))
            }
        }
        if browser {
            if taken.iter().any(|n| n == CHROME) {
                turn.notices.push(conflict(CHROME));
            } else {
                match Config::new(&self.home, switches.browser_kind, switches.browser_headless) {
                    Ok(config) => turn.browser = Some(self.session(task, config).await),
                    Err(error) => turn
                        .notices
                        .push(format!("ブラウザー操作を使えません: {error:#}")),
                }
            }
        }
        turn
    }
    async fn session(&self, task: &str, config: Config) -> Arc<Browser> {
        let session = Arc::new(Browser::new(config));
        let previous = {
            let mut sessions = self.browsers.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = sessions.get(task).filter(|b| b.config == session.config) {
                return existing.clone();
            }
            sessions.insert(task.into(), session.clone())
        };
        if let Some(previous) = previous {
            previous.close().await;
        }
        session
    }
    pub async fn close_browser(&self, id: &str) {
        let session = self
            .browsers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
        if let Some(session) = session {
            session.close().await;
        }
    }
    pub async fn close_browsers(&self) {
        let sessions =
            std::mem::take(&mut *self.browsers.lock().unwrap_or_else(PoisonError::into_inner));
        futures::future::join_all(sessions.values().map(|b| b.close())).await;
    }
}
fn conflict(name: &str) -> String {
    format!("mcp.json に {name} があるので、同じ名前の組み込みの MCP サーバーは使いません。")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ad_core::PermissionMode;
    #[tokio::test]
    async fn native_browser_schema_is_lazy_and_stable() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let config = Config {
            state: home.join("unused"),
            profile: home.join("profile"),
            headless: true,
            product: ad_browser::Product {
                kind: "brave".into(),
                program: home.join("missing"),
            },
        };
        let turn = TurnBuiltins {
            notices: vec![],
            browser: Some(Arc::new(Browser::new(config))),
        };
        assert!(TurnBuiltins::default().wrap(vec![]).is_empty());
        let tools = turn.wrap(vec![]);
        let specs = || tools.iter().map(|t| t.spec()).collect::<Vec<_>>();
        let before = specs();
        assert_eq!(before.len(), 20);
        let advanced = tools.last().unwrap();
        assert_eq!(advanced.spec().name, ADVANCED_BROWSER);
        assert_eq!(
            advanced.spec().parameters["properties"]["name"]["enum"]
                .as_array()
                .unwrap()
                .len(),
            11
        );
        let context = ToolContext {
            cwd: home.clone(),
            mode: PermissionMode::ReadOnly,
            runner: Arc::new(ad_sandbox::SandboxRunner::new(
                ad_sandbox::SandboxOptions::new(home.clone()),
            )),
        };
        let run = |v| advanced.execute("call", v, &context, CancellationToken::new(), None);
        assert!(!run(json!({"name":"get_network_request"})).await.is_error);
        assert!(run(json!({"name":"list_pages"})).await.is_error);
        assert!(
            run(json!({"name":"get_network_request","arguments":{}}))
                .await
                .is_error
        );
        assert_eq!(before, specs());
        assert!(!home.join("profile").exists());
    }
}
