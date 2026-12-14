//! AGY tasks (`ad_claude::agy_tasks`): Antigravity's own agent with this app as its window.
//! This module gives the runner the user's agy and settings, and turns what it reports into
//! the protocol's frames (`agyTask`, `agyTurn`, `agyTaskRemoved`).
//!
//! agy runs only while it may not spend the user's AI credits, and on the model the user chose
//! (or AGY's own default): nothing switches it to another one.

use std::sync::{Arc, Weak};

use ad_claude::agy_tasks::{Event, Options, Runner};
use anyhow::Context as _;
use serde_json::{Value, json};

use crate::app::App;
use crate::backend::Backend;
use crate::claude::ClaudeOptions;
use crate::config::AppPaths;
use crate::gp::AppSlot;

pub fn open(
    paths: &AppPaths,
    claude: &ClaudeOptions,
    backend: &Arc<Backend>,
    app: AppSlot,
) -> Arc<Runner> {
    let (request_timeout, stop_timeout, idle) = Options::timing_defaults();
    let (environment, find_agy) = (claude.environment.clone(), claude.find_agy.clone());
    let settings = backend.clone();
    let teams = app.clone();
    Runner::open(Options {
        data_home: paths.home.clone(),
        attachments: paths.attachments.clone(),
        pricer: crate::claude::prices(backend.clone()),
        launch: Arc::new(move || {
            let env = environment();
            let program = find_agy(&env).context("Antigravity の agy が見つかりません。")?;
            if ad_claude::agy::credits_on(&env) {
                anyhow::bail!(ad_claude::agy::CREDITS_ON);
            }
            Ok((program, env))
        }),
        // The instructions meant for AGY, but for a leader whose team keeps them from it.
        instructions: Arc::new(move |task| {
            let app = teams.get().and_then(Weak::upgrade);
            if app
                .as_ref()
                .is_some_and(|app| !app.teams.personalizes_agy(task))
            {
                return String::new();
            }
            let own = settings
                .settings
                .get()
                .agy_instructions(task.model.as_deref());
            // A custom model's orchestrator is also told how to work with its worker.
            let told = app.map(|app| app.bridge.agy_guidance(task));
            [own, told.unwrap_or_default()]
                .into_iter()
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        }),
        // A leader's own team tools and a custom model's worker, which the user chose by
        // starting the team or picking the model.
        trusted_mcp: vec![
            ad_builtin_mcp::team::SERVER_NAME.to_string(),
            crate::bridge::WORKER_SERVER.to_string(),
        ],
        sink: Arc::new(move |event| {
            if let Some(app) = app.get().and_then(Weak::upgrade) {
                forward(&app, event);
            }
        }),
        request_timeout,
        stop_timeout,
        idle,
    })
}

/// Tells the windows and the teams what the runner reports. Only reads the runner back.
fn forward(app: &App, event: Event) {
    // Only queued: the team handles it after the runner is done with it.
    app.teams.agy_event(&event);
    app.presets.agy_event(&event);
    match event {
        Event::Task(mut task) => {
            app.teams.decorate_agy(&mut task);
            app.hub.broadcast("agyTask", json!({ "task": task }));
        }
        Event::Turn { task_id, turn } => {
            if app.hub.watched(&task_id) {
                app.hub
                    .broadcast("agyTurn", json!({ "taskId": task_id, "turn": turn }));
            }
        }
        Event::Removed(id) => {
            app.hub.broadcast("agyTaskRemoved", json!({ "taskId": id }));
            let tasks = app.tasks.clone();
            tokio::spawn(
                async move { tasks.side_chat_source_removed(crate::tasks::AGY, &id).await },
            );
        }
        Event::Approval { task_id } => notify(app, &task_id, "approval"),
        Event::Finished {
            task_id, status, ..
        } => {
            let status = if status == "stopped" {
                "cancelled"
            } else {
                status
            };
            notify(app, &task_id, status);
        }
    }
}

/// Tells the user a task ended or asks something, as for a GP task.
fn notify(app: &App, id: &str, status: &str) {
    let Some(task) = app.agy_tasks.meta(id) else {
        return;
    };
    app.hub.broadcast(
        "notify",
        json!({ "kind": "agy", "agy": true, "taskId": id, "title": task.title, "status": status }),
    );
}

/// The AGY tasks of the hello frame, with the team that leads with each.
pub fn task_list(app: &App) -> Vec<Value> {
    app.agy_tasks
        .list()
        .into_iter()
        .map(|(_, mut task)| {
            app.teams.decorate_agy(&mut task);
            task
        })
        .collect()
}

/// An MCP server the app serves, as ACP's `mcpServers` entry.
pub fn mcp_entry(spec: &ad_builtin_mcp::ServerSpec) -> Value {
    match &spec.transport {
        ad_builtin_mcp::Transport::Http { url, headers } => json!({
            "type": "http", "name": spec.name, "url": url,
            "headers": headers.iter().map(|(name, value)| json!({ "name": name, "value": value })).collect::<Vec<_>>(),
        }),
        ad_builtin_mcp::Transport::Stdio { command, args, env } => json!({
            "name": spec.name, "command": command, "args": args,
            "env": env.iter().map(|(name, value)| json!({ "name": name, "value": value })).collect::<Vec<_>>(),
        }),
    }
}
