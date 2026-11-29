//! The user's Claude Code: its version, the newest one published, and `claude update` (the old
//! server/update-checks.js). Claude Code is the user's own program and updates itself.

use std::process::Stdio;
use std::time::Duration;

use ad_claude::launch;
use anyhow::{Context as _, anyhow, bail};

use super::{process, version};
use crate::claude::ClaudeOptions;

/// Where the newest published version is read.
pub const NPM_REGISTRY: &str = "https://registry.npmjs.org";
const VERSION_TIMEOUT: Duration = Duration::from_secs(30);
const UPDATE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Runs the installed claude with `args`; its output, or None when it is not installed.
async fn run(
    options: &ClaudeOptions,
    args: &[&str],
    timeout: Duration,
) -> anyhow::Result<Option<String>> {
    let mut env = (options.environment)();
    env.remove_session_markers();
    let Some(claude) = (options.find_claude)(&env) else {
        return Ok(None);
    };
    let args = args.iter().map(|arg| arg.to_string()).collect();
    let found = launch::command_for(&claude, args, &env, &|file| file.is_file())
        .map_err(|error| anyhow!(error))?;
    let mut command = tokio::process::Command::new(&found.program);
    command
        .args(&found.args)
        .env_clear()
        .envs(env.entries().iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(crate::ops::CREATE_NO_WINDOW);
    let child = command.spawn().context("Claude Code を起動できません")?;
    let pid = child.id();
    let Ok(output) = tokio::time::timeout(timeout, child.wait_with_output()).await else {
        // An npm install of Claude Code runs under cmd.exe or node.
        if let Some(pid) = pid {
            process::kill_tree(pid);
        }
        bail!("Claude Code の応答がありません");
    };
    let output = output.context("Claude Code を実行できません")?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        let said = if error.trim().is_empty() {
            text.trim()
        } else {
            error.trim()
        };
        bail!(
            "{}",
            if said.is_empty() {
                output.status.to_string()
            } else {
                said.to_string()
            }
        );
    }
    Ok(Some(text))
}

/// The version `claude --version` reports ("2.1.3 (Claude Code)"); None when not installed.
pub async fn installed(options: &ClaudeOptions) -> anyhow::Result<Option<String>> {
    let Some(output) = run(options, &["--version"], VERSION_TIMEOUT).await? else {
        return Ok(None);
    };
    match version::find(&output) {
        Some(found) => Ok(Some(found.to_string())),
        None => {
            let said: String = output.trim().chars().take(100).collect();
            bail!("claude --version の出力を読めません: {said}")
        }
    }
}

/// `claude update`; false when Claude Code is not installed.
pub async fn update(options: &ClaudeOptions) -> anyhow::Result<bool> {
    match run(options, &["update"], UPDATE_TIMEOUT).await? {
        Some(output) => {
            tracing::info!(
                "claude update: {}",
                output
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or_default()
            );
            Ok(true)
        }
        None => Ok(false),
    }
}

/// The newest version published to npm, where Claude Code's own updates come from too.
pub async fn latest(client: &reqwest::Client, registry: &str) -> anyhow::Result<String> {
    let response = client
        .get(format!(
            "{}/@anthropic-ai%2Fclaude-code/latest",
            registry.trim_end_matches('/')
        ))
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .context("npm に接続できません")?;
    if !response.status().is_success() {
        bail!("npm が {} を返しました", response.status().as_u16());
    }
    let body = response.bytes().await.context("応答を受け取れません")?;
    serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|package| package["version"].as_str().map(str::to_string))
        .filter(|found| version::is_version(found))
        .context("応答の形式が違います")
}
