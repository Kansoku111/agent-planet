//! GP (Codex tasks), the Codex sign-in and image generation. ad-codex does the work; this
//! module gives it the data folder and the settings, turns what it reports into the protocol's
//! frames (the old server/index.js), and offers `generate_image`: a tool of ordinary tasks, and
//! an MCP server for agents that run as programs of their own.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, PoisonError, Weak};
use std::time::Duration;

use ad_builtin_mcp::{HttpGrant, ServerSpec, ToolDef, ToolSet, Transport};
use ad_codex::runner::Event as TaskEvent;
use ad_codex::{Event, Gp, Model, Options, Price, ProgramSource, Timing, images};
use ad_core::{CancellationToken, Tool, ToolContext, ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::app::App;
use crate::backend::{Backend, OpenUrl};
use crate::bridge;
use crate::config::AppPaths;
use crate::tasks::{CODEX, Extensions};

/// Names a replacement for the bundled Codex executable, by its full path.
pub const CODEX_ENV: &str = "AGENT_PLANET_CODEX";
/// The same in `settings.json`, which only the user edits (`settings.update` does not take it).
const CODEX_SETTING: &str = "codexPath";
/// The name a dsh session gave the old app's tool (server `imagegen`): the UI shows the
/// pictures of calls with this name, and an MCP server `imagegen` would be called the same.
pub const IMAGE_TOOL: &str = "mcp__imagegen__generate_image";
/// The name of the image MCP server, which gives its tool that same name.
pub const IMAGE_SERVER: &str = "imagegen";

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

/// GP signs in separately from ChatGPT, but both use the same API reference rates.
fn price(backend: &Backend) -> Price {
    let catalog = backend.catalog.clone();
    Arc::new(move |model, usage, at| catalog.chatgpt_pricing(model)?.cost_usd(usage, Some(at)))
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
    let teams = app.clone();
    Gp::open(Options {
        data_home: paths.home.clone(),
        attachments: paths.attachments.clone(),
        work_cwd: paths.my_pc.clone(),
        program: program.unwrap_or_else(|| bundled_program(backend.clone())),
        open_url,
        // The old app gave GP the instructions meant for dsh, but for the members a team
        // keeps them from (its choice at its start).
        instructions: Arc::new(move |task| {
            let app = teams.get().and_then(Weak::upgrade);
            let own = if app
                .as_ref()
                .is_some_and(|app| !app.teams.personalizes_codex(task))
            {
                String::new()
            } else {
                instructions
                    .settings
                    .get()
                    .custom_instructions(false, task.model.as_deref())
            };
            // A custom model's orchestrator is also told how to work with its worker, a team's
            // child too.
            let told = app.map(|app| app.bridge.codex_guidance(task));
            [own, told.unwrap_or_default()]
                .into_iter()
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        }),
        price: price(backend),
        // The app's own servers run without asking: the subagent bridge, a custom model's
        // worker, and the team tools of a Codex leader, which the user chose by starting a
        // team.
        trusted_mcp: vec![
            bridge::SERVER.into(),
            bridge::WORKER_SERVER.into(),
            ad_builtin_mcp::team::SERVER_NAME.to_string(),
        ],
        mcp_guidance: vec![(bridge::SERVER.into(), bridge::CODEX_GUIDANCE.into())],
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
        // A phone must not get the device code.
        Event::Login(state) => app
            .hub
            .broadcast_local("codexLogin", json!({ "codexLogin": state.to_json() })),
        Event::Usage(usage) => app.hub.broadcast("chatgptUsage", json!({ "usage": usage })),
    }
}

fn forward_task(app: &App, event: TaskEvent) {
    let meta = |id: &str| app.gp.runner.meta(id);
    // Only queued: the team handles it after ad-codex is done with it.
    app.teams.codex_event(&event);
    // Only queued too.
    app.presets.codex_event(&event);
    // The one who waits for a bridged subagent hears how its task goes.
    match &event {
        TaskEvent::Turn { task_id, .. } | TaskEvent::Finished { task_id, .. }
            if meta(task_id).is_some_and(|meta| meta.is_subagent()) =>
        {
            app.bridge.codex_event(&event);
        }
        TaskEvent::Removed(id) => app.bridge.forget(id),
        _ => {}
    }
    match event {
        // A bridged subagent's session and a side chat are their owner's: the task list never
        // shows them.
        TaskEvent::Task(mut task) => {
            let id = task["id"].as_str().unwrap_or_default();
            match meta(id) {
                Some(meta) if meta.is_side_chat() => app.tasks.side_copy_changed(CODEX, id),
                Some(meta) if meta.is_subagent() => {}
                _ => {
                    app.teams.decorate_codex(&mut task);
                    app.hub.broadcast("codexTask", json!({ "task": task }));
                }
            }
        }
        TaskEvent::Turn { task_id, turn } => {
            if meta(&task_id).is_some_and(|meta| meta.is_side_chat()) {
                app.tasks.side_copy_turn(CODEX, &task_id, &turn);
            } else if app.hub.watched(&task_id) {
                let fields = json!({ "taskId": task_id, "turn": turn });
                app.hub.broadcast("codexTurn", fields);
            }
        }
        TaskEvent::Removed(id) => {
            app.hub
                .broadcast("codexTaskRemoved", json!({ "taskId": id }));
            // A deleted task's side chat goes with it.
            let tasks = app.tasks.clone();
            tokio::spawn(async move { tasks.side_chat_source_removed(CODEX, &id).await });
        }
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
    if meta.is_subagent()
        || meta.is_side_chat()
        || meta.is_team_child()
        || app.teams.is_codex_child(id)
    {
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
                // Every catalog entry has the key; Codex gives no description.
                "description": null,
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

/// What a call of `generate_image` needs, whichever way it comes.
#[derive(Clone)]
struct Painter {
    gp: Arc<Gp>,
    backend: Arc<Backend>,
    /// The attachments, where the task view's copy of a picture goes.
    previews: PathBuf,
}

impl Painter {
    /// Settings → General.
    fn enabled(&self) -> bool {
        self.backend.settings.get().image_tool
    }

    /// Draws one picture into `workspace`.
    async fn draw(
        &self,
        workspace: &Path,
        arguments: Value,
        cancel: CancellationToken,
    ) -> ToolOutput {
        let painter = self.clone();
        let enabled: images::Enabled = Arc::new(move || painter.enabled());
        let folders = images::Folders {
            workspace,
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

/// What GP adds to ordinary tasks.
pub struct Ordinary {
    pub gp: Arc<Gp>,
    pub backend: Arc<Backend>,
    /// The attachments.
    pub previews: PathBuf,
}

impl Extensions for Ordinary {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let painter = Painter {
            gp: self.gp.clone(),
            backend: self.backend.clone(),
            previews: self.previews.clone(),
        };
        if !painter.enabled() {
            return Vec::new();
        }
        vec![Arc::new(ImageTool(painter))]
    }

    /// A turn may have drawn pictures, which use the Codex account's allowance.
    fn turn_ended(&self) {
        self.gp.ordinary_turn_ended();
    }
}

struct ImageTool(Painter);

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
        self.0.draw(&ctx.cwd, arguments, cancel).await
    }
}

/// `generate_image` as an MCP server for one agent that runs as a program of its own (the old
/// app gave it to Claude Code tasks too), whose pictures go to `workspace`. None while the
/// setting is off.
///
/// When that agent ends, revoke the grant (`app.builtin_mcp.http.revoke(&grant.id)`). When one
/// of its turns ends, `app.gp.ordinary_turn_ended()` reads the allowance anew.
pub fn grant_image_server(
    app: &App,
    workspace: PathBuf,
) -> anyhow::Result<Option<(HttpGrant, ServerSpec)>> {
    let painter = Painter {
        gp: app.gp.clone(),
        backend: app.backend.clone(),
        previews: app.paths.attachments.clone(),
    };
    if !painter.enabled() {
        return Ok(None);
    }
    let tool = ToolDef::new(
        images::TOOL_NAME,
        images::TOOL_DESCRIPTION,
        images::TOOL_PARAMETERS.clone(),
    );
    let server = ToolSet::new("agent-desk-imagegen").tool(tool, move |arguments, context| {
        let (painter, workspace) = (painter.clone(), workspace.clone());
        async move { painter.draw(&workspace, arguments, context.cancel).await }
    });
    let (grant, spec) = app.builtin_mcp.grant(IMAGE_SERVER, Arc::new(server))?;
    // Longer than the drawing, which has its own limit (the old app's margin).
    let limit = images::TURN_TIMEOUT + Duration::from_secs(60);
    Ok(Some((grant, spec.with_tool_timeout(limit))))
}

/// `spec` as one entry of Codex's `mcp_servers` config, which a GP task's `mcp_servers` holds
/// under the server's name. Codex asks before its tools run unless the name is also in
/// `trusted_mcp` (see [`open`]). The task's record keeps no request header, so an HTTP server has
/// to be set anew after the app restarts, as its grant is new then.
pub fn codex_mcp_entry(spec: &ServerSpec) -> Value {
    let mut entry = match &spec.transport {
        Transport::Stdio { command, args, env } => {
            json!({ "command": command, "args": args, "env": env })
        }
        Transport::Http { url, headers } => json!({ "url": url, "http_headers": headers }),
    };
    if let Some(timeout) = spec.tool_timeout {
        entry["tool_timeout_sec"] = timeout.as_secs().into();
    }
    entry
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
        // The UI's CatalogModel has every key (the hello check rejects a missing one).
        let entry = catalog["models"][1].as_object().unwrap();
        assert!(entry["description"].is_null() && entry["templates"] == json!([]));
        assert_eq!(
            catalog["effortsByModel"]["codex:gpt-6-luna"],
            json!([{ "value": "low", "name": "low" }])
        );
        assert!(catalog["effortsByModel"]["x"].is_array());
    }

    #[test]
    fn mcp_servers_take_the_form_of_codex_config() {
        let program = Transport::Stdio {
            command: "ad-server".into(),
            args: vec!["mcp".into(), "history".into()],
            env: [("A".to_string(), "1".to_string())].into(),
        };
        assert_eq!(
            codex_mcp_entry(&ServerSpec::new("history", program)),
            json!({ "command": "ad-server", "args": ["mcp", "history"], "env": { "A": "1" } })
        );
        let address = Transport::Http {
            url: "http://127.0.0.1:1/mcp/x".into(),
            headers: [("authorization".to_string(), "Bearer t".to_string())].into(),
        };
        let spec =
            ServerSpec::new(IMAGE_SERVER, address).with_tool_timeout(Duration::from_secs(360));
        assert_eq!(
            codex_mcp_entry(&spec),
            json!({
                "url": "http://127.0.0.1:1/mcp/x",
                "http_headers": { "authorization": "Bearer t" },
                "tool_timeout_sec": 360,
            })
        );
    }
}
