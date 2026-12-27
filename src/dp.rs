// SPDX-License-Identifier: GPL-3.0-only
//
// Cost-optimal battery plan by forward dynamic programming over 15-min slots.
//
// Port of the slot DP of the author's v4 planner (Python), which has run a
// Power Core 2.0 in DK1 since 2025, rewritten for direct battery setpoints:
//
// * State = pack energy in bins of `grid_wh`. Each bin carries the exact
//   energy of the cheapest path into it, so a slot never loses the part of a
//   bin it does not fill (v4's exact-SoC rule).
// * Actions per slot: rest, store the PV surplus, charge to any reachable
//   bin (PV first, then grid), discharge to any reachable bin, and the exact
//   full-power charge and discharge.
// * The bleed drains the pack in every awake slot; rest is a 0 W setpoint.
//   At the floor the bleed is bought from the grid.
// * Sleep (inverters off) is a state of its own: no bleed, no battery flow,
//   no PV, the house from the grid. The state carries how long the current
//   sleep run has lasted, so every run lasts at least `sleep_min_slots`.
// * PV routing: with `pv_routing` the plan may export PV surplus and leave
//   room for cheaper PV later. Without it the surplus is stored before
//   anything is exported, as the Emaldo firmware does.
// * Without a PV forecast from the host, a clear-sky estimate for `site`
//   stands in (see clearsky.rs), so the plan never assumes zero PV.
// * Balancing commitments: a scheduled block is its slot's only action; the
//   SoC band is a penalty far above any price, so the DP prepares for it but
//   still returns a plan when it cannot be met. No sleep in a window or in
//   the two slots before it.
// * With selling off a discharge covers at most the slot's forecast house
//   deficit; with selling on the rest is exported at the export price.

use crate::types::{Inputs, Intent, Plan, PlanSlot};

const INF: f64 = f64::INFINITY;

/// A kWh missing from (or too much for) a balancing commitment costs this many
/// times the horizon's highest import price.
const BALANCING_PENALTY: f64 = 10.0;

/// One slot's simulated flows, Wh on the AC side.
#[derive(Clone, Copy, Debug, Default)]
struct Flow {
    e_after: f64,
    into_wh: f64,
    out_wh: f64,
    grid_in_wh: f64,
    import_wh: f64,
    export_wh: f64,
    cost: f64,
}

/// Back-pointer: the cell the cheapest path came from and its action.
#[derive(Clone, Copy, Default)]
struct Back {
    from: u32,
    into: f64,
    out: f64,
}

struct Slot {
    start: i64,
    import: f64,
    export: f64,
    pv_w: f64,
    load_wh: f64,
    surplus_wh: f64,
    deficit_wh: f64,
    no_discharge: bool,
    forced_idle: bool,
    /// The schedule's charge-to / discharge-to byte for this slot.
    forced: Option<u8>,
    daylight: bool,
    estimated: bool,
    /// Scheduled balancing energy in the slot, Wh (+ charge, - discharge).
    fixed_wh: Option<f64>,
    /// Pack energy a balancing window wants at the end of the slot, Wh.
    band: Option<(f64, f64)>,
    /// In a balancing window or just before one: the inverters stay on.
    keep_awake: bool,
}

/// Value of a forecast series at `t`: the latest sample at or before `t`
/// within the hour (15-min and hourly series both line up), else the
/// closest within an hour, else `default`.
pub fn series_at(series: &[(i64, f64)], t: i64, default: f64) -> f64 {
    series
        .iter()
        .filter(|(s, _)| *s <= t && t - *s < 3600)
        .max_by_key(|(s, _)| *s)
        .or_else(|| {
            series
                .iter()
                .filter(|(s, _)| (*s - t).abs() < 3600)
                .min_by_key(|(s, _)| (*s - t).abs())
        })
        .map(|(_, v)| *v)
        .unwrap_or(default)
}

struct Model<'a> {
    inp: &'a Inputs,
    h: f64,
    floor_wh: f64,
    cap_wh: f64,
    eff_c: f64,
    eff_d: f64,
    eff_s: f64,
}

impl Model<'_> {
    /// Flows when the battery takes `into_wh` (AC, PV first) or gives
    /// `out_wh` (AC), starting from `e0` (already after the bleed); `hold_wh`
    /// is the bleed bought from the grid at the floor.
    fn flow(&self, s: &Slot, e0: f64, hold_wh: f64, mut into_wh: f64, out_wh: f64) -> Flow {
        let room = (self.cap_wh - e0).max(0.0);
        if !self.inp.pv_routing && out_wh <= 0.0 {
            // The firmware stores the PV surplus before it exports any.
            let forced = s.surplus_wh.min(self.inp.charge_limit_w * self.h).min(room / self.eff_s);
            into_wh = into_wh.max(forced);
        }
        let mut pv_in = into_wh.min(s.surplus_wh);
        let mut grid_in = (into_wh - pv_in).max(0.0);
        let mut stored = pv_in * self.eff_s + grid_in * self.eff_c;
        if stored > room + 1e-9 {
            // Only reached by the forced store or the full-power option: take
            // what fits, PV first.
            pv_in = pv_in.min(room / self.eff_s);
            grid_in = ((room - pv_in * self.eff_s) / self.eff_c).clamp(0.0, grid_in);
            stored = pv_in * self.eff_s + grid_in * self.eff_c;
            into_wh = pv_in + grid_in;
        }
        let e_after = (e0 + stored - out_wh / self.eff_d).clamp(self.floor_wh, self.cap_wh);
        let net = s.deficit_wh - s.surplus_wh + into_wh - out_wh + hold_wh;
        let import_wh = net.max(0.0);
        let export_wh = (-net).max(0.0);
        let cost = import_wh / 1000.0 * s.import - export_wh / 1000.0 * s.export
            + out_wh / 1000.0 * self.inp.wear_per_kwh;
        Flow { e_after, into_wh, out_wh, grid_in_wh: grid_in, import_wh, export_wh, cost }
    }

    /// Pack energy after the slot's bleed, and the part of the bleed bought
    /// from the grid to hold the floor.
    fn after_bleed(&self, e: f64, bleed_wh: f64) -> (f64, f64) {
        let raw = e - bleed_wh;
        (raw.max(self.floor_wh), (self.floor_wh - raw).max(0.0) / self.eff_c)
    }

    /// Inverters off: the pack keeps `e`, the house runs from the grid and
    /// the PV is not harvested.
    fn sleep(&self, s: &Slot, e: f64) -> Flow {
        Flow { e_after: e, import_wh: s.load_wh, cost: s.load_wh / 1000.0 * s.import, ..Flow::default() }
    }
}

pub fn plan(inp: &Inputs) -> Option<Plan> {
    if inp.capacity_wh <= 0.0 || inp.slot_secs <= 0 {
        return None;
    }
    let h = inp.slot_secs as f64 / 3600.0;
    let floor_pct = inp.floor_percent.clamp(0.0, 100.0);
    let cap_pct = inp.max_soc_percent.clamp(floor_pct, 100.0);
    let floor_wh = inp.capacity_wh * floor_pct / 100.0;
    let cap_wh = inp.capacity_wh * cap_pct / 100.0;
    let span = cap_wh - floor_wh;
    if span <= 0.0 {
        return None;
    }
    let grid = inp.grid_wh.max(1.0);
    let nbins = (span / grid).ceil() as usize + 1;
    let bin_of = |e: f64| -> usize { (((e - floor_wh) / grid + 1e-9).floor().max(0.0) as usize).min(nbins - 1) };
    let edge = |b: usize| -> f64 { (floor_wh + b as f64 * grid).min(cap_wh) };

    let mut prices: Vec<(i64, f64, f64)> = inp
        .prices
        .iter()
        .copied()
        .filter(|(s, _, _)| *s + inp.slot_secs > inp.now)
        .collect();
    prices.sort_by_key(|p| p.0);
    if prices.is_empty() {
        return None;
    }
    let in_window = |t: i64| inp.balancing.iter().filter(move |b| b.start < t + inp.slot_secs && t < b.end);
    let load_scale = 1.0 + inp.load_margin_percent.max(0.0) / 100.0;
    let slots: Vec<Slot> = prices
        .iter()
        .map(|&(start, import, export)| {
            let pv = match (&inp.site, inp.pv.is_empty()) {
                (Some(site), true) => {
                    crate::clearsky::clear_sky_w(site, start + inp.slot_secs / 2) * inp.pv_fallback_factor.max(0.0)
                }
                _ => series_at(&inp.pv, start, 0.0).max(0.0),
            };
            let load = series_at(&inp.load, start, inp.load_now_w).max(0.0) * load_scale;
            Slot {
                start,
                import,
                export,
                pv_w: pv,
                load_wh: load * h,
                surplus_wh: (pv - load).max(0.0) * h,
                deficit_wh: (load - pv).max(0.0) * h,
                no_discharge: inp.ev_slots.contains(&start),
                forced_idle: inp.forced_idle.contains(&start),
                forced: inp
                    .forced
                    .iter()
                    .find(|(t, c)| *t == start && matches!(c, 1..=100 | 129..=255))
                    .map(|&(_, c)| c),
                daylight: inp.site.is_some_and(|site| {
                    crate::clearsky::clear_sky_w(&site, start + inp.slot_secs / 2) > 0.01 * site.peak_w
                }),
                estimated: inp.estimated_from.is_some_and(|f| start >= f),
                fixed_wh: in_window(start)
                    .filter_map(|b| {
                        let secs = b.end.min(start + inp.slot_secs) - b.start.max(start);
                        b.fixed_w.map(|w| w * secs as f64 / 3600.0)
                    })
                    .max_by(|a, b| a.abs().total_cmp(&b.abs())),
                // The end of the slot before a window is the window's start.
                band: in_window(start)
                    .chain(in_window(start + inp.slot_secs))
                    .map(|b| {
                        let wh = |pct: f64| (inp.capacity_wh * pct / 100.0).clamp(floor_wh, cap_wh);
                        (wh(b.min_soc_percent), wh(b.max_soc_percent))
                    })
                    .reduce(|a, b| (a.0.max(b.0), a.1.min(b.1))),
                keep_awake: (0..3).any(|k| in_window(start + k * inp.slot_secs).next().is_some()),
            }
        })
        .collect();
    let n = slots.len();
    let penalty = BALANCING_PENALTY * slots.iter().map(|s| s.import).fold(0.1, f64::max) / 1000.0;
    let m = Model {
        inp,
        h,
        floor_wh,
        cap_wh,
        eff_c: inp.eff_charge.clamp(0.5, 1.0),
        eff_d: inp.eff_discharge.clamp(0.5, 1.0),
        eff_s: inp.eff_solar.clamp(0.5, 1.0),
    };
    let bleed_wh = inp.bleed_w.max(0.0) * h;
    let charge_max = inp.charge_limit_w.max(0.0) * h;
    let discharge_max = inp.discharge_limit_w.max(0.0) * h;

    // Energy left above the floor saves an import after the horizon.
    let mean_import = slots.iter().map(|s| s.import).sum::<f64>() / n as f64;
    let terminal = inp.terminal_price.unwrap_or(mean_import);
    // Cost with the energy in hand counted, for choosing between paths in one
    // bin. By cost alone the emptiest path wins every slot, and up to a bin of
    // energy is lost each time. Energy is worth what replacing it costs: the
    // export forgone for as much of the pack as the coming sun refills, the
    // grid price for the rest.
    let sun: f64 = slots.iter().map(|s| s.surplus_wh).sum();
    let from_grid = mean_import * m.eff_d;
    let from_sun = if sun > 0.0 {
        slots.iter().map(|s| s.surplus_wh * s.export).sum::<f64>() / sun / m.eff_s
    } else {
        from_grid
    };
    let sun_share = (sun * m.eff_s / span).min(1.0);
    let energy_price = from_grid + sun_share * (from_sun.clamp(0.0, from_grid.max(0.0)) - from_grid);
    let worth = |c: f64, e: f64| c - e / 1000.0 * energy_price;

    // Forward pass over (mode, bin): mode 0 = awake, mode r = asleep for r
    // slots (capped at the minimum run). Each cell keeps the cost and exact
    // energy of the best path into it. The back-pointers keep only the
    // action; the flows are re-simulated along the chosen path.
    let min_run = inp.sleep_min_slots as usize;
    let modes = min_run + 1;
    let cells = modes * nbins;
    let e_start = (inp.capacity_wh * inp.soc_percent / 100.0).clamp(floor_wh, cap_wh);
    let mut cost = vec![INF; cells];
    let mut energy = vec![0.0; cells];
    let mut ncost = vec![INF; cells];
    let mut nenergy = vec![0.0; cells];
    let b0 = bin_of(e_start);
    let m0 = (inp.asleep_slots as usize).min(min_run);
    cost[m0 * nbins + b0] = 0.0;
    energy[m0 * nbins + b0] = e_start;
    let mut back = vec![Back::default(); n * cells];
    let step = inp.option_step_bins.max(1) as usize;

    for (k, s) in slots.iter().enumerate() {
        ncost.fill(INF);
        let nback = &mut back[k * cells..(k + 1) * cells];
        for cell in 0..cells {
            if cost[cell] == INF {
                continue;
            }
            let mode = cell / nbins;
            let base = cost[cell];
            let mut relax = |nm: usize, f: Flow, into: f64, out: f64| {
                let off_band = s
                    .band
                    .map_or(0.0, |(lo, hi)| (lo - f.e_after).max(0.0) + (f.e_after - hi).max(0.0));
                let undelivered = s.fixed_wh.map_or(0.0, |w| (w.abs() - into.max(out)).max(0.0));
                let c = base + f.cost + f.into_wh / 1000.0 * inp.charge_cost_per_kwh + (off_band + undelivered) * penalty;
                let nc = nm * nbins + bin_of(f.e_after);
                if ncost[nc] == INF || worth(c, f.e_after) < worth(ncost[nc], nenergy[nc]) - 1e-12 {
                    ncost[nc] = c;
                    nenergy[nc] = f.e_after;
                    nback[nc] = Back { from: cell as u32, into, out };
                }
            };
            if min_run > 0
                && !s.keep_awake
                && !s.forced_idle
                && s.forced.is_none()
                && !(inp.no_daylight_sleep && s.daylight)
            {
                relax((mode + 1).min(min_run), m.sleep(s, energy[cell]), 0.0, 0.0);
            }
            if mode > 0 && mode < min_run {
                continue; // a run shorter than the minimum goes on
            }
            // Awake, or free to wake: the same choices from here, so only the
            // better of the two goes on.
            if min_run > 0 {
                let twin = if mode == 0 { cell + min_run * nbins } else { cell - min_run * nbins };
                if cost[twin] < INF {
                    let (a, b) = (worth(cost[twin], energy[twin]), worth(cost[cell], energy[cell]));
                    if a < b || (mode > 0 && a == b) {
                        continue;
                    }
                }
            }
            let (e0, hold) = m.after_bleed(energy[cell], bleed_wh);
            if let Some(w) = s.fixed_wh {
                // The host delivers the block over schedule, car and selling.
                let (into, out) = if w > 0.0 {
                    let pv_stored = s.surplus_wh * m.eff_s;
                    let room = (cap_wh - e0).max(0.0);
                    let fits = if room <= pv_stored {
                        room / m.eff_s
                    } else {
                        s.surplus_wh + (room - pv_stored) / m.eff_c
                    };
                    (w.min(charge_max).min(fits), 0.0)
                } else {
                    (0.0, (-w).min(discharge_max).min((e0 - floor_wh).max(0.0) * m.eff_d))
                };
                relax(0, m.flow(s, e0, hold, into, out), into, out);
                continue;
            }
            if let Some(c) = s.forced {
                // The host runs the slot at full power towards the target, so
                // this is its only action: PV first, then grid, for a charge.
                let (into, out) = if c <= 100 {
                    let need = (inp.capacity_wh * c as f64 / 100.0).min(cap_wh) - e0;
                    let pv_stored = s.surplus_wh * m.eff_s;
                    let into = if need <= 0.0 {
                        0.0
                    } else if need <= pv_stored {
                        need / m.eff_s
                    } else {
                        s.surplus_wh + (need - pv_stored) / m.eff_c
                    };
                    (into.min(charge_max), 0.0)
                } else {
                    let target = (inp.capacity_wh * (256 - c as u32) as f64 / 100.0).max(floor_wh);
                    (0.0, ((e0 - target) * m.eff_d).clamp(0.0, discharge_max))
                };
                relax(0, m.flow(s, e0, hold, into, out), into, out);
                continue;
            }
            relax(0, m.flow(s, e0, hold, 0.0, 0.0), 0.0, 0.0);
            if s.forced_idle {
                continue;
            }
            let room = (cap_wh - e0).max(0.0);
            // Charge: the exact full-power option, the PV surplus alone,
            // and the bin edges in reach (PV first, then grid).
            if room > 0.0 && charge_max > 0.0 {
                relax(0, m.flow(s, e0, hold, charge_max, 0.0), charge_max, 0.0);
                if s.surplus_wh > 0.0 {
                    let pv = s.surplus_wh.min(charge_max);
                    relax(0, m.flow(s, e0, hold, pv, 0.0), pv, 0.0);
                }
                let pv_stored = s.surplus_wh * m.eff_s;
                let mut t = bin_of(e0) + 1;
                while t < nbins {
                    let need = edge(t) - e0;
                    if need > 0.0 {
                        let into = if need <= pv_stored {
                            need / m.eff_s
                        } else {
                            s.surplus_wh + (need - pv_stored) / m.eff_c
                        };
                        if into > charge_max + 1e-9 {
                            break;
                        }
                        relax(0, m.flow(s, e0, hold, into, 0.0), into, 0.0);
                    }
                    t += step;
                }
            }
            // Discharge: house deficit only unless selling is on.
            if !s.no_discharge && discharge_max > 0.0 && e0 > floor_wh {
                let cap_out = if inp.sell_from_battery { discharge_max } else { discharge_max.min(s.deficit_wh) };
                let avail = (e0 - floor_wh) * m.eff_d;
                let full = cap_out.min(avail);
                if full > 0.0 {
                    relax(0, m.flow(s, e0, hold, 0.0, full), 0.0, full);
                    if inp.sell_from_battery && s.deficit_wh > 0.0 && s.deficit_wh < full {
                        relax(0, m.flow(s, e0, hold, 0.0, s.deficit_wh), 0.0, s.deficit_wh);
                    }
                    let mut t = bin_of(e0) as isize;
                    while t >= 0 {
                        let out = (e0 - edge(t as usize)) * m.eff_d;
                        if out > full + 1e-9 {
                            break;
                        }
                        if out > 0.0 {
                            relax(0, m.flow(s, e0, hold, 0.0, out), 0.0, out);
                        }
                        t -= step as isize;
                    }
                }
            }
        }
        std::mem::swap(&mut cost, &mut ncost);
        std::mem::swap(&mut energy, &mut nenergy);
    }

    let mut best = (INF, 0usize);
    for cell in 0..cells {
        if cost[cell] < INF {
            let c = cost[cell] - (energy[cell] - floor_wh) / 1000.0 * m.eff_d * terminal;
            if c < best.0 {
                best = (c, cell);
            }
        }
    }
    if best.0 == INF {
        return None;
    }

    // Walk the back-pointers to the start, then re-simulate the path.
    let mut path = vec![(0usize, Back::default()); n];
    let mut cell = best.1;
    for k in (0..n).rev() {
        let bk = back[k * cells + cell];
        path[k] = (cell / nbins, bk);
        cell = bk.from as usize;
    }
    let mut flows = vec![Flow::default(); n];
    let mut asleep = vec![false; n];
    let mut e = e_start;
    for (k, s) in slots.iter().enumerate() {
        let (mode, bk) = path[k];
        asleep[k] = mode > 0;
        flows[k] = if asleep[k] {
            m.sleep(s, e)
        } else {
            let (e0, hold) = m.after_bleed(e, bleed_wh);
            m.flow(s, e0, hold, bk.into, bk.out)
        };
        e = flows[k].e_after;
    }
    let plan_cost: f64 = flows.iter().map(|f| f.cost).sum();

    let out: Vec<PlanSlot> = slots
        .iter()
        .zip(&flows)
        .zip(&asleep)
        .map(|((s, f), &asleep)| {
            let (intent, power_w) = if asleep {
                (Intent::Sleep, 0.0)
            } else if f.out_wh > 0.5 {
                (Intent::Discharge, -f.out_wh / h)
            } else if f.into_wh > 0.5 && f.grid_in_wh > 0.5 {
                // Any grid energy makes it a Charge: SelfUse is PV only.
                (Intent::Charge, f.into_wh / h)
            } else if f.into_wh > 0.5 {
                (Intent::SelfUse, f.into_wh / h)
            } else if s.surplus_wh > 0.0 || (!inp.pv_routing && s.pv_w > 0.0) {
                // 0 W with PV: with routing, a planned export of the surplus.
                // Without it the model stores PV first, so the host should
                // store any surplus the forecast missed, not export it.
                (Intent::SelfUse, 0.0)
            } else {
                (Intent::Idle, 0.0)
            };
            PlanSlot {
                start: s.start,
                price: s.import,
                pv_w: s.pv_w,
                intent,
                power_w,
                estimated: s.estimated,
                soc_end_percent: f.e_after / inp.capacity_wh * 100.0,
                import_wh: f.import_wh,
                export_wh: f.export_wh,
            }
        })
        .collect();
    let now_slot = out.iter().find(|p| p.start <= inp.now && p.start + inp.slot_secs > inp.now).or(out.first());
    let (now_intent, now_power_w) = now_slot.map(|p| (p.intent, p.power_w.round() as i32)).unwrap_or((Intent::Idle, 0));
    let charged: f64 = flows.iter().map(|f| f.into_wh).sum::<f64>() / 1000.0;
    let discharged: f64 = flows.iter().map(|f| f.out_wh).sum::<f64>() / 1000.0;
    Some(Plan {
        reason: format!(
            "pendulum dp: soc={:.0}% floor={:.0}% cap={:.0}%, {} slots, in {:.2} kWh, out {:.2} kWh, cost {:.3}, pv_routing={}, pv={}, sleep {} slots",
            inp.soc_percent, floor_pct, cap_pct, n, charged, discharged, plan_cost, inp.pv_routing,
            if inp.pv.is_empty() && inp.site.is_some() { "clear-sky fallback" } else if inp.pv.is_empty() { "none" } else { "host" },
            asleep.iter().filter(|a| **a).count()
        ),
        slots: out,
        now_intent,
        now_power_w,
        cost: plan_cost,
    })
}
