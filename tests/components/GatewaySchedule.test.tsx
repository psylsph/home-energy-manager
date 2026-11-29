import { describe, it, expect, afterEach } from 'vitest';
import { render, screen, cleanup, fireEvent } from '@testing-library/react';
import GatewaySchedule from '../../src/components/GatewaySchedule';
import { makeSnapshot } from '../fixtures/snapshot';
import type { ScheduleSlot } from '../../src/lib/types';

// Issue #519: a Gateway's own schedule copy, shown read-only while its AIOs
// run in parallel (as GivTCP does), never offered as a control (issue #428).

afterEach(cleanup);

const off: ScheduleSlot = { enabled: false, start_hour: 0, start_minute: 0, end_hour: 0, end_minute: 0, target_soc: 4 };
const slot = (sh: number, sm: number, eh: number, em: number, target: number): ScheduleSlot => ({
  enabled: true, start_hour: sh, start_minute: sm, end_hour: eh, end_minute: em, target_soc: target,
});
const ten = (set: Record<number, ScheduleSlot>) => Array.from({ length: 10 }, (_, i) => set[i] ?? off);

function gateway(parallel: boolean, charge: Record<number, ScheduleSlot>, discharge: Record<number, ScheduleSlot>) {
  return makeSnapshot({
    device_type_code: '7001',
    device_type_display: 'Gateway',
    max_charge_slots: parallel ? 10 : 0,
    max_discharge_slots: parallel ? 10 : 0,
    charge_slots: ten(charge),
    discharge_slots: ten(discharge),
  });
}

describe('<GatewaySchedule/>', () => {
  it('shows nothing with a single AIO, as GivTCP', () => {
    const { container } = render(<GatewaySchedule snapshot={gateway(false, {}, {})} />);
    expect(container.innerHTML).toBe('');
  });

  it('lists only the configured slots, read-only, with their targets', () => {
    render(
      <GatewaySchedule
        snapshot={gateway(true, { 0: slot(23, 30, 5, 30, 100), 2: slot(2, 0, 3, 0, 80) }, { 1: slot(16, 0, 19, 0, 4) })}
      />,
    );
    expect(screen.getByRole('heading', { name: 'Gateway Schedule' })).toBeTruthy();
    expect(screen.getByText("The Gateway's own copy; it doesn't reach the AIO.")).toBeTruthy();
    const rows = screen.getAllByRole('row').map((r) => r.textContent);
    expect(rows).toEqual([
      'ScheduleSlotTimesTarget',
      'ChargeSlot 123:30–05:30100%',
      'ChargeSlot 302:00–03:0080%',
      'DischargeSlot 216:00–19:004%',
    ]);
    // Nothing to change: no inputs, toggles or buttons apart from the ⓘ.
    expect(screen.queryAllByRole('textbox')).toHaveLength(0);
    expect(screen.queryAllByRole('checkbox')).toHaveLength(0);
    expect(screen.getAllByRole('button').map((b) => b.getAttribute('aria-label') ?? b.textContent)).toEqual([
      'More about Gateway Schedule',
    ]);
  });

  it('explains behind the ⓘ why it is read-only', () => {
    render(<GatewaySchedule snapshot={gateway(true, { 0: slot(23, 30, 5, 30, 100) }, {})} />);
    fireEvent.click(screen.getByRole('button', { name: 'More about Gateway Schedule' }));
    expect(screen.getByRole('tooltip').textContent).toMatch(/connect HEM to each AIO/i);
  });

  // A snapshot from a backend older than #519 carries no slot counts for the
  // Gateway, or none of its slots: nothing to show, nothing to crash on.
  it('shows nothing when the snapshot has no slot counts or slots', () => {
    const bare = { ...gateway(true, {}, {}) } as Partial<ReturnType<typeof gateway>>;
    delete bare.max_charge_slots;
    delete bare.max_discharge_slots;
    const { container } = render(<GatewaySchedule snapshot={bare as ReturnType<typeof gateway>} />);
    expect(container.innerHTML).toBe('');
    cleanup();
    const noSlots = { ...gateway(true, {}, {}) } as Partial<ReturnType<typeof gateway>>;
    delete noSlots.charge_slots;
    delete noSlots.discharge_slots;
    render(<GatewaySchedule snapshot={noSlots as ReturnType<typeof gateway>} />);
    expect(screen.getByText('No slots set.')).toBeTruthy();
  });

  it('shows a discharge-only copy', () => {
    const snap = { ...gateway(true, {}, { 0: slot(16, 0, 19, 0, 4) }), max_charge_slots: 0 };
    render(<GatewaySchedule snapshot={snap} />);
    expect(screen.getAllByRole('row').map((r) => r.textContent)).toEqual([
      'ScheduleSlotTimesTarget',
      'DischargeSlot 116:00–19:004%',
    ]);
  });

  it('says so when no slot is set', () => {
    render(<GatewaySchedule snapshot={gateway(true, {}, {})} />);
    expect(screen.getByText('No slots set.')).toBeTruthy();
    expect(screen.queryAllByRole('row')).toHaveLength(0);
  });
});
