import { describe, it, expect, afterEach } from 'vitest';
import { render, screen, cleanup } from '@testing-library/react';
import SlotScheduleWarnings from '../../src/components/SlotScheduleWarnings';

afterEach(cleanup);

describe('<SlotScheduleWarnings/>', () => {
  it('explains the slot-label swap in one line, with the detail behind an ⓘ', () => {
    render(<SlotScheduleWarnings slotOrdering />);
    expect(screen.getByText('Slot Labels Differ from the GivEnergy Cloud')).toBeTruthy();
    expect(screen.getByText(/Our Slot 1 is the cloud.s Slot 2, and vice versa\./)).toBeTruthy();
    expect(screen.getByRole('button', { name: 'More about slot labels' })).toBeTruthy();
    expect(screen.getByText(/canonical Modbus register layout/).closest('[role="tooltip"]')).toBeTruthy();
  });

  it('renders nothing when neither applies', () => {
    const { container } = render(<SlotScheduleWarnings slotOrdering={false} />);
    expect(container.innerHTML).toBe('');
  });
});
