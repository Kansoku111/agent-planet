//! Telling a spent usage limit from other failures (the old leader-usage-limit.js). A bare
//! HTTP 429 is not one: it can be a passing rate limit.

use sha2::{Digest, Sha256};

/// What a prompt the app wrote for a switch says. A turn it began never leads to another
/// switch.
pub const FALLBACK_MARK: &str = "[Agent Desk 利用上限フォールバック]";

/// How a prompt is told apart without keeping its text: SHA-256 (hex) of it, trimmed.
pub fn prompt_hash(text: &str) -> String {
    Sha256::digest(text.trim())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

const SIGNS: [&str; 6] = [
    "subscription_sharing_usage_limit_exceeded",
    "subscription sharing usage limit",
    "usage_limit_reached",
    "usage_limit_exceeded",
    "hit your limit",
    "hit your usage limit",
];

/// Whether an error's text says that a usage limit is used up.
pub fn is_usage_limit(text: &str) -> bool {
    // Claude Code writes the apostrophe of "You've" either way.
    let text = text.to_lowercase().replace('\u{2019}', "'");
    SIGNS.iter().any(|sign| match text.find(sign) {
        // The two phrases count only as "you've hit …" or "you have hit …".
        Some(_) if sign.starts_with("hit ") => {
            text.contains(&format!("you've {sign}")) || text.contains(&format!("you have {sign}"))
        }
        found => found.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_spent_allowance_counts() {
        for spent in [
            "429 usage_limit_reached",
            "You've hit your usage limit.",
            "You\u{2019}ve hit your limit · resets 3pm",
            "you have hit your limit",
            r#"{"error":"Subscription_Sharing_Usage_Limit_Exceeded"}"#,
        ] {
            assert!(is_usage_limit(spent), "{spent}");
        }
        for other in [
            "429 Too Many Requests",
            "rate_limit_error",
            "we hit your limit",
            "context limit reached",
            "",
        ] {
            assert!(!is_usage_limit(other), "{other}");
        }
    }
}
