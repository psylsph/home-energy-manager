/**
 * One derivation of what the battery is doing for every label and badge
 * (issue #529).
 *
 * `battery_state` is sign-only: during the old reserve-100 pause it reads
 * "charging" (the ~290 W top-up into the battery) and during the native
 * HR 318 pause it reads idle or a small discharge. The pause therefore wins
 * over the sign, except that a discharge pause doesn't stop charging: a real
 * charge under it (a charge slot, solar) still shows as Charging, unless the
 * reserve-100 top-up explains it. Every surface uses the same
 * owner wording so the Battery badge, the orbit/house battery node and the
 * Control page cannot drift.
 */

import type { InverterSnapshot } from './types';
import { hr318BlocksDischarge, inverterMinuteOfDay } from './ecoTimedExport';

export type BatteryDisplayState = 'charging' | 'discharging' | 'idle' | 'paused';

export interface BatteryDisplay {
  /** What to show: a pause wins over the sign-only `battery_state`. */
  state: BatteryDisplayState;
  /** Discharge is held, even when `state` shows a real charge under it. */
  dischargePaused: boolean;
  /** Pause source/owner whenever `dischargePaused`. */
  owner?: string;
  /** Title Case owner label, e.g. "Load Limiter". */
  ownerLabel?: string;
  /** Badge text: "Paused" for a pause, otherwise Charging/Discharging/Idle. */
  label: string;
}

/**
 * Charging above this under a discharge pause is a real charge, not the
 * pause's residual (the native pause measured about +56 W on real hardware).
 */
const NATIVE_PAUSE_CHARGE_FLOOR_W = 100;

/** Title Case labels for the pause sources the backend reports. */
const SOURCE_LABELS: Record<string, string> = {
  charge_cap: 'Charge Cap',
  load_limiter: 'Load Limiter',
  temperature_limiter: 'Temperature Limiter',
  dispatch_hold: 'Octopus Hold',
  manual_pause: 'Manual Pause',
  native_pause: 'Inverter Pause',
  reserve: 'Reserve',
  timed_discharge: 'Timed Discharge',
  charge_pause: 'Charge Pause',
};

/**
 * The native pause owners holding discharge. The charge cap shares HEM's
 * HR 318 record (issue #529) but pauses charging only, so it never makes
 * discharge HEM's and never stands in for the user's Timed Discharge.
 */
export function dischargePauseOwners(
  snapshot: Pick<InverterSnapshot, 'native_pause_owners'>,
): string[] {
  return (snapshot.native_pause_owners ?? []).filter((owner) => owner !== 'charge_cap');
}

/**
 * Whether HR 318's pause mode is HEM's own native pause (held, or being put
 * back) rather than the user's Timed Discharge. A reserve pause never touches
 * HR 318, so a reserve source leaves mode 2 the user's.
 */
export function hemHoldsPauseRegisters(
  snapshot: Pick<InverterSnapshot, 'native_pause_owners' | 'discharge_pause_source'>,
): boolean {
  return dischargePauseOwners(snapshot).length > 0 || snapshot.discharge_pause_source === 'native_pause';
}

export function pauseSourceLabel(source: string | null | undefined): string {
  if (!source) return 'Battery Pause';
  return SOURCE_LABELS[source] ?? source.replace(/_/g, ' ');
}

function signOnlyState(snapshot: InverterSnapshot): BatteryDisplayState {
  switch (snapshot.battery_state) {
    case 'charging':
      return 'charging';
    case 'discharging':
      return 'discharging';
    default:
      return 'idle';
  }
}

function labelFor(state: BatteryDisplayState): string {
  switch (state) {
    case 'charging':
      return 'Charging';
    case 'discharging':
      return 'Discharging';
    case 'paused':
      return 'Paused';
    default:
      return 'Idle';
  }
}

/**
 * What the battery is doing now, with a pause overlay.
 *
 * `minuteOfDay` is the inverter-local minute, injected by the caller/tests.
 * The fallbacks (`battery_mode === 'eco_paused'` and HR 318) keep older
 * backends — which do not send `native_pause_owners` yet — honest.
 */
export function batteryDisplayState(
  snapshot: InverterSnapshot,
  options?: { minuteOfDay?: number; now?: Date },
): BatteryDisplay {
  const now = options?.now ?? new Date();
  const minuteOfDay =
    options?.minuteOfDay ??
    inverterMinuteOfDay(snapshot) ??
    (now.getHours() * 60 + now.getMinutes());

  // The charge cap's owner pauses charging only; it is not a battery pause.
  const owners = dischargePauseOwners(snapshot);
  const source = snapshot.discharge_pause_source ?? null;

  const pausedByOwner =
    owners.length > 0 ||
    (source != null
      && source !== 'timed_discharge'
      && source !== 'native_pause'
      && source !== 'charge_pause'
      && source !== 'charge_cap');

  // Timed Discharge is the user's own discharge window: inside its demand
  // window the battery may discharge, outside it HR 318 pauses. The shared
  // helper knows which side of midnight the pause window is on.
  const pausedByRegister =
    (source === 'timed_discharge' || source === 'native_pause' || source == null)
    && hr318BlocksDischarge(snapshot, minuteOfDay);

  const paused = pausedByOwner
    || pausedByRegister
    || (source == null && snapshot.battery_mode === 'eco_paused');

  if (paused) {
    const owner = owners[0] ?? source ?? (snapshot.battery_mode === 'eco_paused' ? 'reserve' : 'native_pause');
    // A discharge pause doesn't stop charging, so a real charge shows
    // through. Only the old reserve-100 pause (read as Eco Paused) tops the
    // battery up itself; holding the reserve at the SOC tops nothing up.
    const topUp = snapshot.battery_mode === 'eco_paused';
    const realCharge = snapshot.battery_state === 'charging'
      && -snapshot.battery_power > NATIVE_PAUSE_CHARGE_FLOOR_W;
    const state: BatteryDisplayState = realCharge && !topUp ? 'charging' : 'paused';
    return {
      state,
      dischargePaused: true,
      owner,
      ownerLabel: pauseSourceLabel(owner),
      label: labelFor(state),
    };
  }

  const state = signOnlyState(snapshot);
  return { state, dischargePaused: false, label: labelFor(state) };
}
