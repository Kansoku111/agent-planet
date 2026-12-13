//! The models Codex offers the signed-in account (`model/list`).

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::server::AppServer;

/// The reasoning levels the UI knows. A level is offered only when the model list returns it
/// for that model: `persistent` (persistent mode, Codex 0.177) reaches the UI that way and no
/// other, and an older Codex that never lists it never shows it.
pub const EFFORTS: [&str; 8] = [
    "none",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "persistent",
];
/// The faster, costlier service tier. GP no longer offers it; see the runner.
pub const FAST_TIER: &str = "priority";

/// `CodexModel` in web/src/types.ts.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub id: String,
    pub name: String,
    pub efforts: Vec<String>,
    pub default_effort: String,
    pub is_default: bool,
    /// The fast tier's description, when the model has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast: Option<String>,
}

fn parse(model: &Value) -> Option<Model> {
    let id = model["model"]
        .as_str()
        .or_else(|| model["id"].as_str())
        .filter(|id| !id.is_empty())?;
    if model["hidden"] == true {
        return None;
    }
    let efforts = model["supportedReasoningEfforts"]
        .as_array()
        .map(|options| {
            options
                .iter()
                .filter_map(|option| option["reasoningEffort"].as_str())
                .filter(|effort| EFFORTS.contains(effort))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let fast = model["serviceTiers"]
        .as_array()
        .and_then(|tiers| tiers.iter().find(|tier| tier["id"] == FAST_TIER))
        .map(|tier| tier["description"].as_str().unwrap_or("").to_string());
    Some(Model {
        id: id.to_string(),
        name: model["displayName"].as_str().unwrap_or(id).to_string(),
        efforts,
        default_effort: model["defaultReasoningEffort"]
            .as_str()
            .unwrap_or("medium")
            .to_string(),
        is_default: model["isDefault"] == true,
        fast,
    })
}

/// Which ChatGPT account (and workspace) a conversation belongs to, without keeping the
/// address. The same hash as the old app's, so that its tasks can be continued.
pub fn account_key(account: &Value) -> Option<String> {
    let email = account["email"]
        .as_str()
        .filter(|email| !email.is_empty())?;
    let text = json!([email, account["workspaceName"]]).to_string();
    Some(
        Sha256::digest(text.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

/// Every page of `model/list`. The server must be leased.
pub async fn read_all(server: &AppServer) -> anyhow::Result<Vec<Model>> {
    let mut models = Vec::new();
    let mut cursor = Value::Null;
    loop {
        let page = server
            .request(
                "model/list",
                json!({ "includeHidden": false, "cursor": cursor }),
            )
            .await?;
        models.extend(
            page["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(parse),
        );
        match page["nextCursor"].as_str().filter(|next| !next.is_empty()) {
            Some(next) => cursor = next.into(),
            None => return Ok(models),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_account_key_matches_the_old_app() {
        // Computed by the old app's code: sha256 of JSON.stringify([email, workspaceName ?? null]).
        assert_eq!(
            account_key(&json!({ "email": "a@example.com" })).unwrap(),
            "317208928724082f8f1cf8788e90d0e40a121a50a4b586a5bb0f384bc1fd5462"
        );
        assert_eq!(
            account_key(&json!({ "email": "a@example.com", "workspaceName": "Team" })).unwrap(),
            "977ce827ab902adc6edc4505309053ba06d61d4a2d04b8685c6332e781b9f58b"
        );
        assert!(account_key(&json!({ "email": null })).is_none());
        assert!(account_key(&json!({ "email": "" })).is_none());
    }

    #[test]
    fn hidden_models_and_unknown_efforts_are_dropped() {
        let model = parse(&json!({
            "id": "x", "model": "gpt-x", "displayName": "GPT X", "isDefault": true,
            "supportedReasoningEfforts": [{ "reasoningEffort": "low" }, { "reasoningEffort": "ultra" }],
            "serviceTiers": [{ "id": "priority", "description": "faster" }],
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(model).unwrap(),
            json!({ "id": "gpt-x", "name": "GPT X", "efforts": ["low"], "defaultEffort": "medium", "isDefault": true, "fast": "faster" })
        );
        assert!(parse(&json!({ "id": "h", "hidden": true })).is_none());
        assert!(parse(&json!({})).is_none());
    }

    #[test]
    fn persistent_is_offered_only_to_the_model_that_lists_it() {
        let efforts = |levels: &[&str]| {
            let levels: Vec<Value> = levels
                .iter()
                .map(|level| json!({ "reasoningEffort": level }))
                .collect();
            parse(&json!({ "id": "m", "supportedReasoningEfforts": levels }))
                .unwrap()
                .efforts
        };
        assert_eq!(efforts(&["low", "persistent"]), ["low", "persistent"]);
        assert_eq!(efforts(&["low", "high"]), ["low", "high"]);
    }
}
