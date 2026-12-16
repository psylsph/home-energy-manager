//! Nightly auto-refresh of the Forecast plan's charge slot.
//!
//! The plan is deliberately sized for ONE charge cycle (see
//! [`crate::forecast::planner`]): it is computed from the live SOC and the
//! current forecast, and the "assuming charge" trajectory stops at the next
//! cheap period because that cycle is the NEXT plan's business. The
//! inverter, however, treats an applied charge slot as a nightly recurring
//! schedule — left alone it would repeat yesterday's duration forever,
//! drifting away from what the battery actually needs.
//!
//! When `forecast_plan_auto_refresh` is enabled, this module lets the poll
//! loop close that gap: shortly before each cheap period it re-computes the
//! plan from the freshest live SOC and forecast, then either rewrites
//! charge slot 1 with the newly sized window or — when the fresh plan needs
//! no charge — clears the slot and disarms Timed Charge so the inverter
//! returns to Eco. Enabling the setting hands charge slot 1 to the planner;
//! hand-configured slots on the Control page are never touched while it is
//! off.

use crate::forecast::planner::{ChargeWindow, PlanRecommendation};
use crate::settings::TariffConfig;
use chrono::{DateTime, Local, NaiveDate, Timelike};

/// How long before the cheap period's start the refresh fires. The slot
/// must be (re)written before the window begins; half an hour keeps the
/// SOC the plan reads fresh while leaving a comfortable margin for the
/// handful of register writes.
pub const PLAN_REFRESH_LEAD_MINUTES: u16 = 30;

/// How long after a cheap period starts a sleeping/resumed poll loop may
/// still perform the missed refresh. The bound prevents a late wake from
/// rewriting a slot long after the period began.
pub const PLAN_REFRESH_CATCH_UP_MINUTES: u16 = 60;

/// The charge-slot target SOC the auto-refresh writes. Always 100 by
/// design (planner v2): the slot's DURATION is the control variable, and
/// the target stays at 100 so the inverter never stops early at an SOC
/// threshold — the rate-limit register (HR 111 / HR 313 / HR 1110) is
/// what actually governs the charge.
pub const SLOT_TARGET_SOC_NONE: u8 = 100;

/// The charge-rate percent the auto-refresh (and the Apply payload)
/// writes: the inverter charges at its maximum for the planned duration.
/// Half-scale for DC hybrids (raw HR 111 = 50), direct 1–100 for
/// AC-coupled / three-phase (HR 313 / HR 1110 = 100).
pub const PLAN_CHARGE_RATE_PERCENT: u16 = 100;

/// What the refresh decided to do for this cheap period.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanRefreshAction {
    /// Nothing to do (disabled, already refreshed today, or no plan).
    None,
    /// Rewrite charge slot 1 with the plan's window and arm Timed Charge.
    /// `start_hhmm`/`end_hhmm` are the encoded HHMM register values.
    WriteSlot { start_hhmm: u16, end_hhmm: u16 },
    /// The fresh plan needs no charge: clear slot 1 and return to Eco so
    /// the previously applied slot cannot keep charging nightly.
    ClearSlot,
    /// Hold-through-window plan (issue #359): rewrite charge slot 1 across
    /// the whole cheap window with `target_soc`, and arm Timed Charge.
    WriteSlotWithTarget {
        start_hhmm: u16,
        end_hhmm: u16,
        target_soc: u8,
    },
}

/// Cheap gate run every poll: true when the auto-refresh is enabled, has
/// not fired yet today, and the tariff's cheapest window starts within the
/// lead window. A bounded grace period after the window starts handles a
/// machine waking from sleep without allowing a refresh for the rest of the
/// day. Only tariff arithmetic — the expensive plan computation runs after
/// this returns true.
pub fn plan_refresh_due(
    now: DateTime<Local>,
    last_refresh_date: Option<NaiveDate>,
    tariff: Option<&TariffConfig>,
) -> bool {
    if last_refresh_date == Some(now.date_naive()) {
        return false;
    }
    let Some(tariff) = tariff else {
        return false;
    };
    let now_min = now.hour() as u16 * 60 + now.minute() as u16;
    if let Some(window) = crate::forecast::planner::cheapest_import_window(tariff, now_min, 30) {
        // Minutes until the selected occurrence starts, wrapping at midnight.
        let until_start = (window.start_min + 1440 - now_min) % 1440;
        if until_start <= PLAN_REFRESH_LEAD_MINUTES {
            return true;
        }
    }

    // The normal lookup intentionally skips a window already in progress.
    // Look back by the bounded catch-up interval to recover that occurrence
    // after a sleep/resume, then require that the selected window is still
    // active and has not been running for too long.
    let catch_up_lookup_min = (now_min + 1440 - PLAN_REFRESH_CATCH_UP_MINUTES) % 1440;
    let Some(window) =
        crate::forecast::planner::cheapest_import_window(tariff, catch_up_lookup_min, 30)
    else {
        return false;
    };
    let elapsed = (now_min + 1440 - window.start_min) % 1440;
    let active = if window.start_min <= window.end_min {
        now_min >= window.start_min && now_min < window.end_min
    } else {
        now_min >= window.start_min || now_min < window.end_min
    };
    active && elapsed <= PLAN_REFRESH_CATCH_UP_MINUTES
}

/// Hard upper bound for the user-configured auto-apply lead time,
/// enforced by `POST /api/settings`. Two hours comfortably covers any
/// sane "warn me before the cheap window" preference without letting a
/// fat-fingered 9999 fire the trigger all day.
pub const PLAN_AUTO_APPLY_MAX_LEAD_MINUTES: u16 = 120;

/// Why the auto-apply gate stood down — or that it's due. Returned by
/// [`plan_auto_apply_due`] so the poll loop can log (and once per day
/// notify) the reason instead of silently skipping on every poll. This
/// is the `Due { reason } | NotDue { reason }` shape CODE_REVIEW.md's
/// open SUGGESTION asks for; `plan_refresh_due` can be retro-fitted to
/// it later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanApplyDecision {
    /// Fire the auto-apply this poll.
    Due { reason: &'static str },
    /// Stand down; `reason` says why.
    NotDue { reason: &'static str },
}

/// The auto-apply trigger gate: due when the tariff's cheapest charging
/// window starts within `lead_minutes` of now and the trigger has not
/// fired yet today. Pure tariff arithmetic — the expensive plan
/// computation runs only on `Due`. The lead time is the user-configured
/// value (0–120 min); 0 fires at the window's own start, which is safe
/// because the slot write lands via the shared write pump and the
/// inverter charges the remainder of the slot either way.
pub fn plan_auto_apply_due(
    now: DateTime<Local>,
    last_apply_date: Option<NaiveDate>,
    tariff: Option<&TariffConfig>,
    lead_minutes: u16,
) -> PlanApplyDecision {
    if last_apply_date == Some(now.date_naive()) {
        return PlanApplyDecision::NotDue {
            reason: "already applied today",
        };
    }
    let Some(tariff) = tariff else {
        return PlanApplyDecision::NotDue {
            reason: "no tariff configured",
        };
    };
    let now_min = now.hour() as u16 * 60 + now.minute() as u16;
    let Some(window) = crate::forecast::planner::cheapest_import_window(tariff, now_min, 30) else {
        return PlanApplyDecision::NotDue {
            reason: "no upcoming cheap window",
        };
    };
    // Minutes until the selected occurrence starts, wrapping at midnight.
    let until_start = (window.start_min + 1440 - now_min) % 1440;
    if until_start <= lead_minutes {
        PlanApplyDecision::Due {
            reason: "inside the lead window",
        }
    } else {
        PlanApplyDecision::NotDue {
            reason: "outside the lead window",
        }
    }
}

/// One occurrence of a cheap window: the local date it opens and its start
/// minute. The latch for planning every cheap window (issue #453), so each
/// window is planned once, and a window just after midnight isn't planned
/// again when the date rolls over.
pub type WindowKey = (NaiveDate, u16);

/// Whether `window` is under way at local minute `now_min` (a 23:59 end
/// counts as midnight).
fn window_active(window: &ChargeWindow, now_min: u16) -> bool {
    let end = if window.end_min >= 1439 {
        1440
    } else {
        window.end_min
    };
    if window.start_min < end {
        now_min >= window.start_min && now_min < end
    } else {
        now_min >= window.start_min || now_min < end
    }
}

/// The key of `window`'s occurrence nearest `now`: the one under way, or
/// else the next to start.
pub fn occurrence_key(window: &ChargeWindow, now: DateTime<Local>) -> WindowKey {
    let now_min = now.hour() as u16 * 60 + now.minute() as u16;
    let date = if window_active(window, now_min) {
        let elapsed = (now_min + 1440 - window.start_min) % 1440;
        (now - chrono::Duration::minutes(i64::from(elapsed))).date_naive()
    } else {
        let until = (window.start_min + 1440 - now_min) % 1440;
        (now + chrono::Duration::minutes(i64::from(until))).date_naive()
    };
    (date, window.start_min)
}

/// The key of the window a once-a-day write at `now` was due for, as
/// [`plan_refresh_due`] and [`plan_auto_apply_due`] find it: the cheapest
/// window starting within `lead_minutes`, or else the one that started
/// within the catch-up period. Latched with the date so switching to every
/// cheap window mid-day doesn't plan that window again (issue #453).
pub fn once_a_day_window_key(
    tariff: &TariffConfig,
    now: DateTime<Local>,
    lead_minutes: u16,
) -> Option<WindowKey> {
    use crate::forecast::planner::cheapest_import_window;
    let now_min = now.hour() as u16 * 60 + now.minute() as u16;
    let ahead = cheapest_import_window(tariff, now_min, 30);
    if let Some(window) = ahead
        .as_ref()
        .filter(|w| (w.start_min + 1440 - now_min) % 1440 <= lead_minutes)
    {
        return Some(occurrence_key(window, now));
    }
    let lookback = (now_min + 1440 - PLAN_REFRESH_CATCH_UP_MINUTES) % 1440;
    let running = cheapest_import_window(tariff, lookback, 30).filter(|w| {
        window_active(w, now_min)
            && (now_min + 1440 - w.start_min) % 1440 <= PLAN_REFRESH_CATCH_UP_MINUTES
    });
    running.or(ahead).map(|window| occurrence_key(&window, now))
}

/// A cheap window that started less than this many minutes ago without a
/// plan is still planned, as a window under way (issue #453): a zero lead,
/// a slow poll or a restart can miss the minutes before it. Past its start
/// minute only in the first minutes of an hour, as the #404 replan: the
/// forecast counts the current hour from its start, so later than that too
/// much of it has already gone.
pub const EVERY_WINDOW_START_GRACE_MINUTES: u16 = 10;

/// What the every-cheap-window gate decided this poll (issue #453).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EveryWindowDue {
    /// Plan the window with this key now.
    Due(WindowKey),
    /// Plan the window with this key, which started within
    /// [`EVERY_WINDOW_START_GRACE_MINUTES`], as a window under way.
    DueRunning(WindowKey),
    /// This window started without a plan longer ago than that (HEM was
    /// asleep or restarting): latch it and say so, but don't plan it.
    Missed(WindowKey),
    NotDue,
}

/// The gate when every cheap window is planned (issue #453): due when the
/// next cheap window starts within `lead_minutes`, strictly after now, and
/// no cheap window is under way; or, for one under way that wasn't planned,
/// at its start or in its first [`EVERY_WINDOW_START_GRACE_MINUTES`] early in
/// an hour. Each window
/// occurrence is due once: `last` is the key of the last one planned (or
/// missed). Pure tariff arithmetic.
pub fn every_window_due(
    now: DateTime<Local>,
    last: Option<WindowKey>,
    tariff: Option<&TariffConfig>,
    lead_minutes: u16,
) -> EveryWindowDue {
    let Some(tariff) = tariff else {
        return EveryWindowDue::NotDue;
    };
    let now_min = now.hour() as u16 * 60 + now.minute() as u16;
    let windows = crate::forecast::planner::cheap_import_windows(tariff, now_min, 30);
    if let Some(running) = windows.iter().find(|w| window_active(w, now_min)) {
        let key = occurrence_key(running, now);
        let elapsed = (now_min + 1440 - running.start_min) % 1440;
        if last == Some(key) || elapsed > PLAN_REFRESH_CATCH_UP_MINUTES {
            return EveryWindowDue::NotDue;
        }
        // Planned under way, the forecast counts this hour from its start:
        // fine at the window's start minute (as a plan made then for the
        // window ahead), or early in the hour.
        let early_in_hour = now.minute() < crate::inverter::plan_replan::IN_WINDOW_REPLAN_MINUTES;
        return if elapsed == 0 || (elapsed < EVERY_WINDOW_START_GRACE_MINUTES && early_in_hour) {
            EveryWindowDue::DueRunning(key)
        } else {
            EveryWindowDue::Missed(key)
        };
    }
    let Some(next) = windows.first() else {
        return EveryWindowDue::NotDue;
    };
    let until_start = (next.start_min + 1440 - now_min) % 1440;
    let key = occurrence_key(next, now);
    if until_start > 0 && until_start <= lead_minutes && last != Some(key) {
        EveryWindowDue::Due(key)
    } else {
        EveryWindowDue::NotDue
    }
}

/// Which daily write a gate is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DailyTrigger {
    /// The fixed nightly auto-refresh, with [`PLAN_REFRESH_LEAD_MINUTES`].
    Refresh,
    /// The user-configured auto-apply and its lead.
    AutoApply,
}

/// What the once-a-day gate decided this poll, Adaptive Charge aside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnceADayGate {
    /// Write now, latching this window occurrence.
    Due(Option<WindowKey>),
    /// This window occurrence was planned already (the date moves on at
    /// midnight, the window doesn't).
    AlreadyPlanned,
    NotDue(&'static str),
}

/// The once-a-day gate shared by the poll loop's two daily writes and the
/// upcoming-write preview ([`upcoming_write`]), so the preview can never
/// promise a write the poll loop wouldn't make. `last_date` is the date the
/// write last fired and `last_window` the window occurrence it last planned.
pub fn once_a_day_gate(
    trigger: DailyTrigger,
    now: DateTime<Local>,
    last_date: Option<NaiveDate>,
    last_window: Option<WindowKey>,
    tariff: Option<&TariffConfig>,
    lead_minutes: u16,
) -> OnceADayGate {
    let key = tariff.and_then(|tariff| once_a_day_window_key(tariff, now, lead_minutes));
    if key.is_some() && key == last_window {
        return OnceADayGate::AlreadyPlanned;
    }
    match trigger {
        DailyTrigger::Refresh => {
            if plan_refresh_due(now, last_date, tariff) {
                OnceADayGate::Due(key)
            } else {
                OnceADayGate::NotDue("not due")
            }
        }
        DailyTrigger::AutoApply => {
            match plan_auto_apply_due(now, last_date, tariff, lead_minutes) {
                PlanApplyDecision::Due { .. } => OnceADayGate::Due(key),
                PlanApplyDecision::NotDue { reason } => OnceADayGate::NotDue(reason),
            }
        }
    }
}

/// How far ahead [`upcoming_write`] looks: a whole day for the once-a-day
/// write that already ran today, and the lead.
pub const UPCOMING_HORIZON_MINUTES: i64 = 36 * 60;

/// The next automatic charge-slot write: which cheap period it plans and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpcomingWrite {
    pub trigger: DailyTrigger,
    /// The cheap period (the tariff's, on the local clock) the write plans.
    /// The plan may write a shorter slot inside it.
    pub cheap_start_min: u16,
    pub cheap_end_min: u16,
    /// When the poll loop writes: the first poll the gate fires, `now` when
    /// it would fire already. Whole minutes on the local clock.
    pub applies_at: DateTime<Local>,
    /// The cheap period is already under way when it is planned.
    pub running: bool,
}

/// What the gate's latches hold.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UpcomingLatches {
    /// Last date the once-a-day write fired.
    pub last_date: Option<NaiveDate>,
    /// Last cheap-window occurrence planned.
    pub last_window: Option<WindowKey>,
}

/// When the poll loop's daily write next fires and for which cheap period,
/// from its latches. Runs the real gates ([`once_a_day_gate`],
/// [`every_window_due`]) forward a minute at a time, so the tariff side
/// agrees with the poll loop by construction; cheap tariff arithmetic only,
/// no plan is computed. It can't see what the poll loop checks beyond the
/// gates: a failed plan, a smart-charge top-up sitting the write out, or a
/// window start the clock skipped. Those only delay or drop the write, and
/// the caller hides the answer once its time has passed. `None` when nothing
/// is due within [`UPCOMING_HORIZON_MINUTES`] (no tariff, nothing left to
/// plan, the window already planned).
pub fn upcoming_write(
    now: DateTime<Local>,
    trigger: DailyTrigger,
    tariff: Option<&TariffConfig>,
    lead_minutes: u16,
    every_cheap_window: bool,
    latches: UpcomingLatches,
) -> Option<UpcomingWrite> {
    let tariff = tariff?;
    let mut at = now.with_second(0)?.with_nanosecond(0)?;
    let mut last_window = latches.last_window;
    for _ in 0..=UPCOMING_HORIZON_MINUTES {
        let now_min = at.hour() as u16 * 60 + at.minute() as u16;
        let due = if every_cheap_window {
            match every_window_due(at, last_window, Some(tariff), lead_minutes) {
                EveryWindowDue::Due(key) => Some((key, false)),
                EveryWindowDue::DueRunning(key) => Some((key, true)),
                EveryWindowDue::Missed(key) => {
                    // Latched without a plan, as the poll loop does.
                    last_window = Some(key);
                    None
                }
                EveryWindowDue::NotDue => None,
            }
        } else {
            match once_a_day_gate(
                trigger,
                at,
                latches.last_date,
                last_window,
                Some(tariff),
                lead_minutes,
            ) {
                OnceADayGate::Due(Some(key)) => Some((key, false)),
                _ => None,
            }
        };
        if let Some((key, running)) = due {
            let window = crate::forecast::planner::cheap_import_windows(tariff, now_min, 30)
                .into_iter()
                .find(|w| w.start_min == key.1)
                .or_else(|| crate::forecast::planner::plan_window(tariff, now_min, false))?;
            return Some(UpcomingWrite {
                trigger,
                cheap_start_min: window.start_min,
                cheap_end_min: window.end_min,
                applies_at: at,
                running: running || window_active(&window, now_min),
            });
        }
        at += chrono::Duration::minutes(1);
    }
    None
}

/// Map a freshly computed plan to the refresh action. The window's
/// wall-clock bounds use the same 23:59 clamp as the Apply payload so the
/// inverter's slot register stays enabled for end-of-day windows.
pub fn plan_refresh_action(rec: &PlanRecommendation) -> PlanRefreshAction {
    match rec {
        PlanRecommendation::Charge { window, .. } => {
            let (start_h, start_m, end_h, end_m) = plan_slot_hhmm(window);
            PlanRefreshAction::WriteSlot {
                start_hhmm: encode_hhmm(start_h, start_m),
                end_hhmm: encode_hhmm(end_h, end_m),
            }
        }
        PlanRecommendation::ChargeAndHold {
            window,
            target_soc_pct,
            ..
        } => {
            let (start_h, start_m, end_h, end_m) = plan_slot_hhmm(window);
            PlanRefreshAction::WriteSlotWithTarget {
                start_hhmm: encode_hhmm(start_h, start_m),
                end_hhmm: encode_hhmm(end_h, end_m),
                target_soc: *target_soc_pct,
            }
        }
        PlanRecommendation::NoChargeNeeded { .. } => PlanRefreshAction::ClearSlot,
        PlanRecommendation::NoPlan { .. } => PlanRefreshAction::None,
    }
}

/// The (start hour, start minute, end hour, end minute) to write to an
/// inverter charge slot for this window. Ends at or past 23:59 — and any
/// midnight-wrapped end (00:00) on a window that starts later in the day —
/// are clamped to 23:59 so the slot register's disabled encoding
/// (00:00–00:00), and the ambiguous midnight end, can never be produced.
pub fn plan_slot_hhmm(window: &ChargeWindow) -> (u16, u16, u16, u16) {
    let end_min = if window.end_min >= 23 * 60 + 59 || (window.end_min == 0 && window.start_min > 0)
    {
        23 * 60 + 59
    } else {
        window.end_min
    };
    (
        window.start_min / 60,
        window.start_min % 60,
        end_min / 60,
        end_min % 60,
    )
}

/// Encode hour/minute into the inverter's HHMM register value.
fn encode_hhmm(hour: u16, minute: u16) -> u16 {
    hour * 100 + minute
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forecast::planner::{plan_overnight_charge, PlanInputs};
    use crate::forecast::simulate::{SimHourInput, SimulationParams};
    use crate::settings::TariffSlot;
    use chrono::TimeZone;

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

    fn flux_tariff() -> TariffConfig {
        tariff(&[
            ("00:00", "02:00", 0.26),
            ("02:00", "05:00", 0.09),
            ("05:00", "16:00", 0.26),
            ("16:00", "21:00", 0.35),
            ("21:00", "23:59", 0.26),
        ])
    }

    fn local_dt(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Local> {
        Local
            .from_local_datetime(
                &chrono::NaiveDate::from_ymd_opt(y, m, d)
                    .unwrap()
                    .and_hms_opt(h, min, 0)
                    .unwrap(),
            )
            .earliest()
            .unwrap()
    }

    #[test]
    fn refresh_due_only_inside_the_lead_window() {
        let flux = flux_tariff();
        let day = local_dt(2026, 8, 31, 1, 40); // 20 min before 02:00
        assert!(plan_refresh_due(day, None, Some(&flux)));
        // Boundary: exactly the lead interval before the start still fires.
        let day = local_dt(2026, 8, 31, 1, 30);
        assert!(plan_refresh_due(day, None, Some(&flux)));
        // One minute past the boundary: no.
        let day = local_dt(2026, 8, 31, 1, 29);
        assert!(!plan_refresh_due(day, None, Some(&flux)));
        // Inside the window itself (until_start == 0) still counts: the
        // inverter charges the remainder of the slot.
        let day = local_dt(2026, 8, 31, 2, 0);
        assert!(plan_refresh_due(day, None, Some(&flux)));
        // Mid-afternoon, hours away from the window: no.
        let day = local_dt(2026, 8, 31, 15, 0);
        assert!(!plan_refresh_due(day, None, Some(&flux)));
    }

    #[test]
    fn refresh_allows_bounded_catch_up_after_window_start() {
        let flux = flux_tariff();

        // A machine waking shortly after the lead window must still refresh
        // the slot for the cheap period already underway.
        let shortly_after_start = local_dt(2026, 8, 31, 2, 15);
        assert!(plan_refresh_due(shortly_after_start, None, Some(&flux)));

        // Catch-up is deliberately bounded; a late poll must not rewrite a
        // slot for a period that has been running for too long.
        let too_late = local_dt(2026, 8, 31, 3, 1);
        assert!(!plan_refresh_due(too_late, None, Some(&flux)));
    }

    #[test]
    fn refresh_fires_once_per_day() {
        let flux = flux_tariff();
        let first = local_dt(2026, 8, 31, 1, 40);
        assert!(plan_refresh_due(first, None, Some(&flux)));
        // Same day, still inside the lead window: already done.
        let again = local_dt(2026, 8, 31, 1, 55);
        assert!(!plan_refresh_due(
            again,
            Some(first.date_naive()),
            Some(&flux)
        ));
        // Next day inside the lead window: due again.
        let next_day = local_dt(2026, 9, 1, 1, 40);
        assert!(plan_refresh_due(
            next_day,
            Some(first.date_naive()),
            Some(&flux)
        ));
    }

    #[test]
    fn refresh_needs_a_tariff() {
        let day = local_dt(2026, 8, 31, 1, 40);
        assert!(!plan_refresh_due(day, None, None));
    }

    #[test]
    fn auto_apply_due_only_inside_the_configured_lead_window() {
        let flux = flux_tariff();
        // 20 min before the 02:00 cheap window: due with the default lead.
        let day = local_dt(2026, 8, 31, 1, 40);
        assert!(matches!(
            plan_auto_apply_due(day, None, Some(&flux), 30),
            PlanApplyDecision::Due { .. }
        ));
        // 90 min before: outside a 30-minute lead...
        let early = local_dt(2026, 8, 31, 0, 30);
        assert!(matches!(
            plan_auto_apply_due(early, None, Some(&flux), 30),
            PlanApplyDecision::NotDue { .. }
        ));
        // ...but inside a 120-minute one.
        assert!(matches!(
            plan_auto_apply_due(early, None, Some(&flux), 120),
            PlanApplyDecision::Due { .. }
        ));
    }

    #[test]
    fn auto_apply_boundary_exactly_the_lead_before_fires() {
        // Exactly the lead interval before the start still fires — same
        // boundary contract as the nightly refresh.
        let flux = flux_tariff();
        let day = local_dt(2026, 8, 31, 1, 30);
        assert!(matches!(
            plan_auto_apply_due(day, None, Some(&flux), 30),
            PlanApplyDecision::Due { .. }
        ));
    }

    #[test]
    fn auto_apply_zero_lead_fires_at_the_window_start() {
        let flux = flux_tariff();
        let start = local_dt(2026, 8, 31, 2, 0);
        assert!(matches!(
            plan_auto_apply_due(start, None, Some(&flux), 0),
            PlanApplyDecision::Due { .. }
        ));
        // One minute before with a zero lead: not yet.
        let just_before = local_dt(2026, 8, 31, 1, 59);
        assert!(matches!(
            plan_auto_apply_due(just_before, None, Some(&flux), 0),
            PlanApplyDecision::NotDue { .. }
        ));
    }

    #[test]
    fn auto_apply_wraps_midnight_to_tomorrows_window() {
        // Cheap window 00:15–05:00: a 30-minute lead must fire at 23:45
        // the previous evening, not wrap past the window entirely.
        let t = tariff(&[("00:15", "05:00", 0.09), ("05:00", "23:59", 0.30)]);
        let evening = local_dt(2026, 8, 31, 23, 45);
        assert!(matches!(
            plan_auto_apply_due(evening, None, Some(&t), 30),
            PlanApplyDecision::Due { .. }
        ));
        // 31 minutes before: not yet.
        let earlier = local_dt(2026, 8, 31, 23, 14);
        assert!(matches!(
            plan_auto_apply_due(earlier, None, Some(&t), 30),
            PlanApplyDecision::NotDue { .. }
        ));
    }

    #[test]
    fn auto_apply_fires_once_per_day() {
        let flux = flux_tariff();
        let day = local_dt(2026, 8, 31, 1, 40);
        assert!(matches!(
            plan_auto_apply_due(day, None, Some(&flux), 30),
            PlanApplyDecision::Due { .. }
        ));
        // Same poll cycle shape after the latch: already applied today.
        assert_eq!(
            plan_auto_apply_due(day, Some(day.date_naive()), Some(&flux), 30),
            PlanApplyDecision::NotDue {
                reason: "already applied today"
            }
        );
    }

    #[test]
    fn auto_apply_needs_a_tariff() {
        let day = local_dt(2026, 8, 31, 1, 40);
        assert_eq!(
            plan_auto_apply_due(day, None, None, 30),
            PlanApplyDecision::NotDue {
                reason: "no tariff configured"
            }
        );
    }

    #[test]
    fn refresh_due_with_no_prior_refresh_fires_in_the_lead_window() {
        // `last = None` (fresh start inside the lead window) must fire —
        // the idempotent-rewrite case after a restart.
        let flux = flux_tariff();
        let day = local_dt(2026, 8, 31, 1, 40);
        assert!(plan_refresh_due(day, None, Some(&flux)));
    }

    #[test]
    fn wrapping_window_due_right_before_its_start() {
        // Cheap period 23:30–05:30 (spans midnight): due at 23:10.
        let wrap = tariff(&[
            ("00:00", "05:30", 0.07),
            ("05:30", "23:30", 0.30),
            ("23:30", "23:59", 0.07),
        ]);
        let day = local_dt(2026, 8, 31, 23, 10);
        assert!(plan_refresh_due(day, None, Some(&wrap)));
        // ...but not at 22:00, 90 minutes early.
        let day = local_dt(2026, 8, 31, 22, 0);
        assert!(!plan_refresh_due(day, None, Some(&wrap)));
    }

    #[test]
    fn charge_plan_maps_to_a_slot_write() {
        let window = ChargeWindow {
            start_min: 2 * 60,
            end_min: 4 * 60 + 45,
            tomorrow: true,
            rate: 0.09,
        };
        let rec = PlanRecommendation::Charge {
            window,
            kwh: 8.25,
            min_soc_pct: 20.0,
            observed_min_soc_pct: 10.0,
            after_min_soc_pct: 20.3,
            current_soc_pct: 20.0,
            rationale: String::new(),
            with_charge_series: Vec::new(),
            import_tomorrow_with_charge_kwh: 0.0,
            export_tomorrow_with_charge_kwh: 0.0,
        };
        assert_eq!(
            plan_refresh_action(&rec),
            PlanRefreshAction::WriteSlot {
                start_hhmm: 200,
                end_hhmm: 445,
            }
        );
    }

    #[test]
    fn end_of_day_window_clamps_to_2359() {
        // A window ending at 23:59+ must not encode 23:60+ or 00:00 (the
        // disabled slot encoding) — clamp to the last minute of the day.
        let window = ChargeWindow {
            start_min: 22 * 60,
            end_min: 23 * 60 + 59,
            tomorrow: false,
            rate: 0.09,
        };
        let rec = PlanRecommendation::Charge {
            window,
            kwh: 1.0,
            min_soc_pct: 20.0,
            observed_min_soc_pct: 10.0,
            after_min_soc_pct: 21.0,
            current_soc_pct: 20.0,
            rationale: String::new(),
            with_charge_series: Vec::new(),
            import_tomorrow_with_charge_kwh: 0.0,
            export_tomorrow_with_charge_kwh: 0.0,
        };
        assert_eq!(
            plan_refresh_action(&rec),
            PlanRefreshAction::WriteSlot {
                start_hhmm: 2200,
                end_hhmm: 2359,
            }
        );
    }

    #[test]
    fn midnight_end_window_clamps_to_2359() {
        // A wrap window shortened so its end lands exactly on midnight
        // (23:30 + 30 min) must not write end 00:00 — with a non-zero
        // start that register pair is ambiguous on the inverter and at
        // worst decodes as a disabled slot. Clamp to 23:59 so the slot
        // stays enabled for the minutes that matter.
        let window = ChargeWindow {
            start_min: 23 * 60 + 30,
            end_min: 0,
            tomorrow: false,
            rate: 0.07,
        };
        let rec = PlanRecommendation::Charge {
            window,
            kwh: 1.25,
            min_soc_pct: 20.0,
            observed_min_soc_pct: 10.0,
            after_min_soc_pct: 20.5,
            current_soc_pct: 15.0,
            rationale: String::new(),
            with_charge_series: Vec::new(),
            import_tomorrow_with_charge_kwh: 0.0,
            export_tomorrow_with_charge_kwh: 0.0,
        };
        assert_eq!(
            plan_refresh_action(&rec),
            PlanRefreshAction::WriteSlot {
                start_hhmm: 2330,
                end_hhmm: 2359,
            }
        );
    }

    #[test]
    fn no_charge_plan_clears_the_slot() {
        let rec = PlanRecommendation::NoChargeNeeded {
            current_soc_pct: 80.0,
            min_soc_pct: 20.0,
            observed_min_soc_pct: 45.0,
        };
        assert_eq!(plan_refresh_action(&rec), PlanRefreshAction::ClearSlot);
        let rec = PlanRecommendation::NoPlan {
            reason: "no tariff".to_string(),
        };
        assert_eq!(plan_refresh_action(&rec), PlanRefreshAction::None);
    }

    // --- changed SOC ⇒ changed slot duration ------------------------------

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

    /// 48-hour series starting at midnight on the day AFTER the planning
    /// moment — the forward-only shape the live refresh sees when it fires
    /// in the lead window. `cons_kwh` is flat across all hours and there
    /// is no solar, so the battery's level at the window start is the
    /// `start_soc` minus barely an hour of drain: the SOC the refresh
    /// reads is what the plan sizes against. Returns the params with the
    /// SOC applied — the same params the what-if re-simulations must use.
    fn forward_48h(
        start_soc: f64,
        cons_kwh: f64,
        p: &SimulationParams,
    ) -> (
        crate::forecast::simulate::SimulationOutput,
        Vec<SimHourInput>,
        SimulationParams,
    ) {
        let base = chrono::NaiveDate::from_ymd_opt(2026, 9, 1).unwrap();
        let mut hours: Vec<SimHourInput> = Vec::new();
        for d in 0..2i64 {
            for h in 0..24u32 {
                let day = base + chrono::Duration::days(d);
                let ts = Local
                    .from_local_datetime(&day.and_hms_opt(h, 0, 0).unwrap())
                    .earliest()
                    .unwrap()
                    .timestamp();
                hours.push(SimHourInput {
                    timestamp: ts,
                    solar_kwh: 0.0,
                    consumption_kwh: cons_kwh,
                    ..Default::default()
                });
            }
        }
        let mut p2 = *p;
        p2.start_soc_pct = start_soc;
        let sim = crate::forecast::simulate::simulate_battery(&hours, &p2);
        (sim, hours, p2)
    }

    /// Plan at 22:00 on 2026-08-31 for a forward series starting 09-01,
    /// from the given live SOC.
    fn plan_at(start_soc: f64, cons_kwh: f64) -> PlanRecommendation {
        let p = params();
        let (sim, sim_hours, p) = forward_48h(start_soc, cons_kwh, &p);
        let inputs = PlanInputs {
            simulation: &sim,
            sim_hours: Some(&sim_hours),
            params: &p,
            import_tariff: Some(&flux_tariff()),
            target_soc_pct: 20.0,
            consumption_tomorrow_kwh: 12.0,
            consumption_sufficient: true,
            now_ts: local_dt(2026, 8, 31, 22, 0).timestamp(),
            current_soc_pct: start_soc,
            running_window_start: None,
            every_cheap_window: false,
            reserve_is_battery_cutoff: false,
        };
        plan_overnight_charge(&inputs)
    }

    fn slot_duration(action: &PlanRefreshAction) -> u16 {
        let PlanRefreshAction::WriteSlot {
            start_hhmm,
            end_hhmm,
        } = action
        else {
            panic!("expected WriteSlot, got {action:?}");
        };
        let start = (start_hhmm / 100) * 60 + (start_hhmm % 100);
        let end = (end_hhmm / 100) * 60 + (end_hhmm % 100);
        end - start
    }

    /// The review's scheduling coverage: the auto-refresh re-decides the
    /// slot from the live SOC, so a changed next-day SOC must produce a
    /// changed charge duration — a lower battery needs a longer slot, and
    /// the second night's rewrite replaces the first night's duration
    /// instead of repeating it.
    #[test]
    fn changed_soc_changes_the_refreshed_slot_duration() {
        let low = plan_refresh_action(&plan_at(12.0, 0.12));
        let high = plan_refresh_action(&plan_at(46.0, 0.12));
        let low_min = slot_duration(&low);
        let high_min = slot_duration(&high);
        assert!(
            low_min > high_min,
            "lower SOC must size a longer slot: {low_min} vs {high_min}"
        );
        // The write pair differs, so the second night's rewrite genuinely
        // replaces the first night's slot rather than re-writing it.
        assert_ne!(low, high);
    }

    /// A healthy battery needs no charge at all: the refresh must clear
    /// the slot instead of leaving the previous night's schedule running.
    /// The same light drain at a low SOC still produces a slot, so the
    /// contrast comes from the SOC, not the load shape.
    #[test]
    fn healthy_soc_clears_the_slot() {
        assert_eq!(
            plan_refresh_action(&plan_at(80.0, 0.05)),
            PlanRefreshAction::ClearSlot
        );
        assert!(matches!(
            plan_refresh_action(&plan_at(15.0, 0.05)),
            PlanRefreshAction::WriteSlot { .. }
        ));
    }

    #[test]
    fn a_hold_plan_rewrites_the_whole_window_with_its_target() {
        use crate::forecast::planner::ChargeWindow;
        let rec = PlanRecommendation::ChargeAndHold {
            window: ChargeWindow {
                start_min: 23 * 60,
                end_min: 6 * 60,
                tomorrow: false,
                rate: 0.07,
            },
            target_soc_pct: 62,
            strategy: crate::settings::PlanStrategy::HoldWindow,
            kwh: 5.4,
            min_soc_pct: 20.0,
            observed_min_soc_pct: 4.0,
            after_min_soc_pct: 21.0,
            current_soc_pct: 30.0,
            rationale: "why".into(),
            with_charge_series: Vec::new(),
            import_tomorrow_with_charge_kwh: 0.0,
            export_tomorrow_with_charge_kwh: 0.0,
        };
        assert_eq!(
            plan_refresh_action(&rec),
            PlanRefreshAction::WriteSlotWithTarget {
                start_hhmm: 2300,
                end_hhmm: 600,
                target_soc: 62,
            }
        );
    }

    // ---- Every cheap window (issue #453) ----

    fn cosy_tariff() -> TariffConfig {
        tariff(&[
            ("00:00", "04:00", 0.27),
            ("04:00", "07:00", 0.13),
            ("07:00", "13:00", 0.27),
            ("13:00", "16:00", 0.13),
            ("16:00", "19:00", 0.40),
            ("19:00", "22:00", 0.27),
            ("22:00", "23:59", 0.13),
        ])
    }

    /// Walk a day minute by minute through the gate, latching like the
    /// poll loop does, and return what it decided and when.
    fn walk(
        tariff: &TariffConfig,
        lead: u16,
        from: DateTime<Local>,
        minutes: i64,
        mut last: Option<WindowKey>,
    ) -> Vec<(String, EveryWindowDue)> {
        let mut fired = Vec::new();
        for m in 0..minutes {
            let now = from + chrono::Duration::minutes(m);
            let due = every_window_due(now, last, Some(tariff), lead);
            if let EveryWindowDue::Due(key)
            | EveryWindowDue::DueRunning(key)
            | EveryWindowDue::Missed(key) = due
            {
                last = Some(key);
                fired.push((now.format("%d %H:%M").to_string(), due));
            }
        }
        fired
    }

    #[test]
    fn every_window_fires_once_before_each_cosy_window() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 12).unwrap();
        let fired = walk(&cosy_tariff(), 30, local_dt(2026, 1, 12, 0, 0), 1440, None);
        assert_eq!(
            fired,
            vec![
                ("12 03:30".to_string(), EveryWindowDue::Due((day, 4 * 60))),
                ("12 12:30".to_string(), EveryWindowDue::Due((day, 13 * 60))),
                ("12 21:30".to_string(), EveryWindowDue::Due((day, 22 * 60))),
            ]
        );
    }

    #[test]
    fn every_window_with_one_cheap_window_fires_once_a_day() {
        let fired = walk(
            &flux_tariff(),
            30,
            local_dt(2026, 1, 12, 0, 0),
            2 * 1440,
            None,
        );
        let times: Vec<_> = fired.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(times, vec!["12 01:30", "13 01:30"]);
    }

    #[test]
    fn a_window_across_midnight_is_planned_once() {
        // Intelligent Octopus Go: 23:30–05:30, latched on the date it opens.
        let iog = tariff(&[
            ("00:00", "05:30", 0.07),
            ("05:30", "23:30", 0.30),
            ("23:30", "23:59", 0.07),
        ]);
        let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 12).unwrap();
        let fired = walk(&iog, 30, local_dt(2026, 1, 12, 22, 0), 6 * 60, None);
        assert_eq!(
            fired,
            vec![(
                "12 23:00".to_string(),
                EveryWindowDue::Due((day, 23 * 60 + 30))
            )]
        );
        // A window opening just after midnight, planned before it, keeps
        // the opening date's key through the rollover.
        let late = tariff(&[
            ("00:00", "00:20", 0.27),
            ("00:20", "03:00", 0.07),
            ("03:00", "23:59", 0.27),
        ]);
        let fired = walk(&late, 30, local_dt(2026, 1, 12, 23, 0), 120, None);
        let next = chrono::NaiveDate::from_ymd_opt(2026, 1, 13).unwrap();
        assert_eq!(
            fired,
            vec![("12 23:50".to_string(), EveryWindowDue::Due((next, 20)))]
        );
    }

    #[test]
    fn a_window_that_started_without_a_plan_is_missed_not_planned() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 12).unwrap();
        // Waking at 13:20 inside the 13:00 window.
        let now = local_dt(2026, 1, 12, 13, 20);
        assert_eq!(
            every_window_due(now, None, Some(&cosy_tariff()), 30),
            EveryWindowDue::Missed((day, 13 * 60))
        );
        // Once latched, nothing more until the 22:00 window's lead.
        let fired = walk(&cosy_tariff(), 30, now, 9 * 60, Some((day, 13 * 60)));
        let times: Vec<_> = fired.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(times, vec!["12 21:30"]);
        // Past the catch-up period a running window isn't even reported.
        assert_eq!(
            every_window_due(
                local_dt(2026, 1, 12, 14, 30),
                None,
                Some(&cosy_tariff()),
                30
            ),
            EveryWindowDue::NotDue
        );
        // Ten minutes in is past the start grace: missed too.
        assert_eq!(
            every_window_due(
                local_dt(2026, 1, 12, 13, 10),
                None,
                Some(&cosy_tariff()),
                30
            ),
            EveryWindowDue::Missed((day, 13 * 60))
        );
    }

    #[test]
    fn a_zero_lead_plans_each_window_at_its_start() {
        // No poll lands strictly before the start with a zero lead, so the
        // start itself plans the window, as one under way.
        let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 12).unwrap();
        let fired = walk(&cosy_tariff(), 0, local_dt(2026, 1, 12, 0, 0), 1440, None);
        assert_eq!(
            fired,
            vec![
                (
                    "12 04:00".to_string(),
                    EveryWindowDue::DueRunning((day, 4 * 60))
                ),
                (
                    "12 13:00".to_string(),
                    EveryWindowDue::DueRunning((day, 13 * 60))
                ),
                (
                    "12 22:00".to_string(),
                    EveryWindowDue::DueRunning((day, 22 * 60))
                ),
            ]
        );
    }

    #[test]
    fn a_window_just_started_is_planned_within_the_grace() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 12).unwrap();
        let tariff = cosy_tariff();
        // A slow poll or a restart a few minutes in still plans it.
        assert_eq!(
            every_window_due(local_dt(2026, 1, 12, 13, 9), None, Some(&tariff), 1),
            EveryWindowDue::DueRunning((day, 13 * 60))
        );
        // Once planned, it isn't again.
        assert_eq!(
            every_window_due(
                local_dt(2026, 1, 12, 13, 5),
                Some((day, 13 * 60)),
                Some(&tariff),
                1
            ),
            EveryWindowDue::NotDue
        );
        // A one-minute lead with polls seven minutes apart plans every
        // window, before it or just after it starts.
        let mut last = None;
        let mut planned = Vec::new();
        for i in 0..(1440 / 7) {
            let now = local_dt(2026, 1, 12, 0, 0) + chrono::Duration::minutes(i * 7);
            match every_window_due(now, last, Some(&tariff), 1) {
                EveryWindowDue::Due(key) | EveryWindowDue::DueRunning(key) => {
                    last = Some(key);
                    planned.push(key.1);
                }
                EveryWindowDue::Missed(key) => panic!("missed {key:?} at {now}"),
                EveryWindowDue::NotDue => {}
            }
        }
        assert_eq!(planned, vec![4 * 60, 13 * 60, 22 * 60]);
    }

    #[test]
    fn a_half_hour_window_is_planned_under_way_only_at_its_start() {
        // Planned under way, the forecast counts the hour from 13:00, so
        // past the start minute too much of it has gone.
        let t = tariff(&[
            ("00:00", "13:30", 0.27),
            ("13:30", "16:00", 0.13),
            ("16:00", "23:59", 0.27),
        ]);
        let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 12).unwrap();
        assert_eq!(
            every_window_due(local_dt(2026, 1, 12, 13, 30), None, Some(&t), 0),
            EveryWindowDue::DueRunning((day, 13 * 60 + 30))
        );
        assert_eq!(
            every_window_due(local_dt(2026, 1, 12, 13, 31), None, Some(&t), 0),
            EveryWindowDue::Missed((day, 13 * 60 + 30))
        );
    }

    #[test]
    fn a_restart_in_the_lead_plans_again() {
        // In-memory latch: after a restart the window is due again, an
        // idempotent rewrite of the same slot.
        let now = local_dt(2026, 1, 12, 12, 40);
        let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 12).unwrap();
        assert_eq!(
            every_window_due(now, None, Some(&cosy_tariff()), 30),
            EveryWindowDue::Due((day, 13 * 60))
        );
        assert_eq!(
            every_window_due(now, Some((day, 13 * 60)), Some(&cosy_tariff()), 30),
            EveryWindowDue::NotDue
        );
    }

    #[test]
    fn a_long_lead_waits_for_the_previous_window_to_end() {
        // Cheap 13:00–14:00 and 14:30–16:00: a 120-minute lead would reach
        // back into the first; the second is planned after it ends instead.
        let t = tariff(&[
            ("00:00", "13:00", 0.27),
            ("13:00", "14:00", 0.10),
            ("14:00", "14:30", 0.27),
            ("14:30", "16:00", 0.10),
            ("16:00", "23:59", 0.27),
        ]);
        let fired = walk(&t, 120, local_dt(2026, 1, 12, 10, 0), 6 * 60, None);
        let times: Vec<_> = fired.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(times, vec!["12 11:00", "12 14:00"]);
    }

    #[test]
    fn a_thirty_minute_gap_is_never_due_while_a_slot_runs() {
        let t = tariff(&[
            ("00:00", "13:00", 0.27),
            ("13:00", "14:00", 0.10),
            ("14:00", "14:30", 0.27),
            ("14:30", "16:00", 0.10),
            ("16:00", "23:59", 0.27),
        ]);
        for m in 0..1440 {
            let now = local_dt(2026, 1, 12, 0, 0) + chrono::Duration::minutes(m);
            let now_min = (m % 1440) as u16;
            if let EveryWindowDue::Due(_) = every_window_due(now, None, Some(&t), 30) {
                assert!(
                    !(13 * 60..14 * 60).contains(&now_min)
                        && !(14 * 60 + 30..16 * 60).contains(&now_min),
                    "due at {now}"
                );
            }
        }
    }

    #[test]
    fn every_window_needs_a_tariff() {
        assert_eq!(
            every_window_due(local_dt(2026, 1, 12, 3, 40), None, None, 30),
            EveryWindowDue::NotDue
        );
    }

    #[test]
    fn occurrence_key_dates_the_opening_of_a_running_window() {
        let w = crate::forecast::planner::ChargeWindow {
            start_min: 23 * 60 + 30,
            end_min: 5 * 60 + 30,
            tomorrow: false,
            rate: 0.07,
        };
        let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 12).unwrap();
        assert_eq!(
            occurrence_key(&w, local_dt(2026, 1, 13, 2, 0)),
            (day, 23 * 60 + 30)
        );
        assert_eq!(
            occurrence_key(&w, local_dt(2026, 1, 12, 23, 0)),
            (day, 23 * 60 + 30)
        );
        assert_eq!(
            occurrence_key(&w, local_dt(2026, 1, 12, 23, 45)),
            (day, 23 * 60 + 30)
        );
    }

    #[test]
    fn the_once_a_day_key_is_the_window_it_fired_for() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 12).unwrap();
        let cosy = cosy_tariff();
        // In the lead before 04:00.
        assert_eq!(
            once_a_day_window_key(&cosy, local_dt(2026, 1, 12, 3, 40), 30),
            Some((day, 4 * 60))
        );
        // A catch-up inside the 04:00 window is still for 04:00, not 13:00.
        assert_eq!(
            once_a_day_window_key(&cosy, local_dt(2026, 1, 12, 4, 15), 30),
            Some((day, 4 * 60))
        );
        assert!(plan_refresh_due(
            local_dt(2026, 1, 12, 4, 15),
            None,
            Some(&cosy)
        ));
    }

    // ----- upcoming_write: the preview of the next automatic write -----

    fn date(d: u32) -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(2026, 1, d).unwrap()
    }

    fn upcoming(
        now: DateTime<Local>,
        trigger: DailyTrigger,
        tariff: &TariffConfig,
        lead: u16,
        every: bool,
        latches: UpcomingLatches,
    ) -> Option<UpcomingWrite> {
        upcoming_write(now, trigger, Some(tariff), lead, every, latches)
    }

    fn at_of(write: &Option<UpcomingWrite>) -> Option<String> {
        write
            .as_ref()
            .map(|w| w.applies_at.format("%d %H:%M").to_string())
    }

    #[test]
    fn auto_apply_at_17_06_plans_the_22_00_window_at_21_30() {
        // Issue #481: the Planner's night, written half an hour before.
        let write = upcoming(
            local_dt(2026, 1, 12, 17, 6),
            DailyTrigger::AutoApply,
            &cosy_tariff(),
            30,
            true,
            UpcomingLatches::default(),
        )
        .expect("a write is coming");
        assert_eq!(
            (write.cheap_start_min, write.cheap_end_min, write.running),
            (22 * 60, 23 * 60 + 59, false)
        );
        assert_eq!(write.applies_at.format("%d %H:%M").to_string(), "12 21:30");
    }

    #[test]
    fn once_a_day_picks_the_cheapest_window_not_the_next_one() {
        // Flux has one cheap window; its write is the next night's 01:30.
        let write = upcoming(
            local_dt(2026, 1, 12, 17, 6),
            DailyTrigger::AutoApply,
            &flux_tariff(),
            30,
            false,
            UpcomingLatches::default(),
        );
        assert_eq!(at_of(&write).as_deref(), Some("13 01:30"));
        assert_eq!(write.unwrap().cheap_start_min, 2 * 60);
    }

    #[test]
    fn the_lead_moves_the_write_and_zero_lead_writes_at_the_start() {
        let flux = flux_tariff();
        let now = local_dt(2026, 1, 12, 17, 6);
        let none = UpcomingLatches::default();
        let at = |lead, every| {
            at_of(&upcoming(
                now,
                DailyTrigger::AutoApply,
                &flux,
                lead,
                every,
                none,
            ))
        };
        assert_eq!(at(120, false).as_deref(), Some("13 00:00"));
        assert_eq!(at(0, false).as_deref(), Some("13 02:00"));
        assert_eq!(at(0, true).as_deref(), Some("13 02:00"));
        let zero = upcoming(now, DailyTrigger::AutoApply, &flux, 0, true, none).unwrap();
        assert!(zero.running, "a zero lead plans the window as it starts");
    }

    #[test]
    fn inside_the_lead_the_write_is_now() {
        let now = local_dt(2026, 1, 12, 21, 45);
        let write = upcoming(
            now,
            DailyTrigger::AutoApply,
            &cosy_tariff(),
            30,
            true,
            UpcomingLatches::default(),
        );
        assert_eq!(at_of(&write).as_deref(), Some("12 21:45"));
    }

    #[test]
    fn the_refresh_uses_its_own_lead() {
        let write = upcoming(
            local_dt(2026, 1, 12, 17, 6),
            DailyTrigger::Refresh,
            &cosy_tariff(),
            PLAN_REFRESH_LEAD_MINUTES,
            false,
            UpcomingLatches::default(),
        );
        // Once a day: the cheapest window that starts today, Cosy's 22:00
        // (the three cheap windows tie on rate, and tonight's isn't tomorrow's).
        assert_eq!(at_of(&write).as_deref(), Some("12 21:30"));
    }

    #[test]
    fn nothing_without_a_tariff() {
        assert_eq!(
            upcoming_write(
                local_dt(2026, 1, 12, 17, 6),
                DailyTrigger::AutoApply,
                None,
                30,
                true,
                UpcomingLatches::default(),
            ),
            None
        );
    }

    #[test]
    fn a_planned_window_is_not_promised_again() {
        let cosy = cosy_tariff();
        // 22:00 planned at 21:30; at 21:40 the next write is 04:00 tomorrow.
        let write = upcoming(
            local_dt(2026, 1, 12, 21, 40),
            DailyTrigger::AutoApply,
            &cosy,
            30,
            true,
            UpcomingLatches {
                last_date: None,
                last_window: Some((date(12), 22 * 60)),
            },
        );
        assert_eq!(at_of(&write).as_deref(), Some("13 03:30"));
        assert_eq!(write.unwrap().cheap_start_min, 4 * 60);
    }

    #[test]
    fn every_window_after_the_13_00_plan_waits_for_the_window_to_pass() {
        // 13:00 planned at 12:30. The gate looks at the 22:00 window only
        // once the 13:00 one has started and finished.
        let write = upcoming(
            local_dt(2026, 1, 12, 12, 45),
            DailyTrigger::AutoApply,
            &cosy_tariff(),
            30,
            true,
            UpcomingLatches {
                last_date: None,
                last_window: Some((date(12), 13 * 60)),
            },
        );
        assert_eq!(at_of(&write).as_deref(), Some("12 21:30"));
    }

    #[test]
    fn a_window_missed_while_asleep_gives_way_to_the_next() {
        let write = upcoming(
            local_dt(2026, 1, 12, 22, 30),
            DailyTrigger::AutoApply,
            &cosy_tariff(),
            30,
            true,
            UpcomingLatches::default(),
        );
        assert_eq!(at_of(&write).as_deref(), Some("13 03:30"));
        assert_eq!(write.unwrap().cheap_start_min, 4 * 60);
    }

    #[test]
    fn a_window_running_in_its_first_minutes_is_planned_now() {
        // 22:02, no plan yet: planned as a window under way (early in the hour).
        let write = upcoming(
            local_dt(2026, 1, 12, 22, 2),
            DailyTrigger::AutoApply,
            &cosy_tariff(),
            30,
            true,
            UpcomingLatches::default(),
        )
        .unwrap();
        assert!(write.running);
        assert_eq!(write.applies_at, local_dt(2026, 1, 12, 22, 2));
    }

    #[test]
    fn once_a_day_already_applied_today_waits_for_tomorrow() {
        let write = upcoming(
            local_dt(2026, 1, 12, 17, 6),
            DailyTrigger::AutoApply,
            &flux_tariff(),
            30,
            false,
            UpcomingLatches {
                last_date: Some(date(12)),
                last_window: Some((date(12), 2 * 60)),
            },
        );
        assert_eq!(at_of(&write).as_deref(), Some("13 01:30"));
    }

    #[test]
    fn a_window_planned_before_midnight_is_not_promised_after_it() {
        // Flux 02:00 planned at 01:30 on the 12th; the date has since moved
        // on but the window is the same occurrence.
        let write = upcoming(
            local_dt(2026, 1, 12, 1, 45),
            DailyTrigger::AutoApply,
            &flux_tariff(),
            30,
            false,
            UpcomingLatches {
                last_date: None,
                last_window: Some((date(12), 2 * 60)),
            },
        );
        assert_eq!(at_of(&write).as_deref(), Some("13 01:30"));
    }

    /// Run the real gates minute by minute from `from`, latching as the poll
    /// loop does: the latches at the start of each minute, and the minutes
    /// a write fired.
    fn walk_gates(
        tariff: &TariffConfig,
        trigger: DailyTrigger,
        lead: u16,
        every: bool,
        from: DateTime<Local>,
        minutes: i64,
    ) -> (Vec<UpcomingLatches>, Vec<i64>) {
        let mut states = Vec::new();
        let mut fires = Vec::new();
        let mut latches = UpcomingLatches::default();
        for m in 0..minutes {
            let now = from + chrono::Duration::minutes(m);
            states.push(latches);
            if every {
                match every_window_due(now, latches.last_window, Some(tariff), lead) {
                    EveryWindowDue::Due(key) | EveryWindowDue::DueRunning(key) => {
                        latches.last_window = Some(key);
                        fires.push(m);
                    }
                    EveryWindowDue::Missed(key) => latches.last_window = Some(key),
                    EveryWindowDue::NotDue => {}
                }
            } else if let OnceADayGate::Due(key) = once_a_day_gate(
                trigger,
                now,
                latches.last_date,
                latches.last_window,
                Some(tariff),
                lead,
            ) {
                latches = UpcomingLatches {
                    last_date: Some(now.date_naive()),
                    last_window: key,
                };
                fires.push(m);
            }
        }
        (states, fires)
    }

    #[test]
    fn the_preview_agrees_with_the_gate_across_two_days() {
        let start = local_dt(2026, 1, 12, 0, 0);
        let minutes = 4 * 1440;
        let checked = 2 * 1440;
        for (name, tariff) in [("cosy", cosy_tariff()), ("flux", flux_tariff())] {
            for (trigger, lead) in [
                (DailyTrigger::AutoApply, 30),
                (DailyTrigger::AutoApply, 0),
                (DailyTrigger::AutoApply, 90),
                (DailyTrigger::Refresh, PLAN_REFRESH_LEAD_MINUTES),
            ] {
                for every in [false, true] {
                    let (states, fires) = walk_gates(&tariff, trigger, lead, every, start, minutes);
                    // A sweep of the two days, and every minute around each
                    // write, which is where a preview would be wrong.
                    let mut probes: Vec<i64> = (0..checked).step_by(37).collect();
                    for fire in fires.iter().copied().filter(|f| *f < checked) {
                        probes.extend((fire - 2..=fire + 2).filter(|m| *m >= 0));
                    }
                    for m in probes {
                        let now = start + chrono::Duration::minutes(m);
                        let expected = fires
                            .iter()
                            .copied()
                            .find(|fire| *fire >= m)
                            .map(|fire| start + chrono::Duration::minutes(fire));
                        let got = upcoming_write(
                            now,
                            trigger,
                            Some(&tariff),
                            lead,
                            every,
                            states[m as usize],
                        )
                        .map(|w| w.applies_at);
                        assert_eq!(
                            got, expected,
                            "{name} {trigger:?} lead {lead} every {every} at {now}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_once_a_day_gate_is_due_exactly_when_the_write_would_be() {
        // What the Adaptive warning relies on (the poll loop warns only when
        // the gate says Due): inside the lead and not yet applied; never once
        // today's apply has happened, mid-afternoon, or without a tariff.
        let flux = flux_tariff();
        let day = local_dt(2026, 8, 31, 1, 40); // 20 min before 02:00
        let afternoon = local_dt(2026, 8, 31, 15, 0);
        let early = local_dt(2026, 8, 31, 0, 30);
        let due = |trigger, now, last_date, tariff: Option<&TariffConfig>, lead| {
            matches!(
                once_a_day_gate(trigger, now, last_date, None, tariff, lead),
                OnceADayGate::Due(_)
            )
        };
        for trigger in [DailyTrigger::AutoApply, DailyTrigger::Refresh] {
            assert!(due(trigger, day, None, Some(&flux), 30), "{trigger:?}");
            assert!(
                !due(trigger, day, Some(day.date_naive()), Some(&flux), 30),
                "{trigger:?}: already applied today"
            );
            assert!(
                !due(trigger, afternoon, None, Some(&flux), 30),
                "{trigger:?}"
            );
            assert!(!due(trigger, day, None, None, 30), "{trigger:?}: no tariff");
        }
        // The auto-apply follows the user's lead; the refresh has its own.
        assert!(!due(DailyTrigger::AutoApply, early, None, Some(&flux), 30));
        assert!(due(DailyTrigger::AutoApply, early, None, Some(&flux), 120));
        assert!(!due(DailyTrigger::Refresh, early, None, Some(&flux), 120));
    }
}
