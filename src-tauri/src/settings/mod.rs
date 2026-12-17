//! Application settings with file-based persistence.
//!
//! Settings are saved as JSON to `~/.givenergy-local/settings.json`
//! (`%USERPROFILE%\.givenergy-local\settings.json` on Windows).
//! Override with the `GIVENERGY_LOCAL_CONFIG_DIR` environment variable.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::inverter::model::ScheduleSlot;

/// Serializes concurrent saves so two async tasks don't race on the same
/// temp file name. Without this, `save()` could fail with "No such file or
/// directory" when the temp was already renamed by another save.
static SETTINGS_LOCK: Mutex<()> = Mutex::new(());

/// Recover the guard from a poisoned mutex instead of turning one panicking
/// settings writer into a permanent outage for all later saves. The settings
/// lock only protects the read-modify-write transaction; after a panic, the
/// underlying value is still the unit marker and is safe to reuse.
fn recover_lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| {
        tracing::error!("Settings lock poisoned; recovering the underlying lock");
        poisoned.into_inner()
    })
}

fn settings_lock() -> std::sync::MutexGuard<'static, ()> {
    recover_lock(&SETTINGS_LOCK)
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<(), String> {
    fs::File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|e| format!("Failed to sync settings directory: {e}"))
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> Result<(), String> {
    // Windows does not support opening a directory as a regular File for
    // fsync. The temporary file is still flushed before the atomic replace.
    Ok(())
}

/// Test-only fault injection: how many upcoming [`Settings::update`] calls
/// must fail with an error before real persistence resumes. Lets endpoint
/// tests drive the persistence-failure branches (schedule rollback, physical
/// write compensation) deterministically. Always zero outside `cfg(test)`.
#[cfg(test)]
pub(crate) static TEST_UPDATE_FAILURES_PENDING: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

/// RAII guard for [`TEST_UPDATE_FAILURES_PENDING`]: arms `count` injected
/// failures and always disarms itself on drop (including panics), so leaked
/// state can never poison unrelated tests.
#[cfg(test)]
pub(crate) struct InjectUpdateFailures;

#[cfg(test)]
impl InjectUpdateFailures {
    pub(crate) fn arm(count: u32) -> Self {
        TEST_UPDATE_FAILURES_PENDING.store(count, std::sync::atomic::Ordering::Release);
        InjectUpdateFailures
    }

    /// How many injected failures remain (tests assert on this to prove the
    /// injection actually fired).
    pub(crate) fn remaining() -> u32 {
        TEST_UPDATE_FAILURES_PENDING.load(std::sync::atomic::Ordering::Acquire)
    }
}

#[cfg(test)]
impl Drop for InjectUpdateFailures {
    fn drop(&mut self) {
        TEST_UPDATE_FAILURES_PENDING.store(0, std::sync::atomic::Ordering::Release);
    }
}

/// A single tariff time window with a rate in £/kWh.
///
/// The day is tiled by an ordered list of these slots covering `[00:00, 23:59]`.
/// The `end` field may be `"23:59"` (internally minute 1439) for the final
/// slot — that slot is **inclusive** on both ends, so `23:59` covers minute
/// 1439 (the last minute of the day). All earlier slots use the half-open
/// convention `[start, end)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TariffSlot {
    /// Start time in "HH:MM" format (24h).
    pub start: String,
    /// End time in "HH:MM" format (24h). Use "23:59" for the final slot
    /// (inclusive — covers minute 1439). Intermediate slots are half-open,
    /// so e.g. "05:30" means up-to-but-not-including 05:30.
    pub end: String,
    /// Electricity rate in £/kWh for this window.
    pub rate: f64,
}

/// Tariff configuration as a list of time windows, each with its own price.
///
/// This generalizes the previous fixed peak/off-peak model to support any
/// time-of-use tariff (Octopus Flux, Cosy, Agile, flat, etc.). The day is
/// tiled by an ascending list of [`TariffSlot`]s. All slots except the last
/// are half-open `[start, end)`; the final slot is closed `[start, end]`,
/// using `"23:59"` (minute 1439) so it covers the very last minute of the
/// day. See [`rate_for_minutes`](Self::rate_for_minutes) for the lookup
/// logic.
///
/// **Backward compatibility:** a custom `Deserialize` accepts both the old
/// shape (`peak_rate`, `off_peak_rate`, `off_peak_start`, `off_peak_end`)
/// and the new shape (`slots`). Old files are migrated to slots that
/// reproduce the exact previous behaviour, including midnight-crossing
/// windows. After the first save, only the new `slots` shape is written.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TariffConfig {
    /// Time windows in ascending order by start, tiling `[00:00, 23:59]`.
    pub slots: Vec<TariffSlot>,
}

impl Default for TariffConfig {
    fn default() -> Self {
        // Same default rates as the previous peak/off-peak model:
        //   peak 28.5p/kWh, off-peak 9p/kWh, off-peak 00:30–05:30.
        Self {
            slots: vec![
                TariffSlot {
                    start: "00:00".to_string(),
                    end: "00:30".to_string(),
                    rate: 0.285,
                },
                TariffSlot {
                    start: "00:30".to_string(),
                    end: "05:30".to_string(),
                    rate: 0.09,
                },
                // Final slot: end is inclusive so "23:59" covers minute 1439
                // (the last minute of the day). Half-hour granularity means
                // there's no cleaner real-time representation.
                TariffSlot {
                    start: "05:30".to_string(),
                    end: "23:59".to_string(),
                    rate: 0.285,
                },
            ],
        }
    }
}

/// Where Energy Tariffs come from (issue #455).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TariffSource {
    /// Followed from the rates Octopus charges.
    Octopus,
    /// Typed in by hand. Also what any value this version doesn't know reads
    /// as, so a settings file from a newer version still loads.
    #[default]
    #[serde(other)]
    Manual,
}

/// The tariff code of each part the last Octopus fill wrote (issue #455).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OctopusTariffApplied {
    #[serde(default)]
    pub import: Option<String>,
    #[serde(default)]
    pub export: Option<String>,
    #[serde(default)]
    pub gas: Option<String>,
    /// Unix seconds when a fill last changed a setting.
    #[serde(default)]
    pub at: Option<i64>,
}

/// Parse a `"HH:MM"` time string into minutes since midnight.
/// Returns `None` if the string is malformed. `"23:59"` → 1439 (no
/// `"24:00"` — the final slot uses `"23:59"` and is treated as inclusive).
pub(crate) fn parse_hhmm_to_minutes(s: &str) -> Option<u16> {
    let mut it = s.split(':');
    let h: u16 = it.next()?.trim().parse().ok()?;
    let m: u16 = it.next()?.trim().parse().ok()?;
    if h > 23 || m > 59 {
        return None;
    }
    Some(h * 60 + m)
}

/// Look up the rate for `minutes` in slots pre-parsed by
/// [`TariffConfig::parsed_slots`]. Same rule as [`TariffConfig::rate_for_minutes`]:
/// intermediate slots are half-open `[start, end)`, the final slot is closed
/// `[start, end]` (so "23:59" covers minute 1439), and a tail gap falls back to
/// the last slot's rate. Returns `None` only for empty input.
pub fn rate_for_parsed_minutes(
    parsed: &[(Option<u16>, Option<u16>, f64)],
    minutes: u16,
) -> Option<f64> {
    if parsed.is_empty() {
        return None;
    }
    let last_idx = parsed.len() - 1;
    for (i, &(start, end, rate)) in parsed.iter().enumerate() {
        let (Some(start), Some(end)) = (start, end) else {
            continue;
        };
        if i == last_idx {
            if end >= start && minutes >= start && minutes <= end {
                return Some(rate);
            }
        } else if end > start && minutes >= start && minutes < end {
            return Some(rate);
        }
    }
    parsed.last().map(|&(_, _, rate)| rate)
}

impl TariffConfig {
    /// A flat-rate config: a single slot covering the whole day at `rate`.
    ///
    /// Used as the fallback when only the legacy scalar tariff is set (no
    /// structured `slots`), so cost calculation always has a usable config.
    pub fn flat(rate: f64) -> Self {
        TariffConfig {
            slots: vec![TariffSlot {
                start: "00:00".to_string(),
                end: "23:59".to_string(),
                rate,
            }],
        }
    }

    /// Pre-parse the slots into `(start_min, end_min, rate)` triples once
    /// (minutes since midnight; `None` for an unparseable bound), so a hot
    /// loop can price many timestamps without re-parsing the `HH:MM` strings
    /// on every reading. Pair with [`rate_for_parsed_minutes`].
    pub fn parsed_slots(&self) -> Vec<(Option<u16>, Option<u16>, f64)> {
        self.slots
            .iter()
            .map(|s| {
                (
                    parse_hhmm_to_minutes(&s.start),
                    parse_hhmm_to_minutes(&s.end),
                    s.rate,
                )
            })
            .collect()
    }

    /// The lowest usable rate in the day (finite, non-negative), or `None`
    /// with no such slot. On Intelligent Octopus Go this is the off-peak
    /// rate a smart charge's half-hours are billed at (issue #434).
    pub fn cheapest_rate(&self) -> Option<f64> {
        self.slots
            .iter()
            .map(|slot| slot.rate)
            .filter(|rate| rate.is_finite() && *rate >= 0.0)
            .min_by(f64::total_cmp)
    }

    /// Look up the rate for a given minute of the day `[0, 1440)`.
    ///
    /// Lookup = first slot whose `[start, end)` contains the minute. The
    /// **final slot** is closed `[start, end]` so its `end = "23:59"` covers
    /// minute 1439 (the last minute of the day). If no slot covers the
    /// minute (tail gap from a hand-edited/malformed file), fall back to
    /// the **last slot's rate** to defend against gaps at the end of the
    /// day. Returns `None` only when there are zero slots.
    pub fn rate_for_minutes(&self, minutes: u16) -> Option<f64> {
        rate_for_parsed_minutes(&self.parsed_slots(), minutes)
    }

    /// Validate the config for well-formedness. Returns `Ok(())` if every
    /// slot is parseable, rates are finite non-negative numbers, and the
    /// slots tile the full day contiguously (first starts at 00:00, last
    /// ends at 23:59, no gaps or overlaps). Returns `Err(msg)` with a
    /// human-readable description of the first failure otherwise.
    ///
    /// This is the server-side counterpart to the frontend's
    /// `validateTariffConfig` — both must stay in sync. Mirroring the rules
    /// here means a hand-edited `settings.json` or a direct API call
    /// cannot poison the rate lookup.
    pub fn validate(&self) -> Result<(), String> {
        if self.slots.is_empty() {
            return Err("at least one tariff window is required".into());
        }

        // Parse + per-slot checks.
        let parsed: Vec<(u16, u16)> = self
            .slots
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let start = parse_hhmm_to_minutes(&s.start);
                let end = parse_hhmm_to_minutes(&s.end);
                match (start, end) {
                    (Some(s), Some(e)) if s <= e => Ok((s, e)),
                    (Some(_), Some(_)) => Err(format!(
                        "slot {}: end ({}) must be at or after start ({})",
                        i + 1,
                        s.end,
                        s.start
                    )),
                    (None, _) => Err(format!(
                        "slot {}: start (\"{}\") is not a valid HH:MM time",
                        i + 1,
                        s.start
                    )),
                    (_, None) => Err(format!(
                        "slot {}: end (\"{}\") is not a valid HH:MM time",
                        i + 1,
                        s.end
                    )),
                }
            })
            .collect::<Result<Vec<_>, _>>()?;

        for (i, slot) in self.slots.iter().enumerate() {
            if !slot.rate.is_finite() {
                return Err(format!("slot {}: rate must be a finite number", i + 1));
            }
            if slot.rate < 0.0 {
                return Err(format!("slot {}: rate cannot be negative", i + 1));
            }
        }

        // First slot must start at 00:00.
        if parsed[0].0 != 0 {
            return Err(format!(
                "slot 1: must start at 00:00 (currently {})",
                self.slots[0].start
            ));
        }
        // Last slot must end at 23:59 (inclusive end-of-day marker).
        const LAST_MIN: u16 = 23 * 60 + 59;
        let last = parsed.last().unwrap();
        if last.1 != LAST_MIN {
            return Err(format!(
                "slot {}: must end at 23:59 (currently {})",
                self.slots.len(),
                self.slots.last().unwrap().end
            ));
        }
        // Contiguous tiling: each slot's start == previous slot's end.
        for i in 1..parsed.len() {
            let prev_end = parsed[i - 1].1;
            let curr_start = parsed[i].0;
            if curr_start > prev_end {
                return Err(format!(
                    "gap between slot {} (ends {}) and slot {} (starts {}): windows must cover the full 24 hours contiguously",
                    i,
                    self.slots[i - 1].end,
                    i + 1,
                    self.slots[i].start
                ));
            }
            if curr_start < prev_end {
                return Err(format!(
                    "slot {} (starts {}) overlaps slot {} (ends {})",
                    i + 1,
                    self.slots[i].start,
                    i,
                    self.slots[i - 1].end
                ));
            }
        }

        Ok(())
    }
}

// --- Custom Deserialize: accept both legacy (peak/off-peak) and new (slots) ---

impl<'de> serde::Deserialize<'de> for TariffConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Shape {
            /// New shape: explicit list of time windows.
            New { slots: Vec<TariffSlot> },
            /// Legacy shape: two scalars + one off-peak window.
            Legacy {
                peak_rate: f64,
                off_peak_rate: f64,
                off_peak_start: String,
                off_peak_end: String,
            },
        }

        match Shape::deserialize(deserializer)? {
            Shape::New { slots } => {
                if slots.is_empty() {
                    // Empty slots list → use default (safe fallback).
                    Ok(TariffConfig::default())
                } else {
                    Ok(TariffConfig { slots })
                }
            }
            Shape::Legacy {
                peak_rate,
                off_peak_rate,
                off_peak_start,
                off_peak_end,
            } => {
                // Synthesize slots that reproduce the exact legacy behaviour.
                let slots =
                    legacy_to_slots(peak_rate, off_peak_rate, &off_peak_start, &off_peak_end);
                tracing::info!(
                    peak_rate,
                    off_peak_rate,
                    off_peak_start,
                    off_peak_end,
                    n_slots = slots.len(),
                    "Migrated legacy tariff config to slots"
                );
                Ok(TariffConfig { slots })
            }
        }
    }
}

/// Convert legacy peak/off-peak fields into a tiled list of slots.
///
/// Two cases:
/// - `start <= end` (normal off-peak inside the day):
///   `[00:00→start]=peak`, `[start→end]=off_peak`, `[end→23:59]=peak`
/// - `start > end` (crosses midnight):
///   `[00:00→end]=off_peak`, `[end→start]=peak`, `[start→23:59]=off_peak`
///
/// Adjacent slots with the same rate are merged so the output is minimal.
fn legacy_to_slots(
    peak_rate: f64,
    off_peak_rate: f64,
    off_peak_start: &str,
    off_peak_end: &str,
) -> Vec<TariffSlot> {
    let start = parse_hhmm_to_minutes(off_peak_start);
    let end = parse_hhmm_to_minutes(off_peak_end);

    let (op_start, op_end) = match (start, end) {
        (Some(s), Some(e)) => (s, e),
        // Malformed times → can't determine the window, emit a flat day at peak.
        _ => {
            tracing::warn!(
                off_peak_start,
                off_peak_end,
                "Legacy tariff has unparseable off-peak times, using flat peak rate"
            );
            return vec![TariffSlot {
                start: "00:00".to_string(),
                end: "23:59".to_string(),
                rate: peak_rate,
            }];
        }
    };

    // Build raw segments as (start_minute, end_minute, rate).
    // 23:59 is the latest representable end-of-day clock time; the final
    // slot is treated as inclusive in `rate_for_minutes`.
    const LAST_MIN: u16 = 23 * 60 + 59; // 1439
    let raw: Vec<(u16, u16, f64)> = if op_start <= op_end {
        // Normal: off-peak is inside the day.
        vec![
            (0, op_start, peak_rate),
            (op_start, op_end, off_peak_rate),
            (op_end, LAST_MIN, peak_rate),
        ]
    } else {
        // Crosses midnight: off-peak wraps around.
        vec![
            (0, op_end, off_peak_rate),
            (op_end, op_start, peak_rate),
            (op_start, LAST_MIN, off_peak_rate),
        ]
    };

    // Convert to TariffSlot strings, then merge adjacent same-rate slots.
    let mut slots: Vec<TariffSlot> = raw
        .into_iter()
        .filter(|(s, e, _)| *s < *e) // drop zero-length segments
        .map(|(s, e, r)| TariffSlot {
            start: minutes_to_hhmm(s),
            end: minutes_to_hhmm(e),
            rate: r,
        })
        .collect();

    // Merge adjacent slots with the same rate (e.g. peak before and after
    // a normal off-peak window collapses into one peak slot spanning
    // 00:00→start + end→23:59 when the off-peak window is in the middle).
    let mut merged: Vec<TariffSlot> = Vec::with_capacity(slots.len());
    for slot in slots.drain(..) {
        if let Some(last) = merged.last_mut() {
            if (last.rate - slot.rate).abs() < 1e-12 && last.end == slot.start {
                last.end = slot.end;
                continue;
            }
        }
        merged.push(slot);
    }

    if merged.is_empty() {
        // Shouldn't happen, but defend against degenerate input.
        return vec![TariffSlot {
            start: "00:00".to_string(),
            end: "23:59".to_string(),
            rate: peak_rate,
        }];
    }

    // Ensure the first slot starts at 00:00.
    if merged[0].start != "00:00" {
        merged.insert(
            0,
            TariffSlot {
                start: "00:00".to_string(),
                end: merged[0].start.clone(),
                rate: peak_rate,
            },
        );
    }
    // Ensure the last slot ends at 23:59 (inclusive — covers minute 1439).
    if merged.last().unwrap().end != "23:59" {
        merged.last_mut().unwrap().end = "23:59".to_string();
    }

    merged
}

/// Convert minutes-since-midnight to "HH:MM" string. Minutes are clamped
/// to `[0, 1439]` so `"23:59"` (1439) is the maximum representable clock
/// time — the final tariff slot's inclusive end.
fn minutes_to_hhmm(minutes: u16) -> String {
    let clamped = minutes.min(23 * 60 + 59);
    let h = clamped / 60;
    let m = clamped % 60;
    format!("{h:02}:{m:02}")
}

/// A cosy charging slot stored locally (not written to inverter registers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CosySlot {
    /// Whether the slot is enabled.
    pub enabled: bool,
    /// Start hour (0-23).
    pub start_hour: u8,
    /// Start minute (0-59).
    pub start_minute: u8,
    /// End hour (0-23).
    pub end_hour: u8,
    /// End minute (0-59).
    pub end_minute: u8,
    /// Target SOC for charging (4-100%).
    pub target_soc: u8,
}

impl Default for CosySlot {
    fn default() -> Self {
        Self {
            enabled: false,
            start_hour: 0,
            start_minute: 0,
            end_hour: 0,
            end_minute: 0,
            target_soc: 100,
        }
    }
}

impl CosySlot {
    /// Check whether a given time in minutes since midnight falls within
    /// this slot, handling slots that cross midnight (e.g. 22:00-05:00).
    pub fn contains_minutes(&self, now_minutes: u16) -> bool {
        if !self.enabled {
            return false;
        }
        let start = self.start_hour as u16 * 60 + self.start_minute as u16;
        let end = self.end_hour as u16 * 60 + self.end_minute as u16;
        if start == end {
            // Zero-length slot — a no-op. Review H9: without this guard,
            // `start == end` fell into the midnight-crossing branch where
            // `now >= start || now < end` is always true, so a slot left
            // at its 00:00/00:00 defaults force-charged the battery all
            // day. Matches the write-side convention that 00:00–00:00
            // means "disabled".
            return false;
        }
        if end < start {
            // Crosses midnight (e.g. 22:00-05:00)
            now_minutes >= start || now_minutes < end
        } else {
            now_minutes >= start && now_minutes < end
        }
    }
}

/// Check if the current time falls within any enabled Cosy slot.
/// Returns the target SOC of the first matching slot, or `None` if no slot matches.
pub fn cosy_active_slot(now_minutes: u16, slots: &[CosySlot]) -> Option<u8> {
    for slot in slots {
        if slot.contains_minutes(now_minutes) {
            return Some(slot.target_soc);
        }
    }
    None
}

/// Find the next upcoming enabled Cosy slot after `now_minutes`.
///
/// Returns `(slot_index, &CosySlot, minutes_until_start)`. Scans today first,
/// then wraps around midnight to check the next day. Returns `None` if there
/// are no enabled slots at all.
pub fn find_next_cosy_slot<'a>(
    now_minutes: u16,
    slots: &'a [CosySlot],
) -> Option<(usize, &'a CosySlot, u16)> {
    let enabled: Vec<(usize, &CosySlot)> = slots
        .iter()
        .enumerate()
        .filter(|(_, s)| s.enabled && (s.start_hour, s.start_minute) != (s.end_hour, s.end_minute))
        .collect();
    if enabled.is_empty() {
        return None;
    }

    let now = now_minutes as i32;
    let day_minutes: i32 = 24 * 60;

    let mut best: Option<(usize, &'a CosySlot, i32)> = None;
    for (idx, slot) in &enabled {
        let start = slot.start_hour as i32 * 60 + slot.start_minute as i32;
        // Minutes until this slot starts (may wrap past midnight).
        let until = (start - now).rem_euclid(day_minutes);
        // If the slot is currently active, `until` would be 0 and we should
        // skip it — we want the NEXT slot, not the current one.
        if slot.contains_minutes(now_minutes) {
            continue;
        }
        match best {
            None => best = Some((*idx, *slot, until)),
            Some((_, _, best_until)) if until < best_until => {
                best = Some((*idx, *slot, until));
            }
            _ => {}
        }
    }
    best.map(|(idx, slot, until)| (idx, slot, until as u16))
}

/// Automatic `history.db` backups (issue #379). Every field carries a serde
/// default so a `settings.json` written before this shipped loads unchanged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryBackupConfig {
    /// Take scheduled backups. On by default.
    #[serde(default = "default_history_backup_enabled")]
    pub enabled: bool,
    /// Directory for backups. Empty means `backups/` in the config
    /// directory, which is created on demand; a directory the user chose
    /// (a NAS mount, say) must already exist, so an unmounted share fails
    /// loudly rather than filling the local disk under the mount point.
    #[serde(default)]
    pub destination: String,
    /// How many backups to keep; older ones are deleted after a good backup.
    #[serde(default = "default_history_backup_keep")]
    pub keep: u32,
    /// Hours between scheduled backups.
    #[serde(default = "default_history_backup_interval_hours")]
    pub interval_hours: u32,
    /// Also copy `settings.json`. Off by default: it holds plaintext
    /// credentials (Octopus API key, alert channel tokens), and backups may
    /// live on shared storage.
    #[serde(default)]
    pub include_settings: bool,
}

pub const HISTORY_BACKUP_KEEP_MAX: u32 = 365;
pub const HISTORY_BACKUP_INTERVAL_HOURS_MAX: u32 = 24 * 7;

fn default_history_backup_enabled() -> bool {
    true
}

/// Three copies: enough to step back past a bad one without quietly taking
/// many times the database's size on a small disk.
fn default_history_backup_keep() -> u32 {
    3
}

fn default_history_backup_interval_hours() -> u32 {
    24
}

impl Default for HistoryBackupConfig {
    fn default() -> Self {
        Self {
            enabled: default_history_backup_enabled(),
            destination: String::new(),
            keep: default_history_backup_keep(),
            interval_hours: default_history_backup_interval_hours(),
            include_settings: false,
        }
    }
}

/// Local weather integration settings.
///
/// Drives the optional Phase-2 weather fetcher (Open-Meteo forecast for
/// current conditions, Open-Meteo archive for historical backfill). Every
/// field carries `#[serde(default)]` so a `settings.json` written before
/// this feature shipped loads unchanged — see the `legacy_*` tests in
/// this module.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WeatherConfig {
    /// Master toggle. When false the fetcher skips every cycle and the
    /// History tab shows the standard "No data available" empty state.
    #[serde(default)]
    pub enabled: bool,
    /// User-entered postcode (display only; we re-resolve to lat/lon on
    /// enable and store the coords). Persisted so the Settings UI can
    /// show what the user originally typed.
    #[serde(default)]
    pub postcode: String,
    /// Resolved latitude. Populated by the backend after a successful
    /// postcode lookup, or by manual coordinate entry.
    #[serde(default)]
    pub latitude: Option<f64>,
    /// Resolved longitude. See `latitude`.
    #[serde(default)]
    pub longitude: Option<f64>,
    /// Last calendar date (UTC) that the backfill loop has fully
    /// populated. The loop advances this by one day per successful
    /// monthly chunk, so a crash mid-backfill resumes from the last
    /// completed month on next launch.
    #[serde(default)]
    pub last_backfill_completed: Option<chrono::NaiveDate>,
    /// URL of the Open-Meteo *forecast* endpoint. Defaults to the
    /// free non-commercial API; a self-hosted instance can be configured
    /// here. The archive endpoint is derived by swapping `api.` for
    /// `archive-api.`.
    #[serde(default = "default_open_meteo_base_url")]
    pub open_meteo_base_url: String,
}

impl Default for WeatherConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            postcode: String::new(),
            latitude: None,
            longitude: None,
            last_backfill_completed: None,
            open_meteo_base_url: default_open_meteo_base_url(),
        }
    }
}

pub(crate) fn default_open_meteo_base_url() -> String {
    "https://api.open-meteo.com".to_string()
}

pub(crate) fn default_forecast_charge_efficiency() -> f64 {
    0.9
}

pub(crate) fn default_forecast_discharge_efficiency() -> f64 {
    0.95
}

pub(crate) fn default_forecast_min_soc_pct() -> f64 {
    20.0
}

pub(crate) fn default_forecast_heating_base_temp_c() -> f64 {
    crate::forecast::temperature::DEFAULT_HEATING_BASE_TEMP_C
}

pub(crate) fn default_forecast_plan_auto_apply_lead_minutes() -> u16 {
    30
}

/// A snapshot of a single discharge schedule slot, persisted to settings
/// so the user's pre-Eco schedule can be restored when they switch back
/// to Timed mode.
///
/// Mirrors [`crate::inverter::model::ScheduleSlot`] field-for-field but
/// lives in `settings/` to avoid a circular dependency (the settings
/// module is loaded by the inverter module, not the other way around).
/// Keep the two structs in sync — adding a field to `ScheduleSlot` should
/// be reflected here. See issue #137.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DischargeSlotBackup {
    /// Whether the slot is active.
    pub enabled: bool,
    /// Start hour (0-23).
    pub start_hour: u8,
    /// Start minute (0-59).
    pub start_minute: u8,
    /// End hour (0-23).
    pub end_hour: u8,
    /// End minute (0-59).
    pub end_minute: u8,
    /// Target SOC (from separate register, min 4 to protect battery).
    pub target_soc: u8,
}

impl From<&crate::inverter::model::ScheduleSlot> for DischargeSlotBackup {
    fn from(slot: &crate::inverter::model::ScheduleSlot) -> Self {
        Self {
            enabled: slot.enabled,
            start_hour: slot.start_hour,
            start_minute: slot.start_minute,
            end_hour: slot.end_hour,
            end_minute: slot.end_minute,
            target_soc: slot.target_soc,
        }
    }
}

impl From<DischargeSlotBackup> for crate::inverter::model::ScheduleSlot {
    fn from(backup: DischargeSlotBackup) -> Self {
        Self {
            enabled: backup.enabled,
            start_hour: backup.start_hour,
            start_minute: backup.start_minute,
            end_hour: backup.end_hour,
            end_minute: backup.end_minute,
            target_soc: backup.target_soc,
        }
    }
}

/// Which sides of the inverter the Agile Octopus mode drives.
///
/// Replaces the old boolean `agile_enabled` flag with three explicit
/// modes plus an "off" sentinel:
///
/// - `Off` — Agile is disabled; the inverter obeys the user's manual
///   charge/discharge schedule (the "Standard" mode on the front-end).
/// - `Full` — prices drive both charging (cheap windows) and discharging
///   (expensive windows). Same as the pre-existing `agile_enabled = true`
///   behaviour.
/// - `ChargeOnly` — prices drive charging only; the user's discharge
///   schedule keeps full control of the discharge side. The discharge
///   schedule section remains visible on the Control page but is
///   rendered greyed out with a "controlled by manual timer" label.
/// - `DischargeOnly` — symmetric: prices drive discharging only; the
///   user's charge schedule keeps full control of the charge side.
///
/// The variant serialises as `"off" | "full" | "charge_only" |
/// "discharge_only"` (snake_case). Default is `Off`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgileScope {
    #[default]
    Off,
    Full,
    ChargeOnly,
    DischargeOnly,
}

impl AgileScope {
    /// True when this scope is enabled in any direction.
    pub fn is_enabled(self) -> bool {
        !matches!(self, AgileScope::Off)
    }

    /// True when this scope drives the charge side (cheap-window force
    /// charge). True for `Full` and `ChargeOnly`.
    pub fn owns_charge(self) -> bool {
        matches!(self, AgileScope::Full | AgileScope::ChargeOnly)
    }

    /// True when this scope drives the discharge side (expensive-window
    /// export). True for `Full` and `DischargeOnly`.
    pub fn owns_discharge(self) -> bool {
        matches!(self, AgileScope::Full | AgileScope::DischargeOnly)
    }

    /// Back-compat shim for the legacy `agile_enabled: bool` wire field.
    /// `enabled = scope != Off` so existing frontends that read the
    /// boolean keep working unchanged.
    pub fn as_enabled(self) -> bool {
        self.is_enabled()
    }
}

/// How the Planner sizes the overnight grid charge (issue #359).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStrategy {
    /// The shortest full-rate slot that keeps the battery above the
    /// minimum, then back to Eco for the rest of the cheap window — the
    /// issue #283 planner, unchanged.
    #[default]
    MinSoc,
    /// A slot spanning the whole cheap window with the lowest target SOC
    /// that lasts until the next one: the inverter charges to the target,
    /// then holds it while the grid supplies the house until the window
    /// ends, so the battery isn't charged only to be drained at the cheap
    /// rate.
    HoldWindow,
    /// The hold strategy at whichever target costs least over the cycle
    /// (issue #359): charge further at the cheap rate whenever that
    /// replaces dearer grid import later, up to what the window and the
    /// battery can hold. Plans against the low solar estimate, so a
    /// forecast that doesn't show up costs less.
    Cheapest,
}

/// Read a field leniently: a value this version can't read falls back to
/// the default instead of failing the whole settings file. Used for
/// `forecast_plan_strategy` (a newer build's strategy, after a downgrade)
/// and `charge_cap_hold` (an unreleased build's record shape, which loads
/// as none).
fn deserialize_or_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

/// User-facing charging mode. Existing Cosy/Agile settings remain persisted
/// separately for backwards compatibility; this enum is the unified API and
/// snapshot representation.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChargingMode {
    #[default]
    Standard,
    Cosy,
    Agile,
    AgileCharge,
    AgileDischarge,
    Adaptive,
}

/// Return the single effective charging mode from persisted settings.
pub fn charging_mode_for_settings(settings: &Settings) -> ChargingMode {
    if settings.adaptive_charge_enabled {
        ChargingMode::Adaptive
    } else if settings.cosy_enabled {
        ChargingMode::Cosy
    } else {
        match agile_scope_for_settings(settings) {
            AgileScope::Off => ChargingMode::Standard,
            AgileScope::Full => ChargingMode::Agile,
            AgileScope::ChargeOnly => ChargingMode::AgileCharge,
            AgileScope::DischargeOnly => ChargingMode::AgileDischarge,
        }
    }
}

/// A time window and SOC hysteresis policy for Adaptive Charge mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdaptiveChargePeriod {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub all_day: bool,
    #[serde(default = "default_adaptive_start_hour")]
    pub start_hour: u8,
    #[serde(default)]
    pub start_minute: u8,
    #[serde(default = "default_adaptive_end_hour")]
    pub end_hour: u8,
    #[serde(default)]
    pub end_minute: u8,
    #[serde(default = "default_adaptive_low_soc")]
    pub low_soc: u8,
    #[serde(default = "default_adaptive_recovery_soc")]
    pub recovery_soc: u8,
    #[serde(default = "default_adaptive_preferred_rate")]
    pub preferred_rate_percent: u8,
    #[serde(default = "default_adaptive_recovery_rate")]
    pub recovery_rate_percent: u8,
}

impl Default for AdaptiveChargePeriod {
    fn default() -> Self {
        Self {
            enabled: true,
            all_day: false,
            start_hour: default_adaptive_start_hour(),
            start_minute: 0,
            end_hour: default_adaptive_end_hour(),
            end_minute: 0,
            low_soc: default_adaptive_low_soc(),
            recovery_soc: default_adaptive_recovery_soc(),
            preferred_rate_percent: default_adaptive_preferred_rate(),
            recovery_rate_percent: default_adaptive_recovery_rate(),
        }
    }
}

/// Persisted Adaptive Charge policy. Four bounded periods keep the UI and
/// overlap validation predictable while covering morning/day/evening use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdaptiveChargeConfig {
    #[serde(default = "default_adaptive_periods")]
    pub periods: Vec<AdaptiveChargePeriod>,
    #[serde(default = "default_adaptive_confirmation_readings")]
    pub confirmation_readings: u32,
}

impl Default for AdaptiveChargeConfig {
    fn default() -> Self {
        Self {
            periods: default_adaptive_periods(),
            confirmation_readings: default_adaptive_confirmation_readings(),
        }
    }
}

impl AdaptiveChargeConfig {
    /// Validate bounds and reject overlapping enabled periods.
    pub fn validate(&self) -> Result<(), String> {
        if self.periods.is_empty() || !self.periods.iter().any(|period| period.enabled) {
            return Err("At least one Adaptive Charge period must be enabled".to_string());
        }
        if self.periods.len() > 4 {
            return Err("Adaptive Charge supports at most 4 periods".to_string());
        }
        if !(1..=10).contains(&self.confirmation_readings) {
            return Err("Confirmation readings must be 1-10".to_string());
        }

        let mut occupied = [false; 1440];
        for (index, period) in self.periods.iter().enumerate().filter(|(_, p)| p.enabled) {
            if period.start_hour > 23 || period.end_hour > 23 {
                return Err(format!("Period {} hour must be 0-23", index + 1));
            }
            if period.start_minute > 59 || period.end_minute > 59 {
                return Err(format!("Period {} minute must be 0-59", index + 1));
            }
            if !(4..=99).contains(&period.low_soc) {
                return Err(format!("Period {} Low SOC must be 4-99%", index + 1));
            }
            if period.recovery_soc <= period.low_soc || period.recovery_soc > 100 {
                return Err(format!(
                    "Period {} Recovery SOC must be greater than Low SOC and at most 100%",
                    index + 1
                ));
            }
            if period.preferred_rate_percent > 100 || period.recovery_rate_percent > 100 {
                return Err(format!("Period {} charge rates must be 0-100%", index + 1));
            }
            if period.recovery_rate_percent < period.preferred_rate_percent {
                return Err(format!(
                    "Period {} Recovery rate must be at least the Preferred rate",
                    index + 1
                ));
            }

            let start = period.start_hour as usize * 60 + period.start_minute as usize;
            let end = period.end_hour as usize * 60 + period.end_minute as usize;
            if !period.all_day && start == end {
                return Err(format!(
                    "Period {} start and end must differ unless All day is enabled",
                    index + 1
                ));
            }

            let covers = |minute: usize| {
                period.all_day
                    || if start < end {
                        minute >= start && minute < end
                    } else {
                        minute >= start || minute < end
                    }
            };
            for (minute, used) in occupied.iter_mut().enumerate() {
                if covers(minute) {
                    if *used {
                        return Err(format!(
                            "Adaptive Charge period {} overlaps another period",
                            index + 1
                        ));
                    }
                    *used = true;
                }
            }
        }
        Ok(())
    }
}

/// Original raw charge-limit register value captured before Adaptive Charge
/// takes ownership. Inverter identity prevents restoring it to another unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdaptiveChargeSavedLimit {
    pub inverter_serial: String,
    pub device_type_code: String,
    pub register_address: u16,
    pub raw_value: u16,
}

fn default_true() -> bool {
    true
}

fn default_adaptive_start_hour() -> u8 {
    8
}

fn default_adaptive_end_hour() -> u8 {
    17
}

fn default_adaptive_low_soc() -> u8 {
    30
}

fn default_adaptive_recovery_soc() -> u8 {
    40
}

fn default_adaptive_preferred_rate() -> u8 {
    50
}

fn default_adaptive_recovery_rate() -> u8 {
    100
}

fn default_adaptive_confirmation_readings() -> u32 {
    2
}

fn default_adaptive_periods() -> Vec<AdaptiveChargePeriod> {
    vec![AdaptiveChargePeriod::default()]
}

/// An external solar array tracked via a GivEnergy CT clamp (issue #110).
///
/// For AC-coupled systems whose panels feed a separate third-party PV
/// inverter (not a GivEnergy hybrid), the inverter's DC-input registers
/// (IR 18/20) read zero — there is no per-string solar data on the
/// GivEnergy box itself. The array's production is instead measured by a
/// CT clamp on the solar inverter's AC output, which the GivEnergy dongle
/// already polls as an external meter at device address 0x01–0x08. The
/// user labels that meter as a solar array here and enters the array's
/// rated peak capacity (kWp) so the UI can show output as a percentage of
/// its maximum, alongside the kW value.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SolarArrayConfig {
    /// CT meter device address this array is wired to (1–8). Addresses
    /// outside this range are ignored at compute time — 0x00 is the
    /// synthetic built-in grid CT, not a real clamp.
    pub meter_address: u8,
    /// Display name (e.g. "East roof", "Garage"). Empty → the UI falls
    /// back to a default label derived from the meter address.
    #[serde(default)]
    pub name: String,
    /// Rated peak capacity in kW (kWp). 0 hides the % display for this
    /// array (power is still shown).
    #[serde(default)]
    pub rated_kw: f64,
}

/// Midnight baseline for a solar CT meter's cumulative energy counters
/// (issue #277). "Today's" generation for a meter-backed solar array is
/// the delta of the meter's cumulative import/export counters since this
/// baseline, so it resets at local midnight and survives app restarts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SolarMeterBaseline {
    /// Local calendar day this baseline was captured ("YYYY-MM-DD").
    /// A different day means midnight passed: reseed from the current
    /// counters so "today" restarts at zero.
    pub day: String,
    /// Cumulative import counter at baseline (kWh).
    pub e_import_kwh: f64,
    /// Cumulative export counter at baseline (kWh).
    pub e_export_kwh: f64,
}

// ===========================================================================
// Authenticated API credential verifier (remote-API hardening U1)
// ===========================================================================

/// Stored verifier for the authenticated external API bearer key.
///
/// The secret itself is never persisted: the owner generates it once in the
/// UI (or via the local settings API), copies it into their integration, and
/// HEM keeps only a salted SHA-256 verifier plus non-secret metadata.
///
/// `version` exists so the hash scheme can be upgraded later without
/// misparsing older records; version 1 is `SHA-256(salt || secret)` hex.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiCredential {
    /// Verifier scheme version. Currently always 1.
    pub version: u8,
    /// Random per-credential salt, hex encoded.
    pub salt_hex: String,
    /// `SHA-256(salt || secret)`, hex encoded.
    pub hash_hex: String,
    /// Last four characters of the secret, so the UI can show
    /// "ends 4f2a" without holding the credential.
    pub last4: String,
    /// Creation timestamp (unix seconds). Metadata only.
    pub created_at: i64,
}

/// Length in bytes of the generated secret's random material. Encoded as
/// unpadded base64url this yields the standard 43-character secret.
const API_SECRET_BYTES: usize = 32;

/// Length in bytes of the per-credential salt.
const API_SALT_BYTES: usize = 16;

/// Generate a fresh bearer secret and its stored verifier.
///
/// The first element is the one-time secret to show the user; the second is
/// what HEM persists. The secret uses the platform CSPRNG via `getrandom`.
pub fn generate_api_credential() -> (String, ApiCredential) {
    let secret = generate_api_secret();
    let credential = ApiCredential::from_secret(&secret);
    (secret, credential)
}

/// Generate a fresh 43-character base64url secret from the CSPRNG.
fn generate_api_secret() -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    let mut bytes = [0u8; API_SECRET_BYTES];
    getrandom::fill(&mut bytes).expect("OS CSPRNG must be available");
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Constant-time equality for secret material.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    use subtle::ConstantTimeEq;
    if a.len() != b.len() {
        return false;
    }
    a.ct_eq(b).into()
}

impl ApiCredential {
    /// Generate a fresh secret + verifier pair.
    pub fn generate() -> (String, Self) {
        generate_api_credential()
    }

    /// Build the verifier record for an existing secret.
    pub fn from_secret(secret: &str) -> Self {
        use sha2::{Digest, Sha256};
        let mut salt = [0u8; API_SALT_BYTES];
        getrandom::fill(&mut salt).expect("OS CSPRNG must be available");
        let mut hasher = Sha256::new();
        hasher.update(salt);
        hasher.update(secret.as_bytes());
        let hash = hasher.finalize();
        Self {
            version: 1,
            salt_hex: hex_encode(&salt),
            hash_hex: hex_encode(&hash),
            last4: last4_of(secret),
            created_at: chrono::Utc::now().timestamp(),
        }
    }

    /// Check a presented bearer token against this verifier in constant time.
    pub fn verify(&self, presented: &str) -> bool {
        use sha2::{Digest, Sha256};
        if self.version != 1 {
            return false;
        }
        let Ok(salt) = hex_decode(&self.salt_hex) else {
            return false;
        };
        let mut hasher = Sha256::new();
        hasher.update(salt);
        hasher.update(presented.as_bytes());
        let candidate = hasher.finalize();
        let Ok(expected) = hex_decode(&self.hash_hex) else {
            return false;
        };
        constant_time_eq(&candidate, &expected)
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode(s: &str) -> Result<Vec<u8>, ()> {
    if !s.len().is_multiple_of(2) {
        return Err(());
    }
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(|_| ()))
        .collect()
}

fn last4_of(secret: &str) -> String {
    secret
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

/// Application settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// Inverter IP address (e.g. "192.168.1.36").
    pub host: String,
    /// Inverter Modbus port (typically 8899).
    pub port: u16,
    /// Inverter serial number (e.g. "CE2052G072").
    pub serial: String,
    /// Poll interval in seconds.
    pub poll_interval: u64,
    /// Milliseconds to wait between consecutive Modbus register writes in a
    /// queued batch. The default 1500 ms keeps real GivEnergy dongles from
    /// dropping frames during long slot batches; the E2E suites set a low
    /// value against the local simulator, which answers instantly and has
    /// no firmware pacing requirement.
    #[serde(default = "default_write_pacing_ms")]
    pub write_pacing_ms: u64,
    /// HTTP server port (default 7337). Change to run multiple instances.
    #[serde(default = "default_http_port")]
    pub http_port: u16,
    /// Whether to auto-connect on startup.
    pub auto_connect: bool,
    /// Import electricity tariff in £/kWh.
    #[serde(default = "default_import_tariff")]
    pub import_tariff: f64,
    /// Export electricity tariff in £/kWh.
    #[serde(default = "default_export_tariff")]
    pub export_tariff: f64,
    /// Daily fixed Standing Charge for the import direction, in pence/day.
    /// UK-style tariffs (Octopus Flux, etc.) charge a flat daily fee on top
    /// of the per-kWh rate; the History cost series adds
    /// `standing_charge × days_in_window` once per query window so the
    /// cumulative cost graph includes the fixed component. Defaults to 0
    /// (no Standing Charge) for back-compat with settings.json files written
    /// before this field was added — see issue #131.
    #[serde(default)]
    pub import_standing_charge_p_per_day: f64,

    /// Auto winter mode enabled.
    #[serde(default)]
    pub auto_winter_enabled: bool,
    /// Temperature below which winter mode activates (°C).
    #[serde(default = "default_aw_cold_threshold")]
    pub auto_winter_cold_threshold: f32,
    /// Temperature above which winter mode deactivates (°C).
    #[serde(default = "default_aw_recovery_threshold")]
    pub auto_winter_recovery_threshold: f32,
    /// Consecutive readings before state transitions.
    #[serde(default = "default_aw_debounce")]
    pub auto_winter_debounce_readings: u32,

    /// Agile Octopus mode enabled.
    #[serde(default)]
    pub agile_enabled: bool,
    /// Agile Octopus scope (Off / Full / ChargeOnly / DischargeOnly).
    ///
    /// Replaces the boolean `agile_enabled` for new code paths. The
    /// legacy `agile_enabled` field is preserved above for backwards
    /// compatibility with settings.json files written by v0.47.0 and
    /// earlier — see `agile_scope_for_settings` for the migration rule
    /// (legacy `agile_enabled = true` maps to `Full`, false maps to
    /// `Off`).
    #[serde(default)]
    pub agile_scope: AgileScope,
    /// Agile Octopus region code (A-P).
    #[serde(default = "default_agile_region")]
    pub agile_region: String,
    /// Agile Octopus charge threshold in p/kWh.
    #[serde(default = "default_agile_charge_threshold")]
    pub agile_charge_threshold: f64,
    /// Agile Octopus discharge threshold in p/kWh.
    #[serde(default = "default_agile_discharge_threshold")]
    pub agile_discharge_threshold: f64,
    /// Override base URL for the Octopus Agile pricing API. Defaults to
    /// the real Octopus endpoint. Self-hosters can point at a mirror;
    /// tests point at a local mock server that returns canned prices
    /// so the slot-based state machine can be exercised end-to-end
    /// without network access. Empty string means "use the default".
    #[serde(default)]
    pub agile_api_base_url: String,

    /// Cosy charging mode enabled.
    #[serde(default)]
    pub cosy_enabled: bool,
    /// Adaptive Charge mode enabled. Mutually exclusive with Cosy and Agile.
    #[serde(default)]
    pub adaptive_charge_enabled: bool,
    /// Time/SOC policies used by Adaptive Charge mode.
    #[serde(default)]
    pub adaptive_charge_config: AdaptiveChargeConfig,
    /// Original raw charge limit retained until restoration is confirmed.
    #[serde(default)]
    pub adaptive_charge_saved_limit: Option<AdaptiveChargeSavedLimit>,
    /// Cosy charging slots (up to 3, stored locally).
    #[serde(default)]
    pub cosy_slots: Vec<CosySlot>,
    /// Persisted mirror of the in-memory `cosy_active` flag. The poll loop
    /// writes this whenever `cosy_active` transitions so a crash/restart can
    /// detect a missed CosyExit (the inverter was left force-charging after
    /// the slot ended but before the app came back up).
    ///
    /// On startup the poll loop initializes in-memory `cosy_active` from
    /// this field. If it's `true` and the current time is outside any Cosy
    /// slot, the normal state machine will fire CosyExit on the first poll.
    #[serde(default)]
    pub cosy_active_persisted: bool,

    /// The Cosy window preloaded, with charging on, into charge slot 1 between
    /// windows (issue #554). Kept on disk so Cosy switched off while HEM
    /// couldn't reach the inverter, or across a restart, can still take its
    /// own armed window back out rather than leave it charging every day.
    #[serde(default)]
    pub cosy_preloaded_slot: Option<CosySlot>,

    /// Persisted mirror of the in-memory `agile_state`, recorded whenever the
    /// Agile Octopus state machine transitions. Stored as a short string
    /// ("idle"/"charging"/"discharging") so a crash/restart can detect that
    /// the inverter was left mid-charge/discharge and re-evaluate on the
    /// first poll (the in-memory state always restarts at Idle, forcing a
    /// fresh decision + command send).
    #[serde(default)]
    pub agile_state_persisted: String,

    /// The charge target Auto Winter Mode saved before issue #515, when it
    /// raised the target instead of charging in bursts. Read once after an
    /// update, to put an active run's target back, then cleared. Never
    /// written by the current mode.
    #[serde(default)]
    pub auto_winter_saved_enable_target: Option<bool>,
    #[serde(default)]
    pub auto_winter_saved_target_soc: Option<u16>,
    /// Charge slot 1 and the charge flag as they were before Auto Winter
    /// Mode's first charge burst, to put back. `Some` while a burst may be
    /// on the inverter.
    #[serde(default)]
    pub auto_winter_burst: Option<crate::inverter::auto_winter::AutoWinterBurst>,

    // -- Load discharge limiter --
    /// Whether the load discharge limiter is enabled.
    #[serde(default)]
    pub load_limiter_enabled: bool,
    /// Home power threshold in watts.
    #[serde(default = "default_ll_threshold")]
    pub load_limiter_threshold_w: u32,
    /// Minutes the load must stay above/below the threshold.
    #[serde(default = "default_ll_trigger_delay")]
    pub load_limiter_trigger_delay_minutes: u32,
    /// Activation window start hour.
    #[serde(default)]
    pub load_limiter_start_hour: u8,
    /// Activation window start minute.
    #[serde(default)]
    pub load_limiter_start_minute: u8,
    /// Activation window end hour.
    #[serde(default)]
    pub load_limiter_end_hour: u8,
    /// Activation window end minute.
    #[serde(default)]
    pub load_limiter_end_minute: u8,
    /// Persisted active flag so a crash/restart can detect the limiter was mid-pause.
    #[serde(default)]
    pub load_limiter_active_persisted: bool,
    /// Persisted battery SOC reserve saved before a discharge limiter paused
    /// the battery. Shared by load and temperature limiters so the original
    /// reserve is restored only after every pause owner has cleared.
    #[serde(default)]
    pub load_limiter_saved_reserve: Option<u16>,

    // -- Inverter temperature limiter --
    #[serde(default)]
    pub temperature_limiter_enabled: bool,
    #[serde(default = "default_temperature_limiter_high")]
    pub temperature_limiter_high_threshold: f32,
    #[serde(default = "default_temperature_limiter_recovery")]
    pub temperature_limiter_recovery_threshold: f32,
    #[serde(default = "default_temperature_limiter_confirmations")]
    pub temperature_limiter_confirmation_readings: u32,
    #[serde(default)]
    pub temperature_limiter_active_persisted: bool,

    // -- Discharge floor guard (developer mode only) --
    /// Whether the discharge floor guard is enabled (dev mode feature).
    #[serde(default)]
    pub discharge_floor_enabled: bool,
    /// Floor SOC (%) held while a Discharge Schedule window is active.
    #[serde(default = "default_discharge_floor_soc")]
    pub discharge_floor_soc: u8,
    /// Persisted pre-guard reserve so a crash mid-window restores the exact
    /// previous value rather than a hardcoded default.
    #[serde(default)]
    pub discharge_floor_saved_reserve: Option<u16>,

    /// Panels hidden from the bottom navigation bar (e.g. ["power", "battery", "solar", "meters", "history"]) .
    #[serde(default)]
    pub hidden_panels: Vec<String>,

    /// EV Charger IP address (standard Modbus TCP, port 502).
    #[serde(default)]
    pub evc_host: String,
    /// EV Charger Modbus port (default 502 — standard Modbus, not proprietary).
    #[serde(default = "default_evc_port")]
    pub evc_port: u16,

    /// When true, skip auto-discovery of the dongle on persistent connection failure.
    #[serde(default = "default_disable_auto_discovery")]
    pub disable_auto_discovery: bool,

    /// Address of a second HEM whose inverter is read, never written, and
    /// folded into the house figures (issue #456), e.g.
    /// `http://192.168.1.50:7338`. Empty (the default) means none.
    #[serde(default)]
    pub second_hem_url: String,

    /// Full import tariff config with peak/off-peak rates and times.
    /// Falls back to legacy `import_tariff` if `None`.
    #[serde(default)]
    pub import_tariff_config: Option<TariffConfig>,
    /// Full export tariff config with peak/off-peak rates and times.
    /// Falls back to legacy `export_tariff` if `None`.
    #[serde(default)]
    pub export_tariff_config: Option<TariffConfig>,
    /// Whether Energy Tariffs are typed in or followed from the rates Octopus
    /// charges (issue #455). Manual unless the user opts in.
    #[serde(default)]
    pub tariff_source: TariffSource,
    /// Gas unit rate, pence per kWh. Entered by hand, or filled from Octopus
    /// when gas is in kWh. 0 means none.
    #[serde(default)]
    pub gas_tariff_p_per_kwh: f64,
    /// Gas standing charge, pence per day. 0 means none.
    #[serde(default)]
    pub gas_standing_charge_p_per_day: f64,
    /// Which parts the last Octopus fill wrote, by tariff code; a part that is
    /// `Some` is locked against hand edits while the source is Octopus.
    #[serde(default)]
    pub octopus_tariff_applied: OctopusTariffApplied,

    // -- Email alerts config --
    /// Alert thresholds and Brevo email integration.
    #[serde(default)]
    pub alerts_config: AlertsConfig,

    /// Local weather integration. Drives the Phase-2 Open-Meteo fetcher.
    /// See [`WeatherConfig`].
    #[serde(default)]
    pub weather_config: WeatherConfig,

    // -- Forecast & planning (issue #283) --
    /// AC→battery charge efficiency used by the SOC projection, 0–1.
    /// Default 0.9 (cell + inverter AC→DC conversion losses); round-trip
    /// with the discharge default ≈ 85.5%.
    #[serde(default = "default_forecast_charge_efficiency")]
    pub forecast_charge_efficiency: f64,
    /// Battery→AC discharge efficiency used by the SOC projection, 0–1.
    /// Default 0.95.
    #[serde(default = "default_forecast_discharge_efficiency")]
    pub forecast_discharge_efficiency: f64,
    /// Minimum SOC the planner should never let the battery dip below
    /// across the forward forecast window, 0–100. Default 20.
    #[serde(default = "default_forecast_min_soc_pct")]
    pub forecast_min_soc_pct: f64,
    /// When true, the poll loop re-computes the Forecast plan shortly
    /// before each cheap period and rewrites charge slot 1 from the fresh
    /// live SOC and forecast (clearing it when the plan needs no charge).
    /// The plan is deliberately sized for ONE charge cycle, so without
    /// this the inverter would repeat the last applied slot duration on
    /// every later night. Enabling this hands charge slot 1 to the
    /// planner. Defaults to off.
    #[serde(default)]
    pub forecast_plan_auto_refresh: bool,
    /// When true, the poll loop applies the calculated charging plan
    /// automatically every day, `forecast_plan_auto_apply_lead_minutes`
    /// before the cheap charging tariff window begins, and sends a
    /// notification through the configured alert channels. While this is
    /// on, the fixed nightly auto-refresh stands down so charge slot 1
    /// gets exactly one machine write per day. Defaults to off.
    #[serde(default)]
    pub forecast_plan_auto_apply_enabled: bool,
    /// Minutes before the cheap charging tariff window's start at which
    /// the auto-apply trigger fires (0 = at the window's start). Clamped
    /// to 0–120 by `POST /api/settings`. Defaults to 30.
    #[serde(default = "default_forecast_plan_auto_apply_lead_minutes")]
    pub forecast_plan_auto_apply_lead_minutes: u16,
    /// How the Planner sizes the overnight charge (issue #359). Defaults
    /// to [`PlanStrategy::MinSoc`], the original behaviour.
    #[serde(default, deserialize_with = "deserialize_or_default")]
    pub forecast_plan_strategy: PlanStrategy,
    /// Plan a charge before every cheap period, not just the cheapest
    /// (issue #453): the auto-refresh and auto-apply fire before each one,
    /// and each plan only has to last until the next. Defaults to off,
    /// one plan a day as before.
    #[serde(default)]
    pub forecast_plan_every_cheap_window: bool,
    /// Spread the planned charge across the cheap window at a lower rate
    /// (issue #483). On, an applied plan writes the whole window and HEM
    /// lowers the charge limit while it runs and puts it back after (issue
    /// #508); the Planner shows the rate it would use either way. Off by
    /// default.
    #[serde(default)]
    pub forecast_plan_spread_charge: bool,
    /// The charge target a hold plan last armed on the inverter (issue
    /// #359), so the planner can undo that target, and only that one, when
    /// a later plan charges to full or clears the slot. `None` when the
    /// planner owns no target.
    #[serde(default)]
    pub forecast_plan_armed_target_pct: Option<u8>,
    /// Leave home load above this many kW out of the consumption profile as
    /// EV charging (issue #400), where the EV charger's own power wasn't
    /// recorded. `None` keeps all load.
    #[serde(default)]
    pub forecast_exclude_load_above_kw: Option<f64>,
    /// Correct the consumption prediction for the forecast outdoor
    /// temperature (issue #528): a fitted degree-day term for homes heated
    /// by electricity. Off by default — a mis-fitted slope is worse than the
    /// plain climatology.
    #[serde(default)]
    pub forecast_temperature_correction: bool,
    /// Outdoor temperature below which the heating comes on, °C (issue
    /// #528). Clamped to 5–20 by `POST /api/settings`. Defaults to 15.5.
    #[serde(default = "default_forecast_heating_base_temp_c")]
    pub forecast_heating_base_temp_c: f64,
    /// Charger current in amps for the car-charging estimate (issue #454):
    /// a minute above the threshold is the car drawing this many amps at
    /// the grid voltage. Always a number; 6–80.
    #[serde(default = "default_car_charger_current_a")]
    pub car_charger_current_a: u16,

    // -- Update checking ("new version available" banner) --
    /// When true, the backend periodically asks GitHub for the latest
    /// release tag and the frontend shows a dismissible banner when a newer
    /// version exists. Defaults to on so the banner just works; the only
    /// data sent is the user's IP to `api.github.com` (no telemetry).
    /// Toggling off stops the background loop's fetches and makes
    /// `GET /api/latest-version` report `disabled: true`.
    #[serde(default = "default_check_for_updates")]
    pub check_for_updates: bool,

    /// Automatic `history.db` backups. See [`HistoryBackupConfig`].
    #[serde(default)]
    pub history_backup: HistoryBackupConfig,

    // -- Octopus Energy customer consumption (issue #212) --
    /// Octopus customer API key. Never returned by the settings API or logged.
    #[serde(default)]
    pub octopus_api_key: String,
    /// Octopus account number, e.g. A-1234ABCD.
    #[serde(default)]
    pub octopus_account_number: String,
    /// Override for tests/self-hosted mirrors. Empty uses the official API.
    #[serde(default)]
    pub octopus_api_base_url: String,
    /// Unit returned by the gas consumption endpoint: "kwh", "m3", or
    /// "unknown". Octopus does not label this in the REST response, so gas
    /// costs are only calculated when the user explicitly selects kWh.
    #[serde(default = "default_octopus_gas_unit")]
    pub octopus_gas_unit: String,
    /// Whether the household has gas. Switched off, HEM stops fetching gas
    /// readings and every gas figure, chart and export column is hidden.
    #[serde(default = "default_true")]
    pub octopus_gas_enabled: bool,
    /// Economy 7 night-rate window used to allocate aggregate half-hourly
    /// consumption between E-2R day and night prices. Europe/London clock.
    #[serde(default = "default_octopus_economy7_start")]
    pub octopus_economy7_start: String,
    #[serde(default = "default_octopus_economy7_end")]
    pub octopus_economy7_end: String,

    /// Whether the user opted in to launching the app automatically when
    /// they log in (Windows: HKCU\…\Run, macOS: LaunchAgent,
    /// Linux: ~/.config/autostart/*.desktop). Persisted so the in-app
    /// toggle can show the right state on next launch, and so the startup
    /// self-heal path can re-enable the OS-level autostart entry if the
    /// platform silently removed it (see plugins-workspace#771). See #117.
    #[serde(default)]
    pub autostart_enabled: bool,

    /// When true, closing the main window hides it to the system tray
    /// instead of quitting the app (issue #217). The tray icon (built on
    /// every desktop launch) carries Show/Quit so the hidden window can be
    /// reopened or the app exited. The close handler reads this live from
    /// the settings mutex, so toggling it takes effect immediately with no
    /// restart. Defaults to false so existing behaviour (close = quit) is
    /// unchanged until the user opts in.
    #[serde(default)]
    pub minimise_to_tray: bool,
    /// When true, the app launches with its main window already hidden in
    /// the tray (issue #217). Read once at startup, so it takes effect on
    /// the next launch after the user enables it. The tray icon's Show
    /// entry restores the window.
    #[serde(default)]
    pub start_minimised: bool,

    // -- Authenticated API (external access) --
    /// Legacy plaintext API key for the external API server.
    ///
    /// This field is a one-time migration state only: it authenticates until
    /// the first successful request (or an explicit local rotation) converts
    /// it into [`Self::api_credential`], after which it is cleared and the
    /// plaintext is scrubbed from HEM-owned backup artifacts. New credentials
    /// are always generated and stored as a verifier — never as text here.
    #[serde(default)]
    pub api_key: String,
    /// Stored verifier for the generated external API credential.
    /// When present this is authoritative and `api_key` must be empty.
    #[serde(default)]
    pub api_credential: Option<ApiCredential>,
    /// Port for the authenticated external API server (default 7338).
    /// Only started when a credential is also configured. Set to 0 to disable.
    #[serde(default = "default_api_port")]
    pub api_port: u16,
    /// Allow external Quick Actions. Existing API credentials remain read-only
    /// unless the owner explicitly enables this permission.
    #[serde(default)]
    pub api_control_enabled: bool,
    /// Explicit bind address for the authenticated external API listener.
    ///
    /// `None` deliberately means "legacy all-interfaces": installations that
    /// predate this field keep their working remote integrations after the
    /// upgrade. New installations receive `Some("127.0.0.1")` when their
    /// first credential is generated, so fresh setups never expose the
    /// listener beyond the local machine by accident. An explicit
    /// `Some("0.0.0.0")` records the owner's acknowledgement that every
    /// reachable network interface may reach the API.
    #[serde(default)]
    pub api_bind_address: Option<String>,
    /// Exact browser origins allowed to call the authenticated API from a
    /// browser (`CorsLayer` allow-list). `None` or an empty list means no
    /// CORS headers at all — the default for machine-to-machine integrations,
    /// which never send `Origin` and are unaffected by CORS.
    #[serde(default)]
    pub api_allowed_origins: Option<Vec<String>>,
    /// Proxy addresses trusted to forward the real client IP via
    /// `X-Forwarded-For` on the authenticated API. Empty = no proxy: source
    /// identity is always the direct peer, and forwarded headers from
    /// untrusted peers are ignored for rate limiting and audit records.
    #[serde(default)]
    pub api_trusted_proxies: Vec<String>,

    /// Persisted copy of the user's discharge schedule captured on the way
    /// into Eco / Pause / Export Paused. The backend needs to zero the
    /// slot registers on those mode switches (the Gen3 firmware re-asserts
    /// `enable_discharge` whenever any slot register is non-zero, which
    /// would otherwise prevent Eco from "sticking"), but doing so loses
    /// the user's configured schedule. We snapshot it here first and
    /// restore it atomically (before `HR_ENABLE_DISCHARGE=1`) when the
    /// user switches back to Timed Demand / Timed Export without
    /// explicitly posting a new schedule. See issue #137.
    #[serde(default)]
    pub discharge_slots_backup: Option<Vec<DischargeSlotBackup>>,

    /// The schedule the inverter held when HEM last saw it settle, kept so a
    /// dongle factory reset can be spotted and undone (issue #397).
    #[serde(default)]
    pub last_known_schedule: Option<crate::inverter::schedule_reset::KnownSchedule>,
    /// Set when a reset was confirmed and the user hasn't restored or
    /// dismissed it (issue #397); survives a restart so the banner does.
    #[serde(default)]
    pub schedule_reset_notice: Option<crate::inverter::schedule_reset::ScheduleResetNotice>,

    // -- Timed Export schedule (issue #289) --
    /// Whether the user's Timed Export schedule is enabled. When true, the
    /// poll loop manages HR27/HR59 transitions at export window boundaries:
    /// HR27=0/HR59=1 inside windows (maximum-power export), HR27=1/HR59=0
    /// outside (Eco baseline).
    #[serde(default)]
    pub timed_export_schedule_enabled: bool,
    /// User-configured Timed Export slots. These are the "desired" slots,
    /// persisted in HEM settings. Physical inverter slots may be temporarily
    /// cleared (re-arm fallback) but the desired schedule remains visible.
    #[serde(default)]
    pub timed_export_slots: Vec<ScheduleSlot>,
    /// Whether the device has demonstrated HR59 re-arm behaviour. Some Gen3
    /// firmware sets HR59 back to 1 whenever any discharge slot remains
    /// non-zero. When confirmed, slots are cleared outside windows and
    /// restored at entry.
    #[serde(default)]
    pub timed_export_slots_require_clear: bool,
    /// Durable "stop/exit pending" marker: a path disabled the managed
    /// Timed Export schedule while the physical disarm was not yet
    /// confirmed. The marker is set BEFORE the disable is persisted and
    /// cleared only once the poll-loop reconciler settles back on a
    /// confirmed Eco baseline (`Exiting` → `Off`). A crash in between must
    /// not boot the machine as `Off` — populated physical slots would then
    /// be misread as another controller's schedule and the still-armed
    /// maximum-power export would never be repaired.
    #[serde(default)]
    pub timed_export_stop_pending: bool,
    /// Booked one-off exports ("Export Once"): dated windows applied to a
    /// user-picked Timed Export slot shortly before they start and
    /// reverted when they end. See `inverter::export_once`.
    #[serde(default)]
    pub export_once_events: Vec<crate::inverter::export_once::ExportOnceEvent>,
    /// Octopus Saving Sessions: off, alert about joined sessions, or alert and
    /// export during them. Off also stops automatic joining.
    #[serde(default)]
    pub octopus_sessions_mode: crate::octopus_sessions::SessionsMode,
    /// Saving Session ids already announced / reminded about, so a restart
    /// or a retry never repeats an alert.
    #[serde(default)]
    pub octopus_sessions_announced: Vec<i64>,
    #[serde(default)]
    pub octopus_sessions_reminded: Vec<i64>,
    /// Discharge slot used for Saving Session exports in "Alert and Export"
    /// mode. It is borrowed for the session and put back afterwards.
    #[serde(default = "default_sessions_export_slot")]
    pub octopus_sessions_export_slot: u8,
    /// Battery level (%) the export stops at.
    #[serde(default = "default_sessions_export_floor_soc")]
    pub octopus_sessions_export_floor_soc: u8,
    /// Sessions the user chose not to export for.
    #[serde(default)]
    pub octopus_sessions_skipped: Vec<i64>,
    /// Sessions already turned into a one-off export (so one is never booked
    /// twice, and one the user cancelled by hand stays cancelled).
    #[serde(default)]
    pub octopus_sessions_booked: Vec<i64>,
    /// Join newly offered Saving Sessions automatically. Off unless the user
    /// opts in: it changes their Octopus account.
    #[serde(default)]
    pub octopus_sessions_auto_join: bool,
    /// Sessions HEM has already sent a join request for. Recorded before the
    /// request goes out and never retried, so a crash or a restart can never
    /// fire the mutation twice for the same session.
    #[serde(default)]
    pub octopus_sessions_join_attempted: Vec<i64>,
    /// Hold the battery while Intelligent Octopus Go smart-charges the car
    /// (issue #394). Off unless the user opts in.
    #[serde(default)]
    pub octopus_dispatch_hold: bool,
    /// Persisted active flag so a restart mid-dispatch restores Eco.
    #[serde(default)]
    pub dispatch_hold_active_persisted: bool,
    /// The shared native HR 318-320 a pause owner has to put back (issues #431
    /// and #529), saved before the first pause write. `dispatch_hold_native`
    /// is the pre-#529 AIO-only shape, migrated below on load.
    #[serde(default, deserialize_with = "deserialize_or_default")]
    pub native_pause_hold: Option<crate::inverter::native_pause::NativePauseHold>,
    /// The dashboard Pause holds the shared native pause (issue #529, phase
    /// 3) until Resume. Kept across restarts so the pause outlives them.
    #[serde(default, deserialize_with = "deserialize_or_default")]
    pub manual_pause_active: bool,
    /// The pre-#529 AIO dispatch-hold capture. Read once and migrated into
    /// `native_pause_hold`; dropped on the next save.
    #[serde(default)]
    pub dispatch_hold_native: Option<crate::inverter::native_pause::DispatchHoldNative>,
    /// Top the battery up while the hold covers a smart charge (issue #434).
    /// Only acts while `octopus_dispatch_hold` is on.
    #[serde(default)]
    pub octopus_dispatch_charge: bool,
    /// Show the car's planned Intelligent Octopus Go charges in the Status
    /// page's Next Charge card (issue #474). With the hold off, the dispatch
    /// loop then fetches a display-only list that nothing acts on.
    #[serde(default)]
    pub status_show_car_charging: bool,
    /// Show when the battery reaches its reserve in the Status page's
    /// Battery Level card (issue #472). Display only: here rather than in a
    /// browser's localStorage so every browser and device shares it (#476).
    #[serde(default)]
    pub status_show_battery_runtime: bool,
    /// Show the status words (Generating, Importing, Charging…) under the
    /// orbit's nodes. On by default. In settings.json rather than a
    /// browser's localStorage so it survives cleared site data and is the
    /// same in every browser (issue #498).
    #[serde(default = "default_true")]
    pub status_show_flow_status_words: bool,
    /// Show the Status diagram's Home load without the car's charging
    /// (issue #457). Off by default; settings.json since #498.
    #[serde(default)]
    pub status_home_excludes_car: bool,
    /// The running top-up, saved before its first write so a restart can
    /// always put the charge settings back.
    #[serde(default, deserialize_with = "deserialize_or_default")]
    pub dispatch_charge_run: Option<crate::inverter::dispatch_charge::DispatchChargeRun>,
    /// A charge limit lowered for a Spread Charge window (issue #508), saved
    /// before it is written so a restart can always put it back.
    #[serde(default, deserialize_with = "deserialize_or_default")]
    pub plan_charge_rate_run: Option<crate::inverter::plan_rate::PlanRateRun>,

    // -- Guided battery calibration (issue #418) --
    /// The running calibration cycle, owned by the poll loop and persisted
    /// after every change so a restart carries on where it left off.
    #[serde(default)]
    pub battery_calibration_run: Option<crate::inverter::calibration::CalibrationRun>,
    /// How the last cycle ended, for the Control page.
    #[serde(default)]
    pub battery_calibration_last: Option<crate::inverter::calibration::CalibrationRecord>,

    // -- Charge cap (issue #426) --
    /// Stop charging at a chosen SOC and resume below a lower one.
    #[serde(default)]
    pub charge_cap: crate::inverter::charge_cap::ChargeCapConfig,
    /// The charge cap's own capture from before issue #529 phase 4. Only read,
    /// as a migration input: on load it moves into `native_pause_hold`.
    #[serde(default, deserialize_with = "deserialize_or_default")]
    pub charge_cap_hold: Option<crate::inverter::charge_cap::ChargeCapHold>,

    // -- Solar array capacities (issue #110) --
    /// Rated peak capacity (kWp) of the PV1 DC string on a hybrid /
    /// DC-coupled inverter. 0 (default) = not configured, in which case
    /// PV1 is omitted from the per-array "% of max" display and behaves
    /// exactly as before. Hybrid users with multiple aspects set this
    /// (and `pv2_rated_kw`) to see each string's output as a percentage.
    #[serde(default)]
    pub pv1_rated_kw: f64,
    /// Rated peak capacity (kWp) of the PV2 DC string. See `pv1_rated_kw`.
    #[serde(default)]
    pub pv2_rated_kw: f64,
    /// External solar arrays measured by GivEnergy CT clamps (AC-coupled /
    /// separate inverters). Each entry labels an existing external meter
    /// (0x01–0x08) as a solar array with a rated kWp. See
    /// [`SolarArrayConfig`]. Empty by default.
    #[serde(default)]
    pub solar_arrays: Vec<SolarArrayConfig>,
    /// Midnight baselines for solar CT meters' cumulative energy counters
    /// (issue #277), keyed by meter address as a decimal string ("1"-"8").
    /// Written by the poll loop whenever a baseline is (re)seeded. Empty by
    /// default; old settings files decode with no baselines and get seeded
    /// on the first poll.
    #[serde(default)]
    pub solar_meter_baselines: std::collections::BTreeMap<String, SolarMeterBaseline>,
    /// Names for the external CT meters (issue #473), keyed by decimal
    /// address ("1"-"8"), shown on the Meters page and in the meter pickers.
    /// Display only: they never change which meter is the grid CT or a solar
    /// array. No entry means the address title (`Meter 0x01`).
    #[serde(default)]
    pub meter_names: std::collections::BTreeMap<String, String>,
}

/// Longest meter name accepted (issue #473), in characters.
pub const METER_NAME_MAX_CHARS: usize = 32;

/// Parses a `meter_names` object from a settings save (issue #473): keys
/// "1"-"8" exactly, string values trimmed, blanks dropped (blank means the
/// default label). Anything else is an error, so the whole save is refused.
pub fn parse_meter_names(
    value: &serde_json::Value,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let object = value
        .as_object()
        .ok_or("meter_names must be an object of address → name")?;
    let mut names = std::collections::BTreeMap::new();
    for (key, name) in object {
        if !matches!(key.as_str(), "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8") {
            return Err(format!("Meter names are for addresses 1-8, not \"{key}\""));
        }
        let name = name
            .as_str()
            .ok_or_else(|| format!("Meter {key}'s name must be text"))?
            .trim();
        if name.chars().count() > METER_NAME_MAX_CHARS {
            return Err(format!(
                "Meter {key}'s name is longer than {METER_NAME_MAX_CHARS} characters"
            ));
        }
        if !name.is_empty() {
            names.insert(key.clone(), name.to_string());
        }
    }
    Ok(names)
}

fn default_http_port() -> u16 {
    7337
}

fn default_evc_port() -> u16 {
    502
}

fn default_ll_threshold() -> u32 {
    3000
}

fn default_ll_trigger_delay() -> u32 {
    5
}

fn default_discharge_floor_soc() -> u8 {
    50
}

fn default_temperature_limiter_high() -> f32 {
    60.0
}

fn default_temperature_limiter_recovery() -> f32 {
    55.0
}

fn default_temperature_limiter_confirmations() -> u32 {
    3
}

fn default_import_tariff() -> f64 {
    0.285
}

fn default_export_tariff() -> f64 {
    0.15
}

/// GivEnergy's own winter mode starts below about 2 °C. It has to start above
/// 0 °C: the BMS refuses to charge below that, so a charge could not warm it.
fn default_aw_cold_threshold() -> f32 {
    2.0
}
/// A night's charge warms the battery well past this, so one degree above the
/// cold threshold is enough to stand down.
fn default_aw_recovery_threshold() -> f32 {
    3.0
}
fn default_aw_debounce() -> u32 {
    10
}

fn default_agile_region() -> String {
    "A".to_string()
}

fn default_api_port() -> u16 {
    7338
}

/// Default for [`Settings::car_charger_current_a`] — a 32 A (7 kW) home charger.
fn default_car_charger_current_a() -> u16 {
    crate::history::car_charging::DEFAULT_CHARGER_AMPS
}

/// Default for [`Settings::check_for_updates`] — on, so the "new version
/// available" banner works out of the box. Users who'd rather the app never
/// contact GitHub can turn it off in Settings.
fn default_check_for_updates() -> bool {
    true
}

/// Default for [`Settings::write_pacing_ms`] — the documented ~1.5 s dongle
/// inter-write gap.
fn default_write_pacing_ms() -> u64 {
    1500
}

fn default_sessions_export_slot() -> u8 {
    1
}

fn default_sessions_export_floor_soc() -> u8 {
    20
}

fn default_octopus_gas_unit() -> String {
    "unknown".to_string()
}

fn default_octopus_economy7_start() -> String {
    "00:30".to_string()
}

fn default_octopus_economy7_end() -> String {
    "07:30".to_string()
}

fn default_disable_auto_discovery() -> bool {
    true
}

fn default_agile_charge_threshold() -> f64 {
    10.0
}

fn default_agile_discharge_threshold() -> f64 {
    30.0
}

/// Resolve the effective Agile scope for a loaded `Settings`, applying
/// the v0.47 → v0.48+ migration.
///
/// Settings written before the `agile_scope` field existed store the
/// mode intent as a boolean `agile_enabled`. We default `agile_scope`
/// to `Off` via `#[serde(default)]`, which means a legacy
/// `agile_enabled = true` file would silently turn Agile off. This
/// helper consults both fields and returns the right scope:
///
/// - New settings files (post-migration) carry an explicit
///   `agile_scope` so the helper returns it verbatim.
/// - Legacy settings files have `agile_enabled = true` and no
///   `agile_scope`. The helper maps this to `Full`, preserving the
///   user's original intent.
///
/// Returns `AgileScope::Off` only when both fields indicate off, so a
/// fresh-defaults settings file (both off) stays off.
pub fn agile_scope_for_settings(settings: &Settings) -> AgileScope {
    // New-format files: explicit scope wins.
    if settings.agile_scope != AgileScope::Off {
        return settings.agile_scope;
    }
    // Legacy: boolean was the source of truth. Migrate on read.
    if settings.agile_enabled {
        return AgileScope::Full;
    }
    AgileScope::Off
}

// ===========================================================================
// Email alerts config
// ===========================================================================

/// Threshold configuration for email alerts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlertsConfig {
    /// Master toggle for all alerts.
    #[serde(default)]
    pub enabled: bool,
    /// Telegram bot token (from @BotFather).
    #[serde(default)]
    pub telegram_bot_token: String,
    /// Telegram chat ID to send alerts to.
    #[serde(default)]
    pub telegram_chat_id: String,
    /// Minimum cooldown between same-type alerts (minutes).
    // Every field below carries a serde default: a settings.json written
    // before the field shipped must parse rather than fail the whole file
    // and silently reset all settings (review C1).
    #[serde(default = "default_alert_cooldown_minutes")]
    pub cooldown_minutes: u32,

    // -- Thresholds --
    /// Battery temperature alert minimum (°C). 0 = disabled.
    #[serde(default)]
    pub batt_temp_min: f32,
    /// Battery temperature alert maximum (°C). 0 = disabled.
    #[serde(default)]
    pub batt_temp_max: f32,
    /// Inverter temperature alert minimum (°C). Defaults to 8°C.
    #[serde(default = "default_inverter_temp_min")]
    pub inverter_temp_min: f32,
    /// Inverter temperature alert maximum (°C). Defaults to 60°C.
    #[serde(default = "default_inverter_temp_max")]
    pub inverter_temp_max: f32,
    /// Battery SOC alert minimum (%). 0 = disabled.
    #[serde(default = "default_alert_soc_min")]
    pub soc_min: u8,
    /// Battery SOC alert maximum (%). 100 = disabled.
    #[serde(default = "default_alert_soc_max")]
    pub soc_max: u8,
    /// Alert on grid loss.
    #[serde(default)]
    pub grid_offline_enabled: bool,
    /// Alert when the inverter reports a fault/trip state.
    #[serde(default)]
    pub inverter_trip_enabled: bool,
    /// Alert when the poll loop loses contact with the inverter. A single
    /// notification fires on disconnect, and a second on reconnect.
    #[serde(default)]
    pub connection_lost_enabled: bool,
    /// Alert on battery over-temperature flag.
    #[serde(default)]
    pub battery_over_temp_enabled: bool,
    /// Notify when a known battery stops answering BMS reads for several
    /// consecutive poll cycles (issue #272) — e.g. a tripped battery
    /// breaker — and again when it comes back. Defaults to enabled; older
    /// settings files written before this field existed get the default.
    #[serde(default = "default_true")]
    pub battery_connection_lost_enabled: bool,
    /// Alert when solar generation sustains above the clipping ceiling.
    #[serde(default)]
    pub solar_clipping_enabled: bool,
    /// Manual clipping ceiling in watts. Solar generation sustained above
    /// this value triggers [`crate::alerts::AlertType::SolarClipping`].
    /// `0` = no ceiling (alert disabled even if `solar_clipping_enabled`).
    /// Users typically set this around their inverter's rated AC output.
    #[serde(default)]
    pub solar_clipping_ceiling_w: u32,
    /// Notify when a battery module's cell spread near full keeps widening
    /// (issue #393). Checked once a day; on by default.
    #[serde(default = "default_true")]
    pub cell_spread_alert_enabled: bool,
    /// Notify when a battery's SOC jumps in a step or sticks while energy
    /// flows (issue #393, the BMS 3007-3022 SOC bug). On by default.
    #[serde(default = "default_true")]
    pub soc_anomaly_alert_enabled: bool,
    /// Notify when the inverter's schedule drops back to factory defaults
    /// after a connection gap, as a dongle reset does (issue #397). On by
    /// default.
    #[serde(default = "default_true")]
    pub schedule_reset_alert_enabled: bool,
    /// Notify when the battery hasn't reached 100% for
    /// `full_charge_alert_days` (issue #426: the cells balance at full
    /// charge). Checked once a day; on by default.
    #[serde(default = "default_true")]
    pub full_charge_alert_enabled: bool,
    /// Notify when car charging starts and finishes (issue #454), worked out
    /// from the car-charging threshold or a polled GivEnergy charger. Off by
    /// default, and silent until a threshold is set.
    #[serde(default)]
    pub car_charging_alert_enabled: bool,
    /// Notify when an export ends, however it started (issue #499): the
    /// battery's SOC drop and what went to the grid. Off by default.
    #[serde(default)]
    pub export_summary_alert_enabled: bool,
    /// Days without a full charge before [`Self::full_charge_alert_enabled`]
    /// notifies (7–90).
    #[serde(default = "default_full_charge_alert_days")]
    pub full_charge_alert_days: u32,

    /// ntfy.sh (or self-hosted) topic for push notifications.
    #[serde(default)]
    pub ntfy_topic: String,
    /// ntfy server URL (default: https://ntfy.sh).
    #[serde(default = "default_ntfy_server")]
    pub ntfy_server: String,

    /// Pushover app API token. Each user registers their own application at
    /// <https://pushover.net/apps/build> (per Pushover's guidance for
    /// distributed OSS apps) and pastes the token here.
    #[serde(default)]
    pub pushover_app_token: String,
    /// Pushover user key (from the user's Pushover account settings).
    #[serde(default)]
    pub pushover_user_key: String,

    // -- Daily consumption report --
    /// Whether to send a daily consumption report.
    #[serde(default)]
    pub daily_report_enabled: bool,
    /// Hour to send the daily report (0-23, local time).
    #[serde(default = "default_daily_report_hour")]
    pub daily_report_hour: u8,
    /// Minute to send the daily report (0-59, local time).
    #[serde(default)]
    pub daily_report_minute: u8,
}

fn default_ntfy_server() -> String {
    "https://ntfy.sh".to_string()
}

/// Days without a full charge before the full-charge reminder (issue #426).
pub const DEFAULT_FULL_CHARGE_ALERT_DAYS: u32 = 30;
/// Shortest and longest full-charge reminder interval, in days.
pub const FULL_CHARGE_ALERT_DAYS_RANGE: std::ops::RangeInclusive<u32> = 7..=90;

fn default_full_charge_alert_days() -> u32 {
    DEFAULT_FULL_CHARGE_ALERT_DAYS
}

fn default_alert_cooldown_minutes() -> u32 {
    30
}

fn default_alert_soc_min() -> u8 {
    4
}

fn default_alert_soc_max() -> u8 {
    100
}

fn default_daily_report_hour() -> u8 {
    8
}

fn default_inverter_temp_min() -> f32 {
    8.0
}

fn default_inverter_temp_max() -> f32 {
    60.0
}

impl Default for AlertsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            telegram_bot_token: String::new(),
            telegram_chat_id: String::new(),
            cooldown_minutes: 30,
            batt_temp_min: 0.0,
            batt_temp_max: 0.0,
            inverter_temp_min: default_inverter_temp_min(),
            inverter_temp_max: default_inverter_temp_max(),
            soc_min: 4,
            soc_max: 100,
            grid_offline_enabled: false,
            inverter_trip_enabled: false,
            connection_lost_enabled: false,
            battery_over_temp_enabled: false,
            battery_connection_lost_enabled: true,
            solar_clipping_enabled: false,
            solar_clipping_ceiling_w: 0,
            cell_spread_alert_enabled: true,
            soc_anomaly_alert_enabled: true,
            schedule_reset_alert_enabled: true,
            full_charge_alert_enabled: true,
            car_charging_alert_enabled: false,
            export_summary_alert_enabled: false,
            full_charge_alert_days: default_full_charge_alert_days(),
            ntfy_topic: String::new(),
            ntfy_server: default_ntfy_server(),
            pushover_app_token: String::new(),
            pushover_user_key: String::new(),
            daily_report_enabled: false,
            daily_report_hour: 8,
            daily_report_minute: 0,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 8899,
            serial: String::new(),
            poll_interval: 60,
            write_pacing_ms: default_write_pacing_ms(),
            http_port: default_http_port(),
            evc_host: String::new(),
            evc_port: default_evc_port(),
            auto_connect: true,
            import_tariff: default_import_tariff(),
            export_tariff: default_export_tariff(),
            // Issue #131: zero by default — older installs have no standing
            // charge and we don't want to silently start adding one to the
            // History cost graph for users who haven't configured it.
            import_standing_charge_p_per_day: 0.0,
            auto_winter_enabled: false,
            auto_winter_cold_threshold: default_aw_cold_threshold(),
            auto_winter_recovery_threshold: default_aw_recovery_threshold(),
            auto_winter_debounce_readings: default_aw_debounce(),
            auto_winter_saved_enable_target: None,
            auto_winter_saved_target_soc: None,
            auto_winter_burst: None,
            load_limiter_enabled: false,
            load_limiter_threshold_w: default_ll_threshold(),
            load_limiter_trigger_delay_minutes: default_ll_trigger_delay(),
            load_limiter_start_hour: 0,
            load_limiter_start_minute: 0,
            load_limiter_end_hour: 0,
            load_limiter_end_minute: 0,
            load_limiter_active_persisted: false,
            load_limiter_saved_reserve: None,
            temperature_limiter_enabled: false,
            temperature_limiter_high_threshold: default_temperature_limiter_high(),
            temperature_limiter_recovery_threshold: default_temperature_limiter_recovery(),
            temperature_limiter_confirmation_readings: default_temperature_limiter_confirmations(),
            temperature_limiter_active_persisted: false,
            discharge_floor_enabled: false,
            discharge_floor_soc: default_discharge_floor_soc(),
            discharge_floor_saved_reserve: None,
            import_tariff_config: None,
            export_tariff_config: None,
            tariff_source: TariffSource::default(),
            gas_tariff_p_per_kwh: 0.0,
            gas_standing_charge_p_per_day: 0.0,
            octopus_tariff_applied: OctopusTariffApplied::default(),
            agile_enabled: false,
            agile_scope: AgileScope::default(),
            agile_region: default_agile_region(),
            agile_charge_threshold: default_agile_charge_threshold(),
            agile_discharge_threshold: default_agile_discharge_threshold(),
            agile_api_base_url: String::new(),
            cosy_enabled: false,
            adaptive_charge_enabled: false,
            adaptive_charge_config: AdaptiveChargeConfig::default(),
            adaptive_charge_saved_limit: None,
            cosy_slots: (0..3).map(|_| CosySlot::default()).collect(),
            cosy_active_persisted: false,
            cosy_preloaded_slot: None,
            agile_state_persisted: String::new(),
            hidden_panels: Vec::new(),
            alerts_config: AlertsConfig::default(),
            weather_config: WeatherConfig::default(),
            forecast_charge_efficiency: default_forecast_charge_efficiency(),
            forecast_discharge_efficiency: default_forecast_discharge_efficiency(),
            forecast_min_soc_pct: default_forecast_min_soc_pct(),
            forecast_plan_auto_refresh: false,
            forecast_plan_auto_apply_enabled: false,
            forecast_plan_auto_apply_lead_minutes: default_forecast_plan_auto_apply_lead_minutes(),
            forecast_plan_strategy: PlanStrategy::MinSoc,
            forecast_plan_every_cheap_window: false,
            forecast_plan_spread_charge: false,
            forecast_plan_armed_target_pct: None,
            forecast_exclude_load_above_kw: None,
            forecast_temperature_correction: false,
            forecast_heating_base_temp_c: default_forecast_heating_base_temp_c(),
            car_charger_current_a: default_car_charger_current_a(),
            check_for_updates: default_check_for_updates(),
            history_backup: HistoryBackupConfig::default(),
            octopus_api_key: String::new(),
            octopus_account_number: String::new(),
            octopus_api_base_url: String::new(),
            octopus_gas_unit: default_octopus_gas_unit(),
            octopus_gas_enabled: true,
            octopus_economy7_start: default_octopus_economy7_start(),
            octopus_economy7_end: default_octopus_economy7_end(),
            disable_auto_discovery: true,
            second_hem_url: String::new(),
            autostart_enabled: false,
            minimise_to_tray: false,
            start_minimised: false,
            api_key: String::new(),
            api_credential: None,
            api_port: 7338,
            api_control_enabled: false,
            api_bind_address: None,
            api_allowed_origins: None,
            api_trusted_proxies: Vec::new(),
            discharge_slots_backup: None,
            last_known_schedule: None,
            schedule_reset_notice: None,
            timed_export_schedule_enabled: false,
            timed_export_slots: Vec::new(),
            timed_export_slots_require_clear: false,
            timed_export_stop_pending: false,
            export_once_events: Vec::new(),
            octopus_sessions_mode: crate::octopus_sessions::SessionsMode::Off,
            octopus_sessions_announced: Vec::new(),
            octopus_sessions_reminded: Vec::new(),
            octopus_sessions_export_slot: default_sessions_export_slot(),
            octopus_sessions_export_floor_soc: default_sessions_export_floor_soc(),
            octopus_sessions_skipped: Vec::new(),
            octopus_sessions_booked: Vec::new(),
            octopus_sessions_auto_join: false,
            octopus_sessions_join_attempted: Vec::new(),
            octopus_dispatch_hold: false,
            dispatch_hold_active_persisted: false,
            native_pause_hold: None,
            manual_pause_active: false,
            dispatch_hold_native: None,
            octopus_dispatch_charge: false,
            status_show_car_charging: false,
            status_show_battery_runtime: false,
            status_show_flow_status_words: true,
            status_home_excludes_car: false,
            dispatch_charge_run: None,
            plan_charge_rate_run: None,
            battery_calibration_run: None,
            battery_calibration_last: None,
            charge_cap: Default::default(),
            charge_cap_hold: None,
            // Issue #110: solar array capacities default to unset so a
            // fresh install (and every existing install on upgrade) sees
            // no behaviour change until the user opts in via Settings.
            pv1_rated_kw: 0.0,
            pv2_rated_kw: 0.0,
            solar_arrays: Vec::new(),
            solar_meter_baselines: std::collections::BTreeMap::new(),
            meter_names: std::collections::BTreeMap::new(),
        }
    }
}

/// Validate one entry of `api_allowed_origins`: an exact `http(s)` origin
/// (`scheme://host[:port]`) with no path, query, credentials or wildcard.
/// Browsers send `Origin` in this canonical form, so anything else is either
/// a typo or an attempt to smuggle a wildcard reflector into the allow-list.
pub fn validate_api_origin(origin: &str) -> Result<(), String> {
    let (scheme, rest) = origin
        .split_once("://")
        .ok_or_else(|| format!("origin {origin:?} must start with http:// or https://"))?;
    if scheme != "http" && scheme != "https" {
        return Err(format!("origin {origin:?} must use http or https"));
    }
    if rest.is_empty() {
        return Err(format!("origin {origin:?} is missing a host"));
    }
    if rest.contains('/')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('@')
        || rest.contains('*')
        || rest.eq_ignore_ascii_case("localhost.")
    {
        return Err(format!(
            "origin {origin:?} must be an exact scheme://host[:port] origin"
        ));
    }
    Ok(())
}

/// Whether this process has already logged the Auto Winter threshold
/// correction (see `Settings::normalise_auto_winter_thresholds`).
static AUTO_WINTER_THRESHOLDS_LOGGED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

impl Settings {
    /// The bind address the authenticated listener actually uses with the
    /// current settings (`None` = legacy all-interfaces).
    pub fn effective_api_bind_address(&self) -> &str {
        self.api_bind_address.as_deref().unwrap_or("0.0.0.0")
    }

    /// Get the settings directory path.
    /// Uses `GIVENERGY_LOCAL_CONFIG_DIR` env var if set, otherwise `~/.givenergy-local/`
    /// (or `%USERPROFILE%\.givenergy-local\` on Windows).
    pub fn settings_dir() -> PathBuf {
        if let Some(dir) = std::env::var_os("GIVENERGY_LOCAL_CONFIG_DIR") {
            return PathBuf::from(dir);
        }

        // Unit tests must never fall through to a developer's live config,
        // even when the test command was started without the required env
        // override. This also repairs the missing variable for later tests in
        // the same process. Integration/subprocess tests are built without
        // `cfg(test)` and must still receive their own temp HOME + override.
        #[cfg(test)]
        return crate::test_util::ensure_fallback_config_dir();

        #[cfg(not(test))]
        if let Some(home) = dirs::home_dir() {
            return home.join(".givenergy-local");
        }

        #[cfg(not(test))]
        if let Some(home) = std::env::var_os("USERPROFILE") {
            return PathBuf::from(home).join(".givenergy-local");
        }

        #[cfg(not(test))]
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(".givenergy-local");
        }

        #[cfg(not(test))]
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(".givenergy-local")
    }

    /// Get the path to the settings file.
    pub(crate) fn settings_path() -> PathBuf {
        Self::settings_dir().join("settings.json")
    }

    /// Whether any external API credential is configured (legacy plaintext
    /// migration state or a generated verifier).
    pub fn has_api_auth(&self) -> bool {
        self.api_credential.is_some() || !self.api_key.is_empty()
    }

    /// The legacy plaintext secret that authenticates requests, if HEM is in
    /// the one-time migration state. `None` once a verifier exists (verifier
    /// precedence: the stale plaintext must never authenticate again) or when
    /// no credential is configured.
    pub fn authenticating_secret(&self) -> Option<String> {
        if self.api_credential.is_some() {
            return None;
        }
        if self.api_key.is_empty() {
            return None;
        }
        Some(self.api_key.clone())
    }

    /// Auto Winter thresholds saved by an older version, brought into the
    /// slider ranges (issue #515). In memory: the file catches up on the next
    /// save, and every reader goes through [`Self::load`].
    ///
    /// The correction stays in memory until the next save, so it happens on
    /// every load; `logged` makes the INFO line appear once per process
    /// instead of on each of them (#518).
    fn normalise_auto_winter_thresholds(&mut self, logged: &std::sync::atomic::AtomicBool) {
        let saved = (
            self.auto_winter_cold_threshold,
            self.auto_winter_recovery_threshold,
        );
        let (cold, recovery) = crate::inverter::auto_winter::normalise_thresholds(saved.0, saved.1);
        if (cold, recovery) != saved {
            if !logged.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tracing::info!(
                    "Auto winter: thresholds {}/{} °C from an older version are now {cold}/{recovery} °C",
                    saved.0,
                    saved.1
                );
            }
            self.auto_winter_cold_threshold = cold;
            self.auto_winter_recovery_threshold = recovery;
        }
    }

    /// Replace the legacy plaintext API key with a generated verifier.
    ///
    /// Commits atomically through the normal settings save; if persistence
    /// fails the caller must fail closed (the plaintext stays authoritative
    /// on disk and nothing is half-migrated). On success the HEM-owned
    /// backup/quarantine artifacts that still carry the old plaintext are
    /// scrubbed: `.bak` is rewritten with the migrated content so the
    /// rollback point survives without the secret, and `.corrupt`/`.tmp`
    /// copies are deleted.
    pub fn migrate_legacy_api_key(&mut self) -> Result<(), String> {
        let legacy = self.authenticating_secret();
        self.apply_legacy_migration();
        self.save()?;
        if let Some(legacy) = legacy {
            self.scrub_plaintext_artifacts(&legacy);
        }
        Ok(())
    }

    /// In-memory half of [`Self::migrate_legacy_api_key`]: convert a legacy
    /// plaintext credential into a verifier and clear the plaintext field.
    /// Performs no I/O, so it is safe to call inside `Settings::update` —
    /// the surrounding transaction owns the save. A no-op when HEM is not
    /// in the legacy migration state (verifier-backed or unconfigured),
    /// which keeps the transaction from rewriting the file on unrelated
    /// requests.
    pub fn apply_legacy_migration(&mut self) {
        if self.authenticating_secret().is_none() {
            return;
        }
        let credential = ApiCredential::from_secret(&self.api_key);
        self.api_credential = Some(credential);
        self.api_key.clear();
    }

    /// Scrub HEM-owned settings artifacts that may retain the migrated
    /// plaintext. Deliberately deterministic: this is part of the migration
    /// transaction, not best-effort cleanup. Only HEM-owned files in the
    /// settings directory are touched — arbitrary user copies/backups are
    /// the owner's responsibility and are never deleted here.
    fn scrub_plaintext_artifacts(&self, legacy: &str) {
        let dir = Self::settings_dir();
        let bak = dir.join("settings.json.bak");
        if let Ok(content) = std::fs::read_to_string(&bak) {
            if content.contains(legacy) {
                // Rewrite the rollback copy with the migrated content so the
                // backup survives without retaining the credential.
                match serde_json::to_string_pretty(self) {
                    Ok(json) => {
                        if let Err(e) = std::fs::write(&bak, json) {
                            tracing::warn!("Failed to scrub plaintext from settings backup: {e}");
                        }
                    }
                    Err(e) => tracing::warn!("Failed to serialize scrubbed backup: {e}"),
                }
            }
        }
        for name in ["settings.json.corrupt", "settings.json.tmp"] {
            let path = dir.join(name);
            match std::fs::read_to_string(&path) {
                Ok(content) if content.contains(legacy) => {
                    if let Err(e) = std::fs::remove_file(&path) {
                        tracing::warn!("Failed to remove plaintext-bearing {name}: {e}");
                    }
                }
                _ => {}
            }
        }
    }

    /// Apply owner-only permissions to a settings artifact (unix). Windows
    /// ACLs are deliberately not manipulated: the profile directory already
    /// restricts access to the user on supported Windows setups.
    #[cfg(unix)]
    fn restrict_permissions(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = std::fs::metadata(path) {
            let mut permissions = metadata.permissions();
            if permissions.mode() & 0o777 != 0o600 {
                permissions.set_mode(0o600);
                if let Err(e) = std::fs::set_permissions(path, permissions) {
                    tracing::warn!("Failed to restrict permissions on {}: {e}", path.display());
                }
            }
        }
    }

    #[cfg(not(unix))]
    fn restrict_permissions(_path: &Path) {}

    /// Copy an unparseable settings file aside so the user can recover their
    /// configuration by hand.
    ///
    /// Review C1: `load()` used to fall back to defaults leaving the corrupt
    /// file in place, and the next save then rotated that corrupt file onto
    /// `settings.json.bak` — destroying the last known-good copy. The
    /// quarantine copy keeps the (possibly mostly-valid) content available at
    /// `settings.json.corrupt` no matter what happens afterwards.
    fn quarantine_corrupt_file(path: &Path) {
        let corrupt_path = path.with_extension("json.corrupt");
        match fs::copy(path, &corrupt_path) {
            Ok(_) => tracing::error!(
                "Settings file {} is unreadable — a copy has been saved to {}. \
                 Fix or delete one of the two files; defaults are in use until \
                 settings are saved again.",
                path.display(),
                corrupt_path.display()
            ),
            Err(e) => tracing::error!(
                "Settings file {} is unreadable ({e}) and could not be copied \
                 aside to {} — defaults are in use until settings are saved again.",
                path.display(),
                corrupt_path.display()
            ),
        }
    }

    /// Load settings from disk, creating defaults if the file doesn't exist.
    pub fn load() -> Self {
        let path = Self::settings_path();
        match fs::read_to_string(&path) {
            Ok(content) => match serde_json::from_str::<Self>(&content) {
                Ok(mut settings) => {
                    tracing::debug!("Loaded settings from {}", path.display());
                    settings.normalise_auto_winter_thresholds(&AUTO_WINTER_THRESHOLDS_LOGGED);
                    settings.migrate_legacy_pause_records();
                    settings
                }
                Err(e) => {
                    tracing::warn!("Failed to parse settings: {}, using defaults", e);
                    Self::quarantine_corrupt_file(&path);
                    Self::default()
                }
            },
            Err(_) => {
                tracing::info!("No settings file found, using defaults");
                // NOTE: do not auto-save defaults here. A `load()` should be
                // side-effect-free so tests can call it safely without
                // polluting the user's real `~/.givenergy-local/` directory.
                // The directory and file are created on the first explicit
                // save (e.g. when the user configures a host/IP in Settings).
                Self::default()
            }
        }
    }

    /// Move a pre-#529 AIO dispatch-hold capture into the shared native-pause
    /// record. The old field is cleared so the next save drops it; a record
    /// already present wins, so this is safe to run on every load.
    fn migrate_legacy_pause_records(&mut self) {
        if self.native_pause_hold.is_none() {
            if let Some(legacy) = self.dispatch_hold_native.take() {
                tracing::info!(
                    serial = %legacy.inverter_serial,
                    "Migrating the AIO dispatch-hold pause capture to the shared native-pause record"
                );
                self.native_pause_hold = Some(
                    crate::inverter::native_pause::NativePauseHold::from_legacy_dispatch(&legacy),
                );
            }
        } else {
            // A newer record is authoritative; discard the old shape so it
            // can't be restored by accident on a later load.
            self.dispatch_hold_native = None;
        }
        // The charge cap's own capture becomes the record's charge owner
        // (issue #529, phase 4).
        if let Some(cap) = self.charge_cap_hold.take() {
            tracing::info!(
                serial = %cap.inverter_serial,
                "Migrating the charge cap's pause capture to the shared native-pause record"
            );
            self.native_pause_hold = crate::inverter::native_pause::merge_charge_cap_capture(
                self.native_pause_hold.take(),
                cap,
            );
        }
    }

    /// Load settings on Tokio's blocking pool. File-backed settings are small,
    /// but handlers must not perform even that synchronous I/O on an async
    /// worker thread.
    pub async fn load_async() -> Self {
        match tokio::task::spawn_blocking(Self::load).await {
            Ok(settings) => settings,
            Err(error) => {
                tracing::error!("Settings load task failed: {error}; using defaults");
                Self::default()
            }
        }
    }

    /// Save current settings to disk using an atomic write (temp file + rename).
    ///
    /// A global mutex serializes concurrent saves so two async tasks don't
    /// race on the same temp file name — the old fixed temp name caused
    /// "No such file or directory" errors when one rename stole the temp
    /// out from under another. The temp file name also includes a timestamp
    /// to avoid collisions if the mutex is ever removed.
    pub fn save(&self) -> Result<(), String> {
        let _lock = settings_lock();
        self.save_unlocked()
    }

    /// Write settings to disk. Caller must hold `SETTINGS_LOCK`.
    fn save_unlocked(&self) -> Result<(), String> {
        let path = Self::settings_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create settings dir: {}", e))?;
        }

        // Keep a rolling backup of the previous good version so any user can
        // manually revert if a save corrupts their config (e.g. a migration
        // that rewrites settings on first load). The .bak always holds the
        // file as it was *before* this save.
        //
        // Review C1: only rotate when the on-disk file actually parses. If
        // the current file is corrupt, copying it here would destroy the last
        // known-good backup the moment defaults get saved over it; the
        // corrupt content is quarantined at `settings.json.corrupt` instead.
        let bak_path = path.with_extension("json.bak");
        if path.exists() {
            let current_parses = fs::read_to_string(&path)
                .ok()
                .and_then(|content| serde_json::from_str::<Settings>(&content).ok())
                .is_some();
            if current_parses {
                if let Err(e) = fs::copy(&path, &bak_path) {
                    tracing::warn!("Failed to create settings backup: {e}");
                }
            } else {
                Self::quarantine_corrupt_file(&path);
                tracing::warn!(
                    "Not updating settings backup: current file is unparseable, \
                     previous backup at {} is preserved",
                    bak_path.display()
                );
            }
        }

        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("Failed to serialize settings: {}", e))?;

        // Write to a temp file first so a crash mid-write never corrupts
        // the real file. `rename()` is atomic on POSIX — readers either see
        // the old complete file or the new complete file.
        let tmp_path = path.with_extension("json.tmp");
        // Clean up any orphaned temp file from a previous crash.
        let _ = std::fs::remove_file(&tmp_path);
        // Keep the write-capable handle through the durability flush. On
        // Windows, File::open() creates a read-only handle and sync_all()
        // maps to FlushFileBuffers, which rejects handles without write
        // access with ERROR_ACCESS_DENIED (issue #300).
        let mut tmp_file = fs::File::create(&tmp_path)
            .map_err(|e| format!("Failed to write temp settings: {e}"))?;
        tmp_file
            .write_all(json.as_bytes())
            .map_err(|e| format!("Failed to write temp settings: {e}"))?;
        tmp_file
            .sync_all()
            .map_err(|e| format!("Failed to sync temp settings: {e}"))?;
        drop(tmp_file);
        fs::rename(&tmp_path, &path)
            .map_err(|e| format!("Failed to rename settings file: {}", e))?;
        if let Some(parent) = path.parent() {
            sync_directory(parent)?;
        }
        Self::restrict_permissions(&path);
        Self::restrict_permissions(&bak_path);

        tracing::debug!("Settings saved to {}", path.display());
        Ok(())
    }

    /// Atomically load, mutate, and save settings under a single lock.
    ///
    /// The plain `load()` + mutate + `save()` pattern is racy: two callers
    /// can each load the same baseline, mutate different fields, then both
    /// save back — the second save overwrites the first's field change
    /// (review finding #5). `update()` holds the global settings lock across
    /// the whole read-modify-write so concurrent writers cannot clobber each
    /// other's fields. The closure receives the freshly-loaded settings,
    /// mutates it in place, and returns a payload for the caller (typically
    /// a snapshot of the post-mutation state for logging or follow-up
    /// actions) — captured under the lock, so it cannot race with a
    /// concurrent writer the way a post-save `load()` can.
    pub fn update<T, F>(f: F) -> Result<T, String>
    where
        F: FnOnce(&mut Settings) -> T,
    {
        let _lock = settings_lock();

        // Test-only fault injection: endpoint tests need to exercise the
        // persistence-failure branches (schedule rollback, physical-write
        // compensation) without a real I/O fault on the settings file.
        #[cfg(test)]
        if TEST_UPDATE_FAILURES_PENDING.load(std::sync::atomic::Ordering::Acquire) > 0 {
            TEST_UPDATE_FAILURES_PENDING.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            return Err("injected settings update failure".to_string());
        }

        let mut settings = Self::load();
        // Snapshot before mutation so a no-op closure doesn't touch the
        // file (mtime churn, backup churn, extra fsync). This covers the
        // `persist_auto_winter_run` steady-state poll where winter mode
        // isn't transitioning but `update()` is still called — the file
        // must stay untouched unless the two winter fields actually change.
        let before = serde_json::to_string(&settings)
            .map_err(|e| format!("Failed to serialize settings: {e}"))?;
        let payload = f(&mut settings);
        let after = serde_json::to_string(&settings)
            .map_err(|e| format!("Failed to serialize settings: {e}"))?;
        if before != after {
            settings.save_unlocked()?;
        }
        Ok(payload)
    }

    /// Run [`Settings::update`] on Tokio's blocking pool.
    pub async fn update_async<T, F>(f: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&mut Settings) -> T + Send + 'static,
    {
        tokio::task::spawn_blocking(move || Self::update(f))
            .await
            .map_err(|error| format!("Settings update task failed: {error}"))?
    }

    /// Like [`Settings::update`], but the closure can REJECT the write.
    ///
    /// Validation-heavy callers (e.g. `update_settings`) need all-or-nothing
    /// semantics: if any field in the request is invalid, nothing may be
    /// persisted. A `FnOnce(&mut Settings)` closure cannot abort the save —
    /// by the time the closure returns, the mutation has already happened
    /// and `update()` will unconditionally save it. `try_update` runs the
    /// closure as `FnOnce(&mut Settings) -> Result<T, String>`; on `Err`
    /// the (partially-mutated) settings are DISCARDED and nothing is
    /// written to disk, so a rejected request leaves settings untouched.
    pub fn try_update<T, F>(f: F) -> Result<Result<T, String>, String>
    where
        F: FnOnce(&mut Settings) -> Result<T, String>,
    {
        let _lock = settings_lock();

        let mut settings = Self::load();
        match f(&mut settings) {
            Ok(payload) => {
                settings.save_unlocked()?;
                Ok(Ok(payload))
            }
            Err(rejection) => Ok(Err(rejection)),
        }
    }

    /// Run [`Settings::try_update`] on Tokio's blocking pool.
    pub async fn try_update_async<T, F>(f: F) -> Result<Result<T, String>, String>
    where
        T: Send + 'static,
        F: FnOnce(&mut Settings) -> Result<T, String> + Send + 'static,
    {
        tokio::task::spawn_blocking(move || Self::try_update(f))
            .await
            .map_err(|error| format!("Settings update task failed: {error}"))?
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn default_settings() {
        let s = Settings::default();
        // Forecast efficiencies (issue #283): 90% charge / 95% discharge
        // — round-trip ≈ 85.5%, in line with GivEnergy LV assumptions.
        assert!((s.forecast_charge_efficiency - 0.9).abs() < 1e-9);
        assert!((s.forecast_discharge_efficiency - 0.95).abs() < 1e-9);
        assert!(s.host.is_empty());
        assert_eq!(s.port, 8899);
        assert!(s.serial.is_empty());
        assert_eq!(s.poll_interval, 60);
        assert_eq!(s.http_port, 7337);
        assert!(s.auto_connect);
        assert!(s.evc_host.is_empty());
        assert_eq!(s.evc_port, 502);
        assert!(!s.auto_winter_enabled);
        // GivEnergy's own winter mode starts below about 2 degrees; recovery
        // is a degree above, since a night's charge warms the battery well
        // past it.
        assert_eq!(s.auto_winter_cold_threshold, 2.0);
        assert_eq!(s.auto_winter_recovery_threshold, 3.0);
        assert_eq!(s.auto_winter_debounce_readings, 10);
        assert_eq!(s.auto_winter_saved_enable_target, None);
        assert_eq!(s.auto_winter_saved_target_soc, None);
        assert_eq!(s.auto_winter_burst, None);
        assert!(!s.load_limiter_enabled);
        assert_eq!(s.load_limiter_threshold_w, 3000);
        assert_eq!(s.load_limiter_trigger_delay_minutes, 5);
        assert_eq!(s.load_limiter_start_hour, 0);
        assert_eq!(s.load_limiter_end_hour, 0);
        assert!(!s.load_limiter_active_persisted);
        assert!(!s.temperature_limiter_enabled);
        assert_eq!(s.temperature_limiter_high_threshold, 60.0);
        assert_eq!(s.temperature_limiter_recovery_threshold, 55.0);
        assert_eq!(s.temperature_limiter_confirmation_readings, 3);
        assert!(!s.temperature_limiter_active_persisted);
        // Autostart must default to OFF — we never silently register the
        // app to launch on login, the user has to opt in via Settings.
        // See issue #117.
        assert!(!s.autostart_enabled);
        // Read-only API key must be empty by default; port must default to 7338.
        assert_eq!(s.api_key, "");
        assert_eq!(s.api_port, 7338);
        // Discharge-slot backup (issue #137) defaults to None — no schedule
        // to restore until the user enters Eco / Pause / Export Paused at
        // least once with a configured discharge schedule.
        assert_eq!(s.discharge_slots_backup, None);
        // Issue #110: solar array capacities default to unset so an existing
        // install sees no behaviour change until the user opts in.
        assert_eq!(s.pv1_rated_kw, 0.0);
        assert_eq!(s.pv2_rated_kw, 0.0);
        assert!(s.solar_arrays.is_empty());
        // Issue #473: no meter names, so every meter keeps its address title.
        assert!(s.meter_names.is_empty());
        // Issue #474: the car line is opt-in, so no display-only fetching.
        assert!(!s.status_show_car_charging);
        // Issue #472: the battery runtime line is opt-in; settings.json since
        // #476 so every browser shares it.
        assert!(!s.status_show_battery_runtime);
        // Issue #498: the orbit's status words start on, Home Excludes Car
        // Charging off, as they did in localStorage.
        assert!(s.status_show_flow_status_words);
        assert!(!s.status_home_excludes_car);
        // Issue #212 starts with no supplier credentials (which is also "off").
        assert!(s.octopus_api_key.is_empty());
        assert!(s.octopus_account_number.is_empty());
        assert_eq!(s.octopus_gas_unit, "unknown");
        assert_eq!(s.octopus_economy7_start, "00:30");
        assert_eq!(s.octopus_economy7_end, "07:30");
    }

    #[test]
    fn an_unreadable_charge_cap_hold_loads_as_none_without_losing_settings() {
        let mut json = serde_json::to_value(Settings::default()).expect("json");
        json["host"] = serde_json::json!("10.0.0.9");
        json["charge_cap_hold"] = serde_json::json!({
            "inverter_serial": "SA1234",
            "device_type_code": "3001",
            "prior_slot_start": null,
            "prior_slot_end": null
        });
        let loaded: Settings = serde_json::from_value(json).expect("settings still load");
        assert_eq!(loaded.charge_cap_hold, None);
        assert_eq!(loaded.host, "10.0.0.9");
    }

    #[test]
    fn charge_cap_defaults_off_and_an_old_capture_migrates_on_load() {
        let s = Settings::default();
        assert!(!s.charge_cap.enabled);
        assert_eq!(s.charge_cap_hold, None);

        crate::test_util::with_isolated_config_dir(|| {
            let mut s = Settings::default();
            s.charge_cap.enabled = true;
            s.charge_cap.cap_soc = 90;
            s.charge_cap.resume_soc = 85;
            s.charge_cap_hold = Some(crate::inverter::charge_cap::ChargeCapHold {
                inverter_serial: "SA1234".into(),
                device_type_code: "8001".into(),
                prior_slot_start: 1600,
                prior_slot_end: 1900,
                mode_only: false,
            });
            s.save().expect("save");
            let loaded = Settings::load();
            assert_eq!(loaded.charge_cap, s.charge_cap);
            // The old capture becomes the shared record's charge owner.
            assert_eq!(loaded.charge_cap_hold, None);
            let record = loaded.native_pause_hold.expect("migrated");
            assert_eq!(record.inverter_serial, "SA1234");
            assert_eq!(record.owners, crate::inverter::native_pause::OWNER_CHARGE);
            assert_eq!(record.prior(), (0, 1600, 1900));
            assert_eq!(record.applied(), (1, 0, 2359));
        });
    }

    #[test]
    fn settings_without_charge_cap_fields_load_with_it_off() {
        let mut json = serde_json::to_value(Settings::default()).expect("json");
        let map = json.as_object_mut().expect("object");
        map.remove("charge_cap");
        map.remove("charge_cap_hold");
        let s: Settings = serde_json::from_value(json).expect("parse");
        assert_eq!(
            s.charge_cap,
            crate::inverter::charge_cap::ChargeCapConfig::default()
        );
        assert_eq!(s.charge_cap_hold, None);
    }

    #[test]
    fn save_removes_temporary_file_after_atomic_replace() {
        crate::test_util::with_isolated_config_dir(|| {
            let settings = Settings {
                host: "192.168.1.50".to_string(),
                ..Settings::default()
            };
            settings.save().expect("isolated settings save");

            let dir = Settings::settings_dir();
            assert!(dir.join("settings.json").is_file());
            assert!(!dir.join("settings.json.tmp").exists());
            assert_eq!(Settings::load().host, "192.168.1.50");
        });
    }

    #[test]
    fn poisoned_settings_lock_is_recovered() {
        let mutex = Arc::new(Mutex::new(()));
        let poisoned_mutex = Arc::clone(&mutex);
        let join = std::thread::spawn(move || {
            let _guard = poisoned_mutex
                .lock()
                .expect("local mutex should start healthy");
            panic!("intentionally poison the local mutex");
        })
        .join();
        assert!(join.is_err());

        let guard = recover_lock(&mutex);
        drop(guard);
        let _guard = recover_lock(&mutex);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn async_update_persists_off_worker() {
        crate::test_util::with_isolated_config_dir_async(|| async {
            Settings::update_async(|settings| {
                settings.host = "192.168.1.51".to_string();
            })
            .await
            .expect("async settings update");

            assert_eq!(Settings::load().host, "192.168.1.51");
        })
        .await;
    }

    #[test]
    fn auto_winter_thresholds_from_older_versions_load_in_range() {
        // Issue #515: with bursts, the old 8/12 defaults would grid-charge
        // all day below 8 °C, and the sliders can't show 12.
        crate::test_util::with_isolated_config_dir(|| {
            for (saved, loaded) in [
                ((8.0, 12.0), (2.0, 3.0)),
                ((5.0, 12.0), (5.0, 10.0)),
                ((12.0, 15.0), (9.0, 10.0)),
                ((4.0, 6.0), (4.0, 6.0)),
            ] {
                let s = Settings {
                    auto_winter_cold_threshold: saved.0,
                    auto_winter_recovery_threshold: saved.1,
                    ..Default::default()
                };
                s.save().expect("save");
                let s = Settings::load();
                assert_eq!(
                    (
                        s.auto_winter_cold_threshold,
                        s.auto_winter_recovery_threshold
                    ),
                    loaded,
                    "saved {saved:?}"
                );
            }
        });
    }

    /// Brian's log on #518 filled with the threshold line: the correction is
    /// in memory only (`load` stays side-effect free), so every load until
    /// the next save repeated it. It's logged once per process now, and the
    /// values are still corrected on every load.
    #[test]
    fn old_auto_winter_thresholds_are_corrected_every_load_but_logged_once() {
        use tracing_subscriber::layer::SubscriberExt;
        let ring = std::sync::Arc::new(crate::server::logs::LogRing::new(50));
        let subscriber = tracing_subscriber::Registry::default()
            .with(crate::server::logs::LogCaptureLayer::new(ring.clone()));
        let _guard =
            tracing::dispatcher::set_default(&tracing::dispatcher::Dispatch::new(subscriber));
        let logged = std::sync::atomic::AtomicBool::new(false);

        for _ in 0..3 {
            let mut s = Settings {
                auto_winter_cold_threshold: 8.0,
                auto_winter_recovery_threshold: 12.0,
                ..Default::default()
            };
            s.normalise_auto_winter_thresholds(&logged);
            assert_eq!(
                (
                    s.auto_winter_cold_threshold,
                    s.auto_winter_recovery_threshold
                ),
                (2.0, 3.0)
            );
        }

        let lines: Vec<String> = ring
            .read_all()
            .into_iter()
            .filter(|l| l.contains("Auto winter: thresholds"))
            .collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
    }

    #[test]
    fn settings_saved_with_the_old_auto_winter_target_still_load() {
        // Before issue #515 the mode kept a Target SOC of its own. Old
        // settings files still carry it; it is ignored, and the saved
        // register values it left behind are kept for the one-off put-back.
        let legacy = r#"{
            "host": "192.168.1.50",
            "port": 8899,
            "serial": "",
            "poll_interval": 60,
            "auto_connect": true,
            "import_tariff": 0.285,
            "export_tariff": 0.15,
            "hidden_panels": [],
            "evc_host": "",
            "disable_auto_discovery": true,
            "auto_winter_enabled": true,
            "auto_winter_cold_threshold": 8.0,
            "auto_winter_recovery_threshold": 12.0,
            "auto_winter_target_soc": 20,
            "auto_winter_saved_enable_target": false,
            "auto_winter_saved_target_soc": 100
        }"#;
        let decoded: Settings = serde_json::from_str(legacy).unwrap();
        assert!(decoded.auto_winter_enabled);
        assert_eq!(decoded.auto_winter_cold_threshold, 8.0);
        assert_eq!(decoded.auto_winter_saved_enable_target, Some(false));
        assert_eq!(decoded.auto_winter_saved_target_soc, Some(100));
        assert_eq!(decoded.auto_winter_burst, None);
    }

    #[test]
    fn settings_roundtrip() {
        let s = Settings {
            host: "10.0.0.50".to_string(),
            port: 502,
            serial: "TEST123".to_string(),
            poll_interval: 10,
            write_pacing_ms: 1500,
            http_port: 8080,
            auto_connect: false,
            import_tariff: 0.30,
            export_tariff: 0.15,
            import_standing_charge_p_per_day: 54.86,
            auto_winter_enabled: true,
            auto_winter_cold_threshold: 5.0,
            auto_winter_recovery_threshold: 10.0,
            auto_winter_debounce_readings: 5,
            auto_winter_saved_enable_target: Some(true),
            auto_winter_saved_target_soc: Some(80),
            auto_winter_burst: Some(crate::inverter::auto_winter::AutoWinterBurst {
                serial: "SN1".into(),
                baseline_start: 2330,
                baseline_end: 530,
                baseline_enable_charge: true,
                start: 1410,
                end: 1440,
                ends_at: 1_800_000_000,
                resends: 1,
                previous: Some((1340, 1410)),
            }),
            load_limiter_enabled: true,
            load_limiter_threshold_w: 5000,
            load_limiter_trigger_delay_minutes: 10,
            load_limiter_start_hour: 16,
            load_limiter_start_minute: 0,
            load_limiter_end_hour: 20,
            load_limiter_end_minute: 0,
            load_limiter_active_persisted: false,
            load_limiter_saved_reserve: None,
            temperature_limiter_enabled: true,
            temperature_limiter_high_threshold: 64.0,
            temperature_limiter_recovery_threshold: 56.0,
            temperature_limiter_confirmation_readings: 4,
            temperature_limiter_active_persisted: true,
            discharge_floor_enabled: false,
            discharge_floor_soc: 50,
            discharge_floor_saved_reserve: None,
            evc_host: String::new(),
            evc_port: default_evc_port(),
            import_tariff_config: None,
            export_tariff_config: None,
            tariff_source: TariffSource::default(),
            gas_tariff_p_per_kwh: 0.0,
            gas_standing_charge_p_per_day: 0.0,
            octopus_tariff_applied: OctopusTariffApplied::default(),
            agile_enabled: true,
            agile_scope: AgileScope::Full,
            agile_region: "B".to_string(),
            agile_charge_threshold: 12.5,
            agile_discharge_threshold: 35.0,
            agile_api_base_url: String::new(),
            cosy_enabled: false,
            adaptive_charge_enabled: true,
            adaptive_charge_config: AdaptiveChargeConfig::default(),
            adaptive_charge_saved_limit: None,
            cosy_slots: vec![],
            cosy_active_persisted: false,
            cosy_preloaded_slot: None,
            agile_state_persisted: "discharging".to_string(),
            hidden_panels: Vec::new(),
            alerts_config: AlertsConfig::default(),
            check_for_updates: default_check_for_updates(),
            history_backup: HistoryBackupConfig::default(),
            forecast_min_soc_pct: default_forecast_min_soc_pct(),
            forecast_plan_auto_refresh: false,
            forecast_plan_auto_apply_enabled: false,
            forecast_plan_auto_apply_lead_minutes: default_forecast_plan_auto_apply_lead_minutes(),
            forecast_plan_strategy: PlanStrategy::MinSoc,
            forecast_plan_every_cheap_window: false,
            forecast_plan_spread_charge: false,
            forecast_plan_armed_target_pct: None,
            forecast_exclude_load_above_kw: None,
            forecast_temperature_correction: false,
            forecast_heating_base_temp_c: default_forecast_heating_base_temp_c(),
            car_charger_current_a: default_car_charger_current_a(),
            weather_config: WeatherConfig {
                enabled: true,
                postcode: "SW1A 1AA".to_string(),
                latitude: Some(51.501009),
                longitude: Some(-0.141588),
                last_backfill_completed: Some(
                    chrono::NaiveDate::from_ymd_opt(2025, 1, 15).unwrap(),
                ),
                open_meteo_base_url: "https://api.open-meteo.com".to_string(),
            },
            forecast_charge_efficiency: 0.88,
            forecast_discharge_efficiency: 0.93,
            octopus_api_key: "sk_test".to_string(),
            octopus_account_number: "A-1234ABCD".to_string(),
            octopus_api_base_url: String::new(),
            octopus_gas_unit: "kwh".to_string(),
            octopus_gas_enabled: true,
            octopus_economy7_start: "00:30".to_string(),
            octopus_economy7_end: "07:30".to_string(),
            disable_auto_discovery: true,
            second_hem_url: String::new(),
            autostart_enabled: true,
            minimise_to_tray: false,
            start_minimised: false,
            api_key: String::new(),
            api_credential: None,
            api_port: 0,
            api_control_enabled: false,
            api_bind_address: None,
            api_allowed_origins: None,
            api_trusted_proxies: Vec::new(),
            last_known_schedule: None,
            schedule_reset_notice: None,
            discharge_slots_backup: Some(vec![
                DischargeSlotBackup {
                    enabled: true,
                    start_hour: 16,
                    start_minute: 0,
                    end_hour: 19,
                    end_minute: 30,
                    target_soc: 4,
                },
                DischargeSlotBackup {
                    enabled: true,
                    start_hour: 21,
                    start_minute: 0,
                    end_hour: 23,
                    end_minute: 0,
                    target_soc: 4,
                },
            ]),
            timed_export_schedule_enabled: false,
            timed_export_slots: Vec::new(),
            timed_export_slots_require_clear: false,
            timed_export_stop_pending: false,
            export_once_events: Vec::new(),
            octopus_sessions_mode: crate::octopus_sessions::SessionsMode::Off,
            octopus_sessions_announced: Vec::new(),
            octopus_sessions_reminded: Vec::new(),
            octopus_sessions_export_slot: default_sessions_export_slot(),
            octopus_sessions_export_floor_soc: default_sessions_export_floor_soc(),
            octopus_sessions_skipped: Vec::new(),
            octopus_sessions_booked: Vec::new(),
            octopus_sessions_auto_join: false,
            octopus_sessions_join_attempted: Vec::new(),
            octopus_dispatch_hold: false,
            dispatch_hold_active_persisted: false,
            native_pause_hold: None,
            manual_pause_active: false,
            dispatch_hold_native: None,
            octopus_dispatch_charge: false,
            status_show_car_charging: false,
            status_show_battery_runtime: false,
            status_show_flow_status_words: true,
            status_home_excludes_car: false,
            dispatch_charge_run: None,
            plan_charge_rate_run: None,
            battery_calibration_run: None,
            battery_calibration_last: None,
            charge_cap: Default::default(),
            charge_cap_hold: None,
            // Issue #110: solar array capacities must round-trip exactly.
            pv1_rated_kw: 6.0,
            pv2_rated_kw: 4.2,
            solar_arrays: vec![
                SolarArrayConfig {
                    meter_address: 1,
                    name: "East roof".to_string(),
                    rated_kw: 6.0,
                },
                SolarArrayConfig {
                    meter_address: 2,
                    name: String::new(),
                    rated_kw: 4.2,
                },
            ],
            // Issue #277: solar meter midnight baselines round-trip keyed
            // by decimal meter address.
            solar_meter_baselines: [(
                "1".to_string(),
                SolarMeterBaseline {
                    day: "2026-08-19".to_string(),
                    e_import_kwh: 100.5,
                    e_export_kwh: 88.25,
                },
            )]
            .into_iter()
            .collect(),
            meter_names: [("2".to_string(), "Solar Main Roof".to_string())]
                .into_iter()
                .collect(),
        };
        let json = serde_json::to_string(&s).unwrap();
        let decoded: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.host, "10.0.0.50");
        assert_eq!(decoded.port, 502);
        assert_eq!(decoded.serial, "TEST123");
        assert_eq!(decoded.poll_interval, 10);
        assert_eq!(decoded.http_port, 8080);
        assert!(!decoded.auto_connect);
        assert!(decoded.auto_winter_enabled);
        assert_eq!(decoded.auto_winter_cold_threshold, 5.0);
        assert_eq!(decoded.auto_winter_recovery_threshold, 10.0);
        assert_eq!(decoded.auto_winter_debounce_readings, 5);
        assert_eq!(decoded.auto_winter_saved_enable_target, Some(true));
        assert_eq!(decoded.auto_winter_saved_target_soc, Some(80));
        assert_eq!(decoded.auto_winter_burst, s.auto_winter_burst);
        assert!(decoded.load_limiter_enabled);
        assert_eq!(decoded.load_limiter_threshold_w, 5000);
        assert_eq!(decoded.load_limiter_trigger_delay_minutes, 10);
        assert_eq!(decoded.load_limiter_start_hour, 16);
        assert_eq!(decoded.load_limiter_end_hour, 20);
        assert!(decoded.temperature_limiter_enabled);
        assert_eq!(decoded.temperature_limiter_high_threshold, 64.0);
        assert_eq!(decoded.temperature_limiter_recovery_threshold, 56.0);
        assert_eq!(decoded.temperature_limiter_confirmation_readings, 4);
        assert!(decoded.temperature_limiter_active_persisted);
        assert!(decoded.autostart_enabled);
        // Weather config roundtrips with all fields populated.
        assert!(decoded.weather_config.enabled);
        assert_eq!(decoded.weather_config.postcode, "SW1A 1AA");
        assert_eq!(decoded.weather_config.latitude, Some(51.501009));
        // Issue #283: forecast efficiencies round-trip through save/load.
        assert!((decoded.forecast_charge_efficiency - 0.88).abs() < 1e-9);
        assert!((decoded.forecast_discharge_efficiency - 0.93).abs() < 1e-9);
        assert_eq!(decoded.weather_config.longitude, Some(-0.141588));
        assert_eq!(
            decoded.weather_config.last_backfill_completed,
            Some(chrono::NaiveDate::from_ymd_opt(2025, 1, 15).unwrap())
        );
        assert_eq!(
            decoded.weather_config.open_meteo_base_url,
            "https://api.open-meteo.com"
        );
        // Discharge-slot backup roundtrips with all fields populated (issue #137).
        let backup = decoded
            .discharge_slots_backup
            .as_ref()
            .expect("backup must round-trip through JSON");
        assert_eq!(backup.len(), 2);
        assert!(backup[0].enabled);
        assert_eq!(backup[0].start_hour, 16);
        assert_eq!(backup[0].start_minute, 0);
        assert_eq!(backup[0].end_hour, 19);
        assert_eq!(backup[0].end_minute, 30);
        assert_eq!(backup[0].target_soc, 4);
        assert_eq!(backup[1].start_hour, 21);
        assert_eq!(backup[1].end_hour, 23);
        // Issue #110: solar array capacities round-trip with names + ratings.
        assert_eq!(decoded.pv1_rated_kw, 6.0);
        assert_eq!(decoded.pv2_rated_kw, 4.2);
        assert_eq!(decoded.solar_arrays.len(), 2);
        assert_eq!(decoded.solar_arrays[0].meter_address, 1);
        assert_eq!(decoded.solar_arrays[0].name, "East roof");
        assert_eq!(decoded.meter_names["2"], "Solar Main Roof");
        assert_eq!(decoded.solar_arrays[0].rated_kw, 6.0);
        assert_eq!(decoded.solar_arrays[1].meter_address, 2);
        assert!(decoded.solar_arrays[1].name.is_empty());
        assert_eq!(decoded.solar_arrays[1].rated_kw, 4.2);
        // Issue #277: baselines round-trip with day + counters intact.
        let baseline = decoded
            .solar_meter_baselines
            .get("1")
            .expect("baseline must round-trip");
        assert_eq!(baseline.day, "2026-08-19");
        assert_eq!(baseline.e_import_kwh, 100.5);
        assert_eq!(baseline.e_export_kwh, 88.25);
    }

    /// AlertsConfig pushover fields must survive a full JSON round-trip and
    /// default to empty strings (so existing on-disk `settings.json` files
    /// written before Pushover shipped still load without error). See #101.
    #[test]
    fn alerts_config_pushover_roundtrip_and_defaults() {
        let mut cfg = AlertsConfig::default();
        // Defaults are empty — forward-compat with pre-#101 settings files.
        assert_eq!(cfg.pushover_app_token, "");
        assert_eq!(cfg.pushover_user_key, "");

        cfg.pushover_app_token = "test-app-token-123".to_string();
        cfg.pushover_user_key = "test-user-key-456".to_string();
        let json = serde_json::to_string(&cfg).unwrap();
        let decoded: AlertsConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.pushover_app_token, "test-app-token-123");
        assert_eq!(decoded.pushover_user_key, "test-user-key-456");
        assert_eq!(decoded.inverter_temp_min, 8.0);
        assert_eq!(decoded.inverter_temp_max, 60.0);
    }

    /// A settings.json written before Pushover shipped (no pushover_* keys)
    /// must still deserialize into the current struct, with the pushover
    /// fields filling in as empty-string defaults via `#[serde(default)]`.
    #[test]
    fn legacy_alerts_config_without_pushover_loads() {
        let legacy = r#"{
            "enabled": false,
            "telegram_bot_token": "",
            "telegram_chat_id": "",
            "cooldown_minutes": 30,
            "batt_temp_min": 0.0,
            "batt_temp_max": 0.0,
            "soc_min": 4,
            "soc_max": 100,
            "grid_offline_enabled": false,
            "battery_over_temp_enabled": false,
            "battery_connection_lost_enabled": true,
            "solar_clipping_enabled": false,
            "solar_clipping_ceiling_w": 0,
            "ntfy_topic": "",
            "ntfy_server": "https://ntfy.sh",
            "daily_report_enabled": false,
            "daily_report_hour": 8,
            "daily_report_minute": 0
        }"#;
        let decoded: AlertsConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(decoded.pushover_app_token, "");
        assert_eq!(decoded.pushover_user_key, "");
        assert_eq!(decoded.cooldown_minutes, 30);
        assert_eq!(decoded.ntfy_server, "https://ntfy.sh");
        assert_eq!(decoded.inverter_temp_min, 8.0);
        assert_eq!(decoded.inverter_temp_max, 60.0);
        // Battery health alerts (issue #393) default on for existing users.
        assert!(decoded.cell_spread_alert_enabled);
        assert!(decoded.soc_anomaly_alert_enabled);
    }

    #[test]
    fn schedule_reset_state_defaults_off_and_round_trips() {
        // Files from before issue #397 carry neither field.
        let mut json = serde_json::to_value(Settings::default()).unwrap();
        let object = json.as_object_mut().unwrap();
        object.remove("last_known_schedule");
        object.remove("schedule_reset_notice");
        object
            .get_mut("alerts_config")
            .and_then(|v| v.as_object_mut())
            .unwrap()
            .remove("schedule_reset_alert_enabled");
        let legacy: Settings = serde_json::from_value(json).unwrap();
        assert!(legacy.last_known_schedule.is_none());
        assert!(legacy.schedule_reset_notice.is_none());
        assert!(legacy.alerts_config.schedule_reset_alert_enabled);

        let settings = Settings {
            last_known_schedule: Some(crate::inverter::schedule_reset::KnownSchedule {
                saved_at: 1_700_000_000,
                device_type_code: "2201".to_string(),
                charge_slots: vec![DischargeSlotBackup {
                    enabled: true,
                    start_hour: 0,
                    start_minute: 30,
                    end_hour: 5,
                    end_minute: 30,
                    target_soc: 100,
                }],
                discharge_slots: Vec::new(),
                enable_charge: true,
                enable_discharge: false,
                battery_power_mode: 1,
            }),
            schedule_reset_notice: Some(crate::inverter::schedule_reset::ScheduleResetNotice {
                detected_at: 1_700_000_500,
            }),
            ..Settings::default()
        };
        let decoded: Settings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(decoded.last_known_schedule, settings.last_known_schedule);
        assert_eq!(
            decoded.schedule_reset_notice,
            settings.schedule_reset_notice
        );
    }

    #[test]
    fn schedule_reset_alert_toggle_round_trips_when_off() {
        let cfg = AlertsConfig {
            schedule_reset_alert_enabled: false,
            ..AlertsConfig::default()
        };
        let decoded: AlertsConfig =
            serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert!(!decoded.schedule_reset_alert_enabled);
    }

    #[test]
    fn battery_health_alert_toggles_round_trip_when_off() {
        let cfg = AlertsConfig {
            cell_spread_alert_enabled: false,
            soc_anomaly_alert_enabled: false,
            ..AlertsConfig::default()
        };
        let decoded: AlertsConfig =
            serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert!(!decoded.cell_spread_alert_enabled);
        assert!(!decoded.soc_anomaly_alert_enabled);
    }

    /// `settings.json` written before the weather feature shipped (no
    /// `weather_config` key at all) must still load. The struct's
    /// `#[serde(default)]` on every field produces `WeatherConfig::default()`
    /// — enabled is false, lat/lon are None, the URL stays at the
    /// non-commercial endpoint.
    #[test]
    fn legacy_settings_without_weather_loads() {
        // Minimal Settings JSON missing every optional field. Real legacy
        // files have many more fields; serde ignores unknowns not present
        // in the struct, so the absence of `weather_config` is the only
        // thing we exercise here.
        let legacy = r#"{
            "host": "192.168.1.50",
            "port": 8899,
            "serial": "",
            "poll_interval": 60,
            "auto_connect": true,
            "import_tariff": 0.285,
            "export_tariff": 0.15,
            "hidden_panels": [],
            "evc_host": "",
            "disable_auto_discovery": true
        }"#;
        let decoded: Settings = serde_json::from_str(legacy).unwrap();
        // Defaults populated via #[serde(default)] on WeatherConfig fields.
        assert!(!decoded.weather_config.enabled);
        assert_eq!(decoded.weather_config.postcode, "");
        assert_eq!(decoded.weather_config.latitude, None);
        assert_eq!(decoded.weather_config.longitude, None);
        assert_eq!(decoded.weather_config.last_backfill_completed, None);
        assert_eq!(
            decoded.weather_config.open_meteo_base_url,
            "https://api.open-meteo.com"
        );
        // Legacy files (pre-#137) carry no `discharge_slots_backup` key.
        // The `#[serde(default)]` on the new field produces `None` so the
        // upgrade path is silent — see the dedicated
        // `legacy_settings_without_discharge_slots_backup_loads` test.
        assert_eq!(decoded.discharge_slots_backup, None);
    }

    /// `settings.json` written before issue #283 has no forecast
    /// efficiency keys — both must load with their defaults so the SOC
    /// projection works immediately after upgrade.
    #[test]
    fn legacy_settings_without_forecast_efficiencies_loads() {
        let legacy = r#"{
            "host": "192.168.1.50",
            "port": 8899,
            "serial": "",
            "poll_interval": 60,
            "auto_connect": true
        }"#;
        let decoded: Settings = serde_json::from_str(legacy).unwrap();
        assert!((decoded.forecast_charge_efficiency - 0.9).abs() < 1e-9);
        assert!((decoded.forecast_discharge_efficiency - 0.95).abs() < 1e-9);
        // Issue #283 planner v2: legacy files without the new key get the
        // default; the user can tune it on the Forecast page.
        assert!((decoded.forecast_min_soc_pct - 20.0).abs() < 1e-9);
    }

    /// Issue #359: files written before the planner strategy existed load
    /// with the original minimum-SOC planner.
    #[test]
    fn legacy_settings_without_plan_strategy_default_to_min_soc() {
        let legacy = r#"{"host": "192.168.1.50", "port": 8899, "serial": "",
            "poll_interval": 60, "auto_connect": true}"#;
        let decoded: Settings = serde_json::from_str(legacy).unwrap();
        assert_eq!(decoded.forecast_plan_strategy, PlanStrategy::MinSoc);
        assert_eq!(
            Settings::default().forecast_plan_strategy,
            PlanStrategy::MinSoc
        );
    }

    /// The Octopus on/off switch was removed: saved credentials alone switch
    /// the integration on. A settings file written while the switch existed
    /// (on or off) must still load, keep its credentials, and drop the flag.
    #[test]
    fn legacy_octopus_enabled_flag_is_ignored_and_credentials_survive() {
        for flag in ["true", "false"] {
            let legacy = format!(
                r#"{{"host": "192.168.1.50", "port": 8899, "serial": "",
                "poll_interval": 60, "auto_connect": true, "octopus_enabled": {flag},
                "octopus_account_number": "A-1234ABCD", "octopus_api_key": "sk_live_x"}}"#
            );
            let decoded: Settings = serde_json::from_str(&legacy).unwrap();
            assert_eq!(decoded.octopus_account_number, "A-1234ABCD");
            assert_eq!(decoded.octopus_api_key, "sk_live_x");
            let rewritten = serde_json::to_value(&decoded).unwrap();
            assert!(rewritten.get("octopus_enabled").is_none(), "flag {flag}");
        }
    }

    /// Hiding gas is opt-in per household: files written before the setting
    /// existed keep showing gas, and an explicit "no gas" survives a save.
    #[test]
    fn octopus_gas_defaults_on_and_round_trips() {
        let legacy = r#"{"host": "192.168.1.50", "port": 8899, "serial": "",
            "poll_interval": 60, "auto_connect": true}"#;
        let decoded: Settings = serde_json::from_str(legacy).unwrap();
        assert!(decoded.octopus_gas_enabled);
        assert!(Settings::default().octopus_gas_enabled);

        let electricity_only = Settings {
            octopus_gas_enabled: false,
            ..Default::default()
        };
        let json = serde_json::to_string(&electricity_only).unwrap();
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert!(!back.octopus_gas_enabled);
    }

    #[test]
    fn plan_strategy_round_trips_as_snake_case() {
        let original = Settings {
            forecast_plan_strategy: PlanStrategy::HoldWindow,
            ..Default::default()
        };
        let json = serde_json::to_value(&original).unwrap();
        assert_eq!(json["forecast_plan_strategy"], "hold_window");
        let decoded: Settings = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.forecast_plan_strategy, PlanStrategy::HoldWindow);
    }

    #[test]
    fn plan_every_cheap_window_defaults_off_and_round_trips() {
        // Issue #453: an older settings.json loads with it off.
        let legacy = r#"{"host": "192.168.1.50", "port": 8899, "serial": "",
            "poll_interval": 60, "auto_connect": true}"#;
        let decoded: Settings = serde_json::from_str(legacy).unwrap();
        assert!(!decoded.forecast_plan_every_cheap_window);
        assert!(!Settings::default().forecast_plan_every_cheap_window);
        let original = Settings {
            forecast_plan_every_cheap_window: true,
            ..Default::default()
        };
        let json = serde_json::to_string(&original).unwrap();
        let decoded: Settings = serde_json::from_str(&json).unwrap();
        assert!(decoded.forecast_plan_every_cheap_window);
    }

    #[test]
    fn plan_spread_charge_defaults_off_and_round_trips() {
        // Issue #483: an older settings.json loads with it off.
        let legacy = r#"{"host": "192.168.1.50", "port": 8899, "serial": "",
            "poll_interval": 60, "auto_connect": true}"#;
        let decoded: Settings = serde_json::from_str(legacy).unwrap();
        assert!(!decoded.forecast_plan_spread_charge);
        assert!(!Settings::default().forecast_plan_spread_charge);
        let original = Settings {
            forecast_plan_spread_charge: true,
            ..Default::default()
        };
        let json = serde_json::to_string(&original).unwrap();
        let decoded: Settings = serde_json::from_str(&json).unwrap();
        assert!(decoded.forecast_plan_spread_charge);
    }

    #[test]
    fn planner_armed_target_defaults_to_none_and_round_trips() {
        let legacy = r#"{"host": "192.168.1.50", "port": 8899, "serial": "",
            "poll_interval": 60, "auto_connect": true}"#;
        let decoded: Settings = serde_json::from_str(legacy).unwrap();
        assert_eq!(decoded.forecast_plan_armed_target_pct, None);
        let original = Settings {
            forecast_plan_armed_target_pct: Some(62),
            ..Default::default()
        };
        let json = serde_json::to_string(&original).unwrap();
        let decoded: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.forecast_plan_armed_target_pct, Some(62));
    }

    /// A strategy written by a newer build must not make an older one
    /// discard the whole settings file after a downgrade.
    #[test]
    fn unknown_plan_strategy_falls_back_without_losing_other_settings() {
        for raw in [r#""fastest""#, "42", "null", r#"{"x":1}"#] {
            let file = format!(
                r#"{{"host": "192.168.1.77", "port": 8899, "serial": "",
                "poll_interval": 60, "auto_connect": true, "forecast_plan_strategy": {raw}}}"#
            );
            let decoded: Settings = serde_json::from_str(&file)
                .unwrap_or_else(|e| panic!("{raw}: settings failed to load: {e}"));
            assert_eq!(
                decoded.forecast_plan_strategy,
                PlanStrategy::MinSoc,
                "{raw}"
            );
            assert_eq!(decoded.host, "192.168.1.77", "{raw}");
        }
    }

    /// `settings.json` written before auto-discovery became opt-in must
    /// load with auto-discovery disabled. This prevents upgraded installs
    /// with older settings files from unexpectedly scanning the LAN and
    /// switching dongle IPs after repeated connection failures.
    #[test]
    fn legacy_settings_without_auto_discovery_flag_defaults_disabled() {
        let legacy = r#"{
            "host": "192.168.1.50",
            "port": 8899,
            "serial": "",
            "poll_interval": 60,
            "auto_connect": true,
            "import_tariff": 0.285,
            "export_tariff": 0.15,
            "hidden_panels": [],
            "evc_host": ""
        }"#;
        let decoded: Settings = serde_json::from_str(legacy).unwrap();
        assert!(
            decoded.disable_auto_discovery,
            "missing disable_auto_discovery must default to true (auto-discovery off)"
        );
    }

    /// `settings.json` written before the discharge-slot backup feature
    /// shipped (no `discharge_slots_backup` key at all) must still load.
    /// The `#[serde(default)]` on the new field produces `None` so an
    /// upgrade user gets the "no schedule to restore" state, not a panic.
    /// See issue #137.
    #[test]
    fn legacy_settings_without_discharge_slots_backup_loads() {
        let legacy = r#"{
            "host": "192.168.1.50",
            "port": 8899,
            "serial": "",
            "poll_interval": 60,
            "auto_connect": true,
            "import_tariff": 0.285,
            "export_tariff": 0.15,
            "hidden_panels": [],
            "evc_host": "",
            "disable_auto_discovery": true
        }"#;
        let decoded: Settings = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            decoded.discharge_slots_backup, None,
            "missing field must default to None, not fail to parse"
        );
    }

    /// `settings.json` written before the Timed Export schedule feature
    /// shipped (no `timed_export_*` keys) must still load. The
    /// `#[serde(default)]` on the new fields produces safe defaults.
    /// See issue #289.
    #[test]
    fn legacy_settings_without_timed_export_fields_loads() {
        let legacy = r#"{
            "host": "192.168.1.50",
            "port": 8899,
            "serial": "",
            "poll_interval": 60,
            "auto_connect": true,
            "import_tariff": 0.285,
            "export_tariff": 0.15,
            "hidden_panels": [],
            "evc_host": "",
            "disable_auto_discovery": true
        }"#;
        let decoded: Settings = serde_json::from_str(legacy).unwrap();
        assert!(
            !decoded.timed_export_schedule_enabled,
            "missing field must default to false"
        );
        assert!(
            decoded.timed_export_slots.is_empty(),
            "missing field must default to empty vec"
        );
        assert!(
            !decoded.timed_export_slots_require_clear,
            "missing field must default to false"
        );
    }

    /// `settings.json` written before the Forecast auto-apply trigger
    /// shipped (no `forecast_plan_auto_apply_*` keys) must still load with
    /// safe defaults: trigger off, documented 30-minute lead.
    #[test]
    fn legacy_settings_without_auto_apply_fields_loads() {
        let legacy = r#"{
            "host": "192.168.1.50",
            "port": 8899,
            "serial": "",
            "poll_interval": 60,
            "auto_connect": true,
            "import_tariff": 0.285,
            "export_tariff": 0.15,
            "hidden_panels": [],
            "evc_host": "",
            "disable_auto_discovery": true
        }"#;
        let decoded: Settings = serde_json::from_str(legacy).unwrap();
        assert!(
            !decoded.forecast_plan_auto_apply_enabled,
            "missing field must default to false"
        );
        assert_eq!(
            decoded.forecast_plan_auto_apply_lead_minutes, 30,
            "missing lead must default to 30"
        );
    }

    /// The auto-apply fields survive a full JSON round-trip.
    #[test]
    fn auto_apply_settings_roundtrip() {
        let original = Settings {
            forecast_plan_auto_apply_enabled: true,
            forecast_plan_auto_apply_lead_minutes: 90,
            ..Default::default()
        };
        let json = serde_json::to_string(&original).unwrap();
        let decoded: Settings = serde_json::from_str(&json).unwrap();

        assert!(decoded.forecast_plan_auto_apply_enabled);
        assert_eq!(decoded.forecast_plan_auto_apply_lead_minutes, 90);
    }

    /// Timed Export settings survive a full JSON round-trip.
    #[test]
    fn timed_export_settings_roundtrip() {
        let original = Settings {
            timed_export_schedule_enabled: true,
            timed_export_slots: vec![ScheduleSlot {
                enabled: true,
                start_hour: 16,
                start_minute: 0,
                end_hour: 19,
                end_minute: 0,
                target_soc: 4,
            }],
            timed_export_slots_require_clear: true,
            ..Default::default()
        };
        let json = serde_json::to_string(&original).unwrap();
        let decoded: Settings = serde_json::from_str(&json).unwrap();

        assert!(decoded.timed_export_schedule_enabled);
        assert_eq!(decoded.timed_export_slots.len(), 1);
        assert!(decoded.timed_export_slots[0].enabled);
        assert_eq!(decoded.timed_export_slots[0].start_hour, 16);
        assert!(decoded.timed_export_slots_require_clear);
    }

    /// `DischargeSlotBackup` survives a full JSON round-trip independently
    /// of the surrounding `Settings` struct. Pins the on-disk shape so a
    /// later rename or field reorder can't break a stored backup file.
    #[test]
    fn discharge_slot_backup_roundtrip() {
        let original = DischargeSlotBackup {
            enabled: true,
            start_hour: 16,
            start_minute: 30,
            end_hour: 19,
            end_minute: 45,
            target_soc: 80,
        };
        let json = serde_json::to_string(&original).unwrap();
        let decoded: DischargeSlotBackup = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, original);
    }

    /// `SolarArrayConfig` survives a full JSON round-trip independently of
    /// the surrounding `Settings` struct. Pins the on-disk shape so a later
    /// rename or field reorder can't break a stored array entry (issue #110).
    #[test]
    fn solar_array_config_roundtrip() {
        let original = SolarArrayConfig {
            meter_address: 3,
            name: "Garage roof".to_string(),
            rated_kw: 3.68,
        };
        let json = serde_json::to_string(&original).unwrap();
        let decoded: SolarArrayConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, original);
    }

    /// A `settings.json` written before issue #110 shipped (no solar array
    /// fields) must load without error, defaulting the new fields to unset
    /// values. Mirrors the legacy forward-compat tests above.
    #[test]
    fn legacy_settings_without_solar_array_fields_loads() {
        let legacy = r#"{
            "host": "192.168.1.50",
            "port": 8899,
            "serial": "",
            "poll_interval": 60,
            "auto_connect": true,
            "import_tariff": 0.285,
            "export_tariff": 0.15,
            "hidden_panels": [],
            "evc_host": "",
            "disable_auto_discovery": true
        }"#;
        let decoded: Settings = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            decoded.pv1_rated_kw, 0.0,
            "missing field must default to 0.0, not fail to parse"
        );
        assert_eq!(decoded.pv2_rated_kw, 0.0);
        assert!(
            decoded.solar_arrays.is_empty(),
            "missing field must default to empty, not fail to parse"
        );
    }

    /// WeatherConfig JSON missing the optional `open_meteo_base_url` field
    /// defaults to the non-commercial endpoint. Mirrors the same
    /// forward-compat pattern as the alert-config test above.
    #[test]
    fn weather_config_without_base_url_defaults() {
        let legacy = r#"{
            "enabled": true,
            "postcode": "SW1A 1AA",
            "latitude": 51.501,
            "longitude": -0.141
        }"#;
        let decoded: WeatherConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(decoded.open_meteo_base_url, "https://api.open-meteo.com");
        assert!(decoded.enabled);
    }

    /// `settings.json` written before the read-only API feature shipped
    /// (no `api_key` or `api_port` keys) must still load, with `api_key`
    /// defaulting to "" and `api_port` defaulting to 7338.
    ///
    /// This is the critical upgrade-path bug that was fixed by changing
    /// `#[serde(default)]` on `api_port` to `#[serde(default = "default_api_port")]`
    /// — previously serde used `u16::default()` = 0, which disabled the
    /// read-only server on every upgrade until the user manually re-entered
    /// the port.
    #[test]
    fn api_network_settings_default_to_legacy_exposure() {
        let s = Settings::default();
        // `None` deliberately means "legacy all-interfaces": existing
        // deployments keep working after the upgrade, and new installs get
        // loopback at the moment their first credential is generated (the
        // settings handler writes the explicit value then).
        assert_eq!(s.api_bind_address, None);
        assert_eq!(s.api_allowed_origins, None);
        assert_eq!(s.effective_api_bind_address(), "0.0.0.0");
    }

    #[test]
    fn effective_api_bind_address_reflects_explicit_choice() {
        let s = Settings {
            api_bind_address: Some("127.0.0.1".to_string()),
            ..Settings::default()
        };
        assert_eq!(s.effective_api_bind_address(), "127.0.0.1");
        let s = Settings {
            api_bind_address: Some("0.0.0.0".to_string()),
            ..Settings::default()
        };
        assert_eq!(s.effective_api_bind_address(), "0.0.0.0");
    }

    #[test]
    fn api_origin_validation_accepts_exact_origins_and_rejects_paths() {
        assert!(validate_api_origin("https://solarwatch.example.com").is_ok());
        assert!(validate_api_origin("http://localhost:5173").is_ok());
        assert!(validate_api_origin("https://home.example.net:8443").is_ok());
        for bad in [
            "",
            "https://",
            "ftp://example.com",
            "https://example.com/path",
            "https://user:pass@example.com",
            "example.com",
            "*",
            "null",
        ] {
            assert!(
                validate_api_origin(bad).is_err(),
                "{bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn legacy_settings_without_api_fields_loads_with_default_port() {
        let legacy = r#"{
            "host": "192.168.1.50",
            "port": 8899,
            "serial": "",
            "poll_interval": 60,
            "auto_connect": true,
            "import_tariff": 0.285,
            "export_tariff": 0.15,
            "hidden_panels": [],
            "evc_host": "",
            "disable_auto_discovery": true
        }"#;
        let decoded: Settings = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            decoded.api_key, "",
            "api_key should default to empty string"
        );
        assert_eq!(
            decoded.api_port, 7338,
            "api_port should default to 7338 (not 0) for legacy settings files"
        );
        assert!(
            !decoded.api_control_enabled,
            "external battery control must default to disabled for legacy settings files"
        );
    }

    #[test]
    fn save_and_load() {
        // Use a temp dir to avoid polluting real settings
        let tmp_dir = std::env::temp_dir().join("givenergy-test-settings");
        let _ = fs::create_dir_all(&tmp_dir);

        let s = Settings {
            host: "192.168.1.99".to_string(),
            port: 8899,
            serial: "TEST99".to_string(),
            poll_interval: 15,
            write_pacing_ms: 1500,
            http_port: 7337,
            auto_connect: true,
            import_tariff: 0.285,
            export_tariff: 0.15,
            import_standing_charge_p_per_day: 0.0,
            auto_winter_enabled: false,
            auto_winter_cold_threshold: 8.0,
            auto_winter_recovery_threshold: 12.0,
            auto_winter_debounce_readings: 10,
            auto_winter_saved_enable_target: None,
            auto_winter_saved_target_soc: None,
            auto_winter_burst: None,
            load_limiter_enabled: false,
            load_limiter_threshold_w: 3000,
            load_limiter_trigger_delay_minutes: 5,
            load_limiter_start_hour: 0,
            load_limiter_start_minute: 0,
            load_limiter_end_hour: 0,
            load_limiter_end_minute: 0,
            load_limiter_active_persisted: false,
            load_limiter_saved_reserve: None,
            temperature_limiter_enabled: false,
            temperature_limiter_high_threshold: 60.0,
            temperature_limiter_recovery_threshold: 55.0,
            temperature_limiter_confirmation_readings: 3,
            temperature_limiter_active_persisted: false,
            discharge_floor_enabled: false,
            discharge_floor_soc: 50,
            discharge_floor_saved_reserve: None,
            evc_host: "192.168.1.200".to_string(),
            evc_port: 502,
            import_tariff_config: None,
            export_tariff_config: None,
            tariff_source: TariffSource::default(),
            gas_tariff_p_per_kwh: 0.0,
            gas_standing_charge_p_per_day: 0.0,
            octopus_tariff_applied: OctopusTariffApplied::default(),
            agile_enabled: false,
            agile_scope: AgileScope::default(),
            agile_region: "A".to_string(),
            agile_charge_threshold: 10.0,
            agile_discharge_threshold: 30.0,
            agile_api_base_url: String::new(),
            cosy_enabled: false,
            adaptive_charge_enabled: false,
            adaptive_charge_config: AdaptiveChargeConfig::default(),
            adaptive_charge_saved_limit: None,
            cosy_slots: vec![],
            cosy_active_persisted: false,
            cosy_preloaded_slot: None,
            agile_state_persisted: String::new(),
            hidden_panels: Vec::new(),
            alerts_config: AlertsConfig::default(),
            weather_config: WeatherConfig::default(),
            forecast_charge_efficiency: default_forecast_charge_efficiency(),
            forecast_discharge_efficiency: default_forecast_discharge_efficiency(),
            check_for_updates: default_check_for_updates(),
            history_backup: HistoryBackupConfig::default(),
            forecast_min_soc_pct: default_forecast_min_soc_pct(),
            forecast_plan_auto_refresh: false,
            forecast_plan_auto_apply_enabled: false,
            forecast_plan_auto_apply_lead_minutes: default_forecast_plan_auto_apply_lead_minutes(),
            forecast_plan_strategy: PlanStrategy::MinSoc,
            forecast_plan_every_cheap_window: false,
            forecast_plan_spread_charge: false,
            forecast_plan_armed_target_pct: None,
            forecast_exclude_load_above_kw: None,
            forecast_temperature_correction: false,
            forecast_heating_base_temp_c: default_forecast_heating_base_temp_c(),
            car_charger_current_a: default_car_charger_current_a(),
            octopus_api_key: String::new(),
            octopus_account_number: String::new(),
            octopus_api_base_url: String::new(),
            octopus_gas_unit: "unknown".to_string(),
            octopus_gas_enabled: true,
            octopus_economy7_start: "00:30".to_string(),
            octopus_economy7_end: "07:30".to_string(),
            disable_auto_discovery: true,
            second_hem_url: String::new(),
            autostart_enabled: false,
            minimise_to_tray: false,
            start_minimised: false,
            api_key: String::new(),
            api_credential: None,
            api_port: 0,
            api_control_enabled: false,
            api_bind_address: None,
            api_allowed_origins: None,
            api_trusted_proxies: Vec::new(),
            discharge_slots_backup: None,
            last_known_schedule: None,
            schedule_reset_notice: None,
            timed_export_schedule_enabled: false,
            timed_export_slots: Vec::new(),
            timed_export_slots_require_clear: false,
            timed_export_stop_pending: false,
            export_once_events: Vec::new(),
            octopus_sessions_mode: crate::octopus_sessions::SessionsMode::Off,
            octopus_sessions_announced: Vec::new(),
            octopus_sessions_reminded: Vec::new(),
            octopus_sessions_export_slot: default_sessions_export_slot(),
            octopus_sessions_export_floor_soc: default_sessions_export_floor_soc(),
            octopus_sessions_skipped: Vec::new(),
            octopus_sessions_booked: Vec::new(),
            octopus_sessions_auto_join: false,
            octopus_sessions_join_attempted: Vec::new(),
            octopus_dispatch_hold: false,
            dispatch_hold_active_persisted: false,
            native_pause_hold: None,
            manual_pause_active: false,
            dispatch_hold_native: None,
            octopus_dispatch_charge: false,
            status_show_car_charging: false,
            status_show_battery_runtime: false,
            status_show_flow_status_words: true,
            status_home_excludes_car: false,
            dispatch_charge_run: None,
            plan_charge_rate_run: None,
            battery_calibration_run: None,
            battery_calibration_last: None,
            charge_cap: Default::default(),
            charge_cap_hold: None,
            pv1_rated_kw: 0.0,
            pv2_rated_kw: 0.0,
            solar_arrays: Vec::new(),
            solar_meter_baselines: std::collections::BTreeMap::new(),
            meter_names: std::collections::BTreeMap::new(),
        };

        // We can't easily override the settings path for testing,
        // so just verify serialization works
        let json = serde_json::to_string_pretty(&s).unwrap();
        assert!(json.contains("192.168.1.99"));
        assert!(json.contains("TEST99"));
        assert!(json.contains("192.168.1.200"));
        assert!(json.contains("\"evc_port\": 502"));
    }

    /// Roundtrip for cosy charging config — written by POST /api/cosy
    /// and read back by GET /api/cosy.
    #[test]
    fn cosy_roundtrip() {
        let s = Settings {
            cosy_enabled: true,
            cosy_slots: vec![
                CosySlot {
                    enabled: true,
                    start_hour: 0,
                    start_minute: 0,
                    end_hour: 6,
                    end_minute: 0,
                    target_soc: 100,
                },
                CosySlot {
                    enabled: false,
                    start_hour: 0,
                    start_minute: 0,
                    end_hour: 0,
                    end_minute: 0,
                    target_soc: 100,
                },
                CosySlot {
                    enabled: false,
                    start_hour: 0,
                    start_minute: 0,
                    end_hour: 0,
                    end_minute: 0,
                    target_soc: 100,
                },
            ],
            ..Settings::default()
        };
        let json = serde_json::to_string(&s).unwrap();
        let decoded: Settings = serde_json::from_str(&json).unwrap();

        assert!(decoded.cosy_enabled);
        assert_eq!(decoded.cosy_slots.len(), 3);
        assert!(decoded.cosy_slots[0].enabled);
        assert_eq!(decoded.cosy_slots[0].start_hour, 0);
        assert_eq!(decoded.cosy_slots[0].end_minute, 0);
        assert!(!decoded.cosy_slots[1].enabled);

        // All-zero time is the "not set" default on the server side —
        // must survive roundtrip unchanged (not collapse to nulls).
        let raw = "{\"enabled\":false,\"start_hour\":0,\"start_minute\":0,\"end_hour\":0,\"end_minute\":0,\"target_soc\":100}";

        let slot: CosySlot = serde_json::from_str(raw).unwrap();
        assert_eq!(slot.start_hour, 0);
        assert_eq!(slot.end_hour, 0);
        assert_eq!(slot.target_soc, 100);
    }

    /// Guard: an empty vec![] for cosy_slots must not silently clobber
    /// existing slots when POST /api/cosy receives no slots array.
    /// Note: the API use of slots.iter().map(...).collect() naturally
    /// produces 0 entries if body["slots"] is [] — this test records
    /// that semantic so we don't accidentally break it in future.
    #[test]
    fn cosy_empty_slots_array_gives_empty_vec() {
        let json = r#"{"slots":[]}"#;
        let v: serde_json::Value = serde_json::from_str(json).unwrap();
        let mapped: Vec<CosySlot> = v["slots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| CosySlot {
                enabled: s["enabled"].as_bool().unwrap_or(false),
                start_hour: s["start_hour"].as_u64().unwrap_or(0) as u8,
                start_minute: s["start_minute"].as_u64().unwrap_or(0) as u8,
                end_hour: s["end_hour"].as_u64().unwrap_or(0) as u8,
                end_minute: s["end_minute"].as_u64().unwrap_or(0) as u8,
                target_soc: s["target_soc"].as_u64().unwrap_or(100) as u8,
            })
            .collect();
        assert!(
            mapped.is_empty(),
            "empty slots array must produce 0 entries, not regenerate defaults"
        );
    }

    // ======================================================================
    // AgileScope settings tests
    // ======================================================================

    #[test]
    fn agile_scope_defaults_to_off() {
        let s = Settings::default();
        assert_eq!(s.agile_scope, AgileScope::Off);
        assert!(!s.agile_scope.is_enabled());
        assert!(!s.agile_scope.owns_charge());
        assert!(!s.agile_scope.owns_discharge());
    }

    #[test]
    fn agile_scope_full_owns_both_sides() {
        let scope = AgileScope::Full;
        assert!(scope.is_enabled());
        assert!(scope.owns_charge());
        assert!(scope.owns_discharge());
        assert!(scope.as_enabled());
    }

    #[test]
    fn agile_scope_charge_only_owns_only_charge() {
        let scope = AgileScope::ChargeOnly;
        assert!(scope.is_enabled());
        assert!(scope.owns_charge());
        assert!(!scope.owns_discharge());
    }

    #[test]
    fn agile_scope_discharge_only_owns_only_discharge() {
        let scope = AgileScope::DischargeOnly;
        assert!(scope.is_enabled());
        assert!(!scope.owns_charge());
        assert!(scope.owns_discharge());
    }

    #[test]
    fn agile_scope_serialises_as_snake_case() {
        assert_eq!(serde_json::to_string(&AgileScope::Off).unwrap(), "\"off\"");
        assert_eq!(
            serde_json::to_string(&AgileScope::Full).unwrap(),
            "\"full\""
        );
        assert_eq!(
            serde_json::to_string(&AgileScope::ChargeOnly).unwrap(),
            "\"charge_only\""
        );
        assert_eq!(
            serde_json::to_string(&AgileScope::DischargeOnly).unwrap(),
            "\"discharge_only\""
        );
    }

    #[test]
    fn agile_scope_roundtrip() {
        // Saving and reloading preserves all four variants.
        for scope in [
            AgileScope::Off,
            AgileScope::Full,
            AgileScope::ChargeOnly,
            AgileScope::DischargeOnly,
        ] {
            let s = Settings {
                agile_scope: scope,
                ..Settings::default()
            };
            let json = serde_json::to_string(&s).unwrap();
            let decoded: Settings = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded.agile_scope, scope, "roundtrip for {scope:?}");
        }
    }

    #[test]
    fn agile_scope_migration_legacy_enabled_true_becomes_full() {
        // A legacy v0.47 settings.json has `agile_enabled = true` and no
        // `agile_scope` field. The migration helper should map that to
        // Full so the user's original intent survives the upgrade.
        let s = Settings {
            agile_enabled: true,
            agile_scope: AgileScope::default(), // missing in legacy JSON
            ..Settings::default()
        };
        assert_eq!(agile_scope_for_settings(&s), AgileScope::Full);
    }

    #[test]
    fn agile_scope_migration_legacy_enabled_false_stays_off() {
        let s = Settings {
            agile_enabled: false,
            agile_scope: AgileScope::default(),
            ..Settings::default()
        };
        assert_eq!(agile_scope_for_settings(&s), AgileScope::Off);
    }

    #[test]
    fn agile_scope_explicit_field_wins_over_legacy_enabled() {
        // If a new-format file somehow has both fields, the explicit
        // scope field wins. This catches a regression where a buggy
        // settings UI writes `agile_enabled = false` alongside
        // `agile_scope = ChargeOnly` — the user explicitly picked
        // ChargeOnly, so respect that.
        let s = Settings {
            agile_enabled: false,
            agile_scope: AgileScope::ChargeOnly,
            ..Settings::default()
        };
        assert_eq!(agile_scope_for_settings(&s), AgileScope::ChargeOnly);
    }

    #[test]
    fn legacy_settings_json_without_scope_field_parses_with_default() {
        // A real v0.47 settings.json (no `agile_scope` field) must parse
        // without error and yield AgileScope::Off. This is the on-disk
        // upgrade path. We mirror the minimum-required field set used by
        // the existing `legacy_*` tests below.
        let legacy_json = r#"{
            "host": "192.168.1.50",
            "port": 8899,
            "serial": "",
            "poll_interval": 60,
            "auto_connect": true,
            "import_tariff": 0.285,
            "export_tariff": 0.15,
            "hidden_panels": [],
            "evc_host": "",
            "disable_auto_discovery": true,
            "agile_enabled": true
        }"#;
        let s: Settings =
            serde_json::from_str(legacy_json).expect("legacy v0.47 settings.json must parse");
        assert_eq!(s.agile_scope, AgileScope::Off); // serde default
        assert!(s.agile_enabled);
        // Migration helper produces the user's actual intent.
        assert_eq!(agile_scope_for_settings(&s), AgileScope::Full);
    }

    // ======================================================================
    #[test]
    fn adaptive_charge_defaults_are_valid_and_standard_is_effective_mode() {
        let settings = Settings::default();
        assert_eq!(
            charging_mode_for_settings(&settings),
            ChargingMode::Standard
        );
        assert!(settings.adaptive_charge_config.validate().is_ok());
        assert_eq!(settings.adaptive_charge_config.periods.len(), 1);
    }

    #[test]
    fn adaptive_charge_mode_takes_precedence_over_legacy_flags() {
        let settings = Settings {
            adaptive_charge_enabled: true,
            cosy_enabled: true,
            agile_enabled: true,
            agile_scope: AgileScope::Full,
            ..Default::default()
        };
        assert_eq!(
            charging_mode_for_settings(&settings),
            ChargingMode::Adaptive
        );
    }

    #[test]
    fn adaptive_charge_validation_rejects_overlap_and_bad_hysteresis() {
        let first = AdaptiveChargePeriod {
            start_hour: 8,
            end_hour: 12,
            ..Default::default()
        };
        let second = AdaptiveChargePeriod {
            start_hour: 11,
            end_hour: 14,
            ..Default::default()
        };
        let overlapping = AdaptiveChargeConfig {
            periods: vec![first.clone(), second],
            confirmation_readings: 2,
        };
        assert!(overlapping.validate().unwrap_err().contains("overlaps"));

        let invalid_hysteresis = AdaptiveChargeConfig {
            periods: vec![AdaptiveChargePeriod {
                recovery_soc: first.low_soc,
                ..first
            }],
            confirmation_readings: 2,
        };
        assert!(invalid_hysteresis
            .validate()
            .unwrap_err()
            .contains("Recovery SOC"));
    }

    #[test]
    fn adaptive_charge_validation_accepts_adjacent_and_overnight_periods() {
        let config = AdaptiveChargeConfig {
            periods: vec![
                AdaptiveChargePeriod {
                    start_hour: 22,
                    end_hour: 6,
                    ..Default::default()
                },
                AdaptiveChargePeriod {
                    start_hour: 6,
                    end_hour: 8,
                    ..Default::default()
                },
            ],
            confirmation_readings: 2,
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn adaptive_charge_settings_roundtrip() {
        let settings = Settings {
            adaptive_charge_enabled: true,
            adaptive_charge_saved_limit: Some(AdaptiveChargeSavedLimit {
                inverter_serial: "CE234".to_string(),
                device_type_code: "2001".to_string(),
                register_address: 111,
                raw_value: 25,
            }),
            ..Default::default()
        };
        let encoded = serde_json::to_string(&settings).unwrap();
        let decoded: Settings = serde_json::from_str(&encoded).unwrap();
        assert!(decoded.adaptive_charge_enabled);
        assert_eq!(
            decoded.adaptive_charge_config,
            settings.adaptive_charge_config
        );
        assert_eq!(
            decoded.adaptive_charge_saved_limit,
            settings.adaptive_charge_saved_limit
        );
    }

    // Cosy slot timing logic tests
    // ======================================================================

    #[test]
    fn cosy_slot_does_not_match_when_disabled() {
        let slot = CosySlot {
            enabled: false,
            start_hour: 2,
            start_minute: 0,
            end_hour: 5,
            end_minute: 0,
            target_soc: 100,
        };
        assert!(!slot.contains_minutes(180)); // 03:00, slot is disabled
    }

    #[test]
    fn cosy_slot_zero_length_is_never_active() {
        // Review H9: `start == end` used to fall into the midnight-crossing
        // branch, where `now >= start || now < end` is always true — a slot
        // left at its 00:00/00:00 defaults force-charged the battery all
        // day. A zero-length slot is a no-op, matching the write-side
        // convention that 00:00–00:00 means "disabled".
        let midnight = CosySlot {
            enabled: true,
            start_hour: 0,
            start_minute: 0,
            end_hour: 0,
            end_minute: 0,
            target_soc: 100,
        };
        for minute in [0u16, 1, 720, 1439] {
            assert!(
                !midnight.contains_minutes(minute),
                "00:00–00:00 slot matched at minute {minute}"
            );
        }

        // Same for a zero-length slot away from midnight (02:00–02:00).
        let two_am = CosySlot {
            enabled: true,
            start_hour: 2,
            start_minute: 0,
            end_hour: 2,
            end_minute: 0,
            target_soc: 100,
        };
        for minute in [0u16, 119, 120, 121, 1439] {
            assert!(
                !two_am.contains_minutes(minute),
                "02:00–02:00 slot matched at minute {minute}"
            );
        }

        // And through the aggregate helper.
        assert_eq!(cosy_active_slot(120, &[two_am]), None);
    }

    #[test]
    fn cosy_slot_matches_normal_range() {
        let slot = CosySlot {
            enabled: true,
            start_hour: 2,
            start_minute: 0,
            end_hour: 5,
            end_minute: 0,
            target_soc: 80,
        };
        // Before start
        assert!(!slot.contains_minutes(119)); // 01:59
                                              // At start
        assert!(slot.contains_minutes(120)); // 02:00
                                             // Middle
        assert!(slot.contains_minutes(180)); // 03:00
                                             // Just before end
        assert!(slot.contains_minutes(299)); // 04:59
                                             // At end (end is exclusive)
        assert!(!slot.contains_minutes(300)); // 05:00
    }

    #[test]
    fn cosy_slot_midnight_crossing() {
        // Slot from 22:00 to 05:30 (crosses midnight)
        let slot = CosySlot {
            enabled: true,
            start_hour: 22,
            start_minute: 0,
            end_hour: 5,
            end_minute: 30,
            target_soc: 100,
        };
        // Before start on the first day
        assert!(!slot.contains_minutes(21 * 60 + 59)); // 21:59
                                                       // After start on the first day
        assert!(slot.contains_minutes(22 * 60)); // 22:00
                                                 // Middle of the night
        assert!(slot.contains_minutes(2 * 60 + 30)); // 02:30
                                                     // Just before end
        assert!(slot.contains_minutes(5 * 60 + 29)); // 05:29
                                                     // At end (exclusive)
        assert!(!slot.contains_minutes(5 * 60 + 30)); // 05:30
                                                      // Middle of the next day (outside slot)
        assert!(!slot.contains_minutes(14 * 60)); // 14:00
    }

    #[test]
    fn cosy_midnight_exact_boundary() {
        // Slot from 00:00 to 06:00 — does not cross midnight
        let slot = CosySlot {
            enabled: true,
            start_hour: 0,
            start_minute: 0,
            end_hour: 6,
            end_minute: 0,
            target_soc: 90,
        };
        assert!(slot.contains_minutes(0)); // 00:00
        assert!(slot.contains_minutes(359)); // 05:59
        assert!(!slot.contains_minutes(360)); // 06:00 (end exclusive)
    }

    #[test]
    fn cosy_active_slot_finds_first_match() {
        let slots = vec![
            CosySlot {
                enabled: true,
                start_hour: 0,
                start_minute: 30,
                end_hour: 5,
                end_minute: 30,
                target_soc: 100,
            },
            CosySlot {
                enabled: true,
                start_hour: 13,
                start_minute: 0,
                end_hour: 16,
                end_minute: 0,
                target_soc: 80,
            },
            CosySlot {
                enabled: true,
                start_hour: 20,
                start_minute: 0,
                end_hour: 22,
                end_minute: 0,
                target_soc: 100,
            },
        ];
        // First slot matches (00:30-05:30)
        assert_eq!(cosy_active_slot(2 * 60, &slots), Some(100));
        // Second slot matches (13:00-16:00)
        assert_eq!(cosy_active_slot(14 * 60 + 30, &slots), Some(80));
        // Third slot matches (20:00-22:00)
        assert_eq!(cosy_active_slot(21 * 60, &slots), Some(100));
        // Gap between slots
        assert_eq!(cosy_active_slot(11 * 60, &slots), None);
        assert_eq!(cosy_active_slot(18 * 60, &slots), None);
        // Exact end-of-slot boundaries (exclusive): the cosy state machine
        // relies on these returning None so it fires CosyExit at the correct
        // tick for every slot, not just slot 1.
        assert_eq!(cosy_active_slot(5 * 60 + 30, &slots), None, "slot 1 end");
        assert_eq!(cosy_active_slot(16 * 60, &slots), None, "slot 2 end");
        assert_eq!(cosy_active_slot(22 * 60, &slots), None, "slot 3 end");
        // And one minute before each end still matches.
        assert_eq!(
            cosy_active_slot(5 * 60 + 29, &slots),
            Some(100),
            "slot 1 last min"
        );
        assert_eq!(
            cosy_active_slot(15 * 60 + 59, &slots),
            Some(80),
            "slot 2 last min"
        );
        assert_eq!(
            cosy_active_slot(21 * 60 + 59, &slots),
            Some(100),
            "slot 3 last min"
        );
    }

    #[test]
    fn cosy_active_slot_returns_none_when_no_slots() {
        assert_eq!(cosy_active_slot(12 * 60, &[]), None);
    }

    #[test]
    fn cosy_active_slot_skips_disabled_slots() {
        let slots = vec![
            CosySlot {
                enabled: false,
                start_hour: 2,
                start_minute: 0,
                end_hour: 5,
                end_minute: 0,
                target_soc: 100,
            },
            CosySlot {
                enabled: true,
                start_hour: 6,
                start_minute: 0,
                end_hour: 8,
                end_minute: 0,
                target_soc: 90,
            },
        ];
        // Disabled slot at 03:00 should not match
        assert_eq!(cosy_active_slot(3 * 60, &slots), None);
        // Enabled slot at 07:00 should match
        assert_eq!(cosy_active_slot(7 * 60, &slots), Some(90));
    }

    #[test]
    fn cosy_active_slot_midnight_crossing_first_preferred() {
        // Two midnight-crossing slots, first one should match
        let slots = vec![
            CosySlot {
                enabled: true,
                start_hour: 22,
                start_minute: 0,
                end_hour: 0,
                end_minute: 30,
                target_soc: 100,
            },
            CosySlot {
                enabled: true,
                start_hour: 0,
                start_minute: 30,
                end_hour: 5,
                end_minute: 0,
                target_soc: 80,
            },
        ];
        // At 23:00, first slot matches
        assert_eq!(cosy_active_slot(23 * 60, &slots), Some(100));
        // At 00:15, first slot matches (it crosses midnight and ends at 00:30)
        assert_eq!(cosy_active_slot(15, &slots), Some(100));
        // At 00:45, second slot matches
        assert_eq!(cosy_active_slot(45, &slots), Some(80));
    }

    // ======================================================================
    // find_next_cosy_slot tests
    // ======================================================================

    #[test]
    fn find_next_slot_basic() {
        let slots = vec![
            CosySlot {
                enabled: true,
                start_hour: 2,
                start_minute: 0,
                end_hour: 5,
                end_minute: 30,
                target_soc: 100,
            },
            CosySlot {
                enabled: true,
                start_hour: 13,
                start_minute: 0,
                end_hour: 16,
                end_minute: 0,
                target_soc: 80,
            },
            CosySlot {
                enabled: true,
                start_hour: 20,
                start_minute: 0,
                end_hour: 22,
                end_minute: 0,
                target_soc: 100,
            },
        ];
        // At 01:00, next slot is slot 0 (starts 02:00, 60 min away)
        let (idx, _, until) = find_next_cosy_slot(60, &slots).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(until, 60);
        // At 10:00, next slot is slot 1 (starts 13:00, 180 min away)
        let (idx, _, until) = find_next_cosy_slot(10 * 60, &slots).unwrap();
        assert_eq!(idx, 1);
        assert_eq!(until, 180);
        // At 17:00, next slot is slot 2 (starts 20:00, 180 min away)
        let (idx, _, until) = find_next_cosy_slot(17 * 60, &slots).unwrap();
        assert_eq!(idx, 2);
        assert_eq!(until, 180);
        // At 23:00, wraps to next day: slot 0 (starts 02:00, 180 min away)
        let (idx, _, until) = find_next_cosy_slot(23 * 60, &slots).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(until, 180);
    }

    #[test]
    fn find_next_slot_skips_currently_active() {
        let slots = vec![
            CosySlot {
                enabled: true,
                start_hour: 2,
                start_minute: 0,
                end_hour: 5,
                end_minute: 0,
                target_soc: 100,
            },
            CosySlot {
                enabled: true,
                start_hour: 13,
                start_minute: 0,
                end_hour: 16,
                end_minute: 0,
                target_soc: 80,
            },
        ];
        // At 03:00 (inside slot 0), next should be slot 1 (starts 13:00, 600 min)
        let (idx, _, until) = find_next_cosy_slot(3 * 60, &slots).unwrap();
        assert_eq!(idx, 1);
        assert_eq!(until, 600);
        // At 14:00 (inside slot 1), wraps to next day: slot 0 (starts 02:00, 720 min)
        let (idx, _, until) = find_next_cosy_slot(14 * 60, &slots).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(until, 720);
    }

    #[test]
    fn find_next_slot_skips_zero_length_slot_before_real_future_slot() {
        let slots = vec![
            CosySlot {
                enabled: true,
                start_hour: 0,
                start_minute: 0,
                end_hour: 0,
                end_minute: 0,
                target_soc: 100,
            },
            CosySlot {
                enabled: true,
                start_hour: 2,
                start_minute: 0,
                end_hour: 5,
                end_minute: 0,
                target_soc: 80,
            },
        ];

        let (idx, slot, until) = find_next_cosy_slot(23 * 60 + 30, &slots).unwrap();
        assert_eq!(idx, 1);
        assert_eq!(slot.target_soc, 80);
        assert_eq!(until, 150);
    }

    #[test]
    fn find_next_slot_returns_none_when_only_enabled_slots_are_zero_length() {
        let slots = vec![CosySlot {
            enabled: true,
            start_hour: 2,
            start_minute: 0,
            end_hour: 2,
            end_minute: 0,
            target_soc: 100,
        }];

        assert!(find_next_cosy_slot(23 * 60 + 30, &slots).is_none());
    }

    #[test]
    fn find_next_slot_returns_none_when_no_enabled() {
        let slots = vec![CosySlot {
            enabled: false,
            start_hour: 2,
            start_minute: 0,
            end_hour: 5,
            end_minute: 0,
            target_soc: 100,
        }];
        assert!(find_next_cosy_slot(0, &slots).is_none());
    }

    #[test]
    fn find_next_slot_returns_none_when_empty() {
        assert!(find_next_cosy_slot(0, &[] as &[CosySlot]).is_none());
    }

    // ======================================================================
    // TariffConfig slot-based model tests
    // ======================================================================

    #[test]
    fn tariff_default_has_three_slots() {
        let cfg = TariffConfig::default();
        assert_eq!(cfg.slots.len(), 3);
        assert_eq!(cfg.slots[0].start, "00:00");
        assert_eq!(cfg.slots[1].rate, 0.09); // off-peak
                                             // Final slot ends at "23:59" (the latest representable clock time);
                                             // its end is inclusive so it covers minute 1439.
        assert_eq!(cfg.slots.last().unwrap().end, "23:59");
    }

    #[test]
    fn tariff_rate_for_minutes_finds_off_peak() {
        let cfg = TariffConfig::default();
        // 02:00 = minute 120 → off-peak (00:30–05:30)
        assert_eq!(cfg.rate_for_minutes(120), Some(0.09));
    }

    #[test]
    fn tariff_rate_for_minutes_finds_peak() {
        let cfg = TariffConfig::default();
        // 12:00 = minute 720 → peak
        assert_eq!(cfg.rate_for_minutes(720), Some(0.285));
    }

    #[test]
    fn tariff_rate_for_minutes_boundary() {
        let cfg = TariffConfig::default();
        // 00:30 = minute 30 → start of off-peak (inclusive)
        assert_eq!(cfg.rate_for_minutes(30), Some(0.09));
        // 05:30 = minute 330 → end of off-peak (exclusive) → peak
        assert_eq!(cfg.rate_for_minutes(330), Some(0.285));
    }

    #[test]
    fn tariff_rate_for_minutes_empty_returns_none() {
        let cfg = TariffConfig { slots: vec![] };
        assert_eq!(cfg.rate_for_minutes(0), None);
    }

    #[test]
    fn tariff_rate_for_minutes_tail_gap_uses_last_rate() {
        // Hand-edited config with a gap at the end: last slot ends at 20:00.
        let cfg = TariffConfig {
            slots: vec![TariffSlot {
                start: "00:00".to_string(),
                end: "20:00".to_string(),
                rate: 0.20,
            }],
        };
        // 22:00 = minute 1320 → no slot covers it → fallback to last rate.
        assert_eq!(cfg.rate_for_minutes(1320), Some(0.20));
        // Last slot is the only slot AND its end (20:00 = 1200) is inclusive
        // since it's the final slot → 20:00 (minute 1200) itself is covered.
        assert_eq!(cfg.rate_for_minutes(1200), Some(0.20));
    }

    /// The final slot is inclusive on both ends so its "23:59" end actually
    /// covers minute 1439 — without this the last minute of the day would
    /// be uncovered by the new model.
    #[test]
    fn tariff_final_slot_is_inclusive() {
        let cfg = TariffConfig::default();
        // 23:59 = minute 1439 → final slot (peak)
        assert_eq!(cfg.rate_for_minutes(1439), Some(0.285));
        // 23:58 = minute 1438 → final slot (peak)
        assert_eq!(cfg.rate_for_minutes(1438), Some(0.285));
        // 23:59 → still peak (inclusive), not the off-peak slot which ended
        // at 05:30.
        assert_ne!(cfg.rate_for_minutes(1439), Some(0.09));
    }

    /// Intermediate slots are still half-open: a slot ending at "05:30"
    /// covers up-to-but-not-including minute 330.
    #[test]
    fn tariff_intermediate_slot_is_half_open() {
        let cfg = TariffConfig {
            slots: vec![
                TariffSlot {
                    start: "00:00".to_string(),
                    end: "05:30".to_string(),
                    rate: 0.10,
                },
                TariffSlot {
                    start: "05:30".to_string(),
                    end: "23:59".to_string(),
                    rate: 0.30,
                },
            ],
        };
        // 05:29 = minute 329 → first slot
        assert_eq!(cfg.rate_for_minutes(329), Some(0.10));
        // 05:30 = minute 330 → second slot (first slot's end is exclusive)
        assert_eq!(cfg.rate_for_minutes(330), Some(0.30));
    }

    /// parse_hhmm_to_minutes rejects "24:00" (no longer a valid clock time).
    #[test]
    fn tariff_parser_rejects_24_00() {
        assert_eq!(parse_hhmm_to_minutes("24:00"), None);
        assert_eq!(parse_hhmm_to_minutes("23:59"), Some(1439));
        assert_eq!(parse_hhmm_to_minutes("00:00"), Some(0));
    }

    /// Legacy peak/off-peak JSON must deserialize into slots that reproduce
    /// the exact same rate at every minute of the day.
    #[test]
    fn tariff_legacy_deserialize_normal_window() {
        let legacy = r#"{
            "peak_rate": 0.30,
            "off_peak_rate": 0.10,
            "off_peak_start": "00:30",
            "off_peak_end": "05:30"
        }"#;
        let cfg: TariffConfig = serde_json::from_str(legacy).unwrap();
        // Should produce 3 slots: peak(00:00-00:30), off-peak(00:30-05:30), peak(05:30-23:59).
        assert_eq!(cfg.slots.len(), 3);
        // 02:00 → off-peak
        assert_eq!(cfg.rate_for_minutes(120), Some(0.10));
        // 12:00 → peak
        assert_eq!(cfg.rate_for_minutes(720), Some(0.30));
        // 00:00 → peak (before off-peak starts)
        assert_eq!(cfg.rate_for_minutes(0), Some(0.30));
        // Last slot is "23:59" (inclusive) — verify the migrated shape uses
        // the new clock-time representation.
        assert_eq!(cfg.slots.last().unwrap().end, "23:59");
    }

    /// Legacy midnight-crossing off-peak window (start > end) must
    /// deserialize correctly.
    #[test]
    fn tariff_legacy_deserialize_midnight_cross() {
        let legacy = r#"{
            "peak_rate": 0.30,
            "off_peak_rate": 0.10,
            "off_peak_start": "23:00",
            "off_peak_end": "05:00"
        }"#;
        let cfg: TariffConfig = serde_json::from_str(legacy).unwrap();
        // 02:00 → off-peak (past midnight, before 05:00)
        assert_eq!(cfg.rate_for_minutes(120), Some(0.10));
        // 04:59 → off-peak
        assert_eq!(cfg.rate_for_minutes(299), Some(0.10));
        // 05:00 → peak
        assert_eq!(cfg.rate_for_minutes(300), Some(0.30));
        // 12:00 → peak
        assert_eq!(cfg.rate_for_minutes(720), Some(0.30));
        // 23:30 → off-peak (after 23:00)
        assert_eq!(cfg.rate_for_minutes(23 * 60 + 30), Some(0.10));
        // Migrated final slot is "23:59" inclusive (the rest of the day
        // after 23:00 is off-peak per the legacy midnight-crossing window).
        assert_eq!(cfg.slots.last().unwrap().end, "23:59");
    }

    /// New shape (explicit slots) round-trips through serialize/deserialize.
    #[test]
    fn tariff_new_shape_roundtrip() {
        let cfg = TariffConfig {
            slots: vec![
                TariffSlot {
                    start: "00:00".to_string(),
                    end: "16:00".to_string(),
                    rate: 0.35,
                },
                TariffSlot {
                    start: "16:00".to_string(),
                    end: "19:00".to_string(),
                    rate: 0.15,
                },
                TariffSlot {
                    start: "19:00".to_string(),
                    end: "23:59".to_string(),
                    rate: 0.35,
                },
            ],
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let decoded: TariffConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.slots.len(), 3);
        // 17:00 = minute 1020 → middle slot (cheap rate)
        assert_eq!(decoded.rate_for_minutes(1020), Some(0.15));
        // 20:00 = minute 1200 → last slot (peak)
        assert_eq!(decoded.rate_for_minutes(1200), Some(0.35));
        // 23:59 = minute 1439 → last slot (peak, inclusive)
        assert_eq!(decoded.rate_for_minutes(1439), Some(0.35));
    }

    /// Legacy unparseable times → safe fallback (flat peak day).
    #[test]
    fn tariff_legacy_malformed_times_falls_back() {
        let legacy = r#"{
            "peak_rate": 0.30,
            "off_peak_rate": 0.10,
            "off_peak_start": "garbage",
            "off_peak_end": "also-garbage"
        }"#;
        let cfg: TariffConfig = serde_json::from_str(legacy).unwrap();
        // Should fall back to a flat day at peak rate.
        assert_eq!(cfg.slots.len(), 1);
        assert_eq!(cfg.rate_for_minutes(0), Some(0.30));
        assert_eq!(cfg.rate_for_minutes(720), Some(0.30));
    }

    /// Empty slots array in new shape → default config (safe fallback).
    #[test]
    fn tariff_empty_slots_uses_default() {
        let json = r#"{ "slots": [] }"#;
        let cfg: TariffConfig = serde_json::from_str(json).unwrap();
        assert!(
            !cfg.slots.is_empty(),
            "empty slots must fall back to default"
        );
        assert_eq!(cfg.slots[0].start, "00:00");
    }

    /// The default config (same rates as old default) must produce
    /// bit-identical cost outcomes to the old peak/off-peak model at every
    /// minute. This is the golden regression test: if rate_for_minutes
    /// diverges from the old is_off_peak logic anywhere, cost graphs change.
    #[test]
    fn tariff_default_matches_legacy_at_every_minute() {
        let cfg = TariffConfig::default();
        let old_peak = 0.285_f64;
        let old_off_peak = 0.09_f64;
        // Old off-peak window: 00:30–05:30 (minutes 30–330).
        let old_off_peak_start: u16 = 30;
        let old_off_peak_end: u16 = 330;

        for minute in 0..1440u16 {
            let old_rate = if minute >= old_off_peak_start && minute < old_off_peak_end {
                old_off_peak
            } else {
                old_peak
            };
            let new_rate = cfg.rate_for_minutes(minute).unwrap();
            assert!(
                (old_rate - new_rate).abs() < 1e-12,
                "minute {minute}: old={old_rate} new={new_rate} mismatch"
            );
        }
    }

    // ======================================================================
    // TariffConfig::validate tests (server-side validation, mirrored by
    // frontend's validateTariffConfig).
    // ======================================================================

    #[test]
    fn validate_default_passes() {
        assert!(TariffConfig::default().validate().is_ok());
    }

    #[test]
    fn validate_flat_passes() {
        let cfg = TariffConfig {
            slots: vec![TariffSlot {
                start: "00:00".to_string(),
                end: "23:59".to_string(),
                rate: 0.20,
            }],
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn validate_rejects_empty_slots() {
        let cfg = TariffConfig { slots: vec![] };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_rejects_first_slot_not_at_midnight() {
        let cfg = TariffConfig {
            slots: vec![TariffSlot {
                start: "01:00".to_string(),
                end: "23:59".to_string(),
                rate: 0.20,
            }],
        };
        let err = cfg.validate().unwrap_err();
        assert!(err.contains("00:00"), "got: {err}");
    }

    #[test]
    fn validate_rejects_last_slot_not_at_23_59() {
        let cfg = TariffConfig {
            slots: vec![TariffSlot {
                start: "00:00".to_string(),
                end: "22:00".to_string(),
                rate: 0.20,
            }],
        };
        let err = cfg.validate().unwrap_err();
        assert!(err.contains("23:59"), "got: {err}");
    }

    #[test]
    fn validate_rejects_gap_between_slots() {
        let cfg = TariffConfig {
            slots: vec![
                TariffSlot {
                    start: "00:00".to_string(),
                    end: "05:00".to_string(),
                    rate: 0.20,
                },
                // Gap: next slot starts at 06:00 instead of 05:00.
                TariffSlot {
                    start: "06:00".to_string(),
                    end: "23:59".to_string(),
                    rate: 0.30,
                },
            ],
        };
        let err = cfg.validate().unwrap_err();
        assert!(err.contains("gap"), "got: {err}");
    }

    #[test]
    fn validate_rejects_overlapping_slots() {
        let cfg = TariffConfig {
            slots: vec![
                TariffSlot {
                    start: "00:00".to_string(),
                    end: "06:00".to_string(),
                    rate: 0.20,
                },
                // Overlap: starts at 05:00, before the previous ends at 06:00.
                TariffSlot {
                    start: "05:00".to_string(),
                    end: "23:59".to_string(),
                    rate: 0.30,
                },
            ],
        };
        let err = cfg.validate().unwrap_err();
        assert!(err.contains("overlap"), "got: {err}");
    }

    #[test]
    fn validate_rejects_negative_rate() {
        let cfg = TariffConfig {
            slots: vec![TariffSlot {
                start: "00:00".to_string(),
                end: "23:59".to_string(),
                rate: -0.10,
            }],
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_rejects_non_finite_rate() {
        let cfg = TariffConfig {
            slots: vec![TariffSlot {
                start: "00:00".to_string(),
                end: "23:59".to_string(),
                rate: f64::NAN,
            }],
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_rejects_malformed_time_string() {
        let cfg = TariffConfig {
            slots: vec![TariffSlot {
                start: "garbage".to_string(),
                end: "23:59".to_string(),
                rate: 0.20,
            }],
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_rejects_24_00_time_string() {
        // "24:00" is no longer a valid time — the final slot must be
        // "23:59" (inclusive).
        let cfg = TariffConfig {
            slots: vec![TariffSlot {
                start: "00:00".to_string(),
                end: "24:00".to_string(),
                rate: 0.20,
            }],
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_rejects_start_after_end() {
        let cfg = TariffConfig {
            slots: vec![TariffSlot {
                start: "10:00".to_string(),
                end: "09:00".to_string(),
                rate: 0.20,
            }],
        };
        assert!(cfg.validate().is_err());
    }

    // -------------------------------------------------------------------------
    // Review finding #5: poll-path Settings read-modify-write races with
    // concurrent API saves. The existing SETTINGS_LOCK serialises the WRITE
    // half (file rename) but not the load→modify→save pattern: two callers
    // can each load the same baseline, mutate different fields, then both
    // save back — the second save overwrites the first's field change. The
    // three tests below pin the bug; the fix is a single settings writer
    // task that owns the canonical copy.
    // -------------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_poll_path_writers_preserves_both_field_updates() {
        // Test A: two poll-path writers (adaptive baseline + CT solar
        // baseline) each update a different field via the transactional
        // Settings::update(). Both updates must survive in the saved file.
        crate::test_util::with_isolated_config_dir_async(|| async {
            // Establish a baseline file so neither writer sees `load()`
            // return defaults (which would happen to be safe).
            Settings {
                adaptive_charge_saved_limit: Some(AdaptiveChargeSavedLimit {
                    inverter_serial: "S1".to_string(),
                    device_type_code: "0001".to_string(),
                    register_address: 110,
                    raw_value: 1000,
                }),
                ..Settings::default()
            }
            .save()
            .unwrap();

            let barrier = Arc::new(std::sync::Barrier::new(2));

            let h1 = {
                let barrier = barrier.clone();
                tokio::spawn(async move {
                    barrier.wait();
                    Settings::update(|s| {
                        s.adaptive_charge_saved_limit = Some(AdaptiveChargeSavedLimit {
                            inverter_serial: "S1".to_string(),
                            device_type_code: "0001".to_string(),
                            register_address: 110,
                            raw_value: 2000,
                        });
                    })
                    .unwrap();
                })
            };
            let h2 = {
                let barrier = barrier.clone();
                tokio::spawn(async move {
                    barrier.wait();
                    Settings::update(|s| {
                        s.solar_meter_baselines.insert(
                            "address-1".to_string(),
                            SolarMeterBaseline {
                                day: "2026-08-21".to_string(),
                                e_import_kwh: 5.5,
                                e_export_kwh: 0.0,
                            },
                        );
                    })
                    .unwrap();
                })
            };
            let _ = tokio::join!(h1, h2);

            let s = Settings::load();
            assert_eq!(
                s.adaptive_charge_saved_limit
                    .as_ref()
                    .map(|l| l.raw_value)
                    .unwrap_or(0),
                2000,
                "adaptive baseline must survive the concurrent save"
            );
            assert!(
                s.solar_meter_baselines.contains_key("address-1"),
                "CT solar baseline must survive the concurrent save"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn poll_writer_and_api_save_both_persisted() {
        // Test B: a poll-cycle writer and an API save run concurrently. The
        // user's setting (load_limiter_saved_reserve) must survive even if
        // the poll writer happens to load the settings before the API saves.
        crate::test_util::with_isolated_config_dir_async(|| async {
            Settings::default().save().unwrap();

            let barrier = Arc::new(std::sync::Barrier::new(2));

            let h_poll = {
                let barrier = barrier.clone();
                tokio::spawn(async move {
                    barrier.wait();
                    Settings::update(|s| {
                        s.adaptive_charge_saved_limit = Some(AdaptiveChargeSavedLimit {
                            inverter_serial: "S1".to_string(),
                            device_type_code: "0001".to_string(),
                            register_address: 110,
                            raw_value: 1234,
                        });
                    })
                    .unwrap();
                })
            };
            let h_api = {
                let barrier = barrier.clone();
                tokio::spawn(async move {
                    barrier.wait();
                    Settings::update(|s| {
                        s.load_limiter_saved_reserve = Some(42);
                    })
                    .unwrap();
                })
            };
            let _ = tokio::join!(h_poll, h_api);

            let s = Settings::load();
            assert_eq!(
                s.load_limiter_saved_reserve,
                Some(42),
                "API save must survive"
            );
            assert_eq!(
                s.adaptive_charge_saved_limit
                    .as_ref()
                    .map(|l| l.raw_value)
                    .unwrap_or(0),
                1234,
                "poll writer's field must survive"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn many_concurrent_writers_of_disjoint_fields_all_survive() {
        // Test C: N concurrent writers each touch a DISTINCT field via
        // Settings::update(). After every save completes, the file must
        // contain every field update — none lost, none clobbered. (Writers
        // touching the same field are last-writer-wins by design; the bug
        // is when one writer's disjoint field is wiped by another's save.)
        crate::test_util::with_isolated_config_dir_async(|| async {
            Settings::default().save().unwrap();
            let n = 16;
            let mut handles = Vec::with_capacity(n);
            for i in 0..n {
                handles.push(tokio::spawn(async move {
                    Settings::update(|s| {
                        s.solar_meter_baselines.insert(
                            format!("addr-{i}"),
                            SolarMeterBaseline {
                                day: "2026-08-21".to_string(),
                                e_import_kwh: i as f64,
                                e_export_kwh: 0.0,
                            },
                        );
                    })
                    .unwrap();
                }));
            }
            for h in handles {
                let _ = h.await;
            }
            let s = Settings::load();
            for i in 0..n {
                assert!(
                    s.solar_meter_baselines.contains_key(&format!("addr-{i}")),
                    "writer {i}'s solar baseline must survive (got keys: {:?})",
                    s.solar_meter_baselines.keys().collect::<Vec<_>>()
                );
            }
        })
        .await;
    }

    // =======================================================================
    // Corrupt-file handling (review C1): an unparseable settings.json must
    // be quarantined for recovery, and a save over it must never rotate the
    // corrupt content onto the last good `.bak`.
    // =======================================================================

    #[test]
    fn write_pacing_ms_defaults_to_the_dongle_gap_when_absent() {
        // Existing settings.json files predate the field; deserialization must
        // fall back to the documented 1.5 s dongle pacing, not 0 (which would
        // hammer real hardware with back-to-back FC6 writes).
        let mut value = serde_json::to_value(Settings::default()).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .remove("write_pacing_ms")
            .expect("serialized settings must include write_pacing_ms");
        let parsed: Settings = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.write_pacing_ms, 1500);

        // An explicit value round-trips so the E2E fixtures can lower it.
        let mut value = serde_json::to_value(Settings::default()).unwrap();
        value["write_pacing_ms"] = serde_json::json!(25);
        let parsed: Settings = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.write_pacing_ms, 25);
    }

    #[test]
    fn corrupt_settings_file_is_quarantined_and_left_in_place() {
        crate::test_util::with_isolated_config_dir(|| {
            let dir = Settings::settings_dir();
            std::fs::create_dir_all(&dir).unwrap();
            // Wrong type for `port` — the classic hand-edit typo.
            let corrupt = r#"{ "host": "192.168.1.50", "port": "oops" }"#;
            std::fs::write(dir.join("settings.json"), corrupt).unwrap();

            let loaded = Settings::load();

            assert_eq!(loaded.host, "", "an unreadable file must load defaults");
            // The user's file is preserved verbatim for manual recovery.
            let quarantined = std::fs::read_to_string(dir.join("settings.json.corrupt")).unwrap();
            assert_eq!(
                quarantined, corrupt,
                "quarantine copy must hold the corrupt content"
            );
            // The live file is left untouched — defaults must not be written
            // over it by a mere load.
            assert_eq!(
                std::fs::read_to_string(dir.join("settings.json")).unwrap(),
                corrupt,
                "load() must not overwrite the (corrupt) file"
            );
        });
    }

    #[test]
    fn save_over_corrupt_file_preserves_last_good_backup() {
        crate::test_util::with_isolated_config_dir(|| {
            let dir = Settings::settings_dir();
            std::fs::create_dir_all(&dir).unwrap();

            // Two good saves so `.bak` holds a known-good version.
            let good = Settings {
                host: "192.168.1.10".to_string(),
                ..Settings::default()
            };
            good.save().unwrap();
            let mut second = Settings::load();
            second.poll_interval = 30;
            second.save().unwrap();
            let bak_path = dir.join("settings.json.bak");
            let bak_before = std::fs::read_to_string(&bak_path).unwrap();
            assert!(
                bak_before.contains("192.168.1.10"),
                "precondition: .bak holds the last good version"
            );

            // Corrupt the live file the way a hand edit or a crash mid-write
            // (pre-sync-all) would.
            let corrupt = "{ not json";
            std::fs::write(dir.join("settings.json"), corrupt).unwrap();

            // Loading returns defaults and quarantines the bad content...
            let loaded = Settings::load();
            assert_eq!(loaded.host, "");
            assert_eq!(
                std::fs::read_to_string(dir.join("settings.json.corrupt")).unwrap(),
                corrupt
            );

            // ...and the next save must NOT copy the corrupt file over the
            // last good backup.
            let after = Settings {
                host: "192.168.1.20".to_string(),
                ..Settings::default()
            };
            after.save().unwrap();

            let bak_after = std::fs::read_to_string(&bak_path).unwrap();
            assert_eq!(
                bak_after, bak_before,
                "the corrupt file must not be rotated onto the last good .bak"
            );
            assert!(
                std::fs::read_to_string(dir.join("settings.json"))
                    .unwrap()
                    .contains("192.168.1.20"),
                "the save itself must still succeed with the new values"
            );
        });
    }

    #[test]
    fn alerts_config_omitted_fields_get_documented_defaults() {
        // A settings.json written before these AlertsConfig fields shipped
        // must parse. Missing `#[serde(default)]` on any of them used to
        // fail the WHOLE settings file, silently resetting every setting
        // (review C1's latent trip-wire).
        let legacy = r#"{
            "enabled": true,
            "telegram_bot_token": "tok",
            "telegram_chat_id": "chat"
        }"#;
        let cfg: AlertsConfig = serde_json::from_str(legacy).unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.telegram_bot_token, "tok");
        assert_eq!(cfg.cooldown_minutes, 30);
        assert_eq!(cfg.batt_temp_min, 0.0);
        assert_eq!(cfg.batt_temp_max, 0.0);
        assert_eq!(cfg.soc_min, 4);
        assert_eq!(cfg.soc_max, 100);
        assert!(!cfg.grid_offline_enabled);
        assert!(!cfg.battery_over_temp_enabled);
        assert!(!cfg.daily_report_enabled);
        assert_eq!(cfg.daily_report_hour, 8);
        assert_eq!(cfg.daily_report_minute, 0);
    }

    // -- Authenticated API credential lifecycle (remote-API hardening U1) --

    #[test]
    fn api_credential_defaults_to_none() {
        let s = Settings::default();
        assert!(s.api_credential.is_none());
        assert_eq!(s.api_key, "");
        assert!(!s.has_api_auth());
    }

    #[test]
    fn api_credential_generate_produces_strong_secret_and_working_verifier() {
        let (secret, credential) = ApiCredential::generate();
        // 32 random bytes as unpadded base64url → 43 chars, no whitespace.
        // Never print the secret itself in assertion output (CodeQL
        // rust/cleartext-logging): the length alone is enough to diagnose.
        assert_eq!(secret.len(), 43);
        assert!(!secret.contains(char::is_whitespace));
        assert_eq!(credential.version, 1);
        assert_eq!(credential.last4, secret[secret.len() - 4..]);
        assert!(!credential.salt_hex.is_empty());
        assert_ne!(credential.hash_hex, secret);
        // The verifier accepts the exact secret and rejects everything else.
        assert!(credential.verify(&secret));
        assert!(!credential.verify("wrong-key"));
        assert!(!credential.verify(&secret[..secret.len() - 1]));
        // Two generations never share a salt or hash (CSPRNG).
        let (_secret2, credential2) = ApiCredential::generate();
        assert_ne!(credential.salt_hex, credential2.salt_hex);
        assert_ne!(credential.hash_hex, credential2.hash_hex);
    }

    #[test]
    fn api_credential_round_trips_through_settings_json_without_plaintext() {
        crate::test_util::with_isolated_config_dir(|| {
            let (secret, credential) = ApiCredential::generate();
            let settings = Settings {
                api_credential: Some(credential),
                ..Settings::default()
            };
            settings.save().expect("isolated settings save");
            let loaded = Settings::load();
            let stored = loaded.api_credential.expect("verifier persisted");
            assert_eq!(stored.version, 1);
            assert!(stored.verify(&secret));
            assert!(!stored.verify("wrong-key"));
            // The persisted file must not contain the secret material.
            let on_disk =
                std::fs::read_to_string(Settings::settings_dir().join("settings.json")).unwrap();
            assert!(
                !on_disk.contains(&secret),
                "settings.json must never contain the generated secret"
            );
        });
    }

    #[test]
    fn legacy_plaintext_key_loads_as_migration_state() {
        crate::test_util::with_isolated_config_dir(|| {
            let dir = Settings::settings_dir();
            std::fs::create_dir_all(&dir).unwrap();
            // Start from a fully-serialized default so no required field is
            // missing, then inject the legacy plaintext key.
            let mut legacy = serde_json::to_value(Settings::default()).unwrap();
            legacy["api_key"] = serde_json::json!("old-plaintext-key");
            std::fs::write(dir.join("settings.json"), legacy.to_string()).unwrap();
            let loaded = Settings::load();
            assert!(loaded.api_credential.is_none());
            assert_eq!(loaded.api_key, "old-plaintext-key");
            assert!(loaded.has_api_auth());
        });
    }

    #[test]
    fn legacy_migration_replaces_plaintext_and_scrubs_hem_artifacts() {
        crate::test_util::with_isolated_config_dir(|| {
            let dir = Settings::settings_dir();
            std::fs::create_dir_all(&dir).unwrap();
            // Seed the migration state: live plaintext plus a stale .bak and
            // a .corrupt quarantine that both carry the same plaintext.
            let mut legacy = serde_json::to_value(Settings::default()).unwrap();
            legacy["api_key"] = serde_json::json!("old-plaintext-key");
            std::fs::write(dir.join("settings.json"), legacy.to_string()).unwrap();
            std::fs::write(dir.join("settings.json.bak"), legacy.to_string()).unwrap();
            std::fs::write(dir.join("settings.json.corrupt"), legacy.to_string()).unwrap();

            let mut loaded = Settings::load();
            loaded
                .migrate_legacy_api_key()
                .expect("legacy migration must succeed");

            assert!(loaded.api_key.is_empty(), "plaintext must be cleared");
            let credential = loaded.api_credential.as_ref().expect("verifier created");
            assert!(credential.verify("old-plaintext-key"));
            assert!(!credential.verify("wrong-key"));

            // Reload from disk: verifier authoritative, no plaintext anywhere
            // in HEM-owned artifacts.
            let reloaded = Settings::load();
            assert!(reloaded.api_key.is_empty());
            let stored = reloaded
                .api_credential
                .as_ref()
                .expect("verifier persisted");
            assert!(stored.verify("old-plaintext-key"));
            for artifact in ["settings.json", "settings.json.bak"] {
                let content = std::fs::read_to_string(dir.join(artifact)).unwrap();
                assert!(
                    !content.contains("old-plaintext-key"),
                    "{artifact} must not retain the migrated plaintext"
                );
            }
            assert!(!dir.join("settings.json.corrupt").exists());
        });
    }

    #[test]
    fn verifier_takes_precedence_over_stale_plaintext() {
        let (_secret, credential) = ApiCredential::generate();
        let settings = Settings {
            api_key: "stale-plaintext".to_string(),
            api_credential: Some(credential),
            ..Settings::default()
        };
        // Auth state is verifier-only: the stale plaintext must be ignored.
        assert!(settings.api_credential.is_some());
        assert_eq!(settings.authenticating_secret(), None);
    }

    #[test]
    fn authenticating_secret_returns_legacy_plaintext_before_migration() {
        let settings = Settings {
            api_key: "old-plaintext-key".to_string(),
            ..Settings::default()
        };
        assert_eq!(
            settings.authenticating_secret().as_deref(),
            Some("old-plaintext-key")
        );
    }

    #[cfg(unix)]
    #[test]
    fn settings_files_get_restrictive_permissions_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        crate::test_util::with_isolated_config_dir(|| {
            let settings = Settings::default();
            settings.save().expect("isolated settings save");
            let dir = Settings::settings_dir();
            let mode = std::fs::metadata(dir.join("settings.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "settings.json must be owner-only");
        });
    }

    // ---- Energy Tariffs source (issue #455) ----

    /// The smallest settings file an older version wrote.
    const OLD_FILE: &str = r#"{"host": "192.168.1.50", "port": 8899, "serial": "",
        "poll_interval": 60, "auto_connect": true}"#;

    #[test]
    fn a_settings_file_from_before_tariff_sources_loads_as_manual() {
        let s: Settings = serde_json::from_str(OLD_FILE).unwrap();
        assert_eq!(s.tariff_source, TariffSource::Manual);
        assert_eq!(s.gas_tariff_p_per_kwh, 0.0);
        assert_eq!(s.gas_standing_charge_p_per_day, 0.0);
        assert_eq!(s.octopus_tariff_applied, OctopusTariffApplied::default());
    }

    #[test]
    fn a_tariff_source_this_version_does_not_know_loads_as_manual() {
        // A file from a newer version must not be quarantined as corrupt.
        let s: Settings = serde_json::from_str(
            r#"{"host": "192.168.1.50", "port": 8899, "serial": "",
                "poll_interval": 60, "auto_connect": true,
                "tariff_source": "something_new"}"#,
        )
        .unwrap();
        assert_eq!(s.tariff_source, TariffSource::Manual);
    }

    #[test]
    fn the_tariff_source_and_what_was_applied_round_trip() {
        let s = Settings {
            tariff_source: TariffSource::Octopus,
            gas_tariff_p_per_kwh: 6.1,
            gas_standing_charge_p_per_day: 29.4,
            octopus_tariff_applied: OctopusTariffApplied {
                import: Some("E-1R-GO".into()),
                export: None,
                gas: Some("G-1R-X".into()),
                at: Some(1_800_000_000),
            },
            ..Settings::default()
        };
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains(r#""tariff_source":"octopus""#));
        let decoded: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.tariff_source, TariffSource::Octopus);
        assert_eq!(decoded.octopus_tariff_applied, s.octopus_tariff_applied);
        assert_eq!(decoded.gas_tariff_p_per_kwh, 6.1);
    }

    #[test]
    fn tariff_configs_compare_by_value() {
        assert_eq!(TariffConfig::flat(0.3), TariffConfig::flat(0.3));
        assert_ne!(TariffConfig::flat(0.3), TariffConfig::flat(0.31));
    }
}
