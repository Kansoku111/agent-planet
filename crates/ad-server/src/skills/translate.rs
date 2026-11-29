//! Japanese descriptions for skills written in another language (設定 → スキル; the old
//! skill-translate.js). Model calls that are billed, made only when the user presses the
//! button, with the model they pick for that run:
//!
//! - `haiku`: one `claude -p` per batch, only with a sign-in whose billing the user has
//!   confirmed (as for the other runs of Claude Code without a terminal);
//! - `luna`: one throwaway Codex turn per batch, on the Codex sign-in of 設定 → アカウント.
//!
//! Neither ever stands in for the other. Translations are kept by the description's text.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use ad_claude::auth::Auth;
use ad_claude::launch::{self, Env};
use ad_codex::AccountService;
use ad_codex::server::{AppServer, ServerEvent};
use anyhow::{Context as _, anyhow, bail};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;

use crate::claude::ClaudeOptions;
use crate::instance::{read_json, write_json};

/// The old app's file name and keys.
const FILE: &str = "skill-translations.json";
const CLAUDE_MODEL: &str = "haiku";
const CODEX_MODEL: &str = "gpt-6-luna";
const EFFORT: &str = "low";
const TIMEOUT: Duration = Duration::from_secs(90);
/// The most that one press translates.
const BATCH_MAX: usize = 40;
/// A batch is one reply the model must keep in order: a small one rarely drifts, and a
/// failed one costs only itself, since the finished ones are saved.
const CHUNK: usize = 10;
const ATTEMPTS: u32 = 2;
const TEXT_MAX: usize = 600;
const SYSTEM: &str = "You translate software tool descriptions into natural Japanese.";
const BAD_REPLY: &str = "翻訳結果の形式が正しくありません";
const CODEX_SIGN_IN: &str =
    "Codex にサインインしていません。設定 → アカウントでサインインしてください。";

/// Without a schema Haiku sometimes answers around the array (a code fence, a remark, a
/// missing item), which made translating fail at random.
fn schema() -> Value {
    json!({
        "type": "object",
        "properties": { "translations": { "type": "array", "items": { "type": "string" } } },
        "required": ["translations"],
        "additionalProperties": false,
    })
}

fn prompt_for(texts: &[String]) -> String {
    format!(
        "Translate each description in the JSON array below into Japanese. Keep names, \
         commands, file names, code and URLs unchanged. Return the translations in the same \
         count and order.\n\n{}",
        json!(texts)
    )
}

fn key_of(text: &str) -> String {
    let mut key: String = Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    key.truncate(24);
    key
}

/// Whether there are words and none of them Japanese (kana or kanji).
fn needs_translation(text: &str) -> bool {
    !text.trim().is_empty()
        && !text
            .chars()
            .any(|c| matches!(c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}'))
}

/// The translations of a reply, which must be one per description.
fn check(translations: &Value, count: usize) -> anyhow::Result<Vec<String>> {
    let list: Option<Vec<String>> = translations.as_array().and_then(|list| {
        list.iter()
            .map(|entry| {
                let text = entry.as_str()?.trim();
                (!text.is_empty()).then(|| text.to_string())
            })
            .collect()
    });
    list.filter(|list| list.len() == count).context(BAD_REPLY)
}

/// The model the user picked for a run.
#[derive(Clone, Copy, Debug)]
pub enum Engine {
    Haiku,
    Luna,
}

impl Engine {
    pub fn parse(name: Option<&str>) -> anyhow::Result<Engine> {
        match name {
            None | Some("haiku") => Ok(Engine::Haiku),
            Some("luna") => Ok(Engine::Luna),
            Some(_) => bail!("翻訳に使うモデルが正しくありません"),
        }
    }
}

/// How one batch is sent, after the checks the model needs.
enum Ask<'a> {
    Claude { program: PathBuf, env: Env },
    Codex(&'a AccountService),
}

pub struct Translator {
    file: PathBuf,
    /// The folder Claude Code is started in: nothing of a project is there.
    cwd: PathBuf,
    claude: ClaudeOptions,
    /// One run at a time.
    running: tokio::sync::Mutex<()>,
}

impl Translator {
    pub fn new(home: &Path, claude: ClaudeOptions) -> Self {
        Translator {
            file: home.join(FILE),
            cwd: home.join("runtime-cwd"),
            claude,
            running: tokio::sync::Mutex::new(()),
        }
    }

    /// Where Claude Code is run, made if need be: how it pays can depend on the folder, so
    /// the sign-in shown to the user is looked at here.
    pub fn claude_folder(&self) -> anyhow::Result<PathBuf> {
        std::fs::create_dir_all(&self.cwd).context("作業フォルダを作れません")?;
        Ok(self.cwd.clone())
    }

    /// The saved translations. A damaged file counts as none: it only costs doing it again.
    fn saved(&self) -> BTreeMap<String, String> {
        read_json(&self.file).unwrap_or_default()
    }

    /// Adds `descriptionJa` and `translatable` to the rows of `skills.overview`.
    pub fn annotate(&self, rows: &mut Value) {
        let saved = self.saved();
        for row in rows.as_array_mut().into_iter().flatten() {
            let description = row["description"].as_str().unwrap_or_default();
            let found = saved.get(&key_of(description));
            let translatable = found.is_none() && needs_translation(description);
            row["translatable"] = translatable.into();
            if let Some(japanese) = found {
                row["descriptionJa"] = japanese.as_str().into();
            }
        }
    }

    /// Translates the descriptions that have no saved translation; how many were added.
    pub async fn translate(
        &self,
        descriptions: Vec<String>,
        engine: Engine,
        consent: &Arc<Auth>,
        codex: &AccountService,
    ) -> anyhow::Result<usize> {
        let _one = self.running.lock().await;
        let saved = self.saved();
        let mut seen = HashSet::new();
        let pending: Vec<String> = descriptions
            .into_iter()
            .filter(|text| {
                needs_translation(text)
                    && !saved.contains_key(&key_of(text))
                    && seen.insert(text.clone())
            })
            .take(BATCH_MAX)
            .collect();
        if pending.is_empty() {
            return Ok(0);
        }
        let ask = match engine {
            Engine::Haiku => self.claude_ready(consent).await?,
            Engine::Luna => Ask::Codex(codex),
        };
        let mut added = 0;
        for chunk in pending.chunks(CHUNK) {
            let texts: Vec<String> = chunk
                .iter()
                .map(|text| text.chars().take(TEXT_MAX).collect())
                .collect();
            let translated = self.attempt(&ask, &texts).await?;
            // Read again: only what this run adds is its own to write.
            let mut latest = self.saved();
            for (text, japanese) in chunk.iter().zip(translated) {
                latest.insert(key_of(text), japanese);
            }
            write_json(&self.file, &latest).context("翻訳を保存できませんでした")?;
            added += chunk.len();
        }
        Ok(added)
    }

    async fn attempt(&self, ask: &Ask<'_>, texts: &[String]) -> anyhow::Result<Vec<String>> {
        let prompt = prompt_for(texts);
        for attempt in 1.. {
            let reply = match ask {
                Ask::Claude { program, env } => self.ask_claude(program, env, &prompt).await,
                Ask::Codex(account) => ask_codex(account, &prompt).await,
            };
            match reply.and_then(|translations| check(&translations, texts.len())) {
                Err(error) if attempt < ATTEMPTS && error.to_string() == BAD_REPLY => {}
                done => return done,
            }
        }
        unreachable!("the last attempt returns")
    }

    async fn claude_ready(&self, consent: &Arc<Auth>) -> anyhow::Result<Ask<'static>> {
        let mut env = (self.claude.environment)();
        let program = (self.claude.find_claude)(&env)
            .context("Claude Code（claude コマンド）が見つかりません")?;
        env.remove_session_markers();
        let folder = self.claude_folder()?;
        if let Some(problem) = consent.problem(&folder).await {
            bail!(problem);
        }
        Ok(Ask::Claude { program, env })
    }

    async fn ask_claude(&self, claude: &Path, env: &Env, prompt: &str) -> anyhow::Result<Value> {
        let schema = schema().to_string();
        let args = [
            "-p",
            "--output-format",
            "json",
            "--model",
            CLAUDE_MODEL,
            "--effort",
            EFFORT,
            "--tools",
            "",
            "--no-session-persistence",
            "--disable-slash-commands",
            "--system-prompt",
            SYSTEM,
            "--json-schema",
            &schema,
        ]
        .map(String::from)
        .to_vec();
        let command = launch::command_for(claude, args, env, &|file| file.is_file())
            .map_err(|why| anyhow!(why))?;
        let mut run = tokio::process::Command::new(&command.program);
        run.args(&command.args)
            .current_dir(&self.cwd)
            .env_clear()
            .envs(env.clone().into_entries())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        run.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        let mut child = run.spawn().context("Claude Code を起動できませんでした")?;
        let mut stdin = child.stdin.take().context("no stdin of Claude Code")?;
        let answered = async move {
            // A claude that ended without reading says why by how it ended.
            let _ = stdin.write_all(prompt.as_bytes()).await;
            drop(stdin);
            child.wait_with_output().await
        };
        // Dropping it on a timeout ends claude.
        let output = tokio::time::timeout(TIMEOUT, answered)
            .await
            .map_err(|_| anyhow!("翻訳がタイムアウトしました"))??;
        if !output.status.success() {
            let said = String::from_utf8_lossy(&output.stderr);
            let said = said.trim();
            let tail: String = said
                .chars()
                .skip(said.chars().count().saturating_sub(2000))
                .collect();
            match tail.is_empty() {
                true => bail!("翻訳に失敗しました: {}", output.status),
                false => bail!("翻訳に失敗しました: {tail}"),
            }
        }
        let reply: Value =
            serde_json::from_slice(&output.stdout).map_err(|_| anyhow!(BAD_REPLY))?;
        Ok(reply["structured_output"]["translations"].clone())
    }
}

async fn ask_codex(account: &AccountService, prompt: &str) -> anyhow::Result<Value> {
    let server = account.server.clone();
    let _lease = server.lease().await?;
    if !account.read().await?.signed_in {
        bail!(CODEX_SIGN_IN);
    }
    if !has_model(&server).await? {
        bail!("Codex でモデル {CODEX_MODEL} を使えません");
    }
    let started = server
        .request(
            "thread/start",
            json!({
                "model": CODEX_MODEL,
                "cwd": ad_codex::home::empty_cwd(server.home()).to_string_lossy(),
                "approvalPolicy": "never", "sandbox": "read-only", "ephemeral": true,
                // In place of the instructions of this server, which only draws.
                "baseInstructions": SYSTEM,
                "serviceName": "agent_desk_text",
            }),
        )
        .await?;
    let thread = started["thread"]["id"]
        .as_str()
        .context("Codex が会話を開けませんでした")?
        .to_string();
    let said = codex_turn(&server, &thread, prompt).await;
    if let Err(error) = server
        .request("thread/unsubscribe", json!({ "threadId": thread }))
        .await
    {
        tracing::debug!("cannot leave the translation conversation: {error}");
    }
    let reply: Value = serde_json::from_str(&said?).map_err(|_| anyhow!(BAD_REPLY))?;
    Ok(reply["translations"].clone())
}

async fn has_model(server: &AppServer) -> anyhow::Result<bool> {
    let mut cursor = Value::Null;
    // The list comes in pages; no account has this many.
    for _ in 0..20 {
        let mut params = json!({ "includeHidden": false });
        if !cursor.is_null() {
            params["cursor"] = cursor;
        }
        let page = server.request("model/list", params).await?;
        let mut models = page["data"].as_array().into_iter().flatten();
        if models.any(|model| model["model"] == CODEX_MODEL) {
            return Ok(true);
        }
        cursor = page["nextCursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    Ok(false)
}

/// What the model said in one turn of `thread`.
async fn codex_turn(server: &Arc<AppServer>, thread: &str, prompt: &str) -> anyhow::Result<String> {
    let mut events = server.subscribe();
    let mut turn_id = None;
    let turn = async {
        let reply = server
            .request(
                "turn/start",
                json!({
                    "threadId": thread, "effort": EFFORT, "outputSchema": schema(),
                    "input": [{ "type": "text", "text": prompt, "text_elements": [] }],
                }),
            )
            .await?;
        turn_id = reply["turn"]["id"].as_str().map(str::to_string);
        let mut said = String::new();
        loop {
            let Some(ServerEvent::Notification { method, params }) = events.recv().await else {
                bail!("翻訳の途中で Codex が止まりました");
            };
            if params["threadId"] != thread {
                continue;
            }
            let item = &params["item"];
            if method == "item/completed"
                && item["type"] == "agentMessage"
                && params["turnId"].as_str() == turn_id.as_deref()
            {
                said = item["text"].as_str().unwrap_or_default().to_string();
            }
            if method == "turn/completed" {
                let ended = &params["turn"];
                if ended["status"] == "completed" {
                    return Ok(said);
                }
                bail!(
                    "翻訳に失敗しました: {}",
                    ended["error"]["message"]
                        .as_str()
                        .unwrap_or("返答がありません")
                );
            }
        }
    };
    let outcome = tokio::time::timeout(TIMEOUT, turn)
        .await
        .unwrap_or_else(|_| Err(anyhow!("翻訳がタイムアウトしました")));
    // A turn that did not end by itself would go on using the allowance.
    if outcome.is_err()
        && let Some(turn) = turn_id
        && let Err(error) = server
            .request(
                "turn/interrupt",
                json!({ "threadId": thread, "turnId": turn }),
            )
            .await
    {
        tracing::debug!("cannot interrupt the translation turn: {error}");
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_descriptions_without_japanese_are_translated() {
        assert!(needs_translation("Reviews code"));
        assert!(needs_translation("Überprüft den Code"));
        for text in ["コードを確認する", "確認 (review)", "れびゅー", "  "] {
            assert!(!needs_translation(text), "{text}");
        }
    }

    #[test]
    fn keys_are_the_old_apps() {
        // createHash('sha256').update('about notes').digest('hex').slice(0, 24)
        assert_eq!(key_of("abc"), "ba7816bf8f01cfea414140de");
    }

    #[test]
    fn a_reply_needs_one_translation_each() {
        assert_eq!(check(&json!([" あ ", "い"]), 2).unwrap(), ["あ", "い"]);
        for bad in [
            json!(["あ"]),
            json!(["あ", "  "]),
            json!(["あ", 1]),
            json!("あ"),
            Value::Null,
        ] {
            assert_eq!(check(&bad, 2).unwrap_err().to_string(), BAD_REPLY, "{bad}");
        }
    }
}
