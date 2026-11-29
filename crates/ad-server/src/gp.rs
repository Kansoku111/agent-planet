//! GP (Codex tasks), the Codex sign-in and image generation. ad-codex does the work; this
//! module gives it the data folder and the settings, turns what it reports into the protocol's
//! frames (the old server/index.js), and offers `generate_image` to ordinary tasks.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock, PoisonError, Weak};

use ad_codex::runner::Event as TaskEvent;
use ad_codex::{Event, Gp, Model, Options, Price, ProgramSource, Timing, images};
use ad_config::Accounts;
use ad_core::{CancellationToken, Tool, ToolContext, ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::app::App;
use crate::backend::{Backend, OpenUrl};
use crate::config::AppPaths;
use crate::tasks::Extensions;

/// Names a replacement for the bundled Codex executable, by its full path.
pub const CODEX_ENV: &str = "AGENT_DESK_PI_CODEX";
/// The same in `settings.json`, which only the user edits (`settings.update` does not take it).
const CODEX_SETTING: &str = "codexPath";
/// The name a dsh session gave the old app's tool (server `imagegen`): the UI shows the
/// pictures of calls with this name, and an MCP server `imagegen` would be called the same.
pub const IMAGE_TOOL: &str = "mcp__imagegen__generate_image";

/// The App, which is built after GP.
pub type AppSlot = Arc<OnceLock<Weak<App>>>;

/// The bundled executable, or the replacement the user named. Looked up at each start, so that
/// a changed setting applies without a restart.
fn bundled_program(backend: Arc<Backend>) -> ProgramSource {
    Arc::new(move || {
        let named = std::env::var(CODEX_ENV)
            .ok()
            .filter(|path| !path.trim().is_empty())
            .or_else(|| {
                let settings = backend.settings.get();
                let path = settings.other.get(CODEX_SETTING).and_then(Value::as_str);
                path.map(str::to_string)
            });
        ad_codex::install::resolve(named.as_deref(), &ad_codex::install::default_roots())
    })
}

/// The API price of a Codex model's response, for the score. A model the list does not know is
/// unpriced, never free.
fn price(backend: Arc<Backend>) -> Price {
    Arc::new(move |model, usage, at| {
        let accounts = Accounts::read(&backend.credentials).unwrap_or_default();
        let snapshot = backend.catalog.snapshot(&backend.settings.get(), &accounts);
        let info = snapshot.find("openai-codex", model)?;
        info.cost_usd(usage, Some(at))
    })
}

/// Loads GP. Starts no process; [`Gp::start`] does what the app does at startup.
///
/// `program`: None runs the bundled Codex. `app` is filled once the App exists, before anything
/// can report.
pub fn open(
    paths: &AppPaths,
    backend: &Arc<Backend>,
    program: Option<ProgramSource>,
    open_url: OpenUrl,
    app: AppSlot,
) -> anyhow::Result<Arc<Gp>> {
    let instructions = backend.clone();
    Gp::open(Options {
        data_home: paths.home.clone(),
        attachments: paths.attachments.clone(),
        work_cwd: paths.my_pc.clone(),
        program: program.unwrap_or_else(|| bundled_program(backend.clone())),
        open_url,
        // The old app gave GP the instructions meant for dsh.
        instructions: Arc::new(move || instructions.settings.get().custom_instructions(false)),
        price: price(backend.clone()),
        // Agent Desk mounts no MCP server of its own in a GP task yet (subagents, teams).
        trusted_mcp: Vec::new(),
        mcp_guidance: Vec::new(),
        sink: Arc::new(move |event| {
            if let Some(app) = app.get().and_then(Weak::upgrade) {
                forward(&app, event);
            }
        }),
        timing: Timing::default(),
    })
}

/// Tells the windows what GP reports. ad-codex calls this in order and allows only the reads
/// of the runner's state in return (not `turns`).
fn forward(app: &App, event: Event) {
    match event {
        Event::Runner(event) => forward_task(app, event),
        Event::Account(_) => {
            let _order = app
                .publishing
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let accounts = app.accounts_json();
            app.hub
                .broadcast("accounts", json!({ "accounts": accounts }));
        }
        // Every window is on this PC; a phone must not get the device code.
        Event::Login(state) => app
            .hub
            .broadcast("codexLogin", json!({ "codexLogin": state.to_json() })),
        Event::Usage(usage) => app.hub.broadcast("chatgptUsage", json!({ "usage": usage })),
    }
}

fn forward_task(app: &App, event: TaskEvent) {
    let meta = |id: &str| app.gp.runner.meta(id);
    match event {
        // A bridged subagent's session and a side chat are their owner's: the task list never
        // shows them.
        TaskEvent::Task(task) => {
            let id = task["id"].as_str().unwrap_or_default();
            if !meta(id).is_some_and(|meta| meta.is_subagent() || meta.is_side_chat()) {
                app.hub.broadcast("codexTask", json!({ "task": task }));
            }
        }
        TaskEvent::Turn { task_id, turn } => {
            if !meta(&task_id).is_some_and(|meta| meta.is_side_chat()) {
                let fields = json!({ "taskId": task_id, "turn": turn });
                app.hub.broadcast("codexTurn", fields);
            }
        }
        TaskEvent::Removed(id) => app
            .hub
            .broadcast("codexTaskRemoved", json!({ "taskId": id })),
        TaskEvent::Models(models) => {
            let _order = app
                .publishing
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            app.hub
                .broadcast("codexModels", json!({ "models": models }));
            let catalog = app.catalog();
            app.hub.broadcast("catalog", json!({ "catalog": catalog }));
        }
        TaskEvent::Approval { task_id } => notify(app, &task_id, "approval"),
        TaskEvent::Finished { task_id, status } => {
            let status = match status {
                "stopped" => "cancelled",
                other => other,
            };
            notify(app, &task_id, status);
        }
    }
}

fn notify(app: &App, id: &str, status: &str) {
    let Some(meta) = app.gp.runner.meta(id) else {
        return;
    };
    // Their owner hears of them.
    if meta.is_subagent() || meta.is_side_chat() || meta.is_team_child() {
        return;
    }
    app.hub.broadcast(
        "notify",
        json!({ "kind": "codex", "taskId": id, "title": meta.title, "status": status }),
    );
}

/// The GP tasks of the hello frame, the latest used first.
pub fn task_list(gp: &Gp) -> Vec<Value> {
    gp.runner
        .list()
        .into_iter()
        .filter(|(meta, _)| !meta.is_subagent() && !meta.is_side_chat())
        .map(|(_, summary)| summary)
        .collect()
}

/// Adds the Codex account's models to the catalog, as `codex:<id>` (the old `catalogState`).
pub fn add_models(catalog: &mut Value, models: &[Model]) {
    let Some(catalog) = catalog.as_object_mut() else {
        return;
    };
    if let Some(list) = catalog
        .entry("models")
        .or_insert_with(|| json!([]))
        .as_array_mut()
    {
        list.extend(models.iter().map(|model| {
            json!({
                "provider": "codex", "id": model.id, "name": model.name,
                "value": format!("codex:{}", model.id), "templates": [],
            })
        }));
    }
    if let Some(efforts) = catalog
        .entry("effortsByModel")
        .or_insert_with(|| json!({}))
        .as_object_mut()
    {
        efforts.extend(models.iter().map(|model| {
            let levels: Vec<Value> = model
                .efforts
                .iter()
                .map(|level| json!({ "value": level, "name": level }))
                .collect();
            (format!("codex:{}", model.id), Value::Array(levels))
        }));
    }
}

/// What GP adds to ordinary tasks.
pub struct Ordinary {
    pub gp: Arc<Gp>,
    pub backend: Arc<Backend>,
    /// The attachments, where the task view's copy of a picture goes.
    pub previews: PathBuf,
}

impl Extensions for Ordinary {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        if !self.backend.settings.get().image_tool {
            return Vec::new();
        }
        vec![Arc::new(ImageTool {
            gp: self.gp.clone(),
            backend: self.backend.clone(),
            previews: self.previews.clone(),
        })]
    }

    /// A turn may have drawn pictures, which use the Codex account's allowance.
    fn turn_ended(&self) {
        self.gp.ordinary_turn_ended();
    }
}

struct ImageTool {
    gp: Arc<Gp>,
    backend: Arc<Backend>,
    previews: PathBuf,
}

#[async_trait]
impl Tool for ImageTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: IMAGE_TOOL.into(),
            description: images::TOOL_DESCRIPTION.into(),
            parameters: images::TOOL_PARAMETERS.clone(),
        }
    }

    /// It writes a file, so it never runs beside other calls. Like the old app's MCP tool it is
    /// not limited by the permission mode.
    fn mutates(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        _call_id: &str,
        arguments: Value,
        ctx: &ToolContext,
        cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        let backend = self.backend.clone();
        let enabled: images::Enabled = Arc::new(move || backend.settings.get().image_tool);
        let folders = images::Folders {
            workspace: &ctx.cwd,
            previews: &self.previews,
        };
        let drawn = self
            .gp
            .images
            .generate(&arguments, folders, &enabled, &cancel);
        match drawn.await {
            Ok(text) => ToolOutput::text(text),
            Err(error) => ToolOutput::error(format!("{error:#}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_models_join_the_catalog() {
        let mut catalog = json!({ "models": [{ "value": "x" }], "effortsByModel": { "x": [] } });
        let model = Model {
            id: "gpt-6-luna".into(),
            name: "Luna".into(),
            efforts: vec!["low".into()],
            default_effort: "low".into(),
            is_default: true,
            fast: None,
        };
        add_models(&mut catalog, std::slice::from_ref(&model));
        assert_eq!(catalog["models"][1]["value"], "codex:gpt-6-luna");
        assert_eq!(catalog["models"][1]["provider"], "codex");
        assert_eq!(
            catalog["effortsByModel"]["codex:gpt-6-luna"],
            json!([{ "value": "low", "name": "low" }])
        );
        assert!(catalog["effortsByModel"]["x"].is_array());
    }
}
