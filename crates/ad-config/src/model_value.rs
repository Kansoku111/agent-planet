//! How the UI and the saved settings name a model: the JSON text
//! `["<provider>","<id>"]` (docs/spec/protocol.md). Claude Code and Codex tasks
//! use `claude:<id>` and `codex:<id>` instead; those are not providers here.

/// The old app's id for DeepSeek's API (its Anthropic-compatible route). The new
/// app speaks Chat Completions to the same service and key, under `deepseek`.
pub const LEGACY_DEEPSEEK: &str = "deepseek-official";

pub fn model_value(provider: &str, id: &str) -> String {
    serde_json::Value::from(vec![provider, id]).to_string()
}

/// `(provider, id)` of a value of the form `["provider","id"]`.
pub fn parse_model_value(value: &str) -> Option<(String, String)> {
    let [provider, id]: [String; 2] = serde_json::from_str(value).ok()?;
    (!provider.is_empty() && !id.is_empty()).then_some((provider, id))
}

/// The current name of a provider id from saved data.
pub fn current_provider_id(provider: &str) -> &str {
    if provider == LEGACY_DEEPSEEK {
        "deepseek"
    } else {
        provider
    }
}

/// A saved model value under the current provider ids; anything else unchanged.
pub fn current_model_value(value: &str) -> String {
    match parse_model_value(value) {
        Some((provider, id)) if provider == LEGACY_DEEPSEEK => model_value("deepseek", &id),
        _ => value.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_round_trip_and_the_old_deepseek_id_is_renamed() {
        let value = model_value("openai-codex", "gpt-6-luna");
        assert_eq!(value, r#"["openai-codex","gpt-6-luna"]"#);
        assert_eq!(
            parse_model_value(&value),
            Some(("openai-codex".into(), "gpt-6-luna".into()))
        );
        assert_eq!(parse_model_value("claude:opus"), None);
        assert_eq!(parse_model_value(r#"["a","b","c"]"#), None);
        assert_eq!(
            current_model_value(r#"["deepseek-official","deepseek-v4-pro"]"#),
            r#"["deepseek","deepseek-v4-pro"]"#
        );
        assert_eq!(current_model_value("claude:opus"), "claude:opus");
        assert_eq!(current_provider_id("deepseek-official"), "deepseek");
        assert_eq!(current_provider_id("anthropic"), "anthropic");
    }
}
