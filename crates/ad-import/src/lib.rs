//! Bringing the old app's data into this app's data folder (docs/spec/features.md 段 8,
//! data-formats.md 4).
//!
//! The rules:
//! - Only when the user asks, from the folder they chose. Nothing in it is written,
//!   renamed, locked or moved aside.
//! - Running it again is safe: nothing is made twice, nothing of this app's is replaced,
//!   and what the user deleted here after an import is not brought back.
//! - A failure leaves this app's data as it was or complete: files appear only whole, and a
//!   task joins the list only after its files are written.
//! - Credentials are not copied unless the user asks for the API keys; sign-ins never are.
//! - Nothing is left out silently: what is not taken is listed with the reason.
//!
//! The caller (ad-server) adds tasks through [`TaskSink`], because the running server holds
//! the task list in memory: writing `threads.json` behind its back would be undone by its
//! next save. See the crate's README.

mod excluded;
mod files;
mod ledger;
mod paths;
mod report;
mod settings;
mod source;
mod tasks;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use ad_config::legacy::{self, LegacySettings};
use ad_config::settings::SettingsError;
use ad_config::{CredentialFile, Settings, SettingsStore};
use serde_json::Value;

pub use excluded::Excluded;
pub use files::{CopyReport, Names};
pub use report::{
    CredentialsReport, Preview, Problem, Progress, Report, SettingsOutcome, SettingsReport,
    SettingsState, Size, TaskCounts, TaskReport,
};
pub use source::{OldAppState, OldHome, default_old_home, looks_like_old_home};
pub use tasks::{ConvertedTask, session_name};

use files::{Copied, copy_folder, copy_new, copy_skills};
use ledger::{Ledger, TaskState};
use paths::PathMap;
use tasks::Kind;

/// Skills are put together here before they are moved into place.
const STAGING: &str = "import-staging";
/// How much of the old Claude Code instructions is shown.
const INSTRUCTIONS_SHOWN: usize = 20_000;

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("旧版のデータフォルダーを指定してください")]
    NotChosen,
    #[error("フォルダが見つかりません: {}", .0.display())]
    NoFolder(PathBuf),
    #[error("{} は、このアプリのデータフォルダーと重なっています。旧版のデータフォルダーを指定してください。", .0.display())]
    Overlap(PathBuf),
    #[error("{} は新版のデータフォルダーです。旧版のデータフォルダーを指定してください。", .0.display())]
    NewAppFolder(PathBuf),
    #[error("{} に旧版の Agent Desk のデータはありません。旧版のデータフォルダー（Windows では通常 %APPDATA%\\AgentDesk）を指定してください。", .0.display())]
    NotOldData(PathBuf),
    #[error(
        "旧版の Agent Desk が起動中です。書きかけのデータを写さないよう、旧版を終了してから取り込んでください。"
    )]
    OldAppRunning,
    #[error("取り込みの記録（{}）を読めません。重複や削除したものの復活を防ぐため、取り込みを中止しました。ファイルは変更していません。", .0.display())]
    Record(PathBuf),
    #[error("取り込みの記録（{}）を書けないため中止しました: {source}", path.display())]
    RecordWrite {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// The running server's task list. Called from a blocking thread.
pub trait TaskSink: Sync {
    /// Whether the list has a task of this ID.
    fn contains(&self, id: &str) -> bool;
    /// Whether files of a task of this ID or of this session are there.
    fn has_files(&self, id: &str, session: &str) -> bool;
    /// Writes the task's files, then adds it to the list. On failure the list is unchanged.
    fn add(&self, task: &ConvertedTask) -> Result<(), String>;
}

/// This app's data.
pub struct Target<'a> {
    pub home: &'a Path,
    pub my_pc: &'a Path,
    pub attachments: &'a Path,
    pub settings: &'a SettingsStore,
    pub credentials: &'a CredentialFile,
    pub tasks: &'a dyn TaskSink,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// Copy the API keys not set here yet. Off unless the user asks.
    pub api_keys: bool,
}

pub trait Monitor: Sync {
    fn step(&self, progress: Progress);
    /// Asked between files and tasks; the app stopping ends the import early.
    fn cancelled(&self) -> bool;
}

/// What both the preview and the import read first.
struct Gathered {
    entries: Vec<Value>,
    settings: Result<Option<LegacySettings>, String>,
    paths: PathMap,
    problems: Vec<String>,
}

fn gather(old: &OldHome, to: &Target) -> Gathered {
    let mut problems = Vec::new();
    let entries = tasks::read_index(old).unwrap_or_else(|error| {
        problems.push(format!(
            "旧版のタスクの一覧（threads.json）を{error}。通常タスクは取り込めません。"
        ));
        Vec::new()
    });
    let settings = legacy::read_settings(old.path(), to.home, &defaults(to))
        .map_err(|error| error.to_string());
    let mut saved: Vec<&str> = entries
        .iter()
        .filter_map(|entry| entry["workspace"].as_str())
        .collect();
    if let Ok(Some(found)) = &settings {
        let found = &found.settings;
        saved.extend(found.workspaces.iter().map(String::as_str));
        saved.extend(found.project_names.keys().map(String::as_str));
        saved.extend(found.project_colors.keys().map(String::as_str));
        saved.extend(found.last_workspace.as_deref());
    }
    let paths = PathMap::new(old, to.my_pc, saved.into_iter());
    Gathered {
        entries,
        settings,
        paths,
        problems,
    }
}

fn defaults(to: &Target) -> Settings {
    Settings::for_new_install(to.my_pc)
}

/// The tasks to import, and those left out with why.
fn sort_tasks(gathered: &Gathered) -> (Vec<&Value>, Vec<(Kind, &Value)>) {
    let mut seen = HashSet::new();
    let (mut ordinary, mut other) = (Vec::new(), Vec::new());
    for entry in &gathered.entries {
        let mut kind = tasks::classify(entry, &gathered.paths);
        if kind == Kind::Ordinary && !seen.insert(entry["id"].as_str()) {
            kind = Kind::Invalid;
        }
        match kind {
            Kind::Ordinary => ordinary.push(entry),
            kind => other.push((kind, entry)),
        }
    }
    (ordinary, other)
}

fn id_of(entry: &Value) -> &str {
    entry["id"].as_str().unwrap_or_default()
}

/// What an import from `old` would do now. Reads only.
pub fn preview(old: &OldHome, to: &Target) -> Result<Preview, ImportError> {
    let record = Ledger::load(to.home)?;
    let mut gathered = gather(old, to);
    let mut problems = std::mem::take(&mut gathered.problems);
    let (ordinary, other) = sort_tasks(&gathered);
    let mut counts = TaskCounts::default();
    for entry in &ordinary {
        let id = id_of(entry);
        if to.tasks.contains(id) {
            counts.already_present += 1;
        } else if record.tasks.get(id) == Some(&TaskState::Done) {
            counts.deleted += 1;
        } else {
            counts.to_import += 1;
        }
    }
    let excluded = excluded::excluded(old, &other, &mut problems);
    let settings = match &gathered.settings {
        _ if record.settings => SettingsState::Earlier,
        Ok(Some(_)) => SettingsState::Ready,
        Ok(None) => SettingsState::Missing,
        Err(error) => {
            problems.push(error.clone());
            SettingsState::Unreadable
        }
    };
    let (files, bytes) = files::measure(&old.join("my-pc"));
    Ok(Preview {
        source: old.path().to_string_lossy().into_owned(),
        old_app: old.running(),
        tasks: counts,
        settings,
        my_pc: Size { files, bytes },
        skills: files::skill_entries(&old.join("dsh-home/skills")),
        instructions: old.join("dsh-home/AGENTS.md").is_file(),
        credentials: old.join("dsh-home/.credentials.yaml").is_file(),
        excluded,
        problems,
    })
}

/// Imports from `old`. An error means nothing more was done; what was imported before it
/// stays complete, and running it again goes on.
pub fn run(
    old: &OldHome,
    to: &Target,
    options: Options,
    monitor: &dyn Monitor,
) -> Result<Report, ImportError> {
    if old.running() == OldAppState::Running {
        return Err(ImportError::OldAppRunning);
    }
    let mut record = Ledger::load(to.home)?;
    let mut gathered = gather(old, to);
    let mut report = Report {
        source: old.path().to_string_lossy().into_owned(),
        notes: std::mem::take(&mut gathered.problems),
        ..Report::default()
    };
    if old.running() == OldAppState::Unknown {
        report.notes.push(
            "旧版が起動中かどうかを確認できませんでした。起動中の場合は終了して、もう一度取り込んでください。".into(),
        );
    }
    let cancelled = || monitor.cancelled();
    let staging = to.home.join(STAGING);
    let _ = std::fs::remove_dir_all(&staging);

    monitor.step(Progress {
        phase: "files",
        done: 0,
        total: 0,
    });
    copy_files(old, to, &staging, &mut record, &mut report, &cancelled)?;
    let _ = std::fs::remove_dir_all(&staging);

    monitor.step(Progress {
        phase: "settings",
        done: 0,
        total: 0,
    });
    let earlier_settings = record.settings;
    let old_settings = prepare_settings(&gathered, &mut report);
    if !cancelled() {
        import_settings(
            to,
            &gathered,
            old_settings.as_ref(),
            &mut record,
            &mut report,
        )?;
    }

    let (ordinary, other) = sort_tasks(&gathered);
    let new_projects = import_tasks(
        old,
        to,
        &gathered.paths,
        &ordinary,
        &mut record,
        &mut report,
        monitor,
    )?;
    if earlier_settings
        && !new_projects.is_empty()
        && let Some(found) = &old_settings
    {
        let added = to.settings.mutate(|current| {
            settings::add_project_looks(current, found, &new_projects);
            Ok(())
        });
        if let Err(error) = added {
            report.settings.notes.push(error.to_string());
        }
    }

    monitor.step(Progress {
        phase: "credentials",
        done: 0,
        total: 0,
    });
    report.credentials = CredentialsReport {
        requested: options.api_keys,
        lines: Vec::new(),
    };
    if !cancelled() {
        import_credentials(old, to, options, old_settings.as_ref(), &mut report);
    }

    let no_instructions = old_settings
        .as_ref()
        .is_none_or(|found| found.custom_instruction_items.is_empty());
    if no_instructions {
        report.claude_instructions = legacy::claude_instructions_file(old.path())
            .ok()
            .flatten()
            .filter(|text| !text.trim().is_empty())
            .map(|text| text.chars().take(INSTRUCTIONS_SHOWN).collect());
    }
    report.excluded = excluded::excluded(old, &other, &mut report.notes);
    for folder in gathered.paths.other_my_pcs() {
        report.notes.push(format!(
            "タスクや設定が指していた別の場所の My PC（{folder}）は、このアプリの My PC に付け替えました。ファイルは選んだフォルダーの My PC から写しています。"
        ));
    }
    if old.running() == OldAppState::Running {
        report.notes.push(
            "取り込みの途中で旧版が起動しました。起動後の変更は含まれていないことがあります。終了してからもう一度取り込むと、足りないタスクを追加します。".into(),
        );
    }
    report.cancelled = cancelled();
    report.finished_at = ad_core::now_ms();
    Ok(report)
}

/// "My PC", the instructions for all agents and the skills.
fn copy_files(
    old: &OldHome,
    to: &Target,
    staging: &Path,
    record: &mut Ledger,
    report: &mut Report,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), ImportError> {
    let mut my_pc = CopyReport::new("My PC のファイル");
    copy_folder(
        &old.join("my-pc"),
        to.my_pc,
        "my-pc",
        &mut record.files,
        &mut my_pc,
        cancelled,
    );
    record.save_files()?;

    let mut instructions = CopyReport::new("全体向けの指示（AGENTS.md）");
    let source = old.join("dsh-home/AGENTS.md");
    if source.is_file() && !cancelled() {
        let target = to.home.join("AGENTS.md");
        if record.files.contains("instructions") && !target.exists() {
            instructions.not_restored += 1;
        } else {
            match copy_new(&source, &target) {
                Ok(Copied::Conflict) => instructions.conflicts.push("AGENTS.md"),
                Ok(copied) => {
                    if copied == Copied::New {
                        instructions.copied += 1;
                    } else {
                        instructions.same += 1;
                    }
                    record.files.insert("instructions".into());
                }
                Err(error) => instructions
                    .failed
                    .push(format!("AGENTS.md（{}）", error.kind())),
            }
        }
        record.save_files()?;
    }

    let mut skills = CopyReport::new("スキル");
    copy_skills(
        &old.join("dsh-home/skills"),
        &to.home.join("skills"),
        staging,
        &mut record.files,
        &mut skills,
        cancelled,
    );
    record.save_files()?;
    report.files.extend(
        [my_pc, instructions, skills]
            .into_iter()
            .filter(|part| !part.is_empty()),
    );
    Ok(())
}

/// The old settings with their folders moved into this app's.
fn prepare_settings(gathered: &Gathered, report: &mut Report) -> Option<Settings> {
    let found = match &gathered.settings {
        Ok(Some(found)) => found,
        Ok(None) => return None,
        Err(error) => {
            report.settings.status = SettingsOutcome::Failed;
            report.settings.message = Some(error.clone());
            return None;
        }
    };
    let mut moved = found.settings.clone();
    for folder in settings::move_paths(&mut moved, &gathered.paths) {
        report.settings.notes.push(format!(
            "旧版のデータの中のフォルダー（{folder}）は一覧に入れません。"
        ));
    }
    if !found.unusable_keys.is_empty() {
        report.settings.notes.push(format!(
            "読めない値だった項目は取り込んでいません: {}",
            found.unusable_keys.join("、")
        ));
    }
    Some(moved)
}

fn import_settings(
    to: &Target,
    gathered: &Gathered,
    old: Option<&Settings>,
    record: &mut Ledger,
    report: &mut Report,
) -> Result<(), ImportError> {
    if record.settings {
        report.settings.status = SettingsOutcome::Earlier;
        report.settings.message = None;
        return Ok(());
    }
    let Some(old) = old else {
        if gathered.settings.is_ok() {
            report.settings.status = SettingsOutcome::Missing;
        }
        return Ok(());
    };
    let defaults = defaults(to);
    let mut told = (Vec::new(), Vec::new());
    let saved = to.settings.mutate(|current| {
        let merged = settings::merge(current, old, &defaults)
            .map_err(|error| SettingsError::Invalid(error.to_string()))?;
        *current = merged.settings;
        told = (merged.kept, merged.notes);
        Ok(())
    });
    match saved {
        Ok(_) => {
            report.settings.status = SettingsOutcome::Imported;
            report.settings.kept = told.0;
            report.settings.notes.extend(told.1);
            record.settings = true;
            record.save()?;
        }
        Err(error) => {
            report.settings.status = SettingsOutcome::Failed;
            report.settings.message = Some(error.to_string());
        }
    }
    Ok(())
}

/// Returns the folders of the tasks imported now.
fn import_tasks(
    old: &OldHome,
    to: &Target,
    paths: &PathMap,
    entries: &[&Value],
    record: &mut Ledger,
    report: &mut Report,
    monitor: &dyn Monitor,
) -> Result<Vec<String>, ImportError> {
    // The tasks that are here or about to be, which links between tasks may point to.
    let importable: HashSet<String> = entries
        .iter()
        .map(|entry| id_of(entry))
        .filter(|id| to.tasks.contains(id) || record.tasks.get(*id) != Some(&TaskState::Done))
        .map(str::to_owned)
        .collect();
    let mut attachments = CopyReport::new("添付ファイル");
    let mut projects = Vec::new();
    let total = entries.len();
    for (done, entry) in entries.iter().enumerate() {
        if monitor.cancelled() {
            break;
        }
        monitor.step(Progress {
            phase: "tasks",
            done,
            total,
        });
        let id = id_of(entry);
        if to.tasks.contains(id) {
            // Added just before an earlier import stopped.
            if record.tasks.get(id) == Some(&TaskState::Writing) {
                record.tasks.insert(id.to_owned(), TaskState::Done);
                record.save()?;
            }
            report.tasks.already_present += 1;
            continue;
        }
        let failed = |report: &mut Report, reason: String| {
            report.tasks.failed.push(Problem {
                title: tasks::title_of(entry),
                reason,
            });
        };
        match record.tasks.get(id) {
            Some(TaskState::Done) => {
                report.tasks.deleted += 1;
                continue;
            }
            // What an interrupted import left is its own to write again.
            Some(TaskState::Writing) => {}
            None if to.tasks.has_files(id, &session_name(id)) => {
                failed(
                    report,
                    "このアプリに同じ ID の会話ファイルが残っているため、上書きしませんでした。"
                        .into(),
                );
                continue;
            }
            None => {}
        }
        let converted = match tasks::convert(old, entry, paths, &importable) {
            Ok(converted) => converted,
            Err(reason) => {
                failed(report, reason);
                continue;
            }
        };
        let missing = copy_attachments(old, to, &converted, &mut attachments);
        record.tasks.insert(id.to_owned(), TaskState::Writing);
        record.save()?;
        if let Err(reason) = to.tasks.add(&converted) {
            failed(report, reason);
            continue;
        }
        record.tasks.insert(id.to_owned(), TaskState::Done);
        record.save()?;
        report.tasks.imported += 1;
        let mut warnings = converted.warnings.clone();
        if missing > 0 {
            warnings.push(format!("添付ファイル {missing} 件を写せませんでした。"));
        }
        report
            .tasks
            .warnings
            .extend(warnings.into_iter().map(|reason| Problem {
                title: converted.title.clone(),
                reason,
            }));
        if let Some(folder) = converted.thread["workspace"].as_str()
            && Path::new(folder) != to.my_pc
        {
            projects.push(folder.to_owned());
        }
    }
    if !attachments.is_empty() {
        report.files.push(attachments);
    }
    Ok(projects)
}

/// Copies the files a task uses, under their names. Returns how many could not be.
fn copy_attachments(
    old: &OldHome,
    to: &Target,
    task: &ConvertedTask,
    report: &mut CopyReport,
) -> usize {
    let mut missing = 0;
    for file in &task.attachments {
        let source = old.join("attachments").join(file);
        if !std::fs::symlink_metadata(&source).is_ok_and(|meta| meta.is_file()) {
            report.failed.push(format!("{file}（旧版にありません）"));
            missing += 1;
            continue;
        }
        match copy_new(&source, &to.attachments.join(file)) {
            Ok(Copied::New) => report.copied += 1,
            Ok(Copied::Same) => report.same += 1,
            Ok(Copied::Conflict) => {
                report.conflicts.push(file.clone());
                missing += 1;
            }
            Err(error) => {
                report.failed.push(format!("{file}（{}）", error.kind()));
                missing += 1;
            }
        }
    }
    missing
}

fn import_credentials(
    old: &OldHome,
    to: &Target,
    options: Options,
    old_settings: Option<&Settings>,
    report: &mut Report,
) {
    let lines = &mut report.credentials.lines;
    if options.api_keys {
        match legacy::import_credentials(old.path(), to.credentials) {
            Ok(done) => {
                lines.extend(done.summary());
                report.copied_keys = done.imported;
            }
            Err(error) => lines.push(error.to_string()),
        }
    } else if old.join("dsh-home/.credentials.yaml").is_file() {
        lines.push(
            "API キーとログインは写していません。API キーは設定の「アカウント」で入れ直し、ChatGPT はログインし直してください。".into(),
        );
        if old_settings.is_some_and(|found| found.local_llm.base_url.is_some()) {
            lines.push(
                "ローカル LLM のキーを使っていた場合は、接続し直すときに入力してください。".into(),
            );
        }
    } else {
        lines.push(
            "旧版に保存された API キーやログインはありませんでした。使うサービスは設定の「アカウント」で設定してください。".into(),
        );
    }
    lines.push(
        "Codex（GP）と Claude Code のログイン、ブラウザ操作用の Chrome のログイン状態は写しません。".into(),
    );
}
