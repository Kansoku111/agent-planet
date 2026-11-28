//! **The list of everything that is not implemented yet.** Every method the UI calls has either a
//! real handler in its feature's module or one row in [`STUBS`]. When a feature implements a
//! method, delete its row: registering a name twice panics, so this list cannot go stale.
//!
//! A stub must not break the screen and must not claim something happened that did not.

use anyhow::bail;
use serde_json::{Value, json};

use super::Router;
use crate::hello;

#[derive(Clone, Copy, Debug)]
pub enum Stub {
    /// Does nothing; the UI takes the `null` result as "nothing happened".
    Nothing,
    /// A read, answered with empty data in the shape its caller reads.
    Empty(fn() -> Value),
    /// For callers that would report success ("saved", "deleted"), drop what the user typed, or
    /// crash on any successful reply: the request fails, and the UI shows why where the user acted.
    Unavailable,
}

use Stub::{Empty, Nothing, Unavailable};

pub const STUBS: &[(&str, Stub)] = &[
    // Ordinary tasks.
    // For whoever implements these (and the team methods): the UI still sends toolMode "ptc" in
    // drafts. PTC is not part of this app, so accept it, run the task as "native" and report
    // toolMode "native" in the summaries (docs/spec/protocol.md).
    ("thread.create", Nothing),
    ("thread.get", Empty(|| json!({ "turns": [] }))),
    ("thread.send", Unavailable),
    ("thread.steer", Unavailable),
    (
        "thread.messageStatus",
        Empty(|| json!({ "status": "missing" })),
    ),
    ("thread.cancel", Nothing),
    ("thread.update", Nothing),
    ("thread.remove", Nothing),
    ("permission.respond", Nothing),
    ("attachment.add", Nothing),
    ("subagents.list", Empty(|| json!({ "subagents": [] }))),
    // Skills.
    ("skills.list", Empty(no_skills)),
    ("skills.overview", Empty(no_skills)),
    ("skills.translate", Nothing),
    ("skills.delete", Unavailable),
    // Projects and files.
    ("workspace.pick", Empty(|| json!({ "path": null }))),
    ("workspace.add", Nothing),
    ("workspace.remove", Nothing),
    ("workspace.open", Nothing),
    ("workspace.git", Empty(|| json!({ "git": null }))),
    ("folder.pick", Empty(|| json!({ "path": null }))),
    ("project.create", Unavailable),
    ("project.rename", Nothing),
    ("project.color", Nothing),
    ("project.hide", Nothing),
    ("file.stat", Empty(|| json!({ "files": {} }))),
    ("file.open", Empty(|| json!({ "revealed": false }))),
    // Settings and the app.
    ("settings.update", Unavailable),
    ("app.restart", Unavailable),
    // Accounts, keys and sign-in. Nothing is stored yet.
    ("account.setKey", Unavailable),
    ("account.verify", Empty(|| json!({ "check": null }))),
    ("account.setWorkspace", Unavailable),
    ("account.removeKey", Nothing),
    (
        "commandCode.refresh",
        Empty(|| json!({ "accounts": hello::accounts() })),
    ),
    ("localLlm.set", Unavailable),
    ("localLlm.remove", Nothing),
    ("chatgpt.login", Nothing),
    ("chatgpt.cancel", Nothing),
    ("chatgpt.logout", Nothing),
    (
        "chatgpt.usage",
        Empty(|| json!({ "usage": hello::chatgpt_usage() })),
    ),
    (
        "codex.account",
        Empty(|| json!({ "account": hello::accounts()["codex"] })),
    ),
    ("codex.login", Nothing),
    ("codex.cancel", Nothing),
    ("codex.logout", Nothing),
    // Usage, updates and models.
    ("usage.get", Empty(|| json!({ "usage": hello::usage() }))),
    ("usage.setAdminKey", Unavailable),
    ("usage.removeAdminKey", Nothing),
    (
        "updates.check",
        Empty(|| json!({ "updates": hello::updates() })),
    ),
    (
        "updates.updateClaude",
        Empty(|| json!({ "updates": hello::updates() })),
    ),
    (
        "updates.installApp",
        Empty(|| json!({ "updates": hello::updates() })),
    ),
    (
        "modelUpdate.check",
        Empty(|| json!({ "modelUpdate": hello::model_update(), "busy": false })),
    ),
    (
        "catalog.refresh",
        Empty(|| json!({ "catalog": hello::catalog() })),
    ),
    // GP (Codex).
    ("codex.models", Empty(|| json!({ "models": [] }))),
    ("codex.skills", Empty(no_skills)),
    ("codex.task.create", Nothing),
    ("codex.task.get", Nothing),
    ("codex.task.send", Nothing),
    ("codex.task.stop", Nothing),
    ("codex.task.update", Nothing),
    ("codex.task.remove", Nothing),
    (
        "codex.task.permissions",
        Empty(|| json!({ "permissions": [] })),
    ),
    ("codex.task.respond", Nothing),
    ("codex.task.answer", Nothing),
    // CL (Claude Code) and its terminal.
    ("terminal.create", Nothing),
    (
        "terminal.attach",
        Empty(|| json!({ "snapshot": "", "size": { "cols": 80, "rows": 24 } })),
    ),
    ("terminal.detach", Nothing),
    ("terminal.input", Nothing),
    ("terminal.interrupt", Nothing),
    ("terminal.conversation", Nothing),
    ("terminal.dialog", Empty(|| json!({ "dialog": null }))),
    ("terminal.choose", Nothing),
    ("terminal.respond", Nothing),
    ("terminal.answer", Unavailable),
    ("terminal.skills", Empty(no_skills)),
    ("terminal.send", Unavailable),
    ("terminal.resize", Nothing),
    ("terminal.insertFile", Nothing),
    ("terminal.restart", Nothing),
    ("terminal.configure", Nothing),
    ("terminal.stop", Nothing),
    ("terminal.update", Nothing),
    ("terminal.remove", Nothing),
    // Teams.
    ("team.claudeAuth", Nothing),
    ("team.create", Nothing),
    ("team.update", Nothing),
    ("team.changeLeader", Nothing),
    ("team.childTurns", Empty(|| json!({ "turns": [] }))),
    ("team.approve", Nothing),
    ("team.dismissAsk", Nothing),
    ("team.deliver", Nothing),
    ("team.message", Nothing),
    ("team.steerFollowup", Nothing),
    ("team.dropFollowup", Nothing),
    ("team.removeChild", Nothing),
    ("team.stopChild", Nothing),
    ("team.stopAll", Nothing),
    ("fallback.confirmClaude", Nothing),
    // Task presets.
    ("preset.inspect", Unavailable),
    ("preset.create", Unavailable),
    ("preset.get", Nothing),
    ("preset.evidence", Nothing),
    ("preset.stop", Nothing),
    ("preset.resume", Nothing),
    ("preset.message", Unavailable),
    ("preset.deliver", Nothing),
    // Side chats.
    (
        "sideChat.get",
        Empty(|| json!({ "chat": null, "turns": [] })),
    ),
    ("sideChat.send", Nothing),
    ("sideChat.stop", Nothing),
    ("sideChat.reset", Nothing),
    // Phones (remote access).
    ("remote.set", Nothing),
    ("remote.rotate", Nothing),
    (
        "remote.recheck",
        Empty(|| json!({ "remoteAccess": hello::remote_access() })),
    ),
    ("remote.allowFirewall", Nothing),
];

fn no_skills() -> Value {
    json!({ "skills": [] })
}

pub fn register(router: &mut Router) {
    for &(method, stub) in STUBS {
        router.add(method, move |_, _| async move {
            match stub {
                Nothing => Ok(Value::Null),
                Empty(reply) => Ok(reply()),
                Unavailable => {
                    bail!("この操作は Agent Desk Pi ではまだ使えません（未実装: {method}）")
                }
            }
        });
    }
}
