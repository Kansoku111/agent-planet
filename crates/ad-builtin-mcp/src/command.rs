//! `ad-server mcp <name>`: a built-in server on this process's stdio, for agents that
//! start it themselves. The process must write nothing else to stdout.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, bail};

use crate::chrome;
use crate::desktop::DesktopServer;
use crate::history::{HistoryServer, HistoryStore, default_claude_home};
use crate::tasks::{CHROME, DESKTOP, HISTORY};

pub const USAGE: &str = "mcp <name> [options]  (an MCP server on stdio)
  mcp desktop [--home <data folder>]
  mcp history --home <data folder> --workspace <folder> [--claude-home <folder>]
  mcp chrome (--home <data folder> | --state <file> --profile <dir>) [--workspace <folder>] [--browser auto|brave|chrome|edge] [--headless] [--read-only]";

#[derive(Debug, Default, PartialEq)]
struct Options {
    values: HashMap<&'static str, String>,
    headless: bool,
    read_only: bool,
}

impl Options {
    fn parse(args: &[String], known: &[&'static str]) -> anyhow::Result<Options> {
        let mut options = Options::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if arg == "--read-only" && known.contains(&"--read-only") {
                options.read_only = true;
                continue;
            }
            if arg == "--headless" && known.contains(&"--headless") {
                options.headless = true;
                continue;
            }
            let Some(name) = known.iter().find(|name| **name == arg.as_str()) else {
                bail!("unknown option: {arg}\n{USAGE}");
            };
            let value = args
                .next()
                .with_context(|| format!("{name} needs a value"))?;
            options.values.insert(name, value.clone());
        }
        Ok(options)
    }

    fn path(&self, name: &str) -> Option<PathBuf> {
        self.values.get(name).map(PathBuf::from)
    }

    fn required(&self, name: &str) -> anyhow::Result<PathBuf> {
        self.path(name)
            .with_context(|| format!("{name} is required\n{USAGE}"))
    }
}

/// Serves until the client closes stdin. Returns the process's exit code.
pub async fn run(args: &[String]) -> anyhow::Result<i32> {
    let Some((name, rest)) = args.split_first() else {
        bail!("{USAGE}");
    };
    match name.as_str() {
        DESKTOP => {
            let options = Options::parse(rest, &["--home"])?;
            if !cfg!(windows) {
                bail!("the desktop tool works on Windows only");
            }
            let folder = options
                .path("--home")
                .unwrap_or_else(|| std::env::temp_dir().join("agent-planet"));
            let folder = std::path::absolute(folder)?;
            crate::serve_stdio(Arc::new(DesktopServer::new(&folder)?)).await?;
        }
        HISTORY => {
            let options = Options::parse(rest, &["--home", "--workspace", "--claude-home"])?;
            let home = options.required("--home")?;
            let workspace = options.required("--workspace")?;
            let claude = options.path("--claude-home").or_else(default_claude_home);
            let store = HistoryStore::new(&home, &workspace.to_string_lossy(), claude);
            let server = HistoryServer::new(store, home.join("settings.json"));
            crate::serve_stdio(Arc::new(server)).await?;
        }
        CHROME => {
            let options = Options::parse(
                rest,
                &[
                    "--home",
                    "--browser",
                    "--state",
                    "--profile",
                    "--workspace",
                    "--headless",
                    "--read-only",
                ],
            )?;
            let product = ad_browser::detect(
                options
                    .values
                    .get("--browser")
                    .map_or("auto", String::as_str),
            )?;
            let home = options.path("--home").map(|p| product.folder(&p));
            let file = |option: &str, within: fn(&std::path::Path) -> PathBuf| {
                options
                    .path(option)
                    .or_else(|| home.as_deref().map(within))
                    .with_context(|| format!("{option} or --home is required\n{USAGE}"))
            };
            let state = file("--state", chrome::state_file)?;
            let profile = file("--profile", chrome::profile_dir)?;
            let workspace = options
                .path("--workspace")
                .unwrap_or(std::env::current_dir()?);
            let config = ad_browser::Config {
                product,
                state,
                profile,
                headless: options.headless,
            };
            return chrome::serve(config, workspace, options.read_only)
                .await
                .map(|()| 0);
        }
        other => bail!("unknown MCP server: {other}\n{USAGE}"),
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn options_are_checked() {
        let options = Options::parse(
            &args(&["--home", "h", "--headless"]),
            &["--home", "--headless"],
        )
        .unwrap();
        assert!(options.headless);
        assert_eq!(options.path("--home"), Some(PathBuf::from("h")));
        assert!(Options::parse(&args(&["--headless"]), &["--home"]).is_err());
        assert!(Options::parse(&args(&["--home"]), &["--home"]).is_err());
        assert!(Options::parse(&args(&["--other", "x"]), &["--home"]).is_err());
    }

    #[tokio::test]
    async fn unknown_servers_and_missing_options_are_errors() {
        assert!(run(&[]).await.is_err());
        assert!(run(&args(&["nope"])).await.is_err());
        assert!(run(&args(&["history", "--home", "h"])).await.is_err());
    }
}
