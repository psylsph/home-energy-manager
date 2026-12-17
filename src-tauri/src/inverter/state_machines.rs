//! Automation state machines and their persistence / register-encode helpers.
//!
//! Contains the *decision logic* and *register-write generators* for the
//! automation features driven by the poll loop:
//!
//! - Auto-winter mode (temperature-triggered battery warming)
//! - Load discharge limiter (pause battery discharge under high home load)
//! - Cosy tariff slot scheduling (charge-slot register programming)
//! - Agile Octopus runtime state + price-slot types
//!
//! The state-machine *execution* (locking [`crate::inverter::poll::AppState`],
//! issuing the generated writes via the live Modbus client, and persisting
//! after success) lives in the poll loop in
//! [`crate::inverter::poll::run_poll_loop`]. This module only owns the
//! transition logic and the register encoders, so each machine can be unit
//! tested in isolation without a network connection or a running inverter.

use std::time::Duration;

use chrono::Timelike;

use crate::inverter::encoder::{ControlCommand, RegisterWrite};
use crate::inverter::model::{BatteryMode, DeviceType, InverterSnapshot, ScheduleSlot};
use crate::inverter::power_limit::PowerLimitScale;
use crate::modbus::client::ModbusClient;
use crate::modbus::registers::{
    encode_hhmm, HR_3PH_BATTERY_SOC_RESERVE, HR_3PH_FORCE_DISCHARGE_ENABLE,
    HR_BATTERY_CHARGE_LIMIT, HR_BATTERY_POWER_MODE, HR_BATTERY_SOC_RESERVE, HR_CHARGE_SLOT_1_END,
    HR_CHARGE_SLOT_1_START, HR_CHARGE_TARGET_SOC, HR_ENABLE_CHARGE, HR_ENABLE_CHARGE_TARGET,
    HR_ENABLE_DISCHARGE,
};

pub use crate::inverter::native_pause::{DispatchHoldNative, NativePauseHold};

/// The owner of the inverter's shared discharge-control registers.
///
/// Several features ultimately write the same small group of registers
/// (`HR27`, the model-specific discharge-enable register, and the discharge
/// slots).  Treating those writes as independent commands lets a lower
/// priority feature undo a safety or user action later in the same poll.  The
/// poll loop therefore selects one owner before it emits any overlapping
/// mode writes. Variant order is the priority order documented in
/// `DESIGN.md` ("Discharge control ownership"), with Manual Force retaining
/// its deliberate HR318 override.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DischargeControlOwner {
    /// Price-driven Agile automation.
    Agile,
    /// Scheduled charge automation (Cosy / timed charge).
    TimedCharge,
    /// HEM-managed Timed Export schedule.
    TimedExport,
    /// An explicit user-selected non-force mode.
    ManualMode,
    /// Explicit Pause Discharge / HR318 pause.
    ExplicitPause,
    /// The Intelligent Octopus Go dispatch hold (issue #394) on its own. It
    /// outranks every automation and pause but yields to Manual Force, so a
    /// Force Charge during a smart charge runs at once (issue #431): charging
    /// still stops the battery emptying into the car. Force Discharge and
    /// manual pauses are refused at the API while the hold holds. When a
    /// thermal or load limiter pauses too, the whole pause is `Safety`.
    DispatchHold,
    /// Manual Force Charge / Force Discharge. This deliberate user override
    /// may temporarily clear an HR318 discharge pause after capturing it for
    /// restoration.
    ManualForce,
    /// The guided battery calibration cycle (issue #418). It outranks every
    /// automation and manual action but still yields to the thermal and load
    /// limiters, waiting until they release.
    Calibration,
    /// Thermal, load, or other hardware safety protection.
    Safety,
}

/// Per-poll owner selection for the shared discharge-control domain.
///
/// A request is accepted when it is the first request, has the same owner as
/// the current winner, or outranks the current winner.  Callers should make
/// all known requests before issuing I/O; this makes the returned owner a
/// single, deterministic decision for the whole poll cycle.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DischargeControlArbiter {
    selected: Option<DischargeControlOwner>,
}

impl DischargeControlOwner {
    /// Stable code for the owner, exposed to the UI and API (for example as
    /// the reason an automation is on hold).
    pub fn code(self) -> &'static str {
        match self {
            Self::Agile => "agile",
            Self::TimedCharge => "cosy",
            Self::TimedExport => "timed_export",
            Self::ManualMode => "manual_mode",
            Self::ExplicitPause => "pause",
            Self::DispatchHold => "dispatch_hold",
            Self::ManualForce => "force",
            Self::Calibration => "calibration",
            Self::Safety => "safety",
        }
    }
}

impl DischargeControlArbiter {
    /// Offer an owner to this poll cycle and return whether it is allowed to
    /// write the shared control registers.
    pub fn request(&mut self, owner: DischargeControlOwner) -> bool {
        match self.selected {
            None => {
                self.selected = Some(owner);
                true
            }
            Some(current) if owner >= current => {
                self.selected = Some(owner);
                true
            }
            Some(_) => false,
        }
    }

    /// Return the selected owner, if this cycle has any discharge-control
    /// request.
    pub fn selected_owner(self) -> Option<DischargeControlOwner> {
        self.selected
    }

    /// Return whether an owner can participate without changing the winner.
    /// This is useful for a state machine that first computes its writes and
    /// only then submits the corresponding request.
    pub fn can_request(self, owner: DischargeControlOwner) -> bool {
        self.selected
            .map(|selected| owner >= selected)
            .unwrap_or(true)
    }
}

/// Build the write that arms or disarms scheduled DC discharge on the
/// register the device family actually reads it from.
///
/// Single-phase / AC-coupled devices use HR59 (`enable_discharge`).
/// Three-phase schedule devices (three-phase hybrids, HV Gen3/4, and
/// AC-three-phase) derive the flag from HR1122
/// (`HR_3PH_FORCE_DISCHARGE_ENABLE`) — writing HR59 there arms nothing,
/// which previously left Timed Export stuck in `Entering` for the whole
/// window (code-review finding: model-incorrect enable routing).
pub(crate) fn timed_export_discharge_enable_write(
    device_type: DeviceType,
    enabled: bool,
) -> RegisterWrite {
    RegisterWrite {
        address: if device_type.uses_three_phase_schedule_slots() {
            HR_3PH_FORCE_DISCHARGE_ENABLE
        } else {
            HR_ENABLE_DISCHARGE
        },
        value: if enabled { 1 } else { 0 },
    }
}

/// Build the writes that leave Timed Export and return the inverter to Eco.
///
/// Keep this sequence shared by HTTP handlers and the poll-loop safety repair:
/// clearing the discharge-enable register alone leaves HR27 in export mode,
/// while writing HR27 first can briefly leave an armed schedule in an
/// ambiguous state. The enable register is model-routed (HR59 vs HR1122).
pub(crate) fn build_timed_export_disable_writes(device_type: DeviceType) -> Vec<RegisterWrite> {
    vec![
        timed_export_discharge_enable_write(device_type, false),
        RegisterWrite {
            address: HR_BATTERY_POWER_MODE,
            value: 1,
        },
    ]
}

/// Whether a snapshot represents an externally-created invalid Timed Export
/// state that the poll loop should repair.
pub(crate) fn should_repair_timed_export(
    enable_discharge: bool,
    slots: &[ScheduleSlot],
    force_discharge_in_progress: bool,
) -> bool {
    enable_discharge
        && !slots.iter().any(ScheduleSlot::is_configured)
        && !force_discharge_in_progress
}

// ===========================================================================
// Agile Octopus price types
// ===========================================================================

#[derive(Debug, Clone)]
pub struct PriceSlot {
    pub pence: f64,
    pub valid_from: i64, // unix timestamp
    pub valid_to: i64,   // unix timestamp
}

/// Keep the Agile cache in the newest-first order expected by
/// `contiguous_run_window`. The Octopus API currently returns that order, but
/// it is not a safe contract for the state machine to rely on.
pub(crate) fn sort_price_slots_newest_first(prices: &mut [PriceSlot]) {
    prices.sort_by_key(|slot| std::cmp::Reverse((slot.valid_from, slot.valid_to)));
}

// The legacy `AgileState { Idle, Charging, Discharging }` enum was removed
// in the slot-based refactor. The new `AgileSlotAction` enum below carries
// per-poll decisions directly to the write loop, and the inverter's own
// slot registers are the source of truth for "is a slot currently firing".
// The `agile_state_persisted` settings field is kept for diagnostic logging
// but is no longer read at runtime.

// Auto-winter mode lives in `inverter/auto_winter.rs` (issue #515).
pub use crate::inverter::auto_winter::{AutoWinterConfig, AutoWinterSaved, AutoWinterState};

/// Register values saved just before the load limiter pauses discharge,
/// so they can be restored when the load drops back below threshold.
/// Persisted to disk so a crash/restart can restore the exact previous
/// state rather than hardcoding reserve=4.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LoadLimiterSaved {
    /// The battery SOC reserve (%) before the limiter paused discharge.
    pub reserve: u16,
}

// ===========================================================================
// Load discharge limiter: types + transition logic
// ===========================================================================

/// State machine for the load discharge limiter.
///
/// Monitors `home_power` and pauses battery discharge (Eco Paused) when
/// home load exceeds a threshold for a sustained period, then restores
/// Eco mode when the load drops below the threshold for the same period.
/// It is a safety owner in the discharge-control arbiter, so it continues to
/// monitor scheduled and manual discharge modes instead of yielding to them.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq, Eq)]
pub enum LoadLimiterState {
    /// Limiter idle - not monitoring.
    #[default]
    Idle,
    /// Home load above threshold, counting towards trigger delay.
    HighLoadPending {
        /// Consecutive polls where home_power was above threshold.
        consecutive: u32,
    },
    /// Limiter active - battery discharge is paused (Eco Paused).
    Paused,
    /// Restored from persistence after a crash - first poll will check
    /// load and immediately restore Eco if already below threshold.
    /// Stays in this state until the restore writes succeed (detected by
    /// battery mode returning to Eco), so a failed write on the first
    /// poll after reconnect is retried on the next poll.
    PausedFromRestart,
    /// Home load dropped below threshold, counting towards restore. The
    /// battery remains paused until this countdown completes.
    LowLoadPending {
        /// Consecutive polls where home_power was below threshold.
        consecutive: u32,
    },
}

impl LoadLimiterState {
    /// Whether the limiter currently owns an Eco Paused battery state.
    /// Recovery remains active until the restore writes are issued.
    pub(crate) fn is_actively_pausing(&self) -> bool {
        matches!(
            self,
            Self::Paused | Self::PausedFromRestart | Self::LowLoadPending { .. }
        )
    }
}

/// Configuration for the load discharge limiter.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LoadLimiterConfig {
    /// Master toggle.
    pub enabled: bool,
    /// Home power threshold in watts.
    pub threshold_w: u32,
    /// Minutes the load must stay above/below threshold before triggering.
    pub trigger_delay_minutes: u32,
    /// Activation window start hour.
    pub start_hour: u8,
    /// Activation window start minute.
    pub start_minute: u8,
    /// Activation window end hour.
    pub end_hour: u8,
    /// Activation window end minute.
    pub end_minute: u8,
}

impl Default for LoadLimiterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            threshold_w: 3000,
            trigger_delay_minutes: 5,
            start_hour: 0,
            start_minute: 0,
            end_hour: 0,
            end_minute: 0,
        }
    }
}

// ===========================================================================
// Discharge Floor Guard: types + transition logic
// ===========================================================================

/// Configuration for the discharge floor guard (developer mode only).
///
/// While any configured Discharge Schedule slot window is active, the guard
/// raises the Minimum SOC reserve (HR110) to `floor_soc`. When the last active
/// window ends, the pre-guard reserve is restored. The guard never changes
/// battery mode — Eco / Timed Demand / Timed Export behaviour is untouched;
/// only the reserve floor moves. Windows are read from the inverter's own
/// discharge slots so the guard follows manual and scheduled edits without
/// duplicated configuration.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DischargeFloorConfig {
    /// Master toggle (developer mode only feature).
    pub enabled: bool,
    /// Floor SOC (%) to hold while a discharge window is active (4-100).
    pub floor_soc: u8,
}

impl Default for DischargeFloorConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            floor_soc: 50,
        }
    }
}

/// Runtime state for the discharge floor guard.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq, Eq)]
pub enum DischargeFloorState {
    /// Guard idle — no floor held.
    #[default]
    Idle,
    /// Floor held; the pre-guard reserve is carried in the variant so a
    /// crash mid-window can restore the exact previous value after restart.
    FloorHeld {
        /// The battery SOC reserve (%) before the guard raised the floor.
        saved_reserve: u16,
    },
    /// Restored from persistence after a crash. The next poll re-evaluates:
    /// inside a window the floor is re-armed keeping the persisted saved
    /// reserve; outside a window the saved reserve is written back.
    HeldFromRestart {
        /// The pre-guard reserve persisted before the crash.
        saved_reserve: u16,
    },
}

/// Check whether any configured discharge slot window contains `now_minutes`.
///
/// Mirrors the load limiter window semantics: a window crossing midnight
/// (end <= start) wraps; a slot that only differs from the load limiter's
/// "all zeros means always" rule by requiring a configured window —
/// `ScheduleSlot::is_configured()` already rejects zeroed slots.
fn discharge_window_active(
    slots: &[crate::inverter::model::ScheduleSlot],
    now_minutes: u16,
) -> bool {
    slots.iter().any(|slot| {
        if !slot.is_configured() {
            return false;
        }
        let start_mins = slot.start_hour as u16 * 60 + slot.start_minute as u16;
        let end_mins = slot.end_hour as u16 * 60 + slot.end_minute as u16;
        if end_mins <= start_mins {
            // Crosses midnight (or instantaneous — treat as active).
            now_minutes >= start_mins || now_minutes < end_mins
        } else {
            now_minutes >= start_mins && now_minutes < end_mins
        }
    })
}

/// SOC-reserve register write that targets the correct register for the
/// device type: three-phase devices use the 3-phase SOC reserve register,
/// everything else uses the single-phase one.
fn soc_reserve_write(device_type: DeviceType, reserve: u16) -> RegisterWrite {
    RegisterWrite {
        address: if device_type.uses_three_phase_schedule_slots() {
            HR_3PH_BATTERY_SOC_RESERVE
        } else {
            HR_BATTERY_SOC_RESERVE
        },
        value: reserve,
    }
}

/// Evaluate the discharge floor guard. Returns register writes (if any) and
/// the updated state. `saved_reserve` from the previous state is reused when
/// re-arming after a restart so the original pre-guard value is never lost.
pub(crate) fn check_discharge_floor(
    snap: &InverterSnapshot,
    config: &DischargeFloorConfig,
    state: &mut DischargeFloorState,
    now_minutes: u16,
    pause_owns_reserve: bool,
) -> Option<Vec<RegisterWrite>> {
    // Another owner is holding Minimum SOC (a discharge pause, calibration, or
    // a booking's own floor). Writing the saved reserve back now would lower
    // that owner's value — which is how the guard used to fight a 100% safety
    // pause. Stand still and let it release first (issue #446).
    if pause_owns_reserve {
        return None;
    }
    if !config.enabled {
        let saved_reserve = match *state {
            DischargeFloorState::FloorHeld { saved_reserve }
            | DischargeFloorState::HeldFromRestart { saved_reserve } => Some(saved_reserve),
            DischargeFloorState::Idle => None,
        };
        if let Some(saved_reserve) = saved_reserve {
            tracing::info!(
                saved_reserve,
                "Discharge floor guard: disabled while holding floor, restoring reserve"
            );
            *state = DischargeFloorState::Idle;
            return Some(vec![soc_reserve_write(snap.device_type, saved_reserve)]);
        }
        *state = DischargeFloorState::Idle;
        return None;
    }

    let in_window = discharge_window_active(&snap.discharge_slots, now_minutes);

    match *state {
        DischargeFloorState::Idle => {
            if in_window {
                let saved_reserve = snap.battery_reserve as u16;
                // Don't "raise" to a floor at or below the current reserve.
                if (config.floor_soc as u16) <= saved_reserve {
                    return None;
                }
                tracing::info!(
                    saved_reserve,
                    floor = config.floor_soc,
                    "Discharge floor guard: window active, raising Minimum SOC"
                );
                *state = DischargeFloorState::FloorHeld { saved_reserve };
                return Some(vec![soc_reserve_write(
                    snap.device_type,
                    config.floor_soc as u16,
                )]);
            }
            None
        }
        DischargeFloorState::FloorHeld { saved_reserve } => {
            if in_window {
                // Reassert the floor if something external lowered it
                // mid-window. Skip the write when already at the floor to
                // avoid duplicate-write churn every poll.
                if snap.battery_reserve < config.floor_soc {
                    return Some(vec![soc_reserve_write(
                        snap.device_type,
                        config.floor_soc as u16,
                    )]);
                }
                None
            } else {
                tracing::info!(
                    saved_reserve,
                    "Discharge floor guard: window ended, restoring Minimum SOC"
                );
                *state = DischargeFloorState::Idle;
                Some(vec![soc_reserve_write(snap.device_type, saved_reserve)])
            }
        }
        DischargeFloorState::HeldFromRestart { saved_reserve } => {
            if in_window {
                // Re-arm keeping the persisted pre-guard reserve so the
                // eventual restore writes back the original value, not the
                // raised floor.
                tracing::info!(
                    saved_reserve,
                    floor = config.floor_soc,
                    "Discharge floor guard: restart inside window, re-arming floor"
                );
                *state = DischargeFloorState::FloorHeld { saved_reserve };
                if snap.battery_reserve < config.floor_soc {
                    return Some(vec![soc_reserve_write(
                        snap.device_type,
                        config.floor_soc as u16,
                    )]);
                }
                None
            } else {
                tracing::info!(
                    saved_reserve,
                    "Discharge floor guard: restart outside window, restoring saved reserve"
                );
                *state = DischargeFloorState::Idle;
                Some(vec![soc_reserve_write(snap.device_type, saved_reserve)])
            }
        }
    }
}

// ===========================================================================
// Inverter temperature limiter: types + transition logic
// ===========================================================================

/// Runtime state for temperature-driven discharge protection.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq, Eq)]
pub enum TemperatureLimiterState {
    #[default]
    Idle,
    HighPending {
        consecutive: u32,
    },
    Paused,
    PausedFromRestart,
    CoolingPending {
        consecutive: u32,
    },
}

impl TemperatureLimiterState {
    pub(crate) fn is_actively_pausing(&self) -> bool {
        matches!(
            self,
            Self::Paused | Self::PausedFromRestart | Self::CoolingPending { .. }
        )
    }
}

/// Configuration for inverter-temperature discharge protection.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TemperatureLimiterConfig {
    pub enabled: bool,
    /// Pause discharge at or above this inverter heatsink temperature.
    pub high_threshold: f32,
    /// Restore Eco at or below this temperature.
    pub recovery_threshold: f32,
    /// Consecutive sanitized readings required in either direction.
    pub confirmation_readings: u32,
}

impl Default for TemperatureLimiterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            high_threshold: 60.0,
            recovery_threshold: 55.0,
            confirmation_readings: 3,
        }
    }
}

impl TemperatureLimiterConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(30.0..=90.0).contains(&self.high_threshold) {
            return Err("High threshold must be between 30°C and 90°C".to_string());
        }
        if !(20.0..90.0).contains(&self.recovery_threshold) {
            return Err("Recovery threshold must be between 20°C and 89°C".to_string());
        }
        if self.recovery_threshold >= self.high_threshold {
            return Err("Recovery threshold must be below the high threshold".to_string());
        }
        if !(1..=30).contains(&self.confirmation_readings) {
            return Err("Confirmation readings must be between 1 and 30".to_string());
        }
        Ok(())
    }
}

// ===========================================================================
// Adaptive Charge: types + transition logic
// ===========================================================================

/// Runtime state for the SOC/time charge-rate controller.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AdaptiveChargeState {
    #[default]
    Inactive,
    BaselinePending {
        raw_value: u16,
    },
    OutsideWindow,
    Preferred {
        period: usize,
        low_count: u32,
    },
    Recovery {
        period: usize,
        high_count: u32,
    },
    SuspendedAutoWinter {
        restore_pending: bool,
    },
    Restoring,
    Error {
        message: String,
    },
}

impl AdaptiveChargeState {
    pub fn api_name(&self) -> &'static str {
        match self {
            Self::Inactive => "inactive",
            Self::BaselinePending { .. } => "baseline_pending",
            Self::OutsideWindow => "outside_window",
            Self::Preferred { .. } => "preferred",
            Self::Recovery { .. } => "recovery",
            Self::SuspendedAutoWinter { .. } => "suspended_auto_winter",
            Self::Restoring => "restoring",
            Self::Error { .. } => "error",
        }
    }

    pub fn active_period(&self) -> Option<u8> {
        match self {
            Self::Preferred { period, .. } | Self::Recovery { period, .. } => {
                Some((*period + 1) as u8)
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AdaptiveChargeOutcome {
    pub write: Option<RegisterWrite>,
    pub desired_rate_percent: Option<u8>,
}

/// Charge-limit register for device families with a controllable battery.
pub fn adaptive_charge_register(device_type: DeviceType) -> Option<u16> {
    match device_type {
        // No controllable battery here (or an unrecognised model).
        DeviceType::PvInverter | DeviceType::Ems | DeviceType::Gateway | DeviceType::Unknown(_) => {
            None
        }
        _ => Some(device_type.power_limit_bank().charge_register()),
    }
}

/// Convert the normalized UI percentage (a share of the inverter's maximum
/// battery power) to the model-specific raw register. The single-phase HR 111
/// stores a percentage of battery capacity, so the pack size and the inverter's
/// maximum are needed; see `inverter::power_limit` (issue #346).
pub fn normalized_charge_rate_to_raw(snap: &InverterSnapshot, percent: u8) -> Option<u16> {
    let register = adaptive_charge_register(snap.device_type)?;
    if register == HR_BATTERY_CHARGE_LIMIT {
        Some(PowerLimitScale::from_snapshot(snap).percent_to_raw(u16::from(percent)))
    } else {
        Some((percent as u16).clamp(1, 100))
    }
}

fn raw_charge_rate_to_normalized(snap: &InverterSnapshot, raw: u16) -> u8 {
    if adaptive_charge_register(snap.device_type) == Some(HR_BATTERY_CHARGE_LIMIT) {
        PowerLimitScale::from_snapshot(snap).raw_to_percent(raw) as u8
    } else {
        raw.min(100) as u8
    }
}

/// Whether an observed raw charge limit is a value this device family's
/// register can legitimately hold. Mirrors the encoder's write contracts:
/// the single-phase HR 111 register accepts 0-50 (zero is a valid limit and
/// maps to 0%, issue #316), while direct-percentage registers require 1-100.
fn observed_charge_rate_is_valid(device_type: DeviceType, raw: u16) -> bool {
    match adaptive_charge_register(device_type) {
        Some(HR_BATTERY_CHARGE_LIMIT) => (0..=50).contains(&raw),
        Some(_) => (1..=100).contains(&raw),
        None => false,
    }
}

fn adaptive_period_at(
    config: &crate::settings::AdaptiveChargeConfig,
    now_minutes: u16,
) -> Option<usize> {
    config.periods.iter().position(|period| {
        if !period.enabled {
            return false;
        }
        if period.all_day {
            return true;
        }
        let start = period.start_hour as u16 * 60 + period.start_minute as u16;
        let end = period.end_hour as u16 * 60 + period.end_minute as u16;
        if start < end {
            now_minutes >= start && now_minutes < end
        } else {
            now_minutes >= start || now_minutes < end
        }
    })
}

/// Evaluate Adaptive Charge and return at most one charge-limit write.
///
/// `saved` is captured once when the mode first takes ownership and is retained
/// until a later snapshot confirms restoration after the mode is disabled.
pub fn check_adaptive_charge(
    snap: &InverterSnapshot,
    config: &crate::settings::AdaptiveChargeConfig,
    enabled: bool,
    state: &mut AdaptiveChargeState,
    saved: &mut Option<crate::settings::AdaptiveChargeSavedLimit>,
    now_minutes: u16,
) -> AdaptiveChargeOutcome {
    let Some(register) = adaptive_charge_register(snap.device_type) else {
        *state = AdaptiveChargeState::Error {
            message: "Adaptive Charge is not supported by this inverter".to_string(),
        };
        return AdaptiveChargeOutcome {
            write: None,
            desired_rate_percent: None,
        };
    };

    if !enabled {
        let Some(baseline) = saved.as_ref() else {
            *state = AdaptiveChargeState::Inactive;
            return AdaptiveChargeOutcome {
                write: None,
                desired_rate_percent: None,
            };
        };
        if baseline.inverter_serial != snap.inverter_serial
            || baseline.device_type_code != snap.device_type_code
            || baseline.register_address != register
        {
            *state = AdaptiveChargeState::Error {
                message: "Saved charge limit belongs to a different inverter".to_string(),
            };
            return AdaptiveChargeOutcome {
                write: None,
                desired_rate_percent: None,
            };
        }
        if !observed_charge_rate_is_valid(snap.device_type, baseline.raw_value) {
            *state = AdaptiveChargeState::Error {
                message: "Saved charge limit is outside this inverter's valid range".to_string(),
            };
            return AdaptiveChargeOutcome {
                write: None,
                desired_rate_percent: None,
            };
        }
        if snap.charge_rate as u16 == baseline.raw_value {
            *saved = None;
            *state = AdaptiveChargeState::Inactive;
            return AdaptiveChargeOutcome {
                write: None,
                desired_rate_percent: None,
            };
        }
        *state = AdaptiveChargeState::Restoring;
        return AdaptiveChargeOutcome {
            write: Some(RegisterWrite {
                address: register,
                value: baseline.raw_value,
            }),
            desired_rate_percent: Some(raw_charge_rate_to_normalized(snap, baseline.raw_value)),
        };
    }

    if let Err(message) = config.validate() {
        *state = AdaptiveChargeState::Error { message };
        return AdaptiveChargeOutcome {
            write: None,
            desired_rate_percent: None,
        };
    }

    let observed_raw = snap.charge_rate as u16;
    if !observed_charge_rate_is_valid(snap.device_type, observed_raw) {
        tracing::warn!(
            device_type = ?snap.device_type,
            observed_raw,
            "Adaptive Charge: ignoring invalid observed charge limit"
        );
        if saved.is_none() {
            *state = AdaptiveChargeState::Inactive;
        }
        return AdaptiveChargeOutcome {
            write: None,
            desired_rate_percent: None,
        };
    }

    if saved.is_none() {
        let stable = matches!(
            state,
            AdaptiveChargeState::BaselinePending { raw_value } if *raw_value == observed_raw
        );
        if !stable {
            *state = AdaptiveChargeState::BaselinePending {
                raw_value: observed_raw,
            };
            return AdaptiveChargeOutcome {
                write: None,
                desired_rate_percent: None,
            };
        }
        *saved = Some(crate::settings::AdaptiveChargeSavedLimit {
            inverter_serial: snap.inverter_serial.clone(),
            device_type_code: snap.device_type_code.clone(),
            register_address: register,
            raw_value: observed_raw,
        });
    }
    let baseline = saved.as_ref().expect("baseline captured above").clone();
    if baseline.inverter_serial != snap.inverter_serial
        || baseline.device_type_code != snap.device_type_code
        || baseline.register_address != register
    {
        *state = AdaptiveChargeState::Error {
            message: "Saved charge limit belongs to a different inverter".to_string(),
        };
        return AdaptiveChargeOutcome {
            write: None,
            desired_rate_percent: None,
        };
    }
    if !observed_charge_rate_is_valid(snap.device_type, baseline.raw_value) {
        *state = AdaptiveChargeState::Error {
            message: "Saved charge limit is outside this inverter's valid range".to_string(),
        };
        return AdaptiveChargeOutcome {
            write: None,
            desired_rate_percent: None,
        };
    }

    if snap.auto_winter_active {
        let restore_pending = match state {
            AdaptiveChargeState::SuspendedAutoWinter { restore_pending } => *restore_pending,
            _ => true,
        };
        if restore_pending && snap.charge_rate as u16 != baseline.raw_value {
            *state = AdaptiveChargeState::SuspendedAutoWinter {
                restore_pending: true,
            };
            return AdaptiveChargeOutcome {
                write: Some(RegisterWrite {
                    address: register,
                    value: baseline.raw_value,
                }),
                desired_rate_percent: Some(raw_charge_rate_to_normalized(snap, baseline.raw_value)),
            };
        }
        *state = AdaptiveChargeState::SuspendedAutoWinter {
            restore_pending: false,
        };
        return AdaptiveChargeOutcome {
            write: None,
            desired_rate_percent: None,
        };
    }

    let Some(period_index) = adaptive_period_at(config, now_minutes) else {
        let observed = snap.charge_rate as u16;
        let owned_window = matches!(
            state,
            AdaptiveChargeState::Preferred { .. } | AdaptiveChargeState::Recovery { .. }
        );
        let restoring = matches!(state, AdaptiveChargeState::Restoring);
        let mut desired = baseline.raw_value;
        if owned_window || restoring {
            if observed != baseline.raw_value {
                *state = AdaptiveChargeState::Restoring;
                return AdaptiveChargeOutcome {
                    write: Some(RegisterWrite {
                        address: register,
                        value: baseline.raw_value,
                    }),
                    desired_rate_percent: Some(raw_charge_rate_to_normalized(
                        snap,
                        baseline.raw_value,
                    )),
                };
            }
        } else if observed != baseline.raw_value {
            // Outside an Adaptive-owned window, a later manual edit is the
            // user's new baseline. Do not fight it with the old captured rate.
            if let Some(saved) = saved.as_mut() {
                saved.raw_value = observed;
            }
            desired = observed;
        }
        *state = AdaptiveChargeState::OutsideWindow;
        return AdaptiveChargeOutcome {
            write: None,
            desired_rate_percent: Some(raw_charge_rate_to_normalized(snap, desired)),
        };
    };
    let period = &config.periods[period_index];
    let confirmations = config.confirmation_readings.max(1);

    let recovery = match state.clone() {
        AdaptiveChargeState::Recovery {
            period: state_period,
            high_count,
        } if state_period == period_index => {
            let next_count = if snap.soc >= period.recovery_soc {
                high_count + 1
            } else {
                0
            };
            if next_count >= confirmations {
                *state = AdaptiveChargeState::Preferred {
                    period: period_index,
                    low_count: 0,
                };
                false
            } else {
                *state = AdaptiveChargeState::Recovery {
                    period: period_index,
                    high_count: next_count,
                };
                true
            }
        }
        AdaptiveChargeState::Preferred {
            period: state_period,
            low_count,
        } if state_period == period_index => {
            let next_count = if snap.soc <= period.low_soc {
                low_count + 1
            } else {
                0
            };
            if next_count >= confirmations {
                *state = AdaptiveChargeState::Recovery {
                    period: period_index,
                    high_count: 0,
                };
                true
            } else {
                *state = AdaptiveChargeState::Preferred {
                    period: period_index,
                    low_count: next_count,
                };
                false
            }
        }
        _ if snap.soc <= period.low_soc => {
            *state = AdaptiveChargeState::Recovery {
                period: period_index,
                high_count: 0,
            };
            true
        }
        _ => {
            *state = AdaptiveChargeState::Preferred {
                period: period_index,
                low_count: 0,
            };
            false
        }
    };

    let desired_percent = if recovery {
        period.recovery_rate_percent
    } else {
        period.preferred_rate_percent
    };
    // A partial rate on the half-scale register needs the pack size. Without it
    // (right after connect, or after a corrupt capacity read) the only mapping
    // available limits nothing on a large pack and would flip-flop the register
    // once a good read arrives, so hold off, like the API does.
    if register == HR_BATTERY_CHARGE_LIMIT
        && !PowerLimitScale::from_snapshot(snap).can_convert(u16::from(desired_percent))
    {
        return AdaptiveChargeOutcome {
            write: None,
            desired_rate_percent: Some(desired_percent),
        };
    }
    let desired_raw = normalized_charge_rate_to_raw(snap, desired_percent)
        .expect("supported device has a charge-rate conversion");

    AdaptiveChargeOutcome {
        write: (snap.charge_rate as u16 != desired_raw).then_some(RegisterWrite {
            address: register,
            value: desired_raw,
        }),
        desired_rate_percent: Some(desired_percent),
    }
}

// ===========================================================================
// Persistence helpers (Cosy + Agile crash-recovery flags)
// ===========================================================================

/// Persist the in-memory `cosy_active` flag to settings so a crash/restart
/// can detect a missed CosyExit (the inverter was left force-charging after
/// the slot ended but before the app came back up). On startup,
/// `AppState::new` seeds the in-memory flag from this persisted value, and
/// the normal cosy state machine fires CosyExit on the next poll if the
/// current time is outside any Cosy slot.
pub(crate) fn persist_cosy_active(active: bool) {
    // In tests, run synchronously (no Tokio runtime).
    // In production, offload file I/O to the blocking thread pool.
    #[cfg(not(test))]
    {
        tokio::task::spawn_blocking(move || persist_cosy_active_sync(active));
    }
    #[cfg(test)]
    persist_cosy_active_sync(active);
}

/// Keep the preloaded Cosy window on disk (issue #554), so a restart still
/// knows an armed slot 1 is Cosy's to take out when Cosy is off.
pub(crate) fn persist_cosy_preloaded(slot: Option<crate::settings::CosySlot>) {
    #[cfg(not(test))]
    {
        tokio::task::spawn_blocking(move || persist_cosy_preloaded_sync(slot));
    }
    #[cfg(test)]
    persist_cosy_preloaded_sync(slot);
}

fn persist_cosy_preloaded_sync(slot: Option<crate::settings::CosySlot>) {
    if let Err(e) = crate::settings::Settings::update(|s| {
        if s.cosy_preloaded_slot != slot {
            s.cosy_preloaded_slot = slot;
        }
    }) {
        tracing::warn!("Failed to persist the preloaded Cosy window: {e}");
    }
}

pub(crate) fn persist_cosy_active_sync(active: bool) {
    if let Err(e) = crate::settings::Settings::update(|s| {
        if s.cosy_active_persisted != active {
            s.cosy_active_persisted = active;
        }
    }) {
        tracing::warn!(active, "Failed to persist cosy_active flag: {e}");
    }
}

// `persist_agile_state` and `persist_agile_state_sync` were removed in
// the slot-based Agile refactor. The slot-based approach derives state
// from the inverter's own slot registers on every poll, so there's
// nothing to persist or recover. The startup log line at
// `poll.rs:962-976` has been replaced with a snapshot-based diagnostic
// that reads the inverter's actual `enable_charge` / `enable_discharge`
// state instead of the legacy `agile_state_persisted` string.

// ===========================================================================
// Cosy slot register-write generators
// ===========================================================================

/// When `active` is true (slot is currently running), writes the slot times,
/// enables charging, and sets the target SOC. When `active` is false (preloading
/// the next slot), writes the slot times and switches charging on, so the
/// inverter charges in that window by itself if HEM can't reach it then (issue
/// #554). Outside the window an armed slot does nothing. The charge target
/// flag (HR 20) stays off between windows, so the target goes with the preload
/// only where the model honours it without the flag; elsewhere a window HEM
/// misses charges to full, the safe side of missing it.
///
/// A preload starts by switching charging off, and `arm_preload` false (the
/// window overlaps HEM's own export schedule) leaves it off.
///
/// For three-phase models, uses the three-phase charge slot 1 registers and
/// preloads only the times (its enables are HR 1112/1123, not HR 96).
/// For Gen3+ models, also writes the per-slot target SOC in the HR 240-299 block.
pub(crate) fn cosy_slot_register_writes(
    slot: &crate::settings::CosySlot,
    device_type: DeviceType,
    active: bool,
    arm_preload: bool,
) -> Vec<RegisterWrite> {
    let (Some(start), Some(end)) = (
        encode_hhmm(slot.start_hour, slot.start_minute),
        encode_hhmm(slot.end_hour, slot.end_minute),
    ) else {
        tracing::warn!("Skipping Cosy slot with invalid HHMM components");
        return Vec::new();
    };

    let mut writes = Vec::new();
    let single_phase_preload = !active && !device_type.uses_three_phase_schedule_slots();

    // Slot 1 may already hold an armed preload: charging goes off before the
    // window changes, so a batch that stops partway never leaves a mix of the
    // old and new windows armed.
    if single_phase_preload {
        writes.push(RegisterWrite {
            address: HR_ENABLE_CHARGE,
            value: 0,
        });
    }

    // Write slot times into the inverter's charge slot 1 registers.
    if device_type.uses_three_phase_schedule_slots() {
        // Three-phase models use HR 1113-1114 for charge slot 1.
        use crate::modbus::registers::{HR_3PH_CHARGE_SLOT_1_END, HR_3PH_CHARGE_SLOT_1_START};
        writes.push(RegisterWrite {
            address: HR_3PH_CHARGE_SLOT_1_START,
            value: start,
        });
        writes.push(RegisterWrite {
            address: HR_3PH_CHARGE_SLOT_1_END,
            value: end,
        });
    } else {
        // Single-phase models use HR 94-95 for charge slot 1.
        writes.push(RegisterWrite {
            address: HR_CHARGE_SLOT_1_START,
            value: start,
        });
        writes.push(RegisterWrite {
            address: HR_CHARGE_SLOT_1_END,
            value: end,
        });
    }

    if active {
        // Enable charge so the inverter acts on the slot schedule.
        writes.push(RegisterWrite {
            address: HR_ENABLE_CHARGE,
            value: 1,
        });
        writes.push(RegisterWrite {
            address: HR_ENABLE_CHARGE_TARGET,
            value: 1,
        });
        writes.push(RegisterWrite {
            address: HR_CHARGE_TARGET_SOC,
            value: slot.target_soc as u16,
        });
    }

    // For Gen3+/extended models, also write per-slot target SOC.
    if active && device_type.uses_extended_schedule_slots() {
        use crate::modbus::registers::HR_CHARGE_TARGET_SOC_1;
        writes.push(RegisterWrite {
            address: HR_CHARGE_TARGET_SOC_1,
            value: slot.target_soc as u16,
        });
    }

    if single_phase_preload && arm_preload {
        if device_type.honours_charge_target_without_flag() {
            writes.push(RegisterWrite {
                address: HR_CHARGE_TARGET_SOC,
                value: slot.target_soc as u16,
            });
        }
        if device_type.uses_extended_schedule_slots() {
            use crate::modbus::registers::HR_CHARGE_TARGET_SOC_1;
            writes.push(RegisterWrite {
                address: HR_CHARGE_TARGET_SOC_1,
                value: slot.target_soc as u16,
            });
        }
        writes.push(RegisterWrite {
            address: HR_ENABLE_CHARGE_TARGET,
            value: 0,
        });
        // Last, so charging is only switched on once the window's times and
        // target are in: a batch that stops early never arms a stale window.
        writes.push(RegisterWrite {
            address: HR_ENABLE_CHARGE,
            value: 1,
        });
    }

    writes
}

/// Generate register writes to clear the inverter's charge slot 1 registers
/// and disable charging (used when there's no next Cosy slot to preload).
pub(crate) fn clear_cosy_slot_registers(device_type: DeviceType) -> Vec<RegisterWrite> {
    let mut writes = Vec::new();

    if device_type.uses_three_phase_schedule_slots() {
        use crate::modbus::registers::{HR_3PH_CHARGE_SLOT_1_END, HR_3PH_CHARGE_SLOT_1_START};
        writes.push(RegisterWrite {
            address: HR_3PH_CHARGE_SLOT_1_START,
            value: 0,
        });
        writes.push(RegisterWrite {
            address: HR_3PH_CHARGE_SLOT_1_END,
            value: 0,
        });
    } else {
        writes.push(RegisterWrite {
            address: HR_CHARGE_SLOT_1_START,
            value: 0,
        });
        writes.push(RegisterWrite {
            address: HR_CHARGE_SLOT_1_END,
            value: 0,
        });
    }

    writes.push(RegisterWrite {
        address: HR_ENABLE_CHARGE,
        value: 0,
    });
    writes.push(RegisterWrite {
        address: HR_ENABLE_CHARGE_TARGET,
        value: 0,
    });

    writes
}

#[allow(async_fn_in_trait)]
pub(crate) trait RegisterWriteExecutor {
    async fn write_register(&mut self, write: &RegisterWrite) -> Result<(), String>;
}

impl RegisterWriteExecutor for ModbusClient {
    async fn write_register(&mut self, write: &RegisterWrite) -> Result<(), String> {
        ModbusClient::write_register(self, write.address, write.value)
            .await
            .map_err(|e| e.to_string())
    }
}

/// Execute a list of register writes with delays between adjacent writes.
pub(crate) async fn execute_register_writes<W: RegisterWriteExecutor>(
    writer: &mut W,
    writes: &[RegisterWrite],
    label: &str,
    inter_write_delay: Duration,
) -> bool {
    for (index, w) in writes.iter().enumerate() {
        match writer.write_register(w).await {
            Ok(()) => {
                tracing::info!("{}: wrote reg {} = {}", label, w.address, w.value);
                if index + 1 < writes.len() {
                    tokio::time::sleep(inter_write_delay).await;
                }
            }
            Err(e) => {
                tracing::error!("{}: write reg {} failed: {e}", label, w.address);
                return false;
            }
        }
    }
    true
}

/// Execute a list of register writes to the inverter with inter-write delays.
/// Returns `true` if all writes succeeded.
pub(crate) async fn write_registers_to_inverter(
    client: &mut ModbusClient,
    writes: &[RegisterWrite],
    label: &str,
) -> bool {
    execute_register_writes(client, writes, label, Duration::from_millis(1500)).await
}

// ===========================================================================
// State-machine transition logic
// ===========================================================================

pub(crate) fn discharge_pause_writes(device_type: DeviceType, reserve: u16) -> Vec<RegisterWrite> {
    let mut writes = vec![
        RegisterWrite {
            address: HR_BATTERY_POWER_MODE,
            value: 1,
        },
        RegisterWrite {
            address: HR_ENABLE_DISCHARGE,
            value: 0,
        },
    ];
    if device_type.uses_three_phase_schedule_slots() {
        writes.push(RegisterWrite {
            address: HR_3PH_FORCE_DISCHARGE_ENABLE,
            value: 0,
        });
        writes.push(RegisterWrite {
            address: HR_3PH_BATTERY_SOC_RESERVE,
            value: reserve,
        });
    } else {
        writes.push(RegisterWrite {
            address: HR_BATTERY_SOC_RESERVE,
            value: reserve,
        });
    }
    writes
}

/// The reserve fallback for a pause on a model without HR 318: hold the
/// current SOC (clamped to the safe 4-100 band), never 100. Writing 100 made
/// the inverter treat it as a charge target and trickle into the battery
/// (issue #529).
pub(crate) fn fallback_pause_reserve(snap: &InverterSnapshot) -> u16 {
    snap.soc.clamp(4, 100) as u16
}

/// How far the reserve may sit from the current SOC and still count as the
/// fallback's pause. SOC creeps while paused (solar, the inverter's own
/// standby draw); rewriting the reserve for every point of it would be churn.
const FALLBACK_PAUSE_RESERVE_TOLERANCE: u16 = 2;

/// Whether the reserve fallback's pause is still on the inverter: self-use
/// with discharge disabled and the reserve holding the current SOC. Its
/// registers decode as plain Eco, so `BatteryMode::EcoPaused` can't be the
/// signal, and the mode registers alone are true of ordinary Eco too: the
/// reserve is what holds the battery (code review #5).
///
/// `full_hold_active` is the reserve dispatch hold still holding: its 100
/// also holds the battery, and rewriting it to the SOC would fight its
/// reassert every poll. Once it lets go, a 100 left behind is rewritten to the
/// SOC, or the battery keeps charging towards full (review 10 Dec, 3rd, #2).
fn fallback_pause_applied(snap: &InverterSnapshot, full_hold_active: bool) -> bool {
    let reserve = snap.battery_reserve as u16;
    snap.battery_power_mode == 1
        && !snap.enable_discharge
        && ((full_hold_active && reserve >= 100)
            || reserve.abs_diff(fallback_pause_reserve(snap)) <= FALLBACK_PAUSE_RESERVE_TOLERANCE)
}

/// Whether a fallback pause has been put back: Eco with the restore's reserve
/// (the saved one, else 4). `BatteryMode::Eco` alone is not enough, because
/// the fallback's own registers decode as Eco; nor is a reserve that has
/// stopped matching the SOC, because the SOC drifts while paused and the old
/// pause value would then pass as restored (review 10 Dec, third round, #1).
/// With no saved baseline the restore is 4, which may never be written over
/// the user's own reserve: only a reserve still holding the SOC is HEM's.
fn reserve_pause_restored(snap: &InverterSnapshot, saved: &Option<LoadLimiterSaved>) -> bool {
    snap.battery_mode == BatteryMode::Eco
        && match saved {
            Some(value) => snap.battery_reserve as u16 == value.reserve,
            None => snap.battery_reserve == 4 || !fallback_pause_applied(snap, false),
        }
}

/// Whether something other than the reserve pause and its release has set
/// the mode while the release is retried: both write self-use with discharge
/// off, so any other mode is the user's (or a schedule's) choice and the
/// release yields to it rather than writing Eco over it (code review, 11 Dec,
/// 3rd round, #5). A reserve-only change can't be told apart from the pause's
/// own SOC-tracking reserve, so it is still put back once.
fn reserve_release_overridden(snap: &InverterSnapshot) -> bool {
    snap.battery_power_mode != 1 || snap.enable_discharge
}

/// Hand the load limiter's reserve pause back. Another owner still holding
/// it keeps the baseline. Otherwise the limiter keeps its saved reserve and
/// waits in `PausedFromRestart`, which retries the restore until a read shows
/// it landed: the reserve-at-SOC pause decodes as plain Eco, so a lost write
/// left nothing to find it by (code review, 11 Dec, 2nd round, #2).
fn begin_load_reserve_release(
    snap: &InverterSnapshot,
    state: &mut LoadLimiterState,
    saved: &mut Option<LoadLimiterSaved>,
    other_active: bool,
) -> Option<Vec<RegisterWrite>> {
    if *state == LoadLimiterState::PausedFromRestart
        && (reserve_pause_restored(snap, saved) || reserve_release_overridden(snap))
    {
        if !other_active {
            *saved = None;
        }
        *state = LoadLimiterState::Idle;
        return None;
    }
    if other_active {
        *state = LoadLimiterState::Idle;
        return None;
    }
    *state = LoadLimiterState::PausedFromRestart;
    let reserve = saved.as_ref().map(|value| value.reserve).unwrap_or(4);
    Some(discharge_pause_writes(snap.device_type, reserve))
}

/// Evaluate inverter-temperature discharge protection. This safety limiter
/// applies in every battery mode and always recovers to normal Eco. `other_active`
/// represents another limiter that still owns the shared Eco Paused state.
#[cfg(test)]
pub(crate) fn check_temperature_limiter(
    snap: &InverterSnapshot,
    config: &TemperatureLimiterConfig,
    state: &mut TemperatureLimiterState,
    saved: &mut Option<LoadLimiterSaved>,
    other_active: bool,
) -> Option<Vec<RegisterWrite>> {
    check_temperature_limiter_after_automation(snap, config, state, saved, other_active, false)
}

/// Test wrapper: the reserve dispatch hold counts as holding its 100 whenever
/// another owner is active.
#[cfg(test)]
pub(crate) fn check_temperature_limiter_after_automation(
    snap: &InverterSnapshot,
    config: &TemperatureLimiterConfig,
    state: &mut TemperatureLimiterState,
    saved: &mut Option<LoadLimiterSaved>,
    other_active: bool,
    reassert_pause: bool,
) -> Option<Vec<RegisterWrite>> {
    check_temperature_limiter_inner(
        snap,
        config,
        state,
        saved,
        other_active,
        other_active,
        reassert_pause,
    )
}

/// The temperature limiter as the poll loop runs it after automation writes.
/// `reassert_pause` ensures a discharge command issued earlier in the same poll
/// cannot override an already-confirmed thermal pause before the next read-back.
/// `full_hold_active`: the reserve dispatch hold is holding its 100 (see
/// `fallback_pause_applied`).
fn check_temperature_limiter_inner(
    snap: &InverterSnapshot,
    config: &TemperatureLimiterConfig,
    state: &mut TemperatureLimiterState,
    saved: &mut Option<LoadLimiterSaved>,
    other_active: bool,
    full_hold_active: bool,
    reassert_pause: bool,
) -> Option<Vec<RegisterWrite>> {
    let release = |state: &mut TemperatureLimiterState,
                   saved: &mut Option<LoadLimiterSaved>|
     -> Option<Vec<RegisterWrite>> {
        if other_active {
            *state = TemperatureLimiterState::Idle;
            None
        } else {
            // Keep ownership and the saved reserve until read-back confirms
            // Eco. This makes failed dongle writes retry on the next poll.
            *state = TemperatureLimiterState::PausedFromRestart;
            let reserve = saved.as_ref().map(|value| value.reserve).unwrap_or(4);
            Some(discharge_pause_writes(snap.device_type, reserve))
        }
    };

    if !config.enabled {
        return if state.is_actively_pausing() {
            if matches!(state, TemperatureLimiterState::PausedFromRestart)
                && reserve_pause_restored(snap, saved)
                && !other_active
            {
                *saved = None;
                *state = TemperatureLimiterState::Idle;
                None
            } else {
                release(state, saved)
            }
        } else {
            *state = TemperatureLimiterState::Idle;
            None
        };
    }

    let temperature = snap.inverter_temperature;
    if !temperature.is_finite() {
        return None;
    }

    match state {
        TemperatureLimiterState::Idle => {
            if temperature >= config.high_threshold {
                if config.confirmation_readings == 1 {
                    if saved.is_none() && (4..100).contains(&(snap.battery_reserve as u16)) {
                        *saved = Some(LoadLimiterSaved {
                            reserve: snap.battery_reserve as u16,
                        });
                    }
                    *state = TemperatureLimiterState::Paused;
                    return Some(discharge_pause_writes(
                        snap.device_type,
                        fallback_pause_reserve(snap),
                    ));
                } else {
                    *state = TemperatureLimiterState::HighPending { consecutive: 1 };
                }
            }
        }
        TemperatureLimiterState::HighPending { consecutive } => {
            if temperature >= config.high_threshold {
                *consecutive += 1;
                if *consecutive >= config.confirmation_readings {
                    if saved.is_none() && (4..100).contains(&(snap.battery_reserve as u16)) {
                        *saved = Some(LoadLimiterSaved {
                            reserve: snap.battery_reserve as u16,
                        });
                    }
                    *state = TemperatureLimiterState::Paused;
                    tracing::warn!(
                        temperature,
                        threshold = config.high_threshold,
                        "Temperature limiter: pausing battery discharge"
                    );
                    return Some(discharge_pause_writes(
                        snap.device_type,
                        fallback_pause_reserve(snap),
                    ));
                }
            } else {
                *state = TemperatureLimiterState::Idle;
            }
        }
        TemperatureLimiterState::Paused => {
            if temperature <= config.recovery_threshold {
                if config.confirmation_readings == 1 {
                    return release(state, saved);
                }
                *state = TemperatureLimiterState::CoolingPending { consecutive: 1 };
            }
            if reassert_pause || !fallback_pause_applied(snap, full_hold_active) {
                // Reassert after a discharge write earlier in this poll because
                // the snapshot predates that write and cannot reflect it yet.
                return Some(discharge_pause_writes(
                    snap.device_type,
                    fallback_pause_reserve(snap),
                ));
            }
        }
        TemperatureLimiterState::PausedFromRestart => {
            if temperature <= config.recovery_threshold {
                if other_active {
                    *state = TemperatureLimiterState::Idle;
                } else if reserve_pause_restored(snap, saved) {
                    *saved = None;
                    *state = TemperatureLimiterState::Idle;
                } else {
                    // Keep retrying until a later snapshot confirms Eco.
                    let reserve = saved.as_ref().map(|value| value.reserve).unwrap_or(4);
                    return Some(discharge_pause_writes(snap.device_type, reserve));
                }
            } else {
                *state = TemperatureLimiterState::Paused;
                if reassert_pause || !fallback_pause_applied(snap, full_hold_active) {
                    return Some(discharge_pause_writes(
                        snap.device_type,
                        fallback_pause_reserve(snap),
                    ));
                }
            }
        }
        TemperatureLimiterState::CoolingPending { consecutive } => {
            if temperature <= config.recovery_threshold {
                *consecutive += 1;
                if *consecutive >= config.confirmation_readings {
                    tracing::info!(
                        temperature,
                        threshold = config.recovery_threshold,
                        "Temperature limiter: restoring Eco after cooling"
                    );
                    return release(state, saved);
                }
            } else if temperature >= config.high_threshold {
                *state = TemperatureLimiterState::Paused;
            }
            if reassert_pause || !fallback_pause_applied(snap, full_hold_active) {
                return Some(discharge_pause_writes(
                    snap.device_type,
                    fallback_pause_reserve(snap),
                ));
            }
        }
    }

    None
}

// ===========================================================================
// Intelligent Octopus Go dispatch hold (issue #394)
// ===========================================================================

/// Holds the battery (Eco Paused) while Octopus is smart-charging the car, so
/// the battery does not discharge into it. Shares the pre-pause reserve with
/// the load and temperature limiters; whichever owner clears last restores Eco.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DispatchHoldState {
    /// No dispatch is being held.
    #[default]
    Idle,
    /// A smart dispatch is running and the hold owns Eco Paused.
    Holding,
    /// The dispatch ended, or HEM restarted mid-hold. The restore is repeated
    /// each poll until read-back shows Eco, so a failed write is retried.
    Releasing,
}

impl DispatchHoldState {
    /// Whether the hold currently owns an Eco Paused battery state.
    pub(crate) fn is_actively_pausing(&self) -> bool {
        matches!(self, Self::Holding | Self::Releasing)
    }
}

/// Retry/confirmation bookkeeping for the shared native pause. The legacy
/// name is kept for the dispatch-hold tests and call sites that predate the
/// shared record (issue #529).
pub use crate::inverter::native_pause::NativePauseRetry as DispatchHoldRetry;

/// Whether one of the inverter's charge slots is charging the battery now:
/// charging enabled and the inverter's clock inside a slot.
pub(crate) fn charge_slot_running(snap: &InverterSnapshot, inverter_minute: u16) -> bool {
    snap.enable_charge && export_window_contains(&snap.charge_slots, inverter_minute)
}

/// Whether charge slot 1 specifically is running now: the slot a Planner
/// plan writes. Spread Charge lowers the charge limit for that slot only, not
/// because an unrelated slot 2 or 3 happens to be running.
pub(crate) fn charge_slot_1_running(snap: &InverterSnapshot, inverter_minute: u16) -> bool {
    snap.enable_charge
        && export_window_contains(
            &snap.charge_slots[..snap.charge_slots.len().min(1)],
            inverter_minute,
        )
}

/// Whether the dispatch hold can leave a starting smart charge alone because
/// a charge slot is charging the battery, so it can't empty into the car. Not
/// while HR 318 pauses charging (the charge cap, a remote pause): the slot
/// then isn't keeping the battery from discharging.
fn charge_slot_protects_battery(snap: &InverterSnapshot, inverter_minute: u16) -> bool {
    charge_slot_running(snap, inverter_minute) && !matches!(snap.battery_pause_mode, 1 | 3)
}

/// Whether the dispatch hold stays out of a running smart charge this poll
/// because a charge slot is charging the battery. Read by the hold itself and,
/// after the poll's evaluation, for the Octopus page.
pub(crate) fn dispatch_hold_left_to_charge_slot(
    snap: &InverterSnapshot,
    in_dispatch: bool,
    state: &DispatchHoldState,
    inverter_minute: u16,
) -> bool {
    in_dispatch
        && *state == DispatchHoldState::Idle
        && charge_slot_protects_battery(snap, inverter_minute)
}

#[cfg(test)]
pub(crate) fn check_dispatch_hold(
    snap: &InverterSnapshot,
    in_dispatch: bool,
    state: &mut DispatchHoldState,
    saved: &mut Option<LoadLimiterSaved>,
    other_active: bool,
    reassert_pause: bool,
) -> Option<Vec<RegisterWrite>> {
    check_dispatch_hold_with_retry(
        snap,
        in_dispatch,
        state,
        &mut DispatchHoldRetry::default(),
        saved,
        other_active,
        reassert_pause,
    )
}

/// Evaluate the dispatch hold. `in_dispatch` is true only while a smart
/// dispatch is running and the dispatch list is fresh; anything unknown means
/// normal behaviour. `other_active` is another limiter that owns the shared
/// Eco Paused state; `reassert_pause` is set when a discharge command earlier
/// in this poll may have overridden the pause. `retry` spaces out a pause the
/// inverter keeps refusing; the restore is never spaced out.
pub(crate) fn check_dispatch_hold_with_retry(
    snap: &InverterSnapshot,
    in_dispatch: bool,
    state: &mut DispatchHoldState,
    retry: &mut DispatchHoldRetry,
    saved: &mut Option<LoadLimiterSaved>,
    other_active: bool,
    reassert_pause: bool,
) -> Option<Vec<RegisterWrite>> {
    if in_dispatch {
        let starting = *state == DispatchHoldState::Idle;
        // The hold ends by restoring plain Eco, so it only starts from plain
        // Eco (where the battery would drain into the car outside the user's
        // own schedules) or by joining a pause another HEM owner holds. A
        // manual Pause, Timed Demand or Timed Export is the user's choice and
        // is left alone: restoring Eco at the end would undo it.
        if starting && !other_active && snap.battery_mode != BatteryMode::Eco {
            // Per poll for the whole dispatch, so debug rather than info.
            tracing::debug!(
                mode = ?snap.battery_mode,
                "Dispatch hold: smart charging running, but the battery is not in plain Eco; leaving it alone"
            );
            return None;
        }
        if *state != DispatchHoldState::Holding {
            // A new dispatch, or one resumed while the restore was retried:
            // the pause gets a fresh set of attempts and notification.
            *retry = DispatchHoldRetry::default();
        }
        *state = DispatchHoldState::Holding;
        if starting {
            // Capture the reserve only for the first owner of the pause; a
            // limiter already pausing has saved the real baseline.
            if saved.is_none() && (4..100).contains(&(snap.battery_reserve as u16)) {
                *saved = Some(LoadLimiterSaved {
                    reserve: snap.battery_reserve as u16,
                });
            }
            // An owner that is starting always writes the pause, even when
            // another owner holds it: that owner may be restoring Eco in this
            // same poll, and these writes follow its restore. They change
            // nothing if the battery is already paused.
            tracing::info!("Dispatch hold: smart charging started, pausing battery discharge");
            retry.record_attempt(snap.timestamp);
            return Some(discharge_pause_writes(snap.device_type, 100));
        }
        if snap.battery_mode == BatteryMode::EcoPaused {
            retry.confirmed();
            if reassert_pause {
                return Some(discharge_pause_writes(snap.device_type, 100));
            }
            return None;
        }
        if !retry.failing && retry.pause_overdue(snap.timestamp) {
            retry.failing = true;
            tracing::warn!(
                mode = ?snap.battery_mode,
                "Dispatch hold: the inverter isn't taking the pause; retrying every 5 minutes"
            );
        }
        // An in-poll discharge command runs unopposed until the next attempt,
        // so it is always answered, back-off or not.
        if reassert_pause || retry.attempt_due(snap.timestamp) {
            retry.record_attempt(snap.timestamp);
            return Some(discharge_pause_writes(snap.device_type, 100));
        }
        return None;
    }

    // The restore's clock runs across polls; everything else starts afresh.
    let restore_started = (*state == DispatchHoldState::Releasing)
        .then_some(retry.restore_started)
        .flatten();
    *retry = DispatchHoldRetry::default();
    retry.restore_started = restore_started;
    match state {
        DispatchHoldState::Idle => None,
        DispatchHoldState::Holding | DispatchHoldState::Releasing => {
            if other_active {
                // The remaining owner restores Eco and needs the baseline.
                *state = DispatchHoldState::Idle;
                retry.restore_started = None;
                return None;
            }
            // Plain Eco is not enough: a reserve still at the SOC (a limiter's
            // pause) decodes as Eco too (code review, 11 Dec, 2nd round, #5).
            if *state == DispatchHoldState::Releasing && reserve_pause_restored(snap, saved) {
                *saved = None;
                *state = DispatchHoldState::Idle;
                retry.restore_started = None;
                return None;
            }
            if retry.restore_timed_out(snap.timestamp) {
                // Like the AIO restore: alert with what to put back, and let go.
                let reserve = saved.take().map(|value| value.reserve).unwrap_or(4);
                tracing::warn!(
                    "Dispatch hold: the inverter didn't take the restore in 15 minutes; giving up"
                );
                *state = DispatchHoldState::Idle;
                retry.restore_started = None;
                retry.gave_up = Some(format!(
                    "Eco mode with a minimum charge (reserve) of {reserve}%"
                ));
                return None;
            }
            if *state == DispatchHoldState::Holding {
                tracing::info!("Dispatch hold: smart charging ended, restoring Eco");
            }
            // Keep the saved reserve until read-back confirms Eco, so a
            // failed write is retried with the same value.
            *state = DispatchHoldState::Releasing;
            let reserve = saved.as_ref().map(|value| value.reserve).unwrap_or(4);
            Some(discharge_pause_writes(snap.device_type, reserve))
        }
    }
}

// ---------------------------------------------------------------------------
// Native dispatch pause on the single-phase All-in-Ones (issue #431)
// ---------------------------------------------------------------------------

/// Whether the dispatch hold pauses this model with HR 318 instead of a 100%
/// reserve. An AIO in #431 timed out on every reserve = 100 write, and on
/// every model the reserve = 100 hold trickle-charged the battery (#529), so
/// the hold uses the shared native record wherever HR 318 works (#529 phase
/// 4), as the limiters do. Only models without it keep the reserve fallback.
pub(crate) fn uses_native_dispatch_pause(device: DeviceType, arm_fw: u16) -> bool {
    device.pauses_battery_natively(arm_fw)
}

/// The dispatch hold on an All-in-One, with HR 318 instead of the shared
/// reserve pause (issue #431).
///
/// Kept as a thin wrapper over [`crate::inverter::native_pause::apply`] so the
/// issue #431 tests and the call sites that predate the shared record keep
/// their shape. The poll loop uses the shared record directly, where the load
/// limiter can join the same owner bit (issue #529).
#[cfg(test)]
pub(crate) fn check_native_dispatch_hold(
    snap: &InverterSnapshot,
    in_dispatch: bool,
    state: &mut DispatchHoldState,
    retry: &mut DispatchHoldRetry,
    record: &mut Option<DispatchHoldNative>,
    other_active: bool,
    reassert_pause: bool,
) -> Option<Vec<RegisterWrite>> {
    use crate::inverter::native_pause::{
        apply, NativePauseHold, NativePauseRequest, OWNER_DISCHARGE,
    };

    let mut hold = record
        .take()
        .map(|legacy| NativePauseHold::from_legacy_dispatch(&legacy));
    // The hold only starts from plain Eco, or when joining a pause another HEM
    // owner holds; it never over another controller's own pause.
    let start_allowed = other_active || snap.battery_mode == BatteryMode::Eco;
    let mut request = NativePauseRequest {
        owners: if in_dispatch && start_allowed {
            OWNER_DISCHARGE
        } else {
            0
        },
        start_allowed,
        reassert: reassert_pause,
        replace_reserve: None,
        dispatch_hold: in_dispatch,
        hold_still: false,
        prior: None,
    };
    if !in_dispatch {
        request.release(OWNER_DISCHARGE);
    }
    let outcome = apply(snap, &mut hold, retry, request, snap.timestamp);
    *record = hold.as_ref().and_then(NativePauseHold::to_legacy_dispatch);
    *state = match (hold.is_some(), in_dispatch) {
        (true, true) => DispatchHoldState::Holding,
        (true, false) => DispatchHoldState::Releasing,
        (false, _) => DispatchHoldState::Idle,
    };
    (!outcome.writes.is_empty()).then_some(outcome.writes)
}

/// Label of the dispatch hold's writes from [`evaluate_pause_limiters`]. The
/// poll loop tells the hold's writes from the limiters' by it, to pick their
/// arbiter owner, so it must be this constant on both sides.
pub(crate) const DISPATCH_HOLD_LABEL: &str = "Dispatch hold";

/// Label of the load limiter's native HR 318 writes. Kept apart from its
/// reserve-path "Load limiter" writes: only the native batch depends on the
/// record being saved first, so only it may be dropped when that save fails.
pub(crate) const NATIVE_LOAD_LIMITER_LABEL: &str = "Load limiter (native pause)";

/// Label of the temperature limiter's native HR 318 writes (phase 3).
pub(crate) const NATIVE_TEMPERATURE_LIMITER_LABEL: &str = "Temperature limiter (native pause)";

/// Label of the dashboard Pause's native HR 318 writes (phase 3). The arbiter
/// treats these as `ExplicitPause`, not `Safety`.
pub(crate) const NATIVE_MANUAL_PAUSE_LABEL: &str = "Pause (native pause)";
/// The charge cap's own writes to the shared record (issue #529, phase 4).
/// They stop charging only, so they never claim discharge control.
pub(crate) const NATIVE_CHARGE_CAP_LABEL: &str = "Charge cap (native pause)";

/// The discharge pause owners, which share one Eco Paused state and one
/// saved pre-pause reserve, plus the shared native HR 318 record (issue #529).
pub(crate) struct PauseLimiters<'a> {
    pub temperature_config: &'a TemperatureLimiterConfig,
    pub temperature_state: &'a mut TemperatureLimiterState,
    pub load_config: &'a LoadLimiterConfig,
    pub load_state: &'a mut LoadLimiterState,
    pub dispatch_state: &'a mut DispatchHoldState,
    /// Retry bookkeeping for the reserve-path dispatch hold (off the AIO).
    pub dispatch_retry: &'a mut DispatchHoldRetry,
    /// Retry/confirmation bookkeeping for the shared native record. Kept
    /// apart from the reserve hold's: both can hold at once off the AIO, and
    /// sharing let the hold's per-poll reset wipe the record's back-off and
    /// give-up (review, 10 Dec, #1).
    pub native_retry: &'a mut crate::inverter::native_pause::NativePauseRetry,
    /// The shared HR 318-320 capture (issues #431 and #529); `None` while the
    /// reserve pause is in use.
    pub native_hold: &'a mut Option<NativePauseHold>,
    pub saved: &'a mut Option<LoadLimiterSaved>,
    /// The dashboard Pause holds the shared native pause until Resume (phase
    /// 3). Only ever set on a model with HR 318.
    pub manual_pause: bool,
    /// The authenticated external pause (or dashboard Timed Discharge) owns
    /// HR 318 this poll. The limiters stand down to the reserve path rather
    /// than writing a second owner; phase 4 folds that path into the record.
    pub external_pause: bool,
    /// The charge cap's wish for the record's charge owner (issue #529, phase
    /// 4), decided earlier in the poll.
    pub charge: crate::inverter::charge_cap::ChargeCapRequest,
    /// HR 318-320 that Force Discharge or calibration lifted and will put
    /// back: a capture meanwhile owes these back (code review, 11 Dec, #4).
    pub borrowed_prior: Option<(u16, u16, u16)>,
    /// Set when the record found the cap's charge-only pause replaced by
    /// another controller's, so the cap can say it is blocked.
    pub charge_blocked: &'a mut bool,
}

/// What the native load-limiter state machine wants this poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NativeLoadDecision {
    /// Not pausing.
    Idle,
    /// This owner wants the shared discharge pause.
    Want,
    /// Release this owner; the native record restores when no owner remains.
    Release,
}

/// Load-limiter transitions on the shared native pause.
///
/// Mirrors [`check_load_limiter_at`] but asks the shared record whether the
/// pause is applied or restored instead of reading `BatteryMode::EcoPaused`.
/// `can_start` is false when another mechanism owns the pause or the battery is
/// not in a mode HEM may pause from; the high-load countdown then waits instead
/// of claiming a pause that never went out.
#[allow(clippy::too_many_arguments)]
pub(crate) fn advance_load_limiter_native(
    snap: &InverterSnapshot,
    config: &LoadLimiterConfig,
    state: &mut LoadLimiterState,
    poll_interval_secs: u64,
    now_minutes: u16,
    _paused: bool,
    restored: bool,
    other_active: bool,
    can_start: bool,
) -> NativeLoadDecision {
    if !config.enabled {
        if state.is_actively_pausing() {
            tracing::info!(
                other_active,
                "Load limiter: disabled while active, releasing native pause ownership"
            );
            *state = LoadLimiterState::Idle;
            return NativeLoadDecision::Release;
        }
        *state = LoadLimiterState::Idle;
        return NativeLoadDecision::Idle;
    }

    let start_mins = config.start_hour as u16 * 60 + config.start_minute as u16;
    let end_mins = config.end_hour as u16 * 60 + config.end_minute as u16;
    let in_window = if start_mins == 0 && end_mins == 0 {
        true
    } else if end_mins <= start_mins {
        now_minutes >= start_mins || now_minutes < end_mins
    } else {
        now_minutes >= start_mins && now_minutes < end_mins
    };
    if !in_window {
        if state.is_actively_pausing() {
            tracing::info!(
                other_active,
                "Load limiter: outside activation window, releasing native pause ownership"
            );
            *state = LoadLimiterState::Idle;
            return NativeLoadDecision::Release;
        }
        *state = LoadLimiterState::Idle;
        return NativeLoadDecision::Idle;
    }

    let home_power = snap.home_power;
    let threshold = config.threshold_w as i32;
    let debounce_count = if poll_interval_secs == 0 {
        config.trigger_delay_minutes
    } else {
        (config.trigger_delay_minutes as u64 * 60).div_ceil(poll_interval_secs) as u32
    };

    let decision = match state {
        LoadLimiterState::Idle => {
            if home_power > threshold {
                tracing::info!(
                    home_power,
                    threshold,
                    "Load limiter: home load above threshold - counting (native pause)"
                );
                *state = LoadLimiterState::HighLoadPending { consecutive: 1 };
            }
            NativeLoadDecision::Idle
        }
        LoadLimiterState::HighLoadPending { consecutive } => {
            if home_power > threshold {
                *consecutive += 1;
                if *consecutive >= debounce_count && can_start {
                    tracing::info!(
                        home_power,
                        threshold,
                        "Load limiter: pausing battery discharge (HR 318)"
                    );
                    *state = LoadLimiterState::Paused;
                    NativeLoadDecision::Want
                } else {
                    NativeLoadDecision::Idle
                }
            } else {
                tracing::info!(
                    home_power,
                    threshold,
                    consecutive,
                    "Load limiter: load dropped below threshold, resetting count"
                );
                *state = LoadLimiterState::Idle;
                NativeLoadDecision::Idle
            }
        }
        LoadLimiterState::Paused => {
            if home_power <= threshold {
                tracing::info!(
                    home_power,
                    threshold,
                    "Load limiter: load below threshold - counting (native pause)"
                );
                *state = LoadLimiterState::LowLoadPending { consecutive: 1 };
            }
            NativeLoadDecision::Want
        }
        LoadLimiterState::PausedFromRestart => {
            if restored {
                tracing::info!("Load limiter: post-crash - native pause already restored");
                *state = LoadLimiterState::Idle;
                NativeLoadDecision::Idle
            } else if home_power <= threshold {
                if other_active {
                    *state = LoadLimiterState::Idle;
                    NativeLoadDecision::Idle
                } else {
                    tracing::info!(
                        home_power,
                        "Load limiter: post-crash - load below threshold, releasing native pause"
                    );
                    // Like every other release: the record (if any) restores
                    // itself; staying here returned Release forever when
                    // there was nothing to restore (review, 10 Dec, #5).
                    *state = LoadLimiterState::Idle;
                    NativeLoadDecision::Release
                }
            } else {
                tracing::info!(
                    home_power,
                    threshold,
                    "Load limiter: post-crash - load still high, staying paused"
                );
                *state = LoadLimiterState::Paused;
                NativeLoadDecision::Want
            }
        }
        LoadLimiterState::LowLoadPending { consecutive } => {
            if home_power <= threshold {
                *consecutive += 1;
                if *consecutive >= debounce_count {
                    tracing::info!(
                        consecutive = *consecutive,
                        other_active,
                        "Load limiter: load recovered, releasing native pause ownership"
                    );
                    *state = LoadLimiterState::Idle;
                    NativeLoadDecision::Release
                } else {
                    NativeLoadDecision::Want
                }
            } else {
                tracing::info!(
                    home_power,
                    threshold,
                    consecutive,
                    "Load limiter: load rose above threshold, staying paused"
                );
                *state = LoadLimiterState::Paused;
                NativeLoadDecision::Want
            }
        }
    };
    // An active state keeps the owner bit until it explicitly releases, even
    // when its own read-back is already confirmed and no write is due.
    if decision == NativeLoadDecision::Idle && state.is_actively_pausing() {
        NativeLoadDecision::Want
    } else {
        decision
    }
}

/// Temperature-limiter transitions on the shared native pause (issue #529,
/// phase 3). The record confirms, reasserts and restores; this only says
/// whether the limiter wants the discharge pause. It is a safety owner and
/// pauses from any mode, like its reserve path.
pub(crate) fn advance_temperature_limiter_native(
    snap: &InverterSnapshot,
    config: &TemperatureLimiterConfig,
    state: &mut TemperatureLimiterState,
) -> NativeLoadDecision {
    if !config.enabled {
        let was_active = state.is_actively_pausing();
        *state = TemperatureLimiterState::Idle;
        return if was_active {
            NativeLoadDecision::Release
        } else {
            NativeLoadDecision::Idle
        };
    }
    let temperature = snap.inverter_temperature;
    if !temperature.is_finite() {
        return if state.is_actively_pausing() {
            NativeLoadDecision::Want
        } else {
            NativeLoadDecision::Idle
        };
    }
    let start = |state: &mut TemperatureLimiterState| {
        tracing::warn!(
            temperature,
            threshold = config.high_threshold,
            "Temperature limiter: pausing battery discharge (HR 318)"
        );
        *state = TemperatureLimiterState::Paused;
        NativeLoadDecision::Want
    };
    let release = |state: &mut TemperatureLimiterState| {
        tracing::info!(
            temperature,
            threshold = config.recovery_threshold,
            "Temperature limiter: cooled, releasing native pause ownership"
        );
        *state = TemperatureLimiterState::Idle;
        NativeLoadDecision::Release
    };
    match state {
        TemperatureLimiterState::Idle => {
            if temperature < config.high_threshold {
                NativeLoadDecision::Idle
            } else if config.confirmation_readings <= 1 {
                start(state)
            } else {
                *state = TemperatureLimiterState::HighPending { consecutive: 1 };
                NativeLoadDecision::Idle
            }
        }
        TemperatureLimiterState::HighPending { consecutive } => {
            if temperature < config.high_threshold {
                *state = TemperatureLimiterState::Idle;
                NativeLoadDecision::Idle
            } else {
                *consecutive += 1;
                if *consecutive >= config.confirmation_readings {
                    start(state)
                } else {
                    NativeLoadDecision::Idle
                }
            }
        }
        TemperatureLimiterState::Paused => {
            if temperature > config.recovery_threshold {
                NativeLoadDecision::Want
            } else if config.confirmation_readings <= 1 {
                release(state)
            } else {
                *state = TemperatureLimiterState::CoolingPending { consecutive: 1 };
                NativeLoadDecision::Want
            }
        }
        TemperatureLimiterState::PausedFromRestart => {
            if temperature <= config.recovery_threshold {
                release(state)
            } else {
                *state = TemperatureLimiterState::Paused;
                NativeLoadDecision::Want
            }
        }
        TemperatureLimiterState::CoolingPending { consecutive } => {
            if temperature <= config.recovery_threshold {
                *consecutive += 1;
                if *consecutive >= config.confirmation_readings {
                    release(state)
                } else {
                    NativeLoadDecision::Want
                }
            } else {
                if temperature >= config.high_threshold {
                    *state = TemperatureLimiterState::Paused;
                }
                NativeLoadDecision::Want
            }
        }
    }
}

/// One poll of every discharge pause owner. Returns the writes to issue, in
/// order, labelled for the log.
///
/// Each owner releases only its own claim, and the last to clear restores
/// Eco. The dispatch hold runs before the load limiter: the load limiter
/// consumes the saved reserve as it restores, so a dispatch starting in the
/// same poll must already count as an owner or the real baseline is lost.
pub(crate) fn evaluate_pause_limiters(
    snap: &InverterSnapshot,
    limiters: PauseLimiters<'_>,
    in_dispatch: bool,
    poll_interval_secs: u64,
    now_minutes: u16,
    reassert_pause: bool,
) -> Vec<(&'static str, Vec<RegisterWrite>)> {
    use crate::inverter::native_pause::{
        apply, is_applied, is_restored, NativePauseRequest, OWNER_CHARGE, OWNER_DISCHARGE,
    };

    let PauseLimiters {
        temperature_config,
        temperature_state,
        load_config,
        load_state,
        dispatch_state,
        dispatch_retry,
        native_retry,
        native_hold,
        saved,
        manual_pause,
        external_pause,
        charge,
        charge_blocked,
        borrowed_prior,
    } = limiters;
    let load_was_active = load_state.is_actively_pausing();
    let temperature_was_active = temperature_state.is_actively_pausing();
    let record_discharge = native_hold
        .as_ref()
        .is_some_and(|hold| hold.owners & OWNER_DISCHARGE != 0);
    let arm_fw = snap.firmware_version.parse::<u16>().unwrap_or(0);
    // An existing record was captured on a model with the registers. One
    // misread firmware string must not move its owner onto the reserve path
    // and strand it (code review #9).
    let native_supported =
        snap.device_type.pauses_battery_natively(arm_fw) || native_hold.is_some();
    let load_was_native = load_was_active && record_discharge;
    // A limiter an older HEM left pausing through the reserve finishes there:
    // only that path puts the reserve back. The saved baseline marks it, and
    // so does a restart onto Eco Paused with no record, from a version that
    // saved none (code review, 11 Dec, #5). A native start still waiting for
    // its record has neither.
    let reserve_leftover = |restarted: bool| {
        !record_discharge
            && (saved.is_some() || (restarted && snap.battery_mode == BatteryMode::EcoPaused))
    };
    let load_on_reserve_leftover = load_was_active
        && reserve_leftover(matches!(*load_state, LoadLimiterState::PausedFromRestart));
    let temperature_on_reserve_leftover = temperature_was_active
        && reserve_leftover(matches!(
            *temperature_state,
            TemperatureLimiterState::PausedFromRestart
        ));

    // The dispatch hold's native path belongs to the AIO models (issue #431).
    // A record the load limiter started is not a licence for the hold to use
    // HR 318 on a model it never did: on a Gen3 that made the hold skip its
    // own reserve restore (code review #1).
    // A hold already pausing with no record of its own began on the reserve
    // (an older HEM) and finishes there, or its reserve 100 is never put
    // back (review, 10 Dec, #6).
    let reserve_hold_in_progress = dispatch_state.is_actively_pausing()
        && !native_hold.as_ref().is_some_and(|hold| hold.dispatch_hold);
    // A limiter still finishing a reserve pause keeps the hold on the
    // reserve with it, as it keeps the temperature limiter and the dashboard
    // Pause: a discharge owner on the record would make that limiter look
    // native, and its saved reserve would never be put back (review, 10 Dec,
    // #4).
    let reserve_limiter_in_progress = load_on_reserve_leftover || temperature_on_reserve_leftover;
    let dispatch_native =
        native_supported && !reserve_hold_in_progress && !reserve_limiter_in_progress;
    let dispatch_was_active = dispatch_state.is_actively_pausing() && !dispatch_native;

    // A charge slot charging the battery already stops it emptying into the
    // car, so the hold doesn't start; it pauses if the slot ends before the
    // dispatch does. A hold already holding carries on.
    let in_dispatch =
        if dispatch_hold_left_to_charge_slot(snap, in_dispatch, dispatch_state, now_minutes) {
            tracing::debug!("Dispatch hold: a charge slot is charging the battery; not pausing");
            false
        } else {
            in_dispatch
        };

    // The temperature limiter joins the shared native record like the load
    // limiter (phase 3), on the same terms: never over a reserve pause another
    // owner holds, and a pause it already holds through the reserve finishes
    // there. Otherwise a model with HR 318 never pauses with the reserve
    // (phase 5): under an external pause it waits for its record, below.
    let load_on_reserve = load_was_active && !load_was_native;
    let temperature_native = native_supported
        && !dispatch_was_active
        && !load_on_reserve_leftover
        && !temperature_on_reserve_leftover;
    let mut temperature_wants = false;
    let temperature = if temperature_native {
        temperature_wants =
            advance_temperature_limiter_native(snap, temperature_config, temperature_state)
                == NativeLoadDecision::Want;
        None
    } else {
        check_temperature_limiter_inner(
            snap,
            temperature_config,
            temperature_state,
            saved,
            load_on_reserve || dispatch_was_active,
            dispatch_was_active,
            reassert_pause,
        )
    };
    let temperature_active = temperature_state.is_actively_pausing();
    // Only a reserve-path temperature pause shares the saved reserve.
    let temperature_reserve_active = temperature_active && !temperature_native;

    let dispatch_start_allowed = native_hold
        .as_ref()
        .is_some_and(|hold| hold.owners & OWNER_DISCHARGE != 0)
        || temperature_active
        || (load_was_active && !load_was_native)
        || snap.battery_mode == BatteryMode::Eco;
    // Only the AIO hold owns the native pause; elsewhere it is the reserve
    // pause below and must not also claim HR 318.
    let dispatch_wants = dispatch_native && in_dispatch && dispatch_start_allowed;
    let dispatch_reserve = if dispatch_native {
        None
    } else {
        check_dispatch_hold_with_retry(
            snap,
            in_dispatch,
            dispatch_state,
            dispatch_retry,
            saved,
            temperature_reserve_active || load_on_reserve,
            reassert_pause,
        )
    };
    let dispatch_shares_reserve = dispatch_state.is_actively_pausing() && !dispatch_native;

    // The native load limiter runs on every model with HR 318 (phase 5); the
    // reserve path (with reserve = current SOC, never 100) is for the models
    // without it, and to finish a reserve pause another owner still holds.
    // Under an external pause or over an Eco Paused it waits natively: the
    // record doesn't start over the external pause, and Eco Paused already
    // stops discharge.
    let load_native_blocked = !native_supported
        || temperature_reserve_active
        || dispatch_shares_reserve
        // A limiter already pausing through the reserve (under the external
        // pause or the temperature limiter, or before a restart) finishes
        // there: only that path puts its saved reserve back (review, 10 Dec,
        // #2). The saved baseline is what marks it: a native start still
        // waiting for its record (no fresh read yet, or a save that failed)
        // is Paused too, with nothing saved, and stays native.
        || load_on_reserve_leftover;
    let load_native = !load_native_blocked;
    let mut load_wants = false;
    let load_reserve = if load_native {
        let paused = is_applied(snap, native_hold.as_ref());
        let restored = is_restored(snap, native_hold.as_ref());
        let can_start =
            snap.battery_mode == BatteryMode::Eco || load_was_active || native_hold.is_some();
        let decision = advance_load_limiter_native(
            snap,
            load_config,
            load_state,
            poll_interval_secs,
            now_minutes,
            paused,
            restored,
            false,
            can_start,
        );
        load_wants = decision == NativeLoadDecision::Want;
        None
    } else {
        check_load_limiter_inner(
            snap,
            load_config,
            load_state,
            poll_interval_secs,
            saved,
            now_minutes,
            // The external pause only ever restores HR 318-320, never the
            // reserve, so it is no co-owner of this pause (review, 10 Dec, #2).
            temperature_reserve_active || dispatch_shares_reserve,
            dispatch_shares_reserve,
        )
    };

    let mut owners = 0;
    if load_wants {
        owners |= OWNER_DISCHARGE;
    }
    if dispatch_wants {
        owners |= OWNER_DISCHARGE;
    }
    if temperature_wants {
        owners |= OWNER_DISCHARGE;
    }
    // The dashboard Pause stays until Resume clears the flag. A reserve pause
    // another owner holds is left to finish first, as for the load limiter.
    let manual_wants = manual_pause
        && native_supported
        && !temperature_reserve_active
        && !dispatch_shares_reserve
        && !load_on_reserve_leftover;
    if manual_wants {
        owners |= OWNER_DISCHARGE;
    }
    let discharge_wanted = owners & OWNER_DISCHARGE != 0;
    // The charge cap's own wish carries its start rules (only from mode 0,
    // or joining HEM's discharge pause), so any owner may start the record.
    if charge.wants {
        owners |= OWNER_CHARGE;
    }
    let record_charge = native_hold
        .as_ref()
        .is_some_and(|hold| hold.owners & OWNER_CHARGE != 0);
    // A fresh read that doesn't show HEM's pause (the 16:42/17:08 lapse) is
    // answered by the record's own mismatch path in every active state: at
    // once after a confirmed pause, then on the #431 back-off if the inverter
    // keeps refusing (code review #3). `reassert` is only for a discharge
    // command sent earlier in this poll, which the read can't show yet.
    // An external pause owns HR 318 while it runs; keep an existing native
    // record untouched and let it resume (or restore) when the external pause
    // ends, and start none under it: the owners wait and start once it ends.
    // A charge-only record waits the same way while the cap stands aside for
    // calibration or Force Discharge's restore, which lift and put back its
    // mode themselves (#426).
    let record_discharge_now = native_hold
        .as_ref()
        .is_some_and(|hold| hold.owners & OWNER_DISCHARGE != 0);
    let hold_still =
        external_pause || (charge.hold_still && !discharge_wanted && !record_discharge_now);
    let request = NativePauseRequest {
        owners,
        start_allowed: owners != 0 && !external_pause,
        prior: borrowed_prior,
        // A discharge command earlier in this poll can't have touched the
        // cap's charge pause.
        reassert: discharge_wanted && reassert_pause,
        replace_reserve: None,
        dispatch_hold: dispatch_wants,
        hold_still,
    };
    // Whose pause this is comes from the record as it stood before `apply`:
    // a give-up drops the record, and on the AIO a limiter's restore is not
    // the car's (review, 10 Dec, #4).
    let record_dispatch =
        dispatch_wants || native_hold.as_ref().is_some_and(|hold| hold.dispatch_hold);
    let native = apply(snap, native_hold, native_retry, request, snap.timestamp);
    *charge_blocked = native.charge_blocked;
    if dispatch_native {
        // Only the hold's own claim counts. A record the load limiter holds
        // (or is restoring) is not the dispatch hold, and reporting it as one
        // refused Force and Pause with "dispatch hold restoring" (code review
        // #2). The record keeps the flag while the hold's restore runs.
        let dispatch_owned = native_hold.as_ref().is_some_and(|hold| hold.dispatch_hold);
        *dispatch_state = match (dispatch_owned, dispatch_wants) {
            (true, true) => DispatchHoldState::Holding,
            (true, false) => DispatchHoldState::Releasing,
            (false, _) => DispatchHoldState::Idle,
        };
    }
    // A release is still the load limiter's write even though its state has
    // already dropped to Idle: keep the label so the arbiter treats it as
    // Safety and the log names the owner that is letting go.
    let native_from_load = load_native && (load_wants || load_was_active);
    let native_from_temperature =
        temperature_native && (temperature_wants || temperature_was_active);
    let (native_source, native_label) = if native_from_load {
        ("load_limiter", NATIVE_LOAD_LIMITER_LABEL)
    } else if native_from_temperature {
        ("temperature_limiter", NATIVE_TEMPERATURE_LIMITER_LABEL)
    } else if record_dispatch {
        ("dispatch_hold", DISPATCH_HOLD_LABEL)
    } else if manual_wants {
        ("manual_pause", NATIVE_MANUAL_PAUSE_LABEL)
    } else if !record_discharge && (charge.wants || record_charge) {
        // Nothing on the discharge side, before or now: the cap's alone.
        ("charge_cap", NATIVE_CHARGE_CAP_LABEL)
    } else {
        ("native_pause", "Native pause")
    };
    if native_retry.gave_up.is_some() && native_retry.gave_up_source.is_none() {
        native_retry.gave_up_source = Some(native_source.to_string());
    }

    [
        ("Temperature limiter", temperature),
        (DISPATCH_HOLD_LABEL, dispatch_reserve),
        ("Load limiter", load_reserve),
        (
            native_label,
            (!native.writes.is_empty()).then_some(native.writes),
        ),
    ]
    .into_iter()
    .filter_map(|(label, writes)| writes.map(|writes| (label, writes)))
    .collect()
}

/// Check load discharge limiter and return register writes if the state
/// machine transitions to Paused or back to Idle.
///
/// Returns `Some(writes)` when a transition requires register writes,
/// `None` otherwise.
#[cfg(test)]
pub(crate) fn check_load_limiter(
    snap: &InverterSnapshot,
    config: &LoadLimiterConfig,
    state: &mut LoadLimiterState,
    poll_interval_secs: u64,
    saved: &mut Option<LoadLimiterSaved>,
) -> Option<Vec<RegisterWrite>> {
    check_load_limiter_with_other_pause(snap, config, state, poll_interval_secs, saved, false)
}

#[cfg(test)]
pub(crate) fn check_load_limiter_with_other_pause(
    snap: &InverterSnapshot,
    config: &LoadLimiterConfig,
    state: &mut LoadLimiterState,
    poll_interval_secs: u64,
    saved: &mut Option<LoadLimiterSaved>,
    other_active: bool,
) -> Option<Vec<RegisterWrite>> {
    let now = chrono::Local::now();
    let now_minutes = now.hour() as u16 * 60 + now.minute() as u16;
    check_load_limiter_at(
        snap,
        config,
        state,
        poll_interval_secs,
        saved,
        now_minutes,
        other_active,
    )
}

#[cfg(test)]
pub(crate) fn check_load_limiter_at(
    snap: &InverterSnapshot,
    config: &LoadLimiterConfig,
    state: &mut LoadLimiterState,
    poll_interval_secs: u64,
    saved: &mut Option<LoadLimiterSaved>,
    now_minutes: u16,
    other_active: bool,
) -> Option<Vec<RegisterWrite>> {
    check_load_limiter_inner(
        snap,
        config,
        state,
        poll_interval_secs,
        saved,
        now_minutes,
        other_active,
        other_active,
    )
}

/// `full_hold_active`: the reserve dispatch hold is holding its 100 (see
/// `fallback_pause_applied`).
#[allow(clippy::too_many_arguments)]
fn check_load_limiter_inner(
    snap: &InverterSnapshot,
    config: &LoadLimiterConfig,
    state: &mut LoadLimiterState,
    poll_interval_secs: u64,
    saved: &mut Option<LoadLimiterSaved>,
    now_minutes: u16,
    other_active: bool,
    full_hold_active: bool,
) -> Option<Vec<RegisterWrite>> {
    if !config.enabled {
        if state.is_actively_pausing() {
            tracing::info!(
                other_active,
                "Load limiter: disabled while active, releasing pause ownership"
            );
            return begin_load_reserve_release(snap, state, saved, other_active);
        }
        *state = LoadLimiterState::Idle;
        return None;
    }

    // Check activation window.
    let start_mins = config.start_hour as u16 * 60 + config.start_minute as u16;
    let end_mins = config.end_hour as u16 * 60 + config.end_minute as u16;

    // All zeros means always active.
    let in_window = if start_mins == 0 && end_mins == 0 {
        true
    } else if end_mins <= start_mins {
        // Crosses midnight
        now_minutes >= start_mins || now_minutes < end_mins
    } else {
        now_minutes >= start_mins && now_minutes < end_mins
    };

    if !in_window {
        // Outside the window, discard any unfinished high-load countdown. If
        // the limiter already owns the pause (including the recovery delay),
        // restore Eco immediately rather than leaving the battery paused until
        // the activation window opens again.
        if state.is_actively_pausing() {
            tracing::info!(
                other_active,
                "Load limiter: outside activation window, releasing pause ownership"
            );
            return begin_load_reserve_release(snap, state, saved, other_active);
        }
        *state = LoadLimiterState::Idle;
        return None;
    }

    let home_power = snap.home_power;
    let threshold = config.threshold_w as i32;
    let debounce_count = if poll_interval_secs == 0 {
        config.trigger_delay_minutes // fallback
    } else {
        (config.trigger_delay_minutes as u64 * 60).div_ceil(poll_interval_secs) as u32
    };

    match state {
        LoadLimiterState::Idle => {
            if home_power > threshold {
                tracing::info!(
                    home_power,
                    threshold,
                    "Load limiter: home load above threshold - counting"
                );
                *state = LoadLimiterState::HighLoadPending { consecutive: 1 };
            }
        }
        LoadLimiterState::HighLoadPending { consecutive } => {
            if home_power > threshold {
                *consecutive += 1;
                if *consecutive >= debounce_count {
                    tracing::info!(
                        home_power,
                        threshold,
                        "Load limiter: pausing battery discharge (reserve fallback)"
                    );
                    *state = LoadLimiterState::Paused;
                    // Capture the reserve only for the first limiter taking
                    // ownership. A second limiter must preserve that baseline.
                    if saved.is_none() && (4..100).contains(&(snap.battery_reserve as u16)) {
                        *saved = Some(LoadLimiterSaved {
                            reserve: snap.battery_reserve as u16,
                        });
                    }
                    // Always write the pause, even when another owner holds
                    // it: that owner may be restoring Eco in this same poll,
                    // and this write follows its restore. It changes nothing
                    // if the battery is already paused.
                    return Some(discharge_pause_writes(
                        snap.device_type,
                        fallback_pause_reserve(snap),
                    ));
                }
            } else {
                tracing::info!(
                    home_power,
                    threshold,
                    consecutive,
                    "Load limiter: load dropped below threshold, resetting count"
                );
                *state = LoadLimiterState::Idle;
            }
        }
        LoadLimiterState::Paused => {
            if home_power <= threshold {
                tracing::info!(
                    home_power,
                    threshold,
                    "Load limiter: load below threshold - counting"
                );
                *state = LoadLimiterState::LowLoadPending { consecutive: 1 };
            } else if !fallback_pause_applied(snap, full_hold_active) {
                // A higher-priority safety pause may have been overwritten
                // by a manual or scheduled mode write. Reassert the pause
                // immediately while the load is still dangerous.
                return Some(discharge_pause_writes(
                    snap.device_type,
                    fallback_pause_reserve(snap),
                ));
            }
        }
        // Post-crash restart: the debounce delay already elapsed while
        // the app was down. If the battery is already back in Eco mode
        // (writes from a previous poll succeeded), transition to Idle.
        // If the load is below threshold, send restore writes but stay
        // in PausedFromRestart so a failed write (dongle busy on first
        // poll after reconnect) is retried on the next poll.
        // If the load is still high, transition to normal Paused.
        LoadLimiterState::PausedFromRestart => {
            // Writes from a previous poll succeeded — we're restored.
            if reserve_pause_restored(snap, saved) {
                tracing::info!(
                    "Load limiter: post-crash - battery already in Eco mode, restore confirmed"
                );
                if !other_active {
                    *saved = None;
                }
                *state = LoadLimiterState::Idle;
                return None;
            }

            if home_power <= threshold {
                if other_active {
                    *state = LoadLimiterState::Idle;
                    return None;
                }
                if reserve_release_overridden(snap) {
                    tracing::info!("Load limiter: another mode was chosen, leaving it in place");
                    *saved = None;
                    *state = LoadLimiterState::Idle;
                    return None;
                }
                let restore_reserve = saved.as_ref().map(|s| s.reserve).unwrap_or(4);
                tracing::info!(
                    restore_reserve,
                    "Load limiter: post-crash - load below threshold, restoring Eco"
                );
                // Stay in PausedFromRestart — if the write fails (dongle
                // busy on first poll after reconnect), the next poll will
                // retry. Once the battery mode flips to Eco, the check
                // above transitions to Idle.
                return Some(discharge_pause_writes(snap.device_type, restore_reserve));
            } else {
                tracing::info!(
                    home_power,
                    threshold,
                    "Load limiter: post-crash - load still high, staying Paused"
                );
                *state = LoadLimiterState::Paused;
                if !fallback_pause_applied(snap, full_hold_active) {
                    return Some(discharge_pause_writes(
                        snap.device_type,
                        fallback_pause_reserve(snap),
                    ));
                }
            }
        }
        LoadLimiterState::LowLoadPending { consecutive } => {
            if home_power <= threshold {
                *consecutive += 1;
                if *consecutive >= debounce_count {
                    tracing::info!(
                        consecutive = *consecutive,
                        other_active,
                        "Load limiter: load recovered, releasing pause ownership"
                    );
                    return begin_load_reserve_release(snap, state, saved, other_active);
                }
                // Periodic progress log every ~20% of the delay
                let every_nth = std::cmp::max(1, debounce_count / 5);
                if *consecutive % every_nth == 0 {
                    tracing::info!(
                        consecutive,
                        debounce_count,
                        "Load limiter: counting down - {}/{} polls remaining",
                        debounce_count - *consecutive,
                        debounce_count
                    );
                }
            } else {
                tracing::info!(
                    home_power,
                    threshold,
                    consecutive,
                    "Load limiter: load rose above threshold, staying Paused"
                );
                *state = LoadLimiterState::Paused;
            }
        }
    }

    None
}

// ===========================================================================
// Timed Export: types + transition logic
// ===========================================================================

/// State machine for Timed Export schedule management.
///
/// Timed Export is treated as a temporary override of the Eco baseline:
/// outside export windows the inverter is in Eco (HR27=1, HR59=0); inside
/// enabled windows the state machine transitions to maximum-power export
/// (HR27=0, HR59=1) and back to Eco at window exit.
///
/// The machine tracks:
/// - `desired_slots`: the user's configured export slots (persisted in settings)
/// - `device_rearm_confirmed`: whether firmware has been observed
///   re-arming HR59 when slots remain populated (requiring slot
///   clear/restore fallback)
///
/// Readback-confirmed state of the HEM-managed Timed Export schedule.
///
/// The machine is a **reconciler**: every poll compares the desired
/// condition (derived from the persisted schedule, the inverter-local time
/// and the HR318 pause gate) with the actual register readback, and issues
/// idempotent repair writes whenever the two disagree. Transitions are
/// confirmed from later poll snapshots, never assumed when writes are
/// queued; write failures are retried a bounded number of times and then
/// surface as [`TimedExportState::Error`].
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq, Eq)]
pub enum TimedExportState {
    /// No Timed Export schedule configured or schedule disabled.
    #[default]
    Off,
    /// Schedule configured but currently outside any export window.
    /// Inverter is in Eco (HR27=1, HR59=0). Physical slots may be populated
    /// (normal case) or cleared (re-arm fallback).
    Configured,
    /// Inside an export window, entry writes have been issued but not yet
    /// confirmed by a snapshot showing HR27=0/HR59=1 (model-routed).
    /// `polls_waiting` counts unconfirmed polls since the last issue;
    /// `retries` counts re-issues after failures or confirmation timeouts.
    Entering { polls_waiting: u32, retries: u32 },
    /// Export window active: HR27=0/HR59=1 confirmed, maximum-power export.
    Active,
    /// Window ended (or repair needed), exit writes issued but not yet
    /// confirmed by a snapshot showing HR59=0/HR27=1.
    Exiting { polls_waiting: u32, retries: u32 },
    /// Export window active but HR318 pause mode is blocking discharge.
    /// Schedule remains configured; export will resume when pause ends.
    BlockedByPause,
    /// Write failure or unexpected state; requires intervention. A schedule
    /// change (enable/disable or slot edit) clears this and retries.
    Error {
        /// Human-readable error description.
        reason: String,
        /// Whether the machine may retry on its own. True only for an
        /// exhausted entry/exit write ladder, where the cause (firmware
        /// re-arming, a slow readback, a busy dongle) can clear by itself.
        /// An error that leaves the inverter's physical schedule in doubt
        /// (a failed compensation) stays put until the user re-saves.
        #[serde(default)]
        recoverable: bool,
        /// Polls spent in `Error`, for the retry cooldown.
        #[serde(default)]
        polls: u32,
    },
}

impl TimedExportState {
    /// Whether the machine is waiting on confirmation of a boundary write.
    pub fn is_boundary_pending(&self) -> bool {
        matches!(
            self,
            TimedExportState::Entering { .. } | TimedExportState::Exiting { .. }
        )
    }

    /// Whether the Timed Export machine currently owns the discharge-control
    /// registers this cycle (entry/exit writes issued or export confirmed).
    /// Lower-priority automations (Cosy, Agile) must defer while this is set.
    pub fn owns_discharge_control(&self) -> bool {
        matches!(
            self,
            TimedExportState::Entering { .. }
                | TimedExportState::Active
                | TimedExportState::Exiting { .. }
        )
    }
}

/// Configuration for Timed Export state machine.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default)]
pub struct TimedExportConfig {
    /// Master toggle: whether the schedule is enabled.
    pub schedule_enabled: bool,
    /// Desired export slots (user-configured).
    pub slots: Vec<ScheduleSlot>,
    /// Whether firmware has confirmed HR59 re-arm behaviour (slots must be
    /// cleared outside windows and restored at entry).
    pub device_rearm_confirmed: bool,
    /// Durable stop/exit-pending marker (`Settings::timed_export_stop_pending`
    /// mirrored through `AppState::timed_export_stop_pending`). Set before a
    /// route disables the schedule and cleared only on a confirmed Eco
    /// baseline — armed registers plus populated slots are then residue of
    /// HEM's own incomplete stop and stay repairable, even across a restart.
    #[serde(default)]
    pub stop_pending: bool,
    /// A slot HEM ended at its floor for the rest of its window, on firmware
    /// that ignores Minimum SOC (issue #541, `inverter::timed_export_floor`).
    /// Its window counts as over for arming, exits and repairs
    /// ([`Self::exports_at`]), but it is still HEM's window: never read as
    /// another controller's export, and still claimed from Cosy and Agile.
    /// Set by the poll loop for one decision, never saved.
    #[serde(skip)]
    pub floor_ended_slot: Option<usize>,
}

impl TimedExportConfig {
    /// Whether HEM should be exporting at `minute_of_day`: inside one of its
    /// windows, other than one it has ended at its floor.
    pub fn exports_at(&self, minute_of_day: u16) -> bool {
        self.slots.iter().enumerate().any(|(index, slot)| {
            Some(index) != self.floor_ended_slot
                && is_in_export_window(std::slice::from_ref(slot), minute_of_day)
        })
    }
}

/// Decision output from the Timed Export state machine.
#[derive(Debug)]
pub struct TimedExportDecision {
    /// New state after evaluation.
    pub new_state: TimedExportState,
    /// Register writes to issue (empty if no transition needed). These are
    /// **fail-fast**: the caller must stop at the first write error so a
    /// rejected slot write can never be followed by an export-arm write.
    pub writes: Vec<RegisterWrite>,
    /// Structured log message for the transition (if any).
    pub log_message: Option<String>,
    /// Whether this batch disarms scheduled discharge (exit or repair).
    /// The poll loop uses it to anchor HR59 re-arm detection: observation
    /// of an unsolicited re-arm only begins after such a write has landed
    /// and been confirmed off by readback.
    pub is_exit_transition: bool,
}

/// Outcome of the writes issued for the previous poll's decision. Fed back
/// into [`check_timed_export`] so the machine can retry failures rather
/// than advancing on the assumption that queued writes succeeded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TimedExportWriteOutcome {
    /// No writes were issued on the previous poll.
    #[default]
    NoneIssued,
    /// Every write in the previous batch was accepted by the inverter.
    Succeeded,
    /// At least one write failed (fail-fast: later writes were skipped).
    Failed,
}

/// Polls to wait for readback confirmation after a *successful* write batch
/// before re-issuing it. Readback can lag the write by a poll cycle.
pub const TIMED_EXPORT_CONFIRM_GRACE_POLLS: u32 = 2;

/// Total re-issues of a boundary write batch before the machine gives up and
/// surfaces [`TimedExportState::Error`].
pub const TIMED_EXPORT_MAX_WRITE_RETRIES: u32 = 3;

/// Polls a recoverable `Error` waits before it tries the failed transition
/// again (about half an hour at the default poll interval). Keeps the write
/// rate low when something outside HEM keeps the inverter from settling.
pub const TIMED_EXPORT_ERROR_RETRY_POLLS: u32 = 30;

/// Clamp helper for the per-state retry bookkeeping.
fn bump(polls_waiting: &mut u32, retries: &mut u32) -> bool {
    if *polls_waiting >= TIMED_EXPORT_CONFIRM_GRACE_POLLS {
        *polls_waiting = 0;
        *retries += 1;
        *retries <= TIMED_EXPORT_MAX_WRITE_RETRIES
    } else {
        *polls_waiting += 1;
        true
    }
}

/// Check whether the current inverter-local time is inside any enabled slot.
///
/// `minute_of_day` is the current inverter-local time as minutes since midnight
/// (0-1439). Returns `true` if any enabled slot contains this minute.
pub fn export_window_contains(slots: &[ScheduleSlot], minute_of_day: u16) -> bool {
    is_in_export_window(slots, minute_of_day)
}

/// Whether Timed Export asks for the discharge-control domain this poll,
/// judged from the fresh snapshot. Cosy and Agile defer whenever this is true.
///
/// - The machine mid-transition always claims it.
/// - A HEM-managed schedule claims it inside a window, or whenever the
///   inverter is not confirmed in Eco (armed outside a window, or a pending
///   repair) — unless the machine is in `Error`. A recoverable `Error`
///   only retries after a long cooldown and an unrecoverable one never
///   does, so holding the claim in between would lock Cosy/Agile out; the
///   retry itself claims the domain again through `Exiting`/`Entering`.
/// - With no managed schedule, a non-Eco inverter claims it only when no
///   physical slot is configured: that is the slotless invalid state, whereas
///   an export set up elsewhere (e.g. the GivEnergy portal) has a slot and is
///   left to the automations to restore at their next boundary.
pub(crate) fn timed_export_claims_discharge(
    config: &TimedExportConfig,
    machine_state: &TimedExportState,
    snapshot: &InverterSnapshot,
    minute_of_day: u16,
) -> bool {
    if machine_state.owns_discharge_control() {
        return true;
    }
    let has_slots = config.slots.iter().any(ScheduleSlot::is_configured);
    let in_window = export_window_contains(&config.slots, minute_of_day);
    let eco_confirmed = snapshot.battery_power_mode == 1 && !snapshot.enable_discharge;
    let physical_slot_configured = snapshot
        .discharge_slots
        .iter()
        .any(ScheduleSlot::is_configured);
    if config.schedule_enabled {
        // An errored machine has given up (it never writes again until the
        // schedule is edited), so a non-Eco readback outside a window is no
        // longer a repair in progress. Holding the claim then would lock
        // Cosy/Agile out indefinitely with nothing left to clear it.
        let repair_pending =
            !eco_confirmed && !matches!(machine_state, TimedExportState::Error { .. });
        has_slots && (in_window || repair_pending)
    } else {
        !eco_confirmed && !physical_slot_configured
    }
}

/// What the poll loop tells [`check_timed_export`] about the reads around
/// this one. Named fields so the two flags can't be swapped at a call site.
#[derive(Debug, Clone, Copy, Default)]
pub struct RepairReadContext {
    /// The HR59 re-arm detector is holding repair writes to observe whether
    /// firmware re-asserts HR59; the machine must not disarm again meanwhile.
    pub rearm_observation_in_progress: bool,
    /// This read and the one judged on the previous poll both met the
    /// outside-window repair condition, with the same register shape, in
    /// different frames ([`RepairReads::judge`]). The repairs wait for this,
    /// so one bad read from the dongle never reaches the inverter (issue #501).
    pub repair_confirmed: bool,
}

/// Whether HEM's own export may be what has the inverter armed (issue #501):
/// entering, in, paused in or leaving a window, or errored inside one. HEM's
/// own arm reads just like another controller's, so it is never stood back
/// from; only `Off`, `Configured` and an `Error` outside HEM's windows are.
pub fn hem_export_may_be_armed(
    state: &TimedExportState,
    hem_slots: &[ScheduleSlot],
    minute_of_day: u16,
) -> bool {
    match state {
        TimedExportState::Off | TimedExportState::Configured => false,
        TimedExportState::Error { .. } => is_in_export_window(hem_slots, minute_of_day),
        _ => true,
    }
}

/// The other controller's export HEM must not write over (issue #501): an
/// inverter set up to export in a physical slot that is running or opens
/// within [`crate::inverter::export_clash::OTHER_EXPORT_LEAD_MINUTES`].
/// `hem_owns_export` is the caller's answer to whether HEM's own export may
/// be what armed it ([`hem_export_may_be_armed`], which already covers every
/// state that owns the discharge controls); when it could, there is no other
/// controller. [`timed_export_claims_discharge`] is not a substitute: it stays
/// true while HEM's own schedule stands back from another controller's set-up,
/// which is exactly the case this predicate exists for. The one definition
/// shared by HEM's Eco repairs ([`stands_back_for_other_export`]) and Cosy's
/// slot-end exit, so the two cannot disagree.
pub(crate) fn other_controller_export(
    snapshot: &InverterSnapshot,
    minute_of_day: u16,
    hem_owns_export: bool,
) -> Option<ScheduleSlot> {
    if hem_owns_export {
        return None;
    }
    crate::inverter::export_clash::export_set_up_imminent(snapshot, minute_of_day)
}

/// The other controller's slot HEM's enabled schedule stands back from
/// (issue #501): before HEM's own window, with HEM's own export not armed
/// ([`hem_export_may_be_armed`]), the inverter reads set up for an export
/// that is running or about to start. No Eco repair or error retry is
/// written over it; HEM still arms when its window opens.
pub fn stands_back_for_other_export(
    config: &TimedExportConfig,
    state: &TimedExportState,
    snapshot: &InverterSnapshot,
    minute_of_day: u16,
) -> Option<ScheduleSlot> {
    let schedule_live =
        config.schedule_enabled && config.slots.iter().any(ScheduleSlot::is_configured);
    if !schedule_live || is_in_export_window(&config.slots, minute_of_day) {
        return None;
    }
    other_controller_export(
        snapshot,
        minute_of_day,
        hem_export_may_be_armed(state, &config.slots, minute_of_day),
    )
}

/// Whether this read meets an outside-window repair condition of
/// [`check_timed_export`], judged from the machine state before the decision:
/// a stopped schedule parked in `Off` reading non-Eco with no physical slot
/// (and no stop of HEM's own pending), or an enabled schedule in `Off` or
/// `Configured` reading non-Eco outside every window and not standing back
/// from another controller's imminent export. The one source for both
/// the decision's repair branches and the poll loop's two-read memory, so a
/// legitimate export (another controller's slot, an in-window export) never
/// counts as the first of two reads (issue #501).
pub fn outside_window_repair_candidate(
    config: &TimedExportConfig,
    state: &TimedExportState,
    snapshot: &InverterSnapshot,
    minute_of_day: u16,
) -> bool {
    let eco_confirmed = snapshot.battery_power_mode == 1 && !snapshot.enable_discharge;
    if eco_confirmed {
        return false;
    }
    let has_enabled_slots = config.slots.iter().any(ScheduleSlot::is_configured);
    if !config.schedule_enabled || !has_enabled_slots {
        let physical_slot_configured = snapshot
            .discharge_slots
            .iter()
            .any(ScheduleSlot::is_configured);
        matches!(state, TimedExportState::Off) && !config.stop_pending && !physical_slot_configured
    } else {
        matches!(state, TimedExportState::Off | TimedExportState::Configured)
            && !config.exports_at(minute_of_day)
            && stands_back_for_other_export(config, state, snapshot, minute_of_day).is_none()
    }
}

/// The parts of a read the two-read confirmation compares: the register
/// shape, and the inverter clock to tell a fresh frame from a repeated one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairReadMark {
    battery_power_mode: u8,
    enable_discharge: bool,
    slot_set: bool,
    inverter_time: String,
}

impl RepairReadMark {
    fn of(snapshot: &InverterSnapshot) -> Self {
        Self {
            battery_power_mode: snapshot.battery_power_mode,
            enable_discharge: snapshot.enable_discharge,
            slot_set: snapshot
                .discharge_slots
                .iter()
                .any(ScheduleSlot::is_configured),
            inverter_time: snapshot.inverter_time.clone(),
        }
    }

    /// The same shape, read from a different frame. A dongle repeating a
    /// frozen frame repeats the inverter's clock too; with no clock decoded
    /// there is nothing to tell them apart by, so the shape alone counts.
    fn confirms(&self, later: &Self) -> bool {
        let same_shape = self.battery_power_mode == later.battery_power_mode
            && self.enable_discharge == later.enable_discharge
            && self.slot_set == later.slot_set;
        let fresh = self.inverter_time.is_empty() || self.inverter_time != later.inverter_time;
        same_shape && fresh
    }
}

/// Two-read confirmation for a repair (issue #501): the poll loop keeps one
/// per repair. Only reads that met the repair's own condition are
/// remembered, and only for the next poll.
#[derive(Debug, Default)]
pub struct RepairReads {
    last: Option<RepairReadMark>,
}

impl RepairReads {
    /// Call once at the start of every poll, before reading. Returns the
    /// previous poll's candidate read and forgets it, so a poll whose read
    /// fails or is never judged breaks the run.
    pub fn begin_poll(&mut self) -> Option<RepairReadMark> {
        self.last.take()
    }

    /// Judge this poll's read: remember it when it is a `candidate`, and
    /// return whether it confirms `previous` (both candidates, same shape,
    /// different frames).
    pub fn judge(
        &mut self,
        previous: Option<RepairReadMark>,
        candidate: bool,
        snapshot: &InverterSnapshot,
    ) -> bool {
        self.last = candidate.then(|| RepairReadMark::of(snapshot));
        match (&previous, &self.last) {
            (Some(previous), Some(current)) => previous.confirms(current),
            _ => false,
        }
    }

    /// Forget the remembered read after a repair, so the next one needs two
    /// fresh reads again.
    pub fn forget(&mut self) {
        self.last = None;
    }
}

/// Feed one poll's read to the re-arm detector (issue #289). A read showing
/// another controller's export set-up about to run proves nothing either way,
/// like one taken while HEM's own boundary writes are in flight: it is
/// neither firmware re-arming HR59 nor HEM's exit landing (issue #501).
pub(crate) fn observe_rearm(
    detector: &mut TimedExportRearmDetector,
    outside_window: bool,
    snapshot: &InverterSnapshot,
    minute_of_day: u16,
    hem_boundary_write_pending: bool,
) -> bool {
    let other_set_up =
        crate::inverter::export_clash::export_set_up_imminent(snapshot, minute_of_day).is_some();
    detector.observe(
        outside_window,
        snapshot.enable_discharge,
        hem_boundary_write_pending || other_set_up,
    )
}

/// What a read showed of the registers behind the outside-window repairs, for
/// their log lines (issue #501: knowing which shape triggered a repair).
pub(crate) fn readback_detail(snapshot: &InverterSnapshot) -> String {
    let slot_set = snapshot
        .discharge_slots
        .iter()
        .any(ScheduleSlot::is_configured);
    format!(
        "read HR27={}, discharge enable={}, discharge slot set={}",
        snapshot.battery_power_mode,
        u8::from(snapshot.enable_discharge),
        if slot_set { "yes" } else { "no" }
    )
}

fn is_in_export_window(slots: &[ScheduleSlot], minute_of_day: u16) -> bool {
    slots.iter().any(|slot| {
        if !slot.enabled {
            return false;
        }
        let start = u16::from(slot.start_hour) * 60 + u16::from(slot.start_minute);
        let end = u16::from(slot.end_hour) * 60 + u16::from(slot.end_minute);
        if start == end {
            // Zero-length slot: disabled
            return false;
        }
        if start < end {
            // Normal slot: start <= minute < end
            (start..end).contains(&minute_of_day)
        } else {
            // Overnight slot: crosses midnight
            minute_of_day >= start || minute_of_day < end
        }
    })
}

/// Whether HR318 is actively blocking battery discharge at the given minute.
///
/// HR318=2 (pause discharging) or 3 (pause charge + discharge) arms a
/// discharge pause; HR319/320 (`battery_pause_slot`) hold the *inverse*
/// window — the pause window. Discharge is blocked while the current time
/// is inside that pause window, and permitted inside the visible Timed
/// Discharge window (the complement).
///
/// An unconfigured pause slot (disabled or zero-length) blocks nothing:
/// the full day is the allowed demand window. HR318=1 (pause charging
/// only) never blocks discharge.
///
/// Exception — legacy AC-coupled AC3 (0x3001): its Gen1 firmware ignores
/// or rejects the HR319/320 window registers, so an armed mode 2/3 pause
/// blocks discharge for as long as the mode is set, with no usable window.
/// The authenticated pause API relies on exactly this mode-only contract.
pub fn hr318_blocks_discharge(snapshot: &InverterSnapshot, minute_of_day: u16) -> bool {
    match snapshot.battery_pause_mode {
        2 | 3 => {
            if hr318_window_ignored(snapshot) {
                // Gen1 and the AC-coupled AC3/Mk2 take HR 318 but not the
                // HR 319/320 window, so an armed mode blocks all day.
                return true;
            }
            let slot = &snapshot.battery_pause_slot;
            if !slot.enabled {
                return false;
            }
            let start = u16::from(slot.start_hour) * 60 + u16::from(slot.start_minute);
            let end = u16::from(slot.end_hour) * 60 + u16::from(slot.end_minute);
            // 23:59 is the latest end the registers hold, so HEM's all-day
            // 00:00-23:59 window runs to midnight (code review, 11 Dec, #7).
            // A user's own window keeps its end (2nd round, #6).
            let end = if (start, end) == (0, 23 * 60 + 59) {
                24 * 60
            } else {
                end
            };
            if start == end {
                // Zero-length pause window: nothing is paused
                return false;
            }
            if start < end {
                (start..end).contains(&minute_of_day)
            } else {
                // Overnight pause window (e.g. pause 19:00–16:00 for a
                // visible demand window of 16:00–19:00)
                minute_of_day >= start || minute_of_day < end
            }
        }
        _ => false,
    }
}

/// Whether this inverter ignores the HR 319/320 pause window, so an armed
/// HR 318 mode blocks all day. An unknown firmware string parses as 0; on a
/// model with no window an armed mode still blocks all day, as it did before
/// the ARM floor (review, 10 Dec, #8). The stamp's `battery_pause_mode_only`
/// uses the same rule so the page agrees (3rd round, #4).
fn hr318_window_ignored(snapshot: &InverterSnapshot) -> bool {
    let arm_fw = snapshot.firmware_version.parse::<u16>().unwrap_or(0);
    let windowless_unknown_fw = arm_fw == 0
        && matches!(
            snapshot.device_type,
            DeviceType::ACCoupled | DeviceType::ACCoupledMk2 | DeviceType::Gen1Hybrid
        );
    windowless_unknown_fw
        || snapshot.device_type.pause_register_support(arm_fw)
            == crate::inverter::model::PauseRegisterSupport::ModeOnly
}

/// Stamp the snapshot fields the UI uses to tell HEM's shared native pause
/// apart from the user's Timed Discharge and the reserve fallback (issue #529).
pub(crate) fn stamp_native_pause_fields(
    snapshot: &mut InverterSnapshot,
    hold: Option<&NativePauseHold>,
    load_active: bool,
    temperature_active: bool,
    dispatch_active: bool,
    manual_pause: bool,
) {
    use crate::inverter::native_pause::{OWNER_CHARGE, OWNER_DISCHARGE};

    snapshot.battery_pause_mode_only = hr318_window_ignored(snapshot);

    let mut owners = Vec::new();
    if let Some(hold) = hold {
        if hold.owners & OWNER_CHARGE != 0 {
            owners.push("charge_cap".to_string());
        }
        if hold.owners & OWNER_DISCHARGE != 0 {
            if load_active {
                owners.push("load_limiter".to_string());
            }
            if temperature_active {
                owners.push("temperature_limiter".to_string());
            }
            if dispatch_active {
                owners.push("dispatch_hold".to_string());
            }
            if manual_pause {
                owners.push("manual_pause".to_string());
            }
            if !load_active && !temperature_active && !dispatch_active && !manual_pause {
                owners.push("native_pause".to_string());
            }
        }
    }
    snapshot.manual_pause_requested = manual_pause;
    let native_discharge = hold.is_some_and(|hold| hold.owners & OWNER_DISCHARGE != 0);
    // Only a record that pauses discharge (held, or being put back) can make
    // an armed mode 2/3 HEM's. The cap's charge-only record never does, or
    // the user's Timed Discharge it waits behind reads as HEM's (code
    // review, 11 Dec, #2).
    let discharge_record =
        hold.filter(|hold| hold.applied_mode & crate::inverter::native_pause::PAUSE_DISCHARGE != 0);
    // An owner pausing through the reserve (a model without HR 318, the
    // temperature limiter, or the dispatch hold off the AIO) leaves registers
    // that decode as Eco, so name it here or the pause is invisible (code
    // review #7). The native owners come first: they are the ones holding.
    // Only registers that hold the battery count: a native-path limiter still
    // waiting for its capture is active with nothing on the inverter (review
    // 10 Dec, 3rd round, #6).
    let reserve_held =
        snapshot.battery_mode == BatteryMode::EcoPaused || fallback_pause_applied(snapshot, true);
    let reserve_owner = if native_discharge || !reserve_held {
        None
    } else if temperature_active {
        Some("temperature_limiter")
    } else if load_active {
        Some("load_limiter")
    } else if dispatch_active {
        Some("dispatch_hold")
    } else {
        None
    };
    snapshot.discharge_pause_source = if let Some(owner) =
        owners.iter().find(|owner| owner.as_str() != "charge_cap")
    {
        Some(owner.clone())
    } else if let Some(owner) = reserve_owner {
        Some(owner.to_string())
    } else if snapshot.battery_mode == BatteryMode::EcoPaused {
        // The charge cap is never a discharge pause source: with only its
        // owner on the record the registers say what holds discharge, so
        // a user's Timed Discharge over the cap's waiting pause is theirs
        // (#529 phase 4).
        Some("reserve".to_string())
    } else {
        match snapshot.battery_pause_mode_raw {
            Some(1) => Some("charge_pause".to_string()),
            // With no window to tell them apart, only HEM's own record
            // makes an armed mode HEM's (review, 10 Dec, #10).
            Some(2) | Some(3) if snapshot.battery_pause_mode_only && discharge_record.is_some() => {
                Some("native_pause".to_string())
            }
            // Only HEM's own record makes the all-day window HEM's (a
            // pause being put back). Another controller arming the same
            // window is the user's side, not HEM's (#529 review).
            Some(2) | Some(3)
                if discharge_record.is_some_and(|hold| {
                    snapshot.battery_pause_slot_start_raw == Some(hold.applied_start)
                        && snapshot.battery_pause_slot_end_raw == Some(hold.applied_end)
                }) =>
            {
                Some("native_pause".to_string())
            }
            Some(2) | Some(3) => Some("timed_discharge".to_string()),
            _ => None,
        }
    };
    snapshot.native_pause_owners = owners;
}

/// Parse the inverter wall-clock (`InverterSnapshot::inverter_time`, decoded
/// from HR 35-40 as `"YYYY-MM-DD HH:MM:SS"`) into a minute-of-day value.
///
/// Export windows must be evaluated on the **inverter's** clock, not the
/// host's: HEM may run in a Docker container with a UTC timezone, the UI
/// may be opened from another timezone, and the inverter's own clock can
/// drift. Returns `None` when the registers are absent or malformed; the
/// caller then falls back to host time with a diagnostic.
pub fn inverter_minute_of_day(snapshot: &InverterSnapshot) -> Option<u16> {
    let time_part = snapshot.inverter_time.split(' ').nth(1)?;
    let mut parts = time_part.split(':');
    let hour: u16 = parts.next()?.parse().ok()?;
    let minute: u16 = parts.next()?.parse().ok()?;
    if hour < 24 && minute < 60 {
        Some(hour * 60 + minute)
    } else {
        None
    }
}

/// Clock skew, in whole minutes, from which the inverter clock is reported as
/// wrong. The inverter resets its Today counters at midnight by its own clock,
/// so a clock left on GMT in summer resets them an hour late.
pub const INVERTER_CLOCK_SKEW_WARN_MINUTES: i64 = 5;

/// Signed difference in whole minutes between the inverter clock and the host
/// clock (positive = inverter ahead), truncated toward zero.
///
/// `inverter_time` is the `YYYY-MM-DD HH:MM:SS` string the decoder emits from
/// HR 35-40; `None` when it is empty or not a valid date-time.
pub fn inverter_clock_skew_minutes(
    inverter_time: &str,
    host_now: chrono::NaiveDateTime,
) -> Option<i64> {
    let inverter_now =
        chrono::NaiveDateTime::parse_from_str(inverter_time, "%Y-%m-%d %H:%M:%S").ok()?;
    Some(inverter_now.signed_duration_since(host_now).num_minutes())
}

/// Whether to log the clock-skew warning now: the skew is known, at or past
/// the threshold, and it has not been logged yet on this connection.
pub fn clock_skew_warning_due(skew_minutes: Option<i64>, already_logged: bool) -> bool {
    !already_logged
        && skew_minutes.is_some_and(|skew| skew.abs() >= INVERTER_CLOCK_SKEW_WARN_MINUTES)
}

/// Choose the scheduling minute shared by all time-driven automations.
///
/// The inverter wall clock is authoritative because it is the clock that
/// applies the written schedules. The host minute is used only when the
/// inverter clock registers are absent or malformed.
pub fn authoritative_minute_of_day(snapshot: &InverterSnapshot, host_minute: u16) -> u16 {
    inverter_minute_of_day(snapshot).unwrap_or(host_minute)
}

/// A read that would be repaired but isn't confirmed yet: no writes, the
/// state unchanged, and the registers logged (issue #501).
fn first_sighting(state: &TimedExportState, snapshot: &InverterSnapshot) -> TimedExportDecision {
    TimedExportDecision {
        new_state: state.clone(),
        writes: Vec::new(),
        log_message: Some(format!(
            "not in Eco outside a window ({}); repairing if the next read agrees",
            readback_detail(snapshot)
        )),
        is_exit_transition: false,
    }
}

/// Check the Timed Export state machine and return any required writes.
///
/// This is a pure **reconciler** that consumes:
/// - `snapshot`: current inverter snapshot (for HR27/HR59 readback — the
///   enable flag is already model-routed by the decoder — and HR318 pause
///   state)
/// - `config`: desired schedule configuration
/// - `state`: mutable state machine state
/// - `minute_of_day`: current **inverter-local** time (minutes since midnight)
/// - `device_type`: locked device identity (selects model-correct slot and
///   discharge-enable registers)
/// - `last_write_outcome`: whether the previous poll's writes succeeded,
///   failed, or were never issued
/// - `reads`: what the poll loop knows about the reads around this one
///   ([`RepairReadContext`])
///
/// Returns a decision with optional fail-fast writes to issue.
pub fn check_timed_export(
    snapshot: &InverterSnapshot,
    config: &TimedExportConfig,
    state: &mut TimedExportState,
    minute_of_day: u16,
    device_type: DeviceType,
    last_write_outcome: TimedExportWriteOutcome,
    reads: RepairReadContext,
) -> TimedExportDecision {
    let RepairReadContext {
        rearm_observation_in_progress,
        repair_confirmed,
    } = reads;
    let in_window = config.exports_at(minute_of_day);
    // An enabled slot with a zero-length (00:00–00:00) window is not a
    // safety boundary. Treat it as unconfigured so the reconciler never arms
    // maximum-power export without a real physical window.
    let has_enabled_slots = config.slots.iter().any(ScheduleSlot::is_configured);
    let hr318_blocking = hr318_blocks_discharge(snapshot, minute_of_day);

    // Model-routed readback: the decoder derives `enable_discharge` from
    // HR59 (single-phase) or HR1122 (three-phase) as appropriate.
    let current_hr27 = snapshot.battery_power_mode;
    let current_enable = snapshot.enable_discharge;
    let export_confirmed = current_hr27 == 0 && current_enable;
    let eco_confirmed = current_hr27 == 1 && !current_enable;
    let physical_slot_configured = snapshot
        .discharge_slots
        .iter()
        .any(ScheduleSlot::is_configured);

    // Outside-window repairs need two non-Eco reads in a row (issue #501),
    // and never run while the re-arm detector is holding writes to watch.
    let repair_confirmed = repair_confirmed && !rearm_observation_in_progress;
    // Another controller's export set-up about to run is left alone before
    // HEM's own window (issue #501, 27 Nov). Judged from the state before
    // this decision, as the repair candidate is.
    let standing_back =
        stands_back_for_other_export(config, state, snapshot, minute_of_day).is_some();
    // A repair that does go ahead over an export set up a little further
    // ahead says how far, so a controller preparing earlier than the lead
    // shows in the log.
    let near_miss = crate::inverter::export_clash::near_miss_note(snapshot, minute_of_day)
        .map(|note| format!("; {note}"))
        .unwrap_or_default();

    let quiet = |st: &TimedExportState| TimedExportDecision {
        new_state: st.clone(),
        writes: Vec::new(),
        log_message: None,
        is_exit_transition: false,
    };

    // A stopped schedule is a hard off-switch from EVERY state. The API
    // disable has already disarmed the inverter; if those writes failed,
    // the `Off` repair below re-issues them idempotently.
    if !config.schedule_enabled || !has_enabled_slots {
        // CODE_REVIEW.md finding 2: a Stop whose disarm writes failed arms
        // the machine into `Exiting` (the API failure path). HEM itself owns
        // that pending exit, so it must stay repairable even while the
        // physical slots are still populated — they are residue of our own
        // incomplete stop, not evidence of an external owner. The shared
        // Exiting retry budget bounds the re-issues; a confirmed Eco
        // baseline settles into Off. Re-entry is impossible here: the
        // schedule is off, so the retained slots are desired-state data
        // only.
        if matches!(state, TimedExportState::Exiting { .. }) {
            if eco_confirmed {
                *state = TimedExportState::Off;
                return TimedExportDecision {
                    new_state: state.clone(),
                    writes: Vec::new(),
                    log_message: Some("Timed Export exited, Eco restored".to_string()),
                    is_exit_transition: false,
                };
            }
            // A fresh Exiting{0,0} armed by the failed stop has no
            // machine-issued batch in flight (NoneIssued) — re-issue the exit
            // writes immediately instead of spending the confirm grace on a
            // batch that already failed at the API. One-shot: after the
            // machine's own batch, last_write_outcome becomes Succeeded/
            // Failed and the shared ladder (with its grace) takes over.
            if matches!(
                state,
                TimedExportState::Exiting {
                    polls_waiting: 0,
                    retries: 0
                }
            ) && last_write_outcome == TimedExportWriteOutcome::NoneIssued
            {
                return exiting_decision(
                    state,
                    "Timed Export: repairing the stop that failed to disarm",
                    build_timed_export_exit_writes(device_type, config),
                );
            }
            return exiting_retry_decision(state, device_type, config, last_write_outcome);
        }
        // Durable stop/exit-pending marker (set before the disable was
        // persisted, restored across restarts — CODE_REVIEW.md BLOCKER):
        // the armed registers and populated slots are residue of HEM's own
        // incomplete stop, not an external owner's schedule, so keep
        // repairing until the Eco baseline is confirmed. Without the marker
        // this stays suppressed below — a completed stop must never fight
        // Agile/Cosy/manual Timed Discharge that armed the same shape
        // afterwards.
        if config.stop_pending && !eco_confirmed && !rearm_observation_in_progress {
            if !matches!(state, TimedExportState::Exiting { .. }) {
                *state = TimedExportState::Exiting {
                    polls_waiting: 0,
                    retries: 0,
                };
            }
            // Same one-shot as the failed-stop path above: a just-armed or
            // restart-restored `Exiting{0,0}` has no machine-issued batch in
            // flight — re-issue the exit writes immediately rather than
            // spending the confirm grace on a batch that never happened.
            if matches!(
                state,
                TimedExportState::Exiting {
                    polls_waiting: 0,
                    retries: 0
                }
            ) && last_write_outcome == TimedExportWriteOutcome::NoneIssued
            {
                return exiting_decision(
                    state,
                    "Timed Export: repairing the stop/exit left pending (stop-pending marker)",
                    build_timed_export_exit_writes(device_type, config),
                );
            }
            return exiting_retry_decision(state, device_type, config, last_write_outcome);
        }
        // Agile/Cosy and manual Timed Discharge use the same physical
        // HR27/enable-discharge shape as Timed Export. When the managed
        // schedule is off or has no configured slots, a populated physical
        // slot is evidence that another controller owns those registers — including Agile
        // arming export after a Stop that retained the desired slots
        // (code-review blocking finding: the repair used to fire for that
        // shape and oscillate export↔Eco with Agile every other poll).
        // Do not clobber it with an Eco repair; HEM's own post-Stop state
        // is already disarmed by the awaited transactional stop path. A
        // genuinely stale raw export state has no slot and still follows
        // the repair path below.
        if physical_slot_configured {
            *state = TimedExportState::Off;
            return quiet(state);
        }
        if matches!(state, TimedExportState::Off) {
            // Registers still export-armed (restart after a crash mid-export,
            // or a failed disable)? Repair to the Eco baseline unless the
            // re-arm detector is deliberately holding writes to observe
            // firmware behaviour.
            if !eco_confirmed && repair_confirmed {
                *state = TimedExportState::Exiting {
                    polls_waiting: 0,
                    retries: 0,
                };
                return TimedExportDecision {
                    new_state: state.clone(),
                    writes: build_timed_export_exit_writes(device_type, config),
                    log_message: Some(format!(
                        "Timed Export: repairing export-armed registers outside a window ({})",
                        readback_detail(snapshot)
                    )),
                    is_exit_transition: true,
                };
            }
            if !eco_confirmed && !rearm_observation_in_progress {
                return first_sighting(state, snapshot);
            }
            return quiet(state);
        }
        *state = TimedExportState::Off;
        return TimedExportDecision {
            new_state: state.clone(),
            writes: Vec::new(),
            log_message: Some("Timed Export schedule disabled".to_string()),
            is_exit_transition: false,
        };
    }

    // Every other state runs with the schedule enabled.
    let decision = match state {
        TimedExportState::Off => {
            // Schedule just enabled (or process startup with a persisted
            // schedule). Reconcile straight from readback + time.
            if in_window && !hr318_blocking {
                entering_decision(
                    state,
                    "Timed Export entering",
                    build_timed_export_entry_writes(device_type, config),
                )
            } else if in_window && hr318_blocking {
                *state = TimedExportState::BlockedByPause;
                TimedExportDecision {
                    new_state: state.clone(),
                    writes: Vec::new(),
                    log_message: Some("Timed Export blocked by Pause Discharge".to_string()),
                    is_exit_transition: false,
                }
            } else if standing_back {
                *state = TimedExportState::Configured;
                quiet(state)
            } else if !eco_confirmed && repair_confirmed {
                // Startup outside a window with registers left over from an
                // export (previous process stopped mid-window): repair. A
                // first such read settles in `Configured`, which repairs if
                // the next read agrees.
                *state = TimedExportState::Exiting {
                    polls_waiting: 0,
                    retries: 0,
                };
                TimedExportDecision {
                    new_state: state.clone(),
                    writes: build_timed_export_exit_writes(device_type, config),
                    log_message: Some(format!(
                        "Timed Export: startup repair — export-armed outside window ({}){near_miss}",
                        readback_detail(snapshot)
                    )),
                    is_exit_transition: true,
                }
            } else if !eco_confirmed && !rearm_observation_in_progress {
                *state = TimedExportState::Configured;
                first_sighting(state, snapshot)
            } else {
                *state = TimedExportState::Configured;
                TimedExportDecision {
                    new_state: state.clone(),
                    writes: Vec::new(),
                    log_message: Some("Timed Export configured for future window".to_string()),
                    is_exit_transition: false,
                }
            }
        }

        TimedExportState::Configured => {
            if in_window {
                if hr318_blocking {
                    *state = TimedExportState::BlockedByPause;
                    TimedExportDecision {
                        new_state: state.clone(),
                        writes: Vec::new(),
                        log_message: Some(
                            "Timed Export window entered but blocked by pause".to_string(),
                        ),
                        is_exit_transition: false,
                    }
                } else {
                    entering_decision(
                        state,
                        "Timed Export entering",
                        build_timed_export_entry_writes(device_type, config),
                    )
                }
            } else if standing_back {
                quiet(state)
            } else if !eco_confirmed && repair_confirmed {
                // Outside a window but registers say maximum-power export is
                // still armed — another controller, a failed exit, or firmware
                // re-arm. Repair idempotently (bounded by the Exiting retry
                // budget, which surfaces Error when exhausted).
                *state = TimedExportState::Exiting {
                    polls_waiting: 0,
                    retries: 0,
                };
                TimedExportDecision {
                    new_state: state.clone(),
                    writes: build_timed_export_exit_writes(device_type, config),
                    log_message: Some(format!(
                        "Timed Export: repair — export-armed outside window ({}){near_miss}",
                        readback_detail(snapshot)
                    )),
                    is_exit_transition: true,
                }
            } else if !eco_confirmed && !rearm_observation_in_progress {
                first_sighting(state, snapshot)
            } else {
                // Eco baseline holds; nothing to do.
                quiet(state)
            }
        }

        TimedExportState::Entering { .. } => {
            if export_confirmed {
                *state = TimedExportState::Active;
                TimedExportDecision {
                    new_state: state.clone(),
                    writes: Vec::new(),
                    log_message: Some("Timed Export active (entry confirmed)".to_string()),
                    is_exit_transition: false,
                }
            } else if !in_window {
                exiting_decision(
                    state,
                    "Timed Export exiting (window ended during entry)",
                    build_timed_export_exit_writes(device_type, config),
                )
            } else if hr318_blocking {
                *state = TimedExportState::BlockedByPause;
                TimedExportDecision {
                    new_state: state.clone(),
                    writes: Vec::new(),
                    log_message: Some("Timed Export blocked by pause during entry".to_string()),
                    is_exit_transition: false,
                }
            } else {
                // Still unconfirmed. Retry with a bounded budget: a failed
                // write batch retries immediately on the next poll; a
                // successful-but-unconfirmed batch is re-issued after the
                // confirmation grace period (readback may lag).
                let TimedExportState::Entering {
                    polls_waiting,
                    retries,
                } = state
                else {
                    unreachable!("matched Entering above");
                };
                let mut polls_waiting = *polls_waiting;
                let mut retries = *retries;
                let failed = last_write_outcome == TimedExportWriteOutcome::Failed;
                if failed {
                    retries += 1;
                } else {
                    let _ = bump(&mut polls_waiting, &mut retries);
                }
                if retries > TIMED_EXPORT_MAX_WRITE_RETRIES {
                    error_decision(state, "entry writes failed after retries")
                } else if failed || polls_waiting == 0 {
                    *state = TimedExportState::Entering {
                        polls_waiting,
                        retries,
                    };
                    TimedExportDecision {
                        new_state: state.clone(),
                        writes: build_timed_export_entry_writes(device_type, config),
                        log_message: Some(format!(
                            "Timed Export entry retry {retries} of {TIMED_EXPORT_MAX_WRITE_RETRIES}"
                        )),
                        is_exit_transition: false,
                    }
                } else {
                    *state = TimedExportState::Entering {
                        polls_waiting,
                        retries,
                    };
                    quiet(state)
                }
            }
        }

        TimedExportState::Active => {
            if !in_window {
                exiting_decision(
                    state,
                    "Timed Export exiting",
                    build_timed_export_exit_writes(device_type, config),
                )
            } else if hr318_blocking {
                *state = TimedExportState::BlockedByPause;
                TimedExportDecision {
                    new_state: state.clone(),
                    writes: Vec::new(),
                    log_message: Some("Timed Export blocked by pause".to_string()),
                    is_exit_transition: false,
                }
            } else if !export_confirmed {
                // Inside the window but the registers no longer show export
                // (another controller or automation changed them). Re-issue
                // the entry writes — the reconciler never assumes ownership
                // persists without readback evidence.
                entering_decision(
                    state,
                    "Timed Export re-entering (registers changed externally)",
                    build_timed_export_entry_writes(device_type, config),
                )
            } else {
                quiet(state)
            }
        }

        TimedExportState::Exiting { .. } => {
            if eco_confirmed {
                if config.schedule_enabled && has_enabled_slots {
                    *state = TimedExportState::Configured;
                } else {
                    *state = TimedExportState::Off;
                }
                TimedExportDecision {
                    new_state: state.clone(),
                    writes: Vec::new(),
                    log_message: Some("Timed Export exited, Eco restored".to_string()),
                    is_exit_transition: false,
                }
            } else if in_window {
                entering_decision(
                    state,
                    "Timed Export re-entering window",
                    build_timed_export_entry_writes(device_type, config),
                )
            } else {
                exiting_retry_decision(state, device_type, config, last_write_outcome)
            }
        }

        TimedExportState::BlockedByPause => {
            if !hr318_blocking {
                if in_window {
                    entering_decision(
                        state,
                        "Timed Export unblocked, entering export",
                        build_timed_export_entry_writes(device_type, config),
                    )
                } else if eco_confirmed {
                    *state = TimedExportState::Configured;
                    TimedExportDecision {
                        new_state: state.clone(),
                        writes: Vec::new(),
                        log_message: Some("Timed Export unblocked, awaiting window".to_string()),
                        is_exit_transition: false,
                    }
                } else {
                    // Pause and window have both ended but the registers were
                    // never returned to Eco (the machine skipped exit writes
                    // while blocked). Issue them now.
                    exiting_decision(
                        state,
                        "Timed Export unblocked after window end, restoring Eco",
                        build_timed_export_exit_writes(device_type, config),
                    )
                }
            } else if !in_window {
                exiting_decision(
                    state,
                    "Timed Export exiting while blocked",
                    build_timed_export_exit_writes(device_type, config),
                )
            } else {
                quiet(state)
            }
        }

        TimedExportState::Error {
            recoverable: true, ..
        } if !in_window && eco_confirmed => {
            // The cause cleared by itself (the firmware stopped re-arming, the
            // readback caught up): the exit the ladder gave up on is in fact
            // done, so go back to waiting for the next window instead of
            // leaving every future export dead.
            *state = TimedExportState::Configured;
            TimedExportDecision {
                new_state: state.clone(),
                writes: Vec::new(),
                log_message: Some("Timed Export recovered, Eco confirmed".to_string()),
                is_exit_transition: false,
            }
        }

        TimedExportState::Error {
            recoverable: true, ..
        } if in_window && export_confirmed && !hr318_blocking => {
            // The entry the ladder gave up on did land (the readback was
            // slow): the export is running, so adopt it rather than waiting
            // out the cooldown and writing the entry registers again.
            *state = TimedExportState::Active;
            TimedExportDecision {
                new_state: state.clone(),
                writes: Vec::new(),
                log_message: Some("Timed Export recovered, export confirmed".to_string()),
                is_exit_transition: false,
            }
        }

        TimedExportState::Error {
            reason,
            recoverable: true,
            polls,
        } => {
            // The ladder gave up, but the cause may be outside HEM (firmware
            // re-arming, a slow readback). Rather than staying dead until the
            // user re-saves, wait out a cooldown and run the failed transition
            // again — one ladder per cooldown keeps the write rate low.
            let reason = reason.clone();
            let polls = polls.saturating_add(1);
            if polls < TIMED_EXPORT_ERROR_RETRY_POLLS || rearm_observation_in_progress {
                *state = TimedExportState::Error {
                    reason,
                    recoverable: true,
                    polls,
                };
                quiet(state)
            } else if in_window && hr318_blocking {
                *state = TimedExportState::BlockedByPause;
                TimedExportDecision {
                    new_state: state.clone(),
                    writes: Vec::new(),
                    log_message: Some("Timed Export blocked by Pause Discharge".to_string()),
                    is_exit_transition: false,
                }
            } else if in_window {
                entering_decision(
                    state,
                    "Timed Export: retrying entry after an earlier error",
                    build_timed_export_entry_writes(device_type, config),
                )
            } else if standing_back {
                // Another controller's export is about to run (#501): the
                // exit retry would write Eco over it. Retry once it's gone.
                *state = TimedExportState::Error {
                    reason,
                    recoverable: true,
                    polls,
                };
                quiet(state)
            } else {
                exiting_decision(
                    state,
                    "Timed Export: retrying exit after an earlier error",
                    build_timed_export_exit_writes(device_type, config),
                )
            }
        }

        TimedExportState::Error { .. } => {
            // An Error that leaves the physical schedule in doubt requires
            // intervention to clear: a schedule change (enable/disable or
            // slot edit) resets the machine via the API.
            quiet(state)
        }
    };

    decision
}

/// Shared retry ladder for a pending `Exiting` transition: bumps the
/// confirm-grace / retry bookkeeping from the previous poll's write outcome
/// and re-issues the exit writes when due. Used both by the enabled-schedule
/// `Exiting` arm and by the disabled-schedule repair path a failed Stop arms
/// (CODE_REVIEW.md finding 2), so both are bounded by the same budget.
fn exiting_retry_decision(
    state: &mut TimedExportState,
    device_type: DeviceType,
    config: &TimedExportConfig,
    last_write_outcome: TimedExportWriteOutcome,
) -> TimedExportDecision {
    let TimedExportState::Exiting {
        polls_waiting,
        retries,
    } = state
    else {
        unreachable!("exiting_retry_decision requires an Exiting state");
    };
    let mut polls_waiting = *polls_waiting;
    let mut retries = *retries;
    let failed = last_write_outcome == TimedExportWriteOutcome::Failed;
    if failed {
        retries += 1;
    } else {
        let _ = bump(&mut polls_waiting, &mut retries);
    }
    if retries > TIMED_EXPORT_MAX_WRITE_RETRIES {
        error_decision(state, "exit writes failed after retries")
    } else if failed || polls_waiting == 0 {
        *state = TimedExportState::Exiting {
            polls_waiting,
            retries,
        };
        TimedExportDecision {
            new_state: state.clone(),
            writes: build_timed_export_exit_writes(device_type, config),
            log_message: Some(format!(
                "Timed Export exit retry {retries} of {TIMED_EXPORT_MAX_WRITE_RETRIES}"
            )),
            is_exit_transition: true,
        }
    } else {
        *state = TimedExportState::Exiting {
            polls_waiting,
            retries,
        };
        TimedExportDecision {
            new_state: state.clone(),
            writes: Vec::new(),
            log_message: None,
            is_exit_transition: false,
        }
    }
}

fn entering_decision(
    state: &mut TimedExportState,
    message: &str,
    writes: Vec<RegisterWrite>,
) -> TimedExportDecision {
    *state = TimedExportState::Entering {
        polls_waiting: 0,
        retries: 0,
    };
    TimedExportDecision {
        new_state: state.clone(),
        writes,
        log_message: Some(message.to_string()),
        is_exit_transition: false,
    }
}

fn exiting_decision(
    state: &mut TimedExportState,
    message: &str,
    writes: Vec<RegisterWrite>,
) -> TimedExportDecision {
    *state = TimedExportState::Exiting {
        polls_waiting: 0,
        retries: 0,
    };
    TimedExportDecision {
        new_state: state.clone(),
        writes,
        log_message: Some(message.to_string()),
        is_exit_transition: true,
    }
}

fn error_decision(state: &mut TimedExportState, reason: &str) -> TimedExportDecision {
    tracing::error!("Timed Export: {reason}");
    *state = TimedExportState::Error {
        reason: reason.to_string(),
        recoverable: true,
        polls: 0,
    };
    TimedExportDecision {
        new_state: state.clone(),
        writes: Vec::new(),
        log_message: Some(format!("Timed Export error: {reason}")),
        is_exit_transition: false,
    }
}

/// Map a discharge slot number + HHMM times to the model-correct
/// `ControlCommand`. Mirrors `server::api::discharge_slot_command_for_device`
/// so the state machine's fallback path reuses the same whitelist-validated
/// encoder commands as the HTTP layer.
fn discharge_slot_command_for(
    device_type: DeviceType,
    slot: u8,
    start: u16,
    end: u16,
) -> Result<ControlCommand, String> {
    match (device_type.uses_three_phase_schedule_slots(), slot) {
        (true, 1) => Ok(ControlCommand::SetThreePhaseDischargeSlot1 { start, end }),
        (true, 2) => Ok(ControlCommand::SetThreePhaseDischargeSlot2 { start, end }),
        (false, 1) => Ok(ControlCommand::SetDischargeSlot1 { start, end }),
        (false, 2) => Ok(ControlCommand::SetDischargeSlot2 { start, end }),
        (_, 3..=10) => Ok(ControlCommand::SetDischargeSlotN { slot, start, end }),
        (_, _) => Err(format!("Unsupported discharge slot {}", slot)),
    }
}

/// Build whitelist-validated writes that clear **every** discharge slot the
/// device supports (00:00–00:00 = disabled). Used by the HR59 re-arm
/// fallback path: outside export windows the physical slots are cleared so
/// firmware cannot re-arm HR59 while they remain populated.
pub fn build_timed_export_slot_clear_writes(device_type: DeviceType) -> Vec<RegisterWrite> {
    let mut out = Vec::new();
    for slot in 1..=device_type.max_discharge_slots() {
        match discharge_slot_command_for(device_type, slot, 0, 0) {
            Ok(cmd) => match cmd.encode() {
                Ok(mut w) => out.append(&mut w),
                Err(e) => tracing::warn!("Failed to encode discharge slot {} clear: {}", slot, e),
            },
            Err(e) => tracing::warn!("Unsupported discharge slot {} on this model: {}", slot, e),
        }
    }
    out
}

/// Build whitelist-validated writes that restore the desired export slots
/// to the inverter. Used by the HR59 re-arm fallback at window entry:
/// slot/target writes go FIRST, then HR27=0, then HR59=1, so the inverter
/// never sees an armed schedule without slot constraints.
pub fn build_timed_export_slot_restore_writes(
    device_type: DeviceType,
    slots: &[ScheduleSlot],
) -> Vec<RegisterWrite> {
    let mut out = Vec::new();
    for (idx, slot) in slots.iter().enumerate() {
        let slot_num = (idx + 1) as u8;
        if slot_num > device_type.max_discharge_slots() {
            break;
        }
        // Skip unconfigured slots — the registers are already zero after
        // the fallback clear, and re-writing zero wastes Modbus time.
        if !slot.is_configured() {
            continue;
        }
        let Some(start) = encode_hhmm(slot.start_hour, slot.start_minute) else {
            tracing::warn!(
                slot_num,
                "Skipping timed-export slot with invalid start time"
            );
            continue;
        };
        let Some(end) = encode_hhmm(slot.end_hour, slot.end_minute) else {
            tracing::warn!(slot_num, "Skipping timed-export slot with invalid end time");
            continue;
        };
        match discharge_slot_command_for(device_type, slot_num, start, end) {
            Ok(cmd) => match cmd.encode() {
                Ok(mut w) => out.append(&mut w),
                Err(e) => tracing::warn!(
                    "Failed to encode discharge slot {} restore: {}",
                    slot_num,
                    e
                ),
            },
            Err(e) => tracing::warn!(
                "Unsupported discharge slot {} on this model: {}",
                slot_num,
                e
            ),
        }
        if device_type.uses_extended_schedule_slots() && slot.target_soc > 0 {
            match (ControlCommand::SetDischargeTargetSocSlot {
                slot: slot_num,
                soc: slot.target_soc as u16,
            })
            .encode()
            {
                Ok(mut writes) => out.append(&mut writes),
                Err(error) => tracing::warn!(
                    "Failed to encode discharge slot {} target SOC restore: {}",
                    slot_num,
                    error
                ),
            }
        }
    }
    out
}

/// Build whitelist-validated writes that drive the physical discharge slot
/// registers back to the **prior physical schedule** `prior`: configured
/// slots are rewritten with their window (and target SOC on extended
/// models), unconfigured ones are cleared to 00:00–00:00.
///
/// Unlike [`build_timed_export_slot_restore_writes`] this also re-clears
/// slots that were empty before the edit, so it is safe as the awaited
/// compensating batch after a partially-applied slot mutation
/// (CODE_REVIEW.md BLOCKER: a fail-fast rejection mid-batch leaves the
/// earlier registers of the batch physically written — restoring only the
/// desired schedule would leave the inverter's window corrupted).
pub fn build_timed_export_slot_compensation_writes(
    device_type: DeviceType,
    prior: &[ScheduleSlot],
) -> Vec<RegisterWrite> {
    let mut out = Vec::new();
    for slot in 1..=device_type.max_discharge_slots() {
        let prior_slot = prior.get(slot as usize - 1).filter(|s| s.is_configured());
        let (start, end) = match prior_slot {
            Some(s) => match (
                encode_hhmm(s.start_hour, s.start_minute),
                encode_hhmm(s.end_hour, s.end_minute),
            ) {
                (Some(start), Some(end)) => (start, end),
                _ => {
                    tracing::warn!(slot, "invalid prior timed-export slot; clearing it");
                    (0, 0)
                }
            },
            None => (0, 0),
        };
        match discharge_slot_command_for(device_type, slot, start, end) {
            Ok(cmd) => match cmd.encode() {
                Ok(mut w) => out.append(&mut w),
                Err(e) => {
                    tracing::warn!("Failed to encode discharge slot {slot} compensation: {e}")
                }
            },
            Err(e) => tracing::warn!("Unsupported discharge slot {slot} on this model: {e}"),
        }
        if device_type.uses_extended_schedule_slots() {
            if let Some(s) = prior_slot {
                if s.target_soc > 0 {
                    match (ControlCommand::SetDischargeTargetSocSlot {
                        slot,
                        soc: s.target_soc as u16,
                    })
                    .encode()
                    {
                        Ok(mut writes) => out.append(&mut writes),
                        Err(error) => tracing::warn!(
                            "Failed to encode discharge slot {slot} target SOC compensation: {error}"
                        ),
                    }
                }
            }
        }
    }
    out
}

/// Build the writes that enter Timed Export mode.
///
/// Order is significant: slot writes first (re-arm fallback only), then
/// HR27=0 (maximum-power mode), then the model-routed discharge-enable
/// register (HR59 single-phase, HR1122 three-phase). This is the inverse of
/// `build_timed_export_disable_writes()`.
fn build_timed_export_entry_writes(
    device_type: DeviceType,
    config: &TimedExportConfig,
) -> Vec<RegisterWrite> {
    let mut writes = Vec::new();
    // Re-arm fallback: restore all slot times before arming discharge
    if config.device_rearm_confirmed {
        writes.extend(build_timed_export_slot_restore_writes(
            device_type,
            &config.slots,
        ));
    }
    writes.push(RegisterWrite {
        address: HR_BATTERY_POWER_MODE,
        value: 0,
    });
    writes.push(timed_export_discharge_enable_write(device_type, true));
    writes
}

/// Build the writes that exit Timed Export mode.
///
/// Order is significant: slot clears first (re-arm fallback only), then the
/// model-routed discharge-enable register =0 (disarm discharge), then
/// HR27=1 (restore Eco). The clears must precede the disarm because the
/// firmware this fallback defends against re-asserts the enable flag
/// whenever a discharge slot register is non-zero — a disarm written ahead
/// of the clears is immediately undone and the inverter never stops
/// exporting.
fn build_timed_export_exit_writes(
    device_type: DeviceType,
    config: &TimedExportConfig,
) -> Vec<RegisterWrite> {
    let mut writes: Vec<RegisterWrite> = Vec::new();
    // Re-arm fallback: clear physical slots so firmware cannot re-arm
    if config.device_rearm_confirmed {
        writes.extend(build_timed_export_slot_clear_writes(device_type));
    }
    writes.push(timed_export_discharge_enable_write(device_type, false));
    writes.push(RegisterWrite {
        address: HR_BATTERY_POWER_MODE,
        value: 1,
    });
    writes
}

// ===========================================================================
// HR59 re-arm detection (issue #289)
// ===========================================================================
//
// Some Gen3 firmware sets HR59 back to 1 whenever any discharge slot
// remains non-zero. The preferred permanent-slot approach must therefore be
// confirmed from readback:
//
// 1. At window exit, write HR59=0 and HR27=1.
// 2. Observe subsequent polls for an unsolicited HR59 return to 1.
// 3. If HR59 remains 0, keep the slots on the inverter permanently.
// 4. If HR59 reasserts, do not fight it with continuous writes. Persist the
//    desired schedule in HEM, clear the physical slots outside export
//    windows, and restore them immediately before HR27=0/HR59=1 at entry.
//
// Classification is **anchored to a completed HEM exit** — the detector
// progresses through explicit phases:
//
// ```text
// Idle → ExitWritten → ExitConfirmedOff → ObservingRearm → Confirmed
// ```
//
// Only after HEM has issued an exit (or repair) write *and* a later
// snapshot showed HR59=0 does observation of unsolicited HR59=1 begin.
// Without that anchor, startup in Timed Demand, a stale externally-created
// mode, or another controller enabling HR59 would permanently misclassify
// the inverter as re-arming firmware (and wrongly activate the slot-clear
// fallback). The detector resets to `Idle` on schedule changes, manual mode
// changes, and reconnects — ambiguous ownership must not count as evidence.

/// Number of consecutive outside-window unsolicited HR59=1 readbacks
/// required (after a confirmed HEM exit) before the device is classified
/// as re-arming firmware.
pub const TIMED_EXPORT_REARM_CONFIRM_POLLS: u32 = 3;

/// Phase of the anchored HR59 re-arm detector.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq, Eq)]
enum RearmPhase {
    /// No HEM exit has been issued since the last reset; HR59 state is
    /// unattributable (startup, Timed Demand, external clients) and never
    /// counts toward classification.
    #[default]
    Idle,
    /// HEM issued exit (or repair) writes; waiting for readback to confirm
    /// the enable register actually landed at 0.
    ExitWritten,
    /// HEM's exit is confirmed by readback (HR59=0). The next unsolicited
    /// HR59=1 outside a window is genuine re-arm evidence.
    ExitConfirmedOff,
    /// HR59 came back on after a confirmed exit; counting consecutive
    /// outside-window polls to rule out a transient external change.
    Observing { consecutive: u32 },
}

/// Detects firmware that re-arms HR59 whenever discharge slots remain
/// non-zero, anchored to a completed HEM exit (see the module notes above).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq, Eq)]
pub struct TimedExportRearmDetector {
    phase: RearmPhase,
}

impl TimedExportRearmDetector {
    /// Record that HEM just issued exit (or Eco-repair) writes that disarm
    /// the enable register. Starts (or restarts) the confirmation anchor.
    pub fn note_exit_written(&mut self) {
        self.phase = RearmPhase::ExitWritten;
    }

    /// Observe one poll snapshot.
    ///
    /// Returns `true` when this observation completes the confirmation
    /// window and the device is now classified as re-arming firmware.
    ///
    /// Parameters:
    /// - `outside_window`: current time is outside all enabled export windows
    /// - `enable_set`: the (model-routed) discharge-enable register read
    ///   back as armed on this snapshot
    /// - `hem_boundary_write_pending`: HEM is in `Entering` or `Exiting`
    ///   (its own enable writes may not have landed / read back yet)
    pub fn observe(
        &mut self,
        outside_window: bool,
        enable_set: bool,
        hem_boundary_write_pending: bool,
    ) -> bool {
        if hem_boundary_write_pending {
            // Our own writes are in flight; this snapshot proves nothing.
            return self.confirmed();
        }
        match self.phase {
            RearmPhase::Idle => {}
            RearmPhase::ExitWritten => {
                if !enable_set {
                    // Our exit landed — the anchor is confirmed.
                    self.phase = RearmPhase::ExitConfirmedOff;
                }
                // Still armed: our exit may not have landed yet (the
                // reconciler retries it); stay anchored.
            }
            RearmPhase::ExitConfirmedOff => {
                if enable_set && outside_window {
                    // Unsolicited re-arm after a confirmed exit.
                    self.phase = RearmPhase::Observing { consecutive: 1 };
                }
            }
            RearmPhase::Observing { consecutive } => {
                if enable_set && outside_window {
                    let consecutive = consecutive.saturating_add(1);
                    if consecutive >= TIMED_EXPORT_REARM_CONFIRM_POLLS {
                        self.phase = RearmPhase::Observing { consecutive };
                        return true;
                    }
                    self.phase = RearmPhase::Observing { consecutive };
                } else {
                    // Enable dropped or a window started (HEM's own entry):
                    // not persistent firmware behaviour. Back to the
                    // confirmed-off anchor.
                    self.phase = RearmPhase::ExitConfirmedOff;
                }
            }
        }
        self.confirmed()
    }

    /// Whether the confirmation threshold has been reached.
    pub fn confirmed(&self) -> bool {
        matches!(self.phase, RearmPhase::Observing { consecutive }
            if consecutive >= TIMED_EXPORT_REARM_CONFIRM_POLLS)
    }

    /// Whether the detector is holding repair writes to observe whether
    /// firmware re-asserts the enable register. While true, the state
    /// machine must not disarm again — otherwise its own writes keep
    /// resetting the register and the consecutive count can never build.
    pub fn is_observing(&self) -> bool {
        matches!(
            self.phase,
            RearmPhase::ExitWritten | RearmPhase::ExitConfirmedOff | RearmPhase::Observing { .. }
        )
    }

    /// Reset the detector (schedule change, manual mode change, reconnect,
    /// or the fallback being cleared by the user). The *learned* fallback
    /// flag (`device_rearm_confirmed`) is separate and survives resets.
    pub fn reset(&mut self) {
        self.phase = RearmPhase::Idle;
    }
}

// ===========================================================================
// Force Discharge auto-revert
// ===========================================================================
//
// Issue #129: when Force Discharge is started with a bounded duration
// (`POST /api/control/force-discharge {"minutes": N}`), the backend writes
// a discharge slot covering `now → now+N` and sets the inverter to
// export/max-power mode. When the slot window expires, the inverter
// stops discharging — but the `force-discharge` flags
// (HR_BATTERY_POWER_MODE=0, HR_ENABLE_DISCHARGE=1, HR_ENABLE_CHARGE=0,
// HR_ENABLE_CHARGE_TARGET=0) remain set. The battery is effectively
// paused: it won't charge from solar and won't discharge. The user has
// to manually switch to Eco to recover.
//
// This function detects slot expiry and returns the register writes that
// restore the inverter to the pre-force-discharge state. It deliberately
// takes individual fields rather than `ForceDischargeRevert` to avoid a
// circular import between `state_machines` and `poll` (the struct lives
// in `poll`). The poll loop locks the revert, extracts the fields, and
// passes them here.

/// Whether a pre-force-discharge HR318 mode requires temporarily disabling
/// pause mode so the forced discharge is not blocked (issue #289).
///
/// Modes 2 (pause discharging) and 3 (pause charging and discharging)
/// block discharge; the force action disables them after capturing the
/// full HR318/319/320 state for later restoration. Mode 1 (pause charging
/// only) and 0 (disabled) do not block discharge and are left untouched.
pub fn should_disable_pause_for_force_discharge(pause_mode: u8) -> bool {
    pause_mode == 2 || pause_mode == 3
}

// ===========================================================================
// Agile Octopus slot-based decision logic
// ===========================================================================

/// Outcome of the price-vs-scope evaluation that drives the slot-based
/// Agile state machine.
///
/// Replaces the legacy `AgileState { Idle, Charging, Discharging }` enum
/// (which only told you what the inverter was doing — the slot-based
/// approach drives the inverter through its native schedule mechanism,
/// so the "state" is whatever the inverter itself reports via its
/// registers). The poll loop converts this into register writes; the
/// `Charge { .. }` and `Discharge { .. }` variants include the slot
/// window so the encoder knows which HHMM pair to write.
///
/// `Defer { .. }` is the cosy/auto-winter conflict signal — the price
/// is in scope (cheap or expensive) but another mechanism is in
/// control, so we don't touch the inverter. `Idle` means the price is
/// mid-band, out of scope for the current mode, or no price data is
/// available.
#[derive(Debug, Clone, PartialEq)]
pub enum AgileSlotAction {
    /// Cheap-window charge: drive the inverter through its native
    /// charge slot 1 with these HHMM boundaries and target SOC.
    Charge {
        start_hhmm: u16,
        end_hhmm: u16,
        target_soc: u16,
    },
    /// Expensive-window discharge (with export — option β).
    Discharge { start_hhmm: u16, end_hhmm: u16 },
    /// Cosy or auto-winter is in control of the matching side. Don't
    /// touch the inverter — let the other mechanism own this poll.
    Defer,
    /// Mid-band price, out-of-scope mode, or no price data. The poll
    /// loop calls `AgileClearActiveSlot` to disarm any preloaded slot.
    Idle,
}

impl AgileSlotAction {
    /// True when this action drives the inverter (Charge / Discharge /
    /// Idle-and-clear / Defer-noop).
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            AgileSlotAction::Charge { .. } | AgileSlotAction::Discharge { .. }
        )
    }

    /// Snapshot-side label for this action, matching the wire shape the
    /// frontend reads as `snapshot.agile_state`. Idle returns "idle" so
    /// a Defer (cosy in control) and an Idle (mid-band) look the same to
    /// the frontend, which is correct: the inverter isn't doing anything
    /// price-driven.
    pub fn label(&self) -> &'static str {
        match self {
            AgileSlotAction::Charge { .. } => "charging",
            AgileSlotAction::Discharge { .. } => "discharging",
            AgileSlotAction::Defer | AgileSlotAction::Idle => "idle",
        }
    }
}

/// Whether the poll loop should write the register command produced for an
/// Agile action.
///
/// `Defer` never writes: Cosy/auto-winter owns the charge side this poll.
/// `Off + Idle` also never writes: when Agile is explicitly off, repeatedly
/// clearing every poll would clobber the user's manual schedule. Crucially,
/// active scopes (`Full`, `ChargeOnly`, `DischargeOnly`) DO write `Idle`,
/// because mid-band/hold means "cancel any Agile slot the previous poll or a
/// previous app process armed". This is what stops an Agile discharge after a
/// threshold change or after the app restarts into a hold period.
pub fn should_write_agile_action(
    scope: crate::settings::AgileScope,
    action: &AgileSlotAction,
) -> bool {
    use crate::settings::AgileScope;
    !(matches!(action, AgileSlotAction::Defer)
        || (scope == AgileScope::Off && matches!(action, AgileSlotAction::Idle)))
}

/// Compute the slot-driven action the Agile state machine should take
/// this poll.
///
/// `cached_prices` is the Octopus price cache (newest-first per the
/// Octopus API response order). The function finds the slot whose
/// `valid_from <= now < valid_to`, then walks forward through the
/// cache to find the end of the contiguous cheap/expensive run, and
/// returns the corresponding slot boundaries as HHMM packed values.
///
/// `cosy_active` and `auto_winter_active` defer the charge-side action
/// to whichever mechanism is currently in control (mirrors the
/// cosy-conflict guard added in `04eee32`).
///
/// `local_tz` is the timezone used to convert unix timestamps into
/// HHMM values that match the inverter's slot registers (which are
/// stored in local time). Pass `chrono::Local` in production and
/// `chrono::Utc` (or any fixed offset) in tests for determinism.
///
/// Threshold arg count exceeds the clippy default (7) because the
/// state-machine split between cache lookup, conflict guards, and
/// timezone conversion is clearest as a flat argument list. Splitting
/// into a wrapper struct just to satisfy the lint would obscure the
/// call site without simplifying testing.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_agile_slot<Tz: chrono::TimeZone>(
    scope: crate::settings::AgileScope,
    price: Option<f64>,
    charge_threshold: f64,
    discharge_threshold: f64,
    cached_prices: &[PriceSlot],
    now_unix_ts: i64,
    cosy_active: bool,
    auto_winter_active: bool,
    local_tz: &Tz,
) -> AgileSlotAction {
    use crate::settings::AgileScope;

    // No scope — nothing to do. The poll loop calls
    // AgileClearActiveSlot on this path to disarm any stale preloaded
    // slot from a previous run.
    if scope == AgileScope::Off {
        return AgileSlotAction::Idle;
    }
    // No price data — same as mid-band: disarm any active slot.
    let price = match price {
        Some(p) => p,
        None => return AgileSlotAction::Idle,
    };

    // Mid-band: inverter obeys whatever the user has armed manually.
    if price > charge_threshold && price < discharge_threshold {
        return AgileSlotAction::Idle;
    }

    // Determine whether this price is in scope for the current mode.
    let wants_charge = price <= charge_threshold && scope.owns_charge();
    let wants_discharge = price >= discharge_threshold && scope.owns_discharge();

    if wants_charge {
        // Cosy/auto-winter conflict guard: if either is active on the
        // charge side, defer to them. They run before Agile in the
        // poll loop and own the HR_ENABLE_CHARGE register this poll.
        if cosy_active || auto_winter_active {
            return AgileSlotAction::Defer;
        }
        // Find the contiguous cheap run starting now.
        return match contiguous_run_window(cached_prices, now_unix_ts, |p| p <= charge_threshold) {
            Some((start_unix, end_unix)) => AgileSlotAction::Charge {
                start_hhmm: unix_to_hhmm(start_unix, local_tz),
                end_hhmm: unix_to_hhmm(end_unix, local_tz),
                target_soc: 100,
            },
            None => AgileSlotAction::Idle,
        };
    }

    if wants_discharge {
        // Discharge side has no cosy/auto-winter conflict — those
        // mechanisms are charge-only.
        return match contiguous_run_window(cached_prices, now_unix_ts, |p| p >= discharge_threshold)
        {
            Some((start_unix, end_unix)) => AgileSlotAction::Discharge {
                start_hhmm: unix_to_hhmm(start_unix, local_tz),
                end_hhmm: unix_to_hhmm(end_unix, local_tz),
            },
            None => AgileSlotAction::Idle,
        };
    }

    // Price is in band for the opposite side (cheap price but
    // DischargeOnly mode, or expensive price but ChargeOnly mode) — do
    // nothing; the user's manual schedule owns the other side.
    AgileSlotAction::Idle
}

/// Find the boundaries of the contiguous run of half-hour slots
/// matching `matches` starting at the slot that contains
/// `now_unix_ts`.
///
/// Returns the unix timestamp of the start of the current slot and
/// the unix timestamp of the end of the last slot in the run. Returns
/// `None` if no slot contains `now_unix_ts`.
///
/// The Octopus cache is newest-first (per the API's results order):
/// index 0 is the latest slot, index N-1 is the earliest. To walk
/// FORWARD in time from `now_unix_ts`, we move toward LOWER indices.
/// The run ends at the first slot where the predicate fails, or at
/// the first gap in coverage (slot.valid_from != current end).
fn contiguous_run_window(
    cached_prices: &[PriceSlot],
    now_unix_ts: i64,
    matches: impl Fn(f64) -> bool,
) -> Option<(i64, i64)> {
    // Find the slot containing now_unix_ts.
    let current_idx = cached_prices
        .iter()
        .position(|s| now_unix_ts >= s.valid_from && now_unix_ts < s.valid_to)?;
    let current = &cached_prices[current_idx];
    if !matches(current.pence) {
        return None;
    }
    let start_unix = current.valid_from;
    let mut end_unix = current.valid_to;
    // Walk forward in time: toward LOWER indices (newer slots in the
    // newest-first cache). `rev()` gives us [current_idx-1,
    // current_idx-2, ..., 0], which is descending valid_to order —
    // forward in time.
    for slot in cached_prices.iter().take(current_idx).rev() {
        // Coverage gap: this slot doesn't abut the previous one
        // (Octopus sometimes returns partial ranges).
        if slot.valid_from != end_unix {
            break;
        }
        if !matches(slot.pence) {
            break;
        }
        end_unix = slot.valid_to;
    }
    Some((start_unix, end_unix))
}

/// Convert a unix timestamp to a packed HHMM value (matching the
/// inverter's HHMM register format). Truncates to the timezone
/// passed in — the inverter's slot registers are local-time, so
/// production passes `chrono::Local` and tests pass a fixed offset.
fn unix_to_hhmm<Tz: chrono::TimeZone>(unix_ts: i64, tz: &Tz) -> u16 {
    let dt = chrono::DateTime::<chrono::Utc>::from_timestamp(unix_ts, 0)
        .unwrap_or_else(|| chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).unwrap());
    let local = dt.with_timezone(tz);
    (local.hour() as u16) * 100 + (local.minute() as u16)
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inverter::model::{InverterSnapshot, ScheduleSlot};
    use crate::modbus::registers::{HR_DISCHARGE_SLOT_1_END, HR_DISCHARGE_SLOT_1_START};

    /// Wrapper around [`check_timed_export`] with the poll-loop defaults
    /// used by the original tests: no previous write outcome, no active
    /// re-arm observation, and a repair already confirmed by an earlier
    /// matching read, so these tests describe the decision on that second
    /// read. The first-read wait (issue #501) is tested through
    /// `issue_501_decide`. Tests exercising the retry / reconciliation
    /// behaviour call [`check_timed_export`] directly with explicit args.
    fn check_timed_export_with_defaults(
        snapshot: &InverterSnapshot,
        config: &TimedExportConfig,
        state: &mut TimedExportState,
        minute_of_day: u16,
        device_type: DeviceType,
    ) -> TimedExportDecision {
        check_timed_export(
            snapshot,
            config,
            state,
            minute_of_day,
            device_type,
            TimedExportWriteOutcome::NoneIssued,
            RepairReadContext {
                rearm_observation_in_progress: false,
                repair_confirmed: true,
            },
        )
    }

    fn configured_slot() -> ScheduleSlot {
        ScheduleSlot {
            enabled: true,
            start_hour: 16,
            start_minute: 0,
            end_hour: 19,
            end_minute: 0,
            target_soc: 4,
        }
    }

    // ---- timed_export_claims_discharge (issue #366) ----------------------

    fn armed_snapshot(with_physical_slot: bool) -> InverterSnapshot {
        let mut snap = InverterSnapshot {
            battery_power_mode: 0,
            enable_discharge: true,
            ..Default::default()
        };
        if with_physical_slot {
            snap.discharge_slots[0] = ScheduleSlot {
                start_hour: 18,
                end_hour: 19,
                ..configured_slot()
            };
        }
        snap
    }

    fn claim_eco() -> InverterSnapshot {
        InverterSnapshot {
            battery_power_mode: 1,
            enable_discharge: false,
            ..Default::default()
        }
    }

    const EVENING: u16 = 22 * 60;

    #[test]
    fn portal_export_does_not_block_automations_when_hem_schedule_is_off() {
        // The path the reporter relied on: export armed in the GivEnergy
        // portal, HEM has no schedule of its own.
        let config = TimedExportConfig::default();
        assert!(!timed_export_claims_discharge(
            &config,
            &TimedExportState::Off,
            &armed_snapshot(true),
            EVENING
        ));
    }

    #[test]
    fn enabled_hem_schedule_blocks_automations_while_portal_export_is_armed() {
        // Issue #366: a HEM schedule left enabled makes an externally armed
        // export (outside its window) claim the domain, so Cosy stands down.
        let config = TimedExportConfig {
            schedule_enabled: true,
            slots: vec![configured_slot()],
            ..Default::default()
        };
        assert!(timed_export_claims_discharge(
            &config,
            &TimedExportState::Off,
            &armed_snapshot(true),
            EVENING
        ));
    }

    #[test]
    fn cleared_hem_schedule_releases_the_claim() {
        // Same snapshot as above, but the slot was cleared (0-0): no claim.
        let config = TimedExportConfig {
            schedule_enabled: false,
            slots: vec![ScheduleSlot {
                enabled: false,
                start_hour: 0,
                end_hour: 0,
                ..configured_slot()
            }],
            ..Default::default()
        };
        assert!(!timed_export_claims_discharge(
            &config,
            &TimedExportState::Off,
            &armed_snapshot(true),
            EVENING
        ));
    }

    #[test]
    fn enabled_schedule_outside_window_with_eco_confirmed_does_not_claim() {
        let config = TimedExportConfig {
            schedule_enabled: true,
            slots: vec![configured_slot()],
            ..Default::default()
        };
        assert!(!timed_export_claims_discharge(
            &config,
            &TimedExportState::Off,
            &claim_eco(),
            EVENING
        ));
    }

    #[test]
    fn enabled_schedule_inside_window_claims_even_when_eco() {
        let config = TimedExportConfig {
            schedule_enabled: true,
            slots: vec![configured_slot()],
            ..Default::default()
        };
        assert!(timed_export_claims_discharge(
            &config,
            &TimedExportState::Off,
            &claim_eco(),
            17 * 60
        ));
    }

    #[test]
    fn slotless_armed_discharge_claims_without_a_schedule() {
        let config = TimedExportConfig::default();
        assert!(timed_export_claims_discharge(
            &config,
            &TimedExportState::Off,
            &armed_snapshot(false),
            EVENING
        ));
    }

    #[test]
    fn errored_machine_outside_window_does_not_pin_automations() {
        // Issue #366: once exit retries are exhausted the machine parks in
        // Error and never writes again, so a claim that depends on the
        // inverter reaching Eco would hold Cosy off for good.
        let config = TimedExportConfig {
            schedule_enabled: true,
            slots: vec![configured_slot()],
            ..Default::default()
        };
        let mut state = TimedExportState::Error {
            reason: "exit writes failed after retries".to_string(),
            recoverable: true,
            polls: 0,
        };
        let snap = armed_snapshot(true);
        // Premise: the machine really is stuck (no repair writes).
        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            EVENING,
            DeviceType::Gen3Hybrid,
        );
        assert!(decision.writes.is_empty());
        assert!(!timed_export_claims_discharge(
            &config, &state, &snap, EVENING
        ));
    }

    #[test]
    fn errored_machine_inside_window_still_claims() {
        let config = TimedExportConfig {
            schedule_enabled: true,
            slots: vec![configured_slot()],
            ..Default::default()
        };
        let state = TimedExportState::Error {
            reason: "entry writes failed after retries".to_string(),
            recoverable: true,
            polls: 0,
        };
        assert!(timed_export_claims_discharge(
            &config,
            &state,
            &armed_snapshot(true),
            17 * 60
        ));
    }

    // ---- Error recovery (issue #366) --------------------------------------

    fn enabled_config() -> TimedExportConfig {
        TimedExportConfig {
            schedule_enabled: true,
            slots: vec![configured_slot()],
            ..Default::default()
        }
    }

    fn error_state(recoverable: bool, polls: u32) -> TimedExportState {
        TimedExportState::Error {
            reason: "exit writes failed after retries".to_string(),
            recoverable,
            polls,
        }
    }

    fn step(
        snap: &InverterSnapshot,
        config: &TimedExportConfig,
        state: &mut TimedExportState,
        minute: u16,
    ) -> TimedExportDecision {
        check_timed_export_with_defaults(snap, config, state, minute, DeviceType::Gen3Hybrid)
    }

    #[test]
    fn recoverable_error_returns_to_configured_once_eco_is_confirmed_outside_window() {
        let mut state = error_state(true, 3);
        let decision = step(&claim_eco(), &enabled_config(), &mut state, EVENING);
        assert_eq!(decision.new_state, TimedExportState::Configured);
        assert!(decision.writes.is_empty());
    }

    #[test]
    fn recoverable_error_inside_window_keeps_counting_while_the_inverter_is_in_eco() {
        // Eco is confirmed but the window is open: the failed entry is not
        // retried until the cooldown, and Error is not cleared early.
        let mut state = error_state(true, 3);
        let decision = step(&claim_eco(), &enabled_config(), &mut state, 17 * 60);
        assert!(matches!(
            decision.new_state,
            TimedExportState::Error { polls: 4, .. }
        ));
        assert!(decision.writes.is_empty());
    }

    #[test]
    fn recoverable_error_inside_window_becomes_active_once_export_is_confirmed() {
        // The entry the ladder gave up on did land (slow readback): go
        // straight to Active, with no cooldown and no repeat entry writes.
        let mut state = error_state(true, 3);
        let decision = step(
            &armed_snapshot(true),
            &enabled_config(),
            &mut state,
            17 * 60,
        );
        assert_eq!(decision.new_state, TimedExportState::Active);
        assert!(decision.writes.is_empty());
    }

    #[test]
    fn recoverable_error_inside_a_pause_window_retries_into_blocked_by_pause() {
        // HR318=2 (pause discharge) always blocks an AC-coupled inverter.
        let mut snap = claim_eco();
        snap.device_type = DeviceType::ACCoupled;
        snap.firmware_version = "212".into();
        snap.battery_pause_mode = 2;
        let mut state = error_state(true, TIMED_EXPORT_ERROR_RETRY_POLLS - 1);
        let decision = step(&snap, &enabled_config(), &mut state, 17 * 60);
        assert_eq!(decision.new_state, TimedExportState::BlockedByPause);
        assert!(decision.writes.is_empty());
    }

    #[test]
    fn unrecoverable_error_never_clears_by_itself() {
        let mut state = error_state(false, TIMED_EXPORT_ERROR_RETRY_POLLS * 2);
        let decision = step(&claim_eco(), &enabled_config(), &mut state, EVENING);
        assert!(matches!(
            decision.new_state,
            TimedExportState::Error {
                recoverable: false,
                ..
            }
        ));
        assert!(decision.writes.is_empty());
        let decision = step(
            &armed_snapshot(true),
            &enabled_config(),
            &mut state,
            EVENING,
        );
        assert!(decision.writes.is_empty());
    }

    #[test]
    fn recoverable_error_counts_polls_without_writing_during_cooldown() {
        let mut state = error_state(true, 0);
        for expected in 1..TIMED_EXPORT_ERROR_RETRY_POLLS {
            let decision = step(
                &armed_snapshot(true),
                &enabled_config(),
                &mut state,
                EVENING,
            );
            assert!(decision.writes.is_empty(), "poll {expected}");
            assert!(matches!(
                state,
                TimedExportState::Error { polls, .. } if polls == expected
            ));
        }
    }

    #[test]
    fn recoverable_error_retries_the_exit_after_the_cooldown() {
        let mut state = error_state(true, TIMED_EXPORT_ERROR_RETRY_POLLS - 1);
        let decision = step(
            &armed_snapshot(true),
            &enabled_config(),
            &mut state,
            EVENING,
        );
        assert_eq!(
            decision.new_state,
            TimedExportState::Exiting {
                polls_waiting: 0,
                retries: 0
            }
        );
        assert!(!decision.writes.is_empty());
        assert!(decision.is_exit_transition);
    }

    #[test]
    fn recoverable_error_holds_its_retry_while_rearm_is_being_observed() {
        let mut state = error_state(true, TIMED_EXPORT_ERROR_RETRY_POLLS - 1);
        let decision = check_timed_export(
            &armed_snapshot(true),
            &enabled_config(),
            &mut state,
            EVENING,
            DeviceType::Gen3Hybrid,
            TimedExportWriteOutcome::NoneIssued,
            RepairReadContext {
                rearm_observation_in_progress: true,
                repair_confirmed: true,
            },
        );
        assert!(decision.writes.is_empty());
        assert!(matches!(decision.new_state, TimedExportState::Error { .. }));
    }

    #[test]
    fn recoverable_error_retries_entry_after_the_cooldown_inside_the_window() {
        let mut state = error_state(true, TIMED_EXPORT_ERROR_RETRY_POLLS - 1);
        let decision = step(&claim_eco(), &enabled_config(), &mut state, 17 * 60);
        assert_eq!(
            decision.new_state,
            TimedExportState::Entering {
                polls_waiting: 0,
                retries: 0
            }
        );
        assert!(!decision.writes.is_empty());
    }

    #[test]
    fn exhausted_exit_ladder_produces_a_recoverable_error() {
        let mut state = TimedExportState::Exiting {
            polls_waiting: 0,
            retries: TIMED_EXPORT_MAX_WRITE_RETRIES,
        };
        let decision = check_timed_export(
            &armed_snapshot(true),
            &enabled_config(),
            &mut state,
            EVENING,
            DeviceType::Gen3Hybrid,
            TimedExportWriteOutcome::Failed,
            RepairReadContext {
                rearm_observation_in_progress: false,
                repair_confirmed: true,
            },
        );
        assert!(matches!(
            decision.new_state,
            TimedExportState::Error {
                recoverable: true,
                polls: 0,
                ..
            }
        ));
    }

    #[test]
    fn error_from_an_older_release_deserialises_as_unrecoverable() {
        let state: TimedExportState =
            serde_json::from_str(r#"{"Error":{"reason":"old"}}"#).unwrap();
        assert_eq!(
            state,
            TimedExportState::Error {
                reason: "old".to_string(),
                recoverable: false,
                polls: 0
            }
        );
    }

    #[test]
    fn an_inverter_that_never_settles_is_retried_at_a_bounded_rate_then_recovers() {
        // End-to-end over the reconciler: exit writes land but the readback
        // stays export-armed (e.g. firmware re-arming). The machine must keep
        // trying, but only a few write batches per cooldown, never go
        // permanently silent, and return to Configured once Eco shows up.
        let config = enabled_config();
        let armed = armed_snapshot(true);
        let mut state = TimedExportState::Configured;
        let mut outcome = TimedExportWriteOutcome::NoneIssued;
        let mut batches = 0u32;
        let mut reached_error = false;
        let polls = TIMED_EXPORT_ERROR_RETRY_POLLS * 3;
        for _ in 0..polls {
            let decision = check_timed_export(
                &armed,
                &config,
                &mut state,
                EVENING,
                DeviceType::Gen3Hybrid,
                outcome,
                RepairReadContext {
                    rearm_observation_in_progress: false,
                    repair_confirmed: true,
                },
            );
            outcome = if decision.writes.is_empty() {
                TimedExportWriteOutcome::NoneIssued
            } else {
                batches += 1;
                TimedExportWriteOutcome::Succeeded
            };
            reached_error |= matches!(state, TimedExportState::Error { .. });
        }
        assert!(reached_error, "the ladder should still give up first");
        assert!(batches >= 3, "retries must continue after the first error");
        assert!(
            batches <= 3 * (TIMED_EXPORT_MAX_WRITE_RETRIES + 2),
            "write rate must stay bounded, got {batches} batches in {polls} polls"
        );

        // Force the machine into Error, then let the inverter settle.
        state = error_state(true, 5);
        let decision = check_timed_export(
            &claim_eco(),
            &config,
            &mut state,
            EVENING,
            DeviceType::Gen3Hybrid,
            TimedExportWriteOutcome::NoneIssued,
            RepairReadContext {
                rearm_observation_in_progress: false,
                repair_confirmed: true,
            },
        );
        assert_eq!(decision.new_state, TimedExportState::Configured);
    }

    #[test]
    fn every_discharge_owner_has_a_distinct_code() {
        let owners = [
            DischargeControlOwner::Agile,
            DischargeControlOwner::TimedCharge,
            DischargeControlOwner::TimedExport,
            DischargeControlOwner::ManualMode,
            DischargeControlOwner::ExplicitPause,
            DischargeControlOwner::ManualForce,
            DischargeControlOwner::Safety,
        ];
        let codes: Vec<_> = owners.iter().map(|o| o.code()).collect();
        assert_eq!(
            codes,
            [
                "agile",
                "cosy",
                "timed_export",
                "manual_mode",
                "pause",
                "force",
                "safety"
            ]
        );
    }

    #[test]
    fn machine_mid_transition_always_claims() {
        let config = TimedExportConfig::default();
        let state = TimedExportState::Exiting {
            polls_waiting: 0,
            retries: 0,
        };
        assert!(timed_export_claims_discharge(
            &config,
            &state,
            &claim_eco(),
            EVENING
        ));
    }

    #[test]
    fn timed_export_repair_requires_hr59_and_no_configured_slot() {
        assert!(should_repair_timed_export(true, &[], false));
        assert!(!should_repair_timed_export(false, &[], false));
        assert!(!should_repair_timed_export(
            true,
            &[configured_slot()],
            false
        ));
        assert!(!should_repair_timed_export(true, &[], true));
    }

    #[test]
    fn timed_export_repair_writes_disable_schedule_then_eco() {
        let writes = build_timed_export_disable_writes(DeviceType::Gen3Hybrid);
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0].address, HR_ENABLE_DISCHARGE);
        assert_eq!(writes[0].value, 0);
        assert_eq!(writes[1].address, HR_BATTERY_POWER_MODE);
        assert_eq!(writes[1].value, 1);
    }

    #[test]
    fn cosy_persist_helper_round_trips_through_disk() {
        crate::test_util::with_isolated_config_dir(|| {
            persist_cosy_active(true);
            let after_true = crate::settings::Settings::load();
            assert!(after_true.cosy_active_persisted);

            persist_cosy_active(false);
            let after_false = crate::settings::Settings::load();
            assert!(!after_false.cosy_active_persisted);
        });
    }

    // -----------------------------------------------------------------
    // Adaptive Charge — pure transition logic
    // -----------------------------------------------------------------

    fn adaptive_snapshot(soc: u8, raw_rate: u8) -> InverterSnapshot {
        InverterSnapshot {
            soc,
            charge_rate: raw_rate,
            device_type: DeviceType::Gen3Hybrid,
            device_type_code: "2001".to_string(),
            inverter_serial: "CE234".to_string(),
            // A known pack where capacity / 2 is the maximum, so the half-scale
            // register maps 1:2 to the percentage and a partial rate can be
            // converted (Adaptive Charge holds off while the pack size is unknown).
            battery_capacity_kwh: 5.12,
            max_battery_power_w: 2560,
            ..Default::default()
        }
    }

    fn adaptive_config() -> crate::settings::AdaptiveChargeConfig {
        crate::settings::AdaptiveChargeConfig {
            periods: vec![crate::settings::AdaptiveChargePeriod {
                enabled: true,
                all_day: false,
                start_hour: 8,
                start_minute: 0,
                end_hour: 17,
                end_minute: 0,
                low_soc: 30,
                recovery_soc: 40,
                preferred_rate_percent: 40,
                recovery_rate_percent: 100,
            }],
            confirmation_readings: 2,
        }
    }

    /// A snapshot of `device_type` with no capacity or maximum known, which makes
    /// the half-scale register fall back to a plain doubling.
    fn unscaled_snapshot(device_type: DeviceType) -> InverterSnapshot {
        InverterSnapshot {
            device_type,
            ..Default::default()
        }
    }

    #[test]
    fn adaptive_rate_conversion_is_device_aware() {
        let raw = |dt: DeviceType, percent: u8| {
            normalized_charge_rate_to_raw(&unscaled_snapshot(dt), percent)
        };
        assert_eq!(raw(DeviceType::Gen3Hybrid, 41), Some(21));
        assert_eq!(raw(DeviceType::ACCoupled, 41), Some(41));
        assert_eq!(raw(DeviceType::ThreePhase, 41), Some(41));
        assert_eq!(raw(DeviceType::Gateway, 41), None);
    }

    /// Issue #346 was reported on a Gen1 Hybrid: its HR 111 is the 0-50 register.
    /// With the capacity unknown it falls back to the plain half scale, so every
    /// display percentage halves on the way out and doubles on the way back
    /// without drifting.
    #[test]
    fn adaptive_rate_conversion_round_trips_on_the_unscaled_half_scale() {
        let snap = unscaled_snapshot(DeviceType::Gen1Hybrid);
        let dt = snap.device_type;
        assert_eq!(adaptive_charge_register(dt), Some(HR_BATTERY_CHARGE_LIMIT));
        assert_eq!(normalized_charge_rate_to_raw(&snap, 66), Some(33));
        assert_eq!(normalized_charge_rate_to_raw(&snap, 67), Some(34));
        assert_eq!(normalized_charge_rate_to_raw(&snap, 100), Some(50));
        assert_eq!(normalized_charge_rate_to_raw(&snap, 0), Some(0));
        for percent in (0..=100u8).step_by(2) {
            let raw = normalized_charge_rate_to_raw(&snap, percent).unwrap();
            assert!(raw <= 50, "{percent}% exceeds HR 111's 0-50 range");
            assert_eq!(raw_charge_rate_to_normalized(&snap, raw), percent);
            assert!(observed_charge_rate_is_valid(dt, raw));
        }
        assert!(!observed_charge_rate_is_valid(dt, 51));
    }

    /// With the pack size known the same percentages map through capacity, and a
    /// register written then read back reports the percentage that was asked for.
    #[test]
    fn adaptive_rate_conversion_round_trips_through_the_pack_size() {
        let snap = gen1_large_pack_snapshot(50, 50);
        for raw in 0..=27u16 {
            let percent = raw_charge_rate_to_normalized(&snap, raw);
            assert_eq!(
                normalized_charge_rate_to_raw(&snap, percent),
                Some(raw),
                "register {raw} reads as {percent}%"
            );
        }
        assert_eq!(raw_charge_rate_to_normalized(&snap, 50), 100);
        assert_eq!(normalized_charge_rate_to_raw(&snap, 100), Some(50));
    }

    #[test]
    fn adaptive_preferred_captures_baseline_and_writes_limit() {
        let snap = adaptive_snapshot(50, 50);
        let mut state = AdaptiveChargeState::Inactive;
        let mut saved = None;
        let first = check_adaptive_charge(
            &snap,
            &adaptive_config(),
            true,
            &mut state,
            &mut saved,
            9 * 60,
        );
        assert!(first.write.is_none());
        assert_eq!(
            state,
            AdaptiveChargeState::BaselinePending { raw_value: 50 }
        );

        let outcome = check_adaptive_charge(
            &snap,
            &adaptive_config(),
            true,
            &mut state,
            &mut saved,
            9 * 60,
        );

        assert!(matches!(
            state,
            AdaptiveChargeState::Preferred { period: 0, .. }
        ));
        assert_eq!(saved.as_ref().map(|value| value.raw_value), Some(50));
        let write = outcome.write.expect("preferred rate differs from baseline");
        assert_eq!(write.address, HR_BATTERY_CHARGE_LIMIT);
        assert_eq!(write.value, 20);
        assert_eq!(outcome.desired_rate_percent, Some(40));
    }

    /// Issue #346 on the reporter's Gen1 Hybrid: 9.5 kWh behind a 2.6 kW
    /// inverter. The configured percentages are shares of the inverter's maximum,
    /// but HR 111 stores a percentage of battery capacity, so the register has to
    /// be derived through the pack size (GivTCP write.py).
    fn gen1_large_pack_snapshot(soc: u8, raw_rate: u8) -> InverterSnapshot {
        InverterSnapshot {
            soc,
            charge_rate: raw_rate,
            device_type: DeviceType::Gen1Hybrid,
            device_type_code: "1001".to_string(),
            inverter_serial: "CE234".to_string(),
            battery_capacity_kwh: 9.5,
            max_battery_power_w: 2600,
            ..Default::default()
        }
    }

    #[test]
    fn adaptive_preferred_rate_is_a_share_of_the_inverter_maximum_through_the_pack_size() {
        let snap = gen1_large_pack_snapshot(50, 50);
        let mut state = AdaptiveChargeState::Inactive;
        let mut saved = None;
        let config = adaptive_config();
        check_adaptive_charge(&snap, &config, true, &mut state, &mut saved, 9 * 60);
        let outcome = check_adaptive_charge(&snap, &config, true, &mut state, &mut saved, 9 * 60);

        // 40% of 2600 W = 1040 W = 10.9% of 9500 Wh -> register 11 (not 20,
        // which is 20% of capacity = 1900 W).
        let write = outcome.write.expect("preferred rate differs from baseline");
        assert_eq!(write.address, HR_BATTERY_CHARGE_LIMIT);
        assert_eq!(write.value, 11);
        assert_eq!(outcome.desired_rate_percent, Some(40));
    }

    /// The API refuses a partial rate it cannot convert faithfully; Adaptive
    /// Charge must hold off the same way. With the pack size unknown (right after
    /// connect) or implausible (one corrupt HR 55 read) the only available
    /// mapping is the plain halving that limits nothing on a large pack, and
    /// writing it would flip-flop the register once a good read arrives.
    #[test]
    fn adaptive_holds_off_a_partial_rate_while_the_pack_size_is_unknown() {
        let config = adaptive_config();
        for capacity_kwh in [0.0_f32, 3355.0] {
            let mut snap = gen1_large_pack_snapshot(50, 50);
            snap.battery_capacity_kwh = capacity_kwh;
            let mut state = AdaptiveChargeState::Inactive;
            let mut saved = None;
            check_adaptive_charge(&snap, &config, true, &mut state, &mut saved, 9 * 60);
            let outcome =
                check_adaptive_charge(&snap, &config, true, &mut state, &mut saved, 9 * 60);
            assert!(
                outcome.write.is_none(),
                "{capacity_kwh} kWh: must not write the unscaled register"
            );
            assert_eq!(outcome.desired_rate_percent, Some(40));
            assert!(matches!(
                state,
                AdaptiveChargeState::Preferred { period: 0, .. }
            ));

            // Once the pack size is known the preferred rate is applied.
            let known = gen1_large_pack_snapshot(50, 50);
            let outcome =
                check_adaptive_charge(&known, &config, true, &mut state, &mut saved, 9 * 60);
            assert_eq!(
                outcome.write.map(|w| w.value),
                Some(11),
                "{capacity_kwh} kWh"
            );
        }
    }

    #[test]
    fn adaptive_recovery_still_lifts_the_limit_while_the_pack_size_is_unknown() {
        // 100% writes register 50 whatever the pack size, so there is nothing to
        // hold off and a low battery must still be allowed to recover.
        let mut config = adaptive_config();
        config.confirmation_readings = 1;
        let mut snap = gen1_large_pack_snapshot(10, 11);
        snap.battery_capacity_kwh = 0.0;
        let mut state = AdaptiveChargeState::Recovery {
            period: 0,
            high_count: 0,
        };
        let mut saved = Some(crate::settings::AdaptiveChargeSavedLimit {
            inverter_serial: "CE234".to_string(),
            device_type_code: "1001".to_string(),
            register_address: HR_BATTERY_CHARGE_LIMIT,
            raw_value: 30,
        });
        let outcome = check_adaptive_charge(&snap, &config, true, &mut state, &mut saved, 9 * 60);
        assert_eq!(outcome.write.map(|w| w.value), Some(50));
    }

    #[test]
    fn adaptive_recovery_at_100_percent_writes_the_register_maximum() {
        let mut config = adaptive_config();
        config.confirmation_readings = 1;
        let mut state = AdaptiveChargeState::Recovery {
            period: 0,
            high_count: 0,
        };
        let mut saved = Some(crate::settings::AdaptiveChargeSavedLimit {
            inverter_serial: "CE234".to_string(),
            device_type_code: "1001".to_string(),
            register_address: HR_BATTERY_CHARGE_LIMIT,
            raw_value: 30,
        });
        let outcome = check_adaptive_charge(
            &gen1_large_pack_snapshot(10, 11),
            &config,
            true,
            &mut state,
            &mut saved,
            9 * 60,
        );
        let write = outcome.write.expect("recovery lifts the limit");
        assert_eq!(write.value, 50);
        assert_eq!(outcome.desired_rate_percent, Some(100));
    }

    #[test]
    fn adaptive_reports_the_observed_register_as_a_share_of_the_maximum() {
        // Outside a window the outcome reports the user's own register. Register
        // 17 on this pack is 1615 W = 62% of the inverter maximum.
        let config = adaptive_config();
        let mut state = AdaptiveChargeState::Inactive;
        let mut saved = None;
        let snap = gen1_large_pack_snapshot(50, 17);
        check_adaptive_charge(&snap, &config, true, &mut state, &mut saved, 20 * 60);
        let outcome = check_adaptive_charge(&snap, &config, true, &mut state, &mut saved, 20 * 60);
        assert_eq!(outcome.desired_rate_percent, Some(62));
    }

    #[test]
    fn adaptive_baseline_ignores_invalid_rates_and_requires_stability() {
        let config = adaptive_config();
        let mut state = AdaptiveChargeState::Inactive;
        let mut saved = None;

        // Raw 51 and 100 exceed the single-phase register's 0-50 write
        // contract. Raw zero is valid (it maps to a 0% limit) and has its
        // own lifecycle coverage below.
        for raw_rate in [51, 100] {
            let outcome = check_adaptive_charge(
                &adaptive_snapshot(50, raw_rate),
                &config,
                true,
                &mut state,
                &mut saved,
                9 * 60,
            );
            assert!(outcome.write.is_none());
            assert!(
                saved.is_none(),
                "invalid raw rate {raw_rate} must not be saved"
            );
            assert_eq!(state, AdaptiveChargeState::Inactive);
        }

        let first_valid = check_adaptive_charge(
            &adaptive_snapshot(50, 25),
            &config,
            true,
            &mut state,
            &mut saved,
            9 * 60,
        );
        assert!(first_valid.write.is_none());
        assert_eq!(
            state,
            AdaptiveChargeState::BaselinePending { raw_value: 25 }
        );
        assert!(saved.is_none());

        let second_valid = check_adaptive_charge(
            &adaptive_snapshot(50, 25),
            &config,
            true,
            &mut state,
            &mut saved,
            9 * 60,
        );
        assert_eq!(saved.as_ref().map(|value| value.raw_value), Some(25));
        assert!(matches!(
            state,
            AdaptiveChargeState::Preferred { period: 0, .. }
        ));
        assert_eq!(second_valid.write.expect("preferred rate write").value, 20);
    }

    #[test]
    fn adaptive_charge_rate_validity_matches_write_contract() {
        // The single-phase register HR 111 accepts the same 0-50 raw range
        // the encoder validates for SetChargeLimit, including a legitimate
        // zero limit (issue #316).
        assert!(observed_charge_rate_is_valid(DeviceType::Gen3Hybrid, 0));
        assert!(observed_charge_rate_is_valid(DeviceType::Gen3Hybrid, 1));
        assert!(observed_charge_rate_is_valid(DeviceType::Gen3Hybrid, 50));
        assert!(!observed_charge_rate_is_valid(DeviceType::Gen3Hybrid, 51));
        assert!(!observed_charge_rate_is_valid(DeviceType::Gen3Hybrid, 100));
        // Direct-percentage registers keep their stricter 1-100 write
        // contract: zero remains invalid there.
        assert!(!observed_charge_rate_is_valid(DeviceType::ACCoupled, 0));
        assert!(observed_charge_rate_is_valid(DeviceType::ACCoupled, 1));
        assert!(observed_charge_rate_is_valid(DeviceType::ACCoupled, 100));
        assert!(!observed_charge_rate_is_valid(DeviceType::ACCoupled, 101));
        assert!(!observed_charge_rate_is_valid(DeviceType::ThreePhase, 0));
        assert!(observed_charge_rate_is_valid(DeviceType::ThreePhase, 1));
        assert!(observed_charge_rate_is_valid(DeviceType::ThreePhase, 100));
        // Unsupported devices never validate.
        assert!(!observed_charge_rate_is_valid(DeviceType::Gateway, 25));
    }

    #[test]
    fn adaptive_enable_from_zero_limit_captures_zero_baseline() {
        // Issue #316: HEM can legitimately write a zero charge limit. Two
        // stable zero readings must capture a zero baseline and let the
        // configured preferred rate take over instead of stranding the
        // inverter at zero.
        let config = adaptive_config();
        let mut state = AdaptiveChargeState::Inactive;
        let mut saved = None;

        let first = check_adaptive_charge(
            &adaptive_snapshot(50, 0),
            &config,
            true,
            &mut state,
            &mut saved,
            9 * 60,
        );
        assert!(first.write.is_none());
        assert_eq!(state, AdaptiveChargeState::BaselinePending { raw_value: 0 });
        assert!(saved.is_none());

        let second = check_adaptive_charge(
            &adaptive_snapshot(50, 0),
            &config,
            true,
            &mut state,
            &mut saved,
            9 * 60,
        );
        assert_eq!(saved.as_ref().map(|value| value.raw_value), Some(0));
        assert!(matches!(
            state,
            AdaptiveChargeState::Preferred { period: 0, .. }
        ));
        let write = second
            .write
            .expect("preferred rate must raise the zero limit");
        assert_eq!(write.address, HR_BATTERY_CHARGE_LIMIT);
        assert_eq!(write.value, 20);
        assert_eq!(second.desired_rate_percent, Some(40));
    }

    #[test]
    fn adaptive_zero_preferred_rate_recovers_on_low_soc() {
        // A configured 0% preferred rate writes raw zero on HR 111. The
        // zero readback must not be rejected, so the low-SOC confirmations
        // still advance and the recovery rate is applied (issue #316).
        let mut config = adaptive_config();
        config.periods[0].preferred_rate_percent = 0;
        let mut state = AdaptiveChargeState::Preferred {
            period: 0,
            low_count: 0,
        };
        let mut saved = Some(crate::settings::AdaptiveChargeSavedLimit {
            inverter_serial: "CE234".to_string(),
            device_type_code: "2001".to_string(),
            register_address: HR_BATTERY_CHARGE_LIMIT,
            raw_value: 25,
        });

        let settled = check_adaptive_charge(
            &adaptive_snapshot(50, 0),
            &config,
            true,
            &mut state,
            &mut saved,
            9 * 60,
        );
        assert!(
            settled.write.is_none(),
            "observed already matches the 0% rate"
        );
        assert!(matches!(
            state,
            AdaptiveChargeState::Preferred { low_count: 0, .. }
        ));

        let first_low = check_adaptive_charge(
            &adaptive_snapshot(20, 0),
            &config,
            true,
            &mut state,
            &mut saved,
            9 * 60,
        );
        assert!(first_low.write.is_none());
        assert!(matches!(
            state,
            AdaptiveChargeState::Preferred { low_count: 1, .. }
        ));

        let second_low = check_adaptive_charge(
            &adaptive_snapshot(20, 0),
            &config,
            true,
            &mut state,
            &mut saved,
            9 * 60,
        );
        assert!(matches!(state, AdaptiveChargeState::Recovery { .. }));
        let write = second_low.write.expect("recovery rate must be written");
        assert_eq!(write.value, 50);
        assert_eq!(second_low.desired_rate_percent, Some(100));
    }

    #[test]
    fn adaptive_zero_observed_with_existing_baseline_still_acts() {
        // Ownership already established with a nonzero baseline; an
        // observed zero inside the window must still drive the preferred
        // write and SOC recovery rather than bypassing evaluation
        // (issue #316).
        let config = adaptive_config();
        let mut state = AdaptiveChargeState::Preferred {
            period: 0,
            low_count: 0,
        };
        let mut saved = Some(crate::settings::AdaptiveChargeSavedLimit {
            inverter_serial: "CE234".to_string(),
            device_type_code: "2001".to_string(),
            register_address: HR_BATTERY_CHARGE_LIMIT,
            raw_value: 25,
        });

        let preferred = check_adaptive_charge(
            &adaptive_snapshot(50, 0),
            &config,
            true,
            &mut state,
            &mut saved,
            9 * 60,
        );
        let write = preferred
            .write
            .expect("zero limit must be raised to the preferred rate");
        assert_eq!(write.address, HR_BATTERY_CHARGE_LIMIT);
        assert_eq!(write.value, 20);
        assert_eq!(preferred.desired_rate_percent, Some(40));

        // The register is still stuck at zero, so the preferred write
        // retries while the low-SOC confirmation counter advances.
        let first_low = check_adaptive_charge(
            &adaptive_snapshot(20, 0),
            &config,
            true,
            &mut state,
            &mut saved,
            9 * 60,
        );
        assert_eq!(
            first_low
                .write
                .expect("preferred rate retries while stuck at zero")
                .value,
            20
        );
        assert!(matches!(
            state,
            AdaptiveChargeState::Preferred { low_count: 1, .. }
        ));

        let second_low = check_adaptive_charge(
            &adaptive_snapshot(20, 0),
            &config,
            true,
            &mut state,
            &mut saved,
            9 * 60,
        );
        assert!(matches!(state, AdaptiveChargeState::Recovery { .. }));
        assert_eq!(
            second_low
                .write
                .expect("recovery rate must be written")
                .value,
            50
        );
    }

    #[test]
    fn adaptive_disable_restores_zero_baseline_after_readback() {
        // A captured zero baseline is a valid restoration target: disable
        // must write raw zero back and only clear the baseline once the
        // readback matches (issue #316).
        let config = adaptive_config();
        let mut state = AdaptiveChargeState::Preferred {
            period: 0,
            low_count: 0,
        };
        let mut saved = Some(crate::settings::AdaptiveChargeSavedLimit {
            inverter_serial: "CE234".to_string(),
            device_type_code: "2001".to_string(),
            register_address: HR_BATTERY_CHARGE_LIMIT,
            raw_value: 0,
        });

        let restoring = check_adaptive_charge(
            &adaptive_snapshot(50, 20),
            &config,
            false,
            &mut state,
            &mut saved,
            9 * 60,
        );
        assert_eq!(
            restoring
                .write
                .expect("zero baseline must be restored")
                .value,
            0
        );
        assert_eq!(state, AdaptiveChargeState::Restoring);
        assert!(saved.is_some(), "baseline kept until readback confirms");

        let confirmed = check_adaptive_charge(
            &adaptive_snapshot(50, 0),
            &config,
            false,
            &mut state,
            &mut saved,
            9 * 60,
        );
        assert!(confirmed.write.is_none());
        assert!(saved.is_none());
        assert_eq!(state, AdaptiveChargeState::Inactive);
    }

    #[test]
    fn adaptive_outside_window_restores_zero_baseline() {
        // Leaving an Adaptive-owned window must restore a zero baseline and
        // settle in OutsideWindow once the readback confirms it (issue #316).
        let config = adaptive_config();
        let mut state = AdaptiveChargeState::Preferred {
            period: 0,
            low_count: 0,
        };
        let mut saved = Some(crate::settings::AdaptiveChargeSavedLimit {
            inverter_serial: "CE234".to_string(),
            device_type_code: "2001".to_string(),
            register_address: HR_BATTERY_CHARGE_LIMIT,
            raw_value: 0,
        });

        let outside = check_adaptive_charge(
            &adaptive_snapshot(50, 20),
            &config,
            true,
            &mut state,
            &mut saved,
            18 * 60,
        );
        assert_eq!(
            outside.write.expect("zero baseline must be restored").value,
            0
        );
        assert_eq!(state, AdaptiveChargeState::Restoring);

        let confirmed = check_adaptive_charge(
            &adaptive_snapshot(50, 0),
            &config,
            true,
            &mut state,
            &mut saved,
            18 * 60,
        );
        assert!(confirmed.write.is_none());
        assert_eq!(confirmed.desired_rate_percent, Some(0));
        assert_eq!(state, AdaptiveChargeState::OutsideWindow);
    }

    #[test]
    fn adaptive_rejects_unsupported_devices_and_foreign_baselines() {
        // Gateway has no controllable charge-limit register.
        let mut state = AdaptiveChargeState::Inactive;
        let mut saved = None;
        let gateway = InverterSnapshot {
            device_type: DeviceType::Gateway,
            ..adaptive_snapshot(50, 20)
        };
        let outcome = check_adaptive_charge(
            &gateway,
            &adaptive_config(),
            true,
            &mut state,
            &mut saved,
            9 * 60,
        );
        assert!(outcome.write.is_none());
        assert!(matches!(state, AdaptiveChargeState::Error { .. }));
        assert!(saved.is_none());

        // A baseline captured on another inverter must never be restored.
        let mut state = AdaptiveChargeState::Inactive;
        let mut saved = Some(crate::settings::AdaptiveChargeSavedLimit {
            inverter_serial: "OTHER99".to_string(),
            device_type_code: "2001".to_string(),
            register_address: HR_BATTERY_CHARGE_LIMIT,
            raw_value: 30,
        });
        let outcome = check_adaptive_charge(
            &adaptive_snapshot(50, 30),
            &adaptive_config(),
            false,
            &mut state,
            &mut saved,
            9 * 60,
        );
        assert!(outcome.write.is_none());
        assert!(matches!(state, AdaptiveChargeState::Error { .. }));
        assert!(saved.is_some(), "foreign baseline is not consumed");
    }

    #[test]
    fn adaptive_low_soc_uses_confirmation_before_recovery() {
        let config = adaptive_config();
        let mut state = AdaptiveChargeState::Preferred {
            period: 0,
            low_count: 0,
        };
        let mut saved = Some(crate::settings::AdaptiveChargeSavedLimit {
            inverter_serial: "CE234".to_string(),
            device_type_code: "2001".to_string(),
            register_address: HR_BATTERY_CHARGE_LIMIT,
            raw_value: 50,
        });
        let low = adaptive_snapshot(30, 20);

        let first = check_adaptive_charge(&low, &config, true, &mut state, &mut saved, 9 * 60);
        assert!(matches!(
            state,
            AdaptiveChargeState::Preferred { low_count: 1, .. }
        ));
        assert_eq!(first.desired_rate_percent, Some(40));

        let second = check_adaptive_charge(&low, &config, true, &mut state, &mut saved, 9 * 60);
        assert!(matches!(state, AdaptiveChargeState::Recovery { .. }));
        assert_eq!(second.desired_rate_percent, Some(100));
        assert_eq!(second.write.expect("recovery raises limit").value, 50);
    }

    #[test]
    fn adaptive_recovery_hysteresis_requires_recovery_confirmation() {
        let config = adaptive_config();
        let mut state = AdaptiveChargeState::Recovery {
            period: 0,
            high_count: 0,
        };
        let mut saved = Some(crate::settings::AdaptiveChargeSavedLimit {
            inverter_serial: "CE234".to_string(),
            device_type_code: "2001".to_string(),
            register_address: HR_BATTERY_CHARGE_LIMIT,
            raw_value: 50,
        });

        let middle = adaptive_snapshot(35, 50);
        let outcome = check_adaptive_charge(&middle, &config, true, &mut state, &mut saved, 9 * 60);
        assert!(matches!(
            state,
            AdaptiveChargeState::Recovery { high_count: 0, .. }
        ));
        assert!(outcome.write.is_none());

        let high = adaptive_snapshot(40, 50);
        let _ = check_adaptive_charge(&high, &config, true, &mut state, &mut saved, 9 * 60);
        assert!(matches!(
            state,
            AdaptiveChargeState::Recovery { high_count: 1, .. }
        ));
        let second = check_adaptive_charge(&high, &config, true, &mut state, &mut saved, 9 * 60);
        assert!(matches!(state, AdaptiveChargeState::Preferred { .. }));
        assert_eq!(second.write.expect("preferred rate restored").value, 20);
    }

    #[test]
    fn adaptive_outside_window_and_disable_restore_baseline() {
        let config = adaptive_config();
        let mut state = AdaptiveChargeState::Recovery {
            period: 0,
            high_count: 0,
        };
        let mut saved = Some(crate::settings::AdaptiveChargeSavedLimit {
            inverter_serial: "CE234".to_string(),
            device_type_code: "2001".to_string(),
            register_address: HR_BATTERY_CHARGE_LIMIT,
            raw_value: 35,
        });
        let snap = adaptive_snapshot(50, 50);

        let outside = check_adaptive_charge(&snap, &config, true, &mut state, &mut saved, 18 * 60);
        assert_eq!(outside.write.expect("outside restores baseline").value, 35);
        assert_eq!(state, AdaptiveChargeState::Restoring);

        let restored = adaptive_snapshot(50, 35);
        let confirmed =
            check_adaptive_charge(&restored, &config, true, &mut state, &mut saved, 18 * 60);
        assert!(confirmed.write.is_none());
        assert_eq!(state, AdaptiveChargeState::OutsideWindow);

        let disabled =
            check_adaptive_charge(&restored, &config, false, &mut state, &mut saved, 18 * 60);
        assert!(disabled.write.is_none());
        assert!(saved.is_none());
        assert_eq!(state, AdaptiveChargeState::Inactive);
    }

    #[test]
    fn adaptive_releases_outside_window_ownership_after_confirmation() {
        let config = adaptive_config();
        let mut state = AdaptiveChargeState::Preferred {
            period: 0,
            low_count: 0,
        };
        let mut saved = Some(crate::settings::AdaptiveChargeSavedLimit {
            inverter_serial: "CE234".to_string(),
            device_type_code: "2001".to_string(),
            register_address: HR_BATTERY_CHARGE_LIMIT,
            raw_value: 35,
        });

        // Leaving an Adaptive-owned window may restore the captured baseline
        // once, but this is a pending transition until readback confirms it.
        let transition = check_adaptive_charge(
            &adaptive_snapshot(50, 50),
            &config,
            true,
            &mut state,
            &mut saved,
            18 * 60,
        );
        assert_eq!(transition.write.expect("one transition restore").value, 35);
        assert_eq!(state, AdaptiveChargeState::Restoring);

        let confirmed = check_adaptive_charge(
            &adaptive_snapshot(50, 35),
            &config,
            true,
            &mut state,
            &mut saved,
            18 * 60,
        );
        assert!(confirmed.write.is_none());
        assert_eq!(state, AdaptiveChargeState::OutsideWindow);

        // A later manual edit outside the window becomes the new baseline;
        // Adaptive must not reassert the stale 35% value every poll.
        let manual = check_adaptive_charge(
            &adaptive_snapshot(50, 41),
            &config,
            true,
            &mut state,
            &mut saved,
            18 * 60,
        );
        assert!(manual.write.is_none());
        assert_eq!(saved.as_ref().map(|value| value.raw_value), Some(41));
        assert_eq!(state, AdaptiveChargeState::OutsideWindow);

        let repeated = check_adaptive_charge(
            &adaptive_snapshot(50, 41),
            &config,
            true,
            &mut state,
            &mut saved,
            18 * 60,
        );
        assert!(repeated.write.is_none());
        assert_eq!(saved.as_ref().map(|value| value.raw_value), Some(41));
    }

    #[test]
    fn adaptive_auto_winter_restores_baseline_then_suspends() {
        let config = adaptive_config();
        let mut state = AdaptiveChargeState::Preferred {
            period: 0,
            low_count: 0,
        };
        let mut saved = Some(crate::settings::AdaptiveChargeSavedLimit {
            inverter_serial: "CE234".to_string(),
            device_type_code: "2001".to_string(),
            register_address: HR_BATTERY_CHARGE_LIMIT,
            raw_value: 45,
        });
        let mut snap = adaptive_snapshot(50, 20);
        snap.auto_winter_active = true;

        let outcome = check_adaptive_charge(&snap, &config, true, &mut state, &mut saved, 9 * 60);
        assert_eq!(outcome.write.expect("winter restores baseline").value, 45);
        assert_eq!(
            state,
            AdaptiveChargeState::SuspendedAutoWinter {
                restore_pending: true
            }
        );

        snap.charge_rate = 45;
        let confirmed = check_adaptive_charge(&snap, &config, true, &mut state, &mut saved, 9 * 60);
        assert!(confirmed.write.is_none());
        assert_eq!(
            state,
            AdaptiveChargeState::SuspendedAutoWinter {
                restore_pending: false
            }
        );
    }

    // -----------------------------------------------------------------
    // Inverter temperature limiter
    // -----------------------------------------------------------------

    fn temperature_config() -> TemperatureLimiterConfig {
        TemperatureLimiterConfig {
            enabled: true,
            high_threshold: 60.0,
            recovery_threshold: 55.0,
            confirmation_readings: 2,
        }
    }

    #[test]
    fn temperature_limiter_validates_hysteresis_and_confirmation_bounds() {
        assert!(temperature_config().validate().is_ok());
        let mut invalid = temperature_config();
        invalid.recovery_threshold = 60.0;
        assert!(invalid.validate().is_err());
        invalid = temperature_config();
        invalid.confirmation_readings = 0;
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn temperature_limiter_overrides_timed_export_and_recovers_to_eco() {
        let mut state = TemperatureLimiterState::Idle;
        let mut saved = None;
        let hot = InverterSnapshot {
            battery_mode: BatteryMode::TimedExport,
            battery_reserve: 23,
            soc: 40,
            inverter_temperature: 62.0,
            device_type: DeviceType::Gen3Hybrid,
            ..Default::default()
        };

        assert!(check_temperature_limiter(
            &hot,
            &temperature_config(),
            &mut state,
            &mut saved,
            false,
        )
        .is_none());
        let pause_writes =
            check_temperature_limiter(&hot, &temperature_config(), &mut state, &mut saved, false)
                .expect("second hot reading pauses");
        assert_eq!(state, TemperatureLimiterState::Paused);
        assert_eq!(saved, Some(LoadLimiterSaved { reserve: 23 }));
        assert!(pause_writes
            .iter()
            .any(|write| write.address == HR_BATTERY_POWER_MODE && write.value == 1));
        // The reserve fallback holds the SOC, never 100 (issue #529, phase 3).
        assert!(pause_writes
            .iter()
            .any(|write| write.address == HR_BATTERY_SOC_RESERVE && write.value == 40));

        let cool = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            battery_power_mode: 1,
            battery_reserve: 40,
            soc: 40,
            inverter_temperature: 54.0,
            device_type: DeviceType::Gen3Hybrid,
            ..Default::default()
        };
        assert!(check_temperature_limiter(
            &cool,
            &temperature_config(),
            &mut state,
            &mut saved,
            false,
        )
        .is_none());
        let restore_writes =
            check_temperature_limiter(&cool, &temperature_config(), &mut state, &mut saved, false)
                .expect("second cool reading restores");
        assert_eq!(state, TemperatureLimiterState::PausedFromRestart);
        assert_eq!(saved, Some(LoadLimiterSaved { reserve: 23 }));
        assert!(restore_writes
            .iter()
            .any(|write| write.address == HR_BATTERY_SOC_RESERVE && write.value == 23));

        let restored = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            battery_power_mode: 1,
            battery_reserve: 23,
            soc: 40,
            inverter_temperature: 54.0,
            device_type: DeviceType::Gen3Hybrid,
            ..Default::default()
        };
        assert!(check_temperature_limiter(
            &restored,
            &temperature_config(),
            &mut state,
            &mut saved,
            false,
        )
        .is_none());
        assert_eq!(state, TemperatureLimiterState::Idle);
        assert!(saved.is_none());
    }

    #[test]
    fn temperature_limiter_does_not_restore_while_load_limiter_owns_pause() {
        let cool = InverterSnapshot {
            battery_mode: BatteryMode::EcoPaused,
            inverter_temperature: 54.0,
            device_type: DeviceType::Gen3Hybrid,
            ..Default::default()
        };
        let mut state = TemperatureLimiterState::CoolingPending { consecutive: 1 };
        let mut saved = Some(LoadLimiterSaved { reserve: 19 });
        let writes =
            check_temperature_limiter(&cool, &temperature_config(), &mut state, &mut saved, true);
        assert!(writes.is_none());
        assert_eq!(state, TemperatureLimiterState::Idle);
        assert_eq!(saved, Some(LoadLimiterSaved { reserve: 19 }));
    }

    #[test]
    fn temperature_limiter_reasserts_confirmed_pause_each_poll() {
        let hot_paused = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            battery_power_mode: 1,
            battery_reserve: 45,
            soc: 45,
            inverter_temperature: 61.0,
            device_type: DeviceType::Gen3Hybrid,
            ..Default::default()
        };
        let mut state = TemperatureLimiterState::Paused;
        let mut saved = Some(LoadLimiterSaved { reserve: 17 });

        let writes = check_temperature_limiter_after_automation(
            &hot_paused,
            &temperature_config(),
            &mut state,
            &mut saved,
            true,
            true,
        )
        .expect("thermal pause is reasserted after other automation");

        assert_eq!(state, TemperatureLimiterState::Paused);
        assert!(writes
            .iter()
            .any(|write| write.address == HR_BATTERY_SOC_RESERVE && write.value == 45));
    }

    #[test]
    fn temperature_limiter_restart_reasserts_hot_pause_and_retries_cool_restore() {
        let mut saved = Some(LoadLimiterSaved { reserve: 17 });
        let hot = InverterSnapshot {
            battery_mode: BatteryMode::TimedExport,
            inverter_temperature: 61.0,
            battery_reserve: 17,
            soc: 30,
            device_type: DeviceType::Gen3Hybrid,
            ..Default::default()
        };
        let mut state = TemperatureLimiterState::PausedFromRestart;
        let writes =
            check_temperature_limiter(&hot, &temperature_config(), &mut state, &mut saved, false)
                .expect("hot restart reasserts pause");
        assert_eq!(state, TemperatureLimiterState::Paused);
        assert!(writes
            .iter()
            .any(|write| write.address == HR_BATTERY_SOC_RESERVE && write.value == 30));

        let cool = InverterSnapshot {
            battery_mode: BatteryMode::EcoPaused,
            inverter_temperature: 50.0,
            device_type: DeviceType::Gen3Hybrid,
            ..Default::default()
        };
        state = TemperatureLimiterState::PausedFromRestart;
        let writes =
            check_temperature_limiter(&cool, &temperature_config(), &mut state, &mut saved, false)
                .expect("cool restart retries restore");
        assert_eq!(state, TemperatureLimiterState::PausedFromRestart);
        assert!(writes
            .iter()
            .any(|write| write.address == HR_BATTERY_SOC_RESERVE && write.value == 17));
    }

    #[test]
    fn temperature_limiter_uses_three_phase_pause_registers() {
        let hot = InverterSnapshot {
            inverter_temperature: 65.0,
            battery_reserve: 20,
            soc: 55,
            device_type: DeviceType::ThreePhase,
            ..Default::default()
        };
        let config = TemperatureLimiterConfig {
            confirmation_readings: 1,
            ..temperature_config()
        };
        let mut state = TemperatureLimiterState::Idle;
        let mut saved = None;
        let writes = check_temperature_limiter(&hot, &config, &mut state, &mut saved, false)
            .expect("hot three-phase inverter pauses");
        assert!(writes
            .iter()
            .any(|write| { write.address == HR_3PH_FORCE_DISCHARGE_ENABLE && write.value == 0 }));
        assert!(writes
            .iter()
            .any(|write| { write.address == HR_3PH_BATTERY_SOC_RESERVE && write.value == 55 }));
        assert!(!writes
            .iter()
            .any(|write| write.address == HR_BATTERY_SOC_RESERVE));
    }

    #[test]
    fn temperature_limiter_ignores_non_finite_reading() {
        let snapshot = InverterSnapshot {
            inverter_temperature: f32::NAN,
            ..Default::default()
        };
        let mut state = TemperatureLimiterState::Idle;
        let mut saved = None;
        assert!(check_temperature_limiter(
            &snapshot,
            &temperature_config(),
            &mut state,
            &mut saved,
            false,
        )
        .is_none());
        assert_eq!(state, TemperatureLimiterState::Idle);
    }

    // -----------------------------------------------------------------
    // check_load_limiter — pure transition logic (always-active window)
    // -----------------------------------------------------------------

    /// `start`/`end` both zero => activation window is always-on, so the
    /// `chrono::Local::now()` check inside `check_load_limiter` is irrelevant.
    fn ll_config(threshold_w: u32, delay_minutes: u32) -> LoadLimiterConfig {
        LoadLimiterConfig {
            enabled: true,
            threshold_w,
            trigger_delay_minutes: delay_minutes,
            start_hour: 0,
            start_minute: 0,
            end_hour: 0,
            end_minute: 0,
        }
    }

    #[test]
    fn load_limiter_disabled_while_paused_restores_eco() {
        let snap = InverterSnapshot {
            battery_mode: BatteryMode::EcoPaused,
            home_power: 999_999,
            ..Default::default()
        };
        let config = LoadLimiterConfig {
            enabled: false,
            ..Default::default()
        };
        let mut state = LoadLimiterState::Paused;
        let mut saved = Some(LoadLimiterSaved { reserve: 20 });

        let writes = check_load_limiter(&snap, &config, &mut state, 60, &mut saved)
            .expect("disabling an active limiter should restore Eco");

        // The baseline stays until the restore reads back (code review, 11
        // Dec, 2nd round, #2).
        assert_eq!(state, LoadLimiterState::PausedFromRestart);
        assert_eq!(saved, Some(LoadLimiterSaved { reserve: 20 }));
        let restored = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            battery_reserve: 20,
            ..Default::default()
        };
        assert!(check_load_limiter(&restored, &config, &mut state, 60, &mut saved).is_none());
        assert_eq!(state, LoadLimiterState::Idle);
        assert!(saved.is_none(), "saved reserve is consumed once restored");
        assert!(writes
            .iter()
            .any(|w| w.address == HR_BATTERY_POWER_MODE && w.value == 1));
        assert!(writes
            .iter()
            .any(|w| w.address == HR_ENABLE_DISCHARGE && w.value == 0));
        assert!(writes
            .iter()
            .any(|w| w.address == HR_BATTERY_SOC_RESERVE && w.value == 20));
    }

    #[test]
    fn load_limiter_disabled_while_pending_writes_nothing() {
        let snap = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            home_power: 999_999,
            ..Default::default()
        };
        let config = LoadLimiterConfig {
            enabled: false,
            ..Default::default()
        };
        let mut state = LoadLimiterState::HighLoadPending { consecutive: 2 };
        let mut saved = None;

        let writes = check_load_limiter(&snap, &config, &mut state, 60, &mut saved);

        assert!(writes.is_none());
        assert_eq!(state, LoadLimiterState::Idle);
    }

    #[test]
    fn load_limiter_is_a_safety_owner_across_modes_and_automation() {
        let config = ll_config(3000, 5);
        let mut state = LoadLimiterState::Idle;
        let mut saved = None;

        // A scheduled/manual discharge mode is still monitored.
        let snap = InverterSnapshot {
            battery_mode: BatteryMode::TimedExport,
            home_power: 9999,
            ..Default::default()
        };
        assert!(check_load_limiter(&snap, &config, &mut state, 60, &mut saved).is_none());
        assert!(matches!(state, LoadLimiterState::HighLoadPending { .. }));

        // Another automation does not suppress a safety pause either.
        state = LoadLimiterState::Idle;
        let snap = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            home_power: 9999,
            auto_winter_active: true,
            ..Default::default()
        };
        for _ in 0..4 {
            assert!(check_load_limiter(&snap, &config, &mut state, 60, &mut saved).is_none());
        }
        let writes = check_load_limiter(&snap, &config, &mut state, 60, &mut saved)
            .expect("safety limiter should pause after confirmation");
        assert!(writes
            .iter()
            .any(|w| w.address == HR_BATTERY_POWER_MODE && w.value == 1));
        assert!(writes
            .iter()
            .any(|w| w.address == HR_ENABLE_DISCHARGE && w.value == 0));
    }

    #[test]
    fn load_limiter_counts_high_load_then_pauses() {
        let config = ll_config(3000, 5);
        let mut state = LoadLimiterState::Idle;
        let mut saved = None;
        // 5-minute delay at a 1-minute poll => debounce_count = 5.
        let high = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            home_power: 4000,
            battery_reserve: 20,
            soc: 37,
            ..Default::default()
        };

        // First 4 high-load polls: pending, no writes.
        for _ in 0..4 {
            assert!(check_load_limiter(&high, &config, &mut state, 60, &mut saved).is_none());
            assert!(matches!(state, LoadLimiterState::HighLoadPending { .. }));
        }
        // 5th: transition to Paused with the current-SOC fallback.
        let writes =
            check_load_limiter(&high, &config, &mut state, 60, &mut saved).expect("pauses");
        assert_eq!(state, LoadLimiterState::Paused);
        // Should have saved the original reserve (20) before pausing.
        assert_eq!(saved, Some(LoadLimiterSaved { reserve: 20 }));
        assert!(writes
            .iter()
            .any(|w| w.address == HR_BATTERY_SOC_RESERVE && w.value == 37));
        assert!(
            !writes
                .iter()
                .any(|w| w.address == HR_BATTERY_SOC_RESERVE && w.value == 100),
            "a fallback pause never has a charge target to chase"
        );
        assert!(writes
            .iter()
            .any(|w| w.address == HR_ENABLE_DISCHARGE && w.value == 0));
    }

    #[test]
    fn the_current_soc_fallback_does_not_reassert_its_own_pause() {
        // The fallback writes the current SOC, so BatteryMode stays Eco. The
        // limiter must not mistake that for a lost pause and rewrite every
        // poll; self-use with discharge disabled is the applied state.
        let mut state = LoadLimiterState::Paused;
        let mut saved = Some(LoadLimiterSaved { reserve: 20 });
        let held = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            battery_power_mode: 1,
            enable_discharge: false,
            battery_reserve: 37,
            soc: 37,
            home_power: 4000,
            ..Default::default()
        };
        assert!(
            check_load_limiter(&held, &ll_config(3000, 5), &mut state, 60, &mut saved).is_none()
        );
        assert_eq!(state, LoadLimiterState::Paused);
        assert_eq!(saved, Some(LoadLimiterSaved { reserve: 20 }));
    }

    #[test]
    fn load_limiter_restores_eco_when_load_drops_for_full_delay() {
        let config = ll_config(3000, 3);
        let mut state = LoadLimiterState::Paused;
        // Pre-seed saved reserve (as if it was captured when the limiter
        // paused discharge).
        let mut saved = Some(LoadLimiterSaved { reserve: 20 });
        let low = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            home_power: 1000,
            ..Default::default()
        };

        // First two low-load polls while Paused: LowLoadPending, no writes.
        for _ in 0..2 {
            assert!(check_load_limiter(&low, &config, &mut state, 60, &mut saved).is_none());
            assert!(matches!(state, LoadLimiterState::LowLoadPending { .. }));
        }
        // 3rd: restore Eco with the saved reserve (20), not hardcoded 4.
        let writes =
            check_load_limiter(&low, &config, &mut state, 60, &mut saved).expect("restores");
        assert!(writes
            .iter()
            .any(|w| w.address == HR_BATTERY_SOC_RESERVE && w.value == 20));
        assert!(writes
            .iter()
            .any(|w| w.address == HR_BATTERY_POWER_MODE && w.value == 1));
        // Kept until the restore reads back, then consumed.
        assert_eq!(state, LoadLimiterState::PausedFromRestart);
        assert_eq!(saved, Some(LoadLimiterSaved { reserve: 20 }));
        let restored = InverterSnapshot {
            battery_reserve: 20,
            ..low.clone()
        };
        assert!(check_load_limiter(&restored, &config, &mut state, 60, &mut saved).is_none());
        assert_eq!(state, LoadLimiterState::Idle);
        assert!(saved.is_none(), "saved must be consumed once restored");
    }

    #[test]
    fn load_limiter_post_crash_restores_immediately_if_load_already_low() {
        let config = ll_config(3000, 10);
        let mut state = LoadLimiterState::PausedFromRestart;
        let mut saved = None;
        let low = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            home_power: 500,
            ..Default::default()
        };

        // Battery is already in Eco mode (writes from a previous poll
        // succeeded) — transition to Idle without sending writes.
        let writes = check_load_limiter(&low, &config, &mut state, 60, &mut saved);
        assert!(writes.is_none(), "no writes needed when already in Eco");
        assert_eq!(state, LoadLimiterState::Idle);
    }

    #[test]
    fn load_limiter_post_crash_retries_restore_when_still_in_eco_paused() {
        let config = ll_config(3000, 10);
        let mut state = LoadLimiterState::PausedFromRestart;
        let mut saved = Some(LoadLimiterSaved { reserve: 20 });
        let low = InverterSnapshot {
            battery_mode: BatteryMode::EcoPaused,
            home_power: 500,
            ..Default::default()
        };

        // Battery is still in EcoPaused mode (writes from a previous poll
        // failed or haven't been sent yet) — return restore writes but stay
        // in PausedFromRestart so a failed write is retried on the next poll.
        let writes = check_load_limiter(&low, &config, &mut state, 60, &mut saved)
            .expect("restore writes returned");
        assert_eq!(
            state,
            LoadLimiterState::PausedFromRestart,
            "must stay in PausedFromRestart until writes are confirmed"
        );
        // Should restore the saved reserve (20), not hardcoded 4.
        assert!(writes
            .iter()
            .any(|w| w.address == HR_BATTERY_SOC_RESERVE && w.value == 20));
        assert!(writes
            .iter()
            .any(|w| w.address == HR_BATTERY_POWER_MODE && w.value == 1));
        assert!(writes
            .iter()
            .any(|w| w.address == HR_ENABLE_DISCHARGE && w.value == 0));

        // Simulate next poll: writes succeeded, battery now in Eco mode.
        let restored = InverterSnapshot {
            battery_reserve: 20,
            battery_mode: BatteryMode::Eco,
            home_power: 500,
            ..Default::default()
        };
        let writes = check_load_limiter(&restored, &config, &mut state, 60, &mut saved);
        assert!(writes.is_none(), "no writes needed after restore confirmed");
        assert_eq!(state, LoadLimiterState::Idle);
    }

    #[test]
    fn load_limiter_post_crash_load_still_high_transitions_to_paused() {
        let config = ll_config(3000, 10);
        let mut state = LoadLimiterState::PausedFromRestart;
        let mut saved = Some(LoadLimiterSaved { reserve: 20 });
        let high = InverterSnapshot {
            battery_mode: BatteryMode::EcoPaused,
            home_power: 5000,
            ..Default::default()
        };

        // Load still above threshold after restart — transition to normal Paused.
        let writes = check_load_limiter(&high, &config, &mut state, 60, &mut saved);
        assert!(writes.is_none(), "no writes when load still high");
        assert_eq!(state, LoadLimiterState::Paused);
        // Saved reserve must be preserved for when the load eventually drops.
        assert_eq!(saved, Some(LoadLimiterSaved { reserve: 20 }));
    }

    #[test]
    fn load_limiter_post_crash_falls_back_to_reserve_4_when_no_saved_value() {
        let config = ll_config(3000, 10);
        let mut state = LoadLimiterState::PausedFromRestart;
        let mut saved = None;
        let low = InverterSnapshot {
            battery_mode: BatteryMode::EcoPaused,
            home_power: 500,
            ..Default::default()
        };

        // No saved reserve — should fall back to 4.
        let writes = check_load_limiter(&low, &config, &mut state, 60, &mut saved)
            .expect("restore writes returned");
        assert_eq!(
            state,
            LoadLimiterState::PausedFromRestart,
            "must stay in PausedFromRestart until writes confirmed"
        );
        assert!(writes
            .iter()
            .any(|w| w.address == HR_BATTERY_SOC_RESERVE && w.value == 4));
    }

    #[test]
    fn load_limiter_low_load_pending_falls_back_to_reserve_4_when_no_saved_value() {
        let config = ll_config(3000, 1);
        let mut state = LoadLimiterState::Paused;
        let mut saved = None;
        let low = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            home_power: 1000,
            ..Default::default()
        };

        // One poll with load below threshold: LowLoadPending.
        assert!(check_load_limiter(&low, &config, &mut state, 60, &mut saved).is_none());
        assert!(matches!(
            state,
            LoadLimiterState::LowLoadPending { consecutive: 1 }
        ));

        // Second poll: restore with fallback reserve 4.
        let writes = check_load_limiter(&low, &config, &mut state, 60, &mut saved)
            .expect("restores with fallback 4");
        assert_eq!(state, LoadLimiterState::PausedFromRestart);
        assert!(writes
            .iter()
            .any(|w| w.address == HR_BATTERY_SOC_RESERVE && w.value == 4));
        // Plain Eco reads back: done.
        assert!(check_load_limiter(&low, &config, &mut state, 60, &mut saved).is_none());
        assert_eq!(state, LoadLimiterState::Idle);
    }

    #[test]
    fn load_limiter_high_load_pending_resets_when_load_drops() {
        let config = ll_config(3000, 5);
        let mut state = LoadLimiterState::HighLoadPending { consecutive: 3 };
        let mut saved = None;
        let low = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            home_power: 1000,
            ..Default::default()
        };

        // Load dropped below threshold — reset to Idle.
        let writes = check_load_limiter(&low, &config, &mut state, 60, &mut saved);
        assert!(writes.is_none());
        assert_eq!(state, LoadLimiterState::Idle);
    }

    #[test]
    fn load_limiter_recovery_does_not_restore_while_temperature_limiter_is_active() {
        let config = ll_config(3000, 3);
        let mut state = LoadLimiterState::LowLoadPending { consecutive: 2 };
        let mut saved = Some(LoadLimiterSaved { reserve: 20 });
        let low = InverterSnapshot {
            battery_mode: BatteryMode::EcoPaused,
            home_power: 1000,
            device_type: DeviceType::Gen3Hybrid,
            ..Default::default()
        };

        let writes =
            check_load_limiter_with_other_pause(&low, &config, &mut state, 60, &mut saved, true);
        assert!(writes.is_none());
        assert_eq!(state, LoadLimiterState::Idle);
        assert_eq!(saved, Some(LoadLimiterSaved { reserve: 20 }));
    }

    #[test]
    fn load_limiter_low_load_pending_goes_back_to_paused_when_load_rises() {
        let config = ll_config(3000, 5);
        let mut state = LoadLimiterState::LowLoadPending { consecutive: 2 };
        let mut saved = Some(LoadLimiterSaved { reserve: 20 });
        let high = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            home_power: 5000,
            ..Default::default()
        };

        // Load rose above threshold — go back to Paused.
        let writes = check_load_limiter(&high, &config, &mut state, 60, &mut saved);
        assert!(writes.is_none());
        assert_eq!(state, LoadLimiterState::Paused);
        // Saved reserve must be preserved.
        assert_eq!(saved, Some(LoadLimiterSaved { reserve: 20 }));
    }

    #[test]
    fn load_limiter_reasserts_pause_after_external_mode_change() {
        let config = ll_config(3000, 5);
        let mut state = LoadLimiterState::Paused;
        let mut saved = Some(LoadLimiterSaved { reserve: 20 });
        let snap = InverterSnapshot {
            battery_mode: BatteryMode::TimedExport,
            battery_power_mode: 0,
            enable_discharge: true,
            home_power: 5000,
            ..Default::default()
        };

        // Battery mode changed externally while load is still high — the
        // safety owner must restore Eco Paused rather than yielding.
        let writes = check_load_limiter(&snap, &config, &mut state, 60, &mut saved)
            .expect("safety pause should be reasserted");
        assert_eq!(state, LoadLimiterState::Paused);
        assert!(writes
            .iter()
            .any(|w| w.address == HR_BATTERY_POWER_MODE && w.value == 1));
        assert!(writes
            .iter()
            .any(|w| w.address == HR_ENABLE_DISCHARGE && w.value == 0));
    }

    #[test]
    fn load_limiter_reasserts_pause_after_restart_mode_change() {
        let config = ll_config(3000, 5);
        let mut state = LoadLimiterState::PausedFromRestart;
        let mut saved = Some(LoadLimiterSaved { reserve: 20 });
        let snap = InverterSnapshot {
            battery_mode: BatteryMode::TimedExport,
            battery_power_mode: 0,
            enable_discharge: true,
            home_power: 5000,
            ..Default::default()
        };

        // Battery mode changed externally while in PausedFromRestart — keep
        // the safety pause in force while load remains high.
        let writes = check_load_limiter(&snap, &config, &mut state, 60, &mut saved)
            .expect("safety pause should be reasserted");
        assert_eq!(state, LoadLimiterState::Paused);
        assert!(writes
            .iter()
            .any(|w| w.address == HR_BATTERY_POWER_MODE && w.value == 1));
        assert!(writes
            .iter()
            .any(|w| w.address == HR_ENABLE_DISCHARGE && w.value == 0));
    }

    #[test]
    fn a_restart_mid_fallback_pause_waits_for_the_saved_reserve() {
        // The fallback writes the current SOC (37), so the registers decode as
        // Eco; a restart must not call that restored before the user's 20%
        // comes back.
        let config = ll_config(3000, 5);
        let mut state = LoadLimiterState::PausedFromRestart;
        let mut saved = Some(LoadLimiterSaved { reserve: 20 });
        let held = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            battery_power_mode: 1,
            enable_discharge: false,
            battery_reserve: 37,
            soc: 37,
            home_power: 1000,
            ..Default::default()
        };
        let writes = check_load_limiter(&held, &config, &mut state, 60, &mut saved)
            .expect("the fallback pause is still holding the raised reserve");
        assert!(writes
            .iter()
            .any(|write| write.address == HR_BATTERY_SOC_RESERVE && write.value == 20));
        assert_eq!(state, LoadLimiterState::PausedFromRestart);
    }

    #[test]
    fn load_limiter_active_state_includes_recovery_delay() {
        assert!(LoadLimiterState::Paused.is_actively_pausing());
        assert!(LoadLimiterState::PausedFromRestart.is_actively_pausing());
        assert!(LoadLimiterState::LowLoadPending { consecutive: 2 }.is_actively_pausing());
        assert!(!LoadLimiterState::Idle.is_actively_pausing());
        assert!(!LoadLimiterState::HighLoadPending { consecutive: 2 }.is_actively_pausing());
    }

    #[test]
    fn load_limiter_outside_window_restores_recovery_with_saved_reserve() {
        let config = LoadLimiterConfig {
            enabled: true,
            threshold_w: 3000,
            trigger_delay_minutes: 5,
            start_hour: 9,
            start_minute: 0,
            end_hour: 17,
            end_minute: 0,
        };
        let mut state = LoadLimiterState::LowLoadPending { consecutive: 2 };
        let mut saved = Some(LoadLimiterSaved { reserve: 20 });
        let snap = InverterSnapshot {
            battery_mode: BatteryMode::EcoPaused,
            home_power: 1000,
            ..Default::default()
        };

        // At 18:00 the battery is still paused during its recovery delay.
        // Leaving the activation window must restore Eco immediately.
        let writes =
            check_load_limiter_at(&snap, &config, &mut state, 60, &mut saved, 18 * 60, false)
                .expect("restore writes returned");
        assert!(writes
            .iter()
            .any(|w| w.address == HR_BATTERY_SOC_RESERVE && w.value == 20));
        assert_eq!(state, LoadLimiterState::PausedFromRestart);
        let restored = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            battery_reserve: 20,
            ..snap.clone()
        };
        assert!(check_load_limiter_at(
            &restored,
            &config,
            &mut state,
            60,
            &mut saved,
            18 * 60,
            false
        )
        .is_none());
        assert_eq!(state, LoadLimiterState::Idle);
        assert!(saved.is_none(), "saved must be consumed once restored");
    }

    #[test]
    fn load_limiter_outside_window_discards_high_load_countdown() {
        let config = LoadLimiterConfig {
            enabled: true,
            threshold_w: 3000,
            trigger_delay_minutes: 5,
            start_hour: 9,
            start_minute: 0,
            end_hour: 17,
            end_minute: 0,
        };
        let mut state = LoadLimiterState::HighLoadPending { consecutive: 4 };
        let mut saved = None;
        let snap = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            home_power: 5000,
            ..Default::default()
        };

        let writes =
            check_load_limiter_at(&snap, &config, &mut state, 60, &mut saved, 18 * 60, false);
        assert!(writes.is_none());
        assert_eq!(state, LoadLimiterState::Idle);
    }

    // -----------------------------------------------------------------
    // check_load_limiter — issue #124 end-to-end scenarios
    //
    // Issue #124: "On App Restart Load Limiter does not Reset" — when the
    // load limiter was active (battery paused) when the app last ran, and
    // the home load is now below threshold, the battery status must
    // restore to the previous (Eco) state without manual intervention.
    //
    // The state machine handles this via `PausedFromRestart`: writes are
    // re-sent on each poll until the inverter acknowledges them (detected
    // by `battery_mode == Eco`). The tests below pin every transition
    // along that recovery path so the issue can't silently regress.
    // -----------------------------------------------------------------

    /// Compute the snapshot's `load_limiter_active` flag the same way the
    /// poll loop does, so the tests can assert the frontend-visible state
    /// across the full restore cycle without standing up the whole poll
    /// loop.
    fn ll_snapshot_active(state: &LoadLimiterState) -> bool {
        matches!(state, LoadLimiterState::Paused)
            || matches!(state, LoadLimiterState::PausedFromRestart)
    }

    #[test]
    fn load_limiter_post_crash_clears_saved_reserve_on_final_confirm() {
        // When the inverter finally acknowledges the restore writes and
        // the next snapshot shows `battery_mode == Eco`, the state goes
        // to `Idle` and the saved-reserve slot must be cleared. Otherwise
        // a stale reserve (e.g. 20%) lingers in `load_limiter_saved_reserve`
        // on disk and will silently re-activate on a later crash even
        // though no limiter pause is in progress.
        let config = ll_config(3000, 10);
        let mut state = LoadLimiterState::PausedFromRestart;
        let mut saved = Some(LoadLimiterSaved { reserve: 20 });
        let restored = InverterSnapshot {
            battery_reserve: 20,
            battery_mode: BatteryMode::Eco,
            home_power: 500,
            ..Default::default()
        };

        let writes = check_load_limiter(&restored, &config, &mut state, 60, &mut saved);
        assert!(writes.is_none(), "no writes needed when already in Eco");
        assert_eq!(state, LoadLimiterState::Idle);
        assert!(
            saved.is_none(),
            "saved reserve must be consumed once the restore is confirmed, \
             otherwise a stale value lingers in settings.json"
        );
        // Frontend-visible flag flips to false on the same poll.
        assert!(
            !ll_snapshot_active(&state),
            "snapshot.load_limiter_active must be false after restore"
        );
    }

    #[test]
    fn load_limiter_post_crash_full_issue_124_restore_cycle() {
        // End-to-end reproduction of issue #124: the load limiter
        // triggered before the app exited, the home load is now below
        // threshold, and the inverter's `battery_mode` is still
        // `EcoPaused` (the previous restore writes were lost when the
        // app crashed mid-write). The state machine must:
        //
        // 1. Return the saved-reserve restore writes on every poll
        //    where battery_mode is still EcoPaused, staying in
        //    `PausedFromRestart` so a write failure is retried.
        // 2. Transition to `Idle` (no writes) on the first poll that
        //    sees `battery_mode == Eco`, clearing the saved reserve
        //    so the disk state stays consistent.
        // 3. Expose `load_limiter_active = true` to the frontend
        //    throughout the retry loop, then `false` after the
        //    restore is confirmed — matching the inverter's actual
        //    battery state.
        let config = ll_config(3000, 10);
        let mut state = LoadLimiterState::PausedFromRestart;
        let mut saved = Some(LoadLimiterSaved { reserve: 20 });

        // Simulate the inverter's perspective for the first N polls:
        // battery is still EcoPaused and the home load is below
        // threshold. The dongle is "busy" or the write hasn't taken
        // effect yet, so battery_mode stays EcoPaused.
        let retry_snap = InverterSnapshot {
            battery_mode: BatteryMode::EcoPaused,
            home_power: 500,
            ..Default::default()
        };

        // First five polls: every one returns the same restore writes
        // and stays in PausedFromRestart. The frontend-visible flag
        // stays true (the limiter is still trying to restore).
        for i in 0..5 {
            let writes = check_load_limiter(&retry_snap, &config, &mut state, 60, &mut saved)
                .unwrap_or_else(|| panic!("poll {i} should return restore writes"));
            assert_eq!(
                state,
                LoadLimiterState::PausedFromRestart,
                "poll {i}: must stay in PausedFromRestart while battery is EcoPaused"
            );
            // Each retry must use the *saved* reserve (20%), not a
            // hardcoded default — the user's prior setting is what we
            // promised to restore.
            assert!(
                writes
                    .iter()
                    .any(|w| w.address == HR_BATTERY_SOC_RESERVE && w.value == 20),
                "poll {i}: restore writes must use the saved reserve (20)"
            );
            assert!(
                writes
                    .iter()
                    .any(|w| w.address == HR_BATTERY_POWER_MODE && w.value == 1),
                "poll {i}: restore writes must set battery power mode to eco"
            );
            assert!(
                writes
                    .iter()
                    .any(|w| w.address == HR_ENABLE_DISCHARGE && w.value == 0),
                "poll {i}: restore writes must clear enable_discharge"
            );
            assert!(
                ll_snapshot_active(&state),
                "poll {i}: snapshot.load_limiter_active must stay true during retry"
            );
            assert_eq!(
                saved,
                Some(LoadLimiterSaved { reserve: 20 }),
                "poll {i}: saved reserve must be preserved across retries"
            );
        }

        // The inverter finally acknowledges the writes. Next poll
        // shows battery_mode == Eco, the state machine transitions
        // to Idle, and the saved reserve is consumed.
        let restored_snap = InverterSnapshot {
            battery_reserve: 20,
            battery_mode: BatteryMode::Eco,
            home_power: 500,
            ..Default::default()
        };
        let writes = check_load_limiter(&restored_snap, &config, &mut state, 60, &mut saved);
        assert!(
            writes.is_none(),
            "no writes needed once the inverter is back in Eco"
        );
        assert_eq!(
            state,
            LoadLimiterState::Idle,
            "state must transition to Idle on the first Eco poll"
        );
        assert!(
            saved.is_none(),
            "saved reserve must be consumed on the final confirm so it \
             does not linger in settings.json after the limiter deactivates"
        );
        assert!(
            !ll_snapshot_active(&state),
            "snapshot.load_limiter_active must flip to false after restore"
        );
    }

    #[test]
    fn load_limiter_post_crash_load_rises_again_during_retry() {
        // While the state machine is in `PausedFromRestart` retrying
        // restore writes, the home load can come back up above the
        // threshold. The state machine must drop out of the retry
        // loop and transition to `Paused` (normal, debounced flow)
        // so we don't keep issuing restore writes the inverter would
        // immediately undo.
        let config = ll_config(3000, 10);
        let mut state = LoadLimiterState::PausedFromRestart;
        let mut saved = Some(LoadLimiterSaved { reserve: 20 });
        let high_snap = InverterSnapshot {
            battery_mode: BatteryMode::EcoPaused,
            home_power: 6_000, // above 3000 W threshold
            ..Default::default()
        };

        let writes = check_load_limiter(&high_snap, &config, &mut state, 60, &mut saved);
        assert!(
            writes.is_none(),
            "no writes when load is high — the limiter is correctly staying paused"
        );
        assert_eq!(
            state,
            LoadLimiterState::Paused,
            "must drop out of PausedFromRestart to Paused when load rises"
        );
        // Saved reserve must survive the transition so the eventual
        // restore uses the correct value.
        assert_eq!(
            saved,
            Some(LoadLimiterSaved { reserve: 20 }),
            "saved reserve must survive the PausedFromRestart -> Paused transition"
        );
    }

    #[test]
    fn load_limiter_post_crash_recovery_with_no_eco_paused_window() {
        // Some inverters may have already auto-restored Eco mode on
        // their own (e.g. the load limiter was held by app, then
        // dropped manually, then app restarted). The very first poll
        // after `initialize_app_state` sees battery_mode == Eco and
        // must transition to `Idle` without sending any writes or
        // re-entering the normal Paused state machine.
        let config = ll_config(3000, 10);
        let mut state = LoadLimiterState::PausedFromRestart;
        let mut saved = Some(LoadLimiterSaved { reserve: 20 });
        let already_restored = InverterSnapshot {
            // Back on the saved reserve. Eco with any other reserve could be
            // the fallback's pause left behind by a drifting SOC, so it is
            // restored rather than trusted (review 10 Dec, 3rd round, #1).
            soc: 50,
            battery_reserve: 20,
            battery_mode: BatteryMode::Eco,
            home_power: 6_000, // high load — would normally pause, but we just confirmed restore
            ..Default::default()
        };

        let writes = check_load_limiter(&already_restored, &config, &mut state, 60, &mut saved);
        assert!(
            writes.is_none(),
            "no writes — battery is already in Eco, restore is confirmed"
        );
        assert_eq!(
            state,
            LoadLimiterState::Idle,
            "must not re-enter the normal pause flow just because load is high; \
             the previous restore was confirmed, so the limiter is fully deactivated"
        );
        assert!(
            saved.is_none(),
            "saved reserve must be cleared even when load is high, \
             so a later crash can't re-trigger the limiter with a stale value"
        );
    }

    #[test]
    fn load_limiter_post_crash_recovers_with_fallback_reserve_in_full_cycle() {
        // Issue #124 with no persisted saved-reserve (older settings
        // file, or the saved value was already cleared). The
        // recovery path must still work end-to-end, falling back to
        // the safe default reserve (4%) on every restore attempt.
        let config = ll_config(3000, 10);
        let mut state = LoadLimiterState::PausedFromRestart;
        let mut saved = None;
        let retry_snap = InverterSnapshot {
            battery_mode: BatteryMode::EcoPaused,
            home_power: 500,
            ..Default::default()
        };

        for _ in 0..3 {
            let writes = check_load_limiter(&retry_snap, &config, &mut state, 60, &mut saved)
                .expect("retry must always return writes when battery is EcoPaused");
            assert_eq!(state, LoadLimiterState::PausedFromRestart);
            assert!(
                writes
                    .iter()
                    .any(|w| w.address == HR_BATTERY_SOC_RESERVE && w.value == 4),
                "no saved reserve -> must fall back to the safe default (4%)"
            );
        }

        // Final confirm: state goes to Idle, no writes, saved stays None.
        let restored = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            home_power: 500,
            ..Default::default()
        };
        let writes = check_load_limiter(&restored, &config, &mut state, 60, &mut saved);
        assert!(writes.is_none());
        assert_eq!(state, LoadLimiterState::Idle);
        assert!(saved.is_none());
    }

    #[test]
    fn force_discharge_start_disables_discharge_pause_after_capture() {
        // Issue #289: the API handler's write list, when the captured
        // pre-state had HR318=2/3, must include HR318=0 so the forced
        // discharge is not blocked. This test pins the pure decision
        // helper used by the handler.
        assert!(should_disable_pause_for_force_discharge(2));
        assert!(should_disable_pause_for_force_discharge(3));
        // Pause charging (1) and disabled (0) do not block discharge.
        assert!(!should_disable_pause_for_force_discharge(0));
        assert!(!should_disable_pause_for_force_discharge(1));
    }

    // ==================================================================
    // evaluate_agile_slot tests
    // ==================================================================
    //
    // The slot-based Agile state machine has three responsibilities:
    //   1. Pick the right side (charge vs discharge) for the current
    //      price + scope.
    //   2. Detect contiguous cheap/expensive runs starting now so the
    //      slot we write covers the whole window in one FC6 sequence.
    //   3. Defer when Cosy or AutoWinter is in control of the same side.
    //
    // Tests pin all three so future scope additions (e.g. ChargeOnly)
    // can't silently regress Standard-mode behaviour.

    use crate::settings::AgileScope;

    /// Build a PriceSlot cache in newest-first order, the shape the
    /// Octopus API returns. Times are unix seconds; 30-min slots.
    fn make_cache(slots: &[(i64, i64, f64)]) -> Vec<PriceSlot> {
        let mut v: Vec<PriceSlot> = slots
            .iter()
            .map(|&(from, to, pence)| PriceSlot {
                pence,
                valid_from: from,
                valid_to: to,
            })
            .collect();
        // Sort newest-first (descending valid_to) so the fixture matches
        // the real Octopus response shape.
        v.sort_by_key(|s| std::cmp::Reverse(s.valid_to));
        v
    }

    #[test]
    fn agile_price_cache_is_sorted_newest_first() {
        let mut prices = vec![
            PriceSlot {
                pence: 20.0,
                valid_from: 3_600,
                valid_to: 5_400,
            },
            PriceSlot {
                pence: 10.0,
                valid_from: 0,
                valid_to: 1_800,
            },
            PriceSlot {
                pence: 15.0,
                valid_from: 1_800,
                valid_to: 3_600,
            },
        ];

        sort_price_slots_newest_first(&mut prices);

        assert_eq!(
            prices
                .iter()
                .map(|slot| slot.valid_from)
                .collect::<Vec<_>>(),
            vec![3_600, 1_800, 0]
        );
    }

    #[test]
    fn evaluate_agile_off_scope_returns_idle() {
        let cache = make_cache(&[(0, 1800, 5.0)]);
        let action = evaluate_agile_slot(
            AgileScope::Off,
            Some(5.0),
            10.0,
            30.0,
            &cache,
            900,
            false,
            false,
            &chrono::Utc,
        );
        assert_eq!(action, AgileSlotAction::Idle);
        assert!(!action.is_active());
    }

    #[test]
    fn evaluate_agile_no_price_data_returns_idle() {
        let cache = make_cache(&[(0, 1800, 5.0)]);
        let action = evaluate_agile_slot(
            AgileScope::Full,
            None,
            10.0,
            30.0,
            &cache,
            900,
            false,
            false,
            &chrono::Utc,
        );
        assert_eq!(action, AgileSlotAction::Idle);
    }

    #[test]
    fn agile_active_scope_idle_writes_clear_for_hold_period() {
        // Mid-band/hold while Agile is active is not a no-op. It must write
        // AgileClearActiveSlot so a discharge slot armed by a previous poll —
        // or by a previous app process before a crash/restart — is cancelled.
        let cache = make_cache(&[(0, 1800, 20.0)]);
        let action = evaluate_agile_slot(
            AgileScope::Full,
            Some(20.0),
            10.0,
            30.0,
            &cache,
            900,
            false,
            false,
            &chrono::Utc,
        );
        assert_eq!(action, AgileSlotAction::Idle);
        assert!(should_write_agile_action(AgileScope::Full, &action));
        assert!(should_write_agile_action(AgileScope::ChargeOnly, &action));
        assert!(should_write_agile_action(
            AgileScope::DischargeOnly,
            &action
        ));
    }

    #[test]
    fn agile_off_scope_idle_skips_clear_to_preserve_manual_schedule() {
        // Off+Idle is the one idle case that must NOT write a clear every
        // poll, otherwise manually configured schedules get wiped as soon as
        // Agile is disabled. Explicit scope=off clears happen in the API
        // handler instead, exactly once on the user action.
        let action = AgileSlotAction::Idle;
        assert!(!should_write_agile_action(AgileScope::Off, &action));
    }

    #[test]
    fn agile_defer_never_writes() {
        assert!(!should_write_agile_action(
            AgileScope::Full,
            &AgileSlotAction::Defer
        ));
        assert!(!should_write_agile_action(
            AgileScope::ChargeOnly,
            &AgileSlotAction::Defer
        ));
    }

    #[test]
    fn evaluate_agile_cheap_price_full_scope_returns_charge() {
        // 02:00–02:30 cheap slot, query at 02:10 (600s into the slot).
        // Cache in newest-first order with the cheap slot mid-list.
        // Using UTC for the timezone parameter makes the HHMM
        // conversion deterministic across CI machines.
        let slot_start = 2 * 3600; // 02:00 UTC
        let slot_end = slot_start + 1800; // 02:30 UTC
        let now_ts = slot_start + 600; // 02:10 UTC
        let cache = make_cache(&[
            (slot_end, slot_end + 1800, 30.0),    // 02:30–03:00 expensive
            (slot_start, slot_end, 5.0),          // 02:00–02:30 cheap (current)
            (slot_start - 1800, slot_start, 8.0), // 01:30–02:00 mid
        ]);
        let action = evaluate_agile_slot(
            AgileScope::Full,
            Some(5.0),
            10.0,
            30.0,
            &cache,
            now_ts,
            false,
            false,
            &chrono::Utc,
        );
        match action {
            AgileSlotAction::Charge {
                start_hhmm,
                end_hhmm,
                target_soc,
            } => {
                assert_eq!(start_hhmm, 200);
                assert_eq!(end_hhmm, 230); // current slot only — 02:30 is expensive
                assert_eq!(target_soc, 100);
            }
            other => panic!("expected Charge, got {other:?}"),
        }
    }

    #[test]
    fn evaluate_agile_contiguous_cheap_run_spans_whole_run() {
        // Three back-to-back cheap slots 02:00–03:30. The action should
        // span all three because the price stays below the threshold.
        let s0 = 2 * 3600; // 02:00
        let s1 = s0 + 1800; // 02:30
        let s2 = s0 + 3600; // 03:00
        let s3 = s0 + 5400; // 03:30 (expensive start)
        let now_ts = s0 + 600; // 02:10
        let cache = make_cache(&[
            (s3, s3 + 1800, 35.0), // expensive after the run
            (s2, s3, 4.0),         // 03:00–03:30 cheap
            (s1, s2, 6.0),         // 02:30–03:00 cheap
            (s0, s1, 5.0),         // 02:00–02:30 cheap (current)
        ]);
        let action = evaluate_agile_slot(
            AgileScope::Full,
            Some(5.0),
            10.0,
            30.0,
            &cache,
            now_ts,
            false,
            false,
            &chrono::Utc,
        );
        match action {
            AgileSlotAction::Charge {
                start_hhmm,
                end_hhmm,
                ..
            } => {
                assert_eq!(start_hhmm, 200);
                assert_eq!(end_hhmm, 330, "should span all three cheap slots");
            }
            other => panic!("expected Charge, got {other:?}"),
        }
    }

    #[test]
    fn evaluate_agile_expensive_price_returns_discharge() {
        let slot_start = 17 * 3600;
        let slot_end = slot_start + 1800;
        let now_ts = slot_start + 600;
        let cache = make_cache(&[
            (slot_end, slot_end + 1800, 15.0),     // drops back to mid
            (slot_start, slot_end, 35.0),          // 17:00–17:30 expensive
            (slot_start - 1800, slot_start, 20.0), // 16:30–17:00 mid
        ]);
        let action = evaluate_agile_slot(
            AgileScope::Full,
            Some(35.0),
            10.0,
            30.0,
            &cache,
            now_ts,
            false,
            false,
            &chrono::Utc,
        );
        match action {
            AgileSlotAction::Discharge {
                start_hhmm,
                end_hhmm,
            } => {
                assert_eq!(start_hhmm, 1700);
                assert_eq!(end_hhmm, 1730);
            }
            other => panic!("expected Discharge, got {other:?}"),
        }
    }

    #[test]
    fn evaluate_agile_mid_band_returns_idle() {
        let cache = make_cache(&[(0, 1800, 20.0)]);
        let action = evaluate_agile_slot(
            AgileScope::Full,
            Some(20.0),
            10.0,
            30.0,
            &cache,
            900,
            false,
            false,
            &chrono::Utc,
        );
        assert_eq!(action, AgileSlotAction::Idle);
    }

    #[test]
    fn evaluate_agile_charge_only_ignores_expensive_price() {
        // Scope=ChargeOnly, expensive price → the user's discharge
        // schedule owns the discharge side, so we return Idle.
        let slot_start = 17 * 3600;
        let slot_end = slot_start + 1800;
        let cache = make_cache(&[
            (slot_start, slot_end, 35.0),
            (slot_start - 1800, slot_start, 20.0),
        ]);
        let action = evaluate_agile_slot(
            AgileScope::ChargeOnly,
            Some(35.0),
            10.0,
            30.0,
            &cache,
            slot_start + 600,
            false,
            false,
            &chrono::Utc,
        );
        assert_eq!(
            action,
            AgileSlotAction::Idle,
            "ChargeOnly must ignore expensive prices"
        );
    }

    #[test]
    fn evaluate_agile_discharge_only_ignores_cheap_price() {
        // Scope=DischargeOnly, cheap price → the user's charge schedule
        // owns the charge side.
        let slot_start = 2 * 3600;
        let slot_end = slot_start + 1800;
        let cache = make_cache(&[
            (slot_start, slot_end, 5.0),
            (slot_start - 1800, slot_start, 20.0),
        ]);
        let action = evaluate_agile_slot(
            AgileScope::DischargeOnly,
            Some(5.0),
            10.0,
            30.0,
            &cache,
            slot_start + 600,
            false,
            false,
            &chrono::Utc,
        );
        assert_eq!(
            action,
            AgileSlotAction::Idle,
            "DischargeOnly must ignore cheap prices"
        );
    }

    #[test]
    fn evaluate_agile_cosy_active_defers_charge() {
        // Cheap price, but cosy is in control. We must NOT overwrite
        // HR_ENABLE_CHARGE with our own value — let cosy's preload
        // win (cosy runs first in the poll loop). Returning Defer
        // tells the poll loop to skip writes this iteration.
        let slot_start = 2 * 3600;
        let slot_end = slot_start + 1800;
        let cache = make_cache(&[(slot_start, slot_end, 5.0)]);
        let action = evaluate_agile_slot(
            AgileScope::Full,
            Some(5.0),
            10.0,
            30.0,
            &cache,
            slot_start + 600,
            true, // cosy_active
            false,
            &chrono::Utc,
        );
        assert_eq!(action, AgileSlotAction::Defer);
        assert_eq!(action.label(), "idle");
    }

    #[test]
    fn evaluate_agile_auto_winter_active_defers_charge() {
        let slot_start = 2 * 3600;
        let slot_end = slot_start + 1800;
        let cache = make_cache(&[(slot_start, slot_end, 5.0)]);
        let action = evaluate_agile_slot(
            AgileScope::Full,
            Some(5.0),
            10.0,
            30.0,
            &cache,
            slot_start + 600,
            false,
            true, // auto_winter_active
            &chrono::Utc,
        );
        assert_eq!(action, AgileSlotAction::Defer);
    }

    #[test]
    fn evaluate_agile_defer_does_not_apply_to_discharge() {
        // Even with cosy in control, DischargeOnly should still fire
        // because cosy's mechanism is charge-only.
        let slot_start = 17 * 3600;
        let slot_end = slot_start + 1800;
        let cache = make_cache(&[(slot_start, slot_end, 35.0)]);
        let action = evaluate_agile_slot(
            AgileScope::DischargeOnly,
            Some(35.0),
            10.0,
            30.0,
            &cache,
            slot_start + 600,
            true, // cosy_active — should NOT defer discharge
            false,
            &chrono::Utc,
        );
        assert!(
            matches!(action, AgileSlotAction::Discharge { .. }),
            "DischargeOnly must fire regardless of cosy_active"
        );
    }

    #[test]
    fn evaluate_agile_coverage_gap_breaks_run() {
        // Two cheap slots with a gap in between (Octopus sometimes
        // returns partial ranges). The run should NOT span the gap.
        let s0 = 2 * 3600;
        let s1 = s0 + 1800;
        let s2 = s0 + 7200; // 2-hour gap
        let s3 = s2 + 1800;
        let cache = make_cache(&[
            (s3, s3 + 1800, 35.0), // gap-end expensive
            (s2, s3, 4.0),         // 04:00–04:30 cheap (gap tail)
            (s1, s2, 35.0),        // gap head: expensive, breaks the run
            (s0, s1, 5.0),         // 02:00–02:30 cheap (current)
        ]);
        let action = evaluate_agile_slot(
            AgileScope::Full,
            Some(5.0),
            10.0,
            30.0,
            &cache,
            s0 + 600,
            false,
            false,
            &chrono::Utc,
        );
        match action {
            AgileSlotAction::Charge { end_hhmm, .. } => {
                assert_eq!(end_hhmm, 230, "gap should bound the run");
            }
            other => panic!("expected Charge, got {other:?}"),
        }
    }

    #[test]
    fn evaluate_agile_now_ts_not_in_any_slot_returns_idle() {
        // The cache has slots but `now_unix_ts` doesn't match any of
        // them (e.g. clock skew or stale cache). Return Idle.
        let cache = make_cache(&[(0, 1800, 5.0)]);
        let action = evaluate_agile_slot(
            AgileScope::Full,
            Some(5.0),
            10.0,
            30.0,
            &cache,
            86400, // a totally different time
            false,
            false,
            &chrono::Utc,
        );
        assert_eq!(action, AgileSlotAction::Idle);
    }

    #[test]
    fn evaluate_agile_label_for_known_actions() {
        let charge = AgileSlotAction::Charge {
            start_hhmm: 0,
            end_hhmm: 0,
            target_soc: 100,
        };
        assert_eq!(charge.label(), "charging");
        assert!(charge.is_active());

        let discharge = AgileSlotAction::Discharge {
            start_hhmm: 0,
            end_hhmm: 0,
        };
        assert_eq!(discharge.label(), "discharging");
        assert!(discharge.is_active());

        assert_eq!(AgileSlotAction::Defer.label(), "idle");
        assert!(!AgileSlotAction::Defer.is_active());
        assert_eq!(AgileSlotAction::Idle.label(), "idle");
        assert!(!AgileSlotAction::Idle.is_active());
    }

    #[test]
    fn standard_charge_schedule_unchanged_after_agile_refactor() {
        // Regression guard for the "don't break Standard mode" promise.
        // The cosy_slot_register_writes function is the foundation of
        // both Cosy mode and the user's manual charge schedule on the
        // Standard path. Its writes must be byte-identical to before
        // the slot-based Agile refactor.
        let slot = crate::settings::CosySlot {
            enabled: true,
            start_hour: 2,
            start_minute: 0,
            end_hour: 5,
            end_minute: 30,
            target_soc: 100,
        };
        let writes = cosy_slot_register_writes(&slot, DeviceType::Gen3Hybrid, true, false);
        // 5 base writes + 1 extended-slot target SOC for Gen3+ = 6.
        // (Gen3+ writes HR_CHARGE_TARGET_SOC_1 alongside HR_CHARGE_TARGET_SOC.)
        assert_eq!(writes.len(), 6);
        assert_eq!(writes[0].address, HR_CHARGE_SLOT_1_START);
        assert_eq!(writes[0].value, 200);
        assert_eq!(writes[1].address, HR_CHARGE_SLOT_1_END);
        assert_eq!(writes[1].value, 530);
        assert_eq!(writes[2].address, HR_ENABLE_CHARGE);
        assert_eq!(writes[2].value, 1);
        assert_eq!(writes[3].address, HR_ENABLE_CHARGE_TARGET);
        assert_eq!(writes[3].value, 1);
        assert_eq!(writes[4].address, HR_CHARGE_TARGET_SOC);
        assert_eq!(writes[4].value, 100);
        assert_eq!(
            writes[5].address,
            crate::modbus::registers::HR_CHARGE_TARGET_SOC_1
        );
        assert_eq!(writes[5].value, 100);
    }

    #[tokio::test]
    async fn cosy_prerequisite_failure_does_not_attempt_enable_writes() {
        struct RecordingWriter {
            attempted: Vec<u16>,
            failure_address: u16,
        }

        impl RegisterWriteExecutor for RecordingWriter {
            async fn write_register(&mut self, write: &RegisterWrite) -> Result<(), String> {
                self.attempted.push(write.address);
                if write.address == self.failure_address {
                    Err("simulated prerequisite failure".to_string())
                } else {
                    Ok(())
                }
            }
        }

        let slot = crate::settings::CosySlot {
            enabled: true,
            start_hour: 2,
            start_minute: 0,
            end_hour: 5,
            end_minute: 0,
            target_soc: 100,
        };
        let writes = cosy_slot_register_writes(&slot, DeviceType::Gen3Hybrid, true, false);

        for failure_index in 0..2 {
            let failure_address = writes[failure_index].address;
            let mut writer = RecordingWriter {
                attempted: Vec::new(),
                failure_address,
            };
            let ok =
                execute_register_writes(&mut writer, &writes, "Cosy test", Duration::ZERO).await;

            assert!(!ok);
            assert_eq!(writer.attempted.len(), failure_index + 1);
            assert!(
                writer
                    .attempted
                    .iter()
                    .all(|address| *address != HR_ENABLE_CHARGE
                        && *address != HR_ENABLE_CHARGE_TARGET)
            );
        }
    }

    #[tokio::test]
    async fn register_writes_do_not_delay_after_the_final_write() {
        struct RecordingWriter {
            attempted: Vec<u16>,
        }

        impl RegisterWriteExecutor for RecordingWriter {
            async fn write_register(&mut self, write: &RegisterWrite) -> Result<(), String> {
                self.attempted.push(write.address);
                Ok(())
            }
        }

        let writes = [RegisterWrite {
            address: HR_CHARGE_SLOT_1_START,
            value: 200,
        }];
        let mut writer = RecordingWriter {
            attempted: Vec::new(),
        };

        let result = tokio::time::timeout(
            Duration::ZERO,
            execute_register_writes(
                &mut writer,
                &writes,
                "Cosy final-write delay test",
                Duration::from_secs(60),
            ),
        )
        .await;

        assert_eq!(result, Ok(true));
        assert_eq!(writer.attempted.len(), writes.len());
    }

    // -----------------------------------------------------------------------
    // Discharge Floor Guard
    // -----------------------------------------------------------------------

    fn df_config(enabled: bool, floor_soc: u8) -> DischargeFloorConfig {
        DischargeFloorConfig { enabled, floor_soc }
    }

    fn df_slot(start: (u8, u8), end: (u8, u8)) -> crate::inverter::model::ScheduleSlot {
        crate::inverter::model::ScheduleSlot {
            enabled: true,
            start_hour: start.0,
            start_minute: start.1,
            end_hour: end.0,
            end_minute: end.1,
            target_soc: 4,
        }
    }

    fn df_snap(slots: Vec<crate::inverter::model::ScheduleSlot>, reserve: u8) -> InverterSnapshot {
        let mut discharge_slots = std::array::from_fn(|_| crate::inverter::model::ScheduleSlot {
            enabled: false,
            start_hour: 0,
            start_minute: 0,
            end_hour: 0,
            end_minute: 0,
            target_soc: 4,
        });
        for (dest, src) in discharge_slots.iter_mut().zip(slots) {
            *dest = src;
        }
        InverterSnapshot {
            discharge_slots,
            battery_reserve: reserve,
            ..Default::default()
        }
    }

    /// 19:00–22:00 discharge window.
    fn evening_window() -> Vec<crate::inverter::model::ScheduleSlot> {
        vec![df_slot((19, 0), (22, 0))]
    }

    #[test]
    fn the_guard_stands_still_while_another_owner_holds_the_reserve() {
        // Issue #446: restoring the saved reserve under a paused battery (the
        // limiters hold 100%) would undo the pause.
        let config = df_config(true, 50);
        let snap = df_snap(evening_window(), 4);

        // Raising the floor is off the table while something else owns it.
        let mut state = DischargeFloorState::Idle;
        assert!(
            check_discharge_floor(&snap, &config, &mut state, 20 * 60, true).is_none(),
            "no raise while another owner holds the reserve"
        );
        assert_eq!(state, DischargeFloorState::Idle);

        // And so is putting it back, which is what used to lower the pause.
        let mut held = DischargeFloorState::FloorHeld { saved_reserve: 4 };
        assert!(
            check_discharge_floor(&snap, &config, &mut held, 23 * 60, true).is_none(),
            "no restore while another owner holds the reserve"
        );
        assert_eq!(held, DischargeFloorState::FloorHeld { saved_reserve: 4 });
    }

    #[test]
    fn discharge_floor_raises_reserve_when_window_becomes_active() {
        let config = df_config(true, 50);
        let mut state = DischargeFloorState::Idle;
        // 20:00 inside the 19:00–22:00 window, current reserve 4%.
        let snap = df_snap(evening_window(), 4);

        let writes = check_discharge_floor(&snap, &config, &mut state, 20 * 60, false);
        let writes = writes.expect("floor raise writes");
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].address, HR_BATTERY_SOC_RESERVE);
        assert_eq!(writes[0].value, 50);
        assert_eq!(state, DischargeFloorState::FloorHeld { saved_reserve: 4 });
    }

    #[test]
    fn discharge_floor_three_phase_device_writes_3ph_soc_reserve_register() {
        let config = df_config(true, 50);
        let mut state = DischargeFloorState::Idle;
        let mut snap = df_snap(evening_window(), 4);
        snap.device_type = crate::inverter::model::DeviceType::ThreePhase;

        let writes = check_discharge_floor(&snap, &config, &mut state, 20 * 60, false);
        let writes = writes.expect("floor raise writes");
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].address, HR_3PH_BATTERY_SOC_RESERVE);
        assert_eq!(writes[0].value, 50);
        assert_eq!(state, DischargeFloorState::FloorHeld { saved_reserve: 4 });
    }

    #[test]
    fn discharge_floor_three_phase_restore_uses_3ph_register() {
        let config = df_config(true, 50);
        let mut state = DischargeFloorState::FloorHeld { saved_reserve: 4 };
        let mut snap = df_snap(evening_window(), 50);
        snap.device_type = crate::inverter::model::DeviceType::ThreePhase;

        let writes = check_discharge_floor(&snap, &config, &mut state, 22 * 60 + 30, false);
        let writes = writes.expect("restore writes");
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].address, HR_3PH_BATTERY_SOC_RESERVE);
        assert_eq!(writes[0].value, 4);
        assert_eq!(state, DischargeFloorState::Idle);
    }

    #[test]
    fn discharge_floor_ignores_unconfigured_slots() {
        let config = df_config(true, 50);
        let mut state = DischargeFloorState::Idle;
        let mut slot = df_slot((19, 0), (22, 0));
        slot.enabled = false;
        let snap = df_snap(vec![slot], 4);

        let writes = check_discharge_floor(&snap, &config, &mut state, 20 * 60, false);
        assert!(writes.is_none());
        assert_eq!(state, DischargeFloorState::Idle);
    }

    #[test]
    fn discharge_floor_skips_raise_when_reserve_already_at_or_above_floor() {
        let config = df_config(true, 50);
        let mut state = DischargeFloorState::Idle;
        // Reserve 60 already above the 50 floor — must not be lowered or held.
        let snap = df_snap(evening_window(), 60);

        let writes = check_discharge_floor(&snap, &config, &mut state, 20 * 60, false);
        assert!(writes.is_none());
        assert_eq!(state, DischargeFloorState::Idle);
    }

    #[test]
    fn discharge_floor_restores_reserve_when_window_ends() {
        let config = df_config(true, 50);
        let mut state = DischargeFloorState::FloorHeld { saved_reserve: 4 };
        // 22:30 outside the window; snapshot reflects the raised floor.
        let snap = df_snap(evening_window(), 50);

        let writes = check_discharge_floor(&snap, &config, &mut state, 22 * 60 + 30, false);
        let writes = writes.expect("restore writes");
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].address, HR_BATTERY_SOC_RESERVE);
        assert_eq!(writes[0].value, 4);
        assert_eq!(state, DischargeFloorState::Idle);
    }

    #[test]
    fn discharge_floor_reasserts_floor_when_lowered_mid_window() {
        let config = df_config(true, 50);
        let mut state = DischargeFloorState::FloorHeld { saved_reserve: 4 };
        // User (or another automation) dropped the reserve mid-window.
        let snap = df_snap(evening_window(), 10);

        let writes = check_discharge_floor(&snap, &config, &mut state, 20 * 60, false);
        let writes = writes.expect("reassert writes");
        assert_eq!(writes[0].address, HR_BATTERY_SOC_RESERVE);
        assert_eq!(writes[0].value, 50);
        assert_eq!(state, DischargeFloorState::FloorHeld { saved_reserve: 4 });
    }

    #[test]
    fn discharge_floor_no_duplicate_write_when_already_at_floor() {
        let config = df_config(true, 50);
        let mut state = DischargeFloorState::FloorHeld { saved_reserve: 4 };
        let snap = df_snap(evening_window(), 50);

        let writes = check_discharge_floor(&snap, &config, &mut state, 20 * 60, false);
        assert!(writes.is_none(), "no churn while floor confirmed");
        assert_eq!(state, DischargeFloorState::FloorHeld { saved_reserve: 4 });
    }

    #[test]
    fn discharge_floor_disable_mid_window_restores_saved_reserve() {
        let config = df_config(false, 50);
        let mut state = DischargeFloorState::FloorHeld { saved_reserve: 6 };
        let snap = df_snap(evening_window(), 50);

        let writes = check_discharge_floor(&snap, &config, &mut state, 20 * 60, false);
        let writes = writes.expect("disable restore writes");
        assert_eq!(writes[0].address, HR_BATTERY_SOC_RESERVE);
        assert_eq!(writes[0].value, 6);
        assert_eq!(state, DischargeFloorState::Idle);
    }

    #[test]
    fn discharge_floor_midnight_crossing_window_wraps() {
        let config = df_config(true, 50);
        let mut state = DischargeFloorState::Idle;
        // 21:00–06:00 window crosses midnight.
        let slots = vec![df_slot((21, 0), (6, 0))];

        // 23:00 → inside.
        let snap = df_snap(slots.clone(), 4);
        let writes = check_discharge_floor(&snap, &config, &mut state, 23 * 60, false);
        assert!(writes.is_some());
        assert_eq!(state, DischargeFloorState::FloorHeld { saved_reserve: 4 });

        // 03:00 → still inside (wrapped).
        let mut state2 = DischargeFloorState::FloorHeld { saved_reserve: 4 };
        let snap = df_snap(slots.clone(), 50);
        assert!(check_discharge_floor(&snap, &config, &mut state2, 3 * 60, false).is_none());

        // 07:00 → outside, restores.
        let snap = df_snap(slots, 50);
        let writes = check_discharge_floor(&snap, &config, &mut state2, 7 * 60, false);
        let writes = writes.expect("restore after midnight window");
        assert_eq!(writes[0].value, 4);
        assert_eq!(state2, DischargeFloorState::Idle);
    }

    #[test]
    fn discharge_floor_honours_multiple_slots_any_active() {
        let config = df_config(true, 50);
        let mut state = DischargeFloorState::Idle;
        // 02:00–05:00 and 19:00–22:00; 03:00 falls in the first.
        let slots = vec![df_slot((2, 0), (5, 0)), df_slot((19, 0), (22, 0))];
        let snap = df_snap(slots, 4);

        let writes = check_discharge_floor(&snap, &config, &mut state, 3 * 60, false);
        assert!(writes.is_some());
        assert_eq!(state, DischargeFloorState::FloorHeld { saved_reserve: 4 });
    }

    #[test]
    fn discharge_floor_restart_inside_window_rearms_keeping_saved_reserve() {
        let config = df_config(true, 50);
        let mut state = DischargeFloorState::HeldFromRestart { saved_reserve: 4 };
        // Live reserve shows the raised floor (crash happened mid-window).
        let snap = df_snap(evening_window(), 50);

        let writes = check_discharge_floor(&snap, &config, &mut state, 20 * 60, false);
        assert!(writes.is_none(), "floor already held, no write needed");
        assert_eq!(
            state,
            DischargeFloorState::FloorHeld { saved_reserve: 4 },
            "original pre-guard reserve must survive the restart"
        );

        // And when the window later ends, the original 4% is restored.
        let snap = df_snap(evening_window(), 50);
        let writes = check_discharge_floor(&snap, &config, &mut state, 23 * 60, false);
        assert_eq!(writes.unwrap()[0].value, 4);
    }

    #[test]
    fn discharge_floor_restart_outside_window_restores_saved_reserve() {
        let config = df_config(true, 50);
        let mut state = DischargeFloorState::HeldFromRestart { saved_reserve: 6 };
        // 23:00 outside the window; the inverter may still be at the floor.
        let snap = df_snap(evening_window(), 50);

        let writes = check_discharge_floor(&snap, &config, &mut state, 23 * 60, false);
        let writes = writes.expect("restart restore writes");
        assert_eq!(writes[0].address, HR_BATTERY_SOC_RESERVE);
        assert_eq!(writes[0].value, 6);
        assert_eq!(state, DischargeFloorState::Idle);
    }

    #[test]
    fn timed_export_normal_window_entry_exit() {
        // Slot 16:00–19:00, current time 16:00 (entry), then 19:00 (exit)
        let config = TimedExportConfig {
            schedule_enabled: true,
            slots: vec![ScheduleSlot {
                enabled: true,
                start_hour: 16,
                start_minute: 0,
                end_hour: 19,
                end_minute: 0,
                target_soc: 4,
            }],
            device_rearm_confirmed: false,
            stop_pending: false,
            floor_ended_slot: None,
        };
        let mut state = TimedExportState::Off;

        // At 16:00: should enter
        let snap = InverterSnapshot {
            battery_power_mode: 1,
            enable_discharge: false,
            battery_pause_mode: 0,
            ..Default::default()
        };
        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            16 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(
            decision.new_state,
            TimedExportState::Entering { .. }
        ));
        assert_eq!(decision.writes.len(), 2);
        assert_eq!(decision.writes[0].address, HR_BATTERY_POWER_MODE);
        assert_eq!(decision.writes[0].value, 0);
        assert_eq!(decision.writes[1].address, HR_ENABLE_DISCHARGE);
        assert_eq!(decision.writes[1].value, 1);
        state = decision.new_state;

        // Entry confirmed by snapshot
        let snap = InverterSnapshot {
            battery_power_mode: 0,
            enable_discharge: true,
            battery_pause_mode: 0,
            ..Default::default()
        };
        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            16 * 60 + 30,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(decision.new_state, TimedExportState::Active));
        assert!(decision.writes.is_empty());
        state = decision.new_state;

        // At 19:00: should exit
        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            19 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(
            decision.new_state,
            TimedExportState::Exiting { .. }
        ));
        assert_eq!(decision.writes.len(), 2);
        assert_eq!(decision.writes[0].address, HR_ENABLE_DISCHARGE);
        assert_eq!(decision.writes[0].value, 0);
        assert_eq!(decision.writes[1].address, HR_BATTERY_POWER_MODE);
        assert_eq!(decision.writes[1].value, 1);
    }

    #[test]
    fn timed_export_overnight_slot() {
        // Slot 22:00–06:00 (crosses midnight)
        let config = TimedExportConfig {
            schedule_enabled: true,
            slots: vec![ScheduleSlot {
                enabled: true,
                start_hour: 22,
                start_minute: 0,
                end_hour: 6,
                end_minute: 0,
                target_soc: 4,
            }],
            device_rearm_confirmed: false,
            stop_pending: false,
            floor_ended_slot: None,
        };
        let mut state = TimedExportState::Off;

        // At 22:00: should enter
        let snap = InverterSnapshot {
            battery_power_mode: 1,
            enable_discharge: false,
            battery_pause_mode: 0,
            ..Default::default()
        };
        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            22 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(
            decision.new_state,
            TimedExportState::Entering { .. }
        ));

        // At 02:00 (inside window): confirm active
        let snap = InverterSnapshot {
            battery_power_mode: 0,
            enable_discharge: true,
            battery_pause_mode: 0,
            ..Default::default()
        };
        state = TimedExportState::Active;
        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            2 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(decision.new_state, TimedExportState::Active));
        assert!(decision.writes.is_empty());

        // At 06:00: should exit
        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            6 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(
            decision.new_state,
            TimedExportState::Exiting { .. }
        ));
    }

    #[test]
    fn timed_export_adjacent_slots() {
        // Two adjacent slots: 16:00–18:00 and 18:00–20:00
        let config = TimedExportConfig {
            schedule_enabled: true,
            slots: vec![
                ScheduleSlot {
                    enabled: true,
                    start_hour: 16,
                    start_minute: 0,
                    end_hour: 18,
                    end_minute: 0,
                    target_soc: 4,
                },
                ScheduleSlot {
                    enabled: true,
                    start_hour: 18,
                    start_minute: 0,
                    end_hour: 20,
                    end_minute: 0,
                    target_soc: 4,
                },
            ],
            device_rearm_confirmed: false,
            stop_pending: false,
            floor_ended_slot: None,
        };
        let mut state = TimedExportState::Off;

        // At 17:00 (inside first slot): should enter
        let snap = InverterSnapshot {
            battery_power_mode: 1,
            enable_discharge: false,
            battery_pause_mode: 0,
            ..Default::default()
        };
        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            17 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(
            decision.new_state,
            TimedExportState::Entering { .. }
        ));

        // At 18:00 (boundary, inside second slot): remain active
        let snap = InverterSnapshot {
            battery_power_mode: 0,
            enable_discharge: true,
            battery_pause_mode: 0,
            ..Default::default()
        };
        state = TimedExportState::Active;
        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            18 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(decision.new_state, TimedExportState::Active));
        assert!(
            decision.writes.is_empty(),
            "no re-entry needed for adjacent slot"
        );

        // At 20:00: should exit
        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            20 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(
            decision.new_state,
            TimedExportState::Exiting { .. }
        ));
    }

    #[test]
    fn timed_export_zero_length_slot_disabled() {
        // Zero-length slot (16:00–16:00) is treated as disabled
        let config = TimedExportConfig {
            schedule_enabled: true,
            slots: vec![ScheduleSlot {
                enabled: true,
                start_hour: 16,
                start_minute: 0,
                end_hour: 16,
                end_minute: 0,
                target_soc: 4,
            }],
            device_rearm_confirmed: false,
            stop_pending: false,
            floor_ended_slot: None,
        };
        let mut state = TimedExportState::Off;

        // At 16:00: should NOT enter (zero-length = disabled)
        let snap = InverterSnapshot {
            battery_power_mode: 1,
            enable_discharge: false,
            battery_pause_mode: 0,
            ..Default::default()
        };
        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            16 * 60,
            DeviceType::Gen3Hybrid,
        );
        // CODE_REVIEW.md finding 5: `ScheduleSlot::is_configured` now treats
        // start == end as unconfigured, so a schedule whose only slot is
        // zero-length is effectively empty — the machine stays Off rather
        // than sitting `Configured` forever.
        assert!(matches!(decision.new_state, TimedExportState::Off));
        assert!(
            decision.writes.is_empty(),
            "zero-length slot should not trigger entry"
        );
    }

    #[test]
    fn timed_export_blocked_by_pause_discharge() {
        // HR318=2 with a pause window covering the current time blocks export.
        // Visible demand window 03:00-04:00 → pause window 04:00-03:00.
        // Export slot 16:00-19:00 sits fully inside the pause window.
        let config = TimedExportConfig {
            schedule_enabled: true,
            slots: vec![ScheduleSlot {
                enabled: true,
                start_hour: 16,
                start_minute: 0,
                end_hour: 19,
                end_minute: 0,
                target_soc: 4,
            }],
            device_rearm_confirmed: false,
            stop_pending: false,
            floor_ended_slot: None,
        };
        let mut state = TimedExportState::Off;

        let pause_window = ScheduleSlot {
            enabled: true,
            start_hour: 4, // pause starts 04:00
            start_minute: 0,
            end_hour: 3, // pause ends 03:00 (overnight → covers 16:00)
            end_minute: 0,
            target_soc: 4,
        };

        // At 16:00 with pause active: should be blocked
        let snap = InverterSnapshot {
            battery_power_mode: 1,
            enable_discharge: false,
            battery_pause_mode: 2, // pause discharge
            battery_pause_slot: pause_window.clone(),
            ..Default::default()
        };
        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            16 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(
            decision.new_state,
            TimedExportState::BlockedByPause
        ));
        assert!(
            decision.writes.is_empty(),
            "should not enter export while paused"
        );

        // Pause ends (mode cleared): should enter
        let snap = InverterSnapshot {
            battery_power_mode: 1,
            enable_discharge: false,
            battery_pause_mode: 0,
            ..Default::default()
        };
        state = TimedExportState::BlockedByPause;
        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            16 * 60 + 30,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(
            decision.new_state,
            TimedExportState::Entering { .. }
        ));
        assert_eq!(
            decision.writes.len(),
            2,
            "should enter export after pause ends"
        );
    }

    #[test]
    fn timed_export_stop_while_blocked_returns_to_off_without_writes() {
        // Issue #289: Stop persists schedule_enabled=false, but a machine
        // parked in BlockedByPause ignored the flag and re-entered export
        // the moment HR318 unblocked — Stop didn't stop. A disabled schedule
        // must return the machine to Off from EVERY state, silently (the
        // API's own disable writes already disarm the inverter).
        let config = TimedExportConfig {
            schedule_enabled: false, // stopped
            slots: vec![ScheduleSlot {
                enabled: true,
                start_hour: 16,
                start_minute: 0,
                end_hour: 19,
                end_minute: 0,
                target_soc: 4,
            }],
            device_rearm_confirmed: false,
            stop_pending: false,
            floor_ended_slot: None,
        };
        let snap = InverterSnapshot {
            battery_power_mode: 1,
            enable_discharge: false,
            battery_pause_mode: 0, // pause just ended
            ..Default::default()
        };
        let mut state = TimedExportState::BlockedByPause;
        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            16 * 60 + 30,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(decision.new_state, TimedExportState::Off));
        assert!(
            decision.writes.is_empty(),
            "disabled schedule must not queue entry writes"
        );
    }

    #[test]
    fn timed_export_stop_while_active_returns_to_off_without_writes() {
        // Same contract from Active: the API disable has already written the
        // disarm (HR59=0/HR27=1, plus slot clears under the fallback), so
        // the machine must go quiet rather than keep exporting.
        let config = TimedExportConfig {
            schedule_enabled: false, // stopped
            slots: vec![ScheduleSlot {
                enabled: true,
                start_hour: 16,
                start_minute: 0,
                end_hour: 19,
                end_minute: 0,
                target_soc: 4,
            }],
            device_rearm_confirmed: false,
            stop_pending: false,
            floor_ended_slot: None,
        };
        let snap = InverterSnapshot {
            battery_power_mode: 0,
            enable_discharge: true,
            ..Default::default()
        };
        let mut state = TimedExportState::Active;
        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            16 * 60 + 30,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(decision.new_state, TimedExportState::Off));
        assert!(decision.writes.is_empty());
    }

    #[test]
    fn timed_export_allowed_inside_visible_timed_discharge_window() {
        // Export may run when the current time is inside the *visible* Timed
        // Discharge window — i.e. outside the inverse pause window.
        // Visible window 15:00-20:00 → pause window 20:00-15:00.
        // Export slot 16:00-19:00 sits fully inside the allowed window.
        let config = TimedExportConfig {
            schedule_enabled: true,
            slots: vec![ScheduleSlot {
                enabled: true,
                start_hour: 16,
                start_minute: 0,
                end_hour: 19,
                end_minute: 0,
                target_soc: 4,
            }],
            device_rearm_confirmed: false,
            stop_pending: false,
            floor_ended_slot: None,
        };
        let mut state = TimedExportState::Off;

        let pause_window = ScheduleSlot {
            enabled: true,
            start_hour: 20, // pause 20:00 → 15:00
            start_minute: 0,
            end_hour: 15,
            end_minute: 0,
            target_soc: 4,
        };
        let snap = InverterSnapshot {
            battery_power_mode: 1,
            enable_discharge: false,
            battery_pause_mode: 2,
            battery_pause_slot: pause_window,
            ..Default::default()
        };

        // 17:00 is inside the export slot AND inside the visible demand
        // window (outside the pause window) → export may start.
        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            17 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(
            matches!(decision.new_state, TimedExportState::Entering { .. }),
            "export must run when the pause window does not cover the current time"
        );
        assert_eq!(decision.writes.len(), 2);
    }

    #[test]
    fn an_all_day_pause_window_covers_the_last_minute() {
        // Code review (11 Dec) #7: 23:59 is the latest end the registers hold,
        // so HEM's 00:00-23:59 window runs to midnight, not one minute short.
        let window = |start: (u8, u8), end: (u8, u8)| {
            let mut snap = InverterSnapshot {
                battery_pause_mode: 2,
                device_type: DeviceType::AllInOne6kW,
                ..Default::default()
            };
            snap.battery_pause_slot.enabled = true;
            (
                snap.battery_pause_slot.start_hour,
                snap.battery_pause_slot.start_minute,
            ) = start;
            (
                snap.battery_pause_slot.end_hour,
                snap.battery_pause_slot.end_minute,
            ) = end;
            snap
        };
        let all_day = window((0, 0), (23, 59));
        assert!(hr318_blocks_discharge(&all_day, 0));
        assert!(hr318_blocks_discharge(&all_day, 23 * 60 + 58));
        assert!(hr318_blocks_discharge(&all_day, 23 * 60 + 59));
        // Any other end is still exclusive.
        assert!(!hr318_blocks_discharge(
            &window((0, 0), (23, 58)),
            23 * 60 + 58
        ));
        // Only HEM's own 00:00 start: a user's window keeps its own end, and
        // 23:59-23:59 is still empty (code review, 11 Dec, 2nd round, #6).
        assert!(!hr318_blocks_discharge(
            &window((16, 0), (23, 59)),
            23 * 60 + 59
        ));
        assert!(!hr318_blocks_discharge(
            &window((23, 59), (23, 59)),
            23 * 60 + 59
        ));
    }

    #[test]
    fn hr318_pause_charging_mode_never_blocks_discharge() {
        // HR318=1 pauses charging only; discharge/export is unaffected.
        let snap = InverterSnapshot {
            battery_pause_mode: 1,
            ..Default::default()
        };
        assert!(!hr318_blocks_discharge(&snap, 12 * 60));

        // Same for mode 0 (disabled) and unknown modes
        let snap = InverterSnapshot {
            battery_pause_mode: 0,
            ..Default::default()
        };
        assert!(!hr318_blocks_discharge(&snap, 12 * 60));
    }

    #[test]
    fn hr318_unconfigured_pause_slot_blocks_nothing() {
        // Mode 2 armed but no pause window configured → the full day is the
        // allowed demand window; export is not blocked.
        let snap = InverterSnapshot {
            battery_pause_mode: 2,
            battery_pause_slot: ScheduleSlot::default(),
            ..Default::default()
        };
        assert!(!hr318_blocks_discharge(&snap, 12 * 60));
        // Zero-length pause window also blocks nothing
        let snap = InverterSnapshot {
            battery_pause_mode: 2,
            battery_pause_slot: ScheduleSlot {
                enabled: true,
                start_hour: 12,
                start_minute: 0,
                end_hour: 12,
                end_minute: 0,
                target_soc: 4,
            },
            ..Default::default()
        };
        assert!(!hr318_blocks_discharge(&snap, 12 * 60));
    }

    /// Legacy AC-coupled AC3 (0x3001) honours HR318 alone: its Gen1
    /// firmware ignores or rejects the HR319/320 window registers, so an
    /// armed mode 2/3 pause blocks discharge regardless of the (unusable)
    /// pause slot. Window-capable families keep the existing semantics.
    #[test]
    fn hr318_mode_only_ac3_blocks_discharge_without_a_usable_window() {
        let disabled_slot = ScheduleSlot::default();
        // A junk slot the AC3 decoder would reject as an invalid HHMM window:
        // the window logic alone would never block, but the armed mode must.
        let junk_slot = ScheduleSlot {
            enabled: true,
            start_hour: 24,
            start_minute: 61,
            end_hour: 99,
            end_minute: 99,
            target_soc: 4,
        };

        let snap = InverterSnapshot {
            device_type: DeviceType::ACCoupled,
            firmware_version: "212".into(),
            battery_pause_mode: 2,
            battery_pause_slot: disabled_slot.clone(),
            ..Default::default()
        };
        assert!(hr318_blocks_discharge(&snap, 12 * 60));

        let snap = InverterSnapshot {
            device_type: DeviceType::ACCoupled,
            firmware_version: "212".into(),
            battery_pause_mode: 2,
            battery_pause_slot: junk_slot.clone(),
            ..Default::default()
        };
        assert!(hr318_blocks_discharge(&snap, 12 * 60));

        // Mode 3 (pause both) blocks discharge the same way.
        let snap = InverterSnapshot {
            device_type: DeviceType::ACCoupled,
            firmware_version: "212".into(),
            battery_pause_mode: 3,
            battery_pause_slot: disabled_slot.clone(),
            ..Default::default()
        };
        assert!(hr318_blocks_discharge(&snap, 12 * 60));

        // Review (10 Dec) #8: a firmware string not read yet (or misread)
        // parses as 0. The armed mode still blocks on a model with no window,
        // as it did before the ARM floor existed.
        for firmware in ["", "garbage"] {
            for device_type in [
                DeviceType::ACCoupled,
                DeviceType::ACCoupledMk2,
                DeviceType::Gen1Hybrid,
            ] {
                let snap = InverterSnapshot {
                    device_type,
                    firmware_version: firmware.into(),
                    battery_pause_mode: 2,
                    battery_pause_slot: junk_slot.clone(),
                    ..Default::default()
                };
                assert!(
                    hr318_blocks_discharge(&snap, 12 * 60),
                    "{device_type:?} firmware {firmware:?}"
                );
            }
        }
    }

    #[test]
    fn hr318_mode_only_blocking_is_gated_to_confirmed_ac3_models_and_modes() {
        let disabled_slot = ScheduleSlot::default();

        // AC3 Mk2 on ARM 200+ is mode-only too (issue #529): an armed mode
        // blocks despite the unusable window.
        let snap = InverterSnapshot {
            device_type: DeviceType::ACCoupledMk2,
            firmware_version: "212".into(),
            battery_pause_mode: 2,
            battery_pause_slot: disabled_slot.clone(),
            ..Default::default()
        };
        assert!(hr318_blocks_discharge(&snap, 12 * 60));

        // Below the confirmed ARM floor it has no pause path.
        let snap = InverterSnapshot {
            device_type: DeviceType::ACCoupledMk2,
            firmware_version: "199".into(),
            battery_pause_mode: 2,
            battery_pause_slot: disabled_slot.clone(),
            ..Default::default()
        };
        assert!(!hr318_blocks_discharge(&snap, 12 * 60));

        // Mode 1 pauses charging only; discharge is never blocked.
        let snap = InverterSnapshot {
            device_type: DeviceType::ACCoupled,
            battery_pause_mode: 1,
            battery_pause_slot: disabled_slot.clone(),
            ..Default::default()
        };
        assert!(!hr318_blocks_discharge(&snap, 12 * 60));

        // Mode 0 (no pause) blocks nothing, even on AC3.
        let snap = InverterSnapshot {
            device_type: DeviceType::ACCoupled,
            battery_pause_mode: 0,
            battery_pause_slot: disabled_slot.clone(),
            ..Default::default()
        };
        assert!(!hr318_blocks_discharge(&snap, 12 * 60));

        // A window-capable family keeps its window-based behaviour: an
        // unconfigured pause slot blocks nothing.
        let snap = InverterSnapshot {
            device_type: DeviceType::ACThreePhase,
            battery_pause_mode: 2,
            battery_pause_slot: disabled_slot.clone(),
            ..Default::default()
        };
        assert!(!hr318_blocks_discharge(&snap, 12 * 60));
    }

    #[test]
    fn hr318_pause_window_boundary_semantics() {
        // Pause window 04:00-03:00 (overnight). Minute 04:00 is paused
        // (inclusive start); minute 03:00 is released (exclusive end).
        let snap = InverterSnapshot {
            battery_pause_mode: 2,
            battery_pause_slot: ScheduleSlot {
                enabled: true,
                start_hour: 4,
                start_minute: 0,
                end_hour: 3,
                end_minute: 0,
                target_soc: 4,
            },
            ..Default::default()
        };
        assert!(
            hr318_blocks_discharge(&snap, 4 * 60),
            "pause starts at 04:00"
        );
        assert!(hr318_blocks_discharge(&snap, 23 * 60 + 59));
        assert!(hr318_blocks_discharge(&snap, 2 * 60 + 59));
        assert!(
            !hr318_blocks_discharge(&snap, 3 * 60),
            "pause ends at 03:00"
        );
        assert!(!hr318_blocks_discharge(&snap, 3 * 60 + 59));
    }

    #[test]
    fn timed_export_rearm_requires_exit_anchor_and_three_consecutive_polls() {
        let mut detector = TimedExportRearmDetector::default();

        // Startup with HR59 set (Timed Demand, a stale externally-created
        // mode, or another controller) must NEVER classify the device —
        // no HEM exit has been issued, so the register state is
        // unattributable.
        for _ in 0..10 {
            assert!(!detector.observe(true, true, false));
        }
        assert!(!detector.confirmed(), "unanchored HR59=1 must not classify");

        // HEM issues an exit: observation begins.
        detector.note_exit_written();
        // Exit write may still be in flight — HR59 still armed.
        assert!(!detector.observe(true, true, false));
        // Exit landed: HR59 reads 0.
        assert!(!detector.observe(true, false, false));

        // Unsolicited re-arm after the confirmed exit: three consecutive
        // outside-window polls confirm the fallback.
        assert!(!detector.observe(true, true, false), "first re-arm poll");
        assert!(!detector.observe(true, true, false), "second re-arm poll");
        assert!(
            detector.observe(true, true, false),
            "third re-arm poll confirms"
        );
        assert!(detector.confirmed());
    }

    #[test]
    fn timed_export_rearm_resets_on_non_qualifying_poll() {
        let mut detector = TimedExportRearmDetector::default();
        detector.note_exit_written();
        assert!(!detector.observe(true, false, false)); // exit confirmed off

        // Two qualifying re-arm polls
        assert!(!detector.observe(true, true, false));
        assert!(!detector.observe(true, true, false));

        // A poll inside the window does not qualify and drops the
        // observation back to the confirmed-off anchor (HEM's own entry
        // legitimately sets the register).
        assert!(!detector.observe(false, true, false));
        assert!(!detector.confirmed());

        // HR59=0 outside the window also resets (firmware behaviour normal)
        assert!(!detector.observe(true, true, false));
        assert!(!detector.observe(true, false, false));
        assert!(!detector.confirmed());
    }

    #[test]
    fn timed_export_rearm_ignores_polls_while_hem_boundary_write_pending() {
        let mut detector = TimedExportRearmDetector::default();
        detector.note_exit_written();
        assert!(!detector.observe(true, false, false)); // exit confirmed off

        // Outside window with HR59=1, but HEM's own entry batch may still be
        // in flight — these observations must not count toward classification.
        for _ in 0..10 {
            assert!(!detector.observe(true, true, true));
        }
        assert!(!detector.confirmed());

        // Once HEM's writes are confirmed complete, counting begins.
        assert!(!detector.observe(true, true, false));
        assert!(!detector.observe(true, true, false));
        assert!(!detector.confirmed(), "two clean polls is not enough");
        assert!(detector.observe(true, true, false));
    }

    #[test]
    fn timed_export_rearm_reset_clears_confirmation() {
        let mut detector = TimedExportRearmDetector::default();
        detector.note_exit_written();
        assert!(!detector.observe(true, false, false));
        for _ in 0..TIMED_EXPORT_REARM_CONFIRM_POLLS {
            assert!(detector.observe(true, true, false) || !detector.confirmed());
        }
        assert!(detector.confirmed());

        detector.reset();
        assert!(!detector.confirmed());
        // After a reset the anchor is gone: raw HR59=1 polls no longer count.
        assert!(
            !detector.observe(true, true, false),
            "counting restarts from Idle"
        );
    }

    #[test]
    fn timed_export_rearm_holds_repair_while_observing() {
        // `is_observing` gates the reconciler's outside-window repair writes:
        // while the detector waits for firmware to prove it re-arms, HEM must
        // not keep disarming the register itself — its own writes would reset
        // the consecutive count and the fallback could never be confirmed.
        let mut detector = TimedExportRearmDetector::default();
        assert!(!detector.is_observing(), "Idle is not observing");
        detector.note_exit_written();
        assert!(detector.is_observing(), "ExitWritten holds repair");
        assert!(!detector.observe(true, false, false));
        assert!(detector.is_observing(), "ExitConfirmedOff holds repair");
        assert!(!detector.observe(true, true, false));
        assert!(detector.is_observing(), "Observing holds repair");
    }

    #[test]
    fn timed_export_entry_write_ordering() {
        // Entry writes must be HR27=0 BEFORE HR59=1 (no re-arm fallback)
        let config = TimedExportConfig::default();
        let writes = build_timed_export_entry_writes(DeviceType::Gen3Hybrid, &config);
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0].address, HR_BATTERY_POWER_MODE);
        assert_eq!(writes[0].value, 0, "entry: max-power mode first");
        assert_eq!(writes[1].address, HR_ENABLE_DISCHARGE);
        assert_eq!(writes[1].value, 1, "entry: then arm discharge");
    }

    #[test]
    fn timed_export_exit_write_ordering() {
        // Exit writes must be HR59=0 BEFORE HR27=1 (no re-arm fallback)
        let config = TimedExportConfig::default();
        let writes = build_timed_export_exit_writes(DeviceType::Gen3Hybrid, &config);
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0].address, HR_ENABLE_DISCHARGE);
        assert_eq!(writes[0].value, 0, "exit: disarm discharge first");
        assert_eq!(writes[1].address, HR_BATTERY_POWER_MODE);
        assert_eq!(writes[1].value, 1, "exit: then restore Eco");
    }

    #[test]
    fn timed_export_rearm_fallback_entry_restores_slots_before_arming() {
        // With the re-arm fallback active, entry writes restore the physical
        // slots FIRST, then HR27=0, then HR59=1.
        let config = TimedExportConfig {
            schedule_enabled: true,
            slots: vec![ScheduleSlot {
                enabled: true,
                start_hour: 16,
                start_minute: 0,
                end_hour: 19,
                end_minute: 0,
                target_soc: 4,
            }],
            device_rearm_confirmed: true,
            stop_pending: false,
            floor_ended_slot: None,
        };
        let writes = build_timed_export_entry_writes(DeviceType::Gen3Hybrid, &config);

        // Slot 1 start + end, then HR27=0, then HR59=1
        let hr27_idx = writes
            .iter()
            .position(|w| w.address == HR_BATTERY_POWER_MODE)
            .expect("HR27 write present");
        let hr59_idx = writes
            .iter()
            .position(|w| w.address == HR_ENABLE_DISCHARGE)
            .expect("HR59 write present");
        assert!(hr27_idx < hr59_idx, "HR27=0 must precede HR59=1");
        assert!(hr27_idx >= 2, "slot restore writes must precede HR27");
        // Slot 1 registers (HR 56/57 for Gen3 single-phase)
        assert!(writes
            .iter()
            .any(|w| w.address == HR_DISCHARGE_SLOT_1_START));
        assert!(writes.iter().any(|w| w.address == HR_DISCHARGE_SLOT_1_END));
    }

    #[test]
    fn timed_export_fallback_restore_skips_disabled_slots_with_retained_times() {
        let slots = vec![ScheduleSlot {
            enabled: false,
            start_hour: 16,
            start_minute: 0,
            end_hour: 19,
            end_minute: 0,
            target_soc: 40,
        }];

        let writes = build_timed_export_slot_restore_writes(DeviceType::Gen3Hybrid, &slots);

        assert!(
            writes.is_empty(),
            "disabled slots must remain physically clear"
        );
    }

    #[test]
    fn timed_export_fallback_restore_includes_extended_target_soc() {
        let slots = vec![ScheduleSlot {
            enabled: true,
            start_hour: 16,
            start_minute: 0,
            end_hour: 19,
            end_minute: 0,
            target_soc: 63,
        }];

        let writes = build_timed_export_slot_restore_writes(DeviceType::Gen3Hybrid, &slots);

        assert!(writes.iter().any(|write| {
            write.address == crate::modbus::registers::HR_DISCHARGE_TARGET_SOC_1
                && write.value == 63
        }));
    }

    #[test]
    fn timed_export_rearm_fallback_exit_clears_slots_before_eco() {
        // With the re-arm fallback active the exit must clear the physical
        // slots BEFORE disarming HR59: the firmware this fallback defends
        // against re-asserts HR59=1 whenever a discharge slot register is
        // non-zero, so an HR59=0 written ahead of the clears is immediately
        // undone and the inverter never disarms. Correct order:
        // slot clears → HR59=0 → HR27=1.
        let config = TimedExportConfig {
            schedule_enabled: true,
            slots: vec![ScheduleSlot {
                enabled: true,
                start_hour: 16,
                start_minute: 0,
                end_hour: 19,
                end_minute: 0,
                target_soc: 4,
            }],
            device_rearm_confirmed: true,
            stop_pending: false,
            floor_ended_slot: None,
        };
        let writes = build_timed_export_exit_writes(DeviceType::Gen3Hybrid, &config);

        let hr59_idx = writes
            .iter()
            .position(|w| w.address == HR_ENABLE_DISCHARGE)
            .expect("HR59 write present");
        let hr27_idx = writes
            .iter()
            .position(|w| w.address == HR_BATTERY_POWER_MODE)
            .expect("HR27 write present");
        assert!(hr59_idx < hr27_idx, "HR59=0 must precede HR27=1");
        // Slot clears must come FIRST — before the HR59=0 disarm — so the
        // firmware has nothing left to re-arm HR59 from.
        let slot_clear_idx = writes
            .iter()
            .position(|w| w.address == HR_DISCHARGE_SLOT_1_START)
            .expect("slot clear write present");
        assert!(
            slot_clear_idx < hr59_idx,
            "slot clears must precede the HR59=0 disarm (re-arm firmware undoes a later disarm)"
        );
        // Slot 1 start cleared to 0
        let slot_start = writes
            .iter()
            .find(|w| w.address == HR_DISCHARGE_SLOT_1_START)
            .unwrap();
        assert_eq!(slot_start.value, 0, "cleared slot writes zero");
    }

    #[test]
    fn timed_export_future_slot_configured_not_active() {
        // A future slot should show as Configured, not Active
        let config = TimedExportConfig {
            schedule_enabled: true,
            slots: vec![ScheduleSlot {
                enabled: true,
                start_hour: 16,
                start_minute: 0,
                end_hour: 19,
                end_minute: 0,
                target_soc: 4,
            }],
            device_rearm_confirmed: false,
            stop_pending: false,
            floor_ended_slot: None,
        };
        let mut state = TimedExportState::Off;

        // At 10:00 (before 16:00): should be Configured, not Active
        let snap = InverterSnapshot {
            battery_power_mode: 1,
            enable_discharge: false,
            battery_pause_mode: 0,
            ..Default::default()
        };
        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            10 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(decision.new_state, TimedExportState::Configured));
        assert!(
            decision.writes.is_empty(),
            "no writes needed for future slot"
        );
    }

    #[test]
    fn timed_export_hr59_alone_not_sufficient_for_export() {
        // Regression test: HR59=1 with HR27=1 is Timed Demand, not Timed Export
        let config = TimedExportConfig {
            schedule_enabled: true,
            slots: vec![ScheduleSlot {
                enabled: true,
                start_hour: 16,
                start_minute: 0,
                end_hour: 19,
                end_minute: 0,
                target_soc: 4,
            }],
            device_rearm_confirmed: false,
            stop_pending: false,
            floor_ended_slot: None,
        };

        // Snapshot with HR59=1 but HR27=1 (Timed Demand state)
        let snap = InverterSnapshot {
            battery_power_mode: 1,
            enable_discharge: true,
            battery_pause_mode: 0,
            ..Default::default()
        };

        // State machine starts in Entering (entry writes queued)
        let mut state = TimedExportState::Entering {
            polls_waiting: 0,
            retries: 0,
        };

        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            16 * 60 + 30,
            DeviceType::Gen3Hybrid,
        );
        // Should NOT confirm Active with HR27=1
        assert!(!matches!(decision.new_state, TimedExportState::Active));
    }

    fn te_config_enabled() -> TimedExportConfig {
        TimedExportConfig {
            schedule_enabled: true,
            slots: vec![ScheduleSlot {
                enabled: true,
                start_hour: 16,
                start_minute: 0,
                end_hour: 19,
                end_minute: 0,
                target_soc: 4,
            }],
            device_rearm_confirmed: false,
            stop_pending: false,
            floor_ended_slot: None,
        }
    }

    fn eco_snapshot() -> InverterSnapshot {
        InverterSnapshot {
            battery_power_mode: 1,
            enable_discharge: false,
            battery_pause_mode: 0,
            ..Default::default()
        }
    }

    fn export_armed_snapshot() -> InverterSnapshot {
        InverterSnapshot {
            battery_power_mode: 0,
            enable_discharge: true,
            battery_pause_mode: 0,
            ..Default::default()
        }
    }

    fn issue_501_config() -> TimedExportConfig {
        TimedExportConfig {
            schedule_enabled: true,
            slots: vec![ScheduleSlot {
                enabled: true,
                start_hour: 7,
                start_minute: 0,
                end_hour: 8,
                end_minute: 0,
                target_soc: 20,
            }],
            device_rearm_confirmed: true,
            stop_pending: false,
            floor_ended_slot: None,
        }
    }

    /// One decision at 06:50, before the 07:00–08:00 window, given whether
    /// the previous read also wasn't Eco.
    fn issue_501_decide(
        snap: &InverterSnapshot,
        config: &TimedExportConfig,
        state: &mut TimedExportState,
        repair_confirmed: bool,
    ) -> TimedExportDecision {
        check_timed_export(
            snap,
            config,
            state,
            6 * 60 + 50,
            DeviceType::Gen2Hybrid,
            TimedExportWriteOutcome::NoneIssued,
            RepairReadContext {
                rearm_observation_in_progress: false,
                repair_confirmed,
            },
        )
    }

    #[test]
    fn timed_export_waits_for_a_second_non_eco_read_before_repairing() {
        // Issue #501: one read outside the window showed the inverter armed,
        // four seconds after it read Eco. A single read is not enough.
        let config = issue_501_config();
        let snap = export_armed_snapshot();
        let mut state = TimedExportState::Configured;
        let first = issue_501_decide(&snap, &config, &mut state, false);
        assert!(first.writes.is_empty(), "first read: {:?}", first.writes);
        assert_eq!(first.new_state, TimedExportState::Configured);
        let message = first.log_message.expect("the first sighting is logged");
        assert!(
            message.contains("HR27=0") && message.contains("discharge enable=1"),
            "{message}"
        );

        let second = issue_501_decide(&snap, &config, &mut state, true);
        assert!(second.is_exit_transition);
        assert!(!second.writes.is_empty());
        let message = second.log_message.expect("the repair is logged");
        assert!(
            message.contains("repair")
                && message.contains("HR27=0")
                && message.contains("discharge enable=1")
                && message.contains("discharge slot set=no"),
            "{message}"
        );
    }

    #[test]
    fn timed_export_startup_repair_waits_for_a_second_non_eco_read() {
        let config = issue_501_config();
        let snap = export_armed_snapshot();
        let mut state = TimedExportState::Off;
        let first = issue_501_decide(&snap, &config, &mut state, false);
        assert!(first.writes.is_empty(), "first read: {:?}", first.writes);
        assert_eq!(first.new_state, TimedExportState::Configured);

        let mut state = TimedExportState::Off;
        let confirmed = issue_501_decide(&snap, &config, &mut state, true);
        assert!(confirmed.is_exit_transition);
        assert!(confirmed.log_message.unwrap().contains("HR27=0"));
    }

    #[test]
    fn timed_export_stopped_schedule_repair_waits_for_a_second_non_eco_read() {
        let config = TimedExportConfig {
            schedule_enabled: false,
            ..issue_501_config()
        };
        let snap = export_armed_snapshot();
        let mut state = TimedExportState::Off;
        let first = issue_501_decide(&snap, &config, &mut state, false);
        assert!(first.writes.is_empty(), "first read: {:?}", first.writes);
        assert_eq!(first.new_state, TimedExportState::Off);

        let mut state = TimedExportState::Off;
        let confirmed = issue_501_decide(&snap, &config, &mut state, true);
        assert!(confirmed.is_exit_transition);
        assert!(confirmed.log_message.unwrap().contains("HR27=0"));
    }

    #[test]
    fn timed_export_stop_pending_repair_does_not_wait() {
        // HEM's own unfinished stop is not a reading to doubt.
        let config = TimedExportConfig {
            schedule_enabled: false,
            stop_pending: true,
            ..issue_501_config()
        };
        let mut state = TimedExportState::Off;
        let decision = issue_501_decide(&export_armed_snapshot(), &config, &mut state, false);
        assert!(!decision.writes.is_empty());
    }

    fn armed_at(time: &str) -> InverterSnapshot {
        InverterSnapshot {
            inverter_time: time.into(),
            ..export_armed_snapshot()
        }
    }

    #[test]
    fn repair_reads_needs_two_candidate_reads_in_a_row() {
        let mut reads = RepairReads::default();
        let previous = reads.begin_poll();
        assert!(previous.is_none(), "nothing judged yet");
        assert!(!reads.judge(previous, true, &armed_at("2026-11-21 06:50:04")));
        let previous = reads.begin_poll();
        assert!(reads.judge(previous, true, &armed_at("2026-11-21 06:50:42")));

        // A poll whose read failed judges nothing, which breaks the run.
        let _failed_poll = reads.begin_poll();
        let previous = reads.begin_poll();
        assert!(!reads.judge(previous, true, &armed_at("2026-11-21 06:52:00")));
    }

    #[test]
    fn repair_reads_ignores_reads_that_were_not_candidates() {
        // Review finding: a legitimate export (here, not a candidate) followed
        // by one bad candidate read is only the first of two.
        let mut reads = RepairReads::default();
        let previous = reads.begin_poll();
        assert!(!reads.judge(previous, false, &armed_at("2026-11-21 06:50:04")));
        let previous = reads.begin_poll();
        assert!(!reads.judge(previous, true, &armed_at("2026-11-21 06:50:42")));
    }

    #[test]
    fn repair_reads_needs_the_same_shape_twice() {
        let mut reads = RepairReads::default();
        let previous = reads.begin_poll();
        reads.judge(previous, true, &armed_at("2026-11-21 06:50:04"));
        let previous = reads.begin_poll();
        let other_shape = InverterSnapshot {
            battery_power_mode: 1,
            enable_discharge: true,
            inverter_time: "2026-11-21 06:50:42".into(),
            ..Default::default()
        };
        assert!(!reads.judge(previous, true, &other_shape));
    }

    #[test]
    fn repair_reads_does_not_confirm_a_repeated_frame() {
        // A dongle repeating a frozen frame repeats the inverter's clock.
        let mut reads = RepairReads::default();
        let previous = reads.begin_poll();
        reads.judge(previous, true, &armed_at("2026-11-21 06:50:04"));
        let previous = reads.begin_poll();
        assert!(!reads.judge(previous, true, &armed_at("2026-11-21 06:50:04")));
        // The next fresh frame with the same shape confirms.
        let previous = reads.begin_poll();
        assert!(reads.judge(previous, true, &armed_at("2026-11-21 06:50:40")));
    }

    #[test]
    fn repair_reads_uses_the_shape_alone_without_a_clock() {
        let mut reads = RepairReads::default();
        let previous = reads.begin_poll();
        reads.judge(previous, true, &armed_at(""));
        let previous = reads.begin_poll();
        assert!(reads.judge(previous, true, &armed_at("")));
    }

    #[test]
    fn repair_reads_needs_two_fresh_reads_after_a_repair() {
        let mut reads = RepairReads::default();
        let previous = reads.begin_poll();
        reads.judge(previous, true, &armed_at("2026-11-21 06:50:04"));
        let previous = reads.begin_poll();
        assert!(reads.judge(previous, true, &armed_at("2026-11-21 06:50:40")));
        reads.forget();
        let previous = reads.begin_poll();
        assert!(!reads.judge(previous, true, &armed_at("2026-11-21 06:51:15")));
    }

    #[test]
    fn repair_candidate_skips_another_controllers_export() {
        // Review finding: a stopped schedule with Agile/Cosy exporting through
        // its own discharge slot is not a repair candidate, so one corrupt
        // read with the slot zeroed can't count as the second read.
        let config = TimedExportConfig {
            schedule_enabled: false,
            ..issue_501_config()
        };
        let mut agile = export_armed_snapshot();
        agile.discharge_slots[0] = configured_slot();
        assert!(!outside_window_repair_candidate(
            &config,
            &TimedExportState::Off,
            &agile,
            17 * 60
        ));
        assert!(outside_window_repair_candidate(
            &config,
            &TimedExportState::Off,
            &export_armed_snapshot(),
            17 * 60
        ));
        // A stopped schedule's kept 07:00–08:00 window doesn't hide residue.
        assert!(outside_window_repair_candidate(
            &config,
            &TimedExportState::Off,
            &export_armed_snapshot(),
            7 * 60 + 30
        ));
        // HEM's own pending stop is repaired without waiting, not a candidate.
        let stopping = TimedExportConfig {
            stop_pending: true,
            ..config.clone()
        };
        assert!(!outside_window_repair_candidate(
            &stopping,
            &TimedExportState::Off,
            &export_armed_snapshot(),
            17 * 60
        ));
    }

    #[test]
    fn repair_candidate_follows_the_enabled_schedule_windows() {
        let config = issue_501_config();
        let armed = export_armed_snapshot();
        for state in [TimedExportState::Off, TimedExportState::Configured] {
            assert!(outside_window_repair_candidate(
                &config,
                &state,
                &armed,
                6 * 60 + 50
            ));
            assert!(
                !outside_window_repair_candidate(&config, &state, &armed, 7 * 60 + 30),
                "an in-window export is the schedule's own"
            );
        }
        assert!(!outside_window_repair_candidate(
            &config,
            &TimedExportState::Active,
            &armed,
            6 * 60 + 50
        ));
        assert!(!outside_window_repair_candidate(
            &config,
            &TimedExportState::Configured,
            &eco_snapshot(),
            6 * 60 + 50
        ));
    }

    // ---- 27 Nov: another controller's export set-up (issue #501) ----

    /// The inverter as Axle left it at 14:50 on 27 Nov: Eco off, discharge
    /// on, discharge slot 1 15:00-16:00, AC charging off inside the
    /// 13:00-15:59 charge slot.
    fn axle_armed_snapshot(inverter_time: &str) -> InverterSnapshot {
        let mut snap = InverterSnapshot {
            enable_charge: false,
            inverter_time: inverter_time.into(),
            ..export_armed_snapshot()
        };
        snap.discharge_slots[0] = ScheduleSlot {
            enabled: true,
            start_hour: 15,
            start_minute: 0,
            end_hour: 16,
            end_minute: 0,
            target_soc: 4,
        };
        snap.charge_slots[0] = ScheduleSlot {
            enabled: true,
            start_hour: 13,
            start_minute: 0,
            end_hour: 15,
            end_minute: 59,
            target_soc: 100,
        };
        snap
    }

    /// HEM's Saving Session booking for the same 15:00-16:00.
    fn saving_session_config() -> TimedExportConfig {
        TimedExportConfig {
            slots: vec![ScheduleSlot {
                enabled: true,
                start_hour: 15,
                start_minute: 0,
                end_hour: 16,
                end_minute: 0,
                target_soc: 20,
            }],
            ..issue_501_config()
        }
    }

    fn decide_at(
        snap: &InverterSnapshot,
        state: &mut TimedExportState,
        minute: u16,
    ) -> TimedExportDecision {
        check_timed_export(
            snap,
            &saving_session_config(),
            state,
            minute,
            DeviceType::Gen2Hybrid,
            TimedExportWriteOutcome::NoneIssued,
            RepairReadContext {
                rearm_observation_in_progress: false,
                repair_confirmed: true,
            },
        )
    }

    #[test]
    fn an_error_retry_leaves_another_controllers_imminent_export_alone() {
        // Second code review of #501: a recoverable Error retries its exit
        // after 30 polls. Outside HEM's window that retry is an Eco write
        // too, and must stand back from Axle's set-up like the repairs do.
        let error = |polls| TimedExportState::Error {
            reason: "earlier exit not confirmed".into(),
            recoverable: true,
            polls,
        };
        let axle = axle_armed_snapshot("2026-11-27 14:50:42");
        let mut state = error(TIMED_EXPORT_ERROR_RETRY_POLLS - 1);
        let decision = decide_at(&axle, &mut state, 14 * 60 + 50);
        assert!(decision.writes.is_empty(), "{decision:?}");
        assert!(
            matches!(
                state,
                TimedExportState::Error {
                    recoverable: true,
                    ..
                }
            ),
            "{state:?}"
        );
        assert!(
            stands_back_for_other_export(&saving_session_config(), &state, &axle, 14 * 60 + 50)
                .is_some(),
            "and the clash is noted"
        );
        // Further ahead the retry still goes out, so a stale arm is cleared.
        let mut state = error(TIMED_EXPORT_ERROR_RETRY_POLLS - 1);
        let decision = decide_at(&axle, &mut state, 14 * 60 + 15);
        assert!(!decision.writes.is_empty(), "{decision:?}");
    }

    #[test]
    fn another_controllers_export_is_the_armed_slot_running_or_imminent() {
        let axle = axle_armed_snapshot("2026-11-27 14:50:42");
        let times = |slot: Option<ScheduleSlot>| {
            slot.map(|s| (s.start_hour, s.start_minute, s.end_hour, s.end_minute))
        };
        assert_eq!(
            times(other_controller_export(&axle, 14 * 60 + 50, false)),
            Some((15, 0, 16, 0))
        );
        assert!(
            other_controller_export(&axle, 14 * 60 + 50, true).is_none(),
            "HEM's own arm is never the other controller's"
        );
        assert!(
            other_controller_export(&axle, 14 * 60 + 20, false).is_none(),
            "further ahead than the lead"
        );
        let eco = InverterSnapshot {
            battery_power_mode: 1,
            ..axle.clone()
        };
        assert!(other_controller_export(&eco, 14 * 60 + 50, false).is_none());
        let mut slotless = axle;
        slotless.discharge_slots[0] = ScheduleSlot::default();
        assert!(other_controller_export(&slotless, 14 * 60 + 50, false).is_none());
    }

    #[test]
    fn another_controllers_imminent_export_is_not_a_repair_candidate() {
        let config = saving_session_config();
        let axle = axle_armed_snapshot("2026-11-27 14:50:42");
        for state in [TimedExportState::Off, TimedExportState::Configured] {
            assert!(
                !outside_window_repair_candidate(&config, &state, &axle, 14 * 60 + 50),
                "{state:?}: ten minutes before its slot"
            );
            assert!(
                outside_window_repair_candidate(&config, &state, &axle, 14 * 60 + 20),
                "{state:?}: forty minutes ahead is still repaired"
            );
            assert!(
                outside_window_repair_candidate(
                    &config,
                    &state,
                    &export_armed_snapshot(),
                    14 * 60 + 50
                ),
                "{state:?}: slotless is still repaired"
            );
        }
    }

    #[test]
    fn timed_export_leaves_another_controllers_imminent_export_alone() {
        let axle = axle_armed_snapshot("2026-11-27 14:50:42");
        for start in [TimedExportState::Off, TimedExportState::Configured] {
            let mut state = start.clone();
            let decision = decide_at(&axle, &mut state, 14 * 60 + 50);
            assert!(decision.writes.is_empty(), "{start:?}: {decision:?}");
            assert!(!decision.is_exit_transition, "{start:?}");
            assert_eq!(state, TimedExportState::Configured, "{start:?}");
        }
    }

    #[test]
    fn hem_still_arms_its_own_window_over_another_controllers_set_up() {
        let axle = axle_armed_snapshot("2026-11-27 15:00:30");
        let mut state = TimedExportState::Configured;
        let decision = decide_at(&axle, &mut state, 15 * 60);
        assert!(!decision.writes.is_empty(), "{decision:?}");
        assert!(
            matches!(state, TimedExportState::Entering { .. }),
            "{state:?}"
        );
    }

    #[test]
    fn another_controllers_set_up_left_after_its_slot_is_repaired() {
        let axle = axle_armed_snapshot("2026-11-27 16:05:00");
        let mut state = TimedExportState::Configured;
        let decision = decide_at(&axle, &mut state, 16 * 60 + 5);
        assert!(decision.is_exit_transition, "{decision:?}");
        assert!(!decision.writes.is_empty());
    }

    #[test]
    fn a_repair_over_an_export_set_up_further_ahead_says_how_far() {
        let axle = axle_armed_snapshot("2026-11-27 14:15:00");
        let mut state = TimedExportState::Configured;
        let decision = decide_at(&axle, &mut state, 14 * 60 + 15);
        assert!(decision.is_exit_transition, "{decision:?}");
        let message = decision.log_message.expect("the repair is logged");
        assert!(
            message.contains("set up 45 min before its slot (15:00-16:00)"),
            "{message}"
        );

        // Slotless: nothing to measure from.
        let mut state = TimedExportState::Configured;
        let decision = decide_at(&export_armed_snapshot(), &mut state, 14 * 60 + 15);
        let message = decision.log_message.expect("the repair is logged");
        assert!(!message.contains("before its slot"), "{message}");
    }

    #[test]
    fn a_deferred_read_never_counts_as_the_first_of_two() {
        let config = saving_session_config();
        let state = TimedExportState::Configured;
        let mut reads = RepairReads::default();
        let judge = |reads: &mut RepairReads, time: &str, minute: u16| {
            let snap = axle_armed_snapshot(time);
            let previous = reads.begin_poll();
            let candidate = outside_window_repair_candidate(&config, &state, &snap, minute);
            reads.judge(previous, candidate, &snap)
        };
        // 14:59 stands back, so the first read after the slot starts a new pair.
        assert!(!judge(&mut reads, "2026-11-27 14:59:50", 14 * 60 + 59));
        assert!(!judge(&mut reads, "2026-11-27 16:00:20", 16 * 60));
        assert!(judge(&mut reads, "2026-11-27 16:00:55", 16 * 60));
    }

    #[test]
    fn another_controllers_arm_is_not_firmware_rearm_evidence() {
        let axle = axle_armed_snapshot("2026-11-27 14:50:42");
        let firmware = InverterSnapshot {
            battery_power_mode: 1,
            ..axle.clone()
        };
        let landed = InverterSnapshot {
            enable_discharge: false,
            ..firmware.clone()
        };
        let mut detector = TimedExportRearmDetector::default();
        detector.note_exit_written();
        observe_rearm(&mut detector, true, &landed, 14 * 60 + 40, false);
        for minute in 14 * 60 + 41..14 * 60 + 50 {
            assert!(!observe_rearm(&mut detector, true, &axle, minute, false));
        }
        // 45 minutes ahead is no imminent set-up, so it counts as before;
        // so does firmware re-arm, which sets HR59 but leaves Eco (HR27=1).
        let mut detector = TimedExportRearmDetector::default();
        detector.note_exit_written();
        observe_rearm(&mut detector, true, &landed, 14 * 60 + 10, false);
        let counted: Vec<bool> = [(&axle, 15), (&firmware, 16), (&firmware, 17)]
            .into_iter()
            .map(|(snap, m)| observe_rearm(&mut detector, true, snap, 14 * 60 + m, false))
            .collect();
        assert_eq!(counted, [false, false, true]);
    }

    #[test]
    fn another_controllers_set_up_never_confirms_hems_exit() {
        // Code review of #501: HEM exits its 14:00-14:30 window but the first
        // read still shows discharge on, with Axle's 15:00 slot 20 minutes
        // away. That read must not count as "our exit landed", or later
        // firmware-looking reads could confirm re-arm firmware that isn't.
        let axle = axle_armed_snapshot("2026-11-27 14:40:02");
        let mut detector = TimedExportRearmDetector::default();
        detector.note_exit_written();
        assert!(!observe_rearm(
            &mut detector,
            true,
            &axle,
            14 * 60 + 40,
            false
        ));
        let firmware_looking = InverterSnapshot {
            battery_power_mode: 1,
            ..axle
        };
        for minute in [14 * 60 + 41, 14 * 60 + 42, 14 * 60 + 43] {
            assert!(
                !observe_rearm(&mut detector, true, &firmware_looking, minute, false),
                "the exit was never seen to land, so nothing counts at {minute}"
            );
        }
        // Once the exit is seen to land, firmware re-arming still counts.
        let landed = InverterSnapshot {
            enable_discharge: false,
            ..firmware_looking.clone()
        };
        assert!(!observe_rearm(
            &mut detector,
            true,
            &landed,
            14 * 60 + 44,
            false
        ));
        let confirmed: Vec<bool> = [45, 46, 47]
            .into_iter()
            .map(|m| observe_rearm(&mut detector, true, &firmware_looking, 14 * 60 + m, false))
            .collect();
        assert_eq!(confirmed, [false, false, true]);
    }

    #[test]
    fn first_doubtful_reads_are_logged_with_their_registers() {
        for (config, start) in [
            (issue_501_config(), TimedExportState::Configured),
            (issue_501_config(), TimedExportState::Off),
            (
                TimedExportConfig {
                    schedule_enabled: false,
                    ..issue_501_config()
                },
                TimedExportState::Off,
            ),
        ] {
            let mut state = start.clone();
            let decision = issue_501_decide(&export_armed_snapshot(), &config, &mut state, false);
            assert!(decision.writes.is_empty());
            let message = decision.log_message.expect("logged");
            assert!(
                message.starts_with("not in Eco outside a window (read HR27=0"),
                "{start:?}: {message}"
            );
        }
    }

    #[test]
    fn timed_export_startup_outside_window_repairs_export_armed_registers() {
        // A process that stopped mid-export restarts outside the window with
        // HR27=0/HR59=1 still latched. The reconciler must repair to the Eco
        // baseline instead of silently going Configured (code-review
        // finding: startup left HR27=0 indefinitely).
        let config = te_config_enabled();
        let mut state = TimedExportState::Off;
        let snap = export_armed_snapshot();

        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            10 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(
            decision.new_state,
            TimedExportState::Exiting { .. }
        ));
        assert!(decision.is_exit_transition);
        assert!(!decision.writes.is_empty(), "repair writes must be issued");
    }

    #[test]
    fn timed_export_slotless_repair_defers_to_populated_agile_slots() {
        let config = TimedExportConfig {
            schedule_enabled: true,
            slots: Vec::new(),
            device_rearm_confirmed: false,
            stop_pending: false,
            floor_ended_slot: None,
        };
        let mut state = TimedExportState::Off;
        let mut snapshot = export_armed_snapshot();
        snapshot.discharge_slots[0] = ScheduleSlot {
            enabled: true,
            start_hour: 16,
            start_minute: 0,
            end_hour: 19,
            end_minute: 0,
            target_soc: 4,
        };

        // Agile may have populated the physical slot bank while HEM's
        // Timed Export schedule has no configured slots. The Off repair must
        // not replace Agile's schedule with Eco.
        let decision = check_timed_export_with_defaults(
            &snapshot,
            &config,
            &mut state,
            12 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(decision.writes.is_empty());
        assert_eq!(state, TimedExportState::Off);
    }

    #[test]
    fn timed_export_configured_repairs_export_armed_outside_window() {
        // Outside a window but the registers say export is still armed
        // (another controller, failed exit): idempotent repair.
        let config = te_config_enabled();
        let mut state = TimedExportState::Configured;
        let snap = export_armed_snapshot();

        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            10 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(
            decision.new_state,
            TimedExportState::Exiting { .. }
        ));
        assert!(decision.is_exit_transition);
    }

    #[test]
    fn timed_export_off_repairs_export_armed_when_schedule_disabled() {
        let mut config = te_config_enabled();
        config.schedule_enabled = false;
        let mut state = TimedExportState::Off;
        let snap = export_armed_snapshot();

        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            10 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(
            decision.new_state,
            TimedExportState::Exiting { .. }
        ));
        assert!(!decision.writes.is_empty());
    }

    #[test]
    fn timed_export_does_not_clobber_external_discharge_slot_when_disabled() {
        // Agile and manual Timed Discharge share the export-shaped mode
        // registers. A managed Timed Export schedule that is off must leave a
        // populated physical slot alone so another controller can own it.
        let mut config = te_config_enabled();
        config.schedule_enabled = false;
        config.slots.clear();
        let mut state = TimedExportState::Off;
        let mut snap = export_armed_snapshot();
        snap.discharge_slots[0] = configured_slot();

        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            10 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(decision.new_state, TimedExportState::Off));
        assert!(
            decision.writes.is_empty(),
            "disabled Timed Export must not clear another controller's slot"
        );
    }

    #[test]
    fn timed_export_stays_quiet_when_agile_arms_after_stop_with_retained_slots() {
        // The blocking oscillation from code review: Stop retains the
        // desired slots in config and (outside the re-arm fallback) leaves
        // the physical slot registers populated. Agile Full then arms
        // HR27=0/HR59=1 plus its own slot 1, so the readback is
        // export-armed with a populated physical slot. The Off repair
        // must not fire: HEM would disarm this poll, Agile would re-arm
        // the next, and the inverter would flap export↔Eco forever. A
        // populated physical slot while the schedule is disabled means
        // another controller owns the registers.
        let mut config = te_config_enabled();
        config.schedule_enabled = false; // stopped, desired slots retained
        let mut state = TimedExportState::Off;
        let mut snap = export_armed_snapshot(); // Agile armed export
        snap.discharge_slots[0] = configured_slot(); // Agile's slot 1

        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            10 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(decision.new_state, TimedExportState::Off));
        assert!(
            decision.writes.is_empty(),
            "disabled Timed Export must not fight another controller's armed export"
        );
        assert!(!decision.is_exit_transition);
    }

    #[test]
    fn timed_export_failed_stop_disarm_stays_repairable_while_disabled() {
        // CODE_REVIEW.md finding 2: a Stop whose disarm writes failed
        // persists schedule_enabled=false and arms the machine into
        // Exiting. The physical slots are still populated (non-re-arm
        // firmware keeps them), but they are residue of HEM's own
        // incomplete stop — the reconciler must keep re-issuing the exit
        // writes instead of mistaking them for an external owner.
        let mut config = te_config_enabled();
        config.schedule_enabled = false; // stop persisted; disarm failed
        let mut state = TimedExportState::Exiting {
            polls_waiting: 0,
            retries: 0,
        };
        let mut snap = export_armed_snapshot();
        snap.discharge_slots[0] = configured_slot();

        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            10 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(
            matches!(decision.new_state, TimedExportState::Exiting { .. }),
            "a failed stop must keep its exit pending, not fold to Off"
        );
        assert!(
            !decision.writes.is_empty(),
            "a failed stop's disarm must stay eligible for repair while the schedule is disabled"
        );
        assert!(decision.is_exit_transition);
    }

    #[test]
    fn timed_export_failed_stop_exit_completes_to_off_once_eco_confirmed() {
        // Once the retried disarm lands, the disabled-schedule Exiting state
        // settles into Off — even with a residue physical slot still
        // configured on the inverter.
        let mut config = te_config_enabled();
        config.schedule_enabled = false;
        let mut state = TimedExportState::Exiting {
            polls_waiting: 0,
            retries: 0,
        };
        let mut snap = eco_snapshot();
        snap.discharge_slots[0] = configured_slot();

        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            10 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(decision.new_state, TimedExportState::Off));
        assert!(decision.writes.is_empty());
    }

    #[test]
    fn timed_export_failed_stop_exit_retry_is_bounded() {
        // The failed-stop repair is bounded by the shared Exiting retry
        // budget: persistent write failures surface Error rather than
        // retrying forever.
        let mut config = te_config_enabled();
        config.schedule_enabled = false;
        let mut state = TimedExportState::Exiting {
            polls_waiting: 0,
            retries: 0,
        };
        let mut snap = export_armed_snapshot();
        snap.discharge_slots[0] = configured_slot();

        for _ in 0..(TIMED_EXPORT_MAX_WRITE_RETRIES + 1) {
            let _ = check_timed_export(
                &snap,
                &config,
                &mut state,
                10 * 60,
                DeviceType::Gen3Hybrid,
                TimedExportWriteOutcome::Failed,
                RepairReadContext {
                    rearm_observation_in_progress: false,
                    repair_confirmed: true,
                },
            );
        }
        assert!(
            matches!(state, TimedExportState::Error { .. }),
            "persistent exit-write failures must surface Error, got {state:?}"
        );
    }

    #[test]
    fn timed_export_repairs_partial_export_mode_when_schedule_is_disabled() {
        // A failed/partial transition can leave HR27 in export mode while
        // the model-specific discharge-enable register is already clear.
        // That is still outside the Eco baseline and must be repaired.
        let mut config = te_config_enabled();
        config.schedule_enabled = false;
        let mut state = TimedExportState::Off;
        let mut snap = eco_snapshot();
        snap.battery_power_mode = 0;
        snap.enable_discharge = false;

        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            10 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(
            decision.new_state,
            TimedExportState::Exiting { .. }
        ));
        assert!(decision.is_exit_transition);
        assert_eq!(decision.writes[0].address, HR_ENABLE_DISCHARGE);
        assert_eq!(decision.writes[1].address, HR_BATTERY_POWER_MODE);
    }

    #[test]
    fn timed_export_repair_held_while_rearm_observing() {
        // While the re-arm detector deliberately holds repair writes to
        // observe firmware behaviour, the machine must not disarm again —
        // its own writes would keep resetting the register.
        let config = te_config_enabled();
        let mut state = TimedExportState::Configured;
        let snap = export_armed_snapshot();

        let decision = check_timed_export(
            &snap,
            &config,
            &mut state,
            10 * 60,
            DeviceType::Gen3Hybrid,
            TimedExportWriteOutcome::NoneIssued,
            RepairReadContext {
                rearm_observation_in_progress: true,
                repair_confirmed: true,
            },
        );
        assert!(matches!(decision.new_state, TimedExportState::Configured));
        assert!(
            decision.writes.is_empty(),
            "repair must be held while observing"
        );
    }

    #[test]
    fn timed_export_entering_retries_failed_writes_then_errors() {
        let config = te_config_enabled();
        let mut state = TimedExportState::Entering {
            polls_waiting: 0,
            retries: 0,
        };
        let snap = eco_snapshot(); // entry never confirms

        // Each failed write batch retries on the next poll...
        for expected_retry in 1..=TIMED_EXPORT_MAX_WRITE_RETRIES {
            let decision = check_timed_export(
                &snap,
                &config,
                &mut state,
                16 * 60 + 30,
                DeviceType::Gen3Hybrid,
                TimedExportWriteOutcome::Failed,
                RepairReadContext {
                    rearm_observation_in_progress: false,
                    repair_confirmed: true,
                },
            );
            assert_eq!(
                decision.writes.len(),
                2,
                "failed entry writes must be re-issued (retry {expected_retry})"
            );
        }

        // ...and once the retry budget is exhausted the machine surfaces Error.
        let decision = check_timed_export(
            &snap,
            &config,
            &mut state,
            16 * 60 + 30,
            DeviceType::Gen3Hybrid,
            TimedExportWriteOutcome::Failed,
            RepairReadContext {
                rearm_observation_in_progress: false,
                repair_confirmed: true,
            },
        );
        assert!(matches!(decision.new_state, TimedExportState::Error { .. }));
        assert!(decision.writes.is_empty());
    }

    #[test]
    fn timed_export_entering_reissues_after_confirmation_grace() {
        // Successful-but-unconfirmed writes are given a readback grace
        // period before being re-issued (readback can lag a poll cycle).
        let config = te_config_enabled();
        let mut state = TimedExportState::Entering {
            polls_waiting: 0,
            retries: 0,
        };
        let snap = eco_snapshot();

        // Grace polls: no re-issue.
        for _ in 0..TIMED_EXPORT_CONFIRM_GRACE_POLLS {
            let decision = check_timed_export(
                &snap,
                &config,
                &mut state,
                16 * 60 + 30,
                DeviceType::Gen3Hybrid,
                TimedExportWriteOutcome::Succeeded,
                RepairReadContext {
                    rearm_observation_in_progress: false,
                    repair_confirmed: true,
                },
            );
            assert!(decision.writes.is_empty(), "grace period must not re-issue");
        }

        // After the grace period the batch is re-issued.
        let decision = check_timed_export(
            &snap,
            &config,
            &mut state,
            16 * 60 + 30,
            DeviceType::Gen3Hybrid,
            TimedExportWriteOutcome::Succeeded,
            RepairReadContext {
                rearm_observation_in_progress: false,
                repair_confirmed: true,
            },
        );
        assert_eq!(
            decision.writes.len(),
            2,
            "unconfirmed entry re-issued after grace"
        );
    }

    #[test]
    fn timed_export_exit_retries_failed_writes_then_errors() {
        let config = te_config_enabled();
        let mut state = TimedExportState::Exiting {
            polls_waiting: 0,
            retries: 0,
        };
        let snap = export_armed_snapshot(); // exit never confirms

        for _ in 0..TIMED_EXPORT_MAX_WRITE_RETRIES {
            let decision = check_timed_export(
                &snap,
                &config,
                &mut state,
                20 * 60,
                DeviceType::Gen3Hybrid,
                TimedExportWriteOutcome::Failed,
                RepairReadContext {
                    rearm_observation_in_progress: false,
                    repair_confirmed: true,
                },
            );
            assert_eq!(
                decision.writes.len(),
                2,
                "failed exit writes must be re-issued"
            );
            assert!(decision.is_exit_transition);
        }

        let decision = check_timed_export(
            &snap,
            &config,
            &mut state,
            20 * 60,
            DeviceType::Gen3Hybrid,
            TimedExportWriteOutcome::Failed,
            RepairReadContext {
                rearm_observation_in_progress: false,
                repair_confirmed: true,
            },
        );
        assert!(matches!(decision.new_state, TimedExportState::Error { .. }));
    }

    #[test]
    fn timed_export_active_detects_external_register_change() {
        // Inside the window but the registers no longer show export —
        // another controller or automation cancelled it. The reconciler
        // re-issues the entry writes instead of assuming ownership.
        let config = te_config_enabled();
        let mut state = TimedExportState::Active;
        let snap = eco_snapshot();

        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            17 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(
            decision.new_state,
            TimedExportState::Entering { .. }
        ));
        assert_eq!(decision.writes.len(), 2);
    }

    #[test]
    fn timed_export_blocked_pause_and_window_ended_issues_exit_writes() {
        // When both the pause and the export window have ended, the machine
        // must issue exit writes rather than moving straight to Configured
        // (code-review finding: registers were left armed).
        let config = te_config_enabled();
        let mut state = TimedExportState::BlockedByPause;
        let snap = export_armed_snapshot(); // registers still export-armed
        let mut snap = snap;
        snap.battery_pause_mode = 0; // pause ended

        let decision = check_timed_export_with_defaults(
            &snap,
            &config,
            &mut state,
            20 * 60,
            DeviceType::Gen3Hybrid,
        );
        assert!(matches!(
            decision.new_state,
            TimedExportState::Exiting { .. }
        ));
        assert!(!decision.writes.is_empty(), "exit writes must restore Eco");
        assert!(decision.is_exit_transition);
    }

    #[test]
    fn timed_export_disable_from_every_state_goes_off() {
        let mut config = te_config_enabled();
        config.schedule_enabled = false;
        let snap = eco_snapshot();

        for initial in [
            TimedExportState::Configured,
            TimedExportState::Entering {
                polls_waiting: 0,
                retries: 0,
            },
            TimedExportState::Active,
            TimedExportState::Exiting {
                polls_waiting: 1,
                retries: 1,
            },
            TimedExportState::BlockedByPause,
        ] {
            let mut state = initial.clone();
            let decision = check_timed_export_with_defaults(
                &snap,
                &config,
                &mut state,
                17 * 60,
                DeviceType::Gen3Hybrid,
            );
            assert!(
                matches!(decision.new_state, TimedExportState::Off),
                "disable from {initial:?} must reach Off, got {:?}",
                decision.new_state
            );
        }
    }

    #[test]
    fn timed_export_three_phase_entry_and_exit_use_hr1122() {
        // Three-phase schedule devices derive enable_discharge from HR1122
        // (HR_3PH_FORCE_DISCHARGE_ENABLE): writing HR59 arms nothing and
        // entry confirmation (which reads the model-routed flag) would
        // never succeed (code-review blocker).
        use crate::modbus::registers::{
            HR_3PH_FORCE_DISCHARGE_ENABLE, HR_BATTERY_POWER_MODE, HR_ENABLE_DISCHARGE,
        };
        let config = TimedExportConfig::default();

        let entry = build_timed_export_entry_writes(DeviceType::ThreePhase, &config);
        assert_eq!(entry.len(), 2);
        assert_eq!(entry[0].address, HR_BATTERY_POWER_MODE);
        assert_eq!(entry[0].value, 0);
        assert_eq!(entry[1].address, HR_3PH_FORCE_DISCHARGE_ENABLE);
        assert_eq!(entry[1].value, 1);

        let exit = build_timed_export_exit_writes(DeviceType::ThreePhase, &config);
        assert_eq!(exit.len(), 2);
        assert_eq!(exit[0].address, HR_3PH_FORCE_DISCHARGE_ENABLE);
        assert_eq!(exit[0].value, 0);
        assert_eq!(exit[1].address, HR_BATTERY_POWER_MODE);
        assert_eq!(exit[1].value, 1);

        // The disable helper (HTTP handlers + invariant repair) is
        // model-routed too.
        let disable = build_timed_export_disable_writes(DeviceType::ThreePhase);
        assert_eq!(disable[0].address, HR_3PH_FORCE_DISCHARGE_ENABLE);
        assert!(!disable.iter().any(|w| w.address == HR_ENABLE_DISCHARGE));
    }

    #[test]
    fn timed_export_inverter_minute_of_day_parses_wall_clock() {
        let snap = InverterSnapshot {
            inverter_time: "2026-08-29 16:05:00".to_string(),
            ..Default::default()
        };
        assert_eq!(inverter_minute_of_day(&snap), Some(16 * 60 + 5));

        // Malformed / absent clock registers → None (host fallback).
        let snap = InverterSnapshot::default();
        assert_eq!(inverter_minute_of_day(&snap), None);
        let snap = InverterSnapshot {
            inverter_time: "garbage".to_string(),
            ..Default::default()
        };
        assert_eq!(inverter_minute_of_day(&snap), None);
        let snap = InverterSnapshot {
            inverter_time: "2026-08-29 24:99:00".to_string(),
            ..Default::default()
        };
        assert_eq!(inverter_minute_of_day(&snap), None);
    }

    #[test]
    fn authoritative_minute_prefers_inverter_clock_over_host_clock() {
        let snap = InverterSnapshot {
            inverter_time: "2026-08-29 23:30:00".to_string(),
            ..Default::default()
        };

        // Simulate a UTC host at 00:30 while the inverter/user clock is still
        // 23:30. Every schedule evaluator must receive 23:30.
        assert_eq!(authoritative_minute_of_day(&snap, 30), 23 * 60 + 30);
    }

    fn host_at(date_time: &str) -> chrono::NaiveDateTime {
        chrono::NaiveDateTime::parse_from_str(date_time, "%Y-%m-%d %H:%M:%S").unwrap()
    }

    #[test]
    fn clock_skew_is_zero_when_the_clocks_agree() {
        assert_eq!(
            inverter_clock_skew_minutes("2026-08-29 12:00:00", host_at("2026-08-29 12:00:00")),
            Some(0)
        );
    }

    #[test]
    fn clock_skew_is_signed_inverter_minus_host() {
        let host = host_at("2026-08-29 12:00:00");
        assert_eq!(
            inverter_clock_skew_minutes("2026-08-29 12:05:00", host),
            Some(5)
        );
        assert_eq!(
            inverter_clock_skew_minutes("2026-08-29 11:54:00", host),
            Some(-6)
        );
    }

    #[test]
    fn clock_skew_truncates_toward_zero_to_whole_minutes() {
        let host = host_at("2026-08-29 12:00:00");
        assert_eq!(
            inverter_clock_skew_minutes("2026-08-29 12:04:59", host),
            Some(4)
        );
        assert_eq!(
            inverter_clock_skew_minutes("2026-08-29 11:55:01", host),
            Some(-4)
        );
    }

    #[test]
    fn clock_skew_spans_midnight_and_gmt_bst_offsets() {
        // Inverter just past midnight, host just before it the previous day.
        assert_eq!(
            inverter_clock_skew_minutes("2026-07-01 00:02:00", host_at("2026-06-30 23:58:00")),
            Some(4)
        );
        // A clock left on GMT through British Summer Time runs an hour behind.
        assert_eq!(
            inverter_clock_skew_minutes("2026-07-01 11:00:00", host_at("2026-07-01 12:00:00")),
            Some(-60)
        );
    }

    #[test]
    fn clock_skew_is_unknown_for_a_missing_or_malformed_inverter_time() {
        let host = host_at("2026-08-29 12:00:00");
        for bad in [
            "",
            "garbage",
            "2026-08-29",
            "2026-13-45 99:00:00",
            "12:00:00",
        ] {
            assert_eq!(inverter_clock_skew_minutes(bad, host), None, "{bad:?}");
        }
    }

    #[test]
    fn clock_skew_warning_is_due_from_five_minutes_either_way() {
        assert!(!clock_skew_warning_due(Some(0), false));
        assert!(!clock_skew_warning_due(Some(4), false));
        assert!(!clock_skew_warning_due(Some(-4), false));
        assert!(clock_skew_warning_due(
            Some(INVERTER_CLOCK_SKEW_WARN_MINUTES),
            false
        ));
        assert!(clock_skew_warning_due(
            Some(-INVERTER_CLOCK_SKEW_WARN_MINUTES),
            false
        ));
        assert!(clock_skew_warning_due(Some(-60), false));
    }

    #[test]
    fn clock_skew_warning_is_not_due_when_unknown_or_already_logged() {
        assert!(!clock_skew_warning_due(None, false));
        assert!(!clock_skew_warning_due(Some(60), true));
    }

    #[test]
    fn timed_export_entry_uses_inverter_snapshot_clock_for_windows() {
        // The reconciler itself is clock-source agnostic (the poll loop
        // feeds it the inverter-derived minute); pin the behaviour via the
        // window containment helper used with the inverter minute.
        let config = te_config_enabled();
        let snap = InverterSnapshot {
            inverter_time: "2026-08-29 17:30:00".to_string(),
            ..Default::default()
        };
        let minute = inverter_minute_of_day(&snap).unwrap();
        assert!(export_window_contains(&config.slots, minute));
        // A minute outside the 16:00-19:00 window.
        assert!(!export_window_contains(&config.slots, 20 * 60));
    }

    #[test]
    fn discharge_floor_disabled_while_idle_writes_nothing() {
        let config = df_config(false, 50);
        let mut state = DischargeFloorState::Idle;
        let snap = df_snap(evening_window(), 4);

        let writes = check_discharge_floor(&snap, &config, &mut state, 20 * 60, false);
        assert!(writes.is_none());
        assert_eq!(state, DischargeFloorState::Idle);
    }

    #[test]
    fn discharge_control_arbiter_keeps_only_the_highest_priority_owner() {
        let mut arbiter = DischargeControlArbiter::default();

        assert!(arbiter.request(DischargeControlOwner::Agile));
        assert!(arbiter.request(DischargeControlOwner::TimedExport));
        assert!(!arbiter.request(DischargeControlOwner::TimedCharge));
        assert_eq!(
            arbiter.selected_owner(),
            Some(DischargeControlOwner::TimedExport)
        );

        // A higher-priority request can replace an earlier lower-priority
        // request before any register I/O starts.
        assert!(arbiter.request(DischargeControlOwner::ExplicitPause));
        assert_eq!(
            arbiter.selected_owner(),
            Some(DischargeControlOwner::ExplicitPause)
        );
    }

    #[test]
    fn discharge_control_arbiter_allows_coowners_but_rejects_lower_priority_writers() {
        let mut arbiter = DischargeControlArbiter::default();
        assert!(arbiter.request(DischargeControlOwner::TimedExport));

        assert!(arbiter.can_request(DischargeControlOwner::TimedExport));
        assert!(!arbiter.can_request(DischargeControlOwner::Agile));
        assert!(arbiter.can_request(DischargeControlOwner::Safety));
    }

    #[test]
    fn manual_force_is_the_explicit_pause_override_but_not_a_safety_override() {
        let mut arbiter = DischargeControlArbiter::default();
        assert!(arbiter.request(DischargeControlOwner::ExplicitPause));
        assert!(arbiter.request(DischargeControlOwner::ManualForce));
        assert_eq!(
            arbiter.selected_owner(),
            Some(DischargeControlOwner::ManualForce)
        );
        assert!(!arbiter.can_request(DischargeControlOwner::ExplicitPause));
        assert!(arbiter.can_request(DischargeControlOwner::Safety));
    }

    #[test]
    fn calibration_outranks_every_action_but_the_safety_limiters() {
        let mut arbiter = DischargeControlArbiter::default();
        assert!(arbiter.request(DischargeControlOwner::ManualForce));
        assert!(arbiter.request(DischargeControlOwner::Calibration));
        for lower in [
            DischargeControlOwner::Agile,
            DischargeControlOwner::TimedCharge,
            DischargeControlOwner::TimedExport,
            DischargeControlOwner::ManualMode,
            DischargeControlOwner::ExplicitPause,
            DischargeControlOwner::ManualForce,
        ] {
            assert!(!arbiter.can_request(lower), "{lower:?}");
        }
        assert!(arbiter.request(DischargeControlOwner::Safety));
        assert!(!arbiter.can_request(DischargeControlOwner::Calibration));
        assert_eq!(DischargeControlOwner::Calibration.code(), "calibration");
        // Cosy treats it as a hard override and can say why it waits.
        assert!(crate::inverter::cosy::is_hard_override(
            DischargeControlOwner::Calibration
        ));
    }

    #[test]
    fn force_charge_outranks_the_dispatch_hold_and_automations_do_not() {
        // Issue #431: charging during a smart charge still stops the battery
        // emptying into the car, so Force Charge wins; every automation,
        // mode change and pause still waits for the hold.
        let mut arbiter = DischargeControlArbiter::default();
        assert!(arbiter.request(DischargeControlOwner::DispatchHold));
        for lower in [
            DischargeControlOwner::Agile,
            DischargeControlOwner::TimedCharge,
            DischargeControlOwner::TimedExport,
            DischargeControlOwner::ManualMode,
            DischargeControlOwner::ExplicitPause,
        ] {
            assert!(!arbiter.can_request(lower), "{lower:?}");
        }
        assert!(arbiter.can_request(DischargeControlOwner::ManualForce));
        assert!(arbiter.can_request(DischargeControlOwner::Calibration));
        assert!(arbiter.can_request(DischargeControlOwner::Safety));
        assert_eq!(DischargeControlOwner::DispatchHold.code(), "dispatch_hold");
        assert!(crate::inverter::cosy::is_hard_override(
            DischargeControlOwner::DispatchHold
        ));
        assert!(
            crate::inverter::cosy::deferral_reason(DischargeControlOwner::DispatchHold)
                .contains("Intelligent Octopus Go")
        );
    }

    // ---- Dispatch hold (issue #394) ----

    fn has_write(writes: &[RegisterWrite], address: u16, value: u16) -> bool {
        writes
            .iter()
            .any(|write| write.address == address && write.value == value)
    }

    fn dispatch_snap(mode: BatteryMode, reserve: u8) -> InverterSnapshot {
        InverterSnapshot {
            battery_mode: mode,
            battery_reserve: reserve,
            device_type: DeviceType::Gen3Hybrid,
            ..Default::default()
        }
    }

    #[test]
    fn dispatch_hold_pauses_at_dispatch_start_and_saves_the_reserve() {
        let mut state = DispatchHoldState::Idle;
        let mut saved = None;
        let writes = check_dispatch_hold(
            &dispatch_snap(BatteryMode::Eco, 23),
            true,
            &mut state,
            &mut saved,
            false,
            false,
        )
        .expect("a dispatch starting pauses discharge");
        assert_eq!(state, DispatchHoldState::Holding);
        assert_eq!(saved, Some(LoadLimiterSaved { reserve: 23 }));
        assert!(has_write(&writes, HR_BATTERY_POWER_MODE, 1));
        assert!(has_write(&writes, HR_ENABLE_DISCHARGE, 0));
        assert!(has_write(&writes, HR_BATTERY_SOC_RESERVE, 100));
    }

    #[test]
    fn dispatch_hold_stays_quiet_while_paused_and_reasserts_when_overridden() {
        let mut state = DispatchHoldState::Holding;
        let mut saved = Some(LoadLimiterSaved { reserve: 23 });
        assert!(check_dispatch_hold(
            &dispatch_snap(BatteryMode::EcoPaused, 100),
            true,
            &mut state,
            &mut saved,
            false,
            false,
        )
        .is_none());

        // Something else switched the battery back to Eco mid-dispatch.
        let writes = check_dispatch_hold(
            &dispatch_snap(BatteryMode::Eco, 4),
            true,
            &mut state,
            &mut saved,
            false,
            false,
        )
        .expect("reasserts the pause");
        assert!(has_write(&writes, HR_BATTERY_SOC_RESERVE, 100));
        assert_eq!(
            saved,
            Some(LoadLimiterSaved { reserve: 23 }),
            "the original reserve is kept, not the overridden one"
        );

        // A discharge command earlier in this poll is not visible in the
        // snapshot yet, so the caller asks for the pause to be reasserted.
        let writes = check_dispatch_hold(
            &dispatch_snap(BatteryMode::EcoPaused, 100),
            true,
            &mut state,
            &mut saved,
            false,
            true,
        )
        .expect("reasserts after an in-poll override");
        assert!(has_write(&writes, HR_BATTERY_SOC_RESERVE, 100));
    }

    // ---- A pause the inverter won't take (issue #431) ----

    fn dispatch_snap_at(mode: BatteryMode, reserve: u8, timestamp: i64) -> InverterSnapshot {
        InverterSnapshot {
            timestamp,
            ..dispatch_snap(mode, reserve)
        }
    }

    /// One poll of the hold mid-dispatch with retry bookkeeping.
    fn hold_poll(
        snap: &InverterSnapshot,
        in_dispatch: bool,
        state: &mut DispatchHoldState,
        retry: &mut DispatchHoldRetry,
        saved: &mut Option<LoadLimiterSaved>,
        reassert_pause: bool,
    ) -> Option<Vec<RegisterWrite>> {
        check_dispatch_hold_with_retry(
            snap,
            in_dispatch,
            state,
            retry,
            saved,
            false,
            reassert_pause,
        )
    }

    #[test]
    fn dispatch_hold_waits_for_the_mode_debounce_before_calling_the_pause_failed() {
        // 9 Nov 23:31 on a Gen3: the pause landed, but the sanitizer only
        // accepts a new mode on its second read, and a sanitized re-poll 4 s
        // after the second write still read Eco. The hold alerted 33 s after
        // its first write, then read the pause back and wrote nothing more
        // until the dispatch ended.
        let mut state = DispatchHoldState::Idle;
        let mut retry = DispatchHoldRetry::default();
        let mut saved = None;
        let eco = |t| dispatch_snap_at(BatteryMode::Eco, 4, t);

        assert!(hold_poll(&eco(1000), true, &mut state, &mut retry, &mut saved, false).is_some());
        assert!(hold_poll(&eco(1024), true, &mut state, &mut retry, &mut saved, false).is_some());
        for t in [1033, 1041, 1045] {
            assert!(hold_poll(&eco(t), true, &mut state, &mut retry, &mut saved, false).is_none());
            assert!(!retry.failing(), "too soon after the first write at t={t}");
        }
        assert!(hold_poll(
            &dispatch_snap_at(BatteryMode::EcoPaused, 100, 1050),
            true,
            &mut state,
            &mut retry,
            &mut saved,
            false,
        )
        .is_none());
        assert!(!retry.failing());
        assert!(
            !retry.take_notification(),
            "a pause that landed never alerts"
        );
    }

    /// Starts a hold at t=970 and lets the AIO refuse the pause twice
    /// (t=970, t=1030), so the hold is failing and backing off from t=1060,
    /// 90 s after its first attempt.
    fn refused_hold() -> (
        DispatchHoldState,
        DispatchHoldRetry,
        Option<LoadLimiterSaved>,
    ) {
        let mut state = DispatchHoldState::Idle;
        let mut retry = DispatchHoldRetry::default();
        let mut saved = None;
        for t in [970, 1030] {
            assert!(hold_poll(
                &dispatch_snap_at(BatteryMode::Eco, 4, t),
                true,
                &mut state,
                &mut retry,
                &mut saved,
                false,
            )
            .is_some());
        }
        assert!(!retry.failing(), "two attempts are not yet a failure");
        (state, retry, saved)
    }

    #[test]
    fn dispatch_hold_backs_off_when_the_pause_never_reads_back() {
        // #431: an AIO behind a Gateway times out on reserve = 100. Re-sending
        // the whole pause every poll stretched polls to ~30 s for the whole
        // dispatch; after two unconfirmed attempts the hold waits 5 minutes.
        let (mut state, mut retry, mut saved) = refused_hold();
        let eco = |t| dispatch_snap_at(BatteryMode::Eco, 4, t);

        assert!(hold_poll(&eco(1060), true, &mut state, &mut retry, &mut saved, false).is_none());
        assert!(
            retry.failing(),
            "the pause hasn't read back after two attempts"
        );
        assert!(hold_poll(&eco(1329), true, &mut state, &mut retry, &mut saved, false).is_none());

        let writes = hold_poll(&eco(1330), true, &mut state, &mut retry, &mut saved, false)
            .expect("retries 5 minutes after the last attempt");
        assert!(has_write(&writes, HR_BATTERY_SOC_RESERVE, 100));
        assert!(
            retry.failing(),
            "still failing until read-back shows the pause"
        );
        assert!(hold_poll(&eco(1360), true, &mut state, &mut retry, &mut saved, false).is_none());
        assert!(hold_poll(&eco(1630), true, &mut state, &mut retry, &mut saved, false).is_some());
        assert_eq!(state, DispatchHoldState::Holding);
        assert_eq!(saved, Some(LoadLimiterSaved { reserve: 4 }));
    }

    #[test]
    fn dispatch_hold_clears_the_failure_once_the_pause_reads_back() {
        let (mut state, mut retry, mut saved) = refused_hold();
        let eco = |t| dispatch_snap_at(BatteryMode::Eco, 4, t);
        assert!(hold_poll(&eco(1060), true, &mut state, &mut retry, &mut saved, false).is_none());
        assert!(retry.failing());

        // The 19:25 attempt in #431's log landed in the end.
        assert!(hold_poll(
            &dispatch_snap_at(BatteryMode::EcoPaused, 100, 1090),
            true,
            &mut state,
            &mut retry,
            &mut saved,
            false,
        )
        .is_none());
        assert!(!retry.failing());

        // Overridden again later: back to reasserting straight away.
        assert!(hold_poll(&eco(1120), true, &mut state, &mut retry, &mut saved, false).is_some());
        assert!(hold_poll(&eco(1150), true, &mut state, &mut retry, &mut saved, false).is_some());
        assert!(hold_poll(&eco(1180), true, &mut state, &mut retry, &mut saved, false).is_none());
        assert!(
            !retry.failing(),
            "only 60 s since the first unconfirmed attempt"
        );
        assert!(hold_poll(&eco(1210), true, &mut state, &mut retry, &mut saved, false).is_none());
        assert!(retry.failing());
    }

    #[test]
    fn dispatch_hold_retries_at_once_when_the_clock_steps_back() {
        // A backwards clock must not stall the retry for however far it went.
        let (mut state, mut retry, mut saved) = refused_hold();
        assert!(hold_poll(
            &dispatch_snap_at(BatteryMode::Eco, 4, 400),
            true,
            &mut state,
            &mut retry,
            &mut saved,
            false,
        )
        .is_some());
    }

    #[test]
    fn dispatch_hold_reasserts_after_an_in_poll_override_even_while_backing_off() {
        // A discharge command earlier in this poll would otherwise run
        // unopposed until the next retry.
        let (mut state, mut retry, mut saved) = refused_hold();
        assert!(hold_poll(
            &dispatch_snap_at(BatteryMode::Eco, 4, 1060),
            true,
            &mut state,
            &mut retry,
            &mut saved,
            true,
        )
        .is_some());
    }

    #[test]
    fn dispatch_hold_restores_at_once_when_the_dispatch_ends_during_back_off() {
        let (mut state, mut retry, mut saved) = refused_hold();
        let eco = |t| dispatch_snap_at(BatteryMode::Eco, 4, t);
        assert!(hold_poll(&eco(1060), true, &mut state, &mut retry, &mut saved, false).is_none());

        // The 19:25 write landed after all, then the dispatch ended.
        let writes = hold_poll(
            &dispatch_snap_at(BatteryMode::EcoPaused, 100, 1090),
            false,
            &mut state,
            &mut retry,
            &mut saved,
            false,
        )
        .expect("the restore is never held back by the pause's back-off");
        assert!(has_write(&writes, HR_BATTERY_SOC_RESERVE, 4));
        assert_eq!(state, DispatchHoldState::Releasing);
        assert!(!retry.failing());
    }

    #[test]
    fn dispatch_hold_failure_is_notified_once_per_dispatch() {
        let (mut state, mut retry, mut saved) = refused_hold();
        let eco = |t| dispatch_snap_at(BatteryMode::Eco, 4, t);
        assert!(!retry.take_notification(), "not failing yet");
        hold_poll(&eco(1060), true, &mut state, &mut retry, &mut saved, false);
        assert!(retry.take_notification());
        assert!(!retry.take_notification(), "only once");

        // Read back once, then refused again in the same dispatch: no repeat.
        hold_poll(
            &dispatch_snap_at(BatteryMode::EcoPaused, 100, 1090),
            true,
            &mut state,
            &mut retry,
            &mut saved,
            false,
        );
        for t in [1120, 1150, 1180, 1210] {
            hold_poll(&eco(t), true, &mut state, &mut retry, &mut saved, false);
        }
        assert!(retry.failing());
        assert!(!retry.take_notification(), "one notification per dispatch");

        // The dispatch ends and the restore reads back; the next one starts
        // and fails too: that one is notified.
        hold_poll(&eco(1240), false, &mut state, &mut retry, &mut saved, false);
        hold_poll(&eco(1270), false, &mut state, &mut retry, &mut saved, false);
        assert_eq!(state, DispatchHoldState::Idle);
        for t in [5000, 5030, 5060, 5090] {
            hold_poll(&eco(t), true, &mut state, &mut retry, &mut saved, false);
        }
        assert!(retry.failing());
        assert!(retry.take_notification());
    }

    #[test]
    fn dispatch_hold_restores_the_reserve_and_retries_until_eco_is_read_back() {
        let mut state = DispatchHoldState::Holding;
        let mut saved = Some(LoadLimiterSaved { reserve: 23 });
        let paused = dispatch_snap(BatteryMode::EcoPaused, 100);

        let writes = check_dispatch_hold(&paused, false, &mut state, &mut saved, false, false)
            .expect("the dispatch ending restores Eco");
        assert!(has_write(&writes, HR_BATTERY_POWER_MODE, 1));
        assert!(has_write(&writes, HR_BATTERY_SOC_RESERVE, 23));
        assert_eq!(state, DispatchHoldState::Releasing);
        assert!(state.is_actively_pausing());

        // The write failed: the next read still shows the pause, so retry.
        let writes = check_dispatch_hold(&paused, false, &mut state, &mut saved, false, false)
            .expect("retries the restore");
        assert!(has_write(&writes, HR_BATTERY_SOC_RESERVE, 23));

        // Read-back confirms Eco: done, and the saved reserve is consumed.
        assert!(check_dispatch_hold(
            &dispatch_snap(BatteryMode::Eco, 23),
            false,
            &mut state,
            &mut saved,
            false,
            false,
        )
        .is_none());
        assert_eq!(state, DispatchHoldState::Idle);
        assert_eq!(saved, None);
    }

    #[test]
    fn dispatch_hold_gives_up_the_reserve_restore_after_15_minutes() {
        let mut state = DispatchHoldState::Holding;
        let mut retry = DispatchHoldRetry::default();
        let mut saved = Some(LoadLimiterSaved { reserve: 23 });
        let paused = |t| dispatch_snap_at(BatteryMode::EcoPaused, 100, t);
        let poll = |t,
                    state: &mut DispatchHoldState,
                    retry: &mut DispatchHoldRetry,
                    saved: &mut Option<LoadLimiterSaved>| {
            hold_poll(&paused(t), false, state, retry, saved, false)
        };
        assert!(poll(1000, &mut state, &mut retry, &mut saved).is_some());
        assert!(
            poll(1030, &mut state, &mut retry, &mut saved).is_some(),
            "retried"
        );
        assert!(poll(1899, &mut state, &mut retry, &mut saved).is_some());
        assert_eq!(state, DispatchHoldState::Releasing);
        assert_eq!(retry.take_gave_up(), None);

        assert!(poll(1900, &mut state, &mut retry, &mut saved).is_none());
        assert_eq!(state, DispatchHoldState::Idle);
        assert!(!state.is_actively_pausing());
        assert_eq!(saved, None, "the baseline is let go too");
        let detail = retry.take_gave_up().expect("the user is told");
        assert!(detail.contains("23%"), "{detail}");
        assert_eq!(retry.take_gave_up(), None);
        assert!(poll(1930, &mut state, &mut retry, &mut saved).is_none());
    }

    #[test]
    fn dispatch_hold_that_reads_eco_in_time_never_gives_up() {
        let mut state = DispatchHoldState::Holding;
        let mut retry = DispatchHoldRetry::default();
        let mut saved = Some(LoadLimiterSaved { reserve: 23 });
        let at = |mode, t| dispatch_snap_at(mode, 23, t);
        hold_poll(
            &at(BatteryMode::EcoPaused, 1000),
            false,
            &mut state,
            &mut retry,
            &mut saved,
            false,
        );
        assert!(hold_poll(
            &at(BatteryMode::Eco, 1899),
            false,
            &mut state,
            &mut retry,
            &mut saved,
            false
        )
        .is_none());
        assert_eq!(state, DispatchHoldState::Idle);
        assert_eq!(retry.take_gave_up(), None);
        // A later idle poll starts nothing.
        assert!(hold_poll(
            &at(BatteryMode::Eco, 2500),
            false,
            &mut state,
            &mut retry,
            &mut saved,
            false
        )
        .is_none());
        assert_eq!(retry.take_gave_up(), None);
    }

    #[test]
    fn dispatch_hold_restores_the_minimum_reserve_when_none_was_saved() {
        // A reserve below the 4% minimum is not a real baseline, so it is
        // never saved and release falls back to 4%.
        let mut state = DispatchHoldState::Idle;
        let mut saved = None;
        check_dispatch_hold(
            &dispatch_snap(BatteryMode::Eco, 3),
            true,
            &mut state,
            &mut saved,
            false,
            false,
        );
        assert_eq!(saved, None);
        let writes = check_dispatch_hold(
            &dispatch_snap(BatteryMode::EcoPaused, 100),
            false,
            &mut state,
            &mut saved,
            false,
            false,
        )
        .expect("restores");
        assert!(has_write(&writes, HR_BATTERY_SOC_RESERVE, 4));
    }

    #[test]
    fn dispatch_hold_joining_an_existing_limiter_pause_rewrites_it() {
        // The load limiter already paused the battery and saved 23%. The
        // write is a no-op unless that limiter is restoring in this same
        // poll, in which case it makes the battery end paused.
        let mut state = DispatchHoldState::Idle;
        let mut saved = Some(LoadLimiterSaved { reserve: 23 });
        let writes = check_dispatch_hold(
            &dispatch_snap(BatteryMode::EcoPaused, 100),
            true,
            &mut state,
            &mut saved,
            true,
            false,
        )
        .expect("a starting owner always writes the pause");
        assert!(has_write(&writes, HR_BATTERY_SOC_RESERVE, 100));
        assert_eq!(state, DispatchHoldState::Holding);
        assert_eq!(saved, Some(LoadLimiterSaved { reserve: 23 }));
    }

    #[test]
    fn dispatch_hold_leaves_the_restore_to_a_limiter_still_pausing() {
        let mut state = DispatchHoldState::Holding;
        let mut saved = Some(LoadLimiterSaved { reserve: 23 });
        assert!(check_dispatch_hold(
            &dispatch_snap(BatteryMode::EcoPaused, 100),
            false,
            &mut state,
            &mut saved,
            true,
            false,
        )
        .is_none());
        assert_eq!(state, DispatchHoldState::Idle);
        assert_eq!(
            saved,
            Some(LoadLimiterSaved { reserve: 23 }),
            "the other limiter still needs the baseline"
        );
    }

    #[test]
    fn a_dispatch_restore_is_not_confirmed_by_a_reserve_still_at_the_soc() {
        // Code review (11 Dec, 2nd) #5: the reserve-at-SOC pause decodes as
        // plain Eco, which the hold took for its restore, dropping the saved
        // reserve while the pause was still on the inverter.
        let mut state = DispatchHoldState::Releasing;
        let mut saved = Some(LoadLimiterSaved { reserve: 23 });
        let mut held = dispatch_snap(BatteryMode::Eco, 58);
        held.soc = 58;
        held.battery_power_mode = 1;
        held.enable_discharge = false;
        let writes = check_dispatch_hold(&held, false, &mut state, &mut saved, false, false)
            .expect("the restore is sent again");
        assert!(has_write(&writes, HR_BATTERY_SOC_RESERVE, 23), "{writes:?}");
        assert_eq!(saved, Some(LoadLimiterSaved { reserve: 23 }));

        let mut restored = held.clone();
        restored.battery_reserve = 23;
        assert!(
            check_dispatch_hold(&restored, false, &mut state, &mut saved, false, false).is_none()
        );
        assert_eq!(state, DispatchHoldState::Idle);
        assert_eq!(saved, None);
    }

    #[test]
    fn dispatch_hold_restarted_mid_hold_resumes_if_the_dispatch_is_still_running() {
        let mut state = DispatchHoldState::Releasing;
        let mut saved = Some(LoadLimiterSaved { reserve: 23 });
        assert!(check_dispatch_hold(
            &dispatch_snap(BatteryMode::EcoPaused, 100),
            true,
            &mut state,
            &mut saved,
            false,
            false,
        )
        .is_none());
        assert_eq!(state, DispatchHoldState::Holding);
        assert_eq!(saved, Some(LoadLimiterSaved { reserve: 23 }));
    }

    #[test]
    fn dispatch_hold_idle_without_a_dispatch_does_nothing() {
        let mut state = DispatchHoldState::Idle;
        let mut saved = None;
        assert!(check_dispatch_hold(
            &dispatch_snap(BatteryMode::Eco, 23),
            false,
            &mut state,
            &mut saved,
            false,
            false,
        )
        .is_none());
        assert_eq!(state, DispatchHoldState::Idle);
        assert_eq!(saved, None);
    }

    #[test]
    fn dispatch_hold_pauses_three_phase_through_its_own_reserve_register() {
        let mut state = DispatchHoldState::Idle;
        let mut saved = None;
        let snap = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            battery_reserve: 30,
            device_type: DeviceType::ThreePhase,
            ..Default::default()
        };
        let writes =
            check_dispatch_hold(&snap, true, &mut state, &mut saved, false, false).expect("pauses");
        assert!(has_write(&writes, HR_3PH_BATTERY_SOC_RESERVE, 100));
        assert!(has_write(&writes, HR_3PH_FORCE_DISCHARGE_ENABLE, 0));
    }

    // ---- Native pause on the All-in-Ones (issue #431, phase 3) ----

    const AIO_TS: i64 = 1_800_000_000;

    /// An AIO 6 kW in plain Eco with HR 318-320 read fresh in this poll.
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

    fn stale(mut snap: InverterSnapshot) -> InverterSnapshot {
        snap.battery_pause_registers_observed_at = Some(snap.timestamp - 30);
        snap
    }

    struct Native {
        state: DispatchHoldState,
        retry: DispatchHoldRetry,
        record: Option<DispatchHoldNative>,
    }

    impl Native {
        fn new() -> Self {
            Self {
                state: DispatchHoldState::Idle,
                retry: DispatchHoldRetry::default(),
                record: None,
            }
        }

        fn poll(
            &mut self,
            snap: &InverterSnapshot,
            in_dispatch: bool,
        ) -> Option<Vec<RegisterWrite>> {
            check_native_dispatch_hold(
                snap,
                in_dispatch,
                &mut self.state,
                &mut self.retry,
                &mut self.record,
                false,
                false,
            )
        }
    }

    fn values(writes: &[RegisterWrite]) -> Vec<(u16, u16)> {
        writes.iter().map(|w| (w.address, w.value)).collect()
    }

    #[test]
    fn the_dispatch_hold_pauses_natively_wherever_hr318_works() {
        // #529 phase 4: the reserve = 100 hold trickle-charged every model it
        // ran on, so the hold uses HR 318 wherever the limiters do.
        for (device, fw) in [
            (DeviceType::AllInOne6kW, 0),
            (DeviceType::AllInOne3_6kW, 0),
            (DeviceType::AllInOne5kW, 0),
            (DeviceType::Gen3Hybrid, 310),
            (DeviceType::Gen2Hybrid, 0),
            (DeviceType::HybridHvGen3, 0),
            (DeviceType::AllInOneHybrid, 0),
            (DeviceType::ACCoupled, 200),
            (DeviceType::ACCoupledMk2, 200),
            (DeviceType::Gen1Hybrid, 187),
        ] {
            assert!(uses_native_dispatch_pause(device, fw), "{device:?} {fw}");
        }
        for (device, fw) in [
            (DeviceType::ACCoupled, 199),
            (DeviceType::Gen1Hybrid, 186),
            (DeviceType::Gateway, 0),
            // HR 318 there is for Timed Discharge only: GivTCP gives it no pause.
            (DeviceType::ACThreePhase, 612),
        ] {
            assert!(!uses_native_dispatch_pause(device, fw), "{device:?} {fw}");
        }
    }

    #[test]
    fn an_aio_hold_pauses_with_hr318_and_puts_back_exactly_what_was_there() {
        // #431: the AIO timed out on reserve = 100, so it pauses natively.
        let mut hold = Native::new();
        let writes = hold
            .poll(&aio_snap(0, 1600, 1900, AIO_TS), true)
            .expect("a dispatch starting pauses discharge");
        assert_eq!(
            values(&writes),
            vec![(319, 0), (320, 2359), (318, 2)],
            "the all-day window before the mode"
        );
        assert_eq!(hold.state, DispatchHoldState::Holding);
        assert_eq!(
            hold.record,
            Some(DispatchHoldNative {
                inverter_serial: "AIO-1".into(),
                device_type_code: "8001".into(),
                prior_mode: 0,
                prior_slot_start: 1600,
                prior_slot_end: 1900,
            })
        );

        // Read back: nothing more to do.
        assert!(hold
            .poll(&aio_snap(2, 0, 2359, AIO_TS + 30), true)
            .is_none());
        assert!(!hold.retry.failing());

        // The dispatch ends: the mode, then the window it found.
        let writes = hold
            .poll(&aio_snap(2, 0, 2359, AIO_TS + 60), false)
            .expect("restores");
        assert_eq!(values(&writes), vec![(318, 0), (319, 1600), (320, 1900)]);
        assert_eq!(hold.state, DispatchHoldState::Releasing);
        // Not read back yet: repeated.
        assert!(hold
            .poll(&aio_snap(2, 1600, 1900, AIO_TS + 90), false)
            .is_some());
        // Read back: done, record dropped.
        assert!(hold
            .poll(&aio_snap(0, 1600, 1900, AIO_TS + 120), false)
            .is_none());
        assert_eq!(hold.state, DispatchHoldState::Idle);
        assert_eq!(hold.record, None);
    }

    #[test]
    fn an_aio_hold_never_touches_the_reserve_or_mode_registers() {
        let mut hold = Native::new();
        let writes = hold.poll(&aio_snap(0, 0, 0, AIO_TS), true).unwrap();
        for address in [
            HR_BATTERY_POWER_MODE,
            HR_ENABLE_DISCHARGE,
            HR_BATTERY_SOC_RESERVE,
        ] {
            assert!(writes.iter().all(|w| w.address != address), "{address}");
        }
    }

    #[test]
    fn an_aio_hold_pauses_discharge_only_over_the_charge_caps_pause() {
        // Second code review #1: mode 3 also stopped charging for the whole
        // dispatch, so a Force Charge the hold lets through (#431) charged
        // nothing, and the cap stayed Blocked behind it. The hold pauses
        // discharge only; the cap's mode 1 comes back with the restore.
        let mut hold = Native::new();
        let writes = hold.poll(&aio_snap(1, 0, 2359, AIO_TS), true).unwrap();
        assert_eq!(values(&writes), vec![(319, 0), (320, 2359), (318, 2)]);
        assert!(hold
            .poll(&aio_snap(2, 0, 2359, AIO_TS + 30), true)
            .is_none());
        let writes = hold
            .poll(&aio_snap(2, 0, 2359, AIO_TS + 60), false)
            .unwrap();
        assert_eq!(values(&writes), vec![(318, 1), (319, 0), (320, 2359)]);
    }

    #[test]
    fn an_aio_hold_leaves_an_all_day_discharge_pause_alone() {
        // A remote pause that already stops discharge all day: nothing to add.
        for mode in [2, 3] {
            let mut hold = Native::new();
            assert!(hold.poll(&aio_snap(mode, 0, 2359, AIO_TS), true).is_none());
            assert_eq!(hold.state, DispatchHoldState::Idle, "{mode}");
            assert_eq!(hold.record, None, "{mode}");
        }
    }

    #[test]
    fn an_aio_hold_pauses_over_a_part_day_or_empty_pause_window() {
        // Code review #3: mode 2 or 3 only pauses inside its window. A Timed
        // Discharge (pause 19:00-16:00, discharging 16:00-19:00) or a
        // leftover zero-length window leaves the battery free to empty into
        // the car, so the hold takes over and restores exactly afterwards.
        for (mode, start, end, target) in [(2, 1900, 1600, 2), (2, 0, 0, 2), (3, 1900, 1600, 2)] {
            let mut hold = Native::new();
            let writes = hold
                .poll(&aio_snap(mode, start, end, AIO_TS), true)
                .unwrap_or_else(|| panic!("pauses over ({mode}, {start}, {end})"));
            assert_eq!(values(&writes), vec![(319, 0), (320, 2359), (318, target)]);
            assert_eq!(hold.state, DispatchHoldState::Holding);
            let restore = hold
                .poll(&aio_snap(target, 0, 2359, AIO_TS + 30), false)
                .expect("restores");
            assert_eq!(
                values(&restore),
                vec![(318, mode), (319, start), (320, end)]
            );
        }
    }

    #[test]
    fn an_aio_hold_waits_for_a_fresh_read_before_it_starts() {
        let mut hold = Native::new();
        assert!(hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS)), true).is_none());
        assert_eq!(hold.state, DispatchHoldState::Idle);
        assert_eq!(hold.record, None);
        // Not plain Eco (a Timed Export the user armed): left alone.
        let mut snap = aio_snap(0, 0, 0, AIO_TS + 30);
        snap.battery_mode = BatteryMode::TimedExport;
        assert!(hold.poll(&snap, true).is_none());
        assert_eq!(hold.record, None);
    }

    #[test]
    fn an_aio_hold_never_captures_a_corrupt_pause_baseline() {
        // Third code review #1: a corrupted read on the poll a dispatch
        // started was saved as the restore and written back afterwards.
        for (mode, start, end) in [
            (4, 0, 0),
            (65535, 0, 0),
            (0, 2400, 0),
            (0, 0, 2360),
            (2, 1290, 1800),
            (0, 65535, 65535),
        ] {
            let mut hold = Native::new();
            assert!(
                hold.poll(&aio_snap(mode, start, end, AIO_TS), true)
                    .is_none(),
                "{mode} {start} {end}"
            );
            assert_eq!(hold.record, None, "{mode} {start} {end}");
            assert_eq!(hold.state, DispatchHoldState::Idle);
            // The next good read starts it as normal.
            assert!(hold.poll(&aio_snap(0, 0, 0, AIO_TS + 30), true).is_some());
            assert_eq!(hold.record.as_ref().map(|c| c.prior()), Some((0, 0, 0)));
        }
    }

    #[test]
    fn an_aio_hold_that_never_gets_a_usable_read_reports_failing() {
        // Third code review #4: with HR 300-359 failing, every read was
        // carried forward and the hold did nothing all dispatch, silently.
        let mut hold = Native::new();
        for t in [0, 30, 150, 299] {
            assert!(hold
                .poll(&stale(aio_snap(0, 0, 0, AIO_TS + t)), true)
                .is_none());
            assert!(!hold.retry.failing(), "only {t} s without a read");
        }
        assert!(hold
            .poll(&aio_snap(65535, 0, 0, AIO_TS + 300), true)
            .is_none());
        assert!(hold.retry.failing(), "5 minutes without a usable read");
        assert!(hold.retry.take_notification());
        assert!(!hold.retry.take_notification(), "notified once");
        assert_eq!(hold.state, DispatchHoldState::Idle);
        assert_eq!(hold.record, None);

        // A usable read starts the hold and clears the failure.
        assert!(hold.poll(&aio_snap(0, 0, 0, AIO_TS + 330), true).is_some());
        assert!(!hold.retry.failing());
    }

    #[test]
    fn an_aio_hold_that_never_reads_its_pause_back_reports_failing() {
        // Fourth code review #1: the first pause went out, then HR 300-359
        // never read fresh again; the page said Holding all dispatch.
        let mut hold = Native::new();
        assert!(hold.poll(&aio_snap(0, 0, 0, AIO_TS), true).is_some());
        for t in [30, 150, 329] {
            assert!(hold
                .poll(&stale(aio_snap(0, 0, 0, AIO_TS + t)), true)
                .is_none());
            assert!(!hold.retry.failing(), "only {t} s without a fresh read");
        }
        let resend = hold
            .poll(&stale(aio_snap(0, 0, 0, AIO_TS + 330)), true)
            .expect("5 minutes unread: the pause is sent again");
        assert_eq!(values(&resend), vec![(319, 0), (320, 2359), (318, 2)]);
        assert!(hold.retry.failing());
        assert!(hold.retry.take_notification());
        assert_eq!(hold.state, DispatchHoldState::Holding);
        // Then on the back-off, not every poll.
        assert!(hold
            .poll(&stale(aio_snap(0, 0, 0, AIO_TS + 360)), true)
            .is_none());

        // A fresh read showing the pause clears it, and a later stale spell
        // starts its own 5 minutes.
        assert!(hold
            .poll(&aio_snap(2, 0, 2359, AIO_TS + 390), true)
            .is_none());
        assert!(!hold.retry.failing());
        assert!(hold
            .poll(&stale(aio_snap(2, 0, 2359, AIO_TS + 420)), true)
            .is_none());
        assert!(!hold.retry.failing());
    }

    #[test]
    fn an_aio_hold_never_captures_from_an_inverter_it_cannot_identify() {
        // Fifth code review #2: a capture saved under an empty serial was
        // later dropped as another inverter's, leaving the all-day pause on.
        let mut hold = Native::new();
        let mut unnamed = aio_snap(0, 0, 0, AIO_TS);
        unnamed.inverter_serial.clear();
        assert!(hold.poll(&unnamed, true).is_none());
        assert_eq!(hold.record, None);
        assert_eq!(hold.state, DispatchHoldState::Idle);
        // It counts as no usable read, so it can't go on silently.
        unnamed.timestamp = AIO_TS + 300;
        unnamed.battery_pause_registers_observed_at = Some(AIO_TS + 300);
        hold.poll(&unnamed, true);
        assert!(hold.retry.cannot_start());
        // Identified again: it starts.
        assert!(hold.poll(&aio_snap(0, 0, 0, AIO_TS + 330), true).is_some());
        assert_eq!(
            hold.record.as_ref().map(|c| c.inverter_serial.as_str()),
            Some("AIO-1")
        );
    }

    #[test]
    fn an_aio_hold_alerts_once_per_dispatch_whatever_fails_first() {
        // Fifth code review #5: a capture after an unread spell cleared the
        // notification, so one dispatch could alert twice.
        let mut hold = Native::new();
        hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS)), true);
        hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS + 300)), true);
        assert!(hold.retry.take_notification(), "first failure alerts");
        // A usable read: the hold starts, but the pause never reads back.
        assert!(hold.poll(&aio_snap(0, 0, 0, AIO_TS + 330), true).is_some());
        assert!(!hold.retry.failing());
        hold.poll(&aio_snap(0, 0, 0, AIO_TS + 360), true);
        hold.poll(&aio_snap(0, 0, 0, AIO_TS + 390), true);
        assert!(!hold.retry.failing(), "only 60 s since the first attempt");
        hold.poll(&aio_snap(0, 0, 0, AIO_TS + 420), true);
        assert!(hold.retry.failing(), "failing again");
        assert!(
            !hold.retry.take_notification(),
            "same dispatch: no second alert"
        );

        // The dispatch ends and the restore reads back; the next dispatch
        // alerts again.
        assert!(hold
            .poll(&aio_snap(2, 0, 2359, AIO_TS + 450), false)
            .is_some());
        assert!(hold.poll(&aio_snap(0, 0, 0, AIO_TS + 480), false).is_none());
        assert_eq!(hold.state, DispatchHoldState::Idle);
        hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS + 3600)), true);
        hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS + 3900)), true);
        assert!(hold.retry.take_notification(), "a new dispatch alerts");
    }

    #[test]
    fn an_aio_hold_ending_before_it_ever_started_lets_the_next_dispatch_alert() {
        let mut hold = Native::new();
        hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS)), true);
        hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS + 300)), true);
        assert!(hold.retry.take_notification());
        hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS + 330)), false);
        hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS + 3600)), true);
        hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS + 3900)), true);
        assert!(hold.retry.take_notification());
    }

    #[test]
    fn an_aio_hold_clears_its_failure_when_it_finds_an_all_day_pause() {
        // Fourth code review #4: the stand-aside branch kept a failure from
        // reads that were unusable, though the battery is in fact paused.
        let mut hold = Native::new();
        hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS)), true);
        hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS + 300)), true);
        assert!(hold.retry.cannot_start());
        assert!(hold
            .poll(&aio_snap(2, 0, 2359, AIO_TS + 330), true)
            .is_none());
        assert!(!hold.retry.failing());
        assert!(!hold.retry.cannot_start());
    }

    #[test]
    fn an_aio_hold_waiting_for_a_read_clears_when_the_dispatch_ends() {
        let mut hold = Native::new();
        hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS)), true);
        hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS + 300)), true);
        assert!(hold.retry.failing());
        assert!(hold
            .poll(&stale(aio_snap(0, 0, 0, AIO_TS + 330)), false)
            .is_none());
        assert!(!hold.retry.failing());
        // The next dispatch starts its own 5 minutes.
        hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS + 3600)), true);
        assert!(!hold.retry.failing());
    }

    #[test]
    fn an_aio_hold_waiting_for_a_read_restarts_its_wait_when_the_clock_steps_back() {
        let mut hold = Native::new();
        hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS)), true);
        hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS - 3600)), true);
        hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS - 3600 + 299)), true);
        assert!(!hold.retry.failing());
        hold.poll(&stale(aio_snap(0, 0, 0, AIO_TS - 3600 + 300)), true);
        assert!(hold.retry.failing());
    }

    #[test]
    fn an_aio_hold_does_not_count_a_stale_read_as_a_refused_pause() {
        let mut hold = Native::new();
        hold.poll(&aio_snap(0, 0, 0, AIO_TS), true).unwrap();
        for t in 1..10 {
            assert!(hold
                .poll(&stale(aio_snap(0, 0, 0, AIO_TS + 30 * t)), true)
                .is_none());
        }
        assert!(!hold.retry.failing());
    }

    #[test]
    fn an_aio_hold_backs_off_a_pause_that_never_reads_back() {
        let mut hold = Native::new();
        let idle = |t| aio_snap(0, 0, 0, AIO_TS + t);
        assert!(hold.poll(&idle(0), true).is_some());
        assert!(hold.poll(&idle(30), true).is_some());
        assert!(hold.poll(&idle(60), true).is_none());
        assert!(!hold.retry.failing(), "only 60 s since the first attempt");
        assert!(hold.poll(&idle(90), true).is_none());
        assert!(hold.retry.failing());
        assert!(hold.poll(&idle(329), true).is_none());
        assert!(hold.poll(&idle(330), true).is_some());
    }

    #[test]
    fn an_aio_restore_is_sent_at_once_then_waits_for_a_fresh_read() {
        let mut hold = Native::new();
        hold.poll(&aio_snap(0, 1600, 1900, AIO_TS), true).unwrap();
        let writes = hold
            .poll(&stale(aio_snap(2, 0, 2359, AIO_TS + 30)), false)
            .expect("the first restore goes out even on a stale read");
        assert_eq!(values(&writes), vec![(318, 0), (319, 1600), (320, 1900)]);
        for t in 2..6 {
            assert!(
                hold.poll(&stale(aio_snap(2, 0, 2359, AIO_TS + 30 * t)), false)
                    .is_none(),
                "a stale read can't refuse the restore"
            );
        }
        assert_eq!(hold.state, DispatchHoldState::Releasing);
        assert!(hold.record.is_some(), "kept until confirmed");
        assert!(hold
            .poll(&aio_snap(0, 1600, 1900, AIO_TS + 300), false)
            .is_none());
        assert_eq!(hold.state, DispatchHoldState::Idle);
        assert_eq!(hold.record, None);
    }

    #[test]
    fn an_aio_restore_that_never_reads_back_is_retried_every_5_minutes() {
        // Code review #1: an AIO that times out on HR 318 writes (#431) must
        // not have three writes resent every poll for the rest of time.
        let mut hold = Native::new();
        hold.poll(&aio_snap(0, 1600, 1900, AIO_TS), true).unwrap();
        let refused = |t| aio_snap(2, 0, 2359, AIO_TS + t);
        assert!(hold.poll(&refused(30), false).is_some());
        assert!(hold.poll(&refused(60), false).is_some());
        assert!(hold.poll(&refused(90), false).is_none());
        assert!(hold.poll(&refused(359), false).is_none());
        assert!(hold.poll(&refused(360), false).is_some(), "still retried");
        assert_eq!(hold.state, DispatchHoldState::Releasing);
        assert!(hold.record.is_some(), "never given up");
        // A new dispatch takes the pause straight back.
        assert!(hold.poll(&refused(370), true).is_none(), "already paused");
        assert_eq!(hold.state, DispatchHoldState::Holding);
        // And when that one ends the restore goes out at once again.
        assert!(hold.poll(&refused(400), false).is_some());
    }

    #[test]
    fn an_aio_restore_is_given_up_after_15_minutes_and_says_what_to_put_back() {
        // The user's call: retry for a fixed time, then alert and stop, rather
        // than owning the battery (and refusing commands) indefinitely.
        let mut hold = Native::new();
        hold.poll(&aio_snap(2, 1600, 1900, AIO_TS), true).unwrap();
        let refused = |t| aio_snap(2, 0, 2359, AIO_TS + t);
        assert!(hold.poll(&refused(30), false).is_some(), "restore at once");
        assert!(hold.poll(&refused(60), false).is_some());
        for t in [90, 400, 700, 929] {
            hold.poll(&refused(t), false);
            assert_eq!(hold.state, DispatchHoldState::Releasing, "{t} s");
            assert!(hold.record.is_some(), "{t} s");
            assert_eq!(hold.retry.take_gave_up(), None, "{t} s");
        }
        assert!(
            hold.poll(&refused(930), false).is_none(),
            "nothing more is sent"
        );
        assert_eq!(hold.state, DispatchHoldState::Idle);
        assert_eq!(hold.record, None, "the capture is let go");
        assert!(!hold.state.is_actively_pausing());
        let detail = hold.retry.take_gave_up().expect("the user is told");
        assert!(detail.contains("pause discharging"), "{detail}");
        assert!(
            detail.contains("16:00") && detail.contains("19:00"),
            "{detail}"
        );
        assert_eq!(hold.retry.take_gave_up(), None, "once");
        // Nothing more happens until the next dispatch.
        assert!(hold.poll(&refused(960), false).is_none());
        assert_eq!(hold.retry.take_gave_up(), None);
    }

    #[test]
    fn an_aio_restore_is_given_up_even_when_it_is_never_read_back() {
        let mut hold = Native::new();
        hold.poll(&aio_snap(0, 1600, 1900, AIO_TS), true).unwrap();
        assert!(hold
            .poll(&stale(aio_snap(2, 0, 2359, AIO_TS + 30)), false)
            .is_some());
        hold.poll(&stale(aio_snap(2, 0, 2359, AIO_TS + 929)), false);
        assert_eq!(hold.state, DispatchHoldState::Releasing);
        assert!(hold
            .poll(&stale(aio_snap(2, 0, 2359, AIO_TS + 930)), false)
            .is_none());
        assert_eq!(hold.state, DispatchHoldState::Idle);
        assert!(hold.retry.take_gave_up().unwrap().contains("off"));
    }

    #[test]
    fn an_aio_restore_that_reads_back_in_time_is_never_given_up() {
        let mut hold = Native::new();
        hold.poll(&aio_snap(0, 1600, 1900, AIO_TS), true).unwrap();
        hold.poll(&aio_snap(2, 0, 2359, AIO_TS + 30), false);
        assert!(hold
            .poll(&aio_snap(0, 1600, 1900, AIO_TS + 929), false)
            .is_none());
        assert_eq!(hold.state, DispatchHoldState::Idle);
        assert_eq!(hold.record, None);
        assert_eq!(hold.retry.take_gave_up(), None);
        assert!(hold
            .poll(&aio_snap(0, 1600, 1900, AIO_TS + 1000), false)
            .is_none());
        assert_eq!(hold.retry.take_gave_up(), None);
    }

    #[test]
    fn a_second_smart_charge_restarts_the_15_minutes() {
        let mut hold = Native::new();
        hold.poll(&aio_snap(0, 1600, 1900, AIO_TS), true).unwrap();
        let refused = |t| aio_snap(2, 0, 2359, AIO_TS + t);
        hold.poll(&refused(30), false);
        // A new smart charge takes the pause straight back...
        hold.poll(&refused(400), true);
        assert_eq!(hold.state, DispatchHoldState::Holding);
        // ...and its own restore gets its own 15 minutes.
        assert!(hold.poll(&refused(1000), false).is_some());
        hold.poll(&refused(1000 + 899), false);
        assert_eq!(hold.state, DispatchHoldState::Releasing);
        hold.poll(&refused(1000 + 900), false);
        assert_eq!(hold.state, DispatchHoldState::Idle);
    }

    #[test]
    fn an_aio_restore_restarts_its_15_minutes_when_the_clock_steps_back() {
        let mut hold = Native::new();
        hold.poll(&aio_snap(0, 1600, 1900, AIO_TS), true).unwrap();
        let refused = |t| aio_snap(2, 0, 2359, AIO_TS + t);
        hold.poll(&refused(30), false);
        hold.poll(&refused(30 - 3600), false);
        hold.poll(&refused(30 - 3600 + 899), false);
        assert_eq!(hold.state, DispatchHoldState::Releasing);
        hold.poll(&refused(30 - 3600 + 900), false);
        assert_eq!(hold.state, DispatchHoldState::Idle);
    }

    #[test]
    fn a_restore_after_a_restart_gets_15_minutes_from_the_first_poll() {
        // lib.rs restores Releasing with the saved capture and a clean retry.
        let mut hold = Native::new();
        hold.state = DispatchHoldState::Releasing;
        hold.record = Some(DispatchHoldNative {
            inverter_serial: "AIO-1".into(),
            device_type_code: "8001".into(),
            prior_mode: 0,
            prior_slot_start: 0,
            prior_slot_end: 0,
        });
        let refused = |t| aio_snap(2, 0, 2359, AIO_TS + t);
        for t in [0, 400, 899] {
            hold.poll(&refused(t), false);
            assert_eq!(hold.state, DispatchHoldState::Releasing, "{t} s");
        }
        hold.poll(&refused(900), false);
        assert_eq!(hold.state, DispatchHoldState::Idle);
    }

    #[test]
    fn an_aio_hold_never_writes_another_inverters_capture() {
        let mut hold = Native::new();
        hold.poll(&aio_snap(0, 1600, 1900, AIO_TS), true).unwrap();
        let other = |t| InverterSnapshot {
            inverter_serial: "AIO-2".into(),
            ..aio_snap(2, 0, 2359, AIO_TS + t)
        };
        // One misread serial mustn't orphan the pause.
        assert!(hold.poll(&other(30), false).is_none());
        assert!(hold.record.is_some());
        assert!(hold
            .poll(&aio_snap(2, 0, 2359, AIO_TS + 60), false)
            .is_some());
        // Three in a row: it really is another inverter.
        for t in [90, 120, 150] {
            assert!(hold.poll(&other(t), false).is_none());
        }
        assert_eq!(hold.record, None);
        assert_eq!(hold.state, DispatchHoldState::Idle);
    }

    #[test]
    fn an_aio_capture_survives_a_model_code_change_on_the_same_inverter() {
        // Code review #6: the serial identifies the inverter. A same-serial
        // code change (a model refinement, a pinned misread after a
        // reconnect) used to count as another inverter and drop the capture,
        // leaving this AIO paused all day with nothing to restore it.
        let mut hold = Native::new();
        hold.poll(&aio_snap(0, 1600, 1900, AIO_TS), true).unwrap();
        let recoded = |t| InverterSnapshot {
            device_type_code: "8002".into(),
            ..aio_snap(2, 0, 2359, AIO_TS + t)
        };
        for t in [30, 60, 90, 120] {
            hold.poll(&recoded(t), false);
        }
        assert!(hold.record.is_some(), "kept for the same serial");
        assert_eq!(hold.state, DispatchHoldState::Releasing);
        assert!(hold
            .poll(
                &InverterSnapshot {
                    device_type_code: "8002".into(),
                    ..aio_snap(0, 1600, 1900, AIO_TS + 150)
                },
                false
            )
            .is_none());
        assert_eq!(hold.record, None, "restored and confirmed");
    }

    #[test]
    fn a_restart_mid_hold_resumes_the_aio_pause_from_the_record() {
        // lib.rs restores Releasing; the dispatch is still running.
        let mut hold = Native::new();
        hold.state = DispatchHoldState::Releasing;
        hold.record = Some(DispatchHoldNative {
            inverter_serial: "AIO-1".into(),
            device_type_code: "8001".into(),
            prior_mode: 0,
            prior_slot_start: 1600,
            prior_slot_end: 1900,
        });
        assert!(hold.poll(&aio_snap(2, 0, 2359, AIO_TS), true).is_none());
        assert_eq!(hold.state, DispatchHoldState::Holding);
        assert_eq!(hold.record.as_ref().unwrap().prior_slot_start, 1600);
    }

    // ---- All pause owners together ----

    struct Owners {
        temperature_config: TemperatureLimiterConfig,
        temperature_state: TemperatureLimiterState,
        load_config: LoadLimiterConfig,
        load_state: LoadLimiterState,
        dispatch_state: DispatchHoldState,
        dispatch_retry: DispatchHoldRetry,
        native_retry: crate::inverter::native_pause::NativePauseRetry,
        native_hold: Option<NativePauseHold>,
        saved: Option<LoadLimiterSaved>,
        external_pause: bool,
        manual_pause: bool,
        charge: crate::inverter::charge_cap::ChargeCapRequest,
        charge_blocked: bool,
        borrowed_prior: Option<(u16, u16, u16)>,
    }

    impl Owners {
        fn new() -> Self {
            Self {
                temperature_config: TemperatureLimiterConfig::default(),
                temperature_state: TemperatureLimiterState::Idle,
                load_config: LoadLimiterConfig {
                    enabled: true,
                    threshold_w: 3000,
                    trigger_delay_minutes: 1,
                    ..Default::default()
                },
                load_state: LoadLimiterState::Idle,
                dispatch_state: DispatchHoldState::Idle,
                dispatch_retry: DispatchHoldRetry::default(),
                native_retry: Default::default(),
                native_hold: None,
                saved: None,
                external_pause: false,
                manual_pause: false,
                charge: Default::default(),
                charge_blocked: false,
                borrowed_prior: None,
            }
        }

        fn poll(
            &mut self,
            snap: &InverterSnapshot,
            in_dispatch: bool,
        ) -> Vec<(&'static str, Vec<RegisterWrite>)> {
            evaluate_pause_limiters(
                snap,
                PauseLimiters {
                    temperature_config: &self.temperature_config,
                    temperature_state: &mut self.temperature_state,
                    load_config: &self.load_config,
                    load_state: &mut self.load_state,
                    dispatch_state: &mut self.dispatch_state,
                    dispatch_retry: &mut self.dispatch_retry,
                    native_retry: &mut self.native_retry,
                    native_hold: &mut self.native_hold,
                    external_pause: self.external_pause,
                    charge: self.charge,
                    charge_blocked: &mut self.charge_blocked,
                    manual_pause: self.manual_pause,
                    saved: &mut self.saved,
                    borrowed_prior: self.borrowed_prior,
                },
                in_dispatch,
                60,
                12 * 60,
                false,
            )
        }
    }

    fn load_snap(mode: BatteryMode, reserve: u8, home_power: i32) -> InverterSnapshot {
        InverterSnapshot {
            home_power,
            ..dispatch_snap(mode, reserve)
        }
    }

    /// The reserve-path hold, kept for models without HR 318 (a Gen1 on
    /// firmware HEM can't tell has it): Gen2/Gen3 pause natively (#529).
    fn reserve_model(mut snap: InverterSnapshot) -> InverterSnapshot {
        snap.device_type = DeviceType::Gen1Hybrid;
        snap.firmware_version = String::new();
        snap
    }

    fn reserve_dispatch_snap(mode: BatteryMode, reserve: u8) -> InverterSnapshot {
        reserve_model(dispatch_snap(mode, reserve))
    }

    fn reserve_dispatch_snap_at(
        mode: BatteryMode,
        reserve: u8,
        timestamp: i64,
    ) -> InverterSnapshot {
        reserve_model(dispatch_snap_at(mode, reserve, timestamp))
    }

    fn reserve_load_snap(mode: BatteryMode, reserve: u8, home_power: i32) -> InverterSnapshot {
        reserve_model(load_snap(mode, reserve, home_power))
    }

    /// A charge slot 11:00-13:00 around the [`Owners`] clock (12:00).
    fn in_charge_slot(mut snap: InverterSnapshot) -> InverterSnapshot {
        snap.enable_charge = true;
        snap.charge_slots[0] = ScheduleSlot {
            enabled: true,
            start_hour: 11,
            start_minute: 0,
            end_hour: 13,
            end_minute: 0,
            target_soc: 100,
        };
        snap
    }

    #[test]
    fn the_dispatch_hold_sits_out_a_running_charge_slot() {
        // 9 Nov 23:30: the user's own charge slot was charging the battery
        // when the car's smart charge began. A charging battery can't feed
        // the car, so there is nothing to pause.
        let mut owners = Owners::new();
        let eco = |t| InverterSnapshot {
            timestamp: t,
            ..reserve_dispatch_snap(BatteryMode::Eco, 4)
        };
        assert!(owners.poll(&in_charge_slot(eco(1000)), true).is_empty());
        assert_eq!(owners.dispatch_state, DispatchHoldState::Idle);
        assert_eq!(owners.saved, None);
        assert!(!owners.dispatch_retry.failing());

        // The slot ends before the car's charge does: the hold pauses then.
        let writes = owners.poll(&eco(1030), true);
        assert_eq!(writes.len(), 1);
        assert!(has_write(&writes[0].1, HR_BATTERY_SOC_RESERVE, 100));
        assert_eq!(owners.dispatch_state, DispatchHoldState::Holding);
    }

    #[test]
    fn the_page_is_told_only_when_the_hold_sits_out_for_a_charge_slot() {
        let slot = in_charge_slot(dispatch_snap(BatteryMode::Eco, 4));
        let idle = DispatchHoldState::Idle;
        assert!(dispatch_hold_left_to_charge_slot(
            &slot,
            true,
            &idle,
            12 * 60
        ));
        assert!(
            !dispatch_hold_left_to_charge_slot(&slot, false, &idle, 12 * 60),
            "no smart charge running"
        );
        assert!(
            !dispatch_hold_left_to_charge_slot(&slot, true, &DispatchHoldState::Holding, 12 * 60),
            "already holding"
        );
        assert!(
            !dispatch_hold_left_to_charge_slot(&slot, true, &idle, 14 * 60),
            "outside the slot"
        );
    }

    #[test]
    fn the_dispatch_hold_keeps_holding_when_a_charge_slot_starts() {
        // Reserve 100 doesn't stop the slot charging, so the hold doesn't let
        // go and re-pause around it.
        let mut owners = Owners::new();
        owners.poll(&reserve_dispatch_snap_at(BatteryMode::Eco, 4, 1000), true);
        assert_eq!(owners.dispatch_state, DispatchHoldState::Holding);
        let paused = in_charge_slot(reserve_dispatch_snap_at(BatteryMode::EcoPaused, 100, 1030));
        assert!(owners.poll(&paused, true).is_empty());
        assert_eq!(owners.dispatch_state, DispatchHoldState::Holding);
    }

    #[test]
    fn the_dispatch_hold_still_pauses_a_slot_that_is_not_charging() {
        let mut owners = Owners::new();
        // Charging switched off: the slot times alone charge nothing.
        let mut disabled = in_charge_slot(reserve_dispatch_snap_at(BatteryMode::Eco, 4, 1000));
        disabled.enable_charge = false;
        assert_eq!(owners.poll(&disabled, true).len(), 1);

        // Charging paused by HR 318 (the charge cap, a remote pause).
        for mode in [1, 3] {
            let mut owners = Owners::new();
            let mut capped = in_charge_slot(reserve_dispatch_snap_at(BatteryMode::Eco, 4, 1000));
            capped.battery_pause_mode = mode;
            assert_eq!(owners.poll(&capped, true).len(), 1, "pause mode {mode}");
        }
    }

    // ---- #529 phase 4: the charge cap on the shared record ----

    use crate::modbus::registers::{
        HR_BATTERY_PAUSE_MODE, HR_BATTERY_PAUSE_SLOT_1_END, HR_BATTERY_PAUSE_SLOT_1_START,
    };

    fn pause_regs(writes: &[(&'static str, Vec<RegisterWrite>)]) -> Vec<(u16, u16)> {
        writes
            .iter()
            .flat_map(|(_, w)| w.iter())
            .filter(|w| {
                [
                    HR_BATTERY_PAUSE_MODE,
                    HR_BATTERY_PAUSE_SLOT_1_START,
                    HR_BATTERY_PAUSE_SLOT_1_END,
                ]
                .contains(&w.address)
            })
            .map(|w| (w.address, w.value))
            .collect()
    }

    fn pause_batch(mode: u16, start: u16, end: u16) -> Vec<(u16, u16)> {
        vec![
            (HR_BATTERY_PAUSE_SLOT_1_START, start),
            (HR_BATTERY_PAUSE_SLOT_1_END, end),
            (HR_BATTERY_PAUSE_MODE, mode),
        ]
    }

    const CAP_WANTS: crate::inverter::charge_cap::ChargeCapRequest =
        crate::inverter::charge_cap::ChargeCapRequest {
            wants: true,
            hold_still: false,
        };

    #[test]
    fn the_cap_and_the_dispatch_hold_share_hr318_and_let_go_separately() {
        use crate::inverter::native_pause::{OWNER_CHARGE, OWNER_DISCHARGE};
        let mut owners = Owners::new();
        owners.load_config.enabled = false;
        owners.charge = CAP_WANTS;

        // The cap pauses charging over the user's 16:00-19:00 window.
        let writes = owners.poll(&aio_snap(0, 1600, 1900, AIO_TS), false);
        assert_eq!(pause_regs(&writes), pause_batch(1, 0, 2359), "{writes:?}");
        assert_eq!(writes[0].0, NATIVE_CHARGE_CAP_LABEL);
        let record = owners.native_hold.clone().expect("captured");
        assert_eq!(record.owners, OWNER_CHARGE);
        assert_eq!(record.prior(), (0, 1600, 1900));

        // A smart charge starts: discharge joins, mode 3, same prior.
        let writes = owners.poll(&aio_snap(1, 0, 2359, AIO_TS + 30), true);
        assert_eq!(pause_regs(&writes), pause_batch(3, 0, 2359), "{writes:?}");
        let record = owners.native_hold.clone().expect("kept");
        assert_eq!(record.owners, OWNER_CHARGE | OWNER_DISCHARGE);
        assert_eq!(
            record.prior(),
            (0, 1600, 1900),
            "the user's window, not the cap's"
        );

        // The smart charge ends: back to charge-only, the cap still holding.
        let writes = owners.poll(&aio_snap(3, 0, 2359, AIO_TS + 60), false);
        assert_eq!(pause_regs(&writes), pause_batch(1, 0, 2359), "{writes:?}");
        assert_eq!(owners.native_hold.as_ref().unwrap().owners, OWNER_CHARGE);

        // The cap lets go: the user's window comes back.
        owners.charge = Default::default();
        let writes = owners.poll(&aio_snap(1, 0, 2359, AIO_TS + 90), false);
        assert_eq!(
            pause_regs(&writes),
            vec![
                (HR_BATTERY_PAUSE_MODE, 0),
                (HR_BATTERY_PAUSE_SLOT_1_START, 1600),
                (HR_BATTERY_PAUSE_SLOT_1_END, 1900),
            ],
            "mode first: {writes:?}"
        );
        assert!(owners
            .poll(&aio_snap(0, 1600, 1900, AIO_TS + 120), false)
            .is_empty());
        assert_eq!(owners.native_hold, None);
    }

    #[test]
    fn the_cap_letting_go_under_the_dispatch_hold_leaves_discharge_paused() {
        use crate::inverter::native_pause::OWNER_DISCHARGE;
        let mut owners = Owners::new();
        owners.load_config.enabled = false;
        owners.charge = CAP_WANTS;
        owners.poll(&aio_snap(0, 1600, 1900, AIO_TS), true);
        owners.poll(&aio_snap(3, 0, 2359, AIO_TS + 30), true);
        assert_eq!(owners.native_hold.as_ref().unwrap().applied_mode, 3);

        owners.charge = Default::default();
        let writes = owners.poll(&aio_snap(3, 0, 2359, AIO_TS + 60), true);
        assert_eq!(pause_regs(&writes), pause_batch(2, 0, 2359), "{writes:?}");
        let record = owners.native_hold.clone().expect("kept");
        assert_eq!(record.owners, OWNER_DISCHARGE);
        assert_eq!(record.prior(), (0, 1600, 1900));
    }

    #[test]
    fn the_caps_pause_waits_untouched_while_another_controller_has_hr318() {
        let mut owners = Owners::new();
        owners.load_config.enabled = false;
        owners.charge = CAP_WANTS;
        owners.poll(&aio_snap(0, 1600, 1900, AIO_TS), false);
        owners.poll(&aio_snap(1, 0, 2359, AIO_TS + 30), false);
        let before = owners.native_hold.clone();
        assert!(before.is_some());

        // A remote pause (the external pause) writes mode 2.
        owners.external_pause = true;
        owners.charge = crate::inverter::charge_cap::ChargeCapRequest {
            wants: true,
            hold_still: true,
        };
        assert!(owners
            .poll(&aio_snap(2, 0, 2359, AIO_TS + 60), false)
            .is_empty());
        assert_eq!(owners.native_hold, before);

        // Calibration lifts HR 318 to 0 while it runs: nothing is put back.
        owners.external_pause = false;
        assert!(owners
            .poll(&aio_snap(0, 1600, 1900, AIO_TS + 90), false)
            .is_empty());
        assert_eq!(owners.native_hold, before);
    }

    #[test]
    fn an_aio_hold_sits_out_a_running_charge_slot_too() {
        let mut owners = Owners::new();
        let slot = in_charge_slot(aio_snap(0, 0, 0, AIO_TS));
        assert!(owners.poll(&slot, true).is_empty());
        assert_eq!(owners.native_hold, None);
        assert_eq!(owners.dispatch_state, DispatchHoldState::Idle);
        assert_eq!(owners.poll(&aio_snap(0, 0, 0, AIO_TS + 30), true).len(), 1);
        assert!(owners.native_hold.is_some());
    }

    #[test]
    fn a_failing_hold_alerts_only_once_the_battery_discharges() {
        // "May be charging the car" is only true when the battery is
        // discharging; charging or idle, the alert waits.
        let (mut state, mut retry, mut saved) = refused_hold();
        hold_poll(
            &dispatch_snap_at(BatteryMode::Eco, 4, 1060),
            true,
            &mut state,
            &mut retry,
            &mut saved,
            false,
        );
        assert!(retry.failing());
        assert!(!retry.take_notification_while_discharging(-2893));
        assert!(!retry.take_notification_while_discharging(0));
        assert!(!retry.take_notification_while_discharging(40), "idle noise");
        assert!(retry.take_notification_while_discharging(1500));
        assert!(
            !retry.take_notification_while_discharging(1500),
            "still once per dispatch"
        );
    }

    #[test]
    fn a_native_load_limiter_does_not_touch_the_reserve_mid_dispatch() {
        // The AIO hold pauses with HR 318, so a load limiter pausing during
        // the dispatch joins the same discharge owner. Releasing it writes no
        // reserve: the dispatch still owns the pause, and a stale pre-#529
        // reserve baseline is never used on the native path.
        let mut owners = Owners::new();
        let snap = |reserve, home_power, t| InverterSnapshot {
            home_power,
            battery_mode: if reserve == 100 {
                BatteryMode::EcoPaused
            } else {
                BatteryMode::Eco
            },
            battery_reserve: reserve,
            ..aio_snap(0, 0, 0, AIO_TS + t)
        };
        let writes = owners.poll(&snap(23, 500, 0), true);
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, "Dispatch hold");
        assert!(owners.native_hold.is_some());
        assert_eq!(owners.saved, None, "the reserve is not the hold's");

        owners.load_state = LoadLimiterState::LowLoadPending { consecutive: 99 };
        owners.saved = Some(LoadLimiterSaved { reserve: 23 });
        let mut snap_paused = snap(4, 500, 30);
        snap_paused.battery_pause_mode_raw = Some(2);
        snap_paused.battery_pause_slot_end_raw = Some(2359);
        let writes = owners.poll(&snap_paused, true);
        assert!(writes.is_empty(), "{writes:?}");
        assert!(owners.native_hold.is_some());
        assert_eq!(owners.dispatch_state, DispatchHoldState::Holding);
        assert_eq!(owners.saved, Some(LoadLimiterSaved { reserve: 23 }));
    }

    fn aio_load_snap(home_power: i32, timestamp: i64) -> InverterSnapshot {
        InverterSnapshot {
            home_power,
            ..aio_snap(0, 0, 0, timestamp)
        }
    }

    fn confirmed_native_load(mut snap: InverterSnapshot) -> InverterSnapshot {
        let timestamp = snap.timestamp;
        snap.battery_pause_mode_raw = Some(2);
        snap.battery_pause_slot_start_raw = Some(0);
        snap.battery_pause_slot_end_raw = Some(2359);
        snap.battery_pause_registers_observed_at = Some(timestamp);
        snap
    }

    #[test]
    fn an_upgrade_finishes_a_reserve_pause_saved_with_no_baseline() {
        // Code review (11 Dec) #5: an older HEM left the limiter pausing with
        // reserve 100 and no saved reserve. After the upgrade it must still
        // put the reserve back, not move to the native path and strand it.
        for temperature in [false, true] {
            let mut owners = Owners::new();
            owners.temperature_config = TemperatureLimiterConfig {
                enabled: true,
                ..Default::default()
            };
            if temperature {
                owners.temperature_state = TemperatureLimiterState::PausedFromRestart;
            } else {
                owners.load_state = LoadLimiterState::PausedFromRestart;
            }
            let mut snap = aio_load_snap(500, 1000);
            snap.battery_mode = BatteryMode::EcoPaused;
            snap.battery_reserve = 100;
            let mut writes = Vec::new();
            for t in [1000, 1060, 1120, 1180, 1240] {
                snap.timestamp = t;
                snap.battery_pause_registers_observed_at = Some(t);
                writes.extend(owners.poll(&snap, false));
            }
            assert!(
                writes
                    .iter()
                    .any(|(_, w)| has_write(w, HR_BATTERY_SOC_RESERVE, 4)),
                "temperature={temperature}: {writes:?}"
            );
            assert!(owners.native_hold.is_none(), "temperature={temperature}");
        }
    }

    #[test]
    fn a_native_load_limiter_pauses_and_restores_without_the_reserve() {
        let mut owners = Owners::new();
        assert!(owners.poll(&aio_load_snap(4000, 1000), false).is_empty());
        let start = owners.poll(&aio_load_snap(4000, 1001), false);
        assert_eq!(start.len(), 1);
        assert_eq!(start[0].0, NATIVE_LOAD_LIMITER_LABEL);
        assert_eq!(
            values(&start[0].1),
            vec![(319, 0), (320, 2359), (318, 2)],
            "window first, then mode; never HR 110"
        );
        assert_eq!(owners.load_state, LoadLimiterState::Paused);
        assert_eq!(
            owners.native_hold.as_ref().map(|hold| hold.owners),
            Some(crate::inverter::native_pause::OWNER_DISCHARGE)
        );
        assert_eq!(owners.saved, None, "a native pause has no reserve baseline");

        // Fresh read-back confirms the pause: nothing more is sent.
        assert!(owners
            .poll(&confirmed_native_load(aio_load_snap(4000, 1030)), false)
            .is_empty());

        // The load drops: one poll of recovery still holds, the next releases.
        let mut low = confirmed_native_load(aio_load_snap(500, 1060));
        low.timestamp = 1060;
        low.battery_pause_registers_observed_at = Some(1060);
        assert!(owners.poll(&low, false).is_empty());
        assert_eq!(
            owners.load_state,
            LoadLimiterState::LowLoadPending { consecutive: 1 }
        );
        let mut low = confirmed_native_load(aio_load_snap(500, 1090));
        low.timestamp = 1090;
        low.battery_pause_registers_observed_at = Some(1090);
        let release = owners.poll(&low, false);
        assert_eq!(release.len(), 1);
        assert_eq!(release[0].0, NATIVE_LOAD_LIMITER_LABEL);
        assert_eq!(
            values(&release[0].1),
            vec![(318, 0), (319, 0), (320, 0)],
            "mode first, then the window; never HR 110"
        );
        assert_eq!(owners.load_state, LoadLimiterState::Idle);
        assert_eq!(owners.saved, None);

        // Fresh read-back of the prior registers drops the record.
        assert!(owners.poll(&aio_load_snap(500, 1120), false).is_empty());
        assert!(owners.native_hold.is_none());
    }

    #[test]
    fn a_native_load_limiter_reasserts_a_fresh_lapse_in_every_active_state() {
        // 9 Dec 16:42/17:08: the pause was reverted, the state moved through
        // LowLoadPending, and the card said paused while the battery
        // discharged. A fresh read that doesn't show HEM's mode is answered
        // on that poll, whatever the active state.
        for state in [
            LoadLimiterState::Paused,
            LoadLimiterState::LowLoadPending { consecutive: 0 },
            LoadLimiterState::PausedFromRestart,
        ] {
            let mut owners = Owners::new();
            assert!(owners.poll(&aio_load_snap(4000, 2000), false).is_empty());
            assert_eq!(owners.poll(&aio_load_snap(4000, 2001), false).len(), 1);
            owners.load_state = state.clone();
            let writes = owners.poll(&aio_load_snap(4000, 2030), false);
            assert_eq!(writes.len(), 1, "{state:?}: {writes:?}");
            assert_eq!(writes[0].0, NATIVE_LOAD_LIMITER_LABEL);
            assert_eq!(
                values(&writes[0].1),
                vec![(319, 0), (320, 2359), (318, 2)],
                "{state:?}"
            );
        }
    }

    #[test]
    fn a_restart_mid_native_pause_re_pauses_high_and_restores_low() {
        let capture = || crate::inverter::native_pause::NativePauseHold {
            inverter_serial: "AIO-1".into(),
            device_type_code: "8001".into(),
            firmware_version: String::new(),
            prior_mode: 0,
            prior_start: 0,
            prior_end: 0,
            owners: crate::inverter::native_pause::OWNER_DISCHARGE,
            applied_mode: 2,
            applied_start: 0,
            applied_end: 2359,
            mode_only: false,
            unreadable: false,
            dispatch_hold: false,
            discharge_held: false,
        };
        // The load is still high: keep the persisted pause, no new write.
        let mut owners = Owners::new();
        owners.load_state = LoadLimiterState::PausedFromRestart;
        owners.native_hold = Some(capture());
        let high = confirmed_native_load(aio_load_snap(4000, 5000));
        assert!(owners.poll(&high, false).is_empty());
        assert_eq!(owners.load_state, LoadLimiterState::Paused);
        assert!(owners.native_hold.is_some());

        // The load has dropped while HEM was down: release and restore.
        let mut owners = Owners::new();
        owners.load_state = LoadLimiterState::PausedFromRestart;
        owners.native_hold = Some(capture());
        let low = confirmed_native_load(aio_load_snap(500, 6000));
        let writes = owners.poll(&low, false);
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, NATIVE_LOAD_LIMITER_LABEL);
        assert_eq!(values(&writes[0].1), vec![(318, 0), (319, 0), (320, 0)]);
        // Released at once like any other release (review, 10 Dec, #5); the
        // record carries the restore until it reads back.
        assert_eq!(owners.load_state, LoadLimiterState::Idle);
        assert_eq!(owners.native_hold.as_ref().map(|hold| hold.owners), Some(0));
        assert!(owners.poll(&aio_load_snap(500, 6030), false).is_empty());
        assert!(owners.native_hold.is_none());
    }

    #[test]
    fn a_stale_read_does_not_reassert_a_native_load_pause() {
        let mut owners = Owners::new();
        assert!(owners.poll(&aio_load_snap(4000, 3000), false).is_empty());
        assert_eq!(owners.poll(&aio_load_snap(4000, 3001), false).len(), 1);
        let mut stale = aio_load_snap(4000, 3030);
        stale.battery_pause_registers_observed_at = Some(3000);
        assert!(owners.poll(&stale, false).is_empty());
    }

    #[test]
    fn disabling_the_native_load_limiter_releases_the_pause_at_once_in_the_state_machine() {
        let mut owners = Owners::new();
        assert!(owners.poll(&aio_load_snap(4000, 4000), false).is_empty());
        assert_eq!(owners.poll(&aio_load_snap(4000, 4001), false).len(), 1);
        owners.load_config.enabled = false;
        let confirmed = confirmed_native_load(aio_load_snap(4000, 4030));
        let writes = owners.poll(&confirmed, false);
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, NATIVE_LOAD_LIMITER_LABEL);
        assert_eq!(values(&writes[0].1), vec![(318, 0), (319, 0), (320, 0)]);
        assert_eq!(owners.load_state, LoadLimiterState::Idle);
    }

    fn gen3_dispatch_snap(mode: BatteryMode, reserve: u8, timestamp: i64) -> InverterSnapshot {
        InverterSnapshot {
            timestamp,
            battery_mode: mode,
            battery_reserve: reserve,
            device_type: DeviceType::Gen3Hybrid,
            device_type_code: "2001".into(),
            inverter_serial: "G3-1".into(),
            battery_pause_mode_raw: Some(0),
            battery_pause_slot_start_raw: Some(0),
            battery_pause_slot_end_raw: Some(0),
            battery_pause_registers_observed_at: Some(timestamp),
            ..Default::default()
        }
    }

    fn writes_register(batches: &[(&'static str, Vec<RegisterWrite>)], address: u16) -> bool {
        batches
            .iter()
            .any(|(_, writes)| writes.iter().any(|w| w.address == address))
    }

    #[test]
    fn a_gen3_dispatch_hold_pauses_with_hr318_and_leaves_the_reserve_alone() {
        // #529 phase 4: the reserve = 100 hold trickle-charged the battery on
        // every model it ran on. Wherever HR 318 works the hold pauses with
        // it, as on the AIO, and the reserve is never written.
        let mut owners = Owners::new();
        let mut snap = gen3_dispatch_snap(BatteryMode::Eco, 23, 1000);
        snap.battery_pause_slot_start_raw = Some(1600);
        snap.battery_pause_slot_end_raw = Some(1900);
        let start = owners.poll(&snap, true);
        assert_eq!(start.len(), 1, "{start:?}");
        assert_eq!(start[0].0, DISPATCH_HOLD_LABEL);
        assert_eq!(values(&start[0].1), vec![(319, 0), (320, 2359), (318, 2)]);
        assert!(!writes_register(&start, HR_BATTERY_SOC_RESERVE));
        assert_eq!(owners.dispatch_state, DispatchHoldState::Holding);
        assert!(owners
            .native_hold
            .as_ref()
            .is_some_and(|hold| hold.dispatch_hold));

        let mut held = gen3_dispatch_snap(BatteryMode::Eco, 23, 1030);
        held.battery_pause_mode_raw = Some(2);
        held.battery_pause_slot_end_raw = Some(2359);
        assert!(owners.poll(&held, true).is_empty());

        held.timestamp = 1060;
        held.battery_pause_registers_observed_at = Some(1060);
        let end = owners.poll(&held, false);
        assert_eq!(values(&end[0].1), vec![(318, 0), (319, 1600), (320, 1900)]);
        assert!(!writes_register(&end, HR_BATTERY_SOC_RESERVE));
        assert_eq!(owners.dispatch_state, DispatchHoldState::Releasing);
        assert_eq!(owners.saved, None);
    }

    #[test]
    fn a_load_limiter_native_pause_is_not_reported_as_the_dispatch_hold() {
        // Code review #2: on an AIO any native record moved the dispatch hold
        // to Holding/Releasing, so the load limiter's pause refused Force and
        // Pause with "dispatch hold restoring".
        let mut owners = Owners::new();
        owners.poll(&aio_load_snap(4000, 1000), false);
        assert_eq!(owners.poll(&aio_load_snap(4000, 1001), false).len(), 1);
        assert!(owners.native_hold.is_some());
        assert_eq!(owners.dispatch_state, DispatchHoldState::Idle);
        owners.poll(&confirmed_native_load(aio_load_snap(4000, 1030)), false);
        assert_eq!(owners.dispatch_state, DispatchHoldState::Idle);

        // A dispatch joining the limiter's pause is the hold's too.
        owners.poll(&confirmed_native_load(aio_load_snap(4000, 1060)), true);
        assert_eq!(owners.dispatch_state, DispatchHoldState::Holding);
        // The dispatch ends with the limiter still holding: not the hold's.
        owners.poll(&confirmed_native_load(aio_load_snap(4000, 1090)), false);
        assert_eq!(owners.dispatch_state, DispatchHoldState::Idle);

        // The limiter releases: still not the hold's restore.
        owners.load_config.enabled = false;
        let release = owners.poll(&confirmed_native_load(aio_load_snap(500, 1120)), false);
        assert!(
            writes_register(&release, crate::modbus::registers::HR_BATTERY_PAUSE_MODE),
            "{release:?}"
        );
        assert_eq!(owners.dispatch_state, DispatchHoldState::Idle);
    }

    #[test]
    fn a_refused_native_load_pause_backs_off_instead_of_resending_every_poll() {
        // Code review #3: the lapse reassert bypassed the #431 back-off.
        let mut owners = Owners::new();
        owners.poll(&aio_load_snap(4000, 1000), false);
        assert_eq!(owners.poll(&aio_load_snap(4000, 1001), false).len(), 1);
        assert!(owners
            .poll(&confirmed_native_load(aio_load_snap(4000, 1030)), false)
            .is_empty());
        // The pause lapses and the inverter keeps refusing it.
        assert_eq!(owners.poll(&aio_load_snap(4000, 1060), false).len(), 1);
        assert_eq!(owners.poll(&aio_load_snap(4000, 1090), false).len(), 1);
        for t in [1120, 1150, 1300] {
            let writes = owners.poll(&aio_load_snap(4000, t), false);
            assert!(writes.is_empty(), "t={t}: {writes:?}");
        }
        assert_eq!(owners.poll(&aio_load_snap(4000, 1390), false).len(), 1);
    }

    fn gen3_load_snap(home_power: i32, timestamp: i64) -> InverterSnapshot {
        InverterSnapshot {
            home_power,
            soc: 50,
            firmware_version: "310".into(),
            ..gen3_dispatch_snap(BatteryMode::Eco, 4, timestamp)
        }
    }

    fn gen3_reserve_snap(reserve: u8, home_power: i32, timestamp: i64) -> InverterSnapshot {
        InverterSnapshot {
            battery_reserve: reserve,
            battery_power_mode: 1,
            enable_discharge: false,
            soc: 37,
            ..gen3_load_snap(home_power, timestamp)
        }
    }

    fn writes_reserve(batches: &[(&'static str, Vec<RegisterWrite>)], reserve: u16) -> bool {
        batches
            .iter()
            .any(|(_, w)| has_write(w, HR_BATTERY_SOC_RESERVE, reserve))
    }

    /// A load limiter pausing through the reserve when HEM was upgraded (an
    /// older HEM started it under the external pause): it finishes there.
    fn reserve_pause_from_before(owners: &mut Owners) {
        owners.load_state = LoadLimiterState::Paused;
        owners.saved = Some(LoadLimiterSaved { reserve: 20 });
    }

    #[test]
    fn a_reserve_load_pause_the_dispatch_hold_joins_still_puts_the_reserve_back() {
        // Review, 10 Dec, #4: the hold's native record has a discharge owner,
        // which made the reserve-path limiter look native; its saved reserve
        // was never written back.
        let mut owners = Owners::new();
        reserve_pause_from_before(&mut owners);
        // The hold shares the reserve pause instead, as the temperature
        // limiter and the dashboard Pause do.
        let start = owners.poll(&gen3_reserve_snap(37, 4000, 1000), true);
        assert!(pause_regs(&start).is_empty(), "{start:?}");
        assert!(owners.native_hold.is_none());
        assert!(owners.dispatch_state.is_actively_pausing());
        let raised = |home_power, timestamp| InverterSnapshot {
            battery_mode: BatteryMode::EcoPaused,
            ..gen3_reserve_snap(100, home_power, timestamp)
        };
        owners.poll(&raised(500, 1030), true);
        owners.poll(&raised(500, 1060), true);
        // The smart charge ends with the load low: the user's 20 comes back.
        let mut release = Vec::new();
        for t in [1090, 1120, 1150] {
            release.extend(owners.poll(&raised(500, t), false));
        }
        assert!(writes_reserve(&release, 20), "{release:?}");
        assert!(pause_regs(&release).is_empty(), "{release:?}");
        assert!(owners.native_hold.is_none());
    }

    #[test]
    fn a_reserve_load_pause_under_the_external_pause_puts_the_reserve_back() {
        // Review (10 Dec) #2: the external pause counted as a reserve
        // co-owner, so the release wrote nothing; it never restores HR 110.
        let mut owners = Owners::new();
        owners.external_pause = true;
        reserve_pause_from_before(&mut owners);
        let held = owners.poll(&gen3_reserve_snap(37, 4000, 1000), false);
        assert!(owners.native_hold.is_none(), "{held:?}");
        owners.poll(&gen3_reserve_snap(37, 500, 1060), false);
        let release = owners.poll(&gen3_reserve_snap(37, 500, 1090), false);
        assert!(writes_reserve(&release, 20), "{release:?}");
    }

    #[test]
    fn a_reserve_load_pause_finishes_on_the_reserve_when_the_external_pause_ends() {
        // Review (10 Dec) #2: moving to HR 318 mid-pause left reserve = SOC.
        let mut owners = Owners::new();
        owners.external_pause = true;
        reserve_pause_from_before(&mut owners);
        owners.poll(&gen3_reserve_snap(37, 4000, 1000), false);
        owners.external_pause = false;
        let held = owners.poll(&gen3_reserve_snap(37, 4000, 1060), false);
        assert!(
            !writes_register(&held, crate::modbus::registers::HR_BATTERY_PAUSE_MODE),
            "{held:?}"
        );
        assert!(owners.native_hold.is_none());
        owners.poll(&gen3_reserve_snap(37, 500, 1090), false);
        let release = owners.poll(&gen3_reserve_snap(37, 500, 1120), false);
        assert!(writes_reserve(&release, 20), "{release:?}");
    }

    #[test]
    fn under_the_external_pause_the_load_limiter_waits_then_pauses_natively() {
        // #529 phase 5: a model with HR 318 never pauses with the reserve.
        // The external pause owns HR 318 while it runs, so the limiter starts
        // nothing (no reserve = SOC, no record over another pause) and takes
        // HR 318 once it ends.
        let mut owners = Owners::new();
        owners.external_pause = true;
        for t in [1000, 1030, 1060] {
            let writes = owners.poll(&gen3_load_snap(4000, t), false);
            assert!(writes.is_empty(), "t={t}: {writes:?}");
            assert!(owners.native_hold.is_none());
            assert_eq!(owners.saved, None);
        }
        owners.external_pause = false;
        let writes = owners.poll(&gen3_load_snap(4000, 1090), false);
        assert!(
            writes_register(&writes, crate::modbus::registers::HR_BATTERY_PAUSE_MODE),
            "{writes:?}"
        );
        assert!(
            !writes_register(&writes, HR_BATTERY_SOC_RESERVE),
            "{writes:?}"
        );
        assert!(owners.native_hold.is_some());
    }

    #[test]
    fn an_eco_paused_with_no_record_is_left_alone_and_never_reserve_paused() {
        // A reserve-100 pause another app (or an older HEM) left already
        // stops discharge: the limiter waits natively rather than taking it
        // over on the reserve path.
        let mut owners = Owners::new();
        let paused = |t| InverterSnapshot {
            battery_mode: BatteryMode::EcoPaused,
            ..gen3_reserve_snap(100, 4000, t)
        };
        for t in [1000, 1030, 1060] {
            let writes = owners.poll(&paused(t), false);
            assert!(
                !writes_register(&writes, HR_BATTERY_SOC_RESERVE),
                "t={t}: {writes:?}"
            );
        }
        assert_eq!(owners.saved, None);
    }

    #[test]
    fn a_native_start_waiting_for_its_record_stays_native() {
        // Re-audit of the #2 fix: Paused with no record yet (no fresh read)
        // must not drop to the reserve path, whose release would write 4
        // over the user's reserve.
        let mut owners = Owners::new();
        owners.poll(&gen3_load_snap(4000, 1000), false);
        let stale = InverterSnapshot {
            battery_pause_registers_observed_at: None,
            ..gen3_load_snap(4000, 1001)
        };
        let writes = owners.poll(&stale, false);
        assert!(writes.is_empty(), "{writes:?}");
        assert_eq!(owners.load_state, LoadLimiterState::Paused);
        let writes = owners.poll(&stale, false);
        assert!(
            !writes_register(&writes, HR_BATTERY_SOC_RESERVE),
            "{writes:?}"
        );
        assert_eq!(owners.saved, None);
        let start = owners.poll(&gen3_load_snap(4000, 1060), false);
        assert!(writes_register(
            &start,
            crate::modbus::registers::HR_BATTERY_PAUSE_MODE
        ));
    }

    #[test]
    fn a_reserve_load_pause_back_from_a_restart_puts_the_reserve_back() {
        // Review (10 Dec) #2: the native restart path took the reserve-path
        // pause's Eco registers as already restored.
        let mut owners = Owners::new();
        owners.load_state = LoadLimiterState::PausedFromRestart;
        owners.saved = Some(LoadLimiterSaved { reserve: 20 });
        let writes = owners.poll(&gen3_reserve_snap(37, 500, 1000), false);
        assert!(writes_reserve(&writes, 20), "{writes:?}");
    }

    #[test]
    fn a_reserve_pause_back_from_a_restart_is_not_restored_by_soc_drift() {
        // Review (10 Dec, 3rd) #1: the pause held reserve 60 at SOC 60; the
        // SOC drifted to 64 while HEM was down, so the reserve no longer
        // "held the SOC" and counted as restored. The saved 10 was dropped.
        let mut owners = Owners::new();
        owners.load_state = LoadLimiterState::PausedFromRestart;
        owners.saved = Some(LoadLimiterSaved { reserve: 10 });
        let snap = InverterSnapshot {
            soc: 64,
            ..gen3_reserve_snap(60, 500, 1000)
        };
        let writes = owners.poll(&snap, false);
        assert!(writes_reserve(&writes, 10), "{writes:?}");
        assert_eq!(owners.saved, Some(LoadLimiterSaved { reserve: 10 }));
    }

    #[test]
    fn a_restart_with_no_baseline_leaves_the_users_own_reserve_alone() {
        // Re-audit of #1: without a saved baseline the restore would be 4,
        // written over a reserve the user set that no longer holds the SOC.
        let mut owners = Owners::new();
        owners.load_state = LoadLimiterState::PausedFromRestart;
        owners.saved = None;
        let snap = InverterSnapshot {
            timestamp: 1000,
            ..gen1_fallback_snap(20, 60, 500)
        };
        let writes = owners.poll(&snap, false);
        assert!(writes.is_empty(), "{writes:?}");
        assert_eq!(owners.load_state, LoadLimiterState::Idle);
        // A reserve still holding the SOC is HEM's pause: put back to 4.
        owners.load_state = LoadLimiterState::PausedFromRestart;
        let snap = InverterSnapshot {
            timestamp: 1030,
            ..gen1_fallback_snap(59, 60, 500)
        };
        let writes = owners.poll(&snap, false);
        assert!(writes_reserve(&writes, 4), "{writes:?}");
    }

    #[test]
    fn a_temperature_reserve_pause_back_from_a_restart_is_not_restored_by_soc_drift() {
        let config = TemperatureLimiterConfig {
            enabled: true,
            ..TemperatureLimiterConfig::default()
        };
        let mut state = TemperatureLimiterState::PausedFromRestart;
        let mut saved = Some(LoadLimiterSaved { reserve: 10 });
        let snap = InverterSnapshot {
            inverter_temperature: 20.0,
            ..gen1_fallback_snap(60, 64, 500)
        };
        let writes = check_temperature_limiter(&snap, &config, &mut state, &mut saved, false)
            .expect("restore");
        assert!(has_write(&writes, HR_BATTERY_SOC_RESERVE, 10), "{writes:?}");
        assert_eq!(saved, Some(LoadLimiterSaved { reserve: 10 }));
        // Once the restore reads back, it settles.
        let restored = InverterSnapshot {
            inverter_temperature: 20.0,
            ..gen1_fallback_snap(10, 64, 500)
        };
        assert!(
            check_temperature_limiter(&restored, &config, &mut state, &mut saved, false).is_none()
        );
        assert_eq!(state, TemperatureLimiterState::Idle);
        assert_eq!(saved, None);
    }

    #[test]
    fn a_limiter_left_holding_the_dispatch_holds_100_brings_it_down_to_the_soc() {
        // Review (10 Dec, 3rd) #2: on a Gen3 the reserve dispatch hold pauses
        // at 100. A load limiter that joined it took 100 as its own pause, so
        // when the dispatch ended the battery kept charging towards 100%.
        let held = |reserve: u8, home_power: i32, t: i64| InverterSnapshot {
            battery_mode: BatteryMode::from_registers(1, false, u16::from(reserve)),
            ..gen3_reserve_snap(reserve, home_power, t)
        };
        let mut owners = Owners::new();
        owners.dispatch_state = DispatchHoldState::Holding;
        owners.saved = Some(LoadLimiterSaved { reserve: 20 });
        owners.poll(&held(100, 4000, 1000), true);
        owners.poll(&held(100, 4000, 1030), true);
        assert!(owners.load_state.is_actively_pausing());
        // While the car's hold still holds 100, nobody fights it.
        let during = owners.poll(&held(100, 4000, 1060), true);
        assert!(!writes_reserve(&during, 37), "{during:?}");

        // The dispatch ends; the limiter now holds the SOC, not 100.
        let after = owners.poll(&held(100, 4000, 1090), false);
        assert!(writes_reserve(&after, 37), "{after:?}");
        assert!(!writes_reserve(&after, 20), "{after:?}");
        // And keeps asking until it reads back.
        let retried = owners.poll(&held(100, 4000, 1120), false);
        assert!(writes_reserve(&retried, 37), "{retried:?}");
        assert!(owners.poll(&held(37, 4000, 1150), false).is_empty());
    }

    #[test]
    fn a_temperature_pause_left_holding_the_dispatch_holds_100_brings_it_down_to_the_soc() {
        let mut owners = hot_owners();
        owners.dispatch_state = DispatchHoldState::Holding;
        owners.saved = Some(LoadLimiterSaved { reserve: 20 });
        owners.temperature_state = TemperatureLimiterState::Paused;
        let held = |reserve: u8, t: i64| InverterSnapshot {
            inverter_temperature: 65.0,
            battery_mode: BatteryMode::from_registers(1, false, u16::from(reserve)),
            ..gen3_reserve_snap(reserve, 500, t)
        };
        let during = owners.poll(&held(100, 1000), true);
        assert!(!writes_reserve(&during, 37), "{during:?}");
        owners.poll(&held(100, 1030), false);
        let after = owners.poll(&held(100, 1060), false);
        assert!(writes_reserve(&after, 37), "{after:?}");
    }

    #[test]
    fn a_refused_native_pause_backs_off_on_a_model_with_a_reserve_dispatch_hold() {
        // Review (10 Dec) #1: off the AIO the reserve dispatch hold shared
        // the retry and reset it every poll with no dispatch running, so the
        // native pause was resent every poll and never gave up.
        let mut owners = Owners::new();
        owners.poll(&gen3_load_snap(4000, 1000), false);
        assert_eq!(owners.poll(&gen3_load_snap(4000, 1001), false).len(), 1);
        assert_eq!(owners.poll(&gen3_load_snap(4000, 1030), false).len(), 1);
        for t in [1060, 1090, 1200] {
            let writes = owners.poll(&gen3_load_snap(4000, t), false);
            assert!(writes.is_empty(), "t={t}: {writes:?}");
        }
        assert!(owners.native_retry.failing());
        assert!(!owners.dispatch_retry.failing(), "not the car's hold");
    }

    #[test]
    fn a_refused_native_restore_gives_up_on_a_model_with_a_reserve_dispatch_hold() {
        let mut owners = Owners::new();
        owners.poll(&gen3_load_snap(4000, 1000), false);
        owners.poll(&gen3_load_snap(4000, 1001), false);
        owners.poll(&confirmed_native_load(gen3_load_snap(4000, 1030)), false);
        // Load drops; the restore is never taken.
        let mut t = 1060;
        while owners.native_hold.is_some() && t < 1060 + 20 * 60 {
            owners.poll(&confirmed_native_load(gen3_load_snap(500, t)), false);
            t += 30;
        }
        assert!(
            owners.native_hold.is_none(),
            "the restore gives up after 15 minutes"
        );
        // The limiter has let go by then; the alert is the native pause's,
        // never the car's.
        assert_eq!(
            owners.native_retry.take_gave_up_source().as_deref(),
            Some("native_pause")
        );
    }

    #[test]
    fn a_native_pause_and_a_reserve_dispatch_hold_keep_separate_retries() {
        // Both can hold at once on a Gen3: the load limiter on HR 318 and the
        // hold on the reserve.
        let mut owners = Owners::new();
        owners.poll(&gen3_load_snap(4000, 1000), false);
        owners.poll(&gen3_load_snap(4000, 1001), false);
        let paused = confirmed_native_load(gen3_load_snap(4000, 1030));
        owners.poll(&paused, true);
        assert_eq!(owners.dispatch_state, DispatchHoldState::Holding);
        assert!(!owners.native_retry.failing());
    }

    #[test]
    fn an_aio_reserve_dispatch_hold_from_an_older_hem_finishes_on_the_reserve() {
        // Review (10 Dec) #6: on the AIO the hold went straight to the native
        // path, so a reserve hold persisted by an older HEM was mapped to
        // Idle and reserve 100 was never put back.
        let mut owners = Owners::new();
        owners.dispatch_state = DispatchHoldState::Releasing;
        owners.saved = Some(LoadLimiterSaved { reserve: 20 });
        let snap = InverterSnapshot {
            battery_mode: BatteryMode::EcoPaused,
            battery_reserve: 100,
            battery_power_mode: 1,
            enable_discharge: false,
            ..aio_snap(0, 0, 0, 1000)
        };
        let writes = owners.poll(&snap, false);
        assert!(
            writes
                .iter()
                .any(|(_, w)| has_write(w, HR_BATTERY_SOC_RESERVE, 20)),
            "{writes:?}"
        );
        assert!(owners.native_hold.is_none(), "no native pause started");
    }

    #[test]
    fn a_limiter_back_from_a_restart_settles_once_it_releases() {
        // Review (10 Dec) #5: with no record and the battery moved off Eco
        // while HEM was down, the native `PausedFromRestart` returned Release
        // every poll and never left. With no record the pause was a reserve
        // one (a record is saved before any HR 318 write), so it finishes on
        // the reserve path and settles once Eco reads back.
        let mut owners = Owners::new();
        owners.load_state = LoadLimiterState::PausedFromRestart;
        let snap = InverterSnapshot {
            battery_mode: BatteryMode::TimedDemand,
            ..aio_load_snap(500, 1000)
        };
        let writes = owners.poll(&snap, false);
        assert!(
            !writes_register(&writes, crate::modbus::registers::HR_BATTERY_PAUSE_MODE),
            "{writes:?}"
        );
        assert!(owners.native_hold.is_none());
        let restored = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            battery_power_mode: 1,
            battery_reserve: 4,
            ..aio_load_snap(500, 1030)
        };
        owners.poll(&restored, false);
        assert_eq!(owners.load_state, LoadLimiterState::Idle);
        assert!(!owners.load_state.is_actively_pausing());
    }

    #[test]
    fn a_stuck_limiter_restore_on_the_aio_is_not_blamed_on_the_car() {
        // Review (10 Dec) #4: once the limiter was Idle, `dispatch_native`
        // made the restore the dispatch hold's: its label, its arbiter owner
        // and the "after a smart charge" give-up alert.
        let mut owners = Owners::new();
        owners.poll(&aio_load_snap(4000, 1000), false);
        owners.poll(&aio_load_snap(4000, 1001), false);
        owners.poll(&confirmed_native_load(aio_load_snap(4000, 1030)), false);
        let mut t = 1060;
        while owners.native_hold.is_some() && t < 1060 + 20 * 60 {
            let writes = owners.poll(&confirmed_native_load(aio_load_snap(500, t)), false);
            assert!(
                writes
                    .iter()
                    .all(|(label, _)| *label != DISPATCH_HOLD_LABEL),
                "t={t}: {writes:?}"
            );
            t += 30;
        }
        assert!(owners.native_hold.is_none());
        assert_ne!(
            owners.native_retry.take_gave_up_source().as_deref(),
            Some("dispatch_hold")
        );
    }

    // ---- Phase 3: temperature limiter and dashboard Pause on the record ----

    fn hot_owners() -> Owners {
        let mut owners = Owners::new();
        owners.temperature_config = TemperatureLimiterConfig {
            enabled: true,
            confirmation_readings: 1,
            ..TemperatureLimiterConfig::default()
        };
        owners.load_config.enabled = false;
        owners
    }

    fn aio_temp_snap(temperature: f32, timestamp: i64) -> InverterSnapshot {
        InverterSnapshot {
            inverter_temperature: temperature,
            soc: 50,
            battery_reserve: 20,
            ..aio_load_snap(500, timestamp)
        }
    }

    #[test]
    fn the_temperature_limiter_pauses_on_hr318_without_touching_the_reserve() {
        let mut owners = hot_owners();
        let start = owners.poll(&aio_temp_snap(65.0, 1000), false);
        assert_eq!(start.len(), 1, "{start:?}");
        assert_eq!(start[0].0, NATIVE_TEMPERATURE_LIMITER_LABEL);
        assert_eq!(values(&start[0].1), vec![(319, 0), (320, 2359), (318, 2)]);
        assert!(!writes_register(&start, HR_BATTERY_SOC_RESERVE));
        assert_eq!(owners.temperature_state, TemperatureLimiterState::Paused);
        assert_eq!(owners.saved, None);

        assert!(owners
            .poll(&confirmed_native_load(aio_temp_snap(65.0, 1030)), false)
            .is_empty());
        let restore = owners.poll(&confirmed_native_load(aio_temp_snap(50.0, 1060)), false);
        assert_eq!(values(&restore[0].1), vec![(318, 0), (319, 0), (320, 0)]);
        assert!(!writes_register(&restore, HR_BATTERY_SOC_RESERVE));
        assert_eq!(owners.temperature_state, TemperatureLimiterState::Idle);
        owners.poll(&aio_temp_snap(50.0, 1090), false);
        assert!(owners.native_hold.is_none());
    }

    #[test]
    fn the_temperature_limiter_pauses_from_any_mode_on_hr318() {
        // A safety owner: it pauses a Timed Export too, as its reserve path
        // always did, but leaves the mode alone.
        let mut owners = hot_owners();
        let snap = InverterSnapshot {
            battery_mode: BatteryMode::TimedExport,
            battery_power_mode: 0,
            enable_discharge: true,
            ..aio_temp_snap(65.0, 1000)
        };
        let start = owners.poll(&snap, false);
        assert!(
            writes_register(&start, crate::modbus::registers::HR_BATTERY_PAUSE_MODE),
            "{start:?}"
        );
        assert!(!writes_register(&start, HR_BATTERY_POWER_MODE));
    }

    #[test]
    fn the_temperature_and_load_limiters_share_the_native_pause() {
        let mut owners = hot_owners();
        owners.load_config.enabled = true;
        let hot_and_loaded = |t| InverterSnapshot {
            home_power: 4000,
            ..confirmed_native_load(aio_temp_snap(65.0, t))
        };
        owners.poll(&aio_temp_snap(65.0, 1000), false);
        owners.poll(&hot_and_loaded(1030), false);
        owners.poll(&hot_and_loaded(1060), false);
        assert_eq!(owners.load_state, LoadLimiterState::Paused);
        assert_eq!(owners.temperature_state, TemperatureLimiterState::Paused);

        // Cooled, but the load is still high: no restore.
        let cool_loaded = InverterSnapshot {
            home_power: 4000,
            ..confirmed_native_load(aio_temp_snap(50.0, 1090))
        };
        let writes = owners.poll(&cool_loaded, false);
        assert!(writes.is_empty(), "{writes:?}");
        assert_eq!(owners.temperature_state, TemperatureLimiterState::Idle);
        assert_eq!(
            owners.native_hold.as_ref().map(|hold| hold.owners),
            Some(crate::inverter::native_pause::OWNER_DISCHARGE)
        );
    }

    #[test]
    fn a_temperature_pause_back_from_a_restart_rejoins_or_releases() {
        let mut owners = hot_owners();
        owners.poll(&aio_temp_snap(65.0, 1000), false);
        let record = owners.native_hold.clone();

        let mut hot = hot_owners();
        hot.temperature_state = TemperatureLimiterState::PausedFromRestart;
        hot.native_hold = record.clone();
        assert!(hot
            .poll(&confirmed_native_load(aio_temp_snap(65.0, 5000)), false)
            .is_empty());
        assert_eq!(hot.temperature_state, TemperatureLimiterState::Paused);

        let mut cool = hot_owners();
        cool.temperature_state = TemperatureLimiterState::PausedFromRestart;
        cool.native_hold = record;
        let restore = cool.poll(&confirmed_native_load(aio_temp_snap(50.0, 5000)), false);
        assert_eq!(values(&restore[0].1), vec![(318, 0), (319, 0), (320, 0)]);
        assert_eq!(cool.temperature_state, TemperatureLimiterState::Idle);
    }

    #[test]
    fn the_temperature_fallback_holds_the_soc_not_100() {
        let mut owners = hot_owners();
        let snap = InverterSnapshot {
            inverter_temperature: 65.0,
            ..gen1_fallback_snap(20, 37, 500)
        };
        let start = owners.poll(&snap, false);
        assert!(
            start
                .iter()
                .any(|(_, w)| has_write(w, HR_BATTERY_SOC_RESERVE, 37)),
            "{start:?}"
        );
        assert_eq!(owners.saved, Some(LoadLimiterSaved { reserve: 20 }));
        // Applied: SOC creep doesn't rewrite it.
        let held = InverterSnapshot {
            inverter_temperature: 65.0,
            ..gen1_fallback_snap(37, 38, 500)
        };
        assert!(owners.poll(&held, false).is_empty());
    }

    #[test]
    fn the_dashboard_pause_holds_the_native_pause_until_resume() {
        let mut owners = Owners::new();
        owners.manual_pause = true;
        let start = owners.poll(&aio_load_snap(500, 1000), false);
        assert_eq!(start.len(), 1, "{start:?}");
        assert_eq!(start[0].0, NATIVE_MANUAL_PAUSE_LABEL);
        assert_eq!(values(&start[0].1), vec![(319, 0), (320, 2359), (318, 2)]);
        assert!(owners
            .poll(&confirmed_native_load(aio_load_snap(500, 1030)), false)
            .is_empty());
        // Resume clears the flag (and the API queues the restore); the poll
        // then finishes the restore.
        owners.manual_pause = false;
        let restore = owners.poll(&confirmed_native_load(aio_load_snap(500, 1060)), false);
        assert_eq!(values(&restore[0].1), vec![(318, 0), (319, 0), (320, 0)]);
    }

    #[test]
    fn a_pause_started_under_force_owes_back_forces_baseline() {
        // Code review (11 Dec) #4: Force Discharge cleared HR 318; a pause
        // starting meanwhile must owe back the user's window Force will put
        // back, not Force's temporary mode 0.
        let mut owners = Owners::new();
        owners.manual_pause = true;
        owners.borrowed_prior = Some((2, 1900, 1600));
        let start = owners.poll(&aio_load_snap(500, 1000), false);
        assert_eq!(values(&start[0].1), vec![(319, 0), (320, 2359), (318, 2)]);
        assert_eq!(
            owners.native_hold.as_ref().map(|h| h.prior()),
            Some((2, 1900, 1600))
        );
    }

    #[test]
    fn the_dashboard_pause_waits_for_the_external_pause_to_end() {
        // Like the limiters: never a second owner of HR 318 over the
        // external pause's own capture.
        let mut owners = Owners::new();
        owners.manual_pause = true;
        owners.external_pause = true;
        let writes = owners.poll(&aio_load_snap(500, 1000), false);
        assert!(writes.is_empty(), "{writes:?}");
        assert!(owners.native_hold.is_none());
        owners.external_pause = false;
        assert_eq!(owners.poll(&aio_load_snap(500, 1030), false).len(), 1);
    }

    #[test]
    fn the_dashboard_pause_outlasts_a_limiter_it_joined() {
        // Review (10 Dec) #3 on the native path: the limiter letting go must
        // not restore a pause the user asked for.
        let mut owners = Owners::new();
        owners.poll(&aio_load_snap(4000, 1000), false);
        owners.poll(&aio_load_snap(4000, 1001), false);
        owners.manual_pause = true;
        owners.poll(&confirmed_native_load(aio_load_snap(4000, 1030)), false);
        owners.poll(&confirmed_native_load(aio_load_snap(500, 1060)), false);
        let writes = owners.poll(&confirmed_native_load(aio_load_snap(500, 1090)), false);
        assert_eq!(owners.load_state, LoadLimiterState::Idle);
        assert!(writes.is_empty(), "{writes:?}");
        assert_eq!(
            owners.native_hold.as_ref().map(|hold| hold.owners),
            Some(crate::inverter::native_pause::OWNER_DISCHARGE)
        );
    }

    #[test]
    fn the_stamp_names_the_temperature_and_manual_owners() {
        let mut snap = aio_snap(2, 0, 2359, 1000);
        let hold = crate::inverter::native_pause::NativePauseHold {
            owners: crate::inverter::native_pause::OWNER_DISCHARGE,
            dispatch_hold: false,
            discharge_held: false,
            ..crate::inverter::native_pause::NativePauseHold::from_legacy_dispatch(
                &crate::inverter::native_pause::DispatchHoldNative {
                    inverter_serial: "AIO-1".into(),
                    device_type_code: "8001".into(),
                    prior_mode: 0,
                    prior_slot_start: 0,
                    prior_slot_end: 0,
                },
            )
        };
        stamp_native_pause_fields(&mut snap, Some(&hold), false, true, false, true);
        assert_eq!(
            snap.native_pause_owners,
            vec![
                "temperature_limiter".to_string(),
                "manual_pause".to_string()
            ]
        );
        assert_eq!(
            snap.discharge_pause_source.as_deref(),
            Some("temperature_limiter")
        );
        assert!(snap.discharge_paused_at(12 * 60));
    }

    fn gen1_fallback_snap(reserve: u8, soc: u8, home_power: i32) -> InverterSnapshot {
        InverterSnapshot {
            home_power,
            soc,
            battery_reserve: reserve,
            battery_power_mode: 1,
            enable_discharge: false,
            battery_mode: BatteryMode::from_registers(1, false, u16::from(reserve)),
            device_type: DeviceType::Gen1Hybrid,
            firmware_version: "100".into(),
            inverter_serial: "G1-1".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_reserve_release_that_does_not_land_is_retried_with_its_baseline() {
        // Code review (11 Dec, 2nd) #2: the release went Idle and dropped the
        // saved reserve before any read-back, so a lost write left the
        // reserve at the SOC with nothing to put it back.
        let mut owners = Owners::new();
        owners.load_config.trigger_delay_minutes = 1;
        let mut t = 1000;
        let mut poll = |owners: &mut Owners, snap: InverterSnapshot| {
            t += 60;
            owners.poll(
                &InverterSnapshot {
                    timestamp: t,
                    ..snap
                },
                false,
            )
        };
        poll(&mut owners, gen1_fallback_snap(20, 60, 4000));
        poll(&mut owners, gen1_fallback_snap(20, 60, 4000));
        assert_eq!(owners.saved, Some(LoadLimiterSaved { reserve: 20 }));
        // Paused at reserve 60 (the SOC); the load drops and the release goes.
        let mut release = Vec::new();
        for _ in 0..4 {
            release = poll(&mut owners, gen1_fallback_snap(60, 60, 500));
            if !release.is_empty() {
                break;
            }
        }
        assert!(
            release
                .iter()
                .any(|(_, w)| has_write(w, HR_BATTERY_SOC_RESERVE, 20)),
            "{release:?}"
        );
        // The write was lost: the reserve still reads 60.
        assert_eq!(
            owners.saved,
            Some(LoadLimiterSaved { reserve: 20 }),
            "kept until it lands"
        );
        assert!(owners.load_state.is_actively_pausing());
        let retry = poll(&mut owners, gen1_fallback_snap(60, 60, 500));
        assert!(
            retry
                .iter()
                .any(|(_, w)| has_write(w, HR_BATTERY_SOC_RESERVE, 20)),
            "{retry:?}"
        );
        // It lands: done.
        assert!(poll(&mut owners, gen1_fallback_snap(20, 60, 500)).is_empty());
        assert_eq!(owners.load_state, LoadLimiterState::Idle);
        assert_eq!(owners.saved, None);
    }

    #[test]
    fn a_reserve_release_yields_to_a_mode_chosen_before_it_is_confirmed() {
        // Code review (11 Dec, 3rd) #5: the retry wrote Eco over a Timed
        // Demand the user chose before the release's read-back.
        for disabled in [false, true] {
            let mut owners = Owners::new();
            owners.load_config.trigger_delay_minutes = 1;
            let mut t = 1000;
            let mut poll = |owners: &mut Owners, snap: InverterSnapshot| {
                t += 60;
                owners.poll(
                    &InverterSnapshot {
                        timestamp: t,
                        ..snap
                    },
                    false,
                )
            };
            poll(&mut owners, gen1_fallback_snap(20, 60, 4000));
            poll(&mut owners, gen1_fallback_snap(20, 60, 4000));
            if disabled {
                owners.load_config.enabled = false;
                assert!(!poll(&mut owners, gen1_fallback_snap(60, 60, 4000)).is_empty());
            } else {
                let mut release = Vec::new();
                for _ in 0..4 {
                    release = poll(&mut owners, gen1_fallback_snap(60, 60, 500));
                    if !release.is_empty() {
                        break;
                    }
                }
                assert!(!release.is_empty());
            }
            assert_eq!(owners.load_state, LoadLimiterState::PausedFromRestart);

            // The user picks Timed Demand (and a reserve of their own).
            let timed = InverterSnapshot {
                enable_discharge: true,
                battery_mode: BatteryMode::from_registers(1, true, 30),
                ..gen1_fallback_snap(30, 60, 500)
            };
            let writes = poll(&mut owners, timed);
            assert!(writes.is_empty(), "disabled={disabled}: {writes:?}");
            assert_eq!(
                owners.load_state,
                LoadLimiterState::Idle,
                "disabled={disabled}"
            );
            assert_eq!(owners.saved, None, "disabled={disabled}");
        }
    }

    #[test]
    fn the_fallback_pause_is_reasserted_when_the_reserve_is_put_back() {
        // Code review #5: the fallback's registers decode as plain Eco, so
        // "mode 1 and discharge off" was true whatever the reserve said.
        let mut owners = Owners::new();
        owners.poll(&gen1_fallback_snap(20, 37, 4000), false);
        let start = owners.poll(&gen1_fallback_snap(20, 37, 4000), false);
        assert!(
            start
                .iter()
                .any(|(_, w)| has_write(w, HR_BATTERY_SOC_RESERVE, 37)),
            "{start:?}"
        );
        assert_eq!(owners.saved, Some(LoadLimiterSaved { reserve: 20 }));
        assert!(owners
            .poll(&gen1_fallback_snap(37, 37, 4000), false)
            .is_empty());
        assert!(
            owners
                .poll(&gen1_fallback_snap(37, 38, 4000), false)
                .is_empty(),
            "a point of SOC drift is not a lapse"
        );

        let lapsed = owners.poll(&gen1_fallback_snap(4, 37, 4000), false);
        assert!(
            lapsed
                .iter()
                .any(|(_, w)| has_write(w, HR_BATTERY_SOC_RESERVE, 37)),
            "{lapsed:?}"
        );
    }

    #[test]
    fn a_native_load_pause_survives_a_misread_firmware_version() {
        // Code review #9, through the poll: an empty firmware string must not
        // drop the record or switch the limiter onto the reserve path.
        let snap = |home_power, timestamp| InverterSnapshot {
            home_power,
            device_type: DeviceType::ACCoupled,
            device_type_code: "3001".into(),
            firmware_version: "212".into(),
            inverter_serial: "AC-1".into(),
            battery_mode: BatteryMode::Eco,
            battery_reserve: 4,
            battery_pause_mode_raw: Some(0),
            battery_pause_registers_observed_at: Some(timestamp),
            timestamp,
            ..Default::default()
        };
        let mut owners = Owners::new();
        owners.poll(&snap(4000, 1000), false);
        assert_eq!(owners.poll(&snap(4000, 1001), false).len(), 1);
        let mut misread = snap(4000, 1030);
        misread.firmware_version = String::new();
        misread.battery_pause_mode_raw = Some(2);
        let writes = owners.poll(&misread, false);
        assert!(
            !writes_register(&writes, HR_BATTERY_SOC_RESERVE),
            "no reserve pause over a native one: {writes:?}"
        );
        assert!(
            writes.is_empty(),
            "the confirmed pause is neither restored nor rewritten: {writes:?}"
        );
        assert_eq!(
            owners.native_hold.as_ref().map(|hold| hold.owners),
            Some(crate::inverter::native_pause::OWNER_DISCHARGE)
        );
        assert_eq!(owners.load_state, LoadLimiterState::Paused);
    }

    #[test]
    fn a_reserve_path_owner_is_stamped_as_the_pause_source() {
        // Code review #7: the fallback's registers decode as Eco, so without
        // the owner the snapshot showed no pause and the runtime counted the
        // battery as free to discharge.
        let mut snap = gen1_fallback_snap(37, 37, 4000);
        stamp_native_pause_fields(&mut snap, None, true, false, false, false);
        assert_eq!(snap.discharge_pause_source.as_deref(), Some("load_limiter"));
        assert!(snap.discharge_paused_at(12 * 60));

        let mut snap = gen1_fallback_snap(37, 37, 4000);
        stamp_native_pause_fields(&mut snap, None, false, true, false, false);
        assert_eq!(
            snap.discharge_pause_source.as_deref(),
            Some("temperature_limiter")
        );

        let mut snap = gen1_fallback_snap(4, 37, 4000);
        stamp_native_pause_fields(&mut snap, None, false, false, false, false);
        assert_eq!(snap.discharge_pause_source, None);
        assert!(!snap.discharge_paused_at(12 * 60));
    }

    #[test]
    fn a_native_limiter_waiting_for_its_capture_is_not_stamped_as_pausing() {
        // Review (10 Dec, 3rd round) #6: with HR 318 reads stale the native
        // limiter is Paused with no record, and the battery still discharges.
        // Only registers that hold the battery name a reserve-path owner.
        let mut snap = InverterSnapshot {
            battery_power_mode: 1,
            enable_discharge: true,
            ..gen3_load_snap(4000, 1000)
        };
        stamp_native_pause_fields(&mut snap, None, true, false, false, false);
        assert_eq!(snap.discharge_pause_source, None);
        assert!(!snap.discharge_paused_at(12 * 60));
        // Eco with discharge off but the user's own low reserve is no pause.
        let mut snap = gen1_fallback_snap(4, 37, 4000);
        stamp_native_pause_fields(&mut snap, None, false, true, false, false);
        assert_eq!(snap.discharge_pause_source, None);
        // The old reserve pause at 100 is.
        let mut snap = InverterSnapshot {
            battery_mode: BatteryMode::EcoPaused,
            ..gen1_fallback_snap(100, 37, 4000)
        };
        stamp_native_pause_fields(&mut snap, None, false, false, true, false);
        assert_eq!(
            snap.discharge_pause_source.as_deref(),
            Some("dispatch_hold")
        );
    }

    #[test]
    fn the_stamp_marks_windowless_models_with_unknown_firmware_mode_only() {
        // Review (10 Dec, 3rd round) #4: the backend blocks all day on these
        // with an unknown firmware, but the stamp said "not mode-only", so
        // the page checked the window and disagreed.
        for device_type in [
            DeviceType::ACCoupled,
            DeviceType::ACCoupledMk2,
            DeviceType::Gen1Hybrid,
        ] {
            let mut snap = InverterSnapshot {
                device_type,
                firmware_version: String::new(),
                battery_pause_mode: 2,
                battery_pause_slot: ScheduleSlot {
                    enabled: true,
                    start_hour: 1,
                    start_minute: 0,
                    end_hour: 2,
                    end_minute: 0,
                    target_soc: 4,
                },
                ..Default::default()
            };
            stamp_native_pause_fields(&mut snap, None, false, false, false, false);
            assert!(snap.battery_pause_mode_only, "{device_type:?}");
            assert!(hr318_blocks_discharge(&snap, 12 * 60), "{device_type:?}");
        }
        // A model with a window keeps it when the firmware is unknown.
        let mut snap = InverterSnapshot {
            device_type: DeviceType::Gen3Hybrid,
            firmware_version: String::new(),
            ..Default::default()
        };
        stamp_native_pause_fields(&mut snap, None, false, false, false, false);
        assert!(!snap.battery_pause_mode_only);
    }

    #[test]
    fn a_dashboard_pause_waiting_to_start_is_stamped_as_requested() {
        // Review (10 Dec, 3rd round) #3: the saved Pause is waiting (behind the
        // external pause, say) with no record; the page must still see it.
        let mut snap = aio_load_snap(500, 1000);
        stamp_native_pause_fields(&mut snap, None, false, false, false, true);
        assert!(snap.manual_pause_requested);
        assert!(snap.native_pause_owners.is_empty());
        stamp_native_pause_fields(&mut snap, None, false, false, false, false);
        assert!(!snap.manual_pause_requested);
    }

    #[test]
    fn an_all_day_pause_hem_does_not_hold_stays_the_users_timed_discharge() {
        // Review comment on #529: another controller (Predbat, say) arming
        // the same all-day window HEM uses was labelled HEM's own pause, so
        // the schedule card and battery-mode rows dropped it.
        let mut snap = aio_snap(2, 0, 2359, 1000);
        stamp_native_pause_fields(&mut snap, None, false, false, false, false);
        assert_eq!(
            snap.discharge_pause_source.as_deref(),
            Some("timed_discharge")
        );

        // HEM's own pause while it is being put back (no owners left, the
        // registers not yet read back restored) is still HEM's.
        let restoring = crate::inverter::native_pause::NativePauseHold {
            owners: 0,
            applied_mode: 2,
            applied_start: 0,
            applied_end: 2359,
            ..crate::inverter::native_pause::NativePauseHold::from_legacy_dispatch(
                &crate::inverter::native_pause::DispatchHoldNative {
                    inverter_serial: "AIO-1".into(),
                    device_type_code: "8001".into(),
                    prior_mode: 0,
                    prior_slot_start: 0,
                    prior_slot_end: 0,
                },
            )
        };
        let mut snap = aio_snap(2, 0, 2359, 1000);
        stamp_native_pause_fields(&mut snap, Some(&restoring), false, false, false, false);
        assert_eq!(snap.discharge_pause_source.as_deref(), Some("native_pause"));
    }

    #[test]
    fn a_mode_only_pause_hem_does_not_hold_stays_the_users() {
        // Review (10 Dec) #10: on a model with no window any armed mode was
        // labelled HEM's, hiding a pause set from the GivEnergy app.
        let ac3 = || InverterSnapshot {
            device_type: DeviceType::ACCoupled,
            firmware_version: "212".into(),
            inverter_serial: "AC3-1".into(),
            battery_mode: BatteryMode::Eco,
            battery_pause_mode_raw: Some(2),
            ..Default::default()
        };
        let mut snap = ac3();
        stamp_native_pause_fields(&mut snap, None, false, false, false, false);
        assert_eq!(
            snap.discharge_pause_source.as_deref(),
            Some("timed_discharge")
        );

        // HEM's own record being put back is still HEM's.
        let restoring = crate::inverter::native_pause::NativePauseHold {
            owners: 0,
            applied_mode: 2,
            mode_only: true,
            ..crate::inverter::native_pause::NativePauseHold::from_legacy_dispatch(
                &crate::inverter::native_pause::DispatchHoldNative {
                    inverter_serial: "AC3-1".into(),
                    device_type_code: "3001".into(),
                    prior_mode: 0,
                    prior_slot_start: 0,
                    prior_slot_end: 0,
                },
            )
        };
        let mut snap = ac3();
        stamp_native_pause_fields(&mut snap, Some(&restoring), false, false, false, false);
        assert_eq!(snap.discharge_pause_source.as_deref(), Some("native_pause"));
    }

    #[test]
    fn the_caps_record_never_makes_a_mode_only_timed_discharge_hems() {
        // Code review (11 Dec) #2: on a model with no window, the cap's
        // charge-only record waiting behind the user's Timed Discharge made
        // it read as HEM's pause, and the page locked the user out of it.
        let mut snap = InverterSnapshot {
            device_type: DeviceType::ACCoupled,
            firmware_version: "212".into(),
            inverter_serial: "AC3-1".into(),
            battery_mode: BatteryMode::Eco,
            battery_pause_mode_raw: Some(2),
            ..Default::default()
        };
        let cap = crate::inverter::native_pause::NativePauseHold {
            owners: crate::inverter::native_pause::OWNER_CHARGE,
            applied_mode: 1,
            mode_only: true,
            discharge_held: false,
            ..crate::inverter::native_pause::NativePauseHold::from_legacy_dispatch(
                &crate::inverter::native_pause::DispatchHoldNative {
                    inverter_serial: "AC3-1".into(),
                    device_type_code: "3001".into(),
                    prior_mode: 0,
                    prior_slot_start: 0,
                    prior_slot_end: 0,
                },
            )
        };
        stamp_native_pause_fields(&mut snap, Some(&cap), false, false, false, false);
        assert_eq!(
            snap.discharge_pause_source.as_deref(),
            Some("timed_discharge")
        );
        // The cap's restore, likewise.
        let restoring = crate::inverter::native_pause::NativePauseHold { owners: 0, ..cap };
        stamp_native_pause_fields(&mut snap, Some(&restoring), false, false, false, false);
        assert_eq!(
            snap.discharge_pause_source.as_deref(),
            Some("timed_discharge")
        );
    }

    #[test]
    fn a_charge_only_owner_is_not_a_discharge_pause() {
        let mut snap = aio_snap(1, 0, 2359, 1000);
        let hold = crate::inverter::native_pause::NativePauseHold {
            owners: crate::inverter::native_pause::OWNER_CHARGE,
            applied_mode: 1,
            ..crate::inverter::native_pause::NativePauseHold::from_legacy_dispatch(
                &crate::inverter::native_pause::DispatchHoldNative {
                    inverter_serial: "AIO-1".into(),
                    device_type_code: "8001".into(),
                    prior_mode: 0,
                    prior_slot_start: 0,
                    prior_slot_end: 0,
                },
            )
        };
        stamp_native_pause_fields(&mut snap, Some(&hold), false, false, false, false);
        assert_eq!(snap.native_pause_owners, vec!["charge_cap".to_string()]);
        assert_eq!(snap.discharge_pause_source.as_deref(), Some("charge_pause"));
        assert!(!snap.discharge_paused_at(12 * 60));

        // The user's Timed Discharge (16:00-19:00, so a 19:00-16:00 pause
        // window) replaced the cap's pause, which waits on the record: the
        // registers are the user's, not HEM's.
        let mut snap = aio_snap(2, 1900, 1600, 1000);
        stamp_native_pause_fields(&mut snap, Some(&hold), false, false, false, false);
        assert_eq!(
            snap.discharge_pause_source.as_deref(),
            Some("timed_discharge")
        );
    }

    #[test]
    fn the_pause_owners_back_off_a_dispatch_pause_that_never_reads_back() {
        let mut owners = Owners::new();
        let eco = |timestamp| InverterSnapshot {
            timestamp,
            ..reserve_load_snap(BatteryMode::Eco, 4, 500)
        };
        assert_eq!(owners.poll(&eco(970), true).len(), 1);
        assert_eq!(owners.poll(&eco(1030), true).len(), 1);
        assert!(owners.poll(&eco(1060), true).is_empty());
        assert!(owners.dispatch_retry.failing());
        assert_eq!(owners.poll(&eco(1330), true).len(), 1);
    }

    #[test]
    fn a_dispatch_starting_as_the_load_limiter_releases_keeps_the_original_reserve() {
        let mut owners = Owners::new();
        owners.load_state = LoadLimiterState::LowLoadPending { consecutive: 0 };
        owners.saved = Some(LoadLimiterSaved { reserve: 23 });

        // The house load has fallen, so the load limiter lets go just as the
        // car's dispatch starts. The battery is already paused and stays so:
        // the starting hold re-writes the pause (a no-op here) and never a
        // restore.
        let writes = owners.poll(&reserve_load_snap(BatteryMode::EcoPaused, 100, 500), true);
        assert_eq!(last_value(&writes, HR_BATTERY_SOC_RESERVE), Some(100));
        assert_eq!(writes.len(), 1, "{writes:?}");
        assert_eq!(writes[0].0, "Dispatch hold");
        assert_eq!(owners.load_state, LoadLimiterState::Idle);
        assert_eq!(owners.dispatch_state, DispatchHoldState::Holding);
        assert_eq!(owners.saved, Some(LoadLimiterSaved { reserve: 23 }));

        // The dispatch ends: the original reserve comes back.
        let writes = owners.poll(&reserve_load_snap(BatteryMode::EcoPaused, 100, 500), false);
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, "Dispatch hold");
        assert!(has_write(&writes[0].1, HR_BATTERY_SOC_RESERVE, 23));
    }

    #[test]
    fn the_load_limiter_releasing_mid_dispatch_leaves_the_battery_held() {
        let mut owners = Owners::new();
        owners.load_state = LoadLimiterState::LowLoadPending { consecutive: 0 };
        owners.dispatch_state = DispatchHoldState::Holding;
        owners.saved = Some(LoadLimiterSaved { reserve: 23 });

        let writes = owners.poll(&load_snap(BatteryMode::EcoPaused, 100, 500), true);
        assert!(writes.is_empty(), "{writes:?}");
        assert_eq!(owners.load_state, LoadLimiterState::Idle);
        assert_eq!(owners.saved, Some(LoadLimiterSaved { reserve: 23 }));
    }

    #[test]
    fn a_dispatch_ending_while_the_load_limiter_pauses_leaves_the_battery_paused() {
        let mut owners = Owners::new();
        owners.load_state = LoadLimiterState::Paused;
        owners.dispatch_state = DispatchHoldState::Holding;
        owners.saved = Some(LoadLimiterSaved { reserve: 23 });

        // The limiter keeps the battery paused, but at its SOC: the hold's
        // 100 would keep charging it (review 10 Dec, 3rd round, #2).
        let mut snap = load_snap(BatteryMode::EcoPaused, 100, 7000);
        snap.soc = 42;
        let writes = owners.poll(&snap, false);
        assert_eq!(owners.dispatch_state, DispatchHoldState::Idle);
        assert_eq!(owners.load_state, LoadLimiterState::Paused);
        assert_eq!(
            last_value(&writes, HR_BATTERY_SOC_RESERVE),
            Some(42),
            "{writes:?}"
        );
        assert_eq!(last_value(&writes, HR_ENABLE_DISCHARGE), Some(0));
        assert_eq!(owners.saved, Some(LoadLimiterSaved { reserve: 23 }));
    }

    #[test]
    fn both_owners_letting_go_in_one_poll_restore_eco_once() {
        let mut owners = Owners::new();
        owners.load_state = LoadLimiterState::LowLoadPending { consecutive: 0 };
        owners.dispatch_state = DispatchHoldState::Holding;
        owners.saved = Some(LoadLimiterSaved { reserve: 23 });

        let writes = owners.poll(&load_snap(BatteryMode::EcoPaused, 100, 500), false);
        assert_eq!(writes.len(), 1, "{writes:?}");
        assert!(has_write(&writes[0].1, HR_BATTERY_SOC_RESERVE, 23));
        assert!(!owners.dispatch_state.is_actively_pausing());
        // The limiter waits for the restore to read back, then lets go
        // without writing again.
        assert_eq!(owners.load_state, LoadLimiterState::PausedFromRestart);
        let writes = owners.poll(&load_snap(BatteryMode::Eco, 23, 500), false);
        assert!(writes.is_empty(), "{writes:?}");
        assert_eq!(owners.load_state, LoadLimiterState::Idle);
        assert_eq!(owners.saved, None);
    }

    #[test]
    fn the_ac_three_phase_load_limiter_pauses_on_the_reserve() {
        // Review finding 5: HR 318 there is for Timed Discharge only.
        let ac3 = |home_power, timestamp| {
            let mut snap = aio_load_snap(home_power, timestamp);
            snap.device_type = DeviceType::ACThreePhase;
            snap.firmware_version = "612".into();
            snap
        };
        let mut owners = Owners::new();
        assert!(owners.poll(&ac3(4000, 1000), false).is_empty());
        let start = owners.poll(&ac3(4000, 1001), false);
        assert_eq!(start.len(), 1, "{start:?}");
        assert_ne!(start[0].0, NATIVE_LOAD_LIMITER_LABEL);
        assert!(
            !start[0]
                .1
                .iter()
                .any(|w| w.address == HR_BATTERY_PAUSE_MODE),
            "{start:?}"
        );
        assert!(owners.native_hold.is_none());
        assert!(owners.saved.is_some(), "the reserve baseline is saved");
    }

    #[test]
    fn the_dispatch_hold_works_with_the_other_limiters_off() {
        let mut owners = Owners::new();
        owners.load_config.enabled = false;
        let writes = owners.poll(&reserve_load_snap(BatteryMode::Eco, 23, 7000), true);
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, "Dispatch hold");
        assert!(has_write(&writes[0].1, HR_BATTERY_SOC_RESERVE, 100));
    }

    // ---- Review of v0.94.0: what the hold may start from (finding 2) ----

    #[test]
    fn dispatch_hold_only_starts_from_plain_eco() {
        // A user's own choice is never taken over: restoring "Eco" at the
        // end would undo a manual Pause (reserve 100, nothing saved) or
        // disarm Timed Demand / Timed Export.
        for mode in [
            BatteryMode::EcoPaused,
            BatteryMode::TimedDemand,
            BatteryMode::TimedExport,
            BatteryMode::ExportPaused,
            BatteryMode::Unknown,
        ] {
            let mut state = DispatchHoldState::Idle;
            let mut saved = None;
            let writes = check_dispatch_hold(
                &dispatch_snap(mode, 100),
                true,
                &mut state,
                &mut saved,
                false,
                false,
            );
            assert!(writes.is_none(), "{mode:?} must not start a hold");
            assert_eq!(state, DispatchHoldState::Idle, "{mode:?}");
            assert_eq!(saved, None, "{mode:?}");
        }
    }

    #[test]
    fn a_manual_pause_survives_a_dispatch_untouched() {
        // The user paused the battery (reserve 100). A dispatch starts and
        // ends: HEM writes nothing, so the pause is still the user's.
        let mut owners = Owners::new();
        owners.load_config.enabled = false;
        let paused = load_snap(BatteryMode::EcoPaused, 100, 500);
        assert!(owners.poll(&paused, true).is_empty());
        assert!(owners.poll(&paused, true).is_empty());
        assert!(owners.poll(&paused, false).is_empty());
        assert_eq!(owners.dispatch_state, DispatchHoldState::Idle);
        assert!(!owners.dispatch_state.is_actively_pausing());
    }

    #[test]
    fn timed_export_is_not_disarmed_by_a_dispatch() {
        let mut owners = Owners::new();
        owners.load_config.enabled = false;
        let armed = load_snap(BatteryMode::TimedExport, 4, 500);
        assert!(owners.poll(&armed, true).is_empty());
        assert!(owners.poll(&armed, false).is_empty());
        assert_eq!(owners.dispatch_state, DispatchHoldState::Idle);
    }

    #[test]
    fn dispatch_hold_joins_a_limiter_pause_whatever_the_mode_reads() {
        // Another HEM limiter owns the pause, so Eco Paused is expected.
        let mut state = DispatchHoldState::Idle;
        let mut saved = Some(LoadLimiterSaved { reserve: 23 });
        let _ = check_dispatch_hold(
            &dispatch_snap(BatteryMode::EcoPaused, 100),
            true,
            &mut state,
            &mut saved,
            true,
            false,
        );
        assert_eq!(state, DispatchHoldState::Holding);
        assert_eq!(saved, Some(LoadLimiterSaved { reserve: 23 }));
    }

    // ---- Review of v0.94.0: one owner letting go as another starts (finding 3) ----

    /// The last register write to `address` across a poll's writes, in order.
    fn last_value(writes: &[(&'static str, Vec<RegisterWrite>)], address: u16) -> Option<u16> {
        writes
            .iter()
            .flat_map(|(_, w)| w.iter())
            .filter(|w| w.address == address)
            .map(|w| w.value)
            .next_back()
    }

    #[test]
    fn a_dispatch_starting_as_the_temperature_limiter_restores_ends_paused() {
        let mut owners = Owners::new();
        owners.load_config.enabled = false;
        owners.temperature_config = TemperatureLimiterConfig {
            enabled: true,
            confirmation_readings: 1,
            ..Default::default()
        };
        owners.temperature_state = TemperatureLimiterState::Paused;
        owners.saved = Some(LoadLimiterSaved { reserve: 23 });

        // The inverter has cooled, so the temperature limiter writes its
        // restore, in the same poll that the car's dispatch starts.
        let mut snap = reserve_load_snap(BatteryMode::EcoPaused, 100, 500);
        snap.inverter_temperature = 40.0;
        let writes = owners.poll(&snap, true);

        assert_eq!(owners.dispatch_state, DispatchHoldState::Holding);
        assert_eq!(
            last_value(&writes, HR_BATTERY_SOC_RESERVE),
            Some(100),
            "the battery must end the poll paused, not restored: {writes:?}"
        );
        assert_eq!(last_value(&writes, HR_ENABLE_DISCHARGE), Some(0));
        assert_eq!(owners.saved, Some(LoadLimiterSaved { reserve: 23 }));
    }

    #[test]
    fn the_load_limiter_pausing_as_a_dispatch_releases_ends_paused() {
        let mut owners = Owners::new();
        owners.dispatch_state = DispatchHoldState::Holding;
        owners.load_state = LoadLimiterState::HighLoadPending { consecutive: 0 };
        owners.saved = Some(LoadLimiterSaved { reserve: 23 });

        // The dispatch has just ended and the hold writes its restore, as the
        // house load crosses the limiter's threshold. The fallback holds the
        // current SOC, not 100.
        let mut snap = load_snap(BatteryMode::EcoPaused, 100, 7000);
        snap.soc = 42;
        let writes = owners.poll(&snap, false);

        assert_eq!(owners.load_state, LoadLimiterState::Paused);
        assert_eq!(
            last_value(&writes, HR_BATTERY_SOC_RESERVE),
            Some(42),
            "the battery must end the poll paused at its current SOC: {writes:?}"
        );
        assert_eq!(owners.saved, Some(LoadLimiterSaved { reserve: 23 }));
    }

    #[test]
    fn the_baseline_survives_the_overlap_and_comes_back_at_the_end() {
        // Dispatch ends while the load limiter takes over; later the load
        // falls and the limiter restores the reserve the user had.
        let mut owners = Owners::new();
        owners.dispatch_state = DispatchHoldState::Holding;
        owners.load_state = LoadLimiterState::HighLoadPending { consecutive: 0 };
        owners.saved = Some(LoadLimiterSaved { reserve: 23 });
        let mut snap = load_snap(BatteryMode::EcoPaused, 100, 7000);
        snap.soc = 42;
        let _ = owners.poll(&snap, false);
        // Next poll: the limiter's pause at the SOC was applied.
        let held = InverterSnapshot {
            battery_mode: BatteryMode::Eco,
            battery_reserve: 42,
            battery_power_mode: 1,
            enable_discharge: false,
            ..snap
        };
        let writes = owners.poll(&held, false);
        assert!(writes.is_empty(), "{writes:?}");
        assert_eq!(owners.dispatch_state, DispatchHoldState::Idle);
        assert_eq!(owners.saved, Some(LoadLimiterSaved { reserve: 23 }));
    }

    #[test]
    fn spread_charge_follows_charge_slot_1_not_an_unrelated_slot() {
        let slot = |start_hour, end_hour| ScheduleSlot {
            enabled: true,
            start_hour,
            start_minute: 0,
            end_hour,
            end_minute: 0,
            ..Default::default()
        };
        // Slot 1 is the planned 23:30-ish window (here 02:00-05:00); slot 2 is
        // the user's own midday slot, running now.
        let mut snap = InverterSnapshot {
            enable_charge: true,
            ..Default::default()
        };
        snap.charge_slots[0] = slot(2, 5);
        snap.charge_slots[1] = slot(12, 14);
        let noon = 12 * 60 + 30;
        assert!(charge_slot_running(&snap, noon), "some slot is running");
        assert!(!charge_slot_1_running(&snap, noon), "but not slot 1");
        assert!(charge_slot_1_running(&snap, 3 * 60));
        let off = InverterSnapshot {
            enable_charge: false,
            ..snap
        };
        assert!(
            !charge_slot_1_running(&off, 3 * 60),
            "charging is switched off"
        );
    }
}
