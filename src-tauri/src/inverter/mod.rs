//! Inverter data model and control logic.
//!
//! Houses the inverter data model, register decoding/encoding,
//! periodic polling, and network discovery of GivEnergy inverters.

pub(crate) mod agile;
pub(crate) mod auto_discovery;
pub mod auto_winter;
pub(crate) mod battery_reads;
pub mod calibration;
pub mod charge_cap;
pub(crate) mod cosy;
pub mod daily_report;
pub mod decoder;
pub mod discovery;
pub mod dispatch_charge;
pub mod encoder;
pub mod export_clash;
pub mod export_once;
pub(crate) mod forecast_plan;
#[cfg(test)]
mod givtcp_contract;
pub(crate) mod meter_discovery;
pub mod model;
pub mod native_pause;
pub(crate) mod plan_outcome;
pub(crate) mod plan_rate;
pub(crate) mod plan_replan;
pub mod poll;
pub mod power_limit;
pub mod reconnect;
pub mod sanitizer;
pub mod schedule_reset;
pub mod second_unit;
pub mod soc_watch;
pub(crate) mod solar_position;
pub mod state_machines;
pub mod timed_export_floor;
