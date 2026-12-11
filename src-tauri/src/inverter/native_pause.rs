//! Shared native HR 318 battery pause (issue #529).
//!
//! Several HEM features hold the battery still: the load and temperature
//! limiters, the Intelligent Octopus Go dispatch hold, the dashboard Pause and
//! the authenticated external pause. Before #529 most of them wrote
//! `HR 110 = 100`, which is the *minimum SOC to maintain*, not a pause flag:
//! the inverter treated 100 as a charge target and trickled about 0.29 kW/h
//! into the battery. This module owns the one persisted HR 318-320 record and
//! the pure state machine that captures, applies, confirms and restores it.
//!
//! Owner bits are OR-ed, so the charge cap (mode 1) and a discharge pause
//! (mode 2) can coexist as mode 3. Only the mode and window registers are
//! written; HR 110 is never touched on a model that supports the native pause.
//!
//! The state machine follows the AIO dispatch hold that survived review
//! (issue #431) and the authenticated external pause:
//!
//! - capture only from a fresh read, never over another controller's all-day
//!   discharge pause;
//! - confirm every write by a newer fresh read;
//! - retry two fast then every five minutes with one warning;
//! - restore until the prior registers read back, giving up after 15 minutes
//!   with one alert naming what to put back;
//! - drop a capture from a foreign serial after three reads, never writing it;
//! - keep the record on disk until confirmation.

use crate::inverter::encoder::RegisterWrite;
use crate::inverter::model::{BatteryMode, DeviceType, InverterSnapshot, PauseRegisterSupport};
use crate::modbus::registers::{
    HR_3PH_BATTERY_SOC_RESERVE, HR_BATTERY_PAUSE_MODE, HR_BATTERY_PAUSE_SLOT_1_END,
    HR_BATTERY_PAUSE_SLOT_1_START, HR_BATTERY_SOC_RESERVE,
};

/// Charge-side pause owner: the charge cap (and any future charge pause).
pub const OWNER_CHARGE: u8 = 1;
/// Discharge-side pause owner: the load limiter, temperature limiter, dispatch
/// hold and dashboard Pause all share this bit.
pub const OWNER_DISCHARGE: u8 = 2;

/// HR 318 mode while only discharge is paused.
pub const PAUSE_DISCHARGE: u16 = 2;
/// HR 318 mode while charge and discharge are paused.
pub const PAUSE_BOTH: u16 = 3;
/// The all-day window written while a native pause holds.
pub const NATIVE_WINDOW: (u16, u16) = (0, 2359);

/// Consecutive readings from another inverter before a capture is dropped, so
/// one misread serial can't orphan the pause.
pub(crate) const NATIVE_FOREIGN_READINGS: u32 = 3;

/// Unconfirmed pause attempts sent back to back before the hold backs off.
const NATIVE_FAST_ATTEMPTS: u32 = 2;
/// How long the hold waits between pause attempts once it has backed off.
pub(crate) const NATIVE_RETRY_SECS: i64 = 5 * 60;
/// How long a pause may go unconfirmed before the hold calls it failing.
const NATIVE_CONFIRM_SECS: i64 = 90;
/// Battery discharge (W) above which a failing hold alerts.
const NATIVE_ALERT_DISCHARGE_W: i32 = 100;
/// How long the restore is retried before HEM alerts and stops.
pub(crate) const NATIVE_RESTORE_GIVE_UP_SECS: i64 = 15 * 60;

/// The one native-pause record. Every field is saved before the first write,
/// so a crash or restart can always finish the restore.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NativePauseHold {
    pub inverter_serial: String,
    pub device_type_code: String,
    pub firmware_version: String,
    /// HR 318 before HEM's write (0-3).
    pub prior_mode: u16,
    /// HR 319 before HEM's write.
    pub prior_start: u16,
    /// HR 320 before HEM's write.
    pub prior_end: u16,
    /// OR-ed [`OWNER_CHARGE`] / [`OWNER_DISCHARGE`]. Zero while restoring.
    pub owners: u8,
    /// HR 318 HEM wrote.
    pub applied_mode: u16,
    /// HR 319 HEM wrote.
    pub applied_start: u16,
    /// HR 320 HEM wrote.
    pub applied_end: u16,
    /// The model is [`PauseRegisterSupport::ModeOnly`], so HR 319/320 are not
    /// read or written.
    pub mode_only: bool,
    /// A Gen1 4xx took the HR 318 write but cannot read it back. Blind
    /// reasserts and a visible warning replace read-back confirmation.
    #[serde(default)]
    pub unreadable: bool,
    /// This pause was started by (or joined) the Intelligent Octopus Go
    /// dispatch hold. Kept while a restore is pending so the API can keep
    /// Force/Pause commands out until the hold's registers are back, without
    /// blaming the dispatch hold for a load limiter's own pause.
    #[serde(default)]
    pub dispatch_hold: bool,
    /// The record held discharge (mode 2/3) and its narrowing back to the
    /// cap's mode 1 hasn't read back yet, so a mode 2/3 all-day read can be
    /// HEM's own write that didn't land, not another controller's pause (code
    /// review, 11 Dec, #1). Cleared once the narrowed mode reads back.
    #[serde(default)]
    pub discharge_held: bool,
}

impl NativePauseHold {
    /// The legacy AIO dispatch-hold capture (issue #431), migrated into the
    /// shared record. It paused discharge only with the all-day window.
    pub fn from_legacy_dispatch(legacy: &DispatchHoldNative) -> Self {
        Self {
            inverter_serial: legacy.inverter_serial.clone(),
            device_type_code: legacy.device_type_code.clone(),
            firmware_version: String::new(),
            prior_mode: legacy.prior_mode,
            prior_start: legacy.prior_slot_start,
            prior_end: legacy.prior_slot_end,
            owners: OWNER_DISCHARGE,
            applied_mode: PAUSE_DISCHARGE,
            applied_start: NATIVE_WINDOW.0,
            applied_end: NATIVE_WINDOW.1,
            mode_only: false,
            unreadable: false,
            dispatch_hold: true,
            discharge_held: true,
        }
    }

    /// The pre-pause registers, as the external pause's restoration describes.
    pub fn prior(&self) -> (u16, u16, u16) {
        (self.prior_mode, self.prior_start, self.prior_end)
    }

    pub fn applied(&self) -> (u16, u16, u16) {
        (self.applied_mode, self.applied_start, self.applied_end)
    }

    fn matches(&self, snap: &InverterSnapshot) -> bool {
        self.inverter_serial == snap.inverter_serial
    }

    /// Whether this record (from an older version) can be represented as the
    /// legacy AIO capture. Used by the tests and by the wrapper that keeps the
    /// issue #431 function signature.
    pub fn to_legacy_dispatch(&self) -> Option<DispatchHoldNative> {
        if self.mode_only
            || !matches!(self.owners, 0 | OWNER_DISCHARGE)
            || (self.applied_mode, self.applied_start, self.applied_end)
                != (PAUSE_DISCHARGE, NATIVE_WINDOW.0, NATIVE_WINDOW.1)
        {
            return None;
        }
        Some(DispatchHoldNative {
            inverter_serial: self.inverter_serial.clone(),
            device_type_code: self.device_type_code.clone(),
            prior_mode: self.prior_mode,
            prior_slot_start: self.prior_start,
            prior_slot_end: self.prior_end,
        })
    }
}

/// The legacy AIO capture, kept in `settings.json` as a migration input.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DispatchHoldNative {
    pub inverter_serial: String,
    pub device_type_code: String,
    /// HR 318 before the hold's write: 0, 1 for the charge cap's pause, or
    /// 2/3 with a window that didn't cover the whole day.
    pub prior_mode: u16,
    /// HR 319 before the hold's write.
    pub prior_slot_start: u16,
    /// HR 320 before the hold's write.
    pub prior_slot_end: u16,
}

impl DispatchHoldNative {
    /// The pre-pause registers, for the issue #431 tests.
    pub fn prior(&self) -> (u16, u16, u16) {
        (self.prior_mode, self.prior_slot_start, self.prior_slot_end)
    }
}

/// Retry/confirmation bookkeeping for one native pause. Kept apart from the
/// record so a restart can resume the restore without resending every poll.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativePauseRetry {
    /// Pause attempts sent since read-back last showed the pause.
    pub(crate) unconfirmed: u32,
    /// Snapshot time (Unix seconds) of the last pause attempt.
    pub(crate) last_sent: Option<i64>,
    /// Snapshot time of the first attempt read-back hasn't confirmed yet.
    pub(crate) first_unconfirmed: Option<i64>,
    /// The pause hasn't read back after repeated attempts.
    pub(crate) failing: bool,
    /// The failure has been notified during this pause.
    pub(crate) notified: bool,
    /// Consecutive readings from an inverter other than the one the capture
    /// was taken on.
    pub(crate) foreign_readings: u32,
    /// When the hold last started going without a usable HR 318 read.
    pub(crate) unread_since: Option<i64>,
    /// When the restore started; given up [`NATIVE_RESTORE_GIVE_UP_SECS`] later.
    pub(crate) restore_started: Option<i64>,
    /// What to put back by hand, set when the restore was given up and taken
    /// once by the caller to alert.
    pub(crate) gave_up: Option<String>,
    /// Which feature was giving up: `load_limiter`, `temperature_limiter`,
    /// `dispatch_hold` or `native_pause`. Set by the caller from the owner it
    /// was restoring, so the alert doesn't blame the car's smart charge for a
    /// load-limiter restore.
    pub(crate) gave_up_source: Option<String>,
}

impl NativePauseRetry {
    /// The inverter isn't taking the pause.
    pub fn failing(&self) -> bool {
        self.failing
    }

    /// Time the restore: starts it on the first call and says whether it has
    /// now gone on for [`NATIVE_RESTORE_GIVE_UP_SECS`]. A clock that stepped
    /// back starts the wait again.
    pub(crate) fn restore_timed_out(&mut self, now: i64) -> bool {
        let started = match self.restore_started {
            Some(started) if started <= now => started,
            _ => {
                self.restore_started = Some(now);
                now
            }
        };
        now - started >= NATIVE_RESTORE_GIVE_UP_SECS
    }

    /// The restore was given up this poll: what the user should put back.
    pub(crate) fn take_gave_up(&mut self) -> Option<String> {
        self.gave_up.take()
    }

    /// Which feature's restore was given up, for the alert wording.
    pub(crate) fn take_gave_up_source(&mut self) -> Option<String> {
        self.gave_up_source.take()
    }

    /// A hold has gone five minutes without a usable reading. Read with the
    /// hold Idle, it never had one to save and hasn't paused.
    pub fn cannot_start(&self) -> bool {
        self.failing && self.unread_since.is_some()
    }

    /// True once per pause, the first time the pause is failing.
    pub(crate) fn take_notification(&mut self) -> bool {
        let due = self.failing && !self.notified;
        if due {
            self.notified = true;
        }
        due
    }

    /// [`Self::take_notification`], but only while the battery is
    /// discharging: charging or idle it can't be feeding the load, so the
    /// alert waits.
    pub(crate) fn take_notification_while_discharging(&mut self, battery_power_w: i32) -> bool {
        battery_power_w > NATIVE_ALERT_DISCHARGE_W && self.take_notification()
    }

    /// The pause is over (or a new one starts): fresh attempts, keeping the
    /// foreign-inverter count and whether this pause has been alerted, so one
    /// pause never alerts twice.
    fn reset_attempts(&mut self) {
        *self = Self {
            foreign_readings: self.foreign_readings,
            notified: self.notified,
            ..Self::default()
        };
    }

    /// No pause at all: the next one starts with no attempts and may alert.
    fn end_pause(&mut self) {
        *self = Self {
            foreign_readings: self.foreign_readings,
            ..Self::default()
        };
    }

    /// A hold with no usable HR 318-320 read can neither capture nor confirm
    /// anything. After five minutes of that it reports itself failing rather
    /// than going silent. A clock that stepped back starts the wait again.
    pub(crate) fn pause_unread(&mut self, now: i64) {
        let since = match self.unread_since {
            Some(since) if since <= now => since,
            _ => {
                self.unread_since = Some(now);
                now
            }
        };
        if now - since >= NATIVE_RETRY_SECS && !self.failing {
            self.failing = true;
            tracing::warn!(
                "Native pause: nothing usable to pause with for 5 minutes (no fresh reading, or it couldn't be saved); the battery may not be paused"
            );
        }
    }

    pub(crate) fn record_attempt(&mut self, at: i64) {
        if self.unconfirmed == 0 {
            self.first_unconfirmed = Some(at);
        }
        self.unconfirmed = self.unconfirmed.saturating_add(1);
        self.last_sent = Some(at);
    }

    /// Read-back showed the pause.
    pub(crate) fn confirmed(&mut self) {
        self.unconfirmed = 0;
        self.first_unconfirmed = None;
        self.failing = false;
    }

    /// Whether the pause should now count as failing: two attempts and
    /// [`NATIVE_CONFIRM_SECS`] without read-back showing it. A clock that
    /// stepped back starts the wait again.
    pub(crate) fn pause_overdue(&mut self, now: i64) -> bool {
        if self.unconfirmed < NATIVE_FAST_ATTEMPTS {
            return false;
        }
        let first = match self.first_unconfirmed {
            Some(first) if first <= now => first,
            _ => {
                self.first_unconfirmed = Some(now);
                now
            }
        };
        now - first >= NATIVE_CONFIRM_SECS
    }

    /// Whether a pause attempt is due now. A clock that stepped back retries
    /// at once rather than waiting out the step.
    pub(crate) fn attempt_due(&self, now: i64) -> bool {
        if self.unconfirmed < NATIVE_FAST_ATTEMPTS {
            return true;
        }
        match self.last_sent {
            Some(sent) => now < sent || now - sent >= NATIVE_RETRY_SECS,
            None => true,
        }
    }
}

/// What the callers want this poll.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NativePauseRequest {
    /// OR-ed owner bits that still want a pause.
    pub owners: u8,
    /// A new capture may start. False when another mechanism owns the pause
    /// or the battery is not in a mode HEM may pause from.
    pub start_allowed: bool,
    /// HR 318-320 that Force Discharge or the calibration cycle has lifted
    /// and will put back. A capture started meanwhile owes these back, not
    /// their temporary values (code review, 11 Dec, #4).
    pub prior: Option<(u16, u16, u16)>,
    /// A same-poll discharge write may have overridden the pause; reassert it
    /// once regardless of read-back.
    pub reassert: bool,
    /// This start replaces HEM's own reserve pause (HR 110 = 100), so put the
    /// captured reserve back in the same batch.
    pub replace_reserve: Option<u16>,
    /// The dispatch hold wants this pause (or is still restoring it). Used to
    /// keep the dispatch-hold API refusal narrow.
    pub dispatch_hold: bool,
    /// Another controller is part-way through its own change to HR 318 (the
    /// external pause, calibration, Force Discharge's restore): an existing
    /// record is left exactly as it is, with nothing written, until it ends.
    pub hold_still: bool,
}

impl NativePauseRequest {
    pub fn request(&mut self, owner: u8) {
        self.owners |= owner;
    }

    pub fn release(&mut self, owner: u8) {
        self.owners &= !owner;
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct NativePauseOutcome {
    pub writes: Vec<RegisterWrite>,
    pub started: bool,
    pub restored: bool,
    /// The record changed (owners, capture or restore start) and must be
    /// persisted before the writes are sent.
    pub hold_changed: bool,
    pub failing: bool,
    pub unreadable: bool,
    /// The charge cap's pause is replaced by another controller's; the record
    /// waits without writing (the cap never overwrites a pause, #426).
    pub charge_blocked: bool,
}

/// The mode and all-day window for a set of owners.
pub fn desired_registers(owners: u8, mode_only: bool) -> (u16, u16, u16) {
    let mode =
        u16::from(owners & OWNER_CHARGE != 0) | (u16::from(owners & OWNER_DISCHARGE != 0) << 1);
    if mode_only || mode == 0 {
        (mode, 0, 0)
    } else {
        (mode, NATIVE_WINDOW.0, NATIVE_WINDOW.1)
    }
}

/// Build the pause writes: the window before the mode, so the pause never
/// applies to the old window.
pub fn pause_writes(hold: &NativePauseHold) -> Vec<RegisterWrite> {
    if hold.mode_only {
        return vec![RegisterWrite {
            address: HR_BATTERY_PAUSE_MODE,
            value: hold.applied_mode,
        }];
    }
    vec![
        RegisterWrite {
            address: HR_BATTERY_PAUSE_SLOT_1_START,
            value: hold.applied_start,
        },
        RegisterWrite {
            address: HR_BATTERY_PAUSE_SLOT_1_END,
            value: hold.applied_end,
        },
        RegisterWrite {
            address: HR_BATTERY_PAUSE_MODE,
            value: hold.applied_mode,
        },
    ]
}

/// Build the restore writes: the mode first, so the all-day pause ends before
/// the window changes.
pub fn restore_writes(hold: &NativePauseHold) -> Vec<RegisterWrite> {
    if hold.mode_only {
        return vec![RegisterWrite {
            address: HR_BATTERY_PAUSE_MODE,
            value: hold.prior_mode,
        }];
    }
    vec![
        RegisterWrite {
            address: HR_BATTERY_PAUSE_MODE,
            value: hold.prior_mode,
        },
        RegisterWrite {
            address: HR_BATTERY_PAUSE_SLOT_1_START,
            value: hold.prior_start,
        },
        RegisterWrite {
            address: HR_BATTERY_PAUSE_SLOT_1_END,
            value: hold.prior_end,
        },
    ]
}

/// Drop `bits` from the record's owners and return the writes that leave
/// the rest in place: the narrower pause while any owner remains, else the
/// restore. Nothing when none of `bits` was held. The caller persists the
/// record before sending the writes.
pub fn release_owners(hold: &mut NativePauseHold, bits: u8) -> Vec<RegisterWrite> {
    if hold.owners & bits == 0 {
        return Vec::new();
    }
    hold.discharge_held |= hold.owners & OWNER_DISCHARGE != 0;
    hold.owners &= !bits;
    if cap_alone_over_another_pause(hold.owners, hold) {
        hold.owners = 0;
    }
    if hold.owners == 0 {
        return restore_writes(hold);
    }
    let applied = desired_registers(hold.owners, hold.mode_only);
    (hold.applied_mode, hold.applied_start, hold.applied_end) = applied;
    pause_writes(hold)
}

/// Whether only the cap would be left holding a record that owes back
/// someone else's pause. The cap never overwrites another pause (#426), so
/// the record restores it and the cap waits blocked behind it, rather than
/// keeping an all-day mode 1 over the user's window (code review, 11 Dec,
/// 2nd round, #1).
fn cap_alone_over_another_pause(owners: u8, hold: &NativePauseHold) -> bool {
    owners & OWNER_DISCHARGE == 0 && hold.prior_mode != 0
}

/// A pre-phase-4 charge cap capture (`Settings::charge_cap_hold`) as the
/// record's charge owner. The cap only started from mode 0, so that is the
/// prior mode. An AIO dispatch pause that captured the cap's mode 1 as its
/// prior is merged: it then owes the window from before the cap. Any other
/// record wins unchanged.
pub fn merge_charge_cap_capture(
    record: Option<NativePauseHold>,
    cap: crate::inverter::charge_cap::ChargeCapHold,
) -> Option<NativePauseHold> {
    let prior = if cap.mode_only {
        (0, 0, 0)
    } else {
        (0, cap.prior_slot_start, cap.prior_slot_end)
    };
    match record {
        None => {
            let applied = desired_registers(OWNER_CHARGE, cap.mode_only);
            Some(NativePauseHold {
                inverter_serial: cap.inverter_serial,
                device_type_code: cap.device_type_code,
                firmware_version: String::new(),
                prior_mode: prior.0,
                prior_start: prior.1,
                prior_end: prior.2,
                owners: OWNER_CHARGE,
                applied_mode: applied.0,
                applied_start: applied.1,
                applied_end: applied.2,
                mode_only: cap.mode_only,
                unreadable: false,
                dispatch_hold: false,
                discharge_held: false,
            })
        }
        Some(mut record)
            if record.inverter_serial == cap.inverter_serial
                && record.prior_mode == crate::inverter::charge_cap::PAUSE_CHARGE =>
        {
            (record.prior_mode, record.prior_start, record.prior_end) = prior;
            if record.owners != 0 {
                record.owners |= OWNER_CHARGE;
                let applied = desired_registers(record.owners, record.mode_only);
                (
                    record.applied_mode,
                    record.applied_start,
                    record.applied_end,
                ) = applied;
            }
            Some(record)
        }
        other => other,
    }
}

/// How a charge-only pause the cap started from mode 0 reads, seen the way
/// the cap always saw its own pause (#426): never fighting another one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChargeView {
    /// HEM's pause is there.
    Applied,
    /// Mode 0 with a window made only of HEM's and the prior's halves: a
    /// pause or a restore only partly landed.
    HalfWritten,
    /// Mode 0 otherwise: nothing of HEM's is left to undo.
    Clear,
    /// Someone else's pause.
    Other,
}

/// Whether this poll's HR 318-320 read was taken after HEM's last write to
/// them. One taken before says nothing about the write: it may simply not
/// have landed yet, and judging it then would resend at once or, for the
/// cap, drop the record and orphan the pause. A read more than a minute
/// older than the write is a clock that stepped back, and counts.
fn read_after_last_write(snap: &InverterSnapshot, retry: &NativePauseRetry) -> bool {
    match (snap.battery_pause_registers_observed_at, retry.last_sent) {
        (Some(seen), Some(sent)) => seen > sent || sent - seen > 60,
        _ => true,
    }
}

/// Whether the record is the charge cap's own kind: a charge-only pause
/// over mode 0, readable. It never overwrites another controller's pause, so
/// it acts only on a fresh read.
fn lenient_charge(capture: &NativePauseHold) -> bool {
    capture.applied_mode == crate::inverter::charge_cap::PAUSE_CHARGE
        && capture.owners & OWNER_DISCHARGE == 0
        && capture.prior_mode == 0
        && !capture.unreadable
}

/// `None` unless the record is the cap's own lenient kind: a charge-only
/// pause over mode 0, readable. A record that owes another pause back keeps
/// the strict behaviour.
fn charge_view(capture: &NativePauseHold, registers: (u16, u16, u16)) -> Option<ChargeView> {
    if !lenient_charge(capture) {
        return None;
    }
    if registers == capture.applied() {
        return Some(ChargeView::Applied);
    }
    let (mode, start, end) = registers;
    if mode != 0 {
        // A record narrowed from mode 2/3 may read its own earlier all-day
        // pause when the narrowing write didn't land: finish it, don't wait.
        let own_earlier = capture.discharge_held
            && matches!(mode, PAUSE_DISCHARGE | PAUSE_BOTH)
            && (capture.mode_only || (start, end) == NATIVE_WINDOW);
        return Some(if own_earlier {
            ChargeView::HalfWritten
        } else {
            ChargeView::Other
        });
    }
    if capture.mode_only {
        return Some(ChargeView::Clear);
    }
    let ours = (capture.applied_start, capture.applied_end);
    let prior = (capture.prior_start, capture.prior_end);
    let halves = (start == ours.0 || start == prior.0) && (end == ours.1 || end == prior.1);
    Some(if (start, end) != prior && halves {
        ChargeView::HalfWritten
    } else {
        ChargeView::Clear
    })
}

/// What a Force Discharge or calibration baseline should put back for HR
/// 318-320 read as `registers`. When they are HEM's own applied pause on this
/// inverter, the record's prior: the record may have let go by the time the
/// baseline is restored, and rewriting its pause then leaves one nothing owns.
/// A record still holding simply reasserts over the prior (code review, 11
/// Dec, #3). Mode-only models keep the read window, which they never write.
pub fn baseline_pause_registers(
    hold: Option<&NativePauseHold>,
    serial: &str,
    registers: (u16, u16, u16),
) -> (u16, u16, u16) {
    let Some(hold) = hold.filter(|hold| hold.inverter_serial == serial && !hold.unreadable) else {
        return registers;
    };
    if hold.mode_only {
        if registers.0 == hold.applied_mode {
            return (hold.prior_mode, registers.1, registers.2);
        }
        return registers;
    }
    if registers == hold.applied() {
        hold.prior()
    } else {
        registers
    }
}

/// HR 318-320 in words, for what to put back by hand.
pub fn describe_pause_registers((mode, start, end): (u16, u16, u16)) -> String {
    let time = |hhmm: u16| format!("{:02}:{:02}", hhmm / 100, hhmm % 100);
    match mode {
        0 => "pause off".to_string(),
        1 => format!("pause charging from {} to {}", time(start), time(end)),
        2 => format!("pause discharging from {} to {}", time(start), time(end)),
        3 => format!(
            "pause charging and discharging from {} to {}",
            time(start),
            time(end)
        ),
        other => format!("mode {other} from {} to {}", time(start), time(end)),
    }
}

/// HR 318 value, fresh in this poll. Mode-only models read HR 318 alone.
pub fn fresh_mode(snap: &InverterSnapshot) -> Option<u16> {
    if snap.battery_pause_registers_observed_at != Some(snap.timestamp) {
        return None;
    }
    snap.battery_pause_mode_raw
}

/// HR 318-320 from this poll's own read, or `None` when stale or unread.
pub fn fresh_pause_registers(snap: &InverterSnapshot, mode_only: bool) -> Option<(u16, u16, u16)> {
    let mode = fresh_mode(snap)?;
    if mode_only {
        return Some((mode, 0, 0));
    }
    Some((
        mode,
        snap.battery_pause_slot_start_raw?,
        snap.battery_pause_slot_end_raw?,
    ))
}

/// Whether HR 318-320 hold values the inverter could have been set to, so
/// they are safe to save and write back: a mode of 0-3 and, where the model
/// reads them, two real times or the disabled sentinel 60 that givenergy-modbus
/// uses for an unset window (an inverter whose window was never set reads it;
/// test:local, 11 Dec).
pub fn valid_pause_registers((mode, start, end): (u16, u16, u16), mode_only: bool) -> bool {
    const DISABLED_HHMM: u16 = 60;
    let time =
        |value| value == DISABLED_HHMM || crate::modbus::registers::decode_hhmm(value).is_some();
    mode <= PAUSE_BOTH && (mode_only || (time(start) && time(end)))
}

/// Whether the registers already pause discharge all day. A remote pause that
/// does is left alone; HEM has nothing to add.
fn blocks_discharge_all_day((mode, start, end): (u16, u16, u16), mode_only: bool) -> bool {
    matches!(mode, PAUSE_DISCHARGE | PAUSE_BOTH) && (mode_only || (start, end) == NATIVE_WINDOW)
}

/// Whether this model can read HR 318 back. The Gen1 4xx takes the write but
/// not the read; the external-pause path already knows this.
fn allow_unreadable_capture(snap: &InverterSnapshot) -> bool {
    matches!(snap.device_type, DeviceType::Gen1Hybrid)
        && snap.battery_pause_read_failing
        && fresh_mode(snap).is_none()
}

fn soc_reserve_write(snap: &InverterSnapshot, reserve: u16) -> RegisterWrite {
    RegisterWrite {
        address: if snap.device_type.uses_three_phase_schedule_slots() {
            HR_3PH_BATTERY_SOC_RESERVE
        } else {
            HR_BATTERY_SOC_RESERVE
        },
        value: reserve,
    }
}

/// Whether the captured pause is currently applied, by a fresh read. An
/// unreadable Gen1 hold can't prove it, so it counts as applied to avoid
/// spamming blind writes; the retry timer spaces those out.
pub fn is_applied(snap: &InverterSnapshot, hold: Option<&NativePauseHold>) -> bool {
    let Some(hold) = hold else {
        return false;
    };
    if hold.owners == 0 {
        return false;
    }
    if hold.unreadable {
        return true;
    }
    fresh_pause_registers(snap, hold.mode_only) == Some(hold.applied())
}

/// Whether the captured pause has been put back. While restoring (owners 0)
/// this is only true once a fresh read shows the prior registers and the hold
/// has been dropped.
pub fn is_restored(snap: &InverterSnapshot, hold: Option<&NativePauseHold>) -> bool {
    match hold {
        None => snap.battery_mode == BatteryMode::Eco,
        Some(hold) if hold.owners == 0 => {
            !hold.mode_only
                && fresh_pause_registers(snap, hold.mode_only) == Some(hold.prior())
                && !hold.unreadable
        }
        Some(_) => false,
    }
}

/// One poll of the shared native pause.
///
/// `request.owners` is the complete set of HEM owners that want a pause this
/// poll. When it is empty the record restores (or is already clear). The
/// caller must persist a changed record before sending the returned writes.
pub fn apply(
    snap: &InverterSnapshot,
    hold: &mut Option<NativePauseHold>,
    retry: &mut NativePauseRetry,
    request: NativePauseRequest,
    now: i64,
) -> NativePauseOutcome {
    let mut out = NativePauseOutcome::default();

    // A capture from another inverter is never written to. One misread serial
    // must not orphan a pause, so three consecutive foreign reads drop it.
    if let Some(capture) = hold.as_ref() {
        if capture.matches(snap) {
            retry.foreign_readings = 0;
        } else {
            if snap.inverter_serial.is_empty() {
                return out;
            }
            retry.foreign_readings = retry.foreign_readings.saturating_add(1);
            if retry.foreign_readings < NATIVE_FOREIGN_READINGS {
                return out;
            }
            tracing::warn!(
                captured_on = %capture.inverter_serial,
                "Native pause: connected to a different inverter; dropping the pause it saved"
            );
            *hold = None;
            retry.end_pause();
            out.hold_changed = true;
            return out;
        }
    }

    if request.hold_still && hold.is_some() {
        return out;
    }

    if request.owners == 0 {
        return restore_or_idle(snap, hold, retry, now, out);
    }

    if hold
        .as_ref()
        .is_some_and(|capture| cap_alone_over_another_pause(request.owners, capture))
    {
        return restore_or_idle(snap, hold, retry, now, out);
    }

    let Some(capture) = hold.as_mut() else {
        if !request.start_allowed {
            return out;
        }
        // Support is checked only before a capture. An existing record keeps
        // its own `mode_only`: one misread firmware string must never drop a
        // pause that is still on the inverter (code review #9).
        let support = snap
            .device_type
            .pause_register_support(snap.firmware_version.parse::<u16>().unwrap_or(0));
        if support == PauseRegisterSupport::Unsupported {
            return out;
        }
        let mode_only = support == PauseRegisterSupport::ModeOnly;
        let fresh = fresh_pause_registers(snap, mode_only);
        // A capture from an inverter HEM can't name would later look foreign
        // and be dropped with the pause still on, so never start one.
        if snap.inverter_serial.is_empty() {
            retry.pause_unread(now);
            out.failing = retry.failing();
            return out;
        }
        match fresh {
            Some(registers) if valid_pause_registers(registers, mode_only) => {
                // Another controller's all-day discharge pause already does the
                // job. A part-day Timed Discharge window is captured and paused
                // over, then restored.
                if blocks_discharge_all_day(registers, mode_only) {
                    retry.reset_attempts();
                    tracing::debug!(
                        ?registers,
                        "Native pause: discharge is already paused all day; leaving it alone"
                    );
                    return out;
                }
                let applied = desired_registers(request.owners, mode_only);
                let prior = owed_prior(request, registers, mode_only);
                let capture = NativePauseHold {
                    inverter_serial: snap.inverter_serial.clone(),
                    device_type_code: snap.device_type_code.clone(),
                    firmware_version: snap.firmware_version.clone(),
                    prior_mode: prior.0,
                    prior_start: prior.1,
                    prior_end: prior.2,
                    owners: request.owners,
                    applied_mode: applied.0,
                    applied_start: applied.1,
                    applied_end: applied.2,
                    mode_only,
                    unreadable: false,
                    dispatch_hold: request.dispatch_hold,
                    discharge_held: request.owners & OWNER_DISCHARGE != 0,
                };
                *hold = Some(capture);
                retry.reset_attempts();
                retry.record_attempt(now);
                out.writes = start_writes(snap, hold, request.replace_reserve);
                out.started = true;
                out.hold_changed = true;
                tracing::info!(
                    owners = request.owners,
                    "Native pause: pausing the battery with HR 318"
                );
            }
            _ if allow_unreadable_capture(snap) => {
                let applied = desired_registers(request.owners, mode_only);
                let capture = NativePauseHold {
                    inverter_serial: snap.inverter_serial.clone(),
                    device_type_code: snap.device_type_code.clone(),
                    firmware_version: snap.firmware_version.clone(),
                    prior_mode: 0,
                    prior_start: 0,
                    prior_end: 0,
                    owners: request.owners,
                    applied_mode: applied.0,
                    applied_start: applied.1,
                    applied_end: applied.2,
                    mode_only,
                    unreadable: true,
                    dispatch_hold: request.dispatch_hold,
                    discharge_held: request.owners & OWNER_DISCHARGE != 0,
                };
                *hold = Some(capture);
                retry.reset_attempts();
                retry.record_attempt(now);
                out.writes = start_writes(snap, hold, request.replace_reserve);
                out.started = true;
                out.hold_changed = true;
                out.unreadable = true;
                tracing::warn!(
                    "Native pause: this inverter can't read HR 318 back; pausing without read-back confirmation"
                );
            }
            Some(_) => {
                // A corrupt baseline the restore would write back.
                retry.pause_unread(now);
                out.failing = retry.failing();
            }
            None => {
                retry.pause_unread(now);
                out.failing = retry.failing();
            }
        }
        return out;
    };

    // A discharge owner joining the cap's charge-only record is a new pause
    // over whatever is on the inverter now, so it follows the start rules: a
    // fresh read, and anything not HEM's becomes the prior to put back. The
    // cap may be waiting behind a user's Timed Discharge, which mode 3 would
    // otherwise overwrite and the restore wipe (review, 10 Dec, #3).
    if lenient_charge(capture) && request.owners & OWNER_DISCHARGE != 0 {
        if !request.start_allowed {
            return out;
        }
        let fresh = fresh_pause_registers(snap, capture.mode_only)
            .filter(|registers| valid_pause_registers(*registers, capture.mode_only))
            .filter(|_| read_after_last_write(snap, retry));
        let Some(registers) = fresh else {
            retry.pause_unread(now);
            out.failing = retry.failing();
            return out;
        };
        if matches!(
            charge_view(capture, registers),
            Some(ChargeView::Other | ChargeView::Clear)
        ) {
            (capture.prior_mode, capture.prior_start, capture.prior_end) =
                owed_prior(request, registers, capture.mode_only);
        }
    }
    // An existing hold: adopt the complete owner set for this poll.
    if capture.dispatch_hold != request.dispatch_hold {
        // The dispatch hold joined a limiter's pause, or has let go while a
        // limiter still owns it: the flag follows the hold's own claim, so
        // the API blames the hold only for its pause.
        capture.dispatch_hold = request.dispatch_hold;
        out.hold_changed = true;
    }
    if capture.owners != request.owners {
        capture.discharge_held |= (capture.owners | request.owners) & OWNER_DISCHARGE != 0;
        capture.owners = request.owners;
        out.hold_changed = true;
        let applied = desired_registers(request.owners, capture.mode_only);
        if applied != capture.applied() {
            capture.applied_mode = applied.0;
            capture.applied_start = applied.1;
            capture.applied_end = applied.2;
            out.writes.extend(pause_writes(capture));
            retry.record_attempt(now);
        }
    }
    // A new pause started while an old restore was still running: the restore
    // timer and its attempts belong to the pause that ended.
    if retry.restore_started.is_some() {
        retry.reset_attempts();
    }

    if request.reassert {
        out.writes.extend(pause_writes(capture));
        retry.record_attempt(now);
        out.failing = retry.failing();
        out.unreadable = capture.unreadable;
        return out;
    }

    let Some(registers) = fresh_pause_registers(snap, capture.mode_only) else {
        // An unreadable Gen1 never has a read; that is how it works, not a
        // failure to report (code review #10). A readable one going without
        // fresh reads is.
        if !capture.unreadable {
            retry.pause_unread(now);
        }
        // An unreadable model can never confirm, and a readable one that has
        // backed off only retries on the timer; both reassert on the same
        // back-off rather than every poll.
        if (capture.unreadable || retry.failing) && retry.attempt_due(now) {
            out.writes.extend(pause_writes(capture));
            retry.record_attempt(now);
        }
        out.failing = retry.failing();
        out.unreadable = capture.unreadable;
        return out;
    };
    retry.unread_since = None;
    if registers == capture.applied() {
        retry.confirmed();
        // The narrowing has landed: a mode 2/3 read from now on is someone
        // else's pause, not HEM's write that didn't land.
        if capture.discharge_held && capture.owners & OWNER_DISCHARGE == 0 {
            capture.discharge_held = false;
            out.hold_changed = true;
        }
        out.failing = false;
        out.unreadable = capture.unreadable;
        return out;
    }
    if !read_after_last_write(snap, retry) {
        out.failing = retry.failing();
        out.unreadable = capture.unreadable;
        return out;
    }
    match charge_view(capture, registers) {
        Some(ChargeView::Other) => {
            // Never written over: wait for the other pause to end.
            retry.reset_attempts();
            out.charge_blocked = true;
            return out;
        }
        Some(ChargeView::Clear) => {
            tracing::info!(
                ?registers,
                "Native pause: the charge cap's pause was put back by something else; letting go"
            );
            *hold = None;
            retry.end_pause();
            out.hold_changed = true;
            return out;
        }
        _ => {}
    }
    if !capture.unreadable && !retry.failing && retry.pause_overdue(now) {
        retry.failing = true;
        tracing::warn!(
            ?registers,
            "Native pause: the inverter isn't taking the pause; retrying every 5 minutes"
        );
    }
    if retry.attempt_due(now) {
        out.writes.extend(pause_writes(capture));
        retry.record_attempt(now);
    }
    out.failing = retry.failing();
    out.unreadable = capture.unreadable;
    out
}

/// What a new capture owes back: what Force Discharge or calibration will put
/// back when one has lifted HR 318, else the registers as read.
fn owed_prior(
    request: NativePauseRequest,
    registers: (u16, u16, u16),
    mode_only: bool,
) -> (u16, u16, u16) {
    match request.prior {
        Some((mode, start, end)) if valid_pause_registers((mode, start, end), mode_only) => {
            if mode_only {
                (mode, registers.1, registers.2)
            } else {
                (mode, start, end)
            }
        }
        _ => registers,
    }
}

/// The pause batch, with a reserve restore first when this start replaces
/// HEM's own reserve pause.
fn start_writes(
    snap: &InverterSnapshot,
    hold: &Option<NativePauseHold>,
    replace_reserve: Option<u16>,
) -> Vec<RegisterWrite> {
    let mut writes = Vec::new();
    if let Some(reserve) = replace_reserve {
        writes.push(soc_reserve_write(snap, reserve.clamp(4, 100)));
    }
    if let Some(capture) = hold.as_ref() {
        writes.extend(pause_writes(capture));
    }
    writes
}

fn restore_or_idle(
    snap: &InverterSnapshot,
    hold: &mut Option<NativePauseHold>,
    retry: &mut NativePauseRetry,
    now: i64,
    mut out: NativePauseOutcome,
) -> NativePauseOutcome {
    let Some(capture) = hold.as_ref() else {
        retry.end_pause();
        return out;
    };
    // Persist that the pause has no owner before the restore write, so a
    // restart mid-restore finishes it rather than re-pausing.
    if capture.owners != 0 {
        if let Some(capture) = hold.as_mut() {
            capture.owners = 0;
        }
        out.hold_changed = true;
    }
    let capture = hold.as_ref().expect("hold was just checked");

    let fresh = fresh_pause_registers(snap, capture.mode_only);
    if !capture.unreadable && fresh == Some(capture.prior()) {
        *hold = None;
        retry.end_pause();
        out.restored = true;
        out.hold_changed = true;
        tracing::info!("Native pause: restoration confirmed by fresh read-back");
        return out;
    }
    // The cap's own pause, once anything else has replaced it, has nothing
    // left to undo: its restore never overwrites another pause (#426).
    if let Some(ChargeView::Clear | ChargeView::Other) = fresh
        .and_then(|registers| charge_view(capture, registers))
        .filter(|_| read_after_last_write(snap, retry))
    {
        tracing::info!("Native pause: the charge cap's pause is already gone; done");
        *hold = None;
        retry.end_pause();
        out.restored = true;
        out.hold_changed = true;
        return out;
    }

    // The cap's pause can't tell from a stale read whether another pause has
    // replaced it, so even its first restore waits for a fresh one (#426).
    if fresh.is_none() && lenient_charge(capture) {
        return out;
    }
    if retry.restore_started.is_none() {
        tracing::info!("Native pause: releasing the pause, restoring the battery settings");
        // The restore gets its own two fast attempts, not the pause's count.
        retry.reset_attempts();
        retry.record_attempt(now);
        retry.restore_timed_out(now);
        out.writes = restore_writes(capture);
        out.unreadable = capture.unreadable;
        out.hold_changed = true;
        return out;
    }

    // A model that can't read HR 318 back can never confirm the restore, so
    // waiting 15 minutes only ended every release in a give-up alert. Once
    // its blind attempts are sent, let the record go quietly (review, 10 Dec,
    // #7).
    if capture.unreadable && retry.unconfirmed >= NATIVE_FAST_ATTEMPTS {
        tracing::info!("Native pause: restore sent to a model that can't read it back; done");
        *hold = None;
        retry.end_pause();
        out.restored = true;
        out.hold_changed = true;
        return out;
    }

    if retry.restore_timed_out(now) {
        let detail = describe_pause_registers(capture.prior());
        tracing::warn!(
            registers = ?fresh,
            "Native pause: the inverter didn't take the restore in 15 minutes; giving up"
        );
        *hold = None;
        retry.end_pause();
        retry.gave_up = Some(detail);
        out.hold_changed = true;
        return out;
    }

    // A stale read can't refuse the restore. An unreadable model has no fresh
    // read to wait for, so it uses the same back-off as a refused one.
    if !capture.unreadable && fresh.is_none() {
        out.unreadable = capture.unreadable;
        return out;
    }
    if retry.attempt_due(now) {
        retry.record_attempt(now);
        out.writes = restore_writes(capture);
    }
    out.unreadable = capture.unreadable;
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inverter::encoder::RegisterWrite;
    use crate::inverter::model::DeviceType;

    const AIO_TS: i64 = 1_800_000_000;

    fn aio_snap(mode: u16, start: u16, end: u16, timestamp: i64) -> InverterSnapshot {
        InverterSnapshot {
            timestamp,
            battery_mode: BatteryMode::Eco,
            battery_reserve: 4,
            device_type: DeviceType::AllInOne6kW,
            device_type_code: "8001".into(),
            inverter_serial: "AIO-1".into(),
            battery_pause_mode_raw: Some(mode),
            battery_pause_slot_start_raw: Some(start),
            battery_pause_slot_end_raw: Some(end),
            battery_pause_registers_observed_at: Some(timestamp),
            ..Default::default()
        }
    }

    fn mode_only_snap(mode: u16, timestamp: i64) -> InverterSnapshot {
        InverterSnapshot {
            timestamp,
            battery_mode: BatteryMode::Eco,
            battery_reserve: 4,
            device_type: DeviceType::ACCoupled,
            device_type_code: "3001".into(),
            firmware_version: "212".into(),
            inverter_serial: "AC-1".into(),
            battery_pause_mode_raw: Some(mode),
            battery_pause_slot_start_raw: None,
            battery_pause_slot_end_raw: None,
            battery_pause_registers_observed_at: Some(timestamp),
            ..Default::default()
        }
    }

    fn values(writes: &[RegisterWrite]) -> Vec<(u16, u16)> {
        writes.iter().map(|w| (w.address, w.value)).collect()
    }

    fn owners(owners: u8) -> NativePauseRequest {
        NativePauseRequest {
            owners,
            start_allowed: true,
            ..Default::default()
        }
    }

    #[test]
    fn owner_bits_or_into_modes_and_an_all_day_window() {
        let cases = [
            (0, 0, 0, 0),
            (OWNER_CHARGE, 1, 0, 2359),
            (OWNER_DISCHARGE, 2, 0, 2359),
            (OWNER_CHARGE | OWNER_DISCHARGE, 3, 0, 2359),
        ];
        for (bits, mode, start, end) in cases {
            assert_eq!(desired_registers(bits, false), (mode, start, end), "{bits}");
        }
        assert_eq!(desired_registers(OWNER_DISCHARGE, true), (2, 0, 0));
    }

    #[test]
    fn pauses_with_hr318_and_puts_back_exactly_what_was_there() {
        let mut hold = None;
        let mut retry = NativePauseRetry::default();
        let out = apply(
            &aio_snap(0, 1600, 1900, AIO_TS),
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS,
        );
        assert_eq!(values(&out.writes), vec![(319, 0), (320, 2359), (318, 2)]);
        assert!(out.started && out.hold_changed);
        assert_eq!(hold.as_ref().map(|h| h.prior()), Some((0, 1600, 1900)));

        // Read back: nothing more to do.
        let out = apply(
            &aio_snap(2, 0, 2359, AIO_TS + 30),
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS + 30,
        );
        assert!(out.writes.is_empty());
        assert!(!retry.failing());

        // Release: mode first, then the window it found.
        let out = apply(
            &aio_snap(2, 0, 2359, AIO_TS + 60),
            &mut hold,
            &mut retry,
            owners(0),
            AIO_TS + 60,
        );
        assert_eq!(
            values(&out.writes),
            vec![(318, 0), (319, 1600), (320, 1900)]
        );
        assert!(hold.is_some(), "kept until confirmed");
        assert_eq!(hold.as_ref().map(|h| h.owners), Some(0));

        // Read back: done.
        let out = apply(
            &aio_snap(0, 1600, 1900, AIO_TS + 90),
            &mut hold,
            &mut retry,
            owners(0),
            AIO_TS + 90,
        );
        assert!(out.writes.is_empty() && out.restored);
        assert!(hold.is_none());
    }

    #[test]
    fn mode_only_writes_the_mode_alone() {
        let mut hold = None;
        let mut retry = NativePauseRetry::default();
        let out = apply(
            &mode_only_snap(0, AIO_TS),
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS,
        );
        assert_eq!(values(&out.writes), vec![(318, 2)]);
        assert!(hold.as_ref().is_some_and(|h| h.mode_only));
        let out = apply(
            &mode_only_snap(2, AIO_TS + 30),
            &mut hold,
            &mut retry,
            owners(0),
            AIO_TS + 30,
        );
        assert_eq!(values(&out.writes), vec![(318, 0)]);
        let out = apply(
            &mode_only_snap(0, AIO_TS + 60),
            &mut hold,
            &mut retry,
            owners(0),
            AIO_TS + 60,
        );
        assert!(out.restored);
        assert!(hold.is_none());
    }

    #[test]
    fn two_owners_release_independently() {
        let mut hold = None;
        let mut retry = NativePauseRetry::default();
        apply(
            &aio_snap(0, 0, 0, AIO_TS),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE),
            AIO_TS,
        );
        assert_eq!(hold.as_ref().map(|h| h.owners), Some(OWNER_CHARGE));
        let out = apply(
            &aio_snap(1, 0, 2359, AIO_TS + 30),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE | OWNER_DISCHARGE),
            AIO_TS + 30,
        );
        assert_eq!(values(&out.writes), vec![(319, 0), (320, 2359), (318, 3)]);
        let out = apply(
            &aio_snap(3, 0, 2359, AIO_TS + 60),
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS + 60,
        );
        assert_eq!(values(&out.writes), vec![(319, 0), (320, 2359), (318, 2)]);
        let out = apply(
            &aio_snap(2, 0, 2359, AIO_TS + 90),
            &mut hold,
            &mut retry,
            owners(0),
            AIO_TS + 90,
        );
        assert_eq!(values(&out.writes), vec![(318, 0), (319, 0), (320, 0)]);
    }

    #[test]
    fn leaves_another_controllers_all_day_pause_alone() {
        for (mode, start, end) in [(2, 0, 2359), (3, 0, 2359)] {
            let mut hold = None;
            let mut retry = NativePauseRetry::default();
            let out = apply(
                &aio_snap(mode, start, end, AIO_TS),
                &mut hold,
                &mut retry,
                owners(OWNER_DISCHARGE),
                AIO_TS,
            );
            assert!(out.writes.is_empty(), "{mode}");
            assert!(hold.is_none(), "{mode}");
        }
    }

    #[test]
    fn pauses_over_a_part_day_or_empty_window() {
        for (mode, start, end) in [(2, 1900, 1600), (2, 0, 0), (3, 1900, 1600)] {
            let mut hold = None;
            let mut retry = NativePauseRetry::default();
            let out = apply(
                &aio_snap(mode, start, end, AIO_TS),
                &mut hold,
                &mut retry,
                owners(OWNER_DISCHARGE),
                AIO_TS,
            );
            assert_eq!(values(&out.writes), vec![(319, 0), (320, 2359), (318, 2)]);
            assert_eq!(hold.as_ref().map(|h| h.prior()), Some((mode, start, end)));
        }
    }

    #[test]
    fn waits_for_a_fresh_read_before_starting() {
        let mut hold = None;
        let mut retry = NativePauseRetry::default();
        let mut snap = aio_snap(0, 0, 0, AIO_TS);
        snap.battery_pause_registers_observed_at = Some(AIO_TS - 30);
        assert!(apply(
            &snap,
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS
        )
        .writes
        .is_empty());
        assert!(hold.is_none());
    }

    #[test]
    fn never_captures_a_corrupt_baseline() {
        for (mode, start, end) in [
            (4, 0, 0),
            (65535, 0, 0),
            (0, 2400, 0),
            (0, 0, 2360),
            (2, 1290, 1800),
            (0, 65535, 65535),
        ] {
            let mut hold = None;
            let mut retry = NativePauseRetry::default();
            assert!(
                apply(
                    &aio_snap(mode, start, end, AIO_TS),
                    &mut hold,
                    &mut retry,
                    owners(OWNER_DISCHARGE),
                    AIO_TS,
                )
                .writes
                .is_empty(),
                "{mode} {start} {end}"
            );
            assert!(hold.is_none(), "{mode} {start} {end}");
        }
    }

    #[test]
    fn captures_the_disabled_window_sentinel_and_puts_it_back() {
        // test:local, 11 Dec: a window reading 60 (givenergy-modbus's
        // "disabled" HH:MM, served by the simulator and by inverters whose
        // window was never set) failed the time check, so no native pause
        // could start on a windowed model: the charge cap stayed Pending.
        let mut hold = None;
        let mut retry = NativePauseRetry::default();
        let out = apply(
            &aio_snap(0, 60, 60, AIO_TS),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE),
            AIO_TS,
        );
        assert_eq!(values(&out.writes), vec![(319, 0), (320, 2359), (318, 1)]);
        assert_eq!(hold.as_ref().map(|h| h.prior()), Some((0, 60, 60)));

        apply(
            &aio_snap(1, 0, 2359, AIO_TS + 30),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE),
            AIO_TS + 30,
        );
        let out = apply(
            &aio_snap(1, 0, 2359, AIO_TS + 60),
            &mut hold,
            &mut retry,
            owners(0),
            AIO_TS + 60,
        );
        assert_eq!(values(&out.writes), vec![(318, 0), (319, 60), (320, 60)]);
    }

    #[test]
    fn backs_off_a_pause_that_never_reads_back() {
        let mut hold = None;
        let mut retry = NativePauseRetry::default();
        let idle = |t| aio_snap(0, 0, 0, AIO_TS + t);
        assert!(!apply(
            &idle(0),
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS
        )
        .writes
        .is_empty());
        assert!(!apply(
            &idle(30),
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS + 30
        )
        .writes
        .is_empty());
        assert!(apply(
            &idle(60),
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS + 60
        )
        .writes
        .is_empty());
        assert!(!retry.failing());
        assert!(apply(
            &idle(90),
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS + 90
        )
        .writes
        .is_empty());
        assert!(retry.failing());
        assert!(apply(
            &idle(329),
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS + 329
        )
        .writes
        .is_empty());
    }

    #[test]
    fn restore_is_sent_at_once_then_waits_for_a_fresh_read() {
        let mut hold = None;
        let mut retry = NativePauseRetry::default();
        apply(
            &aio_snap(0, 1600, 1900, AIO_TS),
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS,
        );
        let mut stale = aio_snap(2, 0, 2359, AIO_TS + 30);
        stale.battery_pause_registers_observed_at = Some(AIO_TS);
        let out = apply(&stale, &mut hold, &mut retry, owners(0), AIO_TS + 30);
        assert_eq!(
            values(&out.writes),
            vec![(318, 0), (319, 1600), (320, 1900)]
        );
        for t in 2..6 {
            let mut stale = aio_snap(2, 0, 2359, AIO_TS + 30 * t);
            stale.battery_pause_registers_observed_at = Some(AIO_TS);
            assert!(
                apply(&stale, &mut hold, &mut retry, owners(0), AIO_TS + 30 * t)
                    .writes
                    .is_empty()
            );
        }
        let out = apply(
            &aio_snap(0, 1600, 1900, AIO_TS + 300),
            &mut hold,
            &mut retry,
            owners(0),
            AIO_TS + 300,
        );
        assert!(out.restored);
        assert!(hold.is_none());
    }

    #[test]
    fn restore_is_given_up_after_15_minutes_and_says_what_to_put_back() {
        let mut hold = None;
        let mut retry = NativePauseRetry::default();
        apply(
            &aio_snap(2, 1600, 1900, AIO_TS),
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS,
        );
        let refused = |t| aio_snap(2, 0, 2359, AIO_TS + t);
        assert!(
            !apply(&refused(30), &mut hold, &mut retry, owners(0), AIO_TS + 30)
                .writes
                .is_empty()
        );
        for t in [60, 90, 400, 700, 929] {
            apply(&refused(t), &mut hold, &mut retry, owners(0), AIO_TS + t);
            assert!(hold.is_some(), "{t}");
        }
        let out = apply(
            &refused(930),
            &mut hold,
            &mut retry,
            owners(0),
            AIO_TS + 930,
        );
        assert!(out.writes.is_empty());
        assert!(hold.is_none());
        let detail = retry.take_gave_up().expect("the user is told");
        assert!(detail.contains("pause discharging"), "{detail}");
        assert!(
            detail.contains("16:00") && detail.contains("19:00"),
            "{detail}"
        );
    }

    #[test]
    fn unreadable_gen1_can_start_and_blindly_reassert() {
        let mut snap = mode_only_snap(0, AIO_TS);
        snap.device_type = DeviceType::Gen1Hybrid;
        snap.firmware_version = "449".into();
        snap.battery_pause_mode_raw = None;
        snap.battery_pause_registers_observed_at = None;
        snap.battery_pause_read_failing = true;
        let mut hold = None;
        let mut retry = NativePauseRetry::default();
        let out = apply(
            &snap,
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS,
        );
        assert_eq!(values(&out.writes), vec![(318, 2)]);
        assert!(out.unreadable);
        assert!(hold.as_ref().is_some_and(|h| h.unreadable));

        // No read can ever confirm it; the pause is re-sent on the back-off.
        snap.timestamp = AIO_TS + 30;
        let out = apply(
            &snap,
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS + 30,
        );
        assert_eq!(values(&out.writes), vec![(318, 2)]);
        snap.timestamp = AIO_TS + 60;
        assert!(apply(
            &snap,
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS + 60
        )
        .writes
        .is_empty());

        // The restore can never be confirmed either. It is sent blind twice,
        // like the pause, then the record is let go quietly: a give-up alert
        // after every release was noise (review, 10 Dec, #7).
        snap.timestamp = AIO_TS + 90;
        let out = apply(&snap, &mut hold, &mut retry, owners(0), AIO_TS + 90);
        assert_eq!(values(&out.writes), vec![(318, 0)]);
        assert!(hold.is_some());
        snap.timestamp = AIO_TS + 120;
        let out = apply(&snap, &mut hold, &mut retry, owners(0), AIO_TS + 120);
        assert_eq!(values(&out.writes), vec![(318, 0)]);
        snap.timestamp = AIO_TS + 150;
        let out = apply(&snap, &mut hold, &mut retry, owners(0), AIO_TS + 150);
        assert!(out.writes.is_empty());
        assert!(out.hold_changed);
        assert!(hold.is_none());
        assert!(retry.take_gave_up().is_none(), "no give-up alert");
    }

    #[test]
    fn drops_a_foreign_capture_after_three_reads_and_never_writes_it() {
        let mut hold = Some(NativePauseHold {
            inverter_serial: "OTHER".into(),
            device_type_code: "8001".into(),
            firmware_version: String::new(),
            prior_mode: 0,
            prior_start: 0,
            prior_end: 0,
            owners: OWNER_DISCHARGE,
            applied_mode: 2,
            applied_start: 0,
            applied_end: 2359,
            mode_only: false,
            unreadable: false,
            dispatch_hold: false,
            discharge_held: false,
        });
        let mut retry = NativePauseRetry::default();
        for _ in 0..2 {
            let out = apply(
                &aio_snap(2, 0, 2359, AIO_TS),
                &mut hold,
                &mut retry,
                owners(0),
                AIO_TS,
            );
            assert!(out.writes.is_empty());
            assert!(hold.is_some());
        }
        let out = apply(
            &aio_snap(2, 0, 2359, AIO_TS),
            &mut hold,
            &mut retry,
            owners(0),
            AIO_TS,
        );
        assert!(out.writes.is_empty());
        assert!(hold.is_none());
    }

    #[test]
    fn migrates_the_legacy_aio_capture() {
        let legacy = DispatchHoldNative {
            inverter_serial: "AIO-1".into(),
            device_type_code: "8001".into(),
            prior_mode: 0,
            prior_slot_start: 1600,
            prior_slot_end: 1900,
        };
        let hold = NativePauseHold::from_legacy_dispatch(&legacy);
        assert_eq!(hold.owners, OWNER_DISCHARGE);
        assert_eq!(hold.prior(), (0, 1600, 1900));
        assert_eq!(hold.applied(), (2, 0, 2359));
        assert_eq!(hold.to_legacy_dispatch(), Some(legacy));
    }

    #[test]
    fn replace_reserve_restores_the_captured_reserve_first() {
        let mut snap = aio_snap(0, 0, 0, AIO_TS);
        snap.battery_mode = BatteryMode::EcoPaused;
        snap.battery_reserve = 100;
        let mut hold = None;
        let mut retry = NativePauseRetry::default();
        let out = apply(
            &snap,
            &mut hold,
            &mut retry,
            NativePauseRequest {
                owners: OWNER_DISCHARGE,
                start_allowed: true,
                reassert: false,
                replace_reserve: Some(23),
                dispatch_hold: false,
                hold_still: false,
                prior: None,
            },
            AIO_TS,
        );
        assert_eq!(
            values(&out.writes),
            vec![
                (HR_BATTERY_SOC_RESERVE, 23),
                (319, 0),
                (320, 2359),
                (318, 2)
            ]
        );
    }

    #[test]
    fn a_clock_that_steps_back_does_not_stall_the_wait() {
        let mut hold = None;
        let mut retry = NativePauseRetry::default();
        apply(
            &aio_snap(0, 0, 0, AIO_TS),
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS,
        );
        // A stale read at +1000 starts the unread wait, then the clock steps
        // back to +0. The wait restarts instead of extending forever.
        let mut stale = aio_snap(0, 0, 0, AIO_TS + 1000);
        stale.battery_pause_registers_observed_at = Some(AIO_TS + 970);
        apply(
            &stale,
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS + 1000,
        );
        stale.timestamp = AIO_TS;
        apply(
            &stale,
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS,
        );
        stale.timestamp = AIO_TS + 299;
        apply(
            &stale,
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS + 299,
        );
        assert!(!retry.failing());
        stale.timestamp = AIO_TS + 300;
        apply(
            &stale,
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS + 300,
        );
        assert!(retry.failing());
    }

    #[test]
    fn an_existing_hold_survives_a_misread_firmware_version() {
        // Code review #9: support is re-derived from the firmware string every
        // poll. One poll with it empty made a mode-only AC look Unsupported
        // and the record was dropped with HR 318 still paused.
        let mut snap = mode_only_snap(0, AIO_TS);
        let mut hold = None;
        let mut retry = NativePauseRetry::default();
        apply(
            &snap,
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS,
        );
        assert!(hold.is_some());

        snap.firmware_version = String::new();
        snap.battery_pause_mode_raw = Some(2);
        snap.timestamp = AIO_TS + 30;
        snap.battery_pause_registers_observed_at = Some(AIO_TS + 30);
        let out = apply(
            &snap,
            &mut hold,
            &mut retry,
            owners(OWNER_DISCHARGE),
            AIO_TS + 30,
        );
        assert!(!out.hold_changed, "{out:?}");
        assert!(hold.as_ref().is_some_and(|h| h.owners == OWNER_DISCHARGE));

        // And the release still restores it.
        snap.timestamp = AIO_TS + 60;
        snap.battery_pause_registers_observed_at = Some(AIO_TS + 60);
        let out = apply(&snap, &mut hold, &mut retry, owners(0), AIO_TS + 60);
        assert_eq!(values(&out.writes), vec![(318, 0)]);
    }

    #[test]
    fn an_unreadable_hold_is_not_reported_failing_for_lacking_a_read() {
        // Code review #10: a Gen1 4xx never reads HR 318 back by design. The
        // "nothing usable for 5 minutes" check made every such pause alert.
        let mut snap = mode_only_snap(0, AIO_TS);
        snap.device_type = DeviceType::Gen1Hybrid;
        snap.firmware_version = "449".into();
        snap.battery_pause_mode_raw = None;
        snap.battery_pause_registers_observed_at = None;
        snap.battery_pause_read_failing = true;
        let mut hold = None;
        let mut retry = NativePauseRetry::default();
        for t in (0..=900).step_by(30) {
            snap.timestamp = AIO_TS + t;
            let out = apply(
                &snap,
                &mut hold,
                &mut retry,
                owners(OWNER_DISCHARGE),
                AIO_TS + t,
            );
            assert!(!out.failing, "t={t}");
        }
        assert!(!retry.failing());
    }

    // ---- Phase 4: the charge cap on the record (issue #529) ----

    fn charge_only(prior: (u16, u16, u16)) -> Option<NativePauseHold> {
        let mut hold = None;
        let mut retry = NativePauseRetry::default();
        apply(
            &aio_snap(prior.0, prior.1, prior.2, AIO_TS),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE),
            AIO_TS,
        );
        assert_eq!(hold.as_ref().map(|h| h.applied()), Some((1, 0, 2359)));
        hold
    }

    #[test]
    fn releasing_one_side_of_a_mode_3_pause_keeps_the_other() {
        let mut hold = charge_only((0, 1600, 1900));
        let capture = hold.as_mut().unwrap();
        capture.owners = OWNER_CHARGE | OWNER_DISCHARGE;
        (
            capture.applied_mode,
            capture.applied_start,
            capture.applied_end,
        ) = (3, 0, 2359);

        let writes = release_owners(hold.as_mut().unwrap(), OWNER_DISCHARGE);
        assert_eq!(values(&writes), vec![(319, 0), (320, 2359), (318, 1)]);
        assert_eq!(
            hold.as_ref().map(|h| (h.owners, h.applied())),
            Some((OWNER_CHARGE, (1, 0, 2359)))
        );
        // A record saved before the flag existed still learns it held discharge.
        assert!(hold.as_ref().unwrap().discharge_held);

        // Releasing a side that isn't held changes nothing.
        assert!(release_owners(hold.as_mut().unwrap(), OWNER_DISCHARGE).is_empty());

        let writes = release_owners(hold.as_mut().unwrap(), OWNER_CHARGE);
        assert_eq!(values(&writes), vec![(318, 0), (319, 1600), (320, 1900)]);
        assert_eq!(hold.as_ref().map(|h| h.owners), Some(0));
    }

    #[test]
    fn a_failed_narrowing_to_the_caps_mode_is_resent_and_restored() {
        // Code review (11 Dec) #1: the limiter lets go of a mode 3 pause, the
        // write down to mode 1 fails. The read still shows HEM's own mode 3;
        // it must be resent, and restored when the cap lets go, never taken
        // for someone else's pause.
        let mut hold = charge_only((0, 1600, 1900));
        let mut retry = NativePauseRetry::default();
        let both = OWNER_CHARGE | OWNER_DISCHARGE;
        let out = apply(
            &aio_snap(1, 0, 2359, AIO_TS + 30),
            &mut hold,
            &mut retry,
            owners(both),
            AIO_TS + 30,
        );
        assert_eq!(values(&out.writes), vec![(319, 0), (320, 2359), (318, 3)]);
        apply(
            &aio_snap(3, 0, 2359, AIO_TS + 60),
            &mut hold,
            &mut retry,
            owners(both),
            AIO_TS + 60,
        );

        let out = apply(
            &aio_snap(3, 0, 2359, AIO_TS + 90),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE),
            AIO_TS + 90,
        );
        assert_eq!(values(&out.writes), vec![(319, 0), (320, 2359), (318, 1)]);

        // The write failed: HEM's own mode 3 reads back.
        let out = apply(
            &aio_snap(3, 0, 2359, AIO_TS + 120),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE),
            AIO_TS + 120,
        );
        assert!(!out.charge_blocked, "HEM's own mode 3 is not another pause");
        assert_eq!(values(&out.writes), vec![(319, 0), (320, 2359), (318, 1)]);

        // Still failing when the cap lets go: the restore is sent.
        let out = apply(
            &aio_snap(3, 0, 2359, AIO_TS + 150),
            &mut hold,
            &mut retry,
            owners(0),
            AIO_TS + 150,
        );
        assert_eq!(
            values(&out.writes),
            vec![(318, 0), (319, 1600), (320, 1900)]
        );
        assert!(hold.is_some(), "kept until the restore reads back");
    }

    #[test]
    fn a_landed_narrowing_leaves_a_later_all_day_pause_to_its_owner() {
        // Once mode 1 reads back, a later all-day discharge pause (a remote
        // pause uses the same 00:00-23:59) is someone else's, never HEM's
        // leftover.
        let mut hold = charge_only((0, 0, 0));
        let mut retry = NativePauseRetry::default();
        let both = OWNER_CHARGE | OWNER_DISCHARGE;
        apply(
            &aio_snap(1, 0, 2359, AIO_TS + 30),
            &mut hold,
            &mut retry,
            owners(both),
            AIO_TS + 30,
        );
        apply(
            &aio_snap(3, 0, 2359, AIO_TS + 60),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE),
            AIO_TS + 60,
        );
        let out = apply(
            &aio_snap(1, 0, 2359, AIO_TS + 90),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE),
            AIO_TS + 90,
        );
        assert!(out.hold_changed, "the cleared flag is saved");
        let out = apply(
            &aio_snap(2, 0, 2359, AIO_TS + 120),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE),
            AIO_TS + 120,
        );
        assert!(out.writes.is_empty(), "{:?}", out.writes);
        assert!(out.charge_blocked);
    }

    #[test]
    fn a_narrowed_charge_pause_still_never_fights_another_pause() {
        // Someone else's part-day pause after the narrowing is still theirs.
        let mut hold = charge_only((0, 0, 0));
        let mut retry = NativePauseRetry::default();
        let both = OWNER_CHARGE | OWNER_DISCHARGE;
        apply(
            &aio_snap(1, 0, 2359, AIO_TS + 30),
            &mut hold,
            &mut retry,
            owners(both),
            AIO_TS + 30,
        );
        apply(
            &aio_snap(3, 0, 2359, AIO_TS + 60),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE),
            AIO_TS + 60,
        );
        let out = apply(
            &aio_snap(2, 1600, 1900, AIO_TS + 90),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE),
            AIO_TS + 90,
        );
        assert!(out.writes.is_empty(), "{:?}", out.writes);
        assert!(out.charge_blocked);
    }

    #[test]
    fn a_baseline_over_hems_pause_owes_back_what_it_replaced() {
        let mut hold = charge_only((0, 1600, 1900));
        let mut retry = NativePauseRetry::default();
        let both = OWNER_CHARGE | OWNER_DISCHARGE;
        apply(
            &aio_snap(1, 0, 2359, AIO_TS + 30),
            &mut hold,
            &mut retry,
            owners(both),
            AIO_TS + 30,
        );
        let record = hold.as_ref();
        assert_eq!(
            baseline_pause_registers(record, "AIO-1", (3, 0, 2359)),
            (0, 1600, 1900)
        );
        // Anything else on the inverter is captured as read.
        assert_eq!(
            baseline_pause_registers(record, "AIO-1", (2, 1900, 1600)),
            (2, 1900, 1600)
        );
        assert_eq!(
            baseline_pause_registers(record, "OTHER", (3, 0, 2359)),
            (3, 0, 2359)
        );
        assert_eq!(
            baseline_pause_registers(None, "AIO-1", (3, 0, 2359)),
            (3, 0, 2359)
        );

        let mode_only = NativePauseHold {
            mode_only: true,
            applied_mode: 2,
            prior_mode: 0,
            ..hold.clone().unwrap()
        };
        assert_eq!(
            baseline_pause_registers(Some(&mode_only), "AIO-1", (2, 7, 8)),
            (0, 7, 8)
        );
        assert_eq!(
            baseline_pause_registers(Some(&mode_only), "AIO-1", (1, 7, 8)),
            (1, 7, 8)
        );
    }

    #[test]
    fn a_capture_under_force_owes_back_what_force_will_put_back() {
        // Code review (11 Dec) #4: Force Discharge cleared the user's Timed
        // Discharge; a limiter starting meanwhile must owe the window back.
        let mut hold = None;
        let mut retry = NativePauseRetry::default();
        let out = apply(
            &aio_snap(0, 0, 0, AIO_TS),
            &mut hold,
            &mut retry,
            NativePauseRequest {
                prior: Some((2, 1900, 1600)),
                ..owners(OWNER_DISCHARGE)
            },
            AIO_TS,
        );
        assert_eq!(values(&out.writes), vec![(319, 0), (320, 2359), (318, 2)]);
        assert_eq!(hold.as_ref().map(|h| h.prior()), Some((2, 1900, 1600)));

        // A corrupt baseline is never owed back.
        let mut hold = None;
        apply(
            &aio_snap(0, 0, 0, AIO_TS),
            &mut hold,
            &mut NativePauseRetry::default(),
            NativePauseRequest {
                prior: Some((9, 0, 0)),
                ..owners(OWNER_DISCHARGE)
            },
            AIO_TS,
        );
        assert_eq!(hold.as_ref().map(|h| h.prior()), Some((0, 0, 0)));
    }

    fn users_window_under_mode_3() -> Option<NativePauseHold> {
        let mut hold = None;
        let mut retry = NativePauseRetry::default();
        apply(
            &aio_snap(2, 1600, 1900, AIO_TS),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE | OWNER_DISCHARGE),
            AIO_TS,
        );
        assert_eq!(hold.as_ref().map(|h| h.prior()), Some((2, 1600, 1900)));
        hold
    }

    #[test]
    fn the_cap_alone_never_keeps_a_pause_over_the_users_window() {
        // Code review (11 Dec, 2nd) #1: the limiter let go of a pause taken
        // over the user's Timed Discharge while the cap held mode 3; narrowing
        // to the cap's all-day mode 1 wiped the window. The cap never
        // overwrites another pause (#426): the window goes back instead.
        let mut hold = users_window_under_mode_3();
        let mut retry = NativePauseRetry::default();
        let out = apply(
            &aio_snap(3, 0, 2359, AIO_TS + 30),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE),
            AIO_TS + 30,
        );
        assert_eq!(
            values(&out.writes),
            vec![(318, 2), (319, 1600), (320, 1900)]
        );
        assert_eq!(hold.as_ref().map(|h| h.owners), Some(0));

        // Resume (or a limiter released at once) does the same.
        let mut hold = users_window_under_mode_3();
        let writes = release_owners(hold.as_mut().unwrap(), OWNER_DISCHARGE);
        assert_eq!(values(&writes), vec![(318, 2), (319, 1600), (320, 1900)]);
        assert_eq!(hold.as_ref().map(|h| h.owners), Some(0));
    }

    #[test]
    fn a_frozen_record_writes_nothing_while_another_controller_has_hr318() {
        // Calibration or Force Discharge's restore lifts the cap's mode and
        // puts it back later; the record must not fight it meanwhile.
        let mut hold = charge_only((0, 0, 0));
        let before = hold.clone();
        let mut retry = NativePauseRetry::default();
        for (t, request) in [
            (30, owners(OWNER_CHARGE)),
            (60, owners(0)),
            (90, owners(OWNER_CHARGE | OWNER_DISCHARGE)),
        ] {
            let out = apply(
                &aio_snap(0, 0, 2359, AIO_TS + t),
                &mut hold,
                &mut retry,
                NativePauseRequest {
                    hold_still: true,
                    ..request
                },
                AIO_TS + t,
            );
            assert!(out.writes.is_empty(), "t={t}");
            assert!(!out.hold_changed, "t={t}");
        }
        assert_eq!(hold, before);
    }

    #[test]
    fn a_charge_only_pause_never_fights_another_controllers_pause() {
        // The cap never overwrote anyone's pause (#426); on the record it
        // keeps that: another pause blocks it, mode 0 put back ends it.
        let mut hold = charge_only((0, 0, 0));
        let mut retry = NativePauseRetry::default();
        let out = apply(
            &aio_snap(2, 1900, 1600, AIO_TS + 30),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE),
            AIO_TS + 30,
        );
        assert!(out.writes.is_empty(), "{:?}", out.writes);
        assert!(out.charge_blocked);
        assert!(hold.is_some(), "kept while the other pause runs");

        // The other controller puts mode 0 back: nothing of HEM's is left.
        let out = apply(
            &aio_snap(0, 1900, 1600, AIO_TS + 60),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE),
            AIO_TS + 60,
        );
        assert!(out.writes.is_empty(), "{:?}", out.writes);
        assert!(hold.is_none());
        assert!(out.hold_changed);
    }

    #[test]
    fn a_discharge_owner_joining_a_blocked_charge_pause_keeps_the_users_window() {
        // Review, 10 Dec, #3: the cap waits behind the user's Timed
        // Discharge; the load limiter then fires. Mode 3 goes over the
        // window, and the restore puts the window back, not the cap's 0.
        let mut hold = charge_only((0, 0, 0));
        let mut retry = NativePauseRetry::default();
        let user = (2, 1600, 1900);
        let blocked = apply(
            &aio_snap(user.0, user.1, user.2, AIO_TS + 30),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE),
            AIO_TS + 30,
        );
        assert!(blocked.charge_blocked);

        // No fresh read yet: the join waits rather than writing blind.
        let mut stale = aio_snap(user.0, user.1, user.2, AIO_TS + 60);
        stale.battery_pause_registers_observed_at = Some(AIO_TS + 30);
        let out = apply(
            &stale,
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE | OWNER_DISCHARGE),
            AIO_TS + 60,
        );
        assert!(out.writes.is_empty(), "{:?}", out.writes);
        assert_eq!(hold.as_ref().map(|h| h.owners), Some(OWNER_CHARGE));

        let out = apply(
            &aio_snap(user.0, user.1, user.2, AIO_TS + 90),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE | OWNER_DISCHARGE),
            AIO_TS + 90,
        );
        assert_eq!(values(&out.writes), vec![(319, 0), (320, 2359), (318, 3)]);
        assert_eq!(hold.as_ref().map(|h| h.prior()), Some(user));

        let out = apply(
            &aio_snap(3, 0, 2359, AIO_TS + 120),
            &mut hold,
            &mut retry,
            owners(0),
            AIO_TS + 120,
        );
        assert_eq!(
            values(&out.writes),
            vec![(318, 2), (319, 1600), (320, 1900)]
        );
    }

    #[test]
    fn a_discharge_owner_waits_to_join_the_caps_pause_when_starts_are_held() {
        // An external Eco Paused holds fresh starts; joining is a start too.
        let mut hold = charge_only((0, 0, 0));
        let mut retry = NativePauseRetry::default();
        let out = apply(
            &aio_snap(1, 0, 2359, AIO_TS + 30),
            &mut hold,
            &mut retry,
            NativePauseRequest {
                start_allowed: false,
                ..owners(OWNER_CHARGE | OWNER_DISCHARGE)
            },
            AIO_TS + 30,
        );
        assert!(out.writes.is_empty(), "{:?}", out.writes);
        assert_eq!(hold.as_ref().map(|h| h.owners), Some(OWNER_CHARGE));
    }

    #[test]
    fn a_half_written_charge_pause_is_finished() {
        let mut hold = charge_only((0, 0, 0));
        let mut retry = NativePauseRetry::default();
        // The window landed, the mode didn't.
        let out = apply(
            &aio_snap(0, 0, 2359, AIO_TS + 30),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE),
            AIO_TS + 30,
        );
        assert_eq!(values(&out.writes), vec![(319, 0), (320, 2359), (318, 1)]);
        assert!(!out.charge_blocked);
    }

    #[test]
    fn a_charge_pause_over_a_users_window_still_restores_it() {
        // Joined from a discharge pause captured over a Timed Discharge: the
        // record owes that window back, so when only the cap is left it puts
        // the window back rather than narrowing over it (code review, 11 Dec,
        // 2nd round, #1), and keeps trying until it reads back.
        let mut hold = None;
        let mut retry = NativePauseRetry::default();
        apply(
            &aio_snap(2, 1900, 1600, AIO_TS),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE | OWNER_DISCHARGE),
            AIO_TS,
        );
        let out = apply(
            &aio_snap(3, 0, 2359, AIO_TS + 30),
            &mut hold,
            &mut retry,
            owners(OWNER_CHARGE),
            AIO_TS + 30,
        );
        assert_eq!(
            values(&out.writes),
            vec![(318, 2), (319, 1900), (320, 1600)]
        );
        // A mismatch is not taken as the window being let go.
        let out = apply(
            &aio_snap(0, 0, 0, AIO_TS + 60),
            &mut hold,
            &mut retry,
            owners(0),
            AIO_TS + 60,
        );
        assert!(hold.is_some());
        assert!(!out.charge_blocked);
        // The window reads back: done.
        apply(
            &aio_snap(2, 1900, 1600, AIO_TS + 90),
            &mut hold,
            &mut retry,
            owners(0),
            AIO_TS + 90,
        );
        assert!(hold.is_none());
    }

    #[test]
    fn a_released_charge_pause_someone_replaced_is_let_go() {
        let mut hold = charge_only((0, 0, 0));
        let mut retry = NativePauseRetry::default();
        let out = apply(
            &aio_snap(1, 0, 2359, AIO_TS + 30),
            &mut hold,
            &mut retry,
            owners(0),
            AIO_TS + 30,
        );
        assert_eq!(values(&out.writes), vec![(318, 0), (319, 0), (320, 0)]);
        // Before the restore reads back, the user arms their own pause.
        let out = apply(
            &aio_snap(2, 1900, 1600, AIO_TS + 60),
            &mut hold,
            &mut retry,
            owners(0),
            AIO_TS + 60,
        );
        assert!(out.writes.is_empty(), "{:?}", out.writes);
        assert!(hold.is_none());
        assert!(retry.gave_up.is_none());
    }

    fn cap_capture(serial: &str, mode_only: bool) -> crate::inverter::charge_cap::ChargeCapHold {
        crate::inverter::charge_cap::ChargeCapHold {
            inverter_serial: serial.into(),
            device_type_code: "8001".into(),
            prior_slot_start: 1600,
            prior_slot_end: 1900,
            mode_only,
        }
    }

    #[test]
    fn an_old_charge_cap_capture_becomes_the_records_charge_owner() {
        let record = merge_charge_cap_capture(None, cap_capture("AIO-1", false)).unwrap();
        assert_eq!(record.owners, OWNER_CHARGE);
        assert_eq!(record.prior(), (0, 1600, 1900));
        assert_eq!(record.applied(), (1, 0, 2359));
        assert!(!record.dispatch_hold);

        let record = merge_charge_cap_capture(None, cap_capture("AC-1", true)).unwrap();
        assert!(record.mode_only);
        assert_eq!(record.prior(), (0, 0, 0));
        assert_eq!(record.applied(), (1, 0, 0));
    }

    #[test]
    fn an_old_charge_cap_capture_under_a_dispatch_pause_merges() {
        // Before phase 4 the AIO hold captured the cap's mode 1 as its prior
        // and paused with mode 2. Merged, the record holds both and restores
        // to what was there before the cap.
        let dispatch = NativePauseHold {
            prior_mode: 1,
            prior_start: 0,
            prior_end: 2359,
            ..NativePauseHold::from_legacy_dispatch(&DispatchHoldNative {
                inverter_serial: "AIO-1".into(),
                device_type_code: "8001".into(),
                prior_mode: 1,
                prior_slot_start: 0,
                prior_slot_end: 2359,
            })
        };
        let merged =
            merge_charge_cap_capture(Some(dispatch.clone()), cap_capture("AIO-1", false)).unwrap();
        assert_eq!(merged.owners, OWNER_CHARGE | OWNER_DISCHARGE);
        assert_eq!(merged.prior(), (0, 1600, 1900));
        assert_eq!(merged.applied(), (3, 0, 2359));
        assert!(merged.dispatch_hold);

        // A record for another inverter, or one that didn't capture the
        // cap's pause, wins unchanged.
        assert_eq!(
            merge_charge_cap_capture(Some(dispatch.clone()), cap_capture("OTHER", false)),
            Some(dispatch.clone())
        );
        let plain = NativePauseHold {
            prior_mode: 0,
            ..dispatch
        };
        assert_eq!(
            merge_charge_cap_capture(Some(plain.clone()), cap_capture("AIO-1", false)),
            Some(plain)
        );
    }
}
