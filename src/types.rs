// SPDX-License-Identifier: GPL-3.0-only

use serde::{Deserialize, Serialize};

/// What the battery should do in a slot. Same names as emaldo-local's
/// `Intent` (`lce-planner-api`), so a plan converts one to one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Intent {
    #[default]
    Idle,
    Charge,
    Discharge,
    /// Store PV surplus, never grid energy (a grid top-up is `Charge`).
    /// `power_w` is the planned store from the forecast; the host should store
    /// the measured surplus. At 0 W: without `pv_routing`, store whatever
    /// surplus comes; with it, a planned PV export.
    SelfUse,
    Hold,
    /// Inverters off: no bleed, no battery flow, no PV (the MPPT is off); the
    /// house runs from the grid. Planned in runs of at least
    /// `Inputs::sleep_min_slots`.
    Sleep,
}

fn d_grid_wh() -> f64 {
    20.0
}
fn d_pv_fallback() -> f64 {
    0.45
}
fn d_step() -> u32 {
    10
}
fn d_eff() -> f64 {
    0.959
}

/// Everything the planner needs. Units: W, Wh, %, prices per kWh in one
/// currency, UNIX seconds.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Inputs {
    /// (start, import price, export price) per slot.
    pub prices: Vec<(i64, f64, f64)>,
    /// (start, PV W) forecast; may be empty.
    #[serde(default)]
    pub pv: Vec<(i64, f64)>,
    /// Site for the fallback PV estimate, used only when `pv` is empty.
    #[serde(default)]
    pub site: Option<crate::clearsky::Site>,
    /// Fallback PV = clear-sky power on the panel plane × this.
    #[serde(default = "d_pv_fallback")]
    pub pv_fallback_factor: f64,
    /// (start, house load W) forecast; may be empty (uses `load_now_w`).
    #[serde(default)]
    pub load: Vec<(i64, f64)>,
    #[serde(default)]
    pub load_now_w: f64,
    /// Plan for this much more house load than the forecast, %.
    #[serde(default)]
    pub load_margin_percent: f64,
    pub soc_percent: f64,
    pub capacity_wh: f64,
    /// Lowest planned SoC (reserve + margin), %.
    pub floor_percent: f64,
    pub max_soc_percent: f64,
    pub charge_limit_w: f64,
    pub discharge_limit_w: f64,
    /// Per-leg efficiencies: grid charge, discharge, PV (DC) charge.
    #[serde(default = "d_eff")]
    pub eff_charge: f64,
    #[serde(default = "d_eff")]
    pub eff_discharge: f64,
    #[serde(default = "d_eff")]
    pub eff_solar: f64,
    /// Housekeeping bleed, W: drains the pack in every awake slot. At the
    /// floor it is bought from the grid (the host holds the floor).
    #[serde(default)]
    pub bleed_w: f64,
    /// Plan inverter sleep in runs of at least this many slots; 0 = never.
    #[serde(default)]
    pub sleep_min_slots: u32,
    /// With a `site`: no sleep while the clear-sky PV is above 1 % of peak.
    /// Asleep, the host cannot see PV the forecast missed.
    #[serde(default)]
    pub no_daylight_sleep: bool,
    /// The inverters are asleep now and have been for this many slots
    /// (0 = awake). A run shorter than `sleep_min_slots` continues, until a
    /// slot that forbids sleep.
    #[serde(default)]
    pub asleep_slots: u32,
    /// Cost per kWh discharged (wear), same currency as the prices.
    #[serde(default)]
    pub wear_per_kwh: f64,
    /// Cost per kWh charged, from the grid or PV: wear on the way in, and a
    /// minimum profit a cycle must clear. Steers the choice; not in
    /// `Plan::cost`.
    #[serde(default)]
    pub charge_cost_per_kwh: f64,
    #[serde(default)]
    pub sell_from_battery: bool,
    /// The host exports PV in a SelfUse slot at 0 W instead of storing it.
    #[serde(default)]
    pub pv_routing: bool,
    #[serde(default)]
    pub ev_slots: Vec<i64>,
    #[serde(default)]
    pub forced_idle: Vec<i64>,
    /// Slot starts the schedule forces to "charge to N %" (byte 1..=100) or
    /// "discharge to N %" (129..=255). The host runs them at full power up
    /// to the target; the DP takes that as given and plans around it.
    #[serde(default)]
    pub forced: Vec<(i64, u8)>,
    /// Grid-balancing commitments (FCR / mFRR) to plan around.
    #[serde(default)]
    pub balancing: Vec<Balancing>,
    #[serde(default)]
    pub estimated_from: Option<i64>,
    /// Value of a kWh left at the horizon end (before the discharge loss).
    /// None: the horizon's mean import price.
    #[serde(default)]
    pub terminal_price: Option<f64>,
    /// State bin, Wh.
    #[serde(default = "d_grid_wh")]
    pub grid_wh: f64,
    /// Charge and discharge targets are every this many bins (plus the exact
    /// full-power, PV-surplus and house-sized options). 1 = every bin; 10
    /// is over 5x faster and plans as cheap on a year of requests.
    #[serde(default = "d_step")]
    pub option_step_bins: u32,
    pub now: i64,
    pub slot_secs: i64,
}

/// A grid-balancing commitment. The host delivers it whatever the plan says;
/// the plan has the energy and the room ready, and the inverters on.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Balancing {
    pub start: i64,
    pub end: i64,
    /// Scheduled delivery, W (+ charge, - discharge). None: the grid frequency
    /// decides, so only the SoC band below is planned for.
    #[serde(default)]
    pub fixed_w: Option<f64>,
    /// SoC to stay within from the window's start to its end, %.
    pub min_soc_percent: f64,
    pub max_soc_percent: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PlanSlot {
    pub start: i64,
    /// Import price.
    pub price: f64,
    pub pv_w: f64,
    pub intent: Intent,
    /// Planned battery power, W (+ charge, AC side).
    pub power_w: f64,
    pub estimated: bool,
    pub soc_end_percent: f64,
    pub import_wh: f64,
    pub export_wh: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Plan {
    pub slots: Vec<PlanSlot>,
    pub now_intent: Intent,
    pub now_power_w: i32,
    pub reason: String,
    /// Planned cost of the slots, without the terminal credit.
    pub cost: f64,
}
