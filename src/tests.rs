// SPDX-License-Identifier: GPL-3.0-only

use crate::{plan, Inputs, Intent};

const T0: i64 = 1_767_225_600; // 2026-01-01 00:00 UTC
const SLOT: i64 = 900;

/// 15.36 kWh pack, floor 10 %, 9.5 kW / 10.8 kW, no bleed, flat 500 W house,
/// no PV, selling off. `prices` are import prices; export = 0.1 × import.
fn base(prices: &[f64]) -> Inputs {
    Inputs {
        prices: prices.iter().enumerate().map(|(i, p)| (T0 + i as i64 * SLOT, *p, 0.1 * p)).collect(),
        pv: vec![],
        load: vec![],
        load_now_w: 500.0,
        load_margin_percent: 0.0,
        site: None,
        no_daylight_sleep: false,
        pv_fallback_factor: 0.45,
        soc_percent: 50.0,
        capacity_wh: 15_360.0,
        floor_percent: 10.0,
        max_soc_percent: 100.0,
        charge_limit_w: 9_500.0,
        discharge_limit_w: 10_800.0,
        eff_charge: 0.959,
        eff_discharge: 0.959,
        eff_solar: 0.959,
        bleed_w: 0.0,
        sleep_min_slots: 0,
        asleep_slots: 0,
        wear_per_kwh: 0.0,
        charge_cost_per_kwh: 0.0,
        sell_from_battery: false,
        pv_routing: false,
        ev_slots: vec![],
        forced_idle: vec![],
        forced: vec![],
        balancing: vec![],
        estimated_from: None,
        terminal_price: Some(0.0),
        grid_wh: 20.0,
        option_step_bins: 10,
        now: T0,
        slot_secs: SLOT,
    }
}

fn pv(inp: &mut Inputs, w: &[f64]) {
    inp.pv = w.iter().enumerate().map(|(i, v)| (T0 + i as i64 * SLOT, *v)).collect();
}

#[test]
fn charges_cheap_and_serves_the_house_when_dear() {
    let mut p = vec![0.5; 8];
    p.extend(vec![3.0; 8]);
    let mut inp = base(&p);
    inp.soc_percent = 10.0;
    let plan = plan(&inp).unwrap();
    assert!(plan.slots[..8].iter().any(|s| s.intent == Intent::Charge));
    for s in &plan.slots[8..] {
        assert_eq!(s.intent, Intent::Discharge, "{s:?}");
        // Selling off: exactly the house, nothing exported.
        // Within the state grid and the option step.
        assert!((s.power_w + 500.0).abs() < 15.0, "{s:?}");
        assert!(s.export_wh < 1e-6 && s.import_wh < 5.0, "{s:?}");
    }
}

#[test]
fn never_exports_from_the_battery_with_selling_off() {
    let mut p = vec![0.2; 4];
    p.extend(vec![5.0; 4]);
    let mut inp = base(&p);
    inp.soc_percent = 100.0;
    let plan = plan(&inp).unwrap();
    assert!(plan.slots.iter().all(|s| s.export_wh < 1e-6));
}

#[test]
fn sells_with_selling_on_when_export_pays() {
    let mut inp = base(&[0.2, 0.2, 4.0, 4.0]);
    inp.sell_from_battery = true;
    for p in inp.prices.iter_mut() {
        p.2 = p.1; // export = import
    }
    inp.soc_percent = 100.0;
    let plan = plan(&inp).unwrap();
    assert!(plan.slots[2].power_w < -5_000.0, "{:?}", plan.slots[2]);
    assert!(plan.slots[2].export_wh > 1_000.0);
}

#[test]
fn the_floor_holds() {
    let mut inp = base(&[5.0; 32]);
    inp.soc_percent = 30.0;
    let plan = plan(&inp).unwrap();
    assert!(plan.slots.iter().all(|s| s.soc_end_percent >= 10.0 - 1e-9));
    assert!((plan.slots.last().unwrap().soc_end_percent - 10.0).abs() < 0.2);
}

#[test]
fn a_bleeding_pack_plans_as_well_on_the_coarse_grid_as_on_a_fine_one() {
    // The cheapest path into a bin is the emptiest one; kept by cost alone it
    // costs up to a bin of energy every slot.
    let (mut coarse, mut fine) = (0.0, 0.0);
    for day in 0..6 {
        let r = |i: usize| ((i * 7919 + day * 104_729) % 97) as f64 / 97.0 - 0.5;
        let price = |i: usize| 2.0 + (i as f64 / 13.0).sin() + 0.6 * r(i);
        let mut inp = base(&(0..144).map(price).collect::<Vec<_>>());
        inp.load = (0..144).map(|i| (T0 + i as i64 * SLOT, 5_000.0 + 3_000.0 * r(i + 31))).collect();
        inp.bleed_w = 190.0;
        coarse += plan(&inp).unwrap().cost;
        (inp.grid_wh, inp.option_step_bins) = (4.0, 50);
        fine += plan(&inp).unwrap().cost;
    }
    println!("coarse {coarse} fine {fine}");
    assert!(coarse < fine * 1.0001, "{coarse} vs {fine}");
}

#[test]
fn rest_is_zero_watts_with_a_bleed() {
    // Flat prices, no house load: nothing to gain, so every slot rests at
    // 0 W while the bleed drains the pack. A token charge must not look
    // cheaper because it "avoids" the bleed.
    let mut inp = base(&[1.0; 16]);
    inp.load_now_w = 0.0;
    inp.bleed_w = 200.0;
    inp.soc_percent = 80.0;
    let plan = plan(&inp).unwrap();
    for s in &plan.slots {
        assert_eq!(s.intent, Intent::Idle, "{s:?}");
        assert_eq!(s.power_w, 0.0);
    }
    let drop = 80.0 - plan.slots.last().unwrap().soc_end_percent;
    let expect = 200.0 * 4.0 / 15_360.0 * 100.0;
    assert!((drop - expect).abs() < 0.2, "drop {drop} expect {expect}");
}

#[test]
fn routing_off_stores_pv_first() {
    // Morning PV at a high export price, midday PV at zero: the firmware
    // stores the morning PV anyway.
    let mut inp = base(&[2.0, 2.0, 0.0, 0.0, 0.0, 0.0, 3.0, 3.0]);
    for p in inp.prices.iter_mut() {
        p.2 = p.1;
    }
    inp.soc_percent = 70.0;
    inp.load = (0..8).map(|i| (T0 + i * SLOT, if i >= 6 { 10_000.0 } else { 0.0 })).collect();
    pv(&mut inp, &[6_000.0, 6_000.0, 6_000.0, 6_000.0, 6_000.0, 6_000.0, 0.0, 0.0]);
    let plan = plan(&inp).unwrap();
    assert!(plan.slots[0].power_w > 5_000.0, "{:?}", plan.slots[0]);
    assert!(plan.slots[0].export_wh < 1.0);
}

#[test]
fn routing_on_exports_the_dear_morning_and_stores_at_midday() {
    // Six evening slots at 10 kW need a full pack. Morning PV sells at 2.0;
    // midday PV sells at 0 and fills the room on its own.
    let mut p = vec![2.0, 2.0, 0.5, 0.5, 0.5, 0.5];
    p.extend(vec![3.0; 6]);
    let mut inp = base(&p);
    for (i, p) in inp.prices.iter_mut().enumerate() {
        p.2 = if (2..6).contains(&i) { 0.0 } else { p.1 };
    }
    inp.soc_percent = 70.0;
    inp.load = (0..12).map(|i| (T0 + i * SLOT, if i >= 6 { 10_000.0 } else { 0.0 })).collect();
    inp.pv_routing = true;
    pv(&mut inp, &[6_000.0, 6_000.0, 6_000.0, 6_000.0, 6_000.0, 6_000.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    let plan = plan(&inp).unwrap();
    for s in &plan.slots[..2] {
        assert_eq!(s.intent, Intent::SelfUse, "{s:?}");
        assert_eq!(s.power_w, 0.0, "{s:?}");
        assert!(s.export_wh > 1_400.0, "{s:?}");
    }
    let stored: f64 = plan.slots[2..6].iter().map(|s| s.power_w.max(0.0)).sum();
    assert!(stored > 6_000.0, "midday stores {stored}");
    assert!(plan.slots[5].soc_end_percent > 99.0, "{:?}", plan.slots[5]);
}

#[test]
fn routing_on_never_costs_more_than_routing_off() {
    let prices = [1.5, 1.2, 0.3, 0.1, 0.0, 0.2, 0.8, 2.5, 3.0, 2.0];
    let pvw = [2_000.0, 4_000.0, 6_000.0, 7_000.0, 7_000.0, 5_000.0, 2_000.0, 0.0, 0.0, 0.0];
    let mut off = base(&prices);
    pv(&mut off, &pvw);
    off.terminal_price = None;
    let mut on = off.clone();
    on.pv_routing = true;
    let a = plan(&off).unwrap().cost;
    let b = plan(&on).unwrap().cost;
    assert!(b <= a + 1e-6, "on {b} off {a}");
}

#[test]
fn ev_slots_get_no_discharge_but_may_charge() {
    let mut inp = base(&[0.2, 3.0, 3.0, 3.0]);
    inp.ev_slots = vec![T0 + SLOT];
    inp.soc_percent = 50.0;
    let plan = plan(&inp).unwrap();
    assert_ne!(plan.slots[1].intent, Intent::Discharge);
    assert_eq!(plan.slots[2].intent, Intent::Discharge);
}

#[test]
fn forced_idle_rests() {
    let mut inp = base(&[0.2, 3.0]);
    inp.forced_idle = vec![T0, T0 + SLOT];
    let plan = plan(&inp).unwrap();
    assert!(plan.slots.iter().all(|s| s.power_w == 0.0));
}

#[test]
fn forced_slots_are_simulated_and_planned_around() {
    // Cheap first half, dear second half; selling off.
    let mut p = vec![0.5; 16];
    p.extend(vec![3.0; 16]);
    let mut inp = base(&p);
    // Discharge to 20 % in slot 0; charge to 100 % in slot 20 (dear).
    inp.forced = vec![(T0, 236), (T0 + 20 * SLOT, 100)];
    let forced = plan(&inp).unwrap();
    assert_eq!(forced.slots[0].intent, Intent::Discharge, "{}", forced.reason);
    // Full power for one slot: 2.7 kWh of 15.36, from 50 % to about 32 %.
    let soc0 = forced.slots[0].soc_end_percent;
    assert!(soc0 > 20.0 && soc0 < 33.0, "{soc0}");
    assert_eq!(forced.slots[20].intent, Intent::Charge, "{}", forced.reason);
    // Full power at slot 20: 2.4 kWh, about 15 points.
    let rise = forced.slots[20].soc_end_percent - forced.slots[19].soc_end_percent;
    assert!(rise > 14.0, "{rise}");
    // A 30 % pack covers the dear half (2 kWh of house load) by itself.
    // Emptied to the floor in slot 0, it must buy that in the cheap half.
    let mut low = base(&p);
    low.soc_percent = 30.0;
    let plain = plan(&low).unwrap();
    low.forced = vec![(T0, 246)];
    let emptied = plan(&low).unwrap();
    let bought = |p: &crate::types::Plan| p.slots[1..16].iter().map(|s| s.import_wh).sum::<f64>();
    assert!(bought(&emptied) > bought(&plain) + 1500.0, "{} vs {}", bought(&emptied), bought(&plain));
}

#[test]
fn past_slots_are_dropped_and_now_is_reported() {
    let mut inp = base(&[0.2, 3.0, 3.0]);
    inp.now = T0 + SLOT + 60;
    let plan = plan(&inp).unwrap();
    assert_eq!(plan.slots.len(), 2);
    assert_eq!(plan.now_intent, Intent::Discharge);
    assert_eq!(plan.now_power_w, -500);
}

#[test]
fn routing_off_labels_rest_with_pv_self_use() {
    // Forecast PV below the house load: no surplus to plan. Without routing
    // the slot is SelfUse at 0 W, so the host stores a surplus the forecast
    // missed; with routing it stays Idle (0 W exports).
    let mut inp = base(&[1.0, 1.0]);
    inp.soc_percent = 10.0; // at the floor: nothing to discharge
    pv(&mut inp, &[300.0, 0.0]);
    let off = plan(&inp).unwrap();
    assert_eq!(off.slots[0].intent, Intent::SelfUse);
    assert_eq!(off.slots[0].power_w, 0.0);
    assert_eq!(off.slots[1].intent, Intent::Idle);
    inp.pv_routing = true;
    let on = plan(&inp).unwrap();
    assert_eq!(on.slots[0].intent, Intent::Idle);
}

fn sleep_runs(plan: &crate::Plan) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut i = 0;
    while i < plan.slots.len() {
        if plan.slots[i].intent == Intent::Sleep {
            let j = (i..plan.slots.len()).find(|&j| plan.slots[j].intent != Intent::Sleep).unwrap_or(plan.slots.len());
            runs.push((i, j));
            i = j;
        } else {
            i += 1;
        }
    }
    runs
}

#[test]
fn sleeps_through_a_flat_night_with_a_bleed() {
    // Flat prices, no PV: discharging gains nothing, and awake the pack bleeds
    // 200 W. Asleep it keeps its energy and the house runs from the grid.
    let mut inp = base(&[1.0; 16]);
    inp.bleed_w = 200.0;
    inp.terminal_price = None;
    inp.sleep_min_slots = 4;
    let plan = plan(&inp).unwrap();
    assert!(plan.slots.iter().all(|s| s.intent == Intent::Sleep), "{}", plan.reason);
    assert!((plan.slots.last().unwrap().soc_end_percent - 50.0).abs() < 0.2);
    assert!(plan.slots.iter().all(|s| (s.import_wh - 125.0).abs() < 1e-6));
}

#[test]
fn sleep_runs_last_at_least_the_minimum() {
    // A dear slot every third slot tempts two-slot naps between them.
    let p: Vec<f64> = (0..24).map(|i| if i % 3 == 2 { 3.0 } else { 1.0 }).collect();
    let mut inp = base(&p);
    inp.bleed_w = 200.0;
    inp.terminal_price = None;
    inp.sleep_min_slots = 4;
    let plan = plan(&inp).unwrap();
    for (i, j) in sleep_runs(&plan) {
        assert!(j - i >= 4, "run {i}..{j}: {}", plan.reason);
    }
    inp.sleep_min_slots = 0;
    assert!(crate::plan(&inp).unwrap().slots.iter().all(|s| s.intent != Intent::Sleep));
}

#[test]
fn stays_awake_for_pv_surplus() {
    // A sleeping inverter harvests no PV: the sunny slots stay awake.
    let mut inp = base(&[1.0; 12]);
    inp.bleed_w = 200.0;
    inp.terminal_price = None;
    inp.sleep_min_slots = 2;
    pv(&mut inp, &[0.0, 0.0, 0.0, 0.0, 3_000.0, 3_000.0, 3_000.0, 3_000.0, 0.0, 0.0, 0.0, 0.0]);
    let plan = plan(&inp).unwrap();
    for s in &plan.slots[4..8] {
        assert_ne!(s.intent, Intent::Sleep, "{s:?}");
    }
    assert_eq!(plan.slots[0].intent, Intent::Sleep, "{}", plan.reason);
}

#[test]
fn a_short_run_already_started_goes_on() {
    // Asleep for 1 of 4 slots: the next 3 sleep even though slot 0 is dear.
    let mut inp = base(&[3.0, 3.0, 3.0, 3.0, 3.0, 3.0]);
    inp.sleep_min_slots = 4;
    inp.asleep_slots = 1;
    let plan = plan(&inp).unwrap();
    for s in &plan.slots[..3] {
        assert_eq!(s.intent, Intent::Sleep, "{s:?}");
    }
    assert_eq!(plan.slots[3].intent, Intent::Discharge, "{}", plan.reason);
}

#[test]
fn at_the_floor_the_bleed_is_bought() {
    let mut inp = base(&[1.0; 4]);
    inp.soc_percent = 10.0;
    inp.bleed_w = 200.0;
    let plan = plan(&inp).unwrap();
    let expect = 125.0 + 50.0 / 0.959;
    for s in &plan.slots {
        assert!((s.import_wh - expect).abs() < 1.0, "{s:?}");
        assert!((s.soc_end_percent - 10.0).abs() < 1e-6);
    }
}

#[test]
fn load_margin_plans_for_more_house_load() {
    // Cheap now, dear later: the pack is charged for the evening house load.
    let mut p = vec![0.5; 8];
    p.extend(vec![3.0; 16]);
    let mut inp = base(&p);
    inp.soc_percent = 10.0;
    let charged = |inp: &Inputs| plan(inp).unwrap().slots[..8].iter().map(|s| s.power_w.max(0.0)).sum::<f64>();
    let plain = charged(&inp);
    inp.load_margin_percent = 20.0;
    let more = charged(&inp);
    assert!(more > plain * 1.1, "{plain} {more}");
}

#[test]
fn clear_sky_stands_in_for_a_missing_pv_forecast() {
    // A June day from 00:00 UTC: with a site and no PV forecast the plan
    // expects PV at midday, none at night.
    let t0 = 1_782_000_000;
    let mut inp = base(&[1.0; 96]);
    inp.prices = (0..96).map(|i| (t0 + i * SLOT, 1.0, 0.1)).collect();
    inp.now = t0;
    inp.site = Some(crate::Site { lat: 55.0, lon: 10.0, peak_w: 8_000.0, tilt: 25.0, azimuth: 180.0 });
    let plan = plan(&inp).unwrap();
    assert_eq!(plan.slots[0].pv_w, 0.0);
    assert!(plan.slots[45].pv_w > 2_500.0, "{:?}", plan.slots[45]);
    assert!(plan.reason.contains("clear-sky"));
    // A host forecast wins.
    inp.pv = vec![(t0, 100.0)];
    assert!(plan_reason(&inp).contains("pv=host"));
}

fn plan_reason(inp: &Inputs) -> String {
    plan(inp).unwrap().reason
}

#[test]
fn no_daylight_sleep_keeps_the_day_awake() {
    // A flat-price June day with no PV forecast but a site: sleep is planned
    // only outside daylight.
    let t0 = 1_782_000_000;
    let mut inp = base(&[1.0; 96]);
    inp.prices = (0..96).map(|i| (t0 + i * SLOT, 1.0, 0.1)).collect();
    inp.now = t0;
    inp.bleed_w = 190.0;
    inp.sleep_min_slots = 4;
    inp.pv = vec![(t0, 0.0)];
    inp.site = Some(crate::Site { lat: 55.0, lon: 10.0, peak_w: 8_000.0, tilt: 25.0, azimuth: 180.0 });
    let plan_all = plan(&inp).unwrap();
    assert!(plan_all.slots[45].intent == Intent::Sleep);
    inp.no_daylight_sleep = true;
    let plan = plan(&inp).unwrap();
    assert!(plan.slots[45].intent != Intent::Sleep);
    assert!(plan.slots[0].intent == Intent::Sleep);
}

#[test]
fn forced_idle_stores_no_pv() {
    // The host holds 0 W there, so the surplus is exported, with or without
    // PV routing, and the plan must not count on that energy later.
    for pv_routing in [false, true] {
        let mut inp = base(&[1.0; 8]);
        inp.load_now_w = 300.0;
        inp.pv_routing = pv_routing;
        pv(&mut inp, &[5_000.0; 8]);
        inp.forced_idle = (0..4).map(|k| T0 + k * SLOT).collect();
        let plan = plan(&inp).unwrap();
        for s in &plan.slots[..4] {
            assert_eq!((s.intent, s.power_w), (Intent::Idle, 0.0));
            assert!((s.soc_end_percent - 50.0).abs() < 1e-6, "{s:?}");
            assert!((s.export_wh - 1_175.0).abs() < 1e-6, "{s:?}");
        }
    }
}

#[test]
fn a_reached_charge_target_stores_no_pv() {
    let mut inp = base(&[1.0; 4]);
    inp.soc_percent = 60.0;
    pv(&mut inp, &[4_000.0; 4]);
    inp.forced = vec![(T0, 50)];
    let s = &plan(&inp).unwrap().slots[0];
    assert_eq!((s.intent, s.power_w), (Intent::Idle, 0.0));
}

#[test]
fn a_scheduled_charge_block_keeps_its_power_in_the_sun() {
    let mut inp = base(&[1.0; 4]);
    pv(&mut inp, &[6_000.0; 4]);
    inp.balancing = vec![crate::Balancing {
        start: T0,
        end: T0 + SLOT,
        fixed_w: Some(2_000.0),
        min_soc_percent: 10.0,
        max_soc_percent: 100.0,
    }];
    let s = &plan(&inp).unwrap().slots[0];
    assert_eq!(s.intent, Intent::Charge);
    assert!((s.power_w - 2_000.0).abs() < 0.1, "{s:?}");
}

#[test]
fn no_sleep_shorter_than_the_minimum_at_the_end() {
    // Flat prices: sleeping is worth it, but not for fewer than 4 slots.
    for n in 1..4 {
        let mut inp = base(&vec![1.0; n]);
        inp.bleed_w = 200.0;
        inp.terminal_price = None;
        inp.sleep_min_slots = 4;
        assert!(sleep_runs(&plan(&inp).unwrap()).is_empty(), "{n} slots");
    }
}

#[test]
fn no_sleep_with_pv_in_the_forecast() {
    // Less PV than the house takes: sleeping through it would still be cheaper.
    let mut inp = base(&[1.0; 12]);
    inp.bleed_w = 200.0;
    inp.terminal_price = None;
    inp.sleep_min_slots = 4;
    pv(&mut inp, &[0.0, 0.0, 0.0, 0.0, 60.0, 60.0, 49.0, 49.0, 49.0, 49.0, 0.0, 0.0]);
    let plan = plan(&inp).unwrap();
    assert_eq!(sleep_runs(&plan), [(0, 4), (6, 12)], "{}", plan.reason);
}

#[test]
fn a_long_minimum_run_is_planned_in_full() {
    let mut inp = base(&[1.0; 96]);
    inp.bleed_w = 200.0;
    inp.terminal_price = None;
    for min in [48, 96, 97, u32::MAX] {
        inp.sleep_min_slots = min;
        let runs = sleep_runs(&plan(&inp).unwrap());
        assert_eq!(runs.len(), usize::from(min <= 96), "{min}: {runs:?}");
        assert!(runs.iter().all(|(i, j)| j - i >= min as usize), "{min}: {runs:?}");
    }
}

/// xorshift: the same cases on every run.
struct Rng(u64);
impl Rng {
    fn f(&mut self, lo: f64, hi: f64) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        lo + (hi - lo) * (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
    fn n(&mut self, max: usize) -> usize {
        self.f(0.0, max as f64) as usize
    }
    fn yes(&mut self, p: f64) -> bool {
        self.f(0.0, 1.0) < p
    }
}

/// Random houses, prices, schedules and balancing blocks. Every plan must keep
/// what the host does in its own slots, the limits and the sleep rules, and its
/// SoC must follow from its own power.
#[test]
fn random_plans_keep_the_host_rules() {
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    for case in 0..400 {
        let n = if r.yes(0.3) { 1 + r.n(8) } else { 8 + r.n(64) };
        let prices: Vec<f64> = (0..n).map(|_| r.f(-0.3, 3.0)).collect();
        let mut inp = base(&prices);
        inp.load_now_w = r.f(100.0, 4_000.0);
        let peak = if r.yes(0.3) { 200.0 } else { 9_000.0 };
        let sun: Vec<f64> = (0..n).map(|_| if r.yes(0.5) { r.f(0.0, peak) } else { 0.0 }).collect();
        pv(&mut inp, &sun);
        inp.soc_percent = r.f(5.0, 100.0);
        inp.max_soc_percent = r.f(80.0, 100.0);
        inp.bleed_w = r.f(0.0, 250.0);
        inp.sleep_min_slots = r.n(7) as u32;
        inp.asleep_slots = if r.yes(0.3) { r.n(7) as u32 } else { 0 };
        inp.sell_from_battery = r.yes(0.5);
        inp.pv_routing = r.yes(0.5);
        inp.terminal_price = None;
        for k in 0..n {
            let t = T0 + k as i64 * SLOT;
            if r.yes(0.1) {
                inp.forced_idle.push(t);
            } else if r.yes(0.1) {
                let to = 1 + r.n(100) as u8;
                inp.forced.push((t, if r.yes(0.5) { to } else { (256 - to as u16) as u8 }));
            }
            if r.yes(0.1) {
                inp.ev_slots.push(t);
            }
        }
        if r.yes(0.3) {
            let k = r.n(n) as i64;
            inp.balancing.push(crate::Balancing {
                start: T0 + k * SLOT,
                end: T0 + (k + 1) * SLOT,
                fixed_w: Some(r.f(-5_000.0, 5_000.0)),
                min_soc_percent: 10.0,
                max_soc_percent: 100.0,
            });
        }

        let plan = plan(&inp).unwrap_or_else(|| panic!("case {case}: no plan"));
        assert_eq!(plan.slots.len(), n);
        let started = if inp.asleep_slots > 0 { inp.sleep_min_slots } else { 0 };
        for (i, j) in sleep_runs(&plan) {
            let long_enough = j - i >= inp.sleep_min_slots as usize;
            assert!(long_enough || (i == 0 && started > 0), "case {case}: sleep {i}..{j}");
        }
        let floor = inp.capacity_wh * inp.floor_percent / 100.0;
        let cap = inp.capacity_wh * inp.max_soc_percent / 100.0;
        let mut e = (inp.capacity_wh * inp.soc_percent / 100.0).clamp(floor, cap);
        for (k, s) in plan.slots.iter().enumerate() {
            let at = format!("case {case} slot {k}: {s:?}");
            let fixed = inp.balancing.iter().find(|b| b.start == s.start).and_then(|b| b.fixed_w);
            let forced = inp.forced.iter().find(|f| f.0 == s.start).map(|f| f.1);
            let idle = inp.forced_idle.contains(&s.start);
            let deficit = (inp.load_now_w - sun[k]).max(0.0);
            let surplus = (sun[k] - inp.load_now_w).max(0.0);
            assert!(s.power_w <= inp.charge_limit_w + 0.1 && -s.power_w <= inp.discharge_limit_w + 0.1, "{at}");

            let asleep = s.intent == Intent::Sleep;
            if asleep {
                assert!(s.power_w == 0.0 && sun[k] < 50.0, "{at}");
                assert!(fixed.is_none() && forced.is_none() && !idle, "{at}");
            }
            // After the bleed: a pack at its charge target is topped up for it.
            let soc = (e - inp.bleed_w * 0.25).max(floor) / inp.capacity_wh * 100.0;
            if let Some(w) = fixed {
                assert!(s.power_w * w >= 0.0 && s.power_w.abs() <= w.abs() + 0.1, "{at}");
            } else if let Some(c) = forced {
                let done = if c <= 100 { soc >= f64::from(c) } else { soc <= 256.0 - f64::from(c) };
                assert!(!done || s.power_w == 0.0, "{at} from {soc}");
                assert!(if c <= 100 { s.power_w >= 0.0 } else { s.power_w <= 0.0 }, "{at}");
            } else if idle {
                assert_eq!((s.intent, s.power_w), (Intent::Idle, 0.0), "{at}");
            } else {
                assert!(inp.sell_from_battery || -s.power_w <= deficit + 0.1, "{at}");
                assert!(!inp.ev_slots.contains(&s.start) || s.power_w >= 0.0, "{at}");
            }

            // The SoC the plan reports, from its own power.
            let h = 0.25;
            let e0 = if asleep { e } else { (e - inp.bleed_w * h).max(floor) };
            let held = if asleep { 0.0 } else { (floor - (e - inp.bleed_w * h)).max(0.0) / 0.959 };
            e = e0 + if s.power_w >= 0.0 { s.power_w * h * 0.959 } else { s.power_w * h / 0.959 };
            assert!(e >= floor - 0.5 && e <= cap + 0.5, "{at}");
            assert!((s.soc_end_percent * inp.capacity_wh / 100.0 - e).abs() < 1.0, "{at} vs {e}");
            // And the grid: what the house, the battery and the PV leave over,
            // plus the bleed bought at the floor. Asleep, no PV is harvested.
            let net = if asleep { inp.load_now_w * h } else { (deficit - surplus + s.power_w) * h + held };
            // (A flow under 0.5 Wh is reported as 0 W.)
            assert!((s.import_wh - s.export_wh - net).abs() < 0.6, "{at} net {net}");
            e = s.soc_end_percent * inp.capacity_wh / 100.0;
        }
    }
}
