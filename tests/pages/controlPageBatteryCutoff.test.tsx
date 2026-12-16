import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, cleanup, fireEvent, waitFor, act } from '@testing-library/react';

// ---------------------------------------------------------------------------
// Issue #540: a Gen 1 on the original 4xx firmware ignores Minimum SOC and
// drains to its Battery Cutoff (HR 114). The Control page offers that cutoff
// directly under Minimum SOC wherever the backend offers it, and never saves
// below 4% even though the register takes 0. Issue #542: every single-phase
// battery model gets it, as the floor the battery may reach in a power cut.
// ---------------------------------------------------------------------------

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
        data: { import_tariff: 0.285, export_tariff: 0.15, import_tariff_config: null },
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
  apiPost: vi.fn(),
  getApiBase: () => 'http://localhost:7337',
  getServerPort: () => 7337,
  fetchHistory: vi.fn().mockResolvedValue({}),
  isTauri: false,
}));

import ControlPage from '../../src/pages/ControlPage';
import { useInverterStore } from '../../src/store/useInverterStore';
import type { InverterSnapshot } from '../../src/lib/types';
import { apiPost } from '../../src/lib/api';
import { logarithmicValueToPosition } from '../../src/lib/logarithmicRange';

function silenceConsole() {
  vi.spyOn(console, 'error').mockImplementation(() => {});
  vi.spyOn(console, 'warn').mockImplementation(() => {});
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
    charge_slots: [
      { enabled: false, start_hour: 0, start_minute: 0, end_hour: 0, end_minute: 0, target_soc: 100 },
      { enabled: false, start_hour: 0, start_minute: 0, end_hour: 0, end_minute: 0, target_soc: 100 },
    ],
    discharge_slots: [
      { enabled: false, start_hour: 0, start_minute: 0, end_hour: 0, end_minute: 0, target_soc: 100 },
      { enabled: false, start_hour: 0, start_minute: 0, end_hour: 0, end_minute: 0, target_soc: 100 },
    ],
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
    battery_pause_slot: {
      enabled: false,
      start_hour: 0,
      start_minute: 0,
      end_hour: 0,
      end_minute: 0,
      target_soc: 100,
    },
    ...overrides,
  };
}

/** The Save button that shares a row with the given slider. */
function saveButtonFor(slider: HTMLElement): HTMLButtonElement {
  const button = slider.parentElement?.querySelector<HTMLButtonElement>('button');
  expect(button, 'slider row should contain a Save button').toBeDefined();
  return button!;
}

const positionFor = (soc: number) =>
  String(logarithmicValueToPosition(soc, 4, 100));

const GEN1_4XX = {
  device_type: 'gen1_hybrid',
  device_type_display: 'Gen1 Hybrid',
  device_type_code: '2001',
  firmware_version: '451',
  ignores_minimum_soc: true,
  supports_battery_cutoff: true,
  battery_cutoff: 20,
} satisfies Partial<InverterSnapshot>;

/** A Gen 3 whose Minimum SOC works (#542): Minimum SOC 20%, cutoff 4%. */
const GEN3 = {
  supports_battery_cutoff: true,
  ignores_minimum_soc: false,
  battery_reserve: 20,
  battery_cutoff: 4,
} satisfies Partial<InverterSnapshot>;

function helpText(): string {
  const help = screen.getByRole('button', { name: 'More about Battery Cutoff' });
  expect(help.closest('label')).toBeNull();
  return document.getElementById(help.getAttribute('aria-describedby') ?? '')?.textContent ?? '';
}

const ABOVE_MINIMUM = /Above Minimum SOC, so nothing is kept back for a power cut/;

function show(overrides: Partial<InverterSnapshot> = {}) {
  useInverterStore.setState({
    snapshot: makeSnapshot(overrides),
    developerMode: false,
    connectionState: 'connected',
    connectedHost: '192.168.1.36:8899',
  });
  render(<ControlPage />);
}

describe('<ControlPage/> — Battery Cutoff (#540)', () => {
  beforeEach(() => {
    silenceConsole();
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
    window.localStorage.clear();
    vi.mocked(apiPost).mockReset();
    vi.mocked(apiPost).mockResolvedValue({ ok: true, data: {} });
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    cleanup();
    useInverterStore.setState({ snapshot: null, connectionState: 'disconnected' });
  });

  it('is hidden unless the backend offers it', () => {
    show({ battery_cutoff: 20 });
    expect(screen.queryByLabelText('Battery Cutoff')).toBeNull();
    expect(screen.queryByText(/Battery Cutoff/)).toBeNull();
  });

  it('is hidden when the backend says it is not offered', () => {
    show({ ...GEN1_4XX, supports_battery_cutoff: false });
    expect(screen.queryByLabelText('Battery Cutoff')).toBeNull();
  });

  it('is offered where Minimum SOC works too, as the power-cut floor (#542)', () => {
    show(GEN3);
    const sliders = screen.getAllByRole('slider');
    const cutoff = screen.getByLabelText('Battery Cutoff');
    expect(sliders.indexOf(cutoff)).toBe(sliders.indexOf(screen.getByLabelText('Minimum SOC')) + 1);
    expect(cutoff.getAttribute('aria-valuenow')).toBe('4');
    const text = helpText();
    expect(text).toMatch(/power cut/i);
    expect(text).toMatch(/EPS/);
    expect(text).toMatch(/Minimum SOC/);
    expect(text).toMatch(/4%/);
    expect(text).not.toMatch(/firmware ignores Minimum SOC/);
    const hint = screen.getByText(/how low the battery can go in a power cut/i);
    expect(hint.textContent!.split(/\s+/).length).toBeLessThanOrEqual(15);
    expect(screen.queryByText(/inverter stops discharging at this SOC/i)).toBeNull();
  });

  it('saves the cutoff where Minimum SOC works (#542)', async () => {
    show(GEN3);
    const cutoff = screen.getByLabelText('Battery Cutoff');
    fireEvent.change(cutoff, { target: { value: positionFor(10) } });
    fireEvent.click(saveButtonFor(cutoff));
    await waitFor(() => {
      expect(apiPost).toHaveBeenCalledWith('/api/control/battery-cutoff', { soc: 10 });
    });
  });

  it('warns when the cutoff is above Minimum SOC where Minimum SOC works (#542)', () => {
    show({ ...GEN3, battery_cutoff: 30 });
    expect(screen.getByText(ABOVE_MINIMUM)).toBeTruthy();
  });

  it('does not warn at or below Minimum SOC', () => {
    for (const battery_cutoff of [4, 20]) {
      show({ ...GEN3, battery_cutoff });
      expect(screen.queryByText(ABOVE_MINIMUM), `cutoff ${battery_cutoff}`).toBeNull();
      cleanup();
    }
  });

  it('does not warn on firmware that ignores Minimum SOC, where the cutoff is the floor', () => {
    show({ ...GEN1_4XX, battery_reserve: 4, battery_cutoff: 15 });
    expect(screen.queryByText(ABOVE_MINIMUM)).toBeNull();
  });

  it('sits directly under Minimum SOC and shows the inverter value', () => {
    show(GEN1_4XX);
    const sliders = screen.getAllByRole('slider');
    const minimum = screen.getByLabelText('Minimum SOC');
    const cutoff = screen.getByLabelText('Battery Cutoff');
    expect(sliders.indexOf(cutoff)).toBe(sliders.indexOf(minimum) + 1);
    expect(cutoff.getAttribute('aria-valuenow')).toBe('20');
    expect(cutoff.getAttribute('aria-valuemin')).toBe('4');
    expect(cutoff.getAttribute('aria-valuemax')).toBe('100');
  });

  it('explains what it sets behind an ⓘ outside the label', () => {
    show(GEN1_4XX);
    const text = helpText();
    expect(text).toMatch(/firmware ignores Minimum SOC/);
    expect(text).toMatch(/Battery Cutoff/);
    expect(text).toMatch(/stops discharging/i);
    expect(text).toMatch(/Minimum SOC/);
    expect(text).toMatch(/every mode/i);
    expect(text).toMatch(/4%/);
    // The visible hint stays one short line.
    const hint = screen.getByText(/inverter stops discharging at this SOC/i);
    expect(hint.textContent!.split(/\s+/).length).toBeLessThanOrEqual(15);
  });

  it('saves the chosen cutoff and confirms it from the read-back', async () => {
    show(GEN1_4XX);
    const cutoff = screen.getByLabelText('Battery Cutoff');
    fireEvent.change(cutoff, { target: { value: positionFor(15) } });
    expect(cutoff.getAttribute('aria-valuenow')).toBe('15');
    fireEvent.click(saveButtonFor(cutoff));
    await waitFor(() => {
      expect(apiPost).toHaveBeenCalledWith('/api/control/battery-cutoff', { soc: 15 });
    });
    act(() => {
      useInverterStore.setState({ snapshot: makeSnapshot({ ...GEN1_4XX, battery_cutoff: 15 }) });
    });
    await waitFor(() => {
      expect(saveButtonFor(cutoff).textContent).toBe('Save');
    });
    expect(screen.queryByRole('alert')).toBeNull();
    expect(cutoff.getAttribute('aria-valuenow')).toBe('15');
  });

  it('never goes below 4% from the keyboard', () => {
    show({ ...GEN1_4XX, battery_cutoff: 5 });
    const cutoff = screen.getByLabelText('Battery Cutoff');
    fireEvent.keyDown(cutoff, { key: 'ArrowLeft' });
    expect(cutoff.getAttribute('aria-valuenow')).toBe('4');
    fireEvent.keyDown(cutoff, { key: 'ArrowDown' });
    expect(cutoff.getAttribute('aria-valuenow')).toBe('4');
  });

  it('shows a cutoff set below 4% as it is and saves 4% or more', async () => {
    show({ ...GEN1_4XX, battery_cutoff: 0 });
    const cutoff = screen.getByLabelText('Battery Cutoff');
    expect(screen.getByTestId('battery-cutoff-value').textContent).toBe('0%');
    expect(screen.getByText('Reads below 4%; saving sets 4% or more')).toBeTruthy();
    expect(cutoff.getAttribute('aria-valuenow')).toBe('4');
    fireEvent.click(saveButtonFor(cutoff));
    await waitFor(() => {
      expect(apiPost).toHaveBeenCalledWith('/api/control/battery-cutoff', { soc: 4 });
    });
  });

  it('does not show the below-4 note for a normal cutoff', () => {
    show(GEN1_4XX);
    expect(screen.getByTestId('battery-cutoff-value').textContent).toBe('20%');
    expect(screen.queryByText(/Reads below 4%/)).toBeNull();
  });

  it('will not save while the inverter value is unknown until a value is chosen', async () => {
    // A corrupt read leaves the cutoff unknown; Save must not quietly
    // write 4% when the inverter may hold 20% (review finding).
    show({ ...GEN1_4XX, battery_cutoff: null });
    const cutoff = screen.getByLabelText('Battery Cutoff');
    expect(screen.getByTestId('battery-cutoff-value').textContent).toBe('—');
    expect(saveButtonFor(cutoff).disabled).toBe(true);
    fireEvent.click(saveButtonFor(cutoff));
    expect(apiPost).not.toHaveBeenCalledWith('/api/control/battery-cutoff', expect.anything());

    fireEvent.change(cutoff, { target: { value: positionFor(15) } });
    expect(saveButtonFor(cutoff).disabled).toBe(false);
    fireEvent.click(saveButtonFor(cutoff));
    await waitFor(() => {
      expect(apiPost).toHaveBeenCalledWith('/api/control/battery-cutoff', { soc: 15 });
    });
  });

  it('surfaces a failed save and snaps back to the inverter value', async () => {
    vi.mocked(apiPost).mockImplementation(async (path: string) => {
      if (path === '/api/control/battery-cutoff') throw new Error('dongle busy');
      return { ok: true, data: {} };
    });
    show(GEN1_4XX);
    const cutoff = screen.getByLabelText('Battery Cutoff');
    fireEvent.change(cutoff, { target: { value: positionFor(30) } });
    fireEvent.click(saveButtonFor(cutoff));
    await waitFor(() => {
      expect(screen.getByRole('alert').textContent).toMatch(/Battery Cutoff save failed/);
    });
    await waitFor(() => {
      expect(cutoff.getAttribute('aria-valuenow')).toBe('20');
    });
  });
});
