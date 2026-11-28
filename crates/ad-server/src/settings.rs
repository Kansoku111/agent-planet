//! The settings a new installation starts with, in the shape of `Settings` in web/src/types.ts.
//! The values are the old app's (server/settings.js, team-config.js, subagent-routes.js).
//! Nothing reads or saves settings.json yet: `settings.update` is a stub (rpc/stubs.rs).

use std::path::Path;

use serde_json::{Map, Value, json};

pub fn defaults(my_pc: &Path) -> Value {
    let my_pc = my_pc.to_string_lossy().into_owned();
    let mut project_colors = Map::new();
    let color = preferred_color(&my_pc);
    project_colors.insert(my_pc, color.into());
    json!({
        "theme": "dark",
        "usageCurrency": "USD",
        "usdJpyRate": null,
        "defaultModel": null,
        "defaultEffort": "medium",
        "observerModel": null,
        "usageFallbackRoutes": null,
        "defaultPermissionMode": "workspace-write",
        "codexDefaults": null,
        "workspaces": [],
        "hiddenProjects": [],
        "lastWorkspace": null,
        "notifications": true,
        "anthropicWorkspaceId": null,
        "modelVisibility": {},
        "browserTool": true,
        "browserBackend": "chrome",
        "browserHeadless": false,
        "desktopTool": false,
        "imageTool": true,
        "historyTool": false,
        "claudeCodeMode": false,
        "projectNames": {},
        "projectColors": project_colors,
        "skillButtons": [],
        "favoriteSkills": {},
        "contextLimits": { "openai-codex": null, "anthropic": null },
        "taskPresets": { "delegate": { "model": null, "effort": null }, "review": { "model": null, "effort": null } },
        "subagentsEnabled": true,
        "subagentRoutes": {
            "dsh": { "target": "dsh", "model": null, "effort": null },
            "cl": { "target": "cl", "model": null, "effort": null },
            "gp": { "target": "gp", "model": null, "effort": null },
        },
        "dshUpdateChannel": "latest",
        "modelAutoUpdate": true,
        "remoteAccess": false,
        "customInstructionItems": [],
        "localLlm": { "baseURL": null, "models": [] },
        "commandCodeZdr": false,
        "agentTeams": team_defaults(),
        "tmParentHarness": "",
        "tmChildHarness": "",
        "tmParentHarnessEnabled": true,
        "tmChildHarnessEnabled": true,
    })
}

fn team_defaults() -> Value {
    let tiers = |low_model: Option<&str>,
                 low_effort: Option<&str>,
                 mid_model: Option<&str>,
                 mid_effort: Option<&str>| {
        json!({
            "enabled": false,
            "low": { "enabled": true, "model": low_model, "effort": low_effort },
            "mid": { "enabled": true, "model": mid_model, "effort": mid_effort },
        })
    };
    let unset = || tiers(None, None, None, None);
    json!({
        "leaderProvider": "claude",
        // The old default was "ptc"; PTC is not part of this app (docs/plan.md).
        "toolMode": "native",
        "personalizeMode": "all",
        "defaultModelMode": "tiers",
        "modelMode": "tiers",
        "freeModels": [],
        "leader": { "model": "opus", "effort": null },
        "gptLeader": { "model": null, "effort": "high" },
        "dshLeader": null,
        "leaderFallback": "",
        "fallbackEffort": "",
        "leaderBypass": true,
        "gpt": tiers(None, Some("medium"), None, Some("high")),
        "codex": tiers(None, Some("medium"), None, Some("high")),
        "claude": tiers(Some("haiku"), None, Some("sonnet"), None),
        "claudeApi": unset(),
        "deepseek": unset(),
        "opencodeGo": unset(),
        "commandCode": unset(),
        "commandCodeClaude": unset(),
        "local": unset(),
        "maxChildren": 6,
        "retiredProviders": [],
        "batchReports": true,
        "leanChildren": false,
    })
}

/// A project's sidebar tint before any other project has one: the old app's `preferredColor`
/// (server/project-colors.js), an index into the web's 12 PROJECT_HUES.
fn preferred_color(path: &str) -> u32 {
    path.chars().fold(0u32, |hash, char| {
        hash.wrapping_mul(31).wrapping_add(char as u32)
    }) % 12
}

#[cfg(test)]
mod tests {
    #[test]
    fn project_color_matches_the_old_hash() {
        // Values of preferredColor() in the old server/project-colors.js.
        assert_eq!(super::preferred_color(""), 0);
        assert_eq!(super::preferred_color("a"), 97 % 12);
        assert_eq!(super::preferred_color("ab"), (97 * 31 + 98) % 12);
    }
}
