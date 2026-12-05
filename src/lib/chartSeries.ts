import type { TimePoint } from './types';
import { FLOW_COLORS } from './energyFlow';

/**
 * Battery SOC on every chart: History, the Battery page and Power. A light
 * violet, since the old indigo was hard to read on the dark theme (issue #476).
 */
export const SOC_COLOR = '#A78BFA';

/**
 * Home / load on every chart (History and Power). The same blue as the Status
 * node and the Power nav accent, so home reads the same wherever it appears.
 * It replaces the old teal, which was too close to the green battery line on
 * the Power chart (issue #527).
 */
export const HOME_COLOR = FLOW_COLORS.home;

/**
 * Car charging on every chart (History and Power). A pink, deliberately clear
 * of the home blue, the SOC violet and the battery green — the old purple sat
 * barely a just-noticeable step from the home blue (issue #527 review).
 */
export const CAR_COLOR = '#EC4899';

export function getSeriesOpacity(muted: boolean): number {
  return muted ? 0.22 : 1;
}

/**
 * Arithmetic mean of a series' plotted values, ignoring gaps (issue #345).
 *
 * History buckets have a fixed width per range (see `resolve_history_window`
 * in the backend), so averaging the per-bucket values is equivalent to a
 * time-weighted mean over the window — not a raw reading count, which would
 * bias toward whichever period happened to record more often.
 *
 * `null`/`undefined` gaps (buckets with no reading for that field) and
 * non-finite values are skipped. An all-gap series returns `null` so the
 * caller can omit its average line entirely rather than draw one at zero.
 */
export function computeSeriesAverage(values: Array<number | null | undefined>): number | null {
  let sum = 0;
  let count = 0;
  for (const v of values) {
    if (typeof v === 'number' && Number.isFinite(v)) {
      sum += v;
      count += 1;
    }
  }
  return count === 0 ? null : sum / count;
}

/**
 * Unit-aware History chart value formatting, shared by the tooltip's live
 * values and its average read-outs so both use the same precision
 * (e.g. `£1.23`, `12.3 kWh`, `21.0 °C`, `350 W`).
 */
export function formatHistoryValue(value: number, unit: string): string {
  if (unit === '£') return `£${value.toFixed(2)}`;
  if (unit === 'kWh') return `${value.toFixed(1)} kWh`;
  if (unit === '°C') return `${value.toFixed(1)} °C`;
  return `${Math.round(value)} ${unit}`;
}

/**
 * Per-field spike detection thresholds. A point is considered a spike if its
 * value differs from both neighbors by more than the threshold while the
 * neighbors differ by less than half the threshold.
 */
export const SPIKE_THRESHOLDS: Record<string, number> = {
  soc: 15,
  solar_power: 4000,
  pv1_power: 4000,
  pv2_power: 4000,
  battery_power: 4000,
  grid_power: 4000,
  home_power: 4000,
  // Server-derived directional power magnitudes (split from battery_power /
  // grid_power before bucket aggregation). Same scale as their source field,
  // so the same 4000 W threshold applies.
  _charge_power: 4000,
  _discharge_power: 4000,
  _grid_import_power: 4000,
  _grid_export_power: 4000,
  // The car's estimated power is a fixed block (amps x volts, up to ~22 kW)
  // derived from already-sanitised home power, so a one-minute charge is
  // real, not a spike. The house series keeps the home_power threshold.
  _car_power: 25000,
  _home_excl_car_power: 4000,
  // Daily energy counters (kWh) — these are cumulative monotonic counters
  // used to derive cost via delta computation. Even a small corruption of
  // 3-5 kWh produces a ~£1 cost spike at standard tariff rates.
  // Threshold: 5 kWh is generous (10 kW sustained for 30 min), but tight
  // enough to catch the 10-50 kWh corruptions common from the dongle.
  today_solar_kwh: 5,
  today_import_kwh: 5,
  today_export_kwh: 5,
  today_charge_kwh: 5,
  today_discharge_kwh: 5,
  today_consumption_kwh: 5,
  home_energy_today_kwh: 5,
  // PV output as % of rated peak (issue #110). Instantaneous gauge, AVG is
  // correct. 20% spike threshold tolerates typical half-hour variation.
  pv1_pct: 20,
  pv2_pct: 20,
};

/**
 * Cumulative monotonic daily counters. These reset to ~0 at midnight and
 * otherwise only ever increase. A spike in such a counter must be repaired
 * by **carrying the previous value forward**, not by interpolating between
 * neighbours — interpolation would invent a value that is neither a real
 * reading nor monotonic, which corrupts any per-bucket delta/cost derived
 * from the counter. This mirrors the backend sanitizer, which falls back to
 * the previous reading when a `today_*_kwh` value is out of range.
 *
 * Identified by the `today_*_kwh` naming convention so newly-added daily
 * counters are handled automatically. `home_energy_today_kwh` is also
 * cumulative (integrated from `home_power` in the sanitizer) but uses a
 * different prefix, so it's matched explicitly. Instantaneous rates/gauges
 * (power, voltage, SOC) stay on interpolation, where a midpoint is the
 * least-bad estimate.
 */
export function isCumulativeField(field: string): boolean {
  return /^today_.*_kwh$/.test(field) || field === 'home_energy_today_kwh';
}

/**
 * Series the backend derives by integrating the daily counters against the
 * tariff, so they ramp up across the window just like the counters do. The
 * spike-repair predicate deliberately leaves them out (they're not raw
 * registers, and interpolating a corrupted cost point is the lesser evil),
 * but they are cumulative for the purposes of the average line.
 */
const CUMULATIVE_DERIVED_FIELDS = new Set([
  '_import_cost',
  '_import_energy_cost',
  '_import_standing_charge',
  '_export_income',
  // The car's running cost and server-integrated energy since midnight (issue #454).
  '_car_cost',
  '_car_energy_today',
  '_home_excl_car_energy_today',
]);

/**
 * Whether a series' mean over the selected window is worth showing
 * (issue #345).
 *
 * Instantaneous rates and gauges — power, SOC, voltage, temperature and the
 * derived differentials — answer "what was the typical value while I was
 * looking?", which is exactly what the average line is for. Cumulative series
 * (the daily `today_*_kwh` counters, `home_energy_today_kwh`, and the
 * server-integrated cost/income series) only ever climb from midnight to
 * their final total, so the mean of the plotted values is an artefact of
 * where the window happens to start and stop: it drifts with the range,
 * changes when midnight enters the window, and matches neither the daily
 * total nor an hourly rate. Those charts get no average line and no average
 * read-out in the tooltip.
 */
export function hasMeaningfulAverage(field: string): boolean {
  return !isCumulativeField(field) && !CUMULATIVE_DERIVED_FIELDS.has(field);
}

/**
 * Replace single-point spikes with the average of their neighbours. Shared
 * between the History page charts and any other chart that renders raw polled
 * series (e.g. the Battery tab's today-SOC chart). Keeps post-query spike
 * filtering consistent everywhere a series is drawn.
 *
 * For cumulative counters ([`isCumulativeField`]) a detected spike is instead
 * replaced by the last accepted value (carry-forward) so the series stays
 * monotonic. `lastGoodV` tracks that baseline; a detected spike carries it
 * forward unchanged, so across multiple isolated spikes each repair anchors
 * to the most recent good reading rather than inventing a value.
 */
export function removeSpikes(points: TimePoint[], field: string): TimePoint[] {
  if (points.length < 3) return points;
  const threshold = SPIKE_THRESHOLDS[field] ?? 4000;
  const cumulative = isCumulativeField(field);
  const result: TimePoint[] = [];
  // Baseline for cumulative carry-forward; updated on every accepted point.
  // (The detector only fires for isolated spikes whose neighbours agree, so
  // the previous raw point is always a real reading — lastGoodV just makes
  // the carry-forward explicit and robust.)
  let lastGoodV = points[0].v;
  for (let i = 0; i < points.length; i++) {
    if (i === 0 || i === points.length - 1) {
      result.push(points[i]);
      lastGoodV = points[i].v;
      continue;
    }
    const prev = points[i - 1];
    const cur = points[i];
    const next = points[i + 1];
    const dPrev = Math.abs(cur.v - prev.v);
    const dNext = Math.abs(cur.v - next.v);
    const dNeighbors = Math.abs(next.v - prev.v);
    if (dPrev > threshold && dNext > threshold && dNeighbors < threshold * 0.5) {
      const replacement = cumulative ? lastGoodV : (prev.v + next.v) / 2;
      result.push({ t: cur.t, v: replacement });
    } else {
      result.push(cur);
      lastGoodV = cur.v;
    }
  }
  return result;
}
