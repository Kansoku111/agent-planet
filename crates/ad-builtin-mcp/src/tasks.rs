//! Which built-in servers a task gets (the old mcp-servers.js), following the switches in
//! Settings → General. GP and CL tasks and team children use the same list; each hands
//! the [`ServerSpec`]s to its agent in that agent's form.
//!
//! The team and subagent tools are not here: they need the app's state, so the app serves
//! them over HTTP ([`crate::HttpHost`]). Image generation joins this list once GP can run
//! Codex.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;

use crate::chrome::{self, SharedChrome};
use crate::spec::{ServerSpec, Transport};

pub const CHROME: &str = "chrome";
pub const DESKTOP: &str = "desktop";
pub const HISTORY: &str = "history";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BrowserBackend {
    #[default]
    ChromeDevTools,
    /// Not ported; choosing it gives no browser rather than another backend.
    BrowserUse,
}

/// The switches of Settings → General.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToolSwitches {
    pub browser: bool,
    pub browser_backend: BrowserBackend,
    pub browser_headless: bool,
    pub desktop: bool,
    pub history: bool,
}

/// Who starts the shared Chrome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChromeStart {
    /// The app: [`Builtins::chrome`] must be ensured before each browser tool call. For
    /// agents inside the app (ad-mcp ends a server's whole process tree, which would
    /// take a browser the server started with it).
    ByHost,
    /// `ad-server mcp chrome`, for an agent that starts the server itself.
    ByServer,
}

pub struct BuiltinRequest<'a> {
    /// The program that serves `mcp <name>` (the server executable).
    pub program: &'a Path,
    /// The data folder.
    pub home: &'a Path,
    /// The task's folder.
    pub workspace: &'a Path,
    pub switches: ToolSwitches,
    pub chrome_start: ChromeStart,
}

#[derive(Default)]
pub struct Builtins {
    pub servers: Vec<ServerSpec>,
    /// Wanted tools that cannot be offered, and why (in Japanese, for the user).
    pub notices: Vec<String>,
    /// With [`ChromeStart::ByHost`]: the browser to ensure before each call.
    pub chrome: Option<Arc<SharedChrome>>,
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn own_server(program: &Path, name: &str, args: Vec<String>) -> ServerSpec {
    let mut all = vec!["mcp".to_string(), name.to_string()];
    all.extend(args);
    ServerSpec::new(
        name,
        Transport::Stdio {
            command: text(program),
            args: all,
            env: Default::default(),
        },
    )
}

/// The outside programs the browser tool needs.
pub(crate) fn browser_programs() -> anyhow::Result<(PathBuf, PathBuf)> {
    let script = chrome::find_devtools_mcp().context(
        "chrome-devtools-mcp が見つかりません。Agent Desk Pi のフォルダーで npm install を実行してください",
    )?;
    let node = crate::external::node().context("Node.js が見つかりません")?;
    Ok((node, script))
}

fn browser(
    request: &BuiltinRequest<'_>,
    builtins: &mut Builtins,
    programs: anyhow::Result<(PathBuf, PathBuf)>,
) -> anyhow::Result<()> {
    if request.switches.browser_backend == BrowserBackend::BrowserUse {
        anyhow::bail!(
            "Browser Use はまだ移していません。設定 → 一般 で Chrome DevTools を選んでください"
        );
    }
    let (node, script) = programs?;
    let state = chrome::state_file(request.home);
    let profile = chrome::profile_dir(request.home);
    let spec = match request.chrome_start {
        ChromeStart::ByHost => {
            let port = chrome::debug_port(&state)?;
            builtins.chrome = Some(Arc::new(SharedChrome::new(
                port,
                profile,
                request.switches.browser_headless,
            )));
            ServerSpec::new(
                CHROME,
                Transport::Stdio {
                    command: text(&node),
                    args: chrome::devtools_args(&script, port, Some(request.workspace)),
                    env: chrome::devtools_env(),
                },
            )
        }
        ChromeStart::ByServer => {
            let mut args = vec![
                "--state".into(),
                text(&state),
                "--profile".into(),
                text(&profile),
                "--workspace".into(),
                text(request.workspace),
            ];
            if request.switches.browser_headless {
                args.push("--headless".into());
            }
            own_server(request.program, CHROME, args)
        }
    };
    builtins.servers.push(spec);
    Ok(())
}

fn servers(
    request: &BuiltinRequest<'_>,
    programs: impl FnOnce() -> anyhow::Result<(PathBuf, PathBuf)>,
) -> Builtins {
    let mut builtins = Builtins::default();
    let switches = request.switches;
    if switches.browser
        && let Err(error) = browser(request, &mut builtins, programs())
    {
        builtins
            .notices
            .push(format!("ブラウザー操作を使えません: {error:#}"));
    }
    // Windows only; elsewhere the switch has no effect, as in the old app.
    if switches.desktop && cfg!(windows) {
        let args = vec!["--home".into(), text(request.home)];
        builtins
            .servers
            .push(own_server(request.program, DESKTOP, args));
    }
    if switches.history {
        let args = vec![
            "--home".into(),
            text(request.home),
            "--workspace".into(),
            text(request.workspace),
        ];
        builtins
            .servers
            .push(own_server(request.program, HISTORY, args));
    }
    builtins
}

/// The built-in servers of one task. May write the browser's port file; call it off the
/// async threads.
pub fn builtin_servers(request: &BuiltinRequest<'_>) -> Builtins {
    servers(request, browser_programs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request<'a>(
        home: &'a Path,
        switches: ToolSwitches,
        start: ChromeStart,
    ) -> BuiltinRequest<'a> {
        BuiltinRequest {
            program: Path::new("ad-server"),
            home,
            workspace: Path::new("project"),
            switches,
            chrome_start: start,
        }
    }

    fn found() -> anyhow::Result<(PathBuf, PathBuf)> {
        Ok((PathBuf::from("node"), PathBuf::from("cdm.js")))
    }

    fn temp(name: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!("ad-builtins-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        home
    }

    fn args(spec: &ServerSpec) -> &[String] {
        match &spec.transport {
            Transport::Stdio { args, .. } => args,
            Transport::Http { .. } => panic!("not stdio"),
        }
    }

    #[test]
    fn everything_off_gives_nothing() {
        let home = Path::new("unused");
        let all_off = ToolSwitches::default();
        let result = servers(&request(home, all_off, ChromeStart::ByHost), found);
        assert!(result.servers.is_empty() && result.notices.is_empty() && result.chrome.is_none());
    }

    #[test]
    fn each_switch_adds_its_server() {
        let home = temp("switches");
        let switches = ToolSwitches {
            browser: true,
            browser_headless: true,
            desktop: true,
            history: true,
            ..ToolSwitches::default()
        };
        let result = servers(&request(&home, switches, ChromeStart::ByHost), found);
        let names: Vec<&str> = result.servers.iter().map(|s| s.name.as_str()).collect();
        let expected: &[&str] = if cfg!(windows) {
            &["chrome", "desktop", "history"]
        } else {
            &["chrome", "history"]
        };
        assert_eq!(names, expected);
        let chrome = result.chrome.unwrap();
        assert!(chrome.headless());
        assert_eq!(chrome.profile(), home.join("chrome-tool-profile"));
        let port = format!("--browserUrl=http://127.0.0.1:{}", chrome.port());
        assert!(args(&result.servers[0]).contains(&port));
        let history = result.servers.last().unwrap();
        assert_eq!(
            args(history),
            [
                "mcp",
                "history",
                "--home",
                &text(&home),
                "--workspace",
                "project"
            ]
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn another_agent_starts_chrome_through_the_server() {
        let home = temp("by-server");
        let switches = ToolSwitches {
            browser: true,
            browser_headless: true,
            ..ToolSwitches::default()
        };
        let result = servers(&request(&home, switches, ChromeStart::ByServer), found);
        assert!(result.chrome.is_none());
        let chrome = &result.servers[0];
        assert_eq!(chrome.name, "chrome");
        assert_eq!(args(chrome)[..2], ["mcp", "chrome"]);
        assert_eq!(args(chrome).last().unwrap(), "--headless");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_missing_program_or_backend_is_said_not_replaced() {
        let home = Path::new("unused");
        let browser = ToolSwitches {
            browser: true,
            ..ToolSwitches::default()
        };
        let missing = servers(&request(home, browser, ChromeStart::ByHost), || {
            anyhow::bail!("chrome-devtools-mcp が見つかりません")
        });
        assert!(missing.servers.is_empty());
        assert!(missing.notices[0].contains("chrome-devtools-mcp"));
        let other = ToolSwitches {
            browser_backend: BrowserBackend::BrowserUse,
            ..browser
        };
        let result = servers(&request(home, other, ChromeStart::ByHost), found);
        assert!(result.servers.is_empty());
        assert!(result.notices[0].contains("Browser Use"));
    }
}
