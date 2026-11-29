//! Which sign-in a run without a terminal would use, and the user's consent to it (the old
//! claude-auth.js). Agent Desk never reads Claude Code's credentials: it asks
//! `claude auth status`, which calls no model. This is a warning and a confirmation, not a
//! guaranteed cap on spending.
//!
//! A confirmation counts for the sign-in it named (method and provider), in any folder, so it
//! is asked once per way of paying; the next one needs it again. It is saved before anything
//! acts on it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt as _;
use uuid::Uuid;

use crate::headless::{Preflight, PreflightRequest, no_window};
use crate::launch::{self, Env};
use crate::manager::{Environment, FindClaude};
use crate::store::write_atomic;

const TIMEOUT: Duration = Duration::from_secs(15);
const OUTPUT_MAX: u64 = 64 * 1024;
const CHALLENGE_LIFE: Duration = Duration::from_secs(5 * 60);

pub const AUTH_REQUIRED: &str = "Claude Code の認証方法の確認が必要です。チームの設定を開いて、課金の可能性を確認してください。";
pub const LOGGED_OUT: &str =
    "Claude Code にログインしていません。Claude Code でログインしてから再確認してください。";
const UNKNOWN_NOT_ACCEPTED: &str =
    "認証方法が不明です。課金の可能性が不明なリスクを明示的に確認してください。";

const METHODS: [&str; 5] = [
    "claude.ai",
    "oauth_token",
    "api_key",
    "api_key_helper",
    "third_party",
];
const PROVIDERS: [&str; 4] = ["firstParty", "bedrock", "vertex", "foundry"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    Subscription,
    Api,
    Cloud,
    Unknown,
    LoggedOut,
}

/// What a run would be billed through (`ClaudeAuthInspection.descriptor` in
/// web/src/types.ts). Only these fields of `auth status` are kept: it also names the account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
    pub version: u32,
    pub mode: Mode,
    pub auth_method: String,
    pub api_provider: String,
}

/// What `auth status` said, or nothing if it could not be asked.
pub fn describe(status: Option<&Value>) -> Descriptor {
    let known = |name: &str, values: &[&str]| {
        status
            .and_then(|status| status[name].as_str())
            .filter(|value| values.contains(value))
            .unwrap_or("unknown")
            .to_string()
    };
    let auth_method = known("authMethod", &METHODS);
    let api_provider = known("apiProvider", &PROVIDERS);
    let mode = match status.and_then(|status| status["loggedIn"].as_bool()) {
        Some(false) => Mode::LoggedOut,
        Some(true) => match (api_provider.as_str(), auth_method.as_str()) {
            ("bedrock" | "vertex" | "foundry", _) => Mode::Cloud,
            ("firstParty", "api_key" | "api_key_helper") => Mode::Api,
            ("firstParty", "claude.ai") => Mode::Subscription,
            _ => Mode::Unknown,
        },
        None => Mode::Unknown,
    };
    Descriptor {
        version: 1,
        mode,
        auth_method,
        api_provider,
    }
}

/// Some versions of the CLI exit with an error when logged out.
fn parse_status(output: &str, code: Option<i32>) -> Option<Value> {
    let json = output.get(output.find('{')?..=output.rfind('}')?)?;
    let status: Value = serde_json::from_str(json).ok()?;
    (code == Some(0) || status["loggedIn"] == false).then_some(status)
}

/// Runs `claude auth status` as a run in `cwd` would start.
pub async fn status(claude: &Path, cwd: &Path, env: &Env) -> Option<Value> {
    let args = vec!["auth".to_string(), "status".to_string()];
    let command = launch::command_for(claude, args, env, &|file| file.is_file()).ok()?;
    let mut asked = tokio::process::Command::new(&command.program);
    asked
        .args(&command.args)
        .current_dir(cwd)
        .env_clear()
        .envs(env.clone().into_entries())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    no_window(&mut asked);
    let mut child = asked.spawn().ok()?;
    let mut stdout = child.stdout.take()?.take(OUTPUT_MAX + 1);
    let answered = async {
        let mut output = Vec::new();
        stdout.read_to_end(&mut output).await.ok()?;
        if output.len() as u64 > OUTPUT_MAX {
            return None;
        }
        let code = child.wait().await.ok()?.code();
        parse_status(&String::from_utf8_lossy(&output), code)
    };
    // Dropping the child on a timeout or too much output ends it.
    tokio::time::timeout(TIMEOUT, answered).await.ok()?
}

/// `ClaudeAuthInspection` in web/src/types.ts.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Inspection {
    pub descriptor: Descriptor,
    /// What a confirmation names; none when logged out.
    pub challenge: Option<String>,
    pub confirmed: bool,
}

/// `ClaudeAuthConfirmation` in web/src/types.ts.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Confirmation {
    pub challenge: String,
    pub acknowledge_unknown: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Accepted {
    descriptor: Descriptor,
    #[serde(default)]
    acknowledge_unknown: bool,
    #[serde(default)]
    confirmed_at: i64,
}

impl Accepted {
    fn covers(&self, descriptor: &Descriptor) -> bool {
        &self.descriptor == descriptor
            && (descriptor.mode != Mode::Unknown || self.acknowledge_unknown)
    }
}

/// An inspection a confirmation can answer, once.
struct Challenge {
    workspace: PathBuf,
    descriptor: Descriptor,
    until: Instant,
}

#[derive(Default)]
struct State {
    accepted: Vec<Accepted>,
    challenges: HashMap<String, Challenge>,
}

pub struct Auth {
    /// The confirmations, apart from anything that could be deleted with a task.
    file: PathBuf,
    environment: Environment,
    find_claude: FindClaude,
    state: Mutex<State>,
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

impl Auth {
    /// A saved list that cannot be read counts as no confirmations: they are asked again.
    pub fn load(file: PathBuf, environment: Environment, find_claude: FindClaude) -> Auth {
        let saved: Value = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let accepted = saved["accepted"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| serde_json::from_value(entry.clone()).ok())
            .collect();
        Auth {
            file,
            environment,
            find_claude,
            state: Mutex::new(State {
                accepted,
                challenges: HashMap::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The claude a run would start and its environment.
    fn context(&self) -> (Option<PathBuf>, Env) {
        let mut env = (self.environment)();
        let claude = (self.find_claude)(&env);
        env.remove_session_markers();
        (claude, env)
    }

    pub fn claude_found(&self) -> bool {
        self.context().0.is_some()
    }

    async fn current(&self, workspace: &Path) -> Descriptor {
        match self.context() {
            (Some(claude), env) => describe(status(&claude, workspace, &env).await.as_ref()),
            (None, _) => describe(None),
        }
    }

    /// The sign-in runs in `workspace` would use, to show to the user.
    pub async fn inspect(&self, workspace: &Path) -> Inspection {
        let descriptor = self.current(workspace).await;
        let mut state = self.lock();
        let now = Instant::now();
        state
            .challenges
            .retain(|_, challenge| challenge.until > now);
        if descriptor.mode == Mode::LoggedOut {
            return Inspection {
                descriptor,
                challenge: None,
                confirmed: false,
            };
        }
        let id = Uuid::new_v4().to_string();
        state.challenges.insert(
            id.clone(),
            Challenge {
                workspace: absolute(workspace),
                descriptor: descriptor.clone(),
                until: now + CHALLENGE_LIFE,
            },
        );
        let confirmed = state
            .accepted
            .iter()
            .any(|accepted| accepted.covers(&descriptor));
        Inspection {
            descriptor,
            challenge: Some(id),
            confirmed,
        }
    }

    /// Takes the user's confirmation of what an inspection showed, if the sign-in is still
    /// the same.
    pub async fn confirm(
        &self,
        workspace: &Path,
        confirmation: &Confirmation,
    ) -> anyhow::Result<()> {
        let workspace = absolute(workspace);
        let shown = {
            let mut state = self.lock();
            let challenge = state
                .challenges
                .get(&confirmation.challenge)
                .filter(|challenge| {
                    challenge.until > Instant::now() && challenge.workspace == workspace
                })
                .context(AUTH_REQUIRED)?;
            if challenge.descriptor.mode == Mode::Unknown && !confirmation.acknowledge_unknown {
                bail!(UNKNOWN_NOT_ACCEPTED);
            }
            // Taken before the next check: one challenge allows one action.
            let shown = challenge.descriptor.clone();
            state.challenges.remove(&confirmation.challenge);
            shown
        };
        let descriptor = self.current(&workspace).await;
        if descriptor != shown || descriptor.mode == Mode::LoggedOut {
            bail!(AUTH_REQUIRED);
        }
        let mut state = self.lock();
        let mut accepted = state.accepted.clone();
        accepted.retain(|earlier| earlier.descriptor != descriptor);
        accepted.push(Accepted {
            descriptor,
            acknowledge_unknown: confirmation.acknowledge_unknown,
            confirmed_at: chrono::Utc::now().timestamp_millis(),
        });
        let saved = serde_json::to_vec_pretty(&json!({ "version": 1, "accepted": accepted }))?;
        write_atomic(&self.file, &saved).context("認証の確認を保存できませんでした")?;
        state.accepted = accepted;
        Ok(())
    }

    fn judge(&self, descriptor: &Descriptor) -> Option<String> {
        if descriptor.mode == Mode::LoggedOut {
            return Some(LOGGED_OUT.to_string());
        }
        let covered = self
            .lock()
            .accepted
            .iter()
            .any(|accepted| accepted.covers(descriptor));
        (!covered).then(|| AUTH_REQUIRED.to_string())
    }

    /// Why a run in `workspace` must not start now; None when it may.
    pub async fn problem(&self, workspace: &Path) -> Option<String> {
        let descriptor = self.current(workspace).await;
        self.judge(&descriptor)
    }

    /// The check before each turn of a [`crate::headless::Runner`]: it asks about the very
    /// claude, folder and environment the turn would start with.
    pub fn preflight(self: &Arc<Self>) -> Preflight {
        let auth = self.clone();
        Arc::new(move |request: PreflightRequest| {
            let auth = auth.clone();
            Box::pin(async move {
                let status = status(&request.claude, &request.cwd, &request.env).await;
                Ok(auth.judge(&describe(status.as_ref())))
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_way_of_paying_follows_the_method_and_provider() {
        let of = |logged_in: bool, method: &str, provider: &str| {
            describe(Some(&json!({ "loggedIn": logged_in, "authMethod": method,
                "apiProvider": provider, "email": "someone@example.com" })))
        };
        let cases = [
            (true, "claude.ai", "firstParty", Mode::Subscription),
            (true, "api_key", "firstParty", Mode::Api),
            (true, "api_key_helper", "firstParty", Mode::Api),
            (true, "third_party", "bedrock", Mode::Cloud),
            (true, "claude.ai", "vertex", Mode::Cloud),
            (true, "oauth_token", "firstParty", Mode::Unknown),
            (true, "claude.ai", "elsewhere", Mode::Unknown),
            (false, "none", "firstParty", Mode::LoggedOut),
        ];
        for (logged_in, method, provider, mode) in cases {
            assert_eq!(
                of(logged_in, method, provider).mode,
                mode,
                "{method} {provider}"
            );
        }
        // Nothing but the known words is kept.
        let kept = serde_json::to_string(&of(true, "new-method", "someone@example.com")).unwrap();
        assert_eq!(
            kept,
            r#"{"version":1,"mode":"unknown","authMethod":"unknown","apiProvider":"unknown"}"#
        );
        assert_eq!(describe(None).mode, Mode::Unknown);
        assert_eq!(
            serde_json::to_value(Mode::LoggedOut).unwrap(),
            json!("logged-out")
        );
    }

    #[test]
    fn a_failed_status_counts_only_when_it_says_logged_out() {
        let logged_out = "note\n{\"loggedIn\": false}\n";
        assert!(parse_status(logged_out, Some(1)).is_some());
        assert!(parse_status("{\"loggedIn\": true}", Some(1)).is_none());
        assert!(parse_status("{\"loggedIn\": true}", Some(0)).is_some());
        assert!(parse_status("} nothing {", Some(0)).is_none());
        assert!(parse_status("error", Some(0)).is_none());
    }
}
