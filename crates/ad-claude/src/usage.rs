//! What Claude Code's responses used, scored at the API's equivalent price (the
//! old server/claude-usage.js, usage.js `responseCost` and
//! shared/usage-score.js). Subscriptions are scored too; it is no bill.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// One score point is this many US dollars.
pub const USD_PER_POINT: f64 = 0.002;
/// Claude Code's fast mode (`speed: "fast"`) costs this much more.
const FAST_PRICE_MULTIPLIER: f64 = 2.0;

/// US dollars per million tokens, in the catalog's shape.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Rates {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
    #[serde(rename = "cacheWrite1h", skip_serializing_if = "Option::is_none")]
    pub cache_write_1h: Option<f64>,
    /// Rates for a prompt above a size; the highest exceeded one applies.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tiers: Vec<Tier>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Tier {
    pub input_tokens_above: u64,
    #[serde(flatten)]
    pub rates: Rates,
}

/// The tokens of one response. `input` excludes cache reads and writes, and
/// `cache_write` includes the writes kept for an hour.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cache_write_1h: u64,
}

/// `None` when a needed rate is unknown.
pub fn cost_usd(rates: &Rates, tokens: Tokens) -> Option<f64> {
    let prompt = tokens
        .input
        .saturating_add(tokens.cache_read)
        .saturating_add(tokens.cache_write);
    let active = rates
        .tiers
        .iter()
        .filter(|tier| prompt > tier.input_tokens_above)
        .max_by_key(|tier| tier.input_tokens_above)
        .map_or(rates, |tier| &tier.rates);
    let hour = tokens.cache_write_1h;
    let short = tokens.cache_write.checked_sub(hour)?;
    // Anthropic's one-hour cache writes cost twice the input price, unless the
    // catalog has its own rate.
    // https://platform.claude.com/docs/en/build-with-claude/prompt-caching#pricing
    let hour_rate = active
        .cache_write_1h
        .or_else(|| active.input.map(|input| input * 2.0));
    let parts = [
        (tokens.input, active.input),
        (tokens.output, active.output),
        (tokens.cache_read, active.cache_read),
        (short, active.cache_write),
        (hour, hour_rate),
    ];
    let mut total = 0.0;
    for (count, rate) in parts {
        if count > 0 {
            total += count as f64 * rate.filter(|rate| rate.is_finite() && *rate >= 0.0)?;
        }
    }
    Some(total / 1_000_000.0)
}

/// Points of priced responses, and how many could not be priced. Counts are
/// signed so that a response reported again can be replaced by its difference.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Score {
    pub points: f64,
    pub priced: i64,
    pub unpriced: i64,
}

impl Score {
    /// Missing usage is unknown, never free.
    pub const UNKNOWN: Score = Score {
        points: 0.0,
        priced: 0,
        unpriced: 1,
    };

    pub fn from_usd(usd: Option<f64>) -> Score {
        match usd.filter(|usd| usd.is_finite() && *usd >= 0.0) {
            Some(usd) => Score {
                points: usd / USD_PER_POINT,
                priced: 1,
                unpriced: 0,
            },
            None => Score::UNKNOWN,
        }
    }

    pub fn plus(self, other: Score) -> Score {
        Score {
            points: self.points + other.points,
            priced: self.priced + other.priced,
            unpriced: self.unpriced + other.unpriced,
        }
    }

    pub fn minus(self, other: Score) -> Score {
        Score {
            points: self.points - other.points,
            priced: self.priced - other.priced,
            unpriced: self.unpriced - other.unpriced,
        }
    }
}

/// Where the prices of Anthropic's models come from.
pub trait Pricer: Send + Sync {
    /// The rates of a model as Claude Code names it, if known.
    fn rates(&self, model: &str) -> Option<Rates>;

    /// A public API equivalent of the actual Antigravity model, not a bill.
    fn agy_rates(&self, _model: &str, _at_ms: i64) -> Option<Rates> {
        None
    }
}

pub(crate) fn agy_score(
    pricer: &dyn Pricer,
    model: Option<&str>,
    at_ms: i64,
    tokens: Tokens,
    aggregate: bool,
) -> Score {
    let priced = || {
        let rates = pricer.agy_rates(model?, at_ms)?;
        let prompt = tokens
            .input
            .saturating_add(tokens.cache_read)
            .saturating_add(tokens.cache_write);
        // ACP reports a turn total. Beyond a tier boundary we cannot tell which of its
        // individual requests exceeded that boundary, so do not apply a guessed tier.
        if aggregate
            && rates
                .tiers
                .iter()
                .any(|tier| prompt > tier.input_tokens_above)
        {
            return None;
        }
        cost_usd(&rates, tokens)
    };
    Score::from_usd(priced())
}

/// No prices: every response counts as unpriced.
pub struct NoPrices;

impl Pricer for NoPrices {
    fn rates(&self, _model: &str) -> Option<Rates> {
        None
    }
}

/// A scored response as the task keeps it. The rates are frozen at the first
/// scoring, so later price changes do not rewrite the past.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SavedScore {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub signature: String,
    pub score: Score,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rates: Option<Rates>,
}

pub type Scores = BTreeMap<String, SavedScore>;

/// A task's scored responses, shared with the reader of its conversation.
pub type ScoreBook = Arc<Mutex<Scores>>;

/// The sum over a task's responses.
pub fn total(scores: &Scores) -> Score {
    scores
        .values()
        .fold(Score::default(), |sum, saved| sum.plus(saved.score))
}

/// What one turn used (`TurnUsage` in web/src/types.ts).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnUsage {
    pub requests: i64,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub reasoning: i64,
    /// Claude Code's route has no per-token bill here.
    pub cost: Option<f64>,
    pub models: Vec<String>,
    pub score: Score,
}

impl TurnUsage {
    pub fn add(&mut self, other: &TurnUsage) {
        self.requests += other.requests;
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.reasoning += other.reasoning;
        for model in &other.models {
            if !self.models.contains(model) {
                self.models.push(model.clone());
            }
        }
        self.score = self.score.plus(other.score);
    }

    /// Takes out an earlier report of a response that was reported again.
    pub fn remove(&mut self, earlier: &TurnUsage) {
        self.requests -= earlier.requests;
        self.input -= earlier.input;
        self.output -= earlier.output;
        self.cache_read -= earlier.cache_read;
        self.cache_write -= earlier.cache_write;
        self.reasoning -= earlier.reasoning;
        self.score = self.score.minus(earlier.score);
    }
}

/// The usage of an assistant message, scored. `saved` is how it was scored
/// before; the same numbers keep that score.
pub fn response_usage(
    message: &Value,
    pricer: &dyn Pricer,
    saved: Option<&SavedScore>,
) -> Option<(TurnUsage, SavedScore)> {
    let raw = message.get("usage").filter(|usage| usage.is_object())?;
    let count = |pointer: &str| raw.pointer(pointer).and_then(Value::as_u64).unwrap_or(0);
    let tokens = Tokens {
        input: count("/input_tokens"),
        output: count("/output_tokens"),
        cache_read: count("/cache_read_input_tokens"),
        cache_write: count("/cache_creation_input_tokens"),
        cache_write_1h: count("/cache_creation/ephemeral_1h_input_tokens"),
    };
    let model = message["model"].as_str().filter(|model| !model.is_empty());
    let speed = &raw["speed"];
    let signature = json!([
        model,
        tokens.input,
        tokens.output,
        tokens.cache_read,
        tokens.cache_write,
        tokens.cache_write_1h,
        speed
    ])
    .to_string();
    let rates = saved
        .and_then(|saved| saved.rates.clone())
        .or_else(|| pricer.rates(model?));
    let score = match saved {
        Some(saved) if saved.signature == signature && saved.rates.is_some() => saved.score,
        _ => {
            let multiplier = if speed == "fast" {
                FAST_PRICE_MULTIPLIER
            } else {
                1.0
            };
            Score::from_usd(
                rates
                    .as_ref()
                    .and_then(|rates| cost_usd(rates, tokens))
                    .map(|usd| usd * multiplier),
            )
        }
    };
    let signed = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
    let usage = TurnUsage {
        requests: 1,
        input: signed(tokens.input),
        output: signed(tokens.output),
        cache_read: signed(tokens.cache_read),
        cache_write: signed(tokens.cache_write),
        reasoning: signed(count("/output_tokens_details/thinking_tokens")),
        cost: None,
        models: model
            .map(|model| format!("anthropic/{model}"))
            .into_iter()
            .collect(),
        score,
    };
    let saved = SavedScore {
        signature,
        score,
        rates,
    };
    Some((usage, saved))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) struct Fixed(pub Rates);

    impl Pricer for Fixed {
        fn rates(&self, model: &str) -> Option<Rates> {
            (model == "claude-x").then(|| self.0.clone())
        }
    }

    pub(crate) fn rates() -> Rates {
        Rates {
            input: Some(10.0),
            output: Some(50.0),
            cache_read: Some(1.0),
            cache_write: Some(12.5),
            ..Rates::default()
        }
    }

    #[test]
    fn tiers_and_hour_long_cache_writes_are_priced() {
        let mut table = rates();
        let tokens = Tokens {
            input: 100,
            output: 10,
            cache_read: 1000,
            cache_write: 30,
            cache_write_1h: 20,
        };
        // 10 five-minute writes at 12.5, 20 hour-long ones at twice the input price.
        let expected = (1000.0 + 500.0 + 1000.0 + 125.0 + 400.0) / 1e6;
        assert!((cost_usd(&table, tokens).unwrap() - expected).abs() < 1e-12);
        table.tiers = serde_json::from_value(json!([
            { "inputTokensAbove": 1000, "input": 20, "output": 100, "cacheRead": 2, "cacheWrite": 25, "cacheWrite1h": 30 },
            { "inputTokensAbove": 100000, "input": 90 },
        ]))
        .unwrap();
        let expected = (2000.0 + 1000.0 + 2000.0 + 250.0 + 600.0) / 1e6;
        assert!((cost_usd(&table, tokens).unwrap() - expected).abs() < 1e-12);
        // An unknown rate, or more hour-long writes than writes, is not priced.
        assert_eq!(cost_usd(&Rates::default(), tokens), None);
        let odd = Tokens {
            cache_write: 1,
            cache_write_1h: 2,
            ..tokens
        };
        assert_eq!(cost_usd(&rates(), odd), None);
    }

    #[test]
    fn a_response_keeps_its_first_price() {
        let message = json!({ "model": "claude-x", "usage": { "input_tokens": 1000, "output_tokens": 200,
            "output_tokens_details": { "thinking_tokens": 50 } } });
        let (usage, saved) = response_usage(&message, &Fixed(rates()), None).unwrap();
        assert_eq!(usage.models, ["anthropic/claude-x"]);
        assert_eq!(
            (usage.input, usage.output, usage.reasoning),
            (1000, 200, 50)
        );
        assert!((usage.score.points - 0.02 / USD_PER_POINT).abs() < 1e-9);
        // The catalog changed: the same response keeps its price, and so does a
        // longer report of it.
        let (again, _) = response_usage(&message, &NoPrices, Some(&saved)).unwrap();
        assert_eq!(again.score, usage.score);
        let mut longer = message.clone();
        longer["usage"]["output_tokens"] = 400.into();
        let (more, _) = response_usage(&longer, &NoPrices, Some(&saved)).unwrap();
        assert!((more.score.points - 0.03 / USD_PER_POINT).abs() < 1e-9);
        let mut fast = message.clone();
        fast["usage"]["speed"] = "fast".into();
        let (double, _) = response_usage(&fast, &Fixed(rates()), None).unwrap();
        assert!((double.score.points - 2.0 * usage.score.points).abs() < 1e-9);
        let (unknown, saved) = response_usage(&message, &NoPrices, None).unwrap();
        assert_eq!(unknown.score, Score::UNKNOWN);
        assert_eq!(saved.rates, None);
        assert!(response_usage(&json!({ "model": "claude-x" }), &NoPrices, None).is_none());
    }
}
