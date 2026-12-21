//! `settings.json` in the data folder, in the old app's shape
//! (docs/spec/data-formats.md 3.1, `Settings` in web/src/types.ts).
//!
//! Keys of features this app does not have (the old app's PTC, the TM observer, Browser Use,
//! fast mode, checkpoints, AB, eco) are dropped when read, after their user data was moved
//! where it belongs now. Other unknown keys are kept and written back.

mod load;
mod prompt;
mod team;
mod update;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ad_core::PermissionMode;
use ad_provider_chat::local::LocalModel;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::fsio::{self, Access};

/// The project colors the UI offers (web/src/projectColors.ts), numbered from 0.
pub const PROJECT_COLOR_COUNT: i64 = 24;

pub use prompt::{
    MAX_PROMPT_PRESETS, PROMPT_PRESET_ID_MAX, PROMPT_PRESET_NAME_MAX, PROMPT_PRESET_TEXT_MAX,
    PromptPreset,
};
pub use team::{
    CUSTOM_PROVIDER, MAX_CHILDREN_LIMIT, MAX_TEAM_MODELS, MAX_TEAM_PRESETS, MAX_TEAM_TAGS,
    RETIRED_PROVIDERS, TEAM_PRESET_NAME_MAX, TEAM_PROVIDERS, TEAM_ROLE_HARNESS_MAX, TEAM_TAG_MAX,
    TeamModel, TeamPreset, TeamSettings, TeamTag, provider_name, same_tag,
};
pub use update::{
    CONTEXT_CHOICES, INSTRUCTION_TITLE_MAX, INSTRUCTIONS_MAX, SKILL_BUTTONS_MAX,
    TM_CHILD_HARNESS_MAX, TM_PARENT_HARNESS_MAX, anthropic_workspace_id,
};

pub const SETTINGS_FILE: &str = "settings.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum UsageCurrency {
    Usd,
    Jpy,
}

/// The tools of a task: the built-in ones, or PTC's `js` (docs/ptc.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolMode {
    Native,
    Ptc,
}

/// What normal Codex (GP) tasks start with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexDefaults {
    #[serde(default)]
    pub model: Option<String>,
    /// The custom model (`custom:<id>`) last chosen, whose orchestrator is `model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    pub permission_mode: PermissionMode,
}

/// What a new AG task starts with: the model last chosen in one (its ID carries the reasoning
/// level; `None` is AGY's own choice) and its mode. A team's leader does not change it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgyDefaults {
    pub model: Option<String>,
    /// The custom model (`custom:<id>`) last chosen, whose orchestrator is `model`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom: Option<String>,
    pub mode: Option<String>,
}

/// The model and level of a side chat, as last picked for one kind of task. In a CL one,
/// `None` is Claude Code's own default.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SideChatChoice {
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskPreset {
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// Unedited models inherit the old provider setting. An explicit null opts out.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextLimits {
    #[serde(rename = "openai-codex")]
    pub openai_codex: Option<u64>,
    pub anthropic: Option<u64>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, Option<u64>>,
}

impl ContextLimits {
    pub fn for_model(&self, provider: &str, id: &str) -> Option<u64> {
        let key = crate::model_value::model_value(provider, id);
        self.models.get(&key).copied().unwrap_or(match provider {
            "openai-codex" => self.openai_codex,
            "anthropic" => self.anthropic,
            _ => None,
        })
    }
}

/// Where one kind of task sends its subagents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentRoute {
    /// `rpi`, `cl` or `gp` (the three kinds of task; `rpi` is this app's own agent), or `agy`.
    pub target: String,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentRoutes {
    pub rpi: SubagentRoute,
    pub cl: SubagentRoute,
    pub gp: SubagentRoute,
}

impl Default for SubagentRoutes {
    fn default() -> Self {
        let own = |target: &str| SubagentRoute {
            target: target.to_owned(),
            model: None,
            effort: None,
        };
        SubagentRoutes {
            rpi: own("rpi"),
            cl: own("cl"),
            gp: own("gp"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstructionTargets {
    /// Also covers Codex (GP).
    pub rpi: bool,
    pub claude: bool,
    /// Antigravity's workers, subagents and team children. Older saves lack it: an instruction
    /// written for Claude Code is not handed to another harness unasked.
    #[serde(default)]
    pub agy: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomInstructionItem {
    pub id: String,
    pub title: String,
    pub body: String,
    pub enabled: bool,
    pub targets: InstructionTargets,
    /// Parts of model names (`deepseek`, `gpt-5`, `opus`) the item is kept to; empty for every
    /// model. A part matches anywhere in the name, case aside, so a new version or a vendor's
    /// prefix (`anthropic/claude-…`) still matches, and Claude Code's aliases (`opus`) as well as
    /// its full names. Left out when empty, as saves and windows from before it have it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
}

/// How many model names one instruction may name, and how long each may be.
pub const INSTRUCTION_MODELS_MAX: usize = 10;
pub const INSTRUCTION_MODEL_MAX: usize = 64;

/// Whether an instruction kept to `patterns` applies to `model`. A model the app does not know
/// (Claude Code's own default) gets only the instructions kept to no model.
pub fn instruction_fits_model(patterns: &[String], model: Option<&str>) -> bool {
    if patterns.is_empty() {
        return true;
    }
    let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) else {
        return false;
    };
    // The harness prefixes of the app's model values are not part of the name.
    let model = ["claude:", "codex:", "agy:"]
        .iter()
        .find_map(|prefix| model.strip_prefix(prefix))
        .unwrap_or(model)
        .to_lowercase();
    patterns
        .iter()
        .any(|pattern| model.contains(&pattern.to_lowercase()))
}

/// Custom models a user keeps, the longest name, and the hand-offs one request may make.
pub const CUSTOM_MODELS_MAX: usize = 20;
pub const CUSTOM_MODEL_NAME_MAX: usize = 40;
pub const CUSTOM_MODEL_CALLS_MAX: u32 = 30;
pub const CUSTOM_MODEL_CALLS_DEFAULT: u32 = CUSTOM_MODEL_CALLS_MAX;
pub const CUSTOM_MODEL_REVISIONS_DEFAULT: u32 = 3;
pub const CUSTOM_MODEL_REVISIONS_MAX: u32 = CUSTOM_MODEL_CALLS_MAX - 1;
pub const CUSTOM_MODEL_CHECK_MAX: usize = 4000;

fn default_custom_revisions() -> u32 {
    CUSTOM_MODEL_REVISIONS_DEFAULT
}

fn default_custom_calls() -> u32 {
    CUSTOM_MODEL_CALLS_DEFAULT
}

/// A custom model (設定 → カスタムモデル), chosen as `custom:<id>`: the orchestrator talks to the
/// user, plans, briefs the worker and checks its results; the worker does the hands-on work.
/// Each is a model of this app (`["provider","id"]`), of Claude Code (`claude:`), of Codex
/// (`codex:`) or of Antigravity (`agy:`), never another custom model. The orchestrator's harness
/// says which kind of task takes the custom model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomModel {
    pub id: String,
    pub name: String,
    pub orchestrator: String,
    /// Initial level on selection, not a constraint on later changes to the task.
    #[serde(default)]
    pub orchestrator_effort: String,
    pub worker: String,
    /// Empty: the worker's usual level.
    #[serde(default)]
    pub worker_effort: String,
    /// Hand-offs one request may make: a weak worker that never succeeds must not spend
    /// without end.
    #[serde(default = "default_custom_calls")]
    pub max_calls: u32,
    /// Corrections to one assignment, not counting its first call.
    #[serde(default = "default_custom_revisions")]
    pub max_revisions: u32,
    /// Run after each hand-off that changed files (or may have), in the task's folder with the
    /// task's permissions. Set by the
    /// user, never by a model. Empty runs nothing.
    #[serde(default)]
    pub check_command: String,
}

/// Default project-instruction byte budget for local LLMs (smaller than the 64 KiB cloud default).
pub const LOCAL_LLM_DEFAULT_INSTRUCTION_BYTES: usize = 8_192;
/// Largest project-instruction byte budget selectable for local LLMs (matches cloud default).
pub const LOCAL_LLM_MAX_INSTRUCTION_BYTES: usize = 65_536;
/// Valid context window override range for local LLMs.
pub const LOCAL_LLM_MIN_CONTEXT_WINDOW: u64 = 1_024;
pub const LOCAL_LLM_MAX_CONTEXT_WINDOW: u64 = 2_000_000;
/// Valid max output tokens override range for local LLMs.
pub const LOCAL_LLM_MIN_MAX_OUTPUT: u64 = 128;
pub const LOCAL_LLM_MAX_MAX_OUTPUT: u64 = 1_000_000;

/// How a local OpenAI-compatible server switches thinking / reasoning.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LocalLlmThinking {
    /// Send no thinking / reasoning parameter and keep the server default.
    #[default]
    None,
    /// OpenAI-style `reasoning_effort` (with `off` mapped to `"none"`).
    ReasoningEffort,
    /// `enable_thinking: bool` (Qwen / Ollama / vLLM).
    Qwen,
    /// `chat_template_kwargs: { enable_thinking, preserve_thinking }`.
    QwenChatTemplate,
    /// `thinking: { type: "enabled" | "disabled" }` (DeepSeek style).
    Deepseek,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LocalLlmSettings {
    pub name: String,
    #[serde(rename = "baseURL")]
    pub base_url: Option<String>,
    pub models: Vec<LocalModel>,
    /// Offer built-in coding tools (read/write/edit/ls/glob/grep/shell, or PTC). Off = pure chat.
    pub basic_tools: bool,
    /// Offer built-in MCP servers (browser, desktop, image, history) and app extensions.
    pub builtin_mcp: bool,
    /// Offer user-configured external MCP servers (`mcp.json`).
    pub external_mcp: bool,
    /// Inject the Skills catalog into the system prompt and expose the `skill` tool.
    /// Explicit `/skill-name` mentions in user messages still work when false.
    pub skill_catalog: bool,
    /// Byte budget per scope for `AGENTS.md` / `CLAUDE.md` files; `0` disables loading them.
    pub instruction_max_bytes: usize,
    /// Offer `/goal` tools and guidance.
    pub goals: bool,
    /// Offer subagent delegation tools and guidance.
    pub subagents: bool,
    /// Offer the ChatGPT-backed `web_search` tool and guidance.
    pub web_search: bool,
    /// Use a shorter base system prompt without verbose per-tool guidance.
    pub compact_prompt: bool,
    /// Prune long tool results more aggressively before compaction.
    pub aggressive_prune: bool,
    /// Also apply global standing instructions from 設定 → パーソナライズ.
    pub apply_personalize: bool,
    /// Standing instructions applied only to local LLM turns.
    pub custom_instructions: String,
    /// Added to the system prompt after the `js` tool's instructions on local LLM turns in PTC mode,
    /// for every task including team children (not personalization, so a team policy keeps it).
    pub ptc_instructions: String,
    /// Manual context limit (tokens), capped at the server's reported allocation.
    /// Without either value the local default is 32,768.
    pub context_window: Option<u64>,
    /// Manual max output tokens override; `None` derives from the context window.
    pub max_output: Option<u64>,
    /// Thinking / reasoning wire parameter dialect.
    pub thinking: LocalLlmThinking,
    /// Send back only the last this many characters of each earlier thinking text (`None`: all).
    pub thinking_replay_chars: Option<usize>,
    /// Whether to send images to local models.
    pub supports_images: bool,
    /// Sampling temperature override; `None` leaves the server default.
    pub temperature: Option<f32>,
}

impl Default for LocalLlmSettings {
    /// Lightweight coding preset: keeps basic coding tools and modest instruction files
    /// while omitting heavy MCP schemas, skill catalogs, global personalization and extras.
    fn default() -> Self {
        LocalLlmSettings {
            name: String::new(),
            base_url: None,
            models: Vec::new(),
            basic_tools: true,
            builtin_mcp: false,
            external_mcp: false,
            skill_catalog: false,
            instruction_max_bytes: LOCAL_LLM_DEFAULT_INSTRUCTION_BYTES,
            goals: false,
            subagents: false,
            web_search: true,
            compact_prompt: true,
            aggressive_prune: true,
            apply_personalize: false,
            custom_instructions: String::new(),
            ptc_instructions: String::new(),
            context_window: None,
            max_output: None,
            thinking: LocalLlmThinking::None,
            thinking_replay_chars: None,
            supports_images: true,
            temperature: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserKind {
    #[default]
    Auto,
    Brave,
    Chrome,
    Edge,
}
impl BrowserKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Brave => "brave",
            Self::Chrome => "chrome",
            Self::Edge => "edge",
        }
    }
}

/// The settings. Field names in the file are camelCase (see the old app's
/// `DEFAULT_SETTINGS`); [`Settings::default`] has its values.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub theme: Theme,
    pub usage_currency: UsageCurrency,
    pub usd_jpy_rate: Option<f64>,
    /// A model value such as `["openai-codex","gpt-6-luna"]`.
    pub default_model: Option<String>,
    pub default_effort: String,
    pub default_permission_mode: PermissionMode,
    pub default_tool_mode: ToolMode,
    pub codex_defaults: Option<CodexDefaults>,
    pub agy_defaults: Option<AgyDefaults>,
    /// What a new side chat starts on, by the kind of its task (`thread`, `team`, `codex`,
    /// `terminal`, `agy`): the last pick, since each kind has its own models.
    pub side_chat_choices: BTreeMap<String, SideChatChoice>,
    pub workspaces: Vec<String>,
    pub hidden_projects: Vec<String>,
    pub last_workspace: Option<String>,
    pub notifications: bool,
    pub anthropic_workspace_id: Option<String>,
    /// Picker visibility by model value; a missing entry is visible.
    pub model_visibility: BTreeMap<String, bool>,
    /// Independent of per-model choices and credentials. Both Command Code routes share one switch.
    pub provider_visibility: BTreeMap<String, bool>,
    pub browser_tool: bool,
    pub browser_headless: bool,
    pub browser_kind: BrowserKind,
    pub desktop_tool: bool,
    pub image_tool: bool,
    pub history_tool: bool,
    pub claude_code_mode: bool,
    pub project_names: BTreeMap<String, String>,
    /// An index into the UI's project hues, or -1 for none.
    pub project_colors: BTreeMap<String, i64>,
    pub skill_buttons: Vec<String>,
    pub context_limits: ContextLimits,
    /// `delegate` and `review`; `reviewRpi`, `reviewClaude`, `reviewAgy` and
    /// `reviewSelected` once chosen.
    pub task_presets: BTreeMap<String, TaskPreset>,
    pub subagents_enabled: bool,
    pub subagent_routes: SubagentRoutes,
    pub model_auto_update: bool,
    pub remote_access: bool,
    pub custom_instruction_items: Vec<CustomInstructionItem>,
    /// Unqualified, pre-profile model choices stay on this endpoint only.
    pub local_llm: LocalLlmSettings,
    pub local_connections: BTreeMap<String, LocalLlmSettings>,
    pub local_main_retired: bool,
    pub custom_models: Vec<CustomModel>,
    /// Ask Command Code for zero data retention.
    pub command_code_zdr: bool,
    pub agent_teams: TeamSettings,
    /// In the order they were first saved.
    pub team_presets: Vec<TeamPreset>,
    /// Starred roles, in the order they were first saved.
    pub team_tags: Vec<TeamTag>,
    /// Instruction texts shared by every screen. A settings file without the key starts with
    /// the built-in ones; a saved list, even an empty one, is kept as it is.
    pub prompt_presets: Vec<PromptPreset>,
    pub tm_parent_harness: String,
    pub tm_child_harness: String,
    pub tm_parent_harness_enabled: bool,
    pub tm_child_harness_enabled: bool,
    /// Keys this version does not know, kept as they are.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: Theme::Dark,
            usage_currency: UsageCurrency::Usd,
            usd_jpy_rate: None,
            default_model: None,
            default_effort: "medium".into(),
            default_permission_mode: PermissionMode::WorkspaceWrite,
            default_tool_mode: ToolMode::Native,
            codex_defaults: None,
            agy_defaults: None,
            side_chat_choices: BTreeMap::new(),
            workspaces: Vec::new(),
            hidden_projects: Vec::new(),
            last_workspace: None,
            notifications: true,
            anthropic_workspace_id: None,
            model_visibility: BTreeMap::new(),
            provider_visibility: BTreeMap::new(),
            browser_tool: true,
            browser_headless: false,
            browser_kind: BrowserKind::Auto,
            desktop_tool: false,
            image_tool: true,
            history_tool: false,
            claude_code_mode: false,
            project_names: BTreeMap::new(),
            project_colors: BTreeMap::new(),
            skill_buttons: Vec::new(),
            context_limits: ContextLimits::default(),
            task_presets: ["delegate", "review"]
                .into_iter()
                .map(|role| (role.to_owned(), TaskPreset::default()))
                .collect(),
            subagents_enabled: true,
            subagent_routes: SubagentRoutes::default(),
            model_auto_update: true,
            remote_access: false,
            custom_instruction_items: Vec::new(),
            local_llm: LocalLlmSettings::default(),
            local_connections: BTreeMap::new(),
            local_main_retired: false,
            custom_models: Vec::new(),
            command_code_zdr: false,
            agent_teams: TeamSettings::default(),
            team_presets: Vec::new(),
            team_tags: Vec::new(),
            prompt_presets: prompt::default_presets(),
            tm_parent_harness: String::new(),
            tm_child_harness: String::new(),
            tm_parent_harness_enabled: true,
            tm_child_harness_enabled: true,
            other: Map::new(),
        }
    }
}

impl Settings {
    /// The settings of a new installation. "My PC" gets its sidebar tint at once.
    pub fn for_new_install(my_pc: &Path) -> Self {
        let my_pc = my_pc.to_string_lossy().into_owned();
        let mut settings = Settings::default();
        settings.assign_project_color(&my_pc);
        settings
    }

    /// Gives a project without a color the one the fewest listed projects have, so
    /// colors repeat only after all are taken. A saved color (or -1, none) is kept.
    pub fn assign_project_color(&mut self, path: &str) {
        if self.project_colors.contains_key(path) {
            return;
        }
        let start = preferred_project_color(path);
        let color = (0..PROJECT_COLOR_COUNT)
            .map(|step| (start + step) % PROJECT_COLOR_COUNT)
            .min_by_key(|color| self.project_color_uses(path, *color))
            .unwrap_or(start);
        self.project_colors.insert(path.to_string(), color);
    }

    /// How many projects other than `path` show `color`; hidden ones hold none.
    pub fn project_color_uses(&self, path: &str, color: i64) -> usize {
        self.project_colors
            .iter()
            .filter(|(other, used)| {
                **used == color && *other != path && !self.hidden_projects.contains(other)
            })
            .count()
    }

    /// The enabled instructions for one kind of agent on `model`, joined (`rpi` covers
    /// this app's own agent and Codex; `claude` Claude Code).
    pub fn custom_instructions(&self, claude: bool, model: Option<&str>) -> String {
        self.instructions_for(
            model,
            |targets| {
                if claude { targets.claude } else { targets.rpi }
            },
        )
    }

    /// The custom model a value `custom:<id>` names.
    pub fn custom_model(&self, value: &str) -> Option<&CustomModel> {
        let id = crate::model_value::custom_model_id(value)?;
        self.custom_models.iter().find(|model| model.id == id)
    }

    /// The enabled instructions for Antigravity on `model`.
    pub fn agy_instructions(&self, model: Option<&str>) -> String {
        self.instructions_for(model, |targets| targets.agy)
    }

    fn instructions_for(
        &self,
        model: Option<&str>,
        chosen: impl Fn(&InstructionTargets) -> bool,
    ) -> String {
        self.custom_instruction_items
            .iter()
            .filter(|item| {
                item.enabled && chosen(&item.targets) && instruction_fits_model(&item.models, model)
            })
            .map(|item| item.body.as_str())
            .filter(|body| !body.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

/// Where a project's color search starts: one of the first 12 (the old app's
/// `preferredColor`), the same as the UI shows for a project without a saved color.
fn preferred_project_color(path: &str) -> i64 {
    let hash = path.chars().fold(0u32, |hash, char| {
        hash.wrapping_mul(31).wrapping_add(char as u32)
    });
    i64::from(hash % 12)
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    /// A rejected change; the message is shown to the user as it is.
    #[error("{0}")]
    Invalid(String),
    #[error("設定ファイルを読み書きできません（{}）: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("設定ファイル（{}）が壊れていて、退避もできませんでした。上書きはしていません: {source}", path.display())]
    Unrecoverable { path: PathBuf, source: io::Error },
}

/// What happened to a damaged file when it was read. The user should be told.
#[derive(Clone, Debug, PartialEq)]
pub struct Recovery {
    /// Where the original file was moved to.
    pub backup: PathBuf,
    /// `None`: the whole file was unreadable and defaults are used. Otherwise
    /// only these keys had unusable values and were reset.
    pub reset_keys: Option<Vec<String>>,
}

impl Recovery {
    pub fn message(&self) -> String {
        let backup = self.backup.display();
        match &self.reset_keys {
            None => format!(
                "設定ファイルが壊れていたため、{backup} に退避して既定の設定で起動しました。"
            ),
            Some(keys) => format!(
                "設定の一部（{}）が読めない値だったため既定に戻しました。元のファイルは {backup} にあります。",
                keys.join("、")
            ),
        }
    }
}

/// Settings before and after one change.
#[derive(Clone, Debug)]
pub struct SettingsChange {
    pub previous: Arc<Settings>,
    pub current: Arc<Settings>,
}

/// The one writer of `settings.json`. Changes are checked, saved, then published;
/// a change that cannot be saved does not take effect.
#[derive(Debug)]
pub struct SettingsStore {
    path: PathBuf,
    state: Mutex<Arc<Settings>>,
}

impl SettingsStore {
    /// Reads the data folder's settings; `defaults` fill what the file lacks.
    ///
    /// A damaged file is never overwritten: it is first moved aside (reported in
    /// the second value), and if that fails, this fails. A file that cannot be
    /// read at all (permissions, a disk error) is an error too.
    pub fn open(
        home: &Path,
        defaults: Settings,
    ) -> Result<(Self, Option<Recovery>), SettingsError> {
        let path = home.join(SETTINGS_FILE);
        let io_error = |source| SettingsError::Io {
            path: path.clone(),
            source,
        };
        let Some(bytes) = fsio::read_optional(&path).map_err(io_error)? else {
            return Ok((Self::with(path, defaults), None));
        };
        let set_aside = || {
            fsio::set_aside(&path).map_err(|source| SettingsError::Unrecoverable {
                path: path.clone(),
                source,
            })
        };
        let saved = match serde_json::from_slice(fsio::without_bom(&bytes)) {
            Ok(Value::Object(saved)) => saved,
            _ => {
                let backup = set_aside()?;
                tracing::warn!(backup = %backup.display(), "settings.json was unreadable; using defaults");
                let recovery = Recovery {
                    backup,
                    reset_keys: None,
                };
                return Ok((Self::with(path, defaults), Some(recovery)));
            }
        };
        let (settings, reset) = load::from_saved(saved, &defaults);
        if reset.is_empty() {
            return Ok((Self::with(path, settings), None));
        }
        // Keys were lost in reading: keep the original before anything is saved.
        let backup = set_aside()?;
        tracing::warn!(backup = %backup.display(), keys = ?reset, "settings.json had unusable values");
        let store = Self::with(path, settings);
        store.write(&store.get())?;
        let recovery = Recovery {
            backup,
            reset_keys: Some(reset),
        };
        Ok((store, Some(recovery)))
    }

    fn with(path: PathBuf, settings: Settings) -> Self {
        SettingsStore {
            path,
            state: Mutex::new(Arc::new(settings)),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self) -> Arc<Settings> {
        self.lock().clone()
    }

    /// A `settings.update` patch from the UI: checked as a whole against the
    /// latest settings, then saved. Unknown keys are ignored, as before.
    pub fn update(&self, patch: &Value) -> Result<SettingsChange, SettingsError> {
        self.mutate(|settings| update::apply(settings, patch).map_err(SettingsError::Invalid))
    }

    /// A change the application makes itself (workspaces, project names,
    /// Codex defaults and the like). `work` gets a copy; an error discards it.
    pub fn mutate(
        &self,
        work: impl FnOnce(&mut Settings) -> Result<(), SettingsError>,
    ) -> Result<SettingsChange, SettingsError> {
        let mut state = self.lock();
        let previous = state.clone();
        let mut next = (*previous).clone();
        work(&mut next)?;
        // Every way a project gets listed ends here.
        for path in next.workspaces.clone() {
            next.assign_project_color(&path);
        }
        if next != *previous {
            self.write(&next)?;
            *state = Arc::new(next);
        }
        Ok(SettingsChange {
            current: state.clone(),
            previous,
        })
    }

    fn write(&self, settings: &Settings) -> Result<(), SettingsError> {
        fsio::write_json_atomic(&self.path, settings, Access::Inherited).map_err(|source| {
            SettingsError::Io {
                path: self.path.clone(),
                source,
            }
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Arc<Settings>> {
        // The state is replaced as a whole, so a panic cannot leave it half done.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Reads another settings object in this shape (an import), without touching any
/// file. Returns the keys whose values could not be used.
pub fn settings_from_json(
    saved: Map<String, Value>,
    defaults: &Settings,
) -> (Settings, Vec<String>) {
    load::from_saved(saved, defaults)
}
