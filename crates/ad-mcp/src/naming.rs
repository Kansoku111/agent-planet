//! Model-facing tool names. Identical to the old app (dsh `mcp-client` and
//! `dsh-acp`), so imported histories and permission rules keep matching.

use std::fmt::Write as _;

use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::McpError;

/// Strictest function-name limit among the supported providers.
const MAX_PUBLIC_NAME_LENGTH: usize = 64;
const HASH_LENGTH: usize = 12;
const MAX_SERVER_NAME_LENGTH: usize = 32;

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn hex_prefix(input: &str, length: usize) -> String {
    let mut hex = String::new();
    for byte in Sha256::digest(input.as_bytes()) {
        let _ = write!(hex, "{byte:02x}");
    }
    hex.truncate(length);
    hex
}

/// Turns a configured server name into the namespace used in tool names. Names
/// that are already valid are kept; others are made ASCII and get a hash so two
/// different names cannot end up equal.
pub fn normalize_server_name(name: &str) -> Result<String, McpError> {
    if name.trim().is_empty() || name.chars().any(|c| c.is_ascii_control()) {
        return Err(McpError::Config {
            server: name.escape_debug().to_string(),
            message: "invalid server name".into(),
        });
    }
    if name.len() <= MAX_SERVER_NAME_LENGTH && name.chars().all(is_name_char) {
        return Ok(name.to_string());
    }
    let mut stem = String::new();
    let mut gap = false;
    for c in name.nfkd() {
        if is_name_char(c) {
            if gap {
                stem.push('_');
                gap = false;
            }
            stem.push(c);
        } else {
            gap = true;
        }
    }
    if gap {
        stem.push('_');
    }
    let stem: String = stem.trim_matches('_').chars().take(20).collect();
    let stem = if stem.is_empty() { "server" } else { &stem };
    let mut result = format!("{stem}_{}", hex_prefix(name, 8));
    result.truncate(MAX_SERVER_NAME_LENGTH);
    Ok(result)
}

/// `mcp__<server>__<tool>`. When characters have to be replaced or the name is
/// too long, a hash of the exact identity is appended so that different tools
/// never collapse into one name.
pub fn public_tool_name(server: &str, raw: &str) -> String {
    let joined = format!("mcp__{server}__{raw}");
    let normalized = replace_invalid(&joined);
    if normalized == joined && normalized.len() <= MAX_PUBLIC_NAME_LENGTH {
        return normalized;
    }
    hashed_tool_name(server, raw)
}

/// The suffixed form. Also used when two clean names collide across servers
/// (server `a` tool `b__c` and server `a__b` tool `c`).
pub(crate) fn hashed_tool_name(server: &str, raw: &str) -> String {
    let mut name = replace_invalid(&format!("mcp__{server}__{raw}"));
    // All characters are ASCII after replacement.
    name.truncate(MAX_PUBLIC_NAME_LENGTH - HASH_LENGTH - 1);
    name.push('_');
    name.push_str(&hex_prefix(&format!("{server}\0{raw}"), HASH_LENGTH));
    name
}

fn replace_invalid(name: &str) -> String {
    // The old app replaced per UTF-16 unit, so a character outside the BMP
    // becomes two underscores there as well.
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if is_name_char(c) {
            out.push(c);
        } else {
            (0..c.len_utf16()).for_each(|_| out.push('_'));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_names_are_kept_verbatim() {
        assert_eq!(
            public_tool_name("agent-team", "spawn"),
            "mcp__agent-team__spawn"
        );
        assert_eq!(normalize_server_name("browser_use").unwrap(), "browser_use");
    }

    #[test]
    fn lossy_names_get_an_identity_hash() {
        let a = public_tool_name("files", "read.file");
        let b = public_tool_name("files", "read/file");
        assert!(a.starts_with("mcp__files__read_file_"), "{a}");
        assert_ne!(a, b);
        let long = public_tool_name("files", &"x".repeat(100));
        assert_eq!(long.len(), 64);
        assert!(long.chars().all(is_name_char));
    }

    #[test]
    fn rejects_blank_or_control_server_names() {
        assert!(normalize_server_name("  ").is_err());
        assert!(normalize_server_name("a\nb").is_err());
    }
}
