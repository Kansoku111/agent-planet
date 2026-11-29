//! Semantic-version order, prereleases included (the old server/update-checks.js).

use std::cmp::Ordering;

struct Version<'a> {
    core: [u64; 3],
    pre: Option<&'a str>,
}

fn parse(text: &str) -> Option<Version<'_>> {
    // Build metadata does not order versions.
    let text = match text.split_once('+') {
        Some((text, build)) if is_identifiers(build) => text,
        Some(_) => return None,
        None => text,
    };
    let (core, pre) = match text.split_once('-') {
        Some((core, pre)) if is_identifiers(pre) => (core, Some(pre)),
        Some(_) => return None,
        None => (text, None),
    };
    let mut parts = core.split('.');
    let mut number = || {
        let part = parts.next()?;
        let digits = !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
        digits.then(|| part.parse::<u64>().ok()).flatten()
    };
    let core = [number()?, number()?, number()?];
    parts.next().is_none().then_some(Version { core, pre })
}

fn is_identifiers(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-')
}

pub fn is_version(text: &str) -> bool {
    parse(text).is_some()
}

fn compare_pre(left: &str, right: &str) -> Ordering {
    let (mut left, mut right) = (left.split('.'), right.split('.'));
    loop {
        let (a, b) = match (left.next(), right.next()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(a), Some(b)) => (a, b),
        };
        let number = |part: &str| {
            part.bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| part.parse::<u64>().ok())
                .flatten()
        };
        let order = match (number(a), number(b)) {
            (Some(a), Some(b)) => a.cmp(&b),
            // Numbers rank below words.
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => a.cmp(b),
        };
        if order != Ordering::Equal {
            return order;
        }
    }
}

/// `candidate` when it is a newer version than `installed`.
pub fn newer<'a>(installed: &str, candidate: &'a str) -> Option<&'a str> {
    (compare(candidate, installed)? == Ordering::Greater).then_some(candidate)
}

/// The order of two versions; None when either is not one.
pub fn compare(a: &str, b: &str) -> Option<Ordering> {
    let (a, b) = (parse(a)?, parse(b)?);
    Some(a.core.cmp(&b.core).then_with(|| match (a.pre, b.pre) {
        (None, None) => Ordering::Equal,
        // A release ranks above its prereleases.
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => compare_pre(a, b),
    }))
}

/// The first version in a program's output, such as "2.1.3 (Claude Code)".
pub fn find(output: &str) -> Option<&str> {
    let bytes = output.as_bytes();
    let mut start = 0;
    while start < bytes.len() {
        if !bytes[start].is_ascii_digit() {
            start += 1;
            continue;
        }
        // Digits and dots, then an optional prerelease.
        let mut end = start;
        while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'.') {
            end += 1;
        }
        let core = output[start..end].trim_end_matches('.');
        if core.split('.').count() >= 3 {
            let three: Vec<&str> = core.splitn(4, '.').take(3).collect();
            let length = three.iter().map(|part| part.len()).sum::<usize>() + 2;
            let mut end = start + length;
            if bytes.get(end) == Some(&b'-') {
                let mut after = end + 1;
                while after < bytes.len()
                    && (bytes[after].is_ascii_alphanumeric()
                        || bytes[after] == b'.'
                        || bytes[after] == b'-')
                {
                    after += 1;
                }
                if after > end + 1 {
                    end = after;
                }
            }
            // A sentence may end right after the version.
            let found = output[start..end].trim_end_matches(['.', '-']);
            return Some(found).filter(|found| is_version(found));
        }
        start = end;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_ordered_as_semver() {
        let order = [
            "0.1.0-alpha",
            "0.1.0-alpha.1",
            "0.1.0-alpha.beta",
            "0.1.0-beta.2",
            "0.1.0-beta.11",
            "0.1.0-rc.1",
            "0.1.0",
            "0.1.1",
            "0.2.0",
            "0.10.0",
            "1.0.0",
        ];
        for pair in order.windows(2) {
            assert_eq!(compare(pair[0], pair[1]), Some(Ordering::Less), "{pair:?}");
            assert_eq!(newer(pair[0], pair[1]), Some(pair[1]), "{pair:?}");
            assert_eq!(newer(pair[1], pair[0]), None, "{pair:?}");
        }
        assert_eq!(compare("1.0.0+a", "1.0.0+b"), Some(Ordering::Equal));
        assert_eq!(newer("0.1.0", "0.1.0"), None);
        for wrong in ["", "1.0", "v1.0.0", "1.0.0.0", "1.0.x", "1.0.0-", "1.0.0 "] {
            assert!(!is_version(wrong), "{wrong}");
        }
    }

    #[test]
    fn a_version_is_found_in_output() {
        assert_eq!(find("2.1.3 (Claude Code)\n"), Some("2.1.3"));
        assert_eq!(find("claude v10.0.0-beta.1."), Some("10.0.0-beta.1"));
        assert_eq!(find("node 24, cli 1.2.3.4"), Some("1.2.3"));
        assert_eq!(find("no version 1.2 here"), None);
    }
}
