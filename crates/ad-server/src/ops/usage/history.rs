//! Running totals of model usage across every task, for 設定 → 使用量 (the old
//! server/usage-history.js).
//!
//! The old app rebuilt these sums by reading dsh's session logs. This app counts each response as
//! it arrives (the same place that fills a turn's usage line) and keeps the sums by local day and
//! `provider/model` in `usage-history.json`, so they stay after a task is deleted.
//!
//! Sums from the old app's cache (a copied `usage-history.json`) are kept apart under `imported`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use ad_config::catalog::{Billing, billing};
use ad_config::model_value::current_provider_id;
use ad_core::Usage;
use chrono::{Days, Local, NaiveDate, TimeZone as _};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::tasks::store::write_atomic;

const FILE: &str = "usage-history.json";
const VERSION: u64 = 2;
const DAILY_DAYS: u64 = 30;

/// One local day's sums by `provider/model`.
pub type DayTable = BTreeMap<String, BTreeMap<String, Totals>>;

fn is_zero(count: &u64) -> bool {
    *count == 0
}

/// `UsageTotals` in web/src/types.ts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Totals {
    pub requests: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
    /// The bill of the priced requests on per-token routes; None when there is none.
    pub cost: Option<f64>,
    /// Billed requests whose price is unknown.
    pub unpriced: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub interrupted_requests: u64,
    /// Requests without token counts.
    #[serde(skip_serializing_if = "is_zero")]
    pub usage_incomplete: u64,
}

impl Totals {
    fn add(&mut self, other: &Totals) {
        self.requests += other.requests;
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.reasoning += other.reasoning;
        if let Some(cost) = other.cost {
            *self.cost.get_or_insert(0.0) += cost;
        }
        self.unpriced += other.unpriced;
        self.interrupted_requests += other.interrupted_requests;
        self.usage_incomplete += other.usage_incomplete;
    }

    fn tokens(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }
}

/// One model response (or other request) to count.
#[derive(Clone, Debug)]
pub struct Response {
    pub provider: String,
    pub model: String,
    pub usage: Usage,
    /// Milliseconds since the epoch.
    pub at: i64,
    /// Stopped by the user before it ended.
    pub interrupted: bool,
    /// Its price on a per-token route; None when unknown or not billed per token.
    pub cost: Option<f64>,
}

/// Whether a request on this provider is billed to the user's key. Subscriptions and the user's
/// own server never add to the bill, so they are neither priced nor "unpriced" here.
fn is_billed(provider: &str) -> bool {
    billing(provider) == Billing::PerToken
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Saved {
    days: DayTable,
    imported: BTreeMap<String, DayTable>,
}

/// The file: [`Saved`] with its format version.
#[derive(Serialize)]
struct SavedRef<'a> {
    version: u64,
    days: &'a DayTable,
    imported: &'a BTreeMap<String, DayTable>,
}

pub struct History {
    file: PathBuf,
    data: Saved,
    dirty: bool,
    /// A newer format than this build knows: never overwritten.
    read_only: bool,
    /// When the sums last changed (or were read). Not the time of asking, so that two states
    /// without a change in between are equal.
    updated_at: i64,
}

impl History {
    /// Reads the saved sums. A damaged file is moved aside (the second value tells the user), and
    /// one from a newer version is left alone.
    pub fn open(home: &Path) -> (History, Option<String>) {
        let file = home.join(FILE);
        let mut history = History {
            file,
            data: Saved::default(),
            dirty: false,
            read_only: false,
            updated_at: ad_core::now_ms(),
        };
        let bytes = match std::fs::read(&history.file) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return (history, None);
            }
            Err(error) => {
                tracing::warn!("cannot read the usage history: {error}");
                history.read_only = true;
                let notice = "使用量の履歴を読めないため、この起動中の使用量は保存しません。";
                return (history, Some(notice.to_string()));
            }
        };
        let value: Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(error) => {
                let notice = history.set_aside(&error.to_string());
                return (history, Some(notice));
            }
        };
        if value["version"].as_u64().is_some_and(|v| v > VERSION) {
            history.read_only = true;
            let notice =
                "使用量の履歴が新しい形式のため、この起動中の使用量は保存しません。".to_string();
            return (history, Some(notice));
        }
        // The old app's cache, e.g. copied over by hand.
        if value["version"].as_u64() == Some(1) && value["files"].is_object() {
            history
                .data
                .imported
                .insert("旧版".into(), from_old(&value));
            history.dirty = true;
            return (history, None);
        }
        match serde_json::from_value::<Saved>(value) {
            Ok(saved) => history.data = saved,
            Err(error) => {
                let notice = history.set_aside(&error.to_string());
                return (history, Some(notice));
            }
        }
        (history, None)
    }

    fn set_aside(&mut self, error: &str) -> String {
        let aside = self
            .file
            .with_file_name(format!("{FILE}.corrupt-{}", ad_core::now_ms()));
        tracing::warn!("the usage history is damaged: {error}");
        match std::fs::rename(&self.file, &aside) {
            Ok(()) => format!(
                "使用量の履歴が壊れていたため、{} に退避して空の状態で起動しました。",
                aside.display()
            ),
            Err(error) => {
                self.read_only = true;
                format!("壊れた使用量の履歴を退避できないため、使用量は保存しません: {error}")
            }
        }
    }

    pub fn record(&mut self, response: &Response) {
        let provider = response.provider.as_str();
        let model = if provider.is_empty() || response.model.is_empty() {
            "unknown".to_string()
        } else {
            format!("{provider}/{}", response.model)
        };
        let billed = is_billed(provider) || model == "unknown";
        let usage = &response.usage;
        let reported = usage.input + usage.output + usage.cache_read + usage.cache_write > 0;
        let cost = response.cost.filter(|_| billed && reported);
        let one = Totals {
            requests: 1,
            input: usage.input,
            output: usage.output,
            cache_read: usage.cache_read,
            cache_write: usage.cache_write,
            reasoning: usage.reasoning,
            cost,
            unpriced: u64::from(billed && cost.is_none()),
            interrupted_requests: u64::from(response.interrupted),
            usage_incomplete: u64::from(!reported),
        };
        self.data
            .days
            .entry(local_day(response.at))
            .or_default()
            .entry(model)
            .or_default()
            .add(&one);
        self.touch();
    }

    fn touch(&mut self) {
        self.dirty = true;
        self.updated_at = ad_core::now_ms();
    }

    /// Writes what changed since the last save.
    pub fn save(&mut self) {
        if !self.dirty || self.read_only {
            return;
        }
        let saved = SavedRef {
            version: VERSION,
            days: &self.data.days,
            imported: &self.data.imported,
        };
        let result = serde_json::to_vec(&saved)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| write_atomic(&self.file, &bytes));
        match result {
            Ok(()) => self.dirty = false,
            // Kept in memory: the next change tries again.
            Err(error) => tracing::warn!("cannot save the usage history: {error:#}"),
        }
    }

    /// `LocalUsage` in web/src/types.ts: today, this month and all time, overall and per model
    /// and provider, plus the last 30 days for the chart.
    pub fn summary(&self, now: i64) -> Value {
        let mut summary = summarize(
            std::iter::once(&self.data.days).chain(self.data.imported.values()),
            now,
        );
        summary["updatedAt"] = self.updated_at.into();
        summary
    }
}

/// The old cache `{version:1, pricing, files:{key:{days}}}` as one day table. The same rules as
/// the old loader: subscription rows lose their equivalent price, and rows from before the
/// unpriced count get one.
fn from_old(old: &Value) -> DayTable {
    let mut days = DayTable::new();
    let Some(files) = old["files"].as_object() else {
        return days;
    };
    for entry in files.values() {
        let Some(by_day) = entry["days"].as_object() else {
            continue;
        };
        for (day, models) in by_day {
            let Some(models) = models.as_object() else {
                continue;
            };
            if NaiveDate::parse_from_str(day, "%Y-%m-%d").is_err() {
                continue;
            }
            for (name, row) in models {
                let Ok(mut totals) = serde_json::from_value::<Totals>(row.clone()) else {
                    continue;
                };
                let (provider, model) = match name.split_once('/') {
                    Some((provider, model)) => {
                        (current_provider_id(provider).to_string(), Some(model))
                    }
                    None => (name.clone(), None),
                };
                let billed = is_billed(&provider);
                if !billed {
                    totals.cost = None;
                }
                if row.get("unpriced").is_none() {
                    totals.unpriced = if billed && totals.cost.is_none() {
                        totals.requests
                    } else {
                        0
                    };
                }
                let name = match model {
                    Some(model) => format!("{provider}/{model}"),
                    None => provider,
                };
                days.entry(day.clone())
                    .or_default()
                    .entry(name)
                    .or_default()
                    .add(&totals);
            }
        }
    }
    days
}

/// `YYYY-MM-DD` of a time in this PC's time zone.
pub fn local_day(at_ms: i64) -> String {
    local_date(at_ms).format("%Y-%m-%d").to_string()
}

fn local_date(at_ms: i64) -> NaiveDate {
    Local
        .timestamp_millis_opt(at_ms)
        .earliest()
        .unwrap_or_else(Local::now)
        .date_naive()
}

#[derive(Default)]
struct Scopes {
    today: Totals,
    month: Totals,
    all: Totals,
}

impl Scopes {
    fn add(&mut self, totals: &Totals, in_month: bool, is_today: bool) {
        self.all.add(totals);
        if in_month {
            self.month.add(totals);
        }
        if is_today {
            self.today.add(totals);
        }
    }
}

#[derive(Default)]
struct Point {
    cost: f64,
    tokens: u64,
    unpriced: u64,
    incomplete: bool,
}

fn summarize<'a>(tables: impl Iterator<Item = &'a DayTable>, now: i64) -> Value {
    let today_date = local_date(now);
    let format = |date: NaiveDate| date.format("%Y-%m-%d").to_string();
    // Calendar days: a local day can be 23 or 25 hours at a daylight-saving transition.
    let recent: Vec<String> = (0..DAILY_DAYS)
        .rev()
        .filter_map(|ago| today_date.checked_sub_days(Days::new(ago)))
        .map(format)
        .collect();
    let first_daily = recent.first().cloned().unwrap_or_default();
    let today = format(today_date);
    let month = &today[..7];

    let mut overall = Scopes::default();
    let mut models: HashMap<&str, Scopes> = HashMap::new();
    let mut providers: BTreeMap<&str, Scopes> = BTreeMap::new();
    let mut daily: HashMap<&str, Point> = HashMap::new();
    let mut since: Option<&str> = None;
    for table in tables {
        for (day, by_model) in table {
            if since.is_none_or(|first| day.as_str() < first) {
                since = Some(day);
            }
            let in_month = day.starts_with(month);
            let is_today = *day == today;
            for (model, totals) in by_model {
                let provider = model.split('/').next().unwrap_or(model);
                overall.add(totals, in_month, is_today);
                models
                    .entry(model)
                    .or_default()
                    .add(totals, in_month, is_today);
                providers
                    .entry(provider)
                    .or_default()
                    .add(totals, in_month, is_today);
                if *day >= first_daily {
                    let point = daily.entry(day).or_default();
                    point.cost += totals.cost.unwrap_or(0.0);
                    point.unpriced += totals.unpriced;
                    point.tokens += totals.tokens();
                    point.incomplete |= totals.usage_incomplete > 0;
                }
            }
        }
    }

    let daily: Vec<Value> = recent
        .iter()
        .map(|day| {
            let empty = Point::default();
            let point = daily.get(day.as_str()).unwrap_or(&empty);
            let mut value = json!({
                "day": day,
                "cost": point.cost,
                "tokens": point.tokens,
                "unpriced": point.unpriced,
            });
            if point.incomplete {
                value["usageIncomplete"] = true.into();
            }
            value
        })
        .collect();
    let mut models: Vec<(&str, Scopes)> = models.into_iter().collect();
    // The biggest bill first, then the most tokens (then the name, to keep the order steady).
    models.sort_by(|(a_name, a), (b_name, b)| {
        let cost = |scopes: &Scopes| scopes.all.cost.unwrap_or(0.0);
        cost(b)
            .total_cmp(&cost(a))
            .then(b.all.tokens().cmp(&a.all.tokens()))
            .then(a_name.cmp(b_name))
    });
    let providers: serde_json::Map<String, Value> = providers
        .into_iter()
        .map(|(name, scopes)| {
            let value = json!({
                "today": scopes.today, "month": scopes.month, "all": scopes.all,
            });
            (name.to_string(), value)
        })
        .collect();
    json!({
        "today": overall.today,
        "month": overall.month,
        "all": overall.all,
        "since": since,
        "providers": providers,
        "models": models
            .into_iter()
            .map(|(model, scopes)| {
                // How the model is paid for, which decides what the usage tab shows for it
                // (a bill, a share of a plan's allowance, or nothing to pay).
                let billing = match billing(model.split('/').next().unwrap_or(model)) {
                    Billing::Subscription => "subscription",
                    Billing::PerToken => "perToken",
                    Billing::Local => "local",
                };
                json!({
                    "model": model, "billing": billing,
                    "month": scopes.month, "all": scopes.all,
                })
            })
            .collect::<Vec<_>>(),
        "daily": daily,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ad-usage-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Noon of a local day.
    fn noon(day: &str) -> i64 {
        let date = NaiveDate::parse_from_str(day, "%Y-%m-%d").unwrap();
        Local
            .from_local_datetime(&date.and_hms_opt(12, 0, 0).unwrap())
            .earliest()
            .unwrap()
            .timestamp_millis()
    }

    fn response(provider: &str, model: &str, day: &str, cost: Option<f64>) -> Response {
        Response {
            provider: provider.into(),
            model: model.into(),
            usage: Usage {
                input: 100,
                output: 10,
                cache_read: 5,
                ..Usage::default()
            },
            at: noon(day),
            interrupted: false,
            cost,
        }
    }

    #[test]
    fn sums_by_day_and_model_and_counts_only_bills() {
        let home = folder("sums");
        let (mut history, notice) = History::open(&home);
        assert_eq!(notice, None);
        history.record(&response("deepseek", "pro", "2026-11-30", Some(0.5)));
        history.record(&response("deepseek", "pro", "2026-11-01", Some(0.25)));
        history.record(&response("deepseek", "new", "2026-10-31", None));
        // A subscription's equivalent price is not a bill.
        history.record(&response("opencode-go", "kimi", "2026-11-30", Some(9.0)));
        let mut cut = response("openai", "gpt", "2026-11-30", Some(1.0));
        cut.usage = Usage::default();
        cut.interrupted = true;
        history.record(&cut);

        let summary = history.summary(noon("2026-11-30"));
        assert_eq!(summary["today"]["requests"], 3);
        assert_eq!(summary["today"]["cost"], 0.5);
        assert_eq!(summary["today"]["unpriced"], 1);
        assert_eq!(summary["today"]["interruptedRequests"], 1);
        assert_eq!(summary["today"]["usageIncomplete"], 1);
        assert_eq!(summary["month"]["cost"], 0.75);
        assert_eq!(summary["all"]["requests"], 5);
        assert_eq!(summary["all"]["unpriced"], 2);
        assert_eq!(summary["since"], "2026-10-31");
        assert_eq!(
            summary["providers"]["opencode-go"]["all"]["cost"],
            Value::Null
        );
        assert_eq!(summary["providers"]["opencode-go"]["all"]["unpriced"], 0);
        assert_eq!(summary["models"][0]["model"], "deepseek/pro");
        assert_eq!(summary["models"][0]["billing"], "perToken");
        let kimi = summary["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["model"] == "opencode-go/kimi")
            .unwrap();
        assert_eq!(kimi["billing"], "subscription");
        let daily = summary["daily"].as_array().unwrap();
        assert_eq!(daily.len(), 30);
        assert_eq!(daily[29]["day"], "2026-11-30");
        assert_eq!(daily[29]["cost"], 0.5);
        assert_eq!(daily[29]["usageIncomplete"], true);
        assert_eq!(daily[0]["day"], "2026-11-01");
        assert_eq!(daily[1].get("usageIncomplete"), None);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn saves_and_reads_back() {
        let home = folder("save");
        let (mut history, _) = History::open(&home);
        history.record(&response("deepseek", "pro", "2026-11-30", Some(0.5)));
        history.save();
        let (again, notice) = History::open(&home);
        assert_eq!(notice, None);
        assert_eq!(
            again.summary(noon("2026-11-30"))["all"],
            history.summary(noon("2026-11-30"))["all"]
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    fn old_cache() -> Value {
        json!({
            "version": 1,
            "pricing": "x",
            "files": {
                "a/1": { "days": { "2026-11-29": {
                    "deepseek-official/deepseek-v4-pro": {
                        "requests": 2, "input": 10, "output": 1, "cacheRead": 0,
                        "cacheWrite": 0, "reasoning": 0, "cost": 0.125
                    },
                    "openai-codex/gpt": {
                        "requests": 3, "input": 30, "output": 3, "cacheRead": 0,
                        "cacheWrite": 0, "reasoning": 0, "cost": 4.0
                    },
                    "anthropic/claude": {
                        "requests": 4, "input": 1, "output": 1, "cacheRead": 0,
                        "cacheWrite": 0, "reasoning": 0, "cost": null
                    }
                } } },
                "b/2": { "days": { "2026-11-29": {
                    "deepseek-official/deepseek-v4-pro": {
                        "requests": 1, "input": 5, "output": 1, "cacheRead": 0,
                        "cacheWrite": 0, "reasoning": 0, "cost": 0.375, "unpriced": 0
                    }
                } } }
            }
        })
    }

    #[test]
    fn old_sums_are_added_to_this_apps_own() {
        let home = folder("import");
        std::fs::write(home.join(FILE), old_cache().to_string()).unwrap();
        let (mut history, _) = History::open(&home);
        history.record(&response(
            "deepseek",
            "deepseek-v4-pro",
            "2026-11-29",
            Some(1.0),
        ));
        let summary = history.summary(noon("2026-11-30"));
        assert_eq!(summary["all"]["requests"], 11);
        assert_eq!(summary["all"]["cost"], 1.5);
        assert_eq!(summary["all"]["unpriced"], 4);
        assert_eq!(summary["providers"]["deepseek"]["all"]["requests"], 4);
        assert_eq!(
            summary["providers"]["openai-codex"]["all"]["cost"],
            Value::Null
        );
        history.save();
        let (again, _) = History::open(&home);
        assert_eq!(again.summary(noon("2026-11-30"))["all"], summary["all"]);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_copied_old_file_is_read() {
        let home = folder("old-file");
        std::fs::write(home.join(FILE), old_cache().to_string()).unwrap();
        let (history, notice) = History::open(&home);
        assert_eq!(notice, None);
        assert_eq!(history.summary(noon("2026-11-30"))["all"]["requests"], 10);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_damaged_file_is_set_aside_and_a_newer_one_left_alone() {
        let home = folder("damaged");
        std::fs::write(home.join(FILE), "\0\0\0").unwrap();
        let (_, notice) = History::open(&home);
        assert!(notice.unwrap().contains("退避"));
        assert!(!home.join(FILE).exists());

        let newer = r#"{"version":3,"days":{}}"#;
        std::fs::write(home.join(FILE), newer).unwrap();
        let (mut history, notice) = History::open(&home);
        assert!(notice.is_some());
        history.record(&response("deepseek", "pro", "2026-11-30", None));
        history.save();
        assert_eq!(std::fs::read_to_string(home.join(FILE)).unwrap(), newer);
        std::fs::remove_dir_all(home).unwrap();
    }
}
