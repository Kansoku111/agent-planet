//! Skills offered before `agy acp` opens a session. AGY resolves its own slash commands;
//! Agent Planet supplies a skill's instructions only for its own explicitly invoked skills.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};

use super::{Root, Scope, Skill, discover, render, scan};
use crate::config::UserFolders;

pub(crate) struct Skills {
    native: Vec<Skill>,
    shared: Vec<Skill>,
}

impl Skills {
    pub(crate) fn discover(app_home: &Path, user: &UserFolders, workspace: &Path) -> Self {
        let mut roots = Vec::new();
        let mut add = |dir: &Path, scope| {
            roots.push(Root {
                path: dir.join("skills"),
                scope,
                skip_system: false,
            })
        };
        let gemini = user.home.as_ref().map(|home| home.join(".gemini"));
        // Antigravity's CLI-specific skill directories take precedence over project skills.
        // https://antigravity.google/docs/customization-discovery?tab=cli
        if let Some(home) = &gemini {
            add(&home.join("antigravity-cli"), Scope::User);
            add(home, Scope::User);
        }
        let project = workspace
            .ancestors()
            .find(|dir| dir.join(".git").exists())
            .unwrap_or(workspace);
        for dir in workspace.ancestors() {
            for folder in [".agents", ".agent", "_agents", "_agent"] {
                add(&dir.join(folder), Scope::Project);
            }
            if dir == project {
                break;
            }
        }
        if let Some(home) = gemini {
            add(&home.join("config"), Scope::User);
        }
        Self {
            native: scan(roots, false),
            shared: discover(app_home, user, workspace),
        }
    }

    fn entries(&self) -> impl Iterator<Item = (&Skill, bool)> {
        self.native
            .iter()
            .map(|skill| (skill, true))
            .chain(self.shared.iter().map(|skill| (skill, false)))
    }

    pub(crate) fn list(&self) -> Value {
        let mut entries = BTreeMap::new();
        for (skill, _) in self.entries() {
            entries.entry(skill.name.as_str()).or_insert(skill);
        }
        entries
            .into_values()
            .filter(|skill| skill.user_invocable)
            .map(|skill| json!({ "name": skill.name, "description": skill.description }))
            .collect()
    }

    pub(crate) fn shared_context(&self, name: &str) -> String {
        match self.entries().find(|(skill, _)| skill.name == name) {
            Some((skill, false)) if skill.user_invocable => render(skill),
            // Native commands, including ones not shown in the picker, go to AGY as typed.
            _ => String::new(),
        }
    }
}
