//! What happens to a run, from the start screen to the report in the parent: the parent's
//! brief, the worker's turns, the check, the diff, and what the user does to it.

use std::io::Read as _;
use std::sync::Arc;
use std::time::Duration;

use ad_claude::auth::Confirmation;
use ad_config::settings::TaskPreset;
use ad_core::CancellationToken;
use anyhow::{Context as _, anyhow, bail};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use super::git::TooLarge;
use super::model::{Baseline, Kind, Phase, Replying, Run, Source, SourceKind, WorkerKind};
use super::protocol::{self, Status};
use super::source::{BAD_SOURCE, Busy, ParentTurn, Unsent};
use super::verify::{self, Check, SNAPSHOT_TIMEOUT, Verification};
use super::{CLOSING, Presets, lock, source_key};
use crate::app::App;
use crate::teams::{add_scores, effort_supported, levels_in, workflow_effort};

const BAD_REQUEST: &str = "委託の要求が不正です";
const BAD_SETTINGS: &str = "委託の設定が不正です";
const OLD_CHECKS: &str = "登録済みの検証コマンドは使えなくなりました。画面を読み込み直し、検証コマンドを入力してください";
const CHOOSE_WORKER: &str = "開始画面で担当モデルを選択してください";
const CHOOSE_MODEL: &str = "モデルを選び直してください";
const NOT_INDEPENDENT: &str = "独立レビューには実装とは別のモデルを選択してください";
const SETTINGS_CHANGED: &str = "担当の設定が更新されました。表示を確認し、新しく開始してください。";
const NO_ANSWER: &str = "対応する親の正常な最終回答を確認できません。自動起動しません。";
const SESSION_CHANGED: &str = "元セッションが変更されました。起動しません。";
const WORKER_FAILED: &str = "担当が正常に完了していないか、権限不足です。";
const ONLY_CHECKS_LEFT: &str =
    "登録コマンドだけの検証待ちではありません。担当の報告を確認してください。";
const CHECK_FAILED: &str = "検証に失敗しました。結果を確認して「続ける」で同じ担当へ戻せます。";
const CHANGED_AFTER_CHECK: &str = "検証後にソースが変更されました。再確認が必要です。";
const NOT_STARTED: &str = "担当の開始前です。元タスクで条件を確認し、新しく開始してください。";
const RESUMING: &str = "担当を再開中です。再開後にメッセージを送ってください。";
const SENDING: &str = "結果を送信中です。送信完了後に再開してください。";
const STILL_WORKING: &str = "担当が終了してから送信してください";
const NO_REPORT: &str = "担当からの報告はまだありません。結果画面で開始状況を確認してください。";
const SESSION_CHANGED_REPORT: &str = "元セッションが変更されました。結果を確認してください。";
const DELIVERY_UNKNOWN: &str =
    "前回の送信状態が不明です。元の会話を確認してください。自動では再送しません。";
const WAITING_FOR_PARENT: &str = "元タスクの作業が終わりしだい、自動で返送します";
const NO_EVIDENCE: &str = "資料が見つかりません";
const BAD_MESSAGE: &str = "メッセージが不正です";

const INSTRUCTION_MAX: usize = 8000;
const COMMAND_MAX: usize = 4000;
const MESSAGE_MAX: usize = 20_000;
const EVIDENCE_BYTES: u64 = 128_000;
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
    /// `dsh` or `claude`, on a review.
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

fn units(text: &str) -> usize {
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
            let claude = harness == "claude";
            let role = if claude { "reviewClaude" } else { "reviewDsh" };
            // From before there was one per harness: the one review model, if it fits.
            get(role).or_else(|| {
                get("review").filter(|legacy| {
                    legacy
                        .model
                        .as_ref()
                        .is_some_and(|model| model.starts_with("claude:") == claude)
                })
            })
        }
    };
    found.cloned().unwrap_or_default()
}

/// Refuses a model the pickers do not offer now.
pub(crate) fn validate_model(app: &App, model: &str) -> anyhow::Result<()> {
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

fn score_value(run_score: Option<&Value>, score: Score) -> Value {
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
    async fn authorize(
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
    fn advance(&self, id: &str, change: impl FnOnce(&mut Run)) -> anyhow::Result<()> {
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
        if harness.is_some_and(|h| kind != Kind::Review || !["dsh", "claude"].contains(&h)) {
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
        let claude = model.starts_with("claude:");
        if harness.is_some_and(|harness| claude != (harness == "claude")) {
            bail!("選択したハーネスのモデルを設定してください");
        }
        validate_model(&app, &model)?;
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
            // parent itself or one of its delegates.
            let own = parent.model.clone().unwrap_or_default();
            let mut worked = vec![own.clone()];
            match source.kind {
                SourceKind::Terminal => worked.push(format!("claude:{own}")),
                SourceKind::Codex => worked.push(json!(["openai-codex", own]).to_string()),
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
            if worked.contains(&model) {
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
        if source.kind == SourceKind::Codex
            && (current.model != parent.model
                || current.session != parent.session
                || current.workspace != parent.workspace)
        {
            bail!("元のGPタスクが変更されました。確認してから開始してください。");
        }
        self.room(&parent.workspace, opinion, &source)?;

        let now = crate::teams::now_ms();
        let id = uuid::Uuid::new_v4().to_string();
        let permission = match (claude, opinion) {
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
            extra: Map::new(),
        };
        run.prepare_prompt = Some(protocol::prepare_prompt(&run));
        // The parent's own step waits for the send below, however fast it answers.
        let lane = self.lane(&id);
        let step = lane.lock().await;
        {
            // The folder is taken before any wait; the parent's goal waits for the user.
            let mut state = self.lock();
            if source.kind != SourceKind::Codex {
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
                    SourceKind::Codex => {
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
    async fn capture(&self, id: &str, name: &str) -> anyhow::Result<Option<Baseline>> {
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
        self.advance(id, |run| {
            run.worker = Some(worker);
            run.phase = Phase::Running;
        })?;
        self.save(Some(id)).await?;
        let run = self.require(id)?;
        let checks = serde_json::to_string(&run.checks)?;
        let prompt: Vec<String> = [
            // A Claude Code worker has them in its system prompt.
            match kind {
                WorkerKind::Thread => protocol::worker_instructions(&run),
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
        self.send_worker(id, &prompt.join("\n\n"), false).await?;
        self.name_worker(&self.require(id)?).await
    }

    /// Sends the worker back to unfinished work, unless nothing moved since the last time.
    async fn retry_work(&self, id: &str, code: &str, reason: &str) -> anyhow::Result<()> {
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

    /// Whether the folder is as the user's reply found it.
    async fn unchanged(&self, run: &Run) -> bool {
        let before = run
            .replying
            .as_ref()
            .and_then(|reply| reply.source_hash.as_ref());
        match before {
            Some(before) if run.snapshot_unavailable.is_none() => {
                self.folder_hash(run).await.is_ok_and(|now| now == *before)
            }
            _ => false,
        }
    }

    async fn write_record(&self, run: &Run, text: &str) -> anyhow::Result<()> {
        let file = run.record.as_ref().context(NO_REPORT)?;
        tokio::fs::write(file, text).await?;
        Ok(())
    }

    pub(super) async fn worker_finished(&self, id: &str, end: WorkerEnd) -> anyhow::Result<()> {
        let Some(before) = self.get_run(id) else {
            return Ok(());
        };
        if before.phase != Phase::Running || before.cancelled {
            return Ok(());
        }
        self.edit(id, |run| {
            if let Some(score) = end.score {
                run.score = Some(score_value(run.score.as_ref(), score));
            }
            run.report = end.text.clone();
        });
        self.write_record(&before, &end.text).await?;
        if !end.done || end.denied {
            bail!(
                "{}",
                end.error
                    .filter(|error| !error.is_empty())
                    .unwrap_or_else(|| WORKER_FAILED.into())
            );
        }
        let run = self.require(id)?;
        let result = match protocol::parse_result(&end.text, &run) {
            Ok(result) => result,
            Err(error) => {
                // A reply that changed nothing is only talk: the result or the unfinished
                // state before it stands.
                if let Some(earlier) = run.replying.clone()
                    && self.unchanged(&run).await
                {
                    self.advance(id, |run| {
                        run.replying = None;
                        run.phase = earlier.phase;
                        run.error = earlier.error;
                        run.report = before.report.clone();
                    })?;
                    self.write_record(&run, &before.report).await?;
                    self.save(Some(id)).await?;
                    // The parent may have become free while the worker answered.
                    if run.delivery_waiting && earlier.phase == Phase::Completed {
                        self.auto_deliver(id).await?;
                    }
                    return Ok(());
                }
                return self
                    .retry_work(id, "invalid-result", &error.to_string())
                    .await;
            }
        };
        self.edit(id, |run| {
            // The reply gave a new result, which can be delivered once more.
            if run.replying.take().is_some() {
                run.forget_delivery();
            }
            run.result = Some(result.clone());
        });
        match result.status {
            Status::Blocked => {
                let remaining = match result.remaining.is_empty() {
                    true => String::new(),
                    false => format!("\n{}", result.remaining),
                };
                bail!("{}{remaining}", result.blocker);
            }
            Status::Continue => {
                let reason = match result.remaining.is_empty() {
                    true => "未完了の修正と検証を続けてください",
                    false => &result.remaining,
                };
                return self.retry_work(id, "unfinished", reason).await;
            }
            Status::Verify if run.checks.is_empty() || !result.blocker.is_empty() => {
                bail!(ONLY_CHECKS_LEFT)
            }
            Status::Verify | Status::Complete => {}
        }
        let verification = self.verify(id).await?;
        self.assert_live(id)?;
        self.edit(id, |run| run.verification = Some(verification.clone()));
        if verification.status == "failed" {
            let failed = verification
                .checks
                .iter()
                .find(|check| check.status != "passed");
            return match failed {
                Some(failed) if failed.check.auto_repair => {
                    let exit = failed.exit_code.map(|code| code.to_string());
                    let code = format!(
                        "check:{}:{}",
                        failed.check.id,
                        exit.unwrap_or_else(|| "null".into())
                    );
                    let reason = format!(
                        "アプリの検証が失敗しました。結果: {}\nログ: {}",
                        verification.record, failed.log
                    );
                    self.retry_work(id, &code, &reason).await
                }
                _ => Err(anyhow!(CHECK_FAILED)),
            };
        }
        if !["passed", "unverified"].contains(&verification.status.as_str()) {
            let why = verification
                .error
                .map(|error| format!("\n{error}"))
                .unwrap_or_default();
            bail!("検証を確定できません: {}{why}", verification.status);
        }
        self.complete(id, verification.end_hash).await
    }

    /// Runs the check the user typed; without one, only the folder's fingerprint is noted.
    async fn verify(&self, id: &str) -> anyhow::Result<Verification> {
        let cancel = CancellationToken::new();
        {
            // Both under one lock: a stop either keeps this from starting or ends it.
            let mut state = self.lock();
            if state.closing || state.run(id).is_none_or(|run| run.cancelled) {
                bail!(super::STOPPED);
            }
            if let Some(run) = state.run_mut(id) {
                run.phase = Phase::Verifying;
            }
            state.verifying.insert(id.to_string(), cancel.clone());
        }
        let result = async {
            self.save(Some(id)).await?;
            let run = self.require(id)?;
            if !run.checks.is_empty() {
                let dir = self.dir.join("verification");
                return verify::verify(&dir, id, &run.workspace, &run.checks, &cancel).await;
            }
            // With nothing to run there is no result that others' edits in a shared
            // folder could spoil.
            let hash = match run.snapshot_unavailable {
                Some(_) => None,
                None => Some(self.folder_hash(&run).await?),
            };
            let mut unverified = Verification::new(id, &run.workspace, "unverified");
            unverified.source_hash = hash.clone();
            unverified.end_hash = hash;
            unverified.skipped_reason = run.snapshot_unavailable.clone();
            unverified.record = self
                .dir
                .join("runs")
                .join(id)
                .join("verification.json")
                .to_string_lossy()
                .into_owned();
            unverified.save().await?;
            Ok(unverified)
        }
        .await;
        self.lock().verifying.remove(id);
        result
    }

    /// What the folder looks like now against how it was, and the end of the run.
    async fn complete(&self, id: &str, verified: Option<String>) -> anyhow::Result<()> {
        let run = self.require(id)?;
        let after = match run.baseline {
            Some(_) => self.capture(id, "after").await?,
            None => None,
        };
        let mut warnings = Vec::new();
        let mut changed = None;
        if let (Some(baseline), Some(after)) = (&run.baseline, after) {
            let mut omitted = baseline.omitted.clone();
            omitted.extend(after.omitted.clone());
            let diff = self
                .checkpoints
                .diff(&run.workspace, &baseline.commit, &after.commit, &omitted)
                .await?;
            let patch = self.dir.join("runs").join(id).join("changes.patch");
            tokio::fs::write(&patch, &diff.patch).await?;
            warnings.extend(diff.warning);
            changed = Some((diff.files, patch.to_string_lossy().into_owned()));
        }
        self.edit(id, |run| {
            match changed {
                Some((files, patch)) => {
                    run.changed_files = Some(files);
                    run.patch = Some(patch);
                    run.diff_unavailable = None;
                }
                None => {
                    run.changed_files = None;
                    run.patch = None;
                }
            }
            warnings.insert(0, run.recording_warning());
            warnings.retain(|warning| !warning.is_empty());
            run.warning = Some(warnings.join("\n")).filter(|warning| !warning.is_empty());
        });
        let run = self.require(id)?;
        if !run.checks.is_empty() && Some(self.folder_hash(&run).await?) != verified {
            bail!(CHANGED_AFTER_CHECK);
        }
        self.advance(id, |run| {
            if let Some(result) = &mut run.result
                && result.status == Status::Verify
            {
                result.status = Status::Complete;
                result.remaining = String::new();
                result
                    .summary
                    .push_str("\n\n登録されたアプリの検証が成功しました。");
            }
            run.phase = Phase::Completed;
            run.error = None;
        })?;
        self.save(Some(id)).await?;
        if run.reads_only() && !run.source_gone {
            self.auto_deliver(id).await?;
        }
        Ok(())
    }

    /// An opinion goes back by itself. A busy parent only postpones that, until its turn
    /// ends; anything else is left to the user.
    async fn auto_deliver(&self, id: &str) -> anyhow::Result<()> {
        let Err(error) = self.deliver_to_parent(id, true).await else {
            return Ok(());
        };
        let waiting = error.downcast_ref::<Busy>().is_some();
        let note = match waiting {
            true => WAITING_FOR_PARENT.to_string(),
            false => format!("自動返送できませんでした: {error:#}"),
        };
        let changed = self.edit(id, |run| {
            let new = run.delivery_error.as_ref() != Some(&note);
            if new {
                run.delivery_waiting = waiting;
                run.delivery_error = Some(note);
            }
            new
        });
        match changed {
            Some(true) => self.save(Some(id)).await,
            _ => Ok(()),
        }
    }

    /// The parent may be free again.
    pub(super) fn retry_delivery(self: &Arc<Self>, kind: SourceKind, task: &str) {
        let waiting = self.runs_where(|run| {
            run.delivery_waiting && run.source.kind == kind && run.source.id == task
        });
        for id in waiting {
            self.step(&id, |presets, id| async move {
                let due = presets
                    .get_run(&id)
                    .is_some_and(|run| run.delivery_waiting && run.phase == Phase::Completed);
                match due {
                    true => presets.auto_deliver(&id).await,
                    false => Ok(()),
                }
            });
        }
    }

    fn delivery_gate(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.lock()
            .deliveries
            .entry(id.to_string())
            .or_default()
            .clone()
    }

    /// `preset.deliver`: the user's own button.
    pub async fn deliver(&self, id: &str) -> anyhow::Result<Value> {
        self.deliver_to_parent(id, false).await
    }

    async fn deliver_to_parent(&self, id: &str, automatic: bool) -> anyhow::Result<Value> {
        // A second click waits for the first and finds the report delivered.
        let gate = self.delivery_gate(id);
        let _one = gate.lock().await;
        let run = self.require(id)?;
        if run.phase.active() {
            bail!(STILL_WORKING);
        }
        let summary = run.result.as_ref().map(|result| result.summary.as_str());
        let reported = !run.report.trim().is_empty()
            || summary.is_some_and(|summary| !summary.trim().is_empty());
        if run.worker.is_none() || !reported {
            bail!(NO_REPORT);
        }
        if run.delivered_at.is_some() {
            return Ok(json!({ "sent": true }));
        }
        let parent = self.parent(&run.source)?;
        parent.assert_free()?;
        if automatic && run.source_session.is_some() && parent.session != run.source_session {
            bail!(SESSION_CHANGED_REPORT);
        }
        // A report is one more message to the parent: refused only where the user's own
        // would be, and before the attempt is noted.
        self.guard_parent(&run.source)?;
        if run.delivery_attempted && run.source.kind != SourceKind::Thread {
            bail!(DELIVERY_UNKNOWN);
        }
        let message_id = run
            .delivery_message_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        self.edit(id, |run| {
            run.delivery_attempted = true;
            run.delivery_message_id = Some(message_id.clone());
        });
        self.save(Some(id)).await?;
        let sent = self
            .send_report(&run.source, report_text(&run), &message_id, automatic)
            .await;
        if let Err(error) = sent {
            // Nothing reached the parent, so sending again cannot repeat it.
            if error.downcast_ref::<Unsent>().is_some() {
                self.edit(id, |run| run.delivery_attempted = false);
                self.save(Some(id)).await?;
            }
            return Err(error);
        }
        self.edit(id, |run| {
            run.delivered_at = Some(crate::teams::now_ms());
            run.delivery_error = None;
            run.delivery_waiting = false;
        });
        self.save(Some(id)).await?;
        Ok(json!({ "sent": true }))
    }

    /// `preset.stop`.
    pub async fn stop(&self, id: &str) -> anyhow::Result<Value> {
        let (preparing, worker, source) = {
            let mut state = self.lock();
            let run = state.run_mut(id).context(super::NOT_FOUND)?;
            if !run.phase.active() || run.phase == Phase::Stopping {
                return Ok(json!({ "run": run.summary() }));
            }
            let preparing = run.phase == Phase::Preparing;
            run.cancelled = true;
            run.phase = Phase::Stopping;
            let stopping = (preparing, run.worker.clone(), run.source.clone());
            if let Some(cancel) = state.verifying.get(id) {
                cancel.cancel();
            }
            stopping
        };
        self.save(Some(id)).await?;
        if let Some(worker) = &worker {
            self.stop_worker(worker).await;
        }
        if preparing && let Err(error) = self.stop_parent(&source).await {
            tracing::warn!("cannot stop the parent of a preset run: {error:#}");
        }
        // The step under way ends first.
        drop(self.lane(id).lock().await);
        self.edit(id, |run| run.phase = Phase::Stopped);
        self.save(Some(id)).await?;
        Ok(json!({ "run": self.require(id)?.summary() }))
    }

    /// `preset.message`: into the worker's running turn, or as a reply once it stopped.
    pub async fn message(self: &Arc<Self>, id: &str, text: &str) -> anyhow::Result<Value> {
        let body = text.trim();
        if body.is_empty() || units(body) > MESSAGE_MAX {
            bail!(BAD_MESSAGE);
        }
        let run = self.require(id)?;
        if run.worker.is_some() && run.phase == Phase::Running {
            if run.cancelled {
                bail!(super::STOPPED);
            }
            self.steer_worker(&run, body).await?;
            return Ok(json!({ "run": self.require(id)?.summary() }));
        }
        self.resume_with(id, Some(body.to_string())).await
    }

    /// `preset.resume`.
    pub async fn resume(self: &Arc<Self>, id: &str) -> anyhow::Result<Value> {
        self.resume_with(id, None).await
    }

    /// Whether a stopped worker may go on: to continue its work, or with the user's reply.
    fn may_resume(&self, run: &Run, replying: bool) -> anyhow::Result<()> {
        if run.phase == Phase::Running {
            bail!(RESUMING);
        }
        // Only a reply may follow a finished result.
        let allowed = matches!(run.phase, Phase::NeedsAttention | Phase::Stopped)
            || replying && run.phase == Phase::Completed;
        if !allowed || run.worker.is_none() {
            bail!(NOT_STARTED);
        }
        Ok(())
    }

    async fn resume_with(
        self: &Arc<Self>,
        id: &str,
        reply: Option<String>,
    ) -> anyhow::Result<Value> {
        let _claim = self.claiming.lock().await;
        let run = self.require(id)?;
        self.may_resume(&run, reply.is_some())?;
        // A writer shares the parent's files, so going on waits for the parent; a reader
        // does not, and a reply never does.
        let waits_for_parent = reply.is_none() && !run.reads_only();
        let parent_ready = || -> anyhow::Result<()> {
            let parent = self.parent(&run.source)?;
            match waits_for_parent {
                true => parent.assert_free(),
                false => Ok(()),
            }
        };
        parent_ready()?;
        self.room(&run.workspace, run.reads_only(), &run.source)?;
        validate_model(&*self.app()?, &run.model)?;
        self.authorize(&run.workspace, &run.model, None).await?;
        // That took a while: looked at again.
        parent_ready()?;
        if self.lock().closing {
            bail!(CLOSING);
        }
        let gate = self.delivery_gate(id);
        let Ok(_no_delivery) = gate.try_lock() else {
            bail!(SENDING);
        };
        self.room(&run.workspace, run.reads_only(), &run.source)?;
        let run = self.require(id)?;
        self.may_resume(&run, reply.is_some())?;
        self.edit(id, |run| {
            match &reply {
                Some(_) => {
                    run.replying = Some(Replying {
                        phase: run.phase,
                        error: run.error.clone(),
                        source_hash: None,
                    });
                }
                None => {
                    run.replying = None;
                    // A new attempt gives a new result, not the last delivery again.
                    run.forget_delivery();
                }
            }
            run.cancelled = false;
            run.error = None;
            run.last_retry_key = None;
            run.phase = Phase::Running;
        });
        self.save(Some(id)).await?;
        self.step(id, move |presets, id| async move {
            if let Some(reply) = reply {
                return presets.send_worker(&id, &reply, true).await;
            }
            let run = presets.require(&id)?;
            let go_on = match run.reads_only() {
                true => "依頼を途中から再開し、ファイルを変更せず意見の報告を完了してください。",
                false => "依頼を途中から再開し、未完了の修正・検証を完了してください。",
            };
            let mut state = Map::new();
            if let Some(result) = &run.result {
                state.insert("error".into(), result.blocker.clone().into());
                state.insert("remaining".into(), result.remaining.clone().into());
            }
            if let Some(verification) = &run.verification {
                state.insert("verification".into(), json!(verification));
            }
            let message = format!(
                "{}\n{go_on}前回の状態:\n{}",
                protocol::worker_instructions(&run),
                Value::Object(state)
            );
            presets.send_worker(&id, &message, false).await
        });
        Ok(json!({ "run": self.require(id)?.summary() }))
    }

    /// The parent is gone: its runs stop, and their results stay to be read.
    pub(super) fn source_removed(self: &Arc<Self>, kind: SourceKind, task: &str) {
        let found = self.runs_where(|run| run.source.kind == kind && run.source.id == task);
        for id in found {
            let active = self.edit(&id, |run| {
                run.source_gone = true;
                run.phase.active()
            });
            if active != Some(true) {
                self.save_soon(Some(id));
                continue;
            }
            let presets = self.clone();
            tokio::spawn(async move {
                if let Err(error) = presets.stop(&id).await {
                    tracing::warn!("cannot stop a preset run: {error:#}");
                }
            });
        }
    }

    /// `preset.get`.
    pub async fn get(&self, id: &str) -> anyhow::Result<Value> {
        let run = self.require(id)?;
        let turns = self.worker_turns(&run).await;
        Ok(json!({ "run": run.full(), "turns": turns }))
    }

    /// `preset.evidence`: the beginning of a run's report, diff or check log.
    pub async fn evidence(
        &self,
        id: &str,
        kind: &str,
        index: Option<u64>,
    ) -> anyhow::Result<Value> {
        let run = self.require(id)?;
        let file = match kind {
            "report" => run.record.clone(),
            "patch" => run.patch.clone(),
            "original" => run
                .extra
                .get("originalPatch")
                .and_then(Value::as_str)
                .map(str::to_string),
            "check" => run.verification.as_ref().and_then(|verification| {
                let at = usize::try_from(index?).ok()?;
                Some(verification.checks.get(at)?.log.clone())
            }),
            _ => None,
        };
        let file = file.filter(|file| !file.is_empty()).context(NO_EVIDENCE)?;
        tokio::task::spawn_blocking(move || {
            let open = std::fs::File::open(&file).context(NO_EVIDENCE)?;
            let size = open.metadata()?.len();
            let mut bytes = Vec::new();
            open.take(EVIDENCE_BYTES).read_to_end(&mut bytes)?;
            Ok(json!({
                "text": String::from_utf8_lossy(&bytes),
                "truncated": size > bytes.len() as u64,
                "file": file,
            }))
        })
        .await?
    }

    /// The runs of a test, as saved.
    #[doc(hidden)]
    pub fn saved_run(&self, id: &str) -> Option<Value> {
        lock(&self.state)
            .run(id)
            .and_then(|run| serde_json::to_value(run).ok())
    }
}

/// The message a run's report goes back to its parent as.
fn report_text(run: &Run) -> String {
    let opinion = run.reads_only();
    let opinion_report = match opinion {
        true => protocol::strip_blocks(&run.report).trim().to_string(),
        false => String::new(),
    };
    let report = [
        opinion_report.as_str(),
        run.result
            .as_ref()
            .map_or("", |result| result.summary.as_str()),
        &run.report,
    ]
    .into_iter()
    .find(|text| !text.is_empty())
    .unwrap_or_default();
    let limit = if opinion { 12_000 } else { 5000 };
    let shown: String = report.chars().take(limit).collect();
    let more = match shown.len() < report.len() {
        true => "\n（報告を省略。全文は資料を参照）",
        false => "",
    };
    let status = run
        .verification
        .as_ref()
        .map_or("未実行", |verification| &verification.status);
    let warning = match &run.warning {
        Some(warning) if !warning.is_empty() => format!("\n注意: {warning}"),
        _ => String::new(),
    };
    let unfinished = [
        run.error.as_deref(),
        run.result.as_ref().map(|result| result.remaining.as_str()),
    ]
    .into_iter()
    .flatten()
    .find(|text| !text.is_empty())
    .unwrap_or("なし");
    let patch = match &run.patch {
        Some(patch) if !opinion => format!("\n修正差分: {patch}"),
        _ => String::new(),
    };
    let closing = match opinion {
        true => {
            "\nこれは別担当の意見です。会話の文脈に沿って検討し、利用者の明示的な依頼なく実装・修正を始めないでください。"
        }
        false => {
            "\nこれは担当の報告です。未検証事項を成功とみなさず、必要に応じて確認してください。"
        }
    };
    format!(
        "[Agent Desk: {}の結果 / {}]\n状態: {}\n検証: {status}{warning}\n{shown}{more}\n未完了: {unfinished}\n資料: {}{patch}{closing}",
        run.kind.label(),
        run.id,
        run.phase.name(),
        run.record.as_deref().unwrap_or("担当開始前"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presets::model::tests::run;
    use crate::presets::protocol::Outcome;
    use std::collections::BTreeMap;

    fn preset(model: &str) -> TaskPreset {
        TaskPreset {
            model: Some(model.into()),
            effort: None,
        }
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
        assert_eq!(chosen(&saved, Kind::Review, Some("dsh")), None);
        saved.insert("reviewClaude".into(), TaskPreset::default());
        saved.insert("reviewSelected".into(), preset("s"));
        assert_eq!(chosen(&saved, Kind::Review, Some("claude")), None);
        assert_eq!(chosen(&saved, Kind::Review, None).as_deref(), Some("s"));
    }

    #[test]
    fn a_report_says_what_it_is_and_is_cut_when_long() {
        let mut run = run(Kind::Delegate, None);
        run.phase = Phase::Completed;
        run.result = Some(Outcome {
            status: Status::Complete,
            summary: "あ".repeat(6000),
            remaining: String::new(),
            blocker: String::new(),
        });
        run.patch = Some("c.patch".into());
        let text = report_text(&run);
        assert!(text.starts_with(&format!(
            "[Agent Desk: 子に委託の結果 / {}]\n状態: completed\n検証: 未実行\n",
            run.id
        )));
        assert!(text.contains(&format!(
            "{}\n（報告を省略。全文は資料を参照）",
            "あ".repeat(5000)
        )));
        assert!(text.contains(
            "\n未完了: なし\n資料: 担当開始前\n修正差分: c.patch\nこれは担当の報告です。"
        ));

        let mut opinion = super::tests::opinion();
        opinion.report = "見解です。\n```task-preset\n{\"a\":1}\n```".into();
        let text = report_text(&opinion);
        assert!(text.contains("\n見解です。\n未完了: なし"), "{text}");
        assert!(!text.contains("修正差分") && text.contains("これは別担当の意見です。"));
    }

    fn opinion() -> Run {
        let mut opinion = run(Kind::Review, Some("opinion"));
        opinion.patch = Some("c.patch".into());
        opinion
    }
}
