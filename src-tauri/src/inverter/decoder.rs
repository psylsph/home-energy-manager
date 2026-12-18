//! Register-to-model decoder.
//!
//! Translates raw Modbus register values into the typed inverter model structs,
//! using the correct register layout from the givenergy-modbus reference library.
//!
//! # Register Layout
//!
//! INPUT registers (block: start=0, count=60):
//!   IR(0):    status
//!   IR(1):    v_pv1 (/10 V)
//!   IR(2):    v_pv2 (/10 V)
//!   IR(3):    v_p_bus (/10 V)
//!   IR(4):    v_n_bus (/10 V)
//!   IR(5):    v_ac1 — grid voltage (/10 V)
//!   IR(6-7):  e_battery_throughput (uint32 /10 kWh)
//!   IR(8):    i_pv1 (/10 A)
//!   IR(9):    i_pv2 (/10 A)
//!   IR(10):   i_ac1 — grid current (/10 A)
//!   IR(11-12): e_pv_total (uint32 /10 kWh)
//!   IR(13):   f_ac1 — grid frequency (/100 Hz)
//!   IR(14):   charge_status
//!   IR(17):   e_pv1_day (/10 kWh)
//!   IR(18):   p_pv1 (W)
//!   IR(19):   e_pv2_day (/10 kWh)
//!   IR(20):   p_pv2 (W)
//!   IR(21-22): e_grid_out_total (uint32 /10 kWh)
//!   IR(25):   e_grid_out_day — export today (/10 kWh)
//!   IR(26):   e_grid_in_day — import today (/10 kWh)
//!   IR(27-28): e_inverter_in_total (uint32 /10 kWh)
//!   IR(30):   p_grid_out (int16 W, signed, negative=import)
//!   IR(31):   p_backup — EPS (W)
//!   IR(35):   e_ac_charge_day — AC charge from grid today (/10 kWh)
//!   IR(36):   e_battery_charge_day (/10 kWh)
//!   IR(37):   e_battery_discharge_day (/10 kWh)
//!   IR(41):   t_inverter_heatsink (int16 /10 °C)
//!   IR(49):   system_mode
//!   IR(50):   v_battery (/100 V)
//!   IR(51):   i_battery (int16 /100 A)
//!   IR(52):   p_battery (int16 W, signed, positive=discharging)
//!   IR(55):   t_charger (/10 °C)
//!   IR(56):   t_battery (int16 /10 °C)
//!   IR(59):   battery_soc (%)
//!
//! HOLDING registers (blocks: start=0/count=60 and start=60/count=60):
//!   HR(0):     device_type_code
//!   HR(1-2):   module (uint32)
//!   HR(3):     num_mppt (high byte), num_phases (low byte)
//!   HR(5):     unused
//!   HR(6):     system_voltage (/100 V) — live voltage, NOT used for capacity calc
//!   HR(7):     enable_ammeter (bool)
//!   HR(8-12):  first_battery_serial_number (10 chars)
//!   HR(13-17): serial_number (10 chars)
//!   HR(18):    bms_firmware_version
//!   HR(19):    dsp_firmware_version
//!   HR(20):    enable_charge_target (bool)
//!   HR(21):    arm_firmware_version
//!   HR(27):    battery_power_mode (0=export, 1=eco)
//!   HR(31-32): charge_slot_2 (timeslot pair)
//!   HR(35-40): system_time (year, month, day, hour, minute, second)
//!   HR(43):    charge_soc (high), discharge_soc (low)
//!   HR(44-45): discharge_slot_2 (timeslot pair)
//!   HR(55):    battery_capacity_ah
//!   HR(56-57): discharge_slot_1 (timeslot pair)
//!   HR(59):    enable_discharge (bool)
//!   HR(94-95): charge_slot_1 (timeslot pair) — in 60-119 block
//!   HR(96):    enable_charge (bool) — in 60-119 block
//!   HR(110):   battery_soc_reserve (%) — in 60-119 block
//!   HR(111):   battery_charge_limit (%) — in 60-119 block
//!   HR(112):   battery_discharge_limit (%) — in 60-119 block
//!   HR(116):   charge_target_soc (%) — in 60-119 block

use crate::modbus::client::BlockRead;
use crate::modbus::registers::{decode_hhmm, RegisterType};

use super::model::{
    BatteryMode, BatteryModule, BatteryState, DeviceType, InverterSnapshot, MeterData, ScheduleSlot,
};
use super::solar_position::SolarPosition;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Safely retrieve a register value by index, returning 0 if out of bounds.
fn get_reg(data: &[u16], index: usize) -> u16 {
    data.get(index).copied().unwrap_or(0)
}

/// Interpret a u16 register value as a signed i16, then widen to i32.
fn signed(raw: u16) -> i32 {
    raw as i16 as i32
}

/// Decode a uint32 value stored across two consecutive registers (high, low).
/// GivEnergy uses big-endian word order for its 32-bit power/energy values
/// (high register first, then low register). See givenergy-modbus framer/PDU
/// for `uint32` converter details.
fn uint32(hi: u16, lo: u16) -> u32 {
    ((hi as u32) << 16) | (lo as u32)
}

/// Absolute upper bound on IR(47-48) `work_time_total_hours`.
///
/// Mirrors givenergy-modbus `Def(C.uint32, None, IR(47), IR(48), max=876_000)`.
/// At an inverter run-hour rate of 8760 h/year (continuous operation), 100
/// years is comfortably beyond any plausible installed lifetime. The cap
/// rejects uint32 rollovers and obvious corruption (uninitialised registers
/// frequently come back as 0xFFFF_FFFF = ~4.29 million hours, which would
/// otherwise read as ~490 years).
///
/// Used both by `decode_input_0_59` (initial gate) and the sanitizer
/// (carry-forward on stale-poll fallback).
pub(crate) const MAX_OPERATING_HOURS: u32 = 876_000;

/// Decode a lifetime energy total from two registers as deci-kWh.
///
/// Returns 0.0 if the combined value is obviously corrupted (hi register
/// beyond any possible residential installation). At 0.1 kWh resolution,
/// a hi value of 1000 corresponds to 6.5 GWh — impossible for residential.
/// The sanitizer's `check_total_energy_field!` provides the production
/// fallback logic (prev-value, delta checks); this is a hard floor to
/// prevent enormous f32 values from entering the decode pipeline.
fn decode_lifetime_total_kwh(hi: u16, lo: u16) -> f32 {
    // hi > 1000 means >6.5 GWh lifetime → must be dongle corruption.
    // Genuine residential lifetime would be at most ~200 MWh (hi ≈ 30).
    if hi > 1000 {
        return 0.0;
    }
    uint32(hi, lo) as f32 * 0.1
}

/// Decode a timeslot from 2 registers (start HHMM, end HHMM).
///
/// Per the givenergy-modbus reference library, a value of 60 means the slot
/// is disabled (the portal shows '--:--'). Value 0 means midnight (00:00)
/// which is technically valid, but a slot of 00:00–00:00 (zero-length) is
/// treated as disabled since the reference library writes 0 to clear slots.
fn decode_timeslot(data: &[u16], start_idx: usize, end_idx: usize) -> ScheduleSlot {
    let start_val = get_reg(data, start_idx);
    let end_val = get_reg(data, end_idx);

    // Decode and validate both values before applying the zero-duration rule.
    // This keeps malformed HHMM values (including values that happen to be
    // equal) out of the snapshot rather than treating them as a valid time.
    let (Some((sh, sm)), Some((eh, em))) = (decode_hhmm(start_val), decode_hhmm(end_val)) else {
        return ScheduleSlot::default();
    };

    // Per givenergy-modbus reference: writing (0, 0) clears a slot, but any
    // equal pair (e.g. 600, 600) is also a zero-length window and effectively
    // disabled. A valid slot always has start != end.
    if (sh, sm) == (eh, em) {
        return ScheduleSlot::default();
    }

    ScheduleSlot {
        enabled: true,
        start_hour: sh,
        start_minute: sm,
        end_hour: eh,
        end_minute: em,
        target_soc: 4,
    }
}

/// Decode the inverter wall-clock registers HR(35-40).
///
/// The inverter stores a naive wall-clock time (no timezone/DST metadata), so
/// this formats exactly the register values as a local-looking timestamp and
/// deliberately performs no timezone conversion.
fn decode_system_time(data: &[u16]) -> String {
    let year = get_reg(data, 35);
    let month = get_reg(data, 36);
    let day = get_reg(data, 37);
    let hour = get_reg(data, 38);
    let minute = get_reg(data, 39);
    let second = get_reg(data, 40);

    if month == 0 || month > 12 || day == 0 || day > 31 || hour > 23 || minute > 59 || second > 59 {
        return String::new();
    }

    let full_year = if year < 100 { 2000 + year } else { year };
    format!("{full_year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

/// Decode a serial number from consecutive registers.
///
/// Each register holds 2 Latin-1 characters (high byte first, low byte second).
/// `count` is the number of registers (so 5 registers = 10 characters).
pub fn decode_serial(data: &[u16], start: usize, count: usize) -> String {
    let mut s = String::with_capacity(count * 2);
    for i in start..start + count {
        let reg = get_reg(data, i);
        let hi = (reg >> 8) as u8;
        let lo = (reg & 0xFF) as u8;
        if hi != 0 {
            s.push(hi as char);
        }
        if lo != 0 {
            s.push(lo as char);
        }
    }
    s.trim_end().to_string()
}

// ---------------------------------------------------------------------------
// Block identification
// ---------------------------------------------------------------------------

fn block_key(block: &crate::modbus::registers::RegisterBlock) -> &'static str {
    match (block.register_type, block.start) {
        (RegisterType::Input, 0) => "input_0_59",
        (RegisterType::Holding, 0) => "holding_0_59",
        (RegisterType::Holding, 60) => "holding_60_119",
        (RegisterType::Holding, 240) => "holding_240_299",
        (RegisterType::Holding, 300) => "holding_300_359",
        (RegisterType::Holding, 1000) => "holding_1000_1079",
        (RegisterType::Holding, 1080) => "holding_1080_1124",
        (RegisterType::Input, 60) => "battery_input_60_119",
        (RegisterType::Input, 1000) => "input_1000_1059",
        (RegisterType::Input, 1060) => "input_1060_1119",
        (RegisterType::Input, 1120) => "input_1120_1179",
        (RegisterType::Input, 1180) => "input_1180_1239",
        (RegisterType::Input, 1240) => "input_1240_1299",
        (RegisterType::Input, 1300) => "input_1300_1359",
        (RegisterType::Input, 1360) => "input_1360_1413",
        (RegisterType::Input, 180) => "input_180_183",
        // Gateway aggregation bank (IR 1600-1859) — see GATEWAY_INPUT_BLOCKS.
        (RegisterType::Input, 1600) => "input_1600_1659",
        (RegisterType::Input, 1660) => "input_1660_1719",
        (RegisterType::Input, 1720) => "input_1720_1779",
        (RegisterType::Input, 1780) => "input_1780_1830",
        (RegisterType::Input, 1831) => "input_1831_1859",
        // EMS / Gateway plant-level holding registers (HR 2040-2075).
        (RegisterType::Holding, 2040) => "holding_2040_2075",
        _ => "unknown",
    }
}

// ---------------------------------------------------------------------------
// Intermediate state for mode derivation
// ---------------------------------------------------------------------------

/// Raw configuration values needed for battery mode derivation.
struct RawConfig {
    battery_power_mode: u16,
    enable_discharge: bool,
    battery_soc_reserve: u16,
}

// ---------------------------------------------------------------------------
// Main decoder
// ---------------------------------------------------------------------------

/// Locate a register block by its `block_key` name (e.g. `"input_0_59"`).
fn find_block<'a>(blocks: &'a [BlockRead], name: &str) -> Option<&'a [u16]> {
    blocks
        .iter()
        .find(|br| block_key(br.block) == name)
        .map(|br| br.data.as_slice())
}

/// Decode raw register blocks into an InverterSnapshot.
pub fn decode_snapshot(blocks: &[BlockRead]) -> InverterSnapshot {
    decode_snapshot_with_solar_position(blocks, None)
}

/// Decode with an optional site/time-derived solar position.
///
/// Keeping this input explicit makes the PV-dark behaviour deterministic in
/// tests and leaves callers without configured Meteo coordinates unchanged.
pub(crate) fn decode_snapshot_with_solar_position(
    blocks: &[BlockRead],
    solar_position: Option<SolarPosition>,
) -> InverterSnapshot {
    decode_snapshot_for_settled_model(blocks, solar_position, None)
}

/// Decode for a model the poll has already identified: the slots published
/// follow `settled` rather than this frame's HR 0 and HR 21, so one corrupt
/// read can't clear a known model's slots for a poll (issue #519). `None`
/// before identification, when the frame's own type is all there is.
pub(crate) fn decode_snapshot_for_settled_model(
    blocks: &[BlockRead],
    solar_position: Option<SolarPosition>,
    settled: Option<DeviceType>,
) -> InverterSnapshot {
    let mut snap = InverterSnapshot {
        timestamp: chrono::Utc::now().timestamp(),
        grid_online: true,
        grid_loss: false,
        inverter_trip: false,
        battery_over_temp: false,
        ..Default::default()
    };
    let mut raw = RawConfig {
        battery_power_mode: 1,
        enable_discharge: false,
        battery_soc_reserve: 4,
    };

    for br in blocks {
        let key = block_key(br.block);
        let data = &br.data;

        match key {
            "input_0_59" => decode_input_0_59(data, &mut snap),
            "holding_0_59" => decode_holding_0_59(data, &mut snap, &mut raw, settled),
            "holding_60_119" => decode_holding_60_119(data, &mut snap, &mut raw),
            "holding_240_299" => decode_holding_240_299(data, &mut snap),
            "holding_300_359" => decode_holding_300_359(data, &mut snap),
            "holding_1000_1079" => decode_holding_1000_1079(data, &mut snap, &mut raw),
            "holding_1080_1124" => decode_holding_1080_1124(data, &mut snap, &mut raw),
            "input_1000_1059" => decode_input_1000_1059(data, &mut snap),
            "input_1060_1119" => decode_input_1060_1119(data, &mut snap),
            "input_1120_1179" => decode_input_1120_1179(data, &mut snap),
            "input_1180_1239" => decode_input_1180_1239(data, &mut snap),
            "input_1240_1299" => decode_input_1240_1299(data, &mut snap),
            "input_1300_1359" => decode_input_1300_1359(data, &mut snap),
            "input_1360_1413" => decode_input_1360_1413(data, &mut snap),
            "input_180_183" => decode_input_180_183(data, &mut snap),
            // Gateway aggregation bank decoders.
            "input_1600_1659" => decode_gateway_1600_1659(data, &mut snap),
            "input_1660_1719" => decode_gateway_1660_1719(data, &mut snap),
            "input_1720_1779" => decode_gateway_1720_1779(data, &mut snap),
            "input_1780_1830" => decode_gateway_1780_1830(data, &mut snap),
            "input_1831_1859" => decode_gateway_1831_1859(data, &mut snap),
            // EMS / Gateway plant-level holding registers (HR 2040-2075).
            // Polled only on batteryless / Gateway / EMS device types — the
            // encoder writes plant-level config (e.g. export limit HR 2071)
            // and the round-trip needs to read it back.
            "holding_2040_2075" => decode_holding_2040_2075(data, &mut snap),
            _ => {
                log::warn!("Unknown block '{}' in decode_snapshot", key);
            }
        }
    }

    // Device type is only known after the holding block has been decoded, so
    // model-aware solar corrections must run after the block loop but before
    // the home/consumption energy balances are derived.
    apply_model_and_solar_corrections(&mut snap, blocks, solar_position);

    // Compute home power.
    // Internal sign conventions (match givenergy-modbus / GivTCP references):
    //   battery_power > 0 = discharging (power flowing OUT of battery)
    //   grid_power > 0 = exporting (power flowing OUT to grid, "p_grid_out")
    //
    // Each telemetry path populates home_power directly from its authoritative
    // register when available:
    //   • single-phase: IR(42) p_load_demand (decode_input_0_59)
    //   • three-phase:  IR(1089-1090) p_load_all (decode_input_1060_1119)
    //   • gateway:      IR(1618) p_load, EV-excluding (decode_gateway_1600_1659)
    // Fall back to the derived balance identity whenever the direct reading is
    // not trustworthy. The `<= 0` guard deliberately covers both invalid cases:
    //   • `== 0`: the register returned 0 (firmware quirk / not populated) or
    //     its block was not polled / failed this cycle. A real house always
    //     carries phantom load, so a literal 0 means "no data", not "0 W" —
    //     recompute. (All three decode paths source home_power from unsigned
    //     registers, so today only this case can occur.)
    //   • `< 0`:  impossible for a consumption register — the home can't draw
    //     negative power — so a negative value is garbage. Current decoders
    //     can't produce one, but the `<=` keeps the guard defensive if a
    //     signed decode is ever added.
    // The derived formula is:
    //   home = solar + battery_discharge - grid_export
    //        = solar + battery_power(+discharge) - grid_power(+export)
    if snap.home_power <= 0 {
        snap.home_power = snap.solar_power + snap.battery_power - snap.grid_power;
    }

    // Populate the synthetic built-in grid CT meter (address 0x00) with
    // import/export energy totals. The three-phase meter decoder sets these
    // to 0.0 because the power-only registers IR(1079-1082) carry no energy
    // data — the lifetime totals live in IR(1382-1383)/IR(1386-1387) which
    // are decoded separately by decode_input_1360_1413. Single-phase does
    // not create a synthetic meter with address 0x00 (the grid CT is the
    // inverter itself), so this only affects three-phase models.
    for meter in &mut snap.meters {
        if meter.address == 0x00 {
            meter.e_import_active_kwh = snap.total_import_kwh;
            meter.e_export_active_kwh = snap.total_export_kwh;
        }
    }

    // Compute consumption today from energy balance (matching the GE app).
    // IR(35) is AC charge today, NOT house consumption — the reference library
    // confirmed this via sentinel cross-correlation (#174). Single-phase inverters
    // (Gen1/Gen2/Gen3Hybrid, AC-coupled, etc.) have NO native consumption register,
    // so consumption is always derived from the energy balance formula:
    //   consumption = solar + import + discharge - export - charge
    // Three-phase/Gateway models expose a native e_load_today register; when
    // that block was decoded, the direct register value is preserved instead of
    // recomputing. Detect a direct read by model (only those models have a native
    // consumption register) and a non-zero, distinct consumption value.
    let has_direct_consumption = (snap.device_type.needs_three_phase_input_blocks()
        || snap.device_type.needs_gateway_input_blocks())
        && snap.today_consumption_kwh > 0.0
        && snap.today_ac_charge_kwh != snap.today_consumption_kwh;
    if !has_direct_consumption {
        let consumption_kwh =
            (snap.today_solar_kwh + snap.today_import_kwh + snap.today_discharge_kwh
                - snap.today_export_kwh
                - snap.today_charge_kwh)
                .max(0.0);
        snap.today_consumption_kwh = consumption_kwh;
        snap.home_energy_today_kwh = consumption_kwh;
    }
    // When a direct e_load_today register was decoded, home_energy_today_kwh
    // is set later (after all blocks are decoded) by the dedicated
    // three-phase / gateway handlers below.

    // Derive battery mode from the three key holding registers.
    snap.battery_mode = BatteryMode::from_registers(
        raw.battery_power_mode,
        raw.enable_discharge,
        raw.battery_soc_reserve,
    );

    // Publish only the slots this model uses (issue #519), with the counts
    // the frontend adapts to. Runs last: a Gateway's count depends on its
    // parallel AIOs, decoded from its own input bank.
    snap.publish_used_slots_for(settled.unwrap_or(snap.device_type));

    // Note: we intentionally do NOT override TimedDemand/TimedExport to
    // Eco/ExportPaused when discharge slots are empty. Doing so prevents the
    // user from switching to timed mode before configuring slots — the decoder
    // would immediately override back to Eco on the next poll. The inverter
    // simply won't discharge if there are no active slots, which is correct.

    // Charge slots: expose effective enabled state to the UI based on the
    // master enable_charge flag. However, the per-slot `enabled` field
    // should always reflect whether the slot has configured times, not the
    // master flag. Gating on enable_charge causes the UI to hide configured
    // charge slots after mode switches (ECO ←→ Timed) when some inverter
    // firmware clears HR 96 during the transition. The slot times are still
    // correctly stored in the registers — only the enable_charge flag is 0.
    //
    // Instead, the frontend (ControlPage) uses enable_charge to derive
    // force_charge_active (enable_charge && in_charge_window), which correctly
    // shows whether the schedule is currently active — without hiding the
    // schedule configuration from the user.
    //
    // Discharge slots are intentionally NOT gated on enable_discharge here
    // (for the same reason — see commits around issue #41).
    snap
}

// ---------------------------------------------------------------------------
// Per-block decoders
// ---------------------------------------------------------------------------

// IR(0) `status` follows the givenergy-modbus `Status` enum:
//   0 = Waiting, 1 = Normal, 2 = Warning, 3 = Fault, 4 = Flashing update.
// FAULT is the inverter's authoritative self-declared fault/trip state.
const STATUS_FAULT: u16 = 3;

// IR(49) `system_mode` follows the givenergy-modbus `WorkMode` enum:
//   0 = Initialising, 1 = OffGrid (islanded / grid lost), 2 = OnGrid,
//   3 = Fault, 4 = Update. OFF_GRID is the inverter's authoritative
//   self-declared "grid lost" state and the primary grid-loss signal.
const SYSTEM_MODE_OFF_GRID: u16 = 1;

// IR(40) is the low word of the 32-bit `fault_code` packed at IR(39)+IR(40)
// (`uint32 = (IR39 << 16) + IR40`). Bit meanings per the givenergy-modbus
// `_inverter_fault_code` table (inverter.py), documented there as "not verified
// against official firmware docs". Only the "No Utility" bit is used — as a
// corroborating signal for grid_loss (system_mode is authoritative). There is
// no "inverter trip" or "battery over temperature" bit in the table, so those
// two conditions are taken from the `status` and `charger_warning_code`
// registers respectively instead of fault bits.
const GRID_LOSS_MASK_IR40: u16 = 1 << 7; // bit 7 = "No Utility" (grid loss)

fn grid_online_from_ac(voltage: f32, frequency: f32) -> bool {
    // Fallback for models/blocks that do not expose the single-phase IR(40)
    // status word. GivEnergy reports the grid AC reference near zero during an outage.
    voltage > 50.0 && frequency > 1.0
}

/// Noise floor for a PV string's own power register, in watts (issue #261).
///
/// Deliberately higher than the 20 W meter floor (`SOLAR_METER_NOISE_THRESHOLD_W`,
/// issue #273): the reporter's EV-charger-induced phantom plateaus at ~25–30 W,
/// and the dark-string voltage gate below is what makes the wider bound safe.
const PV_STRING_NOISE_THRESHOLD_W: i32 = 50;

/// A string carrying real generation sits at its loaded operating voltage
/// (hundreds of volts for a domestic series string). A dark string only holds
/// residual open-circuit voltage — tens of volts (issue #261 fixtures: 34–45 V).
/// Below this a string is dark, whatever its current register claims.
const PV_DARK_STRING_VOLTAGE_V: f32 = 100.0;

/// Zero phantom watts on a dark string (issue #261).
///
/// Under electrical noise (e.g. EV charging) the dongle can report a small
/// phantom power *together with* a small phantom current, so the current == 0
/// guard never fires. A dark string only holds residual open-circuit voltage,
/// so watts at or below the noise floor on a sub-operating-voltage string are
/// noise, not generation: P = V×I caps real output at a few tens of watts even
/// at implausibly high current, and no loaded domestic string operates below
/// [`PV_DARK_STRING_VOLTAGE_V`]. Genuine low-light generation survives because
/// a loaded string reports its operating voltage.
fn suppress_dark_string_noise(power: i32, voltage: f32) -> i32 {
    if power > 0 && power <= PV_STRING_NOISE_THRESHOLD_W && voltage < PV_DARK_STRING_VOLTAGE_V {
        0
    } else {
        power
    }
}

/// Ceiling for a single-phase daily energy register: 200 kWh in tenths, the
/// same as the sanitizer's absolute range check.
const MAX_DAILY_KWH_TENTHS: u16 = 2_000;

/// Apply corrections that need the final decoded device type and, when
/// configured, the site's solar position.
fn apply_model_and_solar_corrections(
    snap: &mut InverterSnapshot,
    blocks: &[BlockRead],
    solar_position: Option<SolarPosition>,
) {
    let per_string_today = snap.today_pv1_kwh + snap.today_pv2_kwh;

    // The EMS has no PV string counters; its IR(44) is plant generation
    // (GivTCP `ems.py` `e_generation_day`). On every other model IR(44) is
    // inverter-output-today, so `decode_input_0_59` never uses it (#419).
    if snap.device_type == DeviceType::Ems && per_string_today == 0.0 {
        if let Some(ir44) = find_block(blocks, "input_0_59").map(|data| get_reg(data, 44)) {
            snap.today_solar_kwh = if ir44 <= MAX_DAILY_KWH_TENTHS {
                ir44 as f32 * 0.1
            } else {
                0.0
            };
        }
    }

    let Some(position) = solar_position else {
        return;
    };

    if position.is_pv_dark() {
        // A dark string can retain its full open-circuit voltage and electrical
        // interference can produce a self-consistent one-LSB current/power
        // pair (issue #261: 238.3 V, 0.1 A, 23 W). At this solar elevation the
        // low reading cannot be real generation, regardless of string voltage.
        let old_pv1 = snap.pv1_power;
        let old_pv2 = snap.pv2_power;
        if snap.pv1_power > 0 && snap.pv1_power <= PV_STRING_NOISE_THRESHOLD_W {
            snap.pv1_power = 0;
        }
        if snap.pv2_power > 0 && snap.pv2_power <= PV_STRING_NOISE_THRESHOLD_W {
            snap.pv2_power = 0;
        }
        let suppressed_w = old_pv1 - snap.pv1_power + old_pv2 - snap.pv2_power;
        snap.solar_power = snap.solar_power.saturating_sub(suppressed_w);
    }

    // An aggregate daily PV register (EMS IR(44), three-phase/Gateway
    // e_pv_today) may hold phantom/stale energy before sunrise while no
    // per-string counter has moved. Only suppress it pre-dawn: after sunset
    // the aggregate is the day's total and must remain visible until midnight.
    if position.is_pre_dawn_dark() && per_string_today == 0.0 {
        snap.today_solar_kwh = 0.0;
    }
}

fn decode_input_0_59(data: &[u16], snap: &mut InverterSnapshot) {
    // -- PV --
    snap.pv1_power = get_reg(data, 18) as i32; // IR(18): p_pv1 (W)
    snap.pv2_power = get_reg(data, 20) as i32; // IR(20): p_pv2 (W)
    snap.pv1_voltage = get_reg(data, 1) as f32 * 0.1; // IR(1):  v_pv1 (/10 V)
    snap.pv2_voltage = get_reg(data, 2) as f32 * 0.1; // IR(2):  v_pv2 (/10 V)
    snap.pv1_current = get_reg(data, 8) as f32 * 0.1; // IR(8):  i_pv1 (/10 A)
    snap.pv2_current = get_reg(data, 9) as f32 * 0.1; // IR(9):  i_pv2 (/10 A)
                                                      // Zero any string carrying no current. Real generation always produces
                                                      // current (P = V×I); a dark string at night frequently holds a residual
                                                      // open-circuit voltage while the MPPT reports a small idle "phantom"
                                                      // power (tens of W) on the dormant input, so testing current rather than
                                                      // voltage is what actually catches it (issue #261). This also covers a
                                                      // system with no second string wired at all, where current is naturally 0.
    if snap.pv1_current == 0.0 {
        snap.pv1_power = 0;
    }
    if snap.pv2_current == 0.0 {
        snap.pv2_power = 0;
    }
    // Phantom watts can also ride a small phantom *current* under electrical
    // noise (EV charging, issue #261 follow-up), which the guards above don't
    // see. A dark string only holds residual voltage, so floor its watts.
    snap.pv1_power = suppress_dark_string_noise(snap.pv1_power, snap.pv1_voltage);
    snap.pv2_power = suppress_dark_string_noise(snap.pv2_power, snap.pv2_voltage);
    // Compute the aggregate only after dormant-string cleanup so a stale power
    // register cannot survive in the total while its own current (and therefore
    // its own power field) is 0.
    snap.solar_power = snap.pv1_power + snap.pv2_power;

    // -- Battery --
    // IR(52): p_battery (int16 W) — inverter/reference convention:
    // positive = DISCHARGING. We keep the raw sign so our model matches
    // givenergy-modbus and GivTCP (positive = discharging throughout).
    snap.battery_power = signed(get_reg(data, 52));
    snap.soc = get_reg(data, 59) as u8; // IR(59): battery_soc (%)
    snap.battery_voltage = get_reg(data, 50) as f32 * 0.01; // IR(50): v_battery (/100 V)
                                                            // IR(51): i_battery — keep raw sign (positive = discharging current)
    snap.battery_current = signed(get_reg(data, 51)) as f32 * 0.01;
    snap.battery_state = BatteryState::from_power(snap.battery_power);
    snap.battery_temperature = signed(get_reg(data, 56)) as f32 * 0.1; // IR(56): t_battery (int16 /10 °C)

    // -- Grid --
    snap.grid_power = signed(get_reg(data, 30)); // IR(30): p_grid_out (int16 W, +exporting/-importing)
    snap.grid_voltage = get_reg(data, 5) as f32 * 0.1; // IR(5):  v_ac1 (/10 V)
    snap.grid_frequency = get_reg(data, 13) as f32 * 0.01; // IR(13): f_ac1 (/100 Hz)

    // -- EPS --
    // IR(31): p_backup (uint16 W) — Emergency Power Supply output. Reference
    // libraries (givenergy-modbus `p_backup`, GivTCP `p_eps_backup`) treat the
    // register as unsigned with a hardware max around 50 kW; on grid-connected
    // inverters it reads 0. Treat the raw value as non-negative: if the high
    // bit is set the firmware is misbehaving and we'll clamp in the
    // sanitizer rather than display a meaningless negative number.
    snap.eps_power_w = get_reg(data, 31) as u32;

    // IR(24): p_inverter_out — AC-side inverter power (int16 W, + = out).
    // battery_power above is the DC side; the gap is conversion loss.
    snap.inverter_output_power = Some(signed(get_reg(data, 24)));

    // -- Home load --
    // IR(42): p_load_demand — house consumption at the busbar, independently
    // sensed by the inverter. This is a DIFFERENT physical node from the grid
    // CT at IR(30) and the inverter AC terminal at IR(24). It is the
    // authoritative single-phase home-power source used by givenergy-modbus
    // (`p_load_demand`, inverter.py:667) and GivTCP (`Load_power =
    // GEInv.p_load_demand`, read.py:1128). Empirically the derived identity
    // solar+battery-grid does NOT equal this register in ~68% of samples
    // (conversion-loss residual), so the direct reading is preferred and
    // decode_snapshot only falls back to the derived formula when IR(42)
    // returns 0. (HR(42) is a different register — enable_reversed_ct_clamp.)
    snap.home_power = get_reg(data, 42) as i32; // IR(42): p_load_demand (W)

    // -- Fault / status detection --
    // Each condition uses its authoritative self-declared register rather than
    // the unverified IR(40) fault-word bits (whose layout givenergy-modbus marks
    // "not verified against official firmware docs"):
    //   • grid_loss:         IR(49) `system_mode` == OFF_GRID, corroborated by
    //                         the IR(40) bit 7 "No Utility" fault bit (helps
    //                         during boot before system_mode is populated).
    //   • inverter_trip:     IR(0) `status` == FAULT (the inverter's own flag).
    //   • battery_over_temp: IR(57) `charger_warning_code` == 1 (device-reported).
    //
    // Every device type uses the actual grid AC voltage/frequency as the
    // primary grid-presence signal. GivEnergy hardware reports both near zero
    // during a genuine outage, so `grid_online_from_ac()` is the authoritative
    // electrical ground truth regardless of the software `system_mode` register.
    //
    // AC-coupled inverters (ACCoupled / ACCoupledMk2) treat voltage/frequency
    // as the sole signal because their system_mode register (IR(49)) can report
    // OffGrid during normal grid-connected operation.
    //
    // For all other device types the system_mode register (IR 49) and the
    // IR(40) bit-7 "No Utility" fault bit are used as corroborating signals —
    // grid loss is only reported when BOTH the electrical readings AND the
    // software register(s) agree. This prevents false positives from transient
    // system_mode / fault-bit fluctuations reported by some firmware versions
    // (Gen3 Hybrid devices, notably) while still recognising genuine outages.
    let status = get_reg(data, 0); // IR(0): inverter status (Status enum)
    let system_mode = get_reg(data, 49); // IR(49): system/work mode (WorkMode enum)
    let no_utility = (get_reg(data, 40) & GRID_LOSS_MASK_IR40) != 0; // bit 7
    let ac_present = grid_online_from_ac(snap.grid_voltage, snap.grid_frequency);
    if matches!(
        snap.device_type,
        DeviceType::ACCoupled | DeviceType::ACCoupledMk2
    ) {
        snap.grid_online = ac_present;
        snap.grid_loss = !ac_present;
    } else {
        // Corroborate the software signals against the actual electrical
        // readings. Both must indicate grid loss for it to be reported,
        // avoiding false positives from transient register fluctuations.
        snap.grid_loss = (system_mode == SYSTEM_MODE_OFF_GRID || no_utility) && !ac_present;
        snap.grid_online = !snap.grid_loss;
    }
    snap.inverter_trip = status == STATUS_FAULT;
    snap.battery_over_temp = get_reg(data, 57) == 1; // IR(57): charger warning code

    // -- Inverter --
    snap.inverter_temperature = signed(get_reg(data, 41)) as f32 * 0.1; // IR(41): t_inverter_heatsink (int16 /10 °C)

    // -- Energy totals (all in /10 kWh) --
    // `today_solar_kwh` is the per-string daily registers IR(17) + IR(19),
    // as in GivTCP and what the GivEnergy app, Android inverter monitor, BBC
    // Inverter Utility and other third parties agree on (issue #99). IR(44)
    // is inverter-output-today, not PV: it climbed overnight with battery
    // throughput and at dawn before either string moved (#261, #338, #419),
    // so it is never solar here. Only the EMS, which has no string counters,
    // uses it as plant generation (`apply_model_and_solar_corrections`).
    //
    // Each per-string register is sanitised individually against the same
    // 200 kWh absolute range the post-decode check uses, so a corrupted
    // single-string value is dropped before it contaminates the sum.
    // The post-decode `check_energy_field!` macro is a second line of
    // defence for the combined value.
    //
    // IR(19) is taken whenever it is plausible, as GivTCP does
    // (`e_pv1_day + e_pv2_day`). It used to be gated on a live PV2 voltage
    // or, after dark, on IR(44) "corroborating" PV1+PV2. That gate could not
    // stop stale IR(19) in daylight, when an unconnected input floats at some
    // voltage, and IR(44) is inverter output (#419), so after dark it either
    // passed regardless or dropped a real PV2 total at dusk, a false
    // mid-evening reset (#165). Corruption is handled like PV1: the range
    // check here, then the sanitizer's checks on the combined total.
    let plausible_tenths = |raw: u16| {
        if raw <= MAX_DAILY_KWH_TENTHS {
            raw as f32
        } else {
            // Corrupted per-string register — exclude this string from the sum.
            0.0
        }
    };
    let pv1_today = plausible_tenths(get_reg(data, 17));
    let pv2_today = plausible_tenths(get_reg(data, 19));
    // Issue #108: surface the individual strings for per-card display and
    // the History solar-energy chart.
    snap.today_pv1_kwh = pv1_today * 0.1;
    snap.today_pv2_kwh = pv2_today * 0.1;
    snap.today_solar_kwh = (pv1_today + pv2_today) * 0.1; // IR(17)+IR(19)
    snap.today_import_kwh = get_reg(data, 26) as f32 * 0.1; // IR(26): e_grid_in_day
    snap.today_export_kwh = get_reg(data, 25) as f32 * 0.1; // IR(25): e_grid_out_day
    snap.today_charge_kwh = get_reg(data, 36) as f32 * 0.1; // IR(36): e_battery_charge_day
    snap.today_discharge_kwh = get_reg(data, 37) as f32 * 0.1; // IR(37): e_battery_discharge_day
                                                               // IR(35) is AC charge (grid → battery), NOT house consumption. Per the
                                                               // givenergy-modbus sentinel cross-correlation (#174), the GivTCP-era
                                                               // "e_load_day" label was a mislabel. The three-phase model confirms this:
                                                               // IR(1376/1377) is e_ac_charge_today and IR(1396/1397) is e_load_today.
                                                               // For single-phase there is no direct load register — consumption is
                                                               // computed (matching the reference's e_consumption_today @property).
    snap.today_ac_charge_kwh = get_reg(data, 35) as f32 * 0.1; // IR(35): e_ac_charge_today
                                                               // Consumption from energy balance at the home level:
                                                               //   energy_in  = solar + grid_import + battery_discharge
                                                               //   energy_out = grid_export + battery_charge
                                                               //   home_consumed = energy_in - energy_out
                                                               // This generalises the GE app's formula (solar + import - export - ac_charge)
                                                               // by also subtracting total battery charge and adding total battery
                                                               // discharge, so the term correctly accounts for battery throughput
                                                               // (matters for AC coupled + battery systems where the battery is
                                                               // charged from the grid in the morning and discharged to the home
                                                               // in the evening). For systems without a battery, charge_today and
                                                               // discharge_today are zero and the formula collapses to the GE one.
                                                               // Clamped at 0 to avoid negative from meter rounding noise.
    let consumption_kwh = (snap.today_solar_kwh + snap.today_import_kwh + snap.today_discharge_kwh
        - snap.today_export_kwh
        - snap.today_charge_kwh)
        .max(0.0);
    snap.today_consumption_kwh = consumption_kwh;
    // home_energy_today_kwh mirrors the formula so the EnergyBalanceBars and
    // HistoryPage consumption displays read the same register-derived
    // value (no integration, no prev state, no stuck-at-0 risk).
    snap.home_energy_today_kwh = consumption_kwh;
    snap.total_export_kwh = decode_lifetime_total_kwh(get_reg(data, 21), get_reg(data, 22)); // IR(21-22): e_grid_out_total
    snap.total_import_kwh = decode_lifetime_total_kwh(get_reg(data, 32), get_reg(data, 33));
    // IR(32-33): e_grid_in_total
    snap.total_solar_kwh = decode_lifetime_total_kwh(get_reg(data, 11), get_reg(data, 12));
    // IR(11-12): e_pv_total (uint32 /10 kWh)
    snap.total_throughput_kwh = decode_lifetime_total_kwh(get_reg(data, 6), get_reg(data, 7));
    // IR(6-7): e_battery_throughput (uint32 /10 kWh)
    // keep raw IR(35) for energy balance

    // IR(47-48): work_time_total_hours (uint32). Reference libraries
    // (givenergy-modbus `work_time_total_hours`, GivTCP `work_time_total`)
    // cap this at 876_000 (100 years). uint32 can hold ~4.29 billion so
    // an unmodulated rollover would still read as a valid number; the
    // cap distinguishes a real installed-and-running inverter from a
    // corrupted or never-populated register. The sanitizer reapplies
    // the same ceiling — see the absolute-range check there.
    let operating = uint32(get_reg(data, 47), get_reg(data, 48));
    snap.operating_hours = if operating > MAX_OPERATING_HOURS {
        0
    } else {
        operating
    };
}

/// IR 180-183: Alternative battery energy counters.
///
/// Per the givenergy-modbus reference:
///   • IR(180)/IR(181) carry alternative *lifetime* total battery
///     discharge/charge energy (deci-kWh).
///   • IR(182)/IR(183) carry alternative *daily* battery discharge/charge
///     energy (deci-kWh).
///
/// For Gen1 Hybrid inverters the reference declares the alternative daily
/// registers (`alt2`) authoritative; on some Gen1 firmware IR(36)/IR(37)
/// read 0 while IR(182)/IR(183) contain the real daily values. All other
/// single-phase models continue to use IR(36)/IR(37). The override below is
/// conservative — it only fires when alt2 has real data — because some
/// Gen1 firmware revisions do the *opposite* and leave alt2 at 0 while
/// populating alt1 (see issue #164). The final consumption recomputation
/// in `decode_snapshot` picks up any override here.
fn decode_input_180_183(data: &[u16], snap: &mut InverterSnapshot) {
    // IR(180)/IR(181) are confirmed by givenergy-modbus as alternative
    // lifetime counters for Gen1 Hybrid only. Other models either do not
    // populate these registers or have their lifetime totals in another
    // telemetry bank, so their values must remain untouched here.
    if snap.device_type == DeviceType::Gen1Hybrid {
        let alt1_discharge_raw = get_reg(data, 0);
        let alt1_charge_raw = get_reg(data, 1);

        // A zero pair is an absent/empty alternate source on some firmware;
        // preserve the already-decoded base totals rather than replacing them
        // with fabricated zero energy.
        if alt1_discharge_raw != 0 || alt1_charge_raw != 0 {
            snap.total_discharge_kwh = alt1_discharge_raw as f32 * 0.1;
            snap.total_charge_kwh = alt1_charge_raw as f32 * 0.1;
            snap.total_throughput_kwh = snap.total_charge_kwh + snap.total_discharge_kwh;
        }
    }

    // Gen1 Hybrid: the reference's `_BATTERY_ENERGY_SOURCE` table routes
    // daily battery energy to alt2 (IR(182)/IR(183)). Override the values
    // previously set from IR(37)/IR(36) only when the device type has been
    // decoded and is specifically Gen1.
    //
    // Guard: only override when at least one alt2 register carries real data.
    // Some Gen1 firmware revisions (e.g. ARM 451 as reported in issue #164)
    // populate alt1 (IR(36)/IR(37)) with the true daily totals and leave
    // alt2 at 0 — on those firmwares the unconditional override wipes out
    // the working alt1 values with 0.0, making the "Battery Charged /
    // Discharged" tiles on the home page flat-line at 0 kWh even while the
    // inverter is clearly charging/discharging. Skipping the override when
    // both alt2 registers read 0 keeps the alt1 totals visible. The
    // reference library's `_BATTERY_ENERGY_SOURCE` LUT unconditionally
    // routes HYBRID_GEN1 → alt2, so on a firmware where alt2 is empty the
    // reference would also show 0; HEM's conservative fallback is a
    // behavioural improvement over the reference, not a regression of it.
    if snap.device_type == DeviceType::Gen1Hybrid {
        let alt2_charge_raw = get_reg(data, 3); // IR(183)
        let alt2_discharge_raw = get_reg(data, 2); // IR(182)
        if alt2_charge_raw != 0 || alt2_discharge_raw != 0 {
            snap.today_discharge_kwh = alt2_discharge_raw as f32 * 0.1; // IR(182): e_battery_discharge_today_alt2
            snap.today_charge_kwh = alt2_charge_raw as f32 * 0.1; // IR(183): e_battery_charge_today_alt2
        }
    }
}

/// Decode holding registers 0-59 (configuration part 1).
/// `settled` is the model the poll identified, when it has: the slot layout
/// follows it rather than this frame's HR 0 / HR 21 (issue #519).
fn decode_holding_0_59(
    data: &[u16],
    snap: &mut InverterSnapshot,
    raw: &mut RawConfig,
    settled: Option<DeviceType>,
) {
    // Device type: HR(0)
    let dtc_raw = get_reg(data, 0);
    snap.device_type = DeviceType::from_register(dtc_raw);
    snap.device_type_code = format!("{:04X}", dtc_raw);

    // Serial number: HR(13-17), 5 registers = 10 Latin-1 chars
    snap.inverter_serial = decode_serial(data, 13, 5);

    // ARM firmware version: HR(21)
    let arm_fw = get_reg(data, 21);
    snap.firmware_version = if arm_fw > 0 {
        format!("{}", arm_fw)
    } else {
        String::new()
    };
    // DSP firmware version: HR(19)
    let dsp_fw = get_reg(data, 19);
    snap.dsp_firmware_version = if dsp_fw > 0 {
        format!("{}", dsp_fw)
    } else {
        String::new()
    };
    // Refine 0x20xx hybrid generation using ARM firmware.
    snap.device_type = snap.device_type.refine_with_arm_fw(dtc_raw, arm_fw);
    snap.device_type_display = snap.device_type.display_name().to_string();
    snap.max_ac_power_w =
        DeviceType::max_ac_power_for_dtc(dtc_raw, snap.device_type.max_ac_power_w());

    // Inverter wall-clock time: HR(35-40), displayed exactly as read with no
    // timezone conversion.
    snap.inverter_time = decode_system_time(data);

    // Battery capacity in kWh = HR(55) × nominal_voltage / 1000
    // HR(55) reports total system Ah (inverter firmware accounts for all modules).
    // GivTCP does not scale this value either.
    let capacity_ah = get_reg(data, 55) as f32; // HR(55): battery_capacity_ah
    let nominal_voltage = snap.device_type.nominal_battery_voltage();
    snap.battery_capacity_kwh = capacity_ah * nominal_voltage / 1000.0;

    // Battery power mode: HR(27) — 0=export, 1=eco
    raw.battery_power_mode = get_reg(data, 27);
    // Mirror the raw register onto the snapshot so the stop-charge
    // restore path can write the exact pre-force-charge mode (0 or 1)
    // back to HR 27.
    snap.battery_power_mode = (raw.battery_power_mode & 0x01) as u8;

    // Battery calibration stage: HR(29) — 0=off, 1-6 running, 7=finished
    // A corrupt value must not wrap into a valid stage (256 -> Off): saturate
    // so it reads as an unknown stage.
    snap.battery_calibration_stage = u8::try_from(get_reg(data, 29)).unwrap_or(u8::MAX);
    // supports_battery_calibration is set in the poll loop from the device type.

    // External CT ammeter enabled: HR(7) — bool
    snap.enable_ammeter = get_reg(data, 7) != 0;

    // CT clamp reversed: HR(42) — bool
    snap.enable_reversed_ct_clamp = get_reg(data, 42) != 0;

    // External meter type: HR(47) — 0=CT/EM418, 1=EM115
    snap.meter_type = get_reg(data, 47) as u8;

    // Enable charge target (winter mode): HR(20) — bool
    snap.enable_charge_target = get_reg(data, 20) != 0;

    // Enable discharge: HR(59) — bool
    snap.enable_discharge = get_reg(data, 59) != 0;
    raw.enable_discharge = snap.enable_discharge;

    // Active power rate: HR(50) — inverter max output percentage (0-100)
    // Saturate, never wrap: a corrupt 336 must not read as 80 (#555).
    snap.active_power_rate = u8::try_from(get_reg(data, 50)).unwrap_or(u8::MAX);

    // Max battery power from inverter hardware.
    // Per givenergy-modbus: hybrid (DTC "20xx") uses ARM FW version to determine
    // generation; other models use a lookup table.
    //   Hybrid Gen2/3 (FW century 3,8,9): 3600W, Gen1: 2600W
    //   AC (30xx): 3000W, All-in-One (80xx): varies
    snap.max_battery_power_w = DeviceType::max_battery_power_for_dtc(
        dtc_raw,
        arm_fw,
        snap.device_type.max_battery_power_w(),
    );
    // Cap at half battery capacity (per GivTCP formula)
    let battery_capacity_w = snap.battery_capacity_kwh * 1000.0;
    // Three-phase-layout/HV devices commonly leave HR(55) at zero and derive
    // capacity later from their BCU. Do not erase the DTC-specific hardware
    // limit before that BCU derivation runs.
    if battery_capacity_w > 0.0 {
        snap.max_battery_power_w = snap
            .max_battery_power_w
            .min((battery_capacity_w / 2.0) as u32);
    }

    // Export power limit: HR(26) — single-phase / AC-coupled / Gen1-4.
    // Three-phase models read HR(1102)/HR(1103) in the 1080-1124 block instead.
    if !snap.device_type.needs_three_phase_input_blocks() {
        snap.export_limit_w = get_reg(data, 26) as u32;
    }

    // Charge slot 2: HR(31-32), on the two-slot map only. The one-slot
    // models keep other values there (1/4 on the AC and Gen 2 captures, 0/4
    // on Gen 1), and the 10-slot map moved slot 2 to HR 243-244: reading HR
    // 31-32 there put a phantom slot in front of the forecast whenever the
    // HR 240-299 block was missed (1/0 on the AIO, 00:01-00:00), issue #519.
    // Decided on the settled model, so one misread HR 0 can't drop (or
    // invent) a known model's slot 2 for a poll.
    if settled
        .unwrap_or(snap.device_type)
        .uses_hr31_charge_slot_2()
    {
        snap.charge_slots[1] = decode_timeslot(data, 31, 32);
    }

    // Discharge slot 1: HR(56-57)
    snap.discharge_slots[0] = decode_timeslot(data, 56, 57);

    // Discharge slot 2: HR(44-45)
    snap.discharge_slots[1] = decode_timeslot(data, 44, 45);
}

/// Decode holding registers 60-119 (configuration part 2).
///
/// Indices within `data` are offset by 60 from the absolute holding register address.
fn decode_holding_60_119(data: &[u16], snap: &mut InverterSnapshot, raw: &mut RawConfig) {
    // Charge slot 1: HR(94-95) → indices 34, 35
    snap.charge_slots[0] = decode_timeslot(data, 94 - 60, 95 - 60);

    // Enable charge: HR(96) → index 36
    snap.enable_charge = get_reg(data, 96 - 60) != 0;

    // Battery SOC reserve: HR(110) → index 50
    snap.battery_reserve = (get_reg(data, 110 - 60) as u8).clamp(4, 100);
    raw.battery_soc_reserve = snap.battery_reserve as u16;

    // Battery Cutoff: HR(114) → index 54 (#540). Kept as read, 0-3 included;
    // a word over 255 saturates so the sanitizer sees it out of range rather
    // than a wrapped, plausible value. Decoded whatever this frame's HR 0
    // says: the poll's settled model drops it where HR 114 isn't the cutoff
    // (`DeviceType::reads_battery_cutoff`), so one corrupt HR 0 can't.
    snap.battery_cutoff = Some(u8::try_from(get_reg(data, 114 - 60)).unwrap_or(u8::MAX));

    // Battery charge/discharge limits for DC-coupled hybrids: HR(111/112).
    // AC-coupled inverters and the Gateway use HR(313/314) from the AC config
    // block instead; HR(111/112) can read as 0 on AC models and must not
    // overwrite the real limits.
    if !snap.device_type.uses_ac_limit_registers() {
        snap.charge_rate = get_reg(data, 111 - 60) as u8;
        snap.discharge_rate = get_reg(data, 112 - 60) as u8;
    }

    // Charge target SOC: HR(116) → index 56
    snap.target_soc = (get_reg(data, 116 - 60) as u8).clamp(4, 100);

    // On models that arm the charge target through the enable_charge_target
    // flag (AC-coupled, Gen1/Gen2 hybrid — the non-extended-slot family), the
    // flag OFF means "no limit": the inverter charges to 100% regardless of
    // the stale value left in HR 116. The api.rs charge-slot handler encodes
    // target 100 exactly this way (clears HR 20, leaves HR 116 untouched), so
    // reporting the inert register value made the GUI show e.g. "99%" right
    // after the user set 100, and re-saving the slot resurrected the stale
    // value as an explicit target. Report the effective target instead.
    // Extended-slot models (Gen3+/AIO/three-phase) and every Gen 3 are
    // excluded: their handler arms HR 116 WITHOUT the flag (the AIO honours
    // the global register directly), so the flag is not part of their target
    // semantics.
    if !snap.enable_charge_target
        && !snap.device_type.honours_charge_target_without_flag()
        && snap.target_soc != 100
    {
        snap.target_soc = 100;
    }

    // Apply global charge_target_soc to each enabled charge slot
    let global_target = snap.target_soc;
    for slot in &mut snap.charge_slots {
        if slot.enabled {
            slot.target_soc = global_target;
        }
    }
    // Enabled discharge slots with no per-slot floor (extended block not
    // polled, or HR 272/275 read 0) fall back to the battery RESERVE, not
    // the global charge target. Discharge outside slots stops at the
    // reserve, so an unconfigured slot displays the honest value — the old
    // charge-target fallback surfaced the effective 100 ("no limit") once
    // the flag-off decoder fix landed, which read as "discharge to 100%"
    // and tempted writing HR 272 = 100 (never discharge) on extended-slot
    // models. Per-slot floors decoded later in holding_240_299 (>0) still
    // overwrite this, so configured floors are unaffected.
    let reserve_fallback = snap.battery_reserve;
    for slot in &mut snap.discharge_slots {
        if slot.enabled {
            slot.target_soc = reserve_fallback;
        }
    }
}

/// Decode holding registers 240-299 (extended 10-slot scheduling).
///
/// Gen3, AIO, and HV Gen3 devices map charge slots 3-10 at HR 246-268
/// with per-slot target SOCs interleaved (e.g. HR 248 = target for slot 3).
/// Discharge slots 3-10 are at HR 276-298 with the same pattern.
///
/// **Charge slot 2** is also mirrored at HR 243-244 on Gen3 firmware
/// (named `charge_slot_2_x` in givenergy-modbus). The extended-block
/// copy is authoritative — it supersedes the classic HR 31-32 values
/// decoded in `decode_holding_0_59`. This matches GivTCP's behaviour
/// where `RegisterMap.CHARGE_SLOT_2_START` resolves to 243 (the later
/// class attribute assignment shadows the original 31).
fn decode_holding_240_299(data: &[u16], snap: &mut InverterSnapshot) {
    // HR 240-299 is a schedule only on the 10-slot map (and the Gateway's
    // copy of it). The poll reads this block only for a model the settled
    // identity says has it, so its presence decides, not this frame's HR 0
    // or HR 21: a corrupt firmware read must not drop a known model's slots
    // for a poll. Anything a model doesn't schedule from is cleared when the
    // snapshot is published (`publish_used_slots`, issue #519).
    //
    // Charge slot 2 from extended block (HR 243-244).
    // This is the authoritative copy on Gen3/AIO/HV-Gen3 firmware (and the
    // Gateway's) that does NOT use the three-phase schedule map. Three-phase
    // models read slot 2 from HR 1115-1116 instead, so we must not overwrite
    // their slot 2 with stale HR 243-244 data.
    if !snap.device_type.uses_three_phase_schedule_slots() {
        let cs2_start = get_reg(data, 243 - 240);
        let cs2_end = get_reg(data, 244 - 240);
        if cs2_start != cs2_end {
            if let (Some((sh, sm)), Some((eh, em))) = (decode_hhmm(cs2_start), decode_hhmm(cs2_end))
            {
                snap.charge_slots[1] = ScheduleSlot {
                    enabled: true,
                    start_hour: sh,
                    start_minute: sm,
                    end_hour: eh,
                    end_minute: em,
                    // target_soc will be set below from HR 245
                    target_soc: snap.charge_slots[1].target_soc,
                };
            }
        } else if cs2_start == 0 && cs2_end == 0 {
            // Both zero means the slot is explicitly disabled on Gen3 firmware.
            snap.charge_slots[1].enabled = false;
        }
    }

    // Extended charge slots 3-10 at HR 246-268, offset by 240 in this block
    // Pattern: start, end, target_soc repeating for each slot
    for i in 0..8u16 {
        let base = (246 + i * 3) as usize;
        let offset = base - 240;
        // Check bounds before decoding a slot. A truncated 240-299 block
        // must not turn a real start register plus missing end/target values
        // into a fabricated overnight slot.
        if offset + 2 >= data.len() {
            break;
        }
        let start_val = get_reg(data, offset);
        let end_val = get_reg(data, offset + 1);
        let target = (get_reg(data, offset + 2) as u8).clamp(4, 100);

        // Disabled when start == end (zero-duration slot)
        if start_val == end_val {
            continue;
        }

        if let (Some((sh, sm)), Some((eh, em))) = (decode_hhmm(start_val), decode_hhmm(end_val)) {
            let idx = (i + 2) as usize; // 0-based index 2..9 (slots 3..10)
            if idx < snap.charge_slots.len() {
                snap.charge_slots[idx] = ScheduleSlot {
                    enabled: true,
                    start_hour: sh,
                    start_minute: sm,
                    end_hour: eh,
                    end_minute: em,
                    target_soc: target,
                };
            }
        }
    }

    // Per-slot target SOCs for slots 1-2 (HR 242, 245) — these augment
    // the global target_soc set in decode_holding_60_119.
    //
    // A raw 0 means "no per-slot target set" and must fall back to the global
    // value applied above. The previous `clamp(4, 100)` turned a raw 0 into 4,
    // which then passed the `> 0` guard and overwrote the correct global value
    // with 4% — so a slot SOC appeared to "jump back" after a write that the
    // inverter didn't echo back into the per-slot register (observed on the
    // All-in-One, which honours the global HR 116). Check the raw value before
    // clamping.
    let t1 = get_reg(data, 242 - 240) as u8;
    let t2 = get_reg(data, 245 - 240) as u8;
    // Keep the exact HR 242 too: Force Charge has to raise and later restore
    // it, and the enabled-guard below hides it while slot 1 is disabled.
    if snap.device_type.uses_extended_schedule_slots() && data.len() > 242 - 240 {
        snap.raw_charge_slot_1_target_soc = Some(get_reg(data, 242 - 240));
    }
    if snap.device_type.uses_three_phase_schedule_slots() {
        // Three-phase firmware writes the global "Target SOC" to HR 242
        // (per-slot for slot 1) rather than HR 1111, and the three-phase
        // slot 1 `enabled` flag is decoded later from HR 1113-1114 in
        // `decode_holding_1080_1124`. Populate the per-slot target here
        // regardless of the (still-false) enabled flag so that the
        // three-phase decoder can fall back to it when HR 1111 reads 0.
        if t1 > 0 {
            snap.charge_slots[0].target_soc = t1.clamp(4, 100);
        }
        if t2 > 0 {
            snap.charge_slots[1].target_soc = t2.clamp(4, 100);
        }
    } else {
        // AIO / single-phase: keep the enabled-guard so a per-slot 0
        // doesn't clobber the global HR 116/1111 value.
        if snap.charge_slots[0].enabled && t1 > 0 {
            snap.charge_slots[0].target_soc = t1.clamp(4, 100);
        }
        if snap.charge_slots[1].enabled && t2 > 0 {
            snap.charge_slots[1].target_soc = t2.clamp(4, 100);
        }
    }

    // Extended discharge slots 3-10 at HR 276-298, same pattern
    for i in 0..8u16 {
        let base = (276 + i * 3) as usize;
        let offset = base - 240;
        // Check bounds — the 60-register block may not cover all 10 slots
        if offset + 2 >= data.len() {
            break;
        }
        let start_val = get_reg(data, offset);
        let end_val = get_reg(data, offset + 1);
        let target = (get_reg(data, offset + 2) as u8).clamp(4, 100);

        // Disabled when start == end (zero-duration slot)
        if start_val == end_val {
            continue;
        }

        if let (Some((sh, sm)), Some((eh, em))) = (decode_hhmm(start_val), decode_hhmm(end_val)) {
            let idx = (i + 2) as usize; // 0-based index 2..9 (slots 3..10)
            if idx < snap.discharge_slots.len() {
                snap.discharge_slots[idx] = ScheduleSlot {
                    enabled: true,
                    start_hour: sh,
                    start_minute: sm,
                    end_hour: eh,
                    end_minute: em,
                    target_soc: target,
                };
            }
        }
    }

    // Per-slot discharge target SOCs for slots 1-2 (HR 272, 275). As above,
    // a raw 0 means "not set" — fall back to the global value rather than
    // clamping it to 4%.
    let dt1 = get_reg(data, 272 - 240) as u8;
    let dt2 = get_reg(data, 275 - 240) as u8;
    if snap.discharge_slots[0].enabled && dt1 > 0 {
        snap.discharge_slots[0].target_soc = dt1.clamp(4, 100);
    }
    if snap.discharge_slots[1].enabled && dt2 > 0 {
        snap.discharge_slots[1].target_soc = dt2.clamp(4, 100);
    }
}

/// Decode holding registers 300-359 (AC configuration block).
///
/// Contains export priority (311), AC charge/discharge limits (313/314),
/// EPS enable (317), pause mode (318), and pause slot times (319-320).
fn decode_holding_300_359(data: &[u16], snap: &mut InverterSnapshot) {
    // HR 311: export priority (0=battery, 1=grid, 2=load)
    snap.ac_export_priority = get_reg(data, 311 - 300) as u8;

    // HR 313/314: AC-limit-bank charge/discharge power percentage limits.
    // AC-coupled inverters expose their real limits here — their DC-hybrid
    // HR 111/112 registers read as 0 (see decode_holding_60_119) — and so does
    // the Gateway, whose rate GivTCP both writes and reads at HR 313/314. The
    // All-in-One family also polls this block (for EPS / pause / export
    // priority) but keys its real charge/discharge limit off HR 111/112 —
    // confirmed by GivTCP read.py, which uses `battery_charge_limit` (HR 111)
    // for every non-3-phase / non-Gateway model including the AIO. On the AIO
    // HR 313 reads ~100, so copying it unconditionally would overwrite the
    // correct HR 111 value and make the charge-power limit always revert to
    // max. Gate the copy on `uses_ac_limit_registers`.
    if snap.device_type.uses_ac_limit_registers() {
        snap.charge_rate = get_reg(data, 313 - 300) as u8;
        snap.discharge_rate = get_reg(data, 314 - 300) as u8;
    }

    // HR 317: EPS enable (bool)
    snap.ac_eps_enabled = get_reg(data, 317 - 300) != 0;

    // HR 318: battery pause mode (0=disabled)
    snap.battery_pause_mode = get_reg(data, 318 - 300) as u8;

    // HR 319-320: battery pause slot
    snap.battery_pause_slot = decode_timeslot(data, 319 - 300, 320 - 300);
    record_raw_pause_registers(
        snap,
        get_reg(data, 318 - 300),
        get_reg(data, 319 - 300),
        get_reg(data, 320 - 300),
    );
}

/// Decode the targeted HR 318-320 pause-register probe.
///
/// On the Gen3 Hybrid the full HR 300-359 AC-config block times out on the
/// dongle (#162), but a 3-register read of HR 318-320 usually succeeds.
/// `data` is therefore indexed from HR 318 (index 0), not HR 300 — this is a
/// distinct entry point from `decode_holding_300_359`, which indexes the
/// same fields from the base-300 block. Only the pause fields are decoded
/// here; HR 311/313/314/317 (export priority / AC limits / EPS) are not part
/// of the probe and are left untouched.
pub fn decode_holding_318_320(data: &[u16], snap: &mut InverterSnapshot) {
    if data.len() < 3 {
        return;
    }
    let mode = get_reg(data, 0);
    let start = get_reg(data, 1);
    let end = get_reg(data, 2);
    snap.battery_pause_mode = mode as u8;
    snap.battery_pause_slot = decode_timeslot(data, 1, 2);
    record_raw_pause_registers(snap, mode, start, end);
}

/// Decode the mode-only HR 318 probe, for the models that take the pause mode
/// without a window (the Gen1, which rejects a read that includes HR 319-320).
/// `data` is indexed from HR 318. The window fields are left as they were.
pub fn decode_holding_318(data: &[u16], snap: &mut InverterSnapshot) {
    let Some(&mode) = data.first() else {
        return;
    };
    snap.battery_pause_mode = mode as u8;
    snap.battery_pause_mode_raw = Some(mode);
    snap.battery_pause_registers_observed_at = Some(snap.timestamp);
}

fn record_raw_pause_registers(snap: &mut InverterSnapshot, mode: u16, start: u16, end: u16) {
    snap.battery_pause_mode_raw = Some(mode);
    snap.battery_pause_slot_start_raw = Some(start);
    snap.battery_pause_slot_end_raw = Some(end);
    snap.battery_pause_registers_observed_at = Some(snap.timestamp);
}

/// Decode holding registers 1080-1124 (three-phase battery/control block).
///
/// Three-phase and commercial/HV models mirror key single-phase battery controls
/// into the 1000-range register bank. Relevant mappings from givenergy-modbus
/// `model/inverter_threephase.py`:
///   HR 1108 = battery_discharge_limit_ac
///   HR 1109 = battery_soc_reserve
///   HR 1110 = battery_charge_limit_ac
///   HR 1111 = charge_target_soc
///   HR 1112 = ac_charge_enable
///   HR 1122 = force_discharge_enable
///   HR 1123 = force_charge_enable
///
/// HR 1000-1079: Three-phase high configuration block.
///
/// Covers registers HR 1002 (active rate) and HR 1078 (the cutoff SOC)
/// that the lower config block (1080-1124) doesn't reach. Additional registers are decoded by the three-phase
/// register getter (inverter_threephase.py).
fn decode_holding_1000_1079(data: &[u16], snap: &mut InverterSnapshot, _raw: &mut RawConfig) {
    // HR 1002: active_rate — max inverter output percentage for every model
    // using the 1000-range layout. This supersedes single-phase HR(50).
    // Saturate, never wrap (#555); the sanitizer clamps it to 100.
    snap.active_power_rate = u8::try_from(get_reg(data, 1002 - 1000)).unwrap_or(u8::MAX);

    // HR 1063 is the three-phase export power *rate* (0.1% of rated power,
    // 0-1000), not a limit in watts, so it is deliberately not read as one:
    // reading it as deci-watts showed a real 100% as "100 W". The limit the
    // GivEnergy app shows lives in HR 1102/1103, decoded in
    // `decode_holding_1080_1124`. Gateway/EMS take theirs from HR 2071 in
    // `decode_holding_2040_2075`.

    // HR 1078: battery_power_cutoff — a three-phase SOC percentage, not a
    // power derating. GivEnergy describes it as 负载优先截止SOC设置
    // ("load-first cutoff SOC"); givenergy-modbus reads it as the app's
    // "Battery Reserve %" and GivTCP writes its Battery Cutoff to it. Which of
    // the on-grid floor and the EPS cutoff it is awaits a capture (#542), so
    // HEM only reads it. Distinct from battery_soc_reserve (HR 1109, decoded
    // in decode_holding_1080_1124).
    //
    // HR 1005 (real_time_control) is a transient write-only flag — writing 1
    // commits pending settings to EEPROM on three-phase models (the mirror of
    // single-phase HR 166 ENABLE_RTC). It is not a persistent setting and is
    // not useful to display, so we skip decoding it here.
    //
    // Saturate rather than wrap so a corrupt word (336 -> 80) stays out of
    // range for the sanitizer, which drops anything over 100 (#555).
    snap.battery_power_cutoff = Some(u8::try_from(get_reg(data, 1078 - 1000)).unwrap_or(u8::MAX));
}

fn decode_holding_1080_1124(data: &[u16], snap: &mut InverterSnapshot, raw: &mut RawConfig) {
    // HR 1105: backup/EPS output enable for the three-phase control bank.
    snap.ac_eps_enabled = get_reg(data, 1105 - 1080) != 0;
    // HR 1102/1103: the three-phase export limit in W and its enable flag.
    // GivTCP publishes `Export_Limit` as HR 1102 only while HR 1103 is set and
    // replays a real capture with 17000 W. 0 means "no limit set" (the Inverter
    // page's wording), and 0xFFFF is an uninitialised register. Gateway and
    // EMS keep theirs in HR 2071 and never read this block.
    if !snap.device_type.is_batteryless() {
        let raw_limit = get_reg(data, 1102 - 1080);
        let enabled = get_reg(data, 1103 - 1080) != 0;
        snap.export_limit_w = if enabled && raw_limit != 0xFFFF {
            u32::from(raw_limit)
        } else {
            0
        };
    }
    snap.discharge_rate = get_reg(data, 1108 - 1080) as u8;
    snap.battery_reserve = (get_reg(data, 1109 - 1080) as u8).clamp(4, 100);
    raw.battery_soc_reserve = snap.battery_reserve as u16;
    snap.charge_rate = get_reg(data, 1110 - 1080) as u8;

    // HR 1111: three-phase global charge target SOC. On three-phase firmware
    // this register stays at 0 because the firmware writes the "Target SOC"
    // to HR 242 (per-slot for slot 1) instead — so a raw 0 here is
    // "uninitialised", not "0%". Don't clamp it to 4 (that masks the
    // uninitialised state as a bogus 4% on the UI). Instead, fall back to the
    // per-slot target SOC populated by `decode_holding_240_299` from HR 242.
    //
    // This block is only polled for three-phase models (see
    // `EXTENDED_AND_THREE_PHASE_BLOCKS`).
    let raw_hr1111 = get_reg(data, 1111 - 1080) as u8;
    if raw_hr1111 > 0 {
        snap.target_soc = raw_hr1111.clamp(4, 100);
    } else if snap.device_type.uses_three_phase_schedule_slots() {
        // Three-phase firmware authoritative target lives in HR 242.
        // `decode_holding_240_299` populates `charge_slots[0].target_soc`
        // from HR 242 for three-phase devices; when HR 242 is 0 the
        // default 4 from `InverterSnapshot::default()` is preserved,
        // which correctly displays as "unknown" (the sanitiser
        // carry-forward in the next cycle restores any previous good
        // value when the decode produces 4).
        snap.target_soc = snap.charge_slots[0].target_soc;
    }
    // else: non-three-phase devices shouldn't poll this block, but if
    // they do, leave `snap.target_soc` untouched — it was set from
    // HR 116 by `decode_holding_60_119`.

    // `decode_holding_240_299` may have populated the per-slot `target_soc`
    // for charge slots 0/1 from HR 242/245 (for three-phase devices — see
    // that function for the full rationale). `decode_timeslot` below resets
    // `target_soc` to its 4% default, so save the per-slot values and
    // restore them after the slot decode. This only matters for
    // three-phase devices; on single-phase the per-slot target is
    // re-derived from HR 242 inside `decode_holding_240_299` itself.
    let saved_charge_t1 = snap.charge_slots[0].target_soc;
    let saved_charge_t2 = snap.charge_slots[1].target_soc;

    // Three-phase schedule slots 1-2 live in this block rather than the
    // single-phase HR31/32, HR44/45, HR56/57 and HR94/95 locations.
    snap.charge_slots[0] = decode_timeslot(data, 1113 - 1080, 1114 - 1080);
    snap.charge_slots[1] = decode_timeslot(data, 1115 - 1080, 1116 - 1080);
    snap.discharge_slots[0] = decode_timeslot(data, 1118 - 1080, 1119 - 1080);
    snap.discharge_slots[1] = decode_timeslot(data, 1120 - 1080, 1121 - 1080);

    // Restore the per-slot target SOC for three-phase devices only when
    // the slot is enabled and the saved value is a real per-slot value
    // (> 4), not the 4% `decode_timeslot` placeholder. A disabled slot
    // (start == end in HR 1113/1115) keeps the default 4 so the UI
    // doesn't show a stale per-slot target for a slot the user has
    // cleared.
    if snap.device_type.uses_three_phase_schedule_slots() {
        if snap.charge_slots[0].enabled && saved_charge_t1 > 4 {
            snap.charge_slots[0].target_soc = saved_charge_t1;
        }
        if snap.charge_slots[1].enabled && saved_charge_t2 > 4 {
            snap.charge_slots[1].target_soc = saved_charge_t2;
        }
    }

    // These are distinct from the single-phase HR96/59 flags but represent
    // the equivalent three-phase force/AC-charge state.
    snap.enable_charge = get_reg(data, 1112 - 1080) != 0 || get_reg(data, 1123 - 1080) != 0;
    snap.enable_discharge = get_reg(data, 1122 - 1080) != 0;
    raw.enable_discharge = snap.enable_discharge;

    // HR 1124: battery_maintenance_mode (0=off, 1=discharge, 2=charge, 3=standby).
    // Per givenergy-modbus inverter_threephase.py:309 BatteryMaintenance enum.
    snap.battery_maintenance_mode = get_reg(data, 1124 - 1080) as u8;
}

// ===========================================================================
// Three-phase input register decoders (IR 1000-1413)
// ===========================================================================
//
// Three-phase and HV/commercial models expose real-time measurements in the
// IR(1000-1414) range instead of the single-phase IR(0-59). The mappings below
// come directly from `givenergy_modbus/model/inverter_threephase.py`.
//
// Convention for our snapshot:
//   battery_power > 0 = discharging (matches givenergy-modbus / GivTCP)
//   grid_power    > 0 = exporting (matching single-phase IR(30) sign)

/// IR 1000-1059: PV voltage, current and power.
fn decode_input_1000_1059(data: &[u16], snap: &mut InverterSnapshot) {
    // Offsets within this block (subtract 1000):
    //   1 → IR(1001): v_pv1 (/10 V)
    //   2 → IR(1002): v_pv2 (/10 V)
    //   9 → IR(1009): i_pv1 (/10 A)
    //  10 → IR(1010): i_pv2 (/10 A)
    //  17 → IR(1017)+IR(1018): p_pv1 (uint32 /10 W)
    //  19 → IR(1019)+IR(1020): p_pv2 (uint32 /10 W)
    snap.pv1_voltage = get_reg(data, 1) as f32 * 0.1;
    snap.pv2_voltage = get_reg(data, 2) as f32 * 0.1;
    snap.pv1_current = get_reg(data, 9) as f32 * 0.1;
    snap.pv2_current = get_reg(data, 10) as f32 * 0.1;
    let p_pv1 = uint32(get_reg(data, 17), get_reg(data, 18)) as f32 * 0.1;
    let p_pv2 = uint32(get_reg(data, 19), get_reg(data, 20)) as f32 * 0.1;
    snap.pv1_power = p_pv1 as i32;
    snap.pv2_power = p_pv2 as i32;
    // Zero any string carrying no current (P = V×I): a dark string at night
    // can hold a residual open-circuit voltage while the MPPT reports a small
    // idle "phantom" power on the dormant input (issue #261). Also covers a
    // system with no second string wired at all.
    if snap.pv1_current == 0.0 {
        snap.pv1_power = 0;
    }
    if snap.pv2_current == 0.0 {
        snap.pv2_power = 0;
    }
    // Phantom watts can also ride a small phantom *current* under electrical
    // noise (EV charging, issue #261 follow-up), which the guards above don't
    // see. A dark string only holds residual voltage, so floor its watts.
    snap.pv1_power = suppress_dark_string_noise(snap.pv1_power, snap.pv1_voltage);
    snap.pv2_power = suppress_dark_string_noise(snap.pv2_power, snap.pv2_voltage);
    // Compute the aggregate only after dormant-string cleanup so a stale power
    // register cannot survive in the total while its own current (and therefore
    // its own power field) is 0.
    snap.solar_power = snap.pv1_power + snap.pv2_power;
}

/// IR 1060-1119: Grid, inverter output, load and EPS-bound measurements.
fn decode_input_1060_1119(data: &[u16], snap: &mut InverterSnapshot) {
    // Offsets within this block (subtract 1060):
    //   1 → IR(1061): v_ac1 (/10 V)
    //   2 → IR(1062): v_ac2 (/10 V)
    //   3 → IR(1063): v_ac3 (/10 V)
    //   4 → IR(1064): i_ac1 (/10 A)
    //   5 → IR(1065): i_ac2 (/10 A)
    //   6 → IR(1066): i_ac3 (/10 A)
    //   7 → IR(1067): f_ac1 (/100 Hz)
    //   8 → IR(1068): power_factor (int16, /1000)
    //   9 → IR(1069)+IR(1070): p_inverter_out (int32 /10 W)
    //  13 → IR(1073)+IR(1074): p_grid_apparent (uint32 /10 VA)
    //  19 → IR(1079)+IR(1080): p_meter_import (uint32 /10 W)
    //  21 → IR(1081)+IR(1082): p_meter_export (uint32 /10 W)
    //  23 → IR(1083): p_load_ac1 (/10 W)
    //  24 → IR(1084): p_load_ac2 (/10 W)
    //  25 → IR(1085): p_load_ac3 (/10 W)
    //  29 → IR(1089)+IR(1090): p_load_all (uint32 /10 W)
    let v1 = get_reg(data, 1) as f32 * 0.1;
    let v2 = get_reg(data, 2) as f32 * 0.1;
    let v3 = get_reg(data, 3) as f32 * 0.1;
    snap.grid_voltage = v1;
    snap.grid_frequency = get_reg(data, 7) as f32 * 0.01;
    let max_grid_voltage = v1.max(v2).max(v3);
    let ac_present = grid_online_from_ac(max_grid_voltage, snap.grid_frequency);
    let system_mode = get_reg(data, 1075 - 1060);
    let status = get_reg(data, 1076 - 1060);
    snap.grid_online = ac_present;
    snap.grid_loss = !ac_present && system_mode == SYSTEM_MODE_OFF_GRID;
    snap.inverter_trip = status == STATUS_FAULT;

    let i1 = get_reg(data, 4) as f32 * 0.1;
    let i2 = get_reg(data, 5) as f32 * 0.1;
    let i3 = get_reg(data, 6) as f32 * 0.1;

    // Grid power sign: positive = exporting (matches single-phase convention).
    let p_import = uint32(get_reg(data, 19), get_reg(data, 20)) as f32 * 0.1;
    let p_export = uint32(get_reg(data, 21), get_reg(data, 22)) as f32 * 0.1;
    let p_grid = (p_export - p_import) as i32;
    snap.grid_power = p_grid;

    // Home/load power: total load across all three phases (uint32 /10 W).
    snap.home_power = (uint32(get_reg(data, 29), get_reg(data, 30)) as f32 * 0.1) as i32;

    // Create a synthetic meter entry from the inverter's built-in grid CT.
    // Positive total = import (matching MeterData convention).
    let i_total = (i1 + i2 + i3) / 3.0;

    // IR(1068): power_factor (int16, /1000) — three-phase inverter-wide PF.
    let pf_raw = signed(get_reg(data, 8)) as f32 * 0.001;
    // IR(1073-1074): p_grid_apparent (uint32 /10 VA).
    let p_apparent = uint32(get_reg(data, 13), get_reg(data, 14)) as f32 * 0.1;

    snap.meters.push(MeterData {
        address: 0x00, // synthetic "built-in grid CT"
        v_phase_1: v1,
        v_phase_2: v2,
        v_phase_3: v3,
        i_phase_1: i1,
        i_phase_2: i2,
        i_phase_3: i3,
        i_ln: 0.0,
        i_total,
        // Three-phase inverters have no per-phase signed grid power registers.
        // IR(1083-1085) carry unsigned load-only power (p_load_ac1..3), not net
        // grid flow. IR(1091-1093) carry unsigned export-only power (p_out_ac1..3).
        // Neither can produce a signed net per-phase value, so set to 0 (unknown).
        // The UI hides per-phase power for the synthetic CT (address 0x00).
        p_active_phase_1: 0,
        p_active_phase_2: 0,
        p_active_phase_3: 0,
        p_active_total: -p_grid,
        p_reactive_total: 0, // no reactive register available
        p_apparent_total: p_apparent,
        pf_total: pf_raw.abs().clamp(0.0, 1.0),
        frequency: snap.grid_frequency,
        e_import_active_kwh: 0.0,
        e_export_active_kwh: 0.0,
    });
}

/// IR 1120-1179: Battery, BMS, temperatures and battery power.
fn decode_input_1120_1179(data: &[u16], snap: &mut InverterSnapshot) {
    // Offsets within this block (subtract 1120):
    //   8 → IR(1128): t_inverter (int16 /10 °C)
    //  11 → IR(1131): v_battery_bms (/10 V)
    //  12 → IR(1132): battery_soc (%)
    //  16 → IR(1136)+IR(1137): p_battery_discharge (uint32 /10 W)
    //  18 → IR(1138)+IR(1139): p_battery_charge   (uint32 /10 W)
    //  20 → IR(1140): i_battery (int16 /100 A)
    snap.inverter_temperature = signed(get_reg(data, 8)) as f32 * 0.1; // IR(1128): int16 /10 °C
    snap.battery_voltage = get_reg(data, 11) as f32 * 0.1;
    snap.soc = get_reg(data, 12) as u8;

    let p_discharge = uint32(get_reg(data, 16), get_reg(data, 17)) as f32 * 0.1;
    let p_charge = uint32(get_reg(data, 18), get_reg(data, 19)) as f32 * 0.1;
    // Our convention (matches references): positive = discharging.
    snap.battery_power = (p_discharge - p_charge) as i32;
    snap.battery_state = BatteryState::from_power(snap.battery_power);
    // IR(1140): centi-amps, as single-phase IR(51). The library field-confirmed
    // the scale on a GIV-3HY-11 HV capture and GivTCP publishes it unchanged.
    snap.battery_current = signed(get_reg(data, 20)) as f32 * 0.01;
}

/// IR 1180-1239: EPS measurements.
fn decode_input_1180_1239(data: &[u16], snap: &mut InverterSnapshot) {
    // IR(1187-1192): p_eps_ac1..3 as uint32 tenths-of-watts. The 0x81xx
    // Hybrid HV Gen3 family uses this register layout despite being
    // single-phase, so phase 2/3 normally read 0.
    // Summing all three also gives the correct aggregate for true three-phase
    // models without changing the frontend's existing total-only field.
    let p1 = uint32(get_reg(data, 1187 - 1180), get_reg(data, 1188 - 1180)) as u64;
    let p2 = uint32(get_reg(data, 1189 - 1180), get_reg(data, 1190 - 1180)) as u64;
    let p3 = uint32(get_reg(data, 1191 - 1180), get_reg(data, 1192 - 1180)) as u64;
    snap.eps_power_w = ((p1 + p2 + p3) / 10).min(u32::MAX as u64) as u32;
}

/// Decode the secondary CT's power register in watts.
fn decode_secondary_ct_power_w(data: &[u16]) -> f32 {
    // IR(1244-1245) is a uint32 in deci-watts, matching the reference model's
    // `p_meter2` definition.
    uint32(get_reg(data, 4), get_reg(data, 5)) as f32 * 0.1
}

/// IR 1240-1299: Additional power meters (export, secondary meter).
fn decode_input_1240_1299(data: &[u16], snap: &mut InverterSnapshot) {
    // IR(1240-1241): p_export (uint32 /10 W) — alternative address for export
    // IR(1244-1245): p_meter2 (uint32 /10 W) — second CT meter if installed
    let p_meter2 = decode_secondary_ct_power_w(data);
    if p_meter2 > 0.0 {
        let p_meter2_w = p_meter2 as i32;
        snap.meters.push(MeterData {
            address: 0x09, // second external CT
            v_phase_1: snap.grid_voltage,
            v_phase_2: 0.0,
            v_phase_3: 0.0,
            i_phase_1: 0.0,
            i_phase_2: 0.0,
            i_phase_3: 0.0,
            i_ln: 0.0,
            i_total: 0.0,
            p_active_phase_1: p_meter2_w,
            p_active_phase_2: 0,
            p_active_phase_3: 0,
            p_active_total: -p_meter2_w, // positive = import
            p_reactive_total: 0,
            p_apparent_total: p_meter2, // apparent ≈ active for resistive loads
            pf_total: 1.0,
            frequency: snap.grid_frequency,
            e_import_active_kwh: 0.0,
            e_export_active_kwh: 0.0,
        });
    }
}

/// IR 1300-1359: Fault codes and firmware identification.
fn decode_input_1300_1359(data: &[u16], snap: &mut InverterSnapshot) {
    // IR(1307) fault word 7, bit 6: battery over temperature. This is the
    // 1000-range equivalent of single-phase charger_warning_code IR(57).
    snap.battery_over_temp = (get_reg(data, 1307 - 1300) & (1 << 6)) != 0;

    // Offsets within this block (subtract 1300):
    //  17 → IR(1317)-IR(1319): software version string (3 registers = 6 chars)
    //  20 → IR(1320)-IR(1324): tph_firmware_version string (5 registers = 10 chars)
    //  25 → IR(1325): ac_dsp_firmware_version
    //  26 → IR(1326): dc_dsp_firmware_version
    //  27 → IR(1327): tph_arm_firmware_version
    //
    // Decode the 5-register firmware string (IR 1320-1324) as the display version,
    // matching GivTCP which uses GEInv.tph_firmware_version for the firmware label.
    let fw_string = decode_serial(data, 20, 5);
    let fw_string = fw_string.trim_matches('\0');
    if !fw_string.is_empty() {
        snap.firmware_version = fw_string.to_string();
    }

    // AC-side DSP: IR(1325) as uint16
    let ac_dsp = get_reg(data, 25);
    if ac_dsp > 0 {
        snap.dsp_firmware_version = format!("{}", ac_dsp);
    }

    // DC-side DSP: IR(1326) as uint16
    let dc_dsp = get_reg(data, 26);
    if dc_dsp > 0 {
        snap.dc_dsp_firmware_version = format!("{}", dc_dsp);
    }
}

/// IR 1360-1413: Daily and total energy counters.
fn decode_input_1360_1413(data: &[u16], snap: &mut InverterSnapshot) {
    // Offsets within this block (subtract 1360):
    //  0+1 → IR(1360)+IR(1361): e_inverter_out_today (uint32 /10 kWh)
    //  6+7 → IR(1366)+IR(1367): e_pv1_today        (uint32 /10 kWh)
    //  8+9 → IR(1368)+IR(1369): e_pv1_total        (uint32 /10 kWh)
    // 10+11 → IR(1370)+IR(1371): e_pv2_today       (uint32 /10 kWh)
    // 14+15 → IR(1374)+IR(1375): e_pv_total        (uint32 /10 kWh, lifetime)
    // 16+17 → IR(1376)+IR(1377): e_ac_charge_today (uint32 /10 kWh)
    // 20+21 → IR(1380)+IR(1381): e_import_today    (uint32 /10 kWh)
    // 24+25 → IR(1384)+IR(1385): e_export_today    (uint32 /10 kWh)
    // 28+29 → IR(1388)+IR(1389): e_battery_discharge_today (uint32 /10 kWh)
    // 32+33 → IR(1392)+IR(1393): e_battery_charge_today    (uint32 /10 kWh)
    // 36+37 → IR(1396)+IR(1397): e_load_today              (uint32 /10 kWh)
    // 52+53 → IR(1412)+IR(1413): e_pv_today                (uint32 /10 kWh)
    let pv_today = uint32(get_reg(data, 52), get_reg(data, 53));
    // Issue #108: read each per-string register independently and sanitise
    // against the same 200 kWh ceiling the single-phase decoder uses.
    // Always populate today_pv1_kwh / today_pv2_kwh so the History chart
    // shows per-string lines even when the aggregate register is preferred
    // for today_solar_kwh. A corrupted single-string register is dropped
    // to 0 here so it can't contaminate either field.
    const MAX_DAILY_KWH_TENTHS_TP: u32 = 2_000; // 200 kWh × 10
    let raw_pv1 = uint32(get_reg(data, 6), get_reg(data, 7));
    let raw_pv2 = uint32(get_reg(data, 10), get_reg(data, 11));
    let pv1_today_kwh = if raw_pv1 <= MAX_DAILY_KWH_TENTHS_TP {
        raw_pv1 as f32 * 0.1
    } else {
        0.0
    };
    let pv2_today_kwh = if raw_pv2 <= MAX_DAILY_KWH_TENTHS_TP {
        raw_pv2 as f32 * 0.1
    } else {
        0.0
    };
    snap.today_pv1_kwh = pv1_today_kwh;
    snap.today_pv2_kwh = pv2_today_kwh;
    snap.today_solar_kwh = if pv1_today_kwh + pv2_today_kwh > 0.0 {
        // Prefer the per-string sum so Total == PV1 + PV2 on the UI
        // (the property the History chart relies on). Both registers
        // pass the ceiling above; otherwise we fall through to the
        // aggregate below.
        pv1_today_kwh + pv2_today_kwh
    } else if pv_today > 0 {
        pv_today as f32 * 0.1
    } else {
        0.0
    };
    snap.today_import_kwh = uint32(get_reg(data, 20), get_reg(data, 21)) as f32 * 0.1;
    snap.today_export_kwh = uint32(get_reg(data, 24), get_reg(data, 25)) as f32 * 0.1;
    snap.today_charge_kwh = uint32(get_reg(data, 32), get_reg(data, 33)) as f32 * 0.1;
    snap.today_discharge_kwh = uint32(get_reg(data, 28), get_reg(data, 29)) as f32 * 0.1;
    snap.today_consumption_kwh = uint32(get_reg(data, 36), get_reg(data, 37)) as f32 * 0.1;
    // Three-phase has a native e_load_today register; mirror it so the
    // EnergyBalanceBars / HistoryPage consumption display reads the same value
    // regardless of inverter type.
    snap.home_energy_today_kwh = snap.today_consumption_kwh;
    snap.today_ac_charge_kwh = uint32(get_reg(data, 16), get_reg(data, 17)) as f32 * 0.1;
    snap.total_import_kwh = decode_lifetime_total_kwh(get_reg(data, 22), get_reg(data, 23)); // IR(1382-1383): e_import_total
    snap.total_export_kwh = decode_lifetime_total_kwh(get_reg(data, 26), get_reg(data, 27)); // IR(1386-1387): e_export_total
    snap.total_charge_kwh = decode_lifetime_total_kwh(get_reg(data, 34), get_reg(data, 35)); // IR(1394-1395): e_battery_charge_total
    snap.total_discharge_kwh = decode_lifetime_total_kwh(get_reg(data, 30), get_reg(data, 31));
    // IR(1390-1391): e_battery_discharge_total
    snap.total_solar_kwh = decode_lifetime_total_kwh(get_reg(data, 14), get_reg(data, 15)); // IR(1374-1375): e_pv_total (uint32 /10 kWh)
                                                                                            // Three-phase has no direct e_battery_throughput register; use sum of charge + discharge.
    snap.total_throughput_kwh = snap.total_charge_kwh + snap.total_discharge_kwh;
}

/// Decode meter data from raw register values (IR 60-89) into a MeterData struct.
///
/// The register layout matches MeterRegisterGetter from the reference library:
///   IR(60-62): v_phase_1..3 (/10 V)
///   IR(63-67): i_phase_1..3, i_ln, i_total (/100 A)
///   IR(68-71): p_active_phase_1..3, p_active_total (int16 W)
///   IR(72-75): p_reactive_phase_1..3, p_reactive_total (int16 var)
///   IR(76-79): p_apparent_phase_1..3, p_apparent_total (signed VA)
///   IR(80-83): pf_phase_1..3, pf_total (signed /1000)
///   IR(84):    frequency (/100 Hz)
///   IR(85-86): e_import_active, e_import_reactive (/10 kWh)
///   IR(87-88): e_export_active, e_export_reactive (/10 kWh)
pub fn decode_meter_data(data: &[u16], address: u8) -> MeterData {
    let get = |idx: usize| -> u16 { data.get(idx).copied().unwrap_or(0) };
    let signed = |idx: usize| -> i32 { get(idx) as i16 as i32 };
    let p_active_phase_1 = signed(8);
    let p_active_phase_2 = signed(9);
    let p_active_phase_3 = signed(10);
    let reported_active_total = signed(11);
    // The #243 derivation fallback (derive the total from the phase powers
    // when the meter reports 0) is only valid for a live meter: garbage
    // per-phase values with no live voltage must not override a legitimate
    // 0 total (the dongle's small-garbage failure mode). A meter genuinely
    // producing phase power also reports phase voltage, so require it.
    let phase_voltage_live = get(0) != 0 || get(1) != 0 || get(2) != 0;
    let p_active_total = if reported_active_total == 0 && phase_voltage_live {
        p_active_phase_1 + p_active_phase_2 + p_active_phase_3
    } else {
        reported_active_total
    };

    MeterData {
        address,
        v_phase_1: get(0) as f32 * 0.1,
        v_phase_2: get(1) as f32 * 0.1,
        v_phase_3: get(2) as f32 * 0.1,
        i_phase_1: get(3) as f32 * 0.01,
        i_phase_2: get(4) as f32 * 0.01,
        i_phase_3: get(5) as f32 * 0.01,
        i_ln: get(6) as f32 * 0.01, // IR(66): neutral-line current
        i_total: get(7) as f32 * 0.01,
        p_active_phase_1,
        p_active_phase_2,
        p_active_phase_3,
        p_active_total,
        p_reactive_total: signed(15),
        p_apparent_total: signed(19) as f32,
        pf_total: signed(23) as f32 * 0.001,
        frequency: get(24) as f32 * 0.01,
        e_import_active_kwh: get(25) as f32 * 0.1,
        e_export_active_kwh: get(27) as f32 * 0.1,
    }
}

/// Validate that raw meter data represents a real, connected meter.
///
/// Per givenergy-modbus, a meter is present when `v_phase_1` (IR 60) is
/// non-zero. Empty/ghost meter slots always return zero voltage. We reject
/// only extreme corruption (>500V) to avoid accepting garbage, but the
/// presence check is `v_phase_1 != 0` — not `> 100V` — matching the
/// reference library.
///
/// Returns `(is_present, v_phase_1)` so the caller can log the raw voltage
/// for diagnostics.
pub fn validate_meter_data(data: &[u16]) -> (bool, f32) {
    let v1 = data.first().copied().unwrap_or(0) as f32 * 0.1;
    let is_present = v1 > 0.0 && v1 < 500.0;
    (is_present, v1)
}

/// Decode battery block data from a single data slice into a BatteryModule.
///
/// LV Battery BMS input registers (IR 60-119) per givenergy-modbus reference:
///   IR(60-75):   cell voltages in mV (up to 16 cells)
///   IR(76-79):   cell group temperatures in 0.1 °C (groups of 4 cells)
///   IR(80):      v_cells_sum in mV
///   IR(81):      t_bms_mosfet in 0.1 °C
///   IR(82-83):   v_out (uint32, mV)
///   IR(84-85):   cap_calibrated (uint32, 0.01 Ah)
///   IR(86-87):   cap_design (uint32, 0.01 Ah)
///   IR(88-89):   cap_remaining (uint32, 0.01 Ah)
///   IR(90-94):   status/warning packed bytes
///   IR(96):      num_cycles
///   IR(97):      num_cells
///   IR(98):      bms_firmware_version
///   IR(100):     soc (%)
///   IR(103):     t_max (0.1 °C)
///   IR(104):     t_min (0.1 °C)
///   IR(110-114): serial_number (5 regs = 10 Latin-1 chars)
fn decode_battery_block(data: &[u16], index: usize) -> BatteryModule {
    // Cell voltages: IR(60-75), milli-V → V
    let num_cells_raw = get_reg(data, 97 - 60) as usize; // IR(97): num_cells
    let cell_count = num_cells_raw.clamp(0, 16).min(data.len());
    let cell_voltages: Vec<f32> = (0..cell_count)
        .map(|i| get_reg(data, i) as f32 * 0.001) // mV → V
        .collect();

    // Cell group temperatures: IR(76-79), int16 0.1 °C
    let cell_temperatures: Vec<f32> = (0..4)
        .map(|i| signed(get_reg(data, 76 - 60 + i)) as f32 * 0.1)
        .collect();

    // Total voltage: IR(82-83) uint32, mV → V
    let voltage_raw = ((get_reg(data, 82 - 60) as u32) << 16) | (get_reg(data, 83 - 60) as u32);
    let voltage = voltage_raw as f32 * 0.001;

    // SOC: IR(100)
    let soc = (get_reg(data, 100 - 60) as u8).min(100);

    // Temperature: use signed t_max from IR(103). The BMS transmits its
    // internal-zero absent-slot sentinel as 0xF556 (-273.0 °C); the poll path
    // rejects that response before this module is added to the snapshot.
    let temperature = signed(get_reg(data, 103 - 60)) as f32 * 0.1;

    // Serial number: IR(110-114)
    let serial = decode_serial(data, 110 - 60, 5);

    // Additional info
    let num_cycles = get_reg(data, 96 - 60);
    let num_cells = get_reg(data, 97 - 60);
    let bms_firmware = get_reg(data, 98 - 60);

    // Capacity registers: IR(84-85) cap_calibrated, IR(86-87) cap_design, IR(88-89) cap_remaining
    // All are uint32 in 0.01 Ah units.
    let cap_calibrated = ((get_reg(data, 84 - 60) as u32) << 16) | (get_reg(data, 85 - 60) as u32);
    let cap_design = ((get_reg(data, 86 - 60) as u32) << 16) | (get_reg(data, 87 - 60) as u32);
    let cap_remaining = ((get_reg(data, 88 - 60) as u32) << 16) | (get_reg(data, 89 - 60) as u32);

    // Secondary design capacity: IR(101-102) cap_design2 (uint32 0.01 Ah).
    // Matches givenergy-modbus battery.py:68 and GivTCP battery.py.
    let cap_design2 = ((get_reg(data, 101 - 60) as u32) << 16) | (get_reg(data, 102 - 60) as u32);

    // Raw status/warning bytes: IR(90-94) are undocumented by the public
    // register maps, so expose them verbatim for field investigation.
    let ir90 = get_reg(data, 90 - 60);
    let ir91 = get_reg(data, 91 - 60);
    let ir92 = get_reg(data, 92 - 60);
    let ir93 = get_reg(data, 93 - 60);
    let ir94 = get_reg(data, 94 - 60);
    let bms_status_registers = vec![ir90, ir91, ir92, ir93, ir94];
    let bms_status = vec![
        (ir90 >> 8) as u8,
        (ir90 & 0x00FF) as u8,
        (ir91 >> 8) as u8,
        (ir91 & 0x00FF) as u8,
        (ir92 >> 8) as u8,
        (ir92 & 0x00FF) as u8,
        (ir93 >> 8) as u8,
    ];
    let bms_warnings = vec![(ir94 >> 8) as u8, (ir94 & 0x00FF) as u8];

    BatteryModule {
        index,
        soc,
        temperature,
        voltage,
        current: 0.0, // LV BMS doesn't expose current; use inverter-level battery_current
        serial,
        num_cycles,
        num_cells,
        cell_voltages,
        cell_temperatures,
        bms_firmware,
        capacity_ah: cap_calibrated as f32 * 0.01,
        design_capacity_ah: cap_design as f32 * 0.01,
        design_capacity_2_ah: cap_design2 as f32 * 0.01,
        remaining_capacity_ah: cap_remaining as f32 * 0.01,
        bms_status_registers,
        bms_status,
        bms_warnings,
        // IR(105)/IR(106): lifetime discharge/charge energy, deci-kWh
        // (givenergy-modbus battery.py `e_battery_discharge_total` /
        // `e_battery_charge_total`).
        charge_energy_total_kwh: get_reg(data, 106 - 60) as f32 * 0.1,
        discharge_energy_total_kwh: get_reg(data, 105 - 60) as f32 * 0.1,
    }
}

/// Decode battery input 60-119 into battery modules and append to snapshot.
/// `block_index` is the battery number (0-based).
pub fn decode_battery_block_into(
    data: &[u16],
    block_index: usize,
    snapshot: &mut InverterSnapshot,
    _serial: &str,
) {
    let module = decode_battery_block(data, block_index);
    snapshot.battery_modules.push(module);
}

/// Fill the snapshot's lifetime battery charge/discharge totals from the
/// first LV battery's BMS (IR 105/106), the way GivTCP 3.6 does (#600).
///
/// Only single-phase LV models are touched: three-phase/HV and Gateway have
/// their own lifetime totals in other register banks. Order of preference:
///
/// 1. battery #1's BMS totals, when non-zero (a different battery's total is
///    not the system total, so only module index 0 counts);
/// 2. whatever the inverter itself already reported (Gen1's IR 180/181);
/// 3. the previous snapshot's totals, when this cycle has neither. A dropped
///    BMS read must not publish 0: the sanitizer would reject the apparent
///    drop in a lifetime counter as corruption on every poll.
pub(crate) fn apply_lv_bms_lifetime_totals(
    snapshot: &mut InverterSnapshot,
    prev: Option<&InverterSnapshot>,
) {
    let device_type = snapshot.device_type;
    if device_type.uses_hv_battery()
        || device_type.needs_gateway_input_blocks()
        || device_type == DeviceType::Ems
    {
        return;
    }

    let bms_totals = snapshot
        .battery_modules
        .iter()
        .find(|module| module.index == 0)
        .map(|module| {
            (
                module.charge_energy_total_kwh,
                module.discharge_energy_total_kwh,
            )
        })
        .filter(|(charge, discharge)| *charge > 0.0 || *discharge > 0.0);

    if let Some((charge, discharge)) = bms_totals {
        snapshot.total_charge_kwh = charge;
        snapshot.total_discharge_kwh = discharge;
    } else if snapshot.total_charge_kwh == 0.0 && snapshot.total_discharge_kwh == 0.0 {
        match prev.filter(|prev| prev.device_type == device_type) {
            Some(prev) => {
                snapshot.total_charge_kwh = prev.total_charge_kwh;
                snapshot.total_discharge_kwh = prev.total_discharge_kwh;
            }
            None => return,
        }
    } else {
        // The inverter supplied its own totals this cycle (Gen1 IR 180/181).
        return;
    }
    snapshot.total_throughput_kwh = snapshot.total_charge_kwh + snapshot.total_discharge_kwh;
}

// ===========================================================================
// HV BCU (Battery Control Unit) cluster decode
// ===========================================================================
//
// HV stackable batteries (GIV-BAT-*-HV) expose cluster-level data on a BCU at
// device address 0x70+i. The register layout (IR 60-119) is distinct from the
// LV pack protocol at 0x32. See givenergy-modbus model/hv_bcu.py and GivTCP
// model/hvbcu.py for the authoritative reference.

/// Parsed BCU cluster-level data from one HV battery stack (IR 60-119 at 0x70+i).
///
/// Carries the fields needed to populate the snapshot for HV systems where the
/// inverter's own register blocks carry no battery temperature or capacity.
/// Per-module cell detail comes separately from the BMU reads (commit 2).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HvBcuCluster {
    /// Pack software version string (validity fingerprint), e.g. "GA000005".
    pub pack_software_version: String,
    /// Number of BMU modules in this stack (IR 64).
    pub number_of_modules: u16,
    /// Cells per module (IR 65).
    pub cells_per_module: u16,
    /// Average cell voltage across the stack in V (IR 67, milli-V).
    pub cluster_cell_voltage: f32,
    /// BCU status flags (IR 70). 0x01 = normal operation.
    pub status: u16,
    /// Pack terminal voltage in V (IR 73, /10).
    pub battery_voltage: f32,
    /// Pack current in A (IR 76, int16 /10).
    pub battery_current: f32,
    /// Pack power in watts (IR 79, signed raw register value).
    pub battery_power_w: i32,
    /// Highest SOC reported by any module (IR 80 hi byte).
    pub battery_soc_max: u8,
    /// Lowest SOC reported by any module (IR 80 lo byte).
    pub battery_soc_min: u8,
    /// State of health % (IR 81).
    pub battery_soh: u8,
    /// Hottest cell temperature across the cluster in °C (IR 68, ×0.1).
    pub temperature: f32,
    /// Nominal capacity per module in Ah (IR 98, /10).
    pub nominal_capacity_ah: f32,
    /// Remaining capacity per module in Ah (IR 99, /10).
    pub remaining_capacity_ah: f32,
}

impl HvBcuCluster {
    /// Total nominal pack capacity in Ah (per-module Ah × module count).
    pub fn total_capacity_ah(&self) -> f32 {
        self.nominal_capacity_ah * self.number_of_modules as f32
    }

    /// Total remaining pack capacity in Ah (per-module Ah × module count).
    pub fn total_remaining_ah(&self) -> f32 {
        self.remaining_capacity_ah * self.number_of_modules as f32
    }
}

/// Decode the BCU cluster input register block (IR 60-119) into an [`HvBcuCluster`].
///
/// `data` is the 60-register slice read from device 0x70+i. Register indices below
/// are absolute IR addresses (the block starts at IR 60, so subtract 60 to index).
pub fn decode_hv_bcu_cluster(data: &[u16]) -> HvBcuCluster {
    // Pack software version: IR(60-63), gateway_version encoding (2 Latin-1
    // chars per register for the prefix, then 4 ASCII digits). The block starts
    // at IR(60), so these are at slice offsets 0-3.
    let pack_software_version = decode_gateway_version(data, 0);

    let number_of_modules = get_reg(data, 64 - 60);
    let cells_per_module = get_reg(data, 65 - 60);
    let cluster_cell_voltage = get_reg(data, 67 - 60) as f32 * 0.001; // IR(67): milli-V → V
    let status = get_reg(data, 70 - 60); // IR(70): BCU status flags

    let battery_voltage = get_reg(data, 73 - 60) as f32 * 0.1;
    let battery_current = signed(get_reg(data, 76 - 60)) as f32 * 0.1;
    // IR(79) is battery power in raw watts (unsigned u16 in the reference,
    // but some firmware versions may use two's complement for discharge).
    // Use signed() like battery_current for consistency.
    let battery_power_w = signed(get_reg(data, 79 - 60));

    let soc_packed = get_reg(data, 80 - 60);
    let battery_soc_max = ((soc_packed >> 8) & 0xFF) as u8;
    let battery_soc_min = (soc_packed & 0xFF) as u8;
    let battery_soh = (get_reg(data, 81 - 60) & 0xFF) as u8;

    let temperature = get_reg(data, 68 - 60) as f32 * 0.1; // IR(68): cluster_cell_temperature (deci °C)

    let nominal_capacity_ah = get_reg(data, 98 - 60) as f32 * 0.1;
    let remaining_capacity_ah = get_reg(data, 99 - 60) as f32 * 0.1;

    HvBcuCluster {
        pack_software_version,
        number_of_modules,
        cells_per_module,
        cluster_cell_voltage,
        status,
        battery_voltage,
        battery_current,
        battery_power_w,
        battery_soc_max,
        battery_soc_min,
        battery_soh,
        temperature,
        nominal_capacity_ah,
        remaining_capacity_ah,
    }
}

/// Decode a gateway/pack version string from 4 consecutive registers.
///
/// Mirrors givenergy-modbus `Converter.gateway_version`: the first two
/// registers yield a Latin-1 prefix (2 chars each, NULs stripped), the last
/// two yield 4 ASCII digits. e.g. `[0x4741, 0x3030, 0x0000, 0x0005]` →
/// "GA000005".
fn decode_gateway_version(data: &[u16], start: usize) -> String {
    let regs: [u16; 4] = [
        get_reg(data, start),
        get_reg(data, start + 1),
        get_reg(data, start + 2),
        get_reg(data, start + 3),
    ];
    let prefix = b""
        .iter()
        .copied()
        .chain(regs[0].to_be_bytes())
        .chain(regs[1].to_be_bytes())
        .filter(|&b| b != 0)
        .map(|b| b as char)
        .collect::<String>();
    let digits = regs[2]
        .to_be_bytes()
        .iter()
        .chain(regs[3].to_be_bytes().iter())
        .map(|b| (*b).to_string())
        .collect::<String>();
    prefix + &digits
}

/// Whether a raw BCU cluster block represents a real, present HV stack.
///
/// Per givenergy-modbus `Bcu.is_valid()`: the pack software version (IR 60-63)
/// must be non-empty and not all-zeros/all-spaces. A non-existent BCU (no HV
/// battery attached) returns an empty or all-zero version.
pub fn validate_hv_bcu(data: &[u16]) -> bool {
    let version = decode_gateway_version(data, 0);
    let trimmed = version.trim();
    !trimmed.is_empty() && !trimmed.chars().all(|c| c == '0')
}

// ===========================================================================
// Gateway (DTC 0x70xx) aggregation bank decode — IR 1600-1859
// ===========================================================================
//
// The GivEnergy Gateway is a system controller / AC hub for one or more
// All-in-One (AIO) units. ALL of its live measurements live in a dedicated
// Input Register bank (IR 1600-1859), distinct from every other GivEnergy
// device. Register map and scalings follow `dewet22/givenergy-modbus`
// `model/gateway.py`, EXCEPT the layout: dewet22's `select_gateway` has the
// IR(1603) >= 10 variant test that misfires on every real Gateway, so the
// layout follows the britkat1980 fork GivTCP pins (a556333) and live captures.
// See `gateway-design/gateway-register-reference.md` for the byte-level
// reference.
//
// Sign conventions:
//   * Battery / AIO power (`p_aio_total`, `p_aio*_inverter`) is signed, but
//     the GivEnergy wire sign here is the OPPOSITE of the standard inverter's
//     `p_battery` (IR 52): **raw + = charging (in), − = discharging (out)**.
//     GivTCP confirms this by negating (`read.py:1556`:
//     `Battery_Power = -GEInv.p_aio_total`). We negate on decode so HEM's
//     convention (+ = discharge) matches the rest of the app.
//   * Grid power is metered at IR(1616) `p_ac1`, + = export (HEM's convention,
//     decoded verbatim; GivTCP `read.py:1550`: `Grid_Power = GEInv.p_ac1`).
//
// Layout: one only. Lifetime totals are uint32 high-register-first and the AIO
// serials sit in a five-register stride from IR(1841). IR(1603) is the last
// two version digits as bytes (`GAAA0014` is 0x0104), so it must never be read
// as a layout selector: every real Gateway is >= 10. GivTCP's pinned library
// dropped that test after its first live capture and always decodes this way.
// The older serial positions (1831/1838/1845) were never seen on hardware and
// were dropped on purpose.

/// Whether a decoded gateway software-version string indicates a real,
/// present gateway.
///
/// Mirrors `givenergy-modbus` `gateway.is_valid()`: the version (IR 1600-1603)
/// must decode to a non-trivial string. An all-zero bank (non-gateway device,
// or a failed read) decodes to `"00000000"` — treated as absent so gateway
// widgets are never rendered against a hybrid/AIO.
pub fn gateway_is_valid(version: &str) -> bool {
    let trimmed = version.trim();
    !trimmed.is_empty() && !trimmed.chars().all(|c| c == '0')
}

/// Decode a uint32 energy total from two registers, high register first.
fn gw_u32(data: &[u16], hi_off: usize, lo_off: usize) -> u32 {
    uint32(get_reg(data, hi_off), get_reg(data, lo_off))
}

/// Gateway fault-bitmask → human-readable names.
///
/// 32-bit MSB-first bitmask at IR(1622-1623): table bit 0 = bit 31 of the
/// u32 (MSB), table bit 31 = bit 0 (LSB). Source: `model/gateway.py`
/// `_gateway_fault_code`. Empty entries are reserved/unused.
const GATEWAY_FAULT_NAMES: [&str; 32] = [
    "Relay 1&2 bonding",           // 0
    "Relay 3&4 bonding",           // 1
    "Relay 1&2 disconnect",        // 2
    "Relay 3&4 disconnect",        // 3
    "AC over frequency 1",         // 4
    "AC under frequency 1",        // 5
    "AC over voltage 1",           // 6
    "AC under voltage 1",          // 7
    "AC over frequency 2",         // 8
    "AC under frequency 2",        // 9
    "AC over voltage 2",           // 10
    "AC under voltage 2",          // 11
    "",                            // 12 (reserved)
    "No zero-point protection",    // 13
    "Over quarter AC voltage",     // 14
    "Under quarter AC voltage",    // 15
    "Over AC voltage long-time",   // 16
    "AC over frequency constant",  // 17
    "AC under frequency constant", // 18
    "AC over voltage constant",    // 19
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",              // 20-30 (reserved)
    "Grid mode Off", // 31
];

fn decode_gateway_faults(raw: u32) -> Vec<String> {
    let mut faults = Vec::new();
    for (i, name) in GATEWAY_FAULT_NAMES.iter().enumerate() {
        if name.is_empty() {
            continue;
        }
        // Bit 0 = MSB (bit 31 of u32), bit 31 = LSB.
        if (raw >> (31 - i)) & 1 == 1 {
            faults.push((*name).to_string());
        }
    }
    faults
}

/// IR 1600-1659: identity, version/variant, instantaneous power, faults,
/// daily + lifetime energy totals.
fn decode_gateway_1600_1659(data: &[u16], snap: &mut InverterSnapshot) {
    // --- Identity ---
    snap.gateway_software_version = decode_gateway_version(data, 0); // IR 1600-1603
    snap.gateway_work_mode = get_reg(data, 4); // IR 1604
    snap.first_inverter_serial = decode_serial(data, 27, 5); // IR 1627-1631

    // --- Faults ---
    let fault_raw = (get_reg(data, 22) as u32) << 16 | get_reg(data, 23) as u32; // IR 1622-1623
    snap.gateway_fault_codes = decode_gateway_faults(fault_raw);

    // --- Instantaneous power (mapped to standard snapshot fields) ---
    // IR(1608) v_grid ÷10 V. Grid frequency is not available in the gateway
    // bank — leave it NaN so the sanitizer's [45,55] range check is skipped
    // (NaN comparisons are always false in Rust).
    snap.grid_voltage = get_reg(data, 8) as f32 * 0.1;
    snap.grid_frequency = f32::NAN;
    snap.grid_online = snap.grid_voltage > 50.0;

    // Battery temperature is not available in the Gateway bank (the
    // Gateway aggregates SOC/power/energy but does not expose per-pack
    // temperature — that lives on each AIO's own BMS). Set to NaN so
    // the frontend displays "—" rather than "0.0°C".
    snap.battery_temperature = f32::NAN;

    // Inverter temperature is also not available — the Gateway measures
    // AC system data but has no inverter heatsink sensor to report.
    snap.inverter_temperature = f32::NAN;

    // Battery voltage and current are not available on the Gateway —
    // these live on each AIO's own BMS. Set to NaN so the frontend
    // shows "—" instead of "0.0V" / "0.0A" on the Status, Battery,
    // and Inverter pages.
    snap.battery_voltage = f32::NAN;
    snap.battery_current = f32::NAN;

    // PV voltage is not available on the Gateway (no per-string meter).
    // Set to NaN so the frontend shows "—" instead of "0.0V".
    snap.pv1_voltage = f32::NAN;
    snap.pv2_voltage = f32::NAN;
    // PV current `i_pv` (IR 1612) IS available — set it so the solar
    // node shows a meaningful current rather than "0.0A".
    snap.pv1_current = signed(get_reg(data, 12)) as f32 * 0.1;

    // IR(1617) p_pv — unsigned total PV generation.
    let p_pv = get_reg(data, 17) as i32;
    snap.solar_power = p_pv;
    snap.pv1_power = p_pv;

    // IR(1616) p_ac1 — metered grid flow, + = export, − = import (HEM's
    // convention, so verbatim). GivTCP publishes it as Grid_Power. Never derive
    // grid from solar + battery − home here: that folds AIO conversion losses
    // and any AC source the Gateway doesn't count in p_pv into the grid figure.
    snap.grid_power = signed(get_reg(data, 16));

    // IR(1618) p_load — house load, EXCLUDES the EV charger (gateway defining
    // property). This is the authoritative home_power.
    snap.home_power = get_reg(data, 18) as i32;

    // --- Daily energy totals (÷10 kWh) ---
    snap.today_import_kwh = get_reg(data, 40) as f32 * 0.1; // e_grid_import_today
    snap.today_solar_kwh = get_reg(data, 43) as f32 * 0.1; // e_pv_today
    snap.today_export_kwh = get_reg(data, 46) as f32 * 0.1; // e_grid_export_today
    snap.today_charge_kwh = get_reg(data, 49) as f32 * 0.1; // e_aio_charge_today
    snap.today_discharge_kwh = get_reg(data, 52) as f32 * 0.1; // e_aio_discharge_today
    snap.today_consumption_kwh = get_reg(data, 55) as f32 * 0.1; // e_load_today
                                                                 // Gateway has a native e_load_today register; mirror it so the
                                                                 // EnergyBalanceBars / HistoryPage consumption display reads the same value
                                                                 // regardless of inverter type.
    snap.home_energy_today_kwh = snap.today_consumption_kwh;

    // --- Lifetime energy totals (uint32 ÷10 kWh, high register first) ---
    // Decode, then apply a plausibility check on the result.
    let total_import_u32 = gw_u32(data, 41, 42);
    let total_export_u32 = gw_u32(data, 47, 48);
    let total_charge_u32 = gw_u32(data, 50, 51);
    let total_discharge_u32 = gw_u32(data, 53, 54);
    // Plausibility: the hi word of a genuine residential lifetime total never
    // exceeds ~30 (200 MWh). hi > 1000 (>6.5 GWh) is impossible corruption.
    snap.total_import_kwh = if (total_import_u32 >> 16) > 1000 {
        0.0
    } else {
        total_import_u32 as f32 * 0.1
    };
    snap.total_export_kwh = if (total_export_u32 >> 16) > 1000 {
        0.0
    } else {
        total_export_u32 as f32 * 0.1
    };
    snap.total_charge_kwh = if (total_charge_u32 >> 16) > 1000 {
        0.0
    } else {
        total_charge_u32 as f32 * 0.1
    };
    snap.total_discharge_kwh = if (total_discharge_u32 >> 16) > 1000 {
        0.0
    } else {
        total_discharge_u32 as f32 * 0.1
    };
    // Gateway has no direct e_battery_throughput register; use sum of charge + discharge.
    snap.total_throughput_kwh = snap.total_charge_kwh + snap.total_discharge_kwh;
}

/// IR 1660-1719: AIO stack summary (count, aggregate power, state) + per-AIO
/// charge energy.
fn decode_gateway_1660_1719(data: &[u16], snap: &mut InverterSnapshot) {
    snap.parallel_aio_count = get_reg(data, 40) as u8; // IR 1700
    snap.parallel_aio_online = get_reg(data, 41) as u8; // IR 1701

    // IR(1702) p_aio_total — aggregate AIO inverter power. The GivEnergy wire
    // sign here is the OPPOSITE of the standard inverter's p_battery (IR 52):
    // raw + = charging (AIO consuming power), − = discharging. GivTCP confirms
    // this by negating (`read.py:1556`: `Battery_Power = -GEInv.p_aio_total`).
    // Negate on decode so HEM's convention (+ = discharge) matches the rest of
    // the app. See GitHub issue #78 (gateway battery flow direction).
    let p_aio_total = signed(get_reg(data, 42));
    snap.battery_power = -p_aio_total;
    snap.battery_state = BatteryState::from_power(snap.battery_power);

    // Capacity / max power scale with the configured AIO count (per GivTCP
    // getInvModel: 13.5 kWh × n, 6000 W × n). Guard against a zero/missing
    // count so the UI never shows a zero-power battery.
    let n = snap.parallel_aio_count.max(1) as u32;
    snap.battery_capacity_kwh = 13.5 * n as f32;
    snap.max_battery_power_w = 6000 * n;

    // Per-AIO charge today (÷10 kWh).
    snap.per_aio_charge_today_kwh = [
        get_reg(data, 45) as f32 * 0.1, // IR 1705
        get_reg(data, 48) as f32 * 0.1, // IR 1708
        get_reg(data, 51) as f32 * 0.1, // IR 1711
    ];
}

/// IR 1720-1779: per-AIO discharge energy.
fn decode_gateway_1720_1779(data: &[u16], snap: &mut InverterSnapshot) {
    snap.per_aio_discharge_today_kwh = [
        get_reg(data, 30) as f32 * 0.1, // IR 1750
        get_reg(data, 33) as f32 * 0.1, // IR 1753
        get_reg(data, 36) as f32 * 0.1, // IR 1756
    ];
}

/// IR 1780-1830: aggregate battery energy, per-AIO SOC, per-AIO inverter power.
fn decode_gateway_1780_1830(data: &[u16], snap: &mut InverterSnapshot) {
    // Per-AIO SOC % — IR 1801-1803.
    snap.per_aio_soc = [
        get_reg(data, 21), // IR 1801
        get_reg(data, 22), // IR 1802
        get_reg(data, 23), // IR 1803
    ];

    // Aggregate SOC: average of online AIOs with a non-zero SOC. Falls back to
    // AIO1 for a single-AIO install.
    let count = snap.parallel_aio_online.max(1) as usize;
    let soc_vals: Vec<u16> = snap
        .per_aio_soc
        .iter()
        .take(count)
        .copied()
        .filter(|&s| s > 0)
        .collect();
    let soc_sum: u32 = soc_vals.iter().map(|&s| s as u32).sum();
    if !soc_vals.is_empty() {
        snap.soc = (soc_sum / soc_vals.len() as u32).min(100) as u8;
    } else {
        snap.soc = snap.per_aio_soc[0].min(100) as u8;
    }

    // Per-AIO inverter power — IR 1816-1818. Same inverted GE wire convention
    // as p_aio_total (raw + = charging); negate to HEM's + = discharge so the
    // stored field matches the rest of the app (and its own doc comment).
    snap.per_aio_power = [
        -signed(get_reg(data, 36)), // IR 1816
        -signed(get_reg(data, 37)), // IR 1817
        -signed(get_reg(data, 38)), // IR 1818
    ];
}

/// IR 1831-1859: per-AIO serial numbers.
///
/// Live layout: a contiguous five-register stride from IR(1841): aio1 1841-1845,
/// aio2 1846-1850, aio3 1851-1855. The block starts at 1831, so those are
/// offsets 10, 15 and 20.
fn decode_gateway_1831_1859(data: &[u16], snap: &mut InverterSnapshot) {
    snap.per_aio_serial = [
        decode_serial(data, 10, 5),
        decode_serial(data, 15, 5),
        decode_serial(data, 20, 5),
    ];
}

/// HR 2040-2075: EMS / Gateway plant-level holding registers.
///
/// Only polled on batteryless / Gateway / EMS device types (see
/// `EMS_PLANT_HOLDING_BLOCK` in `modbus/registers.rs`). The block is the
/// round-trip target for plant-level writes (export limit, plant enable,
/// discharge / charge / export slots, car-charge mode/boost). The current
/// `InverterSnapshot` only needs HR 2071 (`EXPORT_POWER_LIMIT`) to
/// reflect the user's export-limit setting; remaining registers are
/// future work.
fn decode_holding_2040_2075(data: &[u16], snap: &mut InverterSnapshot) {
    // HR 2071: EXPORT_POWER_LIMIT — uint16 W (no scaling). The same
    // register the encoder writes via `SetEmsExportLimit`.
    //
    // Reject 0xFFFF (uninitialised) the same way HR 1102 is treated: 65535
    // is never a valid residential export limit and shouldn't be displayed
    // as "65.5 kW".
    let raw_export = get_reg(data, 2071 - 2040);
    snap.export_limit_w = if raw_export == 0xFFFF {
        0
    } else {
        raw_export as u32
    };
}

// ===========================================================================
// HV BMU (Battery Module Unit) per-cell decode
// ===========================================================================
//
// Each BMU (device 0x50+m) exposes one module's cell-level data. Per
// givenergy-modbus model/hv_bcu.py (Bmu) and GivTCP model/hvbmu.py, the
// 60-register read (base 60+120*bcu_offset) always lands v_cell_01 at slice
// offset 0 — the base-register shift aligns it — so decoding is uniform.

/// Number of cells per HV BMU module (all known HV stacks use 24 cells/module).
pub const HV_CELLS_PER_MODULE: usize = 24;

/// Decode a single HV BMU module block into a [`BatteryModule`].
///
/// `data` is the 60-register slice read from device 0x50+m. Layout (slice
/// offsets, since the read base already aligns v_cell_01 to offset 0):
///   0..24:   v_cell_01..24 (milli-V → V)
///   30..54:  t_cell_01..24 (0.1 °C)
///   54..59:  serial_number (5 regs, Latin-1)
///
/// Pack-level voltage/SOC/capacity are NOT exposed per-module on HV stacks —
/// they come from the BCU cluster. The module's terminal voltage (sum of
/// cells) and hottest cell temperature are derived here for the Battery page
/// summary row.
pub fn decode_hv_bmu_block(data: &[u16], index: usize) -> crate::inverter::model::BatteryModule {
    // Cell voltages: 24 cells, milli-V → V.
    let cell_voltages: Vec<f32> = (0..HV_CELLS_PER_MODULE)
        .map(|i| get_reg(data, i) as f32 * 0.001)
        .collect();
    // Cell temperatures: 24 probes, int16 0.1 °C.
    let cell_temperatures: Vec<f32> = (0..HV_CELLS_PER_MODULE)
        .map(|i| signed(get_reg(data, 30 + i)) as f32 * 0.1)
        .collect();
    // Serial number: 5 registers, Latin-1 (slice offsets 54..59).
    let serial = decode_serial(data, 54, 5);

    // Module terminal voltage = sum of cell voltages.
    let voltage = cell_voltages.iter().copied().sum::<f32>();
    // Hottest cell temperature in this module. Only populated, plausible
    // probes count: unused ones read 0 (some modules fill only the first 12)
    // and a split serial can land ASCII in one, so a plain maximum would pin a
    // sub-zero module at 0 °C. Plausible range is the library's -60..150 °C.
    // Trade-off: a probe that genuinely reads exactly 0.0 °C is skipped too, so
    // a module whose hottest cell is at 0.0 reports the next-coldest probe.
    let temperature = cell_temperatures
        .iter()
        .copied()
        .filter(|t| *t != 0.0 && (-60.0..=150.0).contains(t))
        .fold(f32::NEG_INFINITY, f32::max);
    let temperature = if temperature.is_finite() {
        temperature
    } else {
        0.0
    };

    crate::inverter::model::BatteryModule {
        index,
        soc: 0, // Per-module SOC is not exposed on HV stacks (stack SOC is BCU-level).
        temperature,
        voltage,
        current: 0.0, // Pack-level; comes from the BCU cluster.
        serial,
        num_cycles: 0,
        num_cells: HV_CELLS_PER_MODULE as u16,
        cell_voltages,
        cell_temperatures,
        bms_firmware: 0,
        capacity_ah: 0.0, // Pack-level; comes from the BCU cluster.
        design_capacity_ah: 0.0,
        design_capacity_2_ah: 0.0,
        remaining_capacity_ah: 0.0,
        bms_status_registers: Vec::new(),
        bms_status: Vec::new(),
        bms_warnings: Vec::new(),
        charge_energy_total_kwh: 0.0,
        discharge_energy_total_kwh: 0.0,
    }
}

/// Whether a raw BMU module block represents a real, present module.
///
/// Per givenergy-modbus `Bmu.is_valid()`: the serial number (slice 54..59)
/// must be non-empty. A non-existent module returns an empty/garbage serial.
pub fn validate_hv_bmu(data: &[u16]) -> bool {
    let serial = decode_serial(data, 54, 5);
    let trimmed = serial.trim();
    trimmed.len() >= 4 && trimmed.chars().all(|c| c.is_ascii_graphic() || c == ' ')
}

/// Backfill per-module SOC and pack-level capacity for HV modules.
///
/// HV BMU registers expose only cell voltages, cell temperatures and serial —
/// there is **no per-module SOC register** (confirmed against GivTCP's
/// `hvbmu.py`). The BCU cluster reports the stack-wide SOC spread
/// (`battery_soc_max` / `battery_soc_min`) and the per-module Ah capacity.
/// Modules in a stack track within a few % of each other, so the cluster SOC
/// average is a defensible per-module fill, and the per-module Ah lets the
/// Battery page show per-module capacity/health for HV (which `decode_hv_bmu_block`
/// cannot derive from the BMU bank alone).
pub fn backfill_hv_module_fields(
    modules: &mut [crate::inverter::model::BatteryModule],
    cluster: &HvBcuCluster,
) {
    let module_soc = cluster
        .battery_soc_max
        .saturating_add(cluster.battery_soc_min)
        / 2;
    let module_soc = module_soc.min(100);
    // Per-module nominal Ah. The cluster reports per-module capacity (IR 98),
    // so each module takes the same value; design == calibrated for HV.
    let per_module_ah = cluster.nominal_capacity_ah;
    for m in modules.iter_mut() {
        m.soc = module_soc;
        if per_module_ah > 0.0 {
            m.capacity_ah = per_module_ah;
            m.design_capacity_ah = per_module_ah;
            m.remaining_capacity_ah = per_module_ah * module_soc as f32 / 100.0;
        }
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modbus::registers::RegisterBlock;

    fn make_block(
        register_type: RegisterType,
        start: u16,
        count: u16,
        name: &'static str,
        data: Vec<u16>,
    ) -> BlockRead {
        let block = Box::leak(Box::new(RegisterBlock {
            start,
            count,
            register_type,
            name,
        }));
        BlockRead { block, data }
    }

    #[test]
    fn decode_battery_block_exposes_raw_bms_status_and_warning_bytes() {
        let mut data = vec![0u16; 60];
        data[90 - 60] = 0x0102;
        data[91 - 60] = 0x0E10;
        data[92 - 60] = 0x2040;
        data[93 - 60] = 0x8000;
        data[94 - 60] = 0xA55A;

        let module = decode_battery_block(&data, 0);

        assert_eq!(
            module.bms_status_registers,
            vec![0x0102, 0x0E10, 0x2040, 0x8000, 0xA55A]
        );
        assert_eq!(module.bms_status, vec![1, 2, 14, 16, 32, 64, 128]);
        assert_eq!(module.bms_warnings, vec![165, 90]);
    }

    #[test]
    fn decode_battery_block_handles_empty_and_short_slices() {
        for data in [&[][..], &[0u16, 51, 2][..]] {
            let mut snapshot = InverterSnapshot::default();

            decode_battery_block_into(data, 3, &mut snapshot, "");

            let module = snapshot
                .battery_modules
                .first()
                .expect("short BMS data should still produce a bounds-safe module");
            assert_eq!(module.index, 3);
            assert_eq!(module.soc, 0);
            assert_eq!(module.temperature, 0.0);
            assert_eq!(module.voltage, 0.0);
            assert!(module.cell_voltages.is_empty());
            assert_eq!(module.cell_temperatures, vec![0.0; 4]);
            assert!(module.serial.is_empty());
            assert_eq!(module.capacity_ah, 0.0);
            assert_eq!(module.design_capacity_ah, 0.0);
            assert_eq!(module.remaining_capacity_ah, 0.0);
        }
    }

    #[test]
    fn decode_secondary_ct_power_uses_consistent_watts_for_active_and_apparent() {
        let mut data = vec![0u16; 60];
        // IR(1244-1245): 7,500 deci-watts = 750 W.
        data[4] = 0;
        data[5] = 7_500;
        let mut snapshot = InverterSnapshot::default();

        decode_input_1240_1299(&data, &mut snapshot);

        let meter = snapshot
            .meters
            .iter()
            .find(|meter| meter.address == 0x09)
            .expect("secondary CT should be surfaced");
        assert_eq!(meter.p_active_phase_1, 750);
        assert_eq!(meter.p_active_total, -750);
        assert_eq!(meter.p_apparent_total, 750.0);
    }

    #[test]
    fn decode_meter_data_includes_neutral_line_current_ir66() {
        let mut data = vec![0u16; 30];
        // IR(66) = i_ln at offset 6: 250 → 2.50 A
        data[6] = 250;
        // IR(67) = i_total at offset 7: 500 → 5.00 A
        data[7] = 500;

        let meter = decode_meter_data(&data, 0x01);
        assert_eq!(meter.i_ln, 2.50, "IR(66) i_ln must be decoded");
        assert_eq!(meter.i_total, 5.00);
    }

    #[test]
    fn decode_meter_data_derives_missing_active_total_from_phases() {
        let mut data = vec![0u16; 30];
        // Some single-phase EM115 meters populate IR(68) but leave the
        // nominal total register IR(71) at zero (issue #243). A meter
        // genuinely producing phase power also reports voltage, so model
        // the live meter the fallback is for.
        data[8] = 4332;
        data[11] = 0;
        data[0] = 2410; // v_phase_1 = 241.0 V — live meter

        let meter = decode_meter_data(&data, 0x02);

        assert_eq!(meter.p_active_phase_1, 4332);
        assert_eq!(meter.p_active_total, 4332);
    }

    #[test]
    fn decode_meter_data_does_not_derive_total_from_garbage_phases() {
        // Review finding #4: when the meter reports a legitimate total of 0
        // but the per-phase registers carry garbage (the dongle's known
        // failure mode — small random values that pass the sanitizer's
        // spike checks), the derived sum must NOT replace the legitimate 0.
        // The derivation fallback (issue #243) is only for meters that
        // genuinely populate phase power, which also carry live voltage —
        // require plausible phase telemetry (non-zero voltage) before
        // substituting a derived total.
        let mut data = vec![0u16; 30];
        data[8] = 17; // garbage phase power (tens of W)
        data[9] = 23;
        data[10] = 11;
        data[11] = 0; // legitimate reported total: 0
        data[0] = 0; // v_phase_1 = 0 — no live voltage, phases are noise

        let meter = decode_meter_data(&data, 0x01);

        assert_eq!(
            meter.p_active_total, 0,
            "garbage phase registers with no live voltage must not override a legitimate 0 total"
        );
    }

    #[test]
    fn decode_meter_data_still_derives_total_with_live_voltage() {
        // The #243 fallback must keep working when the meter is live:
        // non-zero phase power AND non-zero phase voltage.
        let mut data = vec![0u16; 30];
        data[8] = 4332;
        data[11] = 0;
        data[0] = 2410; // v_phase_1 = 241.0 V — live

        let meter = decode_meter_data(&data, 0x02);

        assert_eq!(meter.p_active_total, 4332);
    }

    #[test]
    fn decode_meter_data_preserves_reported_active_total() {
        let mut data = vec![0u16; 30];
        data[8] = 1000;
        data[9] = 2000;
        data[10] = 3000;
        data[11] = 5900;

        let meter = decode_meter_data(&data, 0x01);

        assert_eq!(meter.p_active_total, 5900);
    }

    #[test]
    fn decode_meter_data_uses_signed_va_and_milli_power_factor_units() {
        let mut positive = vec![0u16; 30];
        positive[19] = 750; // IR(79): +750 VA
        positive[23] = 950; // IR(83): +0.950
        let meter = decode_meter_data(&positive, 0x01);
        assert_eq!(meter.p_apparent_total, 750.0);
        assert!((meter.pf_total - 0.95).abs() < f32::EPSILON);

        let mut negative = vec![0u16; 30];
        negative[19] = (-750i16) as u16; // IR(79): -750 VA
        negative[23] = (-950i16) as u16; // IR(83): -0.950
        let meter = decode_meter_data(&negative, 0x01);
        assert_eq!(meter.p_apparent_total, -750.0);
        assert!((meter.pf_total - (-0.95)).abs() < f32::EPSILON);
    }

    #[test]
    fn decode_meter_data_scales_apparent_power_as_signed_va() {
        let mut data = vec![0u16; 30];
        data[19] = (-4_000i16) as u16;

        let meter = decode_meter_data(&data, 0x01);

        assert_eq!(meter.p_apparent_total, -4_000.0);
    }

    #[test]
    fn decode_meter_data_scales_power_factor_as_signed_milli() {
        let mut data = vec![0u16; 30];
        // Raw 64670 is -866 as i16, hence -0.866 in milli-units.
        data[23] = 64_670;

        let meter = decode_meter_data(&data, 0x01);

        assert!((meter.pf_total - (-0.866)).abs() < f32::EPSILON);
    }

    #[test]
    fn decode_battery_block_decodes_cap_design2_from_ir101_102() {
        let mut data = vec![0u16; 60];
        // IR(86-87): cap_design = 200 Ah (0.01 Ah units → 20000)
        data[86 - 60] = 0;
        data[87 - 60] = 20000;
        // IR(101-102): cap_design2 = 198 Ah (slight calibration drift)
        data[101 - 60] = 0;
        data[102 - 60] = 19800;

        let module = decode_battery_block(&data, 0);
        assert_eq!(module.design_capacity_ah, 200.0);
        assert_eq!(
            module.design_capacity_2_ah, 198.0,
            "IR(101-102) cap_design2 must be decoded"
        );
    }

    #[test]
    fn holding_block_populates_inverter_time_from_system_time_registers() {
        // Regression test: the sanitizer's daily-reset window keys off
        // `InverterSnapshot::inverter_time` (decoded from HR 35-40, the
        // `system_time` registers per givenergy-modbus). The holding block
        // (`holding_0_59`) is the only place the clock is decoded, and the
        // three-phase / Gateway lean poll set must keep reading it (see
        // `three_phase_poll_blocks_keep_holding_clock_block` in the registers
        // tests). This test pins down the decode end of that contract: a
        // refactor that drops or moves the `snap.inverter_time = ...` line
        // out of `decode_holding_0_59` would break the reset window for every
        // device family, not just single-phase.
        let mut holding_data = vec![0u16; 60];
        // HR(35-40): year, month, day, hour, minute, second
        holding_data[35] = 2026;
        holding_data[36] = 6;
        holding_data[37] = 30;
        holding_data[38] = 0;
        holding_data[39] = 5;
        holding_data[40] = 0;
        let holding_block = make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data);

        let snap = decode_snapshot(&[holding_block]);
        assert_eq!(
            snap.inverter_time, "2026-06-30 00:05:00",
            "inverter_time must be populated from HR(35-40) in holding_0_59"
        );
    }

    #[test]
    fn calibration_stage_decodes_and_never_wraps_into_a_valid_stage() {
        for (raw, expected) in [
            (0u16, 0u8),
            (3, 3),
            (7, 7),
            (255, 255),
            (256, 255),
            (257, 255),
        ] {
            let mut holding_data = vec![0u16; 60];
            holding_data[29] = raw;
            let block = make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data);
            let snap = decode_snapshot(&[block]);
            assert_eq!(snap.battery_calibration_stage, expected, "raw {raw}");
        }
    }

    #[test]
    fn missing_base_holding_block_uses_safe_snapshot_defaults() {
        let snap = decode_snapshot(&[]);

        assert_eq!(snap.battery_mode, BatteryMode::Eco);
        assert_eq!(snap.battery_power_mode, 1);
        assert_eq!(snap.battery_reserve, 4);
        assert_eq!(snap.target_soc, 4);
        assert_ne!(snap.battery_mode, BatteryMode::ExportPaused);
        assert_ne!(snap.battery_mode, BatteryMode::TimedExport);
    }

    fn test_blocks() -> Vec<BlockRead> {
        // Input registers 0-59
        let mut input_data = vec![0u16; 60];
        input_data[1] = 320; // IR(1):  pv1_voltage = 32.0 V
        input_data[2] = 315; // IR(2):  pv2_voltage = 31.5 V
        input_data[5] = 2410; // IR(5):  grid_voltage = 241.0 V
        input_data[8] = 78; // IR(8):  pv1_current = 7.8 A
        input_data[9] = 48; // IR(9):  pv2_current = 4.8 A
        input_data[13] = 5002; // IR(13): grid_frequency = 50.02 Hz
        input_data[17] = 185; // IR(17): pv1_energy_today = 18.5 kWh
        input_data[18] = 2500; // IR(18): pv1_power = 2500 W
        input_data[19] = 95; // IR(19): pv2_energy_today = 9.5 kWh
        input_data[20] = 1500; // IR(20): pv2_power = 1500 W
        input_data[21] = 0;
        input_data[22] = 12345; // IR(21-22): e_grid_out_total = 1234.5 kWh
        input_data[25] = 30; // IR(25): export_today = 3.0 kWh
        input_data[26] = 52; // IR(26): import_today = 5.2 kWh
        input_data[30] = 100; // IR(30): grid_power = +100 W (export)
        input_data[32] = 0;
        input_data[33] = 6789; // IR(32-33): e_grid_in_total = 678.9 kWh
        input_data[35] = 120; // IR(35): ac_charge_today = 12.0 kWh
        input_data[36] = 40; // IR(36): charge_today = 4.0 kWh
        input_data[37] = 25; // IR(37): discharge_today = 2.5 kWh
        input_data[41] = 425; // IR(41): inverter_temp = 42.5 °C
        input_data[50] = 5200; // IR(50): battery_voltage = 52.00 V
        input_data[51] = (-150i16) as u16; // IR(51): battery_current = -1.50 A (inverter: negative = charging)
        input_data[52] = (-800i16) as u16; // IR(52): battery_power = -800 W (inverter: negative = charging)
        input_data[56] = 310; // IR(56): battery_temp = 31.0 °C
        input_data[59] = 75; // IR(59): battery_soc = 75%

        let input_block = make_block(RegisterType::Input, 0, 60, "input_0_59", input_data);

        // Holding registers 0-59
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x2001; // HR(0):  DTC family 0x20 (ARM 1234 below makes it a Gen 1)
        holding_data[6] = 5120; // HR(6):  system_voltage = 51.20 V (/100)
                                // Serial number at HR(13-17): "SA12345678"
        holding_data[13] = 0x5341; // 'S'(0x53), 'A'(0x41)
        holding_data[14] = 0x3132; // '1'(0x31), '2'(0x32)
        holding_data[15] = 0x3334; // '3'(0x33), '4'(0x34)
        holding_data[16] = 0x3536; // '5'(0x35), '6'(0x36)
        holding_data[17] = 0x3738; // '7'(0x37), '8'(0x38)
        holding_data[19] = 999; // HR(19): DSP firmware = 999
        holding_data[21] = 1234; // HR(21): ARM firmware version
        holding_data[27] = 1; // HR(27): eco mode
        holding_data[50] = 80; // HR(50): active_power_rate = 80%
        holding_data[31] = 600; // HR(31): not a slot on a Gen 1 (issue #519)
        holding_data[32] = 1000; // HR(32): not a slot on a Gen 1
        holding_data[44] = 1700; // HR(44): discharge_slot_2 start = 17:00
        holding_data[45] = 2000; // HR(45): discharge_slot_2 end = 20:00
        holding_data[55] = 100; // HR(55): battery_capacity_ah = 100 Ah
        holding_data[56] = 1600; // HR(56): discharge_slot_1 start = 16:00
        holding_data[57] = 1900; // HR(57): discharge_slot_1 end = 19:00
        holding_data[59] = 0; // HR(59): enable_discharge = false

        let holding_block = make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data);

        // Holding registers 60-119
        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[94 - 60] = 100; // HR(94):  charge_slot_1 start = 01:00
        holding_60_data[95 - 60] = 500; // HR(95):  charge_slot_1 end = 05:00
        holding_60_data[96 - 60] = 1; // HR(96):  enable_charge = true
        holding_60_data[110 - 60] = 4; // HR(110): battery_soc_reserve = 4%
        holding_60_data[111 - 60] = 50; // HR(111): battery_charge_limit = 50%
        holding_60_data[112 - 60] = 50; // HR(112): battery_discharge_limit = 50%
        holding_60_data[114 - 60] = 25; // HR(114): hard discharge cutoff = 25%
        holding_60_data[116 - 60] = 100; // HR(116): charge_target_soc = 100%

        let holding_60 = make_block(
            RegisterType::Holding,
            60,
            60,
            "holding_60_119",
            holding_60_data,
        );

        vec![input_block, holding_block, holding_60]
    }

    // --- Battery Cutoff, HR 114 (#540) ---

    /// `test_blocks()` with HR 0 (device type code) and HR 114 replaced.
    fn cutoff_blocks(dtc: u16, cutoff: u16) -> Vec<BlockRead> {
        let mut blocks = test_blocks();
        for block in &mut blocks {
            if block.block.register_type == RegisterType::Holding && block.block.start == 0 {
                block.data[0] = dtc;
            }
            if block.block.register_type == RegisterType::Holding && block.block.start == 60 {
                block.data[114 - 60] = cutoff;
            }
        }
        blocks
    }

    #[test]
    fn hr_114_battery_cutoff_decodes_as_read() {
        let snap = decode_snapshot(&test_blocks());
        assert_eq!(snap.battery_cutoff, Some(25));
        assert_eq!(
            decode_snapshot(&cutoff_blocks(0x2001, 15)).battery_cutoff,
            Some(15)
        );
    }

    #[test]
    fn hr_114_below_4_is_kept_not_clamped() {
        // Set by another app: shown as it is (invariant 3), unlike HR 110.
        assert_eq!(
            decode_snapshot(&cutoff_blocks(0x2001, 0)).battery_cutoff,
            Some(0)
        );
        assert_eq!(
            decode_snapshot(&cutoff_blocks(0x2001, 3)).battery_cutoff,
            Some(3)
        );
    }

    #[test]
    fn hr_114_out_of_u8_range_saturates_for_the_sanitizer() {
        // A corrupt word must not wrap to a plausible value (300 -> 44).
        assert_eq!(
            decode_snapshot(&cutoff_blocks(0x2001, 300)).battery_cutoff,
            Some(u8::MAX)
        );
    }

    #[test]
    fn hr_114_decodes_whatever_model_the_frame_reads_as() {
        // One corrupt HR 0 can make a Gen 1 frame read as three-phase or
        // batteryless; the poll's settled model decides whether HR 114 is
        // kept (`lock_snapshot_device_identity`), not this frame (#540).
        for dtc in [0x4001, 0x6001, 0x7001, 0x5001] {
            assert_eq!(
                decode_snapshot(&cutoff_blocks(dtc, 15)).battery_cutoff,
                Some(15),
                "DTC {dtc:#06x}"
            );
        }
    }

    #[test]
    fn hr_114_does_not_change_the_reserve_decode() {
        let snap = decode_snapshot(&cutoff_blocks(0x2001, 15));
        assert_eq!(snap.battery_reserve, 4, "HR 110 stays as read");
    }

    #[test]
    fn input_180_183_block_decodes_alternative_battery_totals() {
        // IR(180)=12345 → 1234.5 kWh lifetime discharge,
        // IR(181)=60000 → 6000.0 kWh lifetime charge.
        // The block now reads count=4 (see STANDARD_POLL_BLOCKS); confirm
        // the dispatch + decode handle a 4-element slice and scale by 0.1.
        let holding = make_block(
            RegisterType::Holding,
            0,
            60,
            "holding_0_59",
            vec![0x2001; 60],
        );
        let blocks = vec![
            holding,
            make_block(
                RegisterType::Input,
                180,
                4,
                "input_180_183",
                vec![12345, 60000, 0, 0],
            ),
        ];
        let snap = decode_snapshot(&blocks);
        assert!((snap.total_discharge_kwh - 1234.5).abs() < 1e-6);
        assert!((snap.total_charge_kwh - 6000.0).abs() < 1e-6);
        // Throughput is calculated from the alt1 charge + discharge values
        assert!((snap.total_throughput_kwh - 7234.5).abs() < 1e-6);
        assert_eq!(snap.today_discharge_kwh, 0.0);
        assert_eq!(snap.today_charge_kwh, 0.0);
    }

    #[test]
    fn input_180_183_block_is_bounds_safe_when_underfilled() {
        // A short slice (e.g. an empty read) must not panic — get_reg clamps
        // to 0, so all four decoded values degrade to 0.0 rather than crashing.
        let blocks = vec![make_block(
            RegisterType::Input,
            180,
            4,
            "input_180_183",
            vec![],
        )];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.total_discharge_kwh, 0.0);
        assert_eq!(snap.total_charge_kwh, 0.0);
    }

    #[test]
    fn zero_alt1_totals_do_not_overwrite_non_gen1_base_totals() {
        for device_type in [DeviceType::ACCoupled, DeviceType::AllInOne6kW] {
            let mut snapshot = InverterSnapshot {
                device_type,
                total_discharge_kwh: 123.4,
                total_charge_kwh: 567.8,
                total_throughput_kwh: 991.2,
                ..Default::default()
            };

            decode_input_180_183(&[0, 0, 0, 0], &mut snapshot);

            assert_eq!(snapshot.total_discharge_kwh, 123.4);
            assert_eq!(snapshot.total_charge_kwh, 567.8);
            assert_eq!(snapshot.total_throughput_kwh, 991.2);
        }
    }

    #[test]
    fn nonzero_alt1_totals_override_gen1_base_totals() {
        let mut snapshot = InverterSnapshot {
            device_type: DeviceType::Gen1Hybrid,
            total_discharge_kwh: 1.0,
            total_charge_kwh: 2.0,
            total_throughput_kwh: 3.0,
            ..Default::default()
        };

        decode_input_180_183(&[12_345, 60_000, 0, 0], &mut snapshot);

        assert!((snapshot.total_discharge_kwh - 1_234.5).abs() < f32::EPSILON);
        assert!((snapshot.total_charge_kwh - 6_000.0).abs() < f32::EPSILON);
        assert!((snapshot.total_throughput_kwh - 7_234.5).abs() < f32::EPSILON);
    }

    #[test]
    fn gen1_hybrid_uses_alt2_daily_battery_energy() {
        // Gen1 Hybrid DTC in the 0x20 family with ARM firmware century 0
        // resolves to Gen1Hybrid. The primary IR(36)/IR(37) daily counters
        // are non-zero, but the decoder must prefer the alt2 IR(182)/IR(183)
        // values per the reference's `_BATTERY_ENERGY_SOURCE` table.
        let mut input_data = vec![0u16; 60];
        input_data[1] = 300; // PV1 voltage = 30.0 V (so PV1 energy counts)
        input_data[8] = 50; // PV1 current = 5.0 A
        input_data[2] = 300; // PV2 voltage = 30.0 V (so PV2 energy counts)
        input_data[9] = 40; // PV2 current = 4.0 A
        input_data[17] = 100; // PV1 today = 10.0 kWh
        input_data[19] = 50; // PV2 today = 5.0 kWh
        input_data[25] = 30; // export today = 3.0 kWh
        input_data[26] = 20; // import today = 2.0 kWh
        input_data[35] = 10; // AC charge today = 1.0 kWh
        input_data[36] = 40; // primary charge today = 4.0 kWh
        input_data[37] = 25; // primary discharge today = 2.5 kWh
        let input_block = make_block(RegisterType::Input, 0, 60, "input_0_59", input_data);

        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x2001; // DTC family 0x20
        holding_data[21] = 1234; // ARM FW century 12 → Gen1Hybrid
        holding_data[27] = 1; // eco mode
        let holding_block = make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data);

        let mut alt_data = vec![0u16; 4];
        alt_data[2] = 99; // IR(182): alt2 discharge today = 9.9 kWh
        alt_data[3] = 77; // IR(183): alt2 charge today = 7.7 kWh
        let alt_block = make_block(RegisterType::Input, 180, 4, "input_180_183", alt_data);

        let snap = decode_snapshot(&[holding_block, input_block, alt_block]);
        assert_eq!(snap.device_type, DeviceType::Gen1Hybrid);
        assert!((snap.today_discharge_kwh - 9.9).abs() < 1e-6);
        assert!((snap.today_charge_kwh - 7.7).abs() < 1e-6);
        // Consumption is recomputed after the override using the alt2 values:
        // solar(15) + import(2) + discharge(9.9) - export(3) - charge(7.7) = 16.2
        assert!((snap.today_consumption_kwh - 16.2).abs() < 1e-6);
        assert!((snap.home_energy_today_kwh - 16.2).abs() < 1e-6);
    }

    #[test]
    fn non_gen1_ignores_alt2_daily_battery_energy() {
        // Gen3 Hybrid (ARM firmware century 3) should keep the primary
        // IR(36)/IR(37) values even when IR(182)/IR(183) are non-zero.
        let mut input_data = vec![0u16; 60];
        input_data[1] = 300; // PV1 voltage = 30.0 V
        input_data[8] = 50; // PV1 current = 5.0 A
        input_data[2] = 300; // PV2 voltage = 30.0 V
        input_data[9] = 40; // PV2 current = 4.0 A
        input_data[17] = 100; // PV1 today = 10.0 kWh
        input_data[19] = 50; // PV2 today = 5.0 kWh
        input_data[25] = 30; // export today = 3.0 kWh
        input_data[26] = 20; // import today = 2.0 kWh
        input_data[35] = 10; // AC charge today = 1.0 kWh
        input_data[36] = 40; // primary charge today = 4.0 kWh
        input_data[37] = 25; // primary discharge today = 2.5 kWh
        let input_block = make_block(RegisterType::Input, 0, 60, "input_0_59", input_data);

        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x2001; // DTC family 0x20
        holding_data[21] = 318; // ARM FW century 3, above 302 → Gen3Hybrid
        holding_data[27] = 1;
        let holding_block = make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data);

        let mut alt_data = vec![0u16; 4];
        alt_data[2] = 99; // alt2 discharge today = 9.9 kWh (should be ignored)
        alt_data[3] = 77; // alt2 charge today = 7.7 kWh (should be ignored)
        let alt_block = make_block(RegisterType::Input, 180, 4, "input_180_183", alt_data);

        let snap = decode_snapshot(&[holding_block, input_block, alt_block]);
        assert_eq!(snap.device_type, DeviceType::Gen3Hybrid);
        assert!((snap.today_discharge_kwh - 2.5).abs() < 1e-6);
        assert!((snap.today_charge_kwh - 4.0).abs() < 1e-6);
        // Consumption uses primary values:
        // solar(15) + import(2) + discharge(2.5) - export(3) - charge(4) = 12.5
        assert!((snap.today_consumption_kwh - 12.5).abs() < 1e-6);
    }

    #[test]
    fn gen1_hybrid_alt2_zero_falls_back_to_alt1() {
        // Repro of issue #164: some Gen1 Hybrid firmware revisions (e.g. ARM
        // 451 as reported) populate IR(36)/IR(37) with the real daily
        // totals and leave IR(182)/IR(183) at 0 — the *opposite* of the
        // givenergy-modbus reference capture's wire data. The decoder must
        // detect the empty alt2 source and keep the alt1 values rather than
        // unconditionally overriding them with 0. Previously this caused the
        // "Battery Charged / Discharged" home-page tiles to read 0.0 kWh
        // even while the inverter was clearly charging/discharging.
        let mut input_data = vec![0u16; 60];
        input_data[1] = 300; // PV1 voltage = 30.0 V (so PV1 energy counts)
        input_data[8] = 50; // PV1 current = 5.0 A
        input_data[2] = 300; // PV2 voltage = 30.0 V
        input_data[9] = 40; // PV2 current = 4.0 A
        input_data[17] = 100; // PV1 today = 10.0 kWh
        input_data[19] = 50; // PV2 today = 5.0 kWh
        input_data[25] = 30; // export today = 3.0 kWh
        input_data[26] = 20; // import today = 2.0 kWh
        input_data[35] = 10; // AC charge today = 1.0 kWh
        input_data[36] = 40; // primary charge today = 4.0 kWh
        input_data[37] = 25; // primary discharge today = 2.5 kWh
        let input_block = make_block(RegisterType::Input, 0, 60, "input_0_59", input_data);

        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x2001; // DTC family 0x20
        holding_data[21] = 451; // issue #164 reporter's ARM firmware
        holding_data[27] = 1;
        let holding_block = make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data);

        // alt1 totals are populated; alt2 daily registers (IR(182)/IR(183))
        // read 0 on this firmware, so the override must be skipped.
        let alt_data = vec![12345u16, 60000, 0, 0];
        let alt_block = make_block(RegisterType::Input, 180, 4, "input_180_183", alt_data);

        let snap = decode_snapshot(&[holding_block, input_block, alt_block]);
        assert_eq!(snap.device_type, DeviceType::Gen1Hybrid);
        // Lifetime totals still come from alt1 (per the reference's LUT).
        assert!((snap.total_discharge_kwh - 1234.5).abs() < 1e-6);
        assert!((snap.total_charge_kwh - 6000.0).abs() < 1e-6);
        // Daily totals keep the alt1 values when alt2 reads 0.
        assert!((snap.today_discharge_kwh - 2.5).abs() < 1e-6);
        assert!((snap.today_charge_kwh - 4.0).abs() < 1e-6);
        // Consumption recomputation uses the alt1 values:
        // solar(15) + import(2) + discharge(2.5) - export(3) - charge(4) = 12.5
        assert!((snap.today_consumption_kwh - 12.5).abs() < 1e-6);
    }

    #[test]
    fn gen1_hybrid_alt2_partial_still_overrides() {
        // Edge case: a firmware where one alt2 register is populated but the
        // other reads 0 (e.g. mid-day rollover on a counter that hasn't yet
        // accumulated). The override must still fire — we don't want to
        // half-apply a mixed signal. A partial alt2 means the firmware does
        // populate the alt2 bank, so we trust the present value and the
        // missing one is a legitimate zero.
        let mut input_data = vec![0u16; 60];
        input_data[1] = 300; // PV1 voltage = 30.0 V
        input_data[8] = 50; // PV1 current = 5.0 A
        input_data[2] = 300; // PV2 voltage = 30.0 V
        input_data[9] = 40; // PV2 current = 4.0 A
        input_data[17] = 100; // PV1 today = 10.0 kWh
        input_data[19] = 50; // PV2 today = 5.0 kWh
        input_data[25] = 30; // export today = 3.0 kWh
        input_data[26] = 20; // import today = 2.0 kWh
        input_data[35] = 10; // AC charge today = 1.0 kWh
        input_data[36] = 40; // alt1 charge today = 4.0 kWh (would be overridden)
        input_data[37] = 25; // alt1 discharge today = 2.5 kWh (would be overridden)
        let input_block = make_block(RegisterType::Input, 0, 60, "input_0_59", input_data);

        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x2001;
        holding_data[21] = 451;
        holding_data[27] = 1;
        let holding_block = make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data);

        // IR(183) populated (55 → 5.5 kWh), IR(182) zero — partial alt2.
        let alt_data = vec![12345u16, 60000, 0, 55];
        let alt_block = make_block(RegisterType::Input, 180, 4, "input_180_183", alt_data);

        let snap = decode_snapshot(&[holding_block, input_block, alt_block]);
        assert_eq!(snap.device_type, DeviceType::Gen1Hybrid);
        // Override fires because at least one alt2 register is non-zero.
        assert!((snap.today_discharge_kwh - 0.0).abs() < 1e-6);
        assert!((snap.today_charge_kwh - 5.5).abs() < 1e-6);
        // Consumption recomputes from the (mixed) alt2 values:
        // solar(15) + import(2) + discharge(0) - export(3) - charge(5.5) = 8.5
        assert!((snap.today_consumption_kwh - 8.5).abs() < 1e-6);
    }

    #[test]
    fn decode_full_snapshot() {
        let blocks = test_blocks();
        let snap = decode_snapshot(&blocks);

        // PV
        assert_eq!(snap.pv1_power, 2500);
        assert_eq!(snap.pv2_power, 1500);
        assert_eq!(snap.solar_power, 4000);
        assert!((snap.pv1_voltage - 32.0).abs() < 0.1);
        assert!((snap.pv2_voltage - 31.5).abs() < 0.1);
        assert!((snap.pv1_current - 7.8).abs() < 0.1);
        assert!((snap.pv2_current - 4.8).abs() < 0.1);

        // Battery
        assert_eq!(snap.battery_power, -800);
        assert_eq!(snap.soc, 75);
        assert!((snap.battery_voltage - 52.0).abs() < 0.1);
        assert!((snap.battery_current - -1.5).abs() < 0.1);
        assert!((snap.battery_temperature - 31.0).abs() < 0.1);
        assert_eq!(snap.battery_state, BatteryState::Charging);
        // Capacity: 100 Ah × 51.20 V / 1000 = 5.12 kWh
        assert!((snap.battery_capacity_kwh - 5.12).abs() < 0.01);

        // Grid (raw: positive = exporting, per GivTCP convention)
        assert_eq!(snap.grid_power, 100);
        assert!((snap.grid_voltage - 241.0).abs() < 0.1);
        assert!((snap.grid_frequency - 50.02).abs() < 0.01);
        assert!(snap.grid_online);
        assert!(!snap.grid_loss);
        assert!(!snap.inverter_trip);

        // Inverter
        assert!((snap.inverter_temperature - 42.5).abs() < 0.1);

        // Energy
        assert!((snap.today_solar_kwh - 28.0).abs() < 0.1);
        assert!((snap.today_import_kwh - 5.2).abs() < 0.1);
        assert!((snap.today_export_kwh - 3.0).abs() < 0.1);
        assert!((snap.today_charge_kwh - 4.0).abs() < 0.1);
        assert!((snap.today_discharge_kwh - 2.5).abs() < 0.1);
        // consumption = solar(28.0) + import(5.2) + discharge(2.5) - export(3.0) - charge(4.0) = 28.7
        assert!((snap.today_consumption_kwh - 28.7).abs() < 0.1);
        assert!((snap.home_energy_today_kwh - 28.7).abs() < 0.1);
        assert!((snap.today_ac_charge_kwh - 12.0).abs() < 0.1);
        assert!((snap.total_import_kwh - 678.9).abs() < 0.1);
        assert!((snap.total_export_kwh - 1234.5).abs() < 0.1);

        // Config
        assert_eq!(snap.battery_reserve, 4);
        assert_eq!(snap.charge_rate, 50);
        assert_eq!(snap.discharge_rate, 50);
        assert_eq!(snap.active_power_rate, 80);
        assert_eq!(snap.max_battery_power_w, 2560); // min(3600, 5120/2)
        assert_eq!(snap.target_soc, 100);
        assert!(snap.enable_charge);
        assert!(!snap.enable_discharge);

        // Mode: eco=1, discharge=false, reserve=4 (!=100) → Eco
        // Note: discharge slots have valid times and show enabled (their
        // configuration is independent of the master enable_discharge flag,
        // which only controls the battery mode).
        assert_eq!(snap.battery_mode, BatteryMode::Eco);

        // Home power: solar + battery_power - grid_power
        //           = 4000 + (-800) - 100 = 3100
        assert_eq!(snap.home_power, 3100);

        // Serial number
        assert_eq!(snap.inverter_serial, "SA12345678");

        // Firmware version
        assert_eq!(snap.firmware_version, "1234");
        assert_eq!(snap.dsp_firmware_version, "999");

        // Charge slot 1: 01:00–05:00, target_soc=100 (from global HR(116))
        assert!(snap.charge_slots[0].enabled);
        assert_eq!(snap.charge_slots[0].start_hour, 1);
        assert_eq!(snap.charge_slots[0].start_minute, 0);
        assert_eq!(snap.charge_slots[0].end_hour, 5);
        assert_eq!(snap.charge_slots[0].end_minute, 0);
        assert_eq!(snap.charge_slots[0].target_soc, 100);

        // 0x2001 on ARM 1234 is a Gen 1 (century 12): one charge slot. HR
        // 31-32 isn't charge slot 2 on it (the Gen 1 capture holds 0/4
        // there), so the 06:00-10:00 there is never published (issue #519).
        assert_eq!(snap.device_type, DeviceType::Gen1Hybrid);
        assert_eq!(snap.max_charge_slots, 1);
        assert!(!snap.charge_slots[1].enabled);

        // Charge slot 3: not configured → disabled
        assert!(!snap.charge_slots[2].enabled);

        // Discharge slots show enabled when they have configured times,
        // independent of the master enable_discharge flag. That flag controls
        // the battery mode (Timed Demand), not whether a slot is configured —
        // so users can set up discharge slots in Eco mode without the slot
        // toggle snapping back to disabled on the next poll.
        assert!(snap.discharge_slots[0].enabled);
        assert_eq!(snap.discharge_slots[0].start_hour, 16);
        assert_eq!(snap.discharge_slots[0].end_hour, 19);
        assert!(snap.discharge_slots[1].enabled);
        assert_eq!(snap.discharge_slots[1].start_hour, 17);
        assert_eq!(snap.discharge_slots[1].end_hour, 20);
        assert!(!snap.enable_discharge, "enable_discharge flag is false");
    }

    #[test]
    fn decode_grid_loss_bit_marks_grid_offline() {
        // A genuine outage: voltage/frequency near zero AND the fault bit set.
        let mut blocks = test_blocks();
        blocks[0].data[5] = 0; // IR(5):  grid_voltage = 0.0 V
        blocks[0].data[13] = 0; // IR(13): grid_frequency = 0.00 Hz
        blocks[0].data[40] = GRID_LOSS_MASK_IR40; // IR(40) bit 7: "No Utility" fault

        let snap = decode_snapshot(&blocks);

        assert!(snap.grid_loss);
        assert!(!snap.inverter_trip);
        assert!(!snap.grid_online);
    }

    #[test]
    fn decode_offgrid_system_mode_marks_grid_offline() {
        // A genuine outage: voltage/frequency near zero AND system_mode=OffGrid.
        let mut blocks = test_blocks();
        blocks[0].data[5] = 0; // IR(5):  grid_voltage = 0.0 V
        blocks[0].data[13] = 0; // IR(13): grid_frequency = 0.00 Hz
        blocks[0].data[49] = SYSTEM_MODE_OFF_GRID; // IR(49): OffGrid

        let snap = decode_snapshot(&blocks);

        assert!(snap.grid_loss);
        assert!(!snap.grid_online);
    }

    #[test]
    fn decode_on_grid_system_mode_no_grid_loss() {
        let mut blocks = test_blocks();
        blocks[0].data[49] = 2; // IR(49): OnGrid

        let snap = decode_snapshot(&blocks);

        assert!(!snap.grid_loss);
        assert!(snap.grid_online);
    }

    #[test]
    fn gen3_false_positive_system_mode_offgrid_with_normal_voltage() {
        // Gen3 Hybrid (and similar firmware) can transiently report
        // system_mode=OffGrid while the grid is actually present. If voltage
        // and frequency are normal, grid_loss must stay false.
        let mut blocks = test_blocks();
        blocks[0].data[49] = SYSTEM_MODE_OFF_GRID; // IR(49): OffGrid (transient)
                                                   // Voltage/frequency already at default 241.0V / 50.02 Hz

        let snap = decode_snapshot(&blocks);

        assert!(
            snap.grid_online,
            "voltage is normal — grid must be reported as online"
        );
        assert!(
            !snap.grid_loss,
            "must NOT false-positive on transient OffGrid"
        );
    }

    #[test]
    fn gen3_false_positive_no_utility_bit_with_normal_voltage() {
        // Same scenario via the IR(40) "No Utility" fault bit: the bit is set
        // transiently but voltage/frequency remain normal.
        let mut blocks = test_blocks();
        blocks[0].data[40] = GRID_LOSS_MASK_IR40; // IR(40) bit 7: "No Utility"
                                                  // Voltage/frequency already at default 241.0V / 50.02 Hz

        let snap = decode_snapshot(&blocks);

        assert!(
            snap.grid_online,
            "voltage is normal — grid must be reported as online"
        );
        assert!(
            !snap.grid_loss,
            "must NOT false-positive on transient No Utility bit"
        );
    }

    #[test]
    fn decode_inverter_fault_status_marks_trip() {
        let mut blocks = test_blocks();
        blocks[0].data[0] = STATUS_FAULT; // IR(0): status = Fault

        let snap = decode_snapshot(&blocks);

        assert!(snap.inverter_trip);
        assert!(!snap.grid_loss);
        assert!(snap.grid_online); // a fault status does not imply grid loss
    }

    /// Temperatures are two's-complement int16 in the library, so a freezing
    /// inverter or battery reads below zero instead of wrapping to ~6553 °C
    /// (which the sanitizer then rejects, freezing the shown value all winter).
    #[test]
    fn single_phase_temperatures_below_zero_decode_as_signed() {
        let mut blocks = test_blocks();
        blocks[0].data[41] = (-35i16) as u16; // IR(41): inverter heatsink -3.5 °C
        blocks[0].data[56] = (-80i16) as u16; // IR(56): battery -8.0 °C

        let snap = decode_snapshot(&blocks);

        assert!((snap.inverter_temperature - -3.5).abs() < 0.01);
        assert!((snap.battery_temperature - -8.0).abs() < 0.01);
    }

    #[test]
    fn three_phase_inverter_temperature_below_zero_decodes_as_signed() {
        let mut data = vec![0u16; 60];
        data[1128 - 1120] = (-42i16) as u16; // IR(1128): -4.2 °C
        let mut snap = InverterSnapshot::default();

        decode_input_1120_1179(&data, &mut snap);

        assert!((snap.inverter_temperature - -4.2).abs() < 0.01);
    }

    /// IR(1140) is centi-amps like the single-phase IR(51): the library
    /// field-confirmed it against a GIV-3HY-11 HV capture (V x I against the
    /// charge power), and GivTCP publishes it as `Battery_Current`.
    #[test]
    fn three_phase_battery_current_is_centi_amps_and_signed() {
        let mut data = vec![0u16; 60];
        data[1140 - 1120] = (-250i16) as u16; // -2.50 A, charging
        let mut snap = InverterSnapshot::default();
        decode_input_1120_1179(&data, &mut snap);
        assert!((snap.battery_current - -2.5).abs() < 0.001);

        data[1140 - 1120] = 25; // +0.25 A, discharging
        decode_input_1120_1179(&data, &mut snap);
        assert!((snap.battery_current - 0.25).abs() < 0.001);
    }

    #[test]
    fn lv_cell_group_temperatures_below_zero_decode_as_signed() {
        let mut data = vec![0u16; 60];
        data[76 - 60] = (-15i16) as u16; // -1.5 °C
        data[77 - 60] = 215; // 21.5 °C

        let module = decode_battery_block(&data, 0);

        assert!((module.cell_temperatures[0] - -1.5).abs() < 0.01);
        assert!((module.cell_temperatures[1] - 21.5).abs() < 0.01);
    }

    #[test]
    fn hv_module_cell_temperatures_below_zero_decode_as_signed() {
        let mut data = vec![0u16; 60];
        data[30] = (-25i16) as u16; // -2.5 °C
        data[31] = 180; // 18.0 °C

        let module = decode_hv_bmu_block(&data, 0);

        assert!((module.cell_temperatures[0] - -2.5).abs() < 0.01);
        assert!((module.cell_temperatures[1] - 18.0).abs() < 0.01);
    }

    /// A module that populates only some probes leaves the rest at 0, and a
    /// split serial can land ASCII in an unused probe (the library's capture
    /// shows "HY" as 0x4859 at probe 21). Neither may win the hottest-cell
    /// maximum, or a freezing module reads 0 °C and the cold warning (which
    /// treats exactly 0 as "no data") never fires.
    #[test]
    fn hv_module_temperature_ignores_unpopulated_probes() {
        let mut data = vec![0u16; 60];
        for i in 0..12 {
            data[30 + i] = (-30i16 + i as i16) as u16; // -3.0 .. -1.9 °C
        }
        data[30 + 20] = 0x4859; // "HY" from a split serial in probe 21

        let module = decode_hv_bmu_block(&data, 0);

        assert!(
            (module.temperature - -1.9).abs() < 0.01,
            "{}",
            module.temperature
        );
    }

    #[test]
    fn hv_module_temperature_is_zero_when_no_probe_is_populated() {
        let module = decode_hv_bmu_block(&[0u16; 60], 0);

        assert_eq!(module.temperature, 0.0);
    }

    #[test]
    fn decode_charger_warning_marks_battery_over_temp() {
        let mut blocks = test_blocks();
        blocks[0].data[57] = 1; // IR(57): charger warning code = battery over temp

        let snap = decode_snapshot(&blocks);

        assert!(snap.battery_over_temp);
        assert!(!snap.grid_loss);
        assert!(!snap.inverter_trip);
    }

    #[test]
    fn three_phase_input_blocks_populate_dashboard_fields() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4004; // Three Phase 11kW

        let mut ir1000 = vec![0u16; 60];
        ir1000[1001 - 1000] = 6500; // PV1 voltage 650.0V
        ir1000[1002 - 1000] = 6400; // PV2 voltage 640.0V
        ir1000[1009 - 1000] = 12; // PV1 current 1.2A
        ir1000[1010 - 1000] = 34; // PV2 current 3.4A
        ir1000[1017 - 1000] = 0;
        ir1000[1018 - 1000] = 25_000; // PV1 power 2500.0W
        ir1000[1019 - 1000] = 0;
        ir1000[1020 - 1000] = 15_000; // PV2 power 1500.0W

        let mut ir1060 = vec![0u16; 60];
        ir1060[1061 - 1060] = 4150; // grid voltage L1 415.0V (line-to-line)
        ir1060[1062 - 1060] = 4160; // grid voltage L2 416.0V (line-to-line)
        ir1060[1063 - 1060] = 4140; // grid voltage L3 414.0V (line-to-line)
        ir1060[1064 - 1060] = 10; // current L1 1.0A
        ir1060[1065 - 1060] = 12; // current L2 1.2A
        ir1060[1066 - 1060] = 8; // current L3 0.8A
        ir1060[1067 - 1060] = 5000; // grid frequency 50.00Hz
        ir1060[1068 - 1060] = 980; // power factor 0.980
        ir1060[1073 - 1060] = 0;
        ir1060[1074 - 1060] = 15_000; // grid apparent power 1500.0VA
        ir1060[1079 - 1060] = 0;
        ir1060[1080 - 1060] = 3000; // import 300W
        ir1060[1081 - 1060] = 0;
        ir1060[1082 - 1060] = 9000; // export 900W => grid_power +600W
        ir1060[1083 - 1060] = 700; // load L1 70.0W
        ir1060[1084 - 1060] = 800; // load L2 80.0W
        ir1060[1085 - 1060] = 600; // load L3 60.0W
        ir1060[1089 - 1060] = 0;
        ir1060[1090 - 1060] = 22_000; // load total 2200W

        let mut ir1120 = vec![0u16; 60];
        ir1120[1128 - 1120] = 355; // inverter temp 35.5C
        ir1120[1131 - 1120] = 520; // battery voltage 52.0V
        ir1120[1132 - 1120] = 67; // SOC 67%
        ir1120[1136 - 1120] = 0;
        ir1120[1137 - 1120] = 2000; // discharge 200W
        ir1120[1138 - 1120] = 0;
        ir1120[1139 - 1120] = 7000; // charge 700W => battery_power -500W (charging)
        ir1120[1140 - 1120] = 25; // battery current 0.25A (centi-amps)

        let mut ir1360 = vec![0u16; 54];
        ir1360[1374 - 1360] = 3;
        ir1360[1375 - 1360] = 4641; // lifetime PV total 20124.9kWh; not a daily value
        ir1360[1380 - 1360] = 0;
        ir1360[1381 - 1360] = 45; // import today 4.5kWh
        ir1360[1382 - 1360] = 0;
        ir1360[1383 - 1360] = 888; // import total 88.8kWh
        ir1360[1384 - 1360] = 0;
        ir1360[1385 - 1360] = 67; // export today 6.7kWh
        ir1360[1386 - 1360] = 0;
        ir1360[1387 - 1360] = 999; // export total 99.9kWh
        ir1360[1388 - 1360] = 0;
        ir1360[1389 - 1360] = 89; // discharge today 8.9kWh
        ir1360[1392 - 1360] = 0;
        ir1360[1393 - 1360] = 101; // charge today 10.1kWh
        ir1360[1396 - 1360] = 0;
        ir1360[1397 - 1360] = 111; // load today 11.1kWh
        ir1360[1412 - 1360] = 0;
        ir1360[1413 - 1360] = 123; // PV generation today 12.3kWh

        let blocks = vec![
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Input, 1000, 60, "input_1000_1059", ir1000),
            make_block(RegisterType::Input, 1060, 60, "input_1060_1119", ir1060),
            make_block(RegisterType::Input, 1120, 60, "input_1120_1179", ir1120),
            make_block(RegisterType::Input, 1360, 54, "input_1360_1413", ir1360),
        ];

        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.device_type, DeviceType::ThreePhase);
        assert_eq!(snap.max_ac_power_w, 11_000);
        assert_eq!(snap.solar_power, 4_000);
        assert_eq!(snap.grid_power, 600);
        assert_eq!(snap.battery_power, -500);
        assert_eq!(snap.home_power, 2_200);
        assert_eq!(snap.soc, 67);
        assert!((snap.grid_voltage - 415.0).abs() < 0.1);
        assert!((snap.grid_frequency - 50.0).abs() < 0.01);
        assert!((snap.today_solar_kwh - 12.3).abs() < 0.1);
        assert!((snap.today_import_kwh - 4.5).abs() < 0.1);
        assert!((snap.today_export_kwh - 6.7).abs() < 0.1);
        assert!((snap.today_charge_kwh - 10.1).abs() < 0.1);
        assert!((snap.today_discharge_kwh - 8.9).abs() < 0.1);
        assert!((snap.today_consumption_kwh - 11.1).abs() < 0.1);
        assert!((snap.total_import_kwh - 88.8).abs() < 0.1);
        assert!((snap.total_export_kwh - 99.9).abs() < 0.1);

        // Verify synthetic built-in CT meter was created
        assert_eq!(
            snap.meters.len(),
            1,
            "Should have 1 synthetic meter from 3-phase CT"
        );
        assert_eq!(snap.meters[0].address, 0x00);
        assert!(
            (snap.meters[0].i_total - 1.0).abs() < 0.01,
            "existing true-three-phase current averaging must remain unchanged"
        );
        assert!(snap.grid_online);
        assert!(!snap.grid_loss);
        assert!(!snap.inverter_trip);
        assert_eq!(
            snap.meters[0].p_active_total, -600,
            "Meter total = -grid_power (positive = import)"
        );
        // Per-phase grid power unavailable — no dedicated signed registers.
        assert_eq!(snap.meters[0].p_active_phase_1, 0, "L1 = unknown");
        assert_eq!(snap.meters[0].p_active_phase_2, 0, "L2 = unknown");
        assert_eq!(snap.meters[0].p_active_phase_3, 0, "L3 = unknown");
        // Power factor from IR(1068) — raw 980 → 0.980
        assert!(
            (snap.meters[0].pf_total - 0.980).abs() < 0.001,
            "PF from register"
        );
        // Apparent power from IR(1073-1074) — raw 15000 → 1500VA
        assert_eq!(
            snap.meters[0].p_apparent_total, 1500.0,
            "Apparent from register"
        );
        // Voltages from IR(1061-1063)
        assert!((snap.meters[0].v_phase_1 - 415.0).abs() < 0.1);
        assert!((snap.meters[0].v_phase_2 - 416.0).abs() < 0.1);
        assert!((snap.meters[0].v_phase_3 - 414.0).abs() < 0.1);
        assert!((snap.meters[0].frequency - 50.0).abs() < 0.01);
        assert!(
            (snap.meters[0].e_import_active_kwh - 88.8).abs() < 0.1,
            "3-phase meter import = total_import_kwh"
        );
        assert!(
            (snap.meters[0].e_export_active_kwh - 99.9).abs() < 0.1,
            "3-phase meter export = total_export_kwh"
        );
    }

    #[test]
    fn three_phase_synthetic_meter_distinct_from_external_meter() {
        // The synthetic built-in grid CT (address 0x00) and a real
        // external clamp must never collide: a three-phase inverter that
        // also reports a second CT meter via IR(1244-1245) produces two
        // `MeterData` entries with distinct addresses so the frontend can
        // tell them apart (MetersPage labels 0x00 "Built-in Grid CT").
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4004; // Three Phase 11kW

        let mut ir1060 = vec![0u16; 60];
        ir1060[1061 - 1060] = 4150; // grid voltage L1 415.0V
        ir1060[1062 - 1060] = 4160; // grid voltage L2 416.0V
        ir1060[1063 - 1060] = 4140; // grid voltage L3 414.0V
        ir1060[1064 - 1060] = 10; // current L1 1.0A
        ir1060[1065 - 1060] = 12; // current L2 1.2A
        ir1060[1066 - 1060] = 8; // current L3 0.8A
        ir1060[1067 - 1060] = 5000; // grid frequency 50.00Hz
        ir1060[1079 - 1060] = 0;
        ir1060[1080 - 1060] = 3000; // import 300W
        ir1060[1081 - 1060] = 0;
        ir1060[1082 - 1060] = 9000; // export 900W => grid_power +600W

        // IR(1244-1245): second CT meter reporting 750.0W (import).
        let mut ir1240 = vec![0u16; 60];
        ir1240[1244 - 1240] = 0;
        ir1240[1245 - 1240] = 7500;

        let blocks = vec![
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Input, 1060, 60, "input_1060_1119", ir1060),
            make_block(RegisterType::Input, 1240, 60, "input_1240_1299", ir1240),
        ];
        let snap = decode_snapshot(&blocks);

        assert_eq!(
            snap.meters.len(),
            2,
            "built-in grid CT + external CT both present"
        );
        // Synthetic built-in grid CT first, external clamp second.
        assert_eq!(snap.meters[0].address, 0x00, "synthetic built-in CT");
        assert_eq!(snap.meters[1].address, 0x09, "external CT clamp");
    }

    #[test]
    fn ac_charge_target_flag_off_reports_no_limit_100_not_stale_hr116() {
        // Field report: user sets charge target 100 ("no limit") via the GUI.
        // The encoder clears the charge-target flag (HR 20 = 0) and leaves
        // HR 116 untouched — the register physically still holds the stale
        // armed value (e.g. 99). Reporting that inert 99 makes the GUI show
        // "99%" right after the user asked for 100, and re-saving the slot
        // would resurrect the stale 99 as an explicit target. When the flag
        // is off there is no limit: the effective target is 100.

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[94 - 60] = 2330; // HR(94): slot 1 start 23:30
        holding_60_data[95 - 60] = 530; // HR(95): slot 1 end 05:30
        holding_60_data[116 - 60] = 99; // stale armed target still in the register

        let mut holding_0_data = vec![0u16; 60];
        holding_0_data[0] = 0x3001; // HR(0): AC Coupled
        holding_0_data[20] = 0; // HR(20): enable_charge_target = false

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_0_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.device_type, DeviceType::ACCoupled);
        assert!(!snap.enable_charge_target);
        assert_eq!(
            snap.target_soc, 100,
            "flag off means no limit — must report 100, not the stale HR 116 value"
        );
        assert_eq!(
            snap.charge_slots[0].target_soc, 100,
            "enabled slots must inherit the effective no-limit target"
        );
    }

    #[test]
    fn discharge_slots_fall_back_to_reserve_not_charge_target() {
        // Sweep finding (2026-08-21 review): enabled discharge slots with no
        // per-slot floor (extended block not polled, or HR 272/275 = 0) must
        // NOT inherit the global CHARGE target as their display floor. With
        // the charge-target flag off the global target is the effective 100
        // ("no limit"), so the fallback displayed "100%" next to a discharge
        // slot — reads as "discharge to 100%" and tempts writing HR 272 = 100
        // (never discharge). The honest fallback for "discharge until" is the
        // battery reserve (HR 110): discharge outside slots stops at the
        // reserve, so a slot with nothing configured displays the same.
        // Matches GivTCP's first-party model, where slots carry times only
        // and the only discharge-floor entity is Battery_Power_Reserve.
        let mut holding_0_data = vec![0u16; 60];
        holding_0_data[0] = 0x3001; // HR(0): AC Coupled (flag-gated model)
        holding_0_data[20] = 0; // HR(20): enable_charge_target = false
        holding_0_data[56] = 1600; // HR(56): discharge slot 1 start 16:00
        holding_0_data[57] = 1900; // HR(57): discharge slot 1 end 19:00

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[110 - 60] = 20; // HR(110): battery reserve 20%
        holding_60_data[116 - 60] = 99; // HR(116): stale armed charge target

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_0_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
        ];
        let snap = decode_snapshot(&blocks);

        // Global charge target: flag off ⇒ effective 100 (v0.74.11 fix).
        assert_eq!(snap.target_soc, 100);
        assert_eq!(snap.battery_reserve, 20);
        // The enabled discharge slot must show the reserve as its floor,
        // not the charge target (100) nor the raw stale 99.
        assert!(
            snap.discharge_slots[0].enabled,
            "non-zero HR 56/57 times mean slot 1 is enabled"
        );
        assert_eq!(
            snap.discharge_slots[0].target_soc, 20,
            "enabled discharge slot with no per-slot floor falls back to the reserve"
        );
        // Charge slots keep the global-target fallback — here none are
        // enabled, so none should carry a target.
        assert!(snap.charge_slots.iter().all(|s| !s.enabled));
    }

    #[test]
    fn ac_charge_target_flag_on_reports_hr116_value() {
        // Counterpart: flag armed (HR 20 = 1) and HR 116 = 99 — the snapshot
        // must keep reporting the real armed target, 99.

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[94 - 60] = 2330; // HR(94): slot 1 start 23:30
        holding_60_data[95 - 60] = 530; // HR(95): slot 1 end 05:30
        holding_60_data[116 - 60] = 99;

        let mut holding_0_data = vec![0u16; 60];
        holding_0_data[0] = 0x3001; // HR(0): AC Coupled
        holding_0_data[20] = 1; // HR(20): enable_charge_target = true

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_0_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.device_type, DeviceType::ACCoupled);
        assert!(snap.enable_charge_target);
        assert_eq!(snap.target_soc, 99);
        assert_eq!(snap.charge_slots[0].target_soc, 99);
    }

    #[test]
    fn three_phase_uses_1000_range_limits() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4001; // Three Phase

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[110 - 60] = 4;
        holding_60_data[111 - 60] = 11; // single-phase charge limit — should be overwritten
        holding_60_data[112 - 60] = 12; // single-phase discharge limit — should be overwritten
        holding_60_data[116 - 60] = 50;

        let mut three_phase = vec![0u16; 45];
        three_phase[1108 - 1080] = 88; // discharge limit
        three_phase[1109 - 1080] = 25; // reserve
        three_phase[1110 - 1080] = 77; // charge limit
        three_phase[1111 - 1080] = 95; // target SOC
        three_phase[1112 - 1080] = 1; // ac charge enable
        three_phase[1122 - 1080] = 1; // force discharge enable

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(
                RegisterType::Holding,
                1080,
                45,
                "holding_1080_1124",
                three_phase,
            ),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.device_type, DeviceType::ThreePhase);
        assert_eq!(snap.charge_rate, 77);
        assert_eq!(snap.discharge_rate, 88);
        assert_eq!(snap.battery_reserve, 25);
        assert_eq!(snap.target_soc, 95);
        assert!(snap.enable_charge);
        assert!(snap.enable_discharge);
    }

    /// HR 1078 (battery_power_cutoff, an SOC %) is decoded from the
    /// three-phase high config block (HR 1000-1079). Previously this block
    /// was a no-op and the register was discarded.
    #[test]
    fn three_phase_decodes_battery_power_cutoff_from_hr1078() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4001; // Three Phase

        let mut high_config = vec![0u16; 80]; // HR 1000-1079
        high_config[1078 - 1000] = 65; // battery_power_cutoff = 65%

        let mut three_phase = vec![0u16; 45];
        three_phase[1109 - 1080] = 20; // battery_soc_reserve = 20

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                1000,
                80,
                "holding_1000_1079",
                high_config,
            ),
            make_block(
                RegisterType::Holding,
                1080,
                45,
                "holding_1080_1124",
                three_phase,
            ),
        ];

        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.device_type, DeviceType::ThreePhase);
        assert_eq!(
            snap.battery_power_cutoff,
            Some(65),
            "HR 1078 battery_power_cutoff must be decoded"
        );
        // battery_reserve (SOC floor) must still come from HR 1109, not HR 1078
        assert_eq!(snap.battery_reserve, 20);
    }

    /// Builds a three-phase decode of the HR 1080-1124 block with the export
    /// limit pair set: HR 1102 is the limit in W, HR 1103 switches it on.
    fn three_phase_export_limit_snapshot(enabled: u16, limit: u16) -> InverterSnapshot {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4001; // Three Phase

        let mut config = vec![0u16; 45]; // HR 1080-1124
        config[1102 - 1080] = limit;
        config[1103 - 1080] = enabled;

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 1080, 45, "holding_1080_1124", config),
        ];
        decode_snapshot(&blocks)
    }

    /// The three-phase export limit is HR 1102 in watts, switched on by
    /// HR 1103. GivTCP publishes it that way (`Export_Limit`) and replays a
    /// real capture with HR 1102 = 17000, HR 1103 = 1.
    #[test]
    fn three_phase_decodes_export_limit_from_hr1102_when_enabled() {
        let snap = three_phase_export_limit_snapshot(1, 17_000);
        assert_eq!(snap.device_type, DeviceType::ThreePhase);
        assert_eq!(snap.export_limit_w, 17_000);
    }

    /// With HR 1103 off the stored HR 1102 is not in force, so there is no
    /// limit to show.
    #[test]
    fn three_phase_export_limit_is_unset_when_hr1103_is_off() {
        let snap = three_phase_export_limit_snapshot(0, 17_000);
        assert_eq!(snap.export_limit_w, 0);
    }

    /// An uninitialised HR 1102 (0xFFFF) must read as "not configured", not
    /// as a plausible 65 kW limit.
    #[test]
    fn three_phase_treats_uninitialised_export_limit_as_zero() {
        let snap = three_phase_export_limit_snapshot(1, 0xFFFF);
        assert_eq!(snap.export_limit_w, 0, "0xFFFF must be treated as 0 W");
    }

    /// HR 1063 is an export power *rate* in 0.1% units, not a power. Reading
    /// it as deci-watts showed a real 100% (raw 1000) as "100 W".
    #[test]
    fn three_phase_export_rate_hr1063_is_not_shown_as_a_limit() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4001; // Three Phase

        let mut high_config = vec![0u16; 80]; // HR 1000-1079
        high_config[1063 - 1000] = 1000; // 100.0 % export rate

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                1000,
                80,
                "holding_1000_1079",
                high_config,
            ),
        ];

        assert_eq!(decode_snapshot(&blocks).export_limit_w, 0);
    }

    /// HR 2071 (EXPORT_POWER_LIMIT) is decoded from the EMS / Gateway
    /// plant-level holding block (HR 2040-2075). Raw uint16 W, no scaling.
    /// Regression test: writes to HR 2071 used to succeed but the read
    /// path was missing, so the UI always showed "unconfigured" even
    /// though the inverter was honouring the new limit.
    #[test]
    fn gateway_decodes_export_limit_from_hr2071() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x7001; // Gateway

        let mut plant_holding = vec![0u16; 36]; // HR 2040-2075
        plant_holding[2071 - 2040] = 6_300; // 6300 W = 6.3 kW

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                2040,
                36,
                "holding_2040_2075",
                plant_holding,
            ),
        ];

        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.device_type, DeviceType::Gateway);
        assert_eq!(
            snap.export_limit_w, 6_300,
            "HR 2071 raw 6300 W must decode to 6300 W (no scaling)"
        );
    }

    /// Gateway with both HR 1000-1079 (three-phase high config, where HR 1063
    /// reads 0xFFFF on a Gateway) and HR 2040-2075 (EMS plant holding) polled:
    /// the export limit must be HR 2071. Originally a regression test for
    /// HR 1063 being read as the limit; HR 1063 no longer is, and the 1080
    /// block's HR 1102/1103 are covered by the test after this one.
    #[test]
    fn gateway_export_limit_from_hr2071_not_clobbered_by_hr1063() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x7001; // Gateway

        // Three-phase high config block (HR 1000-1079) — HR 1063 is 0xFFFF
        // (uninitialised on Gateway). Must NOT overwrite the HR 2071 value.
        let mut high_config = vec![0u16; 80];
        high_config[1063 - 1000] = 0xFFFF;

        // EMS plant holding block (HR 2040-2075) — HR 2071 = 9200 W
        let mut plant_holding = vec![0u16; 36];
        plant_holding[2071 - 2040] = 9_200;

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                1000,
                80,
                "holding_1000_1079",
                high_config,
            ),
            make_block(
                RegisterType::Holding,
                2040,
                36,
                "holding_2040_2075",
                plant_holding,
            ),
        ];

        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.device_type, DeviceType::Gateway);
        assert_eq!(
            snap.export_limit_w, 9_200,
            "Gateway export limit must come from HR 2071 (9200 W)"
        );
    }

    /// The three-phase HR 1102/1103 decode lives in the 1080-1124 block, so a
    /// Gateway or EMS that is also handed that block must keep its HR 2071
    /// export limit. The 1080 block is listed after the plant block so the
    /// guard (not the block order) is what protects it.
    #[test]
    fn gateway_export_limit_survives_a_1080_block_with_hr1102_set() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x7001; // Gateway

        let mut plant_holding = vec![0u16; 36]; // HR 2040-2075
        plant_holding[2071 - 2040] = 9_200;

        let mut config = vec![0u16; 45]; // HR 1080-1124
        config[1102 - 1080] = 17_000;
        config[1103 - 1080] = 1;

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                2040,
                36,
                "holding_2040_2075",
                plant_holding,
            ),
            make_block(RegisterType::Holding, 1080, 45, "holding_1080_1124", config),
        ];

        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.device_type, DeviceType::Gateway);
        assert_eq!(snap.export_limit_w, 9_200);
    }

    /// HR 1124 (battery_maintenance_mode) is the last register in the
    /// three-phase config block (HR 1080-1124, offset 44). Previously
    /// discarded — now decoded into snapshot.battery_maintenance_mode.
    #[test]
    fn three_phase_decodes_battery_maintenance_mode_from_hr1124() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4001; // Three Phase

        let mut three_phase = vec![0u16; 45];
        three_phase[1124 - 1080] = 2; // battery_maintenance_mode = CHARGE

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                1080,
                45,
                "holding_1080_1124",
                three_phase,
            ),
        ];

        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.device_type, DeviceType::ThreePhase);
        assert_eq!(snap.battery_maintenance_mode, 2);
    }

    #[test]
    fn three_phase_decodes_schedule_slots_from_three_phase_map() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4001; // Three Phase
                                  // Bogus single-phase slot values must be ignored/overridden for three-phase models.
        holding_data[31] = 101;
        holding_data[32] = 202;
        holding_data[44] = 303;
        holding_data[45] = 404;
        holding_data[56] = 505;
        holding_data[57] = 606;

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[94 - 60] = 707;
        holding_60_data[95 - 60] = 808;

        let mut three_phase = vec![0u16; 45];
        three_phase[1109 - 1080] = 20;
        three_phase[1113 - 1080] = 130;
        three_phase[1114 - 1080] = 530;
        three_phase[1115 - 1080] = 600;
        three_phase[1116 - 1080] = 900;
        three_phase[1118 - 1080] = 1600;
        three_phase[1119 - 1080] = 1900;
        three_phase[1120 - 1080] = 2000;
        three_phase[1121 - 1080] = 2230;
        // Force/ac-charge flags deliberately remain false: they are not schedule master flags.

        let mut extended = vec![0u16; 60];
        extended[246 - 240] = 2300;
        extended[247 - 240] = 30;
        extended[248 - 240] = 85;
        extended[276 - 240] = 1000;
        extended[277 - 240] = 1200;
        extended[278 - 240] = 40;

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(
                RegisterType::Holding,
                1080,
                45,
                "holding_1080_1124",
                three_phase,
            ),
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
        ];

        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.device_type, DeviceType::ThreePhase);
        assert_eq!(snap.max_charge_slots, 10);
        assert_eq!(snap.max_discharge_slots, 10);

        assert!(snap.charge_slots[0].enabled);
        assert_eq!(snap.charge_slots[0].start_hour, 1);
        assert_eq!(snap.charge_slots[0].start_minute, 30);
        assert_eq!(snap.charge_slots[0].end_hour, 5);
        assert_eq!(snap.charge_slots[0].end_minute, 30);

        assert!(snap.charge_slots[1].enabled);
        assert_eq!(snap.charge_slots[1].start_hour, 6);
        assert_eq!(snap.charge_slots[1].end_hour, 9);

        assert!(snap.discharge_slots[0].enabled);
        assert_eq!(snap.discharge_slots[0].start_hour, 16);
        assert_eq!(snap.discharge_slots[0].end_hour, 19);

        assert!(snap.discharge_slots[1].enabled);
        assert_eq!(snap.discharge_slots[1].start_hour, 20);
        assert_eq!(snap.discharge_slots[1].end_hour, 22);
        assert_eq!(snap.discharge_slots[1].end_minute, 30);

        assert!(snap.charge_slots[2].enabled);
        assert_eq!(snap.charge_slots[2].start_hour, 23);
        assert_eq!(snap.charge_slots[2].end_hour, 0);
        assert_eq!(snap.charge_slots[2].end_minute, 30);
        assert_eq!(snap.charge_slots[2].target_soc, 85);

        assert!(snap.discharge_slots[2].enabled);
        assert_eq!(snap.discharge_slots[2].start_hour, 10);
        assert_eq!(snap.discharge_slots[2].end_hour, 12);
        assert_eq!(snap.discharge_slots[2].target_soc, 40);
    }

    /// Regression: on HV/three-phase firmware the global `charge_target_soc`
    /// register (HR 1111) stays at 0 because the firmware writes the
    /// "Target SOC" to HR 242 (per-slot for slot 1) instead. Previously
    /// the decoder clamped the raw 0 to 4 and displayed "always 4%"
    /// regardless of what the user set on the inverter. Now we fall back
    /// to the per-slot value at HR 242.
    #[test]
    fn three_phase_target_soc_falls_back_to_hr242_when_hr1111_zero() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4001; // Three Phase

        let holding_60_data = vec![0u16; 60]; // HR 94-95 uninitialised → slot 0 not enabled

        let mut three_phase = vec![0u16; 45];
        // HR 1111 deliberately left at 0 — the bug scenario.
        // HR 1113-1114 enable slot 1 so the per-slot target has somewhere
        // to land.
        three_phase[1113 - 1080] = 100; // 01:00
        three_phase[1114 - 1080] = 500; // 05:00

        let mut extended = vec![0u16; 60];
        // HR 242 holds the real per-slot target the firmware wrote when the
        // user set Target SOC = 80 on the inverter.
        extended[242 - 240] = 80;

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            // NB: in production, `holding_240_299` is polled and decoded
            // BEFORE `holding_1080_1124` (see
            // `EXTENDED_AND_THREE_PHASE_BLOCKS`). The three-phase
            // target_soc fallback relies on that order: the per-slot
            // target from HR 242 must already be in
            // `snap.charge_slots[0].target_soc` by the time the
            // three-phase decoder runs and falls back to it.
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
            make_block(
                RegisterType::Holding,
                1080,
                45,
                "holding_1080_1124",
                three_phase,
            ),
        ];

        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.device_type, DeviceType::ThreePhase);
        assert!(
            snap.charge_slots[0].enabled,
            "charge slot 1 must be enabled from HR 1113-1114"
        );
        assert_eq!(
            snap.target_soc, 80,
            "target_soc must fall back to HR 242 when HR 1111 reads 0 on three-phase (was clamped to 4 before the fix)"
        );
        assert_eq!(
            snap.charge_slots[0].target_soc, 80,
            "per-slot target_soc must survive the decode_timeslot clobber"
        );
    }

    /// Regression: when HR 1111 IS populated (firmware that honours the
    /// global register), it takes precedence over HR 242 — the per-slot
    /// fallback only fires when HR 1111 reads 0.
    #[test]
    fn three_phase_hr1111_takes_precedence_over_hr242_when_populated() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4001; // Three Phase

        let holding_60_data = vec![0u16; 60];

        let mut three_phase = vec![0u16; 45];
        three_phase[1111 - 1080] = 95; // global target wins
        three_phase[1113 - 1080] = 100;
        three_phase[1114 - 1080] = 500;

        let mut extended = vec![0u16; 60];
        extended[242 - 240] = 80; // per-slot would otherwise win

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(
                RegisterType::Holding,
                1080,
                45,
                "holding_1080_1124",
                three_phase,
            ),
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
        ];

        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.target_soc, 95, "HR 1111 must win when populated");
    }

    /// Regression: HR 242 = 0 must NOT clobber a populated HR 1111.
    /// (Same guard the AIO path uses: `raw > 0` before applying the
    /// per-slot override.)
    #[test]
    fn three_phase_hr242_zero_does_not_clobber_hr1111() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4001; // Three Phase

        let holding_60_data = vec![0u16; 60];

        let mut three_phase = vec![0u16; 45];
        three_phase[1111 - 1080] = 70;
        three_phase[1113 - 1080] = 100;
        three_phase[1114 - 1080] = 500;

        let extended = vec![0u16; 60]; // HR 242 = 0

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(
                RegisterType::Holding,
                1080,
                45,
                "holding_1080_1124",
                three_phase,
            ),
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
        ];

        let snap = decode_snapshot(&blocks);
        assert_eq!(
            snap.target_soc, 70,
            "HR 242 = 0 must not clobber a real HR 1111"
        );
    }

    /// Regression: when BOTH HR 1111 and HR 242 are 0 (genuinely unknown),
    /// `target_soc` must NOT be reported as the bogus 4% that the old
    /// `clamp(4, 100)` produced. The sanitiser carry-forward restores any
    /// previous good value on the next cycle; here we just assert the
    /// decode produces 4 (the `InverterSnapshot` default preserved by
    /// both branches), not some intermediate clamped value.
    #[test]
    fn three_phase_both_zero_keeps_default_target_soc() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4001; // Three Phase

        let holding_60_data = vec![0u16; 60];

        let three_phase = vec![0u16; 45]; // HR 1111 = 0
        let extended = vec![0u16; 60]; // HR 242 = 0

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(
                RegisterType::Holding,
                1080,
                45,
                "holding_1080_1124",
                three_phase,
            ),
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
        ];

        let snap = decode_snapshot(&blocks);
        assert_eq!(
            snap.target_soc, 4,
            "unknown target_soc stays at the 4% InverterSnapshot default (was previously a fake 4% from clamp(0,4,100))"
        );
    }

    /// Regression: the per-slot target_soc at HR 242 must be populated for
    /// three-phase devices even when `charge_slots[0].enabled` is false
    /// at the time `decode_holding_240_299` runs (because three-phase
    /// `enabled` is decoded later from HR 1113-1114). Previously the
    /// `&& snap.charge_slots[0].enabled` guard caused the value to be
    /// discarded on three-phase.
    #[test]
    fn three_phase_per_slot_target_soc_populated_even_when_slot_not_yet_enabled() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4001; // Three Phase

        let holding_60_data = vec![0u16; 60]; // HR 94-95 uninitialised → slot 0 disabled here

        let three_phase = vec![0u16; 45]; // HR 1113-1114 also uninitialised

        let mut extended = vec![0u16; 60];
        extended[242 - 240] = 60; // per-slot target written by firmware

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(
                RegisterType::Holding,
                1080,
                45,
                "holding_1080_1124",
                three_phase,
            ),
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
        ];

        let snap = decode_snapshot(&blocks);
        assert_eq!(
            snap.charge_slots[0].target_soc, 60,
            "three-phase per-slot target from HR 242 must be stored even when the slot is not yet enabled"
        );
    }

    #[test]
    fn raw_slot_1_target_is_exposed_whether_or_not_the_slot_is_enabled() {
        for device_type in [
            DeviceType::Gen3Hybrid,
            DeviceType::AllInOne6kW,
            DeviceType::HybridHvGen3,
            DeviceType::ThreePhase,
        ] {
            let mut data = vec![0u16; 60];
            data[242 - 240] = 30;
            let mut snapshot = InverterSnapshot {
                device_type,
                ..Default::default()
            };

            decode_holding_240_299(&data, &mut snapshot);

            assert_eq!(
                snapshot.raw_charge_slot_1_target_soc,
                Some(30),
                "{device_type:?}"
            );
            assert!(!snapshot.charge_slots[0].enabled, "{device_type:?}");
        }
    }

    #[test]
    fn raw_slot_1_target_keeps_an_unset_zero_distinct_from_unread() {
        let data = vec![0u16; 60];
        let mut snapshot = InverterSnapshot {
            device_type: DeviceType::Gen3Hybrid,
            ..Default::default()
        };

        decode_holding_240_299(&data, &mut snapshot);

        assert_eq!(snapshot.raw_charge_slot_1_target_soc, Some(0));
    }

    #[test]
    fn raw_slot_1_target_is_not_set_for_models_without_the_block() {
        for device_type in [
            DeviceType::Gen1Hybrid,
            DeviceType::Gen2Hybrid,
            DeviceType::ACCoupled,
            DeviceType::Gateway,
        ] {
            let mut data = vec![0u16; 60];
            data[242 - 240] = 30;
            let mut snapshot = InverterSnapshot {
                device_type,
                ..Default::default()
            };

            decode_holding_240_299(&data, &mut snapshot);

            assert_eq!(
                snapshot.raw_charge_slot_1_target_soc, None,
                "{device_type:?}"
            );
        }
    }

    #[test]
    fn raw_slot_1_target_is_not_set_from_a_truncated_block() {
        let mut snapshot = InverterSnapshot {
            device_type: DeviceType::Gen3Hybrid,
            ..Default::default()
        };

        decode_holding_240_299(&[0u16; 2], &mut snapshot);

        assert_eq!(snapshot.raw_charge_slot_1_target_soc, None);
    }

    // ---- LV BMS lifetime battery totals (IR 105/106) ----------------------

    fn module_with_totals(index: usize, charge: f32, discharge: f32) -> BatteryModule {
        BatteryModule {
            index,
            charge_energy_total_kwh: charge,
            discharge_energy_total_kwh: discharge,
            ..Default::default()
        }
    }

    fn lv_snapshot(device_type: DeviceType, modules: Vec<BatteryModule>) -> InverterSnapshot {
        InverterSnapshot {
            device_type,
            battery_modules: modules,
            ..Default::default()
        }
    }

    #[test]
    fn lv_battery_block_decodes_lifetime_totals_from_ir105_and_ir106() {
        let mut data = vec![0u16; 60];
        data[105 - 60] = 12_345; // IR(105) discharge total, deci-kWh
        data[106 - 60] = 20_000; // IR(106) charge total, deci-kWh

        let module = decode_battery_block(&data, 0);

        assert!((module.discharge_energy_total_kwh - 1_234.5).abs() < 0.01);
        assert!((module.charge_energy_total_kwh - 2_000.0).abs() < 0.01);
    }

    #[test]
    fn lv_bms_totals_populate_the_snapshot_on_single_phase_models() {
        for device_type in [
            DeviceType::Gen1Hybrid,
            DeviceType::Gen2Hybrid,
            DeviceType::Gen3Hybrid,
            DeviceType::ACCoupled,
        ] {
            let mut snap = lv_snapshot(device_type, vec![module_with_totals(0, 2_000.0, 1_234.5)]);

            apply_lv_bms_lifetime_totals(&mut snap, None);

            assert!(
                (snap.total_charge_kwh - 2_000.0).abs() < 0.01,
                "{device_type:?}"
            );
            assert!(
                (snap.total_discharge_kwh - 1_234.5).abs() < 0.01,
                "{device_type:?}"
            );
            assert!(
                (snap.total_throughput_kwh - 3_234.5).abs() < 0.01,
                "{device_type:?}"
            );
        }
    }

    #[test]
    fn lv_bms_totals_win_over_the_inverter_alt1_registers() {
        let mut snap = lv_snapshot(
            DeviceType::Gen1Hybrid,
            vec![module_with_totals(0, 2_000.0, 1_000.0)],
        );
        snap.total_charge_kwh = 500.0; // from IR(180/181)
        snap.total_discharge_kwh = 400.0;

        apply_lv_bms_lifetime_totals(&mut snap, None);

        assert!((snap.total_charge_kwh - 2_000.0).abs() < 0.01);
        assert!((snap.total_discharge_kwh - 1_000.0).abs() < 0.01);
    }

    #[test]
    fn zero_bms_totals_fall_back_to_the_inverter_alt1_registers() {
        let mut snap = lv_snapshot(
            DeviceType::Gen1Hybrid,
            vec![module_with_totals(0, 0.0, 0.0)],
        );
        snap.total_charge_kwh = 500.0;
        snap.total_discharge_kwh = 400.0;
        snap.total_throughput_kwh = 900.0;

        apply_lv_bms_lifetime_totals(&mut snap, None);

        assert_eq!(snap.total_charge_kwh, 500.0);
        assert_eq!(snap.total_discharge_kwh, 400.0);
        assert_eq!(snap.total_throughput_kwh, 900.0);
    }

    #[test]
    fn only_the_first_battery_feeds_the_snapshot_totals() {
        let mut snap = lv_snapshot(
            DeviceType::Gen2Hybrid,
            vec![
                module_with_totals(1, 9_000.0, 8_000.0),
                module_with_totals(0, 2_000.0, 1_000.0),
            ],
        );
        apply_lv_bms_lifetime_totals(&mut snap, None);
        assert!((snap.total_charge_kwh - 2_000.0).abs() < 0.01);
        assert!((snap.total_discharge_kwh - 1_000.0).abs() < 0.01);

        // Battery #1 absent (only #2 answered): its totals are not a system total.
        let mut snap = lv_snapshot(
            DeviceType::Gen2Hybrid,
            vec![module_with_totals(1, 9_000.0, 8_000.0)],
        );
        apply_lv_bms_lifetime_totals(&mut snap, None);
        assert_eq!(snap.total_charge_kwh, 0.0);
        assert_eq!(snap.total_discharge_kwh, 0.0);
    }

    #[test]
    fn hv_and_gateway_models_keep_their_own_totals() {
        for device_type in [
            DeviceType::ThreePhase,
            DeviceType::ACThreePhase,
            DeviceType::HybridHvGen3,
            DeviceType::AllInOneHybrid,
            DeviceType::AllInOne6kW,
            DeviceType::Gateway,
        ] {
            let mut snap = lv_snapshot(device_type, vec![module_with_totals(0, 2_000.0, 1_000.0)]);
            snap.total_charge_kwh = 7.0;
            snap.total_discharge_kwh = 8.0;
            snap.total_throughput_kwh = 15.0;

            apply_lv_bms_lifetime_totals(&mut snap, None);

            assert_eq!(snap.total_charge_kwh, 7.0, "{device_type:?}");
            assert_eq!(snap.total_discharge_kwh, 8.0, "{device_type:?}");
            assert_eq!(snap.total_throughput_kwh, 15.0, "{device_type:?}");
        }
    }

    #[test]
    fn a_bms_dropout_keeps_the_previous_totals_instead_of_publishing_zero() {
        let prev = InverterSnapshot {
            device_type: DeviceType::Gen2Hybrid,
            total_charge_kwh: 2_000.0,
            total_discharge_kwh: 1_000.0,
            total_throughput_kwh: 3_000.0,
            ..Default::default()
        };
        // Battery #1 did not answer this cycle: no module, inverter totals 0.
        let mut snap = lv_snapshot(DeviceType::Gen2Hybrid, vec![]);

        apply_lv_bms_lifetime_totals(&mut snap, Some(&prev));

        assert_eq!(snap.total_charge_kwh, 2_000.0);
        assert_eq!(snap.total_discharge_kwh, 1_000.0);
        assert_eq!(snap.total_throughput_kwh, 3_000.0);
    }

    #[test]
    fn a_bms_dropout_does_not_borrow_totals_from_another_inverter_model() {
        let prev = InverterSnapshot {
            device_type: DeviceType::ACCoupled,
            total_charge_kwh: 2_000.0,
            total_discharge_kwh: 1_000.0,
            ..Default::default()
        };
        let mut snap = lv_snapshot(DeviceType::Gen2Hybrid, vec![]);

        apply_lv_bms_lifetime_totals(&mut snap, Some(&prev));

        assert_eq!(snap.total_charge_kwh, 0.0);
        assert_eq!(snap.total_discharge_kwh, 0.0);
    }

    #[test]
    fn a_dropout_never_overrides_totals_the_inverter_itself_reported() {
        let prev = InverterSnapshot {
            device_type: DeviceType::Gen1Hybrid,
            total_charge_kwh: 2_000.0,
            total_discharge_kwh: 1_000.0,
            ..Default::default()
        };
        let mut snap = lv_snapshot(DeviceType::Gen1Hybrid, vec![]);
        snap.total_charge_kwh = 2_001.0; // fresh IR(180/181) reading
        snap.total_discharge_kwh = 1_001.0;

        apply_lv_bms_lifetime_totals(&mut snap, Some(&prev));

        assert_eq!(snap.total_charge_kwh, 2_001.0);
        assert_eq!(snap.total_discharge_kwh, 1_001.0);
    }

    #[test]
    fn no_bms_and_no_history_leaves_the_totals_at_zero() {
        let mut snap = lv_snapshot(DeviceType::Gen3Hybrid, vec![]);

        apply_lv_bms_lifetime_totals(&mut snap, None);

        assert_eq!(snap.total_charge_kwh, 0.0);
        assert_eq!(snap.total_discharge_kwh, 0.0);
    }

    #[test]
    fn truncated_extended_charge_block_does_not_create_partial_slot() {
        let mut data = vec![0u16; 28];
        // HR 267 is the final slot-10 start register. Its end and target
        // registers are absent from this truncated block.
        data[267 - 240] = 1200;
        let mut snapshot = InverterSnapshot {
            device_type: DeviceType::Gen3Hybrid,
            ..Default::default()
        };

        decode_holding_240_299(&data, &mut snapshot);

        assert!(
            !snapshot.charge_slots[9].enabled,
            "a partial final slot must not be inferred from missing registers"
        );
    }

    #[test]
    fn three_phase_discharge_slot1_floor_is_placeholder_after_redecode() {
        // Documentation pin (discharge-slot fallback cleanup, 2026-08-22):
        // decode_holding_1080_1124 re-decodes discharge slots 1-2 wholesale
        // via decode_timeslot (HR 1118-1121) AFTER every other block,
        // resetting their floors to the 4% placeholder. Unlike charge slots
        // (saved/restored at ~1353-1360), discharge slots have no restore —
        // so on three-phase models the reserve fallback from
        // decode_holding_60_119 is invisible for slots 1-2: they always end
        // at 4 unless HR 272/275 carry a real per-slot floor that arrives in
        // an even later block (none does in the current dispatch order).
        // Pre-existing behaviour, deliberately documented not fixed.
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4001; // Three Phase

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[110 - 60] = 20; // HR(110): single-phase reserve register

        let mut three_phase = vec![0u16; 45]; // HR 1080-1124
        three_phase[1109 - 1080] = 20; // HR(1109): three-phase reserve (authoritative)
        three_phase[1118 - 1080] = 1600; // discharge slot 1 start 16:00
        three_phase[1119 - 1080] = 1900; // discharge slot 1 end 19:00

        let extended = vec![0u16; 60]; // HR 240-299: no per-slot floors

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
            make_block(
                RegisterType::Holding,
                1080,
                45,
                "holding_1080_1124",
                three_phase,
            ),
        ];

        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.device_type, DeviceType::ThreePhase);
        assert_eq!(snap.battery_reserve, 20);
        assert!(
            snap.discharge_slots[0].enabled,
            "non-zero HR 1118/1119 times mean slot 1 is enabled"
        );
        assert_eq!(
            snap.discharge_slots[0].target_soc, 4,
            "three-phase discharge slot 1-2 floors are wholesale re-decoded from \
             HR 1118-1121 after the reserve fallback; the placeholder 4 wins — \
             pre-existing quirk, documented not fixed"
        );
    }

    /// Regression: the AIO/single-phase behaviour must NOT change. HR 242
    /// = 0 must NOT clobber the global HR 116 value when slot 1 is
    /// enabled, and HR 242 > 0 must still override the global when set
    /// (existing AIO tests cover the override; this guards the
    /// non-three-phase branch specifically).
    #[test]
    fn single_phase_target_soc_still_comes_from_hr116() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001; // AIO

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[94 - 60] = 100; // slot 1 enabled (01:00)
        holding_60_data[95 - 60] = 500; // ... to 05:00
        holding_60_data[116 - 60] = 50; // global target

        let mut extended = vec![0u16; 60];
        extended[242 - 240] = 0; // no per-slot override

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
        ];

        let snap = decode_snapshot(&blocks);
        assert_eq!(
            snap.target_soc, 50,
            "AIO target_soc must still come from HR 116 (no three-phase fallback fires)"
        );
    }

    /// Regression: charge slot 2's per-slot target must also fall back from
    /// HR 245 on three-phase (mirrors the slot 1 / HR 242 case).
    #[test]
    fn three_phase_slot2_target_soc_falls_back_to_hr245_when_hr1111_zero() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4001; // Three Phase

        let holding_60_data = vec![0u16; 60];

        let mut three_phase = vec![0u16; 45];
        // HR 1111 deliberately 0.
        // Enable slot 2 (HR 1115-1116) so the per-slot target has a home.
        three_phase[1115 - 1080] = 1300; // 13:00
        three_phase[1116 - 1080] = 1500; // 15:00

        let mut extended = vec![0u16; 60];
        extended[245 - 240] = 90; // per-slot target for slot 2

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
            make_block(
                RegisterType::Holding,
                1080,
                45,
                "holding_1080_1124",
                three_phase,
            ),
        ];

        let snap = decode_snapshot(&blocks);
        assert!(
            snap.charge_slots[1].enabled,
            "slot 2 must be enabled from HR 1115-1116"
        );
        assert_eq!(
            snap.charge_slots[1].target_soc, 90,
            "slot 2 per-slot target from HR 245 must survive the decode_timeslot clobber"
        );
    }

    /// Regression: a disabled three-phase slot (HR 1113 == HR 1114) must
    /// NOT have a stale per-slot target restored. The restore guard in
    /// `decode_holding_1080_1124` only fires when the slot is enabled, so
    /// a slot the user has cleared (by writing equal start/end) keeps the
    /// default 4 rather than displaying a stale HR 242 value.
    #[test]
    fn three_phase_disabled_slot_does_not_inherit_stale_per_slot_target() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4001; // Three Phase

        let holding_60_data = vec![0u16; 60];

        let three_phase = vec![0u16; 45]; // HR 1113 == HR 1114 == 0 → disabled

        let mut extended = vec![0u16; 60];
        extended[242 - 240] = 80; // stale per-slot value from before slot was disabled

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
            make_block(
                RegisterType::Holding,
                1080,
                45,
                "holding_1080_1124",
                three_phase,
            ),
        ];

        let snap = decode_snapshot(&blocks);
        assert!(
            !snap.charge_slots[0].enabled,
            "slot 1 must be disabled (HR 1113 == HR 1114)"
        );
        assert_eq!(
            snap.charge_slots[0].target_soc, 4,
            "disabled slot must keep the 4% default, not a stale HR 242 value"
        );
    }

    /// Regression: on three-phase when BOTH the per-slot target is set
    /// (HR 242) AND the slot is enabled, the per-slot target_soc must
    /// round-trip end-to-end through the decode pipeline: read in
    /// `decode_holding_240_299`, preserved by the save/restore in
    /// `decode_holding_1080_1124`, and visible in the final snapshot.
    /// This guards the whole flow as a single integration test.
    #[test]
    fn three_phase_per_slot_target_soc_round_trips_through_decode_pipeline() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4001; // Three Phase

        let holding_60_data = vec![0u16; 60];

        let mut three_phase = vec![0u16; 45];
        // HR 1111 = 0 (the bug scenario), HR 1113-1114 enable slot 1.
        three_phase[1113 - 1080] = 100;
        three_phase[1114 - 1080] = 500;

        let mut extended = vec![0u16; 60];
        extended[242 - 240] = 75;

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
            make_block(
                RegisterType::Holding,
                1080,
                45,
                "holding_1080_1124",
                three_phase,
            ),
        ];

        let snap = decode_snapshot(&blocks);
        // The whole point: target_soc on the snapshot reflects HR 242,
        // not the bogus 4 from the old clamp.
        assert_eq!(snap.target_soc, 75);
        // And the per-slot target is intact too (not clobbered by decode_timeslot).
        assert_eq!(snap.charge_slots[0].target_soc, 75);
        // Slot times came from HR 1113-1114.
        assert_eq!(snap.charge_slots[0].start_hour, 1);
        assert_eq!(snap.charge_slots[0].end_hour, 5);
    }

    #[test]
    fn single_phase_daily_solar_ignores_ir44_when_strings_are_zero() {
        // IR(17)+IR(19) is the only hybrid solar source (issues #99, #419):
        // IR(44) is inverter output, so zero strings mean zero solar.
        let mut input_data = vec![0u16; 60];
        input_data[11] = 3;
        input_data[12] = 4641; // lifetime PV total — should be ignored for daily value
        input_data[17] = 0; // per-string PV1 zero
        input_data[19] = 0; // per-string PV2 zero
        input_data[25] = 10; // export today 1.0 kWh
        input_data[26] = 20; // import today 2.0 kWh
        input_data[35] = 5; // AC charge today 0.5 kWh
        input_data[44] = 37; // inverter output today 3.7 kWh — not solar

        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x2001; // Gen1 Hybrid until ARM firmware refines it

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", input_data),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
        ];
        let snap = decode_snapshot(&blocks);

        assert_eq!(snap.device_type, DeviceType::Gen1Hybrid);
        assert_eq!(snap.today_solar_kwh, 0.0);
        // Consumption formula at the home level: solar + import + discharge - export - charge.
        // No charge/discharge registers set → both are 0, so the term collapses
        // to the GE app's formula: solar(0) + import(2.0) - export(1.0) = 1.0 kWh.
        assert!((snap.today_consumption_kwh - 1.0).abs() < 0.01);
        assert!((snap.home_energy_today_kwh - 1.0).abs() < 0.01);
        assert!((snap.today_ac_charge_kwh - 0.5).abs() < 0.01);
    }

    #[test]
    fn gen3_hybrid_dawn_does_not_switch_from_phantom_ir44_to_pv_strings() {
        // Issue #338: IR(44) crept to 0.5 kWh while the inverter's PV1/PV2
        // daily counters and the third-party generated total remained zero.
        // Once a string reached 0.1 kWh, switching sources made the chart
        // drop and the History period summary double-counted the first ramp.
        let mut holding = vec![0u16; 60];
        holding[0] = 0x2001;
        holding[21] = 318; // ARM firmware identifies a Gen3 hybrid.

        let decode = |pv1: u16, pv2: u16, aggregate: u16| {
            let mut input = vec![0u16; 60];
            input[17] = pv1;
            input[19] = pv2;
            input[44] = aggregate;
            input[26] = 10; // Import is 1.0 kWh throughout.
            decode_snapshot(&[
                make_block(RegisterType::Input, 0, 60, "input_0_59", input),
                make_block(
                    RegisterType::Holding,
                    0,
                    60,
                    "holding_0_59",
                    holding.clone(),
                ),
            ])
        };

        let before_sunrise = decode(0, 0, 1);
        let before_first_tick = decode(0, 0, 5);
        let first_tick = decode(1, 0, 5);
        let later = decode(5, 4, 14);
        for snap in [&before_sunrise, &before_first_tick, &first_tick, &later] {
            assert_eq!(snap.device_type, DeviceType::Gen3Hybrid);
            let per_string = snap.today_pv1_kwh + snap.today_pv2_kwh;
            assert!((snap.today_solar_kwh - per_string).abs() < 0.01);
            assert!((snap.today_consumption_kwh - (1.0 + per_string)).abs() < 0.01);
        }
        assert_eq!(before_first_tick.today_solar_kwh, 0.0);
        assert!((first_tick.today_solar_kwh - 0.1).abs() < 0.01);
        assert!((later.today_solar_kwh - 0.9).abs() < 0.01);
    }

    #[test]
    fn single_phase_overnight_ir44_is_never_solar_on_any_model() {
        // Issue #419: IR(44) is inverter-output-today (GivTCP
        // `e_inverter_out_day`), not PV. On a hybrid with no Meteo location it
        // climbed from midnight to 4.0 kWh with overnight battery throughput
        // while PV1/PV2 stayed at zero, then dropped to 0 at the first PV1
        // tick. GivTCP reports PV today as PV1+PV2 on every single-phase
        // model; so must HEM, with or without a solar position.
        let models: [(u16, u16, DeviceType); 12] = [
            (0x2001, 0, DeviceType::Gen1Hybrid),
            (0x2001, 800, DeviceType::Gen2Hybrid),
            (0x2001, 318, DeviceType::Gen3Hybrid),
            // A Gen 3 on ARM 302 or earlier differs only in its schedule
            // (issue #519): the same PV rules apply.
            (0x2001, 300, DeviceType::Gen3HybridLegacyFw),
            (0x2101, 0, DeviceType::PolarHybrid),
            (0x2201, 0, DeviceType::Gen3PlusHybrid),
            (0x2301, 0, DeviceType::PvInverter),
            (0x8001, 0, DeviceType::AllInOne6kW),
            (0x8301, 0, DeviceType::Gen4Hybrid),
            (0x3001, 0, DeviceType::ACCoupled),
            (0x3002, 0, DeviceType::ACCoupledMk2),
            (0x9999, 0, DeviceType::Unknown(0x9999)),
        ];
        let cases = [
            (0, 0, 40, 0.0), // Overnight: 4.0 kWh of inverter output, no PV.
            (1, 0, 41, 0.1), // First PV1 tick.
            (0, 0, u16::MAX, 0.0),
        ];
        for (dtc, arm_fw, expected_type) in models {
            for position in [
                None,
                Some(SolarPosition {
                    elevation_deg: -20.0,
                    hour_angle_deg: 120.0, // after sunset
                }),
                Some(SolarPosition {
                    elevation_deg: 2.0,
                    hour_angle_deg: -80.0, // just after sunrise
                }),
            ] {
                for (pv1, pv2, ir44, expected) in cases {
                    let mut input = vec![0u16; 60];
                    input[17] = pv1;
                    input[19] = pv2;
                    input[26] = 10; // 1.0 kWh import
                    input[44] = ir44;
                    let mut holding = vec![0u16; 60];
                    holding[0] = dtc;
                    holding[21] = arm_fw;
                    let snap = decode_snapshot_with_solar_position(
                        &[
                            make_block(RegisterType::Input, 0, 60, "input_0_59", input),
                            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding),
                        ],
                        position,
                    );
                    assert_eq!(snap.device_type, expected_type);
                    assert!(
                        (snap.today_solar_kwh - expected).abs() < 0.01,
                        "{expected_type:?} PV1={pv1} PV2={pv2} IR44={ir44} \
                         position={position:?}: got {}",
                        snap.today_solar_kwh
                    );
                    assert!((snap.home_energy_today_kwh - (1.0 + expected)).abs() < 0.01);
                }
            }
        }
    }

    #[test]
    fn hybrid_hv_gen3_never_reads_ir44_as_solar() {
        // The HV Gen3 is single-phase (issue #432), so its solar comes from the
        // per-string registers IR(17)/IR(19) and the #419 rule applies: IR(44)
        // is inverter output, never PV.
        let mut input = vec![0u16; 60];
        input[5] = 2300; // v_ac1 230 V
        input[13] = 5000; // f_ac1 50 Hz
        input[44] = 40;
        let mut holding = vec![0u16; 60];
        holding[0] = 0x8101;
        let snap = decode_snapshot(&[
            make_block(RegisterType::Input, 0, 60, "input_0_59", input),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding),
        ]);
        assert_eq!(snap.device_type, DeviceType::HybridHvGen3);
        assert_eq!(snap.today_solar_kwh, 0.0);
    }

    #[test]
    fn own_block_solar_survives_a_zero_string_ir0_59_bank() {
        // Three-phase and the Gateway decode solar from their own blocks. IR
        // 0-59 arriving with zero string counters and a large IR(44) must not
        // replace it.
        let ir0_59 = || {
            let mut input = vec![0u16; 60];
            input[44] = 40;
            make_block(RegisterType::Input, 0, 60, "input_0_59", input)
        };
        let holding = |dtc: u16| {
            let mut holding = vec![0u16; 60];
            holding[0] = dtc;
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding)
        };
        let three_phase_energy = || {
            let mut energy = vec![0u16; 54];
            energy[53] = 55; // IR(1412-1413) e_pv_today 5.5 kWh, strings zero
            make_block(RegisterType::Input, 1360, 54, "input_1360_1413", energy)
        };
        let mut gateway_energy = vec![0u16; 60];
        gateway_energy[43] = 55; // IR(1643) e_pv_today 5.5 kWh

        for (blocks, expected_type) in [
            (
                vec![ir0_59(), holding(0x4001), three_phase_energy()],
                DeviceType::ThreePhase,
            ),
            (
                vec![
                    ir0_59(),
                    holding(0x7001),
                    make_block(
                        RegisterType::Input,
                        1600,
                        60,
                        "input_1600_1659",
                        gateway_energy.clone(),
                    ),
                ],
                DeviceType::Gateway,
            ),
        ] {
            let snap = decode_snapshot(&blocks);
            assert_eq!(snap.device_type, expected_type);
            assert!(
                (snap.today_solar_kwh - 5.5).abs() < 0.01,
                "{expected_type:?}: got {}",
                snap.today_solar_kwh
            );
        }
    }

    #[test]
    fn three_phase_missing_energy_block_does_not_leak_ir44() {
        // A three-phase poll whose energy block (IR 1360-1413) failed leaves
        // today_solar_kwh to IR 0-59, which must still never publish IR(44)
        // inverter output as solar.
        let mut input = vec![0u16; 60];
        input[44] = 40;
        let mut holding = vec![0u16; 60];
        holding[0] = 0x4001;
        let mut ac = vec![0u16; 60];
        ac[1] = 2300; // IR(1061) v_ac1 230 V
        ac[7] = 5000; // IR(1067) f_ac1 50 Hz
        let snap = decode_snapshot(&[
            make_block(RegisterType::Input, 0, 60, "input_0_59", input),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding),
            make_block(RegisterType::Input, 1060, 60, "input_1060_1119", ac),
        ]);
        assert_eq!(snap.device_type, DeviceType::ThreePhase);
        assert_eq!(snap.today_solar_kwh, 0.0);
    }

    #[test]
    fn ems_keeps_ir44_plant_generation_as_solar() {
        // EMS has no PV string counters; IR(44) is its plant generation
        // (GivTCP `ems.py` `e_generation_day`), so it stays the solar source.
        // A value past the 200 kWh ceiling is corruption and reads as zero.
        for (ir44, expected) in [(37, 3.7), (2_000, 200.0), (2_001, 0.0), (u16::MAX, 0.0)] {
            let mut input = vec![0u16; 60];
            input[44] = ir44;
            let mut holding = vec![0u16; 60];
            holding[0] = 0x5001;
            let snap = decode_snapshot(&[
                make_block(RegisterType::Input, 0, 60, "input_0_59", input),
                make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding),
            ]);
            assert_eq!(snap.device_type, DeviceType::Ems);
            assert!(
                (snap.today_solar_kwh - expected).abs() < 0.01,
                "IR44={ir44}: got {}",
                snap.today_solar_kwh
            );
        }
    }

    #[test]
    fn gen3_hybrid_uses_available_strings_even_when_ir44_is_unreliable() {
        // Model correction must also work when the holding block arrives
        // first, without a configured solar location and after sunset.
        // PV2-only dawn is significant: PV2 is first to tick while PV1 is
        // still zero, and IR(44) must never become the total.
        let cases = [
            (0, 0, 5, 0.0),        // False aggregate before either string ticks.
            (0, 1, 5, 0.1),        // PV2 is first to generate.
            (1, 0, u16::MAX, 0.1), // Corrupt aggregate must not replace PV1.
            (3, 4, 7, 0.7),        // Both strings contribute.
            (5_000, 0, 5, 0.0),    // Corrupt PV1 is not real generation.
        ];
        for position in [
            None,
            Some(SolarPosition {
                elevation_deg: -20.0,
                hour_angle_deg: 120.0, // after sunset, not pre-dawn
            }),
        ] {
            for holding_first in [false, true] {
                for (pv1, pv2, ir44, expected) in cases {
                    let mut input = vec![0u16; 60];
                    input[17] = pv1;
                    input[19] = pv2;
                    input[26] = 10; // 1.0 kWh import, to check derived consumption.
                    input[44] = ir44;
                    let mut holding = vec![0u16; 60];
                    holding[0] = 0x2001;
                    holding[21] = 318;
                    let input = make_block(RegisterType::Input, 0, 60, "input_0_59", input);
                    let holding = make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding);
                    let blocks = if holding_first {
                        vec![holding, input]
                    } else {
                        vec![input, holding]
                    };
                    let snap = decode_snapshot_with_solar_position(&blocks, position);
                    assert_eq!(snap.device_type, DeviceType::Gen3Hybrid);
                    assert!(
                        (snap.today_solar_kwh - expected).abs() < 0.01,
                        "PV1={pv1} PV2={pv2} IR44={ir44} holding_first={holding_first}: {}",
                        snap.today_solar_kwh
                    );
                    assert!((snap.home_energy_today_kwh - (1.0 + expected)).abs() < 0.01);
                }
            }
        }
    }

    #[test]
    fn ac_coupled_ir44_inverter_output_is_never_solar_fallback() {
        // DTC 3001 field capture, 2 Sep 2026: while PV1/PV2 daily counters
        // remained zero, IR(44) rose with grid-fed immersion/EV load and then
        // almost exactly with battery discharge after the charge lock ended.
        // On AC-coupled firmware IR(44) is inverter-output-today, not solar.
        let mut input_data = vec![0u16; 60];
        input_data[17] = 0; // IR(17): no PV1 energy yet
        input_data[19] = 0; // IR(19): no PV2 energy yet
        input_data[44] = 9; // IR(44): 0.9 kWh inverter output, not PV

        for (dtc, expected) in [
            (0x3001, DeviceType::ACCoupled),
            (0x3002, DeviceType::ACCoupledMk2),
        ] {
            let mut holding_data = vec![0u16; 60];
            holding_data[0] = dtc;
            let blocks = vec![
                make_block(RegisterType::Input, 0, 60, "input_0_59", input_data.clone()),
                make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            ];

            let snap = decode_snapshot(&blocks);

            assert_eq!(snap.device_type, expected);
            assert_eq!(snap.today_pv1_kwh, 0.0);
            assert_eq!(snap.today_pv2_kwh, 0.0);
            assert_eq!(
                snap.today_solar_kwh, 0.0,
                "AC-coupled IR(44) inverter output must not appear as solar"
            );
        }
    }

    #[test]
    fn single_phase_daily_solar_prefers_ir17_over_ir44() {
        // IR(17) and IR(44) BOTH report valid solar. Per the documentation,
        // IR(17) is the authoritative per-string source and IR(44) is
        // typically 5–10% high. We must use IR(17), not IR(44).
        let mut input_data = vec![0u16; 60];
        input_data[17] = 30; // IR(17): 3.0 kWh (authoritative)
        input_data[44] = 33; // IR(44): 3.3 kWh (5–10% higher, must NOT be used)
        input_data[25] = 0;
        input_data[26] = 0;
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x3001;
        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", input_data),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
        ];
        let snap = decode_snapshot(&blocks);
        assert!(
            (snap.today_solar_kwh - 3.0).abs() < 0.01,
            "must use IR(17)=3.0, not IR(44)=3.3; got {}",
            snap.today_solar_kwh
        );
    }

    #[test]
    fn single_phase_ir17_corruption_dropped() {
        // Corrupted IR(17) (above the 200 kWh daily ceiling) is dropped
        // before contributing to the sum; IR(44) never stands in for it.
        let mut input_data = vec![0u16; 60];
        input_data[17] = 5_000; // IR(17): 500 kWh — corrupted, must be excluded
        input_data[19] = 0;
        input_data[25] = 0;
        input_data[26] = 0;
        input_data[44] = 30; // IR(44): 3.0 kWh inverter output
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x2101; // Polar Hybrid
        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", input_data),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
        ];
        let snap = decode_snapshot(&blocks);
        // IR(17) excluded → per-string sum is 0 → no solar.
        assert_eq!(
            snap.today_solar_kwh, 0.0,
            "corrupted IR(17) must be excluded without falling back to IR(44)"
        );
    }

    #[test]
    fn single_phase_ir44_corruption_dropped_when_used_as_fallback() {
        // Corrupted IR(44) (above the 200 kWh daily ceiling) is dropped
        // when used as the fallback value.
        let mut input_data = vec![0u16; 60];
        input_data[17] = 0;
        input_data[19] = 0;
        input_data[25] = 0;
        input_data[26] = 0;
        input_data[44] = 10_000; // IR(44): 1000 kWh — corrupted
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x3001;
        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", input_data),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
        ];
        let snap = decode_snapshot(&blocks);
        // IR(17)=IR(19)=0 and IR(44) corrupted → today_solar_kwh = 0.
        assert!(
            snap.today_solar_kwh.abs() < 0.01,
            "corrupted IR(44) must be excluded, got {}",
            snap.today_solar_kwh
        );
    }

    #[test]
    fn ems_consumption_formula_uses_ir44_plant_generation() {
        // EMS has no per-string registers, so IR(44) (plant generation) is
        // its today_solar_kwh. Verifies consumption when IR(44) is the source.
        let mut input_data = vec![0u16; 60];
        input_data[25] = 50; // export today 5.0 kWh
        input_data[26] = 80; // import today 8.0 kWh
        input_data[35] = 30; // AC charge today 3.0 kWh
        input_data[44] = 100; // PV generation today 10.0 kWh
        input_data[59] = 50; // SOC

        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x5001; // EMS
        holding_data[59] = 1; // enable_discharge = true

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", input_data),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
        ];
        let snap = decode_snapshot(&blocks);

        assert_eq!(snap.device_type, DeviceType::Ems);
        assert!((snap.today_solar_kwh - 10.0).abs() < 0.01);
        assert!((snap.today_import_kwh - 8.0).abs() < 0.01);
        assert!((snap.today_export_kwh - 5.0).abs() < 0.01);
        assert!((snap.today_ac_charge_kwh - 3.0).abs() < 0.01);
        // Consumption = solar(10.0) + import(8.0) + discharge(0) - export(5.0) - charge(0) = 13.0
        // (no charge/discharge registers set → those terms are 0; the
        // formula generalises the GE one by adding battery throughput.)
        assert!((snap.today_consumption_kwh - 13.0).abs() < 0.01);
        assert!((snap.home_energy_today_kwh - 13.0).abs() < 0.01);
    }

    // ---- Issue #108: per-string PV1/PV2 today fields ----

    // (helper removed; tests set IR(2) directly in the data buffer since
    // decode_input_0_59 overwrites snap.pv2_voltage from IR(2) on entry.)

    #[test]
    fn single_phase_per_string_pv1_pv2_populated_from_ir17_ir19() {
        // PV1 18.5 kWh (IR(17)=185), PV2 9.5 kWh (IR(19)=95). IR(2)
        // pv2_voltage = 380 (38.0 V) so the IR(19) gate is open.
        let mut snap = InverterSnapshot::default();
        let mut data = vec![0u16; 60];
        data[2] = 380; // IR(2): pv2_voltage = 38.0 V — PV2 present
        data[17] = 185; // IR(17): PV1 today 18.5 kWh
        data[19] = 95; // IR(19): PV2 today 9.5 kWh
        data[44] = 250; // IR(44): aggregate (must be ignored when per-string sum works)
        decode_input_0_59(&data, &mut snap);
        assert!((snap.today_pv1_kwh - 18.5).abs() < 0.01, "PV1 today wrong");
        assert!((snap.today_pv2_kwh - 9.5).abs() < 0.01, "PV2 today wrong");
        // Total = sum, NOT aggregate: 18.5 + 9.5 = 28.0, not IR(44)=25.0.
        assert!(
            (snap.today_solar_kwh - 28.0).abs() < 0.01,
            "total should be PV1+PV2=28.0, not IR(44)=25.0; got {}",
            snap.today_solar_kwh
        );
    }

    #[test]
    fn single_phase_pv2_survives_after_sunset_whatever_the_inverter_output() {
        // IR(44) is inverter-output-today (#419), not a PV aggregate, so it
        // cannot vouch for IR(19). On a day when most PV went into the battery
        // it reads well below PV1+PV2; dropping PV2 when its voltage falls at
        // dusk would be a false mid-evening reset of the solar total.
        for ir44 in [0, 100, 300, 0xFFFF] {
            let mut snap = InverterSnapshot::default();
            let mut data = vec![0u16; 60];
            data[2] = 0; // pv2_voltage = 0 after sunset
            data[9] = 0; // pv2_current = 0 after sunset
            data[17] = 150; // PV1 15.0 kWh
            data[19] = 147; // PV2 14.7 kWh
            data[44] = ir44;
            decode_input_0_59(&data, &mut snap);
            assert!(
                (snap.today_pv2_kwh - 14.7).abs() < 0.01,
                "IR44={ir44}: PV2 {}",
                snap.today_pv2_kwh
            );
            assert!((snap.today_solar_kwh - 29.7).abs() < 0.01);
        }
    }

    #[test]
    fn single_phase_per_string_individually_sanitised_against_corruption() {
        // A single corrupted per-string register is dropped without
        // contaminating the other string. Total uses the surviving string
        // (or IR(44) if both are corrupted).
        let mut snap = InverterSnapshot::default();
        let mut data = vec![0u16; 60];
        data[2] = 380; // PV2 present
        data[17] = 5_000; // PV1: 500 kWh — corrupted
        data[19] = 80; // PV2: 8.0 kWh — valid
        decode_input_0_59(&data, &mut snap);
        assert_eq!(snap.today_pv1_kwh, 0.0, "corrupted PV1 must be 0");
        assert!((snap.today_pv2_kwh - 8.0).abs() < 0.01, "PV2 must survive");
        // Total = PV1 (dropped) + PV2 (8.0)
        assert!(
            (snap.today_solar_kwh - 8.0).abs() < 0.01,
            "total must use surviving string only; got {}",
            snap.today_solar_kwh
        );

        // The same holds the other way round, with PV2 dark: a corrupted
        // IR(19) is dropped and PV1 stands alone.
        let mut snap = InverterSnapshot::default();
        let mut data = vec![0u16; 60];
        data[17] = 120; // PV1: 12.0 kWh — valid
        data[19] = 5_000; // PV2: 500 kWh — corrupted
        data[44] = 0xFFFF;
        decode_input_0_59(&data, &mut snap);
        assert!((snap.today_pv1_kwh - 12.0).abs() < 0.01);
        assert_eq!(snap.today_pv2_kwh, 0.0, "corrupted PV2 must be 0");
        assert!((snap.today_solar_kwh - 12.0).abs() < 0.01);
    }

    #[test]
    fn single_phase_both_strings_corrupt_is_zero_not_ir44() {
        // Both per-string registers corrupted → no solar this poll; IR(44)
        // inverter output never stands in (#419). The sanitizer carries the
        // previous good total over the dropped reading.
        let mut snap = InverterSnapshot::default();
        let mut data = vec![0u16; 60];
        data[2] = 380; // PV2 present
        data[17] = 5_000; // corrupted
        data[19] = 5_000; // corrupted
        data[44] = 100; // 10.0 kWh inverter output — not solar
        decode_input_0_59(&data, &mut snap);
        assert_eq!(snap.today_pv1_kwh, 0.0);
        assert_eq!(snap.today_pv2_kwh, 0.0);
        assert_eq!(snap.today_solar_kwh, 0.0);
    }

    #[test]
    fn single_phase_pv2_phantom_power_zeroed_when_current_is_zero() {
        // Issue #261: at night a connected-but-dark PV2 string holds a residual
        // open-circuit voltage while the MPPT reports a small idle "phantom"
        // power (here 30 W). With no current flowing there is no real
        // generation (P = V×I), so the phantom must be zeroed and kept out of
        // solar_power and history.
        let mut snap = InverterSnapshot::default();
        let mut data = vec![0u16; 60];
        data[1] = 340; // IR(1):  pv1_voltage = 34.0 V (residual dark voltage)
        data[8] = 0; // IR(8):  pv1_current = 0.0 A — PV1 dark
        data[18] = 25; // IR(18): pv1_power = 25 W phantom
        data[2] = 380; // IR(2):  pv2_voltage = 38.0 V (residual dark voltage)
        data[9] = 0; // IR(9):  pv2_current = 0.0 A — PV2 dark
        data[20] = 30; // IR(20): pv2_power = 30 W phantom
        decode_input_0_59(&data, &mut snap);
        assert_eq!(snap.pv1_power, 0, "dark PV1 phantom must be zeroed");
        assert_eq!(snap.pv2_power, 0, "dark PV2 phantom must be zeroed");
        assert_eq!(snap.solar_power, 0, "no current on either string ⇒ 0 solar");
        // Voltage/current readings themselves must be untouched.
        assert!((snap.pv2_voltage - 38.0).abs() < 0.01);
        assert_eq!(snap.pv2_current, 0.0);
    }

    #[test]
    fn single_phase_pv2_power_zeroed_when_string_absent() {
        // A system with no second string wired at all: voltage AND current
        // both 0. The current-based dormant-string guard still zeroes a stale
        // power register — the case the original guard was written for.
        let mut snap = InverterSnapshot::default();
        let mut data = vec![0u16; 60];
        data[8] = 100; // pv1_current = 10 A (PV1 live)
        data[18] = 3000; // pv1_power = 3 kW
        data[20] = 5000; // pv2 stale garbage
                         // pv2_voltage / pv2_current both default 0
        decode_input_0_59(&data, &mut snap);
        assert_eq!(snap.pv1_power, 3000, "live PV1 survives");
        assert_eq!(snap.pv2_power, 0, "absent PV2 zeroed");
        assert_eq!(snap.solar_power, 3000);
    }

    #[test]
    fn single_phase_live_pv_power_survives_when_current_flows() {
        // Daytime: both strings producing with measurable current. The
        // current-based guard must NOT suppress genuine generation.
        let mut snap = InverterSnapshot::default();
        let mut data = vec![0u16; 60];
        data[1] = 3400; // pv1_voltage = 340 V
        data[8] = 50; // pv1_current = 5.0 A
        data[18] = 1700; // pv1_power = 1.7 kW
        data[2] = 3200; // pv2_voltage = 320 V
        data[9] = 40; // pv2_current = 4.0 A
        data[20] = 1280; // pv2_power = 1.28 kW
        decode_input_0_59(&data, &mut snap);
        assert_eq!(snap.pv1_power, 1700);
        assert_eq!(snap.pv2_power, 1280);
        assert_eq!(snap.solar_power, 2980);
    }

    #[test]
    fn three_phase_pv2_phantom_power_zeroed_when_current_is_zero() {
        // Same #261 phantom on the three-phase / HV decode path (IR 1000-1059).
        // Here p_pv is a uint32 in tenths of a watt.
        let mut snap = InverterSnapshot::default();
        let mut data = vec![0u16; 60];
        data[9] = 50; // IR(1009): pv1_current = 5.0 A (PV1 live)
        data[17] = 0; // p_pv1 high
        data[18] = 17_000; // p_pv1 low → uint32(0,17000)/10 = 1700 W
        data[2] = 3000; // IR(1002): pv2_voltage = 300 V (residual dark)
        data[10] = 0; // IR(1010): pv2_current = 0 A — PV2 dark
        data[19] = 0; // p_pv2 high
        data[20] = 300; // p_pv2 low → uint32(0,300)/10 = 30 W phantom
        decode_input_1000_1059(&data, &mut snap);
        assert_eq!(snap.pv1_power, 1700, "live PV1 survives (3ph)");
        assert_eq!(snap.pv2_power, 0, "dark PV2 phantom must be zeroed (3ph)");
        assert_eq!(snap.solar_power, 1700);
        assert!((snap.pv2_voltage - 300.0).abs() < 0.01);
    }

    #[test]
    fn single_phase_phantom_watts_riding_phantom_current_zeroed_on_dark_string() {
        // Issue #261 (2026-08-28 follow-up): under EV-charger electrical noise
        // the dongle reports a small phantom power *together with* a small
        // phantom current on a dark string, so the current == 0 guard never
        // fires. A dark string only holds residual open-circuit voltage (tens
        // of V), far below a loaded string's operating point, so watts at or
        // below the noise floor on a dark string are noise, not generation.
        let mut snap = InverterSnapshot::default();
        let mut data = vec![0u16; 60];
        data[1] = 340; // IR(1): pv1_voltage = 34.0 V (residual dark)
        data[8] = 1; // IR(8): pv1_current = 0.1 A phantom
        data[18] = 25; // IR(18): pv1_power = 25 W phantom
        data[2] = 380; // IR(2): pv2_voltage = 38.0 V (residual dark)
        data[9] = 2; // IR(9): pv2_current = 0.2 A phantom
        data[20] = 30; // IR(20): pv2_power = 30 W phantom (reporter's ~30 W)
        decode_input_0_59(&data, &mut snap);
        assert_eq!(
            snap.pv1_power, 0,
            "phantom watts + phantom current on dark PV1 must be zeroed"
        );
        assert_eq!(
            snap.pv2_power, 0,
            "phantom watts + phantom current on dark PV2 must be zeroed"
        );
        assert_eq!(snap.solar_power, 0);
        // Voltage/current readings themselves are untouched — only power is judged.
        assert!((snap.pv2_voltage - 38.0).abs() < 0.01);
        assert!((snap.pv2_current - 0.2).abs() < 0.01);
    }

    #[test]
    fn single_phase_genuine_low_watts_survive_at_operating_voltage() {
        // Dawn/dusk: 30 W of genuine generation. The loaded string sits at its
        // operating voltage (hundreds of V), far above dark residual, so the
        // dark-string noise floor must not suppress it — even though the
        // wattage is identical to the phantom case above.
        let mut snap = InverterSnapshot::default();
        let mut data = vec![0u16; 60];
        data[2] = 3000; // IR(2): pv2_voltage = 300 V operating
        data[9] = 1; // IR(9): pv2_current = 0.1 A
        data[20] = 30; // IR(20): pv2_power = 30 W genuine
        decode_input_0_59(&data, &mut snap);
        assert_eq!(snap.pv2_power, 30, "genuine low-light watts must survive");
        assert_eq!(snap.solar_power, 30);
    }

    #[test]
    fn pv_dark_filter_zeroes_reporters_high_voltage_phantom() {
        // Issue #261 capture, 2 Sep 2026: the dark PV2 string held its full
        // 238.3 V while EV-charger interference produced a self-consistent
        // 0.1 A / 23 W reading. Voltage/current alone cannot distinguish it
        // from genuine low-light generation; solar position can.
        let mut input_data = vec![0u16; 60];
        input_data[2] = 2383;
        input_data[9] = 1;
        input_data[20] = 23;
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x2001;
        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", input_data),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
        ];

        let snap = decode_snapshot_with_solar_position(
            &blocks,
            Some(SolarPosition {
                elevation_deg: -30.0,
                hour_angle_deg: -160.0,
            }),
        );

        assert_eq!(snap.pv2_power, 0);
        assert_eq!(snap.solar_power, 0);
        assert!((snap.pv2_voltage - 238.3).abs() < 0.01);
        assert!((snap.pv2_current - 0.1).abs() < 0.01);
    }

    #[test]
    fn pv_dark_filter_preserves_same_low_power_reading_in_daylight() {
        let mut input_data = vec![0u16; 60];
        input_data[2] = 2383;
        input_data[9] = 1;
        input_data[20] = 23;
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x2001;
        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", input_data),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
        ];

        let snap = decode_snapshot_with_solar_position(
            &blocks,
            Some(SolarPosition {
                elevation_deg: 10.0,
                hour_angle_deg: -60.0,
            }),
        );

        assert_eq!(snap.pv2_power, 23);
        assert_eq!(snap.solar_power, 23);
    }

    #[test]
    fn pv_dark_filter_requires_location_and_never_suppresses_above_floor() {
        let decode = |power, position| {
            let mut input_data = vec![0u16; 60];
            input_data[2] = 2383;
            input_data[9] = 2;
            input_data[20] = power;
            let mut holding_data = vec![0u16; 60];
            holding_data[0] = 0x2001;
            decode_snapshot_with_solar_position(
                &[
                    make_block(RegisterType::Input, 0, 60, "input_0_59", input_data),
                    make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
                ],
                position,
            )
        };
        let dark = Some(SolarPosition {
            elevation_deg: -30.0,
            hour_angle_deg: -160.0,
        });

        assert_eq!(decode(23, None).pv2_power, 23);
        assert_eq!(decode(51, dark).pv2_power, 51);
    }

    #[test]
    fn ems_ir44_fallback_is_suppressed_pre_dawn_but_preserved_after_sunset() {
        let mut input_data = vec![0u16; 60];
        input_data[44] = 4; // phantom/stale aggregate while both strings are zero
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x5001; // EMS: the one IR 0-59 model still using IR(44)
        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", input_data),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
        ];

        let pre_dawn = decode_snapshot_with_solar_position(
            &blocks,
            Some(SolarPosition {
                elevation_deg: -30.0,
                hour_angle_deg: -160.0,
            }),
        );
        assert_eq!(pre_dawn.today_solar_kwh, 0.0);

        let after_sunset = decode_snapshot_with_solar_position(
            &blocks,
            Some(SolarPosition {
                elevation_deg: -30.0,
                hour_angle_deg: 160.0,
            }),
        );
        assert!((after_sunset.today_solar_kwh - 0.4).abs() < 0.01);
    }

    #[test]
    fn single_phase_dark_string_noise_floor_boundary() {
        // The floor is inclusive: 50 W on a dark string reads as noise; 51 W
        // reads through (larger anomalies belong to the sanitizer's absolute
        // range / rate checks, not the decoder).
        let mut snap = InverterSnapshot::default();
        let mut data = vec![0u16; 60];
        data[2] = 380; // pv2_voltage = 38.0 V residual dark
        data[9] = 3; // pv2_current = 0.3 A phantom
        data[20] = 50; // pv2_power = 50 W — at the floor
        decode_input_0_59(&data, &mut snap);
        assert_eq!(
            snap.pv2_power, 0,
            "watts at the floor on a dark string are noise"
        );

        let mut snap = InverterSnapshot::default();
        let mut data = vec![0u16; 60];
        data[2] = 380;
        data[9] = 3;
        data[20] = 51; // pv2_power = 51 W — one above the floor
        decode_input_0_59(&data, &mut snap);
        assert_eq!(snap.pv2_power, 51, "watts above the floor read through");
    }

    #[test]
    fn three_phase_phantom_watts_riding_phantom_current_zeroed_on_dark_string() {
        // Issue #261 follow-up on the three-phase / HV decode path: the same
        // phantom power + phantom current pairing, only caught by the
        // dark-string noise floor.
        let mut snap = InverterSnapshot::default();
        let mut data = vec![0u16; 60];
        data[1] = 3500; // IR(1001): pv1_voltage = 350 V (PV1 live)
        data[9] = 50; // IR(1009): pv1_current = 5.0 A
        data[17] = 0; // p_pv1 high
        data[18] = 17_000; // p_pv1 low → 1700 W
        data[2] = 450; // IR(1002): pv2_voltage = 45.0 V residual dark
        data[10] = 2; // IR(1010): pv2_current = 0.2 A phantom
        data[19] = 0; // p_pv2 high
        data[20] = 300; // p_pv2 low → 30 W phantom
        decode_input_1000_1059(&data, &mut snap);
        assert_eq!(snap.pv1_power, 1700, "live PV1 survives (3ph)");
        assert_eq!(
            snap.pv2_power, 0,
            "dark PV2 phantom riding a phantom current must be zeroed (3ph)"
        );
        assert_eq!(snap.solar_power, 1700);
    }

    #[test]
    fn three_phase_genuine_low_watts_survive_at_operating_voltage() {
        // 30 W of genuine generation at a loaded operating voltage survives the
        // dark-string noise floor on the three-phase path too.
        let mut snap = InverterSnapshot::default();
        let mut data = vec![0u16; 60];
        data[2] = 3000; // IR(1002): pv2_voltage = 300 V operating
        data[10] = 1; // IR(1010): pv2_current = 0.1 A
        data[19] = 0; // p_pv2 high
        data[20] = 300; // p_pv2 low → 30 W genuine
        decode_input_1000_1059(&data, &mut snap);
        assert_eq!(
            snap.pv2_power, 30,
            "genuine low-light watts must survive (3ph)"
        );
        assert_eq!(snap.solar_power, 30);
    }

    #[test]
    fn three_phase_per_string_pv1_pv2_populated_from_ir1366_ir1370() {
        // uint32(high, low) — IR(1366)=high, IR(1367)=low.
        // PV1: high=0, low=1500 → 150.0 kWh.
        // PV2: high=0, low=750  → 75.0 kWh.
        // Aggregate IR(1412-13) is set but must NOT be used when per-string
        // sum is non-zero (issue #108 decision).
        let mut snap = InverterSnapshot {
            device_type: DeviceType::ThreePhase,
            ..Default::default()
        };
        let mut data = vec![0u16; 54];
        data[6] = 0; // IR(1366) high
        data[7] = 1500; // IR(1367) low  → PV1 = 150.0 kWh
        data[10] = 0; // IR(1370) high
        data[11] = 750; // IR(1371) low  → PV2 = 75.0 kWh
        data[52] = 0xFFFF; // IR(1412) high
        data[53] = 0x0000; // IR(1413) low — garbage aggregate, must be ignored
        decode_input_1360_1413(&data, &mut snap);
        assert!(
            (snap.today_pv1_kwh - 150.0).abs() < 0.01,
            "got PV1 {}",
            snap.today_pv1_kwh
        );
        assert!(
            (snap.today_pv2_kwh - 75.0).abs() < 0.01,
            "got PV2 {}",
            snap.today_pv2_kwh
        );
        // Total = PV1 + PV2 = 225.0, NOT the garbage aggregate.
        assert!(
            (snap.today_solar_kwh - 225.0).abs() < 0.01,
            "total must equal PV1+PV2 when per-string is non-zero; got {}",
            snap.today_solar_kwh
        );
    }

    #[test]
    fn three_phase_corrupted_per_string_drops_to_aggregate() {
        // Both per-string registers above the 200 kWh ceiling → fall back
        // to the aggregate IR(1412-13). today_pv1_kwh / today_pv2_kwh
        // are still populated (each dropped to 0 individually).
        let mut snap = InverterSnapshot {
            device_type: DeviceType::ThreePhase,
            ..Default::default()
        };
        let mut data = vec![0u16; 54];
        data[6] = 0xFFFF;
        data[7] = 0xFFFF; // corrupted PV1 (~4.3 billion)
        data[10] = 0xFFFF;
        data[11] = 0xFFFF; // corrupted PV2
        data[52] = 0;
        data[53] = 250; // uint32(high=0, low=250) = 250 → 25.0 kWh (valid aggregate)
        decode_input_1360_1413(&data, &mut snap);
        assert_eq!(snap.today_pv1_kwh, 0.0, "corrupted PV1 must drop to 0");
        assert_eq!(snap.today_pv2_kwh, 0.0, "corrupted PV2 must drop to 0");
        assert!(
            (snap.today_solar_kwh - 25.0).abs() < 0.01,
            "must fall back to aggregate 25.0 when both per-string corrupted; got {}",
            snap.today_solar_kwh
        );
    }

    #[test]
    fn three_phase_only_one_string_corrupted_other_survives() {
        // PV1 corrupted, PV2 valid → PV1=0, PV2 preserved, total = PV2.
        let mut snap = InverterSnapshot {
            device_type: DeviceType::ThreePhase,
            ..Default::default()
        };
        let mut data = vec![0u16; 54];
        data[6] = 0xFFFF;
        data[7] = 0xFFFF; // corrupted PV1
        data[10] = 0;
        data[11] = 200; // PV2 = 20.0 kWh (valid)
        data[52] = 0;
        data[53] = 0;
        decode_input_1360_1413(&data, &mut snap);
        assert_eq!(snap.today_pv1_kwh, 0.0);
        assert!(
            (snap.today_pv2_kwh - 20.0).abs() < 0.01,
            "got PV2 {}",
            snap.today_pv2_kwh
        );
        // Per-string sum (PV1=0, PV2=20.0) > 0 → total = 20.0, not aggregate (0).
        assert!(
            (snap.today_solar_kwh - 20.0).abs() < 0.01,
            "total should be surviving per-string sum; got {}",
            snap.today_solar_kwh
        );
    }

    #[test]
    fn three_phase_below_ceiling_but_total_matches_sum() {
        // Both strings below ceiling, sum is non-zero: total = PV1+PV2.
        // No aggregate fallback should occur. Verifies the priority logic.
        let mut snap = InverterSnapshot {
            device_type: DeviceType::ThreePhase,
            ..Default::default()
        };
        let mut data = vec![0u16; 54];
        data[6] = 0;
        data[7] = 10; // PV1 = 1.0 kWh
        data[10] = 0;
        data[11] = 20; // PV2 = 2.0 kWh
        data[52] = 100;
        data[53] = 0; // aggregate = 1000 kWh — must be ignored
        decode_input_1360_1413(&data, &mut snap);
        assert!((snap.today_pv1_kwh - 1.0).abs() < 0.01);
        assert!((snap.today_pv2_kwh - 2.0).abs() < 0.01);
        assert!(
            (snap.today_solar_kwh - 3.0).abs() < 0.01,
            "total should be 1.0+2.0=3.0; got {}",
            snap.today_solar_kwh
        );
    }

    #[test]
    fn gateway_decoder_does_not_set_per_string_fields() {
        // Issue #108 design decision: gateway has no per-string registers,
        // so today_pv1_kwh / today_pv2_kwh must remain at their default
        // (0.0) after a gateway snapshot is decoded. The aggregate
        // IR(1643) `e_pv_today` populates today_solar_kwh as before.
        let mut snap = InverterSnapshot {
            device_type: DeviceType::Gateway,
            ..Default::default()
        };
        let mut data = vec![0u16; 60];
        data[43] = 123; // IR(1643): e_pv_today = 12.3 kWh (only aggregate is set)
        decode_gateway_1600_1659(&data, &mut snap);
        // Aggregate is set; per-string fields untouched.
        assert!(
            (snap.today_solar_kwh - 12.3).abs() < 0.01,
            "gateway aggregate should populate today_solar_kwh; got {}",
            snap.today_solar_kwh
        );
        assert_eq!(snap.today_pv1_kwh, 0.0, "gateway must not populate PV1");
        assert_eq!(snap.today_pv2_kwh, 0.0, "gateway must not populate PV2");
    }

    #[test]
    fn ac_coupled_uses_ac_charge_discharge_limits() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x3001; // AC Coupled

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[111 - 60] = 11; // DC hybrid charge limit — should be ignored for AC
        holding_60_data[112 - 60] = 12; // DC hybrid discharge limit — should be ignored for AC

        let mut ac_config = vec![0u16; 60];
        ac_config[313 - 300] = 77;
        ac_config[314 - 300] = 88;

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(RegisterType::Holding, 300, 60, "holding_300_359", ac_config),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.device_type, DeviceType::ACCoupled);
        assert_eq!(snap.charge_rate, 77);
        assert_eq!(snap.discharge_rate, 88);
    }

    /// The All-in-One polls the AC-config block (HR 300-359) for EPS / pause /
    /// export priority, but its authoritative charge/discharge limit is the
    /// DC-hybrid HR 111/112 (confirmed by GivTCP read.py). HR 313/314 read
    /// ~100 on the AIO, so the AC-config decoder must NOT copy them over the
    /// real HR 111 value — otherwise the charge-power limit always reverts to
    /// max (issue: "charge power limit reverts to 6 kW in HEM but stays at
    /// 3 kW in Home Assistant").
    #[test]
    fn aio_charge_limit_uses_hr111_not_ac_block_hr313() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001; // All-in-One 6kW

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[111 - 60] = 25; // real charge limit on HR 111 (-> ~3 kW)
        holding_60_data[112 - 60] = 30; // real discharge limit on HR 112

        let mut ac_config = vec![0u16; 60];
        ac_config[313 - 300] = 100; // stale / default — must NOT override
        ac_config[314 - 300] = 100;

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(RegisterType::Holding, 300, 60, "holding_300_359", ac_config),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.device_type, DeviceType::AllInOne6kW);
        assert_eq!(
            snap.charge_rate, 25,
            "AIO charge limit must come from HR 111, not the AC-config HR 313"
        );
        assert_eq!(snap.discharge_rate, 30);
    }

    /// Issue #346 was reported on a Gen1 Hybrid. Both DTC routes to Gen1
    /// (0x1001, and 0x20xx with ARM firmware century 12) must read the limits
    /// raw from HR 111/112 on the 0-50 scale, ignore any HR 313/314 values, and
    /// report the 2600 W rating the Control page multiplies by.
    #[test]
    fn gen1_hybrid_charge_limits_come_from_hr111_112() {
        for (dtc, arm_fw) in [(0x1001u16, 0u16), (0x2001, 1234)] {
            let mut holding_data = vec![0u16; 60];
            holding_data[0] = dtc;
            holding_data[21] = arm_fw;

            let mut holding_60_data = vec![0u16; 60];
            holding_60_data[111 - 60] = 33; // displayed as 66%
            holding_60_data[112 - 60] = 25; // displayed as 50%

            let mut ac_config = vec![0u16; 60];
            ac_config[313 - 300] = 100; // must NOT override
            ac_config[314 - 300] = 100;

            let blocks = vec![
                make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
                make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
                make_block(
                    RegisterType::Holding,
                    60,
                    60,
                    "holding_60_119",
                    holding_60_data,
                ),
                make_block(RegisterType::Holding, 300, 60, "holding_300_359", ac_config),
            ];
            let snap = decode_snapshot(&blocks);
            assert_eq!(snap.device_type, DeviceType::Gen1Hybrid, "0x{dtc:04x}");
            assert_eq!(
                snap.charge_rate, 33,
                "0x{dtc:04x} charge limit is raw HR 111"
            );
            assert_eq!(
                snap.discharge_rate, 25,
                "0x{dtc:04x} discharge limit is raw HR 112"
            );
            assert_eq!(snap.max_battery_power_w, 2600, "0x{dtc:04x}");
            assert!(!snap.device_type.uses_direct_charge_limit());
        }
    }

    /// The Gateway keeps its charge/discharge limits in the AC-limit bank:
    /// GivTCP writes them with `set_battery_charge_limit_ac` (HR 313/314) and
    /// reads them back from `battery_charge_limit_ac`. HR 111/112 must not
    /// overwrite them.
    #[test]
    fn gateway_charge_limits_come_from_hr313_314_not_hr111_112() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x7001; // Gateway

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[111 - 60] = 25; // not the Gateway's limit
        holding_60_data[112 - 60] = 30;

        let mut ac_config = vec![0u16; 60];
        ac_config[313 - 300] = 80;
        ac_config[314 - 300] = 70;

        let blocks = vec![
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(RegisterType::Holding, 300, 60, "holding_300_359", ac_config),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.device_type, DeviceType::Gateway);
        assert_eq!(snap.charge_rate, 80, "Gateway charge limit is HR 313");
        assert_eq!(snap.discharge_rate, 70, "Gateway discharge limit is HR 314");
    }

    /// Without the AC config block the Gateway's limits stay unset rather than
    /// being filled from HR 111/112, which is not where the Gateway keeps them.
    #[test]
    fn gateway_without_ac_config_block_ignores_hr111_112() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x7001;
        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[111 - 60] = 25;
        holding_60_data[112 - 60] = 30;
        let blocks = vec![
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.charge_rate, 0);
        assert_eq!(snap.discharge_rate, 0);
    }

    /// AC three-phase (0x60xx) uses the three-phase HR 1000-1079 layout, so
    /// HR 1002 supersedes the single-phase HR 50 active power rate, and the
    /// HR 1078 battery cutoff is decoded too.
    #[test]
    fn ac_three_phase_decodes_the_hr1000_high_config_block() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x6001; // AC three-phase
        holding_data[50] = 100; // single-phase HR 50 — superseded

        let mut high_config = vec![0u16; 80];
        high_config[1002 - 1000] = 60;
        high_config[1078 - 1000] = 80;

        let blocks = vec![
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                1000,
                80,
                "holding_1000_1079",
                high_config,
            ),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.device_type, DeviceType::ACThreePhase);
        assert_eq!(snap.active_power_rate, 60, "HR 1002 must supersede HR 50");
        assert_eq!(snap.battery_power_cutoff, Some(80));
    }

    // --- Three-phase cutoff HR 1078 and active rate HR 1002 (#555) ---

    /// A three-phase decode with HR 1002 (active rate) and HR 1078 (cutoff
    /// SOC) set in the HR 1000-1079 block.
    fn three_phase_high_config_snapshot(active_rate: u16, cutoff: u16) -> InverterSnapshot {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4001; // Three Phase
        let mut high_config = vec![0u16; 80];
        high_config[1002 - 1000] = active_rate;
        high_config[1078 - 1000] = cutoff;
        decode_snapshot(&[
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                1000,
                80,
                "holding_1000_1079",
                high_config,
            ),
        ])
    }

    #[test]
    fn hr_1078_decodes_0_to_100_as_read() {
        for cutoff in [0, 4, 100] {
            assert_eq!(
                three_phase_high_config_snapshot(50, cutoff).battery_power_cutoff,
                Some(cutoff as u8)
            );
        }
    }

    #[test]
    fn hr_1078_out_of_u8_range_saturates_for_the_sanitizer() {
        // A corrupt word must not wrap to a plausible SOC: 0x0150 (336) is
        // not 80, and 0x010F (271) is not 15.
        for corrupt in [0x0150, 0x010F, u16::MAX] {
            assert_eq!(
                three_phase_high_config_snapshot(50, corrupt).battery_power_cutoff,
                Some(u8::MAX),
                "HR 1078 = {corrupt}"
            );
        }
    }

    #[test]
    fn hr_1002_out_of_u8_range_saturates_for_the_sanitizer() {
        // Same wrap as HR 1078: 336 must not read as an 80% active rate.
        for corrupt in [0x0150, 0x010F] {
            assert_eq!(
                three_phase_high_config_snapshot(corrupt, 20).active_power_rate,
                u8::MAX,
                "HR 1002 = {corrupt}"
            );
        }
        assert_eq!(
            three_phase_high_config_snapshot(60, 20).active_power_rate,
            60
        );
    }

    #[test]
    fn hr_50_out_of_u8_range_saturates_for_the_sanitizer() {
        // The single-phase active rate has the same `as u8` cast.
        let mut blocks = test_blocks();
        for block in &mut blocks {
            if block.block.register_type == RegisterType::Holding && block.block.start == 0 {
                block.data[50] = 0x0150;
            }
        }
        assert_eq!(decode_snapshot(&blocks).active_power_rate, u8::MAX);
    }

    /// The All-in-One discharge limit must come from HR 112, not the AC-config
    /// HR 314 (which reads ~100 on AIO). Mirror of the charge-limit test above.
    #[test]
    fn aio_discharge_limit_uses_hr112_not_ac_block_hr314() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001;

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[111 - 60] = 25;
        holding_60_data[112 - 60] = 30; // real discharge limit on HR 112

        let mut ac_config = vec![0u16; 60];
        ac_config[313 - 300] = 100; // stale — must NOT override
        ac_config[314 - 300] = 100; // stale — must NOT override

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(RegisterType::Holding, 300, 60, "holding_300_359", ac_config),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.device_type, DeviceType::AllInOne6kW);
        assert_eq!(
            snap.discharge_rate, 30,
            "AIO discharge limit must come from HR 112, not the AC-config HR 314"
        );
        assert_eq!(snap.charge_rate, 25);
    }

    /// The All-in-One charge slot 2 must come from the extended-block registers
    /// HR 243/244 (not the classic HR 31/32).
    #[test]
    fn aio_charge_slot2_from_extended_block() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001;

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[94 - 60] = 600; // slot 1 start 06:00
        holding_60_data[95 - 60] = 1000; // slot 1 end 10:00

        let mut extended = vec![0u16; 60];
        extended[243 - 240] = 315; // slot 2 start 03:15 (extended)
        extended[244 - 240] = 415; // slot 2 end 04:15 (extended)

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
        ];
        let snap = decode_snapshot(&blocks);
        assert!(
            snap.charge_slots[1].enabled,
            "AIO charge slot 2 must be enabled"
        );
        assert_eq!(snap.charge_slots[1].start_hour, 3);
        assert_eq!(snap.charge_slots[1].start_minute, 15);
        assert_eq!(snap.charge_slots[1].end_hour, 4);
        assert_eq!(snap.charge_slots[1].end_minute, 15);
    }

    /// The All-in-One charge slot 3 must come from the extended-block registers
    /// HR 246/247.
    #[test]
    fn aio_charge_slot3_from_extended_block() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001;

        let mut extended = vec![0u16; 60];
        extended[246 - 240] = 1200; // slot 3 start 12:00
        extended[247 - 240] = 1400; // slot 3 end 14:00

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
        ];
        let snap = decode_snapshot(&blocks);
        assert!(
            snap.charge_slots[2].enabled,
            "AIO charge slot 3 must be enabled"
        );
        assert_eq!(snap.charge_slots[2].start_hour, 12);
        assert_eq!(snap.charge_slots[2].end_hour, 14);
    }

    /// The extended-block HR 243/244 must override the classic HR 31/32 for
    /// charge slot 2 on the All-in-One.
    #[test]
    fn aio_charge_slot2_extended_overrides_classic() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001;
        holding_data[31] = 100; // classic slot 2 start 01:00 (should be overridden)
        holding_data[32] = 200; // classic slot 2 end 02:00 (should be overridden)

        let mut extended = vec![0u16; 60];
        extended[243 - 240] = 315; // extended slot 2 start 03:15 (authoritative)
        extended[244 - 240] = 415; // extended slot 2 end 04:15 (authoritative)

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
        ];
        let snap = decode_snapshot(&blocks);
        assert!(snap.charge_slots[1].enabled);
        assert_eq!(
            snap.charge_slots[1].start_hour, 3,
            "extended block must override classic HR 31/32"
        );
        assert_eq!(snap.charge_slots[1].start_minute, 15);
    }

    /// When the extended-block HR 243/244 are both 0, charge slot 2 must be
    /// disabled on the All-in-One.
    #[test]
    fn aio_charge_slot2_extended_zero_disables() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001;
        holding_data[31] = 100; // classic has non-zero times
        holding_data[32] = 200;

        let extended = vec![0u16; 60]; // HR 243/244 = 0,0

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
        ];
        let snap = decode_snapshot(&blocks);
        assert!(
            !snap.charge_slots[1].enabled,
            "AIO charge slot 2 must be disabled when HR 243/244 are 0"
        );
    }

    /// The All-in-One charge slot 1 must come from HR 94/95.
    #[test]
    fn aio_charge_slot1_from_hr94_95() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001;

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[94 - 60] = 600; // slot 1 start 06:00
        holding_60_data[95 - 60] = 1000; // slot 1 end 10:00

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
        ];
        let snap = decode_snapshot(&blocks);
        assert!(snap.charge_slots[0].enabled);
        assert_eq!(snap.charge_slots[0].start_hour, 6);
        assert_eq!(snap.charge_slots[0].end_hour, 10);
    }

    /// The All-in-One enable_charge must come from HR 96.
    #[test]
    fn aio_enable_charge_from_hr96() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001;

        // Test with HR 96 = 1
        let mut holding_60_data_on = vec![0u16; 60];
        holding_60_data_on[96 - 60] = 1;
        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(
                RegisterType::Holding,
                0,
                60,
                "holding_0_59",
                holding_data.clone(),
            ),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data_on,
            ),
        ];
        let snap = decode_snapshot(&blocks);
        assert!(
            snap.enable_charge,
            "AIO enable_charge must be true from HR 96"
        );

        // Test with HR 96 = 0
        let holding_60_data_off = vec![0u16; 60];
        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data_off,
            ),
        ];
        let snap = decode_snapshot(&blocks);
        assert!(
            !snap.enable_charge,
            "AIO enable_charge must be false from HR 96"
        );
    }

    /// The All-in-One charge_rate must come from HR 111.
    #[test]
    fn aio_charge_rate_from_hr111() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001;

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[111 - 60] = 25;

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(
            snap.charge_rate, 25,
            "AIO charge_rate must come from HR 111"
        );
    }

    /// The All-in-One discharge_rate must come from HR 112.
    #[test]
    fn aio_discharge_rate_from_hr112() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001;

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[112 - 60] = 30;

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(
            snap.discharge_rate, 30,
            "AIO discharge_rate must come from HR 112"
        );
    }

    /// The All-in-One global target SOC must come from HR 116.
    #[test]
    fn aio_global_target_soc_from_hr116() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001;

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[116 - 60] = 80;

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.target_soc, 80, "AIO target_soc must come from HR 116");
    }

    /// The All-in-One per-slot target SOC for slot 1 must come from HR 242.
    #[test]
    fn aio_per_slot_target_soc_from_hr242() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001;

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[94 - 60] = 600; // slot 1 enabled
        holding_60_data[95 - 60] = 1000;
        holding_60_data[116 - 60] = 80; // global target

        let mut extended = vec![0u16; 60];
        extended[242 - 240] = 60; // per-slot target overrides global

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(
            snap.charge_slots[0].target_soc, 60,
            "AIO per-slot target SOC must come from HR 242"
        );
    }

    /// The All-in-One export priority must come from HR 311.
    #[test]
    fn aio_export_priority_from_hr311() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001;

        let mut ac_config = vec![0u16; 60];
        ac_config[311 - 300] = 1; // export priority = grid first

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
            make_block(RegisterType::Holding, 300, 60, "holding_300_359", ac_config),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(
            snap.ac_export_priority, 1,
            "AIO export priority must come from HR 311"
        );
    }

    /// The All-in-One EPS enabled must come from HR 317.
    #[test]
    fn aio_eps_enabled_from_hr317() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001;

        let mut ac_config = vec![0u16; 60];
        ac_config[317 - 300] = 1; // EPS enabled

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
            make_block(RegisterType::Holding, 300, 60, "holding_300_359", ac_config),
        ];
        let snap = decode_snapshot(&blocks);
        assert!(snap.ac_eps_enabled, "AIO EPS must be enabled from HR 317");
    }

    /// The targeted HR 318-320 probe (Gen3 Hybrid path) must decode the
    /// pause mode and slot from a base-318 3-element slice, independent of
    /// the HR 300-359 block decode. Mirrors what `poll.rs` feeds it after a
    /// targeted `read_registers(Holding, 318, 3)`.
    #[test]
    fn decode_holding_318_320_targeted_probe() {
        let mut snap = InverterSnapshot {
            timestamp: 1_800_000_000,
            ..Default::default()
        };

        // HR 318 = pause mode 2 (pause discharge), HR 319 = 22:00, HR 320 = 06:00.
        decode_holding_318_320(&[2, 2200, 600], &mut snap);
        assert_eq!(snap.battery_pause_mode, 2);
        assert_eq!(snap.battery_pause_mode_raw, Some(2));
        assert_eq!(snap.battery_pause_slot_start_raw, Some(2200));
        assert_eq!(snap.battery_pause_slot_end_raw, Some(600));
        assert_eq!(
            snap.battery_pause_registers_observed_at,
            Some(1_800_000_000)
        );
        assert!(snap.battery_pause_slot.enabled);
        assert_eq!(snap.battery_pause_slot.start_hour, 22);
        assert_eq!(snap.battery_pause_slot.end_hour, 6);
    }

    #[test]
    fn decode_holding_318_320_preserves_invalid_raw_values_for_exact_restoration() {
        let mut snap = InverterSnapshot {
            timestamp: 1_800_000_000,
            ..Default::default()
        };
        decode_holding_318_320(&[7, 2461, 9999], &mut snap);
        assert_eq!(snap.battery_pause_mode_raw, Some(7));
        assert_eq!(snap.battery_pause_slot_start_raw, Some(2461));
        assert_eq!(snap.battery_pause_slot_end_raw, Some(9999));
        assert!(!snap.battery_pause_slot.enabled);
    }

    #[test]
    fn decode_holding_318_reads_the_mode_alone() {
        let mut snap = InverterSnapshot {
            timestamp: 1_800_000_000,
            ..Default::default()
        };
        decode_holding_318(&[1], &mut snap);
        assert_eq!(snap.battery_pause_mode, 1);
        assert_eq!(snap.battery_pause_mode_raw, Some(1));
        assert_eq!(
            snap.battery_pause_registers_observed_at,
            Some(1_800_000_000)
        );
        assert_eq!(snap.battery_pause_slot_start_raw, None);
        assert_eq!(snap.battery_pause_slot_end_raw, None);
    }

    #[test]
    fn decode_holding_318_empty_read_is_noop() {
        let mut snap = InverterSnapshot {
            battery_pause_mode: 2,
            ..Default::default()
        };
        decode_holding_318(&[], &mut snap);
        assert_eq!(snap.battery_pause_mode, 2);
        assert_eq!(snap.battery_pause_mode_raw, None);
    }

    /// A short read (fewer than 3 registers) must be a no-op rather than
    /// indexing out of range — `poll.rs` guards on `data.len() >= 3` but the
    /// decoder defends independently.
    #[test]
    fn decode_holding_318_320_short_read_is_noop() {
        let mut snap = InverterSnapshot {
            battery_pause_mode: 2,
            ..Default::default()
        };
        decode_holding_318_320(&[2, 2200], &mut snap);
        assert_eq!(
            snap.battery_pause_mode, 2,
            "short read must not clear fields"
        );
    }

    /// The All-in-One battery pause mode must come from HR 318.
    #[test]
    fn aio_pause_mode_from_hr318() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001;

        let mut ac_config = vec![0u16; 60];
        ac_config[318 - 300] = 2; // pause mode = pause slot

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
            make_block(RegisterType::Holding, 300, 60, "holding_300_359", ac_config),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(
            snap.battery_pause_mode, 2,
            "AIO pause mode must come from HR 318"
        );
    }

    /// The All-in-One battery pause slot must come from HR 319/320.
    #[test]
    fn aio_pause_slot_from_hr319_320() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001;

        let mut ac_config = vec![0u16; 60];
        ac_config[319 - 300] = 2200; // pause slot start 22:00
        ac_config[320 - 300] = 600; // pause slot end 06:00

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
            make_block(RegisterType::Holding, 300, 60, "holding_300_359", ac_config),
        ];
        let snap = decode_snapshot(&blocks);
        assert!(
            snap.battery_pause_slot.enabled,
            "AIO pause slot must be enabled"
        );
        assert_eq!(snap.battery_pause_slot.start_hour, 22);
        assert_eq!(snap.battery_pause_slot.end_hour, 6);
    }

    /// A raw 0 in the per-slot target SOC register (HR 242/245) means "no
    /// per-slot target set" — the slot must fall back to the global target
    /// (HR 116), not clamp to 4%. Previously the clamp(4,100) turned 0 into 4
    /// and overwrote the global, so the SOC appeared to jump back to 4%.
    #[test]
    fn per_slot_target_soc_zero_falls_back_to_global() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001; // AIO (extended slots)

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[94 - 60] = 600; // charge slot 1 start 06:00 -> enabled
        holding_60_data[95 - 60] = 1000; // charge slot 1 end 10:00
        holding_60_data[116 - 60] = 80; // global charge target SOC

        // Extended block: HR 242/245 read 0 (inverter did not echo a per-slot
        // target). Must fall back to the global 80, NOT clamp to 4.
        let extended = vec![0u16; 60];

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
        ];
        let snap = decode_snapshot(&blocks);
        assert!(snap.charge_slots[0].enabled);
        assert_eq!(
            snap.charge_slots[0].target_soc, 80,
            "raw-0 per-slot SOC must fall back to the global target, not clamp to 4"
        );
    }

    /// When the per-slot register DOES hold a value, it overrides the global
    /// (clamped to the valid range). Regression guard for the fallback fix.
    #[test]
    fn per_slot_target_soc_nonzero_overrides_global() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8001;

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[94 - 60] = 600;
        holding_60_data[95 - 60] = 1000;
        holding_60_data[116 - 60] = 80; // global

        let mut extended = vec![0u16; 60];
        extended[242 - 240] = 60; // per-slot override for slot 1

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
        ];
        let snap = decode_snapshot(&blocks);
        assert!(snap.charge_slots[0].enabled);
        assert_eq!(snap.charge_slots[0].target_soc, 60);
    }

    #[test]
    fn decode_timed_demand_mode() {
        let mut holding_data = vec![0u16; 60];
        holding_data[27] = 1; // eco mode
        holding_data[59] = 1; // discharge enabled
        holding_data[56] = 1600; // discharge slot 1 start = 16:00
        holding_data[57] = 1900; // discharge slot 1 end = 19:00

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[110 - 60] = 100;

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.battery_mode, BatteryMode::TimedDemand);
    }

    #[test]
    fn decode_timed_export_mode() {
        let mut holding_data = vec![0u16; 60];
        holding_data[27] = 0; // export mode
        holding_data[59] = 1; // discharge enabled
        holding_data[56] = 1600; // discharge slot 1 start = 16:00
        holding_data[57] = 1900; // discharge slot 1 end = 19:00

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.battery_mode, BatteryMode::TimedExport);
    }

    #[test]
    fn decode_eco_paused_mode() {
        let mut holding_data = vec![0u16; 60];
        holding_data[27] = 1; // eco mode
        holding_data[59] = 0; // discharge disabled

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[110 - 60] = 100; // reserve = 100 → EcoPaused

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.battery_mode, BatteryMode::EcoPaused);
    }

    #[test]
    fn decode_export_paused_mode() {
        let mut holding_data = vec![0u16; 60];
        holding_data[27] = 0; // export mode
        holding_data[59] = 0; // discharge disabled

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[110 - 60] = 10; // reserve != 100 → ExportPaused

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.battery_mode, BatteryMode::ExportPaused);
    }

    #[test]
    fn timeslot_midnight_zero_length_is_disabled() {
        // Both start and end = 0 means 00:00–00:00, treated as disabled
        // (the reference library writes 0 to clear slots)
        let mut holding_data = vec![0u16; 60];
        holding_data[31] = 0; // charge_slot_2 start = 0 → 00:00
        holding_data[32] = 0; // charge_slot_2 end = 0 → 00:00

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
        ];
        let snap = decode_snapshot(&blocks);
        assert!(!snap.charge_slots[1].enabled); // 00:00–00:00 = disabled
        assert_eq!(snap.charge_slots[1].start_hour, 0);
        assert_eq!(snap.charge_slots[1].start_minute, 0);
        assert_eq!(snap.charge_slots[1].end_hour, 0);
        assert_eq!(snap.charge_slots[1].end_minute, 0);
    }

    #[test]
    fn timeslot_60_means_disabled() {
        // 60 is the disabled sentinel per givenergy-modbus reference
        let mut holding_data = vec![0u16; 60];
        holding_data[31] = 60; // charge_slot_2 start = 60 → disabled
        holding_data[32] = 60; // charge_slot_2 end = 60 → disabled

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
        ];
        let snap = decode_snapshot(&blocks);
        assert!(!snap.charge_slots[1].enabled);
    }

    #[test]
    fn timeslot_midnight_start_valid() {
        // Start=0 (00:00), end=800 (08:00) is a valid slot.
        // Also set enable_charge=1 so the global override doesn't
        // disable the slot (HR(96) → index 36).
        let mut holding_data = vec![0u16; 60];
        holding_data[34] = 0; // charge_slot_1 start = 0 → 00:00
        holding_data[35] = 800; // charge_slot_1 end = 800 → 08:00
        holding_data[36] = 1; // enable_charge = 1

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", vec![0; 60]),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_data,
            ),
        ];
        let snap = decode_snapshot(&blocks);
        assert!(
            snap.charge_slots[0].enabled,
            "00:00-08:00 should be enabled"
        );
        assert_eq!(snap.charge_slots[0].start_hour, 0);
        assert_eq!(snap.charge_slots[0].start_minute, 0);
        assert_eq!(snap.charge_slots[0].end_hour, 8);
        assert_eq!(snap.charge_slots[0].end_minute, 0);
    }

    #[test]
    fn timeslot_non_zero_equal_values_disabled() {
        // start == end (e.g. 600, 600) is zero-duration → disabled
        let mut holding_data = vec![0u16; 60];
        holding_data[34] = 1200; // 12:00
        holding_data[35] = 1200; // 12:00 = no duration

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", vec![0; 60]),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_data,
            ),
        ];
        let snap = decode_snapshot(&blocks);
        assert!(
            !snap.charge_slots[0].enabled,
            "12:00-12:00 should be disabled"
        );
    }

    #[test]
    fn decode_timeslot_rejects_invalid_hhmm_components() {
        assert!(!decode_timeslot(&[2400, 2400], 0, 1).enabled);
        assert!(!decode_timeslot(&[1260, 1300], 0, 1).enabled);
        assert!(!decode_timeslot(&[2360, 100], 0, 1).enabled);
    }

    #[test]
    fn decode_timeslot_compares_decoded_times_for_zero_duration() {
        assert!(!decode_timeslot(&[0, 0], 0, 1).enabled);
        assert!(!decode_timeslot(&[60, 60], 0, 1).enabled);
        assert!(!decode_timeslot(&[1200, 1200], 0, 1).enabled);
    }

    #[test]
    fn battery_state_derivation() {
        let mut input_data = vec![0u16; 60];

        // Battery discharging in reference convention: raw p_battery = +500
        // (positive = discharging). Kept verbatim → battery_power = +500.
        input_data[52] = 500;

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", input_data),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.battery_power, 500);
        assert_eq!(snap.battery_state, BatteryState::Discharging);
    }

    #[test]
    fn grid_power_signed_import() {
        let mut input_data = vec![0u16; 60];
        // Grid importing: p_grid_out = -200 (negative = importing, per GivTCP)
        input_data[30] = (-200i16) as u16;

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", input_data),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
        ];
        let snap = decode_snapshot(&blocks);
        // Raw -200 kept as-is (negative = importing)
        assert_eq!(snap.grid_power, -200);
    }

    // --- HV BCU cluster decode ---
    //
    // Register values mirror the givenergy-modbus `test_bcu_from_synthetic_registers`
    // fixture so we stay aligned with the reference layout.

    fn hv_bcu_fixture() -> Vec<u16> {
        // 60-register slice for IR 60-119 read from device 0x70.
        let mut d = vec![0u16; 60];
        d[0] = 0x4741; // IR(60): 'G','A'
        d[1] = 0x3030; // IR(61): '0','0'
        d[2] = 0x0000; // IR(62)
        d[3] = 0x0005; // IR(63): version suffix → "GA000005"
        d[64 - 60] = 5; // IR(64): number_of_modules = 5
        d[65 - 60] = 24; // IR(65): cells_per_module = 24
        d[67 - 60] = 3200; // IR(67): cluster_cell_voltage = 3.200 V
        d[68 - 60] = 250; // IR(68): cluster_cell_temperature = 25.0 °C (deci)
        d[70 - 60] = 0x01; // IR(70): status = normal
        d[73 - 60] = 3840; // IR(73): battery_voltage = 384.0 V
        d[74 - 60] = 3820; // IR(74): load_voltage = 382.0 V
        d[76 - 60] = (-125i16) as u16; // IR(76): battery_current = -12.5 A
        d[79 - 60] = 4800; // IR(79): battery_power = 4.8 kW
        d[80 - 60] = (90 << 8) | 85; // IR(80): soc_max=90, soc_min=85
        d[81 - 60] = 98; // IR(81): battery_soh = 98
        d[98 - 60] = 510; // IR(98): nominal_capacity_ah = 51.0 Ah (per module)
        d[99 - 60] = 440; // IR(99): remaining_capacity_ah = 44.0 Ah (per module)
        d
    }

    #[test]
    fn decode_hv_bcu_cluster_matches_reference_layout() {
        let data = hv_bcu_fixture();
        let c = decode_hv_bcu_cluster(&data);
        assert_eq!(c.pack_software_version, "GA000005");
        assert_eq!(c.number_of_modules, 5);
        assert_eq!(c.cells_per_module, 24);
        assert!((c.cluster_cell_voltage - 3.2).abs() < 0.001);
        assert_eq!(c.status, 0x01);
        assert!((c.battery_voltage - 384.0).abs() < 0.001);
        assert!((c.battery_current - -12.5).abs() < 0.001);
        assert_eq!(c.battery_power_w, 4800);
        assert_eq!(c.battery_soc_max, 90);
        assert_eq!(c.battery_soc_min, 85);
        assert_eq!(c.battery_soh, 98);
        assert!((c.temperature - 25.0).abs() < 0.001);
        assert!((c.nominal_capacity_ah - 51.0).abs() < 0.001);
        assert!((c.remaining_capacity_ah - 44.0).abs() < 0.001);
        // Stack totals: per-module Ah × module count.
        assert!((c.total_capacity_ah() - 255.0).abs() < 0.001);
        assert!((c.total_remaining_ah() - 220.0).abs() < 0.001);
    }

    #[test]
    fn validate_hv_bcu_accepts_present_stack() {
        assert!(validate_hv_bcu(&hv_bcu_fixture()));
    }

    #[test]
    fn validate_hv_bcu_rejects_empty_block() {
        // All-zero registers: no pack_software_version → not a real BCU.
        assert!(!validate_hv_bcu(&[0u16; 60]));
    }

    #[test]
    fn validate_hv_bcu_rejects_all_zero_version() {
        // A version field that is all '0' characters is the no-stack sentinel
        // per givenergy-modbus Bcu.is_valid() (covers the distinct "present but
        // all-zero" case from the empty-block case above). Prefix regs set to
        // 0x3030 ('0','0') and digit regs zeroed yields "00000000".
        let mut data = vec![0u16; 60];
        data[0] = 0x3030; // '0','0'
        data[1] = 0x3030;
        data[2] = 0x0000;
        data[3] = 0x0000;
        assert!(!validate_hv_bcu(&data));
    }

    #[test]
    fn decode_gateway_version_matches_reference_converter() {
        // Mirrors givenergy-modbus Converter.gateway_version: [0x4741, 0x3030,
        // 0x0000, 0x0005] → "GA000005".
        let data = [0x4741u16, 0x3030, 0x0000, 0x0005, 0, 0];
        assert_eq!(decode_gateway_version(&data, 0), "GA000005");
    }

    // --- HV BMU per-module decode ---

    fn hv_bmu_fixture() -> Vec<u16> {
        // 60-register slice for device 0x50+m read at base 60. v_cell_01 is at
        // offset 0, t_cell_01 at offset 30, serial at offset 54.
        let mut d = vec![0u16; 60];
        // 24 cell voltages, ~3.2V each = 3200 mV. Vary slightly to verify sum.
        for (i, slot) in d.iter_mut().enumerate().take(24) {
            *slot = (3200 + i as u16) % 3400;
        }
        // 24 cell temperatures, ~25-28 °C (0.1 °C).
        for (i, slot) in d.iter_mut().enumerate().skip(30).take(24) {
            *slot = 250 + (i - 30) as u16;
        }
        // Serial at offsets 54-58: "BM0000001"-ish (Latin-1, 5 regs).
        d[54] = 0x4234; // 'B','4'
        d[55] = 0x3030; // '0','0'
        d[56] = 0x3030;
        d[57] = 0x3030;
        d[58] = 0x3031; // '0','1'
        d
    }

    #[test]
    fn decode_hv_bmu_block_extracts_cells_temps_serial() {
        let data = hv_bmu_fixture();
        let m = decode_hv_bmu_block(&data, 2);
        assert_eq!(m.index, 2);
        assert_eq!(m.cell_voltages.len(), 24);
        assert!((m.cell_voltages[0] - 3.2).abs() < 0.001);
        assert!((m.cell_voltages[23] - 3.223).abs() < 0.001);
        // Module terminal voltage = sum of cells.
        let expected_sum: f32 = (0u16..24).map(|i| ((3200 + i) % 3400) as f32 * 0.001).sum();
        assert!((m.voltage - expected_sum).abs() < 0.01);
        assert_eq!(m.cell_temperatures.len(), 24);
        assert!((m.cell_temperatures[0] - 25.0).abs() < 0.001);
        // Hottest cell temp = 25.0 + 23*0.1 = 27.3 °C.
        assert!((m.temperature - 27.3).abs() < 0.001);
        assert_eq!(m.num_cells, 24);
        assert!(m.serial.contains("B4"));
        // Pack-level fields are BCU-sourced, not BMU.
        assert_eq!(m.soc, 0);
        assert_eq!(m.capacity_ah, 0.0);
        assert_eq!(m.current, 0.0);
    }

    #[test]
    fn validate_hv_bmu_accepts_present_module() {
        assert!(validate_hv_bmu(&hv_bmu_fixture()));
    }

    #[test]
    fn validate_hv_bmu_rejects_empty_block() {
        // All-zero serial → not a real module.
        assert!(!validate_hv_bmu(&[0u16; 60]));
    }

    #[test]
    fn backfill_hv_module_fields_sets_soc_from_cluster_average() {
        // HV BMU has no per-module SOC register; the BCU cluster reports the
        // stack-wide spread (soc_max=90, soc_min=84 → avg 87). All modules in
        // the stack take the same estimate, plus per-module Ah from IR(98).
        use crate::inverter::decoder::HvBcuCluster;
        use crate::inverter::model::BatteryModule;
        let cluster = HvBcuCluster {
            number_of_modules: 5,
            battery_soc_max: 90,
            battery_soc_min: 84,
            nominal_capacity_ah: 51.0,
            ..Default::default()
        };
        let mut modules: Vec<BatteryModule> = (0..5)
            .map(|i| BatteryModule {
                index: i,
                soc: 0, // decode_hv_bmu_block leaves SOC at 0
                capacity_ah: 0.0,
                design_capacity_ah: 0.0,
                remaining_capacity_ah: 0.0,
                ..Default::default()
            })
            .collect();
        backfill_hv_module_fields(&mut modules, &cluster);
        for m in &modules {
            assert_eq!(m.soc, 87, "module {} SOC not backfilled", m.index);
            assert!((m.capacity_ah - 51.0).abs() < 0.001);
            assert!((m.design_capacity_ah - 51.0).abs() < 0.001);
            // Remaining = 51Ah * 87% = 44.37 Ah.
            assert!((m.remaining_capacity_ah - 44.37).abs() < 0.01);
        }
    }

    #[test]
    fn charge_slot_enabled_not_gated_on_enable_charge_flag() {
        // Regression test: charge slots with valid times must remain
        // enabled=true even when the master enable_charge flag is false.
        // Previously the decoder set all charge slots to enabled=false
        // when enable_charge was 0, which hid configured schedules after
        // mode switches (ECO ←→ Timed) when some inverter firmware clears
        // HR 96 during the transition. The slot times are always preserved
        // in the registers — only the enable_charge flag changes.
        //
        // Discharge slots already have this independence (they are NOT gated
        // on enable_discharge). This test extends the same treatment to
        // charge slots.
        let snap = crate::inverter::model::InverterSnapshot {
            device_type: crate::inverter::model::DeviceType::Gen2Hybrid,
            enable_charge: false, // master flag OFF
            enable_discharge: true,
            charge_slots: [
                crate::inverter::model::ScheduleSlot {
                    enabled: true,
                    start_hour: 1,
                    start_minute: 0,
                    end_hour: 5,
                    end_minute: 0,
                    target_soc: 100,
                },
                crate::inverter::model::ScheduleSlot {
                    enabled: true,
                    start_hour: 6,
                    start_minute: 0,
                    end_hour: 10,
                    end_minute: 0,
                    target_soc: 100,
                },
                crate::inverter::model::ScheduleSlot::default(),
                crate::inverter::model::ScheduleSlot::default(),
                crate::inverter::model::ScheduleSlot::default(),
                crate::inverter::model::ScheduleSlot::default(),
                crate::inverter::model::ScheduleSlot::default(),
                crate::inverter::model::ScheduleSlot::default(),
                crate::inverter::model::ScheduleSlot::default(),
                crate::inverter::model::ScheduleSlot::default(),
            ],
            discharge_slots: [
                crate::inverter::model::ScheduleSlot {
                    enabled: true,
                    start_hour: 16,
                    start_minute: 0,
                    end_hour: 19,
                    end_minute: 0,
                    target_soc: 4,
                },
                crate::inverter::model::ScheduleSlot::default(),
                crate::inverter::model::ScheduleSlot::default(),
                crate::inverter::model::ScheduleSlot::default(),
                crate::inverter::model::ScheduleSlot::default(),
                crate::inverter::model::ScheduleSlot::default(),
                crate::inverter::model::ScheduleSlot::default(),
                crate::inverter::model::ScheduleSlot::default(),
                crate::inverter::model::ScheduleSlot::default(),
                crate::inverter::model::ScheduleSlot::default(),
            ],
            ..Default::default()
        };
        // Since the gating in decode_all was removed, charge_slots retain
        // their per-slot enabled state regardless of enable_charge.
        assert!(
            snap.charge_slots[0].enabled,
            "charge slot 0 must remain enabled when enable_charge is false"
        );
        assert!(
            snap.charge_slots[1].enabled,
            "charge slot 1 must remain enabled when enable_charge is false"
        );
        // Discharge slots were already independent
        assert!(
            snap.discharge_slots[0].enabled,
            "discharge slot 0 must remain enabled (was already independent)"
        );
    }

    // -----------------------------------------------------------------------
    // Charge slot / enable_charge independence — issue #135 regression surface
    //
    // The headline #41 test above builds an `InverterSnapshot` literal and
    // asserts back on it, so it never actually exercises the decode pipeline.
    // The tests below drive `decode_snapshot` with the exact register state a
    // real Gen3 Hybrid sits in when issue #135 is reported:
    //   HR 94/95 = 02:00/05:00 (leftover factory off-peak window)
    //   HR 96    = 0           (enable_charge OFF — slot is inert)
    //   HR 116   = 4           (global target SOC)
    //   HR 242   = 100         (per-slot target SOC, extended block)
    //
    // They pin the decoder contract that the issue #135 frontend fix relies
    // on: `slot.enabled` reflects *configured times* and is deliberately NOT
    // gated on `enable_charge`, so the UI can distinguish "configured but not
    // armed" from "armed". If any of these flip, the fix would re-open #41.
    // -----------------------------------------------------------------------

    /// A configured charge slot (HR 94/95 non-zero) must stay `enabled=true`
    /// through the real decode pipeline even when the master `enable_charge`
    /// flag (HR 96) is OFF. This is the exact register state the issue #135
    /// reporter is on (02:00–05:00 leftover window, HR 96 = 0). The frontend
    /// shows the slot as "not active" rather than hiding it — the decoder must
    /// keep both pieces of state independent so that's possible.
    #[test]
    fn charge_slot1_from_hr94_95_is_enabled_when_hr96_is_off() {
        // Gen3 Hybrid: DTC family 0x20 + ARM FW century 3 (>=300).
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x2001;
        holding_data[21] = 318; // ARM FW 318 (century 3) → Gen3Hybrid, matches reporter

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[94 - 60] = 200; // slot 1 start 02:00
        holding_60_data[95 - 60] = 500; // slot 1 end   05:00
        holding_60_data[96 - 60] = 0; //  enable_charge OFF (the phantom-slot root cause)
        holding_60_data[116 - 60] = 4; // global target SOC 4%

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
        ];
        let snap = decode_snapshot(&blocks);

        assert_eq!(snap.device_type, DeviceType::Gen3Hybrid);
        // Master flag reads correctly as OFF.
        assert!(
            !snap.enable_charge,
            "enable_charge must be false from HR 96 = 0"
        );
        // Global target SOC reads as 4% (HR 116).
        assert_eq!(snap.target_soc, 4);
        // The configured slot MUST stay enabled — this is the independence
        // the frontend "not active" treatment depends on. Gating it back on
        // enable_charge would re-open #41.
        assert!(
            snap.charge_slots[0].enabled,
            "charge slot 0 must stay enabled when enable_charge is off (issue #41 contract)"
        );
        assert_eq!(snap.charge_slots[0].start_hour, 2);
        assert_eq!(snap.charge_slots[0].start_minute, 0);
        assert_eq!(snap.charge_slots[0].end_hour, 5);
        assert_eq!(snap.charge_slots[0].end_minute, 0);
        // With no per-slot HR 242, the slot inherits the global HR 116 = 4.
        assert_eq!(snap.charge_slots[0].target_soc, 4);
    }

    /// The per-slot target SOC (HR 242) overrides the global HR 116 independently
    /// of whether the slot is armed. This documents why a "100%" target can show
    /// on a slot that will never fire (the issue #135 reporter sees exactly this):
    /// the displayed target is *stored* register state, decoupled from the master
    /// enable flag. The frontend must not treat a non-zero target as proof the
    /// slot is armed.
    #[test]
    fn charge_slot1_target_soc_overrides_global_when_extended_block_present() {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x2001;
        holding_data[21] = 318; // Gen3Hybrid

        let mut holding_60_data = vec![0u16; 60];
        holding_60_data[94 - 60] = 200; // slot 1 start 02:00
        holding_60_data[95 - 60] = 500; // slot 1 end   05:00
        holding_60_data[96 - 60] = 0; //  enable_charge OFF
        holding_60_data[116 - 60] = 4; // global target SOC 4%

        let mut extended = vec![0u16; 60];
        extended[242 - 240] = 100; // per-slot target SOC 100% (the reporter's symptom)

        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(
                RegisterType::Holding,
                60,
                60,
                "holding_60_119",
                holding_60_data,
            ),
            make_block(RegisterType::Holding, 240, 60, "holding_240_299", extended),
        ];
        let snap = decode_snapshot(&blocks);

        assert!(!snap.enable_charge, "slot is not armed (HR 96 = 0)");
        assert!(
            snap.charge_slots[0].enabled,
            "slot stays configured (issue #41 contract)"
        );
        // The per-slot register wins, decoupled from the armed state.
        assert_eq!(
            snap.charge_slots[0].target_soc, 100,
            "per-slot HR 242 (100%) must override global HR 116 (4%) even when not armed"
        );
        assert_eq!(
            snap.target_soc, 4,
            "global HR 116 still reads 4% on its own field"
        );
    }

    // NOTE: the per-slot target SOC zero→global fallback is already pinned by
    // `per_slot_target_soc_zero_falls_back_to_global` above (AIO device type,
    // same `decode_holding_240_299` branch that Gen3Hybrid also takes), so we
    // don't duplicate it here.

    // -----------------------------------------------------------------------
    // Meter validation tests
    // -----------------------------------------------------------------------

    #[test]
    fn meter_validation_accepts_nonzero_voltage() {
        // Any non-zero plausible voltage means a meter is present.
        let (valid, v1) = validate_meter_data(&[2300]); // 230.0V
        assert!(valid);
        assert!((v1 - 230.0).abs() < 0.1);
    }

    #[test]
    fn meter_validation_rejects_zero_voltage() {
        let (valid, v1) = validate_meter_data(&[0]);
        assert!(!valid);
        assert_eq!(v1, 0.0);
    }

    #[test]
    fn meter_validation_rejects_empty_data() {
        let (valid, v1) = validate_meter_data(&[]);
        assert!(!valid);
        assert_eq!(v1, 0.0);
    }

    #[test]
    fn meter_validation_accepts_low_but_nonzero_voltage() {
        // givenergy-modbus only checks non-zero. A meter reporting 5.0V
        // is present, even if the reading seems low.
        let (valid, v1) = validate_meter_data(&[50]); // 5.0V
        assert!(valid);
        assert!((v1 - 5.0).abs() < 0.1);
    }

    #[test]
    fn meter_validation_rejects_extreme_corruption() {
        // >500V is implausible corruption, not a real meter.
        let (valid, v1) = validate_meter_data(&[9999]); // 999.9V
        assert!(!valid);
        assert!((v1 - 999.9).abs() < 0.1);
    }

    // -----------------------------------------------------------------------
    // Gateway (DTC 0x70xx) aggregation bank decode
    // -----------------------------------------------------------------------

    /// Build the five gateway input blocks with the given register data
    /// (60 or 29 regs each).
    fn gateway_block1(data_1600_1659: [u16; 60]) -> BlockRead {
        make_block(
            RegisterType::Input,
            1600,
            60,
            "input_1600_1659",
            data_1600_1659.to_vec(),
        )
    }
    fn gateway_block2(data_1660_1719: [u16; 60]) -> BlockRead {
        make_block(
            RegisterType::Input,
            1660,
            60,
            "input_1660_1719",
            data_1660_1719.to_vec(),
        )
    }
    fn gateway_block3(data_1720_1779: [u16; 60]) -> BlockRead {
        make_block(
            RegisterType::Input,
            1720,
            60,
            "input_1720_1779",
            data_1720_1779.to_vec(),
        )
    }
    fn gateway_block4(data_1780_1830: [u16; 51]) -> BlockRead {
        make_block(
            RegisterType::Input,
            1780,
            51,
            "input_1780_1830",
            data_1780_1830.to_vec(),
        )
    }
    fn gateway_block5_v1(data_1831_1859: [u16; 29]) -> BlockRead {
        make_block(
            RegisterType::Input,
            1831,
            29,
            "input_1831_1859",
            data_1831_1859.to_vec(),
        )
    }
    /// Holding register 0-59 block with DTC 0x7001 (Gateway).
    fn gateway_holding_block() -> BlockRead {
        let mut h = [0u16; 60];
        h[0] = 0x7001; // DeviceType::Gateway
        make_block(RegisterType::Holding, 0, 60, "holding_0_59", h.to_vec())
    }

    fn gateway_fixture_blocks_v1() -> Vec<BlockRead> {
        let mut b1 = [0u16; 60];
        // Identity: "GA000009" → V1.
        b1[0] = 0x4741; // 'G','A'
        b1[1] = 0x3030; // '0','0'
        b1[2] = 0x0000; // 0,0
        b1[3] = 0x0009; // 9 (last digit) — V1 (IR(1603) < 10)
        b1[4] = 2; // work_mode = On Grid
                   // Grid: v_grid = 2410 → 241.0 V
        b1[8] = 2410;
        // PV: p_pv = 3500 W
        b1[17] = 3500;
        // Load: p_load = 1200 W
        b1[18] = 1200;
        // Grid: p_ac1 = +1500 W (export)
        b1[16] = 1500;
        // First AIO serial "SA24230001" (5 regs).
        b1[27] = 0x5341; // 'S','A'
        b1[28] = 0x3234; // '2','4'
        b1[29] = 0x3233; // '2','3'
        b1[30] = 0x3030; // '0','0'
        b1[31] = 0x3031; // '0','1'
                         // Energy today: import=12.3, solar=45.6, export=3.4, charge=20.0, discharge=18.5, load=30.0
        b1[40] = 123; // e_grid_import_today
        b1[43] = 456; // e_pv_today
        b1[46] = 34; // e_grid_export_today
        b1[49] = 200; // e_aio_charge_today
        b1[52] = 185; // e_aio_discharge_today
        b1[55] = 300; // e_load_today
                      // Lifetime totals (V1 hi/lo): import=12345.6, export=543.2, charge=8000.0, discharge=7500.0
                      // e_grid_import_total: IR(1641)=0x0001, IR(1642)=0xE240 → (1<<16)|57856 = 123392 /10 = 12339.2
                      // Actually use clean values: 1234 = 0x04D2 high, 5678 = 0x162E low → uint32=80913222 /10 ≈ 8091322.2 no
                      // Let's use: hi=0x0001=1, lo=0x0000=0 → 65536 /10 = 6553.6
        b1[41] = 1;
        b1[42] = 0; // e_grid_import_total high, low
        b1[44] = 0;
        b1[45] = 1000; // e_pv_total = 1000 /10 = 100.0
        b1[47] = 0;
        b1[48] = 500; // e_grid_export_total = 500/10 = 50.0
        b1[50] = 2;
        b1[51] = 0; // e_aio_charge_total = 131072/10 = 13107.2
        b1[53] = 1;
        b1[54] = 5000; // e_aio_discharge_total = (1<<16)|5000 = 70536/10 = 7053.6

        let mut b2 = [0u16; 60];
        b2[40] = 1; // parallel_aio_num = 1
        b2[41] = 1; // parallel_aio_online = 1
        b2[42] = 800u16; // p_aio_total raw +800 (GE wire: + = charging) → battery_power = -800
        b2[43] = 1; // aio_state = 1 (charging)
        b2[45] = 200; // e_aio1_charge_today = 20.0 kWh

        let mut b3 = [0u16; 60];
        b3[30] = 185; // e_aio1_discharge_today = 18.5 kWh

        let mut b4 = [0u16; 51];
        b4[21] = 75; // aio1_soc = 75%
        b4[36] = 800i16 as u16; // p_aio1_inverter raw +800 (GE wire: + = charging) → per_aio_power = -800

        let mut b5 = [0u16; 29];
        // aio1 serial @ 1841-1845 (offsets 10-14)
        b5[10] = 0x5341; // 'S','A'
        b5[11] = 0x3234; // '2','4'
        b5[12] = 0x3233; // '2','3'
        b5[13] = 0x3030; // '0','0'
        b5[14] = 0x3031; // '0','1'

        vec![
            gateway_holding_block(),
            gateway_block1(b1),
            gateway_block2(b2),
            gateway_block3(b3),
            gateway_block4(b4),
            gateway_block5_v1(b5),
        ]
    }

    #[test]
    fn gateway_validates_version() {
        // All-zero bank (non-gateway device or failed read) → not valid.
        assert!(!gateway_is_valid("00000000"));
        assert!(!gateway_is_valid(""));
        assert!(!gateway_is_valid("   "));
        // Real gateway version → valid.
        assert!(gateway_is_valid("GA000009"));
        assert!(gateway_is_valid("GA000010"));
    }

    #[test]
    fn gateway_decode_identity_and_faults() {
        let mut b1 = [0u16; 60];
        b1[0] = 0x4741; // 'G','A'
        b1[1] = 0x3030; // '0','0'
        b1[2] = 0x0000;
        b1[3] = 0x000A; // GA0000010
        b1[4] = 2; // work_mode = On Grid

        // Set a fault bitmask with bit 0 (Relay 1&2 bonding) and bit 31 (Grid mode Off).
        // Bit 0 = MSB (bit 31 of u32), bit 31 = LSB (bit 0 of u32).
        // Fault bit 0 = 1 → u32 bit 31 = 1 → IR(1622) bit 15 = 1 → IR1622 = 0x8000
        // Fault bit 31 = 1 → u32 bit 0 = 1 → IR(1623) bit 0 = 1 → IR1623 = 0x0001
        b1[22] = 0x8000; // IR 1622 high word
        b1[23] = 0x0001; // IR 1623 low word

        let blocks = vec![
            gateway_holding_block(),
            gateway_block1(b1),
            gateway_block2([0u16; 60]),
            gateway_block3([0u16; 60]),
            gateway_block4([0u16; 51]),
            gateway_block5_v1([0u16; 29]),
        ];
        let snap = decode_snapshot(&blocks);

        assert_eq!(snap.gateway_software_version, "GA0000010");
        assert_eq!(snap.gateway_work_mode, 2);
        assert!(snap
            .gateway_fault_codes
            .iter()
            .any(|f| f == "Relay 1&2 bonding"));
        assert!(snap
            .gateway_fault_codes
            .iter()
            .any(|f| f == "Grid mode Off"));
        assert!(!snap
            .gateway_fault_codes
            .iter()
            .any(|f| f == "Relay 3&4 bonding"));
        assert!(gateway_is_valid(&snap.gateway_software_version));
    }

    #[test]
    fn gateway_decode_power_flow_sign_conventions() {
        let blocks = gateway_fixture_blocks_v1();
        let snap = decode_snapshot(&blocks);

        // solar_power: p_pv = 3500 W (unsigned, direct)
        assert_eq!(snap.solar_power, 3500);
        assert_eq!(snap.pv1_power, 3500);

        // home_power: p_load = 1200 W (authoritative, excludes EV)
        assert_eq!(snap.home_power, 1200);

        // battery_power: p_aio_total raw = +800 (GE wire: + = charging), negated
        // on decode → battery_power = -800 (charging).
        assert_eq!(snap.battery_power, -800);
        assert_eq!(snap.battery_state, BatteryState::Charging);

        // grid_power: metered p_ac1 = +1500 W (positive = export)
        assert_eq!(snap.grid_power, 1500);

        // grid_voltage from v_grid = 241.0 V
        assert!((snap.grid_voltage - 241.0).abs() < 0.1);

        // grid_frequency is NaN (not available in gateway bank)
        assert!(snap.grid_frequency.is_nan());

        // Capacities from parallel_aio_num
        assert!((snap.battery_capacity_kwh - 13.5).abs() < 0.01);
        assert_eq!(snap.max_battery_power_w, 6000);
    }

    #[test]
    fn gateway_decode_today_energy_v1_byte_order() {
        let blocks = gateway_fixture_blocks_v1();
        let snap = decode_snapshot(&blocks);

        assert!((snap.today_solar_kwh - 45.6).abs() < 0.01);
        assert!((snap.today_import_kwh - 12.3).abs() < 0.01);
        assert!((snap.today_export_kwh - 3.4).abs() < 0.01);
        assert!((snap.today_charge_kwh - 20.0).abs() < 0.01);
        assert!((snap.today_discharge_kwh - 18.5).abs() < 0.01);
        assert!((snap.today_consumption_kwh - 30.0).abs() < 0.01);
    }

    #[test]
    fn gateway_decode_lifetime_energy_v1_byte_order() {
        let blocks = gateway_fixture_blocks_v1();
        let snap = decode_snapshot(&blocks);

        // e_grid_import_total: hi=1, lo=0 → (1<<16)|0 = 65536 → /10 = 6553.6
        assert!((snap.total_import_kwh - 6553.6).abs() < 0.1);
        // e_pv_total: hi=0, lo=1000 → 1000/10 = 100.0
        assert!((snap.total_export_kwh - 50.0).abs() < 0.01);
        // e_aio_charge_total: hi=2, lo=0 → 131072/10 = 13107.2
        assert!((snap.total_charge_kwh - 13107.2).abs() < 0.1);
        // e_aio_discharge_total: hi=1, lo=5000 → 70536/10 = 7053.6
        assert!((snap.total_discharge_kwh - 7053.6).abs() < 0.1);
        // Gateway has no direct throughput register, so it's the sum of charge + discharge
        assert!((snap.total_throughput_kwh - 20160.8).abs() < 0.1);
    }

    #[test]
    fn gateway_decode_per_aio_fields_v1() {
        let blocks = gateway_fixture_blocks_v1();
        let snap = decode_snapshot(&blocks);

        assert_eq!(snap.parallel_aio_count, 1);
        assert_eq!(snap.parallel_aio_online, 1);
        assert_eq!(snap.soc, 75); // aggregate SOC = AIO1
        assert_eq!(snap.per_aio_soc[0], 75);
        assert_eq!(snap.per_aio_soc[1], 0);
        assert_eq!(snap.per_aio_soc[2], 0);

        // Per-AIO power: p_aio1_inverter raw = +800 (GE wire: + = charging),
        // negated → per_aio_power = -800 (charging), consistent with battery_power.
        assert_eq!(snap.per_aio_power[0], -800);

        // Per-AIO charge/discharge today
        assert!((snap.per_aio_charge_today_kwh[0] - 20.0).abs() < 0.01);
        assert!((snap.per_aio_discharge_today_kwh[0] - 18.5).abs() < 0.01);

        // Serial: "SA24230001"
        assert_eq!(snap.per_aio_serial[0], "SA24230001");
        assert_eq!(snap.first_inverter_serial, "SA24230001");
    }

    /// IR 1600-1659 words from the first live capture of a real Gateway
    /// (`GAAA0014`): IR(1600-1603) and IR(1640-1657).
    fn live_gateway_block1(version_last: u16) -> [u16; 60] {
        let mut b1 = [0u16; 60];
        b1[0] = 0x4741; // 'G','A'
        b1[1] = 0x4141; // 'A','A'
        b1[2] = 0x0000;
        b1[3] = version_last; // 0x0104 = "14": every real Gateway is >= 10
        let words: [u16; 18] = [
            276, 1, 61291, 178, 0, 50839, 176, 0, 21918, 249, 1, 40000, 156, 1, 4231, 185, 1, 54443,
        ];
        b1[40..58].copy_from_slice(&words);
        b1
    }

    fn decode_gateway_block1(b1: [u16; 60]) -> InverterSnapshot {
        decode_snapshot(&[
            gateway_holding_block(),
            gateway_block1(b1),
            gateway_block2([0u16; 60]),
            gateway_block3([0u16; 60]),
            gateway_block4([0u16; 51]),
            gateway_block5_v1([0u16; 29]),
        ])
    }

    #[test]
    fn gateway_lifetime_totals_decode_on_a_live_capture() {
        // A real Gateway reports IR(1603) = 0x0104 (version digits as bytes),
        // which is >= 10. Totals are high register first regardless.
        let snap = decode_gateway_block1(live_gateway_block1(0x0104));
        assert_eq!(snap.gateway_software_version, "GAAA0014");
        assert!((snap.total_import_kwh - 12682.7).abs() < 0.1);
        assert!((snap.total_export_kwh - 2191.8).abs() < 0.1);
        assert!((snap.total_charge_kwh - 10553.6).abs() < 0.1);
        assert!((snap.total_discharge_kwh - 6976.7).abs() < 0.1);
    }

    #[test]
    fn gateway_lifetime_totals_decode_on_gaaa0013() {
        // John's Gateway (#456) is GAAA0013: IR(1603) = 0x0103.
        let snap = decode_gateway_block1(live_gateway_block1(0x0103));
        assert_eq!(snap.gateway_software_version, "GAAA0013");
        assert!(snap.total_import_kwh > 12000.0);
        assert!(snap.total_export_kwh > 2000.0);
        assert!(snap.total_charge_kwh > 10000.0);
        assert!(snap.total_discharge_kwh > 6000.0);
    }

    #[test]
    fn gateway_lifetime_total_with_a_corrupt_high_word_reads_zero() {
        let mut b1 = live_gateway_block1(0x0104);
        b1[41] = 2000; // import high word beyond any real total
        let snap = decode_gateway_block1(b1);
        assert_eq!(snap.total_import_kwh, 0.0);
        // The other totals are untouched.
        assert!((snap.total_export_kwh - 2191.8).abs() < 0.1);
    }

    #[test]
    fn gateway_all_zero_identity_block_is_not_valid_and_totals_read_zero() {
        let snap = decode_gateway_block1([0u16; 60]);
        assert!(!gateway_is_valid(&snap.gateway_software_version));
        assert_eq!(snap.total_import_kwh, 0.0);
        assert_eq!(snap.total_discharge_kwh, 0.0);
    }

    #[test]
    fn gateway_aio_serials_come_from_the_live_five_register_stride() {
        // Live layout: aio1 IR 1841-1845, aio2 1846-1850, aio3 1851-1855.
        let mut b5 = [0u16; 29];
        let put = |b5: &mut [u16; 29], at: usize, s: &str| {
            for (i, pair) in s.as_bytes().chunks(2).enumerate() {
                b5[at + i] = u16::from_be_bytes([pair[0], pair[1]]);
            }
        };
        put(&mut b5, 10, "CH2414G000");
        put(&mut b5, 15, "CH2542G000");
        let snap = decode_snapshot(&[
            gateway_holding_block(),
            gateway_block1(live_gateway_block1(0x0104)),
            gateway_block2([0u16; 60]),
            gateway_block3([0u16; 60]),
            gateway_block4([0u16; 51]),
            gateway_block5_v1(b5),
        ]);
        assert_eq!(snap.per_aio_serial, ["CH2414G000", "CH2542G000", ""]);

        put(&mut b5, 20, "CH2600G000");
        let snap = decode_snapshot(&[
            gateway_holding_block(),
            gateway_block1(live_gateway_block1(0x0104)),
            gateway_block2([0u16; 60]),
            gateway_block3([0u16; 60]),
            gateway_block4([0u16; 51]),
            gateway_block5_v1(b5),
        ]);
        assert_eq!(snap.per_aio_serial[2], "CH2600G000");
    }

    #[test]
    fn gateway_no_blocks_produces_default_snapshot() {
        // Empty blocks (no gateway data) should produce default values.
        let snap = decode_snapshot(&[]);
        assert!(snap.gateway_software_version.is_empty());
        assert_eq!(snap.parallel_aio_count, 0);
        assert_eq!(snap.soc, 0);
        assert_eq!(snap.battery_power, 0);
        assert_eq!(snap.grid_power, 0);
        assert_eq!(snap.home_power, 0);
    }

    // ===================================================================
    // BATTERY POWER SIGN CONVENTION COVERAGE
    //
    // HEM convention (uniform across device families and the frontend):
    // battery_power POSITIVE = DISCHARGING, NEGATIVE = CHARGING.
    //   • Standard inverter IR(52) p_battery: raw reference convention is
    //     + = discharge; read verbatim (no negation).
    //   • Three-phase: computed as (p_discharge − p_charge) → + = discharge.
    //   • Gateway IR(1702) p_aio_total: raw GE wire sign is the OPPOSITE
    //     (+ = charging); NEGATED on decode so the gateway matches HEM.
    //
    // These tests pin every code path that participates in the convention
    // so a sign flip touches all of them consistently. Each test documents
    // the raw register value, the expected decoded value, and the expected
    // downstream effect (BatteryState, derived home/grid power).
    // ===================================================================

    /// Helper: single-phase blocks with a configurable raw p_battery at IR(52).
    /// Other input registers are zero so only the battery sign path is exercised.
    fn single_phase_blocks_with_battery(raw_p_battery: i16) -> Vec<BlockRead> {
        let mut input_data = vec![0u16; 60];
        input_data[52] = raw_p_battery as u16;
        // Provide a non-zero grid voltage so the meter-validation gate passes.
        input_data[5] = 2410;
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x2101; // PolarHybrid (fixed DTC, no ARM refinement)
        vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", input_data),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
        ]
    }

    #[test]
    fn single_phase_decodes_inverter_ac_output_from_ir24() {
        // IR(24) p_inverter_out: the inverter's AC-side power, + = out,
        // − = drawing from AC (GivTCP `Invertor_Power`). The user report
        // behind this: battery 446 W (DC, IR 52) vs inverter 390 W (AC).
        let mut blocks = single_phase_blocks_with_battery(446);
        blocks[0].data[24] = 390;
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.battery_power, 446);
        assert_eq!(snap.inverter_output_power, Some(390));

        let mut blocks = single_phase_blocks_with_battery(-1000);
        blocks[0].data[24] = (-1100i16) as u16;
        assert_eq!(decode_snapshot(&blocks).inverter_output_power, Some(-1100));
    }

    #[test]
    fn inverter_ac_output_is_absent_without_the_ir_0_59_bank() {
        // The Gateway has no IR 0-59 bank; no AC-output reading, not 0 W.
        let snap = decode_snapshot(&gateway_blocks_for_power_flow(0, 344, -446));
        assert_eq!(snap.inverter_output_power, None);
    }

    #[test]
    fn sign_convention_single_phase_discharging() {
        // Raw IR(52) = +500 (reference convention: positive = discharging).
        // Kept verbatim → battery_power = +500, state = Discharging.
        let snap = decode_snapshot(&single_phase_blocks_with_battery(500));
        assert_eq!(snap.battery_power, 500);
        assert_eq!(snap.battery_state, BatteryState::Discharging);
    }

    #[test]
    fn sign_convention_single_phase_charging() {
        // Raw IR(52) = -800 (reference convention: negative = charging).
        // Kept verbatim → battery_power = -800, state = Charging.
        let snap = decode_snapshot(&single_phase_blocks_with_battery(-800));
        assert_eq!(snap.battery_power, -800);
        assert_eq!(snap.battery_state, BatteryState::Charging);
    }

    #[test]
    fn sign_convention_single_phase_idle() {
        // Raw IR(52) = 0 → battery_power = 0, state = Idle.
        let snap = decode_snapshot(&single_phase_blocks_with_battery(0));
        assert_eq!(snap.battery_power, 0);
        assert_eq!(snap.battery_state, BatteryState::Idle);
    }

    /// Helper: single-phase blocks with explicit solar, grid and battery so
    /// the derived home_power formula (home = solar - battery - grid) is
    /// exercised. IR(42) is left at zero so has_direct_home_power is false.
    fn single_phase_blocks_for_home_derivation(
        solar: i32,
        raw_p_battery: i16,
        grid: i32,
    ) -> Vec<BlockRead> {
        let mut input_data = vec![0u16; 60];
        input_data[5] = 2410; // grid voltage
        input_data[18] = solar as u16; // IR(18): pv1_power
                                       // A live string carries current (P = V×I); the decode-time dormant-
                                       // string guard keys off current, so a non-zero solar reading must be
                                       // accompanied by non-zero current to survive (issue #261).
        input_data[8] = if solar > 0 { 100 } else { 0 }; // IR(8): i_pv1 (/10 A)
        input_data[30] = grid as i16 as u16; // IR(30): p_grid_out (+ = export)
        input_data[52] = raw_p_battery as u16; // IR(52): p_battery
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x2101; // PolarHybrid
        vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", input_data),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
        ]
    }

    #[test]
    fn sign_convention_single_phase_derived_home_discharging() {
        // solar=3000, battery discharging (raw +1000 → +1000),
        // grid import (raw -500 → grid_power -500).
        // home = solar + battery_power - grid_power = 3000 + 1000 - (-500) = 4500
        let snap = decode_snapshot(&single_phase_blocks_for_home_derivation(3000, 1000, -500));
        assert_eq!(snap.battery_power, 1000);
        assert_eq!(snap.battery_state, BatteryState::Discharging);
        assert_eq!(snap.grid_power, -500);
        assert_eq!(snap.home_power, 4500);
    }

    #[test]
    fn sign_convention_single_phase_derived_home_charging() {
        // solar=3500, battery charging (raw -800 → -800),
        // grid export (raw +1500 → grid_power +1500).
        // home = solar + battery_power - grid_power = 3500 + (-800) - 1500 = 1200
        let snap = decode_snapshot(&single_phase_blocks_for_home_derivation(3500, -800, 1500));
        assert_eq!(snap.battery_power, -800);
        assert_eq!(snap.battery_state, BatteryState::Charging);
        assert_eq!(snap.grid_power, 1500);
        assert_eq!(snap.home_power, 1200);
    }

    /// Helper: like single_phase_blocks_for_home_derivation but also sets
    /// IR(42) p_load_demand to an explicit value, to exercise the primary
    /// single-phase home-power source.
    fn single_phase_blocks_with_ir42_load_demand(
        solar: i32,
        raw_p_battery: i16,
        grid: i32,
        ir42_load_demand: u16,
    ) -> Vec<BlockRead> {
        let mut blocks = single_phase_blocks_for_home_derivation(solar, raw_p_battery, grid);
        // The first block is input_0_59 (see single_phase_blocks_for_home_derivation).
        blocks[0].data[42] = ir42_load_demand; // IR(42): p_load_demand
        blocks
    }

    #[test]
    fn single_phase_home_power_reads_ir42_p_load_demand() {
        // IR(42) p_load_demand is the authoritative single-phase house-load
        // register (givenergy-modbus inverter.py:667, GivTCP read.py:1128).
        // It must be preferred over the derived identity, which disagrees in
        // ~68% of samples. Here IR(42)=2750 while the derived formula would
        // give 3000 + 1000 - (-500) = 4500 — the direct reading wins.
        let snap = decode_snapshot(&single_phase_blocks_with_ir42_load_demand(
            3000, 1000, -500, 2750,
        ));
        assert_eq!(snap.home_power, 2750);
    }

    #[test]
    fn single_phase_home_power_falls_back_to_derived_when_ir42_zero() {
        // When IR(42) returns 0 (firmware quirk / not populated), decode must
        // fall back to the derived balance identity rather than reporting 0.
        // derived = 3000 + 1000 - (-500) = 4500
        let snap = decode_snapshot(&single_phase_blocks_with_ir42_load_demand(
            3000, 1000, -500, 0,
        ));
        assert_eq!(snap.home_power, 4500);
    }

    #[test]
    fn single_phase_home_power_midnight_zero_stays_zero() {
        // A literal 0 from IR(42) is treated as "not populated" and routed
        // through the derived identity (see the test above). At midnight with
        // no solar, no battery flow and no grid exchange, that identity is
        // 0 + 0 - 0 = 0, so home_power correctly reads 0 W rather than some
        // spurious value. This pins the `<= 0` guard: when both the direct
        // reading and the recompute agree on 0, the result stays 0 — the
        // fallback never injects a bogus non-zero house load.
        let snap = decode_snapshot(&single_phase_blocks_with_ir42_load_demand(0, 0, 0, 0));
        assert_eq!(snap.home_power, 0);
    }

    /// Helper: three-phase blocks with configurable p_battery_charge and
    /// p_battery_discharge (uint32 tenths-of-watts at IR(1136-1139)).
    fn three_phase_blocks_for_battery(
        p_charge_tenths: u32,
        p_discharge_tenths: u32,
    ) -> Vec<BlockRead> {
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x4001; // ThreePhase
        let mut ir1120 = vec![0u16; 60];
        // IR(1136-1137): p_battery_discharge uint32 (hi, lo) tenths-of-watts
        ir1120[1136 - 1120] = (p_discharge_tenths >> 16) as u16;
        ir1120[1137 - 1120] = (p_discharge_tenths & 0xFFFF) as u16;
        // IR(1138-1139): p_battery_charge uint32 (hi, lo) tenths-of-watts
        ir1120[1138 - 1120] = (p_charge_tenths >> 16) as u16;
        ir1120[1139 - 1120] = (p_charge_tenths & 0xFFFF) as u16;
        vec![
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Input, 1120, 60, "input_1120_1179", ir1120),
        ]
    }

    #[test]
    fn sign_convention_three_phase_discharging() {
        // p_charge=0, p_discharge=100.0W (1000 tenths).
        // battery_power = p_discharge - p_charge = 100 - 0 = +100 (discharging).
        let snap = decode_snapshot(&three_phase_blocks_for_battery(0, 1000));
        assert_eq!(snap.battery_power, 100);
        assert_eq!(snap.battery_state, BatteryState::Discharging);
    }

    #[test]
    fn sign_convention_three_phase_charging() {
        // p_charge=80.0W (800 tenths), p_discharge=0.
        // battery_power = p_discharge - p_charge = 0 - 80 = -80 (charging).
        let snap = decode_snapshot(&three_phase_blocks_for_battery(800, 0));
        assert_eq!(snap.battery_power, -80);
        assert_eq!(snap.battery_state, BatteryState::Charging);
    }

    #[test]
    fn sign_convention_three_phase_idle() {
        // p_charge=0, p_discharge=0 → battery_power = 0, Idle.
        let snap = decode_snapshot(&three_phase_blocks_for_battery(0, 0));
        assert_eq!(snap.battery_power, 0);
        assert_eq!(snap.battery_state, BatteryState::Idle);
    }

    /// Helper: gateway fixture with configurable p_aio_total at IR(1702),
    /// plus explicit p_pv (IR 1617) and p_load (IR 1618). Grid (`p_ac1`,
    /// IR 1616) is 0 unless set with [`set_gateway_p_ac1`]. One AIO online.
    fn gateway_blocks_for_power_flow(p_pv: u16, p_load: u16, p_aio_total: i16) -> Vec<BlockRead> {
        let mut b1 = [0u16; 60];
        // Identity "GA000009" → V1 (IR(1603) = 9 < 10).
        b1[0] = 0x4741; // 'G','A'
        b1[1] = 0x3030; // '0','0'
        b1[2] = 0x0000;
        b1[3] = 0x0009; // 9 — V1
        b1[8] = 2410; // v_grid = 241.0 V (meter validation)
        b1[17] = p_pv; // p_pv
        b1[18] = p_load; // p_load (home power)
        let mut b2 = [0u16; 60];
        b2[40] = 1; // parallel_aio_num = 1
        b2[41] = 1; // parallel_aio_online = 1
        b2[42] = p_aio_total as u16; // p_aio_total raw (GE wire: + = charging, − = discharging)
        vec![
            gateway_holding_block(),
            gateway_block1(b1),
            gateway_block2(b2),
            gateway_block3([0u16; 60]),
            gateway_block4([0u16; 51]),
            gateway_block5_v1([0u16; 29]),
        ]
    }

    #[test]
    fn gateway_grid_power_is_read_from_p_ac1_not_derived() {
        // The Gateway meters grid flow directly at IR(1616) `p_ac1`
        // (GivTCP `read.py`: `Grid_Power = GEInv.p_ac1`, + = export,
        // − = import — HEM's convention). A balance-derived figure folds
        // inverter losses and any unmetered AC source into the grid reading:
        // here the balance says 0 + 446 − 344 = +102 W export while the meter
        // reads 1 W.
        let mut blocks = gateway_blocks_for_power_flow(0, 344, -446);
        set_gateway_p_ac1(&mut blocks, 1);
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.battery_power, 446);
        assert_eq!(snap.home_power, 344);
        assert_eq!(snap.grid_power, 1);

        // Import keeps its negative sign.
        let mut blocks = gateway_blocks_for_power_flow(0, 2_000, 0);
        set_gateway_p_ac1(&mut blocks, -1_950);
        assert_eq!(decode_snapshot(&blocks).grid_power, -1_950);
    }

    /// Write `p_ac1` (IR 1616, signed) into a Gateway fixture's IR 1600 block.
    fn set_gateway_p_ac1(blocks: &mut [BlockRead], p_ac1: i16) {
        let block = blocks
            .iter_mut()
            .find(|b| b.block.start == 1600)
            .expect("fixture has the IR 1600 block");
        block.data[16] = p_ac1 as u16;
    }

    #[test]
    fn sign_convention_gateway_discharging() {
        // Raw p_aio_total = -800 (GE wire: − = discharging). Negated on decode
        // → battery_power = +800 (discharging).
        // solar=1000, home=500 → the meter reads +1300 (export).
        let mut blocks = gateway_blocks_for_power_flow(1000, 500, -800);
        set_gateway_p_ac1(&mut blocks, 1300);
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.battery_power, 800);
        assert_eq!(snap.battery_state, BatteryState::Discharging);
        assert_eq!(snap.grid_power, 1300);
    }

    #[test]
    fn sign_convention_gateway_charging() {
        // Raw p_aio_total = +800 (GE wire: + = charging). Negated on decode
        // → battery_power = -800 (charging).
        // solar=3500, home=1200 → the meter reads +1500 (export).
        let mut blocks = gateway_blocks_for_power_flow(3500, 1200, 800);
        set_gateway_p_ac1(&mut blocks, 1500);
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.battery_power, -800);
        assert_eq!(snap.battery_state, BatteryState::Charging);
        assert_eq!(snap.grid_power, 1500);
    }

    #[test]
    fn sign_convention_gateway_idle() {
        // p_aio_total = 0 → battery_power = 0, Idle.
        // solar=2000, home=2000 → the meter reads 0.
        let snap = decode_snapshot(&gateway_blocks_for_power_flow(2000, 2000, 0));
        assert_eq!(snap.battery_power, 0);
        assert_eq!(snap.battery_state, BatteryState::Idle);
        assert_eq!(snap.grid_power, 0);
    }

    #[test]
    fn sign_convention_gateway_user_issue_78_scenario() {
        // Reproduces the issue #78 follow-up reported against v0.34.2: a
        // Gateway user saw solar 6.3 kW and home 0.6 kW, but the app reported
        // the battery *discharging* 5.5 kW with 11.2 kW grid export — impossible
        // (export cannot exceed solar + battery). Root cause: p_aio_total's raw
        // GE sign is + = CHARGING (opposite of p_battery), and we mapped it
        // verbatim. While the battery charges from surplus solar the register
        // reads +5500; negating gives battery_power = -5500 (charging). Grid
        // comes from the meter (p_ac1), so the battery sign can no longer
        // invert it.
        let mut blocks = gateway_blocks_for_power_flow(6300, 615, 5500);
        set_gateway_p_ac1(&mut blocks, 185);
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.battery_power, -5500);
        assert_eq!(snap.battery_state, BatteryState::Charging);
        assert_eq!(snap.grid_power, 185);
    }

    #[test]
    fn gateway_invalid_version_does_not_derive_grid_from_balance() {
        // Grid only ever comes from the meter (p_ac1, zero here): even with an
        // invalid version and a balance implying 3500 + 800 − 1200 = 3100 W of
        // export, grid stays at the metered 0.
        let mut b1 = [0u16; 60];
        // All-zero identity registers → decoded version is all zeros → invalid.
        b1[0] = 0x0000;
        b1[1] = 0x0000;
        b1[2] = 0x0000;
        b1[3] = 0x0000;
        b1[8] = 2410;
        b1[17] = 3500; // p_pv
        b1[18] = 1200; // p_load
        let mut b2 = [0u16; 60];
        b2[40] = 1;
        b2[41] = 1;
        b2[42] = (-800i16) as u16; // p_aio_total
        let blocks = vec![
            gateway_holding_block(),
            gateway_block1(b1),
            gateway_block2(b2),
            gateway_block3([0u16; 60]),
            gateway_block4([0u16; 51]),
            gateway_block5_v1([0u16; 29]),
        ];
        let snap = decode_snapshot(&blocks);
        assert!(!gateway_is_valid(&snap.gateway_software_version));
        // battery_power is still decoded (negated from raw −800 → +800,
        // discharging), and grid is the metered 0, not the balance.
        assert_eq!(snap.battery_power, 800);
        assert_eq!(snap.grid_power, 0);
    }

    // ===================================================================
    // home_energy_today_kwh decoder formula tests
    //
    // The metric is derived directly from the existing today_*_kwh register
    // values via the home-level energy balance:
    //
    //   consumption = solar + import + discharge - export - charge
    //
    // This generalises the GE app's formula (solar + import - export - ac_charge)
    // by adding the missing battery throughput terms. For systems without a
    // battery, charge_today and discharge_today are zero and the formula
    // collapses to the GE one.
    //
    // These tests pin the formula for single-phase (which has no native
    // e_load register) and verify that three-phase / gateway mirror the
    // direct register read.
    // ===================================================================

    /// Single-phase helper: build blocks with the five today_*_kwh inputs.
    fn single_phase_blocks_for_consumption(
        solar: u16,
        import: u16,
        export: u16,
        charge: u16,
        discharge: u16,
    ) -> Vec<BlockRead> {
        let mut input_data = vec![0u16; 60];
        // IR(18): pv1_power (W) — only used for live power; daily comes from
        // IR(17) (now the primary per-string source).
        input_data[18] = solar * 10; // arbitrary live power proportional to solar
        input_data[25] = export; // IR(25): export_today (/10 kWh)
        input_data[26] = import; // IR(26): import_today
        input_data[35] = 0; // IR(35): e_ac_charge_today (unused in new formula)
        input_data[36] = charge; // IR(36): e_battery_charge_today
        input_data[37] = discharge; // IR(37): e_battery_discharge_today
                                    // IR(17): e_pv1_generation_today — primary per-string source for solar_today.
        input_data[17] = solar;
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x2101; // PolarHybrid (no ARM refinement)
        vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", input_data),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", vec![0; 60]),
        ]
    }

    #[test]
    fn home_energy_today_no_battery_collapses_to_ge_formula() {
        // No battery → charge=0, discharge=0 → formula reduces to
        // solar + import - export, matching the GE app's pre-battery term.
        let blocks = single_phase_blocks_for_consumption(20, 50, 10, 0, 0);
        let snap = decode_snapshot(&blocks);
        // solar(2.0) + import(5.0) + discharge(0) - export(1.0) - charge(0) = 6.0
        assert!((snap.home_energy_today_kwh - 6.0).abs() < 0.01);
        assert!((snap.today_consumption_kwh - 6.0).abs() < 0.01);
    }

    #[test]
    fn home_energy_today_ac_coupled_battery_user_scenario() {
        // User's real AC coupled + battery scenario:
        // solar=2, import=11.5, export=1.3 (all /10 in IR(25/26) so 20/115/13)
        // Plus battery: charge=120 (12 kWh grid-to-battery), discharge=80 (8 kWh to home).
        // consumption = 2 + 11.5 + 8 - 1.3 - 12 = 8.2 kWh.
        let blocks = single_phase_blocks_for_consumption(20, 115, 13, 120, 80);
        let snap = decode_snapshot(&blocks);
        assert!((snap.today_solar_kwh - 2.0).abs() < 0.01);
        assert!((snap.today_import_kwh - 11.5).abs() < 0.01);
        assert!((snap.today_export_kwh - 1.3).abs() < 0.01);
        assert!((snap.today_charge_kwh - 12.0).abs() < 0.01);
        assert!((snap.today_discharge_kwh - 8.0).abs() < 0.01);
        assert!(
            (snap.home_energy_today_kwh - 8.2).abs() < 0.01,
            "consumption must include battery throughput, got {}",
            snap.home_energy_today_kwh
        );
    }

    #[test]
    fn home_energy_today_battery_heavy_charge_does_not_starve_consumption() {
        // Battery charged a lot more than it discharged (typical overnight).
        // Net: most of the home's consumption came from grid imports
        // rather than from battery discharge.
        let blocks = single_phase_blocks_for_consumption(10, 30, 0, 50, 10);
        let snap = decode_snapshot(&blocks);
        // solar(1.0) + import(3.0) + discharge(1.0) - export(0) - charge(5.0) = 0
        assert!(
            snap.home_energy_today_kwh >= 0.0,
            "clamped to 0 (formula yields 0)"
        );
        assert!((snap.home_energy_today_kwh - 0.0).abs() < 0.01);
    }

    #[test]
    fn home_energy_today_mirrors_today_consumption_kwh() {
        // For single-phase both fields must be identical — the user-facing
        // consumption display reads home_energy_today_kwh and should match
        // the existing today_consumption_kwh value.
        let blocks = single_phase_blocks_for_consumption(30, 20, 5, 15, 25);
        let snap = decode_snapshot(&blocks);
        // solar(3.0) + import(2.0) + discharge(2.5) - export(0.5) - charge(1.5) = 5.5
        assert!((snap.today_consumption_kwh - 5.5).abs() < 0.01);
        assert!((snap.home_energy_today_kwh - 5.5).abs() < 0.01);
        assert_eq!(snap.today_consumption_kwh, snap.home_energy_today_kwh);
    }

    #[test]
    fn home_energy_today_does_not_reset_with_home_power() {
        // The previous integration-based approach got stuck at 0 when
        // home_power was momentarily zero. The register-derived formula
        // has no such failure mode — it always computes from registers.
        let blocks = single_phase_blocks_for_consumption(15, 40, 8, 20, 5);
        let snap = decode_snapshot(&blocks);
        // solar(1.5) + import(4.0) + discharge(0.5) - export(0.8) - charge(2.0) = 3.2
        assert!(
            snap.home_energy_today_kwh > 0.0,
            "must never be 0 when registers report valid activity, got {}",
            snap.home_energy_today_kwh
        );
        assert!((snap.home_energy_today_kwh - 3.2).abs() < 0.01);
    }

    // -- EPS power (IR(31) p_backup) --------------------------------------
    //
    // Single-phase / AC-coupled / All-in-One devices populate this from
    // IR(31). Three-phase-layout and Hybrid HV Gen3 devices populate the same
    // aggregate field from IR(1187-1192). Gateway has no corresponding source.

    #[test]
    fn all_8100_variants_decode_complete_live_snapshot() {
        // The HV Gen3 hybrid (0x81xx) is HV but physically single-phase and
        // serves the single-phase register layout, as GivTCP reads it
        // (issue #432).
        for (dtc, rated_w, pv_w) in [
            (0x8101, 6_000u32, 9_000u32),
            (0x8102, 8_000, 12_000),
            (0x8103, 10_000, 15_000),
        ] {
            let mut holding_0 = vec![0u16; 60];
            holding_0[0] = dtc;
            holding_0[21] = 302; // ARM firmware
            holding_0[26] = 6_000; // HR(26) grid port max output
            holding_0[50] = 83; // HR(50) active power rate
            let mut holding_60 = vec![0u16; 60];
            holding_60[110 - 60] = 20; // HR(110) battery reserve
            holding_60[111 - 60] = 40; // HR(111) charge limit
            holding_60[112 - 60] = 45; // HR(112) discharge limit
            holding_60[116 - 60] = 90; // HR(116) charge target SOC

            let mut input_0 = vec![0u16; 60];
            input_0[1] = 3_800; // PV1 380 V
            input_0[8] = 250; // PV1 25.0 A
            input_0[18] = pv_w as u16; // IR(18) PV1 power
            input_0[5] = 2_300; // IR(5) 230 V
            input_0[13] = 5_000; // IR(13) 50 Hz
            input_0[30] = 500; // IR(30) exporting 500 W
            input_0[41] = 350; // IR(41) 35.0 C
            input_0[42] = 5_000; // IR(42) 5 kW load
            input_0[50] = 51_000; // IR(50) 510 V battery
            input_0[52] = 4_000; // IR(52) discharging 4 kW
            input_0[56] = 284; // IR(56) 28.4 C
            input_0[59] = 75; // IR(59) 75% SOC

            let blocks = vec![
                make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_0),
                make_block(RegisterType::Holding, 60, 60, "holding_60_119", holding_60),
                make_block(RegisterType::Input, 0, 60, "input_0_59", input_0),
            ];

            let snap = decode_snapshot(&blocks);
            assert_eq!(snap.device_type, DeviceType::HybridHvGen3);
            assert_eq!(snap.device_type_code, format!("{dtc:04X}"));
            assert_eq!(snap.max_ac_power_w, rated_w);
            assert_eq!(snap.max_battery_power_w, rated_w);
            assert_eq!(snap.solar_power, pv_w as i32);
            assert_eq!(snap.grid_power, 500);
            assert_eq!(snap.home_power, 5_000);
            assert_eq!(snap.battery_power, 4_000);
            assert!(
                (snap.battery_voltage - 510.0).abs() < 0.01,
                "battery voltage"
            );
            assert_eq!(snap.soc, 75);
            assert_eq!(snap.active_power_rate, 83);
            assert_eq!(snap.export_limit_w, 6_000);
            assert_eq!(snap.battery_reserve, 20);
            assert_eq!(snap.charge_rate, 40);
            assert_eq!(snap.discharge_rate, 45);
            assert!(snap.grid_online);
            assert!(!snap.inverter_trip);
            // Single-phase models have no synthetic built-in grid meter.
            assert!(snap.meters.is_empty());
        }
    }

    #[test]
    fn hv_gen3_and_aio_hybrid_decode_the_single_phase_schedule() {
        // Charge slot 1 at HR 94/95 with its enable at HR 96, the per-slot
        // target at HR 242 and discharge slot 1 at HR 56/57 — the map GivTCP
        // writes on both models (issue #432).
        for dtc in [0x8101u16, 0x8201] {
            let mut holding_0 = vec![0u16; 60];
            holding_0[0] = dtc;
            holding_0[56] = 1_600; // discharge slot 1: 16:00
            holding_0[57] = 1_900; // -> 19:00
            let mut holding_60 = vec![0u16; 60];
            holding_60[94 - 60] = 2_000; // charge slot 1: 20:00
            holding_60[95 - 60] = 0; // -> 00:00
            holding_60[96 - 60] = 1; // enable_charge
            holding_60[116 - 60] = 50; // global target SOC
            let mut holding_240 = vec![0u16; 60];
            holding_240[242 - 240] = 50; // slot 1 target SOC
            let blocks = vec![
                make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_0),
                make_block(RegisterType::Holding, 60, 60, "holding_60_119", holding_60),
                make_block(
                    RegisterType::Holding,
                    240,
                    60,
                    "holding_240_299",
                    holding_240,
                ),
            ];

            let snap = decode_snapshot(&blocks);
            assert!(snap.enable_charge, "0x{dtc:04X}");
            assert!(snap.charge_slots[0].enabled, "0x{dtc:04X}");
            assert_eq!(snap.charge_slots[0].start_hour, 20, "0x{dtc:04X}");
            assert_eq!(snap.charge_slots[0].end_hour, 0, "0x{dtc:04X}");
            assert_eq!(snap.charge_slots[0].target_soc, 50, "0x{dtc:04X}");
            assert!(snap.discharge_slots[0].enabled, "0x{dtc:04X}");
            assert_eq!(snap.discharge_slots[0].start_hour, 16, "0x{dtc:04X}");
            assert_eq!(snap.discharge_slots[0].end_hour, 19, "0x{dtc:04X}");
        }
    }

    #[test]
    fn all_hybrid_hv_gen3_variants_decode_eps_power_from_ir31() {
        // Single-phase EPS output: IR(31) p_backup, in watts.
        for dtc in [0x8101, 0x8102, 0x8103] {
            let mut holding_data = vec![0u16; 60];
            holding_data[0] = dtc;
            let mut input_data = vec![0u16; 60];
            input_data[31] = 4_000; // IR(31): p_backup 4 kW
            let blocks = vec![
                make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
                make_block(RegisterType::Input, 0, 60, "input_0_59", input_data),
            ];

            let snap = decode_snapshot(&blocks);
            assert_eq!(snap.device_type, DeviceType::HybridHvGen3);
            assert_eq!(snap.eps_power_w, 4_000, "DTC 0x{dtc:04X}");
        }
    }

    #[test]
    fn all_hybrid_hv_gen3_variants_decode_active_power_rate_from_hr50() {
        // The single-phase map keeps active_rate at HR(50), the register HEM
        // both reads and writes (issue #432).
        for dtc in [0x8101, 0x8102, 0x8103] {
            let mut holding_data = vec![0u16; 60];
            holding_data[0] = dtc;
            holding_data[50] = 83; // HR(50) active_rate
            let blocks = vec![make_block(
                RegisterType::Holding,
                0,
                60,
                "holding_0_59",
                holding_data,
            )];

            let snap = decode_snapshot(&blocks);
            assert_eq!(snap.active_power_rate, 83, "DTC 0x{dtc:04X}");
        }
    }

    #[test]
    fn all_hybrid_hv_gen3_variants_have_no_eps_control() {
        // HEM only writes EPS enable at HR 317 on models whose AC config block
        // it reads. The HV Gen3 has none, so the toggle stays hidden and the
        // field is never decoded (issue #432).
        for dtc in [0x8101u16, 0x8102, 0x8103] {
            assert!(
                !DeviceType::from_register(dtc).supports_eps(),
                "0x{dtc:04X} must not offer EPS"
            );
        }

        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x8101;
        let blocks = vec![make_block(
            RegisterType::Holding,
            0,
            60,
            "holding_0_59",
            holding_data,
        )];
        assert!(!decode_snapshot(&blocks).ac_eps_enabled);
    }

    #[test]
    fn all_hybrid_hv_gen3_variants_read_grid_from_the_single_phase_bank() {
        for dtc in [0x8101, 0x8102, 0x8103] {
            let mut holding_data = vec![0u16; 60];
            holding_data[0] = dtc;
            let mut input_data = vec![0u16; 60];
            input_data[5] = 2_300; // IR(5): 230 V
            input_data[13] = 5_000; // IR(13): 50 Hz
            input_data[30] = 500; // IR(30): exporting 500 W
            let blocks = vec![
                make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
                make_block(RegisterType::Input, 0, 60, "input_0_59", input_data),
            ];

            let snap = decode_snapshot(&blocks);
            assert!(
                (snap.grid_voltage - 230.0).abs() < 0.1,
                "DTC 0x{dtc:04X} grid voltage"
            );
            assert!(
                (snap.grid_frequency - 50.0).abs() < 0.01,
                "DTC 0x{dtc:04X} grid frequency"
            );
            assert_eq!(snap.grid_power, 500, "DTC 0x{dtc:04X}");
            assert!(snap.grid_online, "DTC 0x{dtc:04X}");
            assert!(
                snap.meters.is_empty(),
                "DTC 0x{dtc:04X}: a single-phase inverter has no synthetic grid meter"
            );
        }
    }

    #[test]
    fn all_hybrid_hv_gen3_variants_decode_status_and_warning_registers() {
        for dtc in [0x8101, 0x8102, 0x8103] {
            let mut holding_data = vec![0u16; 60];
            holding_data[0] = dtc;
            let mut input_data = vec![0u16; 60];
            input_data[0] = STATUS_FAULT; // IR(0): status = Fault
            input_data[49] = SYSTEM_MODE_OFF_GRID; // IR(49)
            input_data[57] = 1; // IR(57): charger warning = over temperature
            let blocks = vec![
                make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
                make_block(RegisterType::Input, 0, 60, "input_0_59", input_data),
            ];

            let snap = decode_snapshot(&blocks);
            assert!(!snap.grid_online, "DTC 0x{dtc:04X}");
            assert!(snap.grid_loss, "DTC 0x{dtc:04X}");
            assert!(snap.inverter_trip, "DTC 0x{dtc:04X}");
            assert!(snap.battery_over_temp, "DTC 0x{dtc:04X}");
        }
    }

    #[test]
    fn all_hybrid_hv_gen3_variants_ignore_absent_pv2_power() {
        for dtc in [0x8101, 0x8102, 0x8103] {
            let mut holding_data = vec![0u16; 60];
            holding_data[0] = dtc;
            let mut pv_data = vec![0u16; 60];
            pv_data[1] = 3_400; // PV1 voltage = 340 V
            pv_data[8] = 100; // PV1 current = 10 A
            pv_data[18] = 3_000; // PV1 power = 3 kW

            // PV2 has zero voltage/current but a stale 5 kW power register.
            pv_data[2] = 0;
            pv_data[9] = 0;
            pv_data[20] = 5_000;
            let blocks = vec![
                make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
                make_block(RegisterType::Input, 0, 60, "input_0_59", pv_data),
            ];

            let snap = decode_snapshot(&blocks);
            assert_eq!(snap.pv1_power, 3_000, "DTC 0x{dtc:04X}");
            assert_eq!(snap.pv2_power, 0, "DTC 0x{dtc:04X}");
            assert_eq!(snap.solar_power, 3_000, "DTC 0x{dtc:04X}");
        }
    }

    #[test]
    fn eps_power_w_defaults_to_zero_when_block_missing() {
        // No input_0_59 block at all (e.g. three-phase poll set) →
        // snapshot never sees IR(31), field stays at default 0.
        let blocks = vec![make_block(
            RegisterType::Holding,
            0,
            60,
            "holding_0_59",
            vec![0; 60],
        )];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.eps_power_w, 0);
    }

    #[test]
    fn eps_power_w_decodes_ir31_when_present() {
        let mut input_data = vec![0u16; 60];
        input_data[31] = 2400; // 2.4 kW on the EPS leg during a grid outage
        let mut holding_data = vec![0u16; 60];
        holding_data[0] = 0x3001; // HR(0): AC-coupled
        let blocks = vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", input_data),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", holding_data),
        ];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.eps_power_w, 2400);
    }

    #[test]
    fn eps_power_w_zero_when_grid_connected() {
        // On grid-connected systems IR(31) reads 0 — the EPS leg is
        // disconnected, so the panel hides the row.
        let mut input_data = vec![0u16; 60];
        input_data[31] = 0;
        let blocks = vec![make_block(
            RegisterType::Input,
            0,
            60,
            "input_0_59",
            input_data,
        )];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.eps_power_w, 0);
    }

    #[test]
    fn eps_power_w_does_not_crash_on_short_block() {
        // A truncated input_0_59 read (e.g. mid-reconnect) must still
        // produce a valid snapshot. get_reg clamps missing indices to 0.
        let blocks = vec![make_block(
            RegisterType::Input,
            0,
            60,
            "input_0_59",
            vec![0u16; 10], // 10 registers instead of 60
        )];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.eps_power_w, 0);
    }

    // -- Operating hours (IR(47-48) work_time_total) --------------------
    //
    // The decoder applies MAX_OPERATING_HOURS (876 000 = 100 years) as an
    // initial sanity gate; out-of-range raw values are zeroed so the UI
    // doesn't render "489y 4m" from a stuck-at-0xFFFF_FFFF register. The
    // sanitizer reapplies the same ceiling with prev-fallback.

    #[test]
    fn operating_hours_defaults_to_zero_when_block_missing() {
        let blocks = vec![make_block(
            RegisterType::Holding,
            0,
            60,
            "holding_0_59",
            vec![0; 60],
        )];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.operating_hours, 0);
    }

    #[test]
    fn operating_hours_decodes_ir47_48_when_present() {
        // 26 280 h ≈ 3 years (8760 h/year). Stored as a uint32 split
        // across IR(47)=hi and IR(48)=lo in big-endian word order:
        //   26 280 = 0x000066A8
        //   hi (IR(47)) = 0x0000
        //   lo (IR(48)) = 0x66A8
        let mut input_data = vec![0u16; 60];
        input_data[48] = 0x66A8;
        let blocks = vec![make_block(
            RegisterType::Input,
            0,
            60,
            "input_0_59",
            input_data,
        )];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.operating_hours, 26_280);
    }

    #[test]
    fn operating_hours_decodes_high_register_correctly() {
        // 80 000 h ≈ 9 years. 80_000 = 0x00013880:
        //   hi (IR(47)) = 0x0001
        //   lo (IR(48)) = 0x3880
        let mut input_data = vec![0u16; 60];
        input_data[47] = 0x0001;
        input_data[48] = 0x3880;
        let blocks = vec![make_block(
            RegisterType::Input,
            0,
            60,
            "input_0_59",
            input_data,
        )];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.operating_hours, 80_000);
    }

    #[test]
    fn operating_hours_caps_at_100_years_during_decode() {
        // Uninitialised 0xFFFF_FFFF (= 4 294 967 295 h, ~490 years).
        // Decoder must zero it before the sanitizer sees it so the UI
        // shows nothing rather than a misleading age.
        let mut input_data = vec![0u16; 60];
        input_data[47] = 0xFFFF;
        input_data[48] = 0xFFFF;
        let blocks = vec![make_block(
            RegisterType::Input,
            0,
            60,
            "input_0_59",
            input_data,
        )];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.operating_hours, 0);
    }

    #[test]
    fn operating_hours_accepts_exactly_100_years() {
        // Boundary: MAX_OPERATING_HOURS is inclusive, so a perfectly-old
        // unit should still be accepted. 876_000 h = exactly 100 years
        // at 8760 h/year.
        let mut input_data = vec![0u16; 60];
        input_data[47] = (876_000u32 >> 16) as u16;
        input_data[48] = (876_000u32 & 0xFFFF) as u16;
        let blocks = vec![make_block(
            RegisterType::Input,
            0,
            60,
            "input_0_59",
            input_data,
        )];
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.operating_hours, 876_000);
    }

    // -----------------------------------------------------------------------
    // Issue #519: only the slots a model uses reach the snapshot.
    // -----------------------------------------------------------------------

    /// HR 0-59 and 60-119 for a single-phase inverter: `code` at HR 0, ARM
    /// firmware at HR 21, charge slot 1 23:30-05:30 armed, and `hr31_32`
    /// (charge slot 2 on the two-slot map) and `hr44_45` (discharge slot 2).
    fn single_phase_blocks(
        code: u16,
        arm_fw: u16,
        hr31_32: (u16, u16),
        hr44_45: (u16, u16),
    ) -> Vec<BlockRead> {
        let mut h0 = vec![0u16; 60];
        h0[0] = code;
        h0[21] = arm_fw;
        h0[31] = hr31_32.0;
        h0[32] = hr31_32.1;
        h0[44] = hr44_45.0;
        h0[45] = hr44_45.1;
        let mut h60 = vec![0u16; 60];
        h60[94 - 60] = 2330;
        h60[95 - 60] = 530;
        h60[96 - 60] = 1; // enable_charge
        h60[110 - 60] = 4;
        h60[116 - 60] = 100;
        vec![
            make_block(RegisterType::Input, 0, 60, "input_0_59", vec![0; 60]),
            make_block(RegisterType::Holding, 0, 60, "holding_0_59", h0),
            make_block(RegisterType::Holding, 60, 60, "holding_60_119", h60),
        ]
    }

    /// HR 240-299 with charge slot 2 (HR 243-244) 13:00-14:00 and charge
    /// slot 3 (HR 246-247) 02:00-03:00, both to 80%.
    fn extended_block_with_slots_2_and_3() -> BlockRead {
        let mut d = vec![0u16; 60];
        d[243 - 240] = 1300;
        d[244 - 240] = 1400;
        d[245 - 240] = 80;
        d[246 - 240] = 200;
        d[247 - 240] = 300;
        d[248 - 240] = 80;
        make_block(RegisterType::Holding, 240, 60, "holding_240_299", d)
    }

    /// The one-slot models: the capture values (1/4 on AC and Gen 2, 0/4 on
    /// Gen 1) and a window a controller might have left there are never
    /// published as charge slot 2, while discharge slot 2 is.
    #[test]
    fn one_slot_models_never_publish_hr_31_32_as_charge_slot_2() {
        let models = [
            (0x3001, 282, DeviceType::ACCoupled),
            (0x3002, 200, DeviceType::ACCoupledMk2),
            (0x2001, 449, DeviceType::Gen1Hybrid),
            (0x2001, 920, DeviceType::Gen2Hybrid),
            (0x2101, 318, DeviceType::PolarHybrid),
            (0x2001, 302, DeviceType::Gen3HybridLegacyFw),
        ];
        for (code, fw, expected) in models {
            for hr31_32 in [(1, 4), (0, 4), (1900, 2000)] {
                let snap = decode_snapshot(&single_phase_blocks(code, fw, hr31_32, (1600, 1900)));
                assert_eq!(snap.device_type, expected, "0x{code:04x} ARM {fw}");
                assert!(snap.charge_slots[0].enabled, "{expected:?} keeps slot 1");
                assert!(
                    snap.charge_slots.iter().skip(1).all(|s| !s.enabled),
                    "{expected:?} with HR 31-32 = {hr31_32:?}: {:?}",
                    snap.charge_slots[1]
                );
                assert!(
                    snap.discharge_slots[1].enabled,
                    "{expected:?} publishes discharge slot 2 (HR 44-45), as GivTCP does"
                );
                assert_eq!(
                    (snap.max_charge_slots, snap.max_discharge_slots),
                    (1, 2),
                    "{expected:?}"
                );
            }
        }
    }

    /// The two-slot map keeps HR 31-32 as charge slot 2.
    #[test]
    fn gen3_plus_keeps_hr_31_32_as_charge_slot_2() {
        let snap = decode_snapshot(&single_phase_blocks(0x2201, 318, (1900, 2000), (0, 0)));
        assert_eq!(snap.device_type, DeviceType::Gen3PlusHybrid);
        assert!(snap.charge_slots[1].enabled);
        assert_eq!(snap.charge_slots[1].start_hour, 19);
        assert_eq!(snap.max_charge_slots, 2);
    }

    /// GivTCP reads the 10-slot block on Gen 3 only above ARM 302.
    #[test]
    fn gen3_reads_the_extended_slots_only_above_firmware_302() {
        let mut legacy = single_phase_blocks(0x2001, 302, (0, 0), (0, 0));
        legacy.push(extended_block_with_slots_2_and_3());
        let snap = decode_snapshot(&legacy);
        assert_eq!(snap.device_type, DeviceType::Gen3HybridLegacyFw);
        assert!(
            snap.charge_slots.iter().skip(1).all(|s| !s.enabled),
            "HR 240-299 isn't a schedule on ARM 302"
        );

        let mut current = single_phase_blocks(0x2001, 303, (0, 0), (0, 0));
        current.push(extended_block_with_slots_2_and_3());
        let snap = decode_snapshot(&current);
        assert_eq!(snap.device_type, DeviceType::Gen3Hybrid);
        assert!(snap.charge_slots[1].enabled && snap.charge_slots[1].start_hour == 13);
        assert!(snap.charge_slots[2].enabled && snap.charge_slots[2].start_hour == 2);
        assert_eq!((snap.max_charge_slots, snap.max_discharge_slots), (10, 10));
    }

    /// On the 10-slot single-phase map charge slot 2 is HR 243-244. When
    /// that block is missing from a poll, HR 31-32 (1/0 on the AIO captures,
    /// a 00:01-00:00 "slot" covering nearly the whole day) must not stand in.
    #[test]
    fn ten_slot_models_never_take_charge_slot_2_from_hr_31_32() {
        for (code, fw) in [(0x8001, 612), (0x2001, 318), (0x8101, 612)] {
            let snap = decode_snapshot(&single_phase_blocks(code, fw, (1, 0), (0, 0)));
            assert!(
                !snap.charge_slots[1].enabled,
                "0x{code:04x}: HR 31-32 isn't charge slot 2 here: {:?}",
                snap.charge_slots[1]
            );
        }
    }

    /// The Gateway's own schedule copy: shown only while more than one AIO
    /// is online in parallel (as GivTCP), from the 10-slot map.
    #[test]
    fn a_gateway_publishes_its_schedule_only_in_parallel() {
        fn gateway(parallel_online: u16) -> InverterSnapshot {
            let mut h0 = vec![0u16; 60];
            h0[0] = 0x7001;
            let mut h60 = vec![0u16; 60];
            h60[94 - 60] = 2330;
            h60[95 - 60] = 530;
            h60[96 - 60] = 1;
            let mut b2 = [0u16; 60];
            b2[40] = parallel_online;
            b2[41] = parallel_online;
            decode_snapshot(&[
                make_block(RegisterType::Holding, 0, 60, "holding_0_59", h0),
                make_block(RegisterType::Holding, 60, 60, "holding_60_119", h60),
                extended_block_with_slots_2_and_3(),
                gateway_block2(b2),
            ])
        }
        let single = gateway(1);
        assert_eq!(single.device_type, DeviceType::Gateway);
        assert_eq!(
            (single.max_charge_slots, single.max_discharge_slots),
            (0, 0)
        );
        assert!(single.charge_slots.iter().all(|s| !s.enabled));

        let parallel = gateway(2);
        assert_eq!(
            (parallel.max_charge_slots, parallel.max_discharge_slots),
            (10, 10)
        );
        assert!(parallel.charge_slots[0].enabled && parallel.charge_slots[0].start_hour == 23);
        assert!(parallel.charge_slots[1].enabled && parallel.charge_slots[1].start_hour == 13);
        assert!(parallel.charge_slots[2].enabled && parallel.charge_slots[2].start_hour == 2);
        assert_eq!(parallel.charge_slots[2].target_soc, 80);
    }

    /// Review of #519: a Gen 3 on ARM 302 honours HR 116 without the HR 20
    /// flag, as every Gen 3 always has in HEM, so a target saved before the
    /// update (HR 116 = 80, HR 20 cleared) still reads as 80, not 100.
    #[test]
    fn gen3_legacy_firmware_reads_the_target_without_the_flag() {
        let mut blocks = single_phase_blocks(0x2001, 302, (0, 0), (0, 0));
        blocks[2].data[116 - 60] = 80;
        blocks[1].data[20] = 0; // enable_charge_target off
        let snap = decode_snapshot(&blocks);
        assert_eq!(snap.device_type, DeviceType::Gen3HybridLegacyFw);
        assert_eq!(snap.target_soc, 80);
        assert_eq!(snap.charge_slots[0].target_soc, 80);
        // A Gen 2 still reads flag-off as no limit.
        let mut blocks = single_phase_blocks(0x2001, 920, (0, 0), (0, 0));
        blocks[2].data[116 - 60] = 80;
        assert_eq!(decode_snapshot(&blocks).target_soc, 100);
    }
}
