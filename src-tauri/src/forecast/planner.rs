//! Tariff-aware charge planner (issue #283, Phase 2).
//!
//! Turns the Phase 1 predictions into a recommendation the user can
//! apply with one tap: whether the battery needs an overnight grid
//! charge, how much, and in which cheapest tariff window. Pure and
//! synchronous — the API layer feeds it predictions + tariff config,
//! and Apply happens only from the UI through the existing control
//! endpoints. Nothing autonomous.

use crate::forecast::simulate::{
    simulate_battery_segment, SimHourInput, SimHourResult, SimulationOutput, SimulationParams,
};
use crate::forecast::time_windows::{
    local_day_overlap_segments, split_hour_segments,
    window_overlap_hours as absolute_window_overlap_hours,
    window_overlap_segments as absolute_window_overlap_segments,
};
use crate::settings::{PlanStrategy, TariffConfig};
use chrono::{NaiveDate, TimeZone, Timelike};

/// One candidate charging window derived from the import tariff slots.
///
/// `start_min` and `end_min` are wall-clock minutes (0..=1439) of the
/// tariff slot that the planner picked. `tomorrow = true` means the
/// occurrence falls on the calendar day after the planner's `now` —
/// i.e. the post-midnight half of the flow window cycle. Both flags
/// exist so a UI can render "Tomorrow 02:00–05:00" or "02:00–05:00"
/// unambiguously and so Apply can map them to the correct calendar
/// slot in the inverter.
#[derive(Debug, Clone, PartialEq)]
pub struct ChargeWindow {
    pub start_min: u16,
    pub end_min: u16,
    pub tomorrow: bool,
    pub rate: f64,
}

/// The planner's recommendation.
///
/// The objective is **minimum SOC across the forward window**, not
/// end-of-day target SOC. A battery might end at 60% but dip to 5%
/// overnight before solar arrives — the end-SOC view would say
/// "fine", the user would say "charge anyway". The planner finds the
/// *lowest SOC hour* in the simulation and asks for enough charge to
/// lift the trough above the user-configured `min_soc_pct`.
#[derive(Debug, Clone, PartialEq)]
pub enum PlanRecommendation {
    /// No overnight charge needed — the projected trough across the
    /// forward window is already at or above the minimum.
    NoChargeNeeded {
        /// Current SOC at the moment of the plan request, %.
        current_soc_pct: f64,
        /// The user's configured minimum-allowable SOC, %.
        min_soc_pct: f64,
        /// The lowest SOC observed in the simulation, %.
        observed_min_soc_pct: f64,
    },
    /// Charge `kwh` AC in the window; the trough then lands at
    /// `after_min_soc_pct` (at or above `min_soc_pct`).
    Charge {
        window: ChargeWindow,
        /// AC kWh to draw from the grid, per night.
        kwh: f64,
        /// The user's configured minimum-allowable SOC, %.
        min_soc_pct: f64,
        /// The lowest SOC observed in the uncharged simulation, %.
        observed_min_soc_pct: f64,
        /// The lowest SOC after the charge is applied (measured across
        /// the hours the charge can influence — from the end of the
        /// charge window onwards), %.
        after_min_soc_pct: f64,
        /// Current SOC at the moment of the plan request, %.
        current_soc_pct: f64,
        /// Human-readable rationale shown under the recommendation.
        rationale: String,
        /// Per-hour SOC trajectory when the recommended charge is
        /// applied to every window occurrence in the forward horizon.
        /// The Battery tab chart overlays it as a dashed line on top
        /// of the recorded SOC history so the user can see what
        /// enacting the recommendation actually does. Empty when the
        /// planner couldn't size an injection (no window run).
        with_charge_series: Vec<(i64, f64)>,
        /// Tomorrow's grid import under the recommended plan, kWh — the
        /// window's grid draw (once per occurrence starting tomorrow;
        /// the what-if sim models the charge as free surplus so its own
        /// import for window hours is zero and the draw must be added
        /// back) plus the residual import of tomorrow's what-if hours.
        /// Lets the Tomorrow tiles agree with the plan instead of the
        /// uncharged simulation.
        import_tomorrow_with_charge_kwh: f64,
        /// Tomorrow's grid export under the recommended plan, kWh
        /// (tomorrow's what-if hours, summed).
        export_tomorrow_with_charge_kwh: f64,
    },
    /// Hold-through-window strategy (issue #359): a slot spanning the
    /// whole cheap window with target `target_soc_pct`. The inverter
    /// charges to the target, then holds it while the grid supplies the
    /// house until the window ends. Fields mirror [`Self::Charge`]; `kwh`
    /// is the AC energy drawn into the battery, not the house's share.
    ChargeAndHold {
        window: ChargeWindow,
        /// The slot's target SOC, % — the register value written.
        target_soc_pct: u8,
        /// Which strategy chose the target: `HoldWindow` or `Cheapest`.
        strategy: PlanStrategy,
        kwh: f64,
        min_soc_pct: f64,
        observed_min_soc_pct: f64,
        after_min_soc_pct: f64,
        current_soc_pct: f64,
        rationale: String,
        with_charge_series: Vec<(i64, f64)>,
        import_tomorrow_with_charge_kwh: f64,
        export_tomorrow_with_charge_kwh: f64,
    },
    /// Inputs insufficient for a plan (no tariff config, no
    /// consumption history, etc.) — the UI shows a reason, not zeros.
    NoPlan { reason: String },
}

/// Inputs the planner needs beyond the Phase 1 predictions.
#[derive(Debug, Clone)]
pub struct PlanInputs<'a> {
    /// Phase 1 battery simulation across the forward window (today's
    /// remaining hours + tomorrow). Empty = no projection available.
    pub simulation: &'a SimulationOutput,
    /// The original hourly inputs the forecast used to produce
    /// `simulation`. Required by the planner to re-run the simulation
    /// with the proposed charge applied — the v2 fix for the analytic
    /// "uniform lift" bug — see `plan_overnight_charge`. `None` keeps
    /// the legacy analytic-lift behaviour (suitable for callers that
    /// don't have the per-hour solar/consumption vectors handy, e.g.
    /// older tests).
    pub sim_hours: Option<&'a [SimHourInput]>,
    /// Simulation params (capacity, efficiencies, rates) for the
    /// what-if recomputation.
    pub params: &'a SimulationParams,
    /// Import tariff; None or flat = no cheap window to exploit.
    pub import_tariff: Option<&'a TariffConfig>,
    /// The user's configured minimum-allowable SOC, %. The planner
    /// sizes the charge to keep every hour of the simulation at or
    /// above this threshold.
    pub target_soc_pct: f64,
    /// Predicted consumption for tomorrow, kWh (for the rationale text).
    pub consumption_tomorrow_kwh: f64,
    /// Whether the consumption history was sufficient (Phase 1 gate).
    pub consumption_sufficient: bool,
    /// Current SOC at the moment of the request, % (sourced from the
    /// live snapshot so the user can see the planner is reading fresh
    /// data — a stuck value here would mean the page isn't refetching).
    pub current_soc_pct: f64,
    /// The planning moment (unix seconds, local interpretation). Anchors
    /// every "has this window's occurrence started yet?" decision, so a
    /// forward-only hour series is grouped into occurrences by wall-clock
    /// time rather than by its own first date. The minute-of-day used to
    /// pick the tariff window is derived from this.
    pub now_ts: i64,
    /// Plan the cheap window that started at this instant and is still
    /// under way, instead of the next one (issue #404): the slot keeps its
    /// start and is sized from the series' first hour. `None` for every
    /// normal plan. Only the window pick and the occurrence use it; the
    /// Tomorrow figures still follow `now_ts`.
    pub running_window_start: Option<i64>,
    /// Plan every cheap window, not just the cheapest (issue #453): plan
    /// the next cheap window ahead and judge it only up to the one after.
    /// `false` is the original one-charge-a-day planner.
    pub every_cheap_window: bool,
    /// The reserve in `params` is the Battery Cutoff, on firmware that
    /// ignores Minimum SOC (issue #541), so the explanation names it that.
    pub reserve_is_battery_cutoff: bool,
}

impl PlanInputs<'_> {
    /// What the explanation calls the level the battery stops at: the
    /// Battery Cutoff on firmware that ignores Minimum SOC (issue #541),
    /// otherwise the reserve.
    pub(crate) fn reserve_name(&self) -> &'static str {
        if self.reserve_is_battery_cutoff {
            "Battery Cutoff"
        } else {
            "reserve"
        }
    }

    /// The cheap window this plan is for (see [`plan_window`]).
    pub(crate) fn charge_window(&self, tariff: &TariffConfig) -> Option<ChargeWindow> {
        plan_window(tariff, self.window_pick_minute(), self.every_cheap_window)
    }

    /// The windows whose next occurrence ends this plan's horizon: every
    /// cheap window when planning each of them (`window`, the
    /// [`Self::charge_window`], is the first), otherwise just `window`.
    pub(crate) fn horizon_windows(
        &self,
        tariff: &TariffConfig,
        window: &ChargeWindow,
    ) -> Vec<ChargeWindow> {
        if self.every_cheap_window {
            cheap_import_windows(tariff, self.window_pick_minute(), 30)
        } else {
            vec![window.clone()]
        }
    }

    /// Which occurrence of the cheap window to plan.
    pub(crate) fn occurrence_at(&self) -> OccurrenceAt {
        match self.running_window_start {
            Some(start) => OccurrenceAt::Running(start),
            None => OccurrenceAt::NextFrom(self.now_ts),
        }
    }

    /// The local minute of day the cheap window is picked from: the running
    /// window's own start, so it is that window that's picked.
    pub(crate) fn window_pick_minute(&self) -> u16 {
        chrono::DateTime::from_timestamp(self.running_window_start.unwrap_or(self.now_ts), 0)
            .map(|dt| {
                let local = dt.with_timezone(&chrono::Local);
                local.hour() as u16 * 60 + local.minute() as u16
            })
            .unwrap_or(0)
    }
}

/// Every tariff slot occurrence in the forward 24 h cycle that is at
/// least `min_duration_min` long, including the wrapping window formed
/// by matching boundary rows. Shared by the cheapest-import and
/// best-export pickers; the sort order is the caller's business.
fn normalized_tariff_runs(tariff: &TariffConfig) -> Vec<(u16, u16, f64)> {
    let mut runs: Vec<(u16, u16, f64)> = Vec::new();
    for (start, end, rate) in tariff.parsed_slots() {
        let (Some(start), Some(end)) = (start, end) else {
            continue;
        };
        if end <= start {
            continue;
        }

        if let Some((_, previous_end, previous_rate)) = runs.last_mut() {
            if *previous_end == start && (*previous_rate - rate).abs() < 1e-12 {
                *previous_end = end;
                continue;
            }
        }
        runs.push((start, end, rate));
    }
    runs
}

fn tariff_window_candidates(
    tariff: &TariffConfig,
    now_min: u16,
    min_duration_min: u16,
) -> Vec<ChargeWindow> {
    let runs = normalized_tariff_runs(tariff);
    // Occurrences of each slot in the forward 24 h cycle. A 02:00–05:00
    // off-peak recurs each night, so `now_min` only determines WHICH 24 h
    // slice is closest — never whether the slot is reachable tomorrow.
    let mut candidates: Vec<ChargeWindow> = Vec::new();
    for &(base_start, base_end, rate) in &runs {
        // Shift the slot into the [now_min, now_min+1440) window. If the
        // slot started before `now_min`, its next occurrence is +1440.
        let offset_start: u16 = if base_start < now_min { 1440 } else { 0 };
        let slot_start = base_start + offset_start;
        let slot_end = base_end + offset_start;
        if slot_end <= slot_start {
            continue;
        }
        if slot_end - slot_start < min_duration_min {
            continue;
        }
        candidates.push(ChargeWindow {
            start_min: base_start,
            end_min: base_end,
            tomorrow: offset_start != 0,
            rate,
        });
    }
    // A tariff is represented as a 24-hour list, so one continuous cheap
    // period can be split between the final row of one day and the first row
    // of the next. Treat matching boundary rows as one wrapping window;
    // otherwise a late-evening fragment can win and leave the useful
    // post-midnight part unused.
    if let (Some(&(first_start, first_end, first_rate)), Some(&(last_start, last_end, last_rate))) =
        (runs.first(), runs.last())
    {
        if runs.len() > 1
            && first_start == 0
            && last_end == 1439
            && first_end > first_start
            && last_start < last_end
            && (first_rate - last_rate).abs() < 1e-12
        {
            let start = last_start;
            let end = first_end;
            let duration = 1440 - start + end;
            if duration >= min_duration_min {
                candidates.push(ChargeWindow {
                    start_min: start,
                    end_min: end,
                    tomorrow: start < now_min,
                    rate: first_rate,
                });
            }
        }
    }
    candidates
}

/// Parse the tariff's cheapest contiguous window that starts at or
/// after `now_min` and is at least `min_duration_min` long. Ties break
/// to the earlier window. Pure helper exposed for tests.
pub fn cheapest_import_window(
    tariff: &TariffConfig,
    now_min: u16,
    min_duration_min: u16,
) -> Option<ChargeWindow> {
    let mut candidates = tariff_window_candidates(tariff, now_min, min_duration_min);
    // Cheapest first; ties to the earlier window.
    candidates.sort_by(|a, b| {
        a.rate
            .partial_cmp(&b.rate)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then((a.tomorrow as u8).cmp(&(b.tomorrow as u8)))
            .then(window_duration_minutes(b).cmp(&window_duration_minutes(a)))
    });
    candidates.into_iter().next()
}

/// Two rates closer than this, £/kWh, are one price (0.05p): absorbs the
/// rounding in rates typed in or derived from a supplier (issue #453).
pub const CHEAP_RATE_TOLERANCE: f64 = 0.0005;

/// Every cheap window of the tariff (issue #453): each cheap period at
/// least `min_duration_min` long, in the order they next start from
/// `now_min`. A rate within [`CHEAP_RATE_TOLERANCE`] of the cheapest
/// window's is cheap, and touching cheap rows are one period however their
/// rates round, so a charge is sized to last past all of it. A window
/// already under way at `now_min` next starts tomorrow, so it comes last.
/// A tariff with one cheap period gives one window.
pub fn cheap_import_windows(
    tariff: &TariffConfig,
    now_min: u16,
    min_duration_min: u16,
) -> Vec<ChargeWindow> {
    let Some(cheapest) = tariff_window_candidates(tariff, now_min, min_duration_min)
        .iter()
        .map(|w| w.rate)
        .min_by(f64::total_cmp)
    else {
        return Vec::new();
    };
    let mut periods: Vec<(u16, u16, f64)> = Vec::new();
    for (start, end, rate) in normalized_tariff_runs(tariff) {
        if (rate - cheapest).abs() > CHEAP_RATE_TOLERANCE {
            continue;
        }
        match periods.last_mut() {
            Some((_, previous_end, previous_rate)) if *previous_end == start => {
                *previous_end = end;
                *previous_rate = previous_rate.min(rate);
            }
            _ => periods.push((start, end, rate)),
        }
    }
    // A period running to midnight and one from midnight are one period.
    if let (Some(&(0, first_end, first_rate)), Some(&(_, 1439, _))) =
        (periods.first(), periods.last())
    {
        if periods.len() > 1 {
            periods.remove(0);
            if let Some((_, end, rate)) = periods.last_mut() {
                *end = first_end;
                *rate = rate.min(first_rate);
            }
        }
    }
    let mut windows: Vec<ChargeWindow> = periods
        .into_iter()
        .filter(|&(start, end, _)| {
            let length = if end > start {
                end - start
            } else {
                1440 - start + end
            };
            length >= min_duration_min
        })
        .map(|(start_min, end_min, rate)| ChargeWindow {
            start_min,
            end_min,
            tomorrow: start_min < now_min,
            rate,
        })
        .collect();
    windows.sort_by_key(|w| (w.start_min + 1440 - now_min) % 1440);
    windows
}

/// The cheap window a plan made at `now_min` is for: with `every` the next
/// cheap window to start (issue #453), otherwise
/// [`cheapest_import_window`]'s pick. Every place that decides which window
/// is planned (the planner, the due-checks, the replan's cycle) asks this,
/// so they always agree.
pub fn plan_window(tariff: &TariffConfig, now_min: u16, every: bool) -> Option<ChargeWindow> {
    if every {
        cheap_import_windows(tariff, now_min, 30).into_iter().next()
    } else {
        cheapest_import_window(tariff, now_min, 30)
    }
}

/// When the next cheap import window starts after `from_ts` (issue #407): the
/// instant an export ending at `from_ts` must hold the house until. With no
/// cheap window inside the forecast it is the end of the series, the same
/// horizon the export advice uses. `None` when `from_ts` isn't inside the
/// series at all, since nothing is known about the hours after it.
pub fn next_cheap_window_start(
    sim_hours: &[SimHourInput],
    import_tariff: &TariffConfig,
    from_ts: i64,
    every_cheap_window: bool,
) -> Option<i64> {
    let series_end = sim_hours.last()?.timestamp + 3600;
    if from_ts >= series_end {
        return None;
    }
    let local = chrono::DateTime::from_timestamp(from_ts, 0)?.with_timezone(&chrono::Local);
    let from_min = local.hour() as u16 * 60 + local.minute() as u16;
    Some(
        plan_window(import_tariff, from_min, every_cheap_window)
            .and_then(|window| {
                window_occurrences(sim_hours, &window)
                    .into_iter()
                    .map(|occurrence| occurrence.start_ts)
                    .find(|start| *start >= from_ts)
            })
            .unwrap_or(series_end),
    )
}

/// Whether a plan made at `now` needs the forecast's current hour: the
/// cheap window it picks starts later within this hour. The forecast's
/// hours otherwise start at the next full hour, so the plan couldn't see
/// the charge before it and sized the slot that much longer (Intelligent
/// Octopus Go's 23:30 planned at 23:05 lost 23:30–00:00). Any other plan
/// keeps the forward-only series: the current hour would add time already
/// gone.
pub fn plan_needs_current_hour(
    tariff: Option<&TariffConfig>,
    now: chrono::DateTime<chrono::Local>,
    every_cheap_window: bool,
) -> bool {
    let now_min = now.hour() as u16 * 60 + now.minute() as u16;
    tariff
        .and_then(|tariff| plan_window(tariff, now_min, every_cheap_window))
        .is_some_and(|window| {
            !window.tomorrow && window.start_min >= now_min && window.start_min / 60 == now_min / 60
        })
}

/// The tariff's best contiguous window to SELL into — the highest-rate
/// slot occurrence at or after `now_min`, at least `min_duration_min`
/// long. Same tie-breaks as [`cheapest_import_window`], mirrored.
pub fn best_export_window(
    tariff: &TariffConfig,
    now_min: u16,
    min_duration_min: u16,
) -> Option<ChargeWindow> {
    let mut candidates = tariff_window_candidates(tariff, now_min, min_duration_min);
    // Highest rate first; ties to the earlier window.
    candidates.sort_by(|a, b| {
        b.rate
            .partial_cmp(&a.rate)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then((a.tomorrow as u8).cmp(&(b.tomorrow as u8)))
            .then(window_duration_minutes(b).cmp(&window_duration_minutes(a)))
    });
    candidates.into_iter().next()
}

/// A minute of the day as `HH:MM`, wrapping past midnight.
pub(crate) fn hhmm(minutes: u16) -> String {
    let minutes = minutes % 1440;
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// Round a requested AC energy amount up to the number of whole minutes it
/// takes at the inverter's maximum charge rate. The extra fraction of a
/// minute is intentional: a schedule must not under-deliver the requested
/// energy because the inverter only accepts minute-resolution slots.
fn charge_duration_minutes(kwh: f64, max_charge_kw: f64) -> u16 {
    if !kwh.is_finite() || kwh <= 0.0 || !max_charge_kw.is_finite() || max_charge_kw <= 0.0 {
        return 0;
    }
    (kwh / max_charge_kw * 60.0).ceil().clamp(1.0, 1439.0) as u16
}

/// Shorten a tariff window from its start while never extending beyond the
/// tariff period it came from. The returned window is the actual slot to
/// write to the inverter (charge) or reason about (export), not merely the
/// tariff window used to find the opportunity.
fn charge_window_for_duration(base: &ChargeWindow, duration_min: u16) -> ChargeWindow {
    let available = window_duration_minutes(base);
    let duration = duration_min.min(available);
    let end_min = (base.start_min as u32 + duration as u32) % 1440;
    // A duration that lands exactly on midnight encodes a 00:00 end — the
    // register value that reads as a disabled/ambiguous slot on the
    // inverter. End a minute earlier instead, so the simulation, the
    // reported kWh, and the written slot all agree on the same window.
    let end_min = if duration > 0 && end_min == 0 {
        1439
    } else {
        end_min
    };
    ChargeWindow {
        end_min: end_min as u16,
        ..base.clone()
    }
}

fn window_duration_minutes(window: &ChargeWindow) -> u16 {
    if window.end_min > window.start_min {
        window.end_min - window.start_min
    } else if window.end_min < window.start_min {
        1440 - window.start_min + window.end_min
    } else {
        0
    }
}

fn format_duration(minutes: u16) -> String {
    if minutes >= 60 {
        format!("{}h {:02}m", minutes / 60, minutes % 60)
    } else {
        format!("{}m", minutes)
    }
}

fn window_overlap_hours(timestamp: i64, window: &ChargeWindow) -> f64 {
    absolute_window_overlap_hours(timestamp, window.start_min, window.end_min, &chrono::Local)
}

fn window_overlap_segments(timestamp: i64, window: &ChargeWindow) -> Vec<(f64, f64)> {
    absolute_window_overlap_segments(timestamp, window.start_min, window.end_min, &chrono::Local)
}

fn energy_on_local_day<Tz, F>(
    series: &[SimHourResult],
    date: NaiveDate,
    timezone: &Tz,
    value: F,
) -> f64
where
    Tz: TimeZone,
    F: Fn(&SimHourResult) -> f64,
{
    series
        .iter()
        .map(|hour| {
            let day_fraction: f64 = local_day_overlap_segments(hour.timestamp, date, timezone)
                .iter()
                .map(|(start, end)| end - start)
                .sum();
            value(hour) * day_fraction
        })
        .sum()
}

fn segment_intersection_hours(left: &[(f64, f64)], right: &[(f64, f64)]) -> f64 {
    left.iter()
        .flat_map(|(left_start, left_end)| {
            right.iter().filter_map(move |(right_start, right_end)| {
                let start = left_start.max(*right_start);
                let end = left_end.min(*right_end);
                (end > start).then_some(end - start)
            })
        })
        .sum()
}

fn occurrence_charge_on_local_day<Tz: TimeZone>(
    sim_hours: &[SimHourInput],
    occurrence: &WindowOccurrence,
    window: &ChargeWindow,
    date: NaiveDate,
    timezone: &Tz,
    max_charge_kw: f64,
) -> f64 {
    occurrence
        .run
        .iter()
        .filter_map(|&index| sim_hours.get(index))
        .map(|hour| {
            let day_segments = local_day_overlap_segments(hour.timestamp, date, timezone);
            let window_segments = absolute_window_overlap_segments(
                hour.timestamp,
                window.start_min,
                window.end_min,
                timezone,
            );
            max_charge_kw * segment_intersection_hours(&day_segments, &window_segments)
        })
        .sum()
}

/// Outcome of re-running the forward simulation with a proposed charge
/// applied. Used by the planner to size the recommendation against the
/// *real* post-charge trajectory instead of an analytic estimate.
#[derive(Debug, Clone)]
struct ChargeOutcome {
    /// Lowest SOC across the hours the charge can influence — from the
    /// end of the charge window up to the next cheap-period occurrence, %.
    trough_pct: f64,
    /// SOC at the end of the charge-window occurrence, % — the level the
    /// inverter's slot target must be set to.
    #[allow(dead_code)]
    charge_level_pct: f64,
    /// Hour index where the NEXT cheap-period occurrence begins (the
    /// one-cycle horizon boundary), or `None` when no further occurrence
    /// exists in the horizon.
    next_occurrence_start: Option<usize>,
    /// The hours the floor is judged across (see [`post_range`]).
    post: (usize, usize),
    /// Full hourly SOC series produced by the what-if simulation. The
    /// planner slices this at `next_occurrence_start` for the UI's
    /// "assuming charge" overlay; the Tomorrow tiles read import/export
    /// across the whole horizon so a calendar-day summary never stops
    /// mid-evening.
    series: Vec<SimHourResult>,
}

impl ChargeOutcome {
    /// Whether the what-if trajectory holds `floor` (see [`floor_held`]).
    fn holds(&self, sim_hours: &[SimHourInput], params: &SimulationParams, floor: f64) -> bool {
        !self.series.is_empty()
            && floor_held(
                &self.series,
                sim_hours,
                params,
                self.post.0,
                self.post.1,
                floor,
            )
    }
}

/// Indices (into `sim_hours`) of every contiguous run of hours that
/// overlap the window. A run may cross midnight.
fn window_runs(sim_hours: &[SimHourInput], window: &ChargeWindow) -> Vec<Vec<usize>> {
    let mut runs: Vec<Vec<usize>> = Vec::new();
    for (i, h) in sim_hours.iter().enumerate() {
        let hit = window_overlap_hours(h.timestamp, window) > 0.0;
        if !hit {
            continue;
        }
        match runs.last_mut() {
            // Consecutive hit — extend the current run.
            Some(run) if run.last() == Some(&(i - 1)) => run.push(i),
            // First hit of a new occurrence — start a fresh run.
            _ => runs.push(vec![i]),
        }
    }
    runs
}

/// One occurrence of the window in the forward series: the contiguous
/// run of overlapping hours plus the wall-clock instant the window's
/// `start_min` falls on for that occurrence. The start instant is what
/// distinguishes an occurrence that is still in the future from one
/// that has already begun (or finished) by the planning moment.
#[derive(Debug, Clone)]
struct WindowOccurrence {
    run: Vec<usize>,
    start_ts: i64,
}

impl WindowOccurrence {
    fn first_index(&self) -> usize {
        *self.run.first().expect("non-empty run")
    }
}

/// Group the window's hour runs into occurrences, each annotated with the
/// instant its `start_min` begins. A run's first hour can sit anywhere
/// inside the window (the series is forward-only, so a run may open
/// mid-window); for a window that wraps midnight a run starting after
/// midnight belongs to an occurrence that began on the previous calendar
/// day. Local timestamps that don't exist (DST spring-forward) drop the
/// occurrence rather than guessing an offset.
fn window_occurrences(sim_hours: &[SimHourInput], window: &ChargeWindow) -> Vec<WindowOccurrence> {
    use chrono::TimeZone;
    window_runs(sim_hours, window)
        .into_iter()
        .filter_map(|run| {
            let first = sim_hours.get(*run.first()?)?;
            let dt =
                chrono::DateTime::from_timestamp(first.timestamp, 0)?.with_timezone(&chrono::Local);
            let minute_of_day = dt.hour() as u16 * 60 + dt.minute() as u16;
            let wraps = window.end_min <= window.start_min;
            let date = if wraps && minute_of_day < window.end_min {
                dt.date_naive() - chrono::Duration::days(1)
            } else {
                dt.date_naive()
            };
            let naive = date.and_hms_opt(
                window.start_min as u32 / 60,
                (window.start_min % 60) as u32,
                0,
            )?;
            let start_ts = chrono::Local
                .from_local_datetime(&naive)
                .earliest()
                .or_else(|| chrono::Local.from_local_datetime(&naive).single())
                .map(|dt| dt.timestamp())?;
            Some(WindowOccurrence { run, start_ts })
        })
        .collect()
}

/// Which occurrence of a window the planner sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OccurrenceAt {
    /// The first one starting at or after this moment: the normal plan.
    NextFrom(i64),
    /// The one that started at this instant, still under way (issue #404).
    Running(i64),
}

impl From<i64> for OccurrenceAt {
    fn from(now_ts: i64) -> Self {
        Self::NextFrom(now_ts)
    }
}

/// The planner's one-cycle selection: the first occurrence that STARTS at
/// or after `now_ts`, plus the hour index where the following occurrence
/// begins (the one-cycle horizon boundary — `None` when no further
/// occurrence exists in the series). An occurrence already in progress at
/// `now_ts` is skipped: `cheapest_import_window` plans for the next full
/// window, not for the tail of the current one.
///
/// With [`OccurrenceAt::Running`] it is instead the occurrence that started
/// at that instant and is still under way (issue #404), or nothing when it
/// has no hours left in the series: never the next day's, which would plan
/// a charge that can't happen tonight.
fn first_reachable_occurrence(
    sim_hours: &[SimHourInput],
    window: &ChargeWindow,
    at: impl Into<OccurrenceAt>,
) -> (Option<WindowOccurrence>, Option<usize>) {
    first_reachable_occurrence_in(sim_hours, window, std::slice::from_ref(window), at)
}

/// [`first_reachable_occurrence`] with the horizon ending at the next
/// occurrence of any of `horizon` (issue #453): the first hour of the
/// earliest one that starts after the selected occurrence. With `horizon`
/// just `[window]` that is the same window's next occurrence.
fn first_reachable_occurrence_in(
    sim_hours: &[SimHourInput],
    window: &ChargeWindow,
    horizon: &[ChargeWindow],
    at: impl Into<OccurrenceAt>,
) -> (Option<WindowOccurrence>, Option<usize>) {
    let occurrences = window_occurrences(sim_hours, window);
    let position = match at.into() {
        OccurrenceAt::Running(start) => {
            match occurrences.iter().position(|occ| occ.start_ts == start) {
                Some(position) => position,
                None => return (None, None),
            }
        }
        OccurrenceAt::NextFrom(now_ts) => occurrences
            .iter()
            .position(|occ| occ.start_ts >= now_ts)
            // All occurrences started before `now` (possible only for callers
            // whose series isn't forward-only): fall back to the last one so
            // the plan still has a window to size against.
            .unwrap_or(occurrences.len().saturating_sub(1)),
    };
    let Some(selected) = occurrences.get(position).cloned() else {
        return (None, None);
    };
    let next_start = horizon
        .iter()
        .flat_map(|w| window_occurrences(sim_hours, w))
        .filter(|occ| occ.start_ts > selected.start_ts)
        .min_by_key(|occ| occ.start_ts)
        .map(|occ| occ.first_index());
    (Some(selected), next_start)
}

/// Re-run the forward simulation with `kwh_ac` of grid charging applied
/// across the given window-run hours, and report the resulting trough
/// plus the SOC reached at the end of the run. Test-only: the production
/// planner sizes whole-minute max-rate slots via
/// [`simulate_with_max_rate`] instead.
///
/// The grid charge is injected by lifting each window hour's supply to
/// `per_hour_ac` above whatever the home's load was already consuming:
/// `solar += per_hour_ac + max(0, consumption - solar)`. The load offset
/// matters — the eco-mode simulator only charges from *surplus*, so
/// without it a charge scheduled during an overnight-deficit hour would
/// never reach the battery at all. With the offset, the hour's net
/// becomes exactly `per_hour_ac` above its uncharged net, which is the
/// physics of "grid powers the home and charges the battery
/// simultaneously".
#[cfg(test)]
fn simulate_with_charge(
    sim_hours: &[SimHourInput],
    params: &SimulationParams,
    run: &[usize],
    kwh_ac: f64,
) -> ChargeOutcome {
    if run.is_empty() {
        return ChargeOutcome {
            trough_pct: f64::NAN,
            charge_level_pct: f64::NAN,
            next_occurrence_start: None,
            post: (0, 0),
            series: Vec::new(),
        };
    }
    let mut hours: Vec<SimHourInput> = sim_hours.to_vec();
    let per_hour_ac = kwh_ac / run.len() as f64;
    for &i in run {
        if let Some(h) = hours.get_mut(i) {
            let unmet_load = h.net_load_kwh();
            h.solar_kwh += per_hour_ac + unmet_load;
        }
    }
    let sim = crate::forecast::simulate::simulate_battery(&hours, params);
    let last_of_run = *run.last().expect("non-empty run");
    let charge_level_pct = sim.hours.get(last_of_run).map(|h| h.soc_pct).unwrap_or(0.0);
    let post = &sim.hours[(last_of_run + 1).min(sim.hours.len())..];
    let trough_pct = if post.is_empty() {
        charge_level_pct
    } else {
        post.iter().map(|h| h.soc_pct).fold(f64::INFINITY, f64::min)
    };
    let post = post_range(last_of_run, sim.hours.len());
    ChargeOutcome {
        trough_pct,
        charge_level_pct,
        next_occurrence_start: None,
        post,
        series: sim.hours,
    }
}

#[derive(Debug, Clone)]
struct PlannerSimulation {
    series: Vec<SimHourResult>,
    export_kwh: f64,
}

/// Simulate hourly inputs while applying optional timed charge and export
/// actions to only the absolute-time portions of their selected occurrences.
/// Each hour is split at every action boundary, so ordinary household load
/// remains in the Eco balance outside a partial window.
fn simulate_planner_hours(
    sim_hours: &[SimHourInput],
    params: &SimulationParams,
    charge_run: Option<&[usize]>,
    charge_window: Option<&ChargeWindow>,
    export_run: Option<&[usize]>,
    export_window: Option<&ChargeWindow>,
    max_export_kw: f64,
) -> Option<PlannerSimulation> {
    let mut soc = params.start_soc_pct;
    let mut series = Vec::with_capacity(sim_hours.len());
    let mut export_kwh = 0.0;

    for (index, hour) in sim_hours.iter().copied().enumerate() {
        let charge_segments = if charge_run.is_some_and(|run| run.contains(&index)) {
            charge_window
                .map(|window| window_overlap_segments(hour.timestamp, window))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let export_segments = if export_run.is_some_and(|run| run.contains(&index)) {
            export_window
                .map(|window| window_overlap_segments(hour.timestamp, window))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut active_segments = charge_segments.clone();
        active_segments.extend(export_segments.iter().copied());
        let mut boundaries = split_hour_segments(&active_segments);
        // `split_hour_segments` already includes the whole bucket, but the
        // action flag is based on whichever individual action owns the
        // midpoint. Keep its boundaries and recompute that ownership below.
        let mut combined = SimHourResult {
            timestamp: hour.timestamp,
            soc_pct: soc,
            import_kwh: 0.0,
            export_kwh: 0.0,
            charge_kwh: 0.0,
            discharge_kwh: 0.0,
        };
        for (start, end, _) in boundaries.drain(..) {
            let midpoint = (start + end) / 2.0;
            let charge_inside = charge_segments.iter().any(|(active_start, active_end)| {
                midpoint >= *active_start && midpoint < *active_end
            });
            let export_inside = export_segments.iter().any(|(active_start, active_end)| {
                midpoint >= *active_start && midpoint < *active_end
            });
            // Each part free or wholly held (`held_parts`), so a
            // dispatch hold is never applied twice.
            for (mut segment_hour, fraction) in hour.held_parts(end - start) {
                let segment_params = SimulationParams {
                    start_soc_pct: soc,
                    ..*params
                };
                if charge_inside {
                    // Grid supply covers the otherwise-unmet household load and
                    // charges at the inverter maximum for the active segment.
                    let charge_ac = params.max_charge_kw * fraction;
                    let unmet_load = hour.net_load_kwh();
                    segment_hour.solar_kwh += charge_ac + unmet_load * fraction;
                } else if export_inside {
                    // Export uses only spare discharge capacity after the home
                    // load. The virtual load exists for this segment only.
                    // A dispatch hold pauses the export for its share of the
                    // hour, as it pauses any other discharge.
                    let net_load_kw = hour.net_load_kwh();
                    let spare_kw = (max_export_kw - net_load_kw).max(0.0);
                    let injection = spare_kw * fraction * segment_hour.discharge_share();
                    segment_hour.solar_kwh -= injection;
                    export_kwh += injection;
                }
                let res = simulate_battery_segment(segment_hour, &segment_params, fraction)?;
                soc = res.soc_pct;
                combined.soc_pct = res.soc_pct;
                combined.import_kwh += res.import_kwh;
                combined.export_kwh += res.export_kwh;
                combined.charge_kwh += res.charge_kwh;
                combined.discharge_kwh += res.discharge_kwh;
            }
        }
        series.push(combined);
    }

    Some(PlannerSimulation { series, export_kwh })
}

/// Re-run the simulation with the charge rate fixed at the inverter maximum
/// and the charge window providing the variable. Only the first window
/// occurrence is charged; after that the simulation returns to Eco until
/// the next cheap period, when a fresh recommendation is expected.
#[cfg(test)]
fn simulate_with_max_rate(
    sim_hours: &[SimHourInput],
    params: &SimulationParams,
    window: &ChargeWindow,
    at: impl Into<OccurrenceAt>,
) -> ChargeOutcome {
    simulate_with_max_rate_in(sim_hours, params, window, std::slice::from_ref(window), at)
}

/// [`simulate_with_max_rate`] with the horizon ending at the next
/// occurrence of any of `horizon` (see [`first_reachable_occurrence_in`]).
fn simulate_with_max_rate_in(
    sim_hours: &[SimHourInput],
    params: &SimulationParams,
    window: &ChargeWindow,
    horizon: &[ChargeWindow],
    at: impl Into<OccurrenceAt>,
) -> ChargeOutcome {
    let (selected, next_occurrence_start) =
        first_reachable_occurrence_in(sim_hours, window, horizon, at);
    let Some(first_run) = selected.map(|occ| occ.run) else {
        return ChargeOutcome {
            trough_pct: f64::NAN,
            charge_level_pct: f64::NAN,
            next_occurrence_start: None,
            post: (0, 0),
            series: Vec::new(),
        };
    };
    let post_end = next_occurrence_start.unwrap_or(sim_hours.len());

    let Some(sim) = simulate_planner_hours(
        sim_hours,
        params,
        Some(&first_run),
        Some(window),
        None,
        None,
        0.0,
    ) else {
        return ChargeOutcome {
            trough_pct: f64::NAN,
            charge_level_pct: f64::NAN,
            next_occurrence_start: None,
            post: (0, 0),
            series: Vec::new(),
        };
    };
    let last_of_first = *first_run.last().expect("non-empty run");
    let charge_level_pct = sim
        .series
        .get(last_of_first)
        .map(|h| h.soc_pct)
        .unwrap_or(0.0);
    let post = &sim.series[(last_of_first + 1).min(post_end)..post_end];
    let trough_pct = if post.is_empty() {
        charge_level_pct
    } else {
        post.iter().map(|h| h.soc_pct).fold(f64::INFINITY, f64::min)
    };
    ChargeOutcome {
        trough_pct,
        charge_level_pct,
        next_occurrence_start,
        post: post_range(last_of_first, post_end),
        series: sim.series,
    }
}

/// How close to the reserve, in percentage points, counts as sitting at it.
const AT_RESERVE_TOLERANCE_PCT: f64 = 0.05;

/// The hours an action ending at hour `last` can still change, up to the
/// next cycle boundary `end`, as `(first, end)`. With no hours left after
/// the window, the window's own last hour stands in.
fn post_range(last: usize, end: usize) -> (usize, usize) {
    if last + 1 < end {
        (last + 1, end)
    } else {
        (last, last + 1)
    }
}

/// Whether the battery holds the user's minimum across `first..end` of
/// `series` (issue #360).
///
/// Dropping below a minimum is a miss, and so is running empty: ending an
/// hour at the reserve with demand the battery couldn't cover, i.e. the
/// house drawing from the grid. The simulation never discharges below the
/// reserve, so without that second test a minimum at or below the reserve
/// was always "held" and the plan never charged an empty battery. Merely
/// touching the reserve with nothing left to import is fine. A 0% minimum
/// is the user's "solar only" setting and always holds; a 100% reserve
/// (battery paused) never discharges, so charging can't stop the import.
fn floor_held(
    series: &[SimHourResult],
    sim_hours: &[SimHourInput],
    params: &SimulationParams,
    first: usize,
    end: usize,
    floor: f64,
) -> bool {
    if floor <= 0.0 {
        return true;
    }
    let reserve = params.reserve_soc_pct;
    let eta_d = params.discharge_efficiency.clamp(0.01, 1.0);
    let mut prev = first
        .checked_sub(1)
        .and_then(|i| series.get(i))
        .map(|h| h.soc_pct)
        .unwrap_or(params.start_soc_pct);
    for (i, hour) in series
        .iter()
        .enumerate()
        .take(end.min(series.len()))
        .skip(first)
    {
        if hour.soc_pct < floor {
            return false;
        }
        if reserve < 100.0 && hour.soc_pct <= reserve + AT_RESERVE_TOLERANCE_PCT {
            if let Some(input) = sim_hours.get(i) {
                // Only what the battery must supply: a dispatch hold leaves
                // its share of the hour to the grid.
                let deficit = input.net_load_kwh() * input.discharge_share();
                let usable_ac = (prev - reserve).max(0.0) / 100.0 * params.capacity_kwh * eta_d;
                if deficit > usable_ac + 1e-6 {
                    return false;
                }
            }
        }
        prev = hour.soc_pct;
    }
    true
}

/// Compute the recommendation. See [`PlanRecommendation`] for the cases.
pub fn plan_overnight_charge(inputs: &PlanInputs) -> PlanRecommendation {
    // Gate: no projection to reason about.
    if inputs.simulation.hours.is_empty() {
        return PlanRecommendation::NoPlan {
            reason: "no battery projection available — connect to the \
                     inverter and wait for forecast data"
                .to_string(),
        };
    }
    // Gate: the consumption prediction underpins the deficit estimate.
    if !inputs.consumption_sufficient {
        return PlanRecommendation::NoPlan {
            reason: "not enough consumption history to plan yet — about a \
                     week of data is needed"
                .to_string(),
        };
    }
    // Gate: without an import tariff there is no cheap window to aim at.
    let Some(tariff) = inputs.import_tariff else {
        return PlanRecommendation::NoPlan {
            reason: "no import tariff configured — set your day/night rates \
                     in Settings so the planner can find your cheapest window"
                .to_string(),
        };
    };
    let floor = inputs.target_soc_pct;

    // The planning moment (or the start of the window under way) drives
    // both the window pick (minute-of-day, with a 30-minute floor: shorter
    // windows can't meaningfully charge) and the one-cycle occurrence
    // anchoring below. The horizon ends at the next cheap window: the same
    // one tomorrow, or with every cheap window planned the next of them.
    let Some(base_window) = inputs.charge_window(tariff) else {
        return PlanRecommendation::NoPlan {
            reason: "no usable import window remaining today".to_string(),
        };
    };
    let horizon = inputs.horizon_windows(tariff, &base_window);

    // Clamp the AC ask by what the window + rate can physically deliver.
    let capacity = inputs.params.capacity_kwh;
    let window_hours = window_duration_minutes(&base_window) as f64 / 60.0;
    let deliverable_ac = inputs.params.max_charge_kw * window_hours;
    let eta = inputs.params.charge_efficiency.clamp(0.01, 1.0);

    // The recommendation is deliberately ONE charge cycle: the first
    // window occurrence starting at or after now, with everything after
    // the NEXT cheap period left to a fresh plan (fresh live SOC, fresh
    // forecast). `observed_end` is that boundary.
    let sim_hours = inputs.sim_hours.unwrap_or(&[]);
    let (selected, next_occurrence_start) =
        first_reachable_occurrence_in(sim_hours, &base_window, &horizon, inputs.occurrence_at());
    // A window under way with no hours left in the series can't be
    // charged any further; the rough estimate below is no plan for it.
    if inputs.running_window_start.is_some() && selected.is_none() {
        return PlanRecommendation::NoPlan {
            reason: "the cheap window under way has no time left to plan".to_string(),
        };
    }
    let observed_end = next_occurrence_start.unwrap_or(inputs.simulation.hours.len());
    // Where the SOC bottoms out before the next cheap period. The charge
    // asks for enough to lift this *trough* above the user's
    // `min_soc_pct`, not just the end-of-window — a battery that ends
    // fine but dips before tomorrow's fresh recommendation still needs a charge.
    let observed_min_soc_pct = inputs
        .simulation
        .hours
        .iter()
        .take(observed_end)
        .map(|h| h.soc_pct)
        .fold(f64::INFINITY, f64::min);
    // Judge the floor only across the hours a charge can change: from the
    // end of the selected window to the next cheap period. A dip before the
    // window is out of reach, and sending it down the charge path used to
    // shrink the slot to a meaningless minute.
    let aligned = selected
        .as_ref()
        .filter(|_| sim_hours.len() == inputs.simulation.hours.len());
    let (charge_needed, decision_low_pct) = match aligned {
        Some(occ) => {
            let last = *occ.run.last().expect("non-empty run");
            let (first, end) = post_range(last, observed_end);
            let low = inputs.simulation.hours[first..end.min(inputs.simulation.hours.len())]
                .iter()
                .map(|h| h.soc_pct)
                .fold(f64::INFINITY, f64::min);
            let held = floor_held(
                &inputs.simulation.hours,
                sim_hours,
                inputs.params,
                first,
                end,
                floor,
            );
            (!held, low)
        }
        // Without aligned hourly inputs, fall back to the whole horizon.
        None => (
            floor > 0.0 && observed_min_soc_pct < floor,
            observed_min_soc_pct,
        ),
    };
    if !charge_needed {
        return PlanRecommendation::NoChargeNeeded {
            current_soc_pct: inputs.current_soc_pct,
            min_soc_pct: floor,
            observed_min_soc_pct: decision_low_pct,
        };
    }
    let (fixable_trough, soc_at_window_end) = match (
        selected.as_ref(),
        sim_hours.len() == inputs.simulation.hours.len(),
    ) {
        (Some(occ), true) => {
            let last = *occ.run.last().expect("non-empty run");
            let end_soc = inputs.simulation.hours[last].soc_pct;
            let post = &inputs.simulation.hours[(last + 1).min(observed_end)..observed_end];
            let trough = if post.is_empty() {
                end_soc
            } else {
                post.iter().map(|h| h.soc_pct).fold(f64::INFINITY, f64::min)
            };
            (trough, end_soc)
        }
        _ => (observed_min_soc_pct, observed_min_soc_pct),
    };

    // Deficit: lift BOTH the post-window trough AND the window-end SOC
    // to the minimum. A charge that merely survives the trough but
    // leaves the battery below the floor all night is still a violation;
    // a charge that reaches the floor at 05:00 but dips below it by the
    // evening trough is the classic under-charge this v2 objective
    // exists to catch.
    let stored_needed_kwh =
        (floor - fixable_trough.min(soc_at_window_end)).max(0.0) / 100.0 * capacity;
    let ac_needed = stored_needed_kwh / eta;
    let initial_kwh = ac_needed.min(deliverable_ac);

    // Find the shortest whole-minute slot that holds the floor. The
    // maximum-rate simulation deliberately ends at the shortened slot;
    // subsequent hours therefore return to Eco and may discharge the
    // battery during the rest of the cheap period.
    let (
        window,
        kwh,
        after_min_soc_pct,
        with_charge_series,
        import_tomorrow_with_charge_kwh,
        export_tomorrow_with_charge_kwh,
        reaches_minimum,
    ) = if selected.is_some() {
        let max_duration_min = window_duration_minutes(&base_window);
        let full_outcome = simulate_with_max_rate_in(
            sim_hours,
            inputs.params,
            &base_window,
            &horizon,
            inputs.occurrence_at(),
        );
        let duration_min = if full_outcome.holds(sim_hours, inputs.params, floor) {
            let mut lo = 0u16; // known-failing: the uncharged post-window hours miss the floor
            let mut hi = max_duration_min; // known-good
            while hi - lo > 1 {
                let mid = lo + (hi - lo) / 2;
                let probe_window = charge_window_for_duration(&base_window, mid);
                let probe = simulate_with_max_rate_in(
                    sim_hours,
                    inputs.params,
                    &probe_window,
                    &horizon,
                    inputs.occurrence_at(),
                );
                if probe.holds(sim_hours, inputs.params, floor) {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
            hi
        } else {
            max_duration_min
        };
        let window = charge_window_for_duration(&base_window, duration_min);
        let outcome = simulate_with_max_rate_in(
            sim_hours,
            inputs.params,
            &window,
            &horizon,
            inputs.occurrence_at(),
        );
        // Derive the ask from the window itself: the midnight clamp can
        // shave a minute off `duration_min`, and the reported kWh must
        // match the window that is actually simulated and written.
        let kwh = inputs.params.max_charge_kw * window_duration_minutes(&window) as f64 / 60.0;
        // The "assuming charge" overlay stops at the next cheap-period
        // start: from that hour on, the next day's plan (fresh live SOC,
        // fresh forecast) takes over, so extending the line would pretend
        // this slot still governs the battery.
        let with_charge_end = outcome
            .next_occurrence_start
            .map(|i| (i + 1).min(outcome.series.len()))
            .unwrap_or(outcome.series.len());
        // Tomorrow's import/export under the plan, for the Tomorrow
        // tiles. The what-if sim models the charge as free surplus, so
        // add back only the portion of this first charge occurrence that
        // actually falls on tomorrow. Later occurrences are deliberately
        // not part of this recommendation. The residual reads the FULL
        // what-if horizon — a calendar-day summary must not stop at the
        // next cheap period.
        let local_date = |ts: i64| {
            chrono::DateTime::from_timestamp(ts, 0)
                .map(|dt| dt.with_timezone(&chrono::Local).date_naive())
        };
        // "Tomorrow" is literal: the local calendar day after the
        // planning moment, matching the Forecast page heading. The what-if
        // sim models grid charging as free surplus, so add back only the
        // selected occurrence's overlap that falls on that date. This also
        // keeps cross-midnight windows honest: same-day minutes are not
        // assigned to tomorrow, while their after-midnight tail is.
        let tomorrow_date = local_date(inputs.now_ts).map(|d| d + chrono::Duration::days(1));
        let (import_tw, export_tw) = match tomorrow_date {
            Some(td) => {
                let residual =
                    energy_on_local_day(&outcome.series, td, &chrono::Local, |h| h.import_kwh);
                let export =
                    energy_on_local_day(&outcome.series, td, &chrono::Local, |h| h.export_kwh);
                let first_charge_import = selected
                    .as_ref()
                    .map(|occ| {
                        occurrence_charge_on_local_day(
                            sim_hours,
                            occ,
                            &window,
                            td,
                            &chrono::Local,
                            inputs.params.max_charge_kw,
                        )
                    })
                    .unwrap_or(0.0);
                (first_charge_import + residual, export)
            }
            None => (0.0, 0.0),
        };
        (
            window,
            kwh,
            outcome.trough_pct,
            outcome
                .series
                .iter()
                .take(with_charge_end)
                .map(|h| (h.timestamp, h.soc_pct))
                .collect(),
            import_tw,
            export_tw,
            // The midnight clamp can shave a minute off the searched
            // duration, so allow a hair of slack on the SOC floor.
            outcome.holds(sim_hours, inputs.params, floor - 0.05),
        )
    } else {
        // Legacy/degraded callers without hourly inputs retain an analytic
        // estimate, but still receive a finite max-rate schedule rather than
        // an SOC-targeted slot.
        let duration_min = charge_duration_minutes(initial_kwh, inputs.params.max_charge_kw)
            .min(window_duration_minutes(&base_window));
        let window = charge_window_for_duration(&base_window, duration_min);
        let kwh = inputs.params.max_charge_kw * window_duration_minutes(&window) as f64 / 60.0;
        let lift = kwh * eta / capacity * 100.0;
        let after_min = (observed_min_soc_pct + lift).min(100.0);
        (
            window,
            kwh,
            after_min,
            // No window to inject into, so no with-charge projection to
            // overlay. The Battery tab falls back to solar-only.
            Vec::new(),
            0.0,
            0.0,
            after_min >= floor - 0.05,
        )
    };

    // The honest caveat: when even the full deliverable charge can't
    // hold the minimum, say so instead of pretending the plan succeeds.
    let duration_min = window_duration_minutes(&window);
    // A minimum at or below the reserve is only ever missed by running
    // empty (issue #360), so explain the charge in those terms.
    let reserve = inputs.params.reserve_soc_pct;
    let rationale = if floor <= reserve {
        let reserve_name = inputs.reserve_name();
        let outcome = if reaches_minimum {
            format!("keeps it off the {reserve_name} until then")
        } else {
            "still leaves it running empty before the next cheap period; the \
             forecast drain is more than this window can cover"
                .to_string()
        };
        format!(
            "Battery is at {:.0}% now and the forecast has it running empty at \
             its {:.0}% {reserve_name}, drawing from the grid, before the next \
             cheap period. Charging at 100% for {}{} (about {:.1} kWh) in the \
             {:.1}p window ({}–{}) {} (about £{:.2} per night of grid import).",
            inputs.current_soc_pct,
            // The inverter's reserve, not the floor modelled a point above it.
            crate::forecast::simulate::displayed_reserve(reserve),
            if reaches_minimum { "" } else { "the full " },
            format_duration(duration_min),
            kwh,
            window.rate * 100.0,
            hhmm(window.start_min),
            hhmm(window.end_min),
            outcome,
            kwh * window.rate,
        )
    } else if reaches_minimum {
        format!(
            "Battery is at {:.0}% now and the forecast trough drops to {:.0}% \
             before the next cheap period. Charging at 100% for {} (about {:.1} \
             kWh) in the {:.1}p window ({}–{}) lifts the trough to {:.0}% — at \
             or above your {:.0}% minimum (about £{:.2} per night of grid import).",
            inputs.current_soc_pct,
            observed_min_soc_pct,
            format_duration(duration_min),
            kwh,
            window.rate * 100.0,
            hhmm(window.start_min),
            hhmm(window.end_min),
            after_min_soc_pct,
            floor,
            kwh * window.rate,
        )
    } else {
        format!(
            "Battery is at {:.0}% now and the forecast trough drops to {:.0}% \
             before the next cheap period. Even charging at 100% for the full {} (about \
             {:.1} kWh) in the {:.1}p window ({}–{}) lifts the trough to only \
             {:.0}% — still below your {:.0}% minimum; the forecast drain is \
             more than this window can cover (about £{:.2} per night of grid import).",
            inputs.current_soc_pct,
            observed_min_soc_pct,
            format_duration(duration_min),
            kwh,
            window.rate * 100.0,
            hhmm(window.start_min),
            hhmm(window.end_min),
            after_min_soc_pct,
            floor,
            kwh * window.rate,
        )
    };

    PlanRecommendation::Charge {
        window,
        kwh,
        min_soc_pct: floor,
        observed_min_soc_pct,
        current_soc_pct: inputs.current_soc_pct,
        after_min_soc_pct,
        rationale,
        with_charge_series,
        import_tomorrow_with_charge_kwh,
        export_tomorrow_with_charge_kwh,
    }
}

mod cost;
#[cfg(test)]
mod every_window_tests;
mod hold;
mod spread;
pub use cost::{plan_cheapest_overall, CostInputs};
pub use hold::{hold_charging_window, plan_hold_through_window};
pub use spread::{spread_charge_advice, SpreadAdvice, SpreadSkip};

/// Compute the recommendation for the user's chosen strategy (issue
/// #359). [`PlanStrategy::MinSoc`] is exactly [`plan_overnight_charge`].
/// `extras` carries what only the cheapest strategy uses.
pub fn plan_charge(
    inputs: &PlanInputs,
    strategy: PlanStrategy,
    extras: &CostInputs,
) -> PlanRecommendation {
    match strategy {
        PlanStrategy::MinSoc => plan_overnight_charge(inputs),
        PlanStrategy::HoldWindow => plan_hold_through_window(inputs),
        PlanStrategy::Cheapest => plan_cheapest_overall(inputs, extras),
    }
}

/// Smallest export worth scheduling, AC kWh. Below this the card is
/// noise — the battery has nothing meaningful to sell (issue #283).
pub const EXPORT_MIN_KWH: f64 = 0.5;

/// The export-side recommendation (issue #283 stage 2): whether the
/// battery can sell surplus energy into the export tariff's best
/// window without breaking the same minimum-SOC floor the charge
/// planner holds. Pure and synchronous — the API layer serialises it;
/// there is deliberately no Apply path yet.
#[derive(Debug, Clone, PartialEq)]
pub enum ExportAdvice {
    /// Sell `kwh` AC in the window at `rate`; the post-export trough
    /// still holds `min_soc_pct`.
    Export {
        window: ChargeWindow,
        /// AC kWh exported during the window.
        kwh: f64,
        /// The user's configured minimum-allowable SOC, %.
        min_soc_pct: f64,
        /// The lowest SOC after the export window across the rest of
        /// the charge cycle, %.
        after_min_soc_pct: f64,
        /// Estimated earnings, £ (`kwh × window.rate`).
        earning: f64,
        /// Human-readable rationale shown under the recommendation.
        rationale: String,
        /// Per-hour SOC trajectory when the export is applied to the
        /// charge-plan trajectory, same `[timestamp_unix, soc_pct]`
        /// shape as the charge plan's `with_charge_series`.
        with_export_series: Vec<(i64, f64)>,
    },
    /// No export opportunity worth taking — the reason says which gate
    /// stood down (no window left, floor binds, arbitrage loses,
    /// nothing spare). The UI shows the reason or hides the card.
    NoExport { reason: String },
}

/// Inputs the export planner needs. All slices are the forecast's
/// forward-only hourly series; `charge_window` is the charge plan's
/// sized window when a charge applies, so the export advice can ride
/// the charged trajectory instead of contradicting it.
#[derive(Debug, Clone)]
pub struct ExportPlanInputs<'a> {
    /// Phase 1 hourly inputs (solar + consumption per hour).
    pub sim_hours: &'a [SimHourInput],
    /// Simulation params (capacity, efficiencies, rate caps).
    pub params: &'a SimulationParams,
    /// The export tariff whose best window to sell into.
    pub export_tariff: &'a TariffConfig,
    /// The import tariff: picks the charge-cycle horizon (the next
    /// cheap import window) and the replacement rate the arbitrage
    /// break-even is measured against.
    pub import_tariff: &'a TariffConfig,
    /// The charge plan's sized window when a charge applies; `None`
    /// when the charge planner said no charge is needed.
    pub charge_window: Option<&'a ChargeWindow>,
    /// A hold plan's whole slot (issue #359): charge slot 1 is active,
    /// charging or holding, across all of it, so no export may overlap it.
    /// `charge_window` carries only the stretch spent charging.
    pub hold_window: Option<&'a ChargeWindow>,
    /// The user's configured minimum-allowable SOC, % — the export
    /// must never pull the battery below this across the charge cycle.
    pub floor_pct: f64,
    /// The planning moment (unix seconds, local interpretation).
    pub now_ts: i64,
    /// Whether the charge plan plans every cheap window (issue #453), so
    /// the cycle ends where that plan's window starts.
    pub every_cheap_window: bool,
    /// The pessimistic day exports are held against; `None` skips the check.
    pub backstop: Option<ExportBackstop<'a>>,
}

/// The back-stop an export is held against (issue #407): the same hours on a
/// pessimistic day (p75 load, low solar). Whatever the median forecast says,
/// an export may not leave the battery below what this day needs to reach
/// the next cheap window plus `margin_pct`.
#[derive(Debug, Clone, Copy)]
pub struct ExportBackstop<'a> {
    /// One entry per `ExportPlanInputs::sim_hours` hour, same timestamps.
    pub hours: &'a [SimHourInput],
    /// Points kept on top of what that day needs.
    pub margin_pct: f64,
}

/// Compute the export advice. See [`ExportAdvice`] for the cases.
pub fn plan_export_window(inputs: &ExportPlanInputs) -> ExportAdvice {
    if inputs.sim_hours.is_empty() {
        return ExportAdvice::NoExport {
            reason: "no battery projection available — connect to the \
                     inverter and wait for forecast data"
                .to_string(),
        };
    }
    let floor = inputs.floor_pct;
    let now_min = chrono::DateTime::from_timestamp(inputs.now_ts, 0)
        .map(|dt| {
            let local = dt.with_timezone(&chrono::Local);
            local.hour() as u16 * 60 + local.minute() as u16
        })
        .unwrap_or(0);
    // The best window to sell into, mirroring the charge planner's
    // cheapest-window pick (30-minute floor for the same reason).
    let Some(base_window) = best_export_window(inputs.export_tariff, now_min, 30) else {
        return ExportAdvice::NoExport {
            reason: "no export window of at least 30 minutes remains in \
                     your export tariff's daily cycle"
                .to_string(),
        };
    };
    // Unlike the charge planner there is no fallback to an occurrence
    // already underway: selling into the tail of a started window is
    // not a plan, it is a reaction. No upcoming occurrence → stand down.
    let occurrences = window_occurrences(inputs.sim_hours, &base_window);
    let Some(selected) = occurrences
        .iter()
        .position(|occ| occ.start_ts >= inputs.now_ts)
        .and_then(|pos| occurrences.get(pos).cloned())
    else {
        return ExportAdvice::NoExport {
            reason: "the next export window starts beyond the forecast \
                     horizon — no window remains to schedule"
                .to_string(),
        };
    };
    // The charge cycle's horizon: where the next cheap import window
    // begins (a fresh plan takes over there), or the end of the series.
    // Both the sizing horizon and the series slice stop at that boundary.
    let import_window = plan_window(inputs.import_tariff, now_min, inputs.every_cheap_window);
    let horizon_idx = match &import_window {
        Some(w) => {
            let occurrences = window_occurrences(inputs.sim_hours, w);
            occurrences
                .iter()
                .position(|occ| occ.start_ts >= inputs.now_ts)
                .and_then(|pos| occurrences.get(pos).map(WindowOccurrence::first_index))
                .unwrap_or(inputs.sim_hours.len())
        }
        None => inputs.sim_hours.len(),
    };
    // A window that starts at/after the horizon belongs to the NEXT
    // charge cycle — advising it now would pretend this cycle's battery
    // level governs it.
    let horizon_ts = inputs
        .sim_hours
        .get(horizon_idx)
        .map(|h| h.timestamp)
        .unwrap_or(i64::MAX);
    if selected.start_ts >= horizon_ts {
        return ExportAdvice::NoExport {
            reason: "the next export window sits beyond this charge cycle \
                     — replan after the next cheap-rate top-up"
                .to_string(),
        };
    }
    // Selling while the planned charge is filling the battery would
    // have the grid pay for energy the plan is simultaneously buying.
    // A hold plan's whole slot counts too (issue #359): slot 1 stays
    // active, holding the battery, after it stops charging.
    for charge_window in [inputs.charge_window, inputs.hold_window]
        .into_iter()
        .flatten()
    {
        let overlaps = selected.run.iter().any(|&i| {
            inputs
                .sim_hours
                .get(i)
                .is_some_and(|h| window_overlap_hours(h.timestamp, charge_window) > 0.0)
        });
        if overlaps {
            return ExportAdvice::NoExport {
                reason: "the export window overlaps the planned charge \
                         window — selling while the plan is charging \
                         would buy and sell at the same time"
                    .to_string(),
            };
        }
    }
    // Arbitrage gate: the energy sold now must be replaceable in the
    // next cheap import window for less than it earns. One kWh AC sold
    // drains 1/eta_d stored, restored by 1/(eta_c·eta_d) AC — so the
    // round trip only pays when the export rate beats the replacement
    // rate inflated by both efficiencies.
    let replacement_rate = import_window.map(|w| w.rate).unwrap_or_else(|| {
        inputs
            .import_tariff
            .parsed_slots()
            .iter()
            .map(|(_, _, r)| *r)
            .fold(f64::INFINITY, f64::min)
    });
    let eta_round_trip = inputs.params.charge_efficiency.clamp(0.01, 1.0)
        * inputs.params.discharge_efficiency.clamp(0.01, 1.0);
    let replacement_cost = replacement_rate / eta_round_trip;
    if base_window.rate <= replacement_cost {
        return ExportAdvice::NoExport {
            reason: format!(
                "the {} export window pays {:.1}p but replacing that \
                 energy in the {:.1}p import window costs about {:.1}p \
                 after the battery round trip — selling loses money",
                hhmm(base_window.start_min),
                base_window.rate * 100.0,
                replacement_rate * 100.0,
                replacement_cost * 100.0,
            ),
        };
    }
    // Largest whole-minute duration whose post-window trough still
    // holds the floor. Durations are monotone (a longer export can only
    // leave every later SOC lower-or-equal), so a binary search is
    // exact. Duration 0 is known-good: with no export injected the
    // composed trajectory IS the charge plan's, which holds the floor
    // through the horizon by construction.
    let max_duration_min = window_duration_minutes(&base_window);
    let max_export_kw = inputs.params.max_discharge_kw;
    // Trough after the window through to the cycle horizon — the range
    // the export must hold the floor across. The horizon hour itself is
    // excluded: that is when the next cycle's charge takes over.
    let post_end = horizon_idx.min(inputs.sim_hours.len());
    let after_range = |run: &[usize]| {
        let run_last = run
            .last()
            .copied()
            .or_else(|| selected.run.last().copied())
            .expect("occurrence runs are never empty");
        post_range(run_last, post_end)
    };
    let trough_after = |series: &[SimHourResult], run: &[usize]| {
        let (first, end) = after_range(run);
        series[first.min(series.len())..end.min(series.len())]
            .iter()
            .map(|h| h.soc_pct)
            .fold(f64::INFINITY, f64::min)
    };
    // Selling must neither breach the floor nor leave the house drawing
    // from the grid at the reserve before the next cheap period (#360).
    let held_after = |series: &[SimHourResult], run: &[usize]| {
        let (first, end) = after_range(run);
        floor_held(series, inputs.sim_hours, inputs.params, first, end, floor)
    };
    // The back-stop (issue #407): the same export on the pessimistic day must
    // still leave the battery what that day needs until the cheap window.
    // It always wins. Hours that don't line up with the projection can't be
    // trusted, so they hold nothing back.
    //
    // Every hour end from the export's first hour to the horizon is held to
    // what the house needs from there. That need depends only on the hour, and
    // a longer export only lowers each later SOC, so the check can only get
    // harder with duration, which is what the search below relies on.
    let backstop_aligned = inputs.backstop.as_ref().is_some_and(|backstop| {
        backstop.hours.len() == inputs.sim_hours.len()
            && backstop
                .hours
                .iter()
                .zip(inputs.sim_hours)
                .all(|(b, h)| b.timestamp == h.timestamp)
    });
    let backstop_needs: Vec<f64> = match (&inputs.backstop, backstop_aligned) {
        (Some(backstop), true) => backstop
            .hours
            .iter()
            .map(|hour| {
                crate::forecast::export_floor::export_floor_soc(
                    backstop.hours,
                    inputs.params,
                    hour.timestamp + 3600,
                    horizon_ts,
                    floor,
                    backstop.margin_pct,
                )
            })
            .collect(),
        _ => Vec::new(),
    };
    let backstop_held =
        |probe_window: &ChargeWindow, probe_run: &[usize], charge_run: Option<&[usize]>| {
            let Some(backstop) = &inputs.backstop else {
                return true;
            };
            if !backstop_aligned {
                return false;
            }
            let Some(&first) = probe_run.first() else {
                return true;
            };
            let Some(sim) = simulate_planner_hours(
                backstop.hours,
                inputs.params,
                charge_run,
                inputs.charge_window,
                Some(probe_run),
                Some(probe_window),
                max_export_kw,
            ) else {
                return false;
            };
            let end = post_end.min(sim.series.len());
            (first..end).all(|i| sim.series[i].soc_pct >= backstop_needs[i])
        };
    let duration_min = {
        let mut lo = 0u16; // known-good
        let mut hi = max_duration_min; // good or bad, the loop handles both
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            let probe_window = charge_window_for_duration(&base_window, mid);
            let probe_run = window_runs_for_window(&probe_window, inputs.sim_hours, &selected);
            let charge_run = inputs.charge_window.and_then(|charge_window| {
                first_reachable_occurrence(inputs.sim_hours, charge_window, inputs.now_ts)
                    .0
                    .map(|occ| occ.run)
            });
            let Some(probe) = simulate_planner_hours(
                inputs.sim_hours,
                inputs.params,
                charge_run.as_deref(),
                inputs.charge_window,
                Some(&probe_run),
                Some(&probe_window),
                max_export_kw,
            ) else {
                hi = mid;
                continue;
            };
            if held_after(&probe.series, &probe_run)
                && backstop_held(&probe_window, &probe_run, charge_run.as_deref())
            {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        lo
    };
    let window = charge_window_for_duration(&base_window, duration_min);
    // Re-simulate at the chosen duration for the reported trajectory.
    // Review H11: the sellable energy is what is actually injected — the
    // spare discharge capacity after the house's net load — not the
    // theoretical `max_export_kw × duration` window output. The household
    // is served first and shares the cap; advertising the full cap as sold
    // energy overstated the earnings (and the EXPORT_MIN_KWH gate) whenever
    // the home draws anything during the window.
    let charge_run = inputs.charge_window.and_then(|charge_window| {
        first_reachable_occurrence(inputs.sim_hours, charge_window, inputs.now_ts)
            .0
            .map(|occ| occ.run)
    });
    let Some(final_sim) = simulate_planner_hours(
        inputs.sim_hours,
        inputs.params,
        charge_run.as_deref(),
        inputs.charge_window,
        Some(&selected.run),
        Some(&window),
        max_export_kw,
    ) else {
        return ExportAdvice::NoExport {
            reason: "the battery projection could not be simulated with the selected window"
                .to_string(),
        };
    };
    let final_run = window_runs_for_window(&window, inputs.sim_hours, &selected);
    let kwh = final_sim.export_kwh;
    let after_min_soc_pct = trough_after(&final_sim.series, &final_run);
    if kwh < EXPORT_MIN_KWH
        || !held_after(&final_sim.series, &final_run)
        || !backstop_held(&window, &final_run, charge_run.as_deref())
    {
        return ExportAdvice::NoExport {
            reason: format!(
                "only about {:.1} kWh spare above your {:.0}% floor{} during \
                 the {} window — under the {:.1} kWh threshold worth \
                 scheduling",
                kwh.max(0.0),
                floor,
                if inputs.backstop.is_some() {
                    " and what a busy evening needs until the cheap window"
                } else {
                    ""
                },
                hhmm(base_window.start_min),
                EXPORT_MIN_KWH,
            ),
        };
    }
    let earning = kwh * window.rate;
    let replace_cost = kwh * replacement_rate;
    let rationale = format!(
        "Selling about {:.1} kWh in the {:.1}p export window ({}–{}) earns \
         about £{:.2}. The battery bottoms out at {:.0}% — at or above your \
         {:.0}% floor — and replacing the energy in the {:.1}p import window \
         costs about £{:.2}.",
        kwh,
        window.rate * 100.0,
        hhmm(window.start_min),
        hhmm(window.end_min),
        earning,
        after_min_soc_pct,
        floor,
        replacement_rate * 100.0,
        replace_cost,
    );
    let rationale = match &inputs.backstop {
        Some(backstop) => format!(
            "{rationale} It also keeps what a busy evening needs until the next cheap \
             window, plus {:.0} points.",
            backstop.margin_pct
        ),
        None => rationale,
    };
    ExportAdvice::Export {
        window,
        kwh,
        min_soc_pct: floor,
        after_min_soc_pct,
        earning,
        rationale,
        with_export_series: final_sim
            .series
            .iter()
            .take(horizon_idx + 1)
            .map(|h| (h.timestamp, h.soc_pct))
            .collect(),
    }
}

/// The hour indices of the SELECTED occurrence that overlap `window`
/// at the given (possibly shortened) duration. The occurrence's run is
/// fixed; only how much of each hour the window covers changes.
fn window_runs_for_window(
    window: &ChargeWindow,
    sim_hours: &[SimHourInput],
    selected: &WindowOccurrence,
) -> Vec<usize> {
    selected
        .run
        .iter()
        .copied()
        .filter(|&i| {
            sim_hours
                .get(i)
                .is_some_and(|h| window_overlap_hours(h.timestamp, window) > 0.0)
        })
        .collect()
}

/// Inject the spare-capacity export discharge on the given hour indices,
/// sized by each hour's overlap with `window`, and return the total energy
/// injected (kWh, AC side) — the energy the inverter can actually sell.
///
/// Modelled as a virtual load (supply subtracted from solar), which the eco
/// simulator covers from the battery up to the discharge rate cap. Review
/// H11: the household shares that cap and is served first, so the injected
/// load is the SPARE capacity — `max_export_kw` minus the hour's net house
/// load — not the full rate. Injecting the full rate fabricated energy the
/// inverter could never export (and a grid import to boot) whenever the
/// home drew power during the window.
#[cfg(test)]
fn inject_export_discharge(
    hours: &mut [SimHourInput],
    run: &[usize],
    window: &ChargeWindow,
    max_export_kw: f64,
) -> f64 {
    let mut injected_kwh = 0.0;
    for &i in run {
        let Some(hour) = hours.get_mut(i) else {
            continue;
        };
        let overlap_hours = window_overlap_hours(hour.timestamp, window);
        if overlap_hours <= 0.0 {
            continue;
        }
        let net_load_kw = hour.net_load_kwh();
        let spare_kw = (max_export_kw - net_load_kw).max(0.0);
        let injection = spare_kw * overlap_hours;
        hour.solar_kwh -= injection;
        injected_kwh += injection;
    }
    injected_kwh
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forecast::simulate::{simulate_battery, SimHourInput};
    use crate::settings::TariffSlot;
    use chrono::{TimeZone, Timelike};

    fn tariff(slots: &[(&str, &str, f64)]) -> TariffConfig {
        TariffConfig {
            slots: slots
                .iter()
                .map(|(s, e, r)| TariffSlot {
                    start: s.to_string(),
                    end: e.to_string(),
                    rate: *r,
                })
                .collect(),
        }
    }

    /// Flux-like tariff: off-peak 02:00–05:00 at 9p, day 26p,
    /// peak 16:00–21:00 at 35p.
    fn flux_tariff() -> TariffConfig {
        tariff(&[
            ("00:00", "02:00", 0.26),
            ("02:00", "05:00", 0.09),
            ("05:00", "16:00", 0.26),
            ("16:00", "21:00", 0.35),
            ("21:00", "23:59", 0.26),
        ])
    }

    fn params() -> SimulationParams {
        SimulationParams {
            capacity_kwh: 10.0,
            start_soc_pct: 30.0,
            reserve_soc_pct: 10.0,
            max_charge_kw: 2.5,
            max_discharge_kw: 2.5,
            charge_efficiency: 0.9,
            discharge_efficiency: 0.95,
        }
    }

    fn fixture_date(offset_days: i64) -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(2024, 6, 15).unwrap() + chrono::Duration::days(offset_days)
    }

    fn hour_ts(h: u32, offset_days: i64) -> i64 {
        let date = fixture_date(offset_days);
        chrono::Local
            .from_local_datetime(&date.and_hms_opt(h, 0, 0).unwrap())
            .earliest()
            .unwrap()
            .timestamp()
    }

    /// 24 hours of tomorrow: `solar[h]` / `cons[h]` per hour.
    fn simulate_tomorrow(
        solar: f64,
        cons: f64,
        p: &SimulationParams,
    ) -> (SimulationOutput, Vec<SimHourInput>) {
        let hours: Vec<SimHourInput> = (0..24)
            .map(|h| SimHourInput {
                timestamp: hour_ts(h, 1),
                solar_kwh: if (6..=19).contains(&h) { solar } else { 0.0 },
                consumption_kwh: cons,
                ..Default::default()
            })
            .collect();
        let sim = simulate_battery(&hours, p);
        (sim, hours)
    }

    /// The planning moment for a fixture: `minutes` past local midnight,
    /// `day_offset` calendar days from the fixture's first hour. The API
    /// passes the real clock against a forward-only series; tests pin
    /// both sides instead so occurrences and `now` always agree.
    fn pinned_now_ts(sim_hours: &[SimHourInput], day_offset: i64, minutes: u16) -> i64 {
        let Some(first) = sim_hours.first() else {
            return 0; // degenerate fixtures; the planner gates before using it
        };
        let date = chrono::DateTime::from_timestamp(first.timestamp, 0)
            .expect("fixture timestamp")
            .with_timezone(&chrono::Local)
            .date_naive()
            + chrono::Duration::days(day_offset);
        chrono::Local
            .from_local_datetime(
                &date
                    .and_hms_opt(u32::from(minutes / 60), u32::from(minutes % 60), 0)
                    .unwrap(),
            )
            .earliest()
            .expect("valid local datetime")
            .timestamp()
    }

    #[test]
    fn tomorrow_energy_prorates_fractional_offset_midnight_bucket() {
        use chrono::TimeZone;
        use chrono_tz::Australia::Adelaide;

        let timestamp = Adelaide
            .with_ymd_and_hms(2025, 6, 15, 23, 30, 0)
            .single()
            .unwrap()
            .timestamp();
        let tomorrow = chrono::NaiveDate::from_ymd_opt(2025, 6, 16).unwrap();
        let series = [SimHourResult {
            timestamp,
            soc_pct: 50.0,
            import_kwh: 2.0,
            export_kwh: 4.0,
            charge_kwh: 0.0,
            discharge_kwh: 0.0,
        }];

        let import = energy_on_local_day(&series, tomorrow, &Adelaide, |h| h.import_kwh);
        let export = energy_on_local_day(&series, tomorrow, &Adelaide, |h| h.export_kwh);

        assert!((import - 1.0).abs() < 1e-9, "import = {import}");
        assert!((export - 2.0).abs() < 1e-9, "export = {export}");
    }

    #[test]
    fn tomorrow_charge_intersects_fractional_offset_midnight_bucket() {
        use chrono::TimeZone;
        use chrono_tz::Australia::Adelaide;

        let timestamp = Adelaide
            .with_ymd_and_hms(2025, 6, 15, 23, 30, 0)
            .single()
            .unwrap()
            .timestamp();
        let tomorrow = chrono::NaiveDate::from_ymd_opt(2025, 6, 16).unwrap();
        let sim_hours = [SimHourInput {
            timestamp,
            solar_kwh: 0.0,
            consumption_kwh: 0.0,
            ..Default::default()
        }];
        let occurrence = WindowOccurrence {
            run: vec![0],
            start_ts: Adelaide
                .with_ymd_and_hms(2025, 6, 15, 23, 0, 0)
                .single()
                .unwrap()
                .timestamp(),
        };
        let window = ChargeWindow {
            start_min: 23 * 60,
            end_min: 60,
            tomorrow: false,
            rate: 0.1,
        };

        let charge = occurrence_charge_on_local_day(
            &sim_hours,
            &occurrence,
            &window,
            tomorrow,
            &Adelaide,
            2.0,
        );

        assert!((charge - 1.0).abs() < 1e-9, "charge = {charge}");
    }

    fn plan_inputs<'a>(
        sim: &'a SimulationOutput,
        sim_hours: &'a [SimHourInput],
        p: &'a SimulationParams,
        tariff: Option<&'a TariffConfig>,
    ) -> PlanInputs<'a> {
        PlanInputs {
            simulation: sim,
            sim_hours: Some(sim_hours),
            params: p,
            import_tariff: tariff,
            target_soc_pct: 60.0,
            consumption_tomorrow_kwh: 12.0,
            consumption_sufficient: true,
            // 22:00 the day BEFORE the fixture's hours — `simulate_tomorrow`
            // builds tomorrow's 24 h as the forward-only series, so "now"
            // sits on today's side of midnight. Well past solar, close
            // enough to Flux's 02:00 that the planner's "ready for
            // tomorrow" branch is exercised.
            now_ts: pinned_now_ts(sim_hours, -1, 22 * 60),
            current_soc_pct: 30.0,
            running_window_start: None,
            every_cheap_window: false,
            reserve_is_battery_cutoff: false,
        }
    }

    #[test]
    fn cheapest_window_picks_the_off_peak_slot() {
        // 02:00–05:00 at 9p, planning at 22:00 means the slot is on
        // TOMORROW's calendar day.
        let w = cheapest_import_window(&flux_tariff(), 12 * 60, 60).unwrap();
        assert_eq!(w.start_min, 2 * 60);
        assert_eq!(w.end_min, 5 * 60);
        assert!(w.tomorrow);
        assert!((w.rate - 0.09).abs() < 1e-9);
    }

    #[test]
    fn adjacent_equal_rate_half_hour_slots_form_one_candidate() {
        let slots = (0..48)
            .map(|index| {
                let start = index * 30;
                let end = if index == 47 { 1439 } else { (index + 1) * 30 };
                let rate = if (2..5).contains(&index) { 0.09 } else { 0.26 };
                TariffSlot {
                    start: format!("{:02}:{:02}", start / 60, start % 60),
                    end: format!("{:02}:{:02}", end / 60, end % 60),
                    rate,
                }
            })
            .collect();
        let tariff = TariffConfig { slots };

        let window = cheapest_import_window(&tariff, 0, 60).unwrap();

        assert_eq!(window.start_min, 60);
        assert_eq!(window.end_min, 150);
        assert!((window.rate - 0.09).abs() < 1e-9);
    }

    #[test]
    fn cheapest_window_skips_windows_already_passed() {
        // Planning at 04:00: only 60 min of the off-peak remain, which
        // still satisfies a 60-minute minimum.
        let w = cheapest_import_window(&flux_tariff(), 4 * 60, 60).unwrap();
        assert_eq!(w.start_min, 2 * 60);
        assert!(w.tomorrow);
        // At 04:30 nothing of tonight's off-peak remains (30 min < 60) —
        // the planner must not return a window in the past.
        let w = cheapest_import_window(&flux_tariff(), 4 * 60 + 30, 60);
        let w = w.expect("some window");
        // Wrapping: tomorrow's 02:00 is the earliest forward occurrence.
        assert!(w.tomorrow && w.start_min == 2 * 60);
    }

    #[test]
    fn cheapest_window_rejects_too_short_remainders() {
        // With no off-peak slot in the tariff, the planner must fall
        // back to the cheapest day-rate window that satisfies the
        // minimum duration. (The Flux off-peak recurs each night and
        // always fits a 120-min minimum — so we use a no-off-peak tariff
        // here to exercise the fallback path.)
        let flat_top = tariff(&[
            ("00:00", "06:00", 0.26),
            ("06:00", "16:00", 0.20),
            ("16:00", "21:00", 0.35),
            ("21:00", "23:59", 0.26),
        ]);
        let w = cheapest_import_window(&flat_top, 12 * 60, 120).unwrap();
        assert!((w.rate - 0.20).abs() < 1e-9);
        assert_eq!(w.start_min, 6 * 60);
        assert_eq!(w.end_min, 16 * 60);
        assert!(w.end_min - w.start_min >= 120);
    }

    #[test]
    fn pure_offpeak_at_60min_minimum_uses_wrapped_window() {
        // The off-peak recurs each night, so even at 04:30 (after the
        // tonight occurrence) the planner wraps to tomorrow's.
        let w = cheapest_import_window(&flux_tariff(), 4 * 60 + 30, 60).unwrap();
        assert!(w.tomorrow);
        assert_eq!(w.start_min, 2 * 60);
        assert_eq!(w.end_min, 5 * 60);
    }

    #[test]
    fn matching_boundary_slots_form_one_cross_midnight_window() {
        let tariff = tariff(&[
            ("00:00", "05:30", 0.07),
            ("05:30", "23:30", 0.30),
            ("23:30", "23:59", 0.07),
        ]);
        let w = cheapest_import_window(&tariff, 19 * 60, 30).unwrap();
        assert_eq!(w.start_min, 23 * 60 + 30);
        assert_eq!(w.end_min, 5 * 60 + 30);
        assert!(!w.tomorrow);
        assert_eq!(window_duration_minutes(&w), 6 * 60);
    }

    #[test]
    fn recommendation_charges_once_and_stops_at_the_next_cheap_period() {
        let mut p = params();
        p.start_soc_pct = 12.0;
        let (sim, sim_hours) = fixed_72h(12.0, [0.0; 24], [0.2; 24], &p);
        let tariff = tariff(&[
            ("00:00", "05:30", 0.07),
            ("05:30", "23:30", 0.30),
            ("23:30", "23:59", 0.07),
        ]);
        let mut inputs = plan_inputs_with_min(&sim, &sim_hours, &p, Some(&tariff), 20.0);
        // 19:00 on the fixture's first day: the raw hour runs include the
        // already-past early-morning cheap window — the planner must
        // charge the NEXT one (that evening) and stop before the one after.
        let now_ts = pinned_now_ts(&sim_hours, 0, 19 * 60);
        inputs.now_ts = now_ts;

        let PlanRecommendation::Charge {
            window,
            kwh,
            with_charge_series,
            ..
        } = plan_overnight_charge(&inputs)
        else {
            panic!("expected Charge recommendation");
        };

        assert!(kwh > 4.45, "the full cheap period must be available: {kwh}");
        let (selected, next_start) = first_reachable_occurrence(&sim_hours, &window, now_ts);
        let occ = selected.expect("a reachable occurrence");
        let runs = window_runs(&sim_hours, &window);
        assert!(
            runs.len() >= 3,
            "fixture must include a past window and the next cheap period: {runs:?}"
        );
        // The charged occurrence is tonight's — not the run that already
        // finished before `now`.
        assert_eq!(
            occ.first_index(),
            runs[1][0],
            "must select the first occurrence starting at or after now"
        );
        assert_eq!(
            with_charge_series.len(),
            next_start.expect("the horizon must contain the next cheap period") + 1,
            "the assuming-charge line must end at the next cheap-period start"
        );
        // Exactly one occurrence is charged: the injected hours stop at
        // the selected run's end, so the series' final window-hours sit
        // before the next occurrence and no further run shows a lift.
    }

    #[test]
    fn flat_tariff_has_no_exploitable_window() {
        let flat = tariff(&[("00:00", "23:59", 0.25)]);
        // A single all-day slot is returned as-is (charge anytime); the
        // planner's *recommendation* logic treats it as no cheap window.
        let w = cheapest_import_window(&flat, 0, 60).unwrap();
        assert_eq!(w.start_min, 0);
        assert_eq!(w.end_min, 23 * 60 + 59);
        assert!(!w.tomorrow);
    }

    #[test]
    fn charge_schedule_uses_max_rate_for_only_the_required_duration() {
        let base = ChargeWindow {
            start_min: 2 * 60,
            end_min: 5 * 60,
            tomorrow: true,
            rate: 0.09,
        };

        let duration = charge_duration_minutes(4.0, 2.5);
        let scheduled = charge_window_for_duration(&base, duration);

        assert_eq!(duration, 96);
        assert_eq!(scheduled.start_min, 2 * 60);
        assert_eq!(scheduled.end_min, 3 * 60 + 36);
        assert!(scheduled.end_min < base.end_min);
    }

    /// A shortened wrap window whose duration lands exactly on midnight
    /// must not encode a 00:00 end: that register value reads as a
    /// disabled/ambiguous slot on the inverter, so the nightly refresh
    /// would silently schedule nothing. The window ends one minute early
    /// (23:59) instead, keeping the model and the written slot identical.
    #[test]
    fn shortened_wrap_window_never_lands_on_a_midnight_end() {
        let base = ChargeWindow {
            start_min: 23 * 60 + 30,
            end_min: 5 * 60 + 30,
            tomorrow: false,
            rate: 0.07,
        };

        // 23:30 + 30 min = 00:00 exactly — the hazardous duration.
        let shortened = charge_window_for_duration(&base, 30);

        assert_ne!(shortened.end_min, 0, "00:00 end is the disabled encoding");
        assert_eq!(shortened.end_min, 23 * 60 + 59);
        assert_eq!(window_duration_minutes(&shortened), 29);
        // Durations that don't touch midnight keep their exact end.
        let overnight = charge_window_for_duration(&base, 120);
        assert_eq!(overnight.end_min, 60 + 30);
    }

    /// A tariff slot that wraps midnight ("22:00"–"02:00") is never a
    /// candidate charge window: `cheapest_import_window` skips any slot
    /// whose end is at or before its start, and `TariffConfig::validate`
    /// rejects such slots outright. This is what keeps every
    /// charge-window occurrence inside a single calendar day —
    /// `window_runs` matches minute-of-day within `[start, end)`, so a
    /// non-wrapping window's runs can never straddle midnight, which in
    /// turn makes the Tomorrow tiles' "count the window draw once per
    /// occurrence that starts tomorrow" attribution exact rather than
    /// an approximation. If the wrap-skip here is ever relaxed, the
    /// tile attribution and `window_runs` both need re-examining first.
    #[test]
    fn wrapping_tariff_slot_is_never_selected() {
        let wrap = tariff(&[
            ("02:00", "22:00", 0.30),
            ("22:00", "02:00", 0.05), // wraps midnight — must be skipped
        ]);
        // Even though the wrapping slot is the cheapest, it must never
        // win: the valid day slot is selected instead.
        let w = cheapest_import_window(&wrap, 12 * 60, 30).unwrap();
        assert_eq!(w.start_min, 2 * 60);
        assert_eq!(w.end_min, 22 * 60);
        // And with ONLY the wrapping slot present there is no window
        // at all.
        let only_wrap = tariff(&[("22:00", "02:00", 0.05)]);
        assert!(cheapest_import_window(&only_wrap, 12 * 60, 30).is_none());
    }

    #[test]
    fn sunny_day_needs_no_charge() {
        // Steady solar + light load keeps SOC above 60% across all
        // hours (start 80% with 1.4 kWh/h solar — even tiny loads keep
        // the trough above the 60% minimum).
        let p = params();
        let solar = {
            let mut s = [0.0; 24];
            for h in 6..=19 {
                s[h as usize] = 1.4;
            }
            s
        };
        let cons = [0.15; 24];
        let mut p_high = p;
        p_high.start_soc_pct = 80.0;
        let (sim, sim_hours) = simulate_tomorrow_at(80.0, solar, cons, &p_high);
        let flux = flux_tariff();
        match plan_overnight_charge(&plan_inputs(&sim, &sim_hours, &p_high, Some(&flux))) {
            PlanRecommendation::NoChargeNeeded {
                observed_min_soc_pct,
                min_soc_pct,
                ..
            } => {
                assert!(
                    observed_min_soc_pct > min_soc_pct,
                    "sunny projection must exceed min: trough={observed_min_soc_pct} min={min_soc_pct}"
                );
            }
            other => panic!("expected NoChargeNeeded, got {other:?}"),
        }
    }

    /// 24-hour sim starting from `soc` (the existing helper hard-codes
    /// 30%, which is fine for many tests but the new sunny-day test
    /// needs to start high enough that the overnight trough stays
    /// above min_soc_pct = 60).
    fn simulate_tomorrow_at(
        soc: f64,
        solar_kwh_per_hour: [f64; 24],
        cons_kwh_per_hour: [f64; 24],
        p: &SimulationParams,
    ) -> (SimulationOutput, Vec<SimHourInput>) {
        let mut p = *p;
        p.start_soc_pct = soc;
        let hours: Vec<SimHourInput> = (0..24)
            .map(|h| SimHourInput {
                timestamp: hour_ts(h as u32, 1),
                solar_kwh: solar_kwh_per_hour[h as usize],
                consumption_kwh: cons_kwh_per_hour[h as usize],
                ..Default::default()
            })
            .collect();
        let sim = simulate_battery(&hours, &p);
        (sim, hours)
    }

    #[test]
    fn cloudy_day_charges_in_the_cheap_window() {
        // Winter-ish: 14 h × 0.2 kWh solar vs 24 h × 0.5 consumption —
        // the battery drains; the planner should recommend tomorrow's
        // 02:00–05:00 off-peak. The all-day drain exceeds what one
        // window can deliver, so the honest recommendation charges the
        // window's full capacity and reports a truthful trough that
        // stays below the 60% minimum (the old analytic model claimed
        // the charge reached it — the bug this v2 objective fixes).
        let p = params();
        let (sim, sim_hours) = simulate_tomorrow(0.2, 0.5, &p);
        let flux = flux_tariff();
        match plan_overnight_charge(&plan_inputs(&sim, &sim_hours, &p, Some(&flux))) {
            PlanRecommendation::Charge {
                window,
                kwh,
                min_soc_pct,
                observed_min_soc_pct,
                after_min_soc_pct,
                rationale,
                current_soc_pct,
                ..
            } => {
                assert!(window.tomorrow);
                assert_eq!(window.start_min, 2 * 60);
                assert_eq!(window.end_min, 5 * 60);
                assert!((window.rate - 0.09).abs() < 1e-9);
                // The ask is clamped at what the 3h window at 2.5 kW can
                // physically deliver — the deficit (60% floor vs a
                // battery pinned at reserve all day) exceeds it.
                assert!((kwh - 7.5).abs() < 1e-6, "kwh {kwh} should hit the cap");
                assert!((min_soc_pct - 60.0).abs() < 1e-9);
                // The trough dipped below the minimum.
                assert!(observed_min_soc_pct < min_soc_pct);
                // The charge helps (truthful trough above the uncharged
                // one) but the re-simulated trajectory still dips below
                // the minimum — and the planner says so instead of
                // pretending otherwise.
                assert!(
                    after_min_soc_pct > observed_min_soc_pct,
                    "capped charge still lifts the trough: {after_min_soc_pct} vs {observed_min_soc_pct}"
                );
                assert!(after_min_soc_pct < min_soc_pct);
                assert!(rationale.contains("still below"), "rationale: {rationale}");
                // The slot target is always 100 by design in the v2
                // one-cycle sizing (the duration is the control variable;
                // the rate-limit register governs the charge) — the
                // dropped `charge_target_soc_pct` field used to carry it.
                // The planner round-trips the live current SOC so the UI
                // can show the user which number drove the kWh ask.
                assert!((current_soc_pct - 30.0).abs() < 1e-9);
            }
            other => panic!("expected Charge, got {other:?}"),
        }
    }

    /// The `Charge` recommendation carries the planner's re-simulated
    /// `with_charge_series` so the Battery tab chart can overlay the
    /// "if we follow the recommendation" trajectory on top of the
    /// recorded SOC history. The uncharged trough is lower than the
    /// with-charge trough, the series spans the full forecast horizon,
    /// and its timestamps align with the uncharged simulation.
    /// The Tomorrow tiles must reflect the plan, not the uncharged
    /// simulation: when a charge is recommended, tomorrow's expected
    /// import includes the window's grid draw (the what-if sim models
    /// the charge as free surplus, so its own `import_kwh` for window
    /// hours is zero — the recommendation must add the per-night kWh
    /// back for every window occurrence that starts tomorrow, and only
    /// tomorrow: the horizon spans several nights but the tile is a
    /// one-day summary). Export comes from the same what-if hours, no
    /// adjustment. The live report that surfaced this was an Expected
    /// Import tile reading 0.3 kWh against a 6.2 kWh charge plan.
    #[test]
    fn charge_recommendation_carries_tomorrow_import_with_charge() {
        let p = params();
        let solar = {
            let mut s = [0.0; 24];
            for slot in s.iter_mut().take(17).skip(9) {
                *slot = 1.4;
            }
            s
        };
        let cons: [f64; 24] =
            std::array::from_fn(|h| if (17..=21).contains(&h) { 1.0 } else { 0.45 });
        let (sim, sim_hours) = fixed_72h(46.0, solar, cons, &p);
        let flux = flux_tariff();
        let rec = plan_overnight_charge(&plan_inputs_with_min(
            &sim,
            &sim_hours,
            &p,
            Some(&flux),
            20.0,
        ));
        let PlanRecommendation::Charge {
            kwh,
            window,
            import_tomorrow_with_charge_kwh,
            export_tomorrow_with_charge_kwh,
            ..
        } = rec
        else {
            panic!("expected Charge, got {rec:?}")
        };
        assert!(kwh > 0.0);
        let runs = window_runs(&sim_hours, &window);
        assert!(!runs.is_empty());
        let tomorrow_date = chrono::DateTime::from_timestamp(sim_hours[0].timestamp, 0)
            .unwrap()
            .with_timezone(&chrono::Local)
            .date_naive()
            + chrono::Duration::days(1);
        let is_tomorrow = |ts: i64| {
            chrono::DateTime::from_timestamp(ts, 0)
                .unwrap()
                .with_timezone(&chrono::Local)
                .date_naive()
                == tomorrow_date
        };
        // Independent recomputation with the planner's own max-rate model:
        // the tile is the window's AC draw (the what-if sim hides it as
        // free surplus with zero import in the window hours) plus the
        // residual import of tomorrow's what-if hours. Daytime solar
        // charging never appears here — its cost is already reflected in
        // the residual, not in a grid draw.
        let now_ts = pinned_now_ts(&sim_hours, 0, 22 * 60);
        let what_if = simulate_with_max_rate(&sim_hours, &p, &window, now_ts);
        let residual: f64 = what_if
            .series
            .iter()
            .filter(|h| is_tomorrow(h.timestamp))
            .map(|h| h.import_kwh)
            .sum();
        let export: f64 = what_if
            .series
            .iter()
            .filter(|h| is_tomorrow(h.timestamp))
            .map(|h| h.export_kwh)
            .sum();
        let selected_run = first_reachable_occurrence(&sim_hours, &window, now_ts)
            .0
            .map(|occ| occ.run)
            .unwrap_or_default();
        let window_draw_tomorrow: f64 = sim_hours
            .iter()
            .enumerate()
            .filter(|(i, h)| selected_run.contains(i) && is_tomorrow(h.timestamp))
            .map(|(_, h)| p.max_charge_kw * window_overlap_hours(h.timestamp, &window))
            .sum();
        // Exactly one window occurrence starts tomorrow (the 72h series
        // holds two nights; only the first counts toward the tile).
        let runs_tomorrow = runs
            .iter()
            .filter(|r| is_tomorrow(sim_hours[r[0]].timestamp))
            .count();
        assert_eq!(runs_tomorrow, 1, "72h fixture: one window starts tomorrow");
        assert_eq!(runs.len(), 3, "...and the horizon holds three nights total");
        assert!(
            (import_tomorrow_with_charge_kwh - (window_draw_tomorrow + residual)).abs() < 1e-6,
            "import tile = window draw + residual: {} vs {}",
            import_tomorrow_with_charge_kwh,
            window_draw_tomorrow + residual
        );
        assert!((export_tomorrow_with_charge_kwh - export).abs() < 1e-6);
        // The window draw is included exactly once — not once per night.
        assert!(import_tomorrow_with_charge_kwh >= kwh - 1e-9);
        assert!(import_tomorrow_with_charge_kwh < 2.0 * kwh);
    }

    #[test]
    fn partial_charge_overlap_keeps_outside_household_load_in_planner_balance() {
        // The 00:30–01:00 window covers only the second half of this
        // bucket. The planner must retain the first half's Eco discharge,
        // matching two explicit half-hour steps rather than treating the
        // whole hour as a charge hour.
        let day = chrono::Local
            .with_ymd_and_hms(2025, 6, 15, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let hour = SimHourInput {
            timestamp: day,
            solar_kwh: 0.0,
            consumption_kwh: 2.0,
            ..Default::default()
        };
        let window = ChargeWindow {
            start_min: 30,
            end_min: 60,
            tomorrow: false,
            rate: 0.1,
        };
        let p = params();
        let outcome = simulate_with_max_rate(&[hour], &p, &window, day);

        let mut half_params = p;
        half_params.max_charge_kw *= 0.5;
        half_params.max_discharge_kw *= 0.5;
        let first = simulate_battery(
            &[SimHourInput {
                timestamp: day,
                solar_kwh: 0.0,
                consumption_kwh: 1.0,
                ..Default::default()
            }],
            &half_params,
        )
        .hours[0];
        let second = simulate_battery(
            &[SimHourInput {
                timestamp: day + 1800,
                solar_kwh: 2.25,
                consumption_kwh: 1.0,
                ..Default::default()
            }],
            &SimulationParams {
                start_soc_pct: first.soc_pct,
                ..half_params
            },
        )
        .hours[0];

        assert_eq!(outcome.series.len(), 1);
        assert!(
            (outcome.series[0].soc_pct - second.soc_pct).abs() < 1e-9,
            "partial-slot hour must match explicit half-hour steps: {} vs {}",
            outcome.series[0].soc_pct,
            second.soc_pct
        );
    }

    /// Regression for the flaky e2e `forecast_plan_endpoint_recommends_overnight_charge`
    /// (failed after 23:00): when the plan runs in the last hour of the
    /// day, the forward series starts at 00:00 TOMORROW, so the old
    /// `series.first() + 1 day` heuristic labelled the day-after-tomorrow
    /// as "tomorrow" and dropped the window draw from tomorrow's import
    /// tile. "Tomorrow" must be derived from the planning moment, not the
    /// series start.
    #[test]
    fn tomorrow_import_counts_the_window_draw_when_planning_late_evening() {
        let p = params();
        let solar = {
            let mut s = [0.0; 24];
            for slot in s.iter_mut().take(17).skip(9) {
                *slot = 1.4;
            }
            s
        };
        let cons: [f64; 24] =
            std::array::from_fn(|h| if (17..=21).contains(&h) { 1.0 } else { 0.45 });
        let (sim, sim_hours) = fixed_72h(46.0, solar, cons, &p);
        let flux = flux_tariff();
        // 23:30 the day BEFORE the series starts — the series begins at
        // 00:00 tomorrow, exactly the late-evening shape the e2e suite
        // hits after 23:00.
        let now_ts = pinned_now_ts(&sim_hours, -1, 23 * 60 + 30);
        let inputs = PlanInputs {
            simulation: &sim,
            sim_hours: Some(&sim_hours),
            params: &p,
            import_tariff: Some(&flux),
            target_soc_pct: 20.0,
            consumption_tomorrow_kwh: 12.0,
            consumption_sufficient: true,
            now_ts,
            current_soc_pct: 46.0,
            running_window_start: None,
            every_cheap_window: false,
            reserve_is_battery_cutoff: false,
        };
        let rec = plan_overnight_charge(&inputs);
        let PlanRecommendation::Charge {
            kwh,
            window,
            import_tomorrow_with_charge_kwh,
            ..
        } = rec
        else {
            panic!("expected Charge, got {rec:?}")
        };
        assert!(kwh > 0.0);
        // The window is on the series' first day (tomorrow relative to the
        // planning moment) — its draw must be counted in tomorrow's import.
        let tomorrow_date = chrono::DateTime::from_timestamp(now_ts, 0)
            .unwrap()
            .with_timezone(&chrono::Local)
            .date_naive()
            + chrono::Duration::days(1);
        let is_tomorrow = |ts: i64| {
            chrono::DateTime::from_timestamp(ts, 0)
                .unwrap()
                .with_timezone(&chrono::Local)
                .date_naive()
                == tomorrow_date
        };
        let selected_run = first_reachable_occurrence(&sim_hours, &window, now_ts)
            .0
            .map(|occ| occ.run)
            .unwrap_or_default();
        let window_draw_tomorrow: f64 = sim_hours
            .iter()
            .enumerate()
            .filter(|(i, h)| selected_run.contains(i) && is_tomorrow(h.timestamp))
            .map(|(_, h)| p.max_charge_kw * window_overlap_hours(h.timestamp, &window))
            .sum();
        assert!(
            window_draw_tomorrow > 0.0,
            "the window must fall on tomorrow's calendar day in this fixture"
        );
        assert!(
            import_tomorrow_with_charge_kwh >= window_draw_tomorrow - 1e-6,
            "tomorrow import ({import_tomorrow_with_charge_kwh}) must include the window draw ({window_draw_tomorrow}) even when planning after 23:00"
        );
    }

    /// When planning between midnight and the window start, the selected
    /// charge runs later on the planning moment's own day. The Tomorrow
    /// tile remains literal: it reports the following local calendar day's
    /// residual and must not relabel tonight's charge as tomorrow's.
    #[test]
    fn tomorrow_tiles_stay_on_following_date_when_planning_after_midnight() {
        let p = params();
        let solar = {
            let mut s = [0.0; 24];
            for slot in s.iter_mut().take(17).skip(9) {
                *slot = 1.4;
            }
            s
        };
        let cons: [f64; 24] =
            std::array::from_fn(|h| if (17..=21).contains(&h) { 1.0 } else { 0.45 });
        let (_sim_full, mut sim_hours_full) = fixed_72h(46.0, solar, cons, &p);
        // Make the literal following date export while leaving the current
        // day's charge-sizing horizon (which ends at tomorrow's 02:00 cheap
        // period) unchanged.
        for hour in &mut sim_hours_full {
            let local = chrono::DateTime::from_timestamp(hour.timestamp, 0)
                .unwrap()
                .with_timezone(&chrono::Local);
            if local.date_naive() == fixture_date(1) && (9..17).contains(&local.hour()) {
                hour.solar_kwh = 4.0;
            }
        }
        // Strictly forward from 00:14: the payload drops the current hour,
        // so the series begins at 01:00.
        let sim_hours = &sim_hours_full[1..];
        let sim = simulate_battery(sim_hours, &p);
        let flux = flux_tariff();
        let now_ts = pinned_now_ts(sim_hours, 0, 14);
        let inputs = PlanInputs {
            simulation: &sim,
            sim_hours: Some(sim_hours),
            params: &p,
            import_tariff: Some(&flux),
            target_soc_pct: 20.0,
            consumption_tomorrow_kwh: 12.0,
            consumption_sufficient: true,
            now_ts,
            current_soc_pct: 46.0,
            running_window_start: None,
            every_cheap_window: false,
            reserve_is_battery_cutoff: false,
        };
        let rec = plan_overnight_charge(&inputs);
        let PlanRecommendation::Charge {
            window,
            import_tomorrow_with_charge_kwh,
            export_tomorrow_with_charge_kwh,
            ..
        } = rec
        else {
            panic!("expected Charge, got {rec:?}")
        };
        let planning_date = chrono::DateTime::from_timestamp(now_ts, 0)
            .unwrap()
            .with_timezone(&chrono::Local)
            .date_naive();
        let selected = first_reachable_occurrence(sim_hours, &window, now_ts)
            .0
            .expect("a reachable window occurrence after midnight");
        let window_start_date = chrono::DateTime::from_timestamp(selected.start_ts, 0)
            .unwrap()
            .with_timezone(&chrono::Local)
            .date_naive();
        assert_eq!(
            window_start_date, planning_date,
            "fixture must pin tonight's window on the planning moment's own day"
        );

        let tomorrow_date = planning_date + chrono::Duration::days(1);
        let outcome = simulate_with_max_rate(sim_hours, &p, &window, now_ts);
        let is_tomorrow = |h: &SimHourResult| {
            chrono::DateTime::from_timestamp(h.timestamp, 0)
                .unwrap()
                .with_timezone(&chrono::Local)
                .date_naive()
                == tomorrow_date
        };
        let expected_residual: f64 = outcome
            .series
            .iter()
            .filter(|h| is_tomorrow(h))
            .map(|h| h.import_kwh)
            .sum();
        let expected_export: f64 = outcome
            .series
            .iter()
            .filter(|h| is_tomorrow(h))
            .map(|h| h.export_kwh)
            .sum();
        assert!(
            (import_tomorrow_with_charge_kwh - expected_residual).abs() < 1e-9,
            "literal Tomorrow import ({import_tomorrow_with_charge_kwh}) must exclude tonight's charge and equal tomorrow's residual ({expected_residual})"
        );
        assert!(expected_export > 0.0, "fixture must export tomorrow");
        assert!(
            (export_tomorrow_with_charge_kwh - expected_export).abs() < 1e-9,
            "literal Tomorrow export ({export_tomorrow_with_charge_kwh}) must equal only the following date's export ({expected_export})"
        );
    }

    /// A selected occurrence can begin tonight and continue tomorrow.
    /// Attribute only its after-midnight overlap to the literal Tomorrow
    /// tile, rather than the whole occurrence or none of it.
    #[test]
    fn tomorrow_import_counts_only_cross_midnight_charge_overlap() {
        let mut p = params();
        p.capacity_kwh = 20.0;
        p.start_soc_pct = 12.0;
        p.max_charge_kw = 1.0;
        let (sim, sim_hours) = fixed_72h(12.0, [0.0; 24], [0.2; 24], &p);
        let tariff = tariff(&[
            ("00:00", "05:30", 0.07),
            ("05:30", "23:30", 0.30),
            ("23:30", "23:59", 0.07),
        ]);
        let now_ts = pinned_now_ts(&sim_hours, 0, 19 * 60);
        let inputs = PlanInputs {
            simulation: &sim,
            sim_hours: Some(&sim_hours),
            params: &p,
            import_tariff: Some(&tariff),
            target_soc_pct: 60.0,
            consumption_tomorrow_kwh: 12.0,
            consumption_sufficient: true,
            now_ts,
            current_soc_pct: 12.0,
            running_window_start: None,
            every_cheap_window: false,
            reserve_is_battery_cutoff: false,
        };
        let rec = plan_overnight_charge(&inputs);
        let PlanRecommendation::Charge {
            window,
            kwh,
            import_tomorrow_with_charge_kwh,
            ..
        } = rec
        else {
            panic!("expected Charge, got {rec:?}")
        };
        assert_eq!(window.start_min, 23 * 60 + 30);
        assert_eq!(window.end_min, 5 * 60 + 30);

        let planning_date = chrono::DateTime::from_timestamp(now_ts, 0)
            .unwrap()
            .with_timezone(&chrono::Local)
            .date_naive();
        let tomorrow_date = planning_date + chrono::Duration::days(1);
        let selected = first_reachable_occurrence(&sim_hours, &window, now_ts)
            .0
            .expect("a selected cross-midnight occurrence");
        let is_tomorrow = |ts: i64| {
            chrono::DateTime::from_timestamp(ts, 0)
                .unwrap()
                .with_timezone(&chrono::Local)
                .date_naive()
                == tomorrow_date
        };
        let tomorrow_charge_draw: f64 = selected
            .run
            .iter()
            .filter_map(|&i| sim_hours.get(i))
            .filter(|h| is_tomorrow(h.timestamp))
            .map(|h| p.max_charge_kw * window_overlap_hours(h.timestamp, &window))
            .sum();
        assert!(tomorrow_charge_draw > 0.0);
        assert!(
            tomorrow_charge_draw < kwh,
            "only the after-midnight tail belongs to tomorrow"
        );
        let outcome = simulate_with_max_rate(&sim_hours, &p, &window, now_ts);
        let residual: f64 = outcome
            .series
            .iter()
            .filter(|h| is_tomorrow(h.timestamp))
            .map(|h| h.import_kwh)
            .sum();
        let expected = residual + tomorrow_charge_draw;
        assert!(
            (import_tomorrow_with_charge_kwh - expected).abs() < 1e-9,
            "Tomorrow import ({import_tomorrow_with_charge_kwh}) must equal residual ({residual}) plus only the cross-midnight tail ({tomorrow_charge_draw})"
        );
    }

    #[test]
    fn charge_recommendation_exposes_with_charge_series() {
        let p = params();
        let (sim, sim_hours) = simulate_tomorrow(0.2, 0.5, &p);
        let flux = flux_tariff();
        let PlanRecommendation::Charge {
            with_charge_series,
            observed_min_soc_pct,
            after_min_soc_pct,
            ..
        } = plan_overnight_charge(&plan_inputs(&sim, &sim_hours, &p, Some(&flux)))
        else {
            panic!("expected Charge recommendation");
        };
        assert_eq!(
            with_charge_series.len(),
            sim.hours.len(),
            "with_charge_series should cover the same horizon as sim_hours"
        );
        for (i, (ts, _soc)) in with_charge_series.iter().enumerate() {
            assert_eq!(
                *ts, sim.hours[i].timestamp,
                "timestamps must align with the uncharged horizon so the UI can plot them on one x-axis"
            );
        }
        let with_charge_min = with_charge_series
            .iter()
            .map(|(_, s)| *s)
            .fold(f64::INFINITY, f64::min);
        let uncharged_min = sim
            .hours
            .iter()
            .map(|h| h.soc_pct)
            .fold(f64::INFINITY, f64::min);
        assert!(
            with_charge_min >= uncharged_min - 1e-9,
            "with-charge trough {with_charge_min} should not dip below uncharged trough {uncharged_min}"
        );
        assert!(
            (with_charge_min - after_min_soc_pct).abs() < 1e-6,
            "after_min_soc_pct ({after_min_soc_pct}) should equal the min of the with_charge_series ({with_charge_min})"
        );
        assert!(
            observed_min_soc_pct < with_charge_min,
            "planning must show real lift: observed {observed_min_soc_pct} < with-charge {with_charge_min}"
        );
    }

    /// While the recommended charge is running, the battery's SOC can
    /// only rise or hold — a timed AC charge covers the window hours'
    /// load and adds charge on top, so the eco simulation never draws
    /// the battery down inside the window. Pins the property behind the
    /// user-reported "SOC decreasing during the charging period": that
    /// reading came from comparing against the misaligned midnight-
    /// anchored consumption chart, not from the with-charge line itself.
    /// The planner's objective is MINIMAL import: charge just enough
    /// that the re-simulated trough holds the user's floor — never more.
    /// The original grow-only sizing loop overshot badly on multi-night
    /// horizons (each top-up step adds the shortfall measured at the
    /// trough, but because the window repeats every night the trough
    /// responds super-linearly, so the last step jumped well past the
    /// floor and the ask was left oversized — the live-data report was
    /// a 2.7 kWh ask landing the trough at 31% against a 20% floor).
    /// This test scans for the true minimal ask and requires the
    /// recommendation to be within 0.05 kWh of it.
    #[test]
    fn charge_ask_is_minimal_not_oversized() {
        // Deterministic 72-hour fixture (fixed date, all hours present)
        // shaped like the live report: start SOC 46%, flat overnight
        // drain with an evening peak, daytime solar that recovers most
        // but not all of the day's use. The uncharged post-window trough
        // dips well below the 20% floor, so a charge is required.
        let p = params();
        let solar = {
            let mut s = [0.0; 24];
            for slot in s.iter_mut().take(17).skip(9) {
                *slot = 1.4;
            }
            s
        };
        let cons: [f64; 24] =
            std::array::from_fn(|h| if (17..=21).contains(&h) { 1.0 } else { 0.45 });
        let (sim, sim_hours) = fixed_72h(46.0, solar, cons, &p);
        let flux = flux_tariff();
        let rec = plan_overnight_charge(&plan_inputs_with_min(
            &sim,
            &sim_hours,
            &p,
            Some(&flux),
            20.0,
        ));
        let PlanRecommendation::Charge {
            kwh,
            window,
            after_min_soc_pct,
            ..
        } = rec
        else {
            panic!("expected Charge, got {rec:?}")
        };
        assert!(
            after_min_soc_pct >= 20.0,
            "the recommendation must hold the floor (got {after_min_soc_pct})"
        );
        // Ground truth: the returned slot is the minimal whole-minute
        // max-rate schedule whose re-simulated post-window trough clears
        // 20%.
        let duration = window.end_min - window.start_min;
        let now_ts = pinned_now_ts(&sim_hours, 0, 22 * 60);
        let holds = |minutes: u16| {
            let candidate = charge_window_for_duration(&window, minutes);
            simulate_with_max_rate(&sim_hours, &p, &candidate, now_ts).trough_pct >= 20.0
        };
        assert!(
            holds(duration),
            "recommended {kwh} kWh must itself hold the floor"
        );
        // Tightness: shaving a further minute off the recommended slot
        // must break the floor. If a shorter slot still holds, the
        // planner is buying more grid import than the floor needs (the
        // schedule is not minimal).
        if duration > 1 {
            assert!(
                !holds(duration - 1),
                "slot {duration} minutes is not minimal — a shorter slot still holds the floor"
            );
        }
    }

    /// A narrow one-hour window with a heavy drain cannot hold the floor
    /// even at full duration: the ask saturates at the window's
    /// deliverable cap and the recommendation says so honestly. (Under
    /// the one-cycle objective the old companion case — "clamped at the
    /// cap AND the capped ask still holds" — is arithmetically
    /// unreachable: clamping means the cap's lift is smaller than
    /// floor-minus-trough, holding means it is larger. The old test
    /// relied on multi-night compounding, which one-cycle planning
    /// deliberately removes; the bisection now gates purely on
    /// `full_outcome.trough_pct`, so there is no remaining path that
    /// skips minimisation at the cap.)
    #[test]
    fn capped_window_saturates_at_the_deliverable_cap() {
        // One-hour cheapest window: deliverable cap = 2.5 kW x 1 h.
        let narrow = tariff(&[("00:00", "01:00", 0.05), ("01:00", "23:59", 0.30)]);
        let p = params();
        // Start at 30%, flat 0.025 kWh/h drain, no solar: the uncharged
        // trajectory pins at the 10% reserve long before the next
        // window, far below the 45% floor — one capped charge (22.5
        // points of lift) cannot bridge that, so the plan saturates.
        let cons = [0.025; 24];
        let (sim, sim_hours) = fixed_72h(30.0, [0.0; 24], cons, &p);
        let rec = plan_overnight_charge(&plan_inputs_with_min(
            &sim,
            &sim_hours,
            &p,
            Some(&narrow),
            45.0,
        ));
        let PlanRecommendation::Charge {
            kwh,
            window,
            after_min_soc_pct,
            rationale,
            ..
        } = rec
        else {
            panic!("expected Charge, got {rec:?}")
        };
        // The ask is exactly what the one-hour window can deliver.
        assert!((kwh - 2.5).abs() < 1e-9, "kwh {kwh} should hit the cap");
        assert_eq!(window.end_min - window.start_min, 60);
        // The trough truthfully stays below the floor, and the
        // rationale says so instead of pretending the plan holds.
        assert!(
            after_min_soc_pct < 45.0,
            "after_min {after_min_soc_pct} must be the truthful capped trough"
        );
        assert!(rationale.contains("still below"), "rationale: {rationale}");
    }

    /// Deterministic series on a FIXED local date (no wall-clock
    /// dependence): every hour present, so the window occurrences land
    /// at stable indices regardless of when the test runs.
    /// `build_48h_series` anchors on `now` and makes trough shapes vary
    /// by run time — unusable for a test that pins sizing behaviour
    /// (the `sunny_48h` test shipped that way and only passed when run
    /// early enough in the day for its same-day solar to top the battery
    /// up; evening/CI runs dipped below the floor and failed).
    fn fixed_series(
        days: i64,
        start_soc: f64,
        solar_kwh_per_hour: [f64; 24],
        cons_kwh_per_hour: [f64; 24],
        p: &SimulationParams,
    ) -> (SimulationOutput, Vec<SimHourInput>) {
        let mut hours: Vec<SimHourInput> = Vec::new();
        for d in 0..days {
            for h in 0..24u32 {
                let day = fixture_date(d);
                let ts = chrono::Local
                    .from_local_datetime(&day.and_hms_opt(h, 0, 0).unwrap())
                    .earliest()
                    .unwrap()
                    .timestamp();
                hours.push(SimHourInput {
                    timestamp: ts,
                    solar_kwh: solar_kwh_per_hour[h as usize],
                    consumption_kwh: cons_kwh_per_hour[h as usize],
                    ..Default::default()
                });
            }
        }
        let mut p2 = *p;
        p2.start_soc_pct = start_soc;
        let sim = simulate_battery(&hours, &p2);
        (sim, hours)
    }

    /// 48-hour fixed-date variant — the horizon the min-soc sizing tests
    /// were written against. See [`fixed_series`] for why the date is
    /// pinned instead of anchored on the wall clock.
    fn fixed_48h(
        start_soc: f64,
        solar_kwh_per_hour: [f64; 24],
        cons_kwh_per_hour: [f64; 24],
        p: &SimulationParams,
    ) -> (SimulationOutput, Vec<SimHourInput>) {
        fixed_series(2, start_soc, solar_kwh_per_hour, cons_kwh_per_hour, p)
    }

    /// 72-hour fixed-date variant. See [`fixed_series`].
    fn fixed_72h(
        start_soc: f64,
        solar_kwh_per_hour: [f64; 24],
        cons_kwh_per_hour: [f64; 24],
        p: &SimulationParams,
    ) -> (SimulationOutput, Vec<SimHourInput>) {
        fixed_series(3, start_soc, solar_kwh_per_hour, cons_kwh_per_hour, p)
    }

    #[test]
    fn with_charge_soc_never_decreases_inside_the_window() {
        let p = params();
        let (sim, sim_hours) = simulate_tomorrow(0.2, 0.5, &p);
        let flux = flux_tariff();
        let rec = plan_overnight_charge(&plan_inputs(&sim, &sim_hours, &p, Some(&flux)));
        let PlanRecommendation::Charge {
            window,
            with_charge_series,
            kwh,
            ..
        } = rec
        else {
            panic!("expected Charge, got {rec:?}")
        };
        assert!(kwh > 0.0);
        // Re-find the window hours in the series and check monotone
        // non-decreasing SOC across each run's hours.
        let runs = window_runs(&sim_hours, &window);
        assert!(
            !runs.is_empty(),
            "recommendation implies at least one window run"
        );
        for run in &runs {
            for w in run.windows(2) {
                let (_, soc_a) = with_charge_series[w[0]];
                let (_, soc_b) = with_charge_series[w[1]];
                assert!(
                    soc_b >= soc_a - 1e-9,
                    "SOC fell inside the charge window: {soc_a}% -> {soc_b}% at series index {w:?}"
                );
            }
        }
    }

    #[test]
    fn charge_kwh_accounts_for_predicted_solar() {
        // Compare a sunny case (battery reaches target on its own) to a
        // cloudy case (needs a charge). The ask must be zero / smaller
        // in the sunny case — the planner is reading simulated SOC.
        let p = params();
        let flux = flux_tariff();
        let (sim_sunny, sunny_hours) = simulate_tomorrow(1.5, 0.3, &p);
        let (sim_cloudy, cloudy_hours) = simulate_tomorrow(0.2, 0.5, &p);
        let kwh_sunny =
            match plan_overnight_charge(&plan_inputs(&sim_sunny, &sunny_hours, &p, Some(&flux))) {
                PlanRecommendation::NoChargeNeeded { .. } => 0.0,
                PlanRecommendation::Charge { kwh, .. } => kwh,
                other => panic!("unexpected {other:?}"),
            };
        let kwh_cloudy = match plan_overnight_charge(&plan_inputs(
            &sim_cloudy,
            &cloudy_hours,
            &p,
            Some(&flux),
        )) {
            PlanRecommendation::Charge { kwh, .. } => kwh,
            other => panic!("expected Charge, got {other:?}"),
        };
        assert!(
            kwh_sunny < kwh_cloudy,
            "sunny case must ask for less: {kwh_sunny} !< {kwh_cloudy}"
        );
    }

    #[test]
    fn charge_is_clamped_by_window_time_and_rate() {
        // 1 kWh battery-ish scale but a huge deficit: the ask cannot
        // exceed max_charge_kw × window hours, no matter the deficit.
        let p = params();
        let (sim, sim_hours) = simulate_tomorrow(0.0, 0.8, &p);
        let flux = flux_tariff();
        match plan_overnight_charge(&plan_inputs(&sim, &sim_hours, &p, Some(&flux))) {
            PlanRecommendation::Charge { window, kwh, .. } => {
                let hours = (window.end_min - window.start_min) as f64 / 60.0;
                assert!(
                    kwh <= p.max_charge_kw * hours + 1e-9,
                    "kwh {kwh} exceeds rate cap {}",
                    p.max_charge_kw * hours
                );
            }
            other => panic!("expected Charge, got {other:?}"),
        }
    }

    #[test]
    fn no_tariff_config_yields_no_plan() {
        let p = params();
        let (sim, sim_hours) = simulate_tomorrow(0.2, 0.5, &p);
        match plan_overnight_charge(&plan_inputs(&sim, &sim_hours, &p, None)) {
            PlanRecommendation::NoPlan { reason } => {
                assert!(reason.to_lowercase().contains("tariff"), "{reason}");
            }
            other => panic!("expected NoPlan, got {other:?}"),
        }
    }

    #[test]
    fn insufficient_history_yields_no_plan() {
        let p = params();
        let (sim, sim_hours) = simulate_tomorrow(0.2, 0.5, &p);
        let flux = flux_tariff();
        let mut inputs = plan_inputs(&sim, &sim_hours, &p, Some(&flux));
        inputs.consumption_sufficient = false;
        match plan_overnight_charge(&inputs) {
            PlanRecommendation::NoPlan { reason } => {
                assert!(reason.to_lowercase().contains("history"), "{reason}");
            }
            other => panic!("expected NoPlan, got {other:?}"),
        }
    }

    #[test]
    fn no_projection_yields_no_plan() {
        let empty = SimulationOutput {
            hours: Vec::new(),
            total_import_kwh: 0.0,
            total_export_kwh: 0.0,
        };
        let p = params();
        let flux = flux_tariff();
        let mut inputs = plan_inputs(&empty, &[], &p, Some(&flux));
        inputs.consumption_sufficient = true;
        match plan_overnight_charge(&inputs) {
            PlanRecommendation::NoPlan { reason } => {
                assert!(reason.to_lowercase().contains("projection"), "{reason}");
            }
            other => panic!("expected NoPlan, got {other:?}"),
        }
    }

    #[test]
    fn rationale_mentions_the_numbers() {
        let p = params();
        let flux = flux_tariff();
        let (sim, sim_hours) = simulate_tomorrow(0.2, 0.5, &p);
        if let PlanRecommendation::Charge {
            rationale,
            current_soc_pct,
            ..
        } = plan_overnight_charge(&plan_inputs(&sim, &sim_hours, &p, Some(&flux)))
        {
            // The rate should always appear in the rationale regardless
            // of which window was picked.
            assert!(rationale.contains("9.0p") || rationale.contains("26.0p"));
            assert!(rationale.contains("02:00") || rationale.contains("05:00"));
            // The live current SOC drives the rationale and the kWh ask,
            // so it must be present in the user-visible text.
            assert!(rationale.contains("30%"), "rationale: {rationale}");
            assert!((current_soc_pct - 30.0).abs() < 1e-9);
        } else {
            panic!("expected Charge");
        }
    }
    // --- Phase 2 v2: "minimum SOC across the window" objective ---------------
    //
    // The v2 sizing tests below all use fixed_48h (fixed date, every hour
    // present). There is deliberately NO wall-clock-anchored builder here:
    // the old build_48h_sim anchored its series on Local::now(), so the
    // same test dipped below the min-soc floor or not depending on the
    // hour it ran at — green in daytime CI runs, red in the evening
    // (v0.75.8's release run caught it). Tests that genuinely exercise
    // the forward-only payload contract use build_48h_series and derive
    // their expectations from the same series they feed the planner.

    fn plan_inputs_with_min<'a>(
        sim: &'a SimulationOutput,
        sim_hours: &'a [SimHourInput],
        p: &'a SimulationParams,
        tariff: Option<&'a TariffConfig>,
        min_soc_pct: f64,
    ) -> PlanInputs<'a> {
        PlanInputs {
            simulation: sim,
            sim_hours: Some(sim_hours),
            params: p,
            import_tariff: tariff,
            // The existing input field is `target_soc_pct` — during the
            // swap to the v2 objective we'll repurpose it to the min-soc.
            target_soc_pct: min_soc_pct,
            consumption_tomorrow_kwh: 12.0,
            consumption_sufficient: true,
            // The fixed-date/build_48h fixtures start at midnight on the
            // planning day itself, so "now" is 22:00 that same day.
            now_ts: pinned_now_ts(sim_hours, 0, 22 * 60),
            current_soc_pct: 30.0,
            running_window_start: None,
            every_cheap_window: false,
            reserve_is_battery_cutoff: false,
        }
    }

    #[test]
    fn sunny_48h_above_minimum_returns_no_charge() {
        // Steady solar + light load keeps SOC above 50% throughout — no
        // charge needed even with min_soc_pct = 20.
        let p = params();
        let solar = {
            let mut s = [0.0; 24];
            for h in 6..=19 {
                s[h as usize] = 1.5;
            }
            s
        };
        let cons = [0.3; 24];
        let (sim, sim_hours) = fixed_48h(50.0, solar, cons, &p);
        let flux = flux_tariff();
        match plan_overnight_charge(&plan_inputs_with_min(
            &sim,
            &sim_hours,
            &p,
            Some(&flux),
            20.0,
        )) {
            PlanRecommendation::NoChargeNeeded {
                current_soc_pct,
                min_soc_pct,
                observed_min_soc_pct,
                ..
            } => {
                assert_eq!(min_soc_pct, 20.0);
                assert_eq!(current_soc_pct, 30.0);
                assert!(observed_min_soc_pct >= 20.0, "should not need a charge");
            }
            other => panic!("expected NoChargeNeeded, got {other:?}"),
        }
    }

    #[test]
    fn overnight_dip_below_minimum_asks_for_a_charge() {
        // An overnight-peak drain profile the planner CAN hold above the
        // 20% floor: 0.25 kWh/h baseline with a 1.0 kWh/h morning peak,
        // partly covered by midday solar. The uncharged trajectory dips
        // below 20% (floored at the 10% reserve), so a charge is required;
        // the sized charge must lift the re-simulated trough back to ≥ 20%.
        // (The original 0.6/3.0 profile drained ~2× the battery capacity
        // per day — no charge could hold 20% and the truthful answer was
        // the capped caveat.)
        let p = params();
        let solar = {
            let mut s = [0.0; 24];
            for h in 10..=15 {
                s[h as usize] = 1.0;
            }
            s
        };
        let cons: [f64; 24] =
            std::array::from_fn(|h| if (3..=5).contains(&h) { 1.0 } else { 0.25 });
        let (sim, sim_hours) = fixed_48h(30.0, solar, cons, &p);
        let flux = flux_tariff();
        match plan_overnight_charge(&plan_inputs_with_min(
            &sim,
            &sim_hours,
            &p,
            Some(&flux),
            20.0,
        )) {
            PlanRecommendation::Charge {
                window,
                kwh,
                min_soc_pct,
                observed_min_soc_pct,
                after_min_soc_pct,
                current_soc_pct,
                ..
            } => {
                assert_eq!(min_soc_pct, 20.0);
                assert_eq!(current_soc_pct, 30.0);
                assert!(observed_min_soc_pct < 20.0, "expected dip");
                assert!(after_min_soc_pct >= 19.9, "expected after_min >=20");
                assert!(kwh > 0.0);
                assert_eq!(window.start_min, 2 * 60);
            }
            other => panic!("expected Charge, got {other:?}"),
        }
    }

    #[test]
    fn charge_kwh_scales_with_min_soc() {
        // Same trajectory: a higher min_soc_pct asks for more kWh.
        let p = params();
        let solar = {
            let mut s = [0.0; 24];
            for h in 10..=15 {
                s[h as usize] = 1.0;
            }
            s
        };
        let cons: [f64; 24] = std::array::from_fn(|h| if (3..=5).contains(&h) { 3.0 } else { 0.6 });
        let flux = flux_tariff();
        let kwh_for = |m: f64| -> f64 {
            let (sim, sim_hours) = fixed_48h(30.0, solar, cons, &p);
            match plan_overnight_charge(&plan_inputs_with_min(&sim, &sim_hours, &p, Some(&flux), m))
            {
                PlanRecommendation::Charge { kwh, .. } => kwh,
                other => panic!("expected Charge, got {other:?}"),
            }
        };
        let kwh_mid = kwh_for(30.0);
        let kwh_high = kwh_for(60.0);
        assert!(
            kwh_high >= kwh_mid,
            "higher min must ask for at least as much: {kwh_high} vs {kwh_mid}"
        );
    }

    #[test]
    fn min_soc_floor_charges_even_with_high_end_soc() {
        // Battery already ends high (sunny tomorrow) — the old target-SOC
        // logic would say "no charge". With a high min_soc_pct and a real
        // overnight dip, the planner still has to charge.
        let p = params();
        let solar = {
            let mut s = [0.0; 24];
            for h in 10..=18 {
                s[h as usize] = 2.0;
            }
            s
        };
        let cons: [f64; 24] = std::array::from_fn(|h| if (3..=5).contains(&h) { 3.0 } else { 0.4 });
        let flux = flux_tariff();
        let (sim, sim_hours) = fixed_48h(80.0, solar, cons, &p);
        match plan_overnight_charge(&plan_inputs_with_min(
            &sim,
            &sim_hours,
            &p,
            Some(&flux),
            30.0,
        )) {
            PlanRecommendation::Charge {
                observed_min_soc_pct,
                kwh,
                ..
            } => {
                assert!(observed_min_soc_pct < 30.0, "expected dip");
                assert!(kwh > 0.0);
            }
            other => panic!("expected Charge from min_soc floor, got {other:?}"),
        }
    }

    /// Build a 72-hour series with explicit hourly solar/cons arrays,
    /// starting at the current hour (the forecast payload's forward-only
    /// contract, same horizon as the stored radiation window). Returns the
    /// simulation output and the hour inputs together — the planner needs
    /// the original series to re-run the simulation with the proposed
    /// charge applied.
    fn build_48h_series(
        start_soc: f64,
        solar_kwh_per_hour: [f64; 24],
        cons_kwh_per_hour: [f64; 24],
        p: &SimulationParams,
    ) -> (SimulationOutput, Vec<SimHourInput>) {
        // Pin the forward-only fixture at 22:00 on the fixed fixture date;
        // using the wall clock here made the trough and window shape vary
        // with the hour in which the test happened to run.
        let now_hour = 22;
        let mut hours: Vec<SimHourInput> = Vec::new();
        for d in 0..3i64 {
            for h in 0..24u32 {
                if d == 0 && h < now_hour {
                    continue;
                }
                let date = fixture_date(d);
                let ts = chrono::Local
                    .from_local_datetime(&date.and_hms_opt(h, 0, 0).unwrap())
                    .earliest()
                    .unwrap()
                    .timestamp();
                hours.push(SimHourInput {
                    timestamp: ts,
                    solar_kwh: solar_kwh_per_hour[h as usize],
                    consumption_kwh: cons_kwh_per_hour[h as usize],
                    ..Default::default()
                });
            }
        }
        let mut p = *p;
        p.start_soc_pct = start_soc;
        let sim = simulate_battery(&hours, &p);
        (sim, hours)
    }

    /// Re-simulate `sim_hours` with the returned max-rate charge window and
    /// return the lowest SOC across hours after the window ends (up to the
    /// next cheap period). Pure — used by tests to independently verify
    /// `after_min_soc_pct`.
    fn resim_trough_after_flux_window(
        sim_hours: &[SimHourInput],
        p: &SimulationParams,
        window: &ChargeWindow,
        now_ts: i64,
    ) -> f64 {
        simulate_with_max_rate(sim_hours, p, window, now_ts).trough_pct
    }

    #[test]
    fn after_min_is_actual_resimulated_trough_not_analytic_lift() {
        // The user-reported bug (issue #283 planner v2): battery at 4%, min
        // SOC target 20%, planner proposes a charge sized only to lift the
        // TROUGH-hour SOC analytically (4%→20% ≈ 1.8 kWh) — but the charge
        // lands in the 02:00–05:00 window and the following day's drain
        // consumes it long before the next trough, so the battery still
        // falls to ~4%. The corrected planner must size the charge against
        // a real re-simulation of the whole forward window (charging far
        // more than the naive trough lift), report the truthful
        // `after_min_soc_pct`, and set a charge-slot target high enough for
        // the applied plan to actually hold.
        let p = params();
        // Modest, survivable drain: 0.12 kWh/h baseline with a 0.45 kWh/h
        // evening peak — sized so a full-window charge CAN hold 20% across
        // the inter-window span (≈40% of capacity per day).
        let solar = [0.0; 24];
        let cons: [f64; 24] =
            std::array::from_fn(|h| if (18..=21).contains(&h) { 0.45 } else { 0.12 });
        let (sim, sim_hours) = build_48h_series(4.0, solar, cons, &p);
        // Sanity: the uncharged trough sits at the 4% start SOC.
        let pre_min = sim
            .hours
            .iter()
            .map(|h| h.soc_pct)
            .fold(f64::INFINITY, f64::min);
        assert!(
            pre_min < 5.0,
            "pre-condition: uncharged trough ≈ 4%, got {pre_min}"
        );
        let flux = flux_tariff();
        let rec = plan_overnight_charge(&plan_inputs_with_min(
            &sim,
            &sim_hours,
            &p,
            Some(&flux),
            20.0,
        ));
        let PlanRecommendation::Charge {
            kwh,
            window,
            observed_min_soc_pct,
            after_min_soc_pct,
            rationale,
            ..
        } = rec
        else {
            panic!("expected Charge, got {rec:?}")
        };
        assert!(observed_min_soc_pct < 20.0);
        // THE regression assertion: the naive analytic ask (≈1.8 kWh to
        // lift 4%→20%) is NOT enough — the planner must charge more to
        // survive the whole inter-window drain.
        let naive_ask =
            (20.0 - observed_min_soc_pct) / 100.0 * p.capacity_kwh / p.charge_efficiency;
        assert!(
            kwh > naive_ask + 1.0,
            "kwh {kwh} should exceed the naive analytic ask {naive_ask:.2} by a wide margin"
        );
        // The re-simulated trajectory actually holds the minimum...
        assert!(
            after_min_soc_pct >= 19.9,
            "after_min should reflect the real re-simulated trough (≥20%), got {after_min_soc_pct}"
        );
        // ...and the reported number matches an independent re-simulation
        // with the same kWh injected into the same window.
        let real_after_min = resim_trough_after_flux_window(
            &sim_hours,
            &p,
            &window,
            pinned_now_ts(&sim_hours, 0, 22 * 60),
        );
        assert!(
        (real_after_min - after_min_soc_pct).abs() < 0.5,
        "planner's after_min_soc_pct={after_min_soc_pct} should match independent re-sim trough {real_after_min}"
    );
        // The charge-slot target the Apply payload writes is always 100 by
        // design in the v2 one-cycle sizing — the duration is the control
        // variable, and the rate-limit register (HR 111 / HR 313 /
        // HR 1110) governs the charge. The dropped `charge_target_soc_pct`
        // field used to carry this number.
        // No caveat in the rationale — the plan holds.
        assert!(!rationale.contains("still below"), "rationale: {rationale}");
    }

    #[test]
    fn capped_window_reports_truthful_trough_below_minimum() {
        // A tiny charge rate can't deliver the kWh needed to bridge the
        // inter-window drain. The planner must NOT pretend the plan holds:
        // it reports the capped kWh with the truthful re-simulated trough
        // and a rationale that says the minimum can't be met — never the
        // analytic over-estimate the old code produced.
        let mut p = params();
        p.max_charge_kw = 0.5; // 3h window → max 1.5 kWh AC
        let solar = [0.0; 24];
        let cons: [f64; 24] =
            std::array::from_fn(|h| if (18..=21).contains(&h) { 0.45 } else { 0.12 });
        let (sim, sim_hours) = build_48h_series(4.0, solar, cons, &p);
        let flux = flux_tariff();
        let rec = plan_overnight_charge(&plan_inputs_with_min(
            &sim,
            &sim_hours,
            &p,
            Some(&flux),
            20.0,
        ));
        let PlanRecommendation::Charge {
            kwh,
            after_min_soc_pct,
            rationale,
            ..
        } = rec
        else {
            panic!("expected Charge, got {rec:?}")
        };
        // The ask is clamped at what the window can physically deliver.
        assert!(
            (kwh - 1.5).abs() < 1e-6,
            "kwh {kwh} should hit the 1.5 kWh cap"
        );
        // The trough truthfully stays below the minimum.
        assert!(
        after_min_soc_pct < 20.0,
        "after_min {after_min_soc_pct} must be the truthful capped trough, not the analytic 20%"
    );
        // And the rationale says so.
        assert!(rationale.contains("still below"), "rationale: {rationale}");
    }

    #[test]
    fn window_runs_finds_every_night_occurrence() {
        // Pinned 3-day series: the 02:00–05:00 window appears once per night
        // (three occurrences); each is a contiguous 3-hour run, and the runs
        // are separated by the day's non-window hours. Anchored on a fixed
        // date rather than Local::now() — a now-anchored series yields a
        // different occurrence count when the suite runs inside the window
        // (e.g. 00:00–02:00 local), the exact flake class documented for
        // fixed_series above.
        let p = params();
        let (_sim, sim_hours) = fixed_72h(50.0, [0.0; 24], [0.2; 24], &p);
        let window = ChargeWindow {
            start_min: 2 * 60,
            end_min: 5 * 60,
            tomorrow: true,
            rate: 0.09,
        };
        let runs = window_runs(&sim_hours, &window);
        assert_eq!(runs.len(), 3, "one occurrence per night: {runs:?}");
        for run in &runs {
            assert_eq!(run.len(), 3, "3-hour window: {run:?}");
            // Contiguous indices.
            for pair in run.windows(2) {
                assert_eq!(pair[1], pair[0] + 1);
            }
        }
        // The runs are ~21 hours apart (first run ends hours before the
        // second starts).
        assert!(
            runs[1][0] - runs[0][0] >= 20,
            "runs not separated: {runs:?}"
        );
    }

    #[test]
    fn window_runs_includes_partial_hour_overlap() {
        let p = params();
        let (_sim, sim_hours) = fixed_72h(50.0, [0.0; 24], [0.2; 24], &p);
        let window = ChargeWindow {
            start_min: 6 * 60 + 30, // 06:30–07:00 — overlaps the 06:00 bucket
            end_min: 7 * 60,
            tomorrow: false,
            rate: 0.09,
        };
        let runs = window_runs(&sim_hours, &window);
        assert_eq!(runs.len(), 3);
        assert!(runs.iter().all(|run| run.len() == 1));
    }

    #[test]
    fn charge_injection_reaches_battery_during_deficit_hours() {
        // The eco-mode simulator only charges from surplus, so the grid
        // charge injection must offset the hour's unmet load first: an
        // overnight deficit hour (cons 1.0, solar 0) with 2 kWh AC injected
        // must land 2 kWh × eta in the battery (+18pp on 10 kWh), not be
        // swallowed by the deficit.
        let mut p = params();
        p.start_soc_pct = 10.0;
        let ts = hour_ts(2, 0);
        // A single window hour in its own run.
        let hours = vec![SimHourInput {
            timestamp: ts,
            solar_kwh: 0.0,
            consumption_kwh: 1.0,
            ..Default::default()
        }];
        let run = vec![0usize];
        let outcome = simulate_with_charge(&hours, &p, &run, 2.0);
        assert!(
            (outcome.charge_level_pct - 28.0).abs() < 1e-9,
            "10% + 2kWh×0.9/10kWh = 28%, got {}",
            outcome.charge_level_pct
        );
        // Post-window hours are empty → trough == the window-end level.
        assert!((outcome.trough_pct - outcome.charge_level_pct).abs() < 1e-9);
    }

    #[test]
    fn charge_injection_adds_to_existing_surplus() {
        // A daytime hour that already has 0.5 kWh surplus: injecting 1 kWh
        // AC must charge 1.5 kWh AC total (surplus + grid), i.e. +13.5pp
        // on a 10 kWh battery from 10%.
        let mut p = params();
        p.start_soc_pct = 10.0;
        let ts = hour_ts(2, 0);
        let hours = vec![SimHourInput {
            timestamp: ts,
            solar_kwh: 1.0,
            consumption_kwh: 0.5,
            ..Default::default()
        }];
        let run = vec![0usize];
        let outcome = simulate_with_charge(&hours, &p, &run, 1.0);
        assert!(
            (outcome.charge_level_pct - 23.5).abs() < 1e-9,
            "10% + (0.5+1.0)×0.9/10 = 23.5%, got {}",
            outcome.charge_level_pct
        );
    }

    // ----------------------------------------------------------------
    // Export advice (issue #283 stage 2)
    // ----------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn export_inputs<'a>(
        sim_hours: &'a [SimHourInput],
        p: &'a SimulationParams,
        export_tariff: &'a TariffConfig,
        import_tariff: &'a TariffConfig,
        charge_window: Option<&'a ChargeWindow>,
        now_ts: i64,
    ) -> ExportPlanInputs<'a> {
        ExportPlanInputs {
            sim_hours,
            params: p,
            export_tariff,
            // The horizon and the arbitrage replacement rate (Flux's
            // 9p off-peak) come from the import tariff.
            import_tariff,
            charge_window,
            hold_window: None,
            floor_pct: 20.0,
            now_ts,
            every_cheap_window: false,
            backstop: None,
        }
    }

    /// Idle day (no solar, no load) so hand-computed SOC arithmetic
    /// pins the sizing exactly.
    fn idle_day_hours(day_offset: i64) -> Vec<SimHourInput> {
        (0..24)
            .map(|h| SimHourInput {
                timestamp: hour_ts(h as u32, day_offset),
                solar_kwh: 0.0,
                consumption_kwh: 0.0,
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn export_advice_sells_the_peak_window_on_a_flux_tariff() {
        // 10 kWh battery at 80%, floor 20%: sellable stored = 6 kWh →
        // 5.7 kWh AC at 95% discharge efficiency → 2.5 kW caps it at
        // 136 whole minutes (137 would dip to 19.9%).
        let p = SimulationParams {
            start_soc_pct: 80.0,
            ..params()
        };
        let hours = idle_day_hours(0);
        let now = pinned_now_ts(&hours, 0, 12 * 60);
        let advice = plan_export_window(&export_inputs(
            &hours,
            &p,
            &flux_tariff(),
            &flux_tariff(),
            None,
            now,
        ));
        let ExportAdvice::Export {
            window,
            kwh,
            after_min_soc_pct,
            earning,
            min_soc_pct,
            with_export_series,
            ..
        } = advice
        else {
            panic!("expected an export recommendation, got {advice:?}");
        };
        assert_eq!(window.start_min, 16 * 60);
        assert_eq!(window.end_min, 16 * 60 + 136);
        assert!(
            (window.rate - 0.35).abs() < 1e-9,
            "peak rate, got {}",
            window.rate
        );
        assert!((kwh - 2.5 * 136.0 / 60.0).abs() < 1e-9, "kwh = {kwh}");
        assert!((earning - kwh * 0.35).abs() < 1e-9);
        assert_eq!(min_soc_pct, 20.0);
        assert!(
            after_min_soc_pct >= 20.0,
            "floor must hold, got {after_min_soc_pct}"
        );
        assert!(!with_export_series.is_empty());
    }

    #[test]
    fn export_advice_checks_trough_after_shortened_non_rounded_window() {
        // The tariff window starts at 16:07 and the household load at 19:00
        // must still be covered above the 20% floor. A later 20:00 solar
        // surplus raises that hourly endpoint again, so a calculation that
        // starts after the original occurrence's last hour would miss the
        // real trough at 19:00.
        let p = SimulationParams {
            start_soc_pct: 80.0,
            ..params()
        };
        let export_tariff = tariff(&[("16:07", "20:53", 0.35)]);
        let import_tariff = tariff(&[
            ("00:00", "02:13", 0.20),
            ("02:13", "05:17", 0.09),
            ("05:17", "23:59", 0.20),
        ]);
        let mut hours = idle_day_hours(0);
        hours.extend(idle_day_hours(1));
        hours[19].consumption_kwh = 3.0;
        hours[20].solar_kwh = 2.0;
        let now = pinned_now_ts(&hours, 0, 12 * 60);

        let advice = plan_export_window(&export_inputs(
            &hours,
            &p,
            &export_tariff,
            &import_tariff,
            None,
            now,
        ));
        let ExportAdvice::Export {
            window,
            after_min_soc_pct,
            ..
        } = advice
        else {
            panic!("expected an export recommendation, got {advice:?}");
        };

        assert_eq!(window.start_min, 16 * 60 + 7);
        assert_eq!(
            window.end_min,
            17 * 60 + 23,
            "the 19:00 load must constrain a shortened non-rounded export window"
        );
        assert!(after_min_soc_pct >= 20.0);
    }

    #[test]
    fn export_advice_shortens_the_window_to_hold_the_floor() {
        // 40% start: sellable stored = 2 kWh → 1.9 kWh AC → 45 minutes.
        let p = SimulationParams {
            start_soc_pct: 40.0,
            ..params()
        };
        let hours = idle_day_hours(0);
        let now = pinned_now_ts(&hours, 0, 12 * 60);
        let advice = plan_export_window(&export_inputs(
            &hours,
            &p,
            &flux_tariff(),
            &flux_tariff(),
            None,
            now,
        ));
        let ExportAdvice::Export { window, kwh, .. } = advice else {
            panic!("expected an export recommendation, got {advice:?}");
        };
        assert_eq!(window.start_min, 16 * 60);
        assert_eq!(window.end_min, 16 * 60 + 45);
        assert!((kwh - 2.5 * 45.0 / 60.0).abs() < 1e-9, "kwh = {kwh}");
    }

    /// Review H11: the sellable energy is bounded by the discharge cap
    /// MINUS the house's net load — the home is served first, and only
    /// the spare capacity can leave for the grid.
    fn hours_with_peak_load(load_kwh: f64) -> Vec<SimHourInput> {
        idle_day_hours(0)
            .into_iter()
            .map(|mut h| {
                // Flux peak window 16:00–21:00.
                if h.timestamp >= hour_ts(16, 0) && h.timestamp < hour_ts(21, 0) {
                    h.consumption_kwh = load_kwh;
                }
                h
            })
            .collect()
    }

    #[test]
    fn inject_export_discharge_limits_to_spare_capacity_after_house_load() {
        // 2.5 kW cap. Hour 16 carries a 2 kW house load (no solar): the
        // battery's discharge capacity is already committed to the home for
        // all but 0.5 kW, so only 0.5 kWh of that hour can be sold. Hour 17
        // is idle: the full 2.5 kW is spare.
        let mut hours = vec![
            SimHourInput {
                timestamp: hour_ts(16, 0),
                solar_kwh: 0.0,
                consumption_kwh: 2.0,
                ..Default::default()
            },
            SimHourInput {
                timestamp: hour_ts(17, 0),
                solar_kwh: 0.0,
                consumption_kwh: 0.0,
                ..Default::default()
            },
        ];
        let window = ChargeWindow {
            start_min: 16 * 60,
            end_min: 18 * 60,
            rate: 0.35,
            tomorrow: false,
        };
        let injected = inject_export_discharge(&mut hours, &[0usize, 1], &window, 2.5);
        assert!(
            (injected - 3.0).abs() < 1e-9,
            "0.5 kWh (loaded hour) + 2.5 kWh (idle hour) = 3.0, got {injected}"
        );
        assert!(
            (hours[0].solar_kwh - (-0.5)).abs() < 1e-9,
            "loaded hour: only the spare 0.5 kW injected, got {}",
            hours[0].solar_kwh
        );
        assert!(
            (hours[1].solar_kwh - (-2.5)).abs() < 1e-9,
            "idle hour: full 2.5 kW injected, got {}",
            hours[1].solar_kwh
        );
    }

    #[test]
    fn export_advice_does_not_sell_the_house_loads_share_of_the_cap() {
        // Review H11: a 2 kW cooking hour inside the export window shares
        // the 2.5 kW discharge cap — only 0.5 kW of that hour is spare.
        // The advice must therefore sell strictly less than the
        // theoretical cap × duration output.
        let p = SimulationParams {
            start_soc_pct: 80.0,
            ..params()
        };
        // One cooking hour at the start of an otherwise idle peak, so the
        // chosen window (which starts at the peak open) always overlaps it.
        let hours: Vec<SimHourInput> = idle_day_hours(0)
            .into_iter()
            .map(|mut h| {
                if h.timestamp == hour_ts(16, 0) {
                    h.consumption_kwh = 2.0;
                }
                h
            })
            .collect();
        let now = pinned_now_ts(&hours, 0, 12 * 60);
        let advice = plan_export_window(&export_inputs(
            &hours,
            &p,
            &flux_tariff(),
            &flux_tariff(),
            None,
            now,
        ));
        let ExportAdvice::Export {
            window,
            kwh,
            after_min_soc_pct,
            ..
        } = advice
        else {
            panic!("expected an export recommendation, got {advice:?}");
        };
        let theoretical = 2.5 * window_duration_minutes(&window) as f64 / 60.0;
        assert!(
            kwh < theoretical - 1.0,
            "the cooking hour's 2 kW must come out of the sold energy: kwh {kwh} vs \
             theoretical {theoretical}"
        );
        assert!(
            after_min_soc_pct >= 20.0,
            "floor must hold, got {after_min_soc_pct}"
        );
    }

    #[test]
    fn export_advice_rejects_when_house_load_exceeds_the_discharge_cap() {
        // 4 kW house load against a 2.5 kW cap: the battery is fully
        // committed to the home for the whole peak — nothing is spare to
        // sell, however much stored energy sits above the floor.
        let p = SimulationParams {
            start_soc_pct: 80.0,
            ..params()
        };
        let hours = hours_with_peak_load(4.0);
        let now = pinned_now_ts(&hours, 0, 12 * 60);
        let advice = plan_export_window(&export_inputs(
            &hours,
            &p,
            &flux_tariff(),
            &flux_tariff(),
            None,
            now,
        ));
        let ExportAdvice::NoExport { reason } = advice else {
            panic!("expected a no-export verdict, got {advice:?}");
        };
        let reason = reason.to_lowercase();
        assert!(
            reason.contains("spare") || reason.contains("floor"),
            "reason should explain nothing is spare: {reason}"
        );
    }

    #[test]
    fn export_advice_rejects_when_the_arbitrage_loses() {
        // Best export rate 10p against a 9p replacement rate: the
        // round trip (0.9 × 0.95) makes replacing the energy cost more
        // than selling earns, so no export is advised.
        let p = SimulationParams {
            start_soc_pct: 80.0,
            ..params()
        };
        let weak_export = tariff(&[
            ("00:00", "15:00", 0.05),
            ("15:00", "21:00", 0.10),
            ("21:00", "23:59", 0.05),
        ]);
        let hours = idle_day_hours(0);
        let now = pinned_now_ts(&hours, 0, 12 * 60);
        let advice = plan_export_window(&export_inputs(
            &hours,
            &p,
            &weak_export,
            &flux_tariff(),
            None,
            now,
        ));
        let ExportAdvice::NoExport { reason } = advice else {
            panic!("expected a no-export verdict, got {advice:?}");
        };
        let reason = reason.to_lowercase();
        assert!(
            reason.contains("replace") || reason.contains("round trip") || reason.contains("worth"),
            "reason should explain the economics: {reason}"
        );
    }

    #[test]
    fn export_advice_rejects_when_nothing_is_spare() {
        // 25% start against a 20% floor: 0.5 kWh stored → 0.475 kWh AC
        // — under the scheduling threshold even at best.
        let p = SimulationParams {
            start_soc_pct: 25.0,
            ..params()
        };
        let hours = idle_day_hours(0);
        let now = pinned_now_ts(&hours, 0, 12 * 60);
        let advice = plan_export_window(&export_inputs(
            &hours,
            &p,
            &flux_tariff(),
            &flux_tariff(),
            None,
            now,
        ));
        let ExportAdvice::NoExport { reason } = advice else {
            panic!("expected a no-export verdict, got {advice:?}");
        };
        let reason = reason.to_lowercase();
        assert!(
            reason.contains("spare") || reason.contains("floor"),
            "reason should explain the battery has nothing to sell: {reason}"
        );
    }

    #[test]
    fn export_advice_stands_down_once_the_window_has_passed() {
        // At 22:00 the 16:00–21:00 peak is gone; tomorrow's occurrence
        // is a fresh cycle's business, so no export is advised.
        let p = SimulationParams {
            start_soc_pct: 80.0,
            ..params()
        };
        let hours = idle_day_hours(0);
        let now = pinned_now_ts(&hours, 0, 22 * 60);
        let advice = plan_export_window(&export_inputs(
            &hours,
            &p,
            &flux_tariff(),
            &flux_tariff(),
            None,
            now,
        ));
        let ExportAdvice::NoExport { reason } = advice else {
            panic!("expected a no-export verdict, got {advice:?}");
        };
        let reason = reason.to_lowercase();
        assert!(
            reason.contains("window") || reason.contains("horizon"),
            "reason should explain no window remains: {reason}"
        );
    }

    #[test]
    fn export_advice_composes_with_the_charge_plan() {
        // A 30% battery with an overnight top-up planned for tomorrow:
        // the export rides the charged trajectory — sell today's
        // surplus above the floor now, then the planned charge lands
        // after the export window without contradiction.
        let p = SimulationParams {
            start_soc_pct: 30.0,
            ..params()
        };
        let mut hours = idle_day_hours(0);
        hours.extend(idle_day_hours(1));
        let now = pinned_now_ts(&hours, 0, 12 * 60);
        let charge_window = ChargeWindow {
            start_min: 2 * 60,
            end_min: 5 * 60,
            tomorrow: true,
            rate: 0.09,
        };
        let advice = plan_export_window(&export_inputs(
            &hours,
            &p,
            &flux_tariff(),
            &flux_tariff(),
            Some(&charge_window),
            now,
        ));
        let ExportAdvice::Export {
            kwh,
            with_export_series,
            ..
        } = advice
        else {
            panic!("expected an export recommendation, got {advice:?}");
        };
        // 30% → 20% floor: 1 kWh stored → 0.95 kWh AC → 22 whole minutes.
        assert!((kwh - 2.5 * 22.0 / 60.0).abs() < 1e-9, "kwh = {kwh}");
        // The composed series stops at the cycle horizon (the next
        // charge occurrence) but includes its first hour — so the
        // planned charge must lift the series across that boundary.
        let soc_at = |day: i64, hour: u32| {
            with_export_series
                .iter()
                .find(|(ts, _)| {
                    chrono::DateTime::from_timestamp(*ts, 0).is_some_and(|dt| {
                        let local = dt.with_timezone(&chrono::Local);
                        let now_local = chrono::DateTime::from_timestamp(now, 0)
                            .expect("now")
                            .with_timezone(&chrono::Local);
                        local.date_naive() == now_local.date_naive() + chrono::Duration::days(day)
                            && local.hour() == hour
                    })
                })
                .map(|(_, soc)| *soc)
        };
        let before_charge = soc_at(1, 1).expect("series covers the hour before the planned charge");
        let after_charge_start =
            soc_at(1, 2).expect("series covers the first hour of the planned charge");
        assert!(
            after_charge_start > before_charge,
            "planned charge must lift the composed series: {before_charge} → {after_charge_start}"
        );
    }
    // ----------------------------------------------------------------
    // Running empty at the reserve (issue #360)
    // ----------------------------------------------------------------

    /// Overnight drain the 10% reserve can't cover: the uncharged battery
    /// sits empty on grid power through the 03:00–05:00 load and beyond.
    fn drains_to_the_reserve() -> (SimulationOutput, Vec<SimHourInput>) {
        let solar = {
            let mut s = [0.0; 24];
            for h in 10..=15 {
                s[h as usize] = 1.0;
            }
            s
        };
        let cons: [f64; 24] =
            std::array::from_fn(|h| if (3..=5).contains(&h) { 1.0 } else { 0.25 });
        fixed_48h(30.0, solar, cons, &params())
    }

    #[test]
    fn min_soc_at_or_below_the_reserve_charges_when_the_battery_would_run_empty() {
        // The simulation never discharges below the 10% reserve, so a
        // minimum at or under it was always "held" and the plan never
        // charged, even with the battery empty on grid power until solar.
        let p = params();
        let (sim, sim_hours) = drains_to_the_reserve();
        let flux = flux_tariff();
        for min in [10.0, 4.0] {
            match plan_overnight_charge(&plan_inputs_with_min(
                &sim,
                &sim_hours,
                &p,
                Some(&flux),
                min,
            )) {
                PlanRecommendation::Charge {
                    kwh,
                    min_soc_pct,
                    after_min_soc_pct,
                    rationale,
                    ..
                } => {
                    assert!(kwh > 0.0, "min {min}: expected a charge");
                    assert_eq!(min_soc_pct, min, "min {min}: reports the user's setting");
                    assert!(
                        after_min_soc_pct > 10.0,
                        "min {min}: the charge must keep the battery off the reserve, got {after_min_soc_pct}"
                    );
                    assert!(
                        rationale.contains("reserve"),
                        "min {min}: rationale should explain the empty battery: {rationale}"
                    );
                }
                other => panic!("min {min}: expected Charge, got {other:?}"),
            }
        }
    }

    #[test]
    fn zero_minimum_never_charges_from_the_grid() {
        // 0% is the user's "solar only" setting: no grid charge, even when
        // the battery will run empty.
        let p = params();
        let (sim, sim_hours) = drains_to_the_reserve();
        match plan_overnight_charge(&plan_inputs_with_min(
            &sim,
            &sim_hours,
            &p,
            Some(&flux_tariff()),
            0.0,
        )) {
            PlanRecommendation::NoChargeNeeded { min_soc_pct, .. } => assert_eq!(min_soc_pct, 0.0),
            other => panic!("expected NoChargeNeeded, got {other:?}"),
        }
    }

    #[test]
    fn a_battery_that_never_runs_empty_needs_no_charge_at_a_reserve_minimum() {
        let p = params();
        let solar = {
            let mut s = [0.0; 24];
            for h in 6..=19 {
                s[h as usize] = 1.5;
            }
            s
        };
        let (sim, sim_hours) = fixed_48h(50.0, solar, [0.3; 24], &p);
        match plan_overnight_charge(&plan_inputs_with_min(
            &sim,
            &sim_hours,
            &p,
            Some(&flux_tariff()),
            10.0,
        )) {
            PlanRecommendation::NoChargeNeeded { min_soc_pct, .. } => assert_eq!(min_soc_pct, 10.0),
            other => panic!("expected NoChargeNeeded, got {other:?}"),
        }
    }

    #[test]
    fn touching_the_reserve_without_drawing_from_the_grid_needs_no_charge() {
        // 12% start on a 10 kWh pack with a 10% reserve: 0.19 kWh AC is
        // usable, and the 08:00 load is exactly that. The battery ends the
        // hour at the reserve but the house never imports, and midday solar
        // refills it — no charge to buy.
        let p = SimulationParams {
            start_soc_pct: 12.0,
            ..params()
        };
        let mut solar = [0.0; 24];
        solar[10..=15].fill(1.0);
        let mut cons = [0.0; 24];
        cons[8] = 0.19;
        let (sim, sim_hours) = fixed_48h(12.0, solar, cons, &p);
        match plan_overnight_charge(&plan_inputs_with_min(
            &sim,
            &sim_hours,
            &p,
            Some(&flux_tariff()),
            10.0,
        )) {
            PlanRecommendation::NoChargeNeeded { .. } => {}
            other => panic!("expected NoChargeNeeded, got {other:?}"),
        }
    }

    #[test]
    fn paused_battery_at_a_full_reserve_needs_no_charge() {
        // A 100% reserve holds the battery (load limiter pause): it never
        // discharges, so charging can't stop the import and must not try.
        let p = SimulationParams {
            start_soc_pct: 50.0,
            reserve_soc_pct: 100.0,
            ..params()
        };
        let (sim, sim_hours) = fixed_48h(50.0, [0.0; 24], [0.5; 24], &p);
        match plan_overnight_charge(&plan_inputs_with_min(
            &sim,
            &sim_hours,
            &p,
            Some(&flux_tariff()),
            10.0,
        )) {
            PlanRecommendation::NoChargeNeeded { .. } => {}
            other => panic!("expected NoChargeNeeded, got {other:?}"),
        }
    }

    #[test]
    fn a_dip_before_the_cheap_window_alone_needs_no_charge() {
        // Daytime cheap window 13:00–16:00. The battery dips below the 20%
        // minimum at 07:00–10:00 — before the window, where no charge can
        // reach — and midday solar refills it for the rest of the cycle.
        // That used to fall through to the charge path and shrink the slot
        // to a meaningless minute.
        let p = params();
        let cheap_afternoon = tariff(&[
            ("00:00", "13:00", 0.30),
            ("13:00", "16:00", 0.10),
            ("16:00", "23:59", 0.30),
        ]);
        let mut solar = [0.0; 24];
        solar[11..=17].fill(2.0);
        let cons: [f64; 24] = std::array::from_fn(|h| if (6..=9).contains(&h) { 1.0 } else { 0.1 });
        let (sim, sim_hours) = fixed_48h(30.0, solar, cons, &p);
        let inputs = PlanInputs {
            now_ts: pinned_now_ts(&sim_hours, 0, 0),
            ..plan_inputs_with_min(&sim, &sim_hours, &p, Some(&cheap_afternoon), 20.0)
        };
        assert!(
            sim.hours.iter().take(12).any(|h| h.soc_pct < 20.0),
            "fixture must dip below the minimum before the window"
        );
        match plan_overnight_charge(&inputs) {
            PlanRecommendation::NoChargeNeeded {
                observed_min_soc_pct,
                ..
            } => assert!(
                observed_min_soc_pct >= 20.0,
                "reports the low across the hours a charge could change, got {observed_min_soc_pct}"
            ),
            other => panic!("expected NoChargeNeeded, got {other:?}"),
        }
    }

    #[test]
    fn export_advice_sells_down_to_the_reserve_when_nothing_follows() {
        // Floor at the 10% reserve with an idle house after the window: the
        // battery can be sold right down to the reserve — nothing is left
        // to import.
        let p = SimulationParams {
            start_soc_pct: 80.0,
            ..params()
        };
        let hours = idle_day_hours(0);
        let now = pinned_now_ts(&hours, 0, 12 * 60);
        let advice = plan_export_window(&ExportPlanInputs {
            floor_pct: 10.0,
            ..export_inputs(&hours, &p, &flux_tariff(), &flux_tariff(), None, now)
        });
        let ExportAdvice::Export {
            min_soc_pct,
            after_min_soc_pct,
            ..
        } = advice
        else {
            panic!("expected an export recommendation, got {advice:?}");
        };
        assert_eq!(min_soc_pct, 10.0);
        assert!(
            after_min_soc_pct < 10.5,
            "sells to the reserve, got {after_min_soc_pct}"
        );
    }

    #[test]
    fn export_advice_keeps_enough_to_cover_the_evening_at_a_reserve_floor() {
        // Floor at the 10% reserve, 0.5 kWh/h of load 21:00–02:00 after the
        // 16:00–21:00 export window. Selling to the reserve would leave that
        // load on grid power, so the export keeps 2.5 kWh AC (2.63 kWh
        // stored) back: 8 − 1 − 2.63 = 4.37 kWh stored → 4.15 kWh AC →
        // 99 whole minutes at 2.5 kW.
        let p = SimulationParams {
            start_soc_pct: 80.0,
            ..params()
        };
        let mut hours = idle_day_hours(0);
        hours.extend(idle_day_hours(1));
        for h in [21, 22, 23, 24, 25] {
            hours[h].consumption_kwh = 0.5;
        }
        let now = pinned_now_ts(&hours, 0, 12 * 60);
        let advice = plan_export_window(&ExportPlanInputs {
            floor_pct: 10.0,
            ..export_inputs(&hours, &p, &flux_tariff(), &flux_tariff(), None, now)
        });
        let ExportAdvice::Export {
            window,
            min_soc_pct,
            ..
        } = advice
        else {
            panic!("expected an export recommendation, got {advice:?}");
        };
        assert_eq!(min_soc_pct, 10.0);
        assert_eq!(window.start_min, 16 * 60);
        assert_eq!(window.end_min, 16 * 60 + 99);
    }

    #[test]
    fn next_cheap_window_start_is_the_next_occurrence_after_the_export() {
        // Issue #407. Flux's cheap window starts at 02:00.
        let mut hours = idle_day_hours(0);
        hours.extend(idle_day_hours(1));
        let t = flux_tariff();
        assert_eq!(
            next_cheap_window_start(&hours, &t, hour_ts(18, 0), false),
            Some(hour_ts(2, 1))
        );
        // Inside the window the next one is beyond the series: its end.
        assert_eq!(
            next_cheap_window_start(&hours, &t, hour_ts(3, 1), false),
            Some(hour_ts(0, 2))
        );
        // An empty tariff has no window: the end of the series again.
        assert_eq!(
            next_cheap_window_start(&hours, &tariff(&[]), hour_ts(18, 0), false),
            Some(hour_ts(0, 2))
        );
        // Outside the series nothing is known.
        assert_eq!(
            next_cheap_window_start(&hours, &t, hour_ts(0, 2), false),
            None
        );
        assert_eq!(
            next_cheap_window_start(&[], &t, hour_ts(18, 0), false),
            None
        );
    }

    /// The evening fixture: 0.5 kWh/h of house load 21:00–02:00 after the
    /// 16:00–21:00 export window, at 80% with a 10% floor.
    fn backstop_day(evening_kwh: f64) -> Vec<SimHourInput> {
        let mut hours = idle_day_hours(0);
        hours.extend(idle_day_hours(1));
        for h in [21, 22, 23, 24, 25] {
            hours[h].consumption_kwh = evening_kwh;
        }
        hours
    }

    fn backstop_advice(
        median: &[SimHourInput],
        busy: &[SimHourInput],
        margin_pct: f64,
        start_soc_pct: f64,
    ) -> ExportAdvice {
        let p = SimulationParams {
            start_soc_pct,
            ..params()
        };
        let now = pinned_now_ts(median, 0, 12 * 60);
        plan_export_window(&ExportPlanInputs {
            floor_pct: 10.0,
            backstop: Some(ExportBackstop {
                hours: busy,
                margin_pct,
            }),
            ..export_inputs(median, &p, &flux_tariff(), &flux_tariff(), None, now)
        })
    }

    #[test]
    fn export_backstop_with_no_margin_and_the_same_day_changes_nothing() {
        // Issue #407: the median day already holds back 2.5 kWh AC; a
        // back-stop that agrees with it and asks no margin sells the same 99
        // minutes.
        let hours = backstop_day(0.5);
        let ExportAdvice::Export { window, .. } = backstop_advice(&hours, &hours, 0.0, 80.0) else {
            panic!("expected an export");
        };
        assert_eq!(window.end_min, 16 * 60 + 99);
    }

    #[test]
    fn export_backstop_margin_shortens_the_export() {
        // 5 points more kept: 80 − 0.4386/min ≥ 10 + 26.32 + 5 → 88 minutes.
        let hours = backstop_day(0.5);
        let ExportAdvice::Export { window, .. } = backstop_advice(&hours, &hours, 5.0, 80.0) else {
            panic!("expected an export");
        };
        assert_eq!(window.end_min, 16 * 60 + 88);
    }

    #[test]
    fn export_backstop_a_busy_evening_wins_over_the_median_forecast() {
        // The median says 0.5 kWh/h, the busy day 0.8: 4 kWh AC (42.1 points)
        // plus 10 plus the 5 point margin must stay → 52 minutes.
        let median = backstop_day(0.5);
        let busy = backstop_day(0.8);
        let ExportAdvice::Export {
            window, rationale, ..
        } = backstop_advice(&median, &busy, 5.0, 80.0)
        else {
            panic!("expected an export");
        };
        assert_eq!(window.end_min, 16 * 60 + 52);
        // The card says why the export is shorter than the median allows.
        assert!(
            rationale.contains("busy evening") && rationale.contains("5 points"),
            "{rationale}"
        );
    }

    #[test]
    fn export_backstop_stands_down_when_nothing_is_spare_on_the_busy_day() {
        let median = backstop_day(0.5);
        let busy = backstop_day(0.8);
        let advice = backstop_advice(&median, &busy, 5.0, 40.0);
        let ExportAdvice::NoExport { reason } = advice else {
            panic!("expected no export, got {advice:?}");
        };
        assert!(reason.contains("busy evening"), "{reason}");
    }

    #[test]
    fn export_backstop_never_lengthens_an_export_over_the_median_rule() {
        // A quiet back-stop day (less than the median) cannot sell more than
        // the median rule allows.
        let median = backstop_day(0.5);
        let quiet = backstop_day(0.1);
        let ExportAdvice::Export { window, .. } = backstop_advice(&median, &quiet, 0.0, 80.0)
        else {
            panic!("expected an export");
        };
        assert!(window.end_min <= 16 * 60 + 99, "{}", window.end_min);
    }

    #[test]
    fn export_backstop_hours_that_do_not_line_up_hold_the_export_back() {
        // A pessimistic series that doesn't match the projection hour for
        // hour can't be trusted: no export rather than a guessed one.
        let median = backstop_day(0.5);
        let short = &median[..median.len() - 1];
        assert!(matches!(
            backstop_advice(&median, short, 5.0, 80.0),
            ExportAdvice::NoExport { .. }
        ));
        let mut shifted = median.clone();
        shifted[3].timestamp += 60;
        assert!(matches!(
            backstop_advice(&median, &shifted, 5.0, 80.0),
            ExportAdvice::NoExport { .. }
        ));
    }

    // ----------------------------------------------------------------
    // Golden outputs (issue #359, Phase 0)
    // ----------------------------------------------------------------
    //
    // The planner strategies #359 adds must leave the default planner
    // untouched. These pin the complete output of `plan_overnight_charge`
    // for every recommendation shape — window, energy, SOC figures,
    // rationale, overlay series and the Tomorrow tiles — so any drift in
    // the existing behaviour fails here. Timestamps are rendered as hour
    // offsets from the first input hour, keeping the strings independent
    // of the machine's timezone.

    /// Canonical text form of a recommendation, stable to 4 decimals.
    fn golden_render(rec: &PlanRecommendation, sim_hours: &[SimHourInput]) -> String {
        let origin = sim_hours.first().map(|h| h.timestamp).unwrap_or(0);
        match rec {
            PlanRecommendation::NoChargeNeeded {
                current_soc_pct,
                min_soc_pct,
                observed_min_soc_pct,
            } => format!(
                "no_charge current={current_soc_pct:.4} min={min_soc_pct:.4} \
                 observed={observed_min_soc_pct:.4}"
            ),
            PlanRecommendation::Charge {
                window,
                kwh,
                min_soc_pct,
                observed_min_soc_pct,
                after_min_soc_pct,
                current_soc_pct,
                rationale,
                with_charge_series,
                import_tomorrow_with_charge_kwh,
                export_tomorrow_with_charge_kwh,
            } => {
                let series: Vec<String> = with_charge_series
                    .iter()
                    .map(|(ts, soc)| format!("{}:{soc:.4}", (ts - origin) / 3600))
                    .collect();
                format!(
                    "charge window={}-{} tomorrow={} rate={:.4} kwh={kwh:.4} \
                     min={min_soc_pct:.4} observed={observed_min_soc_pct:.4} \
                     after={after_min_soc_pct:.4} current={current_soc_pct:.4} \
                     import_tw={import_tomorrow_with_charge_kwh:.4} \
                     export_tw={export_tomorrow_with_charge_kwh:.4}\n\
                     rationale={rationale}\nseries={}",
                    hhmm(window.start_min),
                    hhmm(window.end_min),
                    window.tomorrow,
                    window.rate,
                    series.join(" "),
                )
            }
            PlanRecommendation::ChargeAndHold { .. } => {
                panic!("the default planner never holds: {rec:?}")
            }
            PlanRecommendation::NoPlan { reason } => format!("no_plan reason={reason}"),
        }
    }

    /// Bruce's setup from issue #359: 19 kWh battery, 3.6 kW inverter,
    /// cheap 23:00–06:00 split across the tariff's boundary rows.
    fn bruce_tariff() -> TariffConfig {
        tariff(&[
            ("00:00", "06:00", 0.07),
            ("06:00", "23:00", 0.27),
            ("23:00", "23:59", 0.07),
        ])
    }

    fn bruce_params() -> SimulationParams {
        SimulationParams {
            capacity_kwh: 19.0,
            start_soc_pct: 40.0,
            reserve_soc_pct: 4.0,
            max_charge_kw: 3.6,
            max_discharge_kw: 3.6,
            charge_efficiency: 0.9,
            discharge_efficiency: 0.95,
        }
    }

    /// Every recommendation shape the default planner produces, as
    /// `(name, rendered output)`.
    fn golden_scenarios() -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        let p = params();
        let flux = flux_tariff();
        let midday_solar = {
            let mut s = [0.0; 24];
            for h in 10..=15 {
                s[h as usize] = 1.0;
            }
            s
        };
        let morning_peak: [f64; 24] =
            std::array::from_fn(|h| if (3..=5).contains(&h) { 1.0 } else { 0.25 });

        // Cloudy day: the drain exceeds the window, so the plan saturates.
        let (sim, hours) = simulate_tomorrow(0.2, 0.5, &p);
        let rec = plan_overnight_charge(&plan_inputs(&sim, &hours, &p, Some(&flux)));
        out.push(("cloudy_day_saturates", golden_render(&rec, &hours)));

        // Sunny day: nothing to schedule.
        let sunny_solar: [f64; 24] =
            std::array::from_fn(|h| if (6..=19).contains(&h) { 1.4 } else { 0.0 });
        let p_high = SimulationParams {
            start_soc_pct: 80.0,
            ..p
        };
        let (sim, hours) = simulate_tomorrow_at(80.0, sunny_solar, [0.15; 24], &p_high);
        let rec = plan_overnight_charge(&plan_inputs(&sim, &hours, &p_high, Some(&flux)));
        out.push(("sunny_day_no_charge", golden_render(&rec, &hours)));

        // Overnight dip the shortest slot can hold above a 20% minimum.
        let (sim, hours) = fixed_48h(30.0, midday_solar, morning_peak, &p);
        let rec = plan_overnight_charge(&plan_inputs_with_min(&sim, &hours, &p, Some(&flux), 20.0));
        out.push(("overnight_dip_min_20", golden_render(&rec, &hours)));

        // Minimums at, below and under the reserve (issue #360).
        for (name, min) in [
            ("runs_empty_min_10", 10.0),
            ("runs_empty_min_4", 4.0),
            ("runs_empty_min_0", 0.0),
        ] {
            let rec =
                plan_overnight_charge(&plan_inputs_with_min(&sim, &hours, &p, Some(&flux), min));
            out.push((name, golden_render(&rec, &hours)));
        }

        // One-hour window that cannot deliver enough.
        let narrow = tariff(&[("00:00", "01:00", 0.05), ("01:00", "23:59", 0.30)]);
        let (sim, hours) = fixed_72h(30.0, [0.0; 24], [0.025; 24], &p);
        let rec =
            plan_overnight_charge(&plan_inputs_with_min(&sim, &hours, &p, Some(&narrow), 45.0));
        out.push(("capped_narrow_window", golden_render(&rec, &hours)));

        // Bruce's wrapping 23:00–06:00 window on a winter day: today's
        // behaviour is the shortest slot at 100%, then Eco.
        let bp = bruce_params();
        let bruce_bt = bruce_tariff();
        let winter_solar: [f64; 24] =
            std::array::from_fn(|h| if (9..=15).contains(&h) { 0.3 } else { 0.0 });
        let evening_load: [f64; 24] =
            std::array::from_fn(|h| if (17..=21).contains(&h) { 1.2 } else { 0.5 });
        let (sim, hours) = fixed_48h(40.0, winter_solar, evening_load, &bp);
        let rec = plan_overnight_charge(&plan_inputs_with_min(
            &sim,
            &hours,
            &bp,
            Some(&bruce_bt),
            20.0,
        ));
        out.push(("bruce_wrapping_window_min_20", golden_render(&rec, &hours)));

        // Callers without hourly inputs keep the analytic estimate.
        let (sim, hours) = fixed_48h(30.0, midday_solar, morning_peak, &p);
        let rec = plan_overnight_charge(&PlanInputs {
            sim_hours: None,
            ..plan_inputs_with_min(&sim, &hours, &p, Some(&flux), 20.0)
        });
        out.push(("legacy_without_hourly_inputs", golden_render(&rec, &hours)));

        // The NoPlan gates.
        let rec = plan_overnight_charge(&plan_inputs_with_min(&sim, &hours, &p, None, 20.0));
        out.push(("no_tariff", golden_render(&rec, &hours)));
        let rec = plan_overnight_charge(&PlanInputs {
            consumption_sufficient: false,
            ..plan_inputs_with_min(&sim, &hours, &p, Some(&flux), 20.0)
        });
        out.push(("insufficient_history", golden_render(&rec, &hours)));
        let empty = SimulationOutput {
            hours: Vec::new(),
            total_import_kwh: 0.0,
            total_export_kwh: 0.0,
        };
        let rec = plan_overnight_charge(&plan_inputs_with_min(&empty, &[], &p, Some(&flux), 20.0));
        out.push(("no_projection", golden_render(&rec, &[])));
        let flat = tariff(&[("00:00", "23:59", 0.25)]);
        let rec = plan_overnight_charge(&plan_inputs_with_min(&sim, &hours, &p, Some(&flat), 20.0));
        out.push(("flat_tariff", golden_render(&rec, &hours)));

        out
    }

    /// The golden file split into `(name, rendered output)` sections.
    fn golden_expected() -> Vec<(String, String)> {
        let mut sections: Vec<(String, String)> = Vec::new();
        for line in include_str!("testdata/planner_golden.txt").lines() {
            if let Some(name) = line
                .strip_prefix("=====[")
                .and_then(|rest| rest.strip_suffix("]====="))
            {
                sections.push((name.to_string(), String::new()));
            } else if let Some((_, body)) = sections.last_mut() {
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(line);
            }
        }
        sections
    }

    #[test]
    fn default_planner_output_matches_the_golden_file() {
        let expected = golden_expected();
        let actual = golden_scenarios();
        let expected_names: Vec<&str> = expected.iter().map(|(n, _)| n.as_str()).collect();
        let actual_names: Vec<&str> = actual.iter().map(|(n, _)| *n).collect();
        assert_eq!(
            actual_names, expected_names,
            "scenario list drifted from testdata/planner_golden.txt"
        );
        for ((name, rendered), (_, golden)) in actual.iter().zip(&expected) {
            assert_eq!(
                rendered, golden,
                "default planner output changed for scenario `{name}`"
            );
        }
    }

    #[test]
    fn golden_file_covers_every_recommendation_kind() {
        // Guards the harness itself: an empty or truncated golden file
        // would otherwise pass vacuously.
        let expected = golden_expected();
        for kind in ["charge ", "no_charge ", "no_plan "] {
            assert!(
                expected.iter().any(|(_, body)| body.starts_with(kind)),
                "golden file has no `{kind}` scenario"
            );
        }
    }

    // ----------------------------------------------------------------
    // Hold-through-window strategy (issue #359)
    // ----------------------------------------------------------------

    /// Bruce's winter day from issue #359: 19 kWh, 3.6 kW, cheap
    /// 23:00–06:00, light solar, evening peak. Planned at 22:00.
    fn bruce_case() -> (SimulationOutput, Vec<SimHourInput>, SimulationParams) {
        let bp = bruce_params();
        let winter_solar: [f64; 24] =
            std::array::from_fn(|h| if (9..=15).contains(&h) { 0.3 } else { 0.0 });
        let evening_load: [f64; 24] =
            std::array::from_fn(|h| if (17..=21).contains(&h) { 1.2 } else { 0.5 });
        let (sim, hours) = fixed_48h(40.0, winter_solar, evening_load, &bp);
        (sim, hours, bp)
    }

    fn hold_plan(rec: PlanRecommendation) -> (ChargeWindow, u8, f64, f64, String, Vec<(i64, f64)>) {
        match rec {
            PlanRecommendation::ChargeAndHold {
                window,
                target_soc_pct,
                kwh,
                after_min_soc_pct,
                rationale,
                with_charge_series,
                ..
            } => (
                window,
                target_soc_pct,
                kwh,
                after_min_soc_pct,
                rationale,
                with_charge_series,
            ),
            other => panic!("expected ChargeAndHold, got {other:?}"),
        }
    }

    #[test]
    fn hold_strategy_spans_the_whole_cheap_window_with_a_target_below_full() {
        let (sim, hours, bp) = bruce_case();
        let bt = bruce_tariff();
        let inputs = plan_inputs_with_min(&sim, &hours, &bp, Some(&bt), 20.0);
        let (window, target, kwh, after, rationale, _) =
            hold_plan(plan_hold_through_window(&inputs));
        assert_eq!((window.start_min, window.end_min), (23 * 60, 6 * 60));
        assert!(!window.tomorrow);
        assert!((20..100).contains(&target), "target {target}");
        assert!(after >= 19.95, "after {after}");
        assert!(kwh > 0.0 && kwh <= 3.6 * 7.0, "kwh {kwh}");
        assert!(rationale.contains("hold"), "rationale: {rationale}");
        assert!(
            rationale.contains(&format!("{target}%")),
            "rationale: {rationale}"
        );
    }

    #[test]
    fn hold_rationale_cost_agrees_with_the_plan_card() {
        // The Planner card prices the charge as kWh × rate; the rationale
        // must quote the same figure and list the house's share apart.
        let (sim, hours, bp) = bruce_case();
        let bt = bruce_tariff();
        let inputs = plan_inputs_with_min(&sim, &hours, &bp, Some(&bt), 20.0);
        let (window, _, kwh, _, rationale, _) = hold_plan(plan_hold_through_window(&inputs));
        let charge_cost = format!("£{:.2} to charge", kwh * window.rate);
        assert!(
            rationale.contains(&charge_cost),
            "{charge_cost:?} missing: {rationale}"
        );
        assert!(rationale.contains("for the house's use"), "{rationale}");
    }

    #[test]
    fn hold_target_is_the_lowest_that_holds_the_minimum() {
        let (sim, hours, bp) = bruce_case();
        let bt = bruce_tariff();
        let inputs = plan_inputs_with_min(&sim, &hours, &bp, Some(&bt), 20.0);
        let (window, target, ..) = hold_plan(plan_hold_through_window(&inputs));
        let at = |t: u8| {
            hold::simulate_hold(&hours, &bp, &window, inputs.now_ts, t)
                .expect("simulates")
                .holds(&hours, &bp, 20.0)
        };
        assert!(at(target), "target {target} must hold the minimum");
        assert!(!at(target - 1), "target {} would also hold", target - 1);
    }

    #[test]
    fn hold_keeps_the_battery_flat_until_the_window_ends() {
        // After reaching the target the grid covers the house: no drain
        // through 06:00, unlike today's slot which ends at 03:34 and
        // lets Eco run the battery down.
        let (sim, hours, bp) = bruce_case();
        let bt = bruce_tariff();
        let inputs = plan_inputs_with_min(&sim, &hours, &bp, Some(&bt), 20.0);
        let (_, target, _, _, _, series) = hold_plan(plan_hold_through_window(&inputs));
        let target = f64::from(target);
        // Hour buckets 23:00 (index 23) to 05:00 (index 29, ends 06:00).
        let window_socs: Vec<f64> = series[23..=29].iter().map(|(_, soc)| *soc).collect();
        let reached = window_socs
            .iter()
            .position(|soc| *soc >= target - 0.01)
            .expect("reaches the target inside the window");
        for soc in &window_socs[reached..] {
            assert!(
                (soc - target).abs() < 0.01,
                "held at {target}%, got {window_socs:?}"
            );
        }
    }

    #[test]
    fn hold_never_targets_below_the_battery_at_the_window_start() {
        // 60% at 22:00 and a light next day: holding the battery through
        // the window is enough, but a target below where it starts would
        // ask the inverter to discharge to it, which isn't confirmed
        // behaviour. The target starts at the battery's level instead.
        let p = bruce_params();
        let first = hour_ts(22, 0);
        let hours: Vec<SimHourInput> = (0..48)
            .map(|i| {
                let ts = first + i * 3600;
                let h = (22 + i) % 24;
                SimHourInput {
                    timestamp: ts,
                    solar_kwh: if (9..=15).contains(&h) { 0.3 } else { 0.0 },
                    consumption_kwh: if (6..17).contains(&h) { 0.4 } else { 0.5 },
                    ..Default::default()
                }
            })
            .collect();
        let p = SimulationParams {
            start_soc_pct: 60.0,
            ..p
        };
        let sim = simulate_battery(&hours, &p);
        let bt = bruce_tariff();
        let inputs = plan_inputs_with_min(&sim, &hours, &p, Some(&bt), 20.0);
        assert!(
            matches!(
                plan_overnight_charge(&inputs),
                PlanRecommendation::Charge { .. }
            ),
            "fixture must need a charge under the default planner"
        );
        let (_, target, kwh, ..) = hold_plan(plan_hold_through_window(&inputs));
        let at_start = sim.hours[0].soc_pct;
        assert!(
            f64::from(target) >= at_start,
            "target {target} is below the {at_start:.1}% the window starts at"
        );
        assert_eq!(f64::from(target), at_start.ceil());
        assert!(kwh < 0.5, "only tops up to its own level, got {kwh}");
    }

    #[test]
    fn hold_reports_honestly_when_even_full_cannot_hold() {
        let p = params();
        let (sim, hours) = simulate_tomorrow(0.2, 0.5, &p);
        let flux = flux_tariff();
        let (window, target, _, after, rationale, _) = hold_plan(plan_hold_through_window(
            &plan_inputs(&sim, &hours, &p, Some(&flux)),
        ));
        assert_eq!((window.start_min, window.end_min), (2 * 60, 5 * 60));
        assert_eq!(target, 100);
        assert!(after < 60.0, "after {after}");
        assert!(rationale.contains("still below"), "rationale: {rationale}");
    }

    #[test]
    fn hold_at_a_reserve_minimum_keeps_the_battery_off_the_reserve() {
        let p = params();
        let (sim, hours) = drains_to_the_reserve();
        let flux = flux_tariff();
        let (_, target, _, after, rationale, _) = hold_plan(plan_hold_through_window(
            &plan_inputs_with_min(&sim, &hours, &p, Some(&flux), 10.0),
        ));
        assert!(target < 100, "target {target}");
        assert!(after > 10.0, "after {after}");
        assert!(rationale.contains("reserve"), "rationale: {rationale}");
    }

    #[test]
    fn hold_passes_no_charge_and_no_plan_through_unchanged() {
        let p = params();
        let flux = flux_tariff();
        let sunny: [f64; 24] =
            std::array::from_fn(|h| if (6..=19).contains(&h) { 1.4 } else { 0.0 });
        let p_high = SimulationParams {
            start_soc_pct: 80.0,
            ..p
        };
        let (sim, hours) = simulate_tomorrow_at(80.0, sunny, [0.15; 24], &p_high);
        for inputs in [
            plan_inputs(&sim, &hours, &p_high, Some(&flux)),
            plan_inputs(&sim, &hours, &p_high, None),
        ] {
            assert_eq!(
                plan_hold_through_window(&inputs),
                plan_overnight_charge(&inputs)
            );
        }
    }

    #[test]
    fn hold_without_hourly_inputs_keeps_the_default_plan() {
        // No hourly inputs means no way to simulate a hold, so the
        // analytic default plan stands rather than a guessed target.
        let (sim, hours, bp) = bruce_case();
        let bt = bruce_tariff();
        let inputs = PlanInputs {
            sim_hours: None,
            ..plan_inputs_with_min(&sim, &hours, &bp, Some(&bt), 20.0)
        };
        assert_eq!(
            plan_hold_through_window(&inputs),
            plan_overnight_charge(&inputs)
        );
    }

    #[test]
    fn min_soc_strategy_is_exactly_the_original_planner() {
        let p = params();
        let flux = flux_tariff();
        let (cloudy, cloudy_hours) = simulate_tomorrow(0.2, 0.5, &p);
        let (empty, empty_hours) = drains_to_the_reserve();
        let (bruce, bruce_hours, bp) = bruce_case();
        let bt = bruce_tariff();
        for inputs in [
            plan_inputs(&cloudy, &cloudy_hours, &p, Some(&flux)),
            plan_inputs_with_min(&empty, &empty_hours, &p, Some(&flux), 10.0),
            plan_inputs_with_min(&bruce, &bruce_hours, &bp, Some(&bt), 20.0),
        ] {
            assert_eq!(
                plan_charge(&inputs, PlanStrategy::MinSoc, &CostInputs::default()),
                plan_overnight_charge(&inputs)
            );
            assert_eq!(
                plan_charge(&inputs, PlanStrategy::HoldWindow, &CostInputs::default()),
                plan_hold_through_window(&inputs)
            );
        }
    }

    /// A midday cheap window: hour 0 (11:00) is idle, hour 1 (12:00) is the
    /// window, with `solar` against a 1 kWh load.
    fn midday_window_case(solar: f64) -> (Vec<SimHourInput>, SimulationParams, ChargeWindow, i64) {
        let hours = vec![
            SimHourInput {
                timestamp: hour_ts(11, 0),
                solar_kwh: 0.5,
                consumption_kwh: 0.5,
                ..Default::default()
            },
            SimHourInput {
                timestamp: hour_ts(12, 0),
                solar_kwh: solar,
                consumption_kwh: 1.0,
                ..Default::default()
            },
        ];
        let p = SimulationParams {
            capacity_kwh: 10.0,
            start_soc_pct: 55.0,
            reserve_soc_pct: 4.0,
            max_charge_kw: 3.0,
            max_discharge_kw: 3.0,
            charge_efficiency: 0.9,
            discharge_efficiency: 0.95,
        };
        let window = ChargeWindow {
            start_min: 12 * 60,
            end_min: 13 * 60,
            tomorrow: false,
            rate: 0.1,
        };
        let now = hour_ts(11, 0) - 60;
        (hours, p, window, now)
    }

    #[test]
    fn hold_grid_charge_leaves_room_for_solar_in_the_window() {
        // 0.3 kWh of surplus covers part of the 55%→60% top-up, so the grid
        // supplies only the rest and the battery stops at the target.
        let (hours, p, window, now) = midday_window_case(1.3);
        let outcome = hold::simulate_hold(&hours, &p, &window, now, 60).expect("simulates");
        let room_ac = 5.0 / 100.0 * 10.0 / 0.9;
        assert!(
            (outcome.series[1].soc_pct - 60.0).abs() < 0.01,
            "ends at {}",
            outcome.series[1].soc_pct
        );
        assert!(
            (outcome.charge_kwh - (room_ac - 0.3)).abs() < 1e-6,
            "grid charge {}",
            outcome.charge_kwh
        );
        assert!((outcome.grid_kwh - outcome.charge_kwh).abs() < 1e-9);
    }

    #[test]
    fn hold_draws_nothing_from_the_grid_when_solar_fills_the_room() {
        let (hours, p, window, now) = midday_window_case(2.0);
        let outcome = hold::simulate_hold(&hours, &p, &window, now, 60).expect("simulates");
        assert_eq!(outcome.charge_kwh, 0.0);
        assert_eq!(outcome.grid_kwh, 0.0);
    }

    #[test]
    fn hold_charging_window_covers_only_the_charging_time() {
        let window = ChargeWindow {
            start_min: 23 * 60,
            end_min: 6 * 60,
            tomorrow: false,
            rate: 0.07,
        };
        let charging = hold_charging_window(&window, 14.99, 3.6).expect("charges");
        // 14.99 kWh at 3.6 kW is 249.8 minutes, rounded up.
        assert_eq!(
            (charging.start_min, charging.end_min),
            (23 * 60, 3 * 60 + 10)
        );
        assert_eq!(charging.rate, 0.07);
        // Never longer than the window itself.
        let capped = hold_charging_window(&window, 100.0, 3.6).expect("charges");
        assert_eq!((capped.start_min, capped.end_min), (23 * 60, 6 * 60));
        // A pure hold charges nothing.
        assert!(hold_charging_window(&window, 0.0, 3.6).is_none());
    }

    #[test]
    fn export_advice_never_overlaps_any_part_of_a_hold_slot() {
        // Planning at 01:00 inside a 23:00–06:00 hold that finished
        // charging at 03:10: the 04:00–05:00 export peak falls in the held
        // stretch, while slot 1 is still active, so it must be refused.
        let p = SimulationParams {
            start_soc_pct: 80.0,
            ..params()
        };
        let mut hours = idle_day_hours(0);
        hours.extend(idle_day_hours(1));
        let now = pinned_now_ts(&hours, 0, 60);
        let export = tariff(&[
            ("00:00", "04:00", 0.05),
            ("04:00", "05:00", 0.40),
            ("05:00", "23:59", 0.05),
        ]);
        let hold_window = ChargeWindow {
            start_min: 23 * 60,
            end_min: 6 * 60,
            tomorrow: false,
            rate: 0.07,
        };
        let charging = ChargeWindow {
            end_min: 3 * 60 + 10,
            ..hold_window.clone()
        };
        let advice = plan_export_window(&ExportPlanInputs {
            hold_window: Some(&hold_window),
            ..export_inputs(&hours, &p, &export, &bruce_tariff(), Some(&charging), now)
        });
        match advice {
            ExportAdvice::NoExport { reason } => {
                assert!(reason.contains("overlaps the planned charge"), "{reason}")
            }
            other => panic!("expected an overlap refusal, got {other:?}"),
        }
    }

    #[test]
    fn hold_reads_the_battery_level_when_a_mid_hour_window_opens() {
        // Same light day as above, but the cheap window opens at 23:30:
        // the battery drains for half an hour after 23:00 first, so the
        // target starts from the 23:30 level, not the 23:00 one.
        let p = SimulationParams {
            start_soc_pct: 60.0,
            ..bruce_params()
        };
        let first = hour_ts(22, 0);
        let hours: Vec<SimHourInput> = (0..48)
            .map(|i| {
                let h = (22 + i) % 24;
                SimHourInput {
                    timestamp: first + i * 3600,
                    solar_kwh: if (9..=15).contains(&h) { 0.3 } else { 0.0 },
                    consumption_kwh: if (6..17).contains(&h) { 0.4 } else { 0.5 },
                    ..Default::default()
                }
            })
            .collect();
        let sim = simulate_battery(&hours, &p);
        let half_hour_tariff = tariff(&[
            ("00:00", "06:00", 0.07),
            ("06:00", "23:30", 0.27),
            ("23:30", "23:59", 0.07),
        ]);
        let inputs = plan_inputs_with_min(&sim, &hours, &p, Some(&half_hour_tariff), 20.0);
        let (window, target, ..) = hold_plan(plan_hold_through_window(&inputs));
        assert_eq!(window.start_min, 23 * 60 + 30);
        let at_2330 = sim.hours[0].soc_pct - 0.25 / 0.95 / 19.0 * 100.0;
        assert_eq!(
            f64::from(target),
            at_2330.ceil(),
            "23:30 level {at_2330:.2}"
        );
    }

    // ----------------------------------------------------------------
    // Cheapest-overall strategy (issue #359)
    // ----------------------------------------------------------------

    struct CheapestPlan {
        window: ChargeWindow,
        target: u8,
        strategy: PlanStrategy,
        kwh: f64,
        rationale: String,
    }

    fn cheapest_plan(rec: PlanRecommendation) -> CheapestPlan {
        match rec {
            PlanRecommendation::ChargeAndHold {
                window,
                target_soc_pct,
                strategy,
                kwh,
                rationale,
                ..
            } => CheapestPlan {
                window,
                target: target_soc_pct,
                strategy,
                kwh,
                rationale,
            },
            other => panic!("expected ChargeAndHold, got {other:?}"),
        }
    }

    /// A winter day with real but uncertain sun: 0.8 kWh/h from 09:00 to
    /// 15:00 against a house that draws 1.2 kWh/h through the evening. The
    /// second return value is the same day if the sun doesn't show up.
    fn uncertain_winter_case() -> (
        SimulationOutput,
        Vec<SimHourInput>,
        Vec<SimHourInput>,
        SimulationParams,
    ) {
        let bp = bruce_params();
        let solar: [f64; 24] =
            std::array::from_fn(|h| if (9..=15).contains(&h) { 0.8 } else { 0.0 });
        let load: [f64; 24] =
            std::array::from_fn(|h| if (17..=21).contains(&h) { 1.2 } else { 0.5 });
        let (sim, hours) = fixed_48h(40.0, solar, load, &bp);
        let no_sun: Vec<SimHourInput> = hours
            .iter()
            .map(|h| SimHourInput {
                solar_kwh: 0.0,
                ..*h
            })
            .collect();
        (sim, hours, no_sun, bp)
    }

    /// Grid import over the day after Bruce's 23:00–06:00 window, kWh.
    fn import_after_window(
        hours: &[SimHourInput],
        p: &SimulationParams,
        now: i64,
        target: u8,
    ) -> f64 {
        let window = ChargeWindow {
            start_min: 23 * 60,
            end_min: 6 * 60,
            tomorrow: false,
            rate: 0.07,
        };
        let outcome = hold::simulate_hold(hours, p, &window, now, target).expect("simulates");
        // Index 30 is 06:00 on the second day, 46 the hour before the next
        // window opens.
        outcome.series[30..47].iter().map(|h| h.import_kwh).sum()
    }

    fn with_low_sun<'a>(low: &'a [SimHourInput]) -> CostInputs<'a> {
        CostInputs {
            low_solar_hours: Some(low),
            ..Default::default()
        }
    }

    #[test]
    fn cheapest_charges_further_than_the_minimum_when_the_sun_may_underdeliver() {
        let (sim, hours, no_sun, bp) = uncertain_winter_case();
        let bt = bruce_tariff();
        let inputs = plan_inputs_with_min(&sim, &hours, &bp, Some(&bt), 20.0);
        let (_, hold_target, ..) = hold_plan(plan_hold_through_window(&inputs));
        let cheapest = cheapest_plan(plan_cheapest_overall(&inputs, &with_low_sun(&no_sun)));
        assert_eq!(cheapest.strategy, PlanStrategy::Cheapest);
        assert_eq!(
            (cheapest.window.start_min, cheapest.window.end_min),
            (23 * 60, 6 * 60)
        );
        assert!(
            cheapest.target > hold_target,
            "cheapest {} vs minimum-holding {hold_target}",
            cheapest.target
        );
        // The extra charge replaces peak-rate import if the sun is missing.
        let at_hold = import_after_window(&no_sun, &bp, inputs.now_ts, hold_target);
        let at_cheapest = import_after_window(&no_sun, &bp, inputs.now_ts, cheapest.target);
        assert!(at_hold > 1.0, "the minimum-holding plan imports {at_hold}");
        assert!(at_cheapest < at_hold - 1.0, "{at_cheapest} vs {at_hold}");
    }

    #[test]
    fn cheapest_stops_once_charging_further_costs_more_than_it_saves() {
        let (sim, hours, no_sun, bp) = uncertain_winter_case();
        let bt = bruce_tariff();
        let inputs = plan_inputs_with_min(&sim, &hours, &bp, Some(&bt), 20.0);
        let cheapest = cheapest_plan(plan_cheapest_overall(&inputs, &with_low_sun(&no_sun)));
        assert!(cheapest.target < 100, "target {}", cheapest.target);
    }

    #[test]
    fn cheapest_matches_the_minimum_without_a_low_solar_estimate() {
        // With one forecast and a minimum above the reserve, the minimum
        // plan already avoids every unit of peak import: nothing to save.
        let (sim, hours, _, bp) = uncertain_winter_case();
        let bt = bruce_tariff();
        let inputs = plan_inputs_with_min(&sim, &hours, &bp, Some(&bt), 20.0);
        let (_, hold_target, ..) = hold_plan(plan_hold_through_window(&inputs));
        let cheapest = cheapest_plan(plan_cheapest_overall(&inputs, &CostInputs::default()));
        assert_eq!(cheapest.target, hold_target);
    }

    #[test]
    fn cheapest_never_targets_below_what_the_minimum_needs() {
        let (sim, hours, no_sun, bp) = uncertain_winter_case();
        let bt = bruce_tariff();
        for min in [0.0, 10.0, 20.0, 50.0] {
            let inputs = plan_inputs_with_min(&sim, &hours, &bp, Some(&bt), min);
            let hold_target = match plan_hold_through_window(&inputs) {
                PlanRecommendation::ChargeAndHold { target_soc_pct, .. } => target_soc_pct,
                _ => continue,
            };
            if let PlanRecommendation::ChargeAndHold { target_soc_pct, .. } =
                plan_cheapest_overall(&inputs, &with_low_sun(&no_sun))
            {
                assert!(target_soc_pct >= hold_target, "min {min}");
            }
        }
    }

    #[test]
    fn cheapest_does_not_charge_further_when_the_cheap_rate_loses_to_the_day_rate() {
        // 26p at the wall is about 30p stored and returned, dearer than
        // the 27p it would replace: only the minimum is worth charging for.
        let (sim, hours, no_sun, bp) = uncertain_winter_case();
        let dear_night = tariff(&[
            ("00:00", "06:00", 0.26),
            ("06:00", "23:00", 0.27),
            ("23:00", "23:59", 0.26),
        ]);
        let inputs = plan_inputs_with_min(&sim, &hours, &bp, Some(&dear_night), 20.0);
        let (_, hold_target, ..) = hold_plan(plan_hold_through_window(&inputs));
        let cheapest = cheapest_plan(plan_cheapest_overall(&inputs, &with_low_sun(&no_sun)));
        assert_eq!(cheapest.target, hold_target);
    }

    #[test]
    fn cheapest_needs_no_charge_when_solar_covers_the_day_even_on_the_low_estimate() {
        let p = params();
        let flux = flux_tariff();
        let sunny: [f64; 24] =
            std::array::from_fn(|h| if (6..=19).contains(&h) { 1.4 } else { 0.0 });
        let p_high = SimulationParams {
            start_soc_pct: 80.0,
            ..p
        };
        let (sim, hours) = simulate_tomorrow_at(80.0, sunny, [0.15; 24], &p_high);
        // Low estimate: the sun at 60%, still plenty.
        let low: Vec<SimHourInput> = hours
            .iter()
            .map(|h| SimHourInput {
                solar_kwh: h.solar_kwh * 0.6,
                ..*h
            })
            .collect();
        let inputs = plan_inputs(&sim, &hours, &p_high, Some(&flux));
        assert!(matches!(
            plan_cheapest_overall(&inputs, &with_low_sun(&low)),
            PlanRecommendation::NoChargeNeeded { .. }
        ));
    }

    #[test]
    fn cheapest_never_charges_from_the_grid_at_a_zero_minimum() {
        // 0% is the "solar only" setting, in every strategy.
        let (sim, hours, no_sun, bp) = uncertain_winter_case();
        let bt = bruce_tariff();
        let inputs = plan_inputs_with_min(&sim, &hours, &bp, Some(&bt), 0.0);
        assert!(matches!(
            plan_cheapest_overall(&inputs, &with_low_sun(&no_sun)),
            PlanRecommendation::NoChargeNeeded { .. }
        ));
    }

    #[test]
    fn cheapest_passes_the_no_plan_gates_through() {
        let (sim, hours, no_sun, bp) = uncertain_winter_case();
        let bt = bruce_tariff();
        for inputs in [
            plan_inputs_with_min(&sim, &hours, &bp, None, 20.0),
            PlanInputs {
                consumption_sufficient: false,
                ..plan_inputs_with_min(&sim, &hours, &bp, Some(&bt), 20.0)
            },
        ] {
            let plan = plan_cheapest_overall(&inputs, &with_low_sun(&no_sun));
            assert!(
                matches!(plan, PlanRecommendation::NoPlan { .. }),
                "{plan:?}"
            );
            assert_eq!(plan, plan_overnight_charge(&inputs));
        }
    }

    #[test]
    fn cheapest_reports_honestly_when_even_full_cannot_hold_the_minimum() {
        let p = params();
        let (sim, hours) = simulate_tomorrow(0.2, 0.5, &p);
        let flux = flux_tariff();
        let cheapest = cheapest_plan(plan_cheapest_overall(
            &plan_inputs(&sim, &hours, &p, Some(&flux)),
            &CostInputs::default(),
        ));
        assert_eq!(cheapest.strategy, PlanStrategy::Cheapest);
        assert_eq!(cheapest.target, 100);
        assert!(
            cheapest.rationale.contains("still below"),
            "{}",
            cheapest.rationale
        );
    }

    #[test]
    fn cheapest_explains_what_it_saves() {
        let (sim, hours, no_sun, bp) = uncertain_winter_case();
        let bt = bruce_tariff();
        let inputs = plan_inputs_with_min(&sim, &hours, &bp, Some(&bt), 20.0);
        let cheapest = cheapest_plan(plan_cheapest_overall(&inputs, &with_low_sun(&no_sun)));
        let r = &cheapest.rationale;
        assert!(r.contains("cheapest"), "{r}");
        assert!(r.contains(&format!("{}%", cheapest.target)), "{r}");
        assert!(r.contains("less than"), "{r}");
        assert!(r.contains("low solar"), "{r}");
        assert!(r.contains('£'), "{r}");
        assert!(cheapest.kwh > 0.0);
    }

    #[test]
    fn exports_are_priced_when_choosing_how_far_to_charge() {
        // A sunny day on a small battery. If exports earn nothing, every
        // kWh charged at night is a kWh of the day's solar with nowhere to
        // go, so the plan leaves room for the sun. Paid well for exports,
        // filling the battery cheaply and selling the sun beats storing it.
        let p = SimulationParams {
            start_soc_pct: 30.0,
            ..bruce_params()
        };
        let solar: [f64; 24] =
            std::array::from_fn(|h| if (9..=15).contains(&h) { 3.0 } else { 0.0 });
        // Starts at the planning moment (22:00), so only the hours ahead
        // differ between the two forecasts.
        let (sim, hours) = build_48h_series(30.0, solar, [0.4; 24], &p);
        let no_sun: Vec<SimHourInput> = hours
            .iter()
            .map(|h| SimHourInput {
                solar_kwh: 0.0,
                ..*h
            })
            .collect();
        let bt = bruce_tariff();
        let inputs = plan_inputs_with_min(&sim, &hours, &p, Some(&bt), 20.0);
        let unpaid = cheapest_plan(plan_cheapest_overall(&inputs, &with_low_sun(&no_sun)));
        let generous = tariff(&[("00:00", "23:59", 0.60)]);
        let paid = cheapest_plan(plan_cheapest_overall(
            &inputs,
            &CostInputs {
                export_tariff: Some(&generous),
                low_solar_hours: Some(&no_sun),
                ..Default::default()
            },
        ));
        assert!(
            unpaid.target < 60,
            "room left for the sun: {}",
            unpaid.target
        );
        assert!(
            paid.target > unpaid.target + 20,
            "paid {} vs unpaid {}",
            paid.target,
            unpaid.target
        );
    }

    #[test]
    fn a_low_solar_estimate_of_the_wrong_length_is_ignored() {
        let (sim, hours, no_sun, bp) = uncertain_winter_case();
        let bt = bruce_tariff();
        let inputs = plan_inputs_with_min(&sim, &hours, &bp, Some(&bt), 20.0);
        let truncated = &no_sun[..no_sun.len() - 1];
        assert_eq!(
            plan_cheapest_overall(&inputs, &with_low_sun(truncated)),
            plan_cheapest_overall(&inputs, &CostInputs::default())
        );
    }

    #[test]
    fn plan_charge_dispatches_the_cheapest_strategy() {
        let (sim, hours, no_sun, bp) = uncertain_winter_case();
        let bt = bruce_tariff();
        let inputs = plan_inputs_with_min(&sim, &hours, &bp, Some(&bt), 20.0);
        let extras = with_low_sun(&no_sun);
        assert_eq!(
            plan_charge(&inputs, PlanStrategy::Cheapest, &extras),
            plan_cheapest_overall(&inputs, &extras)
        );
    }

    #[test]
    fn cheapest_prices_a_window_that_starts_on_the_half_hour_at_its_own_rate() {
        // Octopus Go style: 00:30–05:30. The hour before the window opens
        // must not be billed halfway to the day rate for charging that
        // only happens in its second half.
        let (sim, hours, no_sun, bp) = uncertain_winter_case();
        let go = tariff(&[
            ("00:00", "00:30", 0.28),
            ("00:30", "05:30", 0.07),
            ("05:30", "23:59", 0.28),
        ]);
        let inputs = plan_inputs_with_min(&sim, &hours, &bp, Some(&go), 20.0);
        let (_, hold_target, ..) = hold_plan(plan_hold_through_window(&inputs));
        let cheapest = cheapest_plan(plan_cheapest_overall(&inputs, &with_low_sun(&no_sun)));
        assert_eq!(
            (cheapest.window.start_min, cheapest.window.end_min),
            (30, 5 * 60 + 30)
        );
        assert!(
            cheapest.target > hold_target,
            "cheapest {} vs minimum-holding {hold_target}",
            cheapest.target
        );
    }

    #[test]
    fn cheapest_holds_a_battery_that_would_otherwise_drain_in_the_window() {
        // Already at 80% with a heavy night and only modest sun ahead:
        // nothing to charge, but sitting out the window on grid power at
        // the cheap rate keeps stored energy that Eco would burn and later
        // pay round trip losses to refill. That is a plan, not "no charge
        // needed". (With a bright day the battery would refill either way
        // and the hold would be worth nothing.)
        let p = SimulationParams {
            start_soc_pct: 80.0,
            ..bruce_params()
        };
        let solar: [f64; 24] =
            std::array::from_fn(|h| if (9..=15).contains(&h) { 1.0 } else { 0.0 });
        let load: [f64; 24] = std::array::from_fn(|h| if (6..23).contains(&h) { 0.3 } else { 1.2 });
        let (sim, hours) = build_48h_series(80.0, solar, load, &p);
        let bt = bruce_tariff();
        let inputs = plan_inputs_with_min(&sim, &hours, &p, Some(&bt), 20.0);
        let cheapest = cheapest_plan(plan_cheapest_overall(&inputs, &CostInputs::default()));
        // At most the fraction of a point that rounds the level up.
        assert!(cheapest.kwh < 0.3, "charges nothing, got {}", cheapest.kwh);
        assert!(
            cheapest.rationale.starts_with("Battery is at"),
            "{}",
            cheapest.rationale
        );
        assert!(
            cheapest.rationale.contains("Holding the battery at"),
            "{}",
            cheapest.rationale
        );
        assert!(
            cheapest.target >= 75,
            "holds the level, got {}",
            cheapest.target
        );
    }

    #[test]
    fn cheapest_rationale_does_not_quote_a_clamped_or_blended_net_cost() {
        let (sim, hours, no_sun, bp) = uncertain_winter_case();
        let bt = bruce_tariff();
        let inputs = plan_inputs_with_min(&sim, &hours, &bp, Some(&bt), 20.0);
        let r = cheapest_plan(plan_cheapest_overall(&inputs, &with_low_sun(&no_sun))).rationale;
        assert!(!r.contains("net cost"), "{r}");
        assert!(r.contains("on average"), "{r}");
    }

    #[test]
    fn grid_draw_inside_a_half_hour_window_is_priced_at_the_window_rate() {
        // Octopus Go style 00:30–05:30 at 7p, 28p outside it. Charge to
        // full: the cycle's cost is the window's grid draw at 7p, plus any
        // import outside it at 28p, less the value of what's left, with
        // none of the 00:00 hour billed at a rate halfway between.
        let (sim, hours, _, bp) = uncertain_winter_case();
        let go = tariff(&[
            ("00:00", "00:30", 0.28),
            ("00:30", "05:30", 0.07),
            ("05:30", "23:59", 0.28),
        ]);
        let inputs = plan_inputs_with_min(&sim, &hours, &bp, Some(&go), 20.0);
        let ctx = hold::prepare_hold(&inputs).expect("a window to plan");
        let full = ctx.simulate(&bp, 100).expect("simulates");
        let end = ctx.next_occurrence_start.unwrap_or(full.series.len());
        let day_import: f64 = full.series[ctx.first_index..end]
            .iter()
            .map(|h| h.import_kwh)
            .sum::<f64>()
            - full.grid_kwh;
        // The battery runs flat in the half hour before the window opens,
        // which is real day-rate import and must stay at the day rate.
        assert!(day_import > 0.0, "the fixture needs some day-rate import");
        let cost = cost::cycle_cost(&ctx, &full, &bp, &go, None, None);
        let left_over = (full.series[end - 1].soc_pct - bp.reserve_soc_pct) / 100.0
            * bp.capacity_kwh
            * bp.discharge_efficiency;
        let expected = full.grid_kwh * 0.07 + day_import * 0.28
            - left_over * 0.07 / (bp.charge_efficiency * bp.discharge_efficiency);
        assert!(
            (cost - expected).abs() < 1e-6,
            "cost {cost} vs expected {expected}"
        );
    }

    #[test]
    fn import_in_a_smart_charge_s_half_hours_is_priced_off_peak() {
        // Issue #434: Intelligent Octopus Go bills a smart charge's
        // half-hours at the off-peak rate, daytime ones included. With a
        // smart charge over the whole cycle, every unit is billed at 7p.
        let (sim, hours, _, bp) = uncertain_winter_case();
        let go = tariff(&[
            ("00:00", "00:30", 0.28),
            ("00:30", "05:30", 0.07),
            ("05:30", "23:59", 0.28),
        ]);
        let inputs = plan_inputs_with_min(&sim, &hours, &bp, Some(&go), 20.0);
        let ctx = hold::prepare_hold(&inputs).expect("a window to plan");
        let full = ctx.simulate(&bp, 100).expect("simulates");
        let end = ctx.next_occurrence_start.unwrap_or(full.series.len());
        let import: f64 = full.series[ctx.first_index..end]
            .iter()
            .map(|h| h.import_kwh)
            .sum();
        assert!(
            import > full.grid_kwh,
            "the fixture needs some day-rate import"
        );
        let smart = crate::history::OffPeakHalfHours::from_spans([(
            full.series[ctx.first_index].timestamp,
            full.series[end - 1].timestamp + 3600,
        )]);
        let cost = cost::cycle_cost(&ctx, &full, &bp, &go, None, Some(&smart));
        let left_over = (full.series[end - 1].soc_pct - bp.reserve_soc_pct) / 100.0
            * bp.capacity_kwh
            * bp.discharge_efficiency;
        let expected =
            import * 0.07 - left_over * 0.07 / (bp.charge_efficiency * bp.discharge_efficiency);
        assert!(
            (cost - expected).abs() < 1e-6,
            "cost {cost} vs expected {expected}"
        );
        // No smart charge: the day import is back at the day rate.
        let unsmart = cost::cycle_cost(&ctx, &full, &bp, &go, None, None);
        assert!(unsmart > cost + 0.01, "{unsmart} vs {cost}");
    }

    // ---- planned car charging (issue #406) ----

    /// Hour 0 of the fixture day inside a 00:00–01:00 window, hour 1 after
    /// it; house load 0.5 kWh an hour plus `ev` of car charging.
    fn car_case(ev: f64) -> (Vec<SimHourInput>, ChargeWindow, i64) {
        let hours = (0..2)
            .map(|h| SimHourInput {
                timestamp: hour_ts(h, 1),
                solar_kwh: 0.0,
                consumption_kwh: 0.5,
                ev_kwh: ev,
                ..Default::default()
            })
            .collect();
        let window = ChargeWindow {
            start_min: 0,
            end_min: 60,
            tomorrow: true,
            rate: 0.07,
        };
        (hours, window, hour_ts(0, 1) - 60)
    }

    #[test]
    fn a_max_rate_charge_covers_the_car_from_the_grid_and_eco_does_not() {
        let p = params();
        let (without, window, now) = car_case(0.0);
        let (with, _, _) = car_case(2.0);
        let base = simulate_with_max_rate(&without, &p, &window, now);
        let car = simulate_with_max_rate(&with, &p, &window, now);
        assert!(
            (car.series[0].soc_pct - base.series[0].soc_pct).abs() < 1e-9,
            "inside the window: {} vs {}",
            car.series[0].soc_pct,
            base.series[0].soc_pct
        );
        assert!(
            car.series[1].soc_pct < base.series[1].soc_pct - 1.0,
            "after the window the battery covers the car: {} vs {}",
            car.series[1].soc_pct,
            base.series[1].soc_pct
        );
    }

    #[test]
    fn a_sized_charge_covers_the_car_from_the_grid_and_eco_does_not() {
        let p = params();
        let (without, _, _) = car_case(0.0);
        let (with, _, _) = car_case(2.0);
        let base = simulate_with_charge(&without, &p, &[0], 2.0);
        let car = simulate_with_charge(&with, &p, &[0], 2.0);
        assert!((car.series[0].soc_pct - base.series[0].soc_pct).abs() < 1e-9);
        assert!(car.series[1].soc_pct < base.series[1].soc_pct - 1.0);
    }

    #[test]
    fn a_hold_window_covers_the_car_from_the_grid() {
        let (mut hours, p, window, now) = midday_window_case(0.0);
        let base = hold::simulate_hold(&hours, &p, &window, now, 60).expect("simulates");
        hours[1].ev_kwh = 2.0;
        let car = hold::simulate_hold(&hours, &p, &window, now, 60).expect("simulates");
        assert!((car.series[1].soc_pct - base.series[1].soc_pct).abs() < 1e-9);
        assert!(
            (car.grid_kwh - base.grid_kwh - 2.0).abs() < 1e-9,
            "the grid supplies the car: {} vs {}",
            car.grid_kwh,
            base.grid_kwh
        );
    }

    #[test]
    fn a_charge_window_keeps_charging_through_a_held_hour() {
        // The hold pauses discharge, not a grid charge.
        let p = params();
        let (plain, window, now) = car_case(0.0);
        let mut held = plain.clone();
        held[0].held_fraction = 1.0;
        let base = simulate_with_max_rate(&plain, &p, &window, now);
        let got = simulate_with_max_rate(&held, &p, &window, now);
        assert!((got.series[0].soc_pct - base.series[0].soc_pct).abs() < 1e-9);
    }

    #[test]
    fn planned_export_leaves_room_for_the_car_and_stops_while_held() {
        let p = SimulationParams {
            start_soc_pct: 90.0,
            ..params()
        };
        let (mut hours, window, _) = car_case(0.0);
        hours.truncate(1);
        let base = simulate_planner_hours(&hours, &p, None, None, Some(&[0]), Some(&window), 2.5)
            .expect("simulates");
        assert!((base.export_kwh - 2.0).abs() < 1e-9, "{}", base.export_kwh);

        hours[0].ev_kwh = 1.5;
        let car = simulate_planner_hours(&hours, &p, None, None, Some(&[0]), Some(&window), 2.5)
            .expect("simulates");
        assert!(
            (car.export_kwh - 0.5).abs() < 1e-9,
            "the car takes 1.5 of the 2.5 kW: {}",
            car.export_kwh
        );

        hours[0].held_fraction = 1.0;
        let held = simulate_planner_hours(&hours, &p, None, None, Some(&[0]), Some(&window), 2.5)
            .expect("simulates");
        assert_eq!(held.export_kwh, 0.0);
        assert!((held.series[0].soc_pct - 90.0).abs() < 1e-9);
    }

    #[test]
    fn the_floor_counts_the_car_but_not_load_the_grid_covers_in_a_hold() {
        // At the reserve with nothing usable left, a car the battery would
        // have to cover breaks the floor; the same car during a dispatch
        // hold runs from the grid and doesn't.
        let p = SimulationParams {
            start_soc_pct: 10.0,
            ..params()
        };
        let series = [SimHourResult {
            timestamp: hour_ts(0, 1),
            soc_pct: 10.0,
            import_kwh: 0.0,
            export_kwh: 0.0,
            charge_kwh: 0.0,
            discharge_kwh: 0.0,
        }];
        let (mut hours, _, _) = car_case(2.0);
        hours.truncate(1);
        hours[0].consumption_kwh = 0.0;
        assert!(!floor_held(&series, &hours, &p, 0, 1, 5.0));
        hours[0].held_fraction = 1.0;
        assert!(floor_held(&series, &hours, &p, 0, 1, 5.0));
    }

    #[test]
    fn a_half_held_export_hour_exports_for_the_unheld_half_only() {
        let p = SimulationParams {
            start_soc_pct: 90.0,
            ..params()
        };
        let (mut hours, window, _) = car_case(0.0);
        hours.truncate(1);
        hours[0].held_fraction = 0.5;
        let got = simulate_planner_hours(&hours, &p, None, None, Some(&[0]), Some(&window), 2.5)
            .expect("simulates");
        // 2 kW spare after the 0.5 kW house, for half an hour; the house
        // runs from the battery in that half and from the grid in the other.
        assert!((got.export_kwh - 1.0).abs() < 1e-9, "{}", got.export_kwh);
        let expected = 90.0 - (1.0 + 0.25) / p.discharge_efficiency / p.capacity_kwh * 100.0;
        assert!(
            (got.series[0].soc_pct - expected).abs() < 1e-9,
            "expected {expected}, got {}",
            got.series[0].soc_pct
        );
        assert!(
            (got.series[0].import_kwh - 0.25).abs() < 1e-9,
            "only the held half's house load is imported: {}",
            got.series[0].import_kwh
        );
    }

    #[test]
    fn only_a_window_starting_later_this_hour_needs_the_current_hour() {
        let at = |h: u32, m: u32| {
            chrono::Local
                .from_local_datetime(&fixture_date(0).and_hms_opt(h, m, 30).unwrap())
                .earliest()
                .unwrap()
        };
        let iog = tariff(&[
            ("00:00", "05:30", 0.07),
            ("05:30", "23:30", 0.30),
            ("23:30", "23:59", 0.07),
        ]);
        let flux = flux_tariff();
        assert!(plan_needs_current_hour(Some(&iog), at(23, 0), false));
        assert!(plan_needs_current_hour(Some(&iog), at(23, 29), false));
        // An earlier hour: the window's hour is already in the series.
        assert!(!plan_needs_current_hour(Some(&iog), at(22, 45), false));
        // Under way: tomorrow's is next, a plan for the replan instead.
        assert!(!plan_needs_current_hour(Some(&iog), at(23, 45), false));
        // A window on the hour always starts at a series hour.
        assert!(!plan_needs_current_hour(Some(&flux), at(1, 30), false));
        assert!(!plan_needs_current_hour(None, at(23, 0), false));
    }

    // ---- the rest of a window already under way (issue #404) -------------

    /// Planning at 03:05, an hour into the 02:00–05:00 flux window, at
    /// `soc`, with the series starting at the current hour as the replan
    /// asks the forecast for. The overnight load is 0.6 kWh an hour and
    /// there's no solar until 09:00.
    fn mid_window(soc: f64) -> (SimulationOutput, Vec<SimHourInput>, SimulationParams) {
        mid_window_with_load(soc, 0.6)
    }

    fn mid_window_with_load(
        soc: f64,
        load_kwh: f64,
    ) -> (SimulationOutput, Vec<SimHourInput>, SimulationParams) {
        let mut p = params();
        p.start_soc_pct = soc;
        let solar: [f64; 24] =
            std::array::from_fn(|h| if (9..=15).contains(&h) { 0.8 } else { 0.0 });
        let cons = [load_kwh; 24];
        let (_, full) = fixed_72h(soc, solar, cons, &p);
        let hours: Vec<SimHourInput> = full[3..].to_vec();
        let sim = simulate_battery(&hours, &p);
        (sim, hours, p)
    }

    /// The planner's inputs at 03:05, planning the window that started at
    /// 02:00 when `running`.
    fn mid_window_inputs<'a>(
        sim: &'a SimulationOutput,
        hours: &'a [SimHourInput],
        p: &'a SimulationParams,
        tariff: &'a TariffConfig,
        running: bool,
    ) -> PlanInputs<'a> {
        PlanInputs {
            simulation: sim,
            sim_hours: Some(hours),
            params: p,
            import_tariff: Some(tariff),
            target_soc_pct: 20.0,
            consumption_tomorrow_kwh: 14.0,
            consumption_sufficient: true,
            now_ts: pinned_now_ts(hours, 0, 3 * 60 + 5),
            current_soc_pct: p.start_soc_pct,
            running_window_start: running.then(|| pinned_now_ts(hours, 0, 2 * 60)),
            every_cheap_window: false,
            reserve_is_battery_cutoff: false,
        }
    }

    #[test]
    fn a_running_window_is_sized_from_the_current_hour() {
        let (sim, hours, p) = mid_window(15.0);
        let flux = flux_tariff();
        let rec = plan_overnight_charge(&mid_window_inputs(&sim, &hours, &p, &flux, true));
        let PlanRecommendation::Charge { window, kwh, .. } = rec else {
            panic!("expected Charge, got {rec:?}")
        };
        assert_eq!(
            window.start_min, 120,
            "the slot keeps the running window's start"
        );
        assert!(!window.tomorrow);
        assert!(
            window.end_min > 3 * 60 && window.end_min <= 5 * 60,
            "it charges on from now inside tonight's window: {window:?}"
        );
        assert!(kwh > 0.0);
    }

    #[test]
    fn without_a_running_window_the_next_one_is_planned_as_before() {
        let (sim, hours, p) = mid_window(15.0);
        let flux = flux_tariff();
        let rec = plan_overnight_charge(&mid_window_inputs(&sim, &hours, &p, &flux, false));
        let PlanRecommendation::Charge { window, .. } = rec else {
            panic!("expected Charge, got {rec:?}")
        };
        assert!(window.tomorrow, "it plans tomorrow's window: {window:?}");
    }

    #[test]
    fn a_running_window_that_has_charged_enough_needs_no_more() {
        // 95% covers a 0.25 kWh an hour house to tomorrow night's window.
        let (sim, hours, p) = mid_window_with_load(95.0, 0.25);
        let flux = flux_tariff();
        let rec = plan_overnight_charge(&mid_window_inputs(&sim, &hours, &p, &flux, true));
        assert!(
            matches!(rec, PlanRecommendation::NoChargeNeeded { .. }),
            "{rec:?}"
        );
    }

    #[test]
    fn a_running_window_with_no_hours_left_is_no_plan_not_an_estimate() {
        // The series starts at 05:00, after the window: nothing of it left.
        let (_, hours, mut p) = mid_window(15.0);
        let hours: Vec<SimHourInput> = hours[2..].to_vec();
        p.start_soc_pct = 15.0;
        let sim = simulate_battery(&hours, &p);
        let flux = flux_tariff();
        let mut inputs = mid_window_inputs(&sim, &hours, &p, &flux, true);
        inputs.running_window_start = Some(pinned_now_ts(&hours, 0, 2 * 60));
        let rec = plan_overnight_charge(&inputs);
        assert!(matches!(rec, PlanRecommendation::NoPlan { .. }), "{rec:?}");
    }

    /// A trial slot that ended before the series starts (02:00–02:07 at
    /// 03:05) has no hours left tonight. It must count as no charge, not
    /// move to tomorrow's 02:00, or the search settles on a slot that
    /// charges nothing tonight.
    #[test]
    fn a_trial_slot_already_over_is_not_judged_on_tomorrows_occurrence() {
        let (sim, hours, p) = mid_window(15.0);
        let flux = flux_tariff();
        let start = pinned_now_ts(&hours, 0, 2 * 60);
        let probe = ChargeWindow {
            start_min: 120,
            end_min: 127,
            tomorrow: false,
            rate: 0.09,
        };
        let running = OccurrenceAt::Running(start);
        let (selected, _) = first_reachable_occurrence(&hours, &probe, running);
        assert!(selected.is_none(), "{selected:?}");
        let outcome = simulate_with_max_rate(&hours, &p, &probe, running);
        assert!(!outcome.holds(&hours, &p, 20.0));
        // Planned from the next moment instead, the same slot is tomorrow's.
        let (next, _) = first_reachable_occurrence(&hours, &probe, start);
        assert!(next.is_some());

        // And the plan charges on past now.
        let rec = plan_overnight_charge(&mid_window_inputs(&sim, &hours, &p, &flux, true));
        let PlanRecommendation::Charge { window, .. } = rec else {
            panic!("expected Charge, got {rec:?}")
        };
        assert!(window.end_min > 3 * 60 + 5, "{window:?}");
    }

    #[test]
    fn every_strategy_keeps_the_running_window() {
        let (sim, hours, p) = mid_window(15.0);
        let flux = flux_tariff();
        let inputs = mid_window_inputs(&sim, &hours, &p, &flux, true);
        for strategy in [
            crate::settings::PlanStrategy::MinSoc,
            crate::settings::PlanStrategy::HoldWindow,
            crate::settings::PlanStrategy::Cheapest,
        ] {
            let rec = plan_charge(&inputs, strategy, &CostInputs::default());
            let window = match &rec {
                PlanRecommendation::Charge { window, .. }
                | PlanRecommendation::ChargeAndHold { window, .. } => window,
                other => panic!("{strategy:?}: expected a charge, got {other:?}"),
            };
            assert_eq!(window.start_min, 120, "{strategy:?}: {window:?}");
            assert!(!window.tomorrow, "{strategy:?}: {window:?}");
        }
    }
}
