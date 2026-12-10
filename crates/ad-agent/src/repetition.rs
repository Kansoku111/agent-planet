//! 同じ引数のツール呼び出しが続く繰り返しの対策。
//!
//! 注意文と段階は旧版が使っていた dsh-repeat-tool-reminder (MIT, DeepSeek) の
//! 移植 (3 回目は短い注意、5 回目以降の段は詳しい注意)。旧版は注意を出すだけ
//! だったが、ここでは 8 回目で実行を止める。ビルド状況の確認のように同じ引数で
//! 結果が変わる呼び出しは進んでいるので、停止は「結果まで同じ」回数で判断する。
//! 結果に時刻などが混じって毎回変わる場合に備えて、結果を問わない上限も持つ。

use ad_core::{ContentBlock, ToolOutput};
use serde_json::Value;

const ARGUMENTS_PREVIEW_CHARS: usize = 500;

#[derive(Clone, Debug)]
pub struct RepetitionPolicy {
    /// 結果に注意文を足す連続回数。
    pub remind_at: Vec<u32>,
    /// 同じ呼び出しが同じ結果で続いたとき、実行を止める回数。
    pub stop_at: Option<u32>,
    /// 結果を問わず、同じ呼び出しが続いたとき実行を止める回数。
    pub hard_stop_at: Option<u32>,
    /// 数えないツール。数も連続も切らない (待機や状態確認用)。
    pub exclude: Vec<String>,
    /// 出力上限で切れて実行しなかったツール呼び出しの応答が続いたとき、実行を止める
    /// 回数。引数が毎回上限を超えるモデルは送り直しを繰り返し、そのたびに上限いっぱい
    /// の出力に課金されるため。切れなかった応答が挟まれば数え直す。
    pub truncated_stop_at: Option<u32>,
}

impl Default for RepetitionPolicy {
    fn default() -> Self {
        RepetitionPolicy {
            remind_at: vec![3, 5],
            stop_at: Some(8),
            hard_stop_at: Some(20),
            exclude: Vec::new(),
            truncated_stop_at: Some(3),
        }
    }
}

impl RepetitionPolicy {
    pub fn disabled() -> Self {
        RepetitionPolicy {
            remind_at: Vec::new(),
            stop_at: None,
            hard_stop_at: None,
            exclude: Vec::new(),
            truncated_stop_at: None,
        }
    }
}

struct Chain {
    key: (String, String),
    calls: u32,
    same_result: u32,
    content: Vec<ContentBlock>,
    is_error: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Observation {
    pub count: u32,
    pub reminder: Option<String>,
    pub stop: bool,
}

#[derive(Default)]
pub(crate) struct RepetitionTracker {
    chain: Option<Chain>,
}

impl RepetitionTracker {
    /// 利用者の入力が入ったら、そこで連続は切れる。
    pub fn reset(&mut self) {
        self.chain = None;
    }

    /// 呼び出し順に、実行結果を 1 件ずつ渡す。
    pub fn observe(
        &mut self,
        policy: &RepetitionPolicy,
        name: &str,
        arguments: &Value,
        output: &ToolOutput,
    ) -> Option<Observation> {
        if policy.exclude.iter().any(|excluded| excluded == name) {
            return None;
        }
        let key = (name.to_string(), canonical(arguments));
        match &mut self.chain {
            Some(chain) if chain.key == key => {
                chain.calls += 1;
                if chain.content == output.content && chain.is_error == output.is_error {
                    chain.same_result += 1;
                } else {
                    chain.same_result = 1;
                    chain.content = output.content.clone();
                    chain.is_error = output.is_error;
                }
            }
            _ => {
                self.chain = Some(Chain {
                    key: key.clone(),
                    calls: 1,
                    same_result: 1,
                    content: output.content.clone(),
                    is_error: output.is_error,
                });
            }
        }
        let chain = self.chain.as_ref()?;
        let stop = policy
            .stop_at
            .is_some_and(|limit| chain.same_result >= limit)
            || policy
                .hard_stop_at
                .is_some_and(|limit| chain.calls >= limit);
        let reminder = if stop {
            Some(format!(
                "[Agent Desk] 同じツール呼び出し ({name}) が{}回続いたため、実行を停止しました。",
                chain.calls
            ))
        } else if policy.remind_at.contains(&chain.calls) {
            let first = policy.remind_at.iter().min() == Some(&chain.calls);
            Some(if first {
                gentle_reminder()
            } else {
                detailed_reminder(name, chain.calls, &key.1)
            })
        } else {
            None
        };
        Some(Observation {
            count: chain.calls,
            reminder,
            stop,
        })
    }

    /// 1 回の応答に同じ呼び出しが大量に並んだ場合に備え、結果を待たずに上限を
    /// 超える分を判定する。`pending` はこの応答で先に実行する呼び出し。
    pub fn exceeds_hard_stop(
        &self,
        policy: &RepetitionPolicy,
        pending: &[(String, String)],
        key: &(String, String),
    ) -> bool {
        let Some(limit) = policy.hard_stop_at else {
            return false;
        };
        if policy.exclude.contains(&key.0) {
            return false;
        }
        let counted = pending
            .iter()
            .rev()
            .filter(|k| !policy.exclude.contains(&k.0));
        let mut run = 0u32;
        for earlier in counted {
            if earlier != key {
                return run + 1 > limit;
            }
            run += 1;
        }
        let carried = self
            .chain
            .as_ref()
            .filter(|c| c.key == *key)
            .map_or(0, |c| c.calls);
        carried + run + 1 > limit
    }
}

/// キーの順序だけが違う引数を同じとみなす。
pub(crate) fn canonical(value: &Value) -> String {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                Value::Object(
                    keys.into_iter()
                        .map(|k| (k.clone(), sorted(&map[k])))
                        .collect(),
                )
            }
            other => other.clone(),
        }
    }
    sorted(value).to_string()
}

fn gentle_reminder() -> String {
    "You are repeating the exact same tool call with identical arguments. Carefully analyze \
     the previous result before calling again: if the task is not complete, try a different \
     approach or different arguments instead of repeating the call."
        .to_string()
}

fn detailed_reminder(name: &str, count: u32, arguments: &str) -> String {
    let total = arguments.chars().count();
    let preview = if total > ARGUMENTS_PREVIEW_CHARS {
        let head: String = arguments.chars().take(ARGUMENTS_PREVIEW_CHARS).collect();
        format!("{head}… (+{} more chars)", total - ARGUMENTS_PREVIEW_CHARS)
    } else {
        arguments.to_string()
    };
    format!(
        "Repeated tool call detected:\n- tool: {name}\n- consecutive_calls: {count}\n- arguments: {preview}\n\
         The repeated calls are not making progress. Do not call this tool with these exact \
         arguments again. Inspect the latest result and choose a different action, different \
         arguments, or finish the task if enough evidence has been gathered."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reminds_then_stops_on_identical_results() {
        let policy = RepetitionPolicy::default();
        let mut tracker = RepetitionTracker::default();
        let seen: Vec<Observation> = (0..8)
            .map(|_| {
                tracker
                    .observe(
                        &policy,
                        "read",
                        &json!({"a": 1, "b": 2}),
                        &ToolOutput::text("x"),
                    )
                    .unwrap()
            })
            .collect();
        let reminded: Vec<u32> = seen
            .iter()
            .filter(|o| o.reminder.is_some() && !o.stop)
            .map(|o| o.count)
            .collect();
        assert_eq!(reminded, vec![3, 5]);
        assert_eq!(
            seen.iter()
                .filter(|o| o.stop)
                .map(|o| o.count)
                .collect::<Vec<_>>(),
            vec![8]
        );
    }

    #[test]
    fn changing_results_only_hit_the_hard_limit() {
        let policy = RepetitionPolicy::default();
        let mut tracker = RepetitionTracker::default();
        for i in 1..=20 {
            let seen = tracker
                .observe(
                    &policy,
                    "status",
                    &json!({}),
                    &ToolOutput::text(format!("{i}%")),
                )
                .unwrap();
            assert_eq!(seen.stop, i == 20, "call {i}");
        }
    }

    #[test]
    fn a_different_call_breaks_the_chain_and_excluded_tools_do_not() {
        let policy = RepetitionPolicy {
            exclude: vec!["wait".into()],
            ..Default::default()
        };
        let mut tracker = RepetitionTracker::default();
        let out = ToolOutput::text("x");
        tracker.observe(&policy, "read", &json!({"p": 1}), &out);
        assert!(tracker.observe(&policy, "wait", &json!({}), &out).is_none());
        assert_eq!(
            tracker
                .observe(&policy, "read", &json!({"p": 1}), &out)
                .unwrap()
                .count,
            2
        );
        assert_eq!(
            tracker
                .observe(&policy, "read", &json!({"p": 2}), &out)
                .unwrap()
                .count,
            1
        );
    }

    #[test]
    fn canonical_ignores_key_order() {
        let a: Value = serde_json::from_str(r#"{"b":1,"a":{"d":2,"c":3}}"#).unwrap();
        let b: Value = serde_json::from_str(r#"{"a":{"c":3,"d":2},"b":1}"#).unwrap();
        assert_eq!(canonical(&a), canonical(&b));
    }

    #[test]
    fn hard_limit_is_checked_before_running_a_long_batch() {
        let policy = RepetitionPolicy {
            hard_stop_at: Some(3),
            ..Default::default()
        };
        let tracker = RepetitionTracker::default();
        let key = ("read".to_string(), "{}".to_string());
        let other = ("ls".to_string(), "{}".to_string());
        assert!(!tracker.exceeds_hard_stop(&policy, &[key.clone(), key.clone()], &key));
        assert!(tracker.exceeds_hard_stop(&policy, &[key.clone(), key.clone(), key.clone()], &key));
        assert!(!tracker.exceeds_hard_stop(&policy, &[key.clone(), key.clone(), other], &key));
    }
}
