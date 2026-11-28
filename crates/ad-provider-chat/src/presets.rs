//! Ready-made [`ChatConfig`]s for the endpoints the previous app offered.
//!
//! The per-model dialects of OpenCode Go and DeepSeek are copied from the model
//! data of pi-ai 1.5.2 (MIT), the catalog the previous app's runtime used.
//! They describe the wire format only; which models to offer, their windows and
//! their prices are the caller's catalog.

use std::collections::BTreeMap;

use crate::config::{ChatConfig, Compat, CompatOverride, ReasoningReplay, RetryPolicy, ThinkingParam};

pub const DEEPSEEK: &str = "deepseek";
pub const LOCAL_LLM: &str = "local-llm";
pub const OPENCODE_GO: &str = "opencode-go";
pub const COMMAND_CODE: &str = "command-code";

pub const DEEPSEEK_BASE_URL: &str = "https://api.deepseek.com";
pub const OPENCODE_GO_BASE_URL: &str = "https://opencode.ai/inference/go/openai/v1";
pub const COMMAND_CODE_BASE_URL: &str = "https://api.commandcode.ai/provider/v1";

/// Command Code lists no modalities; images only for explicitly announced models.
const COMMAND_CODE_IMAGE_MODELS: [&str; 2] = ["deepseek/deepseek-v4.1-flash", "deepseek/deepseek-v4-flash-vision-exp"];

/// Strata's local gateway accepts `reasoning_effort`; most local servers do not.
const STRATA_BASE_URL: &str = "http://127.0.0.1:47831/v1";
const STRATA_REASONING_MODEL: &str = "gyro-gyro-s-abliterated-huihui";

/// Levels mapped to `None` are not offered by the model.
fn efforts(unsupported: &[&str], wire: &[(&str, &str)]) -> BTreeMap<String, Option<String>> {
    unsupported
        .iter()
        .map(|level| ((*level).to_owned(), None))
        .chain(
            wire.iter()
                .map(|(level, value)| ((*level).to_owned(), Some((*value).to_owned()))),
        )
        .collect()
}

/// DeepSeek's own API. Thinking is switched with `thinking`, and the reasoning
/// of earlier turns must be sent back as `reasoning_content`.
pub fn deepseek() -> ChatConfig {
    ChatConfig {
        id: DEEPSEEK.into(),
        name: "DeepSeek".into(),
        base_url: DEEPSEEK_BASE_URL.into(),
        api_key_required: true,
        compat: Compat {
            thinking: ThinkingParam::Deepseek,
            reasoning_effort: true,
            require_reasoning_content: true,
            effort_map: efforts(&["minimal", "medium", "xhigh"], &[]),
            ..Compat::default()
        },
        ..ChatConfig::default()
    }
}

/// Any other OpenAI-compatible endpoint, in the plain dialect.
pub fn openai_compatible(id: impl Into<String>, name: impl Into<String>, base_url: impl Into<String>) -> ChatConfig {
    ChatConfig {
        id: id.into(),
        name: name.into(),
        base_url: base_url.into(),
        ..ChatConfig::default()
    }
}

/// A local or self-hosted server. No key is needed. As in the previous app,
/// neither `reasoning_effort` nor images are sent unless a model is set up for
/// them with an entry in `ChatConfig::models` (see [`reasoning_effort_model`]).
pub fn local_llm(base_url: impl Into<String>) -> ChatConfig {
    let base_url = base_url.into();
    let strata = crate::local::normalize_base_url(&base_url).is_ok_and(|url| url == STRATA_BASE_URL);
    let mut config = ChatConfig {
        compat: Compat {
            images: false,
            ..Compat::default()
        },
        retry: RetryPolicy {
            max_retries: 2,
            ..RetryPolicy::default()
        },
        ..openai_compatible(LOCAL_LLM, "ローカル LLM", base_url)
    };
    if strata {
        let mut model = reasoning_effort_model();
        model.effort_map = Some(efforts(&["minimal", "xhigh", "max"], &[("off", "none")]));
        config.models.insert(STRATA_REASONING_MODEL.into(), model);
    }
    config
}

/// The setting of a local model that accepts OpenAI's `reasoning_effort`, with
/// `"none"` meaning off.
pub fn reasoning_effort_model() -> CompatOverride {
    CompatOverride {
        reasoning_effort: Some(true),
        effort_map: Some(efforts(&[], &[("off", "none")])),
        ..CompatOverride::default()
    }
}

/// OpenCode Go's Chat Completions models. The service also has models that use
/// the Messages, Responses and Google APIs; those do not belong to this provider.
pub fn opencode_go() -> ChatConfig {
    let deepseek = |unsupported: &[&str]| CompatOverride {
        thinking: Some(ThinkingParam::Deepseek),
        require_reasoning_content: Some(true),
        effort_map: Some(efforts(unsupported, &[])),
        ..CompatOverride::default()
    };
    let levels = |unsupported: &[&str], wire: &[(&str, &str)]| CompatOverride {
        effort_map: Some(efforts(unsupported, wire)),
        ..CompatOverride::default()
    };
    let flash = ["minimal", "medium", "xhigh"];
    let models = [
        ("deepseek-v4-flash", deepseek(&flash)),
        ("deepseek-v4-flash-vision-exp", deepseek(&flash)),
        ("deepseek-v4.1-flash", deepseek(&["off", "minimal", "medium", "xhigh"])),
        ("deepseek-v4-pro", deepseek(&["minimal", "low", "medium", "xhigh"])),
        (
            "kimi-k2.6",
            CompatOverride {
                thinking: Some(ThinkingParam::Deepseek),
                reasoning_effort: Some(false),
                effort_map: Some(efforts(&["minimal", "low", "medium"], &[])),
                ..CompatOverride::default()
            },
        ),
        (
            "qwen3.6-plus",
            CompatOverride {
                thinking: Some(ThinkingParam::Qwen),
                ..CompatOverride::default()
            },
        ),
        ("glm-5.2", levels(&["off", "minimal", "low", "medium", "xhigh"], &[])),
        ("glm-5.3", levels(&["off", "minimal", "medium", "xhigh"], &[])),
        ("glm-5.3-flash", levels(&["off", "minimal", "medium", "xhigh"], &[])),
        (
            "hy3",
            levels(&["minimal", "medium", "xhigh", "max"], &[("off", "none")]),
        ),
        (
            "hy4",
            levels(&["minimal", "low", "medium", "xhigh", "max"], &[("off", "none")]),
        ),
        (
            "hy4-preview",
            levels(&["minimal", "low", "medium", "xhigh", "max"], &[("off", "none")]),
        ),
        (
            "kimi-k3",
            levels(&["off", "minimal", "low", "medium", "high", "xhigh"], &[]),
        ),
        ("kimi-k3.1-pro", levels(&["off", "minimal", "medium", "xhigh"], &[])),
        ("minimax-m3.1-flash", levels(&["off"], &[])),
        ("beam-free", levels(&["off", "minimal"], &[])),
        ("step-5-preview", levels(&["off", "minimal", "max"], &[])),
    ];
    ChatConfig {
        id: OPENCODE_GO.into(),
        name: "OpenCode Go".into(),
        base_url: OPENCODE_GO_BASE_URL.into(),
        api_key_required: true,
        // OpenCode routes a conversation by this header.
        session_headers: vec!["x-opencode-session".into()],
        compat: Compat {
            reasoning_effort: true,
            reasoning_replay: ReasoningReplay::ReasoningContent,
            ..Compat::default()
        },
        models: models.into_iter().map(|(id, model)| (id.to_owned(), model)).collect(),
        ..ChatConfig::default()
    }
}

/// Command Code's Chat Completions route. `zdr` asks for zero data retention.
/// Its Claude models use the Messages route and belong to the Anthropic provider.
pub fn command_code(zdr: bool) -> ChatConfig {
    let mut config = ChatConfig {
        api_key_required: true,
        compat: Compat {
            reasoning_effort: true,
            images: false,
            ..Compat::default()
        },
        models: COMMAND_CODE_IMAGE_MODELS
            .iter()
            .map(|id| {
                (
                    (*id).to_owned(),
                    CompatOverride {
                        images: Some(true),
                        ..CompatOverride::default()
                    },
                )
            })
            .collect(),
        ..openai_compatible(COMMAND_CODE, "Command Code", COMMAND_CODE_BASE_URL)
    };
    if zdr {
        config.headers.insert("x-cmd-zdr".into(), "1".into());
    }
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configs_survive_a_settings_round_trip() {
        for config in [
            deepseek(),
            local_llm(STRATA_BASE_URL),
            opencode_go(),
            command_code(true),
        ] {
            let json = serde_json::to_string(&config).unwrap();
            assert_eq!(serde_json::from_str::<ChatConfig>(&json).unwrap(), config, "{json}");
        }
    }

    #[test]
    fn every_preset_makes_a_provider() {
        for config in [
            deepseek(),
            local_llm(STRATA_BASE_URL),
            opencode_go(),
            command_code(false),
        ] {
            crate::ChatProvider::new(config, crate::ApiKey::none()).unwrap();
        }
    }

    #[test]
    fn only_strata_gets_reasoning_effort_by_default() {
        let strata = local_llm("http://127.0.0.1:47831/v1/");
        assert!(strata.compat_for(STRATA_REASONING_MODEL).reasoning_effort);
        assert!(!strata.compat_for("another").reasoning_effort);
        let other = local_llm("http://localhost:11434/v1");
        assert!(!other.compat_for(STRATA_REASONING_MODEL).reasoning_effort);
    }

    #[test]
    fn a_partial_saved_config_keeps_the_defaults() {
        let config: ChatConfig =
            serde_json::from_str(r#"{"id":"x","base_url":"http://h/v1","models":{"m":{"reasoning_effort":true}}}"#)
                .unwrap();
        assert!(config.compat.stream_usage);
        assert!(config.compat_for("m").reasoning_effort);
        assert!(!config.compat_for("n").reasoning_effort);
        assert_eq!(config.retry, RetryPolicy::default());
    }
}
