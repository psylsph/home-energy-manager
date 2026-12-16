import type { ChargeCapStateName } from './chargeCap';
import type { PlanStrategy } from './forecast';
import type { ScheduleResetInfo } from './scheduleReset';

/** What the house figures did with the second HEM on the last reading (#456). */
export type SecondUnitState = 'merged' | 'unreachable' | 'stale' | 'invalid';

export interface SecondUnitInfo {
  state: SecondUnitState;
  /** Seconds since the second unit's reading; absent before its first answer. */
  age_secs?: number;
  solar_power: number;
  battery_power: number;
  soc: number;
  battery_capacity_kwh: number;
  today_charge_kwh: number;
  today_discharge_kwh: number;
}

export interface InverterSnapshot {
  timestamp: number;
  solar_power: number;
  pv1_power: number;
  pv2_power: number;
  pv1_voltage: number;
  pv2_voltage: number;
  pv1_current: number;
  pv2_current: number;
  battery_power: number;
  soc: number;
  battery_voltage: number;
  battery_current: number;
  battery_state: 'idle' | 'charging' | 'discharging';
  battery_temperature: number;
  battery_capacity_kwh: number;
  /**
   * Instantaneous Emergency Power Supply (EPS) output power in watts
   * (IR(31) `p_backup`). Only populated on device families with an AC
   * output stage (AC-coupled, All-in-One). On grid-connected systems
   * this reads 0; during a grid outage the EPS-leg load increases as
   * backup circuits come online. Hidden from the Battery panel when
   * the value is 0 — see `BatteryPanel.tsx`.
   */
  eps_power_w: number;
  /**
   * The inverter's AC-side power in watts (IR 24 `p_inverter_out`): + = out,
   * − = drawing from AC. `battery_power` is the DC side; the gap is
   * conversion loss. Null/absent on Gateway and three-phase models.
   */
  inverter_output_power?: number | null;
  grid_power: number;
  grid_voltage: number;
  grid_frequency: number;
  grid_online: boolean;
  grid_loss: boolean;
  inverter_trip: boolean;
  battery_over_temp: boolean;
  home_power: number;
  inverter_temperature: number;
  inverter_time: string;
  today_solar_kwh: number;
  today_pv1_kwh: number;
  today_pv2_kwh: number;
  today_import_kwh: number;
  today_export_kwh: number;
  today_charge_kwh: number;
  total_import_kwh: number;
  total_export_kwh: number;
  total_solar_kwh: number;
  total_charge_kwh: number;
  total_discharge_kwh: number;
  total_throughput_kwh: number;
  /**
   * Cumulative inverter operating hours (IR(47-48) `work_time_total`).
   * Monotonically non-decreasing over the inverter's lifetime; the backend
   * caps this at 876 000 hours (100 years) to reject uint32 rollovers and
   * uninitialised-register garbage. Drives the "Inverter: 3y 4m old"
   * display on the Inverter page. 0 means the inverter hasn't reported a
   * value yet — UI hides the row in that case.
   */
  operating_hours: number;
  today_discharge_kwh: number;
  today_consumption_kwh: number;
  /**
   * Cumulative home energy consumption today (kWh), integrated from
   * `home_power`. Always monotonic during the day; resets at midnight.
   * Use this for "Consumption Today" displays instead of the formula-
   * derived `today_consumption_kwh` which can decrease when the battery
   * keeps AC-charging from the grid after solar stops.
   */
  home_energy_today_kwh: number;
  battery_modules: BatteryModule[];
  battery_mode: 'unknown' | 'eco' | 'eco_paused' | 'timed_demand' | 'timed_export' | 'export_paused';
  /** Raw Eco / self-consumption register HR27: 1 = Eco, 0 = export/max-power mode. */
  battery_power_mode?: number;
  battery_reserve: number;
  charge_rate: number;
  discharge_rate: number;
  active_power_rate: number;
  max_battery_power_w: number;
  max_ac_power_w: number;
  /**
   * Export power limit in watts (0 = unlimited / not configured).
   * Populated only for models that expose the relevant register:
   *   - Single-phase (incl. HV Gen3 / AIO Hybrid): read from HR(26)
   *     `grid_port_max_power_output`, the rated hardware max (not a setting)
   *   - Three-phase (0x40xx / 0x60xx): read from HR(1102) in W, but only while
   *     HR(1103) enables it (otherwise 0)
   *   - EMS / Gateway: read from HR(2071)
   * On other models this stays at its default of 0.
   */
  export_limit_w: number;
  target_soc: number;
  enable_charge_target: boolean;
  enable_charge: boolean;
  enable_discharge: boolean;
  auto_winter_active: boolean;
  /** Charge cap (issue #426) on and supported by this inverter. */
  charge_cap_enabled?: boolean;
  /** The SOC the charge cap stops charging at. */
  charge_cap_soc?: number;
  /** What the charge cap is doing. */
  charge_cap_state?: ChargeCapStateName;
  charging_mode?: 'standard' | 'cosy' | 'agile' | 'agile_charge' | 'agile_discharge' | 'adaptive';
  adaptive_charge_enabled?: boolean;
  adaptive_charge_state?: 'inactive' | 'outside_window' | 'preferred' | 'recovery' | 'suspended_auto_winter' | 'restoring' | 'error';
  adaptive_charge_period?: number | null;
  adaptive_charge_desired_rate_percent?: number | null;
  load_limiter_active: boolean;
  temperature_limiter_active?: boolean;
  /** The battery is held for an Intelligent Octopus Go smart charge (#394). */
  dispatch_hold_active?: boolean;
  /** HEM is topping the battery up during a smart charge (issue #434). */
  dispatch_charge_active?: boolean;
  /** Set while a dongle factory reset is flagged and not yet restored or dismissed (issue #397). */
  schedule_reset?: ScheduleResetInfo | null;
  /** The second inverter folded into the house figures; absent unless a second HEM is set (#456). */
  second_unit?: SecondUnitInfo | null;
  cosy_active: boolean;
  cosy_enabled: boolean;
  /** Why Cosy is not running: 'pause', 'force', 'calibration', 'dispatch_hold' or 'safety'; empty or absent when nothing blocks it. */
  cosy_blocked_by?: string;
  /** True while a Cosy slot is running or about to start and Cosy is blocked. */
  cosy_slot_at_risk?: boolean;
  /** Why Agile did not act: 'timed_export', 'manual_mode', 'pause', 'force', 'calibration', 'dispatch_hold' or 'safety'; empty or absent when nothing blocks it. */
  agile_blocked_by?: string;
  agile_active: boolean;
  agile_state: 'idle' | 'charging' | 'discharging';
  agile_enabled: boolean;
  /**
   * Active Agile Octopus scope. Replaces the boolean `agile_enabled`
   * for new code paths. Front-end derives its `chargeMode` from this
   * field plus the cosy flag. Defaults to `'off'` for backends that
   * predate the slot-based refactor.
   */
  agile_scope?: 'off' | 'full' | 'charge_only' | 'discharge_only';
  /**
   * True when the Forecast plan's nightly auto-refresh is enabled: the
   * backend re-sizes charge slot 1 from the live SOC before each cheap
   * period. Stamped by the poll loop from settings.
   */
  forecast_plan_auto_refresh?: boolean;
  /** Unix seconds when HEM puts the charge limit back, while a spread charge
   * holds it down (issue #508); null or absent otherwise. */
  plan_charge_limit_back_at?: number | null;
  /** True when the Forecast plan's auto-apply trigger is enabled: the
   * backend applies the plan the configured minutes before each cheap
   * tariff window and notifies the user. Stamped by the poll loop. */
  forecast_plan_auto_apply_enabled?: boolean;
  max_charge_slots: number;
  max_discharge_slots: number;
  charge_slots: ScheduleSlot[];
  discharge_slots: ScheduleSlot[];
  meters: MeterData[];
  inverter_serial: string;
  firmware_version: string;
  dsp_firmware_version: string;
  dc_dsp_firmware_version: string;
  device_type: string;
  device_type_display: string;
  device_type_code: string;
  battery_calibration_stage: number;
  enable_ammeter: boolean;
  enable_reversed_ct_clamp: boolean;
  meter_type: number;
  supports_battery_calibration: boolean;
  /** Battery Cutoff HR 114 (issue #540): the SOC the inverter stops
   * discharging at in every mode. Shown as read, even below 4. Null when not
   * read (three-phase, Gateway, batteryless) or the read was corrupt. */
  battery_cutoff?: number | null;
  /** The firmware ignores Minimum SOC and stops only at the Battery Cutoff
   * (a Gen 1 on 4xx firmware, issues #540, #541), so the cutoff is the
   * everyday floor. Stamped by the poll loop. */
  ignores_minimum_soc?: boolean;
  /** The Control page offers the Battery Cutoff: every single-phase model
   * with a battery (issue #542). Stamped by the poll loop. */
  supports_battery_cutoff?: boolean;
  ac_eps_enabled: boolean;
  ac_export_priority: number;
  /** Battery pause mode HR318: 0 disabled, 1 pause charge, 2 pause discharge, 3 pause both. */
  battery_pause_mode?: number;
  /** Battery pause slot HR319/320. For Timed Discharge, HEM displays the inverse as the demand window. */
  battery_pause_slot?: ScheduleSlot;
  /** The pause registers keep failing to read (the poll loop backed off), so the pause values shown are the last good ones. */
  battery_pause_read_failing?: boolean;
  /** HR318 alone works here (Gen1/AC3): HR319/320 are ignored, so mode 2/3 blocks all day. */
  battery_pause_mode_only?: boolean;
  /** HEM features holding the shared native HR318 pause (issue #529): charge_cap, load_limiter, temperature_limiter, dispatch_hold, native_pause. */
  native_pause_owners?: string[];
  /** The pause in force and why (issue #529): an owner name, reserve, timed_discharge, charge_pause or native_pause. */
  discharge_pause_source?: string | null;
  /** The dashboard Pause is saved, whether or not the native record holds it yet (#529). */
  manual_pause_requested?: boolean;

  // -- Gateway-specific (absent on every other device; optional for backward compat) --
  parallel_aio_count?: number;
  parallel_aio_online?: number;
  per_aio_soc?: number[];
  per_aio_power?: number[];
  per_aio_charge_today_kwh?: number[];
  per_aio_discharge_today_kwh?: number[];
  per_aio_serial?: string[];
  gateway_software_version?: string;
  gateway_work_mode?: number;
  gateway_fault_codes?: string[];
  first_inverter_serial?: string;

  // -- Solar arrays (issue #110: "% of max" display) --
  /** Configured solar arrays with rated capacity (kWp), built server-side
   *  from the user's Settings. Combines DC strings (PV1/PV2) and external
   *  CT meters labelled as solar (AC-coupled / separate inverters). Empty
   *  until the user opts in. See `SolarArraySummary`. */
  solar_arrays?: SolarArraySummary[];
  /** PV1 output as a percentage of its rated peak capacity (kWp). Null when
   *  no rated capacity is configured. Stored in history for charting. */
  pv1_pct?: number | null;
  /** PV2 output as a percentage of its rated peak capacity (kWp). */
  pv2_pct?: number | null;
}

export interface BatteryModule {
  index: number;
  soc: number;
  temperature: number;
  voltage: number;
  current: number;
  serial: string;
  num_cycles: number;
  num_cells: number;
  cell_voltages: number[];
  cell_temperatures: number[];
  bms_firmware: number;
  capacity_ah: number;
  design_capacity_ah: number;
  remaining_capacity_ah: number;
  bms_status_registers?: number[];
  bms_status?: number[];
  bms_warnings?: number[];
}

/** Where a surfaced solar array's power reading comes from (issue #110).
 *  - `pv1` / `pv2`: DC strings on a hybrid / DC-coupled inverter.
 *  - `meter`: external CT clamp at device address 1-8 (AC-coupled /
 *    separate inverter); `meter_address` carries the address. */
export type SolarArraySource = 'pv1' | 'pv2' | 'meter';

/** One solar array surfaced for "% of max" display (issue #110). Built each
 *  poll from the user's configured arrays (DC strings with a rated kWp, or
 *  external CT meters labelled as solar). */
export interface SolarArraySummary {
  source: SolarArraySource;
  /** Display name. Empty → the UI falls back to a label derived from
   *  `source` (PV1 / PV2 / the meter address). */
  name: string;
  /** Live AC power output in watts (unsigned). */
  power_w: number;
  /** Rated peak capacity in kW (kWp). 0 = not configured (hide the %). */
  rated_kw: number;
  /** Energy produced today in kWh, when known. `null` for meter-backed
   *  arrays (CT meters only expose cumulative totals). */
  today_kwh: number | null;
  /** CT meter device address for `meter`-source arrays (1-8). `null` for
   *  DC strings. */
  meter_address: number | null;
}

/** A user-configured external solar array measured by a GivEnergy CT clamp
 *  (issue #110). Stored in Settings and POSTed to `/api/settings`. */
export interface SolarArrayConfig {
  /** CT meter device address this array is wired to (1-8). */
  meter_address: number;
  /** Display name (e.g. "East roof"). */
  name: string;
  /** Rated peak capacity in kW (kWp). 0 hides the % display. */
  rated_kw: number;
}

export interface ScheduleSlot {
  enabled: boolean;
  start_hour: number;
  start_minute: number;
  end_hour: number;
  end_minute: number;
  target_soc: number;
}

/**
 * Response shape for POST /api/control/mode. The backend echoes a captured
 * discharge schedule in `discharge_slots_backup` when entering Eco / Pause /
 * Export Paused with a configured schedule, so the frontend can stage the
 * saved slots as pending edits and surface them in the Eco-mode UI after
 * an Eco→Timed→Eco round-trip. See issue #137.
 */
export interface SetModeResponse {
  ok: boolean;
  message?: string;
  error?: string;
  discharge_slots_backup?: ScheduleSlot[];
}

export interface TariffSlot {
  start: string;   // "HH:MM"
  end: string;     // "HH:MM" — "23:59" for final slot (inclusive, covers minute 1439)
  rate: number;    // £/kWh
}

export interface TariffConfig {
  slots: TariffSlot[];
}

export interface PollSettings {
  host: string;
  port: number;
  serial: string;
  interval_secs: number;
  http_port: number;
  import_tariff: number;
  export_tariff: number;
  /**
   * Optional daily fixed cost for the import direction, in pence/day (p/day).
   * Sourced from UK-style tariffs (Octopus Flux, etc.) that charge a flat
   * standing fee on top of the per-kWh rate. Defaults to 0 (no standing
   * charge) when absent from the persisted settings file — older installs
   * didn't carry the field. Issue #131.
   */
  import_standing_charge_p_per_day?: number;
  /** Home load above this (kW) is treated as the car charging (issue #454); null = off. */
  forecast_exclude_load_above_kw?: number | null;
  /** Charger current in amps for the car-charging estimate (issue #454). */
  car_charger_current_a?: number;
  import_tariff_config: TariffConfig | null;
  export_tariff_config: TariffConfig | null;
  /** Whether Energy Tariffs are typed in or followed from Octopus (issue #455). */
  tariff_source?: 'manual' | 'octopus';
  /** The tariff code each part last followed; a part that is set is locked while following. */
  octopus_tariff_applied?: {
    import: string | null;
    export: string | null;
    gas: string | null;
    at: number | null;
  };
  /** Gas unit rate and standing charge, in pence (issue #455). */
  gas_tariff_p_per_kwh?: number;
  gas_standing_charge_p_per_day?: number;
  /** Authenticated Octopus customer-consumption integration (issue #212). */
  octopus_account_number?: string;
  /** The secret itself is never returned by GET /api/settings. */
  octopus_api_key_configured?: boolean;
  octopus_gas_enabled?: boolean;
  octopus_gas_unit?: 'unknown' | 'kwh' | 'm3';
  octopus_economy7_start?: string;
  octopus_economy7_end?: string;
  hidden_panels: string[];
  evc_host: string;
  evc_port: number;
  disable_auto_discovery: boolean;
  /** Address of a second HEM read for the house figures; empty when none (#456). */
  second_hem_url?: string;
  /** Whether the user has opted in to launching the app on system login.
   *  Wired through tauri-plugin-autostart (HKCU\…\Run on Windows,
   *  LaunchAgent on macOS, ~/.config/autostart/*.desktop on Linux).
   *  See issue #117. */
  autostart_enabled: boolean;
  /** When true, the window's close button hides to the system tray instead
   *  of quitting (issue #217). Takes effect immediately; the close handler
   *  reads it live from the persisted settings. */
  minimise_to_tray: boolean;
  /** When true, the app launches with its window hidden in the tray
   *  (issue #217). Read once at startup, so it applies on the next launch. */
  start_minimised: boolean;
  /** When true, the backend periodically checks GitHub for a newer release
   *  and the frontend shows a dismissible "new version available" banner.
   *  Defaults to on; the only data sent is the user's IP to api.github.com. */
  check_for_updates?: boolean;
  /** Whether an authenticated external API key is configured. */
  api_key_configured?: boolean;
  /** Last four characters of the configured external API key, if any. */
  api_key_last4?: string;
  /** True while a legacy plaintext key still awaits its one-time migration. */
  api_key_legacy_pending?: boolean;
  /** Port for the authenticated external API server (0 = disabled). */
  api_port: number;
  /** Explicit bind address; null = legacy all-interfaces default. */
  api_bind_address?: string | null;
  /** Exact browser origins allowed by CORS; null = no CORS headers. */
  api_allowed_origins?: string[] | null;
  /** Explicit opt-in for Quick Actions on the authenticated integration API. */
  api_control_enabled?: boolean;
  // -- Solar array capacities (issue #110) --
  /** Rated peak capacity (kWp) of the PV1 DC string (hybrid). 0 = unset. */
  pv1_rated_kw?: number;
  /** Issue #283: battery efficiencies for the Forecast SOC projection,
   * 0–1 (backend validates 0.5–1.0). */
  forecast_charge_efficiency?: number;
  forecast_discharge_efficiency?: number;
  /** When true, the backend re-sizes charge slot 1 from the live SOC
   * shortly before each cheap period (the Forecast plan's nightly
   * refresh). Opt-in; defaults to false. */
  forecast_plan_auto_refresh?: boolean;
  /** When true, the backend applies the calculated charging plan
   * automatically the configured minutes before the cheap charging
   * tariff window and notifies the user. Supersedes the nightly
   * auto-refresh while on. Opt-in; defaults to false. */
  forecast_plan_auto_apply_enabled?: boolean;
  /** Minutes before the cheap charging tariff window's start at which
   * the auto-apply trigger fires (0–120). Defaults to 30. */
  forecast_plan_auto_apply_lead_minutes?: number;
  /** How the Planner sizes the cheap-period charge (issue #359). Defaults
   * to `min_soc`. */
  forecast_plan_strategy?: PlanStrategy;
  /** Plan a charge before every cheap period, not just the cheapest
   * (issue #453). Opt-in; defaults to false. */
  forecast_plan_every_cheap_window?: boolean;
  forecast_plan_spread_charge?: boolean;
  /** Rated peak capacity (kWp) of the PV2 DC string. 0 = unset. */
  pv2_rated_kw?: number;
  /** External solar arrays measured by CT clamps (AC-coupled). */
  solar_arrays?: SolarArrayConfig[];
  /** CT meter names (issue #473), keyed by decimal address "1"-"8". */
  meter_names?: Record<string, string>;
  /** Show the car's planned Octopus charges in the Next Charge card (issue #474). */
  status_show_car_charging?: boolean;
  /** Show the battery runtime line in the Battery Level card (issues #472, #476). */
  status_show_battery_runtime?: boolean;
  /** Show the status words under the orbit's nodes (issue #498; default on). */
  status_show_flow_status_words?: boolean;
  /** Show the Status Home load without the car's charging (issues #457, #498). */
  status_home_excludes_car?: boolean;
}

export interface DiscoveredInverter {
  host: string;
  port: number;
  serial: string | null;
  generation: string | null;
}

export interface DiscoveredEvc {
  host: string;
  port: number;
  serial: string | null;
}

export type ConnectionState = 'connected' | 'reconnecting' | 'disconnected';

export interface StatusResponse {
  ok: boolean;
  connection: ConnectionState;
  host: string;
  lan_ip: string | null;
  connected_since_epoch_ms: number | null;
  connect_failures: number;
}

export interface WsSnapshotMessage {
  type: 'snapshot';
  // All InverterSnapshot fields at top level
  [key: string]: unknown;
}

export interface WsConnectionMessage {
  type: 'connection';
  state: ConnectionState;
  host: string;
}

export interface MeterData {
  /** Modbus device address. External CT clamps use 0x01-0x08; 0 marks the
   * synthetic built-in grid CT (three-phase / HV models, no external meter). */
  address: number;
  v_phase_1: number;
  v_phase_2: number;
  v_phase_3: number;
  i_phase_1: number;
  i_phase_2: number;
  i_phase_3: number;
  i_total: number;
  p_active_phase_1: number;
  p_active_phase_2: number;
  p_active_phase_3: number;
  p_active_total: number;
  p_reactive_total: number;
  p_apparent_total: number;
  pf_total: number;
  frequency: number;
  e_import_active_kwh: number;
  e_export_active_kwh: number;
}

export interface TimePoint {
  t: number;
  v: number;
}

export type HistoryRange = '1h' | '6h' | '12h' | '24h' | 'today' | '7d' | '30d' | 'month' | '6m' | '1y';

/** Additive totals for the exact range selected on the History page. */
export interface HistorySummary {
  solar_generated_kwh: number;
  battery_charged_kwh: number;
  battery_discharged_kwh: number;
  grid_imported_kwh: number;
  grid_exported_kwh: number;
  home_consumed_kwh: number;
  /**
   * The car's share of `home_consumed_kwh`, estimated from home power above
   * the car-charging threshold (issue #454). `null` when no threshold is set.
   */
  car_kwh?: number | null;
  /**
   * What the car's charging cost over the window, already part of
   * `import_cost_gbp` (issue #454); `null` when no threshold is set.
   */
  car_cost_gbp?: number | null;
  /** The part of the car's energy that came from the grid, which is what was priced. */
  car_grid_kwh?: number | null;
  import_cost_gbp: number;
  export_income_gbp: number;
  net_cost_gbp: number;
}

/**
 * Response shape of `GET /api/latest-version`. The backend caches the latest
 * GitHub release in a background loop and serves this read-only; it never
 * makes a network call on the request path. `latest_version` / `release_url`
 * are absent while the cache is still empty (first ~30s after startup, or if
 * GitHub is unreachable).
 */
export interface LatestVersionInfo {
  /** The installed app version (e.g. `"0.70.2"`). */
  current_version: string;
  /** Latest release version from GitHub, or `null` while the cache is cold. */
  latest_version: string | null;
  /** Browser-friendly release URL (opened by the banner's link). */
  release_url: string | null;
  /** True when `latest_version` is strictly newer than `current_version`. */
  update_available: boolean;
  /** True while a background fetch is in flight (cold-start indicator). */
  checking?: boolean;
  /** ISO timestamp of the last cache refresh (best-effort, informational). */
  last_checked_at?: string | null;
  /** Present when the user has opted out of update checking entirely. */
  disabled?: boolean;
}

/** Lifecycle of a one-off Timed Export booking (`/api/export-once`). */
export type ExportOnceState = 'pending' | 'active' | 'done' | 'cancelled' | 'failed';

/**
 * A booked one-off export. `start`/`end` are `YYYY-MM-DD HH:MM` on the
 * inverter's clock. While `active`, `original` holds the slot content that
 * returns when the export ends.
 */
export interface ExportOnceEvent {
  id: string;
  slot: number;
  start: string;
  end: string;
  target_soc: number;
  source: string;
  state: ExportOnceState;
  original?: { slot: ScheduleSlot; schedule_enabled: boolean } | null;
  applied?: boolean;
  note?: string | null;
}

/** Response of `GET /api/export-once`. */
export interface ExportOnceListResponse {
  ok: boolean;
  /** Inverter-local `YYYY-MM-DD HH:MM`. */
  now: string;
  events: ExportOnceEvent[];
}

/** Saving Sessions behaviour set on the Octopus page. */
export type SavingSessionsMode = 'off' | 'alert' | 'export';

/** A joined Octopus Saving Session that has not finished yet (UTC instants). */
export interface SavingSession {
  id: number;
  start: string;
  end: string;
  reward_octopoints_per_kwh: number | null;
  announced: boolean;
  /** The user chose not to export for this session. */
  skipped: boolean;
  /** How the export for this session stands. Null outside Alert and Export. */
  export: {
    state: 'booked' | 'running' | 'done' | 'cancelled' | 'failed' | 'skipped' | 'error';
    detail?: string | null;
  } | null;
}

/** Response of `GET /api/octopus/sessions`. */
export interface SavingSessionsResponse {
  ok: boolean;
  mode: SavingSessionsMode;
  configured: boolean;
  alerts_ready: boolean;
  /** Discharge slot borrowed for exports, and the battery level they stop at. */
  export_slot: number;
  export_floor_soc: number;
  /**
   * The battery level an export actually stops at: the saved floor, or the
   * inverter's Minimum SOC where that already stops higher.
   */
  effective_floor_soc: number;
  /** How many discharge slots the inverter has. */
  max_discharge_slots: number;
  checked_at: string | null;
  error: string | null;
  enrolled: boolean | null;
  /** HEM joins newly offered sessions for the account. */
  auto_join: boolean;
  /** Sessions HEM tried to join and could not. It does not retry them. */
  join_failures: SavingSessionJoinFailure[];
  sessions: SavingSession[];
}

export interface SavingSessionJoinFailure {
  id: number;
  start: string;
  end: string;
  error: string;
}

/** A planned Intelligent Octopus Go charge for the car (UTC instants). */
export interface SmartChargeDispatch {
  start: string;
  end: string;
  /** Octopus's dispatch type, e.g. `SMART` or `BOOST`, when given. */
  type: string | null;
  energy_added_kwh: number | null;
  /** Billed at the off-peak rate, so the battery is held during it. */
  smart: boolean;
}

/** Response of `GET /api/octopus/dispatches`. */
export interface SmartChargingResponse {
  ok: boolean;
  /** The user has turned the battery hold on. */
  enabled: boolean;
  configured: boolean;
  checked_at: string | null;
  error: string | null;
  /** Smart-charging cars and chargers found on the account. */
  devices: number;
  /** The battery is being held for a charge right now. */
  holding: boolean;
  /** The inverter isn't taking the hold's pause; HEM retries every 5 minutes (#431). */
  hold_failing: boolean;
  /** A smart charge is running, but a charge slot is charging the battery, so the hold isn't pausing it. */
  hold_charge_slot?: boolean;
  /** How old the dispatch list may be before HEM stops trusting it. */
  stale_after_minutes: number;
  dispatches: SmartChargeDispatch[];
  /** The user has turned the battery top-up during smart charges on (#434). */
  charge_enabled?: boolean;
  /** The top-up is charging the battery now. */
  charging?: boolean;
  charge_state?: 'idle' | 'charging' | 'failing' | 'restoring' | 'standing_aside';
  /** Why the top-up is sitting out the current smart charge. */
  charge_reason?: string | null;
  /** The same, as a sentence for the page. */
  charge_note?: string | null;
  /** 100, or the Charge Cap's level when the cap is on. */
  charge_target_soc?: number;
}

/** One module's battery health summary for one local day (`GET /api/battery-health`, issue #393). */
export interface BatteryHealthDay {
  /** Local date, `YYYY-MM-DD`. */
  day: string;
  /** Module slot (0-based), as in the snapshot's `battery_modules`. */
  module_index: number;
  min_cell_v: number | null;
  max_cell_v: number | null;
  /** Largest max-minus-min cell voltage seen that day, mV. */
  max_spread_mv: number | null;
  /** Largest spread seen while the module was nearly full, mV. */
  full_spread_mv: number | null;
  cycles: number | null;
  max_temp_c: number | null;
  /** BMS-reported calibrated capacity, Ah. */
  capacity_ah: number | null;
  design_capacity_ah: number | null;
  bms_firmware: number | null;
  samples: number;
  /** SOC jumps confirmed that day. */
  soc_jumps: number;
  /** Stuck-SOC episodes confirmed that day. */
  soc_stuck: number;
}

/** A module's near-full cell spread trend (`GET /api/battery-health`, issue #393). */
export interface BatteryHealthTrend {
  module_index: number;
  status: 'ok' | 'widening' | 'high' | 'insufficient';
  /** Median near-full spread over the last 7 days, mV. */
  recent_mv: number | null;
  /** Median near-full spread 31–60 days ago, mV. */
  baseline_mv: number | null;
  /** Near-full days in the last 7. */
  recent_days: number;
  /** Near-full days the last 7 need before the trend counts. */
  recent_min_days: number;
}

export interface BatteryHealth {
  days: BatteryHealthDay[];
  trend: BatteryHealthTrend[];
}
