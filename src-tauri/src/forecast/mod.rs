//! Solar forecast subsystem (issue #283).
//!
//! Phase 0 — the data foundation: fetch hourly solar radiation forecasts,
//! persist the forward window to `history.db::forecast_values` (so
//! predicted-vs-actual accuracy can be tracked once history accumulates),
//! and self-calibrate the site's performance ratio from trailing
//! generation history. No UI or API surface yet.
//!
//! The periodic fetch rides on the weather loop
//! ([`crate::weather::run_weather_loop`]) because it shares the same
//! Open-Meteo endpoint, agent, config and enable gate.

pub mod calibration;
pub mod consumption;
pub mod current_schedule;
pub mod dispatch_load;
pub mod export_floor;
pub mod planner;
pub mod refresh;
pub mod runtime;
pub mod simulate;
pub mod solar;
pub mod temperature;
pub(crate) mod time_windows;

use chrono::{DateTime, Datelike, Local, Timelike};

use crate::forecast::calibration::calibrate_performance_ratio_detailed;
use crate::forecast::consumption::ConsumptionProfile;
use crate::forecast::consumption::{build_consumption_profile_excluding, ConsumptionExclusions};
use crate::forecast::current_schedule::{simulate_current_schedule, CurrentSchedule};
use crate::forecast::dispatch_load::{
    apply_dispatch_hours, believable_energy, believable_kwh, dispatch_overlay, DispatchHour,
    DispatchWindow,
};
use crate::forecast::simulate::{simulate_battery, SimHourInput, SimulationParams};
use crate::forecast::solar::{
    OpenMeteoSolarProvider, SolarForecast, SolarForecastProvider, TEMPERATURE_VARIABLE,
};
use crate::forecast::temperature::{fit_heating, HeatingFit, TemperatureReading};
use crate::history::dispatch_log::LoggedDispatch;
use crate::history::{ForecastValueRow, HistoryDb};
use crate::inverter::model::InverterSnapshot;
use crate::octopus_dispatches::PlanningDispatches;
use crate::settings::Settings;

/// How often the radiation forecast is refreshed. Open-Meteo's European
/// models update hourly, so three hours is plenty for a 72 h planning
/// horizon while staying far inside the free tier's fair-use envelope.
pub const SOLAR_FORECAST_FETCH_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(3 * 60 * 60);

/// How soon a failed fetch is tried again (issue #483), so a forecast isn't
/// left out of date for hours after the internet comes back.
pub const SOLAR_FORECAST_RETRY_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(15 * 60);

/// A forecast is allowed to survive one missed three-hour refresh, but an
/// older projection must not be used to recommend a battery-control action.
pub const SOLAR_FORECAST_MAX_AGE_SECS: i64 = 6 * 60 * 60;

/// How far back the consumption profile fit reads counter samples for.
const CONSUMPTION_WINDOW_DAYS: i64 = 28;

/// Model-uncertainty band around the solar prediction while measured
/// forecast-error quantiles don't exist yet (Phase 4 replaces this with
/// real error statistics from `forecast_values`).
const SOLAR_BAND_FACTOR: f64 = 0.2;

/// Performance ratio used while calibration hasn't accumulated enough
/// days — the payload reports the `calibrating` status alongside so the
/// UI can label these numbers preliminary.
const FALLBACK_PERFORMANCE_RATIO: f64 = 0.75;

/// `meta` keys persisted by [`store_and_calibrate`].
pub const META_FORECAST_PR: &str = "forecast_pr";
pub const META_FORECAST_PR_DAYS: &str = "forecast_pr_days";
pub const META_FORECAST_CALIBRATED_AT: &str = "forecast_calibrated_at";

// ---------------------------------------------------------------------------
// GET /api/forecast payload
// ---------------------------------------------------------------------------

/// One forward solar-prediction hour (kWh plus the model band).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ForecastSolarHour {
    pub timestamp: i64,
    pub kwh: f64,
    pub band_low: f64,
    pub band_high: f64,
}

/// One hour-of-day consumption statistic.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ForecastConsumptionHour {
    pub hour: u8,
    pub kwh: f64,
    pub p25: f64,
    pub p75: f64,
}

/// One forward hour's predicted house load, after the temperature
/// correction (issue #528). This is the series the Planner, the export floor
/// and the battery runtime simulate from, so they can never disagree with
/// the Forecast page about a day's weather.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ForecastConsumptionPoint {
    pub timestamp: i64,
    pub kwh: f64,
    pub p25: f64,
    pub p75: f64,
    /// The hour's outdoor temperature forecast, °C, when the provider
    /// supplied one.
    pub temperature_c: Option<f64>,
}

/// The fitted heating response behind [`ForecastConsumptionPoint`], shown on
/// the Forecast page so an opt-in correction is never invisible.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct ForecastTemperatureFit {
    pub base_temp_c: f64,
    /// Fitted response, kWh per °C-day.
    pub kwh_per_c_day: f64,
    /// Distinct days with paired consumption and temperature.
    pub days: u32,
    /// Coldest-to-warmest daily mean temperature across them, °C.
    pub temperature_spread_c: f64,
}

fn consumption_series(
    profile: &crate::forecast::consumption::ConsumptionProfile,
    is_weekend: bool,
) -> Vec<ForecastConsumptionHour> {
    (0..24u8)
        .map(|hour| {
            let band = profile.band_for_day_type(hour, is_weekend);
            ForecastConsumptionHour {
                hour,
                kwh: band.median,
                p25: band.p25,
                p75: band.p75,
            }
        })
        .collect()
}

/// Battery projection over the forward window.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ForecastBattery {
    pub capacity_kwh: f64,
    pub start_soc_pct: f64,
    pub reserve_soc_pct: f64,
    /// `reserve_soc_pct` is the Battery Cutoff, on firmware that ignores
    /// Minimum SOC (issue #541), so the page names it that.
    pub reserve_is_battery_cutoff: bool,
    /// SOC at the end of each forward hour.
    pub hours: Vec<(i64, f64)>,
    pub end_soc_pct: f64,
    /// SOC projection with the inverter's CURRENTLY enabled schedule
    /// applied (issue #297) — charge slots driving towards their target
    /// at the configured rate, discharge slots draining to their floor.
    /// `None` when no slot would run (the line would merely duplicate
    /// the Eco projection above).
    pub with_current_schedule: Option<Vec<(i64, f64)>>,
}

/// The complete `GET /api/forecast` data block. `status` carries
/// human-resolvable degradation codes (empty = fully calibrated):
/// `weather_disabled`, `no_coordinates`, `no_forecast_data`,
/// `forecast_stale`, `forecast_data_future`, `solar_assumed_zero` (the solar
/// hours are a day without sun, issue #483), `calibrating`,
/// `insufficient_consumption_history`, `temperature_correction_unavailable`,
/// `temperature_correction_no_spread`, `temperature_correction_no_response`,
/// `temperature_forecast_missing` (issue #528), `no_snapshot`,
/// `no_battery_capacity`.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ForecastPayload {
    pub generated_at: i64,
    /// Fetch time of the newest stored solar forecast sample.
    pub forecast_fetched_at: Option<i64>,
    /// Signed age of the newest forecast fetch relative to `generated_at`;
    /// negative values indicate a clock-skewed future timestamp.
    pub forecast_age_seconds: Option<i64>,
    pub status: Vec<String>,
    pub performance_ratio: Option<f64>,
    pub performance_ratio_days: Option<u32>,
    /// Forward solar hours from now, ascending.
    pub solar: Vec<ForecastSolarHour>,
    pub solar_today_remaining_kwh: f64,
    pub solar_tomorrow_kwh: f64,
    /// The weekday hour-of-day statistics (median + p25/p75), using the
    /// all-days nearest-neighbour fallback when weekday history is missing.
    pub consumption_weekday: Vec<ForecastConsumptionHour>,
    /// The weekend hour-of-day statistics (median + p25/p75), using the
    /// all-days nearest-neighbour fallback when weekend history is missing.
    pub consumption_weekend: Vec<ForecastConsumptionHour>,
    pub consumption_days_observed: u32,
    pub consumption_sufficient: bool,
    /// Predicted house load for each forward solar hour, median plus the
    /// p25/p75 band, after the temperature correction when it is on (issue
    /// #528). Same timestamps as `solar`. Empty when there is no forward
    /// axis (weather off); consumers then fall back to the typical-day
    /// profiles.
    pub consumption_hours: Vec<ForecastConsumptionPoint>,
    /// The fitted heating response, when the correction is on and fitted.
    pub temperature_fit: Option<ForecastTemperatureFit>,
    pub consumption_tomorrow_kwh: f64,
    /// EV charging left out of the profile's window (issue #400), kWh:
    /// from the charger's recorded power, and above the load threshold.
    pub consumption_excluded_ev_kwh: f64,
    pub consumption_excluded_above_kwh: f64,
    /// Car charging the Octopus dispatch log took out (issue #406), kWh.
    pub consumption_excluded_dispatch_kwh: f64,
    pub battery: Option<ForecastBattery>,
    pub import_tomorrow_kwh: f64,
    pub export_tomorrow_kwh: f64,
    /// Planned car charging (issue #406): the forecast hours with a car or
    /// a dispatch hold, ascending. The plan re-simulates from these.
    pub ev_dispatch_hours: Vec<DispatchHour>,
    /// The car's planned energy tomorrow, kWh.
    pub ev_dispatch_tomorrow_kwh: f64,
    /// When the dispatch list behind `ev_dispatch_hours` was read.
    pub dispatches_checked_at: Option<i64>,
    /// The profile may still hold part of the car (only the threshold trims
    /// it), so each hour adds just the car energy above its own load.
    pub ev_dispatch_net_of_profile: bool,
    /// The planned car charges in the forecast horizon, by start.
    pub ev_dispatch_windows: Vec<DispatchWindow>,
}

/// Everything [`build_forecast_payload`] needs, so the assembly is a pure
/// function of local state (testable without network or live poll loop).
pub struct ForecastInputs<'a> {
    pub db: Option<&'a HistoryDb>,
    pub settings: &'a Settings,
    pub snapshot: Option<&'a InverterSnapshot>,
    pub weather_enabled: bool,
    pub weather_coords: Option<(f64, f64)>,
    pub now: DateTime<Local>,
    /// The account's planned car charging, when the dispatch hold is on
    /// (no dispatches otherwise).
    pub dispatches: &'a PlanningDispatches,
    /// Start the hourly series at the current hour rather than the next
    /// one, for a plan of a cheap window already under way (issue #404):
    /// without it the minutes to the next hour aren't in the plan at all.
    /// Only the replan asks for it, near the top of an hour.
    pub include_current_hour: bool,
    /// HEM's Timed Export slots while its schedule is on (empty otherwise),
    /// for the "with current schedule" projection: outside the windows the
    /// inverter's own slots are cleared, so the snapshot doesn't show them.
    pub timed_export_slots: &'a [crate::inverter::model::ScheduleSlot],
}

fn current_local_hour_start_ts(now: DateTime<Local>) -> i64 {
    (now - chrono::Duration::minutes(i64::from(now.minute()))
        - chrono::Duration::seconds(i64::from(now.second()))
        - chrono::Duration::nanoseconds(i64::from(now.nanosecond())))
    .timestamp()
}

/// Assemble the forecast payload from local state: stored forward
/// radiation, calibrated PR, fitted consumption profile, current snapshot
/// and settings. Every degradation path yields partial data plus a
/// status code — never zeros pretending to be a prediction.
pub fn build_forecast_payload(inputs: &ForecastInputs) -> ForecastPayload {
    let now = inputs.now;
    let now_ts = now.timestamp();
    // The same 72 h the forecast covers, solar data or not.
    let horizon_end = now_ts + 72 * 3600;
    let today = now.date_naive();
    let tomorrow = today
        .checked_add_signed(chrono::Duration::days(1))
        .unwrap_or(today);
    let mut status: Vec<String> = Vec::new();

    // --- gating ----------------------------------------------------------
    if !inputs.weather_enabled {
        status.push("weather_disabled".to_string());
    } else if inputs.weather_coords.is_none() {
        status.push("no_coordinates".to_string());
    }

    // --- performance ratio ----------------------------------------------
    let pr_stored = inputs
        .db
        .and_then(|db| db.get_meta_value(META_FORECAST_PR))
        .and_then(|v| v.parse::<f64>().ok());
    let pr_days = inputs
        .db
        .and_then(|db| db.get_meta_value(META_FORECAST_PR_DAYS))
        .and_then(|v| v.parse::<u32>().ok());
    if pr_stored.is_none() {
        status.push("calibrating".to_string());
    }
    let pr = pr_stored.unwrap_or(FALLBACK_PERFORMANCE_RATIO);

    // --- forward solar ---------------------------------------------------
    let kwp = effective_solar_kwp(inputs.settings);
    let mut solar: Vec<ForecastSolarHour> = Vec::new();
    let mut solar_today_remaining_kwh = 0.0;
    let mut solar_tomorrow_kwh = 0.0;
    // Forecast samples are hourly interval starts. Include the current
    // interval in the remaining-energy total so it can be prorated, while
    // keeping `solar` itself strictly forward-looking.
    let forecast_start_ts = current_local_hour_start_ts(now);
    let forecast_fetched_at = inputs.db.and_then(|db| {
        db.latest_forecast_fetched_at(
            "shortwave_radiation",
            crate::forecast::solar::OpenMeteoSolarProvider::SOURCE,
            forecast_start_ts,
            now_ts + 72 * 3600,
        )
        .ok()
        .flatten()
    });
    let forecast_age_seconds = forecast_fetched_at.map(|fetched_at| now_ts - fetched_at);
    if let Some(db) = inputs.db {
        let series = db
            .query_forecast_series(
                "shortwave_radiation",
                crate::forecast::solar::OpenMeteoSolarProvider::SOURCE,
                forecast_start_ts,
                now_ts + 72 * 3600,
            )
            .unwrap_or_default();
        for p in series {
            let Some(utc) = chrono::DateTime::from_timestamp(p.timestamp, 0) else {
                continue;
            };
            let local = utc.with_timezone(&chrono::Local);
            let kwh = p.value / 1000.0 * kwp * pr;
            let remaining_fraction = if p.timestamp < now_ts {
                p.timestamp
                    .saturating_add(3600)
                    .saturating_sub(now_ts)
                    .clamp(0, 3600) as f64
                    / 3600.0
            } else {
                1.0
            };
            match local.date_naive() {
                d if d == today => solar_today_remaining_kwh += kwh * remaining_fraction,
                d if d == tomorrow => solar_tomorrow_kwh += kwh,
                _ => {}
            }
            let series_start = if inputs.include_current_hour {
                forecast_start_ts
            } else {
                now_ts
            };
            if p.timestamp >= series_start {
                solar.push(ForecastSolarHour {
                    timestamp: p.timestamp,
                    kwh,
                    band_low: kwh * (1.0 - SOLAR_BAND_FACTOR),
                    band_high: kwh * (1.0 + SOLAR_BAND_FACTOR),
                });
            }
        }
    }
    let run_out = solar.is_empty();
    if run_out {
        status.push("no_forecast_data".to_string());
    }
    let stale = matches!(forecast_age_seconds, Some(age) if age > SOLAR_FORECAST_MAX_AGE_SECS);
    match forecast_age_seconds {
        Some(age) if age < 0 => status.push("forecast_data_future".to_string()),
        _ if stale => status.push("forecast_stale".to_string()),
        _ => {}
    }
    // While weather is on, a forecast too old to act on, or none left, counts
    // as a day without sun (issue #483): the Planner keeps planning every
    // cheap window and never comes up short for sun that may not come.
    // Exports stand down on it (`server::api::compute_charge_plan_inner`). A
    // future fetch time is a clock problem and keeps refusing. With weather
    // off or no location nothing is fetched, so nothing changes: a stale
    // forecast refuses to plan and an empty one has no hours.
    let weather_on = inputs.weather_enabled && inputs.weather_coords.is_some();
    if weather_on && (stale || run_out) {
        let first_ts = if inputs.include_current_hour || forecast_start_ts >= now_ts {
            forecast_start_ts
        } else {
            forecast_start_ts + 3600
        };
        let end_ts = now_ts + 72 * 3600;
        solar = (0..)
            .map(|hour| first_ts + hour * 3600)
            .take_while(|ts| *ts < end_ts)
            .map(|timestamp| ForecastSolarHour {
                timestamp,
                kwh: 0.0,
                band_low: 0.0,
                band_high: 0.0,
            })
            .collect();
        solar_today_remaining_kwh = 0.0;
        solar_tomorrow_kwh = 0.0;
        status.push("solar_assumed_zero".to_string());
    }

    // --- consumption profile ----------------------------------------------
    let since_ts = now_ts - CONSUMPTION_WINDOW_DAYS * 86_400;
    let rows = inputs
        .db
        .map(|db| {
            db.consumption_counter_rows_since(since_ts)
                .unwrap_or_default()
        })
        .unwrap_or_default();
    // EV charging is left out (issue #400): the charger's recorded power
    // where HEM has it, else the car-charging threshold's estimate (issue
    // #454), else the Octopus dispatches that ran (issue #406).
    let ev_minutes = inputs
        .db
        .map(|db| db.evc_power_minutes_since(since_ts).unwrap_or_default())
        .unwrap_or_default();
    // The user's car-charging threshold (issue #454) takes out the estimated
    // car in the minutes the charger did not record: the same rule, and the
    // same minutes, History and the reports use.
    let block_minutes = inputs
        .db
        .zip(crate::history::car_charging::CarChargingConfig::from_settings(inputs.settings))
        .map(|(db, cfg)| db.car_block_minutes_or_warn(&cfg, since_ts))
        .unwrap_or_default();
    let logged_dispatches = inputs
        .db
        .map(|db| {
            db.logged_dispatches_since(since_ts, crate::octopus_dispatches::LOG_SEEN_GAP_SECS)
                .unwrap_or_default()
        })
        .unwrap_or_default();
    let profile = build_consumption_profile_excluding(
        &rows,
        &ConsumptionExclusions {
            ev_minutes: &ev_minutes,
            block_minutes: &block_minutes,
            dispatches: &logged_dispatches,
        },
    );
    let dispatch_log_since = inputs.db.and_then(|db| db.dispatch_log_since());
    if !profile.sufficient() {
        status.push("insufficient_consumption_history".to_string());
    }

    // --- temperature correction (issue #528) -------------------------------
    let mut heating: Option<HeatingFit> = None;
    let mut forecast_temperatures: std::collections::HashMap<i64, f64> = Default::default();
    if inputs.settings.forecast_temperature_correction && weather_on {
        let readings: Vec<TemperatureReading> = inputs
            .db
            .map(|db| db.weather_observations_since(since_ts).unwrap_or_default())
            .unwrap_or_default()
            .into_iter()
            .map(|point| TemperatureReading {
                timestamp: point.timestamp,
                temperature_c: point.value,
            })
            .collect();
        match fit_heating(
            &profile.hour_samples,
            &readings,
            &profile,
            inputs.settings.forecast_heating_base_temp_c,
        ) {
            Ok(fit) => {
                // Start at the series' own first hour, not `now`: with
                // `include_current_hour` the current hour is in `solar`
                // before `now`, and it must keep its temperature too.
                let temperature_start = solar.first().map_or(now_ts, |hour| hour.timestamp);
                let series = inputs
                    .db
                    .map(|db| {
                        db.query_forecast_series(
                            TEMPERATURE_VARIABLE,
                            OpenMeteoSolarProvider::SOURCE,
                            temperature_start,
                            horizon_end,
                        )
                        .unwrap_or_default()
                    })
                    .unwrap_or_default();
                for point in series {
                    forecast_temperatures.insert(point.timestamp, point.value);
                }
                if forecast_temperatures.is_empty() {
                    status.push("temperature_forecast_missing".to_string());
                }
                heating = Some(fit);
            }
            // The correction is opt-in, so a window it can't learn from is
            // said plainly rather than silently ignored.
            Err(failure) => status.push(failure.status_code().to_string()),
        }
    }
    let temperature_fit = heating.as_ref().map(|fit| ForecastTemperatureFit {
        base_temp_c: fit.base_temp_c,
        kwh_per_c_day: fit.kwh_per_c_day(),
        days: fit.days,
        temperature_spread_c: fit.spread_c,
    });
    // The forward load series every consumer simulates from. Built whenever
    // there is a forward axis, corrected or not, so the Planner, the export
    // floor and the runtime read one number for a given hour.
    let consumption_hours: Vec<ForecastConsumptionPoint> = solar
        .iter()
        .map(|s| {
            let (hour, is_weekend) = chrono::DateTime::from_timestamp(s.timestamp, 0)
                .map(|dt| {
                    let local = dt.with_timezone(&chrono::Local);
                    (
                        local.hour() as u8,
                        local.weekday().number_from_monday() >= 6,
                    )
                })
                .unwrap_or((0, false));
            let band = profile.band_for_day_type(hour, is_weekend);
            let temperature_c = forecast_temperatures.get(&s.timestamp).copied();
            let delta = match (&heating, temperature_c) {
                (Some(fit), Some(temp)) => fit.delta_kwh(hour, temp, is_weekend),
                _ => 0.0,
            };
            ForecastConsumptionPoint {
                timestamp: s.timestamp,
                kwh: (band.median + delta).max(0.0),
                p25: (band.p25 + delta).max(0.0),
                p75: (band.p75 + delta).max(0.0),
                temperature_c,
            }
        })
        .collect();

    // --- planned car charging (issue #406) --------------------------------
    // The car's load goes in only as far as the profile is free of it, so
    // it is never counted twice; the hold goes in regardless.
    let car = car_in_profile(
        inputs.settings,
        &profile,
        dispatch_log_since,
        &logged_dispatches,
    );
    let planning = inputs.dispatches;
    if planning.stale {
        status.push("dispatches_stale".to_string());
    }
    let hour_starts: Vec<i64> = solar.iter().map(|hour| hour.timestamp).collect();
    let mut overlay = dispatch_overlay(&hour_starts, &planning.dispatches, |_| {
        car != CarInProfile::Unknown
    });
    if !planning.hold_applies {
        // The poll loop won't hold the battery (a calibration run), so a
        // smart charge runs from it like a boost.
        for hour in &mut overlay.hours {
            hour.held_fraction = 0.0;
        }
    }
    // The top-up during a held dispatch (issue #434).
    if let Some(target) = planning.charge_to_soc.filter(|_| planning.hold_applies) {
        for hour in overlay
            .hours
            .iter_mut()
            .filter(|hour| hour.held_fraction > 0.0)
        {
            hour.charge_to_soc = Some(target);
        }
    }
    let ev_dispatch_net_of_profile = car == CarInProfile::Trimmed;
    if overlay.energy_unknown {
        status.push("dispatch_energy_unknown".to_string());
    }
    if overlay.load_not_added {
        status.push("dispatch_load_not_added".to_string());
    }
    let ev_dispatch_hours: Vec<DispatchHour> = overlay
        .hours
        .into_iter()
        .filter(|hour| hour.ev_kwh > 0.0 || hour.held_fraction > 0.0)
        .collect();
    let ev_dispatch_tomorrow_kwh: f64 = ev_dispatch_hours
        .iter()
        .filter(|hour| {
            chrono::DateTime::from_timestamp(hour.timestamp, 0)
                .is_some_and(|dt| dt.with_timezone(&chrono::Local).date_naive() == tomorrow)
        })
        .map(|hour| hour.ev_kwh)
        .sum();
    let dispatches_checked_at = planning.checked_at.map(|at| at.timestamp());
    let mut ev_dispatch_windows: Vec<DispatchWindow> = planning
        .dispatches
        .iter()
        .filter(|d| {
            let (start, end) = (d.start.timestamp(), d.end.timestamp());
            end > now_ts && end > start && start < horizon_end
        })
        .map(|d| DispatchWindow {
            start: d.start.timestamp(),
            end: d.end.timestamp(),
            held: d.is_smart() && planning.hold_applies,
            smart: d.is_smart(),
            kwh: believable_energy(d),
        })
        .collect();
    ev_dispatch_windows.sort_by_key(|w| (w.start, w.end));

    let consumption_weekday = consumption_series(&profile, false);
    let consumption_weekend = consumption_series(&profile, true);
    let tomorrow_is_weekend = tomorrow.weekday().number_from_monday() >= 6;
    let is_tomorrow = |timestamp: i64| {
        chrono::DateTime::from_timestamp(timestamp, 0)
            .is_some_and(|dt| dt.with_timezone(&chrono::Local).date_naive() == tomorrow)
    };
    // Start from the typical day and add the temperature deviation for each
    // of tomorrow's hours the forecast actually covers, so a cold snap is
    // reflected in the figure the plan's rationale quotes. Summing the
    // forward series alone would quietly under-count a day whose solar rows
    // had gaps: the parser drops an hour with null radiation whole, and with
    // it that hour's temperature (issue #528).
    let typical_tomorrow_kwh: f64 = if tomorrow_is_weekend {
        consumption_weekend.iter().map(|c| c.kwh).sum()
    } else {
        consumption_weekday.iter().map(|c| c.kwh).sum()
    };
    let tomorrow_correction_kwh: f64 = consumption_hours
        .iter()
        .filter(|point| is_tomorrow(point.timestamp))
        .map(|point| {
            let hour = chrono::DateTime::from_timestamp(point.timestamp, 0)
                .map(|dt| dt.with_timezone(&chrono::Local).hour() as u8)
                .unwrap_or(0);
            point.kwh - profile.band_for_day_type(hour, tomorrow_is_weekend).median
        })
        .sum();
    let consumption_tomorrow_kwh = typical_tomorrow_kwh + tomorrow_correction_kwh;

    // --- battery projection -----------------------------------------------
    let mut battery = None;
    let mut import_tomorrow_kwh = 0.0;
    let mut export_tomorrow_kwh = 0.0;
    match inputs.snapshot {
        None => status.push("no_snapshot".to_string()),
        Some(snap) => {
            let (charge_kw, discharge_kw) = battery_rate_limits_kw(snap);
            if !snap.battery_capacity_kwh.is_finite()
                || !inputs.settings.forecast_charge_efficiency.is_finite()
                || !inputs.settings.forecast_discharge_efficiency.is_finite()
            {
                status.push("invalid_battery_configuration".to_string());
            } else if snap.battery_capacity_kwh <= 0.0 || charge_kw <= 0.0 || discharge_kw <= 0.0 {
                status.push("no_battery_capacity".to_string());
            } else {
                let mut sim_hours: Vec<SimHourInput> = solar
                    .iter()
                    .enumerate()
                    .map(|(index, s)| SimHourInput {
                        timestamp: s.timestamp,
                        solar_kwh: s.kwh,
                        consumption_kwh: consumption_hours
                            .get(index)
                            .map(|point| point.kwh)
                            .unwrap_or(0.0),
                        ..Default::default()
                    })
                    .collect();
                apply_dispatch_hours(
                    &mut sim_hours,
                    &ev_dispatch_hours,
                    ev_dispatch_net_of_profile,
                );
                let params = SimulationParams {
                    capacity_kwh: snap.battery_capacity_kwh as f64,
                    start_soc_pct: snap.soc as f64,
                    reserve_soc_pct: simulate::modelled_reserve(f64::from(
                        snap.effective_reserve_soc(),
                    )),
                    max_charge_kw: charge_kw,
                    max_discharge_kw: discharge_kw,
                    charge_efficiency: inputs.settings.forecast_charge_efficiency,
                    discharge_efficiency: inputs.settings.forecast_discharge_efficiency,
                };
                let sim = simulate_battery(&sim_hours, &params);
                for h in &sim.hours {
                    let is_tomorrow = chrono::DateTime::from_timestamp(h.timestamp, 0)
                        .map(|dt| dt.with_timezone(&chrono::Local).date_naive() == tomorrow)
                        .unwrap_or(false);
                    if is_tomorrow {
                        import_tomorrow_kwh += h.import_kwh;
                        export_tomorrow_kwh += h.export_kwh;
                    }
                }
                let end_soc_pct = sim
                    .hours
                    .last()
                    .map(|h| h.soc_pct)
                    .unwrap_or(snap.soc as f64);
                let mut schedule = CurrentSchedule::from_snapshot(snap, charge_kw, discharge_kw);
                schedule.add_timed_export(inputs.timed_export_slots, discharge_kw);
                schedule.stop_exports_where_hem_ends_them(snap);
                let with_current_schedule = if schedule.is_empty() {
                    None
                } else {
                    Some(simulate_current_schedule(&sim_hours, &params, &schedule))
                };
                battery = Some(ForecastBattery {
                    capacity_kwh: params.capacity_kwh,
                    start_soc_pct: params.start_soc_pct,
                    // The inverter's own reserve; the projection floors a
                    // point above it (issue #479). The cutoff on firmware
                    // that ignores Minimum SOC (#541).
                    reserve_soc_pct: f64::from(snap.effective_reserve_soc()),
                    reserve_is_battery_cutoff: snap.reserve_is_battery_cutoff(),
                    hours: sim.hours.iter().map(|h| (h.timestamp, h.soc_pct)).collect(),
                    end_soc_pct,
                    with_current_schedule,
                });
            }
        }
    }

    ForecastPayload {
        generated_at: now_ts,
        forecast_fetched_at,
        forecast_age_seconds,
        status,
        performance_ratio: pr_stored,
        performance_ratio_days: pr_days,
        solar,
        solar_today_remaining_kwh,
        solar_tomorrow_kwh,
        consumption_weekday,
        consumption_weekend,
        consumption_days_observed: profile.days_observed,
        consumption_sufficient: profile.sufficient(),
        consumption_hours,
        temperature_fit,
        consumption_tomorrow_kwh,
        consumption_excluded_ev_kwh: profile.excluded_ev_kwh,
        consumption_excluded_above_kwh: profile.excluded_above_kwh,
        consumption_excluded_dispatch_kwh: profile.excluded_dispatch_kwh,
        battery,
        import_tomorrow_kwh,
        export_tomorrow_kwh,
        ev_dispatch_hours,
        ev_dispatch_tomorrow_kwh,
        dispatches_checked_at,
        ev_dispatch_net_of_profile,
        ev_dispatch_windows,
    }
}

/// How much of the car the consumption profile still holds (issue #406),
/// which decides how planned car charging is added.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CarInProfile {
    /// The GivEnergy charger recorded (nearly) all of the history, or the
    /// dispatch log covers all of it, so the car was taken out: add its
    /// planned energy in full.
    Removed,
    /// Only the car-charging threshold's estimate trims it. A taper under the
    /// threshold, or a slow start, stays in the profile: add just the car
    /// energy above each hour's own load.
    Trimmed,
    /// Nothing takes it out: add none of it.
    Unknown,
}

/// The share of the history the charger must have recorded for the car to
/// count as taken out. The profile is a median, so a missed day or two
/// can't bring the car back into it.
const CHARGER_COVERAGE_FOR_CAR_FREE: f64 = 0.95;

/// `dispatch_log_since` is when the dispatch log started without a break:
/// once that's no later than the history's start, and every dispatch
/// `logged` in the history had an energy figure to take out, the car is out.
fn car_in_profile(
    settings: &Settings,
    profile: &ConsumptionProfile,
    dispatch_log_since: Option<i64>,
    logged: &[LoggedDispatch],
) -> CarInProfile {
    // The same test the profile uses to take the car out, so the two cannot
    // disagree about a threshold the estimate ignores.
    let threshold =
        crate::history::car_charging::CarChargingConfig::from_settings(settings).is_some();
    let logged_throughout = match (dispatch_log_since, profile.history_start) {
        (Some(since), Some(start)) => {
            since <= start
                && logged
                    .iter()
                    .filter(|d| d.end > start)
                    // Nothing added leaves nothing in the history either.
                    .all(|d| {
                        d.energy_kwh == Some(0.0)
                            || believable_kwh(d.start, d.end, d.energy_kwh).is_some()
                    })
        }
        _ => false,
    };
    if profile.charger_covered_fraction >= CHARGER_COVERAGE_FOR_CAR_FREE || logged_throughout {
        CarInProfile::Removed
    } else if threshold {
        CarInProfile::Trimmed
    } else {
        CarInProfile::Unknown
    }
}

/// Battery AC rate limits in kW derived from snapshot registers, using
/// the same conversion the Control page applies (`inverter::power_limit`):
/// direct-limit families store 1–100% of the inverter's maximum, DC hybrids
/// store 0–50 as a percentage of battery capacity.
/// Returns (0, 0) when the max battery power is unknown.
pub(crate) fn battery_rate_limits_kw(snapshot: &InverterSnapshot) -> (f64, f64) {
    if snapshot.max_battery_power_w == 0 {
        return (0.0, 0.0);
    }
    // The raw register means different things per family: direct banks hold a
    // percentage of the inverter's maximum, while the DC-hybrid HR 111/112 holds
    // a percentage of battery capacity (GivTCP read.py), so the power it allows
    // depends on the pack size. See `inverter::power_limit`.
    let scale = crate::inverter::power_limit::PowerLimitScale::from_snapshot(snapshot);
    // A 0 rate register means "unset/unknown", not "disabled" — the AC
    // config / limit blocks are optional and read zero right after connect
    // (and on simulators). Fall back to the hardware maximum so the
    // projection still runs; a genuine user-configured 0 is rare and the
    // forecast is an estimate capped at the physical limit either way.
    let limit_kw = |raw: u8| {
        if raw == 0 {
            return snapshot.max_battery_power_w as f64 / 1000.0;
        }
        scale.raw_to_watts(u16::from(raw)) / 1000.0
    };
    (
        limit_kw(snapshot.charge_rate),
        limit_kw(snapshot.discharge_rate),
    )
}

/// How far back the calibration reads actual generation for. One day
/// beyond the 14 modelled past days so a fetch early in the local day
/// still sees a full trailing window.
const CALIBRATION_LOOKBACK_DAYS: i64 = 15;

/// Split a fetched forecast at `now`: persist the forward window to
/// `forecast_values` (one row per variable per hour — optional fields are
/// stored only when the provider supplied them) and calibrate the
/// performance ratio from the past window against actual generation.
///
/// Returns the calibrated PR, or `None` when there isn't enough usable
/// history yet. Synchronous and DB-only so the whole behaviour —
/// future/past split, variable persistence, calibration hand-off — is
/// testable without network access.
pub fn store_and_calibrate(
    db: &HistoryDb,
    rated_kw: f64,
    source: &str,
    now: DateTime<Local>,
    forecast: &SolarForecast,
) -> Result<Option<f64>, String> {
    let now_ts = now.timestamp();
    let mut rows: Vec<ForecastValueRow> = Vec::new();
    let mut past: Vec<crate::forecast::solar::SolarForecastSample> = Vec::new();

    for s in &forecast.samples {
        if s.timestamp >= now_ts {
            rows.push(ForecastValueRow {
                timestamp: s.timestamp,
                variable: "shortwave_radiation".to_string(),
                value: s.shortwave_radiation as f64,
                source: source.to_string(),
                fetched_at: now_ts,
            });
            if let Some(v) = s.direct_radiation {
                rows.push(ForecastValueRow {
                    timestamp: s.timestamp,
                    variable: "direct_radiation".to_string(),
                    value: v as f64,
                    source: source.to_string(),
                    fetched_at: now_ts,
                });
            }
            if let Some(v) = s.cloud_cover {
                rows.push(ForecastValueRow {
                    timestamp: s.timestamp,
                    variable: "cloud_cover".to_string(),
                    value: v as f64,
                    source: source.to_string(),
                    fetched_at: now_ts,
                });
            }
            if let Some(v) = s.temperature_c {
                rows.push(ForecastValueRow {
                    timestamp: s.timestamp,
                    variable: TEMPERATURE_VARIABLE.to_string(),
                    value: v as f64,
                    source: source.to_string(),
                    fetched_at: now_ts,
                });
            }
        } else {
            past.push(s.clone());
        }
    }

    // No hours ahead, or none saved, leaves the stored forecast as old as it
    // was, so the fetch counts as failed and is tried again soon (issue #483).
    // Calibration below runs either way, as it always has.
    let stored = if rows.is_empty() {
        Err("the forecast had no hours ahead".to_string())
    } else {
        db.insert_forecast_values(&rows)
            .map(|_| ())
            .map_err(|e| format!("could not store the solar forecast: {e}"))
    };

    let since = now_ts - CALIBRATION_LOOKBACK_DAYS * 86_400;
    let totals = db.daily_solar_totals_since(since).unwrap_or_default();
    let fit = calibrate_performance_ratio_detailed(&past, &totals, rated_kw, now.date_naive());
    // Persist the calibration so `GET /api/forecast` can serve the PR
    // without recalibrating. Written only on success — a failed attempt
    // keeps the previous fit (and its day count / timestamp) until the
    // next successful one supersedes it.
    if let Some(pr) = fit.pr {
        if let Err(e) = db.set_meta_value(META_FORECAST_PR, &format!("{pr:.4}")) {
            tracing::warn!("Failed to persist forecast PR: {e}");
        }
        let _ = db.set_meta_value(META_FORECAST_PR_DAYS, &fit.usable_days.to_string());
        let _ = db.set_meta_value(META_FORECAST_CALIBRATED_AT, &now_ts.to_string());
    }
    stored.map(|()| fit.pr)
}

/// Total rated kWp used by the radiation→power model. Mirrors the
/// frontend convention (`solarArrays.ts::solarOverallPercent`): when
/// CT-meter solar arrays are configured, their measured generation is
/// what `today_solar_kwh` reports, so their capacity is the denominator;
/// otherwise the hybrid's DC strings (pv1 + pv2) are. Arrays with zero
/// rated capacity are ignored — they carry no measurement.
pub(crate) fn effective_solar_kwp(settings: &crate::settings::Settings) -> f64 {
    let meter_total: f64 = settings
        .solar_arrays
        .iter()
        .map(|a| a.rated_kw)
        .filter(|kw| *kw > 0.0)
        .sum();
    if meter_total > 0.0 {
        meter_total
    } else {
        settings.pv1_rated_kw + settings.pv2_rated_kw
    }
}

/// One solar forecast fetch-and-store cycle, invoked by the weather loop
/// every [`SOLAR_FORECAST_FETCH_INTERVAL`]. Gated on the same weather
/// enable flag and coordinates; failures log a warning, and the loop tries
/// again after [`SOLAR_FORECAST_RETRY_INTERVAL`].
pub async fn run_solar_forecast_fetch(
    state: std::sync::Arc<crate::inverter::poll::AppState>,
) -> SolarFetch {
    run_solar_forecast_fetch_at(state, Local::now()).await
}

/// How one solar forecast fetch cycle went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SolarFetch {
    /// Fetched and stored.
    Stored,
    /// The fetch or the save failed.
    Failed,
    /// Weather is off, has no location, or there's no database.
    Skipped,
}

impl SolarFetch {
    /// How long the weather loop waits before the next fetch.
    pub fn next_fetch_in(self) -> std::time::Duration {
        match self {
            // A skipped cycle makes no network call, so it comes round as
            // soon: turning weather on fetches within 15 minutes.
            Self::Failed | Self::Skipped => SOLAR_FORECAST_RETRY_INTERVAL,
            Self::Stored => SOLAR_FORECAST_FETCH_INTERVAL,
        }
    }
}

/// Testable implementation of [`run_solar_forecast_fetch`]. The fetch time is
/// supplied by the caller so tests can pin the split between past calibration
/// samples and forward rows without depending on the wall clock.
async fn run_solar_forecast_fetch_at(
    state: std::sync::Arc<crate::inverter::poll::AppState>,
    now: DateTime<Local>,
) -> SolarFetch {
    let (config, history_db) = {
        let ws = state.weather.lock().await;
        let history_db = state.history.lock().await.clone();
        (ws.config.clone(), history_db)
    };
    if !config.enabled {
        return SolarFetch::Skipped;
    }
    let (Some(lat), Some(lon)) = (config.latitude, config.longitude) else {
        return SolarFetch::Skipped;
    };
    let Some(db) = history_db else {
        return SolarFetch::Skipped;
    };

    let settings = crate::settings::Settings::load_async().await;
    let rated_kw = effective_solar_kwp(&settings);
    let provider = OpenMeteoSolarProvider::new(&config.open_meteo_base_url);
    match provider.fetch(lat, lon).await {
        Ok(forecast) => {
            let sample_count = forecast.samples.len();
            let stored = tokio::task::spawn_blocking(move || {
                store_and_calibrate(
                    &db,
                    rated_kw,
                    OpenMeteoSolarProvider::SOURCE,
                    now,
                    &forecast,
                )
            })
            .await;
            match stored {
                Ok(Ok(Some(pr))) => {
                    tracing::info!(
                        pr,
                        samples = sample_count,
                        "solar forecast stored and performance ratio calibrated"
                    );
                    SolarFetch::Stored
                }
                Ok(Ok(None)) => {
                    tracing::info!(
                        samples = sample_count,
                        "solar forecast stored; not enough history to calibrate performance ratio yet"
                    );
                    SolarFetch::Stored
                }
                Ok(Err(error)) => {
                    tracing::warn!("Solar forecast not stored: {error}");
                    SolarFetch::Failed
                }
                Err(error) => {
                    tracing::warn!("Solar forecast database worker failed: {error}");
                    SolarFetch::Failed
                }
            }
        }
        Err(e) => {
            tracing::warn!("Solar forecast fetch failed: {e}");
            SolarFetch::Failed
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::forecast::solar::SolarForecastSample;
    use crate::inverter::model::InverterSnapshot;
    use crate::octopus_dispatches::{Dispatch, PlanningDispatches};
    use crate::settings::{Settings, SolarArrayConfig, WeatherConfig};
    use chrono::TimeZone;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn test_db() -> HistoryDb {
        static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir: PathBuf = std::env::temp_dir().join(format!(
            "givenergy-forecast-test-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create forecast test dir");
        HistoryDb::open(&dir.join("test_history.db")).expect("open forecast test db")
    }

    fn local_dt(y: i32, m: u32, day: u32, h: u32, min: u32) -> DateTime<Local> {
        Local
            .from_local_datetime(
                &chrono::NaiveDate::from_ymd_opt(y, m, day)
                    .unwrap()
                    .and_hms_opt(h, min, 0)
                    .unwrap(),
            )
            .earliest()
            .unwrap()
    }

    fn sample(ts: i64, g: f32, direct: Option<f32>, cloud: Option<f32>) -> SolarForecastSample {
        SolarForecastSample {
            timestamp: ts,
            shortwave_radiation: g,
            direct_radiation: direct,
            cloud_cover: cloud,
            temperature_c: None,
        }
    }

    fn series_len(db: &HistoryDb, variable: &str) -> usize {
        db.query_forecast_series(variable, "open-meteo", 0, i64::MAX)
            .unwrap()
            .len()
    }

    fn forecast_response_body(samples: &[SolarForecastSample]) -> String {
        let times: Vec<String> = samples
            .iter()
            .map(|sample| {
                DateTime::<chrono::Utc>::from_timestamp(sample.timestamp, 0)
                    .expect("fixture timestamp must be valid")
                    .format("%Y-%m-%dT%H:%M")
                    .to_string()
            })
            .collect();
        let shortwave: Vec<f32> = samples
            .iter()
            .map(|sample| sample.shortwave_radiation)
            .collect();
        serde_json::json!({
            "latitude": 51.5,
            "longitude": -0.13,
            "hourly": {
                "time": times,
                "shortwave_radiation": shortwave,
            }
        })
        .to_string()
    }

    async fn spawn_forecast_http_server(
        responses: Vec<String>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for body in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0u8; 4096];
                let _request_len = stream.read(&mut request).await.unwrap();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (format!("http://{address}"), server)
    }

    #[tokio::test]
    async fn run_solar_forecast_fetch_returns_before_network_when_gated() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            use tokio::net::TcpListener;

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let now = local_dt(2025, 6, 15, 12, 0);

            for config in [
                WeatherConfig {
                    enabled: false,
                    latitude: Some(51.5),
                    longitude: Some(-0.13),
                    open_meteo_base_url: base_url.clone(),
                    ..WeatherConfig::default()
                },
                WeatherConfig {
                    enabled: true,
                    latitude: None,
                    longitude: Some(-0.13),
                    open_meteo_base_url: base_url.clone(),
                    ..WeatherConfig::default()
                },
                WeatherConfig {
                    enabled: true,
                    latitude: Some(51.5),
                    longitude: Some(-0.13),
                    open_meteo_base_url: base_url.clone(),
                    ..WeatherConfig::default()
                },
            ] {
                let state = Arc::new(crate::inverter::poll::AppState::new());
                state.weather.lock().await.config = config;
                // The first two cases return before checking the database;
                // the third has coordinates but no HistoryDb. None may open
                // a network connection in any of the three cases.
                assert_eq!(
                    run_solar_forecast_fetch_at(state, now).await,
                    SolarFetch::Skipped
                );
            }

            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
                    .await
                    .is_err(),
                "disabled, unconfigured, and database-less cycles must not contact Open-Meteo"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn run_solar_forecast_fetch_retries_next_tick_and_uses_calibration_input() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let now = local_dt(2025, 6, 15, 12, 0);
            let now_ts = now.timestamp();
            let db = Arc::new(test_db());
            let rated_kw = 5.0_f64;
            let actual_kwh = [24.5_f32, 28.0, 31.5, 35.0, 21.0];

            // Five complete days of actual counter readings provide the
            // calibration input consumed by the successful fetch.
            for (day_index, &kwh) in actual_kwh.iter().enumerate() {
                let date = chrono::NaiveDate::from_ymd_opt(2025, 6, 10 + day_index as u32).unwrap();
                for hour in 7..19u32 {
                    let timestamp = Local
                        .from_local_datetime(&date.and_hms_opt(hour, 0, 0).unwrap())
                        .earliest()
                        .unwrap()
                        .timestamp();
                    let fraction = (hour - 6) as f32 / 12.0;
                    db.insert_reading(&InverterSnapshot {
                        timestamp,
                        today_solar_kwh: kwh * fraction,
                        ..Default::default()
                    });
                }
            }

            let mut samples = Vec::new();
            for day_index in 0..5u32 {
                let date = chrono::NaiveDate::from_ymd_opt(2025, 6, 10 + day_index).unwrap();
                for hour in 7..17u32 {
                    let timestamp = Local
                        .from_local_datetime(&date.and_hms_opt(hour, 0, 0).unwrap())
                        .earliest()
                        .unwrap()
                        .timestamp();
                    samples.push(sample(timestamp, 700.0, None, None));
                }
            }
            samples.push(sample(now_ts + 3600, 400.0, None, None));
            let successful_body = forecast_response_body(&samples);
            let (base_url, server) = spawn_forecast_http_server(vec![
                serde_json::json!({ "error": true, "reason": "temporary upstream failure" })
                    .to_string(),
                successful_body,
            ])
            .await;

            let settings = Settings {
                pv1_rated_kw: rated_kw,
                ..Settings::default()
            };
            settings.save().unwrap();

            let state = Arc::new(crate::inverter::poll::AppState::new());
            *state.history.lock().await = Some(db.clone());
            state.weather.lock().await.config = WeatherConfig {
                enabled: true,
                latitude: Some(51.5),
                longitude: Some(-0.13),
                open_meteo_base_url: base_url,
                ..WeatherConfig::default()
            };

            // A failed fetch is not persisted; the next weather-loop tick
            // retries the same provider and can succeed.
            assert_eq!(
                run_solar_forecast_fetch_at(state.clone(), now).await,
                SolarFetch::Failed
            );
            assert_eq!(series_len(db.as_ref(), "shortwave_radiation"), 0);
            assert!(db.get_meta_value(META_FORECAST_PR).is_none());

            assert_eq!(
                run_solar_forecast_fetch_at(state, now).await,
                SolarFetch::Stored
            );
            assert_eq!(series_len(db.as_ref(), "shortwave_radiation"), 1);
            assert_eq!(
                db.get_meta_value(META_FORECAST_PR)
                    .and_then(|value| value.parse::<f64>().ok()),
                Some(0.8)
            );
            assert_eq!(
                db.get_meta_value(META_FORECAST_PR_DAYS)
                    .and_then(|value| value.parse::<u32>().ok()),
                Some(5)
            );

            server.await.unwrap();
        })
        .await;
    }

    #[test]
    fn stores_only_the_forward_window() {
        let db = test_db();
        let now = local_dt(2025, 6, 15, 12, 0);
        let now_ts = now.timestamp();
        let forecast = SolarForecast {
            samples: vec![
                // Past hours feed calibration only — never stored.
                sample(now_ts - 2 * 3600, 100.0, Some(80.0), Some(50.0)),
                // `now` itself counts as forward (>= now_ts).
                sample(now_ts, 200.0, Some(150.0), Some(10.0)),
                // Optional fields missing → only the shortwave row.
                sample(now_ts + 3600, 210.0, None, None),
                sample(now_ts + 2 * 3600, 220.0, Some(160.0), None),
            ],
            grid_lat: None,
            grid_lon: None,
        };

        let pr = store_and_calibrate(&db, 5.0, "open-meteo", now, &forecast).expect("stored");

        // 3 forward hours of shortwave; direct/cloud only where present.
        assert_eq!(series_len(&db, "shortwave_radiation"), 3);
        assert_eq!(series_len(&db, "direct_radiation"), 2);
        assert_eq!(series_len(&db, "cloud_cover"), 1);
        // The past hour must not appear anywhere.
        let sw = db
            .query_forecast_series("shortwave_radiation", "open-meteo", 0, i64::MAX)
            .unwrap();
        assert!(!sw.iter().any(|p| p.timestamp == now_ts - 2 * 3600));
        // No usable past history → no PR yet.
        assert!(pr.is_none());
    }

    #[test]
    fn calibrates_and_stores_in_one_pass() {
        let db = test_db();
        let now = local_dt(2025, 6, 15, 12, 0);
        let now_ts = now.timestamp();

        // Five complete past days (2025-06-10..14), 12 hourly readings
        // each, counters rising to the day's total — mirroring how the
        // poll loop writes `today_solar_kwh`.
        let rated = 5.0_f64;
        // 700 W/m² × 10 h = 7 kWh/m²/day → expect 35 kWh at PR 1.0.
        // Ratios 0.7..1.0 and 0.6 → median 0.8.
        let kwhs = [24.5_f32, 28.0, 31.5, 35.0, 21.0];
        for (i, &kwh) in kwhs.iter().enumerate() {
            let date = chrono::NaiveDate::from_ymd_opt(2025, 6, 10 + i as u32).unwrap();
            for hour in 7..19u32 {
                let ts = Local
                    .from_local_datetime(&date.and_hms_opt(hour, 0, 0).unwrap())
                    .earliest()
                    .unwrap()
                    .timestamp();
                let fraction = (hour - 6) as f32 / 12.0;
                db.insert_reading(&InverterSnapshot {
                    timestamp: ts,
                    today_solar_kwh: kwh * fraction,
                    ..Default::default()
                });
            }
        }

        let mut samples: Vec<SolarForecastSample> = Vec::new();
        for i in 0..5u32 {
            let date = chrono::NaiveDate::from_ymd_opt(2025, 6, 10 + i).unwrap();
            for hour in 7..17u32 {
                let ts = Local
                    .from_local_datetime(&date.and_hms_opt(hour, 0, 0).unwrap())
                    .earliest()
                    .unwrap()
                    .timestamp();
                samples.push(sample(ts, 700.0, None, None));
            }
        }
        // Plus a forward tail so storage is exercised on the same call.
        samples.push(sample(now_ts + 3600, 400.0, Some(300.0), Some(20.0)));

        let forecast = SolarForecast {
            samples,
            grid_lat: Some(51.5),
            grid_lon: Some(-0.13),
        };
        let pr = store_and_calibrate(&db, rated, "open-meteo", now, &forecast).expect("stored");

        let pr = pr.expect("five complete days should calibrate");
        assert!((pr - 0.8).abs() < 1e-9, "pr = {pr}");
        assert_eq!(series_len(&db, "shortwave_radiation"), 1);
    }

    #[test]
    fn kwp_prefers_meter_arrays_when_configured() {
        let settings = Settings {
            pv1_rated_kw: 3.0,
            solar_arrays: vec![
                SolarArrayConfig {
                    meter_address: 1,
                    name: "East roof".into(),
                    rated_kw: 6.0,
                },
                SolarArrayConfig {
                    meter_address: 2,
                    name: String::new(),
                    rated_kw: 4.2,
                },
            ],
            ..Settings::default()
        };
        assert!((effective_solar_kwp(&settings) - 10.2).abs() < 1e-9);
    }

    #[test]
    fn kwp_falls_back_to_dc_strings() {
        let settings = Settings {
            pv1_rated_kw: 6.0,
            pv2_rated_kw: 4.2,
            ..Settings::default()
        };
        assert!((effective_solar_kwp(&settings) - 10.2).abs() < 1e-9);
    }

    #[test]
    fn kwp_ignores_zero_rated_meter_arrays() {
        // A meter array without a rating carries no measurement — the DC
        // string ratings remain the denominator.
        let settings = Settings {
            pv1_rated_kw: 5.0,
            solar_arrays: vec![SolarArrayConfig {
                meter_address: 1,
                name: String::new(),
                rated_kw: 0.0,
            }],
            ..Settings::default()
        };
        assert!((effective_solar_kwp(&settings) - 5.0).abs() < 1e-9);
    }

    // --- Phase 1: rate limits, meta persistence, payload assembly ------

    fn rate_snapshot() -> InverterSnapshot {
        InverterSnapshot {
            max_battery_power_w: 5000,
            charge_rate: 50,
            discharge_rate: 50,
            ..Default::default()
        }
    }

    #[test]
    fn rate_limits_fall_back_to_hardware_max_when_unset() {
        // A 0 rate register means "unset/unknown", not "disabled": the AC
        // config block is optional and often reads zero (right after
        // connect, or on simulators). Found via the real simulator —
        // the projection must still run, capped at the hardware max.
        use crate::inverter::model::DeviceType;
        let mut snap = rate_snapshot();
        snap.charge_rate = 0;
        snap.discharge_rate = 0;
        snap.device_type = DeviceType::ACCoupled;
        assert_eq!(battery_rate_limits_kw(&snap), (5.0, 5.0));
        snap.device_type = DeviceType::Gen3Hybrid;
        assert_eq!(battery_rate_limits_kw(&snap), (5.0, 5.0));
    }

    #[test]
    fn payload_projects_battery_despite_zero_rate_registers() {
        // The exact simulator scenario: AC-coupled snapshot with capacity
        // and max power known but rate registers reading zero. The payload
        // must include the battery projection (not no_battery_capacity).
        let db = test_db();
        let now = local_dt(2025, 6, 15, 12, 0);
        seed_full_forecast_state(&db, now);
        let mut snap = battery_snapshot();
        snap.charge_rate = 0;
        snap.discharge_rate = 0;
        let settings = five_kwp_settings();
        let payload =
            build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));
        assert!(!payload.status.contains(&"no_battery_capacity".to_string()));
        let battery = payload.battery.expect("projection must run");
        assert!((battery.end_soc_pct - 100.0).abs() < 1e-9);
    }

    #[test]
    fn rate_limits_double_dc_hybrid_and_use_direct_for_ac() {
        use crate::inverter::model::DeviceType;
        let mut snap = rate_snapshot();
        // DC hybrid raw register 0-50 → display 100% → full 5 kW.
        assert_eq!(battery_rate_limits_kw(&snap), (5.0, 5.0));
        // Direct-limit family: raw 50 is already a percentage → 2.5 kW.
        snap.device_type = DeviceType::ACCoupled;
        assert_eq!(battery_rate_limits_kw(&snap), (2.5, 2.5));
        // Unknown max power → no simulation basis.
        snap.max_battery_power_w = 0;
        assert_eq!(battery_rate_limits_kw(&snap), (0.0, 0.0));
    }

    #[test]
    fn rate_limits_cover_three_phase_and_hv_families() {
        use crate::inverter::model::DeviceType;
        let mut snap = rate_snapshot();

        // Three-phase control banks store a direct 1–100 percentage, so raw
        // 50 is half of the hardware maximum.
        for device_type in [DeviceType::ThreePhase, DeviceType::ACThreePhase] {
            snap.device_type = device_type;
            assert_eq!(
                battery_rate_limits_kw(&snap),
                (2.5, 2.5),
                "{device_type:?} uses direct three-phase limits"
            );
        }

        // The residential and HV AIO variants (and the single-phase HV Gen3)
        // are HV batteries but stay on the single-phase HR111/112 0-50 scale,
        // as GivTCP reads and writes them (issue #432).
        for device_type in [
            DeviceType::AllInOne6kW,
            DeviceType::AllInOne3_6kW,
            DeviceType::AllInOne5kW,
            DeviceType::HybridHvGen3,
            DeviceType::AllInOneHybrid,
        ] {
            snap.device_type = device_type;
            assert_eq!(
                battery_rate_limits_kw(&snap),
                (5.0, 5.0),
                "{device_type:?} uses the DC-hybrid half scale"
            );
        }
    }

    /// Issue #346 regression, reported on a Gen1 Hybrid: a 2600 W inverter
    /// with HR 111 = 33 (displayed 66%) must project 66% of 2600 W, not the
    /// full rating, and the Gateway's direct HR 313/314 must not be doubled.
    #[test]
    fn rate_limits_for_the_gen1_hybrid_reporter_and_the_gateway() {
        use crate::inverter::model::DeviceType;
        let mut snap = rate_snapshot();
        snap.device_type = DeviceType::Gen1Hybrid;
        snap.max_battery_power_w = 2600;
        snap.charge_rate = 33;
        snap.discharge_rate = 25;
        let (charge, discharge) = battery_rate_limits_kw(&snap);
        assert!((charge - 1.716).abs() < 1e-9, "66% of 2.6 kW, got {charge}");
        assert!(
            (discharge - 1.3).abs() < 1e-9,
            "50% of 2.6 kW, got {discharge}"
        );

        // Every even display percentage round-trips through the half scale.
        for raw in 1..=50u8 {
            snap.charge_rate = raw;
            let (charge, _) = battery_rate_limits_kw(&snap);
            let expected = raw as f64 * 2.0 / 100.0 * 2.6;
            assert!((charge - expected).abs() < 1e-9, "raw {raw}");
        }

        snap.device_type = DeviceType::Gateway;
        snap.max_battery_power_w = 6000;
        snap.charge_rate = 66;
        snap.discharge_rate = 66;
        let (charge, _) = battery_rate_limits_kw(&snap);
        assert!((charge - 3.96).abs() < 1e-9, "Gateway HR 313 is direct");
    }

    /// Issue #346: the DC-hybrid HR 111/112 register is a percentage of battery
    /// *capacity* (GivTCP read.py: `min(reg / 100 * capacity_w, inverter_max)`),
    /// so the power the forecast assumes must follow the pack size. A 9.5 kWh
    /// Gen1 behind a 2.6 kW inverter with the reporter's old register 31 was
    /// never throttled at all.
    #[test]
    fn rate_limits_follow_the_pack_size_on_the_half_scale_register() {
        use crate::inverter::model::DeviceType;
        let mut snap = rate_snapshot();
        snap.device_type = DeviceType::Gen1Hybrid;
        snap.max_battery_power_w = 2600;
        snap.battery_capacity_kwh = 9.5;

        // Register 17 = 17% of 9500 Wh = 1615 W.
        snap.charge_rate = 17;
        snap.discharge_rate = 10;
        let (charge, discharge) = battery_rate_limits_kw(&snap);
        assert!((charge - 1.615).abs() < 1e-9, "got {charge}");
        assert!((discharge - 0.95).abs() < 1e-9, "got {discharge}");

        // 31 and the factory default 50 both exceed the inverter's rating.
        for raw in [28, 31, 50] {
            snap.charge_rate = raw;
            let (charge, _) = battery_rate_limits_kw(&snap);
            assert!((charge - 2.6).abs() < 1e-9, "raw {raw}: {charge}");
        }

        // A small pack where capacity / 2 is the maximum keeps the doubling.
        snap.battery_capacity_kwh = 5.12;
        snap.max_battery_power_w = 2560;
        snap.charge_rate = 25;
        let (charge, _) = battery_rate_limits_kw(&snap);
        // 5.12 is not exact in f32, hence the looser tolerance.
        assert!((charge - 1.28).abs() < 1e-6, "got {charge}");
    }

    #[test]
    fn store_and_calibrate_persists_pr_to_meta() {
        let db = test_db();
        let now = local_dt(2025, 6, 15, 12, 0);
        let now_ts = now.timestamp();
        let rated = 5.0_f64;
        let kwhs = [24.5_f32, 28.0, 31.5, 35.0, 21.0];
        for (i, &kwh) in kwhs.iter().enumerate() {
            let date = chrono::NaiveDate::from_ymd_opt(2025, 6, 10 + i as u32).unwrap();
            for hour in 7..19u32 {
                let ts = Local
                    .from_local_datetime(&date.and_hms_opt(hour, 0, 0).unwrap())
                    .earliest()
                    .unwrap()
                    .timestamp();
                let fraction = (hour - 6) as f32 / 12.0;
                db.insert_reading(&InverterSnapshot {
                    timestamp: ts,
                    today_solar_kwh: kwh * fraction,
                    ..Default::default()
                });
            }
        }
        let mut samples: Vec<SolarForecastSample> = Vec::new();
        for i in 0..5u32 {
            let date = chrono::NaiveDate::from_ymd_opt(2025, 6, 10 + i).unwrap();
            for hour in 7..17u32 {
                let ts = Local
                    .from_local_datetime(&date.and_hms_opt(hour, 0, 0).unwrap())
                    .earliest()
                    .unwrap()
                    .timestamp();
                samples.push(sample(ts, 700.0, None, None));
            }
        }
        // One hour ahead, so there is a forecast to store.
        samples.push(sample(now_ts + 3600, 400.0, None, None));
        let forecast = SolarForecast {
            samples,
            grid_lat: None,
            grid_lon: None,
        };
        let pr = store_and_calibrate(&db, rated, "open-meteo", now, &forecast).expect("stored");
        assert!(pr.is_some(), "five complete days should calibrate");
        // The PR and usable-day count survive to meta so GET /api/forecast
        // can serve them without recalibrating from scratch.
        assert_eq!(
            db.get_meta_value(META_FORECAST_PR)
                .and_then(|v| v.parse::<f64>().ok()),
            Some(0.8)
        );
        assert_eq!(
            db.get_meta_value(META_FORECAST_PR_DAYS)
                .and_then(|v| v.parse::<u32>().ok()),
            Some(5)
        );
        assert!(db.get_meta_value(META_FORECAST_CALIBRATED_AT).is_some());
    }

    /// Seed the full data set a healthy deployment accumulates: 72 h of
    /// forward radiation (constant 500 W/m²), a calibrated PR of 0.8 in
    /// meta, seven days of hourly home-consumption counters, and a
    /// connected snapshot with battery detail.
    pub(crate) fn seed_full_forecast_state(db: &HistoryDb, now: DateTime<Local>) {
        let now_ts = now.timestamp();
        // Align the forward window to the local hour so "today remaining"
        // counting is exact under test.
        let hour_start = now_ts - (now_ts.rem_euclid(3600));
        for h in 0..72i64 {
            let ts = hour_start + h * 3600;
            db.insert_forecast_values(&[ForecastValueRow {
                timestamp: ts,
                variable: "shortwave_radiation".to_string(),
                value: 500.0,
                source: "open-meteo".to_string(),
                fetched_at: now_ts,
            }])
            .unwrap();
        }
        db.set_meta_value(META_FORECAST_PR, "0.8").unwrap();
        db.set_meta_value(META_FORECAST_PR_DAYS, "12").unwrap();
        db.set_meta_value(META_FORECAST_CALIBRATED_AT, &now_ts.to_string())
            .unwrap();

        // Seven days of hourly home-energy counters, +0.5 kWh every hour,
        // all 24 hours covered: today-7 through yesterday inclusive.
        seed_consumption_history(db, now);
    }

    /// Seven days of hourly home-energy counters, +0.5 kWh every hour,
    /// all 24 hours covered: today-7 through yesterday inclusive.
    fn seed_consumption_history(db: &HistoryDb, now: DateTime<Local>) {
        let mut date = now.date_naive() - chrono::Duration::days(7);
        while date < now.date_naive() {
            let mut counter = 0.0_f64;
            for hour in 0..24u32 {
                let ts = Local
                    .from_local_datetime(&date.and_hms_opt(hour, 0, 0).unwrap())
                    .earliest()
                    .unwrap()
                    .timestamp();
                db.insert_reading(&InverterSnapshot {
                    timestamp: ts,
                    home_energy_today_kwh: counter as f32,
                    ..Default::default()
                });
                counter += 0.5;
            }
            date = date.succ_opt().unwrap();
        }
    }

    /// No dispatches, borrowed for as long as the inputs need.
    static NO_DISPATCHES: PlanningDispatches = PlanningDispatches {
        charge_to_soc: None,
        dispatches: Vec::new(),
        checked_at: None,
        stale: false,
        hold_applies: false,
        revision: 0,
    };

    fn full_forecast_inputs<'a>(
        db: &'a HistoryDb,
        snapshot: Option<&'a InverterSnapshot>,
        now: DateTime<Local>,
        settings: &'a Settings,
    ) -> ForecastInputs<'a> {
        ForecastInputs {
            db: Some(db),
            settings,
            snapshot,
            weather_enabled: true,
            weather_coords: Some((51.5, -0.13)),
            now,
            dispatches: &NO_DISPATCHES,
            include_current_hour: false,
            timed_export_slots: &[],
        }
    }

    fn five_kwp_settings() -> Settings {
        Settings {
            pv1_rated_kw: 5.0,
            ..Settings::default()
        }
    }

    /// Ten past days whose hourly load tracks the outdoor temperature,
    /// with weather observations for the same hours. The forward solar
    /// window is seeded for `forward_hours` from `now`, optionally with
    /// temperature rows. Returns the window's normal heating degrees by
    /// day type (weekday, weekend), which the seeded temperatures make
    /// constant across the day's hours.
    fn seed_temperature_history(
        db: &HistoryDb,
        now: DateTime<Local>,
        forward_hours: i64,
        forward_temps: bool,
    ) -> [f64; 2] {
        let now_ts = now.timestamp();
        let hour_start = now_ts - now_ts.rem_euclid(3600);
        for h in 0..forward_hours {
            db.insert_forecast_values(&[ForecastValueRow {
                timestamp: hour_start + h * 3600,
                variable: "shortwave_radiation".to_string(),
                value: 500.0,
                source: "open-meteo".to_string(),
                fetched_at: now_ts,
            }])
            .unwrap();
            if forward_temps {
                db.insert_forecast_values(&[ForecastValueRow {
                    timestamp: hour_start + h * 3600,
                    variable: TEMPERATURE_VARIABLE.to_string(),
                    value: 0.0,
                    source: "open-meteo".to_string(),
                    fetched_at: now_ts,
                }])
                .unwrap();
            }
        }
        db.set_meta_value(META_FORECAST_PR, "0.8").unwrap();
        db.set_meta_value(META_FORECAST_PR_DAYS, "12").unwrap();
        db.set_meta_value(META_FORECAST_CALIBRATED_AT, &now_ts.to_string())
            .unwrap();

        // A 2 kWh/°C-day heating response on a 0.5 kWh base hour, over days
        // alternating 14 °C and 5 °C.
        let beta_hour = 2.0 / 24.0;
        let mut normal_sum = [0.0_f64; 2];
        let mut normal_days = [0_u32; 2];
        let mut date = now.date_naive() - chrono::Duration::days(10);
        let mut day = 0;
        while date < now.date_naive() {
            let temp = if day % 2 == 0 { 14.0 } else { 5.0 };
            let dtype = usize::from(date.weekday().number_from_monday() >= 6);
            normal_sum[dtype] += (15.0_f64 - temp).max(0.0);
            normal_days[dtype] += 1;
            let hourly = 0.5 + beta_hour * (15.0 - temp);
            let mut counter = 0.0;
            // Half-hourly counters so every local hour, including the last
            // before midnight, has a covered interval.
            for half in 0..48u32 {
                let ts = Local
                    .from_local_datetime(&date.and_hms_opt(half / 2, (half % 2) * 30, 0).unwrap())
                    .earliest()
                    .unwrap()
                    .timestamp();
                db.insert_reading(&InverterSnapshot {
                    timestamp: ts,
                    home_energy_today_kwh: counter as f32,
                    ..Default::default()
                });
                db.insert_weather(ts, temp as f32, "backfill", None, None, ts);
                counter += hourly / 2.0;
            }
            date = date.succ_opt().unwrap();
            day += 1;
        }
        [
            normal_sum[0] / f64::from(normal_days[0]),
            normal_sum[1] / f64::from(normal_days[1]),
        ]
    }

    /// Issue #528: with the correction on, every forward hour shifts by the
    /// fitted response times its deviation from the window's normal heating
    /// demand, and the figure the plan quotes moves with it.
    #[test]
    fn temperature_correction_adjusts_the_forward_consumption_series() {
        let db = test_db();
        let now = local_dt(2025, 1, 15, 20, 0);
        let normals = seed_temperature_history(&db, now, 72, true);

        let mut settings = five_kwp_settings();
        settings.forecast_heating_base_temp_c = 15.0;
        let uncorrected = build_forecast_payload(&full_forecast_inputs(&db, None, now, &settings));
        assert!(uncorrected.temperature_fit.is_none());
        assert!(!uncorrected.consumption_hours.is_empty());

        settings.forecast_temperature_correction = true;
        let corrected = build_forecast_payload(&full_forecast_inputs(&db, None, now, &settings));

        let fit = corrected.temperature_fit.expect("a fitted response");
        // The seeded heater is 2 kWh/°C-day; the half-hourly counters leave
        // the last hour of each day partly covered, which pulls the fit a
        // little low, so check it is in the right region rather than exact
        // (the pure fit is pinned precisely in `temperature.rs`).
        assert!(
            (fit.kwh_per_c_day - 2.0).abs() < 0.2,
            "{}",
            fit.kwh_per_c_day
        );
        assert_eq!(fit.days, 10);
        assert!((fit.base_temp_c - 15.0).abs() < 1e-9);

        // The forward window sits at 0 °C, so each hour shifts up by the
        // heating degrees it is below base (15) less the window's normal
        // for that hour and day type, times the fitted hourly response.
        let beta_hour = fit.kwh_per_c_day / 24.0;
        let mut expected_tomorrow_shift = 0.0;
        for (before, after) in uncorrected
            .consumption_hours
            .iter()
            .zip(&corrected.consumption_hours)
        {
            assert_eq!(before.timestamp, after.timestamp);
            let local = chrono::DateTime::from_timestamp(after.timestamp, 0)
                .unwrap()
                .with_timezone(&chrono::Local);
            let weekend = local.weekday().number_from_monday() >= 6;
            let expected_delta = beta_hour * (15.0 - normals[usize::from(weekend)]);
            // The counters are stored as f32, so allow their rounding.
            assert!(
                (after.kwh - before.kwh - expected_delta).abs() < 1e-6,
                "{} vs {expected_delta}",
                after.kwh - before.kwh
            );
            // The band shifts with the median, so the planner's pessimistic
            // load is corrected too.
            assert!((after.p25 - before.p25 - expected_delta).abs() < 1e-6);
            assert!((after.p75 - before.p75 - expected_delta).abs() < 1e-6);
            assert!(after.kwh >= after.p25 && after.kwh <= after.p75);
            if local.date_naive() == now.date_naive() + chrono::Duration::days(1) {
                expected_tomorrow_shift += expected_delta;
            }
        }
        let tomorrow_hours = corrected
            .consumption_hours
            .iter()
            .filter(|point| {
                chrono::DateTime::from_timestamp(point.timestamp, 0).is_some_and(|dt| {
                    dt.with_timezone(&chrono::Local).date_naive()
                        == now.date_naive() + chrono::Duration::days(1)
                })
            })
            .count();
        assert_eq!(tomorrow_hours, 24);
        assert!(
            (corrected.consumption_tomorrow_kwh
                - uncorrected.consumption_tomorrow_kwh
                - expected_tomorrow_shift)
                .abs()
                < 1e-6
        );
    }

    /// With the correction on but no temperature forecast yet, the fit is
    /// still reported and the hours stay at the profile, with a status that
    /// says why.
    #[test]
    fn a_missing_temperature_forecast_leaves_the_hours_uncorrected() {
        let db = test_db();
        let now = local_dt(2025, 1, 15, 20, 0);
        seed_temperature_history(&db, now, 72, false);

        let mut settings = five_kwp_settings();
        settings.forecast_temperature_correction = true;
        settings.forecast_heating_base_temp_c = 15.0;
        let payload = build_forecast_payload(&full_forecast_inputs(&db, None, now, &settings));

        assert!(payload.temperature_fit.is_some());
        assert!(payload
            .status
            .contains(&"temperature_forecast_missing".to_string()));
        // No temperature, no shift: the uncorrected profile is what runs.
        assert!(payload
            .consumption_hours
            .iter()
            .all(|point| point.temperature_c.is_none()));
    }

    /// A gap in the forward solar series (the parser drops an hour with null
    /// radiation whole, and with it that hour's temperature) must not shrink
    /// tomorrow's total: the missing hours keep the typical-day estimate.
    #[test]
    fn a_gap_in_the_forward_series_does_not_shrink_tomorrow() {
        let db = test_db();
        let now = local_dt(2025, 1, 15, 20, 0);
        // Four hours, all of them today: the forward series never reaches
        // tomorrow, and it is non-empty so no sunless fill stands in.
        seed_temperature_history(&db, now, 4, true);

        let mut settings = five_kwp_settings();
        settings.forecast_temperature_correction = true;
        settings.forecast_heating_base_temp_c = 15.0;
        let payload = build_forecast_payload(&full_forecast_inputs(&db, None, now, &settings));

        assert!(payload.temperature_fit.is_some());
        assert!(payload.consumption_hours.iter().all(|point| {
            !chrono::DateTime::from_timestamp(point.timestamp, 0).is_some_and(|dt| {
                dt.with_timezone(&chrono::Local).date_naive()
                    == now.date_naive() + chrono::Duration::days(1)
            })
        }));
        let typical_tomorrow: f64 = if (now.date_naive() + chrono::Duration::days(1))
            .weekday()
            .number_from_monday()
            >= 6
        {
            payload.consumption_weekend.iter().map(|c| c.kwh).sum()
        } else {
            payload.consumption_weekday.iter().map(|c| c.kwh).sum()
        };
        assert!(
            (payload.consumption_tomorrow_kwh - typical_tomorrow).abs() < 1e-9,
            "{} vs {typical_tomorrow}",
            payload.consumption_tomorrow_kwh
        );
    }

    fn battery_snapshot() -> InverterSnapshot {
        InverterSnapshot {
            soc: 50,
            battery_capacity_kwh: 10.0,
            max_battery_power_w: 5000,
            charge_rate: 50,
            discharge_rate: 50,
            battery_reserve: 10,
            ..Default::default()
        }
    }

    /// Issue #400: the charger's recorded power comes out of the profile,
    /// and the estimated car (issue #454) where there's no charger data.
    #[test]
    fn ev_charging_is_left_out_of_the_consumption_prediction() {
        let db = test_db();
        let now = local_dt(2025, 1, 15, 20, 0);
        seed_consumption_history(&db, now);
        let settings = five_kwp_settings();
        let payload = build_forecast_payload(&full_forecast_inputs(&db, None, now, &settings));
        assert!((payload.consumption_tomorrow_kwh - 12.0).abs() < 1e-6);
        assert_eq!(payload.consumption_excluded_ev_kwh, 0.0);
        assert_eq!(payload.consumption_excluded_above_kwh, 0.0);
        assert_eq!(payload.consumption_excluded_dispatch_kwh, 0.0);

        // The charger drew 300 W through 18:00–19:00 every day.
        let mut date = now.date_naive() - chrono::Duration::days(7);
        while date < now.date_naive() {
            let start = Local
                .from_local_datetime(&date.and_hms_opt(18, 0, 0).unwrap())
                .earliest()
                .unwrap()
                .timestamp();
            for m in 0..60 {
                db.record_evc_power_minute(&crate::history::evc_power::EvcMinuteRow {
                    timestamp: start + m * 60,
                    power_w: 300.0,
                    samples: 6,
                })
                .unwrap();
            }
            date = date.succ_opt().unwrap();
        }
        let payload = build_forecast_payload(&full_forecast_inputs(&db, None, now, &settings));
        assert!((payload.consumption_tomorrow_kwh - 11.7).abs() < 1e-6);
        assert!((payload.consumption_excluded_ev_kwh - 7.0 * 0.3).abs() < 1e-6);

        // The car-charging threshold takes out the estimated car (issue #454):
        // every day the house load went over 3 kW for the hour from 12:00,
        // at a 230 V single-phase block, but only where the charger did not
        // record the minute. 18:00 has the charger's own figure, so it is not
        // estimated as well.
        let mut date = now.date_naive() - chrono::Duration::days(7);
        while date < now.date_naive() {
            let start = Local
                .from_local_datetime(&date.and_hms_opt(12, 0, 0).unwrap())
                .earliest()
                .unwrap()
                .timestamp();
            for m in 0..60 {
                // Only home_power is set, so these rows add no counter data;
                // 30 s in, so they don't replace the seeded 12:00 counter row.
                db.insert_reading(&InverterSnapshot {
                    timestamp: start + 30 + m * 60,
                    home_power: 9000,
                    grid_voltage: 230.0,
                    ..Default::default()
                });
            }
            date = date.succ_opt().unwrap();
        }
        let settings = Settings {
            forecast_exclude_load_above_kw: Some(3.0),
            ..five_kwp_settings()
        };
        let payload = build_forecast_payload(&full_forecast_inputs(&db, None, now, &settings));
        // The 12:00 hour's 0.5 kWh is all car (the block is far larger).
        assert!((payload.consumption_tomorrow_kwh - (11.7 - 0.5)).abs() < 1e-6);
        assert!((payload.consumption_excluded_above_kwh - 7.0 * 0.5).abs() < 1e-6);
        assert!((payload.consumption_excluded_ev_kwh - 7.0 * 0.3).abs() < 1e-6);

        // Without the threshold the same rows change nothing.
        let off = five_kwp_settings();
        let payload = build_forecast_payload(&full_forecast_inputs(&db, None, now, &off));
        assert!((payload.consumption_tomorrow_kwh - 11.7).abs() < 1e-6);
        assert_eq!(payload.consumption_excluded_above_kwh, 0.0);
    }

    /// Issue #404: a plan of a window under way asks for the current hour
    /// too, or the minutes to the next hour aren't in it at all. Every
    /// other caller keeps the forward-only series.
    #[test]
    fn the_series_can_start_at_the_current_hour() {
        let db = test_db();
        let now = local_dt(2025, 6, 15, 3, 5);
        seed_full_forecast_state(&db, now);
        let settings = five_kwp_settings();
        let snap = battery_snapshot();
        let hour_start = local_dt(2025, 6, 15, 3, 0).timestamp();
        let mut inputs = full_forecast_inputs(&db, Some(&snap), now, &settings);
        let forward = build_forecast_payload(&inputs);
        assert_eq!(
            forward.solar.first().map(|h| h.timestamp),
            Some(hour_start + 3600)
        );
        inputs.include_current_hour = true;
        let from_now = build_forecast_payload(&inputs);
        assert_eq!(
            from_now.solar.first().map(|h| h.timestamp),
            Some(hour_start)
        );
        assert_eq!(from_now.solar.len(), forward.solar.len() + 1);
        let battery = from_now.battery.expect("projection");
        assert_eq!(battery.hours.len(), from_now.solar.len());
        // Still now's forecast: not flagged as fetched in the future.
        assert!(!from_now
            .status
            .contains(&"forecast_data_future".to_string()));
    }

    /// Issue #359: the plan the API serves and the automation applies
    /// follows the configured strategy.
    #[test]
    fn plan_follows_the_configured_strategy() {
        use crate::forecast::planner::PlanRecommendation;
        let db = test_db();
        let now = local_dt(2025, 1, 15, 20, 0);
        seed_full_forecast_state(&db, now);
        // Overcast: no solar at all, so the battery runs down overnight.
        let now_ts = now.timestamp();
        let hour_start = now_ts - now_ts.rem_euclid(3600);
        for h in 0..72i64 {
            db.insert_forecast_values(&[ForecastValueRow {
                timestamp: hour_start + h * 3600,
                variable: "shortwave_radiation".to_string(),
                value: 0.0,
                source: "open-meteo".to_string(),
                fetched_at: now_ts,
            }])
            .unwrap();
        }
        let slot = |start: &str, end: &str, rate: f64| crate::settings::TariffSlot {
            start: start.to_string(),
            end: end.to_string(),
            rate,
        };
        let mut settings = five_kwp_settings();
        settings.import_tariff_config = Some(crate::settings::TariffConfig {
            slots: vec![slot("00:00", "05:00", 0.07), slot("05:00", "23:59", 0.27)],
        });
        let snap = battery_snapshot();
        let payload =
            build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));

        let default_plan = crate::server::api::compute_plan_recommendation(
            &payload,
            &settings,
            Some(&snap),
            now_ts,
        );
        assert!(
            matches!(default_plan, PlanRecommendation::Charge { .. }),
            "{default_plan:?}"
        );

        settings.forecast_plan_strategy = crate::settings::PlanStrategy::HoldWindow;
        let hold_plan = crate::server::api::compute_plan_recommendation(
            &payload,
            &settings,
            Some(&snap),
            now_ts,
        );
        assert!(
            matches!(hold_plan, PlanRecommendation::ChargeAndHold { .. }),
            "{hold_plan:?}"
        );

        settings.forecast_plan_strategy = crate::settings::PlanStrategy::Cheapest;
        let cheapest_plan = crate::server::api::compute_plan_recommendation(
            &payload,
            &settings,
            Some(&snap),
            now_ts,
        );
        assert!(
            matches!(
                cheapest_plan,
                PlanRecommendation::ChargeAndHold {
                    strategy: crate::settings::PlanStrategy::Cheapest,
                    ..
                }
            ),
            "{cheapest_plan:?}"
        );
    }

    /// Issue #483: the spread advice is only worked out with the setting on,
    /// never changes the plan or its export advice, and stands down where the
    /// limit can't reach the battery.
    #[test]
    fn spread_advice_rides_the_plan_only_when_switched_on() {
        use crate::forecast::planner::SpreadAdvice;
        let db = test_db();
        let now = local_dt(2025, 1, 15, 20, 0);
        seed_full_forecast_state(&db, now);
        let now_ts = now.timestamp();
        let hour_start = now_ts - now_ts.rem_euclid(3600);
        for h in 0..72i64 {
            db.insert_forecast_values(&[ForecastValueRow {
                timestamp: hour_start + h * 3600,
                variable: "shortwave_radiation".to_string(),
                value: 0.0,
                source: "open-meteo".to_string(),
                fetched_at: now_ts,
            }])
            .unwrap();
        }
        let slot = |start: &str, end: &str, rate: f64| crate::settings::TariffSlot {
            start: start.to_string(),
            end: end.to_string(),
            rate,
        };
        let mut settings = five_kwp_settings();
        settings.import_tariff_config = Some(crate::settings::TariffConfig {
            slots: vec![slot("00:00", "05:00", 0.07), slot("05:00", "23:59", 0.27)],
        });
        let snap = battery_snapshot();
        let payload =
            build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));

        let off =
            crate::server::api::compute_full_plan_advice(&payload, &settings, Some(&snap), now_ts);
        assert!(off.2.is_none(), "{:?}", off.2);

        settings.forecast_plan_spread_charge = true;
        let on =
            crate::server::api::compute_full_plan_advice(&payload, &settings, Some(&snap), now_ts);
        assert_eq!(format!("{:?}", on.0), format!("{:?}", off.0));
        assert_eq!(format!("{:?}", on.1), format!("{:?}", off.1));
        // Overcast all day: the plan asks for more than the battery holds,
        // so its slot spans the window, but full power fills the battery in
        // about an hour and a half of it, so a gentler charge to 100% fits.
        assert!(
            matches!(
                on.2,
                Some(SpreadAdvice::Spread {
                    target_soc_pct: 100,
                    ..
                })
            ),
            "{:?}",
            on.2
        );
        // While Adaptive Charge owns the limit, the advice says so.
        settings.adaptive_charge_enabled = true;
        let adaptive =
            crate::server::api::compute_full_plan_advice(&payload, &settings, Some(&snap), now_ts);
        assert_eq!(format!("{:?}", adaptive.0), format!("{:?}", off.0));
        assert_eq!(
            adaptive.2,
            Some(SpreadAdvice::FullRate(
                crate::forecast::planner::SpreadSkip::AdaptiveCharge
            ))
        );
        settings.adaptive_charge_enabled = false;

        // A Gateway's battery writes don't reach the battery: no advice.
        let gateway = InverterSnapshot {
            device_type: crate::inverter::model::DeviceType::Gateway,
            ..battery_snapshot()
        };
        let gw = crate::server::api::compute_full_plan_advice(
            &payload,
            &settings,
            Some(&gateway),
            now_ts,
        );
        assert!(gw.2.is_none(), "{:?}", gw.2);
        // Without a live snapshot (or its charge rating) to size the
        // register's steps from, the card says why rather than nothing.
        let unrated = Some(SpreadAdvice::FullRate(
            crate::forecast::planner::SpreadSkip::NoChargeRating,
        ));
        let none = crate::server::api::compute_full_plan_advice(&payload, &settings, None, now_ts);
        assert_eq!(none.2, unrated);
        let zero = InverterSnapshot {
            max_battery_power_w: 0,
            ..battery_snapshot()
        };
        let zero =
            crate::server::api::compute_full_plan_advice(&payload, &settings, Some(&zero), now_ts);
        assert_eq!(zero.2, unrated);
    }

    /// Issue #359 review: the export advice must see a hold plan's charge,
    /// or it can sell into the very hours the battery is being charged.
    #[test]
    fn export_advice_respects_a_hold_plan_charge() {
        use crate::forecast::planner::ExportAdvice;
        let db = test_db();
        let now = local_dt(2025, 1, 15, 20, 0);
        seed_full_forecast_state(&db, now);
        let now_ts = now.timestamp();
        let hour_start = now_ts - now_ts.rem_euclid(3600);
        for h in 0..72i64 {
            db.insert_forecast_values(&[ForecastValueRow {
                timestamp: hour_start + h * 3600,
                variable: "shortwave_radiation".to_string(),
                value: 0.0,
                source: "open-meteo".to_string(),
                fetched_at: now_ts,
            }])
            .unwrap();
        }
        let slot = |start: &str, end: &str, rate: f64| crate::settings::TariffSlot {
            start: start.to_string(),
            end: end.to_string(),
            rate,
        };
        let mut settings = five_kwp_settings();
        settings.import_tariff_config = Some(crate::settings::TariffConfig {
            slots: vec![slot("00:00", "05:00", 0.07), slot("05:00", "23:59", 0.27)],
        });
        // The best export window, 23:00–01:00, runs into the cheap charging
        // hours that start at midnight.
        settings.export_tariff_config = Some(crate::settings::TariffConfig {
            slots: vec![
                slot("00:00", "01:00", 0.40),
                slot("01:00", "23:00", 0.05),
                slot("23:00", "23:59", 0.40),
            ],
        });
        let snap = battery_snapshot();
        let payload =
            build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));
        for strategy in [
            crate::settings::PlanStrategy::MinSoc,
            crate::settings::PlanStrategy::HoldWindow,
        ] {
            settings.forecast_plan_strategy = strategy;
            let (_, export, _) = crate::server::api::compute_full_plan_advice(
                &payload,
                &settings,
                Some(&snap),
                now_ts,
            );
            match export {
                Some(ExportAdvice::NoExport { reason }) => assert!(
                    reason.contains("overlaps the planned charge"),
                    "{strategy:?}: {reason}"
                ),
                other => panic!("{strategy:?}: expected an overlap refusal, got {other:?}"),
            }
        }
    }

    /// Issue #541: on a Gen 1 with 4xx firmware the export floor is built on
    /// the Battery Cutoff, in either order: the same floor a model whose
    /// Minimum SOC works gets with its reserve at the cutoff.
    #[test]
    fn the_export_back_stop_floor_builds_on_the_cutoff_where_the_firmware_ignores_the_reserve() {
        let db = test_db();
        let now = local_dt(2025, 1, 15, 20, 0);
        seed_full_forecast_state(&db, now);
        let now_ts = now.timestamp();
        let slot = |start: &str, end: &str, rate: f64| crate::settings::TariffSlot {
            start: start.to_string(),
            end: end.to_string(),
            rate,
        };
        let mut settings = five_kwp_settings();
        settings.forecast_min_soc_pct = 0.0;
        settings.import_tariff_config = Some(crate::settings::TariffConfig {
            slots: vec![slot("00:00", "05:00", 0.07), slot("05:00", "23:59", 0.27)],
        });
        let floor = |snap: &InverterSnapshot| {
            let payload =
                build_forecast_payload(&full_forecast_inputs(&db, Some(snap), now, &settings));
            crate::server::api::export_backstop_floor(
                &payload,
                &settings,
                Some(snap),
                now_ts,
                now_ts + 2 * 3600,
            )
            .expect("a floor")
        };
        let plain = |reserve: u8| InverterSnapshot {
            battery_reserve: reserve,
            ..battery_snapshot()
        };
        let cutoff_model = |reserve: u8, cutoff: u8| InverterSnapshot {
            device_type: crate::inverter::model::DeviceType::Gen1Hybrid,
            supports_battery_cutoff: true,
            battery_reserve: reserve,
            battery_cutoff: Some(cutoff),
            ..battery_snapshot()
        };
        let (at_10, at_40) = (floor(&plain(10)), floor(&plain(40)));
        assert!(at_40 > at_10 + 20.0, "{at_10} vs {at_40}");
        assert!((floor(&cutoff_model(10, 40)) - at_40).abs() < 1e-9);
        assert!((floor(&cutoff_model(40, 10)) - at_10).abs() < 1e-9);
        // Without the control, HR 114 changes nothing.
        let ignored = InverterSnapshot {
            battery_cutoff: Some(40),
            ..plain(10)
        };
        assert!((floor(&ignored) - at_10).abs() < 1e-9);
    }

    /// Issue #407: the floor a booked export is held to comes from the same
    /// context as the Planner's advice, and says nothing when the forecast
    /// can't.
    #[test]
    fn the_export_back_stop_floor_covers_the_house_to_the_cheap_window() {
        let db = test_db();
        let now = local_dt(2025, 1, 15, 20, 0);
        seed_full_forecast_state(&db, now);
        let now_ts = now.timestamp();
        let slot = |start: &str, end: &str, rate: f64| crate::settings::TariffSlot {
            start: start.to_string(),
            end: end.to_string(),
            rate,
        };
        let mut settings = five_kwp_settings();
        settings.forecast_min_soc_pct = 20.0;
        settings.import_tariff_config = Some(crate::settings::TariffConfig {
            slots: vec![slot("00:00", "05:00", 0.07), slot("05:00", "23:59", 0.27)],
        });
        let snap = battery_snapshot();
        let payload =
            build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));
        let end_ts = now_ts + 2 * 3600;
        let floor = |payload: &ForecastPayload, settings: &crate::settings::Settings, end| {
            crate::server::api::export_backstop_floor(payload, settings, Some(&snap), now_ts, end)
        };
        // The planner minimum only ever lifts the floor.
        let with_minimum = floor(&payload, &settings, end_ts).expect("a floor");
        settings.forecast_min_soc_pct = 0.0;
        let sufficient = floor(&payload, &settings, end_ts).expect("a floor");
        assert_eq!(with_minimum, sufficient.max(20.0));
        // With no minimum to hide it, the floor is the 1 point reserve margin
        // plus what the evening needs plus the margin: above the bare reserve.
        let reserve = simulate::modelled_reserve(f64::from(snap.battery_reserve));
        assert!(
            sufficient >= reserve + export_floor::BACKSTOP_MARGIN_PCT && sufficient < 90.0,
            "{sufficient}"
        );
        // A thin profile keeps back exactly the wider margin on top.
        let mut thin = payload.clone();
        thin.consumption_sufficient = false;
        let thin_floor = floor(&thin, &settings, end_ts).expect("a floor");
        let wider = export_floor::THIN_HISTORY_MARGIN_PCT - export_floor::BACKSTOP_MARGIN_PCT;
        assert!(
            (thin_floor - sufficient - wider).abs() < 1e-9,
            "{thin_floor} vs {sufficient}"
        );
        // An export ending later has less of the evening left to cover.
        let later = floor(&payload, &settings, now_ts + 3 * 3600).expect("a floor");
        assert!(later <= sufficient + 1e-9, "{later} vs {sufficient}");
        // Beyond the forecast nothing is known.
        assert_eq!(floor(&payload, &settings, now_ts + 400 * 3600), None);
        // No import tariff, no cheap window to hold the house to.
        let mut no_tariff = settings.clone();
        no_tariff.import_tariff_config = None;
        assert_eq!(floor(&payload, &no_tariff, end_ts), None);
        // A stale forecast says nothing either.
        let mut stale = payload.clone();
        stale.status.push("forecast_stale".to_string());
        assert_eq!(floor(&stale, &settings, end_ts), None);
    }

    /// Issue #359: the cheapest strategy is fed the forecast's low solar band
    /// and the export tariff through the API path. With the sun doubtful it
    /// charges further than the same night's hold plan, and a rich export
    /// tariff changes the answer again.
    #[test]
    fn cheapest_strategy_is_fed_the_low_solar_band_and_the_export_tariff() {
        use crate::forecast::planner::PlanRecommendation;
        let target = |plan: PlanRecommendation| match plan {
            PlanRecommendation::ChargeAndHold { target_soc_pct, .. } => target_soc_pct,
            other => panic!("expected ChargeAndHold, got {other:?}"),
        };
        let now = local_dt(2025, 1, 15, 20, 0);
        let now_ts = now.timestamp();
        let hour_start = now_ts - now_ts.rem_euclid(3600);
        let db = test_db();
        seed_full_forecast_state(&db, now);
        // Real but modest winter sun by day, none at night.
        for h in 0..72i64 {
            let ts = hour_start + h * 3600;
            let local_hour = chrono::DateTime::from_timestamp(ts, 0)
                .unwrap()
                .with_timezone(&Local)
                .hour();
            db.insert_forecast_values(&[ForecastValueRow {
                timestamp: ts,
                variable: "shortwave_radiation".to_string(),
                value: if (9..=15).contains(&local_hour) {
                    300.0
                } else {
                    0.0
                },
                source: "open-meteo".to_string(),
                fetched_at: now_ts,
            }])
            .unwrap();
        }
        let slot = |start: &str, end: &str, rate: f64| crate::settings::TariffSlot {
            start: start.to_string(),
            end: end.to_string(),
            rate,
        };
        let mut settings = five_kwp_settings();
        settings.import_tariff_config = Some(crate::settings::TariffConfig {
            slots: vec![slot("00:00", "05:00", 0.07), slot("05:00", "23:59", 0.27)],
        });
        let snap = battery_snapshot();
        let payload =
            build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));
        assert!(
            payload.solar.iter().any(|s| s.band_low < s.kwh),
            "the fixture needs a low band below the median"
        );

        settings.forecast_plan_strategy = crate::settings::PlanStrategy::HoldWindow;
        let hold = target(crate::server::api::compute_plan_recommendation(
            &payload,
            &settings,
            Some(&snap),
            now_ts,
        ));
        settings.forecast_plan_strategy = crate::settings::PlanStrategy::Cheapest;
        let unpaid = target(crate::server::api::compute_plan_recommendation(
            &payload,
            &settings,
            Some(&snap),
            now_ts,
        ));
        assert!(unpaid > hold, "cheapest {unpaid} vs hold {hold}");

        settings.export_tariff_config = Some(crate::settings::TariffConfig {
            slots: vec![slot("00:00", "23:59", 0.60)],
        });
        let paid = target(crate::server::api::compute_plan_recommendation(
            &payload,
            &settings,
            Some(&snap),
            now_ts,
        ));
        assert_ne!(paid, unpaid, "the export tariff must reach the planner");
    }

    /// Issue #479: the plan models the battery stopping a point above its
    /// reserve, but still names the inverter's own reserve.
    #[test]
    fn the_plan_names_the_inverters_reserve_not_the_modelled_floor() {
        let rationale = overnight_plan_rationale(|snap| snap.battery_reserve = 4);
        assert!(rationale.contains("its 4% reserve"), "{rationale}");
    }

    /// Issue #541: on a Gen 1 with 4xx firmware the Planner plans against the
    /// Battery Cutoff, where the battery really stops, not Minimum SOC, and
    /// calls it that, so it doesn't contradict the Control page's 16%.
    #[test]
    fn the_plan_uses_the_cutoff_where_the_firmware_ignores_the_reserve() {
        let rationale = overnight_plan_rationale(|snap| {
            snap.device_type = crate::inverter::model::DeviceType::Gen1Hybrid;
            snap.supports_battery_cutoff = true;
            snap.battery_reserve = 16;
            snap.battery_cutoff = Some(4);
        });
        assert!(rationale.contains("its 4% Battery Cutoff"), "{rationale}");
        assert!(!rationale.contains("reserve"), "{rationale}");
        // Elsewhere HR 114 is ignored.
        let rationale = overnight_plan_rationale(|snap| {
            snap.battery_reserve = 4;
            snap.battery_cutoff = Some(16);
        });
        assert!(rationale.contains("its 4% reserve"), "{rationale}");
    }

    /// Issue #541: with no live capacity the Planner takes the floor from the
    /// payload, which is already the cutoff, so it names it from there too.
    #[test]
    fn the_plan_names_the_cutoff_when_it_takes_the_floor_from_the_payload() {
        let cutoff_model = |snap: &mut InverterSnapshot| {
            snap.device_type = crate::inverter::model::DeviceType::Gen1Hybrid;
            snap.supports_battery_cutoff = true;
            snap.battery_reserve = 16;
            snap.battery_cutoff = Some(4);
        };
        let no_capacity = |snap: &mut InverterSnapshot| snap.battery_capacity_kwh = 0.0;
        let rationale = overnight_plan_rationale_with(cutoff_model, no_capacity);
        assert!(rationale.contains("its 4% Battery Cutoff"), "{rationale}");
        // A model whose reserve works stays the reserve.
        let rationale = overnight_plan_rationale_with(|snap| snap.battery_reserve = 4, no_capacity);
        assert!(rationale.contains("its 4% reserve"), "{rationale}");
    }

    /// The rationale of a Min SOC plan for a dark night from 25%, with
    /// `set_floor` applied to the snapshot.
    fn overnight_plan_rationale(set_floor: impl FnOnce(&mut InverterSnapshot)) -> String {
        overnight_plan_rationale_with(set_floor, |_| {})
    }

    /// [`overnight_plan_rationale`], with `at_plan` applied to the snapshot
    /// the Planner sees after the payload was built from it.
    fn overnight_plan_rationale_with(
        set_floor: impl FnOnce(&mut InverterSnapshot),
        at_plan: impl FnOnce(&mut InverterSnapshot),
    ) -> String {
        use crate::forecast::planner::PlanRecommendation;
        let now = local_dt(2025, 1, 15, 20, 0);
        let now_ts = now.timestamp();
        let db = test_db();
        seed_full_forecast_state(&db, now);
        // No sun overnight, so the battery runs down to its floor.
        let hour_start = now_ts - now_ts.rem_euclid(3600);
        for h in 0..72i64 {
            db.insert_forecast_values(&[ForecastValueRow {
                timestamp: hour_start + h * 3600,
                variable: "shortwave_radiation".to_string(),
                value: 0.0,
                source: "open-meteo".to_string(),
                fetched_at: now_ts,
            }])
            .unwrap();
        }
        let slot = |start: &str, end: &str, rate: f64| crate::settings::TariffSlot {
            start: start.to_string(),
            end: end.to_string(),
            rate,
        };
        let mut settings = five_kwp_settings();
        settings.import_tariff_config = Some(crate::settings::TariffConfig {
            slots: vec![slot("00:00", "05:00", 0.07), slot("05:00", "23:59", 0.27)],
        });
        settings.forecast_min_soc_pct = 4.0;
        settings.forecast_plan_strategy = crate::settings::PlanStrategy::MinSoc;
        let mut snap = battery_snapshot();
        snap.soc = 25;
        set_floor(&mut snap);
        let payload =
            build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));
        at_plan(&mut snap);
        match crate::server::api::compute_plan_recommendation(
            &payload,
            &settings,
            Some(&snap),
            now_ts,
        ) {
            PlanRecommendation::ChargeAndHold { rationale, .. }
            | PlanRecommendation::Charge { rationale, .. } => rationale,
            other => panic!("expected a charge, got {other:?}"),
        }
    }

    #[test]
    fn payload_builds_full_forecast() {
        let db = test_db();
        let now = local_dt(2025, 6, 15, 12, 0);
        seed_full_forecast_state(&db, now);
        let snap = battery_snapshot();
        let settings = five_kwp_settings();
        let payload =
            build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));

        assert!(payload.status.is_empty(), "status = {:?}", payload.status);
        assert_eq!(payload.performance_ratio, Some(0.8));
        assert_eq!(payload.performance_ratio_days, Some(12));
        // 500 W/m² × 5 kWp × 0.8 = 2 kWh/h → tomorrow = 24 × 2 = 48.
        assert!(
            (payload.solar_tomorrow_kwh - 48.0).abs() < 0.01,
            "tomorrow = {}",
            payload.solar_tomorrow_kwh
        );
        assert!(payload.solar_today_remaining_kwh > 0.0);
        assert_eq!(payload.consumption_weekday.len(), 24);
        assert_eq!(payload.consumption_weekend.len(), 24);
        assert!(payload.consumption_sufficient);
        assert_eq!(payload.consumption_days_observed, 7);
        assert!((payload.consumption_tomorrow_kwh - 12.0).abs() < 0.01);

        // Battery: surplus 1.5 kWh/h charges the 10 kWh pack from 50% to
        // full within the first hours; every later hour exports 1.5.
        let battery = payload.battery.as_ref().expect("battery projection");
        assert!((battery.start_soc_pct - 50.0).abs() < 1e-9);
        assert!((battery.reserve_soc_pct - 10.0).abs() < 1e-9);
        assert!((battery.end_soc_pct - 100.0).abs() < 1e-9);
        assert!(payload.import_tomorrow_kwh.abs() < 1e-9);
        assert!((payload.export_tomorrow_kwh - 36.0).abs() < 0.1);
    }

    #[test]
    fn payload_prorates_the_current_solar_hour() {
        let db = test_db();
        let hour_start = local_dt(2025, 6, 15, 12, 0);
        let now = hour_start + chrono::Duration::minutes(30);
        // A dark next hour is stored too, so the forecast hasn't run out.
        for (ts, value) in [
            (hour_start.timestamp(), 1000.0),
            (hour_start.timestamp() + 3600, 0.0),
        ] {
            db.insert_forecast_values(&[ForecastValueRow {
                timestamp: ts,
                variable: "shortwave_radiation".to_string(),
                value,
                source: "open-meteo".to_string(),
                fetched_at: now.timestamp(),
            }])
            .unwrap();
        }
        db.set_meta_value(META_FORECAST_PR, "1.0").unwrap();

        let settings = Settings {
            pv1_rated_kw: 1.0,
            ..Settings::default()
        };
        let payload = build_forecast_payload(&full_forecast_inputs(&db, None, now, &settings));

        // The current forecast hour is 1 kWh in total, but only its final
        // 30 minutes remain.
        assert!((payload.solar_today_remaining_kwh - 0.5).abs() < 1e-9);
    }

    #[test]
    fn payload_reports_forecast_freshness_and_suppresses_stale_plan() {
        let db = test_db();
        let now = local_dt(2025, 6, 15, 12, 0);
        let now_ts = now.timestamp();
        let settings = five_kwp_settings();

        db.insert_forecast_values(&[ForecastValueRow {
            timestamp: now_ts + 3600,
            variable: "shortwave_radiation".to_string(),
            value: 500.0,
            source: "open-meteo".to_string(),
            fetched_at: now_ts - 3600,
        }])
        .unwrap();
        let fresh = build_forecast_payload(&full_forecast_inputs(&db, None, now, &settings));
        assert_eq!(fresh.forecast_fetched_at, Some(now_ts - 3600));
        assert_eq!(fresh.forecast_age_seconds, Some(3600));
        assert!(!fresh.status.contains(&"forecast_stale".to_string()));
        assert!(!fresh.status.contains(&"forecast_data_future".to_string()));

        let stale_at = now_ts - SOLAR_FORECAST_MAX_AGE_SECS - 1;
        db.insert_forecast_values(&[ForecastValueRow {
            timestamp: now_ts + 3600,
            variable: "shortwave_radiation".to_string(),
            value: 500.0,
            source: "open-meteo".to_string(),
            fetched_at: stale_at,
        }])
        .unwrap();
        let stale = build_forecast_payload(&full_forecast_inputs(&db, None, now, &settings));
        assert_eq!(stale.forecast_fetched_at, Some(stale_at));
        assert_eq!(
            stale.forecast_age_seconds,
            Some(SOLAR_FORECAST_MAX_AGE_SECS + 1)
        );
        assert!(stale.status.contains(&"forecast_stale".to_string()));

        let future_at = now_ts + 3600;
        db.insert_forecast_values(&[ForecastValueRow {
            timestamp: now_ts + 3600,
            variable: "shortwave_radiation".to_string(),
            value: 500.0,
            source: "open-meteo".to_string(),
            fetched_at: future_at,
        }])
        .unwrap();
        let future = build_forecast_payload(&full_forecast_inputs(&db, None, now, &settings));
        assert_eq!(future.forecast_fetched_at, Some(future_at));
        assert_eq!(future.forecast_age_seconds, Some(-3600));
        assert!(future.status.contains(&"forecast_data_future".to_string()));

        let mut full_settings = five_kwp_settings();
        full_settings.import_tariff_config = Some(crate::settings::TariffConfig {
            slots: vec![
                crate::settings::TariffSlot {
                    start: "00:00".to_string(),
                    end: "02:00".to_string(),
                    rate: 0.10,
                },
                crate::settings::TariffSlot {
                    start: "02:00".to_string(),
                    end: "23:59".to_string(),
                    rate: 0.25,
                },
            ],
        });
        seed_full_forecast_state(&db, now);
        let current = build_forecast_payload(&full_forecast_inputs(
            &db,
            Some(&battery_snapshot()),
            now,
            &full_settings,
        ));
        assert!(!matches!(
            crate::server::api::compute_plan_recommendation(
                &current,
                &full_settings,
                Some(&battery_snapshot()),
                now_ts,
            ),
            crate::forecast::planner::PlanRecommendation::NoPlan { .. }
        ));

        let stale_at = now_ts - SOLAR_FORECAST_MAX_AGE_SECS - 1;
        let hour_start = now_ts - now_ts.rem_euclid(3600);
        for h in 0..72i64 {
            db.insert_forecast_values(&[ForecastValueRow {
                timestamp: hour_start + h * 3600,
                variable: "shortwave_radiation".to_string(),
                value: 500.0,
                source: "open-meteo".to_string(),
                fetched_at: stale_at,
            }])
            .unwrap();
        }
        let stale_full = build_forecast_payload(&full_forecast_inputs(
            &db,
            Some(&battery_snapshot()),
            now,
            &full_settings,
        ));
        assert!(stale_full.status.contains(&"forecast_stale".to_string()));
        // A stale forecast plans as a day without sun (issue #483).
        assert!(!matches!(
            crate::server::api::compute_plan_recommendation(
                &stale_full,
                &full_settings,
                Some(&battery_snapshot()),
                now_ts,
            ),
            crate::forecast::planner::PlanRecommendation::NoPlan { .. }
        ));
    }

    /// Cosy's three cheap periods, planned one by one (issue #453), with a
    /// minimum high enough that the evening needs a charge.
    fn cosy_every_window_settings() -> Settings {
        let slot = |start: &str, end: &str, rate: f64| crate::settings::TariffSlot {
            start: start.to_string(),
            end: end.to_string(),
            rate,
        };
        let mut settings = five_kwp_settings();
        settings.forecast_min_soc_pct = 30.0;
        settings.forecast_plan_every_cheap_window = true;
        settings.import_tariff_config = Some(crate::settings::TariffConfig {
            slots: vec![
                slot("00:00", "04:00", 0.27),
                slot("04:00", "07:00", 0.13),
                slot("07:00", "13:00", 0.27),
                slot("13:00", "16:00", 0.13),
                slot("16:00", "22:00", 0.27),
                slot("22:00", "23:59", 0.13),
            ],
        });
        settings
    }

    /// 72 hours of radiation from the current hour, all fetched at once.
    fn store_radiation(db: &HistoryDb, now: DateTime<Local>, value: f64, fetched_at: i64) {
        let now_ts = now.timestamp();
        let hour_start = now_ts - now_ts.rem_euclid(3600);
        for h in 0..72i64 {
            db.insert_forecast_values(&[ForecastValueRow {
                timestamp: hour_start + h * 3600,
                variable: "shortwave_radiation".to_string(),
                value,
                source: "open-meteo".to_string(),
                fetched_at,
            }])
            .unwrap();
        }
    }

    fn assert_sunless(payload: &ForecastPayload, now: DateTime<Local>, first_ts: i64) {
        assert!(
            payload.status.contains(&"solar_assumed_zero".to_string()),
            "{:?}",
            payload.status
        );
        let end = now.timestamp() + 72 * 3600;
        let expected: Vec<i64> = (0..)
            .map(|h| first_ts + h * 3600)
            .take_while(|ts| *ts < end)
            .collect();
        assert_eq!(
            payload
                .solar
                .iter()
                .map(|h| h.timestamp)
                .collect::<Vec<_>>(),
            expected
        );
        assert!(payload
            .solar
            .iter()
            .all(|h| h.kwh == 0.0 && h.band_low == 0.0 && h.band_high == 0.0));
        assert_eq!(payload.solar_today_remaining_kwh, 0.0);
        assert_eq!(payload.solar_tomorrow_kwh, 0.0);
    }

    /// Issue #483: two days without internet left the solar forecast out of
    /// date, the Planner refused to plan, and the inverter kept repeating its
    /// last slot while Cosy's other cheap periods went unplanned. An out-of-date
    /// forecast now plans exactly as a fresh forecast of no sun would, and the
    /// export advice and back-stop floor still say nothing.
    #[test]
    fn a_stale_forecast_plans_every_cheap_window_as_a_day_without_sun() {
        use crate::forecast::planner::{ExportAdvice, PlanRecommendation};
        let db = test_db();
        let now = local_dt(2025, 1, 15, 20, 0);
        let now_ts = now.timestamp();
        seed_full_forecast_state(&db, now);
        let settings = cosy_every_window_settings();
        let snap = battery_snapshot();
        let plan_for = |payload: &ForecastPayload| {
            crate::server::api::compute_full_plan_advice(payload, &settings, Some(&snap), now_ts)
        };

        // What a fresh forecast of no sun plans: a charge before 22:00's period.
        store_radiation(&db, now, 0.0, now_ts);
        let sunless =
            build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));
        assert!(!sunless.status.contains(&"solar_assumed_zero".to_string()));
        let (sunless_plan, _, _) = plan_for(&sunless);
        assert!(
            matches!(
                sunless_plan,
                PlanRecommendation::Charge { .. } | PlanRecommendation::ChargeAndHold { .. }
            ),
            "{sunless_plan:?}"
        );

        // A sunny forecast, fetched just over six hours ago.
        store_radiation(&db, now, 500.0, now_ts - SOLAR_FORECAST_MAX_AGE_SECS - 1);
        let stale = build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));
        assert!(stale.status.contains(&"forecast_stale".to_string()));
        assert_sunless(&stale, now, now_ts);
        assert_eq!(stale.battery, sunless.battery);
        let (plan, export, _) = plan_for(&stale);
        assert_eq!(plan, sunless_plan);
        match export {
            Some(ExportAdvice::NoExport { reason }) => {
                assert!(reason.contains("no up-to-date solar forecast"), "{reason}")
            }
            other => panic!("expected no export on a stale forecast, got {other:?}"),
        }
        assert_eq!(
            crate::server::api::export_backstop_floor(
                &stale,
                &settings,
                Some(&snap),
                now_ts,
                now_ts + 3600
            ),
            None
        );

        // A fetch time in the future is a clock problem: still no plan.
        store_radiation(&db, now, 500.0, now_ts + 3600);
        let future =
            build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));
        assert!(future.status.contains(&"forecast_data_future".to_string()));
        assert!(!future.status.contains(&"solar_assumed_zero".to_string()));
        assert!(matches!(
            plan_for(&future).0,
            PlanRecommendation::NoPlan { .. }
        ));
    }

    /// Issue #483: once an outage outlasts the stored days there is no
    /// forecast at all; with weather on, that too plans as a day without sun.
    /// With weather off or no location nothing changes.
    #[test]
    fn a_forecast_that_has_run_out_plans_as_a_day_without_sun() {
        let now = local_dt(2025, 1, 15, 20, 0);
        let now_ts = now.timestamp();
        let settings = cosy_every_window_settings();
        let snap = battery_snapshot();

        let fresh_db = test_db();
        seed_full_forecast_state(&fresh_db, now);
        store_radiation(&fresh_db, now, 0.0, now_ts);
        let sunless = build_forecast_payload(&full_forecast_inputs(
            &fresh_db,
            Some(&snap),
            now,
            &settings,
        ));

        let empty_db = test_db();
        seed_consumption_history(&empty_db, now);
        let run_out = build_forecast_payload(&full_forecast_inputs(
            &empty_db,
            Some(&snap),
            now,
            &settings,
        ));
        assert!(run_out.status.contains(&"no_forecast_data".to_string()));
        assert_sunless(&run_out, now, now_ts);
        assert_eq!(run_out.battery, sunless.battery);
        assert_eq!(
            crate::server::api::compute_plan_recommendation(
                &run_out,
                &settings,
                Some(&snap),
                now_ts
            ),
            crate::server::api::compute_plan_recommendation(
                &sunless,
                &settings,
                Some(&snap),
                now_ts
            ),
        );

        // Weather turned off with a sunny forecast still stored: once it is
        // out of date there's no plan, as before, rather than a sunless one.
        let off_db = test_db();
        seed_full_forecast_state(&off_db, now);
        store_radiation(
            &off_db,
            now,
            500.0,
            now_ts - SOLAR_FORECAST_MAX_AGE_SECS - 1,
        );
        let off = build_forecast_payload(&ForecastInputs {
            weather_enabled: false,
            ..full_forecast_inputs(&off_db, Some(&snap), now, &settings)
        });
        assert!(off.status.contains(&"forecast_stale".to_string()));
        assert!(!off.status.contains(&"solar_assumed_zero".to_string()));
        assert!(matches!(
            crate::server::api::compute_plan_recommendation(&off, &settings, Some(&snap), now_ts),
            crate::forecast::planner::PlanRecommendation::NoPlan { .. }
        ));

        for (enabled, coords) in [(false, Some((51.5, -0.13))), (true, None)] {
            let inputs = ForecastInputs {
                weather_enabled: enabled,
                weather_coords: coords,
                ..full_forecast_inputs(&empty_db, Some(&snap), now, &settings)
            };
            let payload = build_forecast_payload(&inputs);
            assert!(payload.solar.is_empty(), "{enabled} {coords:?}");
            assert!(!payload.status.contains(&"solar_assumed_zero".to_string()));
            assert!(matches!(
                crate::server::api::compute_plan_recommendation(
                    &payload,
                    &settings,
                    Some(&snap),
                    now_ts
                ),
                crate::forecast::planner::PlanRecommendation::NoPlan { .. }
            ));
        }
    }

    /// The sunless hours start where the stored ones would: the next hour, or
    /// the current one when the plan asks for it (issue #404).
    #[test]
    fn sunless_hours_start_where_the_forecast_would() {
        let now = local_dt(2025, 1, 15, 20, 30);
        let hour_start = local_dt(2025, 1, 15, 20, 0).timestamp();
        let settings = cosy_every_window_settings();
        let db = test_db();
        for (include_current_hour, first) in [(false, hour_start + 3600), (true, hour_start)] {
            let inputs = ForecastInputs {
                include_current_hour,
                ..full_forecast_inputs(&db, None, now, &settings)
            };
            assert_sunless(&build_forecast_payload(&inputs), now, first);
        }
    }

    /// A failed fetch is tried again in 15 minutes, not 3 hours, so a forecast
    /// isn't left out of date long after the internet comes back (issue #483).
    /// A skipped one (weather off, no location) costs no network call, so it
    /// comes round as soon: turning weather on fetches within 15 minutes
    /// rather than planning without sun for up to 3 hours.
    #[test]
    fn a_failed_or_skipped_solar_fetch_comes_round_in_fifteen_minutes() {
        for outcome in [SolarFetch::Failed, SolarFetch::Skipped] {
            assert_eq!(
                outcome.next_fetch_in(),
                std::time::Duration::from_secs(15 * 60),
                "{outcome:?}"
            );
        }
        assert_eq!(
            SolarFetch::Stored.next_fetch_in(),
            SOLAR_FORECAST_FETCH_INTERVAL
        );
    }

    /// Issue #483: a forecast that couldn't be saved, or a reply with no hours
    /// ahead, leaves the stored one out of date, so it is retried soon too.
    #[tokio::test]
    async fn a_forecast_that_cannot_be_saved_counts_as_a_failed_fetch() {
        let now = local_dt(2025, 6, 15, 12, 0);
        let now_ts = now.timestamp();
        let ahead = SolarForecast {
            samples: vec![sample(now_ts + 3600, 400.0, None, None)],
            grid_lat: None,
            grid_lon: None,
        };
        let only_past = SolarForecast {
            samples: vec![sample(now_ts - 3600, 400.0, None, None)],
            grid_lat: None,
            grid_lon: None,
        };
        assert!(store_and_calibrate(&test_db(), 5.0, "open-meteo", now, &only_past).is_err());
        let broken = Arc::new(test_db());
        let poisoner = broken.clone();
        let _ = std::thread::spawn(move || poisoner.poison_connection_for_test()).join();
        assert!(store_and_calibrate(&broken, 5.0, "open-meteo", now, &ahead).is_err());
        assert!(store_and_calibrate(&test_db(), 5.0, "open-meteo", now, &ahead).is_ok());

        crate::test_util::with_isolated_config_dir_async(|| async {
            let (base_url, server) =
                spawn_forecast_http_server(vec![forecast_response_body(&ahead.samples)]).await;
            let db = Arc::new(test_db());
            let poisoner = db.clone();
            let _ = std::thread::spawn(move || poisoner.poison_connection_for_test()).join();
            let state = Arc::new(crate::inverter::poll::AppState::new());
            *state.history.lock().await = Some(db);
            state.weather.lock().await.config = WeatherConfig {
                enabled: true,
                latitude: Some(51.5),
                longitude: Some(-0.13),
                open_meteo_base_url: base_url,
                ..WeatherConfig::default()
            };
            assert_eq!(
                run_solar_forecast_fetch_at(state, now).await,
                SolarFetch::Failed
            );
            server.await.unwrap();
        })
        .await;
    }

    #[test]
    fn payload_reports_every_degradation_when_empty() {
        let db = test_db();
        let now = local_dt(2025, 6, 15, 12, 0);
        let settings = Settings::default();
        let inputs = ForecastInputs {
            db: Some(&db),
            settings: &settings,
            snapshot: None,
            weather_enabled: false,
            weather_coords: None,
            now,
            dispatches: &PlanningDispatches::default(),
            include_current_hour: false,
            timed_export_slots: &[],
        };
        let payload = build_forecast_payload(&inputs);
        for code in [
            "weather_disabled",
            "no_forecast_data",
            "calibrating",
            "insufficient_consumption_history",
            "no_snapshot",
        ] {
            assert!(payload.status.contains(&code.to_string()), "{code} missing");
        }
        assert!(payload.battery.is_none());
        assert!(payload.solar.is_empty());
    }

    #[test]
    fn payload_flags_calibrating_and_uses_fallback_pr() {
        let db = test_db();
        let now = local_dt(2025, 6, 15, 12, 0);
        // Radiation stored but no PR in meta (fresh install).
        let now_ts = now.timestamp();
        for h in 0..72i64 {
            db.insert_forecast_values(&[ForecastValueRow {
                timestamp: now_ts + h * 3600,
                variable: "shortwave_radiation".to_string(),
                value: 500.0,
                source: "open-meteo".to_string(),
                fetched_at: now_ts,
            }])
            .unwrap();
        }
        let snap = battery_snapshot();
        let settings = five_kwp_settings();
        let payload =
            build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));
        assert!(payload.status.contains(&"calibrating".to_string()));
        // Preliminary numbers still served, using the fallback PR.
        assert!((payload.solar_tomorrow_kwh - 45.0).abs() < 0.01);
    }

    #[test]
    fn payload_without_battery_capacity_omits_projection() {
        let db = test_db();
        let now = local_dt(2025, 6, 15, 12, 0);
        seed_full_forecast_state(&db, now);
        let mut snap = battery_snapshot();
        snap.battery_capacity_kwh = 0.0;
        let settings = five_kwp_settings();
        let payload =
            build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));
        assert!(payload.status.contains(&"no_battery_capacity".to_string()));
        assert!(payload.battery.is_none());
        // Solar and consumption still served.
        assert!((payload.solar_tomorrow_kwh - 48.0).abs() < 0.01);
    }

    #[test]
    fn payload_omits_projection_for_non_finite_battery_inputs() {
        let db = test_db();
        let now = local_dt(2025, 6, 15, 12, 0);
        seed_full_forecast_state(&db, now);
        let settings = five_kwp_settings();

        let mut snap = battery_snapshot();
        snap.battery_capacity_kwh = f32::NAN;
        let payload =
            build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));
        assert!(payload
            .status
            .contains(&"invalid_battery_configuration".to_string()));
        assert!(payload.battery.is_none());

        let mut snap = battery_snapshot();
        let mut settings = five_kwp_settings();
        settings.forecast_charge_efficiency = f64::NAN;
        let payload =
            build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));
        assert!(payload
            .status
            .contains(&"invalid_battery_configuration".to_string()));
        assert!(payload.battery.is_none());

        snap = battery_snapshot();
        settings = five_kwp_settings();
        settings.forecast_discharge_efficiency = f64::NAN;
        let payload =
            build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));
        assert!(payload
            .status
            .contains(&"invalid_battery_configuration".to_string()));
        assert!(payload.battery.is_none());
    }

    #[test]
    fn payload_omits_current_schedule_when_no_slot_enabled() {
        // Without enabled slots the schedule projection would duplicate
        // the Eco line — the payload must leave the field empty so the
        // UI hides it (issue #297).
        let db = test_db();
        let now = local_dt(2025, 6, 15, 12, 0);
        seed_full_forecast_state(&db, now);
        let snap = battery_snapshot();
        let settings = five_kwp_settings();
        let payload =
            build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));
        let battery = payload.battery.as_ref().expect("battery projection");
        assert!(battery.with_current_schedule.is_none());
    }

    #[test]
    fn payload_counts_hem_timed_export_windows_in_the_current_schedule() {
        // Outside its windows HEM leaves the inverter in Eco with the slots
        // cleared, so the snapshot alone shows no schedule; the Planner's
        // "with current schedule" line must still show the export coming.
        let db = test_db();
        let now = local_dt(2025, 6, 15, 12, 0);
        seed_full_forecast_state(&db, now);
        let snap = battery_snapshot();
        let settings = five_kwp_settings();
        let slots = [crate::inverter::model::ScheduleSlot {
            enabled: true,
            start_hour: 18,
            start_minute: 0,
            end_hour: 20,
            end_minute: 0,
            target_soc: 10,
        }];
        let mut inputs = full_forecast_inputs(&db, Some(&snap), now, &settings);
        inputs.timed_export_slots = &slots;
        let payload = build_forecast_payload(&inputs);
        let battery = payload.battery.as_ref().expect("battery projection");
        let with = battery
            .with_current_schedule
            .as_ref()
            .expect("the export is a schedule");
        let at = |series: &[(i64, f64)], hour: u32| {
            let ts = local_dt(2025, 6, 15, hour, 0).timestamp();
            series
                .iter()
                .find(|(t, _)| *t == ts)
                .map(|(_, soc)| *soc)
                .unwrap()
        };
        assert!(
            at(with, 19) < at(&battery.hours, 19) - 5.0,
            "the export drains it: {} vs Eco {}",
            at(with, 19),
            at(&battery.hours, 19)
        );
    }

    /// Issue #541: on 4xx firmware HEM ends an export at Minimum SOC or the
    /// Battery Cutoff, whichever is higher, so the schedule projection stops
    /// it there, while the night's Eco drain still runs on to the cutoff.
    #[test]
    fn a_timed_export_stops_at_the_higher_of_minimum_soc_and_the_cutoff() {
        let soc_late_in_slot = |supports_cutoff: bool, reserve: u8, cutoff: u8| {
            let db = test_db();
            let now = local_dt(2025, 6, 15, 12, 0);
            seed_midday_sun(&db, now);
            let mut snap = battery_snapshot();
            snap.device_type = crate::inverter::model::DeviceType::Gen1Hybrid;
            snap.supports_battery_cutoff = supports_cutoff;
            snap.battery_reserve = reserve;
            snap.battery_cutoff = Some(cutoff);
            snap.enable_discharge = true;
            // The decoder gives a Gen 1 discharge slot Minimum SOC as its floor.
            snap.discharge_slots[0] = crate::inverter::model::ScheduleSlot {
                enabled: true,
                start_hour: 17,
                start_minute: 0,
                end_hour: 23,
                end_minute: 0,
                target_soc: reserve,
            };
            let settings = five_kwp_settings();
            let payload =
                build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));
            let battery = payload.battery.expect("battery projection");
            // Late in the slot: after it the night drains on to the cutoff.
            let late = local_dt(2025, 6, 15, 22, 0).timestamp();
            battery
                .with_current_schedule
                .expect("the export is a schedule")
                .iter()
                .find(|(ts, _)| *ts == late)
                .map(|(_, soc)| *soc)
                .expect("late in the slot")
        };
        let held = soc_late_in_slot(true, 30, 4);
        assert!(held >= 30.0, "stops at Minimum SOC: {held}");
        let cutoff = soc_late_in_slot(true, 4, 16);
        assert!(cutoff >= 16.0, "stops at the cutoff: {cutoff}");
        let elsewhere = soc_late_in_slot(false, 30, 4);
        assert!(elsewhere >= 30.0, "stops at the slot's floor: {elsewhere}");
    }

    /// Issue #479: a cold battery stops a point above its reserve, so the
    /// projections floor at reserve + 1 while the payload still reports the
    /// inverter's own reserve.
    #[test]
    fn projections_floor_one_point_above_the_reserve() {
        assert_projections_floor_at(|snap| snap.battery_reserve = 4, 4.0);
    }

    /// Issue #541: a Gen 1 on 4xx firmware ignores Minimum SOC and drains to
    /// the Battery Cutoff, so the projections floor there, in either order.
    #[test]
    fn projections_floor_at_the_cutoff_where_the_firmware_ignores_the_reserve() {
        let cutoff_model = |reserve: u8, cutoff: u8| {
            move |snap: &mut InverterSnapshot| {
                snap.device_type = crate::inverter::model::DeviceType::Gen1Hybrid;
                snap.supports_battery_cutoff = true;
                snap.battery_reserve = reserve;
                snap.battery_cutoff = Some(cutoff);
            }
        };
        assert_projections_floor_at(cutoff_model(16, 4), 4.0);
        assert_projections_floor_at(cutoff_model(4, 16), 16.0);
        // A model whose reserve works keeps it, whatever HR 114 reads.
        assert_projections_floor_at(
            |snap| {
                snap.battery_reserve = 16;
                snap.battery_cutoff = Some(4);
            },
            16.0,
        );
    }

    /// Both projections bottom out a point above `floor` (issue #479), and
    /// the payload reports `floor` itself, with `set_floor` applied to the
    /// snapshot.
    /// Consumption history, and sun only from 12:00 to 14:00, so the battery
    /// drains through the evening and night.
    fn seed_midday_sun(db: &HistoryDb, now: DateTime<Local>) {
        seed_consumption_history(db, now);
        let now_ts = now.timestamp();
        let hour_start = now_ts - now_ts.rem_euclid(3600);
        for h in 0..72i64 {
            let ts = hour_start + h * 3600;
            let local_hour = chrono::DateTime::from_timestamp(ts, 0)
                .map(|dt| dt.with_timezone(&chrono::Local).hour())
                .unwrap_or(0);
            db.insert_forecast_values(&[ForecastValueRow {
                timestamp: ts,
                variable: "shortwave_radiation".to_string(),
                value: if (12..=14).contains(&local_hour) {
                    500.0
                } else {
                    0.0
                },
                source: "open-meteo".to_string(),
                fetched_at: now_ts,
            }])
            .unwrap();
        }
        db.set_meta_value(META_FORECAST_PR, "0.8").unwrap();
        db.set_meta_value(META_FORECAST_PR_DAYS, "12").unwrap();
    }

    fn assert_projections_floor_at(set_floor: impl FnOnce(&mut InverterSnapshot), floor: f64) {
        let db = test_db();
        let now = local_dt(2025, 6, 15, 12, 0);
        seed_midday_sun(&db, now);
        let mut snap = battery_snapshot();
        set_floor(&mut snap);
        // A late-morning charge, after the evening's drain has reached the floor.
        snap.enable_charge = true;
        snap.charge_slots[0] = crate::inverter::model::ScheduleSlot {
            enabled: true,
            start_hour: 11,
            start_minute: 0,
            end_hour: 11,
            end_minute: 30,
            target_soc: 20,
        };
        let settings = five_kwp_settings();
        let payload =
            build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));
        let battery = payload.battery.as_ref().expect("battery projection");
        assert_eq!(
            battery.reserve_is_battery_cutoff,
            snap.reserve_is_battery_cutoff(),
            "the payload says which one it is"
        );
        assert!(
            (battery.reserve_soc_pct - floor).abs() < 1e-9,
            "the payload's reserve should be {floor}, got {}",
            battery.reserve_soc_pct
        );
        let lowest =
            |series: &[(i64, f64)]| series.iter().map(|(_, soc)| *soc).fold(100.0, f64::min);
        let eco_low = lowest(&battery.hours);
        assert!(
            (eco_low - (floor + 1.0)).abs() < 0.01,
            "the Eco projection should bottom out at {}%, got {eco_low}",
            floor + 1.0
        );
        let schedule_low = lowest(
            battery
                .with_current_schedule
                .as_ref()
                .expect("schedule line"),
        );
        assert!(
            (schedule_low - (floor + 1.0)).abs() < 0.01,
            "the schedule projection should bottom out at {}%, got {schedule_low}",
            floor + 1.0
        );
    }

    #[test]
    fn payload_includes_current_schedule_diverging_from_eco_overnight() {
        // An enabled overnight charge slot (23:00–06:00 → 65%): the Eco
        // projection keeps draining toward the reserve overnight while
        // the current-schedule projection charges to and holds 65% —
        // visibly higher at 02:00 (issue #297). Solar is limited to
        // 12:00–14:00 so the night is genuinely dark.
        let db = test_db();
        let now = local_dt(2025, 6, 15, 12, 0);
        seed_consumption_history(&db, now);
        let now_ts = now.timestamp();
        let hour_start = now_ts - now_ts.rem_euclid(3600);
        for h in 0..72i64 {
            let ts = hour_start + h * 3600;
            let local_hour = chrono::DateTime::from_timestamp(ts, 0)
                .map(|dt| dt.with_timezone(&chrono::Local).hour())
                .unwrap_or(0);
            db.insert_forecast_values(&[ForecastValueRow {
                timestamp: ts,
                variable: "shortwave_radiation".to_string(),
                value: if (12..=14).contains(&local_hour) {
                    500.0
                } else {
                    0.0
                },
                source: "open-meteo".to_string(),
                fetched_at: now_ts,
            }])
            .unwrap();
        }
        db.set_meta_value(META_FORECAST_PR, "0.8").unwrap();
        db.set_meta_value(META_FORECAST_PR_DAYS, "12").unwrap();
        let mut snap = battery_snapshot();
        snap.enable_charge = true;
        snap.charge_slots[0] = crate::inverter::model::ScheduleSlot {
            enabled: true,
            start_hour: 23,
            start_minute: 0,
            end_hour: 6,
            end_minute: 0,
            target_soc: 65,
        };
        let settings = five_kwp_settings();
        let payload =
            build_forecast_payload(&full_forecast_inputs(&db, Some(&snap), now, &settings));
        let battery = payload.battery.as_ref().expect("battery projection");
        let schedule_series = battery
            .with_current_schedule
            .as_ref()
            .expect("enabled charge slot must yield a schedule projection");
        assert_eq!(schedule_series.len(), battery.hours.len());
        // Compare at 02:00 tomorrow, mid-slot after the overnight drain.
        let tomorrow_2am = Local
            .with_ymd_and_hms(2025, 6, 16, 2, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let schedule_soc = schedule_series
            .iter()
            .find(|(ts, _)| *ts == tomorrow_2am)
            .map(|(_, soc)| *soc)
            .expect("02:00 must be in the forward horizon");
        let eco_soc = battery
            .hours
            .iter()
            .find(|(ts, _)| *ts == tomorrow_2am)
            .map(|(_, soc)| *soc)
            .expect("02:00 must be in the forward horizon");
        assert!(
            schedule_soc > eco_soc,
            "schedule projection ({schedule_soc}) must hold above eco ({eco_soc}) overnight"
        );
        assert!(
            schedule_soc >= 65.0 - 1e-6,
            "slot target held at 02:00: {schedule_soc}"
        );
    }

    // ---- planned car charging (issue #406) ----

    /// No sun at all for 72 h, so the battery covers the house (0.5 kWh an
    /// hour) from a full start and a hold visibly keeps energy in it.
    fn seed_dark_forecast_state(db: &HistoryDb, now: DateTime<Local>) {
        let now_ts = now.timestamp();
        let hour_start = now_ts - now_ts.rem_euclid(3600);
        for h in 0..72i64 {
            db.insert_forecast_values(&[ForecastValueRow {
                timestamp: hour_start + h * 3600,
                variable: "shortwave_radiation".to_string(),
                value: 0.0,
                source: "open-meteo".to_string(),
                fetched_at: now_ts,
            }])
            .unwrap();
        }
        db.set_meta_value(META_FORECAST_PR, "0.8").unwrap();
        db.set_meta_value(META_FORECAST_PR_DAYS, "12").unwrap();
        seed_consumption_history(db, now);
    }

    fn car_now() -> DateTime<Local> {
        local_dt(2025, 6, 15, 12, 0)
    }

    fn local_ts(day: u32, hour: u32) -> i64 {
        local_dt(2025, 6, day, hour, 0).timestamp()
    }

    fn car_dispatch(start: i64, end: i64, kind: &str, kwh: Option<f64>) -> Dispatch {
        Dispatch {
            start: chrono::DateTime::from_timestamp(start, 0).unwrap(),
            end: chrono::DateTime::from_timestamp(end, 0).unwrap(),
            kind: Some(kind.to_string()),
            energy_added_kwh: kwh,
        }
    }

    fn fresh(dispatches: Vec<Dispatch>) -> PlanningDispatches {
        PlanningDispatches {
            charge_to_soc: None,
            dispatches,
            checked_at: Some(car_now().with_timezone(&chrono::Utc)),
            stale: false,
            hold_applies: true,
            revision: 0,
        }
    }

    /// Settings with the car-charging threshold set, which trims the car out
    /// of the history only in the minutes over the threshold.
    fn threshold_settings() -> Settings {
        Settings {
            forecast_exclude_load_above_kw: Some(3.0),
            ..five_kwp_settings()
        }
    }

    /// The seeded history and a GivEnergy charger recording all of it, so
    /// #400 took the car out and the profile is free of it.
    fn seed_car_free_state(db: &HistoryDb, now: DateTime<Local>) -> Settings {
        seed_dark_forecast_state(db, now);
        let from = (now.date_naive() - chrono::Duration::days(7))
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_local_timezone(Local)
            .earliest()
            .unwrap()
            .timestamp();
        record_charger_minutes(db, from, now.timestamp());
        five_kwp_settings()
    }

    fn record_charger_minutes(db: &HistoryDb, from: i64, to: i64) {
        let rows: Vec<_> = (from..to)
            .step_by(60)
            .map(|timestamp| crate::history::evc_power::EvcMinuteRow {
                timestamp,
                power_w: 0.0,
                samples: 1,
            })
            .collect();
        for row in &rows {
            db.record_evc_power_minute(row).unwrap();
        }
    }

    fn full_battery() -> InverterSnapshot {
        InverterSnapshot {
            soc: 100,
            ..battery_snapshot()
        }
    }

    fn car_payload(
        db: &HistoryDb,
        settings: &Settings,
        dispatches: &PlanningDispatches,
    ) -> ForecastPayload {
        let snap = full_battery();
        build_forecast_payload(&ForecastInputs {
            dispatches,
            ..full_forecast_inputs(db, Some(&snap), car_now(), settings)
        })
    }

    /// SOC at the end of the hour starting at `ts`.
    fn soc_after(payload: &ForecastPayload, ts: i64) -> f64 {
        payload
            .battery
            .as_ref()
            .expect("projection")
            .hours
            .iter()
            .find(|(hour, _)| *hour == ts)
            .map(|(_, soc)| *soc)
            .expect("hour in the projection")
    }

    #[test]
    fn a_held_evening_dispatch_keeps_the_house_off_the_battery() {
        let db = test_db();
        let settings = seed_car_free_state(&db, car_now());
        let without = car_payload(&db, &settings, &PlanningDispatches::default());
        let tonight = fresh(vec![car_dispatch(
            local_ts(15, 19),
            local_ts(15, 21),
            "SMART",
            Some(7.0),
        )]);
        let with = car_payload(&db, &settings, &tonight);

        // Two held hours of 0.5 kWh house load come from the grid, not the
        // battery; the car itself never touches it.
        let saved = 2.0 * 0.5 / 0.95 / 10.0 * 100.0;
        let after = local_ts(15, 20);
        assert!(
            (soc_after(&with, after) - soc_after(&without, after) - saved).abs() < 1e-6,
            "with {} without {}",
            soc_after(&with, after),
            soc_after(&without, after)
        );
        assert_eq!(
            with.ev_dispatch_hours,
            vec![
                DispatchHour {
                    charge_to_soc: None,
                    timestamp: local_ts(15, 19),
                    ev_kwh: 3.5,
                    held_fraction: 1.0
                },
                DispatchHour {
                    charge_to_soc: None,
                    timestamp: local_ts(15, 20),
                    ev_kwh: 3.5,
                    held_fraction: 1.0
                },
            ]
        );
        assert_eq!(with.dispatches_checked_at, Some(car_now().timestamp()));
        assert!(without.ev_dispatch_hours.is_empty());
    }

    #[test]
    fn the_payload_lists_the_planned_charges_as_octopus_gave_them() {
        let db = test_db();
        let settings = seed_car_free_state(&db, car_now());
        let half = 1800;
        let list = fresh(vec![
            // Already over: not listed.
            car_dispatch(local_ts(15, 9), local_ts(15, 10), "SMART", Some(7.0)),
            car_dispatch(
                local_ts(15, 20) + half,
                local_ts(15, 21),
                "BOOST",
                Some(3.5),
            ),
            car_dispatch(local_ts(15, 19) + half, local_ts(15, 20), "SMART", None),
            // Beyond the forecast horizon: not listed.
            car_dispatch(local_ts(20, 1), local_ts(20, 2), "SMART", Some(7.0)),
        ]);
        let payload = car_payload(&db, &settings, &list);
        assert_eq!(
            payload.ev_dispatch_windows,
            vec![
                DispatchWindow {
                    start: local_ts(15, 19) + half,
                    end: local_ts(15, 20),
                    held: true,
                    smart: true,
                    kwh: None,
                },
                DispatchWindow {
                    start: local_ts(15, 20) + half,
                    end: local_ts(15, 21),
                    held: false,
                    smart: false,
                    kwh: Some(3.5),
                },
            ]
        );

        // During a calibration run nothing is held.
        let unheld = PlanningDispatches {
            hold_applies: false,
            ..list
        };
        let payload = car_payload(&db, &settings, &unheld);
        assert!(payload.ev_dispatch_windows.iter().all(|w| !w.held));
        // Octopus still bills the smart one off-peak (issue #434).
        assert!(payload.ev_dispatch_windows[0].smart);
        assert!(car_payload(&db, &settings, &PlanningDispatches::default())
            .ev_dispatch_windows
            .is_empty());
    }

    #[test]
    fn the_planned_charges_are_listed_without_solar_data() {
        // Weather off: no forecast hours, but the charges are still known.
        let db = test_db();
        seed_consumption_history(&db, car_now());
        let list = fresh(vec![car_dispatch(
            local_ts(15, 19),
            local_ts(15, 20),
            "SMART",
            Some(7.0),
        )]);
        let snap = full_battery();
        let settings = five_kwp_settings();
        let payload = build_forecast_payload(&ForecastInputs {
            dispatches: &list,
            weather_enabled: false,
            ..full_forecast_inputs(&db, Some(&snap), car_now(), &settings)
        });
        assert!(payload.solar.is_empty());
        assert_eq!(
            payload.ev_dispatch_windows,
            vec![DispatchWindow {
                start: local_ts(15, 19),
                end: local_ts(15, 20),
                held: true,
                smart: true,
                kwh: Some(7.0),
            }]
        );
    }

    #[test]
    fn a_boost_runs_from_the_battery() {
        let db = test_db();
        let settings = seed_car_free_state(&db, car_now());
        let without = car_payload(&db, &settings, &PlanningDispatches::default());
        let boost = fresh(vec![car_dispatch(
            local_ts(15, 19),
            local_ts(15, 20),
            "BOOST",
            Some(3.0),
        )]);
        let with = car_payload(&db, &settings, &boost);
        let drawn = 3.0 / 0.95 / 10.0 * 100.0;
        let after = local_ts(15, 19);
        assert!(
            (soc_after(&without, after) - soc_after(&with, after) - drawn).abs() < 1e-6,
            "with {} without {}",
            soc_after(&with, after),
            soc_after(&without, after)
        );
    }

    #[test]
    fn a_stale_list_changes_nothing_but_the_status() {
        let db = test_db();
        let settings = seed_car_free_state(&db, car_now());
        let without = car_payload(&db, &settings, &PlanningDispatches::default());
        // As `for_planning` gives it: stale, so no list and no time.
        let stale = PlanningDispatches {
            stale: true,
            ..PlanningDispatches::default()
        };
        let mut with = car_payload(&db, &settings, &stale);
        assert!(with.status.contains(&"dispatches_stale".to_string()));
        with.status.retain(|code| code != "dispatches_stale");
        assert_eq!(with, without);
    }

    #[test]
    fn a_history_that_may_hold_the_car_gets_the_hold_but_not_the_load() {
        let db = test_db();
        seed_dark_forecast_state(&db, car_now());
        let tonight = fresh(vec![car_dispatch(
            local_ts(15, 19),
            local_ts(15, 21),
            "SMART",
            Some(7.0),
        )]);
        // No GivEnergy charger history and no threshold.
        let payload = car_payload(&db, &five_kwp_settings(), &tonight);
        assert!(payload
            .status
            .contains(&"dispatch_load_not_added".to_string()));
        let hours: Vec<(f64, f64)> = payload
            .ev_dispatch_hours
            .iter()
            .map(|h| (h.ev_kwh, h.held_fraction))
            .collect();
        assert_eq!(hours, vec![(0.0, 1.0), (0.0, 1.0)]);
    }

    fn record_charger_minute(db: &HistoryDb, timestamp: i64) {
        db.record_evc_power_minute(&crate::history::evc_power::EvcMinuteRow {
            timestamp,
            power_w: 0.0,
            samples: 1,
        })
        .unwrap();
    }

    #[test]
    fn charger_history_covering_the_profile_lets_the_car_load_in() {
        // Only a week of history, all of it recorded by the charger: a new
        // install's profile is free of the car, without waiting four weeks.
        let db = test_db();
        let settings = seed_car_free_state(&db, car_now());
        let tonight = fresh(vec![car_dispatch(
            local_ts(15, 19),
            local_ts(15, 20),
            "SMART",
            Some(7.0),
        )]);
        let payload = car_payload(&db, &settings, &tonight);
        assert!(!payload
            .status
            .contains(&"dispatch_load_not_added".to_string()));
        assert!(!payload.ev_dispatch_net_of_profile);
        assert_eq!(
            payload.ev_dispatch_hours.first().map(|h| h.ev_kwh),
            Some(7.0)
        );
    }

    #[test]
    fn a_charger_that_stopped_recording_keeps_the_car_load_out() {
        // Recorded at the start of the history, then offline for the rest:
        // those nights still hold the car.
        let db = test_db();
        seed_dark_forecast_state(&db, car_now());
        let from = car_now().timestamp() - 7 * 86_400;
        record_charger_minutes(&db, from, from + 86_400);
        let tonight = fresh(vec![car_dispatch(
            local_ts(15, 19),
            local_ts(15, 20),
            "SMART",
            Some(7.0),
        )]);
        let payload = car_payload(&db, &five_kwp_settings(), &tonight);
        assert!(payload
            .status
            .contains(&"dispatch_load_not_added".to_string()));
        assert_eq!(
            payload.ev_dispatch_hours.first().map(|h| h.ev_kwh),
            Some(0.0)
        );
    }

    #[test]
    fn with_only_the_threshold_the_car_adds_what_the_profile_lacks() {
        // The threshold leaves up to its limit of the car in each heavy
        // hour, so only the car energy above the profile's hour goes in:
        // a 3 kWh boost on a 0.5 kWh hour adds 2.5, never the car twice.
        let db = test_db();
        seed_dark_forecast_state(&db, car_now());
        let settings = threshold_settings();
        let without = car_payload(&db, &settings, &PlanningDispatches::default());
        let boost = fresh(vec![car_dispatch(
            local_ts(15, 19),
            local_ts(15, 20),
            "BOOST",
            Some(3.0),
        )]);
        let with = car_payload(&db, &settings, &boost);
        assert!(!with.status.contains(&"dispatch_load_not_added".to_string()));
        assert!(with.ev_dispatch_net_of_profile);
        let drawn = 2.5 / 0.95 / 10.0 * 100.0;
        let after = local_ts(15, 19);
        assert!(
            (soc_after(&without, after) - soc_after(&with, after) - drawn).abs() < 1e-6,
            "with {} without {}",
            soc_after(&with, after),
            soc_after(&without, after)
        );
        // The chart still shows what Octopus plans for the car.
        assert_eq!(with.ev_dispatch_hours.first().map(|h| h.ev_kwh), Some(3.0));
    }

    #[test]
    fn a_threshold_the_estimate_ignores_does_not_count_as_trimming_the_car() {
        // A hand-edited threshold outside 1-25 kW turns the estimate off, so
        // nothing takes the car out of the profile: its planned energy must
        // not be treated as already partly out of it.
        let db = test_db();
        seed_dark_forecast_state(&db, car_now());
        let boost = fresh(vec![car_dispatch(
            local_ts(15, 19),
            local_ts(15, 20),
            "BOOST",
            Some(3.0),
        )]);
        for bad in [0.5, 26.0, f64::NAN] {
            let settings = Settings {
                forecast_exclude_load_above_kw: Some(bad),
                ..five_kwp_settings()
            };
            let payload = car_payload(&db, &settings, &boost);
            assert!(
                !payload.ev_dispatch_net_of_profile,
                "{bad}: the threshold does nothing, so the car is not 'trimmed'"
            );
            assert!(
                payload
                    .status
                    .contains(&"dispatch_load_not_added".to_string()),
                "{bad}: and with nothing taking the car out, none of it is added"
            );
        }
    }

    #[test]
    fn a_smart_dispatch_the_hold_will_not_apply_to_runs_from_the_battery() {
        // During a calibration run the poll loop doesn't hold the battery,
        // so the car's smart charge comes out of it like a boost.
        let db = test_db();
        let settings = seed_car_free_state(&db, car_now());
        let without = car_payload(&db, &settings, &PlanningDispatches::default());
        let unheld = PlanningDispatches {
            hold_applies: false,
            ..fresh(vec![car_dispatch(
                local_ts(15, 19),
                local_ts(15, 20),
                "SMART",
                Some(3.0),
            )])
        };
        let with = car_payload(&db, &settings, &unheld);
        assert_eq!(
            with.ev_dispatch_hours
                .iter()
                .map(|h| (h.ev_kwh, h.held_fraction))
                .collect::<Vec<_>>(),
            vec![(3.0, 0.0)]
        );
        let drawn = 3.0 / 0.95 / 10.0 * 100.0;
        let after = local_ts(15, 19);
        assert!(
            (soc_after(&without, after) - soc_after(&with, after) - drawn).abs() < 1e-6,
            "with {} without {}",
            soc_after(&with, after),
            soc_after(&without, after)
        );
    }

    #[test]
    fn a_held_dispatch_with_the_top_up_on_charges_the_battery() {
        // Issue #434: the held hour tops the battery up from the grid, so
        // the projected SOC after it is higher than the hold alone gives.
        let db = test_db();
        let settings = seed_car_free_state(&db, car_now());
        let dispatch = vec![car_dispatch(
            local_ts(15, 19),
            local_ts(15, 20),
            "SMART",
            Some(3.0),
        )];
        let held = car_payload(&db, &settings, &fresh(dispatch.clone()));
        let topped = car_payload(
            &db,
            &settings,
            &PlanningDispatches {
                charge_to_soc: Some(100.0),
                ..fresh(dispatch.clone())
            },
        );
        assert_eq!(
            topped
                .ev_dispatch_hours
                .first()
                .and_then(|h| h.charge_to_soc),
            Some(100.0)
        );
        let after = local_ts(15, 19);
        assert!(
            soc_after(&topped, after) > soc_after(&held, after),
            "topped {} held {}",
            soc_after(&topped, after),
            soc_after(&held, after)
        );

        // Without the hold applying there is no top-up either.
        let unheld = car_payload(
            &db,
            &settings,
            &PlanningDispatches {
                charge_to_soc: Some(100.0),
                hold_applies: false,
                ..fresh(dispatch)
            },
        );
        assert_eq!(
            unheld
                .ev_dispatch_hours
                .first()
                .and_then(|h| h.charge_to_soc),
            None
        );
    }

    #[test]
    fn charger_history_only_from_recently_keeps_the_car_load_out() {
        let db = test_db();
        seed_dark_forecast_state(&db, car_now());
        record_charger_minute(&db, car_now().timestamp() - 2 * 86_400);
        let tonight = fresh(vec![car_dispatch(
            local_ts(15, 19),
            local_ts(15, 20),
            "SMART",
            Some(7.0),
        )]);
        let payload = car_payload(&db, &five_kwp_settings(), &tonight);
        assert!(payload
            .status
            .contains(&"dispatch_load_not_added".to_string()));
        assert_eq!(
            payload.ev_dispatch_hours.first().map(|h| h.ev_kwh),
            Some(0.0)
        );
    }

    /// Log a dispatch as the hold's poller would, seen until its end.
    fn log_dispatch(db: &HistoryDb, start: i64, end: i64, kwh: impl Into<Option<f64>>) {
        db.log_dispatches(
            &[crate::history::dispatch_log::DispatchSighting {
                device: "car".to_string(),
                start,
                end,
                kind: Some("SMART".to_string()),
                energy_kwh: kwh.into(),
            }],
            end,
        )
        .unwrap();
    }

    fn set_dispatch_log_since(db: &HistoryDb, since: i64) {
        db.set_meta_value(
            crate::history::dispatch_log::DISPATCH_LOG_SINCE_KEY,
            &since.to_string(),
        )
        .unwrap();
    }

    /// Without a GivEnergy charger, the dispatches that ran come out of the
    /// consumption prediction.
    #[test]
    fn logged_dispatches_are_left_out_of_the_consumption_prediction() {
        let db = test_db();
        let now = local_dt(2025, 1, 15, 20, 0);
        seed_consumption_history(&db, now);
        let mut date = now.date_naive() - chrono::Duration::days(7);
        while date < now.date_naive() {
            let start = Local
                .from_local_datetime(&date.and_hms_opt(18, 0, 0).unwrap())
                .earliest()
                .unwrap()
                .timestamp();
            log_dispatch(&db, start, start + 3600, 0.3);
            date = date.succ_opt().unwrap();
        }
        let settings = five_kwp_settings();
        let payload = build_forecast_payload(&full_forecast_inputs(&db, None, now, &settings));
        assert!((payload.consumption_tomorrow_kwh - 11.7).abs() < 1e-6);
        assert!((payload.consumption_excluded_dispatch_kwh - 7.0 * 0.3).abs() < 1e-6);
        assert_eq!(payload.consumption_excluded_ev_kwh, 0.0);
    }

    #[test]
    fn a_dispatch_log_covering_the_history_lets_the_car_load_in() {
        let db = test_db();
        seed_dark_forecast_state(&db, car_now());
        set_dispatch_log_since(&db, car_now().timestamp() - 8 * 86_400);
        let tonight = fresh(vec![car_dispatch(
            local_ts(15, 19),
            local_ts(15, 20),
            "SMART",
            Some(7.0),
        )]);
        // With the threshold set too, the log still means the car is out.
        for settings in [five_kwp_settings(), threshold_settings()] {
            let payload = car_payload(&db, &settings, &tonight);
            assert!(!payload
                .status
                .contains(&"dispatch_load_not_added".to_string()));
            assert!(!payload.ev_dispatch_net_of_profile);
            assert_eq!(
                payload.ev_dispatch_hours.first().map(|h| h.ev_kwh),
                Some(7.0)
            );
        }
    }

    #[test]
    fn a_dispatch_log_without_energy_figures_keeps_the_car_load_out() {
        // Octopus gave no energy for a dispatch three nights ago, so
        // nothing came out of that night and the car is still in it.
        let db = test_db();
        seed_dark_forecast_state(&db, car_now());
        let night = local_ts(12, 19);
        log_dispatch(&db, night, night + 3600, None);
        set_dispatch_log_since(&db, car_now().timestamp() - 8 * 86_400);
        let tonight = fresh(vec![car_dispatch(
            local_ts(15, 19),
            local_ts(15, 20),
            "SMART",
            Some(7.0),
        )]);
        let payload = car_payload(&db, &five_kwp_settings(), &tonight);
        assert!(payload
            .status
            .contains(&"dispatch_load_not_added".to_string()));

        // A dispatch that added nothing leaves nothing behind.
        let db = test_db();
        seed_dark_forecast_state(&db, car_now());
        log_dispatch(&db, night, night + 3600, 0.0);
        set_dispatch_log_since(&db, car_now().timestamp() - 8 * 86_400);
        let payload = car_payload(&db, &five_kwp_settings(), &tonight);
        assert!(!payload
            .status
            .contains(&"dispatch_load_not_added".to_string()));
    }

    #[test]
    fn a_dispatch_log_younger_than_the_history_keeps_the_car_load_out() {
        // The log restarted two days ago (a gap in the checks), so the
        // nights before it may still hold the car.
        let db = test_db();
        seed_dark_forecast_state(&db, car_now());
        set_dispatch_log_since(&db, car_now().timestamp() - 2 * 86_400);
        let tonight = fresh(vec![car_dispatch(
            local_ts(15, 19),
            local_ts(15, 20),
            "SMART",
            Some(7.0),
        )]);
        let payload = car_payload(&db, &five_kwp_settings(), &tonight);
        assert!(payload
            .status
            .contains(&"dispatch_load_not_added".to_string()));
        assert_eq!(
            payload.ev_dispatch_hours.first().map(|h| h.ev_kwh),
            Some(0.0)
        );
    }

    #[test]
    fn a_dispatch_without_believable_energy_is_reported() {
        let db = test_db();
        let settings = seed_car_free_state(&db, car_now());
        let tonight = fresh(vec![car_dispatch(
            local_ts(15, 19),
            local_ts(15, 20),
            "SMART",
            None,
        )]);
        let payload = car_payload(&db, &settings, &tonight);
        assert!(payload
            .status
            .contains(&"dispatch_energy_unknown".to_string()));
        assert_eq!(
            payload.ev_dispatch_hours.first().map(|h| h.held_fraction),
            Some(1.0)
        );
    }

    #[test]
    fn tomorrows_car_energy_counts_only_tomorrows_hours() {
        let db = test_db();
        let settings = seed_car_free_state(&db, car_now());
        let both = fresh(vec![
            car_dispatch(local_ts(15, 22), local_ts(15, 23), "SMART", Some(5.0)),
            car_dispatch(local_ts(16, 1), local_ts(16, 3), "SMART", Some(7.0)),
        ]);
        let payload = car_payload(&db, &settings, &both);
        assert!((payload.ev_dispatch_tomorrow_kwh - 7.0).abs() < 1e-9);
    }
}
