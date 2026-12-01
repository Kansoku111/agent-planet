//! The user's Claude Code: its version, the newest one published, and `claude update` (the old
//! server/update-checks.js). Claude Code is the user's own program and updates itself.

use std::time::Duration;

use super::cli;
use crate::claude::ClaudeOptions;

/// Where the newest published version is read.
pub const NPM_REGISTRY: &str = "https://registry.npmjs.org";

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
    cli::run("Claude Code", &claude, env, args, timeout)
        .await
        .map(Some)
}

/// The version `claude --version` reports ("2.1.3 (Claude Code)"); None when not installed.
pub async fn installed(options: &ClaudeOptions) -> anyhow::Result<Option<String>> {
    run(options, &["--version"], cli::VERSION_TIMEOUT)
        .await?
        .map(|output| cli::reported("claude", &output))
        .transpose()
}

/// `claude update`; false when Claude Code is not installed.
pub async fn update(options: &ClaudeOptions) -> anyhow::Result<bool> {
    match run(options, &["update"], cli::UPDATE_TIMEOUT).await? {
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
    cli::npm_latest(client, registry, "@anthropic-ai/claude-code").await
}
