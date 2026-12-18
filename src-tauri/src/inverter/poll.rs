//! Periodic inverter polling loop.
//!
//! Drives the timed read cycle that queries all relevant input
//! registers and publishes updated state to subscribers via
//! the WebSocket broadcast channel.
//!
//! ## Architecture
//!
//! The [`AppState`] struct is the central shared object. It holds:
//! - The latest [`InverterSnapshot`] behind an `Arc<Mutex<...>>`
//! - The current [`ConnectionState`]
//! - A [`broadcast::Sender`] that pushes snapshot and connection-state
//!   updates to all active WebSocket clients
//! - Mutable [`PollSettings`] (host, port, serial, interval)
//!
//! [`run_poll_loop`] is the main async entry point, intended to be
//! spawned as a long-lived Tokio task. It handles auto-reconnection
//! with exponential back-off.
//!
//! ## Lock-ordering safety (`parking_lot::Mutex` vs `tokio::sync::Mutex`)
//!
//! Most `AppState` fields use `tokio::sync::Mutex` (which is [fair][tokio-fair],
//! yielding during contention). One field — [`connected_clients`](AppState::connected_clients) —
//! uses `parking_lot::Mutex` because its access pattern is purely synchronous
//! (lock, read/write, unlock, never held across an `.await`).
//!
//! **Invariant (must never be violated):** `parking_lot::Mutex` MAY be locked
//! *inside* a `tokio::sync::Mutex` guard, but `parking_lot::Mutex` MUST NOT be
//! held **across** an `.await` point. Because `parking_lot::Mutex` does not
//! participate in the Tokio runtime's cooperative scheduling, holding it across
//! an `.await` would block the executor thread until the guard is dropped.
//!
//! Conversely, a `tokio::sync::Mutex` guard IS safe to hold while acquiring a
//! `parking_lot::Mutex` — the `parking_lot` lock is acquired for an instant
//! (no `.await` inside the critical section) and then dropped before the
//! next `.await`.
//!
//! ### Practical rule
//!
//! All code that accesses `connected_clients` must:
//! 1. Lock the `parking_lot::Mutex`.
//! 2. Do the synchronous work (read/write the clients map).
//! 3. Drop the guard BEFORE any `.await` on the same task.
//!
//! If you find yourself tempted to hold the guard while calling an async
//! function, refactor the code so the async call happens *after* the guard
//! is dropped, or switch that field to `tokio::sync::Mutex`.
//!
//! [tokio-fair]: https://docs.rs/tokio/latest/tokio/sync/struct.Mutex.html#fairness

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Timelike;

use crate::server::logs::LogRing;
use crate::server::ws::ConnectedClients;
use tokio::sync::{broadcast, oneshot, Mutex, Notify};

use crate::history::HistoryDb;
use crate::inverter::decoder::decode_snapshot_for_settled_model;
use crate::inverter::encoder::{RegisterWrite, WriteOutcome};
use crate::inverter::model::{
    BatteryMode, DeviceType, InverterSnapshot, ScheduleSlot, SolarArraySource, SolarArraySummary,
};
use crate::inverter::reconnect::ReconnectController;
use crate::inverter::sanitizer::{
    carry_forward_battery_modules_with, carry_forward_optional_block_values,
    carry_forward_three_phase_fault_block_values, carry_forward_three_phase_high_config_values,
    derive_battery_fields_from_bms, is_block_suspicious, sanitize_snapshot, validate_battery_bms,
    ConsecutiveSuspectCounts, DeltaCorrectionCounts, GraceCumulativeSamples, RateReleaseCounts,
};
use crate::inverter::solar_position::calculate_solar_position;
use crate::inverter::state_machines::{
    build_timed_export_disable_writes, check_adaptive_charge, check_discharge_floor,
    evaluate_pause_limiters, should_repair_timed_export, write_registers_to_inverter,
    AgileSlotAction, DischargeControlArbiter, DischargeControlOwner, PauseLimiters,
    DISPATCH_HOLD_LABEL,
};
pub use crate::inverter::state_machines::{
    AdaptiveChargeState, AutoWinterConfig, AutoWinterSaved, AutoWinterState, DischargeFloorConfig,
    DischargeFloorState, DispatchHoldNative, DispatchHoldRetry, DispatchHoldState,
    LoadLimiterConfig, LoadLimiterSaved, LoadLimiterState, NativePauseHold, PriceSlot,
    TemperatureLimiterConfig, TemperatureLimiterState,
};
use crate::modbus::client::GatewayPollScope;
use crate::modbus::client::ModbusClient;

// ---------------------------------------------------------------------------
// Connection state
// ---------------------------------------------------------------------------

/// Connection state for UI display.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    /// Successfully connected to the inverter and actively polling.
    Connected,
    /// Connection was lost; automatic reconnection is in progress.
    Reconnecting,
    /// No connection (initial state or explicit disconnect).
    Disconnected,
}

// ---------------------------------------------------------------------------
// Broadcast message
// ---------------------------------------------------------------------------

/// Message broadcast to WebSocket clients.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type")]
#[serde(rename_all = "snake_case")]
pub enum PollMessage {
    /// A fresh snapshot has been decoded from the inverter registers.
    Snapshot(Box<InverterSnapshot>),
    /// The connection state has changed.
    Connection {
        /// New connection state.
        state: ConnectionState,
        /// Host we are connected to (or trying to reach).
        host: String,
        /// Epoch millis when the current connection was established (None if not connected).
        #[serde(skip_serializing_if = "Option::is_none")]
        connected_since_epoch_ms: Option<u64>,
    },
    /// EV charger data has been polled.
    Evc(Box<crate::evc::EvcSnapshot>),
    /// EV charger TCP/Modbus connection was just established (before the
    /// first register read). Lets the frontend latch "we've reached the
    /// configured host" immediately instead of waiting for the first
    /// successful register poll — covers the case where the user sees
    /// "EVC: connected" in the logs but the read fails transiently or
    /// the WS misses the first snapshot frame (issue #138).
    EvcConnected,
    /// EV charger is disconnected.
    EvcDisconnected,
    /// Reachability metadata for the cached EV charger snapshot.
    EvcStatus(Box<crate::evc::EvcReachabilityStatus>),
}

// ---------------------------------------------------------------------------
// Poll settings
// ---------------------------------------------------------------------------

// Agile price types (PriceSlot, AgileState) and the automation state-machine
// types (AutoWinter*, LoadLimiter*) live in [`state_machines`]. They are
// re-exported below so existing `crate::inverter::poll::*` references keep
// working.

/// Configurable parameters that control the polling loop behaviour.
#[derive(Debug, Clone)]
pub struct PollSettings {
    /// Hostname or IP address of the GivEnergy data adapter.
    pub host: String,
    /// TCP port (typically 8899).
    pub port: u16,
    /// Data adapter serial number.
    pub serial: String,
    /// Seconds between successive poll cycles.
    pub interval_secs: u64,
    /// Monotonically increasing version - bumped by the settings API
    /// so the poll loop can detect that a reconnect is needed.
    pub version: u32,
    /// EV Charger IP address (standard Modbus TCP).
    pub evc_host: String,
    /// EV Charger TCP port (default 502).
    pub evc_port: u16,
    /// When true, skip auto-discovery of the dongle on persistent connection failure.
    pub disable_auto_discovery: bool,
    /// Milliseconds between consecutive queued register writes (synced from
    /// the persisted [`crate::settings::Settings::write_pacing_ms`]).
    pub write_pacing_ms: u64,
}

impl Default for PollSettings {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 8899,
            serial: String::new(),
            interval_secs: 60,
            version: 0,
            evc_host: String::new(),
            evc_port: 502,
            disable_auto_discovery: true,
            write_pacing_ms: 1500,
        }
    }
}

/// Boundary writes need prompt readback confirmation even when normal
/// telemetry polling is deliberately infrequent. Two seconds leaves enough
/// time for a real inverter (and the simulator's asynchronous write tick) to
/// project the FC6 writes before the confirming read.
const TIMED_EXPORT_CONFIRMATION_POLL_SECS: u64 = 2;

fn next_poll_delay_secs(configured_interval_secs: u64, timed_export_boundary_pending: bool) -> u64 {
    if timed_export_boundary_pending {
        configured_interval_secs.min(TIMED_EXPORT_CONFIRMATION_POLL_SECS)
    } else {
        configured_interval_secs
    }
}

// ---------------------------------------------------------------------------
// Shared application state
// ---------------------------------------------------------------------------

/// Snapshot of inverter registers captured at the moment Force Charge is
/// started, used to restore the inverter to its pre-force-charge state when
/// the user clicks Stop Charge. Mirrors the `revert` dict GivTCP builds in
/// `forceCharge` (`write.py:1134`).
///
/// All fields are *pre-force-charge* values, captured before the force-charge
/// writes are applied. Restoration writes these values back. A value of
/// `None` in an `Option<_>` field means "no previous value known" and the
/// corresponding write is skipped.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ForceChargeRevert {
    /// Observational metadata shared by UI and authenticated API actions.
    /// It does not introduce automatic charge restoration at expiry.
    pub started_at_ms: i64,
    /// Set when the action was started through the authenticated external
    /// API (token fingerprint); drives recovery-stop permission (U5).
    #[serde(default)]
    pub external_owner: Option<String>,
    pub force_charge_slot_end_ms: Option<i64>,
    /// Whether the schedule charge flag (HR 20) was enabled before force charge.
    pub enable_charge: bool,
    /// Whether the charge-target arm flag (HR 20 / `enable_charge_target`)
    /// was enabled before force charge. Restored verbatim so the decoded
    /// effective target SOC after restoration provably matches the captured
    /// target: with the flag off the decoder reports the effective target as
    /// 100 ("no limit") regardless of the raw HR 116 value, so restoring the
    /// flag from `enable_charge` instead would make the HR 116 write
    /// unprovable from any snapshot and pin restoration ownership forever.
    #[serde(default)]
    pub enable_charge_target: bool,
    /// Inverter identity captured with the baseline. Readback confirmation
    /// and restart hydration must never accept a different inverter.
    #[serde(default)]
    pub device_type: crate::inverter::model::DeviceType,
    #[serde(default)]
    pub inverter_serial: String,
    #[serde(default)]
    pub firmware_version: String,
    /// Whether the schedule discharge flag (HR 59) was enabled before force
    /// charge. `ForceCharge` start writes `HR_ENABLE_DISCHARGE=0` to clear
    /// any stale discharge flag, so on stop we must restore the pre-value
    /// or the user's discharge schedule is left disabled.
    pub enable_discharge: bool,
    /// The charge target SOC (HR 116 / HR 1111) before force charge.
    pub target_soc: u8,
    /// Charge slot 1's own target SOC (HR 242) before force charge, on
    /// 10-slot models only. The inverter stops at the lower of this and the
    /// global target, so Force Charge raises it to 100 and Stop puts it back.
    /// `None` (older baselines, other models, or an unset/invalid register)
    /// means no restore write is emitted.
    #[serde(default)]
    pub charge_slot_1_target_soc: Option<u8>,
    /// Battery power mode (HR 27) before force charge: 0 = export, 1 = eco.
    /// `ForceCharge` start writes `HR_BATTERY_POWER_MODE=1`, so on stop we
    /// must restore the pre-value (e.g. 0 for users in Max-Power/Timed
    /// Export mode before they hit Force Charge).
    pub battery_power_mode: u8,
    /// Battery charge rate (HR 111 / HR 313) before force charge, if known.
    pub charge_rate: Option<u8>,
    /// Charge slot 1 start time (HH,MM) before force charge, if any was set.
    /// `None` means no slot was configured (write 00:00–00:00 to clear).
    pub charge_slot_1_start: Option<(u8, u8)>,
    /// Charge slot 1 end time (HH,MM) before force charge, if any was set.
    pub charge_slot_1_end: Option<(u8, u8)>,
    /// Whether the inverter was in a "force charge enable" state (HR 1123) for
    /// three-phase models. None for single-phase where this register does not
    /// exist; Some(false) for the typical "not force-charging" pre-state.
    pub three_phase_force_charge_enable: Option<bool>,
    /// Whether AC charge was enabled (HR 1112) for three-phase models.
    pub three_phase_ac_charge_enable: Option<bool>,
    /// Battery pause mode (HR 318) for AC-coupled models, if the field is
    /// present in the snapshot. None means "not present on this model" and
    /// the restore write is skipped.
    pub battery_pause_mode: Option<u8>,
}

/// Snapshot of inverter registers captured at the moment Force Discharge is
/// started, used to restore the inverter to its pre-force-discharge state
/// when the user clicks Stop Discharge. Mirrors the `revert` dict GivTCP
/// builds in `forceExport` (`write.py:980-1010`).
///
/// All fields are *pre-force-discharge* values, captured before the
/// force-discharge writes are applied. Restoration writes these values back.
/// A value of `None` in an `Option<_>` field means "no previous value known"
/// and the corresponding write is skipped.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PauseModeRevert {
    /// Request timestamp; status/readback must not treat older data as proof.
    pub started_at_ms: i64,
    /// Expiry of the finite native pause window.
    pub expires_at_ms: i64,
    /// Start-command ledger id that owns this durable recovery baseline.
    #[serde(default)]
    pub command_id: Option<String>,
    /// Stop/expiry has queued restoration and retains ownership until a fresh
    /// exact readback confirms the baseline.
    #[serde(default)]
    pub restoring: bool,
    #[serde(default)]
    pub restoration_requested_at_ms: Option<i64>,
    /// External identity that owns recovery of this action.
    #[serde(default)]
    pub external_owner: Option<String>,
    /// Model identity captured with the baseline; restoration must not cross
    /// an inverter replacement or model transition.
    pub device_type: crate::inverter::model::DeviceType,
    pub inverter_serial: String,
    pub firmware_version: String,
    /// Requested raw HR318 mode (1, 2, or 3).
    pub requested_mode: u16,
    /// Requested raw HR319/320 window for exact start readback.
    #[serde(default)]
    pub requested_slot_start: u16,
    #[serde(default)]
    pub requested_slot_end: u16,
    /// Exact raw values read together before the action.
    pub battery_pause_mode: u16,
    pub battery_pause_slot_start: u16,
    pub battery_pause_slot_end: u16,
    pub registers_observed_at: i64,
}

/// Snapshot of inverter registers captured at the moment Force Discharge is
/// started, used to restore the inverter to its pre-force-discharge state
/// when the user clicks Stop Discharge.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ForceDischargeRevert {
    /// Request timestamp; summary status must not treat older readback as confirmation.
    pub started_at_ms: i64,
    /// Set when the action was started through the authenticated external
    /// API (token fingerprint); drives recovery-stop permission (U5).
    #[serde(default)]
    pub external_owner: Option<String>,
    /// Whether the schedule charge flag (HR 20) was enabled before force discharge.
    pub enable_charge: bool,
    /// See [`ForceChargeRevert::enable_charge_target`].
    #[serde(default)]
    pub enable_charge_target: bool,
    /// Inverter identity captured with the baseline; see
    /// [`ForceChargeRevert`].
    #[serde(default)]
    pub device_type: crate::inverter::model::DeviceType,
    #[serde(default)]
    pub inverter_serial: String,
    #[serde(default)]
    pub firmware_version: String,
    /// Whether the schedule discharge flag (HR 59) was enabled before force discharge.
    pub enable_discharge: bool,
    /// Battery discharge rate (HR 112 / HR 314) before force discharge, if known.
    pub discharge_rate: Option<u8>,
    /// Discharge slot 1 start time (HH,MM) before force discharge, if any was set.
    pub discharge_slot_1_start: Option<(u8, u8)>,
    /// Discharge slot 1 end time (HH,MM) before force discharge, if any was set.
    pub discharge_slot_1_end: Option<(u8, u8)>,
    /// Discharge slot 2 start time (HH,MM) before force discharge, if any was set.
    pub discharge_slot_2_start: Option<(u8, u8)>,
    /// Discharge slot 2 end time (HH,MM) before force discharge, if any was set.
    pub discharge_slot_2_end: Option<(u8, u8)>,
    /// Whether the inverter was in a "force discharge enable" state (HR 1122)
    /// for three-phase models. None for single-phase.
    pub three_phase_force_discharge_enable: Option<bool>,
    /// Whether the inverter was in a "force charge enable" state (HR 1123) for
    /// three-phase models. The force-discharge encoder writes 0 to this
    /// register, so we need to restore its prior value.
    pub three_phase_force_charge_enable: Option<bool>,
    /// Unix epoch millis at which the discharge slot window ends.
    pub force_discharge_slot_end_ms: Option<i64>,
    /// Whether HR318-320 are confirmed writable on this model/firmware.
    #[serde(default)]
    pub pause_registers_supported: bool,
    /// Exact pause-register baseline when the optional block was observed.
    #[serde(default)]
    pub battery_pause_mode_raw: Option<u16>,
    #[serde(default)]
    pub battery_pause_slot_start_raw: Option<u16>,
    #[serde(default)]
    pub battery_pause_slot_end_raw: Option<u16>,
    /// Battery pause mode (HR 318) before force discharge.
    pub battery_pause_mode: u8,
    /// Battery pause slot (HR 319-320) before force discharge.
    pub battery_pause_slot: crate::inverter::model::ScheduleSlot,
}

#[derive(Debug, Clone)]
pub struct ForceRestorationRequest {
    pub requested_at_ms: i64,
    pub device_type: crate::inverter::model::DeviceType,
    pub inverter_serial: String,
    pub firmware_version: String,
}

/// Whether a write batch should continue past per-register failures.
///
/// Most control endpoints fire-and-forget a mixed batch where a transient
/// failure on one register shouldn't skip later unrelated ones, so the
/// default is [`WriteBatchPolicy::ContinueOnError`]. Safety-critical
/// orderings — Timed Export slot programming followed by export arming —
/// use [`WriteBatchPolicy::FailFast`]: the first failing register aborts
/// the rest of the batch, so a rejected slot write can never be followed
/// by the write that arms maximum-power discharge (code-review finding:
/// a failed slot write did not prevent full-power export from arming).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WriteBatchPolicy {
    /// Attempt every write in the batch; report the first failure.
    #[default]
    ContinueOnError,
    /// Stop at the first failing register; later writes are skipped and the
    /// failure is reported to the completion channel.
    FailFast,
    /// Fail-fast transactional write. If the awaiting API request times out
    /// and drops its completion receiver before this batch starts (or between
    /// writes), cancel the remaining work so a failed request cannot mutate
    /// the inverter later and outlive the schedule/config transaction.
    FailFastTransactional,
}

/// A batch of register writes queued for the poll loop to drain, with an
/// optional one-shot channel for reporting the outcome back to the control
/// endpoint that queued it.
///
/// Most control endpoints fire-and-forget: they queue writes and return
/// immediately, and the poll loop logs any per-register failure. The
/// `completion` channel lets an endpoint instead await the actual write
/// outcome so it can report precisely which register the inverter rejected
/// — rather than leaving the UI to time out after 30 s with a generic
/// "did not confirm" message (issue #245).
#[derive(Debug)]
pub struct PendingWriteBatch {
    /// External command associated with this exact batch, if any.
    pub command_id: Option<String>,
    /// The writes, executed in order by the poll loop.
    pub writes: Vec<RegisterWrite>,
    /// If set, the poll loop sends the batch outcome here once execution
    /// finishes (success, or the first failing register + error). A send
    /// error is ignored silently — the receiver may already be gone if the
    /// request that queued this batch timed out, and the writes still run.
    pub completion: Option<oneshot::Sender<WriteOutcome>>,
    /// Failure policy for this batch (see [`WriteBatchPolicy`]).
    pub policy: WriteBatchPolicy,
    /// Owner of the shared discharge-control domain, when this batch writes
    /// overlapping battery-mode registers. `None` marks an unrelated batch
    /// (for example a clock or export-limit write) that can run alongside the
    /// selected discharge owner.
    pub owner: Option<DischargeControlOwner>,
}

/// Shared state accessible from HTTP handlers, the WebSocket endpoint, etc.
pub struct AppState {
    /// Most recently decoded snapshot (or `None` if never polled).
    pub latest_snapshot: Arc<Mutex<Option<InverterSnapshot>>>,
    /// The primary inverter's own latest snapshot, before any second unit is
    /// folded in (issue #456). The sanitizer's "previous reading" and the
    /// carry-forward logic read this one, so a merged total is never fed back
    /// in and counted twice. Equal to `latest_snapshot` when no second HEM is
    /// configured.
    pub primary_snapshot: Arc<Mutex<Option<InverterSnapshot>>>,
    /// The second HEM's latest answer (issue #456). Written by
    /// `second_unit::run_fetch_loop`, read when a snapshot is published.
    pub second_unit: std::sync::Mutex<crate::inverter::second_unit::RemoteSource>,
    /// Current connection state (read by the status endpoint).
    pub connection_state: Arc<Mutex<ConnectionState>>,
    /// Broadcast sender - every poll cycle sends a [`PollMessage::Snapshot`]
    /// and connection-state changes send [`PollMessage::Connection`].
    pub tx: broadcast::Sender<PollMessage>,
    /// WebSocket keepalive timings. Production uses the defaults; integration
    /// tests replace these with short windows while Tokio time is paused.
    pub ws_keepalive: Arc<Mutex<crate::server::ws::KeepaliveConfig>>,
    /// Runtime configuration (host, serial, interval, etc.).
    pub settings: Arc<Mutex<PollSettings>>,
    /// Pending register writes queued by the control API.
    /// The poll loop drains this queue and writes to the inverter.
    pub pending_writes: Arc<Mutex<Vec<PendingWriteBatch>>>,
    /// Signaled when new writes are queued so the poll loop wakes immediately.
    pub write_notify: Arc<Notify>,
    /// Captured pre-state for an in-progress Force Charge, used to restore
    /// the inverter to its prior configuration when the user clicks Stop
    /// Charge. Set on `force_charge` start, cleared on stop. Mirrors the
    /// pre-state snapshot GivTCP captures in `forceCharge`/`FCResume`.
    pub force_charge_revert: Arc<Mutex<Option<ForceChargeRevert>>>,
    /// Captured pre-state for an in-progress Force Discharge, used to restore
    /// the inverter to its prior configuration when the user clicks Stop
    /// Discharge. Set on `force_discharge` start, cleared on stop.
    pub force_discharge_revert: Arc<Mutex<Option<ForceDischargeRevert>>>,
    /// Fresh-readback barriers for Force restoration. Reverts remain owned
    /// until a snapshot newer than these timestamps matches every write.
    pub force_charge_restoration: Arc<Mutex<Option<ForceRestorationRequest>>>,
    pub force_discharge_restoration: Arc<Mutex<Option<ForceRestorationRequest>>>,
    /// Captured raw HR318-320 baseline for an authenticated native pause.
    pub pause_mode_revert: Arc<Mutex<Option<PauseModeRevert>>>,
    /// Serialises Force and native pause actions across admission, capture,
    /// queueing, and restoration.
    pub force_action_lock: Arc<Mutex<()>>,
    /// Serialises Timed Export schedule mutations (enable/disable, slot
    /// edits, desired-slot restore from backup, test reset) so two
    /// concurrent handlers cannot both load the desired vector, race through
    /// the Modbus write queue, and overwrite each other's persistence +
    /// in-memory mirror. Held for the whole mutation (resolve desired →
    /// queue writes → await outcome → persist → update mirror), so the poll
    /// loop always observes a coherent schedule/state pair between snapshots.
    pub timed_export_action_lock: Arc<Mutex<()>>,
    /// SQLite history database (set after startup).
    pub history: Arc<Mutex<Option<Arc<HistoryDb>>>>,
    /// Owned lifecycle of the authenticated external API listener (U2
    /// hardening): lets settings changes stop/rebind the listener without a
    /// process restart, with transactional rollback on bind failure.
    pub authenticated_lifecycle:
        Arc<crate::server::authenticated_lifecycle::AuthenticatedLifecycle>,
    /// Security/control audit trail (U3). Never exposed over HTTP.
    pub audit: Arc<crate::server::audit::AuditLog>,
    /// Durable command/idempotency ledger for external Quick Actions (U5).
    pub command_ledger: Arc<crate::server::external_commands::CommandLedger>,
    /// Rate limiters for the authenticated API (U3): failed authentications
    /// and reads per source address, starts and stops per credential
    /// identity. Fixed windows over purely synchronous access — the guard
    /// is never held across an await point (same class as
    /// `connected_clients`).
    pub auth_limiter:
        Arc<parking_lot::Mutex<crate::server::ratelimit::RateLimiter<std::net::IpAddr>>>,
    pub read_limiter:
        Arc<parking_lot::Mutex<crate::server::ratelimit::RateLimiter<std::net::IpAddr>>>,
    pub action_start_limiter:
        Arc<parking_lot::Mutex<crate::server::ratelimit::RateLimiter<String>>>,
    pub action_stop_limiter: Arc<parking_lot::Mutex<crate::server::ratelimit::RateLimiter<String>>>,
    /// Ring buffer of recent log lines for the developer console.
    pub log_ring: Arc<LogRing>,
    /// Connected WebSocket clients (for Network Access display).
    ///
    /// Uses `parking_lot::Mutex` (not `tokio::sync::Mutex`) because all
    /// operations are synchronous (lock/unlock within a single `.await`
    /// boundary) and `parking_lot` avoids the async Mutex's fairness
    /// overhead.
    ///
    /// # SAFETY (lock ordering)
    ///
    /// See the [module-level lock-ordering docs](crate::inverter::poll) for
    /// the invariant: this mutex MUST NOT be held across an `.await` point.
    /// It MAY be acquired while holding a `tokio::sync::Mutex` guard, but
    /// the `parking_lot` guard must be dropped before the next `.await`.
    pub connected_clients: Arc<parking_lot::Mutex<ConnectedClients>>,
    /// Auto winter mode configuration (volatile, can be synced to settings).
    pub auto_winter_config: Arc<Mutex<AutoWinterConfig>>,
    /// Auto winter mode state machine.
    pub auto_winter_state: Arc<Mutex<AutoWinterState>>,
    /// What Auto Winter Mode has on the inverter (the charge slot 1 it borrowed
    /// for a burst, and a pre-#515 target to put back), kept under one lock.
    pub auto_winter_run: Arc<Mutex<crate::inverter::auto_winter::AutoWinterRun>>,
    /// Runtime state for Adaptive Charge SOC/time hysteresis.
    pub adaptive_charge_state: Arc<Mutex<AdaptiveChargeState>>,
    /// Raw pre-Adaptive charge limit retained until restoration is confirmed.
    pub adaptive_charge_saved: Arc<Mutex<Option<crate::settings::AdaptiveChargeSavedLimit>>>,
    /// Load discharge limiter configuration.
    pub load_limiter_config: Arc<Mutex<LoadLimiterConfig>>,
    /// Load discharge limiter state machine.
    pub load_limiter_state: Arc<Mutex<LoadLimiterState>>,
    /// Shared reserve captured before either discharge limiter pauses.
    pub load_limiter_saved: Arc<Mutex<Option<LoadLimiterSaved>>>,
    /// Inverter-temperature discharge limiter configuration.
    pub temperature_limiter_config: Arc<Mutex<TemperatureLimiterConfig>>,
    /// Inverter-temperature discharge limiter runtime state.
    pub temperature_limiter_state: Arc<Mutex<TemperatureLimiterState>>,
    /// Intelligent Octopus Go dispatch hold runtime state (issue #394).
    pub dispatch_hold_state: Arc<Mutex<DispatchHoldState>>,
    /// Whether the inverter is taking the reserve-path dispatch hold's pause
    /// (issue #431). The AIO hold's native pause uses `native_pause_retry`.
    pub dispatch_hold_retry: Arc<Mutex<DispatchHoldRetry>>,
    /// Whether the inverter is taking the shared native record's pause or
    /// restore (issue #529). Separate from the reserve hold's: both can run
    /// at once off the AIO (review, 10 Dec, #1).
    pub native_pause_retry: Arc<Mutex<crate::inverter::native_pause::NativePauseRetry>>,
    /// The dashboard Pause owns the shared native pause until Resume (issue
    /// #529, phase 3); mirrors `Settings::manual_pause_active`.
    pub manual_pause: Arc<Mutex<bool>>,
    /// The shared native HR 318-320 capture the load limiter, dispatch hold
    /// and (later) the charge cap own together (issues #431 and #529);
    /// mirrors `Settings::native_pause_hold`.
    pub native_pause_hold: Arc<Mutex<Option<NativePauseHold>>>,
    /// The battery top-up during a smart charge (issue #434); its run
    /// mirrors `Settings::dispatch_charge_run`.
    pub dispatch_charge: Arc<Mutex<crate::inverter::dispatch_charge::DispatchChargeShared>>,
    /// A charge limit lowered for a Spread Charge window (issue #508); its
    /// run mirrors `Settings::plan_charge_rate_run`.
    pub plan_rate: Arc<Mutex<crate::inverter::plan_rate::PlanRateShared>>,
    /// Guided battery calibration cycle (issue #418); mirrors
    /// `Settings::battery_calibration_run`.
    pub calibration_run: Arc<Mutex<Option<crate::inverter::calibration::CalibrationRun>>>,
    /// Charge cap (issue #426): config, runtime and the persisted hold record
    /// under one lock, so an API save and a poll never interleave.
    pub charge_cap: Arc<Mutex<crate::inverter::charge_cap::ChargeCapShared>>,
    /// Daily full-charge reminder gate (issue #426).
    pub full_charge_check: Arc<Mutex<crate::alerts::full_charge::FullChargeCheck>>,
    /// Dongle factory-reset detector and the last known schedule (issue
    /// #397), shared by the poll loop and the restore/dismiss handlers.
    pub schedule_watch: Arc<Mutex<crate::inverter::schedule_reset::ScheduleWatch>>,
    /// "Car charging started / finished" session and its resend box (issue #454).
    pub car_session: Arc<Mutex<crate::alerts::car_charging::CarSessionRunner>>,
    /// "Export finished" session and its resend box (issue #499).
    pub export_session: Arc<Mutex<crate::alerts::export_summary::ExportSessionRunner>>,
    /// Discharge floor guard configuration (developer mode only).
    pub discharge_floor_config: Arc<Mutex<DischargeFloorConfig>>,
    /// Discharge floor guard runtime state.
    pub discharge_floor_state: Arc<Mutex<DischargeFloorState>>,
    /// Timed Export state machine (issue #289). Tracks whether the inverter
    /// is in Eco (baseline) or Timed Export (max-power discharge during
    /// scheduled windows), with write confirmation and HR59 re-arm fallback.
    pub timed_export_state: Arc<Mutex<crate::inverter::state_machines::TimedExportState>>,
    /// Timed Export configuration (desired schedule from settings).
    pub timed_export_config: Arc<Mutex<crate::inverter::state_machines::TimedExportConfig>>,
    /// In-memory mirror of `Settings::timed_export_stop_pending`: a Stop or
    /// Eco-family route disabled the schedule while its disarm writes were
    /// still unconfirmed. The machine is restored into `Exiting` from this
    /// marker at startup; the poll loop clears it (settings + mirror) once
    /// the reconciler settles back on a confirmed Eco baseline. The mirror
    /// avoids a settings-file read/write on every poll.
    pub timed_export_stop_pending: Arc<std::sync::atomic::AtomicBool>,
    /// HR59 re-arm detector (issue #289). Counts consecutive
    /// outside-window HR59=1 readbacks; on confirmation the device is
    /// classified as re-arming firmware and the slot clear/restore
    /// fallback is activated.
    pub timed_export_rearm: Arc<Mutex<crate::inverter::state_machines::TimedExportRearmDetector>>,
    /// Generation for `timed_export_rearm`. Every API/reconnect reset advances
    /// it while holding the detector lock so a poll cycle can reject stale
    /// write-back even when both the old and reset detector happen to be Idle.
    pub timed_export_rearm_generation: Arc<std::sync::atomic::AtomicU64>,
    /// The other controller's export set-up last reported, so one clash is
    /// logged and alerted once (issue #501).
    pub export_clash: Arc<Mutex<crate::inverter::export_clash::ExportClashMemory>>,
    /// Whether cosy charging is currently active (force-charging in a slot).
    pub cosy_active: Arc<Mutex<bool>>,
    /// The Cosy slot already notified about as blocked, so a slot raises one
    /// notification however long the block lasts. Kept here, not in the poll
    /// loop's connection scope, so a dongle reconnect does not repeat it.
    pub cosy_alerted_slot: Arc<Mutex<Option<usize>>>,
    /// Spaces out retries of a failed blocked-slot notification.
    pub(crate) cosy_alert_retry: Arc<Mutex<crate::inverter::cosy::AlertRetryGate>>,
    /// Cached Octopus Agile prices for the current region.
    pub cached_agile_prices: Arc<Mutex<Vec<PriceSlot>>>,
    /// Most recently decoded EV charger snapshot.
    pub latest_evc: Arc<Mutex<Option<crate::evc::EvcSnapshot>>>,
    /// Reachability and freshness state for the EVC snapshot cache.
    pub evc_reachability: Arc<Mutex<crate::evc::EvcReachability>>,
    /// EV charger session-energy latch (issue #189). Holds the last
    /// non-zero `Charge_Session_Energy` so the completed session's kWh
    /// stays visible on the diagram after HR 72 zeroes, and resets on the
    /// "No Cable" → "Cable In" transition. See `crate::evc::SessionLatch`.
    pub evc_session_latch: Arc<Mutex<crate::evc::SessionLatch>>,
    /// The minute of EV charger power being averaged for history (issue
    /// #400), written to `evc_power_minutes` when the next minute starts.
    pub evc_power_minute: Arc<Mutex<crate::history::evc_power::EvcMinuteAccumulator>>,
    /// Email alert configuration.
    pub alert_config: Arc<Mutex<crate::settings::AlertsConfig>>,
    /// Email alert debounce tracker (in-memory only).
    pub alert_debounce: Arc<Mutex<crate::alerts::AlertDebounce>>,
    /// Last date a daily consumption report was sent.
    pub last_report_date: Arc<Mutex<Option<chrono::NaiveDate>>>,
    /// Battery health alerts (issue #393): the live SOC watch and the daily
    /// spread check's state. In-memory; the spread check persists its own.
    pub battery_health_alerts: Arc<Mutex<crate::alerts::battery_health::BatteryHealthAlerts>>,
    /// Last date the Forecast plan's nightly auto-refresh fired. In-memory
    /// only: a restart inside the lead window re-runs the refresh, which is
    /// an idempotent rewrite of the same slot.
    pub forecast_plan_refresh_date: Arc<Mutex<Option<chrono::NaiveDate>>>,
    /// Last date the poll loop warned that the auto-refresh was skipped
    /// because Adaptive Charge owns the charge rate. In-memory only, so the
    /// warning fires at most once per day instead of on every poll inside
    /// the lead window (CODE_REVIEW.md Major 3).
    pub forecast_plan_refresh_warned: Arc<Mutex<Option<chrono::NaiveDate>>>,
    /// Last date the Forecast plan's auto-apply trigger fired. In-memory
    /// only: a restart inside the lead window re-runs the apply, which is
    /// an idempotent rewrite of the same slot.
    pub forecast_plan_apply_date: Arc<Mutex<Option<chrono::NaiveDate>>>,
    /// Last date the poll loop warned/notified that the auto-apply was
    /// skipped because Adaptive Charge owns the charge rate. In-memory
    /// only, so the warning fires at most once per day.
    pub forecast_plan_apply_warned: Arc<Mutex<Option<chrono::NaiveDate>>>,
    /// Last date the poll loop recorded the Planner's decision shortly
    /// before the cheap window (issue #361). In-memory only: a restart in
    /// the lead window records one more snapshot, which is harmless.
    pub forecast_plan_snapshot_date: Arc<Mutex<Option<chrono::NaiveDate>>>,
    /// The cheap-window occurrence each of the auto-refresh, the auto-apply
    /// and the plan-history snapshot last planned (issue #453): the gate when
    /// every cheap window is planned. Set by both modes, so switching it on
    /// mid-day never plans a window twice. In-memory, like the dates above.
    pub forecast_plan_refresh_window: Arc<Mutex<Option<crate::forecast::refresh::WindowKey>>>,
    pub forecast_plan_apply_window: Arc<Mutex<Option<crate::forecast::refresh::WindowKey>>>,
    pub forecast_plan_snapshot_window: Arc<Mutex<Option<crate::forecast::refresh::WindowKey>>>,
    /// The charge slot the plan last wrote and the window it is for, so it
    /// can be re-planned when Octopus moves a dispatch (issue #404).
    /// In-memory only: after a restart the next daily write starts afresh.
    pub(crate) forecast_plan_cycle: Arc<Mutex<Option<crate::inverter::plan_replan::PlanCycle>>>,
    /// Follows a planned hold charge through its window to report the level
    /// it reached (issue #507). In-memory only.
    pub(crate) plan_outcome: Arc<Mutex<crate::inverter::plan_outcome::PlanOutcomeWatch>>,
    /// The last battery runtime answer (issue #472), reused for a few
    /// minutes so the Status page's poll doesn't rebuild the forecast.
    pub(crate) battery_runtime: Arc<Mutex<Option<crate::server::api::BatteryRuntimeCache>>>,
    /// Weather subsystem state — current config, last fetch result, backfill
    /// progress. Always present (not `Option<…>` like `history`) so the API
    /// layer doesn't have to special-case "weather not yet initialised".
    /// Mirror of `Settings::weather_config` lives inside the struct.
    pub weather: Arc<Mutex<crate::weather::WeatherState>>,
    /// Ensures the daily weather backfill and a manually requested backfill
    /// cannot run at the same time.
    pub weather_backfill_lock: Arc<Mutex<()>>,
    /// Grid carbon intensity forecast for the house view (issue #401),
    /// fetched on demand by `GET /api/carbon-intensity`.
    pub carbon: Arc<Mutex<crate::carbon::CarbonCache>>,
    /// Octopus customer-consumption synchronization status.
    pub octopus: Arc<Mutex<crate::octopus::OctopusState>>,
    /// Joined Octopus Saving Sessions found by the last check.
    pub octopus_sessions: Arc<Mutex<crate::octopus_sessions::SessionsState>>,
    /// Wakes the Saving Sessions loop early (the mode was just changed).
    pub octopus_sessions_wake: Arc<tokio::sync::Notify>,
    /// Intelligent Octopus Go dispatches found by the last check.
    pub octopus_dispatches: Arc<Mutex<crate::octopus_dispatches::DispatchesState>>,
    /// Wakes the dispatch loop early (the hold was just switched).
    pub octopus_dispatches_wake: Arc<tokio::sync::Notify>,
    /// The dispatch list fetched for the Status page alone while the hold
    /// is off (issue #474). Only `GET /api/octopus/dispatches` reads it, so
    /// showing the car's slots never holds, charges, plans or prices.
    pub octopus_dispatches_display: Arc<Mutex<crate::octopus_dispatches::DispatchesState>>,
    /// When a booked export last failed to apply or revert (inverter clock),
    /// so the next try waits a minute instead of hammering the dongle.
    pub export_once_backoff: Arc<Mutex<std::collections::HashMap<String, chrono::NaiveDateTime>>>,
    /// HEM's own Timed Export ended at its floor where the firmware ignores
    /// Minimum SOC (issue #541), kept across reconnects.
    pub timed_export_floor: Arc<Mutex<crate::inverter::timed_export_floor::TimedExportFloor>>,
    /// "New version available" cache. Populated by the background
    /// [`crate::update::run_update_loop`]; read (never written) by the
    /// [`crate::update::get_latest_version`] HTTP handler.
    pub update: Arc<Mutex<crate::update::UpdateState>>,
    /// History backup status, shared by [`crate::backup::run_backup_loop`]
    /// and the `/api/backup` handlers.
    pub backup: Arc<Mutex<crate::backup::BackupState>>,
    /// The running (or latest) job that re-prices or backfills the rates
    /// stamped on history rows (issue #455).
    pub rates_job: Arc<Mutex<crate::rates_job::RatesJobState>>,
    /// The folder the HTTP server serves the web UI from, once it starts
    /// serving one; backups are never written inside it.
    pub served_dir: Arc<std::sync::Mutex<Option<std::path::PathBuf>>>,
    /// Wall-clock time when the current connection was established (None if disconnected).
    pub connected_since: Arc<std::sync::Mutex<Option<std::time::SystemTime>>>,
    /// How many consecutive TCP connect attempts have failed since the last success.
    pub connect_failures: Arc<std::sync::atomic::AtomicU32>,
    /// Monotonic counter incremented by `POST /api/reconnect` (and any other
    /// path that wants a forced reconnect). The poll loop watches this and
    /// resets its back-off state (`backoff` and `consecutive_dead_sessions`)
    /// when it advances, so a manual "Reconnect" doesn't get swallowed by a
    /// 10-minute zombie-dongle back-off. Uses a counter rather than
    /// `tokio::sync::Notify` so we never lose a signal that arrived between
    /// checks — the next outer-loop iteration is guaranteed to see the
    /// newer value.
    pub reconnect_request: Arc<std::sync::atomic::AtomicU32>,
    /// E2E-harness switch: when the headless process is started with
    /// `--e2e-admin`, `POST /api/test/reset` (see `server::api::test_reset`)
    /// may reset backend-owned schedule/machine state so the Playwright run
    /// can isolate spec files from each other. Production launches never set
    /// this, and the handler answers 404 without it.
    pub e2e_admin: std::sync::atomic::AtomicBool,
    /// Process start and the poll loop's heartbeat, for `GET /api/health`
    /// (issue #503).
    pub health: Arc<crate::health::HealthMarks>,
}

impl AppState {
    /// Create a new `AppState` with sensible defaults.
    ///
    /// The broadcast channel is sized for 32 lagging consumers. Receivers
    /// can be obtained with `state.tx.subscribe()`.
    pub fn new() -> Self {
        Self::with_log_ring(Arc::new(crate::server::logs::LogRing::new(2000)))
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

impl AppState {
    /// Create `AppState` with an externally-created log ring
    /// (used when the tracing capture layer needs the ring before
    /// the state is constructed).
    pub fn with_log_ring(log_ring: Arc<crate::server::logs::LogRing>) -> Self {
        let (tx, _) = broadcast::channel(32);
        Self {
            latest_snapshot: Arc::new(Mutex::new(None)),
            primary_snapshot: Arc::new(Mutex::new(None)),
            second_unit: std::sync::Mutex::new(
                crate::inverter::second_unit::RemoteSource::default(),
            ),
            connection_state: Arc::new(Mutex::new(ConnectionState::Disconnected)),
            tx,
            ws_keepalive: Arc::new(Mutex::new(crate::server::ws::KeepaliveConfig::default())),
            settings: Arc::new(Mutex::new(PollSettings::default())),
            pending_writes: Arc::new(Mutex::new(Vec::new())),
            write_notify: Arc::new(Notify::new()),
            force_charge_revert: Arc::new(Mutex::new(None)),
            force_discharge_revert: Arc::new(Mutex::new(None)),
            force_charge_restoration: Arc::new(Mutex::new(None)),
            force_discharge_restoration: Arc::new(Mutex::new(None)),
            pause_mode_revert: Arc::new(Mutex::new(None)),
            force_action_lock: Arc::new(Mutex::new(())),
            timed_export_action_lock: Arc::new(Mutex::new(())),
            history: Arc::new(Mutex::new(None)),
            authenticated_lifecycle: Arc::new(
                crate::server::authenticated_lifecycle::AuthenticatedLifecycle::new(),
            ),
            audit: Arc::new(crate::server::audit::AuditLog::new()),
            command_ledger: Arc::new(crate::server::external_commands::CommandLedger::new()),
            auth_limiter: Arc::new(parking_lot::Mutex::new(
                crate::server::ratelimit::RateLimiter::new(
                    crate::server::FAILED_AUTH_LIMIT,
                    std::time::Duration::from_secs(60),
                    crate::server::RATE_LIMITER_MAX_ENTRIES,
                ),
            )),
            read_limiter: Arc::new(parking_lot::Mutex::new(
                crate::server::ratelimit::RateLimiter::new(
                    crate::server::READ_LIMIT,
                    std::time::Duration::from_secs(60),
                    crate::server::RATE_LIMITER_MAX_ENTRIES,
                ),
            )),
            action_start_limiter: Arc::new(parking_lot::Mutex::new(
                crate::server::ratelimit::RateLimiter::new(
                    crate::server::ACTION_START_LIMIT,
                    std::time::Duration::from_secs(60),
                    crate::server::RATE_LIMITER_MAX_ENTRIES,
                ),
            )),
            action_stop_limiter: Arc::new(parking_lot::Mutex::new(
                crate::server::ratelimit::RateLimiter::new(
                    crate::server::ACTION_STOP_LIMIT,
                    std::time::Duration::from_secs(60),
                    crate::server::RATE_LIMITER_MAX_ENTRIES,
                ),
            )),
            log_ring,
            connected_clients: Arc::new(parking_lot::Mutex::new(ConnectedClients::new())),
            auto_winter_config: Arc::new(Mutex::new(AutoWinterConfig::default())),
            auto_winter_state: Arc::new(Mutex::new(AutoWinterState::default())),
            auto_winter_run: Arc::new(Mutex::new(
                crate::inverter::auto_winter::AutoWinterRun::default(),
            )),
            adaptive_charge_state: Arc::new(Mutex::new(AdaptiveChargeState::default())),
            adaptive_charge_saved: Arc::new(Mutex::new(
                crate::settings::Settings::load().adaptive_charge_saved_limit,
            )),
            load_limiter_config: Arc::new(Mutex::new(LoadLimiterConfig::default())),
            load_limiter_state: Arc::new(Mutex::new(LoadLimiterState::default())),
            load_limiter_saved: Arc::new(Mutex::new(None)),
            temperature_limiter_config: Arc::new(Mutex::new(TemperatureLimiterConfig::default())),
            temperature_limiter_state: Arc::new(Mutex::new(TemperatureLimiterState::default())),
            dispatch_hold_state: Arc::new(Mutex::new(DispatchHoldState::default())),
            dispatch_hold_retry: Arc::new(Mutex::new(DispatchHoldRetry::default())),
            native_pause_retry: Arc::new(Mutex::new(Default::default())),
            manual_pause: Arc::new(Mutex::new(false)),
            native_pause_hold: Arc::new(Mutex::new(None)),
            dispatch_charge: Arc::new(Mutex::new(Default::default())),
            plan_rate: Arc::new(Mutex::new(Default::default())),
            calibration_run: Arc::new(Mutex::new(None)),
            charge_cap: Arc::new(Mutex::new(Default::default())),
            full_charge_check: Arc::new(Mutex::new(Default::default())),
            schedule_watch: Arc::new(Mutex::new(Default::default())),
            car_session: Arc::new(Mutex::new(Default::default())),
            export_session: Arc::new(Mutex::new(Default::default())),
            discharge_floor_config: Arc::new(Mutex::new({
                let s = crate::settings::Settings::load();
                DischargeFloorConfig {
                    enabled: s.discharge_floor_enabled,
                    floor_soc: s.discharge_floor_soc,
                }
            })),
            discharge_floor_state: Arc::new(Mutex::new(
                crate::settings::Settings::load()
                    .discharge_floor_saved_reserve
                    .map(|saved_reserve| DischargeFloorState::HeldFromRestart { saved_reserve })
                    .unwrap_or_default(),
            )),
            timed_export_state: Arc::new(Mutex::new({
                let settings = crate::settings::Settings::load();
                if settings.timed_export_stop_pending {
                    // CODE_REVIEW.md BLOCKER: a Stop/Eco-family route
                    // disabled the schedule but the process exited before the
                    // disarm was confirmed by readback. Resume the exit
                    // (`Exiting`) instead of booting `Off`, where the still-
                    // populated physical slots would be misread as another
                    // controller's schedule and the armed registers would
                    // never be repaired.
                    tracing::warn!(
                        "Timed Export: restart with a stop/exit still pending — resuming the disarm"
                    );
                    crate::inverter::state_machines::TimedExportState::Exiting {
                        polls_waiting: 0,
                        retries: 0,
                    }
                } else {
                    crate::inverter::state_machines::TimedExportState::default()
                }
            })),
            timed_export_rearm: Arc::new(Mutex::new(
                crate::inverter::state_machines::TimedExportRearmDetector::default(),
            )),
            timed_export_rearm_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            export_clash: Arc::new(Mutex::new(
                crate::inverter::export_clash::ExportClashMemory::default(),
            )),
            timed_export_config: Arc::new(Mutex::new({
                let settings = crate::settings::Settings::load();
                crate::inverter::state_machines::TimedExportConfig {
                    schedule_enabled: settings.timed_export_schedule_enabled,
                    slots: settings.timed_export_slots,
                    device_rearm_confirmed: settings.timed_export_slots_require_clear,
                    stop_pending: settings.timed_export_stop_pending,
                    floor_ended_slot: None,
                }
            })),
            timed_export_stop_pending: Arc::new(std::sync::atomic::AtomicBool::new(
                crate::settings::Settings::load().timed_export_stop_pending,
            )),
            cosy_alerted_slot: Arc::new(Mutex::new(None)),
            cosy_alert_retry: Arc::new(
                Mutex::new(crate::inverter::cosy::AlertRetryGate::default()),
            ),
            cosy_active: Arc::new(Mutex::new(
                crate::settings::Settings::load().cosy_active_persisted,
            )),
            cached_agile_prices: Arc::new(Mutex::new(Vec::new())),
            alert_config: Arc::new(Mutex::new(crate::settings::Settings::load().alerts_config)),
            alert_debounce: Arc::new(Mutex::new(crate::alerts::AlertDebounce::new())),
            last_report_date: Arc::new(Mutex::new(None)),
            battery_health_alerts: Arc::new(Mutex::new(Default::default())),
            forecast_plan_refresh_date: Arc::new(Mutex::new(None)),
            forecast_plan_refresh_warned: Arc::new(Mutex::new(None)),
            forecast_plan_apply_date: Arc::new(Mutex::new(None)),
            forecast_plan_snapshot_date: Arc::new(Mutex::new(None)),
            forecast_plan_refresh_window: Arc::new(Mutex::new(None)),
            forecast_plan_apply_window: Arc::new(Mutex::new(None)),
            forecast_plan_snapshot_window: Arc::new(Mutex::new(None)),
            forecast_plan_cycle: Arc::new(Mutex::new(None)),
            plan_outcome: Arc::new(Mutex::new(Default::default())),
            battery_runtime: Arc::new(Mutex::new(None)),
            forecast_plan_apply_warned: Arc::new(Mutex::new(None)),
            latest_evc: Arc::new(Mutex::new(None)),
            evc_reachability: Arc::new(Mutex::new(crate::evc::EvcReachability::default())),
            evc_session_latch: Arc::new(Mutex::new(crate::evc::SessionLatch::default())),
            evc_power_minute: Arc::new(Mutex::new(Default::default())),
            connected_since: Arc::new(std::sync::Mutex::new(None)),
            connect_failures: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            reconnect_request: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            e2e_admin: std::sync::atomic::AtomicBool::new(false),
            health: Arc::new(crate::health::HealthMarks::with_features_on(
                std::time::Instant::now(),
                &crate::server::health::features_on(&crate::settings::Settings::load()),
            )),
            weather: Arc::new(Mutex::new(crate::weather::WeatherState {
                config: crate::settings::Settings::load().weather_config,
                ..Default::default()
            })),
            weather_backfill_lock: Arc::new(Mutex::new(())),
            carbon: Arc::new(Mutex::new(crate::carbon::CarbonCache::default())),
            octopus: Arc::new(Mutex::new(crate::octopus::OctopusState::default())),
            octopus_sessions: Arc::new(Mutex::new(
                crate::octopus_sessions::SessionsState::default(),
            )),
            octopus_sessions_wake: Arc::new(tokio::sync::Notify::new()),
            octopus_dispatches: Arc::new(Mutex::new(
                crate::octopus_dispatches::DispatchesState::default(),
            )),
            octopus_dispatches_wake: Arc::new(tokio::sync::Notify::new()),
            octopus_dispatches_display: Arc::new(Mutex::new(
                crate::octopus_dispatches::DispatchesState::default(),
            )),
            export_once_backoff: Arc::new(Mutex::new(std::collections::HashMap::new())),
            timed_export_floor: Arc::new(Mutex::new(Default::default())),
            update: Arc::new(Mutex::new(crate::update::UpdateState::default())),
            backup: Arc::new(Mutex::new(crate::backup::BackupState::default())),
            rates_job: Arc::new(Mutex::new(crate::rates_job::RatesJobState::default())),
            served_dir: Arc::new(std::sync::Mutex::new(None)),
        }
    }
}

// ---------------------------------------------------------------------------
// Poll-cycle decision helpers
// ---------------------------------------------------------------------------

pub(crate) fn valid_lv_battery_response(data: &[u16]) -> bool {
    let soc = data.get(100 - 60).copied().unwrap_or(0);
    // SOC 0 is a valid BMS reading at the battery cutoff; the BMS identity
    // and voltage/capacity checks below distinguish an absent module.
    (0..=100).contains(&soc) && validate_battery_bms(data)
}

/// Feed one battery BMS-read outcome into the alert debounce and fire the
/// connection-lost / connection-restored notifications at the right
/// transitions (issue #272).
///
/// `read_ok` is the outcome of this cycle's BMS read for the battery at
/// `slave_addr` (`battery_number` is 1-based, for the notification text).
/// The debounce requires `BATTERY_CONNECTION_LOST_CONFIRM_CYCLES`
/// consecutive failures before the lost-notification fires, and the
/// restored-notification fires on the first successful read after a
/// confirmed loss.
pub(crate) async fn track_battery_conn(
    state: &Arc<AppState>,
    battery_number: usize,
    slave_addr: u8,
    read_ok: bool,
) {
    let (lost, restored) = {
        let mut debounce = state.alert_debounce.lock().await;
        let was_confirmed = debounce.battery_connection_lost_confirmed(slave_addr);
        let confirmed_now = debounce.confirm_battery_connection_lost(slave_addr, read_ok);
        (confirmed_now && !was_confirmed, was_confirmed && read_ok)
    };
    if lost {
        tracing::warn!(
            "Battery #{battery_number} (0x{slave_addr:02X}) not responding for \
             {} consecutive cycles — connection lost",
            crate::alerts::BATTERY_CONNECTION_LOST_CONFIRM_CYCLES,
        );
        crate::alerts::send_battery_connection_lost_notification(state, battery_number, slave_addr)
            .await;
    }
    if restored {
        tracing::info!(
            "Battery #{battery_number} (0x{slave_addr:02X}) responding again — \
             connection restored",
        );
        crate::alerts::send_battery_connection_restored_notification(
            state,
            battery_number,
            slave_addr,
        )
        .await;
    }
}

/// Whether the first successful model-detection poll should immediately
/// re-poll with the model-specific configuration.
///
/// Triggers a re-poll when the detected model needs a different operational
/// slave address, requests extra poll blocks (AC config / extended slots /
/// three-phase config), or needs gateway-specific input blocks. Without this,
/// model-specific registers can lag a full poll interval behind detection.
fn should_repoll_after_model_detection(device_type: DeviceType, current_slave: u8) -> bool {
    device_type.preferred_read_slave_address() != current_slave
        || !device_type.extra_poll_blocks().is_empty()
        || device_type.needs_gateway_input_blocks()
}

/// Whether the persisted serial looks like a GivEnergy Gateway.
///
/// Gateway serials start with the "GW" prefix (e.g. `GW2529A127`). When the
/// user has saved a Gateway serial, we know the device is a Gateway before
/// the first poll — the model is encoded in the hardware identifier, not
/// just in the firmware registers. Letting the runtime know up front lets
/// it skip the wide-scan `STANDARD_POLL_BLOCKS` (IR 0-59 + IR 180-183 are
/// unmapped on the Gateway) and use the lean HR-only set from cycle 1,
/// saving ~300 ms and one round of timeout exposure on every Gateway
/// startup.
fn device_type_from_serial(serial: &str) -> Option<DeviceType> {
    let trimmed = serial.trim();
    if trimmed.len() >= 2 && trimmed[..2].eq_ignore_ascii_case("GW") {
        Some(DeviceType::Gateway)
    } else {
        None
    }
}

/// Standard block set to use for the warmup read after a fresh TCP connect.
/// Falls back to the full `STANDARD_POLL_BLOCKS` when no prefill is
/// available (empty serial, or a serial that doesn't match a known prefix).
fn warmup_blocks_for(
    prefilled: Option<&DeviceType>,
) -> &'static [crate::modbus::registers::RegisterBlock] {
    use crate::modbus::client::preview_standard_blocks;
    preview_standard_blocks(None, prefilled)
}

/// Consecutive failed pause probes after which the poll loop backs off
/// (GivTCP's `EXTRA_READ_MAX_FAILURES`): the inverter probably doesn't answer
/// the read, and each try waits out a timeout.
pub(crate) const PAUSE_PROBE_MAX_FAILURES: u8 = 3;
/// Polls skipped between tries once the probe has backed off (about five
/// minutes at the usual interval). It never stops for good: a busy dongle
/// recovers, and the charge cap can only release a pause it has read back.
pub(crate) const PAUSE_PROBE_BACKOFF_CYCLES: u16 = 30;

/// How the out-of-band HR 318 pause probe paces itself on one connection.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PauseProbe {
    failures: u8,
    skipped: u16,
}

impl PauseProbe {
    /// Whether to read this poll. Each call while backed off counts as a
    /// skipped poll, and the one after the back-off is due.
    pub(crate) fn due(&mut self) -> bool {
        if self.failures < PAUSE_PROBE_MAX_FAILURES {
            return true;
        }
        if self.skipped >= PAUSE_PROBE_BACKOFF_CYCLES {
            self.skipped = 0;
            return true;
        }
        self.skipped += 1;
        false
    }

    pub(crate) fn succeeded(&mut self) {
        *self = Self::default();
    }

    /// Whether reads have failed enough in a row that the probe has backed
    /// off: the pause can't be read back, until a retry succeeds.
    pub(crate) fn backed_off(&self) -> bool {
        self.failures >= PAUSE_PROBE_MAX_FAILURES
    }

    /// Records a failed read; true when this one started the back-off.
    pub(crate) fn failed(&mut self) -> bool {
        self.failures = self.failures.saturating_add(1);
        self.failures == PAUSE_PROBE_MAX_FAILURES
    }
}

/// How many registers from HR 318 the out-of-band pause probe reads for this
/// snapshot's model, or `None` when it has nothing to read.
///
/// It runs for models that support the pause but don't poll the HR 300-359
/// AC-config block that would otherwise carry it: the Gen2, the Gen3 and the
/// HV Gen3 / AIO Hybrid (issue #432) read the window (3 registers), the Gen1
/// reads the mode alone because it rejects a read that includes HR 319-320
/// (issue #433). The read is best-effort: [`PauseProbe`] paces it.
fn pause_probe_count(snapshot: &InverterSnapshot) -> Option<u16> {
    use crate::inverter::model::PauseRegisterSupport;
    if snapshot.device_type.polls_ac_config_block() {
        return None;
    }
    let arm_fw = snapshot.firmware_version.parse::<u16>().unwrap_or(0);
    match snapshot.device_type.pause_register_support(arm_fw) {
        PauseRegisterSupport::ModeAndWindow => Some(3),
        PauseRegisterSupport::ModeOnly => Some(1),
        PauseRegisterSupport::Unsupported => None,
    }
}

/// Flag the pause unreadable on the models that read it from the HR 300-359
/// AC-config block (issue #433) once that block has missed
/// [`PAUSE_PROBE_MAX_FAILURES`] polls in a row: the pause shown is then the
/// one carried forward from the last good read. `reads` counts the run (the
/// probe's own counter, without its pacing: the block is read every poll) and
/// is cleared by a good read. Models that take the pause from the out-of-band
/// probe, or have no pause, keep the flag as it is and end the run.
fn track_ac_config_pause_read(
    reads: &mut PauseProbe,
    snapshot: &mut InverterSnapshot,
    present: bool,
) {
    let arm_fw = snapshot.firmware_version.parse::<u16>().unwrap_or(0);
    if !snapshot.device_type.polls_ac_config_block()
        || !snapshot.device_type.supports_pause_mode(arm_fw)
    {
        reads.succeeded();
        return;
    }
    if present {
        reads.succeeded();
    } else if reads.failed() {
        tracing::warn!(
            "AC-config block (HR 300-359) missed {PAUSE_PROBE_MAX_FAILURES} polls in a row - the battery pause shown is the last one read"
        );
    }
    snapshot.battery_pause_read_failing = reads.backed_off();
}

/// Keep the last known pause mode and window on a snapshot whose pause probe
/// didn't produce a reading (failed, or backed off). Only the displayed
/// fields: the raw read-back stays unset, so nothing that needs a fresh read
/// (the charge cap, the authenticated pause API) acts on a stale one.
fn carry_forward_pause_display(snapshot: &mut InverterSnapshot, prev: &InverterSnapshot) {
    snapshot.battery_pause_mode = prev.battery_pause_mode;
    snapshot.battery_pause_slot = prev.battery_pause_slot.clone();
}

fn merge_external_meters(
    decoded_meters: Vec<crate::inverter::model::MeterData>,
    detected_addresses: &[u8],
    cached_external_meters: &std::collections::BTreeMap<u8, crate::inverter::model::MeterData>,
) -> Vec<crate::inverter::model::MeterData> {
    let mut merged = Vec::with_capacity(decoded_meters.len() + detected_addresses.len());
    let mut seen_addresses = std::collections::BTreeSet::new();

    // Keep all decoder-produced meters, except an address that is also known
    // to be an external meter. The cached external value is authoritative for
    // that address and is added below, whether this cycle's read succeeded or
    // was carried forward after a transient failure.
    for meter in decoded_meters {
        if detected_addresses.contains(&meter.address) {
            continue;
        }
        if seen_addresses.insert(meter.address) {
            merged.push(meter);
        }
    }

    for &address in detected_addresses {
        if let Some(meter) = cached_external_meters.get(&address) {
            if seen_addresses.insert(address) {
                merged.push(meter.clone());
            }
        }
    }

    merged
}

pub(crate) fn record_external_meter_failure(
    failures: &mut std::collections::BTreeMap<u8, u8>,
    cached: &mut std::collections::BTreeMap<u8, crate::inverter::model::MeterData>,
    address: u8,
) {
    let count = failures.entry(address).or_insert(0);
    *count = count.saturating_add(1);
    if *count >= METER_MAX_RETRIES {
        cached.remove(&address);
    }
}

/// Failed reads in a row before a meter's cached reading is dropped. The
/// meter then counts as missing again and discovery looks for it
/// (`MeterDiscovery`, issue #473).
const METER_MAX_RETRIES: u8 = 10;

/// Whether this model can carry an external CT clamp meter at all. Unknown
/// models wait for identification. Three-phase models use their built-in
/// grid CT (IR 1079-1082). Batteryless devices (Gateway / EMS / PvInverter)
/// have their own built-in meter (the Gateway's IR 1609) or no battery bus to
/// instrument. The HV Gen3 (0x81xx) and the AIO Hybrid (0x82xx) are
/// physically single-phase (issue #432) and can have an external EM115/CT
/// meter like any other single-phase inverter.
fn external_meters_possible(device_type: Option<DeviceType>) -> bool {
    device_type.is_some_and(|dt| !dt.needs_three_phase_input_blocks() && !dt.is_batteryless())
}

/// Whether to probe for HV battery BCU stacks (0xA0 / 0x70+) on this cycle.
///
/// Only HV-capable device types use the BCU/BMU protocol; LV models answer at
/// 0x32 instead. The probe runs once after model detection, then the per-cycle
/// BCU cluster reads take over.
const HV_PROBE_RETRY_INTERVAL_CYCLES: u8 = 5;

/// BCU device addresses are defined as 0x70–0x8F by the reference protocol.
/// Never let a corrupt BMS count make us probe outside that supported range.
pub(crate) const HV_MAX_BCU_COUNT: u16 = 0x8F - 0x70 + 1;

/// Physical BCU addresses are contiguous from 0x70. A short run of absent
/// stacks therefore ends discovery early when a corrupt count overstates the
/// number of stacks, while still allowing normal multi-stack systems through.
const HV_MAX_CONSECUTIVE_MISSING_BCU_PROBES: u8 = 3;

pub(crate) fn hv_bcu_probe_offsets(raw_count: u16) -> Vec<u8> {
    (0..raw_count.min(HV_MAX_BCU_COUNT))
        .map(|offset| offset as u8)
        .collect()
}

pub(crate) fn hv_bcu_probe_should_stop(consecutive_missing: u8) -> bool {
    consecutive_missing >= HV_MAX_CONSECUTIVE_MISSING_BCU_PROBES
}

pub(crate) fn should_probe_hv_stacks(
    known_device_type: Option<DeviceType>,
    hv_probe_done: bool,
    hv_probe_attempted: bool,
    cycles_since_last_probe: u8,
) -> bool {
    known_device_type
        .map(|dt| {
            !hv_probe_done
                && dt.uses_hv_battery()
                && (!hv_probe_attempted
                    || cycles_since_last_probe >= HV_PROBE_RETRY_INTERVAL_CYCLES)
        })
        .unwrap_or(false)
}

/// Convert one HV discovery result into the existing one-shot completion flag.
/// Kept separate so retry semantics can be pinned by a focused unit test.
pub(crate) fn hv_probe_completed(detected_stacks: &[(u8, u8)]) -> bool {
    !detected_stacks.is_empty()
}

/// Restore the confirmed model identity after decoding a later poll.
///
/// HR(0) is subject to the same dongle corruption as any other register. For
/// 0x81xx inverters the final DTC digit selects the 6/8/10 kW limits, so merely
/// locking the coarse `DeviceType` is not enough: a corrupt DTC would silently
/// fall back to the 6 kW family defaults and could make valid telemetry fail
/// sanitization. Preserve the confirmed code and re-derive those limits.
fn lock_snapshot_device_identity(
    snapshot: &mut InverterSnapshot,
    known_device_type: DeviceType,
    known_device_type_code: &str,
) {
    snapshot.device_type = known_device_type;
    snapshot.device_type_display = known_device_type.display_name().to_string();
    snapshot.device_type_code = known_device_type_code.to_string();
    // The slots published follow the settled model, not this frame's HR 0
    // and HR 21 (issue #519).
    snapshot.publish_used_slots();
    // So does HR 114: the Battery Cutoff only where it is one (#540).
    if !known_device_type.reads_battery_cutoff() {
        snapshot.battery_cutoff = None;
    }

    if known_device_type == DeviceType::HybridHvGen3 {
        let raw_dtc = u16::from_str_radix(known_device_type_code, 16).unwrap_or(0);
        snapshot.max_ac_power_w =
            DeviceType::max_ac_power_for_dtc(raw_dtc, known_device_type.max_ac_power_w());
        let hardware_limit = DeviceType::max_battery_power_for_dtc(
            raw_dtc,
            snapshot.firmware_version.parse().unwrap_or(0),
            known_device_type.max_battery_power_w(),
        );
        let capacity_limit = (snapshot.battery_capacity_kwh * 500.0) as u32;
        snapshot.max_battery_power_w = if capacity_limit > 0 {
            hardware_limit.min(capacity_limit)
        } else {
            hardware_limit
        };
    }
}
/// What one poll's decoded HR(0)/ARM firmware says about the model, compared
/// with what this session has already confirmed. Drives detection logging.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetectionObservation {
    /// First poll that mapped to a real model.
    Identified,
    /// Nothing confirmed yet and the decoded code is unknown (or HR(0) read 0).
    Unidentified { raw_dtc: u16 },
    /// Matches the confirmed model and code.
    Stable,
    /// Decoded type differs from the confirmed one (typically corrupt ARM FW
    /// flipping a 0x20xx hybrid generation). The confirmed type is kept.
    TypeDrift,
    /// Same type, different raw HR(0) code (e.g. the 0x81xx rating digit).
    /// The confirmed code is kept.
    CodeDrift,
}

fn observe_model_detection(
    confirmed: Option<(DeviceType, &str)>,
    decoded_type: DeviceType,
    decoded_code: &str,
) -> DetectionObservation {
    match confirmed {
        None => match decoded_type {
            DeviceType::Unknown(_) => DetectionObservation::Unidentified {
                raw_dtc: u16::from_str_radix(decoded_code, 16).unwrap_or(0),
            },
            _ => DetectionObservation::Identified,
        },
        Some((known_type, _)) if known_type != decoded_type => DetectionObservation::TypeDrift,
        Some((_, known_code)) if !known_code.eq_ignore_ascii_case(decoded_code) => {
            DetectionObservation::CodeDrift
        }
        Some(_) => DetectionObservation::Stable,
    }
}

/// The captured baseline of a bounded force action: when its slot closes and
/// which inverter it describes.
struct ForceBaselineIdentity<'a> {
    slot_end_ms: Option<i64>,
    device_type: DeviceType,
    inverter_serial: &'a str,
}

/// What the poll loop does about a bounded force action whose slot may have
/// closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForceAutoRevertDecision {
    /// No baseline, no slot end, the slot is still open, or a restoration is
    /// already awaiting confirmation (failed attempts are re-queued by
    /// `retry_stalled_force_restorations` after a quiet interval, not here).
    NotDue,
    /// The slot closed but a higher-priority owner holds the discharge-control
    /// domain this cycle.
    DeferredByOwner,
    /// The baseline provably belongs to a different inverter: release it
    /// rather than write it onto hardware it never described.
    ReleaseForeignBaseline,
    /// The baseline's identity cannot be verified this cycle: keep it and try
    /// again on a later one.
    WithholdUnidentifiable,
    /// Write the captured baseline back.
    Restore,
}

/// Decide whether a bounded Force Charge / Force Discharge should now be
/// reverted. The arbiter request is made only once a revert is actually due
/// (it records the request for the rest of the cycle), and its outcome comes
/// before the identity check, exactly as the two auto-revert blocks always did.
fn decide_force_auto_revert(
    baseline: Option<ForceBaselineIdentity<'_>>,
    now_ms: i64,
    restoration_pending: bool,
    arbiter: &mut DischargeControlArbiter,
    snapshot: &InverterSnapshot,
) -> ForceAutoRevertDecision {
    let Some(baseline) = baseline else {
        return ForceAutoRevertDecision::NotDue;
    };
    let expired = baseline.slot_end_ms.is_some_and(|end| now_ms >= end);
    if !expired || restoration_pending {
        return ForceAutoRevertDecision::NotDue;
    }
    if !arbiter.request(DischargeControlOwner::ManualForce) {
        return ForceAutoRevertDecision::DeferredByOwner;
    }
    if force_baseline_matches_inverter(
        Some(snapshot),
        baseline.device_type,
        baseline.inverter_serial,
    ) {
        ForceAutoRevertDecision::Restore
    } else if force_baseline_belongs_to_other_inverter(
        Some(snapshot),
        baseline.device_type,
        baseline.inverter_serial,
    ) {
        ForceAutoRevertDecision::ReleaseForeignBaseline
    } else {
        ForceAutoRevertDecision::WithholdUnidentifiable
    }
}

/// Force Charge auto-revert.
///
/// A bounded external Force Charge also owns a temporary schedule window. Once
/// it closes, restore the captured charge flags, target, mode, and schedule
/// using the same durable ownership/readback path as an explicit Stop.
async fn run_force_charge_auto_revert(
    state: &Arc<AppState>,
    client: &mut ModbusClient,
    snapshot: &InverterSnapshot,
    arbiter: &mut DischargeControlArbiter,
    write_gap: Duration,
) {
    let _force_action_guard = state.force_action_lock.lock().await;
    let now_ms = chrono::Utc::now().timestamp_millis();
    let revert = state.force_charge_revert.lock().await.clone();
    let restoration_pending = state.force_charge_restoration.lock().await.is_some();
    let decision = decide_force_auto_revert(
        revert.as_ref().map(|r| ForceBaselineIdentity {
            slot_end_ms: r.force_charge_slot_end_ms,
            device_type: r.device_type,
            inverter_serial: &r.inverter_serial,
        }),
        now_ms,
        restoration_pending,
        arbiter,
        snapshot,
    );
    let Some(revert) = revert else {
        return;
    };
    match decision {
        ForceAutoRevertDecision::NotDue => {}
        ForceAutoRevertDecision::DeferredByOwner => {
            tracing::debug!(
                owner = ?arbiter.selected_owner(),
                "Force Charge auto-revert deferred by a higher-priority owner"
            );
        }
        ForceAutoRevertDecision::ReleaseForeignBaseline => {
            tracing::warn!(
                captured = %revert.inverter_serial,
                "Force Charge auto-revert withheld: the captured inverter is not connected"
            );
            state.force_charge_revert.lock().await.take();
            if let Err(error) = state.command_ledger.complete_restoration("force_charge") {
                tracing::warn!("Failed to release Force Charge ownership: {error}");
            }
        }
        ForceAutoRevertDecision::WithholdUnidentifiable => {
            tracing::debug!(
                "Force Charge auto-revert withheld: the captured inverter is not identifiable"
            );
        }
        ForceAutoRevertDecision::Restore => {
            *state.force_charge_restoration.lock().await = Some(ForceRestorationRequest {
                requested_at_ms: now_ms,
                device_type: snapshot.device_type,
                inverter_serial: snapshot.inverter_serial.clone(),
                firmware_version: snapshot.firmware_version.clone(),
            });
            if let Err(error) = state
                .command_ledger
                .hold_restoration_ownership("force_charge")
            {
                tracing::warn!("Could not hold Force Charge restoration ownership: {error}");
            }
            let writes =
                crate::server::api::build_force_charge_stop_writes(snapshot.device_type, &revert);
            for write in writes {
                match client.write_register(write.address, write.value).await {
                    Ok(()) => tracing::info!(
                        "Force Charge auto-revert: wrote reg {} = {}",
                        write.address,
                        write.value
                    ),
                    Err(error) => tracing::error!(
                        "Force Charge auto-revert: write reg {} failed: {error}",
                        write.address
                    ),
                }
                tokio::time::sleep(write_gap).await;
            }
        }
    }
}

/// Force Discharge auto-revert (issue #129).
///
/// When Force Discharge is started with a bounded duration
/// (`POST /api/control/force-discharge {"minutes": N}`), the API handler
/// records the slot's end time in
/// `force_discharge_revert.force_discharge_slot_end_ms`. When that time passes
/// the inverter stops discharging (the slot window has closed) but the
/// force-discharge flags remain set: HR 27 = 0 (export), HR 59 = 1
/// (enable_discharge), HR 96 = 0 (charge off), HR 20 = 0 (charge target off).
/// The battery is effectively paused - it won't charge from solar and won't
/// discharge. Without this auto-revert, the user must manually click Eco.
///
/// Each poll cycle checks whether the slot has expired. If so the revert is
/// kept (retaining ownership so a subsequent explicit Stop still retries) and
/// the restoration writes go out over the live Modbus client, as for the
/// explicit Stop button. Only the FIRST attempt is initiated here; failed
/// attempts are re-queued by `retry_stalled_force_restorations` after a quiet
/// interval. Re-initiating every cycle would advance the freshness barrier
/// past every snapshot and confirmation could never succeed.
///
/// Returns the new value for the caller's `discharge_control_may_override_pause`
/// when this step decides it (`Some(false)` when the baseline was withheld or
/// released, `Some(true)` when restoration writes were sent), else `None`.
async fn run_force_discharge_auto_revert(
    state: &Arc<AppState>,
    client: &mut ModbusClient,
    snapshot: &mut InverterSnapshot,
    arbiter: &mut DischargeControlArbiter,
    write_gap: Duration,
) -> Option<bool> {
    let _force_action_guard = state.force_action_lock.lock().await;
    let now_ms = chrono::Local::now().timestamp_millis();
    let revert = state.force_discharge_revert.lock().await.clone();
    let restoration_pending = state.force_discharge_restoration.lock().await.is_some();
    // Ownership is retained until a causally newer snapshot confirms every
    // restoration write, so failed writes retry on a later poll instead of
    // losing the baseline permanently. The identity rule is the explicit
    // Stop's: a provably-foreign baseline is released instead of being written
    // onto hardware it never described; an unverifiable one is withheld.
    let decision = decide_force_auto_revert(
        revert.as_ref().map(|r| ForceBaselineIdentity {
            slot_end_ms: r.force_discharge_slot_end_ms,
            device_type: r.device_type,
            inverter_serial: &r.inverter_serial,
        }),
        now_ms,
        restoration_pending,
        arbiter,
        snapshot,
    );
    let revert = revert?;
    match decision {
        ForceAutoRevertDecision::NotDue => None,
        ForceAutoRevertDecision::DeferredByOwner => {
            tracing::debug!(
                owner = ?arbiter.selected_owner(),
                "Force discharge auto-revert deferred by a higher-priority owner"
            );
            None
        }
        ForceAutoRevertDecision::ReleaseForeignBaseline => {
            tracing::warn!(
                captured = %revert.inverter_serial,
                "Force discharge auto-revert withheld: the captured inverter is not connected"
            );
            state.force_discharge_revert.lock().await.take();
            if let Err(error) = state.command_ledger.complete_restoration("force_discharge") {
                tracing::warn!("Failed to release Force Discharge ownership: {error}");
            }
            Some(false)
        }
        ForceAutoRevertDecision::WithholdUnidentifiable => {
            tracing::debug!(
                "Force discharge auto-revert withheld: the captured inverter is not identifiable"
            );
            Some(false)
        }
        ForceAutoRevertDecision::Restore => {
            *state.force_discharge_restoration.lock().await = Some(ForceRestorationRequest {
                requested_at_ms: now_ms,
                device_type: snapshot.device_type,
                inverter_serial: snapshot.inverter_serial.clone(),
                firmware_version: snapshot.firmware_version.clone(),
            });
            let writes = crate::server::api::build_force_discharge_stop_writes(
                snapshot.device_type,
                &snapshot.firmware_version,
                &revert,
            );
            if writes.is_empty() {
                return None;
            }
            for w in &writes {
                match client.write_register(w.address, w.value).await {
                    Ok(()) => tracing::info!(
                        "Force discharge auto-revert: wrote reg {} = {}",
                        w.address,
                        w.value
                    ),
                    Err(e) => tracing::error!(
                        "Force discharge auto-revert: write reg {} failed: {e}",
                        w.address
                    ),
                }
                tokio::time::sleep(write_gap).await;
            }
            // Fourth code review #3: later readers this poll (the dispatch
            // hold's capture) must not act on HR 318-320 from before this.
            pause_registers_written_by(snapshot, &writes);
            Some(true)
        }
    }
}

/// Which optional register blocks this cycle actually read. Optional blocks
/// are polled by device type and can individually time out, so the values they
/// feed must be carried forward from the previous snapshot when absent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct OptionalBlocksPresent {
    ac_config: bool,
    extended_slots: bool,
    three_phase_high_config: bool,
    three_phase_config: bool,
    three_phase_fault: bool,
    ems_plant: bool,
    gateway_discharge_detail: bool,
    gateway_serial: bool,
}

impl OptionalBlocksPresent {
    fn from_blocks(blocks: &[crate::modbus::client::BlockRead]) -> Self {
        use crate::modbus::registers as reg;
        let has = |expected: &reg::RegisterBlock| {
            blocks.iter().any(|b| {
                b.block.register_type == expected.register_type
                    && b.block.start == expected.start
                    && b.block.count == expected.count
            })
        };
        Self {
            ac_config: has(&reg::AC_CONFIG_BLOCK),
            extended_slots: has(&reg::EXTENDED_SLOTS_BLOCK),
            three_phase_high_config: has(&reg::THREE_PHASE_HIGH_CONFIG_BLOCK),
            three_phase_config: has(&reg::THREE_PHASE_CONFIG_BLOCK),
            three_phase_fault: has(&reg::THREE_PHASE_INPUT_BLOCK_6),
            ems_plant: has(&reg::EMS_PLANT_HOLDING_BLOCK),
            gateway_discharge_detail: has(&reg::GATEWAY_INPUT_BLOCK_3),
            gateway_serial: has(&reg::GATEWAY_INPUT_BLOCK_5),
        }
    }
}

/// The 60-register blocks that match the dongle memory-leak fingerprint (the
/// dongle served its own TCP memory instead of register values).
fn suspicious_blocks(
    blocks: &[crate::modbus::client::BlockRead],
) -> impl Iterator<Item = &crate::modbus::client::BlockRead> {
    blocks
        .iter()
        .filter(|b| b.block.start % 60 == 0 && b.block.count == 60 && is_block_suspicious(&b.data))
}

/// Keep the previous values for everything an absent optional block would have
/// supplied, so a single skipped read does not flash zeros in the UI.
fn carry_forward_absent_blocks(
    snapshot: &mut InverterSnapshot,
    prev: Option<&InverterSnapshot>,
    present: &OptionalBlocksPresent,
) {
    let _ = carry_forward_optional_block_values(
        snapshot,
        prev,
        present.ac_config,
        present.extended_slots,
        present.three_phase_config,
        present.ems_plant,
    );
    let _ = carry_forward_three_phase_high_config_values(
        snapshot,
        prev,
        present.three_phase_high_config,
    );
    let _ = carry_forward_three_phase_fault_block_values(snapshot, prev, present.three_phase_fault);
    // Whatever came back from the previous poll answers to this poll's
    // layout (a Gateway's AIO count can change between them), issue #519.
    snapshot.publish_used_slots();
    if snapshot.device_type == DeviceType::Gateway {
        if let Some(p) = prev {
            if !present.gateway_discharge_detail {
                snapshot.per_aio_discharge_today_kwh = p.per_aio_discharge_today_kwh;
            }
            if !present.gateway_serial {
                snapshot.per_aio_serial = p.per_aio_serial.clone();
            }
        }
    }
}

/// What the poll loop should do about the model once it has been identified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ModelDetectionPlan {
    /// Read slave address the detected model operates on.
    preferred_slave: u8,
    /// That differs from the address currently in use.
    slave_changed: bool,
    /// Re-poll straight away with the model-specific blocks.
    should_repoll: bool,
    /// Three-phase models read 15+ blocks per cycle and need a longer
    /// inter-request delay so the dongle's slow processor keeps up.
    longer_inter_request_delay: bool,
    /// The model polls at least one optional block on a fast cycle.
    has_model_specific_blocks: bool,
}

fn plan_model_detection(device_type: DeviceType, current_slave: u8) -> ModelDetectionPlan {
    let preferred_slave = device_type.preferred_read_slave_address();
    ModelDetectionPlan {
        preferred_slave,
        slave_changed: preferred_slave != current_slave,
        should_repoll: should_repoll_after_model_detection(device_type, current_slave),
        longer_inter_request_delay: device_type.needs_three_phase_input_blocks(),
        has_model_specific_blocks: !crate::modbus::client::preview_model_specific_blocks(
            &device_type,
            GatewayPollScope::Fast,
        )
        .is_empty(),
    }
}

/// Whether [`ModelIdentity::identify`] wants the cycle repeated at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdentifyOutcome {
    /// The model was just identified and needs a different slave address or
    /// extra blocks: re-read immediately rather than a full interval later.
    RepollNow,
    Continue,
}

/// The model this session has confirmed, and what has already been reported
/// about it. Per connection: a reconnect starts from scratch.
#[derive(Debug, Default)]
struct ModelIdentity {
    device_type: Option<DeviceType>,
    /// Raw HR(0) code (hex) the model was confirmed from. The exact 0x81xx
    /// code carries the 6/8/10 kW rating, so it is locked along with the type.
    code: Option<String>,
    /// Unidentified HR(0) values already reported, so a persistently unknown
    /// model - or one that flaps between codes - logs once per value rather
    /// than on every poll or transition.
    reported_unidentified: std::collections::BTreeSet<u16>,
    /// Whether the firmware ignores Minimum SOC (#540, #541), decided from
    /// the frame the model was confirmed from, like the model itself, so one
    /// corrupt HR 21 can't flip it.
    ignores_minimum_soc: bool,
}

impl ModelIdentity {
    /// Confirmed type and code, once both are known.
    fn confirmed(&self) -> Option<(DeviceType, &str)> {
        self.device_type.zip(self.code.as_deref())
    }

    /// Run once per decoded cycle: log what detection saw, confirm a newly
    /// identified model (switching slave address / delay on `client` as the
    /// model needs), and lock the snapshot to the confirmed type so a corrupt
    /// register can't flip the displayed model on a later poll.
    fn identify(
        &mut self,
        snapshot: &mut InverterSnapshot,
        client: &mut ModbusClient,
    ) -> IdentifyOutcome {
        let observation = observe_model_detection(
            self.confirmed(),
            snapshot.device_type,
            &snapshot.device_type_code,
        );
        let observed_dtc = u16::from_str_radix(&snapshot.device_type_code, 16).unwrap_or(0);
        let observed_arm_fw: u16 = snapshot.firmware_version.parse().unwrap_or(0);
        match observation {
            DetectionObservation::Identified => {
                let trace = DeviceType::detection_trace(observed_dtc, observed_arm_fw);
                tracing::info!(
                    raw_dtc = %format_args!("{:#06X}", trace.raw_dtc),
                    firmware = %snapshot.firmware_version,
                    dsp_fw = %snapshot.dsp_firmware_version,
                    serial = %snapshot.inverter_serial,
                    matched = ?trace.matched,
                    base_type = ?trace.base,
                    arm_refinement_applicable = trace.arm_refinement_applicable,
                    refined_type = ?trace.refined,
                    slave = client.slave_address(),
                    "Model detection: HR(0)/ARM firmware decoded"
                );
                if trace.matched == crate::inverter::model::DtcMatch::PrefixFallback {
                    tracing::warn!(
                        raw_dtc = %format_args!("{:#06X}", trace.raw_dtc),
                        device_type = ?trace.refined,
                        "Model detection: HR(0) is not a known code - classified by family prefix only"
                    );
                }
                self.ignores_minimum_soc = snapshot.firmware_ignores_minimum_soc();
                snapshot.ignores_minimum_soc = self.ignores_minimum_soc;
                snapshot.supports_battery_cutoff = snapshot.device_type.reads_battery_cutoff();
                return self.confirm(snapshot, client);
            }
            DetectionObservation::Unidentified { raw_dtc } => {
                if self.reported_unidentified.insert(raw_dtc) {
                    if raw_dtc == 0 {
                        tracing::debug!(
                            slave = client.slave_address(),
                            "Model detection: HR(0) read as 0x0000 (empty or failed read) - model not identified yet"
                        );
                    } else {
                        tracing::warn!(
                            raw_dtc = %format_args!("{:#06X}", raw_dtc),
                            firmware = %snapshot.firmware_version,
                            serial = %snapshot.inverter_serial,
                            slave = client.slave_address(),
                            "Model detection: unrecognised HR(0) device type code - model-aware polling stays off (corrupt read, or an unsupported product)"
                        );
                    }
                }
            }
            DetectionObservation::TypeDrift => {
                tracing::debug!(
                    confirmed = ?self.device_type,
                    confirmed_code = ?self.code,
                    decoded = ?snapshot.device_type,
                    raw_dtc = %format_args!("{:#06X}", observed_dtc),
                    arm_fw = observed_arm_fw,
                    "Model detection: decoded type differs from confirmed model - keeping confirmed value"
                );
            }
            DetectionObservation::CodeDrift => {
                tracing::debug!(
                    confirmed_code = ?self.code,
                    raw_dtc = %format_args!("{:#06X}", observed_dtc),
                    "Model detection: HR(0) code differs from confirmed code - keeping confirmed value"
                );
            }
            DetectionObservation::Stable => {}
        }

        // Lock the device type to prevent dongle register corruption
        // (especially HR(21) arm_firmware_version) from flipping the displayed
        // model on a subsequent poll. Once identified, the snapshot always
        // carries the cached type - the decoder still runs for the raw DTC and
        // firmware string, but the refinement result is ignored in favour of
        // the known-good detection.
        if let Some(cached_type) = self.device_type {
            if snapshot.device_type != cached_type {
                snapshot.device_type = cached_type;
                snapshot.device_type_display = cached_type.display_name().to_string();
            }
        }
        snapshot.ignores_minimum_soc = self.device_type.is_some() && self.ignores_minimum_soc;
        // The Battery Cutoff control follows the settled model (#542).
        snapshot.supports_battery_cutoff = self
            .device_type
            .is_some_and(|device_type| device_type.reads_battery_cutoff());
        IdentifyOutcome::Continue
    }

    /// First poll that mapped to a real model: announce the poll plan, apply
    /// the slave address / delay the model needs, and remember it.
    fn confirm(
        &mut self,
        snapshot: &InverterSnapshot,
        client: &mut ModbusClient,
    ) -> IdentifyOutcome {
        // Name the actual blocks the model-aware poll will read on the next
        // cycle. For a Gateway this is the lean HR-only standard set + the full
        // IR 1600-1859 bank + EMS plant holding; `extra_poll_blocks()` is empty
        // for Gateway (its blocks are added in
        // `model_specific_blocks_in_poll_order`), so the old `extra_blocks=[]`
        // log line misled users into thinking detection hadn't changed the
        // poll plan.
        let standard_blocks_next: Vec<&'static str> =
            crate::modbus::client::preview_standard_blocks(Some(&snapshot.device_type), None)
                .iter()
                .map(|b| b.name)
                .collect();
        let model_specific_blocks_next: Vec<&'static str> =
            crate::modbus::client::preview_model_specific_blocks(
                &snapshot.device_type,
                GatewayPollScope::Detail,
            )
            .iter()
            .map(|b| b.name)
            .collect();
        tracing::info!(
            device_type = ?snapshot.device_type,
            standard_blocks = ?standard_blocks_next,
            model_specific_blocks = ?model_specific_blocks_next,
            "Device model identified - enabling model-aware polling"
        );

        let plan = plan_model_detection(snapshot.device_type, client.slave_address());
        if plan.slave_changed {
            tracing::info!(
                from = client.slave_address(),
                to = plan.preferred_slave,
                "Switching operational read slave address for detected model"
            );
            client.set_slave(plan.preferred_slave);
        }
        if plan.longer_inter_request_delay {
            tracing::info!(
                "Three-phase model detected - increasing inter-request delay to {}ms",
                ModbusClient::INTER_REQUEST_DELAY_3PH.as_millis()
            );
            client.set_inter_request_delay(ModbusClient::INTER_REQUEST_DELAY_3PH);
        }

        // A Gateway keeps its own copy of the battery settings (issue #428):
        // from here on the client refuses the writes it wouldn't pass on.
        client.set_write_device(snapshot.device_type);

        self.device_type = Some(snapshot.device_type);
        self.code = Some(snapshot.device_type_code.clone());

        // The first detection poll is intentionally minimal: it discovers the
        // model, then immediately re-polls with the model-specific slave
        // address and optional blocks (AC HR300-359, Gen3 HR240-299, Gateway
        // IR 1600-1859). Without this, model-specific registers can lag a full
        // poll interval behind detection.
        if plan.should_repoll {
            tracing::info!(
                slave_changed = plan.slave_changed,
                has_model_specific_blocks = plan.has_model_specific_blocks,
                "Model-specific poll enabled - re-reading immediately"
            );
            IdentifyOutcome::RepollNow
        } else {
            IdentifyOutcome::Continue
        }
    }
}

/// After this many consecutive cycles whose blocks match the dongle
/// memory-leak fingerprint, the dongle's app processor is assumed stuck and a
/// fresh TCP session is forced.
const MAX_SUSPICIOUS_CYCLES: u8 = 6;

/// Immediate re-reads allowed in a row after sanitized cycles. Past this the
/// loop waits for the interval until a clean cycle resets the count. It sits
/// above the sanitizer's release windows, which accept a reading that stays
/// out of range only after that many sanitized reads in a row, so a real
/// change (an EV load over the soft limit) still shows within seconds.
const MAX_SANITIZED_REPOLLS: u8 = 12;
const _: () = assert!(
    MAX_SANITIZED_REPOLLS > crate::inverter::sanitizer::SUSPECT_RELEASE_THRESHOLD
        && MAX_SANITIZED_REPOLLS > crate::inverter::sanitizer::DELTA_CORRECTION_RELEASE_THRESHOLD
        && MAX_SANITIZED_REPOLLS > crate::inverter::sanitizer::RATE_RELEASE_THRESHOLD
);

/// Consecutive streaks `decide_after_cycle` keeps across one connection.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct CycleStreaks {
    /// Cycles in a row matching the dongle memory-leak fingerprint.
    suspicious: u8,
    /// Immediate re-reads in a row after a sanitized cycle.
    sanitized: u8,
}

/// What one poll cycle produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CycleOutcome {
    /// The read completed (a snapshot was published, or the cycle was
    /// deliberately skipped as fingerprint-suspicious).
    poll_ok: bool,
    /// Sanitization changed the data, so the cycle should be repeated at once.
    sanitized: bool,
    /// The TCP session is dead.
    connection_lost: bool,
    /// A block matched the dongle memory-leak fingerprint; nothing was
    /// decoded or broadcast.
    block_suspicious: bool,
}

impl CycleOutcome {
    const FINGERPRINT: Self = Self {
        poll_ok: true,
        sanitized: true,
        connection_lost: false,
        block_suspicious: true,
    };
    const CONNECTION_LOST: Self = Self {
        poll_ok: false,
        sanitized: false,
        connection_lost: true,
        block_suspicious: false,
    };
    const TRANSIENT_FAILURE: Self = Self {
        poll_ok: false,
        sanitized: false,
        connection_lost: false,
        block_suspicious: false,
    };

    const fn published(sanitized: bool) -> Self {
        Self {
            poll_ok: true,
            sanitized,
            connection_lost: false,
            block_suspicious: false,
        }
    }
}

/// What the poll loop does after a cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CycleStep {
    /// Leave the inner loop and reconnect.
    Reconnect,
    /// A fingerprint cycle: re-read immediately, nothing was published.
    RepollSuspicious,
    /// A transient failure: back off briefly, then try again.
    RetryAfterBackoff,
    /// Sanitization corrected the data: re-read immediately.
    RepollSanitized,
    /// A clean cycle: sleep for the configured interval.
    WaitForInterval,
}

/// Decide what follows a poll cycle, updating the fingerprint streak and the
/// reconnect controller. A fingerprint cycle never decoded real register data,
/// so it must not reset the streak (Review H2: it used to, which made the
/// forced reconnect unreachable).
fn decide_after_cycle(
    outcome: CycleOutcome,
    streaks: &mut CycleStreaks,
    reconnect: &mut ReconnectController,
    now: Instant,
) -> CycleStep {
    if !outcome.poll_ok {
        // A failed poll breaks the flap recovery streak.
        reconnect.note_poll_failed();
        if outcome.connection_lost {
            return CycleStep::Reconnect;
        }
        // Transient timeout: once the sustained-timeout threshold is reached
        // (counted by the controller) disconnect instead of hammering a wedged
        // dongle until the OS sends an RST.
        if reconnect.note_transient_timeout() {
            return CycleStep::Reconnect;
        }
        return CycleStep::RetryAfterBackoff;
    }

    if outcome.block_suspicious {
        streaks.suspicious += 1;
        if streaks.suspicious >= MAX_SUSPICIOUS_CYCLES {
            tracing::warn!(
                suspicious = streaks.suspicious,
                max = MAX_SUSPICIOUS_CYCLES,
                "Persistent fingerprint corruption - forcing reconnect"
            );
            return CycleStep::Reconnect;
        }
        tracing::warn!(
            suspicious = streaks.suspicious,
            max = MAX_SUSPICIOUS_CYCLES,
            "Dongle memory-leak corruption detected - skipping broadcast, re-polling immediately"
        );
        return CycleStep::RepollSuspicious;
    }
    streaks.suspicious = 0;

    // Fresh, sanitized data reached the UI/history. Resets the sustained-timeout
    // streak, marks the session productive, restarts the flap data-starvation
    // clock, and - if a flap is engaged - advances the stand-down count.
    reconnect.note_good_poll(now);

    if !outcome.sanitized {
        streaks.sanitized = 0;
        return CycleStep::WaitForInterval;
    }
    // A register stuck out of range is sanitized on every read, so the
    // immediate re-read is capped: past it, wait for the interval until a
    // clean cycle resets the count, rather than hitting the dongle
    // back-to-back forever.
    if streaks.sanitized >= MAX_SANITIZED_REPOLLS {
        tracing::debug!(
            repolls = streaks.sanitized,
            "Sanitized again - waiting for the interval, not re-reading"
        );
        return CycleStep::WaitForInterval;
    }
    streaks.sanitized += 1;
    CycleStep::RepollSanitized
}

// ---------------------------------------------------------------------------
// Main poll loop
// ---------------------------------------------------------------------------

// Reconnect / back-off helpers (dead_session_backoff, flap_should_engage,
// flap_backoff) and the FLAP_* constants live in `reconnect.rs` alongside
// `ReconnectController`.

/// Gateway detail/config blocks change slowly and have been implicated in
/// overnight dongle stalls. Poll live Gateway telemetry every cycle, but only
/// refresh the slow blocks (per-AIO discharge detail, serials, plant config)
/// every N successful Gateway polls. With the default 60 s refresh interval
/// this is roughly every 10 minutes.
const GATEWAY_DETAIL_POLL_EVERY: u8 = 10;

fn gateway_poll_scope(device_type: Option<DeviceType>, detail_countdown: u8) -> GatewayPollScope {
    if device_type == Some(DeviceType::Gateway) && detail_countdown == 0 {
        GatewayPollScope::Detail
    } else {
        GatewayPollScope::Fast
    }
}

fn next_gateway_detail_countdown(current: u8) -> u8 {
    if current == 0 {
        GATEWAY_DETAIL_POLL_EVERY.saturating_sub(1)
    } else {
        current - 1
    }
}

/// Drain and execute pending write batches against `client`, signalling each
/// batch's outcome to any queued completion channel.
///
/// For each batch the poll loop still attempts *every* write (a transient
/// failure on one register doesn't skip later ones), but only the **first**
/// failing register is captured and reported — it is usually the actionable
/// one. Extracted from `run_poll_loop` so the capture / completion / trailing-
/// sleep logic can be unit-tested directly against a mock TCP server (issue
/// #245) rather than only through the full poll loop.
/// Maximum number of pending write-batches drained per poll cycle.
///
/// Each write is a real ~1.5 s Modbus round-trip (inter-write gap), so a
/// typical batch of a few writes costs several seconds. Capping the drain at
/// 8 batches bounds the poll-cycle write-drain to roughly a minute even when
/// many batches are queued, keeping the snapshot/broadcast cycle alive while
/// still making net progress (untaken batches drain on subsequent cycles).
pub const MAX_WRITE_BATCHES_PER_CYCLE: usize = 8;

/// Per-cycle drain cap for a given inter-write gap. Real dongles pace each
/// write at ~1.5 s, so the cap bounds how long the snapshot/broadcast cycle
/// is frozen while a backlog drains. The E2E simulator answers writes in
/// microseconds (write_pacing_ms below [`FAST_DRAIN_PACING_MS`]), so there
/// is nothing to protect: lifting the cap lets the whole queue drain inside
/// one cycle instead of metering it out one 5 s poll interval at a time.
pub(crate) fn drain_cap_for(inter_write_gap: Duration) -> usize {
    if inter_write_gap < Duration::from_millis(FAST_DRAIN_PACING_MS) {
        usize::MAX
    } else {
        MAX_WRITE_BATCHES_PER_CYCLE
    }
}

/// Inter-write gap below which the connected device is treated as a fast
/// responder (the local simulator) rather than a paced dongle.
pub(crate) const FAST_DRAIN_PACING_MS: u64 = 500;

/// Take at most `cap` batches (the oldest first) out of the pending-writes
/// queue, leaving the rest queued for subsequent poll cycles. Extracted from
/// the poll loop so the per-cycle cap is unit-testable without a full poll
/// loop (the completion channels of untaken batches are simply left queued —
/// their `await_write_outcome` callers keep waiting, which is correct).
#[cfg(test)]
fn take_pending_writes(queue: &mut Vec<PendingWriteBatch>, cap: usize) -> Vec<PendingWriteBatch> {
    if queue.len() <= cap {
        return std::mem::take(queue);
    }
    let remainder = queue.split_off(cap);
    let taken = std::mem::take(queue);
    *queue = remainder;
    taken
}

const PAUSE_RESTORATION_RETRY_DELAY_MS: i64 = 30_000;

/// Whether an identical ManualForce batch is already waiting in the queue.
/// The bounded retry must not append duplicate register writes every quiet
/// interval while a higher-priority owner is deferring them: they would all
/// drain at once when that owner yields.
async fn equivalent_batch_pending(
    state: &Arc<AppState>,
    writes: &[RegisterWrite],
    owner: DischargeControlOwner,
) -> bool {
    let pending = state.pending_writes.lock().await;
    pending.iter().any(|batch| {
        batch.owner == Some(owner)
            && batch.writes.len() == writes.len()
            && batch
                .writes
                .iter()
                .zip(writes.iter())
                .all(|(queued, retry)| {
                    queued.address == retry.address && queued.value == retry.value
                })
    })
}

/// Quiet interval before a failed or interrupted Force restoration attempt
/// is re-queued. Ownership is retained between attempts, so retrying is safe.
const FORCE_RESTORATION_RETRY_DELAY_MS: i64 = 30_000;

/// Whether a captured Force baseline may be applied to the inverter described
/// by `snapshot`.
///
/// A baseline persisted before the identity fields existed is identifiable by
/// its legacy `Unknown` device type plus an empty serial. It is not verifiable,
/// so it may only be migrated by an explicit Stop while a readable current
/// inverter is connected. Automatic retries and readback confirmation must
/// never treat it as a match: doing so could apply or confirm an old baseline
/// on a replacement inverter. A modern baseline must match the connected
/// inverter exactly: writing one unit's captured schedule onto another would
/// mutate hardware the baseline never described, and letting a foreign
/// snapshot confirm it would release ownership while the original action is
/// still in place. Every automatic path that confirms a Force baseline — the
/// bounded retry and exact-readback barrier — must ask this one question so
/// they cannot drift apart.
pub(crate) fn force_baseline_is_legacy(
    captured_device_type: DeviceType,
    captured_serial: &str,
) -> bool {
    captured_serial.is_empty() && matches!(captured_device_type, DeviceType::Unknown(_))
}

pub(crate) fn force_baseline_identity_matches(
    current_device_type: DeviceType,
    current_serial: &str,
    captured_device_type: DeviceType,
    captured_serial: &str,
) -> bool {
    if captured_serial.is_empty() {
        // A legacy baseline has no verifiable owner. It is handled only by an
        // explicit Stop, which first migrates its identity from the current
        // readable snapshot. A modern baseline captured with an unreadable
        // serial is likewise never allowed to match.
        return false;
    }
    // Firmware is deliberately not part of identity: an OTA update changes
    // HR21 (and can even refine the device class), and refusing restoration
    // for it would strand the action permanently. Serial + device class decide
    // which register family the captured baseline describes.
    current_serial == captured_serial
        && (current_device_type == captured_device_type
            || current_device_type.uses_three_phase_schedule_slots()
                == captured_device_type.uses_three_phase_schedule_slots())
}

pub(crate) fn force_baseline_matches_inverter(
    snapshot: Option<&InverterSnapshot>,
    device_type: DeviceType,
    inverter_serial: &str,
) -> bool {
    snapshot.is_some_and(|snapshot| {
        force_baseline_identity_matches(
            snapshot.device_type,
            &snapshot.inverter_serial,
            device_type,
            inverter_serial,
        )
    })
}

/// Whether the baseline provably belongs to a *different* inverter: both sides
/// carry an identity and they disagree. Distinct from "cannot tell" (no
/// snapshot, or an unreadable serial on either side), which must not release
/// ownership because the baseline may still be the right one.
pub(crate) fn force_baseline_belongs_to_other_inverter(
    snapshot: Option<&InverterSnapshot>,
    captured_device_type: DeviceType,
    inverter_serial: &str,
) -> bool {
    if inverter_serial.is_empty() {
        return false;
    }
    // A serial disagreement proves another unit. A same-serial model
    // refinement is safe when it keeps the same control register family; a
    // change between single-phase and three-phase layouts cannot safely apply
    // the captured writes and must release the stranded owner instead of
    // leaving recovery permanently inaccessible.
    snapshot.is_some_and(|snapshot| {
        !snapshot.inverter_serial.is_empty()
            && (snapshot.inverter_serial != inverter_serial
                || snapshot.device_type.uses_three_phase_schedule_slots()
                    != captured_device_type.uses_three_phase_schedule_slots())
    })
}

pub(crate) async fn clear_confirmed_force_restorations(
    state: &Arc<AppState>,
    snapshot: &InverterSnapshot,
) {
    let snapshot_ts_ms = snapshot.timestamp.saturating_mul(1000);
    let _action_guard = state.force_action_lock.lock().await;

    let charge_request = state.force_charge_restoration.lock().await.clone();
    if let Some(request) = charge_request {
        let revert = state.force_charge_revert.lock().await.clone();
        // Serial + device class only: firmware is not identity (an OTA would
        // otherwise block the clear forever while the retry re-queued the same
        // writes every 30 s), matching `force_baseline_matches_inverter`.
        let identity_matches = force_baseline_identity_matches(
            snapshot.device_type,
            &snapshot.inverter_serial,
            request.device_type,
            &request.inverter_serial,
        );
        // The baseline's own identity must match too: after an inverter swap
        // the request and the snapshot can both belong to the new inverter, so
        // a request-only check would release ownership of the old one.
        let baseline_matches = revert.as_ref().is_none_or(|revert| {
            force_baseline_matches_inverter(
                Some(snapshot),
                revert.device_type,
                &revert.inverter_serial,
            )
        });
        if snapshot_ts_ms > request.requested_at_ms
            && identity_matches
            && baseline_matches
            && revert.as_ref().is_some_and(|revert| {
                let writes =
                    crate::server::api::build_force_charge_stop_writes(request.device_type, revert);
                crate::server::api::snapshot_matches_writes(snapshot, &writes)
            })
        {
            if let Err(error) = state.command_ledger.complete_restoration("force_charge") {
                // Keep both in-memory ownership markers so the retry loop can
                // try again when durable completion was only a transient DB
                // failure. Clearing them first would make the inverter
                // unowned in this process while the ledger still owns it.
                tracing::warn!("Failed to clear confirmed Force Charge recovery: {error}");
            } else {
                state.force_charge_revert.lock().await.take();
                state.force_charge_restoration.lock().await.take();
            }
        }
    }

    let discharge_request = state.force_discharge_restoration.lock().await.clone();
    if let Some(request) = discharge_request {
        let revert = state.force_discharge_revert.lock().await.clone();
        // Serial + device class only: firmware is not identity (an OTA would
        // otherwise block the clear forever while the retry re-queued the same
        // writes every 30 s), matching `force_baseline_matches_inverter`.
        let identity_matches = force_baseline_identity_matches(
            snapshot.device_type,
            &snapshot.inverter_serial,
            request.device_type,
            &request.inverter_serial,
        );
        let baseline_matches = revert.as_ref().is_none_or(|revert| {
            force_baseline_matches_inverter(
                Some(snapshot),
                revert.device_type,
                &revert.inverter_serial,
            )
        });
        let restoration_matches = revert.as_ref().map_or(
            // A restart loses the captured baseline, so the stop endpoint
            // records only a safe fallback restoration request. Confirm that
            // fallback from a fresh snapshot showing Eco and a disarmed
            // discharge flag; do not require a nonexistent revert.
            !snapshot.enable_discharge && snapshot.battery_power_mode == 1,
            |revert| {
                let writes = crate::server::api::build_force_discharge_stop_writes(
                    snapshot.device_type,
                    &snapshot.firmware_version,
                    revert,
                );
                !writes.is_empty() && crate::server::api::snapshot_matches_writes(snapshot, &writes)
            },
        );
        if snapshot_ts_ms > request.requested_at_ms
            && identity_matches
            && baseline_matches
            && restoration_matches
        {
            if let Err(error) = state.command_ledger.complete_restoration("force_discharge") {
                // Keep both in-memory ownership markers so a transient ledger
                // failure cannot release control before durable ownership is
                // actually cleared.
                tracing::warn!("Failed to clear confirmed Force Discharge recovery: {error}");
            } else {
                state.force_discharge_revert.lock().await.take();
                state.force_discharge_restoration.lock().await.take();
            }
        }
    }
}

/// Bounded automatic retry for Force restoration writes that were queued
/// fire-and-forget (explicit Stop, or expiry initiated earlier) and then
/// failed or were interrupted. Ownership of the revert is retained between
/// attempts, so re-queueing the exact stop writes is always safe: memory and
/// durable ownership only release when a causally newer snapshot provably
/// matches the baseline. Each attempt advances the freshness barrier, so
/// confirmation always requires evidence from after the latest attempt.
/// Restoration begun before a restart is NOT auto-resumed here: restart
/// hydration restores the revert so an authenticated Stop stays available,
/// but the in-memory restoration trackers start empty (no auto-resume).
async fn retry_stalled_force_restorations(state: &Arc<AppState>) {
    retry_stalled_force_restorations_at(state, chrono::Utc::now().timestamp_millis()).await;
}

async fn retry_stalled_force_restorations_at(state: &Arc<AppState>, now_ms: i64) {
    let _action_guard = state.force_action_lock.lock().await;
    // The retry must obey the same identity rule as an explicit Stop: a stale
    // baseline is never re-queued onto a different inverter.
    let snapshot = state.latest_snapshot.lock().await.clone();
    // A Gateway refuses the restoration writes (issue #428), so a restoration
    // owed there could never be confirmed: don't re-queue it every 30 s.
    if snapshot
        .as_ref()
        .is_some_and(|s| !s.device_type.battery_controls_reach_battery())
    {
        return;
    }

    let charge_request = state.force_charge_restoration.lock().await.clone();
    if let Some(request) = charge_request {
        let due = now_ms
            >= request
                .requested_at_ms
                .saturating_add(FORCE_RESTORATION_RETRY_DELAY_MS);
        let revert = state.force_charge_revert.lock().await.clone();
        match (due, revert) {
            (true, Some(revert))
                if !force_baseline_matches_inverter(
                    snapshot.as_ref(),
                    revert.device_type,
                    &revert.inverter_serial,
                ) =>
            {
                tracing::warn!(
                    captured = %revert.inverter_serial,
                    connected = ?snapshot.as_ref().map(|snapshot| snapshot.inverter_serial.as_str()),
                    "Force Charge restoration retry withheld: the captured inverter is not connected"
                );
            }
            (true, Some(revert)) => {
                let writes = crate::server::api::build_force_charge_stop_writes(
                    request.device_type,
                    &revert,
                );
                // The rollback is still owed: keep the durable row out of the
                // 24 h ownership expiry so a restart can still hydrate it.
                if let Err(error) = state
                    .command_ledger
                    .hold_restoration_ownership("force_charge")
                {
                    tracing::warn!("Could not hold Force Charge restoration ownership: {error}");
                }
                if !writes.is_empty()
                    && equivalent_batch_pending(state, &writes, DischargeControlOwner::ManualForce)
                        .await
                {
                    tracing::debug!(
                        "Force Charge restoration retry skipped: an identical batch is still queued"
                    );
                } else if !writes.is_empty() {
                    *state.force_charge_restoration.lock().await = Some(ForceRestorationRequest {
                        requested_at_ms: now_ms,
                        ..request
                    });
                    tracing::info!(
                        count = writes.len(),
                        "Re-queueing Force Charge restoration writes after a failed attempt"
                    );
                    crate::server::api::queue_writes_with_policy(
                        state,
                        writes,
                        WriteBatchPolicy::FailFast,
                        None,
                        Some(DischargeControlOwner::ManualForce),
                    )
                    .await;
                }
            }
            (true, None) => {
                // Orphaned tracker: the revert was cleared without a
                // confirming snapshot (only the test reset endpoint does
                // this). Drop the tracker so the state stays consistent.
                state.force_charge_restoration.lock().await.take();
            }
            (false, _) => {}
        }
    }

    let discharge_request = state.force_discharge_restoration.lock().await.clone();
    if let Some(request) = discharge_request {
        let due = now_ms
            >= request
                .requested_at_ms
                .saturating_add(FORCE_RESTORATION_RETRY_DELAY_MS);
        let revert = state.force_discharge_revert.lock().await.clone();
        match (due, revert) {
            (true, Some(revert))
                if !force_baseline_matches_inverter(
                    snapshot.as_ref(),
                    revert.device_type,
                    &revert.inverter_serial,
                ) =>
            {
                tracing::warn!(
                    captured = %revert.inverter_serial,
                    connected = ?snapshot.as_ref().map(|snapshot| snapshot.inverter_serial.as_str()),
                    "Force Discharge restoration retry withheld: the captured inverter is not connected"
                );
            }
            (true, Some(revert)) => {
                let writes = snapshot.as_ref().map_or_else(Vec::new, |snapshot| {
                    crate::server::api::build_force_discharge_stop_writes(
                        snapshot.device_type,
                        &snapshot.firmware_version,
                        &revert,
                    )
                });
                if let Err(error) = state
                    .command_ledger
                    .hold_restoration_ownership("force_discharge")
                {
                    tracing::warn!("Could not hold Force Discharge restoration ownership: {error}");
                }
                if !writes.is_empty()
                    && equivalent_batch_pending(state, &writes, DischargeControlOwner::ManualForce)
                        .await
                {
                    tracing::debug!(
                        "Force Discharge restoration retry skipped: an identical batch is still queued"
                    );
                } else if !writes.is_empty() {
                    *state.force_discharge_restoration.lock().await =
                        Some(ForceRestorationRequest {
                            requested_at_ms: now_ms,
                            ..request
                        });
                    tracing::info!(
                        count = writes.len(),
                        "Re-queueing Force Discharge restoration writes after a failed attempt"
                    );
                    crate::server::api::queue_writes_with_policy(
                        state,
                        writes,
                        WriteBatchPolicy::FailFast,
                        None,
                        Some(DischargeControlOwner::ManualForce),
                    )
                    .await;
                }
            }
            (true, None) => {
                state.force_discharge_restoration.lock().await.take();
            }
            (false, _) => {}
        }
    }
}

/// Clear a native pause owner only after a fresh exact raw baseline readback.
async fn clear_confirmed_pause_restoration(state: &Arc<AppState>, snapshot: &InverterSnapshot) {
    let snapshot_ts_ms = snapshot.timestamp.saturating_mul(1000);
    let mut pause = state.pause_mode_revert.lock().await;
    let Some(revert) = pause.as_ref() else { return };
    if revert.restoring
        && revert
            .restoration_requested_at_ms
            .is_some_and(|requested| snapshot_ts_ms > requested)
        && snapshot.battery_pause_mode_raw == Some(revert.battery_pause_mode)
        && (!revert
            .device_type
            .supports_pause_registers(revert.firmware_version.parse::<u16>().unwrap_or(0))
            || (snapshot.battery_pause_slot_start_raw == Some(revert.battery_pause_slot_start)
                && snapshot.battery_pause_slot_end_raw == Some(revert.battery_pause_slot_end)))
        && snapshot.battery_pause_registers_observed_at == Some(snapshot.timestamp)
        && force_baseline_matches_inverter(
            Some(snapshot),
            revert.device_type,
            &revert.inverter_serial,
        )
    {
        if let Some(command_id) = revert.command_id.as_deref() {
            if let Err(error) = state.command_ledger.clear_recovery(command_id) {
                tracing::warn!("Failed to clear confirmed pause recovery: {error}");
                return;
            }
        }
        *pause = None;
        tracing::info!("Native battery pause restoration confirmed by fresh readback");
    }
}

/// Queue expiry restoration once the finite native pause window ends. The
/// owner remains present while writes are dispatched and until readback clears
/// it, preventing automations from racing the restoration. Failed or
/// interrupted attempts are retried after a quiet interval.
async fn expire_native_pause_if_needed(state: &Arc<AppState>, snapshot: &InverterSnapshot) {
    expire_native_pause_if_needed_at(state, snapshot, chrono::Utc::now().timestamp_millis()).await;
}

async fn expire_native_pause_if_needed_at(
    state: &Arc<AppState>,
    snapshot: &InverterSnapshot,
    now_ms: i64,
) {
    let _action_guard = state.force_action_lock.lock().await;
    let baseline = {
        let mut pause = state.pause_mode_revert.lock().await;
        let Some(revert) = pause.as_mut() else { return };
        // This automatic writer is the second path that can apply a captured
        // baseline, so it must obey the same identity rule as the explicit
        // Stop. A provably-foreign baseline is released here (it can never be
        // restored on this hardware, and the stop path may never be called);
        // an unverifiable one is simply withheld until a snapshot identifies
        // the inverter.
        if !force_baseline_matches_inverter(
            Some(snapshot),
            revert.device_type,
            &revert.inverter_serial,
        ) {
            if force_baseline_belongs_to_other_inverter(
                Some(snapshot),
                revert.device_type,
                &revert.inverter_serial,
            ) {
                let stale = pause.take();
                drop(pause);
                if let Some(stale) = stale {
                    tracing::warn!(
                        captured = %stale.inverter_serial,
                        "Native pause baseline belongs to a different inverter; releasing stale ownership"
                    );
                    if let Some(command_id) = stale.command_id.as_deref() {
                        if let Err(error) = state.command_ledger.clear_recovery(command_id) {
                            tracing::warn!("Failed to release pause ownership: {error}");
                        }
                    }
                }
            } else {
                tracing::debug!(
                    "Native pause restoration withheld: the captured inverter is not identifiable"
                );
            }
            return;
        }
        // Same-serial model refinement is normally safe for the shared
        // control register family, but a mode-only pause baseline is more
        // specific: AC3 Mk2 does not have confirmed HR318 support. Do not
        // derive a mode-only restoration from the captured AC3 model when the
        // current snapshot cannot safely accept HR318. Likewise, a current
        // model must retain full-window support before receiving HR319/320.
        let baseline_needs_window = revert
            .device_type
            .supports_pause_registers(revert.firmware_version.parse::<u16>().unwrap_or(0));
        let current_supports_baseline = if baseline_needs_window {
            snapshot
                .device_type
                .supports_pause_registers(snapshot.firmware_version.parse::<u16>().unwrap_or(0))
        } else {
            snapshot
                .device_type
                .supports_pause_mode(snapshot.firmware_version.parse::<u16>().unwrap_or(0))
        };
        if !current_supports_baseline {
            tracing::warn!(
                captured = ?revert.device_type,
                current = ?snapshot.device_type,
                "Native pause restoration withheld: current inverter lacks the captured pause capability"
            );
            return;
        }
        if (!revert.restoring && now_ms < revert.expires_at_ms)
            || (revert.restoring
                && !revert.restoration_requested_at_ms.is_none_or(|requested| {
                    now_ms >= requested.saturating_add(PAUSE_RESTORATION_RETRY_DELAY_MS)
                }))
        {
            return;
        }
        revert.restoring = true;
        revert.restoration_requested_at_ms = Some(now_ms);
        revert.clone()
    };
    if let Some(command_id) = baseline.command_id.as_deref() {
        if let Ok(recovery) = serde_json::to_string(&baseline) {
            if let Err(error) = state.command_ledger.record_recovery(command_id, &recovery) {
                tracing::warn!("Failed to persist pause restoration attempt: {error}");
            }
        }
        // The rollback is still owed: keep the durable row out of the 24 h
        // ownership expiry so a restart can still hydrate it.
        if let Err(error) = state.command_ledger.mark_recovery_pending(command_id) {
            tracing::warn!("Could not hold pause restoration ownership: {error}");
        }
    }
    let writes = crate::server::api::build_pause_mode_writes_for_slots(
        baseline.battery_pause_mode,
        baseline.battery_pause_slot_start,
        baseline.battery_pause_slot_end,
        baseline
            .device_type
            .supports_pause_registers(baseline.firmware_version.parse::<u16>().unwrap_or(0)),
    );
    if equivalent_batch_pending(state, &writes, DischargeControlOwner::ExplicitPause).await {
        tracing::debug!("Pause restoration retry skipped: an identical batch is still queued");
        return;
    }
    crate::server::api::queue_writes_with_policy(
        state,
        writes,
        WriteBatchPolicy::FailFast,
        None,
        Some(DischargeControlOwner::ExplicitPause),
    )
    .await;
}

/// Whether Timed Export claims the discharge-control domain before the next
/// read. With a previous snapshot this is the same decision the poll loop
/// makes after the read, so queued writes and the live cycle cannot disagree
/// about who owns the registers. Without one only the machine state and the
/// schedule window can speak.
fn pre_read_timed_export_claim(
    config: &crate::inverter::state_machines::TimedExportConfig,
    machine_state: &crate::inverter::state_machines::TimedExportState,
    snapshot: Option<&InverterSnapshot>,
    minute_of_day: u16,
) -> bool {
    match snapshot {
        Some(snapshot) => crate::inverter::state_machines::timed_export_claims_discharge(
            config,
            machine_state,
            snapshot,
            minute_of_day,
        ),
        None => {
            machine_state.owns_discharge_control()
                || (config.schedule_enabled
                    && config.slots.iter().any(ScheduleSlot::is_configured)
                    && crate::inverter::state_machines::export_window_contains(
                        &config.slots,
                        minute_of_day,
                    ))
        }
    }
}

/// Select the highest-priority discharge owner represented by the current
/// runtime state or queued API requests.  The previous snapshot is used here
/// because this function runs before the next read; it is still the latest
/// confirmed inverter state and, importantly, prevents a queued low-priority
/// write from racing an already-active higher-priority automation.
async fn current_discharge_control_owner(state: &Arc<AppState>) -> Option<DischargeControlOwner> {
    let snapshot = state.latest_snapshot.lock().await.clone();
    let force_charge = state.force_charge_revert.lock().await.is_some();
    let force_discharge = state.force_discharge_revert.lock().await.is_some();
    let native_pause = state.pause_mode_revert.lock().await.is_some();
    // Only a record whose pause blocks discharge (holding or being restored)
    // claims control; the charge cap's mode 1 never did (issue #529, phase 4).
    let shared_native_hold = state
        .native_pause_hold
        .lock()
        .await
        .as_ref()
        .is_some_and(|hold| {
            hold.applied_mode & crate::inverter::native_pause::PAUSE_DISCHARGE != 0
        });
    let load_paused = state.load_limiter_state.lock().await.is_actively_pausing();
    let temperature_paused = state
        .temperature_limiter_state
        .lock()
        .await
        .is_actively_pausing();
    let dispatch_paused = state.dispatch_hold_state.lock().await.is_actively_pausing();
    let cosy_active = *state.cosy_active.lock().await;
    let timed_export_config = state.timed_export_config.lock().await.clone();
    let timed_export_state = state.timed_export_state.lock().await.clone();
    let host_minute = {
        let now = chrono::Local::now();
        now.hour() as u16 * 60 + now.minute() as u16
    };
    let timed_export_minute = snapshot
        .as_ref()
        .map(|snap| crate::inverter::state_machines::authoritative_minute_of_day(snap, host_minute))
        .unwrap_or(host_minute);
    let timed_export_active = pre_read_timed_export_claim(
        &timed_export_config,
        &timed_export_state,
        snapshot.as_ref(),
        timed_export_minute,
    );

    let mut arbiter = DischargeControlArbiter::default();
    if load_paused || temperature_paused || dispatch_paused {
        arbiter.request(pause_limiters_owner(load_paused || temperature_paused));
    }
    if state.calibration_run.lock().await.is_some() {
        arbiter.request(DischargeControlOwner::Calibration);
    }
    if snapshot.as_ref().is_some_and(|s| {
        crate::inverter::state_machines::hr318_blocks_discharge(s, timed_export_minute)
            || matches!(
                s.battery_mode,
                BatteryMode::EcoPaused | BatteryMode::ExportPaused
            )
    }) {
        // The exact pause window is evaluated again after the fresh poll. At
        // this pre-read point, an already reported Eco Paused state is also a
        // valid explicit pause claim.
        arbiter.request(DischargeControlOwner::ExplicitPause);
    }
    if force_charge || force_discharge {
        arbiter.request(DischargeControlOwner::ManualForce);
    }
    if native_pause || shared_native_hold {
        // The authenticated pause and the shared native record both own HR 318
        // until their restoration reads back. Keep automations behind them.
        arbiter.request(DischargeControlOwner::ExplicitPause);
    }
    if timed_export_active {
        arbiter.request(DischargeControlOwner::TimedExport);
    }
    if cosy_active || snapshot.as_ref().is_some_and(|s| s.cosy_active) {
        arbiter.request(DischargeControlOwner::TimedCharge);
    }
    if snapshot.as_ref().is_some_and(|s| s.agile_active) {
        arbiter.request(DischargeControlOwner::Agile);
    }
    if snapshot.as_ref().is_some_and(|s| {
        matches!(s.battery_mode, BatteryMode::TimedDemand)
            && !s.agile_active
            && !s.cosy_active
            && !cosy_active
    }) {
        // Timed Demand has no persisted owner in the snapshot. If neither
        // Cosy nor Agile reported the mode as theirs, treat it as an
        // externally/manual-selected mode so a lower-priority automation
        // cannot silently take it over on the next poll.
        arbiter.request(DischargeControlOwner::ManualMode);
    }
    arbiter.selected_owner()
}

/// Whether the Timed Export boundary state machine may run this poll cycle.
///
/// Normally this is plain arbiter admission: any owner that outranks
/// `TimedExport` (a manual Force action, an HR318 pause, a safety limiter)
/// skips the machine. A register-derived `ManualMode` claim — the HR27=1 +
/// discharge-enabled readback that looks like Timed Demand — is the one
/// exception: when the HEM-managed schedule is enabled, that exact shape is
/// what re-arming firmware (issue #289) leaves behind outside a window, and
/// the reconciler must be allowed to repair it. A *user-selected* Timed
/// Demand switches the mode endpoints away from the managed schedule, so
/// `managed_schedule_enabled` is false precisely when the manual claim is
/// genuine and the machine must stay out.
fn timed_export_machine_allowed(
    arbiter: DischargeControlArbiter,
    managed_schedule_enabled: bool,
) -> bool {
    arbiter.can_request(DischargeControlOwner::TimedExport)
        || (managed_schedule_enabled
            && arbiter.selected_owner() == Some(DischargeControlOwner::ManualMode))
}

/// Whether the Timed Export machine's *decision writes* may be emitted this
/// cycle. Mirrors [`timed_export_machine_allowed`] at the write level: the
/// arbiter request is the normal path, and a register-derived `ManualMode`
/// claim must not discard the writes of a live managed schedule's reconciler
/// (under re-arming firmware the Timed Demand shape is exactly what the
/// machine exists to repair). Unlike the admission check this consumes the
/// arbiter request, so callers must have already passed the admission gate.
fn timed_export_machine_may_write(
    arbiter: &mut DischargeControlArbiter,
    managed_schedule_enabled: bool,
) -> bool {
    arbiter.request(DischargeControlOwner::TimedExport)
        || (managed_schedule_enabled
            && arbiter.selected_owner() == Some(DischargeControlOwner::ManualMode))
}

/// The owner of the shared Eco Paused state this poll. The dispatch hold on
/// its own yields to Manual Force (issue #431); once a thermal or load
/// limiter takes part, the whole pause is `Safety`, so a limiter restoring
/// Eco and the hold re-pausing in the same poll always go together.
fn pause_limiters_owner(limiter_involved: bool) -> DischargeControlOwner {
    if limiter_involved {
        DischargeControlOwner::Safety
    } else {
        DischargeControlOwner::DispatchHold
    }
}

/// The arbiter owner for this poll's pause-owner writes, one rule for the
/// preview and [`arbitrate_pause_limiter_writes`]: the preview once claimed
/// Safety for the dashboard Pause's own batch, which the real arbitration
/// then sent as ExplicitPause and lost to that claim, so the Pause never
/// reached the inverter (#529 phase 3). The charge cap's writes claim no
/// discharge control and are left out.
fn pause_writes_owner(
    writes: &[(&'static str, Vec<RegisterWrite>)],
    limiter_active: bool,
) -> DischargeControlOwner {
    use crate::inverter::state_machines::{NATIVE_CHARGE_CAP_LABEL, NATIVE_MANUAL_PAUSE_LABEL};
    let labels: Vec<_> = writes
        .iter()
        .map(|(label, _)| *label)
        .filter(|label| *label != NATIVE_CHARGE_CAP_LABEL)
        .collect();
    let limiter_involved = limiter_active
        || labels
            .iter()
            .any(|label| *label != DISPATCH_HOLD_LABEL && *label != NATIVE_MANUAL_PAUSE_LABEL);
    // The dashboard Pause alone is the user's explicit pause, below the hold
    // and Manual Force (phase 3).
    if !limiter_involved
        && !labels.is_empty()
        && labels
            .iter()
            .all(|label| *label == NATIVE_MANUAL_PAUSE_LABEL)
    {
        DischargeControlOwner::ExplicitPause
    } else {
        pause_limiters_owner(limiter_involved)
    }
}

/// HR 318-320 that Force Discharge or the calibration cycle has lifted and
/// will put back. A native pause starting meanwhile owes those registers back,
/// not the temporary ones (code review, 11 Dec, #4). Force's baseline stays
/// until its restore confirms; the after-restart fallback restore has none
/// and never writes HR 318. Taken before the limiter locks.
async fn hr318_borrow(state: &AppState) -> Option<(u16, u16, u16)> {
    if let Some(run) = state.calibration_run.lock().await.as_ref() {
        return hr318_from_writes(&run.restore_writes, |w| (w.address, w.value));
    }
    let revert = state.force_discharge_revert.lock().await;
    let revert = revert.as_ref()?;
    let mode = revert
        .battery_pause_mode_raw
        .filter(|_| crate::server::api::force_discharge_pause_mode_supported(revert))?;
    Some((
        mode,
        revert.battery_pause_slot_start_raw.unwrap_or(0),
        revert.battery_pause_slot_end_raw.unwrap_or(0),
    ))
}

/// HR 318-320 as a restore batch writes them, when it writes HR 318.
fn hr318_from_writes<W>(writes: &[W], parts: impl Fn(&W) -> (u16, u16)) -> Option<(u16, u16, u16)> {
    use crate::modbus::registers::{
        HR_BATTERY_PAUSE_MODE, HR_BATTERY_PAUSE_SLOT_1_END, HR_BATTERY_PAUSE_SLOT_1_START,
    };
    let value = |address| {
        writes
            .iter()
            .map(&parts)
            .filter(|(a, _)| *a == address)
            .map(|(_, v)| v)
            .last()
    };
    Some((
        value(HR_BATTERY_PAUSE_MODE)?,
        value(HR_BATTERY_PAUSE_SLOT_1_START).unwrap_or(0),
        value(HR_BATTERY_PAUSE_SLOT_1_END).unwrap_or(0),
    ))
}

/// Whether to alert that the native pause is failing. The cap's charge-only
/// pause sends no such alert (the battery discharging says nothing about it),
/// so it must not use up the once-per-pause flag either: a discharge owner
/// joining the same record would then never alert (code review, 11 Dec, 2nd
/// round, #3).
fn take_native_failing_alert(
    retry: &mut crate::inverter::native_pause::NativePauseRetry,
    source: &str,
    battery_power_w: i32,
) -> bool {
    source != "charge_cap" && retry.take_notification_while_discharging(battery_power_w)
}

/// Run a dry-run evaluation (the arbiter preview of the pause owners) without
/// its log lines: the real evaluation later in the poll logs the same events,
/// and the Logs page showed every hold start and failure twice (seventh code
/// review #7).
fn quietly<T>(dry_run: impl FnOnce() -> T) -> T {
    tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), dry_run)
}

/// The dispatch hold's pause isn't being taken: its reserve pause off the
/// AIO, or on the AIO the native record while it is the hold's.
pub(crate) async fn dispatch_hold_failing(state: &AppState) -> bool {
    if state.dispatch_hold_retry.lock().await.failing() {
        return true;
    }
    let hold_owns_record = state
        .native_pause_hold
        .lock()
        .await
        .as_ref()
        .is_some_and(|hold| hold.dispatch_hold);
    hold_owns_record && state.native_pause_retry.lock().await.failing()
}

/// The AIO hold's new capture couldn't be saved, so its pause mustn't go out
/// (a restart couldn't restore it): put the hold back as it was and drop its
/// writes. It counts as a poll without a usable capture, so a save that keeps
/// failing reports the hold failing after five minutes instead of the hold
/// doing nothing silently (sixth code review #1).
fn dispatch_capture_not_saved(
    state: &mut DispatchHoldState,
    retry: &mut DispatchHoldRetry,
    native: &mut Option<NativePauseHold>,
    before: (
        DispatchHoldState,
        DispatchHoldRetry,
        Option<NativePauseHold>,
    ),
    writes: &mut Vec<(&'static str, Vec<RegisterWrite>)>,
    now: i64,
) {
    (*state, *retry, *native) = before;
    retry.pause_unread(now);
    // Every batch that touches HR 318-320 came from the record that wasn't
    // saved, whichever owner's label it carries (the Charge Cap's was once
    // missed from a list here: review, 10 Dec, #1). The reserve path's
    // "Load limiter" writes don't depend on the record, and the load state
    // that sent them isn't rolled back: dropping them could lose a restore.
    use crate::modbus::registers::{
        HR_BATTERY_PAUSE_MODE, HR_BATTERY_PAUSE_SLOT_1_END, HR_BATTERY_PAUSE_SLOT_1_START,
    };
    writes.retain(|(label, batch)| {
        *label != DISPATCH_HOLD_LABEL
            && !batch.iter().any(|w| {
                matches!(
                    w.address,
                    HR_BATTERY_PAUSE_MODE
                        | HR_BATTERY_PAUSE_SLOT_1_START
                        | HR_BATTERY_PAUSE_SLOT_1_END
                )
            })
    });
}

/// Claim the arbiter for this poll's pause-owner writes and return the ones
/// to send. Writes a higher owner keeps from going out were never sent, so
/// the dispatch hold's retry bookkeeping goes back to `retry_before`: they
/// must not count as attempts the inverter refused. The native record goes
/// back too when its HR 318-320 writes are held: saved and stamped, it said
/// HEM was pausing while Force Discharge or calibration ran (code review, 11
/// Dec, 3rd round, #6). Called before the record is saved.
fn arbitrate_pause_limiter_writes(
    arbiter: &mut DischargeControlArbiter,
    writes: Vec<(&'static str, Vec<RegisterWrite>)>,
    limiter_involved: bool,
    (retry, retry_before): (&mut DispatchHoldRetry, &DispatchHoldRetry),
    (native_retry, native_retry_before): (&mut DispatchHoldRetry, &DispatchHoldRetry),
    (native_hold, native_hold_before): (&mut Option<NativePauseHold>, &Option<NativePauseHold>),
) -> Vec<(&'static str, Vec<RegisterWrite>)> {
    if writes.is_empty() {
        return writes;
    }
    use crate::inverter::state_machines::NATIVE_CHARGE_CAP_LABEL;
    // The charge cap's writes stop charging only: they claim no discharge
    // control, as before they moved onto the record (issue #529, phase 4).
    if !limiter_involved
        && writes
            .iter()
            .all(|(label, _)| *label == NATIVE_CHARGE_CAP_LABEL)
    {
        return writes;
    }
    if arbiter.request(pause_writes_owner(&writes, limiter_involved)) {
        writes
    } else {
        use crate::modbus::registers::{
            HR_BATTERY_PAUSE_MODE, HR_BATTERY_PAUSE_SLOT_1_END, HR_BATTERY_PAUSE_SLOT_1_START,
        };
        *retry = retry_before.clone();
        *native_retry = native_retry_before.clone();
        let record_held = writes.iter().flat_map(|(_, batch)| batch).any(|w| {
            matches!(
                w.address,
                HR_BATTERY_PAUSE_MODE | HR_BATTERY_PAUSE_SLOT_1_START | HR_BATTERY_PAUSE_SLOT_1_END
            )
        });
        if record_held {
            *native_hold = native_hold_before.clone();
        }
        Vec::new()
    }
}

/// Take only batches that belong to the winning discharge owner for this poll.
/// Lower-priority owned batches stay queued and are retried after the winner
/// releases the inverter. Unowned batches are independent register work and
/// are always eligible.
fn take_pending_writes_for_owner(
    queue: &mut Vec<PendingWriteBatch>,
    cap: usize,
    active_owner: Option<DischargeControlOwner>,
) -> (Vec<PendingWriteBatch>, Option<DischargeControlOwner>) {
    let pending_owner = queue.iter().filter_map(|batch| batch.owner).max();
    let winner = match (active_owner, pending_owner) {
        // A user enabling managed Timed Export is an explicit replacement
        // for an unclaimed/manual Timed Demand mode. Without this transition
        // exception, ManualMode remains the higher active owner forever and
        // the user's completion-backed Timed Export batch can never drain.
        (Some(DischargeControlOwner::ManualMode), Some(DischargeControlOwner::TimedExport)) => {
            Some(DischargeControlOwner::TimedExport)
        }
        // A user-issued manual selection (Eco baseline, reserve, …) is an
        // explicit replacement for a *register-derived* ExplicitPause claim.
        // The pre-read snapshot claims ExplicitPause for an HR318 pause
        // window, an EcoPaused derived mode (reserve = 100) or an ExportPaused
        // derived mode — none of which conflict with the manual HR27/HR59/
        // slot writes (HR318 is an independent gate and stays armed). Without
        // this exception the batch starves indefinitely: "Queued 22 register
        // write(s)" with nothing ever written. Automations (TimedExport,
        // Agile, Cosy) do NOT get this exception — an explicit pause still
        // defers them (issue #289 pause precedence).
        (Some(DischargeControlOwner::ExplicitPause), Some(DischargeControlOwner::ManualMode)) => {
            Some(DischargeControlOwner::ManualMode)
        }
        (Some(active), Some(pending)) => Some(active.max(pending)),
        (Some(active), None) => Some(active),
        (None, Some(pending)) => Some(pending),
        (None, None) => None,
    };

    let mut taken = Vec::new();
    let mut remainder = Vec::with_capacity(queue.len());
    for batch in std::mem::take(queue) {
        let eligible = batch.owner.is_none() || batch.owner == winner;
        if eligible && taken.len() < cap {
            taken.push(batch);
        } else {
            remainder.push(batch);
        }
    }
    *queue = remainder;
    (taken, winner)
}

async fn drain_write_batches(
    state: &Arc<AppState>,
    client: &mut ModbusClient,
    pending: Vec<PendingWriteBatch>,
    inter_write_gap: Duration,
) -> Vec<RegisterWrite> {
    // Only batches extracted for this drain pass have crossed the dispatch
    // boundary. Lower-priority owner batches still in the queue must remain
    // `queued` in the external ledger.
    let command_ids: Vec<String> = pending
        .iter()
        .filter_map(|batch| batch.command_id.clone())
        .collect();
    if !pending.is_empty() {
        // Whatever HEM is about to write may be the schedule changing on
        // purpose; a reconnect before it settles isn't a dongle reset.
        let mut watch = state.schedule_watch.lock().await;
        for batch in &pending {
            watch.note_writes(&batch.writes);
        }
    }
    if let Err(e) = state.command_ledger.mark_dispatched(&command_ids) {
        tracing::warn!("Command ledger dispatch mark failed: {e}");
    }
    drain_write_batches_with_gap(client, pending, inter_write_gap).await
}

/// HEM has just written HR 318-320, so this poll's read of them is out of
/// date. Marking it stale makes every later reader this poll (the dispatch
/// hold's capture, pause and Force baselines, the command ledger) wait for
/// the next read instead of acting on values from before the write.
fn pause_registers_written(snapshot: &mut InverterSnapshot) {
    snapshot.battery_pause_registers_observed_at = None;
}

/// [`pause_registers_written`] when any of `writes` is to HR 318-320.
fn pause_registers_written_by(snapshot: &mut InverterSnapshot, writes: &[RegisterWrite]) {
    if crate::modbus::registers::touches_pause_registers(writes) {
        pause_registers_written(snapshot);
    }
}

/// What the poll loop already worked out that the top-up needs.
#[derive(Debug, Clone, Copy)]
struct DispatchChargeFacts {
    sit_out: bool,
    calibrating: bool,
    host_minute: u16,
    inverter_minute: u16,
}

/// Writes queued by the API or an automation during a top-up are taken into
/// its baseline (issue #434), so the restore puts back the user's new
/// settings rather than the ones from before it started. Only writes the
/// inverter acknowledged count: one it refused never changed what to put
/// back. The run is saved only when its baseline changed.
async fn absorb_into_dispatch_charge(state: &Arc<AppState>, writes: &[RegisterWrite]) {
    let mut guard = state.dispatch_charge.lock().await;
    // After shutdown has queued the restore, its own writes come through
    // here; saving the run again would undo the shutdown's clear.
    if guard.stopped {
        return;
    }
    let Some(run) = guard.run.as_mut() else {
        return;
    };
    let mut changed = false;
    for write in writes {
        changed |= crate::inverter::dispatch_charge::absorb(run, write);
    }
    if !changed {
        return;
    }
    let run = guard.run.clone();
    if let Err(e) = crate::inverter::dispatch_charge::persist_run(run).await {
        tracing::warn!("Dispatch charge: couldn't save the updated charge settings: {e}");
    }
}

/// A charge-limit write that isn't HEM's own, made while a Spread Charge
/// limit is lowered, is the user's (issue #508): their value stands and the
/// run ends without a restore. Only writes the inverter acknowledged count.
async fn absorb_into_plan_rate(state: &Arc<AppState>, writes: &[RegisterWrite]) {
    use crate::inverter::plan_rate::{absorb, persist_run, Absorb};
    let mut guard = state.plan_rate.lock().await;
    // After shutdown has queued the restore, its own writes come through
    // here; saving again would undo the shutdown's clear.
    if guard.stopped {
        return;
    }
    let Some(run) = guard.run.as_ref() else {
        return;
    };
    if !writes
        .iter()
        .any(|write| absorb(run, write) == Absorb::UserWon)
    {
        return;
    }
    tracing::info!(
        "Spread Charge: the charge limit was changed by the user; leaving it as they set it"
    );
    guard.run = None;
    if let Err(e) = persist_run(None).await {
        tracing::warn!("Spread Charge: couldn't clear its saved run: {e}");
    }
}

/// When Spread Charge puts a lowered charge limit back (Unix seconds), for the
/// Control page; `None` unless the limit is lowered now.
async fn plan_charge_limit_back_at(state: &Arc<AppState>) -> Option<i64> {
    state
        .plan_rate
        .lock()
        .await
        .run
        .as_ref()
        .filter(|run| run.phase == crate::inverter::plan_rate::PlanRatePhase::Lowered)
        .map(|run| run.window_end.timestamp())
}

/// Whether Spread Charge has anything to do this poll. Turning the setting
/// off before the window starts means full power, so it clears an armed
/// window; a limit already lowered still goes back at the window's end.
async fn plan_rate_has_work(state: &Arc<AppState>, settings: &crate::settings::Settings) -> bool {
    let mut guard = state.plan_rate.lock().await;
    if !settings.forecast_plan_spread_charge {
        guard.armed = None;
    }
    guard.run.is_some() || guard.armed.is_some()
}

/// Anything else that needs full power or owns the limit: Force Charge, the
/// smart-charge top-up, calibration, Adaptive Charge, a safety limiter. A
/// lowered limit is put back, and none is started.
async fn plan_rate_blocked(
    state: &Arc<AppState>,
    settings: &crate::settings::Settings,
    calibrating: bool,
) -> bool {
    calibrating
        || state.force_charge_revert.lock().await.is_some()
        || state.force_charge_restoration.lock().await.is_some()
        || state.dispatch_charge.lock().await.run.is_some()
        || state.load_limiter_state.lock().await.is_actively_pausing()
        || state
            .temperature_limiter_state
            .lock()
            .await
            .is_actively_pausing()
        || crate::inverter::forecast_plan::adaptive_owns_rate(settings)
}

/// One poll of the Spread Charge restore (issue #508): put the charge limit
/// back when the cheap window has ended, retrying, and alerting once if the
/// inverter won't take it.
async fn run_plan_rate(
    state: &Arc<AppState>,
    client: &mut ModbusClient,
    snapshot: &InverterSnapshot,
    settings: &crate::settings::Settings,
    calibrating: bool,
    inverter_minute: u16,
    write_gap: Duration,
) {
    use crate::inverter::plan_rate::{persist_run, step, Inputs};
    if !plan_rate_has_work(state, settings).await {
        return;
    }
    let blocked = plan_rate_blocked(state, settings, calibrating).await;
    let inputs = Inputs {
        now: chrono::Utc::now(),
        slot_running: crate::inverter::state_machines::charge_slot_1_running(
            snapshot,
            inverter_minute,
        ),
        blocked,
    };
    let mut guard = state.plan_rate.lock().await;
    let mut outcome = step(&mut guard, snapshot, inputs);
    if outcome.persist {
        // Saved before any write goes out; see `settle_persist` for what a
        // failed save means for the writes.
        let saved = persist_run(guard.run.clone()).await;
        crate::inverter::plan_rate::settle_persist(&mut guard, &mut outcome, saved);
    }
    let gave_up = guard.gave_up.take();
    drop(guard);

    if !outcome.writes.is_empty() {
        write_registers_fail_fast_with_gap(client, &outcome.writes, "Spread Charge", write_gap)
            .await;
    }
    if let Some(detail) = gave_up {
        let state = state.clone();
        tokio::spawn(async move {
            let text = crate::alerts::build_plan_rate_gave_up_message(&detail);
            crate::alerts::deliver_hold_failing_alert(
                || crate::alerts::send_text_notification(&state, &text, "plan-rate-gave-up"),
                || async { true },
            )
            .await;
        });
    }
}

/// One poll of the battery top-up during a smart charge (issue #434).
async fn run_dispatch_charge(
    state: &Arc<AppState>,
    client: &mut ModbusClient,
    snapshot: &mut InverterSnapshot,
    settings: &crate::settings::Settings,
    facts: DispatchChargeFacts,
    write_gap: Duration,
) {
    use crate::inverter::dispatch_charge::{self, DispatchWindow, Inputs, Reason};
    use chrono::Timelike;

    let now = chrono::Utc::now();
    let (dispatch, waiting_for_list) = {
        let dispatches = state.octopus_dispatches.lock().await;
        let dispatch = if dispatches.fresh(now) && !facts.sit_out {
            dispatch_charge::running_dispatch_end(&dispatches.dispatches, now).map(|end| {
                let local = end.with_timezone(&chrono::Local);
                DispatchWindow {
                    end,
                    end_host_minute: (local.hour() * 60 + local.minute()) as u16,
                }
            })
        } else {
            None
        };
        (dispatch, dispatches.holding_for_restart(now))
    };
    let hold_holding = *state.dispatch_hold_state.lock().await == DispatchHoldState::Holding;
    let hold_failing = dispatch_hold_failing(state).await;
    let manual_force = state.force_charge_revert.lock().await.is_some()
        || state.force_charge_restoration.lock().await.is_some();
    let safety = state.load_limiter_state.lock().await.is_actively_pausing()
        || state
            .temperature_limiter_state
            .lock()
            .await
            .is_actively_pausing();
    let adaptive = settings.adaptive_charge_enabled
        && state
            .adaptive_charge_state
            .lock()
            .await
            .active_period()
            .is_some();
    let tariff_automation = dispatch_charge::tariff_automation_owns_slots(settings);
    let blocker = if facts.calibrating {
        Some(Reason::Calibration)
    } else if manual_force {
        Some(Reason::ManualForce)
    } else if safety {
        Some(Reason::Safety)
    } else if adaptive {
        Some(Reason::Adaptive)
    } else if tariff_automation {
        Some(Reason::TariffAutomation)
    } else {
        None
    };
    let cap = state.charge_cap.lock().await.config.clone();
    let inputs = Inputs {
        enabled: settings.octopus_dispatch_charge && crate::octopus_dispatches::wanted(settings),
        dispatch,
        waiting_for_list,
        hold_holding,
        hold_failing,
        blocker,
        charge_slot_running: crate::inverter::state_machines::charge_slot_running(
            snapshot,
            facts.inverter_minute,
        ),
        cap_soc: cap.enabled.then_some(cap.cap_soc),
        host_minute: facts.host_minute,
        inverter_minute: facts.inverter_minute,
        charge_rate_baseline: state
            .plan_rate
            .lock()
            .await
            .run
            .as_ref()
            .map(|run| crate::inverter::plan_rate::baseline_charge_rate(Some(run), snapshot)),
        slot_one_baseline: crate::inverter::auto_winter::baseline_under_burst(
            &*state.auto_winter_run.lock().await,
            snapshot,
        ),
    };

    let mut guard = state.dispatch_charge.lock().await;
    let mut step = dispatch_charge::step(&mut guard, snapshot, inputs);
    if step.persist {
        // Saved before the lock goes and before any write: a restart must
        // always find the baseline of a charge that may be on the inverter.
        if let Err(e) = dispatch_charge::persist_run(guard.run.clone()).await {
            if step.started {
                tracing::warn!(
                    "Dispatch charge: couldn't save the charge settings to put back, not charging: {e}"
                );
                guard.run = None;
                guard.reason = Some(Reason::CaptureNotSaved);
                step.writes.clear();
            } else {
                tracing::warn!("Dispatch charge: couldn't save its state: {e}");
            }
        }
    }
    snapshot.dispatch_charge_active = guard.charging();
    let notify_failing = guard.take_notification();
    let gave_up = guard.gave_up.take();
    drop(guard);

    if !step.writes.is_empty() {
        write_registers_fail_fast_with_gap(client, &step.writes, "Dispatch charge", write_gap)
            .await;
    }
    if notify_failing {
        let state = state.clone();
        tokio::spawn(async move {
            let text = crate::alerts::build_dispatch_charge_failing_message();
            crate::alerts::deliver_hold_failing_alert(
                || crate::alerts::send_text_notification(&state, &text, "dispatch-charge-failing"),
                || async { state.dispatch_charge.lock().await.failing },
            )
            .await;
        });
    }
    if let Some(detail) = gave_up {
        let state = state.clone();
        tokio::spawn(async move {
            let text = crate::alerts::build_dispatch_charge_gave_up_message(&detail);
            crate::alerts::deliver_hold_failing_alert(
                || crate::alerts::send_text_notification(&state, &text, "dispatch-charge-gave-up"),
                || async { true },
            )
            .await;
        });
    }
}

/// Execute a direct poll-loop transition with strict ordering. The first
/// rejected register stops the sequence, which is required for Timed Export
/// fallback exits: continuing from a failed slot clear to HR59=0/HR27=1 lets
/// re-arm firmware immediately recreate the invalid state.
async fn write_registers_fail_fast_with_gap(
    client: &mut ModbusClient,
    writes: &[RegisterWrite],
    label: &str,
    inter_write_gap: Duration,
) -> bool {
    for (index, write) in writes.iter().enumerate() {
        match client.write_register(write.address, write.value).await {
            Ok(()) => tracing::info!("{label}: wrote reg {} = {}", write.address, write.value),
            Err(error) => {
                tracing::error!(
                    "{label}: write reg {} failed: {error} — skipping {} later write(s)",
                    write.address,
                    writes.len() - index - 1
                );
                return false;
            }
        }
        if index + 1 < writes.len() {
            tokio::time::sleep(inter_write_gap).await;
        }
    }
    true
}

/// CODE_REVIEW.md BLOCKER: clear the durable stop/exit-pending marker once
/// the reconciler has settled the machine on `Off` AND the snapshot readback
/// confirms the Eco baseline. Clearing earlier would let a crash before a
/// completed disarm boot the next process as `Off` with export still armed.
/// Called only when the poll loop actually stored its decision state — when
/// an API mutation changed the machine mid-write, that path owns the state
/// and the marker.
pub(crate) async fn clear_timed_export_stop_pending_if_settled(
    state: &Arc<AppState>,
    te_state: &crate::inverter::state_machines::TimedExportState,
    snapshot: &crate::inverter::model::InverterSnapshot,
) {
    if !matches!(
        te_state,
        crate::inverter::state_machines::TimedExportState::Off
    ) || snapshot.battery_power_mode != 1
        || snapshot.enable_discharge
    {
        return;
    }
    if state
        .timed_export_stop_pending
        .swap(false, std::sync::atomic::Ordering::AcqRel)
    {
        let _ = settings_update_blocking(|s| s.timed_export_stop_pending = false).await;
    }
}

/// Whether the durable stop/exit-pending marker should influence this
/// poll's reconciler decision.
///
/// The marker alone is not enough: while a Timed Export mutation holds the
/// action lock, that handler is draining its own awaited exit batches, and
/// a competing poll-loop repair would sit in front of them in the write
/// budget (1.5 s per register) until the handler's awaited completion
/// times out and the stop wrongly reports failure. `try_lock` is instant
/// and the guard (if any) is dropped immediately.
pub(crate) async fn effective_timed_export_stop_pending(state: &AppState) -> bool {
    let api_mutation_holds_lock = state.timed_export_action_lock.try_lock().is_err();
    state
        .timed_export_stop_pending
        .load(std::sync::atomic::Ordering::Acquire)
        && !api_mutation_holds_lock
}

/// Commit a poll cycle's re-arm-detector progress only when no API/reconnect
/// path changed the detector while Modbus I/O was in flight. Schedule edits
/// reset the shared detector; restoring the stale pre-I/O clone would revive
/// evidence that belongs to the previous schedule.
async fn commit_timed_export_rearm_if_unchanged(
    shared: &Mutex<crate::inverter::state_machines::TimedExportRearmDetector>,
    generation: &std::sync::atomic::AtomicU64,
    generation_at_decision: u64,
    state_at_decision: &crate::inverter::state_machines::TimedExportRearmDetector,
    updated: crate::inverter::state_machines::TimedExportRearmDetector,
) -> bool {
    let mut stored = shared.lock().await;
    if generation.load(std::sync::atomic::Ordering::Acquire) == generation_at_decision
        && *stored == *state_at_decision
    {
        *stored = updated;
        true
    } else {
        false
    }
}

async fn reset_shared_timed_export_rearm_detector(
    shared: &Mutex<crate::inverter::state_machines::TimedExportRearmDetector>,
    generation: &std::sync::atomic::AtomicU64,
) {
    let mut detector = shared.lock().await;
    detector.reset();
    generation.fetch_add(1, std::sync::atomic::Ordering::Release);
}

/// Reset re-arm evidence after a schedule/ownership change and invalidate any
/// poll-cycle clone that was captured before the reset.
pub(crate) async fn reset_timed_export_rearm_detector(state: &AppState) {
    reset_shared_timed_export_rearm_detector(
        &state.timed_export_rearm,
        &state.timed_export_rearm_generation,
    )
    .await;
}

/// Like [`drain_write_batches`] but with a configurable inter-write gap, so
/// the capture / completion / trailing-sleep logic can be unit-tested against
/// a mock TCP server (issue #245) without the real ~1.5 s gaps slowing every
/// test. The trailing gap after the final write of an awaited batch is always
/// skipped regardless of this value.
/// Returns the writes the inverter acknowledged, in order.
async fn drain_write_batches_with_gap(
    client: &mut ModbusClient,
    pending: Vec<PendingWriteBatch>,
    inter_write_gap: Duration,
) -> Vec<RegisterWrite> {
    let mut landed = Vec::new();
    for batch in pending {
        let transactional = batch.policy == WriteBatchPolicy::FailFastTransactional;
        if transactional
            && batch
                .completion
                .as_ref()
                .is_some_and(tokio::sync::oneshot::Sender::is_closed)
        {
            tracing::warn!("Cancelled transactional write batch after requester timed out");
            continue;
        }
        // First failing register in this batch (if any), reported back to any
        // endpoint that queued a completion channel.
        let mut first_failure: Option<WriteOutcome> = None;
        // Skip the inter-write gap after the final write of a batch a caller
        // is awaiting, so the response isn't delayed by an idle gap.
        // Fire-and-forget batches keep the trailing gap (unchanged behaviour)
        // to preserve spacing before whatever the poll loop does next.
        let awaiting = batch.completion.is_some();
        let last_idx = batch.writes.len().saturating_sub(1);
        for (i, w) in batch.writes.iter().enumerate() {
            if transactional
                && batch
                    .completion
                    .as_ref()
                    .is_some_and(tokio::sync::oneshot::Sender::is_closed)
            {
                tracing::warn!(
                    "Cancelled {} remaining transactional write(s) after requester timed out",
                    batch.writes.len() - i
                );
                break;
            }
            // A write the client refused (issue #428) never reached the
            // dongle, so it needs no recovery gap; the client logged it.
            let mut refused = false;
            match client.write_register(w.address, w.value).await {
                Ok(()) => {
                    tracing::info!("Wrote register {} = {}", w.address, w.value);
                    landed.push(w.clone());
                }
                Err(e) => {
                    refused = matches!(e, crate::modbus::client::ClientError::WriteRefused(_));
                    if !refused {
                        tracing::error!(
                            "Failed to write register {} = {}: {e}",
                            w.address,
                            w.value
                        );
                    }
                    if first_failure.is_none() {
                        first_failure = Some(WriteOutcome::Failed {
                            address: w.address,
                            value: w.value,
                            error: e.to_string(),
                        });
                    }
                    if batch.policy != WriteBatchPolicy::ContinueOnError {
                        // Safety-critical ordering (e.g. slot writes followed
                        // by export arming): a failed write must abort the
                        // rest of the batch, never skip past it.
                        tracing::warn!(
                            "Fail-fast batch: skipping {} later write(s) after reg {} failed",
                            batch.writes.len() - i - 1,
                            w.address
                        );
                        break;
                    }
                }
            }
            // The dongle needs significant time between writes to adjacent
            // registers (up to 13s observed for exception-67 recovery). The
            // trailing gap after the final write is skipped when a caller is
            // awaiting the outcome.
            if !refused && !(awaiting && i == last_idx) {
                tokio::time::sleep(inter_write_gap).await;
            }
        }
        if let Some(tx) = batch.completion {
            let outcome = first_failure.unwrap_or(WriteOutcome::Ok);
            // Ignore send error: the receiver may be gone if the requesting
            // endpoint already timed out. A transactional batch checks that
            // cancellation before every write; ordinary batches retain their
            // historical eventual-write behaviour.
            let _ = tx.send(outcome);
        }
    }
    landed
}

/// Persist what Auto Winter Mode has on the inverter: the baseline of the
/// charge slot it borrowed (cleared once it is put back) and a target saved
/// before issue #515 (cleared once it is put back). The poll loop writes the
/// slot only after this has succeeded, so a restart always finds the baseline
/// of a burst that may be on the inverter.
///
/// The transactional `Settings::update` mutates the freshly-loaded settings
/// under the settings lock, so a concurrent save of a disjoint field (e.g.
/// rated kWp from the settings UI) can never be reverted by persist the way
/// a save of the cycle's `poll_settings` clone did (lost update).
fn persist_auto_winter_run(
    run: &crate::inverter::auto_winter::AutoWinterRun,
) -> Result<(), String> {
    let burst = run.burst.clone();
    let new_enable = run.legacy.as_ref().map(|s| s.enable_charge_target);
    let new_soc = run.legacy.as_ref().map(|s| s.target_soc as u16);
    // Fast-path: avoid taking the settings lock + touching the file when
    // nothing changed (steady-state call every poll).
    let current = crate::settings::Settings::load();
    if current.auto_winter_burst == burst
        && current.auto_winter_saved_enable_target == new_enable
        && current.auto_winter_saved_target_soc == new_soc
    {
        return Ok(());
    }
    crate::settings::Settings::update(|disk| {
        disk.auto_winter_burst = burst;
        disk.auto_winter_saved_enable_target = new_enable;
        disk.auto_winter_saved_target_soc = new_soc;
    })
}

/// Persist the per-meter midnight baselines that drive CT-solar
/// authority (issue #277). The poll loop owns this field — the only
/// other place that mutates `solar_meter_baselines` is this same
/// fn — so a concurrent `POST /api/settings` racing a poll-cycle
/// persist would be reverted by a full-struct write-back. The
/// transactional `Settings::update` reads fresh state under the
/// settings mutex, mutates only this field, and persists — a
/// concurrent disjoint save (tariff, kWp, etc.) serialises on the
/// same mutex and both writes survive (review MAJOR1 in the
/// 3-week sweep; same fix the Aug-21 sweep applied to auto-winter
/// c5fd0ed and the Adaptive Charge baseline at line ~2409).
pub(crate) fn persist_solar_meter_baselines(
    baselines: std::collections::BTreeMap<String, crate::settings::SolarMeterBaseline>,
) -> Result<(), String> {
    crate::settings::Settings::update(|s| {
        s.solar_meter_baselines = baselines;
    })
}

/// Whether something other than the booking `exclude` owns the inverter's
/// Minimum SOC right now: a discharge pause, calibration, a native pause, or a
/// booked export's floor (issue #446).
///
/// The two writers of the reserve ask this before touching it — a booking
/// excludes itself, the discharge floor guard excludes nothing — so neither can
/// capture, raise or restore over the other's value.
pub(crate) async fn reserve_owned_by_other(state: &Arc<AppState>, exclude: Option<&str>) -> bool {
    reserve_paused_by_owner(state).await
        || crate::inverter::export_once::holds_reserve_floor_excluding(state, exclude).await
}

/// Whether a discharge pause, calibration or a native pause owns Minimum SOC
/// right now. A booking's own floor is a separate owner (see
/// `reserve_owned_by_other`), so it is not part of this answer.
pub(crate) async fn reserve_paused_by_owner(state: &Arc<AppState>) -> bool {
    let load_paused = state.load_limiter_state.lock().await.is_actively_pausing();
    let temperature_paused = state
        .temperature_limiter_state
        .lock()
        .await
        .is_actively_pausing();
    let dispatch_paused = state.dispatch_hold_state.lock().await.is_actively_pausing();
    let calibrating = state.calibration_run.lock().await.is_some();
    let native_paused = state.pause_mode_revert.lock().await.is_some();
    load_paused || temperature_paused || dispatch_paused || calibrating || native_paused
}

/// Run the discharge floor guard for one poll cycle: evaluate it against the
/// sanitized snapshot and persist the reserve it saved, so a restart inside a
/// discharge window restores the original value rather than the raised floor.
/// Returns the register writes to apply, if any. A persistence failure is
/// logged but never withholds the writes.
pub(crate) async fn evaluate_discharge_floor(
    state: &Arc<AppState>,
    snapshot: &InverterSnapshot,
    inverter_minute: u16,
) -> Option<Vec<RegisterWrite>> {
    // Off is the normal case (a developer-mode experiment), and it must stay
    // cheap: working out who owns Minimum SOC reads the settings file and five
    // shared states, which is not something to pay for on every poll. A guard
    // switched off while it still holds a raised floor is not idle, though: it
    // owes the reserve back, and `check_discharge_floor` writes it.
    if !state.discharge_floor_config.lock().await.enabled
        && *state.discharge_floor_state.lock().await == DischargeFloorState::Idle
    {
        return None;
    }
    // A booking holding its own floor owns Minimum SOC for its window, and a
    // pause owns it until it releases: the guard writes over neither (issue
    // #446). It excludes no booking, since any of them outranks it.
    let pause_owns_reserve = reserve_owned_by_other(state, None).await;
    let df_config = state.discharge_floor_config.lock().await;
    let mut df_state = state.discharge_floor_state.lock().await;
    let writes = check_discharge_floor(
        snapshot,
        &df_config,
        &mut df_state,
        inverter_minute,
        pause_owns_reserve,
    )?;
    let persisted = match &*df_state {
        DischargeFloorState::FloorHeld { saved_reserve }
        | DischargeFloorState::HeldFromRestart { saved_reserve } => Some(*saved_reserve),
        DischargeFloorState::Idle => None,
    };
    drop(df_config);
    drop(df_state);

    let persistence =
        tokio::task::spawn_blocking(move || persist_discharge_floor_saved_reserve(persisted))
            .await
            .map_err(|error| format!("settings worker failed: {error}"))
            .and_then(|result| result);
    if let Err(e) = persistence {
        tracing::warn!("Failed to persist discharge floor state: {e}");
    }
    Some(writes)
}

/// Persist the discharge-floor guard's saved-reserve value (issue
/// #243 follow-up). Same transactional contract as
/// `persist_solar_meter_baselines` — the inner closure's no-op
/// skip avoids touching the file on steady-state polls where the
/// reserve hasn't changed.
pub(crate) fn persist_discharge_floor_saved_reserve(persisted: Option<u16>) -> Result<(), String> {
    crate::settings::Settings::update(|s| {
        s.discharge_floor_saved_reserve = persisted;
    })
}

/// Run a settings update away from the async poll worker. Settings uses
/// synchronous filesystem I/O and its global mutex, so invoking it directly
/// from a poll cycle can delay Modbus reads and snapshot broadcasts.
async fn settings_update_blocking<F>(update: F) -> Result<(), String>
where
    F: FnOnce(&mut crate::settings::Settings) + Send + 'static,
{
    crate::settings::Settings::update_async(update).await
}

/// Store the decoded snapshot as the latest, broadcast it to WebSocket
/// subscribers, and append it to history. Extracted from `run_poll_loop`'s
/// publish point so the publish step's contract with concurrent settings
/// saves (see `update_settings`) is unit-testable without a live poll loop
/// or Modbus server.
///
/// ## Settings-save reconciliation
///
/// A poll cycle loads settings once (right after the register read) and may
/// spend seconds-to-minutes afterward draining queued register writes and
/// running its state machines before it reaches this point. The snapshot
/// arrives stamped with the kWp-derived solar fields from *those* settings,
/// so a settings save landing mid-cycle is clobbered by publish: the
/// stored/broadcast snapshot regresses the new config (Solar page's Solar
/// Arrays card / PV % revert until the next cycle publishes — minutes away
/// while the loop drains queued control writes). Re-stamping here from the
/// freshest on-disk settings closes that window. `Settings::load()` is
/// infallible (defaults on any read/parse error), so this can only clear
/// stamps in the exact scenarios the mid-cycle stamp already did.
///
/// A save racing this very store (post-load, pre-store — a sub-millisecond
/// window each cycle) is NOT fully covered by `update_settings`' on-save
/// restamp: that restamp lands in `latest_snapshot` before this store and
/// is overwritten by it. The residual race is accepted — the save's restamp
/// broadcast already delivered the new values once, and the next publish
/// re-stamps from current settings, so the regression is bounded by one
/// publish.
async fn publish_snapshot(state: &Arc<AppState>, snapshot: InverterSnapshot) {
    let mut snapshot = snapshot;
    // Load on the blocking pool so a slow/networked settings file can't
    // stall the poll task (same pattern as the cycle's own settings load
    // in `run_poll_loop`).
    let fresh_settings = tokio::task::spawn_blocking(crate::settings::Settings::load)
        .await
        .unwrap_or_default();
    stamp_solar_array_fields(&mut snapshot, &fresh_settings);
    crate::inverter::charge_cap::stamp_snapshot(&mut snapshot, &*state.charge_cap.lock().await);

    // The primary's own reading, kept apart from the published one so the
    // sanitizer's next "previous" never contains merged totals (issue #456).
    *state.primary_snapshot.lock().await = Some(snapshot.clone());
    {
        let configured = !fresh_settings.second_hem_url.is_empty();
        let remote = if configured {
            state
                .second_unit
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        } else {
            crate::inverter::second_unit::RemoteSource::default()
        };
        crate::inverter::second_unit::apply(
            &mut snapshot,
            configured,
            &remote,
            chrono::Utc::now().timestamp(),
        );
    }

    {
        let mut latest = state.latest_snapshot.lock().await;
        *latest = Some(snapshot.clone());
    }
    state.health.note_reading(snapshot.timestamp);
    clear_confirmed_force_restorations(state, &snapshot).await;
    clear_confirmed_pause_restoration(state, &snapshot).await;
    retry_stalled_force_restorations(state).await;
    expire_native_pause_if_needed(state, &snapshot).await;

    // Clone for history before moving `snapshot` into the broadcast.
    // This avoids a third clone — `latest` + `history` are the only
    // clones, the broadcast reuses the original allocation.
    let history_snapshot = if snapshot.soc > 0 {
        Some(snapshot.clone())
    } else {
        None
    };

    // U5: advance external command states from this fresh readback. The
    // predicates are the strict status-endpoint ones: a force charge is only
    // "active" while its charge slot window is live and not pause-masked.
    // The looser `enable_charge && eco` reading would keep an armed charge
    // schedule looking like a perpetual force charge, so a start could never
    // expire and a stop could never confirm after its window ended
    // (issue #301 field report).
    {
        let inverter_minute = crate::inverter::state_machines::inverter_minute_of_day(&snapshot);
        let evidence = crate::server::external_commands::ReadbackEvidence {
            snapshot_ts_ms: snapshot.timestamp.saturating_mul(1000),
            charge_active: crate::server::control_status::force_charge_active(
                &snapshot,
                inverter_minute,
            ),
            discharge_active: crate::server::control_status::force_discharge_active(
                &snapshot,
                inverter_minute,
            ),
            pause_mode: snapshot.battery_pause_mode_raw,
            pause_slot_start: snapshot.battery_pause_slot_start_raw,
            pause_slot_end: snapshot.battery_pause_slot_end_raw,
            pause_registers_observed_at_ms: snapshot
                .battery_pause_registers_observed_at
                .map(|timestamp| timestamp.saturating_mul(1000)),
            device_type: snapshot.device_type,
            inverter_serial: &snapshot.inverter_serial,
            firmware_version: &snapshot.firmware_version,
            snapshot: &snapshot,
            now_ms: chrono::Utc::now().timestamp_millis(),
        };
        if let Err(e) = state.command_ledger.advance_readback(&evidence) {
            tracing::warn!("Command ledger advance failed: {e}");
        }
    }

    // Broadcast to WebSocket subscribers (move, no clone).
    let _ = state.tx.send(PollMessage::Snapshot(Box::new(snapshot)));

    // Persist to history. Queue here, in poll order, so the minute's
    // aggregate sees every poll; only the SQLite write goes to the blocking
    // pool, so it never blocks a Tokio worker (same pattern as get_history).
    if let Some(snap) = history_snapshot {
        let db_guard = state.history.lock().await;
        let db = db_guard.clone();
        drop(db_guard);
        if let Some(db) = db {
            // Battery health is a daily summary, flushed on its own cadence.
            let health_due = db.observe_battery_health(&snap, chrono::Local::now());
            // Most polls only fold into the open minute; spawn a writer only
            // when a row is ready.
            // The tariff in force now, from the settings already loaded for
            // this publish, captured at queue time (a row may be flushed
            // later than it was polled).
            // A smart charge's half-hours are billed off-peak (issue #434).
            let smart = state
                .octopus_dispatches
                .lock()
                .await
                .off_peak_half_hours(chrono::Utc::now());
            let stamp = crate::history::RateStamp::resolve(&fresh_settings, snap.timestamp)
                .during_smart_charges(&fresh_settings, &smart, snap.timestamp);
            let rows_ready = db.queue_poll_reading(snap, stamp);
            if rows_ready || health_due {
                tokio::task::spawn_blocking(move || {
                    if rows_ready {
                        db.flush_poll_rows();
                    }
                    if health_due {
                        db.flush_battery_health();
                    }
                });
            }
        }
    }
}

/// Drop writes that were queued for the previous TCP session and reconcile
/// their command lifecycle before publishing the new connection. Replaying
/// these writes is unsafe because the reconnect may have reached another
/// inverter, but leaving their ledger rows queued would permanently block the
/// same idempotency keys.
pub(crate) async fn drop_pending_writes_for_reconnect(state: &Arc<AppState>) {
    let dropped = {
        let mut pending = state.pending_writes.lock().await;
        std::mem::take(&mut *pending)
    };
    for batch in dropped {
        if let Some(command_id) = batch.command_id.as_deref() {
            if let Err(error) = state.command_ledger.fail_queued_command(
                command_id,
                "The inverter connection changed before this write batch was dispatched",
            ) {
                tracing::warn!(command_id, "Failed to reconcile dropped command: {error}");
            }
        }
    }
}

/// The device a poll session confirmed, and the address it was reached at.
struct ConfirmedDevice {
    host: String,
    port: u16,
    device_type: DeviceType,
}

/// The write limits a new session starts with: those of the device last
/// confirmed at the same address, or none (a new address may be a different
/// device, and identification sets them within a poll).
fn remembered_write_device(
    last: Option<&ConfirmedDevice>,
    host: &str,
    port: u16,
) -> Option<DeviceType> {
    last.filter(|d| d.host == host && d.port == port)
        .map(|d| d.device_type)
}

/// Runs the polling loop indefinitely (spawn as a Tokio task).
///
/// ## Behaviour
///
/// 1. If `settings.host` is empty, sleep 5 s and retry.
/// 2. Attempt to connect. On success, broadcast `Connected` and enter the
///    inner poll loop.
/// 3. On each tick: call `read_all_with_extras`, decode into an
///    [`InverterSnapshot`], store it, and broadcast it.
/// 4. If a poll or I/O error occurs, break out of the inner loop,
///    disconnect, broadcast `Reconnecting`, and attempt reconnection
///    with exponential back-off (5 s → 60 s cap).
///
/// Writes that were still queued for the previous TCP session are reconciled
/// before the new session is published. They must not be replayed against a
/// different inverter, but their command rows must not remain permanently
/// blocked by idempotency ownership.
pub(crate) async fn run_poll_loop(state: Arc<AppState>) {
    // Start the Telegram /status command poller
    crate::alerts::spawn_telegram_poller(state.clone());

    // Connect-failure counter for the auto-discovery subsystem (separate
    // from ReconnectController, which owns the dead-session/flap gates).
    let mut consecutive_connect_failures: u32 = 0;
    // The device last confirmed, and where (issue #428): a reconnect to the
    // same address keeps its write limits until the model is identified again.
    let mut last_confirmed: Option<ConfirmedDevice> = None;
    // In-memory CT-solar recovery tracking (issue #294): per-meter last
    // accepted same-day delta and consecutive-rejection count for the
    // staged counter-corruption recovery. Loop-scoped (not persisted) so
    // it survives across polls without rewriting settings.json each cycle.
    let mut solar_ct_recovery: std::collections::BTreeMap<String, CtMeterRecovery> =
        std::collections::BTreeMap::new();
    // Reconnect / back-off state machine: sustained-timeout disconnect,
    // dead-session escalation, flap gate, and the connect-failure back-off.
    // Extracted into ReconnectController so the multi-session transitions
    // are unit-testable as a driven state machine.
    let mut reconnect = ReconnectController::new(
        Instant::now(),
        state
            .reconnect_request
            .load(std::sync::atomic::Ordering::Relaxed),
    );
    let mut last_discovery_time: Option<Instant> = None;

    loop {
        // Settings, connect, warm-up and any LAN scan come before the next
        // beat, so this one gets the long budget.
        state.health.poll_beat(crate::health::POLL_BUSY_BUDGET);
        // ---- Manual reconnect request? ----
        // `POST /api/reconnect` (and any other path that wants to bypass the
        // back-off schedule) bumps `state.reconnect_request`. If it's advanced
        // since the last iteration, reset the back-off timers so the user's
        // click actually retries quickly rather than getting swallowed by a
        // 10-minute zombie-dongle sleep.
        let current_reconnect_request = state
            .reconnect_request
            .load(std::sync::atomic::Ordering::Relaxed);
        // A manual `POST /api/reconnect` bumps the counter; the controller
        // resets every back-off gate to the fast-retry state on a change.
        reconnect.check_manual_reconnect(current_reconnect_request, Instant::now());

        // ---- Read current settings ----
        let settings = state.settings.lock().await.clone();

        // Wait until a host is configured. Serial may be empty - the dongle
        // accepts empty-serial requests, and the client does not auto-discover
        // it (serial provisioning comes from persisted settings).
        if settings.host.is_empty() {
            tracing::debug!("Poll loop: waiting for host setting");
            state.health.poll_beat(crate::health::POLL_IDLE_BUDGET);
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        }

        // ---- Create client and connect ----
        let mut client = ModbusClient::new(&settings.host, settings.port, &settings.serial);
        // HR(0) can take several polls to read back after a reconnect, and
        // queued writes are drained before it does: until then a Gateway must
        // still refuse battery writes (issue #428).
        if let Some(device) =
            remembered_write_device(last_confirmed.as_ref(), &settings.host, settings.port)
        {
            client.set_write_device(device);
        }

        match client.connect().await {
            Ok(()) => {
                // Serialize the session transition with Force/Pause admission
                // and queueing. Otherwise an external request could validate
                // the old snapshot while this reconnect replaces it, then
                // enqueue writes selected for a different inverter session.
                let force_action_guard = state.force_action_lock.lock().await;
                tracing::info!(
                    host = %settings.host,
                    port = settings.port,
                    "Connected to inverter"
                );

                // Reset auto-discovery state on successful connection.
                consecutive_connect_failures = 0;
                last_discovery_time = None;

                // Invalidate the previous session before publishing Connected.
                // Until the first fresh read is accepted, an authenticated
                // mutation must not capture or write a baseline from the old
                // inverter onto this newly connected socket.
                {
                    let mut latest = state.latest_snapshot.lock().await;
                    *latest = None;
                }
                *state.primary_snapshot.lock().await = None;
                // Writes queued for the previous TCP session are unsafe to
                // replay against whatever inverter answered this reconnect.
                // Drop them before publishing Connected; callers can retry
                // against the newly identified session instead.
                drop_pending_writes_for_reconnect(&state).await;

                // Record connection timestamp for uptime tracking.
                let now = std::time::SystemTime::now();
                if let Ok(mut guard) = state.connected_since.lock() {
                    *guard = Some(now);
                }
                {
                    state
                        .connect_failures
                        .store(0, std::sync::atomic::Ordering::Relaxed);
                }

                // Convert to epoch millis for the frontend.
                let connected_since_epoch_ms = now
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .map(|d| d.as_millis() as u64);

                // Invalidate the previous session before the API can observe
                // Connected. During the warmup/read transition the old
                // snapshot must not be usable for an authenticated mutation
                // against the newly connected inverter.
                {
                    let mut latest = state.latest_snapshot.lock().await;
                    *latest = None;
                }
                *state.primary_snapshot.lock().await = None;

                // Broadcast connected state.
                {
                    let mut cs = state.connection_state.lock().await;
                    *cs = ConnectionState::Connected;
                }
                let _ = state.tx.send(PollMessage::Connection {
                    state: ConnectionState::Connected,
                    host: settings.host.clone(),
                    connected_since_epoch_ms,
                });
                drop(force_action_guard);

                // Notify if we just reconnected and the user opted in.
                crate::alerts::send_connection_restored_notification(&state, &settings.host).await;

                // Allow the dongle time to initialise after TCP connect.
                // The GivEnergy dongle has a slow processor and may return
                // Modbus exception code 67 (busy/not-ready) if queried too soon.
                tokio::time::sleep(Duration::from_millis(500)).await;

                // Drain any stale data the dongle buffered from a previous
                // session - without this, cached responses corrupt the
                // request-response pairing for the first poll.

                // Liveness probe (advisory only). A "zombie" dongle keeps its
                // TCP stack alive (so connect() succeeds and keepalives pass)
                // while its Modbus application processor hangs. This probe is
                // a cheap single-register read that confirms the dongle is
                // answering Modbus before we commit to a full multi-block
                // poll. A failure is logged but does *not* tear down the
                // session — we fall through to the warmup read below.
                //
                // GivTCP has no equivalent gate; this is purely an early
                // signal that the post-TCP-handshake Modbus processor isn't
                // yet ready. The real liveness check is the warmup read
                // immediately below, and the inner poll loop's
                // `MAX_CONSECUTIVE_TIMEOUTS` counter is the catch-all for a
                // truly unresponsive session.
                match client.liveness_probe().await {
                    Ok(()) => tracing::debug!("Liveness probe OK"),
                    Err(e) => {
                        tracing::warn!(
                            "Liveness probe not answering yet (advisory - will retry via warmup): {e}"
                        );
                    }
                }

                // Warmup read: discard the first register read after connect.
                // The dongle's internal state can be stale after a TCP
                // reconnect, causing the first read to return garbage values
                // (e.g. today_import_kwh = 0.6 when the real value is 39.0).
                // A single discard read is enough — residual corruption is
                // caught downstream by the absolute-range sanitizer and the
                // grace-period median-of-3 baseline.
                //
                // This read is intentionally NOT a kill-switch: a failure is
                // logged and we fall through to the inner poll loop anyway.
                // GivTCP's `watch_plant()` does a single `refresh_plant()`
                // after connect and immediately enters its watch loop with
                // `return_exceptions=True`, so a stuck Modbus processor
                // doesn't tear the TCP connection down — it just means the
                // first refresh produces fewer (or no) results, and the next
                // refresh tries again. We match that model: TCP up = keep
                // going. A genuinely dead session is still caught by
                // `MAX_CONSECUTIVE_TIMEOUTS` (3 cycles of every-block failure
                // ≈ 36 s of silence before a forced reconnect) and by
                // `dead_session_backoff()` escalating the reconnect delay.
                //
                // Retry budget matches the steady-state poll's
                // `read_all_with_extras` (which also uses 2 retries per
                // block via `read_blocks_resilient`). The warmup is no
                // stricter than the inner poll loop, so a slow-but-healthy
                // dongle that recovers mid-cycle is allowed to recover.
                //
                // If the persisted serial identifies the device as a Gateway
                // (GW prefix), skip the wide IR 0-59 / IR 180-183 blocks —
                // they're unmapped on Gateway hardware and would just burn
                // timeout budget. A known-Gateway startup reads the lean
                // HR-only set for the warmup too.
                const WARMUP_MAX_RETRIES: u8 = 2;
                let warmup_blocks =
                    warmup_blocks_for(device_type_from_serial(&settings.serial).as_ref());
                match client
                    .read_blocks_resilient(warmup_blocks, WARMUP_MAX_RETRIES)
                    .await
                {
                    Ok(blocks) => {
                        tracing::debug!(blocks = blocks.len(), "Warmup read OK");
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Warmup read failed: {e} - continuing into inner poll loop (will reconnect on sustained timeout)"
                        );
                    }
                }

                // Clear any previous snapshot so the next reading is accepted
                // without delta sanitization. After a reconnect, the previous
                // snapshot may contain stale or corrupted values from the old
                // session. The absolute range check (0-200 kWh) still applies.
                {
                    let mut latest = state.latest_snapshot.lock().await;
                    *latest = None;
                }
                *state.primary_snapshot.lock().await = None;

                // New session: reset the connect back-off to the floor and
                // clear the per-session sustained-timeout streak + the
                // productive-read flag. Dead-session and flap state persist
                // across sessions (see ReconnectController).
                reconnect.note_session_start();

                // Track consecutive poll failures within this connection.
                //
                // Gateway slow-detail poll cadence. Starts at zero so the first
                // model-aware Gateway poll after detection reads every block and
                // populates serial/config fields immediately; later polls use
                // the fast live-telemetry subset until the counter rolls over.
                let mut gateway_detail_poll_countdown: u8 = 0;

                // `consecutive_suspicious` counts cycles where a block matched
                // the dongle memory-leak fingerprint — the dongle's TCP stack
                // is fine but its register values look like its own memory
                // buffer. After MAX_SUSPICIOUS_CYCLES we assume the dongle's
                // app processor is stuck and a fresh TCP session will reset it.
                // (The sustained-timeout disconnect counter that used to live
                // here now lives in ReconnectController.)
                //
                // Resets to 0 on any successful poll.
                let mut cycle_streaks = CycleStreaks::default();

                // Grace period: for the first few reads after connect, skip
                // delta sanitization. The dongle can return plausible-but-wrong
                // values (e.g. 0.6 kWh import when real is 39.0) that pass the
                // absolute range check but corrupt the "previous" reference.
                // After GRACE_READINGS the delta checks kick in.
                let mut readings_since_connect: u8 = 0;
                const GRACE_READINGS: u8 = 3;
                // Collect cumulative-counter samples during the grace period so
                // the delta-check baseline can be set to the median of the grace
                // readings rather than trusting whichever one happened to land
                // first. A single corrupted-but-in-range grace reading would
                // otherwise poison the baseline and cause every subsequent
                // correct lower reading to be rejected as a "decrease".
                let mut grace_cumulative_samples: Vec<GraceCumulativeSamples> = Vec::new();
                let mut pending_mode: Option<BatteryMode> = None;
                let mut delta_corrections = DeltaCorrectionCounts::default();
                let mut suspect_counts = ConsecutiveSuspectCounts::default();
                let mut rate_release_counts = RateReleaseCounts::default();
                let mut identity = ModelIdentity::default();
                let mut detected_meters: Vec<u8> = Vec::new();
                // Battery slave addresses already announced this session, so
                // "Battery #N detected" is logged once (INFO) per address
                // instead of every poll cycle (the previous behaviour spammed
                // INFO on every successful read).
                let mut known_battery_addrs: Vec<u8> = Vec::new();
                let mut meter_discovery =
                    crate::inverter::meter_discovery::MeterDiscovery::default();
                // Pacing of the out-of-band HR 318 pause read.
                let mut pause_probe = PauseProbe::default();
                // HR 300-359 reads missed in a row, on the models that read
                // the pause from that block instead of the probe.
                let mut ac_config_pause_reads = PauseProbe::default();
                let mut cached_external_meters: std::collections::BTreeMap<
                    u8,
                    crate::inverter::model::MeterData,
                > = std::collections::BTreeMap::new();
                let mut external_meter_failures: std::collections::BTreeMap<u8, u8> =
                    std::collections::BTreeMap::new();
                // HV battery stacks discovered via the BMS (0xA0) / BCU (0x70+)
                // probe. Each entry is (bcu_offset, num_modules). Empty discovery
                // remains retryable so a transient startup timeout cannot hide the
                // battery for the rest of the TCP session.
                let mut hv_stacks = crate::inverter::battery_reads::HvStacks::default();

                // The Cosy window last preloaded into the inverter's charge
                // slot registers. Only re-writes when the next upcoming window
                // changes (a slot ends, or the windows are edited).
                // Seeded from disk (issue #554): the preload is armed, so Cosy
                // switched off while HEM was away must still be able to take
                // it back out.
                let mut cosy_last_preloaded_slot: Option<crate::settings::CosySlot> =
                    crate::settings::Settings::load_async()
                        .await
                        .cosy_preloaded_slot;
                // Whether the last read-back mismatch was already logged; a
                // repeated mismatch then only logs at debug.
                let mut cosy_preload_mismatch_logged = false;
                // Which higher-priority owner (if any) last kept Cosy from
                // running, so the log carries one line per change rather than
                // one per poll.
                let mut cosy_deferred_by: Option<DischargeControlOwner> = None;
                // Same for Agile: the owner that last kept it from acting on a
                // charge or discharge it wanted.
                let mut agile_deferred_by: Option<DischargeControlOwner> = None;
                // Require two consecutive confirmed violations before repairing
                // an externally-created HR59/no-slot state. This avoids
                // reacting to a single transient read while still healing the
                // invalid state promptly on the next poll cycle.
                let mut invalid_timed_export_reads =
                    crate::inverter::state_machines::RepairReads::default();
                // Outcome of the Timed Export boundary writes issued on the
                // previous poll (connection-scoped: a fresh connection starts
                // with no writes in flight). Fed back into the reconciler so
                // failed transitions retry instead of advancing.
                let mut last_timed_export_write_outcome =
                    crate::inverter::state_machines::TimedExportWriteOutcome::NoneIssued;
                // The last read the Timed Export machine judged that met its
                // outside-window repair condition: the repairs wait for two
                // matching reads in a row (issue #501).
                let mut timed_export_repair_reads =
                    crate::inverter::state_machines::RepairReads::default();
                // Whether we already warned that the inverter clock is
                // unavailable (once per connection, not once per poll).
                let mut inverter_time_fallback_logged = false;
                // Whether we already warned that the inverter clock is out
                // (once per connection, not once per poll).
                let mut inverter_clock_skew_logged = false;
                // A reconnect makes the HR59 re-arm detector's evidence
                // ambiguous — any register state may predate the reconnect.
                // Reset it to Idle so stale evidence can't classify the
                // device (the anchored exit restarts on the next boundary).
                reset_timed_export_rearm_detector(&state).await;

                // Restore cosy_active from persisted settings on restart.
                // Without this, a client reboot during OR after a cosy slot
                // would leave the inverter in the previous force-charge state.
                // AppState::new already seeded `state.cosy_active` from
                // `cosy_active_persisted`; here we only log what we restored.
                {
                    let settings = tokio::task::spawn_blocking(crate::settings::Settings::load)
                        .await
                        .unwrap_or_default();
                    if settings.cosy_enabled && settings.cosy_active_persisted {
                        let now = chrono::Local::now();
                        let now_minutes = now.hour() as u16 * 60 + now.minute() as u16;
                        let in_slot =
                            crate::settings::cosy_active_slot(now_minutes, &settings.cosy_slots);
                        if in_slot.is_some() {
                            tracing::info!(
                                "Cosy: restart detected inside slot - force-charge will be re-sent on next poll"
                            );
                            // Reset the in-memory flag so the entry logic
                            // re-fires and re-sends the force-charge writes.
                            *state.cosy_active.lock().await = false;
                        } else {
                            tracing::info!(
                                "Cosy: restart detected AFTER slot ended - CosyExit will be sent on next poll to restore Eco mode"
                            );
                        }
                    }

                    // Slot-based Agile: the inverter itself holds the slot
                    // schedule, so a restart that left the inverter mid-charge
                    // is automatically handled — the slot continues to fire
                    // until its end time. The first poll after restart
                    // evaluates the current price and writes the next slot
                    // (or disarms with AgileClearActiveSlot if scope == Off).
                    // We log the legacy `agile_state_persisted` here for
                    // operators who want to see what the previous run was
                    // doing — it's now diagnostic-only and the field is
                    // ignored on read.
                }

                // ---- Inner poll loop ----
                // settings_version tracks the settings version at connection start.
                // Each iteration captures the CURRENT version before the poll and
                // compares it against this baseline after the poll, so a version
                // bump by the API is always detected regardless of timing.
                let settings_version_at_connect = state.settings.lock().await.version;
                loop {
                    // A poll cycle: queued writes, then reads with retries.
                    state.health.poll_cycle_start();
                    // Taken before the read, so a poll that never judges a
                    // read breaks both runs of repair-worthy reads.
                    let timed_export_previous_repair_read = timed_export_repair_reads.begin_poll();
                    let invalid_timed_export_previous_read =
                        invalid_timed_export_reads.begin_poll();
                    // A clash's charging-off read lives one poll too (#501).
                    state.export_clash.lock().await.begin_poll();
                    // Capture version BEFORE the poll to detect changes that
                    // happen during the poll (API bumps version while we read).
                    // NOTE: this is the INSTANTANEOUS version, not a stored
                    // baseline. The baseline check happens after the sleep.
                    let current_version = state.settings.lock().await.version;
                    // Inter-write gap for queued batches. Real dongles need
                    // ~1.5 s between writes; the E2E simulator answers
                    // instantly and lowers this so long batches drain in
                    // seconds instead of minutes.
                    let write_gap =
                        Duration::from_millis(state.settings.lock().await.write_pacing_ms);

                    // If version changed since we last connected, break immediately.
                    if current_version != settings_version_at_connect {
                        tracing::info!(
                            "Settings changed (v{} → v{}) - reconnecting",
                            current_version,
                            settings_version_at_connect
                        );
                        break;
                    }

                    // Drain pending register writes from the control API
                    // before reading the latest state. Drain at most a few
                    // batches per cycle: draining the whole queue in one go
                    // starves the read/broadcast for minutes when many
                    // batches queue up (each write is a real ~1.5s Modbus
                    // round-trip), freezing the snapshot the UI depends on.
                    // A small per-cycle cap bounds that freeze to ~a minute
                    // while still making net progress on the queue (the
                    // write_notify wakes the sleep early so remaining
                    // batches drain on the next cycles).
                    let active_discharge_owner = current_discharge_control_owner(&state).await;
                    let (pending, pending_discharge_owner) = {
                        let mut pw = state.pending_writes.lock().await;
                        take_pending_writes_for_owner(
                            &mut pw,
                            drain_cap_for(write_gap),
                            active_discharge_owner,
                        )
                    };
                    if !pending.is_empty() {
                        let landed =
                            drain_write_batches(&state, &mut client, pending, write_gap).await;
                        absorb_into_dispatch_charge(&state, &landed).await;
                        absorb_into_plan_rate(&state, &landed).await;
                    }

                    // The consumer task handles stale frames - unmatched
                    // responses (including duplicate write ACKs) are silently
                    // dropped during the read cycle. No explicit flush needed.

                    let outcome = async {
                        let gateway_scope = gateway_poll_scope(
                            identity.device_type,
                            gateway_detail_poll_countdown,
                        );
                        // Prefill the device type from the persisted serial on
                        // the first poll (when the decoder hasn't yet
                        // confirmed a model) so a known-Gateway startup can
                        // skip the wide IR 0-59 / IR 180-183 standard blocks.
                        // Model-specific blocks are still gated on the
                        // confirmed `identity.device_type` (set on the cycle
                        // after detection), so the decoder always gets a
                        // clean chance to confirm or override the prefill.
                        let prefilled_device_type: Option<DeviceType> =
                            if identity.device_type.is_none() {
                                device_type_from_serial(&settings.serial)
                            } else {
                                None
                            };
                        match client
                            .read_all_with_extras(
                                identity.device_type.as_ref(),
                                prefilled_device_type.as_ref(),
                                gateway_scope,
                            )
                            .await
                        {
                            Ok(blocks) => {
                                // Load settings from disk on a blocking thread
                                // so synchronous file I/O doesn't stall the poll
                                // loop on slow/networked filesystems. Loading here
                                // makes the persisted Meteo coordinates available
                                // before decode while retaining the existing one
                                // settings read per successful poll.
                                let poll_settings = tokio::task::spawn_blocking(
                                    crate::settings::Settings::load,
                                )
                                .await
                                .unwrap_or_default();

                                // Meteo coordinates are enough to identify
                                // physically dark periods; no weather request
                                // is made here and filtering stays disabled
                                // when the user has not configured a location.
                                let solar_position = poll_settings
                                    .weather_config
                                    .latitude
                                    .zip(poll_settings.weather_config.longitude)
                                    .and_then(|(latitude, longitude)| {
                                        calculate_solar_position(
                                            chrono::Utc::now(),
                                            latitude,
                                            longitude,
                                        )
                                    });
                                let mut snapshot = decode_snapshot_for_settled_model(
                                    &blocks,
                                    solar_position,
                                    identity.confirmed().map(|(device_type, _)| device_type),
                                );

                                // Targeted pause-register probe. Some models
                                // support the pause (HR 318, plus the window
                                // HR 319-320 on most) without polling the
                                // HR 300-359 AC-config block that carries it:
                                // the Gen3 Hybrid's full block times out on
                                // this family (#162 / commit fdd8272), the HV
                                // Gen3 / AIO Hybrid never serve it (#432), and
                                // the Gen1 and Gen2 don't have it (#433). Read
                                // it out-of-band here so a timeout can't fail
                                // the whole poll cycle; on failure carry
                                // forward the previous pause values so the UI
                                // doesn't flicker to "off". The raw read-back
                                // stays unset, so nothing that needs a fresh
                                // read (the charge cap, the authenticated
                                // pause API) acts on a stale one. After a few
                                // failures in a row the probe backs off, and
                                // keeps carrying the values forward meanwhile.
                                if let Some(count) = pause_probe_count(&snapshot) {
                                    let mut read_ok = false;
                                    if pause_probe.due() {
                                        match client
                                            .read_registers(
                                                crate::modbus::framer::RegisterType::Holding,
                                                crate::modbus::registers::HR_BATTERY_PAUSE_MODE,
                                                count,
                                            )
                                            .await
                                        {
                                            Ok(data) => {
                                                pause_probe.succeeded();
                                                read_ok = true;
                                                if count >= 3 {
                                                    crate::inverter::decoder::
                                                        decode_holding_318_320(&data, &mut snapshot);
                                                } else {
                                                    crate::inverter::decoder::
                                                        decode_holding_318(&data, &mut snapshot);
                                                }
                                            }
                                            Err(e) => {
                                                if pause_probe.failed() {
                                                    tracing::warn!(
                                                        "Pause-register read failed {PAUSE_PROBE_MAX_FAILURES} times in a row ({e}) - trying again every {PAUSE_PROBE_BACKOFF_CYCLES} polls; the pause can still be set but its state won't be read back meanwhile"
                                                    );
                                                } else {
                                                    tracing::debug!(
                                                        "Pause-register targeted read failed: {e}"
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    if !read_ok {
                                        let prev = state.primary_snapshot.lock().await;
                                        if let Some(p) = prev.as_ref() {
                                            carry_forward_pause_display(&mut snapshot, p);
                                        }
                                    }
                                    snapshot.battery_pause_read_failing =
                                        pause_probe.backed_off();
                                }

                                // Check all 60-register blocks against the known dongle
                                // memory-leak corruption fingerprint. If the dongle serves
                                // its own TCP/IP memory instead of register values, the
                                // entire poll cycle is suspect - trigger a re-poll.
                                let mut fingerprint_hits = suspicious_blocks(&blocks).peekable();
                                if fingerprint_hits.peek().is_some() {
                                    for br in fingerprint_hits {
                                        tracing::warn!(
                                            block = br.block.name,
                                            start = br.block.start,
                                            "Block matched dongle memory-leak fingerprint - re-polling",
                                        );
                                    }
                                    // Skip decode and broadcast entirely — the
                                    // registers are the dongle's own TCP memory.
                                    // Review H2: this used to report sanitized
                                    // = false, so the caller reset the streak
                                    // counter on the very cycle it should have
                                    // accumulated, and the force-reconnect path
                                    // was unreachable. The counter now lives in
                                    // the caller (see `decide_after_cycle`).
                                    return CycleOutcome::FINGERPRINT;
                                }
                                let present = OptionalBlocksPresent::from_blocks(&blocks);

                                // Confirm the model on first sight (enabling model-aware
                                // polling) and lock the snapshot to it afterwards.
                                if identity.identify(&mut snapshot, &mut client)
                                    == IdentifyOutcome::RepollNow
                                {
                                    return CycleOutcome::published(true);
                                }

                                // Probe for external CT clamp meters (device addresses
                                // 0x01-0x08). Per givenergy-modbus a meter is present when
                                // V_phase_1 (IR 60) is non-zero. Three-phase models use the
                                // built-in grid CT and batteryless devices have no battery
                                // bus, so neither is probed; single-phase 0x81xx HV hybrids
                                // still take an external MID meter.
                                //
                                // The first scan of a connection tries every address once
                                // (3 s each, no retries). After that, one missing address
                                // is tried per step on `MeterDiscovery`'s schedule, so a
                                // meter that missed the scan turns up without a restart
                                // (issue #473).
                                let probe_plan = {
                                    let present: std::collections::BTreeSet<u8> =
                                        cached_external_meters.keys().copied().collect();
                                    let eligible = external_meters_possible(identity.device_type);
                                    let expected =
                                        crate::inverter::meter_discovery::expected_addresses(
                                            poll_settings.meter_names.keys(),
                                            poll_settings
                                                .solar_arrays
                                                .iter()
                                                .map(|a| a.meter_address),
                                            snapshot.enable_ammeter || snapshot.meter_type == 1,
                                            !present.is_empty(),
                                        );
                                    meter_discovery.next(
                                        std::time::Instant::now(),
                                        eligible,
                                        &present,
                                        &expected,
                                    )
                                };
                                if let Some(plan) = probe_plan {
                                    use crate::inverter::meter_discovery::MeterProbePlan;
                                    let (addresses, first_scan): (Vec<u8>, bool) = match plan {
                                        MeterProbePlan::Scan => {
                                            tracing::info!(
                                                enable_ammeter = snapshot.enable_ammeter,
                                                meter_type = snapshot.meter_type,
                                                device_type = ?snapshot.device_type,
                                                "Probing for external CT meters..."
                                            );
                                            (crate::modbus::registers::METER_ADDRESSES.to_vec(), true)
                                        }
                                        MeterProbePlan::Address(addr) => {
                                            tracing::debug!(
                                                "Looking again for an external CT meter at 0x{addr:02X}"
                                            );
                                            (vec![addr], false)
                                        }
                                    };
                                    let found = crate::inverter::battery_reads::probe_meters(
                                        &mut client,
                                        &addresses,
                                        first_scan,
                                        &mut detected_meters,
                                        &mut cached_external_meters,
                                        &mut external_meter_failures,
                                        Duration::ZERO,
                                    )
                                    .await;
                                    if !found.is_empty() {
                                        tracing::info!(
                                            "Detected {} meter(s) at addresses: {:02X?}",
                                            detected_meters.len(), detected_meters
                                        );
                                    } else if first_scan {
                                        tracing::info!("No external CT meters detected");
                                    }
                                }

                                // Once identified, freeze both the coarse model and exact HR(0)
                                // DTC. The exact 0x81xx code carries its 6/8/10 kW rating, so
                                // allowing a later corrupt HR(0) through would lower valid power
                                // ceilings even though the displayed DeviceType remained locked.
                                if let Some((kdt, code)) = identity.confirmed()
                                {
                                    lock_snapshot_device_identity(&mut snapshot, kdt, code);
                                }

                                // Populated by the HV battery path below; consumed by
                                // derive_battery_fields_from_bms(). Hoisted here so it
                                // is available after the batteryless-skip block.
                                let mut hv_cluster: Option<
                                    crate::inverter::decoder::HvBcuCluster,
                                > = None;

                                // --- Battery BMS module reads ---
                                //
                                // Two distinct battery protocols exist in the GivEnergy
                                // ecosystem (see `battery_reads`): LV packs answer at 0x32+,
                                // HV stacks via BCU 0x70+ / BMU 0x50+. Device type decides
                                // which path runs; batteryless devices (Gateway, EMS,
                                // PvInverter) skip entirely - the Gateway aggregation bank
                                // decoder populates their battery fields, EMS/PvInverter
                                // have none.
                                if !identity.device_type.is_some_and(|dt| dt.is_batteryless()) {
                                    if identity.device_type.is_some_and(|dt| dt.uses_hv_battery()) {
                                        hv_cluster = crate::inverter::battery_reads::read_hv_battery(
                                            &mut client,
                                            &mut hv_stacks,
                                            identity.device_type,
                                            &mut snapshot,
                                            crate::inverter::battery_reads::DEVICE_READ_PACE,
                                        )
                                        .await;
                                    } else {
                                        crate::inverter::battery_reads::read_lv_batteries(
                                            &mut client,
                                            &state,
                                            &mut snapshot,
                                            &mut known_battery_addrs,
                                        )
                                        .await;
                                    }
                                }

                                // --- External CT meter reads ---
                                // Read all previously detected meters on every poll cycle.
                                // If a meter stops responding, we skip it silently.
                                crate::inverter::battery_reads::read_external_meters(
                                    &mut client,
                                    &detected_meters,
                                    &mut cached_external_meters,
                                    &mut external_meter_failures,
                                    crate::inverter::battery_reads::DEVICE_READ_PACE,
                                )
                                .await;
                                snapshot.meters = merge_external_meters(
                                    std::mem::take(&mut snapshot.meters),
                                    &detected_meters,
                                    &cached_external_meters,
                                );

                                // If inverter IR(59) was 0, recalculate SOC from the
                                // capacity-weighted average of ALL battery modules (now
                                // that additional batteries have been read).
                                crate::inverter::battery_reads::apply_aggregate_soc(&mut snapshot);

                                // Override battery temperature from BMS data for all
                                // device types (IR(56) is frequently garbage - #48).
                                // For three-phase inverters, also derives battery capacity
                                // and max power from the BMS data since those are absent
                                // from the inverter register blocks entirely.
                                derive_battery_fields_from_bms(&mut snapshot, hv_cluster.as_ref());

                                // The inverter's built-in calibration (HR 29) is
                                // offered on single-phase LV models, whatever the
                                // BMS firmware (issue #477).
                                snapshot.supports_battery_calibration =
                                    snapshot.device_type.supports_manual_battery_calibration();

                                // Store latest snapshot.
                                // Sanitize against physically impossible values first.
                                // Skip delta checks during the grace period after connect.
                                let in_grace = readings_since_connect < GRACE_READINGS;
                                let (sanitized, prev_modules) = {
                                    let prev = state.primary_snapshot.lock().await;
                                    // Only sanitize_snapshot's verdict may mark
                                    // the cycle corrupt and trigger the
                                    // immediate re-poll. Review H3: carry-forward
                                    // of a block that was deliberately not
                                    // polled (Gateway fast scope reads only the
                                    // live-telemetry IR blocks) or failed its
                                    // single non-fatal attempt is normal
                                    // operation, not corruption — treating it
                                    // as such made Gateway installs re-poll
                                    // back-to-back with no sleep (~10× the
                                    // intended poll rate).
                                    crate::inverter::decoder::apply_lv_bms_lifetime_totals(
                                        &mut snapshot,
                                        prev.as_ref(),
                                    );
                                    let s = sanitize_snapshot(&mut snapshot, prev.as_ref(), in_grace, &mut pending_mode, &mut delta_corrections, &mut suspect_counts, &mut rate_release_counts);
                                    carry_forward_absent_blocks(&mut snapshot, prev.as_ref(), &present);
                                    track_ac_config_pause_read(
                                        &mut ac_config_pause_reads,
                                        &mut snapshot,
                                        present.ac_config,
                                    );
                                    let mods = prev.as_ref().map(|p| p.battery_modules.clone());
                                    (s, mods)
                                };
                                carry_forward_battery_modules_with(&mut snapshot, prev_modules.as_deref());

                                if snapshot.device_type == DeviceType::Gateway {
                                    gateway_detail_poll_countdown = next_gateway_detail_countdown(
                                        gateway_detail_poll_countdown,
                                    );
                                }

                                // Grace-period baseline hardening: capture this
                                // reading's cumulative counters, and on the final
                                // grace reading replace them with the median of all
                                // grace samples. This prevents a single corrupted
                                // grace reading from poisoning the delta baseline.
                                if in_grace {
                                    grace_cumulative_samples
                                        .push(GraceCumulativeSamples::from_snapshot(&snapshot));
                                    if readings_since_connect == GRACE_READINGS - 1
                                        && grace_cumulative_samples.len() >= 2
                                    {
                                        let median =
                                            GraceCumulativeSamples::median(&grace_cumulative_samples);
                                        tracing::info!(
                                            n = grace_cumulative_samples.len(),
                                            consumption_samples = ?grace_cumulative_samples
                                                .iter()
                                                .map(|s| s.today_consumption_kwh)
                                                .collect::<Vec<_>>(),
                                            median_consumption = median.today_consumption_kwh,
                                            "Grace period complete - cumulative baseline set to median of grace readings"
                                        );
                                        median.apply_to(&mut snapshot);
                                    }
                                }

                                readings_since_connect = readings_since_connect.saturating_add(1);

                                if readings_since_connect == 1 {
                                    tracing::info!(
                                        soc = snapshot.soc,
                                        solar_w = snapshot.solar_power,
                                        battery_w = snapshot.battery_power,
                                        grid_w = snapshot.grid_power,
                                        "First poll read after connect - data is flowing"
                                    );
                                }
                                // All time-driven automations use the same
                                // validated inverter-local minute. A host
                                // local-time fallback is used only when the
                                // inverter clock registers are unavailable.
                                let host_now = chrono::Local::now();
                                let host_minute = host_now.hour() as u16 * 60 + host_now.minute() as u16;
                                let inverter_minute =
                                    crate::inverter::state_machines::authoritative_minute_of_day(
                                        &snapshot,
                                        host_minute,
                                    );
                                if crate::inverter::state_machines::inverter_minute_of_day(
                                    &snapshot,
                                )
                                .is_none()
                                    && !inverter_time_fallback_logged
                                {
                                    tracing::warn!(
                                        "Automation: inverter clock unavailable — falling back to host local time"
                                    );
                                    inverter_time_fallback_logged = true;
                                }
                                // The inverter resets its Today counters at
                                // midnight by its own clock, so a wrong clock
                                // makes them reset at the wrong time. Diagnostic
                                // only: nothing is corrected automatically.
                                let clock_skew =
                                    crate::inverter::state_machines::inverter_clock_skew_minutes(
                                        &snapshot.inverter_time,
                                        host_now.naive_local(),
                                    );
                                if crate::inverter::state_machines::clock_skew_warning_due(
                                    clock_skew,
                                    inverter_clock_skew_logged,
                                ) {
                                    tracing::warn!(
                                        inverter_time = %snapshot.inverter_time,
                                        host_time = %host_now.format("%Y-%m-%d %H:%M:%S"),
                                        skew_minutes = clock_skew.unwrap_or_default(),
                                        "Inverter clock is out by {} minutes - its Today energy counters will reset at the wrong time. Use Sync Time to correct it.",
                                        clock_skew.unwrap_or_default()
                                    );
                                    inverter_clock_skew_logged = true;
                                }
                                // A battery calibration cycle (issue #418) owns the
                                // charge target, rates, reserve and schedule until it
                                // has put them back: the automations that write those
                                // directly (auto-winter, Adaptive Charge, plan
                                // auto-refresh/apply, the floor guard, the dispatch
                                // hold) sit out while it runs. Cosy, Agile and Timed
                                // Export defer to its arbiter claim.
                                let calibrating = state.calibration_run.lock().await.is_some();
                                // A Gateway keeps its own copy of the battery settings
                                // and doesn't pass writes on to the AIO (issue #428):
                                // there every battery automation sits out, picking up
                                // again once HEM is connected to the AIO.
                                let reaches_battery =
                                    snapshot.device_type.battery_controls_reach_battery();
                                let sit_out = calibrating || !reaches_battery;

                                // ---- Auto winter mode (issue #515) ----
                                {
                                    use crate::inverter::auto_winter::{
                                        self, AutoWinterBlocker, AutoWinterFacts,
                                    };
                                    let config = state.auto_winter_config.lock().await.clone();
                                    let now = chrono::Utc::now().timestamp();
                                    // Another owner of the battery, by priority. Cosy and
                                    // Agile count only while they are charging (last poll's
                                    // reading; they are set later in this one): between
                                    // windows slot 1 is free.
                                    let prior = state.latest_snapshot.lock().await.clone();
                                    let blocker = if calibrating {
                                        Some(AutoWinterBlocker::Calibration)
                                    } else if state.force_charge_revert.lock().await.is_some()
                                        || state.force_charge_restoration.lock().await.is_some()
                                    {
                                        Some(AutoWinterBlocker::ManualForce)
                                    } else if state.load_limiter_state.lock().await.is_actively_pausing()
                                        || state
                                            .temperature_limiter_state
                                            .lock()
                                            .await
                                            .is_actively_pausing()
                                    {
                                        Some(AutoWinterBlocker::Safety)
                                    } else if poll_settings.adaptive_charge_enabled
                                        && state
                                            .adaptive_charge_state
                                            .lock()
                                            .await
                                            .active_period()
                                            .is_some()
                                    {
                                        Some(AutoWinterBlocker::Adaptive)
                                    } else if prior
                                        .as_ref()
                                        .is_some_and(|s| s.cosy_active || s.agile_active)
                                    {
                                        Some(AutoWinterBlocker::TariffAutomation)
                                    } else if state.dispatch_charge.lock().await.run.is_some() {
                                        Some(AutoWinterBlocker::DispatchTopUp)
                                    } else {
                                        None
                                    };
                                    let mut aw_state = state.auto_winter_state.lock().await;
                                    let mut run = state.auto_winter_run.lock().await;
                                    let before = run.clone();
                                    let mut writes = if sit_out {
                                        // The calibration cycle captured slot 1 under a
                                        // burst as its baseline (`with_baseline_slot`)
                                        // and puts it back itself.
                                        if calibrating {
                                            auto_winter::hand_over(
                                                &mut run,
                                                AutoWinterBlocker::Calibration,
                                            );
                                        }
                                        Vec::new()
                                    } else {
                                        auto_winter::step(
                                            &snapshot,
                                            &config,
                                            &mut aw_state,
                                            &mut run,
                                            &AutoWinterFacts {
                                                now,
                                                inverter_minute,
                                                blocker,
                                            },
                                        )
                                        .writes
                                    };

                                    // Tag the snapshot so the frontend knows whether a
                                    // charge burst is warming the battery now.
                                    snapshot.auto_winter_active = matches!(
                                        *aw_state,
                                        AutoWinterState::Warming
                                            | AutoWinterState::WarmPending { .. }
                                    ) && auto_winter::burst_running(&run, now);
                                    drop(aw_state);
                                    // Load cosy_enabled from settings so the frontend
                                    // knows cosy is configured even between slots.
                                    // (cosy_active is set later, AFTER the cosy state
                                    // machine runs, so the broadcast reflects the
                                    // post-transition value.)
                                    snapshot.cosy_enabled = poll_settings.cosy_enabled;
                                    // A dongle reset the user hasn't answered yet
                                    // (issue #397); also loads the watch on first use.
                                    crate::inverter::schedule_reset::stamp_snapshot(
                                        &state,
                                        &poll_settings,
                                        &mut snapshot,
                                    )
                                    .await;
                                    // The Forecast page tailors its plan note to
                                    // whether the nightly slot auto-refresh owns
                                    // charge slot 1.
                                    snapshot.forecast_plan_auto_refresh =
                                        poll_settings.forecast_plan_auto_refresh;
                                    // Where Spread Charge has lowered the charge
                                    // limit, and until when (issue #508).
                                    snapshot.plan_charge_limit_back_at =
                                        plan_charge_limit_back_at(&state).await;
                                    // Same for the user-configured auto-apply
                                    // trigger — the Control page's "slot 1 is
                                    // planner-owned" banner treats either as
                                    // planner ownership.
                                    snapshot.forecast_plan_auto_apply_enabled =
                                        poll_settings.forecast_plan_auto_apply_enabled;
                                    // `agile_enabled` is the legacy boolean mirror of
                                    // `agile_scope != Off`. The slot-based Agile block
                                    // later in this poll updates both `agile_enabled`
                                    // and the new `agile_scope` field from the
                                    // authoritative scope — see below.
                                    snapshot.agile_enabled = poll_settings.agile_enabled;
                                    snapshot.agile_scope =
                                        crate::settings::agile_scope_for_settings(&poll_settings);

                                    // Save what is about to be on the inverter (or what
                                    // has been put back) before any write goes out, on
                                    // the blocking pool so file I/O can't stall the poll
                                    // task. A window whose baseline can't be saved is not
                                    // sent: a restart would find a slot it can't restore.
                                    if run.burst != before.burst || run.legacy != before.legacy {
                                        let to_save = run.clone();
                                        let saved = tokio::task::spawn_blocking(move || {
                                            persist_auto_winter_run(&to_save)
                                        })
                                        .await
                                        .unwrap_or_else(|e| Err(e.to_string()));
                                        if let Err(e) = saved {
                                            tracing::warn!(
                                                "Auto winter: couldn't save the charge slot to put back, not charging: {e}"
                                            );
                                            if run.burst.is_some() && run.burst != before.burst {
                                                run.burst = before.burst.clone();
                                                writes.clear();
                                            }
                                        }
                                    }
                                    drop(run);

                                    if !writes.is_empty() {
                                        write_registers_to_inverter(
                                            &mut client,
                                            &writes,
                                            "Auto winter",
                                        )
                                        .await;
                                    }
                                }

                                // ---- Adaptive Charge mode (issue #234) ----
                                {
                                    let mut adaptive_state =
                                        state.adaptive_charge_state.lock().await;
                                    let mut adaptive_saved =
                                        state.adaptive_charge_saved.lock().await;
                                    let saved_before = adaptive_saved.clone();
                                    let outcome = if sit_out {
                                        crate::inverter::state_machines::AdaptiveChargeOutcome {
                                            write: None,
                                            desired_rate_percent: None,
                                        }
                                    } else {
                                        // While Spread Charge holds the limit down,
                                        // Adaptive Charge's baseline is the user's value,
                                        // not the lowered one (issue #508).
                                        check_adaptive_charge(
                                            &crate::inverter::plan_rate::with_baseline_limit(
                                                state.plan_rate.lock().await.run.as_ref(),
                                                &snapshot,
                                            ),
                                            &poll_settings.adaptive_charge_config,
                                            poll_settings.adaptive_charge_enabled,
                                            &mut adaptive_state,
                                            &mut adaptive_saved,
                                            inverter_minute,
                                        )
                                    };

                                    snapshot.charging_mode =
                                        crate::settings::charging_mode_for_settings(&poll_settings);
                                    snapshot.adaptive_charge_enabled =
                                        poll_settings.adaptive_charge_enabled;
                                    snapshot.adaptive_charge_state =
                                        adaptive_state.api_name().to_string();
                                    snapshot.adaptive_charge_period =
                                        adaptive_state.active_period();
                                    snapshot.adaptive_charge_desired_rate_percent =
                                        outcome.desired_rate_percent;

                                    let saved_after = adaptive_saved.clone();
                                    drop(adaptive_state);
                                    drop(adaptive_saved);

                                    if saved_before != saved_after {
                                        // Persist the adaptive baseline atomically so a
                                        // concurrent mode/config save cannot be overwritten
                                        // by this poll's older settings snapshot.
                                        if let Err(e) = settings_update_blocking(move |s| {
                                            s.adaptive_charge_saved_limit = saved_after;
                                        })
                                        .await
                                        {
                                            tracing::warn!(
                                                "Failed to persist Adaptive Charge baseline: {e}"
                                            );
                                        }
                                    }

                                    if let Some(write) = outcome.write {
                                        match client
                                            .write_register(write.address, write.value)
                                            .await
                                        {
                                            Ok(()) => tracing::info!(
                                                state = snapshot.adaptive_charge_state,
                                                register = write.address,
                                                value = write.value,
                                                "Adaptive Charge updated charge limit"
                                            ),
                                            Err(e) => tracing::error!(
                                                register = write.address,
                                                value = write.value,
                                                "Adaptive Charge write failed: {e}"
                                            ),
                                        }
                                        tokio::time::sleep(write_gap).await;
                                    }
                                }

                                // ---- Forecast plan auto-refresh / auto-apply (issue #283) ----
                                // Keep charge slot 1 matched to a freshly computed plan
                                // shortly before each cheap period. Auto-apply (with its
                                // notification) supersedes the fixed nightly refresh, so
                                // the slot gets one machine write per day. The due-checks,
                                // the plan-to-writes translation and the once-a-day
                                // Adaptive Charge warnings are in `forecast_plan`.
                                let plan_now = chrono::Local::now();
                                if !sit_out {
                                    crate::inverter::forecast_plan::run_plan_refresh(
                                        &state,
                                        &poll_settings,
                                        &snapshot,
                                        plan_now,
                                    )
                                    .await;
                                    crate::inverter::forecast_plan::run_plan_auto_apply(
                                        &state,
                                        &poll_settings,
                                        &snapshot,
                                        plan_now,
                                    )
                                    .await;
                                }
                                // Re-plan when Octopus moves a smart charge
                                // after that write (issue #404). It sees
                                // `sit_out` itself so a change stays pending.
                                crate::inverter::forecast_plan::run_plan_replan(
                                    &state,
                                    &poll_settings,
                                    &snapshot,
                                    plan_now,
                                    sit_out,
                                )
                                .await;
                                // Record the Planner's decision shortly before the
                                // cheap window for the plan history (issue #361),
                                // unless an automation above already did today.
                                crate::inverter::forecast_plan::run_plan_snapshot(
                                    &state,
                                    &poll_settings,
                                    &snapshot,
                                    plan_now,
                                )
                                .await;
                                // Report the level a planned hold charge
                                // reached when its window ends (issue #507).
                                // Read-only, so it never sits out.
                                crate::inverter::plan_outcome::run_plan_outcome(
                                    &state,
                                    &poll_settings,
                                    &snapshot,
                                    plan_now,
                                )
                                .await;

                                // ---- Solar arrays (issue #110) ----
                                // Stamp the per-array "% of max" summary from
                                // settings so every page that reads the
                                // snapshot (Solar / Power / Summary) can show
                                // output as a percentage of rated kWp without
                                // each component re-fetching settings.
                                stamp_solar_array_fields(&mut snapshot, &poll_settings);

                                // ---- CT-meter solar authority (issue #277) ----
                                // When any external CT meter is labelled as a
                                // solar array, the CT clamp is the authoritative
                                // solar measurement (the inverter's PV registers
                                // only mirror it with their own refresh cadence).
                                // Override solar_power / today_solar_kwh from the
                                // meters so Overview, wheel, history and alerts
                                // all agree by construction. Baselines for the
                                // per-meter "today" energy deltas persist in
                                // settings; persist whenever they change.
                                {
                                    let mut solar_baselines =
                                        poll_settings.solar_meter_baselines.clone();
                                    let reseeded = apply_ct_solar_authority(
                                        &mut snapshot,
                                        &poll_settings,
                                        &mut solar_baselines,
                                        &mut solar_ct_recovery,
                                        chrono::Local::now().naive_local(),
                                    );
                                    if reseeded || solar_baselines
                                        != poll_settings.solar_meter_baselines
                                    {
                                        let persistence = tokio::task::spawn_blocking(move || {
                                            persist_solar_meter_baselines(solar_baselines)
                                        })
                                        .await
                                        .map_err(|error| format!("settings worker failed: {error}"))
                                        .and_then(|result| result);
                                        if let Err(e) = persistence {
                                            tracing::warn!(
                                                "Failed to persist solar meter baselines: {e}"
                                            );
                                        }
                                    }
                                }

                                // Select one owner for the shared discharge-control domain
                                // before any of the mode writers below issue Modbus I/O.
                                // Queued API requests and state carried from the previous
                                // snapshot are included first; the fresh snapshot then adds
                                // newly-observed safety, pause, force, and Timed Export claims.
                                let mut discharge_arbiter = DischargeControlArbiter::default();
                                if let Some(owner) = pending_discharge_owner {
                                    discharge_arbiter.request(owner);
                                }

                                // Whether Intelligent Octopus Go is smart-charging the car
                                // now, by a dispatch list fresh enough to trust (#394).
                                let in_dispatch = {
                                    let now = chrono::Utc::now();
                                    let dispatches = state.octopus_dispatches.lock().await;
                                    // After a restart mid-hold, the first check has not
                                    // run yet: keep holding rather than restore Eco and
                                    // re-pause when the list arrives.
                                    (dispatches.hold_now(now) || dispatches.holding_for_restart(now))
                                        && !sit_out
                                };
                                let safety_demand = {
                                    let load_config =
                                        state.load_limiter_config.lock().await.clone();
                                    let load_state = state.load_limiter_state.lock().await.clone();
                                    let temperature_config =
                                        state.temperature_limiter_config.lock().await.clone();
                                    let temperature_state =
                                        state.temperature_limiter_state.lock().await.clone();
                                    let dispatch_state =
                                        state.dispatch_hold_state.lock().await.clone();
                                    let already_pausing = load_state.is_actively_pausing()
                                        || temperature_state.is_actively_pausing()
                                        || dispatch_state.is_actively_pausing();
                                    let mut preview_temperature_state = temperature_state;
                                    let mut preview_load_state = load_state;
                                    let mut preview_dispatch_state = dispatch_state;
                                    let mut preview_dispatch_retry =
                                        state.dispatch_hold_retry.lock().await.clone();
                                    let mut preview_native_retry =
                                        state.native_pause_retry.lock().await.clone();
                                    let mut preview_native_hold =
                                        state.native_pause_hold.lock().await.clone();
                                    let mut preview_saved =
                                        state.load_limiter_saved.lock().await.clone();
                                    let external_pause =
                                        state.pause_mode_revert.lock().await.is_some();
                                    let preview_manual_pause = *state.manual_pause.lock().await;
                                    // Last poll's wish: the cap decides later in this
                                    // poll, and leaving it out would preview its
                                    // pause being released.
                                    let preview_charge =
                                        state.charge_cap.lock().await.runtime.request;
                                    let preview_borrowed_prior = hr318_borrow(&state).await;
                                    let mut preview_charge_blocked = false;
                                    let preview_writes = quietly(|| {
                                        evaluate_pause_limiters(
                                            &snapshot,
                                            PauseLimiters {
                                                temperature_config: &temperature_config,
                                                temperature_state: &mut preview_temperature_state,
                                                load_config: &load_config,
                                                load_state: &mut preview_load_state,
                                                dispatch_state: &mut preview_dispatch_state,
                                                dispatch_retry: &mut preview_dispatch_retry,
                                                native_retry: &mut preview_native_retry,
                                                native_hold: &mut preview_native_hold,
                                                saved: &mut preview_saved,
                                                manual_pause: preview_manual_pause,
                                                external_pause,
                                                charge: preview_charge,
                                                charge_blocked: &mut preview_charge_blocked,
                                                borrowed_prior: preview_borrowed_prior,
                                            },
                                            in_dispatch,
                                            poll_settings.poll_interval,
                                            inverter_minute,
                                            false,
                                        )
                                    });
                                    // The cap's own writes stop charging only and
                                    // claim no discharge control.
                                    let preview_writes: Vec<_> = preview_writes
                                        .into_iter()
                                        .filter(|(label, _)| {
                                            *label
                                                != crate::inverter::state_machines::NATIVE_CHARGE_CAP_LABEL
                                        })
                                        .collect();
                                    let limiter_active = preview_load_state
                                        .is_actively_pausing()
                                        || preview_temperature_state.is_actively_pausing();
                                    (reaches_battery
                                        && (already_pausing || !preview_writes.is_empty()))
                                    .then(|| pause_writes_owner(&preview_writes, limiter_active))
                                };
                                if let Some(owner) = safety_demand {
                                    discharge_arbiter.request(owner);
                                }

                                if crate::inverter::state_machines::hr318_blocks_discharge(
                                    &snapshot,
                                    inverter_minute,
                                ) || matches!(
                                    snapshot.battery_mode,
                                    BatteryMode::EcoPaused | BatteryMode::ExportPaused
                                )
                                {
                                    discharge_arbiter.request(DischargeControlOwner::ExplicitPause);
                                }

                                let force_charge_in_progress =
                                    state.force_charge_revert.lock().await.is_some();
                                let force_discharge_in_progress =
                                    state.force_discharge_revert.lock().await.is_some();
                                if force_charge_in_progress || force_discharge_in_progress {
                                    discharge_arbiter.request(DischargeControlOwner::ManualForce);
                                }
                                if calibrating {
                                    discharge_arbiter.request(DischargeControlOwner::Calibration);
                                }

                                let timed_export_candidate = {
                                    let config = state.timed_export_config.lock().await.clone();
                                    let machine_state =
                                        state.timed_export_state.lock().await.clone();
                                    crate::inverter::state_machines::timed_export_claims_discharge(
                                        &config,
                                        &machine_state,
                                        &snapshot,
                                        inverter_minute,
                                    )
                                };
                                if timed_export_candidate {
                                    discharge_arbiter.request(DischargeControlOwner::TimedExport);
                                }
                                if matches!(snapshot.battery_mode, BatteryMode::TimedDemand)
                                    && !snapshot.agile_active
                                    && !snapshot.cosy_active
                                    && !*state.cosy_active.lock().await
                                {
                                    // A Timed Demand snapshot with no
                                    // automation claiming it is a manual
                                    // mode. Keep Agile/Cosy from taking over
                                    // an externally-selected mode until the
                                    // user explicitly changes it.
                                    discharge_arbiter
                                        .request(DischargeControlOwner::ManualMode);
                                }

                                // Track same-cycle writes that can enable discharge. The
                                // temperature limiter runs last and reasserts its pause when
                                // the current snapshot cannot yet reflect one of these writes.
                                let mut discharge_control_may_override_pause = false;

                                // ---- Force Charge / Force Discharge auto-revert ----
                                // Bounded force actions restore their captured baseline
                                // once the slot closes (see the functions' docs).
                                if reaches_battery {
                                    run_force_charge_auto_revert(
                                        &state,
                                        &mut client,
                                        &snapshot,
                                        &mut discharge_arbiter,
                                        write_gap,
                                    )
                                    .await;
                                    if let Some(may_override) = run_force_discharge_auto_revert(
                                        &state,
                                        &mut client,
                                        &mut snapshot,
                                        &mut discharge_arbiter,
                                        write_gap,
                                    )
                                    .await
                                    {
                                        discharge_control_may_override_pause = may_override;
                                    }
                                }

                                // ---- Battery calibration cycle (issue #418) ----
                                // Waits (writes nothing) while a thermal or load
                                // limiter outranks it; otherwise applies whatever of
                                // its current phase has not read back.
                                if calibrating {
                                    let may_write = discharge_arbiter
                                        .request(DischargeControlOwner::Calibration);
                                    let writes = crate::inverter::calibration::advance(
                                        &state,
                                        &snapshot,
                                        chrono::Utc::now().timestamp_millis(),
                                        !may_write,
                                    )
                                    .await;
                                    if !writes.is_empty() {
                                        discharge_control_may_override_pause = true;
                                        write_registers_fail_fast_with_gap(
                                            &mut client,
                                            &writes,
                                            "Battery calibration",
                                            write_gap,
                                        )
                                        .await;
                                        pause_registers_written_by(&mut snapshot, &writes);
                                    }
                                }

                                // ---- Charge cap (issue #426) ----
                                // Decides whether to pause charging (HR 318 mode
                                // 1) at the cap and let go below the resume level,
                                // or whenever a charge slot, Force Charge or
                                // calibration wants the battery charging. The
                                // shared native-pause record applies it with the
                                // limiters below (issue #529, phase 4).
                                {
                                    // Read fresh, after this poll's reverts, and one
                                    // lock at a time.
                                    let force_charge =
                                        state.force_charge_revert.lock().await.is_some();
                                    let force_discharge =
                                        state.force_discharge_revert.lock().await.is_some();
                                    let pause_revert =
                                        state.pause_mode_revert.lock().await.is_some();
                                    let context = crate::inverter::charge_cap::context_for(
                                        &snapshot,
                                        inverter_minute,
                                        calibrating,
                                        force_charge,
                                        force_discharge,
                                        pause_revert,
                                    );
                                    crate::inverter::charge_cap::advance(
                                        &state, &snapshot, context,
                                    )
                                    .await;
                                }

                                // ---- Timed Export state machine ----
                                //
                                // Issue #289: Eco is the normal baseline outside
                                // Timed Export windows. The reconciler manages
                                // HR27 + the model-routed discharge-enable
                                // register at window boundaries:
                                // - Entry: HR27=0, then enable=1 (HR59 / HR1122)
                                // - Exit: enable=0, then HR27=1
                                //
                                // Transitions are confirmed from later poll
                                // snapshots, not assumed when writes are queued.
                                //
                                // Lock discipline (code-review finding): the
                                // decision is computed from *cloned* state under
                                // short-lived guards, all guards are dropped
                                // before any Modbus I/O or sleep, and the outcome
                                // is written back under a fresh brief guard. No
                                // Timed Export mutex is ever held across `.await`
                                // points — the old state→config→rearm ordering
                                // deadlocked against `GET /api/timed-export`'s
                                // reverse order.
                                //
                                // `timed_export_owns_discharge` records whether
                                // the machine owns the discharge-control
                                // registers this cycle; lower-priority automations
                                // (Cosy exit's Eco restore, Agile) defer to it.
                                let mut timed_export_owns_discharge = false;
                                {
                                    // All automation boundaries share the
                                    // validated inverter-local minute computed
                                    // above, including Timed Export.
                                    let minute_of_day = inverter_minute;

                                    // Skip Timed Export management whenever a
                                    // higher-priority owner won this cycle.
                                    // Force Charge is included here too: its
                                    // mode writes can clobber HR27/HR59 even
                                    // though it does not discharge itself.
                                    // Exception (see
                                    // `timed_export_machine_allowed`): a
                                    // register-derived Timed Demand claim
                                    // must not block the reconciler while
                                    // the managed schedule is enabled —
                                    // that readback is exactly what re-arming
                                    // firmware leaves behind outside a
                                    // window.
                                    // Every read, so a clash's alert knows
                                    // whether charging was on before it (#501).
                                    state
                                        .export_clash
                                        .lock()
                                        .await
                                        .observe_read(&snapshot, chrono::Utc::now().timestamp());
                                    let managed_schedule_live =
                                        state.timed_export_config.lock().await.schedule_enabled;
                                    if reaches_battery
                                        && timed_export_machine_allowed(
                                            discharge_arbiter,
                                            managed_schedule_live,
                                        )
                                    {
                                        // Short-lived guards: clone the inputs and
                                        // drop every guard before any I/O.
                                        let (
                                            te_state_at_decision,
                                            mut te_config,
                                            te_rearm_at_decision,
                                            te_rearm_generation_at_decision,
                                        ) = {
                                            let te_state =
                                                state.timed_export_state.lock().await.clone();
                                            let mut te_config =
                                                state.timed_export_config.lock().await.clone();
                                            // The durable stop-pending marker lives in
                                            // settings + the atomic mirror; overlay it here so
                                            // every reconciler decision this poll sees the
                                            // current value even if an API flipped it since
                                            // the mirror struct was last written. Suppressed
                                            // while an API mutation holds the action lock —
                                            // that handler is draining its own exit batches.
                                            te_config.stop_pending =
                                                effective_timed_export_stop_pending(&state).await;
                                            let te_rearm = state.timed_export_rearm.lock().await;
                                            let te_rearm_generation = state
                                                .timed_export_rearm_generation
                                                .load(std::sync::atomic::Ordering::Acquire);
                                            (
                                                te_state,
                                                te_config,
                                                te_rearm.clone(),
                                                te_rearm_generation,
                                            )
                                        };
                                        let mut te_state = te_state_at_decision.clone();
                                        let mut te_rearm = te_rearm_at_decision.clone();

                                        // Where the firmware ignores Minimum SOC,
                                        // end HEM's export at Minimum SOC or the
                                        // Battery Cutoff, whichever is higher: its
                                        // window counts as over for the rest of it
                                        // (issue #541).
                                        let local_now =
                                            crate::inverter::export_once::snapshot_local_now(&snapshot);
                                        let booking_exporting = snapshot.ignores_minimum_soc
                                            && te_state == crate::inverter::state_machines::TimedExportState::Active
                                            && crate::inverter::export_once::booking_exporting(local_now)
                                                .await;
                                        te_config.floor_ended_slot =
                                            state.timed_export_floor.lock().await.observe(
                                                &te_config,
                                                &te_state,
                                                &snapshot,
                                                minute_of_day,
                                                local_now,
                                                booking_exporting,
                                            );

                                        // Standing back from another
                                        // controller's export set-up (issue
                                        // #501): log it once, and alert when
                                        // it has stopped a charge.
                                        if let Some(other) =
                                            crate::inverter::state_machines::stands_back_for_other_export(
                                                &te_config,
                                                &te_state,
                                                &snapshot,
                                                minute_of_day,
                                            )
                                        {
                                            crate::inverter::export_clash::note_export_clash(
                                                &state,
                                                &snapshot,
                                                minute_of_day,
                                                &other,
                                                crate::inverter::export_clash::ClashRead::Poll,
                                            )
                                            .await;
                                        }

                                        let repair_confirmed = timed_export_repair_reads.judge(
                                            timed_export_previous_repair_read,
                                            crate::inverter::state_machines::outside_window_repair_candidate(
                                                &te_config,
                                                &te_state,
                                                &snapshot,
                                                minute_of_day,
                                            ),
                                            &snapshot,
                                        );
                                        let decision = crate::inverter::state_machines::check_timed_export(
                                            &snapshot,
                                            &te_config,
                                            &mut te_state,
                                            minute_of_day,
                                            identity.device_type.unwrap_or_default(),
                                            last_timed_export_write_outcome,
                                            crate::inverter::state_machines::RepairReadContext {
                                                rearm_observation_in_progress: te_rearm.is_observing(),
                                                repair_confirmed,
                                            },
                                        );

                                        if let Some(msg) = &decision.log_message {
                                            tracing::info!("Timed Export: {}", msg);
                                        }

                                        // Issue the transition writes fail-fast: a
                                        // rejected write aborts the remaining writes
                                        // in the batch so a failed slot restore can
                                        // never be followed by the export-arm write.
                                        let mut write_outcome =
                                            crate::inverter::state_machines::TimedExportWriteOutcome::NoneIssued;
                                        if !decision.writes.is_empty()
                                            && timed_export_machine_may_write(
                                                &mut discharge_arbiter,
                                                managed_schedule_live,
                                            )
                                        {
                                            discharge_control_may_override_pause = true;
                                            // Shared fail-fast helper: correct
                                            // remaining-write count on failure and no
                                            // idle trailing sleep after the final write.
                                            let ok = write_registers_fail_fast_with_gap(
                                                &mut client,
                                                &decision.writes,
                                                "Timed Export transition",
                                                write_gap,
                                            )
                                            .await;
                                            write_outcome = if ok {
                                                crate::inverter::state_machines::TimedExportWriteOutcome::Succeeded
                                            } else {
                                                crate::inverter::state_machines::TimedExportWriteOutcome::Failed
                                            };
                                        }
                                        last_timed_export_write_outcome = write_outcome;

                                        // ---- HR59 re-arm detection (issue #289) ----
                                        //
                                        // Anchored to a completed HEM exit:
                                        // observation of an unsolicited re-arm only
                                        // begins after our exit writes landed and
                                        // readback confirmed the enable register
                                        // off. See `TimedExportRearmDetector`.
                                        if !te_config.device_rearm_confirmed {
                                            if decision.is_exit_transition
                                                && !decision.writes.is_empty()
                                            {
                                                te_rearm.note_exit_written();
                                            }
                                            let outside_window = !te_config.exports_at(minute_of_day);
                                            let hem_boundary_write_pending = te_state.is_boundary_pending();
                                            // Another controller's imminent
                                            // export set-up isn't firmware
                                            // re-arming HR59 (issue #501).
                                            let rearm_confirmed = crate::inverter::state_machines::observe_rearm(
                                                &mut te_rearm,
                                                outside_window,
                                                &snapshot,
                                                minute_of_day,
                                                hem_boundary_write_pending,
                                            );
                                            if rearm_confirmed {
                                                tracing::warn!(
                                                    polls = crate::inverter::state_machines::TIMED_EXPORT_REARM_CONFIRM_POLLS,
                                                    "Timed Export: firmware re-arms HR59 while slots are populated — \
                                                     activating clear/restore fallback"
                                                );
                                                te_config.device_rearm_confirmed = true;
                                                // Persist the learned fallback so it
                                                // survives restarts. Settings::update
                                                // is sync I/O but cheap (one small
                                                // JSON file).
                                                let _ = settings_update_blocking(|s| {
                                                    s.timed_export_slots_require_clear = true;
                                                })
                                                .await;
                                                // Classification alone leaves the
                                                // re-armed state unresolved: run the
                                                // fallback exit sequence immediately
                                                // (clear physical slots → disarm →
                                                // restore Eco) instead of waiting
                                                // for the next boundary.
                                                let mut te_state_fallback = te_state.clone();
                                                let fallback = crate::inverter::state_machines::check_timed_export(
                                                    &snapshot,
                                                    &te_config,
                                                    &mut te_state_fallback,
                                                    minute_of_day,
                                                    identity.device_type.unwrap_or_default(),
                                                    crate::inverter::state_machines::TimedExportWriteOutcome::NoneIssued,
                                                    crate::inverter::state_machines::RepairReadContext {
                                                        rearm_observation_in_progress: false,
                                                        repair_confirmed: true,
                                                    },
                                                );
                                                te_state = te_state_fallback;
                                                if !fallback.writes.is_empty() {
                                                    let succeeded =
                                                        write_registers_fail_fast_with_gap(
                                                            &mut client,
                                                            &fallback.writes,
                                                            "Timed Export fallback repair",
                                                            write_gap,
                                                        )
                                                        .await;
                                                    last_timed_export_write_outcome = if succeeded {
                                                        crate::inverter::state_machines::TimedExportWriteOutcome::Succeeded
                                                    } else {
                                                        crate::inverter::state_machines::TimedExportWriteOutcome::Failed
                                                    };
                                                }
                                            }
                                        } else {
                                            // Fallback active: keep the detector reset
                                            // so a later schedule change can re-learn.
                                            te_rearm.reset();
                                        }

                                        timed_export_owns_discharge = discharge_arbiter
                                            .selected_owner()
                                            == Some(DischargeControlOwner::TimedExport)
                                            && te_state.owns_discharge_control();

                                        // Brief re-lock to record the outcome. If the
                                        // API changed the machine state while we were
                                        // writing (enable/disable/slot edit), the
                                        // stored state is no longer the one this
                                        // decision was based on — those paths own
                                        // the reset, so we keep their value.
                                        {
                                            let mut stored = state.timed_export_state.lock().await;
                                            if *stored == te_state_at_decision {
                                                *stored = te_state.clone();
                                                drop(stored);
                                                clear_timed_export_stop_pending_if_settled(
                                                    &state,
                                                    &te_state,
                                                    &snapshot,
                                                )
                                                .await;
                                            }
                                        }
                                        let _ = commit_timed_export_rearm_if_unchanged(
                                            &state.timed_export_rearm,
                                            &state.timed_export_rearm_generation,
                                            te_rearm_generation_at_decision,
                                            &te_rearm_at_decision,
                                            te_rearm.clone(),
                                        )
                                        .await;
                                        if te_config.device_rearm_confirmed {
                                            // Mirror the learned fallback flag for
                                            // the API/UI (short-lived guard).
                                            let mut stored = state.timed_export_config.lock().await;
                                            stored.device_rearm_confirmed = true;
                                        }
                                    }
                                }

                                // ---- Timed Export invariant repair ----
                                //
                                // HR59=1 without any configured discharge slot
                                // leaves the inverter in the invalid paused state
                                // (HR27=0, no charge and no discharge). The HTTP
                                // handlers prevent creating this state, but it
                                // can still be introduced by another client or
                                // survive an app restart. Repair it only after
                                // two consecutive snapshots and never while the
                                // app owns a force-discharge transition. Skipped
                                // when the state machine already issued repair
                                // writes this cycle (its writes are model-routed
                                // and fail-fast; no need to duplicate them).
                                if !timed_export_owns_discharge {
                                    let force_discharge_in_progress =
                                        state.force_discharge_revert.lock().await.is_some()
                                            || sit_out;
                                    let invalid_timed_export = should_repair_timed_export(
                                        snapshot.enable_discharge,
                                        &snapshot.discharge_slots,
                                        force_discharge_in_progress,
                                    );
                                    if invalid_timed_export_reads.judge(
                                        invalid_timed_export_previous_read,
                                        invalid_timed_export,
                                        &snapshot,
                                    ) {
                                        invalid_timed_export_reads.forget();
                                        let writes = build_timed_export_disable_writes(
                                            snapshot.device_type,
                                        );
                                        if discharge_arbiter
                                            .request(DischargeControlOwner::TimedExport)
                                        {
                                            tracing::warn!(
                                                "Timed Export invariant repair: discharge enabled with no discharge slot ({})",
                                                crate::inverter::state_machines::readback_detail(&snapshot)
                                            );
                                            discharge_control_may_override_pause = !writes.is_empty();
                                            for write in writes {
                                                match client
                                                    .write_register(write.address, write.value)
                                                    .await
                                                {
                                                    Ok(()) => tracing::warn!(
                                                        "Timed Export invariant repair: wrote reg {} = {}",
                                                        write.address, write.value
                                                    ),
                                                    Err(e) => tracing::error!(
                                                        "Timed Export invariant repair: write reg {} failed: {e}",
                                                        write.address
                                                    ),
                                                }
                                                tokio::time::sleep(write_gap).await;
                                            }
                                        }
                                    }
                                }
                                // ---- Cosy charging mode ----
                                //
                                // Writes Cosy slot schedules into the inverter's own charge
                                // slot registers so it follows them independently: drive the
                                // active slot, otherwise preload the next one (see `cosy`).
                                // Only a pause, a manual Force action or a safety
                                // limiter stops Cosy outright. Its charge-slot
                                // registers sit outside the discharge-control
                                // domain, so a manual mode or a Timed Export claim
                                // that is not mid-window no longer holds them back;
                                // the Eco restore at the end of a slot still waits
                                // for the domain and stands back from another
                                // controller's armed export (issue #501). The
                                // preloaded slot is read back so a lost or
                                // portal-restored one is written again.
                                let cosy_blocker = crate::inverter::cosy::hard_blocker(discharge_arbiter);
                                snapshot.cosy_blocked_by = if poll_settings.cosy_enabled {
                                    cosy_blocker
                                        .map(crate::inverter::cosy::blocker_code)
                                        .unwrap_or_default()
                                        .to_string()
                                } else {
                                    String::new()
                                };
                                let battery_soc = f32::from(snapshot.soc);
                                snapshot.cosy_slot_at_risk = crate::inverter::cosy::slot_at_risk(
                                    cosy_blocker,
                                    poll_settings.cosy_enabled,
                                    &poll_settings.cosy_slots,
                                    inverter_minute,
                                    battery_soc,
                                );
                                // The tracker and the retry backoff live in AppState so a
                                // reconnect does not repeat a notification already sent.
                                let may_notify = state
                                    .cosy_alert_retry
                                    .lock()
                                    .await
                                    .ready(std::time::Instant::now());
                                let blocked_alert = if may_notify {
                                    crate::inverter::cosy::blocked_slot_alert(
                                        &mut *state.cosy_alerted_slot.lock().await,
                                        cosy_blocker,
                                        poll_settings.cosy_enabled,
                                        &poll_settings.cosy_slots,
                                        inverter_minute,
                                        battery_soc,
                                    )
                                } else {
                                    None
                                };
                                if let Some(alert) = blocked_alert {
                                    let text = crate::alerts::build_cosy_blocked_message(
                                        &poll_settings.cosy_slots[alert.slot_index],
                                        alert.started,
                                        crate::inverter::cosy::deferral_reason(alert.owner),
                                    );
                                    match crate::alerts::send_cosy_blocked_notification(&state, &text)
                                        .await
                                    {
                                        crate::alerts::AlertDelivery::Delivered => {
                                            state.cosy_alert_retry.lock().await.reset();
                                            tracing::warn!(
                                                slot = alert.slot_index,
                                                started = alert.started,
                                                owner = ?alert.owner,
                                                "Cosy: slot at risk — notification sent"
                                            );
                                        }
                                        crate::alerts::AlertDelivery::Skipped => {
                                            // Alerts are off or have no channel: forget the
                                            // slot so enabling a channel mid-slot still
                                            // tells the user.
                                            *state.cosy_alerted_slot.lock().await = None;
                                        }
                                        crate::alerts::AlertDelivery::Failed => {
                                            // Try again later, not every poll: each attempt
                                            // can wait out the channel's HTTP timeout.
                                            *state.cosy_alerted_slot.lock().await = None;
                                            state
                                                .cosy_alert_retry
                                                .lock()
                                                .await
                                                .failed(std::time::Instant::now());
                                            tracing::warn!(
                                                slot = alert.slot_index,
                                                "Cosy: slot at risk — notification failed, will retry"
                                            );
                                        }
                                    }
                                }
                                match crate::inverter::cosy::track_deferral(
                                    &mut cosy_deferred_by,
                                    cosy_blocker,
                                    poll_settings.cosy_enabled,
                                ) {
                                    Some(crate::inverter::cosy::DeferralEvent::Deferred(owner)) => {
                                        tracing::warn!(
                                            ?owner,
                                            "Cosy: not running — {}",
                                            crate::inverter::cosy::deferral_reason(owner)
                                        );
                                    }
                                    Some(crate::inverter::cosy::DeferralEvent::Resumed) => {
                                        tracing::warn!("Cosy: resumed — nothing is blocking it");
                                    }
                                    None => {}
                                }
                                // Cosy switched off while a pause or limiter
                                // holds the domain still takes its armed
                                // preload out (issue #554), or the window
                                // would charge every day until it lets go.
                                let cosy_cleanup_only = cosy_blocker.is_some()
                                    && !poll_settings.cosy_enabled
                                    && cosy_last_preloaded_slot.is_some();
                                if reaches_battery && (cosy_blocker.is_none() || cosy_cleanup_only) {
                                    let cosy_active = *state.cosy_active.lock().await;
                                    // HEM's own Plan still reading back from
                                    // slot 1 is the Planner's live plan, not a
                                    // lost Cosy preload.
                                    let planner_owns_slot_one = {
                                        let cycle = state.forecast_plan_cycle.lock().await.clone();
                                        cycle.is_some_and(|cycle| {
                                            crate::server::api::snapshot_matches_writes(
                                                &snapshot,
                                                &cycle.slot_writes,
                                            )
                                        })
                                    };
                                    // Another HEM feature owning charge slot 1
                                    // this poll (an Auto Winter burst, a
                                    // smart-charge top-up, the Planner's plan)
                                    // makes that read its own, not Cosy's.
                                    let slot_one_owned_elsewhere = snapshot.auto_winter_active
                                        || state.dispatch_charge.lock().await.run.is_some()
                                        || planner_owns_slot_one;
                                    // Another controller's export is set up
                                    // (issue #501): the slot-end Eco restore
                                    // must leave it alone, even with HEM's own
                                    // export schedule off. HEM's own arm is
                                    // never mistaken for the other one.
                                    let hem_owns_export = {
                                        let te_state =
                                            state.timed_export_state.lock().await.clone();
                                        let te_slots =
                                            state.timed_export_config.lock().await.slots.clone();
                                        crate::inverter::state_machines::hem_export_may_be_armed(
                                            &te_state,
                                            &te_slots,
                                            inverter_minute,
                                        )
                                    };
                                    let (other_export, current_charge_slot) =
                                        crate::inverter::cosy::cosy_slot_one_inputs(
                                            &snapshot,
                                            inverter_minute,
                                            hem_owns_export,
                                            slot_one_owned_elsewhere,
                                        );
                                    // HEM's own Timed Export windows: a Cosy
                                    // window overlapping one is preloaded
                                    // unarmed (issue #289 priority).
                                    let cosy_export_windows: Vec<ScheduleSlot> = {
                                        let config = state.timed_export_config.lock().await;
                                        if config.schedule_enabled {
                                            config.slots.clone()
                                        } else {
                                            Vec::new()
                                        }
                                    };
                                    let step = crate::inverter::cosy::plan_cosy_step(
                                        &crate::inverter::cosy::CosyInputs {
                                            enabled: poll_settings.cosy_enabled,
                                            slots: &poll_settings.cosy_slots,
                                            now_minutes: inverter_minute,
                                            cosy_active,
                                            last_preloaded: cosy_last_preloaded_slot.as_ref(),
                                            timed_export_owns_discharge,
                                            other_export,
                                            current_charge_slot,
                                            preload_mismatch_logged: cosy_preload_mismatch_logged,
                                            device_type: snapshot.device_type,
                                            export_windows: &cosy_export_windows,
                                        },
                                    );
                                    // A Preload of the window that was already
                                    // remembered is the read-back repair, not a
                                    // first load: once it has been logged, the
                                    // next ones only log at debug (see
                                    // `CosyInputs::preload_mismatch_logged`).
                                    let read_back_rewrite = matches!(
                                        &step,
                                        crate::inverter::cosy::CosyStep::Preload { slot, .. }
                                            if cosy_last_preloaded_slot.as_ref() == Some(slot)
                                    );
                                    if cosy_blocker.is_none() {
                                        crate::inverter::cosy::run_cosy_step(
                                            step,
                                            &state,
                                            &mut client,
                                            &mut discharge_arbiter,
                                            &mut cosy_last_preloaded_slot,
                                            crate::inverter::cosy::COSY_WRITE_GAP,
                                        )
                                        .await;
                                        cosy_preload_mismatch_logged = read_back_rewrite;
                                    } else {
                                        crate::inverter::cosy::run_disabled_cleanup(
                                            step,
                                            discharge_arbiter,
                                            &mut client,
                                            &mut cosy_last_preloaded_slot,
                                            crate::inverter::cosy::COSY_WRITE_GAP,
                                        )
                                        .await;
                                        cosy_preload_mismatch_logged = false;
                                    }
                                } else {
                                    // Cosy didn't look at slot 1 this poll, so
                                    // the first mismatch after it resumes is
                                    // news again and warns.
                                    cosy_preload_mismatch_logged = false;
                                }

                                // ---- Agile Octopus mode ----
                                //
                                // Slot-based state machine (replaces the legacy
                                // `ForceCharge`/`ForceDischarge` block). Decides what
                                // (if anything) to write to the inverter each poll
                                // based on:
                                //   - the active `AgileScope` (Off/Full/ChargeOnly/DischargeOnly)
                                //   - the current Octopus price vs. the user's thresholds
                                //   - whether Cosy or Auto-Winter is in control of the
                                //     charge side (in which case we defer)
                                //
                                // The inverter itself becomes the source of truth for
                                // whether a slot is currently firing — we just write
                                // the slot 1 start/end times and let the inverter's
                                // native schedule mechanism run the rest.
                                if reaches_battery {
                                    let settings = &poll_settings;
                                    let configured_scope = crate::settings::agile_scope_for_settings(settings);
                                    let scope = if settings.cosy_enabled {
                                        crate::settings::AgileScope::Off
                                    } else {
                                        configured_scope
                                    };
                                    let action = if scope == crate::settings::AgileScope::Off {
                                        // Scope off — disarm any preloaded slot.
                                        AgileSlotAction::Idle
                                    } else {
                                        // Fetch current price (from cache or Octopus API).
                                        let now_ts = chrono::Utc::now().timestamp();
                                        // Scope the cache guard so it is dropped before the
                                        // fetch (cache miss) and before the cache_snapshot
                                        // re-lock below — holding it across either deadlocked
                                        // the poll (tokio Mutex is not re-entrant).
                                        let current_price = {
                                            let prices = state.cached_agile_prices.lock().await;
                                            crate::inverter::agile::price_at(&prices, now_ts)
                                        };

                                        let price = if current_price.is_some() {
                                            current_price
                                        } else {
                                            // Cache miss - fetch fresh prices from Octopus API
                                            // (anchored to the start of today so the current slot
                                            // is always in the response).
                                            let today =
                                                chrono::Utc::now().format("%Y-%m-%d").to_string();
                                            let url = crate::inverter::agile::agile_rates_url(
                                                &settings.agile_api_base_url,
                                                &settings.agile_region,
                                                &today,
                                            );
                                            let fetch_result = tokio::task::spawn_blocking(move || {
                                                crate::inverter::agile::fetch_agile_rates(&url)
                                            })
                                            .await;

                                            match fetch_result {
                                                Ok(Ok(fresh)) => {
                                                    let mut prices =
                                                        state.cached_agile_prices.lock().await;
                                                    *prices = fresh;
                                                    crate::inverter::agile::price_at(&prices, now_ts)
                                                }
                                                Ok(Err(e)) => {
                                                    tracing::warn!("Agile: failed to fetch prices: {e}");
                                                    None
                                                }
                                                Err(e) => {
                                                    tracing::error!(
                                                        "Agile: spawn_blocking failed: {e}"
                                                    );
                                                    None
                                                }
                                            }
                                        };

                                        // Snapshot-side flags for the cosy / auto-winter
                                        // conflict guard. These are async mutexes so we
                                        // snapshot them once at the top of this block.
                                        let cosy_active = *state.cosy_active.lock().await;
                                        let auto_winter_active = snapshot.auto_winter_active;

                                        let cache_snapshot: Vec<PriceSlot> = {
                                            let guard = state.cached_agile_prices.lock().await;
                                            (*guard).clone()
                                        };
                                        let action = crate::inverter::state_machines::evaluate_agile_slot(
                                            scope,
                                            price,
                                            settings.agile_charge_threshold,
                                            settings.agile_discharge_threshold,
                                            &cache_snapshot,
                                            now_ts,
                                            cosy_active,
                                            auto_winter_active,
                                            &chrono::Local,
                                        );
                                        tracing::debug!(
                                            price = ?price,
                                            scope = ?scope,
                                            ?action,
                                            "Agile: evaluated current slot",
                                        );
                                        action
                                    };

                                    // Ownership arbitration (issue #289 priority:
                                    // scheduled Timed Export outranks Agile on
                                    // the discharge side). While the Timed
                                    // Export machine owns the current window,
                                    // Agile must not write — its discharge
                                    // slots and mode writes would cancel an
                                    // active export window, and even its
                                    // charge actions clobber HR27 / the
                                    // three-phase discharge enable on some
                                    // models. Defer entirely for this poll.
                                    // Ownership arbitration (issue #289): while another owner
                                    // (e.g. a scheduled Timed Export window) holds the
                                    // discharge-control domain, Agile defers entirely.
                                    let agile_blocker = crate::inverter::agile::outranked_by(
                                        &action,
                                        discharge_arbiter,
                                    );
                                    let action = crate::inverter::agile::defer_if_outranked(
                                        action,
                                        discharge_arbiter,
                                    );
                                    snapshot.agile_blocked_by = if settings.agile_enabled {
                                        agile_blocker.map(|o| o.code()).unwrap_or_default().to_string()
                                    } else {
                                        String::new()
                                    };
                                    match crate::inverter::cosy::track_deferral(
                                        &mut agile_deferred_by,
                                        agile_blocker,
                                        settings.agile_enabled,
                                    ) {
                                        Some(crate::inverter::cosy::DeferralEvent::Deferred(owner)) => {
                                            tracing::warn!(
                                                ?owner,
                                                "Agile: not acting — {}",
                                                crate::inverter::cosy::deferral_reason(owner)
                                            );
                                        }
                                        Some(crate::inverter::cosy::DeferralEvent::Resumed) => {
                                            tracing::info!("Agile: resumed — nothing is blocking it");
                                        }
                                        None => {}
                                    }

                                    // Convert the action into register writes.
                                    let agile_enables_discharge =
                                        matches!(action, AgileSlotAction::Discharge { .. });
                                    let use_3ph =
                                        snapshot.device_type.uses_three_phase_schedule_slots();
                                    // Defer means cosy/auto-winter owns the inverter —
                                    // don't touch it this poll. We still set the
                                    // snapshot fields below so the frontend sees
                                    // consistent state, but we skip the write loop.
                                    // Skip writes when scope is Off and we're idle — the
                                    // "disarm any preloaded slot" path was clearing the user's
                                    // charge/discharge schedule on every poll cycle. Only write
                                    // AgileClearActiveSlot when the scope is actually active
                                    // (mid-band price) so the user's manual schedule survives.
                                    let skip_writes = !crate::inverter::state_machines::should_write_agile_action(
                                        scope,
                                        &action,
                                    );
                                    let cmd = crate::inverter::agile::agile_command(&action, use_3ph);

                                    if !skip_writes
                                        && discharge_arbiter
                                            .request(DischargeControlOwner::Agile)
                                    {
                                        if agile_enables_discharge {
                                            discharge_control_may_override_pause = true;
                                        }
                                        if let Ok(writes) = cmd.encode() {
                                            let mut all_ok = true;
                                            for w in &writes {
                                                if let Err(e) =
                                                    client.write_register(w.address, w.value).await
                                                {
                                                    tracing::error!(
                                                        "Agile: write reg {} failed: {e}",
                                                        w.address
                                                    );
                                                    all_ok = false;
                                                }
                                                tokio::time::sleep(write_gap).await;
                                            }
                                            if !all_ok {
                                                tracing::warn!(
                                                    "Agile: slot writes failed — will retry on next poll"
                                                );
                                            }
                                        }
                                    }

                                    // Update the snapshot fields the frontend reads.
                                    // `agile_scope` carries the user's selected mode
                                    // (Off / Full / ChargeOnly / DischargeOnly); the
                                    // frontend uses it for the Inverter-page summary
                                    // and for hiding/showing schedule sections.
                                    snapshot.agile_active = action.is_active();
                                    snapshot.agile_state = action.label().to_string();
                                    snapshot.agile_enabled = scope != crate::settings::AgileScope::Off;
                                    snapshot.agile_scope = scope;
                                }

                                // ---- Discharge pause limiters ----
                                // Run after all charging/discharging automation so thermal
                                // protection is the final authority in this poll. The limiters
                                // and the dispatch hold share the saved pre-pause reserve; each
                                // releases only its own ownership, and the final owner to clear
                                // performs the Eco restore.
                                if reaches_battery {
                                    // Taken before the limiter locks, one lock at a
                                    // time: the cap's own lock is never held with them.
                                    let charge_request =
                                        state.charge_cap.lock().await.runtime.request;
                                    let borrowed_prior = hr318_borrow(&state).await;
                                    let mut charge_blocked = false;
                                    let load_config = state.load_limiter_config.lock().await;
                                    let mut load_state = state.load_limiter_state.lock().await;
                                    let temperature_config =
                                        state.temperature_limiter_config.lock().await;
                                    let mut temperature_state =
                                        state.temperature_limiter_state.lock().await;
                                    let mut dispatch_state =
                                        state.dispatch_hold_state.lock().await;
                                    let mut dispatch_retry =
                                        state.dispatch_hold_retry.lock().await;
                                    let mut native_retry =
                                        state.native_pause_retry.lock().await;
                                    let mut native_hold = state.native_pause_hold.lock().await;
                                    let mut shared_saved = state.load_limiter_saved.lock().await;
                                    // Resume clears it under the same locks.
                                    let manual_pause = *state.manual_pause.lock().await;

                                    let dispatch_retry_before = dispatch_retry.clone();
                                    let native_retry_before = native_retry.clone();
                                    let dispatch_state_before = dispatch_state.clone();
                                    let native_hold_before = native_hold.clone();
                                    let external_pause =
                                        state.pause_mode_revert.lock().await.is_some();
                                    let limiter_writes = evaluate_pause_limiters(
                                        &snapshot,
                                        PauseLimiters {
                                            temperature_config: &temperature_config,
                                            temperature_state: &mut temperature_state,
                                            load_config: &load_config,
                                            load_state: &mut load_state,
                                            dispatch_state: &mut dispatch_state,
                                            dispatch_retry: &mut dispatch_retry,
                                            native_retry: &mut native_retry,
                                            native_hold: &mut native_hold,
                                            saved: &mut shared_saved,
                                            manual_pause,
                                            external_pause,
                                            charge: charge_request,
                                            charge_blocked: &mut charge_blocked,
                                            borrowed_prior,
                                        },
                                        in_dispatch,
                                        poll_settings.poll_interval,
                                        inverter_minute,
                                        discharge_control_may_override_pause,
                                    );

                                    // Taken now, before any rollback below can undo it.
                                    // The reserve hold's give-up is the car's; the
                                    // native record's names its own owner.
                                    let reserve_gave_up = dispatch_retry
                                        .take_gave_up()
                                        .map(|detail| (detail, Some("dispatch_hold".to_string())));
                                    let _ = dispatch_retry.take_gave_up_source();
                                    let native_gave_up = native_retry.take_gave_up().map(|detail| {
                                        (detail, native_retry.take_gave_up_source())
                                    });

                                    // A new AIO capture must be on disk before its pause
                                    // is written, so a restart can always put HR 318-320
                                    // back (issue #431). If it can't be saved, nothing
                                    // changes and the hold tries again next poll.
                                    // Arbitrate first: a record whose writes a higher
                                    // owner holds is put back, not saved.
                                    let limiter_involved = load_state.is_actively_pausing()
                                        || temperature_state.is_actively_pausing();
                                    let mut limiter_writes = arbitrate_pause_limiter_writes(
                                        &mut discharge_arbiter,
                                        limiter_writes,
                                        limiter_involved,
                                        (&mut dispatch_retry, &dispatch_retry_before),
                                        (&mut native_retry, &native_retry_before),
                                        (&mut native_hold, &native_hold_before),
                                    );
                                    if *native_hold != native_hold_before {
                                        let capture = native_hold.clone();
                                        // Only the dispatch hold's own pause marks
                                        // the hold active for a restart; a limiter's
                                        // native pause is not the hold's.
                                        let hold_active = capture
                                            .as_ref()
                                            .is_some_and(|hold| hold.owners != 0 && hold.dispatch_hold);
                                        let saved_capture =
                                            settings_update_blocking(move |s| {
                                                s.native_pause_hold = capture;
                                                if hold_active {
                                                    s.dispatch_hold_active_persisted = true;
                                                }
                                            })
                                            .await;
                                        if let Err(e) = saved_capture {
                                            tracing::warn!(
                                                "Native pause: couldn't save the battery pause settings, not pausing: {e}"
                                            );
                                            dispatch_capture_not_saved(
                                                &mut dispatch_state,
                                                &mut native_retry,
                                                &mut native_hold,
                                                (
                                                    dispatch_state_before,
                                                    native_retry_before.clone(),
                                                    native_hold_before,
                                                ),
                                                &mut limiter_writes,
                                                snapshot.timestamp,
                                            );
                                            // The hold's state went back with the
                                            // record; its own retry goes with it.
                                            *dispatch_retry = dispatch_retry_before.clone();
                                        }
                                    }

                                    snapshot.load_limiter_active =
                                        load_state.is_actively_pausing();
                                    snapshot.temperature_limiter_active =
                                        temperature_state.is_actively_pausing();
                                    snapshot.dispatch_hold_active =
                                        dispatch_state.is_actively_pausing();
                                    snapshot.dispatch_hold_charge_slot =
                                        crate::inverter::state_machines::dispatch_hold_left_to_charge_slot(
                                            &snapshot,
                                            in_dispatch,
                                            &dispatch_state,
                                            inverter_minute,
                                        );
                                    crate::inverter::state_machines::stamp_native_pause_fields(
                                        &mut snapshot,
                                        native_hold.as_ref(),
                                        load_state.is_actively_pausing(),
                                        temperature_state.is_actively_pausing(),
                                        dispatch_state.is_actively_pausing(),
                                        manual_pause,
                                    );
                                    crate::inverter::charge_cap::after_record(
                                        &mut *state.charge_cap.lock().await,
                                        native_hold.as_ref(),
                                        &snapshot,
                                        charge_blocked,
                                    );
                                    let persist_saved = shared_saved.clone();
                                    let persist_native = native_hold.clone();
                                    let notify_reserve_hold_failing = dispatch_retry
                                        .take_notification_while_discharging(
                                            snapshot.battery_power,
                                        );
                                    // Name the owner whose native pause is failing,
                                    // not the car (code review #10); the reserve
                                    // hold's failures are always the car's.
                                    let native_failing_source = if native_hold
                                        .as_ref()
                                        .is_some_and(|hold| hold.dispatch_hold)
                                    {
                                        "dispatch_hold"
                                    } else if load_state.is_actively_pausing() {
                                        "load_limiter"
                                    } else if temperature_state.is_actively_pausing() {
                                        "temperature_limiter"
                                    } else if manual_pause {
                                        "manual_pause"
                                    } else if native_hold.as_ref().is_some_and(|hold| {
                                        // The cap's charge-only pause, or its
                                        // restore still running.
                                        hold.owners & crate::inverter::native_pause::OWNER_DISCHARGE
                                            == 0
                                            && hold.applied_mode
                                                == crate::inverter::charge_cap::PAUSE_CHARGE
                                    }) {
                                        "charge_cap"
                                    } else {
                                        "native_pause"
                                    };
                                    let notify_native_failing = take_native_failing_alert(
                                        &mut native_retry,
                                        native_failing_source,
                                        snapshot.battery_power,
                                    );

                                    for (detail, source) in
                                        reserve_gave_up.into_iter().chain(native_gave_up)
                                    {
                                        // The restore wasn't taken in 15 minutes and
                                        // HEM has let go: say what to put back
                                        // (resent if it can't be delivered, for an
                                        // hour).
                                        let state = state.clone();
                                        tokio::spawn(async move {
                                            let text = if matches!(
                                                source.as_deref(),
                                                Some("load_limiter")
                                                    | Some("temperature_limiter")
                                                    | Some("manual_pause")
                                                    | Some("charge_cap")
                                                    | Some("native_pause")
                                            ) {
                                                crate::alerts::build_native_pause_gave_up_message(
                                                    &detail,
                                                )
                                            } else {
                                                crate::alerts::build_dispatch_hold_gave_up_message(
                                                    &detail,
                                                )
                                            };
                                            crate::alerts::deliver_hold_failing_alert(
                                                || {
                                                    crate::alerts::send_text_notification(
                                                        &state,
                                                        &text,
                                                        "dispatch-hold-gave-up",
                                                    )
                                                },
                                                || async { true },
                                            )
                                            .await;
                                        });
                                    }

                                    for (notify, source, native) in [
                                        (notify_reserve_hold_failing, "dispatch_hold", false),
                                        (notify_native_failing, native_failing_source, true),
                                    ] {
                                        // The cap's pause stops charging, and the
                                        // battery discharging says nothing about it.
                                        if !notify || source == "charge_cap" {
                                            continue;
                                        }
                                        // Delivery can take seconds; never hold up the poll.
                                        let state = state.clone();
                                        // A failed delivery is resent while the pause
                                        // is still failing (second code review #8).
                                        tokio::spawn(async move {
                                            let text =
                                                crate::alerts::build_hold_failing_message(Some(source));
                                            crate::alerts::deliver_hold_failing_alert(
                                                || {
                                                    crate::alerts::send_text_notification(
                                                        &state,
                                                        &text,
                                                        "dispatch-hold-failing",
                                                    )
                                                },
                                                || async {
                                                    if native {
                                                        state.native_pause_retry.lock().await.failing()
                                                    } else {
                                                        state.dispatch_hold_retry.lock().await.failing()
                                                    }
                                                },
                                            )
                                            .await;
                                        });
                                    }

                                    let persisted_reserve =
                                        persist_saved.as_ref().map(|value| value.reserve);
                                    let load_limiter_active = snapshot.load_limiter_active;
                                    let temperature_limiter_active =
                                        snapshot.temperature_limiter_active;
                                    let dispatch_hold_active = snapshot.dispatch_hold_active;
                                    let persistence_changed = settings_update_blocking(move |s| {
                                        let changed = s.load_limiter_saved_reserve
                                            != persisted_reserve
                                            || s.load_limiter_active_persisted != load_limiter_active
                                            || s.temperature_limiter_active_persisted
                                                != temperature_limiter_active
                                            || s.dispatch_hold_active_persisted
                                                != dispatch_hold_active
                                            || s.native_pause_hold != persist_native;
                                        if changed {
                                            s.native_pause_hold = persist_native;
                                            s.load_limiter_saved_reserve = persisted_reserve;
                                            s.load_limiter_active_persisted = load_limiter_active;
                                            s.temperature_limiter_active_persisted =
                                                temperature_limiter_active;
                                            s.dispatch_hold_active_persisted =
                                                dispatch_hold_active;
                                        }
                                    })
                                    .await;
                                    if let Err(e) = persistence_changed {
                                        tracing::warn!(
                                            "Failed to persist discharge limiter state: {e}"
                                        );
                                    }
                                    // Saved before the locks go (sixth code review #3):
                                    // a Resume that forgets the AIO capture in
                                    // between would otherwise have this copy saved
                                    // back over its own, and a restart would then
                                    // write the stale HR 318-320 over the user's.
                                    drop(load_config);
                                    drop(load_state);
                                    drop(temperature_config);
                                    drop(temperature_state);
                                    drop(dispatch_state);
                                    drop(dispatch_retry);
                                    drop(native_retry);
                                    drop(native_hold);
                                    drop(shared_saved);

                                    {
                                        for (label, writes) in limiter_writes {
                                            for write in &writes {
                                                match client
                                                    .write_register(write.address, write.value)
                                                    .await
                                                {
                                                    Ok(()) => tracing::info!(
                                                        "{label}: wrote reg {} = {}",
                                                        write.address,
                                                        write.value
                                                    ),
                                                    Err(e) => tracing::error!(
                                                        "{label}: write reg {} failed: {e}",
                                                        write.address
                                                    ),
                                                }
                                                tokio::time::sleep(write_gap).await;
                                            }
                                            // The AIO hold's own HR 318-320 writes
                                            // too (sixth code review #4).
                                            pause_registers_written_by(&mut snapshot, &writes);
                                        }
                                    }
                                }

                                // ---- Battery top-up during a smart charge (issue #434) ----
                                // After the hold's pause has gone out this poll, so the
                                // charge settings land on a battery that isn't
                                // discharging into the car.
                                run_dispatch_charge(
                                    &state,
                                    &mut client,
                                    &mut snapshot,
                                    &poll_settings,
                                    DispatchChargeFacts {
                                        sit_out,
                                        calibrating,
                                        host_minute,
                                        inverter_minute,
                                    },
                                    write_gap,
                                )
                                .await;

                                // ---- Spread Charge restore (issue #508) ----
                                run_plan_rate(
                                    &state,
                                    &mut client,
                                    &snapshot,
                                    &poll_settings,
                                    calibrating,
                                    inverter_minute,
                                    write_gap,
                                )
                                .await;

                                // ---- Discharge floor guard (developer mode) ----
                                // Time-driven Minimum SOC floor: raise HR110 to
                                // the configured floor while any Discharge
                                // Schedule window is active, restore afterwards.
                                // Runs after the limiters so their pause
                                // writes land first; the guard never touches
                                // mode registers so it cannot fight them.
                                let floor_writes = if sit_out {
                                    None
                                } else {
                                    evaluate_discharge_floor(&state, &snapshot, inverter_minute).await
                                };
                                if let Some(writes) = floor_writes {
                                    if discharge_arbiter.request(DischargeControlOwner::Safety) {
                                        for write in &writes {
                                            match client
                                                .write_register(write.address, write.value)
                                                .await
                                            {
                                                Ok(()) => tracing::info!(
                                                    "Discharge floor guard: wrote reg {} = {}",
                                                    write.address,
                                                    write.value
                                                ),
                                                Err(e) => tracing::error!(
                                                    "Discharge floor guard: write reg {} failed: {e}",
                                                    write.address
                                                ),
                                            }
                                            tokio::time::sleep(write_gap).await;
                                        }
                                    }
                                }

                                // ---- Alerts ----
                                //
                                // Evaluate the sanitized snapshot against the user's
                                // thresholds (with the debounce's consecutive-read
                                // confirmation and cooldown), then notify. Evaluation is
                                // pure (`evaluate_alert_cycle`); only the senders do I/O.
                                let alert_config = state.alert_config.lock().await.clone();
                                let alert_cycle = {
                                    let mut debounce = state.alert_debounce.lock().await;
                                    crate::alerts::evaluate_alert_cycle(
                                        &snapshot,
                                        &alert_config,
                                        &mut debounce,
                                    )
                                };
                                crate::alerts::notify_cleared_alerts(
                                    &alert_config,
                                    &snapshot,
                                    &alert_cycle.cleared,
                                );
                                if !alert_cycle.to_send.is_empty() {
                                    let text = crate::alerts::build_alert_message(
                                        &snapshot,
                                        &alert_cycle.to_send,
                                    );
                                    tokio::spawn(crate::alerts::deliver_triggered_alerts(
                                        state.alert_debounce.clone(),
                                        alert_config,
                                        text,
                                        alert_cycle.to_send,
                                    ));
                                }

                                // ---- Battery voltage mismatch notifications ----
                                // (issue #272, breaker-trip case). Sent after the alert
                                // evaluation; already suppressed when the per-battery
                                // detector fired for this episode.
                                if let Some(notice) = alert_cycle.mismatch {
                                    match notice.kind {
                                        crate::alerts::MismatchKind::Lost => {
                                            tracing::warn!(
                                                "Battery voltage mismatch: inverter \
                                                 {:.1} V vs module \
                                                 {:.1} V — DC path fault \
                                                 suspected (breaker?)",
                                                notice.inverter_voltage,
                                                notice.module_voltage,
                                            );
                                            crate::alerts::send_battery_voltage_mismatch_notification(
                                                &state,
                                                notice.inverter_voltage,
                                                notice.module_voltage,
                                            )
                                            .await;
                                        }
                                        crate::alerts::MismatchKind::Restored => {
                                            tracing::info!(
                                                "Battery voltage mismatch resolved: \
                                                 inverter back to {:.1} V",
                                                notice.inverter_voltage,
                                            );
                                            crate::alerts::send_battery_voltage_mismatch_restored_notification(
                                                &state,
                                                notice.inverter_voltage,
                                            )
                                            .await;
                                        }
                                    }
                                }

                                // ---- Battery health (issue #393) ----
                                // SOC jumps / stuck SOC on every poll (counted
                                // always, announced when enabled), and the daily
                                // cell spread check. Both are read-only.
                                // `readings_since_connect` already counts this
                                // poll, so above GRACE_READINGS means settled.
                                let health_now = chrono::Local::now();
                                crate::alerts::battery_health::run_soc_watch(
                                    &state,
                                    &snapshot,
                                    health_now,
                                    readings_since_connect > GRACE_READINGS,
                                    poll_settings.poll_interval,
                                    |config: crate::settings::AlertsConfig, text: String| async move {
                                        crate::alerts::dispatch_alert_text(
                                            &config,
                                            &text,
                                            "battery SOC",
                                        )
                                        .await
                                    },
                                )
                                .await;
                                if crate::alerts::battery_health::spread_check_pending(
                                    &state, health_now,
                                )
                                .await
                                {
                                    // Spawned: the once-a-day send must not hold
                                    // up the poll. The gate keeps other polls
                                    // from spawning anything.
                                    let state = state.clone();
                                    tokio::spawn(async move {
                                        crate::alerts::battery_health::run_spread_check(
                                            &state,
                                            health_now,
                                            |config, text| async move {
                                                crate::alerts::dispatch_alert_text(
                                                    &config,
                                                    &text,
                                                    "battery spread",
                                                )
                                                .await
                                            },
                                        )
                                        .await;
                                    });
                                }

                                // ---- Dongle factory reset (issue #397) ----
                                // Read-only: keeps the last known schedule and flags
                                // one that dropped to defaults across a reconnect.
                                crate::inverter::schedule_reset::run_watch(
                                    &state,
                                    &snapshot,
                                    health_now.timestamp(),
                                    readings_since_connect > GRACE_READINGS,
                                    poll_settings.poll_interval,
                                    |config, text| async move {
                                        crate::alerts::dispatch_alert_text(
                                            &config,
                                            &text,
                                            "schedule reset",
                                        )
                                        .await
                                    },
                                )
                                .await;

                                // ---- Full-charge reminder (issue #426) ----
                                if crate::alerts::full_charge::check_pending(&state, health_now).await {
                                    let state = state.clone();
                                    tokio::spawn(async move {
                                        crate::alerts::full_charge::run_check(
                                            &state,
                                            health_now,
                                            |config, text| async move {
                                                crate::alerts::dispatch_alert_text(
                                                    &config,
                                                    &text,
                                                    "full charge",
                                                )
                                                .await
                                            },
                                        )
                                        .await;
                                    });
                                }

                                // ---- Car charging started / finished (issue #454) ----
                                // Off unless the user set a car-charging threshold and
                                // turned the alert on; read-only. Skipped during the
                                // post-connect grace period, whose readings aren't
                                // settled enough to start or end a session on.
                                if readings_since_connect > GRACE_READINGS {
                                    let polled_charger_w = if poll_settings.evc_host.is_empty() {
                                        None
                                    } else {
                                        state
                                            .latest_evc
                                            .lock()
                                            .await
                                            .as_ref()
                                            .map(|evc| evc.active_power)
                                    };
                                    let car_input =
                                        crate::history::car_charging::CarChargingConfig::from_settings(
                                            &poll_settings,
                                        )
                                        .map(|cfg| {
                                            crate::alerts::car_charging::car_input_w(
                                                &cfg,
                                                f64::from(snapshot.home_power),
                                                f64::from(snapshot.grid_voltage),
                                                polled_charger_w,
                                            )
                                        });
                                    crate::alerts::car_charging::run_car_session(
                                        &state,
                                        car_input,
                                        polled_charger_w.is_none(),
                                        chrono::Utc::now().timestamp(),
                                        |config: crate::settings::AlertsConfig, text: String| async move {
                                            crate::alerts::dispatch_alert_text(
                                                &config,
                                                &text,
                                                "car charging",
                                            )
                                            .await
                                        },
                                    )
                                    .await;
                                }

                                // ---- Export finished (issue #499) ----
                                // Off by default; read-only. Telemetry only, so it
                                // covers every way of starting an export. Skipped
                                // during the post-connect grace period.
                                if readings_since_connect > GRACE_READINGS {
                                    let events = &poll_settings.export_once_events;
                                    let sample = if crate::alerts::export_summary::is_on(&state).await {
                                        let mut sample = crate::alerts::export_summary::export_sample(
                                            &snapshot,
                                            events,
                                            poll_settings.poll_interval,
                                        );
                                        if sample.exporting() {
                                            sample.owner = crate::alerts::export_summary::current_owner(
                                                &state, &snapshot, events,
                                            )
                                            .await;
                                        }
                                        Some(sample)
                                    } else {
                                        None
                                    };
                                    crate::alerts::export_summary::run_export_session(
                                        &state,
                                        sample,
                                        events,
                                        chrono::Utc::now().timestamp(),
                                        |config: crate::settings::AlertsConfig, text: String| async move {
                                            crate::alerts::dispatch_alert_text(
                                                &config,
                                                &text,
                                                "export summary",
                                            )
                                            .await
                                        },
                                    )
                                    .await;
                                }

                                // ---- Daily consumption report ----
                                crate::inverter::daily_report::run_daily_report(
                                    &state,
                                    chrono::Local::now(),
                                    crate::inverter::daily_report::send_daily_report_telegram,
                                )
                                .await;

                                // Reflect the (possibly updated) cosy_active flag
                                // AFTER the cosy state machine has run. Without this,
                                // the broadcast snapshot would carry the previous
                                // cycle's value for one poll after a slot transition
                                // - e.g. showing "Cosy Active" for an extra poll
                                // after the slot actually ended.
                                snapshot.cosy_active = *state.cosy_active.lock().await;
                                // NOTE: snapshot.agile_active / agile_state / agile_enabled
                                // are now set by the slot-based Agile block earlier in
                                // this poll. Don't touch them here — overwriting would
                                // regress the Inverter-page summary that derives
                                // "Timed Charge — active" from enable_charge + slot
                                // window + battery_state.

                                publish_snapshot(&state, snapshot).await;

                                CycleOutcome::published(sanitized)
                            }
                            Err(e) => {
                                if e.is_hard_failure() {
                                    // Hard TCP error (or no session at all) —
                                    // the socket is dead, must reconnect.
                                    tracing::warn!(
                                        error = %e,
                                        "TCP connection lost — reconnecting"
                                    );
                                    CycleOutcome::CONNECTION_LOST
                                } else {
                                    // Timeout — the dongle is slow but the
                                    // TCP socket is fine.
                                    // read_blocks_resilient already retried
                                    // the failed block. Log and continue to
                                    // the next poll cycle.
                                    tracing::warn!(
                                        error = %e,
                                        "Poll read failed (transient) — continuing"
                                    );
                                    CycleOutcome::TRANSIENT_FAILURE
                                }
                            }
                        }
                    }.await;
                    if let Some(device_type) = identity.device_type {
                        last_confirmed = Some(ConfirmedDevice {
                            host: settings.host.clone(),
                            port: settings.port,
                            device_type,
                        });
                    }

                    let step = decide_after_cycle(
                        outcome,
                        &mut cycle_streaks,
                        &mut reconnect,
                        Instant::now(),
                    );
                    match step {
                        CycleStep::Reconnect => break,
                        CycleStep::RepollSuspicious => continue,
                        CycleStep::RetryAfterBackoff => {
                            // Transient timeout - read_blocks_resilient already
                            // retried the failed block. Sleep briefly, then
                            // continue to the next poll cycle.
                            tracing::debug!(
                                "Poll read failed (transient) — sleeping before next cycle"
                            );
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            continue;
                        }
                        CycleStep::RepollSanitized | CycleStep::WaitForInterval => {
                            // Sanitization was applied - corrupted register data
                            // detected. Re-poll immediately instead of waiting
                            // for the next interval, so the frontend gets a
                            // fresh reading as soon as possible.
                            if step == CycleStep::RepollSanitized {
                                tracing::debug!("Corrupted data detected - re-reading immediately");
                                continue;
                            }
                        }
                    }

                    // Sleep for the configured interval, but wake early if:
                    //   • settings changed (new host → reconnect)
                    //   • new writes were queued (apply immediately)
                    //
                    // NOTE: current_version was captured at the TOP of this
                    // iteration (before the poll). Do NOT re-capture here -
                    // the sleep loop compares against the PRE-POLL version
                    // so it detects version bumps that happened during the poll.
                    let interval_secs = state.settings.lock().await.interval_secs;
                    let timed_export_boundary_pending =
                        state.timed_export_state.lock().await.is_boundary_pending();
                    let poll_delay_secs =
                        next_poll_delay_secs(interval_secs, timed_export_boundary_pending);
                    let sleep_deadline =
                        tokio::time::Instant::now() + Duration::from_secs(poll_delay_secs);
                    loop {
                        state.health.poll_beat(crate::health::POLL_IDLE_BUDGET);
                        // Wait up to 1 second, or until writes are queued
                        tokio::select! {
                            _ = state.write_notify.notified() => {
                                // Writes queued - wake immediately
                                break;
                            }
                            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                        }
                        if tokio::time::Instant::now() >= sleep_deadline {
                            break;
                        }
                        let cur = state.settings.lock().await;
                        if cur.version != current_version {
                            tracing::info!(
                                "Settings changed (v{} → v{}) - reconnecting",
                                current_version,
                                cur.version
                            );
                            break;
                        }
                        if cur.interval_secs != interval_secs {
                            break;
                        }
                    }
                    // If settings version changed, reconnect
                    let cur = state.settings.lock().await;
                    if cur.version != current_version {
                        break; // exit inner loop → outer loop re-reads settings
                    }
                }

                // ---- Disconnected (fell out of inner loop) ----
                tracing::warn!(
                    host = %settings.host,
                    "Disconnecting from inverter - will reconnect"
                );
                client.disconnect().await;

                // Tally dead sessions for back-off escalation. A session that
                // never produced a successful Modbus read (zombie dongle, or
                // warmup/liveness failure) increments the counter; a productive
                // session resets it so the next reconnect uses the default delay.
                reconnect.note_session_end();

                // Clear the latest snapshot so the next connection starts fresh.
                // Without this, stale/corrupted values from the old session
                // persist as the sanitizer's "previous" reference.
                {
                    let mut latest = state.latest_snapshot.lock().await;
                    *latest = None;
                }
                *state.primary_snapshot.lock().await = None;

                tracing::debug!("Disconnected - entering reconnect cycle");

                // Clear connection timestamp when the connection drops.
                if let Ok(mut guard) = state.connected_since.lock() {
                    *guard = None;
                }

                {
                    let mut cs = state.connection_state.lock().await;
                    *cs = ConnectionState::Reconnecting;
                }
                let _ = state.tx.send(PollMessage::Connection {
                    state: ConnectionState::Reconnecting,
                    host: settings.host.clone(),
                    connected_since_epoch_ms: None,
                });

                // Notify if the user has opted in to connection-lost alerts.
                crate::alerts::send_connection_lost_notification(&state, &settings.host).await;
            }
            Err(e) => {
                tracing::warn!(
                    "Connection to {}:{} failed: {e}",
                    settings.host,
                    settings.port
                );

                {
                    let mut cs = state.connection_state.lock().await;
                    *cs = ConnectionState::Disconnected;
                }
                if let Ok(mut guard) = state.connected_since.lock() {
                    *guard = None;
                }

                let _ = state.tx.send(PollMessage::Connection {
                    state: ConnectionState::Disconnected,
                    host: settings.host.clone(),
                    connected_since_epoch_ms: None,
                });

                // Track consecutive connect failures for frontend.
                state
                    .connect_failures
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

                // ---- Auto-discovery on persistent connection failure ----
                // After N consecutive failures, scan the LAN for the dongle
                // in case its IP changed (DHCP renewal, etc.). If exactly one
                // alternative inverter is found, auto-switch to it.
                consecutive_connect_failures = consecutive_connect_failures.wrapping_add(1);
                if crate::inverter::auto_discovery::discovery_due(
                    settings.disable_auto_discovery,
                    consecutive_connect_failures,
                    last_discovery_time,
                    Instant::now(),
                ) {
                    last_discovery_time = Some(Instant::now());
                    tracing::warn!(
                        "Auto-discovery: {} consecutive failures to reach {}:{}. Scanning LAN...",
                        consecutive_connect_failures,
                        settings.host,
                        settings.port
                    );

                    let subnets = crate::inverter::discovery::detect_lan_subnets();
                    let inverters =
                        crate::inverter::discovery::scan_multiple_subnets(&subnets).await;

                    if crate::inverter::auto_discovery::apply_discovery(
                        &state,
                        &settings.host,
                        settings.port,
                        &inverters,
                    )
                    .await
                    {
                        // Reset counters so we try the new host immediately with
                        // a fresh TCP connect, not a stale backoff.
                        consecutive_connect_failures = 0;
                        reconnect.reset_connect_backoff();
                    }
                }
            }
        }

        // ---- Back-off before retry ----
        // Wake early if a manual `POST /api/reconnect` arrives mid-sleep.
        // Without this, the user can click "Retry now" during a 10-minute
        // zombie-dongle back-off and see no effect for up to 10 minutes
        // (the increment is still detected at the top of the next outer
        // iteration, but only after the sleep completes).
        // ---- Flap gate ----
        // Engage when the frontend has been data-starved past the threshold —
        // the signature of a flapping dongle. Only engages here (never
        // disengages; stand-down happens in the poll loop on a sustained run
        // of good polls). Sticky so an isolated success mid-flap doesn't
        // reset it.
        // Recompute the flap gate and the reconnect delay (the max of the
        // connect-failure, dead-session, and flap gates). Engages the flap
        // (sticky) if the frontend has been data-starved past the threshold.
        let delay = reconnect.reconnect_delay(Instant::now());
        let sleep_start = tokio::time::Instant::now();
        let sleep_deadline = sleep_start + delay;
        loop {
            state.health.poll_beat(crate::health::POLL_IDLE_BUDGET);
            let now = tokio::time::Instant::now();
            if now >= sleep_deadline {
                break;
            }
            // Tick once per second so we can notice a fresh reconnect
            // request without burning the full delay. We don't use a
            // Notify here because `reconnect_request` is a counter, not a
            // notification — the comparison loop is the wake mechanism.
            let remaining = sleep_deadline - now;
            tokio::select! {
                _ = tokio::time::sleep(remaining.min(Duration::from_secs(1))) => {}
                _ = state.write_notify.notified() => {
                    tracing::debug!("Write notification received during back-off, waking early");
                    break;
                }
            }
            // Has a manual reconnect been requested since we went to sleep?
            let cur_req = state
                .reconnect_request
                .load(std::sync::atomic::Ordering::Relaxed);
            if cur_req != reconnect.last_seen_reconnect_request() {
                tracing::info!("Manual reconnect requested during back-off — waking early");
                break;
            }
        }
        reconnect.escalate_connect_backoff();
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Build the per-array solar summary for "% of max" display (issue #110).
///
/// Combines:
/// - DC strings PV1/PV2, when the user has entered a rated kWp
///   (`settings.pv1_rated_kw` / `pv2_rated_kw`). Power comes from the
///   inverter's IR registers (already decoded into `snapshot.pv1_power` /
///   `pv2_power`); today's energy from the per-string counters.
/// - External CT meters the user has labelled as solar
///   (`settings.solar_arrays`), typical for AC-coupled systems whose
///   panels feed a separate inverter measured by a GivEnergy CT clamp.
///   Power is the meter's total active power (unsigned, so a reversed
///   clamp still reads as generation); today's energy is unknown (CT
///   meters only expose cumulative totals) and stays `None`.
///
/// DC strings with no rated config are omitted entirely, so a default
/// hybrid install sees no change until the user opts in. Meter entries
/// with `rated_kw == 0` are still surfaced (power-only); the FE hides
/// the % when the rating is zero.
/// Noise floor for meter-sourced solar arrays (AC-coupled CT clamps),
/// in watts. Mirrors the frontend's `DEFAULT_NOISE_THRESHOLD_W` in
/// `src/lib/energyFlow.ts`: after dusk a CT on a solar inverter's AC
/// output picks up a few watts of the inverter's own standby draw, and
/// that must not surface as overnight "generation" (issue #273).
pub(crate) const SOLAR_METER_NOISE_THRESHOLD_W: u32 = 20;

/// Stamp the settings-derived solar-array fields (`solar_arrays`,
/// `pv1_pct`, `pv2_pct`) onto a snapshot. Extracted from the poll loop so
/// `POST /api/settings` can apply the same stamping to the *current*
/// snapshot immediately after a save: the poll loop can be busy draining
/// queued register writes for minutes after a control-page change (each
/// write costs a 1.5 s inter-write gap), and without this re-stamp the
/// Solar page's Solar Arrays card would lag a settings save by that entire
/// drain window.
pub(crate) fn stamp_solar_array_fields(
    snapshot: &mut InverterSnapshot,
    settings: &crate::settings::Settings,
) {
    // CT daily energy is derived earlier in the poll cycle by
    // `apply_ct_solar_authority`. Rebuilding the settings-derived array list
    // must not erase that value; retain it by meter address while refreshing
    // the configuration-dependent fields.
    let ct_today_by_meter: std::collections::BTreeMap<u8, f64> = snapshot
        .solar_arrays
        .iter()
        .filter_map(|array| {
            (array.source == SolarArraySource::Meter)
                .then_some(array.meter_address)
                .flatten()
                .zip(array.today_kwh)
        })
        .collect();
    snapshot.solar_arrays = compute_solar_arrays(snapshot, settings);
    for array in &mut snapshot.solar_arrays {
        if array.source == SolarArraySource::Meter {
            if let Some(meter_address) = array.meter_address {
                array.today_kwh = ct_today_by_meter.get(&meter_address).copied();
            }
        }
    }
    snapshot.pv1_pct = if settings.pv1_rated_kw > 0.0 {
        Some((snapshot.pv1_power.max(0) as f64 * 100.0) / (settings.pv1_rated_kw * 1000.0))
    } else {
        None
    };
    snapshot.pv2_pct = if settings.pv2_rated_kw > 0.0 {
        Some((snapshot.pv2_power.max(0) as f64 * 100.0) / (settings.pv2_rated_kw * 1000.0))
    } else {
        None
    };
}

pub(crate) fn compute_solar_arrays(
    snapshot: &InverterSnapshot,
    settings: &crate::settings::Settings,
) -> Vec<SolarArraySummary> {
    let mut out = Vec::new();

    // PV1 / PV2 DC strings (hybrid / DC-coupled). Only surface a string
    // once the user has given it a rated capacity — otherwise the existing
    // Solar page already shows raw kW and there's nothing to add.
    if settings.pv1_rated_kw > 0.0 {
        out.push(SolarArraySummary {
            source: SolarArraySource::Pv1,
            name: String::new(),
            power_w: snapshot.pv1_power.max(0) as u32,
            rated_kw: settings.pv1_rated_kw,
            today_kwh: Some(snapshot.today_pv1_kwh as f64),
            meter_address: None,
        });
    }
    if settings.pv2_rated_kw > 0.0 {
        out.push(SolarArraySummary {
            source: SolarArraySource::Pv2,
            name: String::new(),
            power_w: snapshot.pv2_power.max(0) as u32,
            rated_kw: settings.pv2_rated_kw,
            today_kwh: Some(snapshot.today_pv2_kwh as f64),
            meter_address: None,
        });
    }

    // External CT meters labelled as solar (AC-coupled / separate inverters).
    for arr in &settings.solar_arrays {
        // Only 1-8 are real external CT clamp addresses; 0x00 is the
        // synthetic built-in grid CT and must never be treated as a solar
        // array (its power is grid import/export, not generation).
        if !(1..=8).contains(&arr.meter_address) {
            continue;
        }
        if let Some(meter) = snapshot
            .meters
            .iter()
            .find(|m| m.address == arr.meter_address)
        {
            out.push(SolarArraySummary {
                source: SolarArraySource::Meter,
                name: arr.name.clone(),
                // A CT on a solar inverter's AC output reads generation
                // flowing out to the bus; take the absolute value so a
                // physically reversed clamp still shows as positive output.
                // Below the noise floor the reading is standby draw /
                // clamp noise, not generation — report 0 W so the Solar
                // page doesn't show overnight "generating" (issue #273).
                power_w: {
                    let magnitude = meter.p_active_total.unsigned_abs();
                    if magnitude > SOLAR_METER_NOISE_THRESHOLD_W {
                        magnitude
                    } else {
                        0
                    }
                },
                rated_kw: arr.rated_kw,
                today_kwh: None,
                meter_address: Some(arr.meter_address),
            });
        }
    }

    out
}

/// Threshold (kWh) for a solar CT meter's cumulative energy counter to be
/// considered "new day" rather than a stale baseline carried across a
/// reboot: if the current counter is more than this far *below* the stored
/// baseline, the meter (or dongle) has been swapped/reset and the baseline
/// must be reseeded from the current reading instead of producing a
/// negative "today" energy.
pub(crate) const SOLAR_METER_BASELINE_RESEED_DELTA_KWH: f64 = 1.0;

/// Modulus of the external meter's uint16 deci-kWh energy counters.
///
/// The meter exposes each active-energy counter in one 16-bit register, so
/// 6553.6 kWh of accumulated energy brings it back to 0.0 kWh.
pub(crate) const SOLAR_METER_COUNTER_MODULUS_KWH: f64 = 6553.6;

/// High/low window used to distinguish a normal counter rollover from an
/// arbitrary meter reset. A rollover is only recognised when the old value is
/// near the top of the uint16 range and the new value is near zero; ordinary
/// decreases continue to follow the existing reset/recovery path.
const SOLAR_METER_COUNTER_WRAP_WINDOW_KWH: f64 = 100.0;

fn solar_meter_counter_wrapped(current: f64, previous: f64) -> bool {
    current < previous
        && previous >= SOLAR_METER_COUNTER_MODULUS_KWH - SOLAR_METER_COUNTER_WRAP_WINDOW_KWH
        && current <= SOLAR_METER_COUNTER_WRAP_WINDOW_KWH
}

/// Return a non-negative counter delta, including one normal uint16 rollover.
fn solar_meter_counter_delta(current: f64, previous: f64) -> f64 {
    if current >= previous {
        current - previous
    } else if solar_meter_counter_wrapped(current, previous) {
        current + SOLAR_METER_COUNTER_MODULUS_KWH - previous
    } else {
        0.0
    }
}

/// Per-clamp plausibility ceiling for the CT "today" delta (issue #294).
/// Mirrors the history-side 30 kW counter-delta bound: no residential
/// clamp sees more than ~30 kW sustained, so a day's delta can never
/// grow faster than 30 kW × hours-since-midnight (+1 kWh margin). The
/// CT path runs after the sanitizer, so without this bound a single
/// corrupt counter read rode straight into the Status tile and history,
/// where MAX bucketing preserved the plateau for the rest of the day.
pub(crate) const SOLAR_METER_MAX_PLAUSIBLE_KW: f64 = 30.0;

/// After this many consecutive implausible deltas a solar CT meter's
/// jump is treated as persistent (not a transient corrupt read): the
/// baseline carries the last accepted energy forward and accumulation
/// resumes from the counter's new resting point. Mirrors the
/// sanitizer's consecutive-read confirmation conventions.
pub(crate) const CT_METER_RESEED_AFTER_REJECTIONS: u32 = 3;

/// The counter read a meter's per-poll jump bound is anchored at: the
/// cumulative counters as of the last accepted read, and when it happened.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CtMeterLastRead {
    pub(crate) import_kwh: f64,
    pub(crate) export_kwh: f64,
    pub(crate) at: chrono::NaiveDateTime,
}

/// In-memory per-meter recovery tracking for [`apply_ct_solar_authority`]
/// (issue #294). Deliberately not persisted: it only shapes within-day
/// recovery, and updating it every poll would rewrite settings.json on
/// every cycle.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct CtMeterRecovery {
    /// Last accepted same-day delta (kWh) — the value the meter holds at
    /// while its counter reads implausibly.
    pub(crate) accepted_today_kwh: f64,
    /// Consecutive polls whose delta was rejected as implausible.
    pub(crate) consecutive_rejections: u32,
    /// Anchor for the per-poll jump bound: the counters as of the last
    /// accepted read. `None` until the meter's first read of the run, in
    /// which case only the day-shaped baseline ceiling guards the read.
    pub(crate) last_read: Option<CtMeterLastRead>,
}

/// Apply CT-meter solar authority (issue #277).
///
/// On AC-coupled systems the inverter's own PV registers mirror the AC
/// output of the (separate) solar inverter with its own refresh cadence,
/// so the Overview "Solar" figure and the CT-meter array card disagree for
/// a minute at a time. When the user has labelled any external CT meter
/// (1–8) as a solar array, the CT clamp is treated as the authoritative
/// measurement of solar: every downstream consumer (wheel, Overview,
/// history, alerts) reads the same CT-derived figures by construction.
///
/// This mutates `snapshot`:
/// - `solar_power` becomes the Σ of the meter-backed solar arrays'
///   `power_w` ONLY — DC-string cards surfaced by `compute_solar_arrays`
///   stay visible individually but do NOT add into the aggregate. On an
///   AC-coupled box the inverter's own PV registers already mirror the
///   same solar the CT measures (different refresh cadence) so keeping
///   them would double-count. On a hybrid that genuinely has both DC
///   strings and a configured solar CT this means the aggregate uses the
///   CT only; per-string cards still show per-array power.
/// - `today_solar_kwh` becomes the Σ of per-meter counter deltas since
///   the persisted midnight baseline ONLY, for the same reason (the
///   inverter's register-based today counters mirror CT-measured
///   generation on an AC-coupled box). The baseline map (in
///   `baselines`) is reseeded at local midnight and on counter resets;
///   reseeded entries drive the `bool` return so the caller can persist
///   them. Each same-day delta is bounded twice (issue #294): the
///   primary per-poll bound rejects any single-poll counter rise over
///   `SOLAR_METER_MAX_PLAUSIBLE_KW` × elapsed-since-last-accepted-read
///   plus 1 kWh (no poll interval can generate more, so even a jump the
///   growing day-shaped ceiling would let through is caught on
///   arrival), and the day-shaped
///   `SOLAR_METER_MAX_PLAUSIBLE_KW` × hours-since-midnight + 1 kWh
///   ceiling backstops a run's first read where no per-poll anchor
///   exists yet. Both feed one two-stage recovery tracked in
///   `recovery`:
///   an implausible delta holds the meter's last accepted value
///   without touching its baseline (a transient corrupt read self-heals
///   on the next poll); after `CT_METER_RESEED_AFTER_REJECTIONS`
///   consecutive rejections the jump is persistent, so the jumped
///   counter's baseline reseeds to (current − accepted) — the day's
///   real energy survives and accumulation resumes from the new
///   resting point — instead of poisoning the aggregate.
/// - Per-array `today_kwh` is stamped onto the meter entries in
///   `snapshot.solar_arrays` (they ship `None` today, issue #110).
///
/// No-op when no meter-backed solar arrays are configured — hybrid /
/// DC-coupled installs keep the inverter-register path untouched.
/// Also no-op when any configured solar CT is absent from this cycle's
/// reads (the `all_configured_read` guard, review finding #2): a
/// transient meter outage must not zero the solar aggregate, the
/// inverter-register reading is the safer fallback.
///
/// Returns `true` when at least one baseline entry was reseeded (caller
/// persists via `persist_solar_meter_baselines`), `false` otherwise.
pub(crate) fn apply_ct_solar_authority(
    snapshot: &mut InverterSnapshot,
    settings: &crate::settings::Settings,
    baselines: &mut std::collections::BTreeMap<String, crate::settings::SolarMeterBaseline>,
    recovery: &mut std::collections::BTreeMap<String, CtMeterRecovery>,
    now_local: chrono::NaiveDateTime,
) -> bool {
    // Configured solar CT meters (addresses 1–8) that the user has
    // labelled as arrays. This is the *expected* meter set for this
    // cycle; `snapshot.meters` only contains meters that were actually
    // read this cycle, so a configured address missing from it means
    // the meter is absent/unread (dropped, or discovery hasn't found it
    // yet; it looks again every 2 minutes, issue #473) — NOT a reading of 0 W.
    let configured_addrs: Vec<u8> = settings
        .solar_arrays
        .iter()
        .map(|a| a.meter_address)
        .filter(|&addr| (1..=8).contains(&addr))
        .collect();

    // Split snapshot borrows: solar_arrays (immutable first pass), then
    // solar_power / today_solar_kwh / per-array today_kwh writes.
    let meter_entries: Vec<(u8, i32)> = snapshot
        .solar_arrays
        .iter()
        .filter(|a| a.source == SolarArraySource::Meter)
        .filter_map(|a| a.meter_address)
        .filter(|&addr| (1..=8).contains(&addr))
        .map(|addr| {
            let p = snapshot
                .meters
                .iter()
                .find(|m| m.address == addr)
                .map(|m| m.p_active_total)
                .unwrap_or(0);
            (addr, p)
        })
        .collect();

    if meter_entries.is_empty() {
        return false; // no meter-backed arrays: nothing to do
    }

    // Absent-meter fallback (review finding #2): if any configured solar
    // CT meter is missing from this cycle's reads, the CT sum is
    // incomplete and must not override the inverter's own PV-register
    // solar — that would zero (or under-report) solar for the duration
    // of a transient meter outage. Distinguish "meter present, reads
    // ~0" (genuine 0, CT authority applies) from "meter absent/unread"
    // (fall back to the register path for this cycle). solar_power /
    // today_solar_kwh were decoded from the inverter registers this
    // cycle, so leaving them untouched is the correct fallback.
    let all_configured_read = configured_addrs
        .iter()
        .all(|&addr| snapshot.meters.iter().any(|m| m.address == addr));
    if !all_configured_read {
        tracing::debug!(
            "Solar CT meter absent this cycle — keeping inverter PV-register solar (CT authority skipped)"
        );
        return false;
    }

    let day_str = now_local.date().format("%Y-%m-%d").to_string();
    let mut any_reseeded = false;

    // Power override: when a solar CT is configured, the CT is the sole
    // authority — the inverter's own PV registers on an AC-coupled box
    // mirror the same generation the clamp measures (refreshed on the
    // dongle's own cadence), so keeping them would double-count. Any
    // DC-string arrays surfaced by compute_solar_arrays stay visible as
    // cards but do not contribute to the aggregate.
    let ct_power_w: i64 = snapshot
        .solar_arrays
        .iter()
        .filter(|a| a.source == SolarArraySource::Meter)
        .map(|a| a.power_w as i64)
        .sum();
    snapshot.solar_power = ct_power_w as i32;

    // Today energy: Σ max(Δimport, Δexport) per meter + Σ DC today counters.
    let mut ct_today_kwh: f64 = 0.0;
    let mut today_by_meter: std::collections::BTreeMap<u8, f64> = std::collections::BTreeMap::new();
    for &(addr, _p) in &meter_entries {
        let Some(meter) = snapshot.meters.iter().find(|m| m.address == addr) else {
            continue;
        };
        let key = addr.to_string();
        let current_import = meter.e_import_active_kwh as f64;
        let current_export = meter.e_export_active_kwh as f64;

        let mut force_reseed = false;
        // What the baseline becomes if (re)seeded this cycle: the raw
        // counters normally, or a carry-forward value when a persistent
        // counter jump forces a staged reseed (below).
        let mut seed_import = current_import;
        let mut seed_export = current_export;
        let today_kwh = match baselines.get(&key) {
            Some(b) if b.day == day_str => {
                // Same day: delta from baseline. Take the larger of the
                // import/export deltas — the solar CT's generation flows
                // one way, whichever the clamp orientation records.
                let import_wrapped = solar_meter_counter_wrapped(current_import, b.e_import_kwh);
                let export_wrapped = solar_meter_counter_wrapped(current_export, b.e_export_kwh);
                let d_import = solar_meter_counter_delta(current_import, b.e_import_kwh);
                let d_export = solar_meter_counter_delta(current_export, b.e_export_kwh);
                // Meter swap / counter reset: both counters fell far below
                // the stored baseline. A normal rollover can also make both
                // raw values smaller, but only when both decreases have the
                // high-to-low shape of a uint16 wrap; keep that case as a
                // legitimate delta instead of reseeding.
                if current_import < b.e_import_kwh - SOLAR_METER_BASELINE_RESEED_DELTA_KWH
                    && current_export < b.e_export_kwh - SOLAR_METER_BASELINE_RESEED_DELTA_KWH
                    && !(import_wrapped && export_wrapped)
                {
                    let rec = recovery.entry(key.clone()).or_default();
                    *rec = CtMeterRecovery {
                        last_read: Some(CtMeterLastRead {
                            import_kwh: current_import,
                            export_kwh: current_export,
                            at: now_local,
                        }),
                        ..Default::default()
                    };
                    force_reseed = true;
                    0.0
                } else {
                    let delta = d_import.max(d_export);
                    let rec = recovery.entry(key.clone()).or_default();
                    // Issue #294: bound the delta the same way the sanitizer
                    // bounds the inverter registers (the CT path runs after
                    // sanitization, so this is that check's last line of
                    // defence). Two bounds sharing one recovery tracker:
                    //
                    // - Per-poll (primary): between two accepted reads the
                    //   counter can only rise by SOLAR_METER_MAX_PLAUSIBLE_KW
                    //   × elapsed + 1 kWh. The day-shaped ceiling below grows
                    //   all day, so a mid-size stuck jump (+200 kWh
                    //   mid-morning) would slip under it and inflate the day
                    //   until midnight — no single poll interval can
                    //   generate that much, so the per-poll bound catches
                    //   the jump on arrival.
                    // - Day-shaped (backstop): the first read of a run has
                    //   no per-poll anchor yet (app start / restart), so it
                    //   is guarded by SOLAR_METER_MAX_PLAUSIBLE_KW ×
                    //   hours-since-midnight + 1 kWh vs the persisted
                    //   baseline.
                    //
                    // Recovery is staged: an implausible delta holds the
                    // meter's last accepted value without touching its
                    // baseline or its per-poll anchor (a transient corrupt
                    // read self-heals on the next poll); after
                    // CT_METER_RESEED_AFTER_REJECTIONS consecutive
                    // rejections the jump is persistent, so the baseline
                    // reseeds to (current − accepted) — the day's real
                    // energy survives and accumulation resumes from the new
                    // resting point — instead of poisoning the aggregate.
                    let poll_violation = rec.last_read.as_ref().and_then(|last| {
                        let elapsed_hours = ((now_local - last.at).num_seconds().max(0) as f64
                            / 3600.0)
                            .max(1.0 / 60.0);
                        let poll_ceiling = SOLAR_METER_MAX_PLAUSIBLE_KW * elapsed_hours + 1.0;
                        let poll_jump = solar_meter_counter_delta(current_import, last.import_kwh)
                            .max(solar_meter_counter_delta(current_export, last.export_kwh));
                        (poll_jump > poll_ceiling).then_some((poll_jump, poll_ceiling))
                    });
                    let elapsed_hours = (now_local.time().num_seconds_from_midnight() as f64
                        / 3600.0)
                        .max(1.0 / 60.0);
                    let ceiling = SOLAR_METER_MAX_PLAUSIBLE_KW * elapsed_hours + 1.0;
                    let violation =
                        poll_violation.or_else(|| (delta > ceiling).then_some((delta, ceiling)));
                    if let Some((jump, bound)) = violation {
                        rec.consecutive_rejections += 1;
                        tracing::warn!(
                            meter = addr,
                            delta_kwh = delta,
                            jump_kwh = jump,
                            ceiling_kwh = bound,
                            rejections = rec.consecutive_rejections,
                            "Solar CT counter jumped implausibly — rejecting the delta"
                        );
                        if rec.consecutive_rejections >= CT_METER_RESEED_AFTER_REJECTIONS {
                            // Stage 2 — the jump is persistent (three
                            // consecutive rejections): reseed the jumped
                            // counter's baseline to (current − accepted) so
                            // the day's real energy survives and this cycle
                            // carries it, instead of dropping to 0.
                            let accepted = rec.accepted_today_kwh;
                            tracing::warn!(
                                meter = addr,
                                carried_kwh = accepted,
                                "Solar CT counter shift is persistent — carrying accepted energy forward and reseeding"
                            );
                            if d_export >= d_import {
                                seed_export = (current_export - accepted).max(0.0);
                            } else {
                                seed_import = (current_import - accepted).max(0.0);
                            }
                            // Re-anchor the per-poll bound at the new
                            // resting point — a stale pre-jump anchor would
                            // re-violate on every later poll and reseed
                            // again.
                            rec.last_read = Some(CtMeterLastRead {
                                import_kwh: current_import,
                                export_kwh: current_export,
                                at: now_local,
                            });
                            rec.consecutive_rejections = 0;
                            force_reseed = true;
                            accepted
                        } else {
                            // Stage 1 — possibly transient: hold the last
                            // accepted value; the untouched baseline and
                            // anchor let a healthy next read recover the
                            // true figure.
                            rec.accepted_today_kwh
                        }
                    } else {
                        rec.consecutive_rejections = 0;
                        rec.accepted_today_kwh = delta;
                        rec.last_read = Some(CtMeterLastRead {
                            import_kwh: current_import,
                            export_kwh: current_export,
                            at: now_local,
                        });
                        delta
                    }
                }
            }
            Some(_) | None => {
                // New day / first run / meter swap: seed baseline from the
                // current counters. Today starts at 0 and accumulates from
                // here. The recovery tracker restarts with the day, anchored
                // at this read so every later poll gets per-poll coverage.
                let rec = recovery.entry(key.clone()).or_default();
                *rec = CtMeterRecovery {
                    last_read: Some(CtMeterLastRead {
                        import_kwh: current_import,
                        export_kwh: current_export,
                        at: now_local,
                    }),
                    ..Default::default()
                };
                0.0
            }
        };

        // Insert a baseline only when it's actually new (first read of a
        // new day / first run / reseed after a counter reset). Re-writing
        // it every poll with the *current* counters would collapse
        // "today" to the last poll's delta instead of accumulating since
        // midnight, so the same-day case never touches the map.
        let needs_persist = match baselines.get(&key) {
            Some(b) => b.day != day_str || force_reseed,
            None => true,
        };
        if needs_persist {
            let entry = crate::settings::SolarMeterBaseline {
                day: day_str.clone(),
                e_import_kwh: seed_import,
                e_export_kwh: seed_export,
            };
            baselines.insert(key, entry);
            any_reseeded = true;
        }
        today_by_meter.insert(addr, today_kwh);
        ct_today_kwh += today_kwh;
    }

    // Today energy follows the same rule: the CT counters are the sole
    // authority for the aggregate. DC-string cards keep their own
    // per-array figures but don't add into the total (their register
    // energy mirrors the same generation on an AC-coupled box).
    snapshot.today_solar_kwh = ct_today_kwh as f32;

    // Stamp per-array today_kwh onto meter entries.
    for arr in snapshot.solar_arrays.iter_mut() {
        if arr.source == SolarArraySource::Meter {
            if let Some(addr) = arr.meter_address {
                if let Some(kwh) = today_by_meter.get(&addr) {
                    arr.today_kwh = Some(*kwh);
                }
            }
        }
    }

    any_reseeded
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_dispatch_hold_never_captures_hr318_from_before_the_charge_caps_write() {
        // Code review #9: the charge cap writes HR 318 mid-poll. A hold
        // starting later in the same poll read mode 0 from before that write,
        // saved it as the prior, and paused with mode 2, losing the cap's
        // charge pause for the whole dispatch.
        use crate::inverter::model::BatteryMode;
        use crate::inverter::state_machines::{
            check_native_dispatch_hold, DispatchHoldRetry, DispatchHoldState,
        };
        let mut snapshot = InverterSnapshot {
            timestamp: 1_800_000_000,
            battery_mode: BatteryMode::Eco,
            device_type: DeviceType::AllInOne6kW,
            inverter_serial: "AIO-1".into(),
            battery_pause_mode_raw: Some(0),
            battery_pause_slot_start_raw: Some(0),
            battery_pause_slot_end_raw: Some(0),
            battery_pause_registers_observed_at: Some(1_800_000_000),
            ..Default::default()
        };
        pause_registers_written(&mut snapshot);
        let mut state = DispatchHoldState::Idle;
        let mut retry = DispatchHoldRetry::default();
        let mut record = None;
        let writes = check_native_dispatch_hold(
            &snapshot,
            true,
            &mut state,
            &mut retry,
            &mut record,
            false,
            false,
        );
        assert!(writes.is_none(), "waits for a read after the cap's write");
        assert_eq!(record, None);
        assert_eq!(state, DispatchHoldState::Idle);
    }
    use super::*;

    #[test]
    fn the_caps_failing_pause_leaves_the_alert_for_a_discharge_owner() {
        let mut retry = crate::inverter::native_pause::NativePauseRetry {
            failing: true,
            ..Default::default()
        };
        assert!(!take_native_failing_alert(&mut retry, "charge_cap", 1500));
        assert!(take_native_failing_alert(&mut retry, "load_limiter", 1500));
        assert!(
            !take_native_failing_alert(&mut retry, "load_limiter", 1500),
            "once"
        );
    }

    #[test]
    fn a_calibration_restore_names_the_pause_it_puts_back() {
        use crate::modbus::registers::{
            HR_BATTERY_PAUSE_MODE, HR_BATTERY_PAUSE_SLOT_1_END, HR_BATTERY_PAUSE_SLOT_1_START,
        };
        let w = |address, value| (address, value);
        let writes = [
            w(HR_BATTERY_PAUSE_MODE, 2),
            w(HR_BATTERY_PAUSE_SLOT_1_START, 1900),
            w(HR_BATTERY_PAUSE_SLOT_1_END, 1600),
            w(110, 20),
        ];
        assert_eq!(hr318_from_writes(&writes, |w| *w), Some((2, 1900, 1600)));
        // Mode-only models restore HR 318 alone.
        assert_eq!(
            hr318_from_writes(&[w(HR_BATTERY_PAUSE_MODE, 0)], |w| *w),
            Some((0, 0, 0))
        );
        // A restore that never touches HR 318 owes nothing.
        assert_eq!(hr318_from_writes(&[w(110, 20)], |w| *w), None);
    }

    const FIXED_NOW_MS: i64 = 1_700_000_000_000;
    use crate::inverter::model::{DeviceType, MeterData};
    use crate::settings::{
        Settings, SolarArrayConfig, SolarMeterBaseline, TariffConfig, TariffSlot,
    };
    use crate::test_util::with_isolated_config_dir_async;

    /// Assert Force Charge ownership is still held in memory and in the
    /// durable ledger.
    async fn assert_force_charge_retained(state: &Arc<AppState>, label: &str) {
        assert!(state.force_charge_revert.lock().await.is_some(), "{label}");
        assert!(
            state.force_charge_restoration.lock().await.is_some(),
            "{label}"
        );
        assert!(
            state
                .command_ledger
                .has_active_start("force_charge")
                .unwrap(),
            "{label}: durable ownership must survive"
        );
    }

    fn valid_lv_battery_data() -> Vec<u16> {
        let mut data = vec![0u16; 60];
        data[22] = 0;
        data[23] = 50_000; // IR(82-83): 50.0 V
        data[24] = 0;
        data[25] = 16_000; // IR(84-85): 160 Ah
        data[40] = 50; // IR(100): 50% SOC
        for (index, bytes) in b"BG1234G567".chunks_exact(2).enumerate() {
            data[50 + index] = u16::from_be_bytes([bytes[0], bytes[1]]);
        }
        data[43] = 250; // IR(103): 25.0 °C
        data
    }

    #[test]
    fn lv_battery_poll_gate_admits_only_valid_present_modules() {
        let valid = valid_lv_battery_data();
        assert!(valid_lv_battery_response(&valid));

        let mut zero_soc = valid.clone();
        zero_soc[40] = 0;
        assert!(valid_lv_battery_response(&zero_soc));

        let mut absent = valid.clone();
        absent[43] = 0xF556;
        assert!(!valid_lv_battery_response(&absent));

        assert!(!valid_lv_battery_response(&[0; 60]));
        assert!(!valid_lv_battery_response(&[0; 20]));
    }

    /// CODE_REVIEW.md BLOCKER: the durable stop-pending marker drives
    /// poll-loop exit repairs — but never while an API mutation holds the
    /// action lock, or the repair would starve the handler's awaited exit
    /// batches past their completion timeout.
    #[tokio::test]
    async fn stop_pending_marker_is_suppressed_while_action_lock_is_held() {
        with_isolated_config_dir_async(|| async {
            let state = AppState::new();
            state
                .timed_export_stop_pending
                .store(true, std::sync::atomic::Ordering::Release);
            assert!(
                effective_timed_export_stop_pending(&state).await,
                "with the lock free, the marker drives the repair"
            );

            let _guard = state.timed_export_action_lock.lock().await;
            assert!(
                !effective_timed_export_stop_pending(&state).await,
                "a held action lock (an in-flight stop/enable/slot-save) must suppress the repair"
            );

            drop(_guard);
            assert!(effective_timed_export_stop_pending(&state).await);

            state
                .timed_export_stop_pending
                .store(false, std::sync::atomic::Ordering::Release);
            assert!(!effective_timed_export_stop_pending(&state).await);
        })
        .await;
    }

    /// Build a `MeterData` with only the fields `compute_solar_arrays`
    /// inspects set; the rest are zeroed. `MeterData` doesn't derive
    /// `Default` (it has no sensible per-field defaults), so tests build it
    /// via this helper instead of `..Default::default()`.
    fn meter(address: u8, p_active_total: i32) -> MeterData {
        MeterData {
            address,
            v_phase_1: 240.0,
            v_phase_2: 0.0,
            v_phase_3: 0.0,
            i_phase_1: 0.0,
            i_phase_2: 0.0,
            i_phase_3: 0.0,
            i_ln: 0.0,
            i_total: 0.0,
            p_active_phase_1: p_active_total,
            p_active_phase_2: 0,
            p_active_phase_3: 0,
            p_active_total,
            p_reactive_total: 0,
            p_apparent_total: 0.0,
            pf_total: 0.0,
            frequency: 50.0,
            e_import_active_kwh: 0.0,
            e_export_active_kwh: 0.0,
        }
    }

    /// Variant of [`meter`] with cumulative energy counters set, for the
    /// CT-solar "today" baseline tests (issue #277).
    fn meter_with_energy(
        address: u8,
        p_active_total: i32,
        e_import: f32,
        e_export: f32,
    ) -> MeterData {
        MeterData {
            e_import_active_kwh: e_import,
            e_export_active_kwh: e_export,
            ..meter(address, p_active_total)
        }
    }

    // -- compute_solar_arrays (issue #110) -----------------------------------

    #[test]
    fn solar_arrays_empty_when_nothing_configured() {
        let snap = InverterSnapshot {
            pv1_power: 3000,
            ..Default::default()
        };
        let settings = Settings::default();
        // No rated capacities configured → nothing surfaced. A default
        // install is unaffected until the user opts in via Settings.
        assert!(compute_solar_arrays(&snap, &settings).is_empty());
    }

    #[test]
    fn solar_arrays_dc_strings_surfaced_with_today_energy() {
        let snap = InverterSnapshot {
            pv1_power: 4200,
            pv2_power: 1800,
            today_pv1_kwh: 18.5,
            today_pv2_kwh: 7.5,
            ..Default::default()
        };
        let settings = Settings {
            pv1_rated_kw: 6.0,
            pv2_rated_kw: 4.2,
            ..Default::default()
        };
        let arrays = compute_solar_arrays(&snap, &settings);
        assert_eq!(arrays.len(), 2);
        assert_eq!(arrays[0].source, SolarArraySource::Pv1);
        assert_eq!(arrays[0].power_w, 4200);
        assert_eq!(arrays[0].rated_kw, 6.0);
        assert_eq!(arrays[0].today_kwh, Some(18.5));
        assert_eq!(arrays[0].meter_address, None);
        assert_eq!(arrays[1].source, SolarArraySource::Pv2);
        assert_eq!(arrays[1].power_w, 1800);
        assert_eq!(arrays[1].today_kwh, Some(7.5));
    }

    #[test]
    fn solar_arrays_dc_power_clamped_at_zero() {
        // A negative DC power (shouldn't happen for generation, but the
        // dongle can glitch) must not surface as a huge unsigned value via
        // `as u32` wraparound. Clamp at 0.
        let snap = InverterSnapshot {
            pv1_power: -50,
            ..Default::default()
        };
        let settings = Settings {
            pv1_rated_kw: 6.0,
            ..Default::default()
        };
        let arrays = compute_solar_arrays(&snap, &settings);
        assert_eq!(arrays.len(), 1);
        assert_eq!(arrays[0].power_w, 0);
    }

    #[test]
    fn solar_arrays_ac_coupled_ct_meter_surfaced_unsigned() {
        // AC-coupled: panels feed a separate inverter measured by a CT
        // clamp at meter address 0x01. A physically reversed clamp reads
        // negative, but generation is unsigned.
        let snap = InverterSnapshot {
            meters: vec![meter(1, -4800), meter(2, 2600)],
            ..Default::default()
        };
        let settings = Settings {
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
            ..Default::default()
        };
        let arrays = compute_solar_arrays(&snap, &settings);
        assert_eq!(arrays.len(), 2);
        assert_eq!(arrays[0].source, SolarArraySource::Meter);
        assert_eq!(arrays[0].name, "East roof");
        assert_eq!(arrays[0].power_w, 4800); // |-4800|
        assert_eq!(arrays[0].rated_kw, 6.0);
        assert_eq!(arrays[0].today_kwh, None); // CT meters have no per-day counter
        assert_eq!(arrays[0].meter_address, Some(1));
        assert_eq!(arrays[1].power_w, 2600);
        assert_eq!(arrays[1].meter_address, Some(2));
        assert!(arrays[1].name.is_empty());
    }

    #[test]
    fn solar_arrays_meter_below_noise_floor_reports_zero() {
        // Issue #273: after dusk a solar CT clamp picks up the inverter's
        // standby draw (reporter saw ~16 W). That magnitude must not surface
        // as overnight generation on the Solar page — it reads as 0 W until
        // it clears the same 20 W noise floor the Power page tile uses.
        let snap = InverterSnapshot {
            meters: vec![meter(1, 16), meter(2, -18), meter(3, 21)],
            ..Default::default()
        };
        let settings = Settings {
            solar_arrays: vec![
                SolarArrayConfig {
                    meter_address: 1,
                    name: String::new(),
                    rated_kw: 6.0,
                },
                SolarArrayConfig {
                    meter_address: 2,
                    name: String::new(),
                    rated_kw: 6.0,
                },
                SolarArrayConfig {
                    meter_address: 3,
                    name: String::new(),
                    rated_kw: 6.0,
                },
            ],
            ..Default::default()
        };
        let arrays = compute_solar_arrays(&snap, &settings);
        assert_eq!(arrays.len(), 3);
        assert_eq!(arrays[0].power_w, 0, "+16 W standby draw → 0 W");
        assert_eq!(arrays[1].power_w, 0, "-18 W reversed-clamp noise → 0 W");
        assert_eq!(
            arrays[2].power_w, 21,
            "above the 20 W floor still reads through"
        );
    }

    #[test]
    fn solar_arrays_ignores_synthetic_grid_ct_and_out_of_range() {
        let snap = InverterSnapshot {
            meters: vec![meter(0, 5000), meter(9, 1000)],
            ..Default::default()
        };
        let settings = Settings {
            solar_arrays: vec![
                // 0x00 is the synthetic built-in grid CT — never a solar array.
                SolarArrayConfig {
                    meter_address: 0,
                    name: "grid".into(),
                    rated_kw: 5.0,
                },
                // 9 is outside the 1-8 clamp range.
                SolarArrayConfig {
                    meter_address: 9,
                    name: "bogus".into(),
                    rated_kw: 5.0,
                },
            ],
            ..Default::default()
        };
        // Both invalid entries dropped; no meter matched a valid address.
        assert!(compute_solar_arrays(&snap, &settings).is_empty());
    }

    #[test]
    fn solar_arrays_skips_meter_not_present_in_snapshot() {
        // A configured meter address that the dongle didn't report (clamp
        // offline) is skipped rather than surfaced with a phantom zero.
        let snap = InverterSnapshot::default();
        let settings = Settings {
            solar_arrays: vec![SolarArrayConfig {
                meter_address: 3,
                name: "Garage".into(),
                rated_kw: 3.68,
            }],
            ..Default::default()
        };
        assert!(compute_solar_arrays(&snap, &settings).is_empty());
    }

    #[test]
    fn solar_arrays_mixes_dc_strings_and_ct_meters() {
        // A hybrid with DC strings PLUS a separately-metered array (e.g. a
        // garage inverter on a CT) surfaces all three in one list.
        let snap = InverterSnapshot {
            pv1_power: 2000,
            pv2_power: 1500,
            today_pv1_kwh: 10.0,
            today_pv2_kwh: 6.0,
            meters: vec![meter(4, 3200)],
            ..Default::default()
        };
        let settings = Settings {
            pv1_rated_kw: 3.0,
            pv2_rated_kw: 2.5,
            solar_arrays: vec![SolarArrayConfig {
                meter_address: 4,
                name: "Garage".into(),
                rated_kw: 4.0,
            }],
            ..Default::default()
        };
        let arrays = compute_solar_arrays(&snap, &settings);
        assert_eq!(arrays.len(), 3);
        assert_eq!(arrays[0].source, SolarArraySource::Pv1);
        assert_eq!(arrays[1].source, SolarArraySource::Pv2);
        assert_eq!(arrays[2].source, SolarArraySource::Meter);
        assert_eq!(arrays[2].meter_address, Some(4));
    }

    // -- apply_ct_solar_authority (issue #277) --------------------------------

    /// Build a snapshot pre-stamped with CT + DC arrays the way the poll
    /// loop does, so `apply_ct_solar_authority` tests exercise the real
    /// input shape. Returns the settings used, so tests can mutate the
    /// configured meter set before calling `apply_ct_solar_authority`.
    fn ct_snapshot(
        meters: Vec<MeterData>,
        pv1_w: i32,
        today_pv1: f32,
    ) -> (InverterSnapshot, Settings) {
        let settings = Settings {
            pv1_rated_kw: 5.0,
            solar_arrays: vec![SolarArrayConfig {
                meter_address: 1,
                name: "Roof".into(),
                rated_kw: 9.48,
            }],
            ..Default::default()
        };
        let mut snap = InverterSnapshot {
            pv1_power: pv1_w,
            today_pv1_kwh: today_pv1,
            solar_power: pv1_w, // inverter register sum pre-override
            today_solar_kwh: today_pv1,
            meters,
            ..Default::default()
        };
        snap.solar_arrays = compute_solar_arrays(&snap, &settings);
        (snap, settings)
    }

    /// Fixed test clock: noon on day `n` keeps every existing scenario
    /// far inside the per-day delta bound.
    fn day(n: i64) -> chrono::NaiveDateTime {
        at(n, 12, 0)
    }

    fn at(n: i64, hour: u32, min: u32) -> chrono::NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(2026, 8, 19)
            .unwrap()
            .and_hms_opt(hour, min, 0)
            .unwrap()
            + chrono::Duration::days(n)
    }

    #[test]
    fn ct_authority_overrides_solar_power_from_meters() {
        // The reporter's scenario (issue #277): inverter PV registers say
        // 1.8 kW while the CT clamp on the solar inverter output says
        // 3.8 kW. With a meter-backed array configured, the CT wins.
        let (mut snap, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3800, 100.0, 500.0)], 1800, 28.1);
        let mut baselines = std::collections::BTreeMap::new();
        let mut recovery = std::collections::BTreeMap::new();
        apply_ct_solar_authority(&mut snap, &settings, &mut baselines, &mut recovery, day(0));
        assert_eq!(snap.solar_power, 3800, "CT replaces inverter PV registers");
        // Baseline seeded on first sight of the meter.
        assert_eq!(baselines.len(), 1);
        assert_eq!(baselines["1"].day, "2026-08-19");
        assert_eq!(baselines["1"].e_export_kwh, 500.0);
    }

    #[test]
    fn ct_authority_accumulates_today_energy_since_midnight() {
        // First poll of the day: baseline seeded, today = 0.
        let mut baselines = std::collections::BTreeMap::new();
        let mut recovery = std::collections::BTreeMap::new();
        let (mut snap, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 500.0)], 0, 0.0);
        apply_ct_solar_authority(&mut snap, &settings, &mut baselines, &mut recovery, day(0));
        assert_eq!(snap.today_solar_kwh, 0.0);
        // First read of the day: today starts at 0 (baseline seeded at the
        // current counters), and the meter card shows 0 rather than hiding
        // the row.
        let meter_arr = snap
            .solar_arrays
            .iter()
            .find(|a| a.source == SolarArraySource::Meter)
            .unwrap();
        assert_eq!(meter_arr.today_kwh, Some(0.0));

        // Later same day: export counter advanced 12.4 kWh → today = 12.4.
        // (Two hours after the seed — a 12.4 kWh step inside a single poll
        // interval would now trip the per-poll jump bound, rightly.)
        let (mut snap2, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 512.4)], 0, 0.0);
        let reseeded = apply_ct_solar_authority(
            &mut snap2,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 14, 0),
        );
        assert!(!reseeded, "same-day accumulation must not reseed");
        assert!((snap2.today_solar_kwh - 12.4).abs() < 0.01);
        // Per-array card gets its own today figure.
        let meter_arr = snap2
            .solar_arrays
            .iter()
            .find(|a| a.source == SolarArraySource::Meter)
            .unwrap();
        assert!((meter_arr.today_kwh.unwrap() - 12.4).abs() < 0.01);
        // Baseline untouched mid-day.
        assert_eq!(baselines["1"].e_export_kwh, 500.0);
    }

    #[test]
    fn ct_authority_handles_u16_energy_counter_rollover() {
        // External meter energy registers are uint16 deci-kWh counters, so
        // 6553.5 -> 0.5 represents a real 0.6 kWh increment, not a reset.
        let mut baselines = std::collections::BTreeMap::new();
        let mut recovery = std::collections::BTreeMap::new();
        let (mut snap, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 6553.5, 10.0)], 0, 0.0);
        apply_ct_solar_authority(
            &mut snap,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 12, 0),
        );

        let (mut snap2, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 0.5, 10.0)], 0, 0.0);
        let reseeded = apply_ct_solar_authority(
            &mut snap2,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 12, 5),
        );

        assert!(!reseeded, "a normal counter rollover must not reseed");
        assert!((snap2.today_solar_kwh - 0.6).abs() < 0.01);
        assert_eq!(baselines["1"].e_import_kwh, 6553.5);

        let (mut snap3, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 0.7, 10.0)], 0, 0.0);
        apply_ct_solar_authority(
            &mut snap3,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 12, 10),
        );
        assert!((snap3.today_solar_kwh - 0.8).abs() < 0.01);
    }

    #[test]
    fn ct_authority_resets_at_midnight() {
        // Day 0 accumulates 12.4 kWh; first poll of day 1 reseeds and
        // today restarts at 0.
        let mut baselines = std::collections::BTreeMap::new();
        let mut recovery = std::collections::BTreeMap::new();
        let (mut snap, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 500.0)], 0, 0.0);
        apply_ct_solar_authority(&mut snap, &settings, &mut baselines, &mut recovery, day(0));
        let (mut snap2, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 512.4)], 0, 0.0);
        apply_ct_solar_authority(
            &mut snap2,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 14, 0),
        );

        let (mut snap3, settings) =
            ct_snapshot(vec![meter_with_energy(1, 1000, 100.0, 513.0)], 0, 0.0);
        let reseeded =
            apply_ct_solar_authority(&mut snap3, &settings, &mut baselines, &mut recovery, day(1));
        assert!(reseeded, "new day must reseed the baseline");
        assert_eq!(snap3.today_solar_kwh, 0.0, "today restarts at midnight");
        assert_eq!(baselines["1"].e_export_kwh, 513.0);
    }

    #[test]
    fn ct_authority_reseeds_on_counter_reset() {
        // Both counters fell far below the stored baseline (meter swap /
        // factory reset): reseed instead of freezing today at the stale
        // value.
        let mut baselines = std::collections::BTreeMap::new();
        let mut recovery = std::collections::BTreeMap::new();
        let (mut snap, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 1000.0, 500.0)], 0, 0.0);
        apply_ct_solar_authority(&mut snap, &settings, &mut baselines, &mut recovery, day(0));
        let (mut snap2, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 1005.0, 512.4)], 0, 0.0);
        apply_ct_solar_authority(
            &mut snap2,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 14, 0),
        );
        assert!((snap2.today_solar_kwh - 12.4).abs() < 0.01);

        // Counter reset: import 1005 → 2, export 512.4 → 1.
        let (mut snap3, settings) = ct_snapshot(vec![meter_with_energy(1, 500, 2.0, 1.0)], 0, 0.0);
        let reseeded = apply_ct_solar_authority(
            &mut snap3,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 16, 0),
        );
        assert!(reseeded);
        assert_eq!(snap3.today_solar_kwh, 0.0);
        assert_eq!(baselines["1"].e_import_kwh, 2.0);
    }

    #[test]
    fn ct_authority_noop_without_meter_arrays() {
        // Pure hybrid (Stuart's own install): no CT arrays configured →
        // the inverter-register path must be untouched.
        let (mut snap, _settings) =
            ct_snapshot(vec![meter_with_energy(1, 3800, 100.0, 500.0)], 1800, 28.1);
        // Re-stamp arrays WITHOUT the meter entry.
        let settings = Settings {
            pv1_rated_kw: 5.0,
            ..Default::default()
        };
        snap.solar_arrays = compute_solar_arrays(&snap, &settings);
        let before_power = snap.solar_power;
        let before_today = snap.today_solar_kwh;
        let mut baselines = std::collections::BTreeMap::new();
        let mut recovery = std::collections::BTreeMap::new();
        let reseeded =
            apply_ct_solar_authority(&mut snap, &settings, &mut baselines, &mut recovery, day(0));
        assert!(!reseeded);
        assert_eq!(snap.solar_power, before_power, "hybrid untouched");
        assert_eq!(snap.today_solar_kwh, before_today, "hybrid today untouched");
        assert!(baselines.is_empty());
    }

    #[test]
    fn ct_authority_mixes_ct_and_dc_generation() {
        // Hybrid with DC strings PLUS a CT-metered array: when a solar CT
        // is configured it is the sole authority for the aggregate — the
        // DC registers on an AC-coupled box mirror the same generation
        // (issue #277's double-count guard). The DC card keeps its own
        // per-array figures for display.
        let settings = Settings {
            pv1_rated_kw: 5.0,
            solar_arrays: vec![SolarArrayConfig {
                meter_address: 1,
                name: "Garage".into(),
                rated_kw: 4.0,
            }],
            ..Default::default()
        };
        let mut snap = InverterSnapshot {
            pv1_power: 2000,
            today_pv1_kwh: 10.0,
            solar_power: 2000,
            today_solar_kwh: 10.0,
            meters: vec![meter_with_energy(1, 3200, 100.0, 500.0)],
            ..Default::default()
        };
        snap.solar_arrays = compute_solar_arrays(&snap, &settings);
        let mut baselines = std::collections::BTreeMap::new();
        let mut recovery = std::collections::BTreeMap::new();
        apply_ct_solar_authority(&mut snap, &settings, &mut baselines, &mut recovery, day(0));
        // Power = CT only (3200), not CT + DC (5200): the registers
        // mirror the same generation.
        assert_eq!(snap.solar_power, 3200);
        // Today = CT only (0 on first read); the DC register figure is
        // not added in.
        assert!((snap.today_solar_kwh - 0.0).abs() < 0.01);
        // DC string's per-array today is preserved for its card.
        let pv1_arr = snap
            .solar_arrays
            .iter()
            .find(|a| a.source == SolarArraySource::Pv1)
            .unwrap();
        assert_eq!(pv1_arr.today_kwh, Some(10.0));
    }

    #[test]
    fn ct_authority_falls_back_to_registers_when_meter_absent() {
        // Two configured solar CT meters, one drops out for a cycle
        // (meter unplugged / probe not yet retried). The absent meter
        // must read as "no data", not 0 W: falling back to a partial CT
        // sum would discard the inverter's valid PV-register solar and
        // show an under-report. While any configured solar meter is
        // missing from this cycle's reads, the register-derived
        // solar_power / today_solar_kwh stay authoritative.
        let settings = Settings {
            solar_arrays: vec![
                SolarArrayConfig {
                    meter_address: 1,
                    name: "Roof".into(),
                    rated_kw: 9.48,
                },
                SolarArrayConfig {
                    meter_address: 2,
                    name: "Garage".into(),
                    rated_kw: 4.0,
                },
            ],
            ..Default::default()
        };
        // Cycle 1: both meters readable → CT authority applies normally.
        let mut snap = InverterSnapshot {
            pv1_power: 2000,
            today_pv1_kwh: 10.0,
            solar_power: 2000, // register sum pre-override
            today_solar_kwh: 10.0,
            meters: vec![
                meter_with_energy(1, 2000, 100.0, 500.0),
                meter_with_energy(2, 1500, 10.0, 50.0),
            ],
            ..Default::default()
        };
        snap.solar_arrays = compute_solar_arrays(&snap, &settings);
        let mut baselines = std::collections::BTreeMap::new();
        let mut recovery = std::collections::BTreeMap::new();
        let reseeded =
            apply_ct_solar_authority(&mut snap, &settings, &mut baselines, &mut recovery, day(0));
        assert!(reseeded, "first sight of both meters seeds baselines");
        assert_eq!(snap.solar_power, 3500, "both CTs readable → CT authority");

        // Cycle 2: meter 2 unread → absent from snapshot.meters. The
        // register path must win, NOT a partial CT sum of 2000.
        let mut snap2 = InverterSnapshot {
            pv1_power: 2100,
            today_pv1_kwh: 10.2,
            solar_power: 2100,
            today_solar_kwh: 10.2,
            meters: vec![meter_with_energy(1, 2000, 100.0, 502.0)],
            ..Default::default()
        };
        snap2.solar_arrays = compute_solar_arrays(&snap2, &settings);
        let reseeded =
            apply_ct_solar_authority(&mut snap2, &settings, &mut baselines, &mut recovery, day(0));
        assert!(!reseeded, "absent meter must not touch baselines");
        assert_eq!(
            snap2.solar_power, 2100,
            "absent CT meter → register-derived solar, not partial CT sum"
        );
        assert!(
            (snap2.today_solar_kwh - 10.2).abs() < 0.01,
            "today energy also stays on the register path"
        );
    }

    #[test]
    fn ct_authority_genuine_zero_still_overrides() {
        // Edge case: meter present and genuinely reading 0 W (night).
        // CT authority still applies — solar shows 0, the inverter's
        // stale register figure is discarded as usual.
        let (mut snap, settings) =
            ct_snapshot(vec![meter_with_energy(1, 5, 100.0, 500.0)], 1800, 28.1);
        // 5 W is below the noise threshold → power_w clamps to 0.
        let mut baselines = std::collections::BTreeMap::new();
        let mut recovery = std::collections::BTreeMap::new();
        apply_ct_solar_authority(&mut snap, &settings, &mut baselines, &mut recovery, day(0));
        assert_eq!(snap.solar_power, 0, "present meter reading ~0 → solar is 0");
    }

    #[test]
    fn ct_authority_transient_jump_self_heals_next_cycle() {
        // Issue #294's one-cycle corrupt read must not damage the day at
        // all: the implausible delta is rejected (never becomes today's
        // solar), the tile holds the last accepted value, and because the
        // baseline is NOT poisoned, the very next healthy counter read
        // recovers the true figure by itself.
        let mut baselines = std::collections::BTreeMap::new();
        let mut recovery = std::collections::BTreeMap::new();
        let (mut snap, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 500.0)], 0, 0.0);
        apply_ct_solar_authority(
            &mut snap,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 0, 30),
        );

        // 10:25: 5 kWh of real morning generation.
        let (mut snap, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 505.0)], 0, 0.0);
        apply_ct_solar_authority(
            &mut snap,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 10, 25),
        );
        assert!((snap.today_solar_kwh - 5.0).abs() < 0.01);

        // 10:30: the reporter's corrupt read — export counter jumped
        // 1133.3 kWh in one step (ceiling at 10:30 is 316 kWh).
        let (mut snap2, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 1633.3)], 0, 0.0);
        let reseeded = apply_ct_solar_authority(
            &mut snap2,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 10, 30),
        );
        assert!(
            !reseeded,
            "a first corrupt cycle must not poison the baseline"
        );
        assert!(
            (snap2.today_solar_kwh - 5.0).abs() < 0.01,
            "corrupt delta must not become today's solar — hold the last accepted value"
        );
        assert_eq!(
            recovery["1"].consecutive_rejections, 1,
            "the rejection is tracked for the staged recovery"
        );

        // 10:35: the counter reads normally again — the true figure
        // recovers by itself, no reseed involved.
        let (mut snap3, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 507.0)], 0, 0.0);
        let reseeded = apply_ct_solar_authority(
            &mut snap3,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 10, 35),
        );
        assert!(!reseeded);
        assert!(
            (snap3.today_solar_kwh - 7.0).abs() < 0.01,
            "a transient glitch self-heals on the next healthy read"
        );
        assert_eq!(recovery["1"].consecutive_rejections, 0);

        // 10:40: a second glitch later starts a fresh streak — the
        // healthy read in between reset the rejection counter.
        let (mut snap4, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 1633.3)], 0, 0.0);
        apply_ct_solar_authority(
            &mut snap4,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 10, 40),
        );
        assert!((snap4.today_solar_kwh - 7.0).abs() < 0.01);
        assert_eq!(recovery["1"].consecutive_rejections, 1);
    }

    #[test]
    fn ct_authority_persistent_jump_carries_forward_after_three_rejections() {
        // A jump that holds for three consecutive polls is a persistent
        // counter shift, not a transient glitch: the baseline reseeds to
        // (current − last accepted) so the day's real energy survives —
        // the tile holds 24.4 kWh through the burst and accumulates from
        // the new resting point afterwards, instead of dropping to 0.
        let mut baselines = std::collections::BTreeMap::new();
        let mut recovery = std::collections::BTreeMap::new();
        let (mut snap, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 500.0)], 0, 0.0);
        apply_ct_solar_authority(
            &mut snap,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 0, 30),
        );
        // 10:25: the reporter's healthy 24.4 kWh.
        let (mut snap, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 524.4)], 0, 0.0);
        apply_ct_solar_authority(
            &mut snap,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 10, 25),
        );
        assert!((snap.today_solar_kwh - 24.4).abs() < 0.01);

        // Three consecutive implausible cycles (delta 1150 vs a ~321
        // kWh ceiling): the first two hold, the third carries forward.
        for (hour, min) in [(10, 30), (10, 35)] {
            let (mut s, settings) =
                ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 1650.0)], 0, 0.0);
            let reseeded = apply_ct_solar_authority(
                &mut s,
                &settings,
                &mut baselines,
                &mut recovery,
                at(0, hour, min),
            );
            assert!(!reseeded, "rejection {min} must not reseed yet");
            assert!(
                (s.today_solar_kwh - 24.4).abs() < 0.01,
                "stage 1 holds the last accepted value"
            );
            assert!((baselines["1"].e_export_kwh - 500.0).abs() < 0.01);
        }

        // Third rejection: stage 2 — carry-forward reseed.
        let (mut s, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 1650.0)], 0, 0.0);
        let reseeded = apply_ct_solar_authority(
            &mut s,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 10, 40),
        );
        assert!(
            reseeded,
            "the third consecutive rejection triggers the reseed"
        );
        assert!(
            (s.today_solar_kwh - 24.4).abs() < 0.01,
            "the carry-forward keeps the day's accepted energy on the reseed cycle"
        );
        assert!(
            (baselines["1"].e_export_kwh - 1625.6).abs() < 0.01,
            "baseline carries the accepted energy forward (1650 − 24.4)"
        );

        // 10:45: the counter advances normally from its new resting
        // point — accumulation resumes on top of the carried value.
        let (mut s, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 1650.8)], 0, 0.0);
        let reseeded = apply_ct_solar_authority(
            &mut s,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 10, 45),
        );
        assert!(!reseeded, "post-reseed accumulation is not another spike");
        assert!((s.today_solar_kwh - 25.2).abs() < 0.01);
    }

    #[test]
    fn ct_authority_sub_ceiling_jump_is_rejected_per_poll() {
        // Issue #294 follow-up: the day-shaped midnight ceiling grows all
        // day, so a stuck counter jump small enough to stay under it (+200
        // kWh at 09:05 vs a ~273 kWh ceiling) passes every check and
        // inflates today's solar until midnight absorbs it at the reseed.
        // Between two accepted reads the counter can only rise by
        // max-plausible-power × elapsed, so the per-poll bound must catch
        // the jump on arrival, hold the accepted figure, and stage-2 reseed
        // with the day carried forward.
        let mut baselines = std::collections::BTreeMap::new();
        let mut recovery = std::collections::BTreeMap::new();
        let (mut snap, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 500.0)], 0, 0.0);
        apply_ct_solar_authority(
            &mut snap,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 0, 30),
        );

        // 09:00: a healthy 9 kWh of morning generation.
        let (mut snap, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 509.0)], 0, 0.0);
        apply_ct_solar_authority(
            &mut snap,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 9, 0),
        );
        assert!((snap.today_solar_kwh - 9.0).abs() < 0.01);

        // 09:05: the export counter steps to 709 — a +200 kWh jump that no
        // poll interval of generation can produce, yet it sits under the
        // day-shaped ceiling (30 kW × 9.08 h + 1 ≈ 273 kWh).
        let (mut snap2, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 709.0)], 0, 0.0);
        let reseeded = apply_ct_solar_authority(
            &mut snap2,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 9, 5),
        );
        assert!(
            !reseeded,
            "a first corrupt cycle must not poison the baseline"
        );
        assert!(
            (snap2.today_solar_kwh - 9.0).abs() < 0.01,
            "a jump no poll interval can generate must be rejected even when the day-shaped ceiling would let it through"
        );
        assert_eq!(recovery["1"].consecutive_rejections, 1);

        // The jump sticks: stage 1 holds through the second cycle.
        let (mut s, settings) = ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 709.0)], 0, 0.0);
        let reseeded = apply_ct_solar_authority(
            &mut s,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 9, 10),
        );
        assert!(!reseeded, "rejection 2 must not reseed yet");
        assert!((s.today_solar_kwh - 9.0).abs() < 0.01);

        // Third rejection: stage 2 — carry-forward reseed.
        let (mut s, settings) = ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 709.0)], 0, 0.0);
        let reseeded = apply_ct_solar_authority(
            &mut s,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 9, 15),
        );
        assert!(
            reseeded,
            "the third consecutive rejection triggers the reseed"
        );
        assert!((s.today_solar_kwh - 9.0).abs() < 0.01);
        assert_eq!(recovery["1"].consecutive_rejections, 0);
        assert!(
            (baselines["1"].e_export_kwh - 700.0).abs() < 0.01,
            "baseline carries the accepted energy forward (709 − 9)"
        );

        // 09:20: accumulation resumes from the new resting point — this
        // also pins the per-poll anchor being re-based at the reseed (a
        // stale pre-jump anchor would re-violate on this +0.5 kWh read).
        let (mut s, settings) = ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 709.5)], 0, 0.0);
        let reseeded = apply_ct_solar_authority(
            &mut s,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 9, 20),
        );
        assert!(!reseeded, "post-reseed accumulation is not another spike");
        assert!((s.today_solar_kwh - 9.5).abs() < 0.01);
    }

    #[test]
    fn ct_authority_rejection_streak_resets_across_midnight() {
        // The rejection counter is day-scoped: yesterday's two rejections
        // must not combine with today's first corrupt read into an early
        // stage-2 reseed at 00:10 (where even 6 kWh in 10 minutes is
        // implausible).
        let mut baselines = std::collections::BTreeMap::new();
        let mut recovery = std::collections::BTreeMap::new();
        let (mut snap, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 500.0)], 0, 0.0);
        apply_ct_solar_authority(
            &mut snap,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 0, 30),
        );
        // Two spikes late on day 0.
        for (hour, min) in [(23, 55), (23, 58)] {
            let (mut s, settings) =
                ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 1633.3)], 0, 0.0);
            apply_ct_solar_authority(
                &mut s,
                &settings,
                &mut baselines,
                &mut recovery,
                at(0, hour, min),
            );
        }
        assert_eq!(recovery["1"].consecutive_rejections, 2);

        // 00:05 on day 1: new day — the seed path resets the tracker.
        let (mut s, settings) = ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 510.0)], 0, 0.0);
        apply_ct_solar_authority(
            &mut s,
            &settings,
            &mut baselines,
            &mut recovery,
            at(1, 0, 5),
        );
        assert_eq!(recovery["1"].consecutive_rejections, 0);

        // 00:10 on day 1: a fresh spike counts from one again — hold,
        // not a stage-2 carry-forward reseed.
        let (mut s, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 1600.0)], 0, 0.0);
        let reseeded = apply_ct_solar_authority(
            &mut s,
            &settings,
            &mut baselines,
            &mut recovery,
            at(1, 0, 10),
        );
        assert!(!reseeded, "a new day must not inherit yesterday's streak");
        assert_eq!(s.today_solar_kwh, 0.0);
        assert_eq!(recovery["1"].consecutive_rejections, 1);
        assert!((baselines["1"].e_export_kwh - 510.0).abs() < 0.01);
    }

    #[test]
    fn ct_authority_accepts_large_but_plausible_delta() {
        // 24.4 kWh by 14:00 (the reporter's healthy PV1 figure) is well
        // inside 30 kW × 14 h + 1 — must accumulate normally, untouched.
        let mut baselines = std::collections::BTreeMap::new();
        let mut recovery = std::collections::BTreeMap::new();
        let (mut snap, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 500.0)], 0, 0.0);
        apply_ct_solar_authority(
            &mut snap,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 0, 30),
        );

        let (mut snap2, settings) =
            ct_snapshot(vec![meter_with_energy(1, 3000, 100.0, 524.4)], 0, 0.0);
        let reseeded = apply_ct_solar_authority(
            &mut snap2,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 14, 0),
        );
        assert!(!reseeded, "plausible generation must not reseed");
        assert!((snap2.today_solar_kwh - 24.4).abs() < 0.01);
    }

    #[test]
    fn ct_authority_spike_isolated_per_meter() {
        // A corrupt counter on one meter must not take down a healthy
        // meter's contribution: only the spiking clamp's baseline reseeds
        // and its contribution drops out for the cycle.
        let settings = Settings {
            solar_arrays: vec![
                SolarArrayConfig {
                    meter_address: 1,
                    name: "Roof".into(),
                    rated_kw: 9.48,
                },
                SolarArrayConfig {
                    meter_address: 2,
                    name: "Garage".into(),
                    rated_kw: 4.0,
                },
            ],
            ..Default::default()
        };
        let mut snap = InverterSnapshot {
            meters: vec![
                meter_with_energy(1, 2000, 100.0, 500.0),
                meter_with_energy(2, 1500, 10.0, 50.0),
            ],
            ..Default::default()
        };
        snap.solar_arrays = compute_solar_arrays(&snap, &settings);
        let mut baselines = std::collections::BTreeMap::new();
        let mut recovery = std::collections::BTreeMap::new();
        apply_ct_solar_authority(
            &mut snap,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 0, 30),
        );

        // 10:30: meter 1 advances 5.0 kWh; meter 2's counter jumps by
        // the reporter's 1128.3.
        let mut snap2 = InverterSnapshot {
            meters: vec![
                meter_with_energy(1, 2000, 100.0, 505.0),
                meter_with_energy(2, 1500, 10.0, 1178.3),
            ],
            ..Default::default()
        };
        snap2.solar_arrays = compute_solar_arrays(&snap2, &settings);
        let reseeded = apply_ct_solar_authority(
            &mut snap2,
            &settings,
            &mut baselines,
            &mut recovery,
            at(0, 10, 30),
        );
        assert!(!reseeded, "a first corrupt cycle must not reseed anything");
        assert!(
            (snap2.today_solar_kwh - 5.0).abs() < 0.01,
            "healthy meter keeps contributing, corrupt one holds its last accepted 0"
        );
        assert_eq!(
            baselines["1"].e_export_kwh, 500.0,
            "healthy baseline untouched"
        );
        assert!(
            (baselines["2"].e_export_kwh - 50.0).abs() < 0.01,
            "corrupt meter's baseline is not poisoned by one bad cycle"
        );
        assert_eq!(recovery["1"].consecutive_rejections, 0);
        assert_eq!(recovery["2"].consecutive_rejections, 1);
    }

    #[test]
    fn poll_settings_default() {
        let s = PollSettings::default();
        assert!(s.host.is_empty());
        assert!(s.serial.is_empty());
        assert_eq!(s.port, 8899);
        assert_eq!(s.interval_secs, 60);
    }

    #[test]
    fn gateway_poll_scope_details_only_on_gateway_countdown_zero() {
        assert_eq!(
            gateway_poll_scope(Some(DeviceType::Gateway), 0),
            GatewayPollScope::Detail
        );
        assert_eq!(
            gateway_poll_scope(Some(DeviceType::Gateway), 1),
            GatewayPollScope::Fast
        );
        assert_eq!(
            gateway_poll_scope(Some(DeviceType::Gen3Hybrid), 0),
            GatewayPollScope::Fast
        );
        assert_eq!(gateway_poll_scope(None, 0), GatewayPollScope::Fast);
    }

    #[test]
    fn gateway_detail_countdown_runs_every_tenth_gateway_poll() {
        let mut countdown = 0;
        let mut scopes = Vec::new();
        for _ in 0..21 {
            scopes.push(gateway_poll_scope(Some(DeviceType::Gateway), countdown));
            countdown = next_gateway_detail_countdown(countdown);
        }

        let detail_indices: Vec<usize> = scopes
            .iter()
            .enumerate()
            .filter_map(|(idx, scope)| (*scope == GatewayPollScope::Detail).then_some(idx))
            .collect();
        assert_eq!(detail_indices, vec![0, 10, 20]);
    }

    /// Persisted Gateway serials start with the "GW" prefix (e.g. `GW2529A127`).
    /// The runtime uses the prefix to prefill the device type on the first
    /// poll so a known-Gateway startup can skip the wide IR 0-59 / IR 180-183
    /// standard blocks (which are unmapped on the Gateway and would just
    /// burn timeout budget). Pinned here so a future tweak to the prefix
    /// can't silently disable the lean-first-poll optimisation.
    #[test]
    fn device_type_from_serial_recognises_gateway_prefix() {
        assert_eq!(
            device_type_from_serial("GW2529A127"),
            Some(DeviceType::Gateway)
        );
        assert_eq!(
            device_type_from_serial("gw2529a127"),
            Some(DeviceType::Gateway),
            "lowercase prefix must still match (users sometimes retype the serial)"
        );
        assert_eq!(device_type_from_serial("GWABC"), Some(DeviceType::Gateway));
        // Anything that isn't a GW prefix is left to the decoder.
        assert_eq!(device_type_from_serial("SN-12345"), None);
        assert_eq!(device_type_from_serial(""), None);
        assert_eq!(
            device_type_from_serial("G"),
            None,
            "single-letter prefix is too short"
        );
        assert_eq!(
            device_type_from_serial("  "),
            None,
            "whitespace-only is not a serial"
        );
        // Leading/trailing whitespace from copy-paste should not break the match.
        assert_eq!(
            device_type_from_serial("  GW2529A127\n"),
            Some(DeviceType::Gateway)
        );
    }

    /// The warmup read after a fresh TCP connect should mirror the standard
    /// block selection `read_all_with_extras` would use on the first poll.
    /// For a known-Gateway serial the warmup reads the lean HR-only set;
    /// for everything else (empty serial, non-GW serial) it falls back to
    /// the full single-phase set.
    #[test]
    fn warmup_blocks_reflect_serial_prefill() {
        use crate::modbus::registers::{
            RegisterBlock, RegisterType, STANDARD_POLL_BLOCKS, STANDARD_POLL_BLOCKS_3PH,
        };

        // Content-based comparison: `RegisterBlock` doesn't derive `PartialEq`
        // and fat-pointer addresses can differ between function-return and
        // const-reference views of the same data.
        fn eq_set(a: &[RegisterBlock], b: &[RegisterBlock]) -> bool {
            a.len() == b.len()
                && a.iter().zip(b.iter()).all(|(x, y)| {
                    x.name == y.name
                        && std::mem::discriminant(&x.register_type)
                            == std::mem::discriminant(&y.register_type)
                })
        }

        // Known Gateway → lean HR-only set (no IR 0-59 / IR 180-183).
        let gw = warmup_blocks_for(Some(&DeviceType::Gateway));
        assert!(eq_set(gw, STANDARD_POLL_BLOCKS_3PH));
        assert!(
            gw.iter().all(|b| b.register_type == RegisterType::Holding),
            "Gateway warmup must not request any input registers"
        );

        // Empty / unknown serial → full single-phase set.
        let unknown = warmup_blocks_for(None);
        assert!(eq_set(unknown, STANDARD_POLL_BLOCKS));
        assert!(unknown
            .iter()
            .any(|b| b.register_type == RegisterType::Input));

        // Sanity: a non-Gateway prefilled type with the same gate condition
        // (e.g. three-phase) also picks the lean set. (Doesn't currently
        // happen via the serial prefix, but pins the contract.)
        let three_phase = warmup_blocks_for(Some(&DeviceType::ThreePhase));
        assert!(eq_set(three_phase, STANDARD_POLL_BLOCKS_3PH));
    }

    /// `run_poll_loop` reconnects after `MAX_CONSECUTIVE_TIMEOUTS` cycles of
    /// `ClientError::Timeout` from `read_all_with_extras` — the dongle is
    /// TCP-alive but not answering any Modbus request within the 3 s
    /// `IO_TIMEOUT`. Without this, a wedged dongle would be hammered until
    /// the OS noticed (typically 5–10 minutes for the TCP RST to arrive),
    /// during which the UI sees stale snapshots and the log fills with
    /// timeout warnings.
    /// The threshold now lives on `ReconnectController` (and is exercised
    /// directly by `sustained_timeouts_force_disconnect_only_at_threshold` in
    /// `reconnect.rs`). This test stays as a timing-budget pin: with the
    /// default 3 s per-read timeout,
    /// 3 retries per block, and the post-poll 2 s sleep, each cycle burns
    /// roughly 10–12 s. `MAX_CONSECUTIVE_TIMEOUTS = 3` therefore yields a
    /// ~36 s ceiling before we give up — long enough to ride out a brief
    /// dongle hiccup, short enough to recover well before the OS notices.
    ///
    /// If anyone bumps the threshold, the dead-session back-off above is
    /// what caps the *next* reconnect attempt, so they don't need to worry
    /// about the poll loop tight-looping on the failed dongle.
    #[test]
    fn sustained_timeout_budget_is_bounded() {
        const IO_TIMEOUT_SECS: u64 = 3;
        const MAX_RETRIES_PER_BLOCK: u64 = 2;
        const MAX_ATTEMPTS_PER_BLOCK: u64 = MAX_RETRIES_PER_BLOCK + 1;
        const POST_POLL_SLEEP_SECS: u64 = 2;
        const MAX_CONSECUTIVE_TIMEOUTS: u64 = 3;
        const MAX_CYCLE_SECS: u64 = MAX_ATTEMPTS_PER_BLOCK * IO_TIMEOUT_SECS + POST_POLL_SLEEP_SECS;

        // Sanity (enforced at compile time, so a bump trips the build
        // immediately rather than only when tests run): the documented cycle
        // budget (~36 s) should always be well under the ~5 min worst-case RST
        // latency we observed before this fix landed, and the threshold needs
        // at least two cycles so a single transient hiccup doesn't reconnect.
        const _: () = {
            const TOTAL_SECS: u64 = MAX_CONSECUTIVE_TIMEOUTS * MAX_CYCLE_SECS;
            assert!(
                TOTAL_SECS < 60,
                "sustained-timeout reconnect budget exceeds 60s",
            );
            assert!(
                MAX_CONSECUTIVE_TIMEOUTS >= 2,
                "MAX_CONSECUTIVE_TIMEOUTS too low — single timeout would force reconnect",
            );
        };
    }

    /// Warmup alignment with GivTCP. `run_poll_loop` runs a single
    /// discard read after TCP connect to flush the dongle's stale state.
    ///
    /// The warmup is NOT a kill-switch: on failure the loop logs a warning
    /// and proceeds to the inner poll loop, which has its own
    /// `MAX_CONSECUTIVE_TIMEOUTS` catch. This matches GivTCP's
    /// `watch_plant()` model, where TCP up = keep going and a single
    /// failed `refresh_plant()` doesn't tear the socket down. The old
    /// kill-switch (warmup fail → immediate reconnect → repeat every 5 s)
    /// produced the 27 s/55 s/26 s reconnect storm observed when the
    /// dongle's Modbus processor is slow but TCP is healthy.
    ///
    /// The retry budget matches the steady-state poll's
    /// `read_blocks_resilient(standard_blocks, 2)` call from
    /// `read_all_with_extras`. The warmup is no stricter than the inner
    /// poll loop — a slow-but-healthy dongle is allowed to recover on
    /// the next regular poll rather than being condemned after one
    /// multi-block read fails.
    ///
    /// Before this fix: WARMUP_MAX_RETRIES was 4 (5 attempts × 3 s timeout plus
    /// 500 ms inter-block delay, so up to ~15 s per block, ~60 s worst case
    /// across STANDARD_POLL_BLOCKS' 4 blocks). A single transient stall after
    /// connect could spend almost a minute burning the warmup before declaring
    /// "Session unusable - reconnecting without polling", and then immediately
    /// do it again on the next TCP connect.
    #[test]
    fn warmup_matches_steady_state_poll_retries() {
        // These values mirror `WARMUP_MAX_RETRIES` (in `run_poll_loop`)
        // and the second arg to `read_blocks_resilient` inside
        // `read_all_with_extras`. The test pins them so a future tweak
        // that re-introduces a stricter warmup trips the build.
        const WARMUP_MAX_RETRIES: u8 = 2;
        const STEADY_STATE_RETRIES: u8 = 2;

        const _: () = {
            assert!(
                WARMUP_MAX_RETRIES <= STEADY_STATE_RETRIES,
                "warmup retry budget must not exceed steady-state poll retries — \
                 GivTCP treats the post-connect read the same as any other refresh, \
                 so a slower warmup would re-introduce the kill-switch the steady-state \
                 loop was designed to avoid",
            );
            assert!(
                WARMUP_MAX_RETRIES >= 1,
                "warmup must retry at least once — a single transient stall right \
                 after TCP connect should not abort the session",
            );
        };
    }

    #[test]
    fn app_state_new_creates_valid_state() {
        crate::test_util::with_isolated_config_dir(|| {
            let state = AppState::new();
            // Can obtain a receiver from the broadcast channel.
            let _rx = state.tx.subscribe();
        });
    }

    /// `reconnect_request` is the signal `POST /api/reconnect` uses to
    /// tell the poll loop to reset its back-off state. It must start at
    /// 0 (so the poll loop's initial snapshot doesn't see a fake request)
    /// and be cheaply incrementable from the API handler without holding
    /// any mutexes.
    #[test]
    fn reconnect_request_starts_at_zero() {
        crate::test_util::with_isolated_config_dir(|| {
            let state = AppState::new();
            assert_eq!(
                state
                    .reconnect_request
                    .load(std::sync::atomic::Ordering::Relaxed),
                0
            );
        });
    }

    /// Each `fetch_add` must be observable on the next load — the poll
    /// loop uses this property to detect "user clicked Reconnect" without
    /// any coordination primitive beyond the atomic itself.
    #[test]
    fn reconnect_request_increment_is_observable() {
        crate::test_util::with_isolated_config_dir(|| {
            let state = AppState::new();
            state
                .reconnect_request
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            state
                .reconnect_request
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(
                state
                    .reconnect_request
                    .load(std::sync::atomic::Ordering::Relaxed),
                2
            );
        });
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn poll_rearm_writeback_preserves_concurrent_api_reset() {
        use crate::inverter::state_machines::TimedExportRearmDetector;

        // Exercise the ABA case: the detector is Idle both before and after
        // the API reset, so a value comparison alone cannot detect the reset.
        let shared = Arc::new(Mutex::new(TimedExportRearmDetector::default()));
        let generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let state_at_decision = shared.lock().await.clone();
        let generation_at_decision = generation.load(std::sync::atomic::Ordering::Acquire);
        let mut stale_updated = state_at_decision.clone();
        stale_updated.note_exit_written();

        let start = Arc::new(tokio::sync::Barrier::new(2));
        let reset_done = Arc::new(Notify::new());
        let poll_task = {
            let shared = shared.clone();
            let generation = generation.clone();
            let start = start.clone();
            let reset_done = reset_done.clone();
            tokio::spawn(async move {
                start.wait().await;
                reset_done.notified().await;
                commit_timed_export_rearm_if_unchanged(
                    &shared,
                    &generation,
                    generation_at_decision,
                    &state_at_decision,
                    stale_updated,
                )
                .await
            })
        };
        let api_task = {
            let shared = shared.clone();
            let generation = generation.clone();
            let start = start.clone();
            let reset_done = reset_done.clone();
            tokio::spawn(async move {
                start.wait().await;
                reset_shared_timed_export_rearm_detector(&shared, &generation).await;
                reset_done.notify_one();
            })
        };

        let (committed, reset) = tokio::join!(poll_task, api_task);
        reset.expect("API reset task");
        assert!(
            !committed.expect("poll write-back task"),
            "the stale poll clone must be rejected after an API reset"
        );
        assert_eq!(
            *shared.lock().await,
            TimedExportRearmDetector::default(),
            "the concurrent reset must remain authoritative"
        );
        assert_eq!(
            generation.load(std::sync::atomic::Ordering::Acquire),
            1,
            "the API reset must advance the detector generation"
        );
    }

    /// Cosy crash-recovery: when the app restarts, in-memory `cosy_active`
    /// is seeded from `cosy_active_persisted` in settings. If the persisted
    /// flag is `true` (we crashed mid-Cosy), the cosy state machine on the
    /// next poll will either re-send ForceCharge (if still inside a slot)
    /// or fire CosyExit (if the slot ended while we were down).
    #[test]
    fn cosy_active_seeds_from_persisted_flag() {
        crate::test_util::with_isolated_config_dir(|| {
            // Persist cosy_active_persisted=true to settings.
            crate::inverter::state_machines::persist_cosy_active(true);
            let state = AppState::new();
            let seeded = *state.cosy_active.blocking_lock();

            assert!(
                seeded,
                "AppState::new should seed cosy_active from cosy_active_persisted"
            );
        });
    }

    // -------------------------------------------------------------------
    // decide_force_auto_revert
    // -------------------------------------------------------------------

    fn gen2_snapshot(serial: &str) -> InverterSnapshot {
        InverterSnapshot {
            device_type: DeviceType::Gen2Hybrid,
            inverter_serial: serial.to_string(),
            firmware_version: "400".to_string(),
            ..Default::default()
        }
    }

    fn baseline(slot_end_ms: Option<i64>, serial: &str) -> Option<ForceBaselineIdentity<'_>> {
        Some(ForceBaselineIdentity {
            slot_end_ms,
            device_type: DeviceType::Gen2Hybrid,
            inverter_serial: serial,
        })
    }

    const REVERT_NOW_MS: i64 = 1_000_000;

    /// Run the decision against a fresh arbiter, returning both results.
    fn decide(
        baseline: Option<ForceBaselineIdentity<'_>>,
        restoration_pending: bool,
        snapshot: &InverterSnapshot,
    ) -> (ForceAutoRevertDecision, DischargeControlArbiter) {
        let mut arbiter = DischargeControlArbiter::default();
        let decision = decide_force_auto_revert(
            baseline,
            REVERT_NOW_MS,
            restoration_pending,
            &mut arbiter,
            snapshot,
        );
        (decision, arbiter)
    }

    #[test]
    fn force_revert_is_not_due_without_a_baseline() {
        let (decision, arbiter) = decide(None, false, &gen2_snapshot("SN1"));
        assert_eq!(decision, ForceAutoRevertDecision::NotDue);
        assert_eq!(arbiter.selected_owner(), None, "must not claim the domain");
    }

    #[test]
    fn force_revert_is_not_due_for_an_unbounded_action() {
        let (decision, arbiter) = decide(baseline(None, "SN1"), false, &gen2_snapshot("SN1"));
        assert_eq!(decision, ForceAutoRevertDecision::NotDue);
        assert_eq!(arbiter.selected_owner(), None);
    }

    #[test]
    fn force_revert_waits_while_the_slot_is_open() {
        let (decision, arbiter) = decide(
            baseline(Some(REVERT_NOW_MS + 1), "SN1"),
            false,
            &gen2_snapshot("SN1"),
        );
        assert_eq!(decision, ForceAutoRevertDecision::NotDue);
        assert_eq!(
            arbiter.selected_owner(),
            None,
            "an open slot must not claim the domain"
        );
    }

    #[test]
    fn force_revert_is_due_exactly_at_the_slot_end() {
        let (decision, _) = decide(
            baseline(Some(REVERT_NOW_MS), "SN1"),
            false,
            &gen2_snapshot("SN1"),
        );
        assert_eq!(decision, ForceAutoRevertDecision::Restore);
    }

    #[test]
    fn force_revert_is_not_repeated_while_a_restoration_is_pending() {
        // Re-initiating every cycle would advance the freshness barrier past
        // every snapshot, so confirmation could never succeed.
        let (decision, arbiter) = decide(baseline(Some(0), "SN1"), true, &gen2_snapshot("SN1"));
        assert_eq!(decision, ForceAutoRevertDecision::NotDue);
        assert_eq!(arbiter.selected_owner(), None);
    }

    #[test]
    fn force_revert_restores_when_the_baseline_matches_and_claims_the_domain() {
        let (decision, arbiter) = decide(baseline(Some(0), "SN1"), false, &gen2_snapshot("SN1"));
        assert_eq!(decision, ForceAutoRevertDecision::Restore);
        assert_eq!(
            arbiter.selected_owner(),
            Some(DischargeControlOwner::ManualForce)
        );
    }

    #[test]
    fn force_revert_defers_to_a_safety_owner() {
        let mut arbiter = DischargeControlArbiter::default();
        assert!(arbiter.request(DischargeControlOwner::Safety));
        let decision = decide_force_auto_revert(
            baseline(Some(0), "SN1"),
            REVERT_NOW_MS,
            false,
            &mut arbiter,
            &gen2_snapshot("SN1"),
        );
        assert_eq!(decision, ForceAutoRevertDecision::DeferredByOwner);
        assert_eq!(
            arbiter.selected_owner(),
            Some(DischargeControlOwner::Safety)
        );
    }

    #[test]
    fn force_revert_outranks_lower_priority_owners() {
        for lower in [
            DischargeControlOwner::Agile,
            DischargeControlOwner::TimedCharge,
            DischargeControlOwner::TimedExport,
            DischargeControlOwner::ManualMode,
            DischargeControlOwner::ExplicitPause,
        ] {
            let mut arbiter = DischargeControlArbiter::default();
            arbiter.request(lower);
            let decision = decide_force_auto_revert(
                baseline(Some(0), "SN1"),
                REVERT_NOW_MS,
                false,
                &mut arbiter,
                &gen2_snapshot("SN1"),
            );
            assert_eq!(decision, ForceAutoRevertDecision::Restore, "{lower:?}");
            assert_eq!(
                arbiter.selected_owner(),
                Some(DischargeControlOwner::ManualForce)
            );
        }
    }

    #[test]
    fn force_revert_releases_a_baseline_from_a_different_inverter() {
        let (decision, _) = decide(baseline(Some(0), "SN-OLD"), false, &gen2_snapshot("SN-NEW"));
        assert_eq!(decision, ForceAutoRevertDecision::ReleaseForeignBaseline);
    }

    #[test]
    fn force_revert_releases_a_baseline_from_a_different_register_family() {
        // Same serial, but single-phase baseline vs a three-phase unit: the
        // captured writes cannot be applied safely.
        let three_phase = InverterSnapshot {
            device_type: DeviceType::ThreePhase,
            inverter_serial: "SN1".to_string(),
            ..Default::default()
        };
        let (decision, _) = decide(baseline(Some(0), "SN1"), false, &three_phase);
        assert_eq!(decision, ForceAutoRevertDecision::ReleaseForeignBaseline);
    }

    #[test]
    fn force_revert_accepts_a_same_serial_model_refinement() {
        // An OTA update can refine the device class (Gen2 -> Gen3) without
        // changing the register family; that must not strand the baseline.
        let refined = InverterSnapshot {
            device_type: DeviceType::Gen3Hybrid,
            inverter_serial: "SN1".to_string(),
            ..Default::default()
        };
        let (decision, _) = decide(baseline(Some(0), "SN1"), false, &refined);
        assert_eq!(decision, ForceAutoRevertDecision::Restore);
    }

    #[test]
    fn force_revert_withholds_when_identity_cannot_be_verified() {
        // Unreadable serial on either side: cannot tell, so keep ownership.
        let (decision, _) = decide(baseline(Some(0), ""), false, &gen2_snapshot("SN1"));
        assert_eq!(decision, ForceAutoRevertDecision::WithholdUnidentifiable);
        let (decision, _) = decide(baseline(Some(0), "SN1"), false, &gen2_snapshot(""));
        assert_eq!(decision, ForceAutoRevertDecision::WithholdUnidentifiable);
    }

    #[test]
    fn force_revert_asks_the_arbiter_before_judging_identity() {
        // A foreign baseline must not be released while a higher-priority owner
        // holds the domain: the arbiter outcome comes first.
        let mut arbiter = DischargeControlArbiter::default();
        arbiter.request(DischargeControlOwner::Safety);
        let decision = decide_force_auto_revert(
            baseline(Some(0), "SN-OLD"),
            REVERT_NOW_MS,
            false,
            &mut arbiter,
            &gen2_snapshot("SN-NEW"),
        );
        assert_eq!(decision, ForceAutoRevertDecision::DeferredByOwner);
    }

    // -------------------------------------------------------------------
    // run_force_charge_auto_revert / run_force_discharge_auto_revert
    // -------------------------------------------------------------------

    type RecordedWrites = Arc<std::sync::Mutex<Vec<(u16, u16)>>>;

    /// A dongle that acknowledges every register write and records it.
    async fn spawn_write_recorder() -> (ModbusClient, RecordedWrites, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let recorded: RecordedWrites = Arc::default();
        let log = recorded.clone();
        let handle = tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            loop {
                let mut header = [0u8; 6];
                if stream.read_exact(&mut header).await.is_err() {
                    return;
                }
                let length = u16::from_be_bytes([header[4], header[5]]) as usize;
                let mut body = vec![0u8; length];
                if stream.read_exact(&mut body).await.is_err() {
                    return;
                }
                let mut frame = header.to_vec();
                frame.extend_from_slice(&body);
                let Ok(decoded) = crate::modbus::framer::decode_frame(&frame) else {
                    return;
                };
                if decoded.function != 6 || decoded.payload.len() < 4 {
                    return;
                }
                let register = u16::from_be_bytes([decoded.payload[0], decoded.payload[1]]);
                let value = u16::from_be_bytes([decoded.payload[2], decoded.payload[3]]);
                log.lock().unwrap().push((register, value));
                let mut payload = b"TEST123456".to_vec();
                payload.extend_from_slice(&register.to_be_bytes());
                payload.extend_from_slice(&value.to_be_bytes());
                let reply =
                    crate::modbus::framer::encode_frame("TEST123456", decoded.slave, 6, &payload);
                if stream.write_all(&reply).await.is_err() {
                    return;
                }
            }
        });
        let mut client = ModbusClient::new("127.0.0.1", port, "TEST123456");
        client.set_timeout(Duration::from_millis(500));
        client.connect().await.unwrap();
        (client, recorded, handle)
    }

    fn charge_baseline(serial: &str, slot_end_ms: Option<i64>) -> ForceChargeRevert {
        ForceChargeRevert {
            started_at_ms: 0,
            external_owner: None,
            force_charge_slot_end_ms: slot_end_ms,
            enable_charge: false,
            enable_charge_target: false,
            device_type: DeviceType::Gen2Hybrid,
            inverter_serial: serial.into(),
            firmware_version: "400".into(),
            enable_discharge: false,
            target_soc: 100,
            charge_slot_1_target_soc: None,
            battery_power_mode: 1,
            charge_rate: None,
            charge_slot_1_start: None,
            charge_slot_1_end: None,
            three_phase_force_charge_enable: None,
            three_phase_ac_charge_enable: None,
            battery_pause_mode: Some(0),
        }
    }

    fn discharge_baseline(serial: &str, slot_end_ms: Option<i64>) -> ForceDischargeRevert {
        ForceDischargeRevert {
            started_at_ms: 0,
            external_owner: None,
            enable_charge: false,
            enable_charge_target: false,
            device_type: DeviceType::Gen2Hybrid,
            inverter_serial: serial.into(),
            firmware_version: "400".into(),
            enable_discharge: false,
            discharge_rate: None,
            discharge_slot_1_start: None,
            discharge_slot_1_end: None,
            discharge_slot_2_start: None,
            discharge_slot_2_end: None,
            three_phase_force_discharge_enable: None,
            three_phase_force_charge_enable: None,
            force_discharge_slot_end_ms: slot_end_ms,
            pause_registers_supported: false,
            battery_pause_mode_raw: None,
            battery_pause_slot_start_raw: None,
            battery_pause_slot_end_raw: None,
            battery_pause_mode: 0,
            battery_pause_slot: Default::default(),
        }
    }

    const GAP: Duration = Duration::from_millis(1);
    /// A slot that closed long ago / one that never closes: the wall clock the
    /// appliers read cannot affect either.
    const LONG_EXPIRED: Option<i64> = Some(0);
    const NEVER_EXPIRES: Option<i64> = Some(i64::MAX);

    #[tokio::test]
    async fn charge_auto_revert_writes_the_baseline_once_the_slot_has_closed() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let revert = charge_baseline("SN1", LONG_EXPIRED);
            let expected =
                crate::server::api::build_force_charge_stop_writes(DeviceType::Gen2Hybrid, &revert);
            assert!(
                !expected.is_empty(),
                "fixture must produce restoration writes"
            );
            *state.force_charge_revert.lock().await = Some(revert);
            let (mut client, recorded, server) = spawn_write_recorder().await;

            let mut arbiter = DischargeControlArbiter::default();
            run_force_charge_auto_revert(
                &state,
                &mut client,
                &gen2_snapshot("SN1"),
                &mut arbiter,
                GAP,
            )
            .await;
            server.abort();

            let sent: Vec<_> = recorded.lock().unwrap().clone();
            let want: Vec<_> = expected.iter().map(|w| (w.address, w.value)).collect();
            assert_eq!(sent, want);
            let request = state.force_charge_restoration.lock().await.clone();
            assert_eq!(request.map(|r| r.inverter_serial), Some("SN1".to_string()));
            assert!(
                state.force_charge_revert.lock().await.is_some(),
                "the baseline is kept until a newer snapshot confirms the writes"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn charge_auto_revert_does_nothing_while_the_slot_is_open() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            *state.force_charge_revert.lock().await = Some(charge_baseline("SN1", NEVER_EXPIRES));
            let (mut client, recorded, server) = spawn_write_recorder().await;

            let mut arbiter = DischargeControlArbiter::default();
            run_force_charge_auto_revert(
                &state,
                &mut client,
                &gen2_snapshot("SN1"),
                &mut arbiter,
                GAP,
            )
            .await;
            server.abort();

            assert!(recorded.lock().unwrap().is_empty());
            assert!(state.force_charge_restoration.lock().await.is_none());
            assert!(state.force_charge_revert.lock().await.is_some());
        })
        .await;
    }

    #[tokio::test]
    async fn charge_auto_revert_does_nothing_without_a_baseline() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let (mut client, recorded, server) = spawn_write_recorder().await;
            let mut arbiter = DischargeControlArbiter::default();
            run_force_charge_auto_revert(
                &state,
                &mut client,
                &gen2_snapshot("SN1"),
                &mut arbiter,
                GAP,
            )
            .await;
            server.abort();
            assert!(recorded.lock().unwrap().is_empty());
            assert!(state.force_charge_restoration.lock().await.is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn charge_auto_revert_is_not_repeated_while_one_awaits_confirmation() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            *state.force_charge_revert.lock().await = Some(charge_baseline("SN1", LONG_EXPIRED));
            let (mut client, recorded, server) = spawn_write_recorder().await;
            let mut arbiter = DischargeControlArbiter::default();
            let snap = gen2_snapshot("SN1");

            run_force_charge_auto_revert(&state, &mut client, &snap, &mut arbiter, GAP).await;
            let first = recorded.lock().unwrap().len();
            assert!(first > 0);
            let first_request = state.force_charge_restoration.lock().await.clone().unwrap();

            // Next cycle: a fresh arbiter, restoration still unconfirmed.
            let mut next_cycle = DischargeControlArbiter::default();
            run_force_charge_auto_revert(&state, &mut client, &snap, &mut next_cycle, GAP).await;
            server.abort();

            assert_eq!(
                recorded.lock().unwrap().len(),
                first,
                "no second batch of writes"
            );
            let after = state.force_charge_restoration.lock().await.clone().unwrap();
            assert_eq!(
                after.requested_at_ms, first_request.requested_at_ms,
                "the freshness barrier must not advance again"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn charge_auto_revert_releases_a_baseline_from_another_inverter() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            *state.force_charge_revert.lock().await = Some(charge_baseline("SN-OLD", LONG_EXPIRED));
            let (mut client, recorded, server) = spawn_write_recorder().await;
            let mut arbiter = DischargeControlArbiter::default();
            run_force_charge_auto_revert(
                &state,
                &mut client,
                &gen2_snapshot("SN-NEW"),
                &mut arbiter,
                GAP,
            )
            .await;
            server.abort();

            assert!(
                recorded.lock().unwrap().is_empty(),
                "never write a foreign baseline"
            );
            assert!(
                state.force_charge_revert.lock().await.is_none(),
                "ownership released"
            );
            assert!(state.force_charge_restoration.lock().await.is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn charge_auto_revert_keeps_an_unverifiable_baseline_for_a_later_cycle() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            *state.force_charge_revert.lock().await = Some(charge_baseline("SN1", LONG_EXPIRED));
            let (mut client, recorded, server) = spawn_write_recorder().await;
            let mut arbiter = DischargeControlArbiter::default();
            // The connected inverter's serial is unreadable this cycle.
            run_force_charge_auto_revert(
                &state,
                &mut client,
                &gen2_snapshot(""),
                &mut arbiter,
                GAP,
            )
            .await;
            server.abort();

            assert!(recorded.lock().unwrap().is_empty());
            assert!(
                state.force_charge_revert.lock().await.is_some(),
                "baseline kept"
            );
            assert!(state.force_charge_restoration.lock().await.is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn charge_auto_revert_defers_to_a_higher_priority_owner() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            *state.force_charge_revert.lock().await = Some(charge_baseline("SN1", LONG_EXPIRED));
            let (mut client, recorded, server) = spawn_write_recorder().await;
            let mut arbiter = DischargeControlArbiter::default();
            arbiter.request(DischargeControlOwner::Safety);
            run_force_charge_auto_revert(
                &state,
                &mut client,
                &gen2_snapshot("SN1"),
                &mut arbiter,
                GAP,
            )
            .await;
            server.abort();

            assert!(recorded.lock().unwrap().is_empty());
            assert!(state.force_charge_restoration.lock().await.is_none());
            assert!(state.force_charge_revert.lock().await.is_some());
        })
        .await;
    }

    #[tokio::test]
    async fn discharge_auto_revert_writes_the_baseline_and_allows_overriding_a_pause() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let revert = discharge_baseline("SN1", LONG_EXPIRED);
            let expected = crate::server::api::build_force_discharge_stop_writes(
                DeviceType::Gen2Hybrid,
                "400",
                &revert,
            );
            assert!(
                !expected.is_empty(),
                "fixture must produce restoration writes"
            );
            *state.force_discharge_revert.lock().await = Some(revert);
            let (mut client, recorded, server) = spawn_write_recorder().await;

            let mut arbiter = DischargeControlArbiter::default();
            let may_override = run_force_discharge_auto_revert(
                &state,
                &mut client,
                &mut gen2_snapshot("SN1"),
                &mut arbiter,
                GAP,
            )
            .await;
            server.abort();

            let want: Vec<_> = expected.iter().map(|w| (w.address, w.value)).collect();
            assert_eq!(recorded.lock().unwrap().clone(), want);
            assert_eq!(may_override, Some(true));
            assert!(state.force_discharge_restoration.lock().await.is_some());
            assert!(state.force_discharge_revert.lock().await.is_some());
        })
        .await;
    }

    #[tokio::test]
    async fn a_discharge_auto_revert_that_restores_hr318_marks_this_polls_read_stale() {
        // Fourth code review #3: the revert writes HR 318-320 back, and the
        // dispatch hold later in the same poll could capture the values from
        // before that write.
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let mut revert = discharge_baseline("SN1", LONG_EXPIRED);
            revert.device_type = DeviceType::AllInOne6kW;
            revert.firmware_version = "620".into();
            revert.pause_registers_supported = true;
            revert.battery_pause_mode_raw = Some(1);
            revert.battery_pause_slot_start_raw = Some(0);
            revert.battery_pause_slot_end_raw = Some(2359);
            *state.force_discharge_revert.lock().await = Some(revert);
            let (mut client, recorded, server) = spawn_write_recorder().await;

            let mut snapshot = InverterSnapshot {
                timestamp: 1_800_000_000,
                device_type: DeviceType::AllInOne6kW,
                inverter_serial: "SN1".into(),
                firmware_version: "620".into(),
                battery_pause_mode_raw: Some(0),
                battery_pause_slot_start_raw: Some(0),
                battery_pause_slot_end_raw: Some(0),
                battery_pause_registers_observed_at: Some(1_800_000_000),
                ..Default::default()
            };
            let mut arbiter = DischargeControlArbiter::default();
            run_force_discharge_auto_revert(&state, &mut client, &mut snapshot, &mut arbiter, GAP)
                .await;
            server.abort();

            assert!(
                recorded
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(address, _)| *address == 318),
                "the fixture restores HR 318"
            );
            assert_eq!(snapshot.battery_pause_registers_observed_at, None);
        })
        .await;
    }

    #[test]
    fn a_capture_that_cannot_be_saved_reports_the_hold_failing_if_it_lasts() {
        // Sixth code review #1: every poll rolled the hold back, retry and
        // all, so with settings.json unwritable it never paused or said so.
        use crate::inverter::native_pause::{apply, NativePauseRequest, OWNER_DISCHARGE};
        use crate::inverter::state_machines::{DispatchHoldRetry, DispatchHoldState};
        let snap = |t: i64| InverterSnapshot {
            timestamp: t,
            battery_mode: BatteryMode::Eco,
            device_type: DeviceType::AllInOne6kW,
            inverter_serial: "AIO-1".into(),
            battery_pause_mode_raw: Some(0),
            battery_pause_slot_start_raw: Some(0),
            battery_pause_slot_end_raw: Some(0),
            battery_pause_registers_observed_at: Some(t),
            ..Default::default()
        };
        let mut state = DispatchHoldState::Idle;
        let mut retry = DispatchHoldRetry::default();
        let mut native = None;
        for t in [0, 30, 150, 299, 300] {
            let at = 1_800_000_000 + t;
            let before = (state.clone(), retry.clone(), native.clone());
            let outcome = apply(
                &snap(at),
                &mut native,
                &mut retry,
                NativePauseRequest {
                    owners: OWNER_DISCHARGE,
                    start_allowed: true,
                    ..Default::default()
                },
                at,
            );
            assert!(!outcome.writes.is_empty(), "the hold would pause at {t}");
            state = DispatchHoldState::Holding;
            let mut labelled = vec![(DISPATCH_HOLD_LABEL, outcome.writes)];
            dispatch_capture_not_saved(
                &mut state,
                &mut retry,
                &mut native,
                before,
                &mut labelled,
                at,
            );
            assert!(labelled.is_empty(), "nothing goes out unsaved");
            assert_eq!(native, None);
            assert_eq!(state, DispatchHoldState::Idle);
            assert_eq!(retry.cannot_start(), t >= 300, "{t} s");
        }
        assert!(retry.take_notification());
    }

    #[test]
    fn a_failed_record_save_keeps_the_reserve_path_load_limiter_writes() {
        // The load state that sent a reserve-path write isn't rolled back, so
        // dropping its write with the native batch could lose a restore.
        use crate::inverter::state_machines::{
            DispatchHoldRetry, DispatchHoldState, NATIVE_CHARGE_CAP_LABEL,
            NATIVE_LOAD_LIMITER_LABEL,
        };
        let restore = vec![RegisterWrite {
            address: crate::modbus::registers::HR_BATTERY_SOC_RESERVE,
            value: 20,
        }];
        let native = vec![RegisterWrite {
            address: crate::modbus::registers::HR_BATTERY_PAUSE_MODE,
            value: 2,
        }];
        let cap = vec![
            RegisterWrite {
                address: crate::modbus::registers::HR_BATTERY_PAUSE_SLOT_1_END,
                value: 2359,
            },
            RegisterWrite {
                address: crate::modbus::registers::HR_BATTERY_PAUSE_MODE,
                value: 1,
            },
        ];
        let mut labelled = vec![
            ("Load limiter", restore.clone()),
            (NATIVE_LOAD_LIMITER_LABEL, native),
            (DISPATCH_HOLD_LABEL, restore.clone()),
            // Review, 10 Dec, #1: the cap's pause went out with no record.
            (NATIVE_CHARGE_CAP_LABEL, cap),
        ];
        let mut state = DispatchHoldState::Idle;
        let mut retry = DispatchHoldRetry::default();
        let mut hold = None;
        dispatch_capture_not_saved(
            &mut state,
            &mut retry,
            &mut hold,
            (DispatchHoldState::Idle, DispatchHoldRetry::default(), None),
            &mut labelled,
            1_800_000_000,
        );
        assert_eq!(labelled, vec![("Load limiter", restore)]);
    }

    #[test]
    fn the_arbiter_preview_logs_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tracing_subscriber::layer::SubscriberExt;

        struct CountEvents(Arc<AtomicUsize>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CountEvents {
            fn on_event(
                &self,
                _event: &tracing::Event<'_>,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let events = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry().with(CountEvents(events.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!("the real evaluation");
            let value = quietly(|| {
                tracing::warn!("the preview");
                7
            });
            assert_eq!(value, 7);
            tracing::info!("logging is back afterwards");
        });
        assert_eq!(events.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn only_a_write_to_hr318_to_320_marks_the_pause_read_stale() {
        let fresh = || InverterSnapshot {
            timestamp: 5,
            battery_pause_registers_observed_at: Some(5),
            ..Default::default()
        };
        let write = |address| RegisterWrite { address, value: 0 };
        for address in [318, 319, 320] {
            let mut snap = fresh();
            pause_registers_written_by(&mut snap, &[write(110), write(address)]);
            assert_eq!(snap.battery_pause_registers_observed_at, None, "{address}");
        }
        for address in [110, 317, 321] {
            let mut snap = fresh();
            pause_registers_written_by(&mut snap, &[write(address)]);
            assert_eq!(
                snap.battery_pause_registers_observed_at,
                Some(5),
                "{address}"
            );
        }
    }

    #[tokio::test]
    async fn discharge_auto_revert_leaves_the_pause_flag_alone_when_not_due() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let (mut client, recorded, server) = spawn_write_recorder().await;
            let mut snap = gen2_snapshot("SN1");

            // No baseline.
            let mut arbiter = DischargeControlArbiter::default();
            assert_eq!(
                run_force_discharge_auto_revert(&state, &mut client, &mut snap, &mut arbiter, GAP)
                    .await,
                None
            );
            // Slot still open.
            *state.force_discharge_revert.lock().await =
                Some(discharge_baseline("SN1", NEVER_EXPIRES));
            let mut arbiter = DischargeControlArbiter::default();
            assert_eq!(
                run_force_discharge_auto_revert(&state, &mut client, &mut snap, &mut arbiter, GAP)
                    .await,
                None
            );
            // Deferred to a higher-priority owner.
            *state.force_discharge_revert.lock().await =
                Some(discharge_baseline("SN1", LONG_EXPIRED));
            let mut arbiter = DischargeControlArbiter::default();
            arbiter.request(DischargeControlOwner::Safety);
            assert_eq!(
                run_force_discharge_auto_revert(&state, &mut client, &mut snap, &mut arbiter, GAP)
                    .await,
                None
            );
            server.abort();
            assert!(recorded.lock().unwrap().is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn discharge_auto_revert_is_not_repeated_while_one_awaits_confirmation() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            *state.force_discharge_revert.lock().await =
                Some(discharge_baseline("SN1", LONG_EXPIRED));
            let (mut client, recorded, server) = spawn_write_recorder().await;
            let mut snap = gen2_snapshot("SN1");

            let mut arbiter = DischargeControlArbiter::default();
            run_force_discharge_auto_revert(&state, &mut client, &mut snap, &mut arbiter, GAP)
                .await;
            let first = recorded.lock().unwrap().len();
            assert!(first > 0);

            let mut next_cycle = DischargeControlArbiter::default();
            let again = run_force_discharge_auto_revert(
                &state,
                &mut client,
                &mut snap,
                &mut next_cycle,
                GAP,
            )
            .await;
            server.abort();
            assert_eq!(again, None);
            assert_eq!(recorded.lock().unwrap().len(), first);
        })
        .await;
    }

    #[tokio::test]
    async fn discharge_auto_revert_releases_a_foreign_baseline_and_clears_the_override() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            *state.force_discharge_revert.lock().await =
                Some(discharge_baseline("SN-OLD", LONG_EXPIRED));
            let (mut client, recorded, server) = spawn_write_recorder().await;
            let mut arbiter = DischargeControlArbiter::default();
            let may_override = run_force_discharge_auto_revert(
                &state,
                &mut client,
                &mut gen2_snapshot("SN-NEW"),
                &mut arbiter,
                GAP,
            )
            .await;
            server.abort();

            assert!(recorded.lock().unwrap().is_empty());
            assert_eq!(may_override, Some(false));
            assert!(state.force_discharge_revert.lock().await.is_none());
            assert!(state.force_discharge_restoration.lock().await.is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn discharge_auto_revert_withholds_an_unverifiable_baseline() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            *state.force_discharge_revert.lock().await =
                Some(discharge_baseline("SN1", LONG_EXPIRED));
            let (mut client, recorded, server) = spawn_write_recorder().await;
            let mut arbiter = DischargeControlArbiter::default();
            let may_override = run_force_discharge_auto_revert(
                &state,
                &mut client,
                &mut gen2_snapshot(""),
                &mut arbiter,
                GAP,
            )
            .await;
            server.abort();

            assert!(recorded.lock().unwrap().is_empty());
            assert_eq!(may_override, Some(false));
            assert!(
                state.force_discharge_revert.lock().await.is_some(),
                "baseline kept"
            );
        })
        .await;
    }

    // -------------------------------------------------------------------
    // plan_model_detection / ModelIdentity
    // -------------------------------------------------------------------

    fn snapshot_decoded_as(dtc: u16, arm_fw: u16) -> InverterSnapshot {
        let trace = DeviceType::detection_trace(dtc, arm_fw);
        InverterSnapshot {
            device_type: trace.refined,
            device_type_display: trace.refined.display_name().to_string(),
            device_type_code: format!("{dtc:04X}"),
            firmware_version: arm_fw.to_string(),
            inverter_serial: "SA1234G567".to_string(),
            ..Default::default()
        }
    }

    fn unconnected_client() -> ModbusClient {
        ModbusClient::new("127.0.0.1", 8899, "TEST123456")
    }

    #[test]
    fn plan_for_a_plain_hybrid_on_the_default_slave_changes_nothing() {
        let plan = plan_model_detection(DeviceType::Gen2Hybrid, 0x11);
        assert!(!plan.slave_changed);
        assert!(!plan.should_repoll);
        assert!(!plan.longer_inter_request_delay);
        assert_eq!(plan.preferred_slave, 0x11);
    }

    #[test]
    fn plan_for_an_ac_coupled_model_switches_slave_and_repolls() {
        let plan = plan_model_detection(DeviceType::ACCoupled, 0x11);
        assert!(plan.slave_changed);
        assert_eq!(
            plan.preferred_slave,
            DeviceType::ACCoupled.preferred_read_slave_address()
        );
        assert_ne!(plan.preferred_slave, 0x11);
        assert!(plan.should_repoll);
    }

    #[test]
    fn plan_is_quiet_once_already_on_the_preferred_slave() {
        let preferred = DeviceType::ACCoupled.preferred_read_slave_address();
        let plan = plan_model_detection(DeviceType::ACCoupled, preferred);
        assert!(!plan.slave_changed);
        // Still repolls: AC coupled has an extra config block to read.
        assert!(plan.should_repoll);
    }

    #[test]
    fn plan_for_three_phase_slows_the_request_cadence() {
        for dt in [DeviceType::ThreePhase, DeviceType::ACThreePhase] {
            assert!(
                plan_model_detection(dt, 0x11).longer_inter_request_delay,
                "{dt:?}"
            );
        }
        assert!(!plan_model_detection(DeviceType::Gen3Hybrid, 0x11).longer_inter_request_delay);
    }

    #[test]
    fn plan_reports_model_specific_blocks_for_gateway_but_not_plain_gen1() {
        assert!(plan_model_detection(DeviceType::Gateway, 0x11).has_model_specific_blocks);
        assert!(!plan_model_detection(DeviceType::Gen1Hybrid, 0x11).has_model_specific_blocks);
    }

    #[test]
    fn a_new_identity_has_confirmed_nothing() {
        let identity = ModelIdentity::default();
        assert!(identity.confirmed().is_none());
        assert!(identity.reported_unidentified.is_empty());
    }

    #[test]
    fn the_settled_model_decides_whether_hr_114_is_kept() {
        // #540: a Gen 1 frame whose HR 0 misreads as three-phase still keeps
        // its cutoff, and a confirmed three-phase drops HR 114.
        let mut snap = snapshot_decoded_as(0x4001, 451);
        snap.battery_cutoff = Some(15);
        lock_snapshot_device_identity(&mut snap, DeviceType::Gen1Hybrid, "2001");
        assert_eq!(snap.battery_cutoff, Some(15));

        let mut snap = snapshot_decoded_as(0x4001, 0);
        snap.battery_cutoff = Some(15);
        lock_snapshot_device_identity(&mut snap, DeviceType::ThreePhase, "4001");
        assert_eq!(snap.battery_cutoff, None);
    }

    #[test]
    fn ignoring_minimum_soc_follows_the_confirmed_firmware() {
        // #540: decided once, from the frame the model was confirmed from, so
        // one corrupt HR 21 neither hides the control on a 4xx nor shows it on
        // other firmware.
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        let mut snap = snapshot_decoded_as(0x2001, 451);
        identity.identify(&mut snap, &mut client);
        assert!(snap.ignores_minimum_soc);
        for corrupt in [0, 18, 252] {
            let mut later = snapshot_decoded_as(0x2001, corrupt);
            identity.identify(&mut later, &mut client);
            assert!(later.ignores_minimum_soc, "ARM read as {corrupt}");
        }

        let mut identity = ModelIdentity::default();
        let mut snap = snapshot_decoded_as(0x2001, 252);
        identity.identify(&mut snap, &mut client);
        assert!(!snap.ignores_minimum_soc);
        let mut later = snapshot_decoded_as(0x2001, 451);
        identity.identify(&mut later, &mut client);
        assert!(
            !later.ignores_minimum_soc,
            "a stray 4xx read never offers it"
        );
    }

    #[test]
    fn nothing_offers_the_battery_cutoff_before_the_model_is_known() {
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        let mut snap = snapshot_decoded_as(0x0000, 451);
        identity.identify(&mut snap, &mut client);
        assert!(!snap.ignores_minimum_soc);
        assert!(!snap.supports_battery_cutoff);
    }

    #[test]
    fn every_single_phase_battery_model_offers_the_battery_cutoff() {
        // #542: the cutoff is the power-cut floor on every inverter, not only
        // the Gen 1 4xx that ignores Minimum SOC. Only that one treats it as
        // the everyday floor.
        let mut client = unconnected_client();
        for (dtc, arm_fw) in [(0x2001, 451), (0x2001, 252), (0x2001, 302), (0x3001, 0)] {
            let mut identity = ModelIdentity::default();
            let mut snap = snapshot_decoded_as(dtc, arm_fw);
            assert!(
                snap.device_type.reads_battery_cutoff(),
                "{dtc:#06X} {arm_fw}"
            );
            identity.identify(&mut snap, &mut client);
            assert!(snap.supports_battery_cutoff, "{:?}", snap.device_type);
            assert_eq!(
                snap.ignores_minimum_soc,
                arm_fw == 451,
                "{:?}",
                snap.device_type
            );
            // Later polls keep it, whatever this frame's HR 0 and HR 21 say.
            let mut later = snapshot_decoded_as(0x0000, 0);
            identity.identify(&mut later, &mut client);
            assert!(
                later.supports_battery_cutoff,
                "{:?} later",
                snap.device_type
            );
        }
        // Three-phase keeps its cutoff elsewhere and the Gateway has none of
        // its own (#428), so neither is offered (#542).
        for dtc in [0x4001, 0x7001] {
            let mut identity = ModelIdentity::default();
            let mut snap = snapshot_decoded_as(dtc, 0);
            identity.identify(&mut snap, &mut client);
            assert!(!snap.supports_battery_cutoff, "{:?}", snap.device_type);
        }
    }

    #[test]
    fn identify_confirms_a_plain_hybrid_without_a_repoll() {
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        let mut snap = snapshot_decoded_as(0x2001, 852); // Gen2
        assert_eq!(
            identity.identify(&mut snap, &mut client),
            IdentifyOutcome::Continue
        );
        assert_eq!(identity.confirmed(), Some((DeviceType::Gen2Hybrid, "2001")));
        assert_eq!(client.slave_address(), 0x11, "slave must not change");
    }

    #[tokio::test]
    async fn identify_limits_a_gateway_client_to_the_writes_it_passes_on() {
        // Issue #428: once a Gateway is confirmed, battery writes are refused
        // before anything is sent; the clock still goes through.
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        let mut snap = snapshot_decoded_as(0x7001, 13);
        identity.identify(&mut snap, &mut client);
        assert_eq!(identity.confirmed(), Some((DeviceType::Gateway, "7001")));
        assert!(matches!(
            client.write_register(96, 1).await,
            Err(crate::modbus::client::ClientError::WriteRefused(96))
        ));
        assert!(matches!(
            client.write_register(35, 26).await,
            Err(crate::modbus::client::ClientError::NotConnected)
        ));
    }

    #[tokio::test]
    async fn identify_leaves_an_aio_client_unrestricted() {
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        let mut snap = snapshot_decoded_as(0x8001, 620);
        identity.identify(&mut snap, &mut client);
        assert_eq!(
            identity.confirmed(),
            Some((DeviceType::AllInOne6kW, "8001"))
        );
        assert!(matches!(
            client.write_register(96, 1).await,
            Err(crate::modbus::client::ClientError::NotConnected)
        ));
    }

    #[test]
    fn identify_switches_the_client_slave_and_asks_for_a_repoll() {
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        assert_eq!(client.slave_address(), 0x11);
        let mut snap = snapshot_decoded_as(0x3001, 0); // AC coupled
        assert_eq!(
            identity.identify(&mut snap, &mut client),
            IdentifyOutcome::RepollNow
        );
        assert_eq!(
            client.slave_address(),
            DeviceType::ACCoupled.preferred_read_slave_address()
        );
        assert_eq!(identity.confirmed(), Some((DeviceType::ACCoupled, "3001")));
    }

    #[test]
    fn identify_asks_for_a_repoll_for_models_with_extra_blocks_on_the_default_slave() {
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        let mut snap = snapshot_decoded_as(0x2001, 352); // Gen3: HR 240-299
        assert_eq!(
            identity.identify(&mut snap, &mut client),
            IdentifyOutcome::RepollNow
        );
        assert_eq!(client.slave_address(), 0x11);
    }

    #[test]
    fn identify_only_repolls_on_the_cycle_that_confirmed_the_model() {
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        let mut snap = snapshot_decoded_as(0x3001, 0);
        identity.identify(&mut snap, &mut client);
        assert_eq!(
            identity.identify(&mut snap, &mut client),
            IdentifyOutcome::Continue,
            "a stable model must not repoll every cycle"
        );
    }

    #[test]
    fn identify_leaves_an_unrecognised_code_unconfirmed() {
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        let mut snap = snapshot_decoded_as(0x5101, 352); // Commercial EMS
        assert_eq!(
            identity.identify(&mut snap, &mut client),
            IdentifyOutcome::Continue
        );
        assert!(identity.confirmed().is_none());
        assert!(identity.reported_unidentified.contains(&0x5101));
        assert_eq!(
            client.slave_address(),
            0x11,
            "an unknown model must not move the slave"
        );
    }

    #[test]
    fn identify_keeps_trying_after_an_empty_read_and_then_confirms() {
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        let mut empty = InverterSnapshot::default(); // HR(0) read 0x0000
        identity.identify(&mut empty, &mut client);
        assert!(identity.confirmed().is_none());

        let mut good = snapshot_decoded_as(0x2001, 852);
        identity.identify(&mut good, &mut client);
        assert_eq!(identity.confirmed(), Some((DeviceType::Gen2Hybrid, "2001")));
    }

    #[test]
    fn identify_locks_the_snapshot_to_the_confirmed_type() {
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        identity.identify(&mut snapshot_decoded_as(0x2001, 352), &mut client); // Gen3

        // Corrupt ARM firmware now decodes the same code as Gen1.
        let mut drifted = snapshot_decoded_as(0x2001, 7);
        assert_eq!(drifted.device_type, DeviceType::Gen1Hybrid);
        assert_eq!(
            identity.identify(&mut drifted, &mut client),
            IdentifyOutcome::Continue
        );
        assert_eq!(drifted.device_type, DeviceType::Gen3Hybrid);
        assert_eq!(drifted.device_type_display, "Gen 3 Hybrid");
        assert_eq!(identity.confirmed(), Some((DeviceType::Gen3Hybrid, "2001")));
    }

    #[test]
    fn identify_never_re_confirms_to_a_different_model() {
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        identity.identify(&mut snapshot_decoded_as(0x2001, 352), &mut client);
        // A wholesale corrupt HR(0) must not displace the confirmed model.
        let mut garbage = snapshot_decoded_as(0xFFFF, 0);
        identity.identify(&mut garbage, &mut client);
        assert_eq!(identity.confirmed(), Some((DeviceType::Gen3Hybrid, "2001")));
        assert_eq!(garbage.device_type, DeviceType::Gen3Hybrid);
    }

    #[test]
    fn identify_leaves_the_confirmed_code_alone_when_the_code_drifts() {
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        identity.identify(&mut snapshot_decoded_as(0x8102, 0), &mut client);
        // Same family, different rating digit: keep the confirmed code.
        identity.identify(&mut snapshot_decoded_as(0x8101, 0), &mut client);
        assert_eq!(
            identity.confirmed(),
            Some((DeviceType::HybridHvGen3, "8102"))
        );
    }

    #[test]
    fn identify_logs_the_decoded_identity_once() {
        let (ring, _guard) = capture_logs();
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        let mut snap = snapshot_decoded_as(0x2001, 352);
        for _ in 0..3 {
            identity.identify(&mut snap, &mut client);
        }
        assert_eq!(
            count_logs(&ring, "Model detection: HR(0)/ARM firmware decoded"),
            1
        );
        assert_eq!(count_logs(&ring, "Device model identified"), 1);
    }

    #[test]
    fn identify_warns_once_per_distinct_unrecognised_code() {
        let (ring, _guard) = capture_logs();
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        let mut a = snapshot_decoded_as(0x4101, 0);
        let mut b = snapshot_decoded_as(0x5101, 0);
        for _ in 0..3 {
            identity.identify(&mut a, &mut client);
        }
        assert_eq!(count_logs(&ring, "unrecognised HR(0) device type code"), 1);
        identity.identify(&mut b, &mut client);
        assert_eq!(
            count_logs(&ring, "unrecognised HR(0) device type code"),
            2,
            "a different unknown code is a new report"
        );
    }

    #[test]
    fn identify_does_not_repeat_a_warning_when_the_code_flaps() {
        // A dongle alternating between a failed read and an unsupported model
        // must not warn on every transition.
        let (ring, _guard) = capture_logs();
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        let mut empty = InverterSnapshot::default();
        let mut unsupported = snapshot_decoded_as(0x4101, 0);
        for _ in 0..4 {
            identity.identify(&mut empty, &mut client);
            identity.identify(&mut unsupported, &mut client);
        }
        assert_eq!(count_logs(&ring, "unrecognised HR(0) device type code"), 1);
        assert_eq!(count_logs(&ring, "read as 0x0000"), 1);
    }

    #[test]
    fn identify_logs_the_raw_firmware_not_a_parsed_number() {
        // Three-phase firmware strings are not numeric; the log must show the
        // real string rather than a misleading arm_fw=0.
        let (ring, _guard) = capture_logs();
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        let mut snap = snapshot_decoded_as(0x4001, 0);
        snap.firmware_version = "1.2-rc3".to_string();
        identity.identify(&mut snap, &mut client);
        let line = ring
            .read_all()
            .into_iter()
            .find(|l| l.contains("Model detection: HR(0)/ARM firmware decoded"))
            .expect("identification line");
        assert!(line.contains("firmware=1.2-rc3"), "{line}");
        assert!(!line.contains("arm_fw=0"), "{line}");
    }

    #[test]
    fn identify_does_not_warn_about_an_empty_hr0_read() {
        let (ring, _guard) = capture_logs();
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        identity.identify(&mut InverterSnapshot::default(), &mut client);
        assert_eq!(count_logs(&ring, "unrecognised HR(0) device type code"), 0);
        assert_eq!(count_logs(&ring, "read as 0x0000"), 1);
    }

    #[test]
    fn identify_flags_a_prefix_only_classification() {
        let (ring, _guard) = capture_logs();
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        // 0x3003 is not a listed AC code; the 0x30 family prefix catches it.
        identity.identify(&mut snapshot_decoded_as(0x3003, 0), &mut client);
        assert_eq!(count_logs(&ring, "classified by family prefix only"), 1);
        assert_eq!(
            identity.confirmed().map(|(t, _)| t),
            Some(DeviceType::ACCoupled)
        );
    }

    #[test]
    fn identify_does_not_flag_an_exact_code_as_prefix_only() {
        let (ring, _guard) = capture_logs();
        let mut identity = ModelIdentity::default();
        let mut client = unconnected_client();
        identity.identify(&mut snapshot_decoded_as(0x2201, 0), &mut client);
        assert_eq!(count_logs(&ring, "classified by family prefix only"), 0);
    }

    // -------------------------------------------------------------------
    // OptionalBlocksPresent / suspicious_blocks / carry_forward_absent_blocks
    // -------------------------------------------------------------------

    use crate::modbus::client::BlockRead;
    use crate::modbus::registers as reg;

    fn read_of(block: &'static reg::RegisterBlock, fill: u16) -> BlockRead {
        BlockRead {
            block,
            data: vec![fill; block.count as usize],
        }
    }

    /// Every optional block with the flag it should raise.
    type OptionalBlockCase = (
        &'static str,
        &'static reg::RegisterBlock,
        fn(&OptionalBlocksPresent) -> bool,
    );

    fn optional_block_cases() -> Vec<OptionalBlockCase> {
        vec![
            ("ac_config", &reg::AC_CONFIG_BLOCK, |p| p.ac_config),
            ("extended_slots", &reg::EXTENDED_SLOTS_BLOCK, |p| {
                p.extended_slots
            }),
            (
                "three_phase_high_config",
                &reg::THREE_PHASE_HIGH_CONFIG_BLOCK,
                |p| p.three_phase_high_config,
            ),
            ("three_phase_config", &reg::THREE_PHASE_CONFIG_BLOCK, |p| {
                p.three_phase_config
            }),
            ("three_phase_fault", &reg::THREE_PHASE_INPUT_BLOCK_6, |p| {
                p.three_phase_fault
            }),
            ("ems_plant", &reg::EMS_PLANT_HOLDING_BLOCK, |p| p.ems_plant),
            (
                "gateway_discharge_detail",
                &reg::GATEWAY_INPUT_BLOCK_3,
                |p| p.gateway_discharge_detail,
            ),
            ("gateway_serial", &reg::GATEWAY_INPUT_BLOCK_5, |p| {
                p.gateway_serial
            }),
        ]
    }

    #[test]
    fn no_blocks_means_no_optional_block_is_present() {
        assert_eq!(
            OptionalBlocksPresent::from_blocks(&[]),
            OptionalBlocksPresent::default()
        );
    }

    #[test]
    fn each_optional_block_raises_only_its_own_flag() {
        let cases = optional_block_cases();
        for (name, block, own_flag) in &cases {
            let present = OptionalBlocksPresent::from_blocks(&[read_of(block, 0)]);
            for (other_name, _, other_flag) in &cases {
                assert_eq!(
                    other_flag(&present),
                    other_name == name,
                    "reading {name} must raise only {name}, but {other_name} was {}",
                    other_flag(&present)
                );
            }
            assert!(own_flag(&present), "{name}");
        }
    }

    #[test]
    fn all_optional_blocks_together_raise_every_flag() {
        let blocks: Vec<_> = optional_block_cases()
            .into_iter()
            .map(|(_, b, _)| read_of(b, 0))
            .collect();
        let present = OptionalBlocksPresent::from_blocks(&blocks);
        for (name, _, flag) in optional_block_cases() {
            assert!(flag(&present), "{name}");
        }
    }

    #[test]
    fn standard_blocks_do_not_count_as_optional_blocks() {
        let blocks: Vec<_> = reg::STANDARD_POLL_BLOCKS
            .iter()
            .map(|b| read_of(b, 0))
            .collect();
        assert_eq!(
            OptionalBlocksPresent::from_blocks(&blocks),
            OptionalBlocksPresent::default()
        );
    }

    #[test]
    fn a_block_with_the_right_start_but_the_wrong_type_is_not_a_match() {
        // Input 300/60 is not the Holding AC config block, and Holding
        // 1300/60 is not the three-phase fault input block.
        static INPUT_300: reg::RegisterBlock = reg::RegisterBlock {
            start: 300,
            count: 60,
            register_type: reg::RegisterType::Input,
            name: "input_300_359",
        };
        static HOLDING_1300: reg::RegisterBlock = reg::RegisterBlock {
            start: 1300,
            count: 60,
            register_type: reg::RegisterType::Holding,
            name: "holding_1300_1359",
        };
        let present = OptionalBlocksPresent::from_blocks(&[
            read_of(&INPUT_300, 0),
            read_of(&HOLDING_1300, 0),
        ]);
        assert_eq!(present, OptionalBlocksPresent::default());
    }

    #[test]
    fn a_block_with_the_right_start_but_the_wrong_length_is_not_a_match() {
        static SHORT_AC: reg::RegisterBlock = reg::RegisterBlock {
            start: 300,
            count: 30,
            register_type: reg::RegisterType::Holding,
            name: "holding_300_329",
        };
        assert!(!OptionalBlocksPresent::from_blocks(&[read_of(&SHORT_AC, 0)]).ac_config);
    }

    /// 60 registers full of the 0xE000+ leaked-memory pattern.
    fn leaked_block(block: &'static reg::RegisterBlock) -> BlockRead {
        read_of(block, 0xE500)
    }

    #[test]
    fn clean_blocks_are_not_suspicious() {
        let blocks = vec![read_of(&reg::STANDARD_POLL_BLOCKS[0], 0x0010)];
        assert_eq!(suspicious_blocks(&blocks).count(), 0);
    }

    #[test]
    fn a_leaked_sixty_register_block_is_suspicious() {
        let blocks = vec![
            read_of(&reg::STANDARD_POLL_BLOCKS[0], 0x0010),
            leaked_block(&reg::AC_CONFIG_BLOCK),
        ];
        let hits: Vec<_> = suspicious_blocks(&blocks).map(|b| b.block.name).collect();
        assert_eq!(hits, vec![reg::AC_CONFIG_BLOCK.name]);
    }

    #[test]
    fn every_leaked_sixty_register_block_is_reported() {
        let blocks = vec![
            leaked_block(&reg::AC_CONFIG_BLOCK),
            read_of(&reg::THREE_PHASE_CONFIG_BLOCK, 0),
            leaked_block(&reg::EXTENDED_SLOTS_BLOCK),
        ];
        let hits: Vec<_> = suspicious_blocks(&blocks).map(|b| b.block.name).collect();
        assert_eq!(
            hits,
            vec![reg::AC_CONFIG_BLOCK.name, reg::EXTENDED_SLOTS_BLOCK.name]
        );
    }

    #[test]
    fn leaked_data_in_a_non_standard_sized_block_is_not_fingerprinted() {
        // The fingerprint is defined over 60-register blocks aligned to 60;
        // the 45-register config block and the unaligned 29-register gateway
        // serial block are out of scope even when full of 0xE000+ values.
        let blocks = vec![
            leaked_block(&reg::THREE_PHASE_CONFIG_BLOCK),
            leaked_block(&reg::GATEWAY_INPUT_BLOCK_5),
        ];
        assert_eq!(suspicious_blocks(&blocks).count(), 0);
    }

    fn gateway_snapshot_with_aio(kwh: f32, serial: &str) -> InverterSnapshot {
        let mut snap = InverterSnapshot {
            device_type: DeviceType::Gateway,
            ..Default::default()
        };
        snap.per_aio_discharge_today_kwh = [kwh; 3];
        snap.per_aio_serial = std::array::from_fn(|_| serial.to_string());
        snap
    }

    #[test]
    fn absent_gateway_blocks_carry_the_previous_aio_values_forward() {
        let prev = gateway_snapshot_with_aio(7.5, "AB1234C567");
        let mut snap = gateway_snapshot_with_aio(0.0, "");
        carry_forward_absent_blocks(&mut snap, Some(&prev), &OptionalBlocksPresent::default());
        assert_eq!(snap.per_aio_discharge_today_kwh, [7.5; 3]);
        assert_eq!(snap.per_aio_serial[0], "AB1234C567");
    }

    #[test]
    fn present_gateway_blocks_keep_their_own_aio_values() {
        let prev = gateway_snapshot_with_aio(7.5, "AB1234C567");
        let mut snap = gateway_snapshot_with_aio(1.25, "ZZ9999Z999");
        let present = OptionalBlocksPresent {
            gateway_discharge_detail: true,
            gateway_serial: true,
            ..Default::default()
        };
        carry_forward_absent_blocks(&mut snap, Some(&prev), &present);
        assert_eq!(snap.per_aio_discharge_today_kwh, [1.25; 3]);
        assert_eq!(snap.per_aio_serial[0], "ZZ9999Z999");
    }

    #[test]
    fn gateway_detail_and_serial_blocks_are_carried_independently() {
        let prev = gateway_snapshot_with_aio(7.5, "AB1234C567");
        let mut snap = gateway_snapshot_with_aio(1.25, "");
        let present = OptionalBlocksPresent {
            gateway_discharge_detail: true,
            ..Default::default()
        };
        carry_forward_absent_blocks(&mut snap, Some(&prev), &present);
        assert_eq!(
            snap.per_aio_discharge_today_kwh, [1.25; 3],
            "detail present"
        );
        assert_eq!(snap.per_aio_serial[0], "AB1234C567", "serial carried");
    }

    #[test]
    fn nothing_is_carried_forward_without_a_previous_snapshot() {
        let mut snap = gateway_snapshot_with_aio(0.0, "");
        carry_forward_absent_blocks(&mut snap, None, &OptionalBlocksPresent::default());
        assert_eq!(snap.per_aio_discharge_today_kwh, [0.0; 3]);
        assert_eq!(snap.per_aio_serial[0], "");
    }

    #[test]
    fn non_gateway_models_never_borrow_gateway_aio_values() {
        let prev = gateway_snapshot_with_aio(7.5, "AB1234C567");
        let mut snap = InverterSnapshot {
            device_type: DeviceType::Gen3Hybrid,
            ..Default::default()
        };
        carry_forward_absent_blocks(&mut snap, Some(&prev), &OptionalBlocksPresent::default());
        assert_eq!(snap.per_aio_discharge_today_kwh, [0.0; 3]);
    }

    #[test]
    fn an_absent_ac_config_block_keeps_the_previous_limits_and_a_present_one_does_not() {
        let prev = InverterSnapshot {
            device_type: DeviceType::ACCoupled,
            charge_rate: 80,
            discharge_rate: 60,
            ..Default::default()
        };
        let fresh = || InverterSnapshot {
            device_type: DeviceType::ACCoupled,
            charge_rate: 0,
            discharge_rate: 0,
            ..Default::default()
        };

        let mut absent = fresh();
        carry_forward_absent_blocks(&mut absent, Some(&prev), &OptionalBlocksPresent::default());
        assert_eq!((absent.charge_rate, absent.discharge_rate), (80, 60));

        let mut present = fresh();
        let flags = OptionalBlocksPresent {
            ac_config: true,
            ..Default::default()
        };
        carry_forward_absent_blocks(&mut present, Some(&prev), &flags);
        assert_eq!((present.charge_rate, present.discharge_rate), (0, 0));
    }

    // -------------------------------------------------------------------
    // decide_after_cycle
    // -------------------------------------------------------------------

    fn fresh_reconnect() -> ReconnectController {
        ReconnectController::new(Instant::now(), 0)
    }

    /// How many consecutive transient timeouts a fresh controller tolerates
    /// before demanding a reconnect (so the tests don't hard-code the constant).
    fn timeouts_until_reconnect() -> u8 {
        let mut reconnect = fresh_reconnect();
        let mut streak = CycleStreaks::default();
        for n in 1..=20u8 {
            let step = decide_after_cycle(
                CycleOutcome::TRANSIENT_FAILURE,
                &mut streak,
                &mut reconnect,
                Instant::now(),
            );
            if step == CycleStep::Reconnect {
                return n;
            }
            assert_eq!(step, CycleStep::RetryAfterBackoff);
        }
        panic!("transient timeouts never forced a reconnect");
    }

    fn step(
        outcome: CycleOutcome,
        streak: &mut CycleStreaks,
        reconnect: &mut ReconnectController,
    ) -> CycleStep {
        decide_after_cycle(outcome, streak, reconnect, Instant::now())
    }

    #[test]
    fn clean_cycle_waits_for_the_interval() {
        let (mut streak, mut reconnect) = (CycleStreaks::default(), fresh_reconnect());
        assert_eq!(
            step(CycleOutcome::published(false), &mut streak, &mut reconnect),
            CycleStep::WaitForInterval
        );
    }

    #[test]
    fn sanitized_cycle_repolls_immediately() {
        let (mut streak, mut reconnect) = (CycleStreaks::default(), fresh_reconnect());
        assert_eq!(
            step(CycleOutcome::published(true), &mut streak, &mut reconnect),
            CycleStep::RepollSanitized
        );
    }

    /// A field that stays out of range (an uninitialised 0xFFFF, say) is
    /// sanitized on every read. Re-reading at once each time would hit the
    /// dongle back-to-back forever, so after a few tries HEM waits for the
    /// interval and keeps waiting until a clean cycle comes back.
    /// The sanitizer accepts a reading that stays out of range (a real 17 kW
    /// EV load, a counter that really jumped) only after a run of sanitized
    /// reads. The cap must leave room for that run back-to-back, or a real
    /// change would take that many poll intervals to show (#555 review).
    #[test]
    fn the_sanitized_repoll_cap_leaves_room_for_the_release_windows() {
        use crate::inverter::sanitizer::{
            DELTA_CORRECTION_RELEASE_THRESHOLD, RATE_RELEASE_THRESHOLD, SUSPECT_RELEASE_THRESHOLD,
        };
        let longest = SUSPECT_RELEASE_THRESHOLD
            .max(DELTA_CORRECTION_RELEASE_THRESHOLD)
            .max(RATE_RELEASE_THRESHOLD);
        let (mut streak, mut reconnect) = (CycleStreaks::default(), fresh_reconnect());
        for n in 1..=longest {
            assert_eq!(
                step(CycleOutcome::published(true), &mut streak, &mut reconnect),
                CycleStep::RepollSanitized,
                "sanitized cycle {n} of a {longest}-read release window"
            );
        }
    }

    #[test]
    fn sanitized_repolls_are_capped_until_a_clean_cycle() {
        let (mut streak, mut reconnect) = (CycleStreaks::default(), fresh_reconnect());
        for n in 1..=MAX_SANITIZED_REPOLLS {
            assert_eq!(
                step(CycleOutcome::published(true), &mut streak, &mut reconnect),
                CycleStep::RepollSanitized,
                "sanitized cycle {n}"
            );
        }
        for n in 0..3 {
            assert_eq!(
                step(CycleOutcome::published(true), &mut streak, &mut reconnect),
                CycleStep::WaitForInterval,
                "a stuck field must not start a new burst (after cap +{n})"
            );
        }
        assert_eq!(
            step(CycleOutcome::published(false), &mut streak, &mut reconnect),
            CycleStep::WaitForInterval
        );
        assert_eq!(
            step(CycleOutcome::published(true), &mut streak, &mut reconnect),
            CycleStep::RepollSanitized,
            "a clean cycle restores the immediate re-read"
        );
    }

    #[test]
    fn fingerprint_cycles_repoll_until_the_streak_forces_a_reconnect() {
        let (mut streak, mut reconnect) = (CycleStreaks::default(), fresh_reconnect());
        for n in 1..MAX_SUSPICIOUS_CYCLES {
            assert_eq!(
                step(CycleOutcome::FINGERPRINT, &mut streak, &mut reconnect),
                CycleStep::RepollSuspicious,
                "fingerprint cycle {n}"
            );
            assert_eq!(streak.suspicious, n);
        }
        assert_eq!(
            step(CycleOutcome::FINGERPRINT, &mut streak, &mut reconnect),
            CycleStep::Reconnect,
            "the streak limit must force a reconnect"
        );
    }

    #[test]
    fn a_clean_cycle_resets_the_fingerprint_streak() {
        let (mut streak, mut reconnect) = (CycleStreaks::default(), fresh_reconnect());
        for _ in 1..MAX_SUSPICIOUS_CYCLES {
            step(CycleOutcome::FINGERPRINT, &mut streak, &mut reconnect);
        }
        assert_eq!(
            step(CycleOutcome::published(false), &mut streak, &mut reconnect),
            CycleStep::WaitForInterval
        );
        assert_eq!(streak.suspicious, 0);
        // A fresh run of fingerprint cycles must start counting from zero again.
        for n in 1..MAX_SUSPICIOUS_CYCLES {
            assert_eq!(
                step(CycleOutcome::FINGERPRINT, &mut streak, &mut reconnect),
                CycleStep::RepollSuspicious,
                "fingerprint cycle {n} after reset"
            );
        }
    }

    #[test]
    fn a_sanitized_cycle_also_resets_the_fingerprint_streak() {
        let (mut streak, mut reconnect) = (CycleStreaks::default(), fresh_reconnect());
        step(CycleOutcome::FINGERPRINT, &mut streak, &mut reconnect);
        step(CycleOutcome::published(true), &mut streak, &mut reconnect);
        assert_eq!(streak.suspicious, 0);
    }

    #[test]
    fn a_fingerprint_cycle_does_not_count_as_a_good_poll() {
        // Review H2: the fingerprint cycle decoded nothing real, so it must not
        // clear the sustained-timeout streak.
        let limit = timeouts_until_reconnect();
        let (mut streak, mut reconnect) = (CycleStreaks::default(), fresh_reconnect());
        for _ in 1..limit {
            assert_eq!(
                step(CycleOutcome::TRANSIENT_FAILURE, &mut streak, &mut reconnect),
                CycleStep::RetryAfterBackoff
            );
        }
        step(CycleOutcome::FINGERPRINT, &mut streak, &mut reconnect);
        assert_eq!(
            step(CycleOutcome::TRANSIENT_FAILURE, &mut streak, &mut reconnect),
            CycleStep::Reconnect,
            "the timeout streak must survive a fingerprint cycle"
        );
    }

    #[test]
    fn a_published_cycle_clears_the_sustained_timeout_streak() {
        let limit = timeouts_until_reconnect();
        for sanitized in [false, true] {
            let (mut streak, mut reconnect) = (CycleStreaks::default(), fresh_reconnect());
            for _ in 1..limit {
                step(CycleOutcome::TRANSIENT_FAILURE, &mut streak, &mut reconnect);
            }
            step(
                CycleOutcome::published(sanitized),
                &mut streak,
                &mut reconnect,
            );
            assert_eq!(
                step(CycleOutcome::TRANSIENT_FAILURE, &mut streak, &mut reconnect),
                CycleStep::RetryAfterBackoff,
                "sanitized={sanitized}: good poll must reset the timeout count"
            );
        }
    }

    #[test]
    fn transient_timeouts_back_off_then_reconnect_at_the_limit() {
        let limit = timeouts_until_reconnect();
        assert!(limit >= 2, "a single timeout must not drop the session");
    }

    #[test]
    fn a_dead_socket_reconnects_immediately() {
        let (mut streak, mut reconnect) = (CycleStreaks::default(), fresh_reconnect());
        assert_eq!(
            step(CycleOutcome::CONNECTION_LOST, &mut streak, &mut reconnect),
            CycleStep::Reconnect
        );
    }

    #[test]
    fn a_failed_poll_leaves_the_fingerprint_streak_alone() {
        // Existing behaviour, pinned: only a decoded cycle resets the streak.
        let (mut streak, mut reconnect) = (CycleStreaks::default(), fresh_reconnect());
        step(CycleOutcome::FINGERPRINT, &mut streak, &mut reconnect);
        step(CycleOutcome::TRANSIENT_FAILURE, &mut streak, &mut reconnect);
        assert_eq!(streak.suspicious, 1);
    }

    #[test]
    fn detection_observation_first_known_code_is_identified() {
        assert_eq!(
            observe_model_detection(None, DeviceType::Gen3Hybrid, "2001"),
            DetectionObservation::Identified
        );
    }

    #[test]
    fn detection_observation_unknown_code_is_unidentified_with_raw_value() {
        assert_eq!(
            observe_model_detection(None, DeviceType::Unknown(0x4101), "4101"),
            DetectionObservation::Unidentified { raw_dtc: 0x4101 }
        );
        // Commercial 0x51xx must stay unidentified rather than being guessed.
        assert_eq!(
            observe_model_detection(None, DeviceType::from_register(0x5101), "5101"),
            DetectionObservation::Unidentified { raw_dtc: 0x5101 }
        );
    }

    #[test]
    fn detection_observation_empty_hr0_is_unidentified_zero() {
        assert_eq!(
            observe_model_detection(None, DeviceType::Unknown(0), "0000"),
            DetectionObservation::Unidentified { raw_dtc: 0 }
        );
    }

    #[test]
    fn detection_observation_garbage_code_text_does_not_panic() {
        assert_eq!(
            observe_model_detection(None, DeviceType::Unknown(0), "ZZZZ"),
            DetectionObservation::Unidentified { raw_dtc: 0 }
        );
    }

    #[test]
    fn detection_observation_same_model_and_code_is_stable() {
        assert_eq!(
            observe_model_detection(
                Some((DeviceType::HybridHvGen3, "8102")),
                DeviceType::HybridHvGen3,
                "8102"
            ),
            DetectionObservation::Stable
        );
        // Hex case is not a difference.
        assert_eq!(
            observe_model_detection(
                Some((DeviceType::HybridHvGen3, "810a")),
                DeviceType::HybridHvGen3,
                "810A"
            ),
            DetectionObservation::Stable
        );
    }

    #[test]
    fn detection_observation_corrupt_arm_fw_flip_is_type_drift() {
        // 0x2001 + ARM FW 352 -> Gen3; a corrupt FW later decodes as Gen1.
        let confirmed = DeviceType::from_register(0x2001).refine_with_arm_fw(0x2001, 352);
        let flipped = DeviceType::from_register(0x2001).refine_with_arm_fw(0x2001, 7);
        assert_eq!(
            observe_model_detection(Some((confirmed, "2001")), flipped, "2001"),
            DetectionObservation::TypeDrift
        );
    }

    #[test]
    fn detection_observation_corrupt_dtc_to_other_family_is_type_drift() {
        assert_eq!(
            observe_model_detection(
                Some((DeviceType::Gen3Hybrid, "2001")),
                DeviceType::Unknown(0xFFFF),
                "FFFF"
            ),
            DetectionObservation::TypeDrift
        );
    }

    #[test]
    fn detection_observation_rating_digit_change_is_code_drift() {
        assert_eq!(
            observe_model_detection(
                Some((DeviceType::HybridHvGen3, "8102")),
                DeviceType::HybridHvGen3,
                "8101"
            ),
            DetectionObservation::CodeDrift
        );
    }

    #[test]
    fn model_detection_repolls_for_ac_coupled_address_switch_and_extra_block() {
        // ACCoupled: slave changes from detection 0x11 to operational 0x31,
        // AND the optional HR300-359 (AC config) block needs to be requested.
        assert!(should_repoll_after_model_detection(
            DeviceType::ACCoupled,
            0x11
        ));
        // Even once already on 0x31, AC still needs an immediate model-aware
        // re-poll so the optional HR300-359 block is requested.
        assert!(should_repoll_after_model_detection(
            DeviceType::ACCoupled,
            0x31
        ));
    }

    #[test]
    fn model_detection_repolls_for_models_with_extra_blocks() {
        // Gen3 uses the extended HR240-299 block, so it should re-poll after
        // detection even when the slave address is already correct.
        assert!(should_repoll_after_model_detection(
            DeviceType::Gen3Hybrid,
            0x11
        ));
        // Three-phase models use the HR1080-1124 block.
        assert!(should_repoll_after_model_detection(
            DeviceType::ThreePhase,
            0x11
        ));
        // Gateway needs an immediate re-poll to request the IR 1600+ aggregation
        // bank (and, on every 10th poll, the EMS plant holding block at HR 2040+).
        assert!(should_repoll_after_model_detection(
            DeviceType::Gateway,
            0x11
        ));
    }

    #[test]
    fn model_detection_does_not_repoll_for_plain_gen2_on_0x11() {
        assert!(!should_repoll_after_model_detection(
            DeviceType::Gen2Hybrid,
            0x11
        ));
    }

    #[test]
    fn external_meter_probe_runs_after_ac_model_repoll() {
        // AC-coupled models trigger an immediate model-aware re-poll after detection.
        // The CT meter scan must therefore be allowed on the following poll, once
        // the device type is known.
        assert!(external_meters_possible(Some(DeviceType::ACCoupled)));
        assert!(external_meters_possible(Some(DeviceType::ACCoupledMk2)));
    }

    #[test]
    fn external_meter_probe_skips_batteryless_gateway() {
        // Batteryless devices (Gateway, EMS, PvInverter) should never probe
        // for external CT meters - they have their own built-in metering.
        assert!(!external_meters_possible(Some(DeviceType::Gateway)));
        assert!(!external_meters_possible(Some(DeviceType::Ems)));
        assert!(!external_meters_possible(Some(DeviceType::PvInverter)));
    }

    #[test]
    fn external_meter_probe_skips_three_phase() {
        assert!(!external_meters_possible(Some(DeviceType::ThreePhase)));
    }

    #[test]
    fn all_hybrid_hv_gen3_dtc_limits_survive_later_hr0_corruption() {
        for (code, expected_w) in [("8101", 6_000), ("8102", 8_000), ("8103", 10_000)] {
            let mut snapshot = InverterSnapshot {
                device_type: DeviceType::Unknown(0x9999),
                device_type_code: "9999".to_string(),
                max_ac_power_w: 0,
                max_battery_power_w: 0,
                ..Default::default()
            };

            lock_snapshot_device_identity(&mut snapshot, DeviceType::HybridHvGen3, code);

            assert_eq!(snapshot.device_type_code, code);
            assert_eq!(snapshot.max_ac_power_w, expected_w);
            assert_eq!(snapshot.max_battery_power_w, expected_w);
        }
    }

    /// Issue #519: the slots published follow the identity HEM settled on,
    /// so one frame whose HR 0 or HR 21 decodes as a 10-slot model can't put
    /// HR 31-32 or HR 240-299 values in front of everything that reads the
    /// snapshot.
    #[test]
    fn the_locked_identity_decides_the_published_slots() {
        let slot = |h: u8| ScheduleSlot {
            enabled: true,
            start_hour: h,
            start_minute: 0,
            end_hour: h + 1,
            end_minute: 0,
            target_soc: 100,
        };
        let decoded_as_ten_slot = || {
            let mut snapshot = InverterSnapshot {
                device_type: DeviceType::Gen3Hybrid,
                device_type_code: "2001".to_string(),
                max_charge_slots: 10,
                max_discharge_slots: 10,
                ..Default::default()
            };
            for i in 0..10 {
                snapshot.charge_slots[i] = slot(i as u8);
                snapshot.discharge_slots[i] = slot(i as u8 + 10);
            }
            snapshot
        };

        for known in [DeviceType::ACCoupled, DeviceType::Gen3HybridLegacyFw] {
            let mut snapshot = decoded_as_ten_slot();
            lock_snapshot_device_identity(&mut snapshot, known, "3001");
            assert_eq!(
                (snapshot.max_charge_slots, snapshot.max_discharge_slots),
                (1, 2),
                "{known:?}"
            );
            assert!(snapshot.charge_slots[0].enabled, "{known:?}");
            assert!(
                snapshot.charge_slots[1..].iter().all(|s| !s.enabled),
                "{known:?}"
            );
            assert!(
                snapshot.discharge_slots[..2].iter().all(|s| s.enabled),
                "{known:?}"
            );
            assert!(
                snapshot.discharge_slots[2..].iter().all(|s| !s.enabled),
                "{known:?}"
            );
        }

        // Locked to what it decoded as: nothing is dropped.
        let mut snapshot = decoded_as_ten_slot();
        lock_snapshot_device_identity(&mut snapshot, DeviceType::Gen3Hybrid, "2001");
        assert!(snapshot.charge_slots.iter().all(|s| s.enabled));
        assert!(snapshot.discharge_slots.iter().all(|s| s.enabled));
    }

    /// Issue #519: HR 240-299 is polled only for a model the settled identity
    /// says reads it, so a frame whose HR 21 reads as ARM 302 or earlier on a
    /// known Gen 3 (318) still keeps the slots that block holds once locked.
    #[test]
    fn a_corrupt_firmware_read_does_not_drop_a_known_gen3s_extended_slots() {
        use crate::modbus::client::BlockRead;
        use crate::modbus::registers::{RegisterBlock, RegisterType};
        fn block(t: RegisterType, start: u16, name: &'static str, data: Vec<u16>) -> BlockRead {
            let block = Box::leak(Box::new(RegisterBlock {
                start,
                count: data.len() as u16,
                register_type: t,
                name,
            }));
            BlockRead { block, data }
        }
        let mut h0 = vec![0u16; 60];
        h0[0] = 0x2001;
        h0[21] = 300; // corrupt: the inverter is on 318
        let mut h60 = vec![0u16; 60];
        h60[94 - 60] = 2330;
        h60[95 - 60] = 530;
        h60[96 - 60] = 1;
        let mut h240 = vec![0u16; 60];
        h240[243 - 240] = 1300;
        h240[244 - 240] = 1400;
        h240[246 - 240] = 200;
        h240[247 - 240] = 300;
        let mut snapshot = decode_snapshot_for_settled_model(
            &[
                block(RegisterType::Input, 0, "input_0_59", vec![0; 60]),
                block(RegisterType::Holding, 0, "holding_0_59", h0),
                block(RegisterType::Holding, 60, "holding_60_119", h60),
                block(RegisterType::Holding, 240, "holding_240_299", h240),
            ],
            None,
            Some(DeviceType::Gen3Hybrid),
        );
        assert_eq!(snapshot.device_type, DeviceType::Gen3HybridLegacyFw);
        lock_snapshot_device_identity(&mut snapshot, DeviceType::Gen3Hybrid, "2001");
        assert_eq!(
            (snapshot.max_charge_slots, snapshot.max_discharge_slots),
            (10, 10)
        );
        assert!(snapshot.charge_slots[1].enabled && snapshot.charge_slots[1].start_hour == 13);
        assert!(snapshot.charge_slots[2].enabled && snapshot.charge_slots[2].start_hour == 2);
    }

    /// Review of #519: HR 31-32 is decoded as charge slot 2 on the model the
    /// poll settled on, so a frame whose HR 0 / HR 21 misread a known Gen 3
    /// Plus as a one-slot model keeps its slot 2.
    #[test]
    fn a_misread_frame_keeps_a_known_two_slot_models_charge_slot_2() {
        use crate::modbus::client::BlockRead;
        use crate::modbus::registers::{RegisterBlock, RegisterType};
        fn block(t: RegisterType, start: u16, name: &'static str, data: Vec<u16>) -> BlockRead {
            let block = Box::leak(Box::new(RegisterBlock {
                start,
                count: data.len() as u16,
                register_type: t,
                name,
            }));
            BlockRead { block, data }
        }
        let mut h0 = vec![0u16; 60];
        h0[0] = 0x2001; // misread: the inverter is 0x2201
        h0[21] = 852;
        h0[31] = 1900;
        h0[32] = 2000;
        let mut h60 = vec![0u16; 60];
        h60[94 - 60] = 2330;
        h60[95 - 60] = 530;
        h60[96 - 60] = 1;
        h60[116 - 60] = 100;
        let mut snapshot = decode_snapshot_for_settled_model(
            &[
                block(RegisterType::Input, 0, "input_0_59", vec![0; 60]),
                block(RegisterType::Holding, 0, "holding_0_59", h0),
                block(RegisterType::Holding, 60, "holding_60_119", h60),
            ],
            None,
            Some(DeviceType::Gen3PlusHybrid),
        );
        assert_eq!(snapshot.device_type, DeviceType::Gen2Hybrid);
        lock_snapshot_device_identity(&mut snapshot, DeviceType::Gen3PlusHybrid, "2201");
        assert_eq!(snapshot.max_charge_slots, 2);
        assert!(
            snapshot.charge_slots[1].enabled,
            "{:?}",
            snapshot.charge_slots[1]
        );
        assert_eq!(snapshot.charge_slots[1].start_hour, 19);
    }

    /// Issue #519: what the carry-forward brings back from the previous poll
    /// still answers to this poll's layout. A Gateway that drops from two
    /// AIOs online to one stops showing its schedule even on a poll that
    /// missed the HR 240-299 block.
    #[test]
    fn carried_forward_slots_still_answer_to_this_polls_layout() {
        let slot = ScheduleSlot {
            enabled: true,
            start_hour: 2,
            start_minute: 0,
            end_hour: 3,
            end_minute: 0,
            target_soc: 80,
        };
        let mut prev = InverterSnapshot {
            device_type: DeviceType::Gateway,
            parallel_aio_online: 2,
            ..Default::default()
        };
        for i in 0..10 {
            prev.charge_slots[i] = slot.clone();
        }
        prev.publish_used_slots();
        let mut snapshot = InverterSnapshot {
            device_type: DeviceType::Gateway,
            parallel_aio_online: 1,
            ..Default::default()
        };
        snapshot.publish_used_slots();
        let present = OptionalBlocksPresent {
            ac_config: true,
            extended_slots: false,
            three_phase_high_config: true,
            three_phase_config: true,
            three_phase_fault: true,
            ems_plant: true,
            gateway_discharge_detail: true,
            gateway_serial: true,
        };
        carry_forward_absent_blocks(&mut snapshot, Some(&prev), &present);
        assert!(
            snapshot.charge_slots.iter().all(|s| !s.enabled),
            "{:?}",
            snapshot.charge_slots
        );
        assert_eq!(
            (snapshot.max_charge_slots, snapshot.max_discharge_slots),
            (0, 0)
        );
    }

    #[test]
    fn external_meter_probe_runs_for_single_phase_hybrid_hv_gen3() {
        // Every 0x81xx variant is physically single-phase (issue #432), so it
        // probes meter addresses 0x01-0x08 like any other single-phase model.
        assert!(external_meters_possible(Some(DeviceType::HybridHvGen3)));
        assert!(external_meters_possible(Some(DeviceType::AllInOneHybrid)));
    }

    #[test]
    fn pause_probe_covers_the_models_that_cannot_poll_hr300_359() {
        let snapshot = |device_type: DeviceType, fw: &str| InverterSnapshot {
            device_type,
            firmware_version: fw.to_string(),
            ..Default::default()
        };
        let probe =
            |device_type: DeviceType, fw: &str| pause_probe_count(&snapshot(device_type, fw));

        // The pause window with no HR 300-359 block: read HR 318-320, on every
        // firmware GivTCP pauses (the Gen2 and the Gen3 below ARM 312 included).
        for (device_type, fw) in [
            (DeviceType::Gen2Hybrid, "852"),
            (DeviceType::Gen3Hybrid, "311"),
            (DeviceType::Gen3Hybrid, "318"),
            (DeviceType::HybridHvGen3, "612"),
            (DeviceType::AllInOneHybrid, "612"),
        ] {
            assert_eq!(probe(device_type, fw), Some(3), "{device_type:?} ARM {fw}");
        }

        // The Gen1 takes the mode alone and rejects a read that includes the
        // window registers, so it reads HR 318 by itself, from ARM 187.
        assert_eq!(probe(DeviceType::Gen1Hybrid, "187"), Some(1));
        assert_eq!(probe(DeviceType::Gen1Hybrid, "252"), Some(1));
        assert_eq!(probe(DeviceType::Gen1Hybrid, "186"), None);

        // Models that poll HR 300-359 decode the pause from it.
        for (device_type, fw) in [
            (DeviceType::AllInOne6kW, "620"),
            (DeviceType::ACThreePhase, "620"),
            (DeviceType::ACCoupled, "200"),
            (DeviceType::ACCoupledMk2, "200"),
        ] {
            assert_eq!(probe(device_type, fw), None, "{device_type:?}");
        }

        // No pause at all.
        for device_type in [
            DeviceType::ThreePhase,
            DeviceType::Gateway,
            DeviceType::Gen4Hybrid,
        ] {
            assert_eq!(probe(device_type, "620"), None, "{device_type:?}");
        }
    }

    fn ac_config_snapshot(device_type: DeviceType, fw: &str) -> InverterSnapshot {
        InverterSnapshot {
            device_type,
            firmware_version: fw.to_string(),
            ..Default::default()
        }
    }

    /// The AC-coupled models and the All-in-Ones read the pause from the
    /// HR 300-359 block rather than the probe (issue #433). When that block
    /// keeps failing, the pause shown is the last one read, so the snapshot
    /// says it can't be read, after the same three misses the probe allows.
    #[test]
    fn missed_ac_config_reads_flag_the_pause_unreadable() {
        for (device_type, fw) in [
            (DeviceType::ACCoupled, "200"),
            (DeviceType::ACCoupledMk2, "200"),
            (DeviceType::AllInOne6kW, "620"),
            (DeviceType::AllInOne3_6kW, "620"),
            (DeviceType::AllInOne5kW, "620"),
            (DeviceType::ACThreePhase, "620"),
        ] {
            let mut misses = PauseProbe::default();
            for poll in 1..PAUSE_PROBE_MAX_FAILURES {
                let mut snap = ac_config_snapshot(device_type, fw);
                track_ac_config_pause_read(&mut misses, &mut snap, false);
                assert!(
                    !snap.battery_pause_read_failing,
                    "{device_type:?}: miss {poll} is a busy dongle"
                );
            }
            for _ in 0..3 {
                let mut snap = ac_config_snapshot(device_type, fw);
                track_ac_config_pause_read(&mut misses, &mut snap, false);
                assert!(snap.battery_pause_read_failing, "{device_type:?}");
            }
            let mut snap = ac_config_snapshot(device_type, fw);
            track_ac_config_pause_read(&mut misses, &mut snap, true);
            assert!(
                !snap.battery_pause_read_failing,
                "{device_type:?}: read again"
            );
            let mut snap = ac_config_snapshot(device_type, fw);
            track_ac_config_pause_read(&mut misses, &mut snap, false);
            assert!(
                !snap.battery_pause_read_failing,
                "{device_type:?}: a good read starts the count again"
            );
        }
    }

    #[test]
    fn missed_ac_config_reads_must_be_consecutive() {
        let mut misses = PauseProbe::default();
        for _ in 0..10 {
            let mut snap = ac_config_snapshot(DeviceType::ACCoupled, "200");
            track_ac_config_pause_read(&mut misses, &mut snap, false);
            assert!(!snap.battery_pause_read_failing);
            let mut snap = ac_config_snapshot(DeviceType::ACCoupled, "200");
            track_ac_config_pause_read(&mut misses, &mut snap, true);
            assert!(!snap.battery_pause_read_failing);
        }
    }

    /// A poll on which the model doesn't read the pause from HR 300-359 (its
    /// firmware not read yet, say) ends the run of misses, so a later miss
    /// doesn't inherit the count and flag the pause after a single failure.
    #[test]
    fn missed_ac_config_count_restarts_when_the_model_has_no_pause() {
        let mut misses = PauseProbe::default();
        for _ in 1..PAUSE_PROBE_MAX_FAILURES {
            let mut snap = ac_config_snapshot(DeviceType::ACCoupled, "200");
            track_ac_config_pause_read(&mut misses, &mut snap, false);
        }
        let mut snap = ac_config_snapshot(DeviceType::ACCoupled, "");
        track_ac_config_pause_read(&mut misses, &mut snap, false);
        let mut snap = ac_config_snapshot(DeviceType::ACCoupled, "200");
        track_ac_config_pause_read(&mut misses, &mut snap, false);
        assert!(
            !snap.battery_pause_read_failing,
            "one miss since the count restarted"
        );
    }

    /// Models without the pause in HR 300-359 are left as they were: an AC
    /// model too old for the pause and the Gateway (whose fast polls skip the
    /// block on purpose) have nothing to read, and the probe models keep the
    /// probe's own verdict.
    #[test]
    fn missed_ac_config_reads_leave_other_models_alone() {
        for (device_type, fw) in [(DeviceType::ACCoupled, "199"), (DeviceType::Gateway, "620")] {
            let mut misses = PauseProbe::default();
            for _ in 0..PAUSE_PROBE_MAX_FAILURES + 2 {
                let mut snap = ac_config_snapshot(device_type, fw);
                track_ac_config_pause_read(&mut misses, &mut snap, false);
                assert!(!snap.battery_pause_read_failing, "{device_type:?}");
            }
        }
        for (device_type, fw) in [
            (DeviceType::Gen3Hybrid, "318"),
            (DeviceType::Gen1Hybrid, "450"),
        ] {
            let mut misses = PauseProbe::default();
            for probe_verdict in [true, false] {
                for _ in 0..PAUSE_PROBE_MAX_FAILURES + 2 {
                    let mut snap = ac_config_snapshot(device_type, fw);
                    snap.battery_pause_read_failing = probe_verdict;
                    track_ac_config_pause_read(&mut misses, &mut snap, false);
                    assert_eq!(
                        snap.battery_pause_read_failing, probe_verdict,
                        "{device_type:?}"
                    );
                }
            }
        }
    }

    /// An inverter that rejects the read (the old Gen3 firmware, the Gen1 4xx)
    /// would otherwise time out on every poll, so the probe backs off after a
    /// few failures in a row. It never stops for good: the charge cap can only
    /// release a pause it has read back, so a busy dongle that recovers must
    /// be read again.
    #[test]
    fn pause_probe_backs_off_after_repeated_failures_and_retries() {
        let mut probe = PauseProbe::default();
        for _ in 0..PAUSE_PROBE_MAX_FAILURES - 1 {
            assert!(probe.due());
            assert!(!probe.failed(), "not the failure that starts the back-off");
        }
        assert!(probe.due());
        assert!(probe.failed(), "the third failure starts the back-off");

        for skipped in 0..PAUSE_PROBE_BACKOFF_CYCLES {
            assert!(!probe.due(), "poll {skipped} of the back-off");
        }
        assert!(probe.due(), "tries again once the back-off has run");
        // Still failing: another full back-off, without a second warning.
        assert!(!probe.failed());
        assert!(!probe.due());
    }

    #[test]
    fn pause_probe_reports_only_a_back_off_as_unreadable() {
        let mut probe = PauseProbe::default();
        assert!(!probe.backed_off());
        for _ in 0..PAUSE_PROBE_MAX_FAILURES - 1 {
            probe.due();
            probe.failed();
            assert!(!probe.backed_off(), "a couple of failures is a busy dongle");
        }
        probe.due();
        probe.failed();
        assert!(probe.backed_off());
        // Stays so through the back-off and a retry that fails again.
        for _ in 0..PAUSE_PROBE_BACKOFF_CYCLES {
            probe.due();
            assert!(probe.backed_off());
        }
        assert!(probe.due());
        assert!(probe.backed_off(), "the retry hasn't succeeded yet");
        probe.succeeded();
        assert!(!probe.backed_off());
    }

    #[test]
    fn pause_probe_failures_must_be_consecutive() {
        let mut probe = PauseProbe::default();
        for _ in 0..10 {
            assert!(probe.due());
            assert!(!probe.failed());
            assert!(probe.due());
            probe.succeeded();
        }
        assert_eq!(probe, PauseProbe::default());
    }

    #[test]
    fn a_good_read_after_a_back_off_resumes_every_poll() {
        let mut probe = PauseProbe::default();
        for _ in 0..PAUSE_PROBE_MAX_FAILURES {
            probe.due();
            probe.failed();
        }
        for _ in 0..PAUSE_PROBE_BACKOFF_CYCLES {
            assert!(!probe.due());
        }
        assert!(probe.due());
        probe.succeeded();
        for _ in 0..5 {
            assert!(probe.due());
        }
    }

    /// With no reading (failed or backed off) the displayed pause survives but
    /// the raw read-back stays unset, so the charge cap and the pause API see
    /// "not read" rather than a stale value.
    #[test]
    fn a_missed_probe_keeps_the_display_but_not_the_read_back() {
        let prev = InverterSnapshot {
            battery_pause_mode: 2,
            battery_pause_slot: crate::inverter::model::ScheduleSlot {
                enabled: true,
                start_hour: 1,
                end_hour: 5,
                ..Default::default()
            },
            battery_pause_mode_raw: Some(2),
            battery_pause_registers_observed_at: Some(10),
            timestamp: 10,
            ..Default::default()
        };
        let mut next = InverterSnapshot {
            timestamp: 20,
            ..Default::default()
        };
        carry_forward_pause_display(&mut next, &prev);
        assert_eq!(next.battery_pause_mode, 2);
        assert!(next.battery_pause_slot.enabled);
        assert_eq!(next.battery_pause_mode_raw, None);
        assert_eq!(next.battery_pause_registers_observed_at, None);
    }

    #[test]
    fn hv_stack_probe_remains_retryable_after_empty_attempt() {
        assert!(
            !hv_probe_completed(&[]),
            "an empty transient probe must not permanently disable HV discovery"
        );
        assert!(should_probe_hv_stacks(
            Some(DeviceType::HybridHvGen3),
            false,
            false,
            0,
        ));
        assert!(!should_probe_hv_stacks(
            Some(DeviceType::HybridHvGen3),
            false,
            true,
            HV_PROBE_RETRY_INTERVAL_CYCLES - 1,
        ));
        assert!(should_probe_hv_stacks(
            Some(DeviceType::HybridHvGen3),
            false,
            true,
            HV_PROBE_RETRY_INTERVAL_CYCLES,
        ));
        assert!(!should_probe_hv_stacks(
            Some(DeviceType::HybridHvGen3),
            true,
            true,
            HV_PROBE_RETRY_INTERVAL_CYCLES,
        ));
    }

    #[test]
    fn hv_bcu_probe_caps_corrupt_bms_count_to_supported_address_range() {
        let offsets = hv_bcu_probe_offsets(u16::MAX);

        assert_eq!(offsets.len(), HV_MAX_BCU_COUNT as usize);
        assert_eq!(offsets.first(), Some(&0));
        assert_eq!(offsets.last(), Some(&(HV_MAX_BCU_COUNT as u8 - 1)));
    }

    #[test]
    fn hv_bcu_probe_stops_after_three_missing_stacks() {
        assert!(!hv_bcu_probe_should_stop(2));
        assert!(hv_bcu_probe_should_stop(3));
    }

    #[test]
    fn external_meter_probe_skips_unknown_device() {
        assert!(!external_meters_possible(None));
    }

    #[test]
    fn external_meter_merge_preserves_decoder_meters_and_failed_reads() {
        let decoded = vec![meter(0, -1200), meter(9, 300)];
        let mut cached_external = std::collections::BTreeMap::new();
        cached_external.insert(1, meter(1, 4200));

        let first = merge_external_meters(decoded.clone(), &[1], &cached_external);
        assert_eq!(
            first.iter().map(|meter| meter.address).collect::<Vec<_>>(),
            vec![0, 9, 1]
        );
        assert_eq!(
            first
                .iter()
                .find(|meter| meter.address == 1)
                .unwrap()
                .p_active_total,
            4200
        );

        // The next poll's external read failed, so it has no fresh value. The
        // cached external meter must still be merged without dropping the
        // decoder-produced entries or duplicating address 1.
        let after_failed_read = merge_external_meters(decoded, &[1], &cached_external);
        assert_eq!(
            after_failed_read
                .iter()
                .map(|meter| meter.address)
                .collect::<Vec<_>>(),
            vec![0, 9, 1]
        );
        assert_eq!(
            after_failed_read
                .iter()
                .filter(|meter| meter.address == 1)
                .count(),
            1
        );
        assert_eq!(
            after_failed_read
                .iter()
                .find(|meter| meter.address == 1)
                .unwrap()
                .p_active_total,
            4200
        );
    }

    #[test]
    fn external_meter_cache_is_evicted_after_repeated_failures() {
        let mut cached = std::collections::BTreeMap::new();
        cached.insert(1, meter(1, 4200));
        let mut failures = std::collections::BTreeMap::new();

        for _ in 0..METER_MAX_RETRIES {
            record_external_meter_failure(&mut failures, &mut cached, 1);
        }

        assert!(!cached.contains_key(&1));
        assert_eq!(failures.get(&1), Some(&METER_MAX_RETRIES));
        assert!(merge_external_meters(Vec::new(), &[1], &cached).is_empty());
    }

    #[test]
    fn timed_export_boundary_uses_fast_confirmation_poll() {
        assert_eq!(next_poll_delay_secs(60, true), 2);
        assert_eq!(next_poll_delay_secs(1, true), 1);
        assert_eq!(next_poll_delay_secs(60, false), 60);
    }

    #[test]
    fn connection_state_serde() {
        let cs = ConnectionState::Connected;
        let json = serde_json::to_string(&cs).unwrap();
        assert!(json.contains("connected"));
    }

    #[test]
    fn poll_message_snapshot_roundtrip() {
        let snap = InverterSnapshot::default();
        let msg = PollMessage::Snapshot(Box::new(snap));
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"type\":\"snapshot\""));
        let de: PollMessage = serde_json::from_str(&json).unwrap();
        assert!(matches!(de, PollMessage::Snapshot(s) if s.timestamp == 0));
    }

    #[test]
    fn poll_message_connection_roundtrip() {
        let msg = PollMessage::Connection {
            state: ConnectionState::Reconnecting,
            host: "192.168.1.100".to_string(),
            connected_since_epoch_ms: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"type\":\"connection\""));
        // When None, the field should be skipped.
        assert!(!json.contains("connected_since_epoch_ms"));
        let de: PollMessage = serde_json::from_str(&json).unwrap();
        assert!(
            matches!(de, PollMessage::Connection { state: ConnectionState::Reconnecting, ref host, connected_since_epoch_ms } if host == "192.168.1.100" && connected_since_epoch_ms.is_none())
        );
    }

    #[test]
    fn poll_message_connection_with_since() {
        let msg = PollMessage::Connection {
            state: ConnectionState::Connected,
            host: "10.0.0.5".to_string(),
            connected_since_epoch_ms: Some(1_700_000_000_000u64),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("connected_since_epoch_ms"));
        assert!(json.contains("1700000000000"));
        let de: PollMessage = serde_json::from_str(&json).unwrap();
        assert!(
            matches!(de, PollMessage::Connection { state: ConnectionState::Connected, ref host, connected_since_epoch_ms: Some(ts) } if host == "10.0.0.5" && ts == 1_700_000_000_000u64)
        );
    }

    #[test]
    fn poll_message_connection_backward_compat() {
        // Old-format JSON without connected_since_epoch_ms must still deserialize.
        let json = r#"{"type":"connection","state":"disconnected","host":"192.168.1.1"}"#;
        let de: PollMessage = serde_json::from_str(json).unwrap();
        assert!(
            matches!(de, PollMessage::Connection { state: ConnectionState::Disconnected, ref host, connected_since_epoch_ms } if host == "192.168.1.1" && connected_since_epoch_ms.is_none())
        );
    }

    #[test]
    fn app_state_latest_snapshot_starts_none() {
        crate::test_util::with_isolated_config_dir(|| {
            let state = Arc::new(AppState::new());
            let snapshot = state.latest_snapshot.blocking_lock();
            assert!(snapshot.is_none());
        });
    }

    #[test]
    fn app_state_connection_starts_disconnected() {
        crate::test_util::with_isolated_config_dir(|| {
            let state = Arc::new(AppState::new());
            let cs = state.connection_state.blocking_lock();
            assert_eq!(*cs, ConnectionState::Disconnected);
        });
    }

    #[test]
    fn app_state_connected_since_starts_none() {
        crate::test_util::with_isolated_config_dir(|| {
            let state = Arc::new(AppState::new());
            let cs = state.connected_since.lock().unwrap();
            assert!(cs.is_none());
        });
    }

    #[test]
    fn app_state_connect_failures_starts_zero() {
        crate::test_util::with_isolated_config_dir(|| {
            let state = Arc::new(AppState::new());
            assert_eq!(
                state
                    .connect_failures
                    .load(std::sync::atomic::Ordering::Relaxed),
                0
            );
        });
    }

    #[test]
    fn restoration_identity_allows_same_serial_family_refinement() {
        assert!(force_baseline_identity_matches(
            DeviceType::Gen3Hybrid,
            "HEM-TEST-001",
            DeviceType::Gen2Hybrid,
            "HEM-TEST-001",
        ));
        assert!(force_baseline_belongs_to_other_inverter(
            Some(&InverterSnapshot {
                device_type: DeviceType::ThreePhase,
                inverter_serial: "HEM-TEST-001".into(),
                ..Default::default()
            }),
            DeviceType::Gen2Hybrid,
            "HEM-TEST-001",
        ));
    }

    #[test]
    fn legacy_force_baseline_never_confirms_without_explicit_migration() {
        assert!(!force_baseline_identity_matches(
            DeviceType::Gen2Hybrid,
            "HEM-TEST-001",
            DeviceType::Unknown(0),
            "",
        ));
        assert!(!force_baseline_identity_matches(
            DeviceType::Unknown(0),
            "",
            DeviceType::Unknown(0),
            "",
        ));
        assert!(!force_baseline_belongs_to_other_inverter(
            Some(&InverterSnapshot {
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "HEM-TEST-001".into(),
                ..Default::default()
            }),
            DeviceType::Unknown(0),
            "",
        ));
    }

    #[tokio::test]
    async fn reconnect_drops_queued_commands_and_releases_ownership() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let command_id = match state
                .command_ledger
                .reserve_start(
                    "fp",
                    "force_charge",
                    30,
                    "reconnect-test-key",
                    1_700_000_000_000,
                )
                .unwrap()
            {
                crate::server::external_commands::Reservation::Accepted { command_id } => {
                    command_id
                }
                other => panic!("expected accepted reservation, got {other:?}"),
            };
            state
                .command_ledger
                .mark_state(&command_id, "queued")
                .unwrap();
            state.pending_writes.lock().await.push(PendingWriteBatch {
                command_id: Some(command_id.clone()),
                writes: vec![crate::inverter::encoder::RegisterWrite {
                    address: 96,
                    value: 1,
                }],
                completion: None,
                policy: WriteBatchPolicy::FailFast,
                owner: Some(DischargeControlOwner::ManualForce),
            });

            drop_pending_writes_for_reconnect(&state).await;

            assert!(state.pending_writes.lock().await.is_empty());
            let record = state.command_ledger.get(&command_id).unwrap().unwrap();
            assert_eq!(record.state, "failed");
            assert!(state.command_ledger.active_recoveries().unwrap().is_empty());
        })
        .await;
    }

    #[test]
    fn app_state_connected_since_set_and_clear() {
        crate::test_util::with_isolated_config_dir(|| {
            let state = Arc::new(AppState::new());
            // Set connected_since
            *state.connected_since.lock().unwrap() = Some(std::time::SystemTime::now());
            assert!(state.connected_since.lock().unwrap().is_some());
            // Clear it
            *state.connected_since.lock().unwrap() = None;
            assert!(state.connected_since.lock().unwrap().is_none());
        });
    }

    #[test]
    fn app_state_connect_failures_increment_and_reset() {
        crate::test_util::with_isolated_config_dir(|| {
            let state = Arc::new(AppState::new());
            assert_eq!(
                state
                    .connect_failures
                    .load(std::sync::atomic::Ordering::Relaxed),
                0
            );
            state
                .connect_failures
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(
                state
                    .connect_failures
                    .load(std::sync::atomic::Ordering::Relaxed),
                1
            );
            state
                .connect_failures
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(
                state
                    .connect_failures
                    .load(std::sync::atomic::Ordering::Relaxed),
                2
            );
            state
                .connect_failures
                .store(0, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(
                state
                    .connect_failures
                    .load(std::sync::atomic::Ordering::Relaxed),
                0
            );
        });
    }

    // -----------------------------------------------------------------
    // Lock-ordering concurrency test
    // -----------------------------------------------------------------

    /// Verify that the real concurrent access pattern (hold `tokio::sync::Mutex`
    /// guard, acquire `parking_lot::Mutex` guard while holding it, drop the
    /// `parking_lot` guard, then `.await`) does not deadlock.
    ///
    /// This exercises the documented invariant from the module doc:
    /// `parking_lot::Mutex` MAY be acquired inside a `tokio::sync::Mutex`
    /// guard, but MUST NOT be held across an `.await`.
    ///
    /// The test spawns two concurrent tasks that emulate the real access
    /// pattern found in `ws.rs` and `api.rs`: each task repeatedly locks
    /// `settings` (tokio), then within the scope locks `connected_clients`
    /// (parking_lot), does a brief read+write, drops the parking_lot guard,
    /// then .awaits something (simulated yield). A `tokio::time::timeout`
    /// catches any deadlock introduced by violating the invariant.
    #[tokio::test]
    async fn app_state_concurrent_tokio_and_parking_lot_mutex_no_deadlock() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());

            let mut handles = Vec::new();

            for _i in 0..4 {
                let s = state.clone();
                handles.push(tokio::spawn(async move {
                    for _ in 0..100 {
                        // Real access pattern from ws.rs / api.rs:
                        // 1. Lock a tokio::sync::Mutex field.
                        let _settings = s.settings.lock().await;

                        // 2. Within the tokio guard scope, acquire the
                        //    parking_lot::Mutex. Do synchronous work.
                        {
                            let mut clients = s.connected_clients.lock();
                            let addr: std::net::SocketAddr = "127.0.0.1:6000".parse().unwrap();
                            let cid = clients.add(addr);
                            clients.remove(cid);
                        } // parking_lot guard dropped HERE, before any .await.

                        // 3. Also lock another tokio Mutex.
                        {
                            let cs = s.connection_state.lock().await;
                            drop(cs);
                        }

                        // 4. Yield — if a parking_lot guard were held across
                        //    this point, the executor thread would block.
                        tokio::task::yield_now().await;

                        drop(_settings); // tokio guard dropped
                    }
                }));
            }

            let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                for h in handles {
                    h.await.expect("task panicked");
                }
            })
            .await;

            assert!(
                result.is_ok(),
                "concurrent tokio + parking_lot mutex access deadlocked (timeout)"
            );
        })
        .await;
    }

    // -----------------------------------------------------------------------
    // drain_write_batches: the poll-loop write-drain logic (issue #245).
    //
    // These run the REAL drain against a mock TCP server — they do NOT inject
    // the outcome the way the api.rs pause/unpause helpers do, so they cover
    // the capture (first failing register), completion-channel signalling,
    // fire-and-forget batches, and the trailing-sleep skip.
    //
    // The inter-write gap is shrunk to 1 ms via `drain_write_batches_with_gap`
    // so the happy-path tests are instant; only the failure tests are slow,
    // because a rejected write genuinely retries 5× (RETRY_DELAY 500 ms) inside
    // `write_register` before surfacing — that cost is inherent and realistic.
    // The mock server replies from a fixed list, cycling with `idx % len`, so
    // mixed ack/exception sequences spell out every response explicitly.
    // -----------------------------------------------------------------------

    /// Build a GivEnergy-wrapped FC6 write-ack frame (echo of the request):
    /// serial(10) + register(2) + value(2), wrapped by `encode_frame`.
    fn write_ack_frame(register: u16, value: u16) -> Vec<u8> {
        let mut payload = Vec::with_capacity(14);
        payload.extend_from_slice(b"TEST123456");
        payload.extend_from_slice(&register.to_be_bytes());
        payload.extend_from_slice(&value.to_be_bytes());
        crate::modbus::framer::encode_frame("TEST123456", 0x11, 0x06, &payload)
    }

    #[test]
    fn take_pending_writes_caps_drain_at_max_batches_per_cycle() {
        use super::{take_pending_writes, MAX_WRITE_BATCHES_PER_CYCLE};
        use crate::inverter::encoder::RegisterWrite;

        // Queue MORE batches than the cap, tagged by address so we can check
        // which ones were taken. Completion channels stay intact for the
        // untaken batches (callers just wait longer).
        let make = |addr| PendingWriteBatch {
            command_id: None,
            writes: vec![RegisterWrite {
                address: addr,
                value: 1,
            }],
            completion: None,
            policy: Default::default(),
            owner: None,
        };
        let mut queue: Vec<PendingWriteBatch> = (0..MAX_WRITE_BATCHES_PER_CYCLE + 5)
            .map(|i| make(i as u16))
            .collect();

        let taken = take_pending_writes(&mut queue, MAX_WRITE_BATCHES_PER_CYCLE);

        assert_eq!(
            taken.len(),
            MAX_WRITE_BATCHES_PER_CYCLE,
            "one poll-cycle drain must take only the capped number of batches"
        );
        assert_eq!(
            queue.len(),
            5,
            "remainder must stay queued for later cycles"
        );
        // Oldest-first: the taken batches must be the first N queued.
        assert_eq!(taken[0].writes[0].address, 0);
        assert_eq!(
            taken[MAX_WRITE_BATCHES_PER_CYCLE - 1].writes[0].address,
            (MAX_WRITE_BATCHES_PER_CYCLE - 1) as u16
        );
        // And the queue now holds the newest batches in order.
        assert_eq!(
            queue[0].writes[0].address,
            MAX_WRITE_BATCHES_PER_CYCLE as u16
        );
        assert_eq!(
            queue[4].writes[0].address,
            (MAX_WRITE_BATCHES_PER_CYCLE + 4) as u16
        );

        // Draining repeatedly empties the queue without losing batches.
        let mut total = taken.len();
        while !queue.is_empty() {
            total += take_pending_writes(&mut queue, MAX_WRITE_BATCHES_PER_CYCLE).len();
        }
        assert_eq!(total, MAX_WRITE_BATCHES_PER_CYCLE + 5);
    }

    #[test]
    fn take_pending_writes_returns_all_when_at_or_below_cap() {
        use super::{take_pending_writes, MAX_WRITE_BATCHES_PER_CYCLE};
        use crate::inverter::encoder::RegisterWrite;

        let make = |addr| PendingWriteBatch {
            command_id: None,
            writes: vec![RegisterWrite {
                address: addr,
                value: 1,
            }],
            completion: None,
            policy: Default::default(),
            owner: None,
        };
        // Exactly at the cap (boundary) and below it: everything is taken,
        // matching the old drain-everything behaviour for small queues.
        for n in [0, 1, MAX_WRITE_BATCHES_PER_CYCLE] {
            let mut queue: Vec<PendingWriteBatch> = (0..n).map(|i| make(i as u16)).collect();
            let taken = take_pending_writes(&mut queue, MAX_WRITE_BATCHES_PER_CYCLE);
            assert_eq!(taken.len(), n, "queue of {n} batches should drain fully");
            assert!(queue.is_empty());
        }
    }

    #[test]
    fn drain_cap_lifts_only_for_fast_responders() {
        // Real dongles keep the starvation-bounding per-cycle cap; the E2E
        // simulator (pacing below FAST_DRAIN_PACING_MS) drains its whole
        // queue in one cycle instead of metering it across poll intervals.
        assert_eq!(
            super::drain_cap_for(Duration::from_millis(1500)),
            MAX_WRITE_BATCHES_PER_CYCLE
        );
        assert_eq!(
            super::drain_cap_for(Duration::from_millis(500)),
            MAX_WRITE_BATCHES_PER_CYCLE
        );
        assert_eq!(super::drain_cap_for(Duration::from_millis(25)), usize::MAX);
    }

    #[test]
    fn take_pending_writes_for_owner_applies_cap_after_ownership_filter() {
        use super::{take_pending_writes_for_owner, PendingWriteBatch};
        use crate::inverter::encoder::RegisterWrite;
        use crate::inverter::state_machines::DischargeControlOwner;

        let make = |address, owner| PendingWriteBatch {
            command_id: None,
            writes: vec![RegisterWrite { address, value: 1 }],
            completion: None,
            policy: Default::default(),
            owner,
        };

        // The active Timed Export owner must keep the Agile batches queued,
        // while unowned work and Timed Export work remain eligible. The cap
        // applies to those eligible batches, not to the raw queue positions;
        // otherwise the lower-priority batch at address 1 would consume a
        // slot and delay address 3 unnecessarily.
        let mut queue = vec![
            make(1, Some(DischargeControlOwner::Agile)),
            make(2, None),
            make(3, Some(DischargeControlOwner::TimedExport)),
            make(4, None),
            make(5, Some(DischargeControlOwner::TimedExport)),
            make(6, Some(DischargeControlOwner::Agile)),
        ];

        let (taken, winner) =
            take_pending_writes_for_owner(&mut queue, 2, Some(DischargeControlOwner::TimedExport));

        assert_eq!(winner, Some(DischargeControlOwner::TimedExport));
        assert_eq!(
            taken
                .iter()
                .map(|batch| batch.writes[0].address)
                .collect::<Vec<_>>(),
            vec![2, 3],
            "eligible batches should be taken oldest-first up to the cap"
        );
        assert_eq!(
            queue
                .iter()
                .map(|batch| batch.writes[0].address)
                .collect::<Vec<_>>(),
            vec![1, 4, 5, 6],
            "lower-priority batches and eligible overflow must remain queued"
        );

        // A later cycle can drain the remaining eligible work once the cap is
        // applied again, without releasing the deferred Agile batches.
        let (taken, winner) =
            take_pending_writes_for_owner(&mut queue, 2, Some(DischargeControlOwner::TimedExport));
        assert_eq!(winner, Some(DischargeControlOwner::TimedExport));
        assert_eq!(
            taken
                .iter()
                .map(|batch| batch.writes[0].address)
                .collect::<Vec<_>>(),
            vec![4, 5]
        );
        assert_eq!(
            queue
                .iter()
                .map(|batch| batch.writes[0].address)
                .collect::<Vec<_>>(),
            vec![1, 6]
        );
    }

    #[test]
    fn timed_export_machine_write_gate_admits_repair_under_managed_schedule() {
        // The managed schedule is live and the readback claims ManualMode
        // (Timed Demand shape): the machine's repair writes must be emitted,
        // not silently discarded by the arbiter request.
        let mut arbiter = DischargeControlArbiter::default();
        arbiter.request(DischargeControlOwner::ManualMode);
        assert!(timed_export_machine_may_write(&mut arbiter, true));

        // Without a live managed schedule the manual claim wins and the
        // writes stay suppressed.
        let mut arbiter = DischargeControlArbiter::default();
        arbiter.request(DischargeControlOwner::ManualMode);
        assert!(!timed_export_machine_may_write(&mut arbiter, false));

        // Unclaimed cycle: the plain request admits and claims TimedExport.
        let mut arbiter = DischargeControlArbiter::default();
        assert!(timed_export_machine_may_write(&mut arbiter, false));
        assert_eq!(
            arbiter.selected_owner(),
            Some(DischargeControlOwner::TimedExport)
        );

        // A higher-priority claim still refuses the writes even when the
        // schedule is managed.
        let mut arbiter = DischargeControlArbiter::default();
        arbiter.request(DischargeControlOwner::ManualForce);
        assert!(!timed_export_machine_may_write(&mut arbiter, true));
    }

    #[test]
    fn timed_export_machine_gate_lets_the_reconciler_repair_a_timed_demand_shape() {
        // CODE_REVIEW.md finding class: with the managed schedule enabled,
        // re-arming firmware outside a window leaves HR27=1 + discharge-enable
        // set — a shape the pre-read arbiter claims as ManualMode (Timed
        // Demand). The reconciler must still run or the export-armed
        // registers are never repaired and the re-arm detector never
        // classifies.
        let mut arbiter = DischargeControlArbiter::default();
        arbiter.request(DischargeControlOwner::ManualMode);
        assert!(timed_export_machine_allowed(arbiter, true));

        // Without a live managed schedule the manual claim is genuine and
        // the machine must stay out.
        let mut arbiter = DischargeControlArbiter::default();
        arbiter.request(DischargeControlOwner::ManualMode);
        assert!(!timed_export_machine_allowed(arbiter, false));
    }

    #[test]
    fn timed_export_machine_gate_still_defers_to_higher_owners() {
        // Force actions, pauses, and safety limiters outrank the reconciler
        // even while the managed schedule is enabled (issue #289 pause
        // precedence).
        for claim in [
            DischargeControlOwner::ManualForce,
            DischargeControlOwner::ExplicitPause,
            DischargeControlOwner::Safety,
        ] {
            let mut arbiter = DischargeControlArbiter::default();
            arbiter.request(claim);
            assert!(
                !timed_export_machine_allowed(arbiter, true),
                "{claim:?} must skip the Timed Export machine"
            );
        }

        // No claim: the machine runs.
        assert!(timed_export_machine_allowed(
            DischargeControlArbiter::default(),
            false
        ));
    }

    #[test]
    fn take_pending_writes_for_owner_defers_lower_priority_batches() {
        use super::{take_pending_writes_for_owner, PendingWriteBatch};
        use crate::inverter::encoder::RegisterWrite;
        use crate::inverter::state_machines::DischargeControlOwner;

        let make = |address, owner| PendingWriteBatch {
            command_id: None,
            writes: vec![RegisterWrite { address, value: 1 }],
            completion: None,
            policy: Default::default(),
            owner,
        };
        let mut queue = vec![
            make(1, Some(DischargeControlOwner::Agile)),
            make(2, None),
            make(3, Some(DischargeControlOwner::TimedExport)),
        ];

        let (taken, winner) = take_pending_writes_for_owner(&mut queue, 8, None);

        assert_eq!(winner, Some(DischargeControlOwner::TimedExport));
        assert_eq!(
            taken
                .iter()
                .map(|batch| batch.writes[0].address)
                .collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].writes[0].address, 1);
    }

    // ---- Manual commands during a dispatch hold (issue #431) ----

    #[test]
    fn force_charge_queued_during_a_dispatch_hold_runs_at_once() {
        // #431: three Force Charge presses during a dispatch all waited for
        // the hold to end, then ran back to back with their old windows.
        use super::{take_pending_writes_for_owner, PendingWriteBatch};
        use crate::inverter::encoder::RegisterWrite;
        use crate::inverter::state_machines::DischargeControlOwner;

        let mut queue = vec![PendingWriteBatch {
            command_id: None,
            writes: vec![RegisterWrite {
                address: 96,
                value: 1,
            }],
            completion: None,
            policy: Default::default(),
            owner: Some(DischargeControlOwner::ManualForce),
        }];
        let (taken, winner) =
            take_pending_writes_for_owner(&mut queue, 8, Some(DischargeControlOwner::DispatchHold));
        assert_eq!(winner, Some(DischargeControlOwner::ManualForce));
        assert_eq!(taken.len(), 1);
        assert!(queue.is_empty());
    }

    #[test]
    fn the_dispatch_hold_still_defers_automations_and_mode_changes() {
        use super::{take_pending_writes_for_owner, PendingWriteBatch};
        use crate::inverter::encoder::RegisterWrite;
        use crate::inverter::state_machines::DischargeControlOwner;

        for owner in [
            DischargeControlOwner::Agile,
            DischargeControlOwner::TimedCharge,
            DischargeControlOwner::TimedExport,
            DischargeControlOwner::ManualMode,
            DischargeControlOwner::ExplicitPause,
        ] {
            let mut queue = vec![PendingWriteBatch {
                command_id: None,
                writes: vec![RegisterWrite {
                    address: 27,
                    value: 0,
                }],
                completion: None,
                policy: Default::default(),
                owner: Some(owner),
            }];
            let (taken, winner) = take_pending_writes_for_owner(
                &mut queue,
                8,
                Some(DischargeControlOwner::DispatchHold),
            );
            assert_eq!(
                winner,
                Some(DischargeControlOwner::DispatchHold),
                "{owner:?}"
            );
            assert!(taken.is_empty(), "{owner:?}");
            assert_eq!(queue.len(), 1, "{owner:?}");
        }
    }

    #[tokio::test]
    async fn writes_drained_during_a_top_up_go_into_its_saved_baseline() {
        // Issue #434: a charge slot the user saves mid top-up is what the
        // restore puts back, and that survives a restart.
        use crate::inverter::dispatch_charge::{DispatchChargePhase, DispatchChargeRun};
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let mut snap = InverterSnapshot {
                inverter_serial: "SN1".to_string(),
                ..Default::default()
            };
            snap.charge_slots[0].enabled = false;
            let revert =
                crate::server::api::force_charge_revert_from_snapshot(&snap, snap.device_type)
                    .unwrap();
            state.dispatch_charge.lock().await.run = Some(DispatchChargeRun {
                phase: DispatchChargePhase::Charging,
                revert,
                target_soc: 100,
                writes: Vec::new(),
                dispatch_end: chrono::Utc::now(),
                skew_minutes: 0,
                last_sent: 0,
                unconfirmed: 0,
                restore_started: None,
            });
            super::absorb_into_dispatch_charge(
                &state,
                &[
                    RegisterWrite {
                        address: crate::modbus::registers::HR_CHARGE_SLOT_1_START,
                        value: 2330,
                    },
                    RegisterWrite {
                        address: crate::modbus::registers::HR_CHARGE_SLOT_1_END,
                        value: 530,
                    },
                ],
            )
            .await;
            let saved = crate::settings::Settings::load()
                .dispatch_charge_run
                .unwrap();
            assert_eq!(saved.revert.charge_slot_1_start, Some((23, 30)));
            assert_eq!(saved.revert.charge_slot_1_end, Some((5, 30)));

            // Without a run, nothing is saved.
            state.dispatch_charge.lock().await.run = None;
            crate::settings::Settings::update(|s| s.dispatch_charge_run = None).unwrap();
            super::absorb_into_dispatch_charge(
                &state,
                &[RegisterWrite {
                    address: crate::modbus::registers::HR_CHARGE_SLOT_1_START,
                    value: 100,
                }],
            )
            .await;
            assert!(crate::settings::Settings::load()
                .dispatch_charge_run
                .is_none());
        })
        .await;
    }

    /// A lowered Spread Charge run for the tests below: raw 50 baseline,
    /// raw 20 lowered, saved to settings.json as the poll loop would.
    async fn lowered_plan_rate_run(state: &Arc<AppState>) {
        let snap = InverterSnapshot {
            inverter_serial: "SN1".to_string(),
            device_type: DeviceType::Gen3Hybrid,
            charge_rate: 50,
            ..Default::default()
        };
        let run = crate::inverter::plan_rate::start(
            &snap,
            20,
            chrono::Utc::now() + chrono::Duration::hours(3),
        )
        .unwrap();
        crate::inverter::plan_rate::persist_run(Some(run.clone()))
            .await
            .unwrap();
        state.plan_rate.lock().await.run = Some(run);
    }

    fn rate_write(value: u16) -> RegisterWrite {
        RegisterWrite {
            address: crate::modbus::registers::HR_BATTERY_CHARGE_LIMIT,
            value,
        }
    }

    #[tokio::test]
    async fn a_charge_limit_the_user_sets_during_a_spread_ends_the_run_without_a_restore() {
        // Issue #508: their value wins, and the cleared run is on disk so a
        // restart doesn't put the old limit back over it.
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            lowered_plan_rate_run(&state).await;
            super::absorb_into_plan_rate(&state, &[rate_write(35)]).await;
            assert!(state.plan_rate.lock().await.run.is_none());
            assert!(crate::settings::Settings::load()
                .plan_charge_rate_run
                .is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn hems_own_lowered_write_and_unrelated_writes_leave_the_run_alone() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            lowered_plan_rate_run(&state).await;
            let unrelated = RegisterWrite {
                address: crate::modbus::registers::HR_BATTERY_SOC_RESERVE,
                value: 10,
            };
            super::absorb_into_plan_rate(&state, &[rate_write(20), unrelated]).await;
            assert!(state.plan_rate.lock().await.run.is_some());
            assert!(crate::settings::Settings::load()
                .plan_charge_rate_run
                .is_some());
        })
        .await;
    }

    #[tokio::test]
    async fn after_shutdown_has_queued_the_restore_its_own_write_does_not_clear_the_run() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            lowered_plan_rate_run(&state).await;
            state.plan_rate.lock().await.stopped = true;
            super::absorb_into_plan_rate(&state, &[rate_write(50), rate_write(35)]).await;
            assert!(state.plan_rate.lock().await.run.is_some());
        })
        .await;
    }

    /// Answer the next queued write batch as the poll loop would, returning
    /// its writes.
    async fn answer_next_batch(state: &Arc<AppState>) -> Vec<RegisterWrite> {
        loop {
            let batch = {
                let mut queue = state.pending_writes.lock().await;
                (!queue.is_empty()).then(|| queue.remove(0))
            };
            if let Some(batch) = batch {
                if let Some(done) = batch.completion {
                    let _ = done.send(crate::inverter::encoder::WriteOutcome::Ok);
                }
                return batch.writes;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn spread_charge_has_nothing_to_do_without_a_run_or_an_armed_window() {
        let state = Arc::new(AppState::new());
        let settings = crate::settings::Settings::default();
        assert!(!plan_rate_has_work(&state, &settings).await);
    }

    #[tokio::test]
    async fn turning_the_setting_off_clears_an_armed_window_but_not_a_lowered_run() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let mut settings = crate::settings::Settings {
                forecast_plan_spread_charge: true,
                ..Default::default()
            };
            state.plan_rate.lock().await.armed = Some(crate::inverter::plan_rate::ArmedSpread {
                window_start: chrono::Utc::now(),
                window_end: chrono::Utc::now() + chrono::Duration::hours(3),
                lowered_percent: 20,
                slot: (0, 0),
            });
            assert!(plan_rate_has_work(&state, &settings).await, "armed and on");
            settings.forecast_plan_spread_charge = false;
            assert!(!plan_rate_has_work(&state, &settings).await);
            assert!(state.plan_rate.lock().await.armed.is_none());

            lowered_plan_rate_run(&state).await;
            assert!(
                plan_rate_has_work(&state, &settings).await,
                "a lowered limit still goes back"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn the_limit_is_only_reported_as_held_while_it_is_lowered() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            assert_eq!(plan_charge_limit_back_at(&state).await, None);
            lowered_plan_rate_run(&state).await;
            let end = state
                .plan_rate
                .lock()
                .await
                .run
                .as_ref()
                .unwrap()
                .window_end;
            assert_eq!(
                plan_charge_limit_back_at(&state).await,
                Some(end.timestamp())
            );
            state.plan_rate.lock().await.run.as_mut().unwrap().phase =
                crate::inverter::plan_rate::PlanRatePhase::Restoring;
            assert_eq!(plan_charge_limit_back_at(&state).await, None);
        })
        .await;
    }

    #[tokio::test]
    async fn each_thing_that_needs_full_power_blocks_spread_charge() {
        let settings = crate::settings::Settings::default();
        let state = Arc::new(AppState::new());
        assert!(!plan_rate_blocked(&state, &settings, false).await);
        assert!(
            plan_rate_blocked(&state, &settings, true).await,
            "calibration"
        );

        *state.force_charge_restoration.lock().await = Some(ForceRestorationRequest {
            requested_at_ms: 0,
            device_type: DeviceType::Gen3Hybrid,
            inverter_serial: "SN1".to_string(),
            firmware_version: String::new(),
        });
        assert!(
            plan_rate_blocked(&state, &settings, false).await,
            "force charge"
        );

        let state = Arc::new(AppState::new());
        *state.load_limiter_state.lock().await = LoadLimiterState::Paused;
        assert!(
            plan_rate_blocked(&state, &settings, false).await,
            "load limiter"
        );

        let state = Arc::new(AppState::new());
        *state.temperature_limiter_state.lock().await = TemperatureLimiterState::Paused;
        assert!(
            plan_rate_blocked(&state, &settings, false).await,
            "temperature limiter"
        );

        let state = Arc::new(AppState::new());
        let mut adaptive = settings.clone();
        adaptive.adaptive_charge_enabled = true;
        assert!(
            plan_rate_blocked(&state, &adaptive, false).await,
            "Adaptive Charge"
        );
    }

    fn a_revert() -> ForceChargeRevert {
        let snap = InverterSnapshot {
            inverter_serial: "SN1".to_string(),
            device_type: DeviceType::Gen3Hybrid,
            charge_rate: 50,
            ..Default::default()
        };
        crate::server::api::force_charge_revert_from_snapshot(&snap, DeviceType::Gen3Hybrid)
            .expect("a revert for a snapshot with an identity")
    }

    #[tokio::test]
    async fn a_force_charge_or_a_running_top_up_blocks_spread_charge() {
        let settings = crate::settings::Settings::default();
        let state = Arc::new(AppState::new());
        *state.force_charge_revert.lock().await = Some(a_revert());
        assert!(
            plan_rate_blocked(&state, &settings, false).await,
            "force charge"
        );

        let state = Arc::new(AppState::new());
        state.dispatch_charge.lock().await.run =
            Some(crate::inverter::dispatch_charge::DispatchChargeRun {
                phase: crate::inverter::dispatch_charge::DispatchChargePhase::Charging,
                revert: a_revert(),
                target_soc: 100,
                writes: Vec::new(),
                dispatch_end: chrono::Utc::now() + chrono::Duration::hours(1),
                skew_minutes: 0,
                last_sent: 0,
                unconfirmed: 0,
                restore_started: None,
            });
        assert!(plan_rate_blocked(&state, &settings, false).await, "top-up");
    }

    #[tokio::test]
    async fn shutdown_puts_the_limit_back_and_clears_the_saved_run() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            lowered_plan_rate_run(&state).await;
            let (_, writes) = tokio::join!(
                crate::inverter::plan_rate::restore_on_shutdown(&state, Duration::from_secs(5)),
                answer_next_batch(&state),
            );
            assert_eq!(writes, vec![rate_write(50)]);
            let guard = state.plan_rate.lock().await;
            assert!(guard.run.is_none() && guard.stopped);
            assert!(crate::settings::Settings::load()
                .plan_charge_rate_run
                .is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn shutdown_with_an_unreachable_inverter_keeps_the_run_for_the_next_start() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            lowered_plan_rate_run(&state).await;
            // Nobody answers the queued restore.
            crate::inverter::plan_rate::restore_on_shutdown(&state, Duration::from_millis(50))
                .await;
            let guard = state.plan_rate.lock().await;
            assert!(
                guard.run.is_some() && guard.stopped,
                "nothing more is written"
            );
            assert!(crate::settings::Settings::load()
                .plan_charge_rate_run
                .is_some());
        })
        .await;
    }

    /// A winter burst at 14:10-14:40 on SN1, over the user's 23:30-05:30
    /// with the charge flag off, saved and on the inverter (issue #515).
    async fn burst_on_slot_one(state: &Arc<AppState>, slot_one: (u8, u8, u8, u8)) {
        let burst = crate::inverter::auto_winter::AutoWinterBurst {
            serial: "SN1".into(),
            baseline_start: 2330,
            baseline_end: 530,
            baseline_enable_charge: false,
            start: 1410,
            end: 1440,
            ends_at: chrono::Utc::now().timestamp() + 600,
            resends: 0,
            previous: None,
        };
        let mut snap = InverterSnapshot {
            inverter_serial: "SN1".into(),
            device_type: DeviceType::ACCoupled,
            enable_charge: true,
            ..Default::default()
        };
        snap.charge_slots[0] = crate::inverter::model::ScheduleSlot {
            enabled: true,
            start_hour: slot_one.0,
            start_minute: slot_one.1,
            end_hour: slot_one.2,
            end_minute: slot_one.3,
            ..Default::default()
        };
        *state.latest_snapshot.lock().await = Some(snap);
        let to_save = burst.clone();
        crate::settings::Settings::update_async(move |s| s.auto_winter_burst = Some(to_save))
            .await
            .unwrap();
        state.auto_winter_run.lock().await.burst = Some(burst);
    }

    #[tokio::test]
    async fn shutdown_puts_back_slot_one_a_winter_burst_borrowed() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            burst_on_slot_one(&state, (14, 10, 14, 40)).await;
            let (_, writes) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(
                    crate::inverter::auto_winter::restore_on_shutdown(
                        &state,
                        Duration::from_secs(5)
                    ),
                    answer_next_batch(&state),
                )
            })
            .await
            .expect("slot 1 is put back");
            let value = |address: u16| {
                writes
                    .iter()
                    .find(|w| w.address == address)
                    .map(|w| w.value)
            };
            assert_eq!(
                value(crate::modbus::registers::HR_CHARGE_SLOT_1_START),
                Some(2330)
            );
            assert_eq!(
                value(crate::modbus::registers::HR_CHARGE_SLOT_1_END),
                Some(530)
            );
            assert_eq!(value(crate::modbus::registers::HR_ENABLE_CHARGE), Some(0));
            let run = state.auto_winter_run.lock().await;
            assert!(run.burst.is_none() && run.stopped);
            assert!(crate::settings::Settings::load()
                .auto_winter_burst
                .is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn shutdown_with_the_inverter_away_keeps_the_burst_for_the_next_start() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            burst_on_slot_one(&state, (14, 10, 14, 40)).await;
            // Nobody answers the queued restore.
            crate::inverter::auto_winter::restore_on_shutdown(&state, Duration::from_millis(50))
                .await;
            let run = state.auto_winter_run.lock().await;
            assert!(
                run.burst.is_some() && run.stopped,
                "nothing more is written"
            );
            assert!(crate::settings::Settings::load()
                .auto_winter_burst
                .is_some());
        })
        .await;
    }

    #[tokio::test]
    async fn shutdown_leaves_a_slot_one_someone_else_changed_alone() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            burst_on_slot_one(&state, (1, 0, 2, 0)).await;
            crate::inverter::auto_winter::restore_on_shutdown(&state, Duration::from_millis(50))
                .await;
            assert!(state.pending_writes.lock().await.is_empty());
            assert!(state.auto_winter_run.lock().await.stopped);
        })
        .await;
    }

    #[tokio::test]
    async fn shutdown_with_no_burst_only_stops_auto_winter() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            crate::inverter::auto_winter::restore_on_shutdown(&state, Duration::from_millis(50))
                .await;
            assert!(state.auto_winter_run.lock().await.stopped);
            assert!(state.pending_writes.lock().await.is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn shutdown_with_no_run_only_stops_the_loop() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            crate::inverter::plan_rate::restore_on_shutdown(&state, Duration::from_millis(50))
                .await;
            assert!(state.plan_rate.lock().await.stopped);
            assert!(state.pending_writes.lock().await.is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn a_poll_clearing_the_run_and_an_api_save_do_not_lose_each_others_changes() {
        // The race AGENTS.md asks for: the poll loop's write of the cleared
        // run against a settings save from the API. Both must land.
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            lowered_plan_rate_run(&state).await;
            crate::settings::Settings::update(|s| s.forecast_plan_spread_charge = true).unwrap();
            let poll = {
                let state = state.clone();
                tokio::spawn(async move {
                    super::absorb_into_plan_rate(&state, &[rate_write(35)]).await;
                })
            };
            let api = tokio::spawn(async {
                crate::settings::Settings::update_async(|s| s.forecast_plan_spread_charge = false)
                    .await
                    .unwrap();
            });
            poll.await.unwrap();
            api.await.unwrap();
            let saved = crate::settings::Settings::load();
            assert!(saved.plan_charge_rate_run.is_none(), "the cleared run");
            assert!(!saved.forecast_plan_spread_charge, "the API's change");
        })
        .await;
    }

    #[tokio::test]
    async fn a_dispatch_hold_alone_owns_as_the_dispatch_hold_not_as_safety() {
        use crate::inverter::state_machines::DischargeControlOwner;
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            *state.dispatch_hold_state.lock().await = DispatchHoldState::Holding;
            assert_eq!(
                super::current_discharge_control_owner(&state).await,
                Some(DischargeControlOwner::DispatchHold)
            );

            // A limiter pausing as well keeps the whole pause at Safety.
            *state.load_limiter_state.lock().await = LoadLimiterState::Paused;
            assert_eq!(
                super::current_discharge_control_owner(&state).await,
                Some(DischargeControlOwner::Safety)
            );
        })
        .await;
    }

    #[test]
    fn pause_owner_is_safety_whenever_a_limiter_takes_part() {
        use super::pause_limiters_owner;
        use crate::inverter::state_machines::DischargeControlOwner;
        assert_eq!(
            pause_limiters_owner(false),
            DischargeControlOwner::DispatchHold
        );
        assert_eq!(pause_limiters_owner(true), DischargeControlOwner::Safety);
    }

    #[test]
    fn the_dashboard_pause_alone_claims_the_arbiter_as_an_explicit_pause() {
        // Phase 3: the user's own pause ranks as ExplicitPause, below Manual
        // Force and the hold; only a limiter makes the native batch Safety.
        use super::{arbitrate_pause_limiter_writes, DispatchHoldRetry};
        use crate::inverter::encoder::RegisterWrite;
        use crate::inverter::state_machines::{
            DischargeControlArbiter, DischargeControlOwner, NATIVE_MANUAL_PAUSE_LABEL,
        };

        let batch = || {
            vec![(
                NATIVE_MANUAL_PAUSE_LABEL,
                vec![RegisterWrite {
                    address: 318,
                    value: 2,
                }],
            )]
        };
        let none = DispatchHoldRetry::default;
        let mut arbiter = DischargeControlArbiter::default();
        let sent = arbitrate_pause_limiter_writes(
            &mut arbiter,
            batch(),
            false,
            (&mut none(), &none()),
            (&mut none(), &none()),
            (&mut None, &None),
        );
        assert_eq!(sent.len(), 1);
        assert_eq!(
            arbiter.selected_owner(),
            Some(DischargeControlOwner::ExplicitPause)
        );

        let mut arbiter = DischargeControlArbiter::default();
        arbiter.request(DischargeControlOwner::ManualForce);
        let sent = arbitrate_pause_limiter_writes(
            &mut arbiter,
            batch(),
            false,
            (&mut none(), &none()),
            (&mut none(), &none()),
            (&mut None, &None),
        );
        assert!(sent.is_empty(), "Manual Force outranks the user's pause");

        let mut arbiter = DischargeControlArbiter::default();
        arbitrate_pause_limiter_writes(
            &mut arbiter,
            batch(),
            true,
            (&mut none(), &none()),
            (&mut none(), &none()),
            (&mut None, &None),
        );
        assert_eq!(
            arbiter.selected_owner(),
            Some(DischargeControlOwner::Safety)
        );
    }

    #[test]
    fn the_previews_claim_lets_the_dashboard_pause_through() {
        // e2e, 10 Dec: the preview claimed Safety for the Pause's own batch
        // and the real arbitration (ExplicitPause) lost to it every poll, so
        // the native Pause never reached the inverter.
        use crate::inverter::state_machines::{NATIVE_CHARGE_CAP_LABEL, NATIVE_MANUAL_PAUSE_LABEL};
        let write = || {
            vec![RegisterWrite {
                address: 318,
                value: 2,
            }]
        };
        let none = DispatchHoldRetry::default;
        for batch in [
            vec![(NATIVE_MANUAL_PAUSE_LABEL, write())],
            vec![
                (NATIVE_CHARGE_CAP_LABEL, write()),
                (NATIVE_MANUAL_PAUSE_LABEL, write()),
            ],
        ] {
            let mut arbiter = DischargeControlArbiter::default();
            let preview: Vec<_> = batch
                .iter()
                .filter(|(label, _)| *label != NATIVE_CHARGE_CAP_LABEL)
                .cloned()
                .collect();
            arbiter.request(pause_writes_owner(&preview, false));
            let sent = arbitrate_pause_limiter_writes(
                &mut arbiter,
                batch.clone(),
                false,
                (&mut none(), &none()),
                (&mut none(), &none()),
                (&mut None, &None),
            );
            assert_eq!(sent.len(), batch.len(), "{batch:?}");
        }
    }

    #[test]
    fn a_native_pause_held_behind_force_leaves_no_record_behind() {
        // Code review (11 Dec, 3rd) #6: the record was saved and stamped as
        // HEM's pause though Force Discharge kept its writes from going out.
        // The limiters are Safety and outrank Force; the dashboard Pause and
        // the dispatch hold don't.
        use super::{arbitrate_pause_limiter_writes, DispatchHoldRetry};
        use crate::inverter::encoder::RegisterWrite;
        use crate::inverter::native_pause::{NativePauseHold, OWNER_DISCHARGE};
        use crate::inverter::state_machines::{
            DischargeControlArbiter, DischargeControlOwner, NATIVE_MANUAL_PAUSE_LABEL,
        };

        let started = NativePauseHold {
            inverter_serial: "AC-1".into(),
            device_type_code: String::new(),
            firmware_version: String::new(),
            prior_mode: 0,
            prior_start: 0,
            prior_end: 0,
            owners: OWNER_DISCHARGE,
            applied_mode: 2,
            applied_start: 0,
            applied_end: 0,
            mode_only: true,
            unreadable: false,
            dispatch_hold: false,
            discharge_held: true,
        };
        let none = DispatchHoldRetry::default;
        let write = |address| RegisterWrite { address, value: 2 };

        // Its HR 318 write is held: the record goes back to none.
        let mut arbiter = DischargeControlArbiter::default();
        arbiter.request(DischargeControlOwner::ManualForce);
        let mut record = Some(started.clone());
        let sent = arbitrate_pause_limiter_writes(
            &mut arbiter,
            vec![(NATIVE_MANUAL_PAUSE_LABEL, vec![write(318)])],
            false,
            (&mut none(), &none()),
            (&mut none(), &none()),
            (&mut record, &None),
        );
        assert!(sent.is_empty());
        assert_eq!(record, None);

        // A held reserve write never touched the record: it stands.
        let mut arbiter = DischargeControlArbiter::default();
        arbiter.request(DischargeControlOwner::Calibration);
        let mut record = Some(started.clone());
        arbitrate_pause_limiter_writes(
            &mut arbiter,
            vec![(super::DISPATCH_HOLD_LABEL, vec![write(110)])],
            false,
            (&mut none(), &none()),
            (&mut none(), &none()),
            (&mut record, &None),
        );
        assert_eq!(record, Some(started.clone()));

        // Sent: the record stands.
        let mut arbiter = DischargeControlArbiter::default();
        let mut record = Some(started.clone());
        let sent = arbitrate_pause_limiter_writes(
            &mut arbiter,
            vec![(NATIVE_MANUAL_PAUSE_LABEL, vec![write(318)])],
            false,
            (&mut none(), &none()),
            (&mut none(), &none()),
            (&mut record, &None),
        );
        assert_eq!(sent.len(), 1);
        assert_eq!(record, Some(started));
    }

    #[test]
    fn dispatch_pause_writes_dropped_for_force_charge_are_not_counted_as_attempts() {
        // While Force Charge outranks the hold, the hold's pause is never
        // sent, so it must not end up reported as refused by the inverter.
        use super::{arbitrate_pause_limiter_writes, DispatchHoldRetry};
        use crate::inverter::encoder::RegisterWrite;
        use crate::inverter::state_machines::{DischargeControlArbiter, DischargeControlOwner};

        let writes = vec![(
            "Dispatch hold",
            vec![RegisterWrite {
                address: 110,
                value: 100,
            }],
        )];
        let before = DispatchHoldRetry::default();
        let mut retry = DispatchHoldRetry {
            unconfirmed: 3,
            last_sent: Some(1_000),
            first_unconfirmed: Some(1_000),
            failing: true,
            notified: false,
            foreign_readings: 0,
            unread_since: None,
            restore_started: None,
            gave_up: None,
            gave_up_source: None,
        };
        let mut arbiter = DischargeControlArbiter::default();
        arbiter.request(DischargeControlOwner::ManualForce);
        let mut native_retry = DispatchHoldRetry {
            unconfirmed: 1,
            ..Default::default()
        };
        let native_before = DispatchHoldRetry::default();
        let sent = arbitrate_pause_limiter_writes(
            &mut arbiter,
            writes.clone(),
            false,
            (&mut retry, &before),
            (&mut native_retry, &native_before),
            (&mut None, &None),
        );
        assert!(sent.is_empty());
        assert_eq!(retry, before, "the dropped attempt is undone");
        assert_eq!(native_retry, native_before, "on the native record too");

        // With nothing outranking it, the writes go and the attempt stands.
        let mut arbiter = DischargeControlArbiter::default();
        let attempted = DispatchHoldRetry {
            unconfirmed: 1,
            last_sent: Some(1_000),
            ..Default::default()
        };
        let mut retry = attempted.clone();
        let mut native_retry = DispatchHoldRetry::default();
        let sent = arbitrate_pause_limiter_writes(
            &mut arbiter,
            writes,
            false,
            (&mut retry, &before),
            (&mut native_retry, &DispatchHoldRetry::default()),
            (&mut None, &None),
        );
        assert_eq!(sent.len(), 1);
        assert_eq!(retry, attempted);
        assert_eq!(
            arbiter.selected_owner(),
            Some(DischargeControlOwner::DispatchHold)
        );
    }

    #[test]
    fn take_pending_writes_for_owner_keeps_active_owner_over_lower_pending_request() {
        use super::{take_pending_writes_for_owner, PendingWriteBatch};
        use crate::inverter::encoder::RegisterWrite;
        use crate::inverter::state_machines::DischargeControlOwner;

        let mut queue = vec![PendingWriteBatch {
            command_id: None,
            writes: vec![RegisterWrite {
                address: 27,
                value: 1,
            }],
            completion: None,
            policy: Default::default(),
            owner: Some(DischargeControlOwner::Agile),
        }];

        let (taken, winner) =
            take_pending_writes_for_owner(&mut queue, 8, Some(DischargeControlOwner::TimedExport));

        assert!(taken.is_empty());
        assert_eq!(winner, Some(DischargeControlOwner::TimedExport));
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn take_pending_writes_for_owner_defers_timed_export_slots_behind_force_discharge() {
        // CODE_REVIEW.md finding 4: Timed Export slot restore/configuration
        // writes are queued as ManualMode (a user-issued schedule edit). An
        // active Force Discharge owns the temporary discharge slot — its
        // stop restores the captured pre-force slot — so a slot batch
        // admitted mid-force would be overwritten on restore and lose the
        // user's edit. The batch must stay queued until Force Discharge
        // releases the registers.
        use super::{take_pending_writes_for_owner, PendingWriteBatch};
        use crate::inverter::encoder::RegisterWrite;
        use crate::inverter::state_machines::DischargeControlOwner;

        let make =
            |address: u16, value: u16, owner: Option<DischargeControlOwner>| PendingWriteBatch {
                command_id: None,
                writes: vec![RegisterWrite { address, value }],
                completion: None,
                policy: Default::default(),
                owner,
            };

        // While Force Discharge owns the cycle: deferred.
        let mut queue = vec![make(56, 1700, Some(DischargeControlOwner::ManualMode))];
        let (taken, winner) =
            take_pending_writes_for_owner(&mut queue, 8, Some(DischargeControlOwner::ManualForce));
        assert!(
            taken.is_empty(),
            "a slot edit must not overwrite Force Discharge's temporary slot"
        );
        assert_eq!(winner, Some(DischargeControlOwner::ManualForce));
        assert_eq!(queue.len(), 1, "the slot batch stays queued for later");

        // Once Force Discharge has released: the batch drains.
        let (taken, winner) = take_pending_writes_for_owner(&mut queue, 8, None);
        assert_eq!(taken.len(), 1);
        assert_eq!(winner, Some(DischargeControlOwner::ManualMode));
        assert!(queue.is_empty());
    }

    #[test]
    fn take_pending_timed_export_replaces_active_manual_mode() {
        use super::{take_pending_writes_for_owner, PendingWriteBatch};
        use crate::inverter::encoder::RegisterWrite;
        use crate::inverter::state_machines::DischargeControlOwner;

        let mut queue = vec![PendingWriteBatch {
            command_id: None,
            writes: vec![RegisterWrite {
                address: 27,
                value: 0,
            }],
            completion: None,
            policy: Default::default(),
            owner: Some(DischargeControlOwner::TimedExport),
        }];

        let (taken, winner) =
            take_pending_writes_for_owner(&mut queue, 8, Some(DischargeControlOwner::ManualMode));

        assert_eq!(winner, Some(DischargeControlOwner::TimedExport));
        assert_eq!(taken.len(), 1);
        assert!(queue.is_empty());
    }

    #[test]
    fn take_pending_manual_mode_replaces_register_derived_explicit_pause() {
        use super::{take_pending_writes_for_owner, PendingWriteBatch};
        use crate::inverter::encoder::RegisterWrite;
        use crate::inverter::state_machines::DischargeControlOwner;

        // Reproduction of the "Queued 22 register write(s) — nothing is
        // ever written" report: enabling Eco queues a ManualMode batch
        // (HR59=0, slot clears, HR27=1) while the pre-read snapshot claims
        // ExplicitPause (an HR318 pause window, EcoPaused from reserve=100,
        // or an ExportPaused derived mode). Eco writes and the HR318 pause
        // gate are independent register domains, and a user-issued baseline
        // selection must never be starved indefinitely by a register-
        // derived owner: the pause stays armed and takes precedence at
        // runtime, but the baseline write itself has to drain.
        let mut queue = vec![PendingWriteBatch {
            command_id: None,
            writes: vec![
                RegisterWrite {
                    address: 59,
                    value: 0,
                },
                RegisterWrite {
                    address: 27,
                    value: 1,
                },
            ],
            completion: None,
            policy: Default::default(),
            owner: Some(DischargeControlOwner::ManualMode),
        }];

        let (taken, winner) = take_pending_writes_for_owner(
            &mut queue,
            8,
            Some(DischargeControlOwner::ExplicitPause),
        );

        assert_eq!(winner, Some(DischargeControlOwner::ManualMode));
        assert_eq!(taken.len(), 1, "manual Eco batch must drain, not starve");
        assert!(queue.is_empty());
    }

    #[test]
    fn take_pending_timed_export_still_defers_to_explicit_pause() {
        use super::{take_pending_writes_for_owner, PendingWriteBatch};
        use crate::inverter::encoder::RegisterWrite;
        use crate::inverter::state_machines::DischargeControlOwner;

        // Automations must NOT use the manual-replacement exception: a
        // Timed Export entry batch stays deferred while an explicit pause
        // owns the discharge domain (issue #289 pause precedence).
        let mut queue = vec![PendingWriteBatch {
            command_id: None,
            writes: vec![RegisterWrite {
                address: 27,
                value: 0,
            }],
            completion: None,
            policy: Default::default(),
            owner: Some(DischargeControlOwner::TimedExport),
        }];

        let (taken, winner) = take_pending_writes_for_owner(
            &mut queue,
            8,
            Some(DischargeControlOwner::ExplicitPause),
        );

        assert!(taken.is_empty());
        assert_eq!(winner, Some(DischargeControlOwner::ExplicitPause));
        assert_eq!(queue.len(), 1);
    }

    /// CODE_REVIEW.md follow-up item 2: the poll-level admission matrix.
    ///
    /// For every owner the API handlers actually queue with
    /// (`ManualMode`, `TimedExport`, `ExplicitPause`, `ManualForce`) and
    /// every register-derived snapshot state (Eco, unclaimed Timed Demand,
    /// EcoPaused, ExportPaused, HR318 pause window), assert whether the
    /// batch is admitted on this poll — including the derived owner itself.
    ///
    /// Every user-issued owner drains within one poll cycle against every
    /// register-derived state. The single documented exception is
    /// `TimedExport` under an explicit pause: the issue-#289 pause
    /// precedence defers the automation (pinned by
    /// [`take_pending_timed_export_still_defers_to_explicit_pause`]); the
    /// boundary machine retries when the pause lifts. For the same reason
    /// the API queues *user-issued* Eco-baseline writes (the Timed Export
    /// stop, and the future-slot save's Eco restore) with the `ManualMode`
    /// owner — only the automation's export-entry batch keeps
    /// `TimedExport`, so a pause can starve the arm but never the stop.
    ///
    /// This is the regression net for the item-1 starvation bug, which
    /// shipped green because the integration harness completed batches
    /// without ever running the ownership filter.
    #[tokio::test]
    async fn admission_matrix_api_owners_vs_register_derived_states() {
        use super::{current_discharge_control_owner, take_pending_writes_for_owner};
        use crate::inverter::encoder::RegisterWrite;
        use crate::inverter::model::{BatteryMode, InverterSnapshot};

        fn snapshot_for(
            mode: BatteryMode,
            pause_mode: u8,
            pause_window: Option<(u8, u8)>,
        ) -> InverterSnapshot {
            use crate::inverter::model::{DeviceType, ScheduleSlot};
            let mut snapshot = InverterSnapshot {
                device_type: DeviceType::Gen3Hybrid,
                device_type_code: "2001".into(),
                inverter_serial: "CE289".into(),
                // Pin the inverter clock so the HR318 window evaluation is
                // deterministic regardless of when the test runs.
                inverter_time: "2026-08-30 12:00:00".into(),
                battery_mode: mode,
                battery_power_mode: 1,
                enable_discharge: false,
                battery_pause_mode: pause_mode,
                ..Default::default()
            };
            if let Some((start, end)) = pause_window {
                snapshot.battery_pause_slot = ScheduleSlot {
                    enabled: true,
                    start_hour: start,
                    start_minute: 0,
                    end_hour: end,
                    end_minute: 0,
                    target_soc: 100,
                };
            }
            snapshot
        }

        // (state name, snapshot, expected derived owner)
        let states: Vec<(&str, InverterSnapshot, Option<DischargeControlOwner>)> = vec![
            ("Eco", snapshot_for(BatteryMode::Eco, 0, None), None),
            (
                "unclaimed Timed Demand",
                InverterSnapshot {
                    enable_discharge: true,
                    ..snapshot_for(BatteryMode::TimedDemand, 0, None)
                },
                Some(DischargeControlOwner::ManualMode),
            ),
            (
                "EcoPaused",
                snapshot_for(BatteryMode::EcoPaused, 0, None),
                Some(DischargeControlOwner::ExplicitPause),
            ),
            (
                "ExportPaused",
                InverterSnapshot {
                    battery_power_mode: 0,
                    ..snapshot_for(BatteryMode::ExportPaused, 0, None)
                },
                Some(DischargeControlOwner::ExplicitPause),
            ),
            (
                "HR318 pause window",
                InverterSnapshot {
                    // 00:00–23:59 covers the pinned 12:00 inverter minute.
                    battery_pause_slot: crate::inverter::model::ScheduleSlot {
                        enabled: true,
                        start_hour: 0,
                        start_minute: 0,
                        end_hour: 23,
                        end_minute: 59,
                        target_soc: 100,
                    },
                    ..snapshot_for(BatteryMode::Eco, 2, None)
                },
                Some(DischargeControlOwner::ExplicitPause),
            ),
        ];

        // (batch owner, admitted against Eco / TimedDemand / pause states)
        let batch_owners = [
            DischargeControlOwner::ManualMode,
            DischargeControlOwner::TimedExport,
            DischargeControlOwner::ExplicitPause,
            DischargeControlOwner::ManualForce,
        ];

        crate::test_util::with_isolated_config_dir_async(|| async {
            for (state_name, snapshot, expected_owner) in states {
                let state = Arc::new(AppState::new());
                *state.latest_snapshot.lock().await = Some(snapshot);

                let derived = current_discharge_control_owner(&state).await;
                assert_eq!(
                    derived, expected_owner,
                    "{state_name}: derived owner mismatch"
                );

                for owner in batch_owners {
                    let mut queue = vec![PendingWriteBatch {
                        command_id: None,
                        writes: vec![RegisterWrite {
                            address: 27,
                            value: 1,
                        }],
                        completion: None,
                        policy: Default::default(),
                        owner: Some(owner),
                    }];
                    let (taken, winner) = take_pending_writes_for_owner(&mut queue, 8, derived);
                    // The only deferral cell in the matrix: the TimedExport
                    // automation stays queued while an explicit pause owns
                    // the domain (issue #289). Everything else — every
                    // user-issued selection against every register-derived
                    // state — must drain in this poll cycle.
                    let admitted = !(owner == DischargeControlOwner::TimedExport
                        && derived == Some(DischargeControlOwner::ExplicitPause));
                    assert_eq!(
                        taken.is_empty(),
                        !admitted,
                        "{state_name}: batch owner {owner:?} admission mismatch \
                         (winner {winner:?})"
                    );
                    assert_eq!(
                        queue.is_empty(),
                        admitted,
                        "{state_name}: batch owner {owner:?} queue retention mismatch"
                    );
                }
            }
        })
        .await;
    }

    mod pre_read_claim {
        use super::super::pre_read_timed_export_claim;
        use crate::inverter::model::{DeviceType, InverterSnapshot, ScheduleSlot};
        use crate::inverter::state_machines::{TimedExportConfig, TimedExportState};

        const EVENING: u16 = 22 * 60;
        const IN_WINDOW: u16 = 17 * 60;

        fn export_slot() -> ScheduleSlot {
            ScheduleSlot {
                enabled: true,
                start_hour: 16,
                start_minute: 0,
                end_hour: 19,
                end_minute: 0,
                target_soc: 4,
            }
        }

        fn enabled() -> TimedExportConfig {
            TimedExportConfig {
                schedule_enabled: true,
                slots: vec![export_slot()],
                ..Default::default()
            }
        }

        fn snap(mode: u8, discharge: bool, physical_slot: bool) -> InverterSnapshot {
            let mut s = InverterSnapshot {
                device_type: DeviceType::Gen3Hybrid,
                battery_power_mode: mode,
                enable_discharge: discharge,
                ..Default::default()
            };
            if physical_slot {
                s.discharge_slots[0] = ScheduleSlot {
                    start_hour: 18,
                    end_hour: 19,
                    ..export_slot()
                };
            }
            s
        }

        #[test]
        fn a_timed_demand_readback_with_an_enabled_schedule_is_claimed_like_the_poll_loop() {
            // Eco + discharge enabled is the shape re-arming firmware leaves
            // behind. The loop treats anything but confirmed Eco as a pending
            // repair, so the pre-read must too.
            let snapshot = snap(1, true, true);
            assert!(pre_read_timed_export_claim(
                &enabled(),
                &TimedExportState::Configured,
                Some(&snapshot),
                EVENING
            ));
        }

        #[test]
        fn a_slotless_export_paused_readback_is_claimed_like_the_poll_loop() {
            let snapshot = snap(0, false, false);
            assert!(pre_read_timed_export_claim(
                &TimedExportConfig::default(),
                &TimedExportState::Off,
                Some(&snapshot),
                EVENING
            ));
        }

        #[test]
        fn confirmed_eco_outside_the_window_is_not_claimed() {
            let snapshot = snap(1, false, true);
            assert!(!pre_read_timed_export_claim(
                &enabled(),
                &TimedExportState::Configured,
                Some(&snapshot),
                EVENING
            ));
        }

        #[test]
        fn a_recoverable_error_outside_the_window_does_not_pin_the_domain() {
            let state = TimedExportState::Error {
                reason: "exit writes failed after retries".into(),
                recoverable: true,
                polls: 0,
            };
            assert!(!pre_read_timed_export_claim(
                &enabled(),
                &state,
                Some(&snap(0, true, true)),
                EVENING
            ));
        }

        #[test]
        fn an_externally_armed_export_with_a_physical_slot_is_not_claimed_without_a_schedule() {
            // The portal-set export the reporter relies on being cleared by
            // Cosy: HEM has no schedule, so it must not hold the domain.
            assert!(!pre_read_timed_export_claim(
                &TimedExportConfig::default(),
                &TimedExportState::Off,
                Some(&snap(0, true, true)),
                EVENING
            ));
        }

        #[test]
        fn an_errored_machine_still_claims_inside_its_window() {
            let state = TimedExportState::Error {
                reason: "entry writes failed after retries".into(),
                recoverable: true,
                polls: 0,
            };
            assert!(pre_read_timed_export_claim(
                &enabled(),
                &state,
                Some(&snap(1, false, true)),
                IN_WINDOW
            ));
            assert!(pre_read_timed_export_claim(
                &enabled(),
                &state,
                None,
                IN_WINDOW
            ));
        }

        #[test]
        fn without_a_snapshot_only_the_machine_and_the_window_can_claim() {
            let idle = TimedExportState::Configured;
            let busy = TimedExportState::Entering {
                polls_waiting: 0,
                retries: 0,
            };
            assert!(pre_read_timed_export_claim(
                &enabled(),
                &busy,
                None,
                EVENING
            ));
            assert!(pre_read_timed_export_claim(
                &enabled(),
                &idle,
                None,
                IN_WINDOW
            ));
            assert!(!pre_read_timed_export_claim(
                &enabled(),
                &idle,
                None,
                EVENING
            ));
            assert!(!pre_read_timed_export_claim(
                &TimedExportConfig::default(),
                &idle,
                None,
                IN_WINDOW
            ));
        }
    }

    #[tokio::test]
    async fn the_blocked_slot_alert_state_is_shared_and_starts_clear() {
        // The tracker lives in AppState, not the connection scope, so a dongle
        // reconnect (which rebuilds the poll loop's locals) cannot repeat a
        // notification: every handle sees the same value.
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            assert_eq!(*state.cosy_alerted_slot.lock().await, None);
            assert!(state
                .cosy_alert_retry
                .lock()
                .await
                .ready(std::time::Instant::now()));

            *state.cosy_alerted_slot.lock().await = Some(2);
            let handle = Arc::clone(&state);
            assert_eq!(*handle.cosy_alerted_slot.lock().await, Some(2));
        })
        .await;
    }

    #[tokio::test]
    async fn current_owner_matches_the_poll_loop_for_cosy_over_a_timed_demand_readback() {
        // With Cosy flagged active, a Timed Demand readback is not a manual
        // mode. An enabled schedule that is not in Eco is a pending repair,
        // which the poll loop already treats as Timed Export's, so the
        // pre-read must report the same owner for queued writes.
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            *state.latest_snapshot.lock().await = Some(InverterSnapshot {
                battery_mode: BatteryMode::TimedDemand,
                battery_power_mode: 1,
                enable_discharge: true,
                inverter_time: "2026-08-30 22:00:00".into(),
                ..Default::default()
            });
            *state.cosy_active.lock().await = true;
            {
                let mut config = state.timed_export_config.lock().await;
                config.schedule_enabled = true;
                config.slots = vec![ScheduleSlot {
                    enabled: true,
                    start_hour: 16,
                    start_minute: 0,
                    end_hour: 19,
                    end_minute: 0,
                    target_soc: 4,
                }];
            }
            assert_eq!(
                super::current_discharge_control_owner(&state).await,
                Some(DischargeControlOwner::TimedExport)
            );
        })
        .await;
    }

    #[tokio::test]
    async fn current_owner_is_calibration_while_a_cycle_runs() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let snapshot = InverterSnapshot {
                device_type: crate::inverter::model::DeviceType::Gen2Hybrid,
                inverter_serial: "SN1".into(),
                battery_mode: BatteryMode::TimedDemand,
                battery_power_mode: 1,
                enable_discharge: true,
                inverter_time: "2026-08-30 22:00:00".into(),
                ..Default::default()
            };
            *state.latest_snapshot.lock().await = Some(snapshot.clone());
            *state.cosy_active.lock().await = true;
            let plan = crate::inverter::calibration::build_plan(&snapshot, None).expect("plan");
            *state.calibration_run.lock().await = Some(crate::inverter::calibration::new_run(
                &snapshot, plan, 120, 0,
            ));
            assert_eq!(
                super::current_discharge_control_owner(&state).await,
                Some(DischargeControlOwner::Calibration)
            );
            // The thermal and load limiters still win.
            *state.load_limiter_state.lock().await = LoadLimiterState::Paused;
            assert_eq!(
                super::current_discharge_control_owner(&state).await,
                Some(DischargeControlOwner::Safety)
            );
        })
        .await;
    }

    #[tokio::test]
    async fn current_owner_keeps_unclaimed_timed_demand_manual() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let snapshot = InverterSnapshot {
                battery_mode: BatteryMode::TimedDemand,
                ..Default::default()
            };
            *state.latest_snapshot.lock().await = Some(snapshot);

            assert_eq!(
                super::current_discharge_control_owner(&state).await,
                Some(DischargeControlOwner::ManualMode)
            );
        })
        .await;
    }

    #[tokio::test]
    async fn expired_pause_restoration_retries_after_an_unconfirmed_attempt() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            *state.pause_mode_revert.lock().await = Some(PauseModeRevert {
                started_at_ms: 1_000,
                expires_at_ms: 2_000,
                command_id: None,
                restoring: true,
                restoration_requested_at_ms: Some(FIXED_NOW_MS - 31_000),
                external_owner: Some("fp".into()),
                device_type: DeviceType::AllInOne3_6kW,
                inverter_serial: "AIO-TEST".into(),
                firmware_version: "400".into(),
                requested_mode: 3,
                requested_slot_start: 1234,
                requested_slot_end: 1304,
                battery_pause_mode: 0,
                battery_pause_slot_start: 0,
                battery_pause_slot_end: 0,
                registers_observed_at: 1_000,
            });

            expire_native_pause_if_needed_at(&state, &pause_test_snapshot(), FIXED_NOW_MS).await;

            assert_eq!(state.pending_writes.lock().await.len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn ac3_pause_expiry_restoration_writes_hr318_only() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            *state.pause_mode_revert.lock().await = Some(PauseModeRevert {
                started_at_ms: 1_000,
                expires_at_ms: 2_000,
                command_id: None,
                restoring: true,
                restoration_requested_at_ms: Some(FIXED_NOW_MS - 31_000),
                external_owner: Some("fp".into()),
                device_type: DeviceType::ACCoupled,
                inverter_serial: "AC3-TEST".into(),
                firmware_version: "400".into(),
                requested_mode: 2,
                requested_slot_start: 0,
                requested_slot_end: 0,
                battery_pause_mode: 0,
                battery_pause_slot_start: 2461,
                battery_pause_slot_end: 9999,
                registers_observed_at: 1_000,
            });

            let snapshot = InverterSnapshot {
                device_type: DeviceType::ACCoupled,
                inverter_serial: "AC3-TEST".into(),
                firmware_version: "400".into(),
                ..Default::default()
            };
            expire_native_pause_if_needed_at(&state, &snapshot, FIXED_NOW_MS).await;

            let batch = state.pending_writes.lock().await.pop().unwrap();
            assert_eq!(
                batch
                    .writes
                    .iter()
                    .map(|write| (write.address, write.value))
                    .collect::<Vec<_>>(),
                vec![(318, 0)]
            );
        })
        .await;
    }

    #[tokio::test]
    async fn ac3_pause_expiry_withholds_restore_after_unsupported_model_refinement() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            *state.pause_mode_revert.lock().await = Some(PauseModeRevert {
                started_at_ms: 1_000,
                expires_at_ms: 2_000,
                command_id: None,
                restoring: true,
                restoration_requested_at_ms: Some(FIXED_NOW_MS - 31_000),
                external_owner: Some("fp".into()),
                device_type: DeviceType::ACCoupled,
                inverter_serial: "AC3-TEST".into(),
                firmware_version: "400".into(),
                requested_mode: 2,
                requested_slot_start: 0,
                requested_slot_end: 0,
                battery_pause_mode: 0,
                battery_pause_slot_start: 0,
                battery_pause_slot_end: 0,
                registers_observed_at: 1_000,
            });

            // Same serial and the same single-phase register family still
            // pass the identity refinement, but an AC Mk2 below GivTCP's
            // ARM 200 floor has no confirmed HR318 capability and must not
            // receive the captured HR318 write.
            let snapshot = InverterSnapshot {
                device_type: DeviceType::ACCoupledMk2,
                inverter_serial: "AC3-TEST".into(),
                firmware_version: "199".into(),
                ..Default::default()
            };
            expire_native_pause_if_needed_at(&state, &snapshot, FIXED_NOW_MS).await;

            assert!(
                state.pending_writes.lock().await.is_empty(),
                "mode-only restoration must be withheld on a model without HR318 support"
            );
            assert!(
                state.pause_mode_revert.lock().await.is_some(),
                "the baseline must remain owned for a later verified restoration"
            );
        })
        .await;
    }

    /// Mode-only restoration confirmation: an ACCoupled baseline carries no
    /// usable HR319/320 window (its raw values are junk), so confirmation
    /// must rest on the fresh HR318 read alone. Applying the full-window
    /// slot comparison here would wedge AC3 pause ownership forever.
    #[tokio::test]
    async fn ac3_pause_restoration_confirms_on_fresh_hr318_read_only() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let now_ms = FIXED_NOW_MS;
            let command_id = match state
                .command_ledger
                .reserve_pause_start(
                    "fp",
                    "pause_discharge",
                    "discharge",
                    30,
                    "ac3-confirm-key",
                    now_ms - 31 * 60_000,
                )
                .unwrap()
            {
                crate::server::external_commands::Reservation::Accepted { command_id } => {
                    command_id
                }
                other => panic!("expected accepted, got {other:?}"),
            };
            let revert = PauseModeRevert {
                started_at_ms: now_ms - 31 * 60_000,
                expires_at_ms: now_ms - 60_000,
                command_id: Some(command_id.clone()),
                restoring: true,
                restoration_requested_at_ms: Some(now_ms - 31_000),
                external_owner: Some("fp".into()),
                device_type: DeviceType::ACCoupled,
                inverter_serial: "AC3-TEST".into(),
                firmware_version: "400".into(),
                requested_mode: 2,
                requested_slot_start: 0,
                requested_slot_end: 0,
                battery_pause_mode: 0,
                battery_pause_slot_start: 2461,
                battery_pause_slot_end: 9999,
                registers_observed_at: now_ms - 32 * 60_000,
            };
            *state.pause_mode_revert.lock().await = Some(revert.clone());
            state
                .command_ledger
                .record_recovery(&command_id, &serde_json::to_string(&revert).unwrap())
                .unwrap();
            state
                .command_ledger
                .mark_state(&command_id, "queued")
                .unwrap();

            // A causally fresh snapshot whose HR318 readback matches the
            // baseline confirms the restoration even though the HR319/320
            // raw values cannot match: they were never part of the AC3
            // baseline or the restoration contract.
            let mut snapshot = InverterSnapshot {
                device_type: DeviceType::ACCoupled,
                inverter_serial: "AC3-TEST".into(),
                firmware_version: "400".into(),
                battery_pause_mode_raw: Some(0),
                battery_pause_slot_start_raw: None,
                battery_pause_slot_end_raw: None,
                timestamp: (now_ms / 1000) + 1,
                ..Default::default()
            };
            snapshot.battery_pause_registers_observed_at = Some(snapshot.timestamp);
            clear_confirmed_pause_restoration(&state, &snapshot).await;

            assert!(state.pause_mode_revert.lock().await.is_none());
            assert!(!state
                .command_ledger
                .has_active_start("pause_discharge")
                .unwrap());
        })
        .await;
    }

    /// The exact-readback barrier must check the identity captured with the
    /// BASELINE, not only the identity recorded when restoration was
    /// requested. After an inverter swap the request and the snapshot agree
    /// with each other (both belong to the new inverter) while the baseline
    /// belongs to the old one — a request-only check would release ownership
    /// and let the foreign snapshot confirm the wrong hardware.
    #[tokio::test]
    async fn force_restoration_keeps_ownership_when_snapshot_is_not_the_captured_inverter() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let now_ms = FIXED_NOW_MS;
            let revert = ForceChargeRevert {
                started_at_ms: now_ms - 60_000,
                external_owner: Some("fp".into()),
                force_charge_slot_end_ms: None,
                enable_charge: false,
                enable_charge_target: false,
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN-OLD".into(),
                firmware_version: "400".into(),
                enable_discharge: false,
                target_soc: 100,
                charge_slot_1_target_soc: None,
                battery_power_mode: 1,
                charge_rate: None,
                charge_slot_1_start: None,
                charge_slot_1_end: None,
                three_phase_force_charge_enable: None,
                three_phase_ac_charge_enable: None,
                battery_pause_mode: Some(0),
            };
            *state.force_charge_revert.lock().await = Some(revert.clone());
            // Restoration was requested while the NEW inverter was connected.
            *state.force_charge_restoration.lock().await = Some(ForceRestorationRequest {
                requested_at_ms: now_ms,
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN-NEW".into(),
                firmware_version: "400".into(),
            });

            // Flag-off restoration normalises the effective target to 100, and
            // an unconfigured slot decodes as 00:00–00:00, so this snapshot
            // matches every restoration write for the new inverter.
            let mut snapshot = InverterSnapshot {
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN-NEW".into(),
                firmware_version: "400".into(),
                target_soc: 100,
                battery_power_mode: 1,
                timestamp: (now_ms / 1000) + 5,
                ..Default::default()
            };
            clear_confirmed_force_restorations(&state, &snapshot).await;
            assert!(
                state.force_charge_revert.lock().await.is_some(),
                "a snapshot from a different inverter must never release the baseline"
            );
            assert!(state.force_charge_restoration.lock().await.is_some());

            // A request and a snapshot that both belong to the captured
            // inverter do release it: the guard is exactly the baseline's own
            // identity, not a blanket refusal.
            {
                let mut request = state.force_charge_restoration.lock().await;
                if let Some(request) = request.as_mut() {
                    request.inverter_serial = "SN-OLD".into();
                }
            }
            snapshot.inverter_serial = "SN-OLD".into();
            clear_confirmed_force_restorations(&state, &snapshot).await;
            assert!(
                state.force_charge_revert.lock().await.is_none(),
                "the captured inverter's matching readback must release ownership"
            );
            assert!(state.force_charge_restoration.lock().await.is_none());
        })
        .await;
    }

    /// A snapshot identifying the inverter the pause fixtures below were
    /// captured on, so the identity gate admits their restoration writes.
    fn pause_test_snapshot() -> InverterSnapshot {
        InverterSnapshot {
            device_type: DeviceType::AllInOne3_6kW,
            inverter_serial: "AIO-TEST".into(),
            firmware_version: "400".into(),
            ..Default::default()
        }
    }

    /// A Force Charge baseline must survive past the retention window while it
    /// is still applicable. Force Charge has no automatic restoration, so an
    /// age-based retirement would leave the running action unstoppable ("No
    /// force charge in progress to stop") even though its writes are still in
    /// effect — contradicting the documented "a stop after the window ended
    /// still restores" contract.
    #[tokio::test]
    async fn force_charge_baseline_survives_past_the_retention_window() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let now_ms = FIXED_NOW_MS;
            *state.force_charge_revert.lock().await = Some(ForceChargeRevert {
                started_at_ms: now_ms - crate::server::external_commands::RETENTION_MS - 60_000,
                external_owner: None,
                force_charge_slot_end_ms: None,
                enable_charge: false,
                enable_charge_target: false,
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN1".into(),
                firmware_version: "400".into(),
                enable_discharge: false,
                target_soc: 100,
                charge_slot_1_target_soc: None,
                battery_power_mode: 1,
                charge_rate: None,
                charge_slot_1_start: None,
                charge_slot_1_end: None,
                three_phase_force_charge_enable: None,
                three_phase_ac_charge_enable: None,
                battery_pause_mode: Some(0),
            });
            *state.latest_snapshot.lock().await = Some(InverterSnapshot {
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN1".into(),
                firmware_version: "400".into(),
                ..Default::default()
            });

            // The periodic restoration work must not discard it...
            retry_stalled_force_restorations_at(&state, now_ms).await;
            assert!(
                state.force_charge_revert.lock().await.is_some(),
                "an applicable Force Charge baseline must not be aged out"
            );

            // ...and a Stop still restores it.
            let (status, _) =
                crate::server::api::force_charge_stop(axum::extract::State(state.clone())).await;
            assert_eq!(status, axum::http::StatusCode::OK);
        })
        .await;
    }

    /// The pause auto-expiry is an automatic writer of a captured baseline, so
    /// it must obey the same identity rule as the explicit Stop: a provably
    /// foreign baseline is released instead of being written to the connected
    /// inverter (and would otherwise re-queue every 30 s forever, since the
    /// exact-readback clear can never match a swapped unit).
    #[tokio::test]
    async fn pause_auto_expiry_releases_a_provably_foreign_baseline() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let now_ms = FIXED_NOW_MS;
            *state.pause_mode_revert.lock().await = Some(PauseModeRevert {
                started_at_ms: now_ms - 120_000,
                expires_at_ms: now_ms - 60_000,
                command_id: None,
                restoring: false,
                restoration_requested_at_ms: None,
                external_owner: Some("fp".into()),
                device_type: DeviceType::AllInOne3_6kW,
                inverter_serial: "AIO-OLD".into(),
                firmware_version: "400".into(),
                requested_mode: 3,
                requested_slot_start: 1234,
                requested_slot_end: 1304,
                battery_pause_mode: 0,
                battery_pause_slot_start: 0,
                battery_pause_slot_end: 0,
                registers_observed_at: now_ms - 120_000,
            });
            let snapshot = InverterSnapshot {
                device_type: DeviceType::AllInOne3_6kW,
                inverter_serial: "AIO-NEW".into(),
                firmware_version: "400".into(),
                ..Default::default()
            };

            expire_native_pause_if_needed_at(&state, &snapshot, now_ms).await;

            assert!(
                state.pending_writes.lock().await.is_empty(),
                "a foreign baseline must never be written to the connected inverter"
            );
            assert!(
                state.pause_mode_revert.lock().await.is_none(),
                "the unappliable pause baseline must be released"
            );
        })
        .await;
    }

    /// An unverifiable identity (unreadable serial) withholds the write but
    /// keeps the baseline, so a later cycle can still restore it.
    #[tokio::test]
    async fn pause_auto_expiry_withholds_an_unverifiable_baseline() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let now_ms = FIXED_NOW_MS;
            *state.pause_mode_revert.lock().await = Some(PauseModeRevert {
                started_at_ms: now_ms - 120_000,
                expires_at_ms: now_ms - 60_000,
                command_id: None,
                restoring: false,
                restoration_requested_at_ms: None,
                external_owner: Some("fp".into()),
                device_type: DeviceType::AllInOne3_6kW,
                inverter_serial: "AIO-TEST".into(),
                firmware_version: "400".into(),
                requested_mode: 3,
                requested_slot_start: 1234,
                requested_slot_end: 1304,
                battery_pause_mode: 0,
                battery_pause_slot_start: 0,
                battery_pause_slot_end: 0,
                registers_observed_at: now_ms - 120_000,
            });
            let snapshot = InverterSnapshot {
                device_type: DeviceType::AllInOne3_6kW,
                inverter_serial: String::new(),
                firmware_version: "400".into(),
                ..Default::default()
            };

            expire_native_pause_if_needed_at(&state, &snapshot, now_ms).await;

            assert!(state.pending_writes.lock().await.is_empty());
            assert!(
                state.pause_mode_revert.lock().await.is_some(),
                "the baseline is kept for a later verified cycle"
            );
        })
        .await;
    }

    /// A Force restoration may only release ownership to a causally fresh
    /// snapshot from the same inverter that decodes every restoration write
    /// exactly. Stale, mismatched, and foreign snapshots must leave both the
    /// in-memory revert and the durable ledger ownership untouched.
    #[tokio::test]
    async fn force_restoration_clears_only_on_fresh_exact_same_inverter_snapshot() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let now_ms = FIXED_NOW_MS;
            let revert = ForceChargeRevert {
                started_at_ms: now_ms - 60_000,
                external_owner: Some("fp".into()),
                force_charge_slot_end_ms: None,
                enable_charge: false,
                enable_charge_target: false,
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN1".into(),
                firmware_version: "400".into(),
                enable_discharge: true,
                target_soc: 60,
                charge_slot_1_target_soc: None,
                battery_power_mode: 1,
                charge_rate: Some(30),
                charge_slot_1_start: None,
                charge_slot_1_end: None,
                three_phase_force_charge_enable: None,
                three_phase_ac_charge_enable: None,
                battery_pause_mode: Some(0),
            };
            *state.force_charge_revert.lock().await = Some(revert.clone());
            *state.force_charge_restoration.lock().await = Some(ForceRestorationRequest {
                requested_at_ms: now_ms,
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN1".into(),
                firmware_version: "400".into(),
            });
            // Durable ownership as the authenticated start/stop path records it.
            let command_id = match state
                .command_ledger
                .reserve_start("fp", "force_charge", 30, "matrix-key", now_ms - 10_000)
                .unwrap()
            {
                crate::server::external_commands::Reservation::Accepted { command_id } => {
                    command_id
                }
                other => panic!("expected accepted, got {other:?}"),
            };
            state
                .command_ledger
                .record_recovery(&command_id, &serde_json::to_string(&revert).unwrap())
                .unwrap();

            let exact_writes =
                crate::server::api::build_force_charge_stop_writes(DeviceType::Gen2Hybrid, &revert);
            let decode = |mutate: &dyn Fn(&mut InverterSnapshot)| {
                let mut snapshot = InverterSnapshot {
                    device_type: DeviceType::Gen2Hybrid,
                    inverter_serial: "SN1".into(),
                    firmware_version: "400".into(),
                    ..Default::default()
                };
                // Decode the restoration write set the way the poll loop's
                // snapshot would reflect it after the writes land.
                for write in &exact_writes {
                    match write.address {
                        27 => snapshot.battery_power_mode = (write.value & 1) as u8,
                        59 => snapshot.enable_discharge = write.value != 0,
                        96 => snapshot.enable_charge = write.value != 0,
                        20 => snapshot.enable_charge_target = write.value != 0,
                        116 => snapshot.target_soc = write.value.clamp(4, 100) as u8,
                        94 => {
                            snapshot.charge_slots[0].enabled = write.value != 0;
                            snapshot.charge_slots[0].start_hour = (write.value / 100) as u8;
                            snapshot.charge_slots[0].start_minute = (write.value % 100) as u8;
                        }
                        95 => {
                            snapshot.charge_slots[0].end_hour = (write.value / 100) as u8;
                            snapshot.charge_slots[0].end_minute = (write.value % 100) as u8;
                        }
                        _ => {}
                    }
                }
                mutate(&mut snapshot);
                snapshot
            };

            // Stale snapshot (same second or earlier than the request): no clear.
            let stale = decode(&|_| {});
            clear_confirmed_force_restorations(&state, &stale).await;
            assert_force_charge_retained(&state, "stale snapshot must not clear").await;

            // Mismatched decoded values (charge still forced on): no clear.
            let mismatched = decode(&|snapshot: &mut InverterSnapshot| {
                snapshot.timestamp = (now_ms / 1000) + 5;
                snapshot.enable_charge = true;
            });
            clear_confirmed_force_restorations(&state, &mismatched).await;
            assert_force_charge_retained(&state, "mismatched snapshot must not clear").await;

            // Foreign inverter identity: no clear, even when registers match.
            let foreign = decode(&|snapshot: &mut InverterSnapshot| {
                snapshot.timestamp = (now_ms / 1000) + 5;
                snapshot.inverter_serial = "OTHER".into();
            });
            clear_confirmed_force_restorations(&state, &foreign).await;
            assert_force_charge_retained(&state, "foreign snapshot must not clear").await;

            // Exact, causally fresh, same inverter: memory AND durable
            // ownership release together.
            let fresh = decode(&|snapshot: &mut InverterSnapshot| {
                snapshot.timestamp = (now_ms / 1000) + 5;
            });
            clear_confirmed_force_restorations(&state, &fresh).await;
            assert!(state.force_charge_revert.lock().await.is_none());
            assert!(state.force_charge_restoration.lock().await.is_none());
            assert!(
                !state
                    .command_ledger
                    .has_active_start("force_charge")
                    .unwrap(),
                "exact fresh readback must release durable ownership"
            );
        })
        .await;
    }

    /// The discharge clearing block must apply the same identity rule as the
    /// charge one: after an inverter swap, neither a matching request identity
    /// nor a matching register set may release the baseline.
    #[tokio::test]
    async fn discharge_restoration_keeps_ownership_when_snapshot_is_not_the_captured_inverter() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let now_ms = FIXED_NOW_MS;
            let revert = ForceDischargeRevert {
                started_at_ms: now_ms - 60_000,
                external_owner: Some("fp".into()),
                enable_charge: false,
                enable_charge_target: false,
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN-OLD".into(),
                firmware_version: "400".into(),
                enable_discharge: false,
                discharge_rate: None,
                discharge_slot_1_start: None,
                discharge_slot_1_end: None,
                discharge_slot_2_start: None,
                discharge_slot_2_end: None,
                three_phase_force_discharge_enable: None,
                three_phase_force_charge_enable: None,
                force_discharge_slot_end_ms: None,
                pause_registers_supported: false,
                battery_pause_mode_raw: None,
                battery_pause_slot_start_raw: None,
                battery_pause_slot_end_raw: None,
                battery_pause_mode: 0,
                battery_pause_slot: Default::default(),
            };
            *state.force_discharge_revert.lock().await = Some(revert.clone());
            *state.force_discharge_restoration.lock().await = Some(ForceRestorationRequest {
                requested_at_ms: now_ms,
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN-NEW".into(),
                firmware_version: "400".into(),
            });

            // Every restoration write matches for the new inverter (unset flags
            // and 00:00–00:00 slots are the Gen2 defaults).
            let mut snapshot = InverterSnapshot {
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN-NEW".into(),
                firmware_version: "400".into(),
                battery_power_mode: 1,
                timestamp: (now_ms / 1000) + 5,
                ..Default::default()
            };
            clear_confirmed_force_restorations(&state, &snapshot).await;
            assert!(
                state.force_discharge_revert.lock().await.is_some(),
                "a snapshot from a different inverter must never release the baseline"
            );

            // The captured inverter's own readback does release it.
            {
                let mut request = state.force_discharge_restoration.lock().await;
                if let Some(request) = request.as_mut() {
                    request.inverter_serial = "SN-OLD".into();
                }
            }
            snapshot.inverter_serial = "SN-OLD".into();
            clear_confirmed_force_restorations(&state, &snapshot).await;
            assert!(state.force_discharge_revert.lock().await.is_none());
            assert!(state.force_discharge_restoration.lock().await.is_none());
        })
        .await;
    }

    /// The discharge mirror of the retry guard: a due retry must not re-queue
    /// the captured baseline onto a different inverter.
    #[tokio::test]
    async fn stalled_discharge_restoration_does_not_requeue_onto_a_different_inverter() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let now_ms = FIXED_NOW_MS;
            *state.force_discharge_revert.lock().await = Some(ForceDischargeRevert {
                started_at_ms: now_ms - 120_000,
                external_owner: Some("fp".into()),
                enable_charge: false,
                enable_charge_target: false,
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN-OLD".into(),
                firmware_version: "400".into(),
                enable_discharge: true,
                discharge_rate: None,
                discharge_slot_1_start: Some((16, 0)),
                discharge_slot_1_end: Some((19, 0)),
                discharge_slot_2_start: None,
                discharge_slot_2_end: None,
                three_phase_force_discharge_enable: None,
                three_phase_force_charge_enable: None,
                force_discharge_slot_end_ms: None,
                pause_registers_supported: false,
                battery_pause_mode_raw: None,
                battery_pause_slot_start_raw: None,
                battery_pause_slot_end_raw: None,
                battery_pause_mode: 0,
                battery_pause_slot: Default::default(),
            });
            *state.force_discharge_restoration.lock().await = Some(ForceRestorationRequest {
                requested_at_ms: now_ms - 31_000,
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN-OLD".into(),
                firmware_version: "400".into(),
            });
            *state.latest_snapshot.lock().await = Some(InverterSnapshot {
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN-NEW".into(),
                firmware_version: "400".into(),
                ..Default::default()
            });

            retry_stalled_force_restorations_at(&state, now_ms).await;
            assert!(
                state.pending_writes.lock().await.is_empty(),
                "the retry must never write a foreign baseline to the connected inverter"
            );
        })
        .await;
    }

    /// Issue #428: a Gateway refuses battery writes, so a restoration owed
    /// there (captured before the Gateway guard existed) can never be
    /// confirmed. Re-queueing it every 30 s would only log refusals forever.
    #[tokio::test]
    async fn stalled_force_restoration_is_not_requeued_on_a_gateway() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let now_ms = FIXED_NOW_MS;
            *state.force_charge_revert.lock().await = Some(ForceChargeRevert {
                started_at_ms: now_ms - 120_000,
                external_owner: None,
                force_charge_slot_end_ms: None,
                enable_charge: false,
                enable_charge_target: false,
                device_type: DeviceType::Gateway,
                inverter_serial: "GW-1".into(),
                firmware_version: "13".into(),
                enable_discharge: false,
                target_soc: 100,
                charge_slot_1_target_soc: None,
                battery_power_mode: 1,
                charge_rate: None,
                charge_slot_1_start: Some((2, 0)),
                charge_slot_1_end: Some((4, 0)),
                three_phase_force_charge_enable: None,
                three_phase_ac_charge_enable: None,
                battery_pause_mode: Some(0),
            });
            *state.force_charge_restoration.lock().await = Some(ForceRestorationRequest {
                requested_at_ms: now_ms - 31_000,
                device_type: DeviceType::Gateway,
                inverter_serial: "GW-1".into(),
                firmware_version: "13".into(),
            });
            *state.latest_snapshot.lock().await = Some(InverterSnapshot {
                device_type: DeviceType::Gateway,
                inverter_serial: "GW-1".into(),
                firmware_version: "13".into(),
                ..Default::default()
            });

            retry_stalled_force_restorations_at(&state, now_ms).await;
            assert!(state.pending_writes.lock().await.is_empty());
        })
        .await;
    }

    /// The bounded retry must obey the same identity rule as an explicit Stop:
    /// a stale baseline must never be re-queued onto a different inverter just
    /// because the retry timer came due.
    #[tokio::test]
    async fn stalled_force_restoration_does_not_requeue_onto_a_different_inverter() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let now_ms = FIXED_NOW_MS;
            let revert = ForceChargeRevert {
                started_at_ms: now_ms - 120_000,
                external_owner: Some("fp".into()),
                force_charge_slot_end_ms: None,
                enable_charge: false,
                enable_charge_target: false,
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN-OLD".into(),
                firmware_version: "400".into(),
                enable_discharge: false,
                target_soc: 100,
                charge_slot_1_target_soc: None,
                battery_power_mode: 1,
                charge_rate: None,
                charge_slot_1_start: Some((2, 0)),
                charge_slot_1_end: Some((4, 0)),
                three_phase_force_charge_enable: None,
                three_phase_ac_charge_enable: None,
                battery_pause_mode: Some(0),
            };
            *state.force_charge_revert.lock().await = Some(revert);
            *state.force_charge_restoration.lock().await = Some(ForceRestorationRequest {
                requested_at_ms: now_ms - 31_000,
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN-OLD".into(),
                firmware_version: "400".into(),
            });
            // The connected inverter is a different unit.
            *state.latest_snapshot.lock().await = Some(InverterSnapshot {
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN-NEW".into(),
                firmware_version: "400".into(),
                ..Default::default()
            });

            retry_stalled_force_restorations_at(&state, now_ms).await;
            assert!(
                state.pending_writes.lock().await.is_empty(),
                "the retry must never write a foreign baseline to the connected inverter"
            );
        })
        .await;
    }

    /// A failed fire-and-forget restoration (explicit Stop) must retain
    /// ownership and be re-queued only after the quiet retry interval; each
    /// attempt advances the freshness barrier so confirmation always needs a
    /// snapshot newer than the latest attempt.
    #[tokio::test]
    async fn stalled_force_restoration_requeues_after_delay_until_exact_readback() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let now_ms = FIXED_NOW_MS;
            let revert = ForceDischargeRevert {
                started_at_ms: now_ms - 60_000,
                external_owner: Some("fp".into()),
                enable_charge: false,
                enable_charge_target: false,
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN1".into(),
                firmware_version: "400".into(),
                enable_discharge: false,
                discharge_rate: Some(40),
                discharge_slot_1_start: None,
                discharge_slot_1_end: None,
                discharge_slot_2_start: None,
                discharge_slot_2_end: None,
                three_phase_force_discharge_enable: None,
                three_phase_force_charge_enable: None,
                force_discharge_slot_end_ms: None,
                pause_registers_supported: false,
                battery_pause_mode_raw: None,
                battery_pause_slot_start_raw: None,
                battery_pause_slot_end_raw: None,
                battery_pause_mode: 0,
                battery_pause_slot: Default::default(),
            };
            *state.force_discharge_revert.lock().await = Some(revert.clone());
            *state.force_discharge_restoration.lock().await = Some(ForceRestorationRequest {
                requested_at_ms: now_ms - 5_000,
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN1".into(),
                firmware_version: "400".into(),
            });
            // The same inverter is still connected: the retry is allowed.
            *state.latest_snapshot.lock().await = Some(InverterSnapshot {
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN1".into(),
                firmware_version: "400".into(),
                ..Default::default()
            });

            // Inside the retry delay: no re-queue.
            retry_stalled_force_restorations_at(&state, now_ms).await;
            assert!(state.pending_writes.lock().await.is_empty());

            // After the delay: one ManualForce batch with the exact stop writes.
            *state.force_discharge_restoration.lock().await = Some(ForceRestorationRequest {
                requested_at_ms: now_ms - 31_000,
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN1".into(),
                firmware_version: "400".into(),
            });
            retry_stalled_force_restorations_at(&state, now_ms).await;
            let batches = state
                .pending_writes
                .lock()
                .await
                .drain(..)
                .collect::<Vec<_>>();
            assert_eq!(batches.len(), 1, "one bounded retry batch");
            assert_eq!(
                batches[0].owner,
                Some(DischargeControlOwner::ManualForce),
                "retry rides the Force owner so it is not deferred"
            );
            let barrier = state
                .force_discharge_restoration
                .lock()
                .await
                .clone()
                .unwrap();
            assert!(
                barrier.requested_at_ms > now_ms - 31_000,
                "each attempt advances the freshness barrier"
            );

            // The retry attempt's writes are still awaiting a fresh snapshot:
            // an old one must not clear, the exact fresh one does.
            let requested = barrier.requested_at_ms;
            let mut stale = InverterSnapshot {
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN1".into(),
                firmware_version: "400".into(),
                battery_power_mode: 1,
                ..Default::default()
            };
            stale.timestamp = (requested / 1000).saturating_sub(1);
            clear_confirmed_force_restorations(&state, &stale).await;
            assert!(state.force_discharge_revert.lock().await.is_some());

            let mut fresh = stale;
            fresh.timestamp = (requested / 1000) + 2;
            clear_confirmed_force_restorations(&state, &fresh).await;
            assert!(state.force_discharge_revert.lock().await.is_none());
            assert!(state.force_discharge_restoration.lock().await.is_none());
        })
        .await;
    }

    /// A restart loses the in-memory Force Discharge baseline. A safe fallback
    /// stop must still release its restoration tracker once a fresh snapshot
    /// proves Eco and a disarmed discharge flag.
    #[tokio::test]
    async fn restart_force_discharge_fallback_clears_after_safe_readback() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let now_ms = FIXED_NOW_MS;
            *state.force_discharge_restoration.lock().await = Some(ForceRestorationRequest {
                requested_at_ms: now_ms - 1_000,
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN1".into(),
                firmware_version: "400".into(),
            });
            // No revert is present: this is the post-restart fallback path.
            let snapshot = InverterSnapshot {
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN1".into(),
                firmware_version: "400".into(),
                battery_power_mode: 1,
                enable_discharge: false,
                timestamp: (now_ms / 1000) + 1,
                ..Default::default()
            };

            clear_confirmed_force_restorations(&state, &snapshot).await;

            assert!(
                state.force_discharge_restoration.lock().await.is_none(),
                "safe fallback readback must release its tracker"
            );
        })
        .await;
    }

    /// One-second snapshot resolution: a request made late in second N can
    /// only be confirmed by a snapshot stamped second N+1 or later. This pins
    /// the deliberate `snapshot.timestamp * 1000 > requested_at_ms` bar.
    #[tokio::test]
    async fn force_confirmation_requires_a_later_second_after_the_request() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let now_ms = FIXED_NOW_MS;
            let revert = ForceChargeRevert {
                started_at_ms: now_ms,
                external_owner: None,
                force_charge_slot_end_ms: None,
                enable_charge: false,
                enable_charge_target: false,
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN1".into(),
                firmware_version: "400".into(),
                enable_discharge: false,
                target_soc: 60,
                charge_slot_1_target_soc: None,
                battery_power_mode: 1,
                charge_rate: None,
                charge_slot_1_start: None,
                charge_slot_1_end: None,
                three_phase_force_charge_enable: None,
                three_phase_ac_charge_enable: None,
                battery_pause_mode: Some(0),
            };
            *state.force_charge_revert.lock().await = Some(revert.clone());
            *state.force_charge_restoration.lock().await = Some(ForceRestorationRequest {
                requested_at_ms: now_ms,
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN1".into(),
                firmware_version: "400".into(),
            });

            let same_second = (now_ms / 1000) * 1000; // snapshot stamp within second N
            assert!(same_second <= now_ms, "same-second stamp cannot confirm");
            let mut snapshot = InverterSnapshot {
                device_type: DeviceType::Gen2Hybrid,
                inverter_serial: "SN1".into(),
                firmware_version: "400".into(),
                // Flag-off restoration normalizes the effective target to 100.
                target_soc: 100,
                battery_power_mode: 1,
                timestamp: same_second / 1000,
                ..Default::default()
            };
            clear_confirmed_force_restorations(&state, &snapshot).await;
            assert!(
                state.force_charge_revert.lock().await.is_some(),
                "a snapshot from the request's own second must never confirm"
            );

            snapshot.timestamp = (now_ms / 1000) + 1;
            clear_confirmed_force_restorations(&state, &snapshot).await;
            assert!(state.force_charge_revert.lock().await.is_none());
        })
        .await;
    }

    /// After exact expiry restoration readback the pause start row becomes
    /// inactive, its recovery is cleared, a NEW pause can be reserved, and
    /// the completed row still replays but no longer blocks battery controls.
    #[tokio::test]
    async fn pause_expiry_release_allows_a_new_pause_and_keeps_replay() {
        with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let now_ms = FIXED_NOW_MS;
            let command_id = match state
                .command_ledger
                .reserve_pause_start(
                    "fp",
                    "pause_both",
                    "both",
                    30,
                    "expiry-key",
                    now_ms - 31 * 60_000,
                )
                .unwrap()
            {
                crate::server::external_commands::Reservation::Accepted { command_id } => {
                    command_id
                }
                other => panic!("expected accepted, got {other:?}"),
            };
            let revert = PauseModeRevert {
                started_at_ms: now_ms - 31 * 60_000,
                expires_at_ms: now_ms - 60_000,
                command_id: Some(command_id.clone()),
                restoring: false,
                restoration_requested_at_ms: None,
                external_owner: Some("fp".into()),
                device_type: DeviceType::AllInOne3_6kW,
                inverter_serial: "AIO-TEST".into(),
                firmware_version: "400".into(),
                requested_mode: 3,
                requested_slot_start: 1234,
                requested_slot_end: 1304,
                battery_pause_mode: 0,
                battery_pause_slot_start: 0,
                battery_pause_slot_end: 0,
                registers_observed_at: now_ms - 32 * 60_000,
            };
            *state.pause_mode_revert.lock().await = Some(revert.clone());
            state
                .command_ledger
                .record_recovery(&command_id, &serde_json::to_string(&revert).unwrap())
                .unwrap();
            state
                .command_ledger
                .mark_state(&command_id, "queued")
                .unwrap();

            // Expiry queues the restoration attempt and persists ownership.
            expire_native_pause_if_needed_at(&state, &pause_test_snapshot(), now_ms).await;
            assert_eq!(state.pending_writes.lock().await.len(), 1);
            state.pending_writes.lock().await.clear();

            // A causally fresh snapshot decoding the restored baseline
            // confirms the restoration: in-memory owner cleared, durable
            // recovery released.
            let mut snapshot = InverterSnapshot {
                device_type: DeviceType::AllInOne3_6kW,
                inverter_serial: "AIO-TEST".into(),
                firmware_version: "400".into(),
                battery_pause_mode_raw: Some(0),
                battery_pause_slot_start_raw: Some(0),
                battery_pause_slot_end_raw: Some(0),
                timestamp: (now_ms / 1000) + 1,
                ..Default::default()
            };
            snapshot.battery_pause_registers_observed_at = Some(snapshot.timestamp);
            clear_confirmed_pause_restoration(&state, &snapshot).await;
            assert!(state.pause_mode_revert.lock().await.is_none());
            assert!(!state.command_ledger.has_active_start("pause_both").unwrap());

            // The completed command still replays its stored response...
            // (reserved again under the same scope, finished row replays)
            // ...and nothing blocks battery controls any more.
            assert!(!state.command_ledger.has_active_battery_control().unwrap());

            // A brand-new pause can be reserved and started: the released
            // active-action slot is free.
            let second = match state
                .command_ledger
                .reserve_pause_start("fp", "pause_both", "both", 15, "expiry-key-2", now_ms)
                .unwrap()
            {
                crate::server::external_commands::Reservation::Accepted { command_id } => {
                    command_id
                }
                other => panic!("expected a fresh acceptance, got {other:?}"),
            };
            assert_ne!(second, command_id);
            assert!(state.command_ledger.has_active_battery_control().unwrap());
        })
        .await;
    }

    #[tokio::test]
    async fn current_owner_keeps_explicit_export_pause_above_automation() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let snapshot = InverterSnapshot {
                battery_mode: BatteryMode::ExportPaused,
                agile_active: true,
                ..Default::default()
            };
            *state.latest_snapshot.lock().await = Some(snapshot);

            assert_eq!(
                super::current_discharge_control_owner(&state).await,
                Some(DischargeControlOwner::ExplicitPause)
            );
        })
        .await;
    }

    #[tokio::test]
    async fn drain_signals_ok_when_all_writes_succeed() {
        use crate::inverter::encoder::{RegisterWrite, WriteOutcome};
        use crate::inverter::poll::{drain_write_batches_with_gap, PendingWriteBatch};
        use crate::modbus::client::tests::{setup_client_with_server, MockResponse};
        use tokio::sync::oneshot;

        let writes = vec![
            RegisterWrite {
                address: 27,
                value: 1,
            },
            RegisterWrite {
                address: 59,
                value: 0,
            },
            RegisterWrite {
                address: 110,
                value: 100,
            },
        ];
        let responses: Vec<MockResponse> = writes
            .iter()
            .map(|w| MockResponse::Raw(write_ack_frame(w.address, w.value)))
            .collect();
        let (_port, _server, mut client) = setup_client_with_server(responses).await;

        let (tx, rx) = oneshot::channel();
        let batch = PendingWriteBatch {
            command_id: None,
            writes,
            completion: Some(tx),
            policy: Default::default(),
            owner: None,
        };
        let landed =
            drain_write_batches_with_gap(&mut client, vec![batch], Duration::from_millis(1)).await;

        assert_eq!(rx.await.unwrap(), WriteOutcome::Ok);
        assert_eq!(landed.len(), 3);
    }

    #[tokio::test]
    async fn draining_writes_marks_the_schedule_watch_but_an_empty_drain_does_not() {
        // Issue #397: a HEM write may be the user's own schedule change, so a
        // reconnect before it settles must not read as a dongle reset.
        use crate::inverter::encoder::RegisterWrite;
        use crate::inverter::poll::PendingWriteBatch;
        use crate::inverter::schedule_reset::{KnownSchedule, WatchAction};
        use crate::modbus::client::tests::{setup_client_with_server, MockResponse};

        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = Arc::new(AppState::new());
            let mut stored = InverterSnapshot {
                device_type: DeviceType::Gen3Hybrid,
                device_type_code: "2201".into(),
                battery_power_mode: 1,
                ..Default::default()
            };
            stored.charge_slots[0].enabled = true;
            stored.charge_slots[0].end_hour = 5;
            let mut empty = stored.clone();
            empty.charge_slots[0].enabled = false;
            empty.charge_slots[0].end_hour = 0;
            let after_reset_reads = |state: &Arc<AppState>| {
                let state = state.clone();
                let empty = empty.clone();
                async move {
                    let mut watch = state.schedule_watch.lock().await;
                    let mut actions = Vec::new();
                    for i in 0..3 {
                        actions.extend(watch.observe(&empty, 2_000 + i * 10, true, 10));
                    }
                    actions
                }
            };
            let seed = |state: &Arc<AppState>| {
                let state = state.clone();
                let stored = stored.clone();
                async move {
                    let mut watch = state.schedule_watch.lock().await;
                    watch.ensure_loaded(Some(&KnownSchedule::from_snapshot(&stored, 1)), None);
                    watch.observe(&stored, 1_000, true, 10);
                }
            };

            let (_port, _server, mut client) = setup_client_with_server(vec![]).await;
            // Nothing queued: the drain doesn't count as a write.
            seed(&state).await;
            drain_write_batches(&state, &mut client, Vec::new(), Duration::from_millis(1)).await;
            let actions = after_reset_reads(&state).await;
            assert!(
                actions
                    .iter()
                    .any(|a| matches!(a, WatchAction::Detected(_))),
                "{actions:?}"
            );

            // A queued write: the same reconnect is the user's change.
            let state = Arc::new(AppState::new());
            seed(&state).await;
            let write = RegisterWrite {
                address: 27,
                value: 1,
            };
            let (_port, _server, mut client) = setup_client_with_server(vec![MockResponse::Raw(
                write_ack_frame(write.address, write.value),
            )])
            .await;
            let batch = PendingWriteBatch {
                command_id: None,
                writes: vec![write],
                completion: None,
                policy: Default::default(),
                owner: None,
            };
            drain_write_batches(&state, &mut client, vec![batch], Duration::from_millis(1)).await;
            let actions = after_reset_reads(&state).await;
            assert!(
                !actions
                    .iter()
                    .any(|a| matches!(a, WatchAction::Detected(_))),
                "{actions:?}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn drain_fail_fast_skips_writes_after_first_failure() {
        // Code-review blocker: a failed slot write must prevent all later
        // export-arm writes. A FailFast batch stops at the first rejected
        // register; the remaining writes are never sent, and the completion
        // channel reports the failure.
        use crate::inverter::encoder::{RegisterWrite, WriteOutcome};
        use crate::inverter::poll::{
            drain_write_batches_with_gap, PendingWriteBatch, WriteBatchPolicy,
        };
        use crate::modbus::client::tests::{setup_client_with_server, MockResponse};
        use tokio::sync::oneshot;

        // write1 (reg 56, slot start) is rejected with a code-0 exception
        // and retried 5× inside write_register before surfacing. Under
        // FailFast, write2 (reg 27, the export-arm mode write) must NEVER
        // be attempted — total requests: 6.
        let exc = MockResponse::Exception {
            slave: 0x11,
            function: 0x06,
            code: 0,
        };
        let responses = vec![
            exc.clone(),
            exc.clone(),
            exc.clone(),
            exc.clone(),
            exc.clone(),
            exc,
        ];
        let (_port, _server, mut client) = setup_client_with_server(responses).await;

        let writes = vec![
            RegisterWrite {
                address: 56,
                value: 1600,
            },
            RegisterWrite {
                address: 27,
                value: 0,
            },
        ];
        let (tx, rx) = oneshot::channel();
        let batch = PendingWriteBatch {
            command_id: None,
            writes,
            completion: Some(tx),
            policy: WriteBatchPolicy::FailFast,
            owner: None,
        };
        drain_write_batches_with_gap(&mut client, vec![batch], Duration::from_millis(1)).await;

        match rx.await.unwrap() {
            WriteOutcome::Failed { address, .. } => {
                assert_eq!(address, 56, "should report the failing slot register");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        // The mock server responds strictly in order and closes once the
        // scripted responses are exhausted: if the drain had attempted the
        // reg-27 write after the failure, the client would have hit the
        // closed socket and the drain call itself would surface the error
        // path (or panic the connection task). Reaching here means the
        // remaining writes were skipped.
    }

    #[tokio::test]
    async fn fallback_repair_stops_after_failed_slot_clear() {
        use crate::inverter::encoder::RegisterWrite;
        use crate::inverter::poll::write_registers_fail_fast_with_gap;
        use crate::modbus::client::tests::{setup_client_with_server, MockResponse};

        // The slot clear is retried six times and rejected. No responses are
        // provided for HR59/HR27, so reaching the assertion proves the repair
        // stopped before attempting either unsafe trailing write.
        let exception = MockResponse::Exception {
            slave: 0x11,
            function: 0x06,
            code: 0,
        };
        let responses = vec![exception; 6];
        let (_port, _server, mut client) = setup_client_with_server(responses).await;
        let writes = vec![
            RegisterWrite {
                address: 56,
                value: 0,
            },
            RegisterWrite {
                address: 59,
                value: 0,
            },
            RegisterWrite {
                address: 27,
                value: 1,
            },
        ];

        let succeeded = write_registers_fail_fast_with_gap(
            &mut client,
            &writes,
            "test fallback repair",
            Duration::from_millis(1),
        )
        .await;

        assert!(!succeeded);
    }

    #[tokio::test]
    async fn drain_fail_fast_reports_ok_when_all_writes_succeed() {
        use crate::inverter::encoder::{RegisterWrite, WriteOutcome};
        use crate::inverter::poll::{
            drain_write_batches_with_gap, PendingWriteBatch, WriteBatchPolicy,
        };
        use crate::modbus::client::tests::{setup_client_with_server, MockResponse};
        use tokio::sync::oneshot;

        let responses = vec![
            MockResponse::Raw(write_ack_frame(56, 1600)),
            MockResponse::Raw(write_ack_frame(27, 0)),
        ];
        let (_port, _server, mut client) = setup_client_with_server(responses).await;

        let writes = vec![
            RegisterWrite {
                address: 56,
                value: 1600,
            },
            RegisterWrite {
                address: 27,
                value: 0,
            },
        ];
        let (tx, rx) = oneshot::channel();
        let batch = PendingWriteBatch {
            command_id: None,
            writes,
            completion: Some(tx),
            policy: WriteBatchPolicy::FailFast,
            owner: None,
        };
        drain_write_batches_with_gap(&mut client, vec![batch], Duration::from_millis(1)).await;

        assert_eq!(rx.await.unwrap(), WriteOutcome::Ok);
    }

    #[tokio::test]
    async fn drain_signals_first_failing_register() {
        use crate::inverter::encoder::{RegisterWrite, WriteOutcome};
        use crate::inverter::poll::{drain_write_batches_with_gap, PendingWriteBatch};
        use crate::modbus::client::tests::{setup_client_with_server, MockResponse};
        use tokio::sync::oneshot;

        // write1 (reg 27) is acked; write2 (reg 110) is rejected with a
        // code-0 exception, retried 5× inside write_register then surfaced.
        // Total requests: 1 (write1) + 6 (write2 attempts) = 7.
        let exc = MockResponse::Exception {
            slave: 0x11,
            function: 0x06,
            code: 0,
        };
        let responses = vec![
            MockResponse::Raw(write_ack_frame(27, 1)),
            exc.clone(),
            exc.clone(),
            exc.clone(),
            exc.clone(),
            exc.clone(),
            exc,
        ];
        let (_port, _server, mut client) = setup_client_with_server(responses).await;

        let writes = vec![
            RegisterWrite {
                address: 27,
                value: 1,
            },
            RegisterWrite {
                address: 110,
                value: 100,
            },
        ];
        let (tx, rx) = oneshot::channel();
        let batch = PendingWriteBatch {
            command_id: None,
            writes,
            completion: Some(tx),
            policy: Default::default(),
            owner: None,
        };
        let landed =
            drain_write_batches_with_gap(&mut client, vec![batch], Duration::from_millis(1)).await;
        // Only the acknowledged write is reported as landed (issue #434: a
        // top-up's baseline takes in only what reached the inverter).
        assert_eq!(
            landed,
            vec![RegisterWrite {
                address: 27,
                value: 1
            }]
        );

        match rx.await.unwrap() {
            WriteOutcome::Failed {
                address,
                value,
                error,
            } => {
                assert_eq!(address, 110, "should report the failing register");
                assert_eq!(value, 100);
                assert!(
                    error.contains("code 0"),
                    "error should carry the exception detail, got: {error}"
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn drain_reports_first_failure_not_a_later_one() {
        // Two writes both rejected: the reported register must be the FIRST
        // failure, not the last — this is the `first_failure.is_none()` guard.
        use crate::inverter::encoder::{RegisterWrite, WriteOutcome};
        use crate::inverter::poll::{drain_write_batches_with_gap, PendingWriteBatch};
        use crate::modbus::client::tests::{setup_client_with_server, MockResponse};
        use tokio::sync::oneshot;

        // A single exception response cycles across every retry of both
        // writes (12 requests total), so both registers are rejected.
        let responses = vec![MockResponse::Exception {
            slave: 0x11,
            function: 0x06,
            code: 0,
        }];
        let (_port, _server, mut client) = setup_client_with_server(responses).await;

        let writes = vec![
            RegisterWrite {
                address: 27,
                value: 1,
            },
            RegisterWrite {
                address: 110,
                value: 100,
            },
        ];
        let (tx, rx) = oneshot::channel();
        let batch = PendingWriteBatch {
            command_id: None,
            writes,
            completion: Some(tx),
            policy: Default::default(),
            owner: None,
        };
        drain_write_batches_with_gap(&mut client, vec![batch], Duration::from_millis(1)).await;

        match rx.await.unwrap() {
            WriteOutcome::Failed { address, .. } => {
                assert_eq!(
                    address, 27,
                    "must report the FIRST failing register, not the last (110)"
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn drain_handles_fire_and_forget_batch_without_completion() {
        // A batch with no completion channel (the legacy fire-and-forget path
        // used by every other control endpoint) must still execute its writes
        // and must not hang or panic trying to signal an outcome.
        use crate::inverter::encoder::RegisterWrite;
        use crate::inverter::poll::{drain_write_batches_with_gap, PendingWriteBatch};
        use crate::modbus::client::tests::{setup_client_with_server, MockResponse};

        let writes = vec![
            RegisterWrite {
                address: 27,
                value: 1,
            },
            RegisterWrite {
                address: 110,
                value: 100,
            },
        ];
        let responses = vec![
            MockResponse::Raw(write_ack_frame(27, 1)),
            MockResponse::Raw(write_ack_frame(110, 100)),
        ];
        let (_port, _server, mut client) = setup_client_with_server(responses).await;

        let batch = PendingWriteBatch {
            command_id: None,
            writes,
            completion: None,
            policy: Default::default(),
            owner: None,
        };
        // No rx to await — just confirm this returns without hanging.
        drain_write_batches_with_gap(&mut client, vec![batch], Duration::from_millis(1)).await;
    }

    /// Issue #428: a write the client refuses (a Gateway battery register)
    /// never reached the dongle, so it needs no recovery gap. Sleeping one
    /// per refused write would stall the poll loop for nothing.
    #[tokio::test(start_paused = true)]
    async fn drain_skips_the_gap_after_a_refused_write() {
        use crate::inverter::encoder::RegisterWrite;
        use crate::inverter::poll::{drain_write_batches_with_gap, PendingWriteBatch};

        let mut client = ModbusClient::new("127.0.0.1", 8899, "TEST123456");
        client.set_write_device(DeviceType::Gateway);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let batch = PendingWriteBatch {
            command_id: None,
            writes: [110, 111, 116]
                .into_iter()
                .map(|address| RegisterWrite { address, value: 50 })
                .collect(),
            completion: Some(tx),
            policy: WriteBatchPolicy::ContinueOnError,
            owner: None,
        };
        let start = tokio::time::Instant::now();
        drain_write_batches_with_gap(&mut client, vec![batch], Duration::from_secs(10)).await;
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "slept {:?} for writes that were never sent",
            start.elapsed()
        );
        assert!(matches!(
            rx.await.unwrap(),
            WriteOutcome::Failed { address: 110, .. }
        ));
    }

    #[tokio::test]
    async fn drain_skips_trailing_sleep_when_outcome_awaited() {
        // The trailing inter-write gap after the final write is skipped for an
        // awaited batch (faster API response) but kept for fire-and-forget.
        // With a 200 ms gap, an awaited 2-write batch sleeps once (~200 ms)
        // while a fire-and-forget one sleeps twice (~400 ms) — a robust gap
        // to assert against without a slow test.
        use crate::inverter::encoder::RegisterWrite;
        use crate::inverter::poll::{drain_write_batches_with_gap, PendingWriteBatch};
        use crate::modbus::client::tests::{setup_client_with_server, MockResponse};
        use std::time::Instant;
        use tokio::sync::oneshot;

        let gap = Duration::from_millis(200);

        // Awaited: 2 writes → 1 inter-write sleep (after write 1), no trailing.
        let responses = vec![
            MockResponse::Raw(write_ack_frame(27, 1)),
            MockResponse::Raw(write_ack_frame(110, 100)),
        ];
        let (_port, _server, mut client) = setup_client_with_server(responses).await;
        let (tx, _rx) = oneshot::channel();
        let batch = PendingWriteBatch {
            command_id: None,
            writes: vec![
                RegisterWrite {
                    address: 27,
                    value: 1,
                },
                RegisterWrite {
                    address: 110,
                    value: 100,
                },
            ],
            completion: Some(tx),
            policy: Default::default(),
            owner: None,
        };
        let awaited_start = Instant::now();
        drain_write_batches_with_gap(&mut client, vec![batch], gap).await;
        let awaited_elapsed = awaited_start.elapsed();

        // Fire-and-forget: 2 writes → sleep after write 1 AND trailing sleep.
        let responses = vec![
            MockResponse::Raw(write_ack_frame(27, 1)),
            MockResponse::Raw(write_ack_frame(110, 100)),
        ];
        let (_port, _server, mut client) = setup_client_with_server(responses).await;
        let batch = PendingWriteBatch {
            command_id: None,
            writes: vec![
                RegisterWrite {
                    address: 27,
                    value: 1,
                },
                RegisterWrite {
                    address: 110,
                    value: 100,
                },
            ],
            completion: None,
            policy: Default::default(),
            owner: None,
        };
        let fire_forget_start = Instant::now();
        drain_write_batches_with_gap(&mut client, vec![batch], gap).await;
        let fire_forget_elapsed = fire_forget_start.elapsed();

        assert!(
            awaited_elapsed < Duration::from_millis(300),
            "awaited batch should skip the trailing sleep (~1 gap), took {awaited_elapsed:?}"
        );
        assert!(
            fire_forget_elapsed > Duration::from_millis(350),
            "fire-and-forget batch should keep the trailing sleep (~2 gaps), took {fire_forget_elapsed:?}"
        );
    }

    // ==================================================================
    // End-to-end first poll cycle against a keyed Modbus mock.
    // ==================================================================

    /// Respond to every read by its requested `(slave, function, base, count)`
    /// rather than relying on response order. This mirrors a dongle's register
    /// map closely enough to drive the real connect → warmup → decode →
    /// sanitize → broadcast path without a live inverter.
    async fn run_keyed_register_mock(listener: tokio::net::TcpListener) {
        run_keyed_register_mock_inner(listener, false).await;
    }

    /// Variant serving plausible Gateway registers (DTC, battery config,
    /// grid voltage) so gateway-scope tests see a device the sanitizer has
    /// nothing to correct.
    async fn run_keyed_register_mock_gateway(listener: tokio::net::TcpListener) {
        run_keyed_register_mock_inner(listener, true).await;
    }

    async fn run_keyed_register_mock_inner(listener: tokio::net::TcpListener, gateway: bool) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (mut stream, _) = listener.accept().await.unwrap();
        loop {
            let mut header = [0u8; 6];
            if stream.read_exact(&mut header).await.is_err() {
                break;
            }
            let length = u16::from_be_bytes([header[4], header[5]]) as usize;
            let mut body = vec![0u8; length];
            if stream.read_exact(&mut body).await.is_err() {
                break;
            }

            let mut frame = header.to_vec();
            frame.extend_from_slice(&body);
            let decoded = match crate::modbus::framer::decode_frame(&frame) {
                Ok(decoded) => decoded,
                Err(_) => break,
            };
            if decoded.payload.len() < 4 {
                break;
            }

            let base = u16::from_be_bytes([decoded.payload[0], decoded.payload[1]]);
            let count = u16::from_be_bytes([decoded.payload[2], decoded.payload[3]]) as usize;
            let mut data = vec![0u16; count];

            // Safe, deliberately boring telemetry for the first standard input
            // block. Unknown(0) at HR(0) avoids an immediate model-specific
            // re-poll, while the rest of the values pass absolute sanitization.
            if decoded.function == 4 && decoded.slave == 0x32 && base == 60 {
                // LV BMS IR(103): maximum battery temperature, /10 °C.
                if count > 43 {
                    data[43] = 250;
                }
            }
            if decoded.function == 4 && decoded.slave == 0x11 && base == 0 {
                if count > 5 {
                    data[5] = 2300; // 230.0 V
                }
                if count > 13 {
                    data[13] = 5000; // 50.00 Hz
                }
                if count > 41 {
                    data[41] = 250; // 25.0 °C
                }
                if count > 50 {
                    data[50] = 4800; // 48.0 V
                }
                if count > 56 {
                    data[56] = 250; // 25.0 °C
                }
                if count > 59 {
                    data[59] = 50; // 50% SOC
                }
            }
            if gateway {
                // Gateway: plausible DTC + eco mode so the loop detects and
                // locks the device type instead of seeing Unknown(0).
                if decoded.function == 3 && base == 0 {
                    if count > 0 {
                        data[0] = 0x7001; // Gateway DTC
                    }
                    if count > 27 {
                        data[27] = 1; // battery mode: eco
                    }
                }
                // Plausible battery config (HR 110/111/112/116 live in the
                // HR 60-119 block) so the sanitizer has nothing to clamp.
                if decoded.function == 3 && base == 60 {
                    if count > 50 {
                        data[50] = 4; // HR 110 battery reserve 4%
                    }
                    if count > 51 {
                        data[51] = 50; // HR 111 charge rate 50%
                    }
                    if count > 52 {
                        data[52] = 50; // HR 112 discharge rate 50%
                    }
                    if count > 56 {
                        data[56] = 100; // HR 116 charge target 100%
                    }
                }
                // Gateway aggregation bank: a plausible grid voltage so the
                // sanitizer's voltage range check passes.
                if decoded.function == 4 && base == 1600 && count > 8 {
                    data[8] = 2410; // IR(1608) v_grid = 241.0 V
                }
            }

            // Read responses contain the serial prefix, start register, count,
            // then the returned register values. This is the exact frame shape
            // consumed by ModbusClient's response parser.
            let mut payload = Vec::with_capacity(14 + count * 2);
            payload.extend_from_slice(b"TEST123456");
            payload.extend_from_slice(&base.to_be_bytes());
            payload.extend_from_slice(&(count as u16).to_be_bytes());
            for value in data {
                payload.extend_from_slice(&value.to_be_bytes());
            }
            let response = crate::modbus::framer::encode_frame(
                "TEST123456",
                decoded.slave,
                decoded.function,
                &payload,
            );
            if stream.write_all(&response).await.is_err() {
                break;
            }
        }
    }

    #[tokio::test]
    async fn poll_loop_broadcasts_first_sanitized_snapshot_from_mock_dongle() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(run_keyed_register_mock(listener));

            let state = Arc::new(AppState::new());
            {
                let mut settings = state.settings.lock().await;
                settings.host = "127.0.0.1".to_string();
                settings.port = port;
                settings.serial = "TEST123456".to_string();
                settings.interval_secs = 1;
            }

            let poll_task = tokio::spawn(run_poll_loop(state.clone()));
            let snapshot = tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    if let Some(snapshot) = state.latest_snapshot.lock().await.clone() {
                        break snapshot;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("poll loop did not broadcast a snapshot");

            poll_task.abort();
            server.abort();

            assert_eq!(snapshot.soc, 50);
            assert_eq!(snapshot.grid_voltage, 230.0);
            assert_eq!(snapshot.grid_frequency, 50.0);
            assert_eq!(snapshot.battery_temperature, 25.0);
            assert_eq!(snapshot.device_type_code, "0000");
        })
        .await;
    }

    /// One decoded read request, as a scripted mock sees it.
    struct ReadRequest {
        function: u8,
        base: u16,
        count: usize,
    }

    type RegisterScript = Arc<dyn Fn(&ReadRequest) -> Vec<u16> + Send + Sync>;

    /// Like `run_keyed_register_mock`, but the register contents come from a
    /// script the test can change while the session is running, and it keeps
    /// accepting connections so a forced reconnect does not hang the test.
    async fn run_scripted_register_mock(listener: tokio::net::TcpListener, script: RegisterScript) {
        run_refusing_register_mock(listener, script, Arc::new(|_| false)).await;
    }

    /// [`run_scripted_register_mock`] that answers the reads `refuse` picks
    /// with a Modbus exception (illegal data address) instead of data, as an
    /// old dongle does for a register it doesn't serve.
    async fn run_refusing_register_mock(
        listener: tokio::net::TcpListener,
        script: RegisterScript,
        refuse: Arc<dyn Fn(&ReadRequest) -> bool + Send + Sync>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            loop {
                let mut header = [0u8; 6];
                if stream.read_exact(&mut header).await.is_err() {
                    break;
                }
                let length = u16::from_be_bytes([header[4], header[5]]) as usize;
                let mut body = vec![0u8; length];
                if stream.read_exact(&mut body).await.is_err() {
                    break;
                }
                let mut frame = header.to_vec();
                frame.extend_from_slice(&body);
                let Ok(decoded) = crate::modbus::framer::decode_frame(&frame) else {
                    break;
                };
                if decoded.payload.len() < 4 {
                    break;
                }
                let base = u16::from_be_bytes([decoded.payload[0], decoded.payload[1]]);
                let count = u16::from_be_bytes([decoded.payload[2], decoded.payload[3]]) as usize;
                let request = ReadRequest {
                    function: decoded.function,
                    base,
                    count,
                };
                if refuse(&request) {
                    let mut payload = b"TEST123456".to_vec();
                    payload.push(2); // illegal data address
                    let response = crate::modbus::framer::encode_frame(
                        "TEST123456",
                        decoded.slave,
                        decoded.function | 0x80,
                        &payload,
                    );
                    if stream.write_all(&response).await.is_err() {
                        break;
                    }
                    continue;
                }
                let mut data = script(&request);
                data.resize(count, 0);

                let mut payload = Vec::with_capacity(14 + count * 2);
                payload.extend_from_slice(b"TEST123456");
                payload.extend_from_slice(&base.to_be_bytes());
                payload.extend_from_slice(&(count as u16).to_be_bytes());
                for value in data {
                    payload.extend_from_slice(&value.to_be_bytes());
                }
                let response = crate::modbus::framer::encode_frame(
                    "TEST123456",
                    decoded.slave,
                    decoded.function,
                    &payload,
                );
                if stream.write_all(&response).await.is_err() {
                    break;
                }
            }
        }
    }

    /// Plausible healthy registers for any block, with the device type code
    /// (HR 0) and ARM firmware (HR 21) chosen by the caller.
    fn healthy_registers(req: &ReadRequest, dtc: u16, arm_fw: u16) -> Vec<u16> {
        let mut data = vec![0u16; req.count];
        let mut set = |idx: usize, value: u16| {
            if idx < data.len() {
                data[idx] = value;
            }
        };
        match (req.function, req.base) {
            (4, 0) => {
                set(5, 2300); // 230.0 V
                set(13, 5000); // 50.00 Hz
                set(41, 250); // 25.0 C inverter
                set(50, 4800); // 48.0 V battery
                set(56, 250); // 25.0 C battery
                set(59, 50); // 50% SOC
            }
            (4, 60) => set(43, 250),
            (3, 0) => {
                set(0, dtc);
                set(21, arm_fw);
                set(27, 1); // eco
            }
            (3, 60) => {
                set(50, 4); // reserve
                set(51, 50); // charge rate
                set(52, 50); // discharge rate
                set(56, 100); // charge target
            }
            _ => {}
        }
        data
    }

    /// Settings pointing the poll loop at a mock on `port`.
    async fn point_at_mock(state: &AppState, port: u16) {
        let mut settings = state.settings.lock().await;
        settings.host = "127.0.0.1".to_string();
        settings.port = port;
        settings.serial = "TEST123456".to_string();
        settings.interval_secs = 1;
    }

    /// Collect the next `n` snapshot broadcasts, failing the test on timeout.
    async fn next_snapshots(
        rx: &mut tokio::sync::broadcast::Receiver<PollMessage>,
        n: usize,
    ) -> Vec<InverterSnapshot> {
        let mut out = Vec::new();
        tokio::time::timeout(Duration::from_secs(40), async {
            while out.len() < n {
                match rx.recv().await {
                    Ok(PollMessage::Snapshot(snap)) => out.push(*snap),
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("only {} of {n} snapshots arrived", out.len()));
        out
    }

    /// Install a log-capturing subscriber for the current thread (the test
    /// runtime is single-threaded, so the spawned poll loop logs into it too).
    fn capture_logs() -> (
        Arc<crate::server::logs::LogRing>,
        tracing::dispatcher::DefaultGuard,
    ) {
        use tracing_subscriber::layer::SubscriberExt;
        let ring = Arc::new(crate::server::logs::LogRing::new(2000));
        ring.min_level
            .store(3, std::sync::atomic::Ordering::Relaxed); // DEBUG
        let subscriber = tracing_subscriber::Registry::default()
            .with(crate::server::logs::LogCaptureLayer::new(ring.clone()));
        let guard =
            tracing::dispatcher::set_default(&tracing::dispatcher::Dispatch::new(subscriber));
        (ring, guard)
    }

    fn count_logs(ring: &crate::server::logs::LogRing, needle: &str) -> usize {
        ring.read_all()
            .iter()
            .filter(|l| l.contains(needle))
            .count()
    }

    /// A register that reads healthy, then (when the flag flips) returns
    /// plausible-looking corrupt values for a few fields. They pass the
    /// block-level fingerprint filter, so only the sanitizer can stop them.
    #[tokio::test]
    async fn poll_loop_never_broadcasts_corrupt_registers_that_pass_the_block_filter() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let corrupt = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let script: RegisterScript = {
                let corrupt = corrupt.clone();
                Arc::new(move |req: &ReadRequest| {
                    let mut data = healthy_registers(req, 0x2001, 352);
                    if corrupt.load(std::sync::atomic::Ordering::Relaxed)
                        && req.function == 4
                        && req.base == 0
                        && data.len() > 59
                    {
                        data[5] = 0xFFFF; // 6553.5 V
                        data[13] = 0xFFFF; // 655.35 Hz
                        data[41] = 2390; // 239.0 C inverter
                        data[59] = 200; // SOC 200%
                    }
                    data
                })
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(run_scripted_register_mock(listener, script));

            let state = Arc::new(AppState::new());
            point_at_mock(&state, port).await;
            let mut rx = state.tx.subscribe();
            let poll_task = tokio::spawn(run_poll_loop(state.clone()));

            // Establish a healthy baseline first: connect, warmup, grace.
            let healthy = next_snapshots(&mut rx, 6).await;
            let baseline = healthy.last().unwrap().clone();
            assert_eq!(baseline.grid_voltage, 230.0);
            assert_eq!(baseline.soc, 50);

            corrupt.store(true, std::sync::atomic::Ordering::Relaxed);
            let after = next_snapshots(&mut rx, 4).await;
            poll_task.abort();
            server.abort();

            for (i, snap) in after.iter().enumerate() {
                assert_eq!(snap.grid_voltage, 230.0, "snapshot {i}: voltage leaked");
                assert_eq!(snap.grid_frequency, 50.0, "snapshot {i}: frequency leaked");
                assert_eq!(snap.soc, 50, "snapshot {i}: SOC leaked");
                assert!(
                    snap.inverter_temperature < 100.0,
                    "snapshot {i}: temperature leaked ({})",
                    snap.inverter_temperature
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn poll_loop_logs_how_a_known_model_was_identified_once() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let (ring, _guard) = capture_logs();
            let script: RegisterScript =
                Arc::new(|req: &ReadRequest| healthy_registers(req, 0x2001, 352));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(run_scripted_register_mock(listener, script));

            let state = Arc::new(AppState::new());
            point_at_mock(&state, port).await;
            let mut rx = state.tx.subscribe();
            let poll_task = tokio::spawn(run_poll_loop(state.clone()));
            let snaps = next_snapshots(&mut rx, 4).await;
            poll_task.abort();
            server.abort();

            // 0x2001 + ARM FW 352 refines to Gen 3.
            assert_eq!(snaps.last().unwrap().device_type, DeviceType::Gen3Hybrid);
            assert_eq!(
                count_logs(&ring, "Model detection: HR(0)/ARM firmware decoded"),
                1,
                "identification is logged once per session, not per poll"
            );
            let line = ring
                .read_all()
                .into_iter()
                .find(|l| l.contains("Model detection: HR(0)/ARM firmware decoded"))
                .unwrap();
            for expected in ["0x2001", "firmware=352", "Exact", "Gen3Hybrid"] {
                assert!(line.contains(expected), "missing {expected} in: {line}");
            }
            assert_eq!(
                count_logs(&ring, "not a known code"),
                0,
                "an exact DTC must not raise the prefix-fallback warning"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn poll_loop_warns_once_about_an_unrecognised_device_code() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let (ring, _guard) = capture_logs();
            // 0x4101 is a Commercial AIO code: it must stay unidentified.
            let script: RegisterScript =
                Arc::new(|req: &ReadRequest| healthy_registers(req, 0x4101, 352));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(run_scripted_register_mock(listener, script));

            let state = Arc::new(AppState::new());
            point_at_mock(&state, port).await;
            let mut rx = state.tx.subscribe();
            let poll_task = tokio::spawn(run_poll_loop(state.clone()));
            let snaps = next_snapshots(&mut rx, 4).await;
            poll_task.abort();
            server.abort();

            assert!(matches!(
                snaps.last().unwrap().device_type,
                DeviceType::Unknown(0x4101)
            ));
            assert_eq!(
                count_logs(&ring, "unrecognised HR(0) device type code"),
                1,
                "a persistently unknown code is warned about once, not every poll"
            );
            assert_eq!(count_logs(&ring, "HR(0)/ARM firmware decoded"), 0);
            assert_eq!(count_logs(&ring, "Device model identified"), 0);
            assert!(count_logs(&ring, "0x4101") >= 1);
        })
        .await;
    }

    /// Issue #433: a Gen1 on the old 4xx firmware refuses the HR 318 read.
    /// The probe backs off after three failures in a row, the snapshot says
    /// so, and the charge cap (switched on, SOC well below its cap) reports
    /// `unreadable` instead of `waiting` and writes nothing. Before that the
    /// flag is off: a couple of failures is only a busy dongle.
    #[tokio::test]
    async fn poll_loop_flags_a_gen1_pause_that_cannot_be_read_back() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            // A serial matters: the cap won't record a hold, let alone start
            // one, for an inverter it can't name.
            let script: RegisterScript = Arc::new(|req: &ReadRequest| {
                let mut data = healthy_registers(req, 0x2001, 252);
                if req.function == 3 && req.base == 0 && data.len() > 17 {
                    for (i, pair) in b"CE12345678".chunks(2).enumerate() {
                        data[13 + i] = u16::from_be_bytes([pair[0], pair[1]]);
                    }
                }
                data
            });
            let refused = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let pause_writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let refuse: Arc<dyn Fn(&ReadRequest) -> bool + Send + Sync> = {
                let refused = refused.clone();
                let pause_writes = pause_writes.clone();
                Arc::new(move |req| {
                    // Any write to the pause registers (FC6 to HR 318-320)
                    // is the cap starting; the poll loop drains its write
                    // queue every cycle, so the mock is what sees it.
                    if req.function == 6 && (318..=320).contains(&req.base) {
                        pause_writes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    let pause = req.function == 3 && req.base == 318;
                    if pause {
                        refused.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    pause
                })
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(run_refusing_register_mock(listener, script, refuse));

            let state = Arc::new(AppState::new());
            point_at_mock(&state, port).await;
            state.charge_cap.lock().await.config = crate::inverter::charge_cap::ChargeCapConfig {
                enabled: true,
                // At the mock's 50% SOC: with a readable pause the cap
                // would engage after two readings.
                cap_soc: 50,
                resume_soc: 40,
            };
            let mut rx = state.tx.subscribe();
            let poll_task = tokio::spawn(run_poll_loop(state.clone()));
            let snaps = tokio::time::timeout(Duration::from_secs(120), async {
                let mut seen = Vec::new();
                let mut after_backoff = 0;
                while let Ok(message) = rx.recv().await {
                    if let PollMessage::Snapshot(snapshot) = message {
                        let failing = snapshot.battery_pause_read_failing;
                        seen.push(*snapshot);
                        if failing {
                            after_backoff += 1;
                        }
                        // Watch a few polls past the back-off: a cap that
                        // starts blind would write by then.
                        if after_backoff >= 4 {
                            break;
                        }
                    }
                }
                seen
            })
            .await
            .expect("the pause probe never backed off");
            poll_task.abort();
            server.abort();

            let last = snaps.last().unwrap();
            let first_failing = snaps
                .iter()
                .position(|s| s.battery_pause_read_failing)
                .expect("a snapshot flagged the failing pause");
            assert!(last.battery_pause_read_failing);
            assert_eq!(last.device_type, DeviceType::Gen1Hybrid);
            assert_eq!(last.battery_pause_registers_observed_at, None);
            assert_eq!(last.charge_cap_state, "unreadable");
            assert!(
                snaps[first_failing..]
                    .iter()
                    .all(|s| s.battery_pause_read_failing),
                "once the probe has backed off the flag stays on through the back-off"
            );
            assert!(
                refused.load(std::sync::atomic::Ordering::SeqCst)
                    >= PAUSE_PROBE_MAX_FAILURES as usize,
                "not before {PAUSE_PROBE_MAX_FAILURES} failed reads"
            );
            assert_eq!(
                pause_writes.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "the cap never starts blind"
            );
        })
        .await;
    }

    /// Healthy Gateway registers: its DTC plus a grid voltage in the Gateway
    /// aggregation bank, so the sanitizer has nothing to reject.
    fn gateway_registers(req: &ReadRequest) -> Vec<u16> {
        let mut data = healthy_registers(req, 0x7001, 0);
        if req.function == 4 && req.base == 1600 && data.len() > 8 {
            data[8] = 2410; // IR(1608) v_grid = 241.0 V
        }
        data
    }

    /// Issue #428: on a Gateway the battery automations sit out, as they do
    /// while a calibration cycle runs. Cosy is on with a slot covering the
    /// whole day, so on any other model it writes the charge slot at once;
    /// here it must not even try (the client would refuse every write, and
    /// the user would be told it worked).
    #[tokio::test]
    async fn poll_loop_runs_no_battery_automation_on_a_gateway() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let (ring, _guard) = capture_logs();
            crate::settings::Settings::update(|s| {
                s.cosy_enabled = true;
                s.cosy_slots = vec![crate::settings::CosySlot {
                    enabled: true,
                    start_hour: 0,
                    start_minute: 0,
                    end_hour: 23,
                    end_minute: 59,
                    target_soc: 80,
                }];
            })
            .unwrap();
            let script: RegisterScript = Arc::new(gateway_registers);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(run_scripted_register_mock(listener, script));

            let state = Arc::new(AppState::new());
            point_at_mock(&state, port).await;
            let mut rx = state.tx.subscribe();
            let poll_task = tokio::spawn(run_poll_loop(state.clone()));
            let snaps = next_snapshots(&mut rx, 3).await;
            poll_task.abort();
            server.abort();

            assert_eq!(snaps.last().unwrap().device_type, DeviceType::Gateway);
            assert_eq!(
                count_logs(&ring, "Write refused"),
                0,
                "no automation may attempt a battery write on a Gateway"
            );
            assert_eq!(count_logs(&ring, "Cosy: entering slot"), 0);
        })
        .await;
    }

    /// A new address may be a different device: it starts unrestricted, and
    /// identification sets its limits within a poll.
    #[test]
    fn remembered_write_device_needs_the_same_address() {
        let last = ConfirmedDevice {
            host: "192.168.1.20".into(),
            port: 8899,
            device_type: DeviceType::Gateway,
        };
        assert_eq!(
            remembered_write_device(Some(&last), "192.168.1.20", 8899),
            Some(DeviceType::Gateway)
        );
        assert_eq!(
            remembered_write_device(Some(&last), "192.168.1.21", 8899),
            None
        );
        assert_eq!(
            remembered_write_device(Some(&last), "192.168.1.20", 8898),
            None
        );
        assert_eq!(remembered_write_device(None, "192.168.1.20", 8899), None);
    }

    /// Issue #428: a reconnect starts a new client, and the Gateway is only
    /// re-identified once HR(0) reads back. Until then the client keeps the
    /// write limits of the device last confirmed at the same address, so a
    /// battery write queued in that window is refused rather than sent.
    #[tokio::test]
    async fn poll_loop_keeps_the_gateway_write_limits_across_a_reconnect() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let (ring, _guard) = capture_logs();
            let forget_model = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let script: RegisterScript = {
                let forget_model = forget_model.clone();
                Arc::new(move |req: &ReadRequest| {
                    if forget_model.load(std::sync::atomic::Ordering::Relaxed) {
                        // HR(0) reads 0: the model can't be identified yet.
                        healthy_registers(req, 0, 0)
                    } else {
                        gateway_registers(req)
                    }
                })
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(run_scripted_register_mock(listener, script));

            let state = Arc::new(AppState::new());
            point_at_mock(&state, port).await;
            let mut rx = state.tx.subscribe();
            let poll_task = tokio::spawn(run_poll_loop(state.clone()));
            tokio::time::timeout(Duration::from_secs(40), async {
                while next_snapshots(&mut rx, 1).await[0].device_type != DeviceType::Gateway {}
            })
            .await
            .expect("the Gateway was never identified");

            // Same address, new session that can't identify the model.
            forget_model.store(true, std::sync::atomic::Ordering::Relaxed);
            state.settings.lock().await.version += 1;
            tokio::time::timeout(Duration::from_secs(40), async {
                while next_snapshots(&mut rx, 1).await[0].device_type_code != "0000" {}
            })
            .await
            .expect("the reconnected session never published a snapshot");

            crate::server::api::queue_writes(
                &state,
                vec![crate::inverter::encoder::RegisterWrite {
                    address: crate::modbus::registers::HR_BATTERY_SOC_RESERVE,
                    value: 4,
                }],
            )
            .await;
            next_snapshots(&mut rx, 2).await;
            poll_task.abort();
            server.abort();

            assert!(
                count_logs(&ring, "Write refused") >= 1,
                "the reserve write must be refused, not sent"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn poll_loop_keeps_the_confirmed_model_when_arm_firmware_is_corrupted() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let (ring, _guard) = capture_logs();
            let arm_fw = Arc::new(std::sync::atomic::AtomicU16::new(352));
            let script: RegisterScript = {
                let arm_fw = arm_fw.clone();
                Arc::new(move |req: &ReadRequest| {
                    healthy_registers(
                        req,
                        0x2001,
                        arm_fw.load(std::sync::atomic::Ordering::Relaxed),
                    )
                })
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(run_scripted_register_mock(listener, script));

            let state = Arc::new(AppState::new());
            point_at_mock(&state, port).await;
            let mut rx = state.tx.subscribe();
            let poll_task = tokio::spawn(run_poll_loop(state.clone()));
            let before = next_snapshots(&mut rx, 4).await;
            assert_eq!(before.last().unwrap().device_type, DeviceType::Gen3Hybrid);

            // A corrupt ARM FW would decode this 0x2001 as Gen1.
            arm_fw.store(7, std::sync::atomic::Ordering::Relaxed);
            let after = next_snapshots(&mut rx, 3).await;
            poll_task.abort();
            server.abort();

            for snap in &after {
                assert_eq!(snap.device_type, DeviceType::Gen3Hybrid);
                assert_eq!(snap.device_type_display, "Gen 3 Hybrid");
            }
            assert!(
                count_logs(&ring, "decoded type differs from confirmed model") >= 1,
                "the drift must be visible in the logs"
            );
        })
        .await;
    }

    /// Serves every read with the dongle memory-leak fingerprint planted in
    /// the first standard input block (IR 0–59), and reports each accepted
    /// TCP connection over the channel — one message per session, so the
    /// test can observe the forced reconnect.
    async fn run_fingerprint_mock(
        listener: tokio::net::TcpListener,
        connections: tokio::sync::mpsc::Sender<u32>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut session: u32 = 0;
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            session += 1;
            let _ = connections.send(session).await;
            loop {
                let mut header = [0u8; 6];
                if stream.read_exact(&mut header).await.is_err() {
                    break;
                }
                let length = u16::from_be_bytes([header[4], header[5]]) as usize;
                let mut body = vec![0u8; length];
                if stream.read_exact(&mut body).await.is_err() {
                    break;
                }

                let mut frame = header.to_vec();
                frame.extend_from_slice(&body);
                let decoded = match crate::modbus::framer::decode_frame(&frame) {
                    Ok(decoded) => decoded,
                    Err(_) => break,
                };
                if decoded.payload.len() < 4 {
                    break;
                }

                let base = u16::from_be_bytes([decoded.payload[0], decoded.payload[1]]);
                let count = u16::from_be_bytes([decoded.payload[2], decoded.payload[3]]) as usize;
                let mut data = vec![0u16; count];

                // Six known-leaked values at their characteristic offsets —
                // is_block_suspicious needs more than five.
                if decoded.function == 4 && base == 0 && count == 60 {
                    data[28] = 0x4C32;
                    data[30] = 0xA119;
                    data[31] = 0x34EA;
                    data[32] = 0xE77F;
                    data[33] = 0xD475;
                    data[35] = 0x4500;
                }

                let mut payload = Vec::with_capacity(14 + count * 2);
                payload.extend_from_slice(b"TEST123456");
                payload.extend_from_slice(&base.to_be_bytes());
                payload.extend_from_slice(&(count as u16).to_be_bytes());
                for value in data {
                    payload.extend_from_slice(&value.to_be_bytes());
                }
                let response = crate::modbus::framer::encode_frame(
                    "TEST123456",
                    decoded.slave,
                    decoded.function,
                    &payload,
                );
                if stream.write_all(&response).await.is_err() {
                    break;
                }
            }
        }
    }

    /// The MAX_SUSPICIOUS_CYCLES reconnect contract (review H2): cycles
    /// whose blocks match the dongle memory-leak fingerprint must
    /// accumulate (without broadcasting a snapshot), and once the streak
    /// crosses the threshold the poll loop must force a fresh TCP session.
    /// The old code reset the streak counter on the suspicious cycle
    /// itself, so the reconnect was unreachable and the UI froze on stale
    /// data indefinitely.
    #[tokio::test]
    async fn poll_loop_forces_reconnect_after_persistent_fingerprint_corruption() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (conn_tx, mut conn_rx) = tokio::sync::mpsc::channel::<u32>(16);
            let server = tokio::spawn(run_fingerprint_mock(listener, conn_tx));

            let state = Arc::new(AppState::new());
            {
                let mut settings = state.settings.lock().await;
                settings.host = "127.0.0.1".to_string();
                settings.port = port;
                settings.serial = "TEST123456".to_string();
                settings.interval_secs = 1;
            }

            let poll_task = tokio::spawn(run_poll_loop(state.clone()));

            // First message = the initial session; the second proves the
            // loop disconnected and reconnected after the streak crossed
            // MAX_SUSPICIOUS_CYCLES (initial reconnect backoff is 5 s).
            let saw_second_session = tokio::time::timeout(Duration::from_secs(20), async {
                let mut sessions = 0;
                while let Some(n) = conn_rx.recv().await {
                    sessions = n;
                    if sessions >= 2 {
                        break;
                    }
                }
                sessions
            })
            .await
            .expect("poll loop never reconnected after persistent fingerprint corruption");
            assert_eq!(saw_second_session, 2);

            // No suspicious cycle may broadcast a snapshot.
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(
                state.latest_snapshot.lock().await.is_none(),
                "fingerprint-corrupted cycles must never broadcast a snapshot"
            );

            poll_task.abort();
            server.abort();
        })
        .await;
    }

    /// Review H3: a Gateway fast-scope poll deliberately reads only the
    /// live-telemetry IR blocks — the AIO detail and serial blocks are
    /// absent and their values are carried forward from the previous
    /// snapshot. That is normal operation, not corruption: the old code
    /// set `sanitized` on every carry-forward, so every fast poll
    /// re-polled back-to-back with no sleep (~10× the intended poll rate,
    /// the exact behaviour blamed for overnight dongle stalls). Pin the
    /// cadence: with a 10 s interval, an 8 s window may contain only the
    /// initial detail poll, the first fast poll and (at worst) the
    /// detection re-poll — not one broadcast per back-to-back cycle.
    #[tokio::test]
    async fn gateway_fast_scope_absent_detail_blocks_do_not_trigger_immediate_repoll() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(run_keyed_register_mock_gateway(listener));

            let state = Arc::new(AppState::new());
            {
                let mut settings = state.settings.lock().await;
                // "GW" prefix → prefilled as Gateway, so the loop uses the
                // fast live-telemetry scope with Detail every 10th poll.
                settings.host = "127.0.0.1".to_string();
                settings.port = port;
                settings.serial = "GWTEST1234".to_string();
                settings.interval_secs = 5;
            }

            let poll_task = tokio::spawn(run_poll_loop(state.clone()));
            let mut rx = state.tx.subscribe();

            // Collect the first four snapshot broadcasts. The gap between
            // broadcasts 1→2 is the model-detection immediate re-poll; the
            // settled fast-scope cadence is broadcasts 2→3 and 3→4. With the
            // fix each fast cycle honours the 5 s interval — a floor, since
            // scheduler jitter can only lengthen it. The old behaviour
            // flagged every fast cycle as corrupt and re-polled back-to-back,
            // collapsing the gap to the ~2 s block-pacing floor.
            let window = std::time::Instant::now();
            let mut stamps: Vec<std::time::Instant> = Vec::new();
            while stamps.len() < 4 && window.elapsed() < Duration::from_secs(45) {
                match tokio::time::timeout(Duration::from_secs(20), rx.recv()).await {
                    Ok(Ok(PollMessage::Snapshot(_))) => stamps.push(std::time::Instant::now()),
                    Ok(Ok(_)) => continue,
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                    Ok(Err(_)) => break,
                    Err(_) => break, // 20 s with no snapshot at all
                }
            }

            assert!(
                stamps.len() >= 4,
                "expected 4 snapshot broadcasts, got {}",
                stamps.len()
            );
            for w in [1usize, 2] {
                let gap = stamps[w + 1].duration_since(stamps[w]);
                assert!(
                    gap >= Duration::from_secs(4),
                    "fast-scope Gateway polls are spinning: gap between snapshots {w} and \
                     {} was {gap:?} (absent detail blocks must not mark the cycle corrupt)",
                    w + 1
                );
            }

            poll_task.abort();
            server.abort();
        })
        .await;
    }

    // ------------------------------------------------------------------
    // Forecast plan auto-apply vs auto-refresh: exactly one machine
    // writer of charge slot 1 per day. These drive the real poll loop
    // against the mock dongle so the supersession gate (refresh stands
    // down while auto-apply is enabled) is pinned end-to-end, not just at
    // the pure-gate level.
    // ------------------------------------------------------------------

    /// A tariff whose cheapest window opens ~2 minutes from now — inside
    /// the refresh's fixed 30-minute lead and any auto-apply lead up to
    /// 120 — so the gates are due on the first post-connect cycle
    /// regardless of the wall clock. Head + tail rows with equal rates
    /// trigger `cheapest_import_window`'s midnight-merge, giving one
    /// ~35-minute window that wraps the day boundary cleanly.
    fn tariff_with_window_starting_soon() -> TariffConfig {
        let now = chrono::Local::now();
        let start_t = now + chrono::Duration::minutes(2);
        let end_t = start_t + chrono::Duration::minutes(35);
        let hm = |t: chrono::DateTime<chrono::Local>| format!("{:02}:{:02}", t.hour(), t.minute());
        TariffConfig {
            slots: vec![
                TariffSlot {
                    start: "00:00".to_string(),
                    end: hm(end_t),
                    rate: 0.09,
                },
                TariffSlot {
                    start: hm(start_t),
                    end: "23:59".to_string(),
                    rate: 0.09,
                },
            ],
        }
    }

    /// Start the poll loop against a mock dongle with the given disk
    /// settings (the feature flags — tariff, plan triggers — are re-read
    /// from disk every cycle; the connection uses the in-memory copy).
    async fn spawn_plan_trigger_harness(
        mut settings: Settings,
    ) -> (
        Arc<AppState>,
        tokio::task::JoinHandle<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(run_keyed_register_mock(listener));

        settings.host = "127.0.0.1".to_string();
        settings.port = port;
        settings.serial = "TEST123456".to_string();
        settings.poll_interval = 1;
        settings.save().expect("save settings for poll loop");

        let state = Arc::new(AppState::new());
        {
            let mut mem = state.settings.lock().await;
            mem.host = settings.host.clone();
            mem.port = port;
            mem.serial = "TEST123456".to_string();
            mem.interval_secs = 1;
        }

        let poll_task = tokio::spawn(run_poll_loop(state.clone()));
        (state, poll_task, server)
    }

    /// Wait (bounded) for a plan-trigger latch to be stamped with today's
    /// date — the latch is set on the first Due cycle, whatever the plan
    /// outcome.
    async fn wait_for_latch(
        latch: &tokio::sync::Mutex<Option<chrono::NaiveDate>>,
    ) -> chrono::NaiveDate {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(date) = *latch.lock().await {
                    break date;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("plan trigger never fired against the mock dongle")
    }

    #[tokio::test]
    async fn auto_apply_supersedes_auto_refresh_when_both_enabled() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let settings = Settings {
                import_tariff_config: Some(tariff_with_window_starting_soon()),
                forecast_plan_auto_refresh: true,
                forecast_plan_auto_apply_enabled: true,
                forecast_plan_auto_apply_lead_minutes: 120,
                weather_config: crate::settings::WeatherConfig {
                    enabled: false,
                    ..Default::default()
                },
                ..Default::default()
            };
            let (state, poll_task, server) = spawn_plan_trigger_harness(settings).await;

            let today = chrono::Local::now().date_naive();
            let applied = wait_for_latch(&state.forecast_plan_apply_date).await;
            poll_task.abort();
            server.abort();

            assert_eq!(
                applied, today,
                "auto-apply must fire inside the lead window"
            );
            // Supersession: while auto-apply owns the trigger, the nightly
            // refresh must stand down even though its own gate is due —
            // charge slot 1 gets exactly one machine write per day.
            assert_eq!(
                *state.forecast_plan_refresh_date.lock().await,
                None,
                "auto-refresh must not run while auto-apply is enabled"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn auto_refresh_alone_still_fires_when_due() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let settings = Settings {
                import_tariff_config: Some(tariff_with_window_starting_soon()),
                forecast_plan_auto_refresh: true,
                forecast_plan_auto_apply_enabled: false,
                weather_config: crate::settings::WeatherConfig {
                    enabled: false,
                    ..Default::default()
                },
                ..Default::default()
            };
            let (state, poll_task, server) = spawn_plan_trigger_harness(settings).await;

            let today = chrono::Local::now().date_naive();
            let refreshed = wait_for_latch(&state.forecast_plan_refresh_date).await;
            poll_task.abort();
            server.abort();

            assert_eq!(refreshed, today);
            assert_eq!(
                *state.forecast_plan_apply_date.lock().await,
                None,
                "auto-apply is off and must never stamp its latch"
            );
        })
        .await;
    }

    // ------------------------------------------------------------------
    // publish_snapshot must reconcile with concurrent settings saves.
    //
    // Poll-cycle sequence: drain queued writes (up to minutes) → read
    // registers → load settings → decode/stamp → publish. A
    // `POST /api/settings` save landing between the cycle's settings load
    // and its publish is currently CLOBBERED: publish stores the snapshot
    // stamped from the older settings, hiding the new solar-array config
    // (e.g. rated kWp → Solar page "% of max") until the next cycle —
    // which a write storm can push minutes out. The publish step must
    // re-stamp the kWp-derived fields from the freshest on-disk settings
    // so the stored/broadcast snapshot can never regress them.
    // ------------------------------------------------------------------

    fn pv_snapshot() -> InverterSnapshot {
        InverterSnapshot {
            timestamp: 1_700_000_000,
            solar_power: 3_321,
            pv1_power: 3_321,
            soc: 64,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn publish_restamps_solar_fields_when_settings_saved_mid_cycle() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            // Cycle stamped the snapshot from settings where pv1_rated_kw=5
            // (simulating the cycle's stale in-memory settings read).
            let mut snap = pv_snapshot();
            snap.pv1_pct = Some(66.42); // 3321 W / 5000 W

            // The "concurrent" save while the cycle was still in flight —
            // written to disk (as update_settings persists it) before the
            // cycle reaches its publish point. Sequential reproduction of
            // exactly the racy interleaving, not a flaky threaded race.
            Settings::update(|s| {
                s.pv1_rated_kw = 3.0;
            })
            .expect("seed settings");

            let state = Arc::new(AppState::new());
            let mut rx = state.tx.subscribe();
            publish_snapshot(&state, snap).await;

            let latest = state.latest_snapshot.lock().await.clone().expect("published");
            let (tx_pct, rx_pct): (f64, f64) = match rx.try_recv().expect("broadcast frame") {
                PollMessage::Snapshot(b) => (b.pv1_pct.expect("tx pv_pct"), latest.pv1_pct.unwrap_or(f64::NAN)),
                _ => panic!("expected snapshot frame"),
            };
            let want = 3321.0 / 3000.0 * 100.0; // 110.7%
            for (label, got) in [("broadcast", tx_pct), ("latest_snapshot", rx_pct)] {
                assert!(
                    (got - want).abs() < 0.01,
                    "{label} pv1_pct = {got}, want {want} — publish must re-stamp                      from on-disk settings so a mid-cycle save is not clobbered"
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn publish_without_settings_save_keeps_cycle_stamps() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            Settings::update(|s| {
                s.pv1_rated_kw = 5.0;
            })
            .expect("seed settings");

            let mut snap = pv_snapshot();
            snap.pv1_pct = Some(66.42); // stamped from the same settings

            let state = Arc::new(AppState::new());
            publish_snapshot(&state, snap).await;

            let latest = state
                .latest_snapshot
                .lock()
                .await
                .clone()
                .expect("published");
            assert_eq!(
                latest.pv1_pct,
                Some(66.42),
                "no settings save mid-cycle → publish must not disturb the cycle's stamps"
            );
        })
        .await;
    }

    /// A primary reading and a second HEM's answer for the merge tests
    /// (issue #456): an AIO charging from the grid, and an AC-coupled unit
    /// carrying the panels.
    fn second_unit_pair() -> (InverterSnapshot, crate::inverter::second_unit::RemoteSource) {
        let now = chrono::Utc::now().timestamp();
        let primary = InverterSnapshot {
            timestamp: now,
            inverter_serial: "AIO0000001".into(),
            soc: 60,
            battery_power: -400,
            grid_power: -400,
            today_import_kwh: 35.5,
            today_export_kwh: 18.4,
            today_charge_kwh: 13.5,
            today_discharge_kwh: 2.1,
            ..InverterSnapshot::default()
        };
        let second = InverterSnapshot {
            timestamp: now,
            inverter_serial: "AC0000001".into(),
            solar_power: 3000,
            battery_power: 1800,
            grid_power: 0,
            soc: 80,
            today_solar_kwh: 13.6,
            today_import_kwh: 35.5,
            today_export_kwh: 18.4,
            today_charge_kwh: 15.6,
            today_discharge_kwh: 10.6,
            ..InverterSnapshot::default()
        };
        (
            primary,
            crate::inverter::second_unit::RemoteSource {
                snapshot: Some(second),
                received_at: now,
            },
        )
    }

    #[tokio::test]
    async fn publish_folds_in_the_second_unit_and_keeps_the_primarys_own_reading() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            Settings::update(|s| s.second_hem_url = "http://127.0.0.1:7338".into())
                .expect("seed settings");
            let (primary, remote) = second_unit_pair();
            let state = Arc::new(AppState::new());
            *state.second_unit.lock().unwrap() = remote;
            let mut rx = state.tx.subscribe();

            publish_snapshot(&state, primary.clone()).await;

            let latest = state.latest_snapshot.lock().await.clone().expect("latest");
            assert_eq!(latest.solar_power, 3000);
            assert_eq!(latest.home_power, 4400);
            assert_eq!(latest.soc, 60, "the primary's own battery stays the AIO's");
            assert_eq!(
                latest.second_unit.as_ref().map(|u| u.state),
                Some(crate::inverter::second_unit::SecondUnitState::Merged)
            );
            let own = state
                .primary_snapshot
                .lock()
                .await
                .clone()
                .expect("primary");
            assert_eq!(
                own.solar_power, 0,
                "sanitizer's previous must stay un-merged"
            );
            assert_eq!(own.home_power, primary.home_power);
            assert!(own.second_unit.is_none());
            match rx.try_recv().expect("broadcast frame") {
                PollMessage::Snapshot(b) => assert_eq!(b.home_power, 4400),
                _ => panic!("expected snapshot frame"),
            }
        })
        .await;
    }

    #[tokio::test]
    async fn publishing_again_does_not_count_the_second_unit_twice() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            Settings::update(|s| s.second_hem_url = "http://127.0.0.1:7338".into())
                .expect("seed settings");
            let (primary, remote) = second_unit_pair();
            let state = Arc::new(AppState::new());
            *state.second_unit.lock().unwrap() = remote;

            for _ in 0..3 {
                publish_snapshot(&state, primary.clone()).await;
            }
            let latest = state.latest_snapshot.lock().await.clone().expect("latest");
            assert_eq!(latest.solar_power, 3000);
            assert_eq!(latest.home_power, 4400);
            assert!((latest.today_solar_kwh - 13.6).abs() < 1e-4);
        })
        .await;
    }

    #[tokio::test]
    async fn publish_without_a_second_hem_is_unchanged() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let (primary, remote) = second_unit_pair();
            let state = Arc::new(AppState::new());
            // An answer is held, but no address is configured.
            *state.second_unit.lock().unwrap() = remote;

            publish_snapshot(&state, primary.clone()).await;

            let latest = state.latest_snapshot.lock().await.clone().expect("latest");
            assert_eq!(latest.solar_power, primary.solar_power);
            assert_eq!(latest.home_power, primary.home_power);
            assert!(latest.second_unit.is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn a_second_unit_that_goes_stale_stops_contributing() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            Settings::update(|s| s.second_hem_url = "http://127.0.0.1:7338".into())
                .expect("seed settings");
            let (primary, mut remote) = second_unit_pair();
            let state = Arc::new(AppState::new());
            *state.second_unit.lock().unwrap() = remote.clone();
            publish_snapshot(&state, primary.clone()).await;
            assert_eq!(
                state
                    .latest_snapshot
                    .lock()
                    .await
                    .as_ref()
                    .unwrap()
                    .home_power,
                4400
            );

            // The fetch loop stopped getting answers: the old one ages out.
            remote.received_at -= crate::inverter::second_unit::MAX_AGE_SECS + 5;
            *state.second_unit.lock().unwrap() = remote;
            publish_snapshot(&state, primary.clone()).await;

            let latest = state.latest_snapshot.lock().await.clone().expect("latest");
            assert_eq!(latest.home_power, primary.home_power);
            assert_eq!(latest.solar_power, primary.solar_power);
            assert_eq!(
                latest.second_unit.as_ref().map(|u| u.state),
                Some(crate::inverter::second_unit::SecondUnitState::Stale)
            );
        })
        .await;
    }

    #[tokio::test]
    async fn publish_stores_fast_polls_as_one_history_row_per_minute() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let dir = crate::settings::Settings::settings_dir();
            let db = Arc::new(HistoryDb::open(&dir.join("history.db")).expect("open history"));
            let state = Arc::new(AppState::new());
            *state.history.lock().await = Some(db.clone());

            // 2026-10-21 12:00:00 UTC, polled every 10 s for one minute.
            let minute = 1_792_584_000;
            for i in 0..6 {
                let mut snap = pv_snapshot();
                snap.timestamp = minute + i * 10;
                snap.soc = 50;
                snap.home_power = 100 * (i as i32 + 1);
                publish_snapshot(&state, snap).await;
            }

            // Write the still-open minute as shutdown does. This takes the
            // connection lock behind any in-flight flush from publish, so the
            // rows are complete when it returns; no waiting on a timer.
            let closer = db.clone();
            tokio::task::spawn_blocking(move || closer.close_open_minutes())
                .await
                .unwrap();
            let date =
                <chrono::Local as chrono::TimeZone>::timestamp_opt(&chrono::Local, minute, 0)
                    .single()
                    .expect("local time")
                    .date_naive();
            let rows = db.get_readings_for_date(date).expect("read history");
            assert_eq!(rows.len(), 1, "one row for the minute, not one per poll");
            assert_eq!(rows[0].timestamp, minute + 50, "stamped with the last poll");
            assert_eq!(rows[0].home_power, Some(350));
        })
        .await;
    }

    #[tokio::test]
    async fn publish_preserves_ct_solar_array_today_kwh() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            Settings::update(|settings| {
                settings.solar_arrays = vec![SolarArrayConfig {
                    meter_address: 1,
                    name: "Roof".to_string(),
                    rated_kw: 5.0,
                }];
            })
            .expect("seed solar CT settings");

            let mut snapshot = pv_snapshot();
            snapshot.meters = vec![meter(1, 3_200)];
            snapshot.solar_arrays = vec![SolarArraySummary {
                source: SolarArraySource::Meter,
                name: "Roof".to_string(),
                power_w: 3_200,
                rated_kw: 5.0,
                today_kwh: Some(12.75),
                meter_address: Some(1),
            }];

            let state = Arc::new(AppState::new());
            let mut rx = state.tx.subscribe();
            publish_snapshot(&state, snapshot).await;

            let latest = state
                .latest_snapshot
                .lock()
                .await
                .clone()
                .expect("published");
            assert_eq!(latest.solar_arrays[0].today_kwh, Some(12.75));
            let broadcast = match rx.try_recv().expect("broadcast frame") {
                PollMessage::Snapshot(snapshot) => snapshot,
                _ => panic!("expected snapshot frame"),
            };
            assert_eq!(broadcast.solar_arrays[0].today_kwh, Some(12.75));
        })
        .await;
    }

    // ------------------------------------------------------------------
    // persist_auto_winter_run must not clobber concurrent settings saves.
    // The poll loop passes its cycle-start settings clone; saving that whole
    // struct back after a disjoint field (e.g. pv1_rated_kw) changed on disk
    // mid-cycle is a lost update (same class as review finding #5, fixed for
    // Adaptive Charge by switching to a narrow Settings::update).
    // ------------------------------------------------------------------

    fn winter_burst() -> crate::inverter::auto_winter::AutoWinterBurst {
        crate::inverter::auto_winter::AutoWinterBurst {
            serial: "SN1".into(),
            baseline_start: 2330,
            baseline_end: 530,
            baseline_enable_charge: true,
            start: 1410,
            end: 1440,
            ends_at: 1_800_000_000,
            resends: 0,
            previous: None,
        }
    }

    #[test]
    fn persist_auto_winter_does_not_clobber_disjoint_settings_save() {
        crate::test_util::with_isolated_config_dir(|| {
            // The cycle's pre-save settings snapshot — kept named to make
            // the interleaving explicit even though the fixed persist path
            // no longer consults it.
            let _stale = Settings::load();

            // The concurrent save lands while the cycle is in flight —
            // sequential reproduction of exactly the racy interleaving, not
            // a flaky threaded race: load old → other writer saves → winter
            // persist saves from the old snapshot.
            Settings::update(|s| {
                s.pv1_rated_kw = 5.0;
            })
            .expect("concurrent save");

            persist_auto_winter_run(&crate::inverter::auto_winter::AutoWinterRun {
                burst: Some(winter_burst()),
                ..Default::default()
            })
            .expect("persist");

            let after = Settings::load();
            assert_eq!(
                after.pv1_rated_kw, 5.0,
                "auto-winter persist clobbered the concurrent settings save"
            );
            assert_eq!(
                after.auto_winter_burst,
                Some(winter_burst()),
                "the slot baseline must still be persisted"
            );
        });
    }

    #[test]
    fn persist_auto_winter_clears_the_baseline_and_the_old_target_once_put_back() {
        crate::test_util::with_isolated_config_dir(|| {
            Settings::update(|s| {
                s.auto_winter_burst = Some(winter_burst());
                s.auto_winter_saved_enable_target = Some(true);
                s.auto_winter_saved_target_soc = Some(80);
            })
            .expect("seed");

            persist_auto_winter_run(&crate::inverter::auto_winter::AutoWinterRun::default())
                .expect("persist");

            let after = Settings::load();
            assert_eq!(after.auto_winter_burst, None);
            assert_eq!(after.auto_winter_saved_enable_target, None);
            assert_eq!(after.auto_winter_saved_target_soc, None);
        });
    }

    // ------------------------------------------------------------------
    // persist_solar_meter_baselines / persist_discharge_floor_saved_reserve
    // must not clobber concurrent settings saves. These two poll-loop
    // sites still do plain load + set + save on master; the GREEN fix
    // converts both to `Settings::update`, mirroring the Aug-21 sweep
    // (auto-winter c5fd0ed, Adaptive Charge baseline at line ~2409). The
    // concurrent tests here pin the contract by racing each helper
    // against a `Settings::update` that touches a disjoint field
    // (tariff config). With the RED pattern the helper's full-struct
    // save reverts the tariff; with the GREEN pattern both writes
    // serialise under the settings mutex and both survive.
    // ------------------------------------------------------------------

    fn baseline_for_test(day: &str, e_import_kwh: f64, e_export_kwh: f64) -> SolarMeterBaseline {
        SolarMeterBaseline {
            day: day.to_string(),
            e_import_kwh,
            e_export_kwh,
        }
    }

    fn tariff_for_test(rate: f64) -> TariffConfig {
        TariffConfig {
            slots: vec![TariffSlot {
                start: "00:00".to_string(),
                end: "23:59".to_string(),
                rate,
            }],
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn persist_solar_meter_baselines_survives_concurrent_disjoint_save() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            // Seed an unrelated baseline so the persist path has something
            // to overwrite and the on-disk struct is non-trivial at lock
            // acquire time.
            Settings::update(|s| {
                s.solar_meter_baselines.insert(
                    "address-1".to_string(),
                    baseline_for_test("2026-08-22", 5.5, 0.0),
                );
            })
            .unwrap();

            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));

            let h_baseline = {
                let barrier = barrier.clone();
                tokio::spawn(async move {
                    barrier.wait();
                    let mut new_baselines = std::collections::BTreeMap::new();
                    new_baselines.insert(
                        "address-2".to_string(),
                        baseline_for_test("2026-08-23", 100.0, 0.0),
                    );
                    persist_solar_meter_baselines(new_baselines).unwrap();
                })
            };
            let h_tariff = {
                let barrier = barrier.clone();
                tokio::spawn(async move {
                    barrier.wait();
                    Settings::update(|s| {
                        s.import_tariff_config = Some(tariff_for_test(0.55));
                    })
                    .unwrap();
                })
            };
            let _ = tokio::join!(h_baseline, h_tariff);

            let after = Settings::load();
            let baseline = after
                .solar_meter_baselines
                .get("address-2")
                .expect("solar baseline persist must survive concurrent disjoint save");
            assert!(
                (baseline.e_import_kwh - 100.0).abs() < 0.0001,
                "baseline must keep poll writer's value, got {}",
                baseline.e_import_kwh
            );
            let saved_rate = after
                .import_tariff_config
                .as_ref()
                .and_then(|c| c.slots.first())
                .map(|s| s.rate)
                .unwrap_or(f64::NAN);
            assert!(
                (saved_rate - 0.55).abs() < 0.0001,
                "tariff must survive concurrent baseline persist, got {}",
                saved_rate
            );
        })
        .await;
    }

    // ---- Discharge floor guard wiring (plan 2026-10-17-002, gap 1) ----

    fn floor_slot(start: (u8, u8), end: (u8, u8)) -> crate::inverter::model::ScheduleSlot {
        crate::inverter::model::ScheduleSlot {
            enabled: true,
            start_hour: start.0,
            start_minute: start.1,
            end_hour: end.0,
            end_minute: end.1,
            target_soc: 4,
        }
    }

    /// A snapshot with a 19:00-22:00 discharge window and the given reserve.
    fn floor_snapshot(reserve: u8) -> InverterSnapshot {
        let mut snapshot = InverterSnapshot {
            battery_reserve: reserve,
            ..Default::default()
        };
        snapshot.discharge_slots[0] = floor_slot((19, 0), (22, 0));
        snapshot
    }

    async fn state_with_floor(enabled: bool, floor_soc: u8) -> Arc<AppState> {
        let state = Arc::new(AppState::new());
        *state.discharge_floor_config.lock().await = DischargeFloorConfig { enabled, floor_soc };
        state
    }

    #[tokio::test]
    async fn floor_guard_raises_the_reserve_and_persists_the_saved_one() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = state_with_floor(true, 50).await;
            let writes = evaluate_discharge_floor(&state, &floor_snapshot(4), 20 * 60)
                .await
                .expect("floor raise");
            assert_eq!(writes.len(), 1);
            assert_eq!(
                writes[0].address,
                crate::modbus::registers::HR_BATTERY_SOC_RESERVE
            );
            assert_eq!(writes[0].value, 50);
            assert_eq!(
                *state.discharge_floor_state.lock().await,
                DischargeFloorState::FloorHeld { saved_reserve: 4 }
            );
            // Persisted, so a restart inside the window restores the original.
            assert_eq!(Settings::load().discharge_floor_saved_reserve, Some(4));
        })
        .await;
    }

    #[tokio::test]
    async fn floor_guard_restores_and_clears_the_persisted_reserve_after_the_window() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = state_with_floor(true, 50).await;
            evaluate_discharge_floor(&state, &floor_snapshot(4), 20 * 60)
                .await
                .expect("floor raise");

            let writes = evaluate_discharge_floor(&state, &floor_snapshot(50), 22 * 60 + 30)
                .await
                .expect("restore");
            assert_eq!(writes[0].value, 4, "the pre-guard reserve goes back");
            assert_eq!(
                *state.discharge_floor_state.lock().await,
                DischargeFloorState::Idle
            );
            assert_eq!(Settings::load().discharge_floor_saved_reserve, None);
        })
        .await;
    }

    #[tokio::test]
    async fn floor_guard_stands_still_while_a_booking_holds_its_own_floor() {
        // Issue #446: two writers of Minimum SOC must not fight. A live
        // booking's floor wins until its window ends.
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = state_with_floor(true, 50).await;
            let mut snapshot = floor_snapshot(40);
            snapshot.inverter_time = "2026-10-17 20:00:00".to_string();
            *state.latest_snapshot.lock().await = Some(snapshot.clone());
            let event: crate::inverter::export_once::ExportOnceEvent =
                serde_json::from_value(serde_json::json!({
                    "id": "e1",
                    "slot": 1,
                    "start": "2026-10-17 19:00",
                    "end": "2026-10-17 21:00",
                    "target_soc": 40,
                    "source": "saving_session:1",
                    "state": "active",
                    "applied": true,
                    "original": {
                        "slot": {
                            "enabled": false,
                            "start_hour": 0,
                            "start_minute": 0,
                            "end_hour": 0,
                            "end_minute": 0,
                            "target_soc": 4
                        },
                        "schedule_enabled": false,
                        "reserve": 4
                    }
                }))
                .expect("event fixture");
            crate::settings::Settings::update(|s| s.export_once_events = vec![event]).unwrap();

            assert!(
                evaluate_discharge_floor(&state, &snapshot, 20 * 60)
                    .await
                    .is_none(),
                "the guard leaves Minimum SOC to the booking"
            );
            assert_eq!(
                *state.discharge_floor_state.lock().await,
                DischargeFloorState::Idle
            );
        })
        .await;
    }

    #[tokio::test]
    async fn floor_guard_does_nothing_when_disabled() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = state_with_floor(false, 50).await;
            assert!(
                evaluate_discharge_floor(&state, &floor_snapshot(4), 20 * 60)
                    .await
                    .is_none()
            );
            assert_eq!(
                *state.discharge_floor_state.lock().await,
                DischargeFloorState::Idle
            );
            assert_eq!(Settings::load().discharge_floor_saved_reserve, None);
        })
        .await;
    }

    /// Review of #446: the cheap "guard is off" early return must not skip the
    /// restore a disabled guard owes while it still holds a raised floor.
    #[tokio::test]
    async fn switching_the_guard_off_while_it_holds_the_floor_puts_the_reserve_back() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = state_with_floor(true, 50).await;
            evaluate_discharge_floor(&state, &floor_snapshot(4), 20 * 60)
                .await
                .expect("floor raise");
            assert_eq!(Settings::load().discharge_floor_saved_reserve, Some(4));

            *state.discharge_floor_config.lock().await = DischargeFloorConfig {
                enabled: false,
                floor_soc: 50,
            };
            let writes = evaluate_discharge_floor(&state, &floor_snapshot(50), 20 * 60 + 5)
                .await
                .expect("the held floor is given back");
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0].value, 4, "the pre-guard reserve goes back");
            assert_eq!(
                *state.discharge_floor_state.lock().await,
                DischargeFloorState::Idle
            );
            assert_eq!(Settings::load().discharge_floor_saved_reserve, None);

            // And once given back it stays quiet.
            assert!(
                evaluate_discharge_floor(&state, &floor_snapshot(4), 20 * 60 + 10)
                    .await
                    .is_none()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_guard_left_off_across_a_restart_still_gives_back_the_floor_it_held() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = state_with_floor(false, 50).await;
            *state.discharge_floor_state.lock().await =
                DischargeFloorState::HeldFromRestart { saved_reserve: 4 };
            Settings::update(|s| s.discharge_floor_saved_reserve = Some(4)).unwrap();

            let writes = evaluate_discharge_floor(&state, &floor_snapshot(50), 20 * 60)
                .await
                .expect("the held floor is given back");
            assert_eq!(writes[0].value, 4);
            assert_eq!(Settings::load().discharge_floor_saved_reserve, None);
        })
        .await;
    }

    #[tokio::test]
    async fn floor_guard_writes_nothing_and_persists_nothing_outside_a_window() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = state_with_floor(true, 50).await;
            assert!(
                evaluate_discharge_floor(&state, &floor_snapshot(4), 12 * 60)
                    .await
                    .is_none()
            );
            assert_eq!(Settings::load().discharge_floor_saved_reserve, None);
        })
        .await;
    }

    #[tokio::test]
    async fn floor_guard_still_returns_its_writes_when_persisting_fails() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = state_with_floor(true, 50).await;
            let _inject = crate::settings::InjectUpdateFailures::arm(1);
            let writes = evaluate_discharge_floor(&state, &floor_snapshot(4), 20 * 60).await;
            assert_eq!(
                crate::settings::InjectUpdateFailures::remaining(),
                0,
                "the injected failure must actually have fired"
            );
            // Losing the saved reserve is logged, but the raise must still land.
            assert_eq!(writes.expect("writes despite the failure")[0].value, 50);
        })
        .await;
    }

    /// The real poll loop calls the guard: with a floor configured and the
    /// inverter's clock inside a discharge window, the reserve it saved
    /// reaches disk. Removing the call from the loop fails this test.
    #[tokio::test]
    async fn poll_loop_runs_the_discharge_floor_guard() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let script: RegisterScript = Arc::new(|req: &ReadRequest| {
                let mut data = healthy_registers(req, 0x2001, 352);
                if req.function == 3 && req.base == 0 && data.len() > 57 {
                    // Inverter clock 2026-10-17 20:00:00, inside 19:00-22:00.
                    for (idx, value) in [(35, 2026), (36, 10), (37, 17), (38, 20), (39, 0), (40, 0)]
                    {
                        data[idx] = value;
                    }
                    data[56] = 1900; // discharge slot 1 start
                    data[57] = 2200; // discharge slot 1 end
                }
                data
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(run_scripted_register_mock(listener, script));

            let state = state_with_floor(true, 50).await;
            point_at_mock(&state, port).await;
            let poll_task = tokio::spawn(run_poll_loop(state.clone()));

            let saved = tokio::time::timeout(Duration::from_secs(40), async {
                loop {
                    if let Some(saved) = Settings::load().discharge_floor_saved_reserve {
                        break saved;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await;
            poll_task.abort();
            server.abort();
            assert_eq!(saved.expect("the guard never ran"), 4);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn persist_discharge_floor_saved_reserve_survives_concurrent_disjoint_save() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));

            let h_floor = {
                let barrier = barrier.clone();
                tokio::spawn(async move {
                    barrier.wait();
                    persist_discharge_floor_saved_reserve(Some(42)).unwrap();
                })
            };
            let h_tariff = {
                let barrier = barrier.clone();
                tokio::spawn(async move {
                    barrier.wait();
                    Settings::update(|s| {
                        s.import_tariff_config = Some(tariff_for_test(0.33));
                    })
                    .unwrap();
                })
            };
            let _ = tokio::join!(h_floor, h_tariff);

            let after = Settings::load();
            assert_eq!(
                after.discharge_floor_saved_reserve,
                Some(42),
                "discharge floor persist must survive concurrent tariff save"
            );
            let saved_rate = after
                .import_tariff_config
                .as_ref()
                .and_then(|c| c.slots.first())
                .map(|s| s.rate)
                .unwrap_or(f64::NAN);
            assert!(
                (saved_rate - 0.33).abs() < 0.0001,
                "tariff must survive concurrent floor persist, got {}",
                saved_rate
            );
        })
        .await;
    }
}
