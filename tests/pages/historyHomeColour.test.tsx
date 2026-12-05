import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, cleanup, fireEvent, waitFor } from '@testing-library/react';

// Issue #527: History and Power now share the same Home and Car colours, so a
// series reads the same on both pages. Home is the app's blue and the car is a
// pink, clear of the SOC violet and the battery green.

let settingsData: Record<string, unknown> = {};
const apiGetMock = vi.fn(async (path: string) => {
  if (path === '/api/settings') return { ok: true, data: settingsData };
  return { ok: true, data: {} };
});

vi.mock('../../src/lib/api', () => ({
  apiGet: (...args: unknown[]) => apiGetMock(...(args as [string])),
  fetchHistory: async (_range: string, fields: string[]) => {
    const result: Record<string, { t: number; v: number }[]> = {};
    for (const f of fields) {
      result[f] = [{ t: 1_700_000_000_000, v: 250 }, { t: 1_700_000_300_000, v: 300 }];
    }
    return result;
  },
  fetchHistorySummary: async () => null,
  getApiBase: () => 'http://localhost:7337',
  getServerPort: () => 7337,
  isTauri: false,
}));

type AreaProps = { dataKey: string; stroke: string };
const areas: AreaProps[] = [];

vi.mock('recharts', () => ({
  ResponsiveContainer: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
  AreaChart: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
  Area: (props: AreaProps) => {
    areas.push(props);
    return null;
  },
  CartesianGrid: () => null,
  ReferenceLine: () => null,
  Tooltip: () => null,
  XAxis: () => null,
  YAxis: () => null,
}));

globalThis.ResizeObserver = class {
  observe() {}
  unobserve() {}
  disconnect() {}
};

import HistoryPage from '../../src/pages/HistoryPage';
import { CAR_COLOR, HOME_COLOR } from '../../src/lib/chartSeries';
import { useInverterStore } from '../../src/store/useInverterStore';

async function openHomeTab() {
  fireEvent.click(await screen.findByRole('button', { name: 'Home' }));
}

describe('<HistoryPage/> — shared Home and Car colours (issue #527)', () => {
  beforeEach(() => {
    vi.spyOn(console, 'error').mockImplementation(() => {});
    apiGetMock.mockClear();
    areas.length = 0;
    settingsData = {};
    useInverterStore.setState({ snapshot: null, chartRange: '24h', gridLineWeight: 'standard' });
  });

  afterEach(() => {
    vi.restoreAllMocks();
    cleanup();
  });

  it('draws Home in the app blue, not the old teal', async () => {
    render(<HistoryPage />);
    await openHomeTab();
    await waitFor(() => expect(areas.some((a) => a.dataKey === 'home_power')).toBe(true));
    const home = areas.filter((a) => a.dataKey === 'home_power').at(-1)!;
    expect(home.stroke).toBe(HOME_COLOR);
  });

  it('draws the car split in the shared Home and Car colours', async () => {
    settingsData = { forecast_exclude_load_above_kw: 3 };
    render(<HistoryPage />);
    await openHomeTab();
    await waitFor(() => expect(areas.some((a) => a.dataKey === '_car_power')).toBe(true));
    const home = areas.filter((a) => a.dataKey === '_home_excl_car_power').at(-1)!;
    const car = areas.filter((a) => a.dataKey === '_car_power').at(-1)!;
    expect(home.stroke).toBe(HOME_COLOR);
    expect(car.stroke).toBe(CAR_COLOR);
    expect(home.stroke).not.toBe(car.stroke);
  });
});
