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
//   no PV, the house from the grid. A run starts as one jump of
//   `sleep_min_slots`, so none is shorter, also at the end of the horizon.
//   Never with 50 W of PV or more in the forecast.
// * Slots the host sets itself (schedule idle/charge/discharge, scheduled
//   balancing block) get exactly that: no PV surplus is stored on top.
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

/// Back-pointer of an awake slot: the cell the cheapest path came from and its
/// action. Kept to 8 bytes: on the unit the host has 64 MB for everything.
#[derive(Clone, Copy, Default)]
struct Back {
    /// Bin * 2, + 1 when the path was asleep until this slot.
    from: u32,
    /// Battery energy, Wh (+ into, - out).
    ac_wh: f32,
}

/// PV forecast from which a slot is never slept, W: the host's own DP and its
/// sleep guards take the same limit.
const SLEEP_MAX_PV_W: f64 = 50.0;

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

impl Slot {
    /// The host runs its own setpoint here (scheduled block, schedule charge,
    /// discharge or idle), so PV surplus is not stored on top of it.
    fn host_set(&self) -> bool {
        self.fixed_wh.is_some() || self.forced.is_some() || self.forced_idle
    }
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
        if !self.inp.pv_routing && out_wh <= 0.0 && !s.host_set() {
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

    // Forward pass over the bins, awake and asleep. Each cell keeps the cost
    // and exact energy of the best path into it. The back-pointers keep only
    // the action; the flows are re-simulated along the chosen path.
    // A sleeping pack keeps its energy, so a run of the minimum length is one
    // jump from an awake cell to the asleep cell of the same bin: no run is
    // ever shorter, and the memory does not grow with the minimum.
    let min_run = inp.sleep_min_slots as usize;
    let may_sleep: Vec<bool> = slots
        .iter()
        .map(|s| {
            min_run > 0
                && !s.keep_awake
                && !s.host_set()
                && s.pv_w < SLEEP_MAX_PV_W
                && !(inp.no_daylight_sleep && s.daylight)
        })
        .collect();
    let mut slept = vec![0.0; n + 1]; // cost of sleeping slots 0..k
    for (k, s) in slots.iter().enumerate() {
        slept[k + 1] = slept[k] + m.sleep(s, 0.0).cost;
    }
    let can_start = min_run > 0 && min_run <= n;
    // Awake cells of the last `min_run` slot boundaries: where runs start.
    let rows = if can_start { min_run + 1 } else { 2 };
    let mut awake = vec![vec![(INF, 0.0); nbins]; rows];
    let mut asleep = vec![(INF, 0.0); nbins];
    let mut back = vec![Back::default(); n * nbins];
    let mut run_starts = vec![false; n * nbins]; // asleep cell: the jump, not one slot more
    let e_start = (inp.capacity_wh * inp.soc_percent / 100.0).clamp(floor_wh, cap_wh);
    let b0 = bin_of(e_start);
    // Already asleep: the minimum run is finished first, unless a slot forbids it.
    let left = min_run.saturating_sub(inp.asleep_slots as usize);
    let k0 = if inp.asleep_slots > 0 { may_sleep.iter().take(left).take_while(|x| **x).count() } else { 0 };
    if inp.asleep_slots > 0 && min_run > 0 {
        asleep[b0] = (slept[k0], e_start);
    } else {
        awake[0][b0] = (0.0, e_start);
    }
    let step = inp.option_step_bins.max(1) as usize;
    let mut sleepable = 0; // slots in a row, up to and including this one

    for (k, s) in slots.iter().enumerate().skip(k0) {
        let now_row = std::mem::take(&mut awake[k % rows]);
        let mut next_row = std::mem::take(&mut awake[(k + 1) % rows]);
        next_row.fill((INF, 0.0));
        let nback = &mut back[k * nbins..(k + 1) * nbins];
        for cell in 0..nbins {
            // Awake, or asleep long enough to wake: the same choices from
            // here, so only the better of the two goes on.
            let (from_awake, from_asleep) = (now_row[cell], asleep[cell]);
            let woken = from_asleep.0 < INF
                && (from_awake.0 == INF || worth(from_asleep.0, from_asleep.1) < worth(from_awake.0, from_awake.1));
            let (base, e_cell) = if woken { from_asleep } else { from_awake };
            if base == INF {
                continue;
            }
            let from = cell as u32 * 2 + u32::from(woken);
            let mut relax = |f: Flow, into: f64, out: f64| {
                let off_band = s
                    .band
                    .map_or(0.0, |(lo, hi)| (lo - f.e_after).max(0.0) + (f.e_after - hi).max(0.0));
                let undelivered = s.fixed_wh.map_or(0.0, |w| (w.abs() - into.max(out)).max(0.0));
                let c = base + f.cost + f.into_wh / 1000.0 * inp.charge_cost_per_kwh + (off_band + undelivered) * penalty;
                let to = bin_of(f.e_after);
                if next_row[to].0 == INF || worth(c, f.e_after) < worth(next_row[to].0, next_row[to].1) - 1e-12 {
                    next_row[to] = (c, f.e_after);
                    nback[to] = Back { from, ac_wh: (into - out) as f32 };
                }
            };
            let (e0, hold) = m.after_bleed(e_cell, bleed_wh);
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
                relax(m.flow(s, e0, hold, into, out), into, out);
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
                relax(m.flow(s, e0, hold, into, out), into, out);
                continue;
            }
            relax(m.flow(s, e0, hold, 0.0, 0.0), 0.0, 0.0);
            if s.forced_idle {
                continue;
            }
            let room = (cap_wh - e0).max(0.0);
            // Charge: the exact full-power option, the PV surplus alone,
            // and the bin edges in reach (PV first, then grid).
            if room > 0.0 && charge_max > 0.0 {
                relax(m.flow(s, e0, hold, charge_max, 0.0), charge_max, 0.0);
                if s.surplus_wh > 0.0 {
                    let pv = s.surplus_wh.min(charge_max);
                    relax(m.flow(s, e0, hold, pv, 0.0), pv, 0.0);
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
                        relax(m.flow(s, e0, hold, into, 0.0), into, 0.0);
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
                    relax(m.flow(s, e0, hold, 0.0, full), 0.0, full);
                    if inp.sell_from_battery && s.deficit_wh > 0.0 && s.deficit_wh < full {
                        relax(m.flow(s, e0, hold, 0.0, s.deficit_wh), 0.0, s.deficit_wh);
                    }
                    let mut t = bin_of(e0) as isize;
                    while t >= 0 {
                        let out = (e0 - edge(t as usize)) * m.eff_d;
                        if out > full + 1e-9 {
                            break;
                        }
                        if out > 0.0 {
                            relax(m.flow(s, e0, hold, 0.0, out), 0.0, out);
                        }
                        t -= step as isize;
                    }
                }
            }
        }
        awake[k % rows] = now_row;
        awake[(k + 1) % rows] = next_row;

        // Asleep after this slot: one more slot, or the end of a minimum run.
        sleepable = if may_sleep[k] { sleepable + 1 } else { 0 };
        let start = (can_start && sleepable >= min_run).then(|| k + 1 - min_run);
        for cell in 0..nbins {
            let mut to = (INF, 0.0);
            if may_sleep[k] && asleep[cell].0 < INF {
                to = (asleep[cell].0 + slept[k + 1] - slept[k], asleep[cell].1);
            }
            if let Some(j) = start {
                let (c, e) = awake[j % rows][cell];
                let c = c + slept[k + 1] - slept[j];
                if c < INF && (to.0 == INF || worth(c, e) < worth(to.0, to.1) - 1e-12) {
                    to = (c, e);
                    run_starts[k * nbins + cell] = true;
                }
            }
            asleep[cell] = to;
        }
    }

    let mut best = (INF, 0usize, false);
    for (cells, is_asleep) in [(&awake[n % rows], false), (&asleep, true)] {
        for (cell, &(c, e)) in cells.iter().enumerate() {
            if c < INF {
                let c = c - (e - floor_wh) / 1000.0 * m.eff_d * terminal;
                if c < best.0 {
                    best = (c, cell, is_asleep);
                }
            }
        }
    }
    if best.0 == INF {
        return None;
    }

    // Walk the back-pointers to the start, then re-simulate the path.
    let mut path: Vec<Option<f64>> = vec![None; n]; // battery Wh, None = asleep
    let (mut k, mut cell, mut in_sleep) = (n, best.1, best.2);
    while k > k0 {
        let at = (k - 1) * nbins + cell;
        if !in_sleep {
            path[k - 1] = Some(f64::from(back[at].ac_wh));
            in_sleep = back[at].from % 2 == 1;
            cell = (back[at].from / 2) as usize;
            k -= 1;
        } else if run_starts[at] {
            k -= min_run;
            in_sleep = false;
        } else {
            k -= 1;
        }
    }
    let mut flows = vec![Flow::default(); n];
    let mut e = e_start;
    for (k, s) in slots.iter().enumerate() {
        flows[k] = match path[k] {
            None => m.sleep(s, e),
            Some(ac) => {
                let (e0, hold) = m.after_bleed(e, bleed_wh);
                m.flow(s, e0, hold, ac.max(0.0), (-ac).max(0.0))
            }
        };
        e = flows[k].e_after;
    }
    let plan_cost: f64 = flows.iter().map(|f| f.cost).sum();

    let out: Vec<PlanSlot> = slots
        .iter()
        .zip(&flows)
        .zip(&path)
        .map(|((s, f), action)| {
            let (intent, power_w) = if action.is_none() {
                (Intent::Sleep, 0.0)
            } else if f.out_wh > 0.5 {
                (Intent::Discharge, -f.out_wh / h)
            } else if f.into_wh > 0.5 && (f.grid_in_wh > 0.5 || s.host_set()) {
                // Any grid energy makes it a Charge: SelfUse is PV only, and
                // the host follows the surplus in it, not the planned power.
                (Intent::Charge, f.into_wh / h)
            } else if f.into_wh > 0.5 {
                (Intent::SelfUse, f.into_wh / h)
            } else if s.host_set() {
                (Intent::Idle, 0.0)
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
            path.iter().filter(|a| a.is_none()).count()
        ),
        slots: out,
        now_intent,
        now_power_w,
        cost: plan_cost,
    })
}
