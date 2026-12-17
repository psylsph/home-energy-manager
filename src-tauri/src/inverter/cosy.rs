//! Cosy charging mode (Octopus Cosy tariff slots).
//!
//! The schedule is written into the inverter's own charge slot 1 registers so
//! the inverter follows it independently:
//!
//! - **In a slot**: write the current slot's times, enable charge and the target
//!   SOC.
//! - **Not in a slot**: preload the NEXT upcoming slot's times with charging
//!   on (the charge target flag off), or clear the registers if there is none.
//!   If HEM loses the inverter or stops, the inverter still charges in that
//!   window by itself (issue #554).
//! - **Cosy switched off between windows**: take the armed preload back out,
//!   unless slot 1 no longer holds it (then it is simply forgotten). The
//!   preloaded window is kept on disk so this survives a restart.
//!
//! [`plan_cosy_step`] decides what this cycle does and is pure;
//! [`run_cosy_step`] applies it (arbitration, writes, state updates) over any
//! [`RegisterWriteExecutor`], so it is testable without a socket.

use std::sync::Arc;
use std::time::Duration;

use crate::inverter::encoder::RegisterWrite;
use crate::inverter::model::{DeviceType, InverterSnapshot, ScheduleSlot};
use crate::inverter::poll::AppState;
use crate::inverter::state_machines::{
    clear_cosy_slot_registers, cosy_slot_register_writes, execute_register_writes,
    persist_cosy_active, DischargeControlArbiter, DischargeControlOwner, RegisterWriteExecutor,
};
use crate::modbus::registers::{
    HR_3PH_AC_CHARGE_ENABLE, HR_3PH_FORCE_CHARGE_ENABLE, HR_3PH_FORCE_DISCHARGE_ENABLE,
    HR_BATTERY_POWER_MODE, HR_ENABLE_CHARGE, HR_ENABLE_CHARGE_TARGET, HR_ENABLE_DISCHARGE,
};
use crate::settings::{find_next_cosy_slot, CosySlot};

/// Gap between register writes to the inverter (real dongles need ~1.5 s).
pub(crate) const COSY_WRITE_GAP: Duration = Duration::from_millis(1500);

/// Everything a cycle's decision depends on.
pub(crate) struct CosyInputs<'a> {
    pub enabled: bool,
    pub slots: &'a [CosySlot],
    pub now_minutes: u16,
    /// A cosy slot is currently being driven (the flag the previous cycles set).
    pub cosy_active: bool,
    /// The window already preloaded into the inverter, if any. The window
    /// itself rather than its place in the list, so an edited window is
    /// loaded again.
    pub last_preloaded: Option<&'a CosySlot>,
    /// Timed Export owns the discharge-control registers this cycle.
    pub timed_export_owns_discharge: bool,
    /// Another controller's export the inverter is set up for, when HEM's own
    /// export is not what did it (issue #501). Exiting the slot must then
    /// leave the discharge controls alone.
    pub other_export: Option<ScheduleSlot>,
    /// Charge slot 1 as read this poll, when that read can be Cosy's own
    /// preload. `None` skips the read-back check: another HEM feature (an Auto
    /// Winter burst, a smart-charge top-up, the Planner's live plan) owns slot
    /// 1 this poll, or the snapshot can't say.
    pub current_charge_slot: Option<ScheduleSlot>,
    /// A previous poll already logged this preload reading back wrong. The
    /// rewrite still goes out (it is the only way to recover a lost write or a
    /// dongle serving a stale frame); only the log drops to debug, so a broken
    /// path doesn't fill the log one line per poll.
    pub preload_mismatch_logged: bool,
    pub device_type: DeviceType,
    /// HEM's own Timed Export windows, when its schedule is on. A Cosy window
    /// overlapping one is preloaded with charging off (issue #289 priority).
    pub export_windows: &'a [ScheduleSlot],
}

/// What this cycle should do.
#[derive(Debug)]
pub(crate) enum CosyStep {
    /// Nothing to do.
    Idle,
    /// A slot has just started: write its times and enable charging.
    Enter { writes: Vec<RegisterWrite> },
    /// The slot has ended (or Cosy was switched off while active): disable
    /// charging and preload the next slot, or clear the registers.
    Exit {
        writes: Vec<RegisterWrite>,
        /// The window to remember as preloaded once the exit succeeds.
        next_preloaded: Option<CosySlot>,
    },
    /// Idle, and the next upcoming slot changed: load it with charge disabled.
    Preload {
        slot: CosySlot,
        writes: Vec<RegisterWrite>,
    },
    /// Take a preloaded slot back out (times cleared, charging off): no
    /// upcoming slot any more, Cosy switched off, or Timed Export owns the
    /// window the armed preload would start.
    ClearPreload { writes: Vec<RegisterWrite> },
    /// Cosy is off and its preload has already gone from slot 1 (cleared, or
    /// replaced by someone else's window): forget it without a write.
    ForgetPreload,
}

fn describe(slot: &CosySlot) -> String {
    format!(
        "{}:{:02}-{}:{:02}",
        slot.start_hour, slot.start_minute, slot.end_hour, slot.end_minute
    )
}

/// `13:00-16:00`, as the read-back of charge slot 1 holds it.
fn describe_schedule(slot: &ScheduleSlot) -> String {
    format!(
        "{:02}:{:02}-{:02}:{:02}",
        slot.start_hour, slot.start_minute, slot.end_hour, slot.end_minute
    )
}

/// Whether the charge slot 1 read-back still holds the times Cosy preloaded.
/// Only the times: the target isn't written on every model, and a charge flag
/// switched off by hand between windows is the user's, so a lost preload is
/// judged by its window alone.
fn times_match(read: &ScheduleSlot, expected: &CosySlot) -> bool {
    read.start_hour == expected.start_hour
        && read.start_minute == expected.start_minute
        && read.end_hour == expected.end_hour
        && read.end_minute == expected.end_minute
}

/// What the poll loop hands Cosy about slot 1 this poll (issue #501): another
/// controller's export the slot-end exit must leave alone, and the charge
/// slot 1 read the preload check may trust. `hem_owns_export` is
/// [`crate::inverter::state_machines::hem_export_may_be_armed`];
/// `slot_one_owned_elsewhere` is an Auto Winter burst, a smart-charge top-up
/// or the Planner's live plan (whose slot still reads back as its own writes).
/// Pure, so the poll's wiring is tested without a read loop.
pub(crate) fn cosy_slot_one_inputs(
    snapshot: &InverterSnapshot,
    minute_of_day: u16,
    hem_owns_export: bool,
    slot_one_owned_elsewhere: bool,
) -> (Option<ScheduleSlot>, Option<ScheduleSlot>) {
    let other_export = crate::inverter::state_machines::other_controller_export(
        snapshot,
        minute_of_day,
        hem_owns_export,
    );
    let read_back = if slot_one_owned_elsewhere {
        None
    } else {
        snapshot.charge_slots.first().cloned()
    };
    (other_export, read_back)
}

/// Whether slot 1 reads as Cosy's preload being gone rather than as a window
/// someone wrote deliberately (issue #501). Cosy only ever puts one of its own
/// configured windows in slot 1, so a cleared slot or one of those windows is
/// a lost or portal-restored preload. A different window was written by
/// something else (the GivEnergy app's own schedule, a slot saved by hand) and
/// is left alone rather than rewritten one poll later; HEM's own automatic
/// writers are excluded by the caller. Cosy writes its own slot at the next
/// boundary anyway.
fn preload_is_gone(read: &ScheduleSlot, slots: &[CosySlot]) -> bool {
    if !read.is_configured() {
        return true;
    }
    slots
        .iter()
        .any(|slot| slot.enabled && times_match(read, slot))
}

/// The slot containing `now_minutes`. With Cosy disabled this is always `None`,
/// so a lingering `cosy_active` flag is cleared on the next poll (otherwise the
/// inverter stays force-charging after switching away from Cosy mode).
fn current_slot<'a>(i: &CosyInputs<'a>) -> Option<(usize, &'a CosySlot)> {
    if !i.enabled {
        return None;
    }
    running_slot(i.slots, i.now_minutes)
}

/// The enabled slot that contains `now_minutes`, if any. The one definition of
/// "a slot is running", shared by the planner and the blocked-slot alert so
/// the two cannot disagree.
fn running_slot(slots: &[CosySlot], now_minutes: u16) -> Option<(usize, &CosySlot)> {
    slots
        .iter()
        .enumerate()
        .find(|(_, s)| s.enabled && s.contains_minutes(now_minutes))
}

/// Decide this cycle's step. Pure apart from logging.
pub(crate) fn plan_cosy_step(i: &CosyInputs<'_>) -> CosyStep {
    let current = current_slot(i);
    let in_slot = current.is_some();

    if let (Some((slot_idx, slot)), false) = (current, i.cosy_active) {
        if i.timed_export_owns_discharge {
            // A scheduled Timed Export window outranks Timed Charge (issue
            // #289): do not start charging until it has released the inverter.
            // This window's preload is armed (issue #554), so the inverter
            // would start it by itself: take it back out first.
            if i.last_preloaded == Some(slot) {
                tracing::info!(
                    "Cosy: Timed Export owns the window - taking out the preloaded slot {} ({}) until it lets go",
                    slot_idx,
                    describe(slot)
                );
                return CosyStep::ClearPreload {
                    writes: clear_cosy_slot_registers(i.device_type),
                };
            }
            tracing::debug!("Cosy: not entering slot {slot_idx} — Timed Export owns the window");
            return CosyStep::Idle;
        }
        tracing::info!(
            "Cosy: entering slot {} ({}), target SOC {}%",
            slot_idx,
            describe(slot),
            slot.target_soc
        );
        return CosyStep::Enter {
            writes: cosy_slot_register_writes(slot, i.device_type, true, false),
        };
    }

    if i.cosy_active && !in_slot {
        return plan_exit(i);
    }

    if !in_slot && !i.cosy_active {
        return plan_idle_preload(i);
    }

    // Already in an active cosy slot.
    CosyStep::Idle
}

fn plan_exit(i: &CosyInputs<'_>) -> CosyStep {
    // Another controller's export is still armed (issue #501): disabling the
    // charge side is harmless, but restoring Eco would cut its window short.
    // HEM's own armed export is already covered by
    // `timed_export_owns_discharge`, so the two never overlap.
    let other_export = i
        .other_export
        .as_ref()
        .filter(|_| !i.timed_export_owns_discharge);
    let defer_discharge = i.timed_export_owns_discharge || other_export.is_some();
    if let Some(other) = other_export {
        tracing::info!(
            "Cosy: exiting slot, charging off — leaving the discharge controls alone for the export set up {}",
            describe_schedule(other)
        );
    } else if i.timed_export_owns_discharge {
        tracing::info!(
            "Cosy: exiting slot, charging off — Timed Export owns the discharge controls"
        );
    } else {
        tracing::info!("Cosy: exiting slot, restoring Eco mode");
    }
    // First, disable charge and the charge target.
    let mut writes = vec![
        RegisterWrite {
            address: HR_ENABLE_CHARGE,
            value: 0,
        },
        RegisterWrite {
            address: HR_ENABLE_CHARGE_TARGET,
            value: 0,
        },
    ];
    // Three-phase models also clear their force flags, except the discharge
    // flag, which belongs to Timed Export while it owns the current window
    // (issue #289: scheduled Timed Export outranks Timed Charge) or to
    // another controller's export that is set up (issue #501).
    if i.device_type.uses_three_phase_schedule_slots() {
        writes.push(RegisterWrite {
            address: HR_3PH_FORCE_CHARGE_ENABLE,
            value: 0,
        });
        writes.push(RegisterWrite {
            address: HR_3PH_AC_CHARGE_ENABLE,
            value: 0,
        });
        if !defer_discharge {
            writes.push(RegisterWrite {
                address: HR_3PH_FORCE_DISCHARGE_ENABLE,
                value: 0,
            });
        }
    }
    // Restore Eco and clear enable_discharge to match CosyExit, but only when
    // nothing else owns the discharge-control registers this cycle. A
    // lower-priority automation must not cancel an active export window.
    if !defer_discharge {
        writes.push(RegisterWrite {
            address: HR_BATTERY_POWER_MODE,
            value: 1,
        });
        writes.push(RegisterWrite {
            address: HR_ENABLE_DISCHARGE,
            value: 0,
        });
    } else {
        tracing::debug!("Cosy: deferring Eco restore — the discharge controls belong to an export");
    }

    // Then preload the next slot (charge disabled so the inverter doesn't act on
    // it yet), or clear the registers. Cosy switched off while active: clear.
    let next = if i.enabled {
        find_next_cosy_slot(i.now_minutes, i.slots)
    } else {
        None
    };
    let next_preloaded = next.map(|(_, slot, _)| slot.clone());
    match next {
        Some((idx, slot, minutes_until)) => {
            tracing::info!(
                "Cosy: preloading next slot {} ({}) in {} min",
                idx,
                describe(slot),
                minutes_until
            );
            writes.extend(preload_writes(i, slot));
        }
        None => {
            if i.enabled {
                tracing::info!("Cosy: no upcoming slot - clearing charge slot registers");
            }
            writes.extend(clear_cosy_slot_registers(i.device_type));
        }
    }
    CosyStep::Exit {
        writes,
        next_preloaded,
    }
}

fn plan_idle_preload(i: &CosyInputs<'_>) -> CosyStep {
    if !i.enabled {
        return plan_disabled_preload(i);
    }
    // Only re-writes when the "next upcoming slot" index changes (e.g. after a
    // slot ends, or on the first poll after connect).
    let next = find_next_cosy_slot(i.now_minutes, i.slots);
    if next.map(|(_, slot, _)| slot) == i.last_preloaded {
        // The inverter may have lost the preloaded slot (a dongle write that
        // never landed, a reset) or the portal may have put back the slot that
        // was there before (issue #501). Only a cleared slot or one of Cosy's
        // own windows counts as that: a different window was written
        // deliberately and is left alone. Rewriting the desired preload is
        // harmless, so one read is enough here. `current_charge_slot` is None
        // when another HEM feature owns slot 1 this poll (an Auto Winter
        // burst, a smart-charge top-up, the Planner's live plan).
        if let (Some((idx, slot, _)), Some(read)) = (next, &i.current_charge_slot) {
            if !times_match(read, slot) && preload_is_gone(read, i.slots) {
                if i.preload_mismatch_logged {
                    tracing::debug!(
                        "Cosy: preloaded slot {} ({}) still reads back as {} — rewriting it",
                        idx,
                        describe(slot),
                        describe_schedule(read)
                    );
                } else {
                    tracing::warn!(
                        "Cosy: preloaded slot {} ({}) reads back as {} — rewriting it",
                        idx,
                        describe(slot),
                        describe_schedule(read)
                    );
                }
                return CosyStep::Preload {
                    slot: slot.clone(),
                    writes: preload_writes(i, slot),
                };
            }
        }
        return CosyStep::Idle;
    }
    match next {
        Some((idx, slot, minutes_until)) => {
            tracing::info!(
                "Cosy: preloading next slot {} ({}) in {} min",
                idx,
                describe(slot),
                minutes_until
            );
            CosyStep::Preload {
                slot: slot.clone(),
                writes: preload_writes(i, slot),
            }
        }
        // No upcoming slot: clear the registers (only reached when one had been
        // preloaded, since `None != last_preloaded`).
        None => {
            tracing::info!("Cosy: no upcoming slot - clearing charge slot registers");
            CosyStep::ClearPreload {
                writes: clear_cosy_slot_registers(i.device_type),
            }
        }
    }
}

/// The preload of `slot`: armed unless it overlaps one of HEM's own export
/// windows, which outrank Cosy (issue #289) and which an armed slot would cut
/// into at the window's open, before HEM's poll could stop it.
fn preload_writes(i: &CosyInputs<'_>, slot: &CosySlot) -> Vec<RegisterWrite> {
    let overlaps_export = (0..24 * 60).any(|minute| {
        slot.contains_minutes(minute)
            && crate::inverter::state_machines::export_window_contains(i.export_windows, minute)
    });
    if overlaps_export {
        tracing::info!(
            "Cosy: {} overlaps the Timed Export schedule - preloading it with charging off",
            describe(slot)
        );
    }
    cosy_slot_register_writes(slot, i.device_type, false, !overlaps_export)
}

/// Cosy is off but left a window armed in slot 1 (issue #554): clear it while
/// slot 1 still reads as that window, forget it once it has gone (cleared, or
/// someone else's window written since, which is theirs and stays), and wait
/// while another HEM feature holds slot 1 this poll.
fn plan_disabled_preload(i: &CosyInputs<'_>) -> CosyStep {
    let (Some(preloaded), Some(read)) = (i.last_preloaded, &i.current_charge_slot) else {
        return CosyStep::Idle;
    };
    // Any of Cosy's own windows counts, as for the read-back check: the
    // portal can put back an earlier (armed) one.
    if times_match(read, preloaded) || (read.is_configured() && preload_is_gone(read, i.slots)) {
        tracing::info!(
            "Cosy: switched off - clearing the preloaded slot {}",
            describe(preloaded)
        );
        CosyStep::ClearPreload {
            writes: clear_cosy_slot_registers(i.device_type),
        }
    } else {
        tracing::info!(
            "Cosy: switched off - the preloaded slot {} has gone (slot 1 reads {}), nothing to clear",
            describe(preloaded),
            describe_schedule(read)
        );
        CosyStep::ForgetPreload
    }
}

/// Remember `slot` as the preloaded window, in memory and on disk.
fn set_preloaded(last_preloaded: &mut Option<CosySlot>, slot: Option<CosySlot>) {
    if *last_preloaded != slot {
        crate::inverter::state_machines::persist_cosy_preloaded(slot.clone());
        *last_preloaded = slot;
    }
}

/// Apply a step: take the discharge-control domain, write, and on success
/// update the shared `cosy_active` flag (persisting it) and the preloaded-slot
/// tracker. A failed write leaves the state untouched so the next cycle retries.
pub(crate) async fn run_cosy_step<W: RegisterWriteExecutor>(
    step: CosyStep,
    state: &Arc<AppState>,
    writer: &mut W,
    arbiter: &mut DischargeControlArbiter,
    last_preloaded: &mut Option<CosySlot>,
    write_gap: Duration,
) {
    match step {
        CosyStep::Idle => {}
        CosyStep::ForgetPreload => set_preloaded(last_preloaded, None),
        CosyStep::Enter { writes } => {
            if !request_writes(&writes, arbiter) {
                return;
            }
            if execute_register_writes(writer, &writes, "Cosy enter", write_gap).await {
                *state.cosy_active.lock().await = true;
                persist_cosy_active(true);
                // The preloaded slot is now the active one.
                set_preloaded(last_preloaded, None);
            } else {
                tracing::warn!("Cosy: enter writes failed - will retry on next poll");
            }
        }
        CosyStep::Exit {
            writes,
            next_preloaded,
        } => {
            if hard_blocker(*arbiter).is_some() {
                return;
            }
            // Charging always switches off; the work-mode and discharge flags
            // are only restored when nothing else holds the domain.
            let mut writes = writes;
            if arbiter.can_request(DischargeControlOwner::TimedCharge) {
                arbiter.request(DischargeControlOwner::TimedCharge);
            } else if writes.iter().any(is_discharge_domain_write) {
                writes.retain(|w| !is_discharge_domain_write(w));
                if let Some(owner) = arbiter.selected_owner() {
                    tracing::info!(
                        ?owner,
                        "Cosy: slot over, charging off — left the discharge controls alone because {}",
                        deferral_reason(owner)
                    );
                }
            }
            if execute_register_writes(writer, &writes, "Cosy exit", write_gap).await {
                *state.cosy_active.lock().await = false;
                persist_cosy_active(false);
                set_preloaded(last_preloaded, next_preloaded);
            } else {
                tracing::warn!("Cosy: exit writes failed - will retry on next poll");
            }
        }
        CosyStep::Preload { slot, writes, .. } => {
            if request_writes(&writes, arbiter)
                && execute_register_writes(writer, &writes, "Cosy preload", write_gap).await
            {
                set_preloaded(last_preloaded, Some(slot));
            }
        }
        CosyStep::ClearPreload { writes } => {
            if request_writes(&writes, arbiter)
                && execute_register_writes(writer, &writes, "Cosy clear", write_gap).await
            {
                set_preloaded(last_preloaded, None);
            }
        }
    }
}

/// Cosy is off while a hard override holds the domain: apply only a clear
/// or forget of its armed preload.
/// Force and calibration are left alone: both set HR 96 themselves and put it
/// back afterwards. Anything else (an exit, a preload) waits for the blocker
/// to go.
pub(crate) async fn run_disabled_cleanup<W: RegisterWriteExecutor>(
    step: CosyStep,
    arbiter: DischargeControlArbiter,
    writer: &mut W,
    last_preloaded: &mut Option<CosySlot>,
    write_gap: Duration,
) {
    if matches!(
        hard_blocker(arbiter),
        Some(DischargeControlOwner::ManualForce | DischargeControlOwner::Calibration)
    ) {
        return;
    }
    match step {
        CosyStep::ClearPreload { writes } => {
            if execute_register_writes(writer, &writes, "Cosy clear", write_gap).await {
                set_preloaded(last_preloaded, None);
            }
        }
        CosyStep::ForgetPreload => set_preloaded(last_preloaded, None),
        _ => {}
    }
}

/// Owners that genuinely conflict with Cosy charging: an explicit pause, a
/// manual Force action and the safety limiters. Anything below them (a manual
/// mode, a Timed Export claim that is not mid-window) leaves charge-slot
/// writes alone, because those registers sit outside the discharge-control
/// domain.
pub(crate) fn is_hard_override(owner: DischargeControlOwner) -> bool {
    owner > DischargeControlOwner::ManualMode
}

/// The owner, if any, that stops Cosy running at all this poll.
pub(crate) fn hard_blocker(arbiter: DischargeControlArbiter) -> Option<DischargeControlOwner> {
    arbiter.selected_owner().filter(|o| is_hard_override(*o))
}

/// Stable code for the hard override holding Cosy, as exposed on the snapshot
/// (`cosy_blocked_by`) for the UI. Empty for owners that do not stop Cosy.
pub(crate) fn blocker_code(owner: DischargeControlOwner) -> &'static str {
    if is_hard_override(owner) {
        owner.code()
    } else {
        ""
    }
}

/// Whether a write is part of the shared discharge-control domain (the work
/// mode and the discharge-enable flags) rather than the charge side.
fn is_discharge_domain_write(write: &RegisterWrite) -> bool {
    matches!(
        write.address,
        HR_BATTERY_POWER_MODE | HR_ENABLE_DISCHARGE | HR_3PH_FORCE_DISCHARGE_ENABLE
    )
}

/// How long before a Cosy slot starts a blocked Cosy already counts as a slot
/// at risk, so the user can act before the cheap window opens.
pub(crate) const BLOCKED_SLOT_LEAD_MINUTES: u16 = 10;

/// A Cosy slot that is running, or about to start, and so needs charging set.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SlotAtRisk {
    pub index: usize,
    /// True once the slot has begun; false while it is still in the lead-in.
    pub started: bool,
}

/// The slot, if any, that is running now or starts within
/// [`BLOCKED_SLOT_LEAD_MINUTES`] and whose target the battery has not reached.
pub(crate) fn slot_needing_charge(
    slots: &[CosySlot],
    now_minutes: u16,
    soc: f32,
) -> Option<SlotAtRisk> {
    let risk = if let Some((index, _)) = running_slot(slots, now_minutes) {
        SlotAtRisk {
            index,
            started: true,
        }
    } else {
        find_next_cosy_slot(now_minutes, slots)
            .filter(|(_, _, minutes_until)| *minutes_until <= BLOCKED_SLOT_LEAD_MINUTES)
            .map(|(index, _, _)| SlotAtRisk {
                index,
                started: false,
            })?
    };
    // A battery already at the slot's target needs no charge, so nothing is
    // lost if Cosy cannot set it.
    if soc >= f32::from(slots[risk.index].target_soc) {
        return None;
    }
    Some(risk)
}

/// Whether a blocked Cosy has a slot at risk right now (drives the banner).
pub(crate) fn slot_at_risk(
    blocker: Option<DischargeControlOwner>,
    enabled: bool,
    slots: &[CosySlot],
    now_minutes: u16,
    soc: f32,
) -> bool {
    enabled && blocker.is_some() && slot_needing_charge(slots, now_minutes, soc).is_some()
}

/// How long to wait after a failed notification before trying again, so an
/// unreachable channel is not hammered (and the poll loop not stalled on its
/// timeout) every cycle.
pub(crate) const ALERT_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_secs(300);

/// Spaces out retries of a failed notification.
#[derive(Debug, Default)]
pub(crate) struct AlertRetryGate {
    retry_at: Option<std::time::Instant>,
}

impl AlertRetryGate {
    /// Whether a notification may be attempted at `now`.
    pub(crate) fn ready(&self, now: std::time::Instant) -> bool {
        self.retry_at.is_none_or(|at| now >= at)
    }

    /// Record a failed attempt at `now`.
    pub(crate) fn failed(&mut self, now: std::time::Instant) {
        self.retry_at = Some(now + ALERT_RETRY_BACKOFF);
    }

    /// Forget any pending backoff (an attempt succeeded or was not needed).
    pub(crate) fn reset(&mut self) {
        self.retry_at = None;
    }
}

/// One alert, raised the first time a blocked Cosy has a slot at risk.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BlockedSlotAlert {
    pub slot_index: usize,
    pub started: bool,
    pub owner: DischargeControlOwner,
}

/// Decide whether this poll should raise a "Cosy can't start" alert.
/// `notified` remembers the slot already alerted so each slot alerts once,
/// however long the block lasts or how often it clears and returns. It
/// re-arms once no slot is at risk any more (the slot is over).
pub(crate) fn blocked_slot_alert(
    notified: &mut Option<usize>,
    blocker: Option<DischargeControlOwner>,
    enabled: bool,
    slots: &[CosySlot],
    now_minutes: u16,
    soc: f32,
) -> Option<BlockedSlotAlert> {
    let risk = if enabled {
        slot_needing_charge(slots, now_minutes, soc)
    } else {
        None
    };
    let Some(risk) = risk else {
        // No slot at risk (it is over, or Cosy is off): re-arm.
        *notified = None;
        return None;
    };
    let owner = blocker?;
    if *notified == Some(risk.index) {
        return None;
    }
    *notified = Some(risk.index);
    Some(BlockedSlotAlert {
        slot_index: risk.index,
        started: risk.started,
        owner,
    })
}

/// Claim the poll for a charge-side batch. These registers are not in the
/// discharge-control domain, so only a hard override stops them; a lower owner
/// keeps the domain and Cosy simply writes alongside it. An empty batch (a
/// slot whose times could not be encoded) never claims anything.
fn request_writes(writes: &[RegisterWrite], arbiter: &mut DischargeControlArbiter) -> bool {
    if writes.is_empty() || hard_blocker(*arbiter).is_some() {
        return false;
    }
    // Takes the domain when it is free; a soft owner simply keeps it.
    arbiter.request(DischargeControlOwner::TimedCharge);
    true
}

/// A change in whether a hard override (an explicit pause, a manual Force
/// action or a safety limiter) is keeping Cosy from running.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DeferralEvent {
    /// Cosy is enabled but this owner won the poll, so Cosy is skipped.
    Deferred(DischargeControlOwner),
    /// The blocking owner has gone and Cosy can run again.
    Resumed,
}

/// Track which owner (if any) is blocking Cosy and report only *changes*, so
/// the log carries one line per transition instead of one per poll.
/// `blocker` is the hard override holding the poll, `None` when Cosy can run. With Cosy disabled nothing is blocked from the
/// user's point of view, so the tracker resets silently.
pub(crate) fn track_deferral(
    tracker: &mut Option<DischargeControlOwner>,
    blocker: Option<DischargeControlOwner>,
    enabled: bool,
) -> Option<DeferralEvent> {
    if !enabled {
        *tracker = None;
        return None;
    }
    if *tracker == blocker {
        return None;
    }
    let previous = std::mem::replace(tracker, blocker);
    match blocker {
        Some(owner) => Some(DeferralEvent::Deferred(owner)),
        None => previous.map(|_| DeferralEvent::Resumed),
    }
}

/// What the winning owner means to a user wondering why Cosy did nothing.
pub(crate) fn deferral_reason(owner: DischargeControlOwner) -> &'static str {
    match owner {
        DischargeControlOwner::TimedExport => {
            "Timed Export holds the discharge controls (an enabled HEM schedule that is in its window or whose export the inverter is still armed for, a transition in progress, or armed discharge with no slot)"
        }
        DischargeControlOwner::ManualMode => {
            "the inverter is in Timed Demand (Eco with discharge enabled), which is treated as a manually chosen mode whether it was selected in HEM or set elsewhere"
        }
        DischargeControlOwner::ExplicitPause => "a Pause Discharge / battery-pause is in effect",
        DischargeControlOwner::DispatchHold => {
            "the Intelligent Octopus Go hold is pausing the battery while the car smart-charges"
        }
        DischargeControlOwner::ManualForce => "a manual Force Charge / Force Discharge is running",
        DischargeControlOwner::Calibration => "a battery calibration cycle is running",
        DischargeControlOwner::Safety => {
            "a safety limiter (load or temperature) is holding discharge"
        }
        DischargeControlOwner::TimedCharge | DischargeControlOwner::Agile => {
            "another automation holds the discharge controls"
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::test_util::with_isolated_config_dir_async;

    fn slot(sh: u8, sm: u8, eh: u8, em: u8, enabled: bool) -> CosySlot {
        CosySlot {
            enabled,
            start_hour: sh,
            start_minute: sm,
            end_hour: eh,
            end_minute: em,
            target_soc: 90,
        }
    }

    /// The three Cosy windows: 04:00-07:00, 13:00-16:00, 22:00-00:00 (the last
    /// crossing midnight).
    fn cosy_slots() -> Vec<CosySlot> {
        vec![
            slot(4, 0, 7, 0, true),
            slot(13, 0, 16, 0, true),
            slot(22, 0, 0, 0, true),
        ]
    }

    /// Window `index` of [`cosy_slots`], as remembered once preloaded.
    fn pre(index: usize) -> Option<CosySlot> {
        Some(cosy_slots()[index].clone())
    }

    fn at(h: u16, m: u16) -> u16 {
        h * 60 + m
    }

    struct Scenario {
        slots: Vec<CosySlot>,
        enabled: bool,
        now: u16,
        active: bool,
        preloaded: Option<CosySlot>,
        te_owns: bool,
        other_export: Option<ScheduleSlot>,
        read_slot: Option<ScheduleSlot>,
        mismatch_logged: bool,
        device: DeviceType,
        export_windows: Vec<ScheduleSlot>,
    }

    impl Scenario {
        fn new(now: u16) -> Self {
            Self {
                slots: cosy_slots(),
                enabled: true,
                now,
                active: false,
                preloaded: None,
                te_owns: false,
                other_export: None,
                read_slot: None,
                mismatch_logged: false,
                device: DeviceType::Gen2Hybrid,
                export_windows: Vec::new(),
            }
        }
        fn plan(&self) -> CosyStep {
            plan_cosy_step(&CosyInputs {
                enabled: self.enabled,
                slots: &self.slots,
                now_minutes: self.now,
                cosy_active: self.active,
                last_preloaded: self.preloaded.as_ref(),
                timed_export_owns_discharge: self.te_owns,
                other_export: self.other_export.clone(),
                current_charge_slot: self.read_slot.clone(),
                preload_mismatch_logged: self.mismatch_logged,
                device_type: self.device,
                export_windows: &self.export_windows,
            })
        }
    }

    fn schedule_slot(sh: u8, sm: u8, eh: u8, em: u8) -> ScheduleSlot {
        ScheduleSlot {
            enabled: true,
            start_hour: sh,
            start_minute: sm,
            end_hour: eh,
            end_minute: em,
            target_soc: 4,
        }
    }

    fn regs(writes: &[RegisterWrite]) -> Vec<(u16, u16)> {
        writes.iter().map(|w| (w.address, w.value)).collect()
    }

    // ---- entering ------------------------------------------------------------

    #[test]
    fn entering_a_slot_writes_its_times_and_enables_charging() {
        let step = Scenario::new(at(4, 30)).plan();
        let CosyStep::Enter { writes } = step else {
            panic!("expected Enter, got {step:?}");
        };
        let regs = regs(&writes);
        assert!(regs.contains(&(94, 400)), "start: {regs:?}");
        assert!(regs.contains(&(95, 700)), "end: {regs:?}");
        assert!(regs.contains(&(96, 1)), "enable charge: {regs:?}");
        assert!(regs.contains(&(20, 1)), "enable charge target: {regs:?}");
    }

    #[test]
    fn the_slot_start_minute_is_inclusive_and_the_end_minute_exclusive() {
        assert!(matches!(
            Scenario::new(at(4, 0)).plan(),
            CosyStep::Enter { .. }
        ));
        // 07:00 is outside 04:00-07:00 and the next slot is hours away.
        assert!(matches!(
            Scenario::new(at(7, 0)).plan(),
            CosyStep::Preload { .. }
        ));
    }

    #[test]
    fn a_slot_crossing_midnight_is_entered_on_both_sides_of_it() {
        for minute in [at(22, 0), at(23, 59), at(0, 0)] {
            let mut s = Scenario::new(minute);
            s.slots = vec![slot(22, 0, 5, 0, true)];
            assert!(
                matches!(s.plan(), CosyStep::Enter { .. }),
                "minute {minute}"
            );
        }
        let mut s = Scenario::new(at(5, 0));
        s.slots = vec![slot(22, 0, 5, 0, true)];
        assert!(
            !matches!(s.plan(), CosyStep::Enter { .. }),
            "05:00 is the end"
        );
    }

    #[test]
    fn a_disabled_slot_is_never_entered() {
        let mut s = Scenario::new(at(4, 30));
        s.slots = vec![slot(4, 0, 7, 0, false)];
        assert!(matches!(s.plan(), CosyStep::Idle));
    }

    #[test]
    fn a_zero_length_slot_is_never_entered() {
        // Review H9: a slot left at 00:00-00:00 must not charge all day.
        let mut s = Scenario::new(at(12, 0));
        s.slots = vec![slot(0, 0, 0, 0, true)];
        assert!(matches!(s.plan(), CosyStep::Idle));
    }

    #[test]
    fn with_cosy_off_a_slot_is_not_entered() {
        let mut s = Scenario::new(at(4, 30));
        s.enabled = false;
        assert!(matches!(s.plan(), CosyStep::Idle));
    }

    #[test]
    fn an_unencodable_slot_yields_an_empty_enter_batch() {
        let mut s = Scenario::new(at(1, 0));
        s.slots = vec![slot(25, 0, 2, 0, true)];
        let step = s.plan();
        let CosyStep::Enter { writes } = step else {
            panic!("expected Enter, got {step:?}");
        };
        assert!(writes.is_empty());
    }

    #[test]
    fn an_active_slot_with_the_clock_still_inside_it_does_nothing() {
        let mut s = Scenario::new(at(5, 0));
        s.active = true;
        assert!(matches!(s.plan(), CosyStep::Idle));
    }

    // ---- exiting -------------------------------------------------------------

    fn exit_of(s: &Scenario) -> (Vec<(u16, u16)>, Option<CosySlot>) {
        match s.plan() {
            CosyStep::Exit {
                writes,
                next_preloaded,
            } => (regs(&writes), next_preloaded),
            other => panic!("expected Exit, got {other:?}"),
        }
    }

    #[test]
    fn leaving_a_slot_disables_charging_restores_eco_and_preloads_the_next_slot() {
        let mut s = Scenario::new(at(8, 0));
        s.active = true;
        let (writes, next) = exit_of(&s);
        assert!(writes.contains(&(96, 0)), "enable charge off: {writes:?}");
        assert!(writes.contains(&(20, 0)), "charge target off: {writes:?}");
        assert!(writes.contains(&(27, 1)), "Eco: {writes:?}");
        assert!(writes.contains(&(59, 0)), "discharge off: {writes:?}");
        assert!(writes.contains(&(94, 1300)) && writes.contains(&(95, 1600)));
        let pos = |r: (u16, u16)| writes.iter().position(|w| *w == r).unwrap();
        assert!(
            pos((95, 1600)) < pos((96, 1)),
            "charging goes back on only once the next window's times are in: {writes:?}"
        );
        assert_eq!(next, pre(1));
    }

    #[test]
    fn exit_orders_the_disables_before_the_preload() {
        let mut s = Scenario::new(at(8, 0));
        s.active = true;
        let (writes, _) = exit_of(&s);
        let pos = |r: (u16, u16)| writes.iter().position(|w| *w == r).unwrap();
        assert!(pos((96, 0)) < pos((94, 1300)), "{writes:?}");
    }

    #[test]
    fn timed_export_keeps_the_eco_restore_and_discharge_flag_to_itself() {
        let mut s = Scenario::new(at(8, 0));
        s.active = true;
        s.te_owns = true;
        let (writes, _) = exit_of(&s);
        assert!(writes.contains(&(96, 0)), "charge is still disabled");
        assert!(
            !writes.contains(&(27, 1)) && !writes.contains(&(59, 0)),
            "must not cancel an active export window: {writes:?}"
        );
    }

    #[test]
    fn three_phase_exit_clears_the_force_flags() {
        let mut s = Scenario::new(at(8, 0));
        s.active = true;
        s.device = DeviceType::ThreePhase;
        let (writes, _) = exit_of(&s);
        assert!(writes.contains(&(1123, 0)), "force charge: {writes:?}");
        assert!(writes.contains(&(1112, 0)), "AC charge: {writes:?}");
        assert!(writes.contains(&(1122, 0)), "force discharge: {writes:?}");
        assert!(
            writes.contains(&(1113, 1300)),
            "three-phase slot regs: {writes:?}"
        );
    }

    #[test]
    fn three_phase_exit_leaves_the_discharge_flag_when_timed_export_owns_it() {
        let mut s = Scenario::new(at(8, 0));
        s.active = true;
        s.device = DeviceType::ThreePhase;
        s.te_owns = true;
        let (writes, _) = exit_of(&s);
        assert!(writes.contains(&(1123, 0)) && writes.contains(&(1112, 0)));
        assert!(!writes.contains(&(1122, 0)), "{writes:?}");
    }

    #[test]
    fn exit_leaves_the_discharge_controls_alone_for_another_controller_s_export() {
        // Issue #501: Axle's 15:00-16:00 export is still armed when the Cosy
        // slot ends. Restoring Eco cut it short; charging must still switch
        // off and the next slot still be preloaded.
        let mut s = Scenario::new(at(16, 0));
        s.active = true;
        s.other_export = Some(schedule_slot(15, 0, 16, 0));
        let (writes, next) = exit_of(&s);
        assert!(writes.contains(&(96, 0)), "charging off: {writes:?}");
        assert!(writes.contains(&(20, 0)), "charge target off: {writes:?}");
        assert!(
            !writes.contains(&(27, 1)) && !writes.contains(&(59, 0)),
            "must not cancel another controller's export: {writes:?}"
        );
        assert!(
            writes.contains(&(94, 2200)) && writes.contains(&(95, 0)),
            "the next slot is still preloaded: {writes:?}"
        );
        assert_eq!(next, pre(2));
    }

    #[test]
    fn three_phase_exit_leaves_the_force_discharge_flag_for_another_controller() {
        let mut s = Scenario::new(at(16, 0));
        s.active = true;
        s.device = DeviceType::ThreePhase;
        s.other_export = Some(schedule_slot(15, 0, 16, 0));
        let (writes, _) = exit_of(&s);
        assert!(
            writes.contains(&(1123, 0)) && writes.contains(&(1112, 0)),
            "the charge side still switches off: {writes:?}"
        );
        assert!(
            !writes.contains(&(1122, 0)) && !writes.contains(&(27, 1)),
            "{writes:?}"
        );
        assert!(writes.contains(&(1113, 2200)), "{writes:?}");
    }

    #[test]
    fn hem_s_own_armed_export_never_counts_as_another_controller_s() {
        // If Timed Export is what armed the inverter, the Cosy exit defers to
        // it as before, never treating its own export as the other one.
        let mut s = Scenario::new(at(16, 0));
        s.active = true;
        s.te_owns = true;
        s.other_export = Some(schedule_slot(15, 0, 16, 0));
        let (writes, _) = exit_of(&s);
        assert!(!writes.contains(&(27, 1)) && !writes.contains(&(59, 0)));
        assert!(writes.contains(&(96, 0)));
    }

    #[test]
    fn the_incident_shape_defers_with_the_real_export_predicate() {
        // 3 December 2026: the 13:00-15:59 Cosy slot just ended while Axle's
        // 15:00-16:00 rescue export was still running. The real predicate sees
        // it at minute 959, and the exit leaves the discharge controls alone.
        let mut snapshot = crate::inverter::model::InverterSnapshot {
            battery_power_mode: 0,
            enable_discharge: true,
            ..Default::default()
        };
        snapshot.discharge_slots[0] = schedule_slot(15, 0, 16, 0);
        snapshot.charge_slots[0] = schedule_slot(13, 0, 15, 59);
        let other =
            crate::inverter::state_machines::other_controller_export(&snapshot, at(15, 59), false);
        assert!(other.is_some(), "the running export is seen at 15:59");

        let mut s = Scenario::new(at(15, 59));
        s.slots = vec![slot(13, 0, 15, 59, true), slot(22, 0, 0, 0, true)];
        s.active = true;
        s.other_export = other;
        let (writes, next) = exit_of(&s);
        assert!(writes.contains(&(96, 0)), "charging off: {writes:?}");
        assert!(
            !writes.contains(&(27, 1)) && !writes.contains(&(59, 0)),
            "must not cancel Axle's export: {writes:?}"
        );
        assert!(
            writes.contains(&(94, 2200)) && writes.contains(&(95, 0)),
            "the next slot is still preloaded: {writes:?}"
        );
        assert_eq!(next, Some(s.slots[1].clone()));
    }

    #[test]
    fn the_poll_hands_cosy_a_foreign_export_and_only_its_own_slot_one_read() {
        let mut snapshot = crate::inverter::model::InverterSnapshot {
            battery_power_mode: 0,
            enable_discharge: true,
            ..Default::default()
        };
        snapshot.discharge_slots[0] = schedule_slot(15, 0, 16, 0);
        snapshot.charge_slots[0] = schedule_slot(13, 0, 15, 59);
        let times = |slot: Option<ScheduleSlot>| {
            slot.map(|s| (s.start_hour, s.start_minute, s.end_hour, s.end_minute))
        };
        // Another controller's export reaches the exit, and Cosy's own slot 1
        // read is trusted for the preload check.
        let (other, read) = cosy_slot_one_inputs(&snapshot, at(15, 59), false, false);
        assert_eq!(times(other), Some((15, 0, 16, 0)));
        assert_eq!(times(read), Some((13, 0, 15, 59)));
        // HEM's own arm is never the other controller's.
        let (other, read) = cosy_slot_one_inputs(&snapshot, at(15, 59), true, false);
        assert!(other.is_none());
        assert_eq!(times(read), Some((13, 0, 15, 59)));
        // Another HEM feature owning slot 1 (an Auto Winter burst, a top-up,
        // the Planner's live plan) skips the read-back.
        let (_, read) = cosy_slot_one_inputs(&snapshot, at(15, 59), false, true);
        assert!(read.is_none());
    }

    #[test]
    fn exit_with_no_upcoming_slot_clears_the_charge_slot_registers() {
        let mut s = Scenario::new(at(8, 0));
        s.active = true;
        s.slots = vec![slot(4, 0, 7, 0, false)];
        let (writes, next) = exit_of(&s);
        assert!(
            writes.contains(&(94, 0)) && writes.contains(&(95, 0)),
            "{writes:?}"
        );
        assert_eq!(next, None);
    }

    #[test]
    fn switching_cosy_off_while_active_exits_and_clears_rather_than_preloads() {
        let mut s = Scenario::new(at(8, 0));
        s.active = true;
        s.enabled = false;
        let (writes, next) = exit_of(&s);
        assert!(writes.contains(&(96, 0)));
        assert!(writes.contains(&(94, 0)) && writes.contains(&(95, 0)));
        assert!(
            !writes.contains(&(94, 1300)),
            "must not preload: {writes:?}"
        );
        assert_eq!(next, None);
    }

    #[test]
    fn switching_cosy_off_mid_slot_still_exits() {
        // The clock is inside the slot, but disabled Cosy counts as "no slot".
        let mut s = Scenario::new(at(5, 0));
        s.active = true;
        s.enabled = false;
        assert!(matches!(s.plan(), CosyStep::Exit { .. }));
    }

    // ---- idle preload -----------------------------------------------------------

    #[test]
    fn idle_preloads_the_next_slot_once() {
        let mut s = Scenario::new(at(8, 0));
        let step = s.plan();
        let CosyStep::Preload { slot, writes } = step else {
            panic!("expected Preload, got {step:?}");
        };
        assert_eq!(slot, cosy_slots()[1]);
        let writes = regs(&writes);
        assert!(writes.contains(&(94, 1300)) && writes.contains(&(95, 1600)));

        // Once preloaded, the same next slot is not rewritten.
        s.preloaded = pre(1);
        assert!(matches!(s.plan(), CosyStep::Idle));
    }

    #[test]
    fn idle_repreloads_when_the_next_slot_changes() {
        let mut s = Scenario::new(at(8, 0));
        s.preloaded = pre(0); // the morning slot was loaded; now 13:00 is next
        assert!(matches!(s.plan(), CosyStep::Preload { slot, .. } if slot == cosy_slots()[1]));
    }

    #[test]
    fn the_next_slot_wraps_past_midnight() {
        // 23:59 is in the 22:00-00:00 slot; at 00:00 the next one is 04:00.
        let s = Scenario::new(at(0, 0));
        assert!(matches!(s.plan(), CosyStep::Preload { slot, .. } if slot == cosy_slots()[0]));
    }

    #[test]
    fn idle_does_nothing_when_cosy_is_off() {
        let mut s = Scenario::new(at(8, 0));
        s.enabled = false;
        assert!(matches!(s.plan(), CosyStep::Idle));
    }

    #[test]
    fn idle_with_no_slots_and_nothing_preloaded_does_nothing() {
        let mut s = Scenario::new(at(8, 0));
        s.slots = Vec::new();
        assert!(matches!(s.plan(), CosyStep::Idle));
    }

    #[test]
    fn idle_clears_a_preloaded_slot_that_no_longer_exists() {
        let mut s = Scenario::new(at(8, 0));
        s.slots = vec![slot(4, 0, 7, 0, false)];
        s.preloaded = pre(1);
        let step = s.plan();
        let CosyStep::ClearPreload { writes } = step else {
            panic!("expected ClearPreload, got {step:?}");
        };
        let writes = regs(&writes);
        assert!(writes.contains(&(94, 0)) && writes.contains(&(95, 0)));
    }

    // ---- read-back of the preloaded slot ------------------------------------

    #[test]
    fn a_preload_that_reads_back_as_a_cosy_window_is_written_again() {
        // The portal puts back the window that was in slot 1 before Cosy
        // preloaded the next one (issue #501): Cosy's own slot, so it is a
        // lost preload.
        let mut s = Scenario::new(at(8, 0));
        s.preloaded = pre(1);
        s.read_slot = Some(schedule_slot(4, 0, 7, 0));
        let step = s.plan();
        let CosyStep::Preload { slot, writes } = step else {
            panic!("expected Preload, got {step:?}");
        };
        assert_eq!(slot, cosy_slots()[1]);
        let writes = regs(&writes);
        assert!(
            writes.contains(&(94, 1300)) && writes.contains(&(95, 1600)),
            "{writes:?}"
        );
    }

    #[test]
    fn a_preload_replaced_by_another_features_window_is_left_alone() {
        // The Planner writes charge slot 1 for the cheap window and arms Timed
        // Charge; rewriting Cosy's next slot over it would undo that write one
        // poll later. A window that is none of Cosy's own is theirs.
        let mut s = Scenario::new(at(8, 0));
        s.preloaded = pre(1);
        s.read_slot = Some(schedule_slot(0, 30, 5, 30));
        assert!(matches!(s.plan(), CosyStep::Idle));
    }

    #[test]
    fn a_cleared_preload_is_written_again() {
        let mut s = Scenario::new(at(8, 0));
        s.preloaded = pre(1);
        s.read_slot = Some(ScheduleSlot::default());
        assert!(matches!(s.plan(), CosyStep::Preload { slot, .. } if slot == cosy_slots()[1]));
    }

    #[test]
    fn a_preload_that_reads_back_correctly_does_nothing() {
        let mut s = Scenario::new(at(8, 0));
        s.preloaded = pre(1);
        s.read_slot = Some(schedule_slot(13, 0, 16, 0));
        assert!(matches!(s.plan(), CosyStep::Idle));
    }

    #[test]
    fn the_read_back_compares_only_the_times_cosy_wrote() {
        // The read-back judges a preload by its window alone: the enable
        // flag and target SOC are not Cosy's to check.
        let mut s = Scenario::new(at(8, 0));
        s.preloaded = pre(1);
        let mut read = schedule_slot(13, 0, 16, 0);
        read.enabled = false;
        read.target_soc = 4;
        s.read_slot = Some(read);
        assert!(matches!(s.plan(), CosyStep::Idle));
    }

    #[test]
    fn the_read_back_is_not_checked_while_a_slot_is_running() {
        let mut s = Scenario::new(at(14, 0));
        s.active = true;
        s.read_slot = Some(ScheduleSlot::default());
        assert!(matches!(s.plan(), CosyStep::Idle));
    }

    #[test]
    fn a_preload_gone_when_cosy_is_switched_off_is_forgotten_not_rewritten() {
        let mut s = Scenario::new(at(8, 0));
        s.enabled = false;
        s.preloaded = pre(1);
        s.read_slot = Some(ScheduleSlot::default());
        assert!(matches!(s.plan(), CosyStep::ForgetPreload));
    }

    // ---- an armed preload (issue #554) ----------------------------------------

    /// The registers of the Preload step `s` plans.
    fn preload_writes(s: &Scenario) -> Vec<(u16, u16)> {
        match s.plan() {
            CosyStep::Preload { writes, .. } => regs(&writes),
            other => panic!("expected Preload, got {other:?}"),
        }
    }

    #[test]
    fn a_preload_switches_charging_on_so_the_inverter_charges_without_hem() {
        // HEM lost the network at 01:45 and the 04:00 window never charged
        // because the preloaded slot had charging off (issue #554).
        let writes = preload_writes(&Scenario::new(at(8, 0)));
        assert!(
            writes.contains(&(94, 1300)) && writes.contains(&(95, 1600)),
            "{writes:?}"
        );
        assert_eq!(
            writes.last(),
            Some(&(96, 1)),
            "charging on, last: {writes:?}"
        );
        assert!(
            writes.contains(&(20, 0)),
            "the charge target flag stays off between windows: {writes:?}"
        );
        assert!(!writes.contains(&(20, 1)), "{writes:?}");
    }

    #[test]
    fn a_preload_carries_the_target_where_the_model_honours_it_without_the_flag() {
        let mut s = Scenario::new(at(8, 0));
        s.slots[1].target_soc = 80;
        s.device = DeviceType::Gen3Hybrid;
        let writes = preload_writes(&s);
        assert!(writes.contains(&(116, 80)), "global target: {writes:?}");
        assert!(
            writes.contains(&(242, 80)),
            "slot 1's own target: {writes:?}"
        );

        s.device = DeviceType::Gen2Hybrid;
        let writes = preload_writes(&s);
        assert!(
            !writes.iter().any(|(r, _)| *r == 116 || *r == 242),
            "a Gen 2 needs HR 20 for the target, so it isn't sent early: {writes:?}"
        );
    }

    #[test]
    fn a_preload_switches_charging_off_before_it_touches_the_window() {
        // Review of #554: slot 1 may already hold an armed preload. A batch
        // that stops after HR 94 must not leave a half-new window armed.
        let writes = preload_writes(&Scenario::new(at(8, 0)));
        let pos = |r: (u16, u16)| writes.iter().position(|w| *w == r).unwrap();
        assert_eq!(writes.first(), Some(&(96, 0)), "{writes:?}");
        assert!(pos((96, 0)) < pos((94, 1300)), "{writes:?}");
    }

    #[test]
    fn a_window_overlapping_hems_export_schedule_is_preloaded_unarmed() {
        // Timed Export outranks Cosy (issue #289): an armed preload would
        // start charging at the window's open, before HEM's poll can stop it.
        let mut s = Scenario::new(at(8, 0));
        s.export_windows = vec![schedule_slot(15, 0, 17, 0)];
        let writes = preload_writes(&s);
        assert!(
            writes.contains(&(94, 1300)) && writes.contains(&(95, 1600)),
            "{writes:?}"
        );
        assert!(!writes.contains(&(96, 1)), "not armed: {writes:?}");
    }

    #[test]
    fn an_export_window_that_doesnt_touch_the_cosy_window_keeps_it_armed() {
        let mut s = Scenario::new(at(8, 0));
        s.export_windows = vec![schedule_slot(16, 0, 19, 0)];
        assert_eq!(preload_writes(&s).last(), Some(&(96, 1)));
    }

    #[test]
    fn an_export_window_across_midnight_is_seen_overlapping() {
        // 22:00-00:00 Cosy against a 23:30-00:30 export.
        let mut s = Scenario::new(at(20, 0));
        s.export_windows = vec![schedule_slot(23, 30, 0, 30)];
        assert!(!preload_writes(&s).contains(&(96, 1)));
    }

    #[test]
    fn with_cosy_off_any_of_its_own_windows_in_slot_one_is_cleared() {
        // Review of #554: the portal can put back an earlier (armed) Cosy
        // window; it is still Cosy's, so it comes out.
        let mut s = Scenario::new(at(8, 0));
        s.enabled = false;
        s.preloaded = pre(1);
        s.read_slot = Some(schedule_slot(4, 0, 7, 0));
        assert!(matches!(s.plan(), CosyStep::ClearPreload { .. }));
    }

    #[test]
    fn a_three_phase_preload_still_writes_only_the_times() {
        let mut s = Scenario::new(at(8, 0));
        s.device = DeviceType::ThreePhase;
        let writes = preload_writes(&s);
        assert!(
            !writes.iter().any(|(r, _)| *r == 96 || *r == 20),
            "{writes:?}"
        );
    }

    #[test]
    fn the_preload_after_a_window_ends_switches_charging_back_on() {
        let mut s = Scenario::new(at(8, 0));
        s.active = true;
        let (writes, _) = exit_of(&s);
        assert_eq!(writes.last(), Some(&(96, 1)), "{writes:?}");
    }

    #[test]
    fn an_edited_window_is_preloaded_again() {
        // 13:00-16:00 was preloaded, then moved to 14:00-16:00 in the list's
        // same place: the inverter must not charge at the old time.
        let mut s = Scenario::new(at(8, 0));
        s.preloaded = pre(1);
        s.slots[1] = slot(14, 0, 16, 0, true);
        s.read_slot = Some(schedule_slot(13, 0, 16, 0));
        let writes = preload_writes(&s);
        assert!(
            writes.contains(&(94, 1400)) && writes.contains(&(95, 1600)),
            "{writes:?}"
        );
    }

    #[test]
    fn a_new_target_for_the_next_window_is_preloaded_again() {
        let mut s = Scenario::new(at(8, 0));
        s.device = DeviceType::Gen3Hybrid;
        s.preloaded = pre(1);
        s.slots[1].target_soc = 70;
        s.read_slot = Some(schedule_slot(13, 0, 16, 0));
        assert!(preload_writes(&s).contains(&(116, 70)));
    }

    #[test]
    fn switching_cosy_off_between_windows_clears_the_armed_preload() {
        let mut s = Scenario::new(at(8, 0));
        s.enabled = false;
        s.preloaded = pre(1);
        s.read_slot = Some(schedule_slot(13, 0, 16, 0));
        let step = s.plan();
        let CosyStep::ClearPreload { writes } = step else {
            panic!("expected ClearPreload, got {step:?}");
        };
        let writes = regs(&writes);
        assert!(
            writes.contains(&(94, 0)) && writes.contains(&(95, 0)) && writes.contains(&(96, 0)),
            "{writes:?}"
        );
    }

    #[test]
    fn switching_cosy_off_leaves_a_window_someone_else_wrote_since() {
        let mut s = Scenario::new(at(8, 0));
        s.enabled = false;
        s.preloaded = pre(1);
        s.read_slot = Some(schedule_slot(0, 30, 5, 30));
        assert!(matches!(s.plan(), CosyStep::ForgetPreload));
    }

    #[test]
    fn switching_cosy_off_waits_while_another_feature_holds_slot_one() {
        let mut s = Scenario::new(at(8, 0));
        s.enabled = false;
        s.preloaded = pre(1);
        s.read_slot = None;
        assert!(matches!(s.plan(), CosyStep::Idle));
    }

    #[test]
    fn an_untrusted_read_back_skips_the_check() {
        // Another HEM feature (an Auto Winter burst, a smart-charge top-up)
        // is using slot 1 this poll: a different window is theirs, not a
        // lost Cosy preload.
        let mut s = Scenario::new(at(8, 0));
        s.preloaded = pre(1);
        s.read_slot = None;
        assert!(matches!(s.plan(), CosyStep::Idle));
    }

    // ---- run_cosy_step ------------------------------------------------------------

    /// Records every write; fails the write at index `fail_at`, if set.
    #[derive(Default)]
    struct Recorder {
        sent: Vec<(u16, u16)>,
        fail_at: Option<usize>,
    }

    impl RegisterWriteExecutor for Recorder {
        async fn write_register(&mut self, write: &RegisterWrite) -> Result<(), String> {
            if self.fail_at == Some(self.sent.len()) {
                return Err("dongle busy".into());
            }
            self.sent.push((write.address, write.value));
            Ok(())
        }
    }

    struct Rig {
        state: Arc<AppState>,
        writer: Recorder,
        arbiter: DischargeControlArbiter,
        preloaded: Option<CosySlot>,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                state: Arc::new(AppState::new()),
                writer: Recorder::default(),
                arbiter: DischargeControlArbiter::default(),
                preloaded: None,
            }
        }
        async fn run(&mut self, step: CosyStep) {
            run_cosy_step(
                step,
                &self.state,
                &mut self.writer,
                &mut self.arbiter,
                &mut self.preloaded,
                Duration::ZERO,
            )
            .await;
        }
        async fn active(&self) -> bool {
            *self.state.cosy_active.lock().await
        }
        /// The planner's step for `minute`, given the state so far.
        async fn plan_at(&self, minute: u16) -> CosyStep {
            let mut s = Scenario::new(minute);
            s.active = self.active().await;
            s.preloaded = self.preloaded.clone();
            s.plan()
        }
    }

    fn enter_step() -> CosyStep {
        Scenario::new(at(4, 30)).plan()
    }

    fn exit_step() -> CosyStep {
        let mut s = Scenario::new(at(8, 0));
        s.active = true;
        s.plan()
    }

    #[tokio::test]
    async fn a_successful_enter_marks_cosy_active_and_persists_it() {
        with_isolated_config_dir_async(|| async {
            let mut rig = Rig::new();
            rig.preloaded = pre(0);
            rig.run(enter_step()).await;
            assert!(rig.active().await);
            assert!(
                crate::settings::Settings::load().cosy_active_persisted,
                "must survive a restart"
            );
            assert_eq!(
                rig.preloaded, None,
                "the preloaded slot is now the active one"
            );
            assert!(rig.writer.sent.contains(&(96, 1)));
            assert_eq!(
                rig.arbiter.selected_owner(),
                Some(DischargeControlOwner::TimedCharge)
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_failed_enter_changes_no_state_so_the_next_poll_retries() {
        with_isolated_config_dir_async(|| async {
            let mut rig = Rig::new();
            rig.preloaded = pre(0);
            rig.writer.fail_at = Some(2);
            rig.run(enter_step()).await;
            assert!(!rig.active().await);
            assert!(!crate::settings::Settings::load().cosy_active_persisted);
            assert_eq!(rig.preloaded, pre(0));
            assert_eq!(rig.writer.sent.len(), 2, "stops at the first failure");
        })
        .await;
    }

    #[tokio::test]
    async fn an_unencodable_slot_neither_writes_nor_claims_the_domain() {
        with_isolated_config_dir_async(|| async {
            let mut rig = Rig::new();
            let mut s = Scenario::new(at(1, 0));
            s.slots = vec![slot(25, 0, 2, 0, true)];
            rig.run(s.plan()).await;
            assert!(rig.writer.sent.is_empty());
            assert!(!rig.active().await);
            assert_eq!(rig.arbiter.selected_owner(), None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_higher_priority_owner_blocks_every_kind_of_cosy_write() {
        with_isolated_config_dir_async(|| async {
            for step in [enter_step(), exit_step()] {
                let mut rig = Rig::new();
                rig.arbiter.request(DischargeControlOwner::Safety);
                rig.run(step).await;
                assert!(rig.writer.sent.is_empty());
                assert!(!rig.active().await);
            }
            let mut rig = Rig::new();
            rig.arbiter.request(DischargeControlOwner::Safety);
            rig.run(Scenario::new(at(8, 0)).plan()).await; // Preload
            assert!(rig.writer.sent.is_empty());
            assert_eq!(rig.preloaded, None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_successful_exit_clears_the_flag_and_records_the_next_preload() {
        with_isolated_config_dir_async(|| async {
            let mut rig = Rig::new();
            *rig.state.cosy_active.lock().await = true;
            crate::inverter::state_machines::persist_cosy_active(true);
            rig.run(exit_step()).await;
            assert!(!rig.active().await);
            assert!(!crate::settings::Settings::load().cosy_active_persisted);
            assert_eq!(rig.preloaded, pre(1));
            assert!(rig.writer.sent.contains(&(96, 0)));
        })
        .await;
    }

    #[tokio::test]
    async fn a_failed_exit_leaves_cosy_active_so_the_next_poll_retries() {
        with_isolated_config_dir_async(|| async {
            let mut rig = Rig::new();
            *rig.state.cosy_active.lock().await = true;
            rig.preloaded = pre(0);
            rig.writer.fail_at = Some(1);
            rig.run(exit_step()).await;
            assert!(rig.active().await, "must still be flagged active");
            assert_eq!(rig.preloaded, pre(0));
        })
        .await;
    }

    #[tokio::test]
    async fn a_preload_records_the_slot_only_once_the_writes_land() {
        with_isolated_config_dir_async(|| async {
            let mut ok = Rig::new();
            ok.run(Scenario::new(at(8, 0)).plan()).await;
            assert_eq!(ok.preloaded, pre(1));
            assert!(!ok.active().await, "a preload never activates charging");

            let mut failed = Rig::new();
            failed.writer.fail_at = Some(0);
            failed.run(Scenario::new(at(8, 0)).plan()).await;
            assert_eq!(failed.preloaded, None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_preload_that_did_not_stick_is_written_again_on_the_next_poll() {
        with_isolated_config_dir_async(|| async {
            let mut rig = Rig::new();
            rig.run(Scenario::new(at(8, 0)).plan()).await;
            assert_eq!(rig.preloaded, pre(1));
            let first = rig.writer.sent.clone();
            assert_eq!(&first[..3], [(96, 0), (94, 1300), (95, 1600)]);

            // The next poll reads a slot 1 that isn't the one just written.
            let mut s = Scenario::new(at(8, 1));
            s.preloaded = rig.preloaded.clone();
            s.read_slot = Some(ScheduleSlot::default());
            rig.run(s.plan()).await;
            assert_eq!(
                rig.writer.sent,
                [first.clone(), first].concat(),
                "the preload is rewritten, not forgotten"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn clearing_a_preload_forgets_it_only_once_the_writes_land() {
        with_isolated_config_dir_async(|| async {
            let step = || {
                let mut s = Scenario::new(at(8, 0));
                s.slots = vec![slot(4, 0, 7, 0, false)];
                s.preloaded = pre(1);
                s.plan()
            };
            let mut ok = Rig::new();
            ok.preloaded = pre(1);
            ok.run(step()).await;
            assert_eq!(ok.preloaded, None);

            let mut failed = Rig::new();
            failed.preloaded = pre(1);
            failed.writer.fail_at = Some(0);
            failed.run(step()).await;
            assert_eq!(failed.preloaded, pre(1));
        })
        .await;
    }

    #[tokio::test]
    async fn the_preloaded_window_is_kept_on_disk_so_a_restart_can_still_clear_it() {
        // Cosy switched off while HEM couldn't reach the inverter: after a
        // restart HEM must still know the armed preload is its own.
        with_isolated_config_dir_async(|| async {
            let mut rig = Rig::new();
            rig.run(Scenario::new(at(8, 0)).plan()).await;
            assert_eq!(
                crate::settings::Settings::load().cosy_preloaded_slot,
                pre(1)
            );

            let mut s = Scenario::new(at(8, 5));
            s.enabled = false;
            s.preloaded = crate::settings::Settings::load().cosy_preloaded_slot;
            s.read_slot = Some(schedule_slot(13, 0, 16, 0));
            rig.run(s.plan()).await;
            assert_eq!(rig.preloaded, None);
            assert_eq!(crate::settings::Settings::load().cosy_preloaded_slot, None);
        })
        .await;
    }

    #[tokio::test]
    async fn forgetting_a_preload_writes_nothing_and_forgets_it_on_disk() {
        with_isolated_config_dir_async(|| async {
            let mut rig = Rig::new();
            rig.run(Scenario::new(at(8, 0)).plan()).await;
            let sent = rig.writer.sent.len();
            rig.run(CosyStep::ForgetPreload).await;
            assert_eq!(rig.writer.sent.len(), sent);
            assert_eq!(rig.preloaded, None);
            assert_eq!(crate::settings::Settings::load().cosy_preloaded_slot, None);
        })
        .await;
    }

    #[tokio::test]
    async fn cosy_switched_off_under_a_pause_still_takes_its_window_out() {
        // Review of #554: a long pause holds the domain, so Cosy's own steps
        // are skipped; the armed window must not keep charging every day.
        with_isolated_config_dir_async(|| async {
            for owner in [
                DischargeControlOwner::ExplicitPause,
                DischargeControlOwner::DispatchHold,
                DischargeControlOwner::Safety,
            ] {
                let mut rig = Rig::new();
                rig.preloaded = pre(1);
                rig.arbiter.request(owner);
                let mut s = Scenario::new(at(8, 0));
                s.enabled = false;
                s.preloaded = pre(1);
                s.read_slot = Some(schedule_slot(13, 0, 16, 0));
                run_disabled_cleanup(
                    s.plan(),
                    rig.arbiter,
                    &mut rig.writer,
                    &mut rig.preloaded,
                    Duration::ZERO,
                )
                .await;
                assert!(rig.writer.sent.contains(&(96, 0)), "{owner:?}");
                assert_eq!(rig.preloaded, None, "{owner:?}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn the_cosy_off_cleanup_leaves_force_and_calibration_alone() {
        // Both set HR 96 themselves and put it back afterwards.
        with_isolated_config_dir_async(|| async {
            for owner in [
                DischargeControlOwner::ManualForce,
                DischargeControlOwner::Calibration,
            ] {
                let mut rig = Rig::new();
                rig.preloaded = pre(1);
                rig.arbiter.request(owner);
                let mut s = Scenario::new(at(8, 0));
                s.enabled = false;
                s.preloaded = pre(1);
                s.read_slot = Some(schedule_slot(13, 0, 16, 0));
                run_disabled_cleanup(
                    s.plan(),
                    rig.arbiter,
                    &mut rig.writer,
                    &mut rig.preloaded,
                    Duration::ZERO,
                )
                .await;
                assert!(rig.writer.sent.is_empty(), "{owner:?}");
                assert_eq!(rig.preloaded, pre(1), "{owner:?}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn the_cosy_off_cleanup_runs_nothing_else() {
        // Only the clear and the forget: an exit or a preload waits for the
        // blocker to go.
        with_isolated_config_dir_async(|| async {
            let mut rig = Rig::new();
            rig.arbiter.request(DischargeControlOwner::ExplicitPause);
            run_disabled_cleanup(
                Scenario::new(at(8, 0)).plan(),
                rig.arbiter,
                &mut rig.writer,
                &mut rig.preloaded,
                Duration::ZERO,
            )
            .await;
            assert!(rig.writer.sent.is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn an_idle_step_touches_nothing() {
        with_isolated_config_dir_async(|| async {
            let mut rig = Rig::new();
            rig.preloaded = pre(1);
            rig.run(CosyStep::Idle).await;
            assert!(rig.writer.sent.is_empty());
            assert_eq!(rig.preloaded, pre(1));
            assert_eq!(rig.arbiter.selected_owner(), None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_full_day_walks_through_preload_enter_exit_and_preload() {
        // Drive the planner and applier together across the day, feeding the
        // state each step produces into the next, as the poll loop does.
        with_isolated_config_dir_async(|| async {
            let mut rig = Rig::new();
            // 03:00: the morning slot gets preloaded.
            let step = rig.plan_at(at(3, 0)).await;
            rig.run(step).await;
            assert_eq!(rig.preloaded, pre(0));
            // 03:01: nothing more to do.
            let step = rig.plan_at(at(3, 1)).await;
            assert!(matches!(step, CosyStep::Idle));
            // 04:00: the slot starts.
            let step = rig.plan_at(at(4, 0)).await;
            rig.run(step).await;
            assert!(rig.active().await);
            // 05:00: inside the slot, nothing to do.
            let step = rig.plan_at(at(5, 0)).await;
            assert!(matches!(step, CosyStep::Idle));
            // 07:00: the slot ends and the 13:00 slot is preloaded.
            let step = rig.plan_at(at(7, 0)).await;
            rig.run(step).await;
            assert!(!rig.active().await);
            assert_eq!(rig.preloaded, pre(1));
            // 07:01: settled.
            let step = rig.plan_at(at(7, 1)).await;
            assert!(matches!(step, CosyStep::Idle));
        })
        .await;
    }

    #[test]
    fn deferral_is_reported_once_per_blocking_owner() {
        let mut tracker = None;
        let owner = DischargeControlOwner::ManualMode;
        assert_eq!(
            track_deferral(&mut tracker, Some(owner), true),
            Some(DeferralEvent::Deferred(owner))
        );
        // Same blocker on the following polls stays quiet.
        assert_eq!(track_deferral(&mut tracker, Some(owner), true), None);
        assert_eq!(track_deferral(&mut tracker, Some(owner), true), None);
    }

    #[test]
    fn deferral_reports_a_change_of_blocker() {
        let mut tracker = None;
        track_deferral(&mut tracker, Some(DischargeControlOwner::ManualMode), true);
        assert_eq!(
            track_deferral(&mut tracker, Some(DischargeControlOwner::TimedExport), true),
            Some(DeferralEvent::Deferred(DischargeControlOwner::TimedExport))
        );
    }

    #[test]
    fn deferral_reports_resume_once_when_blocker_clears() {
        let mut tracker = None;
        track_deferral(&mut tracker, Some(DischargeControlOwner::TimedExport), true);
        assert_eq!(
            track_deferral(&mut tracker, None, true),
            Some(DeferralEvent::Resumed)
        );
        assert_eq!(track_deferral(&mut tracker, None, true), None);
    }

    #[test]
    fn nothing_is_reported_when_cosy_was_never_blocked() {
        let mut tracker = None;
        assert_eq!(track_deferral(&mut tracker, None, true), None);
    }

    #[test]
    fn disabled_cosy_never_reports_a_deferral() {
        let mut tracker = None;
        assert_eq!(
            track_deferral(&mut tracker, Some(DischargeControlOwner::ManualMode), false),
            None
        );
        assert_eq!(tracker, None);
    }

    #[test]
    fn disabling_cosy_while_blocked_clears_silently() {
        let mut tracker = None;
        track_deferral(&mut tracker, Some(DischargeControlOwner::ManualMode), true);
        assert_eq!(
            track_deferral(&mut tracker, Some(DischargeControlOwner::ManualMode), false),
            None
        );
        assert_eq!(tracker, None);
    }

    #[test]
    fn every_owner_has_a_reason() {
        for owner in [
            DischargeControlOwner::Agile,
            DischargeControlOwner::TimedCharge,
            DischargeControlOwner::TimedExport,
            DischargeControlOwner::ManualMode,
            DischargeControlOwner::ExplicitPause,
            DischargeControlOwner::ManualForce,
            DischargeControlOwner::Safety,
        ] {
            assert!(!deferral_reason(owner).is_empty());
        }
    }

    // ---- ownership: charge side vs discharge-control domain --------------------

    #[test]
    fn only_pause_force_and_safety_are_hard_overrides() {
        for (owner, hard) in [
            (DischargeControlOwner::Agile, false),
            (DischargeControlOwner::TimedCharge, false),
            (DischargeControlOwner::TimedExport, false),
            (DischargeControlOwner::ManualMode, false),
            (DischargeControlOwner::ExplicitPause, true),
            (DischargeControlOwner::ManualForce, true),
            (DischargeControlOwner::Safety, true),
        ] {
            assert_eq!(is_hard_override(owner), hard, "{owner:?}");
        }
    }

    #[test]
    fn hard_blocker_reports_only_hard_winners() {
        let mut arbiter = DischargeControlArbiter::default();
        assert_eq!(hard_blocker(arbiter), None);
        arbiter.request(DischargeControlOwner::ManualMode);
        assert_eq!(hard_blocker(arbiter), None);
        arbiter.request(DischargeControlOwner::ExplicitPause);
        assert_eq!(
            hard_blocker(arbiter),
            Some(DischargeControlOwner::ExplicitPause)
        );
    }

    #[test]
    fn enter_waits_while_timed_export_owns_an_export_window() {
        let mut s = Scenario::new(at(4, 30));
        s.te_owns = true;
        assert!(matches!(s.plan(), CosyStep::Idle));
    }

    #[test]
    fn an_armed_preload_is_taken_out_while_timed_export_owns_its_window() {
        // The preload is armed (issue #554), so the inverter would start the
        // window by itself; Timed Export still outranks it (issue #289).
        let mut s = Scenario::new(at(4, 30));
        s.te_owns = true;
        s.preloaded = pre(0);
        let step = s.plan();
        let CosyStep::ClearPreload { writes } = step else {
            panic!("expected ClearPreload, got {step:?}");
        };
        assert!(regs(&writes).contains(&(96, 0)), "{:?}", regs(&writes));

        // Once taken out, Cosy waits; it enters when the export lets go.
        s.preloaded = None;
        assert!(matches!(s.plan(), CosyStep::Idle));
        s.te_owns = false;
        assert!(matches!(s.plan(), CosyStep::Enter { .. }));
    }

    #[test]
    fn another_windows_preload_is_left_while_timed_export_owns_this_one() {
        let mut s = Scenario::new(at(4, 30));
        s.te_owns = true;
        s.preloaded = pre(1);
        assert!(matches!(s.plan(), CosyStep::Idle));
    }

    #[tokio::test]
    async fn enter_proceeds_when_only_a_manual_mode_or_a_timed_export_claim_holds_the_domain() {
        // The reporter's night: an export set up in the portal. The charge
        // slot does not touch the discharge controls, so it must still be set.
        with_isolated_config_dir_async(|| async {
            for owner in [
                DischargeControlOwner::ManualMode,
                DischargeControlOwner::TimedExport,
            ] {
                let mut rig = Rig::new();
                rig.arbiter.request(owner);
                rig.run(enter_step()).await;
                assert!(rig.active().await, "{owner:?}");
                assert!(rig.writer.sent.contains(&(96, 1)), "{owner:?}");
                assert_eq!(rig.arbiter.selected_owner(), Some(owner), "winner kept");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn every_hard_override_still_blocks_enter_exit_and_preload() {
        with_isolated_config_dir_async(|| async {
            for owner in [
                DischargeControlOwner::ExplicitPause,
                DischargeControlOwner::ManualForce,
                DischargeControlOwner::Safety,
            ] {
                for step in [
                    enter_step(),
                    exit_step(),
                    Scenario::new(at(8, 0)).plan(), // Preload
                ] {
                    let mut rig = Rig::new();
                    rig.arbiter.request(owner);
                    rig.run(step).await;
                    assert!(rig.writer.sent.is_empty(), "{owner:?}");
                    assert!(!rig.active().await, "{owner:?}");
                    assert_eq!(rig.preloaded, None, "{owner:?}");
                }
            }
        })
        .await;
    }

    #[tokio::test]
    async fn exit_under_a_soft_owner_turns_charging_off_but_leaves_the_discharge_controls() {
        with_isolated_config_dir_async(|| async {
            for owner in [
                DischargeControlOwner::ManualMode,
                DischargeControlOwner::TimedExport,
            ] {
                let mut rig = Rig::new();
                *rig.state.cosy_active.lock().await = true;
                crate::inverter::state_machines::persist_cosy_active(true);
                rig.arbiter.request(owner);
                rig.run(exit_step()).await;
                let sent = &rig.writer.sent;
                assert!(sent.contains(&(96, 0)), "charging off: {sent:?}");
                assert!(sent.contains(&(20, 0)), "charge target off: {sent:?}");
                assert!(
                    !sent.iter().any(|(a, _)| *a == 27 || *a == 59),
                    "must not touch HR27/HR59 under {owner:?}: {sent:?}"
                );
                assert!(!rig.active().await, "the slot is over: {owner:?}");
                assert!(rig.preloaded.is_some(), "next slot preloaded: {owner:?}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn exit_with_a_free_domain_still_restores_eco() {
        with_isolated_config_dir_async(|| async {
            let mut rig = Rig::new();
            *rig.state.cosy_active.lock().await = true;
            rig.run(exit_step()).await;
            assert!(rig.writer.sent.contains(&(27, 1)), "{:?}", rig.writer.sent);
            assert!(rig.writer.sent.contains(&(59, 0)), "{:?}", rig.writer.sent);
            assert_eq!(
                rig.arbiter.selected_owner(),
                Some(DischargeControlOwner::TimedCharge)
            );
        })
        .await;
    }

    #[tokio::test]
    async fn preload_and_clear_proceed_under_a_soft_owner() {
        with_isolated_config_dir_async(|| async {
            let mut rig = Rig::new();
            rig.arbiter.request(DischargeControlOwner::ManualMode);
            rig.run(Scenario::new(at(8, 0)).plan()).await; // Preload
            assert!(!rig.writer.sent.is_empty());
            assert!(rig.preloaded.is_some());

            let mut rig = Rig::new();
            rig.arbiter.request(DischargeControlOwner::TimedExport);
            rig.preloaded = pre(0);
            let mut s = Scenario::new(at(8, 0));
            s.slots = Vec::new();
            s.preloaded = pre(0);
            rig.run(s.plan()).await; // ClearPreload
            assert!(!rig.writer.sent.is_empty());
            assert_eq!(rig.preloaded, None);
        })
        .await;
    }

    #[test]
    fn each_hard_override_has_a_distinct_ui_code_and_the_rest_have_none() {
        assert_eq!(blocker_code(DischargeControlOwner::ExplicitPause), "pause");
        assert_eq!(blocker_code(DischargeControlOwner::ManualForce), "force");
        assert_eq!(blocker_code(DischargeControlOwner::Safety), "safety");
        for owner in [
            DischargeControlOwner::Agile,
            DischargeControlOwner::TimedCharge,
            DischargeControlOwner::TimedExport,
            DischargeControlOwner::ManualMode,
        ] {
            assert_eq!(blocker_code(owner), "", "{owner:?}");
            assert!(!is_hard_override(owner));
        }
    }

    // ---- blocked-slot alert ------------------------------------------------

    const PAUSE: DischargeControlOwner = DischargeControlOwner::ExplicitPause;

    #[test]
    fn a_running_slot_needs_charge_and_is_marked_started() {
        let slots = cosy_slots();
        assert_eq!(
            slot_needing_charge(&slots, at(5, 0), 50.0),
            Some(SlotAtRisk {
                index: 0,
                started: true
            })
        );
        // The 22:00-00:00 slot runs to the last minute before midnight and
        // is over at 00:00.
        assert_eq!(
            slot_needing_charge(&slots, at(23, 59), 50.0),
            Some(SlotAtRisk {
                index: 2,
                started: true
            })
        );
        assert_eq!(slot_needing_charge(&slots, at(0, 0), 50.0), None);
    }

    #[test]
    fn a_slot_starting_within_the_lead_time_is_at_risk_but_not_started() {
        let slots = cosy_slots();
        assert_eq!(
            slot_needing_charge(&slots, at(3, 50), 50.0),
            Some(SlotAtRisk {
                index: 0,
                started: false
            })
        );
        assert_eq!(slot_needing_charge(&slots, at(3, 49), 50.0), None);
    }

    #[test]
    fn between_slots_and_for_disabled_slots_nothing_is_at_risk() {
        let slots = cosy_slots();
        assert_eq!(slot_needing_charge(&slots, at(10, 0), 50.0), None);
        let mut off = cosy_slots();
        for slot in &mut off {
            slot.enabled = false;
        }
        assert_eq!(slot_needing_charge(&off, at(5, 0), 50.0), None);
        assert_eq!(slot_needing_charge(&[], at(5, 0), 50.0), None);
    }

    #[test]
    fn the_banner_flag_needs_a_blocker_an_enabled_cosy_and_a_slot_at_risk() {
        let slots = cosy_slots();
        assert!(slot_at_risk(Some(PAUSE), true, &slots, at(5, 0), 50.0));
        assert!(slot_at_risk(Some(PAUSE), true, &slots, at(3, 55), 50.0));
        assert!(!slot_at_risk(None, true, &slots, at(5, 0), 50.0));
        assert!(!slot_at_risk(Some(PAUSE), false, &slots, at(5, 0), 50.0));
        assert!(!slot_at_risk(Some(PAUSE), true, &slots, at(10, 0), 50.0));
    }

    #[test]
    fn a_blocked_running_slot_alerts_once() {
        let slots = cosy_slots();
        let mut notified = None;
        assert_eq!(
            blocked_slot_alert(&mut notified, Some(PAUSE), true, &slots, at(5, 0), 50.0),
            Some(BlockedSlotAlert {
                slot_index: 0,
                started: true,
                owner: PAUSE
            })
        );
        for minute in [at(5, 1), at(5, 2), at(6, 59)] {
            assert_eq!(
                blocked_slot_alert(&mut notified, Some(PAUSE), true, &slots, minute, 50.0),
                None,
                "no repeat at {minute}"
            );
        }
    }

    #[test]
    fn a_block_noticed_in_the_lead_in_alerts_once_across_the_slot_start() {
        let slots = cosy_slots();
        let mut notified = None;
        let first = blocked_slot_alert(&mut notified, Some(PAUSE), true, &slots, at(3, 55), 50.0);
        assert_eq!(first.map(|a| a.started), Some(false));
        assert_eq!(
            blocked_slot_alert(&mut notified, Some(PAUSE), true, &slots, at(4, 0), 50.0),
            None
        );
    }

    #[test]
    fn a_block_that_clears_and_returns_in_the_same_slot_does_not_alert_again() {
        let slots = cosy_slots();
        let mut notified = None;
        blocked_slot_alert(&mut notified, Some(PAUSE), true, &slots, at(5, 0), 50.0);
        assert_eq!(
            blocked_slot_alert(&mut notified, None, true, &slots, at(5, 10), 50.0),
            None
        );
        assert_eq!(
            blocked_slot_alert(&mut notified, Some(PAUSE), true, &slots, at(5, 20), 50.0),
            None
        );
    }

    #[test]
    fn nothing_alerts_without_a_blocker_or_far_from_a_slot_or_with_cosy_off() {
        let slots = cosy_slots();
        let mut notified = None;
        assert_eq!(
            blocked_slot_alert(&mut notified, None, true, &slots, at(5, 0), 50.0),
            None
        );
        assert_eq!(
            blocked_slot_alert(&mut notified, Some(PAUSE), true, &slots, at(10, 0), 50.0),
            None
        );
        assert_eq!(
            blocked_slot_alert(&mut notified, Some(PAUSE), false, &slots, at(5, 0), 50.0),
            None
        );
    }

    #[test]
    fn the_alert_rearms_for_the_next_slot_and_the_next_day() {
        let slots = cosy_slots();
        let mut notified = None;
        assert!(
            blocked_slot_alert(&mut notified, Some(PAUSE), true, &slots, at(5, 0), 50.0).is_some()
        );
        // The slot ends, so the tracker re-arms.
        assert_eq!(
            blocked_slot_alert(&mut notified, Some(PAUSE), true, &slots, at(10, 0), 50.0),
            None
        );
        assert!(notified.is_none());
        // A different slot alerts on its own.
        let second = blocked_slot_alert(&mut notified, Some(PAUSE), true, &slots, at(14, 0), 50.0);
        assert_eq!(second.map(|a| a.slot_index), Some(1));
        // And the first slot alerts again the next day.
        blocked_slot_alert(&mut notified, None, true, &slots, at(18, 0), 50.0);
        assert!(
            blocked_slot_alert(&mut notified, Some(PAUSE), true, &slots, at(5, 0), 50.0).is_some()
        );
    }

    #[test]
    fn a_failed_delivery_can_be_retried_by_clearing_the_tracker() {
        let slots = cosy_slots();
        let mut notified = None;
        assert!(
            blocked_slot_alert(&mut notified, Some(PAUSE), true, &slots, at(5, 0), 50.0).is_some()
        );
        notified = None; // what the poll loop does when delivery fails
        assert!(
            blocked_slot_alert(&mut notified, Some(PAUSE), true, &slots, at(5, 1), 50.0).is_some()
        );
    }

    // ---- battery already full / retry backoff ------------------------------

    #[test]
    fn a_battery_already_at_or_above_the_slot_target_needs_no_charge() {
        let slots = cosy_slots(); // every slot targets 90%
        assert!(slot_needing_charge(&slots, at(5, 0), 89.9).is_some());
        assert_eq!(slot_needing_charge(&slots, at(5, 0), 90.0), None);
        assert_eq!(slot_needing_charge(&slots, at(5, 0), 100.0), None);
        // The lead-in follows the same rule.
        assert_eq!(slot_needing_charge(&slots, at(3, 55), 95.0), None);
    }

    #[test]
    fn a_full_battery_raises_neither_the_banner_flag_nor_an_alert() {
        let slots = cosy_slots();
        assert!(!slot_at_risk(Some(PAUSE), true, &slots, at(5, 0), 100.0));
        let mut notified = None;
        assert_eq!(
            blocked_slot_alert(&mut notified, Some(PAUSE), true, &slots, at(5, 0), 100.0),
            None
        );
    }

    #[test]
    fn a_battery_that_falls_below_the_target_mid_slot_does_alert() {
        let slots = cosy_slots();
        let mut notified = None;
        assert_eq!(
            blocked_slot_alert(&mut notified, Some(PAUSE), true, &slots, at(5, 0), 95.0),
            None
        );
        assert!(
            blocked_slot_alert(&mut notified, Some(PAUSE), true, &slots, at(5, 30), 60.0).is_some()
        );
    }

    #[test]
    fn a_failed_notification_waits_out_the_backoff_before_retrying() {
        let mut gate = AlertRetryGate::default();
        let start = std::time::Instant::now();
        assert!(gate.ready(start), "ready before any failure");
        gate.failed(start);
        assert!(!gate.ready(start));
        assert!(!gate.ready(start + ALERT_RETRY_BACKOFF - std::time::Duration::from_secs(1)));
        assert!(gate.ready(start + ALERT_RETRY_BACKOFF));
    }

    #[test]
    fn a_repeated_failure_restarts_the_backoff_and_a_reset_clears_it() {
        let mut gate = AlertRetryGate::default();
        let start = std::time::Instant::now();
        gate.failed(start);
        let later = start + ALERT_RETRY_BACKOFF;
        assert!(gate.ready(later));
        gate.failed(later);
        assert!(!gate.ready(later + std::time::Duration::from_secs(60)));
        gate.reset();
        assert!(gate.ready(later));
    }
}
