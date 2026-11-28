//! Another controller's export set-up (issue #501).
//!
//! Services such as Axle get the inverter ready for their own export ten
//! minutes early: Eco off, a discharge slot, discharge on, and AC charging
//! off. When HEM has an export of its own coming up, its Eco baseline used
//! to "tidy" that set-up away. That undid the mode but left charging off, so
//! the battery ran the house until the window opened. Before HEM's own
//! window, an export that is set up and about to run is now left alone,
//! whoever wrote it. The firmware only discharges inside the slot, and HEM
//! still sets up its own export when its window opens.
//!
//! The rule is bounded in time rather than judged by who wrote the slot.
//! That can't be told reliably: on normal firmware HEM's own future slots are
//! physical, and on 27 Nov Axle's slot had exactly HEM's times. An armed
//! inverter whose slot is further away, or has passed, is still repaired, so
//! an arm HEM left behind can't idle the battery for hours before a slot.
//! A slot that is already running is left alone to its end, however long it
//! is: cutting another controller's export short partway through would be
//! worse. HEM's own export is never mistaken for one: the stand-back only
//! applies while HEM's own export can't be what armed the inverter
//! (`state_machines::hem_export_may_be_armed`).
//!
//! While HEM stands back, Timed Export still claims the discharge controls
//! (the inverter isn't in Eco), so Cosy and Agile don't fight the other
//! controller's export. The export summary counts that export as a Timed
//! Export window.

use std::sync::Arc;

use crate::inverter::model::{InverterSnapshot, ScheduleSlot};
use crate::inverter::poll::AppState;

/// How soon a physical discharge slot must open for an armed inverter to be
/// left alone. Axle prepares 10 minutes ahead on cloud time; the inverter's
/// clock drifts by minutes, so this leaves three times that.
pub const OTHER_EXPORT_LEAD_MINUTES: u16 = 30;

/// Furthest slot a repair over an armed inverter is logged against, so the
/// log shows a controller that prepares earlier than the lead above.
pub const NEAR_MISS_MINUTES: u16 = 120;

/// How long ago a poll must have read charging on for a clash that reads it
/// off to alert.
const CHARGING_ON_LOOKBACK_SECS: i64 = 24 * 60 * 60;

/// How long the same clash is remembered, so one set-up notifies once.
const CLASH_MEMORY_SECS: i64 = 12 * 60 * 60;

/// Whether the inverter reads set up for an export: HR27 = 0 (not Eco) and
/// discharge enabled.
fn armed(snap: &InverterSnapshot) -> bool {
    snap.battery_power_mode == 0 && snap.enable_discharge
}

fn start_of(slot: &ScheduleSlot) -> u16 {
    u16::from(slot.start_hour) * 60 + u16::from(slot.start_minute)
}

/// A slot's start and end, in minutes of the day.
fn slot_key(slot: &ScheduleSlot) -> (u16, u16) {
    (
        start_of(slot),
        u16::from(slot.end_hour) * 60 + u16::from(slot.end_minute),
    )
}

/// Oldest snapshot whose age is added to its inverter clock.
const SNAPSHOT_AGE_LIMIT_SECS: i64 = 600;

/// The inverter's minute of the day now, at `now_secs`: its clock as last
/// read, moved on by the snapshot's age. A request between polls judges from
/// a snapshot up to a poll old, so without this it could see a slot 31
/// minutes away that the next poll sees at 30. An age that is negative or
/// over ten minutes (a clock jump, a stalled poll) isn't trusted and adds
/// nothing. `None` without a readable clock.
pub fn minute_now(snap: &InverterSnapshot, now_secs: i64) -> Option<u16> {
    let time = snap.inverter_time.split(' ').nth(1)?;
    let mut parts = time.split(':');
    let hour: i64 = parts.next()?.parse().ok()?;
    let minute: i64 = parts.next()?.parse().ok()?;
    let second: i64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    if !(0..24).contains(&hour) || !(0..60).contains(&minute) || !(0..60).contains(&second) {
        return None;
    }
    let age = now_secs - snap.timestamp;
    let age = if (0..=SNAPSHOT_AGE_LIMIT_SECS).contains(&age) {
        age
    } else {
        0
    };
    let secs = hour * 3600 + minute * 60 + second + age;
    u16::try_from(secs / 60 % (24 * 60)).ok()
}

/// `15:00-16:00`.
fn span(slot: &ScheduleSlot) -> String {
    format!(
        "{:02}:{:02}-{:02}:{:02}",
        slot.start_hour, slot.start_minute, slot.end_hour, slot.end_minute
    )
}

/// `from 15:00 to 16:00`.
fn from_to(slot: &ScheduleSlot) -> String {
    format!(
        "from {:02}:{:02} to {:02}:{:02}",
        slot.start_hour, slot.start_minute, slot.end_hour, slot.end_minute
    )
}

/// Minutes from `minute` until `slot` opens, 0 while it is open.
fn minutes_until(slot: &ScheduleSlot, minute: u16) -> u16 {
    if crate::inverter::state_machines::export_window_contains(std::slice::from_ref(slot), minute) {
        0
    } else {
        (start_of(slot) + 24 * 60 - minute % (24 * 60)) % (24 * 60)
    }
}

/// Minutes from `minute` to the nearest configured physical discharge slot,
/// 0 when one is running, with that slot.
fn nearest_physical_slot(snap: &InverterSnapshot, minute: u16) -> Option<(u16, ScheduleSlot)> {
    snap.discharge_slots
        .iter()
        .filter(|slot| slot.is_configured())
        .map(|slot| (minutes_until(slot, minute), slot.clone()))
        .min_by_key(|(lead, _)| *lead)
}

/// How far ahead an armed inverter's nearest slot opens, with the slot.
fn armed_lead(snap: &InverterSnapshot, minute: u16) -> Option<(u16, ScheduleSlot)> {
    if armed(snap) {
        nearest_physical_slot(snap, minute)
    } else {
        None
    }
}

/// The physical slot an armed inverter is set up to export in, when it is
/// running or opens within [`OTHER_EXPORT_LEAD_MINUTES`].
pub fn export_set_up_imminent(snap: &InverterSnapshot, minute: u16) -> Option<ScheduleSlot> {
    armed_lead(snap, minute)
        .filter(|(lead, _)| *lead <= OTHER_EXPORT_LEAD_MINUTES)
        .map(|(_, slot)| slot)
}

/// For a repair that does go ahead over an armed inverter whose slot opens
/// 31–120 minutes away: how far ahead it was set up, for the log.
pub fn near_miss_note(snap: &InverterSnapshot, minute: u16) -> Option<String> {
    armed_lead(snap, minute)
        .filter(|(lead, _)| (OTHER_EXPORT_LEAD_MINUTES + 1..=NEAR_MISS_MINUTES).contains(lead))
        .map(|(lead, slot)| format!("set up {lead} min before its slot ({})", span(&slot)))
}

/// Charging switched off while a charge slot would be charging: what the
/// clash costs the user.
fn charging_switched_off(snap: &InverterSnapshot, minute: u16) -> bool {
    !snap.enable_charge
        && crate::inverter::state_machines::export_window_contains(&snap.charge_slots, minute)
}

/// HEM's own export window that opens next.
fn next_hem_window(hem_slots: &[ScheduleSlot], minute: u16) -> Option<&ScheduleSlot> {
    hem_slots
        .iter()
        .filter(|slot| slot.is_configured())
        .min_by_key(|slot| minutes_until(slot, minute))
}

/// Where a read [`ExportClashMemory::note`] is given came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClashRead {
    /// The poll loop's own read, this poll.
    Poll,
    /// An API request judging from the last poll's snapshot.
    Request,
}

/// The physical slot an armed inverter is set up to export in after this
/// request wrote `written` (by slot number) over the read `before`. Only a
/// slot that was there before and survives the write counts: the request's
/// own slots can rule a clash out (a slot moved off Axle's) but never make
/// one (HEM's own new slot over a slotless arm).
pub fn export_set_up_imminent_after(
    before: &InverterSnapshot,
    written: &[(u8, ScheduleSlot)],
    minute: u16,
) -> Option<ScheduleSlot> {
    if !armed(before) {
        return None;
    }
    before
        .discharge_slots
        .iter()
        .enumerate()
        .filter(|(_, slot)| slot.is_configured())
        .filter(|(index, slot)| {
            written
                .iter()
                .filter(|(number, _)| usize::from(*number) == index + 1)
                .all(|(_, new)| new.is_configured() && slot_key(new) == slot_key(slot))
        })
        .map(|(_, slot)| (minutes_until(slot, minute), slot.clone()))
        .filter(|(lead, _)| *lead <= OTHER_EXPORT_LEAD_MINUTES)
        .min_by_key(|(lead, _)| *lead)
        .map(|(_, slot)| slot)
}

/// What HEM says about one clash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportClashNotice {
    /// For the INFO log: when a clash is first seen, and when it alerts.
    pub log_line: String,
    /// For the alert channels, only when the clash has stopped a charge.
    pub alert: Option<String>,
}

/// One clash being remembered.
#[derive(Debug)]
struct Clash {
    /// The other controller's slot, start and end minute.
    slot: (u16, u16),
    /// When it was first seen, wall-clock seconds.
    first_seen: i64,
    /// Whether the alert has gone out.
    alerted: bool,
    /// The last poll read that showed charging switched off: its inverter
    /// clock and its poll. It confirms only the next poll's read, from a
    /// different frame.
    charging_off_read: Option<(String, u64)>,
}

/// Remembers the clash already reported, so one set-up is logged once and
/// alerted at most once, however many polls and requests stand back from it.
#[derive(Debug, Default)]
pub struct ExportClashMemory {
    last: Option<Clash>,
    /// Polls begun, so a charging-off read lives for one poll.
    poll: u64,
    /// When a poll last read AC charging switched on, wall-clock seconds.
    charging_on_at: Option<i64>,
}

impl ExportClashMemory {
    /// Call once at the start of every poll, before reading. A poll that
    /// reads Eco, fails, or doesn't stand back for any other reason breaks
    /// a run of charging-off reads.
    pub fn begin_poll(&mut self) {
        self.poll = self.poll.wrapping_add(1);
    }

    /// Record one poll's read, so the alert knows whether charging was on
    /// before the clash.
    pub fn observe_read(&mut self, snap: &InverterSnapshot, now_secs: i64) {
        if snap.enable_charge {
            self.charging_on_at = Some(now_secs);
        }
    }

    /// Whether a poll read charging on within the last day, so switching it
    /// off is something the clash did rather than how the user runs.
    fn charging_was_on(&self, now_secs: i64) -> bool {
        self.charging_on_at
            .is_some_and(|at| (0..=CHARGING_ON_LOOKBACK_SECS).contains(&(now_secs - at)))
    }

    /// The alert for the clash with `other` reached no channel: count it as
    /// not sent, so the next read that still shows charging off sends it.
    pub fn alert_failed(&mut self, other: &ScheduleSlot) {
        if let Some(clash) = self.last.as_mut() {
            if clash.slot == slot_key(other) {
                clash.alerted = false;
            }
        }
    }

    /// Report standing back from `other`. The first sighting of a slot in
    /// 12 hours is logged. The alert goes out once, when the poll loop's reads
    /// in two consecutive polls show charging switched off after a poll read
    /// it on within the last day: one corrupt read never alerts, a
    /// charging-off written after the first sighting still does, and charging
    /// the user never runs isn't blamed on the clash. `hem_slots` are HEM's
    /// own export windows.
    pub fn note(
        &mut self,
        snap: &InverterSnapshot,
        minute: u16,
        other: &ScheduleSlot,
        hem_slots: &[ScheduleSlot],
        now_secs: i64,
        read: ClashRead,
    ) -> Option<ExportClashNotice> {
        let key = slot_key(other);
        let theirs = from_to(other);
        let detail = crate::inverter::state_machines::readback_detail(snap);
        let remembered = self.last.as_ref().is_some_and(|c| {
            c.slot == key && (0..CLASH_MEMORY_SECS).contains(&(now_secs - c.first_seen))
        });
        let first_log = (!remembered).then(|| {
            self.last = Some(Clash {
                slot: key,
                first_seen: now_secs,
                alerted: false,
                charging_off_read: None,
            });
            format!(
                "Timed Export: leaving the inverter alone, something else has set it up to \
                 export {theirs} ({detail}); not writing Eco before HEM's own window"
            )
        });

        // Only the poll loop's own reads mark and confirm: a request judges
        // from the last poll's frame, which proves nothing new. Two reads
        // must come from consecutive polls, and from different frames when
        // the clock is decoded (with none, two polls are two reads).
        let poll = self.poll;
        let charging_was_on = self.charging_was_on(now_secs);
        let clash = self.last.as_mut()?;
        let mut confirmed = false;
        if read == ClashRead::Poll {
            let charging_off =
                !clash.alerted && charging_was_on && charging_switched_off(snap, minute);
            confirmed = charging_off
                && clash
                    .charging_off_read
                    .as_ref()
                    .is_some_and(|(earlier, at_poll)| {
                        poll.wrapping_sub(*at_poll) == 1
                            && (earlier.is_empty() || *earlier != snap.inverter_time)
                    });
            // A confirming read stays as the mark, so an alert that fails to
            // send goes again on the next poll that still shows charging off.
            clash.charging_off_read = charging_off.then(|| (snap.inverter_time.clone(), poll));
            clash.alerted |= confirmed;
        }
        let alert = confirmed.then(|| {
            let ours = next_hem_window(hem_slots, minute)
                .map(|slot| format!(" Your HEM export {} still runs.", from_to(slot)))
                .unwrap_or_default();
            format!(
                "⚡ HEM — Another app has set up an export\n\
                 Something other than HEM (Axle, the GivEnergy app or similar) has got your \
                 inverter ready to export {theirs}. HEM has left it alone.{ours}\n\
                 Charging is switched off, so the battery isn't charging."
            )
        });

        match (first_log, alert) {
            (None, None) => None,
            (Some(log_line), alert) => Some(ExportClashNotice { log_line, alert }),
            (None, Some(alert)) => Some(ExportClashNotice {
                log_line: format!(
                    "Timed Export: charging is switched off under the export set up {theirs} \
                     ({detail}); alerting"
                ),
                alert: Some(alert),
            }),
        }
    }
}

/// Log a clash once and, when it has stopped a charge, alert once. The alert
/// is sent from a spawned task, so it never holds up a poll or a request.
/// Returns whether this call logged anything: the poll loop and an API
/// request can both stand back from the same set-up, and only one reports.
pub async fn note_export_clash(
    state: &Arc<AppState>,
    snap: &InverterSnapshot,
    minute: u16,
    other: &ScheduleSlot,
    read: ClashRead,
) -> bool {
    let hem_slots = state.timed_export_config.lock().await.slots.clone();
    let notice = state.export_clash.lock().await.note(
        snap,
        minute,
        other,
        &hem_slots,
        chrono::Utc::now().timestamp(),
        read,
    );
    let Some(notice) = notice else {
        return false;
    };
    tracing::info!("{}", notice.log_line);
    if let Some(text) = notice.alert {
        let state = state.clone();
        let other = other.clone();
        tokio::spawn(async move {
            let delivery =
                crate::alerts::send_text_notification(&state, &text, "export-clash").await;
            if matches!(delivery, crate::alerts::AlertDelivery::Failed) {
                state.export_clash.lock().await.alert_failed(&other);
            }
        });
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(sh: u8, sm: u8, eh: u8, em: u8) -> ScheduleSlot {
        ScheduleSlot {
            enabled: true,
            start_hour: sh,
            start_minute: sm,
            end_hour: eh,
            end_minute: em,
            target_soc: 4,
        }
    }

    fn times(slot: Option<ScheduleSlot>) -> Option<(u8, u8, u8, u8)> {
        slot.map(|s| (s.start_hour, s.start_minute, s.end_hour, s.end_minute))
    }

    const fn at(hour: u16, minute: u16) -> u16 {
        hour * 60 + minute
    }

    /// The inverter as Axle left it at 14:50 on 27 Nov: Eco off, discharge
    /// on, discharge slot 1 15:00-16:00, AC charging off inside the
    /// 13:00-15:59 charge slot.
    fn axle_27_nov() -> InverterSnapshot {
        let mut snap = InverterSnapshot {
            battery_power_mode: 0,
            enable_discharge: true,
            enable_charge: false,
            inverter_time: "2026-11-27 14:50:42".into(),
            ..Default::default()
        };
        snap.discharge_slots[0] = slot(15, 0, 16, 0);
        snap.charge_slots[0] = slot(13, 0, 15, 59);
        snap
    }

    /// The same registers read in a later frame, with the inverter clock at
    /// `hh:mm:ss` on 27 Nov.
    fn read_at(snap: &InverterSnapshot, clock: &str) -> InverterSnapshot {
        InverterSnapshot {
            inverter_time: format!("2026-11-27 {clock}"),
            ..snap.clone()
        }
    }

    fn hem_window() -> Vec<ScheduleSlot> {
        vec![slot(15, 0, 16, 0)]
    }

    impl ExportClashMemory {
        /// One poll that stands back: begin it, observe its read, note it.
        fn poll_note(
            &mut self,
            snap: &InverterSnapshot,
            minute: u16,
            other: &ScheduleSlot,
            hem_slots: &[ScheduleSlot],
            now_secs: i64,
        ) -> Option<ExportClashNotice> {
            self.begin_poll();
            self.observe_read(snap, now_secs);
            self.note(snap, minute, other, hem_slots, now_secs, ClashRead::Poll)
        }
    }

    /// A memory whose polls read charging on at 13:00 on 27 Nov, before
    /// Axle switched it off.
    fn charged_earlier() -> ExportClashMemory {
        let mut memory = ExportClashMemory::default();
        let charging = InverterSnapshot {
            enable_charge: true,
            battery_power_mode: 1,
            enable_discharge: false,
            ..axle_27_nov()
        };
        memory.begin_poll();
        memory.observe_read(&charging, 900);
        memory
    }

    #[test]
    fn an_export_set_up_ten_minutes_ahead_is_imminent() {
        let snap = axle_27_nov();
        assert_eq!(
            times(export_set_up_imminent(&snap, at(14, 50))),
            Some((15, 0, 16, 0))
        );
    }

    #[test]
    fn imminent_reaches_exactly_thirty_minutes_ahead_and_no_further() {
        let snap = axle_27_nov();
        assert!(export_set_up_imminent(&snap, at(14, 30)).is_some());
        assert!(export_set_up_imminent(&snap, at(14, 29)).is_none());
    }

    #[test]
    fn a_running_slot_is_imminent_and_one_that_has_ended_is_not() {
        let snap = axle_27_nov();
        assert!(export_set_up_imminent(&snap, at(15, 0)).is_some());
        assert!(export_set_up_imminent(&snap, at(15, 59)).is_some());
        assert!(export_set_up_imminent(&snap, at(16, 0)).is_none());
    }

    #[test]
    fn only_the_armed_shape_with_a_slot_counts() {
        let minute = at(14, 50);
        let eco = InverterSnapshot {
            battery_power_mode: 1,
            ..axle_27_nov()
        };
        assert!(export_set_up_imminent(&eco, minute).is_none(), "HR27=1");
        let disabled = InverterSnapshot {
            enable_discharge: false,
            ..axle_27_nov()
        };
        assert!(
            export_set_up_imminent(&disabled, minute).is_none(),
            "discharge off"
        );
        let mut slotless = axle_27_nov();
        slotless.discharge_slots[0] = ScheduleSlot::default();
        assert!(
            export_set_up_imminent(&slotless, minute).is_none(),
            "no slot"
        );
        let mut zero_length = axle_27_nov();
        zero_length.discharge_slots[0] = slot(15, 0, 15, 0);
        assert!(
            export_set_up_imminent(&zero_length, minute).is_none(),
            "a 15:00-15:00 slot is no slot"
        );
    }

    #[test]
    fn slots_across_midnight_count_on_both_sides() {
        let mut snap = axle_27_nov();
        snap.discharge_slots[0] = slot(0, 10, 1, 0);
        assert!(
            export_set_up_imminent(&snap, at(23, 50)).is_some(),
            "20 minutes ahead, over midnight"
        );
        snap.discharge_slots[0] = slot(23, 30, 0, 30);
        assert!(
            export_set_up_imminent(&snap, at(0, 10)).is_some(),
            "running"
        );
        assert!(export_set_up_imminent(&snap, at(23, 10)).is_some(), "ahead");
        assert!(export_set_up_imminent(&snap, at(0, 30)).is_none(), "ended");
    }

    #[test]
    fn the_nearest_of_two_slots_decides() {
        let mut snap = axle_27_nov();
        snap.discharge_slots[0] = slot(20, 0, 21, 0);
        snap.discharge_slots[1] = slot(15, 0, 16, 0);
        assert_eq!(
            times(export_set_up_imminent(&snap, at(14, 50))),
            Some((15, 0, 16, 0))
        );
    }

    #[test]
    fn a_repair_over_an_export_set_up_further_ahead_is_noted() {
        let snap = axle_27_nov();
        assert_eq!(
            near_miss_note(&snap, at(14, 15)).as_deref(),
            Some("set up 45 min before its slot (15:00-16:00)")
        );
        assert!(near_miss_note(&snap, at(13, 0)).is_some(), "120 min");
    }

    #[test]
    fn near_misses_stop_at_the_lead_and_at_two_hours() {
        let snap = axle_27_nov();
        assert!(
            near_miss_note(&snap, at(14, 30)).is_none(),
            "30 min stands back"
        );
        assert!(near_miss_note(&snap, at(12, 59)).is_none(), "121 min");
        let mut slotless = axle_27_nov();
        slotless.discharge_slots[0] = ScheduleSlot::default();
        assert!(near_miss_note(&slotless, at(14, 15)).is_none());
        let eco = InverterSnapshot {
            battery_power_mode: 1,
            ..axle_27_nov()
        };
        assert!(near_miss_note(&eco, at(14, 15)).is_none());
    }

    #[test]
    fn a_clash_that_stopped_a_charge_logs_and_alerts() {
        let mut memory = charged_earlier();
        let snap = axle_27_nov();
        let notice = memory
            .poll_note(&snap, at(14, 50), &slot(15, 0, 16, 0), &hem_window(), 1_000)
            .expect("first sighting is reported");
        assert!(
            notice.log_line.starts_with(
                "Timed Export: leaving the inverter alone, something else has set it up to export from 15:00 to 16:00"
            ),
            "{}",
            notice.log_line
        );
        assert!(
            notice.log_line.contains("read HR27=0, discharge enable=1"),
            "{}",
            notice.log_line
        );
        assert_eq!(notice.alert, None, "one read never alerts");
        let notice = memory
            .poll_note(
                &read_at(&snap, "14:51:12"),
                at(14, 51),
                &slot(15, 0, 16, 0),
                &hem_window(),
                1_030,
            )
            .expect("the second read alerts");
        assert_eq!(
            notice.log_line,
            "Timed Export: charging is switched off under the export set up from 15:00 to 16:00 \
             (read HR27=0, discharge enable=1, discharge slot set=yes); alerting"
        );
        assert_eq!(
            notice.alert.as_deref(),
            Some(
                "⚡ HEM — Another app has set up an export\n\
                 Something other than HEM (Axle, the GivEnergy app or similar) has got your \
                 inverter ready to export from 15:00 to 16:00. HEM has left it alone. Your HEM \
                 export from 15:00 to 16:00 still runs.\n\
                 Charging is switched off, so the battery isn't charging."
            )
        );
    }

    #[test]
    fn one_corrupt_read_never_alerts() {
        // Code review of #501: one garbage frame can decode as an armed
        // inverter with charging off. The alert waits for a second read from
        // a different frame; the same frame read again is no confirmation.
        let mut memory = charged_earlier();
        let snap = axle_27_nov();
        let other = slot(15, 0, 16, 0);
        let first = memory
            .poll_note(&snap, at(14, 50), &other, &hem_window(), 1_000)
            .unwrap();
        assert_eq!(first.alert, None);
        assert!(
            memory
                .poll_note(&snap, at(14, 50), &other, &hem_window(), 1_001)
                .is_none(),
            "the same frame again"
        );
        let charging = InverterSnapshot {
            enable_charge: true,
            ..read_at(&snap, "14:51:12")
        };
        assert!(memory
            .poll_note(&charging, at(14, 51), &other, &hem_window(), 1_030)
            .is_none());
        let again = memory
            .poll_note(
                &read_at(&snap, "14:51:42"),
                at(14, 51),
                &other,
                &hem_window(),
                1_060,
            )
            .and_then(|n| n.alert);
        assert_eq!(again, None, "a charging read in between breaks the run");
    }

    #[test]
    fn the_minute_now_moves_the_clock_on_by_the_snapshot_s_age() {
        let snap = |time: &str, timestamp| InverterSnapshot {
            inverter_time: time.into(),
            timestamp,
            ..Default::default()
        };
        let read = snap("2026-11-27 14:29:40", 1_000);
        assert_eq!(minute_now(&read, 1_000), Some(at(14, 29)));
        assert_eq!(minute_now(&read, 1_040), Some(at(14, 30)));
        assert_eq!(minute_now(&read, 1_600), Some(at(14, 39)), "10 min old");
        assert_eq!(
            minute_now(&read, 1_601),
            Some(at(14, 29)),
            "older: not trusted"
        );
        assert_eq!(minute_now(&read, 900), Some(at(14, 29)), "clock went back");
        let late = snap("2026-11-27 23:59:50", 1_000);
        assert_eq!(minute_now(&late, 1_020), Some(0), "over midnight");
        let no_seconds = snap("2026-11-27 14:29", 1_000);
        assert_eq!(minute_now(&no_seconds, 1_060), Some(at(14, 30)));
        assert_eq!(minute_now(&snap("", 1_000), 1_000), None);
        assert_eq!(minute_now(&snap("2026-11-27 24:00:00", 1_000), 1_000), None);
    }

    #[test]
    fn a_charging_off_read_lasts_one_poll() {
        // Second code review of #501: only polls that stand back call
        // note(), so polls reading Eco (or failing) in between must still
        // break the run, or two corrupt frames minutes apart would alert.
        let mut memory = charged_earlier();
        let other = slot(15, 0, 16, 0);
        let snap = axle_27_nov();
        memory.poll_note(&snap, at(14, 50), &other, &hem_window(), 1_000);
        memory.begin_poll(); // this poll read Eco and never stood back
        let late = memory
            .poll_note(
                &read_at(&snap, "14:52:40"),
                at(14, 52),
                &other,
                &hem_window(),
                1_120,
            )
            .and_then(|n| n.alert);
        assert_eq!(late, None, "a poll in between breaks the run");
        let next = memory
            .poll_note(
                &read_at(&snap, "14:53:40"),
                at(14, 53),
                &other,
                &hem_window(),
                1_180,
            )
            .and_then(|n| n.alert);
        assert!(next.is_some(), "the very next poll confirms");
    }

    #[test]
    fn a_failed_alert_is_sent_on_the_next_confirming_read() {
        // Second code review of #501: an alert that every channel refused
        // must not count as sent for the next 12 hours.
        let mut memory = charged_earlier();
        let other = slot(15, 0, 16, 0);
        let snap = axle_27_nov();
        let alert_at = |memory: &mut ExportClashMemory, clock: &str, secs| {
            memory
                .poll_note(
                    &read_at(&snap, clock),
                    at(14, 50),
                    &other,
                    &hem_window(),
                    secs,
                )
                .and_then(|n| n.alert)
                .is_some()
        };
        assert!(!alert_at(&mut memory, "14:50:10", 1_000));
        assert!(alert_at(&mut memory, "14:51:10", 1_060));
        memory.alert_failed(&other);
        assert!(alert_at(&mut memory, "14:52:10", 1_120), "sent again");
        assert!(!alert_at(&mut memory, "14:53:10", 1_180), "and once only");
        memory.alert_failed(&slot(18, 0, 19, 0));
        assert!(
            !alert_at(&mut memory, "14:54:10", 1_240),
            "a failure for another clash changes nothing"
        );
    }

    #[test]
    fn charging_switched_off_after_the_first_sighting_still_alerts() {
        // Code review of #501: Axle writes its set-up a register at a time,
        // so a poll can see the export armed before charging goes off.
        let mut memory = charged_earlier();
        let other = slot(15, 0, 16, 0);
        let still_charging = InverterSnapshot {
            enable_charge: true,
            ..axle_27_nov()
        };
        let first = memory
            .poll_note(&still_charging, at(14, 50), &other, &hem_window(), 1_000)
            .expect("logged");
        assert_eq!(first.alert, None);
        let alerts: Vec<bool> = ["14:51:12", "14:51:42", "14:52:12"]
            .iter()
            .enumerate()
            .map(|(i, clock)| {
                memory
                    .poll_note(
                        &read_at(&axle_27_nov(), clock),
                        at(14, 51),
                        &other,
                        &hem_window(),
                        1_030 + 30 * i as i64,
                    )
                    .and_then(|n| n.alert)
                    .is_some()
            })
            .collect();
        assert_eq!(
            alerts,
            [false, true, false],
            "alerted once, on the second read"
        );
    }

    #[test]
    fn a_slot_this_request_wrote_never_makes_a_clash() {
        // Third code review of #501: on normal firmware the request's own
        // slots are written before the Eco check. They can rule a clash out
        // but never create one.
        let mut slotless = axle_27_nov();
        slotless.discharge_slots[0] = ScheduleSlot::default();
        let hem = [(1, slot(15, 0, 16, 0))];
        assert!(
            export_set_up_imminent_after(&slotless, &hem, at(14, 50)).is_none(),
            "HEM's own new slot over a slotless arm"
        );
        let axle = axle_27_nov();
        assert!(
            export_set_up_imminent_after(&axle, &[(1, slot(18, 0, 19, 0))], at(14, 50)).is_none(),
            "Axle's slot overwritten"
        );
        assert_eq!(
            times(export_set_up_imminent_after(&axle, &hem, at(14, 50))),
            Some((15, 0, 16, 0)),
            "27 Nov: HEM wrote Axle's own times over it"
        );
        let mut axle_in_slot_2 = axle_27_nov();
        axle_in_slot_2.discharge_slots[0] = ScheduleSlot::default();
        axle_in_slot_2.discharge_slots[1] = slot(15, 20, 16, 0);
        assert_eq!(
            times(export_set_up_imminent_after(
                &axle_in_slot_2,
                &[(1, slot(15, 10, 16, 0))],
                at(14, 50)
            )),
            Some((15, 20, 16, 0)),
            "Axle's slot, not HEM's nearer new one"
        );
        assert_eq!(
            times(export_set_up_imminent_after(&axle, &[], at(14, 50))),
            Some((15, 0, 16, 0))
        );
    }

    #[test]
    fn a_clock_that_jumped_back_forgets_the_clash() {
        // Third code review of #501: a clash remembered with a future time
        // (an RTC days ahead, then NTP) must not mute the same slot later.
        let mut memory = charged_earlier();
        let other = slot(15, 0, 16, 0);
        let snap = axle_27_nov();
        assert!(memory
            .poll_note(&snap, at(14, 50), &other, &hem_window(), 900_000)
            .is_some());
        assert!(
            memory
                .poll_note(&snap, at(14, 50), &other, &hem_window(), 100_000)
                .is_some(),
            "logged again after the clock went back"
        );
    }

    #[test]
    fn only_the_poll_s_own_reads_confirm_the_alert() {
        // Third code review of #501: a request judging from the last poll's
        // snapshot must not re-mark that frame as this poll's read.
        let mut memory = charged_earlier();
        let other = slot(15, 0, 16, 0);
        let snap = axle_27_nov();
        memory.poll_note(&snap, at(14, 50), &other, &hem_window(), 1_000);
        memory.begin_poll(); // this poll's read fails
        memory.note(
            &snap,
            at(14, 51),
            &other,
            &hem_window(),
            1_030,
            ClashRead::Request,
        );
        let alert = memory
            .poll_note(
                &read_at(&snap, "14:52:40"),
                at(14, 52),
                &other,
                &hem_window(),
                1_120,
            )
            .and_then(|n| n.alert);
        assert_eq!(alert, None, "a failed poll sat between the two reads");

        // With no clock decoded, two requests on one frame confirm nothing;
        // two consecutive polls are two reads.
        let unclocked = InverterSnapshot {
            inverter_time: String::new(),
            ..axle_27_nov()
        };
        let mut memory = charged_earlier();
        let requests: Vec<bool> = (0..3)
            .map(|i| {
                memory
                    .note(
                        &unclocked,
                        at(14, 50),
                        &other,
                        &hem_window(),
                        1_000 + i,
                        ClashRead::Request,
                    )
                    .and_then(|n| n.alert)
                    .is_some()
            })
            .collect();
        assert_eq!(requests, [false, false, false]);
        let polls: Vec<bool> = (0..2)
            .map(|i| {
                memory
                    .poll_note(
                        &unclocked,
                        at(14, 50),
                        &other,
                        &hem_window(),
                        1_060 * (i + 1),
                    )
                    .and_then(|n| n.alert)
                    .is_some()
            })
            .collect();
        assert_eq!(polls, [false, true]);
    }

    #[test]
    fn no_alert_when_no_poll_saw_charging_on() {
        // Third code review of #501: AC charging that is always off, with a
        // leftover charge slot, wasn't stopped by the clash.
        let other = slot(15, 0, 16, 0);
        let snap = axle_27_nov();
        let alerts = |memory: &mut ExportClashMemory, base: i64| -> Vec<bool> {
            ["14:50:10", "14:51:10", "14:52:10"]
                .iter()
                .enumerate()
                .map(|(i, clock)| {
                    memory
                        .poll_note(
                            &read_at(&snap, clock),
                            at(14, 50),
                            &other,
                            &hem_window(),
                            base + 60 * i as i64,
                        )
                        .and_then(|n| n.alert)
                        .is_some()
                })
                .collect()
        };
        let mut never = ExportClashMemory::default();
        assert_eq!(alerts(&mut never, 1_000), [false, false, false]);
        let mut long_ago = charged_earlier();
        assert_eq!(
            alerts(&mut long_ago, 900 + 24 * 3600 + 1),
            [false, false, false],
            "charging last seen on over a day ago"
        );
        let mut today = charged_earlier();
        assert_eq!(alerts(&mut today, 1_000), [false, true, false]);
    }

    #[test]
    fn the_same_clash_is_reported_once() {
        let mut memory = charged_earlier();
        let snap = axle_27_nov();
        let other = slot(15, 0, 16, 0);
        assert!(memory
            .poll_note(&snap, at(14, 50), &other, &hem_window(), 1_000)
            .is_some());
        assert!(memory
            .poll_note(&snap, at(14, 51), &other, &hem_window(), 1_035)
            .is_none());
        assert!(memory
            .poll_note(&snap, at(15, 0), &other, &hem_window(), 1_000 + 11 * 3600)
            .is_none());
    }

    #[test]
    fn another_slot_or_the_next_day_is_a_new_clash() {
        let mut memory = charged_earlier();
        let snap = axle_27_nov();
        assert!(memory
            .poll_note(&snap, at(14, 50), &slot(15, 0, 16, 0), &hem_window(), 1_000)
            .is_some());
        assert!(memory
            .poll_note(
                &snap,
                at(14, 52),
                &slot(15, 0, 15, 30),
                &hem_window(),
                1_100
            )
            .is_some());
        assert!(memory
            .poll_note(
                &snap,
                at(14, 50),
                &slot(15, 0, 15, 30),
                &hem_window(),
                1_100 + 13 * 3600
            )
            .is_some());
    }

    #[test]
    fn a_clash_that_costs_no_charge_is_logged_only() {
        let mut memory = charged_earlier();
        let charging_on = InverterSnapshot {
            enable_charge: true,
            ..axle_27_nov()
        };
        let notice = memory
            .poll_note(
                &charging_on,
                at(14, 50),
                &slot(15, 0, 16, 0),
                &hem_window(),
                1_000,
            )
            .expect("still logged");
        assert_eq!(notice.alert, None, "charging still on");

        let mut memory = charged_earlier();
        let mut outside_charge_slot = axle_27_nov();
        outside_charge_slot.charge_slots[0] = slot(4, 0, 6, 59);
        let notice = memory
            .poll_note(
                &outside_charge_slot,
                at(14, 50),
                &slot(15, 0, 16, 0),
                &hem_window(),
                1_000,
            )
            .expect("still logged");
        assert_eq!(notice.alert, None, "no charge slot running");
    }

    #[tokio::test]
    async fn the_poll_and_a_request_racing_report_one_clash() {
        // Export Once's apply and a poll can both stand back from the same
        // set-up within a second of each other (14:50:56 and the next read).
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            state.timed_export_config.lock().await.slots = hem_window();
            let snap = axle_27_nov();
            let other = slot(15, 0, 16, 0);
            let racers: Vec<_> = (0..8)
                .map(|_| {
                    let state = state.clone();
                    let snap = snap.clone();
                    let other = other.clone();
                    tokio::spawn(async move {
                        note_export_clash(&state, &snap, at(14, 50), &other, ClashRead::Request)
                            .await
                    })
                })
                .collect();
            let mut reported = 0;
            for racer in racers {
                if racer.await.unwrap() {
                    reported += 1;
                }
            }
            assert_eq!(reported, 1);
        })
        .await;
    }

    #[test]
    fn the_alert_names_hem_s_next_window_not_the_other_slot() {
        let mut memory = charged_earlier();
        let snap = axle_27_nov();
        let hem = vec![slot(18, 0, 19, 0), slot(15, 30, 16, 0)];
        memory
            .poll_note(&snap, at(14, 50), &slot(15, 0, 16, 0), &hem, 1_000)
            .unwrap();
        let notice = memory
            .poll_note(
                &read_at(&snap, "14:51:12"),
                at(14, 51),
                &slot(15, 0, 16, 0),
                &hem,
                1_030,
            )
            .unwrap();
        let alert = notice.alert.unwrap();
        assert!(
            alert.contains("ready to export from 15:00 to 16:00"),
            "{alert}"
        );
        assert!(
            alert.contains("Your HEM export from 15:30 to 16:00 still runs."),
            "{alert}"
        );
    }
}
