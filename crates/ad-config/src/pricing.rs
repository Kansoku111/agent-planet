//! Prices in US dollars per million tokens. For subscription routes they are the
//! equivalent API price, not a bill. The rules are the old app's
//! `responseCost` and `deepSeekRatesAt` (server/usage.js).

use std::collections::BTreeMap;
use std::sync::LazyLock;

use ad_core::Usage;
use chrono::{DateTime, Datelike, Duration, Timelike, Utc, Weekday};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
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
}

/// Rates for requests whose prompt exceeds a size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tier {
    pub input_tokens_above: u64,
    #[serde(flatten)]
    pub rates: Rates,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CostTable {
    #[serde(flatten)]
    pub base: Rates,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiers: Vec<Tier>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Pricing {
    PerToken(CostTable),
    /// DeepSeek charges by time of day; `class` is `flash` or `pro`.
    DeepSeek {
        class: String,
    },
}

impl Pricing {
    /// The price of one request. `at_ms` is when it ran (milliseconds since the
    /// epoch); `None` when a needed rate is unknown.
    pub fn cost_usd(&self, usage: &Usage, at_ms: Option<i64>) -> Option<f64> {
        let prompt = usage
            .input
            .saturating_add(usage.cache_read)
            .saturating_add(usage.cache_write);
        let rates = match self {
            // The highest tier the whole prompt exceeds prices the whole request.
            Pricing::PerToken(table) => table
                .tiers
                .iter()
                .filter(|tier| prompt > tier.input_tokens_above)
                .max_by_key(|tier| tier.input_tokens_above)
                .map_or(table.base, |tier| tier.rates),
            Pricing::DeepSeek { class } => deepseek_rates(class, at_ms)?,
        };
        let parts = [
            (usage.input, rates.input),
            (usage.output, rates.output),
            (usage.cache_read, rates.cache_read),
            (usage.cache_write, rates.cache_write),
        ];
        let mut total = 0.0;
        for (tokens, rate) in parts {
            if tokens > 0 {
                total += tokens as f64 * rate.filter(|rate| rate.is_finite() && *rate >= 0.0)?;
            }
        }
        Some(total / 1_000_000.0)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeepSeekTable {
    /// By year, inclusive `MM-DD` ranges in China's calendar.
    holidays: BTreeMap<String, Vec<[String; 2]>>,
    rates: BTreeMap<String, DeepSeekRates>,
    models: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeepSeekRates {
    off_peak: Rates,
    peak: Rates,
}

static DEEPSEEK: LazyLock<DeepSeekTable> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../data/deepseek-pricing.json"))
        .expect("the bundled DeepSeek price table is valid")
});

/// The schedule of one DeepSeek model, if it has one.
pub(crate) fn deepseek_pricing(id: &str) -> Option<Pricing> {
    DEEPSEEK.models.get(id).map(|class| Pricing::DeepSeek {
        class: class.clone(),
    })
}

fn deepseek_rates(class: &str, at_ms: Option<i64>) -> Option<Rates> {
    let rates = DEEPSEEK.rates.get(class)?;
    // An unknown time is priced at the higher rate.
    let peak = at_ms
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .is_none_or(is_deepseek_peak);
    Some(if peak { rates.peak } else { rates.off_peak })
}

/// Peak: 09:00-12:00 and 14:00-18:00 in China on working days.
fn is_deepseek_peak(at: DateTime<Utc>) -> bool {
    if matches!(at.weekday(), Weekday::Sat | Weekday::Sun) {
        return false;
    }
    let china = at + Duration::hours(8);
    let day = china.format("%m-%d").to_string();
    let holiday = DEEPSEEK
        .holidays
        .get(&china.year().to_string())
        .is_some_and(|ranges| ranges.iter().any(|[from, to]| *from <= day && day <= *to));
    !holiday && matches!(at.hour(), 1..=3 | 6..=9)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rates(input: f64, output: f64) -> Rates {
        Rates {
            input: Some(input),
            output: Some(output),
            cache_read: Some(input / 10.0),
            ..Rates::default()
        }
    }

    #[test]
    fn the_highest_exceeded_tier_prices_the_whole_request() {
        let pricing = Pricing::PerToken(CostTable {
            base: rates(1.0, 2.0),
            tiers: vec![Tier {
                input_tokens_above: 100,
                rates: rates(2.0, 4.0),
            }],
        });
        let usage = |input, cache_read, output| Usage {
            input,
            cache_read,
            output,
            ..Usage::default()
        };
        let near = |a: Option<f64>, b: f64| assert!((a.unwrap() - b).abs() < 1e-12, "{a:?} {b}");
        near(pricing.cost_usd(&usage(100, 0, 10), None), 120e-6);
        near(
            pricing.cost_usd(&usage(60, 41, 10), None),
            (120.0 + 41.0 * 0.2 + 40.0) * 1e-6,
        );
        // A cache write without a known rate leaves the cost unknown.
        let mut writes = usage(1, 0, 1);
        writes.cache_write = 5;
        assert_eq!(pricing.cost_usd(&writes, None), None);
    }

    #[test]
    fn deepseek_peak_follows_china_working_days() {
        let at = |text: &str| {
            DateTime::parse_from_rfc3339(text)
                .unwrap()
                .timestamp_millis()
        };
        let pricing = deepseek_pricing("deepseek-v4-pro").unwrap();
        let usage = Usage {
            output: 1_000_000,
            ..Usage::default()
        };
        let cost = |when: Option<i64>| pricing.cost_usd(&usage, when).unwrap();
        let (peak, off) = (3.96, 1.98);
        assert_eq!(cost(Some(at("2026-11-30T02:00:00Z"))), peak); // Monday
        assert_eq!(cost(Some(at("2026-11-30T04:00:00Z"))), off);
        assert_eq!(cost(Some(at("2026-11-28T02:00:00Z"))), off); // Saturday
        assert_eq!(cost(Some(at("2026-10-02T02:00:00Z"))), off); // holiday
        assert_eq!(cost(None), peak);
    }
}
