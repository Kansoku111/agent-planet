//! The state a window starts from (`AppState` in web/src/types.ts), sent as the `hello` frame.
//!
//! Settings, accounts, models and tasks come from their managers. The sections of features that
//! are not ported yet are the empty state of a new installation. `npm run ui:smoke` type-checks
//! this against the UI's types.

use serde_json::{Value, json};

use crate::app::App;
use crate::desktop;
use crate::gp;
use crate::ops::remote::RemoteAccess;

/// The UI's names (not ad-core's serde names: it calls full access "danger-full-access").
pub const PERMISSION_MODES: [&str; 3] = ["read-only", "workspace-write", "danger-full-access"];

/// The state for a window on this PC, or (with `remote`) for a phone: it is told neither the
/// remote access link nor a sign-in's device code.
pub fn state_for(app: &App, remote: bool) -> Value {
    let mut state = full_state(app);
    if remote {
        state["app"]["remote"] = true.into();
        state["codexLogin"] = json!({ "phase": "idle" });
        state["remoteAccess"] = RemoteAccess::viewer();
    }
    state
}

pub fn full_state(app: &App) -> Value {
    let agy = app.agy.view();
    json!({
        "app": app_info(app),
        "settings": app.backend.settings_json(),
        "accounts": app.accounts_json(),
        "catalog": app.catalog(),
        "taskPresets": app.presets.list(),
        "threads": app.tasks.summaries(),
        "codexTasks": codex_tasks(app),
        "codexModels": app.gp.runner.cached_models(),
        // Antigravity's models, as `agy:<id>` in the pickers; empty without agy.
        "agyModels": agy["models"],
        "agyStatus": agy["status"],
        "agyVersion": agy["version"],
        "agyTasks": crate::agy_tasks::task_list(app),
        "terminals": app.claude.list(),
        "teams": app.teams.list(),
        // The old app ran one dsh process per mode; here the agent runs in this process.
        "runtime": PERMISSION_MODES.iter().map(|mode| (mode.to_string(), "ready".into())).collect::<serde_json::Map<_, _>>(),
        "login": app.backend.login_state(),
        "codexLogin": app.gp.account.login_state().to_json(),
        // The Codex account's allowance; null until read.
        "chatgptUsage": app.gp.usage(),
        "claudeLimits": app.ops.usage.claude_limits(),
        "openTargets": { "terminal": desktop::has_terminal() },
        "permissionModes": PERMISSION_MODES,
        "updates": app.ops.update.view(),
        "modelUpdate": app.ops.models.view(),
        "usage": app.ops.usage.state(),
        "remoteAccess": app.ops.remote.view(),
    })
}

/// The GP tasks, with the team that owns each.
fn codex_tasks(app: &App) -> Vec<Value> {
    let mut tasks = gp::task_list(&app.gp);
    for task in &mut tasks {
        app.teams.decorate_codex(task);
    }
    tasks
}

/// Node's `process.platform` names, which the UI compares with.
fn platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

fn app_info(app: &App) -> Value {
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        // There is no dsh in this app; the UI's type still has the field.
        "dshVersion": "",
        "platform": platform(),
        "dataDir": app.paths.home.to_string_lossy(),
        "myPc": app.paths.my_pc.to_string_lossy(),
        "uiBuild": app.ui_build,
        "remote": false,
        // Browser control is not ported. With no install command the UI shows no install hint,
        // and the Browser Use choice stays disabled.
        "browserUse": { "status": "unsupported", "installCommand": "" },
        "codeModeConsented": app.claude.code_mode_consented(),
        // Whether PTC can be switched on, and why not (new in this app: Node is required for
        // PTC only, docs/ptc.md).
        "ptc": app.tasks.ptc_state(),
        // Damaged files moved aside at startup (new in this app).
        "notices": app.notices(),
    })
}
