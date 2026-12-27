//! SQLite-backed history storage for inverter readings.
//!
//! Stores one row per wall-clock minute of polling (see [`minute`]; a minute
//! HEM restarted in can hold two) and provides aggregated queries for the
//! history chart API.

pub mod backup;
pub mod battery_health;
pub mod battery_health_trend;
pub mod car_charging;
pub mod dispatch_log;
pub mod evc_power;
pub mod minute;
pub mod rate_stamp;
pub mod reprice;

pub use rate_stamp::{OffPeakHalfHours, RateStamp};

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use chrono::{Datelike, TimeZone, Timelike};
use rusqlite::{params, Connection, OptionalExtension, Result as SqlResult};
use serde::Serialize;

use crate::inverter::model::InverterSnapshot;

// ---------------------------------------------------------------------------
// Time-series data point returned by queries
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct TimePoint {
    /// Unix timestamp in milliseconds.
    pub t: i64,
    /// Numeric value.
    pub v: f64,
}

/// One supplier interval fetched from the Octopus customer API.
#[derive(Debug, Clone, PartialEq)]
pub struct OctopusConsumptionRow {
    pub meter_kind: String,
    pub meter_point: String,
    pub meter_serial: String,
    pub interval_start: i64,
    pub interval_end: i64,
    pub consumption: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OctopusTariffPriceRow {
    pub meter_kind: String,
    pub meter_point: String,
    pub tariff_code: String,
    pub valid_from: i64,
    pub valid_to: Option<i64>,
    /// Pence per kWh, or pence per day for standing charges.
    pub value_inc_vat: f64,
    /// `standard`, `day`, `night`, or `standing`.
    pub rate_type: String,
}

#[derive(Debug, Clone, Default, Serialize, serde::Deserialize, PartialEq)]
pub struct OctopusBillingSummary {
    pub electricity_import_kwh: f64,
    pub electricity_export_kwh: f64,
    pub gas_usage: f64,
    pub electricity_energy_cost_gbp: f64,
    pub electricity_standing_cost_gbp: f64,
    pub electricity_total_cost_gbp: f64,
    pub export_income_gbp: f64,
    pub gas_energy_cost_gbp: Option<f64>,
    pub gas_standing_cost_gbp: f64,
    pub gas_total_cost_gbp: Option<f64>,
    pub net_cost_gbp: Option<f64>,
    pub pricing_complete: bool,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq)]
pub struct OctopusBillingPeriod {
    pub period: String,
    #[serde(flatten)]
    pub summary: OctopusBillingSummary,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq)]
pub struct OctopusBillingReport {
    pub totals: OctopusBillingSummary,
    pub daily: Vec<OctopusBillingPeriod>,
    pub monthly: Vec<OctopusBillingPeriod>,
    pub yearly: Vec<OctopusBillingPeriod>,
    pub gas_cost_available: bool,
}

#[derive(Debug, Clone, Default, Serialize, serde::Deserialize, PartialEq)]
pub struct OctopusComparisonTotals {
    pub octopus_import_kwh: f64,
    pub hem_import_kwh: f64,
    pub import_difference_kwh: f64,
    pub octopus_export_kwh: f64,
    pub hem_export_kwh: f64,
    pub export_difference_kwh: f64,
    pub expected_import_intervals: u32,
    pub import_intervals: u32,
    pub missing_import_intervals: u32,
    pub expected_export_intervals: u32,
    pub export_intervals: u32,
    pub missing_export_intervals: u32,
    pub expected_gas_intervals: u32,
    pub gas_intervals: u32,
    pub missing_gas_intervals: u32,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq)]
pub struct OctopusComparisonDay {
    pub date: String,
    pub octopus_import_kwh: Option<f64>,
    pub hem_import_kwh: Option<f64>,
    pub import_difference_kwh: Option<f64>,
    pub import_difference_percent: Option<f64>,
    pub octopus_export_kwh: Option<f64>,
    pub hem_export_kwh: Option<f64>,
    pub export_difference_kwh: Option<f64>,
    pub export_difference_percent: Option<f64>,
    pub expected_import_intervals: u32,
    pub import_intervals: u32,
    pub missing_import_intervals: u32,
    pub expected_export_intervals: u32,
    pub export_intervals: u32,
    pub missing_export_intervals: u32,
    pub expected_gas_intervals: u32,
    pub gas_intervals: u32,
    pub missing_gas_intervals: u32,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq)]
pub struct OctopusComparisonReport {
    pub totals: OctopusComparisonTotals,
    pub days: Vec<OctopusComparisonDay>,
    pub import_stream_available: bool,
    pub export_stream_available: bool,
    pub gas_stream_available: bool,
}

/// One display bucket of a cost/income series, split into its per-kWh energy
/// component and its fixed daily standing-charge component (both cumulative £
/// over the query window). The two always sum to the total value
/// [`HistoryDb::query_cost_series`] plots for the same bucket, so the History
/// cost chart can draw energy versus standing charge without ever subtracting
/// one series from another (which would drift with float error and mismatched
/// bucket timestamps).
#[derive(Debug, Clone, Copy)]
pub struct CostComponentPoint {
    /// Unix timestamp in milliseconds.
    pub t: i64,
    /// Cumulative per-kWh (time-of-use) cost at this bucket, in £.
    pub energy_gbp: f64,
    /// Cumulative standing-charge (fixed daily fee) at this bucket, in £.
    pub standing_gbp: f64,
}

/// One reading the cost walk prices: the counter and the rates recorded with
/// it (issue #455). `None` is "not recorded" and prices at the current tariff.
#[derive(Debug, Clone, Copy)]
struct CostRow {
    ts: i64,
    raw: f64,
    /// £/kWh recorded for this direction.
    rate: Option<f64>,
    /// Import standing charge recorded, pence/day.
    standing_p: Option<f64>,
}

/// Additive energy totals for an exact History window (issue #237).
///
/// Daily inverter counters are the primary source because they match the
/// portal's energy figures and avoid display-bucket rounding.
#[derive(Debug, Clone, Copy, Default, Serialize, serde::Deserialize, PartialEq)]
pub struct EnergySummary {
    pub solar_generated_kwh: f64,
    pub battery_charged_kwh: f64,
    pub battery_discharged_kwh: f64,
    pub grid_imported_kwh: f64,
    pub grid_exported_kwh: f64,
    pub home_consumed_kwh: f64,
}

#[derive(Debug, Clone, Copy)]
struct EnergySummaryRow {
    timestamp: i64,
    today_solar_kwh: Option<f64>,
    today_charge_kwh: Option<f64>,
    today_discharge_kwh: Option<f64>,
    today_import_kwh: Option<f64>,
    today_export_kwh: Option<f64>,
    home_energy_today_kwh: Option<f64>,
    solar_power: Option<f64>,
    battery_power: Option<f64>,
    grid_power: Option<f64>,
    home_power: Option<f64>,
}

// ---------------------------------------------------------------------------
// Allowed field whitelist (prevents SQL injection)
// ---------------------------------------------------------------------------

const ALLOWED_FIELDS: &[&str] = &[
    "solar_power",
    "pv1_power",
    "pv2_power",
    "battery_power",
    "grid_power",
    "home_power",
    "pv1_voltage",
    "pv2_voltage",
    "pv1_current",
    "pv2_current",
    "soc",
    "battery_voltage",
    "battery_current",
    "battery_temperature",
    "battery_capacity_kwh",
    "grid_voltage",
    "grid_frequency",
    "inverter_temperature",
    "today_solar_kwh",
    "today_pv1_kwh",
    "today_pv2_kwh",
    "today_import_kwh",
    "today_export_kwh",
    "today_charge_kwh",
    "today_discharge_kwh",
    "today_consumption_kwh",
    "today_ac_charge_kwh",
    "home_energy_today_kwh",
    "charge_rate",
    "discharge_rate",
    "battery_reserve",
    "target_soc",
    // PV1 / PV2 output as a percentage of their rated kWp (issue #110).
    // Instantaneous gauge — AVG is the correct bucket aggregation.
    "pv1_pct",
    "pv2_pct",
    // Weather observations live in the separate `weather_observations`
    // table — see `is_weather_field`. Listed here so the standard SQL-
    // injection whitelist accepts the field name on the history endpoint.
    "external_temperature",
];

fn is_allowed_field(field: &str) -> bool {
    ALLOWED_FIELDS.contains(&field)
}

/// True for fields that live in the `weather_observations` table rather
/// than `readings`. The frontend sends them through `/api/history` like any
/// other field; the query layer routes them here so the rest of the pipeline
/// (bucket aggregation, TimePoint shape) is identical.
fn is_weather_field(field: &str) -> bool {
    field == "external_temperature"
}

/// Cumulative counter fields that monotonically increase within a day and
/// reset at midnight. For these fields MAX is the correct aggregation
/// (AVG would understate the true value).
const CUMULATIVE_FIELDS: &[&str] = &[
    "today_solar_kwh",
    "today_pv1_kwh",
    "today_pv2_kwh",
    "today_import_kwh",
    "today_export_kwh",
    "today_charge_kwh",
    "today_discharge_kwh",
    "today_consumption_kwh",
    "today_ac_charge_kwh",
    "home_energy_today_kwh",
];

fn is_cumulative_field(field: &str) -> bool {
    CUMULATIVE_FIELDS.contains(&field)
}

fn utc_date_for_timestamp_ms(timestamp_ms: i64) -> Option<chrono::NaiveDate> {
    let secs = timestamp_ms.div_euclid(1000);
    let nanos = (timestamp_ms.rem_euclid(1000) as u32) * 1_000_000;
    chrono::Utc
        .timestamp_opt(secs, nanos)
        .earliest()
        .map(|dt| dt.date_naive())
}

fn same_utc_day(a_ms: i64, b_ms: i64) -> bool {
    match (
        utc_date_for_timestamp_ms(a_ms),
        utc_date_for_timestamp_ms(b_ms),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Cost / income series
// ---------------------------------------------------------------------------

/// How long Planner decisions are kept (issue #361).
pub const PLAN_SNAPSHOT_RETENTION_DAYS: i64 = 90;

/// One stored Planner decision (issue #361).
#[derive(Debug, Clone, PartialEq)]
pub struct PlanSnapshotRow {
    /// When the plan was computed, unix seconds.
    pub recorded_at: i64,
    /// What recorded it: `before_window`, `auto_apply` or `refresh`.
    pub kind: String,
    /// The planner strategy in force, as saved in settings.
    pub strategy: String,
    /// The recommendation JSON the Planner page shows.
    pub plan_json: String,
    /// The forecast payload the plan was computed from.
    pub forecast_json: String,
}

/// Derived field names for the History "Cost" tab. These are NOT stored
/// columns - the server computes them from the `today_*_kwh` counters and the
/// configured tariff (see [`HistoryDb::query_cost_series`]). The frontend
/// requests them like any other field; the history handler routes them here.
pub const IMPORT_COST_FIELD: &str = "_import_cost";
pub const EXPORT_INCOME_FIELD: &str = "_export_income";

/// Import-cost breakdown fields. `_import_cost` is the sum of the two:
/// `_import_energy_cost` is the per-kWh (time-of-use) component, and
/// `_import_standing_charge` is the fixed daily standing-charge component
/// (the once-per-local-day step). Splitting them lets the History cost chart
/// show what the user pays for energy versus the flat daily fee. Both are
/// served from the same single [`HistoryDb::query_cost_breakdown`] walk so
/// `energy + standing` equals `_import_cost` exactly, with no float drift.
pub const IMPORT_ENERGY_COST_FIELD: &str = "_import_energy_cost";
pub const IMPORT_STANDING_CHARGE_FIELD: &str = "_import_standing_charge";

/// True for the server-derived cost/income fields, including the car's
/// running cost (issue #454).
pub fn is_cost_field(field: &str) -> bool {
    matches!(
        field,
        IMPORT_COST_FIELD
            | EXPORT_INCOME_FIELD
            | IMPORT_ENERGY_COST_FIELD
            | IMPORT_STANDING_CHARGE_FIELD
            | CAR_COST_FIELD
    )
}

/// Field names for the server-derived DIRECTIONAL power series.
///
/// The stored `battery_power` and `grid_power` columns are SIGNED (negative =
/// charge / grid-import, positive = discharge / grid-export). Splitting them by
/// sign on the client AFTER the server has `AVG`-aggregated each bucket lets the
/// two directions cancel inside a wide bucket, collapsing the directional charts
/// toward 0 at coarse zoom (a full day of charging and discharging nets to ~0,
/// so the 24h-bucket 1-year view flat-lines). These derived fields instead
/// average each direction's magnitude independently per bucket - the signed
/// split happens INSIDE the `AVG`, before aggregation - so the directions never
/// cancel. Mirrors the derive-then-downsample pattern already used for
/// `_import_cost` / `_export_income`.
pub const CHARGE_POWER_FIELD: &str = "_charge_power";
pub const DISCHARGE_POWER_FIELD: &str = "_discharge_power";
pub const GRID_IMPORT_POWER_FIELD: &str = "_grid_import_power";
pub const GRID_EXPORT_POWER_FIELD: &str = "_grid_export_power";

/// The car's running cost (£) across the window, a derived cumulative series
/// like `_import_cost` (issue #454). Served by the HTTP layer, only with a
/// car-charging threshold set.
pub const CAR_COST_FIELD: &str = "_car_cost";

/// Map a directional field to `(source_column, signed-magnitude SQL)`.
///
/// The magnitude expression is averaged per bucket; the source column drives the
/// `IS NOT NULL` row guard (the `CASE` itself is never NULL). Both halves are
/// compile-time string literals over a fixed column, so the formatted SQL
/// carries no untrusted input - this is what lets directional fields safely
/// bypass the `is_allowed_field` column whitelist in `query_history`.
///
/// Each `CASE WHEN` wraps its source column in `COALESCE(…, 0)` so the
/// magnitude stays 0 instead of NULL when a row's column is NULL. Today
/// `battery_power` / `grid_power` are non-NULL in the schema (poll.rs
/// defaults them to 0 when the dongle omits them), but the coalesce
/// keeps the directional series robust if that ever changes.
fn directional_sql(field: &str) -> Option<(&'static str, &'static str)> {
    match field {
        CHARGE_POWER_FIELD => Some((
            "battery_power",
            "CASE WHEN COALESCE(battery_power, 0) < 0 THEN -COALESCE(battery_power, 0) ELSE 0 END",
        )),
        DISCHARGE_POWER_FIELD => Some((
            "battery_power",
            "CASE WHEN COALESCE(battery_power, 0) > 0 THEN COALESCE(battery_power, 0) ELSE 0 END",
        )),
        GRID_IMPORT_POWER_FIELD => Some((
            "grid_power",
            "CASE WHEN COALESCE(grid_power, 0) < 0 THEN -COALESCE(grid_power, 0) ELSE 0 END",
        )),
        GRID_EXPORT_POWER_FIELD => Some((
            "grid_power",
            "CASE WHEN COALESCE(grid_power, 0) > 0 THEN COALESCE(grid_power, 0) ELSE 0 END",
        )),
        _ => None,
    }
}

/// True for the server-derived directional power fields. Mirrors
/// [`is_cost_field`] so callers outside `history/` (e.g. the API layer
/// or tests) can ask "is this a derived field?" without re-encoding the
/// field-name list.
pub fn is_directional_field(field: &str) -> bool {
    directional_sql(field).is_some()
}

/// Coarse upper bound (kW) used only to reject a grossly corrupted counter
/// value that slipped past ingestion. A per-reading delta is discarded only if
/// it would require sustaining more than this over the actual elapsed time
/// between readings.
///
/// Sized well above realistic residential grid import: unlike inverter or
/// solar power, grid import can legitimately reach the low tens of kW (EV
/// charging, electric showers, three-phase supplies), so the bound must clear
/// those or genuine high-power readings get silently dropped. It only needs to
/// be tight enough to catch obvious corruption (a counter glitching by orders
/// of magnitude), not to bound real power precisely.
const MAX_PLAUSIBLE_POWER_KW: f64 = 30.0;

/// Maximum gap (in seconds) between the last reading before midnight and the
/// first reading after midnight for the post-midnight counter value to be
/// credited as real energy. Within this threshold the energy accumulated since
/// midnight is small enough that pricing it at the reading's tariff slot is a
/// reasonable approximation (for a near-midnight reading that's the correct
/// off-peak rate). Beyond it the energy was accumulated at unknown tariff slots
/// across a substantial portion of the day, so crediting it at one rate would
/// be more wrong than dropping it. Issue #269.
const MIDNIGHT_GAP_CREDIT_THRESHOLD_SECS: i64 = 4 * 3600;

/// Whether two Unix-second timestamps fall on the same LOCAL calendar day.
///
/// The inverter's `today_*_kwh` counters reset at local midnight, so the
/// cost walk detects a daily reset by a local-day change (not UTC - the
/// reset happens at local midnight regardless of server timezone).
///
/// The timezone is an explicit parameter: the app has no configured-zone
/// setting, so production passes `&chrono::Local` (the host's zone IS the
/// user's local day), but nothing downstream silently depends on the
/// ambient zone and tests can pin a fixed offset.
fn same_local_day<TZ: chrono::TimeZone>(a_secs: i64, b_secs: i64, tz: &TZ) -> bool {
    let date =
        |s: i64| chrono::DateTime::from_timestamp(s, 0).map(|dt| dt.with_timezone(tz).date_naive());
    match (date(a_secs), date(b_secs)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Minutes-of-day `[0, 1440)` for a Unix-second timestamp in the given
/// timezone. Used to pick the tariff slot for the moment a reading occurred.
fn local_minutes_of_day<TZ: chrono::TimeZone>(ts_secs: i64, tz: &TZ) -> u16 {
    match chrono::DateTime::from_timestamp(ts_secs, 0) {
        Some(dt) => {
            let l = dt.with_timezone(tz);
            (l.hour() * 60 + l.minute()) as u16
        }
        None => 0,
    }
}

/// Number of distinct local calendar days the half-open window
/// `[start_ts, end_ts)` touches. A window that starts at 23:59 on day N and
/// ends at 00:01 on day N+2 touches 3 days (N, N+1, N+2). A window that ends
/// exactly at local midnight — e.g. the "today" range `[N 00:00, N+1 00:00)`
/// — contains zero seconds of day N+1, so that day is NOT touched and the
/// count is the day span, not the day span + 1 (issue #269: one day's
/// Standing Charge for one day's window). Used to compute the total
/// standing-charge debit for issue #131: the per-day amount × number of
/// days touched. The set of step times (one local midnight per day after
/// the first) is computed separately by [`local_midnight_steps_after`].
///
/// The timezone is an explicit parameter: production passes `&chrono::Local`
/// (the host's zone IS the user's local day — there is no configured-zone
/// setting), while tests pin DST behaviour to `chrono_tz::Europe::London`
/// or fixed offsets instead of trusting the host.
pub(crate) fn days_in_local_window<TZ: chrono::TimeZone>(
    start_ts: i64,
    end_ts: i64,
    tz: &TZ,
) -> u32 {
    if end_ts <= start_ts {
        return 0;
    }
    let to_tz = |s: i64| chrono::DateTime::from_timestamp(s, 0).map(|dt| dt.with_timezone(tz));
    match (to_tz(start_ts), to_tz(end_ts)) {
        (Some(s), Some(e)) => {
            let day_span = (e.date_naive() - s.date_naive()).num_days().max(0) as u32;
            // The window is half-open: it contains no time from its end
            // timestamp onward. When the end lands exactly on local
            // midnight, that date contributes zero seconds, so only the
            // day span counts. Any end strictly after midnight does touch
            // its own date.
            let secs_into_end_day = e.hour() * 3600 + e.minute() * 60 + e.second();
            if secs_into_end_day > 0 {
                day_span + 1
            } else {
                day_span
            }
        }
        _ => 0,
    }
}

/// Local-midnight unix-second timestamps that OPEN days whose local date
/// is STRICTLY AFTER the window-open local date. These are the points
/// where the cumulative cost graph should step up by one day's worth of
/// Standing Charge. The window-open day's debit is seeded into
/// `standing_charge_days_credited` at function entry, so this list excludes
/// the window-open day entirely.
///
/// Like [`days_in_local_window`], the timezone is an explicit parameter;
/// production passes `&chrono::Local`.
fn local_midnight_steps_after<TZ: chrono::TimeZone>(
    start_ts: i64,
    end_ts: i64,
    tz: &TZ,
) -> Vec<i64> {
    if end_ts <= start_ts {
        return Vec::new();
    }
    let Some(start_local_date) =
        chrono::DateTime::from_timestamp(start_ts, 0).map(|dt| dt.with_timezone(tz).date_naive())
    else {
        return Vec::new();
    };
    // Walk by calendar date, converting each day's local midnight
    // individually. Raw +86 400s stepping drifts an hour out of alignment
    // across a DST spring-forward (the local day is 23 h there): the step
    // lands at 01:00 local instead of midnight, and a window ending between
    // the true midnight and the drifted step then misses that day's
    // standing-charge debit entirely — making the chart walk disagree with
    // `days_in_local_window` (issue #269's symptom, seasonally). Per-date
    // conversion is exact across both DST directions.
    let mut out = Vec::new();
    let mut date = start_local_date.succ_opt();
    while let Some(d) = date {
        // If a timezone ever skips a local midnight outright (the UK's
        // transitions are at 01:00/02:00 so this never happens there),
        // skip that date rather than abandoning the remaining days.
        if let Some(midnight) = d
            .and_hms_opt(0, 0, 0)
            .and_then(|naive| tz.from_local_datetime(&naive).earliest())
        {
            let ts = midnight.timestamp();
            if ts >= end_ts {
                break;
            }
            out.push(ts);
        }
        date = d.succ_opt();
    }
    out
}

/// Resolve a local calendar date's midnight without assuming that every
/// timezone maps it to exactly one instant. An ambiguous midnight uses the
/// earlier instant; a skipped midnight is rejected so callers can return a
/// validation error instead of panicking.
pub(crate) fn local_midnight_timestamp_in<TZ: chrono::TimeZone>(
    date: chrono::NaiveDate,
    tz: &TZ,
) -> Result<i64, String> {
    let naive = date
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| format!("Invalid local date: {date}"))?;
    match tz.from_local_datetime(&naive) {
        chrono::LocalResult::Single(value) => Ok(value.timestamp()),
        chrono::LocalResult::Ambiguous(earliest, _) => Ok(earliest.timestamp()),
        chrono::LocalResult::None => Err(format!("Local timezone has no midnight for date {date}")),
    }
}

/// Resolve a local calendar date's midnight using the host timezone.
pub(crate) fn local_midnight_timestamp(date: chrono::NaiveDate) -> Result<i64, String> {
    local_midnight_timestamp_in(date, &chrono::Local)
}

/// Time-window specification for a history query.
///
/// Both the aggregated-field path ([`HistoryDb::query_history`]) and the cost
/// path ([`HistoryDb::query_cost_series`]) resolve a `HistoryWindow` to the
/// same concrete UTC-second `(start, end)` bounds via [`HistoryWindow::resolve`],
/// so they cover the exact same span of readings. `query_cost_series` takes one
/// by reference instead of the three loose window arguments (clippy's
/// `too_many_arguments`), keeping the call site self-documenting.
///
/// When `explicit_window` is supplied (the browser sent local-timezone
/// boundaries) it wins; otherwise the window is `range_secs` long, ending at a
/// boundary aligned the same way the aggregated path aligns it.
pub struct HistoryWindow {
    /// Window length in seconds (used only when `explicit_window` is `None`).
    pub range_secs: i64,
    /// How many whole windows back from "now" the window ends (`0` = most recent).
    pub offset: i64,
    /// Explicit UTC-second `(start, end)` bounds sent by the browser in its
    /// local timezone. When `Some`, overrides `range_secs`/`offset`.
    pub explicit_window: Option<(i64, i64)>,
}

/// Prevent an offset supplied by an API client from creating an unbounded
/// history query or overflowing the timestamp arithmetic below.
pub(crate) const MAX_HISTORY_OFFSET: i64 = 10_000;

/// Reject a zero or negative aggregation size before it reaches SQL bucketing
/// arithmetic. Every history query entry point uses this guard because a
/// caller can bypass the HTTP range table in tests or future integrations.
pub(crate) fn validate_bucket_secs(bucket_secs: i64) -> Result<(), String> {
    if bucket_secs <= 0 {
        Err("Invalid history bucket: bucket_secs must be positive".to_string())
    } else {
        Ok(())
    }
}

impl HistoryWindow {
    /// Resolve to concrete UTC-second `(start, end)` bounds, applying the
    /// range/alignment rules shared by both history query paths.
    pub(crate) fn resolve(&self) -> Result<(i64, i64), String> {
        if !(0..=MAX_HISTORY_OFFSET).contains(&self.offset) {
            return Err(format!(
                "Invalid history offset: must be between 0 and {MAX_HISTORY_OFFSET}"
            ));
        }

        match self.explicit_window {
            Some((s, e)) => {
                if s >= e {
                    return Err("Invalid history window: start must be before end".to_string());
                }
                if chrono::DateTime::from_timestamp(s, 0).is_none()
                    || chrono::DateTime::from_timestamp(e, 0).is_none()
                {
                    return Err("Invalid history window: timestamp is out of range".to_string());
                }
                Ok((s, e))
            }
            None => {
                if self.range_secs <= 0 {
                    return Err("Invalid history range: range must be positive".to_string());
                }
                let now = chrono::Utc::now().timestamp();
                let offset_secs = self
                    .offset
                    .checked_mul(self.range_secs)
                    .ok_or_else(|| "Invalid history window: offset is too large".to_string())?;
                let raw_end = now
                    .checked_sub(offset_secs)
                    .ok_or_else(|| "Invalid history window: offset is too large".to_string())?;
                let aligned_end = match self.range_secs {
                    3600 => raw_end.div_euclid(3600) * 3600 + 3600,
                    21600 => raw_end.div_euclid(21600) * 21600 + 21600,
                    _ => {
                        // Align to local midnight so day-based ranges start at
                        // 00:00 local time instead of 00:00 UTC.
                        let raw_local = chrono::DateTime::from_timestamp(raw_end, 0)
                            .ok_or_else(|| {
                                "Invalid history window: timestamp is out of range".to_string()
                            })?
                            .with_timezone(&chrono::Local);
                        let secs_today = raw_local.time().num_seconds_from_midnight();
                        if secs_today == 0 {
                            raw_end
                        } else {
                            let tomorrow = raw_local.date_naive().succ_opt().ok_or_else(|| {
                                "Invalid history window: local date is out of range".to_string()
                            })?;
                            local_midnight_timestamp(tomorrow)?
                        }
                    }
                };
                let start = aligned_end.checked_sub(self.range_secs).ok_or_else(|| {
                    "Invalid history window: timestamp is out of range".to_string()
                })?;
                Ok((start, aligned_end))
            }
        }
    }
}

/// A decrease counts as a genuine daily reset only if the counter collapses to
/// near zero relative to the day's running peak (`RESET_NEAR_ZERO_FRACTION`),
/// floored by `RESET_FLOOR_KWH` so a tiny peak can't make the threshold absurd.
/// A glitch dip stays at a substantial fraction of the day's total, so it falls
/// above this and gets clamped instead.
const RESET_NEAR_ZERO_FRACTION: f64 = 0.10;
const RESET_FLOOR_KWH: f64 = 0.5;

/// A second near-zero drop within this interval is normally a
/// transient/phantom segment, not another day's energy. A counter that has
/// recovered to a meaningful level is allowed to reset again for a genuine
/// same-day inverter reboot.
const MIN_DAILY_RESET_INTERVAL_SECS: i64 = 20 * 60 * 60;

/// After a real reset the counter starts a fresh slow ramp from ~0, whereas a
/// transient comms glitch that momentarily reads ~0 snaps straight back toward
/// the prior level on the next sample. So a near-zero drop is only treated as a
/// reset if the *next* point stays below `RESET_RECOVERY_FRACTION` of the peak;
/// otherwise it's a glitch and gets clamped.
const RESET_RECOVERY_FRACTION: f64 = 0.5;

/// Whether a decrease from `peak` to `value` is a genuine daily-counter reset
/// (keep it) rather than a glitch dip (clamp it). `next` is the raw value of
/// the following point, used to reject a transient single-sample dip to ~0.
fn is_genuine_reset(peak: f64, value: f64, next: Option<f64>) -> bool {
    let near_zero = value <= (peak * RESET_NEAR_ZERO_FRACTION).max(RESET_FLOOR_KWH);
    if !near_zero {
        return false;
    }
    match next {
        Some(n) => n < peak * RESET_RECOVERY_FRACTION,
        None => true,
    }
}

/// Apply the repeated-reset gate shared by energy and cost walkers.
fn accept_daily_counter_reset(
    last_reset_ts: &mut Option<i64>,
    recovery_peak: &mut f64,
    timestamp: i64,
    baseline: f64,
    raw: f64,
    next: Option<f64>,
) -> bool {
    if !is_genuine_reset(baseline, raw, next) {
        return false;
    }
    let interval_elapsed = last_reset_ts
        .map(|last| timestamp.saturating_sub(last) >= MIN_DAILY_RESET_INTERVAL_SECS)
        .unwrap_or(true);
    let recovered_after_reset =
        *recovery_peak >= RESET_FLOOR_KWH && baseline >= *recovery_peak * RESET_RECOVERY_FRACTION;
    if interval_elapsed || recovered_after_reset {
        *last_reset_ts = Some(timestamp);
        *recovery_peak = raw;
        true
    } else {
        false
    }
}

/// Sum the increments of one daily-resetting counter inside an exact window.
///
/// `samples` includes at most one reading on either side of the window. Those
/// boundary samples let a rolling range subtract the energy already accrued
/// before its start and prorate the two poll intervals cut by the boundaries.
/// A genuine midnight reset contributes the new counter value; a downward
/// glitch holds the previous baseline so its recovery is not counted twice.
fn counter_total_in_window(samples: &[(i64, f64)], start_ts: i64, end_ts: i64) -> f64 {
    if samples.len() < 2 || start_ts >= end_ts {
        return 0.0;
    }

    let mut baseline = samples[0].1.max(0.0);
    let mut total = 0.0;
    let mut last_reset_ts: Option<i64> = None;
    let mut recovery_peak = baseline;

    for index in 1..samples.len() {
        let (previous_ts, _) = samples[index - 1];
        let (timestamp, raw_value) = samples[index];
        if timestamp <= previous_ts {
            continue;
        }
        let raw = raw_value.max(0.0);
        let next = samples.get(index + 1).map(|(_, value)| value.max(0.0));

        let (delta, next_baseline) = if raw >= baseline {
            (raw - baseline, raw)
        } else if accept_daily_counter_reset(
            &mut last_reset_ts,
            &mut recovery_peak,
            timestamp,
            baseline,
            raw,
            next,
        ) {
            // Everything in the fresh counter accumulated after the reset.
            (raw, raw)
        } else {
            // A transient downward dip: keep the old peak so recovery does
            // not manufacture a second copy of already-counted energy.
            (0.0, baseline)
        };

        let elapsed_hours = (timestamp - previous_ts) as f64 / 3600.0;
        let plausible_ceiling = MAX_PLAUSIBLE_POWER_KW * elapsed_hours.max(1.0 / 60.0);
        if delta <= plausible_ceiling {
            let overlap_start = previous_ts.max(start_ts);
            let overlap_end = timestamp.min(end_ts);
            if overlap_end > overlap_start {
                let overlap_fraction =
                    (overlap_end - overlap_start) as f64 / (timestamp - previous_ts) as f64;
                total += delta * overlap_fraction;
            }
            baseline = next_baseline;
            recovery_peak = recovery_peak.max(baseline);
        }
        // Implausible increases are discarded while retaining the prior
        // baseline, matching the cost-series corruption defence.
    }

    total.max(0.0)
}

fn integrate_power_pair(
    a: Option<f64>,
    b: Option<f64>,
    hours: f64,
    transform: impl Fn(f64) -> f64,
) -> f64 {
    match (a, b) {
        (None, None) => 0.0,
        (Some(value), None) | (None, Some(value)) => transform(value) * hours / 1000.0,
        (Some(a), Some(b)) => (transform(a) + transform(b)) / 2.0 * hours / 1000.0,
    }
}

/// Integrate raw power over the selected window for counter-less firmware.
/// Poll gaps over five minutes are deliberately not bridged.
fn power_totals_in_window(rows: &[EnergySummaryRow], start_ts: i64, end_ts: i64) -> EnergySummary {
    let mut totals = EnergySummary::default();
    for pair in rows.windows(2) {
        let a = pair[0];
        let b = pair[1];
        let elapsed = b.timestamp - a.timestamp;
        if elapsed <= 0 || elapsed > 300 {
            continue;
        }
        let overlap_start = a.timestamp.max(start_ts);
        let overlap_end = b.timestamp.min(end_ts);
        if overlap_end <= overlap_start {
            continue;
        }
        let hours = (overlap_end - overlap_start) as f64 / 3600.0;
        let positive = |value: f64| value.max(0.0);
        let negative_magnitude = |value: f64| (-value).max(0.0);

        totals.solar_generated_kwh +=
            integrate_power_pair(a.solar_power, b.solar_power, hours, positive);
        totals.home_consumed_kwh +=
            integrate_power_pair(a.home_power, b.home_power, hours, positive);
        totals.battery_charged_kwh +=
            integrate_power_pair(a.battery_power, b.battery_power, hours, negative_magnitude);
        totals.battery_discharged_kwh +=
            integrate_power_pair(a.battery_power, b.battery_power, hours, positive);
        // App-wide convention: negative grid power = import, positive = export.
        totals.grid_imported_kwh +=
            integrate_power_pair(a.grid_power, b.grid_power, hours, negative_magnitude);
        totals.grid_exported_kwh +=
            integrate_power_pair(a.grid_power, b.grid_power, hours, positive);
    }
    totals
}

/// Repair cumulative daily counters after aggregation.
///
/// The inverter's `today_*_kwh` fields are cumulative counters: they rise
/// through the day and reset to ~0 at the inverter's local midnight. Older app
/// versions could persist plausible-but-wrong low values after reconnects, and
/// MAX bucket aggregation does not fix a whole bad bucket/plateau, so this
/// display-side repair clamps a downward glitch dip back up to the previous
/// good value - while leaving the genuine once-per-day reset intact.
///
/// The reset is detected from the *data* (a collapse to ~0, see
/// [`is_genuine_reset`]), NOT from a calendar boundary. The inverter's clock is
/// set to local time (verified on a GIV-HY5.0: it tracks BST/GMT through DST and
/// resets `today_*` at local midnight, i.e. 23:00 UTC in summer), and there is
/// no guarantee every unit is configured the same way, so the repair must not
/// depend on a fixed offset. An earlier version assumed a fixed UTC-midnight
/// reset and used a same-UTC-day clamp; for a local-clock inverter in BST that
/// suppressed the real 23:00 UTC reset and dragged the visible drop to the next
/// UTC midnight (01:00 BST). Keying off the data works regardless of the
/// inverter's clock setting or the viewer's timezone.
///
/// The same-UTC-day guard is retained only to bound glitch-clamping: in wide
/// (>= 1 day) buckets each point is a separate daily total, so a lower day is
/// legitimate day-to-day variation, not a dip to repair.
fn repair_cumulative_points(points: &mut [TimePoint]) {
    let mut prev: Option<(i64, f64)> = None; // (timestamp_ms, running daily peak)
    let mut repaired = 0usize;

    for i in 0..points.len() {
        let cur_v = points[i].v;
        let next_v = points.get(i + 1).map(|p| p.v);

        if let Some((prev_t, prev_v)) = prev {
            if cur_v < prev_v
                && !is_genuine_reset(prev_v, cur_v, next_v)
                && same_utc_day(prev_t, points[i].t)
            {
                points[i].v = prev_v;
                repaired += 1;
            }
        }
        prev = Some((points[i].t, points[i].v));
    }

    if repaired > 0 {
        tracing::debug!(repaired, "Repaired same-day cumulative history dips");
    }
}

// ---------------------------------------------------------------------------
// Schema
// ---------------------------------------------------------------------------

/// Daily battery health summary (issue #393): one row per battery per local
/// day, kept apart from `readings` (one row per minute, whole system).
/// `module_index` is the slot the battery sat in that day and `serial` the
/// serial confirmed for it (issue #427: empty when none was read back
/// reliably), so a battery that moves slot keeps its own history; see
/// `battery_health::query_battery_health`. Created apart from [`SCHEMA_SQL`]
/// so the migration that adds `serial` to the key can rebuild it.
const BATTERY_HEALTH_DAILY_DDL: &str = "\
CREATE TABLE IF NOT EXISTS battery_health_daily (
    day                TEXT NOT NULL,
    module_index       INTEGER NOT NULL,
    serial             TEXT NOT NULL DEFAULT '',
    min_cell_v         REAL,
    max_cell_v         REAL,
    max_spread_mv      REAL,
    full_spread_mv     REAL,
    cycles             INTEGER,
    max_temp_c         REAL,
    capacity_ah        REAL,
    design_capacity_ah REAL,
    bms_firmware       INTEGER,
    samples            INTEGER NOT NULL,
    updated_at         INTEGER NOT NULL,
    soc_jumps          INTEGER NOT NULL DEFAULT 0,
    soc_stuck          INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day, module_index, serial)
);";

const SCHEMA_SQL: &str = "\
CREATE TABLE IF NOT EXISTS readings (
    timestamp       INTEGER PRIMARY KEY,
    solar_power     INTEGER,
    pv1_power       INTEGER,
    pv2_power       INTEGER,
    battery_power   INTEGER,
    grid_power      INTEGER,
    home_power      INTEGER,
    pv1_voltage     REAL,
    pv2_voltage     REAL,
    pv1_current     REAL,
    pv2_current     REAL,
    soc             INTEGER,
    battery_voltage REAL,
    battery_current REAL,
    battery_temperature REAL,
    battery_capacity_kwh REAL,
    grid_voltage    REAL,
    grid_frequency  REAL,
    inverter_temperature REAL,
    today_solar_kwh     REAL,
    today_pv1_kwh       REAL,
    today_pv2_kwh       REAL,
    today_import_kwh    REAL,
    today_export_kwh    REAL,
    today_charge_kwh    REAL,
    today_discharge_kwh REAL,
    today_consumption_kwh REAL,
    today_ac_charge_kwh REAL,
    home_energy_today_kwh REAL,
    charge_rate     INTEGER,
    discharge_rate  INTEGER,
    battery_reserve INTEGER,
    target_soc      INTEGER
);
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
-- Weather observations are kept in their own table so they can be polled
-- on a different cadence to the inverter (15 min vs every poll cycle) and
-- so historical backfill can insert in bulk without churning the inverter
-- readings table. The `source` column distinguishes live fetches from
-- archive backfill for debugging — both write into the same row keyed by
-- timestamp, so the most-recent observation wins. Resolved lat/lon are
-- persisted per row so a user can audit which grid cell the actual reading
-- came from (Open-Meteo can pick a cell several km from the requested
-- coords).
CREATE TABLE IF NOT EXISTS weather_observations (
    timestamp     INTEGER PRIMARY KEY,
    temperature_c REAL NOT NULL,
    source        TEXT NOT NULL,
    latitude      REAL,
    longitude     REAL,
    fetched_at    INTEGER NOT NULL
);
-- Supplier readings are independent from inverter polling: Octopus values
-- arrive late, can be corrected, and are naturally half-hour intervals.
CREATE TABLE IF NOT EXISTS octopus_consumption (
    meter_kind    TEXT NOT NULL,
    meter_point   TEXT NOT NULL,
    meter_serial  TEXT NOT NULL,
    interval_start INTEGER NOT NULL,
    interval_end   INTEGER NOT NULL,
    consumption    REAL NOT NULL,
    fetched_at     INTEGER NOT NULL,
    PRIMARY KEY (meter_kind, meter_point, meter_serial, interval_start)
);
CREATE INDEX IF NOT EXISTS idx_octopus_kind_time
    ON octopus_consumption (meter_kind, interval_start);
CREATE TABLE IF NOT EXISTS octopus_sync_cursors (
    stream_key      TEXT PRIMARY KEY,
    backfill_before INTEGER NOT NULL,
    complete        INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS octopus_tariff_prices (
    meter_kind    TEXT NOT NULL,
    meter_point   TEXT NOT NULL,
    tariff_code   TEXT NOT NULL,
    valid_from    INTEGER NOT NULL,
    valid_to      INTEGER,
    value_inc_vat REAL NOT NULL,
    rate_type     TEXT NOT NULL,
    PRIMARY KEY (meter_kind, meter_point, tariff_code, valid_from, rate_type)
);
-- Forecast variable samples (issue #283, Phase 0). One row per
-- (timestamp, variable, source): hourly Open-Meteo radiation / cloud
-- values for the forward forecast window. Re-fetches upsert (newest
-- forecast wins per hour+variable+source) so predicted-vs-actual
-- tracking can later compare any stored forecast hour against the
-- reading that materialised.
-- What the Planner decided and the forecast it decided from (issue #361),
-- so a past night can be compared with what actually happened. One row
-- per decision: the recommendation JSON the Planner page shows and the
-- full forecast payload behind it. Kept for PLAN_SNAPSHOT_RETENTION_DAYS.
CREATE TABLE IF NOT EXISTS plan_snapshots (
    recorded_at   INTEGER NOT NULL,
    kind          TEXT NOT NULL,
    strategy      TEXT NOT NULL,
    plan_json     TEXT NOT NULL,
    forecast_json TEXT NOT NULL,
    PRIMARY KEY (recorded_at, kind)
);
CREATE TABLE IF NOT EXISTS forecast_values (
    timestamp  INTEGER NOT NULL,
    variable   TEXT NOT NULL,
    value      REAL NOT NULL,
    source     TEXT NOT NULL,
    fetched_at INTEGER NOT NULL,
    PRIMARY KEY (timestamp, variable, source)
);
-- EV charger average power per minute (issue #400); `timestamp` is the
-- minute's start.
CREATE TABLE IF NOT EXISTS evc_power_minutes (
    timestamp INTEGER PRIMARY KEY,
    power_w   REAL NOT NULL,
    samples   INTEGER NOT NULL
);
-- Intelligent Octopus dispatches that have started (issue #406), one row
-- per car and start, updated while the list repeats them.
CREATE TABLE IF NOT EXISTS octopus_dispatch_log (
    device       TEXT NOT NULL,
    start        INTEGER NOT NULL,
    end          INTEGER NOT NULL,
    kind         TEXT,
    energy_kwh   REAL,
    last_seen_at INTEGER NOT NULL,
    PRIMARY KEY (device, start)
);
";

/// One local day's actual solar generation total (issue #283, Phase 0):
/// the max `today_solar_kwh` observed that day (the inverter counter is
/// monotonic within a day and resets at local midnight) plus how many
/// distinct local hours had readings — the completeness signal the
/// forecast performance-ratio calibration uses to reject partial poll
/// days.
#[derive(Debug, Clone, PartialEq)]
pub struct DailySolarTotal {
    /// Local calendar day the total belongs to.
    pub date: chrono::NaiveDate,
    /// Best (max) `today_solar_kwh` seen on that day, kWh.
    pub kwh: f64,
    /// Count of distinct local hours with at least one reading.
    pub hours_covered: u32,
}

/// One stored forecast variable sample (issue #283, Phase 0) — a single
/// hourly value of a named variable (`shortwave_radiation`,
/// `direct_radiation`, `cloud_cover`) from a named source, as fetched at
/// `fetched_at`. Re-fetching the same hour upserts, so the newest
/// forecast for any (timestamp, variable, source) wins.
#[derive(Debug, Clone, PartialEq)]
pub struct ForecastValueRow {
    pub timestamp: i64,
    pub variable: String,
    pub value: f64,
    pub source: String,
    pub fetched_at: i64,
}

/// A point in a stored forecast series.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ForecastPoint {
    pub timestamp: i64,
    pub value: f64,
}

// ---------------------------------------------------------------------------
// HistoryDb wrapper
// ---------------------------------------------------------------------------

pub struct HistoryDb {
    conn: Mutex<Connection>,
    /// Where the database lives, for backups taken on their own connection.
    path: std::path::PathBuf,
    /// Minute rows from [`Self::queue_poll_reading`] awaiting a flush.
    /// Lock order: `conn` before `poll_rows`, never the reverse.
    poll_rows: Mutex<minute::PollRows>,
    /// The rows this process inserted for recently written minutes. Only
    /// the writer touches it, while holding `conn`.
    owned_rows: Mutex<OwnedRows>,
    /// Battery health polls awaiting a flush (issue #393). Lock order:
    /// `conn` before `health`, never the reverse.
    health: Mutex<battery_health::HealthAccumulator>,
    /// When minute rows were last written, last failed to write, and since
    /// when ready rows have waited, for `GET /api/health` (issue #503).
    writes: crate::health::WriteMarks,
    /// When a solar forecast was last stored: unix seconds, and on the
    /// monotonic clock for `GET /api/health`.
    forecast_stored: parking_lot::Mutex<Option<(i64, std::time::Instant)>>,
}

/// How many recent minutes' own rows the writer remembers. A minute can only
/// be rewritten while the accumulator keeps it open, a few minutes at most.
const OWNED_MINUTES: usize = 16;

/// Per minute start, the timestamps of rows this process inserted.
type OwnedRows = std::collections::VecDeque<(i64, Vec<i64>)>;

static REPAIR_NONCE: AtomicU64 = AtomicU64::new(1);

fn next_repair_nonce() -> u64 {
    REPAIR_NONCE.fetch_add(1, Ordering::Relaxed)
}

/// Create a verified, WAL-aware backup without replacing the previous backup
/// until the new file is complete. `VACUUM INTO` copies the logical database,
/// including pages that are currently in the WAL, whereas copying the main
/// file alone can silently omit those pages.
fn backup_history_database(conn: &Connection, path: &Path) -> Result<(), String> {
    let backup_path = path.with_extension("db.bak");
    let temporary_path = path.with_extension(format!("db.bak.tmp-{}", next_repair_nonce()));

    conn.execute_batch("PRAGMA wal_checkpoint(FULL);")
        .map_err(|e| format!("failed to checkpoint WAL: {e}"))?;
    write_verified_copy(conn, &temporary_path, &backup_path, verify_integrity)
}

/// `VACUUM INTO` `temporary`, check it with `verify`, then rename it over
/// `destination`. Any failure removes the temporary file and leaves
/// `destination` (a previous good backup) untouched.
pub(crate) fn write_verified_copy(
    conn: &Connection,
    temporary: &Path,
    destination: &Path,
    verify: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    // A crash can leave VACUUM INTO's output behind, and VACUUM INTO refuses
    // to overwrite an existing file.
    let _ = std::fs::remove_file(temporary);
    let result = conn
        .execute("VACUUM INTO ?1", [temporary.to_string_lossy()])
        .map_err(|e| format!("failed to create backup: {e}"))
        .and_then(|_| verify(temporary));
    if let Err(error) = result {
        let _ = std::fs::remove_file(temporary);
        return Err(error);
    }

    // Windows rename does not replace an existing destination.
    #[cfg(windows)]
    let _ = std::fs::remove_file(destination);
    if let Err(error) = std::fs::rename(temporary, destination) {
        let _ = std::fs::remove_file(temporary);
        return Err(format!("failed to install verified backup: {error}"));
    }
    Ok(())
}

/// `PRAGMA integrity_check` on a finished copy.
pub(crate) fn verify_integrity(path: &Path) -> Result<(), String> {
    let verification = Connection::open(path)
        .map_err(|e| format!("failed to open backup for verification: {e}"))?;
    let integrity: String = verification
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|e| format!("failed to verify backup: {e}"))?;
    if integrity != "ok" {
        return Err(format!("backup integrity check returned {integrity}"));
    }
    Ok(())
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2 LIMIT 1",
        [table, column],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .map(|value| value.is_some())
    .map_err(|e| format!("failed to inspect {table} columns: {e}"))
}

/// Rebuild `battery_health_daily` with `serial` in its key if the table still
/// has the slot-only key (issue #427). Every existing row is kept, with an
/// empty serial: `battery_health::query_battery_health` attributes those to
/// the battery that first reported a serial in that slot. One transaction, so
/// a failure leaves the old table untouched.
fn add_battery_health_serial_key(conn: &Connection) -> Result<(), String> {
    if table_has_column(conn, "battery_health_daily", "serial")? {
        return Ok(());
    }
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("failed to start the battery health migration: {e}"))?;
    tx.execute_batch("ALTER TABLE battery_health_daily RENAME TO battery_health_daily_v1")
        .and_then(|()| tx.execute_batch(BATTERY_HEALTH_DAILY_DDL))
        .and_then(|()| {
            tx.execute_batch(
                "INSERT INTO battery_health_daily \
                 (day, module_index, serial, min_cell_v, max_cell_v, max_spread_mv, \
                  full_spread_mv, cycles, max_temp_c, capacity_ah, design_capacity_ah, \
                  bms_firmware, samples, updated_at, soc_jumps, soc_stuck) \
                 SELECT day, module_index, '', min_cell_v, max_cell_v, max_spread_mv, \
                  full_spread_mv, cycles, max_temp_c, capacity_ah, design_capacity_ah, \
                  bms_firmware, samples, updated_at, soc_jumps, soc_stuck \
                 FROM battery_health_daily_v1; \
                 DROP TABLE battery_health_daily_v1;",
            )
        })
        .map_err(|e| format!("failed to add the serial to the battery health key: {e}"))?;
    tx.commit()
        .map_err(|e| format!("failed to commit the battery health migration: {e}"))
}

fn readings_has_column(conn: &Connection, column: &str) -> Result<bool, String> {
    table_has_column(conn, "readings", column)
}

/// Add `column` to `table` if an older database lacks it. `table` and
/// `definition` are fixed strings from this file, never user input.
fn add_column_if_missing(
    conn: &Connection,
    table: &str,
    column: &str,
    definition: &str,
) -> Result<(), String> {
    if table_has_column(conn, table, column)? {
        return Ok(());
    }
    conn.execute_batch(&format!(
        "ALTER TABLE {table} ADD COLUMN {column} {definition}"
    ))
    .map_err(|e| format!("failed to add {table} column {column}: {e}"))
}

fn add_readings_column_if_missing(
    conn: &Connection,
    column: &str,
    definition: &str,
) -> Result<(), String> {
    add_column_if_missing(conn, "readings", column, definition)
}

/// Write a minute row in place of the rows this process inserted for that
/// minute earlier, in one transaction, so a failed insert keeps them. A row
/// already in the database at the same second that isn't ours is left alone
/// and ours is skipped: rows written by anything else (a previous process,
/// real history under a clock that came up wrong) are never replaced or
/// deleted. `owned` is updated only once the transaction commits.
/// Returns whether the write went through (a row left alone because another
/// one holds its second still counts: the database took the statement).
fn replace_minute_row(conn: &Connection, owned: &mut OwnedRows, row: &minute::MinuteRow) -> bool {
    let timestamp = row.row.timestamp;
    let mine: Vec<i64> = owned
        .iter()
        .find(|(start, _)| *start == row.start)
        .map(|(_, stamps)| stamps.clone())
        .unwrap_or_default();
    let stale: Vec<i64> = mine.iter().copied().filter(|&t| t != timestamp).collect();
    let result = conn.unchecked_transaction().and_then(|tx| {
        if !stale.is_empty() {
            let placeholders = vec!["?"; stale.len()].join(",");
            tx.execute(
                &format!("DELETE FROM readings WHERE timestamp IN ({placeholders})"),
                rusqlite::params_from_iter(&stale),
            )?;
        }
        let inserted = insert_reading_into(&tx, &row.row, &row.stamp, mine.contains(&timestamp))?;
        tx.commit()?;
        Ok(inserted)
    });
    match result {
        Ok(inserted) => {
            let stamps = if inserted {
                vec![timestamp]
            } else {
                Vec::new()
            };
            match owned.iter_mut().find(|(start, _)| *start == row.start) {
                Some(entry) => entry.1 = stamps,
                None => {
                    if owned.len() == OWNED_MINUTES {
                        owned.pop_front();
                    }
                    owned.push_back((row.start, stamps));
                }
            }
            true
        }
        Err(e) => {
            tracing::warn!("Failed to replace history minute row: {e}");
            false
        }
    }
}

/// Insert `snap` as a reading row. `replace` overwrites a row at the same
/// second; otherwise such a row is left as it is and nothing is inserted.
/// Returns whether the row was written.
fn insert_reading_into(
    conn: &Connection,
    snap: &InverterSnapshot,
    stamp: &RateStamp,
    replace: bool,
) -> SqlResult<bool> {
    let (verb, on_conflict) = if replace {
        ("INSERT OR REPLACE", "")
    } else {
        ("INSERT", " ON CONFLICT(timestamp) DO NOTHING")
    };
    let [aio1, aio2, aio3]: [_; minute::AIO_UNITS] =
        std::array::from_fn(|unit| minute::aio_reading(snap, unit));
    let changed = conn.execute(
        &format!("{verb} INTO readings (
            timestamp, solar_power, pv1_power, pv2_power,
            battery_power, grid_power, home_power,
            pv1_voltage, pv2_voltage, pv1_current, pv2_current,
            soc, battery_voltage, battery_current,
            battery_temperature, battery_capacity_kwh,
            grid_voltage, grid_frequency, inverter_temperature,
            today_solar_kwh, today_pv1_kwh, today_pv2_kwh,
            today_import_kwh, today_export_kwh,
            today_charge_kwh, today_discharge_kwh, today_consumption_kwh,
            today_ac_charge_kwh, home_energy_today_kwh,
            charge_rate, discharge_rate, battery_reserve, target_soc,
            pv1_pct, pv2_pct,
            import_rate, export_rate, standing_charge_p_per_day,
            aio1_soc, aio1_power, aio2_soc, aio2_power, aio3_soc, aio3_power
        ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34,?35,?36,?37,?38,?39,?40,?41,?42,?43,?44){on_conflict}"),
        params![
            snap.timestamp,
            snap.solar_power,
            snap.pv1_power,
            snap.pv2_power,
            snap.battery_power,
            snap.grid_power,
            snap.home_power,
            snap.pv1_voltage,
            snap.pv2_voltage,
            snap.pv1_current,
            snap.pv2_current,
            snap.soc,
            snap.battery_voltage,
            snap.battery_current,
            snap.battery_temperature,
            snap.battery_capacity_kwh,
            snap.grid_voltage,
            snap.grid_frequency,
            snap.inverter_temperature,
            snap.today_solar_kwh,
            snap.today_pv1_kwh,
            snap.today_pv2_kwh,
            snap.today_import_kwh,
            snap.today_export_kwh,
            snap.today_charge_kwh,
            snap.today_discharge_kwh,
            snap.today_consumption_kwh,
            snap.today_ac_charge_kwh,
            snap.home_energy_today_kwh,
            snap.charge_rate,
            snap.discharge_rate,
            snap.battery_reserve,
            snap.target_soc,
            snap.pv1_pct,
            snap.pv2_pct,
            stamp.import_rate,
            stamp.export_rate,
            stamp.standing_charge_p_per_day,
            aio1.map(|(soc, _)| soc),
            aio1.map(|(_, power)| power),
            aio2.map(|(soc, _)| soc),
            aio2.map(|(_, power)| power),
            aio3.map(|(soc, _)| soc),
            aio3.map(|(_, power)| power),
        ],
    )?;
    Ok(changed > 0)
}

impl HistoryDb {
    /// Open (or create) the SQLite database at the given path.
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create history db dir: {e}"))?;
        }
        let mut conn =
            Connection::open(path).map_err(|e| format!("Failed to open history db: {e}"))?;

        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
            .map_err(|e| format!("Failed to set pragmas: {e}"))?;

        conn.execute_batch(SCHEMA_SQL)
            .map_err(|e| format!("Failed to create schema: {e}"))?;
        conn.execute_batch(BATTERY_HEALTH_DAILY_DDL)
            .map_err(|e| format!("Failed to create the battery health table: {e}"))?;

        // Stage 2 development builds stored only a standing/not-standing flag.
        // Migrate those local databases before adding the lookup index so
        // E-2R day and night prices can coexist at the same validity boundary.
        let tariff_has_rate_type = {
            let mut stmt = conn
                .prepare("PRAGMA table_info(octopus_tariff_prices)")
                .map_err(|e| format!("Failed to inspect Octopus tariff schema: {e}"))?;
            let has_rate_type = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .map_err(|e| format!("Failed to inspect Octopus tariff columns: {e}"))?
                .filter_map(Result::ok)
                .any(|column| column == "rate_type");
            has_rate_type
        };
        if !tariff_has_rate_type {
            conn.execute_batch(
                "BEGIN IMMEDIATE;
                 DROP INDEX IF EXISTS idx_octopus_tariff_lookup;
                 ALTER TABLE octopus_tariff_prices RENAME TO octopus_tariff_prices_legacy;
                 CREATE TABLE octopus_tariff_prices (
                     meter_kind TEXT NOT NULL,
                     meter_point TEXT NOT NULL,
                     tariff_code TEXT NOT NULL,
                     valid_from INTEGER NOT NULL,
                     valid_to INTEGER,
                     value_inc_vat REAL NOT NULL,
                     rate_type TEXT NOT NULL,
                     PRIMARY KEY (meter_kind, meter_point, tariff_code, valid_from, rate_type)
                 );
                 INSERT INTO octopus_tariff_prices
                     (meter_kind, meter_point, tariff_code, valid_from, valid_to, value_inc_vat, rate_type)
                 SELECT meter_kind, meter_point, tariff_code, valid_from, valid_to, value_inc_vat,
                        CASE WHEN is_standing = 1 THEN 'standing' ELSE 'standard' END
                 FROM octopus_tariff_prices_legacy;
                 DROP TABLE octopus_tariff_prices_legacy;
                 COMMIT;",
            )
            .map_err(|e| format!("Failed to migrate Octopus tariff schema: {e}"))?;
        }
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_octopus_tariff_lookup
             ON octopus_tariff_prices
                (meter_kind, meter_point, rate_type, valid_from, valid_to);",
        )
        .map_err(|e| format!("Failed to index Octopus tariff prices: {e}"))?;

        // Migration: add today_ac_charge_kwh column if missing (added in v0.9.34)
        add_readings_column_if_missing(&conn, "today_ac_charge_kwh", "REAL")?;

        // Migration: add home_energy_today_kwh column if missing (integrated
        // cumulative consumption, replaces the misleading today_consumption_kwh
        // formula value for display).
        add_readings_column_if_missing(&conn, "home_energy_today_kwh", "REAL")?;

        // Migration: add today_pv1_kwh / today_pv2_kwh columns if missing
        // (issue #108 — per-string PV daily totals).
        add_readings_column_if_missing(&conn, "today_pv1_kwh", "REAL")?;
        add_readings_column_if_missing(&conn, "today_pv2_kwh", "REAL")?;

        // Migration: add pv1_pct / pv2_pct columns if missing (issue #110 —
        // PV output as % of rated peak, stored for history charting).
        add_readings_column_if_missing(&conn, "pv1_pct", "REAL")?;
        add_readings_column_if_missing(&conn, "pv2_pct", "REAL")?;

        // The rates in force when each row was recorded (issue #455), so the
        // cost readers price a row with what applied then, not today's
        // tariff. NULL is "not recorded" (every earlier row); 0 is a real
        // rate. No index: nothing filters on them.
        add_readings_column_if_missing(&conn, "import_rate", "REAL")?;
        add_readings_column_if_missing(&conn, "export_rate", "REAL")?;
        add_readings_column_if_missing(&conn, "standing_charge_p_per_day", "REAL")?;

        // Each All-in-One behind a Gateway (discussion #566): the `soc` column
        // is their average, which hides one unit falling behind the other.
        // NULL is "no reading": every other model, an absent unit, and every
        // earlier row.
        for unit in 1..=minute::AIO_UNITS {
            add_readings_column_if_missing(&conn, &format!("aio{unit}_soc"), "INTEGER")?;
            add_readings_column_if_missing(&conn, &format!("aio{unit}_power"), "INTEGER")?;
        }

        // The newest reading at 100% (issue #426's full-charge reminder)
        // without scanning every reading when there isn't one. Built after
        // the column migrations, and only where the table has a SOC column
        // (very old test databases don't), so it can never stop a database
        // opening.
        if table_has_column(&conn, "readings", "soc")? {
            conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_readings_full_charge
                     ON readings (timestamp) WHERE soc >= 100",
            )
            .map_err(|e| format!("Failed to create the full-charge index: {e}"))?;
        }

        // Migration: SOC jump / stuck counts per module-day (issue #393).
        add_column_if_missing(
            &conn,
            "battery_health_daily",
            "soc_jumps",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        add_column_if_missing(
            &conn,
            "battery_health_daily",
            "soc_stuck",
            "INTEGER NOT NULL DEFAULT 0",
        )?;

        // Migration: a battery's serial joins the key, so its history follows
        // it when it moves slot (issue #427).
        add_battery_health_serial_key(&conn)?;

        // One-time backfill: populate home_energy_today_kwh for historic rows
        // recorded before this column existed. Commit 5e1da32 renamed the
        // History "Load Energy Today" chart from today_consumption_kwh to
        // home_energy_today_kwh. Without this, the chart silently shows no
        // historic data because the old rows never carried the new field.
        //
        // The two fields derive from the identical register formula (see
        // decoder.rs `decode_input_0_59`), so the legacy value is a faithful
        // backfill. The match clause covers both legacy shapes observed in
        // the wild: rows from before the column existed are NULL after the
        // ALTER above, while rows written by the brief integration-based
        // decoder (commits fddc40a → 7a7ec1b) carry a 0 from the per-session
        // accumulator reset. The `today_consumption_kwh > 0` guard means we
        // only ever touch rows that genuinely carry consumption data, so
        // legitimate midnight-reset rows (where both fields are 0) are left
        // alone. Gated by a meta flag so it runs once per database.
        let backfill_done: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM meta WHERE key = 'home_energy_backfill_done' AND value = '1')",
                [],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if !backfill_done {
            match conn.execute(
                "UPDATE readings SET home_energy_today_kwh = today_consumption_kwh \
                 WHERE today_consumption_kwh > 0 \
                   AND (home_energy_today_kwh IS NULL OR home_energy_today_kwh = 0)",
                [],
            ) {
                Ok(n) if n > 0 => {
                    tracing::info!("Backfilled home_energy_today_kwh for {n} historic rows");
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("home_energy_today_kwh backfill failed: {e}"),
            }
            let _ = conn.execute_batch(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('home_energy_backfill_done', '1')",
            );
        }

        // One-time migration: repair corrupted cumulative counter data and
        // reconstruct today_solar_kwh. Gated by a `meta` table flag so it
        // only runs once per database. On a healthy database this is a
        // single SELECT + no-op UPDATE on subsequent launches. To force a
        // re-run, delete the history.db file (a fresh backup is taken on
        // every repair) or run `DELETE FROM meta WHERE key = 'repair_v2_done'`.

        // Check whether the repair has already been performed.
        let repair_done: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM meta WHERE key = 'repair_v2_done' AND value = '1')",
                [],
                |row| row.get(0),
            )
            .unwrap_or(false);

        if !repair_done {
            // ---- Backup before repair ----
            // Back up the logical database before any destructive write, so
            // WAL pages are included and the previous verified backup is
            // retained until the new one is complete.
            backup_history_database(&conn, path)
                .map_err(|e| format!("Failed to backup history DB before repair: {e}"))?;
            tracing::info!(
                "History DB backed up to {}",
                path.with_extension("db.bak").display()
            );

            let energy_cols = [
                "today_solar_kwh",
                "today_import_kwh",
                "today_export_kwh",
                "today_charge_kwh",
                "today_discharge_kwh",
                "today_consumption_kwh",
                "today_ac_charge_kwh",
            ];
            let repair_nonce = next_repair_nonce();
            let tx = conn
                .transaction()
                .map_err(|e| format!("Failed to begin repair_v2 transaction: {e}"))?;
            for col in &energy_cols {
                if !readings_has_column(&tx, col)? {
                    continue;
                }
                // Build a repaired set using a window: for each row, fix
                // corrupted values including:
                //   - Small spurious DECREASES (counter dips without midnight reset)
                //   - Values clamped to 0 by old sanitizer versions (previous bug)
                //     followed by a large jump back to the real value
                //
                // Midnight rollover: prev > 50 and current < 10 is a genuine
                // counter reset — keep the new value.
                //
                // We do NOT suppress increases on cumulative counters because:
                //   - MAX aggregation in the query already handles spikes
                //   - The poll.rs sanitizer prevents register corruption
                //   - Legitimate increases can be arbitrarily large (e.g. after
                //     a long gap in data the counter could jump by > 2 kWh)
                let repair_table = format!("_repair_v2_{repair_nonce}_{col}");
                let repair_sql = format!(
                "CREATE TEMP TABLE {repair_table} AS \
                 SELECT timestamp, {col} AS orig, \
                        CASE \
                          WHEN LAG({col}) OVER (ORDER BY timestamp) IS NULL THEN {col} \
                          WHEN {col} < 1.0 \
                               AND LAG({col}) OVER (ORDER BY timestamp) > 1.0 \
                            THEN {col} \
                          WHEN LAG({col}) OVER (ORDER BY timestamp) = 0.0 \
                               AND {col} > 5.0 \
                               AND LAG({col}, 2, 0) OVER (ORDER BY timestamp) > 0.0 \
                            THEN LAG({col}, 2, {col}) OVER (ORDER BY timestamp) \
                          WHEN {col} = 0.0 \
                               AND LAG({col}) OVER (ORDER BY timestamp) > 1.0 \
                               AND LEAD({col}, 1, {col}) OVER (ORDER BY timestamp) > LAG({col}) OVER (ORDER BY timestamp) \
                            THEN LAG({col}) OVER (ORDER BY timestamp) \
                          WHEN {col} < LAG({col}) OVER (ORDER BY timestamp) \
                            THEN LAG({col}) OVER (ORDER BY timestamp) \
                          ELSE {col} \
                        END AS repaired \
                 FROM readings \
                 WHERE {col} IS NOT NULL \
                 ORDER BY timestamp"
            );
                tx.execute_batch(&repair_sql)
                    .map_err(|e| format!("Failed to build repair_v2 table for {col}: {e}"))?;

                // Count how many rows were changed
                let count: i64 = tx
                    .query_row(
                        &format!("SELECT COUNT(*) FROM {repair_table} WHERE orig != repaired"),
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|e| format!("Failed to count repair_v2 changes for {col}: {e}"))?;

                if count > 0 {
                    tracing::info!("Repairing {count} corrupted {col} values in history DB");
                    // Apply repairs back to the readings table
                    let apply_sql = format!(
                        "UPDATE readings SET {col} = (\
                      SELECT repaired FROM {repair_table} \
                      WHERE {repair_table}.timestamp = readings.timestamp\
                    ) WHERE timestamp IN (\
                      SELECT timestamp FROM {repair_table} WHERE orig != repaired\
                    )"
                    );
                    tx.execute_batch(&apply_sql)
                        .map_err(|e| format!("Failed to apply repair_v2 for {col}: {e}"))?;
                }

                // Clean up temp table
                tx.execute_batch(&format!("DROP TABLE {repair_table}"))
                    .map_err(|e| format!("Failed to drop repair_v2 table for {col}: {e}"))?;
            }

            // ---- Reconstruct today_solar_kwh ----
            // Use the inverter's values directly, only recalculating when stuck.
            let solar_repaired = Self::reconstruct_solar_kwh(&tx)?;
            if solar_repaired > 0 {
                tracing::info!(
                    "Reconstructed {solar_repaired} today_solar_kwh values from solar_power integration"
                );
            }

            // Mark the repair as complete so it doesn't run on every launch.
            tx.execute_batch(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('repair_v2_done', '1')",
            )
            .map_err(|e| format!("Failed to mark repair_v2 complete: {e}"))?;
            tx.commit()
                .map_err(|e| format!("Failed to commit repair_v2 transaction: {e}"))?;
        } // end if !repair_done

        // ---- repair_v3: undo v2's incorrect midnight-rollover threshold ----
        // repair_v2 used `LAG(col) > 50.0 AND col < 10.0` to detect midnight
        // counter resets. For today_charge_kwh and today_discharge_kwh (typical
        // 5-15 kWh/day) the threshold was never reached, so the repair incorrectly
        // carried yesterday's final value into today, inflating chart data.
        //
        // v3 fixes the threshold to `col < 1.0 AND LAG(col) > 1.0` and restores
        // pre-v2 original data from the backup that v2 created before modifying rows.
        let v3_done: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM meta WHERE key = 'repair_v3_done' AND value = '1')",
                [],
                |row| row.get(0),
            )
            .unwrap_or(false);

        if !v3_done {
            let v2_ran: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM meta WHERE key = 'repair_v2_done' AND value = '1')",
                    [],
                    |row| row.get(0),
            )
            .unwrap_or(false);

            let repair_nonce = next_repair_nonce();
            // Attach the backup before the transaction and detach it after:
            // SQLite refuses to DETACH a database the open transaction has
            // read, which left history.db.bak attached (and open) for the
            // connection's lifetime.
            let backup_path = path.with_extension("db.bak");
            let backup_attached = if !v2_ran {
                false
            } else if backup_path.exists() {
                match conn.execute("ATTACH DATABASE ?1 AS bak", [backup_path.to_string_lossy()]) {
                    Ok(_) => true,
                    Err(e) => {
                        tracing::warn!("repair_v3: failed to attach backup: {e}");
                        false
                    }
                }
            } else {
                tracing::warn!(
                    "repair_v3: no backup found at {} — cannot automatically restore",
                    backup_path.display()
                );
                false
            };
            let tx = conn
                .transaction()
                .map_err(|e| format!("Failed to begin repair_v3 transaction: {e}"))?;
            if backup_attached {
                tracing::info!("repair_v3: restoring original data from backup");
                let energy_cols = [
                    "today_solar_kwh",
                    "today_import_kwh",
                    "today_export_kwh",
                    "today_charge_kwh",
                    "today_discharge_kwh",
                    "today_consumption_kwh",
                    "today_ac_charge_kwh",
                ];
                for col in &energy_cols {
                    // Try to restore each column. If the backup table
                    // doesn't have this column, the UPDATE will fail
                    // with "no such column" — we catch and skip.
                    let sql = format!(
                        "UPDATE readings SET {col} = (\
                          SELECT {col} FROM bak.readings \
                          WHERE bak.readings.timestamp = main.readings.timestamp\
                        ) WHERE timestamp IN (\
                          SELECT timestamp FROM bak.readings \
                          WHERE {col} IS NOT NULL\
                        )"
                    );
                    if let Err(e) = tx.execute(&sql, []) {
                        tracing::debug!("repair_v3: could not restore {col}: {e}");
                    }
                }
            }

            // Re-run the corrected repair with the fixed threshold, either on
            // restored data (if v2 corrupted it) or on the original database.
            // This uses the same logic as the v2 block above, repeated here so
            // the fixed threshold applies even if v2 already ran.
            let v3_energy_cols = [
                "today_solar_kwh",
                "today_import_kwh",
                "today_export_kwh",
                "today_charge_kwh",
                "today_discharge_kwh",
                "today_consumption_kwh",
                "today_ac_charge_kwh",
            ];
            for col in &v3_energy_cols {
                if !readings_has_column(&tx, col)? {
                    continue;
                }
                let repair_table = format!("_repair_v3_{repair_nonce}_{col}");
                let repair_sql_v3 = format!(
                    "CREATE TEMP TABLE {repair_table} AS \
                     SELECT timestamp, {col} AS orig, \
                            CASE \
                              WHEN LAG({col}) OVER (ORDER BY timestamp) IS NULL THEN {col} \
                              WHEN {col} < 1.0 \
                                   AND LAG({col}) OVER (ORDER BY timestamp) > 1.0 \
                                THEN {col} \
                              WHEN LAG({col}) OVER (ORDER BY timestamp) = 0.0 \
                                   AND {col} > 5.0 \
                                   AND LAG({col}, 2, 0) OVER (ORDER BY timestamp) > 0.0 \
                                THEN LAG({col}, 2, {col}) OVER (ORDER BY timestamp) \
                              WHEN {col} = 0.0 \
                                   AND LAG({col}) OVER (ORDER BY timestamp) > 1.0 \
                                   AND LEAD({col}, 1, {col}) OVER (ORDER BY timestamp) > LAG({col}) OVER (ORDER BY timestamp) \
                                THEN LAG({col}) OVER (ORDER BY timestamp) \
                              WHEN {col} < LAG({col}) OVER (ORDER BY timestamp) \
                                THEN LAG({col}) OVER (ORDER BY timestamp) \
                              ELSE {col} \
                            END AS repaired \
                     FROM readings \
                     WHERE {col} IS NOT NULL \
                     ORDER BY timestamp"
                );
                tx.execute_batch(&repair_sql_v3)
                    .map_err(|e| format!("Failed to build repair_v3 table for {col}: {e}"))?;

                let count: i64 = tx
                    .query_row(
                        &format!("SELECT COUNT(*) FROM {repair_table} WHERE orig != repaired"),
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|e| format!("Failed to count repair_v3 changes for {col}: {e}"))?;

                if count > 0 {
                    tracing::info!("repair_v3: repairing {count} {col} values");
                    let apply_sql = format!(
                        "UPDATE readings SET {col} = (\
                          SELECT repaired FROM {repair_table} \
                          WHERE {repair_table}.timestamp = readings.timestamp\
                        ) WHERE timestamp IN (\
                          SELECT timestamp FROM {repair_table} WHERE orig != repaired\
                        )"
                    );
                    tx.execute_batch(&apply_sql)
                        .map_err(|e| format!("Failed to apply repair_v3 for {col}: {e}"))?;
                }

                tx.execute_batch(&format!("DROP TABLE {repair_table}"))
                    .map_err(|e| format!("Failed to drop repair_v3 table for {col}: {e}"))?;
            }

            tx.execute_batch(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('repair_v3_done', '1')",
            )
            .map_err(|e| format!("Failed to mark repair_v3 complete: {e}"))?;
            tx.commit()
                .map_err(|e| format!("Failed to commit repair_v3 transaction: {e}"))?;
            if backup_attached {
                if let Err(e) = conn.execute_batch("DETACH bak") {
                    tracing::warn!("repair_v3: failed to detach backup: {e}");
                }
            }
        }

        let health = battery_health::HealthAccumulator::seeded(&conn);
        tracing::info!("History database opened at {}", path.display());
        Ok(Self {
            conn: Mutex::new(conn),
            path: path.to_path_buf(),
            poll_rows: Mutex::new(minute::PollRows::new()),
            owned_rows: Mutex::new(OwnedRows::new()),
            health: Mutex::new(health),
            writes: crate::health::WriteMarks::default(),
            forecast_stored: parking_lot::Mutex::new(None),
        })
    }

    /// Reconstruct `today_solar_kwh` by using the inverter's own values where reliable,
    /// only recalculating from solar_power when the register appears stuck.
    ///
    /// This replaces the old approach that cleared all values and reintegrated from
    /// scratch (which over-calculated due to gap interpolation).
    fn reconstruct_solar_kwh(conn: &Connection) -> Result<i64, String> {
        Self::reconstruct_solar_kwh_with_timezone(conn, &chrono::Local)
    }

    /// Timezone-injectable implementation of [`Self::reconstruct_solar_kwh`].
    /// Production follows the host's local timezone because the inverter's
    /// daily counters reset at local midnight. Tests can pass a fixed zone so
    /// their calendar-day grouping is independent of the machine running them.
    fn reconstruct_solar_kwh_with_timezone<TZ: chrono::TimeZone>(
        conn: &Connection,
        timezone: &TZ,
    ) -> Result<i64, String> {
        if !readings_has_column(conn, "solar_power")?
            || !readings_has_column(conn, "today_solar_kwh")?
        {
            return Ok(0);
        }
        // Read only rows with solar_power readings. Rows without generation
        // are still source history (for example, post-sunset readings whose
        // daily counter remains non-zero), so reconstruction must never
        // delete them.
        let mut stmt = conn
            .prepare(
                "SELECT timestamp, solar_power, today_solar_kwh \
                 FROM readings WHERE solar_power > 0 ORDER BY timestamp",
            )
            .map_err(|e| format!("Prepare failed: {e}"))?;

        let rows: Vec<(i64, i32, f64)> = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i32>(1)?,
                    row.get::<_, f64>(2).unwrap_or(0.0),
                ))
            })
            .map_err(|e| format!("Query failed: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Row read failed: {e}"))?;

        if rows.is_empty() {
            tracing::warn!("Solar reconstruction: no rows to process");
            return Ok(0);
        }

        // Process each day, using inverter's value unless stuck.
        let mut updates: Vec<(i64, f64)> = Vec::new();
        let mut current_local_date: Option<chrono::NaiveDate> = None;
        let mut prev_ts: Option<i64> = None;
        let mut prev_value: f64 = 0.0;

        for (ts, solar_power, stored_value) in &rows {
            // Detect day boundary
            let local_date = timezone
                .timestamp_opt(*ts, 0)
                .earliest()
                .map(|dt| dt.date_naive());
            if local_date != current_local_date {
                current_local_date = local_date;
                prev_ts = None;
                prev_value = 0.0;
            }

            // Use inverter's value if it's increasing, otherwise recalculate
            let new_value = if let Some(prev) = prev_ts {
                let delta_secs = ts - prev;
                // Recalculate from solar_power when:
                //   - Gap > 30 min and value didn't increase (stuck after a gap), OR
                //   - Value DECREASED within the same day (corrupted baseline)
                let value_decreased = *stored_value < prev_value;
                let gap_and_stuck = delta_secs > 1800 && *stored_value <= prev_value;
                if gap_and_stuck || value_decreased {
                    // Recalculate from previous value using current power
                    let power_kw = *solar_power as f64 / 1000.0;
                    let delta_hours = delta_secs as f64 / 3600.0;
                    prev_value + power_kw * delta_hours
                } else {
                    // Use inverter's value (it's increasing normally)
                    *stored_value
                }
            } else {
                // First reading of day - use stored value
                *stored_value
            };

            updates.push((*ts, new_value));
            prev_ts = Some(*ts);
            prev_value = new_value;
        }

        // Write back only the derived daily-energy field.
        let count = updates.len() as i64;
        for (ts, new_val) in &updates {
            conn.execute(
                "UPDATE readings SET today_solar_kwh = ?1 WHERE timestamp = ?2",
                rusqlite::params![*new_val, *ts],
            )
            .map_err(|e| format!("Failed to update today_solar_kwh at ts={ts}: {e}"))?;
        }

        tracing::warn!("Solar reconstruction: updated {count} rows");
        Ok(count)
    }

    /// Path of the database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Fold a live poll into its minute (one `readings` row per wall-clock
    /// minute, written at the minute's first poll and again with the full
    /// aggregate when it ends). Cheap and non-blocking; call it in poll order.
    /// Returns whether rows became ready, i.e. whether a
    /// [`Self::flush_poll_rows`] on the blocking pool has anything to write;
    /// call [`Self::close_open_minutes`] on shutdown.
    ///
    /// `stamp` is the tariff in force now, resolved by the caller from the
    /// settings it already holds. It is captured here, at queue time, because
    /// a row may be flushed later than it was polled; the minute keeps the
    /// stamp of its first poll (see [`minute::MinuteAccumulator::push`]).
    ///
    /// A restart within a minute leaves the pre-restart row in place beside
    /// the new process's row for that minute: a new process can't tell it
    /// from real history, and every query buckets or takes MAX anyway.
    pub fn queue_poll_reading(&self, snap: InverterSnapshot, stamp: RateStamp) -> bool {
        // The queue holds no state that matters for correctness, so a
        // poisoned lock (a panic mid-fold) is recovered rather than stopping
        // history for good.
        let mut rows = self.poll_rows.lock().unwrap_or_else(|e| e.into_inner());
        let ready = rows.push(snap, stamp);
        if ready {
            self.writes.rows_ready(std::time::Instant::now());
        }
        ready
    }

    /// The minute-row write marks at `now`, for `GET /api/health` (#503).
    pub fn write_marks(&self, now: std::time::Instant) -> crate::health::HistoryWrites {
        self.writes.snapshot(now)
    }

    /// When a solar forecast was last stored (unix seconds), if ever.
    pub fn forecast_stored_at(&self) -> Option<i64> {
        self.forecast_stored.lock().map(|(at, _)| at)
    }

    /// The last stored forecast as `GET /api/health` judges it at `now`.
    pub fn forecast_last_ok(&self, now: std::time::Instant) -> Option<crate::health::LastOk> {
        self.forecast_stored
            .lock()
            .map(|(at, marked)| crate::health::LastOk::since(at, marked, now))
    }

    /// Hold the database connection, so a job that needs it waits until the
    /// guard is dropped (tests racing a job against something else).
    #[cfg(test)]
    pub(crate) fn hold_connection_for_test(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap()
    }

    /// Every row's recorded import rate, oldest first (tests of the rates jobs).
    #[cfg(test)]
    pub(crate) fn import_rates_for_test(&self) -> Vec<Option<f64>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT import_rate FROM readings ORDER BY timestamp")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// Panic while holding the connection lock, poisoning it.
    #[cfg(test)]
    pub(crate) fn poison_connection_for_test(&self) {
        let _conn = self.conn.lock().unwrap();
        panic!("poison the history connection");
    }

    /// Hold the connection lock while `f` runs (tests of lock contention).
    #[cfg(test)]
    pub(crate) fn with_connection_held_for_test(&self, f: impl FnOnce()) {
        let _conn = self.conn.lock().unwrap();
        f();
    }

    /// Write the rows of every minute still open, for shutdown. Blocking.
    pub fn close_open_minutes(&self) {
        self.poll_rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .close_open();
        self.flush_poll_rows();
        self.flush_battery_health();
    }

    /// Write every queued poll row. Blocking (SQLite).
    ///
    /// The queue is taken while holding the connection lock, which serialises
    /// every write, so rows reach the database in poll order however many
    /// flushes race.
    pub fn flush_poll_rows(&self) {
        let conn = match self.conn.lock() {
            Ok(c) => c,
            Err(e) => {
                // Drop the queued rows rather than let the queue grow for the
                // rest of the process; nothing can be written anyway.
                let dropped = self
                    .poll_rows
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                tracing::warn!(
                    "History DB lock poisoned, dropped {} row(s): {e}",
                    dropped.len()
                );
                self.writes.write_failed(chrono::Utc::now().timestamp());
                return;
            }
        };
        let queued = self
            .poll_rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if queued.is_empty() {
            return;
        }
        let mut owned = self.owned_rows.lock().unwrap_or_else(|e| e.into_inner());
        let mut all_ok = true;
        for row in &queued {
            all_ok &= replace_minute_row(&conn, &mut owned, row);
        }
        let now = chrono::Utc::now().timestamp();
        if all_ok {
            // Rows queued since the take wait on, counted from when they
            // became ready; their own flush, already on its way, clears them.
            // Checked under the queue lock, which queueing a row also holds.
            let rows = self.poll_rows.lock().unwrap_or_else(|e| e.into_inner());
            self.writes.write_ok(now, rows.has_queued());
        } else {
            // A failed row is dropped, so the wait stays until a write works.
            self.writes.write_failed(now);
        }
    }

    /// Insert a snapshot as its own reading row, unbucketed. Live polls go
    /// through [`Self::queue_poll_reading`]; this is for seeding and imports.
    pub fn insert_reading(&self, snap: &InverterSnapshot) {
        let conn = match self.conn.lock() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("History DB lock poisoned: {e}");
                return;
            }
        };
        if let Err(e) = insert_reading_into(&conn, snap, &RateStamp::default(), true) {
            tracing::warn!("Failed to insert history reading: {e}");
        }
    }

    /// Return additive energy totals for the exact selected History window.
    ///
    /// One sample immediately outside each boundary is included so rolling
    /// windows can subtract/prorate a daily counter at their edges. Counter
    /// totals are preferred; raw-power integration fills only a direction
    /// whose counter produced no energy while live power demonstrably did.
    pub fn query_energy_summary(&self, window: &HistoryWindow) -> Result<EnergySummary, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("History DB lock poisoned: {e}"))?;
        let (start_ts, end_ts) = window.resolve()?;
        if start_ts >= end_ts {
            return Ok(EnergySummary::default());
        }

        const COLUMNS: &str = "timestamp, today_solar_kwh, today_charge_kwh, \
            today_discharge_kwh, today_import_kwh, today_export_kwh, \
            home_energy_today_kwh, solar_power, battery_power, grid_power, home_power";
        let read_row = |row: &rusqlite::Row<'_>| -> SqlResult<EnergySummaryRow> {
            Ok(EnergySummaryRow {
                timestamp: row.get(0)?,
                today_solar_kwh: row.get(1)?,
                today_charge_kwh: row.get(2)?,
                today_discharge_kwh: row.get(3)?,
                today_import_kwh: row.get(4)?,
                today_export_kwh: row.get(5)?,
                home_energy_today_kwh: row.get(6)?,
                solar_power: row.get(7)?,
                battery_power: row.get(8)?,
                grid_power: row.get(9)?,
                home_power: row.get(10)?,
            })
        };

        let previous_sql = format!(
            "SELECT {COLUMNS} FROM readings WHERE timestamp < ?1 ORDER BY timestamp DESC LIMIT 1"
        );
        let previous = conn
            .query_row(&previous_sql, params![start_ts], read_row)
            .optional()
            .map_err(|e| format!("Failed to query summary start boundary: {e}"))?;

        let range_sql = format!(
            "SELECT {COLUMNS} FROM readings \
             WHERE timestamp >= ?1 AND timestamp < ?2 ORDER BY timestamp"
        );
        let mut stmt = conn
            .prepare(&range_sql)
            .map_err(|e| format!("Failed to prepare energy summary query: {e}"))?;
        let in_window: Vec<EnergySummaryRow> = stmt
            .query_map(params![start_ts, end_ts], &read_row)
            .map_err(|e| format!("Energy summary query failed: {e}"))?
            .collect::<SqlResult<Vec<_>>>()
            .map_err(|e| format!("Failed to read energy summary row: {e}"))?;

        // An entirely unrecorded period must remain empty; do not interpolate
        // between two readings on opposite sides of a long offline window.
        if in_window.is_empty() {
            return Ok(EnergySummary::default());
        }

        let next_sql = format!(
            "SELECT {COLUMNS} FROM readings WHERE timestamp >= ?1 ORDER BY timestamp LIMIT 1"
        );
        let next = conn
            .query_row(&next_sql, params![end_ts], read_row)
            .optional()
            .map_err(|e| format!("Failed to query summary end boundary: {e}"))?;

        let mut rows = Vec::with_capacity(in_window.len() + 2);
        if let Some(row) = previous {
            rows.push(row);
        }
        rows.extend(in_window);
        if let Some(row) = next {
            rows.push(row);
        }

        let counter_samples = |pick: fn(&EnergySummaryRow) -> Option<f64>| {
            rows.iter()
                .filter_map(|row| pick(row).map(|value| (row.timestamp, value)))
                .collect::<Vec<_>>()
        };

        let mut summary = EnergySummary {
            solar_generated_kwh: counter_total_in_window(
                &counter_samples(|row| row.today_solar_kwh),
                start_ts,
                end_ts,
            ),
            battery_charged_kwh: counter_total_in_window(
                &counter_samples(|row| row.today_charge_kwh),
                start_ts,
                end_ts,
            ),
            battery_discharged_kwh: counter_total_in_window(
                &counter_samples(|row| row.today_discharge_kwh),
                start_ts,
                end_ts,
            ),
            grid_imported_kwh: counter_total_in_window(
                &counter_samples(|row| row.today_import_kwh),
                start_ts,
                end_ts,
            ),
            grid_exported_kwh: counter_total_in_window(
                &counter_samples(|row| row.today_export_kwh),
                start_ts,
                end_ts,
            ),
            home_consumed_kwh: counter_total_in_window(
                &counter_samples(|row| row.home_energy_today_kwh),
                start_ts,
                end_ts,
            ),
        };
        let power = power_totals_in_window(&rows, start_ts, end_ts);

        let prefer_power_when_counter_empty = |counter: &mut f64, integrated: f64| {
            if *counter <= 0.001 && integrated > 0.001 {
                *counter = integrated;
            }
        };
        prefer_power_when_counter_empty(
            &mut summary.solar_generated_kwh,
            power.solar_generated_kwh,
        );
        prefer_power_when_counter_empty(
            &mut summary.battery_charged_kwh,
            power.battery_charged_kwh,
        );
        prefer_power_when_counter_empty(
            &mut summary.battery_discharged_kwh,
            power.battery_discharged_kwh,
        );
        prefer_power_when_counter_empty(&mut summary.grid_imported_kwh, power.grid_imported_kwh);
        prefer_power_when_counter_empty(&mut summary.grid_exported_kwh, power.grid_exported_kwh);
        prefer_power_when_counter_empty(&mut summary.home_consumed_kwh, power.home_consumed_kwh);

        Ok(summary)
    }

    /// Query aggregated history data for the given fields and time range.
    ///
    /// - `range_secs`: total time window in seconds (e.g. 3600 for 1h). Ignored
    ///   when `explicit_window` is provided.
    /// - `bucket_secs`: aggregation bucket size in seconds (e.g. 300 for 5m)
    /// - `offset`: number of windows to go back (0 = most recent). Ignored
    ///   when `explicit_window` is provided.
    /// - `fields`: list of field names. Each is one of:
    ///   - a column on `readings` (or `weather_observations` for
    ///     `external_temperature`) - validated by [`is_allowed_field`]
    ///     against the SQL-injection whitelist;
    ///   - `_import_cost` / `_export_income` - the cost/income series are
    ///     routed out to `query_cost_series` by the HTTP layer
    ///     (`server/api.rs`), NOT computed here;
    ///   - `_charge_power` / `_discharge_power` / `_grid_import_power` /
    ///     `_grid_export_power` - server-derived directional series that
    ///     `AVG(CASE WHEN …)` a signed magnitude per bucket so charge
    ///     never cancels discharge (or import cancels export) inside a
    ///     wide bucket (PR #166). Routed via [`directional_sql`].
    /// - `explicit_window`: optional (start_ts, end_ts) in UTC epoch seconds.
    ///   When provided, `range_secs` and `offset` are ignored entirely.
    ///
    /// Returns a map from field name to Vec<TimePoint>. Unrecognised
    /// field names are silently skipped (no SQL is built for them), so a
    /// request that mixes known and unknown fields still succeeds for
    /// the known ones.
    pub fn query_history(
        &self,
        range_secs: i64,
        bucket_secs: i64,
        offset: i64,
        fields: &[String],
        explicit_window: Option<(i64, i64)>,
    ) -> Result<serde_json::Map<String, serde_json::Value>, String> {
        self.query_history_with_car(
            range_secs,
            bucket_secs,
            offset,
            fields,
            explicit_window,
            None,
        )
    }

    /// [`Self::query_history`] plus the derived car-charging series
    /// (`_car_power`, `_home_excl_car_power`, issue #454). Those are
    /// computed only when `car` is `Some`; without it they are skipped, like
    /// any unrecognised field, so a feature that is off adds nothing.
    pub fn query_history_with_car(
        &self,
        range_secs: i64,
        bucket_secs: i64,
        offset: i64,
        fields: &[String],
        explicit_window: Option<(i64, i64)>,
        car: Option<&car_charging::CarChargingConfig>,
    ) -> Result<serde_json::Map<String, serde_json::Value>, String> {
        validate_bucket_secs(bucket_secs)?;
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("History DB lock poisoned: {e}"))?;

        let (start_ts, end_ts) = HistoryWindow {
            range_secs,
            offset,
            explicit_window,
        }
        .resolve()?;

        let mut result = serde_json::Map::new();
        let mut energy_walk: Option<car_charging::EnergyWalk> = None;

        for field in fields {
            // Derived car-charging series (issue #454): only with a config.
            if car_charging::is_car_energy_field(field) {
                if let Some(cfg) = car {
                    // The car's and the house's series come from one pass.
                    if energy_walk.is_none() {
                        energy_walk = Some(car_charging::energy_walk(
                            &conn,
                            bucket_secs,
                            start_ts,
                            end_ts,
                            cfg,
                            &chrono::Local,
                        )?);
                    }
                    if let Some(points) = energy_walk
                        .as_ref()
                        .and_then(|walk| car_charging::energy_points(walk, field))
                    {
                        result.insert(
                            field.clone(),
                            serde_json::to_value(&points).unwrap_or(serde_json::Value::Null),
                        );
                    }
                }
                continue;
            }
            if car_charging::is_car_field(field) {
                if let Some(cfg) = car {
                    if let Some(points) =
                        car_charging::query_series(&conn, field, bucket_secs, start_ts, end_ts, cfg)
                    {
                        result.insert(
                            field.clone(),
                            serde_json::to_value(&points?).unwrap_or(serde_json::Value::Null),
                        );
                    }
                }
                continue;
            }
            // Directional power fields (`_charge_power`, `_grid_import_power`, …)
            // are derived: they average a SIGNED-SPLIT magnitude of an existing
            // column so charge/discharge (or import/export) don't cancel within a
            // bucket. They bypass the plain `is_allowed_field` column whitelist
            // via `directional_sql`, which only maps a fixed set of names to
            // constant SQL over a known column. Everything downstream (bucketing,
            // TimePoint shape) is identical to a plain aggregated field.
            let (table, value_expr, null_guard) =
                if let Some((source_col, magnitude_expr)) = directional_sql(field) {
                    (
                        "readings",
                        format!("AVG({magnitude_expr})"),
                        format!("\"{source_col}\""),
                    )
                } else {
                    if !is_allowed_field(field) {
                        continue;
                    }

                    let agg = if is_cumulative_field(field) {
                        "MAX"
                    } else {
                        "AVG"
                    };

                    let table = if is_weather_field(field) {
                        "weather_observations"
                    } else {
                        "readings"
                    };
                    // Weather observations store temperature in `temperature_c`
                    // rather than the requested field name, so the SELECT has to
                    // alias the column. Every other field shares its name with
                    // the column.
                    let select_col = if is_weather_field(field) {
                        "temperature_c".to_string()
                    } else {
                        format!("\"{field}\"")
                    };

                    (table, format!("{agg}({select_col})"), select_col)
                };

            let sql = format!(
                "SELECT \
                    ((timestamp / {bucket}) * {bucket}) * 1000 AS t_bucket, \
                    {value_expr} AS v \
                 FROM {table} \
                 WHERE timestamp >= ?1 AND timestamp < ?2 AND {null_guard} IS NOT NULL \
                 GROUP BY t_bucket \
                 ORDER BY t_bucket",
                bucket = bucket_secs,
            );

            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| format!("Failed to prepare query for {field}: {e}"))?;

            let mut points: Vec<TimePoint> = stmt
                .query_map(params![start_ts, end_ts], |row| {
                    Ok(TimePoint {
                        t: row.get(0)?,
                        v: row.get(1)?,
                    })
                })
                .map_err(|e| format!("Query failed for {field}: {e}"))?
                .filter_map(SqlResult::ok)
                .collect();

            if is_cumulative_field(field) {
                repair_cumulative_points(&mut points);
            }

            result.insert(
                field.clone(),
                serde_json::to_value(&points).unwrap_or(serde_json::Value::Null),
            );
        }

        Ok(result)
    }

    /// Cumulative cost/income series (£) for a daily energy counter over the
    /// query window: the per-kWh component plus the standing charge, summed.
    ///
    /// This is the total the History "Cost" tab plots as `_import_cost` /
    /// `_export_income`, and the total the `/api/report` summary sums. It's a
    /// thin wrapper that adds the two components returned by
    /// [`HistoryDb::query_cost_breakdown`]; see that method for the full
    /// pricing and standing-charge-step semantics.
    pub fn query_cost_series(
        &self,
        window: &HistoryWindow,
        bucket_secs: i64,
        counter_field: &str,
        tariff: &crate::settings::TariffConfig,
        flat_fallback: f64,
        standing_charge_p_per_day: f64,
    ) -> Result<Vec<TimePoint>, String> {
        validate_bucket_secs(bucket_secs)?;
        Ok(self
            .query_cost_breakdown(
                window,
                bucket_secs,
                counter_field,
                tariff,
                flat_fallback,
                standing_charge_p_per_day,
            )?
            .into_iter()
            .map(|c| TimePoint {
                t: c.t,
                v: c.energy_gbp + c.standing_gbp,
            })
            .collect())
    }

    /// Compute a cumulative cost/income **breakdown** series for a daily energy
    /// counter over the query window, priced with a time-of-use `tariff`. Each
    /// point carries the per-kWh energy component and the standing-charge
    /// component separately (see [`CostComponentPoint`]); [`Self::query_cost_series`]
    /// sums them for callers that only want the total.
    ///
    /// Why this can't reuse the aggregated (`MAX`-bucket) path: a time-of-use
    /// rate must be applied to each energy increment at the moment it actually
    /// occurred, and that resolution is destroyed by wide buckets. A 24h MAX
    /// bucket only knows the day's *total* - pricing it at one rate prices the
    /// whole day at the bucket's start-of-day rate and silently drops the
    /// evening peak, so the running total shrinks as the range widens.
    /// Likewise the local-midnight reset must be detected exactly, not
    /// inferred from a coarse bucket.
    ///
    /// So we walk the raw readings at native resolution, accumulate
    /// `energy_delta * rate(reading_time)`, and only then downsample the
    /// cumulative result to `bucket_secs` display buckets (one point per
    /// bucket, carrying the running total at the bucket's last reading). The
    /// total is therefore independent of the selected range's bucket width.
    ///
    /// `counter_field` must be `"today_import_kwh"` or `"today_export_kwh"`.
    /// `flat_fallback` is the £/kWh rate used only if the tariff lookup yields
    /// nothing (degenerate config).
    ///
    /// `standing_charge_p_per_day` is the optional daily fixed cost in
    /// pence/day for this direction. UK-style tariffs (Octopus Flux, etc.)
    /// charge a flat daily fee that does not scale with usage — without it
    /// the cumulative cost graph omits a constant and reads low by roughly
    /// the per-day amount × days covered. Unlike the per-kWh component
    /// (which grows continuously as energy is consumed), the standing
    /// charge is debited once at the **start of each local day**: the
    /// cumulative cost series steps up by `standing_charge_p_per_day / 100`
    /// (£) at each local midnight that falls within the query window. So a
    /// 7-day range with a 54.86p/day Standing Charge shows 7 visible steps
    /// in the cost graph (one per day), each of size £0.5486, layered on
    /// top of the per-kWh cost component. A value of 0 leaves the standing
    /// component at zero. See issue #131.
    pub fn query_cost_breakdown(
        &self,
        window: &HistoryWindow,
        bucket_secs: i64,
        counter_field: &str,
        tariff: &crate::settings::TariffConfig,
        flat_fallback: f64,
        standing_charge_p_per_day: f64,
    ) -> Result<Vec<CostComponentPoint>, String> {
        validate_bucket_secs(bucket_secs)?;
        // Guard the SQL identifier - only the two daily counters drive cost.
        if counter_field != "today_import_kwh" && counter_field != "today_export_kwh" {
            return Err(format!("Unsupported cost counter field: {counter_field}"));
        }

        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("History DB lock poisoned: {e}"))?;

        let (start_ts, end_ts) = window.resolve()?;

        // Negative Standing Charge clamped to 0 — it would invert the cost
        // series, which doesn't match any real UK tariff. Issue #131.
        let sc_pence = standing_charge_p_per_day.max(0.0);
        let standing_charge_gbp_per_day = sc_pence / 100.0;

        // Pre-compute the local-midnight timestamps strictly inside the
        // window. Each is where the cumulative cost graph steps up by
        // one day's worth. We do NOT seed `standing_charge_days_credited`
        // at window open — the user wants to see the step land at the
        // start of each local day, not as a one-shot offset at window
        // open. (A partial first day at window open still incurs the
        // daily fee under UK billing, but it's debited at the next
        // local midnight rather than at window open, so the graph shows
        // a single visible step per local day crossed.)
        // Only the import counter carries a standing charge, and its rows may
        // carry the charge recorded that day (issue #455) even when today's
        // setting is zero.
        let stamped_standing = counter_field == "today_import_kwh";
        let midnight_steps = if standing_charge_gbp_per_day > 0.0 || stamped_standing {
            local_midnight_steps_after(start_ts, end_ts, &chrono::Local)
        } else {
            Vec::new()
        };
        let total_days_in_window = days_in_local_window(start_ts, end_ts, &chrono::Local);

        // The rate recorded with each row (issue #455): the import rate for
        // the import counter, the export rate for the export one. NULL (a row
        // from before rates were stamped) prices at the current tariff.
        let rate_column = if stamped_standing {
            "import_rate"
        } else {
            "export_rate"
        };
        let sql = format!(
            "SELECT timestamp, \"{counter_field}\", {rate_column}, standing_charge_p_per_day \
             FROM readings \
             WHERE timestamp >= ?1 AND timestamp < ?2 AND \"{counter_field}\" IS NOT NULL \
             ORDER BY timestamp",
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| format!("Failed to prepare cost query: {e}"))?;
        let rows: Vec<CostRow> = stmt
            .query_map(params![start_ts, end_ts], |row| {
                Ok(CostRow {
                    ts: row.get::<_, i64>(0)?,
                    raw: row.get::<_, f64>(1)?,
                    rate: row
                        .get::<_, Option<f64>>(2)?
                        .filter(|r| r.is_finite() && *r >= 0.0),
                    standing_p: row
                        .get::<_, Option<f64>>(3)?
                        .filter(|p| p.is_finite())
                        .map(|p| p.max(0.0)),
                })
            })
            .map_err(|e| format!("Cost query failed: {e}"))?
            .filter_map(SqlResult::ok)
            .collect();

        // bucket_start_ms -> (per-kWh energy £, standing-charge £) at that
        // bucket's last reading. BTreeMap keeps display points sorted; both
        // components are monotonic non-decreasing so the last write per
        // bucket is its max. Kept split (rather than pre-summed) so the
        // breakdown fields and the total both come from this one walk.
        let mut buckets: std::collections::BTreeMap<i64, (f64, f64)> =
            std::collections::BTreeMap::new();
        let mut acc = 0.0_f64;
        // `baseline` is the counter value of the last *counted* reading on the
        // current day; `last_ts` is the previous reading's time (for the
        // local-day reset check and the plausibility window).
        let mut baseline: Option<f64> = None;
        let mut last_ts: Option<i64> = None;
        let mut last_reset_ts: Option<i64> = None;
        let mut recovery_peak = 0.0_f64;
        // Issue #131: number of full days of Standing Charge credited at the
        // current reading's time. Starts at 1 for the window-open day's
        // debit (UK billing convention: a partial first day still incurs
        // the full daily fee); incremented once per local midnight
        // strictly inside the window. When the window is entirely within
        // one local day and has no readings, the seed is the entire
        // Standing Charge; the user sees the open-day step at the very
        // first bucket. Each subsequent local midnight shows another
        // visible step in the cumulative cost graph.
        let mut standing_charge_days_credited: u32 = if total_days_in_window > 0 { 1 } else { 0 };
        // Issue #455: a day's standing charge is the one recorded on its rows
        // when there is one. Kept as the difference from the current setting
        // so rows with no recorded charge add exactly zero and total exactly
        // `days × today's charge`, as before.
        let mut standing_adjust_gbp = 0.0_f64;
        let standing_adjust = |recorded_p: Option<f64>| -> f64 {
            match (stamped_standing, recorded_p) {
                (true, Some(p)) => p / 100.0 - standing_charge_gbp_per_day,
                _ => 0.0,
            }
        };
        // Parse the tariff's HH:MM bounds once, not per reading (the walk can
        // cover hundreds of thousands of rows on a 1y range).
        let parsed_slots = tariff.parsed_slots();
        // A reading's rate: the one recorded with it (issue #455), else the
        // current tariff's for its minute.
        let rate_at = |ts: i64, recorded: Option<f64>| -> f64 {
            recorded.unwrap_or_else(|| {
                crate::settings::rate_for_parsed_minutes(
                    &parsed_slots,
                    local_minutes_of_day(ts, &chrono::Local),
                )
                .unwrap_or(flat_fallback)
            })
        };

        for (
            idx,
            &CostRow {
                ts,
                raw,
                rate: stamped_rate,
                standing_p: stamped_standing_p,
            },
        ) in rows.iter().enumerate()
        {
            let next_raw = rows.get(idx + 1).map(|r| r.raw);
            // Apply any standing-charge debits for local-midnight boundaries
            // that fall at or before this reading's timestamp and strictly
            // after the previous reading's timestamp (or start_ts for the
            // first reading). We do this BEFORE updating `last_ts` so the
            // step lands on the first reading of the new local day
            // (matching UK billing: Standing Charge is due at local
            // midnight, not when the next reading happens to arrive).
            let prior_ts = last_ts.unwrap_or(start_ts);
            let mut crossed = 0_u32;
            for &midnight in &midnight_steps {
                if midnight > prior_ts && midnight <= ts {
                    standing_charge_days_credited = standing_charge_days_credited.saturating_add(1);
                    crossed += 1;
                }
            }
            // The reading is on the last day it crossed into, so its recorded
            // charge is that day's; any earlier days it skipped over had no
            // readings and keep today's setting.
            if crossed > 0 {
                standing_adjust_gbp += standing_adjust(stamped_standing_p);
            }
            // The window-open day is charged as recorded on the window's
            // first reading.
            // (Only when the reading is on that day: one that crossed midnights
            // belongs to a later day, and the days before it had no readings.)
            if idx == 0 && crossed == 0 && total_days_in_window > 0 {
                standing_adjust_gbp += standing_adjust(stamped_standing_p);
            }

            match baseline {
                None => {
                    // First reading establishes the baseline. We only count
                    // energy accumulated *within* the window, so by default
                    // nothing is credited here. Exception (issue #269): when
                    // the window opens exactly at a local midnight — the
                    // "Today" / single-day ranges — the counter at the first
                    // reading is precisely the energy imported from midnight
                    // to that reading, i.e. the same short overnight gap the
                    // internal-midnight branch credits. If that gap is short,
                    // credit it at the reading's tariff slot so a day-only
                    // window matches what a multi-day window contributes for
                    // that same day. Windows that open mid-day (rolling 24h,
                    // custom date ranges) still drop it: there the counter
                    // holds pre-window energy that must not be counted.
                    let leading_gap_secs = ts - start_ts;
                    if local_minutes_of_day(start_ts, &chrono::Local) == 0
                        && leading_gap_secs > 0
                        && leading_gap_secs <= MIDNIGHT_GAP_CREDIT_THRESHOLD_SECS
                        && raw > 0.0
                    {
                        let elapsed_h = (leading_gap_secs as f64) / 3600.0;
                        let ceiling = MAX_PLAUSIBLE_POWER_KW * elapsed_h.max(1.0 / 60.0);
                        if raw <= ceiling {
                            let rate = rate_at(ts, stamped_rate);
                            acc += raw * rate;
                        }
                    }
                    baseline = Some(raw);
                    recovery_peak = raw;
                }
                Some(base) => {
                    let day_changed =
                        last_ts.is_some_and(|lt| !same_local_day(lt, ts, &chrono::Local));
                    let (delta, new_baseline) = if day_changed {
                        // Counter reset at local midnight. In continuous data
                        // the first reading of the new day is ~0, so this is
                        // a no-op. After a data gap (app or inverter offline)
                        // the first reading can already hold a chunk of the
                        // day, accumulated at unknown times.
                        //
                        // Issue #269: if the gap is short (within
                        // MIDNIGHT_GAP_CREDIT_THRESHOLD_SECS of the last
                        // pre-midnight reading), the energy is small and the
                        // reading's tariff slot is close to midnight (off-peak
                        // on most UK tariffs), so crediting it is a better
                        // approximation than dropping it — dropping it was
                        // causing cumulative undercount on multi-day windows.
                        // Long gaps still get zero credit to avoid pricing a
                        // large unknown chunk at a single rate.
                        let gap_secs = ts - last_ts.unwrap_or(ts);
                        last_reset_ts = Some(ts);
                        recovery_peak = raw;
                        if gap_secs <= MIDNIGHT_GAP_CREDIT_THRESHOLD_SECS {
                            (raw.max(0.0), raw)
                        } else {
                            (0.0, raw)
                        }
                    } else if raw >= base {
                        recovery_peak = recovery_peak.max(raw);
                        (raw - base, raw) // normal same-day increase
                    } else if accept_daily_counter_reset(
                        &mut last_reset_ts,
                        &mut recovery_peak,
                        ts,
                        base,
                        raw,
                        next_raw,
                    ) {
                        // Same-day collapse to near zero: this is the inverter's
                        // daily counter reset landing shortly after the query
                        // window opened. Treat it as a reset rather than holding
                        // yesterday's high baseline, otherwise all export/import
                        // accrued today below yesterday's total is stranded at £0.
                        (0.0, raw)
                    } else {
                        // Same-day decrease: a sensor glitch, not real negative
                        // energy. Skip it AND keep the baseline, so the later
                        // recovery back up to `base` isn't re-counted.
                        (0.0, base)
                    };

                    // Plausibility ceiling, scaled by the actual elapsed time so
                    // a data gap (app offline) doesn't trip it. Rejects a delta
                    // that would require > MAX_PLAUSIBLE_POWER_KW sustained. The
                    // floor keeps a sane ceiling for sub-minute sample spacing.
                    let elapsed_h = ((ts - last_ts.unwrap_or(ts)).max(0) as f64) / 3600.0;
                    let ceiling = MAX_PLAUSIBLE_POWER_KW * elapsed_h.max(1.0 / 60.0);

                    if delta > 0.0 && delta <= ceiling {
                        let rate = rate_at(ts, stamped_rate);
                        acc += delta * rate;
                        baseline = Some(new_baseline);
                    } else if delta <= ceiling {
                        // Zero (or reset-to-zero) delta: still advance the
                        // baseline so the day re-syncs after a reset.
                        baseline = Some(new_baseline);
                        recovery_peak = recovery_peak.max(new_baseline);
                    }
                    // delta > ceiling: implausible spike. Drop it and keep the
                    // baseline so a single corrupt reading doesn't inflate the
                    // total; the next good reading produces a re-checked delta.
                }
            }

            let bucket_ms = ((ts / bucket_secs) * bucket_secs) * 1000;
            // Issue #131: per-day Standing Charge layered on top of the
            // per-kWh component. The cost graph line steps up by exactly the
            // per-day amount at every local midnight within the window.
            let standing_charge_total = standing_charge_days_credited as f64
                * standing_charge_gbp_per_day
                + standing_adjust_gbp;
            buckets.insert(bucket_ms, (acc, standing_charge_total));
            last_ts = Some(ts);
        }

        // If we crossed one or more local-day boundaries between the last
        // reading and the window end (a quiet period with no readings past
        // the previous local midnight), still surface those standing-charge
        // steps. The standing-charge debit for the final partial day is
        // credited at its start (the midnight that opens it), so any
        // midnights strictly between `last_ts` and `end_ts` must still be
        // applied.
        if let Some(lt) = last_ts {
            for &midnight in &midnight_steps {
                if midnight > lt && midnight < end_ts {
                    standing_charge_days_credited = standing_charge_days_credited.saturating_add(1);
                }
            }
            // Emit a final bucket at end_ts so the graph shows the latest
            // standing-charge step we just credited, plus the per-kWh
            // component (which doesn't change after the last reading).
            let end_bucket_ms = ((end_ts / bucket_secs) * bucket_secs) * 1000;
            let standing_charge_total = standing_charge_days_credited as f64
                * standing_charge_gbp_per_day
                + standing_adjust_gbp;
            // The energy cost can't have moved since the last reading, but a
            // local midnight after it may have added a day's standing charge,
            // so the end bucket takes the final totals even when the last
            // reading already made it (a wide bucket holds both).
            buckets.insert(end_bucket_ms, (acc, standing_charge_total));
        }

        // Always emit at least the window-open bucket with the standing
        // charge applied — a query over a quiet stretch (no kWh activity,
        // no day boundaries crossed in readings) must still surface the
        // fixed daily cost so the user sees the contribution in the cost
        // graph, not just an empty series. Issue #131.
        if buckets.is_empty() {
            let open_bucket_ms = ((start_ts / bucket_secs) * bucket_secs) * 1000;
            // For a window with no readings, surface the cumulative
            // Standing Charge for ALL days the window covers. Each day's
            // debit lands at the start of that day (the local midnight),
            // so the first bucket carries the per-day amount for the
            // window-open day, and subsequent midnights would add more
            // (none here since there are no readings to trigger them).
            // Use `total_days_in_window` rather than
            // `standing_charge_days_credited` because the trailing logic
            // didn't run (no readings means no `last_ts` to anchor it).
            let sc = total_days_in_window as f64 * standing_charge_gbp_per_day;
            buckets.insert(open_bucket_ms, (0.0, sc));
        }

        Ok(buckets
            .into_iter()
            .map(|(t, (energy_gbp, standing_gbp))| CostComponentPoint {
                t,
                energy_gbp,
                standing_gbp,
            })
            .collect())
    }

    /// Insert one weather observation.
    ///
    /// `source` is `"current"` for live fetches or `"backfill"` for archive
    /// pulls. Both write into the same row keyed by `timestamp`; the most
    /// recent observation wins, so a live fetch that overlaps with a slow
    /// backfill naturally supersedes it.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_weather(
        &self,
        timestamp: i64,
        temperature_c: f32,
        source: &str,
        latitude: Option<f32>,
        longitude: Option<f32>,
        fetched_at: i64,
    ) {
        let conn = match self.conn.lock() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("History DB lock poisoned: {e}");
                return;
            }
        };

        if let Err(e) = conn.execute(
            "INSERT OR REPLACE INTO weather_observations \
                (timestamp, temperature_c, source, latitude, longitude, fetched_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                timestamp,
                temperature_c,
                source,
                latitude,
                longitude,
                fetched_at
            ],
        ) {
            tracing::warn!("Failed to insert weather observation: {e}");
        }
    }

    /// Return the earliest (timestamp, source) pair from `weather_observations`,
    /// or `None` if the table is empty. Used to report a "first weather data
    /// point" status to the frontend, and as the lower bound for resumption
    /// when the user disables + re-enables weather.
    pub fn earliest_weather_observation(&self) -> Option<(i64, String)> {
        let conn = self.conn.lock().ok()?;
        conn.query_row(
            "SELECT timestamp, source FROM weather_observations ORDER BY timestamp ASC LIMIT 1",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .ok()
    }

    /// Outdoor-temperature observations at or after `since_ts`, ascending.
    /// The forecast's temperature correction pairs these with the
    /// consumption profile's hourly energy (issue #528). Both live readings
    /// (15-minute) and the hourly archive backfill live in the same table;
    /// callers aggregate them into local hours.
    pub fn weather_observations_since(&self, since_ts: i64) -> Result<Vec<ForecastPoint>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("History DB lock poisoned: {e}"))?;
        let mut stmt = conn
            .prepare(
                "SELECT timestamp, temperature_c FROM weather_observations \
                 WHERE timestamp >= ?1 AND temperature_c IS NOT NULL \
                 ORDER BY timestamp ASC",
            )
            .map_err(|e| format!("Failed to prepare weather query: {e}"))?;
        let points = stmt
            .query_map(params![since_ts], |row| {
                Ok(ForecastPoint {
                    timestamp: row.get(0)?,
                    value: row.get(1)?,
                })
            })
            .map_err(|e| format!("Weather query failed: {e}"))?
            .collect::<SqlResult<Vec<_>>>()
            .map_err(|e| format!("Failed to read weather row: {e}"))?;
        Ok(points)
    }

    /// Read a `meta` table value by key (issue #283, Phase 1 — the
    /// forecast subsystem persists its calibrated performance ratio here).
    /// The `meta` table previously had no generic accessors; migrations
    /// used inline SQL.
    pub fn get_meta_value(&self, key: &str) -> Option<String> {
        let conn = self.conn.lock().ok()?;
        conn.query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .ok()
    }

    /// Like [`Self::get_meta_value`], but tells a missing key (`Ok(None)`)
    /// apart from a read that failed, for callers that must not mistake one
    /// for the other.
    pub fn try_get_meta_value(&self, key: &str) -> Result<Option<String>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("History DB lock poisoned: {e}"))?;
        conn.query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| format!("Failed to read meta {key}: {e}"))
    }

    /// Upsert a `meta` table value by key.
    pub fn set_meta_value(&self, key: &str, value: &str) -> Result<(), String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("History DB lock poisoned: {e}"))?;
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![key, value],
        )
        .map_err(|e| format!("Failed to write meta {key}: {e}"))?;
        Ok(())
    }

    /// Unix seconds of the newest reading at 100% SOC, if any (issue #426's
    /// full-charge reminder), through the partial `idx_readings_full_charge`
    /// index, so it costs nothing when no reading has reached 100%.
    pub fn last_full_charge_at(&self) -> Result<Option<i64>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("History DB lock poisoned: {e}"))?;
        conn.query_row(
            "SELECT timestamp FROM readings WHERE soc >= 100 ORDER BY timestamp DESC LIMIT 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(|e| format!("Failed to read the last full charge: {e}"))
    }

    /// Unix seconds of the oldest reading, if any.
    pub fn earliest_reading_at(&self) -> Result<Option<i64>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("History DB lock poisoned: {e}"))?;
        conn.query_row(
            "SELECT timestamp FROM readings ORDER BY timestamp ASC LIMIT 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(|e| format!("Failed to read the oldest reading: {e}"))
    }

    /// Store one Planner decision (issue #361). A row with the same
    /// `recorded_at` and `kind` is replaced.
    pub fn insert_plan_snapshot(&self, row: &PlanSnapshotRow) -> Result<(), String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("History DB lock poisoned: {e}"))?;
        conn.execute(
            "INSERT OR REPLACE INTO plan_snapshots \
             (recorded_at, kind, strategy, plan_json, forecast_json) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                row.recorded_at,
                row.kind,
                row.strategy,
                row.plan_json,
                row.forecast_json
            ],
        )
        .map_err(|e| format!("Failed to store plan snapshot: {e}"))?;
        Ok(())
    }

    /// Planner decisions with `since_ts <= recorded_at < until_ts`, oldest
    /// first.
    pub fn query_plan_snapshots(
        &self,
        since_ts: i64,
        until_ts: i64,
    ) -> Result<Vec<PlanSnapshotRow>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("History DB lock poisoned: {e}"))?;
        let mut stmt = conn
            .prepare(
                "SELECT recorded_at, kind, strategy, plan_json, forecast_json \
                 FROM plan_snapshots WHERE recorded_at >= ?1 AND recorded_at < ?2 \
                 ORDER BY recorded_at ASC, kind ASC",
            )
            .map_err(|e| format!("Failed to prepare plan snapshot query: {e}"))?;
        let rows = stmt
            .query_map(params![since_ts, until_ts], |row| {
                Ok(PlanSnapshotRow {
                    recorded_at: row.get(0)?,
                    kind: row.get(1)?,
                    strategy: row.get(2)?,
                    plan_json: row.get(3)?,
                    forecast_json: row.get(4)?,
                })
            })
            .map_err(|e| format!("Plan snapshot query failed: {e}"))?
            .collect::<SqlResult<Vec<_>>>()
            .map_err(|e| format!("Failed to read plan snapshot row: {e}"))?;
        Ok(rows)
    }

    /// Delete Planner decisions recorded before `before_ts`. Returns the
    /// number of rows removed.
    pub fn prune_plan_snapshots(&self, before_ts: i64) -> Result<usize, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("History DB lock poisoned: {e}"))?;
        conn.execute(
            "DELETE FROM plan_snapshots WHERE recorded_at < ?1",
            params![before_ts],
        )
        .map_err(|e| format!("Failed to prune plan snapshots: {e}"))
    }

    /// Batch-upsert forecast variable samples into `forecast_values`.
    /// Returns the number of rows written. All-or-nothing via a
    /// transaction so a partial fetch never leaves a half-updated
    /// forecast window.
    pub fn insert_forecast_values(&self, rows: &[ForecastValueRow]) -> Result<usize, String> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|e| format!("History DB lock poisoned: {e}"))?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let mut written = 0usize;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT OR REPLACE INTO forecast_values \
                     (timestamp, variable, value, source, fetched_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .map_err(|e| format!("Failed to prepare forecast insert: {e}"))?;
            for row in rows {
                written += stmt
                    .execute(params![
                        row.timestamp,
                        row.variable,
                        row.value,
                        row.source,
                        row.fetched_at
                    ])
                    .map_err(|e| format!("Failed to insert forecast value: {e}"))?;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        if written > 0 {
            *self.forecast_stored.lock() =
                Some((chrono::Utc::now().timestamp(), std::time::Instant::now()));
        }
        Ok(written)
    }

    /// Read one stored forecast series — samples for `variable` from
    /// `source` with `since_ts <= timestamp < until_ts`, ascending.
    pub fn query_forecast_series(
        &self,
        variable: &str,
        source: &str,
        since_ts: i64,
        until_ts: i64,
    ) -> Result<Vec<ForecastPoint>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("History DB lock poisoned: {e}"))?;
        let mut stmt = conn
            .prepare(
                "SELECT timestamp, value FROM forecast_values \
                 WHERE variable = ?1 AND source = ?2 AND timestamp >= ?3 AND timestamp < ?4 \
                 ORDER BY timestamp ASC",
            )
            .map_err(|e| format!("Failed to prepare forecast series query: {e}"))?;
        let points = stmt
            .query_map(params![variable, source, since_ts, until_ts], |row| {
                Ok(ForecastPoint {
                    timestamp: row.get(0)?,
                    value: row.get(1)?,
                })
            })
            .map_err(|e| format!("Forecast series query failed: {e}"))?
            .collect::<SqlResult<Vec<_>>>()
            .map_err(|e| format!("Failed to read forecast series row: {e}"))?;
        Ok(points)
    }

    /// Return the newest fetch timestamp for a stored forecast series in the
    /// requested forecast-time range.
    pub fn latest_forecast_fetched_at(
        &self,
        variable: &str,
        source: &str,
        since_ts: i64,
        until_ts: i64,
    ) -> Result<Option<i64>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("History DB lock poisoned: {e}"))?;
        conn.query_row(
            "SELECT MAX(fetched_at) FROM forecast_values \
             WHERE variable = ?1 AND source = ?2 AND timestamp >= ?3 AND timestamp < ?4",
            params![variable, source, since_ts, until_ts],
            |row| row.get(0),
        )
        .map_err(|e| format!("Forecast fetch timestamp query failed: {e}"))
    }

    /// Raw cumulative home-consumption counter samples since `since_ts`
    /// (issue #283, Phase 1) — input to the consumption profile fit.
    /// Each row carries the effective counter value with the same
    /// precedence `query_energy_summary` uses: `home_energy_today_kwh`
    /// when present, else `today_consumption_kwh`.
    pub fn consumption_counter_rows_since(
        &self,
        since_ts: i64,
    ) -> Result<Vec<crate::forecast::consumption::ConsumptionCounterRow>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("History DB lock poisoned: {e}"))?;
        let mut stmt = conn
            .prepare(
                "SELECT timestamp, home_energy_today_kwh, today_consumption_kwh \
                 FROM readings WHERE timestamp >= ?1 \
                 AND (home_energy_today_kwh > 0 OR today_consumption_kwh > 0) \
                 ORDER BY timestamp ASC",
            )
            .map_err(|e| format!("Failed to prepare consumption rows query: {e}"))?;
        let rows = stmt
            .query_map(params![since_ts], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<f64>>(1)?,
                    row.get::<_, Option<f64>>(2)?,
                ))
            })
            .map_err(|e| format!("Consumption rows query failed: {e}"))?
            .collect::<SqlResult<Vec<_>>>()
            .map_err(|e| format!("Failed to read consumption rows row: {e}"))?;

        // Precedence mirrors query_energy_summary: home_energy_today_kwh
        // wins when it carries a value. The snapshot counters are plain
        // f32 (never NULL in the DB), so "carries a value" is `> 0` — a
        // dongle that hasn't reported the counter writes 0. The cost is
        // that a genuinely-zero midnight-reset reading is dropped; the
        // first positive sample of the day still anchors the profile.
        Ok(rows
            .into_iter()
            .map(|(timestamp, home, fallback)| {
                let kwh = match (home, fallback) {
                    (Some(h), _) if h > 0.0 => Some(h),
                    (_, Some(f)) if f > 0.0 => Some(f),
                    _ => None,
                };
                crate::forecast::consumption::ConsumptionCounterRow { timestamp, kwh }
            })
            .collect())
    }

    /// Actual solar generation grouped by local day for the
    /// performance-ratio calibration (issue #283, Phase 0). See
    /// [`DailySolarTotal`] for the grouping rules; only days with at
    /// least one reading carrying `today_solar_kwh > 0` are returned.
    pub fn daily_solar_totals_since(&self, since_ts: i64) -> Result<Vec<DailySolarTotal>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("History DB lock poisoned: {e}"))?;
        let mut stmt = conn
            .prepare(
                "SELECT strftime('%Y-%m-%d', timestamp, 'unixepoch', 'localtime') AS day, \
                        MAX(today_solar_kwh) AS kwh, \
                        COUNT(DISTINCT strftime('%H', timestamp, 'unixepoch', 'localtime')) AS hours \
                 FROM readings WHERE timestamp >= ?1 AND today_solar_kwh > 0 \
                 GROUP BY day ORDER BY day ASC",
            )
            .map_err(|e| format!("Failed to prepare daily solar totals query: {e}"))?;
        let rows = stmt
            .query_map(params![since_ts], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, f64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| format!("Daily solar totals query failed: {e}"))?
            .collect::<SqlResult<Vec<_>>>()
            .map_err(|e| format!("Failed to read daily solar totals row: {e}"))?;

        let mut totals = Vec::with_capacity(rows.len());
        for (day, kwh, hours) in rows {
            let Ok(date) = chrono::NaiveDate::parse_from_str(&day, "%Y-%m-%d") else {
                // A day key we can't parse shouldn't exist; skip rather
                // than fail the whole calibration input.
                continue;
            };
            totals.push(DailySolarTotal {
                date,
                kwh,
                hours_covered: u32::try_from(hours).unwrap_or(0),
            });
        }
        Ok(totals)
    }

    /// Upsert an Octopus response page atomically. Re-fetching a recent
    /// overlap replaces late corrections without duplicating intervals.
    pub fn upsert_octopus_consumption(
        &self,
        rows: &[OctopusConsumptionRow],
        fetched_at: i64,
    ) -> Result<usize, String> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|e| format!("History DB lock poisoned: {e}"))?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO octopus_consumption
                 (meter_kind, meter_point, meter_serial, interval_start, interval_end, consumption, fetched_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(meter_kind, meter_point, meter_serial, interval_start)
                 DO UPDATE SET interval_end=excluded.interval_end,
                               consumption=excluded.consumption,
                               fetched_at=excluded.fetched_at",
            ).map_err(|e| e.to_string())?;
            for row in rows {
                stmt.execute(params![
                    row.meter_kind,
                    row.meter_point,
                    row.meter_serial,
                    row.interval_start,
                    row.interval_end,
                    row.consumption,
                    fetched_at,
                ])
                .map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(rows.len())
    }

    pub fn upsert_octopus_tariff_prices(
        &self,
        rows: &[OctopusTariffPriceRow],
    ) -> Result<usize, String> {
        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO octopus_tariff_prices
                 (meter_kind, meter_point, tariff_code, valid_from, valid_to, value_inc_vat, rate_type)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(meter_kind, meter_point, tariff_code, valid_from, rate_type)
                 DO UPDATE SET valid_to=excluded.valid_to, value_inc_vat=excluded.value_inc_vat",
            ).map_err(|e| e.to_string())?;
            for row in rows {
                stmt.execute(params![
                    row.meter_kind,
                    row.meter_point,
                    row.tariff_code,
                    row.valid_from,
                    row.valid_to,
                    row.value_inc_vat,
                    row.rate_type,
                ])
                .map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(rows.len())
    }

    pub fn has_octopus_tariff_prices(
        &self,
        meter_kind: &str,
        meter_point: &str,
        tariff_code: &str,
        rate_type: &str,
    ) -> bool {
        let Ok(conn) = self.conn.lock() else {
            return false;
        };
        conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM octopus_tariff_prices
                WHERE meter_kind=?1 AND meter_point=?2 AND tariff_code=?3 AND rate_type=?4
             )",
            params![meter_kind, meter_point, tariff_code, rate_type],
            |row| row.get(0),
        )
        .unwrap_or(false)
    }

    /// Build tariff-aware supplier totals and calendar summaries. Electricity
    /// and kWh gas interval values are multiplied by the VAT-inclusive rate
    /// active at the interval start. Standing charges are applied once per
    /// active meter point per Europe/London calendar day.
    pub fn query_octopus_billing(
        &self,
        start_ts: i64,
        end_ts: i64,
        gas_is_kwh: bool,
        economy7_start_minutes: u16,
        economy7_end_minutes: u16,
    ) -> Result<OctopusBillingReport, String> {
        use chrono_tz::Europe::London;
        use std::collections::{BTreeMap, HashMap};

        if start_ts >= end_ts {
            return Err("invalid Octopus billing window".to_string());
        }

        fn fresh(gas_is_kwh: bool) -> OctopusBillingSummary {
            OctopusBillingSummary {
                gas_energy_cost_gbp: gas_is_kwh.then_some(0.0),
                gas_total_cost_gbp: gas_is_kwh.then_some(0.0),
                net_cost_gbp: gas_is_kwh.then_some(0.0),
                pricing_complete: true,
                ..Default::default()
            }
        }
        fn period_keys(ts: i64) -> Result<(String, String, String), String> {
            let utc = chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0)
                .ok_or_else(|| "invalid Octopus billing timestamp".to_string())?;
            let local = utc.with_timezone(&chrono_tz::Europe::London);
            Ok((
                format!(
                    "{:04}-{:02}-{:02}",
                    local.year(),
                    local.month(),
                    local.day()
                ),
                format!("{:04}-{:02}", local.year(), local.month()),
                format!("{:04}", local.year()),
            ))
        }
        fn billable_kwh(usage: f64) -> f64 {
            // Octopus bills each interval after rounding kWh to 2dp using
            // round-half-to-even (0.025 -> 0.02, 0.015 -> 0.02).
            (usage * 100.0).round_ties_even() / 100.0
        }
        fn finalize(summary: &mut OctopusBillingSummary, gas_is_kwh: bool) {
            summary.electricity_total_cost_gbp =
                summary.electricity_energy_cost_gbp + summary.electricity_standing_cost_gbp;
            if gas_is_kwh {
                let gas =
                    summary.gas_energy_cost_gbp.unwrap_or(0.0) + summary.gas_standing_cost_gbp;
                summary.gas_total_cost_gbp = Some(gas);
                summary.net_cost_gbp =
                    Some(summary.electricity_total_cost_gbp + gas - summary.export_income_gbp);
            }
        }

        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        let mut totals = fresh(gas_is_kwh);
        let mut daily: BTreeMap<String, OctopusBillingSummary> = BTreeMap::new();
        let mut monthly: BTreeMap<String, OctopusBillingSummary> = BTreeMap::new();
        let mut yearly: BTreeMap<String, OctopusBillingSummary> = BTreeMap::new();

        let mut stmt = conn
            .prepare(
                "SELECT c.meter_kind, c.interval_start, c.consumption,
                    (SELECT p.value_inc_vat FROM octopus_tariff_prices p
                     WHERE p.meter_kind=c.meter_kind AND p.meter_point=c.meter_point
                       AND p.rate_type='standard' AND p.valid_from <= c.interval_start
                       AND (p.valid_to IS NULL OR p.valid_to > c.interval_start)
                     ORDER BY p.valid_from DESC LIMIT 1) AS standard_rate,
                    (SELECT p.value_inc_vat FROM octopus_tariff_prices p
                     WHERE p.meter_kind=c.meter_kind AND p.meter_point=c.meter_point
                       AND p.rate_type='day' AND p.valid_from <= c.interval_start
                       AND (p.valid_to IS NULL OR p.valid_to > c.interval_start)
                     ORDER BY p.valid_from DESC LIMIT 1) AS day_rate,
                    (SELECT p.value_inc_vat FROM octopus_tariff_prices p
                     WHERE p.meter_kind=c.meter_kind AND p.meter_point=c.meter_point
                       AND p.rate_type='night' AND p.valid_from <= c.interval_start
                       AND (p.valid_to IS NULL OR p.valid_to > c.interval_start)
                     ORDER BY p.valid_from DESC LIMIT 1) AS night_rate,
                    (SELECT p.tariff_code FROM octopus_tariff_prices p
                     WHERE p.meter_kind=c.meter_kind AND p.meter_point=c.meter_point
                       AND p.rate_type IN ('day', 'night') AND p.valid_from <= c.interval_start
                       AND (p.valid_to IS NULL OR p.valid_to > c.interval_start)
                     ORDER BY p.valid_from DESC LIMIT 1) AS night_tariff_code
             FROM octopus_consumption c
             WHERE c.interval_start >= ?1 AND c.interval_start < ?2
             ORDER BY c.interval_start",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![start_ts, end_ts], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, f64>(2)?,
                    row.get::<_, Option<f64>>(3)?,
                    row.get::<_, Option<f64>>(4)?,
                    row.get::<_, Option<f64>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            })
            .map_err(|e| e.to_string())?;

        for row in rows {
            let (kind, ts, usage, standard_rate, day_rate, night_rate, night_tariff_code) =
                row.map_err(|e| e.to_string())?;
            // The night hours belong to the tariff: Intelligent Octopus Go's
            // are fixed, everything else uses the Economy 7 window.
            let (night_start, night_end) = crate::octopus_tariff::night_window_for(
                night_tariff_code.as_deref().unwrap_or(""),
                (economy7_start_minutes, economy7_end_minutes),
            );
            let utc = chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0)
                .ok_or_else(|| "invalid Octopus interval timestamp".to_string())?;
            let local = utc.with_timezone(&London);
            let minute = (local.hour() * 60 + local.minute()) as u16;
            let in_night_window =
                crate::octopus_tariff::in_night_window(minute, (night_start, night_end));
            let rate = standard_rate.or(if in_night_window {
                night_rate
            } else {
                day_rate
            });
            let (day, month, year) = period_keys(ts)?;
            for summary in [
                &mut totals,
                daily.entry(day).or_insert_with(|| fresh(gas_is_kwh)),
                monthly.entry(month).or_insert_with(|| fresh(gas_is_kwh)),
                yearly.entry(year).or_insert_with(|| fresh(gas_is_kwh)),
            ] {
                match kind.as_str() {
                    "electricity_import" => {
                        summary.electricity_import_kwh += usage;
                        if let Some(rate) = rate {
                            summary.electricity_energy_cost_gbp +=
                                billable_kwh(usage) * rate / 100.0;
                        } else if usage > 0.0 {
                            summary.pricing_complete = false;
                        }
                    }
                    "electricity_export" => {
                        summary.electricity_export_kwh += usage;
                        if let Some(rate) = rate {
                            summary.export_income_gbp += billable_kwh(usage) * rate / 100.0;
                        } else if usage > 0.0 {
                            summary.pricing_complete = false;
                        }
                    }
                    "gas" => {
                        summary.gas_usage += usage;
                        if gas_is_kwh {
                            if let Some(rate) = rate {
                                *summary.gas_energy_cost_gbp.get_or_insert(0.0) +=
                                    billable_kwh(usage) * rate / 100.0;
                            } else if usage > 0.0 {
                                summary.pricing_complete = false;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Load standing-charge periods once, then choose the newest active
        // period per meter point for each UK-local day. This avoids double
        // charging where adjacent tariff records overlap at a boundary.
        let mut standing_stmt = conn
            .prepare(
                "SELECT meter_kind, meter_point, valid_from, valid_to, value_inc_vat
             FROM octopus_tariff_prices
             WHERE rate_type='standing' AND valid_from < ?2
               AND (valid_to IS NULL OR valid_to > ?1)",
            )
            .map_err(|e| e.to_string())?;
        let standing_rows: Vec<(String, String, i64, Option<i64>, f64)> = standing_stmt
            .query_map(params![start_ts, end_ts], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;

        let start_utc = chrono::DateTime::<chrono::Utc>::from_timestamp(start_ts, 0)
            .ok_or_else(|| "invalid billing start".to_string())?;
        let end_utc = chrono::DateTime::<chrono::Utc>::from_timestamp(end_ts - 1, 0)
            .ok_or_else(|| "invalid billing end".to_string())?;
        let mut date = start_utc.with_timezone(&London).date_naive();
        let end_date = end_utc.with_timezone(&London).date_naive();
        while date <= end_date {
            let noon = London
                .from_local_datetime(&date.and_hms_opt(12, 0, 0).unwrap())
                .single()
                .ok_or_else(|| "invalid UK billing date".to_string())?
                .timestamp();
            if noon >= start_ts && noon < end_ts {
                let mut active: HashMap<(String, String), (i64, f64)> = HashMap::new();
                for (kind, point, valid_from, valid_to, value) in &standing_rows {
                    if *valid_from <= noon && valid_to.is_none_or(|to| to > noon) {
                        let key = (kind.clone(), point.clone());
                        let replace = active
                            .get(&key)
                            .is_none_or(|(current_from, _)| *valid_from > *current_from);
                        if replace {
                            active.insert(key, (*valid_from, *value));
                        }
                    }
                }
                let (day, month, year) = period_keys(noon)?;
                for ((kind, _), (_, pence)) in active {
                    for summary in [
                        &mut totals,
                        daily
                            .entry(day.clone())
                            .or_insert_with(|| fresh(gas_is_kwh)),
                        monthly
                            .entry(month.clone())
                            .or_insert_with(|| fresh(gas_is_kwh)),
                        yearly
                            .entry(year.clone())
                            .or_insert_with(|| fresh(gas_is_kwh)),
                    ] {
                        match kind.as_str() {
                            "electricity_import" => {
                                summary.electricity_standing_cost_gbp += pence / 100.0;
                            }
                            "gas" => summary.gas_standing_cost_gbp += pence / 100.0,
                            _ => {}
                        }
                    }
                }
            }
            date = date
                .succ_opt()
                .ok_or_else(|| "billing date overflow".to_string())?;
        }

        finalize(&mut totals, gas_is_kwh);
        for summary in daily.values_mut() {
            finalize(summary, gas_is_kwh);
        }
        for summary in monthly.values_mut() {
            finalize(summary, gas_is_kwh);
        }
        for summary in yearly.values_mut() {
            finalize(summary, gas_is_kwh);
        }

        Ok(OctopusBillingReport {
            totals,
            daily: daily
                .into_iter()
                .map(|(period, summary)| OctopusBillingPeriod { period, summary })
                .collect(),
            monthly: monthly
                .into_iter()
                .map(|(period, summary)| OctopusBillingPeriod { period, summary })
                .collect(),
            yearly: yearly
                .into_iter()
                .map(|(period, summary)| OctopusBillingPeriod { period, summary })
                .collect(),
            gas_cost_available: gas_is_kwh,
        })
    }

    /// Compare supplier half-hour totals with the inverter's daily import and
    /// export counters, while also reporting missing supplier intervals.
    pub fn query_octopus_comparison(
        &self,
        start_ts: i64,
        end_ts: i64,
    ) -> Result<OctopusComparisonReport, String> {
        use chrono_tz::Europe::London;
        use std::collections::{BTreeMap, HashMap, HashSet};

        if start_ts >= end_ts {
            return Err("invalid Octopus comparison window".to_string());
        }

        #[derive(Default)]
        struct DayData {
            import_kwh: Option<f64>,
            export_kwh: Option<f64>,
            import_intervals: HashSet<i64>,
            export_intervals: HashSet<i64>,
            gas_intervals: HashSet<i64>,
            hem_import_kwh: Option<f64>,
            hem_export_kwh: Option<f64>,
        }

        fn local_date(ts: i64) -> Result<chrono::NaiveDate, String> {
            chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0)
                .map(|dt| dt.with_timezone(&London).date_naive())
                .ok_or_else(|| "invalid comparison timestamp".to_string())
        }

        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        let mut days: BTreeMap<chrono::NaiveDate, DayData> = BTreeMap::new();
        let mut date = local_date(start_ts)?;
        let end_date = local_date(end_ts - 1)?;
        while date <= end_date {
            days.insert(date, DayData::default());
            date = date
                .succ_opt()
                .ok_or_else(|| "comparison date overflow".to_string())?;
        }

        let mut supplier_stmt = conn
            .prepare(
                "SELECT meter_kind, interval_start, consumption
                 FROM octopus_consumption
                 WHERE interval_start >= ?1 AND interval_start < ?2
                 ORDER BY interval_start",
            )
            .map_err(|e| e.to_string())?;
        let supplier_rows = supplier_stmt
            .query_map(params![start_ts, end_ts], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, f64>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for row in supplier_rows {
            let (kind, ts, consumption) = row.map_err(|e| e.to_string())?;
            let day = days.entry(local_date(ts)?).or_default();
            match kind.as_str() {
                "electricity_import" => {
                    *day.import_kwh.get_or_insert(0.0) += consumption;
                    day.import_intervals.insert(ts);
                }
                "electricity_export" => {
                    *day.export_kwh.get_or_insert(0.0) += consumption;
                    day.export_intervals.insert(ts);
                }
                "gas" => {
                    day.gas_intervals.insert(ts);
                }
                _ => {}
            }
        }

        let mut hem_stmt = conn
            .prepare(
                "SELECT timestamp, today_import_kwh, today_export_kwh
                 FROM readings
                 WHERE timestamp >= ?1 AND timestamp < ?2
                 ORDER BY timestamp",
            )
            .map_err(|e| e.to_string())?;
        let hem_rows = hem_stmt
            .query_map(params![start_ts, end_ts], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<f64>>(1)?,
                    row.get::<_, Option<f64>>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for row in hem_rows {
            let (ts, import, export) = row.map_err(|e| e.to_string())?;
            let day = days.entry(local_date(ts)?).or_default();
            if let Some(value) = import.filter(|v| v.is_finite() && *v >= 0.0) {
                day.hem_import_kwh = Some(day.hem_import_kwh.unwrap_or(0.0).max(value));
            }
            if let Some(value) = export.filter(|v| v.is_finite() && *v >= 0.0) {
                day.hem_export_kwh = Some(day.hem_export_kwh.unwrap_or(0.0).max(value));
            }
        }

        // A sync cursor marks the earliest instant currently imported for a
        // stream. Do not call not-yet-backfilled history "missing".
        let mut stream_start: HashMap<String, i64> = HashMap::new();
        let mut cursor_stmt = conn
            .prepare("SELECT stream_key, backfill_before FROM octopus_sync_cursors")
            .map_err(|e| e.to_string())?;
        let cursors = cursor_stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|e| e.to_string())?;
        for row in cursors {
            let (key, earliest) = row.map_err(|e| e.to_string())?;
            if let Some((kind, _)) = key.split_once(':') {
                stream_start
                    .entry(kind.to_string())
                    .and_modify(|current| *current = (*current).min(earliest))
                    .or_insert(earliest);
            }
        }

        let day_bounds = |date: chrono::NaiveDate| -> Result<(i64, i64), String> {
            let start = London
                .from_local_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
                .earliest()
                .ok_or_else(|| "invalid comparison day start".to_string())?
                .timestamp();
            let next = London
                .from_local_datetime(
                    &date
                        .succ_opt()
                        .ok_or_else(|| "comparison date overflow".to_string())?
                        .and_hms_opt(0, 0, 0)
                        .unwrap(),
                )
                .earliest()
                .ok_or_else(|| "invalid comparison day end".to_string())?
                .timestamp();
            Ok((start, next))
        };
        let expected_for_day = |date: chrono::NaiveDate, kind: &str| -> Result<u32, String> {
            let Some(active_from) = stream_start.get(kind).copied() else {
                return Ok(0);
            };
            let (start, next) = day_bounds(date)?;
            let covered_start = start.max(start_ts).max(active_from);
            let covered_end = next.min(end_ts);
            Ok(((covered_end - covered_start).max(0) / 1800) as u32)
        };

        let mut totals = OctopusComparisonTotals::default();
        let mut output = Vec::with_capacity(days.len());
        for (date, data) in days {
            let expected_import = expected_for_day(date, "electricity_import")?;
            let expected_export = expected_for_day(date, "electricity_export")?;
            let expected_gas = expected_for_day(date, "gas")?;
            let import_intervals = data.import_intervals.len() as u32;
            let export_intervals = data.export_intervals.len() as u32;
            let gas_intervals = data.gas_intervals.len() as u32;
            // A daily cumulative inverter counter cannot be compared with a
            // clipped supplier day: its value already includes energy before
            // the query boundary. Only expose HEM values for complete UK days.
            let (day_start, day_end) = day_bounds(date)?;
            let full_day = day_start >= start_ts && day_end <= end_ts;
            let hem_import_kwh = full_day.then_some(data.hem_import_kwh).flatten();
            let hem_export_kwh = full_day.then_some(data.hem_export_kwh).flatten();
            let import_difference = data
                .import_kwh
                .zip(hem_import_kwh)
                .map(|(octopus, hem)| hem - octopus);
            let export_difference = data
                .export_kwh
                .zip(hem_export_kwh)
                .map(|(octopus, hem)| hem - octopus);
            let percent = |difference: Option<f64>, octopus: Option<f64>| {
                difference.zip(octopus).and_then(|(difference, octopus)| {
                    (octopus.abs() > f64::EPSILON).then_some(difference / octopus * 100.0)
                })
            };

            if let (Some(octopus), Some(hem)) = (data.import_kwh, hem_import_kwh) {
                totals.octopus_import_kwh += octopus;
                totals.hem_import_kwh += hem;
            }
            if let (Some(octopus), Some(hem)) = (data.export_kwh, hem_export_kwh) {
                totals.octopus_export_kwh += octopus;
                totals.hem_export_kwh += hem;
            }
            totals.expected_import_intervals += expected_import;
            totals.import_intervals += import_intervals;
            totals.expected_export_intervals += expected_export;
            totals.export_intervals += export_intervals;
            totals.expected_gas_intervals += expected_gas;
            totals.gas_intervals += gas_intervals;

            output.push(OctopusComparisonDay {
                date: date.format("%Y-%m-%d").to_string(),
                octopus_import_kwh: data.import_kwh,
                hem_import_kwh,
                import_difference_kwh: import_difference,
                import_difference_percent: percent(import_difference, data.import_kwh),
                octopus_export_kwh: data.export_kwh,
                hem_export_kwh,
                export_difference_kwh: export_difference,
                export_difference_percent: percent(export_difference, data.export_kwh),
                expected_import_intervals: expected_import,
                import_intervals,
                missing_import_intervals: expected_import.saturating_sub(import_intervals),
                expected_export_intervals: expected_export,
                export_intervals,
                missing_export_intervals: expected_export.saturating_sub(export_intervals),
                expected_gas_intervals: expected_gas,
                gas_intervals,
                missing_gas_intervals: expected_gas.saturating_sub(gas_intervals),
            });
        }
        totals.import_difference_kwh = totals.hem_import_kwh - totals.octopus_import_kwh;
        totals.export_difference_kwh = totals.hem_export_kwh - totals.octopus_export_kwh;
        totals.missing_import_intervals = totals
            .expected_import_intervals
            .saturating_sub(totals.import_intervals);
        totals.missing_export_intervals = totals
            .expected_export_intervals
            .saturating_sub(totals.export_intervals);
        totals.missing_gas_intervals = totals
            .expected_gas_intervals
            .saturating_sub(totals.gas_intervals);

        Ok(OctopusComparisonReport {
            totals,
            days: output,
            import_stream_available: stream_start.contains_key("electricity_import"),
            export_stream_available: stream_start.contains_key("electricity_export"),
            gas_stream_available: stream_start.contains_key("gas"),
        })
    }

    pub fn octopus_sync_cursor(&self, stream_key: &str) -> Option<(i64, bool)> {
        let conn = self.conn.lock().ok()?;
        conn.query_row(
            "SELECT backfill_before, complete FROM octopus_sync_cursors WHERE stream_key=?1",
            [stream_key],
            |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)),
        )
        .ok()
    }

    pub fn set_octopus_sync_cursor(
        &self,
        stream_key: &str,
        backfill_before: i64,
        complete: bool,
    ) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT INTO octopus_sync_cursors (stream_key, backfill_before, complete)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(stream_key) DO UPDATE SET
                 backfill_before=excluded.backfill_before, complete=excluded.complete",
            params![stream_key, backfill_before, i64::from(complete)],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Return the newest supplier interval end for one Octopus stream.
    /// Used to seed forward-sync cursors for databases created before those
    /// cursors were introduced.
    pub fn latest_octopus_interval_end(
        &self,
        meter_kind: &str,
        meter_point: &str,
        meter_serial: &str,
    ) -> Option<i64> {
        let conn = self.conn.lock().ok()?;
        conn.query_row(
            "SELECT MAX(interval_end)
             FROM octopus_consumption
             WHERE meter_kind=?1 AND meter_point=?2 AND meter_serial=?3",
            params![meter_kind, meter_point, meter_serial],
            |row| row.get(0),
        )
        .ok()
    }

    /// Advance through locally stored supplier intervals from a known
    /// contiguous end, stopping at the first gap. The returned value is the
    /// furthest end that remains contiguous with `start_ts`.
    pub fn octopus_contiguous_interval_end(
        &self,
        meter_kind: &str,
        meter_point: &str,
        meter_serial: &str,
        start_ts: i64,
        end_ts: i64,
    ) -> Option<i64> {
        if start_ts >= end_ts {
            return Some(start_ts);
        }
        let conn = self.conn.lock().ok()?;
        let mut stmt = conn
            .prepare(
                "SELECT interval_start, interval_end
                 FROM octopus_consumption
                 WHERE meter_kind=?1 AND meter_point=?2 AND meter_serial=?3
                   AND interval_end > ?4 AND interval_start < ?5
                 ORDER BY interval_start, interval_end",
            )
            .ok()?;
        let rows = stmt
            .query_map(
                params![meter_kind, meter_point, meter_serial, start_ts, end_ts],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .ok()?;
        let mut cursor = start_ts;
        let mut advanced = false;
        for row in rows.flatten() {
            let (interval_start, interval_end) = row;
            if interval_start > cursor {
                break;
            }
            if interval_end > cursor {
                cursor = interval_end.min(end_ts);
                advanced = true;
            }
        }
        advanced.then_some(cursor)
    }

    /// Sum supplier intervals into fixed display buckets. Values are kept in
    /// the units reported by Octopus; gas may therefore be kWh or m³.
    pub fn query_octopus_consumption(
        &self,
        start_ts: i64,
        end_ts: i64,
        bucket_secs: i64,
    ) -> Result<std::collections::HashMap<String, Vec<TimePoint>>, String> {
        validate_bucket_secs(bucket_secs)?;
        if start_ts >= end_ts {
            return Err("invalid Octopus history window".to_string());
        }
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT meter_kind,
                    (?1 + ((interval_start - ?1) / ?3) * ?3) AS bucket,
                    SUM(consumption)
             FROM octopus_consumption
             WHERE interval_start >= ?1 AND interval_start < ?2
             GROUP BY meter_kind, bucket
             ORDER BY bucket ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![start_ts, end_ts, bucket_secs], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, f64>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        let mut out = std::collections::HashMap::new();
        for row in rows {
            let (kind, timestamp, value) = row.map_err(|e| e.to_string())?;
            out.entry(kind).or_insert_with(Vec::new).push(TimePoint {
                t: timestamp * 1000,
                v: value,
            });
        }
        Ok(out)
    }

    pub fn octopus_bounds(&self) -> Option<(i64, i64)> {
        let conn = self.conn.lock().ok()?;
        conn.query_row(
            "SELECT MIN(interval_start), MAX(interval_end) FROM octopus_consumption",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok()
    }

    /// Fetch all readings for a given local date (midnight-to-midnight).
    /// Returns rows ordered by timestamp ascending.
    pub fn get_readings_for_date(
        &self,
        date: chrono::NaiveDate,
    ) -> Result<Vec<crate::alerts::report::ReadingRow>, String> {
        self.get_readings_for_date_with_car(date, None)
    }

    /// [`Self::get_readings_for_date`] with each row's `car_power` filled in
    /// (issue #454) when a car-charging config is given: a polled charger's
    /// measured power for the minute, else the estimate, from the same reader
    /// History uses. `None` leaves `car_power` empty and the query as it was.
    pub fn get_readings_for_date_with_car(
        &self,
        date: chrono::NaiveDate,
        car: Option<&car_charging::CarChargingConfig>,
    ) -> Result<Vec<crate::alerts::report::ReadingRow>, String> {
        let local_tz = chrono::Local;
        let midnight_start = match local_tz
            .from_local_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
            .earliest()
        {
            Some(dt) => dt,
            None => return Ok(Vec::new()),
        };
        let next_day = date
            .checked_add_signed(chrono::Duration::days(1))
            .unwrap_or(date);
        let midnight_end = match local_tz
            .from_local_datetime(&next_day.and_hms_opt(0, 0, 0).unwrap())
            .earliest()
        {
            Some(dt) => dt,
            None => return Ok(Vec::new()),
        };

        let start_ts = midnight_start.timestamp();
        let end_ts = midnight_end.timestamp();

        let conn = self
            .conn
            .lock()
            .map_err(|e| format!("History DB lock poisoned: {e}"))?;

        if let Some(cfg) = car {
            return car_charging::report_rows(&conn, start_ts, end_ts, cfg);
        }
        let mut stmt = conn
            .prepare(
                "SELECT timestamp, solar_power, pv1_power, pv2_power, \
                 battery_power, grid_power, home_power, soc \
                 FROM readings \
                 WHERE timestamp >= ?1 AND timestamp < ?2 \
                 ORDER BY timestamp",
            )
            .map_err(|e| format!("Failed to prepare query: {e}"))?;
        let rows = stmt
            .query_map(rusqlite::params![start_ts, end_ts], |row| {
                Ok(crate::alerts::report::ReadingRow {
                    timestamp: row.get(0)?,
                    solar_power: row.get::<_, Option<f64>>(1)?.map(|v| v as i32),
                    pv1_power: row.get::<_, Option<f64>>(2)?.map(|v| v as i32),
                    pv2_power: row.get::<_, Option<f64>>(3)?.map(|v| v as i32),
                    battery_power: row.get::<_, Option<f64>>(4)?.map(|v| v as i32),
                    grid_power: row.get::<_, Option<f64>>(5)?.map(|v| v as i32),
                    home_power: row.get::<_, Option<f64>>(6)?.map(|v| v as i32),
                    soc: row.get::<_, Option<f64>>(7)?.map(|v| v as f32),
                    car_power: None,
                })
            })
            .map_err(|e| format!("Failed to query readings: {e}"))?;

        let mut result = Vec::new();
        for row in rows {
            result.push(row.map_err(|e| format!("Failed to read row: {e}"))?);
        }
        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Local;
    use std::sync::atomic::{AtomicU32, Ordering};

    static TEST_COUNTER: AtomicU32 = AtomicU32::new(0);

    fn unique_test_dir(prefix: &str) -> std::path::PathBuf {
        loop {
            let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
            match std::fs::create_dir(&dir) {
                Ok(()) => return dir,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create unique history test directory: {error}"),
            }
        }
    }

    fn test_db() -> HistoryDb {
        let dir = unique_test_dir("givenergy-history-test");
        let path = dir.join("test_history.db");
        HistoryDb::open(&path).unwrap()
    }

    #[test]
    fn last_full_charge_is_the_newest_reading_at_100() {
        let db = test_db();
        assert_eq!(db.last_full_charge_at(), Ok(None));
        assert_eq!(db.earliest_reading_at(), Ok(None));
        for (timestamp, soc) in [(1_000, 80), (2_000, 100), (3_000, 100), (4_000, 99)] {
            db.insert_reading(&InverterSnapshot {
                timestamp,
                soc,
                ..Default::default()
            });
        }
        assert_eq!(db.last_full_charge_at(), Ok(Some(3_000)));
        assert_eq!(db.earliest_reading_at(), Ok(Some(1_000)));
    }

    /// With the cap on there's usually no reading at 100% at all, and a scan
    /// of every reading under the history lock would block the poll writer
    /// on every Control page load (issue #426 review).
    #[test]
    fn the_last_full_charge_is_found_through_an_index_not_a_table_scan() {
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let plan: Vec<String> = conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT timestamp FROM readings \
                 WHERE soc >= 100 ORDER BY timestamp DESC LIMIT 1",
            )
            .unwrap()
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|step| step.contains("idx_readings_full_charge")),
            "{plan:?}"
        );
    }

    fn plan_row(recorded_at: i64, kind: &str, plan: &str) -> PlanSnapshotRow {
        PlanSnapshotRow {
            recorded_at,
            kind: kind.to_string(),
            strategy: "hold_window".to_string(),
            plan_json: plan.to_string(),
            forecast_json: r#"{"solar":[]}"#.to_string(),
        }
    }

    /// 2026-10-21 12:00:00 UTC — minute aligned.
    const POLL_NOON: i64 = 1_792_584_000;

    fn poll_snap(timestamp: i64, home_power: i32, today_import_kwh: f32) -> InverterSnapshot {
        InverterSnapshot {
            timestamp,
            soc: 50,
            home_power,
            today_import_kwh,
            ..InverterSnapshot::default()
        }
    }

    impl HistoryDb {
        fn record_poll(&self, snap: InverterSnapshot) {
            self.queue_poll_reading(snap, RateStamp::default());
            self.flush_poll_rows();
        }
    }

    fn reading_rows(db: &HistoryDb) -> Vec<(i64, i64, f64)> {
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT timestamp, home_power, today_import_kwh FROM readings ORDER BY timestamp",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// A Gateway poll: each All-in-One's SOC and power (0 SOC = not reported).
    fn gateway_snap(timestamp: i64, soc: [u16; 3], power: [i32; 3]) -> InverterSnapshot {
        InverterSnapshot {
            device_type: crate::inverter::model::DeviceType::Gateway,
            per_aio_soc: soc,
            per_aio_power: power,
            ..poll_snap(timestamp, 0, 0.0)
        }
    }

    type AioRow = [(Option<i64>, Option<i64>); 3];

    /// Every row's (SOC, power) for the three All-in-Ones, oldest first.
    fn aio_rows(db: &HistoryDb) -> Vec<AioRow> {
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT aio1_soc, aio1_power, aio2_soc, aio2_power, aio3_soc, aio3_power \
                 FROM readings ORDER BY timestamp",
            )
            .unwrap();
        stmt.query_map([], |r| {
            Ok([
                (r.get(0)?, r.get(1)?),
                (r.get(2)?, r.get(3)?),
                (r.get(4)?, r.get(5)?),
            ])
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    #[test]
    fn a_gateway_minute_stores_each_all_in_one() {
        let db = test_db();
        db.record_poll(gateway_snap(POLL_NOON + 5, [61, 48, 0], [400, -100, 0]));
        db.record_poll(gateway_snap(POLL_NOON + 35, [60, 47, 0], [600, -300, 0]));
        db.close_open_minutes();
        assert_eq!(
            aio_rows(&db),
            [[(Some(60), Some(500)), (Some(47), Some(-200)), (None, None)]],
            "latest SOC, averaged power, and nothing for a unit that isn't there"
        );
    }

    #[test]
    fn an_idle_all_in_one_stores_zero_power_not_null() {
        let db = test_db();
        db.record_poll(gateway_snap(POLL_NOON + 5, [100, 99, 0], [0, 0, 0]));
        assert_eq!(
            aio_rows(&db),
            [[(Some(100), Some(0)), (Some(99), Some(0)), (None, None)]]
        );
    }

    #[test]
    fn an_all_in_one_missing_from_some_polls_keeps_the_polls_it_has() {
        let db = test_db();
        for (offset, soc, power) in [(5, 48, 300), (25, 47, 500), (45, 0, 0)] {
            db.record_poll(gateway_snap(
                POLL_NOON + offset,
                [60, soc, 0],
                [400, power, 0],
            ));
        }
        // The whole of the next minute without it is a gap, not a carry-over.
        db.record_poll(gateway_snap(POLL_NOON + 65, [59, 0, 0], [400, 0, 0]));
        db.close_open_minutes();
        assert_eq!(
            aio_rows(&db),
            [
                [(Some(60), Some(400)), (Some(47), Some(400)), (None, None)],
                [(Some(59), Some(400)), (None, None), (None, None)],
            ]
        );
    }

    #[test]
    fn a_corrupt_all_in_one_reading_is_not_stored() {
        let db = test_db();
        db.record_poll(gateway_snap(POLL_NOON + 5, [60, 47, 0], [400, 500, 0]));
        // An impossible SOC, and a power register saturated by the dongle.
        db.record_poll(gateway_snap(
            POLL_NOON + 35,
            [0xFFFF, 46, 0],
            [900, -32_767, 0],
        ));
        db.close_open_minutes();
        assert_eq!(
            aio_rows(&db),
            [[(Some(60), Some(400)), (Some(47), Some(500)), (None, None)]]
        );
    }

    #[test]
    fn a_single_inverter_leaves_the_all_in_one_columns_empty() {
        let db = test_db();
        db.record_poll(poll_snap(POLL_NOON + 5, 500, 0.0));
        db.insert_reading(&poll_snap(POLL_NOON + 65, 500, 0.0));
        assert_eq!(aio_rows(&db), [[(None, None); 3]; 2]);
    }

    #[test]
    fn an_existing_database_gains_the_all_in_one_columns() {
        let dir = unique_test_dir("givenergy-history-test-aio-mig");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.db");
        {
            let db = HistoryDb::open(&path).unwrap();
            db.record_poll(gateway_snap(POLL_NOON + 5, [60, 47, 0], [400, 500, 0]));
            let conn = db.conn.lock().unwrap();
            for unit in 1..=3 {
                for kind in ["soc", "power"] {
                    conn.execute_batch(&format!(
                        "ALTER TABLE readings DROP COLUMN aio{unit}_{kind}"
                    ))
                    .unwrap();
                }
            }
        }
        let db = HistoryDb::open(&path).unwrap();
        db.record_poll(gateway_snap(POLL_NOON + 65, [59, 46, 0], [410, 510, 0]));
        assert_eq!(
            aio_rows(&db),
            [
                [(None, None); 3],
                [(Some(59), Some(410)), (Some(46), Some(510)), (None, None)],
            ],
            "the old row is kept with nothing recorded for either unit"
        );
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ten_second_polls_store_one_averaged_row_per_minute() {
        let db = test_db();
        for i in 0..12 {
            // Minute one: 100..600 W (avg 350); minute two: 700..1200 W (avg 950).
            db.record_poll(poll_snap(
                POLL_NOON + i * 10,
                100 * (i as i32 + 1),
                i as f32,
            ));
        }
        db.close_open_minutes();
        let rows = reading_rows(&db);
        assert_eq!(rows.len(), 2, "{rows:?}");
        // Each row is stamped with its minute's last poll.
        assert_eq!(rows[0].0, POLL_NOON + 50);
        assert_eq!(rows[0].1, 350);
        assert!((rows[0].2 - 5.0).abs() < 1e-6);
        assert_eq!(rows[1].0, POLL_NOON + 110);
        assert_eq!(rows[1].1, 950);
        assert!((rows[1].2 - 11.0).abs() < 1e-6);
    }

    #[test]
    fn slow_polls_store_one_row_per_poll_at_its_own_time() {
        let db = test_db();
        for i in 0..3 {
            db.record_poll(poll_snap(POLL_NOON + 15 + i * 120, 10 + i as i32, 0.0));
        }
        db.close_open_minutes();
        let rows = reading_rows(&db);
        let got: Vec<(i64, i64)> = rows.iter().map(|r| (r.0, r.1)).collect();
        assert_eq!(
            got,
            vec![
                (POLL_NOON + 15, 10),
                (POLL_NOON + 135, 11),
                (POLL_NOON + 255, 12)
            ]
        );
    }

    #[test]
    fn a_restart_within_a_minute_keeps_the_earlier_row() {
        // A new process can't tell a row written seconds before it started
        // from real history, so it leaves it: the minute holds two rows.
        let dir = unique_test_dir("givenergy-history-restart");
        let path = dir.join("history.db");
        let first = HistoryDb::open(&path).unwrap();
        first.record_poll(poll_snap(POLL_NOON + 5, 100, 1.0));
        first.close_open_minutes(); // clean shutdown
        drop(first);
        let reopened = HistoryDb::open(&path).unwrap();
        reopened.record_poll(poll_snap(POLL_NOON + 9, 300, 1.1));
        reopened.record_poll(poll_snap(POLL_NOON + 19, 500, 1.2));
        reopened.close_open_minutes();
        let stamps: Vec<i64> = reading_rows(&reopened).iter().map(|r| r.0).collect();
        assert_eq!(stamps, vec![POLL_NOON + 5, POLL_NOON + 19]);
    }

    #[test]
    fn a_large_backwards_clock_step_never_deletes_existing_history() {
        // A Pi whose clock comes up hours behind writes into minutes that
        // already hold real history; those rows must survive.
        let db = test_db();
        for i in 0..6 {
            db.insert_reading(&poll_snap(POLL_NOON + i * 10, 1, 4.0));
        }
        db.record_poll(poll_snap(POLL_NOON + 25, 900, 0.5));
        db.record_poll(poll_snap(POLL_NOON + 35, 900, 0.6));
        db.close_open_minutes();
        let stamps: Vec<i64> = reading_rows(&db).iter().map(|r| r.0).collect();
        assert_eq!(
            stamps,
            vec![
                POLL_NOON,
                POLL_NOON + 10,
                POLL_NOON + 20,
                POLL_NOON + 30,
                POLL_NOON + 35,
                POLL_NOON + 40,
                POLL_NOON + 50
            ]
        );
    }

    #[test]
    fn a_first_poll_on_the_same_second_as_existing_history_leaves_it_alone() {
        // Clock behind: a poll lands on the exact second of a real row.
        let db = test_db();
        db.insert_reading(&poll_snap(POLL_NOON + 20, 1, 4.0));
        db.record_poll(poll_snap(POLL_NOON + 20, 900, 0.5));
        db.record_poll(poll_snap(POLL_NOON + 30, 700, 0.6));
        db.record_poll(poll_snap(POLL_NOON + 65, 500, 0.7));
        db.close_open_minutes();
        let rows = reading_rows(&db);
        // The real row is untouched; HEM's minute row sits beside it.
        assert_eq!(rows[0], (POLL_NOON + 20, 1, 4.0));
        assert_eq!((rows[1].0, rows[1].1), (POLL_NOON + 30, 800));
        assert_eq!(rows.len(), 3, "{rows:?}");
    }

    #[test]
    fn queueing_reports_whether_rows_are_ready_to_write() {
        let db = test_db();
        assert!(
            db.queue_poll_reading(poll_snap(POLL_NOON + 5, 0, 0.0), RateStamp::default()),
            "first poll"
        );
        assert!(
            !db.queue_poll_reading(poll_snap(POLL_NOON + 15, 0, 0.0), RateStamp::default()),
            "mid-minute"
        );
        assert!(
            db.queue_poll_reading(poll_snap(POLL_NOON + 65, 0, 0.0), RateStamp::default()),
            "minute ended"
        );
    }

    /// The write marks as seen 1000 s from now: a wait that started earlier
    /// reads as just over 1000 s, the same for as long as it is kept.
    fn marks_later(db: &HistoryDb) -> crate::health::HistoryWrites {
        db.write_marks(std::time::Instant::now() + std::time::Duration::from_secs(1000))
    }

    #[test]
    fn a_good_flush_marks_the_write_and_clears_the_wait() {
        let db = test_db();
        let before = chrono::Utc::now().timestamp();
        assert_eq!(marks_later(&db), crate::health::HistoryWrites::default());
        assert!(db.queue_poll_reading(poll_snap(POLL_NOON + 5, 0, 0.0), RateStamp::default()));
        let waiting = marks_later(&db);
        assert!(waiting.waited_s.is_some_and(|w| w >= 999), "{waiting:?}");
        assert_eq!(waiting.ok_at, 0);
        db.flush_poll_rows();
        let written = marks_later(&db);
        assert!(written.ok_at >= before, "{written:?}");
        assert_eq!(written.err_at, 0);
        assert_eq!(written.waited_s, None);
        // A mid-minute poll readies nothing, so nothing waits.
        assert!(!db.queue_poll_reading(poll_snap(POLL_NOON + 15, 0, 0.0), RateStamp::default()));
        assert_eq!(marks_later(&db).waited_s, None);
    }

    #[test]
    fn a_failed_write_is_marked_and_keeps_its_wait_until_a_write_works() {
        let db = test_db();
        let before = chrono::Utc::now().timestamp();
        db.hold_connection_for_test()
            .execute_batch("ALTER TABLE readings RENAME TO readings_away")
            .unwrap();
        assert!(db.queue_poll_reading(poll_snap(POLL_NOON + 5, 0, 0.0), RateStamp::default()));
        let probe = std::time::Instant::now() + std::time::Duration::from_secs(1000);
        let waited = db.write_marks(probe).waited_s;
        assert!(waited.is_some());
        db.flush_poll_rows();
        let failed = db.write_marks(probe);
        assert!(failed.err_at >= before, "{failed:?}");
        assert!(failed.failing);
        assert_eq!(failed.ok_at, 0);
        // The wait is kept, but while writes fail it runs only to the latest
        // ready rows: none have come since, so nothing has waited yet.
        assert_eq!(failed.waited_s, Some(0), "the wait must survive");

        // The table comes back: the next write clears both.
        db.hold_connection_for_test()
            .execute_batch("ALTER TABLE readings_away RENAME TO readings")
            .unwrap();
        assert!(db.queue_poll_reading(poll_snap(POLL_NOON + 65, 0, 0.0), RateStamp::default()));
        // Still failing: the earliest wait counts, up to these new rows,
        // never up to the probe.
        let still = db.write_marks(probe).waited_s.unwrap();
        assert!(
            still < waited.unwrap(),
            "runs to the latest rows, not now: {still}"
        );
        db.flush_poll_rows();
        let recovered = db.write_marks(probe);
        assert!(recovered.ok_at >= failed.err_at, "{recovered:?}");
        assert!(!recovered.failing);
        assert_eq!(recovered.waited_s, None);
    }

    #[test]
    fn a_poisoned_connection_counts_as_a_failed_write() {
        let db = std::sync::Arc::new(test_db());
        let poisoner = db.clone();
        let _ = std::thread::spawn(move || poisoner.poison_connection_for_test()).join();
        assert!(db.queue_poll_reading(poll_snap(POLL_NOON + 5, 0, 0.0), RateStamp::default()));
        db.flush_poll_rows();
        let marks = marks_later(&db);
        assert!(marks.err_at > 0 && marks.failing, "{marks:?}");
        assert!(marks.waited_s.is_some(), "{marks:?}");
    }

    #[test]
    fn storing_forecast_rows_marks_when_the_forecast_was_stored() {
        let db = test_db();
        assert_eq!(db.forecast_stored_at(), None);
        db.insert_forecast_values(&[]).unwrap();
        assert_eq!(db.forecast_stored_at(), None, "nothing stored");
        let before = chrono::Utc::now().timestamp();
        db.insert_forecast_values(&[ForecastValueRow {
            timestamp: POLL_NOON,
            variable: "shortwave_radiation".to_string(),
            value: 100.0,
            source: "open-meteo".to_string(),
            fetched_at: POLL_NOON,
        }])
        .unwrap();
        assert!(db.forecast_stored_at().is_some_and(|at| at >= before));
        // Aged on the monotonic clock for the health check.
        let later = std::time::Instant::now() + std::time::Duration::from_secs(90);
        let last = db.forecast_last_ok(later).unwrap();
        assert_eq!(Some(last.at), db.forecast_stored_at());
        assert!((89..=90).contains(&last.age_s), "{last:?}");
    }

    #[test]
    fn a_minute_row_replaces_only_rows_this_process_wrote() {
        let db = test_db();
        // Rows from elsewhere either side of the minute, and one inside it.
        for ts in [POLL_NOON - 1, POLL_NOON + 30, POLL_NOON + 60] {
            db.insert_reading(&poll_snap(ts, 1, 0.0));
        }
        // 12:00 is written (:45), then a clock correction reopens it so it
        // is rewritten (:55) in place of its own row only; 12:01 likewise.
        db.record_poll(poll_snap(POLL_NOON + 45, 500, 2.0));
        db.record_poll(poll_snap(POLL_NOON + 65, 500, 2.0));
        db.record_poll(poll_snap(POLL_NOON + 55, 700, 2.1));
        db.record_poll(poll_snap(POLL_NOON + 70, 700, 2.1));
        db.close_open_minutes();
        let stamps: Vec<i64> = reading_rows(&db).iter().map(|r| r.0).collect();
        assert_eq!(
            stamps,
            vec![
                POLL_NOON - 1,
                POLL_NOON + 30,
                POLL_NOON + 55,
                POLL_NOON + 60,
                POLL_NOON + 70
            ]
        );
    }

    #[test]
    fn a_failed_insert_keeps_the_minutes_existing_row() {
        let db = test_db();
        db.record_poll(poll_snap(POLL_NOON + 5, 100, 1.0));
        // 12:01 begins, so 12:00 is written.
        db.record_poll(poll_snap(POLL_NOON + 65, 100, 1.0));
        db.conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_insert BEFORE INSERT ON readings \
                 BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
            )
            .unwrap();
        // A clock correction reopens 12:00; its rewrite (delete the old row,
        // insert the new) fails on the insert and must roll the delete back.
        db.record_poll(poll_snap(POLL_NOON + 15, 300, 1.1));
        db.record_poll(poll_snap(POLL_NOON + 70, 300, 1.2));
        assert_eq!(
            reading_rows(&db),
            vec![(POLL_NOON + 5, 100, 1.0), (POLL_NOON + 65, 100, 1.0)]
        );
    }

    #[test]
    fn a_poisoned_connection_lock_does_not_grow_the_queue() {
        let db = std::sync::Arc::new(test_db());
        let poisoner = db.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.conn.lock().unwrap();
            panic!("poison the connection lock");
        })
        .join();
        for i in 0..3 {
            db.queue_poll_reading(
                poll_snap(POLL_NOON + i * 60, 100, 0.0),
                RateStamp::default(),
            );
            db.flush_poll_rows();
        }
        assert!(db.poll_rows.lock().unwrap().take().is_empty());
    }

    #[test]
    fn racing_flushes_write_every_minute_in_poll_order() {
        // The poll loop queues in order but flushes on its own blocking task
        // per poll, so flushes race each other and the queue. Across minute
        // boundaries every minute must end up with its full aggregate.
        for _round in 0..20 {
            let db = std::sync::Arc::new(test_db());
            let mut flushers = Vec::new();
            for i in 0..18 {
                db.queue_poll_reading(
                    poll_snap(POLL_NOON + i * 10, 100 * (i as i32 % 6 + 1), i as f32),
                    RateStamp::default(),
                );
                let db = db.clone();
                flushers.push(std::thread::spawn(move || db.flush_poll_rows()));
            }
            for flusher in flushers {
                flusher.join().unwrap();
            }
            db.close_open_minutes();
            let stored = reading_rows(&db);
            assert_eq!(
                stored,
                vec![
                    (POLL_NOON + 50, 350, 5.0),
                    (POLL_NOON + 110, 350, 11.0),
                    (POLL_NOON + 170, 350, 17.0)
                ]
            );
        }
    }

    #[test]
    fn a_minute_is_written_at_its_first_poll_and_again_when_it_ends() {
        let db = test_db();
        let stored = |db: &HistoryDb| -> Vec<(i64, i64)> {
            reading_rows(db).iter().map(|r| (r.0, r.1)).collect()
        };
        db.record_poll(poll_snap(POLL_NOON + 5, 100, 1.0));
        assert_eq!(
            stored(&db),
            vec![(POLL_NOON + 5, 100)],
            "new data shows at once"
        );
        db.record_poll(poll_snap(POLL_NOON + 15, 200, 1.1));
        db.record_poll(poll_snap(POLL_NOON + 25, 300, 1.2));
        assert_eq!(
            stored(&db),
            vec![(POLL_NOON + 5, 100)],
            "no write mid-minute"
        );
        // 12:01 begins: 12:00's aggregate replaces its first row, and 12:01's
        // first poll is written.
        db.record_poll(poll_snap(POLL_NOON + 65, 400, 1.3));
        assert_eq!(
            stored(&db),
            vec![(POLL_NOON + 25, 200), (POLL_NOON + 65, 400)]
        );
        db.record_poll(poll_snap(POLL_NOON + 75, 600, 1.4));
        db.close_open_minutes();
        assert_eq!(
            stored(&db),
            vec![(POLL_NOON + 25, 200), (POLL_NOON + 75, 500)]
        );
    }

    /// A stamp with distinguishable values, for the row tests.
    fn rates(import: f64) -> RateStamp {
        RateStamp {
            import_rate: Some(import),
            export_rate: Some(import / 2.0),
            standing_charge_p_per_day: Some(50.0),
        }
    }

    type StampRow = (i64, Option<f64>, Option<f64>, Option<f64>);

    fn stamp_rows(db: &HistoryDb) -> Vec<StampRow> {
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT timestamp, import_rate, export_rate, standing_charge_p_per_day \
                 FROM readings ORDER BY timestamp",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn a_polled_row_stores_the_rates_in_force_when_it_was_recorded() {
        let db = test_db();
        db.queue_poll_reading(poll_snap(POLL_NOON + 5, 100, 1.0), rates(0.30));
        db.flush_poll_rows();
        assert_eq!(
            stamp_rows(&db),
            vec![(POLL_NOON + 5, Some(0.30), Some(0.15), Some(50.0))]
        );
    }

    #[test]
    fn an_unrecorded_rate_is_null_and_a_zero_rate_stays_zero() {
        let db = test_db();
        db.queue_poll_reading(poll_snap(POLL_NOON + 5, 100, 1.0), RateStamp::default());
        db.queue_poll_reading(
            poll_snap(POLL_NOON + 65, 100, 1.0),
            RateStamp {
                import_rate: Some(0.30),
                export_rate: Some(0.0),
                standing_charge_p_per_day: Some(0.0),
            },
        );
        db.flush_poll_rows();
        assert_eq!(
            stamp_rows(&db),
            vec![
                (POLL_NOON + 5, None, None, None),
                (POLL_NOON + 65, Some(0.30), Some(0.0), Some(0.0)),
            ],
            "NULL means not recorded; 0 is a real rate"
        );
    }

    #[test]
    fn seeded_and_imported_rows_carry_no_rates() {
        let db = test_db();
        db.insert_reading(&poll_snap(POLL_NOON + 5, 100, 1.0));
        assert_eq!(stamp_rows(&db), vec![(POLL_NOON + 5, None, None, None)]);
    }

    #[test]
    fn a_tariff_edit_between_polls_leaves_the_minutes_rows_at_its_first_rates() {
        // The rate changes after the minute's first poll but before it is
        // rewritten as the full aggregate: both writes carry the old rates.
        let db = test_db();
        db.queue_poll_reading(poll_snap(POLL_NOON + 5, 100, 1.0), rates(0.30));
        db.flush_poll_rows();
        db.queue_poll_reading(poll_snap(POLL_NOON + 25, 100, 1.1), rates(0.99));
        db.queue_poll_reading(poll_snap(POLL_NOON + 65, 100, 1.2), rates(0.99));
        db.flush_poll_rows();
        db.close_open_minutes();
        assert_eq!(
            stamp_rows(&db),
            vec![
                (POLL_NOON + 25, Some(0.30), Some(0.15), Some(50.0)),
                (POLL_NOON + 65, Some(0.99), Some(0.495), Some(50.0)),
            ],
            "the first minute keeps 0.30; the next takes the edited rate"
        );
    }

    #[test]
    fn rates_captured_at_queue_time_survive_concurrent_flushes_and_later_edits() {
        // Polls are queued with the tariff changing every minute while other
        // threads flush as fast as they can: whichever flush writes a row,
        // each minute must end up with the rate it was queued under.
        for _round in 0..20 {
            let db = std::sync::Arc::new(test_db());
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flushers: Vec<_> = (0..3)
                .map(|_| {
                    let db = db.clone();
                    let stop = stop.clone();
                    std::thread::spawn(move || {
                        while !stop.load(Ordering::Relaxed) {
                            db.flush_poll_rows();
                        }
                    })
                })
                .collect();
            for minute in 0..6_i64 {
                for poll in 0..3_i64 {
                    // The first poll of a minute is queued under that
                    // minute's rate; later polls under a "newer" tariff.
                    let rate = if poll == 0 {
                        minute as f64 + 1.0
                    } else {
                        100.0 + minute as f64
                    };
                    db.queue_poll_reading(
                        poll_snap(POLL_NOON + minute * 60 + poll * 15 + 5, 100, 1.0),
                        rates(rate),
                    );
                }
            }
            db.close_open_minutes();
            stop.store(true, Ordering::Relaxed);
            for flusher in flushers {
                flusher.join().unwrap();
            }
            db.flush_poll_rows();
            let imports: Vec<Option<f64>> = stamp_rows(&db).iter().map(|r| r.1).collect();
            assert_eq!(
                imports,
                (1..=6).map(|m| Some(f64::from(m))).collect::<Vec<_>>(),
                "each minute keeps the rate it was queued under"
            );
        }
    }

    #[test]
    fn a_database_from_before_rates_were_stamped_gains_the_columns_and_keeps_its_rows() {
        let dir = unique_test_dir("givenergy-history-stamp-migrate");
        let path = dir.join("history.db");
        {
            let db = HistoryDb::open(&path).unwrap();
            db.insert_reading(&poll_snap(POLL_NOON + 5, 100, 1.0));
            let conn = db.conn.lock().unwrap();
            for column in ["import_rate", "export_rate", "standing_charge_p_per_day"] {
                conn.execute_batch(&format!("ALTER TABLE readings DROP COLUMN {column}"))
                    .unwrap();
            }
        }
        let db = HistoryDb::open(&path).unwrap();
        assert_eq!(
            stamp_rows(&db),
            vec![(POLL_NOON + 5, None, None, None)],
            "the old row is kept and reads as not recorded"
        );
        db.queue_poll_reading(poll_snap(POLL_NOON + 65, 100, 1.0), rates(0.30));
        db.flush_poll_rows();
        assert_eq!(stamp_rows(&db).len(), 2);
        drop(db);
        // Opening again changes nothing.
        let db = HistoryDb::open(&path).unwrap();
        assert_eq!(stamp_rows(&db).len(), 2);
    }

    #[test]
    fn a_poisoned_accumulator_lock_does_not_stop_history() {
        let db = std::sync::Arc::new(test_db());
        let poisoner = db.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.poll_rows.lock().unwrap();
            panic!("poison the accumulator lock");
        })
        .join();
        assert!(db.poll_rows.is_poisoned());
        db.record_poll(poll_snap(POLL_NOON + 5, 100, 1.0));
        db.close_open_minutes();
        assert_eq!(reading_rows(&db).len(), 1);
    }

    #[test]
    fn plan_snapshots_round_trip_in_time_order_within_the_range() {
        let db = test_db();
        for row in [
            plan_row(300, "auto_apply", r#"{"kind":"charge"}"#),
            plan_row(100, "before_window", r#"{"kind":"no_plan"}"#),
            plan_row(200, "refresh", r#"{"kind":"no_charge_needed"}"#),
            plan_row(400, "before_window", r#"{"kind":"charge"}"#),
        ] {
            db.insert_plan_snapshot(&row).unwrap();
        }
        let rows = db.query_plan_snapshots(100, 400).unwrap();
        assert_eq!(
            rows.iter().map(|r| r.recorded_at).collect::<Vec<_>>(),
            vec![100, 200, 300],
            "until is exclusive"
        );
        assert_eq!(rows[2], plan_row(300, "auto_apply", r#"{"kind":"charge"}"#));
    }

    #[test]
    fn a_plan_snapshot_with_the_same_time_and_kind_is_replaced() {
        let db = test_db();
        db.insert_plan_snapshot(&plan_row(100, "auto_apply", "{}"))
            .unwrap();
        db.insert_plan_snapshot(&plan_row(100, "auto_apply", r#"{"kind":"charge"}"#))
            .unwrap();
        db.insert_plan_snapshot(&plan_row(100, "refresh", "{}"))
            .unwrap();
        let rows = db.query_plan_snapshots(0, 1_000).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows
            .iter()
            .any(|r| r.kind == "auto_apply" && r.plan_json.contains("charge")));
    }

    #[test]
    fn pruning_drops_only_plan_snapshots_before_the_cutoff() {
        let db = test_db();
        for at in [100, 200, 300] {
            db.insert_plan_snapshot(&plan_row(at, "before_window", "{}"))
                .unwrap();
        }
        assert_eq!(db.prune_plan_snapshots(200).unwrap(), 1);
        let rows = db.query_plan_snapshots(0, 1_000).unwrap();
        assert_eq!(
            rows.iter().map(|r| r.recorded_at).collect::<Vec<_>>(),
            vec![200, 300]
        );
    }

    /// Schemas attached to `conn`, excluding the per-connection temp schema.
    fn attached_databases(conn: &rusqlite::Connection) -> Vec<String> {
        let mut stmt = conn.prepare("PRAGMA database_list").unwrap();
        stmt.query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .map(Result::unwrap)
            .filter(|name| name != "temp")
            .collect()
    }

    #[test]
    fn opening_a_new_database_leaves_no_repair_backup_attached() {
        // A fresh database runs repair_v2 (which writes history.db.bak) and
        // then repair_v3, which attaches that backup to restore from it.
        let db = test_db();
        assert!(db.path().with_extension("db.bak").exists());
        let conn = db.conn.lock().unwrap();
        assert_eq!(attached_databases(&conn), vec!["main".to_string()]);
    }

    #[test]
    fn adding_a_missing_readings_column_propagates_non_duplicate_errors() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE readings (timestamp INTEGER NOT NULL);
             INSERT INTO readings (timestamp) VALUES (1);",
        )
        .unwrap();

        let error = add_readings_column_if_missing(&conn, "migration_probe", "TEXT NOT NULL")
            .expect_err("a failing ALTER TABLE must not be swallowed");
        assert!(
            error.contains("migration_probe"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn history_query_boundaries_reject_non_positive_buckets() {
        let db = test_db();
        let fields = vec!["soc".to_string()];
        let error = db
            .query_history(3600, 0, 0, &fields, Some((1000, 2000)))
            .expect_err("zero bucket must be rejected");
        assert!(error.contains("bucket_secs must be positive"));

        let window = HistoryWindow {
            range_secs: 0,
            offset: 0,
            explicit_window: Some((1000, 2000)),
        };
        let tariff = crate::settings::TariffConfig::flat(0.25);
        let error = db
            .query_cost_series(&window, -1, "today_import_kwh", &tariff, 0.25, 0.0)
            .expect_err("negative bucket must be rejected");
        assert!(error.contains("bucket_secs must be positive"));
        let error = db
            .query_cost_breakdown(&window, 0, "today_import_kwh", &tariff, 0.25, 0.0)
            .expect_err("zero cost bucket must be rejected");
        assert!(error.contains("bucket_secs must be positive"));

        let error = db
            .query_octopus_consumption(1000, 2000, 0)
            .expect_err("zero Octopus bucket must be rejected");
        assert!(error.contains("bucket_secs must be positive"));
    }

    /// Local-midnight unix seconds for a `YYYY-MM-DD` local date, so tests
    /// can build calendar-aligned windows without hardcoding offsets.
    fn local_midnight_of(date: chrono::NaiveDate) -> i64 {
        Local
            .from_local_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
            .earliest()
            .unwrap()
            .timestamp()
    }

    #[test]
    fn local_midnight_skipped_by_timezone_returns_an_error() {
        let skipped = chrono::NaiveDate::from_ymd_opt(2011, 12, 30).unwrap();
        let error = local_midnight_timestamp_in(skipped, &chrono_tz::Pacific::Apia)
            .expect_err("Apia skipped this local date");
        assert!(error.contains("no midnight"), "got: {error}");
    }

    #[test]
    fn days_in_local_window_counts_single_calendar_day_window_as_one() {
        // The "today" range: [midnight N, midnight N+1). Exactly one local
        // day's worth of standing charge (issue #269).
        let d = chrono::NaiveDate::from_ymd_opt(2026, 8, 19).unwrap();
        let start = local_midnight_of(d);
        let end = local_midnight_of(d.succ_opt().unwrap());
        assert_eq!(days_in_local_window(start, end, &chrono::Local), 1);
    }

    #[test]
    fn days_in_local_window_midnight_aligned_multi_day_window_counts_span() {
        // [midnight N, midnight N+3) covers exactly three local days.
        let d = chrono::NaiveDate::from_ymd_opt(2026, 8, 17).unwrap();
        let start = local_midnight_of(d);
        let end = local_midnight_of(chrono::NaiveDate::from_ymd_opt(2026, 8, 20).unwrap());
        assert_eq!(days_in_local_window(start, end, &chrono::Local), 3);
    }

    #[test]
    fn days_in_local_window_midday_to_midday_counts_both_partial_days() {
        // Rolling-style window ending mid-day: both calendar days touched.
        let d = chrono::NaiveDate::from_ymd_opt(2026, 8, 19).unwrap();
        let start = local_midnight_of(d) + 12 * 3600;
        let end = local_midnight_of(d.succ_opt().unwrap()) + 12 * 3600;
        assert_eq!(days_in_local_window(start, end, &chrono::Local), 2);
    }

    #[test]
    fn days_in_local_window_window_ending_just_past_midnight_counts_both() {
        // 00:01 past midnight means the new day genuinely has one minute in
        // the window, so it counts.
        let d = chrono::NaiveDate::from_ymd_opt(2026, 8, 19).unwrap();
        let start = local_midnight_of(d);
        let end = local_midnight_of(d.succ_opt().unwrap()) + 60;
        assert_eq!(days_in_local_window(start, end, &chrono::Local), 2);
    }

    // -----------------------------------------------------------------------
    // Issue #269 exhaustive verification: chart walk vs days_in_local_window
    //
    // Pete's bug was that the period-totals box (days_in_local_window ×
    // per-day) and the chart series (walk: seed 1 + one step per local
    // midnight strictly inside the window) disagreed. The master invariant
    // is: **for any window, chart standing total == days_in_local_window ×
    // per-day amount.** Every combination below pins it.
    // -----------------------------------------------------------------------

    /// Standing-charge £ the chart walk credits for a window, from an
    /// explicit-start `query_cost_breakdown` run (no readings — the walk's
    /// no-readings path is itself part of the surface under test).
    fn chart_standing_total(start: i64, end: i64) -> f64 {
        let db = test_db();
        let flat = crate::settings::TariffConfig::flat(0.25);
        let series = db
            .query_cost_breakdown(
                &window(start, end),
                3600,
                "today_import_kwh",
                &flat,
                0.25,
                100.0,
            )
            .unwrap();
        series.last().map(|p| p.standing_gbp).unwrap_or(0.0)
    }

    fn assert_chart_matches_days_in_window(start: i64, end: i64) {
        let days = days_in_local_window(start, end, &chrono::Local);
        let chart = chart_standing_total(start, end);
        assert!(
            (chart - days as f64 * 1.0).abs() < 1e-6,
            "chart standing {chart} != days_in_local_window {days} × £1 for window [{start}, {end})"
        );
    }

    #[test]
    fn chart_vs_days_invariant_midnight_aligned_single_day() {
        let d = chrono::NaiveDate::from_ymd_opt(2026, 8, 19).unwrap();
        assert_chart_matches_days_in_window(
            local_midnight_of(d),
            local_midnight_of(d.succ_opt().unwrap()),
        );
    }

    #[test]
    fn chart_vs_days_invariant_midnight_aligned_two_days() {
        let d = chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
        assert_chart_matches_days_in_window(
            local_midnight_of(d),
            local_midnight_of(d.succ_opt().unwrap().succ_opt().unwrap()),
        );
    }

    #[test]
    fn chart_vs_days_invariant_midnight_aligned_seven_days() {
        // The "7d" range shape (aligned version).
        let d = chrono::NaiveDate::from_ymd_opt(2026, 8, 14).unwrap();
        let end = local_midnight_of(chrono::NaiveDate::from_ymd_opt(2026, 8, 21).unwrap());
        assert_chart_matches_days_in_window(local_midnight_of(d), end);
    }

    #[test]
    fn chart_vs_days_invariant_rolling_midday_to_midday() {
        let d = chrono::NaiveDate::from_ymd_opt(2026, 8, 19).unwrap();
        let start = local_midnight_of(d) + 12 * 3600;
        let end = local_midnight_of(d.succ_opt().unwrap()) + 12 * 3600;
        assert_chart_matches_days_in_window(start, end);
    }

    #[test]
    fn chart_vs_days_invariant_rolling_end_just_past_midnight() {
        let d = chrono::NaiveDate::from_ymd_opt(2026, 8, 19).unwrap();
        let start = local_midnight_of(d);
        let end = local_midnight_of(d.succ_opt().unwrap()) + 60;
        assert_chart_matches_days_in_window(start, end);
    }

    #[test]
    fn chart_vs_days_invariant_sub_day_window_within_one_day() {
        // 6h window entirely inside one local day: 1 day touched.
        let d = chrono::NaiveDate::from_ymd_opt(2026, 8, 19).unwrap();
        let start = local_midnight_of(d) + 9 * 3600;
        let end = start + 6 * 3600;
        assert_eq!(days_in_local_window(start, end, &chrono::Local), 1);
        assert_chart_matches_days_in_window(start, end);
    }

    #[test]
    fn chart_vs_days_invariant_straddling_midnight_no_readings() {
        // 2h window [23:00, 01:00) crosses one midnight: 2 days touched,
        // verified through the chart's no-readings trailing path.
        let d = chrono::NaiveDate::from_ymd_opt(2026, 8, 19).unwrap();
        let start = local_midnight_of(d) + 23 * 3600;
        let end = local_midnight_of(d.succ_opt().unwrap()) + 3600;
        assert_eq!(days_in_local_window(start, end, &chrono::Local), 2);
        assert_chart_matches_days_in_window(start, end);
    }

    #[test]
    fn chart_vs_days_invariant_with_data_gap_swallowing_a_midnight() {
        // Readings stop before midnight; window ends well into the next
        // day. The chart's trailing logic must still credit the swallowed
        // day's standing charge, matching days_in_local_window.
        let db = test_db();
        let d = chrono::NaiveDate::from_ymd_opt(2026, 8, 19).unwrap();
        let start = local_midnight_of(d);
        let end = local_midnight_of(d.succ_opt().unwrap().succ_opt().unwrap());
        // One reading at 22:00 on day 1, nothing after.
        db.insert_reading(&make_snapshot_with_kwh(
            local_midnight_of(d) + 22 * 3600,
            1.0,
            0.0,
        ));
        let flat = crate::settings::TariffConfig::flat(0.25);
        let series = db
            .query_cost_breakdown(
                &window(start, end),
                3600,
                "today_import_kwh",
                &flat,
                0.25,
                100.0,
            )
            .unwrap();
        let chart = series.last().map(|p| p.standing_gbp).unwrap_or(0.0);
        let days = days_in_local_window(start, end, &chrono::Local);
        assert_eq!(days, 2);
        assert!(
            (chart - days as f64 * 1.0).abs() < 1e-6,
            "gap-swallowed midnight: chart {chart} != {days} days"
        );
    }

    #[test]
    fn chart_vs_days_invariant_empty_window() {
        // Degenerate: end == start. Zero days, zero standing, no panic.
        let d = chrono::NaiveDate::from_ymd_opt(2026, 8, 19).unwrap();
        let m = local_midnight_of(d);
        assert_eq!(days_in_local_window(m, m, &chrono::Local), 0);
        assert_eq!(days_in_local_window(m + 100, m, &chrono::Local), 0); // inverted
    }

    #[test]
    fn chart_vs_days_invariant_second_long_window() {
        // Smallest possible non-empty window: 1 second before midnight.
        let d = chrono::NaiveDate::from_ymd_opt(2026, 8, 19).unwrap();
        let start = local_midnight_of(d.succ_opt().unwrap()) - 1;
        let end = local_midnight_of(d.succ_opt().unwrap());
        assert_eq!(days_in_local_window(start, end, &chrono::Local), 1);
        assert_chart_matches_days_in_window(start, end);
    }

    #[test]
    fn days_in_local_window_depends_on_the_supplied_timezone() {
        // The day-window maths must follow the timezone it is GIVEN, not the
        // host's ambient zone: the same UTC window spans a different number
        // of calendar days under UTC and under a +13:00 offset.
        use chrono::FixedOffset;
        let utc = FixedOffset::east_opt(0).unwrap();
        let plus13 = FixedOffset::east_opt(13 * 3600).unwrap();
        // [2026-08-19 00:00 UTC, 2026-08-20 00:00 UTC) — one UTC day.
        let start = 1787097600; // 2026-08-19T00:00:00Z
        let end = start + 86400;
        assert_eq!(days_in_local_window(start, end, &utc), 1);
        // At +13:00 the window opens at 13:00 local on the 19th and ends at
        // 13:00 local on the 20th — two distinct calendar days touched.
        assert_eq!(days_in_local_window(start, end, &plus13), 2);
        // The midnight-step walk agrees with the day count in both zones.
        assert_eq!(
            local_midnight_steps_after(start, end, &utc).len() as u32 + 1,
            days_in_local_window(start, end, &utc)
        );
        assert_eq!(
            local_midnight_steps_after(start, end, &plus13).len() as u32 + 1,
            days_in_local_window(start, end, &plus13)
        );
        // Same-day detection follows the zone too: two instants that are the
        // same UTC day but straddle a +13:00 midnight.
        assert!(same_local_day(start, start + 3600, &utc));
        assert!(!same_local_day(start, start + 13 * 3600, &plus13));
    }

    // -----------------------------------------------------------------------
    // Master invariant, exhaustive: seed(1) + steps == days_in_local_window
    // for EVERY window, across a full year including both DST transitions,
    // pinned to Europe/London so the test is deterministic on any host.
    // -----------------------------------------------------------------------

    /// Local-midnight unix seconds for a London date.
    fn london_midnight(date: chrono::NaiveDate) -> i64 {
        use chrono_tz::Europe::London;
        London
            .from_local_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
            .earliest()
            .unwrap()
            .timestamp()
    }

    /// Assert the master invariant — `1 + midnight_steps_after(start, end) ==
    /// days_in_local_window(start, end, &chrono::Local)` — for a London window.
    fn assert_master_invariant_london(start: i64, end: i64) {
        let steps = local_midnight_steps_after(start, end, &chrono_tz::Europe::London);
        let days = days_in_local_window(start, end, &chrono_tz::Europe::London);
        assert_eq!(
            steps.len() as u32 + 1,
            days,
            "master invariant broken for London window [{start}, {end}): steps {} + 1 != days {days}",
            steps.len()
        );
    }

    #[test]
    fn master_invariant_exhaustive_full_year_every_day_offset_combo() {
        // Every day of a DST-transition year, crossed with every end-ofset
        // 0..=3 days and four sub-day end offsets. Windows span 1–4 days.
        // That's ~365 × 4 × 4 ≈ 5.8k invariant checks covering both DST
        // transitions (29 Mar 2026 spring-forward, 25 Oct 2026 fall-back).
        let base = chrono::NaiveDate::from_ymd_opt(2025, 12, 1).unwrap();
        for day_idx in 0..400i64 {
            let d = base + chrono::Duration::days(day_idx);
            let m = london_midnight(d);
            for span in 1..=4i64 {
                let span_end_m = london_midnight(d + chrono::Duration::days(span));
                for end_offset in [0, 1, 3600, 12 * 3600] {
                    let end = span_end_m + end_offset;
                    assert_master_invariant_london(m, end);
                }
            }
        }
    }

    #[test]
    fn master_invariant_dst_spring_forward_window_ending_before_drifted_step() {
        // 29 Mar 2026: London springs forward at 01:00 → local day is 23 h.
        // The old +86 400s stepping put the 30-Mar midnight step at 01:00
        // local; a window ending at true midnight +1s would have missed
        // that day's debit. True midnight must be used.
        let spring = chrono::NaiveDate::from_ymd_opt(2026, 3, 29).unwrap();
        let start = london_midnight(spring);
        let next = london_midnight(spring.succ_opt().unwrap());
        // 23-hour day: next - start == 83 400, not 86 400.
        assert_eq!(next - start, 23 * 3600);
        let end = next + 1;
        let steps = local_midnight_steps_after(start, end, &chrono_tz::Europe::London);
        assert_eq!(
            steps.len(),
            1,
            "30 Mar step must be credited at true midnight"
        );
        assert_eq!(steps[0], next);
        assert_master_invariant_london(start, end);
    }

    #[test]
    fn master_invariant_dst_fall_back_window_includes_extra_hour() {
        // 25 Oct 2026: London falls back at 02:00 → local day is 25 h.
        let fall = chrono::NaiveDate::from_ymd_opt(2026, 10, 25).unwrap();
        let start = london_midnight(fall);
        let next = london_midnight(fall.succ_opt().unwrap());
        assert_eq!(next - start, 25 * 3600);
        // Window ending exactly at the 26-Oct midnight: 2 days.
        assert_master_invariant_london(start, next);
        // And ending at 26-Oct 12:00: still 2 days.
        assert_master_invariant_london(start, next + 12 * 3600);
    }

    #[test]
    fn master_invariant_dst_fall_back_midnight_within_extra_hour() {
        // The fall-back day is 25 h; a window [26-Oct 00:30, 26-Oct 00:30+1h)
        // sits entirely inside 26 Oct. One day only.
        let d26 = chrono::NaiveDate::from_ymd_opt(2026, 10, 26).unwrap();
        let start = london_midnight(d26) + 1800;
        let end = start + 3600;
        assert_master_invariant_london(start, end);
    }

    #[test]
    fn master_invariant_utc_positive_and_negative_offsets_host_equivalent() {
        // The production wrappers use chrono::Local; on any host timezone the
        // invariant must hold. Verified here for UTC and a positive-offset
        // zone (Pacific/Kiritimati, UTC+14) and negative (Pacific/Pago_Pago,
        // UTC-11) via the tz-parameterised cores directly.
        use chrono_tz::Pacific::{Kiritimati, Pago_Pago};
        use chrono_tz::UTC;
        for tz in [&UTC, &Kiritimati, &Pago_Pago] {
            // 30-day sweep with mixed end offsets.
            let base = chrono::NaiveDate::from_ymd_opt(2026, 6, 1).unwrap();
            for i in 0..30i64 {
                let d = base + chrono::Duration::days(i);
                let naive = d.and_hms_opt(0, 0, 0).unwrap();
                let m = tz
                    .from_local_datetime(&naive)
                    .earliest()
                    .unwrap()
                    .timestamp();
                for (span, off) in [(1, 0i64), (2, 0), (3, 3600), (7, 12 * 3600)] {
                    let steps = local_midnight_steps_after(m, m + span * 86400 + off, tz);
                    let days = days_in_local_window(m, m + span * 86400 + off, tz);
                    assert_eq!(
                        steps.len() as u32 + 1,
                        days,
                        "invariant broken in tz {tz:?} for window starting {m}"
                    );
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Walk-level energy matrix (issue #269 exhaustive): exact £ totals for
    // every combination of {import, export, both, neither} × {gap, no gap} ×
    // {midnight-aligned 1-day, 2-day, rolling midday} windows.
    // -----------------------------------------------------------------------

    /// Insert one local day with BOTH the import and export counters
    /// ramping 0 → `import_kwh` / `export_kwh` between 06:00 and 18:00 —
    /// the "normal mixed day" shape for the walk-matrix tests.
    fn insert_both_counters_day(db: &HistoryDb, day_offset: i64, import_kwh: f32, export_kwh: f32) {
        for step in 0..48i64 {
            let min_of_day = step * 30;
            let Some(ts) = local_day_secs(day_offset, min_of_day) else {
                continue;
            };
            let frac = if min_of_day <= 6 * 60 {
                0.0
            } else if min_of_day >= 18 * 60 {
                1.0
            } else {
                (min_of_day - 6 * 60) as f64 / (18 * 60 - 6 * 60) as f64
            };
            db.insert_reading(&make_snapshot_with_kwh(
                ts,
                (import_kwh as f64 * frac) as f32,
                (export_kwh as f64 * frac) as f32,
            ));
        }
    }

    /// Run query_cost_breakdown for both counters and return
    /// (import_energy_£, import_standing_£, export_income_£).
    fn cost_totals(db: &HistoryDb, start: i64, end: i64) -> (f64, f64, f64) {
        let flat_imp = crate::settings::TariffConfig::flat(0.30);
        let flat_exp = crate::settings::TariffConfig::flat(0.15);
        let imp = db
            .query_cost_breakdown(
                &window(start, end),
                1800,
                "today_import_kwh",
                &flat_imp,
                0.30,
                60.0,
            )
            .unwrap();
        let exp = db
            .query_cost_breakdown(
                &window(start, end),
                1800,
                "today_export_kwh",
                &flat_exp,
                0.15,
                0.0,
            )
            .unwrap();
        let i_e = imp.last().map(|p| p.energy_gbp).unwrap_or(0.0);
        let i_s = imp.last().map(|p| p.standing_gbp).unwrap_or(0.0);
        let e_e = exp.last().map(|p| p.energy_gbp).unwrap_or(0.0);
        (i_e, i_s, e_e)
    }

    fn assert_close(actual: f64, expected: f64, what: &str) {
        assert!(
            (actual - expected).abs() < 1e-6,
            "{what}: got £{actual:.6}, expected £{expected:.6}"
        );
    }

    #[test]
    fn walk_matrix_import_only_no_gap_single_day() {
        // 10 kWh imported 06:00–18:00 at flat £0.30 → £3.00 energy,
        // 1 day standing (60p).
        let db = test_db();
        insert_import_day(&db, 0, 10.0, 6 * 60, 18 * 60);
        let m = local_midnight_secs(0);
        let (ie, is_, ee) = cost_totals(&db, m, local_midnight_secs(1));
        assert_close(ie, 3.0, "import energy");
        assert_close(is_, 0.60, "standing");
        assert_close(ee, 0.0, "export income");
    }

    /// Stamp every row of local day `day_offset` between the two minutes of
    /// the day (inclusive) with `stamp`, as the live writer would have.
    fn stamp_day(db: &HistoryDb, day_offset: i64, from_min: i64, to_min: i64, stamp: RateStamp) {
        let lo = local_day_secs(day_offset, from_min).unwrap();
        let hi = local_day_secs(day_offset, to_min).unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE readings SET import_rate = ?1, export_rate = ?2, \
                 standing_charge_p_per_day = ?3 WHERE timestamp >= ?4 AND timestamp <= ?5",
                params![
                    stamp.import_rate,
                    stamp.export_rate,
                    stamp.standing_charge_p_per_day,
                    lo,
                    hi
                ],
            )
            .unwrap();
    }

    fn all_day(import: Option<f64>, export: Option<f64>, standing: Option<f64>) -> RateStamp {
        RateStamp {
            import_rate: import,
            export_rate: export,
            standing_charge_p_per_day: standing,
        }
    }

    #[test]
    fn standing_charge_for_midnights_after_the_last_reading_is_not_lost_in_a_shared_bucket() {
        // Readings stop on day 0; the window runs two days. With one bucket
        // spanning the lot, the last reading and the window end share it, and
        // the standing charge for day 1's midnight must still be counted.
        let db = test_db();
        insert_both_counters_day(&db, 0, 10.0, 0.0);
        let flat = crate::settings::TariffConfig::flat(0.30);
        let points = db
            .query_cost_breakdown(
                &window(local_midnight_secs(0), local_midnight_secs(2)),
                1_000_000_000,
                "today_import_kwh",
                &flat,
                0.30,
                60.0,
            )
            .unwrap();
        assert_eq!(points.len(), 1, "one shared bucket");
        assert_close(points[0].standing_gbp, 2.0 * 0.60, "day 0 and day 1");
    }

    #[test]
    fn a_window_opening_on_a_day_without_readings_charges_that_day_at_the_setting() {
        // Readings only on day 2 (recorded at 25p). Days 0 and 1 had none, so
        // they use today's 60p; day 2 uses its recorded 25p.
        let db = test_db();
        insert_both_counters_day(&db, 2, 10.0, 0.0);
        stamp_day(&db, 2, 0, 24 * 60 - 1, all_day(None, None, Some(25.0)));
        let (_, standing, _) = cost_totals(&db, local_midnight_secs(0), local_midnight_secs(3));
        assert_close(
            standing,
            0.60 + 0.60 + 0.25,
            "two days at the setting, one recorded",
        );
    }

    #[test]
    fn a_rows_stamped_rates_beat_the_tariff_in_force_now() {
        // The tariff is now 0.30 import / 0.15 export, but the day was
        // recorded at 0.10 / 0.05: 10 kWh in costs £1.00, 20 kWh out earns £1.00.
        let db = test_db();
        insert_both_counters_day(&db, 0, 10.0, 20.0);
        stamp_day(
            &db,
            0,
            0,
            24 * 60 - 1,
            all_day(Some(0.10), Some(0.05), None),
        );
        let (ie, _, ee) = cost_totals(&db, local_midnight_secs(0), local_midnight_secs(1));
        assert_close(ie, 1.0, "import energy at the recorded rate");
        assert_close(ee, 1.0, "export income at the recorded rate");
    }

    #[test]
    fn a_rate_change_mid_window_prices_each_side_at_its_own_rate() {
        // Rows to 12:00 were recorded at 0.10; later rows have no stamp and
        // follow the current 0.30. 5 kWh arrive before noon and 5 after.
        let db = test_db();
        insert_both_counters_day(&db, 0, 10.0, 0.0);
        stamp_day(&db, 0, 0, 12 * 60, all_day(Some(0.10), None, None));
        let (ie, _, _) = cost_totals(&db, local_midnight_secs(0), local_midnight_secs(1));
        assert_close(ie, 5.0 * 0.10 + 5.0 * 0.30, "each side at its own rate");
    }

    #[test]
    fn a_stamped_zero_rate_is_free_not_unrecorded() {
        // Free export stamped as 0: the day earns nothing, however much the
        // current tariff would pay. A NULL would fall back to 0.15 instead.
        let db = test_db();
        insert_both_counters_day(&db, 0, 0.0, 20.0);
        stamp_day(&db, 0, 0, 24 * 60 - 1, all_day(None, Some(0.0), None));
        let (_, _, ee) = cost_totals(&db, local_midnight_secs(0), local_midnight_secs(1));
        assert_close(ee, 0.0, "a recorded zero rate is not replaced");
    }

    #[test]
    fn rows_with_no_stamp_price_exactly_as_before() {
        let db = test_db();
        insert_both_counters_day(&db, 0, 10.0, 20.0);
        let (ie, is_, ee) = cost_totals(&db, local_midnight_secs(0), local_midnight_secs(1));
        assert_close(ie, 3.0, "import energy");
        assert_close(is_, 0.60, "standing charge from the current setting");
        assert_close(ee, 3.0, "export income");
    }

    #[test]
    fn each_days_standing_charge_is_the_one_recorded_that_day() {
        // The setting is 60p now, but day 0 was recorded at 25p and day 1 at
        // 30p; both are charged as recorded.
        let db = test_db();
        insert_both_counters_day(&db, 0, 10.0, 0.0);
        insert_both_counters_day(&db, 1, 10.0, 0.0);
        stamp_day(&db, 0, 0, 24 * 60 - 1, all_day(None, None, Some(25.0)));
        stamp_day(&db, 1, 0, 24 * 60 - 1, all_day(None, None, Some(30.0)));
        let (_, is_, _) = cost_totals(&db, local_midnight_secs(0), local_midnight_secs(2));
        assert_close(is_, 0.25 + 0.30, "standing as recorded on each day");
    }

    #[test]
    fn a_day_with_no_recorded_standing_charge_uses_the_current_setting() {
        let db = test_db();
        insert_both_counters_day(&db, 0, 10.0, 0.0);
        insert_both_counters_day(&db, 1, 10.0, 0.0);
        stamp_day(&db, 1, 0, 24 * 60 - 1, all_day(None, None, Some(30.0)));
        let (_, is_, _) = cost_totals(&db, local_midnight_secs(0), local_midnight_secs(2));
        assert_close(is_, 0.60 + 0.30, "day 0 unrecorded, day 1 as recorded");
    }

    #[test]
    fn a_recorded_zero_standing_charge_is_a_real_zero() {
        let db = test_db();
        insert_both_counters_day(&db, 0, 10.0, 0.0);
        stamp_day(&db, 0, 0, 24 * 60 - 1, all_day(None, None, Some(0.0)));
        let (_, is_, _) = cost_totals(&db, local_midnight_secs(0), local_midnight_secs(1));
        assert_close(is_, 0.0, "no standing charge was in force");
    }

    #[test]
    fn the_export_series_never_takes_the_import_standing_charge() {
        let db = test_db();
        insert_both_counters_day(&db, 0, 0.0, 20.0);
        stamp_day(
            &db,
            0,
            0,
            24 * 60 - 1,
            all_day(None, Some(0.15), Some(50.0)),
        );
        let flat = crate::settings::TariffConfig::flat(0.15);
        let start = local_midnight_secs(0);
        let series = db
            .query_cost_breakdown(
                &window(start, local_midnight_secs(1)),
                1800,
                "today_export_kwh",
                &flat,
                0.15,
                0.0,
            )
            .unwrap();
        assert_close(
            series.last().unwrap().standing_gbp,
            0.0,
            "export has no standing",
        );
    }

    #[test]
    fn stamped_totals_do_not_depend_on_the_bucket_size() {
        let db = test_db();
        insert_both_counters_day(&db, 0, 10.0, 20.0);
        insert_both_counters_day(&db, 1, 10.0, 20.0);
        stamp_day(
            &db,
            0,
            0,
            12 * 60,
            all_day(Some(0.10), Some(0.05), Some(25.0)),
        );
        stamp_day(
            &db,
            1,
            0,
            24 * 60 - 1,
            all_day(Some(0.20), Some(0.0), Some(30.0)),
        );
        let flat = crate::settings::TariffConfig::flat(0.30);
        let total = |bucket: i64| {
            let points = db
                .query_cost_breakdown(
                    &window(local_midnight_secs(0), local_midnight_secs(2)),
                    bucket,
                    "today_import_kwh",
                    &flat,
                    0.30,
                    60.0,
                )
                .unwrap();
            let last = points.last().unwrap();
            (last.energy_gbp, last.standing_gbp)
        };
        let (e30, s30) = total(1800);
        let (e_day, s_day) = total(86_400);
        assert_close(e30, e_day, "energy");
        assert_close(s30, s_day, "standing");
        assert_close(s30, 0.25 + 0.30, "standing as recorded");
    }

    #[test]
    fn walk_matrix_export_only_no_gap_single_day() {
        // 20 kWh exported 09:00–15:00 at flat £0.15 → £3.00 income,
        // standing applies to import series only.
        let db = test_db();
        insert_export_day(&db, 0, 20.0, 9 * 60, 15 * 60);
        let m = local_midnight_secs(0);
        let (ie, is_, ee) = cost_totals(&db, m, local_midnight_secs(1));
        assert_close(ie, 0.0, "import energy");
        assert_close(is_, 0.60, "standing");
        assert_close(ee, 3.0, "export income");
    }

    #[test]
    fn walk_matrix_import_and_export_same_day() {
        // Both counters active on the same day: import £3.00 + standing,
        // export £3.00 income. Neither contaminates the other.
        let db = test_db();
        insert_both_counters_day(&db, 0, 10.0, 20.0);
        let m = local_midnight_secs(0);
        let (ie, is_, ee) = cost_totals(&db, m, local_midnight_secs(1));
        assert_close(ie, 3.0, "import energy");
        assert_close(is_, 0.60, "standing");
        assert_close(ee, 3.0, "export income");
    }

    #[test]
    fn walk_matrix_neither_import_nor_export() {
        // Zero counters all day (genuinely no grid use): energy £0, but
        // standing still £0.60 — the user pays the standing charge anyway.
        let db = test_db();
        insert_both_counters_day(&db, 0, 0.0, 0.0);
        let m = local_midnight_secs(0);
        let (ie, is_, ee) = cost_totals(&db, m, local_midnight_secs(1));
        assert_close(ie, 0.0, "import energy");
        assert_close(is_, 0.60, "standing");
        assert_close(ee, 0.0, "export income");
    }

    #[test]
    fn walk_matrix_export_larger_than_import() {
        // 20 kWh export / 5 kWh import on the same day. Export income
        // (£3.00) exceeds import energy cost (£1.50) — net credit. Both
        // series independent; standing unaffected by direction mix.
        let db = test_db();
        insert_both_counters_day(&db, 0, 5.0, 20.0);
        let m = local_midnight_secs(0);
        let (ie, is_, ee) = cost_totals(&db, m, local_midnight_secs(1));
        assert_close(ie, 1.5, "import energy");
        assert_close(is_, 0.60, "standing");
        assert_close(ee, 3.0, "export income");
    }

    #[test]
    fn walk_matrix_import_equals_export_same_day() {
        // Exactly equal volumes: import £3.00 / export £3.00.
        let db = test_db();
        insert_both_counters_day(&db, 0, 10.0, 10.0);
        let m = local_midnight_secs(0);
        let (ie, is_, ee) = cost_totals(&db, m, local_midnight_secs(1));
        assert_close(ie, 3.0, "import energy");
        assert_close(is_, 0.60, "standing");
        assert_close(ee, 1.5, "export income");
    }

    #[test]
    fn walk_matrix_two_days_import_with_short_overnight_gap() {
        // Day 1: 10 kWh, last reading 23:30. Day 2's first reading lands
        // 01:30 (2 h gap ≤ 4 h threshold) with the counter already at 0.5 —
        // the short-gap branch credits that chunk. Day-2 readings run
        // 01:30→21:30, ramping the counter to 0.5 + 5.5×40/47 ≈ 5.181.
        // Telescoping: day 2 contributes its final counter value, so
        // total = (10 + 5.181) × £0.30 ≈ £4.554.
        let db = test_db();
        insert_both_counters_day(&db, 0, 10.0, 0.0);
        let m1 = local_midnight_secs(0);
        let m2 = local_midnight_secs(1);
        let day2_final = 0.5 + 5.5 * (40.0 / 47.0);
        for step in 0..48i64 {
            let ts = m2 + (90 * 60) + step * 1800;
            if ts >= m2 + 22 * 3600 {
                break;
            }
            let frac = (step as f64) / 47.0;
            db.insert_reading(&make_snapshot_with_kwh(ts, (0.5 + 5.5 * frac) as f32, 0.0));
        }
        let (ie, is_, _ee) = cost_totals(&db, m1, local_midnight_secs(2));
        let expected = (10.0 + day2_final) * 0.30;
        assert!(
            (ie - expected).abs() < 0.05,
            "import energy {ie} != ~£{expected:.3} (short gap credits the chunk)"
        );
        assert_close(is_, 1.20, "two-day standing");
    }

    #[test]
    fn walk_matrix_two_days_import_with_long_overnight_gap() {
        // Day 2's first reading lands 06:00 — 6.5 h after the last day-1
        // reading (23:30), beyond the 4 h threshold — so the unknown
        // pre-reading chunk (0.5 kWh) is dropped (delta 0, baseline
        // resynced to 0.5). Day-2 readings run 06:00→21:30, counter ends
        // at 0.5 + 5.5×31/47 ≈ 4.128; day 2 contributes 4.128 − 0.5.
        // Total = (10 + 3.628) × £0.30 ≈ £4.088.
        let db = test_db();
        insert_both_counters_day(&db, 0, 10.0, 0.0);
        let m1 = local_midnight_secs(0);
        let m2 = local_midnight_secs(1);
        let day2_final = 0.5 + 5.5 * (31.0 / 47.0);
        for step in 0..48i64 {
            let ts = m2 + (6 * 3600) + step * 1800;
            if ts >= m2 + 22 * 3600 {
                break;
            }
            let frac = (step as f64) / 47.0;
            db.insert_reading(&make_snapshot_with_kwh(ts, (0.5 + 5.5 * frac) as f32, 0.0));
        }
        let (ie, _is, _ee) = cost_totals(&db, m1, local_midnight_secs(2));
        let expected = (10.0 + (day2_final - 0.5)) * 0.30;
        assert!(
            (ie - expected).abs() < 0.05,
            "import energy {ie} != ~£{expected:.3} (long gap drops the chunk)"
        );
    }

    #[test]
    fn walk_matrix_rolling_midday_window_drops_leading_energy() {
        // Rolling window [12:00, 12:00): the first in-window reading's
        // counter value (5 kWh accumulated before noon) is pre-window
        // energy — must NOT be credited. Only 12:00→18:00 deltas (5 kWh)
        // count. Standing: window touches 2 local days → £1.20.
        let db = test_db();
        insert_import_day(&db, 0, 10.0, 6 * 60, 18 * 60);
        let m = local_midnight_secs(0);
        let start = m + 12 * 3600;
        let end = m + 36 * 3600;
        let (ie, is_, _ee) = cost_totals(&db, start, end);
        assert!(
            (ie - 1.5).abs() < 0.1,
            "import energy {ie} != ~£1.50 (rolling window drops pre-window energy)"
        );
        assert_close(is_, 1.20, "rolling window standing (2 days)");
    }

    #[test]
    fn walk_matrix_zero_standing_charge_leaves_pure_energy() {
        // Standing 0: totals are pure energy regardless of window shape.
        let db = test_db();
        insert_both_counters_day(&db, 0, 10.0, 20.0);
        let (ie, is_, ee) = {
            let flat_imp = crate::settings::TariffConfig::flat(0.30);
            let flat_exp = crate::settings::TariffConfig::flat(0.15);
            let imp = db
                .query_cost_breakdown(
                    &window(local_midnight_secs(0), local_midnight_secs(1)),
                    1800,
                    "today_import_kwh",
                    &flat_imp,
                    0.30,
                    0.0,
                )
                .unwrap();
            let exp = db
                .query_cost_breakdown(
                    &window(local_midnight_secs(0), local_midnight_secs(1)),
                    1800,
                    "today_export_kwh",
                    &flat_exp,
                    0.15,
                    0.0,
                )
                .unwrap();
            (
                imp.last().map(|p| p.energy_gbp).unwrap_or(0.0),
                imp.last().map(|p| p.standing_gbp).unwrap_or(0.0),
                exp.last().map(|p| p.energy_gbp).unwrap_or(0.0),
            )
        };
        assert_close(ie, 3.0, "energy with zero standing");
        assert_close(is_, 0.0, "zero standing");
        assert_close(ee, 3.0, "export income with zero standing");
    }

    #[test]
    fn octopus_consumption_upserts_and_aggregates_separate_streams() {
        let db = test_db();
        let row = |kind: &str, start: i64, value: f64| OctopusConsumptionRow {
            meter_kind: kind.to_string(),
            meter_point: "point".to_string(),
            meter_serial: "serial".to_string(),
            interval_start: start,
            interval_end: start + 1800,
            consumption: value,
        };
        db.upsert_octopus_consumption(
            &[
                row("electricity_import", 1000, 1.0),
                row("electricity_import", 2800, 2.0),
                row("electricity_export", 1000, 0.5),
                row("gas", 1000, 3.0),
            ],
            5000,
        )
        .unwrap();
        // A late supplier correction replaces the original interval.
        db.upsert_octopus_consumption(&[row("electricity_import", 1000, 1.5)], 6000)
            .unwrap();

        let result = db.query_octopus_consumption(1000, 5000, 3600).unwrap();
        assert_eq!(result["electricity_import"][0].v, 3.5);
        assert_eq!(result["electricity_export"][0].v, 0.5);
        assert_eq!(result["gas"][0].v, 3.0);
        assert_eq!(db.octopus_bounds(), Some((1000, 4600)));

        assert_eq!(db.octopus_sync_cursor("stream"), None);
        db.set_octopus_sync_cursor("stream", 1234, true).unwrap();
        assert_eq!(db.octopus_sync_cursor("stream"), Some((1234, true)));
    }

    #[test]
    fn migrates_development_tariff_schema_to_day_night_rate_types() {
        let dir = unique_test_dir("givenergy-history-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("legacy-octopus.db");
        let _ = std::fs::remove_file(&path);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE octopus_tariff_prices (
                meter_kind TEXT NOT NULL, meter_point TEXT NOT NULL,
                tariff_code TEXT NOT NULL, valid_from INTEGER NOT NULL,
                valid_to INTEGER, value_inc_vat REAL NOT NULL,
                is_standing INTEGER NOT NULL,
                PRIMARY KEY (meter_kind, meter_point, tariff_code, valid_from, is_standing)
             );
             INSERT INTO octopus_tariff_prices VALUES
                ('electricity_import','point','E-2R-VAR-22-11-01-H',100,NULL,30.0,0);",
        )
        .unwrap();
        drop(conn);

        let db = HistoryDb::open(&path).unwrap();
        assert!(db.has_octopus_tariff_prices(
            "electricity_import",
            "point",
            "E-2R-VAR-22-11-01-H",
            "standard"
        ));
        db.upsert_octopus_tariff_prices(&[
            OctopusTariffPriceRow {
                meter_kind: "electricity_import".to_string(),
                meter_point: "point".to_string(),
                tariff_code: "E-2R-VAR-22-11-01-H".to_string(),
                valid_from: 100,
                valid_to: None,
                value_inc_vat: 10.0,
                rate_type: "night".to_string(),
            },
            OctopusTariffPriceRow {
                meter_kind: "electricity_import".to_string(),
                meter_point: "point".to_string(),
                tariff_code: "E-2R-VAR-22-11-01-H".to_string(),
                valid_from: 100,
                valid_to: None,
                value_inc_vat: 30.0,
                rate_type: "day".to_string(),
            },
        ])
        .unwrap();
        assert!(db.has_octopus_tariff_prices(
            "electricity_import",
            "point",
            "E-2R-VAR-22-11-01-H",
            "day"
        ));
        assert!(db.has_octopus_tariff_prices(
            "electricity_import",
            "point",
            "E-2R-VAR-22-11-01-H",
            "night"
        ));
    }

    #[test]
    fn octopus_billing_applies_historical_rates_and_daily_standing_charges() {
        let db = test_db();
        let start = chrono::DateTime::parse_from_rfc3339("2025-01-15T00:00:00Z")
            .unwrap()
            .timestamp();
        let end = start + 86400;
        let consumption = |kind: &str, point: &str, value: f64| OctopusConsumptionRow {
            meter_kind: kind.to_string(),
            meter_point: point.to_string(),
            meter_serial: format!("{point}-serial"),
            interval_start: start + 1800,
            interval_end: start + 3600,
            consumption: value,
        };
        db.upsert_octopus_consumption(
            &[
                consumption("electricity_import", "import", 10.0),
                consumption("electricity_export", "export", 2.0),
                consumption("gas", "gas", 5.0),
            ],
            end,
        )
        .unwrap();
        let tariff = |kind: &str, point: &str, value: f64, rate_type: &str| OctopusTariffPriceRow {
            meter_kind: kind.to_string(),
            meter_point: point.to_string(),
            tariff_code: format!("tariff-{kind}"),
            valid_from: start - 86400,
            valid_to: Some(end + 86400),
            value_inc_vat: value,
            rate_type: rate_type.to_string(),
        };
        db.upsert_octopus_tariff_prices(&[
            tariff("electricity_import", "import", 20.0, "standard"),
            tariff("electricity_import", "import", 50.0, "standing"),
            tariff("electricity_export", "export", 15.0, "standard"),
            tariff("gas", "gas", 10.0, "standard"),
            tariff("gas", "gas", 30.0, "standing"),
        ])
        .unwrap();

        let report = db.query_octopus_billing(start, end, true, 30, 450).unwrap();
        assert_eq!(report.daily.len(), 1);
        assert_eq!(report.monthly.len(), 1);
        assert_eq!(report.yearly.len(), 1);
        assert!((report.daily[0].summary.electricity_total_cost_gbp - 2.5).abs() < 1e-9);
        assert!((report.daily[0].summary.gas_total_cost_gbp.unwrap() - 0.8).abs() < 1e-9);
        assert!((report.totals.electricity_energy_cost_gbp - 2.0).abs() < 1e-9);
        assert!((report.totals.electricity_standing_cost_gbp - 0.5).abs() < 1e-9);
        assert!((report.totals.electricity_total_cost_gbp - 2.5).abs() < 1e-9);
        assert!((report.totals.export_income_gbp - 0.3).abs() < 1e-9);
        assert!((report.totals.gas_total_cost_gbp.unwrap() - 0.8).abs() < 1e-9);
        assert!((report.totals.net_cost_gbp.unwrap() - 3.0).abs() < 1e-9);
        assert!(report.totals.pricing_complete);

        let cubic_metres = db
            .query_octopus_billing(start, end, false, 30, 450)
            .unwrap();
        assert!(!cubic_metres.gas_cost_available);
        assert_eq!(cubic_metres.totals.gas_total_cost_gbp, None);
        assert_eq!(cubic_metres.totals.net_cost_gbp, None);
        assert!((cubic_metres.totals.gas_standing_cost_gbp - 0.3).abs() < 1e-9);
    }

    #[test]
    fn octopus_billing_applies_economy7_day_and_night_rates() {
        let db = test_db();
        let start = chrono::DateTime::parse_from_rfc3339("2025-01-15T00:00:00Z")
            .unwrap()
            .timestamp();
        let consumption = |offset: i64, value: f64| OctopusConsumptionRow {
            meter_kind: "electricity_import".to_string(),
            meter_point: "import".to_string(),
            meter_serial: "serial".to_string(),
            interval_start: start + offset,
            interval_end: start + offset + 1800,
            consumption: value,
        };
        db.upsert_octopus_consumption(
            &[consumption(3600, 2.0), consumption(12 * 3600, 3.0)],
            start + 86400,
        )
        .unwrap();
        let price = |rate_type: &str, value: f64| OctopusTariffPriceRow {
            meter_kind: "electricity_import".to_string(),
            meter_point: "import".to_string(),
            tariff_code: "E-2R-VAR-22-11-01-H".to_string(),
            valid_from: start - 1,
            valid_to: Some(start + 86400),
            value_inc_vat: value,
            rate_type: rate_type.to_string(),
        };
        db.upsert_octopus_tariff_prices(&[price("day", 30.0), price("night", 10.0)])
            .unwrap();

        let report = db
            .query_octopus_billing(start, start + 86400, true, 30, 450)
            .unwrap();
        assert!((report.totals.electricity_energy_cost_gbp - 1.1).abs() < 1e-9);
        assert!(report.totals.pricing_complete);
    }

    #[test]
    fn octopus_billing_uses_the_intelligent_go_hours_not_the_economy_7_ones() {
        // Night is 23:30-05:30 on Intelligent Octopus Go. 23:45 is night and
        // 06:00 is day, the opposite of the 00:30-07:30 Economy 7 default.
        let db = test_db();
        let start = chrono::DateTime::parse_from_rfc3339("2025-01-15T00:00:00Z")
            .unwrap()
            .timestamp();
        let consumption = |offset: i64, value: f64| OctopusConsumptionRow {
            meter_kind: "electricity_import".to_string(),
            meter_point: "import".to_string(),
            meter_serial: "serial".to_string(),
            interval_start: start + offset,
            interval_end: start + offset + 1800,
            consumption: value,
        };
        db.upsert_octopus_consumption(
            &[
                consumption(23 * 3600 + 45 * 60, 2.0),
                consumption(6 * 3600, 3.0),
            ],
            start + 86400,
        )
        .unwrap();
        let price = |rate_type: &str, value: f64| OctopusTariffPriceRow {
            meter_kind: "electricity_import".to_string(),
            meter_point: "import".to_string(),
            tariff_code: "E-1R-IOG-SMB-VAR-24-10-29-H".to_string(),
            valid_from: start - 1,
            valid_to: Some(start + 86400),
            value_inc_vat: value,
            rate_type: rate_type.to_string(),
        };
        db.upsert_octopus_tariff_prices(&[price("day", 30.0), price("night", 10.0)])
            .unwrap();

        let report = db
            .query_octopus_billing(start, start + 86400, true, 30, 450)
            .unwrap();
        // 2.0 kWh at night (10p) + 3.0 kWh by day (30p) = 110p.
        assert!((report.totals.electricity_energy_cost_gbp - 1.1).abs() < 1e-9);
    }

    #[test]
    fn octopus_comparison_reports_daily_differences_and_missing_intervals() {
        let db = test_db();
        let start = chrono::DateTime::parse_from_rfc3339("2025-01-15T00:00:00Z")
            .unwrap()
            .timestamp();
        let interval = |kind: &str, offset: i64, value: f64| OctopusConsumptionRow {
            meter_kind: kind.to_string(),
            meter_point: kind.to_string(),
            meter_serial: "serial".to_string(),
            interval_start: start + offset,
            interval_end: start + offset + 1800,
            consumption: value,
        };
        db.upsert_octopus_consumption(
            &[
                interval("electricity_import", 0, 1.0),
                interval("electricity_import", 1800, 2.0),
                interval("electricity_export", 0, 0.5),
            ],
            start + 86400,
        )
        .unwrap();
        db.set_octopus_sync_cursor("electricity_import:point:serial", start, true)
            .unwrap();
        db.set_octopus_sync_cursor("electricity_export:point:serial", start, true)
            .unwrap();
        db.insert_reading(&make_snapshot_with_kwh(start + 3600, 3.2, 0.4));

        let report = db.query_octopus_comparison(start, start + 86400).unwrap();
        assert_eq!(report.days.len(), 1);
        assert_eq!(report.days[0].import_intervals, 2);
        assert_eq!(report.days[0].missing_import_intervals, 46);
        assert_eq!(report.days[0].missing_export_intervals, 47);
        assert!((report.days[0].import_difference_kwh.unwrap() - 0.2).abs() < 1e-6);
        assert!((report.days[0].export_difference_kwh.unwrap() + 0.1).abs() < 1e-6);
        assert!(!report.gas_stream_available);
    }

    #[test]
    fn octopus_missing_interval_expectations_follow_uk_dst_days() {
        let db = test_db();
        db.set_octopus_sync_cursor("electricity_import:point:serial", 0, true)
            .unwrap();
        let spring_start = chrono::DateTime::parse_from_rfc3339("2025-03-30T00:00:00Z")
            .unwrap()
            .timestamp();
        let spring_end = chrono::DateTime::parse_from_rfc3339("2025-03-30T23:00:00Z")
            .unwrap()
            .timestamp();
        let spring = db
            .query_octopus_comparison(spring_start, spring_end)
            .unwrap();
        assert_eq!(spring.days[0].expected_import_intervals, 46);

        let autumn_start = chrono::DateTime::parse_from_rfc3339("2025-10-25T23:00:00Z")
            .unwrap()
            .timestamp();
        let autumn_end = chrono::DateTime::parse_from_rfc3339("2025-10-27T00:00:00Z")
            .unwrap()
            .timestamp();
        let autumn = db
            .query_octopus_comparison(autumn_start, autumn_end)
            .unwrap();
        assert_eq!(autumn.days[0].expected_import_intervals, 50);
    }

    #[test]
    fn octopus_billing_uses_supplier_half_even_interval_rounding() {
        let db = test_db();
        let start = 1_700_000_000;
        let make = |serial: &str, offset: i64, usage: f64| OctopusConsumptionRow {
            meter_kind: "electricity_import".to_string(),
            meter_point: "import".to_string(),
            meter_serial: serial.to_string(),
            interval_start: start + offset,
            interval_end: start + offset + 1800,
            consumption: usage,
        };
        db.upsert_octopus_consumption(&[make("a", 0, 0.015), make("b", 1800, 0.025)], start + 4000)
            .unwrap();
        db.upsert_octopus_tariff_prices(&[OctopusTariffPriceRow {
            meter_kind: "electricity_import".to_string(),
            meter_point: "import".to_string(),
            tariff_code: "tariff".to_string(),
            valid_from: start - 1,
            valid_to: Some(start + 4000),
            value_inc_vat: 100.0,
            rate_type: "standard".to_string(),
        }])
        .unwrap();
        let report = db
            .query_octopus_billing(start, start + 4000, true, 30, 450)
            .unwrap();
        // Both intervals bill as 0.02 kWh at £1/kWh.
        assert!((report.totals.electricity_energy_cost_gbp - 0.04).abs() < 1e-9);
    }

    #[test]
    fn octopus_billing_marks_missing_interval_prices_incomplete() {
        let db = test_db();
        db.upsert_octopus_consumption(
            &[OctopusConsumptionRow {
                meter_kind: "electricity_import".to_string(),
                meter_point: "import".to_string(),
                meter_serial: "serial".to_string(),
                interval_start: 1_700_000_000,
                interval_end: 1_700_001_800,
                consumption: 1.0,
            }],
            1_700_002_000,
        )
        .unwrap();
        let report = db
            .query_octopus_billing(1_699_999_000, 1_700_003_000, true, 30, 450)
            .unwrap();
        assert!(!report.totals.pricing_complete);
        assert_eq!(report.totals.electricity_total_cost_gbp, 0.0);
    }

    fn make_snapshot(ts: i64, soc: u8, solar: i32) -> InverterSnapshot {
        InverterSnapshot {
            timestamp: ts,
            soc,
            solar_power: solar,
            ..Default::default()
        }
    }

    fn make_snapshot_with_kwh(ts: i64, import_kwh: f32, export_kwh: f32) -> InverterSnapshot {
        InverterSnapshot {
            timestamp: ts,
            today_import_kwh: import_kwh,
            today_export_kwh: export_kwh,
            ..Default::default()
        }
    }

    fn local_noon_ms(day_offset: i64) -> i64 {
        let date = Local::now().date_naive() + chrono::Duration::days(day_offset);
        let naive = date.and_hms_opt(12, 0, 0).unwrap();
        Local
            .from_local_datetime(&naive)
            .earliest()
            .unwrap()
            .timestamp_millis()
    }

    fn local_noon_secs(day_offset: i64) -> i64 {
        let date = Local::now().date_naive() + chrono::Duration::days(day_offset);
        let naive = date.and_hms_opt(12, 0, 0).unwrap();
        Local
            .from_local_datetime(&naive)
            .earliest()
            .unwrap()
            .timestamp()
    }

    #[test]
    fn open_creates_db() {
        let _db = test_db();
    }

    #[test]
    fn insert_and_query_raw() {
        let db = test_db();

        let base = 1700000000i64;
        db.insert_reading(&make_snapshot(base, 50, 1000));
        db.insert_reading(&make_snapshot(base + 60, 55, 1200));
        db.insert_reading(&make_snapshot(base + 120, 60, 800));

        // Use a very large range to ensure all data falls within the window,
        // regardless of current wall-clock time.
        let result = db
            .query_history(
                100_000_000,
                60,
                0,
                &["soc".to_string(), "solar_power".to_string()],
                None,
            )
            .unwrap();

        let soc_points: Vec<TimePoint> =
            serde_json::from_value(result.get("soc").cloned().unwrap()).unwrap();
        assert!(
            soc_points.len() >= 2,
            "Expected >= 2 SOC points, got {}",
            soc_points.len()
        );

        let solar_points: Vec<TimePoint> =
            serde_json::from_value(result.get("solar_power").cloned().unwrap()).unwrap();
        assert!(
            solar_points.len() >= 2,
            "Expected >= 2 solar points, got {}",
            solar_points.len()
        );
    }

    #[test]
    fn energy_summary_accumulates_resets_and_exact_window_boundaries() {
        let db = test_db();
        let start = 1_700_000_000i64;
        let end = start + 4500;
        let samples = [
            (start - 900, 4.0),
            (start, 5.0),
            (start + 900, 6.0),
            (start + 1800, 0.0),
            (start + 2700, 1.0),
            (start + 3600, 2.0),
            (end, 3.0),
        ];
        for (timestamp, value) in samples {
            db.insert_reading(&InverterSnapshot {
                timestamp,
                today_solar_kwh: value,
                today_charge_kwh: value * 2.0,
                today_discharge_kwh: value * 3.0,
                today_import_kwh: value * 4.0,
                today_export_kwh: value * 5.0,
                home_energy_today_kwh: value * 6.0,
                ..Default::default()
            });
        }

        let summary = db
            .query_energy_summary(&HistoryWindow {
                range_secs: 0,
                offset: 0,
                explicit_window: Some((start, end)),
            })
            .unwrap();

        // 5 -> 6 before reset contributes 1 kWh; the fresh counter then
        // reaches 3 kWh at the end boundary, for 4 kWh in the window.
        assert!((summary.solar_generated_kwh - 4.0).abs() < 1e-6);
        assert!((summary.battery_charged_kwh - 8.0).abs() < 1e-6);
        assert!((summary.battery_discharged_kwh - 12.0).abs() < 1e-6);
        assert!((summary.grid_imported_kwh - 16.0).abs() < 1e-6);
        assert!((summary.grid_exported_kwh - 20.0).abs() < 1e-6);
        assert!((summary.home_consumed_kwh - 24.0).abs() < 1e-6);
    }

    #[test]
    fn gen3_dawn_decode_sanitize_and_history_agree_on_pv_generation() {
        assert_dawn_decode_sanitize_and_history_agree(
            318,
            crate::inverter::model::DeviceType::Gen3Hybrid,
        );
        // A Gen 3 on ARM 302 or earlier differs only in its schedule (#519).
        assert_dawn_decode_sanitize_and_history_agree(
            300,
            crate::inverter::model::DeviceType::Gen3HybridLegacyFw,
        );
    }

    #[test]
    fn gen1_and_gen2_dawn_history_does_not_count_inverter_output_as_pv() {
        // Issue #419: the same IR(44) ramp on hybrids outside the #338 fix
        // inflated the period's Generated total by the overnight ramp.
        use crate::inverter::model::DeviceType;
        assert_dawn_decode_sanitize_and_history_agree(0, DeviceType::Gen1Hybrid);
        assert_dawn_decode_sanitize_and_history_agree(800, DeviceType::Gen2Hybrid);
    }

    fn assert_dawn_decode_sanitize_and_history_agree(
        arm_fw: u16,
        expected_type: crate::inverter::model::DeviceType,
    ) {
        use crate::inverter::decoder::decode_snapshot;
        use crate::inverter::sanitizer::{
            sanitize_snapshot, ConsecutiveSuspectCounts, DeltaCorrectionCounts, RateReleaseCounts,
        };
        use crate::modbus::client::BlockRead;
        use crate::modbus::registers::{RegisterBlock, RegisterType};

        let db = test_db();
        let start = chrono::DateTime::parse_from_rfc3339("2026-09-26T06:00:00Z")
            .unwrap()
            .timestamp();
        let mut previous = None;
        let mut pending_mode = None;
        let mut delta_corrections = DeltaCorrectionCounts::default();
        let mut suspect_counts = ConsecutiveSuspectCounts::default();
        let mut rate_release_counts = RateReleaseCounts::default();

        // IR(44) rises to 0.5 kWh before either string has produced 0.1 kWh.
        // Then the real per-string counters rise to 0.9 kWh, as in #338.
        for (offset, pv1, pv2, ir44) in [
            (0, 0, 0, 0),
            (300, 0, 0, 1),
            (600, 0, 0, 3),
            (900, 0, 0, 5),
            (1200, 1, 0, 5),
            (2400, 2, 2, 8),
            (3600, 5, 4, 14),
        ] {
            let mut input = vec![0u16; 60];
            input[5] = 2300;
            input[13] = 5000;
            input[17] = pv1;
            input[19] = pv2;
            input[44] = ir44;
            input[59] = 50;
            let mut holding = vec![0u16; 60];
            holding[0] = 0x2001;
            holding[21] = arm_fw; // ARM firmware picks the hybrid generation.
            let input_block = Box::leak(Box::new(RegisterBlock {
                start: 0,
                count: 60,
                register_type: RegisterType::Input,
                name: "input_0_59",
            }));
            let holding_block = Box::leak(Box::new(RegisterBlock {
                start: 0,
                count: 60,
                register_type: RegisterType::Holding,
                name: "holding_0_59",
            }));
            let mut snap = decode_snapshot(&[
                BlockRead {
                    block: input_block,
                    data: input,
                },
                BlockRead {
                    block: holding_block,
                    data: holding,
                },
            ]);
            snap.timestamp = start + offset;
            assert_eq!(snap.device_type, expected_type);
            sanitize_snapshot(
                &mut snap,
                previous.as_ref(),
                false,
                &mut pending_mode,
                &mut delta_corrections,
                &mut suspect_counts,
                &mut rate_release_counts,
            );
            assert!((snap.today_solar_kwh - (pv1 + pv2) as f32 * 0.1).abs() < 1e-5);
            db.insert_reading(&snap);
            previous = Some(snap);
        }

        let fields = ["today_solar_kwh", "today_pv1_kwh", "today_pv2_kwh"]
            .map(str::to_string)
            .to_vec();
        let chart = db
            .query_history(3601, 300, 0, &fields, Some((start, start + 3601)))
            .unwrap();
        let total: Vec<TimePoint> =
            serde_json::from_value(chart["today_solar_kwh"].clone()).unwrap();
        let pv1: Vec<TimePoint> = serde_json::from_value(chart["today_pv1_kwh"].clone()).unwrap();
        let pv2: Vec<TimePoint> = serde_json::from_value(chart["today_pv2_kwh"].clone()).unwrap();
        assert_eq!(total.len(), 7);
        assert_eq!(pv1.len(), 7);
        assert_eq!(pv2.len(), 7);
        for (index, expected) in [0.0, 0.0, 0.0, 0.0, 0.1, 0.4, 0.9].into_iter().enumerate() {
            assert!((total[index].v - expected).abs() < 1e-5, "bucket {index}");
            assert!((total[index].v - pv1[index].v - pv2[index].v).abs() < 1e-5);
        }
        assert!(pv1[..4].iter().all(|point| point.v == 0.0));
        assert!(pv2[..4].iter().all(|point| point.v == 0.0));
        let summary = db
            .query_energy_summary(&HistoryWindow {
                range_secs: 0,
                offset: 0,
                explicit_window: Some((start, start + 3601)),
            })
            .unwrap();
        assert!(
            (summary.solar_generated_kwh - 0.9).abs() < 1e-5,
            "phantom IR(44) ramp must not be added to generated energy: {summary:?}"
        );
    }

    #[test]
    fn energy_summary_ignores_a_repeated_near_zero_reset_within_the_day() {
        let db = test_db();
        let start = 1_700_100_000i64;
        for (offset, value) in [
            (-60, 10.0),  // Yesterday's final counter.
            (0, 0.0),     // The real daily reset.
            (300, 0.4),   // A phantom segment after the reset.
            (600, 0.0),   // False second reset.
            (900, 0.0),   // Keep the false reset looking genuine.
            (3600, 10.7), // Real generation later in the day.
        ] {
            db.insert_reading(&InverterSnapshot {
                timestamp: start + offset,
                today_solar_kwh: value,
                ..Default::default()
            });
        }

        let summary = db
            .query_energy_summary(&HistoryWindow {
                range_secs: 0,
                offset: 0,
                explicit_window: Some((start, start + 3601)),
            })
            .unwrap();

        assert!(
            (summary.solar_generated_kwh - 10.7).abs() < 1e-5,
            "a repeated near-zero reset must not add the phantom segment: {summary:?}"
        );
    }

    #[test]
    fn energy_summary_counts_resets_on_separate_days() {
        let db = test_db();
        let start = 1_700_200_000i64;
        for (offset, value) in [
            (-60, 10.0),
            (0, 0.0),
            (3600, 4.0),
            (24 * 3600, 0.0),
            (25 * 3600, 1.5),
        ] {
            db.insert_reading(&InverterSnapshot {
                timestamp: start + offset,
                today_solar_kwh: value,
                ..Default::default()
            });
        }

        let summary = db
            .query_energy_summary(&HistoryWindow {
                range_secs: 0,
                offset: 0,
                explicit_window: Some((start, start + 25 * 3600 + 1)),
            })
            .unwrap();

        assert!((summary.solar_generated_kwh - 5.5).abs() < 1e-5);
    }

    #[test]
    fn energy_summary_rejects_counter_spikes_without_recounting_recovery() {
        let db = test_db();
        let start = 1_700_100_000i64;
        for (offset, value) in [(0, 5.0), (60, 5000.0), (120, 5.2), (180, 5.4)] {
            db.insert_reading(&InverterSnapshot {
                timestamp: start + offset,
                today_solar_kwh: value,
                ..Default::default()
            });
        }

        let summary = db
            .query_energy_summary(&HistoryWindow {
                range_secs: 0,
                offset: 0,
                explicit_window: Some((start, start + 181)),
            })
            .unwrap();
        assert!(
            (summary.solar_generated_kwh - 0.4).abs() < 1e-5,
            "counter recovery was recounted: {summary:?}"
        );
    }

    #[test]
    fn energy_summary_falls_back_to_power_with_app_sign_conventions() {
        let db = test_db();
        let start = 1_700_200_000i64;
        for offset in [0, 60, 120] {
            db.insert_reading(&InverterSnapshot {
                timestamp: start + offset,
                solar_power: 1000,
                home_power: 750,
                battery_power: -500,
                grid_power: -250,
                // Reproduce firmware that leaves every daily counter at zero.
                ..Default::default()
            });
        }

        let summary = db
            .query_energy_summary(&HistoryWindow {
                range_secs: 0,
                offset: 0,
                explicit_window: Some((start, start + 121)),
            })
            .unwrap();
        assert!((summary.solar_generated_kwh - 1.0 / 30.0).abs() < 1e-6);
        assert!((summary.home_consumed_kwh - 0.025).abs() < 1e-6);
        assert!((summary.battery_charged_kwh - 1.0 / 60.0).abs() < 1e-6);
        assert!(summary.battery_discharged_kwh.abs() < 1e-9);
        assert!((summary.grid_imported_kwh - 1.0 / 120.0).abs() < 1e-6);
        assert!(summary.grid_exported_kwh.abs() < 1e-9);
    }

    #[test]
    fn rejects_unknown_fields() {
        let db = test_db();
        let result = db
            .query_history(600, 60, 0, &["DROP TABLE readings".to_string()], None)
            .unwrap();
        assert!(result.is_empty());
    }

    /// Regression for the directional sign-cancellation bug: within a single
    /// bucket that contains both charging and discharging, the net
    /// `AVG(battery_power)`
    /// cancels toward 0 - which is exactly what the old client-side sign split
    /// saw, collapsing both directional series. The derived `_charge_power` /
    /// `_discharge_power` (and grid import/export) fields must instead report
    /// each direction's true average magnitude, because the split happens
    /// inside the aggregate.
    #[test]
    fn directional_fields_do_not_cancel_within_a_bucket() {
        let db = test_db();
        let base = 1_700_000_000i64;

        // Four readings inside one bucket. Battery nets to exactly 0
        // (-2000, +2000, -1000, +1000) yet charges in two and discharges in
        // two. Grid imports (-3000, -1000) and exports (+2000, +500) in the
        // same bucket. (Sign convention: battery/grid negative = charge/import.)
        let samples = [
            (base, -2000i32, -3000i32),
            (base + 60, 2000, 2000),
            (base + 120, -1000, -1000),
            (base + 180, 1000, 500),
        ];
        for (ts, battery_power, grid_power) in samples {
            db.insert_reading(&InverterSnapshot {
                timestamp: ts,
                battery_power,
                grid_power,
                ..Default::default()
            });
        }

        // One 24h bucket so all four readings aggregate together - the coarse
        // bucket case where the broken client split flat-lined.
        let result = db
            .query_history(
                100_000_000,
                86_400,
                0,
                &[
                    "battery_power".to_string(),
                    CHARGE_POWER_FIELD.to_string(),
                    DISCHARGE_POWER_FIELD.to_string(),
                    GRID_IMPORT_POWER_FIELD.to_string(),
                    GRID_EXPORT_POWER_FIELD.to_string(),
                ],
                None,
            )
            .unwrap();

        let single = |field: &str| -> f64 {
            let pts: Vec<TimePoint> =
                serde_json::from_value(result.get(field).cloned().unwrap()).unwrap();
            assert_eq!(
                pts.len(),
                1,
                "expected one bucket for {field}, got {}",
                pts.len()
            );
            pts[0].v
        };

        // Net average cancels to ~0 - the symptom the directional fields fix.
        assert!(
            single("battery_power").abs() < 1.0,
            "net battery_power should cancel to ~0, got {}",
            single("battery_power"),
        );

        // charge magnitudes 2000,0,1000,0 -> avg 750; discharge 0,2000,0,1000 -> 750.
        assert!((single(CHARGE_POWER_FIELD) - 750.0).abs() < 0.01);
        assert!((single(DISCHARGE_POWER_FIELD) - 750.0).abs() < 0.01);
        // import magnitudes 3000,0,1000,0 -> avg 1000; export 0,2000,0,500 -> 625.
        assert!((single(GRID_IMPORT_POWER_FIELD) - 1000.0).abs() < 0.01);
        assert!((single(GRID_EXPORT_POWER_FIELD) - 625.0).abs() < 0.01);
    }

    /// Directional fields bypass the column whitelist via an exact name->SQL
    /// map, so a lookalike / injection-shaped field name must still be rejected
    /// with no SQL built.
    #[test]
    fn rejects_directional_lookalike_field() {
        let db = test_db();
        let result = db
            .query_history(
                600,
                60,
                0,
                &["_charge_power; DROP TABLE readings".to_string()],
                None,
            )
            .unwrap();
        assert!(result.is_empty());
    }

    /// One bad field name must not poison the whole query: the unknown
    /// field is silently skipped, while every known field still returns
    /// its data. The HTTP layer relies on this to keep custom tabs working
    /// after the directional fields (or any future derived field) are
    /// added to the request list.
    #[test]
    fn unknown_field_does_not_shadow_known_fields() {
        let db = test_db();
        // Use the standard 'window covers everything' range from the
        // other history tests so the single inserted reading is always
        // inside the query window regardless of wall-clock time.
        let base = 1_700_000_000i64;
        db.insert_reading(&InverterSnapshot {
            timestamp: base,
            battery_power: -1500,
            grid_power: 800,
            ..Default::default()
        });
        let result = db
            .query_history(
                100_000_000,
                60,
                0,
                &[
                    CHARGE_POWER_FIELD.to_string(),
                    "_not_a_real_field".to_string(),
                    "solar_power".to_string(),
                    GRID_EXPORT_POWER_FIELD.to_string(),
                ],
                None,
            )
            .unwrap();
        // Known fields returned non-empty…
        assert!(result.get(CHARGE_POWER_FIELD).is_some());
        assert!(result.get(GRID_EXPORT_POWER_FIELD).is_some());
        assert!(result.get("solar_power").is_some());
        // …and the unknown one did not appear.
        assert!(result.get("_not_a_real_field").is_none());
        // Spot-check a value: that one reading was pure charge and pure
        // export, so the directional avg equals the reading itself.
        let charge_pts: Vec<TimePoint> =
            serde_json::from_value(result.get(CHARGE_POWER_FIELD).cloned().unwrap()).unwrap();
        assert_eq!(charge_pts.len(), 1);
        assert!((charge_pts[0].v - 1500.0).abs() < 0.01);
    }

    /// A bucket with exclusively charging readings must report full
    /// magnitude on the charge series and exactly 0 on the discharge
    /// series. Symmetrically, a pure-discharge bucket must report 0 on
    /// the charge series. The cancellation test alone does not exercise
    /// the polarity branches - both `> 0` and `< 0` need at least one
    /// direct hit each so an off-by-one sign flip in the SQL `CASE WHEN`
    /// would be caught.
    #[test]
    fn directional_polarity_branches_are_correct() {
        let db = test_db();
        // Use a small bucket (60s) so each cluster reliably lands in its
        // own bucket rather than getting aggregated together.
        let bucket_secs = 60i64;
        let t0 = 1_700_100_000i64; // arbitrary non-overlapping base

        // Bucket A: three pure-charge readings (-400, -1000, -600 W),
        // all inside the bucket starting at t0.
        for (i, watts) in [-400i32, -1000, -600].iter().enumerate() {
            db.insert_reading(&InverterSnapshot {
                timestamp: t0 + (i as i64) * 10, // 0s, 10s, 20s
                battery_power: *watts,
                ..Default::default()
            });
        }
        // Bucket B: three pure-discharge readings (300, 700, 500 W) in a
        // separate bucket starting at t0 + 120s (well past the 60s bucket
        // boundary, so they aggregate on their own).
        for (i, watts) in [300i32, 700, 500].iter().enumerate() {
            db.insert_reading(&InverterSnapshot {
                timestamp: t0 + 120 + (i as i64) * 10, // 120s, 130s, 140s
                battery_power: *watts,
                ..Default::default()
            });
        }

        let result = db
            .query_history(
                100_000_000,
                bucket_secs,
                0,
                &[
                    CHARGE_POWER_FIELD.to_string(),
                    DISCHARGE_POWER_FIELD.to_string(),
                ],
                None,
            )
            .unwrap();

        let pts = |f: &str| -> Vec<TimePoint> {
            serde_json::from_value(result.get(f).cloned().unwrap()).unwrap()
        };

        let charge_pts = pts(CHARGE_POWER_FIELD);
        let discharge_pts = pts(DISCHARGE_POWER_FIELD);
        assert_eq!(
            charge_pts.len(),
            2,
            "expected two charge buckets, got {charge_pts:?}"
        );
        assert_eq!(
            discharge_pts.len(),
            2,
            "expected two discharge buckets, got {discharge_pts:?}"
        );

        // Bucket A: mean charge = (400+1000+600)/3 = 666.67; discharge = 0.
        let bucket_a_start = (t0 / bucket_secs) * bucket_secs * 1000;
        let bucket_b_start = ((t0 + 120) / bucket_secs) * bucket_secs * 1000;

        let charge_a = charge_pts
            .iter()
            .find(|p| p.t == bucket_a_start)
            .expect("bucket A on charge series");
        assert!(
            (charge_a.v - 666.666666667).abs() < 0.5,
            "pure-charge bucket A should be ~666.67, got {}",
            charge_a.v
        );
        let discharge_a = discharge_pts
            .iter()
            .find(|p| p.t == bucket_a_start)
            .expect("bucket A on discharge series");
        assert!(
            discharge_a.v.abs() < 0.01,
            "pure-charge bucket A on discharge series should be 0, got {}",
            discharge_a.v
        );

        // Symmetric: pure-discharge bucket B.
        let charge_b = charge_pts
            .iter()
            .find(|p| p.t == bucket_b_start)
            .expect("bucket B on charge series");
        assert!(
            charge_b.v.abs() < 0.01,
            "pure-discharge bucket B on charge series should be 0, got {}",
            charge_b.v
        );
        let discharge_b = discharge_pts
            .iter()
            .find(|p| p.t == bucket_b_start)
            .expect("bucket B on discharge series");
        assert!(
            (discharge_b.v - 500.0).abs() < 0.5,
            "pure-discharge bucket B should be 500, got {}",
            discharge_b.v
        );
    }

    /// `is_directional_field` recognises all four directional names and
    /// rejects everything else - mirrors the symmetry of `is_cost_field`
    /// so contributors adding future derived fields have a clear pattern
    /// to follow.
    #[test]
    fn is_directional_field_helper() {
        assert!(is_directional_field(CHARGE_POWER_FIELD));
        assert!(is_directional_field(DISCHARGE_POWER_FIELD));
        assert!(is_directional_field(GRID_IMPORT_POWER_FIELD));
        assert!(is_directional_field(GRID_EXPORT_POWER_FIELD));
        assert!(!is_directional_field("battery_power"));
        assert!(!is_directional_field("_import_cost"));
        assert!(!is_directional_field("_charge_power; DROP TABLE readings"));
        assert!(!is_directional_field(""));
    }

    /// `is_cost_field` is the single chokepoint that keeps the derived cost
    /// fields out of `query_history`'s column-whitelist SQL path and routes
    /// them to the cost engine instead. Pin the positives (incl. the two
    /// breakdown fields and the car's cost) and a few negatives.
    #[test]
    fn is_cost_field_helper() {
        assert!(is_cost_field(CAR_COST_FIELD));
        assert!(is_cost_field(IMPORT_COST_FIELD));
        assert!(is_cost_field(EXPORT_INCOME_FIELD));
        assert!(is_cost_field(IMPORT_ENERGY_COST_FIELD));
        assert!(is_cost_field(IMPORT_STANDING_CHARGE_FIELD));
        assert!(!is_cost_field("today_import_kwh"));
        assert!(!is_cost_field(CHARGE_POWER_FIELD));
        assert!(!is_cost_field("_import_cost; DROP TABLE readings"));
        assert!(!is_cost_field(""));
    }

    #[test]
    fn all_allowed_fields_are_valid_columns() {
        for field in ALLOWED_FIELDS {
            assert!(is_allowed_field(field));
        }
    }

    #[test]
    fn pv1_pct_and_pv2_pct_are_allowed_fields() {
        // issue #110: PV % fields must be in the SQL-injection whitelist.
        assert!(is_allowed_field("pv1_pct"));
        assert!(is_allowed_field("pv2_pct"));
    }

    #[test]
    fn cumulative_point_repair_clamps_same_day_dips() {
        let base = local_noon_ms(0);
        let mut points = vec![
            TimePoint { t: base, v: 5.0 },
            TimePoint {
                t: base + 60_000,
                v: 1.0,
            },
            TimePoint {
                t: base + 120_000,
                v: 2.0,
            },
            TimePoint {
                t: base + 180_000,
                v: 6.0,
            },
        ];

        repair_cumulative_points(&mut points);
        let values: Vec<f64> = points.iter().map(|p| p.v).collect();
        assert_eq!(values, vec![5.0, 5.0, 5.0, 6.0]);
    }

    #[test]
    fn cumulative_point_repair_allows_local_day_reset() {
        let day1 = local_noon_ms(0);
        let day2 = local_noon_ms(1);
        let mut points = vec![
            TimePoint { t: day1, v: 12.0 },
            TimePoint { t: day2, v: 1.0 },
            TimePoint {
                t: day2 + 60_000,
                v: 2.0,
            },
        ];

        repair_cumulative_points(&mut points);
        let values: Vec<f64> = points.iter().map(|p| p.v).collect();
        assert_eq!(values, vec![12.0, 1.0, 2.0]);
    }

    #[test]
    fn cumulative_point_repair_allows_utc_midnight_reset() {
        // Regression test for the BST/timezone-east-of-UTC bug: the
        // inverter's today_*_kwh counters reset at UTC midnight, not local
        // midnight. In BST (UTC+1) a reading at 23:30 UTC falls on the next
        // local day, but its value is still yesterday's final counter. The
        // repair must compare UTC dates (not local), otherwise it clamps the
        // legitimate midnight reset as a "same-day decrease".
        //
        // Fixed UTC timestamps so the test is timezone-independent in its
        // setup; it relies on the system running in BST (or any zone east
        // of UTC) for the local/UTC dates to actually diverge.
        //   base         = 2024-06-22 12:00 UTC = 13:00 BST (local June 22)
        //   before_reset = 2024-06-22 23:30 UTC = 00:30 BST (local June 23)
        //   after_reset  = 2024-06-23 00:30 UTC = 01:30 BST (local June 23)
        let base: i64 = 1_719_057_600_000; // 2024-06-22 12:00:00 UTC
        let before_reset: i64 = base + (23 * 60 + 30 - 12 * 60) * 60 * 1000; // +11.5h
        let after_reset: i64 = before_reset + 60 * 60 * 1000; // +1h
        let mut points = vec![
            TimePoint { t: base, v: 12.5 },
            TimePoint {
                t: before_reset,
                v: 12.5,
            },
            TimePoint {
                t: after_reset,
                v: 0.3,
            },
        ];

        repair_cumulative_points(&mut points);
        let values: Vec<f64> = points.iter().map(|p| p.v).collect();
        // The UTC-day reset must be allowed through, NOT clamped to 12.5.
        // (If the repair used same_local_day instead of same_utc_day, points
        // at 23:30 UTC and 00:30 UTC the next day would both fall on the
        // same local day in BST, and the reset would be incorrectly clamped.)
        assert_eq!(values, vec![12.5, 12.5, 0.3]);
    }

    #[test]
    fn cumulative_counter_query_repairs_same_day_plateau() {
        let db = test_db();
        let base_ms = local_noon_ms(0);
        let base = base_ms / 1000;

        db.insert_reading(&make_snapshot_with_kwh(base, 5.0, 0.0));
        db.insert_reading(&make_snapshot_with_kwh(base + 60, 1.0, 0.0));
        db.insert_reading(&make_snapshot_with_kwh(base + 120, 2.0, 0.0));
        db.insert_reading(&make_snapshot_with_kwh(base + 180, 6.0, 0.0));

        let result = db
            .query_history(100_000_000, 60, 0, &["today_import_kwh".to_string()], None)
            .unwrap();
        let points: Vec<TimePoint> =
            serde_json::from_value(result.get("today_import_kwh").cloned().unwrap()).unwrap();
        let values: Vec<f64> = points.iter().map(|p| p.v).collect();

        assert_eq!(values, vec![5.0, 5.0, 5.0, 6.0]);
    }

    #[test]
    fn cumulative_counter_preserves_local_midnight_reset_within_utc_day() {
        // An inverter on local time (BST) resets today_* at local midnight =
        // 23:00 UTC, the SAME UTC day as the daytime peak. The drop to ~0 must
        // be preserved, not clamped back up and deferred to the next UTC
        // midnight (which showed the graph resetting at 01:00 instead of 00:00
        // in summer).
        let db = test_db();
        let day1 = 1700006400i64; // 2023-11-15 00:00:00 UTC

        db.insert_reading(&make_snapshot_with_kwh(day1 + 72000, 8.0, 0.0)); // 20:00 UTC
        db.insert_reading(&make_snapshot_with_kwh(day1 + 79200, 8.3, 0.0)); // 22:00 UTC peak
        db.insert_reading(&make_snapshot_with_kwh(day1 + 82800, 0.0, 0.0)); // 23:00 UTC reset, same UTC day
        db.insert_reading(&make_snapshot_with_kwh(day1 + 84600, 0.2, 0.0)); // 23:30 UTC fresh ramp

        let result = db
            .query_history(100_000_000, 600, 0, &["today_import_kwh".to_string()], None)
            .unwrap();
        let mut points: Vec<TimePoint> =
            serde_json::from_value(result.get("today_import_kwh").cloned().unwrap()).unwrap();
        points.sort_by_key(|p| p.t);
        let values: Vec<f64> = points.iter().map(|p| p.v).collect();

        let expected = [8.0, 8.3, 0.0, 0.2];
        assert_eq!(values.len(), expected.len(), "got {values:?}");
        for (got, want) in values.iter().zip(expected) {
            assert!(
                (got - want).abs() < 0.01,
                "got {values:?}, want {expected:?}"
            );
        }
    }

    #[test]
    fn cumulative_counter_clamps_transient_zero_glitch() {
        // A single bad sample reading ~0 mid-day (comms glitch) that snaps back
        // to the prior level must still be clamped, not mistaken for a reset.
        let db = test_db();
        let base = 1700000000i64;

        db.insert_reading(&make_snapshot_with_kwh(base, 8.0, 0.0));
        db.insert_reading(&make_snapshot_with_kwh(base + 600, 0.0, 0.0)); // transient glitch
        db.insert_reading(&make_snapshot_with_kwh(base + 1200, 8.2, 0.0)); // recovers

        let result = db
            .query_history(100_000_000, 600, 0, &["today_import_kwh".to_string()], None)
            .unwrap();
        let mut points: Vec<TimePoint> =
            serde_json::from_value(result.get("today_import_kwh").cloned().unwrap()).unwrap();
        points.sort_by_key(|p| p.t);
        let values: Vec<f64> = points.iter().map(|p| p.v).collect();

        let expected = [8.0, 8.0, 8.2];
        assert_eq!(values.len(), expected.len(), "got {values:?}");
        for (got, want) in values.iter().zip(expected) {
            assert!(
                (got - want).abs() < 0.01,
                "got {values:?}, want {expected:?}"
            );
        }
    }

    #[test]
    fn cumulative_counter_uses_max_aggregation() {
        let db = test_db();
        let base = 1700000000i64;

        db.insert_reading(&make_snapshot_with_kwh(base, 10.0, 5.0));
        db.insert_reading(&make_snapshot_with_kwh(base + 15, 15.0, 8.0));
        db.insert_reading(&make_snapshot_with_kwh(base + 30, 12.0, 9.0));

        let result = db
            .query_history(
                100_000_000,
                60,
                0,
                &[
                    "today_import_kwh".to_string(),
                    "today_export_kwh".to_string(),
                ],
                None,
            )
            .unwrap();

        let import_points: Vec<TimePoint> =
            serde_json::from_value(result.get("today_import_kwh").cloned().unwrap()).unwrap();
        let bucket = import_points
            .iter()
            .find(|p| (p.t / 1000) / 60 * 60 == base / 60 * 60);
        assert!(bucket.is_some());
        let b = bucket.unwrap();
        assert!((b.v - 15.0).abs() < 0.01, "Expected MAX=15.0, got {}", b.v);

        let export_points: Vec<TimePoint> =
            serde_json::from_value(result.get("today_export_kwh").cloned().unwrap()).unwrap();
        let eb = export_points
            .iter()
            .find(|p| (p.t / 1000) / 60 * 60 == base / 60 * 60);
        assert!(eb.is_some());
        let e = eb.unwrap();
        assert!((e.v - 9.0).abs() < 0.01, "Expected MAX=9.0, got {}", e.v);
    }

    #[test]
    fn cumulative_counter_over_two_buckets() {
        let db = test_db();
        let base = 1700000000i64;

        db.insert_reading(&make_snapshot_with_kwh(base, 10.0, 5.0));
        db.insert_reading(&make_snapshot_with_kwh(base + 15, 15.0, 7.0));
        db.insert_reading(&make_snapshot_with_kwh(base + 60, 18.0, 9.0));
        db.insert_reading(&make_snapshot_with_kwh(base + 75, 22.0, 11.0));

        let result = db
            .query_history(100_000_000, 60, 0, &["today_import_kwh".to_string()], None)
            .unwrap();

        let import_points: Vec<TimePoint> =
            serde_json::from_value(result.get("today_import_kwh").cloned().unwrap()).unwrap();

        let bucket_a = import_points
            .iter()
            .find(|p| (p.t / 1000) / 60 * 60 == base / 60 * 60);
        let bucket_b = import_points
            .iter()
            .find(|p| (p.t / 1000) / 60 * 60 == (base + 60) / 60 * 60);

        assert!(bucket_a.is_some());
        assert!(bucket_b.is_some());

        let a = bucket_a.unwrap();
        let b = bucket_b.unwrap();
        assert!(
            (a.v - 15.0).abs() < 0.01,
            "Bucket A should be 15.0, got {}",
            a.v
        );
        assert!(
            (b.v - 22.0).abs() < 0.01,
            "Bucket B should be 22.0, got {}",
            b.v
        );

        let delta = b.v - a.v;
        assert!(
            (delta - 7.0).abs() < 0.01,
            "Expected delta 7.0, got {}",
            delta
        );
    }

    #[test]
    fn cumulative_counter_midnight_rollover() {
        let db = test_db();
        // Use timestamps on different UTC days: 2023-11-15 00:00:00 UTC
        let day1 = 1700006400i64; // 2023-11-15 00:00:00 UTC
        let day2 = 1700092800i64; // 2023-11-16 00:00:00 UTC (next day)

        db.insert_reading(&make_snapshot_with_kwh(day1 + 82800, 150.0, 80.0)); // 23:00 UTC day1
        db.insert_reading(&make_snapshot_with_kwh(day2 + 3600, 5.0, 3.0)); // 01:00 UTC day2
        db.insert_reading(&make_snapshot_with_kwh(day2 + 7200, 15.0, 8.0)); // 02:00 UTC day2

        let result = db
            .query_history(
                100_000_000,
                3600,
                0,
                &["today_import_kwh".to_string()],
                None,
            )
            .unwrap();

        let import_points: Vec<TimePoint> =
            serde_json::from_value(result.get("today_import_kwh").cloned().unwrap()).unwrap();

        let yesterday = import_points.iter().find(|p| (p.v - 150.0).abs() < 0.01);
        let today_1 = import_points.iter().find(|p| (p.v - 5.0).abs() < 0.01);
        let today_2 = import_points.iter().find(|p| (p.v - 15.0).abs() < 0.01);

        assert!(yesterday.is_some(), "Missing yesterday's 150.0");
        assert!(today_1.is_some(), "Missing today's 5.0");
        assert!(today_2.is_some(), "Missing today's 15.0");
    }

    #[test]
    fn cumulative_counter_query_midnight_rollover() {
        // Verify the query pipeline (MAX aggregation) correctly handles
        // midnight rollover WITHOUT corrupting the data.
        let db = test_db();
        let day1 = 1700006400i64;
        let day2 = day1 + 86400;

        db.insert_reading(&make_snapshot_with_kwh(day1 + 82800, 150.0, 80.0));
        db.insert_reading(&make_snapshot_with_kwh(day2 + 600, 5.0, 1.0));
        db.insert_reading(&make_snapshot_with_kwh(day2 + 3600, 15.0, 5.0));
        db.insert_reading(&make_snapshot_with_kwh(day2 + 7200, 25.0, 8.0));

        let result = db
            .query_history(
                100_000_000,
                3600,
                0,
                &["today_import_kwh".to_string()],
                None,
            )
            .unwrap();
        let points: Vec<TimePoint> =
            serde_json::from_value(result.get("today_import_kwh").cloned().unwrap()).unwrap();

        // Day 1 last bucket should have 150.0
        let d150 = points.iter().find(|p| (p.v - 150.0).abs() < 0.01);
        assert!(d150.is_some(), "Day 1 should have 150.0");

        // Day 2 buckets should have 5.0, 15.0, 25.0
        let d5 = points.iter().find(|p| (p.v - 5.0).abs() < 0.01);
        assert!(d5.is_some(), "Day 2 midnight bucket should be 5.0");
        let d15 = points.iter().find(|p| (p.v - 15.0).abs() < 0.01);
        assert!(d15.is_some(), "Day 2 bucket should be 15.0");
        let d25 = points.iter().find(|p| (p.v - 25.0).abs() < 0.01);
        assert!(d25.is_some(), "Day 2 bucket should be 25.0");

        // Frontend-style cost calculation: across midnight, prev > 50 && raw < 10
        // means the delta for the first post-midnight bucket is just raw (reset value)
        let mut sorted: Vec<_> = points.clone();
        sorted.sort_by_key(|p| p.t);
        let ri = sorted.windows(2).position(|w| w[1].v < w[0].v).unwrap();
        assert!(sorted[ri].v > 50.0, "Pre-rollover should be high");
        assert!(
            sorted[ri + 1].v < 10.0,
            "Post-rollover should be low (reset)"
        );
    }

    #[test]
    fn cumulative_counter_query_pipeline_computes_deltas() {
        // Verify that deltas computed from query results are sensible.
        let db = test_db();
        let day1 = 1700006400i64;
        let day2 = day1 + 86400;

        db.insert_reading(&make_snapshot_with_kwh(day1 + 3600, 2.0, 1.0));
        db.insert_reading(&make_snapshot_with_kwh(day1 + 7200, 5.0, 2.0));
        db.insert_reading(&make_snapshot_with_kwh(day1 + 64800, 120.0, 60.0));
        db.insert_reading(&make_snapshot_with_kwh(day1 + 82800, 150.0, 80.0));
        db.insert_reading(&make_snapshot_with_kwh(day2 + 600, 3.0, 1.0));
        db.insert_reading(&make_snapshot_with_kwh(day2 + 3600, 7.0, 3.0));
        db.insert_reading(&make_snapshot_with_kwh(day2 + 7200, 12.0, 5.0));

        let result = db
            .query_history(
                100_000_000,
                3600,
                0,
                &["today_import_kwh".to_string()],
                None,
            )
            .unwrap();
        let points: Vec<TimePoint> =
            serde_json::from_value(result.get("today_import_kwh").cloned().unwrap()).unwrap();

        let mut sorted = points;
        sorted.sort_by_key(|p| p.t);

        // Find midnight rollover
        let ri = sorted.windows(2).position(|w| w[1].v < w[0].v).unwrap();

        // Day 1 deltas (positive = import)
        let day1_deltas: Vec<f64> = sorted[..ri + 1]
            .windows(2)
            .map(|w| w[1].v - w[0].v)
            .filter(|d| *d > 0.0)
            .collect();
        assert!(
            day1_deltas.iter().sum::<f64>() > 0.0,
            "Day 1 should have import"
        );

        // Day 2: after rollover, values increase monotonically
        let day2_vals: Vec<f64> = sorted[ri + 1..].iter().map(|p| p.v).collect();
        assert!(day2_vals.len() >= 2, "Day 2 should have multiple buckets");
        assert!(
            day2_vals.windows(2).all(|w| w[1] >= w[0]),
            "Day 2 values should be monotonically increasing"
        );
    }

    #[test]
    fn cumulative_counter_query_large_increase_preserved() {
        // Legitimate large increases (> 2 kWh) must NOT be suppressed.
        let db = test_db();
        let base = 1700000000i64;
        db.insert_reading(&make_snapshot_with_kwh(base, 5.0, 2.0));
        db.insert_reading(&make_snapshot_with_kwh(base + 600, 25.0, 8.0));
        db.insert_reading(&make_snapshot_with_kwh(base + 1200, 35.0, 12.0));

        let result = db
            .query_history(100_000_000, 600, 0, &["today_import_kwh".to_string()], None)
            .unwrap();
        let points: Vec<TimePoint> =
            serde_json::from_value(result.get("today_import_kwh").cloned().unwrap()).unwrap();

        let v5 = points.iter().find(|p| (p.v - 5.0).abs() < 0.01);
        assert!(v5.is_some(), "Should have 5.0");
        let v25 = points.iter().find(|p| (p.v - 25.0).abs() < 0.01);
        assert!(
            v25.is_some(),
            "Should have 25.0 (large increase NOT suppressed)"
        );
        let v35 = points.iter().find(|p| (p.v - 35.0).abs() < 0.01);
        assert!(v35.is_some(), "Should have 35.0");

        let mut sorted = points.clone();
        sorted.sort_by_key(|p| p.t);
        let delta = sorted.last().unwrap().v - sorted.first().unwrap().v;
        assert!(
            (delta - 30.0).abs() < 0.01,
            "Delta 5->35 should be 30, got {}",
            delta
        );
    }

    #[test]
    fn repair_sql_midnight_rollover_keeps_new_value() {
        // Directly test the repair CASE logic: midnight rollover should
        // keep the new small value, NOT replace with the old large value.
        let db = test_db();
        let base = 1700000000i64;

        db.insert_reading(&make_snapshot_with_kwh(base, 150.0, 80.0));
        db.insert_reading(&make_snapshot_with_kwh(base + 60, 0.5, 1.0)); // midnight reset
        db.insert_reading(&make_snapshot_with_kwh(base + 120, 2.0, 2.0));
        db.insert_reading(&make_snapshot_with_kwh(base + 180, 6.0, 5.0));

        // Execute the repair SQL directly and check results
        let conn = db.conn.lock().unwrap();
        let repair_sql = "
            SELECT timestamp, today_import_kwh AS orig,
                   CASE
                     WHEN LAG(today_import_kwh) OVER (ORDER BY timestamp) IS NULL THEN today_import_kwh
                     WHEN today_import_kwh < 1.0
                          AND LAG(today_import_kwh) OVER (ORDER BY timestamp) > 1.0
                       THEN today_import_kwh
                     WHEN today_import_kwh < LAG(today_import_kwh) OVER (ORDER BY timestamp)
                       THEN LAG(today_import_kwh) OVER (ORDER BY timestamp)
                     ELSE today_import_kwh
                   END AS repaired
            FROM readings
            WHERE today_import_kwh IS NOT NULL
            ORDER BY timestamp";
        let mut stmt = conn.prepare(repair_sql).unwrap();
        let rows: Vec<(i64, f64, f64)> = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, f64>(1)?,
                    row.get::<_, f64>(2)?,
                ))
            })
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        assert_eq!(rows.len(), 4);
        // Row 0: 150.0 → keep 150.0
        assert!((rows[0].1 - 150.0).abs() < 0.01);
        assert!((rows[0].2 - 150.0).abs() < 0.01);
        // Row 1: 0.5 → midnight rollover, keep 0.5 (NOT replace with 150.0!)
        assert!((rows[1].1 - 0.5).abs() < 0.01, "orig should be 0.5");
        assert!(
            (rows[1].2 - 0.5).abs() < 0.01,
            "repaired should be 0.5 (midnight rollover kept), got {}",
            rows[1].2
        );
        // Row 2: 2.0 → normal increase from 0.5, keep 2.0
        assert!((rows[2].2 - 2.0).abs() < 0.01);
        // Row 3: 6.0 → normal increase, keep 6.0
        assert!((rows[3].2 - 6.0).abs() < 0.01);
    }

    #[test]
    fn repair_sql_small_glitch_is_fixed() {
        // Directly test the repair CASE logic: small decrease should be
        // replaced with the previous value.
        let db = test_db();
        let base = 1700000000i64;

        db.insert_reading(&make_snapshot_with_kwh(base, 10.0, 3.0));
        db.insert_reading(&make_snapshot_with_kwh(base + 60, 20.0, 6.0));
        db.insert_reading(&make_snapshot_with_kwh(base + 120, 18.5, 7.0)); // glitch
        db.insert_reading(&make_snapshot_with_kwh(base + 180, 30.0, 9.0));

        let conn = db.conn.lock().unwrap();
        let repair_sql = "
            SELECT timestamp, today_import_kwh AS orig,
                   CASE
                     WHEN LAG(today_import_kwh) OVER (ORDER BY timestamp) IS NULL THEN today_import_kwh
                     WHEN LAG(today_import_kwh) OVER (ORDER BY timestamp) > 50.0
                          AND today_import_kwh < 10.0
                       THEN today_import_kwh
                     WHEN today_import_kwh < LAG(today_import_kwh) OVER (ORDER BY timestamp)
                       THEN LAG(today_import_kwh) OVER (ORDER BY timestamp)
                     ELSE today_import_kwh
                   END AS repaired
            FROM readings
            WHERE today_import_kwh IS NOT NULL
            ORDER BY timestamp";
        let mut stmt = conn.prepare(repair_sql).unwrap();
        let rows: Vec<(i64, f64, f64)> = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, f64>(1)?,
                    row.get::<_, f64>(2)?,
                ))
            })
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        // Row 2: 18.5 < 20.0 → small glitch, repaired to 20.0
        assert!((rows[2].1 - 18.5).abs() < 0.01, "orig should be 18.5");
        assert!(
            (rows[2].2 - 20.0).abs() < 0.01,
            "repaired should be 20.0 (glitch fixed), got {}",
            rows[2].2
        );
        // Row 3: 30.0 > 20.0 → normal increase, keep 30.0
        assert!((rows[3].2 - 30.0).abs() < 0.01);
    }

    #[test]
    fn repair_sql_large_increase_kept() {
        // Directly test that the repair does NOT suppress large increases.
        // Old bug: increases > 2 kWh were replaced with previous value.
        let db = test_db();
        let base = 1700000000i64;

        db.insert_reading(&make_snapshot_with_kwh(base, 5.0, 2.0));
        db.insert_reading(&make_snapshot_with_kwh(base + 60, 25.0, 8.0)); // +20 kWh jump
        db.insert_reading(&make_snapshot_with_kwh(base + 120, 35.0, 12.0));

        let conn = db.conn.lock().unwrap();
        let repair_sql = "
            SELECT timestamp, today_import_kwh AS orig,
                   CASE
                     WHEN LAG(today_import_kwh) OVER (ORDER BY timestamp) IS NULL THEN today_import_kwh
                     WHEN LAG(today_import_kwh) OVER (ORDER BY timestamp) > 50.0
                          AND today_import_kwh < 10.0
                       THEN today_import_kwh
                     WHEN today_import_kwh < LAG(today_import_kwh) OVER (ORDER BY timestamp)
                       THEN LAG(today_import_kwh) OVER (ORDER BY timestamp)
                     ELSE today_import_kwh
                   END AS repaired
            FROM readings
            WHERE today_import_kwh IS NOT NULL
            ORDER BY timestamp";
        let mut stmt = conn.prepare(repair_sql).unwrap();
        let rows: Vec<(i64, f64, f64)> = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, f64>(1)?,
                    row.get::<_, f64>(2)?,
                ))
            })
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();

        // Row 1: 25.0 > 5.0 → increase kept (not suppressed to 5.0!)
        assert!((rows[1].1 - 25.0).abs() < 0.01, "orig should be 25.0");
        assert!(
            (rows[1].2 - 25.0).abs() < 0.01,
            "repaired should be 25.0 (large increase kept), got {}",
            rows[1].2
        );
        // Row 2: 35.0 > 25.0 → increase kept
        assert!((rows[2].2 - 35.0).abs() < 0.01);
    }

    /// Reconstruct today_solar_kwh from solar_power integration.
    /// Simulates a day where the register was stuck at 1.5 kWh while PV was
    /// generating 800W. The repair should overwrite the stuck value with the
    /// PV-integrated total.
    #[test]
    fn reconstruct_solar_kwh_fixes_stuck_baseline() {
        let db = test_db();

        // Fixed UTC day in seconds (2024-03-13).
        let midnight: i64 = 1710288000;

        // Insert readings from 06:00 to 18:00 at 5-minute intervals
        // Phase 1 (06:00–11:00): correct today_solar_kwh
        // Phase 2 (11:00–14:00): stuck at 1.5 kWh (corrupted)
        // Phase 3 (14:00–18:00): stuck at 2.0 kWh (corrupted)
        let mut ts = midnight + 6 * 3600;
        let mut correct_kwh: f64 = 0.0;

        for hour_offset in 0..12 {
            for _ in 0..12 {
                let hour = 6 + hour_offset;
                // Solar power: ramp 0→800W (06-08), hold 800W (08-16), drop (16-18)
                let solar_w = if hour < 8 {
                    (hour - 6) * 400
                } else if hour < 16 {
                    800
                } else {
                    (18 - hour) * 400
                };

                let delta_hours = 5.0 / 60.0;
                correct_kwh += (solar_w as f64) / 1000.0 * delta_hours;

                // Register is stuck after 11:00
                let stored_kwh = if ts >= midnight + 11 * 3600 && ts < midnight + 14 * 3600 {
                    1.5
                } else if ts >= midnight + 14 * 3600 {
                    2.0
                } else {
                    correct_kwh
                };

                let mut snap = make_snapshot(ts, 50, solar_w);
                snap.today_solar_kwh = stored_kwh as f32;
                db.insert_reading(&snap);

                ts += 5 * 60; // 5 minutes in seconds
            }
        }

        // Run reconstruction directly
        let conn = db.conn.lock().unwrap();
        let count = HistoryDb::reconstruct_solar_kwh_with_timezone(&conn, &chrono::Utc).unwrap();
        drop(conn);

        // All 144 rows should be processed (one per row with solar_power > 0).
        // Note: rows with solar_power=0 (06:00 when hour<8, solar_w=0) are
        // excluded by the WHERE clause, so we expect 144 total rows
        // inserted minus the zero-power ones.
        assert!(
            count > 0,
            "Should have processed at least some rows, got {count}"
        );

        // Verify: at noon, stored value should be near PV-integrated total, not 1.5
        let noon_ts = midnight + 12 * 3600;
        let conn = db.conn.lock().unwrap();
        let noon_val: f64 = conn
            .query_row(
                "SELECT today_solar_kwh FROM readings WHERE timestamp = ?",
                rusqlite::params![noon_ts],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);

        // By noon: ~3.6 kWh from PV integration, not 1.5
        assert!(
            (noon_val - 3.6).abs() < 1.0,
            "noon value {noon_val} should be near 3.6 kWh (PV integrated), not stuck at 1.5"
        );

        // Verify consecutive rows have DIFFERENT (increasing) values
        // proving we're NOT applying the same value to all slots.
        // Check 3 rows at 08:00, 09:00, 10:00 when solar_power is 800W.
        let rows: Vec<(i64, f64)> = {
            let conn = db.conn.lock().unwrap();
            let mut stmt = conn
                .prepare(
                    "SELECT timestamp, today_solar_kwh FROM readings \
                     WHERE timestamp IN (?1, ?2, ?3) ORDER BY timestamp",
                )
                .unwrap();
            let r = stmt
                .query_map(
                    rusqlite::params![
                        midnight + 8 * 3600,
                        midnight + 9 * 3600,
                        midnight + 10 * 3600,
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap()
                .filter_map(|r| r.ok())
                .collect();
            r
        };

        assert_eq!(rows.len(), 3, "Should have 3 checkpoints");
        // 08:00: ~0.43 kWh (400W×1h at 5-min intervals)
        assert!(
            rows[0].1 > 0.3,
            "08:00 value should be ~0.43 kWh, got {}",
            rows[0].1
        );
        // 09:00: ~1.23 kWh (0.43 + 800W×1h)
        assert!(
            rows[1].1 > rows[0].1,
            "09:00 ({}) should be > 08:00 ({})",
            rows[1].1,
            rows[0].1
        );
        // 10:00: ~2.03 kWh (1.23 + 800W×1h)
        assert!(
            rows[2].1 > rows[1].1,
            "10:00 ({}) should be > 09:00 ({})",
            rows[2].1,
            rows[1].1
        );
    }

    /// A gap > 30 min between readings where the value didn't increase
    /// triggers recalculation from solar_power. The new value is
    /// prev_value + power_kw * delta_hours.
    #[test]
    fn reconstruct_solar_kwh_gap_treated_as_zero() {
        let db = test_db();
        let noon = local_noon_secs(-1);
        let midnight = noon - 12 * 3600;

        // Insert two readings 2 hours apart with 800W solar
        let ts1 = midnight + 8 * 3600; // 08:00
        let ts2 = ts1 + 2 * 3600; // 10:00 (2h gap > 30min threshold)

        let mut snap = make_snapshot(ts1, 50, 800);
        snap.today_solar_kwh = 0.0;
        db.insert_reading(&snap);

        let mut snap = make_snapshot(ts2, 50, 800);
        snap.today_solar_kwh = 0.0;
        db.insert_reading(&snap);

        let conn = db.conn.lock().unwrap();
        let count = HistoryDb::reconstruct_solar_kwh(&conn).unwrap();
        drop(conn);

        // Both rows should be processed
        assert_eq!(count, 2);

        let conn = db.conn.lock().unwrap();
        let val1: f64 = conn
            .query_row(
                "SELECT today_solar_kwh FROM readings WHERE timestamp = ?",
                rusqlite::params![ts1],
                |row| row.get(0),
            )
            .unwrap();
        let val2: f64 = conn
            .query_row(
                "SELECT today_solar_kwh FROM readings WHERE timestamp = ?",
                rusqlite::params![ts2],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);

        // First row: uses stored value (0)
        assert!(val1.abs() < 0.01, "first row should be 0, got {}", val1);
        // Second row: gap > 30min and stored value (0) didn't increase,
        // so recalculated: prev_value (0) + 0.8kW × 2h = 1.6 kWh
        assert!(
            (val2 - 1.6).abs() < 0.01,
            "second row should be ~1.6 kWh (recalculated from power), got {}",
            val2
        );
    }

    #[test]
    fn reconstruct_solar_kwh_preserves_night_rows_across_retries() {
        let db = test_db();
        let day = 1_750_000_000i64;
        let day_row = make_snapshot(day, 50, 500);
        let mut night_row = make_snapshot(day + 8 * 3600, 50, 0);
        night_row.today_solar_kwh = 4.2;
        db.insert_reading(&day_row);
        db.insert_reading(&night_row);

        let expected_timestamps = vec![day, day + 8 * 3600];
        for _ in 0..2 {
            let conn = db.conn.lock().unwrap();
            HistoryDb::reconstruct_solar_kwh(&conn).expect("solar reconstruction");
        }

        let conn = db.conn.lock().unwrap();
        let actual_timestamps: Vec<i64> = conn
            .prepare("SELECT timestamp FROM readings ORDER BY timestamp")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(actual_timestamps, expected_timestamps);
        let night_kwh: f64 = conn
            .query_row(
                "SELECT today_solar_kwh FROM readings WHERE timestamp = ?1",
                [day + 8 * 3600],
                |row| row.get(0),
            )
            .unwrap();
        assert!((night_kwh - 4.2).abs() < 1e-5);
    }

    /// Reproduce the user's exact production data to verify the new
    /// "use inverter value unless stuck" behaviour.
    #[test]
    fn reconstruct_solar_kwh_with_user_data() {
        let db = test_db();

        // User's timestamps (UTC seconds for 2026-06-19)
        // 2026-06-19T09:50:00.000Z = 1710323400
        // 2026-06-19T11:15:00.000Z = 1710328500
        // 2026-06-19T11:20:00.000Z = 1710328800
        // ...
        let base = 1710323400i64; // 09:50 UTC

        // Insert rows matching user's data
        let rows_data: Vec<(i64, i32, f64)> = vec![
            (base, 4026, 5.2268622569437),
            (base + 5100, 4403, 5.23257441972147), // 11:15 (1h25m gap)
            (base + 5100 + 300, 4400, 5.23293874805481), // 11:20
            (base + 5100 + 600, 4395, 5.23330745416592), // 11:25
        ];

        for (ts, pv, kwh) in &rows_data {
            let mut snap = make_snapshot(*ts, 50, *pv);
            snap.today_solar_kwh = *kwh as f32;
            db.insert_reading(&snap);
        }

        // Run reconstruction
        let conn = db.conn.lock().unwrap();
        let count = HistoryDb::reconstruct_solar_kwh(&conn).unwrap();
        drop(conn);

        assert_eq!(count, 4, "Should have processed all 4 rows");

        // Check each row
        let conn = db.conn.lock().unwrap();
        for (ts, pv, _) in &rows_data {
            let val: f64 = conn
                .query_row(
                    "SELECT today_solar_kwh FROM readings WHERE timestamp = ?",
                    rusqlite::params![*ts],
                    |row| row.get(0),
                )
                .unwrap();
            println!("ts={ts}, pv={pv}, today_solar_kwh={val}");
        }
        drop(conn);

        // First row (09:50): uses stored value (first reading of day, no prev)
        let conn = db.conn.lock().unwrap();
        let val0: f64 = conn
            .query_row(
                "SELECT today_solar_kwh FROM readings WHERE timestamp = ?",
                rusqlite::params![base],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);
        assert!(
            (val0 - 5.2268622569437).abs() < 0.001,
            "first row should use stored value 5.226, got {val0}"
        );

        // Second row (11:15): gap > 30min but stored value (5.232) >
        // prev_value (5.226), so uses stored value
        let conn = db.conn.lock().unwrap();
        let val1: f64 = conn
            .query_row(
                "SELECT today_solar_kwh FROM readings WHERE timestamp = ?",
                rusqlite::params![base + 5100],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);
        assert!(
            (val1 - 5.23257441972147).abs() < 0.001,
            "second row should use stored value (value increased), got {val1}"
        );

        // Third row (11:20): 5min gap, uses stored value
        let conn = db.conn.lock().unwrap();
        let val2: f64 = conn
            .query_row(
                "SELECT today_solar_kwh FROM readings WHERE timestamp = ?",
                rusqlite::params![base + 5100 + 300],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);
        assert!(
            (val2 - 5.23293874805481).abs() < 0.001,
            "third row should use stored value, got {val2}"
        );
    }

    /// Verify reconstruction runs when DB is opened (full startup path).
    /// With the new behaviour, inverter values are preserved when increasing
    /// normally — only stuck values are recalculated.
    #[test]
    fn reconstruct_solar_kwh_on_open() {
        let dir = unique_test_dir("givenergy-history-test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("test_history.db");
        let _ = std::fs::remove_file(&path);

        // Step 1: create DB and insert data with corrupted today_solar_kwh
        {
            let db = HistoryDb::open(&path).unwrap();
            let base = 1710323400i64;
            let rows_data: Vec<(i64, i32, f64)> = vec![
                (base, 4026, 5.2268622569437),
                (base + 300, 4403, 5.23257441972147), // 5min gap
                (base + 600, 4400, 5.23293874805481), // 5min gap
            ];
            for (ts, pv, kwh) in &rows_data {
                let mut snap = make_snapshot(*ts, 50, *pv);
                snap.today_solar_kwh = *kwh as f32;
                db.insert_reading(&snap);
            }
            // DB drops here, connection closes
        }

        // Step 2: reopen — reconstruction should run on existing data
        {
            let db = HistoryDb::open(&path).unwrap();
            let conn = db.conn.lock().unwrap();

            // First row: uses stored value (first reading of day, no prev)
            let val0: f64 = conn
                .query_row(
                    "SELECT today_solar_kwh FROM readings WHERE timestamp = ?",
                    rusqlite::params![1710323400i64],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                (val0 - 5.2268622569437).abs() < 0.001,
                "first row should use stored value 5.226 after reopen, got {val0}"
            );

            // Second row: 5min gap, stored value > prev, so uses stored value
            let val1: f64 = conn
                .query_row(
                    "SELECT today_solar_kwh FROM readings WHERE timestamp = ?",
                    rusqlite::params![1710323700i64],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                (val1 - 5.23257441972147).abs() < 0.001,
                "second row should use stored value 5.232 after reopen, got {val1}"
            );
        }
    }

    // ===================================================================
    // home_energy_today_kwh history DB tests
    //
    // The integrated cumulative consumption metric is stored in its own
    // column. It is treated as cumulative (MAX aggregation) like the
    // today_*_kwh fields, but it does NOT participate in the register-
    // corruption repair (it is computed from home_power, not read from
    // a dongle register).
    // ===================================================================

    #[test]
    fn home_energy_today_kwh_is_allowed_field() {
        assert!(is_allowed_field("home_energy_today_kwh"));
    }

    #[test]
    fn home_energy_today_kwh_is_cumulative_field() {
        // MAX aggregation must be used so the displayed value matches
        // the day's peak (true cumulative consumption).
        assert!(is_cumulative_field("home_energy_today_kwh"));
    }

    #[test]
    fn home_energy_today_kwh_is_inserted_and_readable() {
        let db = test_db();
        let mut snap = make_snapshot(1_000, 50, 0);
        snap.home_energy_today_kwh = 3.5;
        db.insert_reading(&snap);

        let conn = db.conn.lock().unwrap();
        let stored: f64 = conn
            .query_row(
                "SELECT home_energy_today_kwh FROM readings WHERE timestamp = ?",
                rusqlite::params![1_000i64],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            (stored - 3.5).abs() < 1e-6,
            "stored value must match inserted value, got {stored}"
        );
    }

    #[test]
    fn home_energy_today_kwh_query_uses_max_aggregation() {
        // A 24h bucket with three readings: 1.0, 2.5, 4.0.
        // Cumulative → MAX → 4.0 (true day's peak consumption).
        let db = test_db();
        let base = 1_700_000_000i64;
        for (offset, kwh) in [(0, 1.0f32), (3600, 2.5), (7200, 4.0)] {
            let mut snap = make_snapshot(base + offset, 50, 0);
            snap.home_energy_today_kwh = kwh;
            db.insert_reading(&snap);
        }
        let result = db
            .query_history(
                21_600,
                3600,
                0,
                &["home_energy_today_kwh".to_string()],
                Some((base - 3600, base + 10_800)),
            )
            .unwrap();
        let series = result
            .get("home_energy_today_kwh")
            .and_then(|v| v.as_array())
            .expect("series must be present");
        assert_eq!(series.len(), 3, "3 hourly buckets");
        // Find the maximum value in the result
        let max: f64 = series
            .iter()
            .filter_map(|p| p.get("v").and_then(|v| v.as_f64()))
            .fold(f64::NEG_INFINITY, f64::max);
        assert!(
            (max - 4.0).abs() < 1e-6,
            "MAX aggregation must pick the day's peak, got {max}"
        );
    }

    #[test]
    fn home_energy_today_kwh_existing_db_migrates_column() {
        // Simulate an existing DB (created before home_energy_today_kwh was
        // added) by creating a DB with the OLD schema and inserting a row,
        // then reopening with the new schema and verifying the column
        // appears and accepts values.
        let dir = unique_test_dir("givenergy-history-test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("legacy_history.db");
        let _ = std::fs::remove_file(&path);

        // Open with current schema (which includes the ALTER migration),
        // insert legacy row (no home_energy_today_kwh), reopen.
        {
            let db = HistoryDb::open(&path).unwrap();
            let mut snap = make_snapshot(1_000, 50, 0);
            snap.today_solar_kwh = 2.0;
            db.insert_reading(&snap);
        }
        {
            let db = HistoryDb::open(&path).unwrap();
            let mut snap = make_snapshot(2_000, 50, 0);
            snap.home_energy_today_kwh = 7.5;
            db.insert_reading(&snap);
            // Should not panic — the ALTER TABLE migration added the column.
        }
        {
            let db = HistoryDb::open(&path).unwrap();
            let conn = db.conn.lock().unwrap();
            let val: Option<f64> = conn
                .query_row(
                    "SELECT home_energy_today_kwh FROM readings WHERE timestamp = ?",
                    rusqlite::params![1_000i64],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                val.is_none() || (val.unwrap() - 0.0).abs() < 1e-6,
                "legacy row has NULL/0 for new column, got {:?}",
                val
            );
            let val: Option<f64> = conn
                .query_row(
                    "SELECT home_energy_today_kwh FROM readings WHERE timestamp = ?",
                    rusqlite::params![2_000i64],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                val.map(|v| (v - 7.5).abs() < 1e-6).unwrap_or(false),
                "new row stores 7.5, got {:?}",
                val
            );
        }
    }

    #[test]
    fn home_energy_today_kwh_backfills_from_legacy_consumption() {
        // Simulate a REAL pre-upgrade database: the readings table was
        // created before the home_energy_today_kwh column existed, so it
        // has no such column and historic rows carry only
        // today_consumption_kwh. After reopening with the current code, the
        // ALTER adds the column (NULL for every legacy row) and the one-time
        // backfill must copy today_consumption_kwh across so the History
        // "Load Energy Today" chart shows historic data instead of blanks.
        let dir = unique_test_dir("givenergy-history-test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("legacy_backfill_history.db");
        let _ = std::fs::remove_file(&path);

        // Hand-build a legacy schema identical to SCHEMA_SQL minus the
        // home_energy_today_kwh column, then insert two historic rows with
        // real (non-zero) consumption values and no home_energy_today_kwh.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE readings (
                    timestamp INTEGER PRIMARY KEY,
                    today_consumption_kwh REAL
                );
                CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO readings (timestamp, today_consumption_kwh) VALUES (?, ?)",
                rusqlite::params![1_000i64, 16.2f64],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO readings (timestamp, today_consumption_kwh) VALUES (?, ?)",
                rusqlite::params![2_000i64, 23.7f64],
            )
            .unwrap();
        }

        // Reopen through HistoryDb::open → runs the ALTER + backfill.
        let db = HistoryDb::open(&path).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            let v1: f64 = conn
                .query_row(
                    "SELECT home_energy_today_kwh FROM readings WHERE timestamp = ?",
                    rusqlite::params![1_000i64],
                    |row| row.get(0),
                )
                .unwrap();
            let v2: f64 = conn
                .query_row(
                    "SELECT home_energy_today_kwh FROM readings WHERE timestamp = ?",
                    rusqlite::params![2_000i64],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                (v1 - 16.2).abs() < 1e-6,
                "legacy row 1 backfilled, got {v1}"
            );
            assert!(
                (v2 - 23.7).abs() < 1e-6,
                "legacy row 2 backfilled, got {v2}"
            );

            // The backfill must be gated: reopening must not re-run it (and
            // must not clobber values written by new inserts). The meta flag
            // is the gate.
            let done: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM meta WHERE key = 'home_energy_backfill_done' AND value = '1')",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(done, "home_energy_backfill_done flag set after backfill");
        }

        // Reopen again: backfill must be a no-op (flag already set) and
        // values must be unchanged even if today_consumption_kwh changes.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "UPDATE readings SET today_consumption_kwh = 999.0 WHERE timestamp = ?",
                rusqlite::params![1_000i64],
            )
            .unwrap();
        }
        let db = HistoryDb::open(&path).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            let v1: f64 = conn
                .query_row(
                    "SELECT home_energy_today_kwh FROM readings WHERE timestamp = ?",
                    rusqlite::params![1_000i64],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                (v1 - 16.2).abs() < 1e-6,
                "backfill did not re-run, got {v1}"
            );
        }
    }

    #[test]
    fn home_energy_today_kwh_backfills_zero_rows_but_keeps_legit_zeros() {
        // Production scenario: the column already exists but historic rows
        // carry 0 (written by the brief integration-based decoder whose
        // per-session accumulator started at 0), not NULL. The IS NULL-only
        // backfill in an earlier revision skipped these, leaving the chart
        // blank for 124k rows. The backfill must also recover the 0 rows —
        // but must NOT touch rows where 0 is a legitimate value:
        //   * midnight reset rows (both consumption and home_energy are 0)
        //   * rows already populated (home_energy already non-zero)
        let dir = unique_test_dir("givenergy-history-test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("legacy_zero_backfill_history.db");
        let _ = std::fs::remove_file(&path);

        // Build a DB that already has the home_energy_today_kwh column
        // (simulating the post-ALTER state), seeded with every shape:
        //   t=1000: cons=16.2, home=0    → MUST backfill to 16.2
        //   t=2000: cons=23.7, home=0    → MUST backfill to 23.7
        //   t=3000: cons=0,    home=0    → midnight reset, LEAVE at 0
        //   t=4000: cons=9.1,  home=9.1  → already populated, LEAVE at 9.1
        //   t=5000: cons=NULL, home=0    → no consumption data, LEAVE at 0
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE readings (
                    timestamp INTEGER PRIMARY KEY,
                    today_consumption_kwh REAL,
                    home_energy_today_kwh REAL
                );
                CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO readings (timestamp, today_consumption_kwh, home_energy_today_kwh) VALUES (?, ?, ?)",
                rusqlite::params![1_000i64, 16.2f64, 0.0f64],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO readings (timestamp, today_consumption_kwh, home_energy_today_kwh) VALUES (?, ?, ?)",
                rusqlite::params![2_000i64, 23.7f64, 0.0f64],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO readings (timestamp, today_consumption_kwh, home_energy_today_kwh) VALUES (?, ?, ?)",
                rusqlite::params![3_000i64, 0.0f64, 0.0f64],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO readings (timestamp, today_consumption_kwh, home_energy_today_kwh) VALUES (?, ?, ?)",
                rusqlite::params![4_000i64, 9.1f64, 9.1f64],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO readings (timestamp, today_consumption_kwh, home_energy_today_kwh) VALUES (?, ?, ?)",
                rusqlite::params![5_000i64, None::<f64>, 0.0f64],
            )
            .unwrap();
        }

        // Reopen → backfill runs (no meta flag yet).
        let db = HistoryDb::open(&path).unwrap();
        let conn = db.conn.lock().unwrap();

        let read = |ts: i64| -> f64 {
            conn.query_row(
                "SELECT home_energy_today_kwh FROM readings WHERE timestamp = ?",
                rusqlite::params![ts],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert!(
            (read(1_000) - 16.2).abs() < 1e-6,
            "zero row backfilled from consumption, got {}",
            read(1_000)
        );
        assert!(
            (read(2_000) - 23.7).abs() < 1e-6,
            "zero row backfilled from consumption, got {}",
            read(2_000)
        );
        assert!(
            read(3_000).abs() < 1e-6,
            "midnight-reset row left at 0, got {}",
            read(3_000)
        );
        assert!(
            (read(4_000) - 9.1).abs() < 1e-6,
            "already-populated row untouched, got {}",
            read(4_000)
        );
        assert!(
            read(5_000).abs() < 1e-6,
            "no-consumption-data row left at 0, got {}",
            read(5_000)
        );
    }
    #[test]
    fn repair_v3_restores_from_backup_and_fixes_midnight_rollover() {
        // Simulate a database that was corrupted by repair_v2's incorrect
        // midnight-rollover threshold (prev > 50.0 AND cur < 10.0).
        //
        // v2 carried yesterday's final today_charge_kwh (8.5) into today's
        // first rows instead of keeping the midnight reset (~0). v3 should
        // restore original values from the backup and re-run the corrected
        // repair with the fixed threshold (cur < 1.0 AND prev > 1.0).
        let dir = unique_test_dir("givenergy-v3-test");
        let path = dir.join("history.db");
        let backup_path = path.with_extension("db.bak");

        // ---- Step 1: create original (uncorrupted) data ----
        // Day 1: today_charge_kwh climbs 0 -> 8.5
        // Day 2: today_charge_kwh climbs 0 -> 7.2 (midnight reset)
        let day1_noon = 1705320000i64; // 2024-01-15 12:00 UTC
        let day2_midnight = 1705363200i64; // 2024-01-16 00:00 UTC
        let day2_noon = 1705406400i64; // 2024-01-16 12:00 UTC

        // Write original data to the backup file first (pre-v2 state)
        // Remove any stale backup from a previous run.
        let _ = std::fs::remove_file(&backup_path);
        {
            let bak_conn = Connection::open(&backup_path).unwrap();
            bak_conn
                .execute_batch(
                    "CREATE TABLE IF NOT EXISTS readings (
                    timestamp INTEGER PRIMARY KEY,
                    today_charge_kwh REAL,
                    today_discharge_kwh REAL
                )",
                )
                .unwrap();
            // Day 1: 0 -> 8.5
            bak_conn.execute(
                "INSERT INTO readings (timestamp, today_charge_kwh, today_discharge_kwh) VALUES (?1, ?2, ?3)",
                rusqlite::params![day1_noon, 0.0, 0.0],
            ).unwrap();
            bak_conn.execute(
                "INSERT INTO readings (timestamp, today_charge_kwh, today_discharge_kwh) VALUES (?1, ?2, ?3)",
                rusqlite::params![day1_noon + 300, 2.1, 0.0],
            ).unwrap();
            bak_conn.execute(
                "INSERT INTO readings (timestamp, today_charge_kwh, today_discharge_kwh) VALUES (?1, ?2, ?3)",
                rusqlite::params![day1_noon + 600, 5.3, 0.0],
            ).unwrap();
            bak_conn.execute(
                "INSERT INTO readings (timestamp, today_charge_kwh, today_discharge_kwh) VALUES (?1, ?2, ?3)",
                rusqlite::params![day1_noon + 900, 8.5, 0.0],
            ).unwrap();
            // Day 2: 0 -> 7.2 (midnight reset)
            bak_conn.execute(
                "INSERT INTO readings (timestamp, today_charge_kwh, today_discharge_kwh) VALUES (?1, ?2, ?3)",
                rusqlite::params![day2_midnight + 60, 0.3, 0.0],
            ).unwrap();
            bak_conn.execute(
                "INSERT INTO readings (timestamp, today_charge_kwh, today_discharge_kwh) VALUES (?1, ?2, ?3)",
                rusqlite::params![day2_midnight + 300, 1.8, 0.0],
            ).unwrap();
            bak_conn.execute(
                "INSERT INTO readings (timestamp, today_charge_kwh, today_discharge_kwh) VALUES (?1, ?2, ?3)",
                rusqlite::params![day2_noon, 4.5, 0.0],
            ).unwrap();
            bak_conn.execute(
                "INSERT INTO readings (timestamp, today_charge_kwh, today_discharge_kwh) VALUES (?1, ?2, ?3)",
                rusqlite::params![day2_noon + 600, 7.2, 0.0],
            ).unwrap();
        }

        // ---- Step 2: create main database with v2-corrupted data ----
        // Copy backup to main, then corrupt day 2 data (carry forward 8.5)
        std::fs::copy(&backup_path, &path).unwrap();
        {
            let main_conn = Connection::open(&path).unwrap();
            // Corrupt day 2: set all day 2 values to 8.5 (v2 bug: carried forward)
            main_conn
                .execute(
                    "UPDATE readings SET today_charge_kwh = 8.5 WHERE timestamp >= ?1",
                    rusqlite::params![day2_midnight],
                )
                .unwrap();
            // Set repair_v2_done meta flag so v3 knows v2 previously ran
            main_conn
                .execute_batch(
                    "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
                )
                .unwrap();
            main_conn
                .execute_batch(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES ('repair_v2_done', '1')",
                )
                .unwrap();
        }

        // ---- Step 3: open the database (triggers v3 migration) ----
        let db = HistoryDb::open(&path).unwrap();
        let conn = db.conn.lock().unwrap();

        // ---- Step 4: verify data is corrected ----
        // Day 1 should be unchanged (wasn't corrupted)
        let d1_r1: f64 = conn
            .query_row(
                "SELECT today_charge_kwh FROM readings WHERE timestamp = ?",
                rusqlite::params![day1_noon],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            (d1_r1 - 0.0).abs() < 0.01,
            "day1 start should be 0.0, got {d1_r1}"
        );

        let d1_r4: f64 = conn
            .query_row(
                "SELECT today_charge_kwh FROM readings WHERE timestamp = ?",
                rusqlite::params![day1_noon + 900],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            (d1_r4 - 8.5).abs() < 0.01,
            "day1 end should be 8.5, got {d1_r4}"
        );

        // Day 2 should be restored from backup (not carrying forward 8.5)
        let d2_r1: f64 = conn
            .query_row(
                "SELECT today_charge_kwh FROM readings WHERE timestamp = ?",
                rusqlite::params![day2_midnight + 60],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            (d2_r1 - 0.3).abs() < 0.01,
            "day2 first row should be 0.3 (midnight reset), got {d2_r1}"
        );

        let d2_r2: f64 = conn
            .query_row(
                "SELECT today_charge_kwh FROM readings WHERE timestamp = ?",
                rusqlite::params![day2_midnight + 300],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            (d2_r2 - 1.8).abs() < 0.01,
            "day2 second row should be 1.8, got {d2_r2}"
        );

        let d2_r3: f64 = conn
            .query_row(
                "SELECT today_charge_kwh FROM readings WHERE timestamp = ?",
                rusqlite::params![day2_noon],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            (d2_r3 - 4.5).abs() < 0.01,
            "day2 noon should be 4.5, got {d2_r3}"
        );

        let d2_r4: f64 = conn
            .query_row(
                "SELECT today_charge_kwh FROM readings WHERE timestamp = ?",
                rusqlite::params![day2_noon + 600],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            (d2_r4 - 7.2).abs() < 0.01,
            "day2 end should be 7.2, got {d2_r4}"
        );

        // Verify v3 meta flag was set
        let v3_flag: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM meta WHERE key = 'repair_v3_done' AND value = '1')",
                [],
                |row| row.get(0),
            )
            .unwrap_or(false);
        assert!(v3_flag, "repair_v3_done meta flag should be set");
        assert_eq!(
            attached_databases(&conn),
            vec!["main".to_string()],
            "the backup must be detached once the restore is done"
        );

        // Clean up after closing SQLite so Windows can remove the files.
        drop(conn);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repair_v3_skips_when_already_done() {
        // Verify that v3 does NOT re-run if the meta flag is already set.
        let dir = unique_test_dir("givenergy-v3-skip");
        let path = dir.join("history.db");

        // Create a database with v3 already marked done
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS readings (
                    timestamp INTEGER PRIMARY KEY,
                    today_charge_kwh REAL
                )",
            )
            .unwrap();
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
            )
            .unwrap();
            conn.execute_batch(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('repair_v3_done', '1')",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO readings (timestamp, today_charge_kwh) VALUES (100, 5.0)",
                [],
            )
            .unwrap();
        }

        // Open -- v3 should skip because flag is set
        let db = HistoryDb::open(&path).unwrap();
        let conn = db.conn.lock().unwrap();

        // Data should be untouched
        let val: f64 = conn
            .query_row(
                "SELECT today_charge_kwh FROM readings WHERE timestamp = 100",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            (val - 5.0).abs() < 0.01,
            "data should be unchanged, got {val}"
        );

        drop(conn);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repair_migration_ignores_stale_partial_repair_table() {
        let dir = unique_test_dir("givenergy-repair-stale");
        let path = dir.join("history.db");

        // Create the current schema and complete the normal migrations once.
        drop(HistoryDb::open(&path).unwrap());

        // Simulate a process dying after creating a repair table but before
        // applying its result. The stale table deliberately contains a bad
        // replacement value for the live row.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "DELETE FROM meta WHERE key = 'repair_v2_done';
                 INSERT OR REPLACE INTO meta (key, value) VALUES ('repair_v3_done', '1');
                 INSERT INTO readings (timestamp, today_import_kwh) VALUES (1000, 2.0);
                 CREATE TABLE _repair_today_import_kwh (
                     timestamp INTEGER PRIMARY KEY,
                     orig REAL,
                     repaired REAL
                 );
                 INSERT INTO _repair_today_import_kwh (timestamp, orig, repaired)
                 VALUES (1000, 2.0, 99.0);",
            )
            .unwrap();
        }

        let db = HistoryDb::open(&path).unwrap();
        let conn = db.conn.lock().unwrap();
        let value: f64 = conn
            .query_row(
                "SELECT today_import_kwh FROM readings WHERE timestamp = 1000",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            (value - 2.0).abs() < 1e-9,
            "stale repair leaked into data: {value}"
        );
    }

    #[test]
    fn repair_backup_includes_uncheckpointed_wal_data() {
        let dir = unique_test_dir("givenergy-repair-wal");
        let path = dir.join("history.db");
        drop(HistoryDb::open(&path).unwrap());

        // Keep the writer connection open while HistoryDb::open creates the
        // repair backup. The inserted row therefore remains in WAL at the
        // point a raw file copy would be taken.
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 DELETE FROM meta WHERE key = 'repair_v2_done';
                 INSERT INTO readings (timestamp, today_import_kwh) VALUES (2000, 7.5);",
            )
            .unwrap();

        drop(HistoryDb::open(&path).unwrap());
        drop(writer);

        let backup_path = path.with_extension("db.bak");
        let backup = Connection::open(&backup_path).unwrap();
        let value: f64 = backup
            .query_row(
                "SELECT today_import_kwh FROM readings WHERE timestamp = 2000",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            (value - 7.5).abs() < 1e-9,
            "WAL row missing from backup: {value}"
        );
    }

    // ==================================================================
    // Weather observations tests
    // ==================================================================

    #[test]
    fn weather_table_created_on_open() {
        // The schema SQL must create the weather_observations table so
        // existing history.db files (without the table) get it on first
        // launch of the new code path.
        let db = test_db();
        let conn = db.conn.lock().unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='weather_observations'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "weather_observations table must exist after open");
    }

    #[test]
    fn external_temperature_is_whitelisted() {
        // The query_history loop accepts it; without the whitelist entry
        // the field is silently dropped (SQL-injection defence).
        assert!(is_allowed_field("external_temperature"));
        assert!(is_weather_field("external_temperature"));
        // Spot-check that the original whitelist is unaffected.
        assert!(is_allowed_field("battery_temperature"));
        assert!(!is_weather_field("battery_temperature"));
    }

    #[test]
    fn insert_and_query_weather() {
        let db = test_db();
        // Insert hourly observations across one day. Use a recent range so
        // the very-large `range_secs` query used by the test framework
        // covers them.
        let base = 1700000000i64;
        for hour in 0..24 {
            db.insert_weather(
                base + hour * 3600,
                10.0 + hour as f32 * 0.5,
                "current",
                Some(51.5),
                Some(-0.13),
                base + hour * 3600,
            );
        }

        let result = db
            .query_history(
                100_000_000,
                3600,
                0,
                &["external_temperature".to_string()],
                None,
            )
            .unwrap();

        let points: Vec<TimePoint> =
            serde_json::from_value(result.get("external_temperature").cloned().unwrap()).unwrap();
        assert_eq!(points.len(), 24, "all 24 hourly observations should appear");
        // Values are AVG-aggregated per bucket, so each bucket has a single
        // point equal to the inserted value (one observation per bucket).
        assert!((points[0].v - 10.0).abs() < 0.01);
        assert!((points[23].v - (10.0 + 23.0 * 0.5)).abs() < 0.01);
    }

    #[test]
    fn insert_weather_upserts_on_conflict() {
        // Same timestamp, two writes — second one wins. This is the
        // mechanism that lets a live fetch supersede a slow backfill.
        let db = test_db();
        let ts = 1700000000i64;
        db.insert_weather(ts, 12.0, "backfill", None, None, ts);
        db.insert_weather(ts, 14.5, "current", Some(51.5), Some(-0.13), ts);
        let count: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM weather_observations WHERE timestamp = ?1",
                rusqlite::params![ts],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "upsert must collapse to a single row");

        let value: f64 = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT temperature_c FROM weather_observations WHERE timestamp = ?1",
                rusqlite::params![ts],
                |row| row.get(0),
            )
            .unwrap();
        assert!((value - 14.5).abs() < 0.01, "latest write must win");
        let source: String = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT source FROM weather_observations WHERE timestamp = ?1",
                rusqlite::params![ts],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(source, "current");
    }

    // --- forecast_values (issue #283, Phase 0) ----------------------------

    fn make_solar_kwh_snapshot(ts: i64, kwh: f32) -> InverterSnapshot {
        InverterSnapshot {
            timestamp: ts,
            today_solar_kwh: kwh,
            ..Default::default()
        }
    }

    fn forecast_row(ts: i64, variable: &str, value: f64, source: &str) -> ForecastValueRow {
        ForecastValueRow {
            timestamp: ts,
            variable: variable.to_string(),
            value,
            source: source.to_string(),
            fetched_at: 1000,
        }
    }

    #[test]
    fn forecast_values_roundtrip_and_query_filters() {
        let db = test_db();
        let written = db
            .insert_forecast_values(&[
                forecast_row(100, "shortwave_radiation", 300.0, "open-meteo"),
                forecast_row(200, "shortwave_radiation", 350.0, "open-meteo"),
                forecast_row(200, "cloud_cover", 90.0, "open-meteo"),
                forecast_row(150, "shortwave_radiation", 310.0, "open-meteo"),
                // Same (ts, variable) from a different source coexists.
                forecast_row(100, "shortwave_radiation", 280.0, "solcast"),
            ])
            .unwrap();
        assert_eq!(written, 5);

        // Variable + source filter, ascending order.
        let sw = db
            .query_forecast_series("shortwave_radiation", "open-meteo", 0, i64::MAX)
            .unwrap();
        assert_eq!(
            sw,
            vec![
                ForecastPoint {
                    timestamp: 100,
                    value: 300.0
                },
                ForecastPoint {
                    timestamp: 150,
                    value: 310.0
                },
                ForecastPoint {
                    timestamp: 200,
                    value: 350.0
                },
            ]
        );

        // Half-open [since, until) window like every other history query.
        let windowed = db
            .query_forecast_series("shortwave_radiation", "open-meteo", 150, 200)
            .unwrap();
        assert_eq!(
            windowed,
            vec![ForecastPoint {
                timestamp: 150,
                value: 310.0
            }]
        );

        // Source isolation: the solcast row must not leak into the
        // open-meteo series (checked above by value) nor vice versa.
        let sc = db
            .query_forecast_series("shortwave_radiation", "solcast", 0, i64::MAX)
            .unwrap();
        assert_eq!(
            sc,
            vec![ForecastPoint {
                timestamp: 100,
                value: 280.0
            }]
        );

        // Unknown variable → empty, not an error.
        assert!(db
            .query_forecast_series("nope", "open-meteo", 0, i64::MAX)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn forecast_values_upsert_on_refetch() {
        // Re-fetching an overlapping forecast window must replace the
        // older hour's value rather than duplicate it.
        let db = test_db();
        db.insert_forecast_values(&[forecast_row(
            100,
            "shortwave_radiation",
            300.0,
            "open-meteo",
        )])
        .unwrap();
        let mut refresh = forecast_row(100, "shortwave_radiation", 320.0, "open-meteo");
        refresh.fetched_at = 2000;
        db.insert_forecast_values(&[refresh]).unwrap();

        let sw = db
            .query_forecast_series("shortwave_radiation", "open-meteo", 0, i64::MAX)
            .unwrap();
        assert_eq!(sw.len(), 1);
        assert!(
            (sw[0].value - 320.0).abs() < 1e-9,
            "newest forecast must win"
        );
    }

    #[test]
    fn daily_solar_totals_group_by_local_day_and_take_max() {
        let db = test_db();
        let day1 = Local::now().date_naive() - chrono::Duration::days(10);
        let day2 = day1 + chrono::Duration::days(1);
        let ts = |date: chrono::NaiveDate, h: u32, m: u32| {
            Local
                .from_local_datetime(&date.and_hms_opt(h, m, 0).unwrap())
                .earliest()
                .unwrap()
                .timestamp()
        };
        // Day 1: counter rises 5 → 20 → 21 across three distinct hours.
        db.insert_reading(&make_solar_kwh_snapshot(ts(day1, 6, 0), 5.0));
        db.insert_reading(&make_solar_kwh_snapshot(ts(day1, 12, 30), 20.0));
        db.insert_reading(&make_solar_kwh_snapshot(ts(day1, 18, 0), 21.0));
        // Day 2: two distinct hours.
        db.insert_reading(&make_solar_kwh_snapshot(ts(day2, 7, 0), 10.0));
        db.insert_reading(&make_solar_kwh_snapshot(ts(day2, 19, 0), 12.0));

        let totals = db.daily_solar_totals_since(0).unwrap();
        assert_eq!(totals.len(), 2);
        assert_eq!(
            totals[0],
            DailySolarTotal {
                date: day1,
                kwh: 21.0,
                hours_covered: 3
            }
        );
        assert_eq!(
            totals[1],
            DailySolarTotal {
                date: day2,
                kwh: 12.0,
                hours_covered: 2
            }
        );
    }

    #[test]
    fn daily_solar_totals_skip_zero_days_and_respect_window() {
        let db = test_db();
        let zero_day = Local::now().date_naive() - chrono::Duration::days(10);
        let real_day = zero_day + chrono::Duration::days(1);
        let ts = |date: chrono::NaiveDate, h: u32| {
            Local
                .from_local_datetime(&date.and_hms_opt(h, 0, 0).unwrap())
                .earliest()
                .unwrap()
                .timestamp()
        };
        // A no-solar day writes 0 kWh counters — must not appear at all.
        db.insert_reading(&make_solar_kwh_snapshot(ts(zero_day, 8), 0.0));
        db.insert_reading(&make_solar_kwh_snapshot(ts(zero_day, 9), 0.0));
        db.insert_reading(&make_solar_kwh_snapshot(ts(real_day, 8), 15.0));

        // Window starting after the zero day still finds the real day.
        let since = ts(zero_day, 23) + 1;
        let totals = db.daily_solar_totals_since(since).unwrap();
        assert_eq!(totals.len(), 1);
        assert_eq!(totals[0].date, real_day);
        assert!((totals[0].kwh - 15.0).abs() < 1e-9);

        // Window after everything → empty.
        assert!(db
            .daily_solar_totals_since(ts(real_day, 23) + 1)
            .unwrap()
            .is_empty());
    }

    // --- meta + consumption rows (issue #283, Phase 1) --------------------

    #[test]
    fn meta_value_roundtrip_and_isolation() {
        let db = test_db();
        assert_eq!(db.get_meta_value("forecast_pr"), None);
        db.set_meta_value("forecast_pr", "0.82").unwrap();
        assert_eq!(db.get_meta_value("forecast_pr"), Some("0.82".to_string()));
        // Upsert replaces.
        db.set_meta_value("forecast_pr", "0.9").unwrap();
        assert_eq!(db.get_meta_value("forecast_pr"), Some("0.9".to_string()));
        // Other keys untouched.
        assert_eq!(db.get_meta_value("other"), None);
    }

    #[test]
    fn consumption_rows_prefer_home_energy_and_respect_window() {
        let db = test_db();
        let base = 1_700_000_000i64;
        // Both counters present → home_energy_today_kwh wins.
        db.insert_reading(&InverterSnapshot {
            timestamp: base,
            home_energy_today_kwh: 5.0,
            today_consumption_kwh: 4.0,
            ..Default::default()
        });
        // Only the fallback counter present.
        db.insert_reading(&InverterSnapshot {
            timestamp: base + 60,
            today_consumption_kwh: 4.5,
            ..Default::default()
        });
        // Neither → row dropped entirely.
        db.insert_reading(&InverterSnapshot {
            timestamp: base + 120,
            ..Default::default()
        });
        // Outside the window.
        db.insert_reading(&InverterSnapshot {
            timestamp: base + 600,
            home_energy_today_kwh: 9.0,
            ..Default::default()
        });

        // Window starting after the first row excludes it but keeps the
        // later two.
        let rows = db.consumption_counter_rows_since(base + 1).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].timestamp, base + 60);
        assert_eq!(rows[0].kwh, Some(4.5));
        assert_eq!(rows[1].timestamp, base + 600);
        assert_eq!(rows[1].kwh, Some(9.0));
    }

    #[test]
    fn weather_query_respects_window() {
        // The same bucketing parameters as query_history — start/end filter
        // is honoured so a History tab query for "last 24h" doesn't pull in
        // every backfilled row since 1940.
        let db = test_db();
        let base = 1700000000i64;
        for hour in 0..48 {
            db.insert_weather(base + hour * 3600, 15.0, "backfill", None, None, base);
        }

        // Explicit window covering the last 6 hours of the populated range.
        let start = base + 42 * 3600;
        let end = base + 48 * 3600;
        let result = db
            .query_history(
                100_000_000,
                3600,
                0,
                &["external_temperature".to_string()],
                Some((start, end)),
            )
            .unwrap();

        let points: Vec<TimePoint> =
            serde_json::from_value(result.get("external_temperature").cloned().unwrap()).unwrap();
        assert_eq!(
            points.len(),
            6,
            "only the in-window buckets should be returned"
        );
    }

    #[test]
    fn weather_observations_since_is_ordered_and_filtered() {
        let db = test_db();
        db.insert_weather(3000, 14.0, "backfill", None, None, 3000);
        db.insert_weather(1000, 12.0, "backfill", None, None, 1000);
        db.insert_weather(2000, 13.0, "current", None, None, 2000);

        let points = db.weather_observations_since(1500).unwrap();
        assert_eq!(points.len(), 2);
        assert_eq!(points[0].timestamp, 2000);
        assert_eq!(points[0].value, 13.0);
        assert_eq!(points[1].timestamp, 3000);
        assert_eq!(points[1].value, 14.0);
        assert!(db.weather_observations_since(4000).unwrap().is_empty());
    }

    #[test]
    fn weather_query_returns_empty_for_no_data() {
        let db = test_db();
        let result = db
            .query_history(
                100_000_000,
                3600,
                0,
                &["external_temperature".to_string()],
                None,
            )
            .unwrap();
        let points: Vec<TimePoint> =
            serde_json::from_value(result.get("external_temperature").cloned().unwrap()).unwrap();
        assert!(
            points.is_empty(),
            "empty table must yield an empty response"
        );
    }

    #[test]
    fn weather_query_is_silently_dropped_for_unknown_field() {
        // Belt-and-braces: an unknown field name passes through
        // query_history without error, just doesn't appear in the result.
        // SQL injection defence — keep this guard.
        let db = test_db();
        let result = db
            .query_history(
                100_000_000,
                3600,
                0,
                &[
                    "external_temperature".to_string(),
                    "DROP TABLE readings".to_string(),
                ],
                None,
            )
            .unwrap();
        assert!(result.contains_key("external_temperature"));
        assert!(!result.contains_key("DROP TABLE readings"));
    }

    #[test]
    fn earliest_weather_observation_returns_minimum() {
        let db = test_db();
        assert!(db.earliest_weather_observation().is_none(), "empty table");

        let db = test_db();
        // Insert out-of-order to verify the SQL actually orders rather than
        // relying on insertion order.
        db.insert_weather(2000, 14.0, "backfill", None, None, 2000);
        db.insert_weather(1000, 12.0, "backfill", None, None, 1000);
        db.insert_weather(1500, 13.0, "current", None, None, 1500);

        let (ts, source) = db.earliest_weather_observation().unwrap();
        assert_eq!(ts, 1000);
        assert_eq!(source, "backfill");
    }

    #[test]
    fn weather_coexists_with_readings() {
        // End-to-end shape check: insert both an inverter reading and a
        // weather observation at the same timestamp, then query both
        // fields together. The result map must carry both keys with
        // matching bucket timestamps so the frontend can chart them on the
        // same axes.
        let db = test_db();
        let ts = 1700000000i64;
        db.insert_reading(&make_snapshot(ts, 50, 1000));
        db.insert_weather(ts, 18.5, "current", Some(51.5), Some(-0.13), ts);

        let result = db
            .query_history(
                100_000_000,
                3600,
                0,
                &["soc".to_string(), "external_temperature".to_string()],
                None,
            )
            .unwrap();

        let soc: Vec<TimePoint> =
            serde_json::from_value(result.get("soc").cloned().unwrap()).unwrap();
        let ext: Vec<TimePoint> =
            serde_json::from_value(result.get("external_temperature").cloned().unwrap()).unwrap();
        assert_eq!(soc.len(), 1);
        assert_eq!(ext.len(), 1);
        assert_eq!(soc[0].t, ext[0].t, "both must share the bucketed timestamp");
    }

    // ---- Issue #108: per-string PV1/PV2 today history fields ----

    #[test]
    fn today_pv1_kwh_and_today_pv2_kwh_are_allowed_fields() {
        // The whitelist must accept the new field names — without this,
        // /api/history requests for the per-string series would 400.
        assert!(is_allowed_field("today_pv1_kwh"));
        assert!(is_allowed_field("today_pv2_kwh"));
    }

    #[test]
    fn today_pv1_kwh_and_today_pv2_kwh_are_cumulative_fields() {
        // Per-string fields are monotonic daily counters (same shape as
        // today_solar_kwh) and must use MAX aggregation. Otherwise a
        // 5-minute bucket averaging would show lower values than reality.
        assert!(is_cumulative_field("today_pv1_kwh"));
        assert!(is_cumulative_field("today_pv2_kwh"));
    }

    #[test]
    fn insert_and_query_per_string_pv_today_with_max_aggregation() {
        // Insert three snapshots, query today_pv1_kwh / today_pv2_kwh /
        // today_solar_kwh over a wide bucket — must return the MAX of each,
        // not the average, since the fields are cumulative.
        let dir = unique_test_dir("givenergy-history-test-pv");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("pv_history.db");
        let _ = std::fs::remove_file(&path);

        let db = HistoryDb::open(&path).unwrap();
        // Use explicit (start, end) window so the test is independent of
        // wall-clock time. Three snapshots 60s apart.
        let start_ts = 1_700_000_000i64;
        // Three snapshots — PV1 climbs 5→6→7, PV2 climbs 2→2.5→3, total 7→8.5→10.
        let values = [(5.0, 2.0, 7.0), (6.0, 2.5, 8.5), (7.0, 3.0, 10.0)];
        for (i, (pv1, pv2, total)) in values.iter().enumerate() {
            let mut snap = make_snapshot(start_ts + i as i64 * 60, 50, 0);
            snap.today_pv1_kwh = *pv1;
            snap.today_pv2_kwh = *pv2;
            snap.today_solar_kwh = *total;
            db.insert_reading(&snap);
        }

        let result = db
            .query_history(
                3600,
                300,
                0,
                &[
                    "today_pv1_kwh".to_string(),
                    "today_pv2_kwh".to_string(),
                    "today_solar_kwh".to_string(),
                ],
                Some((start_ts, start_ts + 3 * 60)),
            )
            .unwrap();

        let pv1_pts: Vec<TimePoint> =
            serde_json::from_value(result.get("today_pv1_kwh").cloned().unwrap()).unwrap();
        let pv2_pts: Vec<TimePoint> =
            serde_json::from_value(result.get("today_pv2_kwh").cloned().unwrap()).unwrap();
        let total_pts: Vec<TimePoint> =
            serde_json::from_value(result.get("today_solar_kwh").cloned().unwrap()).unwrap();

        assert!(!pv1_pts.is_empty(), "PV1 series must have data");
        assert!(!pv2_pts.is_empty(), "PV2 series must have data");
        assert!(!total_pts.is_empty(), "Total series must have data");

        // MAX aggregation across the three samples.
        let pv1_max = pv1_pts
            .iter()
            .map(|p| p.v)
            .fold(f64::NEG_INFINITY, f64::max);
        let pv2_max = pv2_pts
            .iter()
            .map(|p| p.v)
            .fold(f64::NEG_INFINITY, f64::max);
        let total_max = total_pts
            .iter()
            .map(|p| p.v)
            .fold(f64::NEG_INFINITY, f64::max);
        assert!(
            (pv1_max - 7.0).abs() < 1e-6,
            "PV1 MAX must be 7.0; got {pv1_max}"
        );
        assert!(
            (pv2_max - 3.0).abs() < 1e-6,
            "PV2 MAX must be 3.0; got {pv2_max}"
        );
        assert!(
            (total_max - 10.0).abs() < 1e-6,
            "Total MAX must be 10.0; got {total_max}"
        );

        // Invariant: total == pv1 + pv2 (with per-string sum preference).
        assert!(
            (total_max - (pv1_max + pv2_max)).abs() < 1e-6,
            "Total must equal PV1+PV2 in MAX view"
        );
    }

    #[test]
    fn existing_db_migrates_today_pv_columns() {
        // Simulate an existing DB created before the per-string columns
        // existed. After reopening with the current code, the ALTER
        // migrations must add the columns and inserts must succeed.
        let dir = unique_test_dir("givenergy-history-test-pv-mig");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("legacy_pv.db");
        let _ = std::fs::remove_file(&path);

        // Open with current schema (which includes the ALTER migration),
        // insert a row with the new fields, reopen, read back.
        {
            let db = HistoryDb::open(&path).unwrap();
            let mut snap = make_snapshot(1_000, 50, 0);
            snap.today_pv1_kwh = 4.5;
            snap.today_pv2_kwh = 2.0;
            db.insert_reading(&snap);
        }
        {
            let db = HistoryDb::open(&path).unwrap();
            let conn = db.conn.lock().unwrap();
            let pv1: Option<f64> = conn
                .query_row(
                    "SELECT today_pv1_kwh FROM readings WHERE timestamp = 1000",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let pv2: Option<f64> = conn
                .query_row(
                    "SELECT today_pv2_kwh FROM readings WHERE timestamp = 1000",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                pv1.map(|v| (v - 4.5).abs() < 1e-6).unwrap_or(false),
                "got {pv1:?}"
            );
            assert!(
                pv2.map(|v| (v - 2.0).abs() < 1e-6).unwrap_or(false),
                "got {pv2:?}"
            );
        }
    }

    #[test]
    fn existing_db_migrates_pv_pct_columns() {
        // issue #110: an existing DB opened with the new schema must ALTER
        // in the pv1_pct / pv2_pct columns and inserts must succeed.
        let dir = unique_test_dir("givenergy-history-test-pct-mig");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("legacy_pct.db");
        let _ = std::fs::remove_file(&path);

        // Open with current schema (includes the pv_pct ALTER migration).
        {
            let db = HistoryDb::open(&path).unwrap();
            let mut snap = make_snapshot(2_000, 50, 0);
            snap.pv1_pct = Some(76.76);
            snap.pv2_pct = Some(44.85);
            db.insert_reading(&snap);
        }
        {
            let db = HistoryDb::open(&path).unwrap();
            let conn = db.conn.lock().unwrap();
            let pv1: Option<f64> = conn
                .query_row(
                    "SELECT pv1_pct FROM readings WHERE timestamp = 2000",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let pv2: Option<f64> = conn
                .query_row(
                    "SELECT pv2_pct FROM readings WHERE timestamp = 2000",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                pv1.map(|v| (v - 76.76).abs() < 1e-3).unwrap_or(false),
                "got pv1_pct = {pv1:?}"
            );
            assert!(
                pv2.map(|v| (v - 44.85).abs() < 1e-3).unwrap_or(false),
                "got pv2_pct = {pv2:?}"
            );
        }
    }

    #[test]
    fn query_rejects_per_string_field_when_not_yet_migrated() {
        // Belt-and-braces: even if migration hasn't run for some reason,
        // the API path validates the field name against ALLOWED_FIELDS,
        // not the column existence. Field name recognition is independent
        // of column existence at query time. (The migration is what adds
        // the column, but a missing column would surface as an SQLite
        // error, not a 400 from the API layer.)
        assert!(
            is_allowed_field("today_pv1_kwh"),
            "API must whitelist the field name"
        );
    }

    // -----------------------------------------------------------------------
    // Cost / income series
    // -----------------------------------------------------------------------

    fn local_midnight_secs(day_offset: i64) -> i64 {
        let date = Local::now().date_naive() + chrono::Duration::days(day_offset);
        Local
            .from_local_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
            .earliest()
            .unwrap()
            .timestamp()
    }

    /// Unix time `min_of_day` local wall-clock minutes into the local day
    /// `day_offset` days from today. Built from wall time rather than
    /// `midnight + offset` so a clock-change day (23 or 25 hours) still puts
    /// each reading at its intended local time — the cost tests price by
    /// local time-of-use, and three days from "today" cross a clock change
    /// a few days a year. `None` for a wall time the spring-forward gap skips.
    fn local_day_secs(day_offset: i64, min_of_day: i64) -> Option<i64> {
        let date = Local::now().date_naive() + chrono::Duration::days(day_offset);
        let wall = date.and_hms_opt((min_of_day / 60) as u32, (min_of_day % 60) as u32, 0)?;
        Local
            .from_local_datetime(&wall)
            .earliest()
            .map(|t| t.timestamp())
    }

    /// Insert one local day of a daily-resetting export counter at 30-min
    /// resolution. The counter rises 0 → `daily_kwh` between `rise_start_min`
    /// and `rise_end_min` (local minutes-of-day) and plateaus after, so the
    /// day's last reading carries the full daily total. It is 0 at the day's
    /// local midnight (step 0), modelling the inverter's midnight reset.
    fn insert_export_day(
        db: &HistoryDb,
        day_offset: i64,
        daily_kwh: f32,
        rise_start_min: i64,
        rise_end_min: i64,
    ) {
        for step in 0..48i64 {
            let min_of_day = step * 30;
            let Some(ts) = local_day_secs(day_offset, min_of_day) else {
                continue;
            };
            let frac = if min_of_day <= rise_start_min {
                0.0
            } else if min_of_day >= rise_end_min {
                1.0
            } else {
                (min_of_day - rise_start_min) as f64 / (rise_end_min - rise_start_min) as f64
            };
            db.insert_reading(&make_snapshot_with_kwh(
                ts,
                0.0,
                (daily_kwh as f64 * frac) as f32,
            ));
        }
    }

    /// Insert one local day of a daily-resetting IMPORT counter (mirror of
    /// [`insert_export_day`] on the import side). Used by the cost-breakdown
    /// tests, where the standing charge only applies to the import direction.
    fn insert_import_day(
        db: &HistoryDb,
        day_offset: i64,
        daily_kwh: f32,
        rise_start_min: i64,
        rise_end_min: i64,
    ) {
        for step in 0..48i64 {
            let min_of_day = step * 30;
            let Some(ts) = local_day_secs(day_offset, min_of_day) else {
                continue;
            };
            let frac = if min_of_day <= rise_start_min {
                0.0
            } else if min_of_day >= rise_end_min {
                1.0
            } else {
                (min_of_day - rise_start_min) as f64 / (rise_end_min - rise_start_min) as f64
            };
            db.insert_reading(&make_snapshot_with_kwh(
                ts,
                (daily_kwh as f64 * frac) as f32,
                0.0,
            ));
        }
    }

    fn series_total(series: &[TimePoint]) -> f64 {
        series.last().map(|p| p.v).unwrap_or(0.0)
    }

    /// Cumulative value of a breakdown component at its last bucket.
    fn breakdown_energy_total(series: &[CostComponentPoint]) -> f64 {
        series.last().map(|p| p.energy_gbp).unwrap_or(0.0)
    }
    fn breakdown_standing_total(series: &[CostComponentPoint]) -> f64 {
        series.last().map(|p| p.standing_gbp).unwrap_or(0.0)
    }

    /// A `HistoryWindow` pinned to explicit `(start, end)` UTC-second bounds —
    /// the form every cost-series test uses. `range_secs`/`offset` are unused
    /// when `explicit_window` is `Some`.
    fn window(start: i64, end: i64) -> HistoryWindow {
        HistoryWindow {
            range_secs: 0,
            offset: 0,
            explicit_window: Some((start, end)),
        }
    }

    fn tou_export_tariff() -> crate::settings::TariffConfig {
        // Off-peak 0.10 all day except a 16:00-19:00 peak at 0.30.
        crate::settings::TariffConfig {
            slots: vec![
                crate::settings::TariffSlot {
                    start: "00:00".into(),
                    end: "16:00".into(),
                    rate: 0.10,
                },
                crate::settings::TariffSlot {
                    start: "16:00".into(),
                    end: "19:00".into(),
                    rate: 0.30,
                },
                crate::settings::TariffSlot {
                    start: "19:00".into(),
                    end: "23:59".into(),
                    rate: 0.10,
                },
            ],
        }
    }

    #[test]
    fn cost_series_total_is_bucket_size_independent() {
        // The core regression: the cumulative total must not
        // change with the selected range's bucket width. Three local days of
        // export, ALL generated inside the 16:00-19:00 peak window, priced with
        // a time-of-use tariff. Because the running total is integrated at
        // native reading resolution, every bucket size yields the same final
        // value - and that value reflects the peak rate even on the 24h bucket
        // (the old MAX-bucket reconstruction collapsed wide ranges to the
        // off-peak rate).
        let db = test_db();
        for d in 0..3 {
            insert_export_day(&db, d, 10.0, 16 * 60, 18 * 60 + 30); // 16:00-18:30
        }
        let start = local_midnight_secs(0) - 60;
        let end = local_midnight_secs(3) + 60;
        let tou = tou_export_tariff();

        let totals: Vec<f64> = [1800i64, 3600, 7200, 43200, 86400]
            .iter()
            .map(|&b| {
                let s = db
                    .query_cost_series(&window(start, end), b, "today_export_kwh", &tou, 0.10, 0.0)
                    .unwrap();
                series_total(&s)
            })
            .collect();

        for w in totals.windows(2) {
            assert!(
                (w[0] - w[1]).abs() < 1e-9,
                "cost total drifted with bucket size: {totals:?}"
            );
        }
        // 3 days × 10 kWh, all in the peak window → 30 kWh × £0.30 = £9.00.
        assert!(
            (totals[0] - 9.0).abs() < 1e-6,
            "expected £9.00 at peak rate, got {}",
            totals[0]
        );
    }

    #[test]
    fn cost_series_prices_each_increment_at_its_local_time() {
        // Same energy (10 kWh in a day), once in the peak window and once in an
        // off-peak window, must price at the respective rates - proving the
        // rate is applied at the time the energy was produced.
        let tou = tou_export_tariff();
        let start = local_midnight_secs(0) - 60;
        let end = local_midnight_secs(1) + 60;

        let db_peak = test_db();
        insert_export_day(&db_peak, 0, 10.0, 16 * 60, 18 * 60 + 30);
        let peak = series_total(
            &db_peak
                .query_cost_series(
                    &window(start, end),
                    1800,
                    "today_export_kwh",
                    &tou,
                    0.10,
                    0.0,
                )
                .unwrap(),
        );

        let db_off = test_db();
        insert_export_day(&db_off, 0, 10.0, 6 * 60, 10 * 60);
        let off = series_total(
            &db_off
                .query_cost_series(
                    &window(start, end),
                    1800,
                    "today_export_kwh",
                    &tou,
                    0.10,
                    0.0,
                )
                .unwrap(),
        );

        assert!(
            (peak - 3.0).abs() < 1e-6,
            "10 kWh @ peak 0.30 = £3.00, got {peak}"
        );
        assert!(
            (off - 1.0).abs() < 1e-6,
            "10 kWh @ off-peak 0.10 = £1.00, got {off}"
        );
    }

    #[test]
    fn cost_series_credits_each_day_once_after_reset() {
        // Three days at a flat rate must sum each day's energy exactly once.
        // A double-count (the symptom that inflated narrow ranges) would
        // roughly double this.
        let db = test_db();
        for d in 0..3 {
            insert_export_day(&db, d, 8.0, 6 * 60, 10 * 60);
        }
        let start = local_midnight_secs(0) - 60;
        let end = local_midnight_secs(3) + 60;
        let flat = crate::settings::TariffConfig::flat(0.10);
        let total = series_total(
            &db.query_cost_series(
                &window(start, end),
                86400,
                "today_export_kwh",
                &flat,
                0.10,
                0.0,
            )
            .unwrap(),
        );
        // 3 × 8 kWh × £0.10 = £2.40.
        assert!((total - 2.4).abs() < 1e-6, "expected £2.40, got {total}");
    }

    #[test]
    fn cost_series_ignores_same_day_dip_without_recounting_recovery() {
        // A transient sensor dip mid-day must not subtract energy, and the
        // recovery back up to the prior peak must not be re-counted.
        let db = test_db();
        let m = local_midnight_secs(0);
        let pts: [(i64, f32); 5] = [
            (0, 0.0),       // 00:00 baseline
            (8 * 60, 5.0),  // 08:00 → +5
            (9 * 60, 1.0),  // 09:00 glitch dip (ignored, baseline held at 5)
            (10 * 60, 5.0), // 10:00 recovery (no new energy)
            (12 * 60, 8.0), // 12:00 → +3
        ];
        for (min, v) in pts {
            db.insert_reading(&make_snapshot_with_kwh(m + min * 60, 0.0, v));
        }
        let start = m - 60;
        let end = local_midnight_secs(1) + 60;
        let flat = crate::settings::TariffConfig::flat(1.0);
        let total = series_total(
            &db.query_cost_series(
                &window(start, end),
                3600,
                "today_export_kwh",
                &flat,
                1.0,
                0.0,
            )
            .unwrap(),
        );
        // True energy is the monotone envelope 0 -> 8 = 8 kWh at £1.00 = £8.00.
        assert!(
            (total - 8.0).abs() < 1e-6,
            "dip recovery double-counted: got {total}"
        );
    }

    #[test]
    fn cost_series_ignores_repeated_near_zero_reset_within_the_day() {
        let db = test_db();
        let m = local_midnight_secs(0);
        for (offset, value) in [
            (-60, 10.0),
            (0, 0.0),
            (300, 0.4),
            (600, 0.0),
            (900, 0.0),
            (3600, 10.7),
        ] {
            db.insert_reading(&make_snapshot_with_kwh(m + offset, 0.0, value));
        }
        let flat = crate::settings::TariffConfig::flat(1.0);
        let total = series_total(
            &db.query_cost_series(
                &window(m - 60, m + 3601),
                300,
                "today_export_kwh",
                &flat,
                1.0,
                0.0,
            )
            .unwrap(),
        );
        assert!(
            (total - 10.7).abs() < 1e-6,
            "phantom reset was billed: {total}"
        );
    }

    #[test]
    fn energy_summary_accepts_a_recovered_same_day_reboot_reset() {
        let samples = [
            (0, 10.0),
            (3600, 0.0),
            (7200, 4.0),
            (10_800, 0.0),
            (14_400, 1.5),
        ];
        // The second reset is only four hours after the first, but the
        // counter recovered to 4 kWh first, so it is a genuine reboot reset.
        assert!((counter_total_in_window(&samples, 0, 14_401) - 5.5).abs() < 1e-6);
    }

    #[test]
    fn cost_series_treats_near_midnight_counter_collapse_as_reset() {
        // Issue #184: if the first reading inside a Today/calendar window still
        // carries yesterday's daily counter (the inverter reset arrives a minute
        // or two after the UI's local-midnight window open), the cost walk used
        // that high value as the same-day baseline. The subsequent reset to 0
        // was treated as a glitch and the baseline stayed high, so a normal day
        // that exported less than yesterday showed no export income even though
        // the raw `today_export_kwh` history was correct.
        let db = test_db();
        let m = local_midnight_secs(0);
        db.insert_reading(&make_snapshot_with_kwh(m + 10, 0.0, 18.0)); // stale pre-reset value
        db.insert_reading(&make_snapshot_with_kwh(m + 70, 0.0, 0.0)); // true daily reset
        db.insert_reading(&make_snapshot_with_kwh(m + 12 * 3600, 0.0, 4.0));
        db.insert_reading(&make_snapshot_with_kwh(m + 15 * 3600, 0.0, 8.0));

        let flat = crate::settings::TariffConfig::flat(0.20);
        let total = series_total(
            &db.query_cost_series(
                &window(m, local_midnight_secs(1)),
                300,
                "today_export_kwh",
                &flat,
                0.20,
                0.0,
            )
            .unwrap(),
        );

        assert!(
            (total - 1.60).abs() < 1e-6,
            "8 kWh exported after reset at £0.20 should be credited, got {total}"
        );
    }

    #[test]
    fn cost_series_does_not_misprice_energy_accrued_during_a_gap() {
        // Recording resumes mid-afternoon (peak window) after a gap, with the
        // counter already at 9 kWh produced at unknown (mostly off-peak) times.
        // That 9 kWh must NOT be billed at the 17:00 peak rate; only energy
        // observed via within-day deltas after resumption is counted.
        let db = test_db();
        let m0 = local_midnight_secs(0);
        db.insert_reading(&make_snapshot_with_kwh(m0 + 6 * 3600, 0.0, 0.0)); // 06:00, then a gap
        let m1 = local_midnight_secs(1);
        db.insert_reading(&make_snapshot_with_kwh(m1 + 17 * 3600, 0.0, 9.0)); // resume 17:00, raw 9
        db.insert_reading(&make_snapshot_with_kwh(m1 + 17 * 3600 + 1800, 0.0, 10.5)); // 17:30
        db.insert_reading(&make_snapshot_with_kwh(m1 + 18 * 3600, 0.0, 11.0)); // 18:00
        db.insert_reading(&make_snapshot_with_kwh(m1 + 18 * 3600 + 1800, 0.0, 12.0)); // 18:30
        let start = m0 - 60;
        let end = m1 + 19 * 3600;
        let tou = tou_export_tariff();
        let total = series_total(
            &db.query_cost_series(
                &window(start, end),
                1800,
                "today_export_kwh",
                &tou,
                0.10,
                0.0,
            )
            .unwrap(),
        );
        // Only the observed 9 -> 12 = 3 kWh (all peak) is credited: 3 x 0.30 = 0.90.
        // The pre-resumption 9 kWh is not retroactively priced at the peak rate
        // (which would have given 12 x 0.30 = 3.60).
        assert!(
            (total - 0.90).abs() < 1e-6,
            "gap energy mis-priced: got {total}"
        );
    }

    #[test]
    fn cost_series_credits_sustained_high_power_under_ceiling() {
        // ~20 kW import sustained for 10 minutes (0.333 kWh/min) must be credited
        // in full. The old 15 kW ceiling (0.25 kWh per 60s poll) wrongly dropped
        // every step and stranded the whole session at ~0.
        let db = test_db();
        let m = local_midnight_secs(0);
        db.insert_reading(&make_snapshot_with_kwh(m + 12 * 3600, 0.0, 0.0)); // noon, import 0
        let mut kwh = 0.0f32;
        for i in 1..=10i64 {
            kwh += 20.0 / 60.0; // 20 kW for one minute
            db.insert_reading(&make_snapshot_with_kwh(m + 12 * 3600 + i * 60, kwh, 0.0));
        }
        let start = m - 60;
        let end = m + 13 * 3600;
        let flat = crate::settings::TariffConfig::flat(0.25);
        let total = series_total(
            &db.query_cost_series(
                &window(start, end),
                1800,
                "today_import_kwh",
                &flat,
                0.25,
                0.0,
            )
            .unwrap(),
        );
        // ~3.33 kWh at 0.25 ~= £0.83. Must be far above zero (the bug gave ~0).
        assert!(
            (total - 0.833).abs() < 0.02,
            "sustained high power dropped: got {total}"
        );
    }

    #[test]
    fn cost_series_still_clamps_a_gross_transient_spike() {
        // A single corrupt reading that jumps the counter by orders of magnitude
        // and then returns must not inflate the total.
        let db = test_db();
        let m = local_midnight_secs(0);
        db.insert_reading(&make_snapshot_with_kwh(m + 12 * 3600, 0.0, 5.0)); // 12:00 export 5
        db.insert_reading(&make_snapshot_with_kwh(m + 12 * 3600 + 60, 0.0, 5000.0)); // spike
        db.insert_reading(&make_snapshot_with_kwh(m + 12 * 3600 + 120, 0.0, 5.2)); // back to normal
        db.insert_reading(&make_snapshot_with_kwh(m + 12 * 3600 + 180, 0.0, 5.4));
        let start = m - 60;
        let end = m + 13 * 3600;
        let flat = crate::settings::TariffConfig::flat(1.0);
        let total = series_total(
            &db.query_cost_series(
                &window(start, end),
                1800,
                "today_export_kwh",
                &flat,
                1.0,
                0.0,
            )
            .unwrap(),
        );
        // The 5 -> 5000 spike is dropped (baseline held at 5); only 5 -> 5.2 -> 5.4
        // = 0.4 kWh of real growth is credited: 0.4 x 1.0 = £0.40.
        assert!(
            (total - 0.4).abs() < 1e-6,
            "gross spike not clamped: got {total}"
        );
    }

    // -----------------------------------------------------------------------
    // Issue #131: standing-charge (p/day) integration into the cost series.
    //
    // The historical-cost tests above intentionally pass `0.0` for the new
    // standing-charge parameter to keep the regression baseline stable.
    // These tests exercise the new parameter and confirm the documented
    // behaviour: zero leaves the series unchanged; a non-zero value
    // debits the per-day amount once at the start of each local day the
    // window covers (the cost graph line steps up at every local
    // midnight within the window); partial-day windows are handled
    // correctly; the empty-window fallback still emits the standing-charge
    // value; bucket-size independence is preserved.
    // -----------------------------------------------------------------------

    /// Read the bucket timestamps as `(unix_seconds, value)` pairs. The
    /// per-day step test reads the timestamps to confirm the standing-charge
    /// debits land on local-midnight boundaries.
    fn series_points(series: &[TimePoint]) -> Vec<(i64, f64)> {
        series.iter().map(|p| (p.t / 1000, p.v)).collect()
    }

    #[test]
    fn cost_series_standing_charge_zero_is_a_no_op() {
        // The historical-cost series must be byte-identical whether the
        // Standing Charge is explicitly 0 or omitted (older callers pass
        // 0). Regression guard for issue #131.
        let db = test_db();
        insert_export_day(&db, 0, 10.0, 6 * 60, 10 * 60);
        let start = local_midnight_secs(0) - 60;
        let end = local_midnight_secs(1) + 60;
        let flat = crate::settings::TariffConfig::flat(0.25);
        let baseline = series_total(
            &db.query_cost_series(
                &window(start, end),
                1800,
                "today_export_kwh",
                &flat,
                0.25,
                0.0,
            )
            .unwrap(),
        );
        assert!(
            (baseline - 2.5).abs() < 1e-6,
            "10 kWh @ 0.25 = £2.50; got {baseline}"
        );
    }

    #[test]
    fn cost_series_standing_charge_debits_at_each_local_midnight() {
        // A 4-day window (00:00 day-0 → 00:00 day-4) must show exactly 4
        // standing-charge debits, one per local day touched, NOT a single
        // flat offset at window open. The cumulative series therefore
        // shows visible steps at each local midnight (matching how UK
        // bills actually look).
        let db = test_db();
        for d in 0..3 {
            insert_export_day(&db, d, 5.0, 6 * 60, 10 * 60); // 5 kWh each day
        }
        let start = local_midnight_secs(0);
        let end = local_midnight_secs(4);
        let flat = crate::settings::TariffConfig::flat(0.10);
        let series = db
            .query_cost_series(
                &window(start, end),
                1800,
                "today_export_kwh",
                &flat,
                0.10,
                54.86,
            )
            .unwrap();
        // kWh cost: 3 × 5 × £0.10 = £1.50. Standing Charge: 4 × £0.5486 = £2.1944.
        let expected_total = 1.50 + 4.0 * 0.5486;
        let got = series_total(&series);
        assert!(
            (got - expected_total).abs() < 1e-3,
            "4-day window total should be kWh + 4 × Standing Charge (got {got}, expected {expected_total})"
        );
        // The very first bucket (before any kWh is consumed) should carry
        // only ONE day's Standing Charge, NOT the full 4-day amount.
        let first = series.first().map(|p| p.v).unwrap_or(0.0);
        assert!(
            (first - 0.5486).abs() < 1e-3,
            "first bucket should carry only day-1 Standing Charge (got {first})"
        );
        // The last bucket must carry all 4 days of Standing Charge plus
        // the per-kWh total — already verified by `series_total` above.
        let last = series.last().map(|p| p.v).unwrap_or(0.0);
        assert!(
            (last - expected_total).abs() < 1e-3,
            "last bucket should equal kWh + 4 × Standing Charge (got {last})"
        );
    }

    #[test]
    fn cost_series_standing_charge_single_day_window_credits_one_day() {
        // A window that starts and ends on the same local day, with no
        // contained local midnight, must credit exactly one day (the
        // partial-day at window open, which under UK billing incurs the
        // full daily fee).
        let db = test_db();
        insert_export_day(&db, 0, 5.0, 6 * 60, 10 * 60);
        let m = local_midnight_secs(0);
        // 00:00 → 23:59 same day. No midnight contained in the window.
        let start = m;
        let end = m + 23 * 3600 + 59 * 60;
        let flat = crate::settings::TariffConfig::flat(0.25);
        let series = db
            .query_cost_series(
                &window(start, end),
                3600,
                "today_export_kwh",
                &flat,
                0.25,
                54.86,
            )
            .unwrap();
        // kWh: 5 × £0.25 = £1.25. Standing Charge: 1 × £0.5486.
        let expected = 1.25 + 0.5486;
        let got = series_total(&series);
        assert!(
            (got - expected).abs() < 1e-3,
            "single-day no-midnight window should credit exactly one day (got {got}, expected {expected})"
        );
    }

    #[test]
    fn cost_series_standing_charge_no_midnight_in_window_credits_one_day() {
        // A window that sits entirely within one local day (e.g. 12h
        // starting at 06:00, ending at 18:00) contains no local-midnight
        // boundary. UK bills still charge the daily fee for that day, so
        // we credit one full day. The series must show £0.5486 even though
        // no day boundary was crossed.
        let db = test_db();
        // 06:00 → 18:00, no readings anywhere in that stretch.
        let m = local_midnight_secs(0);
        let start = m + 6 * 3600;
        let end = m + 18 * 3600;
        let flat = crate::settings::TariffConfig::flat(0.25);
        let series = db
            .query_cost_series(
                &window(start, end),
                3600,
                "today_import_kwh",
                &flat,
                0.25,
                54.86,
            )
            .unwrap();
        // No readings → no per-kWh cost. Standing Charge: £0.5486 (one day,
        // partial first day still incurs the daily fee under UK billing).
        let got = series_total(&series);
        assert!(
            (got - 0.5486).abs() < 1e-3,
            "no-midnight window must still credit one full day (got {got})"
        );
    }

    #[test]
    fn cost_series_standing_charge_partial_first_day_credits_one_day() {
        // A 12h window starting at local midnight (00:00 → 12:00) contains
        // no local midnight, but the user is still in that day so it should
        // be billed at one full day's Standing Charge.
        let db = test_db();
        let m = local_midnight_secs(0);
        let start = m;
        let end = m + 12 * 3600;
        let flat = crate::settings::TariffConfig::flat(0.25);
        let series = db
            .query_cost_series(
                &window(start, end),
                3600,
                "today_import_kwh",
                &flat,
                0.25,
                54.86,
            )
            .unwrap();
        let got = series_total(&series);
        assert!(
            (got - 0.5486).abs() < 1e-3,
            "partial first day must still credit one full day (got {got})"
        );
    }

    #[test]
    fn cost_series_standing_charge_crossing_two_midnights_credits_three_days() {
        // A 60h window (00:00 day-0 → 12:00 day-2) crosses TWO local
        // midnights, meaning the user lives through 3 distinct calendar
        // days (today, tomorrow, day-after). We credit 3 days × £0.5486
        // = £1.6458 in Standing Charge.
        let db = test_db();
        let m = local_midnight_secs(0);
        let start = m;
        let end = m + 60 * 3600;
        let flat = crate::settings::TariffConfig::flat(0.25);
        let series = db
            .query_cost_series(
                &window(start, end),
                3600,
                "today_import_kwh",
                &flat,
                0.25,
                54.86,
            )
            .unwrap();
        let got = series_total(&series);
        assert!(
            (got - 3.0 * 0.5486).abs() < 1e-3,
            "60h window crossing 2 midnights must credit 3 days (got {got})"
        );
    }

    #[test]
    fn cost_series_standing_charge_negative_input_is_clamped_to_zero() {
        // A negative Standing Charge is not a real-world concept and would
        // invert the cost graph (subtracting from the cumulative total).
        // The implementation clamps to 0; the output must be byte-identical
        // to passing 0 explicitly.
        let db = test_db();
        insert_export_day(&db, 0, 5.0, 6 * 60, 10 * 60);
        let m = local_midnight_secs(0);
        let start = m - 60;
        let end = m + 24 * 3600;
        let flat = crate::settings::TariffConfig::flat(0.25);
        let baseline = series_total(
            &db.query_cost_series(
                &window(start, end),
                1800,
                "today_export_kwh",
                &flat,
                0.25,
                0.0,
            )
            .unwrap(),
        );
        let clamped = series_total(
            &db.query_cost_series(
                &window(start, end),
                1800,
                "today_export_kwh",
                &flat,
                0.25,
                -100.0,
            )
            .unwrap(),
        );
        assert!(
            (baseline - clamped).abs() < 1e-9,
            "negative Standing Charge must clamp to 0 (baseline {baseline}, clamped {clamped})"
        );
    }

    #[test]
    fn cost_series_standing_charge_emits_bucket_when_no_data() {
        // A query over a stretch with no readings must still surface the
        // standing-charge value — otherwise a quiet day would show as £0
        // in the History cost graph even though the user is paying for a
        // daily standing fee. The 24h window [m, m+24h) is exactly one
        // local calendar day (issue #269), so we credit 1 day × £0.5486.
        let db = test_db();
        let m = local_midnight_secs(0);
        let start = m;
        let end = m + 24 * 3600;
        let flat = crate::settings::TariffConfig::flat(0.25);
        let series = db
            .query_cost_series(
                &window(start, end),
                3600,
                "today_import_kwh",
                &flat,
                0.25,
                54.86,
            )
            .unwrap();
        assert!(
            !series.is_empty(),
            "empty-window fallback must still emit at least one bucket"
        );
        let first = series.first().map(|p| p.v).unwrap_or(0.0);
        assert!(
            (first - 0.5486).abs() < 1e-3,
            "empty-window first bucket should carry 1 day of Standing Charge (got {first})"
        );
    }

    #[test]
    fn cost_series_standing_charge_does_not_break_bucket_size_independence() {
        // Regression guard for the existing bucket-size-independence
        // property: with a non-zero Standing Charge, the cumulative total
        // must still be the same across every bucket width. Issue #131.
        let db = test_db();
        for d in 0..3 {
            insert_export_day(&db, d, 10.0, 6 * 60, 10 * 60);
        }
        // 4-day window: 00:00 day-0 → 00:00 day-4 (crosses 3 midnights,
        // touches 4 calendar days).
        let start = local_midnight_secs(0);
        let end = local_midnight_secs(4);
        let flat = crate::settings::TariffConfig::flat(0.25);
        let totals: Vec<f64> = [1800i64, 3600, 7200, 43200, 86400]
            .iter()
            .map(|&b| {
                series_total(
                    &db.query_cost_series(
                        &window(start, end),
                        b,
                        "today_export_kwh",
                        &flat,
                        0.25,
                        54.86,
                    )
                    .unwrap(),
                )
            })
            .collect();
        for w in totals.windows(2) {
            assert!(
                (w[0] - w[1]).abs() < 1e-9,
                "cost total drifted with bucket size when Standing Charge is non-zero: {totals:?}"
            );
        }
        // kWh: 3 × 10 × £0.25 = £7.50. Standing Charge: 4 × £0.5486 = £2.1944.
        let expected = 7.50 + 4.0 * 0.5486;
        assert!(
            (totals[0] - expected).abs() < 1e-3,
            "expected {expected}, got {}",
            totals[0]
        );
    }

    #[test]
    fn cost_series_standing_charge_step_lands_on_local_midnight() {
        // Verify the per-day standing-charge step pattern. Insert readings
        // spanning a local midnight: 22:00 day-0 → 03:00 day-1, with
        // kWh activity on both sides. The cumulative cost graph must
        // show a visible step at the midnight boundary, exactly one day's
        // worth of Standing Charge in size.
        let db = test_db();
        let m = local_midnight_secs(0);
        let start = m + 22 * 3600;
        let end = m + 27 * 3600;
        // 5 kWh across day-0 evening (20:00 → 23:30) and day-1 morning
        // (00:00 → 02:30) so we have observations straddling midnight.
        insert_export_day(&db, 0, 5.0, 20 * 60, 23 * 60 + 30);
        insert_export_day(&db, 1, 5.0, 30, 2 * 60 + 30);
        let flat = crate::settings::TariffConfig::flat(0.25);
        let series = db
            .query_cost_series(
                &window(start, end),
                3600,
                "today_export_kwh",
                &flat,
                0.25,
                54.86,
            )
            .unwrap();
        let points = series_points(&series);
        assert!(!points.is_empty(), "series must have at least one bucket");
        // The very first bucket (open day, before midnight) carries the
        // open-day debit (1 day) plus whatever kWh cost has accumulated
        // up to that point. We only check the standing-charge portion:
        // it must equal exactly one day's worth, even if some kWh cost
        // has accrued.
        let first_v = points[0].1;
        let first_kwh_share = first_v - 0.5486;
        assert!(
            first_kwh_share >= -1e-6,
            "first bucket must include the open-day Standing Charge (got {first_v})"
        );
        // The very last bucket (after the crossed midnight) must carry
        // 2 × £0.5486 plus any kWh cost.
        let last_v = points.last().unwrap().1;
        assert!(
            last_v > 2.0 * 0.5486,
            "last bucket (after midnight) must include the second day's Standing Charge on top of kWh cost (got {last_v})"
        );
        // The graph line must show a clear visible step at midnight:
        // the maximum value in the second half of the series must be
        // strictly greater than the maximum value in the first half
        // (by at least the per-day Standing Charge amount).
        let mid_idx = points.len() / 2;
        let pre_midnight = points[..mid_idx]
            .iter()
            .map(|(_, v)| *v)
            .fold(f64::NEG_INFINITY, f64::max);
        let post_midnight = points[mid_idx..]
            .iter()
            .map(|(_, v)| *v)
            .fold(f64::NEG_INFINITY, f64::max);
        assert!(
            post_midnight - pre_midnight >= 0.5486 - 1e-6,
            "the cost graph must step UP at the local midnight by at least one day's Standing Charge (pre={pre_midnight}, post={post_midnight})"
        );
    }

    // -- Import-cost breakdown (energy vs standing charge) -----------------

    #[test]
    fn cost_breakdown_energy_plus_standing_equals_total_per_bucket() {
        // The two breakdown components must sum, bucket-for-bucket, to the
        // total `query_cost_series` plots — the invariant the History chart
        // relies on to draw energy and standing charge as separate lines
        // whose implied sum is the (red) total line.
        let db = test_db();
        for d in 0..3 {
            insert_import_day(&db, d, 10.0, 6 * 60, 10 * 60);
        }
        let start = local_midnight_secs(0);
        let end = local_midnight_secs(4);
        let flat = crate::settings::TariffConfig::flat(0.25);
        let w = window(start, end);
        let breakdown = db
            .query_cost_breakdown(&w, 3600, "today_import_kwh", &flat, 0.25, 54.86)
            .unwrap();
        let total = db
            .query_cost_series(&w, 3600, "today_import_kwh", &flat, 0.25, 54.86)
            .unwrap();
        assert_eq!(
            breakdown.len(),
            total.len(),
            "breakdown and total series must share the same buckets"
        );
        for (c, t) in breakdown.iter().zip(total.iter()) {
            assert_eq!(c.t, t.t, "bucket timestamps must line up");
            assert!(
                (c.energy_gbp + c.standing_gbp - t.v).abs() < 1e-9,
                "energy ({}) + standing ({}) must equal total ({}) at t={}",
                c.energy_gbp,
                c.standing_gbp,
                t.v,
                t.t
            );
        }
    }

    #[test]
    fn cost_breakdown_zero_standing_charge_has_zero_standing_component() {
        // With no Standing Charge configured, the standing component must be
        // flat zero and the energy component must equal the whole cost — the
        // case where the History chart keeps the breakdown lines hidden.
        let db = test_db();
        insert_import_day(&db, 0, 12.0, 6 * 60, 10 * 60);
        let start = local_midnight_secs(0);
        let end = local_midnight_secs(1);
        let flat = crate::settings::TariffConfig::flat(0.25);
        let breakdown = db
            .query_cost_breakdown(
                &window(start, end),
                3600,
                "today_import_kwh",
                &flat,
                0.25,
                0.0,
            )
            .unwrap();
        assert!(
            breakdown.iter().all(|c| c.standing_gbp == 0.0),
            "standing component must be zero when no Standing Charge is set"
        );
        // 12 kWh × £0.25 = £3.00, all in the energy component.
        assert!(
            (breakdown_energy_total(&breakdown) - 3.0).abs() < 1e-6,
            "energy component should carry the full £3.00 (got {})",
            breakdown_energy_total(&breakdown)
        );
        assert!(
            breakdown_standing_total(&breakdown).abs() < 1e-9,
            "standing total should be £0.00 (got {})",
            breakdown_standing_total(&breakdown)
        );
    }

    #[test]
    fn cost_breakdown_splits_energy_from_standing_charge() {
        // With a Standing Charge configured, the energy component must be the
        // pure per-kWh cost (independent of the standing charge) and the
        // standing component must be exactly one debit per local day touched.
        let db = test_db();
        for d in 0..3 {
            insert_import_day(&db, d, 10.0, 6 * 60, 10 * 60);
        }
        // 4-day window: 00:00 day-0 → 00:00 day-4 (touches 4 calendar days).
        let start = local_midnight_secs(0);
        let end = local_midnight_secs(4);
        let flat = crate::settings::TariffConfig::flat(0.25);
        let breakdown = db
            .query_cost_breakdown(
                &window(start, end),
                3600,
                "today_import_kwh",
                &flat,
                0.25,
                54.86,
            )
            .unwrap();
        // Energy: 3 days × 10 kWh × £0.25 = £7.50 (NOT inflated by the SC).
        assert!(
            (breakdown_energy_total(&breakdown) - 7.50).abs() < 1e-3,
            "energy component should be the pure per-kWh cost £7.50 (got {})",
            breakdown_energy_total(&breakdown)
        );
        // Standing: 4 days × £0.5486 = £2.1944.
        assert!(
            (breakdown_standing_total(&breakdown) - 4.0 * 0.5486).abs() < 1e-3,
            "standing component should be 4 × £0.5486 (got {})",
            breakdown_standing_total(&breakdown)
        );
    }

    // -----------------------------------------------------------------------
    // Issue #269: daily import cost loses accuracy going back > 1 day.
    //
    // The cost walk's `day_changed` branch fires when a reading falls on a
    // new local calendar day. Previously it credited zero energy for the
    // first reading after midnight, silently dropping the small amount of
    // energy that accumulated across the overnight gap (last reading ~23:00,
    // first reading ~01:00). This compounded across multi-day windows.
    //
    // Fix: when the gap is short (≤ MIDNIGHT_GAP_CREDIT_THRESHOLD_SECS),
    // credit the counter value as energy priced at the reading's tariff
    // slot. Long gaps still get zero credit to avoid mispricing a large
    // unknown chunk at one rate.
    // -----------------------------------------------------------------------

    /// Insert one day of import data with a gap around midnight. The previous
    /// evening has a reading at 22:30 (counter at 0 — just reset, so the
    /// pre-midnight portion is from the prior day's counter which already
    /// reset). Then there's a gap until 01:00 when the app resumes polling.
    /// The counter at 01:00 shows `next_day_initial_kwh` (energy accumulated
    /// from midnight to 01:00 while the app wasn't polling), and ramps up to
    /// `next_day_initial_kwh + daily_kwh` by 23:00.
    fn insert_import_day_with_overnight_gap(
        db: &HistoryDb,
        day_offset: i64,
        daily_kwh: f32,
        next_day_initial_kwh: f32,
    ) {
        let midnight = local_midnight_secs(day_offset);
        // Previous evening reading at 22:30 (the inverter's daily counter
        // has already reset to 0 at this point — it's the new day's counter
        // starting to tick up before the app stopped polling for the night).
        let prev_evening = midnight - 90 * 60; // 22:30 previous day
        db.insert_reading(&make_snapshot_with_kwh(prev_evening, 0.0, 0.0));
        // Gap from 22:30 to 01:00 (2.5h). App resumes at 01:00.
        for step in 2..47i64 {
            let ts = midnight + step * 1800;
            let min_of_day = step * 30;
            let frac = if min_of_day <= 6 * 60 {
                0.0
            } else if min_of_day >= 23 * 60 {
                1.0
            } else {
                (min_of_day - 6 * 60) as f64 / (23 * 60 - 6 * 60) as f64
            };
            let kwh = next_day_initial_kwh as f64 + daily_kwh as f64 * frac;
            db.insert_reading(&make_snapshot_with_kwh(ts, kwh as f32, 0.0));
        }
    }

    #[test]
    fn cost_series_single_day_matches_total_energy() {
        // Baseline: a single day with no gaps — cost should exactly match
        // daily_kwh × rate. This confirms the basic arithmetic is correct
        // for today (offset=0), matching Pete's report that today's cost
        // is accurate.
        let db = test_db();
        insert_import_day(&db, 0, 10.0, 6 * 60, 22 * 60);
        let m = local_midnight_secs(0);
        let flat = crate::settings::TariffConfig::flat(0.25);
        let total = series_total(
            &db.query_cost_series(
                &window(m, local_midnight_secs(1)),
                3600,
                "today_import_kwh",
                &flat,
                0.25,
                0.0,
            )
            .unwrap(),
        );
        // 10 kWh × £0.25 = £2.50
        assert!(
            (total - 2.50).abs() < 1e-6,
            "single day: expected £2.50, got {total}"
        );
    }

    #[test]
    fn cost_series_overnight_gap_credits_short_gap_energy() {
        // Issue #269: A 3-day window where each day has readings up to 23:00,
        // then resumes at 01:00 with the counter already showing ~0.4 kWh
        // accumulated from midnight to 01:00. The gap from 23:00 to 01:00
        // is 2h, well within MIDNIGHT_GAP_CREDIT_THRESHOLD_SECS (4h), so
        // the energy must now be credited.
        let db = test_db();
        let daily_kwh = 10.0_f32;
        let gap_energy = 0.4_f32;
        for d in -2..=0 {
            insert_import_day_with_overnight_gap(&db, d, daily_kwh, gap_energy);
        }
        let start = local_midnight_secs(-2);
        let end = local_midnight_secs(1);
        let flat = crate::settings::TariffConfig::flat(0.25);
        let total = series_total(
            &db.query_cost_series(
                &window(start, end),
                3600,
                "today_import_kwh",
                &flat,
                0.25,
                0.0,
            )
            .unwrap(),
        );
        // The window opens at a local midnight, so the leading overnight gap
        // on the window-open day IS credited too (issue #269), matching the
        // internal-midnight gaps. Total = 3 × 10 × 0.25 + 3 × 0.4 × 0.25 = £7.80.
        let expected = 3.0 * daily_kwh as f64 * 0.25 + 3.0 * gap_energy as f64 * 0.25;
        assert!(
            (total - expected).abs() < 0.01,
            "3-day overnight-gap: expected £{expected:.2} (3 of 3 gap energies credited), got £{total:.4}"
        );
    }

    #[test]
    fn cost_series_7d_window_credits_overnight_gap_energy() {
        // Issue #269: Over a 7-day window the overnight gap energy must be
        // fully credited. Previously each night's gap energy was silently
        // dropped, causing a cumulative undercount of ~£0.88 over 7 days.
        let db = test_db();
        let daily_kwh = 12.0_f32;
        let gap_energy = 0.5_f32;
        for d in -6..=0 {
            insert_import_day_with_overnight_gap(&db, d, daily_kwh, gap_energy);
        }
        let start = local_midnight_secs(-6);
        let end = local_midnight_secs(1);
        let flat = crate::settings::TariffConfig::flat(0.25);
        let total = series_total(
            &db.query_cost_series(
                &window(start, end),
                1800,
                "today_import_kwh",
                &flat,
                0.25,
                0.0,
            )
            .unwrap(),
        );
        // All 7 days' gaps are credited, including the window-open day's
        // leading gap (the window opens at local midnight). Total =
        // 7 × 12 × 0.25 + 7 × 0.5 × 0.25 = £21.875.
        let expected = 7.0 * daily_kwh as f64 * 0.25 + 7.0 * gap_energy as f64 * 0.25;
        assert!(
            (total - expected).abs() < 0.02,
            "7-day window: expected £{expected:.4} (7 of 7 gap energies credited), got £{total:.4}"
        );
    }

    #[test]
    fn cost_series_day_offset_window_accurate_without_gaps() {
        // Control: a single past day (offset=1 = yesterday) with NO gaps should
        // be exactly accurate. This confirms the issue isn't about the offset
        // itself but about the gap handling.
        let db = test_db();
        insert_import_day(&db, -1, 10.0, 6 * 60, 22 * 60);
        insert_import_day(&db, 0, 5.0, 6 * 60, 12 * 60);

        let start = local_midnight_secs(-1);
        let end = local_midnight_secs(0);
        let flat = crate::settings::TariffConfig::flat(0.25);
        let total = series_total(
            &db.query_cost_series(
                &window(start, end),
                3600,
                "today_import_kwh",
                &flat,
                0.25,
                0.0,
            )
            .unwrap(),
        );
        // 10 kWh × £0.25 = £2.50 — exact when there are no gaps.
        assert!(
            (total - 2.50).abs() < 1e-6,
            "past day without gaps should be exact: expected £2.50, got {total}"
        );
    }

    #[test]
    fn cost_series_past_day_with_overnight_gap_credits_energy() {
        // Issue #269: yesterday (offset=1) has an overnight gap at its start
        // (midnight to 01:00). The first reading at 01:00 carries 0.4 kWh
        // already accumulated. After the fix this energy IS credited.
        let db = test_db();
        let m_prev = local_midnight_secs(-2);
        // Day -2: full data ending at 23:00
        for step in 0..47i64 {
            let ts = m_prev + step * 1800;
            let min_of_day = step * 30;
            let frac = if min_of_day <= 6 * 60 {
                0.0
            } else if min_of_day >= 23 * 60 {
                1.0
            } else {
                (min_of_day - 6 * 60) as f64 / (23 * 60 - 6 * 60) as f64
            };
            db.insert_reading(&make_snapshot_with_kwh(ts, (10.0 * frac) as f32, 0.0));
        }
        // Day -1 (yesterday): starts at 01:00 with counter already at 0.4
        let m = local_midnight_secs(-1);
        db.insert_reading(&make_snapshot_with_kwh(m + 3600, 0.4, 0.0));
        for step in 2..47i64 {
            let ts = m + step * 1800;
            let min_of_day = step * 30;
            let frac = if min_of_day <= 6 * 60 {
                0.04
            } else if min_of_day >= 23 * 60 {
                1.0
            } else {
                0.04 + ((min_of_day - 6 * 60) as f64 / (23 * 60 - 6 * 60) as f64) * 0.96
            };
            db.insert_reading(&make_snapshot_with_kwh(ts, (10.4 * frac) as f32, 0.0));
        }
        // Day 0 (today): some data
        insert_import_day(&db, 0, 5.0, 6 * 60, 12 * 60);

        let start = local_midnight_secs(-1);
        let end = local_midnight_secs(0);
        let flat = crate::settings::TariffConfig::flat(0.25);
        let total = series_total(
            &db.query_cost_series(
                &window(start, end),
                3600,
                "today_import_kwh",
                &flat,
                0.25,
                0.0,
            )
            .unwrap(),
        );
        // The counter opens at 0.4 (energy imported from midnight to the 01:00
        // first reading). Issue #269: because this day-only window opens
        // exactly at local midnight, that leading overnight gap is now
        // credited (mirroring what a multi-day window contributes for the same
        // day). So the total is 0.4 (leading) + 0.4→10.4 observed = 10.4 kWh.
        // 10.4 kWh × £0.25 = £2.60.
        assert!(
            (total - 2.60).abs() < 0.01,
            "past day with gap in day-only window: expected £2.60, got £{total:.4}"
        );
    }

    #[test]
    fn cost_series_long_gap_still_drops_energy() {
        // Issue #269 safeguard: a gap longer than
        // MIDNIGHT_GAP_CREDIT_THRESHOLD_SECS must still NOT credit the
        // accumulated energy, since it was produced at unknown tariff slots
        // across a large part of the day. This is the existing behaviour
        // validated by `cost_series_does_not_misprice_energy_accrued_during_a_gap`,
        // restated here with an explicit long-gap scenario.
        let db = test_db();
        let m = local_midnight_secs(0);
        // Last reading before midnight at 22:00, counter at 5.0
        db.insert_reading(&make_snapshot_with_kwh(m - 2 * 3600, 5.0, 0.0));
        // Next reading at 10:00 the next day — a 12h gap (well over 4h threshold).
        // Counter already at 8.0 kWh accumulated at unknown times.
        let m1 = local_midnight_secs(1);
        db.insert_reading(&make_snapshot_with_kwh(m1 + 10 * 3600, 8.0, 0.0));
        db.insert_reading(&make_snapshot_with_kwh(m1 + 11 * 3600, 9.0, 0.0));

        let flat = crate::settings::TariffConfig::flat(0.25);
        let total = series_total(
            &db.query_cost_series(
                &window(m - 3 * 3600, m1 + 12 * 3600),
                3600,
                "today_import_kwh",
                &flat,
                0.25,
                0.0,
            )
            .unwrap(),
        );
        // The 8 kWh at the start of day 1 was accumulated during a 12h gap —
        // must NOT be credited. Only the observed 8→9 = 1 kWh is counted.
        // 1 kWh × £0.25 = £0.25.
        assert!(
            (total - 0.25).abs() < 0.01,
            "long gap (>4h) must still drop energy: expected £0.25, got £{total:.4}"
        );
    }

    #[test]
    fn cost_series_today_window_credits_leading_overnight_gap() {
        // Issue #269 (remaining): the "Today" / single-day window opens exactly
        // at local midnight. If the app wasn't polling overnight, the first
        // reading of the day already holds the energy imported from midnight to
        // that reading — the same short overnight gap the multi-day walk credits
        // at its internal midnights. A day-only window silently dropped it, so
        // "Today" under-counted while 7d/30d totals (whose midnights are
        // internal) were accurate — exactly what Pete reported on #269.
        //
        // Magnitude mirrors Pete's attached CSV: ~£0.84 of overnight import at
        // £0.25/kWh (his data shows roughly a 3.36 kWh jump across the
        // local-midnight boundary on the 13th).
        let db = test_db();
        let daily_kwh = 10.0_f32;
        let leading_kwh = 3.36_f32; // ≈ £0.84 of overnight import at £0.25/kWh
        insert_import_day_with_overnight_gap(&db, 0, daily_kwh, leading_kwh);

        let start = local_midnight_secs(0);
        let end = local_midnight_secs(1);
        let flat = crate::settings::TariffConfig::flat(0.25);
        let total = series_total(
            &db.query_cost_series(
                &window(start, end),
                3600,
                "today_import_kwh",
                &flat,
                0.25,
                0.0,
            )
            .unwrap(),
        );
        // 10 kWh observed during the day + 3.36 kWh leading overnight gap,
        // both priced at £0.25 = £3.34. Previously the leading 3.36 was
        // dropped, so Today showed only £2.50.
        let expected = (daily_kwh as f64 + leading_kwh as f64) * 0.25;
        assert!(
            (total - expected).abs() < 0.01,
            "today window must credit leading overnight gap: expected £{expected:.2}, got £{total:.4}"
        );
    }

    #[test]
    fn cost_series_midday_window_does_not_credit_pre_window_counter() {
        // Issue #269 guard: crediting the leading counter value is only valid
        // when the window opens exactly at local midnight (so the counter holds
        // exactly [midnight, first-reading) energy). A window that opens mid-day
        // must NOT credit the first reading's counter — it holds energy that
        // accumulated before the window opened.
        let db = test_db();
        let m = local_midnight_secs(0);
        // Window opens at 14:00 — NOT a midnight boundary.
        let start = m + 14 * 3600;
        // First reading at 14:05, counter already at 3.0 (accumulated since
        // midnight, i.e. before the window opened). Second at 14:10, counter 4.0.
        db.insert_reading(&make_snapshot_with_kwh(start + 300, 3.0, 0.0));
        db.insert_reading(&make_snapshot_with_kwh(start + 600, 4.0, 0.0));

        let flat = crate::settings::TariffConfig::flat(0.25);
        let total = series_total(
            &db.query_cost_series(
                &window(start, start + 3600),
                300,
                "today_import_kwh",
                &flat,
                0.25,
                0.0,
            )
            .unwrap(),
        );
        // Only the within-window delta 3.0→4.0 = 1.0 kWh is counted. The leading
        // 3.0 kWh must NOT be credited (it predates the window). £0.25 total.
        assert!(
            (total - 0.25).abs() < 1e-6,
            "midday window must not credit pre-window counter: expected £0.25, got £{total:.4}"
        );
    }

    #[test]
    fn cost_series_today_window_long_leading_gap_still_dropped() {
        // Issue #269 safeguard on the leading boundary: a leading overnight
        // gap LONGER than MIDNIGHT_GAP_CREDIT_THRESHOLD_SECS must still NOT
        // credit the energy accumulated before the first reading — it was
        // produced at unknown tariff slots across most of the morning. This is
        // the today-window analogue of `cost_series_long_gap_still_drops_energy`.
        let db = test_db();
        let m = local_midnight_secs(0);
        // App off from midnight to 10:00. First reading at 10:00 with the
        // counter already at 8.0 (overnight + morning import, unknown slots).
        db.insert_reading(&make_snapshot_with_kwh(m + 10 * 3600, 8.0, 0.0));
        db.insert_reading(&make_snapshot_with_kwh(m + 11 * 3600, 9.0, 0.0));

        let flat = crate::settings::TariffConfig::flat(0.25);
        let total = series_total(
            &db.query_cost_series(
                &window(m, m + 24 * 3600),
                3600,
                "today_import_kwh",
                &flat,
                0.25,
                0.0,
            )
            .unwrap(),
        );
        // The 8 kWh before the first reading must NOT be credited (10h gap >
        // 4h). Only the observed 8→9 = 1 kWh is counted. £0.25.
        assert!(
            (total - 0.25).abs() < 0.01,
            "long leading gap (>4h) on today window must still drop energy: expected £0.25, got £{total:.4}"
        );
    }
}
