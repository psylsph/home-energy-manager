//! Alert evaluation engine and Telegram notification sender.
//!
//! Evaluates inverter snapshot against user-configured thresholds after
//! sanitization, then sends notifications via the Telegram Bot API.
//!
//! Also handles daily consumption report generation and sending.

pub mod battery_health;
pub mod car_charging;
pub mod export_summary;
pub mod full_charge;
pub mod report;
pub mod session_runner;

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::inverter::model::InverterSnapshot;
use crate::settings::AlertsConfig;

// ---------------------------------------------------------------------------
// Alert types
// ---------------------------------------------------------------------------

/// Alert types that can fire independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertType {
    BatteryTempHigh,
    BatteryTempLow,
    InverterTempHigh,
    InverterTempLow,
    BatterySocHigh,
    BatterySocLow,
    InverterTrip,
    /// The inverter/BMS reported a battery warning via its hardware fault
    /// register (`IR(57) charger_warning_code`). This is distinct from
    /// [`BatteryTempHigh`], which is gated by the user's °C threshold — this
    /// variant is the device's own warning flag and is *not* tied to a
    /// configured temperature. It is subject to a consecutive-read
    /// confirmation (see [`AlertDebounce::confirm_battery_warning`]) so a
    /// single corrupted register read cannot trigger it.
    BatteryOverTemp,
    /// Solar generation has sustained above the user-configured clipping
    /// ceiling (`solar_clipping_ceiling_w`) for several consecutive cycles,
    /// indicating the inverter is likely curtailing output and the user is
    /// losing potential generation. Gated by a consecutive-read confirmation
    /// (see [`AlertDebounce::confirm_solar_clipping`]) so a momentary
    /// cloud-edge spike above the ceiling does not fire it.
    SolarClipping,
    GridOffline,
    /// The poll loop has lost contact with the inverter (connection dropped
    /// and reconnection is in progress). This is a connection-state event
    /// rather than a snapshot-derived alert, so it is fired by the poll
    /// loop directly rather than by [`evaluate_alerts`].
    ConnectionLost,
    /// A known battery has stopped answering BMS reads for several
    /// consecutive poll cycles (issue #272) — e.g. its breaker has tripped.
    /// Like [`ConnectionLost`] this is a connection-state event fired by the
    /// poll loop, not by [`evaluate_alerts`], because the sanitizer carries
    /// stale module data forward and the snapshot looks healthy.
    BatteryConnectionLost,
}

impl AlertType {
    /// Human-readable name for the alert.
    pub fn human_name(&self) -> &'static str {
        match self {
            Self::BatteryTempHigh => "Battery Temperature High",
            Self::BatteryTempLow => "Battery Temperature Low",
            Self::InverterTempHigh => "Inverter Temperature High",
            Self::InverterTempLow => "Inverter Temperature Low",
            Self::BatterySocHigh => "Battery SOC High",
            Self::BatterySocLow => "Battery SOC Low",
            Self::InverterTrip => "Inverter Trip",
            Self::GridOffline => "Grid Offline",
            // Deliberately distinct from "Battery Temperature High": this one
            // is the inverter's own hardware warning flag (IR 57), not the
            // user's °C threshold being breached. Renamed from
            // "Battery Over-Temperature" to avoid users conflating it with
            // the threshold-based alert.
            Self::BatteryOverTemp => "Inverter Battery Warning",
            Self::SolarClipping => "Solar Clipping",
            Self::ConnectionLost => "Inverter Connection Lost",
            Self::BatteryConnectionLost => "Battery Connection Lost",
        }
    }
}

// ---------------------------------------------------------------------------
// Debounce tracker
// ---------------------------------------------------------------------------

/// Per-alert-type debounce tracker to prevent notification floods.
/// Number of consecutive poll cycles the inverter's hardware battery
/// warning flag (`IR(57)`) must read `true` before the `BatteryOverTemp`
/// alert is allowed to fire. The GivEnergy data adapter occasionally returns
/// a transiently corrupted value on this register, and a single blip should
/// never fire a warning. See [`AlertDebounce::confirm_battery_warning`].
pub(crate) const BATTERY_WARNING_CONFIRM_CYCLES: u32 = 3;

/// Number of consecutive poll cycles solar generation must exceed the
/// configured clipping ceiling before the [`AlertType::SolarClipping`] alert
/// is allowed to fire. Prevents a momentary cloud-edge spike above the
/// ceiling from triggering a clipping alert. See
/// [`AlertDebounce::confirm_solar_clipping`].
pub(crate) const SOLAR_CLIPPING_CONFIRM_CYCLES: u32 = 3;

/// Number of consecutive poll cycles a known battery's BMS read must fail
/// before the [`AlertType::BatteryConnectionLost`] alert is allowed to fire
/// (issue #272). The GivEnergy data adapter returns transient timeouts on
/// battery slaves during busy poll cycles, and the sanitizer deliberately
/// carries module data forward on a missed read — only a sustained failure
/// means the battery has physically disconnected (e.g. tripped breaker).
pub(crate) const BATTERY_CONNECTION_LOST_CONFIRM_CYCLES: u32 = 3;

/// Per-battery connection-loss tracking state inside [`AlertDebounce`].
///
/// `streak` counts consecutive failed BMS reads; `confirmed` latches once
/// the streak reaches [`BATTERY_CONNECTION_LOST_CONFIRM_CYCLES`] so the
/// lost-notification fires exactly once, and clears on the first
/// successful read afterwards (which is when the restored-notification
/// fires).
#[derive(Debug, Default, Clone, Copy)]
struct BatteryConnState {
    streak: u32,
    confirmed: bool,
}

/// Transition flags returned by [`AlertDebounce::confirm_battery_voltage_mismatch`]:
/// `lost` is `true` only on the cycle the sustained mismatch is newly
/// confirmed, `restored` is `true` only on the first healthy cycle after a
/// confirmed loss. Both are `false` otherwise, so each notification fires
/// exactly once per episode.
#[derive(Debug, Default, Clone, Copy)]
pub struct BatteryConnTransition {
    pub lost: bool,
    pub restored: bool,
}

// ---------------------------------------------------------------------------
// Battery voltage mismatch (breaker-trip detection, issue #272)
// ---------------------------------------------------------------------------

/// Fraction of the healthiest module voltage below which the inverter-side
/// battery voltage counts as a mismatch (issue #272). Calibrated against
/// the reporter's field evidence:
///
/// - Normal operation: inverter-side 53.4 V vs modules 53.3 / 53.0 V (~100%).
/// - Breaker tripped: inverter-side 7.0–7.1 V vs modules 53.2 / 52.9 V
///   (~13%).
///
/// 50% sits safely between the two and tolerates sensor drift, load sag
/// and cable drop without firing on healthy systems. The comparison is
/// deliberately *relative* — no hard-coded pack voltage — so other LV pack
/// nominal voltages and future systems behave identically. See
/// [`battery_voltage_mismatch`].
pub(crate) const BATTERY_VOLTAGE_MISMATCH_RATIO: f32 = 0.5;

/// Pure decision helper: does the inverter-side battery voltage indicate a
/// tripped battery breaker / open DC path (issue #272)?
///
/// When the battery breaker trips the battery keeps powering its own BMS
/// (which therefore still answers Modbus reads with healthy pack
/// voltages), but the inverter-side battery voltage collapses. This
/// function compares the two ends of the DC path:
///
/// - `module_voltages` are the BMS-reported pack voltages
///   (`BatteryModule::voltage`); readings that are non-finite or ≤ 0 are
///   discarded as garbage.
/// - The reference is the **healthiest (max) valid module voltage** — a
///   single healthy pack alongside a sagging one still proves the stack is
///   alive.
/// - A mismatch is reported only when `inverter_voltage` is finite **and**
///   below [`BATTERY_VOLTAGE_MISMATCH_RATIO`] × reference. An inverter
///   voltage of exactly `0.0` is a valid reading (complete disconnect) and
///   counts as a mismatch.
///
/// If no valid module reading remains (empty list or all garbage) the
/// function returns `false` — there is no trustworthy reference to judge
/// against. Note the sanitizer deliberately carries stale module data
/// forward on missed BMS reads; gating on *fresh* module data is the poll
/// loop's job (see the battery-connection-lost tracking), not this pure
/// helper's.
pub fn battery_voltage_mismatch(inverter_voltage: f32, module_voltages: &[f32]) -> bool {
    // Garbage inverter reading — cannot judge. Negative values are corrupt
    // (mirrors the sanitizer's battery-voltage range check, which treats
    // < 0.0 as an out-of-range register), while 0.0 is a valid reading.
    // IEEE 754: `-0.0 < 0.0` is false, so a signed zero would slip through a
    // bare `< 0.0` check — reject it explicitly by sign bit.
    if !inverter_voltage.is_finite()
        || inverter_voltage < 0.0
        || inverter_voltage.is_sign_negative()
    {
        return false;
    }
    // Healthiest valid module voltage is the reference for the stack.
    let Some(reference) = healthiest_module_voltage(module_voltages) else {
        // No valid module readings — no trustworthy reference.
        return false;
    };
    // Drastically below the healthy stack → breaker / DC-path fault.
    // 0.0 is a valid reading here (complete disconnect).
    inverter_voltage < reference * BATTERY_VOLTAGE_MISMATCH_RATIO
}

/// The healthiest (max) valid module voltage in `module_voltages`, after
/// discarding non-finite and non-positive garbage readings. This is the
/// reference the mismatch comparison judges the inverter-side voltage
/// against, and the value quoted in the notification text. Returns `None`
/// when no reading is trustworthy.
pub fn healthiest_module_voltage(module_voltages: &[f32]) -> Option<f32> {
    module_voltages
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .max_by(|a, b| a.total_cmp(b))
}

/// Whether a system-level voltage-mismatch notification should actually be
/// sent this cycle (issue #272). Suppressed when the per-battery detector
/// already has any battery confirmed lost: the per-battery notifications
/// have already fired for that episode (e.g. the whole stack went silent),
/// so a system-level message would only duplicate them.
pub fn mismatch_notification_due(
    transition: BatteryConnTransition,
    any_battery_conn_lost: bool,
) -> bool {
    (transition.lost || transition.restored) && !any_battery_conn_lost
}

#[derive(Debug)]
pub struct AlertDebounce {
    /// Map from alert type to the last time it was sent.
    last_sent: HashMap<AlertType, Instant>,
    /// Alert types with a notification currently being delivered. A pending
    /// attempt is separate from `last_sent` so a failed sender does not start
    /// the cooldown and a second poll cannot duplicate the same attempt.
    pending: std::collections::HashSet<AlertType>,
    /// Set of alert types currently in an active (fired) state.
    active: std::collections::HashSet<AlertType>,
    /// Consecutive-cycle count of the inverter's raw `IR(57)` warning flag.
    /// Reset to 0 the moment the flag reads `false`. The `BatteryOverTemp`
    /// alert is only confirmed once this reaches
    /// [`BATTERY_WARNING_CONFIRM_CYCLES`].
    battery_warning_streak: u32,
    /// Consecutive-cycle count of "solar above ceiling". Reset to 0 the moment
    /// solar drops back below the ceiling. The `SolarClipping` alert is only
    /// confirmed once this reaches [`SOLAR_CLIPPING_CONFIRM_CYCLES`].
    solar_clipping_streak: u32,
    /// Per-battery-address connection-loss state (issue #272). Keyed by the
    /// battery's Modbus slave address (0x32 for battery #1, 0x33+ for
    /// additional LV batteries / HV BMUs).
    battery_conn: HashMap<u8, BatteryConnState>,
    /// System-level voltage-mismatch state (issue #272, breaker-trip case).
    /// Unlike `battery_conn` this cannot attribute a slave address — the
    /// inverter-side voltage is a single reading for the whole battery
    /// stack — so it is tracked standalone rather than in the per-battery
    /// map.
    battery_voltage_mismatch_state: BatteryConnState,
}

impl AlertDebounce {
    pub fn new() -> Self {
        Self {
            last_sent: HashMap::new(),
            pending: std::collections::HashSet::new(),
            active: std::collections::HashSet::new(),
            battery_warning_streak: 0,
            solar_clipping_streak: 0,
            battery_conn: HashMap::new(),
            battery_voltage_mismatch_state: BatteryConnState::default(),
        }
    }

    /// Feed the inverter's raw `IR(57)` warning flag for this cycle and return
    /// `true` only if the flag has now read `true` for
    /// [`BATTERY_WARNING_CONFIRM_CYCLES`] consecutive cycles. A single
    /// `false` resets the streak to 0, so a genuine warning that blinks off
    /// for one cycle has to build the streak back up before re-firing.
    ///
    /// This is the register-corruption defence for the over-temp alert:
    /// transient garbage on `IR(57)` (which is not otherwise sanitised) cannot
    /// trigger a warning on its own.
    pub fn confirm_battery_warning(&mut self, flag: bool) -> bool {
        if flag {
            self.battery_warning_streak = self.battery_warning_streak.saturating_add(1);
            self.battery_warning_streak >= BATTERY_WARNING_CONFIRM_CYCLES
        } else {
            self.battery_warning_streak = 0;
            false
        }
    }

    /// Feed this cycle's "solar generation exceeds the configured ceiling"
    /// flag and return `true` only if it has held `true` for
    /// [`SOLAR_CLIPPING_CONFIRM_CYCLES`] consecutive cycles. A single `false`
    /// (solar dropped back below the ceiling) resets the streak to 0.
    ///
    /// This is the precision defence for the solar-clipping alert: a
    /// momentary cloud-edge spike above the ceiling does not fire it, only a
    /// sustained over-ceiling state does.
    pub fn confirm_solar_clipping(&mut self, over_ceiling: bool) -> bool {
        if over_ceiling {
            self.solar_clipping_streak = self.solar_clipping_streak.saturating_add(1);
            self.solar_clipping_streak >= SOLAR_CLIPPING_CONFIRM_CYCLES
        } else {
            self.solar_clipping_streak = 0;
            false
        }
    }

    /// Feed this cycle's BMS-read outcome for the battery at `slave_addr`
    /// and return `true` only if the connection-loss has *newly* been
    /// confirmed (issue #272). A successful read resets the failure streak
    /// and clears any previously-confirmed state — the caller fires the
    /// restored-notification when a previously-confirmed battery reads OK.
    pub fn confirm_battery_connection_lost(&mut self, slave_addr: u8, read_ok: bool) -> bool {
        let state = self.battery_conn.entry(slave_addr).or_default();
        if read_ok {
            state.streak = 0;
            state.confirmed = false;
            false
        } else {
            state.streak = state.streak.saturating_add(1);
            state.confirmed = state.streak >= BATTERY_CONNECTION_LOST_CONFIRM_CYCLES;
            state.confirmed
        }
    }

    /// Whether the battery at `slave_addr` is currently confirmed as
    /// disconnected (sustained read failures past the threshold).
    pub fn battery_connection_lost_confirmed(&self, slave_addr: u8) -> bool {
        self.battery_conn
            .get(&slave_addr)
            .is_some_and(|s| s.confirmed)
    }

    /// Whether ANY battery is currently confirmed lost via the per-battery
    /// BMS-read tracker. Used to suppress the system-level voltage-mismatch
    /// notification when the per-battery notifications have already fired
    /// for the same episode (issue #272).
    pub fn any_battery_connection_lost(&self) -> bool {
        self.battery_conn.values().any(|s| s.confirmed)
    }

    /// Feed this cycle's system-level voltage-mismatch flag (issue #272,
    /// breaker-trip case) and return the transitions that fire this cycle.
    ///
    /// `mismatch` is the output of [`battery_voltage_mismatch`] — the
    /// inverter-side battery voltage has collapsed while the BMS still
    /// reports healthy module voltages. Like the per-battery tracker, the
    /// streak must reach [`BATTERY_CONNECTION_LOST_CONFIRM_CYCLES`]
    /// consecutive cycles before the loss is confirmed, `lost` fires only
    /// on the transition into confirmed, and `restored` fires exactly once
    /// on the first healthy cycle after a confirmed loss.
    pub fn confirm_battery_voltage_mismatch(&mut self, mismatch: bool) -> BatteryConnTransition {
        let was_confirmed = self.battery_voltage_mismatch_state.confirmed;
        let state = &mut self.battery_voltage_mismatch_state;
        if mismatch {
            state.streak = state.streak.saturating_add(1);
            state.confirmed = state.streak >= BATTERY_CONNECTION_LOST_CONFIRM_CYCLES;
        } else {
            state.streak = 0;
            state.confirmed = false;
        }
        BatteryConnTransition {
            lost: state.confirmed && !was_confirmed,
            restored: was_confirmed && !state.confirmed,
        }
    }

    /// Whether the system-level battery voltage mismatch is currently
    /// confirmed (sustained for [`BATTERY_CONNECTION_LOST_CONFIRM_CYCLES`]).
    pub fn battery_voltage_mismatch_confirmed(&self) -> bool {
        self.battery_voltage_mismatch_state.confirmed
    }

    /// Returns `true` if this alert type should fire (cooldown has elapsed).
    pub fn should_fire(&mut self, alert_type: AlertType, cooldown_minutes: u32) -> bool {
        let cooldown = std::time::Duration::from_secs(cooldown_minutes as u64 * 60);
        if self.pending.contains(&alert_type) {
            return false;
        }
        match self.last_sent.get(&alert_type) {
            Some(last) if last.elapsed() < cooldown => false,
            _ => {
                self.pending.insert(alert_type);
                true
            }
        }
    }

    /// Complete one notification attempt. Only an attempt with at least one
    /// successful channel is recorded in the cooldown and active sets;
    /// failed attempts are released so the next poll can retry immediately.
    pub fn record_delivery(&mut self, alert_types: &[AlertType], delivered: bool) {
        for alert_type in alert_types {
            self.pending.remove(alert_type);
            if delivered {
                self.last_sent.insert(*alert_type, Instant::now());
                self.active.insert(*alert_type);
            }
        }
    }

    /// Compute which previously-active alerts are no longer triggered,
    /// and remove them from the active set.
    pub fn extract_cleared(&mut self, currently_triggered: &[AlertType]) -> Vec<AlertType> {
        let triggered_set: std::collections::HashSet<_> =
            currently_triggered.iter().copied().collect();
        let cleared: Vec<_> = self.active.difference(&triggered_set).copied().collect();
        for c in &cleared {
            self.active.remove(c);
        }
        cleared
    }

    /// Number of entries in the debounce map (for API display).
    /// Remove an alert type from both last_sent and active sets,
    /// clearing its cooldown and re-enabling immediate re-fire.
    pub fn reset_for_type(&mut self, alert_type: AlertType) {
        self.last_sent.remove(&alert_type);
        self.pending.remove(&alert_type);
        self.active.remove(&alert_type);
    }

    /// Clear ALL debounce state — use when the user saves alert settings
    /// so previously-fired alerts can re-trigger immediately. Also resets
    /// the hardware battery-warning confirmation streak so a stale confirmed
    /// flag doesn't carry across a config change.
    pub fn clear(&mut self) {
        self.last_sent.clear();
        self.pending.clear();
        self.active.clear();
        self.battery_warning_streak = 0;
        self.solar_clipping_streak = 0;
        self.battery_conn.clear();
        self.battery_voltage_mismatch_state = BatteryConnState::default();
    }

    pub fn len(&self) -> usize {
        self.last_sent.len()
    }

    pub fn is_empty(&self) -> bool {
        self.last_sent.is_empty()
    }
}

impl Default for AlertDebounce {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Alert evaluation
// ---------------------------------------------------------------------------

/// Evaluate the snapshot against configured thresholds.
/// Returns all alert types that are currently breached.
pub fn evaluate_alerts(snapshot: &InverterSnapshot, config: &AlertsConfig) -> Vec<AlertType> {
    if !config.enabled {
        return Vec::new();
    }
    let has_telegram = !config.telegram_bot_token.is_empty() && !config.telegram_chat_id.is_empty();
    let has_ntfy = !config.ntfy_topic.is_empty();
    let has_pushover =
        !config.pushover_app_token.is_empty() && !config.pushover_user_key.is_empty();

    if !has_telegram && !has_ntfy && !has_pushover {
        return Vec::new();
    }

    let mut alerts = Vec::new();

    // Battery temperature
    let temp = snapshot.battery_temperature;
    if temp.is_finite() {
        if config.batt_temp_max > 0.0 && temp > config.batt_temp_max {
            alerts.push(AlertType::BatteryTempHigh);
        }
        if config.batt_temp_min != 0.0 && temp < config.batt_temp_min {
            alerts.push(AlertType::BatteryTempLow);
        }
    }

    // Inverter temperature
    let inverter_temp = snapshot.inverter_temperature;
    if inverter_temp.is_finite() {
        if config.inverter_temp_max > 0.0 && inverter_temp > config.inverter_temp_max {
            alerts.push(AlertType::InverterTempHigh);
        }
        if config.inverter_temp_min != 0.0 && inverter_temp < config.inverter_temp_min {
            alerts.push(AlertType::InverterTempLow);
        }
    }

    // Battery SOC
    let soc = snapshot.soc;
    if config.soc_min > 0 && soc < config.soc_min {
        alerts.push(AlertType::BatterySocLow);
    }
    if config.soc_max < 100 && soc > config.soc_max {
        alerts.push(AlertType::BatterySocHigh);
    }
    // Grid offline: only grid-presence faults. Inverter trips and battery
    // warnings are separate alert types with their own toggles.
    if config.grid_offline_enabled && (snapshot.grid_loss || !snapshot.grid_online) {
        alerts.push(AlertType::GridOffline);
    }

    // Inverter trip/fault state.
    if config.inverter_trip_enabled && snapshot.inverter_trip {
        alerts.push(AlertType::InverterTrip);
    }

    // Battery over-temperature
    if config.battery_over_temp_enabled && snapshot.battery_over_temp {
        alerts.push(AlertType::BatteryOverTemp);
    }

    // Solar clipping — solar generation above the configured ceiling.
    // `ceiling_w == 0` means disabled (no ceiling set). The consecutive-read
    // confirmation that filters transient spikes is applied by the caller via
    // [`AlertDebounce::confirm_solar_clipping`].
    if config.solar_clipping_enabled
        && config.solar_clipping_ceiling_w > 0
        && snapshot.solar_power > config.solar_clipping_ceiling_w as i32
    {
        alerts.push(AlertType::SolarClipping);
    }

    alerts
}

/// A system-level battery voltage mismatch worth telling the user about.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum MismatchKind {
    /// The sustained mismatch was just confirmed (breaker-trip suspected).
    Lost,
    /// The first healthy cycle after a confirmed loss.
    Restored,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MismatchNotice {
    pub kind: MismatchKind,
    pub inverter_voltage: f32,
    pub module_voltage: f32,
}

/// What one poll cycle's alert evaluation decided.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct AlertCycle {
    /// Confirmed breaches this cycle (after the consecutive-read defences).
    pub triggered: Vec<AlertType>,
    /// Breaches to deliver now. Each is marked pending in the debounce, so the
    /// caller must report the outcome with [`AlertDebounce::record_delivery`].
    pub to_send: Vec<AlertType>,
    /// Confirmed breaches held back by the cooldown or a pending delivery.
    pub suppressed: Vec<AlertType>,
    /// Previously active alerts that have returned to normal.
    pub cleared: Vec<AlertType>,
    /// A system-level voltage mismatch to announce, if any.
    pub mismatch: Option<MismatchNotice>,
}

/// Evaluate one sanitized snapshot against the user's alert thresholds and the
/// debounce state, without doing any I/O.
///
/// Three register-corruption / noise defences feed the debounce every cycle
/// (even when nothing is breached, so the streaks stay accurate):
///
/// - the inverter's hardware battery warning flag (IR 57) must read `true` for
///   [`BATTERY_WARNING_CONFIRM_CYCLES`] cycles before `BatteryOverTemp` fires,
///   so one garbage read cannot raise it (the reported 21.5°C false positive);
/// - solar must sit above the configured ceiling for
///   [`SOLAR_CLIPPING_CONFIRM_CYCLES`] cycles before `SolarClipping` fires, so
///   a cloud-edge spike does not;
/// - an inverter-vs-BMS battery voltage mismatch (issue #272, breaker trip) is
///   confirmed over several cycles. It is only fed while the Battery
///   Connection Lost alert is enabled, so a disabled alert cannot accumulate a
///   streak, and it is suppressed when the per-battery detector already
///   confirmed a loss for this episode (see [`mismatch_notification_due`]).
///
/// Does nothing (and leaves the debounce untouched) when alerts are disabled.
pub(crate) fn evaluate_alert_cycle(
    snapshot: &InverterSnapshot,
    config: &AlertsConfig,
    debounce: &mut AlertDebounce,
) -> AlertCycle {
    if !config.enabled {
        return AlertCycle::default();
    }
    tracing::debug!(
        "Alerts: evaluating (grid_loss={}, batt_over_temp={}, soc={})",
        snapshot.grid_loss,
        snapshot.battery_over_temp,
        snapshot.soc,
    );
    let breaches = evaluate_alerts(snapshot, config);

    let warning_confirmed = debounce
        .confirm_battery_warning(snapshot.battery_over_temp && config.battery_over_temp_enabled);
    let clipping_confirmed = debounce.confirm_solar_clipping(
        config.solar_clipping_enabled
            && config.solar_clipping_ceiling_w > 0
            && snapshot.solar_power > config.solar_clipping_ceiling_w as i32,
    );

    let module_voltages: Vec<f32> = snapshot.battery_modules.iter().map(|m| m.voltage).collect();
    let mismatch_now = config.battery_connection_lost_enabled
        && battery_voltage_mismatch(snapshot.battery_voltage, &module_voltages);
    let transition = debounce.confirm_battery_voltage_mismatch(mismatch_now);
    let mismatch = if mismatch_notification_due(transition, debounce.any_battery_connection_lost())
    {
        healthiest_module_voltage(&module_voltages).map(|module_voltage| MismatchNotice {
            kind: if transition.lost {
                MismatchKind::Lost
            } else {
                MismatchKind::Restored
            },
            inverter_voltage: snapshot.battery_voltage,
            module_voltage,
        })
    } else {
        None
    };

    let triggered: Vec<AlertType> = breaches
        .into_iter()
        .filter(|a| match a {
            AlertType::BatteryOverTemp => warning_confirmed,
            AlertType::SolarClipping => clipping_confirmed,
            _ => true,
        })
        .collect();
    let (to_send, suppressed): (Vec<_>, Vec<_>) = triggered
        .iter()
        .copied()
        .partition(|a| debounce.should_fire(*a, config.cooldown_minutes));
    // Warn when an alert fires. One still waiting out its cooldown is only
    // debug: it repeats every poll for as long as the condition lasts, and
    // it once filled the developer console's whole log buffer (issue #515).
    if !to_send.is_empty() {
        tracing::warn!("Alerts: triggered={:?}", to_send);
    }
    if !suppressed.is_empty() {
        tracing::debug!(
            "Alerts: {:?} triggered but suppressed by cooldown",
            suppressed
        );
    }
    // Alerts that were active but have now returned to normal.
    let cleared = debounce.extract_cleared(&triggered);

    AlertCycle {
        triggered,
        to_send,
        suppressed,
        cleared,
        mismatch,
    }
}

/// Tell every configured channel that previously-active alerts have cleared.
/// Fire-and-forget: each channel sends on a blocking thread and logs its own
/// outcome.
pub(crate) fn notify_cleared_alerts(
    config: &AlertsConfig,
    snapshot: &InverterSnapshot,
    cleared: &[AlertType],
) {
    if cleared.is_empty() {
        return;
    }
    let text = build_cleared_message(snapshot, cleared);
    let token = config.telegram_bot_token.clone();
    let chat_id = config.telegram_chat_id.clone();
    let ntfy_text = text.clone();
    let pushover_text = text.clone();
    let cleared_names = cleared
        .iter()
        .map(|a| a.human_name())
        .collect::<Vec<_>>()
        .join(", ");

    if !token.is_empty() && !chat_id.is_empty() {
        tokio::task::spawn_blocking(
            move || match send_telegram_message(&token, &chat_id, &text) {
                Ok(()) => tracing::warn!("Cleared alert sent: {cleared_names}"),
                Err(e) => tracing::warn!("Failed to send cleared alert: {e}"),
            },
        );
    }

    let ntfy_topic = config.ntfy_topic.clone();
    let ntfy_server = config.ntfy_server.clone();
    tokio::task::spawn_blocking(move || {
        if ntfy_topic.is_empty() {
            return;
        }
        match send_ntfy_message(&ntfy_topic, &ntfy_server, &ntfy_text) {
            Ok(()) => tracing::warn!("ntfy cleared alert sent"),
            Err(e) => tracing::warn!("ntfy cleared alert failed: {e}"),
        }
    });

    let pushover_token = config.pushover_app_token.clone();
    let pushover_user = config.pushover_user_key.clone();
    tokio::task::spawn_blocking(move || {
        if pushover_token.is_empty() || pushover_user.is_empty() {
            return;
        }
        match send_pushover_message(&pushover_token, &pushover_user, &pushover_text) {
            Ok(()) => tracing::warn!("Pushover cleared alert sent"),
            Err(e) => tracing::warn!("Pushover cleared alert failed: {e}"),
        }
    });
}

/// Deliver a triggered-alert message and report the outcome to the debounce:
/// a successful delivery starts the cooldown and marks the alerts active; a
/// failed one releases them so the next poll retries immediately.
pub(crate) async fn deliver_triggered_alerts(
    debounce: std::sync::Arc<tokio::sync::Mutex<AlertDebounce>>,
    config: AlertsConfig,
    text: String,
    alert_types: Vec<AlertType>,
) {
    let delivered = dispatch_alert_text(&config, &text, "alert").await;
    debounce
        .lock()
        .await
        .record_delivery(&alert_types, delivered);
}

// ---------------------------------------------------------------------------
// Notification body builder
// ---------------------------------------------------------------------------

/// Build the plain-text notification message for triggered alerts.
pub fn build_alert_message(snapshot: &InverterSnapshot, alerts: &[AlertType]) -> String {
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let mut msg = format!("⚡ HEM Alert — {}\n", time);
    msg.push_str("━━━━━━━━━━━━━━━━━━━━━━━━\n");

    msg.push_str("Triggers:\n");
    for alert in alerts {
        msg.push_str(&format!("  🔸 {}\n", alert.human_name()));
    }

    msg.push_str("\nSystem Status:\n");
    msg.push_str(&format!(
        "  Battery temp: {:.1}°C\n  Battery SOC: {}%\n  Solar: {} W\n  Grid: {} W\n  Home: {} W\n  Battery Pwr: {} W\n  Grid Online: {}\n  Inverter temp: {:.1}°C\n",
        snapshot.battery_temperature,
        snapshot.soc,
        snapshot.solar_power,
        snapshot.grid_power,
        snapshot.home_power,
        snapshot.battery_power,
        if snapshot.grid_online { "Yes" } else { "No" },
        snapshot.inverter_temperature,
    ));

    msg
}

/// Build a "problem cleared" notification message.
pub fn build_cleared_message(snapshot: &InverterSnapshot, alerts: &[AlertType]) -> String {
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let mut msg = format!("✅ HEM All Clear — {}\n", time);
    msg.push_str("━━━━━━━━━━━━━━━━━━━━━━━━\n");

    msg.push_str("Resolved:\n");
    for alert in alerts {
        msg.push_str(&format!("  ▪ {} — back to normal\n", alert.human_name()));
    }

    msg.push_str("\nSystem Status:\n");
    msg.push_str(&format!(
        "  Battery temp: {:.1}°C\n  Battery SOC: {}%\n  Solar: {} W\n  Grid: {} W\n  Home: {} W\n  Battery Pwr: {} W\n  Grid Online: {}\n  Inverter temp: {:.1}°C\n",
        snapshot.battery_temperature,
        snapshot.soc,
        snapshot.solar_power,
        snapshot.grid_power,
        snapshot.home_power,
        snapshot.battery_power,
        if snapshot.grid_online { "Yes" } else { "No" },
        snapshot.inverter_temperature,
    ));

    msg
}

/// Build a "lost contact" notification message. Fired by the poll loop
/// (not by [`evaluate_alerts`], which has no access to connection state).
pub fn build_connection_lost_message(host: &str) -> String {
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let host = crate::alerts::report::escape_html(host);
    let mut msg = format!("📡 HEM Connection Lost — {}\n", time);
    msg.push_str("━━━━━━━━━━━━━━━━━━━━━━━━\n");
    msg.push_str(&format!(
        "Lost contact with inverter at <b>{host}</b>.\nReconnection is in progress."
    ));
    msg
}

/// Build a "contact restored" notification message.
pub fn build_connection_restored_message(host: &str) -> String {
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let host = crate::alerts::report::escape_html(host);
    let mut msg = format!("✅ HEM Connection Restored — {}\n", time);
    msg.push_str("━━━━━━━━━━━━━━━━━━━━━━━━\n");
    msg.push_str(&format!("Contact with <b>{host}</b> re-established."));
    msg
}

/// Build a "battery connection lost" notification message (issue #272).
/// `battery_number` is 1-based (battery #1 = primary LV pack / first HV
/// BMU); `slave_addr` is the Modbus address it was last seen at.
pub fn build_battery_connection_lost_message(battery_number: usize, slave_addr: u8) -> String {
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let mut msg = format!("🔋 HEM Battery Connection Lost — {}\n", time);
    msg.push_str("━━━━━━━━━━━━━━━━━━━━━━━━\n");
    msg.push_str(&format!(
        "Battery <b>#{battery_number}</b> (Modbus 0x{slave_addr:02X}) is not responding.\n",
    ));
    msg.push_str(
        "The inverter is still reachable — check the battery breaker/fuse.\n\
         Charging and solar self-consumption may be impacted.",
    );
    msg
}

/// Build a "battery connection restored" notification message (issue #272).
pub fn build_battery_connection_restored_message(battery_number: usize, slave_addr: u8) -> String {
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let mut msg = format!("✅ HEM Battery Connection Restored — {}\n", time);
    msg.push_str("━━━━━━━━━━━━━━━━━━━━━━━━\n");
    msg.push_str(&format!(
        "Battery <b>#{battery_number}</b> (Modbus 0x{slave_addr:02X}) is responding again.",
    ));
    msg
}

/// Build the system-level voltage-mismatch "connection lost" message
/// (issue #272, breaker-trip case). Same heading as the per-battery
/// variant so users see one alert family; the body explains the
/// inverter-versus-BMS voltage evidence.
pub fn build_battery_voltage_mismatch_message(inverter_v: f32, module_v: f32) -> String {
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let mut msg = format!("🔋 HEM Battery Connection Lost — {}\n", time);
    msg.push_str("━━━━━━━━━━━━━━━━━━━━━━━━\n");
    msg.push_str(&format!(
        "Inverter battery voltage has collapsed to <b>{inverter_v:.1} V</b> while the battery still reports <b>{module_v:.1} V</b>.\n",
    ));
    msg.push_str(
        "The battery is communicating normally — check the battery breaker/fuse on the DC path.\n\
         Charging and solar self-consumption may be impacted.",
    );
    msg
}

/// Build the system-level voltage-mismatch "connection restored" message
/// (issue #272, breaker-trip case).
pub fn build_battery_voltage_mismatch_restored_message(inverter_v: f32) -> String {
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let mut msg = format!("✅ HEM Battery Connection Restored — {}\n", time);
    msg.push_str("━━━━━━━━━━━━━━━━━━━━━━━━\n");
    msg.push_str(&format!(
        "Inverter battery voltage has returned to normal ({inverter_v:.1} V).",
    ));
    msg
}

/// Send a connection-lost notification to all configured channels. Called
/// from the poll loop's disconnect path. Honours the `connection_lost_enabled`
/// toggle and the standard channel-config gates.
pub async fn send_connection_lost_notification(
    state: &std::sync::Arc<crate::inverter::poll::AppState>,
    host: &str,
) {
    let config = state.alert_config.lock().await.clone();
    if !config.enabled || !config.connection_lost_enabled {
        return;
    }
    let text = build_connection_lost_message(host);
    let token = config.telegram_bot_token.clone();
    let chat_id = config.telegram_chat_id.clone();
    let ntfy_topic = config.ntfy_topic.clone();
    let ntfy_server = config.ntfy_server.clone();
    let pushover_token = config.pushover_app_token.clone();
    let pushover_key = config.pushover_user_key.clone();
    let text_clone = text.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if !token.is_empty() && !chat_id.is_empty() {
            if let Err(e) = send_telegram_message(&token, &chat_id, &text_clone) {
                tracing::warn!("Telegram connection-lost notification failed: {e}");
            }
        }
        if !ntfy_topic.is_empty() {
            if let Err(e) = send_ntfy_message(&ntfy_topic, &ntfy_server, &text_clone) {
                tracing::warn!("ntfy connection-lost notification failed: {e}");
            }
        }
        if !pushover_token.is_empty() && !pushover_key.is_empty() {
            if let Err(e) = send_pushover_message(&pushover_token, &pushover_key, &text_clone) {
                tracing::warn!("Pushover connection-lost notification failed: {e}");
            }
        }
    })
    .await;
}

/// Send a connection-restored notification to all configured channels.
pub async fn send_connection_restored_notification(
    state: &std::sync::Arc<crate::inverter::poll::AppState>,
    host: &str,
) {
    let config = state.alert_config.lock().await.clone();
    if !config.enabled || !config.connection_lost_enabled {
        return;
    }
    let text = build_connection_restored_message(host);
    let token = config.telegram_bot_token.clone();
    let chat_id = config.telegram_chat_id.clone();
    let ntfy_topic = config.ntfy_topic.clone();
    let ntfy_server = config.ntfy_server.clone();
    let pushover_token = config.pushover_app_token.clone();
    let pushover_key = config.pushover_user_key.clone();
    let text_clone = text.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if !token.is_empty() && !chat_id.is_empty() {
            if let Err(e) = send_telegram_message(&token, &chat_id, &text_clone) {
                tracing::warn!("Telegram connection-restored notification failed: {e}");
            }
        }
        if !ntfy_topic.is_empty() {
            if let Err(e) = send_ntfy_message(&ntfy_topic, &ntfy_server, &text_clone) {
                tracing::warn!("ntfy connection-restored notification failed: {e}");
            }
        }
        if !pushover_token.is_empty() && !pushover_key.is_empty() {
            if let Err(e) = send_pushover_message(&pushover_token, &pushover_key, &text_clone) {
                tracing::warn!("Pushover connection-restored notification failed: {e}");
            }
        }
    })
    .await;
}

/// Send a battery connection-lost notification to all configured channels
/// (issue #272). Honours the `battery_connection_lost_enabled` toggle and
/// the standard channel-config gates.
pub async fn send_battery_connection_lost_notification(
    state: &std::sync::Arc<crate::inverter::poll::AppState>,
    battery_number: usize,
    slave_addr: u8,
) {
    let config = state.alert_config.lock().await.clone();
    if !config.enabled || !config.battery_connection_lost_enabled {
        return;
    }
    let text = build_battery_connection_lost_message(battery_number, slave_addr);
    dispatch_alert_text(&config, &text, "battery-connection-lost").await;
}

/// Send a battery connection-restored notification to all configured
/// channels (issue #272).
pub async fn send_battery_connection_restored_notification(
    state: &std::sync::Arc<crate::inverter::poll::AppState>,
    battery_number: usize,
    slave_addr: u8,
) {
    let config = state.alert_config.lock().await.clone();
    if !config.enabled || !config.battery_connection_lost_enabled {
        return;
    }
    let text = build_battery_connection_restored_message(battery_number, slave_addr);
    dispatch_alert_text(&config, &text, "battery-connection-restored").await;
}

/// Send the system-level voltage-mismatch "connection lost" notification
/// (issue #272, breaker-trip case: inverter-side voltage collapsed while
/// the BMS still reports healthy module voltages). Same toggles as the
/// per-battery variant; the poll loop additionally suppresses it when any
/// battery is already confirmed lost via the per-battery path.
pub async fn send_battery_voltage_mismatch_notification(
    state: &std::sync::Arc<crate::inverter::poll::AppState>,
    inverter_v: f32,
    module_v: f32,
) {
    let config = state.alert_config.lock().await.clone();
    if !config.enabled || !config.battery_connection_lost_enabled {
        return;
    }
    let text = build_battery_voltage_mismatch_message(inverter_v, module_v);
    dispatch_alert_text(&config, &text, "battery-voltage-mismatch").await;
}

/// Send the system-level voltage-mismatch "connection restored"
/// notification (issue #272, breaker-trip case).
pub async fn send_battery_voltage_mismatch_restored_notification(
    state: &std::sync::Arc<crate::inverter::poll::AppState>,
    inverter_v: f32,
) {
    let config = state.alert_config.lock().await.clone();
    if !config.enabled || !config.battery_connection_lost_enabled {
        return;
    }
    let text = build_battery_voltage_mismatch_restored_message(inverter_v);
    dispatch_alert_text(&config, &text, "battery-voltage-mismatch-restored").await;
}

/// Build the notification for a Cosy slot that is running, or about to start,
/// while something is stopping HEM from setting its charge times (issue #366).
pub fn build_cosy_blocked_message(
    slot: &crate::settings::CosySlot,
    started: bool,
    reason: &str,
) -> String {
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let reason = crate::alerts::report::escape_html(reason);
    let window = format!(
        "<b>{:02}:{:02}–{:02}:{:02}</b> (target {}%)",
        slot.start_hour, slot.start_minute, slot.end_hour, slot.end_minute, slot.target_soc
    );
    let mut msg = format!("⚠️ HEM Cosy Charging Held Back — {time}\n");
    msg.push_str("━━━━━━━━━━━━━━━━━━━━━━━━\n");
    if started {
        msg.push_str(&format!(
            "The Cosy slot {window} is under way, but HEM is not setting its charge times: {reason}.\n"
        ));
    } else {
        msg.push_str(&format!(
            "The Cosy slot {window} is about to start, but HEM cannot set its charge times: {reason}.\n"
        ));
    }
    msg.push_str("Cosy will resume by itself once this clears.");
    msg
}

/// What happened to a notification that was attempted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertDelivery {
    /// Alerts are off or no channel is configured, so nothing was attempted.
    Skipped,
    /// At least one channel accepted it.
    Delivered,
    /// Every configured channel failed; worth retrying.
    Failed,
}

fn telegram_configured(config: &crate::settings::AlertsConfig) -> bool {
    !config.telegram_bot_token.is_empty() && !config.telegram_chat_id.is_empty()
}

fn ntfy_configured(config: &crate::settings::AlertsConfig) -> bool {
    !config.ntfy_topic.is_empty()
}

fn pushover_configured(config: &crate::settings::AlertsConfig) -> bool {
    !config.pushover_app_token.is_empty() && !config.pushover_user_key.is_empty()
}

/// Whether any delivery channel (Telegram, ntfy, Pushover) is configured.
/// The per-channel predicates are shared with [`dispatch_alert_text`], so a
/// channel cannot count as configured here yet be skipped there, or the
/// reverse.
pub(crate) fn has_delivery_channel(config: &crate::settings::AlertsConfig) -> bool {
    telegram_configured(config) || ntfy_configured(config) || pushover_configured(config)
}

/// Send the Cosy-blocked notification to every configured channel. There is
/// no per-type toggle: it follows the master alerts switch and whichever
/// channels the user has set up.
pub async fn send_cosy_blocked_notification(
    state: &std::sync::Arc<crate::inverter::poll::AppState>,
    text: &str,
) -> AlertDelivery {
    send_text_notification(state, text, "cosy-blocked").await
}

/// Send a pre-built message to every configured channel, reporting what
/// happened so the caller can retry only genuine failures. Follows the
/// master alerts switch; there is no per-type toggle.
pub(crate) async fn send_text_notification(
    state: &std::sync::Arc<crate::inverter::poll::AppState>,
    text: &str,
    kind: &'static str,
) -> AlertDelivery {
    let config = state.alert_config.lock().await.clone();
    if !config.enabled || !has_delivery_channel(&config) {
        return AlertDelivery::Skipped;
    }
    if dispatch_alert_text(&config, text, kind).await {
        AlertDelivery::Delivered
    } else {
        AlertDelivery::Failed
    }
}

/// Fan a pre-built alert message out to every configured channel.
/// Shared by the battery connection-lost/restored senders above.
pub(crate) async fn dispatch_alert_text(
    config: &crate::settings::AlertsConfig,
    text: &str,
    kind: &'static str,
) -> bool {
    let token = config.telegram_bot_token.clone();
    let chat_id = config.telegram_chat_id.clone();
    let ntfy_topic = config.ntfy_topic.clone();
    let ntfy_server = config.ntfy_server.clone();
    let pushover_token = config.pushover_app_token.clone();
    let pushover_key = config.pushover_user_key.clone();
    let text_clone = text.to_string();
    let (use_telegram, use_ntfy, use_pushover) = (
        telegram_configured(config),
        ntfy_configured(config),
        pushover_configured(config),
    );
    tokio::task::spawn_blocking(move || {
        let mut delivered = false;
        if use_telegram {
            match send_telegram_message(&token, &chat_id, &text_clone) {
                Ok(()) => delivered = true,
                Err(e) => tracing::warn!("Telegram {kind} notification failed: {e}"),
            }
        }
        if use_ntfy {
            match send_ntfy_message(&ntfy_topic, &ntfy_server, &text_clone) {
                Ok(()) => delivered = true,
                Err(e) => tracing::warn!("ntfy {kind} notification failed: {e}"),
            }
        }
        if use_pushover {
            match send_pushover_message(&pushover_token, &pushover_key, &text_clone) {
                Ok(()) => delivered = true,
                Err(e) => tracing::warn!("Pushover {kind} notification failed: {e}"),
            }
        }
        delivered
    })
    .await
    .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Forecast plan auto-apply notifications
// ---------------------------------------------------------------------------

/// Notification text for a dispatch hold the inverter won't take (issue
/// #431). Sent once per smart charge.
pub fn build_dispatch_hold_failing_message() -> String {
    "⚠️ Couldn't pause the battery for your car's smart charge, so it may be charging the \
     car. HEM keeps trying until the charge ends."
        .to_string()
}

/// Notification text for a battery pause the inverter won't take, worded for
/// the feature that owns it (code review #10). Only the dispatch hold is about
/// the car's smart charge; a load or temperature limiter pause is not.
pub fn build_hold_failing_message(source: Option<&str>) -> String {
    let owner = match source {
        Some("dispatch_hold") => return build_dispatch_hold_failing_message(),
        Some("load_limiter") => "for the Load Discharge Limiter",
        Some("temperature_limiter") => "for the temperature limiter",
        Some("manual_pause") => "as you asked",
        _ => "for HEM's battery pause",
    };
    format!(
        "⚠️ Couldn't pause the battery {owner}, so it may still be discharging. HEM keeps \
         trying while the pause is needed."
    )
}

/// Notification text for a restore after a smart charge the inverter didn't
/// take in 15 minutes, which HEM has given up. `detail` is what to put back.
pub fn build_dispatch_hold_gave_up_message(detail: &str) -> String {
    format!(
        "⚠️ Couldn't put the battery settings back after your car's smart charge, and HEM has \
         stopped trying, so the battery may still be paused. Set it back to: {detail}."
    )
}

/// Notification text for a shared native pause (the load or temperature
/// limiter, or a manual native pause) whose restore the inverter didn't take
/// in 15 minutes (issue #529). `detail` is what to put back.
pub fn build_native_pause_gave_up_message(detail: &str) -> String {
    format!(
        "⚠️ Couldn't put the battery's pause settings back, and HEM has stopped trying, so \
         the battery may still be paused. Set it back to: {detail}."
    )
}

/// Notification text for a battery top-up during a smart charge whose
/// charge settings the inverter isn't taking (issue #434).
pub fn build_dispatch_charge_failing_message() -> String {
    "⚠️ Couldn't set the battery charging during your car's smart charge. HEM keeps trying \
     until the charge ends."
        .to_string()
}

/// Notification text for a top-up restore the inverter didn't take in 15
/// minutes, which HEM has given up. `detail` is what to put back.
pub fn build_dispatch_charge_gave_up_message(detail: &str) -> String {
    format!(
        "⚠️ Couldn't put the charge settings back after topping the battery up during your \
         car's smart charge, and HEM has stopped trying. Set them back to: {detail}."
    )
}

/// Notification text for a Spread Charge limit the inverter didn't take back
/// in 15 minutes, which HEM has given up on (issue #508). `detail` is what to
/// put back.
pub fn build_plan_rate_gave_up_message(detail: &str) -> String {
    format!(
        "⚠️ HEM lowered the battery's charge limit for tonight's planned charge but couldn't \
         put it back, and has stopped trying. {detail}."
    )
}

/// How often an undelivered dispatch-hold alert is resent, and for how long.
pub(crate) const HOLD_ALERT_RESEND_SECS: u64 = 5 * 60;
pub(crate) const HOLD_ALERT_RESEND_ATTEMPTS: u32 = 12;

/// Deliver the one dispatch-hold alert for a smart charge (issue #431). A
/// failed delivery is resent every 5 minutes for up to an hour, like the SOC
/// alerts' outbox, and stops once the hold is no longer failing so a late
/// message never reports a problem that has gone.
pub(crate) async fn deliver_hold_failing_alert<S, SF, F, FF>(mut send: S, mut still_failing: F)
where
    S: FnMut() -> SF,
    SF: std::future::Future<Output = AlertDelivery>,
    F: FnMut() -> FF,
    FF: std::future::Future<Output = bool>,
{
    if send().await != AlertDelivery::Failed {
        return;
    }
    for _ in 0..HOLD_ALERT_RESEND_ATTEMPTS {
        tokio::time::sleep(Duration::from_secs(HOLD_ALERT_RESEND_SECS)).await;
        if !still_failing().await {
            return;
        }
        if send().await != AlertDelivery::Failed {
            return;
        }
    }
    tracing::warn!("Dispatch hold: couldn't deliver the pause-failure alert after an hour");
}

/// Notification text for the auto-applied charging plan: charge slot 1
/// was (re)written with the plan's window at the user's lead time before
/// the cheap tariff window.
/// "tomorrow", or for today's window "today" when it starts in the daytime
/// (06:00–18:00, e.g. Cosy's 13:00, issue #453) and "tonight" otherwise.
fn plan_day_word(start_hhmm: u16, tomorrow: bool) -> &'static str {
    if tomorrow {
        "tomorrow"
    } else if (600..1800).contains(&start_hhmm) {
        "today"
    } else {
        "tonight"
    }
}

pub fn build_plan_applied_message(
    start_hhmm: u16,
    end_hhmm: u16,
    kwh: f64,
    tomorrow: bool,
) -> String {
    let when = plan_day_word(start_hhmm, tomorrow);
    format!(
        "📋 Charging plan applied — {:.1} kWh {} {:02}:{:02}–{:02}:{:02} (charge rate 100%).",
        kwh,
        when,
        start_hhmm / 100,
        start_hhmm % 100,
        end_hhmm / 100,
        end_hhmm % 100
    )
}

/// Notification text for an auto-applied hold-through-window plan (issue
/// #359): charge slot 1 spans the cheap window with a target SOC the
/// inverter charges to and then holds.
pub fn build_plan_applied_hold_message(
    start_hhmm: u16,
    end_hhmm: u16,
    target_soc: u8,
    kwh: f64,
    tomorrow: bool,
) -> String {
    let when = plan_day_word(start_hhmm, tomorrow);
    format!(
        "📋 Charging plan applied — charge to {}% {} {:02}:{:02}–{:02}:{:02} (about {:.1} kWh), \
         then hold it there while the grid supplies the house.",
        target_soc,
        when,
        start_hhmm / 100,
        start_hhmm % 100,
        end_hhmm / 100,
        end_hhmm % 100,
        kwh
    )
}

/// Notification text for a no-charge-needed plan: the trigger ran but
/// cleared charge slot 1 (back to Eco) instead of writing a schedule.
/// With every cheap window planned (issue #453) it is cleared only until
/// the next cheap period's plan.
pub fn build_plan_cleared_message(every_cheap_window: bool) -> String {
    if every_cheap_window {
        "📋 Charging plan applied — no charge needed before the next cheap period, charge slot 1 cleared."
            .to_string()
    } else {
        "📋 Charging plan applied — no charge needed, charge slot 1 cleared for tonight."
            .to_string()
    }
}

/// Notification text for an auto-apply trigger that ran but could not
/// produce or apply a plan (planner has no recommendation, or the
/// computation failed).
pub fn build_plan_unavailable_message(reason: &str) -> String {
    format!("⚠️ Charging plan not applied — {reason}")
}

/// Send a Forecast-plan notification to all configured channels. Honours
/// only the master alerts toggle (`AlertsConfig::enabled`) — there is no
/// per-type switch, so enabling auto-apply with alerts configured just
/// works. Delivery failures are logged and never retried; they never
/// block or re-run the apply itself.
pub async fn send_plan_notification(
    state: &std::sync::Arc<crate::inverter::poll::AppState>,
    text: &str,
) {
    let config = state.alert_config.lock().await.clone();
    if !config.enabled {
        return;
    }
    dispatch_alert_text(&config, text, "forecast-plan").await;
}

// ---------------------------------------------------------------------------
// Telegram sender
// ---------------------------------------------------------------------------

/// Hard end-to-end timeout for any single Telegram Bot API HTTP call.
///
/// `getUpdates` uses a server-side long-poll (`timeout=10`), so the server
/// legitimately holds an idle connection open for up to 10s. This constant
/// must exceed that by a comfortable margin; 20s gives ~10s headroom for a
/// healthy empty poll while bounding any network-layer stall to 20s instead
/// of the OS TCP timeout (which is **minutes** and froze the whole poller).
///
/// See `telegram_agent()`.
const TELEGRAM_HTTP_TIMEOUT: u64 = 20;

/// Shared HTTP agent for all Telegram Bot API calls.
///
/// Two defences against the recurring `Telegram poll error: timeout: global`
/// that a NAT'd / containerised network path produces roughly every 5
/// minutes:
///
/// * **No connection pooling.** `max_idle_connections` and
///   `max_idle_connections_per_host` are both pinned to `0`, so every Bot API
///   call opens a fresh TCP+TLS connection. The recurring stall happens when a
///   middlebox silently reaps the TCP state of an *idle pooled* connection and
///   the poller then reuses that half-open socket (its request bytes vanish
///   until the global timeout fires). A brand-new connection is always far
///   too young for such a reaper (which acts on minutes of idle time), so the
///   stale-socket reuse path can't occur. (TCP keepalive would be the more
///   efficient fix, but ureq 3.x keeps its `TcpTransport` in a private module
///   and exposes no public socket/transport hook, so it isn't reachable from
///   application code without re-implementing the whole HTTP/1.1 transport.)
/// * **Global end-to-end timeout** ([`TELEGRAM_HTTP_TIMEOUT`]) so a genuinely
///   stalled call still can't freeze the single-threaded poll loop for the
///   OS-level TCP timeout (minutes). Repeated stalls are damped by
///   [`PollBackoff`] in the poll loop.
///
/// The agent is shared via [`OnceLock`]; with pooling disabled each call pays
/// its own TCP+TLS setup, which is negligible against the ~13s poll cadence.
fn telegram_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(TELEGRAM_HTTP_TIMEOUT)))
            // Disable connection pooling entirely — see the doc comment above.
            // This is the root-cause fix for the recurring
            // `timeout: global` polls: never reuse a (possibly reaped)
            // pooled socket.
            .max_idle_connections(0)
            .max_idle_connections_per_host(0)
            // Translate 4xx/5xx to `Err(ureq::Error::StatusCode(code))` —
            // **disabled** so the callers can read Telegram's descriptive
            // error body (e.g. "Bad Request: chat not found", "Bad Request:
            // can't parse entities"). With the default `true`, ureq 3 throws
            // away the response on non-2xx and only the bare code survives,
            // which made every Telegram failure show up in the log as
            // "Telegram API 400" with no clue what actually went wrong.
            .http_status_as_error(false)
            .build();
        ureq::Agent::new_with_config(config)
    })
}

/// Hard end-to-end timeout for any single ntfy / Pushover send (review H13).
///
/// Both senders used to call `ureq::post(...)` — the process-wide default
/// agent, which has **no** timeout at all and keeps pooled connections.
/// They are also the only senders on that default agent, so they inherited
/// exactly the stale-pooled-socket stall the [`telegram_agent`] rework
/// root-caused, but unbounded: a self-hosted ntfy server that blackholes
/// packets held its sender for the OS TCP timeout (minutes). Both now share
/// this dedicated agent — fresh connection per send, hard ceiling. Unlike
/// Telegram there is no long-poll, so 10 s is a comfortable budget.
const NOTIFY_HTTP_TIMEOUT: u64 = 10;

/// Shared HTTP agent for all ntfy and Pushover sends. See
/// [`NOTIFY_HTTP_TIMEOUT`] for why this exists and is not the default agent.
fn notify_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(NOTIFY_HTTP_TIMEOUT)))
            // Never reuse a pooled socket — same rationale as
            // [`telegram_agent`]'s pooling disable.
            .max_idle_connections(0)
            .max_idle_connections_per_host(0)
            .http_status_as_error(false)
            .build();
        ureq::Agent::new_with_config(config)
    })
}

/// When each notification channel last delivered and last failed, for
/// `GET /api/health` (issue #503). One per channel, so a dead channel shows
/// even while another gets through; process-wide because the senders below
/// are plain functions with no `AppState`.
static TELEGRAM_DELIVERY: crate::health::DeliveryMarks = crate::health::DeliveryMarks::new();
static NTFY_DELIVERY: crate::health::DeliveryMarks = crate::health::DeliveryMarks::new();
static PUSHOVER_DELIVERY: crate::health::DeliveryMarks = crate::health::DeliveryMarks::new();

/// Note one send, made with credentials `key`, in `marks` and pass the
/// result on.
fn recorded(
    marks: &crate::health::DeliveryMarks,
    key: u64,
    result: Result<(), String>,
) -> Result<(), String> {
    marks.record(key, result.is_ok(), chrono::Utc::now().timestamp());
    result
}

fn telegram_key(bot_token: &str, chat_id: &str) -> u64 {
    crate::health::credentials_key(&[bot_token, chat_id])
}

fn ntfy_key(topic: &str, server: &str) -> u64 {
    crate::health::credentials_key(&[topic, server])
}

fn pushover_key(app_token: &str, user_key: &str) -> u64 {
    crate::health::credentials_key(&[app_token, user_key])
}

/// The delivery marks of every channel set up in `config`.
pub(crate) fn channel_marks(
    config: &crate::settings::AlertsConfig,
) -> Vec<crate::health::NotifyMarks> {
    [
        (telegram_configured(config), &TELEGRAM_DELIVERY),
        (ntfy_configured(config), &NTFY_DELIVERY),
        (pushover_configured(config), &PUSHOVER_DELIVERY),
    ]
    .into_iter()
    .filter(|(configured, _)| *configured)
    .map(|(_, marks)| marks.snapshot())
    .collect()
}

/// Start the delivery marks afresh for every channel whose credentials
/// differ between `old` and `new`: past sends with other credentials say
/// nothing about the new ones, and a send still in flight with the old ones
/// is ignored when it finishes.
pub(crate) fn reset_changed_channel_marks(
    old: &crate::settings::AlertsConfig,
    new: &crate::settings::AlertsConfig,
) {
    reset_changed(
        channel_keys(old).map(|(marks, _)| marks),
        channel_keys(old).map(|(_, key)| key),
        channel_keys(new).map(|(_, key)| key),
    );
}

/// Reset each of `marks` whose key differs between `old` and `new`.
fn reset_changed<const N: usize>(
    marks: [&crate::health::DeliveryMarks; N],
    old: [u64; N],
    new: [u64; N],
) {
    for ((marks, old), new) in marks.into_iter().zip(old).zip(new) {
        if old != new {
            marks.reset(new);
        }
    }
}

/// Each channel's marks with the fingerprint of its credentials in `config`.
fn channel_keys(
    config: &crate::settings::AlertsConfig,
) -> [(&'static crate::health::DeliveryMarks, u64); 3] {
    [
        (
            &TELEGRAM_DELIVERY,
            telegram_key(&config.telegram_bot_token, &config.telegram_chat_id),
        ),
        (
            &NTFY_DELIVERY,
            ntfy_key(&config.ntfy_topic, &config.ntfy_server),
        ),
        (
            &PUSHOVER_DELIVERY,
            pushover_key(&config.pushover_app_token, &config.pushover_user_key),
        ),
    ]
}

/// Send a notification via the Telegram Bot API.
///
/// Uses `ureq` (synchronous) — call from `tokio::task::spawn_blocking`.
pub fn send_telegram_message(bot_token: &str, chat_id: &str, text: &str) -> Result<(), String> {
    recorded(
        &TELEGRAM_DELIVERY,
        telegram_key(bot_token, chat_id),
        send_telegram_reply(bot_token, chat_id, text),
    )
}

/// [`send_telegram_message`] without counting towards the channel's health:
/// for replies to bot commands, which say nothing about whether alerts get
/// through.
pub(crate) fn send_telegram_reply(
    bot_token: &str,
    chat_id: &str,
    text: &str,
) -> Result<(), String> {
    let url = format!("https://api.telegram.org/bot{}/sendMessage", bot_token);

    let payload = serde_json::json!({
        "chat_id": chat_id,
        "text": text,
        "parse_mode": "HTML",
    });

    let body = serde_json::to_string(&payload).map_err(|e| format!("Failed to serialize: {e}"))?;

    let resp = match telegram_agent()
        .post(&url)
        .content_type("application/json")
        .send(&body)
    {
        Ok(r) => r,
        Err(e) => return Err(format!("HTTP transport error: {e}")),
    };

    let status = resp.status();
    if status.is_success() {
        Ok(())
    } else {
        // The shared `telegram_agent` is built with
        // `http_status_as_error(false)`, so non-2xx lands here and we can
        // read Telegram's descriptive error body (e.g. "Bad Request: chat
        // not found") instead of the bare code.
        let err_body = resp
            .into_body()
            .read_to_string()
            .unwrap_or_else(|_| "<read error>".to_string());
        Err(format!("Telegram API {status} (sendMessage): {err_body}"))
    }
}

/// Send a file (HTML report) as a document via the Telegram Bot API.
///
/// `caption` is sent as the message text below the document.
/// `parse_mode`: pass `Some("HTML")` when the caption contains intentional
/// Telegram-HTML tags (e.g. `<b>`, `<i>`); pass `None` for plain text. A
/// plain-text caption MUST NOT be sent with a parse_mode — Telegram
/// otherwise tries to HTML-parse the caption and returns 400
/// "can't parse entities" the moment it sees an unescaped `<`, `>`, or
/// `&` in user-supplied content (e.g. a support-bundle description).
/// Uses `sendDocument` with `multipart/form-data`. Reports don't count towards
/// the channel's health (`GET /api/health`): a rejected document says nothing
/// about whether alerts get through.
pub fn send_telegram_document(
    bot_token: &str,
    chat_id: &str,
    caption: &str,
    filename: &str,
    file_body: &[u8],
    parse_mode: Option<&str>,
) -> Result<(), String> {
    let url = format!("https://api.telegram.org/bot{bot_token}/sendDocument");

    let boundary = format!(
        "----HEM{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let crlf = "\r\n";

    let mut body = Vec::new();

    // chat_id field
    body.extend(format!("--{boundary}{crlf}").as_bytes());
    body.extend(format!("Content-Disposition: form-data; name=\"chat_id\"{crlf}").as_bytes());
    body.extend(crlf.as_bytes());
    body.extend(chat_id.as_bytes());
    body.extend(crlf.as_bytes());

    // document file
    body.extend(format!("--{boundary}{crlf}").as_bytes());
    body.extend(
        format!("Content-Disposition: form-data; name=\"document\"; filename=\"{filename}\"{crlf}")
            .as_bytes(),
    );
    body.extend(format!("Content-Type: application/json{crlf}").as_bytes());
    body.extend(crlf.as_bytes());
    body.extend(file_body);
    body.extend(crlf.as_bytes());

    // caption
    body.extend(format!("--{boundary}{crlf}").as_bytes());
    body.extend(format!("Content-Disposition: form-data; name=\"caption\"{crlf}").as_bytes());
    body.extend(crlf.as_bytes());
    body.extend(caption.as_bytes());
    body.extend(crlf.as_bytes());

    // parse_mode (only emitted when the caller asks for HTML formatting).
    // Omitting the field for plain-text captions prevents Telegram from
    // HTML-parsing user input and returning 400 on the first stray `<`/`&`.
    if let Some(mode) = parse_mode {
        body.extend(format!("--{boundary}{crlf}").as_bytes());
        body.extend(
            format!("Content-Disposition: form-data; name=\"parse_mode\"{crlf}").as_bytes(),
        );
        body.extend(crlf.as_bytes());
        body.extend(mode.as_bytes());
        body.extend(crlf.as_bytes());
    }

    // end
    body.extend(format!("--{boundary}--{crlf}").as_bytes());

    // The shared `telegram_agent` is built with `http_status_as_error(false)`
    // so `send` returns `Ok(response)` for any status and we can read
    // Telegram's descriptive error body on failure (e.g. "Bad Request: chat
    // not found", "Bad Request: can't parse entities"). Without that, ureq 3
    // would discard the response on non-2xx and the log would only show
    // "Telegram API 400" with no way to tell *why*.
    let resp = telegram_agent()
        .post(&url)
        .content_type(&format!("multipart/form-data; boundary={boundary}"))
        .send(body)
        .map_err(|e| format!("HTTP transport error: {e}"))?;

    let status = resp.status();
    if status.is_success() {
        Ok(())
    } else {
        let err_body = resp
            .into_body()
            .read_to_string()
            .unwrap_or_else(|_| "<read error>".to_string());
        Err(format!(
            "Telegram API {} (sendDocument): {err_body}",
            status
        ))
    }
}

/// Send a notification via ntfy.sh (or a self-hosted ntfy server).
///
/// Uses `ureq` (synchronous) — call from `tokio::task::spawn_blocking`.
/// `text` is Telegram HTML like every alert; it is sent as plain text
/// (see [`telegram_html_to_plain`]).
pub fn send_ntfy_message(topic: &str, server: &str, text: &str) -> Result<(), String> {
    recorded(
        &NTFY_DELIVERY,
        ntfy_key(topic, server),
        send_ntfy_message_via(notify_agent(), topic, server, text),
    )
}

/// Inner ntfy send taking the agent explicitly so tests can inject one
/// with a short timeout instead of waiting out the production budget.
fn send_ntfy_message_via(
    agent: &ureq::Agent,
    topic: &str,
    server: &str,
    text: &str,
) -> Result<(), String> {
    let url = format!("{}/{}", server.trim_end_matches('/'), topic);

    let server_display = server;
    let resp = match agent
        .post(&url)
        .content_type("text/plain")
        .send(telegram_html_to_plain(text))
    {
        Ok(r) => r,
        Err(ureq::Error::StatusCode(code)) => {
            return Err(format!("ntfy API {} at {}", code, server_display));
        }
        Err(e) => return Err(format!("HTTP transport error to {}: {e}", server_display)),
    };

    let status = resp.status();
    if status.is_success() {
        Ok(())
    } else {
        Err(format!("ntfy API {} at {}", status, server_display))
    }
}

/// Send a notification via the Pushover API.
///
/// Pushover is a paid-once-per-platform push notification service. Unlike
/// ntfy (topic-based pub/sub) it is credentialed: the app registers for an
/// app API token (<https://pushover.net/apps/build>) and each recipient has
/// a user key — two credentials, similar in spirit to Telegram's bot-token +
/// chat-id pair.
///
/// `text` is Telegram HTML like every alert, so it is sent with `html=1`:
/// Pushover renders the same `<b>`/`<i>` tags and decodes the entities
/// (issue #417). Pushover uses the app name (set at registration) as the
/// notification title, so the alert messages' built-in headers
/// (`⚡ HEM Alert — …`) carry through as the body.
/// Priority defaults to `0` (normal) to match the flat priority of the
/// existing Telegram/ntfy channels.
///
/// Uses `ureq` (synchronous) — call from `tokio::task::spawn_blocking`.
/// Pushover accepts `application/json`, so this mirrors
/// [`send_telegram_message`] rather than form-encoding.
pub fn send_pushover_message(app_token: &str, user_key: &str, text: &str) -> Result<(), String> {
    recorded(
        &PUSHOVER_DELIVERY,
        pushover_key(app_token, user_key),
        send_pushover_message_via(
            notify_agent(),
            "https://api.pushover.net/1/messages.json",
            app_token,
            user_key,
            text,
        ),
    )
}

/// Inner Pushover send taking the agent and URL explicitly so tests can
/// inject a short-timeout agent against a local mock server.
fn send_pushover_message_via(
    agent: &ureq::Agent,
    url: &str,
    app_token: &str,
    user_key: &str,
    text: &str,
) -> Result<(), String> {
    let payload = serde_json::json!({
        "token": app_token,
        "user": user_key,
        "message": text,
        "html": 1,
    });

    let body = serde_json::to_string(&payload).map_err(|e| format!("Failed to serialize: {e}"))?;

    let resp = match agent.post(url).content_type("application/json").send(&body) {
        Ok(r) => r,
        Err(ureq::Error::StatusCode(code)) => {
            return Err(format!(
                "Pushover API {} (check app token and user key)",
                code
            ));
        }
        Err(e) => return Err(format!("HTTP transport error: {e}")),
    };

    let status = resp.status();
    if status.is_success() {
        Ok(())
    } else {
        let text = resp
            .into_body()
            .read_to_string()
            .unwrap_or_else(|_| "<read error>".to_string());
        Err(format!("Pushover API {}: {}", status, text))
    }
}

/// Tags Telegram's HTML parse mode accepts. Only these are stripped, so text
/// that merely looks tag-like ("SOC <5%") is left alone.
const TELEGRAM_HTML_TAGS: &[&str] = &[
    "b",
    "strong",
    "i",
    "em",
    "u",
    "ins",
    "s",
    "strike",
    "del",
    "code",
    "pre",
    "a",
    "span",
    "tg-spoiler",
    "tg-emoji",
    "blockquote",
];

/// Convert a Telegram-HTML alert into plain text for ntfy (issue #417).
///
/// Every alert is built once as Telegram HTML; ntfy has no HTML, so the
/// formatting tags are dropped and the entities `escape_html` produces are
/// decoded. Tags are stripped before entities are decoded, so an escaped
/// `&lt;b&gt;` in a value comes through as the literal text `<b>`, and `&amp;`
/// is decoded last so `&amp;lt;` becomes `&lt;`, not `<`.
pub(crate) fn telegram_html_to_plain(text: &str) -> String {
    let mut stripped = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        stripped.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let tag_len = after
            .find(['>', '<'])
            .filter(|&end| after[end..].starts_with('>'));
        let is_tag = tag_len.is_some_and(|end| {
            let name = after[..end].strip_prefix('/').unwrap_or(&after[..end]);
            let name = name.split_whitespace().next().unwrap_or("");
            TELEGRAM_HTML_TAGS
                .iter()
                .any(|t| t.eq_ignore_ascii_case(name))
        });
        match tag_len {
            Some(end) if is_tag => rest = &after[end + 1..],
            _ => {
                stripped.push('<');
                rest = after;
            }
        }
    }
    stripped.push_str(rest);
    stripped
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

// ---------------------------------------------------------------------------
// Telegram command polling (e.g., /status)
// ---------------------------------------------------------------------------

/// Build a status message from the current inverter snapshot.
fn build_status_message(snapshot: &InverterSnapshot) -> String {
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let mut msg = format!("📡 <b>System Status</b> — {}\n", time);
    msg.push_str("━━━━━━━━━━━━━━━━━━━━━━━━\n");
    msg.push_str(&format!(
        "☀️ Solar: <b>{} W</b>  (PV1: {} W, PV2: {})\n",
        snapshot.solar_power, snapshot.pv1_power, snapshot.pv2_power
    ));
    msg.push_str(&format!("🏠 Home: <b>{} W</b>\n", snapshot.home_power));
    msg.push_str(&format!(
        "🔋 Battery: <b>{} W</b>  (SOC: <b>{}%</b>)\n",
        snapshot.battery_power, snapshot.soc
    ));
    msg.push_str(&format!("⚡ Grid: <b>{} W</b>\n", snapshot.grid_power));
    msg.push_str(&format!(
        "🌡️ Battery temp: {:.1}°C  |  Inverter: {:.1}°C\n",
        snapshot.battery_temperature, snapshot.inverter_temperature
    ));
    msg.push_str(&format!(
        "📶 Grid: {}\n",
        if snapshot.grid_online {
            "🟢 Online"
        } else {
            "🔴 Offline"
        }
    ));
    msg.push_str(&format!(
        "☀️ Today generated: <b>{:.1} kWh</b>\n",
        snapshot.today_solar_kwh
    ));
    msg.push_str(&format!(
        "📥 Today imported: <b>{:.1} kWh</b>\n",
        snapshot.today_import_kwh
    ));
    msg.push_str(&format!(
        "📤 Today exported: <b>{:.1} kWh</b>\n",
        snapshot.today_export_kwh
    ));
    msg
}

/// Per-module battery detail (for `/battery`).
fn build_battery_message(snapshot: &InverterSnapshot) -> String {
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let mut msg = format!("🔋 <b>Battery Detail</b> — {time}\n");
    msg.push_str("━━━━━━━━━━━━━━━━━━━━━━━━━\n");
    msg.push_str(&format!(
        "Overall: <b>{}%</b> SOC · {:.1}°C · {:.1}V · {} W\n",
        snapshot.soc,
        snapshot.battery_temperature,
        snapshot.battery_voltage,
        snapshot.battery_power
    ));
    msg.push_str(&format!(
        "Capacity: {:.1} kWh · State: {}\n",
        snapshot.battery_capacity_kwh,
        match snapshot.battery_state {
            crate::inverter::model::BatteryState::Charging => "Charging",
            crate::inverter::model::BatteryState::Discharging => "Discharging",
            crate::inverter::model::BatteryState::Idle => "Idle",
        }
    ));

    if snapshot.battery_modules.is_empty() {
        msg.push_str("\n<i>No per-module BMS data available.</i>");
    } else {
        msg.push_str(&format!(
            "\n<b>Modules ({})</b>:\n",
            snapshot.battery_modules.len()
        ));
        for m in &snapshot.battery_modules {
            msg.push_str(&format!(
                "  #{}: {}% · {:.1}°C · {:.1}V · {:.1}/{:.0}Ah · {} cycles\n",
                m.index,
                m.soc,
                m.temperature,
                m.voltage,
                m.remaining_capacity_ah,
                m.capacity_ah,
                m.num_cycles
            ));
        }
        msg.pop(); // trailing newline
    }
    msg
}

/// Battery mode and configuration (for `/mode`).
fn build_mode_message(snapshot: &InverterSnapshot) -> String {
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let mut msg = format!("⚙️ <b>Battery Mode</b> — {time}\n");
    msg.push_str("━━━━━━━━━━━━━━━━━━━━━━━━━\n");
    msg.push_str(&format!(
        "Mode: <b>{}</b>\n",
        match snapshot.battery_mode {
            crate::inverter::model::BatteryMode::Eco => "Eco",
            crate::inverter::model::BatteryMode::EcoPaused => "Eco (Paused)",
            crate::inverter::model::BatteryMode::TimedDemand => "Timed Demand",
            crate::inverter::model::BatteryMode::TimedExport => "Timed Export",
            crate::inverter::model::BatteryMode::ExportPaused => "Export (Paused)",
            crate::inverter::model::BatteryMode::Unknown => "Unknown",
        }
    ));
    msg.push_str(&format!(
        "Reserve: <b>{}%</b> · Target SOC: <b>{}%</b>\n",
        snapshot.battery_reserve, snapshot.target_soc
    ));
    // The raw register is a percentage of battery capacity on DC hybrids, not of
    // the inverter's maximum, so show it the way the UI does (issue #346).
    let limit_scale = crate::inverter::power_limit::PowerLimitScale::from_snapshot(snapshot);
    msg.push_str(&format!(
        "Charge rate: <b>{}%</b> · Discharge rate: <b>{}%</b>\n",
        limit_scale.raw_to_percent(u16::from(snapshot.charge_rate)),
        limit_scale.raw_to_percent(u16::from(snapshot.discharge_rate))
    ));

    // Active automation / status flags
    let mut flags: Vec<&str> = Vec::new();
    if snapshot.cosy_active {
        flags.push("Cosy charging");
    } else if snapshot.cosy_enabled {
        flags.push("Cosy idle");
    }
    if snapshot.agile_active {
        flags.push("Agile active");
    } else if snapshot.agile_enabled {
        flags.push("Agile idle");
    }
    if snapshot.auto_winter_active {
        flags.push("Auto-winter");
    }
    if snapshot.load_limiter_active {
        flags.push("Load limiter");
    }
    if snapshot.temperature_limiter_active {
        flags.push("Temperature limiter");
    }
    if snapshot.dispatch_hold_active {
        flags.push("Holding for car charging");
    }
    if flags.is_empty() {
        msg.push_str("Automation: none active");
    } else {
        msg.push_str(&format!("Active: {}", flags.join(", ")));
    }
    msg
}

/// System / firmware info (for `/version`).
fn build_version_message(snapshot: &InverterSnapshot) -> String {
    let mut msg = "📋 <b>System Info</b>\n".to_string();
    msg.push_str("━━━━━━━━━━━━━━━━━━━━━━━━━\n");
    msg.push_str(&format!("App: <b>v{}</b>\n", env!("CARGO_PKG_VERSION")));
    if !snapshot.device_type_display.is_empty() {
        msg.push_str(&format!("Device: {}\n", snapshot.device_type_display));
    }
    msg.push_str(&format!(
        "Serial: <code>{}</code>\n",
        snapshot.inverter_serial
    ));
    msg.push_str(&format!("ARM firmware: {}", snapshot.firmware_version));
    if !snapshot.dsp_firmware_version.is_empty() {
        msg.push_str(&format!(
            "\nDSP firmware: {}",
            snapshot.dsp_firmware_version
        ));
    }
    msg
}

/// List of available commands (for `/help` and `/start`).
fn build_help_message() -> String {
    let mut msg = "🤖 <b>Home Energy Manager</b>\n".to_string();
    msg.push_str("━━━━━━━━━━━━━━━━━━━━━━━━━\n");
    msg.push_str("<b>Commands</b>:\n");
    msg.push_str("/status — Live system status\n");
    msg.push_str("/today — Today's energy summary & cost\n");
    msg.push_str("/report — Yesterday's full consumption report\n");
    msg.push_str("/battery — Battery & module details\n");
    msg.push_str("/mode — Battery mode & settings\n");
    msg.push_str("/version — System & firmware info\n");
    msg.push_str("/help — Show this help");
    msg
}

/// Register the bot's command menu with Telegram so that typing `/`
/// auto-suggests the commands in the chat. Best-effort: failures are logged
/// but never fatal.
pub fn register_telegram_commands(bot_token: &str) {
    let url = format!("https://api.telegram.org/bot{}/setMyCommands", bot_token);
    let payload = serde_json::json!({
        "commands": [
            { "command": "status",  "description": "Live system status" },
            { "command": "today",   "description": "Today's energy summary & cost" },
            { "command": "report",  "description": "Yesterday's full consumption report" },
            { "command": "battery", "description": "Battery & module details" },
            { "command": "mode",    "description": "Battery mode & settings" },
            { "command": "version", "description": "System & firmware info" },
            { "command": "help",    "description": "Show available commands" },
        ]
    });
    let Ok(body) = serde_json::to_string(&payload) else {
        return;
    };
    match telegram_agent()
        .post(&url)
        .content_type("application/json")
        .send(&body)
    {
        Ok(r) if r.status().is_success() => {
            tracing::info!("Telegram command menu registered");
        }
        Ok(r) => {
            tracing::warn!("Telegram setMyCommands returned {}", r.status());
        }
        Err(e) => {
            tracing::warn!("Failed to register Telegram commands: {e}");
        }
    }
}

/// Extract the lowercase command name from an incoming message: trims
/// whitespace, takes the first token, and strips an optional `@botname`
/// suffix (Telegram sends this in group chats).
fn parse_command(text: &str) -> String {
    let first = text.split_whitespace().next().unwrap_or("");
    let without_suffix = first.split('@').next().unwrap_or(first);
    without_suffix
        .strip_prefix('/')
        .unwrap_or(without_suffix)
        .to_ascii_lowercase()
}

/// Build the `/today` summary by querying today's history and the configured
/// tariffs. Async because it locks the history DB and reads settings.
async fn get_readings_for_date_blocking(
    db: std::sync::Arc<crate::history::HistoryDb>,
    date: chrono::NaiveDate,
    car: Option<crate::history::car_charging::CarChargingConfig>,
) -> Result<Vec<crate::alerts::report::ReadingRow>, String> {
    tokio::task::spawn_blocking(move || db.get_readings_for_date_with_car(date, car.as_ref()))
        .await
        .map_err(|error| format!("history database worker failed: {error}"))?
}

async fn build_today_reply(state: &crate::inverter::poll::AppState) -> String {
    let today = chrono::Local::now().date_naive();
    let date_str = today.format("%A %d %B").to_string();

    let db_guard = state.history.lock().await;
    let db = db_guard.clone();
    drop(db_guard);

    let Some(db) = db else {
        return "⚠️ History database not available.".to_string();
    };

    // One read of the settings, so the rows and the summary agree on whether
    // the car is split out (issue #454).
    let settings = crate::settings::Settings::load_async().await;
    let car = crate::history::car_charging::CarChargingConfig::from_settings(&settings);
    let rows = match get_readings_for_date_blocking(db, today, car).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("Telegram /today query failed: {e}");
            return format!("⚠️ Could not read history: {e}");
        }
    };
    if rows.is_empty() {
        return "⚠️ No history data for today yet.".to_string();
    }

    match crate::alerts::report::generate_daily_summary_text(&rows, &date_str, &settings) {
        Some(s) => s,
        None => "⚠️ Not enough data to summarise today yet.".to_string(),
    }
}

/// Build the `/report` response — returns the HTML body, caption, and date
/// string for yesterday's full report, or `None` if insufficient data.
async fn build_report_reply(
    state: &crate::inverter::poll::AppState,
) -> Option<(String, String, String)> {
    let yesterday = chrono::Local::now()
        .date_naive()
        .checked_sub_signed(chrono::Duration::days(1))
        .unwrap_or_else(|| chrono::Local::now().date_naive());
    let date_str = yesterday.format("%A %d %B %Y").to_string();

    let db_guard = state.history.lock().await;
    let db = db_guard.clone();
    drop(db_guard);

    let settings = crate::settings::Settings::load_async().await;
    let car = crate::history::car_charging::CarChargingConfig::from_settings(&settings);
    let rows = get_readings_for_date_blocking(db?, yesterday, car)
        .await
        .ok()?;
    if rows.len() < 2 {
        return None;
    }

    let html = crate::alerts::report::generate_daily_report_html(&rows, &date_str)?;
    let caption = crate::alerts::report::generate_daily_summary_text(&rows, &date_str, &settings)
        .unwrap_or_else(|| "📊 Daily report".to_string());

    Some((html, caption, date_str))
}

// ---------------------------------------------------------------------------
// Poll backoff
// ---------------------------------------------------------------------------

/// Exponential backoff for repeated Telegram poll failures.
///
/// Each consecutive failure grows the sleep taken *before* the next poll,
/// geometrically up to [`Self::cap`]; a single success resets it to
/// [`Self::base`]. This damps log spam and request rate during a sustained
/// outage (revoked token, broken route to `api.telegram.org`, …) while still
/// probing for recovery. It complements [`telegram_agent`]'s no-pooling fix:
/// pooling stops the common stale-socket reuse, while backoff keeps the
/// poller well-behaved when the path is genuinely down.
///
/// Pure and deterministic — it keeps no clock — so the full state machine is
/// unit tested directly.
#[derive(Debug, Clone)]
pub(crate) struct PollBackoff {
    base: Duration,
    factor: u32,
    cap: Duration,
    /// Consecutive failures so far (drives the multiplier).
    consecutive_failures: u32,
}

impl PollBackoff {
    /// Build the backoff used by the Telegram poller: base 3s, factor ×2,
    /// cap 60s. The resulting sleep *after* N consecutive failures is
    /// `3, 6, 12, 24, 48, 60, 60, …` seconds, resetting to 3 on the first
    /// success.
    pub fn new_for_telegram() -> Self {
        Self::new(Duration::from_secs(3), 2, Duration::from_secs(60))
    }

    /// Build an explicit backoff. `factor` should be ≥ 2.
    pub const fn new(base: Duration, factor: u32, cap: Duration) -> Self {
        Self {
            base,
            factor,
            cap,
            consecutive_failures: 0,
        }
    }

    /// The delay the poller should sleep right now, given its failure history.
    ///
    /// Zero failures → [`Self::base`] (the healthy cadence). Each failure
    /// multiplies by [`Self::factor`], saturating at [`Self::cap`] and holding
    /// there until a success resets it.
    pub fn current_delay(&self) -> Duration {
        let mut delay = self.base;
        for _ in 0..self.consecutive_failures {
            delay = match delay.checked_mul(self.factor) {
                Some(d) if d <= self.cap => d,
                // Overflowed or crossed the cap: hold at the cap from here on.
                _ => return self.cap,
            };
        }
        delay
    }

    /// Record a failed poll and return the (now grown) delay to sleep before
    /// retrying.
    pub fn record_failure(&mut self) -> Duration {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.current_delay()
    }

    /// Record a successful poll; resets the next delay to [`Self::base`].
    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
    }

    /// Consecutive failures currently recorded (handy for logging/tests).
    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }
}

// ---------------------------------------------------------------------------
// Poll-error severity classification
// ---------------------------------------------------------------------------

/// How loudly a Telegram poll failure should be logged.
///
/// The `getUpdates` long-poll is *designed* to hold a connection open for up
/// to 10s (`timeout=10`) waiting for updates, so a timeout surfacing from it
/// is benign — it just means "no updates this cycle, try again." With the
/// stale-socket reuse now fixed (see [`telegram_agent`]'s no-pooling config),
/// a timeout is no longer the recurring NAT-reap symptom it once was; it's a
/// rare network blip that the [`PollBackoff`] handles gracefully. Such
/// timeouts are logged at [`PollErrorSeverity::Info`] so they don't clutter
/// the WARN-level console (which is the default for both stdout and the dev
/// log ring). Anything that *isn't* a timeout — DNS failure, connection
/// refused, a bad/expired bot token (HTTP 401), … — may indicate a real
/// misconfiguration or broken path the user should know about, so it stays at
/// [`PollErrorSeverity::Warn`]. Both severities still feed the backoff
/// counter, since either way the poll failed and we want to ease off if it
/// keeps happening.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PollErrorSeverity {
    /// Benign/expected (a timeout) — log at INFO.
    Info,
    /// May need user attention (DNS, auth, refused, …) — log at WARN.
    Warn,
}

/// Classify a Telegram poll error for logging. See [`PollErrorSeverity`].
///
/// Pure (and `&self`-free) so the full classification table is unit-tested
/// directly — there's no other way to exercise logging-level decisions.
pub(crate) fn poll_error_severity(err: &ureq::Error) -> PollErrorSeverity {
    // Every `Timeout` variant (Global, Connect, RecvResponse, …) is a benign
    // "the call didn't complete in time" — expected for a long-poll and
    // handled by the backoff. All other errors are surfaced as WARN.
    if matches!(err, ureq::Error::Timeout(_)) {
        PollErrorSeverity::Info
    } else {
        PollErrorSeverity::Warn
    }
}

type TelegramUpdate = (Option<i64>, i64, String);

fn parse_telegram_updates(data: &serde_json::Value) -> Vec<TelegramUpdate> {
    let mut updates = Vec::new();
    if let Some(results) = data["result"].as_array() {
        for update in results {
            let update_id = update.get("update_id").and_then(|value| value.as_i64());
            if let Some(msg) = update.get("message") {
                let chat_id = msg["chat"]["id"].as_i64().unwrap_or(0);
                let text = msg["text"].as_str().unwrap_or("").to_string();
                updates.push((update_id, chat_id, text));
            }
        }
    }
    updates
}

fn advance_telegram_offset(offset: i64, update_id: Option<i64>) -> i64 {
    match update_id {
        Some(update_id) if update_id >= offset => update_id.saturating_add(1),
        _ => offset,
    }
}

/// Spawns a background task that polls Telegram for commands and replies
/// with inverter data. Supported commands: `/status`, `/today`, `/battery`,
/// `/mode`, `/version`, `/help`.
///
/// Security: only the chat id configured in `alert_config.telegram_chat_id`
/// receives replies — every other chat is silently ignored. The task reads
/// `state.alert_config` on each cycle so config changes (token / chat id
/// updates) take effect without restart.
pub fn spawn_telegram_poller(state: std::sync::Arc<crate::inverter::poll::AppState>) {
    tracing::debug!("Telegram poller started");
    tokio::spawn(async move {
        let mut offset: i64 = 0;
        let mut commands_registered = false;
        // Exponential backoff on repeated poll failures. Starts at the healthy
        // 3s cadence and only grows after consecutive transport failures.
        let mut backoff = PollBackoff::new_for_telegram();
        loop {
            tokio::time::sleep(backoff.current_delay()).await;

            let config = state.alert_config.lock().await.clone();
            if !config.enabled || config.telegram_bot_token.is_empty() {
                // Token removed/alerts disabled — re-register the command menu
                // the next time a token is configured. This isn't a network
                // failure, so reset the backoff: the first real poll after
                // re-enabling should use the base interval, not whatever the
                // last outage grew it to.
                commands_registered = false;
                backoff.record_success();
                continue;
            }
            let token = config.telegram_bot_token.clone();
            // Only the configured chat may interact with the bot. If no chat
            // id is set, nobody can issue commands (consistent with alerts).
            let allowed_chat = config.telegram_chat_id.parse::<i64>().ok();

            // Register the command menu once per token (so `/` autocompletes).
            if !commands_registered {
                let reg_token = token.clone();
                tokio::task::spawn_blocking(move || register_telegram_commands(&reg_token))
                    .await
                    .ok();
                commands_registered = true;
            }

            let cur_offset = offset;
            let poll_token = token.clone();

            // Run the HTTP poll on a blocking thread so we don't stall the
            // async runtime. Transport errors come back as the typed
            // `ureq::Error` so the loop can classify them (benign timeout vs.
            // genuine failure) and grow the backoff; a successful poll (even
            // an empty one) resets it.
            let poll_outcome =
                tokio::task::spawn_blocking(move || -> Result<Vec<TelegramUpdate>, ureq::Error> {
                    let url = format!(
                        "https://api.telegram.org/bot{}/getUpdates?offset={}&timeout=10",
                        poll_token, cur_offset
                    );
                    match telegram_agent().get(&url).call() {
                        Ok(r) => {
                            let body = r.into_body().read_to_string().unwrap_or_default();
                            if let Ok(data) = serde_json::from_str::<serde_json::Value>(&body) {
                                Ok(parse_telegram_updates(&data))
                            } else {
                                // A body we couldn't parse isn't a transport
                                // failure — map it to an empty success so it
                                // doesn't trigger backoff.
                                Ok(Vec::new())
                            }
                        }
                        Err(e) => Err(e),
                    }
                })
                .await;

            let updates = match poll_outcome {
                Ok(Ok(updates)) => {
                    backoff.record_success();
                    updates
                }
                Ok(Err(err)) => {
                    // A poll failed. Grow the backoff either way (we want to
                    // ease off if it keeps happening), but log at a level
                    // matching the severity: a benign timeout is INFO (the
                    // long-poll simply returned no updates), while anything
                    // else (DNS, auth, refused, …) is WARN since it may need
                    // user attention.
                    let delay = backoff.record_failure();
                    let consecutive = backoff.consecutive_failures();
                    match poll_error_severity(&err) {
                        PollErrorSeverity::Info => tracing::debug!(
                            "Telegram poll timed out (benign — long-poll returned \
                             no updates); retrying in ~{delay:?} \
                             (consecutive timeouts: {consecutive})"
                        ),
                        PollErrorSeverity::Warn => tracing::warn!(
                            "Telegram poll error: {err}; backing off after {consecutive} \
                             consecutive failure(s), next attempt in ~{delay:?}"
                        ),
                    }
                    Vec::new()
                }
                Err(join_err) => {
                    // The spawn_blocking task itself failed (panic/cancel).
                    // This is never benign — a panic in the poll task signals a
                    // bug and warrants attention.
                    let delay = backoff.record_failure();
                    let consecutive = backoff.consecutive_failures();
                    tracing::warn!(
                        "Telegram poll task failed: {join_err}; backing off after {consecutive} \
                         consecutive failure(s), next attempt in ~{delay:?}"
                    );
                    Vec::new()
                }
            };

            for (update_id, chat_id, text) in &updates {
                offset = advance_telegram_offset(offset, *update_id);

                // Allowlist: only respond to the configured chat.
                match allowed_chat {
                    Some(allowed) if *chat_id == allowed => {}
                    _ => continue,
                }

                let cmd = parse_command(text);
                if cmd.is_empty() {
                    continue;
                }

                let reply = match cmd.as_str() {
                    "start" | "help" => build_help_message(),
                    "status" => {
                        let snapshot = state.latest_snapshot.lock().await;
                        match &*snapshot {
                            Some(s) => build_status_message(s),
                            None => "⚠️ No inverter data available yet. Waiting for connection..."
                                .to_string(),
                        }
                    }
                    "battery" => {
                        let snapshot = state.latest_snapshot.lock().await;
                        match &*snapshot {
                            Some(s) => build_battery_message(s),
                            None => "⚠️ No inverter data available yet.".to_string(),
                        }
                    }
                    "mode" => {
                        let snapshot = state.latest_snapshot.lock().await;
                        match &*snapshot {
                            Some(s) => build_mode_message(s),
                            None => "⚠️ No inverter data available yet.".to_string(),
                        }
                    }
                    "version" => {
                        let snapshot = state.latest_snapshot.lock().await;
                        match &*snapshot {
                            Some(s) => build_version_message(s),
                            None => "⚠️ No inverter data available yet.".to_string(),
                        }
                    }
                    "today" => build_today_reply(&state).await,
                    "report" => {
                        match build_report_reply(&state).await {
                            Some((html_body, caption, date_str)) => {
                                let cid_str = chat_id.to_string();
                                let token_c = token.clone();
                                let filename = format!("hem-report-{}.html", date_str);
                                tokio::task::spawn_blocking(move || {
                                    if let Err(e) = crate::alerts::send_telegram_document(
                                        &token_c,
                                        &cid_str,
                                        &caption,
                                        &filename,
                                        html_body.as_bytes(),
                                        Some("HTML"),
                                    ) {
                                        tracing::warn!("Telegram /report failed: {e}");
                                    }
                                });
                                continue; // already sent via document, skip text reply
                            }
                            None => "⚠️ Not enough data for yesterday's report yet.".to_string(),
                        }
                    }
                    // Unrecognized command from the allowed chat → help.
                    _ => build_help_message(),
                };

                let cid_str = chat_id.to_string();
                let token_c = token.clone();
                tracing::info!("Telegram: replying to '/{cmd}' for chat {chat_id}");
                tokio::task::spawn_blocking(move || {
                    if let Err(e) = send_telegram_reply(&token_c, &cid_str, &reply) {
                        tracing::warn!("Telegram reply failed: {e}");
                    }
                });
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {

    #[test]
    fn a_failing_pause_alert_names_the_feature_that_owns_it() {
        // Code review #10: a load-limiter pause the inverter wouldn't take
        // was reported as the car's smart charge.
        let dispatch = super::build_hold_failing_message(Some("dispatch_hold"));
        assert!(dispatch.contains("smart charge"), "{dispatch}");
        for source in [Some("load_limiter"), Some("native_pause"), None] {
            let text = super::build_hold_failing_message(source);
            assert!(!text.contains("car"), "{source:?}: {text}");
            assert!(text.contains("pause"), "{source:?}: {text}");
        }
        assert!(super::build_hold_failing_message(Some("load_limiter"))
            .contains("Load Discharge Limiter"));
    }

    #[test]
    fn the_spread_charge_alert_says_what_to_put_back() {
        let text = super::build_plan_rate_gave_up_message(
            "Set the battery charge limit back to 100% on the Control page",
        );
        assert!(text.contains("couldn't put it back"));
        assert!(text.ends_with("Set the battery charge limit back to 100% on the Control page."));
    }

    mod hold_alert_resend {
        use super::super::{deliver_hold_failing_alert, AlertDelivery, HOLD_ALERT_RESEND_ATTEMPTS};
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;

        // Second code review #8: the alert was marked sent before delivery and
        // a failure was thrown away, so a brief outage lost the one warning
        // that the battery may be emptying into the car.
        async fn run(results: Vec<AlertDelivery>, failing_for: u32) -> u32 {
            let sends = Arc::new(AtomicU32::new(0));
            let checks = Arc::new(AtomicU32::new(0));
            let results = Arc::new(results);
            deliver_hold_failing_alert(
                || {
                    let n = sends.fetch_add(1, Ordering::SeqCst) as usize;
                    let r = results.get(n).copied().unwrap_or(AlertDelivery::Failed);
                    async move { r }
                },
                || {
                    let n = checks.fetch_add(1, Ordering::SeqCst);
                    async move { n < failing_for }
                },
            )
            .await;
            sends.load(Ordering::SeqCst)
        }

        #[tokio::test(start_paused = true)]
        async fn a_failed_alert_is_resent_until_delivered() {
            let sent = run(
                vec![
                    AlertDelivery::Failed,
                    AlertDelivery::Failed,
                    AlertDelivery::Delivered,
                ],
                u32::MAX,
            )
            .await;
            assert_eq!(sent, 3);
        }

        #[tokio::test(start_paused = true)]
        async fn a_delivered_or_skipped_alert_is_sent_once() {
            assert_eq!(run(vec![AlertDelivery::Delivered], u32::MAX).await, 1);
            assert_eq!(run(vec![AlertDelivery::Skipped], u32::MAX).await, 1);
        }

        #[tokio::test(start_paused = true)]
        async fn the_resend_stops_once_the_hold_is_no_longer_failing() {
            // Failing at the first resend check, not at the second.
            assert_eq!(run(vec![], 1).await, 2);
        }

        #[tokio::test(start_paused = true)]
        async fn the_resend_gives_up_after_an_hour() {
            assert_eq!(run(vec![], u32::MAX).await, HOLD_ALERT_RESEND_ATTEMPTS + 1);
        }
    }

    use super::*;
    use crate::inverter::model::InverterSnapshot;

    #[test]
    fn plan_applied_message_formats_hhmm_and_kwh() {
        assert_eq!(
            build_plan_applied_message(230, 336, 3.24, false),
            "📋 Charging plan applied — 3.2 kWh tonight 02:30–03:36 (charge rate 100%)."
        );
    }

    #[test]
    fn plan_applied_message_zero_pads_and_says_tomorrow_for_forward_windows() {
        // 00:15–05:00 window occurring tomorrow: hours/minutes must be
        // zero-padded and the message must not say "tonight".
        assert_eq!(
            build_plan_applied_message(15, 500, 2.0, true),
            "📋 Charging plan applied — 2.0 kWh tomorrow 00:15–05:00 (charge rate 100%)."
        );
    }

    #[test]
    fn plan_cleared_message_explains_the_eco_fallback() {
        assert_eq!(
            build_plan_cleared_message(false),
            "📋 Charging plan applied — no charge needed, charge slot 1 cleared for tonight."
        );
        assert_eq!(
            build_plan_cleared_message(true),
            "📋 Charging plan applied — no charge needed before the next cheap period, charge slot 1 cleared."
        );
    }

    #[test]
    fn a_daytime_window_is_today_not_tonight() {
        // Issue #453: Cosy's 13:00 period.
        assert_eq!(
            build_plan_applied_message(1300, 1430, 4.5, false),
            "📋 Charging plan applied — 4.5 kWh today 13:00–14:30 (charge rate 100%)."
        );
        assert!(build_plan_applied_hold_message(1300, 1600, 60, 3.0, false)
            .contains("60% today 13:00–16:00"));
        assert!(build_plan_applied_message(2200, 2359, 3.0, false).contains("tonight 22:00"));
        assert!(build_plan_applied_message(400, 600, 3.0, false).contains("tonight 04:00"));
    }

    #[test]
    fn plan_unavailable_message_includes_the_reason() {
        assert_eq!(
            build_plan_unavailable_message("the plan computation failed"),
            "⚠️ Charging plan not applied — the plan computation failed"
        );
    }

    fn make_snapshot() -> InverterSnapshot {
        InverterSnapshot {
            battery_temperature: 35.0,
            soc: 80,
            solar_power: 5200,
            pv1_power: 3000,
            pv2_power: 2200,
            grid_power: -500,
            home_power: 1200,
            battery_power: -300,
            grid_online: true,
            grid_loss: false,
            battery_over_temp: false,
            max_ac_power_w: 6000,
            inverter_temperature: 42.0,
            ..Default::default()
        }
    }

    fn alerts_config() -> AlertsConfig {
        AlertsConfig {
            enabled: true,
            telegram_bot_token: "test:token".to_string(),
            telegram_chat_id: "12345".to_string(),
            cooldown_minutes: 30,
            batt_temp_min: 0.0,
            batt_temp_max: 45.0,
            inverter_temp_min: 8.0,
            inverter_temp_max: 60.0,
            soc_min: 10,
            soc_max: 95,
            grid_offline_enabled: false,
            inverter_trip_enabled: false,
            battery_over_temp_enabled: false,
            battery_connection_lost_enabled: true,
            connection_lost_enabled: false,
            solar_clipping_enabled: false,
            solar_clipping_ceiling_w: 0,
            cell_spread_alert_enabled: true,
            soc_anomaly_alert_enabled: true,
            schedule_reset_alert_enabled: true,
            full_charge_alert_enabled: true,
            car_charging_alert_enabled: false,
            export_summary_alert_enabled: false,
            full_charge_alert_days: 30,
            ntfy_topic: String::new(),
            ntfy_server: "https://ntfy.sh".to_string(),
            pushover_app_token: String::new(),
            pushover_user_key: String::new(),
            daily_report_enabled: false,
            daily_report_hour: 8,
            daily_report_minute: 0,
        }
    }

    // ================================================================
    // evaluate_alerts
    // ================================================================

    #[test]
    fn test_no_alerts_when_disabled() {
        let mut config = alerts_config();
        config.enabled = false;
        let alerts = evaluate_alerts(&make_snapshot(), &config);
        assert!(alerts.is_empty());
    }

    #[test]
    fn test_no_alerts_without_bot_token() {
        let mut config = alerts_config();
        config.telegram_bot_token.clear();
        let alerts = evaluate_alerts(&make_snapshot(), &config);
        assert!(alerts.is_empty());
    }

    #[test]
    fn test_no_alerts_without_chat_id() {
        let mut config = alerts_config();
        config.telegram_chat_id.clear();
        let alerts = evaluate_alerts(&make_snapshot(), &config);
        assert!(alerts.is_empty());
    }

    #[test]
    fn test_no_alerts_when_no_channel_configured() {
        // All three channels empty → evaluate_alerts must short-circuit.
        let mut config = alerts_config();
        config.telegram_bot_token.clear();
        config.telegram_chat_id.clear();
        config.ntfy_topic.clear();
        config.pushover_app_token.clear();
        config.pushover_user_key.clear();
        let alerts = evaluate_alerts(&make_snapshot(), &config);
        assert!(alerts.is_empty());
    }

    #[test]
    fn test_pushover_alone_enables_gate() {
        // Pushover is the only configured channel — alerts must still fire.
        // make_snapshot() has battery_temperature=35, batt_temp_max=45 → no
        // temp alert, so drive a SOC-high trigger instead.
        let mut snap = make_snapshot();
        snap.soc = 99;
        let mut config = alerts_config();
        config.telegram_bot_token.clear();
        config.telegram_chat_id.clear();
        config.ntfy_topic.clear();
        config.pushover_app_token = "app-token".to_string();
        config.pushover_user_key = "user-key".to_string();
        let alerts = evaluate_alerts(&snap, &config);
        assert!(
            alerts.contains(&AlertType::BatterySocHigh),
            "pushover-only config should still evaluate thresholds"
        );
    }

    #[test]
    fn test_ntfy_alone_enables_gate() {
        // ntfy is the only configured channel — alerts must still fire.
        let mut snap = make_snapshot();
        snap.soc = 99;
        let mut config = alerts_config();
        config.telegram_bot_token.clear();
        config.telegram_chat_id.clear();
        config.ntfy_topic = "hem-test".to_string();
        let alerts = evaluate_alerts(&snap, &config);
        assert!(alerts.contains(&AlertType::BatterySocHigh));
    }

    #[test]
    fn test_pushover_missing_user_key_blocks_gate() {
        // Only the app token is set (no user key) — not a valid Pushover
        // config, so the gate must short-circuit.
        let mut config = alerts_config();
        config.telegram_bot_token.clear();
        config.telegram_chat_id.clear();
        config.pushover_app_token = "app-token".to_string();
        // user_key stays empty
        let alerts = evaluate_alerts(&make_snapshot(), &config);
        assert!(alerts.is_empty());
    }

    #[test]
    fn test_battery_temp_high() {
        let snap = make_snapshot();
        let config = alerts_config();
        let alerts = evaluate_alerts(&snap, &config);
        assert!(
            !alerts.contains(&AlertType::BatteryTempHigh),
            "35°C should not trigger 45°C threshold"
        );
    }

    #[test]
    fn test_battery_temp_high_triggers() {
        let mut snap = make_snapshot();
        snap.battery_temperature = 50.0;
        let config = alerts_config();
        let alerts = evaluate_alerts(&snap, &config);
        assert!(alerts.contains(&AlertType::BatteryTempHigh));
    }

    #[test]
    fn test_battery_temp_low() {
        let mut snap = make_snapshot();
        snap.battery_temperature = 5.0;
        let mut config = alerts_config();
        config.batt_temp_min = 10.0;
        let alerts = evaluate_alerts(&snap, &config);
        assert!(alerts.contains(&AlertType::BatteryTempLow));
    }

    #[test]
    fn test_battery_temp_negative_low_threshold_triggers() {
        let mut snap = make_snapshot();
        snap.battery_temperature = -10.0;
        let mut config = alerts_config();
        config.batt_temp_min = -5.0;
        let alerts = evaluate_alerts(&snap, &config);
        assert!(alerts.contains(&AlertType::BatteryTempLow));
    }

    #[test]
    fn test_battery_temp_no_alert_when_ok() {
        let snap = make_snapshot();
        let mut config = alerts_config();
        config.batt_temp_min = 0.0;
        config.batt_temp_max = 0.0;
        let alerts = evaluate_alerts(&snap, &config);
        assert!(!alerts.contains(&AlertType::BatteryTempHigh));
        assert!(!alerts.contains(&AlertType::BatteryTempLow));
    }

    #[test]
    fn test_battery_temp_ignores_nan() {
        let mut snap = make_snapshot();
        snap.battery_temperature = f32::NAN;
        let alerts = evaluate_alerts(&snap, &alerts_config());
        assert!(!alerts.contains(&AlertType::BatteryTempHigh));
        assert!(!alerts.contains(&AlertType::BatteryTempLow));
    }

    #[test]
    fn test_inverter_temp_high_triggers() {
        let mut snap = make_snapshot();
        snap.inverter_temperature = 65.0;
        let alerts = evaluate_alerts(&snap, &alerts_config());
        assert!(alerts.contains(&AlertType::InverterTempHigh));
    }

    #[test]
    fn test_inverter_temp_low_triggers() {
        let mut snap = make_snapshot();
        snap.inverter_temperature = 5.0;
        let alerts = evaluate_alerts(&snap, &alerts_config());
        assert!(alerts.contains(&AlertType::InverterTempLow));
    }

    #[test]
    fn test_inverter_temp_negative_low_threshold_triggers() {
        let mut snap = make_snapshot();
        snap.inverter_temperature = -10.0;
        let mut config = alerts_config();
        config.inverter_temp_min = -5.0;
        let alerts = evaluate_alerts(&snap, &config);
        assert!(alerts.contains(&AlertType::InverterTempLow));
    }

    #[test]
    fn test_inverter_temp_no_alert_when_ok() {
        let snap = make_snapshot();
        let alerts = evaluate_alerts(&snap, &alerts_config());
        assert!(!alerts.contains(&AlertType::InverterTempHigh));
        assert!(!alerts.contains(&AlertType::InverterTempLow));
    }

    #[test]
    fn test_inverter_temp_ignores_nan() {
        let mut snap = make_snapshot();
        snap.inverter_temperature = f32::NAN;
        let alerts = evaluate_alerts(&snap, &alerts_config());
        assert!(!alerts.contains(&AlertType::InverterTempHigh));
        assert!(!alerts.contains(&AlertType::InverterTempLow));
    }

    #[test]
    fn test_inverter_temp_threshold_zero_disables() {
        let mut snap = make_snapshot();
        snap.inverter_temperature = 65.0;
        let mut config = alerts_config();
        config.inverter_temp_min = 0.0;
        config.inverter_temp_max = 0.0;
        let alerts = evaluate_alerts(&snap, &config);
        assert!(!alerts.contains(&AlertType::InverterTempHigh));
        assert!(!alerts.contains(&AlertType::InverterTempLow));
    }

    #[test]
    fn test_soc_low() {
        let mut snap = make_snapshot();
        snap.soc = 5;
        let config = alerts_config();
        let alerts = evaluate_alerts(&snap, &config);
        assert!(alerts.contains(&AlertType::BatterySocLow));
    }

    #[test]
    fn test_soc_high() {
        let mut snap = make_snapshot();
        snap.soc = 99;
        let config = alerts_config();
        let alerts = evaluate_alerts(&snap, &config);
        assert!(alerts.contains(&AlertType::BatterySocHigh));
    }

    #[test]
    fn test_grid_offline() {
        let mut snap = make_snapshot();
        snap.grid_loss = true;
        let mut config = alerts_config();
        config.grid_offline_enabled = true;
        let alerts = evaluate_alerts(&snap, &config);
        assert!(alerts.contains(&AlertType::GridOffline));
    }

    #[test]
    fn test_grid_offline_does_not_include_inverter_trip() {
        let mut snap = make_snapshot();
        snap.inverter_trip = true;
        let mut config = alerts_config();
        config.grid_offline_enabled = true;
        let alerts = evaluate_alerts(&snap, &config);
        assert!(!alerts.contains(&AlertType::GridOffline));
    }

    #[test]
    fn test_inverter_trip() {
        let mut snap = make_snapshot();
        snap.inverter_trip = true;
        let mut config = alerts_config();
        config.inverter_trip_enabled = true;
        let alerts = evaluate_alerts(&snap, &config);
        assert!(alerts.contains(&AlertType::InverterTrip));
    }

    #[test]
    fn test_inverter_trip_disabled() {
        let mut snap = make_snapshot();
        snap.inverter_trip = true;
        let alerts = evaluate_alerts(&snap, &alerts_config());
        assert!(!alerts.contains(&AlertType::InverterTrip));
    }

    #[test]
    fn test_grid_offline_when_grid_online_false() {
        let mut snap = make_snapshot();
        snap.grid_online = false;
        let mut config = alerts_config();
        config.grid_offline_enabled = true;
        let alerts = evaluate_alerts(&snap, &config);
        assert!(alerts.contains(&AlertType::GridOffline));
    }

    #[test]
    fn test_battery_over_temp() {
        let mut snap = make_snapshot();
        snap.battery_over_temp = true;
        let mut config = alerts_config();
        config.battery_over_temp_enabled = true;
        let alerts = evaluate_alerts(&snap, &config);
        assert!(alerts.contains(&AlertType::BatteryOverTemp));
    }

    // ================================================================
    // Debounce
    // ================================================================

    #[test]
    fn test_debounce_len() {
        let d = AlertDebounce::new();
        assert_eq!(d.len(), 0);
    }

    #[test]
    fn test_debounce_allows_first_fire() {
        let mut d = AlertDebounce::new();
        assert!(d.should_fire(AlertType::GridOffline, 30));
    }

    #[test]
    fn test_debounce_blocks_second_fire() {
        let mut d = AlertDebounce::new();
        d.should_fire(AlertType::GridOffline, 30); // first
        assert!(!d.should_fire(AlertType::GridOffline, 30)); // blocked
    }

    #[test]
    fn test_debounce_allows_different_types() {
        let mut d = AlertDebounce::new();
        d.should_fire(AlertType::GridOffline, 30);
        assert!(d.should_fire(AlertType::BatterySocLow, 30)); // different type allowed
    }

    #[test]
    fn test_debounce_only_starts_cooldown_after_successful_delivery() {
        let mut d = AlertDebounce::new();
        assert!(d.should_fire(AlertType::GridOffline, 30));
        d.record_delivery(&[AlertType::GridOffline], false);
        assert!(d.should_fire(AlertType::GridOffline, 30));

        d.record_delivery(&[AlertType::GridOffline], true);
        assert!(!d.should_fire(AlertType::GridOffline, 30));
    }

    // ================================================================
    // Hardware battery warning confirmation (IR 57 transient-read defence)
    // ================================================================

    #[test]
    fn test_battery_warning_not_confirmed_on_single_read() {
        // A single transient `true` on IR(57) must NOT fire — this is the
        // exact regression for the reported 21.5°C over-temp false positive.
        let mut d = AlertDebounce::new();
        assert!(!d.confirm_battery_warning(true));
    }

    #[test]
    fn test_battery_warning_confirmed_after_threshold_cycles() {
        let mut d = AlertDebounce::new();
        // Below threshold: never confirmed.
        for _ in 0..(BATTERY_WARNING_CONFIRM_CYCLES - 1) {
            assert!(!d.confirm_battery_warning(true));
        }
        // On the Nth consecutive true, it confirms.
        assert!(d.confirm_battery_warning(true));
        // And stays confirmed while the flag remains set.
        assert!(d.confirm_battery_warning(true));
    }

    #[test]
    fn test_battery_warning_streak_resets_on_false() {
        let mut d = AlertDebounce::new();
        // Build up almost to the threshold.
        for _ in 0..(BATTERY_WARNING_CONFIRM_CYCLES - 1) {
            d.confirm_battery_warning(true);
        }
        // A single `false` resets the streak — a genuine warning that blinks
        // off for one cycle has to rebuild.
        assert!(!d.confirm_battery_warning(false));
        // One true is not enough again.
        assert!(!d.confirm_battery_warning(true));
    }

    #[test]
    fn test_battery_warning_clears_streak_independently_of_debounce_clear() {
        // clear() (called when saving settings) must also wipe the streak so
        // a stale confirmed flag doesn't leak across a config change.
        let mut d = AlertDebounce::new();
        for _ in 0..BATTERY_WARNING_CONFIRM_CYCLES {
            d.confirm_battery_warning(true);
        }
        d.clear();
        assert!(!d.confirm_battery_warning(true));
    }

    // ================================================================
    // Battery connection loss confirmation (issue #272)
    // ================================================================

    #[test]
    fn test_battery_conn_not_confirmed_below_threshold() {
        // A blip of 1-2 failed reads must NOT confirm — dongle transients
        // are common and the sanitizer carries module data forward, so
        // only a sustained failure means the battery is really gone.
        let mut d = AlertDebounce::new();
        for _ in 0..(BATTERY_CONNECTION_LOST_CONFIRM_CYCLES - 1) {
            assert!(!d.confirm_battery_connection_lost(0x32, false));
        }
        // Still not confirmed; the streak has not reached the threshold.
        assert!(!d.battery_connection_lost_confirmed(0x32));
    }

    #[test]
    fn test_battery_conn_confirmed_after_threshold_cycles() {
        let mut d = AlertDebounce::new();
        // Feed failures up to (but not including) the threshold.
        for _ in 0..(BATTERY_CONNECTION_LOST_CONFIRM_CYCLES - 1) {
            d.confirm_battery_connection_lost(0x32, false);
        }
        // The Nth consecutive failure confirms.
        assert!(d.confirm_battery_connection_lost(0x32, false));
        // And stays confirmed while failures continue.
        assert!(d.confirm_battery_connection_lost(0x32, false));
    }

    #[test]
    fn test_battery_conn_streak_resets_on_successful_read() {
        let mut d = AlertDebounce::new();
        for _ in 0..(BATTERY_CONNECTION_LOST_CONFIRM_CYCLES - 1) {
            d.confirm_battery_connection_lost(0x32, false);
        }
        // A single successful read resets the streak — a battery that
        // answers intermittently must not accumulate to a false positive.
        assert!(!d.confirm_battery_connection_lost(0x32, true));
        assert!(!d.battery_connection_lost_confirmed(0x32));
        // One more failure is not enough to re-confirm.
        assert!(!d.confirm_battery_connection_lost(0x32, false));
    }

    #[test]
    fn test_battery_conn_recovery_after_confirmed() {
        // Once confirmed, a successful read must clear the confirmed state
        // so the cleared-notification fires exactly once and a subsequent
        // failure sequence can re-alert.
        let mut d = AlertDebounce::new();
        while !d.confirm_battery_connection_lost(0x32, false) {}
        assert!(d.battery_connection_lost_confirmed(0x32));
        // Successful read — no longer confirmed.
        assert!(!d.confirm_battery_connection_lost(0x32, true));
        assert!(!d.battery_connection_lost_confirmed(0x32));
        // A fresh failure streak re-confirms (breaker tripped again).
        while !d.confirm_battery_connection_lost(0x32, false) {}
        assert!(d.battery_connection_lost_confirmed(0x32));
    }

    #[test]
    fn test_battery_conn_tracks_addresses_independently() {
        // Two batteries: #1 at 0x32 keeps answering, #2 at 0x33 fails.
        // The failure of one must not affect the other's state.
        let mut d = AlertDebounce::new();
        for _ in 0..(BATTERY_CONNECTION_LOST_CONFIRM_CYCLES - 1) {
            d.confirm_battery_connection_lost(0x32, true);
            d.confirm_battery_connection_lost(0x33, false);
        }
        assert!(!d.battery_connection_lost_confirmed(0x32));
        assert!(!d.battery_connection_lost_confirmed(0x33));
        // Nth failure for 0x33 only.
        assert!(d.confirm_battery_connection_lost(0x33, false));
        assert!(d.battery_connection_lost_confirmed(0x33));
        assert!(!d.battery_connection_lost_confirmed(0x32));
    }

    #[test]
    fn test_battery_conn_clear_wipes_all_addresses() {
        // clear() (settings save) must forget every address's streak and
        // confirmed state, not just a single one.
        let mut d = AlertDebounce::new();
        while !d.confirm_battery_connection_lost(0x32, false) {}
        d.confirm_battery_connection_lost(0x33, false);
        d.clear();
        assert!(!d.battery_connection_lost_confirmed(0x32));
        assert!(!d.battery_connection_lost_confirmed(0x33));
        // Post-clear, a single failure does not confirm.
        assert!(!d.confirm_battery_connection_lost(0x32, false));
    }

    // ================================================================
    // battery_voltage_mismatch (issue #272, breaker-trip detection)
    // ================================================================

    #[test]
    fn test_voltage_mismatch_normal_readings() {
        // Reporter's "normal" field evidence: inverter-side 53.4 V vs
        // module voltages 53.3 / 53.0 V — same pack seen from both ends.
        assert!(!battery_voltage_mismatch(53.4, &[53.3, 53.0]));
    }

    #[test]
    fn test_voltage_mismatch_debounce_requires_three_cycles() {
        let mut d = AlertDebounce::new();
        // Cycle 1 and 2: not confirmed, no transition.
        assert!(!d.confirm_battery_voltage_mismatch(true).lost);
        assert!(!d.confirm_battery_voltage_mismatch(true).lost);
        // Cycle 3: newly confirmed — exactly one lost transition.
        assert!(d.confirm_battery_voltage_mismatch(true).lost);
        // Cycle 4+: still mismatching, but no repeat notification.
        assert!(!d.confirm_battery_voltage_mismatch(true).lost);
        assert!(!d.confirm_battery_voltage_mismatch(true).lost);
    }

    #[test]
    fn test_voltage_mismatch_debounce_restored_exactly_once() {
        let mut d = AlertDebounce::new();
        for _ in 0..BATTERY_CONNECTION_LOST_CONFIRM_CYCLES {
            d.confirm_battery_voltage_mismatch(true);
        }
        assert!(d.battery_voltage_mismatch_confirmed());
        // First healthy cycle after confirmation: restored fires exactly once.
        let t = d.confirm_battery_voltage_mismatch(false);
        assert!(t.restored);
        assert!(!t.lost);
        assert!(!d.battery_voltage_mismatch_confirmed());
        // Subsequent healthy cycles: nothing.
        let t = d.confirm_battery_voltage_mismatch(false);
        assert!(!t.restored && !t.lost);
    }

    #[test]
    fn test_voltage_mismatch_debounce_false_resets_streak() {
        let mut d = AlertDebounce::new();
        // Build up almost to the threshold, then a healthy cycle resets.
        for _ in 0..(BATTERY_CONNECTION_LOST_CONFIRM_CYCLES - 1) {
            assert!(!d.confirm_battery_voltage_mismatch(true).lost);
        }
        assert!(!d.confirm_battery_voltage_mismatch(false).lost);
        // One mismatch afterwards is not enough again.
        assert!(!d.confirm_battery_voltage_mismatch(true).lost);
        assert!(!d.battery_voltage_mismatch_confirmed());
    }

    // ================================================================
    // System-level mismatch notifications (issue #272, Task 3)
    // ================================================================

    #[test]
    fn test_voltage_mismatch_message_contains_evidence_and_advice() {
        // Reporter's field evidence: inverter collapsed to 7.0 V while the
        // BMS still reported 53.2 V (breaker tripped, battery healthy).
        let msg = build_battery_voltage_mismatch_message(7.0, 53.2);
        assert!(msg.contains("HEM Battery Connection Lost"));
        assert!(msg.contains("7.0 V"));
        assert!(msg.contains("53.2 V"));
        assert!(msg.contains("breaker"));
    }

    #[test]
    fn test_voltage_mismatch_restored_message_contains_voltage() {
        let msg = build_battery_voltage_mismatch_restored_message(53.1);
        assert!(msg.contains("HEM Battery Connection Restored"));
        assert!(msg.contains("53.1 V"));
    }

    #[test]
    fn test_any_battery_connection_lost() {
        let mut d = AlertDebounce::new();
        // No per-battery state at all → false.
        assert!(!d.any_battery_connection_lost());
        // Battery #1 (0x32) confirmed lost → true.
        for _ in 0..BATTERY_CONNECTION_LOST_CONFIRM_CYCLES {
            d.confirm_battery_connection_lost(0x32, false);
        }
        assert!(d.any_battery_connection_lost());
    }

    #[test]
    fn test_mismatch_notification_suppressed_when_battery_conn_lost() {
        // The whole-stack dropout case: the per-battery detector already
        // fired, so the system-level mismatch notification must not send.
        let transition = BatteryConnTransition {
            lost: true,
            restored: false,
        };
        assert!(!mismatch_notification_due(transition, true));
        // Breaker-trip case: no per-battery loss confirmed → sends.
        assert!(mismatch_notification_due(transition, false));
        // No transition at all → never sends.
        assert!(!mismatch_notification_due(
            BatteryConnTransition::default(),
            false
        ));
    }

    #[test]
    fn test_healthiest_module_voltage_filters_garbage() {
        // NaN and 0.0 readings are discarded; the max valid wins.
        assert_eq!(
            healthiest_module_voltage(&[f32::NAN, 0.0, 53.2, 52.9]),
            Some(53.2)
        );
        assert_eq!(healthiest_module_voltage(&[]), None);
        assert_eq!(healthiest_module_voltage(&[0.0, f32::NAN]), None);
    }

    #[test]
    fn test_voltage_mismatch_debounce_clear_resets() {
        let mut d = AlertDebounce::new();
        for _ in 0..BATTERY_CONNECTION_LOST_CONFIRM_CYCLES {
            d.confirm_battery_voltage_mismatch(true);
        }
        assert!(d.battery_voltage_mismatch_confirmed());
        d.clear();
        assert!(!d.battery_voltage_mismatch_confirmed());
        // Streak was reset too: two mismatches after clear are not enough.
        assert!(!d.confirm_battery_voltage_mismatch(true).lost);
        assert!(!d.confirm_battery_voltage_mismatch(true).lost);
    }

    #[test]
    fn test_voltage_mismatch_reporter_tripped_case() {
        // Reporter's "breaker tripped" evidence: inverter-side collapsed to
        // ~7.0 V while both modules still read healthy (53.2 / 52.9 V).
        assert!(battery_voltage_mismatch(7.0, &[53.2, 52.9]));
    }

    #[test]
    fn test_voltage_mismatch_small_difference() {
        // A few volts of sag/cable drop is normal under load — must not fire.
        assert!(!battery_voltage_mismatch(51.0, &[53.0]));
    }

    #[test]
    fn test_voltage_mismatch_empty_module_list() {
        // No module readings → cannot judge → no alert.
        assert!(!battery_voltage_mismatch(53.4, &[]));
    }

    #[test]
    fn test_voltage_mismatch_non_finite_inverter_voltage() {
        // NaN/inf inverter reading is garbage, not evidence of a breaker.
        assert!(!battery_voltage_mismatch(f32::NAN, &[53.0, 52.9]));
        assert!(!battery_voltage_mismatch(f32::INFINITY, &[53.0, 52.9]));
    }

    #[test]
    fn test_voltage_mismatch_non_positive_inverter_voltage() {
        // The helper only refuses to judge *garbage* readings; a hard 0.0 V
        // is a valid reading. Zero with healthy modules is a complete
        // disconnect and counts as a mismatch. (Stale module data carried
        // forward by the sanitizer is gated by the poll loop, not here.)
        assert!(!battery_voltage_mismatch(-1.0, &[53.0]));
        assert!(battery_voltage_mismatch(0.0, &[53.0, 52.9]));
    }

    #[test]
    fn test_voltage_mismatch_signed_zero_is_garbage_not_disconnect() {
        // IEEE 754: `-0.0 < 0.0` is false, so a bare `< 0.0` guard lets a
        // sign-bit-zero register through as if it were a genuine 0.0 V
        // complete-disconnect reading — a false breaker-trip alert. Signed
        // zero is corrupt register data and must be refused.
        assert!(!battery_voltage_mismatch(-0.0, &[53.0, 52.9]));
        assert!(!battery_voltage_mismatch(
            f32::from_bits(0x8000_0000),
            &[53.0]
        ));
        // Plain zero keeps its "valid complete disconnect" meaning.
        assert!(battery_voltage_mismatch(0.0, &[53.0, 52.9]));
    }

    #[test]
    fn test_voltage_mismatch_ignores_invalid_module_readings() {
        // One corrupted module reading (0.0 / NaN) must not poison the
        // reference — judgement is on the valid reading(s) only.
        assert!(battery_voltage_mismatch(7.0, &[0.0, 53.2]));
        assert!(!battery_voltage_mismatch(7.0, &[f32::NAN]));
        // All-invalid module list → no valid reference → cannot judge.
        assert!(!battery_voltage_mismatch(7.0, &[0.0, f32::NAN, -5.0]));
    }

    #[test]
    fn test_voltage_mismatch_uses_healthiest_module_as_reference() {
        // Mixed stack (e.g. one module reporting sag): the healthiest pack
        // is the reference, so a healthy module alongside a sagging one
        // still flags the inverter-side collapse.
        assert!(battery_voltage_mismatch(20.0, &[53.0, 45.0]));
        // 30.0 V is above 50% of the healthiest module (26.5) — conservative
        // threshold says NOT a mismatch even though it's below the sagging
        // module's own 50% point. The rule fires only on drastic collapse.
        assert!(!battery_voltage_mismatch(30.0, &[53.0, 45.0]));
    }

    #[test]
    fn test_voltage_mismatch_boundary_exactly_half_is_not_mismatch() {
        // The comparison is strictly `<`: inverter-side exactly at 50% of the
        // healthiest module (26.5 V for a 53.0 V stack) must NOT fire.
        assert!(!battery_voltage_mismatch(26.5, &[53.0, 52.9]));
        // One float step below the boundary fires.
        assert!(battery_voltage_mismatch(26.499, &[53.0, 52.9]));
        // Just above the boundary is comfortably healthy.
        assert!(!battery_voltage_mismatch(26.6, &[53.0, 52.9]));
    }

    #[test]
    fn test_voltage_mismatch_slow_decline_never_fires() {
        // A gradual decline of BOTH ends of the DC path (e.g. discharging
        // pack drifting down together) is normal: the relative comparison
        // never crosses the 50% threshold at any point.
        let mut module = 53.0_f32;
        let mut inverter = 52.9_f32;
        for _ in 0..20 {
            module -= 0.2;
            inverter -= 0.2;
            assert!(!battery_voltage_mismatch(inverter, &[module]));
        }
        // The whole journey stayed proportionate.
        assert!((inverter / module - 1.0).abs() < 0.01);
    }

    #[test]
    fn test_voltage_mismatch_pipeline_fires_once_and_recovers() {
        // End-to-end pure pipeline: helper → debounce → notification gate,
        // mirroring the poll loop's wiring (issue #272 breaker-trip case).
        // Reporter's field evidence: collapse to 7.0 V, modules healthy.
        let modules = [53.2_f32, 52.9_f32];
        let mut d = AlertDebounce::new();
        let mut notifications = 0;

        // 5 poll cycles with the breaker tripped.
        for cycle in 0..5 {
            let mismatch = battery_voltage_mismatch(7.0, &modules);
            let t = d.confirm_battery_voltage_mismatch(mismatch);
            if mismatch_notification_due(t, d.any_battery_connection_lost()) {
                notifications += 1;
            }
            // Confirmed from cycle 3 (BATTERY_CONNECTION_LOST_CONFIRM_CYCLES).
            assert_eq!(d.battery_voltage_mismatch_confirmed(), cycle >= 2);
        }
        // Exactly one lost notification for the whole episode.
        assert_eq!(notifications, 1);

        // Breaker reset: inverter-side back at the pack voltage. Exactly one
        // restored notification on the first healthy cycle.
        for _cycle in 0..3 {
            let mismatch = battery_voltage_mismatch(53.1, &modules);
            let t = d.confirm_battery_voltage_mismatch(mismatch);
            if mismatch_notification_due(t, d.any_battery_connection_lost()) {
                notifications += 1;
            }
            assert!(!d.battery_voltage_mismatch_confirmed());
        }
        assert_eq!(notifications, 2);

        // A second collapse episode re-fires after rebuilding the streak.
        for cycle in 0..3 {
            let t = d.confirm_battery_voltage_mismatch(battery_voltage_mismatch(0.0, &modules));
            if mismatch_notification_due(t, d.any_battery_connection_lost()) {
                notifications += 1;
            }
            assert_eq!(d.battery_voltage_mismatch_confirmed(), cycle >= 2);
        }
        assert_eq!(notifications, 3);
    }

    #[test]
    fn test_voltage_mismatch_pipeline_transient_sag_does_not_notify() {
        // One or two cycles of transient collapse (e.g. register glitch)
        // never reach the confirm threshold, so nothing notifies.
        let modules = [53.0_f32];
        let mut d = AlertDebounce::new();
        let mut notifications = 0;
        for v in [53.0, 7.0, 53.0, 7.0, 53.0] {
            let t = d.confirm_battery_voltage_mismatch(battery_voltage_mismatch(v, &modules));
            if mismatch_notification_due(t, d.any_battery_connection_lost()) {
                notifications += 1;
            }
        }
        assert_eq!(notifications, 0);
        assert!(!d.battery_voltage_mismatch_confirmed());
    }

    // ================================================================
    // Solar clipping
    // ================================================================

    #[test]
    fn test_solar_clipping_fires_when_over_ceiling_and_enabled() {
        // make_snapshot() has solar_power = 5200.
        let mut config = alerts_config();
        config.solar_clipping_enabled = true;
        config.solar_clipping_ceiling_w = 5000;
        let alerts = evaluate_alerts(&make_snapshot(), &config);
        assert!(alerts.contains(&AlertType::SolarClipping));
    }

    #[test]
    fn test_solar_clipping_no_alert_when_disabled() {
        let mut config = alerts_config();
        config.solar_clipping_enabled = false;
        config.solar_clipping_ceiling_w = 5000; // ceiling set but toggle off
        let alerts = evaluate_alerts(&make_snapshot(), &config);
        assert!(!alerts.contains(&AlertType::SolarClipping));
    }

    #[test]
    fn test_solar_clipping_no_alert_when_ceiling_zero() {
        // ceiling_w == 0 means disabled even if the toggle is on.
        let mut config = alerts_config();
        config.solar_clipping_enabled = true;
        config.solar_clipping_ceiling_w = 0;
        let alerts = evaluate_alerts(&make_snapshot(), &config);
        assert!(!alerts.contains(&AlertType::SolarClipping));
    }

    #[test]
    fn test_solar_clipping_no_alert_when_under_ceiling() {
        let mut config = alerts_config();
        config.solar_clipping_enabled = true;
        config.solar_clipping_ceiling_w = 6000; // above solar_power (5200)
        let alerts = evaluate_alerts(&make_snapshot(), &config);
        assert!(!alerts.contains(&AlertType::SolarClipping));
    }

    #[test]
    fn test_solar_clipping_not_confirmed_on_single_read() {
        // A single cycle over the ceiling must NOT fire — precision defence
        // against a momentary cloud-edge spike.
        let mut d = AlertDebounce::new();
        assert!(!d.confirm_solar_clipping(true));
    }

    #[test]
    fn test_solar_clipping_confirmed_after_threshold_cycles() {
        let mut d = AlertDebounce::new();
        for _ in 0..(SOLAR_CLIPPING_CONFIRM_CYCLES - 1) {
            assert!(!d.confirm_solar_clipping(true));
        }
        assert!(d.confirm_solar_clipping(true)); // Nth consecutive cycle
        assert!(d.confirm_solar_clipping(true)); // stays confirmed while over
    }

    #[test]
    fn test_solar_clipping_streak_resets_on_drop_below_ceiling() {
        let mut d = AlertDebounce::new();
        for _ in 0..(SOLAR_CLIPPING_CONFIRM_CYCLES - 1) {
            d.confirm_solar_clipping(true);
        }
        // Solar drops back below the ceiling for one cycle — streak resets.
        assert!(!d.confirm_solar_clipping(false));
        assert!(!d.confirm_solar_clipping(true)); // not enough again
    }

    // ================================================================
    // Build message
    // ================================================================

    #[test]
    fn test_build_alert_message_includes_alerts() {
        let snap = make_snapshot();
        let alerts = vec![AlertType::GridOffline];
        let msg = build_alert_message(&snap, &alerts);
        assert!(msg.contains("Grid Offline"));
        assert!(msg.contains("Battery temp:"));
        assert!(msg.contains("System Status:"));
    }

    #[test]
    fn test_parse_command_strips_suffix_and_case() {
        assert_eq!(parse_command("/status"), "status");
        assert_eq!(parse_command("  /STATUS  "), "status");
        assert_eq!(parse_command("/status@hem_bot"), "status");
        assert_eq!(parse_command("/Help@MyBot extra args"), "help");
        assert_eq!(parse_command("/today"), "today");
        assert_eq!(parse_command("hello"), "hello");
        assert_eq!(parse_command(""), "");
        assert_eq!(parse_command("   "), "");
    }

    #[test]
    fn test_build_help_lists_all_commands() {
        let msg = build_help_message();
        for cmd in [
            "/status", "/today", "/battery", "/mode", "/version", "/help",
        ] {
            assert!(msg.contains(cmd), "help missing {cmd}");
        }
    }

    // ================================================================
    // PollBackoff — exponential backoff for repeated Telegram poll failures
    // ================================================================

    #[test]
    fn test_backoff_starts_at_base() {
        // With no failures recorded the poller sleeps the healthy base cadence.
        let b = PollBackoff::new_for_telegram();
        assert_eq!(b.current_delay(), Duration::from_secs(3));
        assert_eq!(b.consecutive_failures(), 0);
    }

    #[test]
    fn test_backoff_sequence_after_consecutive_failures() {
        // Telegram defaults: base=3s, factor=2, cap=60s.
        // Expected next-delays: 3, 6, 12, 24, 48, 60, 60, 60, …
        let mut b = PollBackoff::new_for_telegram();
        assert_eq!(b.current_delay(), Duration::from_secs(3)); // 0 failures
        let expected = [
            (1u32, Duration::from_secs(6)),
            (2, Duration::from_secs(12)),
            (3, Duration::from_secs(24)),
            (4, Duration::from_secs(48)),
            (5, Duration::from_secs(60)),
            (6, Duration::from_secs(60)),
            (7, Duration::from_secs(60)),
        ];
        for (failures, want) in expected {
            let got = b.record_failure();
            assert_eq!(
                got, want,
                "delay after {failures} consecutive failures should be {want:?}, got {got:?}"
            );
            assert_eq!(b.consecutive_failures(), failures);
            assert_eq!(
                b.current_delay(),
                want,
                "current_delay must match record_failure"
            );
        }
    }

    #[test]
    fn test_backoff_current_delay_is_pure() {
        // current_delay() must not mutate state — repeated calls are identical.
        let mut b = PollBackoff::new_for_telegram();
        b.record_failure();
        b.record_failure();
        let first = b.current_delay();
        let second = b.current_delay();
        let third = b.current_delay();
        assert_eq!(first, Duration::from_secs(12));
        assert_eq!(first, second);
        assert_eq!(second, third);
        assert_eq!(
            b.consecutive_failures(),
            2,
            "current_delay must not bump the counter"
        );
    }

    #[test]
    fn test_backoff_caps_and_holds() {
        // Far past the cap the delay stays pinned at the cap, never above.
        let mut b = PollBackoff::new_for_telegram();
        for _ in 0..50 {
            let d = b.record_failure();
            assert!(
                d <= Duration::from_secs(60),
                "delay {d:?} exceeded the 60s cap"
            );
        }
        assert_eq!(b.current_delay(), Duration::from_secs(60));
    }

    #[test]
    fn test_backoff_success_resets_to_base() {
        let mut b = PollBackoff::new_for_telegram();
        for _ in 0..5 {
            b.record_failure();
        }
        assert!(b.current_delay() > Duration::from_secs(3));
        b.record_success();
        assert_eq!(b.consecutive_failures(), 0);
        assert_eq!(b.current_delay(), Duration::from_secs(3));
    }

    #[test]
    fn test_backoff_success_resets_not_decrements() {
        // A single success fully resets the sequence — it does not decrement.
        let mut b = PollBackoff::new_for_telegram();
        b.record_failure(); // -> 6s
        b.record_failure(); // -> 12s
        assert_eq!(b.current_delay(), Duration::from_secs(12));
        b.record_success();
        // The next failure starts over from base × factor.
        assert_eq!(b.record_failure(), Duration::from_secs(6));
    }

    #[test]
    fn test_backoff_custom_params() {
        // base=1s, factor=3, cap=10s → 1, 3, 9, 10(capped), 10, …
        let mut b = PollBackoff::new(Duration::from_secs(1), 3, Duration::from_secs(10));
        assert_eq!(b.current_delay(), Duration::from_secs(1));
        assert_eq!(b.record_failure(), Duration::from_secs(3));
        assert_eq!(b.record_failure(), Duration::from_secs(9));
        assert_eq!(b.record_failure(), Duration::from_secs(10)); // 9×3=27 > cap
        assert_eq!(b.record_failure(), Duration::from_secs(10));
    }

    #[test]
    fn test_backoff_exact_cap_value_is_kept() {
        // base=2s, factor=2, cap=8s → 2, 4, 8, 8. A delay landing exactly on
        // the cap must be kept as-is, not prematurely clamped from below.
        let mut b = PollBackoff::new(Duration::from_secs(2), 2, Duration::from_secs(8));
        assert_eq!(b.current_delay(), Duration::from_secs(2));
        assert_eq!(b.record_failure(), Duration::from_secs(4));
        assert_eq!(b.record_failure(), Duration::from_secs(8));
        assert_eq!(b.record_failure(), Duration::from_secs(8));
    }

    #[test]
    fn test_backoff_large_factor_does_not_panic() {
        // A factor that would overflow Duration via naive multiplication must
        // be caught (checked_mul) and saturate to the cap with no panic.
        let mut b = PollBackoff::new(Duration::from_secs(1), u32::MAX, Duration::from_secs(5));
        assert_eq!(b.record_failure(), Duration::from_secs(5));
        assert_eq!(b.record_failure(), Duration::from_secs(5));
        assert_eq!(b.current_delay(), Duration::from_secs(5));
    }

    #[test]
    fn test_backoff_failure_counter_never_overflows() {
        // saturating_add guards the counter; a long outage can't overflow it.
        let mut b = PollBackoff::new_for_telegram();
        for _ in 0..1000 {
            b.record_failure();
        }
        assert!(b.consecutive_failures() >= 1000);
        assert_eq!(b.current_delay(), Duration::from_secs(60));
    }

    // ================================================================
    // poll_error_severity — benign timeout vs. genuine failure
    // ================================================================

    #[test]
    fn test_poll_error_severity_all_timeouts_are_benign() {
        // Every Timeout variant is a benign "the call didn't complete in time",
        // expected for the getUpdates long-poll. The production matcher uses a
        // wildcard (`matches!(err, ureq::Error::Timeout(_))`), so any future
        // variant is handled correctly too; this loop just pins the current
        // enum's intent.
        for timeout in [
            ureq::Timeout::Global,
            ureq::Timeout::PerCall,
            ureq::Timeout::Resolve,
            ureq::Timeout::Connect,
            ureq::Timeout::SendRequest,
            ureq::Timeout::SendBody,
            ureq::Timeout::Await100,
            ureq::Timeout::RecvResponse,
            ureq::Timeout::RecvBody,
        ] {
            assert_eq!(
                poll_error_severity(&ureq::Error::Timeout(timeout)),
                PollErrorSeverity::Info,
                "Timeout variant {:?} should be benign (Info)",
                timeout
            );
        }
    }

    #[test]
    fn test_poll_error_severity_global_timeout_is_info() {
        // The specific case from the bug report: `timeout: global`.
        assert_eq!(
            poll_error_severity(&ureq::Error::Timeout(ureq::Timeout::Global)),
            PollErrorSeverity::Info
        );
    }

    #[test]
    fn test_poll_error_severity_genuine_errors_warn() {
        // Non-timeout failures may indicate misconfiguration or a broken path.
        assert_eq!(
            poll_error_severity(&ureq::Error::HostNotFound),
            PollErrorSeverity::Warn
        );
        assert_eq!(
            poll_error_severity(&ureq::Error::ConnectionFailed),
            PollErrorSeverity::Warn
        );
        // HTTP 401 = bad/expired bot token — definitely not benign.
        assert_eq!(
            poll_error_severity(&ureq::Error::StatusCode(401)),
            PollErrorSeverity::Warn
        );
        assert_eq!(
            poll_error_severity(&ureq::Error::StatusCode(500)),
            PollErrorSeverity::Warn
        );
    }

    #[test]
    fn test_poll_error_severity_io_error_warns() {
        // A raw transport I/O error (connection reset, broken pipe, …) is a
        // genuine failure, not a long-poll timeout.
        let io_err = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset by peer");
        assert_eq!(
            poll_error_severity(&ureq::Error::Io(io_err)),
            PollErrorSeverity::Warn
        );
    }

    #[test]
    fn telegram_offset_ignores_updates_without_an_id() {
        let payload = serde_json::json!({
            "result": [{
                "message": {"chat": {"id": 123}, "text": "/status"}
            }]
        });
        let updates = parse_telegram_updates(&payload);

        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].0, None);
        assert_eq!(advance_telegram_offset(0, updates[0].0), 0);
        assert_eq!(advance_telegram_offset(42, Some(42)), 43);
        assert_eq!(advance_telegram_offset(42, Some(41)), 42);
    }

    // ================================================================
    // telegram_agent — no-pooling + global timeout config
    // ================================================================

    #[test]
    fn test_telegram_agent_disables_connection_pooling() {
        // Root-cause fix for `timeout: global`: pooled (possibly reaped)
        // sockets must never be reused, so both pool limits are pinned to 0.
        let cfg = telegram_agent().config();
        assert_eq!(
            cfg.max_idle_connections(),
            0,
            "global pool must be disabled"
        );
        assert_eq!(
            cfg.max_idle_connections_per_host(),
            0,
            "per-host pool must be disabled"
        );
    }

    #[test]
    fn test_telegram_agent_disables_http_status_as_error() {
        // Without `http_status_as_error(false)`, ureq 3 translates 4xx/5xx
        // to `Err(ureq::Error::StatusCode(u16))` and **discards the response
        // body** — so Telegram errors like "Bad Request: chat not found"
        // or "Bad Request: can't parse entities" never reach our error
        // string, and every failure shows up in the log as a bare
        // "Telegram API 400" with no clue why. Pin the config to false so
        // `send` returns `Ok(response)` for any status and callers can read
        // the descriptive body.
        let cfg = telegram_agent().config();
        assert!(
            !cfg.http_status_as_error(),
            "http_status_as_error must be disabled so non-2xx response bodies are readable"
        );
    }

    #[test]
    fn test_telegram_agent_global_timeout_is_set() {
        let cfg = telegram_agent().config();
        assert_eq!(
            cfg.timeouts().global,
            Some(Duration::from_secs(TELEGRAM_HTTP_TIMEOUT))
        );
    }

    #[test]
    fn test_telegram_agent_is_shared_singleton() {
        // OnceLock: every caller gets the same agent (one config, one pool).
        let a = telegram_agent();
        let b = telegram_agent();
        assert!(std::ptr::eq(a, b));
    }

    // ================================================================
    // AlertType::human_name — display labels
    // ================================================================

    #[test]
    fn test_human_name_returns_distinct_label_for_each_variant() {
        let variants = [
            AlertType::BatteryTempHigh,
            AlertType::BatteryTempLow,
            AlertType::InverterTempHigh,
            AlertType::InverterTempLow,
            AlertType::BatterySocHigh,
            AlertType::BatterySocLow,
            AlertType::InverterTrip,
            AlertType::GridOffline,
            AlertType::BatteryOverTemp,
            AlertType::SolarClipping,
            AlertType::ConnectionLost,
        ];
        let names: Vec<&str> = variants.iter().map(|a| a.human_name()).collect();
        // Every variant has a non-empty, human-readable label.
        assert!(names.iter().all(|n| !n.is_empty()));
        // No two alert types may share a display name (ambiguous UI).
        let unique: std::collections::HashSet<_> = names.iter().collect();
        assert_eq!(
            unique.len(),
            names.len(),
            "alert display names must be unique"
        );
        // Spot-check the deliberately-distinct labels.
        assert_eq!(
            AlertType::BatteryOverTemp.human_name(),
            "Inverter Battery Warning"
        );
        assert_eq!(
            AlertType::ConnectionLost.human_name(),
            "Inverter Connection Lost"
        );
        // The over-temp hardware warning must not collide with the threshold alert.
        assert_ne!(
            AlertType::BatteryOverTemp.human_name(),
            AlertType::BatteryTempHigh.human_name()
        );
    }

    // ================================================================
    // AlertDebounce — extract_cleared / reset_for_type / clear / is_empty
    // ================================================================

    #[test]
    fn test_extract_cleared_reports_resolved_and_drops_from_active() {
        let mut d = AlertDebounce::new();
        assert!(d.should_fire(AlertType::BatteryTempHigh, 30));
        d.record_delivery(&[AlertType::BatteryTempHigh], true);
        // No longer triggered this cycle → reported as cleared and removed.
        assert_eq!(d.extract_cleared(&[]), vec![AlertType::BatteryTempHigh]);
        // A second pass must not re-report it (it's gone from the active set).
        assert!(d.extract_cleared(&[]).is_empty());
    }

    #[test]
    fn test_extract_cleared_keeps_alerts_still_triggered() {
        let mut d = AlertDebounce::new();
        d.should_fire(AlertType::BatteryTempHigh, 30);
        d.should_fire(AlertType::BatterySocLow, 30);
        d.record_delivery(
            &[AlertType::BatteryTempHigh, AlertType::BatterySocLow],
            true,
        );
        // BatteryTempHigh is still triggered → only BatterySocLow clears.
        assert_eq!(
            d.extract_cleared(&[AlertType::BatteryTempHigh]),
            vec![AlertType::BatterySocLow]
        );
        // BatteryTempHigh survives a cycle where it stays triggered ...
        assert!(d.extract_cleared(&[AlertType::BatteryTempHigh]).is_empty());
        // ... and only clears once it stops being triggered.
        assert_eq!(d.extract_cleared(&[]), vec![AlertType::BatteryTempHigh]);
    }

    #[test]
    fn test_reset_for_type_re_enables_immediate_refire() {
        let mut d = AlertDebounce::new();
        assert!(d.should_fire(AlertType::BatteryTempHigh, 30));
        d.record_delivery(&[AlertType::BatteryTempHigh], true);
        // Inside the cooldown window a repeat fire is suppressed.
        assert!(!d.should_fire(AlertType::BatteryTempHigh, 30));
        // reset_for_type clears both the cooldown and the active entry, so the
        // next should_fire goes through immediately.
        d.reset_for_type(AlertType::BatteryTempHigh);
        assert!(d.should_fire(AlertType::BatteryTempHigh, 30));
        // An unrelated alert type is unaffected by the reset.
        assert!(d.should_fire(AlertType::GridOffline, 30));
    }

    #[test]
    fn test_clear_wipes_everything_and_re_enables_refire() {
        let mut d = AlertDebounce::new();
        d.should_fire(AlertType::BatteryTempHigh, 30);
        d.should_fire(AlertType::BatterySocLow, 30);
        d.record_delivery(
            &[AlertType::BatteryTempHigh, AlertType::BatterySocLow],
            true,
        );
        // Build the streak up to the confirmation threshold (3 consecutive
        // trues) so we can prove clear() resets it afterwards.
        assert!(!d.confirm_battery_warning(true)); // streak 1
        assert!(!d.confirm_battery_warning(true)); // streak 2
        assert!(d.confirm_battery_warning(true)); // streak 3 → confirmed
        assert!(!d.is_empty());

        d.clear();
        assert!(d.is_empty());
        assert_eq!(d.len(), 0);
        // Streak reset → a single confirm can no longer reach the threshold.
        assert!(!d.confirm_battery_warning(true));
        // And cooldown reset → the alert can fire again right away.
        assert!(d.should_fire(AlertType::BatteryTempHigh, 30));
    }

    #[test]
    fn test_is_empty_reflects_last_sent() {
        let mut d = AlertDebounce::new();
        assert!(d.is_empty());
        assert_eq!(d.len(), 0);
        d.should_fire(AlertType::BatteryTempHigh, 30);
        d.record_delivery(&[AlertType::BatteryTempHigh], true);
        assert!(!d.is_empty());
        assert_eq!(d.len(), 1);
    }

    // ================================================================
    // Notification message builders
    // ================================================================

    #[test]
    fn test_build_cleared_message_marks_resolved() {
        let snap = make_snapshot();
        let msg =
            build_cleared_message(&snap, &[AlertType::BatteryTempHigh, AlertType::GridOffline]);
        assert!(msg.contains("All Clear"));
        assert!(msg.contains("Resolved"));
        assert!(msg.contains("Battery Temperature High"));
        assert!(msg.contains("Grid Offline"));
        assert!(msg.contains("back to normal"));
        // System-status block echoes the live snapshot values.
        assert!(msg.contains(&format!("Battery SOC: {}%", snap.soc)));
        assert!(msg.contains(&format!("Solar: {} W", snap.solar_power)));
    }

    #[test]
    fn test_build_connection_lost_message_mentions_host() {
        let msg = build_connection_lost_message("192.168.1.42");
        assert!(msg.contains("Connection Lost"));
        assert!(msg.contains("192.168.1.42"));
        assert!(msg.contains("Reconnection"));
    }

    #[test]
    fn test_build_connection_restored_message_mentions_host() {
        let msg = build_connection_restored_message("inverter.local");
        assert!(msg.contains("Connection Restored"));
        assert!(msg.contains("inverter.local"));
    }

    #[test]
    fn test_connection_messages_escape_html_host() {
        let host = "<inverter>&\"";
        let lost = build_connection_lost_message(host);
        let restored = build_connection_restored_message(host);
        for message in [lost, restored] {
            assert!(message.contains("&lt;inverter&gt;&amp;&quot;"));
            assert!(!message.contains(host));
        }
    }

    #[test]
    fn test_build_battery_conn_lost_message_mentions_battery() {
        let msg = build_battery_connection_lost_message(2, 0x33);
        assert!(msg.contains("Battery Connection Lost"));
        assert!(msg.contains("#2"));
        assert!(msg.contains("0x33"));
    }

    #[test]
    fn test_build_battery_conn_restored_message_mentions_battery() {
        let msg = build_battery_connection_restored_message(1, 0x32);
        assert!(msg.contains("Battery Connection Restored"));
        assert!(msg.contains("#1"));
        assert!(msg.contains("0x32"));
    }

    #[test]
    fn test_build_status_message_renders_live_fields() {
        let snap = make_snapshot(); // grid_online = true
        let msg = build_status_message(&snap);
        assert!(msg.contains("System Status"));
        assert!(msg.contains(&format!("Solar: <b>{} W</b>", snap.solar_power)));
        assert!(msg.contains(&format!("Home: <b>{} W</b>", snap.home_power)));
        assert!(msg.contains(&format!("SOC: <b>{}%</b>", snap.soc)));
        assert!(msg.contains("🟢 Online"));

        // Flip grid offline → the indicator swaps to the offline emoji.
        let mut offline = snap;
        offline.grid_online = false;
        assert!(build_status_message(&offline).contains("🔴 Offline"));
    }

    /// Issue #346: on a DC hybrid HR 111/112 holds a percentage of battery
    /// capacity, so the raw register is not the percentage the UI shows. A
    /// 9.5 kWh Gen1 limited to 62% of its 2.6 kW holds register 17.
    #[test]
    fn test_build_mode_message_shows_the_limit_as_a_share_of_the_inverter_maximum() {
        let mut snap = make_snapshot();
        snap.device_type = crate::inverter::model::DeviceType::Gen1Hybrid;
        snap.battery_capacity_kwh = 9.5;
        snap.max_battery_power_w = 2600;
        snap.charge_rate = 17;
        snap.discharge_rate = 50;
        let msg = build_mode_message(&snap);
        assert!(
            msg.contains("Charge rate: <b>62%</b> · Discharge rate: <b>100%</b>"),
            "unexpected rates in: {msg}"
        );

        // A direct bank is already a percentage of the maximum.
        snap.device_type = crate::inverter::model::DeviceType::ACCoupled;
        snap.max_battery_power_w = 3000;
        snap.charge_rate = 66;
        snap.discharge_rate = 40;
        let msg = build_mode_message(&snap);
        assert!(
            msg.contains("Charge rate: <b>66%</b> · Discharge rate: <b>40%</b>"),
            "unexpected rates in: {msg}"
        );
    }

    #[test]
    fn test_build_battery_message_with_modules() {
        let mut snap = make_snapshot();
        snap.battery_modules
            .push(crate::inverter::model::BatteryModule {
                index: 1,
                soc: 92,
                temperature: 31.0,
                voltage: 52.4,
                num_cycles: 120,
                capacity_ah: 200.0,
                remaining_capacity_ah: 184.0,
                ..Default::default()
            });
        let msg = build_battery_message(&snap);
        assert!(msg.contains("Battery Detail"));
        assert!(msg.contains("Modules (1)"));
        assert!(msg.contains("#1: 92%"));
        assert!(msg.contains("31.0°C"));
        assert!(msg.contains("184.0/200Ah"));
        assert!(msg.contains("120 cycles"));
    }

    #[test]
    fn test_build_battery_message_without_modules() {
        let snap = make_snapshot(); // default: no modules
        let msg = build_battery_message(&snap);
        assert!(msg.contains("Battery Detail"));
        assert!(msg.contains("No per-module BMS data available."));
    }

    #[test]
    fn test_build_mode_message_covers_every_battery_mode_label() {
        use crate::inverter::model::BatteryMode;
        let mut snap = make_snapshot();
        for (mode, label) in [
            (BatteryMode::Eco, "Eco"),
            (BatteryMode::EcoPaused, "Eco (Paused)"),
            (BatteryMode::TimedDemand, "Timed Demand"),
            (BatteryMode::TimedExport, "Timed Export"),
            (BatteryMode::ExportPaused, "Export (Paused)"),
            (BatteryMode::Unknown, "Unknown"),
        ] {
            snap.battery_mode = mode;
            let msg = build_mode_message(&snap);
            assert!(
                msg.contains(&format!("Mode: <b>{label}</b>")),
                "mode {label} should be rendered"
            );
        }
    }

    #[test]
    fn test_build_mode_message_all_automation_flags_active() {
        let mut snap = make_snapshot();
        snap.cosy_active = true;
        snap.agile_active = true;
        snap.auto_winter_active = true;
        snap.load_limiter_active = true;
        snap.temperature_limiter_active = true;
        snap.dispatch_hold_active = true;
        let msg = build_mode_message(&snap);
        assert!(msg.contains("Cosy charging"));
        assert!(msg.contains("Agile active"));
        assert!(msg.contains("Auto-winter"));
        assert!(msg.contains("Load limiter"));
        assert!(msg.contains("Temperature limiter"));
        assert!(msg.contains("Holding for car charging"));
    }

    #[test]
    fn test_build_mode_message_idle_variants_and_none() {
        let mut snap = make_snapshot();
        // All flags at default false → explicit "none active" line.
        assert!(build_mode_message(&snap).contains("Automation: none active"));
        // Enabled-but-not-active → the idle wording.
        snap.cosy_enabled = true;
        snap.agile_enabled = true;
        let msg = build_mode_message(&snap);
        assert!(msg.contains("Cosy idle"));
        assert!(msg.contains("Agile idle"));
    }

    #[test]
    fn test_build_version_message_with_and_without_optional_fields() {
        let mut snap = make_snapshot();
        snap.device_type_display = "Gen3 Hybrid".to_string();
        snap.inverter_serial = "SA999".to_string();
        snap.firmware_version = "302".to_string();
        snap.dsp_firmware_version = "DSP1.0".to_string();
        let full = build_version_message(&snap);
        assert!(full.contains("System Info"));
        assert!(full.contains(&format!("v{}", env!("CARGO_PKG_VERSION"))));
        assert!(full.contains("Device: Gen3 Hybrid"));
        assert!(full.contains("SA999"));
        assert!(full.contains("ARM firmware: 302"));
        assert!(full.contains("DSP firmware: DSP1.0"));

        // Without the optional device/DSP fields those lines disappear.
        let mut bare = make_snapshot();
        bare.device_type_display = String::new();
        bare.dsp_firmware_version = String::new();
        let bare_msg = build_version_message(&bare);
        assert!(!bare_msg.contains("Device:"));
        assert!(!bare_msg.contains("DSP firmware:"));
    }

    // ==================================================================
    // build_today_reply / build_report_reply — history-dependent branches
    // (the summary/report builders themselves are covered in report.rs;
    // these exercise the state-gating branches that wrap them.)
    // ==================================================================

    fn open_temp_history() -> std::sync::Arc<crate::history::HistoryDb> {
        let path = crate::test_util::make_unique_test_dir("alerts").join("history.db");
        std::sync::Arc::new(crate::history::HistoryDb::open(&path).unwrap())
    }

    #[tokio::test]
    async fn build_today_reply_when_history_db_unavailable() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            // AppState::new() starts with no history DB wired up.
            let state = crate::inverter::poll::AppState::new();
            assert!(state.history.lock().await.is_none());
            assert_eq!(
                build_today_reply(&state).await,
                "⚠️ History database not available."
            );
        })
        .await;
    }

    #[tokio::test]
    async fn build_today_reply_when_no_rows_for_today() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = crate::inverter::poll::AppState::new();
            // A fresh DB holds no readings, so today's slice is empty.
            *state.history.lock().await = Some(open_temp_history());
            assert_eq!(
                build_today_reply(&state).await,
                "⚠️ No history data for today yet."
            );
        })
        .await;
    }

    #[tokio::test]
    async fn build_report_reply_none_when_history_db_unavailable() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = crate::inverter::poll::AppState::new();
            assert!(build_report_reply(&state).await.is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn build_report_reply_none_when_too_few_rows() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = crate::inverter::poll::AppState::new();
            // Fresh DB: zero rows for yesterday → below the len() >= 2 guard.
            *state.history.lock().await = Some(open_temp_history());
            assert!(build_report_reply(&state).await.is_none());
        })
        .await;
    }

    // ================================================================
    // send_ntfy_message — the ntfy `server` is fully configurable (unlike
    // the hardcoded Telegram/Pushover hosts), so it is the one push sink
    // we can drive against an axum mock on an ephemeral port with no new
    // dependency.
    //
    // send_ntfy_message calls ureq *synchronously* (no spawn_blocking), so
    // the test runtime must be multi-threaded or the blocking POST would
    // starve the single-thread runtime that serves the mock and deadlock.
    // ================================================================

    struct MockNtfy {
        base_url: String,
        /// Body drained by the handler, exposed so tests can assert the
        /// server consumed the request before replying.
        received_body: std::sync::Arc<std::sync::Mutex<Option<String>>>,
        _shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl MockNtfy {
        async fn spawn(status: axum::http::StatusCode) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind ephemeral port");
            let addr = listener.local_addr().expect("local addr");
            let received_body = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
            let handler_body = received_body.clone();
            // The handler must drain the request body before replying. A
            // server that answers a bodied POST and closes with the body
            // still unread makes the OS send a TCP RST, which macOS
            // surfaces to the client as EINVAL (os error 22) — that raced
            // the 404 readback and flaked CI intermittently.
            let app = axum::Router::new().fallback(move |req: axum::extract::Request| async move {
                let bytes = axum::body::to_bytes(req.into_body(), 64 * 1024)
                    .await
                    .unwrap_or_default();
                *handler_body.lock().unwrap() = Some(String::from_utf8_lossy(&bytes).into_owned());
                (status, "")
            });
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = shutdown_rx.await;
                    })
                    .await;
            });
            Self {
                base_url: format!("http://{addr}"),
                received_body,
                _shutdown: Some(shutdown_tx),
            }
        }

        fn received_body(&self) -> Option<String> {
            self.received_body.lock().unwrap().clone()
        }
    }

    impl Drop for MockNtfy {
        fn drop(&mut self) {
            if let Some(tx) = self._shutdown.take() {
                let _ = tx.send(());
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_ntfy_message_returns_ok_on_2xx() {
        let mock = MockNtfy::spawn(axum::http::StatusCode::OK).await;
        let res = send_ntfy_message("hem-alerts", &mock.base_url, "battery temp high");
        assert!(res.is_ok(), "2xx should succeed, got: {res:?}");
    }

    #[test]
    fn only_the_channels_whose_settings_changed_are_reset() {
        let old = crate::settings::AlertsConfig {
            telegram_bot_token: "t".into(),
            telegram_chat_id: "1".into(),
            ntfy_topic: "hem".into(),
            pushover_app_token: "a".into(),
            pushover_user_key: "u".into(),
            ..Default::default()
        };
        let changed = |new: &crate::settings::AlertsConfig| -> Vec<bool> {
            channel_keys(&old)
                .iter()
                .zip(channel_keys(new))
                .map(|((_, a), (_, b))| *a != b)
                .collect()
        };
        assert_eq!(changed(&old), [false, false, false]);
        let mut new = old.clone();
        new.cooldown_minutes += 5;
        assert_eq!(changed(&new), [false, false, false], "other settings");
        new.telegram_bot_token = "t2".into();
        assert_eq!(changed(&new), [true, false, false]);
        let mut new = old.clone();
        new.ntfy_server = "https://ntfy.example".into();
        new.pushover_user_key = "u2".into();
        assert_eq!(changed(&new), [false, true, true]);
        // Each key belongs to its own channel's marks.
        let marks: Vec<_> = channel_keys(&old).iter().map(|(m, _)| *m).collect();
        assert!(std::ptr::eq(marks[0], &TELEGRAM_DELIVERY));
        assert!(std::ptr::eq(marks[1], &NTFY_DELIVERY));
        assert!(std::ptr::eq(marks[2], &PUSHOVER_DELIVERY));
    }

    #[test]
    fn a_send_is_recorded_and_passed_on() {
        let marks = crate::health::DeliveryMarks::new();
        let before = chrono::Utc::now().timestamp();
        assert!(recorded(&marks, 7, Err("down".into())).is_err());
        let failed = marks.snapshot();
        assert!(failed.failing && failed.failed_at >= before, "{failed:?}");
        assert!(recorded(&marks, 7, Ok(())).is_ok());
        let delivered = marks.snapshot();
        assert!(!delivered.failing && delivered.delivered_at >= before);
    }

    #[test]
    fn a_send_in_flight_when_the_credentials_change_is_not_counted() {
        // An alert started with the old Telegram token; the user saves a new
        // one; the old send then fails. The fixed channel must not be
        // flagged by it.
        let marks = crate::health::DeliveryMarks::new();
        let old = telegram_key("old-token", "1");
        let new = telegram_key("new-token", "1");
        assert!(recorded(&marks, old, Err("unauthorized".into())).is_err());
        marks.reset(new);
        assert!(recorded(&marks, old, Err("unauthorized".into())).is_err());
        assert!(!marks.snapshot().failing);
        assert!(recorded(&marks, new, Ok(())).is_ok());
        assert!(marks.snapshot().delivered_at > 0);
    }

    #[test]
    fn only_the_changed_channels_are_reset_to_their_new_credentials() {
        // Local marks, not the process-wide ones other tests send through.
        let (kept, changed) = (
            crate::health::DeliveryMarks::new(),
            crate::health::DeliveryMarks::new(),
        );
        kept.record(1, true, 100);
        changed.record(2, false, 100);
        reset_changed([&kept, &changed], [1, 2], [1, 3]);
        assert_eq!(
            kept.snapshot().delivered_at,
            100,
            "unchanged keeps its marks"
        );
        assert_eq!(changed.snapshot(), crate::health::NotifyMarks::default());
        // A late send with the old credentials is ignored; the new ones count.
        changed.record(2, false, 110);
        assert!(!changed.snapshot().failing);
        changed.record(3, true, 120);
        assert_eq!(changed.snapshot().delivered_at, 120);
    }

    #[test]
    fn only_configured_channels_are_reported() {
        let mut config = crate::settings::AlertsConfig::default();
        assert!(channel_marks(&config).is_empty());
        config.ntfy_topic = "hem".into();
        assert_eq!(channel_marks(&config).len(), 1);
        config.telegram_bot_token = "t".into();
        assert_eq!(
            channel_marks(&config).len(),
            1,
            "a token alone isn't set up"
        );
        config.telegram_chat_id = "1".into();
        assert_eq!(channel_marks(&config).len(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_ntfy_message_errors_on_non_2xx() {
        let mock = MockNtfy::spawn(axum::http::StatusCode::NOT_FOUND).await;
        let err = send_ntfy_message("hem-alerts", &mock.base_url, "battery temp high").unwrap_err();
        assert!(
            err.contains("ntfy API"),
            "expected an ntfy API error, got: {err}"
        );
        // The handler must consume the POST body before replying; an
        // undrained body triggers a TCP RST on close, which intermittently
        // surfaced as EINVAL on macOS CI instead of the 404 above.
        assert_eq!(
            mock.received_body().as_deref(),
            Some("battery temp high"),
            "mock must drain the request body it is responding to"
        );
    }

    // ================================================================
    // Bounded send durations (review H13): the ntfy/Pushover agent must
    // carry a hard timeout. A server that accepts the connection and then
    // never responds must produce an error within the agent budget, not
    // hang for the OS TCP timeout (minutes).
    // ================================================================

    /// Accepts one connection and then goes silent — the blackhole failure
    /// mode of a dead self-hosted ntfy server.
    struct MockSilentServer {
        addr: std::net::SocketAddr,
        _shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl MockSilentServer {
        async fn spawn() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind ephemeral port");
            let addr = listener.local_addr().expect("local addr");
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            tokio::spawn(async move {
                let _ = shutdown_rx.await;
                // The accepted socket is deliberately never answered.
            });
            // Accept outside the shutdown race so ureq's connect succeeds.
            tokio::spawn(async move {
                if let Ok((_socket, _)) = listener.accept().await {
                    futures_util::future::pending::<()>().await;
                }
            });
            Self {
                addr,
                _shutdown: Some(shutdown_tx),
            }
        }
    }

    impl Drop for MockSilentServer {
        fn drop(&mut self) {
            if let Some(tx) = self._shutdown.take() {
                let _ = tx.send(());
            }
        }
    }

    fn short_timeout_agent() -> ureq::Agent {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(1)))
            .max_idle_connections(0)
            .max_idle_connections_per_host(0)
            .http_status_as_error(false)
            .build();
        ureq::Agent::new_with_config(config)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_ntfy_message_times_out_against_silent_server() {
        let mock = MockSilentServer::spawn().await;
        let start = std::time::Instant::now();
        let res = send_ntfy_message_via(
            &short_timeout_agent(),
            "hem-alerts",
            &format!("http://{}", mock.addr),
            "battery temp high",
        );
        let elapsed = start.elapsed();
        assert!(res.is_err(), "a silent server must yield an error");
        assert!(
            !res.unwrap_err().contains("ntfy API"),
            "failure must be a transport-level error, not an API status"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "send must be bounded by the agent timeout, took {elapsed:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_pushover_message_times_out_against_silent_server() {
        let mock = MockSilentServer::spawn().await;
        let start = std::time::Instant::now();
        let res = send_pushover_message_via(
            &short_timeout_agent(),
            &format!("http://{}/1/messages.json", mock.addr),
            "app-token",
            "user-key",
            "battery temp high",
        );
        let elapsed = start.elapsed();
        assert!(res.is_err(), "a silent server must yield an error");
        assert!(
            !res.unwrap_err().contains("Pushover API"),
            "failure must be a transport-level error, not an API status"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "send must be bounded by the agent timeout, took {elapsed:?}"
        );
    }

    // ================================================================
    // Telegram HTML on ntfy and Pushover (issue #417): every alert is built
    // as Telegram HTML. ntfy has no HTML, so it gets plain text; Pushover
    // renders the same tags when sent with html=1.
    // ================================================================

    #[test]
    fn telegram_html_to_plain_strips_formatting_tags() {
        assert_eq!(
            telegram_html_to_plain("Lost contact with inverter at <b>192.168.1.50</b>."),
            "Lost contact with inverter at 192.168.1.50."
        );
        assert_eq!(
            telegram_html_to_plain(
                "<i>note</i> <code>SN1</code> <B>x</B> <a href=\"https://e.x/\">link</a>"
            ),
            "note SN1 x link"
        );
    }

    #[test]
    fn telegram_html_to_plain_unescapes_entities_once() {
        assert_eq!(
            telegram_html_to_plain("A &amp; B &lt;tag&gt; &quot;q&quot; it&#39;s"),
            "A & B <tag> \"q\" it's"
        );
        // A value that itself contained "&lt;" was escaped to "&amp;lt;";
        // it must come back as the literal text, not as "<".
        assert_eq!(telegram_html_to_plain("&amp;lt;"), "&lt;");
        // An escaped tag is user text, not formatting, and survives.
        assert_eq!(
            telegram_html_to_plain(&crate::alerts::report::escape_html("<b>")),
            "<b>"
        );
    }

    #[test]
    fn telegram_html_to_plain_keeps_text_that_is_not_a_tag() {
        assert_eq!(telegram_html_to_plain("SOC <5% and > 2"), "SOC <5% and > 2");
        assert_eq!(telegram_html_to_plain("a < b"), "a < b");
        assert_eq!(telegram_html_to_plain("unclosed <b"), "unclosed <b");
        assert_eq!(
            telegram_html_to_plain("✅ Test\n\nLine two"),
            "✅ Test\n\nLine two"
        );
        assert_eq!(telegram_html_to_plain(""), "");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_ntfy_message_sends_plain_text_without_tags_or_entities() {
        let mock = MockNtfy::spawn(axum::http::StatusCode::OK).await;
        let text = build_connection_lost_message("inv&<1>");
        assert!(
            text.contains("<b>inv&amp;&lt;1&gt;</b>"),
            "precondition: {text}"
        );
        send_ntfy_message("hem-alerts", &mock.base_url, &text).expect("send");
        let body = mock.received_body().expect("body");
        assert!(
            body.contains("Lost contact with inverter at inv&<1>."),
            "ntfy body should be plain text, got: {body}"
        );
        assert!(
            !body.contains("<b>") && !body.contains("&amp;"),
            "got: {body}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_pushover_message_enables_html_and_keeps_tags() {
        let mock = MockNtfy::spawn(axum::http::StatusCode::OK).await;
        let text = build_connection_lost_message("192.168.1.50");
        send_pushover_message_via(
            notify_agent(),
            &format!("{}/1/messages.json", mock.base_url),
            "app-token",
            "user-key",
            &text,
        )
        .expect("send");
        let body: serde_json::Value =
            serde_json::from_str(&mock.received_body().expect("body")).expect("json");
        assert_eq!(
            body["html"], 1,
            "Pushover must be told the message is HTML: {body}"
        );
        assert_eq!(body["message"], text, "message must go through unchanged");
        assert_eq!(body["token"], "app-token");
        assert_eq!(body["user"], "user-key");
    }

    // ================================================================
    // evaluate_alert_cycle / notify_cleared_alerts / deliver_triggered_alerts
    // ================================================================

    fn cycle(
        snapshot: &InverterSnapshot,
        config: &AlertsConfig,
        debounce: &mut AlertDebounce,
    ) -> AlertCycle {
        evaluate_alert_cycle(snapshot, config, debounce)
    }

    fn hot_battery() -> InverterSnapshot {
        InverterSnapshot {
            battery_temperature: 50.0, // above the 45 C limit
            ..make_snapshot()
        }
    }

    /// A breach that is still going on must not fill the log: the developer
    /// console keeps 2000 lines, and ~1,850 of them were this one alert
    /// repeating every poll while it sat in its cooldown (issue #515), which
    /// pushed out the lines that showed what Auto Winter Mode had done.
    #[test]
    fn an_alert_in_its_cooldown_does_not_flood_the_log() {
        use tracing_subscriber::layer::SubscriberExt;
        let ring = std::sync::Arc::new(crate::server::logs::LogRing::new(200));
        let subscriber = tracing_subscriber::Registry::default()
            .with(crate::server::logs::LogCaptureLayer::new(ring.clone()));
        let _guard =
            tracing::dispatcher::set_default(&tracing::dispatcher::Dispatch::new(subscriber));
        // Another test thread can cache this callsite's interest as "never"
        // before the default is set, dropping the line (flaky in the full
        // suite); re-evaluate it now, as sanitizer.rs does.
        tracing::callsite::rebuild_interest_cache();

        let mut config = alerts_config();
        config.batt_temp_min = 10.0;
        let cold = InverterSnapshot {
            battery_temperature: 5.0,
            ..make_snapshot()
        };
        let mut debounce = AlertDebounce::new();
        let mut sent = 0;
        for _ in 0..20 {
            sent += cycle(&cold, &config, &mut debounce).to_send.len();
        }

        assert_eq!(sent, 1, "the alert itself still fires once");
        let lines: Vec<String> = ring
            .read_all()
            .into_iter()
            .filter(|line| line.contains("BatteryTempLow"))
            .collect();
        assert_eq!(
            lines.len(),
            1,
            "one line when it fires, none while it waits: {lines:?}"
        );
    }

    #[test]
    fn a_healthy_snapshot_raises_nothing() {
        let mut debounce = AlertDebounce::new();
        let result = cycle(&make_snapshot(), &alerts_config(), &mut debounce);
        assert_eq!(result, AlertCycle::default());
    }

    #[test]
    fn disabled_alerts_do_nothing_and_leave_the_debounce_untouched() {
        let mut config = alerts_config();
        config.enabled = false;
        config.battery_over_temp_enabled = true;
        let mut debounce = AlertDebounce::new();
        let flagged = InverterSnapshot {
            battery_over_temp: true,
            ..hot_battery()
        };
        for _ in 0..5 {
            assert_eq!(
                cycle(&flagged, &config, &mut debounce),
                AlertCycle::default()
            );
        }
        // Had the streak advanced while disabled, enabling would fire at once.
        config.enabled = true;
        let first = cycle(&flagged, &config, &mut debounce);
        assert!(!first.triggered.contains(&AlertType::BatteryOverTemp));
    }

    #[test]
    fn a_plain_threshold_breach_is_sent_immediately() {
        let mut debounce = AlertDebounce::new();
        let result = cycle(&hot_battery(), &alerts_config(), &mut debounce);
        assert_eq!(result.triggered, vec![AlertType::BatteryTempHigh]);
        assert_eq!(result.to_send, vec![AlertType::BatteryTempHigh]);
        assert!(result.suppressed.is_empty());
    }

    #[test]
    fn a_pending_delivery_suppresses_a_duplicate_on_the_next_cycle() {
        let mut debounce = AlertDebounce::new();
        let config = alerts_config();
        let first = cycle(&hot_battery(), &config, &mut debounce);
        assert_eq!(first.to_send, vec![AlertType::BatteryTempHigh]);
        // Delivery has not been reported yet.
        let second = cycle(&hot_battery(), &config, &mut debounce);
        assert!(second.to_send.is_empty(), "no second attempt while pending");
        assert_eq!(second.suppressed, vec![AlertType::BatteryTempHigh]);
    }

    #[test]
    fn a_delivered_alert_is_held_by_the_cooldown() {
        let mut debounce = AlertDebounce::new();
        let config = alerts_config();
        let first = cycle(&hot_battery(), &config, &mut debounce);
        debounce.record_delivery(&first.to_send, true);
        let second = cycle(&hot_battery(), &config, &mut debounce);
        assert!(second.to_send.is_empty());
        assert_eq!(second.suppressed, vec![AlertType::BatteryTempHigh]);
        assert_eq!(
            second.triggered,
            vec![AlertType::BatteryTempHigh],
            "still breached, merely not re-sent"
        );
    }

    #[test]
    fn a_failed_delivery_is_retried_on_the_next_cycle() {
        let mut debounce = AlertDebounce::new();
        let config = alerts_config();
        let first = cycle(&hot_battery(), &config, &mut debounce);
        debounce.record_delivery(&first.to_send, false);
        let second = cycle(&hot_battery(), &config, &mut debounce);
        assert_eq!(second.to_send, vec![AlertType::BatteryTempHigh]);
    }

    #[test]
    fn a_zero_cooldown_allows_a_resend_after_delivery() {
        let mut debounce = AlertDebounce::new();
        let mut config = alerts_config();
        config.cooldown_minutes = 0;
        let first = cycle(&hot_battery(), &config, &mut debounce);
        debounce.record_delivery(&first.to_send, true);
        let second = cycle(&hot_battery(), &config, &mut debounce);
        assert_eq!(second.to_send, vec![AlertType::BatteryTempHigh]);
    }

    #[test]
    fn a_delivered_alert_is_reported_cleared_exactly_once_when_it_recovers() {
        let mut debounce = AlertDebounce::new();
        let config = alerts_config();
        let breach = cycle(&hot_battery(), &config, &mut debounce);
        debounce.record_delivery(&breach.to_send, true);

        let recovered = cycle(&make_snapshot(), &config, &mut debounce);
        assert_eq!(recovered.cleared, vec![AlertType::BatteryTempHigh]);
        let after = cycle(&make_snapshot(), &config, &mut debounce);
        assert!(after.cleared.is_empty(), "a clear is announced once");
    }

    #[test]
    fn an_alert_that_never_reached_anyone_is_not_announced_as_cleared() {
        let mut debounce = AlertDebounce::new();
        let config = alerts_config();
        let breach = cycle(&hot_battery(), &config, &mut debounce);
        debounce.record_delivery(&breach.to_send, false);
        let recovered = cycle(&make_snapshot(), &config, &mut debounce);
        assert!(recovered.cleared.is_empty());
    }

    // ---- battery warning flag (IR 57) corruption defence ----------------

    fn warning_config() -> AlertsConfig {
        AlertsConfig {
            battery_over_temp_enabled: true,
            ..alerts_config()
        }
    }

    fn warning_flag(on: bool) -> InverterSnapshot {
        InverterSnapshot {
            battery_over_temp: on,
            ..make_snapshot()
        }
    }

    #[test]
    fn the_battery_warning_needs_consecutive_confirmation() {
        let mut debounce = AlertDebounce::new();
        let config = warning_config();
        for n in 1..BATTERY_WARNING_CONFIRM_CYCLES {
            let result = cycle(&warning_flag(true), &config, &mut debounce);
            assert!(
                !result.triggered.contains(&AlertType::BatteryOverTemp),
                "must not fire on read {n}"
            );
        }
        let result = cycle(&warning_flag(true), &config, &mut debounce);
        assert!(result.triggered.contains(&AlertType::BatteryOverTemp));
        assert!(result.to_send.contains(&AlertType::BatteryOverTemp));
    }

    #[test]
    fn a_flickering_warning_flag_never_confirms() {
        // Transient garbage on IR(57): on/off/on/off never builds a streak.
        let mut debounce = AlertDebounce::new();
        let config = warning_config();
        for n in 0..12 {
            let result = cycle(&warning_flag(n % 2 == 0), &config, &mut debounce);
            assert!(
                !result.triggered.contains(&AlertType::BatteryOverTemp),
                "cycle {n}"
            );
        }
    }

    #[test]
    fn one_clean_read_restarts_the_battery_warning_streak() {
        let mut debounce = AlertDebounce::new();
        let config = warning_config();
        for _ in 1..BATTERY_WARNING_CONFIRM_CYCLES {
            cycle(&warning_flag(true), &config, &mut debounce);
        }
        cycle(&warning_flag(false), &config, &mut debounce);
        let result = cycle(&warning_flag(true), &config, &mut debounce);
        assert!(!result.triggered.contains(&AlertType::BatteryOverTemp));
    }

    #[test]
    fn a_disabled_battery_warning_never_builds_a_streak() {
        let mut debounce = AlertDebounce::new();
        let mut config = warning_config();
        config.battery_over_temp_enabled = false;
        for _ in 0..10 {
            cycle(&warning_flag(true), &config, &mut debounce);
        }
        config.battery_over_temp_enabled = true;
        let result = cycle(&warning_flag(true), &config, &mut debounce);
        assert!(
            !result.triggered.contains(&AlertType::BatteryOverTemp),
            "readings while disabled must not count toward confirmation"
        );
    }

    // ---- solar clipping --------------------------------------------------

    fn clipping_config() -> AlertsConfig {
        AlertsConfig {
            solar_clipping_enabled: true,
            solar_clipping_ceiling_w: 5000,
            ..alerts_config()
        }
    }

    fn solar_at(watts: i32) -> InverterSnapshot {
        InverterSnapshot {
            solar_power: watts,
            ..make_snapshot()
        }
    }

    #[test]
    fn solar_clipping_needs_a_sustained_over_ceiling_state() {
        let mut debounce = AlertDebounce::new();
        let config = clipping_config();
        for n in 1..SOLAR_CLIPPING_CONFIRM_CYCLES {
            let result = cycle(&solar_at(5200), &config, &mut debounce);
            assert!(
                !result.triggered.contains(&AlertType::SolarClipping),
                "must not fire on read {n}"
            );
        }
        let result = cycle(&solar_at(5200), &config, &mut debounce);
        assert!(result.triggered.contains(&AlertType::SolarClipping));
    }

    #[test]
    fn a_cloud_edge_spike_does_not_raise_solar_clipping() {
        let mut debounce = AlertDebounce::new();
        let config = clipping_config();
        for watts in [5200, 5200, 3000, 5200, 5200, 3000, 5200] {
            let result = cycle(&solar_at(watts), &config, &mut debounce);
            assert!(!result.triggered.contains(&AlertType::SolarClipping));
        }
    }

    #[test]
    fn a_zero_ceiling_disables_solar_clipping() {
        let mut debounce = AlertDebounce::new();
        let mut config = clipping_config();
        config.solar_clipping_ceiling_w = 0;
        for _ in 0..10 {
            let result = cycle(&solar_at(9000), &config, &mut debounce);
            assert!(!result.triggered.contains(&AlertType::SolarClipping));
        }
    }

    #[test]
    fn solar_exactly_at_the_ceiling_is_not_clipping() {
        let mut debounce = AlertDebounce::new();
        let config = clipping_config();
        for _ in 0..10 {
            let result = cycle(&solar_at(5000), &config, &mut debounce);
            assert!(!result.triggered.contains(&AlertType::SolarClipping));
        }
    }

    // ---- system-level battery voltage mismatch (issue #272) -------------

    fn tripped_breaker() -> InverterSnapshot {
        InverterSnapshot {
            battery_voltage: 7.0, // inverter side has collapsed
            battery_modules: vec![crate::inverter::model::BatteryModule {
                voltage: 53.2, // BMS still reads a healthy pack
                ..Default::default()
            }],
            ..make_snapshot()
        }
    }

    fn healthy_battery() -> InverterSnapshot {
        InverterSnapshot {
            battery_voltage: 53.4,
            ..tripped_breaker()
        }
    }

    #[test]
    fn a_tripped_breaker_is_announced_once_when_confirmed() {
        let mut debounce = AlertDebounce::new();
        let config = alerts_config();
        for n in 1..BATTERY_CONNECTION_LOST_CONFIRM_CYCLES {
            let result = cycle(&tripped_breaker(), &config, &mut debounce);
            assert_eq!(result.mismatch, None, "not yet confirmed on cycle {n}");
        }
        let result = cycle(&tripped_breaker(), &config, &mut debounce);
        assert_eq!(
            result.mismatch,
            Some(MismatchNotice {
                kind: MismatchKind::Lost,
                inverter_voltage: 7.0,
                module_voltage: 53.2,
            })
        );
        let again = cycle(&tripped_breaker(), &config, &mut debounce);
        assert_eq!(again.mismatch, None, "announced once per episode");
    }

    #[test]
    fn recovery_is_announced_once_after_a_confirmed_loss() {
        let mut debounce = AlertDebounce::new();
        let config = alerts_config();
        for _ in 0..BATTERY_CONNECTION_LOST_CONFIRM_CYCLES {
            cycle(&tripped_breaker(), &config, &mut debounce);
        }
        let restored = cycle(&healthy_battery(), &config, &mut debounce);
        assert_eq!(
            restored.mismatch,
            Some(MismatchNotice {
                kind: MismatchKind::Restored,
                inverter_voltage: 53.4,
                module_voltage: 53.2,
            })
        );
        assert_eq!(
            cycle(&healthy_battery(), &config, &mut debounce).mismatch,
            None
        );
    }

    #[test]
    fn a_brief_mismatch_that_never_confirms_announces_nothing() {
        let mut debounce = AlertDebounce::new();
        let config = alerts_config();
        for _ in 1..BATTERY_CONNECTION_LOST_CONFIRM_CYCLES {
            cycle(&tripped_breaker(), &config, &mut debounce);
        }
        let result = cycle(&healthy_battery(), &config, &mut debounce);
        assert_eq!(result.mismatch, None, "no 'restored' without a 'lost'");
    }

    #[test]
    fn a_disabled_connection_lost_alert_never_builds_a_mismatch_streak() {
        let mut debounce = AlertDebounce::new();
        let mut config = alerts_config();
        config.battery_connection_lost_enabled = false;
        for _ in 0..10 {
            assert_eq!(
                cycle(&tripped_breaker(), &config, &mut debounce).mismatch,
                None
            );
        }
        config.battery_connection_lost_enabled = true;
        let result = cycle(&tripped_breaker(), &config, &mut debounce);
        assert_eq!(
            result.mismatch, None,
            "cycles while disabled must not count toward confirmation"
        );
    }

    #[test]
    fn the_system_mismatch_is_suppressed_when_a_battery_is_already_confirmed_lost() {
        // The per-battery detector already told the user about this episode.
        let mut debounce = AlertDebounce::new();
        for _ in 0..BATTERY_CONNECTION_LOST_CONFIRM_CYCLES {
            debounce.confirm_battery_connection_lost(0x32, false);
        }
        assert!(debounce.any_battery_connection_lost());

        let config = alerts_config();
        for _ in 0..BATTERY_CONNECTION_LOST_CONFIRM_CYCLES + 2 {
            assert_eq!(
                cycle(&tripped_breaker(), &config, &mut debounce).mismatch,
                None
            );
        }
    }

    #[test]
    fn the_mismatch_needs_a_trustworthy_module_reference() {
        // Garbage module voltages leave nothing to compare against.
        let mut debounce = AlertDebounce::new();
        let config = alerts_config();
        let no_reference = InverterSnapshot {
            battery_voltage: 7.0,
            battery_modules: vec![crate::inverter::model::BatteryModule {
                voltage: f32::NAN,
                ..Default::default()
            }],
            ..make_snapshot()
        };
        for _ in 0..6 {
            assert_eq!(cycle(&no_reference, &config, &mut debounce).mismatch, None);
        }
    }

    #[test]
    fn the_mismatch_is_tracked_even_when_no_notification_channel_is_configured() {
        // Existing behaviour, pinned: threshold alerts need a channel, but the
        // mismatch streak runs regardless so it is accurate once one is added.
        let mut debounce = AlertDebounce::new();
        let mut config = alerts_config();
        config.telegram_bot_token.clear();
        for _ in 1..BATTERY_CONNECTION_LOST_CONFIRM_CYCLES {
            cycle(&tripped_breaker(), &config, &mut debounce);
        }
        let result = cycle(&tripped_breaker(), &config, &mut debounce);
        assert_eq!(result.triggered, Vec::<AlertType>::new());
        assert!(result.mismatch.is_some());
    }

    // ---- delivery ---------------------------------------------------------

    #[tokio::test]
    async fn a_failed_delivery_releases_the_alert_for_a_retry() {
        // No channel is configured, so nothing can be delivered.
        let mut config = alerts_config();
        config.telegram_bot_token.clear();
        let debounce = std::sync::Arc::new(tokio::sync::Mutex::new(AlertDebounce::new()));
        assert!(debounce
            .lock()
            .await
            .should_fire(AlertType::BatteryTempHigh, 30));

        deliver_triggered_alerts(
            debounce.clone(),
            config,
            "text".to_string(),
            vec![AlertType::BatteryTempHigh],
        )
        .await;

        let mut guard = debounce.lock().await;
        assert!(
            guard.should_fire(AlertType::BatteryTempHigh, 30),
            "a failed attempt must not start the cooldown or stay pending"
        );
        assert!(guard.extract_cleared(&[]).is_empty(), "and is not active");
    }

    #[test]
    fn the_dispatch_hold_failure_message_says_what_happens_next() {
        let text = build_dispatch_hold_failing_message();
        assert!(text.contains("Couldn't pause the battery"), "{text}");
        // Fourth code review #8: with no usable reading nothing is being
        // re-sent, so it mustn't say "retrying".
        assert!(text.contains("HEM keeps trying"), "{text}");
        assert!(!text.contains("retrying"), "{text}");
    }

    #[test]
    fn the_gave_up_restore_message_says_what_to_put_back() {
        let text = build_dispatch_hold_gave_up_message("pause discharging from 16:00 to 19:00");
        assert!(text.contains("stopped trying"), "{text}");
        assert!(text.contains("may still be paused"), "{text}");
        assert!(
            text.contains("Set it back to: pause discharging from 16:00 to 19:00."),
            "{text}"
        );
    }

    #[test]
    fn the_native_pause_gave_up_message_does_not_blame_the_car() {
        let text = build_native_pause_gave_up_message("pause discharging from 16:00 to 19:00");
        assert!(text.contains("battery's pause settings"), "{text}");
        assert!(text.contains("stopped trying"), "{text}");
        assert!(text.contains("may still be paused"), "{text}");
        assert!(
            text.contains("pause discharging from 16:00 to 19:00"),
            "{text}"
        );
        assert!(!text.contains("smart charge"), "{text}");
    }

    #[test]
    fn notifying_an_empty_cleared_list_does_nothing() {
        // No runtime needed: it returns before spawning anything.
        notify_cleared_alerts(&alerts_config(), &make_snapshot(), &[]);
    }

    // ---- Cosy blocked notification (issue #366) ---------------------------

    fn cosy_slot() -> crate::settings::CosySlot {
        crate::settings::CosySlot {
            enabled: true,
            start_hour: 4,
            start_minute: 0,
            end_hour: 7,
            end_minute: 0,
            target_soc: 90,
        }
    }

    #[test]
    fn a_running_slot_message_says_charging_is_not_being_set() {
        let text = build_cosy_blocked_message(&cosy_slot(), true, "a battery pause is in effect");
        assert!(text.contains("Cosy"), "{text}");
        assert!(text.contains("04:00"), "{text}");
        assert!(text.contains("07:00"), "{text}");
        assert!(text.contains("90%"), "{text}");
        assert!(text.contains("a battery pause is in effect"), "{text}");
        assert!(
            text.contains("under way") || text.contains("running"),
            "{text}"
        );
        assert!(text.contains("resume"), "{text}");
    }

    #[test]
    fn a_lead_in_message_says_the_slot_is_about_to_start() {
        let text = build_cosy_blocked_message(
            &cosy_slot(),
            false,
            "a safety limiter is holding discharge",
        );
        assert!(
            text.contains("about to start") || text.contains("starts soon"),
            "{text}"
        );
        assert!(!text.contains("under way"), "{text}");
    }

    #[test]
    fn the_message_pads_times_and_survives_html_in_the_reason() {
        let slot = crate::settings::CosySlot {
            start_hour: 0,
            start_minute: 5,
            end_hour: 6,
            end_minute: 30,
            ..cosy_slot()
        };
        let text = build_cosy_blocked_message(&slot, true, "a <b>pause</b> & more");
        assert!(text.contains("00:05"), "{text}");
        assert!(text.contains("06:30"), "{text}");
        assert!(
            text.contains("&lt;b&gt;pause&lt;/b&gt; &amp; more"),
            "{text}"
        );
    }

    #[test]
    fn a_channel_counts_only_when_fully_configured() {
        use crate::settings::AlertsConfig;
        let none = AlertsConfig {
            ntfy_topic: String::new(),
            ..Default::default()
        };
        assert!(!has_delivery_channel(&none));
        assert!(!has_delivery_channel(&AlertsConfig {
            telegram_bot_token: "t".into(),
            telegram_chat_id: String::new(),
            ..none.clone()
        }));
        assert!(has_delivery_channel(&AlertsConfig {
            telegram_bot_token: "t".into(),
            telegram_chat_id: "c".into(),
            ..none.clone()
        }));
        assert!(has_delivery_channel(&AlertsConfig {
            ntfy_topic: "hem".into(),
            ..none.clone()
        }));
        assert!(!has_delivery_channel(&AlertsConfig {
            pushover_app_token: "a".into(),
            pushover_user_key: String::new(),
            ..none.clone()
        }));
        assert!(has_delivery_channel(&AlertsConfig {
            pushover_app_token: "a".into(),
            pushover_user_key: "u".into(),
            ..none
        }));
    }

    #[tokio::test]
    async fn the_sender_skips_when_alerts_are_off_or_no_channel_is_set() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = std::sync::Arc::new(crate::inverter::poll::AppState::new());
            // Alerts off, channel set.
            *state.alert_config.lock().await = crate::settings::AlertsConfig {
                enabled: false,
                ntfy_topic: "hem".into(),
                ntfy_server: "http://127.0.0.1:1".into(),
                ..Default::default()
            };
            assert_eq!(
                send_cosy_blocked_notification(&state, "x").await,
                AlertDelivery::Skipped
            );
            // Alerts on, no channel.
            *state.alert_config.lock().await = crate::settings::AlertsConfig {
                enabled: true,
                ntfy_topic: String::new(),
                ..Default::default()
            };
            assert_eq!(
                send_cosy_blocked_notification(&state, "x").await,
                AlertDelivery::Skipped
            );
        })
        .await;
    }

    #[tokio::test]
    async fn the_sender_reports_failure_when_every_channel_fails() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            let state = std::sync::Arc::new(crate::inverter::poll::AppState::new());
            // Port 1 refuses connections, so the single channel fails fast.
            *state.alert_config.lock().await = crate::settings::AlertsConfig {
                enabled: true,
                ntfy_topic: "hem".into(),
                ntfy_server: "http://127.0.0.1:1".into(),
                ..Default::default()
            };
            assert_eq!(
                send_cosy_blocked_notification(&state, "x").await,
                AlertDelivery::Failed
            );
        })
        .await;
    }
}
