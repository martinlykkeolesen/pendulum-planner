// SPDX-License-Identifier: GPL-3.0-only
//! `lce-planner-api` adapter (feature `lce`): runs this planner inside
//! local-control-for-emaldo as the planner id `pendulum`.
//!
//! The host registers it in `app/src/planners.rs` behind its own cargo
//! feature. The host's floor, efficiency and bleed conventions are kept, so
//! the same `PlannerInput` means the same battery to every planner.

use crate::types::{Inputs, Intent, Plan};
use lce_planner_api as api;

pub const ID: &str = "pendulum";

pub struct PendulumPlanner;

fn num(s: &api::Settings, key: &str, default: f64) -> f64 {
    match s.get(key) {
        Some(api::SettingValue::Number(x)) if x.is_finite() => *x,
        _ => default,
    }
}

fn flag(s: &api::Settings, key: &str, default: bool) -> bool {
    match s.get(key) {
        Some(api::SettingValue::Bool(b)) => *b,
        _ => default,
    }
}

fn intent(i: Intent) -> api::Intent {
    match i {
        Intent::Idle => api::Intent::Idle,
        Intent::Charge => api::Intent::Charge,
        Intent::Discharge => api::Intent::Discharge,
        Intent::SelfUse => api::Intent::SelfUse,
        Intent::Hold => api::Intent::Hold,
        Intent::Sleep => api::Intent::Sleep,
    }
}

/// The host's PV strings as one panel plane: summed peak, peak-weighted tilt
/// and azimuth.
fn site(s: &api::Site) -> Option<crate::Site> {
    let peak_kw: f64 = s.pv_strings.iter().map(|p| p.kwp.max(0.0)).sum();
    if peak_kw <= 0.0 {
        return None;
    }
    let w = |f: fn(&api::PvString) -> f64| {
        s.pv_strings.iter().map(|p| f(p) * p.kwp.max(0.0)).sum::<f64>() / peak_kw
    };
    Some(crate::Site {
        lat: s.latitude,
        lon: s.longitude,
        peak_w: peak_kw * 1000.0,
        tilt: w(|p| p.tilt_deg),
        azimuth: w(|p| p.azimuth_deg),
    })
}

/// The host's balancing window. Its SoC band is widened to what the reserved
/// power needs for `endurance_minutes`, as the host's own planner does.
fn balancing(w: &api::BalancingWindow, floor: f64, max: f64, capacity_wh: f64) -> crate::Balancing {
    let hours = w.endurance_minutes.max(1) as f64 / 60.0;
    let pct = |watts: f64| watts.max(0.0) * hours / capacity_wh.max(1.0) * 100.0;
    crate::Balancing {
        start: w.start,
        end: w.end,
        fixed_w: w.fixed_power_w.map(f64::from),
        min_soc_percent: w.min_soc_percent.max(floor + pct(w.up_power_w)),
        max_soc_percent: w.max_soc_percent.min(max - pct(w.down_power_w)),
    }
}

/// Reserved capacity and expected revenue on the slots a window overlaps, as
/// the host annotates its own plans.
fn annotate(p: &mut api::Plan, windows: &[api::BalancingWindow], slot_secs: i64) {
    for s in &mut p.slots {
        for w in windows.iter().filter(|w| w.start < s.start + slot_secs && s.start < w.end) {
            let hours = (w.end.min(s.start + slot_secs) - w.start.max(s.start)) as f64 / 3600.0;
            let (up, down) = (w.up_power_w.max(0.0), w.down_power_w.max(0.0));
            s.reserved_up_w = Some(s.reserved_up_w.unwrap_or(0.0).max(up));
            s.reserved_down_w = Some(s.reserved_down_w.unwrap_or(0.0).max(down));
            let fixed_kw = w.fixed_power_w.map_or(0.0, |f| f64::from(f).abs() / 1000.0);
            s.balancing_revenue_eur += hours
                * (up.max(down) / 1000.0 * w.capacity_eur_per_kw_h.max(0.0)
                    + fixed_kw * w.energy_eur_per_kwh.max(0.0));
        }
    }
    p.balancing_revenue_eur = p.slots.iter().map(|s| s.balancing_revenue_eur).sum();
}

/// `PlannerInput` -> `Inputs`.
pub fn inputs(i: &api::PlannerInput) -> Inputs {
    let s = &i.settings;
    let leg = i.round_trip_eff.clamp(0.25, 1.0).sqrt();
    // The host folds the margin into reserve_percent already
    // (optimizer::planner_floor_percent): floor = reserve - margin.
    let floor_percent = (i.reserve_percent - i.reserve_margin_percent.max(0.0)).clamp(0.0, 100.0);
    Inputs {
        prices: i.prices.clone(),
        pv: i.pv.clone(),
        site: i.site.as_ref().and_then(site),
        pv_fallback_factor: num(s, "pv_fallback_factor", 0.45),
        load: i.load.clone(),
        load_now_w: i.load_now_w,
        // emaldo-local applies its own load margin to the load it passes
        // (`policy.optimizer.load_margin_percent`); a second one here would
        // stack on it.
        load_margin_percent: 0.0,
        soc_percent: i.soc,
        capacity_wh: i.capacity_wh,
        floor_percent,
        max_soc_percent: i.max_soc_percent,
        charge_limit_w: i.charge_limit_w,
        discharge_limit_w: i.discharge_limit_w,
        eff_charge: leg,
        eff_discharge: leg,
        eff_solar: leg,
        // The host's measured standby draw; `idle_cost_w` is its doze setting,
        // which stands in until the draw has been measured.
        bleed_w: if i.self_consumption_w > 0.0 { i.self_consumption_w } else { i.idle_cost_w },
        sleep_min_slots: i.sleep_min_slots,
        no_daylight_sleep: flag(s, "no_daylight_sleep", false),
        asleep_slots: 0,
        wear_per_kwh: i.wear_eur_per_kwh,
        // The host's wear is per kWh moved, either way; its minimum spread is
        // a hurdle for the whole cycle, paid once.
        charge_cost_per_kwh: i.wear_eur_per_kwh + i.min_spread.max(0.0),
        sell_from_battery: i.sell_from_battery,
        pv_routing: i.pv_routing,
        ev_slots: i.ev_slots.clone(),
        forced_idle: i.forced_idle.clone(),
        forced: i.forced.clone(),
        balancing: i
            .balancing
            .iter()
            .map(|w| balancing(w, floor_percent, i.max_soc_percent, i.capacity_wh))
            .collect(),
        estimated_from: i.estimated_from,
        terminal_price: None,
        grid_wh: 20.0,
        option_step_bins: num(s, "option_step_bins", 10.0).round().clamp(5.0, 50.0) as u32,
        now: i.now,
        slot_secs: if i.slot_secs > 0 { i.slot_secs } else { 900 },
    }
}

/// `Plan` -> the host's `Plan`.
pub fn to_api(p: Plan) -> api::Plan {
    api::Plan {
        slots: p
            .slots
            .into_iter()
            .map(|s| api::PlanSlot {
                start: s.start,
                price: s.price,
                pv_w: s.pv_w,
                intent: intent(s.intent),
                power_w: s.power_w,
                estimated: s.estimated,
                ..Default::default()
            })
            .collect(),
        now_power_w: p.now_power_w,
        now_intent: intent(p.now_intent),
        reason: p.reason,
        ..Default::default()
    }
}

impl api::Planner for PendulumPlanner {
    fn id(&self) -> &'static str {
        ID
    }
    fn label(&self) -> &'static str {
        "Pendulum (DP + sleep)"
    }
    fn description(&self) -> &'static str {
        concat!(
            "Plans every quarter-hour with a price for the lowest bill, like Optimal, and also decides ",
            "when to switch the inverters off: it weighs sleep against every other choice ",
            "and counts the standby draw in each quarter-hour. Choose it to have sleep ",
            "planned rather than added to idle hours afterwards. Backtested, not yet run ",
            "on a battery."
        )
    }
    fn plan(&self, input: &api::PlannerInput) -> Result<api::Plan, api::PlannerError> {
        crate::plan(&inputs(input))
            .map(|p| {
                let mut p = to_api(p);
                annotate(&mut p, &input.balancing, input.slot_secs.max(1));
                p
            })
            .ok_or_else(|| api::PlannerError("pendulum: no plan (no prices for the horizon)".into()))
    }
    fn settings(&self) -> Vec<api::SettingSpec> {
        let number = |key: &str, label: &str, help: &str, default: f64, unit: &str, min: f64, max: f64, step: f64, advanced: bool| {
            api::SettingSpec {
                key: key.into(),
                label: label.into(),
                help: help.into(),
                kind: api::SettingKind::Number,
                default: api::SettingValue::Number(default),
                unit: unit.into(),
                min: Some(min),
                max: Some(max),
                step: Some(step),
                options: Vec::new(),
                advanced,
            }
        };
        vec![
            api::SettingSpec {
                key: "no_daylight_sleep".into(),
                label: "No sleep in daylight".into(),
                help: "Never plan inverter sleep while the clear-sky PV is above 1 % of peak.".into(),
                kind: api::SettingKind::Bool,
                default: api::SettingValue::Bool(false),
                unit: String::new(),
                min: None,
                max: None,
                step: None,
                options: Vec::new(),
                advanced: true,
            },
            number(
                "pv_fallback_factor",
                "PV fallback factor",
                "Without a PV forecast: clear-sky PV on the panel plane times this.",
                0.45, "", 0.0, 1.0, 0.05, true,
            ),
            number(
                "option_step_bins",
                "Target step",
                "Charge/discharge targets every this many 20 Wh bins. Fewer is slower and plans no cheaper.",
                10.0, "bins", 5.0, 50.0, 1.0, true,
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use api::Planner;

    fn input() -> api::PlannerInput {
        let now = 1_765_000_800; // a slot boundary
        let prices = (0..96)
            .map(|k| (now + k * 900, if (32..48).contains(&k) { 0.40 } else { 0.10 }, 0.05))
            .collect();
        api::PlannerInput {
            prices,
            pv: Vec::new(),
            load: Vec::new(),
            load_now_w: 500.0,
            soc: 50.0,
            capacity_wh: 15360.0,
            reserve_percent: 12.0,
            reserve_margin_percent: 2.0,
            max_soc_percent: 95.0,
            charge_limit_w: 9500.0,
            discharge_limit_w: 10000.0,
            round_trip_eff: 0.92,
            min_spread: 0.0,
            wear_eur_per_kwh: 0.0,
            self_consumption_w: 190.0,
            sell_from_battery: false,
            pv_routing: false,
            forced_idle: Vec::new(),
            forced: Vec::new(),
            balancing: Vec::new(),
            ev_slots: Vec::new(),
            now,
            slot_secs: 900,
            sleep_min_slots: 0,
            idle_cost_w: 0.0,
            history: Vec::new(),
            estimated_from: None,
            pv_raw: Vec::new(),
            site: None,
            state_dir: None,
            settings: api::Settings::new(),
        }
    }

    #[test]
    fn host_conventions() {
        let i = inputs(&input());
        assert_eq!(i.floor_percent, 10.0);
        assert!((i.eff_charge - 0.92f64.sqrt()).abs() < 1e-12);
        assert_eq!(i.bleed_w, 190.0);
        assert_eq!(i.option_step_bins, 10);
    }

    #[test]
    fn a_cycle_must_clear_the_hosts_minimum_profit_and_wear_both_ways() {
        // 0.10 in, 0.40 out: 0.30 less the losses is left for a cycle.
        let charges = |min_spread: f64, wear: f64| {
            let mut i = input();
            (i.soc, i.min_spread, i.wear_eur_per_kwh) = (10.0, min_spread, wear);
            i.self_consumption_w = 0.0; // the bleed is served without wear
            let p = PendulumPlanner.plan(&i).expect("plan");
            p.slots.iter().any(|s| s.intent == api::Intent::Charge)
        };
        assert!(charges(0.0, 0.0) && charges(0.20, 0.0) && charges(0.0, 0.10));
        assert!(!charges(0.35, 0.0) && !charges(0.0, 0.20));
    }

    #[test]
    fn plans_through_the_trait() {
        let p = PendulumPlanner.plan(&input()).expect("plan");
        assert_eq!(p.slots.len(), 96);
        assert!(p.slots.windows(2).all(|w| w[0].start < w[1].start));
        // The dear block is served from the pack.
        assert!(p.slots[32..48].iter().any(|s| s.intent == api::Intent::Discharge));
    }

    fn window(i: &api::PlannerInput, from: i64, slots: i64, kind: &str, up: f64, down: f64) -> api::BalancingWindow {
        api::BalancingWindow {
            start: i.now + from * 900,
            end: i.now + (from + slots) * 900,
            kind: kind.into(),
            up_power_w: up,
            down_power_w: down,
            capacity_eur_per_kw_h: 0.02,
            min_soc_percent: 10.0,
            max_soc_percent: 95.0,
            endurance_minutes: 60,
            ..Default::default()
        }
    }

    #[test]
    fn a_scheduled_block_is_charged_for_and_delivered() {
        // Pack at the floor, selling off: mFRR up still needs 2 x 3 kW x 15 min.
        let mut i = input();
        i.soc = 10.0;
        let mut w = window(&i, 20, 2, "mfrr-up", 3000.0, 0.0);
        w.fixed_power_w = Some(-3000);
        i.balancing = vec![w];
        let p = PendulumPlanner.plan(&i).expect("plan");
        for s in &p.slots[20..22] {
            assert!((s.power_w + 3000.0).abs() < 1.0, "{s:?}");
            assert_eq!(s.reserved_up_w, Some(3000.0));
        }
        assert!(p.slots[22].reserved_up_w.is_none());
        assert!((p.balancing_revenue_eur - 3.0 * 0.5 * 0.02).abs() < 1e-9);
        assert!(api::validate(&p, &i).is_ok());
    }

    #[test]
    fn a_reservation_keeps_its_energy_and_room() {
        // The dear block (slots 32-47) would empty the pack before slot 48.
        let mut i = input();
        i.load_now_w = 3000.0;
        let soc_at = |i: &api::PlannerInput, k: usize| crate::plan(&inputs(i)).unwrap().slots[k].soc_end_percent;
        let free = soc_at(&i, 47);
        i.balancing = vec![window(&i, 48, 8, "fcr-n", 3000.0, 3000.0)];
        let (lo, hi) = (10.0 + 3000.0 / 153.6, 95.0 - 3000.0 / 153.6);
        assert!(free < lo - 1.0, "the window must matter: {free}");
        for k in 47..56 {
            let soc = soc_at(&i, k);
            assert!((lo - 0.2..=hi + 0.2).contains(&soc), "slot {k}: {soc}");
        }
    }

    #[test]
    fn awake_in_and_just_before_a_window_and_asleep_elsewhere() {
        let mut i = input();
        i.prices.iter_mut().for_each(|p| p.1 = 0.2);
        i.soc = 40.0;
        i.sleep_min_slots = 4;
        i.balancing = vec![window(&i, 40, 4, "fcr-d up", 1000.0, 0.0)];
        let p = PendulumPlanner.plan(&i).expect("plan");
        assert!(p.slots[38..44].iter().all(|s| s.intent != api::Intent::Sleep));
        assert!(p.slots.iter().any(|s| s.intent == api::Intent::Sleep));
    }

    #[test]
    fn an_impossible_window_still_gives_a_plan() {
        let mut i = input();
        i.soc = 10.0;
        let mut w = window(&i, 0, 8, "mfrr-up", 9000.0, 0.0);
        w.fixed_power_w = Some(-9000);
        w.min_soc_percent = 90.0;
        w.max_soc_percent = 20.0;
        i.balancing = vec![w];
        let p = PendulumPlanner.plan(&i).expect("plan");
        assert!(api::validate(&p, &i).is_ok());
    }

    #[test]
    fn the_hosts_load_margin_is_not_applied_twice() {
        assert!(PendulumPlanner.settings().iter().all(|x| x.key != "load_margin_percent"));
        let mut pin = input();
        pin.settings
            .insert("load_margin_percent".to_string(), api::SettingValue::Number(20.0));
        assert_eq!(inputs(&pin).load_margin_percent, 0.0);
    }

    #[test]
    fn settings_resolve() {
        let specs = PendulumPlanner.settings();
        let r = api::resolve_settings(&specs, None);
        assert_eq!(r.len(), specs.len());
    }
}
