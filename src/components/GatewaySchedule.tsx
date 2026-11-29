import { HeadingWithHelp } from './HelpTip';
import { isSlotConfigured } from '../lib/ecoTimedExport';
import { formatSlotRange } from '../lib/exportOnce';
import type { InverterSnapshot, ScheduleSlot } from '../lib/types';

type Row = { kind: 'Charge' | 'Discharge'; index: number; slot: ScheduleSlot };

function configured(kind: Row['kind'], slots: ScheduleSlot[], count: number): Row[] {
  return slots
    .slice(0, count)
    .map((slot, i) => ({ kind, index: i + 1, slot }))
    .filter((row) => isSlotConfigured(row.slot));
}

/**
 * The Gateway's own copy of the charge and discharge schedule (issue #519),
 * read-only. GivTCP shows it only while more than one AIO runs in parallel,
 * and the backend publishes it the same way (`max_*_slots` is 0 otherwise),
 * so with a single AIO this renders nothing. It is never a control: the
 * Gateway doesn't pass schedule writes to the AIO (issue #428), and HEM
 * never forecasts from this copy.
 */
export default function GatewaySchedule({ snapshot }: { snapshot: InverterSnapshot }) {
  const chargeCount = snapshot.max_charge_slots ?? 0;
  const dischargeCount = snapshot.max_discharge_slots ?? 0;
  if (chargeCount === 0 && dischargeCount === 0) return null;

  const rows = [
    ...configured('Charge', snapshot.charge_slots ?? [], chargeCount),
    ...configured('Discharge', snapshot.discharge_slots ?? [], dischargeCount),
  ];

  return (
    <section className="space-y-3">
      <HeadingWithHelp
        as="h2"
        className="text-text-primary font-semibold text-lg"
        title="Gateway Schedule"
        help={
          <>
            The Gateway keeps its own copy of the charge and discharge schedule. GivTCP shows it while
            more than one AIO runs in parallel, and HEM does the same. A change made through the
            Gateway wouldn&apos;t reach the batteries, so HEM doesn&apos;t offer one, and its forecasts
            don&apos;t use this copy. Connect HEM to each AIO to see and change its own schedule.
          </>
        }
      />
      <p className="text-text-secondary text-sm">The Gateway&apos;s own copy; it doesn&apos;t reach the AIO.</p>
      {rows.length === 0 ? (
        <p className="text-text-secondary text-sm">No slots set.</p>
      ) : (
        <div className="overflow-x-auto">
          <table className="w-full text-sm">
            <thead>
              <tr className="text-text-secondary text-left">
                <th className="font-medium pr-4 pb-1">Schedule</th>
                <th className="font-medium pr-4 pb-1">Slot</th>
                <th className="font-medium pr-4 pb-1">Times</th>
                <th className="font-medium pb-1 text-right">Target</th>
              </tr>
            </thead>
            <tbody className="text-text-primary">
              {rows.map((row) => (
                <tr key={`${row.kind}-${row.index}`}>
                  <td className="pr-4 py-0.5">{row.kind}</td>
                  <td className="pr-4 py-0.5">Slot {row.index}</td>
                  <td className="pr-4 py-0.5 font-mono">{formatSlotRange(row.slot)}</td>
                  <td className="py-0.5 font-mono text-right">{row.slot.target_soc}%</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </section>
  );
}
