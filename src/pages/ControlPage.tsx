import { Fragment, useState, useCallback, useEffect, useRef } from 'react';
import { useNow } from '../hooks/useNow';
import { createPortal } from 'react-dom';
import { useInverterStore } from '../store/useInverterStore';
import type { BatteryModeKind } from '../store/useInverterStore';
import DongleWebPageSection from '../components/DongleWebPageSection';
import { plannerAutomationOn, plannerModeConflict } from '../lib/plannerMode';
import { useAction } from '../hooks/useAction';
import { apiPost, apiGet } from '../lib/api';
import {
  deviceHasBatteryControls,
  deviceIgnoresMinimumSoc,
  deviceShowsBatteryCutoff,
  deviceSupportsEps,
  deviceSupportsTimedDischarge,
  deviceUsesHr50ActivePowerRate,
  isAcCoupledDevice,
  isThreePhaseLimitModel,
  usesDirectChargeLimit,
} from '../lib/deviceCapabilities';
import { waitForSnapshotReadback } from '../lib/readback';
import { describeLiveReadout, liveReadout } from '../lib/liveReadback';
import { describeChargeSlotLimit, type ChargeSlotLimitContext } from '../lib/chargeSlotLimit';
import { formatClock } from '../lib/format';
import { formatPowerLimitLabel, percentToRawLimit, percentToWatts, rawLimitToPercent, resolveLimitDraft, snapLimitPercent } from '../lib/powerLimit';
import type { LimitDraft, LimitScale } from '../lib/powerLimit';
import type { InverterSnapshot, PollSettings, ScheduleSlot } from '../lib/types';
import { savedTariff } from '../lib/tariff';
import { agilePriceSummary } from '../lib/agilePriceSummary';
import { fillScheduleSlots } from '../lib/scheduleSlots';
import { unwrapTimedExportSchedule } from '../lib/timedExportSchedule';
import {
  DEFAULT_ADAPTIVE_PERIOD,
  adaptiveSocFieldCaption,
  adaptiveStateLabel,
  validateAdaptiveChargeConfig,
  type AdaptiveChargeConfig,
  type AdaptiveChargePeriod,
} from '../lib/adaptiveCharge';
import AwaitingConnection from '../components/AwaitingConnection';
import CosyBlockedNotice from '../components/CosyBlockedNotice';
import ScheduleResetBanner from '../components/ScheduleResetBanner';
import AgileBlockedNotice from '../components/AgileBlockedNotice';
import ExportOnceCard from '../components/ExportOnceCard';
import ChargeCapSection from '../components/ChargeCapSection';
import Toggle from '../components/Toggle';
import HelpTip, { HeadingWithHelp } from '../components/HelpTip';
import SlotScheduleWarnings from '../components/SlotScheduleWarnings';
import GatewaySchedule from '../components/GatewaySchedule';
import {
  LOGARITHMIC_RANGE_MAX,
  logarithmicPositionToValue,
  logarithmicValueToPosition,
} from '../lib/logarithmicRange';
import {
  FORCE_DURATION_MAX,
  FORCE_DURATION_MIN,
  FORCE_DURATION_SLIDER_MAX,
  FORCE_DURATION_STEP,
  FORCE_DURATION_STORAGE_KEY,
  clampDurationMinutes,
  durationToSliderPosition,
  formatDurationLabel,
  readPersistedDuration,
  sliderPositionToDuration,
} from './forceDuration';

import { agileRatesUrl } from '../lib/agileRates';
import BatteryCalibrationCycle from '../components/BatteryCalibrationCycle';
import BuiltInBatteryCalibration from '../components/BuiltInBatteryCalibration';
import {
  deriveTimedExportButton,
  deriveEcoState,
  deriveTimedExportState,
  extractMachineStateName,
  formatEcoState,
  formatTimedExportState,
  findNextTransition,
  hasConfiguredSlot,
  inverterMinuteOfDay,
  isForceDischargeActive,
  isTimedExportWindowActive,
  isSlotConfigured,
  isTimedExportActive,
  type EcoPresentationState,
  type TimedExportPresentationState,
  type TimedExportButtonVariant,
} from '../lib/ecoTimedExport';
import {
  batteryDisplayState,
  dischargePauseOwners,
  hemHoldsPauseRegisters,
  pauseSourceLabel,
} from '../lib/batteryStatus';

/**
 * Front-end charging-mode dropdown values. Maps 1:1 to the backend
 * `AgileScope` enum but adds `'standard'` (which the backend models as
 * `AgileScope::Off` plus `cosy_enabled = false`) and `'cosy'` (which
 * the backend models as `cosy_enabled = true` regardless of scope).
 */
type ChargeMode = 'standard' | 'cosy' | 'agile' | 'agile_charge' | 'agile_discharge' | 'adaptive';

/** One-line summary and full explanation for each automated charging mode (issue #423). */
const MODE_HELP: Record<Exclude<ChargeMode, 'standard'>, { name: string; summary: string; detail: string }> = {
  cosy: {
    name: 'Cosy',
    summary: 'Force-charges in your slots. Closing the app mid-slot leaves it charging.',
    detail: 'Cosy mode schedules force-charging based on time slots you define. The app must stay running for slot entry and exit to work — if you close it mid-slot, the inverter stays in force-charge mode until you reopen the app or stop it manually.',
  },
  adaptive: {
    name: 'Adaptive Charge',
    summary: 'Sets the charge rate from time and SOC. It never forces a charge.',
    detail: 'Adaptive Charge changes the maximum charge rate from time and battery SOC. It does not force charging. The app must stay running to evaluate periods and SOC thresholds.',
  },
  agile: {
    name: 'Agile',
    summary: 'Charges and discharges from live Octopus prices.',
    detail: 'Agile mode automatically charges and discharges based on live Octopus prices. The app must stay running for price checks and switching to work — if you close it, the inverter stays in whatever mode it was last set to.',
  },
  agile_charge: {
    name: 'Agile Charge Only',
    summary: 'Prices drive the charge slot; your export schedules keep the discharge side.',
    detail: 'Agile — Charge only drives the cheap-side charge slot from prices, while your Timed Export and Timed Discharge schedules keep full control of the discharge side. The app must stay running for price checks to keep the charge slot current.',
  },
  agile_discharge: {
    name: 'Agile Discharge Only',
    summary: 'Prices drive the discharge slot; your Charge Schedule keeps the charge side.',
    detail: 'Agile — Discharge only drives the expensive-side discharge slot from prices, while your Charge Schedule keeps full control of the charge side. The app must stay running for price checks to keep the discharge slot current.',
  },
};

const BATTERY_MODE_LABELS: Record<BatteryModeKind, string> = {
  eco: 'Eco',
  timed_charge: 'Timed Charge',
  timed_export: 'Timed Export',
  timed_discharge: 'Timed Discharge',
};

/**
 * Visual styling per Timed Export control variant (CODE_REVIEW.md). The
 * scheduled (schedule intent) and active (readback-confirmed) variants are
 * deliberately distinct: outline-accent vs solid accent glow.
 */
const timedExportButtonVariantClasses: Record<TimedExportButtonVariant, string> = {
    neutral: 'bg-bg-surface border-transparent hover:border-accent/40 text-text-secondary',
    scheduled: 'bg-accent/10 border-accent/40 text-accent',
    active: 'bg-accent/20 border-accent text-accent shadow-[0_0_14px_-4px] shadow-accent/60',
    pending: 'bg-accent/10 border-accent/40 text-accent',
    blocked: 'bg-amber-900/20 border-amber-600/50 text-amber-300',
    error: 'bg-red-900/20 border-red-500/50 text-red-400',
};

/**
 * How long a battery-mode toggle may stay in the "Applying…" state before
 * the UI reports that the inverter never confirmed the change (issue #289).
 *
 * Mode writes are drained by the poll loop with ~1.5s between every register
 * write, and an Eco enable on a 10-slot model is 3 mode writes + 20 slot
 * clears — ~35s of writes before the confirming snapshot even broadcasts.
 * Dongle exception-67 retries can add up to ~13s per affected register on
 * top. A 30s window reported a spurious failure on every such toggle, so
 * the window must comfortably outlast the write pacing.
 */
const MODE_CONFIRMATION_TIMEOUT_MS = 90_000;

/** Unwrap the { ok, data } envelope from GET /api/timed-export.
 *
 * `apiGet` returns the whole JSON body, so the schedule lives at `.data` —
 * reading `schedule_enabled` off the envelope itself never matches and the
 * persisted HEM schedule stayed invisible (UI fell back to the physical
 * registers, which the re-arm fallback may have cleared).
 */
const RESERVE_SOC_MIN = 4;
const RESERVE_SOC_MAX = 100;
const RESERVE_SOC_STEP = 1;
/** HEM never sets the Battery Cutoff below 4%, though HR 114 takes 0 (#540). */
const CUTOFF_SOC_MIN = 4;
const CUTOFF_SOC_MAX = 100;

function ActionButton({
  label,
  icon,
  path,
  body,
  active = false,
  onSuccess,
}: {
  label: string;
  icon: string;
  path: string;
  body?: unknown;
  active?: boolean;
  onSuccess?: () => void;
}) {
  const { loading, success, error, execute } = useAction();

  return (
    <div className="relative">
      <button
        onClick={async () => {
          if (await execute(path, body)) onSuccess?.();
        }}
        disabled={loading}
        className={`w-full flex flex-col items-center gap-1 sm:gap-2 p-2 sm:p-4 rounded-xl border transition disabled:opacity-50 ${active
          ? 'bg-green-900/30 border-green-500/40 hover:bg-green-900/50'
          : 'bg-bg-surface border-transparent hover:border-accent/40 hover:bg-bg-elevated'
        }`}
      >
        <span className="text-xl sm:text-2xl">{icon}</span>
        <span className="text-text-primary text-xs sm:text-sm font-medium leading-tight text-center">{label}</span>
      </button>
      {loading && (
        <div className="absolute inset-0 flex items-center justify-center bg-bg-surface/80 rounded-xl">
          <div className="w-5 h-5 border-2 border-accent border-t-transparent rounded-full animate-spin" />
        </div>
      )}
      {success && (
        <div className="absolute inset-0 flex items-center justify-center bg-bg-surface/80 rounded-xl">
          <span className="text-green-400 text-xl">&#10003;</span>
        </div>
      )}
      {error && (
        <div className="absolute bottom-0 left-0 right-0 bg-red-900/80 text-red-200 text-xs text-center py-1 rounded-b-xl">
          {error}
        </div>
      )}
    </div>
  );
}

function TimePicker({
  hour,
  minute,
  onChange,
  disabled = false,
}: {
  hour: number;
  minute: number;
  onChange: (h: number, m: number) => void;
  disabled?: boolean;
}) {
  return (
    <div className="flex items-center gap-1">
      <select
        disabled={disabled}
        value={hour}
        onChange={(e) => onChange(Number(e.target.value), minute)}
        className="bg-bg-elevated text-text-primary font-mono text-sm rounded-lg px-2 py-1.5 border border-transparent focus:border-accent outline-none"
      >
        {Array.from({ length: 24 }, (_, i) => (
          <option key={i} value={i}>
            {String(i).padStart(2, '0')}
          </option>
        ))}
      </select>
      <span className="text-text-secondary">:</span>
      <select
        disabled={disabled}
        value={minute}
        onChange={(e) => onChange(hour, Number(e.target.value))}
        className="bg-bg-elevated text-text-primary font-mono text-sm rounded-lg px-2 py-1.5 border border-transparent focus:border-accent outline-none"
      >
        {Array.from({ length: 60 }, (_, i) => i).map((m) => (
          <option key={m} value={m}>
            {String(m).padStart(2, '0')}
          </option>
        ))}
      </select>
    </div>
  );
}

/** Human-readable one-liner for a failed control POST (review H16). */
function describeSaveFailure(e: unknown): string {
  const message = e instanceof Error ? e.message : String(e);
  return message.length > 0
    ? `${message}. The slider has been reset to the inverter's current setting.`
    : 'the write did not reach the inverter. The slider has been reset to the inverter\'s current setting.';
}

function InverterWriteProgress({ detail = 'This can take several seconds. Please keep this page open.' }: { detail?: string }) {
  return createPortal(
    <div
      role="status"
      aria-live="polite"
      aria-atomic="true"
      className="pointer-events-none fixed inset-x-4 top-4 z-[100] mx-auto flex max-w-lg items-center gap-4 rounded-xl border-2 border-amber-200 bg-amber-400 px-5 py-4 text-slate-950 shadow-2xl ring-4 ring-black/20"
    >
      <span
        aria-hidden="true"
        className="h-7 w-7 shrink-0 animate-spin rounded-full border-4 border-current border-t-transparent"
      />
      <div>
        <div className="text-base font-bold">Applying Changes to Inverter…</div>
        <div className="mt-0.5 text-sm font-medium text-slate-800">{detail}</div>
      </div>
    </div>,
    document.body,
  );
}

const CHARGE_SLOT_CONFIRM_TIMEOUT_MS = 15_000;
/**
 * A power-control change waits for the poll loop's next write pass (up to one
 * poll cycle) plus the paced write itself, and then for a snapshot that reads
 * it back, so allow comfortably longer than a charge slot's single-pass wait.
 */
const POWER_CONTROL_CONFIRM_TIMEOUT_MS = 20_000;
/** What the banner adds when a power control isn't read back in time. */
const DEFAULT_CONFIRM_HINT = 'It may still be applying';
/** A running Force Charge holds manual charge and discharge limit changes. */
const LIMIT_CONFIRM_HINT = 'It may still be applying; a running Force Charge holds limit changes until it ends';
const RESERVE_CONFIRM_HINT = 'It may still be applying, or a pause may be holding the reserve';
const TIMED_DISCHARGE_CONFIRM_TIMEOUT_MS = 15_000;

function chargeSlotMatchesReadback(
  snapshot: InverterSnapshot | null,
  index: number,
  desired: ScheduleSlot,
): boolean {
  const actual = snapshot?.charge_slots[index];
  if (!actual) return false;
  // Switching a slot off clears its times (they read back as a disabled
  // 00:00–00:00 slot), so a disabled slot has no window to compare: the
  // editor's leftover times would never match.
  if (!desired.enabled) return !actual.enabled;
  return actual.enabled === desired.enabled
    && actual.start_hour === desired.start_hour
    && actual.start_minute === desired.start_minute
    && actual.end_hour === desired.end_hour
    && actual.end_minute === desired.end_minute
    && actual.target_soc === desired.target_soc;
}

function timedDischargeMatchesReadback(
  snapshot: InverterSnapshot | null,
  desired: ScheduleSlot,
): boolean {
  if (!snapshot) return false;
  // HEM's shared native pause is mode 2 with an all-day window. It is not the
  // user's Timed Discharge, so it can neither confirm the user's save nor be
  // mistaken for it (issue #529).
  if (hemHoldsPauseRegisters(snapshot)) return false;
  const pauseSlot = snapshot.battery_pause_slot;
  if (!desired.enabled) {
    return snapshot.battery_pause_mode !== 2
      && (!pauseSlot?.enabled || (
        pauseSlot.start_hour === 0
        && pauseSlot.start_minute === 0
        && pauseSlot.end_hour === 0
        && pauseSlot.end_minute === 0
      ));
  }
  // HR319/320 stores the inverse of the visible demand window.
  return snapshot.battery_pause_mode === 2
    && pauseSlot?.enabled === true
    && pauseSlot.start_hour === desired.end_hour
    && pauseSlot.start_minute === desired.end_minute
    && pauseSlot.end_hour === desired.start_hour
    && pauseSlot.end_minute === desired.start_minute;
}

/**
 * The read-only "Inverter Charge Rate" line (#362). It owns its own clock, so
 * ageing a stale reading re-renders this one line rather than the whole page.
 */
function ChargeLimitReadout({
  connected,
  percent,
  watts,
  receivedAtMs,
}: {
  connected: boolean;
  percent: number | undefined;
  watts: number | null;
  receivedAtMs: number | null;
}) {
  // Only a live, dated reading ages on screen; anything else is "unknown" and
  // never changes, so it needs no clock.
  const ageable = connected && receivedAtMs != null && percent != null;
  const nowMs = useNow(ageable ? 5000 : null);
  const text = describeLiveReadout(liveReadout({ connected, percent, watts, receivedAtMs, nowMs }));
  return <p className="text-text-secondary text-xs">{text}</p>;
}

/**
 * The charge limit as it applies to one charge slot (#362): always the limit
 * itself, and a warning when the slot cannot reach its target at that limit.
 * Reads the slot being edited, so it follows unsaved changes to the times and
 * Target SOC.
 */
function ChargeSlotLimitNotes({
  slot,
  context,
  armed,
}: {
  slot: ScheduleSlot;
  context: ChargeSlotLimitContext;
  armed: boolean;
}) {
  const { limitLine, shortfall } = describeChargeSlotLimit({ ...context, slot, armed });
  if (!limitLine) return null;
  return (
    <div className="space-y-1" data-testid="charge-slot-limit">
      <p className="text-text-secondary text-xs">{limitLine}</p>
      {shortfall && (
        <p
          role="status"
          className="rounded-lg border border-yellow-500/30 bg-yellow-500/10 px-3 py-2 text-xs text-text-primary"
          data-testid="charge-slot-limit-shortfall"
        >
          {shortfall}
        </p>
      )}
    </div>
  );
}

function ScheduleSlotEditor({
  slotIndex,
  slot,
  onSave,
  showTargetSoc,
  apiPath = '/api/control/discharge-slot',
  masterArmed = true,
  defaultTargetSoc,
  /**
   * Visual treatment:
   *   - 'normal'        — fully editable, default.
   *   - 'agile_readonly' — greyed-out (existing `notArmed` opacity-60)
   *                        PLUS an explicit "Controlled by manual timer"
   *                        label so the user understands why the slot is
   *                        locked when an Agile sub-mode is active.
   * The schedule itself remains editable in `agile_readonly` mode so
   * the user can pre-configure their manual schedule; the grey +
   * label just signals "Agile has taken over the slot, so changes
   * here won't affect the inverter while Agile is on".
   */
  mode = 'normal',
  chargeLimit,
}: {
  slotIndex: number;
  slot: ScheduleSlot;
  onSave: (index: number, slot: ScheduleSlot, path: string) => Promise<void>;
  showTargetSoc: boolean;
  apiPath?: string;
  /** Whether the schedule's master enable flag (e.g. enable_charge / HR 96)
   *  is ON. A slot can hold configured times in its registers while the
   *  master flag is OFF — the inverter ignores the window, but the slot is
   *  still "configured". Defaults to `true` so callsites that don't pass it
   *  (currently the discharge schedule, whose Eco/Timed arming model is
   *  different) keep the original always-armed rendering. */
  masterArmed?: boolean;
  /** Target used when a fresh slot still contains the inverter's minimum/default value. */
  defaultTargetSoc?: number;
  mode?: 'normal' | 'agile_readonly';
  /** Charge slots only: the inverter's charge limit, so the card can say what the slot can deliver (#362). */
  chargeLimit?: ChargeSlotLimitContext;
}) {
  const [local, setLocal] = useState<ScheduleSlot>({ ...slot });
  const [saving, setSaving] = useState(false);
  const [feedback, setFeedback] = useState<'saved' | null>(null);
  const [saveError, setSaveError] = useState<string | null>(null);
  // `dirty` is true when `local` differs from the last-saved (or just-loaded)
  // slot. We deep-compare the six scalar fields the user can change.
  // `baseline` lives in state (not a ref) so it's safe to consume in the
  // same render that derives `dirty` from it.
  const [baseline, setBaseline] = useState<ScheduleSlot>(slot);
  const isDirty = (s: ScheduleSlot) =>
    s.start_hour !== baseline.start_hour ||
    s.start_minute !== baseline.start_minute ||
    s.end_hour !== baseline.end_hour ||
    s.end_minute !== baseline.end_minute ||
    s.enabled !== baseline.enabled ||
    s.target_soc !== baseline.target_soc;
  // Track the slot prop reference so we can re-baseline when the parent
  // hands us a fresh slot (e.g. after a re-fetch of the snapshot, or after
  // a sibling save) — but only if the user isn't in the middle of an
  // edit, otherwise their typing would be wiped out. This is React's
  // documented "derive state from props" pattern: setState during render
  // schedules a re-render, never an infinite loop, because the next render
  // sees the same `slot` and skips the update. `local` must be re-synced
  // together with `baseline`: the editors mount from the pre-snapshot
  // defaults (the store starts empty), so without this the card would
  // render the mount-time values — disabled, no Target SOC slider —
  // forever, no matter what the inverter reports (code-review finding:
  // charge-slot target SOC E2E regression).
  const [prevSlot, setPrevSlot] = useState(slot);
  if (slot !== prevSlot) {
    setPrevSlot(slot);
    if (!isDirty(local)) {
      setLocal({ ...slot });
      setBaseline(slot);
    }
  }

  // A slot is "configured but not armed" when it holds times (enabled) but
  // the schedule's master enable flag is off. The slot times live in their
  // own registers (e.g. HR 94/95) independent of the master flag (HR 96),
  // so this state is real and common — leftover/factory windows show up
  // here. We keep the slot visible (issue #41: never hide a configured slot
  // just because the master flag is off) and dim it.
  const notArmed = local.enabled && !masterArmed;

  const handleSave = async () => {
    setSaving(true);
    setFeedback(null);
    setSaveError(null);
    try {
      await onSave(slotIndex, local, apiPath);
      setBaseline({ ...local });
      setFeedback('saved');
    } catch (error) {
      setSaveError(error instanceof Error ? error.message : 'The inverter change could not be saved.');
    }
    setSaving(false);
    setTimeout(() => setFeedback(null), 2000);
  };

  return (
    <div
      className={`bg-bg-surface rounded-xl p-3 space-y-2 transition ${notArmed ? 'opacity-60' : ''
        }`}
    >
      {mode === 'agile_readonly' && (
        // Explain the dim styling. This label appears above the slot
        // body, distinct from the existing "configured but not armed"
        // opacity-60 rendering, so the user can tell why their slot
        // looks dim while an Agile sub-mode is active.
        <div className="text-[11px] text-text-secondary/80 italic border-l-2 border-accent/40 pl-2">
          Controlled by manual timer — not changed by Agile.
        </div>
      )}
      <div className="flex items-center justify-between">
        <span className="text-text-primary text-sm font-medium">Slot {slotIndex + 1}</span>
        <Toggle
          checked={local.enabled}
          onChange={() => setLocal((current) => ({
            ...current,
            enabled: !current.enabled,
            target_soc: !current.enabled
              && defaultTargetSoc != null
              && current.target_soc <= 4
              ? defaultTargetSoc
              : current.target_soc,
          }))}
          disabled={saving}
          ariaLabel={`Slot ${slotIndex + 1}`}
        />
      </div>

      {local.enabled && (
        <>
          <div className="flex flex-col sm:flex-row items-center gap-4 sm:gap-6">
            <div className="flex items-center gap-1.5">
              <span className="text-text-secondary text-sm shrink-0">Start</span>
              <TimePicker
                hour={local.start_hour}
                minute={local.start_minute}
                onChange={(h, m) => setLocal((l) => ({ ...l, start_hour: h, start_minute: m }))}
                disabled={saving}
              />
            </div>
            <div className="flex items-center gap-1.5">
              <span className="text-text-secondary text-sm shrink-0">End</span>
              <TimePicker
                hour={local.end_hour}
                minute={local.end_minute}
                onChange={(h, m) => setLocal((l) => ({ ...l, end_hour: h, end_minute: m }))}
                disabled={saving}
              />
            </div>
          </div>

          {showTargetSoc && (
            <div className="space-y-1">
              <div className="flex items-center justify-between">
                <span className="text-text-secondary text-sm">Target SOC</span>
                <span className="font-mono text-text-primary text-sm">{local.target_soc}%</span>
              </div>
              <input
                type="range"
                min={4}
                max={100}
                step={1}
                value={local.target_soc}
                disabled={saving}
                onChange={(e) => setLocal((l) => ({ ...l, target_soc: Number(e.target.value) }))}
                className="w-full"
              />
            </div>
          )}

          {chargeLimit && <ChargeSlotLimitNotes slot={local} context={chargeLimit} armed={masterArmed} />}
        </>
      )}

      {saving && <InverterWriteProgress />}
      {saveError && (
        <div role="alert" className="rounded-lg border border-red-500/40 bg-red-500/10 px-3 py-2 text-sm text-red-300">
          {saveError}
        </div>
      )}

      <button
        onClick={handleSave}
        disabled={saving}
        className="w-full py-2 bg-accent/20 text-accent rounded-lg text-sm font-medium hover:bg-accent/30 transition disabled:opacity-50"
      >
        {saving ? 'Applying…' : feedback === 'saved' ? '✓ Saved' : saveError ? '✗ Error' : 'Save'}
      </button>
    </div>
  );
}

/** Shown beside a Save that is switched off because the saved settings could not be loaded. */
const LOAD_FAILED_NOTE =
  'The saved settings could not be loaded, so saving is turned off to avoid overwriting them. Reload the page to try again.';

// GivEnergy's own winter mode starts below about 2 °C. The BMS refuses to charge below
// 0 °C, so a trigger there could never warm the battery. The ranges match the backend's.
const WINTER_COLD_DEFAULT = 2;
const WINTER_RECOVERY_DEFAULT = 3;
const WINTER_COLD_RANGE = { min: 2, max: 10 };
const WINTER_RECOVERY_RANGE = { min: 3, max: 10 };

/** Settings saved under the older, wider ranges are brought inside the sliders. */
function clampWinterThreshold(value: number, range: { min: number; max: number }): number {
  return Math.min(range.max, Math.max(range.min, Math.round(value)));
}

/**
 * Both thresholds inside the sliders with recovery above cold, as the backend
 * requires (clamped one by one, 12/15 would be a refused 10/10).
 */
function clampWinterThresholds(cold: number, recovery: number): { cold: number; recovery: number } {
  const clampedCold = clampWinterThreshold(cold, WINTER_COLD_RANGE);
  const clampedRecovery = clampWinterThreshold(recovery, WINTER_RECOVERY_RANGE);
  return clampedRecovery > clampedCold
    ? { cold: clampedCold, recovery: clampedRecovery }
    : { cold: clampedRecovery - 1, recovery: clampedRecovery };
}

function AutoWinterSection() {
  const { snapshot } = useInverterStore();
  const [enabled, setEnabled] = useState(false);
  const [coldThreshold, setColdThreshold] = useState(WINTER_COLD_DEFAULT);
  const [recoveryThreshold, setRecoveryThreshold] = useState(WINTER_RECOVERY_DEFAULT);

  const [debounce, setDebounce] = useState(10);
  const [saving, setSaving] = useState(false);
  // True once the saved configuration has loaded. A failed load keeps Save off: saving
  // earlier would post the defaults over what the user configured.
  const [loaded, setLoaded] = useState(false);
  const [loadFailed, setLoadFailed] = useState(false);
  const [saveFeedback, setSaveFeedback] = useState<'saved' | 'error' | null>(null);

  useEffect(() => {
    (async () => {
      try {
        const res = await apiGet<{ ok: boolean; data: { config: { enabled: boolean; cold_threshold: number; recovery_threshold: number; debounce_readings: number } } }>('/api/auto-winter');
        if (res.ok) {
          setEnabled(res.data.config.enabled);
          const thresholds = clampWinterThresholds(
            res.data.config.cold_threshold,
            res.data.config.recovery_threshold,
          );
          setColdThreshold(thresholds.cold);
          setRecoveryThreshold(thresholds.recovery);
          setDebounce(res.data.config.debounce_readings);
          setLoaded(true);
        } else {
          setLoadFailed(true);
        }
      } catch {
        setLoadFailed(true);
      }
    })();
  }, []);

  const handleSave = async () => {
    setSaving(true);
    setSaveFeedback(null);
    try {
      await apiPost('/api/auto-winter', {
        enabled,
        cold_threshold: coldThreshold,
        recovery_threshold: recoveryThreshold,
        debounce_readings: debounce,
      });
      setSaveFeedback('saved');
    } catch {
      setSaveFeedback('error');
    }
    setSaving(false);
    setTimeout(() => setSaveFeedback(null), 2000);
  };

  const winterActive = snapshot?.auto_winter_active;
  const batteryTemp = snapshot?.battery_temperature;

  return (
    <section className="space-y-3">
      <h2 className="text-text-primary font-semibold text-lg">Auto Winter Mode</h2>
      <div className="bg-bg-surface rounded-xl p-4 space-y-4">
        {enabled && winterActive && (
          <div className="text-xs bg-blue-900/40 text-text-primary px-3 py-2 rounded-lg">
            Winter mode active — charging for 30 minutes to warm the battery
            {batteryTemp != null && ` (${batteryTemp.toFixed(1)}°C)`}
          </div>
        )}

        {/* Master toggle */}
        <div className="flex items-center justify-between">
          <div>
            <span className="text-text-primary text-sm font-medium">Enable</span>
            <p className="text-text-secondary text-xs mt-0.5">
              Automatically charge battery when cold to warm cells
            </p>
          </div>
          <Toggle checked={enabled} onChange={setEnabled} ariaLabel="Enable Auto Winter Mode" />
        </div>

        {enabled && (
          <>
            {/* Cold Threshold */}
            <div className="space-y-1">
              <div className="flex items-center justify-between">
                <span className="text-text-secondary text-sm">Cold Threshold</span>
                <span className="font-mono text-text-primary text-sm">{coldThreshold}°C</span>
              </div>
              <input
                type="range"
                min={WINTER_COLD_RANGE.min}
                max={WINTER_COLD_RANGE.max}
                step={1}
                value={coldThreshold}
                onChange={(e) => setColdThreshold(Number(e.target.value))}
                className="w-full"
              />
              <p className="text-text-secondary text-xs">
                Start charging when the battery drops below this temperature
              </p>
            </div>

            {/* Recovery Threshold */}
            <div className="space-y-1">
              <div className="flex items-center justify-between">
                <span className="text-text-secondary text-sm">Recovery Threshold</span>
                <span className="font-mono text-text-primary text-sm">{recoveryThreshold}°C</span>
              </div>
              <input
                type="range"
                min={WINTER_RECOVERY_RANGE.min}
                max={WINTER_RECOVERY_RANGE.max}
                step={1}
                value={recoveryThreshold}
                onChange={(e) => setRecoveryThreshold(Number(e.target.value))}
                className="w-full"
              />
              <p className="text-text-secondary text-xs">
                Stop once the battery has warmed to this temperature
              </p>
            </div>

            {/* Debounce */}
            <div className="space-y-1">
              <div className="flex items-center justify-between">
                <span className="text-text-secondary text-sm">Debounce Readings</span>
                <span className="font-mono text-text-primary text-sm">{debounce}</span>
              </div>
              <input
                type="range"
                min={1}
                max={30}
                step={1}
                value={debounce}
                onChange={(e) => setDebounce(Number(e.target.value))}
                className="w-full"
              />
              <p className="text-text-secondary text-xs">
                Number of consecutive readings before switching (~{debounce * 60}s at 60s interval)
              </p>
            </div>

            {/* Warning */}
            <div className="text-xs bg-yellow-900/30 text-text-primary px-3 py-2 rounded-lg">
              Charges for 30 minutes at a time while the battery is cold, up to your normal
              charge target. Charge slot 1 is put back when the battery warms up.
            </div>
          </>
        )}

        {enabled && (
          <div className="text-xs bg-blue-900/30 text-text-primary px-3 py-2 rounded-lg">
            Runs in this app, not the GivEnergy cloud — keep it running.{' '}
            <HelpTip label="Cold Battery Protection">
              This is implemented locally within this app — it monitors battery temperature via
              Modbus and charges the battery for 30 minutes at a time while it is cold, using
              charge slot 1 and putting it back afterwards. It never changes your charge target.
              It does not use GivEnergy's cloud-based winter mode. The app must stay running for
              it to work.
            </HelpTip>
          </div>
        )}

        {loadFailed && (
          <p className="text-amber-300 text-xs">{LOAD_FAILED_NOTE}</p>
        )}
        <button
          onClick={handleSave}
          disabled={saving || !loaded}
          className="w-full py-2 bg-accent/20 text-accent rounded-lg text-sm font-medium hover:bg-accent/30 transition disabled:opacity-50"
        >
          {saving ? 'Saving...' : saveFeedback === 'saved' ? '✓ Saved' : saveFeedback === 'error' ? '✗ Error' : 'Save'}
        </button>
      </div>
    </section>
  );
}

function AdaptiveChargeSection() {
  const { snapshot } = useInverterStore();
  const [config, setConfig] = useState<AdaptiveChargeConfig>({
    periods: [{ ...DEFAULT_ADAPTIVE_PERIOD }],
    confirmation_readings: 2,
  });
  const [saving, setSaving] = useState(false);
  // True once the saved configuration has loaded. A failed load keeps Save off: saving
  // earlier would post the defaults over what the user configured.
  const [loaded, setLoaded] = useState(false);
  const [loadFailed, setLoadFailed] = useState(false);
  const [feedback, setFeedback] = useState<'saved' | 'error' | null>(null);
  const [serverError, setServerError] = useState<string | null>(null);

  useEffect(() => {
    (async () => {
      try {
        const response = await apiGet<{
          ok: boolean;
          data: { config: AdaptiveChargeConfig };
        }>('/api/adaptive-charge');
        if (response.ok) {
          setConfig(response.data.config);
          setLoaded(true);
        } else {
          setLoadFailed(true);
        }
      } catch {
        setLoadFailed(true);
      }
    })();
  }, []);

  const updatePeriod = (index: number, update: Partial<AdaptiveChargePeriod>) => {
    setConfig((current) => ({
      ...current,
      periods: current.periods.map((period, periodIndex) =>
        periodIndex === index ? { ...period, ...update } : period),
    }));
  };

  // Whether the charge-rate registers are a direct 1-100% percentage for this
  // device family — see lib/deviceCapabilities.ts (single source of truth).
  // It no longer changes the watt arithmetic: once a DC-hybrid 0-50 register is
  // doubled for display, both families express a percentage of the inverter's
  // maximum battery power (issue #346). It still sets the slider floor, because
  // the backend's `adaptive_charge_register` rejects 0 on the direct registers
  // (1-100) while HR 111 accepts 0-50.
  const usesDirectLimit = usesDirectChargeLimit(snapshot?.device_type_code);
  const rateLabel = (percent: number) =>
    formatPowerLimitLabel(percent, percentToWatts(percent, snapshot?.max_battery_power_w));

  const save = async () => {
    const validationError = validateAdaptiveChargeConfig(config);
    if (validationError) {
      setServerError(validationError);
      setFeedback('error');
      return;
    }
    setSaving(true);
    setServerError(null);
    setFeedback(null);
    try {
      await apiPost('/api/adaptive-charge', { config });
      setFeedback('saved');
    } catch (error) {
      setServerError(error instanceof Error ? error.message : 'Unable to save Adaptive Charge.');
      setFeedback('error');
    }
    setSaving(false);
    setTimeout(() => setFeedback(null), 2000);
  };

  return (
    <div className="space-y-4 mt-3">
      <div className="bg-bg-surface rounded-xl p-3 flex items-center justify-between gap-3">
        <div>
          <div className="text-text-primary text-sm font-medium">
            {adaptiveStateLabel(snapshot?.adaptive_charge_state)}
          </div>
          <div className="text-text-secondary text-xs">
            {snapshot?.adaptive_charge_period != null
              ? `Period ${snapshot.adaptive_charge_period}`
              : 'No Active Period'}
          </div>
        </div>
        {snapshot?.adaptive_charge_desired_rate_percent != null && (
          <span className="font-mono text-battery text-sm">
            {snapshot.adaptive_charge_desired_rate_percent}%
          </span>
        )}
      </div>

      {config.periods.map((period, index) => (
        <div key={index} className="bg-bg-surface rounded-xl p-3 space-y-3">
          <div className="flex items-center justify-between gap-3">
            <span className="text-text-primary text-sm font-medium">Period {index + 1}</span>
            <div className="flex items-center gap-3">
              <span className="text-text-secondary text-xs flex items-center gap-1.5">
                <Toggle
                  checked={period.enabled}
                  onChange={(enabled) => updatePeriod(index, { enabled })}
                  ariaLabel={`Period ${index + 1} Enabled`}
                />
                Enabled
              </span>
              {config.periods.length > 1 && (
                <button
                  type="button"
                  onClick={() => setConfig((current) => ({
                    ...current,
                    periods: current.periods.filter((_, periodIndex) => periodIndex !== index),
                  }))}
                  className="text-xs text-red-400 hover:text-red-300"
                >
                  Remove
                </button>
              )}
            </div>
          </div>

          {period.enabled && (
            <>
              <span className="text-text-secondary text-xs flex items-center gap-1.5">
                <Toggle
                  checked={period.all_day}
                  onChange={(all_day) => updatePeriod(index, { all_day })}
                  ariaLabel={`Period ${index + 1} All Day`}
                />
                All Day
              </span>
              {!period.all_day && (
                <div className="flex flex-col sm:flex-row gap-3">
                  <div className="flex items-center gap-2">
                    <span className="text-text-secondary text-xs">Start</span>
                    <TimePicker
                      hour={period.start_hour}
                      minute={period.start_minute}
                      onChange={(hour, minute) => updatePeriod(index, {
                        start_hour: hour,
                        start_minute: minute,
                      })}
                    />
                  </div>
                  <div className="flex items-center gap-2">
                    <span className="text-text-secondary text-xs">End</span>
                    <TimePicker
                      hour={period.end_hour}
                      minute={period.end_minute}
                      onChange={(hour, minute) => updatePeriod(index, {
                        end_hour: hour,
                        end_minute: minute,
                      })}
                    />
                  </div>
                </div>
              )}

              {([
                ['Preferred Charge Rate', 'preferred_rate_percent'],
                ['Recovery Charge Rate', 'recovery_rate_percent'],
              ] as const).map(([label, field]) => (
                <div key={field} className="space-y-1">
                  <div className="flex items-center justify-between text-xs">
                    <span className="text-text-secondary">{label}</span>
                    <span className="font-mono text-text-primary">
                      {rateLabel(period[field])}
                    </span>
                  </div>
                  <input
                    aria-label={`${label} period ${index + 1}`}
                    type="range"
                    min={usesDirectLimit ? 1 : 0}
                    max={100}
                    value={period[field]}
                    onChange={(event) => updatePeriod(index, { [field]: Number(event.target.value) })}
                    className="w-full"
                  />
                </div>
              ))}

              {([
                ['Low SOC', 'low_soc', 4, 99],
                ['Recovery SOC', 'recovery_soc', 5, 100],
              ] as const).map(([label, field, min, max]) => (
                <div key={field} className="space-y-1">
                  <div className="flex items-center justify-between text-xs">
                    <span className="text-text-secondary">{label}</span>
                    <span className="font-mono text-text-primary">{period[field]}%</span>
                  </div>
                  <input
                    aria-label={`${label} period ${index + 1}`}
                    type="range"
                    min={min}
                    max={max}
                    value={period[field]}
                    onChange={(event) => updatePeriod(index, { [field]: Number(event.target.value) })}
                    className="w-full"
                  />
                  <p className="text-text-secondary/60 text-[11px] leading-relaxed">
                    {adaptiveSocFieldCaption(field)}
                  </p>
                </div>
              ))}
            </>
          )}
        </div>
      ))}

      {config.periods.length < 4 && (
        <button
          type="button"
          onClick={() => setConfig((current) => ({
            ...current,
            periods: [...current.periods, { ...DEFAULT_ADAPTIVE_PERIOD, enabled: false }],
          }))}
          className="w-full py-2 border border-dashed border-bg-elevated text-text-secondary rounded-lg text-sm hover:text-text-primary"
        >
          Add Period
        </button>
      )}

      {serverError && <p className="text-red-400 text-xs">{serverError}</p>}
      {loadFailed && (
        <p className="text-amber-300 text-xs">{LOAD_FAILED_NOTE}</p>
      )}
      <button
        type="button"
        onClick={save}
        disabled={saving || !loaded}
        className="w-full py-2 bg-accent/20 text-accent rounded-lg text-sm font-medium hover:bg-accent/30 disabled:opacity-50"
      >
        {saving ? 'Saving...' : feedback === 'saved' ? '✓ Saved' : feedback === 'error' ? 'Check Settings' : 'Save Adaptive Charge'}
      </button>
    </div>
  );
}

/** Charging mode section — select between Standard, Cosy, Agile, or Adaptive charging. */
function CosyChargingSection({
  mode,
  cosyActive,
  onModeChange,
  onAuthoritativeModeChange,
  onModeChangeFailed,
}: {
  mode: ChargeMode;
  cosyActive: boolean;
  onModeChange: (m: ChargeMode) => void;
  onAuthoritativeModeChange: (m: ChargeMode) => void;
  onModeChangeFailed: () => void;
}) {
  const [slots, setSlots] = useState<
    { enabled: boolean; start_hour: number; start_minute: number; end_hour: number; end_minute: number; target_soc: number }[]
  >([]);
  const [saving, setSaving] = useState(false);
  const [saveFeedback, setSaveFeedback] = useState<'saved' | 'error' | null>(null);
  // Automatic Planning writes charge slot 1; a mode that owns the charge
  // schedule overwrites it, so say so as the mode is chosen (issue #437).
  const plannerPlanning = useInverterStore((st) => plannerAutomationOn(st.snapshot));
  const plannerConflict = plannerModeConflict({ charging_mode: mode });
  const [loaded, setLoaded] = useState(false);
  const [loadError, setLoadError] = useState(false);

  const enabled = mode === 'cosy';

  useEffect(() => {
    (async () => {
      try {
        const res = await apiGet<{ ok: boolean; enabled: boolean; slots: typeof slots }>('/api/cosy');
        if (!res.ok) throw new Error('Charging Mode settings request failed');
        if (res.enabled !== (mode === 'cosy')) {
          onAuthoritativeModeChange(res.enabled ? 'cosy' : 'standard');
        }
        const initial = res.slots.length > 0
          ? res.slots
          : Array.from({ length: 3 }, () => ({
              enabled: false, start_hour: 0, start_minute: 0, end_hour: 0, end_minute: 0, target_soc: 100,
            }));
        setSlots(initial);
        setLoaded(true);
      } catch {
        // Do not enable controls with empty fallback slots: applying them would
        // overwrite the user's persisted Cosy schedule.
        setLoadError(true);
      }
    })();
  }, []); // eslint-disable-line react-hooks/exhaustive-deps

  // Latest mode this section has requested via onModeChange. The failure
  // handler below reverts the dropdown, but only to the mode that was
  // persisted before the failing request *if* the user hasn't chosen a
  // newer mode since — otherwise a slow-failing request would clobber
  // the newer selection with a stale pre-change value.
  const lastRequestedModeRef = useRef<ChargeMode | null>(null);
  const revertTargetRef = useRef<ChargeMode | null>(null);

  const handleModeChange = async (newMode: ChargeMode) => {
    // Don't switch until slots have loaded
    if (!loaded || slots.length === 0) return;
    // If a previous request is still in flight, its failure must not
    // revert past this newer selection.
    if (lastRequestedModeRef.current !== null) revertTargetRef.current = null;
    lastRequestedModeRef.current = newMode;
    revertTargetRef.current = mode;
    onModeChange(newMode);
    setSaving(true);
    try {
      await apiPost('/api/charging-mode', { mode: newMode, cosy_slots: slots });
      setSaveFeedback('saved');
    } catch {
      // The dropdown is optimistic, so restore the last persisted mode if the
      // backend rejects or cannot save the change. Otherwise it looks saved
      // until a restart reloads the real setting. Only revert when this is
      // still the user's latest selection — a newer choice has since replaced
      // it and must not be clobbered by the stale pre-change mode.
      if (lastRequestedModeRef.current === newMode && revertTargetRef.current !== null) {
        onModeChangeFailed();
      }
      setSaveFeedback('error');
    }
    setSaving(false);
    setTimeout(() => setSaveFeedback(null), 2000);
  };

  const saveSlots = async () => {
    setSaving(true);
    setSaveFeedback(null);
    try {
      await apiPost('/api/cosy', { enabled, slots });
      setSaveFeedback('saved');
    } catch {
      setSaveFeedback('error');
    }
    setSaving(false);
    setTimeout(() => setSaveFeedback(null), 2000);
  };

  return (
    <section className="space-y-3 border-t border-bg-elevated pt-4">
      <div className="flex flex-col sm:flex-row sm:items-center sm:justify-between gap-2">
        <h2 className="text-text-primary font-semibold text-lg">Charging Mode</h2>
        <div className="flex flex-wrap items-center gap-2">
          <select
          value={mode}
          onChange={(e) => handleModeChange(e.target.value as ChargeMode)}
          disabled={saving || !loaded}
          className="bg-bg-elevated text-text-primary font-mono text-sm rounded-lg px-3 py-1.5 border border-transparent focus:border-accent outline-none cursor-pointer w-full sm:w-auto"
        >
          <option value="standard">Standard</option>
          <option value="cosy">Cosy</option>
          <option value="adaptive">Adaptive Charge</option>
          <optgroup label="Agile">
            <option value="agile">Agile (Full)</option>
            <option value="agile_charge">Agile — Charge Only</option>
            <option value="agile_discharge">Agile — Discharge Only</option>
          </optgroup>
        </select>
          <button
            onClick={async () => {
              setSaving(true);
              try {
                await apiPost('/api/charging-mode', { mode, cosy_slots: slots });
                setSaveFeedback('saved');
              } catch {
                setSaveFeedback('error');
              }
              setSaving(false);
              setTimeout(() => setSaveFeedback(null), 2000);
            }}
            disabled={saving || !loaded}
            className="text-sm font-medium px-4 py-1.5 rounded-lg bg-accent/20 text-accent hover:bg-accent/30 transition disabled:opacity-50"
          >
            {saveFeedback === 'saved' ? '✓' : saveFeedback === 'error' ? '!' : saving ? '...' : 'Apply'}
          </button>
      </div>
      </div>

      {loadError && (
        <p className="text-red-400 text-xs" role="alert">
          Charging Mode settings could not be loaded.
        </p>
      )}

      {(mode === 'cosy' || mode === 'adaptive' || mode === 'agile' || mode === 'agile_charge' || mode === 'agile_discharge') && (
        <div className="rounded-xl border border-yellow-500/30 bg-yellow-500/10 p-2.5 space-y-1">
          <div className="flex items-center gap-1.5">
            <span className="text-[10px] font-bold text-text-primary uppercase tracking-wide">Beta</span>
            <span className="text-[11px] text-text-primary font-medium">App Must Be Kept Running</span>
            <HelpTip label={`${MODE_HELP[mode].name} mode`}>{MODE_HELP[mode].detail}</HelpTip>
          </div>
          <p className="text-[11px] text-text-secondary leading-relaxed">{MODE_HELP[mode].summary}</p>
        </div>
      )}

      {plannerPlanning && plannerConflict && (
        <p role="status" data-testid="control-planner-mode-warning" className="text-amber-300 text-xs">
          Automatic Planning is on. {plannerConflict.message}
        </p>
      )}

      {mode === 'adaptive' && <AdaptiveChargeSection />}

      {mode === 'cosy' && (
        <p className="text-text-secondary/60 text-xs mt-3">
          Force-charges the battery from the grid during these windows. The inverter is locked to Cosy mode while enabled.
        </p>
      )}

      {mode === 'cosy' && (
        <div className="space-y-4">
          {slots.map((slot, i) => {
            const now = new Date();
            const nowMins = now.getHours() * 60 + now.getMinutes();
            const startMins = slot.start_hour * 60 + slot.start_minute;
            const endMins = slot.end_hour * 60 + slot.end_minute;
            const crossesMidnight = endMins < startMins;
            const slotActive = slot.enabled && cosyActive && startMins !== endMins && (
              crossesMidnight
                ? (nowMins >= startMins || nowMins < endMins)
                : (nowMins >= startMins && nowMins < endMins)
            );
            return (
            <div key={i} className={`rounded-xl p-3 space-y-2 border ${slotActive ? 'bg-battery/10 border-battery/30' : 'bg-bg-surface border-transparent'}`}>
              <div className="flex items-center justify-between">
                <div className="flex items-center gap-2">
                  <span className="text-text-primary text-sm font-medium">Slot {i + 1}</span>
                  {slotActive && (
                    <span className="flex items-center gap-1 text-xs text-battery font-semibold">
                      <span className="inline-block w-1.5 h-1.5 rounded-full bg-battery animate-pulse" />
                      Charging
                    </span>
                  )}
                </div>
                <Toggle
                  checked={slot.enabled}
                  onChange={() => {
                    const next = [...slots];
                    next[i] = { ...next[i], enabled: !next[i].enabled };
                    setSlots(next);
                  }}
                  ariaLabel={`Slot ${i + 1}`}
                />
              </div>
              {slot.enabled && (
                <div className="space-y-2">
                  <div className="flex flex-col sm:flex-row items-center gap-4 sm:gap-6">
                    <div className="flex items-center gap-1.5">
                      <span className="text-text-secondary text-sm">Start</span>
                      <TimePicker
                        hour={slot.start_hour}
                        minute={slot.start_minute}
                        onChange={(h, m) => {
                          const next = [...slots];
                          next[i] = { ...next[i], start_hour: h, start_minute: m };
                          setSlots(next);
                        }}
                      />
                    </div>
                    <div className="flex items-center gap-1.5">
                      <span className="text-text-secondary text-sm">End</span>
                      <TimePicker
                        hour={slot.end_hour}
                        minute={slot.end_minute}
                        onChange={(h, m) => {
                          const next = [...slots];
                          next[i] = { ...next[i], end_hour: h, end_minute: m };
                          setSlots(next);
                        }}
                      />
                    </div>
                  </div>
                  <div className="flex items-center gap-2">
                    <span className="text-text-secondary text-xs w-20 shrink-0">Target SOC</span>
                    <input
                      type="range"
                      min={4}
                      max={100}
                      step={1}
                      value={slot.target_soc}
                      onChange={(e) => {
                        const next = [...slots];
                        next[i] = { ...next[i], target_soc: Number(e.target.value) };
                        setSlots(next);
                      }}
                      className="flex-1"
                    />
                    <span className="font-mono text-text-primary text-xs w-8 text-right">{slot.target_soc}%</span>
                  </div>
                </div>
              )}
            </div>
          );
          })}
          <button
            onClick={saveSlots}
            disabled={saving}
            className="w-full py-2 bg-accent/20 text-accent rounded-lg text-sm font-medium hover:bg-accent/30 transition disabled:opacity-50"
          >
            {saving ? 'Saving...' : saveFeedback === 'saved' ? '✓ Saved' : saveFeedback === 'error' ? '✗ Error' : 'Save Slots'}
          </button>
        </div>
      )}

      {(mode === 'agile' || mode === 'agile_charge' || mode === 'agile_discharge') && (
        <AgileControls
          scope={
            mode === 'agile_charge'
              ? 'charge_only'
              : mode === 'agile_discharge'
                ? 'discharge_only'
                : 'full'
          }
        />
      )}
    </section>
  );
}

// Map UK postcode area (first 1-2 letters) to Octopus GSP group letter.
// Based on Distribution Network Operator boundaries and tariff regions.
const POSTCODE_AREA_TO_GSP: Record<string, string> = {
  // GSP A — Eastern England
  CB: 'A', CO: 'A', IP: 'A', NR: 'A', PE: 'A', AL: 'A', CM: 'A', EN: 'A', SG: 'A', SS: 'A', WD: 'A',
  // GSP B — East Midlands
  CV: 'B', DE: 'B', DN: 'B', LE: 'B', LN: 'B', NG: 'B', NN: 'B',
  // GSP C — London
  BR: 'C', CR: 'C', DA: 'C', E: 'C', EC: 'C', HA: 'C', IG: 'C', KT: 'C', N: 'C', NW: 'C',
  RM: 'C', SE: 'C', SM: 'C', SW: 'C', TW: 'C', UB: 'C', W: 'C', WC: 'C',
  // GSP D — North Wales & Merseyside
  CH: 'D',  L: 'D', LL: 'D', WA: 'D',
  // GSP E — West Midlands
  B: 'E', DY: 'E', ST: 'E', TF: 'E', WS: 'E', WV: 'E', WR: 'E',
  // GSP F — North East England
  DH: 'F', DL: 'F', NE: 'F', SR: 'F', TS: 'F',
  // GSP G — North West England
  BB: 'G', BL: 'G', CA: 'G', FY: 'G', LA: 'G', M: 'G', OL: 'G', PR: 'G', SK: 'G', WN: 'G',
  // GSP H — Southern England
  BN: 'H', GU: 'H', PO: 'H', RH: 'H', SO: 'H',
  // GSP J — South East England
  CT: 'J', ME: 'J', TN: 'J',
  // GSP K — South Wales
  CF: 'K', LD: 'K', NP: 'K', SA: 'K',
  // GSP L — South West England
  BA: 'L', BS: 'L', DT: 'L', EX: 'L', PL: 'L', TA: 'L', TQ: 'L', TR: 'L', SN: 'L', SP: 'L', GL: 'L',
  // GSP M — Yorkshire
  BD: 'M', HD: 'M', HG: 'M', HX: 'M', HU: 'M', LS: 'M', WF: 'M', YO: 'M',
  // GSP N — South & Central Scotland
  DD: 'N', DG: 'N', EH: 'N', FK: 'N', G: 'N', KA: 'N', KY: 'N', ML: 'N', TD: 'N',
  // GSP P — North Scotland
  AB: 'P', HS: 'P', IV: 'P', KW: 'P', ZE: 'P',
};

/** Summary bar shown below the price forecast grid. */
function PriceSummary({ prices, decisionForPrice }: {
  prices: { validFrom: Date; validTo: Date; pence: number }[];
  decisionForPrice: (p: number) => 'charge' | 'discharge' | 'nothing';
}) {
  const { snapshot } = useInverterStore();
  // The saved tariffs (issue #485); the legacy single rates only fill in
  // when no tariff has been saved, as on the backend.
  const [tariffs, setTariffs] = useState(() => ({
    importTariff: savedTariff(null, null, 0.285),
    exportTariff: savedTariff(null, null, 0.15),
  }));

  // Load tariff config from backend
  useEffect(() => {
    (async () => {
      try {
        const res = await apiGet<{ ok: boolean; data: Pick<PollSettings, 'import_tariff' | 'export_tariff' | 'import_tariff_config' | 'export_tariff_config'> }>('/api/settings');
        if (res.ok) {
          setTariffs({
            importTariff: savedTariff(res.data.import_tariff_config, res.data.import_tariff, 0.285),
            exportTariff: savedTariff(res.data.export_tariff_config, res.data.export_tariff, 0.15),
          });
        }
      } catch { /* use defaults */ }
    })();
  }, []);

  // Rough daily saving estimate: one battery's throughput spread over the
  // day's 48 half-hours.
  const battKwh = snapshot?.battery_capacity_kwh ?? 5;
  const {
    chargeCount, dischargeCount, idleCount, avgChargePrice, avgDischargePrice,
    minPrice, maxPrice, chargeGainP, dischargeGainP, standardImportP, totalSaving,
  } = agilePriceSummary(prices, decisionForPrice, { ...tariffs, batteryKwh: battKwh, now: new Date() });

  return (
    <div className="bg-bg-surface rounded-lg p-2.5 space-y-1.5">
      <div className="flex items-center gap-3 text-xs text-text-secondary flex-wrap">
        <span className="flex items-center gap-1">
          <span className="inline-block w-2 h-2 rounded-full bg-battery" />
          {chargeCount} charge
        </span>
        <span className="flex items-center gap-1">
          <span className="inline-block w-2 h-2 rounded-full bg-orange-500" />
          {dischargeCount} discharge
        </span>
        <span className="flex items-center gap-1">
          <span className="inline-block w-2 h-2 rounded-full bg-text-secondary/30" />
          {idleCount} hold
        </span>
        <span className="text-text-secondary/50">·</span>
        <span>Min {minPrice.toFixed(3)}p</span>
        <span className="text-text-secondary/50">·</span>
        <span>Max {maxPrice.toFixed(3)}p</span>
      </div>
      {chargeCount > 0 && (
        <div className="text-xs text-text-secondary">
          Avg charge price: <span className="font-mono text-battery">{avgChargePrice.toFixed(3)}p</span>
          {chargeGainP != null && chargeGainP > 0 && (
            <> — Saves <span className="font-mono text-battery">{chargeGainP.toFixed(3)}p</span>/kWh vs Standard Rate</>
          )}
        </div>
      )}
      {dischargeCount > 0 && (
        <div className="text-xs text-text-secondary">
          Avg discharge price: <span className="font-mono text-orange-400">{avgDischargePrice.toFixed(3)}p</span>
          {dischargeGainP != null && dischargeGainP > 0 && (
            <> — Earns <span className="font-mono text-orange-400">{dischargeGainP.toFixed(3)}p</span>/kWh vs Standard Export</>
          )}
        </div>
      )}
      {totalSaving > 0.01 && (
        <div className="text-xs font-medium">
          Estimated daily saving:{' '}
          <span className="font-mono text-battery">£{totalSaving.toFixed(2)}</span>
          {battKwh > 0 && (
            <span className="text-text-secondary"> ({(battKwh).toFixed(1)}kWh battery{standardImportP != null && <>, {standardImportP.toFixed(3)}p import</>})</span>
          )}
        </div>
      )}
    </div>
  );
}

/** Agile Octopus controls — shown when any Agile charging mode is selected. */
function AgileControls({ scope }: { scope: 'full' | 'charge_only' | 'discharge_only' }) {
  const [chargeThreshold, setChargeThreshold] = useState(10);
  const [dischargeThreshold, setDischargeThreshold] = useState(30);
  const [region, setRegion] = useState('A');
  const [postcode, setPostcode] = useState('');
  const [postcodeLookup, setPostcodeLookup] = useState<'idle' | 'loading' | 'found' | 'not_found' | 'error'>('idle');

  const regions = [
    { code: 'A', label: 'Eastern England' },
    { code: 'B', label: 'East Midlands' },
    { code: 'C', label: 'London' },
    { code: 'D', label: 'North Wales & Merseyside' },
    { code: 'E', label: 'West Midlands' },
    { code: 'F', label: 'North East England' },
    { code: 'G', label: 'North West England' },
    { code: 'H', label: 'Southern England' },
    { code: 'J', label: 'South East England' },
    { code: 'K', label: 'South Wales' },
    { code: 'L', label: 'South West England' },
    { code: 'M', label: 'Yorkshire' },
    { code: 'N', label: 'South & Central Scotland' },
    { code: 'P', label: 'North Scotland' },
  ];

  const lookUpPostcode = useCallback(async (pc: string) => {
    const clean = pc.replace(/\s+/g, '').toUpperCase();
    if (clean.length < 3) return;
    setPostcodeLookup('loading');
    try {
      const res = await fetch(`https://api.postcodes.io/postcodes/${encodeURIComponent(clean)}`);
      if (!res.ok) {
        setPostcodeLookup('not_found');
        return;
      }
      const json = await res.json();
      if (json.status !== 200) {
        setPostcodeLookup('not_found');
        return;
      }
      // Extract postcode area (first 1-2 alpha characters)
      const match = clean.match(/^([A-Z]{1,2})/);
      if (!match) {
        setPostcodeLookup('not_found');
        return;
      }
      const area = match[1];
      const gsp = POSTCODE_AREA_TO_GSP[area];
      if (gsp) {
        setRegion(gsp);
        setPostcodeLookup('found');
      } else {
        setPostcodeLookup('not_found');
      }
    } catch {
      setPostcodeLookup('error');
    }
  }, []);

  const debouncedPostcode = useRef<ReturnType<typeof setTimeout> | null>(null);
  const handlePostcodeChange = (value: string) => {
    setPostcode(value);
    if (debouncedPostcode.current) clearTimeout(debouncedPostcode.current);
    if (value.replace(/\s+/g, '').length >= 3) {
      debouncedPostcode.current = setTimeout(() => lookUpPostcode(value), 500);
    } else {
      setPostcodeLookup('idle');
    }
  };

  // Half-hourly price data from Octopus API
  interface PriceSlot {
    validFrom: Date;
    validTo: Date;
    pence: number;
  }

  // Cache prices keyed by date (YYYY-MM-DD) so the display survives API handovers
  const pricesCache = useRef<Record<string, PriceSlot[]>>({});

  const [displaySlots, setDisplaySlots] = useState<PriceSlot[]>([]);
  const [pricesLoading, setPricesLoading] = useState(false);
  const [pricesError, setPricesError] = useState<string | null>(null);

  // Rolling window: return up to 48 upcoming slots from cache
  const computeRollingWindow = useCallback(() => {
    const now = new Date();
    const allCached = Object.values(pricesCache.current)
      .flat()
      .sort((a, b) => a.validFrom.getTime() - b.validFrom.getTime());
    const startIdx = allCached.findIndex(s => s.validTo.getTime() > now.getTime());
    return startIdx >= 0 ? allCached.slice(startIdx, startIdx + 48) : [];
  }, []);

  // Fetch prices from Octopus API (covering today onwards), cache by date so
  // the display survives the API's next-day handover, and re-fetch every 5
  // minutes to pick up newly published prices. The fetch logic lives inside
  // the effect (rather than a useCallback) so the react-hooks linter doesn't
  // trace the synchronous setState calls as cascading-render triggers.
  useEffect(() => {
    let cancelled = false;

    const load = async () => {
      setPricesLoading(true);
      setPricesError(null);
      try {
        const now = new Date();
        const todayStr = now.toISOString().slice(0, 10); // YYYY-MM-DD

        const url = agileRatesUrl(region, todayStr);
        const res = await fetch(url);
        if (!res.ok) {
          if (!cancelled) setPricesError(`API returned ${res.status}`);
          return;
        }
        const json = await res.json();
        const slots: PriceSlot[] = (json.results || []).map((r: { valid_from: string; valid_to: string; value_inc_vat: number }) => ({
          validFrom: new Date(r.valid_from),
          validTo: new Date(r.valid_to),
          pence: r.value_inc_vat,
        }));

        // Update cache by date
        const newCache = { ...pricesCache.current };
        for (const slot of slots) {
          const key = slot.validFrom.toISOString().slice(0, 10);
          if (!newCache[key]) newCache[key] = [];
          // Deduplicate by slot start time
          if (!newCache[key].some(s => s.validFrom.getTime() === slot.validFrom.getTime())) {
            newCache[key].push(slot);
          }
        }
        // Prune cache: keep only today, yesterday (just fetched), and tomorrow
        const yesterday = new Date(now.getTime() - 86400000);
        const keepKeys = [
          yesterday.toISOString().slice(0, 10),
          todayStr,
          new Date(now.getTime() + 86400000).toISOString().slice(0, 10),
        ];
        for (const key of Object.keys(newCache)) {
          if (!keepKeys.includes(key)) delete newCache[key];
        }
        pricesCache.current = newCache;

        if (!cancelled) setDisplaySlots(computeRollingWindow());
      } catch (e) {
        if (!cancelled) setPricesError((e as Error).message);
      } finally {
        if (!cancelled) setPricesLoading(false);
      }
    };

    load();
    const interval = setInterval(load, 5 * 60 * 1000); // every 5 minutes
    return () => { cancelled = true; clearInterval(interval); };
  }, [region, computeRollingWindow]);

  // Recompute rolling window every 30 seconds (for the "now" indicator)
  useEffect(() => {
    const tick = setInterval(() => setDisplaySlots(computeRollingWindow()), 30000);
    return () => clearInterval(tick);
  }, [computeRollingWindow]);

  const [saving, setSaving] = useState(false);
  // True once the saved configuration has loaded. A failed load keeps Save off: saving
  // earlier would post the defaults over what the user configured.
  const [loaded, setLoaded] = useState(false);
  const [loadFailed, setLoadFailed] = useState(false);
  const [saveFeedback, setSaveFeedback] = useState<'saved' | 'error' | null>(null);

  // Load config from backend on mount
  useEffect(() => {
    (async () => {
      try {
        const res = await apiGet<{ ok: boolean; enabled: boolean; region: string; charge_threshold: number; discharge_threshold: number }>('/api/agile');
        // Only a response that really carries the saved values counts: a partial
        // one would leave the form undefined and Save would post that.
        if (
          res.ok
          && typeof res.region === 'string'
          && typeof res.charge_threshold === 'number'
          && typeof res.discharge_threshold === 'number'
        ) {
          setRegion(res.region);
          setChargeThreshold(res.charge_threshold);
          setDischargeThreshold(res.discharge_threshold);
          setLoaded(true);
        } else {
          setLoadFailed(true);
        }
      } catch {
        setLoadFailed(true);
      }
    })();
  }, []);

  // Determine charge/discharge decision for a given price
  const decisionForPrice = (pence: number): 'charge' | 'discharge' | 'nothing' => {
    if (pence <= chargeThreshold) return 'charge';
    if (pence >= dischargeThreshold) return 'discharge';
    return 'nothing';
  };

  const saveConfig = async () => {
    // Enforce a 5p minimum gap between charge and discharge thresholds.
    // An inverted or overlapping pair (e.g. charge at 30p, discharge
    // at 25p) means the inverter would never charge — the price is
    // always >= the discharge threshold so the slot would always be
    // discharge-shaped, and vice versa. Clamp on save rather than
    // rejecting so the user can still adjust one slider at a time.
    const MIN_GAP = 5;
    let safeDischarge = dischargeThreshold;
    if (safeDischarge - chargeThreshold < MIN_GAP) {
      safeDischarge = chargeThreshold + MIN_GAP;
      setDischargeThreshold(safeDischarge);
    }
    setSaving(true);
    setSaveFeedback(null);
    try {
      // Threshold-only PATCH: no `scope`, no `enabled`. The backend treats
      // absent scope/enabled as "don't touch the mode" (see set_agile's
      // partial-update logic), so adjusting a slider can't silently flip
      // the user out of Standard or back into Agile. Previously this
      // POSTed `enabled: true`, which the backend interpreted as a
      // legacy mode toggle and flipped scope back to Full even when the
      // user was saving from the Standard page.
      await apiPost('/api/agile', {
        region,
        charge_threshold: chargeThreshold,
        discharge_threshold: safeDischarge,
      });
      setSaveFeedback('saved');
    } catch {
      setSaveFeedback('error');
    }
    setSaving(false);
    setTimeout(() => setSaveFeedback(null), 2000);
  };

  return (
    <div className="space-y-4 mt-3">
      <p className="text-text-secondary/60 text-xs">
        Charges when Agile prices are low and discharges when they are high.{' '}
        <HelpTip label="Agile mode">
          Automatically charges when Agile prices are low and discharges when prices are high.
          Prices are fetched from the public Octopus Energy API — no account needed.
        </HelpTip>
      </p>

      {/* Postcode lookup */}
      <div className="space-y-1.5">
        <div className="flex items-center justify-between">
          <span className="text-text-secondary text-sm">Postcode</span>
          {postcodeLookup === 'found' && (
            <span className="text-xs text-green-400">Region set to {region}</span>
          )}
          {postcodeLookup === 'loading' && (
            <span className="text-xs text-text-secondary flex items-center gap-1">
              <span className="inline-block w-3 h-3 border-2 border-current border-t-transparent rounded-full animate-spin" />
              Looking up…
            </span>
          )}
          {postcodeLookup === 'not_found' && (
            <span className="text-xs text-amber-400">Could Not Determine Region</span>
          )}
          {postcodeLookup === 'error' && (
            <span className="text-xs text-red-400">Lookup Failed</span>
          )}
        </div>
        <div className="flex gap-2">
          <input
            type="text"
            placeholder="e.g. SW1A 1AA"
            value={postcode}
            onChange={(e) => handlePostcodeChange(e.target.value)}
            className="flex-1 bg-bg-elevated text-text-primary font-mono text-sm rounded-lg px-3 py-2 border border-transparent focus:border-accent outline-none"
          />
        </div>
        <p className="text-text-secondary text-xs">
          Enter your postcode to auto-detect your Octopus region. Powered by postcodes.io.
        </p>
      </div>

      {/* Region selector */}
      <div className="space-y-1.5">
        <div className="flex items-center justify-between">
          <span className="text-text-secondary text-sm">Region</span>
          <span className="font-mono text-text-primary text-xs">{region}</span>
        </div>
        <select
          value={region}
          onChange={(e) => setRegion(e.target.value)}
          className="w-full bg-bg-elevated text-text-primary font-mono text-sm rounded-lg px-3 py-2 border border-transparent focus:border-accent outline-none cursor-pointer"
        >
          {regions.map((r) => (
            <option key={r.code} value={r.code}>{r.label}</option>
          ))}
        </select>
      </div>

      {/* Charge threshold — hidden in Discharge Only mode (user's charge
          schedule owns charging). Always rendered in Full and Charge
          Only modes. The hidden threshold's value is preserved in
          state so flipping back to Full restores it. */}
      {scope !== 'discharge_only' && (
      <div className="space-y-1">
        <div className="flex items-center justify-between">
          <span className="text-text-secondary text-sm">Charge When Below</span>
          <span className="font-mono text-text-primary text-sm">{chargeThreshold}p/kWh</span>
        </div>
        <input
          type="range"
          min={0}
          max={50}
          step={0.5}
          value={chargeThreshold}
          onChange={(e) => setChargeThreshold(Number(e.target.value))}
          className="w-full"
        />
        <p className="text-text-secondary text-xs">
          Charge the battery from the grid during any contiguous run of cheap half-hour slots at or below this price. Eco mode.
        </p>
      </div>
      )}
      {scope === 'discharge_only' && (
        // Hint that the threshold is set but hidden because this mode
        // ignores it. Prevents the user thinking their setting has been
        // wiped when they switch modes.
        <div className="text-[11px] text-text-secondary/80 italic px-1">
          Charge threshold: {chargeThreshold}p/kWh (set, hidden because Discharge Only mode ignores charging).
        </div>
      )}

      {/* Discharge threshold — hidden in Charge Only mode (user's
          discharge schedule owns discharging). Always rendered in Full
          and Discharge Only modes. */}
      {scope !== 'charge_only' && (
      <div className="space-y-1">
        <div className="flex items-center justify-between">
          <span className="text-text-secondary text-sm">Discharge When Above</span>
          <span className="font-mono text-text-primary text-sm">{dischargeThreshold}p/kWh</span>
        </div>
        <input
          type="range"
          min={5}
          max={100}
          step={0.5}
          value={dischargeThreshold}
          onChange={(e) => setDischargeThreshold(Number(e.target.value))}
          className="w-full"
        />
        <p className="text-text-secondary text-xs">
          Discharge the battery to the grid at full power during any contiguous run of expensive half-hour slots at or above this price. Export mode.
        </p>
      </div>
      )}
      {scope === 'charge_only' && (
        <div className="text-[11px] text-text-secondary/80 italic px-1">
          Discharge threshold: {dischargeThreshold}p/kWh (set, hidden because Charge Only mode ignores discharging).
        </div>
      )}

      {/* Price forecast — 12 columns × 4 rows, no scroll */}
      <div className="space-y-2">
        <div className="flex items-center justify-between">
          <span className="text-text-secondary text-sm">Price Forecast</span>
          {pricesLoading && (
            <span className="text-xs text-text-secondary flex items-center gap-1">
              <span className="inline-block w-3 h-3 border-2 border-current border-t-transparent rounded-full animate-spin" />
              Loading…
            </span>
          )}
          {pricesError && (
            <span className="text-xs text-red-400">{pricesError}</span>
          )}
        </div>

        {displaySlots.length === 0 && !pricesLoading && (
          <p className="text-text-secondary text-xs py-2">No price data available.</p>
        )}

        {displaySlots.length > 0 && (
          <>
            <div className="bg-bg-surface rounded-lg p-2 space-y-0.5">
              {/* 4 rows × 12 columns = up to 48 half-hour slots */}
              {Array.from({ length: 4 }, (_, row) => (
                <div key={row} className="grid grid-cols-12 gap-0.5">
                  {Array.from({ length: 12 }, (_, col) => {
                    const idx = row * 12 + col;
                    const slot = displaySlots[idx];
                    if (!slot) return <div key={col} />;
                    const decision = decisionForPrice(slot.pence);
                    const now = new Date();
                    const isPast = slot.validTo <= now;
                    const isNow = slot.validFrom <= now && slot.validTo > now;
                    const mins = String(slot.validFrom.getMinutes()).padStart(2, '0');
                    let barColor = 'bg-bg-elevated';
                    if (!isPast) {
                      if (decision === 'charge') barColor = 'bg-battery';
                      else if (decision === 'discharge') barColor = 'bg-orange-500';
                      else barColor = 'bg-text-secondary/30';
                    }
                    return (
                      <div
                        key={col}
                        className={`flex flex-col items-center rounded-sm py-0.5 ${barColor} ${isNow ? 'border-2 border-red-500 animate-pulse' : ''} ${isPast ? 'opacity-30' : ''}`}
                        title={`${slot.validFrom.toLocaleTimeString()} - ${slot.validTo.toLocaleTimeString()}: ${slot.pence.toFixed(3)}p — ${isPast ? 'past' : decision}`}
                      >
                        <span className="text-[9px] leading-none font-mono">{slot.pence.toFixed(3)}</span>
                        <span className="text-[7px] leading-none text-text-secondary mt-px">:{mins}</span>
                      </div>
                    );
                  })}
                </div>
              ))}
            </div>

            {/* Summary bar */}
            <PriceSummary prices={displaySlots} decisionForPrice={decisionForPrice} />
          </>
        )}

        {/* Legend */}
        <div className="flex gap-3 text-[10px] text-text-secondary">
          <span className="flex items-center gap-1">
            <span className="inline-block w-2.5 h-2.5 rounded-sm bg-battery" />
            Charge
          </span>
          <span className="flex items-center gap-1">
            <span className="inline-block w-2.5 h-2.5 rounded-sm bg-text-secondary/30" />
            Hold
          </span>
          <span className="flex items-center gap-1">
            <span className="inline-block w-2.5 h-2.5 rounded-sm bg-orange-500" />
            Discharge
          </span>
          <span className="flex items-center gap-1">
            <span className="inline-block w-2.5 h-2.5 rounded-sm opacity-30 bg-bg-elevated" />
            Past
          </span>
        </div>
      </div>

      {loadFailed && (
        <p className="text-amber-300 text-xs">{LOAD_FAILED_NOTE}</p>
      )}
      <button
        onClick={saveConfig}
        disabled={saving || !loaded}
        className="w-full py-2 bg-accent/20 text-accent rounded-lg text-sm font-medium hover:bg-accent/30 transition disabled:opacity-50"
      >
        {saving ? 'Saving...' : saveFeedback === 'saved' ? '✓ Saved' : saveFeedback === 'error' ? '✗ Error' : 'Save'}
      </button>
    </div>
  );
}

/** Reboot inverter button — developer mode only. */
function RebootInverterSection() {
  const [saving, setSaving] = useState(false);
  const [feedback, setFeedback] = useState<'saved' | 'error' | null>(null);

  const handleReboot = async () => {
    if (!confirm('⚠️  REBOOT INVERTER\n\nThis will restart the inverter immediately. The connection will drop for 1-2 minutes.\n\nContinue?')) return;
    setSaving(true);
    setFeedback(null);
    try {
      await apiPost('/api/control/reboot');
      setFeedback('saved');
    } catch {
      setFeedback('error');
    }
    setSaving(false);
    setTimeout(() => setFeedback(null), 3000);
  };

  return (
    <div className="space-y-3">
      <h3 className="text-text-primary font-medium text-base">Inverter Reboot</h3>
      <div className="bg-red-900/20 border border-red-700/30 rounded-xl p-3 space-y-2">
        <p className="text-text-primary text-xs font-medium">⚠️  DANGER</p>
        <p className="text-text-secondary text-xs">
          This immediately reboots the inverter. The connection will drop and
          the inverter will be offline for 1-2 minutes while it restarts.
        </p>
        <button
          onClick={handleReboot}
          disabled={saving}
          className="w-full py-2 bg-red-500/20 text-text-primary rounded-lg text-xs font-medium hover:bg-red-500/30 transition disabled:opacity-40 border border-red-500/30"
        >
          {saving ? 'Sending...' : feedback === 'saved' ? '✓ Sent' : feedback === 'error' ? '✗ Error' : 'Reboot Inverter'}
        </button>
      </div>
    </div>
  );
}

// Type for the load limiter config from the API.
interface LoadLimiterConfig {
  enabled: boolean;
  threshold_w: number;
  trigger_delay_minutes: number;
  start_hour: number;
  start_minute: number;
  end_hour: number;
  end_minute: number;
}

interface DischargeFloorConfig {
  enabled: boolean;
  floor_soc: number;
}

/**
 * Developer-only experiment for the AC-coupled / no-Timed-Discharge case.
 * During an inverter Discharge Schedule window the backend raises HR110 to
 * this value, then restores the ordinary Minimum SOC when the window ends.
 */
function DischargeFloorSection({ refreshKey = 0 }: { refreshKey?: number }) {
  const [enabled, setEnabled] = useState(false);
  const [floorSoc, setFloorSoc] = useState(50);
  const [saving, setSaving] = useState(false);
  // True once the saved configuration has loaded. A failed load keeps Save off: saving
  // earlier would post the defaults over what the user configured.
  const [loaded, setLoaded] = useState(false);
  const [loadFailed, setLoadFailed] = useState(false);
  const [saveFeedback, setSaveFeedback] = useState<'saved' | 'error' | null>(null);

  useEffect(() => {
    (async () => {
      try {
        const res = await apiGet<{ ok: boolean; data: { config: DischargeFloorConfig } }>('/api/discharge-floor');
        if (res.ok) {
          setEnabled(res.data.config.enabled);
          setFloorSoc(res.data.config.floor_soc);
          setLoaded(true);
        } else {
          setLoadFailed(true);
        }
      } catch {
        setLoadFailed(true);
      }
    })();
  }, [refreshKey]);

  const handleSave = async () => {
    setSaving(true);
    setSaveFeedback(null);
    try {
      await apiPost('/api/discharge-floor', { enabled, floor_soc: floorSoc });
      setSaveFeedback('saved');
    } catch {
      setSaveFeedback('error');
    }
    setSaving(false);
    setTimeout(() => setSaveFeedback(null), 2000);
  };

  return (
    <div className="space-y-3">
      <h2 className="text-text-primary font-semibold text-lg">Discharge Schedule Minimum SOC</h2>
      <div className="rounded-xl border border-amber-500/30 bg-amber-500/10 p-3 text-xs text-text-primary">
        Raises the reserve during Discharge Schedule windows, then restores it.{' '}
        <HelpTip label="Discharge Schedule Minimum SOC">
          While an inverter Discharge Schedule window is active, HEM temporarily raises the
          inverter&apos;s Minimum SOC reserve. The normal reserve is restored when the window
          ends. This does not change battery mode.
        </HelpTip>
      </div>
      <div className="bg-bg-surface rounded-xl p-4 space-y-4">
        <div className="flex items-center justify-between gap-3">
          <div>
            <span className="text-text-secondary text-sm">
              Hold Minimum SOC During Schedule
            </span>
            <p className="text-text-secondary/60 text-xs">Uses the inverter&apos;s configured discharge-slot times.</p>
          </div>
          <Toggle
            checked={enabled}
            onChange={setEnabled}
            ariaLabel="Hold Minimum SOC During Schedule"
          />
        </div>
        <div className="flex items-center gap-3">
          <label htmlFor="discharge-floor-soc" className="text-text-secondary text-sm whitespace-nowrap">
            Floor: <span className="font-mono text-text-primary">{floorSoc}%</span>
          </label>
          <input
            id="discharge-floor-soc"
            type="range"
            min={4}
            max={100}
            step={1}
            value={floorSoc}
            onChange={(event) => setFloorSoc(Number(event.target.value))}
            className="flex-1"
          />
        </div>
        {loadFailed && (
          <p className="text-amber-300 text-xs">{LOAD_FAILED_NOTE}</p>
        )}
        <button
          onClick={handleSave}
          disabled={saving || !loaded}
          className="w-full px-3 py-1.5 bg-accent/20 text-accent rounded-lg text-xs font-medium hover:bg-accent/30 transition disabled:opacity-50"
        >
          {saving ? '...' : saveFeedback === 'saved' ? '✓ Saved' : saveFeedback === 'error' ? '✗ Error' : 'Save'}
        </button>
      </div>
    </div>
  );
}

/**
 * Load Discharge Limiter — developer mode only.
 *
 * Monitors home power consumption. When it exceeds a user-defined threshold
 * for a sustained period within an activation window, pauses battery
 * discharge (Eco Paused). When the load drops below the threshold for the
 * same period, restores Eco mode. Only operates when the battery is in Eco
 * mode and no other automated feature (auto-winter, Cosy, Agile) is active.
 */
function LoadLimiterSection({ refreshKey = 0 }: { refreshKey?: number }) {
  const { snapshot } = useInverterStore();
  const [enabled, setEnabled] = useState(false);
  const [thresholdW, setThresholdW] = useState(3000);
  const [triggerDelay, setTriggerDelay] = useState(5);
  const [startHour, setStartHour] = useState(0);
  const [startMinute, setStartMinute] = useState(0);
  const [endHour, setEndHour] = useState(0);
  const [endMinute, setEndMinute] = useState(0);
  const [saving, setSaving] = useState(false);
  // True once the saved configuration has loaded. A failed load keeps Save off: saving
  // earlier would post the defaults over what the user configured.
  const [loaded, setLoaded] = useState(false);
  const [loadFailed, setLoadFailed] = useState(false);
  const [saveFeedback, setSaveFeedback] = useState<'saved' | 'error' | null>(null);
  // What the immediate release returned when the toggle was switched off:
  // "discharge resumed", or which other owner keeps it paused (R4, #529).
  const [releaseMessage, setReleaseMessage] = useState<string | null>(null);

  useEffect(() => {
    (async () => {
      try {
        const res = await apiGet<{ ok: boolean; data: { config: LoadLimiterConfig } }>('/api/load-limiter');
        if (res.ok) {
          const cfg = res.data.config;
          setEnabled(cfg.enabled);
          setThresholdW(cfg.threshold_w);
          setTriggerDelay(cfg.trigger_delay_minutes);
          setStartHour(cfg.start_hour);
          setStartMinute(cfg.start_minute);
          setEndHour(cfg.end_hour);
          setEndMinute(cfg.end_minute);
          setLoaded(true);
        } else {
          setLoadFailed(true);
        }
      } catch {
        setLoadFailed(true);
      }
    })();
  }, [refreshKey]);

  const draftConfig = (next: boolean) => ({
    enabled: next,
    threshold_w: thresholdW,
    trigger_delay_minutes: triggerDelay,
    start_hour: startHour,
    start_minute: startMinute,
    end_hour: endHour,
    end_minute: endMinute,
  });

  // The toggle saves itself in both directions (#529 review). Off is the
  // safety release and posts only `enabled`, so it never waits on the form;
  // on saves the form, whose fields are hidden (and so unchanged) while off.
  const handleToggle = async (next: boolean) => {
    setEnabled(next);
    setReleaseMessage(null);
    if (!loaded) return;
    setSaving(true);
    setSaveFeedback(null);
    try {
      const response = await apiPost<{ ok: boolean; message?: string }>(
        '/api/load-limiter',
        next ? draftConfig(true) : { enabled: false },
      );
      if (!next) {
        setReleaseMessage(response?.message ?? 'Load limiter disabled; discharge resumed');
      }
      setSaveFeedback('saved');
    } catch (error) {
      setEnabled(!next);
      setSaveFeedback('error');
      setReleaseMessage(
        error instanceof Error
          ? error.message
          : `Could not ${next ? 'enable' : 'disable'} the Load Discharge Limiter.`,
      );
    }
    setSaving(false);
    setTimeout(() => setSaveFeedback(null), 2000);
  };

  const handleSave = async () => {
    setSaving(true);
    setSaveFeedback(null);
    setReleaseMessage(null);
    try {
      await apiPost('/api/load-limiter', draftConfig(enabled));
      setSaveFeedback('saved');
    } catch {
      setSaveFeedback('error');
    }
    setSaving(false);
    setTimeout(() => setSaveFeedback(null), 2000);
  };

  // The limiter operates in Eco and EcoPaused. EcoPaused is the mode the
  // limiter itself sets (HR 110 = 100%) when it pauses discharge, so the
  // GUI must keep showing the live state once the mode has flipped —
  // issue #158: previously gated on `mode === 'eco'`, the moment the
  // limiter did its job the GUI flipped back to "Idle" even though
  // `load_limiter_active` was still true.
  const mode = snapshot?.battery_mode;
  const isLimiterOperating = mode === 'eco' || mode === 'eco_paused';
  const homePower = snapshot?.home_power ?? 0;
  const loadLimiterActive = snapshot?.load_limiter_active ?? false;
  const nativeLoadPause = (snapshot?.native_pause_owners ?? []).includes('load_limiter');

  // Derive human-readable state. The primary signal is `load_limiter_active`:
  // while the limiter is in its Paused/PausedFromRestart state, the GUI
  // reflects that. The `enabled && isLimiterOperating` gate is only
  // consulted for the "Monitoring…" state, which means the limiter is
  // armed and watching for the next threshold crossing. On a native-pause
  // model the battery stays in Eco, so the native owner names the pause.
  let stateLabel = 'Idle';
  if (loadLimiterActive) {
    const belowThreshold = homePower <= thresholdW;
    stateLabel = belowThreshold ? 'Recovering…' : nativeLoadPause ? 'Paused (Native)' : 'Paused';
  } else if (enabled && isLimiterOperating && homePower > thresholdW && homePower !== 0) {
    stateLabel = 'Monitoring…';
  }

  return (
    <div className="space-y-3">
      <HeadingWithHelp
        as="h2"
        className="text-text-primary font-semibold text-lg"
        title="Load Discharge Limiter"
        help="Runs in this app, so keep it running. It monitors home power over Modbus and pauses battery discharge when the load is high, so the app must stay running for it to work."
      />

      {/* Only warn when the mode is something the limiter can't run in
          (Timed, Export). When the limiter is the reason we're in EcoPaused,
          hide the banner — "load limiter only operates in Eco (current:
          eco paused)" is misleading while the limiter is actively holding
          the battery in pause. */}
      {enabled && snapshot != null && mode !== 'eco' && mode !== 'eco_paused' && (
        <div className="rounded-xl border border-yellow-500/30 bg-yellow-500/10 p-2.5 text-xs text-text-primary">
          Load limiter only operates in <strong>Eco</strong> mode (current:{' '}
          {snapshot.battery_mode.replace('_', ' ')})
        </div>
      )}

      {/* Master toggle */}
      <div className="bg-bg-surface rounded-xl p-4 space-y-4">
        <div className="flex items-center justify-between">
          <div>
            <span className="text-text-primary text-sm font-medium">Enable</span>
            <p className="text-text-secondary text-xs mt-0.5">
              Automatically pause battery discharge when home load is high
            </p>
          </div>
          <Toggle
            checked={enabled}
            onChange={handleToggle}
            ariaLabel="Enable Load Discharge Limiter"
          />
        </div>

        {enabled && (
          <>
            {/* Status indicator */}
            {snapshot != null && (
              <div className="flex items-center justify-between text-xs">
                <span className="text-text-secondary">State</span>
                <span className={`font-mono font-medium ${loadLimiterActive ? 'text-amber-400' : 'text-accent'}`}>
                  {stateLabel}
                </span>
              </div>
            )}
            {snapshot != null && (
              <div className="flex items-center justify-between text-xs">
                <span className="text-text-secondary">Home Power</span>
                <span className="font-mono text-text-primary">
                  {homePower >= 1000 ? (homePower / 1000).toFixed(1) : homePower}{' '}
                  {homePower >= 1000 ? 'kW' : 'W'}
                  <span className="text-text-secondary/50 ml-1">/ {thresholdW >= 1000 ? (thresholdW / 1000).toFixed(1) : thresholdW}{thresholdW >= 1000 ? 'kW' : 'W'}</span>
                </span>
              </div>
            )}

            {/* Load threshold */}
            <div className="space-y-1">
              <div className="flex items-center justify-between">
                <span className="text-text-secondary text-sm">Load Threshold</span>
                <span className="font-mono text-text-primary text-sm">
                  {thresholdW >= 1000 ? (thresholdW / 1000).toFixed(1) : thresholdW}
                  {thresholdW >= 1000 ? ' kW' : ' W'}
                </span>
              </div>
              <input
                type="range"
                min={500}
                max={15000}
                step={100}
                value={thresholdW}
                onChange={(e) => setThresholdW(Number(e.target.value))}
                className="w-full"
              />
              <p className="text-text-secondary text-xs">
                Pause discharge when home power stays above this for the trigger delay
              </p>
            </div>

            {/* Trigger delay */}
            <div className="space-y-1">
              <div className="flex items-center justify-between">
                <span className="text-text-secondary text-sm">Pause / Recovery Delay</span>
                <span className="font-mono text-text-primary text-sm">{triggerDelay} min</span>
              </div>
              <input
                type="range"
                min={1}
                max={60}
                step={1}
                value={triggerDelay}
                onChange={(e) => setTriggerDelay(Number(e.target.value))}
                className="w-full"
              />
              <p className="text-text-secondary text-xs">
                Pauses discharge after load stays above the threshold; resumes discharge after it stays at or below the threshold for this long
              </p>
            </div>

            {/* Activation window */}
            <div className="space-y-1.5">
              <span className="text-text-secondary text-sm">Activation Window</span>
              <p className="text-text-secondary text-xs">
                00:00 to 00:00 means always active
              </p>
              <div className="flex flex-col sm:flex-row items-center gap-4 sm:gap-6">
                <div className="flex items-center gap-1.5">
                  <span className="text-text-secondary text-sm shrink-0">Start</span>
                  <TimePicker
                    hour={startHour}
                    minute={startMinute}
                    onChange={(h, m) => { setStartHour(h); setStartMinute(m); }}
                  />
                </div>
                <div className="flex items-center gap-1.5">
                  <span className="text-text-secondary text-sm shrink-0">End</span>
                  <TimePicker
                    hour={endHour}
                    minute={endMinute}
                    onChange={(h, m) => { setEndHour(h); setEndMinute(m); }}
                  />
                </div>
              </div>
            </div>
          </>
        )}

        {loadFailed && (
          <p className="text-amber-300 text-xs">{LOAD_FAILED_NOTE}</p>
        )}
        {releaseMessage && (
          <p className="text-text-secondary text-xs" role="status">{releaseMessage}</p>
        )}
        <button
          onClick={handleSave}
          disabled={saving || !loaded}
          className="w-full py-2 bg-accent/20 text-accent rounded-lg text-sm font-medium hover:bg-accent/30 transition disabled:opacity-50"
        >
          {saving ? 'Saving...' : saveFeedback === 'saved' ? '✓ Saved' : saveFeedback === 'error' ? '✗ Error' : 'Save'}
        </button>
      </div>
    </div>
  );
}

interface TemperatureLimiterConfig {
  enabled: boolean;
  high_threshold: number;
  recovery_threshold: number;
  confirmation_readings: number;
}

function TemperatureLimiterSection({ refreshKey = 0 }: { refreshKey?: number }) {
  const { snapshot } = useInverterStore();
  const [enabled, setEnabled] = useState(false);
  const [highThreshold, setHighThreshold] = useState(60);
  const [recoveryThreshold, setRecoveryThreshold] = useState(55);
  const [confirmations, setConfirmations] = useState(3);
  const [saving, setSaving] = useState(false);
  // True once the saved configuration has loaded. A failed load keeps Save off: saving
  // earlier would post the defaults over what the user configured.
  const [loaded, setLoaded] = useState(false);
  const [loadFailed, setLoadFailed] = useState(false);
  const [feedback, setFeedback] = useState<'saved' | 'error' | null>(null);

  useEffect(() => {
    (async () => {
      try {
        const response = await apiGet<{
          ok: boolean;
          data: { config: TemperatureLimiterConfig };
        }>('/api/temperature-limiter');
        if (response.ok && response.data?.config) {
          const config = response.data.config;
          setEnabled(config.enabled);
          setHighThreshold(config.high_threshold);
          setRecoveryThreshold(config.recovery_threshold);
          setConfirmations(config.confirmation_readings);
          setLoaded(true);
        } else {
          setLoadFailed(true);
        }
      } catch {
        setLoadFailed(true);
      }
    })();
  }, [refreshKey]);

  const handleSave = async () => {
    setSaving(true);
    setFeedback(null);
    try {
      await apiPost('/api/temperature-limiter', {
        enabled,
        high_threshold: highThreshold,
        recovery_threshold: recoveryThreshold,
        confirmation_readings: confirmations,
      });
      setFeedback('saved');
    } catch {
      setFeedback('error');
    }
    setSaving(false);
    setTimeout(() => setFeedback(null), 2000);
  };

  const temperature = snapshot?.inverter_temperature;
  const active = snapshot?.temperature_limiter_active ?? false;
  const stateLabel = active
    ? (temperature != null && temperature <= recoveryThreshold ? 'Cooling…' : 'Paused')
    : enabled && temperature != null && temperature >= highThreshold ? 'Monitoring…' : 'Idle';

  return (
    <div className="space-y-3">
      <h2 className="text-text-primary font-semibold text-lg">Inverter Temperature Limiter</h2>
      <div className="bg-bg-surface rounded-xl p-4 space-y-4">
        <div className="flex items-center justify-between">
          <div>
            <span className="text-text-primary text-sm font-medium">Enable</span>
            <p className="text-text-secondary text-xs mt-0.5">
              Pause battery discharge when the inverter gets too hot
            </p>
          </div>
          <Toggle checked={enabled} onChange={setEnabled} ariaLabel="Enable Inverter Temperature Limiter" />
        </div>

        {enabled && (
          <>
            {temperature != null && Number.isFinite(temperature) && (
              <div className="flex items-center justify-between text-xs">
                <span className="text-text-secondary">State</span>
                <span className={`font-mono font-medium ${active ? 'text-amber-400' : 'text-accent'}`}>
                  {stateLabel} · {temperature.toFixed(1)}°C
                </span>
              </div>
            )}

            <div className="space-y-1">
              <div className="flex items-center justify-between">
                <span className="text-text-secondary text-sm">Pause Threshold</span>
                <span className="font-mono text-text-primary text-sm">{highThreshold}°C</span>
              </div>
              <input
                type="range"
                min={30}
                max={90}
                step={1}
                value={highThreshold}
                onChange={(event) => {
                  const value = Number(event.target.value);
                  setHighThreshold(value);
                  setRecoveryThreshold((current) => Math.min(current, value - 1));
                }}
                className="w-full"
              />
              <p className="text-text-secondary text-xs">
                Pause discharge after this temperature is confirmed
              </p>
            </div>

            <div className="space-y-1">
              <div className="flex items-center justify-between">
                <span className="text-text-secondary text-sm">Recovery Threshold</span>
                <span className="font-mono text-text-primary text-sm">{recoveryThreshold}°C</span>
              </div>
              <input
                type="range"
                min={20}
                max={Math.max(20, highThreshold - 1)}
                step={1}
                value={recoveryThreshold}
                onChange={(event) => setRecoveryThreshold(Number(event.target.value))}
                className="w-full"
              />
              <p className="text-text-secondary text-xs">
                Restore normal Eco only after cooling to this temperature
              </p>
            </div>

            <div className="space-y-1">
              <div className="flex items-center justify-between">
                <span className="text-text-secondary text-sm">Confirmation Readings</span>
                <span className="font-mono text-text-primary text-sm">{confirmations}</span>
              </div>
              <input
                type="range"
                min={1}
                max={30}
                step={1}
                value={confirmations}
                onChange={(event) => setConfirmations(Number(event.target.value))}
                className="w-full"
              />
              <p className="text-text-secondary text-xs">
                Consecutive readings required before pausing or recovering
              </p>
            </div>

            <div className="text-xs bg-yellow-900/30 text-text-primary px-3 py-2 rounded-lg">
              Thermal protection overrides every discharge mode. Timed or forced discharge is cancelled when hot; recovery always returns the battery to normal Eco.
            </div>
          </>
        )}

        {loadFailed && (
          <p className="text-amber-300 text-xs">{LOAD_FAILED_NOTE}</p>
        )}
        <button
          type="button"
          onClick={handleSave}
          disabled={saving || !loaded || recoveryThreshold >= highThreshold}
          className="w-full py-2 bg-accent/20 text-accent rounded-lg text-sm font-medium hover:bg-accent/30 transition disabled:opacity-50"
        >
          {saving ? 'Saving...' : feedback === 'saved' ? '✓ Saved' : feedback === 'error' ? '✗ Error' : 'Save'}
        </button>
      </div>
    </div>
  );
}

export default function ControlPage() {
  const {
    snapshot,
    developerMode,
    connectionState,
    connectedHost,
    // CODE_REVIEW.md follow-up item 5: the battery-mode action banners and
    // the Timed Export arm-failure flag live in the store so they survive
    // navigating away from the Control tab and back while the write batch
    // is still draining its paced writes.
    batteryModePending,
    batteryModePendingSince,
    batteryModeError,
    timedExportArmFailed,
    setBatteryModePending,
    setBatteryModeError,
    setTimedExportArmFailed,
  } = useInverterStore();
  const [timedDischargeOverride, setTimedDischargeOverride] = useState<boolean | null>(null);
  const [loadLimiterRefreshKey, setLoadLimiterRefreshKey] = useState(0);
  const [pauseDischargePending, setPauseDischargePending] = useState<'pause' | 'resume' | null>(null);
  const [pauseDischargeError, setPauseDischargeError] = useState<string | null>(null);
  const [forceChargePending, setForceChargePending] = useState<'start' | 'stop' | null>(null);
  const [forceChargeError, setForceChargeError] = useState<string | null>(null);
  const [forceDischargePending, setForceDischargePending] = useState<'start' | 'stop' | null>(null);
  const [forceDischargeError, setForceDischargeError] = useState<string | null>(null);

  // Issue #289: HEM-managed Timed Export schedule state. The backend owns
  // the desired schedule and drives HR27/HR59 at window boundaries; this
  // fetch seeds the UI so Configured slots stay visible even while the
  // physical inverter slots are temporarily cleared.
  const [timedExportSchedule, setTimedExportSchedule] = useState<{
    schedule_enabled: boolean;
    slots: ScheduleSlot[];
    /** Legacy Debug-formatted state string, kept for backwards compatibility. */
    state?: string;
    machine_state?: unknown;
    device_rearm_confirmed?: boolean;
  } | null>(null);
  const timedExportRequestGenerationRef = useRef(0);
  const timedExportMutationGenerationRef = useRef(0);
  const timedExportAbortControllerRef = useRef<AbortController | null>(null);

  const loadTimedExportSchedule = useCallback(async (mutationGeneration: number) => {
    const requestGeneration = ++timedExportRequestGenerationRef.current;
    timedExportAbortControllerRef.current?.abort();
    const controller = new AbortController();
    timedExportAbortControllerRef.current = controller;
    try {
      const res = await apiGet<{ ok: boolean; data: unknown }>('/api/timed-export', controller.signal);
      const schedule = unwrapTimedExportSchedule(res);
      if (
        schedule
        && requestGeneration === timedExportRequestGenerationRef.current
        && mutationGeneration === timedExportMutationGenerationRef.current
      ) {
        setTimedExportSchedule(schedule);
        return schedule;
      }
      return null;
    } finally {
      if (timedExportAbortControllerRef.current === controller) {
        timedExportAbortControllerRef.current = null;
      }
    }
  }, []);

  // `timedExportArmFailed` (and its setter) come from the store: the last
  // Timed Export arm/toggle request failed, and the control must surface an
  // error affordance (retry) rather than letting the stale schedule intent
  // imply activation. Cleared on the next attempt; a schedule that later
  // becomes enabled drives the variant from the machine state instead.

  useEffect(() => {
    const mutationGeneration = timedExportMutationGenerationRef.current;
    void loadTimedExportSchedule(mutationGeneration).catch(() => {
      /* schedule endpoint unavailable — fall back to registers */
    });
    return () => {
      // Invalidate the response before aborting: a test double or an older
      // proxy may still resolve an aborted request.
      timedExportRequestGenerationRef.current += 1;
      timedExportAbortControllerRef.current?.abort();
      timedExportAbortControllerRef.current = null;
    };
  }, [loadTimedExportSchedule, snapshot]);

  // ---- Connection gate ----
  // When the inverter isn't currently connected, controls would be a lie:
  // the schedule/slot editors bind to a stale snapshot, the Quick Actions
  // and Save buttons POST against a backend that can't write to the dongle,
  // and the sliders present values the user can't trust. The gate is
  // evaluated at the top of the JSX (after every hook below) rather than as
  // an early `return` because the rest of the component declares many
  // `useState` / `useEffect` calls — React Rules of Hooks forbids returning
  // before them.
  //
  // We gate on `!snapshot || connectionState !== 'connected'` (matching
  // Battery / Solar / Inverter) rather than `snapshot == null` alone,
  // because we *do* often still have a stale snapshot during a reconnect
  // cycle — the poll loop clears `latest_snapshot` on disconnect, but the
  // backend's last good broadcast lingers on the WS until the next
  // Connection { state: Reconnecting } frame. Showing controls against that
  // stale data was the source of the "really confusing" report. The shared
  // <AwaitingConnection/> placeholder carries the aligned wording, the
  // host line, the Retry button and the "controls disabled" note.

  // Battery limits: local draft state while dragging, otherwise from snapshot
  const [draftReserve, setDraftReserve] = useState<number | null>(null);
  const [draftCutoff, setDraftCutoff] = useState<number | null>(null);
  const [draftCharge, setDraftCharge] = useState<LimitDraft | null>(null);
  const [draftDischarge, setDraftDischarge] = useState<LimitDraft | null>(null);
  const [draftActivePower, setDraftActivePower] = useState<LimitDraft | null>(null);
  // ChargeMode is defined at module scope so it can be referenced by
  // the `CosyChargingSection` component declared earlier in this file.
  const snapshotCosyEnabled = snapshot?.cosy_enabled ?? false;
  const snapshotAdaptiveEnabled = snapshot?.adaptive_charge_enabled ?? false;
  const snapshotAgileScope = snapshot?.agile_scope ?? 'off';
  const [localChargeOverride, setLocalChargeOverride] = useState<ChargeMode | null>(null);
  const localChargeBaseModeRef = useRef<ChargeMode | null>(null);
  const localChargeRequestGenerationRef = useRef(0);
  const snapshotEpsEnabled = snapshot?.ac_eps_enabled ?? false;
  const [epsPending, setEpsPending] = useState<boolean | null>(null);
  const [epsError, setEpsError] = useState<string | null>(null);
  const epsWaitingForSnapshot = epsPending != null && snapshotEpsEnabled !== epsPending;
  const epsEnabled = epsWaitingForSnapshot ? epsPending : snapshotEpsEnabled;
  // Use local override if user has interacted; otherwise derive from the
  // backend snapshot. Cosy wins if both are enabled (the two modes are
  // mutually exclusive in practice but this gives a deterministic
  // display order).
  const authoritativeChargeMode: ChargeMode = (
    snapshotAdaptiveEnabled
      ? 'adaptive'
      : snapshotCosyEnabled
        ? 'cosy'
        : snapshotAgileScope === 'charge_only'
        ? 'agile_charge'
        : snapshotAgileScope === 'discharge_only'
          ? 'agile_discharge'
          : snapshotAgileScope === 'full'
            ? 'agile'
            : 'standard'
  );
  const chargeMode: ChargeMode = localChargeOverride ?? authoritativeChargeMode;
  const cosyEnabled = chargeMode === 'cosy';
  const adaptiveOwnsChargeRate = chargeMode === 'adaptive'
    || snapshot?.adaptive_charge_state === 'restoring';
  const setChargeMode = (m: ChargeMode) => {
    if (localChargeBaseModeRef.current === null) {
      localChargeBaseModeRef.current = authoritativeChargeMode;
    }
    localChargeRequestGenerationRef.current += 1;
    setLocalChargeOverride(m);
  };

  const clearChargeModeOverride = (authoritativeMode?: ChargeMode) => {
    localChargeRequestGenerationRef.current += 1;
    if (authoritativeMode) {
      // The endpoint response is authoritative even when the initial WS
      // snapshot is stale; show it immediately while waiting for the next
      // snapshot to confirm it.
      localChargeBaseModeRef.current = authoritativeChargeMode;
      setLocalChargeOverride(authoritativeMode);
    } else {
      localChargeBaseModeRef.current = null;
      setLocalChargeOverride(null);
    }
  };

  // The dropdown is optimistic while a mode request is in flight. Once a
  // poll snapshot confirms that mode, or reports a different mode selected
  // by another backend actor, stop masking the authoritative state.
  // Defer the state write so reconciliation does not synchronously cascade a
  // render from inside this effect.
  useEffect(() => {
    if (localChargeOverride === null) return;
    const requestGeneration = localChargeRequestGenerationRef.current;
    const baseMode = localChargeBaseModeRef.current;
    const confirmed = authoritativeChargeMode === localChargeOverride;
    const superseded = baseMode !== null
      && authoritativeChargeMode !== baseMode
      && authoritativeChargeMode !== localChargeOverride;
    if (!confirmed && !superseded) return;

    const clear = window.setTimeout(() => {
      if (requestGeneration !== localChargeRequestGenerationRef.current) return;
      localChargeBaseModeRef.current = null;
      setLocalChargeOverride(null);
    }, 0);
    return () => window.clearTimeout(clear);
  }, [authoritativeChargeMode, localChargeOverride]);

  useEffect(() => {
    if (epsPending == null) return;
    if (!epsWaitingForSnapshot) {
      // Clear the optimistic override after the websocket snapshot confirms it.
      // Scheduling this avoids a synchronous state cascade inside the effect.
      const confirmed = window.setTimeout(() => {
        setEpsPending(null);
        setEpsError(null);
      }, 0);
      return () => window.clearTimeout(confirmed);
    }
    const timeout = window.setTimeout(() => {
      setEpsPending(null);
      setEpsError('EPS did not confirm the change. Please try again.');
    }, 30_000);
    return () => window.clearTimeout(timeout);
  }, [epsPending, epsWaitingForSnapshot]);

  const handleEpsToggle = async () => {
    if (epsWaitingForSnapshot) return;
    const enabled = !snapshotEpsEnabled;
    setEpsPending(enabled);
    setEpsError(null);
    try {
      await apiPost('/api/control/eps', { enabled });
    } catch (error) {
      setEpsPending(null);
      setEpsError(error instanceof Error ? error.message : 'EPS toggle failed.');
    }
  };

  // On mount, load agile config from backend to seed the local override.
  useEffect(() => {
    (async () => {
      try {
        // The backend now returns an explicit `scope` field plus the
        // legacy `enabled` boolean. Prefer the explicit scope; fall
        // back to `enabled` for backends that haven't been upgraded.
        const res = await apiGet<{
          ok: boolean;
          enabled?: boolean;
          scope?: 'off' | 'full' | 'charge_only' | 'discharge_only';
        }>('/api/agile');
        if (res.ok && !snapshotCosyEnabled && !snapshotAdaptiveEnabled) {
          if (res.scope === 'charge_only') {
            setLocalChargeOverride('agile_charge');
          } else if (res.scope === 'discharge_only') {
            setLocalChargeOverride('agile_discharge');
          } else if (res.scope === 'full' || res.enabled) {
            setLocalChargeOverride('agile');
          }
        }
      } catch { /* use defaults */ }
    })();
  }, []); // eslint-disable-line react-hooks/exhaustive-deps

  const currentMode = snapshot?.battery_mode ?? 'eco';
  const cosyActive = snapshot?.cosy_active ?? false;
  const loadLimiterActive = snapshot?.load_limiter_active ?? false;
  const temperatureLimiterActive = snapshot?.temperature_limiter_active ?? false;
  // The Intelligent Octopus Go hold pauses discharge during a smart charge
  // (issue #394). Resume turns it off, like the limiters.
  const dispatchHoldActive = snapshot?.dispatch_hold_active ?? false;
  // HEM's shared native HR318 pause leaves `battery_mode` as Eco, so the
  // automation flags alone cannot tell the page that discharge is held
  // (issue #529). The backend names the owners.
  const nativePauseOwners = snapshot?.native_pause_owners ?? [];
  // The charge cap shares the record but pauses charging only: it neither
  // holds discharge nor blocks Timed Discharge (phase 4).
  const nativeDischargeOwners = snapshot ? dischargePauseOwners(snapshot) : [];
  const nativePauseOwnerLabel = nativeDischargeOwners[0]
    ? pauseSourceLabel(nativeDischargeOwners[0])
    : null;
  // The dashboard Pause on the native record (phase 3) is the user's own, not
  // an automation: Resume ends it without disabling anything. The charge
  // cap's owner pauses charging only.
  // A saved Pause can wait for the inverter (the external pause, a stale
  // HR 318 read); it is still the user's, so Resume cancels it.
  const manualPauseHeld = nativePauseOwners.includes('manual_pause');
  const manualPauseWaiting = (snapshot?.manual_pause_requested ?? false) && !manualPauseHeld;
  const manualPauseActive = manualPauseHeld || manualPauseWaiting;
  const automatedNativePause = nativePauseOwners.some(
    (owner) => owner !== 'manual_pause' && owner !== 'charge_cap',
  );
  const automatedPauseActive =
    loadLimiterActive || temperatureLimiterActive || dispatchHoldActive || automatedNativePause;
  const ecoEnabled = snapshot?.battery_power_mode != null
    ? snapshot.battery_power_mode === 1
    : currentMode === 'eco' || currentMode === 'eco_paused' || currentMode === 'timed_demand';
  const timedChargeEnabled = snapshot?.enable_charge ?? false;
  // Issue #289: the HEM-managed schedule is the source of truth for the
  // Timed Export toggle. Fall back to the HR27/HR59 registers when the
  // schedule endpoint hasn't loaded (e.g. older backend or fetch failure) —
  // HR59 alone conflates Timed Demand (HR27=1) with Timed Export (HR27=0),
  // so the fallback also requires HR27=0 for "on".
  const scheduleStateEnabled = timedExportSchedule?.schedule_enabled;
  const timedExportEnabled = scheduleStateEnabled != null
    ? scheduleStateEnabled
    : (snapshot?.enable_discharge ?? false) && (snapshot?.battery_power_mode == null || snapshot.battery_power_mode === 0);
  const hasConfiguredTimedExportSlot = hasConfiguredSlot(snapshot?.discharge_slots)
    || hasConfiguredSlot(timedExportSchedule?.slots);
  // HEM's native pause also arms HR318 mode 2 with an all-day window; it is
  // not the user's Timed Discharge (issue #529), while it is held or being
  // put back (review, 10 Dec, #8).
  const timedDischargeHeldByHem = snapshot ? hemHoldsPauseRegisters(snapshot) : false;
  const snapshotTimedDischargeEnabled =
    snapshot?.battery_pause_mode === 2 && !timedDischargeHeldByHem;
  const timedDischargeEnabled =
    !timedDischargeHeldByHem && (timedDischargeOverride ?? snapshotTimedDischargeEnabled);
  const batteryModeApplying = batteryModePending != null;
  // Issue #289: enabling the schedule with a *future* window intentionally
  // leaves HR27=1 (Eco baseline) until the window opens, so the enable
  // confirmation accepts either a confirmed export state (HR27=0/HR59=1,
  // in-window save) or a future window that does not contain "now".
  //
  // Under the re-arm fallback the physical registers are intentionally
  // cleared outside export windows; the persisted HEM schedule remains
  // the user-visible source of truth and the editor should keep rendering
  // it (finding: discharge editors became empty when slots were cleared).
  const device_rearm_confirmed = timedExportSchedule?.device_rearm_confirmed ?? false;
  const desiredExportSlots = hasConfiguredSlot(timedExportSchedule?.slots)
    ? timedExportSchedule!.slots
    : snapshot?.discharge_slots;
  const nowForWindows = new Date();
  const currentInverterMinute = inverterMinuteOfDay(snapshot)
    ?? (nowForWindows.getHours() * 60 + nowForWindows.getMinutes());
  const timedExportOwnsCurrentWindow = isTimedExportWindowActive(
    timedExportEnabled,
    desiredExportSlots,
    currentInverterMinute,
  );
  const batteryModeConfirmed = batteryModePending != null && (
    batteryModePending.kind === 'eco'
      ? ecoEnabled === batteryModePending.enabled
        && (!batteryModePending.enabled || !timedExportEnabled)
      : batteryModePending.kind === 'timed_charge'
        ? timedChargeEnabled === batteryModePending.enabled
        : batteryModePending.kind === 'timed_export'
          ? timedExportEnabled === batteryModePending.enabled
            && (!batteryModePending.enabled
              || isTimedExportActive(snapshot)
              || !timedExportOwnsCurrentWindow)
            && (batteryModePending.enabled || ecoEnabled)
          : snapshotTimedDischargeEnabled === batteryModePending.enabled
  );
  const pauseDischargeActive =
    currentMode === 'eco_paused' || automatedPauseActive || manualPauseActive;
  const batteryDisplay = snapshot
    ? batteryDisplayState(snapshot, { minuteOfDay: currentInverterMinute, now: nowForWindows })
    : null;

  // Issue #289: Derive Eco and Timed Export presentation states.
  // Force-discharge ownership outranks Timed Export: when an export-shaped
  // readback falls inside a physical slot but outside the managed schedule's
  // current window, it belongs to the manual action. The helper uses the
  // inverter-local minute so the quick-action highlight and the presentation
  // cards cannot disagree when the browser is in another timezone.
  //
  // Ownership must NOT use the register fallback for `timedExportEnabled`:
  // armed registers are exactly what a manual Force Discharge produces, so
  // feeding them back as "managed schedule enabled" would make the ownership
  // check blind to the manual action whenever the schedule endpoint hasn't
  // loaded — leaving a running Force Discharge rendered as a start action
  // (CODE_REVIEW.md finding 1). An unknown schedule cannot own a window.
  const timedExportMachineStateName = timedExportSchedule
    ? extractMachineStateName(
        (timedExportSchedule as { machine_state?: unknown }).machine_state
      )
    : undefined;
  // Backend ownership/machine state feeds the Force Discharge derivation
  // (CODE_REVIEW.md): an export-shaped readback while the schedule machine is
  // Entering/Exiting (a failed stop awaiting repair) belongs to the managed
  // schedule, not to a manual action.
  const forceDischargeActiveForState = isForceDischargeActive(
    snapshot,
    scheduleStateEnabled ?? false,
    desiredExportSlots,
    currentInverterMinute,
    { machineStateName: timedExportMachineStateName },
  );
  const ecoState: EcoPresentationState = deriveEcoState(
    snapshot,
    timedExportOwnsCurrentWindow && isTimedExportActive(snapshot),
    forceDischargeActiveForState,
    pauseDischargeActive,
    { minuteOfDay: currentInverterMinute, now: nowForWindows }
  );
  const timedExportState: TimedExportPresentationState = deriveTimedExportState(
    snapshot,
    timedExportEnabled,
    desiredExportSlots,
    {
      now: nowForWindows,
      machineStateName: timedExportMachineStateName,
    }
  );
  const nextTransition = findNextTransition(
    desiredExportSlots,
    Math.floor(currentInverterMinute / 60),
    currentInverterMinute % 60
  );
  // CODE_REVIEW.md: single Timed Export toggle with explicit Arm/Stop
  // semantics. The presentation variant keeps schedule intent (scheduled)
  // visually distinct from readback-confirmed export (active); failed or
  // deferred arms surface as error/pending, never as active. The
  // `physicallyArmed` escape hatch (stop an armed-but-windowless register
  // state) must respect ownership (CODE_REVIEW.md finding 1): when the
  // export-shaped readback belongs to a manual Force Discharge action,
  // offering "Stop Timed Export" here would stop a state the schedule
  // does not own.
  const timedExportApplying = batteryModePending?.kind === 'timed_export';
  const timedExportButton = deriveTimedExportButton(timedExportState, {
    hasConfiguredSlot: hasConfiguredTimedExportSlot,
    applying: timedExportApplying,
    armError: timedExportArmFailed,
    physicallyArmed: isTimedExportActive(snapshot) && !forceDischargeActiveForState,
  });

  useEffect(() => {
    if (batteryModePending == null) return;
    if (batteryModeConfirmed) {
      const confirmed = window.setTimeout(() => {
        setBatteryModePending(null);
        setBatteryModeError(null);
      }, 0);
      return () => window.clearTimeout(confirmed);
    }
    const action = batteryModePending;
    // Elapsed-aware watchdog (CODE_REVIEW.md follow-up item 5): the pending
    // state and its `startedAt` stamp live in the store, so remounting the
    // page must resume the *remaining* confirmation window rather than
    // restart the full 90 s. A deadline that passed while the page was
    // unmounted surfaces the error immediately on remount.
    const startedAt = batteryModePendingSince ?? Date.now();
    const remainingMs = MODE_CONFIRMATION_TIMEOUT_MS - (Date.now() - startedAt);
    const timeout = window.setTimeout(() => {
      setBatteryModePending(null);
      setBatteryModeError(
        `${BATTERY_MODE_LABELS[action.kind]} did not confirm the change. Please try again.`,
      );
    }, Math.max(0, remainingMs));
    return () => window.clearTimeout(timeout);
  }, [batteryModeConfirmed, batteryModePending, batteryModePendingSince, setBatteryModeError, setBatteryModePending]);
  const hasLiveControlSnapshot = snapshot != null && connectionState === 'connected';
  const pauseDischargeConfirmed = hasLiveControlSnapshot && (
    pauseDischargePending === 'pause'
      ? currentMode === 'eco_paused' || manualPauseActive || automatedNativePause
      : pauseDischargePending === 'resume'
        ? currentMode !== 'eco_paused' && !automatedPauseActive && !manualPauseActive
        : false
  );

  useEffect(() => {
    if (pauseDischargePending == null) return;
    if (pauseDischargeConfirmed) {
      // Let the confirming websocket snapshot render before removing the
      // progress state. Scheduling also avoids a synchronous state cascade
      // inside the effect.
      const confirmed = window.setTimeout(() => {
        setPauseDischargePending(null);
        setPauseDischargeError(null);
      }, 0);
      return () => window.clearTimeout(confirmed);
    }
    const action = pauseDischargePending;
    const timeout = window.setTimeout(() => {
      setPauseDischargePending(null);
      setPauseDischargeError(
        action === 'pause'
          ? 'The inverter did not confirm that battery discharge was paused. Please try again.'
          : 'The inverter did not confirm that battery discharge was resumed. Please try again.',
      );
    }, 30_000);
    return () => window.clearTimeout(timeout);
  }, [pauseDischargeConfirmed, pauseDischargePending]);

  const handlePauseDischarge = async () => {
    if (pauseDischargePending != null) return;
    const action = pauseDischargeActive ? 'resume' : 'pause';
    const disablingLimiter = action === 'resume' && automatedPauseActive;
    setPauseDischargePending(action);
    setPauseDischargeError(null);
    try {
      await apiPost(
        action === 'pause' ? '/api/control/pause' : '/api/control/unpause',
        undefined,
      );
      if (disablingLimiter) {
        setLoadLimiterRefreshKey((key) => key + 1);
      }
    } catch (error) {
      setPauseDischargePending(null);
      setPauseDischargeError(
        error instanceof Error
          ? error.message
          : action === 'pause' ? 'Pause discharge failed.' : 'Resume discharge failed.',
      );
    }
  };

  // Show draft while dragging; once snapshot confirms the saved value, use snapshot.
  // Default to null (no data) until the first snapshot arrives to avoid showing
  // misleading 100% values that then jump to real values.
  const showBatteryCutoff = deviceShowsBatteryCutoff(snapshot);
  const inverterCutoff = snapshot?.battery_cutoff ?? null;
  // The slider never goes below 4, but a cutoff another app set lower is
  // still shown as the inverter holds it (#540).
  const cutoffSoc = Math.max(CUTOFF_SOC_MIN, Math.min(CUTOFF_SOC_MAX,
    (draftCutoff != null && inverterCutoff !== draftCutoff)
      ? draftCutoff
      : inverterCutoff ?? CUTOFF_SOC_MIN));
  const cutoffShown = draftCutoff == null || inverterCutoff === draftCutoff
    ? inverterCutoff
    : cutoffSoc;
  const reserveSoc = (draftReserve != null && snapshot?.battery_reserve !== draftReserve)
    ? Math.max(RESERVE_SOC_MIN, Math.min(RESERVE_SOC_MAX, draftReserve))
    : Math.max(RESERVE_SOC_MIN, Math.min(RESERVE_SOC_MAX, snapshot?.battery_reserve ?? RESERVE_SOC_MIN));
  // Where Minimum SOC works the cutoff is the power-cut floor (#542), and one
  // above Minimum SOC leaves nothing kept back for a power cut. A Gen 1 on 4xx
  // firmware ignores Minimum SOC, so there the cutoff is the everyday floor.
  const cutoffIsEverydayFloor = deviceIgnoresMinimumSoc(snapshot);
  const cutoffAboveMinimum = !cutoffIsEverydayFloor && cutoffShown != null && cutoffShown > reserveSoc;
  // AC-coupled family (0x30xx, per backend DeviceType::from_register) —
  // see lib/deviceCapabilities.ts.
  const isAcCoupled = isAcCoupledDevice(snapshot?.device_type_code);

  // Whether this inverter exposes the Emergency Power Supply enable register
  // at HR 317 — see lib/deviceCapabilities.ts. DC hybrids and pure
  // three-phase models have no AC output stage, so the firmware silently
  // drops HR 317 writes. The backend rejects /api/control/eps with HTTP
  // 400 in that case; we hide the toggle here so the user never sees a
  // control that cannot work.
  const supportsEps = deviceSupportsEps(snapshot);

  // Whether this inverter exposes the battery pause registers (HR318-320)
  // that drive the portal-style Timed Discharge feature. Same AC-config
  // block as EPS (HR317) — see lib/deviceCapabilities.ts. On DC hybrids and
  // every other non-AC model the registers don't exist, so both the Quick
  // Action button and the dedicated schedule section are hidden and the
  // backend refuses the write with HTTP 400.
  const supportsTimedDischarge = deviceSupportsTimedDischarge(snapshot);

  // Whether the Inverter Active Power Limit is offered at all. HEM only writes
  // HR 50, but the 1000-range-layout families read the value back from
  // HR 1002, so there the save would land nowhere and the slider would snap
  // back — see lib/deviceCapabilities.ts (issue #346).
  const supportsHr50ActivePowerRate = deviceUsesHr50ActivePowerRate(snapshot?.device_type_code);

  const isHybrid = snapshot?.device_type_code != null && snapshot.device_type_code.startsWith('20');

  // Slot ordering mismatch warning — see issue #41.
  // Our app uses the canonical register naming from the givenergy-modbus
  // reference library: Slot 1 = HR 94-95 (charge) / HR 56-57 (discharge),
  // Slot 2 = HR 31-32 (charge) / HR 44-45 (discharge). GE Cloud's UI appears
  // to label them the other way around (Cloud Slot 1 = HR 31-32 / 44-45).
  // Pure labelling difference — underlying schedule data is identical.
  // Each schedule shows it above its own slot 2 only, so a schedule with one
  // slot never does (issue #519: a Gen 1/2 hybrid has one charge slot but two
  // discharge slots).
  const showSlotOrderingWarning = isHybrid;

  const isThreePhaseLimitModelDevice = isThreePhaseLimitModel(snapshot?.device_type_code);
  // Three-phase-bank models use HR1113-1121 for charge/discharge schedules;
  // the backend now selects that register map automatically.
  const usesDirectPowerLimit = usesDirectChargeLimit(snapshot?.device_type_code);
  // The sliders mean "percent of the inverter's maximum battery power". The
  // direct registers (AC-coupled HR313/314, three-phase HR1110/1108, Gateway)
  // store that percentage as is; the single-phase DC-hybrid HR111/112 store a
  // percentage of battery *capacity*, so the register is derived through the
  // pack size. That conversion lives in lib/powerLimit.ts so the Inverter page
  // and Adaptive Charge editor cannot drift from these sliders (issue #346).
  const maxBatteryPowerW = snapshot?.max_battery_power_w ?? 0;
  const limitScale: LimitScale = {
    usesDirect: usesDirectPowerLimit,
    maxWatts: maxBatteryPowerW,
    capacityKwh: snapshot?.battery_capacity_kwh ?? 0,
  };
  const rateDisplayMin = usesDirectPowerLimit ? 1 : 0;
  // One slider step per percent. On the capacity-relative register several
  // neighbouring percentages share a register value; the label shows the one
  // the inverter will actually hold (snapLimitPercent).
  const rateDisplayStep = 1;
  const snapshotChargeRate = snapshot?.charge_rate != null
    ? rawLimitToPercent(snapshot.charge_rate, limitScale)
    : undefined;
  const snapshotDischargeRate = snapshot?.discharge_rate != null
    ? rawLimitToPercent(snapshot.discharge_rate, limitScale)
    : undefined;
  const chargeRate = resolveLimitDraft(draftCharge, snapshotChargeRate);
  const dischargeRate = resolveLimitDraft(draftDischarge, snapshotDischargeRate);
  const activePowerRate = resolveLimitDraft(draftActivePower, snapshot?.active_power_rate);
  const activePowerWatts = percentToWatts(activePowerRate, snapshot?.max_ac_power_w);

  // The kilowatt figure is the snapped percentage of the inverter's stated
  // maximum, i.e. what the inverter will really be limited to.
  const chargeShown = chargeRate == null ? undefined : snapLimitPercent(chargeRate, limitScale);
  const dischargeShown = dischargeRate == null ? undefined : snapLimitPercent(dischargeRate, limitScale);
  const chargeWatts = percentToWatts(chargeShown, maxBatteryPowerW);
  const dischargeWatts = percentToWatts(dischargeShown, maxBatteryPowerW);
  const chargeLimitLabel = formatPowerLimitLabel(chargeShown, chargeWatts);
  // What the inverter last reported, independent of the slider draft (#362).
  const snapshotChargeShown = snapshotChargeRate == null ? undefined : snapLimitPercent(snapshotChargeRate, limitScale);
  const snapshotReceivedAt = useInverterStore((state) => state.snapshotReceivedAt);
  const inverterConnected = useInverterStore((state) => state.connectionState === 'connected');
  const dischargeLimitLabel = formatPowerLimitLabel(dischargeShown, dischargeWatts);
  const activePowerLabel = formatPowerLimitLabel(activePowerRate, activePowerWatts);

  // Derive force charge/discharge state from live snapshot registers so the
  // progress indicators remain visible until the inverter confirms each
  // action. On three-phase, enable_charge maps to HR 1123 (the dedicated
  // force-charge flag); on single-phase/AC it maps to HR 96.
  const inChargeWindow = (snapshot?.charge_slots ?? []).some(slot => {
    if (!isSlotConfigured(slot)) return false;
    const curMin = currentInverterMinute;
    const startMin = slot.start_hour * 60 + slot.start_minute;
    const endMin = slot.end_hour * 60 + slot.end_minute;
    return startMin < endMin
      ? curMin >= startMin && curMin < endMin
      : curMin >= startMin || curMin < endMin;
  });
  // Force charge is active only in Eco power mode, when the master
  // charge-enable flag is set AND the current time falls within an active
  // charge slot window. Power-mode gating keeps charge and discharge mutually
  // exclusive even if stale firmware leaves both schedule flags enabled.
  // Outside the window the inverter is idle (eco or discharging), not force-charging.
  // This prevents the button staying highlighted when a charge schedule is
  // configured but no slot is active — enable_charge (HR 96 / HR 1123) is a
  // sticky schedule-enable flag, not an instantaneous "charging now" signal.
  const snapshotForceCharge = (snapshot?.enable_charge ?? false)
    && snapshot?.battery_power_mode === 1
    && inChargeWindow;
  const forceChargeActive = snapshotForceCharge;
  // CODE_REVIEW.md finding 1: the Force Discharge quick action must use
  // the same ownership-respecting derivation as the Eco / Timed Export
  // presentation (`forceDischargeActiveForState` — export-shaped readback
  // inside a physical slot but outside the managed schedule's current
  // window), so the two controls can never disagree about who owns an
  // export-shaped readback: the quick action offers Stop for a manual
  // Force Discharge even while a (disabled or out-of-window) managed
  // schedule exists, and never claims a schedule-owned window as a manual
  // action (which would leave a running manual override unstoppable from
  // the quick actions).
  const forceDischargeActive = forceDischargeActiveForState;
  const [reserveSaving, setReserveSaving] = useState(false);
  const [cutoffSaving, setCutoffSaving] = useState(false);
  // Every in-flight read-back wait (power controls, charge slots, Timed
  // Discharge; they can overlap), so closing the page cancels all of them,
  // including one whose POST is still in flight.
  const readbackWaitsRef = useRef(new Set<AbortController>());
  useEffect(() => {
    const saves = readbackWaitsRef.current;
    return () => {
      for (const controller of saves) controller.abort();
      saves.clear();
    };
  }, []);
  const [chargeRateSaving, setChargeRateSaving] = useState(false);
  const [dischargeRateSaving, setDischargeRateSaving] = useState(false);
  const [activePowerSaving, setActivePowerSaving] = useState(false);
  const powerControlSaving = reserveSaving
    || cutoffSaving
    || chargeRateSaving
    || dischargeRateSaving
    || activePowerSaving;
  // Review H16: a failed power-limit / Minimum-SOC save used to be swallowed
  // (console.warn only) and the optimistic draft never reconciled, so the
  // slider kept showing the rejected value and the write looked confirmed.
  // Failures surface here and clear the draft so the slider snaps back to
  // the inverter's actual setting.
  // `source` is the control's label, so one control's success only clears its own error.
  // One entry per control, oldest first, so each control's error stays until
  // that control saves cleanly.
  const [powerControlSaveErrors, setPowerControlSaveErrors] = useState<{ source: string; message: string }[]>([]);
  // Duration (in minutes) for Force Charge and Force Discharge quick actions.
  // The UI offers five-minute increments from 5m to 24h on a logarithmic
  // track. The backend clamps the submitted 1440-minute endpoint to 1439
  // when it writes the full-day slot. Persisted to localStorage so the
  // choice survives page reloads.
  const [forceDurationMinutes, setForceDurationMinutes] = useState<number>(() =>
    readPersistedDuration(typeof window === 'undefined' ? null : window.localStorage),
  );
  const [forceDurationSaving, setForceDurationSaving] = useState(false);

  const forceChargeConfirmed = forceChargePending != null
    && hasLiveControlSnapshot
    && forceChargeActive === (forceChargePending === 'start');
  const forceDischargeConfirmed = forceDischargePending != null
    && hasLiveControlSnapshot
    && forceDischargeActive === (forceDischargePending === 'start');

  useEffect(() => {
    if (forceChargePending == null) return;
    if (forceChargeConfirmed) {
      const confirmed = window.setTimeout(() => {
        setForceChargePending(null);
        setForceChargeError(null);
      }, 0);
      return () => window.clearTimeout(confirmed);
    }
    const action = forceChargePending;
    const timeout = window.setTimeout(() => {
      setForceChargePending(null);
      setForceChargeError(
        `The inverter did not confirm that Force Charge ${action === 'start' ? 'started' : 'stopped'}. Please try again.`,
      );
    }, 30_000);
    return () => window.clearTimeout(timeout);
  }, [forceChargeConfirmed, forceChargePending]);

  useEffect(() => {
    if (forceDischargePending == null) return;
    if (forceDischargeConfirmed) {
      const confirmed = window.setTimeout(() => {
        setForceDischargePending(null);
        setForceDischargeError(null);
      }, 0);
      return () => window.clearTimeout(confirmed);
    }
    const action = forceDischargePending;
    const timeout = window.setTimeout(() => {
      setForceDischargePending(null);
      setForceDischargeError(
        `The inverter did not confirm that Force Discharge ${action === 'start' ? 'started' : 'stopped'}. Please try again.`,
      );
    }, 30_000);
    return () => window.clearTimeout(timeout);
  }, [forceDischargeConfirmed, forceDischargePending]);

  const handleForceCharge = async () => {
    if (forceChargePending != null) return;
    const action = forceChargeActive ? 'stop' : 'start';
    if (action === 'start' && (forceDischargeActive || forceDischargePending != null)) return;

    setForceChargePending(action);
    setForceChargeError(null);
    try {
      if (action === 'stop') {
        await apiPost('/api/control/force-charge/stop');
      } else {
        const minutes = Math.min(forceDurationMinutes, 1439);
        await apiPost('/api/control/force-charge', { minutes });
      }
    } catch (error) {
      setForceChargePending(null);
      setForceChargeError(
        error instanceof Error ? error.message : `Force Charge failed to ${action}.`,
      );
    }
  };

  const handleForceDischarge = async () => {
    if (forceDischargePending != null) return;
    const action = forceDischargeActive ? 'stop' : 'start';
    if (action === 'start' && (forceChargeActive || forceChargePending != null)) return;

    setForceDischargePending(action);
    setForceDischargeError(null);
    try {
      if (action === 'stop') {
        await apiPost('/api/control/force-discharge/stop');
      } else {
        const minutes = Math.min(forceDurationMinutes, 1439);
        await apiPost('/api/control/force-discharge', { minutes });
      }
    } catch (error) {
      setForceDischargePending(null);
      setForceDischargeError(
        error instanceof Error ? error.message : `Force Discharge failed to ${action}.`,
      );
    }
  };

  // Limit slots shown to what the inverter model supports
  // (e.g. AC Coupled only has 1 charge slot; Gen3 has 10).
  const maxChargeSlots = snapshot?.max_charge_slots ?? 2;
  const maxDischargeSlots = snapshot?.max_discharge_slots ?? 2;

  const chargeSlots: ScheduleSlot[] = fillScheduleSlots(
    snapshot?.charge_slots,
    maxChargeSlots,
    { enabled: false, start_hour: 0, start_minute: 0, end_hour: 6, end_minute: 0, target_soc: 100 },
  );

  // Issue #289 / code-review finding: the discharge editors must surface
  // the persisted HEM schedule even while the physical registers are
  // cleared by the re-arm fallback. Source the editor from the persisted
  // schedule when the fallback is active or the physical registers are
  // empty while desired slots exist; otherwise fall back to live readback.
  const persistedSlots = timedExportSchedule?.slots;
  const liveConfigured = (snapshot?.discharge_slots ?? []).some(isSlotConfigured);
  const usePersistedForEditor = device_rearm_confirmed
    || (!liveConfigured && hasConfiguredSlot(persistedSlots));
  const baseDischargeSlots: ScheduleSlot[] =
    usePersistedForEditor && hasConfiguredSlot(persistedSlots)
      ? (persistedSlots ?? []).slice(0, maxDischargeSlots).concat(
          Array.from(
            { length: Math.max(0, maxDischargeSlots - (persistedSlots?.length ?? 0)) },
            (): ScheduleSlot => ({
              enabled: false, start_hour: 16, start_minute: 0, end_hour: 19, end_minute: 0, target_soc: 4,
            }),
          )
        )
      : fillScheduleSlots(
          snapshot?.discharge_slots,
          maxDischargeSlots,
          { enabled: false, start_hour: 16, start_minute: 0, end_hour: 19, end_minute: 0, target_soc: 4 },
        );

  const dischargeSlots: ScheduleSlot[] = baseDischargeSlots;

  const pauseSlot = snapshot?.battery_pause_slot;
  const timedDischargeSlot: ScheduleSlot = snapshotTimedDischargeEnabled && pauseSlot?.enabled
    ? {
        enabled: true,
        // HR319/320 stores the inverse pause window. Display the demand
        // window the user asked for: pause end → pause start.
        start_hour: pauseSlot.end_hour,
        start_minute: pauseSlot.end_minute,
        end_hour: pauseSlot.start_hour,
        end_minute: pauseSlot.start_minute,
        target_soc: 100,
      }
    : {
        enabled: timedDischargeEnabled,
        start_hour: 3,
        start_minute: 0,
        end_hour: 4,
        end_minute: 0,
        target_soc: 100,
      };

  useEffect(() => {
    if (timedDischargeOverride == null) return;
    const timeout = setTimeout(() => setTimedDischargeOverride(null), 10_000);
    return () => clearTimeout(timeout);
  }, [timedDischargeOverride]);

  const handleEcoToggle = async () => {
    if (batteryModeApplying) return;
    const enabled = !ecoEnabled;
    setBatteryModePending({ kind: 'eco', enabled });
    setBatteryModeError(null);
    try {
      await apiPost('/api/control/eco', { enabled });
    } catch (error) {
      setBatteryModePending(null);
      setBatteryModeError(error instanceof Error ? error.message : 'Eco toggle failed.');
    }
  };

  const handleTimedChargeToggle = async () => {
    if (batteryModeApplying) return;
    const enabled = !timedChargeEnabled;
    setBatteryModePending({ kind: 'timed_charge', enabled });
    setBatteryModeError(null);
    try {
      await apiPost('/api/control/timed-charge', { enabled });
    } catch (error) {
      setBatteryModePending(null);
      setBatteryModeError(error instanceof Error ? error.message : 'Timed Charge toggle failed.');
    }
  };

  const handleTimedExportToggle = async () => {
    if (batteryModeApplying) return;
    const enabled = !timedExportEnabled;
    const mutationGeneration = ++timedExportMutationGenerationRef.current;
    setTimedExportArmFailed(false);
    setBatteryModePending({ kind: 'timed_export', enabled });
    setBatteryModeError(null);
    try {
      await apiPost('/api/control/timed-export', { enabled });
      // Issue #289: refresh the HEM-managed schedule so the toggle state
      // reflects the persisted schedule_enabled immediately (a future
      // window intentionally leaves HR27/HR59 in Eco until the boundary).
      await loadTimedExportSchedule(mutationGeneration).catch(() => {
        /* schedule refresh is best-effort */
      });
    } catch (error) {
      setBatteryModePending(null);
      setBatteryModeError(error instanceof Error ? error.message : 'Timed Export toggle failed.');
      // A rejected or deferred arm must present as an error state, never as
      // active Timed Export (CODE_REVIEW.md).
      setTimedExportArmFailed(true);
    }
  };

  const handleTimedDischargeToggle = async () => {
    if (batteryModeApplying) return;
    if (timedDischargeHeldByHem) {
      // The toggle is disabled, so this is a safety net for keyboard/programmatic
      // activation: never cancel HEM's own pause from the Timed Discharge control.
      setBatteryModeError(
        `Discharge is being held by the ${nativePauseOwnerLabel ?? 'battery pause'}. Timed Discharge is unavailable until it resumes.`,
      );
      return;
    }
    const enabled = !timedDischargeEnabled;
    setBatteryModePending({ kind: 'timed_discharge', enabled });
    setBatteryModeError(null);
    setTimedDischargeOverride(enabled);
    try {
      await apiPost('/api/control/timed-discharge', {
        enabled,
        start_hour: timedDischargeSlot.start_hour,
        start_minute: timedDischargeSlot.start_minute,
        end_hour: timedDischargeSlot.end_hour,
        end_minute: timedDischargeSlot.end_minute,
      });
    } catch (error) {
      setTimedDischargeOverride(null);
      setBatteryModePending(null);
      setBatteryModeError(error instanceof Error ? error.message : 'Timed Discharge toggle failed.');
    }
  };

  /**
   * Slot writes are queued by the API and then applied register by register by
   * the poll loop, so the editor stays pending until a newer snapshot confirms
   * the whole slot. Throws `message` when none does in time; resolves false
   * when the page was closed meanwhile.
   */
  const confirmSlot = async (
    readBack: (snapshot: InverterSnapshot) => boolean,
    snapshotBeforeSave: InverterSnapshot | null,
    timeoutMs: number,
    message: string,
  ): Promise<boolean> => {
    const controller = new AbortController();
    readbackWaitsRef.current.add(controller);
    try {
      const result = await waitForSnapshotReadback(readBack, snapshotBeforeSave, timeoutMs, controller.signal);
      if (result === 'timeout') throw new Error(message);
      return result === 'confirmed';
    } finally {
      readbackWaitsRef.current.delete(controller);
    }
  };

  const handleSlotSave = async (index: number, slot: ScheduleSlot, path: string) => {
    if (path === '/api/control/timed-discharge') {
      const snapshotBeforeSave = useInverterStore.getState().snapshot;
      setTimedDischargeOverride(slot.enabled);
      await apiPost(path, {
        enabled: slot.enabled,
        start_hour: slot.start_hour,
        start_minute: slot.start_minute,
        end_hour: slot.end_hour,
        end_minute: slot.end_minute,
      });
      await confirmSlot(
        (snap) => timedDischargeMatchesReadback(snap, slot),
        snapshotBeforeSave,
        TIMED_DISCHARGE_CONFIRM_TIMEOUT_MS,
        'Timed Discharge did not confirm the change. Please try again.',
      );
      return;
    }

    // API expects 1-based slot number. The discharge-slot endpoint now
    // echoes the updated managed schedule in its response body so the
    // editor can pick up the persisted state immediately — under the
    // re-arm fallback the physical registers stay zero until the next
    // enable, so waiting for a follow-up /api/timed-export fetch was
    // racy.
    const snapshotBeforeSave = useInverterStore.getState().snapshot;
    const mutationGeneration = path === '/api/control/discharge-slot'
      ? ++timedExportMutationGenerationRef.current
      : timedExportMutationGenerationRef.current;
    const res = await apiPost<{
      ok: boolean;
      schedule?: { schedule_enabled: boolean; slots: ScheduleSlot[] };
      data?: { schedule?: { schedule_enabled: boolean; slots: ScheduleSlot[] } };
    }>(
      path,
      {
        slot: index + 1,
        enabled: slot.enabled,
        start_hour: slot.start_hour,
        start_minute: slot.start_minute,
        end_hour: slot.end_hour,
        end_minute: slot.end_minute,
        target_soc: slot.target_soc,
      },
    );
    if (path === '/api/control/charge-slot') {
      const confirmed = await confirmSlot(
        (snap) => chargeSlotMatchesReadback(snap, index, slot),
        snapshotBeforeSave,
        CHARGE_SLOT_CONFIRM_TIMEOUT_MS,
        'Charge slot did not confirm the change. Please try again.',
      );
      // The page was closed: nothing left to update.
      if (!confirmed) return;
    }
    // `apiPost` returns the backend envelope unchanged. The schedule is a
    // top-level field on this endpoint; accept the nested shape too for
    // compatibility with older proxies that wrapped response data.
    const returnedSchedule = res?.schedule ?? res?.data?.schedule;
    if (path === '/api/control/discharge-slot') {
      // The save was accepted: any stale battery-mode error (e.g. a
      // previous stop/arm attempt that timed out) is superseded — the user
      // has just acted on it, so the banner and the Timed Export error
      // variant must clear instead of lingering until the next toggle.
      setBatteryModeError(null);
      setTimedExportArmFailed(false);
    }
    if (path === '/api/control/discharge-slot' && returnedSchedule) {
      // Apply the echoed desired schedule immediately. Physical readback may
      // intentionally remain empty while re-arm fallback is active, so the
      // editor must not wait for a snapshot that cannot contain the desired
      // values. Preserve the metadata from the initial GET until the next
      // explicit refresh.
      setTimedExportSchedule((previous) => ({
        ...(previous ?? {}),
        schedule_enabled: returnedSchedule.schedule_enabled,
        slots: returnedSchedule.slots,
      }));
      // Refresh machine state / fallback metadata as a best-effort follow-up;
      // the echoed schedule above remains the source of truth if this request
      // races with a stale response.
      try {
        const schedule = await loadTimedExportSchedule(mutationGeneration);
        if (schedule) {
          setTimedExportSchedule({
            ...schedule,
            schedule_enabled: returnedSchedule.schedule_enabled,
            slots: returnedSchedule.slots,
          });
        }
      } catch { /* schedule refresh is best-effort */ }
    }
  };


  /** Show a power control's error, replacing only that control's earlier one. */
  const showPowerControlError = (source: string, message: string) =>
    setPowerControlSaveErrors((current) => [
      ...current.filter((e) => e.source !== source),
      { source, message },
    ]);
  /**
   * Clear this control's error only: a confirmed save of one control mustn't
   * hide another's timeout or failure.
   */
  const clearPowerControlError = (source: string) =>
    setPowerControlSaveErrors((current) => current.filter((e) => e.source !== source));

  /**
   * Wait for the inverter to read a just-saved power control back. The POST
   * only means "queued"; the poll loop applies the write a few seconds later
   * (and a running Force Charge holds manual limit changes until it ends).
   * Records the outcome in the error banner and hands the slider back to the
   * inverter's value either way (for the limits, several percentages share one
   * register, so a kept draft could sit under the wrong label). Returns false
   * when the page was closed meanwhile, in which case nothing may be updated.
   */
  const confirmPowerControl = async (
    label: string,
    readBack: (snapshot: InverterSnapshot) => boolean,
    snapshotBeforeSave: InverterSnapshot | null,
    signal: AbortSignal,
    resetDraft: () => void,
    timeoutHint: string,
  ): Promise<boolean> => {
    const result = await waitForSnapshotReadback(
      readBack,
      snapshotBeforeSave,
      POWER_CONTROL_CONFIRM_TIMEOUT_MS,
      signal,
    );
    if (result === 'aborted') return false;
    if (result === 'timeout') {
      showPowerControlError(label, describeSaveFailure(new Error(
        `${label} was sent but the inverter has not confirmed it yet. ${timeoutHint}`,
      )));
    } else {
      clearPowerControlError(label);
    }
    resetDraft();
    return true;
  };

  /**
   * Save a power control (Minimum SOC, a charge or discharge limit, the active
   * power limit) and keep it pending until the inverter confirms. The abort
   * controller exists before the POST so a page closed while the request is
   * still in flight cancels the wait that would follow it.
   */
  const savePowerControl = async (
    label: string,
    path: string,
    body: Record<string, number>,
    readBack: (snapshot: InverterSnapshot) => boolean,
    setSaving: (saving: boolean) => void,
    resetDraft: () => void,
    timeoutHint = DEFAULT_CONFIRM_HINT,
  ) => {
    const controller = new AbortController();
    readbackWaitsRef.current.add(controller);
    setSaving(true);
    const snapshotBeforeSave = useInverterStore.getState().snapshot;
    try {
      await apiPost(path, body);
      if (!await confirmPowerControl(
        label,
        readBack,
        snapshotBeforeSave,
        controller.signal,
        resetDraft,
        timeoutHint,
      )) return;
    } catch (e: unknown) {
      if (controller.signal.aborted) return;
      console.warn(`${label} save failed:`, e);
      showPowerControlError(label, `${label} save failed: ${describeSaveFailure(e)}`);
      resetDraft();
    } finally {
      readbackWaitsRef.current.delete(controller);
    }
    setSaving(false);
  };

  const handleReserveSave = async () => {
    const soc = reserveSoc;
    await savePowerControl(
      'Minimum SOC',
      '/api/control/reserve',
      { soc },
      (snap) => snap.battery_reserve === soc,
      setReserveSaving,
      () => setDraftReserve(null),
      RESERVE_CONFIRM_HINT,
    );
  };

  const handleCutoffSave = async () => {
    const soc = cutoffSoc;
    await savePowerControl(
      'Battery Cutoff',
      '/api/control/battery-cutoff',
      { soc },
      (snap) => snap.battery_cutoff === soc,
      setCutoffSaving,
      () => setDraftCutoff(null),
    );
  };

  const handleChargeRateSave = async () => {
    if (chargeRate == null) return;
    const limit = percentToRawLimit(chargeRate, limitScale);
    await savePowerControl(
      'Charge Power Limit',
      '/api/control/charge-rate',
      { limit },
      (snap) => snap.charge_rate === limit,
      setChargeRateSaving,
      () => setDraftCharge(null),
      LIMIT_CONFIRM_HINT,
    );
  };

  const handleDischargeRateSave = async () => {
    if (dischargeRate == null) return;
    const limit = percentToRawLimit(dischargeRate, limitScale);
    await savePowerControl(
      'Discharge Power Limit',
      '/api/control/discharge-rate',
      { limit },
      (snap) => snap.discharge_rate === limit,
      setDischargeRateSaving,
      () => setDraftDischarge(null),
      LIMIT_CONFIRM_HINT,
    );
  };

  const handleActivePowerSave = async () => {
    if (activePowerRate == null) return;
    const rate = activePowerRate;
    await savePowerControl(
      'Inverter Active Power Limit',
      '/api/control/active-power-rate',
      { rate },
      (snap) => snap.active_power_rate === rate,
      setActivePowerSaving,
      () => setDraftActivePower(null),
    );
  };

  // Connection gate: when not connected, short-circuit the entire JSX so
  // none of the controls (and their stale-snapshot bindings) leak through.
  // Rendered at the top of the return so the rest of the component's
  // hooks remain unconditional below (React Rules of Hooks).
  if (!snapshot || connectionState !== 'connected') {
    return (
      <AwaitingConnection
        connectionState={connectionState}
        connectedHost={connectedHost}
        showRetry
        extraNote="Controls are disabled while the inverter is unreachable. They will reappear automatically once the connection is restored."
      />
    );
  }

  // A Gateway keeps its own copy of the schedule and battery settings and
  // doesn't pass them to the AIO (issue #428), so the backend refuses those
  // controls. Offer only what still works: the clock, and Reboot.
  if (!deviceHasBatteryControls(snapshot.device_type_code)) {
    return (
      <div className="flex flex-col gap-6 max-w-2xl mx-auto px-4 py-6">
        <section className="space-y-3">
          <h2 className="text-text-primary font-semibold text-lg">Gateway</h2>
          <p className="text-text-secondary text-sm">
            Battery controls aren&apos;t available here: connect HEM to the AIO to control the battery.{' '}
            <HelpTip label="Gateway battery controls">
              The Gateway keeps its own copy of the charge schedule and battery settings and
              doesn&apos;t pass changes on to the AIO, so a change made here would never reach the
              battery. Point HEM at the AIO&apos;s own address to see and change its schedule,
              reserve and power limits. Automations you&apos;ve set up wait until HEM is connected to
              the AIO again.
            </HelpTip>
          </p>
          <div className="grid grid-cols-3 gap-2 sm:gap-3">
            <ActionButton label="Sync Clock" icon="🕐" path="/api/control/sync-clock" />
          </div>
        </section>
        <GatewaySchedule snapshot={snapshot} />
        {developerMode && (
          <section className="space-y-4 border-t border-bg-elevated pt-4 mt-4">
            <div className="flex items-center gap-2">
              <h2 className="text-text-primary font-semibold text-lg">Developer Controls</h2>
              <span className="text-xs bg-amber-500/20 text-text-primary px-2 py-0.5 rounded-full font-medium">DEV</span>
            </div>
            <DongleWebPageSection />
            <RebootInverterSection />
          </section>
        )}
      </div>
    );
  }

  return (
    <div className="flex flex-col gap-6 max-w-2xl mx-auto px-4 py-6">
      <ScheduleResetBanner />
      {/* Section 1: Quick Actions */}
      <section className="space-y-3">
        <h2 className="text-text-primary font-semibold text-lg">Quick Actions</h2>
        <div className="grid grid-cols-4 gap-2 sm:gap-3">
          <div className="relative">
            <button
              type="button"
              onClick={handleForceCharge}
              disabled={forceChargePending != null
                || (!forceChargeActive && (forceDischargeActive || forceDischargePending != null))}
              aria-busy={forceChargePending != null}
              className={`w-full h-full flex flex-col items-center gap-1 sm:gap-2 p-2 sm:p-4 rounded-xl border transition disabled:opacity-50 ${forceChargeActive
                ? 'bg-green-900/30 border-green-500/40 hover:bg-green-900/50'
                : 'bg-bg-surface border-transparent hover:border-accent/40 hover:bg-bg-elevated'
              }`}
            >
              {forceChargePending != null ? (
                <span className="w-5 h-5 border-2 border-accent border-t-transparent rounded-full animate-spin" />
              ) : (
                <span className="text-xl sm:text-2xl">{forceChargeActive ? '⏹' : '☀️'}</span>
              )}
              <span className="text-text-primary text-xs sm:text-sm font-medium leading-tight text-center">
                {forceChargePending === 'start'
                  ? 'Starting Force Charge…'
                  : forceChargePending === 'stop'
                    ? 'Stopping Force Charge…'
                    : forceChargeActive ? 'Stop Charge' : 'Force Charge'}
              </span>
            </button>
          </div>
          <div className="relative">
            <button
              type="button"
              onClick={handleForceDischarge}
              disabled={forceDischargePending != null
                || (!forceDischargeActive && (forceChargeActive || forceChargePending != null))}
              aria-busy={forceDischargePending != null}
              className={`w-full h-full flex flex-col items-center gap-1 sm:gap-2 p-2 sm:p-4 rounded-xl border transition disabled:opacity-50 ${forceDischargeActive
                ? 'bg-green-900/30 border-green-500/40 hover:bg-green-900/50'
                : 'bg-bg-surface border-transparent hover:border-accent/40 hover:bg-bg-elevated'
              }`}
            >
              {forceDischargePending != null ? (
                <span className="w-5 h-5 border-2 border-accent border-t-transparent rounded-full animate-spin" />
              ) : (
                <span className="text-xl sm:text-2xl">{forceDischargeActive ? '⏹' : '⚡'}</span>
              )}
              <span className="text-text-primary text-xs sm:text-sm font-medium leading-tight text-center">
                {forceDischargePending === 'start'
                  ? 'Starting Force Discharge…'
                  : forceDischargePending === 'stop'
                    ? 'Stopping Force Discharge…'
                    : forceDischargeActive ? 'Stop Discharge' : 'Force Discharge'}
              </span>
            </button>
          </div>
          <div className="relative">
            <button
              type="button"
              onClick={handlePauseDischarge}
              disabled={pauseDischargePending != null}
              aria-busy={pauseDischargePending != null}
              className={`w-full h-full flex flex-col items-center gap-1 sm:gap-2 p-2 sm:p-4 rounded-xl border transition disabled:opacity-70 ${pauseDischargeActive
                ? 'bg-green-900/30 border-green-500/40 hover:bg-green-900/50'
                : 'bg-bg-surface border-transparent hover:border-accent/40 hover:bg-bg-elevated'
              }`}
            >
              {pauseDischargePending != null ? (
                <span className="w-5 h-5 border-2 border-accent border-t-transparent rounded-full animate-spin" />
              ) : (
                <span className="text-xl sm:text-2xl">{pauseDischargeActive ? '▶️' : '⏸️'}</span>
              )}
              <span className="text-text-primary text-xs sm:text-sm font-medium leading-tight text-center">
                {pauseDischargePending === 'pause'
                  ? 'Pausing Discharge…'
                  : pauseDischargePending === 'resume'
                    ? 'Resuming Discharge…'
                    : automatedPauseActive
                      ? dispatchHoldActive
                        ? loadLimiterActive || temperatureLimiterActive
                          ? 'Stop Automatic Pauses & Resume Discharge'
                          : 'Turn Off Dispatch Hold & Resume Discharge'
                        : loadLimiterActive && temperatureLimiterActive
                          ? 'Disable Limiters & Resume Discharge'
                          : 'Disable Limiter & Resume Discharge'
                      : currentMode === 'eco_paused' || manualPauseActive ? 'Resume Discharge' : 'Pause Discharge'}
              </span>
            </button>
          </div>
          <ActionButton
            label="Sync Clock"
            icon="🕐"
            path="/api/control/sync-clock"
          />
        </div>
        {manualPauseWaiting && pauseDischargePending == null && (
          <p className="text-text-secondary text-xs" role="status">
            Your pause is saved and starts as soon as the inverter can take it.
          </p>
        )}
        {dispatchHoldActive && (
          <p className="text-text-secondary text-xs" role="status" aria-label="Dispatch hold">
            The Intelligent Octopus Go hold has paused battery discharge while your car smart-charges.
            Resuming now turns the hold off; switch it back on from the Octopus page.
          </p>
        )}
        {forceChargeError && (
          <p className="text-red-400 text-xs" role="alert">{forceChargeError}</p>
        )}
        {forceDischargeError && (
          <p className="text-red-400 text-xs" role="alert">{forceDischargeError}</p>
        )}
        {pauseDischargeError && (
          <p className="text-red-400 text-xs" role="alert">{pauseDischargeError}</p>
        )}
        {(forceChargeActive || forceChargePending != null) && (
          <p className="text-text-secondary text-xs">
            Stop Force Charge before starting Force Discharge.
          </p>
        )}
        {(forceDischargeActive || forceDischargePending != null) && (
          <p className="text-text-secondary text-xs">
            Stop Force Discharge before starting Force Charge.
          </p>
        )}
      </section>

      {/* Section 2: Independent battery mechanisms */}
      <section className="space-y-3">
        <div className="flex items-center gap-3">
          <h2 className="text-text-primary font-semibold text-lg">Battery Mode</h2>
          {cosyActive && (
            <span className="text-xs text-battery font-semibold bg-battery/10 px-2 py-0.5 rounded-full flex items-center gap-1">
              <span className="inline-block w-1.5 h-1.5 bg-battery rounded-full animate-pulse" />
              Cosy Charging
            </span>
          )}
        </div>
        <CosyBlockedNotice
          blockedBy={snapshot?.cosy_blocked_by}
          enabled={snapshot?.cosy_enabled}
        />
        <AgileBlockedNotice
          blockedBy={snapshot?.agile_blocked_by}
          enabled={snapshot?.agile_enabled}
        />
        <div className="grid grid-cols-1 md:grid-cols-4 gap-2">
          <button
            type="button"
            onClick={handleEcoToggle}
            disabled={batteryModeApplying}
            aria-pressed={ecoEnabled}
            className={`px-3 py-3 rounded-lg border text-xs font-medium transition flex flex-col items-start gap-1 ${ecoEnabled
                ? 'bg-accent/20 border-accent text-accent'
                : 'bg-bg-surface border-transparent hover:border-accent/40 text-text-secondary'
              } disabled:opacity-50`}
          >
            <span className="flex items-center justify-center gap-2 w-full text-sm">
              {batteryModePending?.kind === 'eco' && <span className="inline-block w-3 h-3 border-2 border-current border-t-transparent rounded-full animate-spin" />}
              <b>{batteryModePending?.kind === 'eco' ? 'Applying…' : 'Eco'}</b>
            </span>
            <span className="text-[11px] text-text-secondary">Battery Covers Home Demand</span>
          </button>
          <button
            type="button"
            onClick={handleTimedChargeToggle}
            disabled={batteryModeApplying}
            aria-pressed={timedChargeEnabled}
            className={`px-3 py-3 rounded-lg border text-xs font-medium transition flex flex-col items-start gap-1 ${timedChargeEnabled
                ? 'bg-accent/20 border-accent text-accent'
                : 'bg-bg-surface border-transparent hover:border-accent/40 text-text-secondary'
              } disabled:opacity-50`}
          >
            <span className="flex items-center justify-center gap-2 w-full text-sm">
              {batteryModePending?.kind === 'timed_charge' && <span className="inline-block w-3 h-3 border-2 border-current border-t-transparent rounded-full animate-spin" />}
              <b>{batteryModePending?.kind === 'timed_charge' ? 'Applying…' : 'Timed Charge'}</b>
            </span>
            <span className="text-[11px] text-text-secondary">Performs Charge During Specified Time(s)</span>
          </button>
          {supportsTimedDischarge && (
            <button
              type="button"
              onClick={handleTimedDischargeToggle}
              disabled={batteryModeApplying || timedDischargeHeldByHem}
              aria-pressed={timedDischargeEnabled}
              title={timedDischargeHeldByHem
                ? `Discharge is being held by the ${nativePauseOwnerLabel ?? 'battery pause'}`
                : undefined}
              className={`px-3 py-3 rounded-lg border text-xs font-medium transition flex flex-col items-start gap-1 ${timedDischargeEnabled
                  ? 'bg-accent/20 border-accent text-accent'
                  : 'bg-bg-surface border-transparent hover:border-accent/40 text-text-secondary'
                } disabled:opacity-50`}
            >
              <span className="flex items-center justify-center gap-2 w-full text-sm">
                {batteryModePending?.kind === 'timed_discharge' && <span className="inline-block w-3 h-3 border-2 border-current border-t-transparent rounded-full animate-spin" />}
                <b>{batteryModePending?.kind === 'timed_discharge' ? 'Applying…' : 'Timed Discharge'}</b>
              </span>
              <span className="text-[11px] text-text-secondary">Only Allow Discharge During Specified Time</span>
            </button>
          )}
          <button
            type="button"
            onClick={handleTimedExportToggle}
            disabled={batteryModeApplying || timedExportButton.disabled}
            aria-pressed={timedExportEnabled}
            aria-label={timedExportButton.ariaLabel}
            data-variant={timedExportButton.variant}
            data-action={timedExportButton.action}
            className={`px-3 py-3 rounded-lg border text-xs font-medium transition flex flex-col items-start gap-1 ${timedExportButtonVariantClasses[timedExportButton.variant]
              } disabled:cursor-not-allowed`}
          >
            <span className="flex items-center justify-center gap-2 w-full text-sm">
              {timedExportButton.variant === 'pending' && <span className="inline-block w-3 h-3 border-2 border-current border-t-transparent rounded-full animate-spin" />}
              <b>{timedExportButton.label}</b>
            </span>
            <span className="text-[11px] text-text-secondary">Forces Battery Export During Specified Time(s)</span>
          </button>

        </div>
        {batteryModeApplying && (
          <InverterWriteProgress detail="Waiting for the inverter to confirm the mode change." />
        )}
        {batteryModeError && (
          <p className="text-red-400 text-xs" role="alert">{batteryModeError}</p>
        )}
        {supportsTimedDischarge && snapshot?.battery_pause_read_failing && (
          <p className="text-warning text-xs" role="status">
            HEM can&apos;t read the pause right now, so Timed Discharge may be out of date.
          </p>
        )}
        {timedDischargeHeldByHem && (
          <p className="text-text-secondary text-xs" role="status">
            Discharge is being held by the {nativePauseOwnerLabel ?? 'battery pause'}. Timed
            Discharge is unavailable until it resumes.
          </p>
        )}
        {!timedExportEnabled && !hasConfiguredTimedExportSlot && (
          <p className="text-text-secondary text-xs" role="status">
            Configure at least one discharge slot before enabling Timed Export.
          </p>
        )}
        {timedExportState === 'active_now' && (
          <p
            role="status"
            className="text-xs text-amber-200 bg-amber-900/20 border border-amber-700/30 rounded-lg px-3 py-2"
          >
            Timed Export is exporting now. Home load is supplied first; surplus power is exported.
            {nextTransition ? ` Eco resumes at ${nextTransition}.` : ''}
          </p>
        )}

        {/* Issue #289: Baseline / Current / Schedule state display */}
        <div className="grid grid-cols-1 md:grid-cols-3 gap-3 text-xs">
          {/* Baseline: Eco */}
          <div className="rounded-lg border border-bg-surface bg-bg-surface/50 p-3">
            <div className="text-text-secondary/70 text-[10px] uppercase tracking-wide mb-1">Baseline</div>
            <div className={`font-medium ${ecoState === 'active' ? 'text-green-400' : ecoState === 'temporarily_overridden' ? 'text-amber-400' : 'text-text-secondary'}`}>
              {formatEcoState(ecoState)}
            </div>
            {ecoState === 'temporarily_overridden' && timedExportState === 'active_now' && nextTransition && (
              <div className="text-text-secondary/60 text-[11px] mt-1">
                Home load is supplied first; surplus power is exported.
                <br />Eco resumes at {nextTransition}.
              </div>
            )}
          </div>

          {/* Current behaviour */}
          <div className="rounded-lg border border-bg-surface bg-bg-surface/50 p-3">
            <div className="text-text-secondary/70 text-[10px] uppercase tracking-wide mb-1">Current Behaviour</div>
            <div className="font-medium text-text-primary">
              {timedExportState === 'active_now' ? formatTimedExportState(timedExportState) :
               timedExportState === 'armed' ? formatTimedExportState(timedExportState) :
               timedExportState === 'entering' ? formatTimedExportState(timedExportState) :
               timedExportState === 'exiting' ? formatTimedExportState(timedExportState) :
               timedExportState === 'blocked_by_pause' ? formatTimedExportState(timedExportState) :
               timedExportState === 'error' ? formatTimedExportState(timedExportState) :
               batteryDisplay?.dischargePaused
                 ? `Discharge paused — ${batteryDisplay.ownerLabel}`
                 : ecoState === 'active' ? 'Eco — Covering Home Demand' :
               snapshot?.battery_state === 'charging' ? 'Charging' :
               snapshot?.battery_state === 'discharging' ? 'Demand Discharge' :
               'Eco'}
            </div>
            {timedExportState === 'active_now' && (
              <div className="text-text-secondary/60 text-[11px] mt-1">
                Exporting at maximum power
              </div>
            )}
            {timedExportState === 'blocked_by_pause' && (
              <div className="text-text-secondary/60 text-[11px] mt-1">
                Awaiting pause discharge end
              </div>
            )}
          </div>

          {/* Schedule state */}
          <div className="rounded-lg border border-bg-surface bg-bg-surface/50 p-3">
            <div className="text-text-secondary/70 text-[10px] uppercase tracking-wide mb-1">Schedule</div>
            <div className={`font-medium ${timedExportState === 'active_now' ? 'text-accent' : timedExportState === 'blocked_by_pause' ? 'text-amber-400' : 'text-text-primary'}`}>
              {formatTimedExportState(timedExportState)}
            </div>
            {timedExportState === 'configured' && nextTransition && (
              <div className="text-text-secondary/60 text-[11px] mt-1">
                Next export starts at {nextTransition}
              </div>
            )}
          </div>
        </div>
      </section>

      {/* Section 3: Charging Mode */}
      <CosyChargingSection
        mode={chargeMode}
        cosyActive={cosyActive}
        onModeChange={setChargeMode}
        onAuthoritativeModeChange={clearChargeModeOverride}
        onModeChangeFailed={clearChargeModeOverride}
      />

      {/*
        Visibility matrix for the three schedule sections below. The
        `chargeMode` is the user-facing charging-mode dropdown value;
        `agileOwnsCharge` and `agileOwnsDischarge` are derived from
        the active scope. Sections that Agile has taken over are
        hidden; the rest are shown, with `mode="agile_readonly"` on
        `ScheduleSlotEditor` when the schedule coexists with an
        Agile sub-mode (rendering them dimmed + labelled).

        - Standard mode: all three sections visible, fully editable.
        - Cosy mode: all three sections visible (Cosy owns the
          charge-side mechanism; the discharge schedules are
          independent inverter mechanisms per the existing
          `cosy_discharge_slots` design).
        - Agile (full): all three sections hidden (Agile owns both).
        - Agile — Charge only: Charge Schedule hidden; Timed
          Discharge and Discharge Schedule visible + greyed.
        - Agile — Discharge only: Timed Discharge and Discharge
          Schedule hidden; Charge Schedule visible + greyed.
      */}
      {(() => {
        const agileOwnsCharge = chargeMode === 'agile' || chargeMode === 'agile_charge';
        const agileOwnsDischarge = chargeMode === 'agile' || chargeMode === 'agile_discharge';
        const scheduleModeForSlots: 'normal' | 'agile_readonly' =
          chargeMode === 'agile_charge' || chargeMode === 'agile_discharge'
            ? 'agile_readonly'
            : 'normal';
        return (
          <>
      {/* Section 4: Charge Schedule */}
      {!cosyEnabled && !agileOwnsCharge && <section className="space-y-3">
        <h2 className="text-text-primary font-semibold text-lg">Charge Schedule</h2>
        <p className="text-text-secondary/60 text-xs">Please Allow Up To 10 Seconds for Changes to Save</p>
        <div className="space-y-3">
          {chargeSlots.map((slot, i) => (
            <Fragment key={`charge-${i}`}>
              {i === 0 &&
                (snapshot?.forecast_plan_auto_refresh === true ||
                  snapshot?.forecast_plan_auto_apply_enabled === true) && (
                <div
                  key="slot-1-planner-owned"
                  className="rounded-xl border border-accent/30 bg-accent/10 p-3 text-xs text-text-primary"
                  data-testid="charge-slot-1-planner-owned-banner"
                >
                  <div className="font-semibold mb-1">
                    Slot 1 Is Managed by the Forecast Plan{' '}
                    <HelpTip label="the Forecast plan managing Slot 1">
                      With auto-refresh or auto-apply enabled, the planner
                      re-sizes this slot from the live battery shortly before
                      each cheap period — and rewrites the charge rate back to
                      100% when it does. Manual edits here are applied, but the
                      next automatic apply will replace them.
                    </HelpTip>
                  </div>
                  The next automatic apply replaces manual edits to this slot.
                </div>
              )}
              {i === 1 && (
                <SlotScheduleWarnings slotOrdering={showSlotOrderingWarning} />
              )}
              <ScheduleSlotEditor
                slotIndex={i}
                slot={slot}
                onSave={handleSlotSave}
                showTargetSoc
                defaultTargetSoc={100}
                apiPath="/api/control/charge-slot"
                masterArmed={snapshot?.enable_charge === true}
                mode={scheduleModeForSlots}
                chargeLimit={inverterConnected && snapshotChargeShown != null && !(usesDirectPowerLimit && snapshotChargeShown === 0) ? {
                  limitPercent: snapshotChargeShown,
                  limitWatts: percentToWatts(snapshotChargeShown, maxBatteryPowerW),
                  capacityKwh: snapshot?.battery_capacity_kwh,
                  socPercent: snapshot?.soc,
                  nowMinute: currentInverterMinute,
                  otherSlots: chargeSlots.filter((other, j) => j !== i && isSlotConfigured(other)),
                  // Spread Charge lowers the limit for the plan's slot only.
                  limitBackAt: i === 0 && snapshot?.plan_charge_limit_back_at
                    ? formatClock(snapshot.plan_charge_limit_back_at * 1000)
                    : null,
                  managedBy: adaptiveOwnsChargeRate
                    ? 'Adaptive Charge'
                    : (snapshot?.forecast_plan_auto_refresh === true
                      || snapshot?.forecast_plan_auto_apply_enabled === true)
                      ? 'The Forecast plan'
                      : null,
                } : undefined}
              />
            </Fragment>
          ))}
        </div>
      </section>}

      {/* Section 5: Timed Discharge — portal-style pause-discharge inverse window.
          Visible in Cosy mode too: Cosy only owns the force-charge side
          (timed-charge window), and the pause-discharge window is an
          independent inverter mechanism, so the user can layer them
          (e.g. "force-charge 02:00–05:00, and only allow discharge
          16:00–19:00"). Hidden in Agile (full) and Agile — Discharge
          Only because those modes drive discharge from prices. Visible
          in Agile — Charge Only because charge-only doesn't touch the
          discharge side. Hidden on devices without the HR 300-359
          block (DC hybrids, three-phase, Gateway, EMS, PV inverter)
          since the pause registers don't exist there — see
          supportsTimedDischarge / lib/deviceCapabilities.ts. */}
      {!agileOwnsDischarge && supportsTimedDischarge && (
        <section className="space-y-3">
          <h2 className="text-text-primary font-semibold text-lg">Timed Discharge</h2>
          <p className="text-text-secondary/60 text-xs">
            Saving an enabled slot also enables Timed Discharge. Please allow up to 10 seconds for changes to save.
          </p>
          {snapshot?.battery_pause_read_failing && (
            <p className="text-warning text-xs" data-testid="timed-discharge-unreadable">
              HEM can&apos;t read the pause right now, so this may be out of date.
            </p>
          )}
          {timedDischargeHeldByHem ? (
            <p className="text-text-secondary text-xs" role="status">
              Discharge is being held by the {nativePauseOwnerLabel ?? 'battery pause'}. The
              Timed Discharge window is unavailable until it resumes.
            </p>
          ) : (
            <ScheduleSlotEditor
              slotIndex={0}
              slot={timedDischargeSlot}
              onSave={handleSlotSave}
              showTargetSoc={false}
              apiPath="/api/control/timed-discharge"
              masterArmed={timedDischargeEnabled}
              mode={scheduleModeForSlots}
            />
          )}
        </section>
      )}

      {/* Section 6: Timed Export / DC Discharge Schedule — visible in Cosy
          mode too: Cosy only owns the force-charge side, and
          enable_discharge (the schedule that drives Timed Export) is an
          independent inverter mechanism. The user can configure Timed Export
          windows while Cosy handles charging. Hidden in Agile (full) and
          Agile — Discharge Only because those modes drive discharge from
          prices. Visible in Agile — Charge Only because charge-only
          doesn't touch the discharge side. */}
      {!agileOwnsDischarge && (
        <section className="space-y-3">
          <h2 className="text-text-primary font-semibold text-lg">Timed Export</h2>
          <p className="text-text-secondary/60 text-xs">
            Saving an enabled slot also enables Timed Export. Please allow up to 10 seconds for changes to save.
          </p>
          <div className="space-y-3">
            {dischargeSlots.map((slot, i) => (
              <Fragment key={`discharge-${i}`}>
                {i === 1 && (
                  <SlotScheduleWarnings slotOrdering={showSlotOrderingWarning} />
                )}
                <ScheduleSlotEditor
                  slotIndex={i}
                  slot={slot}
                  onSave={handleSlotSave}
                  // Only show target SOC slider on models that support
                  // extended schedule slots (Gen3+ hybrid, three-phase,
                  // AIO, HV Gen3, Gen4). On AC-coupled/Gen1/Gen2 there
                  // is no register to write a per-slot or global discharge
                  // target SOC — the slider would silently do nothing.
                  showTargetSoc={maxDischargeSlots > 2}
                  apiPath="/api/control/discharge-slot"
                  mode={scheduleModeForSlots}
                />
              </Fragment>
            ))}
          </div>
          <ExportOnceCard
            maxDischargeSlots={maxDischargeSlots}
            dischargeSlots={dischargeSlots}
          />
        </section>
      )}
          </>
        );
      })()}

      {/* Section 6: Battery and Power Controls */}
      <section className="space-y-3">
        <h2 className="text-text-primary font-semibold text-lg">Battery and Power Controls</h2>
        {/* Optional charge cap (issue #426) */}
        <ChargeCapSection />
        {powerControlSaving && <InverterWriteProgress />}
        {powerControlSaveErrors.length > 0 && (
          <div
            role="alert"
            className="rounded-lg border border-red-500/40 bg-red-500/10 px-3 py-2 text-sm text-red-300 space-y-1"
          >
            {powerControlSaveErrors.map((e) => <p key={e.source}>{e.message}</p>)}
          </div>
        )}
        {/* EPS is deliberately a separate card so its switch cannot be mistaken
            for a master toggle controlling the settings below it. */}
        {supportsEps && (
          <div className="bg-bg-surface rounded-xl p-4 space-y-1">
              <div className="flex items-center justify-between">
                <div>
                  <span className="text-text-primary text-sm font-medium">Emergency Power Supply (EPS)</span>
                  <p className="text-text-secondary text-xs mt-0.5">
                    Enable Backup Power During Grid Outages
                  </p>
                </div>
                <Toggle
                  checked={epsEnabled}
                  onChange={() => void handleEpsToggle()}
                  disabled={epsWaitingForSnapshot}
                  ariaLabel="Emergency Power Supply"
                />
              </div>
              {epsWaitingForSnapshot && (
                <p className="text-accent text-xs" role="status">Updating EPS…</p>
              )}
              {epsError && <p className="text-red-400 text-xs" role="alert">{epsError}</p>}
            </div>
          )}
        <div className="bg-bg-surface rounded-xl p-4 space-y-5">
          {/* Quick Action Duration */}
          <div className="space-y-1">
            <div className="flex items-center justify-between">
              <div>
                <label
                  htmlFor="quick-action-duration"
                  className="text-text-secondary text-sm"
                >
                  Quick Action Duration
                </label>
                <p className="text-text-secondary text-xs mt-0.5">
                  How long the Quick Action force-charge / force-discharge slot
                  should run. Applies to both Quick Action buttons.
                </p>
              </div>
              <span className="font-mono text-text-primary text-sm">
                {formatDurationLabel(forceDurationMinutes)}
              </span>
            </div>
            <div className="flex items-center gap-3">
              <input
                id="quick-action-duration"
                type="range"
                min={0}
                max={FORCE_DURATION_SLIDER_MAX}
                step={1}
                value={durationToSliderPosition(forceDurationMinutes)}
                aria-valuemin={FORCE_DURATION_MIN}
                aria-valuemax={FORCE_DURATION_MAX}
                aria-valuenow={forceDurationMinutes}
                aria-valuetext={formatDurationLabel(forceDurationMinutes)}
                onChange={(e) => setForceDurationMinutes(sliderPositionToDuration(Number(e.target.value)))}
                onKeyDown={(e) => {
                  if (!['ArrowLeft', 'ArrowDown', 'ArrowRight', 'ArrowUp'].includes(e.key)) return;
                  e.preventDefault();
                  const direction = e.key === 'ArrowLeft' || e.key === 'ArrowDown' ? -1 : 1;
                  setForceDurationMinutes((minutes) =>
                    clampDurationMinutes(minutes + direction * FORCE_DURATION_STEP),
                  );
                }}
                className="flex-1"
              />
              <button
                onClick={async () => {
                  setForceDurationSaving(true);
                  try {
                    // Persist so the choice survives page reloads.
                    localStorage.setItem(FORCE_DURATION_STORAGE_KEY, String(forceDurationMinutes));
                  } finally {
                    setForceDurationSaving(false);
                  }
                }}
                disabled={forceDurationSaving}
                className="px-3 py-1.5 bg-accent/20 text-accent rounded-lg text-xs font-medium hover:bg-accent/30 transition disabled:opacity-50"
              >
                {forceDurationSaving ? '...' : 'Save'}
              </button>
            </div>
          </div>
          {/* Reserve SOC */}
          <div className="space-y-2">
            <div className="flex items-center justify-between">
              <label htmlFor="minimum-soc" className="text-text-secondary text-sm">
                Minimum SOC
              </label>
              <span className="font-mono text-text-primary text-sm">{reserveSoc}%</span>
            </div>
            <div className="flex items-center gap-3">
              <input
                id="minimum-soc"
                type="range"
                min={0}
                max={LOGARITHMIC_RANGE_MAX}
                step={1}
                value={logarithmicValueToPosition(reserveSoc, RESERVE_SOC_MIN, RESERVE_SOC_MAX)}
                aria-valuemin={RESERVE_SOC_MIN}
                aria-valuemax={RESERVE_SOC_MAX}
                aria-valuenow={reserveSoc}
                aria-valuetext={`${reserveSoc}%`}
                onChange={(e) => setDraftReserve(logarithmicPositionToValue(
                  Number(e.target.value),
                  RESERVE_SOC_MIN,
                  RESERVE_SOC_MAX,
                  RESERVE_SOC_STEP,
                ))}
                onKeyDown={(e) => {
                  if (!['ArrowLeft', 'ArrowDown', 'ArrowRight', 'ArrowUp'].includes(e.key)) return;
                  e.preventDefault();
                  const direction = e.key === 'ArrowLeft' || e.key === 'ArrowDown' ? -1 : 1;
                  setDraftReserve(Math.max(
                    RESERVE_SOC_MIN,
                    Math.min(RESERVE_SOC_MAX, reserveSoc + direction * RESERVE_SOC_STEP),
                  ));
                }}
                className="flex-1"
              />
              <button
                onClick={handleReserveSave}
                disabled={reserveSaving}
                className="px-3 py-1.5 bg-accent/20 text-accent rounded-lg text-xs font-medium hover:bg-accent/30 transition disabled:opacity-50"
              >
                {reserveSaving ? 'Applying…' : 'Save'}
              </button>
            </div>
          </div>

          {/* Battery Cutoff (#540, #542): every single-phase battery model */}
          {showBatteryCutoff && (
            <div className="space-y-2">
              <div className="flex items-center justify-between">
                <span className="flex items-center gap-1">
                  <label htmlFor="battery-cutoff" className="text-text-secondary text-sm">
                    Battery Cutoff
                  </label>
                  <HelpTip label="Battery Cutoff">
                    {cutoffIsEverydayFloor ? (
                      <>
                        Sets the inverter&apos;s Battery Cutoff: the SOC where it stops discharging
                        altogether, in every mode, including exports, Force Discharge and calibration.
                        It is separate from Minimum SOC, the level Eco mode keeps in reserve. This
                        inverter&apos;s firmware ignores Minimum SOC and drains down to the cutoff
                        instead, so set the cutoff to the lowest SOC you want the battery to reach.
                        HEM ends its own exports (Timed Export, Export Once and Saving Sessions) at
                        Minimum SOC or the cutoff, whichever is higher. Charging is not affected.
                        HEM won&apos;t set it below 4%.
                      </>
                    ) : (
                      <>
                        Sets the inverter&apos;s Battery Cutoff: the SOC where it stops discharging
                        altogether. Minimum SOC is the level it keeps while the grid is up. If the
                        grid fails and EPS takes over, the battery carries on below Minimum SOC down
                        to the cutoff, so the gap between the two is what&apos;s kept back for a
                        power cut. Keep the cutoff at or below Minimum SOC. Charging is not affected.
                        HEM won&apos;t set it below 4%.
                      </>
                    )}
                  </HelpTip>
                </span>
                <span data-testid="battery-cutoff-value" className="font-mono text-text-primary text-sm">
                  {cutoffShown == null ? '—' : `${cutoffShown}%`}
                </span>
              </div>
              <div className="flex items-center gap-3">
                <input
                  id="battery-cutoff"
                  type="range"
                  min={0}
                  max={LOGARITHMIC_RANGE_MAX}
                  step={1}
                  value={logarithmicValueToPosition(cutoffSoc, CUTOFF_SOC_MIN, CUTOFF_SOC_MAX)}
                  aria-valuemin={CUTOFF_SOC_MIN}
                  aria-valuemax={CUTOFF_SOC_MAX}
                  aria-valuenow={cutoffSoc}
                  aria-valuetext={`${cutoffSoc}%`}
                  onChange={(e) => setDraftCutoff(logarithmicPositionToValue(
                    Number(e.target.value),
                    CUTOFF_SOC_MIN,
                    CUTOFF_SOC_MAX,
                    1,
                  ))}
                  onKeyDown={(e) => {
                    if (!['ArrowLeft', 'ArrowDown', 'ArrowRight', 'ArrowUp'].includes(e.key)) return;
                    e.preventDefault();
                    const direction = e.key === 'ArrowLeft' || e.key === 'ArrowDown' ? -1 : 1;
                    setDraftCutoff(Math.max(
                      CUTOFF_SOC_MIN,
                      Math.min(CUTOFF_SOC_MAX, cutoffSoc + direction),
                    ));
                  }}
                  className="flex-1"
                />
                <button
                  onClick={handleCutoffSave}
                  // Unknown and untouched: Save would write 4% blind.
                  disabled={cutoffSaving || (inverterCutoff == null && draftCutoff == null)}
                  className="px-3 py-1.5 bg-accent/20 text-accent rounded-lg text-xs font-medium hover:bg-accent/30 transition disabled:opacity-50"
                >
                  {cutoffSaving ? 'Applying…' : 'Save'}
                </button>
              </div>
              <p className="text-text-secondary text-xs">
                {cutoffIsEverydayFloor
                  ? 'The inverter stops discharging at this SOC, even for exports'
                  : 'How low the battery can go in a power cut; Minimum SOC applies otherwise'}
              </p>
              {cutoffAboveMinimum && (
                <p className="text-warning text-xs">
                  Above Minimum SOC, so nothing is kept back for a power cut
                </p>
              )}
              {inverterCutoff != null && inverterCutoff < CUTOFF_SOC_MIN && (
                <p className="text-warning text-xs">
                  Reads below 4%; saving sets 4% or more
                </p>
              )}
            </div>
          )}

          {/* Charge Power Limit */}
          <div className="space-y-1">
            <div className="flex items-center justify-between">
              <span className="text-text-secondary text-sm">{isThreePhaseLimitModelDevice ? 'Three-Phase Charge Power Limit' : isAcCoupled ? 'AC Charge Power Limit' : 'Battery Charge Power Limit'}</span>
              <span className="font-mono text-text-primary text-sm">{chargeLimitLabel}</span>
            </div>
            <div className="flex items-center gap-3">
              <input
                type="range"
                min={rateDisplayMin}
                max={100}
                step={rateDisplayStep}
                value={chargeRate ?? rateDisplayMin}
                onChange={(e) => setDraftCharge({ value: Math.max(rateDisplayMin, Math.min(100, Number(e.target.value))), base: snapshotChargeRate })}
                disabled={adaptiveOwnsChargeRate}
                className="flex-1 disabled:opacity-50"
              />
              <button
                onClick={handleChargeRateSave}
                disabled={chargeRateSaving || adaptiveOwnsChargeRate}
                className="px-3 py-1.5 bg-accent/20 text-accent rounded-lg text-xs font-medium hover:bg-accent/30 transition disabled:opacity-50"
              >
                {chargeRateSaving ? 'Applying…' : 'Save'}
              </button>
            </div>
            <ChargeLimitReadout
              connected={inverterConnected}
              percent={snapshotChargeShown}
              watts={percentToWatts(snapshotChargeShown, maxBatteryPowerW)}
              receivedAtMs={snapshotReceivedAt}
            />
            {adaptiveOwnsChargeRate && (
              <p className="text-accent text-xs">
                {chargeMode === 'adaptive'
                  ? 'Controlled by Adaptive Charge. Switch to Standard mode to set this manually.'
                  : 'Adaptive Charge is restoring the previous manual limit.'}
              </p>
            )}
          </div>

          {/* Discharge Power Limit */}
          <div className="space-y-1">
            <div className="flex items-center justify-between">
              <span className="text-text-secondary text-sm">{isThreePhaseLimitModelDevice ? 'Three-Phase Discharge Power Limit' : isAcCoupled ? 'AC Discharge Power Limit' : 'Battery Discharge Power Limit'}</span>
              <span className="font-mono text-text-primary text-sm">{dischargeLimitLabel}</span>
            </div>
            <div className="flex items-center gap-3">
              <input
                type="range"
                min={rateDisplayMin}
                max={100}
                step={rateDisplayStep}
                value={dischargeRate ?? rateDisplayMin}
                onChange={(e) => setDraftDischarge({ value: Math.max(rateDisplayMin, Math.min(100, Number(e.target.value))), base: snapshotDischargeRate })}
                className="flex-1"
              />
              <button
                onClick={handleDischargeRateSave}
                disabled={dischargeRateSaving}
                className="px-3 py-1.5 bg-accent/20 text-accent rounded-lg text-xs font-medium hover:bg-accent/30 transition disabled:opacity-50"
              >
                {dischargeRateSaving ? 'Applying…' : 'Save'}
              </button>
            </div>
          </div>

          {/* Inverter Active Power Limit — HR 50 only. The 1000-range-layout
              families read this value back from HR 1002, which HEM does not
              write, so the control would snap back on save (issue #346). */}
          {supportsHr50ActivePowerRate && (
            <div className="space-y-1">
              <div className="flex items-center justify-between">
                <span className="text-text-secondary text-sm">Inverter Active Power Limit</span>
                <span className="font-mono text-text-primary text-sm whitespace-nowrap">{activePowerLabel}</span>
              </div>
              <div className="flex items-center gap-3">
                <input
                  type="range"
                  min={0}
                  max={100}
                  step={1}
                  value={activePowerRate ?? 100}
                  onChange={(e) => setDraftActivePower({ value: Number(e.target.value), base: snapshot?.active_power_rate })}
                  className="flex-1"
                />
                <button
                  onClick={handleActivePowerSave}
                  disabled={activePowerSaving}
                  className="px-3 py-1.5 bg-accent/20 text-accent rounded-lg text-xs font-medium hover:bg-accent/30 transition disabled:opacity-50"
                >
                  {activePowerSaving ? 'Applying…' : 'Save'}
                </button>
              </div>
            </div>
          )}
        </div>
        {developerMode && <DischargeFloorSection refreshKey={loadLimiterRefreshKey} />}
        {/* Load Discharge Limiter — always visible when battery is in Eco mode */}
        <LoadLimiterSection refreshKey={loadLimiterRefreshKey} />
        {/* Inverter Temperature Limiter */}
        <TemperatureLimiterSection refreshKey={loadLimiterRefreshKey} />
        {/* Auto Winter Mode */}
        <AutoWinterSection />
        {/* The inverter's own calibration, the normal option (issue #477) */}
        <BuiltInBatteryCalibration />
        {/* Guided battery calibration cycle (issue #418): developer mode only;
            a run already under way keeps its progress and Cancel */}
        <BatteryCalibrationCycle offerStart={developerMode} />
        {/* Developer Controls (dev mode only) */}
        {developerMode && (
          <section className="space-y-4 border-t border-bg-elevated pt-4 mt-4">
            <div className="flex items-center gap-2">
              <h2 className="text-text-primary font-semibold text-lg">Developer Controls</h2>
              <span className="text-xs bg-amber-500/20 text-text-primary px-2 py-0.5 rounded-full font-medium">DEV</span>
            </div>
            <DongleWebPageSection />
            <RebootInverterSection />
          </section>
        )}
      </section>
    </div>
  );
}
