//! Reading saved settings of any age (the old app's `migrateSettings`).

use serde::Deserialize as _;
use serde_json::{Map, Value, json};

use super::update::{SKILL_BUTTONS_MAX, saved_routes};
use super::{Settings, TeamSettings};
use crate::model_value::current_model_value;

/// Settings of features that were removed, or old forms already moved into the
/// current keys.
const DROPPED: [&str; 20] = [
    "customInstructions",
    "customInstructionsEnabled",
    "fastMode",
    "checkpoints",
    "abParentHarness",
    "abChildHarness",
    "abParentHarnessEnabled",
    "abChildHarnessEnabled",
    "ecoParentHarness",
    "ecoChildHarness",
    "ecoParentHarnessEnabled",
    "ecoChildHarnessEnabled",
    "observerModel",
    "browserBackend",
    "subagentModels",
    "subagentEfforts",
    "favoriteSkills",
    "teamParentHarness",
    "teamChildHarness",
    // Only the old app's updater of dsh used it.
    "dshUpdateChannel",
];

const PERMISSION_MODES: [&str; 3] = ["read-only", "workspace-write", "danger-full-access"];

/// The saved settings over `defaults`, and the keys whose values were unusable.
pub(super) fn from_saved(
    mut saved: Map<String, Value>,
    defaults: &Settings,
) -> (Settings, Vec<String>) {
    migrate(&mut saved);
    let mut merged = match serde_json::to_value(defaults) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let known: Vec<String> = merged.keys().cloned().collect();
    let mut unusable = Vec::new();
    for (key, value) in saved {
        if !known.contains(&key) {
            merged.insert(key, value);
            continue;
        }
        // One key at a time: a single damaged value must not reset the rest.
        let before = merged.insert(key.clone(), value);
        if Settings::deserialize(&Value::Object(merged.clone())).is_err() {
            unusable.push(key.clone());
            if let Some(before) = before {
                merged.insert(key, before);
            }
        }
    }
    let settings =
        serde_json::from_value(Value::Object(merged)).unwrap_or_else(|_| defaults.clone());
    (settings, unusable)
}

fn migrate(saved: &mut Map<String, Value>) {
    rename_dsh(saved);
    rename_deepseek(saved);
    if !saved
        .get("customInstructionItems")
        .is_some_and(Value::is_array)
        && let Some(body) = saved.get("customInstructions").and_then(Value::as_str)
        && !body.is_empty()
    {
        let enabled = saved.get("customInstructionsEnabled") != Some(&Value::Bool(false));
        let item = json!([{
            "id": "legacy", "title": "既存のカスタム指示", "body": body,
            "enabled": enabled, "targets": { "rpi": true, "claude": true },
        }]);
        saved.insert("customInstructionItems".into(), item);
    }
    // Routes are read leniently, and saves from before them kept a model per provider.
    if saved.contains_key("subagentRoutes") || saved.contains_key("subagentModels") {
        let routes = serde_json::to_value(saved_routes(saved)).unwrap_or(Value::Null);
        saved.insert("subagentRoutes".into(), routes);
    }
    // Saves from before the Skills button kept starred names: the first five.
    if !saved.get("skillButtons").is_some_and(Value::is_array)
        && let Some(favorites) = saved.get("favoriteSkills").and_then(Value::as_object)
    {
        let buttons: Vec<&String> = favorites
            .iter()
            .filter(|(_, starred)| **starred == Value::Bool(true))
            .map(|(name, _)| name)
            .take(SKILL_BUTTONS_MAX)
            .collect();
        saved.insert("skillButtons".into(), json!(buttons));
    }
    migrate_harnesses(saved);
    // A removed permission mode falls back to read-only, never to a wider one.
    if let Some(mode) = saved.get_mut("defaultPermissionMode") {
        narrow_permission(mode);
    }
    if let Some(mode) = saved
        .get_mut("codexDefaults")
        .and_then(Value::as_object_mut)
        .and_then(|defaults| defaults.get_mut("permissionMode"))
    {
        narrow_permission(mode);
    }
    if let Some(teams) = saved.get_mut("agentTeams")
        && teams.is_object()
    {
        // For new teams, a list of child models the user made is kept whichever way of
        // choosing the last team used. A saved team keeps its own way (`from_saved`).
        if teams["freeModels"]
            .as_array()
            .is_some_and(|list| !list.is_empty())
        {
            teams["modelMode"] = "free".into();
        }
        let normalized = TeamSettings::from_saved(teams);
        if let Ok(value) = serde_json::to_value(normalized) {
            *teams = value;
        }
    }
    for key in DROPPED {
        saved.remove(key);
    }
}

fn narrow_permission(mode: &mut Value) {
    if !mode
        .as_str()
        .is_some_and(|mode| PERMISSION_MODES.contains(&mode))
    {
        *mode = json!("read-only");
    }
}

/// The TM harnesses of saves from before they were kept per mode: the shared
/// pair, or before that the TM-only policies and playbooks. Those two lists
/// stay in the file.
fn migrate_harnesses(saved: &mut Map<String, Value>) {
    for (key, shared) in [
        ("tmParentHarness", "teamParentHarness"),
        ("tmChildHarness", "teamChildHarness"),
    ] {
        if saved.get(key).is_some_and(Value::is_string) {
            continue;
        }
        let text = match saved.get(shared).and_then(Value::as_str) {
            Some(text) => text.to_owned(),
            None if key == "tmParentHarness" => legacy_parent_harness(saved),
            None => String::new(),
        };
        if !text.is_empty() || saved.contains_key(key) {
            saved.insert(key.into(), Value::String(text));
        }
    }
}

fn legacy_parent_harness(saved: &Map<String, Value>) -> String {
    let entries = |list: &str, field: &str| -> Vec<Value> {
        saved
            .get(list)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|entry| {
                entry[field]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
            })
            .cloned()
            .collect()
    };
    let policies = entries("teamPolicies", "text");
    let playbooks = entries("teamPlaybooks", "body");
    let text =
        |entry: &Value, field: &str| entry[field].as_str().unwrap_or_default().trim().to_owned();
    if policies.len() == 1 && playbooks.is_empty() {
        return text(&policies[0], "text");
    }
    let sections = policies
        .iter()
        .map(|entry| format!("## {}\n{}", text(entry, "name"), text(entry, "text")))
        .chain(playbooks.iter().map(|entry| {
            let description = text(entry, "description");
            let note = if description.is_empty() {
                String::new()
            } else {
                format!("（{description}）")
            };
            format!("## {}{note}\n{}", text(entry, "name"), text(entry, "body"))
        }));
    sections.collect::<Vec<_>>().join("\n\n")
}

/// Keys and values that named this app's own agent `dsh` (the old app's harness) before it
/// was called Rpi. Runs first: the readers below know only the new names, and an old
/// instruction's targets would otherwise fail to read and be reset.
fn rename_dsh(saved: &mut Map<String, Value>) {
    fn rename_key(map: &mut Map<String, Value>, old: &str, new: &str) {
        if let Some(value) = map.remove(old) {
            map.entry(new).or_insert(value);
        }
    }
    if let Some(Value::Object(routes)) = saved.get_mut("subagentRoutes") {
        rename_key(routes, "dsh", "rpi");
        for route in routes.values_mut() {
            if route.get("target").and_then(Value::as_str) == Some("dsh") {
                route["target"] = json!("rpi");
            }
        }
    }
    for item in saved
        .get_mut("customInstructionItems")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        if let Some(Value::Object(targets)) = item.get_mut("targets") {
            rename_key(targets, "dsh", "rpi");
        }
    }
    if let Some(Value::Object(presets)) = saved.get_mut("taskPresets") {
        rename_key(presets, "reviewDsh", "reviewRpi");
    }
    if let Some(Value::Object(teams)) = saved.get_mut("agentTeams") {
        rename_key(teams, "dshLeader", "rpiLeader");
    }
}

/// Saved model choices of the old `deepseek-official` id, wherever they are.
fn rename_deepseek(saved: &mut Map<String, Value>) {
    fn rename(value: Option<&mut Value>) {
        if let Some(Value::String(text)) = value {
            *text = current_model_value(text);
        }
    }
    rename(saved.get_mut("defaultModel"));
    for route in saved
        .get_mut("usageFallbackRoutes")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        rename(route.get_mut("model"));
    }
    for key in ["taskPresets", "subagentRoutes"] {
        for entry in saved
            .get_mut(key)
            .and_then(Value::as_object_mut)
            .into_iter()
            .flat_map(|map| map.values_mut())
        {
            rename(entry.get_mut("model"));
        }
    }
    rename(
        saved
            .get_mut("agentTeams")
            .and_then(|teams| teams.get_mut("leaderFallback")),
    );
    if let Some(Value::Object(visibility)) = saved.get_mut("modelVisibility") {
        let renamed = std::mem::take(visibility)
            .into_iter()
            .map(|(key, value)| (current_model_value(&key), value));
        visibility.extend(renamed);
    }
    // `subagentModels` (older still) is read by provider name.
    for key in ["subagentModels", "subagentEfforts"] {
        if let Some(Value::Object(map)) = saved.get_mut(key)
            && let Some(value) = map.remove(crate::model_value::LEGACY_DEEPSEEK)
        {
            map.insert("deepseek".into(), value);
        }
    }
}
