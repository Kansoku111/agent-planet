//! The Claude subscription's limit windows, as Claude Code reports them in the
//! `rate_limit_event` of its own output (the old server/claude-limits.js). Nothing asks for them:
//! they come with a turn that runs anyway, so they are as fresh as the last turn.
//!
//! The headless runner hands over the same reading already reduced
//! (`RunnerEvent::RateLimits`); both forms are taken by [`ClaudeLimits::reading`].

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tasks::store::write_atomic;

const FILE: &str = "claude-limits.json";
/// The reported windows: their key, label and length in seconds.
const WINDOWS: [(&str, &str, u64); 2] = [
    ("five_hour", "5時間", 5 * 3600),
    ("seven_day", "週間", 7 * 86_400),
];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Window {
    #[serde(default)]
    pub label: String,
    pub seconds: u64,
    pub used_percent: f64,
    /// Milliseconds since the epoch.
    #[serde(default)]
    pub reset_at: Option<i64>,
}

/// `ClaudeLimits` in web/src/types.ts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reading {
    pub status: String,
    pub windows: Vec<Window>,
    pub fetched_at: i64,
}

/// Unix seconds, or milliseconds if that is what came.
fn to_ms(value: &Value) -> Option<i64> {
    let value = value.as_f64().filter(|v| v.is_finite() && *v > 0.0)?;
    Some(if value < 1e12 { value * 1000.0 } else { value } as i64)
}

/// The windows of one event reduced to what the UI shows; None when it carries no usage (older
/// Claude Code builds send only a status and a reset). `utilization` is a fraction, 0 to 1.
pub fn normalize(info: &Value, now: i64) -> Option<Reading> {
    let reported = info.get("unifiedWindows")?;
    let windows: Vec<Window> = WINDOWS
        .iter()
        .filter_map(|(key, label, seconds)| {
            let entry = reported.get(*key)?;
            let used = entry["utilization"].as_f64().filter(|v| v.is_finite())?;
            Some(Window {
                label: label.to_string(),
                seconds: *seconds,
                used_percent: (used * 100.0).clamp(0.0, 100.0),
                reset_at: to_ms(&entry["resetsAt"]),
            })
        })
        .collect();
    (!windows.is_empty()).then(|| Reading {
        status: "ok".into(),
        windows,
        fetched_at: now,
    })
}

/// A newer reading wins window by window; a window it does not carry keeps its last reading.
fn merge(previous: Option<&Reading>, mut next: Reading) -> Reading {
    if let Some(previous) = previous {
        let kept: Vec<Window> = previous
            .windows
            .iter()
            .filter(|old| next.windows.iter().all(|new| new.seconds != old.seconds))
            .cloned()
            .collect();
        next.windows.extend(kept);
        next.windows.sort_by_key(|window| window.seconds);
    }
    next
}

pub struct ClaudeLimits {
    file: PathBuf,
    current: Option<Reading>,
}

impl ClaudeLimits {
    pub fn open(home: &Path) -> ClaudeLimits {
        let file = home.join(FILE);
        let current = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Reading>(&bytes).ok())
            .filter(|reading| reading.status == "ok" && !reading.windows.is_empty());
        ClaudeLimits { file, current }
    }

    pub fn current(&self) -> Option<&Reading> {
        self.current.as_ref()
    }

    /// Takes the `rate_limit_info` of one event, or a reading already in the UI's shape;
    /// the new reading when it carried usage.
    pub fn reading(&mut self, info: &Value) -> Option<Reading> {
        let taken = match Reading::deserialize(info) {
            Ok(reading) if reading.status == "ok" && !reading.windows.is_empty() => reading,
            _ => normalize(info, ad_core::now_ms())?,
        };
        let next = merge(self.current.as_ref(), taken);
        self.current = Some(next.clone());
        let bytes = serde_json::to_vec(&next).unwrap_or_default();
        if let Err(error) = write_atomic(&self.file, &bytes) {
            tracing::warn!("cannot save the Claude limits: {error:#}");
        }
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn readings_are_merged_window_by_window() {
        let home = std::env::temp_dir().join(format!("ad-limits-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let mut limits = ClaudeLimits::open(&home);
        assert!(limits.reading(&json!({ "status": "allowed" })).is_none());
        let first = limits
            .reading(&json!({ "unifiedWindows": {
                "seven_day": { "utilization": 0.25, "resetsAt": 1_800_000_000 },
                "five_hour": { "utilization": 2.0 },
            } }))
            .unwrap();
        assert_eq!(first.windows[0].used_percent, 100.0);
        assert_eq!(first.windows[1].reset_at, Some(1_800_000_000_000));
        let second = limits
            .reading(&json!({ "unifiedWindows": { "five_hour": { "utilization": 0.5 } } }))
            .unwrap();
        assert_eq!(second.windows.len(), 2);
        assert_eq!(second.windows[0].used_percent, 50.0);
        assert_eq!(second.windows[1].used_percent, 25.0);
        assert_eq!(ClaudeLimits::open(&home).current(), Some(&second));
        // As the headless runner reports it.
        let third = limits
            .reading(&json!({ "status": "ok", "fetchedAt": 5, "windows": [
                { "label": "週間", "seconds": 604_800, "usedPercent": 75.0, "resetAt": null },
            ] }))
            .unwrap();
        assert_eq!(third.windows[0].used_percent, 50.0);
        assert_eq!(third.windows[1].used_percent, 75.0);
        assert_eq!(third.fetched_at, 5);
        std::fs::remove_dir_all(home).unwrap();
    }
}
