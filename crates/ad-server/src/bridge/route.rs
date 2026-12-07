//! Where each kind of task sends its subagents, from 設定 → サブエージェント (the old
//! subagent-routes.js).

use ad_config::Settings;
use ad_config::model_value::parse_model_value;
use ad_config::settings::SubagentRoute;

use crate::tasks::subagents::FIXED_TOOLS;

/// Claude models are saved as `claude:<model>`, Codex's as `codex:<model>`.
const CLAUDE_PREFIX: &str = "claude:";
const CODEX_PREFIX: &str = "codex:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// An ordinary task of this app's own agent, Rpi (`rpi`).
    Ordinary,
    /// A Claude Code task (`cl`).
    Claude,
    /// A Codex task (`gp`).
    Codex,
    /// An AGY task, which only a custom model's worker is run for: it has no subagent route.
    Agy,
}

impl Kind {
    pub fn key(self) -> &'static str {
        match self {
            Kind::Ordinary => "rpi",
            Kind::Claude => "cl",
            Kind::Codex => "gp",
            Kind::Agy => "agy",
        }
    }
}

/// A subagent that runs as a task of another kind (a Codex task also sends its own kind here).
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Ordinary {
        /// `["provider","id"]`.
        model_value: String,
        effort: Option<String>,
    },
    Claude {
        model: String,
        effort: Option<String>,
    },
    /// Without a model, the child runs the Codex task's own.
    Codex {
        model: Option<String>,
        effort: Option<String>,
    },
    /// Antigravity's `agy`, headless. Its model's ID carries the reasoning level.
    Agy { model: String },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Plan {
    /// No subagents at all.
    Off,
    /// The task's own subagents, with Claude Code's model and level when the user chose them.
    Native(Option<(String, Option<String>)>),
    Bridge(Target),
}

/// What the settings give a kind of task now.
pub fn plan(parent: Kind, settings: &Settings) -> Plan {
    if !settings.subagents_enabled {
        return Plan::Off;
    }
    let routes = &settings.subagent_routes;
    let route = match parent {
        Kind::Ordinary => &routes.rpi,
        Kind::Claude => &routes.cl,
        Kind::Codex => &routes.gp,
        Kind::Agy => return Plan::Off,
    };
    route_plan(parent, route)
}

pub fn route_plan(parent: Kind, route: &SubagentRoute) -> Plan {
    let some = |value: &Option<String>| value.clone().filter(|value| !value.is_empty());
    let (model, effort) = (some(&route.model), some(&route.effort));
    // Antigravity is never a kind of task, so it is always another kind. Without a model the
    // task still gets the tool, which says why nothing runs: falling back to the task's own
    // subagents would run the work somewhere the user did not choose.
    if route.target == "agy" {
        let model = model.unwrap_or_default();
        return Plan::Bridge(Target::Agy {
            model: model
                .strip_prefix(crate::agy::PREFIX)
                .unwrap_or(&model)
                .to_string(),
        });
    }
    let target = match route.target.as_str() {
        "rpi" => Kind::Ordinary,
        "cl" => Kind::Claude,
        "gp" => Kind::Codex,
        // A kind this version does not know: the task keeps its own.
        _ => parent,
    };
    // The old app turned subagents off for a provider it had removed.
    if target == Kind::Ordinary
        && model
            .as_deref()
            .and_then(parse_model_value)
            .is_some_and(|(provider, _)| provider == "openscale")
    {
        return Plan::Off;
    }
    let own = target == parent;
    // Another kind without a model is not set up yet, so the task keeps its own.
    if !own && model.is_none() {
        return Plan::Native(None);
    }
    // Codex's own subagents are always off in a Codex task, so its own kind goes through the
    // bridge too.
    if parent == Kind::Codex || !own {
        let named = |prefix: &str| {
            model
                .as_deref()
                .map(|model| model.strip_prefix(prefix).unwrap_or(model).to_string())
        };
        return Plan::Bridge(match target {
            Kind::Ordinary => Target::Ordinary {
                model_value: model.clone().unwrap_or_default(),
                effort,
            },
            Kind::Claude => Target::Claude {
                model: named(CLAUDE_PREFIX).unwrap_or_default(),
                effort,
            },
            Kind::Codex => Target::Codex {
                model: named(CODEX_PREFIX),
                effort,
            },
            // No route names it as its own kind (see above).
            Kind::Agy => return Plan::Off,
        });
    }
    Plan::Native(match (parent, model) {
        (Kind::Claude, Some(model)) => Some((
            model
                .strip_prefix(CLAUDE_PREFIX)
                .unwrap_or(&model)
                .to_string(),
            effort,
        )),
        _ => None,
    })
}

/// The child a target means for one parent: who runs it and how it is shown.
#[derive(Clone, Debug, PartialEq)]
pub struct Child {
    /// "Claude Code haiku": in the tool's description and above its answer.
    pub label: String,
    /// How it is paid, so that the model delegating knows.
    pub note: &'static str,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// The name the old app gave each provider of an ordinary child.
fn family(provider: &str) -> &str {
    match provider {
        "anthropic" => "Claude",
        "openai" => "OpenAI",
        "openai-codex" => "GPT",
        "deepseek" => "DeepSeek",
        "opencode-go" => "OpenCode Go",
        "command-code" => "Command Code",
        "command-code-claude" => "Command Code (Claude)",
        "local-llm" => "local LLM",
        other => other,
    }
}

/// `own` is the parent's model and level: a Codex route may leave them to the task.
pub fn child(target: &Target, own: (Option<&str>, Option<&str>)) -> Child {
    match target {
        Target::Ordinary {
            model_value,
            effort,
        } => {
            let (provider, model) =
                parse_model_value(model_value).unwrap_or_else(|| ("".into(), model_value.clone()));
            let note = FIXED_TOOLS
                .iter()
                .find(|tool| tool.provider == provider)
                .map_or("billed by the provider the user set", |tool| tool.billing);
            Child {
                label: format!("{} {model}", family(&provider)).trim().to_string(),
                note,
                provider: Some(provider).filter(|provider| !provider.is_empty()),
                model: Some(model),
                effort: effort.clone(),
            }
        }
        Target::Claude { model, effort } => Child {
            label: format!("Claude Code {model}"),
            note: "billed the way the user's Claude Code is",
            provider: None,
            model: Some(model.clone()),
            effort: effort.clone(),
        },
        Target::Agy { model } => Child {
            label: if model.is_empty() {
                "Antigravity (no model chosen)".to_string()
            } else {
                format!("Antigravity {model}")
            },
            note: "covered by the user's Antigravity plan quota (the app does not run it while AGY may spend AI credits)",
            provider: None,
            model: Some(model.clone()),
            effort: None,
        },
        Target::Codex { model, effort } => {
            let chosen = model.clone().or_else(|| own.0.map(str::to_string));
            // The route's level belongs to the route's model.
            let effort = match model {
                Some(_) => effort.clone(),
                None => effort.clone().or_else(|| own.1.map(str::to_string)),
            };
            Child {
                label: match &chosen {
                    Some(model) => format!("Codex {model}"),
                    None => "Codex (the model you run on)".to_string(),
                },
                note: "covered by the user's Codex sign-in",
                provider: None,
                model: chosen,
                effort,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(target: &str, model: Option<&str>, effort: Option<&str>) -> SubagentRoute {
        SubagentRoute {
            target: target.into(),
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
        }
    }

    #[test]
    fn each_kind_keeps_its_own_unless_another_model_is_chosen() {
        use Kind::{Claude, Codex, Ordinary};
        let plans = |parent, target, model| route_plan(parent, &route(target, model, Some("low")));
        assert_eq!(plans(Ordinary, "rpi", None), Plan::Native(None));
        assert_eq!(plans(Ordinary, "cl", None), Plan::Native(None));
        assert_eq!(plans(Claude, "cl", None), Plan::Native(None));
        assert_eq!(plans(Claude, "gp", None), Plan::Native(None));
        assert_eq!(
            plans(Claude, "cl", Some("claude:haiku")),
            Plan::Native(Some(("haiku".into(), Some("low".into()))))
        );
        assert_eq!(
            plans(Ordinary, "cl", Some("claude:haiku")),
            Plan::Bridge(Target::Claude {
                model: "haiku".into(),
                effort: Some("low".into())
            })
        );
        assert_eq!(
            plans(Codex, "gp", None),
            Plan::Bridge(Target::Codex {
                model: None,
                effort: Some("low".into())
            })
        );
        assert_eq!(plans(Codex, "rpi", None), Plan::Native(None));
        assert_eq!(
            plans(Ordinary, "agy", None),
            Plan::Bridge(Target::Agy {
                model: String::new()
            })
        );
        assert_eq!(
            plans(Ordinary, "agy", Some("agy:gemini-4-neon-high")),
            Plan::Bridge(Target::Agy {
                model: "gemini-4-neon-high".into()
            })
        );
        assert_eq!(
            child(
                &Target::Agy {
                    model: "gemini-4-neon-high".into()
                },
                (None, None)
            )
            .label,
            "Antigravity gemini-4-neon-high"
        );
        assert_eq!(
            plans(Claude, "gp", Some("codex:gpt-6-luna")),
            Plan::Bridge(Target::Codex {
                model: Some("gpt-6-luna".into()),
                effort: Some("low".into())
            })
        );
        assert_eq!(
            plans(Claude, "rpi", Some(r#"["openscale","m"]"#)),
            Plan::Off
        );
        let mut off = Settings {
            subagents_enabled: false,
            ..Settings::default()
        };
        off.subagent_routes.gp.model = Some("codex:gpt-6-luna".into());
        assert_eq!(plan(Codex, &off), Plan::Off);
    }

    #[test]
    fn the_child_says_who_runs_it_and_how_it_is_paid() {
        let own = (Some("gpt-6.1-sol"), Some("high"));
        let same = child(
            &Target::Codex {
                model: None,
                effort: None,
            },
            own,
        );
        assert_eq!(
            (same.label.as_str(), same.effort.as_deref()),
            ("Codex gpt-6.1-sol", Some("high"))
        );
        let chosen = child(
            &Target::Codex {
                model: Some("gpt-6-luna".into()),
                effort: None,
            },
            own,
        );
        assert_eq!(
            (chosen.label.as_str(), chosen.effort),
            ("Codex gpt-6-luna", None)
        );
        let ordinary = child(
            &Target::Ordinary {
                model_value: r#"["openai-codex","gpt-6-luna"]"#.into(),
                effort: None,
            },
            (None, None),
        );
        assert_eq!(ordinary.label, "GPT gpt-6-luna");
        assert_eq!(ordinary.note, "covered by the user's ChatGPT subscription");
    }
}
