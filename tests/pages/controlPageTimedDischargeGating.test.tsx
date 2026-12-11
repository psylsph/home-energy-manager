import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, cleanup, within, fireEvent, waitFor, act } from '@testing-library/react';

vi.mock('../../src/lib/api', () => ({
  apiGet: vi.fn(async (path: string) => {
    if (path === '/api/agile') return { ok: true, enabled: false };
    if (path === '/api/auto-winter') {
      return {
        ok: true,
        data: {
          config: {
            enabled: false,
            cold_threshold: 8,
            recovery_threshold: 12,
            target_soc: 80,
            debounce_readings: 10,
          },
        },
      };
    }
    if (path === '/api/cosy') return { ok: true, enabled: false, slots: [] };
    if (path === '/api/settings') {
      return {
        ok: true,
        data: {
          import_tariff: 0.285,
          export_tariff: 0.15,
          import_tariff_config: null,
        },
      };
    }
    if (path === '/api/load-limiter') {
      return {
        ok: true,
        data: {
          config: {
            enabled: false,
            threshold_w: 3000,
            trigger_delay_minutes: 0,
            start_hour: 0,
            start_minute: 0,
            end_hour: 0,
            end_minute: 0,
          },
        },
      };
    }
    return { ok: true, data: {} };
  }),
  apiPost: vi.fn().mockResolvedValue({ ok: true, data: {} }),
  getApiBase: () => 'http://localhost:7337',
  getServerPort: () => 7337,
  fetchHistory: vi.fn().mockResolvedValue({}),
  isTauri: false,
}));

import ControlPage from '../../src/pages/ControlPage';
import { apiPost } from '../../src/lib/api';
import { useInverterStore } from '../../src/store/useInverterStore';
import type { InverterSnapshot, ScheduleSlot } from '../../src/lib/types';

function silenceConsoleError() {
  return vi.spyOn(console, 'error').mockImplementation(() => {});
}

function emptySlot(overrides: Partial<ScheduleSlot> = {}): ScheduleSlot {
  return {
    enabled: false,
    start_hour: 0,
    start_minute: 0,
    end_hour: 0,
    end_minute: 0,
    target_soc: 100,
    ...overrides,
  };
}

function makeSnapshot(overrides: Partial<InverterSnapshot> = {}): InverterSnapshot {
  return {
    timestamp: Math.floor(Date.now() / 1000),
    solar_power: 0,
    pv1_power: 0,
    pv2_power: 0,
    pv1_voltage: 0,
    pv2_voltage: 0,
    pv1_current: 0,
    pv2_current: 0,
    battery_power: 0,
    soc: 50,
    battery_voltage: 50,
    battery_current: 0,
    battery_state: 'idle',
    battery_temperature: 20,
    battery_capacity_kwh: 9.5,
    eps_power_w: 0,
    grid_power: 0,
    grid_voltage: 240,
    grid_frequency: 50,
    grid_online: true,
    grid_loss: false,
    inverter_trip: false,
    battery_over_temp: false,
    home_power: 0,
    inverter_temperature: 25,
    inverter_time: '',
    today_solar_kwh: 0,
    today_pv1_kwh: 0,
    today_pv2_kwh: 0,
    today_import_kwh: 0,
    today_export_kwh: 0,
    today_charge_kwh: 0,
    total_import_kwh: 0,
    total_export_kwh: 0,
    total_solar_kwh: 0,
    total_charge_kwh: 0,
    total_discharge_kwh: 0,
    total_throughput_kwh: 0,
    operating_hours: 0,
    today_discharge_kwh: 0,
    today_consumption_kwh: 0,
    home_energy_today_kwh: 0,
    battery_modules: [],
    battery_mode: 'eco',
    battery_power_mode: 1,
    battery_reserve: 20,
    charge_rate: 50,
    discharge_rate: 50,
    active_power_rate: 100,
    max_battery_power_w: 5000,
    max_ac_power_w: 5000,
    export_limit_w: 0,
    target_soc: 4,
    enable_charge_target: false,
    enable_charge: false,
    enable_discharge: false,
    auto_winter_active: false,
    load_limiter_active: false,
    cosy_active: false,
    cosy_enabled: false,
    agile_active: false,
    agile_state: 'idle',
    agile_enabled: false,
    max_charge_slots: 2,
    max_discharge_slots: 2,
    charge_slots: [emptySlot(), emptySlot()],
    discharge_slots: [emptySlot(), emptySlot()],
    meters: [],
    inverter_serial: 'FD2328G358',
    firmware_version: '318',
    dsp_firmware_version: '318',
    dc_dsp_firmware_version: '',
    device_type: 'gen3',
    device_type_display: 'Gen3',
    device_type_code: '2001',
    battery_calibration_stage: 0,
    enable_ammeter: false,
    enable_reversed_ct_clamp: false,
    meter_type: 0,
    supports_battery_calibration: false,
    ac_eps_enabled: false,
    ac_export_priority: 0,
    battery_pause_mode: 0,
    battery_pause_slot: emptySlot(),
    ...overrides,
  };
}

describe('<ControlPage/> — Timed Discharge device gating', () => {
  // Timed Discharge slot writes are only enabled where HR318-320 are safely
  // writable: AC three-phase (60xx), residential All-in-One (80xx), and the
  // Gen2/Gen3 targeted probe below. AC-coupled (3001/3002) exposes HR318 but field
  // logs show HR319/320 reject writes, so it is hidden too. On every other family both the Quick
  // Action button (Battery Mode section) and the dedicated schedule section
  // (heading "Timed Discharge") must be hidden, and no /api/control/
  // timed-discharge call should be possible from the UI.

  beforeEach(() => {
    vi.mocked(apiPost).mockClear();
    silenceConsoleError();
    vi.stubGlobal(
      'matchMedia',
      vi.fn().mockImplementation((query: string) => ({
        matches: false,
        media: query,
        onchange: null,
        addListener: vi.fn(),
        removeListener: vi.fn(),
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
        dispatchEvent: vi.fn(),
      })),
    );
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    cleanup();
    useInverterStore.setState({ snapshot: null, connectionState: 'disconnected' });
  });

  async function batteryModeSection() {
    const heading = await screen.findByRole('heading', { name: 'Battery Mode', exact: true });
    const section = heading.closest('section');
    if (!section) throw new Error('Battery Mode heading has no <section> ancestor');
    return section;
  }

  describe('hidden on devices without a pause', () => {
    it.each([
      ['1001', 'Gen1 hybrid (reported case)'],
      ['3001', 'AC-coupled (HR319/320 rejected)'],
      ['3002', 'AC-coupled Mk2 (HR319/320 gated)'],
      ['4001', 'Three-phase'],
      ['8301', 'Gen4 hybrid'],
      ['2301', 'PV inverter'],
    ])('hides the button and section for %s (%s)', async (code) => {
      useInverterStore.setState({
        snapshot: makeSnapshot({ device_type_code: code }),
        developerMode: false,
        connectionState: 'connected',
      });
      render(<ControlPage />);

      // Quick Action button is absent from the Battery Mode section.
      const section = await batteryModeSection();
      expect(within(section).queryByText('Timed Discharge')).toBeNull();

      // Dedicated schedule section (its own heading) is also absent.
      expect(screen.queryByRole('heading', { name: 'Timed Discharge' })).toBeNull();

      // The three always-available mechanisms still render, proving we hid
      // only Timed Discharge and not the whole section.
      expect(within(section).getByText('Eco')).toBeDefined();
      expect(within(section).getByText('Timed Charge')).toBeDefined();
      expect(within(section).getByRole('button', { name: /Timed Export/ })).toBeDefined();
    });
  });

  it('uses the shared cyan accent for the selected battery mechanism', async () => {
    useInverterStore.setState({
      snapshot: makeSnapshot({ battery_power_mode: 1 }),
      developerMode: false,
      connectionState: 'connected',
    });
    render(<ControlPage />);

    const section = await batteryModeSection();
    const ecoButton = within(section).getByText('Eco').closest('button');
    expect(ecoButton).not.toBeNull();
    expect(ecoButton!.className).toContain('bg-accent/20');
    expect(ecoButton!.className).toContain('border-accent');
    expect(ecoButton!.className).toContain('text-accent');
    expect(ecoButton!.className).not.toContain('battery');
  });

  it('disables Timed Discharge with a reason while HEM holds its native pause', async () => {
    useInverterStore.setState({
      snapshot: makeSnapshot({
        device_type_code: '8001',
        battery_mode: 'eco',
        battery_pause_mode: 2,
        battery_pause_slot: emptySlot({
          enabled: true,
          end_hour: 23,
          end_minute: 59,
        }),
        native_pause_owners: ['load_limiter'],
        discharge_pause_source: 'load_limiter',
      }),
      developerMode: false,
      connectionState: 'connected',
    });
    render(<ControlPage />);

    const section = await batteryModeSection();
    const button = within(section).getByRole('button', { name: /Timed Discharge/ });
    expect(button).toBeDisabled();
    expect(
      within(section).getByText(/Discharge is being held by the Load Limiter/),
    ).toBeDefined();
    // The editor is replaced by the explanation, so it cannot cancel HEM's
    // pause from the Timed Discharge control.
    expect(screen.getAllByText(/Discharge is being held by the Load Limiter/).length)
      .toBeGreaterThan(1);
  });

  it("keeps Timed Discharge available while only the charge cap is on HEM's pause record", async () => {
    // Issue #529 phase 4: the cap shares HR 318's record but pauses charging
    // only, so it never holds discharge or blocks the user's Timed Discharge.
    useInverterStore.setState({
      snapshot: makeSnapshot({
        device_type_code: '8001',
        battery_mode: 'eco',
        battery_pause_mode: 1,
        battery_pause_slot: emptySlot({
          enabled: true,
          end_hour: 23,
          end_minute: 59,
        }),
        native_pause_owners: ['charge_cap'],
        discharge_pause_source: 'charge_pause',
      }),
      developerMode: false,
      connectionState: 'connected',
    });
    render(<ControlPage />);

    const section = await batteryModeSection();
    const button = within(section).getByRole('button', { name: /Timed Discharge/ });
    expect(button).not.toBeDisabled();
    expect(screen.queryByText(/Discharge is being held by/)).toBeNull();
  });

  it('keeps Timed Discharge unavailable while HEM is putting its pause back', async () => {
    // Review, 10 Dec, #8: the record has no owners while it restores, but
    // its pause is still on the inverter and the backend refuses the save.
    useInverterStore.setState({
      snapshot: makeSnapshot({
        device_type_code: '8001',
        battery_mode: 'eco',
        battery_pause_mode: 2,
        battery_pause_slot: emptySlot({
          enabled: true,
          end_hour: 23,
          end_minute: 59,
        }),
        native_pause_owners: [],
        discharge_pause_source: 'native_pause',
      }),
      developerMode: false,
      connectionState: 'connected',
    });
    render(<ControlPage />);

    const section = await batteryModeSection();
    const button = within(section).getByRole('button', { name: /Timed Discharge/ });
    expect(button).toBeDisabled();
    // HR 318 still reads mode 2, but it is HEM's pause, not the user's.
    expect(button).toHaveAttribute('aria-pressed', 'false');
    expect(screen.getAllByText(/Discharge is being held by the battery pause/).length).toBeGreaterThan(0);
  });

  describe('a pause that cannot be read back (issue #433)', () => {
    const NOTE = "HEM can't read the pause right now, so this may be out of date.";

    it('says the Timed Discharge slot may be out of date while the pause read is failing', async () => {
      useInverterStore.setState({
        snapshot: makeSnapshot({ device_type_code: '2001', battery_pause_read_failing: true }),
        developerMode: false,
        connectionState: 'connected',
      });
      render(<ControlPage />);

      const heading = await screen.findByRole('heading', { name: 'Timed Discharge' });
      const section = heading.closest('section')!;
      expect(within(section).getByText(NOTE)).toBeDefined();
    });

    it('stays quiet while the pause reads fine', async () => {
      useInverterStore.setState({
        snapshot: makeSnapshot({ device_type_code: '2001', battery_pause_read_failing: false }),
        developerMode: false,
        connectionState: 'connected',
      });
      render(<ControlPage />);

      await screen.findByRole('heading', { name: 'Timed Discharge' });
      expect(screen.queryByText(NOTE)).toBeNull();
    });

    it('stays quiet when the snapshot has no flag', async () => {
      useInverterStore.setState({
        snapshot: makeSnapshot({ device_type_code: '2001' }),
        developerMode: false,
        connectionState: 'connected',
      });
      render(<ControlPage />);

      await screen.findByRole('heading', { name: 'Timed Discharge' });
      expect(screen.queryByText(NOTE)).toBeNull();
    });

    it('also flags the Timed Discharge button in Battery Mode, which shows the same last-known pause', async () => {
      const BUTTON_NOTE = "HEM can't read the pause right now, so Timed Discharge may be out of date.";
      useInverterStore.setState({
        snapshot: makeSnapshot({ device_type_code: '2001', battery_pause_read_failing: true }),
        developerMode: false,
        connectionState: 'connected',
      });
      render(<ControlPage />);

      const section = await batteryModeSection();
      expect(within(section).getByText(BUTTON_NOTE)).toBeDefined();

      cleanup();
      useInverterStore.setState({
        snapshot: makeSnapshot({ device_type_code: '2001', battery_pause_read_failing: false }),
      });
      render(<ControlPage />);
      const readable = await batteryModeSection();
      expect(within(readable).queryByText(BUTTON_NOTE)).toBeNull();
    });

    it('shows nothing extra where there is no Timed Discharge (the Gen1 takes the mode alone)', async () => {
      useInverterStore.setState({
        snapshot: makeSnapshot({
          device_type_code: '2001',
          firmware_version: '252',
          battery_pause_read_failing: true,
        }),
        developerMode: false,
        connectionState: 'connected',
      });
      render(<ControlPage />);

      await batteryModeSection();
      expect(screen.queryByRole('heading', { name: 'Timed Discharge' })).toBeNull();
      expect(screen.queryByText(NOTE)).toBeNull();
      expect(screen.queryByText(/so Timed Discharge may be out of date/)).toBeNull();
    });
  });

  describe('shown on devices with the pause registers', () => {
    it.each([
      ['8001', 'AIO 6kW'],
      ['80FF', 'AIO family'],
      // The single-phase HV models pause through the targeted HR 318-320
      // probe (issue #432).
      ['8101', 'Hybrid HV Gen3'],
      ['8201', 'AIO Hybrid'],
    ])('shows the button and section for %s (%s)', async (code) => {
      useInverterStore.setState({
        snapshot: makeSnapshot({ device_type_code: code }),
        developerMode: false,
        connectionState: 'connected',
      });
      render(<ControlPage />);

      const section = await batteryModeSection();
      expect(within(section).getByText('Timed Discharge')).toBeDefined();
      expect(screen.getByRole('heading', { name: 'Timed Discharge' })).toBeDefined();
    });
  });

  describe('Gen2 and Gen3 hybrids, read by the targeted probe', () => {
    // The 0x20xx hybrids (device code 2001) are split by ARM firmware century:
    // 3xx is the Gen3 and 8xx the Gen2. Both reach the pause registers via a
    // targeted 3-register probe, not the HR 300-359 block, and GivTCP pauses
    // them on every firmware (issue #433). The Gen1 takes the mode alone.
    it.each([
      ['318', 'Gen3'],
      ['311', 'Gen3 below the old 312 gate'],
      ['852', 'Gen2'],
    ])('shows the button and section for 2001 at ARM fw %s (%s)', async (fw) => {
      useInverterStore.setState({
        snapshot: makeSnapshot({ device_type_code: '2001', firmware_version: fw }),
        developerMode: false,
        connectionState: 'connected',
      });
      render(<ControlPage />);

      const section = await batteryModeSection();
      expect(within(section).getByText('Timed Discharge')).toBeDefined();
      expect(screen.getByRole('heading', { name: 'Timed Discharge' })).toBeDefined();
    });

    it.each([
      ['252', 'Gen1, which takes the pause mode alone'],
      ['', 'no firmware reported'],
    ])('hides the button and section for 2001 at ARM fw %s (%s)', async (fw) => {
      useInverterStore.setState({
        snapshot: makeSnapshot({ device_type_code: '2001', firmware_version: fw }),
        developerMode: false,
        connectionState: 'connected',
      });
      render(<ControlPage />);

      const section = await batteryModeSection();
      expect(within(section).queryByText('Timed Discharge')).toBeNull();
      expect(screen.queryByRole('heading', { name: 'Timed Discharge' })).toBeNull();
    });
  });

  it('shows progress until a Pause Discharge snapshot is confirmed', async () => {
    useInverterStore.setState({
      snapshot: makeSnapshot(),
      developerMode: false,
      connectionState: 'connected',
    });
    render(<ControlPage />);

    const button = await screen.findByRole('button', { name: /Pause Discharge/ });
    fireEvent.click(button);

    expect(
      (screen.getByRole('button', { name: 'Pausing Discharge…' }) as HTMLButtonElement).disabled,
    ).toBe(true);
    await waitFor(() => {
      expect(apiPost).toHaveBeenCalledWith('/api/control/pause', undefined);
    });

    act(() => {
      useInverterStore.setState({
        snapshot: makeSnapshot({ battery_mode: 'eco_paused', battery_reserve: 100 }),
      });
    });

    expect(
      (await screen.findByRole('button', { name: /Resume Discharge/ }) as HTMLButtonElement).disabled,
    ).toBe(false);
  });

  it('shows progress until a Resume Discharge snapshot is confirmed', async () => {
    useInverterStore.setState({
      snapshot: makeSnapshot({ battery_mode: 'eco_paused', battery_reserve: 100 }),
      developerMode: false,
      connectionState: 'connected',
    });
    render(<ControlPage />);

    const button = await screen.findByRole('button', { name: /Resume Discharge/ });
    expect(screen.queryByText('Pause Discharge')).toBeNull();
    fireEvent.click(button);

    expect(
      (screen.getByRole('button', { name: 'Resuming Discharge…' }) as HTMLButtonElement).disabled,
    ).toBe(true);
    await waitFor(() => {
      expect(apiPost).toHaveBeenCalledWith('/api/control/unpause', undefined);
    });

    // Losing the live snapshot must not be mistaken for Eco confirmation.
    act(() => {
      useInverterStore.setState({ snapshot: null, connectionState: 'reconnecting' });
    });
    expect(screen.getByText('Connection lost — reconnecting…')).toBeDefined();
    act(() => {
      useInverterStore.setState({
        snapshot: makeSnapshot({ battery_mode: 'eco_paused', battery_reserve: 100 }),
        connectionState: 'connected',
      });
    });
    expect(
      (await screen.findByRole('button', { name: 'Resuming Discharge…' }) as HTMLButtonElement).disabled,
    ).toBe(true);

    act(() => {
      useInverterStore.setState({ snapshot: makeSnapshot() });
    });

    expect(
      (await screen.findByRole('button', { name: /Pause Discharge/ }) as HTMLButtonElement).disabled,
    ).toBe(false);
  });

  it('shows the API error and restores the action when pausing is rejected', async () => {
    vi.mocked(apiPost).mockRejectedValueOnce(new Error('Dongle busy'));
    useInverterStore.setState({
      snapshot: makeSnapshot(),
      developerMode: false,
      connectionState: 'connected',
    });
    render(<ControlPage />);

    fireEvent.click(await screen.findByRole('button', { name: /Pause Discharge/ }));

    expect((await screen.findByRole('alert')).textContent).toContain('Dongle busy');
    expect(
      (screen.getByRole('button', { name: /Pause Discharge/ }) as HTMLButtonElement).disabled,
    ).toBe(false);
  });

  it('reports when the inverter does not confirm Resume Discharge', async () => {
    useInverterStore.setState({
      snapshot: makeSnapshot({ battery_mode: 'eco_paused', battery_reserve: 100 }),
      developerMode: false,
      connectionState: 'connected',
    });
    render(<ControlPage />);
    const button = await screen.findByRole('button', { name: /Resume Discharge/ });

    vi.useFakeTimers();
    try {
      fireEvent.click(button);
      await act(async () => {
        await Promise.resolve();
      });
      act(() => {
        vi.advanceTimersByTime(30_000);
      });

      expect(screen.getByRole('alert').textContent).toContain(
        'The inverter did not confirm that battery discharge was resumed. Please try again.',
      );
      expect(
        (screen.getByRole('button', { name: /Resume Discharge/ }) as HTMLButtonElement).disabled,
      ).toBe(false);
    } finally {
      vi.useRealTimers();
    }
  });

  it('stays hidden before the first snapshot arrives', async () => {
    // Connected but no snapshot yet (the brief window after TCP comes up
    // but before the first successful poll broadcasts). The connection gate
    // now fires on `!snapshot` too, so the whole ControlPage is replaced by
    // the shared placeholder — which means Timed Discharge is certainly
    // hidden, just along with everything else.
    useInverterStore.setState({ snapshot: null, developerMode: false, connectionState: 'connected' });
    render(<ControlPage />);

    expect(
      screen.getByText('Waiting for Data…'),
    ).toBeDefined();
    expect(screen.queryByRole('heading', { name: 'Battery Mode' })).toBeNull();
    expect(screen.queryByText('Timed Discharge')).toBeNull();
    expect(screen.queryByRole('heading', { name: 'Timed Discharge' })).toBeNull();
  });
});
