//! Antigravity's `agy` CLI, which the headless runner ([`crate::headless`]) runs the same way as
//! `claude -p` for sessions of [`crate::headless::Cli::Agy`].
//!
//! The Antigravity terms (antigravity.google/terms, §6) allow running the unmodified harness through
//! its supported interfaces, calling it as a subagent from another harness through the headless CLI,
//! and configuring it through its own settings. They forbid using its sign-in outside the official
//! runtime and turning it into a raw model backend for another agent loop. So the app only starts
//! the user's own `agy` and reads what it prints: it never reads AGY's credentials, never calls
//! Google's API itself, never feeds AGY's model into the app's own agent loop, and never switches
//! between accounts.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, bail};
use serde::Serialize;
use serde_json::json;

use crate::headless::no_window;
use crate::launch::{self, Env};

/// The `agy` to run instead of the one found: for trying the app with a stand-in.
pub const AGY_ENV: &str = "AGENT_PLANET_AGY";

/// How long `agy models` may take (it asks Google for the models of the user's plan).
const MODELS_WAIT: Duration = Duration::from_secs(60);

/// What a read-only worker may not do. `write` and `edit` take paths, `command` the command line;
/// AGY applies these even with `--dangerously-skip-permissions` (checked with agy 1.5.20).
const READ_ONLY_DENY: [&str; 4] = ["write(**)", "edit(**)", "command(*)", "mcp(*)"];

/// AGY has no flag for a system prompt or for leaving tools out, so this goes before the first
/// message of every conversation the app starts.
pub const HEADLESS_NOTE: &str = "You run headless inside Agent Planet. Nobody can answer questions or permission prompts here, so never ask: decide, do the work, and say in your reply what is left open. Do not start subagents, workflows, schedules, or messages to other agents; do the work yourself.";

/// Where the user's `agy` is: on the PATH, or where its installer puts it.
pub fn find_agy(env: &Env, exists: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    let name = if cfg!(windows) { "agy.exe" } else { "agy" };
    let mut dirs = launch::path_dirs(env);
    if cfg!(windows)
        && let Some(local) = env.get("LOCALAPPDATA")
    {
        dirs.push(Path::new(local).join("agy").join("bin"));
    }
    if let Some(home) = launch::home_dir(env) {
        dirs.push(home.join(".local").join("bin"));
    }
    dirs.into_iter()
        .map(|dir| dir.join(name))
        .find(|file| exists(file))
}

/// The flags of a worker nobody watches. A writable one works with every permission, as Claude
/// Code's workers do; a read-only one is denied writing, commands and MCP tools.
pub fn worker_args(writable: bool) -> Vec<String> {
    let mut args = vec!["--dangerously-skip-permissions".to_string()];
    if !writable {
        args.push("--settings".into());
        args.push(json!({ "permissions": { "deny": READ_ONLY_DENY } }).to_string());
    }
    args
}

/// One of the models the user's plan offers. The ID carries the reasoning level
/// (`gemini-4-neon-high`), so there is no level to pick apart from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgyModel {
    pub id: String,
    pub name: String,
}

/// `agy models` prints a heading, then `<id>\t<name>` per line.
pub fn parse_models(text: &str) -> Vec<AgyModel> {
    text.lines()
        .filter_map(|line| {
            let (id, name) = line.split_once('\t')?;
            let (id, name) = (id.trim(), name.trim());
            let plain = !id.is_empty() && !id.contains(char::is_whitespace);
            plain.then(|| AgyModel {
                id: id.to_string(),
                name: if name.is_empty() { id } else { name }.to_string(),
            })
        })
        .collect()
}

/// Asks the user's `agy` which models their plan offers.
pub async fn list_models(agy: &Path, env: Env) -> anyhow::Result<Vec<AgyModel>> {
    let mut command = tokio::process::Command::new(agy);
    command
        .arg("models")
        .env_clear()
        .envs(env.into_entries())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    no_window(&mut command);
    let output = tokio::time::timeout(MODELS_WAIT, command.output())
        .await
        .context("agy models が応答しません")?
        .context("agy を起動できませんでした")?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        bail!("agy models が失敗しました: {}", said.trim());
    }
    Ok(parse_models(&String::from_utf8_lossy(&output.stdout)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_model_list_skips_its_heading() {
        let text = "Fetching available models...\ngemini-4-neon-high\tGemini 4 Neon (High)\nclaude-opus-5-5-low\tClaude Opus 5.5 (Low)\n\n";
        assert_eq!(
            parse_models(text),
            [
                AgyModel {
                    id: "gemini-4-neon-high".into(),
                    name: "Gemini 4 Neon (High)".into()
                },
                AgyModel {
                    id: "claude-opus-5-5-low".into(),
                    name: "Claude Opus 5.5 (Low)".into()
                },
            ]
        );
    }

    #[test]
    fn a_read_only_worker_is_denied_writing_and_commands() {
        assert_eq!(worker_args(true), ["--dangerously-skip-permissions"]);
        let read_only = worker_args(false);
        assert_eq!(read_only[1], "--settings");
        let settings: serde_json::Value = serde_json::from_str(&read_only[2]).unwrap();
        assert_eq!(settings["permissions"]["deny"], json!(READ_ONLY_DENY));
    }

    #[test]
    fn agy_is_found_where_its_installer_puts_it() {
        let env = Env::from_pairs([("LOCALAPPDATA", r"C:\Users\u\AppData\Local"), ("PATH", "")]);
        let found = find_agy(&env, &|file| {
            file.ends_with(Path::new("agy").join("bin").join(if cfg!(windows) {
                "agy.exe"
            } else {
                "agy"
            }))
        });
        assert_eq!(found.is_some(), cfg!(windows));
    }
}
