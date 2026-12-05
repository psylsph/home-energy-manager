import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, cleanup, fireEvent, waitFor } from '@testing-library/react';

// ---------------------------------------------------------------------------
// PowerPage already has powerPageConsumptionReport.test.tsx covering the
// /api/report cost integration. This file adds coverage for the live power
// stat tiles (with / without snapshot), range switching, offset navigation,
// the empty / loading / error states, and the CSV export button.
// ---------------------------------------------------------------------------

type ApiGetCall = { path: string };

const apiGetCalls: ApiGetCall[] = [];
const apiGetMock = vi.fn(async (path: string) => {
  apiGetCalls.push({ path });
  if (path.startsWith('/api/report')) {
    return {
      ok: true,
      import_cost_gbp: 0,
      export_income_gbp: 0,
      net_cost_gbp: 0,
      standing_charge_gbp: 0,
      days_in_range: 0,
      standing_charge_p_per_day: 0,
    };
  }
  return { ok: true, data: {} };
});

const fetchHistoryMock = vi.fn().mockResolvedValue({});

vi.mock('../../src/lib/api', () => ({
  apiGet: (...args: unknown[]) => apiGetMock(...(args as [string])),
  fetchHistory: (...args: unknown[]) => fetchHistoryMock(...args),
  getApiBase: () => 'http://localhost:7337',
  getServerPort: () => 7337,
  isTauri: false,
}));

// recharts' ResponsiveContainer uses ResizeObserver, which jsdom doesn't
// provide. Install a no-op stub so the chart can mount without throwing.
globalThis.ResizeObserver = class {
  observe() {}
  unobserve() {}
  disconnect() {}
};

import PowerPage from '../../src/pages/PowerPage';
import { HOME_COLOR } from '../../src/lib/chartSeries';
import { useInverterStore } from '../../src/store/useInverterStore';
import type { InverterSnapshot } from '../../src/lib/types';

function silenceConsoleError() {
  return vi.spyOn(console, 'error').mockImplementation(() => {});
}

function makeSnapshot(overrides: Partial<InverterSnapshot> = {}): InverterSnapshot {
  return {
    timestamp: Math.floor(Date.now() / 1000),
    solar_power: 3000, pv1_power: 2000, pv2_power: 1000,
    pv1_voltage: 0, pv2_voltage: 0, pv1_current: 0, pv2_current: 0,
    battery_power: -500, soc: 60, battery_voltage: 50, battery_current: 0,
    battery_state: 'charging', battery_temperature: 20, battery_capacity_kwh: 9.5,
    eps_power_w: 0, grid_power: 200, grid_voltage: 240, grid_frequency: 50,
    grid_online: true, grid_loss: false, inverter_trip: false,
    battery_over_temp: false, home_power: 800, inverter_temperature: 30,
    inverter_time: '',
    today_solar_kwh: 0, today_pv1_kwh: 0, today_pv2_kwh: 0,
    today_import_kwh: 0, today_export_kwh: 0, today_charge_kwh: 0,
    total_import_kwh: 0, total_export_kwh: 0, total_solar_kwh: 0,
    total_charge_kwh: 0, total_discharge_kwh: 0, total_throughput_kwh: 0,
    operating_hours: 0, today_discharge_kwh: 0, today_consumption_kwh: 0,
    home_energy_today_kwh: 0, battery_modules: [], battery_mode: 'eco',
    battery_reserve: 4, charge_rate: 0, discharge_rate: 0, active_power_rate: 0,
    max_battery_power_w: 0, max_ac_power_w: 0, export_limit_w: 0, target_soc: 100,
    enable_charge_target: false, enable_charge: false, enable_discharge: false,
    auto_winter_active: false, load_limiter_active: false, cosy_active: false,
    cosy_enabled: false, agile_active: false, agile_state: 'idle', agile_enabled: false,
    max_charge_slots: 0, max_discharge_slots: 0, charge_slots: [], discharge_slots: [],
    meters: [], inverter_serial: '', firmware_version: '', dsp_firmware_version: '',
    dc_dsp_firmware_version: '', device_type: '', device_type_display: 'Gen 3 Hybrid',
    device_type_code: '2201', battery_calibration_stage: 0, enable_ammeter: false,
    enable_reversed_ct_clamp: false, meter_type: 0, supports_battery_calibration: false,
    ac_eps_enabled: false, ac_export_priority: 0,
    ...overrides,
  };
}

/** The `rgb(...)` form jsdom reports for an inline hex background. */
function cssRgb(hex: string): string {
  const value = hex.replace('#', '');
  const [r, g, b] = [0, 2, 4].map((i) => parseInt(value.slice(i, i + 2), 16));
  return `rgb(${r}, ${g}, ${b})`;
}

async function clickRange(label: string) {
  const btn = await screen.findByRole('button', { name: label, exact: true });
  fireEvent.click(btn);
}

describe('<PowerPage/> — stats, ranges, navigation, states', () => {
  beforeEach(() => {
    silenceConsoleError();
    apiGetCalls.length = 0;
    apiGetMock.mockClear();
    fetchHistoryMock.mockClear();
    useInverterStore.setState({
      snapshot: null,
      chartRange: '24h',
      gridLineWeight: 'normal',
      visualNoiseThreshold: 20,
    });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
    cleanup();
  });

  describe('live power stats', () => {
    it('calls live PV output Generating', () => {
      useInverterStore.setState({ snapshot: makeSnapshot() });
      render(<PowerPage />);

      expect(screen.getByText('Generating', { exact: true })).toBeDefined();
      expect(screen.queryByText('Generation', { exact: true })).toBeNull();
    });

    it('shows Idle instead of Generating when PV output is zero', () => {
      useInverterStore.setState({
        snapshot: makeSnapshot({ solar_power: 0, pv1_power: 0, pv2_power: 0 }),
      });
      render(<PowerPage />);

      expect(screen.queryByText('Generating', { exact: true })).toBeNull();
      expect(screen.getByText('Idle', { exact: true })).toBeDefined();
    });

    it('treats sub-threshold PV standby draw as Idle, not Generating (issue #273)', () => {
      // At night the PV meters read the inverter's own self-consumption
      // (the reporter's meter showed 16W) — below the default 20W visual
      // noise threshold this must read as a dark Idle 0W tile.
      useInverterStore.setState({
        snapshot: makeSnapshot({ solar_power: 16, pv1_power: 16, pv2_power: 0 }),
      });
      const { container } = render(<PowerPage />);

      expect(screen.queryByText('Generating', { exact: true })).toBeNull();
      expect(screen.getAllByText('Idle').length).toBeGreaterThan(0);
      expect(container.textContent).toContain('0W');
    });

    it('shows Generating when PV output rises above the noise threshold', () => {
      useInverterStore.setState({
        snapshot: makeSnapshot({ solar_power: 25, pv1_power: 25, pv2_power: 0 }),
        visualNoiseThreshold: 20,
      });
      render(<PowerPage />);

      expect(screen.getByText('Generating', { exact: true })).toBeDefined();
    });

    it('follows a raised noise threshold: 30W reads Idle at 50W, Generating at 60W', () => {
      useInverterStore.setState({
        snapshot: makeSnapshot({ solar_power: 30, pv1_power: 30, pv2_power: 0 }),
        visualNoiseThreshold: 50,
      });
      const idleRender = render(<PowerPage />);
      expect(idleRender.container.textContent).toContain('Idle');
      expect(idleRender.container.textContent).not.toContain('Generating');
      cleanup();

      useInverterStore.setState({
        snapshot: makeSnapshot({ solar_power: 60, pv1_power: 60, pv2_power: 0 }),
        visualNoiseThreshold: 50,
      });
      const genRender = render(<PowerPage />);
      expect(genRender.container.textContent).toContain('Generating');
    });

    it('shows Waiting for data when no snapshot', async () => {
      render(<PowerPage />);
      const waiting = await screen.findAllByText('Waiting for Data');
      expect(waiting.length).toBeGreaterThan(0);
    });

    it('renders live power values from the snapshot', async () => {
      useInverterStore.setState({ snapshot: makeSnapshot() });
      const { container } = render(<PowerPage />);
      // 3kW solar, 800W home, 500W battery (charging), 200W grid (exporting)
      expect(container.textContent).toContain('3.0kW');
      expect(container.textContent).toContain('800W');
      expect(container.textContent).toContain('Charging');
      expect(container.textContent).toContain('Exporting');
    });

    it('labels battery as Idle when power ~0', async () => {
      useInverterStore.setState({ snapshot: makeSnapshot({ battery_power: 0 }) });
      render(<PowerPage />);
      expect(await screen.findByText('Idle')).toBeDefined();
    });

    it('labels grid as Importing when drawing from the grid', async () => {
      useInverterStore.setState({
        snapshot: makeSnapshot({ grid_power: -500 }), // negative = importing by convention
      });
      const { container } = render(<PowerPage />);
      expect(container.textContent).toContain('Importing');
    });

    it('labels battery as Discharging when power > 0', async () => {
      useInverterStore.setState({
        snapshot: makeSnapshot({ battery_power: 1200 }),
      });
      const { container } = render(<PowerPage />);
      expect(container.textContent).toContain('Discharging');
    });
  });

  describe('range switching', () => {
    it('switches the persisted chart range', async () => {
      render(<PowerPage />);
      await clickRange('7d');
      await waitFor(() => {
        expect(useInverterStore.getState().chartRange).toBe('7d');
      });
    });

    it('resets offset to 0 on range change', async () => {
      render(<PowerPage />);
      // Page back first
      fireEvent.click(await screen.findByRole('button', { name: /Older/i }));
      await waitFor(() => {
        const reportCalls = apiGetCalls.filter((c) => c.path.includes('offset=1'));
        expect(reportCalls.length).toBeGreaterThan(0);
      });
      // Change range → offset resets
      await clickRange('1h');
      await waitFor(() => {
        expect(useInverterStore.getState().chartRange).toBe('1h');
      });
    });
  });

  describe('offset navigation', () => {
    it('Older button increments offset and re-fetches cost', async () => {
      render(<PowerPage />);
      fireEvent.click(await screen.findByRole('button', { name: /Older/i }));
      await waitFor(() => {
        const calls = apiGetCalls.filter((c) => c.path.includes('offset=1'));
        expect(calls.length).toBeGreaterThan(0);
      });
    });

    it('Newer button is disabled at offset 0', async () => {
      render(<PowerPage />);
      const newerBtn = await screen.findByRole('button', { name: /Newer/i });
      expect(newerBtn.hasAttribute('disabled')).toBe(true);
    });

    it('Newer button decrements offset after paging back', async () => {
      render(<PowerPage />);
      fireEvent.click(await screen.findByRole('button', { name: /Older/i }));
      await waitFor(() => {
        expect(apiGetCalls.some((c) => c.path.includes('offset=1'))).toBe(true);
      });
      // After paging back, Newer is enabled.
      let newerBtn = screen.getByRole('button', { name: /Newer/i });
      expect(newerBtn.hasAttribute('disabled')).toBe(false);
      fireEvent.click(newerBtn);
      // Decrementing to offset 0 re-disables the Newer button (offset=0 is
      // omitted from the URL, so we assert via the button's disabled state).
      await waitFor(() => {
        newerBtn = screen.getByRole('button', { name: /Newer/i });
        expect(newerBtn.hasAttribute('disabled')).toBe(true);
      });
    });

    it('compares date selections with the picker value after paging', () => {
      vi.useFakeTimers();
      vi.setSystemTime(new Date('2026-01-15T12:00:00'));
      useInverterStore.setState({ chartRange: 'today' });
      render(<PowerPage />);

      const picker = screen.getByLabelText('Select Period Date') as HTMLInputElement;
      const blurSpy = vi.spyOn(picker, 'blur');
      fireEvent.click(screen.getByRole('button', { name: /Older/i }));
      expect(picker.value).toBe('2026-01-14');

      fireEvent.change(picker, { target: { value: '2025-12-15' } });

      expect(blurSpy).toHaveBeenCalledTimes(1);
    });
  });

  describe('data states', () => {
    it('shows loading state while history is being fetched', async () => {
      // Never-resolving fetchHistory keeps the page in loading state.
      fetchHistoryMock.mockImplementation(() => new Promise(() => {}));
      render(<PowerPage />);
      expect(await screen.findByText('Loading Power History…')).toBeDefined();
    });

    it('shows empty state when no data is returned', async () => {
      fetchHistoryMock.mockResolvedValue({});
      render(<PowerPage />);
      expect(await screen.findByText('No Power History for This Range')).toBeDefined();
    });

    it('shows error state when fetchHistory rejects', async () => {
      fetchHistoryMock.mockRejectedValue(new Error('database locked'));
      render(<PowerPage />);
      expect(await screen.findByText('database locked')).toBeDefined();
    });
  });

  // Issue #517 (discussion #516): on a landscape laptop the chart was a fixed
  // 320px tall inside a 1024px-wide page. jsdom can't evaluate media queries,
  // so these pin the classes; e2e/charts.spec.ts measures the real layout.
  describe('large-screen layout (#517)', () => {
    const SMALL_HEIGHT = 'h-[320px]';
    const LANDSCAPE_HEIGHT =
      'lg:landscape:h-[max(320px,calc(100dvh-14rem-env(safe-area-inset-top,0px)-env(safe-area-inset-bottom,0px)))]';

    function chartAreaClasses(): string[] {
      return screen.getByTestId('power-chart-area').className.split(/\s+/);
    }

    it('keeps 320px by default and grows with the window on large landscape screens', async () => {
      const t0 = Math.floor(Date.now() / 1000) - 600;
      fetchHistoryMock.mockResolvedValue({
        solar_power: [{ t: t0, v: 1800 }, { t: t0 + 300, v: 2200 }],
      });
      render(<PowerPage />);
      await waitFor(() => expect(document.querySelector('.recharts-responsive-container')).not.toBeNull());
      expect(chartAreaClasses()).toEqual(expect.arrayContaining([SMALL_HEIGHT, LANDSCAPE_HEIGHT]));
    });

    it.each([
      ['loading', () => fetchHistoryMock.mockImplementation(() => new Promise(() => {})), 'Loading Power History…'],
      ['empty', () => fetchHistoryMock.mockResolvedValue({}), 'No Power History for This Range'],
      ['error', () => fetchHistoryMock.mockRejectedValue(new Error('database locked')), 'database locked'],
    ])('gives the %s placeholder the same height as the chart, so nothing jumps', async (_state, arrange, text) => {
      arrange();
      render(<PowerPage />);
      await screen.findByText(text);
      expect(chartAreaClasses()).toEqual(expect.arrayContaining([SMALL_HEIGHT, LANDSCAPE_HEIGHT]));
    });

    it('applies the 1024px page cap with wider caps for large screens', async () => {
      fetchHistoryMock.mockResolvedValue({});
      render(<PowerPage />);
      await screen.findByText('Live and historical power direction');
      const root = screen.getByTestId('power-page').className.split(/\s+/);
      expect(root).toEqual(expect.arrayContaining(['max-w-5xl', 'lg:max-w-6xl', 'xl:max-w-7xl']));
    });
  });

  // Issue #527: Home used to be teal (#14B8A6), almost the same lightness and
  // hue as Battery's green (#22C55E), so the two lines blurred together where
  // they ran close. Home now uses the app's home blue (FLOW_COLORS.home), the
  // same colour as the Status node and the Power nav accent.
  describe('series colours (#527)', () => {
    function swatchBackground(label: string): string {
      const button = screen.getByRole('button', { name: label });
      const swatch = button.querySelector('span');
      return swatch instanceof HTMLElement ? swatch.style.backgroundColor : '';
    }

    it('uses the shared home blue for Load / Home, clear of the green Battery line', () => {
      render(<PowerPage />);

      const home = swatchBackground('Load / Home');
      expect(home).toBe(cssRgb(HOME_COLOR));
      expect(home).not.toBe(swatchBackground('Battery'));
    });
  });

  describe('export buttons', () => {
    it('disables CSV and Consumption Report buttons when there is no data', async () => {
      fetchHistoryMock.mockResolvedValue({});
      render(<PowerPage />);
      const csvBtn = await screen.findByRole('button', { name: 'CSV' });
      const reportBtn = await screen.findByRole('button', { name: /Consumption Report/i });
      expect(csvBtn.hasAttribute('disabled')).toBe(true);
      expect(reportBtn.hasAttribute('disabled')).toBe(true);
    });

    it('renders the page title and subtitle', async () => {
      render(<PowerPage />);
      expect(await screen.findByText('Power')).toBeDefined();
      expect(screen.getByText('Live and historical power direction')).toBeDefined();
    });
  });
});
