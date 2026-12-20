//! External clients keep the chrome stdio entry; Rpi registers the same tools directly.
use crate::spec::{ServerSpec, Transport};
use std::path::Path;

pub const CHROME: &str = "chrome";
pub const DESKTOP: &str = "desktop";
pub const HISTORY: &str = "history";

/// The switches of Settings → General.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToolSwitches {
    pub browser: bool,
    pub browser_headless: bool,
    pub browser_kind: &'static str,
    pub desktop: bool,
    pub history: bool,
}

pub struct BuiltinRequest<'a> {
    /// The program that serves `mcp <name>` (the server executable).
    pub program: &'a Path,
    /// The data folder.
    pub home: &'a Path,
    /// The task's folder.
    pub workspace: &'a Path,
    pub switches: ToolSwitches,
    pub read_only: bool,
}

#[derive(Default)]
pub struct Builtins {
    pub servers: Vec<ServerSpec>,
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

pub fn builtin_servers(request: &BuiltinRequest<'_>) -> Builtins {
    let mut builtins = Builtins::default();
    let switches = request.switches;
    if switches.browser {
        let mut args = vec![
            "--home".into(),
            text(request.home),
            "--workspace".into(),
            text(request.workspace),
            "--browser".into(),
            switches.browser_kind.into(),
        ];
        if request.read_only {
            args.push("--read-only".into())
        }
        if switches.browser_headless {
            args.push("--headless".into())
        }
        builtins
            .servers
            .push(own_server(request.program, CHROME, args));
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stdio_passes_product_and_access_without_launching() {
        let mut request = BuiltinRequest {
            program: Path::new("ad-server"),
            home: Path::new("data"),
            workspace: Path::new("work"),
            read_only: true,
            switches: ToolSwitches::default(),
        };
        assert!(builtin_servers(&request).servers.is_empty());
        request.switches = ToolSwitches {
            browser: true,
            browser_kind: "brave",
            browser_headless: true,
            history: true,
            desktop: true,
        };
        let servers = builtin_servers(&request).servers;
        let names: Vec<_> = servers.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            if cfg!(windows) {
                vec!["chrome", "desktop", "history"]
            } else {
                vec!["chrome", "history"]
            }
        );
        let Transport::Stdio { args, .. } = &servers[0].transport else {
            panic!()
        };
        assert_eq!(
            args,
            [
                "mcp",
                "chrome",
                "--home",
                "data",
                "--workspace",
                "work",
                "--browser",
                "brave",
                "--read-only",
                "--headless"
            ]
            .as_slice()
        );
    }
}
