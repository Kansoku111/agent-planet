//! The built-in MCP servers (ad-builtin-mcp) in the app: which ones a task gets, following the
//! switches in Settings → General, the shared browser, and the local address where the app
//! serves MCP servers of its own.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use ad_builtin_mcp::chrome::SharedChrome;
use ad_builtin_mcp::{
    BrowserBackend, BuiltinRequest, CHROME, ChromeStart, HttpGrant, HttpHost, ServerSpec,
    ToolServer, ToolSwitches, Transport, builtin_servers,
};
use ad_config::Settings;
use ad_config::settings::BrowserBackend as ChosenBrowser;
use ad_core::{CancellationToken, Tool, ToolContext, ToolOutput, ToolSpec};
use ad_mcp::{McpServerConfig, McpTransport, normalize_server_name};
use async_trait::async_trait;
use serde_json::{Map, Value};

use crate::backend::Backend;

pub struct BuiltinMcp {
    backend: Arc<Backend>,
    home: PathBuf,
    /// Where this server listens.
    base: String,
    program: OnceLock<PathBuf>,
    /// Shared by the turns, so that tasks calling the browser together start it once.
    browser: Mutex<Option<Arc<SharedChrome>>>,
    /// MCP servers the app serves itself, at `/mcp/{id}` (src/http.rs).
    pub http: HttpHost,
}

/// The built-in servers of one turn.
#[derive(Default)]
pub struct TurnBuiltins {
    /// Tools the settings ask for that this turn does not get, and why.
    pub notices: Vec<String>,
    browser: Option<Arc<SharedChrome>>,
}

impl TurnBuiltins {
    /// Makes the browser's tools start the shared browser before they run.
    pub fn wrap(&self, tools: Vec<Arc<dyn Tool>>) -> Vec<Arc<dyn Tool>> {
        let Some(browser) = &self.browser else {
            return tools;
        };
        let prefix = format!("mcp__{CHROME}__");
        tools
            .into_iter()
            .map(|tool| {
                if tool.spec().name.starts_with(&prefix) {
                    Arc::new(NeedsBrowser {
                        tool,
                        browser: browser.clone(),
                    }) as Arc<dyn Tool>
                } else {
                    tool
                }
            })
            .collect()
    }
}

struct NeedsBrowser {
    tool: Arc<dyn Tool>,
    browser: Arc<SharedChrome>,
}

#[async_trait]
impl Tool for NeedsBrowser {
    fn spec(&self) -> ToolSpec {
        self.tool.spec()
    }

    fn mutates(&self) -> bool {
        self.tool.mutates()
    }

    async fn execute(
        &self,
        call_id: &str,
        arguments: Value,
        context: &ToolContext,
        cancel: CancellationToken,
        on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        let started = tokio::select! {
            started = self.browser.ensure() => started,
            _ = cancel.cancelled() => return ToolOutput::error("中断しました"),
        };
        if let Err(error) = started {
            return ToolOutput::error(format!("ブラウザーを起動できませんでした: {error:#}"));
        }
        self.tool
            .execute(call_id, arguments, context, cancel, on_update)
            .await
    }
}

fn switches(settings: &Settings) -> ToolSwitches {
    ToolSwitches {
        browser: settings.browser_tool,
        browser_backend: match settings.browser_backend {
            ChosenBrowser::Chrome => BrowserBackend::ChromeDevTools,
            ChosenBrowser::BrowserUse => BrowserBackend::BrowserUse,
        },
        browser_headless: settings.browser_headless,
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
            browser: Mutex::default(),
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
    pub fn browser_for_claude(&self, workspace: &Path) -> Map<String, Value> {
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
            chrome_start: ChromeStart::ByServer,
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
            chrome_start: ChromeStart::ByServer,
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
        let home = self.home.clone();
        let workspace = workspace.to_path_buf();
        // It may write the browser's port file.
        let built = tokio::task::spawn_blocking(move || {
            builtin_servers(&BuiltinRequest {
                program: &program,
                home: &home,
                workspace: &workspace,
                switches,
                chrome_start: ChromeStart::ByHost,
            })
        })
        .await;
        let built = match built {
            Ok(built) => built,
            Err(error) => {
                turn.notices.push(format!(
                    "組み込みの MCP サーバーを準備できませんでした: {error}"
                ));
                return turn;
            }
        };
        turn.notices = built.notices;
        let taken: Vec<String> = servers
            .iter()
            .filter_map(|server| normalize_server_name(&server.name).ok())
            .collect();
        for spec in built.servers {
            if taken.contains(&spec.name) {
                turn.notices.push(format!(
                    "mcp.json に {} があるので、同じ名前の組み込みの MCP サーバーは使いません。",
                    spec.name
                ));
                continue;
            }
            if spec.name == CHROME {
                turn.browser = built.chrome.clone().map(|browser| self.shared(browser));
            }
            servers.push(mcp_config(spec));
        }
        turn
    }

    fn shared(&self, wanted: Arc<SharedChrome>) -> Arc<SharedChrome> {
        let mut browser = self.browser.lock().unwrap_or_else(PoisonError::into_inner);
        match &*browser {
            Some(current)
                if current.port() == wanted.port() && current.headless() == wanted.headless() =>
            {
                current.clone()
            }
            _ => {
                *browser = Some(wanted.clone());
                wanted
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use ad_core::PermissionMode;

    use super::*;

    struct Fake {
        name: &'static str,
        ran: Arc<AtomicBool>,
    }

    #[async_trait]
    impl Tool for Fake {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: String::new(),
                parameters: serde_json::json!({ "type": "object" }),
            }
        }

        async fn execute(
            &self,
            _call_id: &str,
            _arguments: Value,
            _context: &ToolContext,
            _cancel: CancellationToken,
            _on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
        ) -> ToolOutput {
            self.ran.store(true, Ordering::SeqCst);
            ToolOutput::text("ran")
        }
    }

    fn context() -> ToolContext {
        let folder = std::env::temp_dir();
        ToolContext {
            cwd: folder.clone(),
            mode: PermissionMode::ReadOnly,
            runner: Arc::new(ad_sandbox::SandboxRunner::new(
                ad_sandbox::SandboxOptions::new(folder.join("ad-builtin-mcp-test")),
            )),
        }
    }

    #[tokio::test]
    async fn only_browser_tools_wait_for_the_browser() {
        // Nothing listens on the port and the program does not exist: starting it fails.
        let port = {
            let free = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            free.local_addr().unwrap().port()
        };
        let profile = std::env::temp_dir().join(format!("ad-browser-wrap-{}", std::process::id()));
        let browser = SharedChrome::new(port, profile.clone(), true)
            .with_program(profile.join("no-such-browser"));
        let turn = TurnBuiltins {
            notices: Vec::new(),
            browser: Some(Arc::new(browser)),
        };
        let ran = [(); 2].map(|_| Arc::new(AtomicBool::new(false)));
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(Fake {
                name: "mcp__chrome__navigate",
                ran: ran[0].clone(),
            }),
            Arc::new(Fake {
                name: "mcp__files__read",
                ran: ran[1].clone(),
            }),
        ];
        let tools = turn.wrap(tools);
        let mut outputs = Vec::new();
        for tool in &tools {
            let output = tool
                .execute("1", Value::Null, &context(), CancellationToken::new(), None)
                .await;
            outputs.push(output);
        }
        assert!(outputs[0].is_error);
        assert!(!ran[0].load(Ordering::SeqCst));
        assert!(!outputs[1].is_error);
        assert!(ran[1].load(Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(profile);
    }
}
