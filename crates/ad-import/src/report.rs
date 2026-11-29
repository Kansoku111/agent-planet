//! What the user is shown before and after an import.

use ad_config::ApiKeyKind;
use serde::Serialize;

use crate::excluded::Excluded;
use crate::files::CopyReport;
use crate::source::OldAppState;

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskCounts {
    /// Ordinary tasks an import would bring now.
    pub to_import: usize,
    pub already_present: usize,
    /// Imported earlier and deleted here since: not brought back.
    pub deleted: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SettingsState {
    /// They will be merged.
    Ready,
    /// An earlier import merged them; they are not merged again.
    Earlier,
    Missing,
    Unreadable,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Size {
    pub files: usize,
    pub bytes: u64,
}

/// What an import would do. Reading only.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    pub source: String,
    pub old_app: OldAppState,
    pub tasks: TaskCounts,
    pub settings: SettingsState,
    pub my_pc: Size,
    pub skills: Vec<String>,
    /// The old app's instructions for all agents (`dsh-home/AGENTS.md`).
    pub instructions: bool,
    /// Whether the old app saved keys or sign-ins (the file is not read for this).
    pub credentials: bool,
    pub excluded: Vec<Excluded>,
    /// Parts of the old data that cannot be read.
    pub problems: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Problem {
    pub title: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskReport {
    pub imported: usize,
    pub already_present: usize,
    pub deleted: usize,
    pub failed: Vec<Problem>,
    pub warnings: Vec<Problem>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SettingsOutcome {
    Imported,
    Earlier,
    #[default]
    Missing,
    Failed,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct SettingsReport {
    pub status: SettingsOutcome,
    /// Why they could not be taken.
    pub message: Option<String>,
    /// Settings changed in this app already, which were left as they are.
    pub kept: Vec<String>,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct CredentialsReport {
    /// Whether the user asked for the API keys.
    pub requested: bool,
    /// What to tell the user: what was copied and what to enter or sign in to again.
    pub lines: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub source: String,
    pub finished_at: i64,
    /// The app stopped before the import was done; running it again goes on.
    pub cancelled: bool,
    pub tasks: TaskReport,
    pub settings: SettingsReport,
    /// "My PC", skills, instructions and attachments.
    pub files: Vec<CopyReport>,
    pub excluded: Vec<Excluded>,
    pub credentials: CredentialsReport,
    /// The standing instructions Claude Code was given, shown when the settings hold none
    /// (they may have been lost to damage): the user decides whether to take them over.
    pub claude_instructions: Option<String>,
    pub notes: Vec<String>,
    /// The kinds of keys copied, for the caller to read their model lists.
    #[serde(skip)]
    pub copied_keys: Vec<ApiKeyKind>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Progress {
    /// `files`, `settings`, `tasks` or `credentials`.
    pub phase: &'static str,
    pub done: usize,
    pub total: usize,
}
