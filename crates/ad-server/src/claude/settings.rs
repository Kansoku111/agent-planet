//! What the settings say about Claude Code tasks.

use ad_claude::manager::{Subagents, TaskSettings};
use ad_config::Settings;

/// The prefix of Claude models in a subagent route.
const CLAUDE_PREFIX: &str = "claude:";

pub fn for_tasks(settings: &Settings) -> TaskSettings {
    TaskSettings {
        instructions: settings.custom_instructions(true),
        code_mode: settings.claude_code_mode,
        subagents: subagents(settings),
    }
}

/// The old app's rules for a Claude Code task's subagents (`routePlan('cl', …)`).
fn subagents(settings: &Settings) -> Subagents {
    // Off: Claude Code's own subagents are left as they are.
    if !settings.subagents_enabled {
        return Subagents::default();
    }
    let route = &settings.subagent_routes.cl;
    let Some(model) = route.model.as_deref().filter(|model| !model.is_empty()) else {
        return Subagents::default();
    };
    if route.target == "cl" {
        return Subagents {
            native_off: false,
            model: Some(
                model
                    .strip_prefix(CLAUDE_PREFIX)
                    .unwrap_or(model)
                    .to_string(),
            ),
            effort: route.effort.clone().filter(|effort| !effort.is_empty()),
        };
    }
    // A model of another kind of task was chosen. The tool that starts one is not ported yet,
    // and Claude's own subagents would use another model and bill than chosen: none run.
    Subagents {
        native_off: true,
        ..Subagents::default()
    }
}

#[cfg(test)]
mod tests {
    use ad_config::settings::SubagentRoute;

    use super::*;

    fn routed(target: &str, model: Option<&str>, effort: Option<&str>) -> Subagents {
        let mut settings = Settings::default();
        settings.subagent_routes.cl = SubagentRoute {
            target: target.into(),
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
        };
        subagents(&settings)
    }

    #[test]
    fn subagents_follow_the_route_and_never_move_to_an_unchosen_model() {
        assert_eq!(subagents(&Settings::default()), Subagents::default());
        let own = routed("cl", Some("claude:haiku"), Some("low"));
        assert_eq!(
            (own.native_off, own.model.as_deref(), own.effort.as_deref()),
            (false, Some("haiku"), Some("low"))
        );
        // Without a model, Claude Code's own choice stays.
        assert_eq!(routed("cl", None, Some("low")), Subagents::default());
        assert_eq!(routed("dsh", None, None), Subagents::default());
        assert!(routed("dsh", Some("[\"openai-codex\",\"gpt-6-luna\"]"), None).native_off);
        let mut off = Settings {
            subagents_enabled: false,
            ..Settings::default()
        };
        off.subagent_routes.cl.model = Some("claude:haiku".into());
        assert_eq!(subagents(&off), Subagents::default());
    }

    #[test]
    fn instructions_are_the_ones_meant_for_claude() {
        let settings = Settings {
            claude_code_mode: true,
            ..Settings::default()
        };
        let tasks = for_tasks(&settings);
        assert!(tasks.code_mode && tasks.instructions.is_empty());
    }
}
