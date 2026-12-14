//! What the settings say about Claude Code tasks.

use ad_claude::manager::{Subagents, TaskSettings};
use ad_config::Settings;

use crate::bridge::route::{self, Kind, Plan};

pub fn for_tasks(settings: &Settings, model: Option<&str>) -> TaskSettings {
    TaskSettings {
        instructions: settings.custom_instructions(true, model),
        code_mode: settings.claude_code_mode,
        subagents: subagents(settings),
    }
}

/// What the route gives a Claude Code task's own subagents.
fn subagents(settings: &Settings) -> Subagents {
    match route::plan(Kind::Claude, settings) {
        // Off in the settings: Claude Code's own subagents are left as they are (the old
        // app's rule).
        Plan::Off if !settings.subagents_enabled => Subagents::default(),
        Plan::Native(None) => Subagents::default(),
        Plan::Native(Some((model, effort))) => Subagents {
            native_off: false,
            model: Some(model),
            effort,
        },
        // Another kind runs them, through the tool the task gets (bridge/mod.rs), or the
        // chosen one cannot run any more: Claude Code's own would use another model and bill.
        Plan::Off | Plan::Bridge(_) => Subagents {
            native_off: true,
            ..Subagents::default()
        },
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
        assert_eq!(routed("rpi", None, None), Subagents::default());
        assert!(routed("rpi", Some("[\"openai-codex\",\"gpt-6-luna\"]"), None).native_off);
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
        let tasks = for_tasks(&settings, None);
        assert!(tasks.code_mode && tasks.instructions.is_empty());
    }

    #[test]
    fn instructions_kept_to_a_model_follow_the_one_the_task_starts_on() {
        let item = |id: &str, models: &[&str]| ad_config::settings::CustomInstructionItem {
            id: id.into(),
            title: id.into(),
            body: id.into(),
            enabled: true,
            targets: ad_config::settings::InstructionTargets {
                rpi: false,
                claude: true,
                agy: false,
            },
            models: models.iter().map(|name| name.to_string()).collect(),
        };
        let settings = Settings {
            custom_instruction_items: vec![item("all", &[]), item("opus", &["opus"])],
            ..Settings::default()
        };
        assert!(
            for_tasks(&settings, Some("claude-opus-5-5"))
                .instructions
                .contains("opus")
        );
        assert_eq!(for_tasks(&settings, Some("sonnet")).instructions, "all");
        assert_eq!(for_tasks(&settings, None).instructions, "all");
    }
}
