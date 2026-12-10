//! A run's start: the start screen's request, the parent's brief and the worker's launch.
//! The rest of its life is in `finish` (the worker's end, the check and the diff),
//! `delivery` (the report back to the parent) and `actions` (what the user does to it).

use std::sync::Arc;
use std::time::Duration;

use ad_claude::auth::Confirmation;
use ad_config::settings::TaskPreset;
use ad_core::CancellationToken;
use anyhow::{anyhow, bail};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use super::git::TooLarge;
use super::model::{Baseline, Kind, Phase, Run, Source, SourceKind, WorkerKind};
use super::protocol;
use super::source::{BAD_SOURCE, ParentTurn};
use super::verify::{self, Check, SNAPSHOT_TIMEOUT};
use super::{CLOSING, Presets, source_key};
use crate::app::App;
use crate::teams::{add_scores, effort_supported, levels_in, workflow_effort};

const BAD_REQUEST: &str = "委託の要求が不正です";
const BAD_SETTINGS: &str = "委託の設定が不正です";
const OLD_CHECKS: &str = "登録済みの検証コマンドは使えなくなりました。画面を読み込み直し、検証コマンドを入力してください";
const CHOOSE_WORKER: &str = "開始画面で担当モデルを選択してください";
const CHOOSE_MODEL: &str = "モデルを選び直してください";
const AGY_FULL_ACCESS: &str =
    "Antigravity は作業フォルダーの外にも書き込めます。フルアクセスを選んでから始めてください。";
const NOT_INDEPENDENT: &str = "独立レビューには実装とは別のモデルを選択してください";
/// The conversation of an AGY task is never handed to DeepSeek's models, whichever way they
/// are reached: the brief is written from that conversation.
const AGY_NO_DEEPSEEK: &str = "Antigravity のタスクの会話は DeepSeek 系へ渡せないため、担当・レビューに使えません。モデルを選び直してください。";
/// An AGY task on AGY's own default: the app does not know that model, so an AGY reviewer
/// could be the very model it is meant to check.
const AGY_DEFAULT_UNKNOWN: &str = "Antigravity のタスクの既定モデルは確かめられないため、Antigravity のモデルでは独立レビューできません。このタスクのモデルを選んでから始めてください。";
const CHANGED_GP: &str = "元のGPタスクが変更されました。確認してから開始してください。";
const CHANGED_AGY: &str = "元のAGタスクが変更されました。確認してから開始してください。";
const SETTINGS_CHANGED: &str = "担当の設定が更新されました。表示を確認し、新しく開始してください。";
const NO_ANSWER: &str = "対応する親の正常な最終回答を確認できません。自動起動しません。";
const SESSION_CHANGED: &str = "元セッションが変更されました。起動しません。";
const INSTRUCTION_MAX: usize = 8000;
const COMMAND_MAX: usize = 4000;
/// How long the parent's answer is looked for: a conversation file may lag behind its
/// turn's end.
const ANSWER_WAITS_MS: [u64; 4] = [0, 100, 400, 1000];
/// Without a check, a folder that takes longer than this to read is not recorded.
const UNCHECKED_SNAPSHOT: Duration = Duration::from_secs(10);
const CLAUDE_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const CLAUDE_ALIASES: [&str; 3] = ["opus", "sonnet", "haiku"];

/// `preset.create`.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StartRequest {
    pub request_id: String,
    pub source: Value,
    pub kind: String,
    pub instruction: String,
    pub permission_mode: Option<String>,
    pub browser: bool,
    pub command: String,
    /// What an old page sends for checks registered with the removed eco mode.
    pub check_ids: Value,
    pub expected_model: Option<String>,
    pub expected_effort: Option<String>,
    /// `rpi`, `claude` or `agy`, on a review.
    pub harness: Option<String>,
    /// `opinion` or `fix`, on a review.
    pub review_mode: Option<String>,
    #[serde(skip)]
    pub auth: Option<Confirmation>,
}

/// A turn's price, or a Claude Code worker's price so far.
#[derive(Clone)]
pub(super) enum Score {
    Turn(Value),
    Total(Value),
}

/// A turn of a worker that ended.
#[derive(Clone)]
pub(super) struct WorkerEnd {
    pub done: bool,
    pub text: String,
    pub error: Option<String>,
    /// Calls were refused with nobody there to allow them.
    pub denied: bool,
    pub score: Option<Score>,
}

fn sha(value: &Value) -> String {
    Sha256::digest(value.to_string().as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(super) fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn is_request_id(id: &str) -> bool {
    id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn read_source(value: &Value) -> anyhow::Result<Source> {
    serde_json::from_value(value.clone()).map_err(|_| anyhow!(BAD_SOURCE))
}

/// The worker chosen for this start: of a review that names its harness, that harness's.
fn chosen_worker(
    presets: &std::collections::BTreeMap<String, TaskPreset>,
    kind: Kind,
    harness: Option<&str>,
) -> TaskPreset {
    let get = |role: &str| presets.get(role);
    let found = match (kind, harness) {
        (Kind::Delegate, _) => get("delegate"),
        (Kind::Review, None) => get("reviewSelected").or_else(|| get("review")),
        (Kind::Review, Some(harness)) => {
            let role = match harness {
                "claude" => "reviewClaude",
                "agy" => "reviewAgy",
                _ => "reviewRpi",
            };
            // From before there was one per harness: the one review model, if it fits.
            get(role).or_else(|| {
                get("review").filter(|legacy| {
                    legacy
                        .model
                        .as_deref()
                        .is_some_and(|model| harness_of(model) == harness)
                })
            })
        }
    };
    found.cloned().unwrap_or_default()
}

/// Which harness runs a worker's model.
pub(crate) fn harness_of(model: &str) -> &'static str {
    if model.starts_with("claude:") {
        "claude"
    } else if model.starts_with(crate::agy::PREFIX) {
        "agy"
    } else {
        "rpi"
    }
}

/// Whether a model is DeepSeek's, on its own API or through another service (its provider
/// or its ID names it: `["deepseek",…]`, `["command-code","deepseek/…"]`).
fn deepseek_family(model: &str) -> bool {
    model.to_ascii_lowercase().contains("deepseek")
}

/// Whether two model values are one model. AGY's levels of a model are one model: an
/// independent review may not take the level of the model it checks. Any other value is
/// compared as it is.
fn same_model(a: &str, b: &str) -> bool {
    match (
        a.strip_prefix(crate::agy::PREFIX),
        b.strip_prefix(crate::agy::PREFIX),
    ) {
        (Some(a), Some(b)) => {
            !a.is_empty() && ad_claude::agy::model_family(a) == ad_claude::agy::model_family(b)
        }
        _ => a == b,
    }
}

/// A worker's first message: the brief, and what the app checks at the end.
pub(super) fn first_message(run: &Run, kind: WorkerKind) -> anyhow::Result<String> {
    let checks = serde_json::to_string(&run.checks)?;
    let brief = run.brief.clone().unwrap_or_default();
    let prompt: Vec<String> = [
        // A Claude Code worker has them in its system prompt.
        match kind {
            WorkerKind::Thread => protocol::worker_instructions(run),
            WorkerKind::Claude => String::new(),
        },
        format!("依頼:\n{brief}"),
        run.recording_warning(),
        format!(
            "アプリが最後に実行する検証:\n{checks}\n未選択の場合は検証未実行です。自分で必要な確認は省略しないでください。"
        ),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect();
    Ok(prompt.join("\n\n"))
}

/// Refuses a model the pickers do not offer now.
pub(crate) fn validate_model(app: &App, model: &str) -> anyhow::Result<()> {
    if let Some(id) = model.strip_prefix(crate::agy::PREFIX) {
        // As an AGY leader is refused: past the plan's quota AGY would spend AI credits.
        return match app.agy.unusable(id).or_else(|| app.agy.credits_refusal()) {
            Some(why) => bail!(why),
            None => Ok(()),
        };
    }
    let Some(id) = model.strip_prefix("claude:") else {
        if app.setup.offers(model) {
            return Ok(());
        }
        bail!(CHOOSE_MODEL);
    };
    // Claude Code's own aliases always pass.
    if CLAUDE_ALIASES.contains(&id) {
        return Ok(());
    }
    let catalog = app.catalog();
    let found = catalog["models"].as_array().and_then(|models| {
        models
            .iter()
            .find(|entry| entry["provider"] == "anthropic" && entry["id"] == id)
    });
    let visible = app
        .backend
        .settings
        .get()
        .model_visibility
        .get(model)
        .copied();
    match found {
        Some(entry) if visible.unwrap_or(entry["retired"] != true) => Ok(()),
        _ => bail!(CHOOSE_MODEL),
    }
}

/// The reasoning levels of a worker's model; None when the catalog does not say.
pub(crate) fn worker_levels(catalog: &Value, model: &str) -> Option<Vec<String>> {
    // An Antigravity model's ID carries its level.
    if model.starts_with(crate::agy::PREFIX) {
        return Some(Vec::new());
    }
    let Some(id) = model.strip_prefix("claude:") else {
        return levels_in(catalog, model);
    };
    let known = levels_in(catalog, &json!(["anthropic", id]).to_string());
    Some(match known {
        None => CLAUDE_EFFORTS.map(str::to_string).to_vec(),
        Some(levels) => levels
            .into_iter()
            .filter(|level| CLAUDE_EFFORTS.contains(&level.as_str()))
            .collect(),
    })
}

pub(super) fn score_value(run_score: Option<&Value>, score: Score) -> Value {
    match score {
        Score::Total(total) => total,
        Score::Turn(turn) => add_scores(run_score.into_iter().chain([&turn])),
    }
}

impl Presets {
    /// `preset.inspect`: what the start screen shows of the parent.
    pub fn inspect(&self, source: &Value) -> anyhow::Result<Value> {
        let parent = self.parent(&read_source(source)?)?;
        Ok(json!({ "workspace": parent.workspace, "title": parent.title, "model": parent.model }))
    }

    /// Claude Code runs only on a sign-in the user agreed to.
    pub(super) async fn authorize(
        &self,
        workspace: &str,
        model: &str,
        confirmation: Option<&Confirmation>,
    ) -> anyhow::Result<()> {
        if !model.starts_with("claude:") {
            return Ok(());
        }
        let app = self.app()?;
        let folder = std::path::Path::new(workspace);
        if let Some(confirmation) = confirmation {
            app.teams.confirm_claude(folder, confirmation, None).await?;
        }
        match app.claude_auth.problem(folder).await {
            Some(problem) => bail!(problem),
            None => Ok(()),
        }
    }

    /// Stops the move to another phase if the run was stopped meanwhile.
    pub(super) fn advance(&self, id: &str, change: impl FnOnce(&mut Run)) -> anyhow::Result<()> {
        let mut state = self.lock();
        let closing = state.closing;
        match state.run_mut(id) {
            Some(run) if !closing && !run.cancelled => {
                change(run);
                Ok(())
            }
            _ => bail!(super::STOPPED),
        }
    }

    pub(super) async fn folder_hash(&self, run: &Run) -> anyhow::Result<String> {
        verify::source_hash(&run.workspace, SNAPSHOT_TIMEOUT, &CancellationToken::new()).await
    }

    /// `preset.create`.
    pub async fn create(self: &Arc<Self>, request: StartRequest) -> anyhow::Result<Value> {
        let claim = self.claiming.lock().await;
        if self.lock().closing {
            bail!(CLOSING);
        }
        // Never started without the check an old page asked for.
        if request
            .check_ids
            .as_array()
            .is_some_and(|ids| !ids.is_empty())
        {
            bail!(OLD_CHECKS);
        }
        let kind = match request.kind.as_str() {
            "delegate" => Kind::Delegate,
            "review" => Kind::Review,
            _ => bail!(BAD_REQUEST),
        };
        if !is_request_id(&request.request_id) {
            bail!(BAD_REQUEST);
        }
        let permission = request
            .permission_mode
            .as_deref()
            .unwrap_or("workspace-write");
        if units(&request.instruction) > INSTRUCTION_MAX
            || !["workspace-write", "danger-full-access"].contains(&permission)
        {
            bail!(BAD_SETTINGS);
        }
        let harness = request.harness.as_deref();
        if harness.is_some_and(|h| kind != Kind::Review || !["rpi", "claude", "agy"].contains(&h)) {
            bail!("ハーネスの選択が不正です");
        }
        let review_mode = request.review_mode.as_deref();
        if review_mode.is_some_and(|m| kind != Kind::Review || !["opinion", "fix"].contains(&m)) {
            bail!("レビュー方法が不正です");
        }
        let opinion = review_mode == Some("opinion");
        if opinion && (request.browser || !request.command.is_empty()) {
            bail!("意見を聞く場合は検証コマンドを指定できません");
        }
        let source = read_source(&request.source)?;
        let fingerprint = sha(&json!({
            "source": source, "kind": kind, "instruction": request.instruction,
            "permissionMode": permission, "browser": request.browser,
            "command": request.command, "expectedModel": request.expected_model,
            "expectedEffort": request.expected_effort, "harness": request.harness,
            "reviewMode": request.review_mode,
        }));
        let known = self
            .lock()
            .runs
            .iter()
            .find(|run| run.request_id == request.request_id)
            .map(|run| (run.fingerprint.clone(), run.summary()));
        if let Some((earlier, summary)) = known {
            if earlier != fingerprint {
                bail!("同じ要求IDに異なる設定は使えません");
            }
            return Ok(json!({ "run": summary }));
        }
        let parent = self.parent(&source)?;
        parent.assert_free()?;
        let app = self.app()?;
        let config = chosen_worker(&app.backend.settings.get().task_presets, kind, harness);
        let Some(model) = config.model.filter(|model| !model.is_empty()) else {
            bail!(CHOOSE_WORKER);
        };
        if source.kind == SourceKind::Agy && deepseek_family(&model) {
            bail!(AGY_NO_DEEPSEEK);
        }
        // Claude Code and Antigravity run unsandboxed: their workers have full access.
        let cli = harness_of(&model) != "rpi";
        if harness.is_some_and(|harness| harness != harness_of(&model)) {
            bail!("選択したハーネスのモデルを設定してください");
        }
        validate_model(&app, &model)?;
        if model.starts_with(crate::agy::PREFIX) {
            // A read-only opinion leans on limits checked on one version of agy; one that writes
            // reaches past the folder, so the user has to have chosen full access.
            if opinion {
                if let Some(why) = app.agy.read_only_refusal().await {
                    bail!(why);
                }
            } else if permission != "danger-full-access" {
                bail!(AGY_FULL_ACCESS);
            }
        }
        let levels = worker_levels(&app.catalog(), &model);
        let effort = workflow_effort(&config.effort.unwrap_or_default(), levels.as_deref());
        if !effort_supported(&effort, levels.as_deref()) {
            bail!("担当モデルの推論レベルを選び直してください");
        }
        let differs = |expected: &Option<String>, actual: &str| {
            expected
                .as_deref()
                .is_some_and(|expected| expected != actual)
        };
        if differs(&request.expected_model, &model) || differs(&request.expected_effort, &effort) {
            bail!(SETTINGS_CHANGED);
        }
        if kind == Kind::Review {
            // Independent only means: not a model that already worked on this task, the
            // parent itself or one of its delegates. A Claude Code or Codex parent on its own
            // default has no model the app knows, so its model is compared with nothing.
            let own = parent.model.clone().unwrap_or_default();
            // An AGY reviewer is judged against the parent's AGY model: on AGY's own default
            // the app cannot tell the two apart, so the user chooses the task's model first.
            if source.kind == SourceKind::Agy && own.is_empty() && harness_of(&model) == "agy" {
                bail!(AGY_DEFAULT_UNKNOWN);
            }
            let mut worked = vec![own.clone()];
            match source.kind {
                SourceKind::Terminal => worked.push(format!("claude:{own}")),
                SourceKind::Codex => worked.push(json!(["openai-codex", own]).to_string()),
                SourceKind::Agy => worked.push(format!("{}{own}", crate::agy::PREFIX)),
                SourceKind::Thread => {}
            }
            worked.extend(
                self.lock()
                    .runs
                    .iter()
                    .filter(|run| {
                        run.source == source
                            && run.kind == Kind::Delegate
                            && run.phase == Phase::Completed
                    })
                    .map(|run| run.model.clone()),
            );
            if worked.iter().any(|worked| same_model(worked, &model)) {
                bail!(NOT_INDEPENDENT);
            }
        }
        if units(&request.command) > COMMAND_MAX {
            bail!("検証の選択が不正です");
        }
        let command = request.command.trim();
        let checks: Vec<Check> = (!command.is_empty())
            .then(|| Check::typed(command))
            .into_iter()
            .collect();
        self.authorize(&parent.workspace, &model, request.auth.as_ref())
            .await?;
        // The check above took a while: the parent is looked at again.
        let current = self.parent(&source)?;
        current.assert_free()?;
        let changed = current.model != parent.model
            || current.session != parent.session
            || current.workspace != parent.workspace;
        if changed && source.kind == SourceKind::Codex {
            bail!(CHANGED_GP);
        }
        if changed && source.kind == SourceKind::Agy {
            bail!(CHANGED_AGY);
        }
        self.room(&parent.workspace, opinion, &source)?;

        let now = crate::teams::now_ms();
        let id = uuid::Uuid::new_v4().to_string();
        let permission = match (cli, opinion) {
            (true, _) => "danger-full-access",
            (false, true) => "read-only",
            (false, false) => permission,
        };
        let mut run = Run {
            id: id.clone(),
            request_id: request.request_id.clone(),
            fingerprint,
            source: source.clone(),
            source_session: parent.session,
            source_model: parent.model_in_use.or(parent.model),
            kind,
            title: parent.title,
            workspace: parent.workspace,
            model,
            effort,
            permission_mode: permission.to_string(),
            browser: request.browser,
            instruction: request.instruction.clone(),
            checks,
            review_mode: review_mode.map(str::to_string),
            phase: Phase::Preparing,
            created_at: now,
            updated_at: now,
            report: String::new(),
            source_gone: false,
            prepare_prompt: None,
            parent_turn_ids: Vec::new(),
            parent_turn_id: None,
            parent_report: None,
            brief: None,
            error: None,
            warning: None,
            snapshot_unavailable: None,
            diff_unavailable: None,
            baseline: None,
            record: None,
            contract: None,
            worker: None,
            score: None,
            result: None,
            replying: None,
            last_retry_key: None,
            verification: None,
            changed_files: None,
            patch: None,
            delivered_at: None,
            delivery_attempted: false,
            delivery_message_id: None,
            delivery_waiting: false,
            delivery_error: None,
            cancelled: false,
            submitted: false,
            unbriefed: true,
            extra: Map::new(),
        };
        run.prepare_prompt = Some(protocol::prepare_prompt(&run));
        // The parent's own step waits for the send below, however fast it answers.
        let lane = self.lane(&id);
        let step = lane.lock().await;
        {
            // The folder is taken before any wait; the parent's goal waits for the user.
            let mut state = self.lock();
            // Only a thread's goal is parked (`goal_parked` reads and clears thread keys). A
            // Codex or AGY key would stay for ever, so none is taken for them.
            if !matches!(source.kind, SourceKind::Codex | SourceKind::Agy) {
                state.held.insert(source_key(&source));
            }
            state.runs.push(run);
        }
        drop(claim);
        self.save(Some(&id)).await?;
        if let Err(error) = self.prepare(&id).await {
            self.needs_attention(&id, &error).await;
        }
        drop(step);
        Ok(json!({ "run": self.require(&id)?.summary() }))
    }

    /// Notes how the parent's conversation and the folder are, and asks for the brief.
    async fn prepare(&self, id: &str) -> anyhow::Result<()> {
        let run = self.require(id)?;
        let turns = self.parent_turns(&run.source).await?;
        self.edit(id, |run| {
            run.parent_turn_ids = turns.into_iter().map(|turn| turn.id).collect();
        });
        let timeout = match run.checks.is_empty() {
            true => UNCHECKED_SNAPSHOT,
            false => SNAPSHOT_TIMEOUT,
        };
        let read = verify::source_hash(&run.workspace, timeout, &CancellationToken::new()).await;
        if let Err(error) = read {
            // Recording what changed is optional: a large folder does not keep a run from
            // starting. A check the user asked for does need it.
            if !run.checks.is_empty() || error.downcast_ref::<TooLarge>().is_none() {
                return Err(error);
            }
            self.edit(id, |run| {
                run.snapshot_unavailable = Some(error.to_string());
                run.warning = Some(run.recording_warning());
            });
        }
        self.assert_live(id)?;
        // The review's independence was judged on the task's model then: a change stops the
        // run before its brief is asked, as a Codex task's change does.
        if run.source.kind == SourceKind::Agy && self.parent(&run.source)?.model != run.source_model
        {
            bail!(CHANGED_AGY);
        }
        let prompt = run.prepare_prompt.clone().unwrap_or_default();
        let turn = self.ask_parent(id, &run.source, &prompt).await?;
        self.edit(id, |run| run.parent_turn_id = turn);
        self.save(Some(id)).await
    }

    /// The parent's turn that answers this run's request, once it is the last one.
    async fn answer_of(&self, run: &Run) -> anyhow::Result<Option<ParentTurn>> {
        let prompt = run.prepare_prompt.as_deref().unwrap_or_default();
        for wait in ANSWER_WAITS_MS {
            tokio::time::sleep(Duration::from_millis(wait)).await;
            self.assert_live(&run.id)?;
            let mut turns = self.parent_turns(&run.source).await?;
            let matching: Vec<usize> = turns
                .iter()
                .enumerate()
                .filter(|(_, turn)| !run.parent_turn_ids.contains(&turn.id))
                .filter(|(_, turn)| match run.source.kind {
                    SourceKind::Thread => turn.message_id.as_deref() == Some(run.id.as_str()),
                    SourceKind::Codex | SourceKind::Agy => {
                        run.parent_turn_id.as_deref() == Some(turn.id.as_str())
                            && turn.text == prompt
                    }
                    SourceKind::Terminal => protocol::matches_prompt(&turn.text, prompt),
                })
                .map(|(at, _)| at)
                .collect();
            if let [at] = matching.as_slice()
                && *at + 1 == turns.len()
                && !turns[*at].running
            {
                return Ok(turns.pop());
            }
        }
        Ok(None)
    }

    pub(super) async fn parent_finished(&self, id: &str, failed: bool) -> anyhow::Result<()> {
        let Some(run) = self.get_run(id) else {
            return Ok(());
        };
        if run.phase != Phase::Preparing || run.cancelled {
            return Ok(());
        }
        let parent = self.parent(&run.source)?;
        if run.source_session.is_some() && parent.session != run.source_session {
            bail!(SESSION_CHANGED);
        }
        // Read again before the worker starts on the brief: the model may have changed since.
        if run.source.kind == SourceKind::Agy && parent.model != run.source_model {
            bail!(CHANGED_AGY);
        }
        self.edit(id, |run| {
            run.source_session = run.source_session.take().or(parent.session);
        });
        let turn = self.answer_of(&run).await?;
        // Read again: the hook may have reported while the answer was looked for.
        let submitted = run.source.kind != SourceKind::Terminal
            || self.get_run(id).is_some_and(|run| run.submitted);
        let turn = match turn {
            Some(turn) if !failed && turn.done && submitted => turn,
            _ => bail!(NO_ANSWER),
        };
        self.edit(id, |run| {
            run.parent_turn_id = Some(turn.id);
            run.parent_report = Some(turn.answer.clone());
        });
        let brief = protocol::parse_brief(&turn.answer, &run)?;
        self.edit(id, |run| run.brief = Some(brief.brief.clone()));
        if !brief.ready {
            self.advance(id, |run| {
                run.phase = Phase::NeedsAttention;
                run.error = Some(brief.questions);
            })?;
            return self.save(Some(id)).await;
        }
        self.launch(id).await
    }

    /// A snapshot of the folder; None, with why, when it is too large for one.
    pub(super) async fn capture(&self, id: &str, name: &str) -> anyhow::Result<Option<Baseline>> {
        let run = self.require(id)?;
        let name = format!("{id}/{name}");
        match self.checkpoints.snapshot(&run.workspace, &name).await {
            Ok(taken) => Ok(Some(taken)),
            Err(error) if error.downcast_ref::<TooLarge>().is_some() => {
                self.edit(id, |run| {
                    run.diff_unavailable = Some(error.to_string());
                    run.warning = Some(run.recording_warning());
                });
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    async fn launch(&self, id: &str) -> anyhow::Result<()> {
        self.assert_live(id)?;
        let run = self.require(id)?;
        let folder = self.dir.join("runs").join(id);
        tokio::fs::create_dir_all(&folder).await?;
        let baseline = match run.snapshot_unavailable {
            Some(_) => None,
            None => self.capture(id, "before").await?,
        };
        let record = folder.join("report.md").to_string_lossy().into_owned();
        let contract = folder.join("instructions.md");
        let brief = run.brief.clone().unwrap_or_default();
        tokio::fs::write(&contract, &brief).await?;
        self.edit(id, |run| {
            run.baseline = baseline;
            run.record = Some(record);
            run.contract = Some(contract.to_string_lossy().into_owned());
        });
        self.assert_live(id)?;
        validate_model(&*self.app()?, &run.model)?;
        let worker = self.create_worker(&run).await?;
        let kind = worker.kind;
        let made = worker.clone();
        if let Err(error) = self.advance(id, |run| {
            run.worker = Some(worker);
            run.phase = Phase::Running;
        }) {
            // Stopped while the worker was being made: the stop found no worker to stop, and
            // nothing would ever list this one (a task or a session that never got its turn).
            self.discard_worker(&made).await;
            return Err(error);
        }
        self.save(Some(id)).await?;
        let first = first_message(&self.require(id)?, kind)?;
        self.send_worker(id, &first, false).await?;
        self.handed_over(id, kind).await?;
        self.name_worker(&self.require(id)?).await
    }

    /// The first message was handed over. A task has it in its conversation now; a Claude
    /// Code run may still be refused before its conversation begins ([`Self::unbriefed`]).
    pub(super) async fn handed_over(&self, id: &str, kind: WorkerKind) -> anyhow::Result<()> {
        if kind == WorkerKind::Claude {
            return Ok(());
        }
        self.edit(id, |run| run.unbriefed = false);
        self.save(Some(id)).await
    }

    /// Whether the worker may not have its first message (`Run::unbriefed`).
    pub(super) fn unbriefed(&self, run: &Run) -> bool {
        let Some(worker) = run.worker.as_ref().filter(|_| run.unbriefed) else {
            return false;
        };
        match worker.kind {
            WorkerKind::Thread => true,
            WorkerKind::Claude => self.claude.started(&worker.id) == Some(false),
        }
    }

    /// Sends the worker back to unfinished work, unless nothing moved since the last time.
    pub(super) async fn retry_work(
        &self,
        id: &str,
        code: &str,
        reason: &str,
    ) -> anyhow::Result<()> {
        let run = self.require(id)?;
        let folder = match run.snapshot_unavailable {
            Some(_) => None,
            None => Some(self.folder_hash(&run).await?),
        };
        let key = sha(&json!({ "state": folder, "code": code }));
        if run.last_retry_key.as_ref() == Some(&key) {
            bail!("同じ未完了状態で進捗を確認できません: {reason}");
        }
        self.advance(id, |run| {
            run.last_retry_key = Some(key);
            run.phase = Phase::Running;
        })?;
        self.save(Some(id)).await?;
        let instruction = match run.reads_only() {
            true => "ファイルを変更せず、元の対象について意見を報告してください。",
            false => {
                "親への報告や別担当への委託で終えず、元の範囲・受け入れ条件を変えずに必要な修正・検証を行ってください。"
            }
        };
        let message = format!(
            "この同じ作業を完了してください。\n{reason}\n{instruction}指定の最終JSONを返してください。requestId: {id}"
        );
        self.send_worker(id, &message, false).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::BTreeMap;

    fn preset(model: &str) -> TaskPreset {
        TaskPreset {
            model: Some(model.into()),
            effort: None,
        }
    }

    #[test]
    fn an_agy_model_at_another_level_is_the_same_model() {
        assert!(same_model("agy:gemini-test-high", "agy:gemini-test-low"));
        assert!(same_model(
            "agy:claude-opus-5-5-low",
            "agy:claude-opus-5-5-high"
        ));
        // A name without a level is a model of its own, and a bare task model is no AGY model.
        assert!(!same_model(
            "agy:gemini-pro-orchestrator-neon",
            "agy:gemini-pro-orchestrator"
        ));
        assert!(!same_model("agy:", "agy:gemini-test-high"));
        assert!(!same_model("gemini-test-high", "agy:gemini-test-high"));
        assert!(!same_model("claude:opus", "claude:sonnet"));
        assert_eq!(
            ad_claude::agy::model_family("gemini-4-neon-xhigh"),
            "gemini-4-neon"
        );
        assert!(deepseek_family(
            r#"["command-code","deepseek/deepseek-v4-pro"]"#
        ));
        assert!(!deepseek_family(r#"["openai-codex","gpt-6-luna"]"#));
    }

    #[test]
    fn each_harness_has_its_own_review_model() {
        let mut saved = BTreeMap::from([
            ("delegate".to_string(), preset("d")),
            ("review".to_string(), preset("claude:opus")),
        ]);
        let chosen = |saved: &BTreeMap<String, TaskPreset>, kind, harness| {
            chosen_worker(saved, kind, harness).model
        };
        assert_eq!(chosen(&saved, Kind::Delegate, None).as_deref(), Some("d"));
        assert_eq!(
            chosen(&saved, Kind::Review, None).as_deref(),
            Some("claude:opus")
        );
        // The one review model of before counts only for the harness it fits.
        assert_eq!(
            chosen(&saved, Kind::Review, Some("claude")).as_deref(),
            Some("claude:opus")
        );
        assert_eq!(chosen(&saved, Kind::Review, Some("rpi")), None);
        saved.insert("reviewClaude".into(), TaskPreset::default());
        saved.insert("reviewSelected".into(), preset("s"));
        assert_eq!(chosen(&saved, Kind::Review, Some("claude")), None);
        assert_eq!(chosen(&saved, Kind::Review, None).as_deref(), Some("s"));
        assert_eq!(chosen(&saved, Kind::Review, Some("agy")), None);
        saved.insert("reviewAgy".into(), preset("agy:gemini-4-neon-high"));
        assert_eq!(
            chosen(&saved, Kind::Review, Some("agy")).as_deref(),
            Some("agy:gemini-4-neon-high")
        );
        assert_eq!(harness_of("agy:gemini-4-neon-high"), "agy");
        assert_eq!(harness_of(r#"["openai-codex","gpt-6-luna"]"#), "rpi");
    }
}
