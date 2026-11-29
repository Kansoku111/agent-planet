//! The state a window starts from (`AppState` in web/src/types.ts), sent as the `hello` frame.
//!
//! Settings, accounts, models and tasks come from their managers. The sections of features that
//! are not ported yet are the empty state of a new installation. `npm run ui:smoke` type-checks
//! this against the UI's types.

use serde_json::{Value, json};

use crate::app::App;
use crate::config::DEFAULT_PORT;
use crate::desktop;

/// The UI's names (not ad-core's serde names: it calls full access "danger-full-access").
pub const PERMISSION_MODES: [&str; 3] = ["read-only", "workspace-write", "danger-full-access"];

pub fn full_state(app: &App) -> Value {
    let accounts = app.backend.accounts_json();
    let chatgpt_usage = chatgpt_usage(&accounts);
    json!({
        "app": app_info(app),
        "settings": app.backend.settings_json(),
        "accounts": accounts,
        "catalog": app.setup.catalog(),
        "taskPresets": [],
        "threads": app.tasks.summaries(),
        "codexTasks": [],
        "codexModels": [],
        "terminals": app.claude.list(),
        "teams": [],
        // The old app ran one dsh process per mode; here the agent runs in this process.
        "runtime": PERMISSION_MODES.iter().map(|mode| (mode.to_string(), "ready".into())).collect::<serde_json::Map<_, _>>(),
        "login": app.backend.login_state(),
        "codexLogin": { "phase": "idle" },
        "chatgptUsage": chatgpt_usage,
        "claudeLimits": null,
        "openTargets": { "terminal": desktop::has_terminal() },
        "permissionModes": PERMISSION_MODES,
        "updates": updates(),
        "modelUpdate": model_update(),
        "usage": usage(),
        "remoteAccess": remote_access(),
    })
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
        // Phones (remote access) are not implemented; every window is on this PC.
        "remote": false,
        // Browser control is not ported. With no install command the UI shows no install hint,
        // and the Browser Use choice stays disabled.
        "browserUse": { "status": "unsupported", "installCommand": "" },
        "codeModeConsented": app.claude.code_mode_consented(),
        // Damaged files moved aside at startup (new in this app).
        "notices": app.notices(),
    })
}

/// The ChatGPT usage limits are not read yet. Not null, which the UI shows as "checking"
/// forever.
pub fn chatgpt_usage(accounts: &Value) -> Value {
    if accounts["chatgpt"]["signedIn"] == true {
        json!({ "status": "error", "message": "ChatGPT の利用状況の表示はまだ移していません" })
    } else {
        json!({ "status": "signed-out" })
    }
}

pub fn updates() -> Value {
    let release = json!({ "installed": "", "available": null, "error": null, "prompt": null });
    json!({
        "checking": false,
        "checkedAt": null,
        "source": false,
        "dsh": release,
        "codex": release,
        "claude": { "installed": null, "available": null, "error": null, "updating": false },
        "app": null,
    })
}

pub fn model_update() -> Value {
    json!({
        "phase": "idle",
        "checkedAt": null,
        "latest": null,
        "source": null,
        "error": null,
        "lastAdded": null,
        "models": [],
        "account": { "status": null, "checkedAt": null, "retired": [] },
        "commandCode": { "checkedAt": null, "error": false, "skipped": 0, "checking": false, "applied": false, "applyError": false },
        "opencodeGo": null,
    })
}

pub fn usage() -> Value {
    json!({
        "local": null,
        "claude": { "status": "none", "source": null, "fetchedAt": null, "message": null, "summary": null },
    })
}

pub fn remote_access() -> Value {
    json!({
        "enabled": false,
        "phase": "off",
        "error": null,
        "port": DEFAULT_PORT + 1,
        "addresses": [],
        "dnsName": null,
        "cli": false,
        "peers": null,
        "login": null,
        "firewall": null,
        "url": null,
        "qrSvg": null,
        "clients": 0,
    })
}
