//! The state a window starts from (`AppState` in web/src/types.ts), sent as the `hello` frame.
//!
//! Everything here is the empty state of a new installation. As features arrive, each section
//! should come from its manager. `npm run ui:smoke` type-checks this against the UI's types.

use serde_json::{Value, json};

use crate::app::App;
use crate::config::DEFAULT_PORT;
use crate::settings;

/// The UI's names (not ad-core's serde names: it calls full access "danger-full-access").
pub const PERMISSION_MODES: [&str; 3] = ["read-only", "workspace-write", "danger-full-access"];

pub fn full_state(app: &App) -> Value {
    json!({
        "app": app_info(app),
        "settings": settings::defaults(&app.paths.my_pc),
        "accounts": accounts(),
        "catalog": catalog(),
        "taskPresets": [],
        "threads": [],
        "codexTasks": [],
        "codexModels": [],
        "terminals": [],
        "teams": [],
        // The old app ran one dsh process per mode; here the agent runs in this process.
        "runtime": PERMISSION_MODES.iter().map(|mode| (mode.to_string(), "ready".into())).collect::<serde_json::Map<_, _>>(),
        "login": { "phase": "idle" },
        "codexLogin": { "phase": "idle" },
        "chatgptUsage": chatgpt_usage(),
        "claudeLimits": null,
        // No "open in terminal" until `workspace.open` is implemented.
        "openTargets": { "terminal": false },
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
        "codeModeConsented": false,
    })
}

/// Not null, which the UI shows as "checking" forever.
pub fn chatgpt_usage() -> Value {
    json!({ "status": "signed-out" })
}

pub fn accounts() -> Value {
    let key = json!({ "configured": false, "masked": null });
    json!({
        // The old describeChatGpt() with no stored sign-in.
        "chatgpt": {
            "signedIn": false, "email": null, "plan": null, "official": true,
            "planEnabled": false, "expiresAt": null, "needsOfficialLogin": false,
        },
        "codex": { "signedIn": false, "email": null, "plan": null },
        "claude": { "configured": false, "masked": null, "workspaceId": null },
        "claudeAdmin": key,
        "deepseek": key,
        "opencodeGo": key,
        "commandCode": { "configured": false, "masked": null, "modelsCheckedAt": null, "modelsFailed": false, "modelsSkipped": 0 },
        "localLlm": { "configured": false, "keyed": false, "masked": null },
        "error": null,
    })
}

pub fn catalog() -> Value {
    json!({
        "providers": {
            "openai-codex": "ChatGPT",
            "anthropic": "Claude",
            "deepseek-official": "DeepSeek",
            "opencode-go": "OpenCode Go",
            "command-code": "Command Code",
            "command-code-claude": "Command Code（Claude）",
            "local-llm": "ローカル LLM",
        },
        "models": [],
        "effortsByModel": {},
        "fallbackEfforts": [
            { "value": "low", "name": "Low" },
            { "value": "medium", "name": "Medium" },
            { "value": "high", "name": "High" },
        ],
    })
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
