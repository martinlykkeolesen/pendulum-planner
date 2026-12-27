// SPDX-License-Identifier: GPL-3.0-only
// Backtest harness: one JSON request per stdin line (the request shape of the
// emaldo-local harness, plus optional per-leg efficiencies and pv_routing),
// one JSON plan per stdout line.

use serde::Deserialize;
use std::io::{self, BufRead, Write};

#[derive(Deserialize)]
struct Req {
    prices: Vec<(i64, f64, f64)>,
    #[serde(default)]
    pv: Vec<(i64, f64)>,
    #[serde(default)]
    load: Vec<(i64, f64)>,
    load_now_w: f64,
    soc: f64,
    capacity_wh: f64,
    reserve_percent: f64,
    #[serde(default)]
    reserve_margin_percent: f64,
    max_soc_percent: f64,
    charge_limit_w: f64,
    discharge_limit_w: f64,
    round_trip_eff: f64,
    #[serde(default)]
    eff_charge: Option<f64>,
    #[serde(default)]
    eff_discharge: Option<f64>,
    #[serde(default)]
    eff_solar: Option<f64>,
    #[serde(default)]
    wear_eur_per_kwh: f64,
    #[serde(default)]
    self_consumption_w: f64,
    #[serde(default)]
    ev_slots: Vec<i64>,
    #[serde(default)]
    sell_from_battery: bool,
    #[serde(default)]
    pv_routing: bool,
    #[serde(default)]
    grid_wh: Option<f64>,
    #[serde(default)]
    sleep_min_slots: u32,
    #[serde(default)]
    load_margin_percent: f64,
    #[serde(default)]
    site: Option<pendulum_planner::Site>,
    #[serde(default)]
    no_daylight_sleep: bool,
    now: i64,
    slot_secs: i64,
}

fn main() {
    let routing_env = std::env::var("EP_PV_ROUTING").map(|v| v == "1").unwrap_or(false);
    let stdin = io::stdin();
    let mut out = io::BufWriter::new(io::stdout().lock());
    for line in stdin.lock().lines() {
        let line = line.expect("stdin");
        if line.trim().is_empty() {
            continue;
        }
        let r: Req = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                writeln!(out, "{{\"error\":{}}}", serde_json::to_string(&e.to_string()).unwrap()).unwrap();
                out.flush().unwrap();
                continue;
            }
        };
        let leg = r.round_trip_eff.clamp(0.25, 1.0).sqrt();
        let inp = pendulum_planner::Inputs {
            prices: r.prices,
            pv: r.pv,
            load: r.load,
            load_now_w: r.load_now_w,
            load_margin_percent: r.load_margin_percent,
            site: r.site,
            no_daylight_sleep: r.no_daylight_sleep,
            pv_fallback_factor: 0.45,
            soc_percent: r.soc,
            capacity_wh: r.capacity_wh,
            floor_percent: r.reserve_percent + r.reserve_margin_percent,
            max_soc_percent: r.max_soc_percent,
            charge_limit_w: r.charge_limit_w,
            discharge_limit_w: r.discharge_limit_w,
            eff_charge: r.eff_charge.unwrap_or(leg),
            eff_discharge: r.eff_discharge.unwrap_or(leg),
            eff_solar: r.eff_solar.unwrap_or(leg),
            bleed_w: r.self_consumption_w,
            sleep_min_slots: r.sleep_min_slots,
            asleep_slots: 0,
            wear_per_kwh: r.wear_eur_per_kwh,
            charge_cost_per_kwh: 0.0,
            sell_from_battery: r.sell_from_battery,
            pv_routing: r.pv_routing || routing_env,
            ev_slots: r.ev_slots,
            forced_idle: Vec::new(),
            forced: Vec::new(),
            balancing: Vec::new(),
            estimated_from: None,
            terminal_price: None,
            grid_wh: r.grid_wh.unwrap_or(20.0),
            option_step_bins: std::env::var("EP_OPTION_STEP").ok().and_then(|v| v.parse().ok()).unwrap_or(10),
            now: r.now,
            slot_secs: r.slot_secs,
        };
        match pendulum_planner::plan(&inp) {
            Some(p) => writeln!(out, "{}", serde_json::to_string(&p).unwrap()).unwrap(),
            None => writeln!(out, "{{\"error\":\"no plan\"}}").unwrap(),
        }
        out.flush().unwrap();
    }
}
