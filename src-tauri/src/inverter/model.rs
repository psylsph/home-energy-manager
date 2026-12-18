//! Inverter data model structs.
//!
//! Defines the typed representation of inverter state, including battery mode
//! derivation from the three key holding registers (HR 27, 59, 110).

// ---------------------------------------------------------------------------
// Battery state
// ---------------------------------------------------------------------------

/// Battery charging/discharging state, derived from battery power sign.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BatteryState {
    #[default]
    Idle,
    Charging,
    Discharging,
}

impl BatteryState {
    /// Derive battery state from power value.
    ///
    /// Convention matches givenergy-modbus / GivTCP: positive power =
    /// discharging (current flowing OUT of the battery), negative = charging.
    pub fn from_power(power: i32) -> Self {
        if power > 0 {
            Self::Discharging
        } else if power < 0 {
            Self::Charging
        } else {
            Self::Idle
        }
    }
}

// ---------------------------------------------------------------------------
// Battery mode (derived from 3 registers)
// ---------------------------------------------------------------------------

/// Battery operating mode, derived from HR(27), HR(59), HR(110).
///
/// Derivation logic from GivTCP read.py:
/// - eco_mode = HR(27) battery_power_mode: 0=export, 1=self-consumption
/// - enable_discharge = HR(59) boolean
/// - battery_soc_reserve = HR(110) percentage
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BatteryMode {
    #[default]
    Unknown,
    /// eco=1, discharge=false, reserve!=100
    Eco,
    /// eco=1, discharge=false, reserve==100; discharge is held but charging remains available.
    ///
    /// The reserve-100 pause: HEM's fallback on models without HR 318
    /// (`PauseRegisterSupport::Unsupported`) and what older versions, other
    /// apps or the user leave behind. Where HR 318 works HEM pauses with it
    /// instead and the mode reads Eco (#529); see `InverterSnapshot::discharge_paused_at`.
    EcoPaused,
    /// eco=1, discharge=true
    TimedDemand,
    /// eco=0, discharge=true
    TimedExport,
    /// eco=0, discharge=false
    ExportPaused,
}

impl BatteryMode {
    /// Derive the battery mode from the three key holding register values.
    pub fn from_registers(
        battery_power_mode: u16,
        enable_discharge: bool,
        battery_soc_reserve: u16,
    ) -> Self {
        let eco = battery_power_mode == 1;
        match (eco, enable_discharge, battery_soc_reserve == 100) {
            (true, false, false) => Self::Eco,
            (true, false, true) => Self::EcoPaused,
            (true, true, _) => Self::TimedDemand,
            (false, true, _) => Self::TimedExport,
            (false, false, _) => Self::ExportPaused,
        }
    }
}

// ---------------------------------------------------------------------------
// Device type
// ---------------------------------------------------------------------------

/// Authenticated battery-control operations whose register safety varies by
/// inverter family and, for some families, firmware version.
///
/// Start and Stop intentionally share an operation: restoration touches the
/// same model-specific register bank as admission, so neither direction may be
/// enabled unless that complete path is confirmed for the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalControlOperation {
    ForceCharge,
    ForceDischarge,
    PauseCharge,
    PauseDischarge,
    PauseBoth,
}

/// Which parts of the native battery-pause register family are safe to use.
///
/// Legacy AC-coupled AC3 units expose HR318, but their Gen1 firmware ignores or
/// rejects the HR319/320 window registers. They can therefore use a HEM-timed
/// mode-only pause, while the other confirmed families can use the inverter's
/// native pause window as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseRegisterSupport {
    Unsupported,
    ModeOnly,
    ModeAndWindow,
}

/// Which register bank holds a device's battery charge/discharge power
/// limits. The single classification every layer derives from — API routing,
/// decoder, forecast, Adaptive Charge, and (through the shared fixture in
/// `tests/fixtures/device-limit-matrix.json`) the front end — so the register
/// written, the register read back and the displayed scale cannot drift apart
/// (issue #346).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerLimitBank {
    /// DC-hybrid HR 111/112: 0–50, a percentage of battery capacity (50 =
    /// 0.5C); see `inverter::power_limit`.
    HalfScale,
    /// Single-phase AC bank HR 313/314: direct 1–100%. AC-coupled models and
    /// the Gateway.
    AcBank,
    /// Three-phase bank HR 1110/1108: direct 1–100%.
    ThreePhase,
}

impl PowerLimitBank {
    /// Register the charge power limit is written to and read back from.
    pub fn charge_register(self) -> u16 {
        use crate::modbus::registers::{
            HR_3PH_BATTERY_CHARGE_LIMIT, HR_AC_BATTERY_CHARGE_LIMIT, HR_BATTERY_CHARGE_LIMIT,
        };
        match self {
            Self::HalfScale => HR_BATTERY_CHARGE_LIMIT,
            Self::AcBank => HR_AC_BATTERY_CHARGE_LIMIT,
            Self::ThreePhase => HR_3PH_BATTERY_CHARGE_LIMIT,
        }
    }

    /// Register the discharge power limit is written to and read back from.
    pub fn discharge_register(self) -> u16 {
        use crate::modbus::registers::{
            HR_3PH_BATTERY_DISCHARGE_LIMIT, HR_AC_BATTERY_DISCHARGE_LIMIT,
            HR_BATTERY_DISCHARGE_LIMIT,
        };
        match self {
            Self::HalfScale => HR_BATTERY_DISCHARGE_LIMIT,
            Self::AcBank => HR_AC_BATTERY_DISCHARGE_LIMIT,
            Self::ThreePhase => HR_3PH_BATTERY_DISCHARGE_LIMIT,
        }
    }

    /// Whether the register is already a direct 1–100% percentage.
    pub fn is_direct(self) -> bool {
        !matches!(self, Self::HalfScale)
    }
}

/// How an HR(0) device type code was matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DtcMatch {
    /// A code in a known DTC range.
    Exact,
    /// Not a known code, but its family prefix (high byte) is.
    PrefixFallback,
    /// Neither the code nor its prefix is known.
    Unknown,
}

/// Result of [`DeviceType::detection_trace`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetectionTrace {
    pub raw_dtc: u16,
    pub arm_fw: u16,
    pub matched: DtcMatch,
    /// Device type from the DTC alone.
    pub base: DeviceType,
    /// Device type after ARM-firmware refinement (same as `base` for non-0x20xx).
    pub refined: DeviceType,
    /// Whether ARM firmware is consulted for this DTC family (0x20xx only).
    pub arm_refinement_applicable: bool,
}

/// Inverter hardware variant, read from holding register HR(0).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DeviceType {
    Gen1Hybrid,
    Gen2Hybrid,
    Gen3Hybrid,
    /// A Gen 3 hybrid on ARM firmware 302 or earlier. Everything a Gen 3 does
    /// except the schedule: GivTCP (and the fork's `has_extended_slots`) give
    /// Gen 3 the 10-slot map only above firmware 302, so this one has charge
    /// slot 1 and discharge slots 1-2, and HR 240-299 isn't a schedule
    /// (issue #519).
    Gen3HybridLegacyFw,
    PolarHybrid,
    Gen3PlusHybrid,
    PvInverter,
    ACCoupled,
    ACCoupledMk2,
    ThreePhase,
    ACThreePhase,
    Ems,
    Gateway,
    AllInOne6kW,
    AllInOne3_6kW,
    AllInOne5kW,
    HybridHvGen3,
    AllInOneHybrid,
    Gen4Hybrid,
    Unknown(u16),
}

impl Default for DeviceType {
    fn default() -> Self {
        Self::Unknown(0)
    }
}

impl DeviceType {
    /// Map a raw HR(0) hex value to DeviceType.
    pub fn from_register(val: u16) -> Self {
        Self::classify_register(val).0
    }

    /// Like [`from_register`](Self::from_register), but also reports how the
    /// code was matched, so detection logs can say whether a model came from a
    /// known DTC or from the family-prefix fallback.
    pub fn classify_register(val: u16) -> (Self, DtcMatch) {
        let exact = match val {
            0x1001 => Self::Gen1Hybrid,
            // 0x20xx hybrids can only be generation-refined with ARM firmware.
            0x2001..=0x20ff => Self::Gen1Hybrid,
            0x2101..=0x21ff => Self::PolarHybrid,
            0x2201..=0x22ff => Self::Gen3PlusHybrid,
            0x2301..=0x23ff => Self::PvInverter,
            0x3001 => Self::ACCoupled,
            0x3002 => Self::ACCoupledMk2,
            0x4001..=0x40ff => Self::ThreePhase,
            0x5001..=0x50ff => Self::Ems,
            0x6001..=0x60ff => Self::ACThreePhase,
            0x7001..=0x70ff => Self::Gateway,
            0x8001 => Self::AllInOne6kW,
            0x8002 => Self::AllInOne3_6kW,
            0x8003 => Self::AllInOne5kW,
            0x8101..=0x81ff => Self::HybridHvGen3,
            0x8201..=0x82ff => Self::AllInOneHybrid,
            0x8301..=0x83ff => Self::Gen4Hybrid,
            _ => {
                let prefix = val >> 8;
                let fallback = match prefix {
                    0x10 => Self::Gen1Hybrid,
                    0x20 => Self::Gen1Hybrid,
                    0x21 => Self::PolarHybrid,
                    0x22 => Self::Gen3PlusHybrid,
                    0x23 => Self::PvInverter,
                    0x30 => Self::ACCoupled,
                    0x40 => Self::ThreePhase,
                    0x50 => Self::Ems,
                    0x60 => Self::ACThreePhase,
                    0x70 => Self::Gateway,
                    0x80 => Self::AllInOne6kW,
                    0x81 => Self::HybridHvGen3,
                    0x82 => Self::AllInOneHybrid,
                    0x83 => Self::Gen4Hybrid,
                    _ => return (Self::Unknown(val), DtcMatch::Unknown),
                };
                return (fallback, DtcMatch::PrefixFallback);
            }
        };
        (exact, DtcMatch::Exact)
    }

    /// Refine the device type using the ARM firmware version.
    /// Reference behaviour for 0x20xx hybrids:
    /// ARM FW century 3 -> Gen3, 8/9 -> Gen2, anything else -> Gen1. A Gen 3
    /// on firmware 302 or earlier keeps the two-slot schedule
    /// ([`GEN3_EXTENDED_SLOTS_MIN_ARM_FW`]).
    pub fn refine_with_arm_fw(self, raw_dtc: u16, arm_fw: u16) -> Self {
        if raw_dtc >> 8 != 0x20 {
            return self;
        }
        match arm_fw / 100 {
            3 if arm_fw < GEN3_EXTENDED_SLOTS_MIN_ARM_FW => Self::Gen3HybridLegacyFw,
            3 => Self::Gen3Hybrid,
            8 | 9 => Self::Gen2Hybrid,
            _ => Self::Gen1Hybrid,
        }
    }

    /// Step-by-step account of how a raw HR(0) code and ARM firmware map to a
    /// device type. Pure, so the poll loop can log it and tests can pin it.
    pub fn detection_trace(raw_dtc: u16, arm_fw: u16) -> DetectionTrace {
        let (base, matched) = Self::classify_register(raw_dtc);
        let refined = base.refine_with_arm_fw(raw_dtc, arm_fw);
        DetectionTrace {
            raw_dtc,
            arm_fw,
            matched,
            base,
            refined,
            arm_refinement_applicable: raw_dtc >> 8 == 0x20,
        }
    }

    /// Nominal battery voltage for capacity calculation.
    ///
    /// Per givenergy-modbus and GivTCP references, the kWh calculation uses
    /// a fixed nominal voltage per device type, NOT the live system voltage.
    pub fn nominal_battery_voltage(&self) -> f32 {
        match self {
            Self::AllInOne6kW | Self::AllInOne3_6kW | Self::AllInOne5kW => 307.0,
            Self::ThreePhase | Self::ACThreePhase => 76.8,
            // Stackable HV batteries (GIV-BAT-3.4-HV modules) use 76.8V per
            // module; the capacity formula multiplies by module count. The AIO
            // and Gen4 hybrids are fixed single-unit batteries at 307.0V.
            // Note: GivTCP uses 317V for AIO family "8"; 307V matches
            // givenergy-modbus. The 3.2% difference is ~0.6 kWh on a 19.6 kWh
            // pack — negligible for displayed capacity.
            Self::HybridHvGen3 => 76.8,
            Self::AllInOneHybrid | Self::Gen4Hybrid => 307.0,
            _ => 51.2,
        }
    }

    /// Human-readable display name for the device type.
    pub fn display_name(&self) -> &'static str {
        match self {
            Self::Gen1Hybrid => "Gen 1 Hybrid",
            Self::Gen2Hybrid => "Gen 2 Hybrid",
            Self::Gen3Hybrid | Self::Gen3HybridLegacyFw => "Gen 3 Hybrid",
            Self::PolarHybrid => "Polar Hybrid",
            Self::Gen3PlusHybrid => "Gen 3 Plus Hybrid",
            Self::PvInverter => "PV Inverter",
            Self::ACCoupled => "AC Coupled",
            Self::ACCoupledMk2 => "AC Coupled Mk2",
            Self::ThreePhase => "Three Phase",
            Self::ACThreePhase => "AC Three Phase",
            Self::Ems => "EMS",
            Self::Gateway => "Gateway",
            Self::AllInOne6kW => "All-in-One 6kW",
            Self::AllInOne3_6kW => "All-in-One 3.6kW",
            Self::AllInOne5kW => "All-in-One 5kW",
            Self::HybridHvGen3 => "Hybrid HV Gen3",
            Self::AllInOneHybrid => "All-in-One Hybrid",
            Self::Gen4Hybrid => "Gen 4 Hybrid",
            Self::Unknown(_) => "Unknown",
        }
    }

    /// Maximum battery charge/discharge power in watts.
    ///
    /// Per GivTCP source code, the inverter hardware limits the DC battery
    /// charge/discharge rate regardless of what the register says.
    pub fn max_battery_power_w(&self) -> u32 {
        match self {
            Self::Gen1Hybrid | Self::PolarHybrid | Self::Gen3PlusHybrid | Self::PvInverter => 2600,
            Self::Gen2Hybrid | Self::Gen3Hybrid | Self::Gen3HybridLegacyFw => 3600,
            Self::ACCoupled | Self::ACCoupledMk2 => 3000,
            Self::ThreePhase | Self::ACThreePhase => 6000,
            Self::AllInOne6kW => 6000,
            Self::AllInOne3_6kW => 3600,
            Self::AllInOne5kW => 5000,
            Self::HybridHvGen3 | Self::AllInOneHybrid | Self::Gen4Hybrid => 6000,
            Self::Ems | Self::Gateway | Self::Unknown(_) => 0,
        }
    }

    /// Maximum AC output power in watts (coarse fallback by model family).
    pub fn max_ac_power_w(&self) -> u32 {
        match self {
            Self::Gen1Hybrid | Self::Gen2Hybrid | Self::Gen3Hybrid | Self::Gen3HybridLegacyFw => {
                5000
            }
            Self::PolarHybrid | Self::Gen3PlusHybrid | Self::PvInverter => 5000,
            Self::ACCoupled => 3000,
            Self::ACCoupledMk2 => 3600,
            Self::ThreePhase | Self::ACThreePhase => 6000,
            Self::Gateway => 12000,
            Self::AllInOne6kW | Self::HybridHvGen3 | Self::AllInOneHybrid | Self::Gen4Hybrid => {
                6000
            }
            Self::AllInOne3_6kW => 3600,
            Self::AllInOne5kW => 5000,
            Self::Ems | Self::Unknown(_) => 0,
        }
    }

    /// Maximum AC output power in watts from the full DTC code.
    pub fn max_ac_power_for_dtc(raw_dtc: u16, fallback: u32) -> u32 {
        match raw_dtc {
            0x2001 | 0x2101 | 0x2201 | 0x2301 => 5000,
            0x2002 | 0x2102 | 0x2202 | 0x2302 => 4600,
            0x2003 | 0x2103 | 0x2203 | 0x2303 => 3600,
            0x2104 | 0x2204 | 0x2304 => 6000,
            0x2105 | 0x2205 => 7000,
            0x2106 | 0x2206 => 8000,
            0x3001 => 3000,
            0x3002 => 3600,
            0x4001 => 6000,
            0x4002 => 8000,
            0x4003 => 10000,
            0x4004 => 11000,
            // Larger and newer models, from the library's `_DTC_RATED_POWER`
            // (GivEnergy app v4.0.7). 0x41xx (commercial) stays unlisted.
            0x4005 | 0x6005 => 15000,
            0x4006 | 0x6006 => 20000,
            0x6001 => 6000,
            0x6002 => 8000,
            0x6003 => 10000,
            0x6004 => 11000,
            0x7001 => 12000,
            0x8001 | 0x8101 | 0x8201 | 0x8304 => 6000,
            0x8002 => 3600,
            0x8003 => 5000,
            0x8102 | 0x8202 => 8000,
            0x8103 | 0x8203 => 10000,
            0x8204 => 12000,
            0x8205 => 11000,
            _ => fallback,
        }
    }

    /// Maximum EPS output power in watts for this device family.
    ///
    /// The EPS measurement is an AC output and cannot exceed the inverter's
    /// rated AC output. Prefer the rating decoded from the full DTC when it
    /// is available, falling back to the coarse family rating otherwise.
    /// Batteryless plant controllers and PV-only inverters have no EPS output
    /// source, so a non-zero read from them is treated as invalid.
    pub fn max_eps_power_w(&self, rated_ac_power_w: u32) -> u32 {
        match self {
            Self::Gateway | Self::Ems | Self::PvInverter => 0,
            Self::Unknown(_) => rated_ac_power_w.max(10_000),
            _ if rated_ac_power_w > 0 => rated_ac_power_w,
            _ => self.max_ac_power_w(),
        }
    }

    /// Maximum battery charge/discharge power in watts from DTC + ARM firmware.
    pub fn max_battery_power_for_dtc(raw_dtc: u16, arm_fw: u16, fallback: u32) -> u32 {
        if raw_dtc >> 8 == 0x20 {
            return if matches!(arm_fw / 100, 3 | 8 | 9) {
                3600
            } else {
                2600
            };
        }
        match raw_dtc {
            0x2101..=0x21ff => 2600,
            0x2201 => 5400,
            0x3001 | 0x3002 => 3000,
            0x8001 => 6000,
            0x8002 => 3600,
            0x8003 => 5000,
            0x8102 => 8000,
            0x8103 => 10000,
            _ => fallback,
        }
    }

    /// Whether this device supports the extended 10-slot register map.
    pub fn supports_gen3_extended(&self) -> bool {
        matches!(
            self,
            Self::Gen3Hybrid
                | Self::AllInOne6kW
                | Self::AllInOne3_6kW
                | Self::AllInOne5kW
                | Self::HybridHvGen3
                | Self::AllInOneHybrid
                | Self::Gen4Hybrid
        )
    }

    /// Whether this device uses the three-phase schedule register map.
    ///
    /// Slots 1-2 live in HR1113-1121; slots 3-10 reuse the extended
    /// HR240-299 schedule block.
    pub fn uses_three_phase_schedule_slots(&self) -> bool {
        // NOTE: Gateway is deliberately excluded. Although it shares the
        // Gateway/EMS *telemetry* bank (IR 1600-1859) with three-phase models,
        // its schedule registers keep the single-phase layout (HR 94/95,
        // 56/57, 96, 116) and it has no registers in the three-phase control
        // bank (HR 1080-1124); routing it there caused quick actions to
        // silently do nothing (issue #149). Those single-phase registers are
        // the Gateway's own copy and don't reach the AIO either (issue #428),
        // so HEM refuses battery writes to a Gateway.
        // Mirrors dewet22/givenergy-modbus `slot_map` (Gateway →
        // SINGLE_PHASE_SLOTS) and GivTCP ("gateway" is not "3ph" for write
        // routing).
        //
        // The HV Gen3 hybrid (0x81xx) and the AIO Hybrid (0x82xx) are
        // physically single-phase and use the single-phase map too (issue
        // #432). GivTCP moved the AIO Hybrid out of its three-phase set after
        // it rejected the 1000-range reads (britkat1980/giv_tcp#621), and the
        // fork it pins dropped HYBRID_HV_GEN3 after the first 81xx capture
        // (hass#295): that unit answers 1000-range reads with zeros, so the
        // three-phase layout looked like a live but idle plant rather than an
        // unreadable one.
        matches!(self, Self::ThreePhase | Self::ACThreePhase)
    }

    /// Whether this device uses the extended HR240-299 slot/target block.
    pub fn uses_extended_schedule_slots(&self) -> bool {
        self.supports_gen3_extended() || self.uses_three_phase_schedule_slots()
    }

    /// Maximum number of charge schedule slots this device supports, as GivTCP
    /// publishes them (`read.py::getTimeslots`, issue #519).
    ///
    /// - The 10-slot map (Gen 3 above ARM 302, Gen 4, the All-in-Ones, HV
    ///   Gen 3, AIO Hybrid, three-phase): **10**
    /// - AC Coupled, Gen 1, Gen 2, Polar and Gen 3 on ARM 302 or earlier:
    ///   **1** (HR 94-95). These still have registers at HR 31-32, but they
    ///   aren't a slot: real captures hold constants there (1/4 on AC and
    ///   Gen 2, 0/4 on Gen 1), and GivTCP publishes only charge slot 1.
    /// - Gen 3 Plus (not a GivTCP model) and the rest: **2**
    /// - The Gateway: its own copy of the 10-slot map, shown only in parallel
    ///   and never written (see [`Self::shown_slots`]).
    pub fn max_charge_slots(&self) -> u8 {
        match self {
            Self::ACCoupled
            | Self::ACCoupledMk2
            | Self::Gen1Hybrid
            | Self::Gen2Hybrid
            | Self::PolarHybrid
            | Self::Gen3HybridLegacyFw => 1,
            Self::Gateway => 10,
            dt if dt.uses_extended_schedule_slots() => 10,
            _ => 2,
        }
    }

    /// Whether the global charge target (HR 116) is honoured as it stands,
    /// without the HR 20 enable flag. True on the 10-slot models and every
    /// Gen 3, early firmware included: GivTCP writes HR 116 alone on every
    /// model, and nothing says a Gen 3 on ARM 302 or earlier treats it the way
    /// AC-coupled and Gen 1/2 do, where the flag off means "no limit". This is
    /// separate from the slot map: an early-firmware Gen 3 has no per-slot
    /// targets (HR 242+) but keeps Gen 3's target handling (review of #519).
    pub fn honours_charge_target_without_flag(&self) -> bool {
        self.uses_extended_schedule_slots() || matches!(self, Self::Gen3HybridLegacyFw)
    }

    /// Whether HR 31-32 is charge slot 2 on this device: only on the two-slot
    /// single-phase map. The one-slot models keep other values there, the
    /// 10-slot single-phase map (and the Gateway's copy of it) moves slot 2 to
    /// HR 243-244, and three-phase uses HR 1115-1116 (issue #519).
    pub fn uses_hr31_charge_slot_2(&self) -> bool {
        self.max_charge_slots() == 2 && !self.uses_three_phase_schedule_slots()
    }

    /// Whether this device's schedule is read from the 10-slot HR 240-299 map:
    /// every model that uses it, and the Gateway, which keeps its own copy of
    /// it (GivTCP and the fork read it there, britkat1980/giv_tcp#577).
    pub fn reads_extended_slot_block(&self) -> bool {
        self.uses_extended_schedule_slots() || matches!(self, Self::Gateway)
    }

    /// The (charge, discharge) slots the snapshot shows, given how many AIOs
    /// a Gateway reports online (`parallel_aio_online`, ignored elsewhere).
    ///
    /// GivTCP publishes a Gateway's schedule only while more than one AIO is
    /// online in parallel (`read.py`, `parallel_aio_online_num > 1`); with
    /// one there is none. HEM shows it then, read-only, and never acts on it
    /// (issue #428). Every other model shows what it has.
    pub fn shown_slots(&self, parallel_aio_online: u8) -> (u8, u8) {
        match self {
            Self::Gateway if parallel_aio_online <= 1 => (0, 0),
            _ => (self.max_charge_slots(), self.max_discharge_slots()),
        }
    }

    /// Whether the inverter's built-in battery calibration (HR 29) is offered.
    ///
    /// Every single-phase low-voltage hybrid and AC-coupled model, whatever the
    /// battery generation or BMS firmware: GivTCP's `setBatteryCalibration` and
    /// givenergy-modbus's `set_calibrate_battery_soc` write HR 29 with no model
    /// or firmware check, and GivEnergy numbers Gen 1/2 firmware in the 3000
    /// series, so a firmware threshold hid it from the batteries that need it
    /// (issue #477). Three-phase, the HV models (HV Gen3, the All-in-Ones and
    /// AIO Hybrid) and batteryless or unidentified devices stay without it:
    /// HEM hasn't seen the write work on them, so it doesn't risk it.
    pub fn supports_manual_battery_calibration(&self) -> bool {
        matches!(
            self,
            Self::Gen1Hybrid
                | Self::Gen2Hybrid
                | Self::Gen3Hybrid
                | Self::Gen3HybridLegacyFw
                | Self::Gen3PlusHybrid
                | Self::PolarHybrid
                | Self::ACCoupled
                | Self::ACCoupledMk2
        )
    }

    /// Maximum number of discharge schedule slots this device supports, as
    /// GivTCP publishes them: discharge slots 1-2 (HR 56-57, HR 44-45) on every
    /// single-phase model, AC Coupled and Gen 1 included, and 10 on the
    /// 10-slot map (issue #519).
    pub fn max_discharge_slots(&self) -> u8 {
        match self {
            Self::Gateway => 10,
            dt if dt.uses_extended_schedule_slots() => 10,
            _ => 2,
        }
    }

    /// Returns additional register blocks that should be polled for this device type,
    /// beyond the standard set (IR 0-59, HR 0-59, HR 60-119).
    pub fn extra_poll_blocks(&self) -> &'static [crate::modbus::registers::RegisterBlock] {
        use crate::modbus::registers::{
            AC_CONFIG_BLOCK, AC_EXTENDED_AND_THREE_PHASE_BLOCKS, EXTENDED_AND_AC_CONFIG_BLOCKS,
            EXTENDED_AND_THREE_PHASE_BLOCKS, EXTENDED_SLOTS_BLOCK,
        };
        match self {
            Self::ACThreePhase => AC_EXTENDED_AND_THREE_PHASE_BLOCKS,
            Self::ThreePhase => EXTENDED_AND_THREE_PHASE_BLOCKS,
            // Residential All-in-One models carry an AC output stage and expose
            // the HR 300-359 config block (EPS, export priority, pause mode/slot).
            // Gen3 Hybrid is deliberately NOT here: per givenergy-modbus
            // `_AC_CONFIG_BLOCK_MODELS = {AC, AC_3PH, ALL_IN_ONE}` the DC-coupled
            // Gen3 hybrid lacks the AC-output register block and the dongle
            // times out when polled for HR 300-359. Polling it wasted a cycle
            // and (worse) made the pause-discharge / EPS / Timed Discharge
            // registers appear readable when the hardware has no such state.
            Self::AllInOne6kW | Self::AllInOne3_6kW | Self::AllInOne5kW => {
                EXTENDED_AND_AC_CONFIG_BLOCKS
            }
            dt if dt.supports_gen3_extended() => &[EXTENDED_SLOTS_BLOCK],
            // The Gateway also reads HR 300-359 for its charge/discharge limits
            // (see `uses_ac_limit_registers`), but only on detail polls — the
            // poll client adds it there, so it is not listed here.
            Self::ACCoupled | Self::ACCoupledMk2 => &[AC_CONFIG_BLOCK],
            _ => &[],
        }
    }

    /// Whether this device is a three-phase model that needs the IR(1000-1414)
    /// measurement blocks polled. These models store all real-time PV/grid/battery
    /// measurements in the 1000+ range instead of IR 0-59.
    ///
    /// The HV Gen3 hybrid (0x81xx) and the AIO Hybrid (0x82xx) are HV but
    /// physically single-phase, and answer those reads with zeros (or reject
    /// them, britkat1980/giv_tcp#621), so they poll the single-phase bank
    /// (issue #432).
    pub fn needs_three_phase_input_blocks(&self) -> bool {
        matches!(self, Self::ThreePhase | Self::ACThreePhase)
    }

    /// Whether this device's capacity, voltage, current and SOC come from the
    /// HV BCU/BMU cluster rather than the inverter's own registers.
    ///
    /// The 1000-range layouts and the HV hybrids (0x81xx / 0x82xx) commonly
    /// leave HR(55) at zero and carry no usable capacity in the standard bank,
    /// so `derive_battery_fields_from_bms` has to fill those in. This is about
    /// where the battery data lives, not about the telemetry layout: the HV
    /// Gen3 and the AIO Hybrid are single-phase (issue #432) and still need the
    /// cluster.
    pub fn battery_fields_come_from_the_hv_cluster(&self) -> bool {
        matches!(
            self,
            Self::ThreePhase | Self::ACThreePhase | Self::HybridHvGen3 | Self::AllInOneHybrid
        )
    }

    /// Whether this device's battery uses the HV BCU/BMU stack protocol
    /// (device addresses 0x70/0x50) rather than the LV pack protocol (0x32).
    ///
    /// Mirrors givenergy-modbus `_HV_MODELS` / `PlantCapabilities.is_hv`:
    /// coarse families "4" (HYBRID_3PH), "6" (AC_3PH) and "8" (ALL_IN_ONE and
    /// variants) all use HV stacks.
    ///
    /// For these models the LV BMS read at 0x32 will not respond; battery
    /// temperature/capacity must come from the BCU cluster read at 0x70.
    pub fn uses_hv_battery(&self) -> bool {
        matches!(
            self,
            Self::ThreePhase
                | Self::ACThreePhase
                | Self::AllInOne6kW
                | Self::AllInOne3_6kW
                | Self::AllInOne5kW
                | Self::HybridHvGen3
                | Self::AllInOneHybrid
        )
    }

    /// Whether schedule (charge/discharge slot) writes/reads are supported for this device.
    pub fn supports_schedule_slots(&self) -> bool {
        !matches!(self, Self::Ems | Self::PvInverter)
    }

    /// Preferred Modbus slave address for operational inverter register reads.
    ///
    /// Matches givenergy-modbus/GivTCP: `0x11` is canonical for detection and
    /// most models; AC-coupled and Gen1 Hybrid expose operational registers at
    /// `0x31`. Battery BMS reads remain separate at `0x32`/`0x33+`.
    pub fn preferred_read_slave_address(&self) -> u8 {
        match self {
            Self::ACCoupled | Self::ACCoupledMk2 | Self::Gen1Hybrid => 0x31,
            _ => 0x11,
        }
    }

    /// Whether this device is the GivEnergy Gateway (system controller / AC
    /// distribution hub for one or more All-in-One units).
    ///
    /// Mirrors `givenergy-modbus` `PlantCapabilities.is_gateway`: the Gateway
    /// exposes a unique aggregation Input Register bank at IR 1600–1859 (grid,
    /// PV, load, per-AIO battery SOC/power/energy, faults) instead of the
    /// standard IR 0-59 / IR 1000-1414 telemetry ranges used by hybrids and
    /// three-phase models. Detection is by DTC family 0x70xx (HR(0)) confirmed
    /// by a `GW`-prefixed serial on HR(13-17).
    pub fn needs_gateway_input_blocks(&self) -> bool {
        matches!(self, Self::Gateway)
    }

    /// Whether battery settings written to this device reach the battery.
    ///
    /// False for the Gateway (issue #428): it keeps its own copy of the
    /// schedule and battery registers and doesn't pass writes to the AIO. A
    /// real install read slot 1, reserve, AC limits, power rate and EPS on the
    /// Gateway that all differed from the AIO's, and a charge slot saved
    /// through the Gateway read back there while the AIO kept its old one.
    pub fn battery_controls_reach_battery(&self) -> bool {
        !matches!(self, Self::Gateway)
    }

    /// Whether HEM may write `register` on this device.
    ///
    /// On a Gateway only the clock (HR 35-40, HR 166), reboot (HR 163) and
    /// plant export limit (HR 2071) are allowed: every other write would land
    /// on the Gateway's own copy and never reach the AIO (issue #428). HR
    /// 31-32 is refused wherever it isn't charge slot 2: there it holds
    /// something else, and a write could change a setting HEM can't name
    /// (issue #519). Every other register is accepted (the encoder's
    /// whitelist still applies).
    pub fn accepts_write(&self, register: u16) -> bool {
        use crate::modbus::registers::{
            HR_CHARGE_SLOT_2_END, HR_CHARGE_SLOT_2_START, HR_EMS_EXPORT_POWER_LIMIT, HR_ENABLE_RTC,
            HR_INVERTER_REBOOT, HR_SYSTEM_TIME_SECOND, HR_SYSTEM_TIME_YEAR,
        };
        if matches!(register, HR_CHARGE_SLOT_2_START | HR_CHARGE_SLOT_2_END)
            && !self.uses_hr31_charge_slot_2()
        {
            return false;
        }
        self.battery_controls_reach_battery()
            || (HR_SYSTEM_TIME_YEAR..=HR_SYSTEM_TIME_SECOND).contains(&register)
            || matches!(
                register,
                HR_ENABLE_RTC | HR_INVERTER_REBOOT | HR_EMS_EXPORT_POWER_LIMIT
            )
    }

    /// Whether this device has no directly-attached battery.
    ///
    /// Used to skip the LV pack BMS read (slave 0x32) and the HV BCU/BMU stack
    /// probe (0xA0/0x70/0x50), which serve nothing meaningful on these models
    /// and only burn poll-cycle time. The Gateway aggregates battery data from
    /// its child AIO(s) in its own register bank; EMS/PvInverter simply have no
    /// battery. Gen4 Hybrid (0x83xx) is also batteryless and uses the extended
    /// inverter register map without an LV pack at 0x32. `Unknown` is
    /// intentionally excluded so an unidentified device still gets the
    /// standard LV probe during detection.
    pub fn is_batteryless(&self) -> bool {
        matches!(
            self,
            Self::Gateway | Self::Ems | Self::PvInverter | Self::Gen4Hybrid
        )
    }

    /// Whether this device has a confirmed, safely writable Emergency Power
    /// Supply (EPS) enable register.
    ///
    /// AC-coupled and residential All-in-One models use whitelisted HR 317.
    /// Hybrid HV Gen3 exposes the read-back `backup_enable` field at HR 1105,
    /// but neither reference implementation includes HR 1105 in its safe-write
    /// set, so it remains excluded from user control until writing is confirmed.
    pub fn supports_eps(&self) -> bool {
        matches!(
            self,
            Self::ACCoupled
                | Self::ACCoupledMk2
                | Self::ACThreePhase
                | Self::AllInOne6kW
                | Self::AllInOne3_6kW
                | Self::AllInOne5kW
        )
    }

    /// Whether the charge/discharge power-limit registers are a direct
    /// 1–100% percentage (AC-coupled and the three-phase-limit banks)
    /// rather than the 0–50 DC-hybrid half scale the UI doubles.
    ///
    /// Mirrors `deviceCapabilities.ts::usesDirectChargeLimit` so backend
    /// kW derivations (forecast SOC projection) agree with the Control
    /// page's rate maths. The AIO kW variants (0x80xx) are not included.
    ///
    /// The Gateway (0x70xx) is included even though it is single-phase-class
    /// for schedule slots (issue #149): GivTCP writes its charge/discharge
    /// rate to HR 313/314 (`write.py` routes "gateway" through
    /// `set_battery_charge_limit_ac`) and reads it back from the same
    /// registers, so it uses the AC-limit bank — see
    /// [`Self::uses_ac_limit_registers`].
    pub fn uses_direct_charge_limit(&self) -> bool {
        self.power_limit_bank().is_direct()
    }

    /// The register bank holding this device's charge/discharge power limits.
    ///
    /// Three-phase-layout families use HR 1108/1110; AC-coupled models and the
    /// Gateway use HR 313/314; everything else — DC hybrids, the residential
    /// AIO, PV inverters, EMS and unknown models — uses HR 111/112.
    pub fn power_limit_bank(&self) -> PowerLimitBank {
        if self.uses_three_phase_schedule_slots() {
            PowerLimitBank::ThreePhase
        } else if self.uses_ac_limit_registers() {
            PowerLimitBank::AcBank
        } else {
            PowerLimitBank::HalfScale
        }
    }

    /// Whether the charge/discharge power limits live in the single-phase
    /// AC-limit bank (HR 313/314, direct 1–100%) rather than the DC-hybrid
    /// HR 111/112 or the three-phase HR 1108/1110 registers.
    ///
    /// AC-coupled models, plus the Gateway: GivTCP polls HR 300-359 for the
    /// Gateway (`Model.add_regs` family '7') and routes its charge/discharge
    /// rate through `set_battery_charge_limit_ac`, reading it back from
    /// `battery_charge_limit_ac` (`read.py`, parallel-AIO controls). Prefer
    /// [`Self::power_limit_bank`]; this exists for the decoder's HR 313/314
    /// copy.
    pub fn uses_ac_limit_registers(&self) -> bool {
        matches!(self, Self::ACCoupled | Self::ACCoupledMk2 | Self::Gateway)
    }

    /// Whether `active_power_rate` is read from (and written to) HR 50.
    ///
    /// The 1000-range-layout families store the inverter's max-output
    /// percentage at HR 1002 (`active_rate`), which
    /// `decode_holding_1000_1079` decodes *after* HR 50 and therefore
    /// supersedes it. The write path has no matching branch —
    /// `SetActivePowerRate` encodes HR 50 unconditionally — and HR 1002 is not
    /// in `SAFE_WRITE_REGS`, with neither reference library shipping a setter
    /// for it. So on these models an Active Power Limit control would write a
    /// register the layout ignores and then read the previous value back: the
    /// front end hides it via
    /// `deviceCapabilities.ts::deviceUsesHr50ActivePowerRate` and
    /// `POST /api/control/active-power-rate` refuses it (issue #346).
    ///
    /// Unknown device codes — including the unsupported commercial
    /// 0x41xx/0x51xx families — are excluded: their register map is not HEM's,
    /// so no HR 50 write is offered or accepted for them.
    pub fn uses_hr50_active_power_rate(&self) -> bool {
        !matches!(
            self,
            Self::ThreePhase | Self::ACThreePhase | Self::Unknown(_)
        )
    }

    /// Return the native battery-pause capability for this model, as GivTCP
    /// gives it (`pause_registers` in its `modbus_patches.py`; the model list
    /// is checked by `tests/fixtures/givtcp-model-contract.json`).
    ///
    /// The dashboard Timed Discharge feature requires the full HR318-320
    /// window. The authenticated API can additionally use a HEM-timed,
    /// HR318-only pause on the Gen1 (ARM 187 and later, which rejects the
    /// window registers) and the AC-coupled models (ARM 200 and later).
    /// Models without the HR 300-359 AC-config block (Gen2, Gen3, HV Gen3, AIO
    /// Hybrid, Gen1) are probed with a targeted read instead — see `poll.rs`.
    pub fn pause_register_support(&self, arm_fw: u16) -> PauseRegisterSupport {
        match self {
            Self::ACThreePhase
            | Self::AllInOne6kW
            | Self::AllInOne3_6kW
            | Self::AllInOne5kW
            | Self::HybridHvGen3
            | Self::AllInOneHybrid
            | Self::Gen2Hybrid
            | Self::Gen3Hybrid
            | Self::Gen3HybridLegacyFw => PauseRegisterSupport::ModeAndWindow,
            Self::Gen1Hybrid if arm_fw >= GEN1_PAUSE_MIN_ARM_FW => PauseRegisterSupport::ModeOnly,
            Self::ACCoupled | Self::ACCoupledMk2 if arm_fw >= AC_PAUSE_MIN_ARM_FW => {
                PauseRegisterSupport::ModeOnly
            }
            _ => PauseRegisterSupport::Unsupported,
        }
    }

    /// Whether this device polls the HR 300-359 AC-config block, which carries
    /// the pause mode/slot (HR 318-320) among other AC-output settings.
    ///
    /// Models that support the pause without this block (the Gen1, Gen2 and
    /// Gen3 hybrids, HV Gen3, AIO Hybrid) get a targeted HR 318 (or 318-320)
    /// probe instead — see `poll.rs`.
    pub fn polls_ac_config_block(&self) -> bool {
        self.extra_poll_blocks().iter().any(|block| {
            block.start == 300
                && block.register_type == crate::modbus::registers::RegisterType::Holding
        })
    }

    /// Whether this firmware ignores Minimum SOC (HR 110) and only stops
    /// discharging at the Battery Cutoff (HR 114, issues #540, #541).
    ///
    /// Only a Gen 1 running the original 4xx ARM firmware: owners report it
    /// carries on discharging past Minimum SOC and stops only at the cutoff,
    /// and GivEnergy's 1xx firmware log lists a "Reserve limit fix". There the
    /// cutoff is the everyday floor, so the forecasts use it and HEM ends its
    /// own exports itself. Everywhere else Minimum SOC works and the cutoff is
    /// only the power-cut floor. This is the one place the rule lives: the
    /// poll publishes it on the snapshot as `ignores_minimum_soc`.
    pub fn ignores_minimum_soc(&self, arm_fw: u16) -> bool {
        matches!(self, Self::Gen1Hybrid) && arm_fw / 100 == GEN1_ORIGINAL_ARM_FW_CENTURY
    }

    /// Whether HR 114 is this model's Battery Cutoff (#540): single-phase
    /// models with a battery. Three-phase keeps its cutoff at HR 1078, and the
    /// batteryless models have nothing to cut off.
    pub fn reads_battery_cutoff(&self) -> bool {
        !self.uses_three_phase_schedule_slots() && !self.is_batteryless()
    }

    /// Whether this device supports writing the native pause mode (HR318).
    pub fn supports_pause_mode(&self, arm_fw: u16) -> bool {
        !matches!(
            self.pause_register_support(arm_fw),
            PauseRegisterSupport::Unsupported
        )
    }

    /// Whether HEM's own pauses (the limiters, the dispatch hold, the
    /// dashboard Pause and the Charge Cap) use HR 318 on this model rather
    /// than the reserve. The AC three-phase has HR 318 only for Timed
    /// Discharge (#433): GivTCP gives it no pause and nothing here has run
    /// one on real hardware, so a safety pause there stays on the reserve.
    pub fn pauses_battery_natively(&self, arm_fw: u16) -> bool {
        !matches!(self, Self::ACThreePhase) && self.supports_pause_mode(arm_fw)
    }

    /// Whether this device supports the full portal-style pause window
    /// (`battery_pause_mode` HR318 plus `battery_pause_slot` HR319-320).
    ///
    /// This remains the capability used by the dashboard Timed Discharge
    /// controls. Legacy AC-coupled AC3 units deliberately return false: field
    /// evidence shows HR319/320 can be rejected even though HR318 works.
    pub fn supports_pause_registers(&self, arm_fw: u16) -> bool {
        matches!(
            self.pause_register_support(arm_fw),
            PauseRegisterSupport::ModeAndWindow
        )
    }

    /// Whether an authenticated battery-control operation is confirmed safe
    /// for this exact inverter family and firmware.
    ///
    /// Force actions require both a battery-capable control path and confirmed
    /// schedule-slot writes because authenticated starts always carry a finite
    /// duration. Batteryless devices are excluded, the Gateway included: it
    /// keeps its own copy of the battery settings and doesn't pass writes to
    /// the AIO (issue #428). Native pause modes are separate operation variants
    /// so evidence can diverge per mode later without changing callers or
    /// accidentally broadening support.
    pub fn supports_external_control(
        &self,
        operation: ExternalControlOperation,
        arm_fw: u16,
    ) -> bool {
        if !self.battery_controls_reach_battery() {
            return false;
        }
        match operation {
            ExternalControlOperation::ForceCharge | ExternalControlOperation::ForceDischarge => {
                self.supports_schedule_slots()
                    && !self.is_batteryless()
                    && !matches!(self, Self::Unknown(_))
            }
            ExternalControlOperation::PauseCharge
            | ExternalControlOperation::PauseDischarge
            | ExternalControlOperation::PauseBoth => self.supports_pause_mode(arm_fw),
        }
    }

    pub fn supports_timed_discharge(&self, arm_fw: u16) -> bool {
        self.supports_pause_registers(arm_fw)
    }
}

/// Lowest Gen 3 ARM firmware with the 10-slot schedule: GivTCP reads it when
/// `arm_firmware_version > 302`, as the fork's `has_extended_slots` does.
pub const GEN3_EXTENDED_SLOTS_MIN_ARM_FW: u16 = 303;

/// Lowest AC-coupled ARM firmware GivTCP's users have confirmed takes the
/// pause mode (`AC_PAUSE_MIN_ARM_FW` in GivTCP's `modbus_patches.py`).
pub const AC_PAUSE_MIN_ARM_FW: u16 = 200;
/// The original Gen 1 ARM firmware line, 4xx (eg. D0.450-A0.451, the last
/// one GivEnergy published), whose inverters ignore the battery reserve and
/// discharge to the cutoff (#540). The newer 1xx/2xx line has the fix: the
/// numbering isn't chronological.
const GEN1_ORIGINAL_ARM_FW_CENTURY: u16 = 4;

/// Lowest Gen1 ARM firmware GivTCP pauses (`GEN1_PAUSE_MIN_ARM_FW`): the one
/// that added real-time control. The Gen1 takes the mode alone.
pub const GEN1_PAUSE_MIN_ARM_FW: u16 = 187;

/// Serde default for max slot counts (2 = safe for all models).
fn default_max_slots() -> u8 {
    2
}

// ---------------------------------------------------------------------------
// Structs
// ---------------------------------------------------------------------------

/// Data from one CT clamp meter.
///
/// External CT clamp meters report over the CT bus at Modbus device
/// addresses 0x01-0x08. Three-phase models have no external CT bus
/// for grid flow — instead the inverter's built-in grid CT is published
/// via the IR 1060-1119 block, which the decoder wraps into a synthetic
/// `MeterData` entry using the reserved `address == 0x00`. The frontend
/// (`MetersPage.tsx`) keys off `address == 0x00` to label this as the
/// built-in grid CT and hide per-phase power (which has no signed source),
/// so it is never mistaken for a broken external meter reporting zeros.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MeterData {
    /// Modbus device address. External CT clamps use 0x01-0x08; `0x00` is
    /// reserved for the synthetic built-in grid CT (no external meter).
    pub address: u8,
    /// Phase 1-3 voltage in V.
    pub v_phase_1: f32,
    pub v_phase_2: f32,
    pub v_phase_3: f32,
    /// Phase 1-3 current in A.
    pub i_phase_1: f32,
    pub i_phase_2: f32,
    pub i_phase_3: f32,
    /// Neutral-line current in A (IR 66).
    #[serde(default)]
    pub i_ln: f32,
    /// Total current in A.
    pub i_total: f32,
    /// Phase 1-3 active power in W (signed, positive = import).
    pub p_active_phase_1: i32,
    pub p_active_phase_2: i32,
    pub p_active_phase_3: i32,
    /// Total active power in W (signed).
    pub p_active_total: i32,
    /// Total reactive power in var (signed).
    pub p_reactive_total: i32,
    /// Total apparent power in VA.
    pub p_apparent_total: f32,
    /// Signed power factor (-1.0000 to 1.0000).
    pub pf_total: f32,
    /// Frequency in Hz.
    pub frequency: f32,
    /// Cumulative import energy in kWh.
    pub e_import_active_kwh: f32,
    /// Cumulative export energy in kWh.
    pub e_export_active_kwh: f32,
}

/// A single battery module within the battery assembly.
///
/// For LV batteries each physical battery is a "module". For HV stacks
/// (All-in-One, HV Gen3) a module is a BMU within the BCU stack.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default)]
pub struct BatteryModule {
    /// Module index (0-based).
    pub index: usize,
    /// State of charge (%).
    pub soc: u8,
    /// Temperature (deg C) — max cell temperature from BMS.
    pub temperature: f32,
    /// Voltage (V) — total pack voltage.
    pub voltage: f32,
    /// Current (A) — pack current (not available on LV BMS; 0.0).
    pub current: f32,
    /// Battery serial number (from BMS input registers IR 110-114).
    #[serde(default)]
    pub serial: String,
    /// Number of charge cycles.
    #[serde(default)]
    pub num_cycles: u16,
    /// Number of cells in this module.
    #[serde(default)]
    pub num_cells: u16,
    /// Individual cell voltages in V (from BMS IR 60-75, up to 16 cells).
    #[serde(default)]
    pub cell_voltages: Vec<f32>,
    /// Cell group temperatures in °C (from BMS IR 76-79, up to 4 groups).
    #[serde(default)]
    pub cell_temperatures: Vec<f32>,
    /// BMS firmware version (raw register value).
    #[serde(default)]
    pub bms_firmware: u16,
    /// Calibrated total capacity in Ah (IR 84-85, uint32 0.01 Ah).
    #[serde(default)]
    pub capacity_ah: f32,
    /// Design / nameplate capacity in Ah (IR 86-87, uint32 0.01 Ah).
    #[serde(default)]
    pub design_capacity_ah: f32,
    /// Secondary design capacity in Ah (IR 101-102, uint32 0.01 Ah).
    /// Can indicate calibration drift vs `design_capacity_ah`. Both
    /// reference libraries decode this; GivTCP reads it for display.
    #[serde(default)]
    pub design_capacity_2_ah: f32,
    /// Remaining / available capacity in Ah (IR 88-89, uint32 0.01 Ah).
    #[serde(default)]
    pub remaining_capacity_ah: f32,
    /// Raw LV BMS status/warning registers IR 90-94.
    #[serde(default)]
    pub bms_status_registers: Vec<u16>,
    /// Raw LV BMS status bytes status_1..status_7 split from IR 90-93.
    #[serde(default)]
    pub bms_status: Vec<u8>,
    /// Raw LV BMS warning bytes warning_1..warning_2 split from IR 94.
    #[serde(default)]
    pub bms_warnings: Vec<u8>,
    /// Lifetime energy charged into this battery in kWh (IR 106, deci-kWh,
    /// "Battery charge energy total" in the v4.1.6 register doc).
    #[serde(default)]
    pub charge_energy_total_kwh: f32,
    /// Lifetime energy discharged from this battery in kWh (IR 105, deci-kWh).
    #[serde(default)]
    pub discharge_energy_total_kwh: f32,
}

impl InverterSnapshot {
    /// [`DeviceType::ignores_minimum_soc`] for this snapshot's model and
    /// ARM firmware. A firmware string that doesn't parse never does.
    pub fn firmware_ignores_minimum_soc(&self) -> bool {
        self.firmware_version
            .parse::<u16>()
            .is_ok_and(|arm_fw| self.device_type.ignores_minimum_soc(arm_fw))
    }

    /// The reserve the battery actually stops discharging at, for the
    /// forecasts, the Planner and the battery runtime (issue #541). Where the
    /// firmware ignores Minimum SOC (`ignores_minimum_soc`, #540) that is the
    /// cutoff as read, either
    /// side of Minimum SOC; with the cutoff unknown, and on every other
    /// model, it is Minimum SOC. A cutoff under 4 is also left out: nothing
    /// sets one (HEM and GivTCP floor it at 4), so it is a misread or another
    /// app's value, and Minimum SOC is the cautious side. This doesn't guard
    /// against a zeroed frame: the decoder clamps HR 110 to 4–100, so one
    /// reads 4% either way, the same as Minimum SOC alone always has.
    pub fn effective_reserve_soc(&self) -> u8 {
        self.battery_cutoff
            .filter(|_| self.reserve_is_battery_cutoff())
            .unwrap_or(self.battery_reserve)
    }

    /// Where an export stops (issue #541): Minimum SOC, or where the firmware
    /// ignores it, Minimum SOC or the Battery Cutoff, whichever is higher.
    /// There HEM ends exports itself at this level, since the inverter alone
    /// would run on to the cutoff.
    pub fn export_stop_reserve(&self) -> u8 {
        self.battery_reserve.max(self.effective_reserve_soc())
    }

    /// Whether [`Self::effective_reserve_soc`] is the Battery Cutoff rather
    /// than Minimum SOC, so text about it can call it that (issue #541).
    pub fn reserve_is_battery_cutoff(&self) -> bool {
        self.ignores_minimum_soc && self.battery_cutoff.is_some_and(|cutoff| cutoff >= 4)
    }

    /// Keep only the slots this model uses (issue #519): every slot past
    /// [`DeviceType::shown_slots`] is cleared and the counts the frontend
    /// adapts to are set. HEM still reads every slot register; nothing that
    /// reads the snapshot (forecast, runtime, labels, automations, the
    /// Control page) sees a register the inverter doesn't schedule from.
    /// Runs after decoding and again once the poll has settled the model's
    /// identity, so it follows the model HEM settled on.
    pub fn publish_used_slots(&mut self) {
        self.publish_used_slots_for(self.device_type);
    }

    /// [`Self::publish_used_slots`] on `device_type`'s layout: the decoder
    /// publishes on the model the poll settled on, which this frame's HR 0
    /// and HR 21 may misread.
    pub fn publish_used_slots_for(&mut self, device_type: DeviceType) {
        let (charge, discharge) = device_type.shown_slots(self.parallel_aio_online);
        self.max_charge_slots = charge;
        self.max_discharge_slots = discharge;
        for slot in self.charge_slots.iter_mut().skip(charge as usize) {
            *slot = ScheduleSlot::default();
        }
        for slot in self.discharge_slots.iter_mut().skip(discharge as usize) {
            *slot = ScheduleSlot::default();
        }
    }

    /// Whether discharge is paused now, by any mechanism: the reserve
    /// fallback (`EcoPaused`), HEM's shared native pause, or the user's/remote
    /// HR 318 pause window. Callers that mean "paused" should use this rather
    /// than comparing [`BatteryMode`], which cannot see HR 318 (issue #529).
    pub fn discharge_paused_at(&self, minute_of_day: u16) -> bool {
        // The charge cap's owner pauses charging, not discharge. A reserve
        // owner (`load_limiter`, `temperature_limiter`, `dispatch_hold`) is
        // stamped as the source with no native owner, and its registers
        // decode as Eco, so the source is what says it is paused.
        self.discharge_paused_by_owner()
            || crate::inverter::state_machines::hr318_blocks_discharge(self, minute_of_day)
    }

    /// The part of [`Self::discharge_paused_at`] that needs no clock: the
    /// reserve sentinel, a native discharge owner, or a reserve-path owner.
    pub fn discharge_paused_by_owner(&self) -> bool {
        self.battery_mode == BatteryMode::EcoPaused
            || self
                .native_pause_owners
                .iter()
                .any(|owner| owner != "charge_cap")
            || matches!(
                self.discharge_pause_source.as_deref(),
                Some("load_limiter" | "temperature_limiter" | "dispatch_hold")
            )
    }
}

/// A single charge or discharge schedule slot.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ScheduleSlot {
    /// Whether the slot is active (start_time >= 60).
    pub enabled: bool,
    /// Start hour (0-23).
    pub start_hour: u8,
    /// Start minute (0-59).
    pub start_minute: u8,
    /// End hour (0-23).
    pub end_hour: u8,
    /// End minute (0-59).
    pub end_minute: u8,
    /// Target SOC (from separate register, min 4 to protect battery).
    #[serde(default = "default_target_soc")]
    pub target_soc: u8,
}

impl ScheduleSlot {
    /// Whether this slot contains an enabled, non-empty discharge window.
    ///
    /// A slot may retain zeroed or stale time registers while its enable flag
    /// is set. Such a slot must not count as a safety constraint for Timed
    /// Export: HR59 may only be armed when at least one real window exists.
    ///
    /// A zero-length window (start == end, including non-zero times such as
    /// 16:00–16:00) is not configured — same parity as the window math and
    /// the TS `isSlotConfigured` helper (CODE_REVIEW.md finding 5).
    pub fn is_configured(&self) -> bool {
        self.enabled && (self.start_hour != self.end_hour || self.start_minute != self.end_minute)
    }
}

fn default_target_soc() -> u8 {
    4
}

fn default_soc_reserve() -> u8 {
    4
}

/// Default battery power mode for an uninitialised snapshot. Eco (1) is
/// the safe default — "export" (0) could drain the battery to grid if a
/// control path runs against a never-decoded snapshot.
fn default_eco_mode() -> u8 {
    1
}

fn default_grid_online() -> bool {
    true
}

fn default_grid_loss() -> bool {
    false
}

fn default_inverter_trip() -> bool {
    false
}

fn default_battery_over_temp() -> bool {
    false
}

impl Default for ScheduleSlot {
    fn default() -> Self {
        Self {
            enabled: false,
            start_hour: 0,
            start_minute: 0,
            end_hour: 0,
            end_minute: 0,
            target_soc: 4,
        }
    }
}

/// Where a surfaced solar array's power reading comes from (issue #110).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SolarArraySource {
    /// PV1 DC string on a hybrid / DC-coupled inverter (IR 18).
    #[default]
    Pv1,
    /// PV2 DC string (IR 20).
    Pv2,
    /// External CT clamp at device address 1-8 (AC-coupled / separate
    /// inverter). `meter_address` carries the address.
    Meter,
}

/// One solar array surfaced for "% of max" display (issue #110).
///
/// Built each poll from the user's configured arrays:
/// - DC strings PV1/PV2 when the user has entered a rated kWp
///   (`settings.pv1_rated_kw` / `pv2_rated_kw`). Power comes from the
///   inverter's IR registers; today's energy from the per-string counters.
/// - External CT meters the user has labelled as solar
///   (`settings.solar_arrays`), typical for AC-coupled systems whose
///   panels feed a separate inverter measured by a GivEnergy CT clamp.
///   Power is the meter's total active power (unsigned); today's energy is
///   unknown (CT meters only expose cumulative totals), so it stays `None`.
///
/// Empty when no rated capacities are configured, so a default install is
/// unaffected until the user opts in via Settings.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, Default)]
pub struct SolarArraySummary {
    /// Where this array's power reading comes from.
    pub source: SolarArraySource,
    /// Display name (e.g. "East roof"). Empty → the UI falls back to a
    /// label derived from `source` (PV1 / PV2 / the meter address).
    #[serde(default)]
    pub name: String,
    /// Live AC power output in watts (unsigned).
    pub power_w: u32,
    /// Rated peak capacity in kW (kWp). 0 = not configured (the UI hides
    /// the % and shows power only).
    #[serde(default)]
    pub rated_kw: f64,
    /// Energy produced today in kWh, when known. DC strings carry this
    /// directly; meter-backed arrays leave it `None`.
    #[serde(default)]
    pub today_kwh: Option<f64>,
    /// CT meter device address for `Meter`-source arrays (1-8). `None` for
    /// DC strings. Lets the UI cross-link to the Meters page.
    #[serde(default)]
    pub meter_address: Option<u8>,
}

/// Complete snapshot of inverter state.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct InverterSnapshot {
    /// Unix timestamp of this reading.
    pub timestamp: i64,

    // -- Power (watts) --
    pub solar_power: i32,
    pub pv1_power: i32,
    pub pv2_power: i32,
    pub battery_power: i32,
    pub grid_power: i32,
    pub home_power: i32,
    /// Instantaneous Emergency Power Supply (EPS) output power in watts
    /// (IR(31) `p_backup`).
    ///
    /// Single-phase/AC-coupled families source this from IR(31). Models using
    /// the 1000-range layout source it from the sum of IR(1187-1192)
    /// (`p_eps_ac1..3`); Hybrid HV Gen3 is physically single-phase, so only
    /// the first phase is normally populated.
    ///
    /// The reference library (`givenergy-modbus` `p_backup`, max=50000) and
    /// GivTCP (`p_eps_backup`) both treat the register as uint16, so we
    /// also store it as a non-negative value: 0 when EPS is idle or
    /// grid-connected, >0 when feeding the backup loads during an outage.
    /// Sanitized against the model's rated AC output; values exceeding the
    /// int16 saturation fingerprint (≥32767) are treated as dongle
    /// corruption and replaced with the previous reading.
    #[serde(default)]
    pub eps_power_w: u32,
    /// The inverter's AC-side power in watts (IR(24) `p_inverter_out`,
    /// GivTCP `Invertor_Power`): + = feeding AC out, − = drawing from AC.
    /// `battery_power` is the DC side, so the two differ by conversion loss.
    /// `None` on models without the IR 0-59 bank (Gateway, three-phase).
    #[serde(default)]
    pub inverter_output_power: Option<i32>,

    // -- PV details --
    pub pv1_voltage: f32,
    pub pv2_voltage: f32,
    pub pv1_current: f32,
    pub pv2_current: f32,

    // -- Battery details --
    pub soc: u8,
    pub battery_voltage: f32,
    pub battery_current: f32,
    pub battery_temperature: f32,
    pub battery_state: BatteryState,
    pub battery_capacity_kwh: f32,
    pub battery_modules: Vec<BatteryModule>,

    // -- Grid details --
    pub grid_voltage: f32,
    pub grid_frequency: f32,
    /// True when the inverter reports a live grid AC reference.
    ///
    /// Kept separate from the sanitized voltage/frequency values so a genuine
    /// power cut is not hidden by corruption filtering that carries previous
    /// readings forward.
    #[serde(default = "default_grid_online")]
    pub grid_online: bool,
    /// True when grid power is lost: `system_mode` (IR(49), or three-phase
    /// IR(1075)) reports OFF_GRID while the AC reference is absent.
    #[serde(default = "default_grid_loss")]
    pub grid_loss: bool,
    /// True when the inverter reports itself in a fault/trip state
    /// (IR(0), or three-phase IR(1076), `status` == FAULT).
    #[serde(default = "default_inverter_trip")]
    pub inverter_trip: bool,
    /// True when the inverter reports battery over-temperature
    /// (IR(57) warning code, or three-phase IR(1307) bit 6).
    #[serde(default = "default_battery_over_temp")]
    pub battery_over_temp: bool,

    // -- Inverter --
    pub inverter_temperature: f32,
    /// Inverter wall-clock time read directly from HR(35-40), formatted as
    /// `YYYY-MM-DD HH:MM:SS` without applying any timezone conversion.
    #[serde(default)]
    pub inverter_time: String,

    // -- Energy totals (kWh) --
    pub today_solar_kwh: f32,
    /// PV1 today (issue #108). Sourced from IR(17) on single-phase /
    /// IR(1366-1367) on three-phase. 0 on gateway models (no per-string
    /// register). `#[serde(default)]` so old persisted snapshots and
    /// fixtures decode without panicking.
    #[serde(default)]
    pub today_pv1_kwh: f32,
    /// PV2 today (issue #108). Sourced from IR(19) on single-phase /
    /// IR(1370-1371) on three-phase. 0 on gateway models (no per-string
    /// register) and on single-phase units without a PV2 string.
    #[serde(default)]
    pub today_pv2_kwh: f32,
    pub today_import_kwh: f32,
    pub today_export_kwh: f32,
    pub today_charge_kwh: f32,
    pub today_discharge_kwh: f32,
    /// Derived balance (solar + import - export - ac_charge). NOT a true
    /// cumulative counter — can legitimately decrease when the battery
    /// continues AC-charging from the grid after solar stops. Prefer
    /// [`home_energy_today_kwh`] for user-facing consumption.
    pub today_consumption_kwh: f32,
    /// Cumulative home energy consumption today (kWh), integrated from
    /// [`home_power`] by the sanitizer. Always monotonic during the day;
    /// resets to 0 on midnight rollover or a long poll gap.
    pub home_energy_today_kwh: f32,
    /// Lifetime total import from grid (kWh).
    /// Single-phase: IR(32-33) e_grid_in_total (uint32 /10 kWh)
    /// Three-phase:  IR(1382-1383) e_import_total (uint32 /10 kWh)
    pub total_import_kwh: f32,
    /// Lifetime total export to grid (kWh).
    /// Single-phase: IR(21-22) e_grid_out_total (uint32 /10 kWh)
    /// Three-phase:  IR(1386-1387) e_export_total (uint32 /10 kWh)
    pub total_export_kwh: f32,
    /// Lifetime total solar generation (kWh).
    /// Single-phase: IR(11-12) e_pv_total (uint32 /10 kWh)
    /// Three-phase:  IR(1374-1375) e_pv_total (uint32 /10 kWh)
    pub total_solar_kwh: f32,
    /// Lifetime total battery charge energy (kWh).
    /// Single-phase: IR(181) e_battery_charge_total_alt1 (deci)
    /// Three-phase:  IR(1394-1395) e_battery_charge_total (uint32 /10 kWh)
    pub total_charge_kwh: f32,
    /// Lifetime total battery discharge energy (kWh).
    /// Single-phase: IR(180) e_battery_discharge_total_alt1 (deci)
    /// Three-phase:  IR(1390-1391) e_battery_discharge_total (uint32 /10 kWh)
    pub total_discharge_kwh: f32,
    /// Lifetime total battery throughput energy (kWh).
    /// Single-phase: IR(6-7) e_battery_throughput (uint32 /10 kWh)
    /// Three-phase:  Sum of charge + discharge totals (IR 1390-1395)
    pub total_throughput_kwh: f32,
    /// Cumulative inverter operating hours — IR(47-48) work_time_total
    /// (uint32). Reference libraries cap this at 876 000 hours (100
    /// years) to reject uint32 rollovers and obvious corruption; values
    /// above that ceiling are treated as garbage by the sanitizer.
    ///
    /// Drives the "Inverter: 3y 4m old" display on the Inverter page.
    /// 0 when the inverter hasn't reported a value yet or when the
    /// device family doesn't expose the register (e.g. some gateway
    /// firmware variants).
    #[serde(default)]
    pub operating_hours: u32,
    /// AC charge from grid today (kWh). IR(35) — NOT house consumption.
    /// Used in the consumption formula: solar + import - export - ac_charge.
    pub today_ac_charge_kwh: f32,

    // -- Configuration --
    pub battery_mode: BatteryMode,
    pub device_type: DeviceType,
    /// Raw 4-char hex device type code from HR(0) (e.g. "2001", "3001").
    pub device_type_code: String,
    /// Human-readable device type name for the frontend.
    #[serde(default)]
    pub device_type_display: String,
    /// Battery SOC reserve (HR 110 / HR 1109), clamped to min 4 to protect battery.
    #[serde(default = "default_soc_reserve")]
    pub battery_reserve: u8,
    pub charge_rate: u8,
    pub discharge_rate: u8,
    /// Inverter max output active power rate (0-100%).
    pub active_power_rate: u8,
    /// Max battery charge/discharge power in watts (per inverter model).
    pub max_battery_power_w: u32,
    /// Max AC output power in watts (per device model).
    #[serde(default)]
    pub max_ac_power_w: u32,
    /// Export power limit in watts (0 = unlimited / not configured).
    ///
    /// Single-phase / AC-coupled models: read from HR(26) `grid_port_max_power_output`
    /// (raw uint16 W). Three-phase models: HR(1102) in W, while HR(1103) enables it
    /// (0 when it doesn't). EMS/Gateway plant-level: HR(2071) (raw W). The field
    /// stores whichever source was decoded for the current device type.
    #[serde(default)]
    pub export_limit_w: u32,
    /// Charge target SOC (HR 116 / HR 1111), clamped to min 4 to protect battery.
    #[serde(default = "default_soc_reserve")]
    pub target_soc: u8,
    /// Raw battery power mode register (HR 27): 0 = export, 1 = self-consumption (eco).
    /// Stored alongside the derived `BatteryMode` enum so the stop-charge
    /// path can restore the exact pre-force-charge mode (0 or 1) instead
    /// of always defaulting to eco.
    #[serde(default = "default_eco_mode")]
    pub battery_power_mode: u8,
    pub enable_charge: bool,
    pub enable_charge_target: bool,
    pub enable_discharge: bool,
    /// Set to true when the auto-winter state machine has activated winter
    /// mode (distinct from `enable_charge_target` which any write can set).
    #[serde(default)]
    pub auto_winter_active: bool,
    /// Charge cap (issue #426): on, and this inverter can run it.
    #[serde(default)]
    pub charge_cap_enabled: bool,
    /// The SOC the charge cap stops charging at.
    #[serde(default)]
    pub charge_cap_soc: u8,
    /// What the charge cap is doing (`ChargeCapState::api_name`).
    #[serde(default)]
    pub charge_cap_state: String,
    /// Unified user-facing charging mode.
    #[serde(default)]
    pub charging_mode: crate::settings::ChargingMode,
    /// Whether Adaptive Charge currently owns the charge-limit setting.
    #[serde(default)]
    pub adaptive_charge_enabled: bool,
    /// Runtime Adaptive Charge state name.
    #[serde(default)]
    pub adaptive_charge_state: String,
    /// Active Adaptive Charge period (1-based), if any.
    #[serde(default)]
    pub adaptive_charge_period: Option<u8>,
    /// Desired normalized charge-rate percentage, if the controller has one.
    #[serde(default)]
    pub adaptive_charge_desired_rate_percent: Option<u8>,
    /// True when the Cosy tariff timer is actively force-charging the battery.
    #[serde(default)]
    pub cosy_active: bool,
    /// True when Cosy tariff mode is enabled in settings (may be between slots).
    #[serde(default)]
    pub cosy_enabled: bool,
    /// Why Cosy is not running this poll: the code of the owner holding the
    /// inverter (`"pause"`, `"dispatch_hold"`, `"force"`, `"calibration"`,
    /// `"safety"`); empty when nothing is stopping it.
    #[serde(default)]
    pub cosy_blocked_by: String,
    /// True when Cosy is blocked while one of its slots is running or about
    /// to start, so a charge the user is relying on is not being set. Drives
    /// the app-wide banner; `cosy_blocked_by` says why.
    #[serde(default)]
    pub cosy_slot_at_risk: bool,
    /// Why Agile did not act on a charge or discharge it wanted this poll: the
    /// code of the owner that outranks it (`"timed_export"`, `"manual_mode"`,
    /// `"pause"`, `"dispatch_hold"`, `"force"`, `"calibration"`, `"safety"`);
    /// empty when nothing held it back.
    #[serde(default)]
    pub agile_blocked_by: String,
    /// True when the Agile Octopus state machine is actively force-charging or
    /// force-discharging the battery.
    pub agile_active: bool,
    /// Current Agile Octopus state: "idle", "charging", or "discharging".
    #[serde(default)]
    pub agile_state: String,
    /// True when Agile Octopus mode is enabled in settings (may be between
    /// price thresholds). Derived from `agile_scope != Off`.
    #[serde(default)]
    pub agile_enabled: bool,
    /// Active Agile Octopus scope (Off / Full / ChargeOnly / DischargeOnly).
    /// Serialised as `"off" | "full" | "charge_only" | "discharge_only"`
    /// to match the settings JSON wire shape. Defaults to Off so older
    /// clients that don't read this field still work.
    #[serde(default)]
    pub agile_scope: crate::settings::AgileScope,
    /// True when the Forecast plan's nightly auto-refresh is enabled: the
    /// backend re-sizes charge slot 1 from the live SOC shortly before each
    /// cheap period. Stamped into every snapshot so the Control page can
    /// show the slot-1 ownership banner without an extra settings fetch;
    /// the Forecast page reads the same flag from `/api/settings` for its
    /// plan note. The two can diverge by at most one poll cycle after a
    /// settings save — harmless for a hint banner.
    #[serde(default)]
    pub forecast_plan_auto_refresh: bool,
    /// When HEM puts the battery charge limit back (unix seconds), while a
    /// spread charge holds it down (issue #508). Stamped by the poll loop.
    #[serde(default)]
    pub plan_charge_limit_back_at: Option<i64>,
    /// True when the Forecast plan's auto-apply trigger is enabled: the
    /// backend applies the plan `lead_minutes` before each cheap window
    /// and notifies the user. Stamped by the poll loop from settings.
    #[serde(default)]
    pub forecast_plan_auto_apply_enabled: bool,
    /// Battery calibration stage (0=off, 5=balance). Only meaningful for legacy Gen1/Gen2/Polar devices.
    #[serde(default)]
    pub battery_calibration_stage: u8,
    /// True when the load discharge limiter is actively pausing discharge.
    #[serde(default)]
    pub load_limiter_active: bool,
    /// True when inverter-temperature protection is actively pausing discharge.
    #[serde(default)]
    pub temperature_limiter_active: bool,
    /// True while the battery is held for an Intelligent Octopus Go smart
    /// charge (issue #394).
    #[serde(default)]
    pub dispatch_hold_active: bool,
    /// True while a smart charge is running but the hold isn't pausing,
    /// because a charge slot is charging the battery.
    #[serde(default)]
    pub dispatch_hold_charge_slot: bool,
    /// True while HEM is topping the battery up during an Intelligent
    /// Octopus Go smart charge (issue #434).
    #[serde(default)]
    pub dispatch_charge_active: bool,
    /// Set while a dongle factory reset is flagged and neither restored nor
    /// dismissed (issue #397): when it was confirmed and when the schedule
    /// to restore was taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_reset: Option<crate::inverter::schedule_reset::ScheduleResetInfo>,
    /// The second, read-only inverter folded into the house figures, when a
    /// second HEM is configured (issue #456). `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_unit: Option<crate::inverter::second_unit::SecondUnitInfo>,
    /// Whether the inverter's built-in battery calibration (HR 29) is offered:
    /// single-phase LV models, whatever the BMS firmware (issue #477).
    #[serde(default)]
    pub supports_battery_calibration: bool,
    /// Battery Cutoff (HR 114) as read: the SOC the inverter stops
    /// discharging at. Kept as read, 0-3 included (another app may set them);
    /// `None` when not read or on a model without it (three-phase, the
    /// Gateway, batteryless models). Issue #540.
    #[serde(default)]
    pub battery_cutoff: Option<u8>,
    /// Whether the firmware ignores Minimum SOC and stops discharging only at
    /// the Battery Cutoff (a Gen 1 on 4xx firmware, see
    /// [`DeviceType::ignores_minimum_soc`]), so the forecasts and HEM's
    /// exports treat the cutoff as the floor (#541).
    #[serde(default)]
    pub ignores_minimum_soc: bool,
    /// Whether the Control page offers the Battery Cutoff (#542): every
    /// single-phase model with a battery ([`DeviceType::reads_battery_cutoff`]),
    /// once the model is confirmed.
    #[serde(default)]
    pub supports_battery_cutoff: bool,
    pub inverter_serial: String,
    /// ARM firmware version (HR(21)). For 0x20xx hybrids the century
    /// (`arm_fw / 100`) determines generation: 3 → Gen3, 8/9 → Gen2,
    /// anything else → Gen1.
    pub firmware_version: String,
    /// DSP firmware version (HR(19)). Shown for diagnostic purposes alongside
    /// the ARM firmware — the two chips run independently and mismatched
    /// versions can indicate a partial firmware update.
    #[serde(default)]
    pub dsp_firmware_version: String,
    /// DC-side DSP firmware version (three-phase only, IR(1326)).
    #[serde(default)]
    pub dc_dsp_firmware_version: String,

    // -- Schedules --
    /// Charge slots 0-9 (10 slots for Gen3 extended; slots 3-9 unused on Gen1/2).
    pub charge_slots: [ScheduleSlot; 10],
    /// Discharge slots 0-9 (10 slots for Gen3 extended; slots 2-9 unused on Gen1/2).
    pub discharge_slots: [ScheduleSlot; 10],
    /// Maximum number of charge slots this device supports (frontend hint).
    #[serde(default = "default_max_slots")]
    pub max_charge_slots: u8,
    /// Maximum number of discharge slots this device supports (frontend hint).
    #[serde(default = "default_max_slots")]
    pub max_discharge_slots: u8,

    // -- AC-coupled / extended config (from HR 300-359) --
    /// Export priority (0=battery, 1=grid, 2=load) — HR 311.
    #[serde(default)]
    pub ac_export_priority: u8,
    /// Emergency Power Supply enabled — HR 317 or three-phase/HV HR 1105.
    #[serde(default)]
    pub ac_eps_enabled: bool,
    /// Battery pause mode (0=disabled) — HR 318.
    #[serde(default)]
    pub battery_pause_mode: u8,
    /// Battery pause time slot — HR 319-320.
    #[serde(default)]
    pub battery_pause_slot: ScheduleSlot,
    /// Exact raw HR318 value from the latest complete pause-register read.
    /// Kept separately from the UI-normalized u8 field for safe restoration.
    #[serde(default)]
    pub battery_pause_mode_raw: Option<u16>,
    /// Exact raw HR319 value from the latest complete pause-register read.
    #[serde(default)]
    pub battery_pause_slot_start_raw: Option<u16>,
    /// Exact raw HR320 value from the latest complete pause-register read.
    #[serde(default)]
    pub battery_pause_slot_end_raw: Option<u16>,
    /// Snapshot timestamp at which HR318-320 were read together.
    #[serde(default)]
    pub battery_pause_registers_observed_at: Option<i64>,
    /// The out-of-band HR 318 read has failed repeatedly and the poll loop
    /// has backed off (issue #433, the Gen1's old 4xx firmware): the pause
    /// can't be read back, so the charge cap can't start.
    #[serde(default)]
    pub battery_pause_read_failing: bool,
    /// This model takes HR 318 but ignores or rejects the HR 319/320 window
    /// ([`PauseRegisterSupport::ModeOnly`]), so an armed mode blocks all day.
    /// Stamped by the poll for the frontend's shared pause helper (issue #529).
    #[serde(default)]
    pub battery_pause_mode_only: bool,
    /// HEM features holding the shared native pause (issue #529). Empty when
    /// none. Values: `charge_cap`, `load_limiter`, `temperature_limiter`,
    /// `dispatch_hold`, `native_pause`.
    #[serde(default)]
    pub native_pause_owners: Vec<String>,
    /// The pause set on the inverter and why, for the UI and the runtime card
    /// (issue #529): an owner name, `reserve`, `timed_discharge`,
    /// `charge_pause` or `native_pause`. `None` when nothing is set. An armed
    /// Timed Discharge reads `timed_discharge` all day, outside its pause
    /// window too; whether discharge is held right now is the status's
    /// `discharge_pause.active`.
    #[serde(default)]
    pub discharge_pause_source: Option<String>,
    /// The dashboard Pause is saved and wanted (issue #529, phase 3), whether
    /// or not the native record holds it yet: it waits behind the external
    /// pause or a reserve-path owner. The page offers Resume either way.
    #[serde(default)]
    pub manual_pause_requested: bool,
    /// Exact raw HR242 (charge slot 1's own target SOC) from the latest read
    /// of the HR240-299 block, kept whether or not slot 1 is enabled. On
    /// 10-slot inverters the firmware stops charging at the lower of the
    /// global target and this value, so Force Charge must set and restore it.
    /// `None` on models that do not poll the block or when it was not read.
    #[serde(default)]
    pub raw_charge_slot_1_target_soc: Option<u16>,

    // -- External CT configuration (single-phase only) --
    /// Whether the external CT ammeter is enabled — HR(7).
    #[serde(default)]
    pub enable_ammeter: bool,
    /// Whether the CT clamp is installed reversed — HR(42).
    #[serde(default)]
    pub enable_reversed_ct_clamp: bool,
    /// Installed external meter type — HR(47).
    #[serde(default)]
    pub meter_type: u8,

    // -- External CT meters --
    /// Detected external clamp meters (device addresses 0x01-0x08).
    #[serde(default)]
    pub meters: Vec<MeterData>,

    // -- Gateway-specific (unpopulated on every other device) --
    //
    // The GivEnergy Gateway (DTC 0x70xx) aggregates telemetry from its child
    // All-in-One unit(s) in a dedicated Input Register bank (IR 1600–1859).
    // These fields are populated only for `DeviceType::Gateway`; all default
    // to empty/zero otherwise. See `gateway-design/gateway-register-reference.md`.
    /// Number of AIOs configured in the stack (1–3) — IR(1700).
    #[serde(default)]
    pub parallel_aio_count: u8,
    /// Number of AIOs currently online — IR(1701).
    #[serde(default)]
    pub parallel_aio_online: u8,
    /// Per-AIO state of charge % — IR(1801-1803). 0 if the slot is absent.
    #[serde(default)]
    pub per_aio_soc: [u16; 3],
    /// Per-AIO inverter power (W, HEM sign: + = discharging/out, − = charging).
    /// IR(1816-1818), negated on decode from the inverted GE wire convention
    /// (raw + = charging) to match HEM's + = discharge. 0 if the slot is absent.
    #[serde(default)]
    pub per_aio_power: [i32; 3],
    /// Per-AIO battery charge energy today (kWh) — IR(1705/1708/1711).
    #[serde(default)]
    pub per_aio_charge_today_kwh: [f32; 3],
    /// Per-AIO battery discharge energy today (kWh) — IR(1750/1753/1756).
    #[serde(default)]
    pub per_aio_discharge_today_kwh: [f32; 3],
    /// Per-AIO serial number (Latin-1) — IR(1841/1846/1851).
    #[serde(default)]
    pub per_aio_serial: [String; 3],
    /// Gateway firmware version string (e.g. "GA000009") — IR(1600-1603).
    #[serde(default)]
    pub gateway_software_version: String,
    /// Gateway work mode enum (2 = On Grid) — IR(1604).
    #[serde(default)]
    pub gateway_work_mode: u16,
    /// Decoded gateway fault names from the 32-bit bitmask — IR(1622-1623).
    #[serde(default)]
    pub gateway_fault_codes: Vec<String>,
    /// Serial of the primary (master) AIO — IR(1627-1631).
    #[serde(default)]
    pub first_inverter_serial: String,

    // -- Three-phase high config (HR 1000-1079) --
    /// HR 1078, three-phase only: an SOC percentage, not a power limit.
    /// GivEnergy's register description is 负载优先截止SOC设置 ("load-first
    /// cutoff SOC"), givenergy-modbus calls it the app's "Battery Reserve %"
    /// and GivTCP writes its Battery Cutoff here (hence the name, which
    /// matches GivTCP's `Battery_Power_Cutoff`). Whether it is the on-grid
    /// floor or the EPS cutoff awaits a capture (#542), so HEM only reads it.
    /// Distinct from `battery_reserve` (HR 1109). `None` on models that don't
    /// read the 1000-range block, and when a corrupt read (over 100) leaves
    /// no good value to fall back on (#555).
    #[serde(default)]
    pub battery_power_cutoff: Option<u8>,
    /// Battery maintenance mode (HR 1124, three-phase only).
    /// 0=off, 1=discharge, 2=charge, 3=standby (per givenergy-modbus
    /// BatteryMaintenance enum). 0 on non-3ph models.
    #[serde(default)]
    pub battery_maintenance_mode: u8,

    // -- Solar arrays (issue #110: "% of max" display) --
    /// Configured solar arrays with rated capacity, for the per-array
    /// "% of max" display. Combines DC strings (PV1/PV2, when a rated kWp
    /// is configured) and external CT meters the user has labelled as
    /// solar (AC-coupled / separate inverters). Empty until the user opts
    /// in via Settings. See [`SolarArraySummary`].
    #[serde(default)]
    pub solar_arrays: Vec<SolarArraySummary>,

    /// PV1 output as a percentage of its rated peak capacity (kWp).
    /// Computed each poll from `pv1_power / (pv1_rated_kw * 1000) * 100`
    /// when `pv1_rated_kw > 0`; otherwise `None`. Stored in history so
    /// the History → Solar page can chart PV1 % over time. See issue #110.
    #[serde(default)]
    pub pv1_pct: Option<f64>,

    /// PV2 output as a percentage of its rated peak capacity (kWp).
    /// See `pv1_pct`. See issue #110.
    #[serde(default)]
    pub pv2_pct: Option<f64>,
}

impl InverterSnapshot {
    /// Construct a snapshot that is safe to use before the first complete
    /// inverter read. Eco mode, an enabled-safe raw mode bit, and the 4% SOC
    /// floors avoid treating missing registers as permission to export or
    /// discharge a battery.
    pub(crate) fn safe_default() -> Self {
        Self {
            timestamp: 0,
            solar_power: 0,
            pv1_power: 0,
            pv2_power: 0,
            battery_power: 0,
            grid_power: 0,
            home_power: 0,
            eps_power_w: 0,
            inverter_output_power: None,
            pv1_voltage: 0.0,
            pv2_voltage: 0.0,
            pv1_current: 0.0,
            pv2_current: 0.0,
            soc: 0,
            battery_voltage: 0.0,
            battery_current: 0.0,
            battery_temperature: 0.0,
            battery_state: BatteryState::Idle,
            battery_capacity_kwh: 0.0,
            battery_modules: Vec::new(),
            grid_voltage: 0.0,
            grid_frequency: 0.0,
            grid_online: default_grid_online(),
            grid_loss: default_grid_loss(),
            inverter_trip: default_inverter_trip(),
            battery_over_temp: default_battery_over_temp(),
            inverter_temperature: 0.0,
            inverter_time: String::new(),
            today_solar_kwh: 0.0,
            today_pv1_kwh: 0.0,
            today_pv2_kwh: 0.0,
            today_import_kwh: 0.0,
            today_export_kwh: 0.0,
            today_charge_kwh: 0.0,
            today_discharge_kwh: 0.0,
            today_consumption_kwh: 0.0,
            home_energy_today_kwh: 0.0,
            total_import_kwh: 0.0,
            total_export_kwh: 0.0,
            total_solar_kwh: 0.0,
            total_charge_kwh: 0.0,
            total_discharge_kwh: 0.0,
            total_throughput_kwh: 0.0,
            operating_hours: 0,
            today_ac_charge_kwh: 0.0,
            battery_mode: BatteryMode::Eco,
            device_type: DeviceType::Unknown(0),
            device_type_code: String::new(),
            device_type_display: String::new(),
            battery_reserve: default_soc_reserve(),
            charge_rate: 0,
            discharge_rate: 0,
            active_power_rate: 0,
            max_battery_power_w: 0,
            max_ac_power_w: 0,
            export_limit_w: 0,
            target_soc: default_target_soc(),
            battery_power_mode: default_eco_mode(),
            enable_charge: false,
            enable_charge_target: false,
            enable_discharge: false,
            auto_winter_active: false,
            charge_cap_enabled: false,
            charge_cap_soc: 0,
            charge_cap_state: String::new(),
            charging_mode: crate::settings::ChargingMode::default(),
            adaptive_charge_enabled: false,
            adaptive_charge_state: String::new(),
            adaptive_charge_period: None,
            adaptive_charge_desired_rate_percent: None,
            cosy_active: false,
            cosy_blocked_by: String::new(),
            cosy_slot_at_risk: false,
            schedule_reset: None,
            second_unit: None,
            agile_blocked_by: String::new(),
            cosy_enabled: false,
            agile_active: false,
            agile_state: String::new(),
            agile_enabled: false,
            agile_scope: crate::settings::AgileScope::default(),
            forecast_plan_auto_refresh: false,
            plan_charge_limit_back_at: None,
            forecast_plan_auto_apply_enabled: false,
            battery_calibration_stage: 0,
            load_limiter_active: false,
            temperature_limiter_active: false,
            dispatch_hold_active: false,
            dispatch_hold_charge_slot: false,
            dispatch_charge_active: false,
            supports_battery_calibration: false,
            battery_cutoff: None,
            ignores_minimum_soc: false,
            supports_battery_cutoff: false,
            inverter_serial: String::new(),
            firmware_version: String::new(),
            dsp_firmware_version: String::new(),
            dc_dsp_firmware_version: String::new(),
            charge_slots: std::array::from_fn(|_| ScheduleSlot::default()),
            discharge_slots: std::array::from_fn(|_| ScheduleSlot::default()),
            max_charge_slots: default_max_slots(),
            max_discharge_slots: default_max_slots(),
            ac_export_priority: 0,
            ac_eps_enabled: false,
            battery_pause_mode: 0,
            battery_pause_slot: ScheduleSlot::default(),
            battery_pause_mode_raw: None,
            battery_pause_slot_start_raw: None,
            battery_pause_slot_end_raw: None,
            battery_pause_registers_observed_at: None,
            battery_pause_read_failing: false,
            battery_pause_mode_only: false,
            native_pause_owners: Vec::new(),
            discharge_pause_source: None,
            manual_pause_requested: false,
            raw_charge_slot_1_target_soc: None,
            enable_ammeter: false,
            enable_reversed_ct_clamp: false,
            meter_type: 0,
            meters: Vec::new(),
            parallel_aio_count: 0,
            parallel_aio_online: 0,
            per_aio_soc: [0; 3],
            per_aio_power: [0; 3],
            per_aio_charge_today_kwh: [0.0; 3],
            per_aio_discharge_today_kwh: [0.0; 3],
            per_aio_serial: std::array::from_fn(|_| String::new()),
            gateway_software_version: String::new(),
            gateway_work_mode: 0,
            gateway_fault_codes: Vec::new(),
            first_inverter_serial: String::new(),
            battery_power_cutoff: None,
            battery_maintenance_mode: 0,
            solar_arrays: Vec::new(),
            pv1_pct: None,
            pv2_pct: None,
        }
    }
}

impl Default for InverterSnapshot {
    fn default() -> Self {
        Self::safe_default()
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn schedule_slot_configuration_requires_enabled_non_zero_window() {
        let mut slot = ScheduleSlot {
            enabled: false,
            start_hour: 16,
            start_minute: 0,
            end_hour: 19,
            end_minute: 0,
            target_soc: 4,
        };
        assert!(!slot.is_configured());

        slot.enabled = true;
        assert!(slot.is_configured());

        slot.start_hour = 0;
        slot.end_hour = 0;
        slot.end_minute = 0;
        assert!(!slot.is_configured());
    }

    /// CODE_REVIEW.md finding 5: a zero-length window (start == end, e.g.
    /// 16:00–16:00) must not count as configured, matching the window math
    /// and the TS `isSlotConfigured` parity — otherwise the Timed Export
    /// machine gate admits it and sits `Configured` forever.
    #[test]
    fn schedule_slot_zero_length_window_is_not_configured() {
        let slot = ScheduleSlot {
            enabled: true,
            start_hour: 16,
            start_minute: 0,
            end_hour: 16,
            end_minute: 0,
            target_soc: 4,
        };
        assert!(!slot.is_configured());

        // Same-minute start/end across an hour boundary is still
        // zero-length (16:30–16:30).
        let slot = ScheduleSlot {
            start_minute: 30,
            end_minute: 30,
            ..slot
        };
        assert!(!slot.is_configured());

        // A one-minute window is configured.
        let slot = ScheduleSlot {
            end_minute: 31,
            ..slot
        };
        assert!(slot.is_configured());
    }

    // -- BatteryState --------------------------------------------------------
    #[test]
    fn battery_state_charging() {
        // Negative power = charging (power flowing INTO battery).
        assert_eq!(BatteryState::from_power(-1), BatteryState::Charging);
        assert_eq!(BatteryState::from_power(-800), BatteryState::Charging);
    }

    #[test]
    fn battery_state_discharging() {
        // Positive power = discharging (power flowing OUT of battery).
        assert_eq!(BatteryState::from_power(1), BatteryState::Discharging);
        assert_eq!(BatteryState::from_power(500), BatteryState::Discharging);
    }

    #[test]
    fn battery_state_idle() {
        assert_eq!(BatteryState::from_power(0), BatteryState::Idle);
    }

    // -- BatteryMode ----------------------------------------------------------
    #[test]
    fn mode_eco() {
        assert_eq!(BatteryMode::from_registers(1, false, 4), BatteryMode::Eco);
    }

    #[test]
    fn mode_eco_paused() {
        assert_eq!(
            BatteryMode::from_registers(1, false, 100),
            BatteryMode::EcoPaused
        );
    }

    #[test]
    fn mode_timed_demand() {
        assert_eq!(
            BatteryMode::from_registers(1, true, 4),
            BatteryMode::TimedDemand
        );
        assert_eq!(
            BatteryMode::from_registers(1, true, 100),
            BatteryMode::TimedDemand
        );
    }

    #[test]
    fn mode_timed_export() {
        assert_eq!(
            BatteryMode::from_registers(0, true, 4),
            BatteryMode::TimedExport
        );
        assert_eq!(
            BatteryMode::from_registers(0, true, 100),
            BatteryMode::TimedExport
        );
    }

    #[test]
    fn mode_export_paused() {
        assert_eq!(
            BatteryMode::from_registers(0, false, 4),
            BatteryMode::ExportPaused
        );
    }

    // -- DeviceType -----------------------------------------------------------
    #[test]
    fn classify_register_reports_exact_prefix_and_unknown() {
        assert_eq!(
            DeviceType::classify_register(0x2201),
            (DeviceType::Gen3PlusHybrid, DtcMatch::Exact)
        );
        // 0x3003 is not a listed AC code; the 0x30 family prefix catches it.
        assert_eq!(
            DeviceType::classify_register(0x3003),
            (DeviceType::ACCoupled, DtcMatch::PrefixFallback)
        );
        assert_eq!(
            DeviceType::classify_register(0x9999),
            (DeviceType::Unknown(0x9999), DtcMatch::Unknown)
        );
    }

    #[test]
    fn classify_register_agrees_with_from_register_for_every_code() {
        for code in 0..=u16::MAX {
            assert_eq!(
                DeviceType::classify_register(code).0,
                DeviceType::from_register(code),
                "mismatch for {code:#06X}"
            );
        }
    }

    #[test]
    fn commercial_codes_stay_unknown_in_the_trace() {
        for code in [0x4101u16, 0x41FF, 0x5101, 0x51FF] {
            let trace = DeviceType::detection_trace(code, 352);
            assert_eq!(trace.matched, DtcMatch::Unknown, "{code:#06X}");
            assert_eq!(trace.refined, DeviceType::Unknown(code), "{code:#06X}");
        }
    }

    #[test]
    fn detection_trace_records_arm_refinement_for_20xx_only() {
        let t = DeviceType::detection_trace(0x2001, 352);
        assert!(t.arm_refinement_applicable);
        assert_eq!(t.base, DeviceType::Gen1Hybrid);
        assert_eq!(t.refined, DeviceType::Gen3Hybrid);
        assert_eq!(t.matched, DtcMatch::Exact);

        let t = DeviceType::detection_trace(0x2001, 852);
        assert_eq!(t.refined, DeviceType::Gen2Hybrid);

        // Non-0x20xx families ignore ARM firmware entirely.
        let t = DeviceType::detection_trace(0x8101, 352);
        assert!(!t.arm_refinement_applicable);
        assert_eq!(t.base, t.refined);
        assert_eq!(t.refined, DeviceType::HybridHvGen3);
    }

    #[test]
    fn detection_trace_survives_corrupt_inputs() {
        // Saturated / zero registers must classify without panicking.
        let t = DeviceType::detection_trace(0xFFFF, 0xFFFF);
        assert_eq!(t.matched, DtcMatch::Unknown);
        let t = DeviceType::detection_trace(0, 0);
        assert_eq!(t.refined, DeviceType::Unknown(0));
        // A corrupt ARM FW on a 0x20xx hybrid falls back to Gen1 (documented
        // refinement behaviour), and the trace shows that.
        let t = DeviceType::detection_trace(0x2001, 0xFFFF);
        assert_eq!(t.refined, DeviceType::Gen1Hybrid);
    }

    #[test]
    fn device_type_20xx_defaults_to_gen1_until_refined() {
        assert_eq!(DeviceType::from_register(0x2001), DeviceType::Gen1Hybrid);
    }

    #[test]
    fn device_type_ac() {
        assert_eq!(DeviceType::from_register(0x3001), DeviceType::ACCoupled);
    }

    #[test]
    fn device_type_unknown() {
        assert!(matches!(
            DeviceType::from_register(0x9999),
            DeviceType::Unknown(_)
        ));
    }

    #[test]
    fn device_type_gen1_legacy_code_not_arm_refined() {
        let dt = DeviceType::from_register(0x1001).refine_with_arm_fw(0x1001, 352);
        assert_eq!(dt, DeviceType::Gen1Hybrid);
    }

    #[test]
    fn device_type_polar_hybrid() {
        assert_eq!(DeviceType::from_register(0x2101), DeviceType::PolarHybrid);
    }

    #[test]
    fn device_type_gen3_plus_hybrid() {
        assert_eq!(
            DeviceType::from_register(0x2201),
            DeviceType::Gen3PlusHybrid
        );
    }

    #[test]
    fn device_type_ac_mk2() {
        assert_eq!(DeviceType::from_register(0x3002), DeviceType::ACCoupledMk2);
    }

    #[test]
    fn device_type_20xx_refines_to_gen1_for_unmapped_arm_fw() {
        let dt = DeviceType::from_register(0x2001).refine_with_arm_fw(0x2001, 3);
        assert_eq!(dt, DeviceType::Gen1Hybrid);
    }

    #[test]
    fn device_type_20xx_refines_to_gen3_for_arm_fw_century_3() {
        let dt = DeviceType::from_register(0x2001).refine_with_arm_fw(0x2001, 352);
        assert_eq!(dt, DeviceType::Gen3Hybrid);
    }

    #[test]
    fn device_type_20xx_refines_to_gen2_for_arm_fw_century_8_or_9() {
        let dt = DeviceType::from_register(0x2001).refine_with_arm_fw(0x2001, 852);
        assert_eq!(dt, DeviceType::Gen2Hybrid);
        let dt = DeviceType::from_register(0x2001).refine_with_arm_fw(0x2001, 952);
        assert_eq!(dt, DeviceType::Gen2Hybrid);
    }

    #[test]
    fn device_type_ac_unaffected_by_arm_fw() {
        let dt = DeviceType::from_register(0x3001).refine_with_arm_fw(0x3001, 130);
        assert_eq!(dt, DeviceType::ACCoupled);
    }

    // -- Serialization --------------------------------------------------------
    #[test]
    fn battery_mode_serializes_snake_case() {
        let modes = [
            (BatteryMode::Eco, "\"eco\""),
            (BatteryMode::EcoPaused, "\"eco_paused\""),
            (BatteryMode::TimedDemand, "\"timed_demand\""),
            (BatteryMode::TimedExport, "\"timed_export\""),
            (BatteryMode::ExportPaused, "\"export_paused\""),
            (BatteryMode::Unknown, "\"unknown\""),
        ];
        for (mode, expected) in modes {
            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(json, expected);
        }
    }

    #[test]
    fn schedule_slot_default_is_disabled() {
        let slot = ScheduleSlot::default();
        assert!(!slot.enabled);
        assert_eq!(slot.target_soc, 4);
    }

    #[test]
    fn snapshot_default() {
        let snap = InverterSnapshot::default();
        assert_eq!(snap.timestamp, 0);
        assert_eq!(snap.solar_power, 0);
        assert_eq!(snap.charge_slots.len(), 10);
        assert_eq!(snap.discharge_slots.len(), 10);
        assert_eq!(snap.battery_mode, BatteryMode::Eco);
        assert_eq!(snap.battery_power_mode, 1);
        assert_eq!(snap.battery_reserve, 4);
        assert_eq!(snap.target_soc, 4);
        assert_eq!(snap.max_charge_slots, 2);
        assert_eq!(snap.max_discharge_slots, 2);
    }

    #[test]
    fn snapshot_serde_missing_fields_uses_safe_defaults() {
        let snap: InverterSnapshot = serde_json::from_str("{}").unwrap();

        assert_eq!(snap.battery_mode, BatteryMode::Eco);
        assert_eq!(snap.battery_power_mode, 1);
        assert_eq!(snap.battery_reserve, 4);
        assert_eq!(snap.target_soc, 4);
    }

    // -- DeviceType: known DTC families from references ---------------------
    #[test]
    fn device_type_all_known_dtc_families() {
        let cases: &[(u16, DeviceType, &str, f32)] = &[
            (0x1001, DeviceType::Gen1Hybrid, "Gen 1 Hybrid", 51.2),
            (0x2001, DeviceType::Gen1Hybrid, "Gen 1 Hybrid", 51.2),
            (0x2101, DeviceType::PolarHybrid, "Polar Hybrid", 51.2),
            (
                0x2201,
                DeviceType::Gen3PlusHybrid,
                "Gen 3 Plus Hybrid",
                51.2,
            ),
            (0x2301, DeviceType::PvInverter, "PV Inverter", 51.2),
            (0x3001, DeviceType::ACCoupled, "AC Coupled", 51.2),
            (0x3002, DeviceType::ACCoupledMk2, "AC Coupled Mk2", 51.2),
            (0x4001, DeviceType::ThreePhase, "Three Phase", 76.8),
            (0x5001, DeviceType::Ems, "EMS", 51.2),
            (0x6001, DeviceType::ACThreePhase, "AC Three Phase", 76.8),
            (0x7001, DeviceType::Gateway, "Gateway", 51.2),
            (0x8001, DeviceType::AllInOne6kW, "All-in-One 6kW", 307.0),
            (0x8002, DeviceType::AllInOne3_6kW, "All-in-One 3.6kW", 307.0),
            (0x8003, DeviceType::AllInOne5kW, "All-in-One 5kW", 307.0),
            (0x8101, DeviceType::HybridHvGen3, "Hybrid HV Gen3", 76.8),
            (0x8102, DeviceType::HybridHvGen3, "Hybrid HV Gen3", 76.8),
            (0x8103, DeviceType::HybridHvGen3, "Hybrid HV Gen3", 76.8),
            (
                0x8204,
                DeviceType::AllInOneHybrid,
                "All-in-One Hybrid",
                307.0,
            ),
            (0x8304, DeviceType::Gen4Hybrid, "Gen 4 Hybrid", 307.0),
        ];
        for (code, expected_type, expected_name, expected_voltage) in cases {
            let dt = DeviceType::from_register(*code);
            assert_eq!(dt, *expected_type, "type mismatch for 0x{:04X}", code);
            assert_eq!(
                dt.display_name(),
                *expected_name,
                "name mismatch for 0x{:04X}",
                code
            );
            assert!((dt.nominal_battery_voltage() - expected_voltage).abs() < 0.01);
        }
    }

    #[test]
    fn unvalidated_commercial_dtc_families_remain_unknown() {
        for code in [0x4101, 0x41ff, 0x5101, 0x51ff] {
            assert_eq!(
                DeviceType::from_register(code),
                DeviceType::Unknown(code),
                "unsupported DTC 0x{code:04X} must not gain speculative model routing"
            );
        }
    }

    #[test]
    fn dtc_specific_ac_power_table_matches_reference() {
        let cases: &[(u16, u32)] = &[
            (0x2001, 5000),
            (0x2002, 4600),
            (0x2003, 3600),
            (0x2101, 5000),
            (0x2102, 4600),
            (0x2103, 3600),
            (0x2104, 6000),
            (0x2105, 7000),
            (0x2106, 8000),
            (0x2201, 5000),
            (0x2202, 4600),
            (0x2203, 3600),
            (0x2204, 6000),
            (0x2205, 7000),
            (0x2206, 8000),
            (0x2301, 5000),
            (0x2302, 4600),
            (0x2303, 3600),
            (0x2304, 6000),
            (0x3001, 3000),
            (0x3002, 3600),
            (0x4001, 6000),
            (0x4002, 8000),
            (0x4003, 10000),
            (0x4004, 11000),
            (0x7001, 12000),
            (0x8001, 6000),
            (0x8002, 3600),
            (0x8003, 5000),
            (0x8101, 6000),
            (0x8102, 8000),
            (0x8103, 10000),
            (0x8201, 6000),
            (0x8202, 8000),
            (0x8203, 10000),
            (0x8204, 12000),
            (0x8304, 6000),
            // The larger and newer models in the library's rated-power table
            // (givenergy-modbus `_DTC_RATED_POWER`, GivEnergy app v4.0.7).
            // Missing, they fell back to 6 kW and the sanitizer rejected real
            // readings from a 20 kW three-phase or an 11 kW AIO-HY. The
            // library's smaller entries (0x4007, 0x8301-3) are left out on
            // purpose: that limit is a hard cap on output and EPS power, so a
            // 3.6-5 kW entry would only start rejecting readings the 6 kW
            // fallback already lets through.
            (0x4005, 15000),
            (0x4006, 20000),
            (0x6001, 6000),
            (0x6002, 8000),
            (0x6003, 10000),
            (0x6004, 11000),
            (0x6005, 15000),
            (0x6006, 20000),
            (0x8205, 11000),
        ];
        for (code, expected) in cases {
            assert_eq!(
                DeviceType::max_ac_power_for_dtc(*code, 0),
                *expected,
                "0x{:04X}",
                code
            );
        }
    }

    #[test]
    fn dtc_specific_battery_power_table_matches_reference() {
        assert_eq!(DeviceType::max_battery_power_for_dtc(0x2001, 3, 0), 2600);
        assert_eq!(DeviceType::max_battery_power_for_dtc(0x2001, 352, 0), 3600);
        assert_eq!(DeviceType::max_battery_power_for_dtc(0x2001, 852, 0), 3600);
        assert_eq!(DeviceType::max_battery_power_for_dtc(0x2101, 0, 0), 2600);
        assert_eq!(DeviceType::max_battery_power_for_dtc(0x2201, 0, 0), 5400);
        assert_eq!(DeviceType::max_battery_power_for_dtc(0x3002, 0, 0), 3000);
        assert_eq!(DeviceType::max_battery_power_for_dtc(0x8002, 0, 0), 3600);
        assert_eq!(DeviceType::max_battery_power_for_dtc(0x8101, 0, 6000), 6000);
        assert_eq!(DeviceType::max_battery_power_for_dtc(0x8102, 0, 0), 8000);
        assert_eq!(DeviceType::max_battery_power_for_dtc(0x8103, 0, 0), 10000);
    }

    #[test]
    fn max_eps_power_w_uses_model_rating_and_rejects_missing_sources() {
        assert_eq!(DeviceType::ACCoupled.max_eps_power_w(0), 3000);
        assert_eq!(DeviceType::AllInOne3_6kW.max_eps_power_w(0), 3600);
        assert_eq!(DeviceType::ThreePhase.max_eps_power_w(8000), 8000);
        assert_eq!(DeviceType::Gateway.max_eps_power_w(12000), 0);
        assert_eq!(DeviceType::Unknown(0x9999).max_eps_power_w(0), 10000);
    }

    #[test]
    fn aio_max_battery_power_w() {
        assert_eq!(DeviceType::AllInOne6kW.max_battery_power_w(), 6000);
        assert_eq!(DeviceType::AllInOne3_6kW.max_battery_power_w(), 3600);
        assert_eq!(DeviceType::AllInOne5kW.max_battery_power_w(), 5000);
        assert_eq!(DeviceType::AllInOneHybrid.max_battery_power_w(), 6000);
    }

    #[test]
    fn uses_direct_charge_limit_mirrors_frontend_classification() {
        // Mirrors deviceCapabilities.ts `usesDirectChargeLimit`: the AC-limit
        // bank (AC-coupled 0x30xx and the Gateway 0x70xx) and the three-phase
        // banks (0x40/60) store charge/discharge limits as a direct 1–100%
        // percentage.
        for dt in [
            DeviceType::ACCoupled,
            DeviceType::ACCoupledMk2,
            DeviceType::ThreePhase,
            DeviceType::ACThreePhase,
            DeviceType::Gateway,
        ] {
            assert!(dt.uses_direct_charge_limit(), "{dt:?} should be direct");
        }
        // DC hybrids (0-50 half-scale registers), PV inverters, EMS and the
        // AIO kW variants are not.
        for dt in [
            DeviceType::Gen1Hybrid,
            DeviceType::Gen2Hybrid,
            DeviceType::Gen3Hybrid,
            DeviceType::PolarHybrid,
            DeviceType::Gen3PlusHybrid,
            DeviceType::Gen4Hybrid,
            DeviceType::PvInverter,
            DeviceType::Ems,
            DeviceType::AllInOne6kW,
            DeviceType::AllInOne3_6kW,
            DeviceType::AllInOne5kW,
            // GivTCP keeps the HV Gen3 and the AIO Hybrid on the single-phase
            // HR 111/112 rate bank (issue #432).
            DeviceType::HybridHvGen3,
            DeviceType::AllInOneHybrid,
            DeviceType::Unknown(0x9999),
        ] {
            assert!(
                !dt.uses_direct_charge_limit(),
                "{dt:?} should not be direct"
            );
        }
    }

    /// Issue #346: the Inverter Active Power Limit is only offered where HEM
    /// both reads and writes HR 50. `decode_holding_1000_1079` overwrites
    /// `active_power_rate` with HR 1002 on every 1000-range-layout device, and
    /// `SetActivePowerRate` encodes HR 50 unconditionally — so on those
    /// families the slider wrote a register the layout ignores and read the
    /// previous value back.
    #[test]
    fn uses_hr50_active_power_rate_excludes_the_three_phase_layout() {
        for dt in [
            DeviceType::Gen1Hybrid,
            DeviceType::Gen2Hybrid,
            DeviceType::Gen3Hybrid,
            DeviceType::PolarHybrid,
            DeviceType::Gen3PlusHybrid,
            DeviceType::Gen4Hybrid,
            DeviceType::ACCoupled,
            DeviceType::ACCoupledMk2,
            DeviceType::AllInOne6kW,
            DeviceType::AllInOne3_6kW,
            DeviceType::AllInOne5kW,
            // The Gateway keeps the single-phase HR 50 layout: its lean poll set
            // includes holding_0_59 and never reads HR 1002.
            DeviceType::Gateway,
            // As do the HV Gen3 and the AIO Hybrid, now single-phase (issue #432).
            DeviceType::HybridHvGen3,
            DeviceType::AllInOneHybrid,
        ] {
            assert!(dt.uses_hr50_active_power_rate(), "{dt:?} should use HR 50");
        }
        // Exactly the families that poll THREE_PHASE_HIGH_CONFIG_BLOCK, where
        // HR 1002 supersedes HR 50.
        for dt in [DeviceType::ThreePhase, DeviceType::ACThreePhase] {
            assert!(
                !dt.uses_hr50_active_power_rate(),
                "{dt:?} should not use HR 50"
            );
            assert!(
                dt.needs_three_phase_input_blocks(),
                "{dt:?} is the 1000-range layout"
            );
        }
        // Unknown codes, including the unsupported commercial 0x41xx/0x51xx
        // families, use a register map HEM does not implement.
        for code in [0x4101, 0x5101, 0x9999] {
            let dt = DeviceType::from_register(code);
            assert!(
                !dt.uses_hr50_active_power_rate(),
                "0x{code:04x} ({dt:?}) must not be offered an HR 50 write"
            );
        }
    }

    /// Every [`DeviceType`] variant, including the fallback, in one place. The
    /// register matrices below iterate this list, and
    /// `device_type_matrix_is_exhaustive` cross-checks it against every DTC
    /// prefix `from_register` accepts, so adding a variant or a DTC mapping
    /// forces the new row to be considered.
    fn all_device_types() -> Vec<DeviceType> {
        vec![
            DeviceType::Gen1Hybrid,
            DeviceType::Gen2Hybrid,
            DeviceType::Gen3Hybrid,
            DeviceType::PolarHybrid,
            DeviceType::Gen3PlusHybrid,
            DeviceType::PvInverter,
            DeviceType::ACCoupled,
            DeviceType::ACCoupledMk2,
            DeviceType::ThreePhase,
            DeviceType::ACThreePhase,
            DeviceType::Ems,
            DeviceType::Gateway,
            DeviceType::AllInOne6kW,
            DeviceType::AllInOne3_6kW,
            DeviceType::AllInOne5kW,
            DeviceType::HybridHvGen3,
            DeviceType::AllInOneHybrid,
            DeviceType::Gen4Hybrid,
            DeviceType::Unknown(0x9999),
        ]
    }

    /// The register every family's charge limit is written to. Routed through
    /// the same `power_limit_bank` classifier the API handlers use.
    fn charge_limit_write_register(dt: DeviceType) -> u16 {
        dt.power_limit_bank().charge_register()
    }

    /// The cross-language contract: `tests/fixtures/device-limit-matrix.json`
    /// is also asserted by `tests/lib/deviceCapabilities.test.ts`, so the
    /// backend and front-end classifiers cannot drift apart (issue #346).
    #[test]
    fn device_limit_matrix_fixture_matches_the_backend_classifier() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/device-limit-matrix.json"
        ))
        .expect("fixture is valid JSON");
        let devices = fixture["devices"].as_array().expect("devices array");
        assert!(devices.len() >= 20, "fixture lost rows");
        for row in devices {
            let code = row["code"].as_str().unwrap();
            let dtc = u16::from_str_radix(code, 16).unwrap();
            let dt = DeviceType::from_register(dtc);
            let bank = match row["bank"].as_str().unwrap() {
                "half" => PowerLimitBank::HalfScale,
                "ac" => PowerLimitBank::AcBank,
                "threephase" => PowerLimitBank::ThreePhase,
                other => panic!("unknown bank {other}"),
            };
            assert_eq!(dt.power_limit_bank(), bank, "{code} ({dt:?})");
            assert_eq!(
                dt.uses_hr50_active_power_rate(),
                row["hr50"].as_bool().unwrap(),
                "{code} ({dt:?})"
            );
            assert_eq!(dt.uses_direct_charge_limit(), bank.is_direct(), "{code}");
        }
    }

    /// The bank owns the scale: halving only on the half-scale register, and
    /// never beyond what the register can hold.
    #[test]
    fn power_limit_bank_scale_and_registers() {
        use crate::modbus::registers::{HR_BATTERY_CHARGE_LIMIT, HR_BATTERY_DISCHARGE_LIMIT};
        // The percent-to-register conversion lives in `inverter::power_limit`:
        // the half-scale register depends on the pack size.
        assert_eq!(
            PowerLimitBank::HalfScale.charge_register(),
            HR_BATTERY_CHARGE_LIMIT
        );
        assert_eq!(
            PowerLimitBank::HalfScale.discharge_register(),
            HR_BATTERY_DISCHARGE_LIMIT
        );
        for bank in [
            PowerLimitBank::HalfScale,
            PowerLimitBank::AcBank,
            PowerLimitBank::ThreePhase,
        ] {
            assert_ne!(bank.charge_register(), bank.discharge_register());
        }
    }

    /// The all-device list must cover every DTC prefix `from_register` maps,
    /// and the ARM-firmware refinement of the 0x20xx family, so a new model
    /// cannot slip past the register matrices.
    #[test]
    fn device_type_matrix_is_exhaustive() {
        let known = all_device_types();
        for dtc in [
            0x1001, 0x2001, 0x2101, 0x2201, 0x2301, 0x3001, 0x3002, 0x4001, 0x5001, 0x6001, 0x7001,
            0x8001, 0x8002, 0x8003, 0x8101, 0x8201, 0x8301, 0x9999,
        ] {
            let dt = DeviceType::from_register(dtc);
            assert!(
                known.contains(&dt),
                "0x{dtc:04x} maps to {dt:?}, which is missing from all_device_types()"
            );
        }
        // The 0x20xx family is refined by ARM firmware, producing three
        // distinct variants from one DTC prefix.
        for (arm_fw, expected) in [
            (318u16, DeviceType::Gen3Hybrid),
            (818, DeviceType::Gen2Hybrid),
            (918, DeviceType::Gen2Hybrid),
            (449, DeviceType::Gen1Hybrid),
        ] {
            let dt = DeviceType::from_register(0x2001).refine_with_arm_fw(0x2001, arm_fw);
            assert_eq!(dt, expected, "ARM fw {arm_fw}");
            assert!(
                known.contains(&dt),
                "{dt:?} missing from all_device_types()"
            );
        }
    }

    /// Issue #346: every family must read its charge/discharge limit from the
    /// same register it writes, on the same scale. A family that writes HR 111
    /// (0-50) but decodes HR 1110 (1-100), or vice versa, would make the saved
    /// value snap back or display at half.
    #[test]
    fn every_device_type_decodes_the_charge_limit_from_the_register_it_writes() {
        use crate::modbus::registers::{
            AC_CONFIG_BLOCK, HR_3PH_BATTERY_CHARGE_LIMIT, HR_AC_BATTERY_CHARGE_LIMIT,
            HR_BATTERY_CHARGE_LIMIT, STANDARD_POLL_BLOCKS, STANDARD_POLL_BLOCKS_3PH,
            THREE_PHASE_CONFIG_BLOCK,
        };
        for dt in all_device_types() {
            let write = charge_limit_write_register(dt);
            // The full model-specific detail-poll set, which includes blocks
            // the client adds outside `extra_poll_blocks` (the Gateway's
            // HR 300-359).
            let detail = crate::modbus::client::preview_model_specific_blocks(
                &dt,
                crate::modbus::client::GatewayPollScope::Detail,
            );
            let polls = |block: &crate::modbus::registers::RegisterBlock| {
                detail.iter().any(|b| b.start == block.start)
            };
            match write {
                HR_BATTERY_CHARGE_LIMIT => {
                    // HR 111/112 sit in holding_60_119, present in both standard
                    // sets (single-phase and the lean three-phase/Gateway set).
                    assert!(
                        STANDARD_POLL_BLOCKS.iter().any(|b| b.start == 60)
                            && STANDARD_POLL_BLOCKS_3PH.iter().any(|b| b.start == 60),
                        "HR 111 must be in every standard poll set"
                    );
                    assert!(
                        !dt.uses_direct_charge_limit(),
                        "{dt:?} writes the 0-50 HR 111 but is classified direct"
                    );
                    // The AC-config block may still be polled for EPS / pause /
                    // export priority (residential AIO), but the decoder only
                    // copies HR 313/314 for the AC-limit bank, so HR 111 wins.
                }
                HR_AC_BATTERY_CHARGE_LIMIT => {
                    assert!(
                        polls(&AC_CONFIG_BLOCK),
                        "{dt:?} writes HR 313 but does not poll HR 300-359"
                    );
                    assert!(
                        dt.uses_ac_limit_registers(),
                        "{dt:?} writes HR 313 but the decoder does not copy it"
                    );
                    assert!(dt.uses_direct_charge_limit(), "{dt:?}");
                }
                HR_3PH_BATTERY_CHARGE_LIMIT => {
                    assert!(
                        polls(&THREE_PHASE_CONFIG_BLOCK),
                        "{dt:?} writes HR 1110 but does not poll HR 1080-1124"
                    );
                    assert!(
                        dt.uses_three_phase_schedule_slots(),
                        "{dt:?} writes HR 1110 without three-phase routing"
                    );
                    assert!(dt.uses_direct_charge_limit(), "{dt:?}");
                }
                other => panic!("unexpected charge-limit write register {other} for {dt:?}"),
            }
        }
    }

    /// Issue #346: `SetActivePowerRate` always writes HR 50. Every family that
    /// polls `THREE_PHASE_HIGH_CONFIG_BLOCK` has that value overwritten with
    /// HR 1002 by `decode_holding_1000_1079`, so the control is only valid on
    /// the known families that do not poll the block. Unknown codes are
    /// excluded outright.
    #[test]
    fn every_device_type_reads_active_power_rate_from_the_register_it_writes() {
        use crate::modbus::registers::THREE_PHASE_HIGH_CONFIG_BLOCK;
        for dt in all_device_types() {
            let polls_hr1002 = dt
                .extra_poll_blocks()
                .iter()
                .any(|b| b.start == THREE_PHASE_HIGH_CONFIG_BLOCK.start);
            let known = !matches!(dt, DeviceType::Unknown(_));
            assert_eq!(
                dt.uses_hr50_active_power_rate(),
                known && !polls_hr1002,
                "{dt:?}: writes HR 50 but polls_hr1002={polls_hr1002}"
            );
            assert_eq!(
                dt.uses_hr50_active_power_rate(),
                known && !dt.needs_three_phase_input_blocks(),
                "{dt:?}: the HR 50 boundary must match the 1000-range layout"
            );
        }
    }

    /// The rated battery power each family reports when the DTC has no special
    /// entry. Guards the scale the Control page multiplies by: an unknown or
    /// batteryless family must stay at 0 so the UI hides the watt figure rather
    /// than inventing one.
    #[test]
    fn every_device_type_reports_a_known_max_battery_power() {
        for (dt, expected) in [
            (DeviceType::Gen1Hybrid, 2600),
            (DeviceType::Gen2Hybrid, 3600),
            (DeviceType::Gen3Hybrid, 3600),
            (DeviceType::PolarHybrid, 2600),
            (DeviceType::Gen3PlusHybrid, 2600),
            (DeviceType::PvInverter, 2600),
            (DeviceType::ACCoupled, 3000),
            (DeviceType::ACCoupledMk2, 3000),
            (DeviceType::ThreePhase, 6000),
            (DeviceType::ACThreePhase, 6000),
            (DeviceType::Ems, 0),
            (DeviceType::Gateway, 0),
            (DeviceType::AllInOne6kW, 6000),
            (DeviceType::AllInOne3_6kW, 3600),
            (DeviceType::AllInOne5kW, 5000),
            (DeviceType::HybridHvGen3, 6000),
            (DeviceType::AllInOneHybrid, 6000),
            (DeviceType::Gen4Hybrid, 6000),
            (DeviceType::Unknown(0x9999), 0),
        ] {
            assert_eq!(dt.max_battery_power_w(), expected, "{dt:?}");
        }
        // Special DTC overrides, mirroring givenergy-modbus `_DTC_BATPOWER`.
        assert_eq!(DeviceType::max_battery_power_for_dtc(0x2201, 0, 0), 5400);
        assert_eq!(DeviceType::max_battery_power_for_dtc(0x8102, 0, 0), 8000);
        assert_eq!(DeviceType::max_battery_power_for_dtc(0x8103, 0, 0), 10000);
    }

    #[test]
    fn device_type_unknown_fallbacks() {
        let dt = DeviceType::Unknown(0x9999);
        assert_eq!(dt.display_name(), "Unknown");
        assert_eq!(dt.max_battery_power_w(), 0);
        assert_eq!(dt.max_ac_power_w(), 0);
    }

    #[test]
    fn device_type_prefix_fallback() {
        assert_eq!(DeviceType::from_register(0x1002), DeviceType::Gen1Hybrid);
        assert_eq!(DeviceType::from_register(0x2099), DeviceType::Gen1Hybrid);
        assert_eq!(DeviceType::from_register(0x2199), DeviceType::PolarHybrid);
        assert_eq!(
            DeviceType::from_register(0x2299),
            DeviceType::Gen3PlusHybrid
        );
        assert_eq!(DeviceType::from_register(0x3099), DeviceType::ACCoupled);
        assert_eq!(DeviceType::from_register(0x4099), DeviceType::ThreePhase);
        assert_eq!(DeviceType::from_register(0x8099), DeviceType::AllInOne6kW);
        assert_eq!(DeviceType::from_register(0x8199), DeviceType::HybridHvGen3);
    }

    #[test]
    fn three_phase_schedule_models_expose_10_slots_and_required_blocks() {
        use crate::modbus::registers::{EXTENDED_SLOTS_BLOCK, THREE_PHASE_CONFIG_BLOCK};

        for dt in [DeviceType::ThreePhase, DeviceType::ACThreePhase] {
            assert!(
                dt.supports_schedule_slots(),
                "{dt:?} should expose schedules"
            );
            assert!(
                dt.uses_three_phase_schedule_slots(),
                "{dt:?} should use the three-phase HR1113+ slot map"
            );
            assert_eq!(dt.max_charge_slots(), 10, "{dt:?} charge slot count");
            assert_eq!(dt.max_discharge_slots(), 10, "{dt:?} discharge slot count");

            let extras = dt.extra_poll_blocks();
            assert!(
                extras
                    .iter()
                    .any(|b| b.start == THREE_PHASE_CONFIG_BLOCK.start),
                "{dt:?} should poll HR1080-1124"
            );
            assert!(
                extras.iter().any(|b| b.start == EXTENDED_SLOTS_BLOCK.start),
                "{dt:?} should poll HR240-299 for slots 3-10"
            );
        }
    }

    #[test]
    fn hv_gen3_and_aio_hybrid_use_the_single_phase_schedule() {
        use crate::modbus::registers::{
            EXTENDED_SLOTS_BLOCK, THREE_PHASE_CONFIG_BLOCK, THREE_PHASE_HIGH_CONFIG_BLOCK,
        };

        for dt in [DeviceType::HybridHvGen3, DeviceType::AllInOneHybrid] {
            assert!(
                !dt.uses_three_phase_schedule_slots(),
                "{dt:?} keeps the single-phase slot map (issue #432)"
            );
            assert!(
                !dt.needs_three_phase_input_blocks(),
                "{dt:?} reads IR 0-59, not the 1000-range telemetry bank"
            );
            assert_eq!(dt.max_charge_slots(), 10, "{dt:?} charge slot count");
            assert_eq!(dt.max_discharge_slots(), 10, "{dt:?} discharge slot count");

            let extras = dt.extra_poll_blocks();
            assert!(
                extras.iter().any(|b| b.start == EXTENDED_SLOTS_BLOCK.start),
                "{dt:?} keeps the extended HR240-299 block for slots 3-10"
            );
            for absent in [THREE_PHASE_CONFIG_BLOCK, THREE_PHASE_HIGH_CONFIG_BLOCK] {
                assert!(
                    !extras.iter().any(|b| b.start == absent.start),
                    "{dt:?} must not poll {}",
                    absent.name
                );
            }
            // Neither serves HR 300-359, so the pause is read by the targeted probe.
            assert!(!dt.polls_ac_config_block(), "{dt:?} has no AC config block");
            assert!(
                dt.supports_timed_discharge(612),
                "{dt:?} pauses with the full window, as GivTCP does"
            );
        }
    }

    #[test]
    fn residential_aio_polls_extended_slots_and_ac_config_but_not_three_phase_blocks() {
        use crate::modbus::registers::{
            AC_CONFIG_BLOCK, EXTENDED_SLOTS_BLOCK, THREE_PHASE_CONFIG_BLOCK,
            THREE_PHASE_HIGH_CONFIG_BLOCK,
        };

        for dt in [
            DeviceType::AllInOne6kW,
            DeviceType::AllInOne3_6kW,
            DeviceType::AllInOne5kW,
        ] {
            assert!(
                dt.supports_gen3_extended(),
                "{dt:?} should support extended slots"
            );
            assert!(
                !dt.uses_three_phase_schedule_slots(),
                "{dt:?} is residential single-phase AIO"
            );
            assert!(
                !dt.needs_three_phase_input_blocks(),
                "{dt:?} must not poll IR1000+"
            );
            assert_eq!(
                dt.max_charge_slots(),
                10,
                "{dt:?} should have 10 charge slots"
            );
            assert_eq!(
                dt.max_discharge_slots(),
                10,
                "{dt:?} should have 10 discharge slots"
            );

            let extras = dt.extra_poll_blocks();
            assert!(
                extras.iter().any(|b| b.start == EXTENDED_SLOTS_BLOCK.start),
                "{dt:?} should poll HR240-299 for extended slots"
            );
            assert!(
                extras.iter().any(|b| b.start == AC_CONFIG_BLOCK.start),
                "{dt:?} should poll HR300-359 for AC-output config"
            );
            assert!(
                !extras
                    .iter()
                    .any(|b| b.start == THREE_PHASE_CONFIG_BLOCK.start),
                "{dt:?} should not poll HR1080-1124"
            );
            assert!(
                !extras
                    .iter()
                    .any(|b| b.start == THREE_PHASE_HIGH_CONFIG_BLOCK.start),
                "{dt:?} should not poll HR1000-1079"
            );
        }
    }

    #[test]
    fn gen3_hybrid_does_not_poll_ac_config_block() {
        use crate::modbus::registers::{AC_CONFIG_BLOCK, EXTENDED_SLOTS_BLOCK};

        // Per givenergy-modbus `_AC_CONFIG_BLOCK_MODELS = {AC, AC_3PH,
        // ALL_IN_ONE}` the DC-coupled Gen3 hybrid lacks the HR 300-359
        // AC-output register block — the dongle times out when polled for
        // it. Gen3 must therefore NOT poll AC_CONFIG_BLOCK. It still polls
        // the extended schedule block (HR 240-299) for its 10 charge /
        // discharge slots and per-slot target SOCs.
        let extras = DeviceType::Gen3Hybrid.extra_poll_blocks();
        assert!(
            extras.iter().any(|b| b.start == EXTENDED_SLOTS_BLOCK.start),
            "Gen3 must still poll HR240-299 for extended schedule slots"
        );
        assert!(
            !extras.iter().any(|b| b.start == AC_CONFIG_BLOCK.start),
            "Gen3 must NOT poll HR300-359 — that AC-output block is absent on DC hybrids "
        );
        // Sanity: Gen3 never polls the HR300-359 block, so EPS (which is
        // block-bound) stays unsupported. Timed Discharge is different — it
        // reaches HR 318-320 via a targeted probe, on every firmware as in
        // GivTCP; see `supports_timed_discharge_gen3_hybrid_on_every_firmware`.
        assert!(DeviceType::Gen3Hybrid.supports_timed_discharge(0));
        assert!(!DeviceType::Gen3Hybrid.supports_eps());
    }

    #[test]
    fn preferred_read_slave_address_matches_reference() {
        assert_eq!(DeviceType::ACCoupled.preferred_read_slave_address(), 0x31);
        assert_eq!(
            DeviceType::ACCoupledMk2.preferred_read_slave_address(),
            0x31
        );
        assert_eq!(DeviceType::Gen1Hybrid.preferred_read_slave_address(), 0x31);
        assert_eq!(DeviceType::Gen2Hybrid.preferred_read_slave_address(), 0x11);
        assert_eq!(DeviceType::Gen3Hybrid.preferred_read_slave_address(), 0x11);
        assert_eq!(DeviceType::AllInOne6kW.preferred_read_slave_address(), 0x11);
    }

    #[test]
    fn uses_hv_battery_matches_reference_hv_models() {
        // Mirrors givenergy-modbus _HV_MODELS / PlantCapabilities.is_hv:
        // coarse families 4 (HYBRID_3PH), 6 (AC_3PH), 8 (ALL_IN_ONE + variants).
        assert!(DeviceType::ThreePhase.uses_hv_battery()); // 0x40xx (GIV-3HY-11)
        assert!(DeviceType::ACThreePhase.uses_hv_battery()); // 0x60xx
        assert!(DeviceType::AllInOne6kW.uses_hv_battery()); // 0x8001
        assert!(DeviceType::AllInOne3_6kW.uses_hv_battery()); // 0x8002
        assert!(DeviceType::AllInOne5kW.uses_hv_battery()); // 0x8003
        assert!(DeviceType::HybridHvGen3.uses_hv_battery()); // 0x81xx
        assert!(DeviceType::AllInOneHybrid.uses_hv_battery()); // 0x82xx

        // Gen4Hybrid (0x83xx) is treated by GivTCP as battery-less (same
        // branch as EMS/GATEWAY) — no BCU probing.
        assert!(!DeviceType::Gen4Hybrid.uses_hv_battery());

        // LV / non-HV models use the 0x32 pack protocol instead.
        assert!(!DeviceType::Gen3Hybrid.uses_hv_battery());
        assert!(!DeviceType::Gen2Hybrid.uses_hv_battery());
        assert!(!DeviceType::Gen1Hybrid.uses_hv_battery());
        assert!(!DeviceType::ACCoupled.uses_hv_battery());
        assert!(!DeviceType::ACCoupledMk2.uses_hv_battery());
    }

    #[test]
    fn needs_gateway_input_blocks_only_for_gateway() {
        assert!(DeviceType::Gateway.needs_gateway_input_blocks());
        // No other device family should request the gateway aggregation bank.
        assert!(!DeviceType::Gen3Hybrid.needs_gateway_input_blocks());
        assert!(!DeviceType::ThreePhase.needs_gateway_input_blocks());
        assert!(!DeviceType::AllInOne6kW.needs_gateway_input_blocks());
        assert!(!DeviceType::Ems.needs_gateway_input_blocks());
    }

    #[test]
    fn gateway_battery_controls_do_not_reach_the_battery() {
        // Issue #428: the Gateway keeps its own copy of the battery settings.
        assert!(!DeviceType::Gateway.battery_controls_reach_battery());
        for dt in [
            DeviceType::Gen1Hybrid,
            DeviceType::Gen3Hybrid,
            DeviceType::ACCoupled,
            DeviceType::AllInOne6kW,
            DeviceType::AllInOneHybrid,
            DeviceType::ThreePhase,
            DeviceType::HybridHvGen3,
            DeviceType::Ems,
            DeviceType::Unknown(0x1234),
        ] {
            assert!(dt.battery_controls_reach_battery(), "{dt:?}");
        }
    }

    #[test]
    fn gateway_accepts_only_clock_reboot_and_export_limit_writes() {
        use crate::modbus::registers::{
            HR_EMS_EXPORT_POWER_LIMIT, HR_ENABLE_RTC, HR_INVERTER_REBOOT, HR_SYSTEM_TIME_SECOND,
            HR_SYSTEM_TIME_YEAR,
        };
        let gw = DeviceType::Gateway;
        for reg in [
            HR_SYSTEM_TIME_YEAR,
            36,
            37,
            38,
            39,
            HR_SYSTEM_TIME_SECOND,
            HR_ENABLE_RTC,
            HR_INVERTER_REBOOT,
            HR_EMS_EXPORT_POWER_LIMIT,
        ] {
            assert!(gw.accepts_write(reg), "Gateway must accept HR {reg}");
        }
        // Schedule, enable flags, mode, reserve, limits, EPS, pause, extended
        // slots, calibration and the neighbouring plant registers.
        for reg in [
            20, 27, 29, 31, 32, 34, 41, 44, 45, 50, 56, 57, 59, 94, 95, 96, 110, 111, 112, 116,
            162, 164, 243, 246, 272, 313, 314, 317, 318, 319, 320, 2040, 2053, 2070, 2072,
        ] {
            assert!(!gw.accepts_write(reg), "Gateway must refuse HR {reg}");
        }
        // Every other device is unrestricted here.
        for dt in [
            DeviceType::AllInOne6kW,
            DeviceType::Gen3Hybrid,
            DeviceType::Ems,
        ] {
            for reg in [94, 96, 110, 313, 2071] {
                assert!(dt.accepts_write(reg), "{dt:?} HR {reg}");
            }
        }
    }

    #[test]
    fn is_batteryless_covers_batteryless_models() {
        // Gateway aggregates battery data from child AIOs — no direct battery.
        assert!(DeviceType::Gateway.is_batteryless());
        assert!(DeviceType::Ems.is_batteryless());
        assert!(DeviceType::PvInverter.is_batteryless());
        assert!(DeviceType::Gen4Hybrid.is_batteryless());

        // Devices with attached batteries must NOT be flagged batteryless.
        assert!(!DeviceType::Gen3Hybrid.is_batteryless());
        assert!(!DeviceType::AllInOne6kW.is_batteryless());
        assert!(!DeviceType::ThreePhase.is_batteryless());
        assert!(!DeviceType::ACCoupled.is_batteryless());

        // Unknown is intentionally excluded so detection still probes the
        // standard LV BMS at 0x32.
        assert!(!DeviceType::Unknown(0).is_batteryless());
    }

    /// Issue #477: the built-in calibration is offered on every single-phase
    /// LV model, not just Gen1/Gen2/Polar (an AC-coupled or Gen3 system with
    /// 3000-series Gen 2 batteries lost the button).
    #[test]
    fn built_in_calibration_is_offered_on_single_phase_lv_models() {
        for dt in [
            DeviceType::Gen1Hybrid,
            DeviceType::Gen2Hybrid,
            DeviceType::Gen3Hybrid,
            DeviceType::Gen3PlusHybrid,
            DeviceType::PolarHybrid,
            DeviceType::ACCoupled,
            DeviceType::ACCoupledMk2,
        ] {
            assert!(dt.supports_manual_battery_calibration(), "{dt:?}");
        }
    }

    /// Three-phase and HV models, and anything without a battery, don't get it.
    #[test]
    fn built_in_calibration_is_not_offered_on_three_phase_hv_or_batteryless_models() {
        for dt in [
            DeviceType::ThreePhase,
            DeviceType::ACThreePhase,
            DeviceType::HybridHvGen3,
            DeviceType::AllInOne6kW,
            DeviceType::AllInOne3_6kW,
            DeviceType::AllInOne5kW,
            DeviceType::AllInOneHybrid,
            DeviceType::Gateway,
            DeviceType::Ems,
            DeviceType::PvInverter,
            DeviceType::Gen4Hybrid,
            DeviceType::Unknown(0),
        ] {
            assert!(!dt.supports_manual_battery_calibration(), "{dt:?}");
        }
    }

    // -----------------------------------------------------------------------
    // supports_eps on each device type — mirrors givenergy-modbus
    // `_AC_CONFIG_BLOCK_MODELS = {AC, AC_3PH, ALL_IN_ONE}`.
    // -----------------------------------------------------------------------

    #[test]
    fn supports_eps_for_ac_coupled_and_aio_families() {
        // AC-coupled single-phase (HR 300-359 block, HR 317 writable).
        assert!(DeviceType::ACCoupled.supports_eps());
        assert!(DeviceType::ACCoupledMk2.supports_eps());

        // AC three-phase — same AC config block at HR 300-359.
        assert!(DeviceType::ACThreePhase.supports_eps());

        // Residential All-in-One (DTC family 0x80) carries the AC output
        // stage and exposes HR 317.
        assert!(DeviceType::AllInOne6kW.supports_eps());
        assert!(DeviceType::AllInOne3_6kW.supports_eps());
        assert!(DeviceType::AllInOne5kW.supports_eps());
    }

    #[test]
    fn supports_eps_rejects_dc_hybrid_and_pure_three_phase() {
        // DC hybrids have no AC output stage — HR 317 is undefined.
        assert!(!DeviceType::Gen1Hybrid.supports_eps());
        assert!(!DeviceType::Gen2Hybrid.supports_eps());
        assert!(!DeviceType::Gen3Hybrid.supports_eps());
        assert!(!DeviceType::Gen4Hybrid.supports_eps());
        assert!(!DeviceType::PolarHybrid.supports_eps());
        assert!(!DeviceType::Gen3PlusHybrid.supports_eps());

        // Pure three-phase (no AC-coupled prefix) lacks HR 317 — it exposes
        // EPS telemetry in IR 1180-1239 but not the enable register. Confirm
        // via the reference library's _AC_CONFIG_BLOCK_MODELS exclusion.
        assert!(!DeviceType::ThreePhase.supports_eps());
        assert!(!DeviceType::HybridHvGen3.supports_eps());
        assert!(!DeviceType::AllInOneHybrid.supports_eps());

        // Devices with no inverter control surface at all.
        assert!(!DeviceType::Gateway.supports_eps());
        assert!(!DeviceType::Ems.supports_eps());
        assert!(!DeviceType::PvInverter.supports_eps());

        // Unknown is conservatively rejected so the API returns a clear
        // error rather than writing to a register we can't prove exists.
        assert!(!DeviceType::Unknown(0).supports_eps());
    }

    #[test]
    fn supports_eps_matches_extra_poll_blocks_for_ac_config() {
        // The set of safely writable EPS controls matches the models that poll
        // HR 300-359 and can therefore read HR 317 back on the next snapshot.
        // Models whose `extra_poll_blocks()` include `AC_CONFIG_BLOCK`:
        //   - ACCoupled, ACCoupledMk2 → &[AC_CONFIG_BLOCK]
        //   - ACThreePhase             → AC_EXTENDED_AND_THREE_PHASE_BLOCKS
        //   - AllInOne{6kW,3_6kW,5kW}  → EXTENDED_AND_AC_CONFIG_BLOCKS
        // Other families deliberately don't poll HR 300-359. Hybrid HV Gen3
        // reads the pause through the targeted probe and has no EPS register
        // HEM can safely write.
        let ac_block_models = [
            DeviceType::ACCoupled,
            DeviceType::ACCoupledMk2,
            DeviceType::ACThreePhase,
            DeviceType::AllInOne6kW,
            DeviceType::AllInOne3_6kW,
            DeviceType::AllInOne5kW,
            DeviceType::AllInOneHybrid,
            DeviceType::HybridHvGen3,
            DeviceType::ThreePhase,
            DeviceType::Gateway,
        ];
        for dt in ac_block_models {
            let has_ac_config = dt.extra_poll_blocks().iter().any(|b| b.start == 300);
            assert_eq!(
                dt.supports_eps(),
                has_ac_config,
                "supports_eps / AC_CONFIG_BLOCK polling mismatch for {:?}",
                dt
            );
        }

        // Gen3 Hybrid is the regression guard for removing the AC config
        // block from its poll set: it must neither poll HR 300-359 nor claim
        // EPS / Timed Discharge support.
        assert!(!DeviceType::Gen3Hybrid
            .extra_poll_blocks()
            .iter()
            .any(|b| b.start == 300));
        assert!(!DeviceType::Gen3Hybrid.supports_eps());
    }

    // -----------------------------------------------------------------------
    // supports_timed_discharge on each device type. This intentionally
    // diverges from supports_eps for legacy AC-coupled models: they expose
    // HR317, but field logs show HR319/320 reject Timed Discharge slot writes.
    // -----------------------------------------------------------------------

    #[test]
    fn supports_timed_discharge_for_ac_three_phase_and_aio_families() {
        // AC-three-phase and residential AIO models have confirmed support
        // for the full pause slot (HR 318-320). arm_fw is ignored for these.
        assert!(!DeviceType::ACCoupled.supports_timed_discharge(200));
        assert!(!DeviceType::ACCoupledMk2.supports_timed_discharge(200));
        // Both AC-coupled models take the mode alone, from ARM 200 (GivTCP's
        // floor); below it or with no firmware read, neither pauses.
        for device in [DeviceType::ACCoupled, DeviceType::ACCoupledMk2] {
            assert!(device.supports_pause_mode(200), "{device:?}");
            assert!(device.supports_pause_mode(999), "{device:?}");
            assert!(!device.supports_pause_mode(199), "{device:?}");
            assert!(!device.supports_pause_mode(0), "{device:?}");
        }
        for operation in [
            ExternalControlOperation::PauseCharge,
            ExternalControlOperation::PauseDischarge,
            ExternalControlOperation::PauseBoth,
        ] {
            assert!(DeviceType::ACCoupled.supports_external_control(operation, 200));
            assert!(DeviceType::ACCoupledMk2.supports_external_control(operation, 200));
            assert!(!DeviceType::ACCoupled.supports_external_control(operation, 199));
            assert!(!DeviceType::ACCoupledMk2.supports_external_control(operation, 199));
        }
        assert!(DeviceType::ACThreePhase.supports_timed_discharge(0));
        assert!(DeviceType::AllInOne6kW.supports_timed_discharge(0));
        assert!(DeviceType::AllInOne3_6kW.supports_timed_discharge(0));
        assert!(DeviceType::AllInOne5kW.supports_timed_discharge(0));
        // GivTCP pauses both of these, so HEM does too (issue #432).
        assert!(DeviceType::HybridHvGen3.supports_timed_discharge(0));
        assert!(DeviceType::AllInOneHybrid.supports_timed_discharge(0));
    }

    #[test]
    fn external_control_capabilities_are_explicit_for_every_device_type() {
        let supported = [
            DeviceType::Gen1Hybrid,
            DeviceType::Gen2Hybrid,
            DeviceType::Gen3Hybrid,
            DeviceType::PolarHybrid,
            DeviceType::Gen3PlusHybrid,
            DeviceType::ACCoupled,
            DeviceType::ACCoupledMk2,
            DeviceType::ThreePhase,
            DeviceType::ACThreePhase,
            DeviceType::AllInOne6kW,
            DeviceType::AllInOne3_6kW,
            DeviceType::AllInOne5kW,
            DeviceType::HybridHvGen3,
            DeviceType::AllInOneHybrid,
        ];
        let unsupported = [
            // Issue #428: writes to a Gateway don't reach the AIO.
            DeviceType::Gateway,
            DeviceType::PvInverter,
            DeviceType::Ems,
            DeviceType::Gen4Hybrid,
            DeviceType::Unknown(0),
        ];

        for device in supported {
            assert!(
                device.supports_external_control(ExternalControlOperation::ForceCharge, 400),
                "{device:?} should support Force Charge"
            );
            assert!(
                device.supports_external_control(ExternalControlOperation::ForceDischarge, 400),
                "{device:?} should support Force Discharge"
            );
        }
        for device in unsupported {
            for operation in [
                ExternalControlOperation::ForceCharge,
                ExternalControlOperation::ForceDischarge,
                ExternalControlOperation::PauseCharge,
                ExternalControlOperation::PauseDischarge,
                ExternalControlOperation::PauseBoth,
            ] {
                assert!(
                    !device.supports_external_control(operation, 400),
                    "{device:?} must reject {operation:?}"
                );
            }
        }
    }

    #[test]
    fn hr_114_is_the_battery_cutoff_on_single_phase_battery_models_only() {
        assert!(DeviceType::Gen1Hybrid.reads_battery_cutoff());
        assert!(DeviceType::Gen3Hybrid.reads_battery_cutoff());
        assert!(DeviceType::ACCoupled.reads_battery_cutoff());
        assert!(!DeviceType::ThreePhase.reads_battery_cutoff());
        assert!(!DeviceType::Gateway.reads_battery_cutoff());
        assert!(!DeviceType::Ems.reads_battery_cutoff());
    }

    #[test]
    fn effective_reserve_is_the_cutoff_where_the_firmware_ignores_the_reserve() {
        // Issue #541: a Gen 1 on 4xx firmware drains to the cutoff whatever
        // Minimum SOC says, in either order.
        let floor = |supports: bool, reserve: u8, cutoff: Option<u8>| {
            let mut snap = InverterSnapshot {
                battery_reserve: reserve,
                battery_cutoff: cutoff,
                ignores_minimum_soc: supports,
                ..Default::default()
            };
            snap.device_type = DeviceType::Gen1Hybrid;
            snap.effective_reserve_soc()
        };
        assert_eq!(floor(true, 16, Some(4)), 4);
        assert_eq!(floor(true, 4, Some(20)), 20);
        // Nothing sets a cutoff under 4, so it is never trusted: Minimum SOC,
        // the cautious side.
        for corrupt in 0..4 {
            assert_eq!(floor(true, 16, Some(corrupt)), 16, "cutoff {corrupt}");
        }
        assert_eq!(floor(true, 16, Some(4)), 4);
        // The cutoff unknown (not read yet, or corrupt with nothing to carry
        // forward): Minimum SOC, as before.
        assert_eq!(floor(true, 16, None), 16);
        // Everywhere else Minimum SOC works, whatever HR 114 reads.
        assert_eq!(floor(false, 16, Some(4)), 16);
        assert_eq!(floor(false, 4, Some(20)), 4);
        assert_eq!(floor(false, 16, None), 16);
    }

    #[test]
    fn offering_the_cutoff_control_leaves_the_floor_on_minimum_soc() {
        // Issue #542: the Battery Cutoff control on a model where Minimum SOC
        // works changes nothing the forecasts or HEM's exports see, either
        // side of Minimum SOC. Nothing on real hardware yet shows these
        // models stopping at a cutoff above it while the grid is up, and one
        // corrupt HR 114 read must not move every inverter's floor.
        for (reserve, cutoff) in [
            (16, Some(4)),
            (4, Some(20)),
            (4, Some(87)),
            (20, Some(20)),
            (16, None),
        ] {
            let snap = InverterSnapshot {
                device_type: DeviceType::Gen3Hybrid,
                battery_reserve: reserve,
                battery_cutoff: cutoff,
                supports_battery_cutoff: true,
                ignores_minimum_soc: false,
                ..Default::default()
            };
            assert_eq!(
                snap.effective_reserve_soc(),
                reserve,
                "{reserve}/{cutoff:?}"
            );
            assert_eq!(snap.export_stop_reserve(), reserve, "{reserve}/{cutoff:?}");
            assert!(!snap.reserve_is_battery_cutoff(), "{reserve}/{cutoff:?}");
        }
    }

    #[test]
    fn an_export_stops_at_the_higher_of_minimum_soc_and_the_cutoff() {
        // Issue #541: where the firmware ignores Minimum SOC HEM ends exports
        // itself, at Minimum SOC or the Battery Cutoff, whichever is higher.
        let stop = |supports: bool, reserve: u8, cutoff: Option<u8>| {
            InverterSnapshot {
                battery_reserve: reserve,
                battery_cutoff: cutoff,
                ignores_minimum_soc: supports,
                ..Default::default()
            }
            .export_stop_reserve()
        };
        assert_eq!(stop(true, 45, Some(25)), 45);
        assert_eq!(stop(true, 4, Some(25)), 25);
        // The cutoff unknown, or a read nothing sets: Minimum SOC.
        assert_eq!(stop(true, 45, None), 45);
        assert_eq!(stop(true, 45, Some(0)), 45);
        // Everywhere else Minimum SOC stops it, whatever HR 114 reads.
        assert_eq!(stop(false, 45, None), 45);
        assert_eq!(stop(false, 4, Some(25)), 4);
    }

    #[test]
    fn only_gen1_4xx_firmware_ignores_minimum_soc() {
        // Issue #540: the original Gen 1 firmware line (4xx, eg. 451) ignores
        // the reserve but obeys the cutoff.
        for arm_fw in [400, 449, 450, 451, 499] {
            assert!(
                DeviceType::Gen1Hybrid.ignores_minimum_soc(arm_fw),
                "Gen 1 ARM {arm_fw}"
            );
        }
        // The 1xx/2xx line has GivEnergy's "Reserve limit fix".
        for arm_fw in [0, 186, 187, 252, 399, 500] {
            assert!(
                !DeviceType::Gen1Hybrid.ignores_minimum_soc(arm_fw),
                "Gen 1 ARM {arm_fw}"
            );
        }
        for device in [
            DeviceType::Gen2Hybrid,
            DeviceType::Gen3Hybrid,
            DeviceType::Gen3HybridLegacyFw,
            DeviceType::Gen3PlusHybrid,
            DeviceType::PolarHybrid,
            DeviceType::ACCoupled,
            DeviceType::ACCoupledMk2,
            DeviceType::AllInOne6kW,
            DeviceType::HybridHvGen3,
            DeviceType::AllInOneHybrid,
            DeviceType::ThreePhase,
            DeviceType::ACThreePhase,
            DeviceType::Gateway,
            DeviceType::Ems,
            DeviceType::Unknown(0x2001),
        ] {
            assert!(!device.ignores_minimum_soc(451), "{device:?}");
        }
    }

    #[test]
    fn a_snapshot_ignores_minimum_soc_from_its_own_firmware() {
        let snap = |device_type, firmware_version: &str| InverterSnapshot {
            device_type,
            firmware_version: firmware_version.to_string(),
            ..Default::default()
        };
        assert!(snap(DeviceType::Gen1Hybrid, "451").firmware_ignores_minimum_soc());
        assert!(!snap(DeviceType::Gen1Hybrid, "252").firmware_ignores_minimum_soc());
        // An unreadable firmware string never does.
        assert!(!snap(DeviceType::Gen1Hybrid, "").firmware_ignores_minimum_soc());
        assert!(!snap(DeviceType::Gen1Hybrid, "D0.450").firmware_ignores_minimum_soc());
        assert!(!snap(DeviceType::Gen3Hybrid, "451").firmware_ignores_minimum_soc());
    }

    #[test]
    fn native_pause_capabilities_share_the_timed_discharge_register_boundary() {
        assert_eq!(
            DeviceType::ACCoupled.pause_register_support(200),
            PauseRegisterSupport::ModeOnly
        );
        assert_eq!(
            DeviceType::ACThreePhase.pause_register_support(0),
            PauseRegisterSupport::ModeAndWindow
        );
        // Timed Discharge only there: HEM's own pauses keep the reserve.
        assert!(!DeviceType::ACThreePhase.pauses_battery_natively(999));
        assert!(DeviceType::Gen3Hybrid.pauses_battery_natively(310));
        assert!(DeviceType::ACCoupled.pauses_battery_natively(200));
        assert!(!DeviceType::ACCoupled.pauses_battery_natively(199));
        assert_eq!(
            DeviceType::Gen2Hybrid.pause_register_support(0),
            PauseRegisterSupport::ModeAndWindow
        );
        assert_eq!(
            DeviceType::Gen4Hybrid.pause_register_support(620),
            PauseRegisterSupport::Unsupported
        );

        let always_supported = [
            DeviceType::ACThreePhase,
            DeviceType::AllInOne6kW,
            DeviceType::AllInOne3_6kW,
            DeviceType::AllInOne5kW,
            DeviceType::HybridHvGen3,
            DeviceType::AllInOneHybrid,
            DeviceType::Gen2Hybrid,
            DeviceType::Gen3Hybrid,
        ];
        for device in always_supported {
            for operation in [
                ExternalControlOperation::PauseCharge,
                ExternalControlOperation::PauseDischarge,
                ExternalControlOperation::PauseBoth,
            ] {
                assert!(device.supports_external_control(operation, 0));
            }
            assert!(device.supports_pause_registers(0));
            assert_eq!(
                device.supports_pause_registers(0),
                device.supports_timed_discharge(0)
            );
            assert!(device.supports_pause_mode(0));
        }

        // The firmware-gated models: the Gen1 and the AC-coupled take the mode
        // alone from GivTCP's ARM floors, so they never have the window.
        for (device, floor) in [
            (DeviceType::Gen1Hybrid, GEN1_PAUSE_MIN_ARM_FW),
            (DeviceType::ACCoupled, AC_PAUSE_MIN_ARM_FW),
            (DeviceType::ACCoupledMk2, AC_PAUSE_MIN_ARM_FW),
        ] {
            for firmware in [0, floor - 1, floor, floor + 300] {
                let pauses = firmware >= floor;
                assert_eq!(
                    device.supports_pause_mode(firmware),
                    pauses,
                    "{device:?} ARM {firmware}"
                );
                assert_eq!(
                    device.supports_external_control(ExternalControlOperation::PauseBoth, firmware),
                    pauses,
                    "{device:?} ARM {firmware}"
                );
                assert!(!device.supports_pause_registers(firmware));
                assert!(!device.supports_timed_discharge(firmware));
            }
        }
    }

    #[test]
    fn supports_timed_discharge_gen3_hybrid_on_every_firmware() {
        // GivTCP pauses every Gen3 with the window, whatever its ARM firmware
        // (`PAUSE_MODELS`); HEM reads it back with a targeted probe that
        // gives up if an older firmware doesn't answer.
        for firmware in [0, 300, 311, 312, 318, 399] {
            assert!(
                DeviceType::Gen3Hybrid.supports_timed_discharge(firmware),
                "fw {firmware}"
            );
        }
    }

    #[test]
    fn supports_timed_discharge_rejects_unsupported_families() {
        assert!(!DeviceType::Gen1Hybrid.supports_timed_discharge(318));
        // The Gen1 takes the mode alone, never the window.
        assert!(!DeviceType::Gen1Hybrid.supports_timed_discharge(999));
        assert!(!DeviceType::Gen4Hybrid.supports_timed_discharge(318));
        assert!(!DeviceType::PolarHybrid.supports_timed_discharge(318));
        assert!(!DeviceType::Gen3PlusHybrid.supports_timed_discharge(318));
        assert!(!DeviceType::ACCoupled.supports_timed_discharge(318));
        assert!(!DeviceType::ACCoupledMk2.supports_timed_discharge(318));
        assert!(!DeviceType::ThreePhase.supports_timed_discharge(318));
        assert!(!DeviceType::Gateway.supports_timed_discharge(318));
        assert!(!DeviceType::Ems.supports_timed_discharge(318));
        assert!(!DeviceType::PvInverter.supports_timed_discharge(318));
        assert!(!DeviceType::Unknown(0).supports_timed_discharge(318));
    }

    #[test]
    fn supports_timed_discharge_gates_ac_coupled_despite_ac_config_poll() {
        assert!(DeviceType::ACCoupled
            .extra_poll_blocks()
            .iter()
            .any(|b| b.start == 300));
        assert!(DeviceType::ACCoupledMk2
            .extra_poll_blocks()
            .iter()
            .any(|b| b.start == 300));
        assert!(!DeviceType::ACCoupled.supports_timed_discharge(200));
        assert!(!DeviceType::ACCoupledMk2.supports_timed_discharge(200));
    }

    #[test]
    fn supports_timed_discharge_matches_the_register_path_it_reads() {
        // Either the model polls HR 300-359 (which carries HR 318-320) or it
        // gets the targeted HR 318-320 probe the poll loop runs out-of-band.
        let models = [
            DeviceType::ACThreePhase,
            DeviceType::AllInOne6kW,
            DeviceType::AllInOne3_6kW,
            DeviceType::AllInOne5kW,
            DeviceType::Gen1Hybrid,
            DeviceType::Gen2Hybrid,
            DeviceType::Gen3Hybrid,
            DeviceType::ThreePhase,
            DeviceType::HybridHvGen3,
            DeviceType::AllInOneHybrid,
            DeviceType::Gateway,
        ];
        for dt in models {
            let has_ac_config = dt.extra_poll_blocks().iter().any(|b| b.start == 300);
            let targeted_probe = matches!(
                dt,
                DeviceType::Gen2Hybrid
                    | DeviceType::Gen3Hybrid
                    | DeviceType::HybridHvGen3
                    | DeviceType::AllInOneHybrid
            );
            assert_eq!(
                dt.supports_timed_discharge(0),
                has_ac_config || targeted_probe,
                "supports_timed_discharge / pause-read path mismatch for {:?}",
                dt
            );
        }
    }

    // -----------------------------------------------------------------------
    // supports_gen3_extended on each device type
    // -----------------------------------------------------------------------

    #[test]
    fn supports_gen3_extended_for_all_device_types() {
        let extended: &[DeviceType] = &[
            DeviceType::Gen3Hybrid,
            DeviceType::AllInOne6kW,
            DeviceType::AllInOne3_6kW,
            DeviceType::AllInOne5kW,
            DeviceType::HybridHvGen3,
            DeviceType::AllInOneHybrid,
            DeviceType::Gen4Hybrid,
        ];
        for dt in extended {
            assert!(
                dt.supports_gen3_extended(),
                "{dt:?} should support gen3 extended"
            );
        }

        let non_extended: &[DeviceType] = &[
            DeviceType::Gen1Hybrid,
            DeviceType::Gen2Hybrid,
            DeviceType::PolarHybrid,
            DeviceType::Gen3PlusHybrid,
            DeviceType::PvInverter,
            DeviceType::ACCoupled,
            DeviceType::ACCoupledMk2,
            DeviceType::ThreePhase,
            DeviceType::ACThreePhase,
            DeviceType::Ems,
            DeviceType::Gateway,
        ];
        for dt in non_extended {
            assert!(
                !dt.supports_gen3_extended(),
                "{dt:?} should NOT support gen3 extended"
            );
        }
    }

    // -----------------------------------------------------------------------
    // uses_three_phase_schedule_slots on each device type
    // -----------------------------------------------------------------------

    #[test]
    fn uses_three_phase_schedule_slots_for_all_device_types() {
        let three_phase: &[DeviceType] = &[DeviceType::ThreePhase, DeviceType::ACThreePhase];
        for dt in three_phase {
            assert!(
                dt.uses_three_phase_schedule_slots(),
                "{dt:?} should use three-phase schedule slots"
            );
        }

        let single_phase: &[DeviceType] = &[
            DeviceType::Gen1Hybrid,
            DeviceType::Gen2Hybrid,
            DeviceType::Gen3Hybrid,
            DeviceType::PolarHybrid,
            DeviceType::Gen3PlusHybrid,
            DeviceType::PvInverter,
            DeviceType::ACCoupled,
            DeviceType::ACCoupledMk2,
            DeviceType::AllInOne6kW,
            DeviceType::AllInOne3_6kW,
            DeviceType::AllInOne5kW,
            // HV Gen3 (0x81xx) and AIO Hybrid (0x82xx) are HV but single-phase
            // (issue #432), as GivTCP reads and writes them.
            DeviceType::HybridHvGen3,
            DeviceType::AllInOneHybrid,
            DeviceType::Gen4Hybrid,
            DeviceType::Ems,
            // Gateway keeps the single-phase register layout (issue #149) and
            // has no three-phase control bank. Its copies don't reach the AIO
            // (issue #428), so HEM refuses those writes anyway.
            DeviceType::Gateway,
        ];
        for dt in single_phase {
            assert!(
                !dt.uses_three_phase_schedule_slots(),
                "{dt:?} should NOT use three-phase schedule slots"
            );
        }
    }

    // -----------------------------------------------------------------------
    // preferred_read_slave_address on each device type
    // -----------------------------------------------------------------------

    #[test]
    fn preferred_read_slave_address_for_all_device_types() {
        let slave31: &[DeviceType] = &[
            DeviceType::ACCoupled,
            DeviceType::ACCoupledMk2,
            DeviceType::Gen1Hybrid,
        ];
        for dt in slave31 {
            assert_eq!(
                dt.preferred_read_slave_address(),
                0x31,
                "{dt:?} should use slave 0x31"
            );
        }

        let slave11: &[DeviceType] = &[
            DeviceType::Gen2Hybrid,
            DeviceType::Gen3Hybrid,
            DeviceType::PolarHybrid,
            DeviceType::Gen3PlusHybrid,
            DeviceType::PvInverter,
            DeviceType::ThreePhase,
            DeviceType::ACThreePhase,
            DeviceType::Ems,
            DeviceType::Gateway,
            DeviceType::AllInOne6kW,
            DeviceType::AllInOne3_6kW,
            DeviceType::AllInOne5kW,
            DeviceType::HybridHvGen3,
            DeviceType::AllInOneHybrid,
            DeviceType::Gen4Hybrid,
        ];
        for dt in slave11 {
            assert_eq!(
                dt.preferred_read_slave_address(),
                0x11,
                "{dt:?} should use slave 0x11"
            );
        }
    }

    // -----------------------------------------------------------------------
    // needs_gateway_input_blocks on gateway and non-gateway types
    // -----------------------------------------------------------------------

    #[test]
    fn needs_gateway_input_blocks_for_all_device_types() {
        assert!(DeviceType::Gateway.needs_gateway_input_blocks());

        let non_gateway: &[DeviceType] = &[
            DeviceType::Gen1Hybrid,
            DeviceType::Gen2Hybrid,
            DeviceType::Gen3Hybrid,
            DeviceType::PolarHybrid,
            DeviceType::Gen3PlusHybrid,
            DeviceType::PvInverter,
            DeviceType::ACCoupled,
            DeviceType::ACCoupledMk2,
            DeviceType::ThreePhase,
            DeviceType::ACThreePhase,
            DeviceType::Ems,
            DeviceType::AllInOne6kW,
            DeviceType::AllInOne3_6kW,
            DeviceType::AllInOne5kW,
            DeviceType::HybridHvGen3,
            DeviceType::AllInOneHybrid,
            DeviceType::Gen4Hybrid,
        ];
        for dt in non_gateway {
            assert!(
                !dt.needs_gateway_input_blocks(),
                "{dt:?} should NOT need gateway input blocks"
            );
        }
    }

    #[test]
    fn automation_block_fields_serialise_under_the_names_the_ui_reads() {
        let snapshot = InverterSnapshot {
            cosy_blocked_by: "force".into(),
            cosy_slot_at_risk: true,
            agile_blocked_by: "timed_export".into(),
            ..Default::default()
        };
        let value = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(value["cosy_blocked_by"], "force");
        assert_eq!(value["cosy_slot_at_risk"], true);
        assert_eq!(value["agile_blocked_by"], "timed_export");
    }

    #[test]
    fn a_snapshot_without_the_block_fields_loads_as_not_blocked() {
        // Older backends, cached payloads and fixtures predate these fields.
        let mut value = serde_json::to_value(InverterSnapshot::default()).unwrap();
        let object = value.as_object_mut().unwrap();
        for key in ["cosy_blocked_by", "cosy_slot_at_risk", "agile_blocked_by"] {
            assert!(object.remove(key).is_some(), "{key} is serialised");
        }
        let loaded: InverterSnapshot = serde_json::from_value(value).unwrap();
        assert_eq!(loaded.cosy_blocked_by, "");
        assert!(!loaded.cosy_slot_at_risk);
        assert_eq!(loaded.agile_blocked_by, "");
    }

    #[test]
    fn a_default_snapshot_is_not_blocked() {
        let snapshot = InverterSnapshot::default();
        assert!(snapshot.cosy_blocked_by.is_empty());
        assert!(!snapshot.cosy_slot_at_risk);
        assert!(snapshot.agile_blocked_by.is_empty());
    }

    // -----------------------------------------------------------------------
    // Issue #519: schedule slots follow GivTCP's published set per model.
    // -----------------------------------------------------------------------

    /// (charge, discharge) slots per model, as GivTCP publishes them
    /// (`read.py::getTimeslots`): charge 1 and discharge 1-2 everywhere,
    /// 10/10 on the 10-slot models and Gen 3 above ARM firmware 302.
    #[test]
    fn slot_counts_follow_givtcp_per_model() {
        let one_charge_two_discharge = [
            DeviceType::ACCoupled,
            DeviceType::ACCoupledMk2,
            DeviceType::Gen1Hybrid,
            DeviceType::Gen2Hybrid,
            DeviceType::PolarHybrid,
            DeviceType::Gen3HybridLegacyFw,
        ];
        for dt in one_charge_two_discharge {
            assert_eq!(
                (dt.max_charge_slots(), dt.max_discharge_slots()),
                (1, 2),
                "{dt:?}"
            );
        }
        for dt in [
            DeviceType::Gen3Hybrid,
            DeviceType::Gen4Hybrid,
            DeviceType::AllInOne6kW,
            DeviceType::AllInOne3_6kW,
            DeviceType::AllInOne5kW,
            DeviceType::HybridHvGen3,
            DeviceType::AllInOneHybrid,
            DeviceType::ThreePhase,
            DeviceType::ACThreePhase,
        ] {
            assert_eq!(
                (dt.max_charge_slots(), dt.max_discharge_slots()),
                (10, 10),
                "{dt:?}"
            );
        }
        // Not a GivTCP model: HEM's own 2/2 stays.
        assert_eq!(
            (
                DeviceType::Gen3PlusHybrid.max_charge_slots(),
                DeviceType::Gen3PlusHybrid.max_discharge_slots()
            ),
            (2, 2)
        );
    }

    /// GivTCP publishes a Gateway's schedule only while more than one AIO is
    /// online in parallel (`read.py`, `parallel_aio_online_num > 1`); HEM
    /// shows it then and never acts on it (issue #428).
    #[test]
    fn a_gateway_shows_its_schedule_only_in_parallel() {
        assert_eq!(DeviceType::Gateway.shown_slots(0), (0, 0));
        assert_eq!(DeviceType::Gateway.shown_slots(1), (0, 0));
        assert_eq!(DeviceType::Gateway.shown_slots(2), (10, 10));
        assert!(!DeviceType::Gateway.battery_controls_reach_battery());
        // Every other model shows what it has, whatever the AIO count.
        for dt in [
            DeviceType::ACCoupled,
            DeviceType::Gen3Hybrid,
            DeviceType::AllInOne6kW,
        ] {
            assert_eq!(
                dt.shown_slots(0),
                (dt.max_charge_slots(), dt.max_discharge_slots()),
                "{dt:?}"
            );
            assert_eq!(dt.shown_slots(3), dt.shown_slots(0), "{dt:?}");
        }
    }

    /// GivTCP gives Gen 3 the 10-slot map only above ARM firmware 302; on
    /// 300-302 it is a two-slot model (charge 1, discharge 1-2).
    #[test]
    fn gen3_on_firmware_302_or_earlier_is_its_own_type() {
        for (fw, expected) in [
            (300, DeviceType::Gen3HybridLegacyFw),
            (302, DeviceType::Gen3HybridLegacyFw),
            (303, DeviceType::Gen3Hybrid),
            (318, DeviceType::Gen3Hybrid),
            (399, DeviceType::Gen3Hybrid),
        ] {
            assert_eq!(
                DeviceType::Gen1Hybrid.refine_with_arm_fw(0x2001, fw),
                expected,
                "ARM {fw}"
            );
        }
        // Gen 1 / Gen 2 refinement is unchanged.
        assert_eq!(
            DeviceType::Gen1Hybrid.refine_with_arm_fw(0x2001, 252),
            DeviceType::Gen1Hybrid
        );
        assert_eq!(
            DeviceType::Gen1Hybrid.refine_with_arm_fw(0x2001, 852),
            DeviceType::Gen2Hybrid
        );
    }

    /// Only the schedule layout differs: everything else a Gen 3 has, the
    /// early-firmware Gen 3 keeps.
    #[test]
    fn gen3_legacy_firmware_keeps_every_other_gen3_capability() {
        use crate::modbus::registers::EXTENDED_SLOTS_BLOCK;
        let (old, new) = (DeviceType::Gen3HybridLegacyFw, DeviceType::Gen3Hybrid);
        assert_eq!(old.display_name(), new.display_name());
        assert_eq!(old.max_ac_power_w(), new.max_ac_power_w());
        assert_eq!(old.max_battery_power_w(), new.max_battery_power_w());
        assert_eq!(
            old.supports_manual_battery_calibration(),
            new.supports_manual_battery_calibration()
        );
        for fw in [300, 302] {
            assert_eq!(
                old.pause_register_support(fw),
                new.pause_register_support(fw),
                "ARM {fw}"
            );
        }
        assert_eq!(old.polls_ac_config_block(), new.polls_ac_config_block());
        assert_eq!(old.is_batteryless(), new.is_batteryless());
        assert_eq!(old.uses_ac_limit_registers(), new.uses_ac_limit_registers());
        assert_eq!(
            old.uses_three_phase_schedule_slots(),
            new.uses_three_phase_schedule_slots()
        );
        // The schedule is the difference.
        assert!(new.uses_extended_schedule_slots());
        assert!(!old.uses_extended_schedule_slots());
        assert!(!old.supports_gen3_extended());
        assert!(
            !old.extra_poll_blocks()
                .iter()
                .any(|b| b.start == EXTENDED_SLOTS_BLOCK.start),
            "HR 240-299 isn't a schedule on firmware 302 or earlier"
        );
    }

    /// HR 31-32 is charge slot 2 only on the two-slot single-phase map. On
    /// the one-slot models real captures hold constants there (1/4 on AC and
    /// Gen 2, 0/4 on Gen 1), and on the 10-slot models slot 2 lives at HR
    /// 243-244, so a write there could change an unknown setting.
    #[test]
    fn hr_31_32_is_written_only_where_it_is_charge_slot_2() {
        use crate::modbus::registers::{HR_CHARGE_SLOT_2_END, HR_CHARGE_SLOT_2_START};
        for dt in [
            DeviceType::ACCoupled,
            DeviceType::ACCoupledMk2,
            DeviceType::Gen1Hybrid,
            DeviceType::Gen2Hybrid,
            DeviceType::PolarHybrid,
            DeviceType::Gen3HybridLegacyFw,
            DeviceType::Gen3Hybrid,
            DeviceType::AllInOne6kW,
            DeviceType::HybridHvGen3,
            DeviceType::ThreePhase,
            DeviceType::Gateway,
        ] {
            for reg in [HR_CHARGE_SLOT_2_START, HR_CHARGE_SLOT_2_END] {
                assert!(!dt.accepts_write(reg), "{dt:?} must not take HR {reg}");
            }
            // Slot 1 is untouched by the rule.
            assert_eq!(
                dt.accepts_write(94),
                dt.battery_controls_reach_battery(),
                "{dt:?}"
            );
        }
        assert!(DeviceType::Gen3PlusHybrid.accepts_write(HR_CHARGE_SLOT_2_START));
        assert!(DeviceType::Gen3PlusHybrid.accepts_write(HR_CHARGE_SLOT_2_END));
    }

    /// Review of #519: the early-firmware Gen 3 takes the two-slot map's
    /// per-slot rules (no HR 242+, as GivTCP), but nothing says it treats the
    /// HR 116 target differently, so it keeps Gen 3's: honoured without the
    /// HR 20 flag. Only AC-coupled and Gen 1/2 (and the rest of the old
    /// non-10-slot set) gate the target on the flag.
    #[test]
    fn gen3_legacy_firmware_keeps_gen3_charge_target_handling() {
        assert!(DeviceType::Gen3HybridLegacyFw.honours_charge_target_without_flag());
        assert!(DeviceType::Gen3Hybrid.honours_charge_target_without_flag());
        for dt in [
            DeviceType::ACCoupled,
            DeviceType::ACCoupledMk2,
            DeviceType::Gen1Hybrid,
            DeviceType::Gen2Hybrid,
            DeviceType::PolarHybrid,
            DeviceType::Gen3PlusHybrid,
        ] {
            assert!(!dt.honours_charge_target_without_flag(), "{dt:?}");
        }
        for dt in [
            DeviceType::AllInOne6kW,
            DeviceType::HybridHvGen3,
            DeviceType::ThreePhase,
        ] {
            assert!(dt.honours_charge_target_without_flag(), "{dt:?}");
        }
    }
}
