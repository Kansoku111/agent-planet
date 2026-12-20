//! Skills: folders (`<name>/SKILL.md`) or single Markdown files of task instructions that the
//! user keeps for their agents. The model sees their names and descriptions and loads one with
//! the `skill` tool; the user loads one by writing `/name` in a message.
//!
//! Where they are looked for, which one of two same-named skills wins, the frontmatter rules
//! and the text the model reads follow the old app, which used DeepSeek Harness
//! (dsh-skill, dsh-skill-filesystem, dsh-tool-skill; MIT). The old app's bundled skills came
//! with dsh and are not part of this app.

pub(crate) mod agy;
pub mod improve;
mod tool;
pub mod translate;

use std::path::{Path, PathBuf};

use ad_core::ContentBlock;
use serde_json::{Value, json};

pub use tool::SkillTool;

use crate::config::UserFolders;

/// A description in the catalog is cut at this many characters.
const MAX_DESCRIPTION: usize = 500;
/// A larger file is not a skill: it would be read again on every message.
const MAX_FILE: u64 = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Project,
    User,
}

struct Root {
    path: PathBuf,
    scope: Scope,
    /// Codex keeps its own skills under `.system`; they are not the user's.
    skip_system: bool,
}

#[derive(Clone, Debug)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub model_invocable: bool,
    pub user_invocable: bool,
    pub scope: Scope,
    /// `SKILL.md`, or the single Markdown file.
    pub file: PathBuf,
    /// What deleting the skill removes: its folder, or the single file.
    pub target: PathBuf,
    /// Relative paths in the skill are relative to this.
    pub base: PathBuf,
    /// The folder the skill was found in, e.g. `.claude/skills`.
    pub root: String,
    /// The instructions below the frontmatter.
    pub body: String,
}

fn project_root(workspace: &Path) -> &Path {
    workspace
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(workspace)
}

/// The folders searched, from the one whose skill wins to the one whose skill loses.
fn roots(app_home: &Path, user: &UserFolders, workspace: &Path) -> Vec<Root> {
    let project = project_root(workspace);
    let root = |path: PathBuf, scope, skip_system| Root {
        path,
        scope,
        skip_system,
    };
    let mut roots = vec![
        root(project.join(".dsh").join("skills"), Scope::Project, false),
        root(
            project.join(".agents").join("skills"),
            Scope::Project,
            false,
        ),
        root(project.join(".codex").join("skills"), Scope::Project, true),
        root(project.join(".claude").join("skills"), Scope::Project, true),
        root(app_home.join("skills"), Scope::User, true),
    ];
    if let Some(agents) = &user.agents {
        roots.push(root(agents.join("skills"), Scope::User, false));
    }
    if let Some(home) = &user.home {
        for folder in [".codex", ".claude"] {
            roots.push(root(home.join(folder).join("skills"), Scope::User, true));
        }
    }
    roots
}

/// Every skill the workspace sees, in order of precedence: of two with the same name the
/// first is the one used. A folder or file that cannot be read is skipped.
pub fn discover(app_home: &Path, user: &UserFolders, workspace: &Path) -> Vec<Skill> {
    scan(roots(app_home, user, workspace), true)
}

fn scan(roots: Vec<Root>, allow_flat: bool) -> Vec<Skill> {
    let mut found = Vec::new();
    for root in roots {
        let entries = match std::fs::read_dir(&root.path) {
            Ok(entries) => entries,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!("skills in {} skipped: {error}", root.path.display());
                }
                continue;
            }
        };
        let mut names: Vec<_> = entries.flatten().map(|entry| entry.file_name()).collect();
        names.sort_by_key(|name| (name.to_string_lossy().to_lowercase(), name.clone()));
        let label = {
            let name = |path: Option<&Path>| {
                path.and_then(Path::file_name)
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            };
            format!("{}/{}", name(root.path.parent()), name(Some(&root.path)))
        };
        for name in names {
            if root.skip_system && name == ".system" {
                continue;
            }
            let path = root.path.join(&name);
            // Links are followed.
            let Ok(kind) = std::fs::metadata(&path) else {
                continue;
            };
            let (file, target, base) = if kind.is_dir() {
                (path.join("SKILL.md"), path.clone(), path)
            } else if allow_flat && name.to_string_lossy().ends_with(".md") {
                (path.clone(), path, root.path.clone())
            } else {
                continue;
            };
            let Some(text) = read(&file) else {
                continue;
            };
            let Some(parsed) = parse(&text) else {
                tracing::debug!("{} is not a skill", file.display());
                continue;
            };
            found.push(Skill {
                name: parsed.name,
                description: parsed.description,
                model_invocable: parsed.model_invocable,
                user_invocable: parsed.user_invocable,
                scope: root.scope,
                file,
                target,
                base,
                root: label.clone(),
                body: parsed.body,
            });
        }
    }
    found
}

fn read(file: &Path) -> Option<String> {
    let meta = std::fs::metadata(file).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return None;
    }
    std::fs::read_to_string(file).ok()
}

struct Parsed {
    name: String,
    description: String,
    model_invocable: bool,
    user_invocable: bool,
    body: String,
}

/// The YAML between a first line `---` and the next one, and what follows it.
fn frontmatter(text: &str) -> Option<(&str, &str)> {
    let (first, rest) = text.split_once('\n')?;
    if first.strip_suffix('\r').unwrap_or(first) != "---" {
        return None;
    }
    let mut at = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches('\n').trim_end_matches('\r') == "---" {
            return Some((&rest[..at], &rest[at + line.len()..]));
        }
        at += line.len();
    }
    None
}

fn parse(text: &str) -> Option<Parsed> {
    use yaml_rust2::{Yaml, YamlLoader};

    let (yaml, body) = frontmatter(text)?;
    let documents = YamlLoader::load_from_str(yaml).ok()?;
    let map = documents.first()?.as_hash()?;
    let get = |key: &str| map.get(&Yaml::String(key.to_string()));
    let field = |key: &str| {
        get(key)
            .and_then(Yaml::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let name = field("name")?;
    if !is_skill_name(&name) {
        return None;
    }
    let description = field("description")?;
    // Keys of an older format would be silently without effect, so the file is not used.
    if ["disableModelInvocation", "modelInvocable", "userInvocable"]
        .iter()
        .any(|key| get(key).is_some())
    {
        return None;
    }
    // `Err` when the key holds something that is not a yes or a no.
    let flag = |key: &str| -> Result<Option<bool>, ()> {
        match get(key) {
            None => Ok(None),
            Some(Yaml::Boolean(value)) => Ok(Some(*value)),
            Some(Yaml::Integer(1)) => Ok(Some(true)),
            Some(Yaml::Integer(0)) => Ok(Some(false)),
            Some(Yaml::String(value)) => match value.to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => Ok(Some(true)),
                "0" | "false" | "no" | "off" => Ok(Some(false)),
                _ => Err(()),
            },
            Some(_) => Err(()),
        }
    };
    Some(Parsed {
        name,
        description,
        model_invocable: flag("disable-model-invocation").ok()? != Some(true),
        user_invocable: flag("user-invocable").ok()? != Some(false),
        body: body.trim().to_string(),
    })
}

/// Lowercase words of letters and digits joined by single hyphens.
pub fn is_skill_name(name: &str) -> bool {
    name.split('-').all(|word| {
        !word.is_empty()
            && word
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    })
}

/// The skill used for each name, in the order of the names.
pub fn winners(skills: &[Skill]) -> Vec<&Skill> {
    let mut winners = std::collections::BTreeMap::new();
    for skill in skills {
        winners.entry(skill.name.as_str()).or_insert(skill);
    }
    winners.into_values().collect()
}

/// `skills.list`: what the user can load with `/name`.
pub fn list(skills: &[Skill]) -> Value {
    winners(skills)
        .into_iter()
        .filter(|skill| skill.user_invocable)
        .map(|skill| json!({ "name": skill.name, "description": skill.description }))
        .collect()
}

/// `skills.overview`: every skill, those hidden by a same-named one too.
pub fn overview(skills: &[Skill]) -> Value {
    let mut seen = std::collections::HashSet::new();
    skills
        .iter()
        .map(|skill| {
            json!({
                "name": skill.name,
                "description": skill.description,
                "scope": match skill.scope {
                    Scope::Project => "project",
                    Scope::User => "user",
                },
                "root": skill.root,
                "file": skill.file.to_string_lossy(),
                "target": skill.target.to_string_lossy(),
                "active": seen.insert(skill.name.as_str()),
                "userInvocable": skill.user_invocable,
                "modelInvocable": skill.model_invocable,
            })
        })
        .collect()
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The list of skills for the system prompt; `None` when there is none for the model.
pub fn catalog_prompt(skills: &[Skill]) -> Option<String> {
    let lines: Vec<String> = winners(skills)
        .into_iter()
        .filter(|skill| skill.model_invocable)
        .map(|skill| {
            let words: Vec<&str> = skill.description.split_whitespace().collect();
            let mut description = words.join(" ");
            if description.chars().count() > MAX_DESCRIPTION {
                description = description.chars().take(MAX_DESCRIPTION - 3).collect();
                description.push_str("...");
            }
            format!("- `{}`: {}", skill.name, escape(&description))
        })
        .collect();
    (!lines.is_empty()).then(|| {
        format!(
            "<system-reminder>\n\
             A skill is a reusable set of task-specific instructions. The following skills are available in this session:\n\
             \n\
             <available_skills>\n{}\n</available_skills>\n\
             \n\
             If the user names a skill, or the task clearly matches a skill's description, call the `skill` tool with the exact skill name before taking task actions. Load all applicable skills, then follow their full instructions. This catalog contains summaries only; do not infer or follow a skill's instructions until it has been loaded.\n\
             A user may also invoke a skill directly; its <skill_content> block then appears in this conversation. Follow it, and do not call the `skill` tool again for that skill.\n\
             </system-reminder>",
            lines.join("\n")
        )
    })
}

/// A loaded skill as the model reads it, from the tool or from `/name`.
pub fn render(skill: &Skill) -> String {
    format!(
        "<skill_content name=\"{}\">\n\
         <skill_resources>\n\
         Base directory for this skill: {}\n\
         Resolve relative paths mentioned by this skill against the base directory before using them. Load referenced resources only as needed.\n\
         </skill_resources>\n\
         \n\
         <skill_instructions>\n{}\n</skill_instructions>\n\
         </skill_content>",
        skill.name,
        escape(&skill.base.to_string_lossy()),
        skill.body
    )
}

/// The skill names written as `/name` words in a message, each once. A word with anything
/// else in it (a path such as `/usr/bin`) is ordinary text.
pub fn named_in(text: &str) -> Vec<&str> {
    let mut names = Vec::new();
    for word in text.split_whitespace() {
        if let Some(name) = word.strip_prefix('/')
            && is_skill_name(name)
            && !names.contains(&name)
        {
            names.push(name);
        }
    }
    names
}

/// The skill names written after `sigil` (`/name`, or GP's `$name`) anywhere in a message,
/// each once, for counting what the user called. Unlike [`named_in`] a name may run into
/// Japanese text (`/kfixで`); it must not run into a path (`/usr/bin`, `C:/x`, `a/b`) or a
/// file name. `plugin:name` counts as `name`. Whether a word is a skill is the caller's to
/// check against the real names: `/XJ` and `/MT:16` are options of Windows commands.
pub fn mentioned(text: &str, sigil: char) -> Vec<&str> {
    let opens = |c: char| c.is_whitespace() || !c.is_ascii() || "([{\"'`".contains(c);
    let mut names = Vec::new();
    let mut previous: Option<char> = None;
    for (at, c) in text.char_indices() {
        let starts = c == sigil && previous.is_none_or(opens);
        previous = Some(c);
        if !starts {
            continue;
        }
        let rest = &text[at + c.len_utf8()..];
        let end = rest
            .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == ':'))
            .unwrap_or(rest.len());
        let word = &rest[..end];
        let mut after = rest[end..].chars();
        let ends = match after.next() {
            None => true,
            Some('.') => after.next().is_none_or(char::is_whitespace),
            Some(next) => {
                next.is_whitespace()
                    || !next.is_ascii()
                    || !(next.is_ascii_alphanumeric() || "/\\_".contains(next))
            }
        };
        let name = word.rsplit(':').next().unwrap_or_default();
        if ends && is_skill_name(name) && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// What a message that names skills carries besides the user's words.
pub fn invoked(skills: &[Skill], names: &[&str]) -> Vec<ContentBlock> {
    let winners = winners(skills);
    names
        .iter()
        .filter_map(|name| {
            winners
                .iter()
                .find(|skill| skill.name == *name && skill.user_invocable)
        })
        .map(|skill| ContentBlock::text(render(skill)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("ad-server-skills-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Folder(path)
        }

        fn write(&self, file: &str, text: &str) {
            let path = self.0.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn discover(&self, workspace: &str) -> Vec<Skill> {
            let user = UserFolders {
                home: Some(self.0.join("user")),
                agents: Some(self.0.join("agents")),
            };
            discover(&self.0.join("app"), &user, &self.0.join(workspace))
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn skill(name: &str, extra: &str) -> String {
        format!("---\nname: {name}\ndescription: about {name}\n{extra}---\n\n  Do {name}.  \n")
    }

    #[test]
    fn the_projects_skill_wins_over_the_users_and_the_repository_root_is_searched() {
        let folder = Folder::new("precedence");
        folder.write("repo/.git/HEAD", "");
        folder.write("repo/.claude/skills/review/SKILL.md", &skill("review", ""));
        folder.write("repo/.agents/skills/note.md", &skill("note", ""));
        folder.write("app/skills/mine/SKILL.md", &skill("mine", ""));
        folder.write("app/skills/.system/SKILL.md", &skill("system", ""));
        folder.write("agents/skills/review/SKILL.md", &skill("review", ""));
        folder.write("user/.codex/skills/.system/inner.md", &skill("inner", ""));
        folder.write("user/.claude/skills/last.md", &skill("last", ""));
        folder.write("user/.claude/skills/notes.txt", &skill("txt", ""));
        std::fs::create_dir_all(folder.0.join("repo/deep/below")).unwrap();

        let skills = folder.discover("repo/deep/below");
        let found: Vec<(&str, &str)> = skills
            .iter()
            .map(|skill| (skill.name.as_str(), skill.root.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("note", ".agents/skills"),
                ("review", ".claude/skills"),
                ("mine", "app/skills"),
                ("review", "agents/skills"),
                ("last", ".claude/skills"),
            ]
        );
        assert_eq!(skills[0].base, folder.0.join("repo/.agents/skills"));
        assert_eq!(skills[0].target, skills[0].file);
        assert_eq!(
            skills[1].target,
            folder.0.join("repo/.claude/skills/review")
        );
        assert_eq!(skills[1].body, "Do review.");
        let names: Vec<&str> = winners(&skills).iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["last", "mine", "note", "review"]);
        let rows = overview(&skills);
        assert_eq!(rows[3]["active"], false);
        assert_eq!(rows[1]["scope"], "project");
        assert_eq!(rows[3]["scope"], "user");
    }

    #[test]
    fn the_frontmatter_decides_who_may_load_a_skill() {
        let parsed = |text: &str| parse(text).map(|p| (p.model_invocable, p.user_invocable));
        assert_eq!(parsed(&skill("a", "")), Some((true, true)));
        assert_eq!(
            parsed(&skill("a", "disable-model-invocation: yes\n")),
            Some((false, true))
        );
        assert_eq!(
            parsed(&skill("a", "user-invocable: 0\n")),
            Some((true, false))
        );
        assert_eq!(
            parsed("---\r\nname: a\r\ndescription: b\r\n---\r\nx"),
            Some((true, true))
        );
        for broken in [
            skill("a", "userInvocable: true\n"),
            skill("a", "user-invocable: maybe\n"),
            skill("Not-Valid", ""),
            skill("a--b", ""),
            "---\nname: a\n---\nno description".into(),
            "---\nname: a\ndescription: b\nnever closed".into(),
            "name: a\ndescription: b\n".into(),
            "---\n: [\n---\n".into(),
        ] {
            assert_eq!(parsed(&broken), None, "{broken}");
        }
    }

    #[test]
    fn the_catalog_lists_what_the_model_may_load_and_slash_words_load_the_users() {
        let folder = Folder::new("catalog");
        folder.write("app/skills/shown.md", &skill("shown", ""));
        folder.write(
            "app/skills/long.md",
            &format!(
                "---\nname: long\ndescription: \"a  <b>\\n{}\"\n---\n",
                "z".repeat(600)
            ),
        );
        folder.write(
            "app/skills/manual.md",
            &skill("manual", "disable-model-invocation: true\n"),
        );
        folder.write(
            "app/skills/auto.md",
            &skill("auto", "user-invocable: false\n"),
        );
        let skills = folder.discover("work");
        let catalog = catalog_prompt(&skills).unwrap();
        assert!(
            catalog.contains("<available_skills>\n- `auto`: about auto\n- `long`: a &lt;b&gt; zz")
        );
        assert!(catalog.contains("zzz...\n- `shown`: about shown\n</available_skills>"));
        assert!(!catalog.contains("manual"));
        assert_eq!(catalog_prompt(&[]), None);

        let text = "/manual を使って /auto /missing /usr/bin 5/8 /manual\n/shown";
        let names = named_in(text);
        assert_eq!(names, ["manual", "auto", "missing", "shown"]);
        let blocks = invoked(&skills, &names);
        assert_eq!(blocks.len(), 2);
        let ContentBlock::Text { text } = &blocks[0] else {
            panic!("not text");
        };
        assert!(text.starts_with(
            "<skill_content name=\"manual\">\n<skill_resources>\nBase directory for this skill: "
        ));
        assert!(text.ends_with("</skill_resources>\n\n<skill_instructions>\nDo manual.\n</skill_instructions>\n</skill_content>"));
        let listed = list(&skills);
        let listed: Vec<&str> = listed
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["name"].as_str().unwrap())
            .collect();
        assert_eq!(listed, ["long", "manual", "shown"]);
    }

    #[test]
    fn mentions_are_names_after_the_sigil_but_not_paths_or_options() {
        let text = "/kfixで直して。次は (/yomiyasu) と /XJ /MT:16 /usr/bin C:/x/y a/b ./kfix2 /plugin:forma /ok.\n/dot.txt";
        assert_eq!(mentioned(text, '/'), ["kfix", "yomiyasu", "forma", "ok"]);
        assert_eq!(
            mentioned("$hodomia で $yomiyasu:yomiyasu、$5 と $PATH と a$b", '$'),
            ["hodomia", "yomiyasu", "5"]
        );
    }
}
