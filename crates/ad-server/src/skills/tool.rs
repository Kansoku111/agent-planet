//! The `skill` tool, by which the model loads one of the listed skills.

use std::path::PathBuf;

use ad_core::{CancellationToken, Tool, ToolContext, ToolOutput, ToolSpec};
use async_trait::async_trait;
use serde_json::{Value, json};

use super::{discover, is_skill_name, render, winners};
use crate::config::UserFolders;

pub struct SkillTool {
    pub app_home: PathBuf,
    pub user: UserFolders,
}

#[async_trait]
impl Tool for SkillTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "skill".into(),
            description: "Load the full instructions for a skill. Call it before acting on a task that names or clearly matches a skill in the session skill catalog.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The exact skill name from the available skills list." },
                },
                "required": ["name"],
            }),
        }
    }

    /// The files are read anew, so a skill written during the task can be loaded.
    async fn execute(
        &self,
        _call_id: &str,
        arguments: Value,
        ctx: &ToolContext,
        _cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        let name = arguments["name"].as_str().unwrap_or("").to_string();
        if !is_skill_name(&name) {
            return ToolOutput::error(format!("invalid skill name \"{name}\""));
        }
        let (app_home, user, cwd) = (self.app_home.clone(), self.user.clone(), ctx.cwd.clone());
        let loaded = tokio::task::spawn_blocking(move || {
            let skills = discover(&app_home, &user, &cwd);
            winners(&skills)
                .into_iter()
                .find(|skill| skill.name == name)
                .map(|skill| skill.model_invocable.then(|| render(skill)))
                .ok_or(name)
        })
        .await;
        match loaded {
            Ok(Ok(Some(text))) => ToolOutput::text(text),
            Ok(Ok(None)) => ToolOutput::error(format!(
                "skill \"{}\" is not available for model invocation",
                arguments["name"].as_str().unwrap_or("")
            )),
            Ok(Err(name)) => ToolOutput::error(format!(
                "skill \"{name}\" is unknown or no longer available"
            )),
            Err(error) => ToolOutput::error(format!("the skill could not be read: {error}")),
        }
    }
}
