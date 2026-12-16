import { describe, it, expect } from 'vitest';
import {
  anchorSeriesAtNow,
  forecastXAxisTicks,
  forecastYAxisScale,
  forecastChargeMarkers,
  truncateSeriesAtNextChargeStart,
  formatForecastXAxisTick,
  forecastPlanTitle,
  plannerWindowDay,
  chargeTargetReadBack,
  holdTargetPct,
  minimumSocNote,
  planAutoApplyTriggerLabel,
  parseLeadMinutes,
  forecastStatusMessages,
  forwardHourTimestamps,
  consumptionChartTimestamps,
  insertChargeStartVertices,
  relabelToStateInstants,
  shouldRefetchForecast,
  toConsumptionChartData,
  toSolarChartData,
  toBatteryChartData,
  tomorrowSummary,
  forecastSolarHours,
  parseLoadAboveKw,
  consumptionExclusionNote,
  carChargingNote,
  withCarCharging,
} from '../../src/lib/forecast';
import type { ForecastData, ForecastBattery, PlanRecommendation } from '../../src/lib/forecast';

describe('forecastStatusMessages', () => {
  it('maps every documented degradation code to a human explanation', () => {
    const messages = forecastStatusMessages([
      'weather_disabled',
      'no_coordinates',
      'no_forecast_data',
      'calibrating',
      'insufficient_consumption_history',
      'no_snapshot',
      'no_battery_capacity',
      'invalid_battery_configuration',
      'forecast_stale',
      'forecast_data_future',
    ]);
    expect(messages).toHaveLength(10);
    expect(messages[0]).toMatch(/weather integration/i);
    expect(messages[1]).toMatch(/location/i);
    expect(messages[2]).toMatch(/no forecast data/i);
    expect(messages[3]).toMatch(/calibrat/i);
    expect(messages[4]).toMatch(/consumption history/i);
    expect(messages[5]).toMatch(/inverter/i);
    expect(messages[6]).toMatch(/battery/i);
    expect(messages[7]).toMatch(/battery projection|efficiency/i);
    expect(messages[8]).toMatch(/out of date/i);
    expect(messages[9]).toMatch(/future|refresh/i);
  });

  it('says HEM retries an old forecast and plans without sun meanwhile (issue #483)', () => {
    const [stale, missing, sunless] = forecastStatusMessages([
      'forecast_stale',
      'no_forecast_data',
      'solar_assumed_zero',
    ]);
    // There's no refresh button, so nothing may tell the user to refresh.
    // The retry is mentioned only on the line HEM sends while weather is on.
    expect(stale).not.toMatch(/refresh/i);
    expect(stale).toMatch(/out of date/i);
    expect(missing).toMatch(/no forecast data/i);
    for (const message of [stale, missing]) expect(message).not.toMatch(/retr/i);
    expect(sunless).toMatch(/every 15 minutes.*as if there's no sun/i);
    for (const message of [stale, missing, sunless]) {
      expect(message).not.toMatch(/_/);
      expect(message.split(/\s+/).length).toBeLessThanOrEqual(16);
    }
  });

  it('explains the planned car charging codes (issue #406)', () => {
    const [stale, unknown, notAdded] = forecastStatusMessages([
      'dispatches_stale',
      'dispatch_energy_unknown',
      'dispatch_load_not_added',
    ]);
    expect(stale).toMatch(/car charging.*out of date/i);
    expect(unknown).toMatch(/charge energy/i);
    expect(notAdded).toMatch(/history may already include/i);
    for (const message of [stale, unknown, notAdded]) {
      expect(message).not.toMatch(/_/);
    }
  });

  it('explains the temperature correction codes (issue #528)', () => {
    const [unavailable, noSpread, noResponse, missing] = forecastStatusMessages([
      'temperature_correction_unavailable',
      'temperature_correction_no_spread',
      'temperature_correction_no_response',
      'temperature_forecast_missing',
    ]);
    expect(unavailable).toMatch(/week of paired/i);
    expect(noSpread).toMatch(/too mild/i);
    expect(noResponse).toMatch(/does not track outdoor temperature/i);
    expect(missing).toMatch(/no temperature forecast/i);
    for (const message of [unavailable, noSpread, noResponse, missing]) {
      expect(message).not.toMatch(/_/);
      expect(message.split(/\s+/).length).toBeLessThanOrEqual(16);
    }
  });

  it('passes through unknown codes verbatim so new backend codes stay visible', () => {
    expect(forecastStatusMessages(['something_new'])).toEqual([
      'something_new',
    ]);
  });

  it('returns empty for a healthy payload', () => {
    expect(forecastStatusMessages([])).toEqual([]);
  });
});

describe('toConsumptionChartData', () => {
  // Timestamps built from a local Date so the test is timezone-independent.
  const ts = (y: number, m: number, d: number, h: number) =>
    new Date(y, m, d, h, 0, 0).getTime() / 1000;

  it('selects the weekday or weekend median profile for each forward date', () => {
    const weekday = [
      { hour: 6, kwh: 0.4, p25: 0.3, p75: 0.5 },
    ];
    const weekend = [
      { hour: 6, kwh: 1.4, p25: 1.2, p75: 1.6 },
    ];
    const points = toConsumptionChartData(weekday, weekend, [
      ts(2024, 5, 14, 6), // Friday
      ts(2024, 5, 15, 6), // Saturday
    ]);
    expect(points).toEqual([
      {
        timestamp: ts(2024, 5, 14, 6),
        weekday: 0.4,
        weekdayP25: 0.3,
        weekdayP75: 0.5,
        weekend: null,
        weekendP25: null,
        weekendP75: null,
      },
      {
        timestamp: ts(2024, 5, 15, 6),
        weekday: null,
        weekdayP25: null,
        weekdayP75: null,
        weekend: 1.4,
        weekendP25: 1.2,
        weekendP75: 1.6,
      },
    ]);
  });

  it('falls back to the matching profile’s zero values when an hour is absent', () => {
    const weekday = [{ hour: 2, kwh: 0.25, p25: 0.2, p75: 0.3 }];
    const day1 = ts(2024, 5, 15, 2);
    const day2 = ts(2024, 5, 17, 2);
    const points = toConsumptionChartData(weekday, [], [day1, day2]);
    expect(points[0].weekday).toBe(null);
    expect(points[1].weekday).toBe(0.25);
    expect(points[0].weekend).toBe(0);
    expect(points[1].timestamp).toBe(day2);
  });

  it('yields zeros for hours with no observed data', () => {
    const points = toConsumptionChartData(
      [{ hour: 6, kwh: 0.4, p25: 0.3, p75: 0.5 }],
      [],
      [ts(2024, 5, 15, 9)],
    );
    expect(points).toEqual([
      {
        timestamp: ts(2024, 5, 15, 9),
        weekday: null,
        weekdayP25: null,
        weekdayP75: null,
        weekend: 0,
        weekendP25: 0,
        weekendP75: 0,
      },
    ]);
  });

  it('returns an empty series when there are no forward timestamps', () => {
    expect(toConsumptionChartData([{ hour: 6, kwh: 1, p25: 1, p75: 1 }], [], [])).toEqual([]);
  });

  it('prefers the temperature-corrected forward hour when it is there (issue #528)', () => {
    const weekday = [{ hour: 6, kwh: 0.4, p25: 0.3, p75: 0.5 }];
    const weekend = [{ hour: 6, kwh: 1.4, p25: 1.2, p75: 1.6 }];
    const friday = ts(2024, 5, 14, 6);
    const saturday = ts(2024, 5, 15, 6);
    const points = toConsumptionChartData(weekday, weekend, [friday, saturday], [
      { timestamp: friday, kwh: 1.1, p25: 1.0, p75: 1.2, temperature_c: 2 },
      // No point for Saturday, so the weekend profile stays the fallback.
    ]);
    expect(points[0]).toEqual({
      timestamp: friday,
      weekday: 1.1,
      weekdayP25: 1.0,
      weekdayP75: 1.2,
      weekend: null,
      weekendP25: null,
      weekendP75: null,
    });
    expect(points[1]).toEqual({
      timestamp: saturday,
      weekday: null,
      weekdayP25: null,
      weekdayP75: null,
      weekend: 1.4,
      weekendP25: 1.2,
      weekendP75: 1.6,
    });
  });
});

describe('consumptionChartTimestamps', () => {
  it('keeps the corrected hours when the solar chart is hidden (issue #528)', () => {
    const hours = [
      { timestamp: 100, kwh: 1, p25: 0.9, p75: 1.1, temperature_c: 2 },
      { timestamp: 200, kwh: 1, p25: 0.9, p75: 1.1, temperature_c: 2 },
    ];
    // The battery chart's instants are an hour later; they must not become
    // the consumption axis, or every corrected point is missed.
    expect(consumptionChartTimestamps(hours, [4600, 8200], 3)).toEqual([100, 200]);
  });

  it('falls back to the shared axis, then to a now-anchored one', () => {
    expect(consumptionChartTimestamps(undefined, [4600, 8200], 3)).toEqual([4600, 8200]);
    const generated = consumptionChartTimestamps([], [], 2);
    expect(generated).toHaveLength(2);
    expect(generated[1] - generated[0]).toBe(3600);
    expect(generated[0] % 3600).toBe(0);
  });
});

describe('forecastXAxisTicks', () => {
  it('provides dated ticks every 12 hours across the 72-hour horizon', () => {
    const start = new Date(2026, 7, 31, 12, 0, 0).getTime() / 1000;
    const end = start + 72 * 3600;
    const ticks = forecastXAxisTicks(start, end);

    expect(ticks).toHaveLength(7);
    expect(ticks).toEqual(Array.from({ length: 7 }, (_, i) => start + i * 12 * 3600));
    expect(formatForecastXAxisTick(start)).toMatch(/31 Aug 12:00/);
  });

  it('takes a wider step so a long past view stays readable (issue #361)', () => {
    const start = 1_700_000_000;
    const end = start + 10 * 24 * 3600;
    const ticks = forecastXAxisTicks(start, end, 24 * 3600);
    expect(ticks).toHaveLength(11);
    expect(ticks[1] - ticks[0]).toBe(24 * 3600);
  });

  it('ignores a step that could never advance', () => {
    const start = 1_700_000_000;
    for (const step of [0, -3600, Number.NaN]) {
      expect(forecastXAxisTicks(start, start + 24 * 3600, step)).toEqual([
        start,
        start + 12 * 3600,
        start + 24 * 3600,
      ]);
    }
  });
});

describe('forecastYAxisScale', () => {
  it('chooses clean, evenly spaced ticks for both large and small ranges', () => {
    expect(forecastYAxisScale(27)).toEqual({
      max: 30,
      ticks: [0, 5, 10, 15, 20, 25, 30],
    });
    expect(forecastYAxisScale(30.01)).toEqual({
      max: 35,
      ticks: [0, 5, 10, 15, 20, 25, 30, 35],
    });
    expect(forecastYAxisScale(2.4)).toEqual({
      max: 2.5,
      ticks: [0, 0.5, 1, 1.5, 2, 2.5],
    });
  });
});

describe('forecastChargeMarkers', () => {
  it('returns only the next charge start and end markers', () => {
    const generatedAt = new Date(2026, 7, 31, 22, 0, 0).getTime() / 1000;
    const markers = forecastChargeMarkers(generatedAt, {
      start: '02:00',
      end: '03:36',
      rate: 0.09,
      tomorrow: true,
    });

    expect(markers).toHaveLength(2);
    expect(markers[0]).toEqual({
      kind: 'start',
      timestamp: new Date(2026, 8, 1, 2, 0, 0).getTime() / 1000,
    });
    expect(markers[1]).toEqual({
      kind: 'end',
      timestamp: new Date(2026, 8, 1, 3, 36, 0).getTime() / 1000,
    });
  });

  it('places the end marker on the following day for a cross-midnight window', () => {
    const generatedAt = new Date(2026, 7, 31, 22, 0, 0).getTime() / 1000;
    const markers = forecastChargeMarkers(generatedAt, {
      start: '23:30',
      end: '05:30',
      rate: 0.07,
      tomorrow: false,
    });

    expect(markers).toEqual([
      {
        kind: 'start',
        timestamp: new Date(2026, 7, 31, 23, 30, 0).getTime() / 1000,
      },
      {
        kind: 'end',
        timestamp: new Date(2026, 8, 1, 5, 30, 0).getTime() / 1000,
      },
    ]);
  });

  it('truncates the hypothetical series at the following charge start', () => {
    const generatedAt = new Date(2026, 7, 31, 19, 0, 0).getTime() / 1000;
    const firstStart = new Date(2026, 7, 31, 23, 30, 0).getTime() / 1000;
    const nextStart = new Date(2026, 8, 1, 23, 30, 0).getTime() / 1000;
    const series: [number, number][] = [
      [generatedAt, 12],
      [firstStart, 20],
      [nextStart, 30],
      [nextStart + 3600, 40],
    ];

    expect(
      truncateSeriesAtNextChargeStart(series, generatedAt, {
        start: '23:30',
        end: '05:30',
        rate: 0.07,
        tomorrow: false,
      }),
    ).toEqual(series.slice(0, 3));
  });
});

describe('forwardHourTimestamps', () => {
  it('generates hourly ascending timestamps starting at the current hour boundary', () => {
    const stamps = forwardHourTimestamps(48);
    expect(stamps).toHaveLength(48);
    expect(stamps[0] % 3600).toBe(0);
    for (let i = 1; i < stamps.length; i += 1) {
      expect(stamps[i] - stamps[i - 1]).toBe(3600);
    }
    // The first stamp is the current hour — never more than an hour ago.
    const nowSec = Date.now() / 1000;
    expect(nowSec - stamps[0]).toBeGreaterThanOrEqual(0);
    expect(nowSec - stamps[0]).toBeLessThan(3600);
  });
});

describe('toSolarChartData', () => {
  it('maps points with the band clamped at zero', () => {
    const points = toSolarChartData([
      { timestamp: 100, kwh: 2.0, band_low: 1.6, band_high: 2.4 },
      { timestamp: 200, kwh: 0.1, band_low: -0.05, band_high: 0.25 },
    ]);
    expect(points).toEqual([
      { timestamp: 100, kwh: 2.0, low: 1.6, high: 2.4 },
      { timestamp: 200, kwh: 0.1, low: 0, high: 0.25 },
    ]);
  });
});

describe('anchorSeriesAtNow', () => {
  it('prepends the live SOC at the forecast generation time so the chart starts at "now"', () => {
    // The stored forward hours are full future hours stamped at their
    // start; without an anchor the chart's left edge is the END of the
    // first hour — a full hour's drain below the live SOC (the user
    // report: graph starts at 48% while the battery is at 59%).
    const generatedAt = new Date(2024, 5, 15, 22, 45).getTime() / 1000;
    const firstHour = new Date(2024, 5, 15, 23, 0).getTime() / 1000;
    const anchored = anchorSeriesAtNow([[firstHour, 48.4]], generatedAt, 59);
    expect(anchored).toEqual([
      [generatedAt, 59],
      [firstHour, 48.4],
    ]);
  });

  it('keeps the series sorted when the anchor precedes everything', () => {
    const generatedAt = new Date(2024, 5, 15, 6, 0).getTime() / 1000;
    const h1 = new Date(2024, 5, 15, 7, 0).getTime() / 1000;
    const h2 = new Date(2024, 5, 15, 8, 0).getTime() / 1000;
    expect(anchorSeriesAtNow([[h1, 40], [h2, 35]], generatedAt, 62)).toEqual([
      [generatedAt, 62],
      [h1, 40],
      [h2, 35],
    ]);
  });

  it('does not prepend when the anchor would land after the first point (already anchored)', () => {
    const ts = new Date(2024, 5, 15, 9, 0).getTime() / 1000;
    expect(anchorSeriesAtNow([[ts, 50]], ts + 60, 50)).toEqual([[ts, 50]]);
  });

  it('returns an empty series unchanged', () => {
    expect(anchorSeriesAtNow([], 100, 50)).toEqual([]);
  });
});

describe('relabelToStateInstants', () => {
  it('moves each end-of-bucket point to the instant its value holds (+1 h)', () => {
    // The simulation records the state AFTER each hourly bucket under the
    // bucket-START timestamp — the point labelled 23:00 is really the
    // state at midnight. Drawn as-is, every hour's change lands one hour
    // early on the chart (user report: the dashed "if charge enacted"
    // line climbing before the charge-start marker).
    expect(relabelToStateInstants([[1000, 10], [4600, 20]])).toEqual([
      [4600, 10],
      [8200, 20],
    ]);
  });

  it('preserves values and order', () => {
    const series: [number, number][] = [
      [0, 5],
      [3600, 4.5],
      [7200, 3],
    ];
    expect(relabelToStateInstants(series).map(([, v]) => v)).toEqual([5, 4.5, 3]);
  });

  it('returns an empty series unchanged', () => {
    expect(relabelToStateInstants([])).toEqual([]);
  });
});

describe('insertChargeStartVertices', () => {
  // Tonight-style shape (user report): a 23:30–23:59 charge window sits in
  // the tail of the 23:00 hour bucket, so the raw series records the whole
  // charge under the 23:00 label. Left uncorrected the chart draws the
  // dashed "if charge enacted" line climbing from 22:00 — well before the
  // charge-start marker at 23:30. Times below are offsets from 22:00.
  const projection: [number, number][] = [
    [0, 76.3], // state at 23:00
    [3600, 73.4], // state at 24:00 (charge NOT applied in the projection)
    [7200, 70.6],
  ];
  const withCharge: [number, number][] = [
    [0, 76.3],
    [3600, 92.2], // the 23:30–23:59 charge lands inside the 23:00 bucket
    [7200, 89.3],
  ];
  const chargeStart = 3600 + 1800; // 23:30 as a true instant

  const lerpAt = (series: [number, number][], ts: number): number | null => {
    for (let i = 1; i < series.length; i++) {
      const [t0, v0] = series[i - 1];
      const [t1, v1] = series[i];
      if (ts >= t0 && ts <= t1 && t1 > t0) {
        return v0 + ((v1 - v0) * (ts - t0)) / (t1 - t0);
      }
    }
    return null;
  };

  it('keeps the if-charge line exactly on the projection until the window starts', () => {
    const { projection: proj, withCharge: dashed } = insertChargeStartVertices(
      relabelToStateInstants(projection),
      relabelToStateInstants(withCharge),
      chargeStart,
    );
    // Before the window start the dashed line must sit on the projection —
    // without the vertex it interpolates straight toward the post-charge
    // value and visibly rises ahead of the charge-start marker.
    for (const ts of [3600, 4050, 4500, 4950, chargeStart]) {
      expect(lerpAt(dashed, ts)).toBeCloseTo(lerpAt(proj, ts) ?? Number.NaN, 6);
    }
    // The lift appears only after the window start.
    expect(lerpAt(dashed, 7200)!).toBeGreaterThan(lerpAt(proj, 7200)!);
  });

  it('gives both lines a vertex at the window start holding the uncharged SOC', () => {
    const { projection: proj, withCharge: dashed } = insertChargeStartVertices(
      relabelToStateInstants(projection),
      relabelToStateInstants(withCharge),
      chargeStart,
    );
    // The projection interpolated at 23:30: 76.3 → 73.4, halfway.
    expect(lerpAt(dashed, chargeStart)).toBeCloseTo(74.85, 3);
    expect(proj.some(([ts]) => ts === chargeStart)).toBe(true);
    expect(dashed.some(([ts]) => ts === chargeStart)).toBe(true);
  });

  it('is a no-op when the window start is hour-aligned (a point already exists)', () => {
    const p = relabelToStateInstants(projection);
    const d = relabelToStateInstants(withCharge);
    const hourAlignedStart = 3600; // 23:00 — both lines already have it
    const { projection: proj, withCharge: dashed } = insertChargeStartVertices(
      p,
      d,
      hourAlignedStart,
    );
    expect(proj).toBe(p);
    expect(dashed).toBe(d);
  });

  it('leaves the series alone when the instant falls outside the projection', () => {
    const p = relabelToStateInstants(projection);
    const d = relabelToStateInstants(withCharge);
    const { projection: proj, withCharge: dashed } = insertChargeStartVertices(
      p,
      d,
      20000,
    );
    expect(proj).toBe(p);
    expect(dashed).toBe(d);
  });
});

describe('toBatteryChartData', () => {
  it('maps the hourly SOC series', () => {
    const battery: ForecastBattery = {
      capacity_kwh: 10,
      start_soc_pct: 50,
      reserve_soc_pct: 10,
      hours: [
        [100, 55],
        [200, 60],
      ],
      end_soc_pct: 60,
    };
    expect(toBatteryChartData(battery)).toEqual([
      { timestamp: 100, soc: 55 },
      { timestamp: 200, soc: 60 },
    ]);
  });

  it('returns empty for an empty series', () => {
    const battery: ForecastBattery = {
      capacity_kwh: 10,
      start_soc_pct: 50,
      reserve_soc_pct: 10,
      hours: [],
      end_soc_pct: 50,
    };
    expect(toBatteryChartData(battery)).toEqual([]);
  });
});

describe('tomorrowSummary', () => {
  const base: ForecastData = {
    generated_at: 1_700_000_000,
    forecast_fetched_at: 1_700_000_000,
    forecast_age_seconds: 0,
    status: [],
    performance_ratio: 0.8,
    performance_ratio_days: 12,
    solar: [],
    solar_today_remaining_kwh: 10,
    solar_tomorrow_kwh: 18.4,
    consumption_weekday: [],
    consumption_weekend: [],
    consumption_days_observed: 14,
    consumption_sufficient: true,
    consumption_tomorrow_kwh: 11.2,
    battery: {
      capacity_kwh: 9.5,
      start_soc_pct: 62,
      reserve_soc_pct: 15,
      hours: [[100, 70]],
      end_soc_pct: 70,
    },
    import_tomorrow_kwh: 1.1,
    export_tomorrow_kwh: 7.2,
  };

  it('derives the summary card numbers from the payload', () => {
    expect(tomorrowSummary(base)).toEqual({
      solarKwh: 18.4,
      consumptionKwh: 11.2,
      surplusKwh: 7.2,
      importKwh: 1.1,
      startSocPct: 62,
    });
  });

  it('shows no solar prediction while the Planner assumes no sun (issue #483)', () => {
    const sunless: ForecastData = {
      ...base,
      status: ['forecast_stale', 'solar_assumed_zero'],
      solar_tomorrow_kwh: 0,
      solar: [{ timestamp: 100, kwh: 0, band_low: 0, band_high: 0 }],
    };
    expect(Number.isNaN(tomorrowSummary(sunless).solarKwh)).toBe(true);
    expect(forecastSolarHours(sunless)).toEqual([]);
    expect(forecastSolarHours(base)).toBe(base.solar);
  });

  it('handles a payload without a battery projection', () => {
    const data: ForecastData = { ...base, battery: null };
    expect(tomorrowSummary(data).startSocPct).toBeNull();
    // Other numbers still derived.
    expect(tomorrowSummary(data).solarKwh).toBe(18.4);
  });
});

describe('forecastPlanTitle', () => {
  const charge: Extract<PlanRecommendation, { kind: 'charge' }> = {
    kind: 'charge',
    window: { start: '02:00', end: '05:00', rate: 0.09, tomorrow: true },
    kwh: 3.2,
    min_soc_pct: 20,
    observed_min_soc_pct: 4,
    after_min_soc_pct: 80,
    current_soc_pct: 50,
    rationale: 'Charge the battery in the cheap window.',
  };
  const noCharge: Extract<PlanRecommendation, { kind: 'no_charge_needed' }> = {
    kind: 'no_charge_needed',
    min_soc_pct: 20,
    observed_min_soc_pct: 80,
    current_soc_pct: 50,
    rationale: 'Sunny day — the battery fills from solar.',
  };
  const noPlan: Extract<PlanRecommendation, { kind: 'no_plan' }> = {
    kind: 'no_plan',
    reason: 'no battery projection',
  };

  it('renders a clear headline for each kind', () => {
    expect(forecastPlanTitle(charge)).toMatch(/^Cheap-period charge/);
    expect(forecastPlanTitle(charge)).not.toMatch(/overnight/i);
    expect(forecastPlanTitle(charge)).toMatch(/3\.2/);
    expect(forecastPlanTitle(noCharge)).toMatch(/^No charge needed/);
    expect(forecastPlanTitle(noPlan)).toMatch(/plan (unavailable|not ready)/i);
  });

  it('mentions the window hours', () => {
    expect(forecastPlanTitle(charge)).toMatch(/02:00/);
    expect(forecastPlanTitle(charge)).toMatch(/05:00/);
  });

  it('names the target for a hold-through-window plan (issue #359)', () => {
    const hold: Extract<PlanRecommendation, { kind: 'charge' }> = {
      ...charge,
      window: { start: '23:00', end: '06:00', rate: 0.07, tomorrow: false },
      kwh: 15,
      strategy: 'hold_window',
      slot_target_soc_pct: 75,
    };
    expect(forecastPlanTitle(hold)).toBe(
      'Cheap-period charge — Tonight 23:00\u201306:00, to 75% then hold',
    );
  });

  it('calls an afternoon window today, not tonight (issue #468)', () => {
    const afternoon: Extract<PlanRecommendation, { kind: 'charge' }> = {
      ...charge,
      window: { start: '13:00', end: '16:00', rate: 0.13, tomorrow: false },
      kwh: 10.7,
    };
    expect(forecastPlanTitle(afternoon)).toBe('Cheap-period charge — Today 13:00\u201316:00, 10.7 kWh');
    expect(
      forecastPlanTitle({ ...afternoon, window: { ...afternoon.window, tomorrow: true } }),
    ).toBe('Cheap-period charge — Tomorrow 13:00\u201316:00, 10.7 kWh');
  });

  it('keeps the minimum-SOC headline unchanged', () => {
    expect(forecastPlanTitle(charge)).toBe('Cheap-period charge — Tomorrow 02:00\u201305:00, 3.2 kWh');
  });
});

describe('plannerWindowDay (issue #468)', () => {
  const w = (start: string, tomorrow: boolean) => ({ start, end: '23:59', rate: 0.1, tomorrow });

  it('says Tomorrow for any window starting the next day', () => {
    expect(plannerWindowDay(w('13:00', true))).toBe('Tomorrow');
    expect(plannerWindowDay(w('23:30', true))).toBe('Tomorrow');
  });

  it('says Tonight only for evening and early-morning starts today', () => {
    expect(plannerWindowDay(w('18:00', false))).toBe('Tonight');
    expect(plannerWindowDay(w('23:30', false))).toBe('Tonight');
    expect(plannerWindowDay(w('04:00', false))).toBe('Tonight');
    expect(plannerWindowDay(w('05:59', false))).toBe('Tonight');
  });

  it('says Today for daytime starts', () => {
    expect(plannerWindowDay(w('06:00', false))).toBe('Today');
    expect(plannerWindowDay(w('13:00', false))).toBe('Today');
    expect(plannerWindowDay(w('17:59', false))).toBe('Today');
  });

  it('falls back to Today for an unreadable start', () => {
    expect(plannerWindowDay(w('soon', false))).toBe('Today');
  });
});

describe('shouldRefetchForecast', () => {
  it('refetches on a meaningful SOC change (>= 1 percentage point)', () => {
    expect(shouldRefetchForecast(50, 51, 0, 1000, 3000, 3000)).toBe(true);
    expect(shouldRefetchForecast(50, 50, 0, 1000, 3000, 3000)).toBe(false);
  });

  it('refetches when the rate caps change', () => {
    expect(shouldRefetchForecast(50, 50, 0, 1000, 3000, 5000)).toBe(true);
  });

  it('force-refreshes after the long interval (30 s)', () => {
    expect(shouldRefetchForecast(50, 50, 0, 30_001, 3000, 3000)).toBe(true);
    expect(shouldRefetchForecast(50, 50, 0, 29_999, 3000, 3000)).toBe(false);
  });

  it('debounces rapid changes (no more than once per 5 s)', () => {
    expect(shouldRefetchForecast(50, 50.4, 1000, 6000, 3000, 3000)).toBe(false);
    expect(shouldRefetchForecast(50, 51, 1000, 6000, 3000, 3000)).toBe(true);
  });

  it('treats null snapshots (no inverter yet) as "no change"', () => {
    expect(shouldRefetchForecast(null, null, 0, 1000, 3000, 3000)).toBe(false);
  });

  it('treats the first snapshot arrival as a refetch', () => {
    expect(shouldRefetchForecast(null, 50, 0, 1000, 3000, 3000)).toBe(true);
  });
});

describe('forecastPlanChargeRationale', () => {
  it('mentions the live current SOC so the user can see what drove the kWh ask', () => {
    const charge: Extract<PlanRecommendation, { kind: 'charge' }> = {
      kind: 'charge',
      window: { start: '00:30', end: '05:30', rate: 0.07, tomorrow: true },
      kwh: 5.7,
      min_soc_pct: 20,
      observed_min_soc_pct: 4,
      after_min_soc_pct: 46,
      current_soc_pct: 4,
      rationale:
        'Battery is at 4% now and tomorrow\'s solar is only expected to leave it at 46% by the end of the day. Charging 5.7 kWh in the 7.0p window (00:30–05:30) lifts it to 100% (about £0.40 of grid import).',
    };
    expect(charge.current_soc_pct).toBe(4);
    // The current SOC must appear so the user can confirm reactivity.
    expect(charge.rationale).toMatch(/4%/);
    // The window/£ numbers must too.
    expect(charge.rationale).toMatch(/5\.7 kWh/);
    expect(charge.rationale).toMatch(/7\.0p/);
    expect(charge.rationale).toMatch(/00:30/);
    expect(charge.rationale).toMatch(/05:30/);
  });
});

describe('planAutoApplyTriggerLabel', () => {
  it('subtracts the lead from the window start', () => {
    expect(planAutoApplyTriggerLabel('02:00', 30)).toBe('01:30');
  });

  it('wraps to the previous evening near midnight', () => {
    // A 00:15 window with a 30-minute lead must trigger at 23:45 the
    // evening before, not at a negative or wrapped-past time.
    expect(planAutoApplyTriggerLabel('00:15', 30)).toBe('23:45');
  });

  it('fires at the window start with a zero lead', () => {
    expect(planAutoApplyTriggerLabel('02:00', 0)).toBe('02:00');
  });

  it('rejects out-of-range or malformed window labels', () => {
    // Same strictness as the planner-label parser used for chart markers:
    // the backend only ever emits zero-padded in-range HH:MM, so anything
    // else must fall back to the generic note rather than render nonsense.
    expect(planAutoApplyTriggerLabel('10:60', 30)).toBeNull();
    expect(planAutoApplyTriggerLabel('24:00', 30)).toBeNull();
    expect(planAutoApplyTriggerLabel('2:00', 30)).toBeNull();
    expect(planAutoApplyTriggerLabel('abc', 30)).toBeNull();
    expect(planAutoApplyTriggerLabel('', 30)).toBeNull();
  });

  it('rejects leads that cannot produce a valid trigger label', () => {
    // A half-typed input must not render as "NaN:NaN" in the plan note.
    expect(planAutoApplyTriggerLabel('02:00', Number.NaN)).toBeNull();
    expect(planAutoApplyTriggerLabel('02:00', -5)).toBeNull();
    expect(planAutoApplyTriggerLabel('02:00', 12.5)).toBeNull();
  });
});

describe('parseLeadMinutes', () => {
  it('accepts plain whole-minute input, trimming whitespace', () => {
    expect(parseLeadMinutes('45')).toBe(45);
    expect(parseLeadMinutes('0')).toBe(0);
    expect(parseLeadMinutes(' 30 ')).toBe(30);
  });

  it('rejects emptied or partially typed input as null', () => {
    // Number('') is 0 — an emptied lead field must read as invalid, not as
    // a zero lead that would silently move the trigger to the window's own
    // start. Anything that isn't plain digits (empty, whitespace, signed,
    // fractional, exponent notation) is rejected.
    expect(parseLeadMinutes('')).toBeNull();
    expect(parseLeadMinutes('   ')).toBeNull();
    expect(parseLeadMinutes('-5')).toBeNull();
    expect(parseLeadMinutes('12.5')).toBeNull();
    expect(parseLeadMinutes('1e2')).toBeNull();
    expect(parseLeadMinutes('abc')).toBeNull();
  });
});

describe('minimumSocNote (issue #360)', () => {
  it('says a 0% minimum never charges from the grid', () => {
    expect(minimumSocNote(0, 4)).toBe(
      'At 0% the planner never charges from the grid — the battery runs on solar alone.',
    );
    expect(minimumSocNote(0, null)).toMatch(/never charges from the grid/);
  });

  it('explains a minimum at or below the reserve', () => {
    expect(minimumSocNote(4, 4)).toBe(
      'Your inverter keeps a 4% battery reserve, so at this level the planner only charges ' +
        'when the battery would otherwise run empty and draw from the grid before the next cheap period.',
    );
    expect(minimumSocNote(10, 15)).toMatch(/keeps a 15% battery reserve/);
  });

  it('names the Battery Cutoff where the firmware ignores Minimum SOC (#541)', () => {
    expect(minimumSocNote(4, 4, true)).toBe(
      'Your inverter stops discharging at its 4% Battery Cutoff, so at this level the planner only charges ' +
        'when the battery would otherwise run empty and draw from the grid before the next cheap period.',
    );
    expect(minimumSocNote(4, 4, false)).toMatch(/keeps a 4% battery reserve/);
    expect(minimumSocNote(20, 4, true)).toBeNull();
  });

  it('counts the point above the reserve where a cold battery stops (issue #479)', () => {
    // The forecasts floor at reserve + 1, so a minimum there behaves like one at the reserve.
    expect(minimumSocNote(5, 4)).toMatch(/keeps a 4% battery reserve/);
    expect(minimumSocNote(6, 4)).toBeNull();
  });

  it('stays quiet when the minimum is above the reserve', () => {
    expect(minimumSocNote(20, 4)).toBeNull();
    expect(minimumSocNote(6, 4)).toBeNull();
  });

  it('stays quiet without a usable reserve or with the battery paused at 100%', () => {
    expect(minimumSocNote(4, null)).toBeNull();
    expect(minimumSocNote(4, undefined)).toBeNull();
    expect(minimumSocNote(4, Number.NaN)).toBeNull();
    expect(minimumSocNote(20, 100)).toBeNull();
  });
});

describe('hold plans (issue #359 review)', () => {
  const charge: Extract<PlanRecommendation, { kind: 'charge' }> = {
    kind: 'charge',
    window: { start: '23:00', end: '06:00', rate: 0.07, tomorrow: false },
    kwh: 15,
    min_soc_pct: 20,
    observed_min_soc_pct: 4,
    after_min_soc_pct: 20,
    current_soc_pct: 30,
    rationale: 'why',
    with_charge_series: [],
    import_tomorrow_with_charge_kwh: 0,
    export_tomorrow_with_charge_kwh: 0,
  };

  it('reads the hold target from a hold plan only', () => {
    expect(holdTargetPct({ ...charge, strategy: 'hold_window', slot_target_soc_pct: 75 })).toBe(75);
    expect(holdTargetPct(charge)).toBeNull();
    // A target without the hold strategy is not presented as a hold.
    expect(holdTargetPct({ ...charge, slot_target_soc_pct: 75 })).toBeNull();
    expect(holdTargetPct({ ...charge, strategy: 'hold_window' })).toBeNull();
    expect(
      forecastPlanTitle({ ...charge, slot_target_soc_pct: 75 }),
    ).toBe('Cheap-period charge — Tonight 23:00\u201306:00, 15.0 kWh');
  });

  it('reads the target from a cheapest-overall plan too (issue #359)', () => {
    expect(holdTargetPct({ ...charge, strategy: 'cheapest', slot_target_soc_pct: 75 })).toBe(75);
    // Still null without a strategy, even with a target present.
    expect(holdTargetPct({ ...charge, slot_target_soc_pct: 75 })).toBeNull();
  });

  it('titles a cheapest-overall plan with its target', () => {
    expect(
      forecastPlanTitle({
        ...charge,
        window: { start: '23:00', end: '06:00', rate: 0.07, tomorrow: false },
        kwh: 15,
        strategy: 'cheapest',
        slot_target_soc_pct: 75,
      }),
    ).toBe('Cheap-period charge — Tonight 23:00\u201306:00, to 75% then hold');
  });

  it('only needs a target read back when one below 100 was requested', () => {
    expect(chargeTargetReadBack(100, 62)).toBe(true);
    expect(chargeTargetReadBack(75, 75)).toBe(true);
    expect(chargeTargetReadBack(75, 62)).toBe(false);
    expect(chargeTargetReadBack(75, undefined)).toBe(false);
  });
});

describe('parseLoadAboveKw', () => {
  it('turns an empty field off', () => {
    expect(parseLoadAboveKw('')).toEqual({ ok: true, kw: null });
    expect(parseLoadAboveKw('  ')).toEqual({ ok: true, kw: null });
  });

  it('accepts kW inside the limits', () => {
    expect(parseLoadAboveKw('3.5')).toEqual({ ok: true, kw: 3.5 });
    expect(parseLoadAboveKw('1')).toEqual({ ok: true, kw: 1 });
    expect(parseLoadAboveKw('25')).toEqual({ ok: true, kw: 25 });
  });

  it('refuses anything else', () => {
    for (const text of ['0.5', '26', 'abc', '-3']) {
      const parsed = parseLoadAboveKw(text);
      expect(parsed.ok).toBe(false);
      if (!parsed.ok) expect(parsed.error).toMatch(/between 1 and 25 kW/);
    }
  });
});

describe('consumptionExclusionNote', () => {
  const data = {
    consumption_excluded_ev_kwh: 0,
    consumption_excluded_above_kwh: 0,
  } as ForecastData;

  it('says nothing when nothing was left out, or for an older backend', () => {
    expect(consumptionExclusionNote(data)).toBeNull();
    expect(consumptionExclusionNote({ ...data, consumption_excluded_ev_kwh: 0.01 })).toBeNull();
    expect(consumptionExclusionNote({} as ForecastData)).toBeNull();
  });

  it('adds the charger and threshold figures together', () => {
    expect(
      consumptionExclusionNote({
        ...data,
        consumption_excluded_ev_kwh: 10.04,
        consumption_excluded_above_kwh: 4.2,
      }),
    ).toBe('14.2 kWh of EV charging left out of the last 28 days');
  });

  it('counts the car charging the Octopus dispatch log took out', () => {
    expect(
      consumptionExclusionNote({
        ...data,
        consumption_excluded_ev_kwh: 1,
        consumption_excluded_above_kwh: 2,
        consumption_excluded_dispatch_kwh: 3.04,
      }),
    ).toBe('6.0 kWh of EV charging left out of the last 28 days');
    expect(
      consumptionExclusionNote({ consumption_excluded_dispatch_kwh: 7 } as ForecastData),
    ).toBe('7.0 kWh of EV charging left out of the last 28 days');
  });
});

describe('withCarCharging', () => {
  const point = (timestamp: number) => ({
    timestamp,
    weekday: 0.5,
    weekdayP25: 0.4,
    weekdayP75: 0.6,
    weekend: null,
    weekendP25: null,
    weekendP75: null,
  });

  it("adds each hour's planned car energy by timestamp", () => {
    const points = withCarCharging([point(0), point(3600), point(7200)], [
      { timestamp: 3600, ev_kwh: 3.5, held_fraction: 1 },
      // An hour off the chart's axis is ignored.
      { timestamp: 99_999, ev_kwh: 7, held_fraction: 1 },
    ]);
    expect(points.map((p) => p.car)).toEqual([null, 3.5, null]);
    expect(points[1].weekday).toBe(0.5);
  });

  it('leaves hours with only a hold, or nonsense figures, without a bar', () => {
    const points = withCarCharging([point(0), point(3600), point(7200)], [
      { timestamp: 0, ev_kwh: 0, held_fraction: 1 },
      { timestamp: 3600, ev_kwh: Number.NaN, held_fraction: 0 },
      { timestamp: 7200, ev_kwh: -1, held_fraction: 0 },
    ]);
    expect(points.map((p) => p.car)).toEqual([null, null, null]);
  });

  it('draws no car for an older payload without dispatch hours', () => {
    expect(withCarCharging([point(0)], undefined).map((p) => p.car)).toEqual([null]);
  });
});

describe('carChargingNote', () => {
  // Summer, so UK time is UTC + 1 (the Octopus page's format and zone).
  const utc = (iso: string) => Date.parse(iso) / 1000;
  const data = (
    windows: { start: number; end: number; held: boolean; kwh: number | null }[] | undefined,
  ) => ({ status: [], ev_dispatch_windows: windows }) as unknown as ForecastData;

  it('says nothing without planned charges, or for an older backend', () => {
    expect(carChargingNote(data(undefined))).toBeNull();
    expect(carChargingNote(data([]))).toBeNull();
  });

  it('gives the next charge in UK time with its energy and hold', () => {
    expect(
      carChargingNote(
        data([
          {
            start: utc('2026-06-15T18:30:00Z'),
            end: utc('2026-06-15T19:00:00Z'),
            held: true,
            kwh: 3.5,
          },
          {
            start: utc('2026-06-15T19:30:00Z'),
            end: utc('2026-06-15T20:00:00Z'),
            held: false,
            kwh: 3.5,
          },
        ]),
      ),
    ).toBe('Next car charge Mon 15 Jun, 19:30–20:00, 3.5 kWh, battery held. 1 more planned.');
  });

  it('says the battery is topped up when the held hours charge it', () => {
    const start = utc('2026-06-15T13:00:00Z');
    const window = { start, end: start + 3600, held: true, kwh: null };
    const withHours = (hours: unknown[]) =>
      ({ status: [], ev_dispatch_windows: [window], ev_dispatch_hours: hours }) as unknown as ForecastData;
    expect(
      carChargingNote(
        withHours([{ timestamp: start, ev_kwh: 0, held_fraction: 1, charge_to_soc: 85 }]),
      ),
    ).toBe('Next car charge Mon 15 Jun, 14:00–15:00, battery topped up to 85%.');
    // Without the top-up, or for another hour, it's just held.
    expect(
      carChargingNote(withHours([{ timestamp: start, ev_kwh: 0, held_fraction: 1 }])),
    ).toBe('Next car charge Mon 15 Jun, 14:00–15:00, battery held.');
    expect(
      carChargingNote(
        withHours([
          { timestamp: start + 7200, ev_kwh: 0, held_fraction: 1, charge_to_soc: 100 },
        ]),
      ),
    ).toBe('Next car charge Mon 15 Jun, 14:00–15:00, battery held.');
  });

  it('says a boost runs from the battery and leaves out an unknown energy', () => {
    const boost = (kwh: number | null) =>
      data([
        { start: utc('2026-06-15T18:00:00Z'), end: utc('2026-06-15T19:00:00Z'), held: false, kwh },
      ]);
    for (const kwh of [null, 0, -2, Number.NaN]) {
      expect(carChargingNote(boost(kwh))).toBe(
        'Next car charge Mon 15 Jun, 19:00–20:00, from the battery.',
      );
    }
  });
});
