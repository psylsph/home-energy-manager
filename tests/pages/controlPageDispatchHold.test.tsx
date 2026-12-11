/**
 * Control page and the Intelligent Octopus Go dispatch hold (issue #394).
 *
 * While the hold pauses the battery for a smart charge, the Pause/Resume
 * button must offer the way out and say why the battery is paused. Resume
 * turns the hold off on the backend (like the load and temperature limiters),
 * so it cannot re-pause on the next poll.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, cleanup, fireEvent, waitFor, act } from '@testing-library/react';

vi.mock('../../src/lib/api', () => ({
  apiGet: vi.fn(async (path: string) => {
    if (path === '/api/agile') return { ok: true, enabled: false };
    if (path === '/api/auto-winter')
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
    if (path === '/api/cosy') return { ok: true, enabled: false, slots: [] };
    if (path === '/api/settings')
      return {
        ok: true,
        data: { import_tariff: 0.285, export_tariff: 0.15, import_tariff_config: null },
      };
    return { ok: true, data: {} };
  }),
  apiPost: vi.fn(async () => ({ ok: true, data: {} })),
  getApiBase: () => 'http://localhost:7337',
  getServerPort: () => 7337,
  fetchHistory: vi.fn().mockResolvedValue({}),
  isTauri: false,
}));

import ControlPage from '../../src/pages/ControlPage';
import { apiPost } from '../../src/lib/api';
import { useInverterStore } from '../../src/store/useInverterStore';
import { makeSnapshot } from '../fixtures/snapshot';
import type { InverterSnapshot } from '../../src/lib/types';

function show(overrides: Partial<InverterSnapshot>) {
  useInverterStore.setState({
    snapshot: makeSnapshot(overrides),
    developerMode: false,
    connectionState: 'connected',
  });
  render(<ControlPage />);
}

describe('<ControlPage/> — dispatch hold', () => {
  beforeEach(() => {
    vi.spyOn(console, 'error').mockImplementation(() => {});
    vi.mocked(apiPost).mockClear();
  });
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it('offers to turn the hold off and resume, and says why the battery is paused', async () => {
    show({ battery_mode: 'eco_paused', battery_reserve: 100, dispatch_hold_active: true });

    const button = await screen.findByRole('button', {
      name: /Turn Off Dispatch Hold & Resume Discharge/i,
    });
    expect(screen.getByRole('status', { name: 'Dispatch hold' }).textContent).toMatch(
      /Intelligent Octopus Go hold has paused battery discharge/i,
    );

    fireEvent.click(button);
    await waitFor(() => {
      expect(apiPost).toHaveBeenCalledWith('/api/control/unpause', undefined);
    });
  });

  it('still offers Resume while the hold is restoring and the mode already reads Eco', async () => {
    show({ battery_mode: 'eco', battery_reserve: 4, dispatch_hold_active: true });
    expect(
      await screen.findByRole('button', { name: /Turn Off Dispatch Hold & Resume Discharge/i }),
    ).toBeDefined();
  });

  it('names both when a limiter and the hold are pausing together', async () => {
    show({
      battery_mode: 'eco_paused',
      battery_reserve: 100,
      dispatch_hold_active: true,
      load_limiter_active: true,
    });
    expect(
      await screen.findByRole('button', { name: /Stop Automatic Pauses & Resume Discharge/i }),
    ).toBeDefined();
  });

  it('says nothing about the hold when it is not active', async () => {
    show({ battery_mode: 'eco_paused', battery_reserve: 100, dispatch_hold_active: false });
    expect(await screen.findByRole('button', { name: /Resume Discharge/i })).toBeDefined();
    expect(screen.queryByRole('status', { name: 'Dispatch hold' })).toBeNull();
    expect(screen.queryByText(/Dispatch Hold/i)).toBeNull();
  });

  it('shows the native load-limiter pause and confirms Resume when its owner clears', async () => {
    // Issue #529: the native pause leaves battery_mode as Eco, so the page
    // has to use the owner list for the button, the Current Behaviour line
    // and the 30 s confirmation.
    show({
      battery_mode: 'eco',
      battery_reserve: 4,
      battery_pause_mode: 2,
      battery_pause_slot: {
        enabled: true,
        start_hour: 0,
        start_minute: 0,
        end_hour: 23,
        end_minute: 59,
        target_soc: 100,
      },
      native_pause_owners: ['load_limiter'],
      discharge_pause_source: 'load_limiter',
      load_limiter_active: true,
    });

    const button = await screen.findByRole('button', {
      name: /Disable Limiter & Resume Discharge/i,
    });
    expect(screen.getByText('Discharge paused — Load Limiter')).toBeDefined();

    fireEvent.click(button);
    await waitFor(() => {
      expect(apiPost).toHaveBeenCalledWith('/api/control/unpause', undefined);
    });
    expect(screen.getByText('Resuming Discharge…')).toBeDefined();

    // The next snapshot has no HEM owner left: the pending state clears
    // without waiting for eco_paused.
    act(() => {
      useInverterStore.setState({
        snapshot: makeSnapshot({
          battery_mode: 'eco',
          battery_pause_mode: 0,
          native_pause_owners: [],
          discharge_pause_source: null,
        }),
      });
    });
    await waitFor(() => {
      expect(screen.queryByText('Resuming Discharge…')).toBeNull();
    });
  });

  it('treats the dashboard native pause as the user\'s own pause, not a limiter', async () => {
    // Issue #529, phase 3: Pause on a model with HR 318 holds the shared
    // native pause with a `manual_pause` owner. Resume ends it without
    // offering to disable anything.
    show({
      battery_mode: 'eco',
      battery_pause_mode: 2,
      native_pause_owners: ['manual_pause'],
      discharge_pause_source: 'manual_pause',
    });
    const button = await screen.findByRole('button', { name: /^[^A-Za-z]*Resume Discharge$/ });
    expect(screen.queryByRole('button', { name: /Disable|Stop Automatic/i })).toBeNull();
    expect(screen.getByText('Discharge paused — Manual Pause')).toBeDefined();
    fireEvent.click(button);
    await waitFor(() => {
      expect(apiPost).toHaveBeenCalledWith('/api/control/unpause', undefined);
    });
  });

  it('confirms Pause once the native manual owner appears', async () => {
    show({ battery_mode: 'eco', native_pause_owners: [], discharge_pause_source: null });
    fireEvent.click(await screen.findByRole('button', { name: /^[^A-Za-z]*Pause Discharge$/ }));
    await waitFor(() => {
      expect(apiPost).toHaveBeenCalledWith('/api/control/pause', undefined);
    });
    expect(screen.getByText('Pausing Discharge…')).toBeDefined();
    act(() => {
      useInverterStore.setState({
        snapshot: makeSnapshot({
          battery_mode: 'eco',
          battery_pause_mode: 2,
          native_pause_owners: ['manual_pause'],
          discharge_pause_source: 'manual_pause',
        }),
      });
    });
    await waitFor(() => {
      expect(screen.queryByText('Pausing Discharge…')).toBeNull();
    });
    expect(screen.getByRole('button', { name: /^[^A-Za-z]*Resume Discharge$/ })).toBeDefined();
  });

  it('shows a saved Pause that is waiting to start and lets it be cancelled', async () => {
    // Review (10 Dec, 3rd round) #3: the Pause was saved but no record holds
    // it yet (the external pause, say). The page must not keep offering Pause.
    show({
      battery_mode: 'eco',
      native_pause_owners: [],
      discharge_pause_source: null,
      manual_pause_requested: true,
    });
    const button = await screen.findByRole('button', { name: /^[^A-Za-z]*Resume Discharge$/ });
    expect(screen.getByText(/Your pause is saved and starts as soon as the inverter can take it/)).toBeDefined();
    fireEvent.click(button);
    await waitFor(() => {
      expect(apiPost).toHaveBeenCalledWith('/api/control/unpause', undefined);
    });
  });

  it('confirms Pause once the backend has the request, even before it holds', async () => {
    show({ battery_mode: 'eco', native_pause_owners: [], discharge_pause_source: null });
    fireEvent.click(await screen.findByRole('button', { name: /^[^A-Za-z]*Pause Discharge$/ }));
    await waitFor(() => {
      expect(apiPost).toHaveBeenCalledWith('/api/control/pause', undefined);
    });
    act(() => {
      useInverterStore.setState({
        snapshot: makeSnapshot({
          battery_mode: 'eco',
          native_pause_owners: [],
          discharge_pause_source: null,
          manual_pause_requested: true,
        }),
      });
    });
    await waitFor(() => {
      expect(screen.queryByText('Pausing Discharge…')).toBeNull();
    });
    expect(screen.getByText(/Your pause is saved/)).toBeDefined();
  });

  it('does not call a held manual pause waiting', async () => {
    show({
      battery_mode: 'eco',
      battery_pause_mode: 2,
      native_pause_owners: ['manual_pause'],
      discharge_pause_source: 'manual_pause',
      manual_pause_requested: true,
    });
    await screen.findByRole('button', { name: /^[^A-Za-z]*Resume Discharge$/ });
    expect(screen.queryByText(/Your pause is saved/)).toBeNull();
  });

  it('still offers Pause while only the charge cap holds the native pause', async () => {
    // The charge cap's owner pauses charging, not discharge.
    show({
      battery_mode: 'eco',
      battery_pause_mode: 1,
      native_pause_owners: ['charge_cap'],
      discharge_pause_source: 'charge_cap',
    });
    expect(await screen.findByRole('button', { name: /^[^A-Za-z]*Pause Discharge$/ })).toBeDefined();
  });

  it('keeps the limiter wording when only a limiter is pausing', async () => {
    show({ battery_mode: 'eco_paused', battery_reserve: 100, load_limiter_active: true });
    expect(
      await screen.findByRole('button', { name: /Disable Limiter & Resume Discharge/i }),
    ).toBeDefined();
  });
});
