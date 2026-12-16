//! Ending HEM's own Timed Export at its floor where the firmware ignores
//! Minimum SOC (issue #541).
//!
//! A Gen 1 on 4xx ARM firmware stops discharging only at the Battery Cutoff,
//! so a Timed Export would run past Minimum SOC down to the cutoff. HEM ends
//! it instead at Minimum SOC or the cutoff, whichever is higher
//! ([`InverterSnapshot::export_stop_reserve`]), once two reads from different
//! frames agree ([`floor_watch`]). The slot's window then counts as over for
//! the Timed Export machine ([`TimedExportConfig::floor_ended_slot`]), so its
//! own exit puts the inverter back in Eco and its outside-window repairs keep
//! it there. The window stays HEM's: it is never taken for another
//! controller's export, and Cosy and Agile stay out until it ends. The next
//! window starts as usual. A booked export (Export Once, Saving Sessions) has
//! its own floor stop, so the watcher stands aside while one is exporting.
//!
//! The watch lives in `AppState`, so a reconnect keeps it; a restart forgets it
//! and the export resumes until two more reads agree.

use chrono::{Duration, NaiveDateTime, NaiveTime};

use crate::inverter::export_once::{floor_frame, floor_watch, FloorWatch};
use crate::inverter::model::{InverterSnapshot, ScheduleSlot};
use crate::inverter::state_machines::{
    export_window_contains, TimedExportConfig, TimedExportState,
};

/// What HEM knows about the Timed Export window running now.
#[derive(Debug, Default)]
pub struct TimedExportFloor {
    /// The slot being watched: its index and window, in minutes of the day.
    window: Option<(usize, u16, u16)>,
    /// The frame of the first read at or under the floor ([`floor_frame`]).
    first_seen: Option<String>,
    /// Ended at its floor: the inverter-local time its window closes. A
    /// window of the same times on a later day starts afresh.
    stopped_until: Option<NaiveDateTime>,
}

/// Minutes since midnight of a slot's start and end.
fn window_of(slot: &ScheduleSlot) -> (u16, u16) {
    (
        u16::from(slot.start_hour) * 60 + u16::from(slot.start_minute),
        u16::from(slot.end_hour) * 60 + u16::from(slot.end_minute),
    )
}

/// When a window ending at `end` (minutes of the day) and running at `now`
/// closes: today, or tomorrow for one that crosses midnight.
fn window_close(now: NaiveDateTime, end: u16) -> NaiveDateTime {
    let at = NaiveTime::from_hms_opt(u32::from(end / 60), u32::from(end % 60), 0)
        .unwrap_or(NaiveTime::MIN);
    let close = now.date().and_time(at);
    if close > now {
        close
    } else {
        close + Duration::days(1)
    }
}

impl TimedExportFloor {
    /// Watch one poll. Returns the index of a slot HEM has ended for the rest
    /// of its window, for [`TimedExportConfig::floor_ended_slot`].
    ///
    /// Only a confirmed export counts (`machine` Active): reads while entering,
    /// paused or leaving aren't the export running down. `now` is the
    /// inverter's local time; `booking_exporting` is whether a booked export
    /// is running now, which ends itself.
    pub fn observe(
        &mut self,
        config: &TimedExportConfig,
        machine: &TimedExportState,
        snapshot: &InverterSnapshot,
        minute_of_day: u16,
        now: NaiveDateTime,
        booking_exporting: bool,
    ) -> Option<usize> {
        let current = config
            .schedule_enabled
            .then(|| {
                config.slots.iter().enumerate().find(|(_, slot)| {
                    slot.is_configured()
                        && export_window_contains(std::slice::from_ref(slot), minute_of_day)
                })
            })
            .flatten()
            .map(|(index, slot)| {
                let (start, end) = window_of(slot);
                (index, start, end)
            });
        // A stop holds only within the window it was made in: not one of the
        // same times on a later day, nor one the clock jumped back before.
        let stop_lapsed = self
            .stopped_until
            .is_some_and(|until| now >= until || now < until - Duration::days(1));
        if current != self.window || stop_lapsed {
            *self = Self {
                window: current,
                ..Self::default()
            };
        }
        let (index, _, end) = current?;
        if self.stopped_until.is_some() {
            return Some(index);
        }
        if !snapshot.supports_battery_cutoff
            || booking_exporting
            || *machine != TimedExportState::Active
        {
            self.first_seen = None;
            return None;
        }
        let floor = snapshot.export_stop_reserve();
        match floor_watch(
            self.first_seen.as_deref(),
            snapshot.soc,
            &floor_frame(snapshot),
            floor,
        ) {
            FloorWatch::Clear => self.first_seen = None,
            FloorWatch::Keep => {}
            FloorWatch::Seen(frame) => self.first_seen = Some(frame),
            FloorWatch::Stop => {
                tracing::info!(
                    "Timed Export: the battery is at its {floor}% floor; this inverter ignores \
                     Minimum SOC, so HEM is ending the export until the window ends"
                );
                self.stopped_until = Some(window_close(now, end));
                return Some(index);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inverter::model::DeviceType;
    use crate::inverter::state_machines::{
        check_timed_export, outside_window_repair_candidate, stands_back_for_other_export,
        timed_export_claims_discharge, RepairReadContext, TimedExportWriteOutcome,
    };
    use crate::modbus::registers::HR_BATTERY_POWER_MODE;

    fn slot(start_hour: u8, end_hour: u8) -> ScheduleSlot {
        ScheduleSlot {
            enabled: true,
            start_hour,
            start_minute: 0,
            end_hour,
            end_minute: 0,
            target_soc: 30,
        }
    }

    fn config() -> TimedExportConfig {
        TimedExportConfig {
            schedule_enabled: true,
            slots: vec![slot(17, 19), slot(21, 22)],
            ..Default::default()
        }
    }

    /// Minute of the day and inverter-local time, `day` days after 16 Dec.
    fn at_on(day: i64, hour: u16, minute: u16) -> (u16, NaiveDateTime) {
        let midnight = chrono::NaiveDate::from_ymd_opt(2026, 12, 16)
            .unwrap()
            .and_time(NaiveTime::MIN);
        (
            hour * 60 + minute,
            midnight + Duration::days(day) + Duration::minutes(i64::from(hour * 60 + minute)),
        )
    }

    fn at(hour: u16, minute: u16) -> (u16, NaiveDateTime) {
        at_on(0, hour, minute)
    }

    /// A 4xx Gen 1 exporting with Minimum SOC 30% and a 4% cutoff.
    fn read(clock: &str, soc: u8, battery_power: i32) -> InverterSnapshot {
        InverterSnapshot {
            device_type: DeviceType::Gen1Hybrid,
            supports_battery_cutoff: true,
            battery_reserve: 30,
            battery_cutoff: Some(4),
            inverter_time: clock.to_string(),
            soc,
            battery_power,
            ..Default::default()
        }
    }

    const ACTIVE: TimedExportState = TimedExportState::Active;

    fn observe(
        watch: &mut TimedExportFloor,
        config: &TimedExportConfig,
        machine: &TimedExportState,
        snapshot: &InverterSnapshot,
        (minute, now): (u16, NaiveDateTime),
        booking: bool,
    ) -> Option<usize> {
        watch.observe(config, machine, snapshot, minute, now, booking)
    }

    #[test]
    fn an_export_ends_at_the_higher_of_minimum_soc_and_the_cutoff() {
        let mut watch = TimedExportFloor::default();
        let c = config();
        let w = &mut watch;
        assert_eq!(
            observe(w, &c, &ACTIVE, &read("17:40", 31, 2_600), at(17, 40), false),
            None
        );
        // One read at Minimum SOC is remembered, not acted on.
        assert_eq!(
            observe(w, &c, &ACTIVE, &read("17:41", 30, 2_610), at(17, 41), false),
            None
        );
        assert_eq!(
            observe(w, &c, &ACTIVE, &read("17:42", 30, 2_620), at(17, 42), false),
            Some(0)
        );
        // Ended for the rest of the window, whatever it reads.
        let mut eco = read("17:50", 45, 0);
        eco.battery_power_mode = 1;
        let configured = TimedExportState::Configured;
        assert_eq!(
            observe(w, &c, &configured, &eco, at(17, 50), false),
            Some(0)
        );
        assert_eq!(
            observe(w, &c, &configured, &eco, at(18, 59), false),
            Some(0)
        );
        // The window over, the next one starts as usual.
        assert_eq!(observe(w, &c, &configured, &eco, at(19, 0), false), None);
        assert_eq!(
            observe(w, &c, &ACTIVE, &read("21:05", 45, 2_600), at(21, 5), false),
            None
        );
    }

    #[test]
    fn the_cutoff_stops_it_when_it_is_higher() {
        let mut watch = TimedExportFloor::default();
        let c = config();
        let mut first = read("17:41", 35, 2_600);
        first.battery_cutoff = Some(35);
        let mut second = read("17:42", 35, 2_640);
        second.battery_cutoff = Some(35);
        assert_eq!(
            observe(&mut watch, &c, &ACTIVE, &first, at(17, 41), false),
            None
        );
        assert_eq!(
            observe(&mut watch, &c, &ACTIVE, &second, at(17, 42), false),
            Some(0)
        );
    }

    #[test]
    fn one_frame_read_twice_is_one_read() {
        let mut watch = TimedExportFloor::default();
        let c = config();
        let w = &mut watch;
        let frozen = read("17:41", 20, 2_600);
        assert_eq!(observe(w, &c, &ACTIVE, &frozen, at(17, 41), false), None);
        assert_eq!(observe(w, &c, &ACTIVE, &frozen, at(17, 42), false), None);
        // Clearly back above the floor forgets the low read.
        assert_eq!(
            observe(w, &c, &ACTIVE, &read("17:43", 40, 2_610), at(17, 43), false),
            None
        );
        assert_eq!(
            observe(w, &c, &ACTIVE, &read("17:44", 29, 2_620), at(17, 44), false),
            None
        );
    }

    #[test]
    fn it_stands_aside_where_it_has_no_export_to_end() {
        let c = config();
        let low = |clock: &str, power: i32| read(clock, 20, power);
        let twice = |c: &TimedExportConfig,
                     machine: &TimedExportState,
                     first: InverterSnapshot,
                     second: InverterSnapshot,
                     booking: bool| {
            let mut watch = TimedExportFloor::default();
            observe(&mut watch, c, machine, &first, at(17, 41), booking);
            observe(&mut watch, c, machine, &second, at(17, 42), booking)
        };
        // Firmware that honours Minimum SOC stops there itself.
        let mut honours = (low("17:41", 2_600), low("17:42", 2_640));
        honours.0.supports_battery_cutoff = false;
        honours.1.supports_battery_cutoff = false;
        assert_eq!(twice(&c, &ACTIVE, honours.0, honours.1, false), None);
        // A booking ends its own export.
        assert_eq!(
            twice(&c, &ACTIVE, low("17:41", 2_600), low("17:42", 2_640), true),
            None
        );
        // Not exporting: entering, paused, or outside a window.
        for machine in [
            TimedExportState::Entering {
                polls_waiting: 0,
                retries: 0,
            },
            TimedExportState::BlockedByPause,
            TimedExportState::Configured,
        ] {
            assert_eq!(
                twice(
                    &c,
                    &machine,
                    low("17:41", 2_600),
                    low("17:42", 2_640),
                    false
                ),
                None,
                "{machine:?}"
            );
        }
        let mut watch = TimedExportFloor::default();
        assert_eq!(
            observe(
                &mut watch,
                &c,
                &ACTIVE,
                &low("20:00", 2_600),
                at(20, 0),
                false
            ),
            None
        );
        // The schedule turned off.
        let off = TimedExportConfig {
            schedule_enabled: false,
            ..config()
        };
        assert_eq!(
            twice(
                &off,
                &ACTIVE,
                low("17:41", 2_600),
                low("17:42", 2_640),
                false
            ),
            None
        );
    }

    /// Two reads at the floor in `window`, at `day` 17:41 and 17:42.
    fn stopped(c: &TimedExportConfig, day: i64, start: u16) -> TimedExportFloor {
        let mut watch = TimedExportFloor::default();
        observe(
            &mut watch,
            c,
            &ACTIVE,
            &read("a", 30, 2_600),
            at_on(day, start, 41),
            false,
        );
        assert_eq!(
            observe(
                &mut watch,
                c,
                &ACTIVE,
                &read("b", 30, 2_640),
                at_on(day, start, 42),
                false
            ),
            Some(0)
        );
        watch
    }

    #[test]
    fn a_stop_ends_with_its_window_not_on_a_later_day() {
        // Missed polls from the stop to the same window next day: that export
        // runs as booked.
        let c = config();
        let mut watch = stopped(&c, 0, 17);
        let full = read("c", 80, 2_600);
        assert_eq!(
            observe(&mut watch, &c, &ACTIVE, &full, at_on(1, 17, 5), false),
            None
        );

        // Across midnight it holds to the window's end, then lapses.
        let night = TimedExportConfig {
            schedule_enabled: true,
            slots: vec![ScheduleSlot {
                end_hour: 1,
                ..slot(23, 0)
            }],
            ..Default::default()
        };
        let mut watch = stopped(&night, 0, 23);
        let eco = TimedExportState::Configured;
        assert_eq!(
            observe(&mut watch, &night, &eco, &full, at_on(1, 0, 30), false),
            Some(0)
        );
        assert_eq!(
            observe(&mut watch, &night, &ACTIVE, &full, at_on(1, 23, 5), false),
            None
        );
        // A clock jumped back a day isn't the window HEM ended.
        let mut watch = stopped(&c, 1, 17);
        assert_eq!(
            observe(&mut watch, &c, &ACTIVE, &full, at_on(0, 17, 50), false),
            None
        );
    }

    /// An inverter exporting in HEM's 17:00-19:00 slot at 17:42.
    fn exporting() -> InverterSnapshot {
        let mut snapshot = read("17:42", 30, 2_600);
        snapshot.battery_power_mode = 0;
        snapshot.enable_discharge = true;
        snapshot.discharge_slots[0] = slot(17, 19);
        snapshot
    }

    fn decide(
        c: &TimedExportConfig,
        machine: &mut TimedExportState,
        repair_confirmed: bool,
    ) -> crate::inverter::state_machines::TimedExportDecision {
        check_timed_export(
            &exporting(),
            c,
            machine,
            17 * 60 + 42,
            DeviceType::Gen1Hybrid,
            TimedExportWriteOutcome::NoneIssued,
            RepairReadContext {
                rearm_observation_in_progress: false,
                repair_confirmed,
            },
        )
    }

    fn returns_to_eco(decision: &crate::inverter::state_machines::TimedExportDecision) -> bool {
        decision.is_exit_transition
            && decision
                .writes
                .iter()
                .any(|w| w.address == HR_BATTERY_POWER_MODE && w.value == 1)
    }

    #[test]
    fn an_ended_window_returns_the_machine_to_eco() {
        // The only slot, as most schedules have, and one of two.
        for slots in [vec![slot(17, 19)], vec![slot(17, 19), slot(21, 22)]] {
            let c = TimedExportConfig {
                schedule_enabled: true,
                slots,
                floor_ended_slot: Some(0),
                ..Default::default()
            };
            let mut machine = TimedExportState::Active;
            let decision = decide(&c, &mut machine, false);
            assert!(returns_to_eco(&decision), "{decision:?}");
            assert!(matches!(machine, TimedExportState::Exiting { .. }));
        }
    }

    #[test]
    fn an_ended_window_is_still_hems() {
        let c = TimedExportConfig {
            schedule_enabled: true,
            slots: vec![slot(17, 19), slot(21, 22)],
            floor_ended_slot: Some(0),
            ..Default::default()
        };
        let minute = 17 * 60 + 42;
        // Re-armed after the exit (firmware, or an exit that ran out of
        // retries): HEM's own slot exporting, not another controller's.
        for machine in [
            TimedExportState::Configured,
            TimedExportState::Error {
                reason: "exit failed".into(),
                recoverable: true,
                polls: 0,
            },
        ] {
            assert!(
                stands_back_for_other_export(&c, &machine, &exporting(), minute).is_none(),
                "{machine:?}"
            );
        }
        let configured = TimedExportState::Configured;
        assert!(outside_window_repair_candidate(
            &c,
            &configured,
            &exporting(),
            minute
        ));
        let mut machine = configured.clone();
        assert!(returns_to_eco(&decide(&c, &mut machine, true)));
        // Cosy and Agile stay out until the window ends.
        let mut eco = exporting();
        eco.battery_power_mode = 1;
        eco.enable_discharge = false;
        assert!(timed_export_claims_discharge(&c, &configured, &eco, minute));
    }
}
