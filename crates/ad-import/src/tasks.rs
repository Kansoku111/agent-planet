//! Ordinary tasks: which of the old app's are imported, and their conversion into this app's
//! files (ad-server's `tasks::model`, which kept the old field names).
//!
//! The old conversation ran in a dsh session, which this app cannot resume. As the old app
//! did when it could not resume one (the old server/thread-utils.js `carryoverText`), the
//! next message goes with a summary of the conversation: it is saved as the new session's
//! first message, so that nothing else in the app needs to know about imported tasks.

use std::collections::{BTreeSet, HashSet};

use ad_config::model_value::current_model_value;
use ad_core::{ContentBlock, Message, UserMessage};
use serde_json::{Map, Value, json};

use crate::paths::{PathMap, Place};
use crate::source::{OldHome, read_json};

/// The old app's budget for the summary of the earlier conversation.
const CARRYOVER_CHARS: usize = 24_000;
/// The old app's message for a turn left running by a process that stopped.
const CUT_OFF: &str = "アプリの終了により中断されました。";
const FALLBACK_INTERRUPTED: &str =
    "切り替え中にアプリが終了しました。自動再開せず、現在のモデルと作業状態を確認してください。";
const CARRIED: &str = "旧版の Agent Desk から取り込んだ会話です。旧版の実行状態は引き継げないので、次に送るメッセージと一緒に、ここまでの会話の要約（新しい方から最大 24,000 字）をモデルに渡して続けます。保存されていたモデルが使えない場合は、選び直してください。";
const NOT_CARRIED: &str = "旧版の Agent Desk から取り込んだ会話です。旧版の実行状態は引き継げず、要約に収まる会話もないので、次に送るメッセージからモデルはこれより前のやり取りを知りません。";
const NOTICE_ID: &str = "imported-notice";
const PREVIEW_MARKER: &str = "[agent-desk-preview] ";
const NEW_TITLE: &str = "新しいタスク";

/// One imported task in this app's shape.
#[derive(Clone, Debug)]
pub struct ConvertedTask {
    pub id: String,
    pub title: String,
    /// One entry of `threads.json`.
    pub thread: Value,
    /// `threads/<id>.json`.
    pub transcript: Value,
    /// The model history to continue from (`sessions/<sessionId>.jsonl`); empty when there
    /// is nothing to carry over, and then the thread has no session.
    pub history: Vec<Message>,
    /// Names under `attachments/` that the conversation uses.
    pub attachments: Vec<String>,
    /// What was changed or left out, for the user.
    pub warnings: Vec<String>,
}

/// The session ID of an imported task: its own, so that importing it again writes the same
/// file.
pub fn session_name(id: &str) -> String {
    format!("import-{id}")
}

/// IDs become file names: only those the apps make are accepted.
pub(crate) fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 100
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The old task list.
pub(crate) fn read_index(old: &OldHome) -> Result<Vec<Value>, String> {
    let Some(index) = read_json(&old.join("threads.json"))? else {
        return Ok(Vec::new());
    };
    if index["version"].as_u64().is_some_and(|version| version > 1) {
        return Err("新しい形式の一覧は読めません".into());
    }
    match index.get("threads") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(threads)) => Ok(threads.clone()),
        Some(_) => Err("一覧の形が違います".into()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Kind {
    Ordinary,
    /// A worker task of the removed two-model consultation; the old app never listed it.
    Ab,
    /// The hidden task behind a side chat.
    SideChat,
    Team,
    Preset,
    /// Its folder is inside the old data folder, which this app must not write to.
    InsideOldData,
    Invalid,
}

fn set(value: &Value) -> bool {
    !matches!(value, Value::Null | Value::Bool(false))
}

pub(crate) fn classify(entry: &Value, paths: &PathMap) -> Kind {
    if !entry["id"].as_str().is_some_and(safe_id) {
        Kind::Invalid
    } else if set(&entry["ab"]) {
        Kind::Ab
    } else if set(&entry["sideChatOf"]) {
        Kind::SideChat
    } else if set(&entry["team"]) {
        Kind::Team
    } else if set(&entry["preset"]) {
        Kind::Preset
    } else {
        match entry["workspace"].as_str().filter(|text| !text.is_empty()) {
            None => Kind::Invalid,
            Some(workspace) => match paths.place(workspace) {
                Place::InsideOldData => Kind::InsideOldData,
                _ => Kind::Ordinary,
            },
        }
    }
}

pub(crate) fn title_of(entry: &Value) -> String {
    match entry["title"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        Some(title) => title.chars().take(200).collect(),
        None => NEW_TITLE.into(),
    }
}

/// A time or count of the old files, which JavaScript may have written as a fraction.
fn number(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map(|n| n.round() as u64)
    })
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn permission_mode(value: &Value) -> &str {
    match value.as_str() {
        Some(mode @ ("read-only" | "workspace-write" | "danger-full-access")) => mode,
        // The removed `chat-web` and anything unknown: never wider.
        _ => "read-only",
    }
}

/// Counts what could not be kept as it was, to say so once.
#[derive(Default)]
struct Dropped {
    turns: usize,
    items: usize,
    receipts: usize,
}

fn files(value: &Value) -> Vec<Value> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|image| {
            let file = image["file"].as_str()?;
            Some(json!({
                "file": file,
                "mimeType": text(&image["mimeType"]),
                "name": text(&image["name"]),
            }))
        })
        .collect()
}

/// Copies `key` from `source` when it passes `valid`.
fn keep(target: &mut Map<String, Value>, source: &Map<String, Value>, key: &str, valid: bool) {
    if valid && let Some(value) = source.get(key) {
        target.insert(key.to_owned(), value.clone());
    }
}

fn normal_item(item: &Value, turn: u64, fallback_id: String) -> Option<Value> {
    let Value::Object(source) = item else {
        return None;
    };
    let kind = source.get("type")?.as_str()?;
    let mut out = source.clone();
    let id = match source.get("id").and_then(Value::as_str) {
        Some(id) => id.to_owned(),
        None => fallback_id,
    };
    match kind {
        "agent" | "thought" => {
            out.insert("id".into(), id.into());
            out.insert("text".into(), text(&item["text"]).into());
        }
        "notice" => {
            out.insert("id".into(), id.into());
            let level = item["level"].as_str().unwrap_or("info");
            out.insert("level".into(), level.into());
            out.insert("text".into(), text(&item["text"]).into());
        }
        "tool" => {
            out.insert("id".into(), id.into());
            out.insert("name".into(), text(&item["name"]).into());
            out.insert("kind".into(), text(&item["kind"]).into());
            let status = item["status"]
                .as_str()
                .filter(|s| matches!(*s, "pending" | "in_progress" | "completed" | "failed"))
                .unwrap_or("failed");
            out.insert("status".into(), status.into());
            match source.get("output") {
                None | Some(Value::String(_)) => {}
                Some(Value::Null) => {
                    out.remove("output");
                }
                Some(other) => {
                    out.insert("output".into(), other.to_string().into());
                }
            }
            for key in ["startedAt", "endedAt"] {
                match source.get(key).and_then(number) {
                    Some(at) => out.insert(key.into(), at.into()),
                    None => out.remove(key),
                };
            }
            if !matches!(
                item["decision"].as_str(),
                Some("allowed" | "rejected" | "cancelled")
            ) {
                out.remove("decision");
            }
            // A question of a run that is over cannot be answered.
            out.remove("permission");
        }
        "steer" => {
            out.insert("id".into(), id.into());
            out.insert("text".into(), text(&item["text"]).into());
            out.insert("images".into(), Value::Array(files(&item["images"])));
            let at = number(&item["at"]).unwrap_or(turn);
            out.insert("at".into(), at.into());
            for key in ["messageId", "delivery"] {
                if !source.get(key).is_some_and(Value::is_string) {
                    out.remove(key);
                }
            }
        }
        // Kinds only the old app wrote (`plan`) are shown as they are.
        _ => {}
    }
    Some(Value::Object(out))
}

/// The end of the last thing that happened in a turn.
fn last_activity(started: u64, items: &[Value]) -> u64 {
    items
        .iter()
        .filter_map(|item| match item["type"].as_str() {
            Some("tool") => number(&item["endedAt"]).or_else(|| number(&item["startedAt"])),
            Some("steer") => number(&item["at"]),
            _ => None,
        })
        .fold(started, u64::max)
}

fn normal_turn(turn: &Value, at: usize, created: u64, dropped: &mut Dropped) -> Option<Value> {
    let Value::Object(source) = turn else {
        return None;
    };
    let id = match source.get("id").and_then(Value::as_str) {
        Some(id) => id.to_owned(),
        None => format!("imported-turn-{at}"),
    };
    let started = number(&turn["startedAt"]).unwrap_or(created);
    let mut items = Vec::new();
    for (index, item) in turn["items"].as_array().into_iter().flatten().enumerate() {
        match normal_item(item, started, format!("imported-item-{at}-{index}")) {
            Some(item) => items.push(item),
            None => dropped.items += 1,
        }
    }
    let mut status = turn["status"]
        .as_str()
        .filter(|s| matches!(*s, "running" | "done" | "cancelled" | "error"))
        .unwrap_or("done");
    let mut ended = number(&turn["endedAt"]);
    let mut error = match &turn["error"] {
        Value::Object(error) if error.get("message").is_some_and(Value::is_string) => {
            let mut out = json!({ "message": error["message"] });
            if let Some(detail) = error.get("detail").filter(|detail| detail.is_string()) {
                out["detail"] = detail.clone();
            }
            out
        }
        Value::String(message) => json!({ "message": message }),
        _ => Value::Null,
    };
    // As the old app closed a turn its process left running.
    if status == "running" {
        let end = last_activity(started, &items);
        status = "error";
        ended = Some(end);
        error = json!({ "message": CUT_OFF });
        for item in &mut items {
            if item["type"] == "tool"
                && matches!(item["status"].as_str(), Some("pending" | "in_progress"))
            {
                item["status"] = "failed".into();
                item["endedAt"] = end.into();
            }
        }
    }
    let user = &turn["user"];
    let mut sent = json!({ "text": text(&user["text"]), "images": files(&user["images"]) });
    if user["messageId"].is_string() {
        sent["messageId"] = user["messageId"].clone();
    }
    let mut out = Map::new();
    out.insert("id".into(), id.clone().into());
    out.insert("startedAt".into(), started.into());
    out.insert("endedAt".into(), ended.map_or(Value::Null, Value::from));
    out.insert("status".into(), status.into());
    let stop = turn["stopReason"].as_str().map_or(Value::Null, Value::from);
    out.insert("stopReason".into(), stop);
    out.insert("error".into(), error);
    out.insert("user".into(), sent);
    for key in [
        "usage",
        "totalScore",
        "executedModel",
        "usageFallbackRoutes",
        "usageFallback",
        "selectionChangedDuringRun",
    ] {
        keep(&mut out, source, key, !turn[key].is_null());
    }
    keep(
        &mut out,
        source,
        "outputSpeed",
        turn["outputSpeed"]["state"] == "done",
    );
    // A switch that was waiting for the old app to go on never goes on here.
    if out
        .get("usageFallback")
        .is_some_and(|fallback| fallback["status"] == "pending")
        && let Some(fallback) = out.get_mut("usageFallback")
    {
        fallback["status"] = "interrupted".into();
        items.push(json!({
            "type": "notice", "id": format!("fallback-interrupted-{id}"),
            "level": "warning", "text": FALLBACK_INTERRUPTED,
        }));
    }
    out.insert("items".into(), Value::Array(items));
    Some(Value::Object(out))
}

fn normal_receipt(receipt: &Value) -> Option<Value> {
    let message_id = receipt["messageId"].as_str()?;
    let payload = &receipt["payload"];
    payload.as_object()?;
    let status = receipt["status"]
        .as_str()
        .filter(|status| matches!(*status, "accepted" | "pending"))?;
    let kind = receipt["kind"]
        .as_str()
        .filter(|kind| matches!(*kind, "send" | "steer"))?;
    Some(json!({
        "messageId": message_id,
        "payload": { "text": text(&payload["text"]), "images": files(&payload["images"]) },
        "status": status,
        "kind": kind,
        "turnId": receipt["turnId"].as_str()?,
    }))
}

/// The old document with its running turn put back (the old transcript-writer.js).
fn read_transcript(old: &OldHome, id: &str, warnings: &mut Vec<String>) -> Result<Value, String> {
    let threads = old.join("threads");
    let Some(mut document) = read_json(&threads.join(format!("{id}.json")))
        .map_err(|error| format!("会話の記録を{error}"))?
    else {
        return Ok(Value::Null);
    };
    if document["version"].as_u64().is_some_and(|v| v > 1) {
        return Err("会話の記録が新しい形式のため読めません".into());
    }
    if !document.is_object() || !(document["turns"].is_array() || document["turns"].is_null()) {
        return Err("会話の記録の形が違うため読めません".into());
    }
    let live = match read_json(&threads.join(format!("{id}.live.json"))) {
        Ok(live) => live,
        Err(_) => {
            warnings.push("実行中だったターンの記録が読めないため、その分は含みません。".into());
            None
        }
    };
    if let Some(live) = live
        && document["revision"].is_string()
        && live["revision"] == document["revision"]
        && let Some(turn_id) = live["turn"]["id"].as_str()
    {
        if !document["turns"].is_array() {
            document["turns"] = json!([]);
        }
        if let Some(turns) = document["turns"].as_array_mut() {
            match turns.iter_mut().find(|turn| turn["id"] == turn_id) {
                Some(turn) => *turn = live["turn"].clone(),
                None => turns.push(live["turn"].clone()),
            }
        }
    }
    Ok(document)
}

/// An attachment name the apps make: `<hex>.<image extension>` or `<uuid>/<safe name>`.
pub(crate) fn is_attachment_name(file: &str) -> bool {
    let hex = |text: &str| {
        text.chars()
            .all(|c| matches!(c, 'a'..='f' | '0'..='9' | '-'))
    };
    if let Some((id, name)) = file.split_once('/') {
        return id.len() == 36
            && hex(id)
            && !name.is_empty()
            && !name.chars().all(|c| c == '.')
            && !name.chars().any(|c| "/\\:*?\"<>|".contains(c) || c < ' ');
    }
    file.rsplit_once('.').is_some_and(|(stem, extension)| {
        !stem.is_empty() && hex(stem) && matches!(extension, "png" | "jpg" | "gif" | "webp")
    })
}

/// The attached files and image previews the conversation shows.
fn used_attachments(turns: &[Value], receipts: &[Value]) -> Vec<String> {
    let mut used = BTreeSet::new();
    let mut add = |images: &Value| {
        for image in images.as_array().into_iter().flatten() {
            if let Some(file) = image["file"].as_str() {
                used.insert(file.to_owned());
            }
        }
    };
    for turn in turns {
        add(&turn["user"]["images"]);
        for item in turn["items"].as_array().into_iter().flatten() {
            if item["type"] == "steer" {
                add(&item["images"]);
            }
        }
    }
    for receipt in receipts {
        add(&receipt["payload"]["images"]);
    }
    for turn in turns {
        for item in turn["items"].as_array().into_iter().flatten() {
            let Some(output) = item["output"].as_str().filter(|_| item["type"] == "tool") else {
                continue;
            };
            for (at, _) in output.match_indices(PREVIEW_MARKER) {
                let rest = &output[at + PREVIEW_MARKER.len()..];
                let end = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '.'))
                    .unwrap_or(rest.len());
                used.insert(rest[..end].trim_end_matches('.').to_owned());
            }
        }
    }
    used.into_iter()
        .filter(|file| is_attachment_name(file))
        .collect()
}

fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_owned(),
    }
}

/// Each prompt with the agent's final answer, oldest first, keeping the newest turns that
/// fit (the old `conversationExcerpt`).
fn excerpt(turns: &[Value], budget: usize) -> String {
    let mut parts = Vec::new();
    let mut used = 0;
    for turn in turns.iter().rev() {
        let items = turn["items"].as_array().map_or(&[][..], Vec::as_slice);
        // The reply is every message after the last tool call; earlier ones are narration.
        let after_tools = items
            .iter()
            .rposition(|item| item["type"] == "tool")
            .map_or(0, |at| at + 1);
        let answer = items[after_tools..]
            .iter()
            .filter(|item| item["type"] == "agent")
            .filter_map(|item| item["text"].as_str().filter(|text| !text.is_empty()))
            .collect::<Vec<_>>()
            .join("\n\n");
        let tools = items.iter().filter(|item| item["type"] == "tool").count();
        let mut lines = vec![format!(
            "User: {}",
            clip(turn["user"]["text"].as_str().unwrap_or_default(), 2000)
        )];
        lines.extend(
            items
                .iter()
                .filter(|item| item["type"] == "steer")
                .filter_map(|item| item["text"].as_str().filter(|text| !text.is_empty()))
                .map(|text| format!("User (while the assistant worked): {}", clip(text, 1000))),
        );
        lines.push(if answer.is_empty() {
            let status = turn["status"].as_str().unwrap_or("done");
            let said = if status == "done" {
                "no reply text"
            } else {
                status
            };
            format!("Assistant: ({said})")
        } else {
            format!("Assistant: {}", clip(&answer, 3000))
        });
        if tools > 0 {
            let plural = if tools == 1 { "" } else { "s" };
            lines.push(format!(
                "(the assistant used {tools} tool call{plural} in this turn)"
            ));
        }
        let entry = lines.join("\n");
        let length = entry.chars().count();
        if used + length > budget {
            break;
        }
        used += length;
        parts.push(entry);
    }
    parts.reverse();
    parts.join("\n\n")
}

/// The first message of the imported task's new session; `moved_to` is the task's new
/// folder when it moved.
fn carryover(turns: &[Value], moved_to: Option<&str>, paths: &PathMap) -> Option<Message> {
    let excerpt = excerpt(turns, CARRYOVER_CHARS);
    if excerpt.is_empty() {
        return None;
    }
    // The old folder is not to be written to, so it is not named where work goes on.
    let excerpt = paths.rewrite_text(&excerpt);
    let mut lines = vec![
        "[Context from Agent Desk] This conversation was imported from the previous version of Agent Desk and continues in a new session (the previous session cannot be resumed).".to_owned(),
    ];
    if let Some(new) = moved_to {
        lines.push(format!(
            "The working folder moved: its files were copied to {new}. Work there; do not use the earlier location."
        ));
    }
    lines.extend([
        "Earlier turns, oldest first. Files in the workspace already reflect any changes made during them:".to_owned(),
        "<previous_conversation>".to_owned(),
        excerpt,
        "</previous_conversation>".to_owned(),
        "Continue from here with the request below.".to_owned(),
    ]);
    // The same time on every import, so that the same conversation gives the same file.
    let at = turns
        .last()
        .and_then(|turn| number(&turn["endedAt"]).or_else(|| number(&turn["startedAt"])))
        .unwrap_or(0);
    Some(Message::User(UserMessage {
        content: vec![ContentBlock::text(lines.join("\n"))],
        timestamp: i64::try_from(at).unwrap_or(0),
    }))
}

/// Converts one ordinary task. `importable` are the IDs this app has or is about to get.
pub(crate) fn convert(
    old: &OldHome,
    entry: &Value,
    paths: &PathMap,
    importable: &HashSet<String>,
) -> Result<ConvertedTask, String> {
    let Value::Object(source) = entry else {
        return Err("一覧の記録の形が違います".into());
    };
    let id = entry["id"]
        .as_str()
        .filter(|id| safe_id(id))
        .ok_or("ID が不正です")?;
    let title = title_of(entry);
    let mut warnings = Vec::new();
    let document = read_transcript(old, id, &mut warnings)?;
    if document.is_null() && !entry["sessionId"].is_null() {
        warnings.push("会話の記録のファイルがないため、一覧の項目だけを取り込みました。".into());
    }
    let created = number(&entry["createdAt"]).unwrap_or(0);
    let mut dropped = Dropped::default();
    let mut turns = Vec::new();
    for (at, turn) in document["turns"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        match normal_turn(turn, at, created, &mut dropped) {
            Some(turn) => turns.push(turn),
            None => dropped.turns += 1,
        }
    }
    let mut receipts: Vec<Value> = Vec::new();
    for receipt in document["receipts"].as_array().into_iter().flatten() {
        match normal_receipt(receipt) {
            Some(receipt) => {
                receipts.retain(|known| known["messageId"] != receipt["messageId"]);
                receipts.push(receipt);
            }
            None => dropped.receipts += 1,
        }
    }
    for (count, what) in [
        (dropped.turns, "ターン"),
        (dropped.items, "ターン内の項目"),
        (dropped.receipts, "送信の受領記録"),
    ] {
        if count > 0 {
            warnings.push(format!("形が壊れていた{what} {count} 件は含みません。"));
        }
    }

    let workspace = text(&entry["workspace"]);
    let moved = match paths.place(&workspace) {
        Place::MyPc(new) => Some(new),
        _ => None,
    };
    let message = carryover(&turns, moved.as_deref(), paths);

    let mut thread = source.clone();
    // Run state the old app did not save, and keys of removed features or of the old
    // session (a goal ran inside dsh).
    for key in [
        "status",
        "pendingApproval",
        "ab",
        "carryover",
        "restoreNote",
        "goal",
        "usageFallbackPreparing",
        "pinned",
        "score",
        "fallbackTo",
        "usageFallbackFrom",
    ] {
        thread.remove(key);
    }
    thread.insert("title".into(), title.clone().into());
    thread.insert(
        "workspace".into(),
        moved.unwrap_or_else(|| workspace.clone()).into(),
    );
    let model = entry["model"]
        .as_str()
        .filter(|model| !model.is_empty())
        .map_or(Value::Null, |model| current_model_value(model).into());
    thread.insert("model".into(), model);
    thread.insert("effort".into(), text(&entry["effort"]).into());
    let mode = permission_mode(&entry["permissionMode"]);
    thread.insert("permissionMode".into(), mode.into());
    thread.insert("toolMode".into(), "native".into());
    thread.insert("createdAt".into(), created.into());
    let updated = number(&entry["updatedAt"]).unwrap_or(created);
    thread.insert("updatedAt".into(), updated.into());
    thread.insert("archived".into(), (entry["archived"] == true).into());
    if let Some(pinned) = entry["pinned"].as_bool() {
        thread.insert("pinned".into(), pinned.into());
    }
    keep(&mut thread, source, "score", entry["score"].is_object());
    // The old context use described the old session.
    thread.insert("usage".into(), Value::Null);
    if thread.remove("usageFallbackPending").is_some() {
        thread.insert("usageFallbackInterrupted".into(), true.into());
    }
    // Links between tasks only make sense when the other side comes too: a task handed
    // over to one that is not imported would otherwise refuse every message.
    for key in ["fallbackTo", "usageFallbackFrom"] {
        let link = &entry[key];
        if link.is_null() {
            continue;
        }
        let here = link["kind"] == "thread"
            && link["id"]
                .as_str()
                .is_some_and(|id| importable.contains(id));
        if here {
            thread.insert(key.into(), link.clone());
        } else if key == "fallbackTo" {
            warnings.push(
                "別のタスクに引き継がれていましたが、引き継ぎ先は取り込んでいません。このタスクから続けられるようにしました。".into(),
            );
        }
    }
    let session = message.as_ref().map(|_| session_name(id));
    thread.insert("sessionId".into(), session.map_or(Value::Null, Value::from));

    let attachments = used_attachments(&turns, &receipts);
    if let Some(last) = turns.last_mut()
        && let Some(items) = last["items"].as_array_mut()
    {
        let said = if message.is_some() {
            CARRIED
        } else {
            NOT_CARRIED
        };
        items.retain(|item| item["id"] != NOTICE_ID);
        items.push(json!({ "type": "notice", "id": NOTICE_ID, "level": "info", "text": said }));
    }
    Ok(ConvertedTask {
        id: id.to_owned(),
        title,
        thread: Value::Object(thread),
        transcript: json!({
            "version": 1, "turns": turns, "receipts": receipts, "revision": 1,
        }),
        history: message.into_iter().collect(),
        attachments,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_names_the_apps_make_are_attachments() {
        for good in [
            "0a1b-2c.png",
            "550e8400-e29b-41d4-a716-446655440000/報告 1.pdf",
        ] {
            assert!(is_attachment_name(good), "{good}");
        }
        for bad in [
            "../x.png",
            "x.png",
            "ab.exe",
            "550e8400-e29b-41d4-a716-446655440000/..",
            "550e8400-e29b-41d4-a716-446655440000/a/b",
            "550e8400-e29b-41d4-a716-446655440000/a\\b",
        ] {
            assert!(!is_attachment_name(bad), "{bad}");
        }
    }

    #[test]
    fn the_summary_keeps_the_newest_turns_and_the_final_answers() {
        let turn = |n: usize| {
            json!({ "status": "done", "user": { "text": format!("question {n}") }, "items": [
                { "type": "agent", "text": "narration" },
                { "type": "tool" },
                { "type": "steer", "text": "also this" },
                { "type": "agent", "text": format!("answer {n}") },
            ] })
        };
        let all = excerpt(&[turn(1), turn(2)], 10_000);
        assert_eq!(
            all,
            "User: question 1\nUser (while the assistant worked): also this\nAssistant: answer 1\n(the assistant used 1 tool call in this turn)\n\nUser: question 2\nUser (while the assistant worked): also this\nAssistant: answer 2\n(the assistant used 1 tool call in this turn)"
        );
        // Less than both entries together (the blank line between them is not counted).
        let one = excerpt(&[turn(1), turn(2)], all.chars().count() - 3);
        assert!(one.starts_with("User: question 2"), "{one}");
        assert_eq!(excerpt(&[turn(1)], 10), "");
        assert_eq!(clip("あいうえお", 3), "あいう…");
    }
}
