import { describe, expect, it } from 'vitest';
import { batteryDisplayState, dischargePauseOwners, pauseSourceLabel } from '../../src/lib/batteryStatus';
import { makeSnapshot } from '../fixtures/snapshot';

describe('batteryDisplayState (issue #529)', () => {
  it('reports the reserve pause as Paused even when the top-up reads as charging', () => {
    // HR 110 = 100 trickles ~290 W into the battery; the sign says charging.
    const display = batteryDisplayState(
      makeSnapshot({
        battery_mode: 'eco_paused',
        battery_reserve: 100,
        battery_state: 'charging',
        battery_power: -291,
        discharge_pause_source: 'reserve',
      }),
      { minuteOfDay: 20 * 60 },
    );
    expect(display.state).toBe('paused');
    expect(display.label).toBe('Paused');
    expect(display.owner).toBe('reserve');
    expect(display.ownerLabel).toBe('Reserve');
  });

  it('does not call a charge-only pause a battery pause', () => {
    // The charge cap holds HR 318 = 1: charging is paused, discharge is not.
    const display = batteryDisplayState(
      makeSnapshot({
        battery_mode: 'eco',
        battery_state: 'discharging',
        battery_power: 800,
        battery_pause_mode: 1,
        native_pause_owners: ['charge_cap'],
        discharge_pause_source: 'charge_cap',
      }),
      { minuteOfDay: 20 * 60 },
    );
    expect(display.state).toBe('discharging');
  });

  it('reports a reserve-path limiter pause from its source alone', () => {
    // A model without HR 318: no native owner, registers read as Eco.
    const display = batteryDisplayState(
      makeSnapshot({
        battery_mode: 'eco',
        battery_state: 'idle',
        native_pause_owners: [],
        discharge_pause_source: 'load_limiter',
      }),
      { minuteOfDay: 20 * 60 },
    );
    expect(display.state).toBe('paused');
    expect(display.ownerLabel).toBe('Load Limiter');
  });

  it('reports the native pause over the sign-only residual', () => {
    for (const battery_state of ['charging', 'discharging', 'idle'] as const) {
      const display = batteryDisplayState(
        makeSnapshot({
          battery_mode: 'eco',
          battery_state,
          battery_power: battery_state === 'charging' ? -40 : 56,
          native_pause_owners: ['load_limiter'],
          discharge_pause_source: 'load_limiter',
        }),
        { minuteOfDay: 20 * 60 },
      );
      expect(display.state).toBe('paused');
      expect(display.ownerLabel).toBe('Load Limiter');
      expect(display.label).toBe('Paused');
    }
  });

  it('shows a real charge under a native discharge pause, keeping the owner', () => {
    // HR 318 mode 2 pauses discharge only: a charge slot (or solar) still
    // charges, and calling kilowatts going in "Paused" is wrong.
    for (const owner of ['dispatch_hold', 'load_limiter', 'manual_pause'] as const) {
      const display = batteryDisplayState(
        makeSnapshot({
          battery_mode: 'eco',
          battery_state: 'charging',
          battery_power: -3000,
          battery_pause_mode: 2,
          native_pause_owners: [owner],
          discharge_pause_source: owner,
        }),
        { minuteOfDay: 20 * 60 },
      );
      expect(display.state).toBe('charging');
      expect(display.label).toBe('Charging');
      expect(display.dischargePaused).toBe(true);
      expect(display.ownerLabel).toBe(pauseSourceLabel(owner));
    }
  });

  it('keeps a reserve-100 pause Paused however much the top-up charges', () => {
    // Reserve 100 tops the battery up: that charging is the pause itself.
    const display = batteryDisplayState(
      makeSnapshot({
        battery_mode: 'eco_paused',
        battery_reserve: 100,
        battery_state: 'charging',
        battery_power: -3000,
        native_pause_owners: [],
        discharge_pause_source: 'dispatch_hold',
      }),
      { minuteOfDay: 20 * 60 },
    );
    expect(display.state).toBe('paused');
    expect(display.dischargePaused).toBe(true);
  });

  it('shows a real charge under a reserve-at-SOC pause', () => {
    // Code review (11 Dec, 2nd) #7: holding the reserve at the SOC tops
    // nothing up, so solar or a charge slot charging is real.
    const display = batteryDisplayState(
      makeSnapshot({
        battery_mode: 'eco',
        battery_reserve: 60,
        soc: 60,
        battery_state: 'charging',
        battery_power: -2000,
        native_pause_owners: [],
        discharge_pause_source: 'load_limiter',
      }),
      { minuteOfDay: 12 * 60 },
    );
    expect(display.state).toBe('charging');
    expect(display.dischargePaused).toBe(true);
    expect(display.ownerLabel).toBe('Load Limiter');
  });

  it('reports no discharge pause when nothing holds the battery', () => {
    const display = batteryDisplayState(
      makeSnapshot({ battery_state: 'charging', battery_power: -3000, discharge_pause_source: null }),
      { minuteOfDay: 20 * 60 },
    );
    expect(display.state).toBe('charging');
    expect(display.dischargePaused).toBe(false);
    expect(display.ownerLabel).toBeUndefined();
  });

  it('does not call the user\u2019s Timed Discharge window a pause while it is discharging', () => {
    const snapshot = makeSnapshot({
      battery_mode: 'eco',
      battery_state: 'discharging',
      battery_pause_mode: 2,
      battery_pause_slot: {
        enabled: true,
        start_hour: 19,
        start_minute: 0,
        end_hour: 16,
        end_minute: 0,
        target_soc: 100,
      },
      discharge_pause_source: 'timed_discharge',
    });
    // 17:00 is inside the visible demand window (16:00-19:00), outside the
    // pause window HR 319/320 (19:00-16:00).
    expect(batteryDisplayState(snapshot, { minuteOfDay: 17 * 60 }).state).toBe('discharging');
    // 20:00 is inside the pause window: the battery is held.
    expect(batteryDisplayState(snapshot, { minuteOfDay: 20 * 60 }).state).toBe('paused');
  });

  it('falls back to the sign and keeps all three non-paused states', () => {
    expect(batteryDisplayState(makeSnapshot({ battery_state: 'charging' })).state).toBe('charging');
    expect(batteryDisplayState(makeSnapshot({ battery_state: 'discharging' })).state).toBe('discharging');
    expect(batteryDisplayState(makeSnapshot({ battery_state: 'idle' })).state).toBe('idle');
  });

  it('uses the older EcoPaused mode when the source field is absent', () => {
    const display = batteryDisplayState(
      makeSnapshot({
        battery_mode: 'eco_paused',
        battery_reserve: 100,
        battery_state: 'charging',
      }),
      { minuteOfDay: 12 * 60 },
    );
    expect(display.state).toBe('paused');
    expect(display.owner).toBe('reserve');
  });

  it('labels every source the backend can send', () => {
    expect(pauseSourceLabel('load_limiter')).toBe('Load Limiter');
    expect(pauseSourceLabel('temperature_limiter')).toBe('Temperature Limiter');
    expect(pauseSourceLabel('dispatch_hold')).toBe('Octopus Hold');
    expect(pauseSourceLabel('manual_pause')).toBe('Manual Pause');
    expect(pauseSourceLabel('charge_cap')).toBe('Charge Cap');
    expect(pauseSourceLabel('timed_discharge')).toBe('Timed Discharge');
    expect(pauseSourceLabel(null)).toBe('Battery Pause');
  });
});

describe('dischargePauseOwners (issue #529)', () => {
  it('leaves out the charge cap, which pauses charging only', () => {
    expect(dischargePauseOwners(makeSnapshot({ native_pause_owners: ['charge_cap'] }))).toEqual([]);
    expect(
      dischargePauseOwners(makeSnapshot({ native_pause_owners: ['charge_cap', 'load_limiter'] })),
    ).toEqual(['load_limiter']);
    expect(dischargePauseOwners(makeSnapshot({ native_pause_owners: undefined }))).toEqual([]);
  });
});
