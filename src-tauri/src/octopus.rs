//! Authenticated Octopus Energy customer-consumption integration (issue #212).
//!
//! Supplier intervals are stored separately from inverter history because they
//! arrive late and may be corrected. Gas values are deliberately preserved in
//! the units returned by Octopus: SMETS1 commonly reports kWh, while SMETS2 may
//! report cubic metres.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Json;
use base64::Engine;
use chrono::{DateTime, Utc};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::history::{HistoryDb, OctopusConsumptionRow, OctopusTariffPriceRow};
use crate::inverter::poll::AppState;
use crate::settings::Settings;

/// Octopus's public API (REST and the Kraken GraphQL), moved from
/// `api.octopus.energy` to the Kraken host (issue #469). The one place the
/// default lives; Saving Sessions is the exception, see `octopus_sessions`.
pub(crate) const OFFICIAL_BASE_URL: &str = "https://api.oegb-kraken.energy";
const RECENT_INITIAL_DAYS: i64 = 90;
const RECENT_REFRESH_DAYS: i64 = 7;
const MAX_FORWARD_REFETCH_DAYS: i64 = 90;
const BACKFILL_CHUNK_DAYS: i64 = 90;
const SYNC_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_OCTOPUS_PAGES: usize = 1000;

async fn history_db_blocking<T, F>(db: Arc<HistoryDb>, operation: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&HistoryDb) -> T + Send + 'static,
{
    tokio::task::spawn_blocking(move || operation(&db))
        .await
        .map_err(|error| format!("history database worker failed: {error}"))
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OctopusState {
    pub syncing: bool,
    pub last_sync_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub backfill_complete: bool,
    pub discovered_streams: usize,
    pub imported_intervals: u64,
    pub tariff_prices: usize,
    pub last_tariff_error: Option<String>,
    /// The latest sync that worked, on the monotonic clock too, for
    /// `GET /api/health`.
    #[serde(skip)]
    pub last_good_sync: Option<(DateTime<Utc>, std::time::Instant)>,
    /// When the latest finished sync failed, the fingerprint of the
    /// credentials it used ([`credentials_key`]), for `GET /api/health`: it
    /// counts only while they're still the saved ones. A sync fails when it
    /// can't read the account, the database or any meter, or when every
    /// meter's recent fetch fails; one meter or the tariff failing on its own
    /// doesn't count, since the rest still synced. Kept while the next sync
    /// runs.
    #[serde(skip)]
    pub failed_with: Option<u64>,
    /// A sync was asked for while this one ran (issue #518: a new key was
    /// saved, say). The running pass's answer is then out of date, so when
    /// it finishes another runs with the settings saved by then.
    #[serde(skip)]
    rerun_requested: bool,
}

/// A fingerprint of the saved Octopus credentials.
pub fn credentials_key(settings: &Settings) -> u64 {
    crate::health::credentials_key(&[
        settings.octopus_api_key.trim(),
        settings.octopus_account_number.trim(),
    ])
}

/// What a sync that got as far as the meters found.
struct SyncSummary {
    streams: usize,
    imported: u64,
    complete: bool,
    tariff_prices: usize,
    tariff_error: Option<String>,
    sync_error: Option<String>,
    /// Every meter's recent fetch failed: nothing new can have arrived.
    every_stream_failed: bool,
}

/// Record a sync made with credentials `key` that finished at `now` /
/// `now_mono` in `status`, returning its result.
fn finish_sync(
    status: &mut OctopusState,
    result: Result<SyncSummary, String>,
    now: DateTime<Utc>,
    now_mono: std::time::Instant,
    key: u64,
) -> Result<(), String> {
    status.syncing = false;
    match result {
        Ok(summary) => {
            status.last_sync_at = Some(now);
            status.last_error = summary.sync_error.clone();
            status.discovered_streams = summary.streams;
            status.imported_intervals = status.imported_intervals.saturating_add(summary.imported);
            status.backfill_complete = summary.complete;
            status.tariff_prices = summary.tariff_prices;
            status.last_tariff_error = summary.tariff_error;
            if summary.every_stream_failed {
                status.failed_with = Some(key);
            } else {
                status.failed_with = None;
                status.last_good_sync = Some((now, now_mono));
            }
            match summary.sync_error {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }
        Err(error) => {
            status.failed_with = Some(key);
            status.last_error = Some(error.clone());
            Err(error)
        }
    }
}

#[derive(Debug, Deserialize)]
struct AccountResponse {
    #[serde(default)]
    properties: Vec<Property>,
}

#[derive(Debug, Deserialize)]
struct Property {
    moved_in_at: Option<String>,
    moved_out_at: Option<String>,
    #[serde(default)]
    electricity_meter_points: Vec<ElectricityPoint>,
    #[serde(default)]
    gas_meter_points: Vec<GasPoint>,
}

#[derive(Debug, Deserialize)]
struct ElectricityPoint {
    mpan: String,
    #[serde(default)]
    is_export: bool,
    #[serde(default)]
    meters: Vec<Meter>,
    #[serde(default)]
    agreements: Vec<Agreement>,
}

#[derive(Debug, Deserialize)]
struct GasPoint {
    mprn: String,
    #[serde(default)]
    meters: Vec<Meter>,
    #[serde(default)]
    agreements: Vec<Agreement>,
}

#[derive(Debug, Deserialize)]
struct Meter {
    serial_number: String,
}

#[derive(Debug, Clone, Deserialize)]
struct Agreement {
    tariff_code: String,
    valid_from: String,
    valid_to: Option<String>,
}

#[derive(Debug, Clone)]
struct Stream {
    kind: String,
    meter_point: String,
    serial: String,
    earliest: i64,
    agreements: Vec<Agreement>,
}

impl Stream {
    fn key(&self) -> String {
        format!("{}:{}:{}", self.kind, self.meter_point, self.serial)
    }

    fn path(&self) -> String {
        if self.kind == "gas" {
            format!(
                "/v1/gas-meter-points/{}/meters/{}/consumption/",
                encode(&self.meter_point),
                encode(&self.serial)
            )
        } else {
            format!(
                "/v1/electricity-meter-points/{}/meters/{}/consumption/",
                encode(&self.meter_point),
                encode(&self.serial)
            )
        }
    }
}

#[derive(Debug, Deserialize)]
struct ConsumptionPage {
    next: Option<String>,
    #[serde(default)]
    results: Vec<ConsumptionResult>,
}

#[derive(Debug, Deserialize)]
struct ConsumptionResult {
    consumption: f64,
    interval_start: String,
    interval_end: String,
}

#[derive(Debug, Deserialize)]
struct PricePage {
    next: Option<String>,
    #[serde(default)]
    results: Vec<PriceResult>,
}

#[derive(Debug, Clone, Deserialize)]
struct PriceResult {
    value_inc_vat: f64,
    valid_from: Option<String>,
    valid_to: Option<String>,
    payment_method: Option<String>,
}

fn encode(value: &str) -> String {
    utf8_percent_encode(value, NON_ALPHANUMERIC).to_string()
}

/// The Octopus integration is on whenever both the account number and the API
/// key are saved. There is no separate switch: clearing the account number
/// turns it off.
pub(crate) fn configured(settings: &Settings) -> bool {
    !settings.octopus_api_key.trim().is_empty()
        && !settings.octopus_account_number.trim().is_empty()
}

fn base_url(settings: &Settings) -> String {
    let configured = settings.octopus_api_base_url.trim().trim_end_matches('/');
    if configured.is_empty() {
        OFFICIAL_BASE_URL.to_string()
    } else {
        configured.to_string()
    }
}

fn parse_timestamp(value: &str) -> Result<i64, String> {
    DateTime::parse_from_rfc3339(value)
        .map(|dt| dt.timestamp())
        .map_err(|e| format!("invalid Octopus timestamp '{value}': {e}"))
}

/// The streams to sync for this household: an electricity-only home never
/// fetches (or stores) gas.
fn streams_for(settings: &Settings, account: AccountResponse, now: i64) -> Vec<Stream> {
    let mut streams = discover_streams(account, now);
    if !settings.octopus_gas_enabled {
        streams.retain(|stream| stream.kind != "gas");
    }
    streams
}

/// Gas cost needs gas switched on and readings known to be in kWh.
fn gas_costs_calculated(settings: &Settings) -> bool {
    settings.octopus_gas_enabled && settings.octopus_gas_unit == "kwh"
}

fn discover_streams(account: AccountResponse, now: i64) -> Vec<Stream> {
    let mut streams = Vec::new();
    for property in account
        .properties
        .into_iter()
        .filter(|p| p.moved_out_at.is_none())
    {
        let property_start = property
            .moved_in_at
            .as_deref()
            .and_then(|v| parse_timestamp(v).ok())
            .unwrap_or(now - 365 * 86400);
        for point in property.electricity_meter_points {
            let earliest = point
                .agreements
                .iter()
                .filter_map(|a| parse_timestamp(&a.valid_from).ok())
                .min()
                .unwrap_or(property_start);
            let kind = if point.is_export {
                "electricity_export"
            } else {
                "electricity_import"
            };
            for meter in point.meters {
                streams.push(Stream {
                    kind: kind.to_string(),
                    meter_point: point.mpan.clone(),
                    serial: meter.serial_number,
                    earliest,
                    agreements: point.agreements.clone(),
                });
            }
        }
        for point in property.gas_meter_points {
            let earliest = point
                .agreements
                .iter()
                .filter_map(|a| parse_timestamp(&a.valid_from).ok())
                .min()
                .unwrap_or(property_start);
            for meter in point.meters {
                streams.push(Stream {
                    kind: "gas".to_string(),
                    meter_point: point.mprn.clone(),
                    serial: meter.serial_number,
                    earliest,
                    agreements: point.agreements.clone(),
                });
            }
        }
    }
    streams
}

fn auth_header(api_key: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{api_key}:"));
    format!("Basic {encoded}")
}

fn validated_next_url(
    next: Option<String>,
    allowed_prefix: &str,
) -> Result<Option<String>, String> {
    match next {
        Some(url) if url.starts_with(allowed_prefix) => Ok(Some(url)),
        Some(_) => Err("Octopus pagination URL changed API origin".to_string()),
        None => Ok(None),
    }
}

fn validated_next_page(
    next: Option<String>,
    allowed_prefix: &str,
    current_url: &str,
    pages_fetched: usize,
    seen_urls: &std::collections::HashSet<String>,
) -> Result<Option<String>, String> {
    let Some(next) = validated_next_url(next, allowed_prefix)? else {
        return Ok(None);
    };
    if pages_fetched >= MAX_OCTOPUS_PAGES {
        return Err(format!(
            "Octopus pagination exceeded the maximum of {MAX_OCTOPUS_PAGES} pages"
        ));
    }
    if next == current_url || seen_urls.contains(&next) {
        return Err("Octopus pagination contains a cycle".to_string());
    }
    Ok(Some(next))
}

fn http_get_json(url: String, api_key: String) -> Result<Value, String> {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(HTTP_TIMEOUT))
        .max_idle_connections(0)
        .build();
    let agent = ureq::Agent::new_with_config(config);
    let mut response = agent
        .get(&url)
        .header("Authorization", &auth_header(&api_key))
        .call()
        .map_err(|e| format!("Octopus request failed: {e}"))?;
    let body = response
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("failed to read Octopus response: {e}"))?;
    serde_json::from_str(&body).map_err(|e| format!("invalid Octopus response: {e}"))
}

async fn get_json(url: String, api_key: String) -> Result<Value, String> {
    tokio::task::spawn_blocking(move || http_get_json(url, api_key))
        .await
        .map_err(|e| format!("Octopus request task failed: {e}"))?
}

async fn fetch_account(settings: &Settings) -> Result<AccountResponse, String> {
    let url = format!(
        "{}/v1/accounts/{}/",
        base_url(settings),
        encode(settings.octopus_account_number.trim())
    );
    serde_json::from_value(get_json(url, settings.octopus_api_key.clone()).await?)
        .map_err(|e| format!("invalid Octopus account response: {e}"))
}

async fn fetch_window(
    settings: &Settings,
    stream: &Stream,
    start: i64,
    end: i64,
) -> Result<Vec<OctopusConsumptionRow>, String> {
    let from = DateTime::<Utc>::from_timestamp(start, 0).ok_or("invalid sync start")?;
    let to = DateTime::<Utc>::from_timestamp(end, 0).ok_or("invalid sync end")?;
    let api_base = base_url(settings);
    let allowed_page_prefix = format!("{api_base}/");
    let mut url = format!(
        "{}{}?period_from={}&period_to={}&order_by=period&page_size=1000",
        api_base,
        stream.path(),
        encode(&from.to_rfc3339()),
        encode(&to.to_rfc3339())
    );
    let mut rows = Vec::new();
    let mut pages_fetched = 0;
    let mut seen_urls = std::collections::HashSet::new();
    loop {
        if pages_fetched >= MAX_OCTOPUS_PAGES {
            return Err(format!(
                "Octopus pagination exceeded the maximum of {MAX_OCTOPUS_PAGES} pages"
            ));
        }
        if !seen_urls.insert(url.clone()) {
            return Err("Octopus pagination contains a cycle".to_string());
        }
        pages_fetched += 1;
        let page: ConsumptionPage =
            serde_json::from_value(get_json(url.clone(), settings.octopus_api_key.clone()).await?)
                .map_err(|e| format!("invalid Octopus consumption response: {e}"))?;
        for item in page.results {
            if !item.consumption.is_finite() || item.consumption < 0.0 {
                continue;
            }
            rows.push(OctopusConsumptionRow {
                meter_kind: stream.kind.clone(),
                meter_point: stream.meter_point.clone(),
                meter_serial: stream.serial.clone(),
                interval_start: parse_timestamp(&item.interval_start)?,
                interval_end: parse_timestamp(&item.interval_end)?,
                consumption: item.consumption,
            });
        }
        match validated_next_page(
            page.next,
            &allowed_page_prefix,
            &url,
            pages_fetched,
            &seen_urls,
        )? {
            Some(next) => url = next,
            None => break,
        }
    }
    Ok(rows)
}

fn tariff_product_code(tariff_code: &str) -> Result<&str, String> {
    let rest = ["E-1R-", "E-2R-", "G-1R-"]
        .iter()
        .find_map(|prefix| tariff_code.strip_prefix(prefix))
        .ok_or_else(|| format!("unsupported Octopus tariff code '{tariff_code}'"))?;
    rest.rsplit_once('-')
        .map(|(product, _region)| product)
        .filter(|product| !product.is_empty())
        .ok_or_else(|| format!("invalid Octopus tariff code '{tariff_code}'"))
}

fn hhmm_minutes(value: &str) -> Option<u16> {
    let (hour, minute) = value.split_once(':')?;
    let hour = hour.parse::<u16>().ok()?;
    let minute = minute.parse::<u16>().ok()?;
    (hour < 24 && minute < 60).then_some(hour * 60 + minute)
}

fn tariff_rate_types(tariff_code: &str) -> &'static [&'static str] {
    if tariff_code.starts_with("E-2R-") {
        &["day", "night", "standing"]
    } else {
        &["standard", "standing"]
    }
}

fn payment_priority(method: Option<&str>) -> u8 {
    match method {
        Some("DIRECT_DEBIT") => 3,
        None => 2,
        _ => 1,
    }
}

async fn fetch_tariff_prices(
    settings: &Settings,
    stream: &Stream,
    agreement: &Agreement,
    rate_type: &str,
    now: i64,
    refresh_from: Option<i64>,
) -> Result<Vec<OctopusTariffPriceRow>, String> {
    let agreement_start = parse_timestamp(&agreement.valid_from)?;
    let agreement_end = agreement
        .valid_to
        .as_deref()
        .map(parse_timestamp)
        .transpose()?;
    let request_end = agreement_end.unwrap_or(now + 86400);
    let request_start = refresh_from
        .map(|from| from.max(agreement_start))
        .unwrap_or(agreement_start);
    if request_end <= request_start {
        return Ok(Vec::new());
    }
    let product = tariff_product_code(&agreement.tariff_code)?;
    let tariff_family = if stream.kind == "gas" {
        "gas-tariffs"
    } else {
        "electricity-tariffs"
    };
    let endpoint = match rate_type {
        "standard" => "standard-unit-rates",
        "day" => "day-unit-rates",
        "night" => "night-unit-rates",
        "standing" => "standing-charges",
        _ => return Err(format!("unsupported Octopus rate type '{rate_type}'")),
    };
    let api_base = base_url(settings);
    let allowed_page_prefix = format!("{api_base}/");
    let from = DateTime::<Utc>::from_timestamp(request_start, 0)
        .ok_or("invalid tariff agreement start")?;
    let to =
        DateTime::<Utc>::from_timestamp(request_end, 0).ok_or("invalid tariff agreement end")?;
    let mut url = format!(
        "{api_base}/v1/products/{}/{}/{}/{}/?period_from={}&period_to={}&page_size=1500",
        encode(product),
        tariff_family,
        encode(&agreement.tariff_code),
        endpoint,
        encode(&from.to_rfc3339()),
        encode(&to.to_rfc3339()),
    );
    let mut all_prices: Vec<PriceResult> = Vec::new();
    let mut pages_fetched = 0;
    let mut seen_urls = std::collections::HashSet::new();
    loop {
        if pages_fetched >= MAX_OCTOPUS_PAGES {
            return Err(format!(
                "Octopus pagination exceeded the maximum of {MAX_OCTOPUS_PAGES} pages"
            ));
        }
        if !seen_urls.insert(url.clone()) {
            return Err("Octopus pagination contains a cycle".to_string());
        }
        pages_fetched += 1;
        let page: PricePage =
            serde_json::from_value(get_json(url.clone(), settings.octopus_api_key.clone()).await?)
                .map_err(|e| format!("invalid Octopus tariff response: {e}"))?;
        all_prices.extend(page.results);
        match validated_next_page(
            page.next,
            &allowed_page_prefix,
            &url,
            pages_fetched,
            &seen_urls,
        )? {
            Some(next) => url = next,
            None => break,
        }
    }

    select_tariff_rows(all_prices, agreement, stream, rate_type)
}

/// Deduplicate one or more pages of Octopus tariff prices into a single row
/// per `(valid_from, valid_to)` interval, then clamp each interval to the
/// agreement window and drop any that collapse to empty.
///
/// Pure (operates only on already-fetched prices) so the dedup,
/// payment-method priority, and agreement-clamping rules are unit-tested
/// directly without any network. Paginated results are collected in order
/// before calling this, so the "first highest-priority price wins a tied
/// interval" behaviour is preserved exactly.
fn select_tariff_rows(
    prices: Vec<PriceResult>,
    agreement: &Agreement,
    stream: &Stream,
    rate_type: &str,
) -> Result<Vec<OctopusTariffPriceRow>, String> {
    let agreement_start = parse_timestamp(&agreement.valid_from)?;
    let agreement_end = agreement
        .valid_to
        .as_deref()
        .map(parse_timestamp)
        .transpose()?;

    let mut selected: std::collections::HashMap<(i64, Option<i64>), (u8, PriceResult)> =
        std::collections::HashMap::new();
    for price in prices {
        // Agile rates can legitimately be negative; reject only non-finite
        // corruption, not a real paid-to-consume interval.
        if !price.value_inc_vat.is_finite() {
            continue;
        }
        let from = price
            .valid_from
            .as_deref()
            .map(parse_timestamp)
            .transpose()?
            .unwrap_or(agreement_start);
        let to = price.valid_to.as_deref().map(parse_timestamp).transpose()?;
        let priority = payment_priority(price.payment_method.as_deref());
        let key = (from, to);
        if selected
            .get(&key)
            .is_none_or(|(current, _)| priority > *current)
        {
            selected.insert(key, (priority, price));
        }
    }

    let mut rows = Vec::new();
    for ((price_start, price_end), (_, price)) in selected {
        let valid_from = price_start.max(agreement_start);
        let valid_to = match (price_end, agreement_end) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if valid_to.is_some_and(|end| end <= valid_from) {
            continue;
        }
        rows.push(OctopusTariffPriceRow {
            meter_kind: stream.kind.clone(),
            meter_point: stream.meter_point.clone(),
            tariff_code: agreement.tariff_code.clone(),
            valid_from,
            valid_to,
            value_inc_vat: price.value_inc_vat,
            rate_type: rate_type.to_string(),
        });
    }
    Ok(rows)
}

async fn sync_tariffs(
    settings: &Settings,
    db: Arc<HistoryDb>,
    streams: &[Stream],
    now: i64,
) -> (usize, Option<String>) {
    let mut seen = std::collections::HashSet::new();
    let mut stored = 0usize;
    let mut errors = Vec::new();
    for stream in streams {
        for agreement in &stream.agreements {
            let key = format!(
                "{}:{}:{}:{}",
                stream.kind, stream.meter_point, agreement.tariff_code, agreement.valid_from
            );
            if !seen.insert(key) {
                continue;
            }
            // Which rates to fetch can grow while going: a one-rate code whose
            // standard rates turn out to be unpublished may publish day and
            // night rates instead (Intelligent Octopus Go's newer product).
            let mut rate_types = tariff_rate_types(&agreement.tariff_code).to_vec();
            // From this index on, the types are probes: Octopus answers 404 for
            // day and night rates on tariffs that don't have them, which says
            // "none here", not "the sync failed".
            let mut probes_from = usize::MAX;
            let mut next = 0;
            while let Some(&rate_type) = rate_types.get(next) {
                next += 1;
                let meter_kind = stream.kind.clone();
                let meter_point = stream.meter_point.clone();
                let tariff_code = agreement.tariff_code.clone();
                let rate_type = rate_type.to_string();
                let lookup_rate_type = rate_type.clone();
                let already_imported = match history_db_blocking(db.clone(), move |db| {
                    db.has_octopus_tariff_prices(
                        &meter_kind,
                        &meter_point,
                        &tariff_code,
                        &lookup_rate_type,
                    )
                })
                .await
                {
                    Ok(already_imported) => already_imported,
                    Err(error) => {
                        errors.push(error);
                        continue;
                    }
                };
                let refresh_from = already_imported.then_some(now - RECENT_REFRESH_DAYS * 86400);
                match fetch_tariff_prices(
                    settings,
                    stream,
                    agreement,
                    &rate_type,
                    now,
                    refresh_from,
                )
                .await
                {
                    Ok(rows) => {
                        if rate_type == "standard"
                            && rows.is_empty()
                            && !already_imported
                            && stream.kind != "gas"
                        {
                            probes_from = rate_types.len();
                            rate_types.extend(["day", "night"]);
                        }
                        let result = history_db_blocking(db.clone(), move |db| {
                            db.upsert_octopus_tariff_prices(&rows)
                        })
                        .await;
                        match result {
                            Ok(Ok(count)) => stored += count,
                            Ok(Err(error)) | Err(error) => errors.push(error),
                        }
                    }
                    Err(error) if next > probes_from => {
                        tracing::debug!(
                            "No {rate_type} rates for {}: {error}",
                            agreement.tariff_code
                        );
                    }
                    Err(error) => errors.push(format!("{}: {error}", agreement.tariff_code)),
                }
            }
        }
    }
    let error = if errors.is_empty() {
        None
    } else {
        let total = errors.len();
        let preview = errors.into_iter().take(3).collect::<Vec<_>>().join("; ");
        Some(if total > 3 {
            format!("{preview}; and {} more tariff error(s)", total - 3)
        } else {
            preview
        })
    };
    (stored, error)
}

async fn sync_recent(
    settings: &Settings,
    db: Arc<HistoryDb>,
    stream: &Stream,
    now: i64,
) -> Result<u64, String> {
    let sync_cursor_key = format!("octopus_forward_after:{}", stream.key());
    let stream_key = stream.key();
    let backfill_cursor = history_db_blocking(db.clone(), {
        let stream_key = stream_key.clone();
        move |db| db.octopus_sync_cursor(&stream_key)
    })
    .await?;
    let days = if backfill_cursor.is_some() {
        RECENT_REFRESH_DAYS
    } else {
        RECENT_INITIAL_DAYS
    };
    let recent_start = (now - days * 86400).max(stream.earliest);
    // The seven-day refresh window is an optimisation, not a completeness
    // boundary. Resume from the latest known contiguous interval whenever a
    // long outage put the supplier data further behind it.
    let forward_cursor = history_db_blocking(db.clone(), {
        let sync_cursor_key = sync_cursor_key.clone();
        move |db| db.get_meta_value(&sync_cursor_key)
    })
    .await?
    .and_then(|value| value.parse::<i64>().ok());
    let forward_cursor = match forward_cursor {
        Some(cursor) => Some(cursor),
        None => {
            // Databases created before forward-cursor metadata have no stored
            // resume point. Seed from the latest stored interval end so the
            // forward sync fills the hole between the completed backfill and
            // the rolling refresh window; refetching from the stream's lower
            // bound instead would re-pull the whole history (and can exceed
            // the pagination cap). Legacy interior gaps are the backfill's
            // job: the backfill cursor only reports complete once it has
            // walked to the stream's lower bound.
            history_db_blocking(db.clone(), {
                let kind = stream.kind.clone();
                let meter_point = stream.meter_point.clone();
                let serial = stream.serial.clone();
                move |db| db.latest_octopus_interval_end(&kind, &meter_point, &serial)
            })
            .await?
        }
    };
    let fetch_start = bounded_forward_fetch_start(forward_cursor, recent_start, now);
    let rows = fetch_window(settings, stream, fetch_start, now).await?;
    let imported = history_db_blocking(db.clone(), move |db| {
        db.upsert_octopus_consumption(&rows, Utc::now().timestamp())
    })
    .await?? as u64;
    if backfill_cursor.is_none() {
        let stream_key = stream_key.clone();
        let stream_earliest = stream.earliest;
        history_db_blocking(db.clone(), move |db| {
            db.set_octopus_sync_cursor(&stream_key, recent_start, recent_start <= stream_earliest)
        })
        .await??;
    }

    let next_cursor = match forward_cursor {
        Some(cursor) => history_db_blocking(db.clone(), {
            let kind = stream.kind.clone();
            let meter_point = stream.meter_point.clone();
            let serial = stream.serial.clone();
            move |db| db.octopus_contiguous_interval_end(&kind, &meter_point, &serial, cursor, now)
        })
        .await?
        .unwrap_or(cursor),
        None => {
            let kind = stream.kind.clone();
            let meter_point = stream.meter_point.clone();
            let serial = stream.serial.clone();
            history_db_blocking(db.clone(), move |db| {
                db.latest_octopus_interval_end(&kind, &meter_point, &serial)
            })
            .await?
            .unwrap_or(fetch_start)
        }
    };
    history_db_blocking(db, move |db| {
        db.set_meta_value(&sync_cursor_key, &next_cursor.to_string())
    })
    .await??;
    Ok(imported)
}

fn bounded_forward_fetch_start(forward_cursor: Option<i64>, recent_start: i64, now: i64) -> i64 {
    let oldest_allowed = now - MAX_FORWARD_REFETCH_DAYS * 86400;
    forward_cursor
        .map(|cursor| cursor.min(recent_start).max(oldest_allowed))
        .unwrap_or(recent_start)
}

async fn backfill_stream(
    settings: &Settings,
    db: Arc<HistoryDb>,
    stream: &Stream,
) -> Result<(u64, bool), String> {
    let key = stream.key();
    let cursor = history_db_blocking(db.clone(), {
        let key = key.clone();
        move |db| db.octopus_sync_cursor(&key)
    })
    .await?;
    let Some((mut before, mut complete)) = cursor else {
        return Err(format!("missing sync cursor for {key}"));
    };
    let mut imported = 0u64;
    while !complete && before > stream.earliest {
        let start = (before - BACKFILL_CHUNK_DAYS * 86400).max(stream.earliest);
        let rows = fetch_window(settings, stream, start, before).await?;
        imported += history_db_blocking(db.clone(), move |db| {
            db.upsert_octopus_consumption(&rows, Utc::now().timestamp())
        })
        .await?? as u64;
        before = start;
        complete = before <= stream.earliest;
        let key_for_update = key.clone();
        history_db_blocking(db.clone(), move |db| {
            db.set_octopus_sync_cursor(&key_for_update, before, complete)
        })
        .await??;
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    Ok((imported, complete))
}

async fn sync_recent_streams(
    settings: &Settings,
    db: Arc<HistoryDb>,
    streams: &[Stream],
    now: i64,
) -> (u64, Vec<String>) {
    let mut imported = 0u64;
    let mut errors = Vec::new();
    for stream in streams {
        match sync_recent(settings, db.clone(), stream, now).await {
            Ok(count) => imported += count,
            Err(error) => errors.push(format!("{} recent sync: {error}", stream.key())),
        }
    }
    (imported, errors)
}

fn summarize_sync_errors(errors: Vec<String>) -> Option<String> {
    if errors.is_empty() {
        return None;
    }
    let total = errors.len();
    let preview = errors.into_iter().take(3).collect::<Vec<_>>().join("; ");
    Some(if total > 3 {
        format!("{preview}; and {} more sync error(s)", total - 3)
    } else {
        preview
    })
}

/// Sync, or queue another pass if a sync is already running (issue #518):
/// the running one may have read the settings before a new key was saved.
/// Settings are read after claiming the sync, so the pass that runs always
/// sees what was saved before it was asked for.
async fn run_sync(state: Arc<AppState>) -> Result<(), String> {
    {
        let mut status = state.octopus.lock().await;
        if status.syncing {
            status.rerun_requested = true;
            return Ok(());
        }
        status.syncing = true;
        status.last_error = None;
        status.rerun_requested = false;
    }
    loop {
        let settings = Settings::load_async().await;
        if !configured(&settings) {
            // Switched off meanwhile: nothing to sync, nothing to report.
            state.octopus.lock().await.syncing = false;
            return Err("Octopus integration is not fully configured".to_string());
        }
        let result = sync_once(&state, &settings).await;
        let mut status = state.octopus.lock().await;
        // Decided under the lock a rerun is queued under, so a request
        // can't land between this check and `syncing` clearing.
        if !std::mem::take(&mut status.rerun_requested) {
            return finish_sync(
                &mut status,
                result,
                Utc::now(),
                std::time::Instant::now(),
                credentials_key(&settings),
            );
        }
    }
}

/// One pass over the account's meters and tariffs with `settings`.
async fn sync_once(state: &Arc<AppState>, settings: &Settings) -> Result<SyncSummary, String> {
    let db = state
        .history
        .lock()
        .await
        .clone()
        .ok_or("history database is unavailable")?;
    let now = Utc::now().timestamp();
    let streams = streams_for(settings, fetch_account(settings).await?, now);
    if streams.is_empty() {
        return Err("Octopus account has no active electricity or gas meters".to_string());
    }
    let mut imported = 0u64;
    let mut sync_errors = Vec::new();
    // Fetch the recent window for every stream first. Users therefore see
    // import, export and gas graphs quickly even when a multi-year
    // backfill takes much longer to finish.
    let (recent_imported, recent_errors) =
        sync_recent_streams(settings, db.clone(), &streams, now).await;
    let every_stream_failed = recent_errors.len() >= streams.len();
    imported += recent_imported;
    sync_errors.extend(recent_errors);
    let (tariff_prices, tariff_error) = sync_tariffs(settings, db.clone(), &streams, now).await;
    if let Some(error) = &tariff_error {
        sync_errors.push(format!("tariff sync: {error}"));
    }
    // Energy Tariffs that follow Octopus are brought up to date from the
    // rates just downloaded. A part that can't be read as fixed windows
    // is left as it was, and nothing changes after a sync that reported a
    // tariff error; only a failure to write is reported.
    if let Err(error) = crate::octopus_tariff_follow::follow_after_clean_sync(
        db.clone(),
        now,
        tariff_error.as_deref(),
    )
    .await
    {
        sync_errors.push(format!("following Octopus tariffs: {error}"));
    }
    let mut all_complete = true;
    for stream in &streams {
        match backfill_stream(settings, db.clone(), stream).await {
            Ok((count, complete)) => {
                imported += count;
                all_complete &= complete;
            }
            Err(error) => {
                all_complete = false;
                sync_errors.push(format!("{} backfill: {error}", stream.key()));
            }
        }
    }
    Ok(SyncSummary {
        streams: streams.len(),
        imported,
        complete: all_complete,
        tariff_prices,
        tariff_error,
        sync_error: summarize_sync_errors(sync_errors),
        every_stream_failed,
    })
}

pub async fn run_octopus_loop(state: Arc<AppState>) {
    tracing::info!("Octopus consumption loop starting");
    let mut tick = tokio::time::interval(SYNC_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if configured(&Settings::load_async().await) {
            if let Err(error) = run_sync(state.clone()).await {
                tracing::warn!("Octopus sync failed: {error}");
            }
        }
    }
}

pub async fn get_status(State(state): State<Arc<AppState>>) -> (StatusCode, Json<Value>) {
    let settings = Settings::load_async().await;
    let status = state.octopus.lock().await.clone();
    let bounds = match state.history.lock().await.clone() {
        Some(db) => history_db_blocking(db, |db| db.octopus_bounds())
            .await
            .unwrap_or(None),
        None => None,
    };
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "configured": configured(&settings),
            "gas_enabled": settings.octopus_gas_enabled,
            "data": status,
            "bounds": bounds.map(|(start, end)| [start * 1000, end * 1000]),
            "gas_unit_note": "Gas values are shown in the units reported by Octopus (kWh for many SMETS1 meters; m³ may be returned for SMETS2)."
        })),
    )
}

pub async fn start_sync(State(state): State<Arc<AppState>>) -> (StatusCode, Json<Value>) {
    if !configured(&Settings::load_async().await) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "Octopus integration is not fully configured"})),
        );
    }
    // Never refused while a sync runs: `run_sync` queues another pass.
    tokio::spawn(async move {
        if let Err(error) = run_sync(state).await {
            tracing::warn!("Manual Octopus sync failed: {error}");
        }
    });
    (
        StatusCode::ACCEPTED,
        Json(json!({"ok": true, "message": "Octopus sync started"})),
    )
}

#[derive(Debug, Deserialize)]
pub struct HistoryQuery {
    range: Option<String>,
    offset: Option<i64>,
}

pub async fn get_history(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HistoryQuery>,
) -> (StatusCode, Json<Value>) {
    if !configured(&Settings::load_async().await) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "Octopus integration is not configured"})),
        );
    }
    let now = Utc::now().timestamp();
    let offset = query.offset.unwrap_or(0).max(0);
    let (span, bucket) = match query.range.as_deref().unwrap_or("30d") {
        "7d" => (7 * 86400, 1800),
        "30d" => (30 * 86400, 6 * 3600),
        "6m" => (180 * 86400, 86400),
        "1y" => (365 * 86400, 86400),
        "all" => {
            let bounds = match state.history.lock().await.clone() {
                Some(db) => history_db_blocking(db, |db| db.octopus_bounds())
                    .await
                    .unwrap_or(None),
                None => None,
            };
            let start = bounds.map(|b| b.0).unwrap_or(now - 365 * 86400);
            (now - start, 30 * 86400)
        }
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": "Invalid range. Use 7d, 30d, 6m, 1y, or all"})),
            )
        }
    };
    let end = now - offset * span;
    let start = end - span;
    let db = state.history.lock().await.clone();
    let Some(db) = db else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": "History database is unavailable"})),
        );
    };
    match tokio::task::spawn_blocking(move || db.query_octopus_consumption(start, end, bucket))
        .await
    {
        Ok(Ok(data)) => (StatusCode::OK, Json(json!({"ok": true, "data": data}))),
        Ok(Err(error)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": error})),
        ),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": error.to_string()})),
        ),
    }
}

pub async fn get_comparison(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HistoryQuery>,
) -> (StatusCode, Json<Value>) {
    if !configured(&Settings::load_async().await) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "Octopus integration is not configured"})),
        );
    }
    let now = Utc::now().timestamp();
    let offset = query.offset.unwrap_or(0).max(0);
    let bounds = match state.history.lock().await.clone() {
        Some(db) => history_db_blocking(db, |db| db.octopus_bounds())
            .await
            .unwrap_or(None),
        None => None,
    };
    let span = match query.range.as_deref().unwrap_or("30d") {
        "7d" => 7 * 86400,
        "30d" => 30 * 86400,
        "6m" => 180 * 86400,
        "1y" => 365 * 86400,
        "all" => now - bounds.map(|b| b.0).unwrap_or(now - 365 * 86400),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": "Invalid range. Use 7d, 30d, 6m, 1y, or all"})),
            )
        }
    };
    let end = now - offset * span;
    let start = end - span;
    let db = state.history.lock().await.clone();
    let Some(db) = db else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": "History database is unavailable"})),
        );
    };
    match tokio::task::spawn_blocking(move || db.query_octopus_comparison(start, end)).await {
        Ok(Ok(report)) => (StatusCode::OK, Json(json!({"ok": true, "data": report}))),
        Ok(Err(error)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": error})),
        ),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": error.to_string()})),
        ),
    }
}

pub async fn get_summary(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HistoryQuery>,
) -> (StatusCode, Json<Value>) {
    let settings = Settings::load_async().await;
    if !configured(&settings) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "Octopus integration is not configured"})),
        );
    }
    let now = Utc::now().timestamp();
    let offset = query.offset.unwrap_or(0).max(0);
    let bounds = match state.history.lock().await.clone() {
        Some(db) => history_db_blocking(db, |db| db.octopus_bounds())
            .await
            .unwrap_or(None),
        None => None,
    };
    let span = match query.range.as_deref().unwrap_or("30d") {
        "7d" => 7 * 86400,
        "30d" => 30 * 86400,
        "6m" => 180 * 86400,
        "1y" => 365 * 86400,
        "all" => now - bounds.map(|b| b.0).unwrap_or(now - 365 * 86400),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": "Invalid range. Use 7d, 30d, 6m, 1y, or all"})),
            )
        }
    };
    let end = now - offset * span;
    let start = end - span;
    let gas_is_kwh = gas_costs_calculated(&settings);
    let economy7_start = hhmm_minutes(&settings.octopus_economy7_start).unwrap_or(30);
    let economy7_end = hhmm_minutes(&settings.octopus_economy7_end).unwrap_or(450);
    let db = state.history.lock().await.clone();
    let Some(db) = db else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": "History database is unavailable"})),
        );
    };
    match tokio::task::spawn_blocking(move || {
        db.query_octopus_billing(start, end, gas_is_kwh, economy7_start, economy7_end)
    })
    .await
    {
        Ok(Ok(report)) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "data": report,
                "gas_unit": settings.octopus_gas_unit,
                "estimated": true
            })),
        ),
        Ok(Err(error)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": error})),
        ),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": error.to_string()})),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_requires_both_credentials() {
        let mut settings = Settings {
            octopus_api_key: "sk_live".into(),
            ..Settings::default()
        };
        assert!(!configured(&settings));
        settings.octopus_account_number = "A-1234".into();
        assert!(configured(&settings));
    }

    #[test]
    fn discovers_active_import_export_and_gas_streams() {
        let account: AccountResponse = serde_json::from_value(json!({
            "properties": [{
                "moved_in_at": "2024-01-01T00:00:00Z",
                "moved_out_at": null,
                "electricity_meter_points": [
                    {"mpan":"111", "is_export":false, "meters":[{"serial_number":"IMP"}], "agreements":[]},
                    {"mpan":"222", "is_export":true, "meters":[{"serial_number":"EXP"}], "agreements":[]}
                ],
                "gas_meter_points": [
                    {"mprn":"333", "meters":[{"serial_number":"GAS"}], "agreements":[]}
                ]
            }, {
                "moved_in_at": "2020-01-01T00:00:00Z",
                "moved_out_at": "2023-01-01T00:00:00Z",
                "electricity_meter_points": [{"mpan":"old", "meters":[{"serial_number":"OLD"}]}]
            }]
        })).unwrap();
        let streams = discover_streams(account, 0);
        assert_eq!(streams.len(), 3);
        assert!(streams.iter().any(|s| s.kind == "electricity_import"));
        assert!(streams.iter().any(|s| s.kind == "electricity_export"));
        assert!(streams.iter().any(|s| s.kind == "gas"));
        assert!(!streams.iter().any(|s| s.meter_point == "old"));
    }

    #[test]
    fn basic_auth_uses_key_as_username_and_blank_password() {
        assert_eq!(auth_header("abc"), "Basic YWJjOg==");
    }

    #[test]
    fn tariff_product_is_derived_from_import_export_and_gas_codes() {
        assert_eq!(
            tariff_product_code("E-1R-AGILE-24-10-01-A").unwrap(),
            "AGILE-24-10-01"
        );
        assert_eq!(
            tariff_product_code("G-1R-VAR-22-11-01-N").unwrap(),
            "VAR-22-11-01"
        );
        assert_eq!(
            tariff_product_code("E-2R-GO-VAR-22-10-14-C").unwrap(),
            "GO-VAR-22-10-14"
        );
        assert!(tariff_product_code("not-a-tariff").is_err());
    }

    #[test]
    fn economy7_tariffs_request_separate_day_and_night_feeds() {
        assert_eq!(
            tariff_rate_types("E-2R-VAR-22-11-01-H"),
            &["day", "night", "standing"]
        );
        assert_eq!(
            tariff_rate_types("E-1R-AGILE-24-10-01-H"),
            &["standard", "standing"]
        );
    }

    #[test]
    fn parses_economy7_clock_times() {
        assert_eq!(hhmm_minutes("00:30"), Some(30));
        assert_eq!(hhmm_minutes("07:30"), Some(450));
        assert_eq!(hhmm_minutes("24:00"), None);
        assert_eq!(hhmm_minutes("bad"), None);
    }

    #[test]
    fn direct_debit_price_has_priority_over_other_payment_methods() {
        assert!(payment_priority(Some("DIRECT_DEBIT")) > payment_priority(None));
        assert!(payment_priority(None) > payment_priority(Some("NON_DIRECT_DEBIT")));
        assert_eq!(
            payment_priority(Some("NON_DIRECT_DEBIT")),
            payment_priority(Some("PREPAYMENT"))
        );
    }

    #[tokio::test]
    async fn comparison_endpoint_returns_report_when_configured() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let settings = Settings {
                octopus_api_key: "sk_test".to_string(),
                octopus_account_number: "A-TEST".to_string(),
                ..Settings::default()
            };
            settings.save().unwrap();
            let state = Arc::new(AppState::new());
            let path = std::env::temp_dir().join(format!(
                "givenergy-octopus-comparison-{}.db",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&path);
            let db = Arc::new(HistoryDb::open(&path).unwrap());
            *state.history.lock().await = Some(db);

            let (status, body) = get_comparison(
                State(state),
                Query(HistoryQuery {
                    range: Some("7d".to_string()),
                    offset: None,
                }),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["ok"], true);
            assert!(matches!(
                body["data"]["days"].as_array().unwrap().len(),
                7 | 8
            ));
            assert_eq!(body["data"]["import_stream_available"], false);
        })
        .await;
    }

    #[test]
    fn pagination_rejects_a_different_origin_before_reusing_credentials() {
        assert!(validated_next_url(
            Some("https://evil.example/steal".to_string()),
            "https://api.oegb-kraken.energy/"
        )
        .is_err());
        assert_eq!(
            validated_next_url(
                Some("https://api.oegb-kraken.energy/v1/next".to_string()),
                "https://api.oegb-kraken.energy/"
            )
            .unwrap(),
            Some("https://api.oegb-kraken.energy/v1/next".to_string())
        );
    }

    #[test]
    fn pagination_rejects_cycles_and_unbounded_page_chains() {
        let prefix = "https://api.oegb-kraken.energy/";
        let first = "https://api.oegb-kraken.energy/v1/page=1";
        let mut seen = std::collections::HashSet::from([first.to_string()]);

        let cycle =
            validated_next_page(Some(first.to_string()), prefix, first, 1, &seen).unwrap_err();
        assert!(cycle.contains("cycle"), "got: {cycle}");

        let last_allowed = "https://api.oegb-kraken.energy/v1/page=1000";
        seen.insert(last_allowed.to_string());
        let too_many = validated_next_page(
            Some("https://api.oegb-kraken.energy/v1/page=1001".to_string()),
            prefix,
            last_allowed,
            MAX_OCTOPUS_PAGES,
            &seen,
        )
        .unwrap_err();
        assert!(too_many.contains("maximum"), "got: {too_many}");
    }

    #[test]
    fn forward_refetch_is_bounded_to_the_last_ninety_days() {
        let now = 1_800_000_000;
        let recent_start = now - RECENT_REFRESH_DAYS * 86400;
        assert_eq!(
            bounded_forward_fetch_start(Some(now - 365 * 86400), recent_start, now),
            now - MAX_FORWARD_REFETCH_DAYS * 86400
        );
        assert_eq!(
            bounded_forward_fetch_start(Some(now - 2 * 86400), recent_start, now),
            now - 7 * 86400
        );
        assert_eq!(
            bounded_forward_fetch_start(None, recent_start, now),
            recent_start
        );
    }

    #[test]
    fn parses_dst_offset_timestamps_as_absolute_instants() {
        assert_eq!(
            parse_timestamp("2024-03-31T02:00:00+01:00").unwrap(),
            parse_timestamp("2024-03-31T01:00:00Z").unwrap()
        );
    }

    // ================================================================
    // Pure helpers: encode / base_url / Stream paths
    // ================================================================

    #[test]
    fn test_encode_escapes_non_alphanumeric() {
        // Alphanumerics pass through untouched.
        assert_eq!(encode("ABC123"), "ABC123");
        // Everything else is percent-encoded by the NON_ALPHANUMERIC set.
        assert_eq!(encode("a/b c"), "a%2Fb%20c");
        assert_eq!(encode("-"), "%2D");
    }

    #[test]
    fn test_base_url_falls_back_and_trims() {
        fn settings(url: &str) -> Settings {
            Settings {
                octopus_api_base_url: url.to_string(),
                ..Default::default()
            }
        }
        // Empty or whitespace-only → the official host.
        assert_eq!(
            base_url(&settings("")),
            "https://api.oegb-kraken.energy",
            "the default is the Kraken host (issue #469)"
        );
        assert_eq!(base_url(&settings("   \t ")), OFFICIAL_BASE_URL);
        // A custom host is kept verbatim ...
        assert_eq!(
            base_url(&settings("https://proxy.example")),
            "https://proxy.example"
        );
        // ... with only a *trailing* slash trimmed (internal path kept).
        assert_eq!(
            base_url(&settings("https://proxy.example/v1/")),
            "https://proxy.example/v1"
        );
    }

    #[test]
    fn test_stream_key_and_path_branch_gas_vs_electricity() {
        let elec = Stream {
            kind: "electricity_import".to_string(),
            meter_point: "MPAN/1".to_string(),
            serial: "S 100".to_string(),
            earliest: 0,
            agreements: vec![],
        };
        // key is a stable kind:meter:serial tuple.
        assert_eq!(elec.key(), "electricity_import:MPAN/1:S 100");
        // Electricity streams route to the electricity-meter endpoint ...
        assert!(elec.path().starts_with("/v1/electricity-meter-points/"));
        // ... and both meter point + serial are URL-encoded into the path.
        assert!(elec.path().contains("MPAN%2F1"));
        assert!(elec.path().contains("S%20100"));

        let gas = Stream {
            kind: "gas".to_string(),
            meter_point: "333".to_string(),
            serial: "G1".to_string(),
            earliest: 0,
            agreements: vec![],
        };
        // Gas streams route to the gas-meter endpoint instead.
        assert!(gas.path().starts_with("/v1/gas-meter-points/"));
        assert_eq!(gas.key(), "gas:333:G1");
    }

    // ================================================================
    // validated_next_url / parse_timestamp / hhmm_minutes edge cases
    // ================================================================

    #[test]
    fn test_validated_next_url_none_is_ok_none() {
        // No `next` link → pagination finished, not an error.
        assert_eq!(
            validated_next_url(None, "https://api.oegb-kraken.energy/").unwrap(),
            None
        );
    }

    #[test]
    fn test_parse_timestamp_rejects_malformed() {
        let err = parse_timestamp("not-a-timestamp").unwrap_err();
        assert!(err.contains("invalid Octopus timestamp"));
        assert!(err.contains("not-a-timestamp"));
    }

    #[test]
    fn test_hhmm_minutes_full_day_boundaries() {
        assert_eq!(hhmm_minutes("00:00"), Some(0));
        assert_eq!(hhmm_minutes("23:59"), Some(23 * 60 + 59));
        // Out-of-range components are rejected.
        assert_eq!(hhmm_minutes("12:60"), None); // minute overflow
        assert_eq!(hhmm_minutes("24:00"), None); // hour overflow
                                                 // Malformed strings.
        assert_eq!(hhmm_minutes("5"), None); // no colon
        assert_eq!(hhmm_minutes(":5"), None); // missing hour
    }

    // ================================================================
    // Endpoint response shapes when Octopus is not configured
    // ================================================================

    #[tokio::test]
    async fn test_endpoints_report_not_configured_when_disabled() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            // Default settings → Octopus integration not configured.
            let state = Arc::new(AppState::new());

            // get_status always returns 200, but reports configured=false.
            let (status, body) = get_status(State(state.clone())).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["ok"], true);
            assert_eq!(body["configured"], false);

            // get_history / get_summary both short-circuit to 404.
            let (hist_status, _) = get_history(
                State(state.clone()),
                Query(HistoryQuery {
                    range: None,
                    offset: None,
                }),
            )
            .await;
            assert_eq!(hist_status, StatusCode::NOT_FOUND);

            let (sum_status, _) = get_summary(
                State(state),
                Query(HistoryQuery {
                    range: None,
                    offset: None,
                }),
            )
            .await;
            assert_eq!(sum_status, StatusCode::NOT_FOUND);
        })
        .await;
    }

    // ================================================================
    // select_tariff_rows — dedup / payment priority / agreement clamping
    // ================================================================

    fn price(value: f64, from: &str, to: Option<&str>, method: Option<&str>) -> PriceResult {
        PriceResult {
            value_inc_vat: value,
            valid_from: Some(from.to_string()),
            valid_to: to.map(|s| s.to_string()),
            payment_method: method.map(|s| s.to_string()),
        }
    }

    fn agreement(from: &str, to: Option<&str>, code: &str) -> Agreement {
        Agreement {
            tariff_code: code.to_string(),
            valid_from: from.to_string(),
            valid_to: to.map(|s| s.to_string()),
        }
    }

    fn stream_of(kind: &str) -> Stream {
        Stream {
            kind: kind.to_string(),
            meter_point: "MPAN".to_string(),
            serial: "S1".to_string(),
            earliest: 0,
            agreements: vec![],
        }
    }

    const AGR_FROM: &str = "2024-01-01T00:00:00Z";
    const OPEN_AGR: &str = "E-1R-AGILE-24-10-01-A";

    #[test]
    fn tariff_price_with_null_valid_from_starts_at_agreement_boundary() {
        let page: PricePage = serde_json::from_value(json!({
            "count": 1,
            "next": null,
            "previous": null,
            "results": [{
                "value_inc_vat": 15.0255,
                "valid_from": null,
                "valid_to": "2026-03-31T23:00:00Z",
                "payment_method": null
            }]
        }))
        .expect("Octopus open-start tariff response should deserialize");

        let rows = select_tariff_rows(
            page.results,
            &agreement("2025-01-01T00:00:00Z", None, "E-1R-FIX-12M-20-02-12-A"),
            &stream_of("electricity_import"),
            "standard",
        )
        .unwrap();

        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].valid_from,
            parse_timestamp("2025-01-01T00:00:00Z").unwrap()
        );
    }

    #[test]
    fn select_tariff_rows_prefers_direct_debit_on_a_tied_interval() {
        // Two prices for the same interval: DIRECT_DEBIT must win over a
        // cheaper-to-Octopus non-direct-debit method (priority 3 > 1).
        let rows = select_tariff_rows(
            vec![
                price(
                    20.0,
                    AGR_FROM,
                    Some("2024-01-01T01:00:00Z"),
                    Some("NON_DIRECT_DEBIT"),
                ),
                price(
                    15.0,
                    AGR_FROM,
                    Some("2024-01-01T01:00:00Z"),
                    Some("DIRECT_DEBIT"),
                ),
            ],
            &agreement(AGR_FROM, None, OPEN_AGR),
            &stream_of("electricity_import"),
            "standard",
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].value_inc_vat, 15.0);
    }

    #[test]
    fn select_tariff_rows_none_payment_beats_named_non_direct_debit() {
        // Unspecified payment method (priority 2) outranks a named non-DD one (1).
        let rows = select_tariff_rows(
            vec![
                price(20.0, AGR_FROM, Some("2024-01-01T01:00:00Z"), Some("OTHER")),
                price(12.0, AGR_FROM, Some("2024-01-01T01:00:00Z"), None),
            ],
            &agreement(AGR_FROM, None, OPEN_AGR),
            &stream_of("electricity_import"),
            "standard",
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].value_inc_vat, 12.0);
    }

    #[test]
    fn select_tariff_rows_rejects_non_finite_but_keeps_negative_agile() {
        // NaN/inf is corruption → dropped; a real negative Agile rate survives.
        let rows = select_tariff_rows(
            vec![
                price(f64::NAN, AGR_FROM, Some("2024-01-01T01:00:00Z"), None),
                price(-5.0, AGR_FROM, Some("2024-01-01T01:00:00Z"), None),
            ],
            &agreement(AGR_FROM, None, OPEN_AGR),
            &stream_of("electricity_import"),
            "standard",
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].value_inc_vat, -5.0);
    }

    #[test]
    fn select_tariff_rows_clamps_to_the_agreement_window() {
        // Price interval 00:00–03:00, agreement 00:30–02:00 → clamped.
        let rows = select_tariff_rows(
            vec![price(
                10.0,
                "2024-01-01T00:00:00Z",
                Some("2024-01-01T03:00:00Z"),
                None,
            )],
            &agreement(
                "2024-01-01T00:30:00Z",
                Some("2024-01-01T02:00:00Z"),
                OPEN_AGR,
            ),
            &stream_of("electricity_import"),
            "standard",
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        let from = chrono::DateTime::parse_from_rfc3339("2024-01-01T00:30:00Z")
            .unwrap()
            .timestamp();
        let to = chrono::DateTime::parse_from_rfc3339("2024-01-01T02:00:00Z")
            .unwrap()
            .timestamp();
        assert_eq!(rows[0].valid_from, from);
        assert_eq!(rows[0].valid_to, Some(to));
    }

    #[test]
    fn select_tariff_rows_drops_intervals_entirely_before_the_agreement() {
        // Price 00:00–01:00, agreement starts the next day → collapses to
        // valid_to <= valid_from and is dropped.
        let rows = select_tariff_rows(
            vec![price(
                10.0,
                "2024-01-01T00:00:00Z",
                Some("2024-01-01T01:00:00Z"),
                None,
            )],
            &agreement("2024-01-02T00:00:00Z", None, OPEN_AGR),
            &stream_of("electricity_import"),
            "standard",
        )
        .unwrap();
        assert!(rows.is_empty());
    }

    #[test]
    fn select_tariff_rows_keeps_distinct_intervals_and_tags_metadata() {
        let rows = select_tariff_rows(
            vec![
                price(10.0, AGR_FROM, Some("2024-01-01T01:00:00Z"), None),
                price(
                    12.0,
                    "2024-01-01T01:00:00Z",
                    Some("2024-01-01T02:00:00Z"),
                    None,
                ),
            ],
            &agreement(AGR_FROM, None, OPEN_AGR),
            &stream_of("gas"),
            "standing",
        )
        .unwrap();
        assert_eq!(rows.len(), 2);
        // Metadata comes from the stream / agreement / rate_type, not the price.
        assert_eq!(rows[0].meter_kind, "gas");
        assert_eq!(rows[0].meter_point, "MPAN");
        assert_eq!(rows[0].tariff_code, OPEN_AGR);
        assert_eq!(rows[0].rate_type, "standing");
    }

    #[test]
    fn select_tariff_rows_empty_input_is_empty_output() {
        assert!(select_tariff_rows(
            vec![],
            &agreement(AGR_FROM, None, OPEN_AGR),
            &stream_of("electricity_import"),
            "standard",
        )
        .unwrap()
        .is_empty());
    }

    // ================================================================
    // HTTP-layer tests — a mock Octopus API served by axum on an
    // ephemeral port. No new dependency: axum is already the app's
    // embedded HTTP server. The octopus fetch/sync helpers are pointed
    // at it via `Settings::octopus_api_base_url`, so ureq's real HTTP
    // GET exercises the full fetch → parse → store pipeline.
    // ================================================================

    use crate::settings::Settings;
    use axum::{extract::Request, http::StatusCode, Router};
    use std::sync::Arc;

    /// A throwaway HTTP server speaking just enough of the Octopus REST
    /// API to exercise the fetch/sync paths. Each `(needle, body)` entry
    /// returns `body` (raw JSON) for any request whose path contains
    /// `needle`; the first match wins, and anything unmatched answers 404
    /// (which ureq surfaces as an error). Bound to `127.0.0.1:0` so tests
    /// never collide, and torn down via graceful shutdown on drop.
    struct MockOctopus {
        base_url: String,
        requests: Arc<std::sync::Mutex<Vec<String>>>,
        _shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl MockOctopus {
        async fn spawn(routes: Vec<(&'static str, String)>) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind ephemeral port");
            let addr = listener.local_addr().expect("local addr");
            let routes = Arc::new(routes);
            let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen_requests = requests.clone();
            let app = Router::new().fallback(move |req: Request| {
                let routes = routes.clone();
                let seen_requests = seen_requests.clone();
                async move {
                    let uri = req.uri().to_string();
                    seen_requests.lock().unwrap().push(uri.clone());
                    let path = req.uri().path();
                    for (needle, body) in routes.iter() {
                        if path.contains(needle) {
                            return (StatusCode::OK, body.clone());
                        }
                    }
                    (StatusCode::NOT_FOUND, "no mock route".to_string())
                }
            });
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = shutdown_rx.await;
                    })
                    .await;
            });
            Self {
                base_url: format!("http://{addr}"),
                requests,
                _shutdown: Some(shutdown_tx),
            }
        }

        fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for MockOctopus {
        fn drop(&mut self) {
            if let Some(tx) = self._shutdown.take() {
                let _ = tx.send(());
            }
        }
    }

    fn account_with_gas() -> AccountResponse {
        serde_json::from_value(json!({
            "properties": [{
                "moved_in_at": "2024-01-01T00:00:00Z",
                "moved_out_at": null,
                "electricity_meter_points": [
                    {"mpan":"111", "is_export":false, "meters":[{"serial_number":"IMP"}], "agreements":[]}
                ],
                "gas_meter_points": [
                    {"mprn":"333", "meters":[{"serial_number":"GAS"}], "agreements":[]}
                ]
            }]
        }))
        .unwrap()
    }

    #[test]
    fn an_electricity_only_household_never_syncs_gas() {
        let mut settings = octopus_settings("http://example.invalid");
        assert!(settings.octopus_gas_enabled, "on by default");
        let with_gas = streams_for(&settings, account_with_gas(), 1_700_000_000);
        assert!(with_gas.iter().any(|s| s.kind == "gas"));

        settings.octopus_gas_enabled = false;
        let without = streams_for(&settings, account_with_gas(), 1_700_000_000);
        assert!(without.iter().all(|s| s.kind != "gas"));
        assert!(
            without.iter().any(|s| s.kind == "electricity_import"),
            "electricity must be unaffected"
        );
    }

    #[test]
    fn gas_cost_is_only_calculated_when_gas_is_on_and_in_kwh() {
        let mut settings = octopus_settings("http://example.invalid");
        settings.octopus_gas_unit = "kwh".to_string();
        assert!(gas_costs_calculated(&settings));
        settings.octopus_gas_enabled = false;
        assert!(!gas_costs_calculated(&settings), "no gas, no gas cost");
        settings.octopus_gas_enabled = true;
        settings.octopus_gas_unit = "m3".to_string();
        assert!(!gas_costs_calculated(&settings));
        settings.octopus_gas_unit = "unknown".to_string();
        assert!(!gas_costs_calculated(&settings));
    }

    #[tokio::test]
    async fn status_reports_whether_gas_is_shown() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let (_, body) = get_status(State(state.clone())).await;
            assert_eq!(body["gas_enabled"], true);

            Settings::update(|s| s.octopus_gas_enabled = false).unwrap();
            let (_, body) = get_status(State(state)).await;
            assert_eq!(body["gas_enabled"], false);
        })
        .await;
    }

    #[test]
    fn saved_credentials_are_all_it_takes_to_be_configured() {
        // No separate opt-in: the key and account number alone switch the
        // integration on, and clearing either (or leaving it blank) turns it off.
        assert!(configured(&octopus_settings("http://example.invalid")));
        for blank in ["", "   "] {
            let mut missing_key = octopus_settings("http://example.invalid");
            missing_key.octopus_api_key = blank.to_string();
            assert!(!configured(&missing_key));

            let mut missing_account = octopus_settings("http://example.invalid");
            missing_account.octopus_account_number = blank.to_string();
            assert!(!configured(&missing_account));
        }
    }

    fn octopus_settings(base_url: &str) -> Settings {
        Settings {
            octopus_api_key: "sk_live_test".to_string(),
            octopus_account_number: "A-TEST1".to_string(),
            octopus_api_base_url: base_url.to_string(),
            ..Default::default()
        }
    }

    fn open_temp_history() -> Arc<crate::history::HistoryDb> {
        let path = crate::test_util::make_unique_test_dir("octopus").join("history.db");
        Arc::new(crate::history::HistoryDb::open(&path).unwrap())
    }

    fn electricity_stream(agreements: Vec<Agreement>) -> Stream {
        Stream {
            kind: "electricity_import".to_string(),
            meter_point: "1200000012345".to_string(),
            serial: "11A1234567".to_string(),
            earliest: 0,
            agreements,
        }
    }

    #[tokio::test]
    async fn fetch_account_parses_properties_from_mock_api() {
        let body = r#"{
            "properties": [{
                "electricity_meter_points": [{
                    "mpan": "1200000012345",
                    "meters": [{"serial_number": "11A1234567"}],
                    "agreements": [{
                        "tariff_code": "E-1R-AGILE-24-10-01-A",
                        "valid_from": "2024-01-01T00:00:00Z"
                    }]
                }]
            }]
        }"#
        .to_string();
        let mock = MockOctopus::spawn(vec![("accounts", body)]).await;
        let settings = octopus_settings(&mock.base_url);

        let account = fetch_account(&settings).await.unwrap();
        assert_eq!(account.properties.len(), 1);
        let ep = &account.properties[0].electricity_meter_points[0];
        assert_eq!(ep.mpan, "1200000012345");
        assert_eq!(ep.meters[0].serial_number, "11A1234567");
        assert_eq!(ep.agreements[0].tariff_code, "E-1R-AGILE-24-10-01-A");
    }

    #[tokio::test]
    async fn fetch_account_errors_when_route_unmatched() {
        // No routes registered → the account path is unmatched → 404 → ureq
        // surfaces it as an error rather than a response body.
        let mock = MockOctopus::spawn(vec![]).await;
        let settings = octopus_settings(&mock.base_url);
        let err = fetch_account(&settings).await.unwrap_err();
        assert!(err.contains("Octopus request failed"), "got: {err}");
    }

    #[tokio::test]
    async fn sync_tariffs_fetches_and_stores_tariff_prices() {
        // E-1R tariff → rate types [standard, standing]; mock answers each
        // rate-type path with a single price row.
        let standard = r#"{"results":[
            {"value_inc_vat":15.5,"valid_from":"2024-01-01T00:00:00Z","valid_to":"2024-01-01T00:30:00Z","payment_method":"DIRECT_DEBIT"}
        ],"next":null}"#
        .to_string();
        let standing = r#"{"results":[
            {"value_inc_vat":54.86,"valid_from":"2024-01-01T00:00:00Z","valid_to":null,"payment_method":"DIRECT_DEBIT"}
        ],"next":null}"#
        .to_string();
        let mock = MockOctopus::spawn(vec![
            ("standard-unit-rates", standard),
            ("standing-charges", standing),
        ])
        .await;
        let settings = octopus_settings(&mock.base_url);
        let db = open_temp_history();
        let stream = electricity_stream(vec![Agreement {
            tariff_code: "E-1R-AGILE-24-10-01-A".to_string(),
            valid_from: "2024-01-01T00:00:00Z".to_string(),
            valid_to: None,
        }]);

        let now = 1_704_067_200_i64; // 2024-01-01T00:00:00Z
        let (stored, error) = sync_tariffs(&settings, db.clone(), &[stream], now).await;
        assert!(error.is_none(), "unexpected tariff sync error: {error:?}");
        assert!(
            stored >= 2,
            "expected standard+standing rows stored, got {stored}"
        );
        assert!(db.has_octopus_tariff_prices(
            "electricity_import",
            "1200000012345",
            "E-1R-AGILE-24-10-01-A",
            "standard",
        ));
        assert!(db.has_octopus_tariff_prices(
            "electricity_import",
            "1200000012345",
            "E-1R-AGILE-24-10-01-A",
            "standing",
        ));
    }

    fn stream_with_code(code: &str) -> Stream {
        electricity_stream(vec![Agreement {
            tariff_code: code.to_string(),
            valid_from: "2026-06-30T00:00:00Z".to_string(),
            valid_to: None,
        }])
    }

    const SMB: &str = "E-1R-IOG-SMB-VAR-24-10-29-H";
    const EMPTY: &str = r#"{"count":0,"results":[],"next":null}"#;

    #[tokio::test]
    async fn a_one_rate_code_that_publishes_day_and_night_rates_gets_them_stored() {
        // Intelligent Octopus Go's newer product: an E-1R code whose
        // standard-unit-rates are empty but whose day and night rates are not.
        let day = r#"{"results":[
            {"value_inc_vat":36.3918,"valid_from":"2026-10-15T23:00:00Z","valid_to":null,"payment_method":null}
        ],"next":null}"#
        .to_string();
        let night = r#"{"results":[
            {"value_inc_vat":6.6,"valid_from":"2026-10-15T23:00:00Z","valid_to":null,"payment_method":null}
        ],"next":null}"#
        .to_string();
        let standing = r#"{"results":[
            {"value_inc_vat":47.4715,"valid_from":"2026-10-15T23:00:00Z","valid_to":null,"payment_method":null}
        ],"next":null}"#
        .to_string();
        let mock = MockOctopus::spawn(vec![
            ("standard-unit-rates", EMPTY.to_string()),
            ("day-unit-rates", day),
            ("night-unit-rates", night),
            ("standing-charges", standing),
        ])
        .await;
        let settings = octopus_settings(&mock.base_url);
        let db = open_temp_history();
        let now = 1_792_000_000_i64; // 2026-10-20
        let (_, error) = sync_tariffs(&settings, db.clone(), &[stream_with_code(SMB)], now).await;
        assert!(error.is_none(), "unexpected tariff sync error: {error:?}");
        for rate_type in ["day", "night", "standing"] {
            assert!(
                db.has_octopus_tariff_prices("electricity_import", "1200000012345", SMB, rate_type),
                "{rate_type} rates should be stored"
            );
        }
        assert!(!db.has_octopus_tariff_prices(
            "electricity_import",
            "1200000012345",
            SMB,
            "standard"
        ));
    }

    #[tokio::test]
    async fn day_and_night_rates_are_not_requested_when_standard_rates_exist() {
        // The mock has no day or night route, so asking for them would 404
        // and be reported as an error.
        let standard = r#"{"results":[
            {"value_inc_vat":24.5,"valid_from":"2026-06-30T00:00:00Z","valid_to":null,"payment_method":null}
        ],"next":null}"#
        .to_string();
        let standing = r#"{"results":[
            {"value_inc_vat":47.0,"valid_from":"2026-06-30T00:00:00Z","valid_to":null,"payment_method":null}
        ],"next":null}"#
        .to_string();
        let mock = MockOctopus::spawn(vec![
            ("standard-unit-rates", standard),
            ("standing-charges", standing),
        ])
        .await;
        let settings = octopus_settings(&mock.base_url);
        let db = open_temp_history();
        let code = "E-1R-VAR-22-11-01-H";
        let (_, error) = sync_tariffs(
            &settings,
            db.clone(),
            &[stream_with_code(code)],
            1_792_000_000,
        )
        .await;
        assert!(error.is_none(), "{error:?}");
        assert!(db.has_octopus_tariff_prices(
            "electricity_import",
            "1200000012345",
            code,
            "standard"
        ));
        assert!(!db.has_octopus_tariff_prices("electricity_import", "1200000012345", code, "day"));
    }

    #[tokio::test]
    async fn day_and_night_rates_that_do_not_exist_are_not_an_error() {
        // Octopus answers 404 for day and night rates on tariffs that don't
        // have them, so trying them after an empty standard list is a probe,
        // not a request that has to succeed. (The mock has no such routes.)
        let standing = r#"{"results":[
            {"value_inc_vat":47.0,"valid_from":"2026-06-30T00:00:00Z","valid_to":null,"payment_method":null}
        ],"next":null}"#
        .to_string();
        let mock = MockOctopus::spawn(vec![
            ("standard-unit-rates", EMPTY.to_string()),
            ("standing-charges", standing),
        ])
        .await;
        let settings = octopus_settings(&mock.base_url);
        let db = open_temp_history();
        let (_, error) = sync_tariffs(
            &settings,
            db.clone(),
            &[stream_with_code(SMB)],
            1_792_000_000,
        )
        .await;
        assert!(
            error.is_none(),
            "a probe that finds nothing is not an error: {error:?}"
        );
    }

    #[tokio::test]
    async fn a_failing_standard_rates_request_is_still_an_error() {
        // Only the day/night probe is forgiven. The standard request has to work.
        let mock = MockOctopus::spawn(vec![]).await;
        let settings = octopus_settings(&mock.base_url);
        let db = open_temp_history();
        let (_, error) = sync_tariffs(
            &settings,
            db.clone(),
            &[stream_with_code(SMB)],
            1_792_000_000,
        )
        .await;
        assert!(error.is_some());
    }

    #[tokio::test]
    async fn a_one_rate_code_with_no_rates_at_all_is_not_an_error() {
        // A brand-new agreement whose rates aren't published yet.
        let standing = r#"{"results":[
            {"value_inc_vat":47.0,"valid_from":"2026-06-30T00:00:00Z","valid_to":null,"payment_method":null}
        ],"next":null}"#
        .to_string();
        let mock = MockOctopus::spawn(vec![
            ("standard-unit-rates", EMPTY.to_string()),
            ("day-unit-rates", EMPTY.to_string()),
            ("night-unit-rates", EMPTY.to_string()),
            ("standing-charges", standing),
        ])
        .await;
        let settings = octopus_settings(&mock.base_url);
        let db = open_temp_history();
        let (_, error) = sync_tariffs(
            &settings,
            db.clone(),
            &[stream_with_code(SMB)],
            1_792_000_000,
        )
        .await;
        assert!(error.is_none(), "{error:?}");
    }

    #[tokio::test]
    async fn sync_recent_fetches_consumption_and_sets_cursor() {
        let page = r#"{"results":[
            {"consumption":0.5,"interval_start":"2024-06-01T00:00:00Z","interval_end":"2024-06-01T00:30:00Z"}
        ],"next":null}"#
        .to_string();
        let mock = MockOctopus::spawn(vec![("consumption", page)]).await;
        let settings = octopus_settings(&mock.base_url);
        let db = open_temp_history();
        let stream = electricity_stream(vec![]);

        let now = 1_717_200_000_i64; // ~2024-06-01
        let imported = sync_recent(&settings, db.clone(), &stream, now)
            .await
            .unwrap();
        assert_eq!(imported, 1, "expected the one valid consumption row");
        // Fresh sync (no prior cursor): seeds cursor at recent_start and flags
        // completion relative to stream.earliest (0 here → not yet complete).
        let (cursor_before, complete) = db.octopus_sync_cursor(&stream.key()).unwrap();
        assert_eq!(cursor_before, now - RECENT_INITIAL_DAYS * 86400);
        assert!(!complete);
    }

    #[tokio::test]
    async fn sync_recent_fetches_a_gap_older_than_the_recent_window() {
        let page = r#"{"results":[
            {"consumption":0.5,"interval_start":"2024-05-13T00:30:00Z","interval_end":"2024-05-13T01:00:00Z"}
        ],"next":null}"#
        .to_string();
        let mock = MockOctopus::spawn(vec![("consumption", page)]).await;
        let settings = octopus_settings(&mock.base_url);
        let db = open_temp_history();
        let stream = electricity_stream(vec![]);
        let now = 1_715_616_000_i64; // 2024-05-13T16:00:00Z
        let missing_from = now - 7 * 86400 - 13 * 86400;
        let prior_end = missing_from;
        db.upsert_octopus_consumption(
            &[OctopusConsumptionRow {
                meter_kind: stream.kind.clone(),
                meter_point: stream.meter_point.clone(),
                meter_serial: stream.serial.clone(),
                interval_start: prior_end - 1800,
                interval_end: prior_end,
                consumption: 0.25,
            }],
            now,
        )
        .unwrap();
        // The older backfill is complete, but the latest contiguous forward
        // interval is still before the seven-day refresh window.
        db.set_octopus_sync_cursor(&stream.key(), stream.earliest, true)
            .unwrap();

        sync_recent(&settings, db.clone(), &stream, now)
            .await
            .unwrap();

        let expected_from = DateTime::<Utc>::from_timestamp(prior_end, 0)
            .unwrap()
            .to_rfc3339();
        let expected_from = encode(&expected_from);
        let request = mock
            .requests()
            .into_iter()
            .find(|uri| uri.contains("/consumption/"))
            .expect("consumption request");
        assert!(
            request.contains(&format!("period_from={expected_from}")),
            "expected sync to resume at {prior_end}, got {request}"
        );
    }

    #[test]
    fn only_a_sync_that_got_nothing_counts_as_failed_for_health() {
        let now = Utc::now();
        let mono = std::time::Instant::now();
        let summary = |error: Option<&str>, every_stream_failed| SyncSummary {
            streams: 2,
            imported: 10,
            complete: true,
            tariff_prices: 5,
            tariff_error: None,
            sync_error: error.map(str::to_string),
            every_stream_failed,
        };
        let mut status = OctopusState::default();
        // One stream's backfill failing: shown, but the sync worked.
        let partial = finish_sync(
            &mut status,
            Ok(summary(Some("gas backfill: 500"), false)),
            now,
            mono,
            1,
        );
        assert!(partial.is_err());
        assert!(status.last_error.is_some());
        assert_eq!(status.failed_with, None);
        assert_eq!(status.last_good_sync, Some((now, mono)));

        // Every meter's fetch failing: the account read, but nothing came.
        let later = mono + std::time::Duration::from_secs(60);
        let empty = finish_sync(
            &mut status,
            Ok(summary(Some("import: 500; export: 500"), true)),
            now,
            later,
            1,
        );
        assert!(empty.is_err());
        assert_eq!(status.failed_with, Some(1));
        assert_eq!(status.last_good_sync, Some((now, mono)), "not a good sync");

        // The account can't be read: the whole sync failed.
        status.syncing = true;
        assert!(finish_sync(&mut status, Err("401".into()), now, later, 2).is_err());
        assert_eq!(status.failed_with, Some(2));
        assert!(!status.syncing);

        // A clean sync clears it.
        assert!(finish_sync(&mut status, Ok(summary(None, false)), now, later, 2).is_ok());
        assert_eq!(status.failed_with, None);
        assert!(status.last_error.is_none());
        assert_eq!(status.last_good_sync, Some((now, later)));
    }

    #[test]
    fn the_credentials_fingerprint_follows_the_saved_key_and_account() {
        let mut settings = Settings {
            octopus_api_key: "sk_a".into(),
            octopus_account_number: "A-1".into(),
            ..Default::default()
        };
        let first = credentials_key(&settings);
        settings.octopus_api_key = " sk_a ".into();
        assert_eq!(
            credentials_key(&settings),
            first,
            "trimmed like configured()"
        );
        settings.octopus_api_key = "sk_b".into();
        assert_ne!(credentials_key(&settings), first);
    }

    #[tokio::test]
    async fn recent_stream_sync_continues_after_one_stream_fails() {
        let page = r#"{"results":[
            {"consumption":0.5,"interval_start":"2024-06-01T00:00:00Z","interval_end":"2024-06-01T00:30:00Z"}
        ],"next":null}"#
        .to_string();
        let mock = MockOctopus::spawn(vec![("1200000012345", page)]).await;
        let settings = octopus_settings(&mock.base_url);
        let db = open_temp_history();
        let mut failed_stream = electricity_stream(vec![]);
        failed_stream.meter_point = "missing-stream".to_string();
        let successful_stream = electricity_stream(vec![]);

        let (imported, errors) = sync_recent_streams(
            &settings,
            db.clone(),
            &[failed_stream, successful_stream.clone()],
            1_717_200_000,
        )
        .await;

        assert_eq!(imported, 1, "the later stream should still be imported");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("missing-stream"), "got: {:?}", errors);
        assert_eq!(
            db.latest_octopus_interval_end(
                &successful_stream.kind,
                &successful_stream.meter_point,
                &successful_stream.serial,
            ),
            Some(1_717_201_800)
        );
    }

    #[tokio::test]
    async fn fetch_window_drops_negative_consumption_rows() {
        // JSON cannot express NaN, so only the `< 0.0` guard is reachable via
        // the wire; the valid positive row must survive.
        let page = r#"{"results":[
            {"consumption":-0.25,"interval_start":"2024-06-01T00:00:00Z","interval_end":"2024-06-01T00:30:00Z"},
            {"consumption":0.75,"interval_start":"2024-06-01T00:30:00Z","interval_end":"2024-06-01T01:00:00Z"}
        ],"next":null}"#
        .to_string();
        let mock = MockOctopus::spawn(vec![("consumption", page)]).await;
        let settings = octopus_settings(&mock.base_url);
        let stream = electricity_stream(vec![]);

        let rows = fetch_window(&settings, &stream, 1_717_200_000, 1_717_286_400)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "only the non-negative row survives");
        assert!((rows[0].consumption - 0.75).abs() < 1e-9);
    }

    // ================================================================
    // Pure helpers: tariff_product_code / tariff_rate_types / payment_priority
    // ================================================================

    #[test]
    fn test_tariff_product_code_extracts_product_from_single_rate() {
        assert_eq!(
            tariff_product_code("E-1R-AGILE-FLEX-22-11-25-A").unwrap(),
            "AGILE-FLEX-22-11-25"
        );
    }

    #[test]
    fn test_tariff_product_code_extracts_product_from_two_rate() {
        assert_eq!(
            tariff_product_code("E-2R-GO-GREEN-VAR-22-10-14-C").unwrap(),
            "GO-GREEN-VAR-22-10-14"
        );
    }

    #[test]
    fn test_tariff_product_code_extracts_product_from_gas() {
        assert_eq!(
            tariff_product_code("G-1R-SILVER-FLEX-22-11-25-B").unwrap(),
            "SILVER-FLEX-22-11-25"
        );
    }

    #[test]
    fn test_tariff_product_code_rejects_unknown_prefix() {
        assert!(tariff_product_code("X-1R-FOO-A").is_err());
        assert!(tariff_product_code("no-prefix").is_err());
    }

    #[test]
    fn test_tariff_product_code_rejects_empty_product() {
        // Prefix matches but product segment is empty: E-1R--A
        assert!(tariff_product_code("E-1R--A").is_err());
    }

    #[test]
    fn test_tariff_rate_types_single_rate() {
        assert_eq!(
            tariff_rate_types("E-1R-VAR-22-11-25-A"),
            &["standard", "standing"]
        );
    }

    #[test]
    fn test_tariff_rate_types_two_rate() {
        assert_eq!(
            tariff_rate_types("E-2R-ECO-22-11-25-A"),
            &["day", "night", "standing"]
        );
    }

    #[test]
    fn test_payment_priority_direct_debit_highest() {
        assert_eq!(payment_priority(Some("DIRECT_DEBIT")), 3);
        assert_eq!(payment_priority(None), 2);
        assert_eq!(payment_priority(Some("OTHER")), 1);
    }

    // ================================================================
    // auth_header
    // ================================================================

    #[test]
    fn test_auth_header_is_base64_basic() {
        let header = auth_header("sk_test_123");
        assert!(header.starts_with("Basic "));
        // Decode and verify the payload is "sk_test_123:"
        let encoded = &header[6..];
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        assert_eq!(decoded, b"sk_test_123:");
    }

    // ================================================================
    // discover_streams
    // ================================================================

    #[test]
    fn test_discover_streams_extracts_electricity_and_gas() {
        let json = r#"{
            "properties": [{
                "moved_in_at": "2023-01-01T00:00:00Z",
                "moved_out_at": null,
                "electricity_meter_points": [{
                    "mpan": "A_MPAN",
                    "is_export": false,
                    "meters": [{"serial_number": "E_SN"}],
                    "agreements": [{"tariff_code": "E-1R-VAR-22-11-25-A", "valid_from": "2023-06-01T00:00:00Z", "valid_to": null}]
                }],
                "gas_meter_points": [{
                    "mprn": "A_MPRN",
                    "meters": [{"serial_number": "G_SN"}],
                    "agreements": [{"tariff_code": "G-1R-VAR-22-11-25-A", "valid_from": "2023-06-01T00:00:00Z", "valid_to": null}]
                }]
            }]
        }"#;
        let account: AccountResponse = serde_json::from_str(json).unwrap();
        let streams = discover_streams(account, 1_700_000_000);
        assert_eq!(streams.len(), 2);
        assert_eq!(streams[0].kind, "electricity_import");
        assert_eq!(streams[0].meter_point, "A_MPAN");
        assert_eq!(streams[1].kind, "gas");
        assert_eq!(streams[1].meter_point, "A_MPRN");
    }

    #[test]
    fn test_discover_streams_marks_export_meters() {
        let json = r#"{
            "properties": [{
                "moved_in_at": null, "moved_out_at": null,
                "electricity_meter_points": [{
                    "mpan": "EXP_MPAN", "is_export": true,
                    "meters": [{"serial_number": "SN1"}],
                    "agreements": []
                }],
                "gas_meter_points": []
            }]
        }"#;
        let account: AccountResponse = serde_json::from_str(json).unwrap();
        let streams = discover_streams(account, 1_700_000_000);
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].kind, "electricity_export");
    }

    #[test]
    fn test_discover_streams_skips_moved_out_properties() {
        let json = r#"{
            "properties": [{
                "moved_in_at": null,
                "moved_out_at": "2023-12-31T00:00:00Z",
                "electricity_meter_points": [{"mpan": "X", "is_export": false, "meters": [{"serial_number": "S"}], "agreements": []}],
                "gas_meter_points": []
            }]
        }"#;
        let account: AccountResponse = serde_json::from_str(json).unwrap();
        let streams = discover_streams(account, 1_700_000_000);
        assert!(streams.is_empty(), "moved-out properties must be skipped");
    }

    // ================================================================
    // select_tariff_rows
    // ================================================================

    fn dummy_agreement() -> Agreement {
        Agreement {
            tariff_code: "E-1R-VAR-22-11-25-A".to_string(),
            valid_from: "2024-01-01T00:00:00Z".to_string(),
            valid_to: None,
        }
    }

    fn dummy_stream() -> Stream {
        Stream {
            kind: "electricity_import".to_string(),
            meter_point: "MPAN1".to_string(),
            serial: "SN1".to_string(),
            earliest: 0,
            agreements: vec![],
        }
    }

    #[test]
    fn test_select_tariff_rows_picks_direct_debit_over_other() {
        let prices = vec![
            PriceResult {
                value_inc_vat: 0.25,
                valid_from: Some("2024-06-01T00:00:00Z".to_string()),
                valid_to: Some("2024-06-01T00:30:00Z".to_string()),
                payment_method: Some("OTHER".to_string()),
            },
            PriceResult {
                value_inc_vat: 0.22,
                valid_from: Some("2024-06-01T00:00:00Z".to_string()),
                valid_to: Some("2024-06-01T00:30:00Z".to_string()),
                payment_method: Some("DIRECT_DEBIT".to_string()),
            },
        ];
        let rows =
            select_tariff_rows(prices, &dummy_agreement(), &dummy_stream(), "standard").unwrap();
        assert_eq!(rows.len(), 1);
        assert!(
            (rows[0].value_inc_vat - 0.22).abs() < 1e-9,
            "DIRECT_DEBIT should win"
        );
    }

    #[test]
    fn test_select_tariff_rows_skips_nan_values() {
        let prices = vec![
            PriceResult {
                value_inc_vat: f64::NAN,
                valid_from: Some("2024-06-01T00:00:00Z".to_string()),
                valid_to: Some("2024-06-01T00:30:00Z".to_string()),
                payment_method: None,
            },
            PriceResult {
                value_inc_vat: 0.15,
                valid_from: Some("2024-06-01T00:30:00Z".to_string()),
                valid_to: Some("2024-06-01T01:00:00Z".to_string()),
                payment_method: None,
            },
        ];
        let rows =
            select_tariff_rows(prices, &dummy_agreement(), &dummy_stream(), "standard").unwrap();
        assert_eq!(rows.len(), 1, "NaN row should be skipped");
        assert!((rows[0].value_inc_vat - 0.15).abs() < 1e-9);
    }

    #[test]
    fn test_select_tariff_rows_allows_negative_agile_rates() {
        let prices = vec![PriceResult {
            value_inc_vat: -5.0,
            valid_from: Some("2024-06-01T00:00:00Z".to_string()),
            valid_to: Some("2024-06-01T00:30:00Z".to_string()),
            payment_method: None,
        }];
        let rows =
            select_tariff_rows(prices, &dummy_agreement(), &dummy_stream(), "standard").unwrap();
        assert_eq!(rows.len(), 1, "negative Agile rates are valid");
        assert!((rows[0].value_inc_vat - (-5.0)).abs() < 1e-9);
    }

    #[test]
    fn test_select_tariff_rows_clamps_to_agreement_window() {
        let agreement = Agreement {
            tariff_code: "E-1R-VAR-22-11-25-A".to_string(),
            valid_from: "2024-06-01T00:00:00Z".to_string(),
            valid_to: Some("2024-06-01T01:00:00Z".to_string()),
        };
        let prices = vec![PriceResult {
            value_inc_vat: 0.30,
            valid_from: Some("2024-06-01T00:00:00Z".to_string()),
            valid_to: Some("2024-06-01T03:00:00Z".to_string()),
            payment_method: None,
        }];
        let rows = select_tariff_rows(prices, &agreement, &dummy_stream(), "standard").unwrap();
        assert_eq!(rows.len(), 1);
        // valid_to should be clamped to agreement_end
        assert_eq!(
            rows[0].valid_to,
            Some(parse_timestamp("2024-06-01T01:00:00Z").unwrap())
        );
    }

    // ================================================================
    // configured
    // ================================================================

    #[test]
    fn test_configured_requires_all_fields() {
        let mut s = Settings::default();
        assert!(!configured(&s), "off by default: no credentials");
        s.octopus_api_key = " sk_live ".to_string();
        s.octopus_account_number = "A-12345".to_string();
        assert!(configured(&s));
        // Whitespace-only key is empty
        s.octopus_api_key = "  ".to_string();
        assert!(!configured(&s));
    }

    // ================================================================
    // validated_next_url
    // ================================================================

    #[test]
    fn test_validated_next_url_rejects_foreign_origin() {
        // URL with a foreign origin → error, not Ok(None)
        assert!(validated_next_url(
            Some("https://evil.example/page".to_string()),
            "https://api.oegb-kraken.energy"
        )
        .is_err());
        // Matching prefix → Ok(Some)
        assert_eq!(
            validated_next_url(
                Some("https://api.oegb-kraken.energy/v1/page2".to_string()),
                "https://api.oegb-kraken.energy"
            )
            .unwrap(),
            Some("https://api.oegb-kraken.energy/v1/page2".to_string())
        );
    }

    // ================================================================
    // A key saved while a sync is running (issue #518)
    // ================================================================

    /// Issue #518: a sync that started with the old key was still running
    /// when the new key was saved. The save's own sync request was refused
    /// as "already running", and the old key's error then stayed up until
    /// the next sync six hours later. The request is queued instead, and the
    /// queued sync reads the new key.
    #[tokio::test]
    async fn a_sync_requested_mid_sync_runs_again_with_the_newly_saved_key() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let arrived = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let keys = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let app = {
                let (arrived, release, keys) = (arrived.clone(), release.clone(), keys.clone());
                Router::new().fallback(move |req: Request| {
                    let (arrived, release, keys) = (arrived.clone(), release.clone(), keys.clone());
                    async move {
                        let auth = req
                            .headers()
                            .get("Authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        if auth == auth_header("sk_old") {
                            keys.lock().unwrap().push("sk_old".into());
                            // Hold the old key's sync in flight until the
                            // new key has been saved.
                            arrived.notify_one();
                            release.notified().await;
                            return (StatusCode::UNAUTHORIZED, "{}".to_string());
                        }
                        if auth == auth_header("sk_new") {
                            keys.lock().unwrap().push("sk_new".into());
                            return (StatusCode::OK, r#"{"properties":[]}"#.to_string());
                        }
                        (StatusCode::UNAUTHORIZED, "{}".to_string())
                    }
                })
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });

            Settings::update(|s| {
                s.octopus_api_key = "sk_old".into();
                s.octopus_account_number = "A-TEST1".into();
                s.octopus_api_base_url = base.clone();
            })
            .unwrap();
            let state = Arc::new(AppState::new());
            *state.history.lock().await = Some(open_temp_history());

            let first = tokio::spawn(run_sync(state.clone()));
            tokio::time::timeout(std::time::Duration::from_secs(5), arrived.notified())
                .await
                .expect("the old key's sync reaches Octopus");

            Settings::update(|s| s.octopus_api_key = "sk_new".into()).unwrap();
            let (status, _) = start_sync(State(state.clone())).await;
            assert_eq!(status, StatusCode::ACCEPTED, "queued, not refused");
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !state.octopus.lock().await.rerun_requested {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("queued behind the running sync");
            release.notify_one();

            // The running sync makes the queued pass itself, with the new key.
            let _ = first.await;
            assert!(!state.octopus.lock().await.syncing);
            let status = state.octopus.lock().await.clone();
            let error = status.last_error.unwrap_or_default();
            assert!(
                error.contains("no active electricity or gas meters"),
                "the new key's answer is shown, not the old key's refusal: {error}"
            );
            assert_eq!(*keys.lock().unwrap(), vec!["sk_old", "sk_new"]);
        })
        .await;
    }
}
