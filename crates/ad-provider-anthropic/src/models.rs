//! What each Claude model accepts in a request. [`ad_core::ModelRef`] carries no
//! capability flags, so they are derived from the model id. The table follows
//! the compatibility flags of the model catalog the old app used (pi-ai).

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingStyle {
    /// `thinking: {type: "adaptive"}` plus `output_config.effort`.
    Adaptive,
    /// `thinking: {type: "enabled", budget_tokens}`.
    Budget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelCaps {
    /// The id was recognised as a Claude model. Unrecognised ids (compatible
    /// gateways) get no thinking field unless an effort is asked for.
    pub known: bool,
    pub thinking: ThinkingStyle,
    /// `thinking: {type: "disabled"}` is accepted.
    pub can_disable: bool,
    pub supports_temperature: bool,
    /// Effort can change mid conversation through `system` messages, which
    /// keeps the prompt cache warm.
    pub mid_conversation_effort: bool,
    /// The model checks that history before a thinking block is unchanged, so
    /// requests ask it to drop failing blocks rather than reject the request.
    pub binding_controls: bool,
}

const UNKNOWN: ModelCaps = ModelCaps {
    known: false,
    thinking: ThinkingStyle::Budget,
    can_disable: true,
    supports_temperature: true,
    mid_conversation_effort: false,
    binding_controls: false,
};

/// `(family, major, minor)` from ids such as `claude-sonnet-5-5`,
/// `claude-haiku-4-5-20251001`, `anthropic/claude-opus-4.6` or
/// `claude-3-7-sonnet-latest`.
fn parse(id: &str) -> Option<(&'static str, u32, u32)> {
    let id = id.rsplit('/').next()?.to_ascii_lowercase().replace('.', "-");
    let mut parts = id.strip_prefix("claude-")?.split('-');
    let first = parts.next()?;
    if let Ok(major) = first.parse::<u32>() {
        // The 3.x naming puts the version before the family.
        let minor = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        return Some(("legacy", major, minor));
    }
    let family = ["opus", "sonnet", "haiku", "fable", "mythos"]
        .into_iter()
        .find(|f| *f == first)
        .unwrap_or("other");
    let major = parts.next()?.parse().ok()?;
    // A date suffix is eight digits; a minor version is one or two.
    let minor = parts
        .next()
        .filter(|p| p.len() <= 2)
        .and_then(|p| p.parse().ok())
        .unwrap_or(0);
    Some((family, major, minor))
}

pub fn model_caps(id: &str) -> ModelCaps {
    let Some((family, major, minor)) = parse(id) else {
        return UNKNOWN;
    };
    let version = (major, minor);
    let adaptive = match family {
        "legacy" => false,
        "opus" | "sonnet" => version >= (4, 6),
        "haiku" => version >= (5, 0),
        "fable" | "mythos" => true,
        _ => major >= 5,
    };
    if !adaptive {
        return ModelCaps { known: true, ..UNKNOWN };
    }
    let can_disable = match family {
        "opus" => version < (5, 0),
        "sonnet" => version <= (5, 0),
        _ => false,
    };
    let supports_temperature = match family {
        "opus" => version < (4, 7),
        "sonnet" => version < (5, 0),
        _ => false,
    };
    let mid_conversation_effort = match family {
        "opus" => version >= (5, 0),
        "sonnet" | "haiku" => version >= (5, 5),
        "fable" => version == (5, 1),
        _ => false,
    };
    let binding_controls = match family {
        "opus" => version >= (5, 0),
        "sonnet" | "haiku" => version >= (5, 5),
        "fable" | "mythos" => version >= (5, 1),
        _ => false,
    };
    ModelCaps {
        known: true,
        thinking: ThinkingStyle::Adaptive,
        can_disable,
        supports_temperature,
        mid_conversation_effort,
        binding_controls,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_models() {
        for id in [
            "claude-haiku-4-5",
            "claude-haiku-4-5-20251001",
            "claude-sonnet-4-5-20250929",
            "claude-opus-4-5",
            "claude-opus-4-1-20250805",
            "claude-sonnet-4-20250514",
            "claude-3-7-sonnet-latest",
        ] {
            let caps = model_caps(id);
            assert_eq!(caps.thinking, ThinkingStyle::Budget, "{id}");
            assert!(caps.known && caps.can_disable && caps.supports_temperature, "{id}");
            assert!(!caps.mid_conversation_effort && !caps.binding_controls, "{id}");
        }
    }

    #[test]
    fn adaptive_models_match_the_old_catalog() {
        // (id, can_disable, temperature, mid_conversation_effort)
        let table = [
            ("claude-opus-4-6", true, true, false),
            ("claude-sonnet-4-6", true, true, false),
            ("claude-opus-4-7", true, false, false),
            ("claude-opus-4-8", true, false, false),
            ("claude-sonnet-5", true, false, false),
            ("claude-opus-5", false, false, true),
            ("claude-opus-5-5", false, false, true),
            ("claude-sonnet-5-5", false, false, true),
            ("claude-haiku-5-5", false, false, true),
            ("claude-fable-5", false, false, false),
            ("claude-fable-5-1", false, false, true),
            ("claude-fable-5-2", false, false, false),
        ];
        for (id, can_disable, temperature, effort) in table {
            let caps = model_caps(id);
            assert_eq!(caps.thinking, ThinkingStyle::Adaptive, "{id}");
            assert_eq!(caps.can_disable, can_disable, "{id}");
            assert_eq!(caps.supports_temperature, temperature, "{id}");
            assert_eq!(caps.mid_conversation_effort, effort, "{id}");
        }
        assert!(model_caps("claude-fable-5-2").binding_controls);
        assert!(!model_caps("claude-fable-5").binding_controls);
    }

    #[test]
    fn gateway_ids() {
        assert_eq!(
            model_caps("anthropic/claude-opus-4.6").thinking,
            ThinkingStyle::Adaptive
        );
        assert!(!model_caps("glm-4.6").known);
        assert!(!model_caps("claude-latest").known);
    }
}
