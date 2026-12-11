/**
 * Derived energy-flow view-model.
 *
 * Converts a live [`InverterSnapshot`](./types.ts) into the node / flow /
 * summary representation the diagram renders — see
 * [`EnergyFlowViewModel`](../types/energyFlow.ts). Pure: no React, no DOM,
 * fully unit-testable. All sign conventions and noise-threshold gating live
 * here so the SVG component is a dumb renderer.
 *
 * ## Sign conventions (per AGENTS.md)
 *
 * - `battery_power`: **+ve = discharging**, −ve = charging. We also trust
 *   `battery_state` ('charging' / 'discharging' / 'idle') as the primary
 *   signal (the backend derives it from BMS status) and use the sign as a
 *   cross-check / fallback.
 * - `grid_power`: **+ve = exporting**, −ve = importing.
 * - `solar_power` / `home_power`: always +ve.
 *
 * ## Noise threshold
 *
 * Flows and "active" node state are gated by `noiseThresholdW` (default
 * 20W, user-adjustable in Settings → Panel Controls). Sub-threshold
 * readings produce no flow and read as idle — this matches the legacy
 * `EnergyFlowDiagram` behaviour so the upgrade is invisible to existing
 * users.
 */

import type { InverterSnapshot, ScheduleSlot } from './types';
import type {
  EnergyFlow,
  EnergyFlowViewModel,
  FlowDirection,
  FlowNode,
  FlowNodeId,
} from '../types/energyFlow';
import {
  formatPercent,
  formatPower,
  formatVisualPower,
  formatVoltage,
  formatFrequency,
  formatCurrent,
  formatTemp,
  formatSessionEnergy,
} from './format';
import { solarOverallPercent } from './solarArrays';
import { deviceHasBatteryControls } from './deviceCapabilities';
import { capLineSoc } from './chargeCap';
import { gridMeterCurrentA, GRID_CT_AUTO } from './meters';
import { evcNodeLabel } from './evcLabel';
import { batteryDisplayState } from './batteryStatus';

/**
 * Resolve the *visual* endpoint pair of a flow. The charge/ export spokes
 * have been split into source-attributed flows (solar_charge, grid_charge)
 * upstream of this point, so those spokes use their natural endpoints
 * directly. The remaining reroute is for `export`: it is the solar surplus
 * and only exists while solar generates, so its home → grid spoke is always
 * drawn from solar so the eye follows generation → grid (issue #155
 * follow-the-energy visual) — including when the house load is under the
 * noise floor and there is no solar → home spoke. The SVG renderer and the
 * spoke-colour rule both consume this so the rendered line and its colour
 * always agree (issue #170).
 */
export function visualEndpoints(flow: EnergyFlow): { from: FlowNodeId; to: FlowNodeId } {
  if (flow.id === 'export') return { from: 'solar', to: 'grid' };
  return { from: flow.from, to: flow.to };
}

/**
 * The status word shown for a node. Solar, grid and battery always carry a
 * derived `status` (Generating / Importing / Exporting / Charging /
 * Discharging / Idle); the other nodes fall back to their unit line (Home's
 * "Consumption", the EV charger's operational state). Shared by every
 * renderer so the orbit and the house view (issue #422) always agree.
 */
export function nodeStatus(node: FlowNode): string {
  return node.status ?? node.unit;
}

/** Default noise floor — matches the store's `visualNoiseThreshold` default. */
export const DEFAULT_NOISE_THRESHOLD_W = 20;

// ---------------------------------------------------------------------------
// Node colours — kept here (not in the component) so the legend, the glyph,
// and any future diagram variant all share one source of truth.
// ---------------------------------------------------------------------------

export const FLOW_COLORS = {
  solar: '#F5E04A',
  grid: '#EF5A4F',
  home: '#4F7DFF',
  battery: '#FBBF24',
  inverter: '#22D3EE',
  ev: '#A855F7',
} as const satisfies Record<FlowNodeId, string>;

/**
 * Fixed colour for *battery-output* spokes (battery → home, battery → grid)
 * and fallback home → battery charge spokes.
 *
 * Issue #170: "Battery to all destinations should always be green" — the
 * battery-output spokes use a single, fixed green so the user sees a
 * consistent signal regardless of stored charge. Power throughput is
 * independent of stored energy (20 A at 80 % is the same throughput as
 * 20 A at 10 %), so the SoC tier colours must not flicker the spokes. The brand colour
 * (`FLOW_COLORS.battery = '#FBBF24'` amber, used for the sidebar Battery
 * icon when no snapshot is available) is a separate identity from this.
 *
 * The user also asked for the spoke green to *match* the battery symbol
 * green — that's `#22C55E`, the SoC tier ≥ 50 % colour. Using this same
 * green means a user looking at a green Battery node and a green
 * battery-origin spoke sees them as the same identity.
 *
 * `#22C55E` is also distinct from:
 *  - FLOW_COLORS.grid (`#EF5A4F`) red — never confuse a forced-discharge
 *    export with grid import,
 *  - FLOW_COLORS.solar (`#F5E04A`) yellow — never confuse a battery
 *    discharge spoke with a solar spoke,
 *  - FLOW_COLORS.home (`#4F7DFF`) blue — never confuse a discharge spoke
 *    with the home-as-source rule.
 */
export const BATTERY_OUTPUT_COLOR = '#22C55E';

/** socColor's middle (20–50%) tier; also the house view's export glyph. */
export const SOC_MID_COLOR = '#F59E0B';

/** Battery SOC tier colour, shared by the panel gauge and the diagram node. */
export function socColor(soc: number): string {
  if (soc < 20) return '#EF4444';
  if (soc < 50) return SOC_MID_COLOR;
  return '#22C55E';
}

/**
 * Fraction (0–1) of the battery body to fill for a given SOC. Clamped and
 * NaN-safe. Used by the AA-cell [`BatteryGauge`] so the fill-height math
 * lives here (unit-tested) rather than in the component.
 */
export function batteryFillFraction(soc: number): number {
  if (!Number.isFinite(soc)) return 0;
  return Math.max(0, Math.min(1, soc / 100));
}

// ---------------------------------------------------------------------------
// Battery mode label — extracted here to de-dupe display logic across the
// status diagram and BatteryPanel. Cosy remains the highest-priority display
// override; active force windows are rendered as mode-aware annotations so
// the underlying HR(27) mode stays visible.
// ---------------------------------------------------------------------------

/** The label for the inverter's own unknown mode; the house pill greys it (issue #476). */
export const UNKNOWN_MODE_LABEL = 'Unknown';

const BATTERY_MODE_LABELS: Record<string, string> = {
  unknown: UNKNOWN_MODE_LABEL,
  eco: 'Eco',
  eco_paused: 'Eco Paused',
  timed_demand: 'Timed Demand',
  timed_export: 'Timed Export',
  export_paused: 'Export Paused',
};

/** True when `now` falls inside any enabled slot's [start, end) window. */
export function isAnySlotActive(slots: ScheduleSlot[] | undefined, now: Date): boolean {
  const curMin = now.getHours() * 60 + now.getMinutes();
  return (slots ?? []).some((slot) => {
    if (!slot.enabled) return false;
    const startMin = slot.start_hour * 60 + slot.start_minute;
    const endMin = slot.end_hour * 60 + slot.end_minute;
    if (startMin === endMin) return false;
    return startMin < endMin
      ? curMin >= startMin && curMin < endMin
      : curMin >= startMin || curMin < endMin;
  });
}

/**
 * Display label for the battery mode, applying the Cosy / active-window display overrides.
 *
 * - "Cosy" when cosy mode is active or enabled-and-in-an-eco-mode.
 * - `"<mode> (Charging)"` / `"<mode> (Discharging)"` when a force charge or
 *   force discharge window is currently active (enable flag set AND inside a
 *   slot window — the enable register is a sticky schedule-enable, not an
 *   instantaneous "now" signal). If both windows are active, the suffix is
 *   combined as `"Charging & Discharging"` so the rare overlap is explicit.
 *   Eco Paused is intentionally grouped under "Eco" here: the active slot is
 *   the important transient state, while the underlying eco-family mode remains visible.
 * - Otherwise the raw mode label (Eco / Timed Demand / …).
 *
 * `now` is a parameter (default `new Date()`) so tests are deterministic.
 */
export function batteryModeDisplayLabel(
  mode: string,
  cosyActive: boolean,
  cosyEnabled: boolean,
  enableCharge: boolean,
  enableDischarge: boolean,
  chargeSlots: ScheduleSlot[] | undefined,
  dischargeSlots: ScheduleSlot[] | undefined,
  now: Date = new Date(),
  pauseOwner?: string,
): string {
  if (cosyActive) return 'Cosy';
  if (cosyEnabled && (mode === 'eco' || mode === 'eco_paused')) return 'Cosy';
  const forceChargeActive = enableCharge && isAnySlotActive(chargeSlots, now);
  const forceDischargeActive = enableDischarge && isAnySlotActive(dischargeSlots, now);
  const rawModeLabel = BATTERY_MODE_LABELS[mode] ?? mode;
  const modeLabel = mode === 'eco' || mode === 'eco_paused' ? 'Eco' : rawModeLabel;
  if (forceChargeActive || forceDischargeActive) {
    const activeStates = [
      forceChargeActive ? 'Charging' : null,
      forceDischargeActive ? 'Discharging' : null,
    ].filter((state): state is string => state !== null);
    return `${modeLabel} (${activeStates.join(' & ')})`;
  }
  // A native HR 318 pause leaves the mode as Eco. Say so, rather than letting
  // the node read "Eco" as if the battery were free to discharge (issue #529).
  if (pauseOwner) return `${modeLabel} (Paused)`;
  return rawModeLabel;
}

// ---------------------------------------------------------------------------
// Options + builder
// ---------------------------------------------------------------------------

/** A configured EV charger's own status, for the EV node's label. */
export interface EvcChargerStatus {
  /** The charger answered on the network (a fresh frame), not the cable. */
  connected: boolean;
  /** A valid frame has ever arrived from this host (issue #138). */
  everConnected: boolean;
  /** Raw HR 0 charging-state string, e.g. "Idle" (issue #139). */
  chargingState: string;
}

export interface BuildEnergyFlowsOptions {
  /**
   * Noise floor in watts. Flows and active-node state below this read as
   * zero. Default [`DEFAULT_NOISE_THRESHOLD_W`].
   */
  noiseThresholdW?: number;
  /** EV charger power (watts). When >0 an EV node + flow is emitted. */
  evcPowerW?: number;
  /** When false, the EV node is omitted entirely (charger not configured). */
  showEvc?: boolean;
  /**
   * What the configured EV charger reports about itself, worded into the
   * node's label ("Charging" / "Idle" / "Connected" / "Disconnected" /
   * "Not Found") by [`evcNodeLabel`]. "Charging" comes only from the same
   * power test that draws the EV flow line, so the two always agree
   * (issue #458). Omitted for the estimated post (issue #454): the node then
   * says "Charging" / "Idle" from the power alone.
   */
  evcCharger?: EvcChargerStatus;
  /**
   * EV charger cable sub-label (HR 2 `connection_status`) rendered under
   * the kW value — "Cable In" / "No Cable". Pass `undefined` when the
   * charger is offline / never reached so the diagram never asserts a
   * cable state it can't actually see; only a fresh frame justifies a
   * value here.
   */
  evcCableLabel?: string;
  /**
   * EV charger session energy (kWh) for the current/most-recent charge
   * session (issue #189). Counts up live while charging, then latches at
   * the final total after the session ends. Rendered as part of the EV
   * node's sub-label ("Cable In · 12.4 kWh" or just "12.4 kWh"). Only
   * shown when > 0 — a brand-new session with no energy delivered yet
   * stays quiet rather than flashing "0.0 kWh".
   */
  evcSessionEnergyKwh?: number;
  /** Injected clock for deterministic summary / slot-window tests. */
  now?: Date;
  /**
   * Which CT meter to read grid amps from (issue #192). Defaults to the
   * built-in grid CT (`0x00`, three-phase / HV); AC-coupled systems pass
   * their external grid CT address (1-9) from the user's Settings choice.
   */
  gridMeterAddress?: number;
  /**
   * Issue #457: show the Home reading without the car's charging. With it
   * on, the Home node's value is the house load alone — home power minus
   * the EV charger's power (`evcPowerW`, the charger's own reading or the
   * threshold estimate when none is polled) — floored at zero. Display
   * only: the flows keep the gross home bus, and the option does nothing
   * without an EV node because there is then nothing known to subtract.
   */
  homeExcludesCar?: boolean;
}

/**
 * Build the diagram view-model from a snapshot.
 *
 * Order of operations matters for the summary sentence: solar is attributed
 * first, then battery, then grid — matching how a homeowner thinks about
 * "what's powering my house".
 */
export function buildEnergyFlows(
  snapshot: InverterSnapshot,
  opts: BuildEnergyFlowsOptions = {},
): EnergyFlowViewModel {
  const noise = opts.noiseThresholdW ?? DEFAULT_NOISE_THRESHOLD_W;
  const now = opts.now ?? new Date();
  const s = snapshot;

  // --- Derived booleans (single source of truth for flows + summary) ---
  const solarActive = s.solar_power > noise;
  const absGrid = Math.abs(s.grid_power);
  const isExporting = s.grid_power > noise;
  const isImporting = s.grid_power < -noise;
  const absBattery = Math.abs(s.battery_power);
  // battery_state is the authoritative signal; sign is a cross-check.
  const isCharging = s.battery_state === 'charging' && absBattery > noise;
  const isDischarging = s.battery_state === 'discharging' && absBattery > noise;
  const evcPower = opts.evcPowerW ?? 0;
  const evcActive = !!opts.showEvc && evcPower > noise;
  // Issue #457: the Home reading can exclude the car. The EV power the
  // diagram already knows (`evcPower` — the charger's own reading, or the
  // caller's threshold estimate when no charger is polled) is the car's
  // draw; subtract it and floor at zero. Only the *reading* changes: the
  // flows below still use the gross `s.home_power`, because the car's
  // energy really does pass through the home bus and the spokes (and the
  // house-view cables) must keep describing where it came from. Without an
  // EV node there is nothing known to subtract, so the option does nothing.
  const homeCarW = opts.homeExcludesCar && opts.showEvc ? evcPower : 0;
  const homeReadingW = Math.max(0, s.home_power - homeCarW);
  // Home hub activeness follows the displayed reading. With the option off
  // (or no known car) that is the snapshot reading, exactly as before: the
  // home value is what the inverter reports for the busbar — even if
  // the spokes can't explain it (AC-coupled CT under-count, meter
  // inconsistency, etc.), the hub should surface the reading rather
  // than suppress it. The user's "the spokes don't sum to solar"
  // complaint on issue #275 is precisely a case where the snapshot
  // is the source of truth and the spokes are derived from it; we
  // do NOT refine `homeActive` to follow the spokes, because doing
  // so would hide the very signal the user wants to see. With the
  // option on the surfaced reading *is* the house load alone, so the hub
  // follows it — a car pushing the whole bus doesn't show an active "0W"
  // node, and the summary sentence (fed `homeReadingW` below) agrees.
  const homeActive = homeReadingW > noise;

  // A Gateway's mode registers are its own copy, not the AIO's (issue #428),
  // so they say nothing about what the battery is doing: leave the mode out.
  const batteryDisplay = batteryDisplayState(s, { now });
  const batteryPaused = batteryDisplay.state === 'paused';
  const dischargePaused = batteryDisplay.dischargePaused;
  const modeLabel = !deviceHasBatteryControls(s.device_type_code) ? undefined : batteryModeDisplayLabel(
    s.battery_mode,
    s.cosy_active,
    s.cosy_enabled,
    s.enable_charge,
    s.enable_discharge,
    s.charge_slots,
    s.discharge_slots,
    now,
    dischargePaused ? batteryDisplay.ownerLabel : undefined,
  );
  const batteryColor = socColor(s.soc);

  // --- Spoke colour rule (issue #170) ---
  //
  // The visual spokes are coloured by their **visual** source. The user
  // articulated three identity rules:
  //
  //  - "Solar to everywhere always yellow / amber" — solar wins the
  //    colour rule whenever it's on the spoke.
  //  - "Battery to all destinations always green" — battery wins when
  //    solar is absent and the battery is the source (so discharge and
  //    discharge_to_grid stay green even though the latter touches grid).
  //  - "Grid to everywhere always red" — grid takes over for grid-sourced
  //    spokes, including grid → battery charging (the battery is drawing
  //    from grid, so the line and moving ball should be red).
  //
  // Priority is therefore solar > grid-as-source > battery > home. This
  // locks the "Battery to all destinations" semantics for battery output,
  // while keeping grid-fed battery charging visibly red.
  const COLOUR_BY_IDENTITY: Record<FlowNodeId, string> = {
    solar: FLOW_COLORS.solar,
    battery: BATTERY_OUTPUT_COLOR,
    grid: FLOW_COLORS.grid,
    home: FLOW_COLORS.home,
    inverter: FLOW_COLORS.inverter,
    ev: FLOW_COLORS.ev,
  };
  const spokeColor = (from: FlowNodeId, to: FlowNodeId): string => {
    // The spoke to the car is the EV's own colour, like the node it ends at
    // and the charge post in the house view, not the home blue it starts from.
    if (to === 'ev') return COLOUR_BY_IDENTITY.ev;
    if (from === 'solar' || to === 'solar') return COLOUR_BY_IDENTITY.solar;
    if (from === 'grid') return COLOUR_BY_IDENTITY.grid;
    if (from === 'battery' || to === 'battery') return COLOUR_BY_IDENTITY.battery;
    if (to === 'grid') return COLOUR_BY_IDENTITY.grid;
    return COLOUR_BY_IDENTITY[from];
  };

  // --- Flows (watts always non-negative; direction via from/to) ---
  //
  // Home-centred topology: the inverter is treated as passive plumbing,
  // so every flow is spoken of relative to the *home* (the radial hub)
  // rather than the physical inverter. Solar generates INTO home, grid
  // imports INTO home / exports OUT of home, battery charges FROM home /
  // discharges INTO home. This matches how a homeowner thinks about
  // "what's powering my house" (the whole point of the radial diagram)
  // and is how consumer energy apps (Tesla, etc.) present it. The
  // inverter still appears as a passive info node below the diagram.
  const flows: EnergyFlow[] = [];
  const push = (
    id: string,
    from: FlowNodeId,
    to: FlowNodeId,
    watts: number,
    direction: FlowDirection,
    label: string,
  ): void => {
    // Colour is computed from the **visual** endpoint pair (after the
    // solar reroute) so the rendered spoke matches the colour the view-
    // model records. The colour may be revised once all flows exist (a
    // forward reference is needed because the solar reroute depends on
    // whether a `solar` flow exists in the same render). See
    // `colourFlowsFromVisualRoutes()`.
    flows.push({ id, from, to, watts, direction, label });
  };

  // Battery-charge source attribution (issue #170).
  //
  // The inverter reports a single `battery_power` for the charge wattage
  // but doesn't say which source fed it. We split the charge between
  // solar and grid by attribution priority: solar first (cheaper,
  // greener), grid only when charge exceeds solar. Then:
  //  - `charge` is the total battery-charge spoke (visually routed to
  //    start at solar when solar is sufficient, otherwise at grid).
  //  - `solar_charge` is the solar-only outer arc (solar → battery) when
  //    solar covers part of the charge. This is the visible line from
  //    Solar to Battery the user expects to see.
  //  - `grid_charge` is the grid → battery outer arc when grid contributes
  //    any portion. This is the visible line from Grid to Battery the
  //    user expects when grid is feeding the battery (issue #170).
  //  - `import` is reduced by the grid-charging portion so the red
  //    grid → home spoke only carries the home-direct portion and the
  //    totals balance: solar + grid − home = charge + export.
  //
  // Example: solar 1 kW, grid 3 kW importing, home 1 kW, charge 3 kW.
  //  - solar_charge: 1 kW (the whole of solar, min(solar, charge))
  //  - grid_charge: 2 kW (the excess)
  //  - import: 1 kW (the household portion, 3 − 2)
  //  - total wattage leaving grid: 1 + 2 = 3 kW ✓
  //
  // Another example: solar 1 kW, grid 0, home 1 kW, charge 0.
  //  - solar_charge: 0, grid_charge: 0, import: 0, solar_direct: 1 kW
  //
  // Attributing the *whole of solar* to the battery (even if some of it
  // could equally have gone to the home) keeps the diagram simple: the
  // user sees solar feeding home, and solar feeding battery, and grid
  // covering whatever remains. The maths balances because solar and
  // grid together must cover home + charge + export.
  // Charge-source attribution only applies while the battery is actually
  // charging. `absBattery` is the magnitude of charge OR discharge, so
  // without this gate a *discharging* battery's output is mistaken for
  // charge wattage — which then swallows the grid import via
  // `gridPortionToBattery` and hides the red grid→home line (reported
  // against issue #192: solar 500 W, battery discharging 4.6 kW, home
  // 6 kW, grid importing 910 W → the import spoke vanished).
  const solarChargeWatts = isCharging && solarActive
    ? Math.min(s.solar_power, absBattery)
    : 0;
  const gridChargeWatts = isCharging && isImporting
    ? Math.max(0, absBattery - solarChargeWatts)
    : 0;
  const gridPortionToBattery = Math.min(gridChargeWatts, absGrid);
  // Issue #188: the home node is the only place the EV draw is
  // surfaced in the home-centred topology — the import spoke and the
  // EV spoke are both drawn at their full wattages, and the home
  // node's sub-label carries the gross consumption (net + EV draw)
  // so the user can reconcile the spokes against the total. The
  // import is NOT reduced by the EV portion, and no separate
  // grid → ev spoke is emitted: the energy still flows through the
  // home bus the same way solar and battery spokes do.

  // Battery-discharge source attribution. When discharging, the battery
  // powers the home first and any surplus flows battery → grid. The
  // home-direct portion is `batteryToHome`; the surplus is `batteryToGrid`.
  // Both quantities may also consume part of the grid reading when the
  // export is partly battery-driven.
  //
  // When the house is at or below the noise floor (idle), we clamp the
  // home-direct portion to 0 rather than drawing a tiny battery → home
  // spoke into a hub that reads as idle. This is the same rule we apply
  // to the home hub node itself (`s.home_power > noise` to render the
  // node as "active"). Routing the full discharge to `discharge_to_grid`
  // also fixes issue #172, where the old code substituted `absBattery`
  // for `s.home_power` whenever the home was idle, swallowing the entire
  // battery output into a "battery → home" spoke for a house that
  // consumes nothing.
  //
  // When solar is also feeding home simultaneously, the battery's
  // home-direct portion is the *residual* home demand after solar's
  // contribution: `max(0, home - solarDirectToHomeW)`. Otherwise the
  // solar + discharge spokes together would overshoot home_power and
  // the excess would be unaccounted for (issue #275 discharge path).
  const effectiveHomePower = s.home_power > noise ? s.home_power : 0;
  // Solar direct-to-home wattage. When the battery is charging from solar,
  // `solarChargeWatts` is already attributed via the `solar_charge` spoke
  // (issue #170), so the home-direct spoke is reduced to avoid double-
  // claiming the same solar wattage (issue #275). The same reduction
  // matters when the battery is discharging: solar feeds home first, and
  // only the residual after solar's home-direct contribution is needed
  // from the battery.
  //
  // Declared here (before the discharge block that reads it) so the
  // discharge residual-home calculation can subtract solar's contribution
  // before deciding how much of the battery output reaches home vs grid.
  //
  // Three cases for the cap at `effectiveHomePower`:
  //  - home > noise: cap so solar doesn't over-claim the home busbar
  //    (issue #275 root cause — solar + discharge spokes were both
  //    claiming the whole home busbar at the same time).
  //  - home ≤ noise AND solarChargeWatts > 0 (idle house, battery
  //    charging): emit nothing into the idle hub — don't synthesise a
  //    noise-clamped spoke carrying wattage the meter denies exists
  //    (Jet-bundle report, issue #275 follow-up). The export spoke
  //    carries the solar surplus separately.
  //  - home ≤ noise AND no charging: keep the full solar spoke so the
  //    user sees solar visibly feeding home (matches existing test #124:
  //    `solar_power: 5000` with no home load). This branch does NOT
  //    over-claim because there's no battery charge already using the
  //    solar wattage.
  //
  // The export spoke computes its surplus off the *uncapped* solar minus
  // actual home + charge (see `solarSurplusW` below), so capping the
  // home-direct spoke doesn't shrink the export.
  const solarDirectToHomeW = solarActive
    ? (effectiveHomePower > 0
        ? Math.max(0, Math.min(s.solar_power - solarChargeWatts, effectiveHomePower))
        : (solarChargeWatts > 0
            // Bug fix (Jet-bundle report, issue #275 follow-up):
            // previously clamped to `noise` here, which could synthesise
            // up to `noise` watts of spoke that the meter denies exists.
            // The home is idle by definition (`effectiveHomePower = 0`);
            // route all remaining solar to the export spoke instead.
            ? 0
            : Math.max(0, s.solar_power - solarChargeWatts)))
    : 0;
  // When solar is also feeding home simultaneously, the battery's
  // home-direct portion is the *residual* home demand after solar's
  // contribution: `max(0, home - solarDirectToHomeW)`. Otherwise the
  // solar + discharge spokes together would overshoot home_power and
  // the excess would be unaccounted for (issue #275 discharge path).
  const residualHomeForBattery = Math.max(0, effectiveHomePower - solarDirectToHomeW);
  const batteryToHome = isDischarging
    ? Math.min(absBattery, residualHomeForBattery)
    : 0;
  const batteryToGrid = isDischarging
    ? Math.max(0, absBattery - batteryToHome)
    : 0;

  if (solarDirectToHomeW > noise) {
    push('solar', 'solar', 'home', solarDirectToHomeW, 'generate',
      `${formatPower(solarDirectToHomeW)} from solar`);
  }
  if (isImporting) {
    // The import spoke carries the full grid inflow (issue #188: the
    // energy is drawn routing through the home bus, so the import
    // spoke is the gross grid current, not reduced by the EV draw
    // — the home node's sub-label reveals the gross consumption
    // including the EV). The grid-charge spoke (emitted below
    // when grid feeds the battery) is a sub-spoke of the import
    // for source-attribution purposes; the home-direct portion is
    // import - grid_charge.
    const importDisplayW = Math.max(0, absGrid - gridPortionToBattery);
    if (importDisplayW > noise) {
      push('import', 'grid', 'home', importDisplayW, 'import',
        `${formatPower(importDisplayW)} importing`);
    }
  }
  // Export-spoke source attribution (issue #170 final simplification,
  // issue #275 solar-double-claim fix).
  //
  // Simple check the user articulated: "if solar < house load then no
  // solar export" — the rule is about the *solar-source* export, not
  // export in general. Three cases:
  //
  //  1. Solar is generating AND its own surplus exceeds home load: emit a
  //     yellow solar-driven `export` spoke of size (solar − home − charge)
  //     for the portion attributable to solar.
  //  2. Solar is off / solar is generating but solar ≤ home (no solar
  //     surplus): the export, if any, comes purely from a non-solar
  //     source (typically battery discharge_to_grid). Skip the `export`
  //     spoke entirely — drawing it would imply solar exports to grid
  //     when it doesn't.
  //  3. Battery discharge overflow is emitted independently via
  //     `discharge_to_grid`. That spoke carries any export attributable
  //     to the battery (and replaces a parallel `export` spoke for the
  //     same wattage).
  //
  // Net effect:
  //  - solar > home_load + solar_charge → `export` spoke drawn (yellow
  //    solar surplus).
  //  - solar ≤ home_load + solar_charge → no `export` spoke (solar
  //    doesn't export). Battery discharges still show as
  //    `discharge_to_grid` if applicable.
  //
  // The surplus is `solar - (home portion) - solar_charge` — note we use
  // the *uncapped* solar minus the actual home draw (not the clamped
  // `solarDirectToHomeW`), because if solar could've delivered more than
  // the home asked for, the surplus still exports. The home-direct cap
  // is only a display choice to avoid a phantom spoke when the inverter
  // disagrees about where the wattage actually went.
  const solarSurplusW = solarActive
    ? Math.max(0, s.solar_power - (s.home_power > noise ? s.home_power : 0) - solarChargeWatts)
    : 0;
  if (isExporting && solarSurplusW > noise) {
    push('export', 'home', 'grid', solarSurplusW, 'export',
      `${formatPower(solarSurplusW)} exporting`);
  }
  if (isCharging) {
    // Source attribution (issue #170): emit one or two source-attributed
    // spokes so the user sees explicit "Solar to Battery" / "Grid to
    // Battery" lines wherever the data supports them. We never emit the
    // synthetic aggregate `charge` flow alongside the splits — that would
    // double-count and visually confuse the eye (issue #170).
    //
    //  - solar only feeds the battery: `solar_charge` (yellow, solar →
    //    battery).
    //  - grid only feeds the battery: `grid_charge` (red, grid → battery).
    //  - both feed the battery: `solar_charge` + `grid_charge`, no
    //    aggregate `charge`.
    //  - solar = 0 and grid not importing (rare; e.g. the inverter reports
    //    charge without a recognised source — perhaps from the EV's V2H
    //    path): fall back to a single `charge` flow (home → battery, green)
    //    so the user still sees a battery-charging spoke.
    const splitCoversAll = solarChargeWatts + gridChargeWatts >= absBattery - noise;
    const onlySolarFeeds = solarChargeWatts > noise && gridChargeWatts <= noise;
    const onlyGridFeeds = gridChargeWatts > noise && solarChargeWatts <= noise;
    if (onlySolarFeeds) {
      push('solar_charge', 'solar', 'battery', solarChargeWatts, 'charge',
        `${formatPower(solarChargeWatts)} from solar to battery`);
    } else if (onlyGridFeeds) {
      push('grid_charge', 'grid', 'battery', gridChargeWatts, 'charge',
        `${formatPower(gridChargeWatts)} from grid to battery`);
    } else if (splitCoversAll) {
      // Both sources contribute — emit both split spokes, no aggregate.
      if (solarChargeWatts > noise) {
        push('solar_charge', 'solar', 'battery', solarChargeWatts, 'charge',
          `${formatPower(solarChargeWatts)} from solar to battery`);
      }
      if (gridChargeWatts > noise) {
        push('grid_charge', 'grid', 'battery', gridChargeWatts, 'charge',
          `${formatPower(gridChargeWatts)} from grid to battery`);
      }
    } else {
      // Fallback: no recognisable upstream source for the charge. Emit a
      // single `charge` spoke (home → battery) so the user still sees a
      // battery-charging indicator.
      push('charge', 'home', 'battery', absBattery, 'charge',
        `${formatPower(absBattery)} charging battery`);
    }
  }
  // When the battery is discharging, the export spoke IS the
  // discharge-to-grid overflow. The inverter reports a single grid_power
  // and a single home_power; if battery outflow exceeds home load, the
  // surplus shows up as `grid_power > 0` (export). We must not
  // double-count by emitting both `export` (home → grid) and
  // `discharge_to_grid` (battery → grid) for the same wattage (issue
  // #170 final user clarification: "only Battery flow to grid in this
  // scenario"). The discharge spoke itself carries only the home-direct
  // portion; the surplus appears as discharge_to_grid.
  if (isDischarging && batteryToHome > noise) {
    push('discharge', 'battery', 'home', batteryToHome, 'discharge',
      `${formatPower(batteryToHome)} from battery`);
  }
  // Battery → grid: discharge overflow that exceeds the house load. Drawn
  // directly battery→grid so the dot ends at the grid instead of the
  // house. Source is battery → the spoke stays BATTERY_OUTPUT_COLOR green
  // (issue #170, priority solar > grid-as-source > battery).
  //
  // Issue #281: gate on `isExporting` as well as the spoke magnitude, so
  // the diagram is self-consistent with the grid node display. When
  // `grid_power` is below the noise floor (e.g. 17W with a 20W threshold)
  // the grid node clamps to 0W; emitting a battery→grid spoke in that
  // state would draw a flow the user is told doesn't exist. The other
  // grid-touching spokes (solar→grid export, grid→home import,
  // grid→battery charge) are already gated on isExporting/isImporting;
  // this spoke was the lone holdout.
  if (isExporting && batteryToGrid > noise) {
    push('discharge_to_grid', 'battery', 'grid',
      batteryToGrid, 'export',
      `${formatPower(batteryToGrid)} exporting`);
  }
  // No self-flow for home: it is the hub, not a spoke. Its consumption is
  // shown as the hub node's value, not as a directed flow.
  if (evcActive) {
    // Issue #188: the EV spoke is drawn `home → ev` (energy routed
    // through the home bus, same as solar and battery spokes) at
    // the full `evcPower`. The import spoke above is NOT reduced by
    // the EV draw; the gross consumption (net + EV) is surfaced on
    // the home node's sub-label so the user can reconcile the
    // spokes against the total.
    push('ev', 'home', 'ev', evcPower, 'consume',
      `${formatPower(evcPower)} to EV`);
  }

  // Resolve spoke colours from the **visual** endpoint pair (after the
  // solar reroute of `charge` and `export`). Without this pass, the spoke
  // colour would be computed from the logical `from`/`to` only, missing
  // the fact that the rendered line starts at solar when solar is active
  // (issue #170: user expects solar-touched spokes to be yellow).
  for (const f of flows) {
    const v = visualEndpoints(f);
    f.color = spokeColor(v.from, v.to);
  }

  // (Hub-refinement removed — see the declaration of `homeActive`
  // above. The hub value follows the snapshot reading, not the spokes.)

  // Overall solar production as % of configured DC-string capacity (issue
  // #192): appended next to the Solar kW value so the user can see "how much
  // more is possible". Omitted (plain value) when no DC-string kWp is set.
  const solarOverallPct = solarOverallPercent(s.solar_power, s.solar_arrays);
  const solarValue = solarOverallPct == null
    ? formatVisualPower(s.solar_power, noise)
    : `${formatVisualPower(s.solar_power, noise)} (${formatPercent(solarOverallPct)})`;

  // Grid current from the built-in grid CT meter when one is available
  // (issue #192): three-phase / HV expose it as a synthetic meter at address
  // 0x00, and real measured amps are more useful than frequency. Single-phase
  // has no grid meter, so it falls back to the grid frequency (V/Hz).
  const gridAmps = gridMeterCurrentA(
    s.meters,
    opts.gridMeterAddress ?? GRID_CT_AUTO,
    absGrid > noise ? absGrid : 0,
    s.grid_voltage,
  );
  const gridUnit = gridAmps != null
    ? `${formatVoltage(s.grid_voltage)}/${formatCurrent(gridAmps)}`
    : `${formatVoltage(s.grid_voltage)}/${formatFrequency(s.grid_frequency)}`;
  // Battery V/A under the power value. The current is a magnitude, like the
  // power value and the Battery / Inverter pages; direction lives in the
  // status word. It reads 0 while the power is within the noise floor so it
  // agrees with the "0W" value (as gridAmps does above). Hidden when either
  // reading is missing (Gateway sends null) or the voltage is 0 — a battery
  // never reads 0V, so that's the sanitizer rejecting it or no BMS data yet.
  const batteryMeasurements = s.battery_voltage > 0 && Number.isFinite(s.battery_voltage)
    && Number.isFinite(s.battery_current)
    ? `${formatVoltage(s.battery_voltage)}/${formatCurrent(absBattery > noise ? Math.abs(s.battery_current) : 0)}`
    : undefined;

  // --- Nodes (pre-formatted strings; renderer is dumb) ---
  const nodes: FlowNode[] = [
    {
      id: 'solar',
      label: 'Solar',
      value: solarValue,
      percentText: solarOverallPct == null ? undefined : formatPercent(solarOverallPct),
      // PV1 voltage drives the volts label; when the dongle reports a real
      // voltage we show "V/A" (matches the legacy inverter-centred diagram).
      // PV strings without voltage telemetry (some gateways) fall back to
      // current only.
      unit: s.pv1_voltage > 0
        ? `${formatVoltage(s.pv1_voltage)}/${formatCurrent(s.pv1_current + s.pv2_current)}`
        : formatCurrent(s.pv1_current + s.pv2_current),
      color: FLOW_COLORS.solar,
      active: solarActive,
      status: solarActive ? 'Generating' : 'Idle',
    },
    {
      id: 'grid',
      label: 'Grid',
      // Direction lives in the status word below the node ("Importing" /
      // "Exporting"), so the magnitude is shown as a plain positive number
      // here. The old `+` / `-` prefix on the value was redundant with the
      // badge and read as "negative discharge" to non-technical users.
      value: formatVisualPower(absGrid, noise),
      unit: gridUnit,
      color: FLOW_COLORS.grid,
      active: isImporting || isExporting,
      status: isImporting ? 'Importing' : isExporting ? 'Exporting' : 'Idle',
    },
    {
      id: 'home',
      label: 'Home',
      // Issue #457: with the "Home Excludes Car Charging" option on this is
      // the house load alone (home power minus the car, floored at zero);
      // otherwise the gross busbar reading as before. The flows stay on
      // the gross value either way.
      value: formatVisualPower(homeReadingW, noise),
      unit: 'Consumption',
      color: FLOW_COLORS.home,
      active: homeActive,
    },
    {
      id: 'battery',
      label: 'Battery',
      // Magnitude only — the "Charging" / "Discharging" / "Idle" badge
      // (and the SOC · mode unit line) already tells the user which way
      // the energy is flowing. Showing "-839W" alongside a "Discharging"
      // label made it look like a bug.
      value: formatVisualPower(absBattery, noise),
      unit: modeLabel ? `${formatPercent(s.soc)} · ${modeLabel}` : formatPercent(s.soc),
      socText: formatPercent(s.soc),
      mode: modeLabel,
      subLabel: batteryMeasurements,
      color: batteryColor,
      ringPercent: s.soc,
      capPercent: capLineSoc(s) ?? undefined,
      active: isCharging || isDischarging,
      status: batteryPaused
        ? 'Paused'
        : isCharging ? 'Charging' : isDischarging ? 'Discharging' : 'Idle',
    },
    {
      id: 'inverter',
      label: 'Inverter',
      value: s.device_type_display || '—',
      unit: formatTemp(s.inverter_temperature),
      color: FLOW_COLORS.inverter,
      active: solarActive || isImporting || isExporting || isCharging || isDischarging,
    },
  ];
  if (opts.showEvc) {
    // Render the session energy inline with the power as `7.7kW(23kWh)`
    // (issue #189). The kWh only appears when > 0 — a brand-new session
    // with no energy delivered yet stays as a bare power reading rather
    // than flashing `7.7kW(0.0kWh)`. The cable state keeps its own
    // sub-label line below the value.
    const evcKwh = opts.evcSessionEnergyKwh ?? 0;
    const powerStr = formatVisualPower(evcPower, noise);
    const evcValue = evcKwh > 0
      ? `${powerStr}(${formatSessionEnergy(evcKwh)})`
      : powerStr;
    nodes.push({
      id: 'ev',
      label: 'EV',
      value: evcValue,
      unit: opts.evcCharger
        ? evcNodeLabel(
          evcActive,
          opts.evcCharger.connected,
          opts.evcCharger.everConnected,
          opts.evcCharger.chargingState,
        )
        : evcActive ? 'Charging' : 'Idle',
      subLabel: opts.evcCableLabel,
      color: FLOW_COLORS.ev,
      active: evcActive,
    });
  }

  const maxFlowWatts = Math.max(...flows.map((f) => f.watts), 1);

  return {
    nodes,
    flows,
    summaryText: buildSummaryText({
      solarActive,
      solarWatts: s.solar_power,
      isExporting,
      exportWatts: absGrid,
      isImporting,
      importWatts: absGrid,
      isCharging,
      chargeWatts: absBattery,
      isDischarging,
      dischargeWatts: absBattery,
      homeActive,
      // Issue #457: the summary's home figures follow the displayed reading
      // (the house load alone when the option is on), so "Home is consuming
      // X" never contradicts the node beside it.
      homeWatts: homeReadingW,
      evcActive,
      evcWatts: evcPower,
      noise,
    }),
    maxFlowWatts,
  };
}

// ---------------------------------------------------------------------------
// Summary sentence
// ---------------------------------------------------------------------------

interface SummaryInputs {
  solarActive: boolean;
  solarWatts: number;
  isExporting: boolean;
  exportWatts: number;
  isImporting: boolean;
  importWatts: number;
  isCharging: boolean;
  chargeWatts: number;
  isDischarging: boolean;
  dischargeWatts: number;
  homeActive: boolean;
  homeWatts: number;
  evcActive: boolean;
  evcWatts: number;
  noise: number;
}

/**
 * Build a single plain-English sentence describing the current energy state.
 *
 * Two sentence shapes:
 *
 * 1. **Home is being powered** (home load + at least one source):
 *    `"{sources} {is/are} powering the home{, + destinations}."`
 *    e.g. "Solar is powering the home, charging the battery and exporting
 *    4.3kW to the grid."
 *
 * 2. **No home load** (or no recognised source): describe generation and
 *    where the energy is going.
 *    e.g. "Solar is generating 5.0kW and charging the battery."
 *
 * When nothing at all is active it reads `"System is idle."`. Sub-threshold
 * values are treated as zero (the caller already gated them) so the sentence
 * never mentions a 3W "import". Source order is solar → battery → grid,
 * matching how a homeowner thinks about "what's powering my house".
 *
 * Kept pure (watts figures pass through [`formatPower`]) so it unit-tests
 * against exact strings.
 */
export function buildSummaryText(inp: SummaryInputs): string {
  const destinations = destinationClauses(inp);

  // --- Sources into the home, in priority order ---
  const sources: string[] = [];
  if (inp.solarActive) sources.push('Solar');
  if (inp.isDischarging) sources.push('the battery');
  if (inp.isImporting) sources.push('the grid');

  // Case 1: home load with at least one recognised source.
  if (inp.homeActive && sources.length > 0) {
    const subject = joinList(sources);
    const verb = sources.length === 1 ? 'is' : 'are';
    let sentence = `${cap(subject)} ${verb} powering the home`;
    if (destinations.length > 0) {
      sentence += `, ${joinList(destinations)}`;
    }
    return `${sentence}.`;
  }

  // Nothing flowing at all.
  if (sources.length === 0 && destinations.length === 0) {
    if (inp.homeActive) return `Home is consuming ${formatPower(inp.homeWatts)}.`;
    return 'System is idle.';
  }

  // Home load present but no source classified active (e.g. everything under
  // threshold except the home reading) — don't pretend a source exists.
  if (inp.homeActive) {
    return `Home is consuming ${formatPower(inp.homeWatts)}.`;
  }

  // Case 2: no home load — narrate generation + destinations.
  const parts: string[] = [];
  if (inp.solarActive) parts.push(`Solar is generating ${formatPower(inp.solarWatts)}`);
  if (inp.isDischarging) parts.push(`the battery is discharging ${formatPower(inp.dischargeWatts)}`);
  if (inp.isImporting) parts.push(`importing ${formatPower(inp.importWatts)} from the grid`);
  parts.push(...destinations);
  if (parts.length === 0) return 'System is idle.';
  parts[0] = cap(parts[0]);
  return `${joinList(parts)}.`;
}

/** Clauses describing where energy is going (not into the home). */
function destinationClauses(inp: SummaryInputs): string[] {
  const out: string[] = [];
  if (inp.isCharging) out.push(`charging the battery at ${formatPower(inp.chargeWatts)}`);
  if (inp.isExporting) out.push(`exporting ${formatPower(inp.exportWatts)} to the grid`);
  if (inp.evcActive) out.push(`charging the EV at ${formatPower(inp.evcWatts)}`);
  return out;
}

/** Join a list with commas and a final "and" (no Oxford comma): [a,b,c] → "a, b and c". */
function joinList(items: string[]): string {
  if (items.length <= 1) return items.join('');
  return `${items.slice(0, -1).join(', ')} and ${items.at(-1)}`;
}

/** Capitalise the first letter (sentences start with a lowercased clause). */
function cap(s: string): string {
  return s.length === 0 ? s : s[0].toUpperCase() + s.slice(1);
}
