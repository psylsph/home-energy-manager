import { isCarThresholdKw, MAX_THRESHOLD_KW, MIN_THRESHOLD_KW } from './carCharging';
import { formatSessionWindow } from './savingSessions';

/**
 * Pure helpers and types for the Forecast page (issue #283).
 *
 * Everything here is a transformation of the `GET /api/forecast` payload —
 * no fetching, no React — so the maths is unit-testable in isolation.
 */

export type ForecastSolarHour = {
  timestamp: number;
  kwh: number;
  band_low: number;
  band_high: number;
};

export type ForecastConsumptionHour = {
  hour: number;
  kwh: number;
  p25: number;
  p75: number;
};

/** One forward hour's predicted house load, after the temperature
 *  correction (issue #528). */
export type ForecastConsumptionPoint = {
  timestamp: number;
  kwh: number;
  p25: number;
  p75: number;
  temperature_c: number | null;
};

/** The fitted heating response behind the temperature correction. */
export type ForecastTemperatureFit = {
  base_temp_c: number;
  /** kWh per °C-day. */
  kwh_per_c_day: number;
  /** Distinct days with paired consumption and temperature. */
  days: number;
  /** Coldest-to-warmest daily mean temperature, °C. */
  temperature_spread_c: number;
};

export type ForecastBattery = {
  capacity_kwh: number;
  start_soc_pct: number;
  reserve_soc_pct: number;
  /** `reserve_soc_pct` is the Battery Cutoff, on firmware that ignores
   *  Minimum SOC (issue #541). Absent from older backends. */
  reserve_is_battery_cutoff?: boolean;
  hours: [number, number][];
  end_soc_pct: number;
  /** SOC projection with the inverter's CURRENTLY enabled schedule
   *  applied (issue #297); null when no slot would run — the line
   *  would then merely duplicate the Eco projection in `hours`. */
  with_current_schedule: [number, number][] | null;
};

/** Number of forward hours displayed by the Forecast page. */
export const FORECAST_HORIZON_HOURS = 72;

export type ForecastData = {
  generated_at: number;
  forecast_fetched_at: number | null;
  forecast_age_seconds: number | null;
  status: string[];
  performance_ratio: number | null;
  performance_ratio_days: number | null;
  solar: ForecastSolarHour[];
  solar_today_remaining_kwh: number;
  solar_tomorrow_kwh: number;
  consumption_weekday: ForecastConsumptionHour[];
  consumption_weekend: ForecastConsumptionHour[];
  consumption_days_observed: number;
  consumption_sufficient: boolean;
  /** Predicted house load for each forward hour, after the temperature
   *  correction when it is on (issue #528). Absent from older backends;
   *  consumers then fall back to the typical-day profiles. */
  consumption_hours?: ForecastConsumptionPoint[];
  /** The fitted heating response when the correction is on and fitted. */
  temperature_fit?: ForecastTemperatureFit | null;
  consumption_tomorrow_kwh: number;
  /** EV charging left out of the profile (issue #400), kWh over its
   *  window: from the charger's recorded power, and above the threshold.
   *  Absent from older backends. */
  consumption_excluded_ev_kwh?: number;
  consumption_excluded_above_kwh?: number;
  /** Car charging the Octopus dispatch log took out (issue #406), kWh. */
  consumption_excluded_dispatch_kwh?: number;
  battery: ForecastBattery | null;
  import_tomorrow_kwh: number;
  export_tomorrow_kwh: number;
  /** Planned Intelligent Octopus car charging per forecast hour (issue
   *  #406): only hours with car energy or a battery hold. Absent from older
   *  backends and plan history. */
  ev_dispatch_hours?: ForecastDispatchHour[];
  ev_dispatch_tomorrow_kwh?: number;
  dispatches_checked_at?: number | null;
  ev_dispatch_net_of_profile?: boolean;
  /** The planned car charges as Octopus gave them, by start. */
  ev_dispatch_windows?: ForecastDispatchWindow[];
};

/** One planned car charge. */
export type ForecastDispatchWindow = {
  start: number;
  end: number;
  /** Whether the battery is held while it runs. */
  held: boolean;
  /** A smart charge, billed at the off-peak rate (#434); a boost isn't. */
  smart?: boolean;
  /** Octopus's planned energy, when believable, kWh. */
  kwh: number | null;
};

/** One forecast hour's planned car charging. */
export type ForecastDispatchHour = {
  timestamp: number;
  /** The car's planned energy in the hour, kWh. */
  ev_kwh: number;
  /** Share of the hour the battery is held for a smart charge, 0 to 1. */
  held_fraction: number;
  /** The SOC the battery is topped up to while held (#434), when that's on. */
  charge_to_soc?: number;
};

/**
 * Map backend degradation codes to a human explanation. Unknown codes pass
 * through verbatim so a newer backend's codes stay visible on an older UI.
 */
export function forecastStatusMessages(status: string[]): string[] {
  return status.map((code) => {
    switch (code) {
      case 'weather_disabled':
        return 'Weather integration is off — enable it in Settings so solar forecasts can be fetched.';
      case 'no_coordinates':
        return 'No location configured — set a postcode or coordinates in Settings.';
      case 'no_forecast_data':
        return 'No forecast data yet.';
      case 'forecast_stale':
        return 'Solar forecast is out of date.';
      case 'solar_assumed_zero':
        return "HEM retries every 15 minutes and plans as if there's no sun until then.";
      case 'forecast_data_future':
        return "Solar forecast has a future fetch time — check this computer's clock.";
      case 'calibrating':
        return 'Solar model is still calibrating against your generation history; numbers are preliminary.';
      case 'insufficient_consumption_history':
        return 'Learning your consumption history — about a week of data is needed.';
      case 'temperature_correction_unavailable':
        return 'Temperature correction needs a week of paired usage and weather history.';
      case 'temperature_correction_no_spread':
        return 'The last few weeks were too mild to learn how your usage responds to cold.';
      case 'temperature_correction_no_response':
        return 'Your usage does not track outdoor temperature closely enough to correct it.';
      case 'temperature_forecast_missing':
        return 'No temperature forecast yet — the house-use prediction stays uncorrected.';
      case 'no_snapshot':
        return 'No inverter connection yet — the battery projection needs a live snapshot.';
      case 'no_battery_capacity':
        return 'Battery capacity unknown — connect to the inverter so it can be read.';
      case 'invalid_battery_configuration':
        return 'Battery projection unavailable — check the battery capacity and forecast efficiency settings.';
      case 'dispatches_stale':
        return "Octopus's planned car charging is out of date — the forecast leaves it out until it updates.";
      case 'dispatch_energy_unknown':
        return "Octopus didn't give a believable charge energy, so only the battery hold is planned.";
      case 'dispatch_load_not_added':
        return 'Planned car charging is left out: your usage history may already include the car.';
      default:
        return code;
    }
  });
}

export type SolarChartPoint = {
  timestamp: number;
  kwh: number;
  low: number;
  high: number;
};

/** The payload's solar hours to show as a prediction: none while the Planner
 *  stands in a day without sun for an out-of-date or missing forecast. */
export function forecastSolarHours(data: ForecastData): ForecastSolarHour[] {
  return solarAssumedZero(data) ? [] : data.solar;
}

function solarAssumedZero(data: ForecastData): boolean {
  return data.status.includes('solar_assumed_zero');
}

/** Chart-ready solar points with the band clamped at zero. */
export function toSolarChartData(points: ForecastSolarHour[]): SolarChartPoint[] {
  return points.map((p) => ({
    timestamp: p.timestamp,
    kwh: p.kwh,
    low: Math.max(0, p.band_low),
    high: Math.max(0, p.band_high),
  }));
}

export type BatteryChartPoint = { timestamp: number; soc: number };

/** Prepend the live SOC at the forecast's generation time so a chart
 *  built from `[timestamp, soc][]` pairs starts at "now". The stored
 *  forward hours are full FUTURE hours (elapsed ones are dropped by
 *  the query), so the first series point is the end of the first hour
 *  — a full hour's drain below the live SOC, which reads wrong next
 *  to the "Battery now" tile (user report: graph starting at 48% while
 *  the battery sat at 59%). Skipped when the anchor would not precede
 *  the first point (already anchored) or the series is empty. */
export function anchorSeriesAtNow(
  series: [number, number][],
  generatedAt: number,
  startValue: number,
): [number, number][] {
  if (series.length === 0 || generatedAt >= series[0][0]) {
    return series;
  }
  return [[generatedAt, startValue], ...series];
}

/** Re-label end-of-bucket series points with the instant each value
 *  actually holds. The simulation records the state AFTER each hourly
 *  bucket under the bucket-START timestamp, so a point labelled 23:00 is
 *  really the state at midnight. Drawn as-is, every hour's change lands
 *  one hour early on the chart — most visibly when a short charge window
 *  sits in the tail of a bucket and the "if charge enacted" line starts
 *  climbing well before the charge-start marker. Shifting each point
 *  +1 h puts every segment on the axis hour it actually depicts. */
export function relabelToStateInstants(
  series: [number, number][],
): [number, number][] {
  return series.map(([timestamp, value]) => [timestamp + 3600, value]);
}

/** Give the projection and the "if charge enacted" lines a shared vertex
 *  at the charge window's start instant, holding the uncharged SOC
 *  (linearly interpolated from the projection — before the window the
 *  what-if line IS the projection). Without it, the dashed line's single
 *  hour-bucket point makes it rise across the whole bucket, visibly ahead
 *  of the charge-start marker. A no-op when the window start is
 *  hour-aligned (the bucket boundary already holds the pre-charge state)
 *  or falls outside either series. */
export function insertChargeStartVertices(
  projection: [number, number][],
  withCharge: [number, number][],
  chargeStartTs: number,
): { projection: [number, number][]; withCharge: [number, number][] } {
  if (projection.length === 0 || withCharge.length === 0) {
    return { projection, withCharge };
  }
  const hasPointAt = (series: [number, number][]) =>
    series.some(([ts]) => ts === chargeStartTs);
  if (hasPointAt(projection) || hasPointAt(withCharge)) {
    return { projection, withCharge };
  }
  const within = (series: [number, number][]) =>
    chargeStartTs > series[0][0] && chargeStartTs < series[series.length - 1][0];
  if (!within(projection) || !within(withCharge)) {
    return { projection, withCharge };
  }
  const preChargeSoc = interpolateSeriesAt(projection, chargeStartTs);
  if (preChargeSoc == null) {
    return { projection, withCharge };
  }
  return {
    projection: insertVertexAt(projection, chargeStartTs, preChargeSoc),
    withCharge: insertVertexAt(withCharge, chargeStartTs, preChargeSoc),
  };
}

/** Linearly interpolate a `[timestamp, value][]` series at an instant
 *  bracketed by two of its points; null when not bracketed. */
function interpolateSeriesAt(
  series: [number, number][],
  ts: number,
): number | null {
  for (let i = 1; i < series.length; i++) {
    const [t0, v0] = series[i - 1];
    const [t1, v1] = series[i];
    if (ts >= t0 && ts <= t1 && t1 > t0) {
      return v0 + ((v1 - v0) * (ts - t0)) / (t1 - t0);
    }
  }
  return null;
}

/** Insert a `[ts, value]` point into a time-sorted series (a point at `ts`
 *  is assumed absent — callers check). */
function insertVertexAt(
  series: [number, number][],
  ts: number,
  value: number,
): [number, number][] {
  const out: [number, number][] = [];
  let inserted = false;
  for (const point of series) {
    if (!inserted && ts < point[0]) {
      out.push([ts, value]);
      inserted = true;
    }
    out.push(point);
  }
  if (!inserted) out.push([ts, value]);
  return out;
}

/** Chart-ready SOC projection points. */
export function toBatteryChartData(battery: ForecastBattery): BatteryChartPoint[] {
  return battery.hours.map(([timestamp, soc]) => ({ timestamp, soc }));
}

export type ConsumptionChartPoint = {
  timestamp: number;
  weekday: number | null;
  weekdayP25: number | null;
  weekdayP75: number | null;
  weekend: number | null;
  weekendP25: number | null;
  weekendP75: number | null;
  /** Planned car charging in the hour, kWh; null for none. */
  car?: number | null;
};

/** Tile weekday/weekend profiles onto the forward timestamps so the
 * Consumption chart shares the same x-axis, start time and horizon as the
 * other forecast charts. Only the profile matching each timestamp's local
 * day type is populated, leaving Recharts to break the other line.
 *
 * `hours` is the payload's forward series (issue #528): when an hour is
 * there it wins, so the chart shows the temperature-corrected load the
 * Planner actually simulates rather than the flat typical day. */
export function toConsumptionChartData(
  weekday: ForecastConsumptionHour[],
  weekend: ForecastConsumptionHour[],
  timestamps: number[],
  hours?: ForecastConsumptionPoint[],
): ConsumptionChartPoint[] {
  const byHour = (series: ForecastConsumptionHour[]) => {
    const map = new Map<number, ForecastConsumptionHour>();
    for (const c of series) map.set(c.hour, c);
    return map;
  };
  const weekdayByHour = byHour(weekday);
  const weekendByHour = byHour(weekend);
  const corrected = new Map<number, ForecastConsumptionPoint>();
  for (const point of hours ?? []) corrected.set(point.timestamp, point);
  return timestamps.map((ts) => {
    const date = new Date(ts * 1000);
    const isWeekend = date.getDay() === 0 || date.getDay() === 6;
    const c =
      corrected.get(ts) ??
      (isWeekend ? weekendByHour : weekdayByHour).get(date.getHours());
    return {
      timestamp: ts,
      weekday: isWeekend ? null : c?.kwh ?? 0,
      weekdayP25: isWeekend ? null : c?.p25 ?? 0,
      weekdayP75: isWeekend ? null : c?.p75 ?? 0,
      weekend: isWeekend ? c?.kwh ?? 0 : null,
      weekendP25: isWeekend ? c?.p25 ?? 0 : null,
      weekendP75: isWeekend ? c?.p75 ?? 0 : null,
    };
  });
}

/** Add each hour's planned car energy (issue #406) to the chart points. */
export function withCarCharging(
  points: ConsumptionChartPoint[],
  hours: ForecastDispatchHour[] | undefined,
): ConsumptionChartPoint[] {
  const byTimestamp = new Map<number, number>();
  for (const hour of hours ?? []) {
    if (Number.isFinite(hour.ev_kwh) && hour.ev_kwh > 0) {
      byTimestamp.set(hour.timestamp, hour.ev_kwh);
    }
  }
  return points.map((point) => ({ ...point, car: byTimestamp.get(point.timestamp) ?? null }));
}

/** "battery held", or the top-up (issue #434) when the hours it covers
 *  charge the battery. */
function heldHow(data: ForecastData, window: ForecastDispatchWindow): string {
  const target = (data.ev_dispatch_hours ?? []).find(
    (hour) =>
      hour.held_fraction > 0 &&
      hour.timestamp < window.end &&
      hour.timestamp + 3600 > window.start &&
      hour.charge_to_soc != null &&
      Number.isFinite(hour.charge_to_soc),
  )?.charge_to_soc;
  return target != null ? `battery topped up to ${Math.round(target)}%` : 'battery held';
}

/**
 * One line for the plan (issue #406): the next car charge as Octopus
 * planned it, in the Octopus page's format, and how many more there are.
 * Null without planned charges.
 */
export function carChargingNote(data: ForecastData): string | null {
  const windows = data.ev_dispatch_windows ?? [];
  const next = windows[0];
  if (!next) return null;
  const when = formatSessionWindow(
    new Date(next.start * 1000).toISOString(),
    new Date(next.end * 1000).toISOString(),
  );
  const energy =
    next.kwh != null && Number.isFinite(next.kwh) && next.kwh > 0
      ? `, ${next.kwh.toFixed(1)} kWh`
      : '';
  const how = next.held ? heldHow(data, next) : 'from the battery';
  const more = windows.length - 1;
  const tail = more > 0 ? ` ${more} more planned.` : '';
  return `Next car charge ${when}${energy}, ${how}.${tail}`;
}

const FORECAST_X_AXIS_TICK_INTERVAL_SECONDS = 12 * 60 * 60;
const FORECAST_Y_AXIS_TARGET_INTERVALS = 8;

export type ForecastYAxisScale = {
  max: number;
  ticks: number[];
};

/** Return dated x-axis ticks at 12-hour intervals (or `stepSeconds`),
 *  including both bounds. A step that could not advance falls back to 12 h. */
export function forecastXAxisTicks(
  start: number,
  end: number,
  stepSeconds: number = FORECAST_X_AXIS_TICK_INTERVAL_SECONDS,
): number[] {
  if (!Number.isFinite(start) || !Number.isFinite(end) || end < start) return [];
  const step =
    Number.isFinite(stepSeconds) && stepSeconds > 0
      ? stepSeconds
      : FORECAST_X_AXIS_TICK_INTERVAL_SECONDS;
  const ticks: number[] = [];
  for (let tick = start; tick <= end; tick += step) {
    ticks.push(tick);
  }
  if (ticks[ticks.length - 1] !== end) ticks.push(end);
  return ticks;
}

/** Format a forecast x-axis tick with the calendar date and local time. */
export function formatForecastXAxisTick(tsSeconds: number): string {
  const date = new Date(tsSeconds * 1000);
  const months = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun',
    'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
  return `${String(date.getDate()).padStart(2, '0')} ${months[date.getMonth()]} ${String(date.getHours()).padStart(2, '0')}:${String(date.getMinutes()).padStart(2, '0')}`;
}

/** Choose a clean, adaptive y-axis scale with evenly spaced ticks. */
export function forecastYAxisScale(dataMax: number): ForecastYAxisScale {
  if (!Number.isFinite(dataMax) || dataMax <= 0) {
    return { max: 1, ticks: [0, 0.2, 0.4, 0.6, 0.8, 1] };
  }

  const rawStep = dataMax / FORECAST_Y_AXIS_TARGET_INTERVALS;
  const magnitude = 10 ** Math.floor(Math.log10(rawStep));
  const normalized = rawStep / magnitude;
  const niceFactor = normalized <= 1 ? 1 : normalized <= 2 ? 2 : normalized <= 5 ? 5 : 10;
  const step = niceFactor * magnitude;
  const max = Math.ceil(dataMax / step) * step;
  const count = Math.round(max / step);
  const ticks = Array.from({ length: count + 1 }, (_, index) => {
    // Avoid labels such as 0.30000000000000004 when the step is fractional.
    return Number((index * step).toPrecision(12));
  });
  return { max, ticks };
}

/** Hourly timestamps starting at the current hour boundary, spanning
 *  `count` hours forward. Used when neither the solar series nor the
 *  battery projection provides timestamps (degraded, weather-off
 *  state) so the consumption chart still renders on a now-anchored
 *  axis instead of reverting to a midnight-anchored typical day. */
export function forwardHourTimestamps(count: number): number[] {
  const start = Math.floor(Date.now() / 1000 / 3600) * 3600;
  return Array.from({ length: count }, (_, i) => start + i * 3600);
}

/** The consumption chart's forward x-axis. The corrected series' own hours
 *  win when the payload has them: normally they are the solar axis, but
 *  when the solar chart is hidden (`solar_assumed_zero`) the battery
 *  projection's instants are an hour later, and plotting on those would miss
 *  every corrected point. Falls back to the shared forward axis, then to a
 *  now-anchored one. */
export function consumptionChartTimestamps(
  hours: ForecastConsumptionPoint[] | undefined,
  forwardTimestamps: number[],
  count: number,
): number[] {
  if (hours !== undefined && hours.length > 0) {
    return hours.map((point) => point.timestamp);
  }
  return forwardTimestamps.length > 0
    ? forwardTimestamps
    : forwardHourTimestamps(count);
}

export type TomorrowSummary = {
  solarKwh: number;
  consumptionKwh: number;
  surplusKwh: number;
  importKwh: number;
  startSocPct: number | null;
};

/** The "Tomorrow" summary card numbers. Surplus is the predicted export. */
export function tomorrowSummary(data: ForecastData): TomorrowSummary {
  return {
    // No prediction (shown as "—") while the Planner assumes no sun.
    solarKwh: solarAssumedZero(data) ? Number.NaN : data.solar_tomorrow_kwh,
    consumptionKwh: data.consumption_tomorrow_kwh,
    surplusKwh: data.export_tomorrow_kwh,
    importKwh: data.import_tomorrow_kwh,
    startSocPct: data.battery ? data.battery.start_soc_pct : null,
  };
}

// ---------------------------------------------------------------------------
// Planner (Phase 2)
// ---------------------------------------------------------------------------

export type PlannerChargeWindow = {
  /** "HH:MM" wall-clock start — the schedule may cross midnight. */
  start: string;
  /** "HH:MM" wall-clock end. */
  end: string;
  /** £/kWh inside the window. */
  rate: number;
  /** True when the start occurs on the day after the planner's `now`. */
  tomorrow: boolean;
};

export type ForecastChargeMarker = {
  kind: 'start' | 'end';
  timestamp: number;
};

/** Strict "HH:MM" → minute-of-day parser: two-digit, in-range hours and
 * minutes only. Shared by everything that reads planner window labels,
 * which are always zero-padded from the backend. */
function parseHhmmMinutes(value: string): number | null {
  const match = /^(\d{2}):(\d{2})$/.exec(value);
  if (!match) return null;
  const hour = Number(match[1]);
  const minute = Number(match[2]);
  return hour <= 23 && minute <= 59 ? hour * 60 + minute : null;
}

/** Return the start/end of the one planned charge occurrence visible on the
 * forecast's forward axis. The next occurrence is intentionally omitted:
 * the planner is recalculated from the next live SOC before it is applied. */
export function forecastChargeMarkers(
  generatedAt: number,
  window: PlannerChargeWindow,
): ForecastChargeMarker[] {
  const startMin = parseHhmmMinutes(window.start);
  const endMin = parseHhmmMinutes(window.end);
  if (startMin == null || endMin == null || endMin === startMin) return [];

  const horizonEnd = generatedAt + FORECAST_HORIZON_HOURS * 3600;
  const firstDate = new Date(generatedAt * 1000);
  firstDate.setHours(0, 0, 0, 0);
  if (window.tomorrow) firstDate.setDate(firstDate.getDate() + 1);

  const start = new Date(firstDate);
  start.setHours(Math.floor(startMin / 60), startMin % 60, 0, 0);
  const end = new Date(firstDate);
  end.setHours(Math.floor(endMin / 60), endMin % 60, 0, 0);
  if (endMin < startMin) end.setDate(end.getDate() + 1);
  const startTimestamp = start.getTime() / 1000;
  const endTimestamp = end.getTime() / 1000;
  const markers: ForecastChargeMarker[] = [];
  if (startTimestamp >= generatedAt && startTimestamp <= horizonEnd) {
    markers.push({ kind: 'start', timestamp: startTimestamp });
  }
  if (endTimestamp >= generatedAt && endTimestamp <= horizonEnd) {
    markers.push({ kind: 'end', timestamp: endTimestamp });
  }
  return markers;
}

/** Keep the hypothetical SOC line only through the start of the next
 * scheduled charge occurrence. The next occurrence will be recalculated
 * from a fresh live SOC, so extending tonight's result beyond that point
 * would imply a repeated charge that has not been planned. */
export function truncateSeriesAtNextChargeStart(
  series: [number, number][],
  generatedAt: number,
  window: PlannerChargeWindow,
): [number, number][] {
  const parseMinutes = (value: string): number | null => {
    const match = /^(\d{2}):(\d{2})$/.exec(value);
    if (!match) return null;
    const hour = Number(match[1]);
    const minute = Number(match[2]);
    return hour <= 23 && minute <= 59 ? hour * 60 + minute : null;
  };
  const startMin = parseMinutes(window.start);
  const endMin = parseMinutes(window.end);
  if (startMin == null || endMin == null || startMin === endMin) return series;

  const firstDate = new Date(generatedAt * 1000);
  firstDate.setHours(0, 0, 0, 0);
  if (window.tomorrow) firstDate.setDate(firstDate.getDate() + 1);
  const firstStart = new Date(firstDate);
  firstStart.setHours(Math.floor(startMin / 60), startMin % 60, 0, 0);
  if (firstStart.getTime() / 1000 < generatedAt) firstStart.setDate(firstStart.getDate() + 1);
  const nextStart = new Date(firstStart);
  nextStart.setDate(nextStart.getDate() + 1);
  const nextStartTimestamp = nextStart.getTime() / 1000;
  return series.filter(([timestamp]) => timestamp <= nextStartTimestamp);
}

/** How the Planner sizes the cheap-period charge (issue #359). */
export type PlanStrategy = 'min_soc' | 'hold_window' | 'cheapest';

export type PlanRecommendation =
  | {
      kind: 'charge';
      window: PlannerChargeWindow;
      /** AC kWh to draw from the grid during the next charge cycle. */
      kwh: number;
      /** The user's configured minimum-allowable SOC, %. */
      min_soc_pct: number;
      /** Lowest SOC in the uncharged projection, %. */
      observed_min_soc_pct: number;
      /** Lowest SOC across the hours the charge can influence, %. */
      after_min_soc_pct: number;
      /** Live snapshot SOC at the time the plan was computed, %. */
      current_soc_pct: number;
      rationale: string;
      /** Per-hour SOC trajectory when the recommended charge is applied
       *  during the next window, ending at the following cheap period, in the
       *  `[timestamp_unix, soc_pct]` shape used by the forecast
       *  payload's `battery.hours`. The Forecast tab's Battery
       *  projection chart draws it as a dashed line next to the
       *  solar-only projection so the user can see what enacting the
       *  recommendation actually does. Empty when the planner has
       *  nothing to offer (no_plan / no_charge_needed). */
      with_charge_series: [number, number][];
      /** Tomorrow's grid import under the recommended plan, kWh — the
       *  selected window's draw that falls tomorrow plus the residual
       *  import of tomorrow's what-if hours. Drives the Tomorrow
       *  "Expected import" tile so the tile agrees with the plan instead
       *  of the uncharged simulation. */
      import_tomorrow_with_charge_kwh: number;
      /** Tomorrow's grid export under the recommended plan, kWh. */
      export_tomorrow_with_charge_kwh: number;
      /** `hold_window` when the slot charges to a target and then holds
       *  the battery for the rest of the cheap window (issue #359). Absent
       *  for the minimum-SOC planner. */
      strategy?: PlanStrategy;
      /** The hold slot's target SOC, %. Absent for the minimum-SOC planner,
       *  whose slot always targets 100%. */
      slot_target_soc_pct?: number;
    }
  | {
      kind: 'no_charge_needed';
      /** The user's configured minimum-allowable SOC, %. */
      min_soc_pct: number;
      /** Lowest SOC in the projection — stays above the minimum. */
      observed_min_soc_pct: number;
      /** Live snapshot SOC at the time the plan was computed, %. */
      current_soc_pct: number;
      rationale: string;
    }
  | { kind: 'no_plan'; reason: string };

export type PlanApply = {
  charge_slot: {
    slot: 1;
    enabled: true;
    start_hour: number;
    start_minute: number;
    end_hour: number;
    end_minute: number;
    target_soc: number;
    charge_rate_percent: 100;
  };
  timed_charge: { enabled: true };
  /** Present when Spread Charge applies (issue #508): the slot above is the
   *  whole cheap window, and this is the limit to arm for it once Apply has
   *  written the slot. */
  spread?: {
    window_start: string;
    window_end: string;
    lowered_percent: number;
  };
} | null;

/** Export-slot advice (issue #283 stage 2): whether the battery can
 *  sell surplus energy into the export tariff's best window without
 *  breaking the plan's minimum-SOC floor. Read-only — there is no
 *  Apply path yet. Absent (or null) when the charge plan stood down. */
export type ExportAdvice =
  | {
      kind: 'export';
      window: { start: string; end: string; rate: number; tomorrow: boolean };
      /** AC kWh to sell during the window. */
      kwh: number;
      /** The user's configured minimum-allowable SOC, %. */
      min_soc_pct: number;
      /** Lowest SOC after the export across the charge cycle, %. */
      after_min_soc_pct: number;
      /** Estimated earnings, £ (kwh × window.rate). */
      earning: number;
      rationale: string;
      /** Per-hour SOC trajectory when the export is applied. */
      with_export_series: [number, number][];
    }
  | { kind: 'no_export'; reason: string };

/** What the Planner would do with the charge limit if it spread the charge
 *  across the cheap window (issue #483). With the setting on, Apply and the
 *  automatic plan lower the limit once the charge starts (issue #508).
 *  Absent with the setting off, also in plan history rows. */
export type SpreadAdvice =
  | {
      kind: 'spread';
      /** The limit, % of the inverter's maximum battery power. */
      rate_percent: number;
      rate_kw: number;
      target_soc_pct: number;
      kwh: number;
      /** When the charge should reach its target, HH:MM. */
      finish: string;
      /** When the same charge ends at full power, HH:MM. */
      full_rate_finish: string;
      full_rate_minutes: number;
      window_minutes: number;
      after_min_soc_pct: number;
      summary: string;
    }
  | {
      kind: 'full_rate';
      reason:
        | 'window_too_short'
        | 'not_worthwhile'
        | 'needs_full_rate'
        | 'adaptive_charge'
        | 'no_charge_rating'
        | 'needs_pack_size'
        | 'worse_trough';
      summary: string;
    };

export type PlanResponse = {
  recommendation: PlanRecommendation;
  apply: PlanApply;
  export?: ExportAdvice | null;
  /** How many cheap periods the import tariff has (issue #453); absent
   *  in plan history rows. */
  cheap_window_count?: number;
  spread?: SpreadAdvice;
};

/** How far above the inverter's reserve the forecasts floor the battery, where
 *  a cold one really stops (issue #479). Mirrors `RESERVE_MARGIN_PCT` in
 *  `forecast/simulate.rs`. */
export const RESERVE_MARGIN_PCT = 1;

/** Note shown under the Minimum battery level input explaining what a
 *  minimum of 0, or one at or below the inverter's reserve, means to the
 *  planner (issue #360). On firmware that ignores Minimum SOC the reserve is
 *  the Battery Cutoff, and the note says so (issue #541). */
export function minimumSocNote(
  minSocPct: number,
  reserveSocPct: number | null | undefined,
  reserveIsBatteryCutoff = false,
): string | null {
  if (minSocPct <= 0) {
    return 'At 0% the planner never charges from the grid — the battery runs on solar alone.';
  }
  if (reserveSocPct == null || !Number.isFinite(reserveSocPct) || reserveSocPct >= 100) {
    return null;
  }
  if (minSocPct > reserveSocPct + RESERVE_MARGIN_PCT) return null;
  const reserve = Math.round(reserveSocPct);
  const keeps = reserveIsBatteryCutoff
    ? `Your inverter stops discharging at its ${reserve}% Battery Cutoff`
    : `Your inverter keeps a ${reserve}% battery reserve`;
  return (
    `${keeps}, so at this level the planner only charges ` +
    'when the battery would otherwise run empty and draw from the grid before the next cheap period.'
  );
}

/** The slot target of a hold-through-window plan, % (issue #359; the
 *  cheapest-overall strategy shares the same charge-then-hold slot), or
 *  null for any other plan. Keyed on the strategy: a target alone doesn't
 *  make a plan a hold. */
export function holdTargetPct(rec: PlanRecommendation): number | null {
  if (rec.kind !== 'charge') return null;
  if (rec.strategy !== 'hold_window' && rec.strategy !== 'cheapest') return null;
  return rec.slot_target_soc_pct ?? null;
}

/** Whether a read-back slot target satisfies the requested one. A request
 *  of 100 means "no limit", which inverters report in different ways, so
 *  only an explicit target below 100 has to be read back (issue #359). */
export function chargeTargetReadBack(
  desiredTargetSoc: number,
  actualTargetSoc: number | undefined,
): boolean {
  return desiredTargetSoc >= 100 || actualTargetSoc === desiredTargetSoc;
}

/** The day word for a planned charge window (issue #468). Cheap windows
 *  aren't always overnight (Cosy has an afternoon one), so "Tonight" is
 *  only for a start this evening or in the small hours; a daytime start
 *  later today is "Today". Anything starting after the planner's `now`
 *  day is "Tomorrow". */
export function plannerWindowDay(window: PlannerChargeWindow): 'Today' | 'Tonight' | 'Tomorrow' {
  if (window.tomorrow) return 'Tomorrow';
  const startMin = parseHhmmMinutes(window.start);
  if (startMin != null && (startMin >= 18 * 60 || startMin < 6 * 60)) return 'Tonight';
  return 'Today';
}

/** Short headline for the Plan card. Degrades gracefully per kind. */
export function forecastPlanTitle(rec: PlanRecommendation): string {
  if (rec.kind === 'charge') {
    const when = plannerWindowDay(rec.window);
    const holdTarget = holdTargetPct(rec);
    if (holdTarget != null) {
      return `Cheap-period charge — ${when} ${rec.window.start}\u2013${rec.window.end}, to ${Math.round(holdTarget)}% then hold`;
    }
    return `Cheap-period charge — ${when} ${rec.window.start}\u2013${rec.window.end}, ${rec.kwh.toFixed(1)} kWh`;
  }
  if (rec.kind === 'no_charge_needed') {
    return `No charge needed — solar covers the day`;
  }
  return `Plan not ready yet — ${rec.reason}`;
}

/** Short headline for the export-advice card (issue #283 stage 2).
 *  Only the positive verdict gets a card; this mirrors the charge
 *  title's shape so the two cards read as a pair. */
export function forecastExportTitle(advice: ExportAdvice): string {
  if (advice.kind !== 'export') return '';
  const when = advice.window.tomorrow ? 'Tomorrow' : 'Today';
  return `Sell ${advice.kwh.toFixed(1)} kWh — ${when} ${advice.window.start}\u2013${advice.window.end}`;
}

/**
 * Wall-clock trigger time (HH:MM) for the plan's auto-apply: the cheap
 * window's start minus the user's lead minutes, wrapped at midnight
 * (a 02:00 window with a 30-minute lead triggers at 01:30; a 00:15
 * window with a 30-minute lead wraps to 23:45 the previous evening).
 * Returns null when it cannot produce a valid HH:MM label: a malformed
 * or out-of-range window label, or a lead that isn't a whole non-negative
 * number of minutes (e.g. a half-typed input) — callers fall back to a
 * lead-agnostic note instead of rendering a nonsense time.
 */
export function planAutoApplyTriggerLabel(
  windowStart: string,
  leadMinutes: number,
): string | null {
  const startMin = parseHhmmMinutes(windowStart);
  if (startMin == null) return null;
  if (!Number.isInteger(leadMinutes) || leadMinutes < 0) return null;
  const triggerMin = (((startMin - leadMinutes) % 1440) + 1440) % 1440;
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${pad(Math.floor(triggerMin / 60))}:${pad(triggerMin % 60)}`;
}

/** Parse the auto-apply lead-time input: whole minutes only. `Number('')`
 * is 0, which would read an emptied field as a zero lead (trigger fired at
 * the window's own start) — so anything that isn't plain digits (empty,
 * whitespace, signed, fractional, exponent notation) is rejected as null.
 * Shared by the save path and the plan-note rendering so the two guards
 * can't drift apart. */
export function parseLeadMinutes(value: string): number | null {
  return /^\d+$/.test(value.trim()) ? Number(value) : null;
}

/**
 * Decide whether the Forecast page should refetch `/api/forecast` and
 * `/api/forecast/plan` given a snapshot change.
 *
 * Triggers (any of):
 * - SOC changed by ≥ 1 percentage point (battery projection moves meaningfully),
 * - The charge / max-battery-power register changed (rate cap shifted),
 * - ≥ `FORECAST_REFRESH_INTERVAL_MS` have elapsed since the last refresh
 *   (safety net for slow-moving data sources like the consumption profile).
 *
 * Debounced by `MIN_REFRESH_INTERVAL_MS` so a flurry of WS snapshot
 * pushes doesn't refetch more than once every few seconds.
 *
 * `null` snapshots (inverter not connected yet) count as "no change".
 *
 * Issue #283.
 */
export const FORECAST_REFRESH_INTERVAL_MS = 30_000;
export const FORECAST_MIN_REFRESH_INTERVAL_MS = 5_000;
export const FORECAST_SOC_DELTA_PCT = 1;

export function shouldRefetchForecast(
  prevSocPct: number | null,
  newSocPct: number | null,
  lastRefetchMs: number,
  nowMs: number,
  prevMaxBatteryPowerW: number,
  newMaxBatteryPowerW: number,
): boolean {
  // First snapshot arrival or capability change is always a refetch.
  if (prevSocPct === null && newSocPct !== null) return true;
  if (prevMaxBatteryPowerW !== newMaxBatteryPowerW) return true;
  if (prevSocPct === null || newSocPct === null) return false;

  const socDelta = Math.abs(prevSocPct - newSocPct);
  if (socDelta >= FORECAST_SOC_DELTA_PCT) return true;

  // Safety-net periodic refresh AND the debounce floor.
  if (nowMs - lastRefetchMs < FORECAST_MIN_REFRESH_INTERVAL_MS) return false;
  if (nowMs - lastRefetchMs >= FORECAST_REFRESH_INTERVAL_MS) return true;

  return false;
}

/** Days of history the consumption profile is built from. */
export const CONSUMPTION_WINDOW_DAYS = 28;

/**
 * Parse the car charging threshold field: empty turns it off (null),
 * otherwise a number of kW within the limits.
 */
export function parseLoadAboveKw(
  text: string,
): { ok: true; kw: number | null } | { ok: false; error: string } {
  const trimmed = text.trim();
  if (trimmed === '') return { ok: true, kw: null };
  const kw = Number(trimmed);
  if (!Number.isFinite(kw) || !isCarThresholdKw(kw)) {
    return {
      ok: false,
      error: `Enter between ${MIN_THRESHOLD_KW} and ${MAX_THRESHOLD_KW} kW, or leave it empty`,
    };
  }
  return { ok: true, kw };
}

/** How much EV charging the prediction left out, or null for none. */
export function consumptionExclusionNote(data: ForecastData): string | null {
  const kwh =
    (data.consumption_excluded_ev_kwh ?? 0) +
    (data.consumption_excluded_above_kwh ?? 0) +
    (data.consumption_excluded_dispatch_kwh ?? 0);
  if (!(kwh >= 0.05)) return null;
  return `${kwh.toFixed(1)} kWh of EV charging left out of the last ${CONSUMPTION_WINDOW_DAYS} days`;
}
