//! The environment a command starts with.

use std::collections::BTreeMap;
use std::ffi::OsString;

/// Variables set for every command so pagers and colors do not garble output
/// (same set as the old app's shell executor).
const OVERRIDES: [(&str, &str); 3] = [("NO_COLOR", "1"), ("PAGER", "cat"), ("GIT_PAGER", "cat")];

/// Names that look like credentials. Same heuristic as the old app: the
/// server's own API keys must not reach model-written commands by accident.
fn looks_secret(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    ["KEY", "PASSWORD", "SECRET", "TOKEN"]
        .iter()
        .any(|part| upper.contains(part))
}

/// An environment keyed the way the platform compares names: case-insensitive
/// on Windows, exact elsewhere.
#[derive(Default)]
pub(crate) struct Environment {
    entries: BTreeMap<String, (OsString, OsString)>,
}

impl Environment {
    fn key(name: &str) -> String {
        if cfg!(windows) {
            name.to_uppercase()
        } else {
            name.to_string()
        }
    }

    pub(crate) fn set(&mut self, name: impl Into<OsString>, value: impl Into<OsString>) {
        let name = name.into();
        self.entries
            .insert(Self::key(&name.to_string_lossy()), (name, value.into()));
    }

    #[cfg(test)]
    pub(crate) fn get(&self, name: &str) -> Option<&OsString> {
        self.entries.get(&Self::key(name)).map(|(_, value)| value)
    }

    /// Entries in the order a Windows environment block expects.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&OsString, &OsString)> {
        self.entries.values().map(|(name, value)| (name, value))
    }

    /// The parent environment without credential-shaped names, plus the
    /// pager overrides. `explicit` wins over both, including secrets the
    /// caller passes on purpose.
    pub(crate) fn for_command(
        parent: impl IntoIterator<Item = (OsString, OsString)>,
        explicit: &[(String, String)],
    ) -> Self {
        let mut env = Self::default();
        for (name, value) in parent {
            if !looks_secret(&name.to_string_lossy()) {
                env.set(name, value);
            }
        }
        for (name, value) in OVERRIDES {
            env.set(name, value);
        }
        for (name, value) in explicit {
            env.set(name, value);
        }
        env
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_shaped_parent_variables_are_removed() {
        let parent = [
            ("PATH", "x"),
            ("OPENAI_API_KEY", "a"),
            ("GH_TOKEN", "b"),
            ("db_password", "c"),
            ("CLIENT_SECRET", "d"),
        ]
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));
        let env = Environment::for_command(parent, &[("MY_TOKEN".into(), "kept".into())]);
        let names: Vec<String> = env
            .iter()
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"PATH".to_string()));
        for gone in ["OPENAI_API_KEY", "GH_TOKEN", "db_password", "CLIENT_SECRET"] {
            assert!(!names.contains(&gone.to_string()), "{gone} leaked");
        }
        assert_eq!(env.get("MY_TOKEN"), Some(&OsString::from("kept")));
        assert_eq!(env.get("GIT_PAGER"), Some(&OsString::from("cat")));
    }

    #[cfg(windows)]
    #[test]
    fn windows_names_are_case_insensitive() {
        let parent = [(OsString::from("Path"), OsString::from("old"))];
        let env = Environment::for_command(parent, &[("PATH".into(), "new".into())]);
        assert_eq!(
            env.iter()
                .filter(|(n, _)| n.to_string_lossy().eq_ignore_ascii_case("path"))
                .count(),
            1
        );
        assert_eq!(env.get("path"), Some(&OsString::from("new")));
    }
}
