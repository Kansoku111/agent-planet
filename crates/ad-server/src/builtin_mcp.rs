//! The built-in MCP servers (ad-builtin-mcp) in the app: which ones a task gets, following the
//! switches in Settings → General, the shared browser, and the local address where the app
//! serves MCP servers of its own.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use ad_builtin_mcp::chrome::SharedChrome;
use ad_builtin_mcp::{
    BuiltinRequest, CHROME, ChromeStart, HttpGrant, HttpHost, ServerSpec, ToolServer, ToolSwitches,
    Transport, builtin_servers,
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
        let prefix = format!("mcp__{CHROME}__");
        let mut offered = Vec::new();
        let mut advanced = BTreeMap::new();
        for tool in tools {
            let spec = tool.spec();
            let Some(name) = spec.name.strip_prefix(&prefix) else {
                offered.push(tool);
                continue;
            };
            let tool: Arc<dyn Tool> = Arc::new(NeedsBrowser {
                tool,
                browser: browser.clone(),
            });
            if BASIC_BROWSER_TOOLS.contains(&name) {
                offered.push(tool);
            } else {
                advanced.insert(name.to_owned(), tool);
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

    use ad_core::{ContentBlock, PermissionMode};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
                description: format!("Full description for {}", self.name),
                parameters: json!({ "type": "object", "properties": { "pageId": { "type": "integer" } } }),
            }
        }

        async fn execute(
            &self,
            _call_id: &str,
            arguments: Value,
            _context: &ToolContext,
            _cancel: CancellationToken,
            _on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
        ) -> ToolOutput {
            self.ran.store(true, Ordering::SeqCst);
            ToolOutput::text(json!({ "name": self.name, "arguments": arguments }).to_string())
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
                name: "mcp__chrome__navigate_page",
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

    #[tokio::test]
    async fn advanced_browser_actions_are_disclosed_and_run_without_changing_the_tool_list() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let temp = std::env::temp_dir();
        let browser = SharedChrome::new(listener.local_addr().unwrap().port(), temp.clone(), true)
            .with_program(temp.join(format!("no-browser-{}", uuid::Uuid::new_v4())));
        let turn = TurnBuiltins {
            notices: Vec::new(),
            browser: Some(Arc::new(browser)),
        };
        let ran = Arc::new(AtomicBool::new(false));
        let fake = |name| {
            Arc::new(Fake {
                name,
                ran: ran.clone(),
            }) as Arc<dyn Tool>
        };
        let tools = vec![
            fake("mcp__chrome__take_snapshot"),
            fake("mcp__chrome__get_network_request"),
            fake("mcp__chrome__emulate"),
            fake("mcp__other__inspect"),
        ];
        // With no app-owned browser, the user's own MCP tools pass through, even if named chrome.
        let untouched = TurnBuiltins::default().wrap(tools.clone());
        assert_eq!(untouched.len(), tools.len());
        for (before, after) in tools.iter().zip(&untouched) {
            assert!(Arc::ptr_eq(before, after));
        }
        let network = tools[1].spec();
        let tools = turn.wrap(tools);
        let before: Vec<_> = tools.iter().map(|tool| tool.spec()).collect();
        assert_eq!(
            before
                .iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<_>>(),
            [
                "mcp__chrome__take_snapshot",
                "mcp__other__inspect",
                ADVANCED_BROWSER
            ]
        );
        assert_eq!(
            before[2].parameters["properties"]["name"]["enum"],
            json!(["emulate", "get_network_request"])
        );
        assert!(!json!(before).to_string().contains(&network.description));

        let context = context();
        let call =
            |input| tools[2].execute("advanced", input, &context, CancellationToken::new(), None);
        // Nothing answers on the debugging port yet. Lookup must not even try to open Chrome.
        let lookup = call(json!({ "name": "get_network_request" })).await;
        let schema = ToolSpec {
            name: "get_network_request".into(),
            ..network
        };
        assert!(!lookup.is_error);
        assert_eq!(
            lookup.content,
            [ContentBlock::text(json!(schema).to_string())]
        );
        assert!(
            call(json!({ "name": "take_snapshot", "arguments": {} }))
                .await
                .is_error
        );
        assert!(
            call(json!({ "name": "get_network_request", "arguments": [] }))
                .await
                .is_error
        );
        assert!(!ran.load(Ordering::SeqCst));

        let args = json!({ "pageId": 7 });
        let answer = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert!(stream.read(&mut request).await.unwrap() > 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
        };
        let (output, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                call(json!({ "name": "get_network_request", "arguments": args })),
                answer
            )
        })
        .await
        .unwrap();
        assert!(!output.is_error);
        assert_eq!(
            output.content,
            [ContentBlock::text(
                json!({ "name": "mcp__chrome__get_network_request", "arguments": args })
                    .to_string()
            )]
        );
        assert!(ran.load(Ordering::SeqCst));
        assert_eq!(
            before,
            tools.iter().map(|tool| tool.spec()).collect::<Vec<_>>()
        );
    }
}
