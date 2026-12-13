//! Antigravity's `agy` CLI, which the headless runner ([`crate::headless`]) runs the same way as
//! `claude -p` for sessions of [`crate::headless::Cli::Agy`].
//!
//! The Antigravity terms (antigravity.google/terms, §6) allow running the unmodified harness through
//! its supported interfaces, calling it as a subagent from another harness through the headless CLI,
//! and configuring it through its own settings. They forbid using its sign-in outside the official
//! runtime and turning it into a raw model backend for another agent loop. So the app only starts
//! the user's own `agy` and reads what it prints: it never reads AGY's credentials, never calls
//! Google's API itself, never feeds AGY's model into the app's own agent loop, and never switches
//! between accounts. (The update check reads only the public release manifest the official
//! installer reads, without a sign-in: ad-server's ops/update/agy.rs.)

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

/// What a read-only worker may not do: the rules of AGY's documentation (`write_file`,
/// `execute_url` for the browser, `unsandboxed`) and the ones agy 1.5.20 was seen to apply even
/// with `--dangerously-skip-permissions` (`write(**)`, `edit(**)`). Deny wins over every allow.
const READ_ONLY_DENY: [&str; 7] = [
    "write_file(*)",
    "write(**)",
    "edit(**)",
    "command(*)",
    "mcp(*)",
    "execute_url(*)",
    "unsandboxed(*)",
];

/// The tools of agy 1.5.20 that only read. A read-only run that gets any other tool through is
/// stopped and fails: the deny rules are not documented to hold with
/// `--dangerously-skip-permissions`, so the run checks what actually happened.
pub const READ_TOOLS: [&str; 16] = [
    "view_file",
    "read_file",
    "list_dir",
    "find_by_name",
    "grep_search",
    "read_url_content",
    "search_web",
    "read_resource",
    "list_resources",
    "list_permissions",
    "ask_permission",
    "ask_custom_permission",
    "ask_question",
    "wait",
    "wait_5_seconds",
    "finish",
];

/// The version whose read-only rules were checked. A read-only run needs it or a later one of
/// the same major version; another one may name its tools or rules differently.
pub const TESTED_VERSION: (u64, u64, u64) = (1, 5, 20);

/// What a run says when AGY's own setting would spend AI credits once the plan's quota is used.
pub const CREDITS_ON: &str = "Antigravity の設定で「Use AI Credits」（useG1Credits）がオンです。プラン枠を使い切ると AI クレジットが使われるため、Agent Planet からは起動しません。agy の /config でオフにしてください。";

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
/// Code's workers do; a read-only one is denied writing, commands, MCP tools and the browser.
pub fn worker_args(writable: bool) -> Vec<String> {
    let mut args = vec!["--dangerously-skip-permissions".to_string()];
    if !writable {
        args.push("--settings".into());
        args.push(
            json!({ "permissions": { "deny": READ_ONLY_DENY }, "useG1Credits": false }).to_string(),
        );
    }
    args
}

/// The API model ID, without the reasoning level AGY appends to a CLI model choice.
pub fn model_family(id: &str) -> &str {
    match id.rsplit_once('-') {
        Some((family, "minimal" | "low" | "medium" | "high" | "xhigh" | "max"))
            if !family.is_empty() =>
        {
            family
        }
        _ => id,
    }
}

/// One of the models the user's plan offers. The ID carries the reasoning level
/// (`gemini-4-neon-high`), so there is no level to pick apart from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgyModel {
    pub id: String,
    pub name: String,
}

/// Whether these flags are a read-only worker's ([`worker_args`]).
pub fn read_only(args: &[String]) -> bool {
    args.windows(2)
        .any(|pair| pair[0] == "--settings" && pair[1].contains("\"deny\""))
}

/// `agy models` prints a heading, then the model's slug and name per line: agy 1.5.20 parts them
/// with a tab, its documentation with spaces. A slug is lower case, so the heading is no model.
pub fn parse_models(text: &str) -> Vec<AgyModel> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            let (id, name) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            let slug = id.starts_with(|c: char| c.is_ascii_alphanumeric())
                && id
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c));
            let name = name.trim();
            slug.then(|| AgyModel {
                id: id.to_string(),
                name: if name.is_empty() { id } else { name }.to_string(),
            })
        })
        .collect()
}

/// `1.5.20` out of what `agy --version` prints.
pub fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .find_map(|word| {
            let mut parts = word.split('.').map(|part| part.parse::<u64>().ok());
            match (parts.next(), parts.next(), parts.next()) {
                (Some(Some(a)), Some(Some(b)), Some(Some(c))) => Some((a, b, c)),
                _ => None,
            }
        })
}

/// Whether read-only runs were checked on this version (see [`TESTED_VERSION`]).
pub fn read_only_tested(version: (u64, u64, u64)) -> bool {
    version.0 == TESTED_VERSION.0 && version >= TESTED_VERSION
}

/// Whether AGY's settings let it spend the user's AI credits after the plan's quota. Only that
/// setting is read; AGY's credentials are not.
pub fn credits_on(env: &Env) -> bool {
    let Some(home) = launch::home_dir(env) else {
        return false;
    };
    let file = home
        .join(".gemini")
        .join("antigravity-cli")
        .join("settings.json");
    std::fs::read_to_string(file)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .is_some_and(|settings| settings["useG1Credits"] == true)
}

/// What `agy --version` says.
pub async fn version(agy: &Path, env: Env) -> anyhow::Result<String> {
    let mut command = tokio::process::Command::new(agy);
    command
        .arg("--version")
        .env_clear()
        .envs(env.into_entries())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    no_window(&mut command);
    let output = tokio::time::timeout(MODELS_WAIT, command.output())
        .await
        .context("agy --version が応答しません")?
        .context("agy を起動できませんでした")?;
    if !output.status.success() {
        bail!("agy --version が失敗しました");
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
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
        // As AGY's documentation shows it.
        let spaced = "gemini-4-neon-xhigh           Gemini 4 Neon (XHigh)\ngemini-pro-orchestrator-neon  Orchestrator (Neon)\n...\n";
        let ids: Vec<String> = parse_models(spaced).into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["gemini-4-neon-xhigh", "gemini-pro-orchestrator-neon"]);
        assert_eq!(parse_models(spaced)[1].name, "Orchestrator (Neon)");
    }

    #[test]
    fn the_model_family_drops_only_reasoning_levels() {
        assert_eq!(model_family("gemini-4-neon-xhigh"), "gemini-4-neon");
        assert_eq!(model_family("claude-opus-5-5-low"), "claude-opus-5-5");
        assert_eq!(
            model_family("gemini-pro-orchestrator-neon"),
            "gemini-pro-orchestrator-neon"
        );
    }

    #[test]
    fn a_read_only_worker_is_denied_writing_commands_and_credits() {
        assert_eq!(worker_args(true), ["--dangerously-skip-permissions"]);
        assert!(!read_only(&worker_args(true)));
        let args = worker_args(false);
        assert!(read_only(&args));
        assert_eq!(args[1], "--settings");
        let settings: serde_json::Value = serde_json::from_str(&args[2]).unwrap();
        assert_eq!(settings["permissions"]["deny"], json!(READ_ONLY_DENY));
        assert_eq!(settings["useG1Credits"], false);
    }

    #[test]
    fn only_checked_versions_run_read_only() {
        assert_eq!(parse_version("1.5.20\n"), Some((1, 5, 20)));
        assert_eq!(parse_version("agy version v1.6.0 (abc)"), Some((1, 6, 0)));
        assert_eq!(parse_version("unknown"), None);
        assert!(read_only_tested((1, 5, 20)));
        assert!(read_only_tested((1, 7, 1)));
        assert!(!read_only_tested((1, 5, 19)));
        assert!(!read_only_tested((2, 0, 0)));
    }

    #[test]
    fn credits_are_read_from_agys_own_settings() {
        let home = tempfile::tempdir().unwrap();
        let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        let env = Env::from_pairs([(name, home.path().to_str().unwrap())]);
        assert!(!credits_on(&env));
        let folder = home.path().join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("settings.json"), r#"{"useG1Credits": false}"#).unwrap();
        assert!(!credits_on(&env));
        std::fs::write(folder.join("settings.json"), r#"{"useG1Credits": true}"#).unwrap();
        assert!(credits_on(&env));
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
