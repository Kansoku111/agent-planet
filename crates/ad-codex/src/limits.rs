//! The ChatGPT plan's usage limits as the bundled Codex reports them, separate from the
//! ChatGPT (SIWC) sign-in of ordinary tasks. The old app's chatgpt-usage.js.

use serde_json::{Map, Value, json};

/// Shown where the Codex sign-in is missing.
pub const SIGN_IN_HINT: &str = "画像生成と利用上限を使うには、設定 → アカウント → Codex（GP・画像生成）でサインインしてください。";

const FAILED: &str =
    "Codex の利用上限を取得できませんでした。設定 → アカウントの Codex 接続を確認してください。";

fn window_label(seconds: f64) -> String {
    if seconds == 604_800.0 {
        "週間".into()
    } else if seconds == 86_400.0 {
        "1日".into()
    } else if seconds % 3600.0 == 0.0 {
        format!("{}時間", seconds / 3600.0)
    } else {
        format!("{}分", (seconds / 60.0).round())
    }
}

/// The Codex bucket of a reply or notification; another model's quota is never shown as
/// Codex's.
fn codex_bucket(body: &Value) -> Option<&Map<String, Value>> {
    let bucket = match body["rateLimitsByLimitId"]["codex"].as_object() {
        Some(bucket) => bucket,
        None => body["rateLimits"].as_object()?,
    };
    match bucket.get("limitId") {
        None | Some(Value::Null) => Some(bucket),
        Some(id) if id == "codex" => Some(bucket),
        _ => None,
    }
}

/// The `chatgptUsage` the windows show, from a bucket.
fn normalize(bucket: &Map<String, Value>, now: i64) -> Value {
    let mut windows: Vec<(f64, Value)> = ["primary", "secondary"]
        .iter()
        .filter_map(|key| {
            let window = bucket.get(*key)?;
            let used = window["usedPercent"].as_f64()?;
            // A missing duration is unknown, not a window of zero hours.
            let minutes = window["windowDurationMins"]
                .as_f64()
                .filter(|minutes| *minutes > 0.0)?;
            let seconds = minutes * 60.0;
            let reset = window["resetsAt"].as_f64().map(|at| (at * 1000.0) as i64);
            Some((
                seconds,
                json!({
                    "label": window_label(seconds),
                    "seconds": seconds as i64,
                    "usedPercent": used.clamp(0.0, 100.0),
                    "resetAt": reset,
                }),
            ))
        })
        .collect();
    windows.sort_by(|a, b| a.0.total_cmp(&b.0));
    let reached = match bucket.get("rateLimitReachedType") {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    };
    json!({
        "status": "ok",
        "plan": bucket.get("planType").and_then(Value::as_str),
        "limitReached": reached,
        "windows": windows.into_iter().map(|(_, window)| window).collect::<Vec<_>>(),
        "fetchedAt": now,
    })
}

/// `previous` with the non-null fields of `patch`: updates are partial, and a null means
/// "not in this update", not "gone".
fn merged(previous: Option<&Value>, patch: &Value) -> Value {
    let mut next = previous
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(patch) = patch.as_object() {
        for (key, value) in patch {
            if !value.is_null() {
                next.insert(key.clone(), value.clone());
            }
        }
    }
    Value::Object(next)
}

/// Keeps the last full snapshot, so that a partial update cannot erase windows or metadata.
#[derive(Default)]
pub struct Tracker {
    snapshot: Option<Value>,
}

impl Tracker {
    /// An `account/rateLimits/updated` notification; None when it is about something else.
    pub fn update(&mut self, params: &Value, now: i64) -> Option<Value> {
        let patch = Value::Object(codex_bucket(params)?.clone());
        let mut next = merged(self.snapshot.as_ref(), &patch);
        for key in ["primary", "secondary"] {
            if !patch[key].is_null() {
                next[key] = merged(
                    self.snapshot.as_ref().and_then(|old| old.get(key)),
                    &patch[key],
                );
            }
        }
        let usage = normalize(next.as_object()?, now);
        self.snapshot = Some(next);
        Some(usage)
    }

    /// A full read, which is authoritative: its nulls and a sign-out count. `Ok(None)`: not
    /// signed in.
    pub fn read(&mut self, reply: anyhow::Result<Option<Value>>, now: i64) -> Value {
        match reply {
            Ok(Some(body)) => {
                let bucket = codex_bucket(&body).cloned();
                self.snapshot = bucket.clone().map(Value::Object);
                normalize(&bucket.unwrap_or_default(), now)
            }
            Ok(None) => {
                self.snapshot = None;
                // The UI has its own wording, and its type has no message.
                json!({ "status": "signed-out" })
            }
            Err(error) => {
                tracing::warn!("cannot read the Codex usage limits: {error}");
                self.snapshot = None;
                let message = error
                    .downcast_ref::<crate::install::VersionMismatch>()
                    .map_or_else(|| FAILED.to_owned(), ToString::to_string);
                json!({ "status": "error", "message": message })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> Value {
        json!({
            "rateLimits": { "limitId": "codex", "planType": "plus",
                "primary": { "usedPercent": 120.0, "windowDurationMins": 10080, "resetsAt": 2000 },
                "secondary": { "usedPercent": 12.5, "windowDurationMins": 300, "resetsAt": null },
                "rateLimitReachedType": null },
        })
    }

    #[test]
    fn windows_are_labelled_clamped_and_sorted() {
        let usage = Tracker::default().read(Ok(Some(full())), 7);
        assert_eq!(
            usage,
            json!({
                "status": "ok", "plan": "plus", "limitReached": false, "fetchedAt": 7,
                "windows": [
                    { "label": "5時間", "seconds": 18000, "usedPercent": 12.5, "resetAt": null },
                    { "label": "週間", "seconds": 604800, "usedPercent": 100.0, "resetAt": 2000000 },
                ],
            })
        );
        assert_eq!(window_label(5400.0), "90分");
        assert_eq!(window_label(86_400.0), "1日");
    }

    #[test]
    fn partial_updates_keep_what_they_leave_out() {
        let mut tracker = Tracker::default();
        tracker.read(Ok(Some(full())), 0);
        let usage = tracker
            .update(
                &json!({ "rateLimits": { "limitId": "codex", "planType": null,
                    "primary": { "usedPercent": 40.0, "windowDurationMins": null, "resetsAt": null },
                    "secondary": null, "rateLimitReachedType": "primary" } }),
                9,
            )
            .unwrap();
        assert_eq!(usage["plan"], "plus");
        assert_eq!(usage["limitReached"], true);
        assert_eq!(usage["windows"][1]["usedPercent"], 40.0);
        assert_eq!(usage["windows"][1]["resetAt"], 2000000);
        assert_eq!(usage["windows"][0]["usedPercent"], 12.5);
        // Another model's bucket is not Codex's.
        assert!(
            tracker
                .update(&json!({ "rateLimits": { "limitId": "other" } }), 10)
                .is_none()
        );
        // The bucket named codex wins over the default one.
        let usage = tracker.read(
            Ok(Some(json!({
                "rateLimits": { "limitId": "other" },
                "rateLimitsByLimitId": { "codex": { "limitId": "codex", "planType": "pro" } },
            }))),
            11,
        );
        assert_eq!(usage["plan"], "pro");
        assert_eq!(usage["windows"], json!([]));
    }

    #[test]
    fn sign_out_and_failure_say_what_to_do() {
        let mut tracker = Tracker::default();
        tracker.read(Ok(Some(full())), 0);
        assert_eq!(tracker.read(Ok(None), 0)["status"], "signed-out");
        let failed = tracker.read(Err(anyhow::anyhow!("boom")), 0);
        assert_eq!(failed, json!({ "status": "error", "message": FAILED }));
        // Nothing is left of the earlier snapshot.
        let usage = tracker
            .update(&json!({ "rateLimits": { "limitId": "codex" } }), 0)
            .unwrap();
        assert_eq!(usage["windows"], json!([]));
    }
}
