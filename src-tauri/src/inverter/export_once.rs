//! One-off Timed Export ("Export Once").
//!
//! Timed Export slots are daily `HH:MM` windows with no date, so they cannot
//! express a single dated export. An [`ExportOnceEvent`] books one: shortly
//! before it starts, the window is written into a slot the user picked (the
//! slot's previous content is captured first), and when it ends the slot is
//! restored. Applying and reverting go through the same Timed Export
//! slot-save / stop handlers the Control page uses, so Cosy and Agile see an
//! ordinary enabled export window and defer to it as they always do.
//!
//! This module holds the pure parts — the model, validation and the planner
//! that decides what to do at a given instant. The async executor that runs
//! the plan against the inverter is added alongside.
//!
//! On a model with no per-slot floor register, a booking also holds its floor in
//! the inverter's Minimum SOC for the window and puts the user's value back
//! afterwards (issue #446). Only one booking holds it at a time: a second one
//! whose window overlaps treats the first as the owner and runs to that level.

use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike as _};
use serde::{Deserialize, Serialize};

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::inverter::model::{DeviceType, ScheduleSlot};
use crate::inverter::poll::{AppState, ConnectionState};
use crate::inverter::state_machines::DischargeControlOwner;
use crate::server::api::{
    set_discharge_slot_locked, set_timed_export_locked, write_battery_reserve,
};
use crate::settings::Settings;

/// Wire/storage format for event instants (inverter-local, minute precision).
pub const TIME_FORMAT: &str = "%Y-%m-%d %H:%M";
/// How long before its start an event is written into its slot. Gives the
/// slot-save handler time to retry a busy dongle before the window opens.
pub const APPLY_LEAD_MINUTES: i64 = 10;
/// Furthest ahead an event may be booked.
pub const MAX_BOOKING_AHEAD_DAYS: i64 = 14;
/// Failed apply attempts before an event gives up and reverts. Attempts are
/// spaced [`RETRY_SPACING_MINUTES`] apart, so six cover most of the lead window.
pub const MAX_APPLY_ATTEMPTS: u8 = 6;
/// Minimum gap between attempts to apply or revert the same event.
const RETRY_SPACING_MINUTES: i64 = 1;
/// Source tag for events created on the Control page.
pub const SOURCE_MANUAL: &str = "manual";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportOnceState {
    /// Booked; the slot has not been touched.
    #[default]
    Pending,
    /// The slot's previous content is captured and the event owns the slot
    /// until it is reverted.
    Active,
    /// Finished and the slot restored (or deliberately left to the user).
    Done,
    Cancelled,
    /// Never ran, or could not be applied. See `note`.
    Failed,
}

impl ExportOnceState {
    /// Whether the event still occupies its slot's time range.
    pub fn is_live(self) -> bool {
        matches!(self, Self::Pending | Self::Active)
    }
}

/// What the slot held, and whether the schedule was armed, before an event
/// took it over.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportOnceOriginal {
    pub slot: ScheduleSlot,
    pub schedule_enabled: bool,
    /// The Minimum SOC reserve before the booking raised it, on a model with no
    /// per-slot floor register (issue #446). `None` when nothing was raised, so
    /// the revert never lowers a reserve the booking did not set.
    #[serde(default)]
    pub reserve: Option<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportOnceEvent {
    pub id: String,
    /// 1-based discharge slot used for the override.
    pub slot: u8,
    /// `YYYY-MM-DD HH:MM`, inverter-local.
    pub start: String,
    pub end: String,
    /// Discharge floor written with the slot (4-99).
    pub target_soc: u8,
    /// [`SOURCE_MANUAL`], or e.g. `saving_session:<id>`.
    pub source: String,
    #[serde(default)]
    pub state: ExportOnceState,
    /// Captured when the event goes `Active`.
    #[serde(default)]
    pub original: Option<ExportOnceOriginal>,
    /// Whether the event window has actually been written to the slot.
    #[serde(default)]
    pub applied: bool,
    #[serde(default)]
    pub attempts: u8,
    /// A refused write to raise the reserve (first, or back after something
    /// lowered it): not retried on every tick, since the dongle is the
    /// bottleneck.
    #[serde(default)]
    pub floor_refused: bool,
    /// Attempts to put the reserve back after the window. Bounded, so a control
    /// that keeps Minimum SOC busy cannot own the battery for good.
    #[serde(default)]
    pub reserve_attempts: u8,
    /// Human-readable reason for `Failed`, or a note on how it ended.
    #[serde(default)]
    pub note: Option<String>,
    /// SOC when the export was applied, for the figures in a Saving
    /// Session's "finished" message (issue #499).
    #[serde(default)]
    pub start_soc: Option<u8>,
    /// The day's export counter when the export was applied.
    #[serde(default)]
    pub start_export_kwh: Option<f32>,
    /// The "finished" message carried the figures, so the export summary
    /// alert leaves this export to it (issue #499).
    #[serde(default)]
    pub figures_reported: bool,
    /// The frame the first read at or under the floor came from
    /// ([`floor_frame`]), on firmware that ignores Minimum SOC, where HEM ends
    /// the export itself once a read from another frame agrees (issue #541).
    #[serde(default)]
    pub floor_read_frame: Option<String>,
    /// The level a floor stop ended the export at, when it put the slot back
    /// but Minimum SOC was still owed, so the booking stayed live for it:
    /// whichever revert finishes it says it ended there (issue #541).
    #[serde(default)]
    pub floor_stopped: Option<u8>,
}

impl ExportOnceEvent {
    /// Whether HEM's slot is exporting for this event at `now`: applied, live
    /// and inside its window (not in the lead time before it opens).
    pub fn running_at(&self, now: NaiveDateTime) -> bool {
        self.applied
            && self.state == ExportOnceState::Active
            && self.start_at().is_some_and(|start| start <= now)
            && self.end_at().is_some_and(|end| now < end)
    }

    pub fn start_at(&self) -> Option<NaiveDateTime> {
        parse_local(&self.start)
    }

    pub fn end_at(&self) -> Option<NaiveDateTime> {
        parse_local(&self.end)
    }
}

/// A request to book a new event (the POST body).
#[derive(Debug, Clone, Deserialize)]
pub struct NewEventRequest {
    pub slot: u8,
    /// `YYYY-MM-DD`
    pub date: String,
    /// `HH:MM`
    pub start: String,
    pub end: String,
    pub target_soc: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlannedAction {
    /// Write the event window into its slot (capturing the original first
    /// if that has not happened yet).
    Apply(String),
    /// Restore the slot and finish the event.
    Revert(String),
    /// The event's window passed without it ever being applied.
    Expire(String),
}

pub fn parse_local(value: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(value, TIME_FORMAT).ok()
}

pub fn format_local(value: NaiveDateTime) -> String {
    value.format(TIME_FORMAT).to_string()
}

/// Decide what to do at `now`. Pure: the caller passes the inverter clock.
pub fn plan(events: &[ExportOnceEvent], now: NaiveDateTime) -> Vec<PlannedAction> {
    let lead = Duration::minutes(APPLY_LEAD_MINUTES);
    let mut actions = Vec::new();
    for event in events {
        match event.state {
            ExportOnceState::Pending => {
                let (Some(start), Some(end)) = (event.start_at(), event.end_at()) else {
                    actions.push(PlannedAction::Expire(event.id.clone()));
                    continue;
                };
                if end <= now {
                    actions.push(PlannedAction::Expire(event.id.clone()));
                } else if now >= start - lead {
                    // A slot carries one override at a time: a back-to-back
                    // event waits until the previous one has reverted.
                    let slot_busy = events.iter().any(|other| {
                        other.id != event.id
                            && other.slot == event.slot
                            && other.state == ExportOnceState::Active
                    });
                    if !slot_busy {
                        actions.push(PlannedAction::Apply(event.id.clone()));
                    }
                }
            }
            ExportOnceState::Active => match event.end_at() {
                Some(end) if end > now => {
                    if !event.applied {
                        if event.attempts >= MAX_APPLY_ATTEMPTS {
                            actions.push(PlannedAction::Revert(event.id.clone()));
                        } else {
                            actions.push(PlannedAction::Apply(event.id.clone()));
                        }
                    }
                }
                _ => actions.push(PlannedAction::Revert(event.id.clone())),
            },
            ExportOnceState::Done | ExportOnceState::Cancelled | ExportOnceState::Failed => {}
        }
    }
    actions
}

/// Validate a booking and build the pending event.
pub fn validate_new(
    request: &NewEventRequest,
    existing: &[ExportOnceEvent],
    now: NaiveDateTime,
    max_slots: u8,
    source: &str,
    id: String,
) -> Result<ExportOnceEvent, String> {
    if request.slot < 1 || request.slot > max_slots {
        return Err(format!(
            "Slot must be between 1 and {max_slots} on this inverter"
        ));
    }
    if !(4..=99).contains(&request.target_soc) {
        return Err("Discharge floor must be between 4 and 99".to_string());
    }
    let date = NaiveDate::parse_from_str(&request.date, "%Y-%m-%d")
        .map_err(|_| "Date must look like 2026-10-17".to_string())?;
    let start_time = NaiveTime::parse_from_str(&request.start, "%H:%M")
        .map_err(|_| "Start time must look like 18:00".to_string())?;
    let end_time = NaiveTime::parse_from_str(&request.end, "%H:%M")
        .map_err(|_| "End time must look like 19:00".to_string())?;
    if end_time <= start_time {
        return Err("End must be after start (windows cannot cross midnight)".to_string());
    }
    let start = date.and_time(start_time);
    let end = date.and_time(end_time);
    if end <= now {
        return Err("That window has already ended".to_string());
    }
    if date > now.date() + Duration::days(MAX_BOOKING_AHEAD_DAYS) {
        return Err(format!(
            "Exports can be booked at most {MAX_BOOKING_AHEAD_DAYS} days ahead"
        ));
    }
    let clash = existing.iter().filter(|e| e.state.is_live()).any(|other| {
        other.slot == request.slot
            && match (other.start_at(), other.end_at()) {
                (Some(other_start), Some(other_end)) => start < other_end && other_start < end,
                _ => false,
            }
    });
    if clash {
        return Err(format!(
            "Slot {} already has an export booked that overlaps this window",
            request.slot
        ));
    }
    Ok(ExportOnceEvent {
        id,
        slot: request.slot,
        start: format_local(start),
        end: format_local(end),
        target_soc: request.target_soc,
        source: source.to_string(),
        state: ExportOnceState::Pending,
        original: None,
        applied: false,
        attempts: 0,
        floor_refused: false,
        reserve_attempts: 0,
        note: None,
        start_soc: None,
        start_export_kwh: None,
        figures_reported: false,
        floor_read_frame: None,
        floor_stopped: None,
    })
}

/// Whether `slot` still holds exactly the window `event` wrote. When it does
/// not, the user edited the slot during the event and their edit wins.
pub fn slot_matches_event(slot: &ScheduleSlot, event: &ExportOnceEvent) -> bool {
    let (Some(start), Some(end)) = (event.start_at(), event.end_at()) else {
        return false;
    };
    slot.enabled
        && slot.target_soc == event.target_soc
        && slot.start_hour as u32 == start.hour()
        && slot.start_minute as u32 == start.minute()
        && slot.end_hour as u32 == end.hour()
        && slot.end_minute as u32 == end.minute()
}

// ---------------------------------------------------------------------------
// Executor
// ---------------------------------------------------------------------------

/// How often the background loop looks for work.
const TICK_SECS: u64 = 15;
/// Finished events kept for the Control page's history list.
const KEEP_FINISHED: usize = 20;

fn disabled_slot() -> ScheduleSlot {
    ScheduleSlot {
        enabled: false,
        start_hour: 0,
        start_minute: 0,
        end_hour: 0,
        end_minute: 0,
        target_soc: 4,
    }
}

/// The slot content that realises an event.
fn event_slot(event: &ExportOnceEvent) -> Option<ScheduleSlot> {
    let (start, end) = (event.start_at()?, event.end_at()?);
    Some(ScheduleSlot {
        enabled: true,
        start_hour: start.hour() as u8,
        start_minute: start.minute() as u8,
        end_hour: end.hour() as u8,
        end_minute: end.minute() as u8,
        target_soc: event.target_soc,
    })
}

/// Body for the Timed Export slot-save handler.
fn slot_body(slot_number: u8, slot: &ScheduleSlot) -> Value {
    json!({
        "slot": slot_number,
        "enabled": slot.enabled,
        "start_hour": slot.start_hour,
        "start_minute": slot.start_minute,
        "end_hour": slot.end_hour,
        "end_minute": slot.end_minute,
        "target_soc": slot.target_soc.clamp(4, 100),
    })
}

/// Whether two slots would behave identically. A disabled slot's leftover
/// times are irrelevant.
fn same_content(a: &ScheduleSlot, b: &ScheduleSlot) -> bool {
    if !a.enabled || !b.enabled {
        return a.enabled == b.enabled;
    }
    a.start_hour == b.start_hour
        && a.start_minute == b.start_minute
        && a.end_hour == b.end_hour
        && a.end_minute == b.end_minute
        && a.target_soc == b.target_soc
}

/// The user's desired content for a slot (0-based `index`), using the same
/// source the slot-save handler merges into: the persisted schedule, or the
/// live registers when none is persisted yet.
async fn desired_slot_at(state: &Arc<AppState>, index: usize) -> ScheduleSlot {
    let persisted = state.timed_export_config.lock().await.slots.clone();
    let base = if persisted.iter().any(ScheduleSlot::is_configured) {
        persisted
    } else {
        state
            .latest_snapshot
            .lock()
            .await
            .as_ref()
            .map(|snapshot| snapshot.discharge_slots.to_vec())
            .unwrap_or_default()
    };
    base.get(index).cloned().unwrap_or_else(disabled_slot)
}

/// The device the last poll identified, or a two-slot hybrid when nothing has
/// been read yet (the same fallback the sessions module uses).
async fn snapshot_device_type(state: &Arc<AppState>) -> DeviceType {
    state
        .latest_snapshot
        .lock()
        .await
        .as_ref()
        .map_or(DeviceType::Gen2Hybrid, |snapshot| snapshot.device_type)
}

/// The battery's Minimum SOC reserve from the last poll, if one has been read.
async fn snapshot_reserve(state: &Arc<AppState>) -> Option<u8> {
    state
        .latest_snapshot
        .lock()
        .await
        .as_ref()
        .map(|snapshot| snapshot.battery_reserve)
}

/// The level the battery really stops discharging at, from the last poll:
/// the Battery Cutoff on firmware that ignores Minimum SOC (issue #541), else
/// Minimum SOC. Only for saying where an export stops; holding the floor
/// still reads and writes Minimum SOC itself.
async fn snapshot_stop_reserve(state: &Arc<AppState>) -> Option<u8> {
    state
        .latest_snapshot
        .lock()
        .await
        .as_ref()
        .map(|snapshot| snapshot.export_stop_reserve())
}

/// Whether `event` is a live booking that has raised Minimum SOC and not yet
/// put it back.
///
/// It owns the reserve from the moment it raises it — which is when it applies,
/// up to `APPLY_LEAD_MINUTES` before the window opens — until the restore has
/// landed or HEM has let go of it, so the time of day does not come into it.
fn holds_floor(event: &ExportOnceEvent) -> bool {
    event.state == ExportOnceState::Active
        && event.applied
        && event
            .original
            .as_ref()
            .is_some_and(|original| original.reserve.is_some())
}

/// Whether a booked export other than `exclude` is holding the inverter's
/// Minimum SOC right now.
///
/// The discharge floor guard passes `None` — any booking outranks it — while a
/// booking passes its own id, since holding the floor is what it is trying to
/// do.
pub async fn holds_reserve_floor_excluding(_state: &Arc<AppState>, exclude: Option<&str>) -> bool {
    list_events()
        .await
        .iter()
        .any(|event| exclude.is_none_or(|id| event.id != id) && holds_floor(event))
}

/// Raise Minimum SOC to the booking's floor for its window, on a model with no
/// per-slot floor register (issue #446). Returns the note to show when it could
/// not be done, so the page and the message say so rather than implying a stop
/// level HEM isn't holding.
///
/// The caller holds `timed_export_action_lock`: the write takes seconds, and a
/// cancel or revert must not finish the booking in the middle of it.
async fn hold_reserve_floor_locked(state: &Arc<AppState>, id: &str) -> Option<String> {
    if !reserve_floor_applies(snapshot_device_type(state).await) {
        return None;
    }
    let event = load_event(id).await?;
    if event.state != ExportOnceState::Active || !event.applied || event.floor_refused {
        return None;
    }
    let action = hold_floor(
        event.target_soc,
        snapshot_reserve(state).await.map(u16::from),
        crate::inverter::poll::reserve_owned_by_other(state, Some(id)).await,
    );
    match action {
        ReserveFloorAction::Idle
        | ReserveFloorAction::Defer
        | ReserveFloorAction::Restore { .. } => None,
        ReserveFloorAction::Leave(reason) => Some(reason.to_string()),
        ReserveFloorAction::Hold { from, to } => {
            // What is owed back is recorded before the inverter is touched: a
            // crash mid-window must still restore the user's own value.
            update_event(id, move |e| {
                if let Some(original) = e.original.as_mut() {
                    original.reserve = Some(from);
                }
            })
            .await;
            match write_battery_reserve(state, to, DischargeControlOwner::TimedExport).await {
                Ok(()) => {
                    tracing::info!("Export Once: holding Minimum SOC at {to}% for {id}");
                    None
                }
                Err(error) => {
                    // Nothing was held, so nothing is owed back.
                    update_event(id, |e| {
                        if let Some(original) = e.original.as_mut() {
                            original.reserve = None;
                        }
                        e.floor_refused = true;
                    })
                    .await;
                    tracing::warn!("Export Once: Minimum SOC {}% refused for {id}: {error}", to);
                    Some(format!("Minimum SOC could not be set to {to}%"))
                }
            }
        }
    }
}

/// Why a booking could not put Minimum SOC back yet.
enum ReserveBlock {
    /// Another control owns the reserve, or nothing has been read back. Not a
    /// failure: the owner releases in its own time, and the restore is tried
    /// again when it has.
    Waiting(String),
    /// A write was sent and the inverter refused it or never answered. These
    /// are what the attempt budget counts.
    Failed(String),
}

/// Put Minimum SOC back after the window.
///
/// `Ok` means nothing is owed any more: restored, never raised, or somebody
/// else's value now. `Err` asks the caller to try again.
async fn restore_reserve_floor(
    state: &Arc<AppState>,
    event: &ExportOnceEvent,
) -> Result<(), ReserveBlock> {
    let Some(saved) = event
        .original
        .as_ref()
        .and_then(|original| original.reserve)
    else {
        return Ok(());
    };
    let written = u16::from(event.target_soc);
    match restore_floor(
        written,
        saved,
        snapshot_reserve(state).await.map(u16::from),
        crate::inverter::poll::reserve_owned_by_other(state, Some(&event.id)).await,
    ) {
        ReserveFloorAction::Idle | ReserveFloorAction::Hold { .. } => Ok(()),
        ReserveFloorAction::Leave(reason) => {
            let id = event.id.clone();
            update_event(&id, move |e| e.note = Some(reason.to_string())).await;
            Ok(())
        }
        ReserveFloorAction::Defer => Err(ReserveBlock::Waiting(
            "Minimum SOC is in use by another control".to_string(),
        )),
        ReserveFloorAction::Restore { to } => {
            match write_battery_reserve(state, to, DischargeControlOwner::TimedExport).await {
                Ok(()) => {
                    tracing::info!(
                        "Export Once: Minimum SOC put back to {to}% after {}",
                        event.id
                    );
                    Ok(())
                }
                Err(error) => Err(ReserveBlock::Failed(format!(
                    "Minimum SOC could not be put back to {to}%: {error}"
                ))),
            }
        }
    }
}

/// The inverter's local clock, falling back to the host's.
pub async fn inverter_now(state: &Arc<AppState>) -> NaiveDateTime {
    match state.latest_snapshot.lock().await.as_ref() {
        Some(snapshot) => snapshot_local_now(snapshot),
        None => chrono::Local::now().naive_local(),
    }
}

/// The clock a snapshot was read on: the inverter's, falling back to the
/// host's when it didn't report one.
pub fn snapshot_local_now(snapshot: &crate::inverter::model::InverterSnapshot) -> NaiveDateTime {
    NaiveDateTime::parse_from_str(&snapshot.inverter_time, "%Y-%m-%d %H:%M:%S")
        .unwrap_or_else(|_| chrono::Local::now().naive_local())
}

/// The slot content a just-finished event on the same slot put back, when
/// `current` still shows that event's own window.
///
/// With nothing persisted for the slot, `desired_slot_at` reads the live
/// registers, and right after a revert the poll loop may not have read the
/// restored slot back yet. Capturing that stale read would make the next
/// back-to-back event restore the previous event's window as an enabled daily
/// slot. The match is limited to events that ended in the last few minutes so
/// a slot the user set later is never mistaken for it.
fn restored_by_recent_event(
    events: &[ExportOnceEvent],
    this: &ExportOnceEvent,
    current: &ScheduleSlot,
    now: NaiveDateTime,
) -> Option<ScheduleSlot> {
    const STALE_READ_MINUTES: i64 = 10;
    if !current.enabled {
        return None;
    }
    events
        .iter()
        .filter(|other| {
            other.id != this.id
                && other.slot == this.slot
                && other.applied
                && matches!(
                    other.state,
                    ExportOnceState::Done | ExportOnceState::Cancelled | ExportOnceState::Failed
                )
        })
        .filter(|other| {
            other
                .end_at()
                .is_some_and(|end| end > now - Duration::minutes(STALE_READ_MINUTES))
        })
        .find(|other| {
            event_slot(other).is_some_and(|window| {
                window.start_hour == current.start_hour
                    && window.start_minute == current.start_minute
                    && window.end_hour == current.end_hour
                    && window.end_minute == current.end_minute
            })
        })
        .and_then(|other| {
            other
                .original
                .as_ref()
                .map(|original| original.slot.clone())
        })
}

/// Every stored event, oldest first.
pub async fn list_events() -> Vec<ExportOnceEvent> {
    Settings::load_async().await.export_once_events
}

async fn load_event(id: &str) -> Option<ExportOnceEvent> {
    list_events().await.into_iter().find(|event| event.id == id)
}

async fn update_event<F>(id: &str, change: F)
where
    F: FnOnce(&mut ExportOnceEvent) + Send + 'static,
{
    let id = id.to_string();
    let result = Settings::update_async(move |settings| {
        if let Some(event) = settings.export_once_events.iter_mut().find(|e| e.id == id) {
            change(event);
        }
    })
    .await;
    if let Err(error) = result {
        tracing::error!("Export Once: could not save event state: {error}");
    }
}

/// Keep every live event and only the most recent finished ones.
fn prune_finished(events: &mut Vec<ExportOnceEvent>) {
    let mut finished_seen = 0;
    let mut keep: Vec<bool> = events
        .iter()
        .rev()
        .map(|event| {
            if event.state.is_live() {
                true
            } else {
                finished_seen += 1;
                finished_seen <= KEEP_FINISHED
            }
        })
        .collect();
    keep.reverse();
    let mut flags = keep.into_iter();
    events.retain(|_| flags.next().unwrap_or(true));
}

async fn finish(id: &str, state: ExportOnceState, note: Option<String>) {
    update_event(id, move |event| {
        event.state = state;
        if note.is_some() {
            event.note = note;
        }
    })
    .await;
    let _ =
        Settings::update_async(|settings| prune_finished(&mut settings.export_once_events)).await;
}

/// Exports booked for Octopus Saving Sessions carry this `source` prefix.
pub const SESSION_SOURCE_PREFIX: &str = "saving_session:";

/// Failed writes to put Minimum SOC back before the booking lets go and says
/// so. Reverts are spaced by the retry back-off (a minute), so this covers about
/// a quarter of an hour — the same budget the dispatch hold gives its own
/// restore. Waiting for another control that owns the reserve does not count:
/// that control releases when it releases, and the restore follows it.
pub const MAX_RESERVE_RESTORE_ATTEMPTS: u8 = 15;

/// The notes a revert leaves when a step fails, for the retry to put right.
const RESTORE_FAILED: &str = "Restoring the slot failed";
const STOP_FAILED: &str = "Stopping export failed";

/// The reserve was changed by hand while the export ran.
const RESERVE_EDITED_NOTE: &str =
    "Minimum SOC was changed during the export, so it was left as you set it";

/// What a booking should do to the inverter's Minimum SOC reserve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReserveFloorAction {
    /// Nothing to do: already where it should be, or nothing was ever written.
    Idle,
    /// Raise the reserve to `to`, remembering `from` as the user's value.
    Hold { from: u16, to: u16 },
    /// Put the captured `to` back.
    Restore { to: u16 },
    /// Try again on the next tick: another control owns Minimum SOC, or nothing
    /// has been read back yet.
    Defer,
    /// Leave the reserve alone, with the reason for the event's note.
    Leave(&'static str),
}

/// Whether the floor has to be held in the inverter's own reserve: true where
/// the model has no per-slot floor register to write (issue #446).
pub fn reserve_floor_applies(device_type: DeviceType) -> bool {
    !device_type.uses_extended_schedule_slots()
}

/// Decide whether to raise the reserve for a booking's window.
///
/// Only ever raises: a floor at or below what the battery already stops at
/// changes nothing, and nothing is captured while another control owns the
/// reserve, so a pause's 100% is never recorded as the user's value.
pub fn hold_floor(
    target_soc: u8,
    current: Option<u16>,
    reserve_owned_elsewhere: bool,
) -> ReserveFloorAction {
    if reserve_owned_elsewhere {
        return ReserveFloorAction::Defer;
    }
    match current {
        None => ReserveFloorAction::Defer,
        Some(reserve) if u16::from(target_soc) <= reserve => ReserveFloorAction::Idle,
        Some(reserve) => ReserveFloorAction::Hold {
            from: reserve,
            to: u16::from(target_soc),
        },
    }
}

/// Decide whether to put the reserve back after the window.
///
/// `written` is what the booking left Minimum SOC at. Any other value is
/// somebody else's — a pause, or the user changing it by hand — and wins.
pub fn restore_floor(
    written: u16,
    saved: u16,
    current: Option<u16>,
    reserve_owned_elsewhere: bool,
) -> ReserveFloorAction {
    if reserve_owned_elsewhere {
        return ReserveFloorAction::Defer;
    }
    match current {
        None => ReserveFloorAction::Defer,
        Some(reserve) if reserve == saved => ReserveFloorAction::Idle,
        Some(reserve) if reserve == written => ReserveFloorAction::Restore { to: saved },
        Some(_) => ReserveFloorAction::Leave(RESERVE_EDITED_NOTE),
    }
}

/// The battery level an export stops at on this device.
///
/// Models with the per-slot target SOC registers hold the level the user chose
/// for the slot. Everywhere else the booking raises the inverter's own Minimum
/// SOC to that level for its window (issue #446), and never lowers a reserve
/// that already stops higher — so the answer is always a level the booking will
/// hold, whether or not a reserve has been read yet. `battery_reserve` is
/// `InverterSnapshot::export_stop_reserve`: Minimum SOC, or on firmware that
/// ignores it the higher of Minimum SOC and the Battery Cutoff, where HEM ends
/// the export itself ([`floor_watch`], issue #541).
pub fn export_stop_soc(device_type: DeviceType, battery_reserve: Option<u8>, floor_soc: u8) -> u8 {
    if device_type.uses_extended_schedule_slots() {
        return floor_soc;
    }
    match battery_reserve.filter(|reserve| (4..=100).contains(reserve)) {
        Some(reserve) => floor_soc.max(reserve),
        None => floor_soc,
    }
}

/// What a booking on firmware that ignores Minimum SOC does with one poll
/// (issue #541): raising the reserve can't hold its floor there, so HEM ends
/// the export itself once the battery is at or under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FloorWatch {
    /// Clearly above the floor: forget any earlier read at it.
    Clear,
    /// A point above the floor: leave things as they are. Modules a point
    /// apart read either side of it, and that isn't the battery coming back.
    Keep,
    /// At or under the floor for the first time: remember this frame.
    Seen(String),
    /// A read from another frame agrees: end the export.
    Stop,
}

/// Which frame a read came from (issue #541): the inverter's own clock, from
/// the holding registers, and the readings the SOC came with, from the input
/// registers. The two are separate reads, so a dongle can repeat either one:
/// a read counts as fresh only when both have moved ([`floor_watch`]).
pub fn floor_frame(snapshot: &crate::inverter::model::InverterSnapshot) -> String {
    format!(
        "{}|{} {} {} {:.2} {:.1} {:.2}",
        snapshot.inverter_time,
        snapshot.soc,
        snapshot.battery_power,
        snapshot.grid_power,
        snapshot.battery_voltage,
        snapshot.grid_voltage,
        snapshot.grid_frequency,
    )
}

/// Whether `frame` is a different read from `seen` ([`floor_frame`]): its
/// readings moved, and so did its clock, unless either has none decoded (then
/// the readings alone tell, never HEM's decode time).
fn fresh_frame(seen: &str, frame: &str) -> bool {
    let (seen_clock, seen_readings) = seen.split_once('|').unwrap_or((seen, ""));
    let (clock, readings) = frame.split_once('|').unwrap_or((frame, ""));
    readings != seen_readings && (clock.is_empty() || seen_clock.is_empty() || clock != seen_clock)
}

/// Decide [`FloorWatch`] from a read of `frame` with the battery at `soc`.
/// Two reads from different frames are needed, so one corrupt low read, or a
/// dongle repeating it, can't cut a paid export short.
pub fn floor_watch(first_seen: Option<&str>, soc: u8, frame: &str, floor: u8) -> FloorWatch {
    if soc > floor.saturating_add(1) {
        return FloorWatch::Clear;
    }
    if soc > floor {
        return FloorWatch::Keep;
    }
    match first_seen {
        Some(seen) if fresh_frame(seen, frame) => FloorWatch::Stop,
        Some(seen) => FloorWatch::Seen(seen.to_string()),
        None => FloorWatch::Seen(frame.to_string()),
    }
}

/// Fired just before a floor stop takes the Timed Export action lock, so a
/// test can hold the lock and know the floor stop is waiting on it.
#[cfg(test)]
static FLOOR_STOP_AT_LOCK: std::sync::LazyLock<tokio::sync::Notify> =
    std::sync::LazyLock::new(tokio::sync::Notify::new);

/// The note on a booking HEM ended at its floor.
fn floor_stop_note(floor: u8) -> String {
    format!(
        "Stopped at the {floor}% floor: this inverter ignores Minimum SOC, so HEM ended the \
         export itself"
    )
}

/// How much a started session export is told about where it stops.
fn export_started_detail(event: &ExportOnceEvent, stop_soc: u8) -> String {
    let until = event.end.get(11..16).unwrap_or("the end of the session");
    format!(
        "Slot {} is exporting until {until}, down to {stop_soc}%. It goes back to its previous \
         setting afterwards.",
        event.slot
    )
}

/// A revert later than this after the window's end (HEM closed through it,
/// or retries) reads a battery that has moved on: no figures then.
pub const FIGURES_WITHIN_MINUTES: i64 = 15;

/// "Battery 82% → 24% (58%, about 5.4 kWh), 4.9 kWh to the grid." for a
/// finished export, from what was recorded when it was applied and the
/// latest read (issue #499). Nothing when the start wasn't recorded (an
/// export applied before this was added) or the read is long after the end;
/// the grid figure is left out when the day's counter restarted since (the
/// export crossed midnight) or went backwards (a corrupt read).
async fn finished_figures(state: &Arc<AppState>, event: &ExportOnceEvent) -> Option<String> {
    let start_soc = event.start_soc?;
    let snapshot = state.latest_snapshot.lock().await.clone()?;
    let now = snapshot_local_now(&snapshot);
    let end = event.end_at()?;
    if now - end > chrono::Duration::minutes(FIGURES_WITHIN_MINUTES) {
        return None;
    }
    let same_day = event
        .start_at()
        .is_some_and(|start| start.date() == now.date());
    let grid = event
        .start_export_kwh
        .filter(|_| same_day)
        .map(|start| f64::from(snapshot.today_export_kwh) - f64::from(start))
        .filter(|kwh| *kwh >= 0.0);
    let figures = crate::alerts::export_summary::figures_text(
        start_soc,
        snapshot.soc,
        f64::from(snapshot.battery_capacity_kwh),
        grid,
    );
    Some(format!("Battery {figures}."))
}

/// Tell the user how a Saving Session export is going. Exports the user
/// booked by hand are theirs to watch and send nothing. The send is detached
/// so a slow alert channel never holds up the inverter work.
fn notify_session_export(
    state: &Arc<AppState>,
    event: &ExportOnceEvent,
    headline: &str,
    detail: String,
) {
    if !event.source.starts_with(SESSION_SOURCE_PREFIX) {
        return;
    }
    let state = state.clone();
    let text = format!("⚡ HEM — {headline}\n{detail}");
    tokio::spawn(async move {
        let _ = crate::alerts::send_text_notification(&state, &text, "saving-session-export").await;
    });
}

fn response_error(body: &Value) -> String {
    body["error"]
        .as_str()
        .unwrap_or("the inverter rejected the change")
        .to_string()
}

/// Book a new event. Validated against the events already stored, inside
/// the settings transaction, so two bookings cannot both pass the overlap
/// check.
pub async fn create_event(
    state: &Arc<AppState>,
    request: &NewEventRequest,
    source: &str,
) -> Result<ExportOnceEvent, String> {
    let now = inverter_now(state).await;
    let max_slots = state
        .latest_snapshot
        .lock()
        .await
        .as_ref()
        .map_or(DeviceType::Gen2Hybrid, |snapshot| snapshot.device_type)
        .max_discharge_slots();
    let request = request.clone();
    let source = source.to_string();
    tokio::task::spawn_blocking(move || {
        Settings::try_update(|settings| {
            let mut id = format!("eo-{}", chrono::Utc::now().timestamp_millis());
            let mut suffix = 1;
            while settings.export_once_events.iter().any(|e| e.id == id) {
                id = format!("eo-{}-{suffix}", chrono::Utc::now().timestamp_millis());
                suffix += 1;
            }
            let event = validate_new(
                &request,
                &settings.export_once_events,
                now,
                max_slots,
                &source,
                id,
            )?;
            settings.export_once_events.push(event.clone());
            prune_finished(&mut settings.export_once_events);
            Ok(event)
        })
    })
    .await
    .map_err(|error| format!("Saving the export failed: {error}"))??
}

/// Cancel an event. A pending one is marked cancelled; an active one is
/// reverted first.
pub async fn cancel_event(state: &Arc<AppState>, id: &str) -> Result<(), String> {
    let _guard = state.timed_export_action_lock.lock().await;
    let event = load_event(id)
        .await
        .ok_or_else(|| "No such export".to_string())?;
    match event.state {
        ExportOnceState::Pending => {
            finish(id, ExportOnceState::Cancelled, None).await;
            Ok(())
        }
        ExportOnceState::Active => revert_locked(state, id, true, None).await,
        _ => Err("That export has already finished".to_string()),
    }
}

/// Whether a recent failure means this event should wait before another try.
async fn backed_off(state: &Arc<AppState>, id: &str, now: NaiveDateTime) -> bool {
    state
        .export_once_backoff
        .lock()
        .await
        .get(id)
        .is_some_and(|last| now < *last + Duration::minutes(RETRY_SPACING_MINUTES))
}

async fn note_attempt(state: &Arc<AppState>, id: &str, now: NaiveDateTime, succeeded: bool) {
    let mut backoff = state.export_once_backoff.lock().await;
    if succeeded {
        backoff.remove(id);
    } else {
        backoff.insert(id.to_string(), now);
    }
}

/// The booked floor after the back-stop (issue #407): never lowered, and
/// never above the 99% a slot can hold. A figure that isn't a number counts
/// as no figure.
fn backstopped_target(booked: u8, backstop: Option<f64>) -> u8 {
    match backstop {
        Some(floor) if floor.is_finite() => booked.max(floor.ceil().clamp(0.0, 99.0) as u8),
        _ => booked,
    }
}

/// What the back-stop (issue #407) says about an export that is about to start.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Backstop {
    /// Not in use: this is no fresh start, or there is no import tariff, so
    /// there is no cheap window to hold the house to.
    Off,
    /// In use, but the forecast couldn't say what the house needs.
    Unknown,
    /// The SOC (%) the battery must still hold when the export ends.
    Floor(f64),
}

/// How long the forecast may take before the export starts without it. A slow
/// history read must not hold up an export that has to begin on time.
const BACKSTOP_FORECAST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// The back-stop for an event that is about to start, from a fresh forecast.
async fn backstop_at_start(state: &Arc<AppState>, id: &str) -> Backstop {
    let Some(event) = load_event(id).await else {
        return Backstop::Off;
    };
    if event.state != ExportOnceState::Pending {
        return Backstop::Off;
    }
    if Settings::load_async().await.import_tariff_config.is_none() {
        return Backstop::Off;
    }
    let Some(end_at) = event.end_at() else {
        return Backstop::Unknown;
    };
    // The end is on the inverter's clock, which may not be the host's: count
    // the time left on the inverter's clock and add it to the host's now.
    let left = end_at - inverter_now(state).await;
    let end = chrono::Local::now() + left;
    match tokio::time::timeout(
        BACKSTOP_FORECAST_TIMEOUT,
        crate::inverter::forecast_plan::export_backstop_floor(state, end),
    )
    .await
    {
        Ok(Some(floor)) if floor.is_finite() => Backstop::Floor(floor),
        _ => Backstop::Unknown,
    }
}

/// How a starting export goes on after the back-stop.
enum BackstopStep {
    /// Start it, with this event and a note for the start notification.
    Run(ExportOnceEvent, Option<String>),
    /// Don't start it: the battery is already at or below what the house needs.
    Skip(String),
    /// The event is gone.
    Gone,
}

/// Raise a starting export's floor to the back-stop. Only a pending event is
/// touched: one already under way keeps the floor it started with. A floor at
/// or above the battery's own level means there is nothing to sell, and a
/// raised Minimum SOC would only keep the house on the grid, so the export is
/// skipped instead.
async fn raise_to_backstop(
    id: &str,
    event: ExportOnceEvent,
    backstop: Backstop,
    soc: Option<u8>,
) -> BackstopStep {
    if event.state != ExportOnceState::Pending {
        return BackstopStep::Run(event, None);
    }
    let booked = event.target_soc;
    let floor = match backstop {
        Backstop::Off => return BackstopStep::Run(event, None),
        Backstop::Unknown => {
            let note = format!(
                "The forecast couldn't say what the house needs until the next cheap window, so \
                 the floor stays at {booked}%"
            );
            tracing::info!("Export Once: {id}: {note}");
            return BackstopStep::Run(event, Some(note));
        }
        Backstop::Floor(floor) => floor,
    };
    let target = backstopped_target(booked, Some(floor));
    if target == booked {
        return BackstopStep::Run(event, None);
    }
    if let Some(soc) = soc.filter(|soc| *soc <= target) {
        let note = format!(
            "The battery is at {soc}%, at or below the {target}% the house needs to reach the \
             next cheap window, so the export was skipped"
        );
        tracing::info!("Export Once: {id}: {note}");
        return BackstopStep::Skip(note);
    }
    let note = format!(
        "Floor raised from {booked}% to {target}% to keep the house covered until the next \
         cheap window"
    );
    tracing::info!("Export Once: {id}: {note}");
    update_event(id, move |e| e.target_soc = target).await;
    match load_event(id).await {
        Some(event) => BackstopStep::Run(event, Some(note)),
        None => BackstopStep::Gone,
    }
}

/// Write an event's window into its slot, capturing the slot's previous
/// content first. Runs under the action lock so the Timed Export machine
/// never sees a half-applied slot. Returns false when the inverter refused
/// the change and another attempt is due.
async fn apply_event(state: &Arc<AppState>, id: &str) -> bool {
    // Asked before the action lock is taken: building the forecast is slow.
    let backstop = backstop_at_start(state, id).await;
    apply_event_with(state, id, backstop).await
}

/// [`apply_event`] with the back-stop (issue #407) already worked out.
async fn apply_event_with(state: &Arc<AppState>, id: &str, backstop: Backstop) -> bool {
    let _guard = state.timed_export_action_lock.lock().await;
    let Some(event) = load_event(id).await else {
        return true;
    };
    let soc = state
        .latest_snapshot
        .lock()
        .await
        .as_ref()
        .map(|snapshot| snapshot.soc);
    let (event, backstop_note) = match raise_to_backstop(id, event, backstop, soc).await {
        BackstopStep::Run(event, note) => (event, note),
        BackstopStep::Skip(note) => {
            if let Some(event) = load_event(id).await {
                finish(id, ExportOnceState::Failed, Some(note.clone())).await;
                notify_session_export(state, &event, "Saving Session export did not run", note);
            }
            return true;
        }
        BackstopStep::Gone => return true,
    };
    let Some(window) = event_slot(&event) else {
        let note = "The export's times could not be read".to_string();
        finish(id, ExportOnceState::Failed, Some(note.clone())).await;
        notify_session_export(state, &event, "Saving Session export did not run", note);
        return true;
    };
    match event.state {
        ExportOnceState::Pending => {
            let current = desired_slot_at(state, usize::from(event.slot) - 1).await;
            let now = inverter_now(state).await;
            let restored = restored_by_recent_event(&list_events().await, &event, &current, now);
            let original = ExportOnceOriginal {
                slot: restored.unwrap_or(current),
                schedule_enabled: state.timed_export_config.lock().await.schedule_enabled,
                // Captured when the floor is raised, which happens after the
                // slot is written: a crash between the two owes nothing back.
                reserve: None,
            };
            // Persisted before the slot is touched: a crash mid-apply must
            // still know what to put back.
            update_event(id, move |e| {
                e.state = ExportOnceState::Active;
                e.original = Some(original);
                e.attempts = 1;
            })
            .await;
        }
        ExportOnceState::Active if !event.applied => {
            update_event(id, |e| e.attempts = e.attempts.saturating_add(1)).await;
        }
        _ => return true,
    }
    tracing::info!(
        "Export Once: applying {} to slot {} ({} - {})",
        event.id,
        event.slot,
        event.start,
        event.end
    );
    let (status, body) =
        set_discharge_slot_locked(state.clone(), slot_body(event.slot, &window)).await;
    if status == StatusCode::OK {
        // Where the battery and the export counter stood as the export began,
        // for the figures when it finishes (issue #499).
        let start = state
            .latest_snapshot
            .lock()
            .await
            .as_ref()
            .map(|snapshot| (snapshot.soc, snapshot.today_export_kwh));
        update_event(id, move |e| {
            e.applied = true;
            e.note = None;
            if e.start_soc.is_none() {
                if let Some((soc, export_kwh)) = start {
                    e.start_soc = Some(soc);
                    e.start_export_kwh = Some(export_kwh);
                }
            }
        })
        .await;
        let floor_note = hold_reserve_floor_locked(state, id).await;
        if let Some(note) = &floor_note {
            update_event(id, {
                let note = note.clone();
                move |e| e.note = Some(note)
            })
            .await;
        }
        // The level this booking holds, not whatever the setting says now: it
        // may have been changed since the booking was made.
        let stop_soc = export_stop_soc(
            snapshot_device_type(state).await,
            snapshot_stop_reserve(state).await,
            event.target_soc,
        );
        let mut detail = export_started_detail(&event, stop_soc);
        if let Some(note) = backstop_note {
            detail.push('\n');
            detail.push_str(&note);
        }
        if let Some(note) = floor_note {
            detail.push('\n');
            detail.push_str(&note);
        }
        notify_session_export(state, &event, "Saving Session export started", detail);
    } else {
        let reason = response_error(&body.0);
        tracing::warn!("Export Once: applying {} failed: {reason}", event.id);
        update_event(id, move |e| e.note = Some(reason)).await;
    }
    status == StatusCode::OK
}

/// Put an active event's slot back and finish the event.
///
/// `floor_stop` is the level of a revert [`stop_at_floors`] asked for: when
/// it ends the export as Done, the event's note and the finished message say
/// it stopped there. Written here, under the action lock and only on success, so a
/// Cancel that got the lock first or a revert that fails is never called one.
async fn revert_locked(
    state: &Arc<AppState>,
    id: &str,
    cancelling: bool,
    floor_stop: Option<u8>,
) -> Result<(), String> {
    let Some(event) = load_event(id).await else {
        return Err("No such export".to_string());
    };
    if event.state != ExportOnceState::Active {
        return Ok(());
    }
    let Some(original) = event.original.clone() else {
        let note = "The slot's previous setting was never recorded".to_string();
        finish(id, ExportOnceState::Failed, Some(note.clone())).await;
        notify_session_export(state, &event, "Saving Session export did not run", note);
        return Ok(());
    };
    // Minimum SOC is the booking's to return whatever the user did to the slot.
    // It is attempted first, but a deferral must never hold the slot back: the
    // export has to stop on time. `owed` decides at each finish whether the
    // event stays live for another try.
    let mut owed: Option<String> = match restore_reserve_floor(state, &event).await {
        Ok(()) => None,
        Err(ReserveBlock::Waiting(why)) => Some(why),
        Err(ReserveBlock::Failed(why)) => {
            let attempts = event.reserve_attempts.saturating_add(1);
            if attempts < MAX_RESERVE_RESTORE_ATTEMPTS {
                update_event(id, move |e| e.reserve_attempts = attempts).await;
                Some(why)
            } else {
                let to = original.reserve.unwrap_or(0);
                let note = format!(
                    "Minimum SOC is still at {}%: put it back to {to}% by hand, or the house \
                     will run on the grid below it",
                    event.target_soc
                );
                tracing::warn!("Export Once: gave up putting Minimum SOC back: {note}");
                update_event(id, {
                    let note = note.clone();
                    move |e| {
                        e.reserve_attempts = attempts;
                        if let Some(original) = e.original.as_mut() {
                            original.reserve = None;
                        }
                        e.note = Some(note);
                    }
                })
                .await;
                // Its own message: the slot going back is still to come, and
                // "finished" twice reads as the first problem having cleared.
                notify_session_export(
                    state,
                    &event,
                    "Saving Session export left Minimum SOC raised",
                    note,
                );
                None
            }
        }
    };
    let current = desired_slot_at(state, usize::from(event.slot) - 1).await;
    let at_original = same_content(&current, &original.slot);
    if event.applied && !at_original && !slot_matches_event(&current, &event) {
        // Neither the event's window nor what was there before: the user
        // changed the slot. Leave their setting alone.
        if let Some(defer) = owed.take() {
            // Still live for the reserve: finishing now would drop it.
            return Err(defer);
        }
        // Keep a note the reserve step already left (a value it could not put
        // back), rather than replacing the one thing the user still has to act
        // on with a message about the slot.
        let note = load_event(id)
            .await
            .and_then(|event| event.note)
            .is_none()
            .then(|| {
                "The slot was edited during the export, so it was left as you set it".to_string()
            });
        finish(id, ExportOnceState::Done, note).await;
        return Ok(());
    }
    let schedule_enabled_before = state.timed_export_config.lock().await.schedule_enabled;
    if !at_original {
        tracing::info!(
            "Export Once: restoring slot {} after {}",
            event.slot,
            event.id
        );
        let (status, body) =
            set_discharge_slot_locked(state.clone(), slot_body(event.slot, &original.slot)).await;
        if status != StatusCode::OK {
            let reason = response_error(&body.0);
            tracing::warn!(
                "Export Once: restoring slot {} failed: {reason}",
                event.slot
            );
            update_event(id, {
                let reason = reason.clone();
                move |e| e.note = Some(format!("{RESTORE_FAILED}: {reason}"))
            })
            .await;
            return Err(reason);
        }
    }
    // Restoring an enabled slot re-arms the schedule. Put the master flag
    // back to what it was, unless the user had already stopped export
    // during the event. (If this stop fails and the revert is retried, the
    // user's mid-event stop can no longer be told apart, so the schedule
    // stays as it was before the event — acceptable for that corner.)
    let want_enabled = original.schedule_enabled && schedule_enabled_before;
    let enabled_now = state.timed_export_config.lock().await.schedule_enabled;
    if enabled_now && !want_enabled {
        let (status, body) = set_timed_export_locked(state.clone(), false, None).await;
        if status != StatusCode::OK {
            let reason = response_error(&body.0);
            tracing::warn!(
                "Export Once: stopping export after {} failed: {reason}",
                event.id
            );
            update_event(id, {
                let reason = reason.clone();
                move |e| e.note = Some(format!("{STOP_FAILED}: {reason}"))
            })
            .await;
            return Err(reason);
        }
    }
    // The slot is back and the schedule as it was: a failure an earlier
    // attempt noted is over, as a successful apply clears its own.
    update_event(id, |e| {
        if e.note
            .as_deref()
            .is_some_and(|note| note.starts_with(RESTORE_FAILED) || note.starts_with(STOP_FAILED))
        {
            e.note = None;
        }
    })
    .await;
    if let Some(defer) = owed {
        // The slot is back, so the retry only touches the reserve. A floor
        // stop has ended the export: the revert that finishes it says so.
        if floor_stop.is_some() && event.floor_stopped.is_none() {
            update_event(id, move |e| e.floor_stopped = floor_stop).await;
        }
        return Err(defer);
    }
    if cancelling {
        finish(id, ExportOnceState::Cancelled, None).await;
    } else if event.applied {
        let figures = finished_figures(state, &event).await;
        if figures.is_some() && event.source.starts_with(SESSION_SOURCE_PREFIX) {
            update_event(id, |e| e.figures_reported = true).await;
        }
        // Ended early at its floor on firmware that ignores Minimum SOC (#541).
        let floor_note = floor_stop.or(event.floor_stopped).map(floor_stop_note);
        // Added to a note the reserve step left (a Minimum SOC the user still
        // has to put back, or one they changed), never in place of it.
        let earlier = load_event(id).await.and_then(|event| event.note);
        let note = match (&floor_note, earlier) {
            (Some(floor), Some(earlier)) => Some(format!("{floor}. {earlier}")),
            (floor, _) => floor.clone(),
        };
        finish(id, ExportOnceState::Done, note).await;
        let mut detail = String::new();
        if let Some(floor_note) = floor_note {
            detail.push_str(&floor_note);
            detail.push_str(".\n");
        }
        detail.push_str(&format!("Slot {} is back to how it was.", event.slot));
        if let Some(figures) = figures {
            detail.push('\n');
            detail.push_str(&figures);
        }
        notify_session_export(state, &event, "Saving Session export finished", detail);
    } else {
        let note = event
            .note
            .clone()
            .map(|reason| format!("Could not be applied: {reason}"))
            .unwrap_or_else(|| "Could not be applied".to_string());
        finish(id, ExportOnceState::Failed, Some(note.clone())).await;
        notify_session_export(state, &event, "Saving Session export did not run", note);
    }
    Ok(())
}

/// Drop an applied event whose slot the user has since edited, so the
/// scheduled revert cannot overwrite their change.
/// Returns whether any event was released.
async fn release_edited_events(
    state: &Arc<AppState>,
    now: NaiveDateTime,
    events: &[ExportOnceEvent],
) -> bool {
    let mut released = false;
    for event in events {
        let still_running = event.state == ExportOnceState::Active
            && event.applied
            && event.end_at().is_some_and(|end| end > now);
        if !still_running {
            continue;
        }
        // A booking still owing Minimum SOC stays live: the user's edit is theirs
        // to keep, but the reserve is the booking's to return, and the revert at
        // the window's end does that (and leaves the edited slot alone).
        if holds_floor(event) {
            continue;
        }
        let _guard = state.timed_export_action_lock.lock().await;
        let current = desired_slot_at(state, usize::from(event.slot) - 1).await;
        if !slot_matches_event(&current, event) {
            tracing::info!(
                "Export Once: slot {} was edited during {}; leaving it as set",
                event.slot,
                event.id
            );
            finish(
                &event.id,
                ExportOnceState::Done,
                Some(
                    "The slot was edited during the export, so it was left as you set it"
                        .to_string(),
                ),
            )
            .await;
            released = true;
        }
    }
    released
}

/// Run one pass: apply, revert and expire whatever is due.
pub async fn tick(state: &Arc<AppState>) {
    // A Gateway doesn't pass the discharge slots on to the AIO (issue #428):
    // events wait, as they do while HEM isn't connected.
    let reaches_battery = state
        .latest_snapshot
        .lock()
        .await
        .as_ref()
        .is_some_and(|s| s.device_type.battery_controls_reach_battery());
    if !reaches_battery || *state.connection_state.lock().await != ConnectionState::Connected {
        return;
    }
    // Most households never book an export: do nothing, and read the settings
    // file once, rather than re-reading it for every step below.
    let events = list_events().await;
    if !events.iter().any(|event| event.state.is_live()) {
        return;
    }
    let now = inverter_now(state).await;
    let events = if release_edited_events(state, now, &events).await {
        list_events().await
    } else {
        events
    };
    for action in plan(&events, now) {
        match action {
            PlannedAction::Apply(id) => {
                if backed_off(state, &id, now).await {
                    continue;
                }
                let applied = apply_event(state, &id).await;
                note_attempt(state, &id, now, applied).await;
            }
            PlannedAction::Revert(id) => {
                // A revert that keeps failing must keep being tried (the slot
                // must not be left holding the window), but not every tick:
                // each attempt holds the Timed Export action lock.
                if backed_off(state, &id, now).await {
                    continue;
                }
                let reverted = {
                    let _guard = state.timed_export_action_lock.lock().await;
                    revert_locked(state, &id, false, None).await.is_ok()
                };
                note_attempt(state, &id, now, reverted).await;
            }
            PlannedAction::Expire(id) => {
                let note = "Missed: HEM did not apply this export before its window ended (the app or the inverter connection may have been down)".to_string();
                let event = load_event(&id).await;
                finish(&id, ExportOnceState::Failed, Some(note.clone())).await;
                if let Some(event) = event {
                    notify_session_export(state, &event, "Saving Session export did not run", note);
                }
            }
        }
    }
    confirm_reserve_floors(state).await;
    stop_at_floors(state, now).await;
}

/// Whether `event` is a booking exporting at `now`.
fn exporting_at(event: &ExportOnceEvent, now: NaiveDateTime) -> bool {
    event.state == ExportOnceState::Active
        && event.applied
        && event.start_at().is_some_and(|start| start <= now)
        && event.end_at().is_some_and(|end| end > now)
}

/// Whether a booked export is exporting at `now` (issue #541): HEM's Timed
/// Export floor watch stands aside for it, since it ends itself at its floor.
pub async fn booking_exporting(now: NaiveDateTime) -> bool {
    list_events()
        .await
        .iter()
        .any(|event| booking_still_exporting(event, now))
}

/// Whether `event` is still exporting at `now`: one already ended at its floor
/// stays live only to put Minimum SOC back, so it no longer exports.
fn booking_still_exporting(event: &ExportOnceEvent, now: NaiveDateTime) -> bool {
    exporting_at(event, now) && event.floor_stopped.is_none()
}

/// End a live export at its floor on firmware that ignores Minimum SOC (issue
/// #541), where the raised reserve doesn't hold it and the battery would
/// otherwise export down to the Battery Cutoff. Everywhere else the inverter
/// stops there itself and this does nothing.
async fn stop_at_floors(state: &Arc<AppState>, now: NaiveDateTime) {
    let Some((soc, frame, stop_reserve)) = state
        .latest_snapshot
        .lock()
        .await
        .as_ref()
        .filter(|snapshot| snapshot.ignores_minimum_soc)
        .map(|snapshot| {
            (
                snapshot.soc,
                floor_frame(snapshot),
                snapshot.export_stop_reserve(),
            )
        })
    else {
        return;
    };
    for event in list_events().await {
        if !exporting_at(&event, now) {
            continue;
        }
        let id = event.id.clone();
        let first_seen = event.floor_read_frame.as_deref();
        // Its floor, or Minimum SOC or the cutoff if higher: a booking never
        // lowers Minimum SOC.
        let floor = event.target_soc.max(stop_reserve);
        match floor_watch(first_seen, soc, &frame, floor) {
            FloorWatch::Clear if first_seen.is_some() => {
                update_event(&id, |e| e.floor_read_frame = None).await;
            }
            FloorWatch::Clear | FloorWatch::Keep => {}
            FloorWatch::Seen(seen) => {
                if first_seen != Some(seen.as_str()) {
                    update_event(&id, move |e| e.floor_read_frame = Some(seen)).await;
                }
            }
            FloorWatch::Stop => {
                if backed_off(state, &id, now).await {
                    continue;
                }
                tracing::info!("Export Once: {id}: at its {floor}% floor, ending it");
                #[cfg(test)]
                FLOOR_STOP_AT_LOCK.notify_waiters();
                let stopped = {
                    let _guard = state.timed_export_action_lock.lock().await;
                    revert_locked(state, &id, false, Some(floor)).await.is_ok()
                };
                note_attempt(state, &id, now, stopped).await;
            }
        }
    }
}

/// Whether a booking is inside its window and still owed the floor's upkeep.
fn needs_floor_upkeep(event: &ExportOnceEvent, now: NaiveDateTime) -> bool {
    event.state == ExportOnceState::Active
        && event.applied
        && !event.floor_refused
        && event.start_at().is_some_and(|start| start <= now)
        && event.end_at().is_some_and(|end| end > now)
}

/// Retry the floor for a live booking that could not take it yet: another
/// control owned Minimum SOC at the time, or nothing had been read back. Runs
/// after the plan so a booking this tick applied gets its first chance there.
///
/// Each booking is handled under the action lock, re-read once it is held: the
/// writes take seconds, and a cancel, revert or edit that got in first has
/// already changed what is owed.
async fn confirm_reserve_floors(state: &Arc<AppState>) {
    if !reserve_floor_applies(snapshot_device_type(state).await) {
        return;
    }
    let now = inverter_now(state).await;
    let due: Vec<String> = list_events()
        .await
        .into_iter()
        .filter(|event| needs_floor_upkeep(event, now))
        .map(|event| event.id)
        .collect();
    for id in due {
        let _guard = state.timed_export_action_lock.lock().await;
        let Some(event) = load_event(&id).await else {
            continue;
        };
        if !needs_floor_upkeep(&event, now) {
            continue;
        }
        let holding = event
            .original
            .as_ref()
            .is_some_and(|original| original.reserve.is_some());
        if !holding {
            if let Some(note) = hold_reserve_floor_locked(state, &event.id).await {
                update_event(&event.id, move |e| e.note = Some(note)).await;
            }
            continue;
        }
        // Already holding: put the floor back if something outside HEM lowered
        // it mid-window, the same way the developer-mode guard re-asserts its
        // own. `original.reserve` stays the user's value, and a lowering is
        // undone only while the window runs: the restore leaves a value that
        // was changed by hand.
        if snapshot_reserve(state).await.map(u16::from) >= Some(u16::from(event.target_soc)) {
            continue;
        }
        if crate::inverter::poll::reserve_owned_by_other(state, Some(&event.id)).await {
            continue;
        }
        match write_battery_reserve(
            state,
            u16::from(event.target_soc),
            DischargeControlOwner::TimedExport,
        )
        .await
        {
            Ok(()) => tracing::info!(
                "Export Once: Minimum SOC lowered during {}'s window, raised back to {}%",
                event.id,
                event.target_soc
            ),
            Err(error) => {
                // Like a refused first raise: not retried on every tick, and the
                // page says the floor is no longer held. The user's reserve is
                // still owed back, so `original.reserve` stays.
                tracing::warn!(
                    "Export Once: re-asserting Minimum SOC {}% failed for {}: {error}",
                    event.target_soc,
                    event.id
                );
                let note = format!(
                    "Minimum SOC could not be raised back to {}% after it was lowered",
                    event.target_soc
                );
                update_event(&event.id, move |e| {
                    e.floor_refused = true;
                    e.note = Some(note);
                })
                .await;
            }
        }
    }
}

/// Background loop. Runs as its own task, not inside the poll loop: the
/// slot-save handlers wait for the poll loop to drain their writes, so
/// calling them from the poll loop would wait on itself.
pub async fn run_export_once_loop(state: Arc<AppState>) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(TICK_SECS));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        tick(&state).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(value: &str) -> NaiveDateTime {
        parse_local(value).expect("test instant")
    }

    fn event(id: &str, slot: u8, start: &str, end: &str) -> ExportOnceEvent {
        ExportOnceEvent {
            id: id.to_string(),
            slot,
            start: start.to_string(),
            end: end.to_string(),
            target_soc: 20,
            source: SOURCE_MANUAL.to_string(),
            state: ExportOnceState::Pending,
            original: None,
            applied: false,
            attempts: 0,
            floor_refused: false,
            reserve_attempts: 0,
            note: None,
            start_soc: None,
            start_export_kwh: None,
            figures_reported: false,
            floor_read_frame: None,
            floor_stopped: None,
        }
    }

    fn active(id: &str, slot: u8, start: &str, end: &str, applied: bool) -> ExportOnceEvent {
        ExportOnceEvent {
            state: ExportOnceState::Active,
            original: Some(ExportOnceOriginal {
                slot: ScheduleSlot {
                    enabled: false,
                    start_hour: 0,
                    start_minute: 0,
                    end_hour: 0,
                    end_minute: 0,
                    target_soc: 4,
                },
                schedule_enabled: false,
                reserve: None,
            }),
            applied,
            ..event(id, slot, start, end)
        }
    }

    fn request(slot: u8, date: &str, start: &str, end: &str, soc: u8) -> NewEventRequest {
        NewEventRequest {
            slot,
            date: date.to_string(),
            start: start.to_string(),
            end: end.to_string(),
            target_soc: soc,
        }
    }

    const NOW: &str = "2026-10-17 12:00";

    // ---- planner ----

    #[test]
    fn pending_event_far_in_the_future_is_left_alone() {
        let events = [event("a", 1, "2026-10-17 18:00", "2026-10-17 19:00")];
        assert!(plan(&events, at(NOW)).is_empty());
    }

    #[test]
    fn pending_event_is_applied_once_inside_the_lead() {
        let events = [event("a", 1, "2026-10-17 18:00", "2026-10-17 19:00")];
        assert!(plan(&events, at("2026-10-17 17:49")).is_empty());
        assert_eq!(
            plan(&events, at("2026-10-17 17:50")),
            vec![PlannedAction::Apply("a".to_string())]
        );
    }

    #[test]
    fn pending_event_already_in_its_window_is_applied() {
        let events = [event("a", 1, "2026-10-17 18:00", "2026-10-17 19:00")];
        assert_eq!(
            plan(&events, at("2026-10-17 18:30")),
            vec![PlannedAction::Apply("a".to_string())]
        );
    }

    #[test]
    fn pending_event_that_ended_unapplied_expires() {
        let events = [event("a", 1, "2026-10-17 18:00", "2026-10-17 19:00")];
        assert_eq!(
            plan(&events, at("2026-10-17 19:00")),
            vec![PlannedAction::Expire("a".to_string())]
        );
    }

    #[test]
    fn applied_active_event_waits_until_its_end_then_reverts() {
        let events = [active("a", 1, "2026-10-17 18:00", "2026-10-17 19:00", true)];
        assert!(plan(&events, at("2026-10-17 18:59")).is_empty());
        assert_eq!(
            plan(&events, at("2026-10-17 19:00")),
            vec![PlannedAction::Revert("a".to_string())]
        );
    }

    #[test]
    fn active_event_whose_apply_failed_is_retried_inside_its_window() {
        let mut ev = active("a", 1, "2026-10-17 18:00", "2026-10-17 19:00", false);
        ev.attempts = 1;
        assert_eq!(
            plan(&[ev], at("2026-10-17 18:10")),
            vec![PlannedAction::Apply("a".to_string())]
        );
    }

    #[test]
    fn active_event_that_never_applied_gives_up_after_the_attempt_limit() {
        let mut ev = active("a", 1, "2026-10-17 18:00", "2026-10-17 19:00", false);
        ev.attempts = MAX_APPLY_ATTEMPTS;
        assert_eq!(
            plan(&[ev], at("2026-10-17 18:10")),
            vec![PlannedAction::Revert("a".to_string())]
        );
    }

    #[test]
    fn active_event_past_its_end_reverts_even_if_it_never_applied() {
        let ev = active("a", 1, "2026-10-17 18:00", "2026-10-17 19:00", false);
        assert_eq!(
            plan(&[ev], at("2026-10-17 19:05")),
            vec![PlannedAction::Revert("a".to_string())]
        );
    }

    #[test]
    fn finished_events_are_ignored() {
        for state in [
            ExportOnceState::Done,
            ExportOnceState::Cancelled,
            ExportOnceState::Failed,
        ] {
            let mut ev = event("a", 1, "2026-10-17 11:00", "2026-10-17 13:00");
            ev.state = state;
            assert!(plan(&[ev], at(NOW)).is_empty(), "{state:?}");
        }
    }

    #[test]
    fn a_pending_event_waits_for_the_active_event_on_its_slot() {
        let events = [
            active("a", 1, "2026-10-17 18:00", "2026-10-17 19:00", true),
            event("b", 1, "2026-10-17 19:00", "2026-10-17 20:00"),
        ];
        assert!(plan(&events, at("2026-10-17 18:55")).is_empty());
        // Back to back: A reverts first; B applies on a later tick.
        assert_eq!(
            plan(&events, at("2026-10-17 19:00")),
            vec![PlannedAction::Revert("a".to_string())]
        );
    }

    #[test]
    fn events_on_different_slots_are_planned_independently() {
        let events = [
            active("a", 1, "2026-10-17 18:00", "2026-10-17 19:00", true),
            event("b", 2, "2026-10-17 18:00", "2026-10-17 19:00"),
        ];
        assert_eq!(
            plan(&events, at("2026-10-17 18:00")),
            vec![PlannedAction::Apply("b".to_string())]
        );
    }

    #[test]
    fn an_unparseable_event_is_expired_not_applied() {
        let ev = event("a", 1, "garbage", "2026-10-17 19:00");
        assert_eq!(
            plan(&[ev], at(NOW)),
            vec![PlannedAction::Expire("a".to_string())]
        );
    }

    // ---- validation ----

    fn build(
        req: &NewEventRequest,
        existing: &[ExportOnceEvent],
    ) -> Result<ExportOnceEvent, String> {
        validate_new(req, existing, at(NOW), 2, SOURCE_MANUAL, "new".to_string())
    }

    #[test]
    fn a_valid_booking_becomes_a_pending_event() {
        let ev = build(&request(2, "2026-10-17", "18:00", "19:00", 25), &[]).unwrap();
        assert_eq!(ev.id, "new");
        assert_eq!(ev.slot, 2);
        assert_eq!(ev.start, "2026-10-17 18:00");
        assert_eq!(ev.end, "2026-10-17 19:00");
        assert_eq!(ev.target_soc, 25);
        assert_eq!(ev.source, SOURCE_MANUAL);
        assert_eq!(ev.state, ExportOnceState::Pending);
        assert!(!ev.applied);
        assert!(ev.original.is_none());
    }

    #[test]
    fn a_booking_must_name_a_slot_the_model_has() {
        assert!(build(&request(0, "2026-10-17", "18:00", "19:00", 25), &[]).is_err());
        assert!(build(&request(3, "2026-10-17", "18:00", "19:00", 25), &[]).is_err());
    }

    #[test]
    fn a_booking_must_end_after_it_starts() {
        assert!(build(&request(1, "2026-10-17", "19:00", "19:00", 25), &[]).is_err());
        assert!(build(&request(1, "2026-10-17", "19:00", "18:00", 25), &[]).is_err());
    }

    #[test]
    fn a_booking_that_has_already_ended_is_rejected() {
        assert!(build(&request(1, "2026-10-17", "10:00", "11:00", 25), &[]).is_err());
        assert!(build(&request(1, "2026-10-16", "18:00", "19:00", 25), &[]).is_err());
    }

    #[test]
    fn a_booking_that_is_under_way_is_accepted() {
        assert!(build(&request(1, "2026-10-17", "11:30", "13:00", 25), &[]).is_ok());
    }

    #[test]
    fn a_booking_too_far_ahead_is_rejected() {
        assert!(build(&request(1, "2026-10-31", "18:00", "19:00", 25), &[]).is_ok());
        assert!(build(&request(1, "2026-11-01", "18:00", "19:00", 25), &[]).is_err());
    }

    #[test]
    fn the_discharge_floor_must_be_in_range() {
        assert!(build(&request(1, "2026-10-17", "18:00", "19:00", 3), &[]).is_err());
        assert!(build(&request(1, "2026-10-17", "18:00", "19:00", 100), &[]).is_err());
        assert!(build(&request(1, "2026-10-17", "18:00", "19:00", 4), &[]).is_ok());
        assert!(build(&request(1, "2026-10-17", "18:00", "19:00", 99), &[]).is_ok());
    }

    #[test]
    fn malformed_dates_and_times_are_rejected() {
        assert!(build(&request(1, "17/10/2026", "18:00", "19:00", 25), &[]).is_err());
        assert!(build(&request(1, "2026-10-17", "6pm", "19:00", 25), &[]).is_err());
        assert!(build(&request(1, "2026-10-17", "18:00", "25:00", 25), &[]).is_err());
    }

    #[test]
    fn overlapping_a_live_event_on_the_same_slot_is_rejected() {
        let existing = [event("a", 1, "2026-10-17 18:00", "2026-10-17 19:00")];
        assert!(build(&request(1, "2026-10-17", "18:30", "19:30", 25), &existing).is_err());
        assert!(build(&request(1, "2026-10-17", "17:00", "18:01", 25), &existing).is_err());
    }

    #[test]
    fn touching_or_other_slot_events_do_not_conflict() {
        let existing = [event("a", 1, "2026-10-17 18:00", "2026-10-17 19:00")];
        assert!(build(&request(1, "2026-10-17", "19:00", "20:00", 25), &existing).is_ok());
        assert!(build(&request(2, "2026-10-17", "18:30", "19:30", 25), &existing).is_ok());
    }

    #[test]
    fn finished_events_do_not_block_a_rebooking() {
        let mut done = event("a", 1, "2026-10-17 18:00", "2026-10-17 19:00");
        done.state = ExportOnceState::Done;
        assert!(build(&request(1, "2026-10-17", "18:00", "19:00", 25), &[done]).is_ok());
    }

    // ---- user-edit detection ----

    fn slot(h1: u8, m1: u8, h2: u8, m2: u8, enabled: bool) -> ScheduleSlot {
        ScheduleSlot {
            enabled,
            start_hour: h1,
            start_minute: m1,
            end_hour: h2,
            end_minute: m2,
            target_soc: 20,
        }
    }

    #[test]
    fn a_slot_holding_the_event_window_matches() {
        let ev = event("a", 1, "2026-10-17 18:00", "2026-10-17 19:30");
        assert!(slot_matches_event(&slot(18, 0, 19, 30, true), &ev));
    }

    #[test]
    fn an_edited_or_disabled_slot_no_longer_matches() {
        let ev = event("a", 1, "2026-10-17 18:00", "2026-10-17 19:30");
        assert!(!slot_matches_event(&slot(18, 0, 20, 0, true), &ev));
        assert!(!slot_matches_event(&slot(17, 0, 19, 30, true), &ev));
        assert!(!slot_matches_event(&slot(18, 0, 19, 30, false), &ev));
    }

    // ---- executor (real slot-save / stop handlers, write queue acked) ----

    use crate::inverter::encoder::WriteOutcome;
    use crate::inverter::model::{DeviceType, InverterSnapshot};
    use crate::test_util::with_isolated_config_dir_async;

    fn sched(h1: u8, m1: u8, h2: u8, m2: u8, soc: u8) -> ScheduleSlot {
        ScheduleSlot {
            enabled: true,
            start_hour: h1,
            start_minute: m1,
            end_hour: h2,
            end_minute: m2,
            target_soc: soc,
        }
    }

    async fn make_state() -> Arc<AppState> {
        let state = Arc::new(AppState::new());
        let snapshot = InverterSnapshot {
            device_type: DeviceType::Gen3Hybrid,
            inverter_serial: "HEM-TEST-001".to_string(),
            inverter_time: "2026-10-17 12:00:00".to_string(),
            ..Default::default()
        };
        *state.latest_snapshot.lock().await = Some(snapshot);
        *state.connection_state.lock().await = crate::inverter::poll::ConnectionState::Connected;
        state
    }

    async fn set_clock(state: &Arc<AppState>, local: &str) {
        let mut snapshot = state.latest_snapshot.lock().await;
        snapshot.as_mut().unwrap().inverter_time = format!("{local}:00");
    }

    /// Seed the user's desired Timed Export schedule (mirror + disk).
    async fn seed_schedule(state: &Arc<AppState>, enabled: bool, slots: Vec<ScheduleSlot>) {
        {
            let mut config = state.timed_export_config.lock().await;
            config.schedule_enabled = enabled;
            config.slots = slots.clone();
        }
        crate::settings::Settings::update(|s| {
            s.timed_export_schedule_enabled = enabled;
            s.timed_export_slots = slots;
        })
        .unwrap();
    }

    fn store(events: Vec<ExportOnceEvent>) {
        crate::settings::Settings::update(|s| s.export_once_events = events).unwrap();
    }

    fn stored(id: &str) -> ExportOnceEvent {
        crate::settings::Settings::load()
            .export_once_events
            .into_iter()
            .find(|e| e.id == id)
            .expect("event stored")
    }

    /// Run `fut` to completion while acking every completion-backed write
    /// batch with `outcome` — standing in for the poll loop.
    async fn drive<F>(state: &Arc<AppState>, fut: F, outcome: WriteOutcome) -> F::Output
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let handle = tokio::spawn(fut);
        while !handle.is_finished() {
            {
                let mut pending = state.pending_writes.lock().await;
                for batch in pending.iter_mut() {
                    if let Some(tx) = batch.completion.take() {
                        let _ = tx.send(outcome.clone());
                    }
                }
            }
            tokio::task::yield_now().await;
        }
        handle.await.unwrap()
    }

    async fn run_tick(state: &Arc<AppState>) {
        let s = state.clone();
        drive(state, async move { tick(&s).await }, WriteOutcome::Ok).await;
    }

    async fn desired_slot(state: &Arc<AppState>, index: usize) -> ScheduleSlot {
        state.timed_export_config.lock().await.slots[index].clone()
    }

    #[tokio::test]
    async fn tick_applies_the_event_into_the_chosen_slot_and_captures_the_original() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            seed_schedule(
                &state,
                true,
                vec![sched(6, 0, 7, 0, 40), sched(22, 0, 23, 0, 30)],
            )
            .await;
            store(vec![event("e1", 2, "2026-10-17 18:00", "2026-10-17 19:00")]);

            set_clock(&state, "2026-10-17 12:00").await;
            run_tick(&state).await;
            assert_eq!(stored("e1").state, ExportOnceState::Pending, "too early");

            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;

            let ev = stored("e1");
            assert_eq!(ev.state, ExportOnceState::Active);
            assert!(ev.applied);
            let original = ev.original.expect("original captured");
            assert!(original.schedule_enabled);
            assert_eq!(original.slot.start_hour, 22);
            assert_eq!(original.slot.target_soc, 30);

            let slot = desired_slot(&state, 1).await;
            assert!(slot_matches_event(&slot, &stored("e1")));
            assert_eq!(slot.target_soc, 20);
            // The other slot is untouched.
            assert_eq!(desired_slot(&state, 0).await.start_hour, 6);
        })
        .await;
    }

    // ---- The back-stop floor (issue #407) ----

    #[test]
    fn the_back_stop_only_ever_raises_the_booked_floor() {
        assert_eq!(backstopped_target(20, Some(47.2)), 48);
        assert_eq!(backstopped_target(20, Some(47.0)), 47);
        assert_eq!(backstopped_target(60, Some(47.2)), 60, "never lowered");
        assert_eq!(backstopped_target(20, Some(100.0)), 99, "a slot holds 99");
        assert_eq!(backstopped_target(20, None), 20);
        assert_eq!(backstopped_target(20, Some(f64::NAN)), 20);
        assert_eq!(backstopped_target(20, Some(-5.0)), 20);
    }

    /// Start `e1` (booked at 20%, battery at `soc`%) with the given back-stop
    /// and return it as stored, with the slot it left and whether it applied.
    async fn start_with_backstop(
        backstop: Backstop,
        soc: u8,
    ) -> (ExportOnceEvent, ScheduleSlot, Arc<AppState>) {
        let state = make_state().await;
        state.latest_snapshot.lock().await.as_mut().unwrap().soc = soc;
        seed_schedule(
            &state,
            true,
            vec![sched(6, 0, 7, 0, 40), sched(22, 0, 23, 0, 30)],
        )
        .await;
        store(vec![event("e1", 2, "2026-10-17 18:00", "2026-10-17 19:00")]);
        set_clock(&state, "2026-10-17 17:55").await;
        let s = state.clone();
        drive(
            &state,
            async move { apply_event_with(&s, "e1", backstop).await },
            WriteOutcome::Ok,
        )
        .await;
        (stored("e1"), desired_slot(&state, 1).await, state)
    }

    #[tokio::test]
    async fn a_starting_export_is_raised_to_the_back_stop() {
        with_isolated_config_dir_async(|| async {
            let (ev, slot, _) = start_with_backstop(Backstop::Floor(47.2), 90).await;
            assert_eq!(ev.state, ExportOnceState::Active);
            assert!(ev.applied);
            assert_eq!(ev.target_soc, 48, "the stored floor is the one in force");
            assert_eq!(slot.target_soc, 48);
            assert!(slot_matches_event(&slot, &ev));
        })
        .await;
    }

    #[tokio::test]
    async fn a_back_stop_below_the_booked_floor_changes_nothing() {
        with_isolated_config_dir_async(|| async {
            let (ev, slot, _) = start_with_backstop(Backstop::Floor(12.0), 90).await;
            assert_eq!(ev.state, ExportOnceState::Active);
            assert_eq!(ev.target_soc, 20);
            assert_eq!(slot.target_soc, 20);
        })
        .await;
    }

    #[tokio::test]
    async fn without_a_forecast_the_booked_floor_stands_and_the_export_still_starts() {
        with_isolated_config_dir_async(|| async {
            let (ev, slot, _) = start_with_backstop(Backstop::Unknown, 90).await;
            assert_eq!(ev.state, ExportOnceState::Active);
            assert!(ev.applied);
            assert_eq!(ev.target_soc, 20);
            assert_eq!(slot.target_soc, 20);
        })
        .await;
    }

    #[tokio::test]
    async fn without_an_import_tariff_the_back_stop_is_off() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            store(vec![event("e1", 2, "2026-10-17 18:00", "2026-10-17 19:00")]);
            set_clock(&state, "2026-10-17 17:55").await;
            assert!(Settings::load().import_tariff_config.is_none());
            assert_eq!(backstop_at_start(&state, "e1").await, Backstop::Off);
        })
        .await;
    }

    #[tokio::test]
    async fn a_full_battery_back_stop_holds_the_floor_at_99() {
        with_isolated_config_dir_async(|| async {
            let (ev, slot, _) = start_with_backstop(Backstop::Floor(100.0), 100).await;
            // At 100% the battery is not below 99, so the export runs to it.
            assert_eq!(ev.target_soc, 99);
            assert_eq!(slot.target_soc, 99);
        })
        .await;
    }

    #[tokio::test]
    async fn an_export_is_skipped_when_the_battery_is_already_at_the_back_stop() {
        // Raising Minimum SOC above the battery's own level would only keep
        // the house on the grid, so the export doesn't run.
        with_isolated_config_dir_async(|| async {
            for soc in [55, 70] {
                let (ev, slot, state) = start_with_backstop(Backstop::Floor(70.0), soc).await;
                assert_eq!(ev.state, ExportOnceState::Failed, "soc {soc}");
                assert!(!ev.applied);
                assert_eq!(ev.target_soc, 20, "the booked floor is left as booked");
                let note = ev.note.expect("says why");
                assert!(note.contains("skipped") && note.contains("70%"), "{note}");
                // Nothing was written: the slot is as it was.
                assert_eq!(slot.start_hour, 22);
                assert_eq!(slot.target_soc, 30);
                assert!(state.pending_writes.lock().await.is_empty());
            }
        })
        .await;
    }

    #[tokio::test]
    async fn an_export_starts_when_the_battery_is_one_point_above_the_back_stop() {
        with_isolated_config_dir_async(|| async {
            let (ev, slot, _) = start_with_backstop(Backstop::Floor(70.0), 71).await;
            assert_eq!(ev.state, ExportOnceState::Active);
            assert_eq!(ev.target_soc, 70);
            assert_eq!(slot.target_soc, 70);
        })
        .await;
    }

    #[tokio::test]
    async fn a_booked_floor_above_the_battery_is_not_the_back_stops_to_skip() {
        // The user's own floor is theirs: only a back-stop-driven raise skips.
        with_isolated_config_dir_async(|| async {
            let (ev, _, _) = start_with_backstop(Backstop::Floor(10.0), 15).await;
            assert_eq!(ev.state, ExportOnceState::Active);
            assert_eq!(ev.target_soc, 20);
        })
        .await;
    }

    #[tokio::test]
    async fn a_retry_keeps_the_floor_the_export_started_with() {
        // A failed first write leaves the event Active and unapplied; the
        // retry must not recompute, even with a different back-stop.
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            seed_schedule(
                &state,
                true,
                vec![sched(6, 0, 7, 0, 40), sched(22, 0, 23, 0, 30)],
            )
            .await;
            let mut ev = event("e1", 2, "2026-10-17 18:00", "2026-10-17 19:00");
            ev.state = ExportOnceState::Active;
            ev.target_soc = 33;
            store(vec![ev]);
            set_clock(&state, "2026-10-17 17:55").await;
            let s = state.clone();
            drive(
                &state,
                async move { apply_event_with(&s, "e1", Backstop::Floor(80.0)).await },
                WriteOutcome::Ok,
            )
            .await;
            assert_eq!(stored("e1").target_soc, 33);
        })
        .await;
    }

    // ---- Minimum SOC floor, end to end (issue #446) ----

    async fn reserve_state(device: DeviceType, reserve: u8) -> Arc<AppState> {
        let state = Arc::new(AppState::new());
        let snapshot = InverterSnapshot {
            device_type: device,
            inverter_serial: "HEM-TEST-002".to_string(),
            inverter_time: "2026-10-17 12:00:00".to_string(),
            battery_reserve: reserve,
            ..Default::default()
        };
        *state.latest_snapshot.lock().await = Some(snapshot);
        *state.connection_state.lock().await = crate::inverter::poll::ConnectionState::Connected;
        state
    }

    /// Stand in for the poll loop reading back a reserve the inverter accepted.
    async fn read_back_reserve(state: &Arc<AppState>, reserve: u8) {
        if let Some(snapshot) = state.latest_snapshot.lock().await.as_mut() {
            snapshot.battery_reserve = reserve;
        }
    }

    /// Registers queued for the poll loop, in order.
    async fn queued_writes(state: &Arc<AppState>) -> Vec<(u16, u16)> {
        state
            .pending_writes
            .lock()
            .await
            .iter()
            .flat_map(|batch| batch.writes.iter().map(|w| (w.address, w.value)))
            .collect()
    }

    async fn reserve_written(state: &Arc<AppState>, reserve: u16) -> bool {
        queued_writes(state)
            .await
            .contains(&(crate::modbus::registers::HR_BATTERY_SOC_RESERVE, reserve))
    }

    #[tokio::test]
    async fn the_floor_is_held_in_minimum_soc_where_the_model_has_no_per_slot_register() {
        with_isolated_config_dir_async(|| async {
            let state = reserve_state(DeviceType::ACCoupled, 4).await;
            seed_schedule(&state, false, vec![]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);

            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;

            let ev = stored("e1");
            assert_eq!(ev.state, ExportOnceState::Active);
            assert_eq!(
                ev.original.expect("original captured").reserve,
                Some(4),
                "the reserve the user had is remembered"
            );
            assert!(
                reserve_written(&state, 20).await,
                "Minimum SOC raised to the booked floor: {:?}",
                queued_writes(&state).await
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_per_slot_floor_model_leaves_minimum_soc_alone() {
        with_isolated_config_dir_async(|| async {
            let state = reserve_state(DeviceType::Gen3Hybrid, 4).await;
            seed_schedule(&state, false, vec![]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);

            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;

            assert_eq!(stored("e1").original.expect("original").reserve, None);
            assert!(
                !reserve_written(&state, 20).await,
                "the per-slot register carries the floor on this model: {:?}",
                queued_writes(&state).await
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_floor_the_battery_already_stops_at_is_left_alone() {
        with_isolated_config_dir_async(|| async {
            // Minimum SOC is already 40%: the booking never lowers it.
            let state = reserve_state(DeviceType::ACCoupled, 40).await;
            seed_schedule(&state, false, vec![]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);

            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;

            assert_eq!(stored("e1").original.expect("original").reserve, None);
            assert!(!reserve_written(&state, 20).await);
        })
        .await;
    }

    #[tokio::test]
    async fn the_reserve_is_put_back_when_the_window_ends() {
        with_isolated_config_dir_async(|| async {
            let state = reserve_state(DeviceType::ACCoupled, 4).await;
            seed_schedule(&state, false, vec![]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);

            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;
            read_back_reserve(&state, 20).await;

            set_clock(&state, "2026-10-17 19:01").await;
            run_tick(&state).await;

            assert_eq!(stored("e1").state, ExportOnceState::Done);
            assert!(
                reserve_written(&state, 4).await,
                "Minimum SOC back to the user's 4%: {:?}",
                queued_writes(&state).await
            );
        })
        .await;
    }

    #[tokio::test]
    async fn the_floor_waits_for_a_pause_that_owns_the_reserve() {
        with_isolated_config_dir_async(|| async {
            use crate::inverter::state_machines::TemperatureLimiterState;
            let state = reserve_state(DeviceType::ACCoupled, 100).await;
            *state.temperature_limiter_state.lock().await = TemperatureLimiterState::Paused;
            seed_schedule(&state, false, vec![]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);

            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;
            assert_eq!(
                stored("e1").original.expect("original").reserve,
                None,
                "a 100% pause is never recorded as the user's reserve"
            );

            // The pause releases and the user's value is read back.
            *state.temperature_limiter_state.lock().await = TemperatureLimiterState::Idle;
            read_back_reserve(&state, 4).await;
            set_clock(&state, "2026-10-17 18:05").await;
            run_tick(&state).await;

            assert_eq!(stored("e1").original.expect("original").reserve, Some(4));
            assert!(reserve_written(&state, 20).await);
        })
        .await;
    }

    #[tokio::test]
    async fn a_reserve_the_user_changed_is_left_as_they_set_it() {
        with_isolated_config_dir_async(|| async {
            let state = reserve_state(DeviceType::ACCoupled, 4).await;
            seed_schedule(&state, false, vec![]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);

            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;
            // The user raises Minimum SOC by hand mid-window.
            read_back_reserve(&state, 55).await;

            set_clock(&state, "2026-10-17 19:01").await;
            run_tick(&state).await;

            let ev = stored("e1");
            assert_eq!(ev.state, ExportOnceState::Done);
            assert!(!reserve_written(&state, 4).await, "their 55% stands");
            let note = ev.note.unwrap_or_default();
            assert!(
                note.contains("changed during the export"),
                "the page says why it was left: {note}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_floor_something_else_lowered_is_raised_back_mid_window() {
        with_isolated_config_dir_async(|| async {
            let state = reserve_state(DeviceType::ACCoupled, 4).await;
            seed_schedule(&state, false, vec![]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);

            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;
            read_back_reserve(&state, 20).await;

            // Something outside HEM drops Minimum SOC mid-window.
            read_back_reserve(&state, 4).await;
            set_clock(&state, "2026-10-17 18:30").await;
            run_tick(&state).await;

            assert!(
                reserve_written(&state, 20).await,
                "the floor is raised back: {:?}",
                queued_writes(&state).await
            );
            assert_eq!(
                stored("e1").original.expect("original").reserve,
                Some(4),
                "and the user's value is still what goes back"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_reserve_still_held_by_a_pause_is_put_back_once_it_releases() {
        with_isolated_config_dir_async(|| async {
            use crate::inverter::state_machines::LoadLimiterState;
            let state = reserve_state(DeviceType::ACCoupled, 4).await;
            seed_schedule(&state, false, vec![]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);

            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;
            read_back_reserve(&state, 20).await;

            // The load limiter is pausing (it holds 100%) as the window ends.
            *state.load_limiter_state.lock().await = LoadLimiterState::Paused;
            set_clock(&state, "2026-10-17 19:01").await;
            run_tick(&state).await;
            let waiting = stored("e1");
            assert_eq!(
                waiting.state,
                ExportOnceState::Active,
                "the booking waits rather than lowering the pause"
            );
            assert_eq!(
                waiting.reserve_attempts, 0,
                "waiting for the pause is not a failed attempt"
            );
            assert!(!reserve_written(&state, 4).await);

            // Pause released, reserve back to the floor the booking held.
            *state.load_limiter_state.lock().await = LoadLimiterState::Idle;
            set_clock(&state, "2026-10-17 19:05").await;
            run_tick(&state).await;

            assert_eq!(stored("e1").state, ExportOnceState::Done);
            assert!(reserve_written(&state, 4).await);
        })
        .await;
    }

    /// Issue #428: a Gateway keeps its own copy of the discharge slots and
    /// doesn't pass writes to the AIO. A booked export (including a Saving
    /// Session's) waits rather than arming a slot that would never export.
    #[tokio::test]
    async fn tick_leaves_events_alone_on_a_gateway() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            state
                .latest_snapshot
                .lock()
                .await
                .as_mut()
                .unwrap()
                .device_type = DeviceType::Gateway;
            seed_schedule(&state, false, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);

            set_clock(&state, "2026-10-17 18:05").await;
            run_tick(&state).await;

            let ev = stored("e1");
            assert_eq!(ev.state, ExportOnceState::Pending);
            assert!(!ev.applied);
            assert_eq!(ev.attempts, 0);
            assert!(state.pending_writes.lock().await.is_empty());
            assert_eq!(desired_slot(&state, 0).await.start_hour, 22);
        })
        .await;
    }

    #[tokio::test]
    async fn tick_restores_the_original_slot_when_the_event_ends() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            seed_schedule(
                &state,
                true,
                vec![sched(6, 0, 7, 0, 40), sched(22, 0, 23, 0, 30)],
            )
            .await;
            store(vec![event("e1", 2, "2026-10-17 18:00", "2026-10-17 19:00")]);
            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;

            set_clock(&state, "2026-10-17 18:30").await;
            run_tick(&state).await;
            assert_eq!(stored("e1").state, ExportOnceState::Active, "still running");

            set_clock(&state, "2026-10-17 19:00").await;
            run_tick(&state).await;

            assert_eq!(stored("e1").state, ExportOnceState::Done);
            let slot = desired_slot(&state, 1).await;
            assert!(slot.enabled);
            assert_eq!(
                (slot.start_hour, slot.end_hour, slot.target_soc),
                (22, 23, 30)
            );
            assert!(state.timed_export_config.lock().await.schedule_enabled);
            let on_disk = crate::settings::Settings::load();
            assert_eq!(on_disk.timed_export_slots[1].start_hour, 22);
        })
        .await;
    }

    #[tokio::test]
    async fn reverting_clears_the_slot_and_stops_export_when_nothing_was_there_before() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            seed_schedule(&state, false, vec![]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);
            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;
            assert!(state.timed_export_config.lock().await.schedule_enabled);

            set_clock(&state, "2026-10-17 19:01").await;
            run_tick(&state).await;

            assert_eq!(stored("e1").state, ExportOnceState::Done);
            let config = state.timed_export_config.lock().await.clone();
            assert!(!config.schedule_enabled, "export must not repeat tomorrow");
            assert!(
                !config.slots.iter().any(ScheduleSlot::is_configured),
                "the event window must not be left in the slot"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn reverting_stops_export_when_the_schedule_was_off_but_the_slot_was_set() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            seed_schedule(&state, false, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);
            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;
            set_clock(&state, "2026-10-17 19:01").await;
            run_tick(&state).await;

            assert_eq!(stored("e1").state, ExportOnceState::Done);
            let config = state.timed_export_config.lock().await.clone();
            assert!(!config.schedule_enabled);
            assert_eq!(config.slots[0].start_hour, 22, "their saved slot is back");
        })
        .await;
    }

    #[tokio::test]
    async fn a_user_edit_of_the_slot_during_the_event_wins() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            seed_schedule(&state, true, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);
            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;

            // The user saves the same slot from the Control page.
            let s = state.clone();
            let (status, _) = drive(
                &state,
                async move {
                    crate::server::api::set_discharge_slot(
                        axum::extract::State(s),
                        axum::response::Json(serde_json::json!({
                            "slot": 1, "enabled": true,
                            "start_hour": 20, "start_minute": 0,
                            "end_hour": 21, "end_minute": 0, "target_soc": 50
                        })),
                    )
                    .await
                },
                WriteOutcome::Ok,
            )
            .await;
            assert_eq!(status, axum::http::StatusCode::OK);

            set_clock(&state, "2026-10-17 18:10").await;
            run_tick(&state).await;
            assert_eq!(stored("e1").state, ExportOnceState::Done);
            assert!(stored("e1").note.is_some());

            // And the end of the original window must not undo their edit.
            set_clock(&state, "2026-10-17 19:05").await;
            run_tick(&state).await;
            let slot = desired_slot(&state, 0).await;
            assert_eq!(
                (slot.start_hour, slot.end_hour, slot.target_soc),
                (20, 21, 50)
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_rejected_apply_is_retried_then_gives_up_and_restores_the_slot() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            seed_schedule(&state, true, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);

            for attempt in 1..=MAX_APPLY_ATTEMPTS {
                // Attempts are spaced a minute apart across the lead window.
                set_clock(
                    &state,
                    &format!("2026-10-17 17:{:02}", 49 + u32::from(attempt)),
                )
                .await;
                let s = state.clone();
                drive(
                    &state,
                    async move { tick(&s).await },
                    WriteOutcome::Failed {
                        address: 56,
                        value: 0,
                        error: "boom".to_string(),
                    },
                )
                .await;
                let ev = stored("e1");
                assert_eq!(ev.state, ExportOnceState::Active);
                assert!(!ev.applied);
                assert_eq!(ev.attempts, attempt);
            }

            // Out of attempts: a minute after the last try, the next pass
            // reverts and reports failure.
            set_clock(&state, "2026-10-17 17:56").await;
            run_tick(&state).await;
            let ev = stored("e1");
            assert_eq!(ev.state, ExportOnceState::Failed);
            assert!(ev.note.is_some());
            let slot = desired_slot(&state, 0).await;
            assert_eq!((slot.start_hour, slot.end_hour), (22, 23));
        })
        .await;
    }

    /// Like `drive`, but also counts the write batches the poll loop would have
    /// had to send, so a test can tell an attempt from a skipped one.
    async fn drive_counting<F>(
        state: &Arc<AppState>,
        fut: F,
        outcome: WriteOutcome,
    ) -> (F::Output, usize)
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let handle = tokio::spawn(fut);
        let mut batches = 0;
        while !handle.is_finished() {
            {
                let mut pending = state.pending_writes.lock().await;
                for batch in pending.iter_mut() {
                    if let Some(tx) = batch.completion.take() {
                        batches += 1;
                        let _ = tx.send(outcome.clone());
                    }
                }
            }
            tokio::task::yield_now().await;
        }
        (handle.await.unwrap(), batches)
    }

    fn failing() -> WriteOutcome {
        WriteOutcome::Failed {
            address: 56,
            value: 0,
            error: "dongle busy".to_string(),
        }
    }

    #[tokio::test]
    async fn a_rejected_apply_is_not_retried_again_within_the_minute() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            seed_schedule(&state, true, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);

            set_clock(&state, "2026-10-17 17:50").await;
            let s = state.clone();
            let (_, first) = drive_counting(&state, async move { tick(&s).await }, failing()).await;
            assert!(first > 0, "the first attempt must reach the inverter");
            assert_eq!(stored("e1").attempts, 1);

            // Same minute: no new attempt, so the dongle gets a breather.
            let s = state.clone();
            let (_, again) = drive_counting(&state, async move { tick(&s).await }, failing()).await;
            assert_eq!(again, 0);
            assert_eq!(stored("e1").attempts, 1);

            // A minute later it tries again.
            set_clock(&state, "2026-10-17 17:51").await;
            let s = state.clone();
            let (_, later) = drive_counting(&state, async move { tick(&s).await }, failing()).await;
            assert!(later > 0);
            assert_eq!(stored("e1").attempts, 2);
        })
        .await;
    }

    #[tokio::test]
    async fn a_brief_outage_does_not_use_up_every_apply_attempt() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            seed_schedule(&state, true, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);

            // The dongle is down for the first two minutes of the lead window.
            for minute in 50..=51 {
                set_clock(&state, &format!("2026-10-17 17:{minute}")).await;
                let s = state.clone();
                drive(&state, async move { tick(&s).await }, failing()).await;
            }
            // Same tick, many times within those minutes would have burned them.
            assert_eq!(stored("e1").state, ExportOnceState::Active);

            set_clock(&state, "2026-10-17 17:52").await;
            run_tick(&state).await;
            let ev = stored("e1");
            assert!(ev.applied, "it still gets applied once the dongle is back");
            assert_eq!(ev.state, ExportOnceState::Active);
        })
        .await;
    }

    #[tokio::test]
    async fn a_failed_revert_is_retried_each_minute_not_every_tick() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            seed_schedule(&state, true, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);
            set_clock(&state, "2026-10-17 18:30").await;
            run_tick(&state).await;
            assert!(stored("e1").applied);

            // The window has closed but the inverter will not take the restore.
            set_clock(&state, "2026-10-17 19:01").await;
            let s = state.clone();
            let (_, first) = drive_counting(&state, async move { tick(&s).await }, failing()).await;
            assert!(first > 0);
            assert_eq!(
                stored("e1").state,
                ExportOnceState::Active,
                "still owns the slot"
            );

            let s = state.clone();
            let (_, again) = drive_counting(&state, async move { tick(&s).await }, failing()).await;
            assert_eq!(again, 0, "no hammering within the minute");

            // It keeps trying (the slot must not be left holding the window),
            // and finishes as soon as the inverter cooperates.
            set_clock(&state, "2026-10-17 19:02").await;
            run_tick(&state).await;
            assert_eq!(stored("e1").state, ExportOnceState::Done);
            assert_eq!(desired_slot(&state, 0).await.start_hour, 22);
        })
        .await;
    }

    #[tokio::test]
    async fn an_unapplied_event_whose_window_passed_is_marked_failed_without_writes() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            seed_schedule(&state, true, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);
            set_clock(&state, "2026-10-17 20:00").await;
            run_tick(&state).await;

            let ev = stored("e1");
            assert_eq!(ev.state, ExportOnceState::Failed);
            assert!(ev.note.unwrap().starts_with("Missed"));
            assert!(state.pending_writes.lock().await.is_empty());
            assert_eq!(desired_slot(&state, 0).await.start_hour, 22);
        })
        .await;
    }

    #[tokio::test]
    async fn a_restart_during_an_event_still_reverts_it() {
        with_isolated_config_dir_async(|| async {
            // Process one applies the event, then dies.
            let state = make_state().await;
            seed_schedule(&state, true, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);
            set_clock(&state, "2026-10-17 18:30").await;
            run_tick(&state).await;
            assert!(stored("e1").applied);
            drop(state);

            // Process two boots from disk after the window has closed.
            let state = make_state().await;
            set_clock(&state, "2026-10-17 19:30").await;
            run_tick(&state).await;

            assert_eq!(stored("e1").state, ExportOnceState::Done);
            let slot = desired_slot(&state, 0).await;
            assert_eq!(
                (slot.start_hour, slot.end_hour, slot.target_soc),
                (22, 23, 30)
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_back_to_back_export_does_not_take_the_previous_window_as_the_original() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            seed_schedule(&state, false, vec![]).await;
            store(vec![
                event("a", 1, "2026-10-17 18:00", "2026-10-17 19:00"),
                event("b", 1, "2026-10-17 19:00", "2026-10-17 20:00"),
            ]);

            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;
            set_clock(&state, "2026-10-17 19:01").await;
            run_tick(&state).await;
            assert_eq!(stored("a").state, ExportOnceState::Done);

            // The poll loop has not read the restored slot back yet: the live
            // registers still show A's window.
            {
                let mut snapshot = state.latest_snapshot.lock().await;
                snapshot.as_mut().unwrap().discharge_slots[0] = ScheduleSlot {
                    enabled: true,
                    start_hour: 18,
                    start_minute: 0,
                    end_hour: 19,
                    end_minute: 0,
                    target_soc: 20,
                };
            }
            set_clock(&state, "2026-10-17 19:02").await;
            run_tick(&state).await;
            let original = stored("b").original.expect("B captured an original");
            assert!(
                !original.slot.enabled,
                "B must restore an empty slot, not A's window: {:?}",
                original.slot
            );

            // So when B ends nothing is left to repeat tomorrow.
            set_clock(&state, "2026-10-17 20:01").await;
            run_tick(&state).await;
            assert_eq!(stored("b").state, ExportOnceState::Done);
            let config = state.timed_export_config.lock().await.clone();
            assert!(!config.schedule_enabled);
            assert!(!config.slots.iter().any(ScheduleSlot::is_configured));
        })
        .await;
    }

    #[tokio::test]
    async fn cancelling_an_active_event_reverts_it_immediately() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            seed_schedule(&state, true, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);
            set_clock(&state, "2026-10-17 18:30").await;
            run_tick(&state).await;

            let s = state.clone();
            let result = drive(
                &state,
                async move { cancel_event(&s, "e1").await },
                WriteOutcome::Ok,
            )
            .await;
            assert!(result.is_ok());
            assert_eq!(stored("e1").state, ExportOnceState::Cancelled);
            assert_eq!(desired_slot(&state, 0).await.start_hour, 22);
        })
        .await;
    }

    #[tokio::test]
    async fn cancelling_a_pending_event_touches_nothing() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            seed_schedule(&state, true, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);
            cancel_event(&state, "e1").await.unwrap();
            assert_eq!(stored("e1").state, ExportOnceState::Cancelled);
            assert!(state.pending_writes.lock().await.is_empty());
            assert!(
                cancel_event(&state, "e1").await.is_err(),
                "already finished"
            );
            assert!(cancel_event(&state, "nope").await.is_err(), "unknown id");
        })
        .await;
    }

    #[tokio::test]
    async fn create_event_validates_and_stores_against_the_inverter_clock() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            let ok = create_event(
                &state,
                &request(2, "2026-10-17", "18:00", "19:00", 25),
                SOURCE_MANUAL,
            )
            .await
            .unwrap();
            assert_eq!(list_events().await.len(), 1);
            assert_eq!(list_events().await[0].id, ok.id);

            // Overlap on the same slot is rejected and not stored.
            assert!(create_event(
                &state,
                &request(2, "2026-10-17", "18:30", "19:30", 25),
                SOURCE_MANUAL
            )
            .await
            .is_err());
            // A slot the model lacks (Gen3 hybrid has 10, so use 11).
            assert!(create_event(
                &state,
                &request(11, "2026-10-17", "18:00", "19:00", 25),
                SOURCE_MANUAL
            )
            .await
            .is_err());
            assert_eq!(list_events().await.len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn applying_an_event_does_not_lose_a_concurrent_edit_to_another_slot() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            seed_schedule(
                &state,
                true,
                vec![sched(6, 0, 7, 0, 40), sched(22, 0, 23, 0, 30)],
            )
            .await;
            store(vec![event("e1", 2, "2026-10-17 18:00", "2026-10-17 19:00")]);
            set_clock(&state, "2026-10-17 17:55").await;

            let s1 = state.clone();
            let s2 = state.clone();
            let apply = tokio::spawn(async move { tick(&s1).await });
            let edit = tokio::spawn(async move {
                crate::server::api::set_discharge_slot(
                    axum::extract::State(s2),
                    axum::response::Json(serde_json::json!({
                        "slot": 1, "enabled": true,
                        "start_hour": 5, "start_minute": 0,
                        "end_hour": 6, "end_minute": 0, "target_soc": 55
                    })),
                )
                .await
            });
            while !(apply.is_finished() && edit.is_finished()) {
                {
                    let mut pending = state.pending_writes.lock().await;
                    for batch in pending.iter_mut() {
                        if let Some(tx) = batch.completion.take() {
                            let _ = tx.send(WriteOutcome::Ok);
                        }
                    }
                }
                tokio::task::yield_now().await;
            }
            apply.await.unwrap();
            let (status, _) = edit.await.unwrap();
            assert_eq!(status, axum::http::StatusCode::OK);

            let config = state.timed_export_config.lock().await.clone();
            assert_eq!(config.slots[0].start_hour, 5, "the user's edit survived");
            assert!(
                slot_matches_event(&config.slots[1], &stored("e1")),
                "the override landed"
            );
            let disk = crate::settings::Settings::load();
            assert_eq!(disk.timed_export_slots[0].start_hour, 5);
            assert_eq!(disk.timed_export_slots[1].start_hour, 18);
        })
        .await;
    }

    // ---- alerts for Saving Session exports ----

    struct NtfyMock {
        base: String,
        bodies: Arc<std::sync::Mutex<Vec<String>>>,
        _shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl NtfyMock {
        async fn spawn() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = bodies.clone();
            let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
                let seen = seen.clone();
                async move {
                    let bytes = axum::body::to_bytes(req.into_body(), 1 << 20)
                        .await
                        .unwrap();
                    seen.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&bytes).to_string());
                    "ok"
                }
            });
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = rx.await;
                    })
                    .await;
            });
            Self {
                base: format!("http://{addr}"),
                bodies,
                _shutdown: Some(tx),
            }
        }

        /// Wait for the detached alert tasks to land, then return every body.
        async fn alerts_after(&self, expected: usize) -> Vec<String> {
            for _ in 0..250 {
                if self.bodies.lock().unwrap().len() >= expected {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            // Give an unexpected extra alert a moment to show up too.
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            self.bodies.lock().unwrap().clone()
        }
    }

    impl Drop for NtfyMock {
        fn drop(&mut self) {
            if let Some(tx) = self._shutdown.take() {
                let _ = tx.send(());
            }
        }
    }

    async fn alerts_to(state: &Arc<AppState>, mock: &NtfyMock) {
        *state.alert_config.lock().await = crate::settings::AlertsConfig {
            enabled: true,
            ntfy_topic: "hem".to_string(),
            ntfy_server: mock.base.clone(),
            ..Default::default()
        };
    }

    fn session_export(id: &str, slot: u8) -> ExportOnceEvent {
        ExportOnceEvent {
            source: "saving_session:9".to_string(),
            ..event(id, slot, "2026-10-17 18:00", "2026-10-17 19:00")
        }
    }

    #[tokio::test]
    async fn a_saving_session_export_says_when_it_starts_and_when_it_finishes() {
        with_isolated_config_dir_async(|| async {
            let mock = NtfyMock::spawn().await;
            let state = make_state().await;
            alerts_to(&state, &mock).await;
            seed_schedule(&state, true, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![session_export("e1", 1)]);

            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;
            let alerts = mock.alerts_after(1).await;
            assert_eq!(alerts.len(), 1, "{alerts:?}");
            assert!(alerts[0].contains("export started"), "{}", alerts[0]);
            assert!(
                alerts[0].contains("Slot 1") && alerts[0].contains("19:00"),
                "{}",
                alerts[0]
            );

            set_clock(&state, "2026-10-17 19:01").await;
            run_tick(&state).await;
            let alerts = mock.alerts_after(2).await;
            assert_eq!(alerts.len(), 2, "{alerts:?}");
            assert!(alerts[1].contains("export finished"), "{}", alerts[1]);
        })
        .await;
    }

    #[test]
    fn floor_watch_needs_two_polls_at_or_under_the_floor() {
        // Issue #541: one low read is remembered, not acted on. Frames are
        // `clock|readings`, as `floor_frame` makes them.
        let seen = |frame: &str| FloorWatch::Seen(frame.to_string());
        assert_eq!(floor_watch(None, 20, "18:30|a", 20), seen("18:30|a"));
        assert_eq!(floor_watch(None, 12, "18:30|a", 20), seen("18:30|a"));
        // The same frame read again isn't a second one.
        assert_eq!(
            floor_watch(Some("18:30|a"), 20, "18:30|a", 20),
            seen("18:30|a")
        );
        assert_eq!(
            floor_watch(Some("18:30|a"), 19, "18:31|b", 20),
            FloorWatch::Stop
        );
        // A point over the floor neither counts nor forgets.
        assert_eq!(
            floor_watch(Some("18:30|a"), 21, "18:31|b", 20),
            FloorWatch::Keep
        );
        assert_eq!(floor_watch(None, 21, "18:31|b", 20), FloorWatch::Keep);
        // Clearly back above it forgets, so a lone corrupt read never adds up.
        assert_eq!(
            floor_watch(Some("18:30|a"), 22, "18:31|b", 20),
            FloorWatch::Clear
        );
        assert_eq!(floor_watch(None, 22, "18:31|b", 20), FloorWatch::Clear);
        assert_eq!(
            floor_watch(None, 255, "18:31|b", 255),
            FloorWatch::Seen("18:31|b".into())
        );
    }

    #[test]
    fn a_frame_is_known_by_its_clock_and_its_readings() {
        let snapshot = |inverter_time: &str, timestamp: i64, battery_power: i32| InverterSnapshot {
            inverter_time: inverter_time.to_string(),
            timestamp,
            soc: 15,
            battery_power,
            ..Default::default()
        };
        let fresh = |first: &InverterSnapshot, later: &InverterSnapshot| {
            floor_watch(Some(&floor_frame(first)), 15, &floor_frame(later), 20) == FloorWatch::Stop
        };
        let first = snapshot("2026-10-17 18:30:00", 1, 2_600);
        // A frozen frame keeps its clock and its readings whenever HEM
        // decodes it.
        assert!(!fresh(&first, &snapshot("2026-10-17 18:30:00", 2, 2_600)));
        // A fresh clock over a repeated input block: the SOC is the same read.
        assert!(!fresh(&first, &snapshot("2026-10-17 18:31:00", 2, 2_600)));
        // Fresh readings under a repeated clock: the holding block is stale.
        assert!(!fresh(&first, &snapshot("2026-10-17 18:30:00", 2, 2_640)));
        assert!(fresh(&first, &snapshot("2026-10-17 18:31:00", 2, 2_640)));
        // With no clock decoded, the readings alone tell frames apart, never
        // HEM's decode time.
        let clockless = snapshot("", 1, 2_600);
        assert!(!fresh(&clockless, &snapshot("", 2, 2_600)));
        assert!(fresh(&clockless, &snapshot("", 2, 2_640)));
        assert!(fresh(&first, &snapshot("", 2, 2_640)));
    }

    /// A Gen 1 at 80% with Minimum SOC 4%, Battery Cutoff 4% and the cutoff
    /// control offered (4xx firmware) or not, running a session export with a
    /// 20% floor from 18:00.
    async fn gen1_session_export(ignores_minimum_soc: bool) -> Arc<AppState> {
        gen1_session_export_with(ignores_minimum_soc, 4).await
    }

    /// [`gen1_session_export`] with Minimum SOC at `reserve`.
    async fn gen1_session_export_with(ignores_minimum_soc: bool, reserve: u8) -> Arc<AppState> {
        let state = make_state().await;
        {
            let mut snapshot = state.latest_snapshot.lock().await;
            let snapshot = snapshot.as_mut().unwrap();
            snapshot.device_type = DeviceType::Gen1Hybrid;
            snapshot.ignores_minimum_soc = ignores_minimum_soc;
            snapshot.battery_reserve = reserve;
            snapshot.battery_cutoff = Some(4);
            snapshot.soc = 80;
        }
        seed_schedule(&state, false, vec![sched(22, 0, 23, 0, 30)]).await;
        store(vec![session_export("e1", 1)]);
        set_clock(&state, "2026-10-17 17:55").await;
        run_tick(&state).await;
        assert!(stored("e1").applied);
        state
    }

    /// A poll of the battery at `soc`, taken at `read_ts`, at `clock`.
    /// A fresh read's input registers differ (the battery power moves).
    async fn poll_at(state: &Arc<AppState>, clock: &str, soc: u8, read_ts: i64) {
        let battery_power = 2_500 + i32::try_from(read_ts % 97).unwrap();
        poll_ir_at(state, clock, soc, read_ts, battery_power).await;
    }

    /// A poll whose input-register block reads `soc` and `battery_power`.
    async fn poll_ir_at(
        state: &Arc<AppState>,
        clock: &str,
        soc: u8,
        read_ts: i64,
        battery_power: i32,
    ) {
        {
            let mut snapshot = state.latest_snapshot.lock().await;
            let snapshot = snapshot.as_mut().unwrap();
            snapshot.soc = soc;
            snapshot.battery_power = battery_power;
            snapshot.timestamp = read_ts;
        }
        set_clock(state, clock).await;
        run_tick(state).await;
    }

    #[tokio::test]
    async fn an_export_ends_at_its_floor_where_the_firmware_ignores_the_reserve() {
        // Issue #541: on 4xx firmware the raised Minimum SOC doesn't hold the
        // floor and the battery would export down to its 4% cutoff, so HEM
        // ends the export itself once two polls are at or under 20%.
        with_isolated_config_dir_async(|| async {
            let mock = NtfyMock::spawn().await;
            let state = gen1_session_export(true).await;
            alerts_to(&state, &mock).await;
            poll_at(&state, "2026-10-17 18:30", 20, 1_000).await;
            assert_eq!(stored("e1").state, ExportOnceState::Active);
            poll_at(&state, "2026-10-17 18:30", 20, 1_030).await;
            assert_eq!(
                stored("e1").state,
                ExportOnceState::Active,
                "the same frame twice isn't two"
            );
            poll_at(&state, "2026-10-17 18:32", 19, 1_060).await;
            let event = stored("e1");
            assert_eq!(event.state, ExportOnceState::Done);
            assert_eq!(event.note.as_deref(), Some(floor_stop_note(20).as_str()));
            assert!(
                same_content(&desired_slot(&state, 0).await, &sched(22, 0, 23, 0, 30)),
                "the slot is back"
            );
            let alerts = mock.alerts_after(1).await;
            let finished = alerts
                .iter()
                .find(|a| a.contains("export finished"))
                .expect("a finished message");
            assert!(finished.contains("Stopped at the 20% floor"), "{finished}");
        })
        .await;
    }

    #[tokio::test]
    async fn an_export_ends_at_minimum_soc_when_it_is_above_the_floor() {
        // Issue #541: the export stops at Minimum SOC or the Battery Cutoff,
        // whichever is higher, and a booking never lowers Minimum SOC.
        with_isolated_config_dir_async(|| async {
            let state = gen1_session_export_with(true, 30).await;
            poll_at(&state, "2026-10-17 18:30", 29, 1_000).await;
            poll_at(&state, "2026-10-17 18:31", 29, 1_060).await;
            let event = stored("e1");
            assert_eq!(event.state, ExportOnceState::Done);
            assert_eq!(event.note.as_deref(), Some(floor_stop_note(30).as_str()));
        })
        .await;
    }

    #[tokio::test]
    async fn a_floor_stop_keeps_the_note_the_reserve_left() {
        // Issue #541: putting Minimum SOC back can leave the user something
        // to act on; ending at the floor adds to that note, never replaces it.
        with_isolated_config_dir_async(|| async {
            let state = gen1_session_export(true).await;
            // Changed by hand during the export: left as the user set it.
            state
                .latest_snapshot
                .lock()
                .await
                .as_mut()
                .unwrap()
                .battery_reserve = 25;
            poll_at(&state, "2026-10-17 18:30", 20, 1_000).await;
            poll_at(&state, "2026-10-17 18:31", 19, 1_060).await;
            let event = stored("e1");
            assert_eq!(event.state, ExportOnceState::Done);
            let note = event.note.unwrap_or_default();
            // Minimum SOC, now 25%, is above the 20% floor: it stops there.
            assert!(note.contains(&floor_stop_note(25)), "{note}");
            assert!(note.contains(RESERVE_EDITED_NOTE), "{note}");
        })
        .await;
    }

    #[test]
    fn a_booking_ended_at_its_floor_no_longer_counts_as_exporting() {
        // It stays live to put Minimum SOC back, but its export is over: the
        // Timed Export floor watch must not stand aside for it (issue #541).
        let mut event = active("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00", true);
        let now = NaiveDateTime::parse_from_str("2026-10-17 18:40", "%Y-%m-%d %H:%M").unwrap();
        assert!(booking_still_exporting(&event, now));
        event.floor_stopped = Some(30);
        assert!(!booking_still_exporting(&event, now));
    }

    #[tokio::test]
    async fn a_floor_stop_drops_a_failure_a_later_attempt_put_right() {
        // An earlier revert that could not put the slot back noted it; the
        // stop that then succeeds must not finish saying the slot failed.
        with_isolated_config_dir_async(|| async {
            let state = gen1_session_export(true).await;
            update_event("e1", |e| {
                e.note = Some(format!("{RESTORE_FAILED}: dongle busy"));
            })
            .await;
            poll_at(&state, "2026-10-17 18:30", 20, 1_000).await;
            poll_at(&state, "2026-10-17 18:31", 19, 1_060).await;
            let event = stored("e1");
            assert_eq!(event.state, ExportOnceState::Done);
            let note = event.note.unwrap_or_default();
            assert!(note.contains(&floor_stop_note(20)), "{note}");
            assert!(!note.contains(RESTORE_FAILED), "{note}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_cancel_that_gets_the_lock_first_is_not_called_a_floor_stop() {
        // The floor stop decides outside the action lock. A Cancel that takes
        // the lock first ends the export; the floor's note must not land on it.
        with_isolated_config_dir_async(|| async {
            let state = gen1_session_export(true).await;
            poll_at(&state, "2026-10-17 18:30", 20, 1_000).await;
            {
                let mut snapshot = state.latest_snapshot.lock().await;
                let snapshot = snapshot.as_mut().unwrap();
                snapshot.soc = 19;
                snapshot.timestamp = 1_060;
            }
            set_clock(&state, "2026-10-17 18:32").await;
            let now = inverter_now(&state).await;
            let s = state.clone();
            let cancel_first = async move {
                // The Cancel holds the lock before the floor stop asks for it.
                let guard = s.timed_export_action_lock.lock().await;
                let at_lock = FLOOR_STOP_AT_LOCK.notified();
                tokio::pin!(at_lock);
                at_lock.as_mut().enable();
                let floor = tokio::spawn({
                    let s = s.clone();
                    async move { stop_at_floors(&s, now).await }
                });
                // The floor stop has decided to stop and is waiting on the lock.
                at_lock.await;
                revert_locked(&s, "e1", true, None)
                    .await
                    .expect("cancelled");
                drop(guard);
                floor.await.unwrap();
            };
            drive(&state, cancel_first, WriteOutcome::Ok).await;
            let event = stored("e1");
            assert_eq!(event.state, ExportOnceState::Cancelled);
            assert_ne!(event.note.as_deref(), Some(floor_stop_note(20).as_str()));
        })
        .await;
    }

    #[tokio::test]
    async fn a_frozen_frame_read_twice_does_not_end_the_export() {
        // A dongle repeating one frame repeats the inverter's clock too, though
        // HEM stamps each decode afresh: that's one read, not two (as #501).
        with_isolated_config_dir_async(|| async {
            let state = gen1_session_export(true).await;
            poll_at(&state, "2026-10-17 18:30", 15, 1_000).await;
            poll_at(&state, "2026-10-17 18:30", 15, 1_060).await;
            poll_at(&state, "2026-10-17 18:30", 15, 1_120).await;
            assert_eq!(stored("e1").state, ExportOnceState::Active);
            // A fresh frame agreeing is the second read.
            poll_at(&state, "2026-10-17 18:31", 15, 1_180).await;
            assert_eq!(stored("e1").state, ExportOnceState::Done);
        })
        .await;
    }

    #[tokio::test]
    async fn a_repeated_input_block_does_not_end_the_export() {
        // The SOC comes from the input registers, the clock from the holding
        // registers: a dongle repeating one corrupt input block under a fresh
        // clock is still one read of the battery.
        with_isolated_config_dir_async(|| async {
            let state = gen1_session_export(true).await;
            poll_ir_at(&state, "2026-10-17 18:30", 15, 1_000, 2_600).await;
            poll_ir_at(&state, "2026-10-17 18:31", 15, 1_060, 2_600).await;
            poll_ir_at(&state, "2026-10-17 18:32", 15, 1_120, 2_600).await;
            assert_eq!(stored("e1").state, ExportOnceState::Active);
            // A fresh input block agreeing is the second read.
            poll_ir_at(&state, "2026-10-17 18:33", 15, 1_180, 2_640).await;
            assert_eq!(stored("e1").state, ExportOnceState::Done);
        })
        .await;
    }

    #[tokio::test]
    async fn a_battery_hovering_at_the_floor_still_ends_the_export() {
        // Modules a point apart read 20, 21, 20: a point over the floor isn't
        // back above it, so the first sighting stands.
        with_isolated_config_dir_async(|| async {
            let state = gen1_session_export(true).await;
            poll_at(&state, "2026-10-17 18:30", 20, 1_000).await;
            poll_at(&state, "2026-10-17 18:31", 21, 1_060).await;
            assert_eq!(stored("e1").state, ExportOnceState::Active);
            poll_at(&state, "2026-10-17 18:32", 20, 1_120).await;
            assert_eq!(stored("e1").state, ExportOnceState::Done);
        })
        .await;
    }

    #[tokio::test]
    async fn a_floor_stop_still_says_so_when_minimum_soc_goes_back_later() {
        // The floor stop puts the slot back but another control holds Minimum
        // SOC, so the booking stays live for it; the window then ends and the
        // ordinary revert finishes it. It still ended at its floor.
        with_isolated_config_dir_async(|| async {
            let mock = NtfyMock::spawn().await;
            let state = gen1_session_export(true).await;
            alerts_to(&state, &mock).await;
            *state.pause_mode_revert.lock().await = Some(
                serde_json::from_value(serde_json::json!({
                    "started_at_ms": 0,
                    "expires_at_ms": i64::MAX,
                    "device_type": "Gen1Hybrid",
                    "inverter_serial": "",
                    "firmware_version": "451",
                    "requested_mode": 2,
                    "battery_pause_mode": 0,
                    "battery_pause_slot_start": 0,
                    "battery_pause_slot_end": 0,
                    "registers_observed_at": 0
                }))
                .unwrap(),
            );
            poll_at(&state, "2026-10-17 18:30", 20, 1_000).await;
            poll_at(&state, "2026-10-17 18:31", 19, 1_060).await;
            assert_eq!(
                stored("e1").state,
                ExportOnceState::Active,
                "owed the reserve"
            );
            assert!(
                same_content(&desired_slot(&state, 0).await, &sched(22, 0, 23, 0, 30)),
                "the slot is back"
            );
            *state.pause_mode_revert.lock().await = None;
            poll_at(&state, "2026-10-17 19:01", 19, 1_120).await;
            let event = stored("e1");
            assert_eq!(event.state, ExportOnceState::Done);
            assert_eq!(event.note.as_deref(), Some(floor_stop_note(20).as_str()));
            let alerts = mock.alerts_after(1).await;
            let finished = alerts
                .iter()
                .find(|a| a.contains("export finished"))
                .expect("a finished message");
            assert!(finished.contains("Stopped at the 20% floor"), "{finished}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_low_read_that_springs_back_does_not_end_the_export() {
        with_isolated_config_dir_async(|| async {
            let state = gen1_session_export(true).await;
            poll_at(&state, "2026-10-17 18:30", 3, 1_000).await;
            poll_at(&state, "2026-10-17 18:31", 60, 1_060).await;
            poll_at(&state, "2026-10-17 18:32", 59, 1_120).await;
            let event = stored("e1");
            assert_eq!(event.state, ExportOnceState::Active);
            assert_eq!(event.floor_read_frame, None);
        })
        .await;
    }

    #[tokio::test]
    async fn where_minimum_soc_works_the_inverter_holds_the_floor_itself() {
        with_isolated_config_dir_async(|| async {
            let state = gen1_session_export(false).await;
            poll_at(&state, "2026-10-17 18:30", 20, 1_000).await;
            poll_at(&state, "2026-10-17 18:32", 20, 1_060).await;
            assert_eq!(stored("e1").state, ExportOnceState::Active);
        })
        .await;
    }

    #[tokio::test]
    async fn the_stop_level_is_where_the_battery_really_stops() {
        // Issue #541: on a 4xx Gen 1 HEM ends the export at Minimum SOC or the
        // cutoff, whichever is higher, so a 20% floor under a 30% Minimum SOC
        // and a 25% cutoff stops at 30%.
        assert_eq!(export_stop_soc(DeviceType::Gen1Hybrid, Some(30), 20), 30);
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            {
                let mut snapshot = state.latest_snapshot.lock().await;
                let snapshot = snapshot.as_mut().unwrap();
                snapshot.device_type = DeviceType::Gen1Hybrid;
                snapshot.ignores_minimum_soc = true;
                snapshot.battery_reserve = 30;
                snapshot.battery_cutoff = Some(25);
            }
            assert_eq!(snapshot_stop_reserve(&state).await, Some(30));
            state
                .latest_snapshot
                .lock()
                .await
                .as_mut()
                .unwrap()
                .battery_cutoff = Some(40);
            assert_eq!(snapshot_stop_reserve(&state).await, Some(40));
            // The cutoff not known yet (or under 4): Minimum SOC.
            for unknown in [None, Some(0), Some(3)] {
                state
                    .latest_snapshot
                    .lock()
                    .await
                    .as_mut()
                    .unwrap()
                    .battery_cutoff = unknown;
                assert_eq!(snapshot_stop_reserve(&state).await, Some(30), "{unknown:?}");
            }
            state
                .latest_snapshot
                .lock()
                .await
                .as_mut()
                .unwrap()
                .ignores_minimum_soc = false;
            assert_eq!(snapshot_stop_reserve(&state).await, Some(30));
        })
        .await;
    }

    #[tokio::test]
    async fn a_session_applied_over_another_controllers_set_up_leaves_it_alone() {
        // Issue #501, 27 Nov: at 14:50 Axle got the inverter ready for its
        // 15:00 export (Eco off, slot 15:00-16:00, discharge on, AC charge
        // off). HEM's Saving Session for the same hour then applied and wrote
        // Eco over it, and the battery ran the house until 15:00.
        with_isolated_config_dir_async(|| async {
            let mock = NtfyMock::spawn().await;
            let state = make_state().await;
            alerts_to(&state, &mock).await;
            {
                let mut snapshot = state.latest_snapshot.lock().await;
                let snapshot = snapshot.as_mut().unwrap();
                snapshot.device_type = DeviceType::Gen2Hybrid;
                snapshot.battery_reserve = 4;
                snapshot.battery_power_mode = 0;
                snapshot.enable_discharge = true;
                snapshot.enable_charge = false;
                snapshot.discharge_slots[0] = sched(15, 0, 16, 0, 4);
                snapshot.charge_slots[0] = sched(13, 0, 15, 59, 100);
            }
            state
                .timed_export_config
                .lock()
                .await
                .device_rearm_confirmed = true;
            store(vec![ExportOnceEvent {
                source: "saving_session:9".to_string(),
                ..event("e1", 1, "2026-11-27 15:00", "2026-11-27 16:00")
            }]);

            // Charging was on until Axle switched it off at 14:50.
            {
                let charging = InverterSnapshot {
                    enable_charge: true,
                    ..state.latest_snapshot.lock().await.clone().unwrap()
                };
                state
                    .export_clash
                    .lock()
                    .await
                    .observe_read(&charging, chrono::Utc::now().timestamp() - 600);
            }
            set_clock(&state, "2026-11-27 14:50").await;
            run_tick(&state).await;

            assert!(stored("e1").applied, "the booking still applies");
            assert!(reserve_written(&state, 20).await, "and raises its floor");
            let touched: Vec<_> = queued_writes(&state)
                .await
                .into_iter()
                .filter(|(address, _)| {
                    *address == crate::modbus::registers::HR_BATTERY_POWER_MODE
                        || *address == crate::modbus::registers::HR_ENABLE_DISCHARGE
                })
                .collect();
            assert!(touched.is_empty(), "no Eco over Axle's set-up: {touched:?}");

            // The next two polls read the same set-up from fresh frames,
            // which confirms it and sends the alert.
            for clock in ["14:51:20", "14:52:20"] {
                let next_read = {
                    let mut snapshot = state.latest_snapshot.lock().await;
                    let snapshot = snapshot.as_mut().unwrap();
                    snapshot.inverter_time = format!("2026-11-27 {clock}");
                    snapshot.clone()
                };
                state.export_clash.lock().await.begin_poll();
                crate::inverter::export_clash::note_export_clash(
                    &state,
                    &next_read,
                    14 * 60 + 51,
                    &next_read.discharge_slots[0],
                    crate::inverter::export_clash::ClashRead::Poll,
                )
                .await;
            }

            let alerts = mock.alerts_after(2).await;
            assert_eq!(alerts.len(), 2, "{alerts:?}");
            assert!(
                alerts.iter().any(|a| a.contains("export started")),
                "{alerts:?}"
            );
            let clash = alerts
                .iter()
                .find(|a| a.contains("Another app has set up an export"))
                .expect("the clash is alerted");
            assert!(
                clash.contains("ready to export from 15:00 to 16:00")
                    && clash.contains("Charging is switched off"),
                "{clash}"
            );
        })
        .await;
    }

    async fn set_battery(state: &Arc<AppState>, soc: u8, export_kwh: f32) {
        let mut snapshot = state.latest_snapshot.lock().await;
        let snapshot = snapshot.as_mut().unwrap();
        snapshot.soc = soc;
        snapshot.today_export_kwh = export_kwh;
        snapshot.battery_capacity_kwh = 10.0;
    }

    #[tokio::test]
    async fn a_saving_session_export_finishes_with_what_the_battery_exported() {
        // Issue #499: the "finished" message carries the figures, and the
        // export summary alert stays quiet for it.
        with_isolated_config_dir_async(|| async {
            let mock = NtfyMock::spawn().await;
            let state = make_state().await;
            alerts_to(&state, &mock).await;
            seed_schedule(&state, true, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![session_export("e1", 1)]);

            set_battery(&state, 80, 1.0).await;
            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;
            assert_eq!(mock.alerts_after(1).await.len(), 1);
            let recorded = stored("e1");
            assert_eq!(
                (recorded.start_soc, recorded.start_export_kwh),
                (Some(80), Some(1.0))
            );
            // Applied in the lead time; running once the window opens.
            let events = list_events().await;
            let running = |at: &str| {
                crate::alerts::export_summary::saving_session_running(
                    &events,
                    parse_local(at).unwrap(),
                )
            };
            assert_eq!(running("2026-10-17 17:55"), None);
            assert_eq!(running("2026-10-17 18:30").as_deref(), Some("e1"));

            set_battery(&state, 30, 5.5).await;
            set_clock(&state, "2026-10-17 19:01").await;
            run_tick(&state).await;
            let alerts = mock.alerts_after(2).await;
            assert!(
                alerts[1].contains("Battery 80% → 30% (50%, about 5.0 kWh), 4.5 kWh to the grid."),
                "{}",
                alerts[1]
            );
            // So the export summary alert knows this message had the figures.
            assert!(stored("e1").figures_reported);
        })
        .await;
    }

    #[tokio::test]
    async fn a_saving_session_reverted_long_after_its_end_leaves_the_figures_out() {
        // HEM closed through the end and opened next morning: the battery has
        // charged since, so its level then says nothing about the export.
        with_isolated_config_dir_async(|| async {
            let mock = NtfyMock::spawn().await;
            let state = make_state().await;
            alerts_to(&state, &mock).await;
            seed_schedule(&state, true, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![session_export("e1", 1)]);

            set_battery(&state, 80, 1.0).await;
            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;
            set_battery(&state, 100, 0.2).await;
            set_clock(&state, "2026-10-18 08:00").await;
            run_tick(&state).await;
            let alerts = mock.alerts_after(2).await;
            assert!(
                alerts[1].ends_with("Slot 1 is back to how it was."),
                "{}",
                alerts[1]
            );
            assert!(!stored("e1").figures_reported);
        })
        .await;
    }

    #[tokio::test]
    async fn a_saving_session_across_midnight_leaves_the_grid_figure_out() {
        // The day's export counter restarted at midnight, so the difference
        // isn't what went to the grid.
        with_isolated_config_dir_async(|| async {
            let mock = NtfyMock::spawn().await;
            let state = make_state().await;
            alerts_to(&state, &mock).await;
            seed_schedule(&state, true, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![ExportOnceEvent {
                source: "saving_session:9".to_string(),
                ..event("e1", 1, "2026-10-17 23:30", "2026-10-18 00:30")
            }]);

            set_battery(&state, 80, 5.0).await;
            set_clock(&state, "2026-10-17 23:25").await;
            run_tick(&state).await;
            set_battery(&state, 30, 6.0).await;
            set_clock(&state, "2026-10-18 00:31").await;
            run_tick(&state).await;
            let alerts = mock.alerts_after(2).await;
            assert!(
                alerts[1].contains("Battery 80% → 30% (50%, about 5.0 kWh)."),
                "{}",
                alerts[1]
            );
            assert!(!alerts[1].contains("to the grid"), "{}", alerts[1]);
        })
        .await;
    }

    #[tokio::test]
    async fn a_saving_session_whose_counter_went_back_leaves_the_grid_figure_out() {
        with_isolated_config_dir_async(|| async {
            let mock = NtfyMock::spawn().await;
            let state = make_state().await;
            alerts_to(&state, &mock).await;
            seed_schedule(&state, true, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![session_export("e1", 1)]);

            set_battery(&state, 80, 6.0).await;
            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;
            set_battery(&state, 30, 0.5).await;
            set_clock(&state, "2026-10-17 19:01").await;
            run_tick(&state).await;
            let alerts = mock.alerts_after(2).await;
            assert!(
                alerts[1].contains("Battery 80% → 30% (50%, about 5.0 kWh)."),
                "{}",
                alerts[1]
            );
            assert!(!alerts[1].contains("to the grid"), "{}", alerts[1]);
        })
        .await;
    }

    #[tokio::test]
    async fn a_saving_session_applied_before_the_figures_were_kept_finishes_as_before() {
        with_isolated_config_dir_async(|| async {
            let mock = NtfyMock::spawn().await;
            let state = make_state().await;
            alerts_to(&state, &mock).await;
            seed_schedule(&state, true, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![session_export("e1", 1)]);
            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;
            // As an event stored by an older HEM: no start recorded.
            crate::settings::Settings::update(|s| {
                s.export_once_events[0].start_soc = None;
                s.export_once_events[0].start_export_kwh = None;
            })
            .unwrap();
            set_clock(&state, "2026-10-17 19:01").await;
            run_tick(&state).await;
            let alerts = mock.alerts_after(2).await;
            assert!(
                alerts[1].ends_with("Slot 1 is back to how it was."),
                "{}",
                alerts[1]
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_saving_session_export_that_never_ran_says_so() {
        with_isolated_config_dir_async(|| async {
            let mock = NtfyMock::spawn().await;
            let state = make_state().await;
            alerts_to(&state, &mock).await;
            seed_schedule(&state, true, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![session_export("e1", 1)]);

            set_clock(&state, "2026-10-17 20:00").await;
            run_tick(&state).await;
            let alerts = mock.alerts_after(1).await;
            assert_eq!(alerts.len(), 1, "{alerts:?}");
            assert!(alerts[0].contains("did not run"), "{}", alerts[0]);
            assert!(alerts[0].contains("Missed"), "{}", alerts[0]);
        })
        .await;
    }

    #[tokio::test]
    async fn an_export_booked_by_hand_sends_no_alerts() {
        with_isolated_config_dir_async(|| async {
            let mock = NtfyMock::spawn().await;
            let state = make_state().await;
            alerts_to(&state, &mock).await;
            seed_schedule(&state, true, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);

            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;
            set_clock(&state, "2026-10-17 19:01").await;
            run_tick(&state).await;
            assert!(mock.alerts_after(1).await.is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn cancelling_a_saving_session_export_by_hand_sends_no_alert() {
        with_isolated_config_dir_async(|| async {
            let mock = NtfyMock::spawn().await;
            let state = make_state().await;
            alerts_to(&state, &mock).await;
            seed_schedule(&state, true, vec![sched(22, 0, 23, 0, 30)]).await;
            store(vec![session_export("e1", 1)]);
            cancel_event(&state, "e1").await.unwrap();
            assert!(mock.alerts_after(1).await.is_empty());
        })
        .await;
    }

    // ---- interaction with Cosy (the same ownership check the poll loop uses) ----

    use crate::inverter::cosy::{plan_cosy_step, CosyInputs, CosyStep};
    use crate::settings::CosySlot;

    fn cosy_slot(start: (u8, u8), end: (u8, u8)) -> CosySlot {
        CosySlot {
            enabled: true,
            start_hour: start.0,
            start_minute: start.1,
            end_hour: end.0,
            end_minute: end.1,
            target_soc: 100,
        }
    }

    /// Whether the Export Once schedule, as the poll loop sees it right now,
    /// claims the discharge controls at `minute`.
    async fn export_claims(state: &Arc<AppState>, minute: u16) -> bool {
        let config = state.timed_export_config.lock().await.clone();
        let machine = state.timed_export_state.lock().await.clone();
        let snapshot = state.latest_snapshot.lock().await.clone().unwrap();
        crate::inverter::state_machines::timed_export_claims_discharge(
            &config, &machine, &snapshot, minute,
        )
    }

    fn cosy_step(slots: &[CosySlot], minute: u16, active: bool, export_owns: bool) -> CosyStep {
        plan_cosy_step(&CosyInputs {
            enabled: true,
            slots,
            now_minutes: minute,
            cosy_active: active,
            last_preloaded: None,
            timed_export_owns_discharge: export_owns,
            other_export: None,
            current_charge_slot: None,
            preload_mismatch_logged: false,
            device_type: DeviceType::Gen3Hybrid,
            export_windows: &[],
        })
    }

    #[tokio::test]
    async fn cosy_waits_for_an_export_once_window_and_resumes_when_it_ends() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            seed_schedule(&state, false, vec![]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);
            // A Cosy charge slot that starts inside the export and outlasts it.
            let cosy = [cosy_slot((18, 30), (19, 30))];

            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;
            assert!(
                !export_claims(&state, 17 * 60 + 55).await,
                "not before its window"
            );

            // Inside the window the export holds the controls; Cosy does not
            // start charging over it.
            assert!(export_claims(&state, 18 * 60 + 30).await);
            assert!(matches!(
                cosy_step(&cosy, 18 * 60 + 30, false, true),
                CosyStep::Idle
            ));

            // The export ends and the slot is put back; Cosy's slot is still
            // open, so it now starts.
            set_clock(&state, "2026-10-17 19:01").await;
            run_tick(&state).await;
            assert_eq!(stored("e1").state, ExportOnceState::Done);
            assert!(
                !export_claims(&state, 19 * 60 + 1).await,
                "released after the revert"
            );
            assert!(matches!(
                cosy_step(&cosy, 19 * 60 + 1, false, false),
                CosyStep::Enter { .. }
            ));
        })
        .await;
    }

    #[tokio::test]
    async fn a_cosy_slot_ending_inside_an_export_once_window_does_not_cancel_it() {
        with_isolated_config_dir_async(|| async {
            let state = make_state().await;
            seed_schedule(&state, false, vec![]).await;
            store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);
            // Cosy is charging 17:00-18:30 when the export opens at 18:00.
            let cosy = [cosy_slot((17, 0), (18, 30))];

            set_clock(&state, "2026-10-17 18:20").await;
            run_tick(&state).await;
            assert!(export_claims(&state, 18 * 60 + 30).await);

            let step = cosy_step(&cosy, 18 * 60 + 31, true, true);
            let CosyStep::Exit { writes, .. } = step else {
                panic!("Cosy should still wind down its own charging, got {step:?}");
            };
            let regs: Vec<(u16, u16)> = writes.iter().map(|w| (w.address, w.value)).collect();
            assert!(regs.contains(&(96, 0)), "charge is switched off: {regs:?}");
            assert!(
                !regs.contains(&(27, 1)) && !regs.contains(&(59, 0)),
                "Cosy must not restore Eco or clear the discharge flag mid-export: {regs:?}"
            );
        })
        .await;
    }

    // ---- Minimum SOC floor (issue #446) ----

    #[test]
    fn the_reserve_floor_is_needed_only_where_there_is_no_per_slot_register() {
        assert!(reserve_floor_applies(DeviceType::ACCoupled));
        assert!(reserve_floor_applies(DeviceType::Gen2Hybrid));
        assert!(!reserve_floor_applies(DeviceType::Gen3Hybrid));
        assert!(!reserve_floor_applies(DeviceType::ThreePhase));
    }

    #[test]
    fn the_floor_is_held_by_raising_the_reserve_never_by_lowering_it() {
        assert_eq!(
            hold_floor(20, Some(4), false),
            ReserveFloorAction::Hold { from: 4, to: 20 }
        );
        // Already stops at or above the floor: nothing to do.
        assert_eq!(hold_floor(20, Some(20), false), ReserveFloorAction::Idle);
        assert_eq!(hold_floor(20, Some(45), false), ReserveFloorAction::Idle);
        // Nothing read back yet, or somebody else's value: try/wait, never guess.
        assert_eq!(hold_floor(20, None, false), ReserveFloorAction::Defer);
        assert_eq!(hold_floor(20, Some(4), true), ReserveFloorAction::Defer);
    }

    #[test]
    fn the_reserve_goes_back_only_if_it_is_still_ours() {
        assert_eq!(
            restore_floor(20, 4, Some(20), false),
            ReserveFloorAction::Restore { to: 4 }
        );
        // Already back (a retried revert), or nothing read back yet.
        assert_eq!(
            restore_floor(20, 4, Some(4), false),
            ReserveFloorAction::Idle
        );
        assert_eq!(restore_floor(20, 4, None, false), ReserveFloorAction::Defer);
        // A pause, or the user's own edit, owns the value now.
        assert_eq!(
            restore_floor(20, 4, Some(20), true),
            ReserveFloorAction::Defer
        );
        assert_eq!(
            restore_floor(20, 4, Some(55), false),
            ReserveFloorAction::Leave(RESERVE_EDITED_NOTE)
        );
    }

    fn held_booking(id: &str, start: &str, end: &str, saved: u16) -> ExportOnceEvent {
        let mut ev = active(id, 1, start, end, true);
        if let Some(original) = ev.original.as_mut() {
            original.reserve = Some(saved);
        }
        ev
    }

    #[test]
    fn only_a_live_booking_that_holds_a_floor_counts_as_holding_it() {
        // Held from the moment it is raised (up to the apply lead before the
        // window) until it is put back, whatever the clock says.
        assert!(holds_floor(&held_booking(
            "a",
            "2026-10-17 18:00",
            "2026-10-17 19:00",
            4
        )));
        assert!(holds_floor(&held_booking(
            "a",
            "2026-10-17 19:00",
            "2026-10-17 20:00",
            4
        )));
        assert!(holds_floor(&held_booking(
            "a",
            "2026-10-17 17:00",
            "2026-10-17 18:00",
            4
        )));
        // Nothing captured, not applied, or finished: not holding.
        let mut never_held = active("b", 1, "2026-10-17 18:00", "2026-10-17 19:00", true);
        if let Some(original) = never_held.original.as_mut() {
            original.reserve = None;
        }
        assert!(!holds_floor(&never_held));
        let mut unapplied = held_booking("c", "2026-10-17 18:00", "2026-10-17 19:00", 4);
        unapplied.applied = false;
        assert!(!holds_floor(&unapplied));
        for state in [
            ExportOnceState::Done,
            ExportOnceState::Cancelled,
            ExportOnceState::Failed,
        ] {
            let mut finished = held_booking("d", "2026-10-17 18:00", "2026-10-17 19:00", 4);
            finished.state = state;
            assert!(!holds_floor(&finished));
        }
    }

    #[test]
    fn the_stop_level_is_the_floor_the_booking_holds() {
        // Issue #446: the reporter's AC 3.0 has no per-slot floor register, so
        // its booking raises Minimum SOC to the chosen floor for the window.
        assert_eq!(
            export_stop_soc(DeviceType::ACCoupled, Some(4), 35),
            35,
            "no per-slot register: the booking holds it in the reserve"
        );
        assert_eq!(export_stop_soc(DeviceType::Gen2Hybrid, Some(12), 35), 35);
        assert_eq!(
            export_stop_soc(DeviceType::Gen3Hybrid, Some(4), 35),
            35,
            "per-slot floor: the configured level"
        );
        assert_eq!(export_stop_soc(DeviceType::ThreePhase, Some(4), 20), 20);
    }

    #[test]
    fn a_reserve_that_already_stops_higher_wins() {
        // A booking never lowers a reserve: with 45% set, a 20% floor exports
        // to 45%.
        assert_eq!(export_stop_soc(DeviceType::ACCoupled, Some(45), 20), 45);
        assert_eq!(export_stop_soc(DeviceType::Gen2Hybrid, Some(45), 20), 45);
        // An unread or impossible reserve falls back to the floor the booking
        // will write, rather than promising a level nobody set.
        assert_eq!(export_stop_soc(DeviceType::ACCoupled, None, 20), 20);
        assert_eq!(export_stop_soc(DeviceType::ACCoupled, Some(0), 20), 20);
        assert_eq!(export_stop_soc(DeviceType::ACCoupled, Some(101), 20), 20);
    }

    #[test]
    fn the_started_message_names_where_the_export_stops() {
        let mut e = event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00");
        e.source = format!("{SESSION_SOURCE_PREFIX}9");
        assert_eq!(
            export_started_detail(&e, 20),
            "Slot 1 is exporting until 19:00, down to 20%. \
             It goes back to its previous setting afterwards."
        );
    }

    // ---- Review of #446 ----

    /// Ack every completion-backed write batch queued so far, as the poll loop
    /// would, without waiting for any task.
    async fn ack_pending(state: &Arc<AppState>) {
        let mut pending = state.pending_writes.lock().await;
        for batch in pending.iter_mut() {
            if let Some(tx) = batch.completion.take() {
                let _ = tx.send(WriteOutcome::Ok);
            }
        }
    }

    /// Hold the floor at the start of a window on an AC-coupled inverter and
    /// read the raised reserve back.
    async fn holding_state() -> Arc<AppState> {
        let state = reserve_state(DeviceType::ACCoupled, 4).await;
        seed_schedule(&state, false, vec![]).await;
        store(vec![event("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00")]);
        set_clock(&state, "2026-10-17 17:55").await;
        run_tick(&state).await;
        read_back_reserve(&state, 20).await;
        state
    }

    async fn user_saves_slot_1(state: &Arc<AppState>) {
        let s = state.clone();
        let (status, _) = drive(
            state,
            async move {
                crate::server::api::set_discharge_slot(
                    axum::extract::State(s),
                    axum::response::Json(serde_json::json!({
                        "slot": 1, "enabled": true,
                        "start_hour": 20, "start_minute": 0,
                        "end_hour": 21, "end_minute": 0, "target_soc": 50
                    })),
                )
                .await
            },
            WriteOutcome::Ok,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
    }

    #[tokio::test]
    async fn editing_the_slot_mid_window_still_returns_the_reserve_the_booking_raised() {
        with_isolated_config_dir_async(|| async {
            let state = holding_state().await;
            user_saves_slot_1(&state).await;
            set_clock(&state, "2026-10-17 18:10").await;
            run_tick(&state).await;

            set_clock(&state, "2026-10-17 19:05").await;
            run_tick(&state).await;

            let ev = stored("e1");
            assert_eq!(ev.state, ExportOnceState::Done);
            assert!(
                reserve_written(&state, 4).await,
                "Minimum SOC goes back to the user's 4%: {:?}",
                queued_writes(&state).await
            );
            let slot = desired_slot(&state, 0).await;
            assert_eq!(
                (slot.start_hour, slot.end_hour, slot.target_soc),
                (20, 21, 50),
                "and the slot is still as they set it"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn waiting_for_another_control_does_not_use_up_the_restore_attempts() {
        with_isolated_config_dir_async(|| async {
            use crate::inverter::state_machines::LoadLimiterState;
            let state = holding_state().await;
            *state.load_limiter_state.lock().await = LoadLimiterState::Paused;

            // Far longer than the 15 attempts a failing write gets.
            for minute in 1..=40 {
                set_clock(&state, &format!("2026-10-17 19:{minute:02}")).await;
                run_tick(&state).await;
            }
            let waiting = stored("e1");
            assert_eq!(waiting.state, ExportOnceState::Active);
            assert_eq!(waiting.reserve_attempts, 0, "waiting is not a failure");
            assert_eq!(
                waiting.original.expect("original").reserve,
                Some(4),
                "the user's reserve is still owed"
            );

            *state.load_limiter_state.lock().await = LoadLimiterState::Idle;
            set_clock(&state, "2026-10-17 19:41").await;
            run_tick(&state).await;

            let ev = stored("e1");
            assert_eq!(ev.state, ExportOnceState::Done);
            assert!(reserve_written(&state, 4).await);
            assert!(
                !ev.note.unwrap_or_default().contains("by hand"),
                "nothing was given up"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_restore_that_keeps_failing_gives_up_with_one_alert_of_its_own() {
        with_isolated_config_dir_async(|| async {
            let mock = NtfyMock::spawn().await;
            let state = reserve_state(DeviceType::ACCoupled, 4).await;
            alerts_to(&state, &mock).await;
            seed_schedule(&state, false, vec![]).await;
            store(vec![session_export("e1", 1)]);
            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;
            read_back_reserve(&state, 20).await;

            for minute in 1..=i64::from(MAX_RESERVE_RESTORE_ATTEMPTS) {
                set_clock(&state, &format!("2026-10-17 19:{minute:02}")).await;
                let s = state.clone();
                drive(&state, async move { tick(&s).await }, failing()).await;
            }
            let ev = stored("e1");
            assert_eq!(
                ev.original.expect("original").reserve,
                None,
                "after the budget HEM lets go"
            );
            assert!(ev.note.unwrap_or_default().contains("by hand"));

            // The slot then comes back on its own.
            set_clock(&state, "2026-10-17 19:20").await;
            run_tick(&state).await;
            assert_eq!(stored("e1").state, ExportOnceState::Done);

            let alerts = mock.alerts_after(3).await;
            assert_eq!(alerts.len(), 3, "started, reserve, finished: {alerts:?}");
            // Each alert goes out on its own task, so under load they can
            // arrive in either order: match them by content, not position.
            let reserve: Vec<_> = alerts
                .iter()
                .filter(|a| a.contains("Minimum SOC"))
                .collect();
            assert_eq!(reserve.len(), 1, "one reserve alert: {alerts:?}");
            assert!(
                !reserve[0].contains("export finished"),
                "the reserve alert is not another 'finished': {}",
                reserve[0]
            );
            assert_eq!(
                alerts
                    .iter()
                    .filter(|a| a.contains("export finished"))
                    .count(),
                1,
                "{alerts:?}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_booking_owns_minimum_soc_from_the_moment_it_raises_it() {
        with_isolated_config_dir_async(|| async {
            // Raised at 17:55 for an 18:00 window: already owned.
            let state = holding_state().await;
            assert!(holds_reserve_floor_excluding(&state, None).await);
            assert!(!holds_reserve_floor_excluding(&state, Some("e1")).await);

            // And still owned past the window's end until it has been put back.
            set_clock(&state, "2026-10-17 19:01").await;
            assert!(holds_reserve_floor_excluding(&state, None).await);
        })
        .await;
    }

    /// Review of #446: the tick-driven floor writes must hold the action lock
    /// like every other path, or a cancel can finish the booking mid-write.
    #[tokio::test]
    async fn cancelling_while_the_floor_is_being_raised_still_returns_the_reserve() {
        with_isolated_config_dir_async(|| async {
            let state = reserve_state(DeviceType::ACCoupled, 4).await;
            seed_schedule(&state, false, vec![]).await;
            store(vec![ExportOnceEvent {
                applied: true,
                ..active("e1", 1, "2026-10-17 18:00", "2026-10-17 19:00", true)
            }]);
            set_clock(&state, "2026-10-17 18:01").await;

            // The floor write is queued and waiting for the inverter.
            let raising = {
                let s = state.clone();
                tokio::spawn(async move { confirm_reserve_floors(&s).await })
            };
            while queued_writes(&state).await.is_empty() {
                tokio::task::yield_now().await;
            }

            // The user cancels in that window.
            let cancelling = {
                let s = state.clone();
                tokio::spawn(async move { cancel_event(&s, "e1").await })
            };
            for _ in 0..30 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(
                !cancelling.is_finished(),
                "the cancel waits for the write in flight"
            );

            // The inverter takes the raise and the poll loop reads it back.
            ack_pending(&state).await;
            raising.await.unwrap();
            read_back_reserve(&state, 20).await;
            while !cancelling.is_finished() {
                ack_pending(&state).await;
                tokio::task::yield_now().await;
            }
            cancelling.await.unwrap().expect("cancelled");

            assert_eq!(stored("e1").state, ExportOnceState::Cancelled);
            assert_eq!(
                queued_writes(&state)
                    .await
                    .iter()
                    .filter(
                        |(address, _)| *address == crate::modbus::registers::HR_BATTERY_SOC_RESERVE
                    )
                    .map(|(_, value)| *value)
                    .collect::<Vec<_>>(),
                vec![20, 4],
                "raised, then given back"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_refused_re_assert_is_not_retried_on_every_tick() {
        with_isolated_config_dir_async(|| async {
            let state = holding_state().await;
            // Something outside HEM drops Minimum SOC, and the inverter then
            // refuses the write that raises it back.
            read_back_reserve(&state, 4).await;
            set_clock(&state, "2026-10-17 18:30").await;
            let s = state.clone();
            let (_, first) = drive_counting(&state, async move { tick(&s).await }, failing()).await;
            assert!(first > 0, "the first re-assert reaches the inverter");

            set_clock(&state, "2026-10-17 18:31").await;
            let s = state.clone();
            let (_, again) = drive_counting(&state, async move { tick(&s).await }, failing()).await;
            assert_eq!(again, 0, "a refusal is not retried every tick");
            let ev = stored("e1");
            assert!(ev.floor_refused);
            assert!(
                ev.note.unwrap_or_default().contains("Minimum SOC"),
                "the page says the floor is no longer held"
            );
            assert_eq!(
                ev.original.expect("original").reserve,
                Some(4),
                "the user's reserve is still what goes back"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn the_started_alert_names_the_floor_the_booking_holds() {
        with_isolated_config_dir_async(|| async {
            let mock = NtfyMock::spawn().await;
            let state = reserve_state(DeviceType::ACCoupled, 4).await;
            alerts_to(&state, &mock).await;
            seed_schedule(&state, false, vec![]).await;
            // The setting moved on after this booking was made.
            crate::settings::Settings::update(|s| s.octopus_sessions_export_floor_soc = 35)
                .unwrap();
            store(vec![session_export("e1", 1)]);

            set_clock(&state, "2026-10-17 17:55").await;
            run_tick(&state).await;
            let alerts = mock.alerts_after(1).await;
            assert!(
                alerts[0].contains("down to 20%"),
                "the booking's own floor, not the setting's: {}",
                alerts[0]
            );
        })
        .await;
    }
}
