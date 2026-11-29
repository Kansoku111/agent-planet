//! What the Claude organization was actually billed, from the Usage & Cost Admin API (the
//! numbers on the Claude Console's Cost page), as the old server/claude-cost.js did.
//!
//! The Admin API takes an Admin API key (`sk-ant-admin…`) or a personal or service account key
//! that is not scoped to a workspace; ordinary workspace keys are refused. Costs come per UTC
//! day. Finished days rarely change, so they are kept in `claude-cost.json`, and a refresh reads
//! only the last few days once a year of history is in.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ad_config::{ApiKeyKind, CredentialFile};
use chrono::{DateTime, Utc};
use reqwest::header::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::tasks::store::write_atomic;

const FILE: &str = "claude-cost.json";
/// The official API. The key goes nowhere else (tests use a server on this machine).
pub const ANTHROPIC_API: &str = "https://api.anthropic.com";
const HISTORY_DAYS: i64 = 365;
const REFETCH_DAYS: i64 = 3;
const DAY_MS: i64 = 86_400_000;
const MAX_PAGES: usize = 20;
const TIMEOUT: Duration = Duration::from_secs(15);

/// US dollars by UTC day and by what the charge was for.
pub type CostDays = BTreeMap<String, BTreeMap<String, f64>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    /// No key.
    None,
    /// The API key cannot read costs.
    NeedsAdmin,
    Ok,
    Invalid,
    Forbidden,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Admin,
    Api,
}

/// `ClaudeCostState` in web/src/types.ts.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CostState {
    pub status: Status,
    pub source: Option<Source>,
    pub fetched_at: Option<i64>,
    pub message: Option<String>,
    pub summary: Option<Value>,
}

impl Default for CostState {
    fn default() -> Self {
        CostState {
            status: Status::None,
            source: None,
            fetched_at: None,
            message: None,
            summary: None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Cache {
    /// Of the key, so that another one (maybe another organization) drops the days.
    fingerprint: String,
    #[serde(default)]
    source: Option<Source>,
    #[serde(default)]
    fetched_at: Option<i64>,
    days: CostDays,
}

/// A request for the report that did not succeed.
#[derive(Clone, Debug)]
pub struct Refused {
    pub status: Status,
    pub http_status: Option<u16>,
    pub message: String,
}

#[derive(Default)]
struct Inner {
    cache: Option<Cache>,
    state: CostState,
}

pub struct ClaudeCost {
    file: PathBuf,
    base: String,
    client: reqwest::Client,
    credentials: Arc<CredentialFile>,
    inner: Mutex<Inner>,
    /// One fetch at a time; whoever waited for it takes its result.
    fetching: tokio::sync::Mutex<()>,
    fetches: AtomicU64,
}

fn keep_on_this_machine(base: &str) -> bool {
    base.starts_with("http://127.0.0.1:")
}

impl ClaudeCost {
    pub fn open(
        home: &Path,
        base: &str,
        credentials: Arc<CredentialFile>,
    ) -> anyhow::Result<ClaudeCost> {
        let base = base.trim_end_matches('/').to_string();
        anyhow::ensure!(
            base == ANTHROPIC_API || keep_on_this_machine(&base),
            "the Admin API key goes only to Anthropic or to a server on this machine"
        );
        let mut headers = HeaderMap::new();
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        let mut client = reqwest::Client::builder()
            .user_agent(concat!("AgentDeskPi/", env!("CARGO_PKG_VERSION")))
            .default_headers(headers)
            .timeout(TIMEOUT)
            // A redirect could take the key to another host.
            .redirect(reqwest::redirect::Policy::none());
        if keep_on_this_machine(&base) {
            client = client.no_proxy();
        }
        let file = home.join(FILE);
        let cache: Option<Cache> = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let state = match &cache {
            Some(cache) => CostState {
                status: Status::Ok,
                source: cache.source,
                fetched_at: cache.fetched_at,
                message: None,
                summary: Some(summarize(&cache.days, ad_core::now_ms())),
            },
            None => CostState::default(),
        };
        Ok(ClaudeCost {
            file,
            base,
            client: client.build()?,
            credentials,
            inner: Mutex::new(Inner { cache, state }),
            fetching: tokio::sync::Mutex::new(()),
            fetches: AtomicU64::new(0),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn state(&self) -> CostState {
        self.lock().state.clone()
    }

    /// Reads the costs. With a `max_age`, only when the last successful read is older than
    /// that and nobody else read them while this call waited; without one always (after a key
    /// changed, a read that was already running may have used the old key). True when this
    /// call read, so that the windows are told.
    pub async fn refresh(&self, max_age: Option<Duration>) -> bool {
        let seen = self.fetches.load(Ordering::SeqCst);
        let _one = self.fetching.lock().await;
        if let Some(max_age) = max_age {
            if self.fetches.load(Ordering::SeqCst) != seen {
                return false;
            }
            let max_age = i64::try_from(max_age.as_millis()).unwrap_or(i64::MAX);
            let fetched = self.lock().state.fetched_at;
            if fetched.is_some_and(|at| ad_core::now_ms().saturating_sub(at) < max_age) {
                return false;
            }
        }
        self.read_costs().await;
        self.fetches.fetch_add(1, Ordering::SeqCst);
        true
    }

    /// The Admin key, else the ordinary Claude key (which may be allowed to read costs).
    fn key(&self) -> Option<(Source, String)> {
        let read = |kind| match self.credentials.api_key(kind) {
            Ok(key) => key,
            Err(error) => {
                tracing::warn!("cannot read the Claude keys: {error}");
                None
            }
        };
        read(ApiKeyKind::AnthropicAdmin)
            .map(|key| (Source::Admin, key))
            .or_else(|| read(ApiKeyKind::Anthropic).map(|key| (Source::Api, key)))
    }

    async fn read_costs(&self) {
        let Some((source, key)) = self.key() else {
            self.forget();
            self.lock().state = CostState::default();
            return;
        };
        let fingerprint = fingerprint(&key);
        let now = ad_core::now_ms();
        let cached = self
            .lock()
            .cache
            .clone()
            .filter(|cache| cache.fingerprint == fingerprint);
        let today = now - now.rem_euclid(DAY_MS);
        let from = match cached {
            Some(_) => today - REFETCH_DAYS * DAY_MS,
            None => today - HISTORY_DAYS * DAY_MS,
        };
        let days = match self.fetch(&key, from).await {
            Ok(days) => days,
            Err(refused) => {
                // A plain API key that is refused just means an Admin key is needed.
                let denied = matches!(refused.status, Status::Invalid | Status::Forbidden)
                    || refused.http_status == Some(404);
                if source == Source::Api && denied {
                    if cached.is_none() {
                        self.forget();
                    }
                    self.lock().state = CostState {
                        status: Status::NeedsAdmin,
                        source: Some(source),
                        message: Some(refused.message),
                        ..CostState::default()
                    };
                    return;
                }
                self.lock().state = CostState {
                    status: refused.status,
                    source: Some(source),
                    fetched_at: cached.as_ref().and_then(|cache| cache.fetched_at),
                    message: Some(refused.message),
                    summary: cached.map(|cache| summarize(&cache.days, now)),
                };
                return;
            }
        };
        let mut merged = cached.map(|cache| cache.days).unwrap_or_default();
        let first = utc_day(from);
        merged.retain(|day, _| *day < first);
        merged.extend(days);
        // Keep a little over a year.
        let oldest = utc_day(now - (HISTORY_DAYS + 31) * DAY_MS);
        merged.retain(|day, _| *day >= oldest);
        let cache = Cache {
            fingerprint,
            source: Some(source),
            fetched_at: Some(now),
            days: merged,
        };
        self.write(&serde_json::to_value(&cache).unwrap_or_default());
        let mut inner = self.lock();
        inner.state = CostState {
            status: Status::Ok,
            source: Some(source),
            fetched_at: Some(now),
            message: None,
            summary: Some(summarize(&cache.days, now)),
        };
        inner.cache = Some(cache);
    }

    fn forget(&self) {
        if self.lock().cache.take().is_some() {
            self.write(&json!({}));
        }
    }

    fn write(&self, value: &Value) {
        if let Err(error) = write_atomic(&self.file, value.to_string().as_bytes()) {
            tracing::warn!("cannot save the Claude costs: {error:#}");
        }
    }

    /// The daily costs from `from` (milliseconds since the epoch) to now.
    pub async fn fetch(&self, key: &str, from: i64) -> Result<CostDays, Refused> {
        let error = |message: String| Refused {
            status: Status::Error,
            http_status: None,
            message,
        };
        let mut key =
            HeaderValue::from_str(key).map_err(|_| error("キーに使えない文字があります".into()))?;
        key.set_sensitive(true);
        let starting_at = DateTime::<Utc>::from_timestamp_millis(from)
            .unwrap_or_default()
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let mut days = CostDays::new();
        let mut page: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let mut url =
                reqwest::Url::parse(&format!("{}/v1/organizations/cost_report", self.base))
                    .map_err(|parse| error(parse.to_string()))?;
            {
                let mut query = url.query_pairs_mut();
                query
                    .append_pair("starting_at", &starting_at)
                    .append_pair("bucket_width", "1d")
                    .append_pair("limit", "31")
                    .append_pair("group_by[]", "description");
                if let Some(page) = &page {
                    query.append_pair("page", page);
                }
            }
            let response = self
                .client
                .get(url)
                .header("x-api-key", key.clone())
                .header("accept", "application/json")
                .send()
                .await
                .map_err(|failed| error(failed.without_url().to_string()))?;
            let status = response.status().as_u16();
            let success = response.status().is_success();
            let bytes = response.bytes().await.unwrap_or_default();
            let body: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            if !success {
                return Err(Refused {
                    status: match status {
                        401 => Status::Invalid,
                        403 => Status::Forbidden,
                        _ => Status::Error,
                    },
                    http_status: Some(status),
                    message: body["error"]["message"]
                        .as_str()
                        .map_or_else(|| format!("HTTP {status}"), str::to_string),
                });
            }
            if !body["data"].is_array() {
                return Err(error("Admin API の応答を読めません".into()));
            }
            add_page(&mut days, &body);
            match body["next_page"].as_str() {
                Some(next) if body["has_more"] == true && !next.is_empty() => {
                    page = Some(next.to_string());
                }
                _ => break,
            }
        }
        Ok(days)
    }
}

/// A short fingerprint of a key.
fn fingerprint(key: &str) -> String {
    Sha256::digest(key.as_bytes())
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `YYYY-MM-DD` of a time in UTC, the API's day boundary.
pub fn utc_day(at_ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(at_ms)
        .unwrap_or_default()
        .format("%Y-%m-%d")
        .to_string()
}

/// What a cost line is for: the model, else the kind of charge.
fn label(result: &Value) -> &str {
    let text = |key: &str| result[key].as_str().filter(|text| !text.is_empty());
    if let Some(model) = text("model") {
        return model;
    }
    match text("cost_type") {
        Some("web_search") => "Web 検索",
        Some("code_execution") => "コード実行",
        Some("session_usage") => "セッション",
        _ => text("description").unwrap_or("その他"),
    }
}

/// One page of the report. `amount` is a decimal string in cents.
fn add_page(days: &mut CostDays, page: &Value) {
    for bucket in page["data"].as_array().into_iter().flatten() {
        let Some(day) = bucket["starting_at"].as_str().and_then(|at| at.get(..10)) else {
            continue;
        };
        let day = days.entry(day.to_string()).or_default();
        for result in bucket["results"].as_array().into_iter().flatten() {
            let amount = &result["amount"];
            let cents = amount
                .as_str()
                .and_then(|text| text.trim().parse::<f64>().ok())
                .or_else(|| amount.as_f64())
                .filter(|cents| cents.is_finite());
            let currency = result["currency"].as_str().unwrap_or("USD");
            let Some(cents) = cents.filter(|_| currency == "USD" || currency.is_empty()) else {
                continue;
            };
            *day.entry(label(result).to_string()).or_default() += cents / 100.0;
        }
    }
}

/// `ClaudeCostSummary`: today, this month, the last 30 days and the kept year, by UTC day.
fn summarize(days: &CostDays, now: i64) -> Value {
    let today = utc_day(now);
    let month = &today[..7];
    let last30 = utc_day(now - 29 * DAY_MS);
    let (mut today_sum, mut month_sum, mut last30_sum, mut all) = (0.0, 0.0, 0.0, 0.0);
    // (this month, all) by label.
    let mut models: HashMap<&str, (f64, f64)> = HashMap::new();
    let mut months: BTreeMap<&str, f64> = BTreeMap::new();
    for (day, by_label) in days {
        let in_month = day.starts_with(month);
        for (label, amount) in by_label {
            all += amount;
            if *day == today {
                today_sum += amount;
            }
            if in_month {
                month_sum += amount;
            }
            if *day >= last30 {
                last30_sum += amount;
            }
            let model = models.entry(label).or_default();
            model.1 += amount;
            if in_month {
                model.0 += amount;
            }
            *months.entry(day.get(..7).unwrap_or(day)).or_default() += amount;
        }
    }
    let mut models: Vec<_> = models
        .into_iter()
        .filter(|(_, (_, all))| *all > 0.0)
        .collect();
    models.sort_by(|a, b| b.1.1.total_cmp(&a.1.1).then(a.0.cmp(b.0)));
    let skip = months.len().saturating_sub(12);
    json!({
        "today": today_sum,
        "month": month_sum,
        "last30": last30_sum,
        "all": all,
        "since": days.keys().next(),
        "models": models
            .into_iter()
            .map(|(label, (month, all))| json!({ "label": label, "month": month, "all": all }))
            .collect::<Vec<_>>(),
        "months": months
            .into_iter()
            .skip(skip)
            .map(|(month, amount)| json!({ "month": month, "amount": amount }))
            .collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_becomes_dollars_by_day_and_label() {
        let mut days = CostDays::new();
        add_page(
            &mut days,
            &json!({ "data": [{
                "starting_at": "2026-11-29T00:00:00Z",
                "results": [
                    { "amount": "150.5", "currency": "USD", "model": "claude-a" },
                    { "amount": "49.5", "currency": "USD", "model": "claude-a" },
                    { "amount": "10", "cost_type": "web_search" },
                    { "amount": "700", "currency": "JPY", "model": "claude-b" },
                    { "amount": "abc", "model": "claude-c" },
                    { "amount": "5" },
                ],
            }, { "results": [] }] }),
        );
        assert_eq!(days.len(), 1);
        let day = &days["2026-11-29"];
        assert_eq!(day["claude-a"], 2.0);
        assert_eq!(day["Web 検索"], 0.1);
        assert_eq!(day["その他"], 0.05);
        assert_eq!(day.len(), 3);
    }

    #[test]
    fn the_summary_counts_utc_days() {
        let now = DateTime::parse_from_rfc3339("2026-11-30T23:00:00Z")
            .unwrap()
            .timestamp_millis();
        let day = |label: &str, amount: f64| BTreeMap::from([(label.to_string(), amount)]);
        let mut days = CostDays::new();
        days.insert("2026-11-30".into(), day("a", 1.0));
        days.insert("2026-11-01".into(), day("b", 4.0));
        days.insert("2026-10-31".into(), day("a", 2.0));
        days.insert("2025-12-01".into(), day("zero", 0.0));
        let summary = summarize(&days, now);
        assert_eq!(summary["today"], 1.0);
        assert_eq!(summary["month"], 5.0);
        assert_eq!(summary["last30"], 5.0);
        assert_eq!(summary["all"], 7.0);
        assert_eq!(summary["since"], "2025-12-01");
        assert_eq!(
            summary["models"],
            json!([
                { "label": "b", "month": 4.0, "all": 4.0 },
                { "label": "a", "month": 1.0, "all": 3.0 },
            ])
        );
        assert_eq!(summary["months"][0]["month"], "2025-12");
        assert_eq!(
            summary["months"][2],
            json!({ "month": "2026-11", "amount": 5.0 })
        );
    }

    #[test]
    fn the_key_goes_only_to_anthropic_or_this_machine() {
        let home = std::env::temp_dir();
        let credentials = Arc::new(CredentialFile::new(&home));
        assert!(ClaudeCost::open(&home, "http://example.com", credentials.clone()).is_err());
        assert!(ClaudeCost::open(&home, "http://127.0.0.1:9", credentials).is_ok());
    }
}
