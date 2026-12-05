//! Temperature correction for the consumption prediction (issue #528).
//!
//! Homes heated by electricity draw more when it is cold and less when it is
//! mild. The hour-of-day profile in [`crate::forecast::consumption`] is a
//! climatology: it learns the average load for each hour over the trailing
//! window, including that window's average heating demand. This module adds
//! the *deviation* the weather forecast implies:
//!
//! ```text
//! predicted_hour = profile_hour + β × (HDD_forecast_hour − HDD_normal_hour)
//! HDD            = max(0, base_temperature − outdoor_temperature)
//! ```
//!
//! Subtracting the window's normal HDD per hour of day is what keeps the
//! correction from double-counting the heating already baked into the
//! profile: a forecast in line with the recent past changes nothing.
//!
//! β is fitted per hour of day (fixed effects) by least squares through the
//! origin on the profile residual. The fit is deliberately conservative:
//! it needs a week of paired history, a real temperature spread and a
//! positive response, and its result is clamped to a physically plausible
//! range. A house that isn't electrically heated simply fits ~0 and the
//! feature does nothing — which is why it is opt-in in the first place.

#[cfg(test)]
use chrono::TimeZone;
use chrono::{Datelike, NaiveDate, Timelike};

use crate::forecast::consumption::{ConsumptionHourSample, ConsumptionProfile};

/// Heating is assumed to come on below this outdoor temperature. A heat
/// pump's balance point is usually around here; the user can change it.
pub const DEFAULT_HEATING_BASE_TEMP_C: f64 = 15.5;

/// Days with paired consumption and temperature needed before a slope is
/// trusted. A week matches the consumption profile's own minimum.
pub const MIN_FIT_DAYS: u32 = 7;

/// Hours of a day that must carry both a consumption sample and a
/// temperature before the day joins the fit.
pub const MIN_HOURS_PER_DAY: u32 = 12;

/// Share of the profile's usable hours that must have a temperature
/// reading. Lower is still enough for a rough slope, but HEM would rather
/// say it cannot fit than learn from a handful of days.
pub const MIN_TEMPERATURE_COVERAGE: f64 = 0.8;

/// The largest heating response HEM will believe, kWh per °C-day. A large
/// electrically heated house can reach a few; anything above this is a
/// mis-fired fit, not weather.
pub const MAX_HEATING_KWH_PER_C_DAY: f64 = 10.0;

/// Smallest response that changes anything worth showing, kWh per °C-day.
/// Below this the fit is treated as "this house isn't electrically heated".
pub const MIN_HEATING_KWH_PER_C_DAY: f64 = 0.1;

/// An hour of consumption history carries this much of its 3600 s before
/// the fit will use it; a partly covered hour could bias its residual.
pub const MIN_HOUR_COVERAGE_SECS: i64 = 1800;

/// One outdoor-temperature observation (epoch seconds, °C).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TemperatureReading {
    pub timestamp: i64,
    pub temperature_c: f64,
}

/// A fitted heating response, ready to apply to forecast hours.
#[derive(Debug, Clone, PartialEq)]
pub struct HeatingFit {
    /// Outdoor temperature the heating comes on below, °C.
    pub base_temp_c: f64,
    /// Fitted response, kWh per °C-hour (multiply by 24 for °C-day).
    pub kwh_per_c_hour: f64,
    /// The fit window's mean heating degrees for each local hour of day,
    /// indexed by day type (weekday, weekend) to match the profile's own
    /// day-type bands. Subtracting these keeps the correction a deviation
    /// from normal without mistaking a weekday/weekend split for weather.
    pub normal_hdd: [[f64; 24]; 2],
    /// Whether the window had any paired hour for that day type and hour.
    /// Without one there is no normal to deviate from, and the hour is left
    /// alone rather than corrected as if its normal were 0 °C of heating.
    normal_known: [[bool; 24]; 2],
    /// Distinct days that contributed.
    pub days: u32,
    /// Coldest-to-warmest daily mean temperature across those days, °C.
    pub spread_c: f64,
}

impl HeatingFit {
    /// The fitted response in the units users think in, kWh per °C-day.
    pub fn kwh_per_c_day(&self) -> f64 {
        self.kwh_per_c_hour * 24.0
    }

    /// How much this forecast hour differs from the profile's normal
    /// weather, kWh. Zero when the hour has no usable temperature.
    pub fn delta_kwh(&self, hour: u8, temperature_c: f64, is_weekend: bool) -> f64 {
        if !temperature_c.is_finite() {
            return 0.0;
        }
        let dtype = day_type_index(is_weekend);
        let index = hour as usize % 24;
        if !self.normal_known[dtype][index] {
            return 0.0;
        }
        let hdd = (self.base_temp_c - temperature_c).max(0.0);
        (hdd - self.normal_hdd[dtype][index]) * self.kwh_per_c_hour
    }
}

/// Why no heating response could be fitted. The payload turns this into a
/// status code so the Forecast page can say what is missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitFailure {
    /// Too few paired days, or too little of the history has temperature.
    NotEnoughHistory,
    /// The window had no real cold/warm spread to learn from.
    NoTemperatureSpread,
    /// The house doesn't respond to temperature (or responds the wrong way).
    NoResponse,
}

impl FitFailure {
    /// Human-resolvable status code for `GET /api/forecast`.
    pub fn status_code(self) -> &'static str {
        match self {
            FitFailure::NotEnoughHistory => "temperature_correction_unavailable",
            FitFailure::NoTemperatureSpread => "temperature_correction_no_spread",
            FitFailure::NoResponse => "temperature_correction_no_response",
        }
    }
}

/// Mean temperature per local (date, hour).
fn hourly_temperatures(
    readings: &[TemperatureReading],
) -> std::collections::BTreeMap<(NaiveDate, u8), f64> {
    let mut sums: std::collections::BTreeMap<(NaiveDate, u8), (f64, u32)> = Default::default();
    for reading in readings {
        if !reading.temperature_c.is_finite() {
            continue;
        }
        let Some(dt) = chrono::DateTime::from_timestamp(reading.timestamp, 0) else {
            continue;
        };
        let local = dt.with_timezone(&chrono::Local);
        let entry = sums
            .entry((local.date_naive(), local.hour() as u8))
            .or_insert((0.0, 0));
        entry.0 += reading.temperature_c;
        entry.1 += 1;
    }
    sums.into_iter()
        .map(|(key, (sum, count))| (key, sum / f64::from(count)))
        .collect()
}

/// Fit the heating response from paired hourly consumption and outdoor
/// temperature over the profile's window.
pub fn fit_heating(
    samples: &[ConsumptionHourSample],
    readings: &[TemperatureReading],
    profile: &ConsumptionProfile,
    base_temp_c: f64,
) -> Result<HeatingFit, FitFailure> {
    let base_temp_c = if base_temp_c.is_finite() {
        base_temp_c.clamp(5.0, 20.0)
    } else {
        DEFAULT_HEATING_BASE_TEMP_C
    };
    let temperatures = hourly_temperatures(readings);

    // Only hours with a near-complete consumption sample can stand in for
    // the hour's true energy; the profile's cadence guards already keep
    // long gaps out, but a partially covered hour is still biased.
    let usable: Vec<&ConsumptionHourSample> = samples
        .iter()
        .filter(|s| s.covered_secs >= MIN_HOUR_COVERAGE_SECS)
        .collect();
    if usable.is_empty() {
        return Err(FitFailure::NotEnoughHistory);
    }

    let mut paired: Vec<(NaiveDate, u8, f64, f64)> = Vec::new();
    for sample in &usable {
        if let Some(temp) = temperatures.get(&(sample.date, sample.hour)) {
            paired.push((sample.date, sample.hour, sample.kwh, *temp));
        }
    }
    let coverage = paired.len() as f64 / usable.len() as f64;
    if coverage < MIN_TEMPERATURE_COVERAGE {
        return Err(FitFailure::NotEnoughHistory);
    }

    // A day joins the fit when enough of its hours are paired. Days with a
    // few hours only (a fresh install, or a logger outage) can't anchor a
    // daily mean.
    let mut hours_per_day: std::collections::BTreeMap<NaiveDate, u32> = Default::default();
    for (date, ..) in &paired {
        *hours_per_day.entry(*date).or_insert(0) += 1;
    }
    let fit_days: std::collections::BTreeSet<NaiveDate> = hours_per_day
        .into_iter()
        .filter(|(_, hours)| *hours >= MIN_HOURS_PER_DAY)
        .map(|(date, _)| date)
        .collect();
    if fit_days.len() < MIN_FIT_DAYS as usize {
        return Err(FitFailure::NotEnoughHistory);
    }
    paired.retain(|(date, ..)| fit_days.contains(date));

    // The spread is the range of daily mean temperatures. A mild fortnight
    // would fit a slope from noise, so refuse it.
    let mut daily_sums: std::collections::BTreeMap<NaiveDate, (f64, u32)> = Default::default();
    for (date, _, _, temp) in &paired {
        let entry = daily_sums.entry(*date).or_insert((0.0, 0));
        entry.0 += *temp;
        entry.1 += 1;
    }
    let daily_means: Vec<f64> = daily_sums
        .values()
        .map(|(sum, count)| sum / f64::from(*count))
        .collect();
    let (Some(coldest), Some(warmest)) = (
        daily_means.iter().copied().reduce(f64::min),
        daily_means.iter().copied().reduce(f64::max),
    ) else {
        return Err(FitFailure::NotEnoughHistory);
    };
    let spread_c = warmest - coldest;
    if spread_c < 5.0 {
        return Err(FitFailure::NoTemperatureSpread);
    }

    // The window's normal heating degrees for each hour of day, kept apart
    // by day type because the profile's bands are.
    let mut normal_sums = [[0.0_f64; 24]; 2];
    let mut normal_counts = [[0_u32; 24]; 2];
    for (date, hour, _, temp) in &paired {
        let dtype = day_type_index(date.weekday().number_from_monday() >= 6);
        normal_sums[dtype][*hour as usize] += (base_temp_c - *temp).max(0.0);
        normal_counts[dtype][*hour as usize] += 1;
    }
    let mut normal_hdd = [[0.0_f64; 24]; 2];
    let mut normal_known = [[false; 24]; 2];
    for dtype in 0..2 {
        for hour in 0..24 {
            if normal_counts[dtype][hour] > 0 {
                normal_hdd[dtype][hour] =
                    normal_sums[dtype][hour] / f64::from(normal_counts[dtype][hour]);
                normal_known[dtype][hour] = true;
            }
        }
    }

    // Least squares through the origin on the per-hour deviation: the
    // profile already carries each hour's mean, so only the weather-driven
    // part is left to explain.
    let mut sxx = 0.0_f64;
    let mut sxy = 0.0_f64;
    for (date, hour, kwh, temp) in &paired {
        let is_weekend = date.weekday().number_from_monday() >= 6;
        let dtype = day_type_index(is_weekend);
        let baseline = profile.band_for_day_type(*hour, is_weekend).median;
        let x = (base_temp_c - temp).max(0.0) - normal_hdd[dtype][*hour as usize];
        let y = kwh - baseline;
        if !x.is_finite() || !y.is_finite() {
            continue;
        }
        sxx += x * x;
        sxy += x * y;
    }
    if sxx <= f64::EPSILON {
        return Err(FitFailure::NoTemperatureSpread);
    }
    let kwh_per_c_hour = sxy / sxx;
    if !kwh_per_c_hour.is_finite() || kwh_per_c_hour <= 0.0 {
        return Err(FitFailure::NoResponse);
    }
    if kwh_per_c_hour * 24.0 < MIN_HEATING_KWH_PER_C_DAY {
        return Err(FitFailure::NoResponse);
    }
    let kwh_per_c_hour = kwh_per_c_hour.min(MAX_HEATING_KWH_PER_C_DAY / 24.0);

    Ok(HeatingFit {
        base_temp_c,
        kwh_per_c_hour,
        normal_hdd,
        normal_known,
        days: fit_days.len() as u32,
        spread_c,
    })
}

/// Index into the per-day-type series: 0 weekday, 1 weekend.
fn day_type_index(is_weekend: bool) -> usize {
    usize::from(is_weekend)
}

/// Parse an epoch timestamp into the local (date, hour) a sample belongs to.
#[cfg(test)]
fn local_hour(timestamp: i64) -> Option<(NaiveDate, u8)> {
    let dt = chrono::DateTime::from_timestamp(timestamp, 0)?;
    let local = dt.with_timezone(&chrono::Local);
    Some((local.date_naive(), local.hour() as u8))
}

/// Build a local timestamp from a date and hour.
#[cfg(test)]
fn local_hour_timestamp(date: NaiveDate, hour: u32) -> Option<i64> {
    let naive = date.and_hms_opt(hour, 0, 0)?;
    chrono::Local
        .from_local_datetime(&naive)
        .earliest()
        .or_else(|| chrono::Local.from_local_datetime(&naive).latest())
        .map(|dt| dt.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forecast::consumption::build_consumption_profile;

    fn date(days_back: i64) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 1, 20).unwrap() - chrono::Duration::days(days_back)
    }

    /// Seven days of flat 0.4 kWh hours plus `kwh_per_c_hour` for every
    /// degree the hour sits below `base`. Consumption samples are paired
    /// with the matching temperature reading.
    fn synthetic(
        days: i64,
        base: f64,
        kwh_per_c_hour: f64,
        daily_temps: impl Fn(i64) -> f64,
    ) -> (
        Vec<ConsumptionHourSample>,
        Vec<TemperatureReading>,
        ConsumptionProfile,
    ) {
        let mut samples = Vec::new();
        let mut readings = Vec::new();
        for d in 0..days {
            let temp = daily_temps(d);
            for hour in 0..24u32 {
                let date = date(d);
                let ts = local_hour_timestamp(date, hour).unwrap();
                let kwh = 0.4 + kwh_per_c_hour * (base - temp).max(0.0);
                samples.push(ConsumptionHourSample {
                    date,
                    hour: hour as u8,
                    kwh,
                    covered_secs: 3600,
                });
                readings.push(TemperatureReading {
                    timestamp: ts,
                    temperature_c: temp,
                });
            }
        }
        // The profile only needs the samples' shape; build a flat one so
        // the residual is the temperature term alone.
        let profile = flat_profile();
        (samples, readings, profile)
    }

    fn flat_profile() -> ConsumptionProfile {
        let band = crate::forecast::consumption::ConsumptionHourBand {
            hour: 0,
            p25: 0.4,
            median: 0.4,
            p75: 0.4,
        };
        ConsumptionProfile {
            hours: vec![Some(band); 24],
            weekday_hours: vec![Some(band); 24],
            weekend_hours: vec![Some(band); 24],
            days_observed: 7,
            weekday_days_observed: 5,
            weekend_days_observed: 2,
            excluded_ev_kwh: 0.0,
            excluded_above_kwh: 0.0,
            charger_covered_fraction: 0.0,
            excluded_dispatch_kwh: 0.0,
            history_start: None,
            hour_samples: Vec::new(),
        }
    }

    #[test]
    fn recovers_a_known_heating_response() {
        // 2 kWh per °C-day = 0.0833 kWh per °C-hour.
        let beta_hourly = 2.0 / 24.0;
        let (samples, readings, profile) =
            synthetic(
                10,
                15.0,
                beta_hourly,
                |d| if d % 2 == 0 { 14.0 } else { 7.0 },
            );
        let fit = fit_heating(&samples, &readings, &profile, 15.0).unwrap();
        assert_eq!(fit.days, 10);
        assert!(
            (fit.kwh_per_c_day() - 2.0).abs() < 1e-6,
            "{}",
            fit.kwh_per_c_day()
        );
        assert!((fit.spread_c - 7.0).abs() < 1e-6);
        // The three weekend days in the window are 14 °C, 7 °C and 7 °C,
        // so their normal hour is (1 + 8 + 8) / 3 heating degrees. A cold
        // 7 °C hour adds the 8 less that normal.
        let normal_weekend = fit.normal_hdd[day_type_index(true)][12];
        assert!((normal_weekend - 17.0 / 3.0).abs() < 1e-9);
        let delta = fit.delta_kwh(12, 7.0, true);
        assert!(
            (delta - beta_hourly * (8.0 - normal_weekend)).abs() < 1e-9,
            "{delta}"
        );
        // A warm hour above the base has no heating degrees, so it corrects
        // the window's normal heating demand away rather than adding heat.
        let delta = fit.delta_kwh(12, 20.0, true);
        assert!(
            (delta + beta_hourly * normal_weekend).abs() < 1e-9,
            "{delta}"
        );
        assert!(delta < 0.0);
        // An hour at the window's normal temperature changes nothing, on
        // either day type.
        assert!(fit.delta_kwh(12, 15.0 - fit.normal_hdd[0][12], false).abs() < 1e-9);
        assert!(fit.delta_kwh(12, 15.0 - normal_weekend, true).abs() < 1e-9);
    }

    #[test]
    fn a_house_that_does_not_heat_with_electricity_is_not_fitted() {
        let (samples, readings, profile) =
            synthetic(10, 15.0, 0.0, |d| if d % 2 == 0 { 14.0 } else { 4.0 });
        assert_eq!(
            fit_heating(&samples, &readings, &profile, 15.0),
            Err(FitFailure::NoResponse)
        );
    }

    #[test]
    fn cooling_with_temperature_is_not_a_heating_response() {
        // Warmer days use more power: the slope is the wrong sign, so this
        // isn't a heating response and HEM refuses to correct for it.
        let (mut samples, readings, profile) =
            synthetic(10, 15.0, 0.0, |d| if d % 2 == 0 { 5.0 } else { 14.0 });
        for sample in &mut samples {
            let warm = readings
                .iter()
                .find(|r| local_hour(r.timestamp) == Some((sample.date, sample.hour)))
                .is_some_and(|r| r.temperature_c > 10.0);
            sample.kwh = if warm { 1.0 } else { 0.2 };
        }
        assert_eq!(
            fit_heating(&samples, &readings, &profile, 15.0),
            Err(FitFailure::NoResponse)
        );
    }

    #[test]
    fn a_mild_window_has_no_spread_to_fit_from() {
        let (samples, readings, profile) = synthetic(10, 15.0, 2.0 / 24.0, |_| 12.0);
        assert_eq!(
            fit_heating(&samples, &readings, &profile, 15.0),
            Err(FitFailure::NoTemperatureSpread)
        );
    }

    #[test]
    fn too_few_days_are_not_enough_history() {
        let (samples, readings, profile) =
            synthetic(4, 15.0, 2.0 / 24.0, |d| if d % 2 == 0 { 14.0 } else { 7.0 });
        assert_eq!(
            fit_heating(&samples, &readings, &profile, 15.0),
            Err(FitFailure::NotEnoughHistory)
        );
    }

    #[test]
    fn missing_temperatures_leave_too_little_coverage() {
        let (samples, readings, profile) =
            synthetic(
                10,
                15.0,
                2.0 / 24.0,
                |d| if d % 2 == 0 { 14.0 } else { 7.0 },
            );
        // Drop three quarters of the readings: a quarter isn't enough.
        let readings: Vec<TemperatureReading> = readings
            .into_iter()
            .enumerate()
            .filter(|(i, _)| i % 4 == 0)
            .map(|(_, r)| r)
            .collect();
        assert_eq!(
            fit_heating(&samples, &readings, &profile, 15.0),
            Err(FitFailure::NotEnoughHistory)
        );
    }

    #[test]
    fn partly_covered_hours_do_not_join_the_fit() {
        let (mut samples, readings, profile) =
            synthetic(
                10,
                15.0,
                2.0 / 24.0,
                |d| if d % 2 == 0 { 14.0 } else { 7.0 },
            );
        for sample in &mut samples {
            sample.covered_secs = 600;
        }
        assert_eq!(
            fit_heating(&samples, &readings, &profile, 15.0),
            Err(FitFailure::NotEnoughHistory)
        );
    }

    #[test]
    fn an_hour_with_no_paired_history_is_left_alone() {
        // A logger gap that loses the same hour every day leaves no normal
        // for it. Correcting it as if its normal were 0 °C of heating would
        // invent a huge cold-weather load, so the hour stays uncorrected.
        let (mut samples, readings, profile) =
            synthetic(
                10,
                15.0,
                2.0 / 24.0,
                |d| if d % 2 == 0 { 14.0 } else { 7.0 },
            );
        samples.retain(|sample| sample.hour != 23);
        let fit = fit_heating(&samples, &readings, &profile, 15.0).unwrap();
        assert_eq!(fit.delta_kwh(23, -5.0, false), 0.0);
        assert_eq!(fit.delta_kwh(23, -5.0, true), 0.0);
        // Hours the window did cover still correct as usual.
        assert!(fit.delta_kwh(12, -5.0, false).abs() > 0.0);
    }

    #[test]
    fn an_absurd_slope_is_clamped() {
        // 100 kWh per °C-day is far beyond any house.
        let (samples, readings, profile) =
            synthetic(
                10,
                15.0,
                100.0 / 24.0,
                |d| if d % 2 == 0 { 14.0 } else { 7.0 },
            );
        let fit = fit_heating(&samples, &readings, &profile, 15.0).unwrap();
        assert!((fit.kwh_per_c_day() - MAX_HEATING_KWH_PER_C_DAY).abs() < 1e-9);
    }

    #[test]
    fn a_nonsense_base_temperature_falls_back_to_the_default() {
        let (samples, readings, profile) =
            synthetic(
                10,
                15.5,
                2.0 / 24.0,
                |d| if d % 2 == 0 { 14.0 } else { 7.0 },
            );
        let fit = fit_heating(&samples, &readings, &profile, f64::NAN).unwrap();
        assert_eq!(fit.base_temp_c, DEFAULT_HEATING_BASE_TEMP_C);
        assert!((fit.kwh_per_c_day() - 2.0).abs() < 1e-6);
    }

    #[test]
    fn an_out_of_range_base_temperature_is_clamped() {
        // 14 °C days can't be fitted against a 5 °C base (no heating degrees
        // at all), so give the clamp a window that is genuinely cold.
        let (samples, readings, profile) =
            synthetic(10, 5.0, 2.0 / 24.0, |d| if d % 2 == 0 { 3.0 } else { -4.0 });
        let fit = fit_heating(&samples, &readings, &profile, -40.0).unwrap();
        assert_eq!(fit.base_temp_c, 5.0);
        assert!((fit.kwh_per_c_day() - 2.0).abs() < 1e-6);
    }

    #[test]
    fn the_fit_uses_local_hours_and_day_types() {
        // A weekend-only response: same temperatures, heavier weekend days.
        // The fixed-effects fit must see it as a response, not as a broken
        // baseline. Build 14 days (two weekends) with a real spread.
        let mut samples = Vec::new();
        let mut readings = Vec::new();
        for d in 0..14i64 {
            let date = date(d);
            let weekend = date.weekday().number_from_monday() >= 6;
            let temp = if d % 2 == 0 { 14.0 } else { 5.0 };
            for hour in 0..24u32 {
                samples.push(ConsumptionHourSample {
                    date,
                    hour: hour as u8,
                    kwh: if weekend { 1.5 } else { 0.5 },
                    covered_secs: 3600,
                });
                readings.push(TemperatureReading {
                    timestamp: local_hour_timestamp(date, hour).unwrap(),
                    temperature_c: temp,
                });
            }
        }
        let mut profile = flat_profile();
        // Give the profile the right day-type baselines.
        let band = |median: f64| crate::forecast::consumption::ConsumptionHourBand {
            hour: 0,
            p25: median,
            median,
            p75: median,
        };
        profile.weekday_hours = vec![Some(band(0.5)); 24];
        profile.weekend_hours = vec![Some(band(1.5)); 24];
        // No within-day-type response to temperature, so ~0, rejected.
        assert_eq!(
            fit_heating(&samples, &readings, &profile, 15.0),
            Err(FitFailure::NoResponse)
        );
        // A real response still fits against the right day-type baseline.
        for sample in &mut samples {
            let temp = if sample.date.day() % 2 == 0 {
                14.0
            } else {
                5.0
            };
            sample.kwh += 2.0 / 24.0 * (15.0_f64 - temp).max(0.0);
        }
        let fit = fit_heating(&samples, &readings, &profile, 15.0).unwrap();
        assert!((fit.kwh_per_c_day() - 2.0).abs() < 1e-6);
    }

    #[test]
    fn a_profile_built_from_counters_carries_its_hour_samples() {
        // The fit is fed by the profile builder in production; keep the two
        // contracts joined so a refactor can't silently empty the samples.
        let start = local_hour_timestamp(NaiveDate::from_ymd_opt(2026, 1, 20).unwrap(), 0).unwrap();
        let rows: Vec<crate::forecast::consumption::ConsumptionCounterRow> = (0..48)
            .map(|i| crate::forecast::consumption::ConsumptionCounterRow {
                timestamp: start + i * 3600,
                kwh: Some(0.5 * i as f64),
            })
            .collect();
        let profile = build_consumption_profile(&rows);
        // The builder drops the first sample (no earlier counter to difference
        // against) and an interval that ends exactly at midnight, so two days
        // of hourly counters leave 46 usable hours rather than 48.
        assert!(!profile.hour_samples.is_empty());
        assert!(profile.hour_samples.len() <= 48);
        assert!(profile.hour_samples.iter().all(|s| s.covered_secs > 0));
        let hours: std::collections::BTreeSet<(NaiveDate, u8)> = profile
            .hour_samples
            .iter()
            .map(|s| (s.date, s.hour))
            .collect();
        assert_eq!(hours.len(), profile.hour_samples.len());
    }
}
