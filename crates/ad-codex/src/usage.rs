//! What a turn used. Codex reports the thread's running total and the last model response; a
//! reference rate's context tier belongs to each response, never to their sum. The old app's
//! codex-usage.js and shared/usage-score.js.

use std::sync::Arc;

use ad_core::Usage;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The fixed API-price equivalent of one point, not a bill or a quota estimate.
pub const USD_PER_POINT: f64 = 0.002;

/// The equivalent price in US dollars of one response of a model at a time; None when
/// unknown.
pub type Price = Arc<dyn Fn(&str, &Usage, i64) -> Option<f64> + Send + Sync>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Score {
    pub points: f64,
    pub priced: u64,
    pub unpriced: u64,
}

impl Score {
    /// Usage nobody measured: unknown, never free.
    pub const UNKNOWN: Score = Score {
        points: 0.0,
        priced: 0,
        unpriced: 1,
    };

    pub fn plus(self, other: Score) -> Score {
        Score {
            points: self.points + other.points,
            priced: self.priced + other.priced,
            unpriced: self.unpriced + other.unpriced,
        }
    }

    fn from_usd(usd: Option<f64>) -> Score {
        match usd {
            Some(usd) if usd.is_finite() && usd >= 0.0 => Score {
                points: usd / USD_PER_POINT,
                priced: 1,
                unpriced: 0,
            },
            _ => Score::UNKNOWN,
        }
    }
}

/// Token counts as Codex reports them: input includes the cached tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Counts {
    input: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
    reasoning: u64,
}

/// The largest integer JavaScript holds exactly; the old app refused anything larger.
const SAFE_INTEGER: u64 = (1 << 53) - 1;

fn counts(value: &Value) -> Option<Counts> {
    let object = value.as_object()?;
    let required = |key: &str| object.get(key).and_then(Value::as_u64);
    let optional = |key: &str| match object.get(key) {
        None | Some(Value::Null) => Some(0),
        Some(value) => value.as_u64(),
    };
    let counts = Counts {
        input: required("inputTokens")?,
        cached: required("cachedInputTokens")?,
        cache_write: optional("cacheWriteInputTokens")?,
        output: required("outputTokens")?,
        reasoning: optional("reasoningOutputTokens")?,
    };
    let all = [
        counts.input,
        counts.cached,
        counts.cache_write,
        counts.output,
        counts.reasoning,
    ];
    let valid = all.iter().all(|&n| n <= SAFE_INTEGER)
        && counts.cached + counts.cache_write <= counts.input
        && counts.reasoning <= counts.output;
    valid.then_some(counts)
}

impl Counts {
    /// `self - earlier`; None if any count went down or the result is impossible.
    fn since(self, earlier: Counts) -> Option<Counts> {
        let difference = Counts {
            input: self.input.checked_sub(earlier.input)?,
            cached: self.cached.checked_sub(earlier.cached)?,
            cache_write: self.cache_write.checked_sub(earlier.cache_write)?,
            output: self.output.checked_sub(earlier.output)?,
            reasoning: self.reasoning.checked_sub(earlier.reasoning)?,
        };
        let valid = difference.cached + difference.cache_write <= difference.input
            && difference.reasoning <= difference.output;
        valid.then_some(difference)
    }

    fn empty(self) -> bool {
        self.input == 0 && self.output == 0
    }

    /// With the cached tokens out of the input, as ad-core counts.
    fn priced(self) -> Usage {
        Usage {
            input: self.input - self.cached - self.cache_write,
            output: self.output,
            cache_read: self.cached,
            cache_write: self.cache_write,
            reasoning: self.reasoning,
        }
    }
}

/// Follows one turn's `thread/tokenUsage/updated` notifications.
pub struct Accumulator {
    baseline: Option<Counts>,
    previous: Option<Counts>,
    last_for_total: Option<Counts>,
    complete: bool,
    has_latest: bool,
    /// The newest total was rejected: it cannot be the next turn's baseline.
    pub latest_rejected: bool,
    responses: Vec<Usage>,
}

impl Accumulator {
    /// `baseline`: the thread's total before this turn (`null` for a new conversation), if
    /// `known`.
    pub fn new(baseline: &Value, known: bool) -> Self {
        let baseline = if !known {
            None
        } else if baseline.is_null() {
            Some(Counts::default())
        } else {
            counts(baseline)
        };
        Accumulator {
            baseline,
            previous: baseline,
            last_for_total: None,
            complete: baseline.is_some(),
            has_latest: false,
            latest_rejected: false,
            responses: Vec::new(),
        }
    }

    /// Takes one `tokenUsage` update; whether it is the newest trustworthy one.
    pub fn observe(&mut self, update: &Value) -> bool {
        let Some(total) = counts(&update["total"]) else {
            self.complete = false;
            self.latest_rejected = true;
            return false;
        };
        let Some(previous) = self.previous else {
            self.has_latest = true;
            self.previous = Some(total);
            self.complete = false;
            self.latest_rejected = false;
            return true;
        };
        // A monotonic total can still imply an impossible cache or reasoning delta.
        let Some(delta) = total.since(previous) else {
            self.complete = false;
            self.latest_rejected = true;
            return false;
        };
        self.has_latest = true;
        self.previous = Some(total);
        let last = counts(&update["last"]);
        if delta.empty() {
            // Repeated snapshots are common. A zero or changed last response cannot be told
            // apart safely from a corrected or zero-token response.
            let doubtful = match last {
                None => true,
                Some(last) => {
                    last.empty() || self.last_for_total.is_some_and(|earlier| earlier != last)
                }
            };
            if doubtful {
                self.complete = false;
            }
            self.last_for_total = last;
            return true;
        }
        self.latest_rejected = false;
        self.last_for_total = last;
        // After a missed notification the last response still counts as a lower bound, when
        // it fits wholly inside the unseen part of the total.
        if let Some(last) = last
            && !last.empty()
            && delta.since(last).is_some()
        {
            self.responses.push(last.priced());
        }
        if last != Some(delta) {
            self.complete = false;
        }
        true
    }

    /// How many model responses were counted: the same number as the summarized `requests`.
    pub fn responses(&self) -> u32 {
        self.responses.len() as u32
    }

    /// The turn's `usage` (`TurnUsage` in web/src/types.ts), when there is enough to say.
    pub fn summarize(&self, price: &Price, model: &str, at: i64) -> Option<(Value, Score)> {
        if !self.has_latest {
            return None;
        }
        let delta = self.previous?.since(self.baseline?)?;
        let mut score = self
            .responses
            .iter()
            .fold(Score::default(), |sum, response| {
                sum.plus(Score::from_usd(price(model, response, at)))
            });
        let exact = self.complete && !self.responses.is_empty();
        if !exact {
            score = score.plus(Score::UNKNOWN);
        }
        let usage = json!({
            "requests": self.responses.len(),
            "requestsExact": exact,
            "input": delta.input - delta.cached - delta.cache_write,
            "output": delta.output,
            "cacheRead": delta.cached,
            "cacheWrite": delta.cache_write,
            "reasoning": delta.reasoning,
            "cost": null,
            "models": [format!("codex/{model}")],
            "score": score,
        });
        Some((usage, score))
    }
}

/// The context the last response used, `{used, size}`, from a `tokenUsage`; None without a
/// last response.
pub fn context(token_usage: &Value) -> Option<Value> {
    let last = &token_usage["last"];
    last.is_object().then(|| {
        json!({
            "used": last["totalTokens"].as_u64().unwrap_or(0),
            "size": token_usage["modelContextWindow"].as_u64().unwrap_or(0),
        })
    })
}

/// A turn priced by the old app before it counted responses: totals that include it are
/// marked.
pub fn is_legacy(usage: &Value) -> bool {
    usage.get("requestsExact").is_none()
        && usage["models"].as_array().is_some_and(|models| {
            models.iter().any(|model| {
                model
                    .as_str()
                    .is_some_and(|name| name.starts_with("codex/"))
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// $1 per input token, $2 per output token, $0.5 per cached one.
    fn price() -> Price {
        Arc::new(|model, usage, _| {
            (model == "m").then_some(
                usage.input as f64 + 2.0 * usage.output as f64 + 0.5 * usage.cache_read as f64,
            )
        })
    }

    fn tokens(input: u64, cached: u64, output: u64) -> Value {
        json!({ "inputTokens": input, "cachedInputTokens": cached, "outputTokens": output, "reasoningOutputTokens": 0, "totalTokens": input + output })
    }

    fn update(total: Value, last: Value) -> Value {
        json!({ "total": total, "last": last })
    }

    #[test]
    fn each_response_is_priced_on_its_own() {
        let mut usage = Accumulator::new(&Value::Null, true);
        assert!(usage.observe(&update(tokens(10, 4, 3), tokens(10, 4, 3))));
        assert!(usage.observe(&update(tokens(30, 14, 5), tokens(20, 10, 2))));
        // The same total again changes nothing.
        assert!(usage.observe(&update(tokens(30, 14, 5), tokens(20, 10, 2))));
        let (value, score) = usage.summarize(&price(), "m", 0).unwrap();
        assert_eq!(value["requests"], 2);
        assert_eq!(value["requestsExact"], true);
        assert_eq!(value["input"], 16);
        assert_eq!(value["cacheRead"], 14);
        assert_eq!(value["output"], 5);
        assert_eq!(value["models"], json!(["codex/m"]));
        let dollars = (6.0 + 6.0 + 2.0) + (10.0 + 4.0 + 5.0);
        assert!((score.points - dollars / USD_PER_POINT).abs() < 1e-6);
        assert_eq!((score.priced, score.unpriced), (2, 0));
    }

    #[test]
    fn a_missed_update_makes_the_count_a_lower_bound() {
        let mut usage = Accumulator::new(&tokens(100, 0, 10), true);
        // One response is missing between the baseline and this one.
        assert!(usage.observe(&update(tokens(130, 0, 16), tokens(10, 0, 2))));
        let (value, score) = usage.summarize(&price(), "m", 0).unwrap();
        assert_eq!(value["requests"], 1);
        assert_eq!(value["requestsExact"], false);
        assert_eq!(value["input"], 30);
        assert_eq!((score.priced, score.unpriced), (1, 1));
    }

    #[test]
    fn totals_that_cannot_be_right_are_rejected() {
        let mut usage = Accumulator::new(&tokens(100, 50, 10), true);
        assert!(!usage.observe(&update(tokens(90, 0, 10), tokens(1, 0, 1))));
        assert!(usage.latest_rejected);
        assert!(!usage.observe(&update(tokens(110, 70, 12), tokens(10, 10, 2))));
        assert!(!usage.observe(&json!({ "total": { "inputTokens": -1 } })));
        assert!(usage.summarize(&price(), "m", 0).is_none());
        // Without a known baseline there is nothing to subtract from.
        let mut unknown = Accumulator::new(&Value::Null, false);
        assert!(unknown.observe(&update(tokens(10, 0, 1), tokens(10, 0, 1))));
        assert!(unknown.summarize(&price(), "m", 0).is_none());
    }

    #[test]
    fn an_unpriced_model_is_unknown_not_free() {
        let mut usage = Accumulator::new(&Value::Null, true);
        usage.observe(&update(tokens(10, 0, 1), tokens(10, 0, 1)));
        let (_, score) = usage.summarize(&price(), "other", 0).unwrap();
        assert_eq!((score.points, score.priced, score.unpriced), (0.0, 0, 1));
    }

    #[test]
    fn old_estimates_are_recognised() {
        assert!(is_legacy(&json!({ "models": ["codex/m"] })));
        assert!(!is_legacy(
            &json!({ "models": ["codex/m"], "requestsExact": false })
        ));
        assert!(!is_legacy(&json!({ "models": ["deepseek/x"] })));
        assert!(!is_legacy(&Value::Null));
    }
}
