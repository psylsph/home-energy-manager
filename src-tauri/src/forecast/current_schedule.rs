//! What-if SOC projection under the inverter's CURRENTLY configured
//! schedule (issue #297).
//!
//! The Phase-1 projection ([`crate::forecast::simulate`]) models pure Eco
//! behaviour — no timed windows at all — and the planner's
//! `with_charge_series` models the *recommended* slot being adopted.
//! Neither answers "what happens tonight if I change nothing?". This
//! module re-runs the same eco simulation with the snapshot's enabled
//! charge/discharge slots injected as timed windows: charge slots drive
//! the battery towards their target SOC at the configured charge rate;
//! discharge slots drain towards their floor at the configured discharge
//! rate.
//!
//! Modelling notes:
//! - Charge windows take priority when they overlap a discharge window
//!   (the inverter cannot charge and export-discharge the same hour).
//! - A charge slot stops injecting once the running SOC reaches the
//!   slot's target, matching the inverter's behaviour.
//! - A discharge slot's floor (its per-slot target SOC, or the battery
//!   reserve when unset — the decoder stamps an effective value into
//!   every enabled slot) also bounds household drain for that hour,
//!   because the underlying per-hour simulation is given the raised
//!   floor. Household demand outside slot hours keeps draining to the
//!   global reserve as in Eco.

use crate::forecast::simulate::{
    simulate_battery_segment, SimHourInput, SimHourResult, SimulationParams,
};
use crate::forecast::time_windows::{
    split_hour_segments, window_overlap_hours as absolute_window_overlap_hours,
    window_overlap_segments as absolute_window_overlap_segments,
};
use crate::inverter::model::{InverterSnapshot, ScheduleSlot};

/// One timed window: an enabled inverter slot, resolved to wall-clock
/// minutes and kW.
#[derive(Debug, Clone, PartialEq)]
pub struct ScheduledWindow {
    /// Window start, minutes of day (0..=1439).
    pub start_min: u16,
    /// Window end, minutes of day (0..=1439). `<= start_min` means the
    /// slot wraps midnight (e.g. 23:30–06:00).
    pub end_min: u16,
    /// Power limit in kW while the window is active (AC side).
    pub rate_kw: f64,
    /// SOC the window drives towards, %: a charge slot stops at this
    /// target; a discharge slot stops at this floor.
    pub target_soc_pct: f64,
}

/// The snapshot's effective schedule, split by direction.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CurrentSchedule {
    pub charge_windows: Vec<ScheduledWindow>,
    pub discharge_windows: Vec<ScheduledWindow>,
}

impl CurrentSchedule {
    /// Extract the enabled slots from the snapshot, gated on the
    /// inverter's timed-charge / timed-export arm flags — a slot the
    /// inverter will not honour must not shape the projection. The rate
    /// limits are the model-aware values from
    /// [`crate::forecast::battery_rate_limits_kw`] (the rate a slot
    /// actually charges/discharges at).
    pub fn from_snapshot(
        snapshot: &InverterSnapshot,
        charge_limit_kw: f64,
        discharge_limit_kw: f64,
    ) -> Self {
        let mut schedule = Self::default();
        // A Gateway's schedule is its own copy and never reaches the AIO
        // (issue #428): it is shown, never forecast from (issue #519).
        if !snapshot.device_type.battery_controls_reach_battery() {
            return schedule;
        }
        let usable = |kw: f64| kw.is_finite() && kw > 0.0;
        if snapshot.enable_charge && usable(charge_limit_kw) {
            for slot in snapshot.charge_slots.iter().filter(|s| s.enabled) {
                schedule.charge_windows.push(ScheduledWindow {
                    start_min: u16::from(slot.start_hour) * 60 + u16::from(slot.start_minute),
                    end_min: u16::from(slot.end_hour) * 60 + u16::from(slot.end_minute),
                    rate_kw: charge_limit_kw,
                    target_soc_pct: f64::from(slot.target_soc).clamp(0.0, 100.0),
                });
            }
        }
        if snapshot.enable_discharge && usable(discharge_limit_kw) {
            for slot in snapshot.discharge_slots.iter().filter(|s| s.enabled) {
                schedule.discharge_windows.push(ScheduledWindow {
                    start_min: u16::from(slot.start_hour) * 60 + u16::from(slot.start_minute),
                    end_min: u16::from(slot.end_hour) * 60 + u16::from(slot.end_minute),
                    rate_kw: discharge_limit_kw,
                    target_soc_pct: f64::from(slot.target_soc).clamp(0.0, 100.0),
                });
            }
        }
        schedule
    }

    /// Add HEM's own Timed Export windows (`slots`, the enabled ones):
    /// outside them HEM leaves the inverter in Eco with its slots cleared, so
    /// the snapshot alone doesn't show the export coming. A window the
    /// inverter already has (inside one) isn't added twice.
    pub fn add_timed_export(&mut self, slots: &[ScheduleSlot], discharge_limit_kw: f64) {
        if !(discharge_limit_kw.is_finite() && discharge_limit_kw > 0.0) {
            return;
        }
        for slot in slots.iter().filter(|s| s.enabled) {
            let window = ScheduledWindow {
                start_min: u16::from(slot.start_hour) * 60 + u16::from(slot.start_minute),
                end_min: u16::from(slot.end_hour) * 60 + u16::from(slot.end_minute),
                rate_kw: discharge_limit_kw,
                target_soc_pct: f64::from(slot.target_soc).clamp(0.0, 100.0),
            };
            if !self.discharge_windows.contains(&window) {
                self.discharge_windows.push(window);
            }
        }
    }

    /// On firmware that ignores Minimum SOC (issue #541) the inverter would
    /// export past a slot's floor to the Battery Cutoff, so HEM ends its own
    /// exports at Minimum SOC or the cutoff, whichever is higher
    /// ([`InverterSnapshot::export_stop_reserve`]): its Timed Export
    /// (`inverter::timed_export_floor`) and its bookings
    /// (`inverter::export_once::floor_watch`). The slots can't tell HEM's
    /// export from one armed elsewhere (Agile, Cosy, the GivEnergy portal),
    /// which HEM doesn't end, so those show the same floor: the decoder
    /// already gives every Gen 1 slot Minimum SOC as its floor. Call after
    /// [`Self::add_timed_export`].
    pub fn stop_exports_where_hem_ends_them(&mut self, snapshot: &InverterSnapshot) {
        if !snapshot.supports_battery_cutoff {
            return;
        }
        let stop = f64::from(snapshot.export_stop_reserve());
        for window in &mut self.discharge_windows {
            window.target_soc_pct = stop;
        }
    }

    /// True when no slot would run — the projection must then be
    /// omitted (it would duplicate the Eco line).
    pub fn is_empty(&self) -> bool {
        self.charge_windows.is_empty() && self.discharge_windows.is_empty()
    }
}

/// Fraction of an hour (0.0–1.0) the hour bucket starting at `timestamp`
/// spends inside `window`. Midnight-wrapping windows are handled by
/// splitting them at 24:00.
fn window_overlap_hours(timestamp: i64, window: &ScheduledWindow) -> f64 {
    absolute_window_overlap_hours(timestamp, window.start_min, window.end_min, &chrono::Local)
}

fn window_overlap_segments(timestamp: i64, window: &ScheduledWindow) -> Vec<(f64, f64)> {
    absolute_window_overlap_segments(timestamp, window.start_min, window.end_min, &chrono::Local)
}

/// Run the eco simulation with the schedule's timed windows applied to
/// every occurrence across the horizon. Returns `(timestamp, SOC at the
/// end of the hour)` pairs, ascending — empty when the parameters are
/// invalid (no capacity, unknown rates, out-of-range start SOC) or the
/// hour series is empty.
pub fn simulate_current_schedule(
    hours: &[SimHourInput],
    params: &SimulationParams,
    schedule: &CurrentSchedule,
) -> Vec<(i64, f64)> {
    if schedule.is_empty() || hours.is_empty() {
        return Vec::new();
    }
    let eta_c = params.charge_efficiency.clamp(0.01, 1.0);
    let eta_d = params.discharge_efficiency.clamp(0.01, 1.0);
    let capacity = params.capacity_kwh;
    // The window injections depend on the RUNNING SOC (a charge slot
    // must stop at its target; a discharge slot at its floor), so the
    // hours are simulated one at a time, chaining the end SOC forward.
    // `simulate_battery` is memoryless apart from the start SOC, so this
    // produces exactly the sequential trajectory.
    let mut soc = params.start_soc_pct;
    let mut out = Vec::with_capacity(hours.len());
    for hour in hours {
        // Charge windows take priority: the inverter cannot charge and
        // export-discharge the same hour. On multiple overlapping windows
        // the longest-overlap one wins (a tie is arbitrary but stable).
        let charge = schedule
            .charge_windows
            .iter()
            .map(|w| (w, window_overlap_hours(hour.timestamp, w)))
            .filter(|(_, ov)| *ov > 0.0)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(w, _)| w);
        let discharge = if charge.is_none() {
            schedule
                .discharge_windows
                .iter()
                .map(|w| (w, window_overlap_hours(hour.timestamp, w)))
                .filter(|(_, ov)| *ov > 0.0)
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(w, _)| w)
        } else {
            None
        };

        let active = charge
            .map(|w| window_overlap_segments(hour.timestamp, w))
            .or_else(|| discharge.map(|w| window_overlap_segments(hour.timestamp, w)))
            .unwrap_or_default();
        let segments = split_hour_segments(&active);
        let mut combined = SimHourResult {
            timestamp: hour.timestamp,
            soc_pct: soc,
            import_kwh: 0.0,
            export_kwh: 0.0,
            charge_kwh: 0.0,
            discharge_kwh: 0.0,
        };
        for (start, end, inside) in segments {
            // Each part free or wholly held (`held_parts`), so a
            // dispatch hold is never applied twice.
            for (mut segment_hour, fraction) in hour.held_parts(end - start) {
                let mut segment_params = SimulationParams {
                    start_soc_pct: soc,
                    ..*params
                };
                if inside {
                    if let Some(w) = charge {
                        // Grid charge for this segment, capped by the AC energy
                        // that still fits between the running SOC and target.
                        let room_ac = (w.target_soc_pct - soc).max(0.0) / 100.0 * capacity / eta_c;
                        let charge_ac = (w.rate_kw * fraction).min(room_ac);
                        // The slot holds the battery instead of discharging for
                        // household load; grid supply is represented as extra
                        // solar for this segment only.
                        let unmet_load = hour.net_load_kwh();
                        segment_hour.solar_kwh += charge_ac + unmet_load * fraction;
                    } else if let Some(w) = discharge {
                        // The slot floor also bounds household drain while
                        // Timed Export is active. Its export is represented as
                        // additional virtual load for this segment only.
                        segment_params.reserve_soc_pct =
                            segment_params.reserve_soc_pct.max(w.target_soc_pct);
                        let available_ac =
                            (soc - w.target_soc_pct).max(0.0) / 100.0 * capacity * eta_d;
                        // A dispatch hold pauses the export for its share.
                        let export_ac = (w.rate_kw * fraction * segment_hour.discharge_share())
                            .min(available_ac);
                        segment_hour.solar_kwh -= export_ac;
                    }
                }
                let Some(res) = simulate_battery_segment(segment_hour, &segment_params, fraction)
                else {
                    // Invalid parameters (no capacity / unknown rates / bad
                    // start SOC) — the caller gets no projection, matching the
                    // API's degradation path.
                    return Vec::new();
                };
                soc = res.soc_pct;
                combined.soc_pct = res.soc_pct;
                combined.import_kwh += res.import_kwh;
                combined.export_kwh += res.export_kwh;
                combined.charge_kwh += res.charge_kwh;
                combined.discharge_kwh += res.discharge_kwh;
            }
        }
        out.push((hour.timestamp, combined.soc_pct));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forecast::simulate::simulate_battery;
    use crate::inverter::model::{InverterSnapshot, ScheduleSlot};
    use chrono::TimeZone;

    fn params() -> SimulationParams {
        SimulationParams {
            capacity_kwh: 10.0,
            start_soc_pct: 30.0,
            reserve_soc_pct: 10.0,
            max_charge_kw: 3.0,
            max_discharge_kw: 3.0,
            charge_efficiency: 0.9,
            discharge_efficiency: 0.95,
        }
    }

    fn slot(start_h: u8, start_m: u8, end_h: u8, end_m: u8, target: u8) -> ScheduleSlot {
        ScheduleSlot {
            enabled: true,
            start_hour: start_h,
            start_minute: start_m,
            end_hour: end_h,
            end_minute: end_m,
            target_soc: target,
        }
    }

    fn schedule_snapshot(
        enable_charge: bool,
        enable_discharge: bool,
        charge: [ScheduleSlot; 10],
        discharge: [ScheduleSlot; 10],
    ) -> InverterSnapshot {
        InverterSnapshot {
            enable_charge,
            enable_discharge,
            charge_slots: charge,
            discharge_slots: discharge,
            ..Default::default()
        }
    }

    fn disabled_slot() -> ScheduleSlot {
        ScheduleSlot {
            enabled: false,
            start_hour: 1,
            start_minute: 0,
            end_hour: 2,
            end_minute: 0,
            target_soc: 100,
        }
    }

    fn all_disabled() -> [ScheduleSlot; 10] {
        std::array::from_fn(|_| ScheduleSlot::default())
    }

    fn hour_series(day_start_ts: i64, hours: usize, solar: f64, cons: f64) -> Vec<SimHourInput> {
        (0..hours)
            .map(|h| SimHourInput {
                timestamp: day_start_ts + h as i64 * 3600,
                solar_kwh: solar,
                consumption_kwh: cons,
                ..Default::default()
            })
            .collect()
    }

    // --- HEM's Timed Export (issue #472 review) -------------------------

    #[test]
    fn timed_export_slots_add_discharge_windows_once() {
        let slot = |enabled, start_hour| ScheduleSlot {
            enabled,
            start_hour,
            start_minute: 0,
            end_hour: start_hour + 1,
            end_minute: 0,
            target_soc: 20,
        };
        let mut schedule = CurrentSchedule::default();
        schedule.add_timed_export(&[slot(true, 18), slot(false, 20), slot(true, 18)], 2.5);
        assert_eq!(
            schedule.discharge_windows,
            vec![ScheduledWindow {
                start_min: 18 * 60,
                end_min: 19 * 60,
                rate_kw: 2.5,
                target_soc_pct: 20.0
            }],
            "disabled slots skipped, a window already there not added twice"
        );
        // No usable rate, nothing to export at.
        let mut none = CurrentSchedule::default();
        none.add_timed_export(&[slot(true, 18)], 0.0);
        assert!(none.is_empty());
    }

    // --- from_snapshot gating -------------------------------------------

    #[test]
    fn enabled_charge_slot_becomes_a_charge_window() {
        let mut charge = all_disabled();
        charge[0] = slot(2, 0, 5, 0, 65);
        let snap = schedule_snapshot(true, false, charge, all_disabled());
        let schedule = CurrentSchedule::from_snapshot(&snap, 3.0, 3.0);
        assert_eq!(
            schedule.charge_windows,
            vec![ScheduledWindow {
                start_min: 120,
                end_min: 300,
                rate_kw: 3.0,
                target_soc_pct: 65.0,
            }]
        );
        assert!(schedule.discharge_windows.is_empty());
        assert!(!schedule.is_empty());
    }

    #[test]
    fn hem_ends_an_export_at_the_higher_of_minimum_soc_and_the_cutoff() {
        // Issue #541: on 4xx firmware the slot's own floor means nothing to
        // the inverter; HEM ends the export at Minimum SOC or the cutoff,
        // whichever is higher.
        let floors = |supports: bool, reserve: u8, cutoff: Option<u8>| {
            let mut discharge = all_disabled();
            discharge[0] = slot(16, 30, 18, 0, reserve);
            let mut snap = schedule_snapshot(false, true, all_disabled(), discharge);
            snap.supports_battery_cutoff = supports;
            snap.battery_reserve = reserve;
            snap.battery_cutoff = cutoff;
            let mut schedule = CurrentSchedule::from_snapshot(&snap, 3.0, 2.5);
            schedule.add_timed_export(&[slot(19, 0, 20, 0, 10)], 2.5);
            schedule.stop_exports_where_hem_ends_them(&snap);
            schedule
                .discharge_windows
                .iter()
                .map(|w| w.target_soc_pct)
                .collect::<Vec<_>>()
        };
        assert_eq!(floors(true, 20, Some(4)), vec![20.0, 20.0]);
        assert_eq!(floors(true, 4, Some(16)), vec![16.0, 16.0]);
        assert_eq!(floors(true, 20, None), vec![20.0, 20.0]);
        // Firmware that honours the slot's floor keeps it.
        assert_eq!(floors(false, 20, Some(30)), vec![20.0, 10.0]);
    }

    #[test]
    fn enabled_discharge_slot_becomes_a_discharge_window() {
        let mut discharge = all_disabled();
        discharge[0] = slot(16, 30, 18, 0, 20);
        let snap = schedule_snapshot(false, true, all_disabled(), discharge);
        let schedule = CurrentSchedule::from_snapshot(&snap, 3.0, 2.5);
        assert_eq!(
            schedule.discharge_windows,
            vec![ScheduledWindow {
                start_min: 990,
                end_min: 1080,
                rate_kw: 2.5,
                target_soc_pct: 20.0,
            }]
        );
        assert!(schedule.charge_windows.is_empty());
    }

    #[test]
    fn disabled_slots_and_unset_flags_are_ignored() {
        let mut charge = all_disabled();
        charge[0] = slot(2, 0, 5, 0, 65);
        charge[1] = disabled_slot();
        let mut discharge = all_disabled();
        discharge[0] = slot(16, 0, 18, 0, 20);
        // Charge flag off: the charge slot must not run.
        let snap = schedule_snapshot(false, true, charge.clone(), discharge.clone());
        let schedule = CurrentSchedule::from_snapshot(&snap, 3.0, 3.0);
        assert!(schedule.charge_windows.is_empty());
        assert_eq!(schedule.discharge_windows.len(), 1);
        // Discharge flag off: the discharge slot must not run either.
        let snap = schedule_snapshot(true, false, charge, discharge);
        let schedule = CurrentSchedule::from_snapshot(&snap, 3.0, 3.0);
        assert_eq!(schedule.charge_windows.len(), 1);
        assert!(schedule.discharge_windows.is_empty());
    }

    #[test]
    fn snapshot_without_any_slots_is_empty() {
        let snap = schedule_snapshot(true, true, all_disabled(), all_disabled());
        assert!(CurrentSchedule::from_snapshot(&snap, 3.0, 3.0).is_empty());
    }

    #[test]
    fn unknown_rate_registers_yield_no_windows() {
        // A 0 rate limit means "unknown/unset" (optional AC-config block
        // reads zero) — the same convention battery_rate_limits_kw uses.
        // There is no honest rate to simulate, so no windows either.
        let mut charge = all_disabled();
        charge[0] = slot(2, 0, 5, 0, 65);
        let mut discharge = all_disabled();
        discharge[0] = slot(16, 0, 18, 0, 20);
        let snap = schedule_snapshot(true, true, charge, discharge);
        assert!(CurrentSchedule::from_snapshot(&snap, 0.0, 0.0).is_empty());
        assert!(CurrentSchedule::from_snapshot(&snap, f64::NAN, 3.0)
            .charge_windows
            .is_empty());
    }

    #[test]
    fn multiple_enabled_slots_all_become_windows() {
        let mut charge = all_disabled();
        charge[0] = slot(2, 0, 5, 0, 65);
        charge[3] = slot(23, 30, 6, 0, 100);
        let mut discharge = all_disabled();
        discharge[1] = slot(16, 30, 18, 0, 20);
        discharge[2] = slot(21, 0, 22, 0, 40);
        let snap = schedule_snapshot(true, true, charge, discharge);
        let schedule = CurrentSchedule::from_snapshot(&snap, 3.0, 2.5);
        assert_eq!(schedule.charge_windows.len(), 2);
        assert_eq!(schedule.discharge_windows.len(), 2);
        assert_eq!(schedule.charge_windows[1].start_min, 23 * 60 + 30);
        assert_eq!(schedule.discharge_windows[1].end_min, 22 * 60);
    }

    // --- simulation ------------------------------------------------------

    #[test]
    fn empty_schedule_simulates_nothing() {
        let out = simulate_current_schedule(
            &hour_series(0, 3, 0.0, 0.5),
            &params(),
            &CurrentSchedule::default(),
        );
        assert!(out.is_empty());
    }

    #[test]
    fn invalid_params_simulate_nothing() {
        let schedule = CurrentSchedule {
            charge_windows: vec![ScheduledWindow {
                start_min: 0,
                end_min: 300,
                rate_kw: 3.0,
                target_soc_pct: 65.0,
            }],
            discharge_windows: Vec::new(),
        };
        let mut p = params();
        p.capacity_kwh = 0.0;
        let out = simulate_current_schedule(&hour_series(0, 3, 0.0, 0.5), &p, &schedule);
        assert!(out.is_empty());
    }

    #[test]
    fn charge_slot_stops_at_target_not_full() {
        // 10 kWh pack at 30%, slot 00:00–05:00 charging at 3 kW to 65%.
        // Hour 1 charges the full 3 kW (2.7 kWh stored → 57%); hour 2
        // tops up the remaining 8 pp; hours 3–5 hold at exactly 65%.
        let day = chrono::Local
            .with_ymd_and_hms(2025, 6, 15, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let schedule = CurrentSchedule {
            charge_windows: vec![ScheduledWindow {
                start_min: 0,
                end_min: 300,
                rate_kw: 3.0,
                target_soc_pct: 65.0,
            }],
            discharge_windows: Vec::new(),
        };
        let out = simulate_current_schedule(&hour_series(day, 8, 0.0, 0.0), &params(), &schedule);
        assert_eq!(out.len(), 8);
        assert!((out[0].1 - 57.0).abs() < 1e-6, "hour 1 = {}", out[0].1);
        assert!((out[1].1 - 65.0).abs() < 1e-6, "hour 2 = {}", out[1].1);
        for (ts, soc) in out.iter().skip(2) {
            assert!(
                (soc - 65.0).abs() < 1e-6,
                "hour {} must hold 65%, got {soc}",
                (ts - day) / 3600
            );
        }
    }

    #[test]
    fn discharge_slot_drains_to_floor_not_reserve() {
        // 10 kWh pack at 80%, reserve 10%, slot 00:00–03:00 exporting at
        // 2 kW down to a 30% floor (above the reserve). The pack must
        // bottom out at exactly 30% at the slot's end — not the 10%
        // reserve the Eco projection would drain to — and once the slot
        // ends, Eco household drain resumes toward the reserve.
        let day = chrono::Local
            .with_ymd_and_hms(2025, 6, 15, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let mut p = params();
        p.start_soc_pct = 80.0;
        let schedule = CurrentSchedule {
            charge_windows: Vec::new(),
            discharge_windows: vec![ScheduledWindow {
                start_min: 0,
                end_min: 180,
                rate_kw: 2.0,
                target_soc_pct: 30.0,
            }],
        };
        // 0.2 kWh/h household load on top of the export drain.
        let out = simulate_current_schedule(&hour_series(day, 6, 0.0, 0.2), &p, &schedule);
        assert_eq!(out.len(), 6);
        for (ts, soc) in out.iter().take(3) {
            assert!(
                *soc >= 30.0 - 1e-6,
                "slot hour {} below slot floor: {soc}",
                (ts - day) / 3600
            );
        }
        assert!(
            (out[2].1 - 30.0).abs() < 1e-6,
            "slot must end at the 30% floor, got {}",
            out[2].1
        );
        assert!(
            out[3].1 < 30.0,
            "after the slot Eco drain must resume, got {}",
            out[3].1
        );
        assert!(
            out[5].1 > p.reserve_soc_pct,
            "must not hit the reserve within the horizon, got {}",
            out[5].1
        );
    }

    #[test]
    fn charge_target_caps_grid_charge_then_eco_resumes() {
        // Slot 00:00–02:00 charging at 1 kW to a 40% target: hour 1
        // charges 0.9 kWh stored (30→39%), hour 2 tops up the last 1 pp
        // and holds there; once the slot ends, Eco behaviour (including
        // solar surplus charging) resumes freely.
        let day = chrono::Local
            .with_ymd_and_hms(2025, 6, 15, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let schedule = CurrentSchedule {
            charge_windows: vec![ScheduledWindow {
                start_min: 0,
                end_min: 120,
                rate_kw: 1.0,
                target_soc_pct: 40.0,
            }],
            discharge_windows: Vec::new(),
        };
        // 2 kWh/h surplus from 08:00 would fill the pack by Eco anyway —
        // only the in-slot grid charge must respect the target.
        let mut hours = hour_series(day, 10, 0.0, 0.0);
        for h in hours.iter_mut().skip(8) {
            h.solar_kwh = 2.0;
        }
        let out = simulate_current_schedule(&hours, &params(), &schedule);
        assert!((out[0].1 - 39.0).abs() < 1e-6, "hour 1 = {}", out[0].1);
        assert!((out[1].1 - 40.0).abs() < 1e-6, "hour 2 = {}", out[1].1);
        for (_, soc) in out.iter().skip(2).take(6) {
            assert!(
                (soc - 40.0).abs() < 1e-6,
                "target must hold between hours 3–8, got {soc}"
            );
        }
        // Eco resumes after the slot and surplus fills the rest.
        assert!(out[9].1 > 40.0);
    }

    #[test]
    fn charge_slot_holds_when_soc_already_above_target() {
        // Battery at 80% but the slot targets 65%: the inverter neither
        // charges nor discharges during its slot — it holds, grid serves
        // the house — and only Eco household drain resumes after the
        // slot ends.
        let day = chrono::Local
            .with_ymd_and_hms(2025, 6, 15, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let mut p = params();
        p.start_soc_pct = 80.0;
        let schedule = CurrentSchedule {
            charge_windows: vec![ScheduledWindow {
                start_min: 0,
                end_min: 120,
                rate_kw: 3.0,
                target_soc_pct: 65.0,
            }],
            discharge_windows: Vec::new(),
        };
        let out = simulate_current_schedule(&hour_series(day, 5, 0.0, 0.3), &p, &schedule);
        for (_, soc) in out.iter().take(2) {
            assert!(
                (soc - 80.0).abs() < 1e-6,
                "slot hours must hold 80%, got {soc}"
            );
        }
        assert!(
            out[2].1 < 80.0,
            "after the slot Eco drain resumes, got {}",
            out[2].1
        );
    }

    #[test]
    fn partial_hour_overlap_charges_fraction_of_the_hour() {
        // Slot 00:30–02:30 covers half of the 00:00 bucket, all of the
        // 01:00 bucket, half of the 02:00 bucket: the grid charge must
        // scale with the overlap (3 kW × 0.5 h = 1.5 kWh AC → +1.35 kWh
        // stored per partial hour; the fully-covered hour tops up to the
        // target and stays there).
        let day = chrono::Local
            .with_ymd_and_hms(2025, 6, 15, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let schedule = CurrentSchedule {
            charge_windows: vec![ScheduledWindow {
                start_min: 30,
                end_min: 150,
                rate_kw: 3.0,
                target_soc_pct: 65.0,
            }],
            discharge_windows: Vec::new(),
        };
        let out = simulate_current_schedule(&hour_series(day, 3, 0.0, 0.0), &params(), &schedule);
        assert!((out[0].1 - 43.5).abs() < 1e-6, "hour 1 = {}", out[0].1);
        assert!((out[1].1 - 65.0).abs() < 1e-6, "hour 2 = {}", out[1].1);
        assert!((out[2].1 - 65.0).abs() < 1e-6, "hour 3 = {}", out[2].1);
    }

    #[test]
    fn partial_charge_overlap_keeps_outside_household_load_in_eco_balance() {
        // The 00:30–01:00 charge slot covers only the second half of the
        // bucket. The first half must still run Eco and discharge to serve
        // the home; only the second half gets grid charge. Compare the
        // hourly projection with the equivalent two explicit half-hour
        // steps so a partial overlap cannot make the first half disappear.
        let day = chrono::Local
            .with_ymd_and_hms(2025, 6, 15, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let schedule = CurrentSchedule {
            charge_windows: vec![ScheduledWindow {
                start_min: 30,
                end_min: 60,
                rate_kw: 3.0,
                target_soc_pct: 65.0,
            }],
            discharge_windows: Vec::new(),
        };
        let hour = SimHourInput {
            timestamp: day,
            solar_kwh: 0.0,
            consumption_kwh: 2.0,
            ..Default::default()
        };
        let out = simulate_current_schedule(&[hour], &params(), &schedule);

        let mut half_params = params();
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
        let second_params = SimulationParams {
            start_soc_pct: first.soc_pct,
            ..half_params
        };
        let second = simulate_battery(
            &[SimHourInput {
                timestamp: day + 1800,
                solar_kwh: 2.5,
                consumption_kwh: 1.0,
                ..Default::default()
            }],
            &second_params,
        )
        .hours[0];

        assert_eq!(out.len(), 1);
        assert!(
            (out[0].1 - second.soc_pct).abs() < 1e-9,
            "partial-slot hour must match explicit half-hour steps: {} vs {}",
            out[0].1,
            second.soc_pct
        );
    }

    #[test]
    fn discharge_floor_below_reserve_clamps_to_reserve() {
        // A discharge slot targeting below the battery reserve is
        // nonsensical (the inverter never discharges past the reserve
        // anyway) — the effective floor must clamp to the reserve.
        let day = chrono::Local
            .with_ymd_and_hms(2025, 6, 15, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let mut p = params();
        p.start_soc_pct = 60.0;
        let schedule = CurrentSchedule {
            charge_windows: Vec::new(),
            discharge_windows: vec![ScheduledWindow {
                start_min: 0,
                end_min: 1440,
                rate_kw: 3.0,
                target_soc_pct: 5.0,
            }],
        };
        let out = simulate_current_schedule(&hour_series(day, 8, 0.0, 0.5), &p, &schedule);
        let min_soc = out
            .iter()
            .map(|(_, soc)| *soc)
            .fold(f64::INFINITY, f64::min);
        assert!(
            (min_soc - p.reserve_soc_pct).abs() < 1e-6,
            "must bottom out at the 10% reserve, got {min_soc}"
        );
    }

    #[test]
    fn wrapping_slot_overlaps_after_midnight() {
        // 23:30–06:00 slot: the 01:00 hour must be fully inside it, the
        // 07:00 hour fully outside.
        let day = chrono::Local
            .with_ymd_and_hms(2025, 6, 15, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let window = ScheduledWindow {
            start_min: 23 * 60 + 30,
            end_min: 6 * 60,
            rate_kw: 3.0,
            target_soc_pct: 65.0,
        };
        let at = |h: u32| window_overlap_hours(day + i64::from(h) * 3600, &window);
        assert!((at(23) - 0.5).abs() < 1e-9, "23:00 overlap = {}", at(23));
        assert!((at(1) - 1.0).abs() < 1e-9, "01:00 overlap = {}", at(1));
        assert!((at(6) - 0.0).abs() < 1e-9, "06:00 overlap = {}", at(6));
        assert!(window_overlap_hours(day + 3600, &window) > 0.0);
    }

    #[test]
    fn charge_priority_when_slots_overlap() {
        // A charge and a discharge window covering the same hour: the
        // inverter charges; the projection must not do both.
        let day = chrono::Local
            .with_ymd_and_hms(2025, 6, 15, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let schedule = CurrentSchedule {
            charge_windows: vec![ScheduledWindow {
                start_min: 0,
                end_min: 120,
                rate_kw: 3.0,
                target_soc_pct: 65.0,
            }],
            discharge_windows: vec![ScheduledWindow {
                start_min: 0,
                end_min: 120,
                rate_kw: 3.0,
                target_soc_pct: 10.0,
            }],
        };
        let out = simulate_current_schedule(&hour_series(day, 2, 0.0, 0.0), &params(), &schedule);
        // Hour 1 must be a charge hour (SOC rises), never a net drain.
        assert!(out[0].1 > params().start_soc_pct, "hour 1 = {}", out[0].1);
    }

    #[test]
    fn sim_degrades_to_eco_outside_windows() {
        // Outside slot hours the projection must equal the plain Eco
        // simulation hour-for-hour: the schedule line only diverges
        // where a window is active.
        let day = chrono::Local
            .with_ymd_and_hms(2025, 6, 15, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let schedule = CurrentSchedule {
            charge_windows: vec![ScheduledWindow {
                start_min: 300,
                end_min: 360,
                rate_kw: 3.0,
                target_soc_pct: 65.0,
            }],
            discharge_windows: Vec::new(),
        };
        let hours = hour_series(day, 4, 0.0, 0.5);
        let out = simulate_current_schedule(&hours, &params(), &schedule);
        let eco = simulate_battery(&hours, &params());
        for (i, h) in eco.hours.iter().enumerate().take(3) {
            assert!(
                (out[i].1 - h.soc_pct).abs() < 1e-9,
                "hour {i} diverges: schedule {} vs eco {}",
                out[i].1,
                h.soc_pct
            );
        }
    }

    // ---- planned car charging (issue #406) ----

    fn car_day() -> i64 {
        chrono::Local
            .with_ymd_and_hms(2025, 6, 15, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp()
    }

    fn two_hours(day: i64, ev: f64) -> Vec<SimHourInput> {
        (0..2)
            .map(|h| SimHourInput {
                timestamp: day + h * 3600,
                solar_kwh: 0.0,
                consumption_kwh: 0.5,
                ev_kwh: ev,
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn a_charge_slot_covers_the_car_from_the_grid_and_eco_does_not() {
        let day = car_day();
        let schedule = CurrentSchedule {
            charge_windows: vec![ScheduledWindow {
                start_min: 0,
                end_min: 60,
                rate_kw: 3.0,
                target_soc_pct: 100.0,
            }],
            discharge_windows: Vec::new(),
        };
        let without = simulate_current_schedule(&two_hours(day, 0.0), &params(), &schedule);
        let with = simulate_current_schedule(&two_hours(day, 2.0), &params(), &schedule);
        assert!(
            (with[0].1 - without[0].1).abs() < 1e-9,
            "inside the slot the car runs from the grid: {} vs {}",
            with[0].1,
            without[0].1
        );
        assert!(
            with[1].1 < without[1].1 - 1.0,
            "after the slot the battery covers the car: {} vs {}",
            with[1].1,
            without[1].1
        );
    }

    #[test]
    fn a_discharge_slot_exports_nothing_while_a_dispatch_holds_the_battery() {
        let day = car_day();
        let schedule = CurrentSchedule {
            charge_windows: Vec::new(),
            discharge_windows: vec![ScheduledWindow {
                start_min: 0,
                end_min: 60,
                rate_kw: 3.0,
                target_soc_pct: 10.0,
            }],
        };
        let mut hours = two_hours(day, 0.0);
        hours.truncate(1);
        hours[0].held_fraction = 1.0;
        let out = simulate_current_schedule(&hours, &params(), &schedule);
        assert!(
            (out[0].1 - params().start_soc_pct).abs() < 1e-9,
            "held: SOC stays at {} but got {}",
            params().start_soc_pct,
            out[0].1
        );
    }

    #[test]
    fn a_half_held_export_hour_matches_an_export_half_and_a_held_half() {
        // A dispatch holds half the hour. The export slot runs in the other
        // half only: the same as half an hour of export, then half an hour
        // of the house running from the grid.
        let day = car_day();
        let window = ScheduledWindow {
            start_min: 0,
            end_min: 60,
            rate_kw: 2.0,
            target_soc_pct: 10.0,
        };
        let schedule = CurrentSchedule {
            charge_windows: Vec::new(),
            discharge_windows: vec![window.clone()],
        };
        let p = SimulationParams {
            start_soc_pct: 90.0,
            ..params()
        };
        let mut hours = two_hours(day, 0.0);
        hours.truncate(1);
        hours[0].held_fraction = 0.5;
        let got = simulate_current_schedule(&hours, &p, &schedule)[0].1;

        // Half an hour of export at 2 kW on top of 0.25 kWh of house load,
        // inside the inverter's 3 kW discharge limit.
        let eta_d = p.discharge_efficiency;
        let expected = 90.0 - (1.0 + 0.25) / eta_d / p.capacity_kwh * 100.0;
        assert!(
            (got - expected).abs() < 1e-9,
            "expected {expected}, got {got}"
        );
    }

    /// Issue #519: an AC-coupled inverter decoded from real registers, with
    /// HR 31-32 holding a window that isn't a charge slot on this model.
    fn decoded_ac_snapshot(hr31: u16, hr32: u16) -> InverterSnapshot {
        use crate::modbus::client::BlockRead;
        use crate::modbus::registers::{RegisterBlock, RegisterType};
        fn block(
            register_type: RegisterType,
            start: u16,
            name: &'static str,
            data: Vec<u16>,
        ) -> BlockRead {
            let block = Box::leak(Box::new(RegisterBlock {
                start,
                count: data.len() as u16,
                register_type,
                name,
            }));
            BlockRead { block, data }
        }
        let mut h0 = vec![0u16; 60];
        h0[0] = 0x3001;
        h0[21] = 282;
        h0[31] = hr31;
        h0[32] = hr32;
        let mut h60 = vec![0u16; 60];
        h60[94 - 60] = 2330;
        h60[95 - 60] = 530;
        h60[96 - 60] = 1;
        h60[110 - 60] = 4;
        crate::inverter::decoder::decode_snapshot(&[
            block(RegisterType::Input, 0, "input_0_59", vec![0; 60]),
            block(RegisterType::Holding, 0, "holding_0_59", h0),
            block(RegisterType::Holding, 60, "holding_60_119", h60),
        ])
    }

    #[test]
    fn a_one_slot_inverter_forecasts_only_its_one_charge_slot() {
        // 19:00-20:00 in HR 31-32 (Brian's evening) and the capture's 1/4.
        for (hr31, hr32) in [(1900, 2000), (1, 4)] {
            let snap = decoded_ac_snapshot(hr31, hr32);
            let schedule = CurrentSchedule::from_snapshot(&snap, 3.0, 3.0);
            assert_eq!(
                schedule.charge_windows.len(),
                1,
                "HR 31-32 = {hr31}/{hr32}: {:?}",
                schedule.charge_windows
            );
            assert_eq!(schedule.charge_windows[0].start_min, 23 * 60 + 30);
        }
    }

    /// The Gateway's schedule is its own copy and never reaches the AIO
    /// (issue #428): shown, never forecast from.
    #[test]
    fn a_gateway_schedule_is_never_forecast_from() {
        let mut charge: [ScheduleSlot; 10] = std::array::from_fn(|_| disabled_slot());
        charge[0] = slot(23, 30, 5, 30, 100);
        let mut discharge: [ScheduleSlot; 10] = std::array::from_fn(|_| disabled_slot());
        discharge[0] = slot(16, 0, 19, 0, 4);
        let mut snap = schedule_snapshot(true, true, charge, discharge);
        snap.device_type = crate::inverter::model::DeviceType::Gateway;
        assert!(CurrentSchedule::from_snapshot(&snap, 3.0, 3.0).is_empty());
        let mut export = CurrentSchedule::default();
        export.add_timed_export(&[slot(16, 0, 19, 0, 4)], 3.0);
        assert!(!export.is_empty(), "the helper itself still works");
    }
}
