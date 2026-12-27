# Pendulum

Cost-optimal charge/discharge plans for an Emaldo Power Core, as a Rust
library. It is a planner for
[local-control-for-emaldo](https://github.com/local-control-for-emaldo/local-control-for-emaldo)
(emaldo-local): its `Plan`, `PlanSlot` and `Intent` match that project's
`planner-api` types one to one.

The solver is a port of the slot DP the author has used since 2025 to run a
Power Core 2.0 through the Emaldo cloud. It has been rewritten for what local control allows: exact watt setpoints and,
optionally, PV routing.

The crate is named `pendulum-planner` and imported as
`pendulum_planner`; the shorter `pendulum` is taken on crates.io and is a
widely used Python library.

Status: v0.1.1, backtested only. Not run on hardware.

## What it does

- Forward dynamic programming over 15-min slots, as far as there are prices.
- The state is pack energy in 20 Wh bins. Each bin carries the exact energy
  of its best path, so a slot never loses the part of a bin it does not fill.
  "Best" counts the energy in hand at what replacing it costs (sun or grid):
  by cost alone the emptiest path would win every slot.
- Per slot it tries: rest (0 W), store the PV surplus, charge to every 10th
  reachable bin (PV first, then grid), discharge to every 10th reachable bin,
  and the exact full-power charge and discharge (`option_step_bins`, 1 = every
  bin).
- Per-leg efficiencies (grid charge, discharge, PV charge) and a standby
  bleed that drains the pack in every slot. Rest is a 0 W setpoint, never a
  hidden discharge.
- With selling off, a discharge covers at most the slot's forecast house
  deficit. With selling on, the rest is sold at the export price.
- Energy left at the horizon end is credited at the mean import price
  (or `terminal_price`), less the discharge loss.
- EV slots get no discharge.
- Slots the host sets itself get exactly that: 0 W when forced idle or at a
  schedule target that is reached, the scheduled power in a balancing block.
  PV surplus in them is exported, not planned into the pack.
- At the floor, the bleed is bought from the grid (the host holds the floor).
- `load_margin_percent` plans for that much more house load than forecast.
  Under emaldo-local it stays 0: the host scales the load it passes by its
  own `load_margin_percent`.
- No PV forecast from the host: with a `site` (lat, lon, peak W, tilt,
  azimuth) the planner uses clear-sky PV on the panel plane × 0.45
  (`pv_fallback_factor`) instead of zero. The author's measured PV was 0.445
  of that estimate over a year (0.5 in summer, 0.1–0.3 in winter). The plan's
  `reason` says which PV it used (`pv=host`, `pv=clear-sky fallback`,
  `pv=none`).

## Inverter sleep (`sleep_min_slots`)

The ~170–210 W standby draw is the three inverters; emaldo-local can switch
them off (`policy.sleep`). Asleep, the pack keeps its energy, the house runs
from the grid and the PV is not harvested.

emaldo-local's own DP marks sleep after planning: runs of idle, PV-free slots.
This planner plans it. Sleep is part of the state, and a run starts as one jump
of `sleep_min_slots`, so none is shorter, also at the end of the horizon (each
run costs one inverter off/on cycle). A slot with 50 W of PV or more in the
forecast is never slept, as in the host. The planner then weighs sleep
against everything else: for example, it may sleep through a cheap night
instead of covering the house from a pack that bleeds, and keep the pack
for the morning peak. `asleep_slots` tells it a run is already going.

The energy and wear of each off/on cycle are not costed.

## PV routing (`pv_routing`)

The Emaldo firmware always stores PV surplus before it exports any. In the
author's telemetry, 0 of 2,306 quarter-hours with SoC below 90 % exported PV.
On summer days that fills the pack in the morning, when export pays, and then
exports the midday PV at a spot price near zero.

Under local control the host can export instead. With `pv_routing` on, the
planner may leave a slot at 0 W with PV surplus (`SelfUse`, 0 W), and the
host keeps 0 W so the surplus goes to the grid. It does this only where it
pays: it sells the dear morning PV and fills the pack from cheaper PV or
grid later. With `pv_routing` off (the default), the model stores the
surplus first, as the firmware does.

In emaldo-local this needs the host side of
[PR #9](https://github.com/local-control-for-emaldo/local-control-for-emaldo/pull/9)
(`policy.optimizer.pv_routing`) and the flag in `PlannerInput`
([PR #10](https://github.com/local-control-for-emaldo/local-control-for-emaldo/pull/10)).

## Use

```rust
let plan = pendulum_planner::plan(&inputs).expect("prices for the horizon");
```

`Inputs` takes the prices as `(start, import, export)` per slot, the PV and
house-load forecasts as `(start, W)`, the battery limits and the flags above.
See `src/types.rs`.

With the `lce` feature, `pendulum_planner::lce::PendulumPlanner` implements
emaldo-local's `lce-planner-api` `Planner` (id `pendulum`), with the
host's conventions: floor = reserve − margin, per-leg efficiency =
√round-trip, bleed = the measured `self_consumption_w` (`idle_cost_w` until it
is known). Wear counts on every kWh both ways and the minimum spread once per
cycle, as in the host's own DP. It declares three
settings (no daylight sleep, PV fallback factor, target step).
Balancing windows (`PlannerInput.balancing`, emaldo-local 0.32 on) are planned
around: a scheduled mFRR block is delivered, an FCR reservation keeps its
energy and room, and the inverters stay on in a window and for half an hour
before it. Tested against emaldo-local 0.37.2; older versions lack the fields.
emaldo-local must patch the crates.io `lce-planner-api` to its own copy
(`[patch.crates-io]`), so both sides share one trait.

`ep-cli` (`src/bin/ep_cli.rs`) reads one JSON request per line on stdin and
writes one plan per line. It is used by the backtest.

## Tests

```text
cargo test --release
```

The unit tests cover:

- arbitrage that serves only the house with selling off;
- selling with selling on;
- the floor;
- rest at 0 W under a bleed;
- PV stored first with routing off, and a dear morning exported with
  routing on;
- routing never planning a dearer day than without it;
- EV and forced-idle slots;
- sleep: a flat night sleeps, runs last at least the minimum, sunny slots
  stay awake, a started run goes on, and the floor hold is paid;
- balancing: a block is charged for and delivered, a reservation keeps its SoC
  band, no sleep in or just before a window, an impossible one still plans;
- the load margin, the clear-sky PV fallback and `no_daylight_sleep`.

## Speed

About 0.1 s a plan on a PC for a two-day horizon, some five times the host's
own DP. Every bin as a target (`option_step_bins` = 1) is over five times
slower and plans no cheaper.

## The SelfUse contract

`SelfUse` is PV only. Its `power_w` is the store planned from the forecast;
the host should store the measured surplus, up to the charge limit, and never
import to reach `power_w`. A planned grid top-up is a `Charge`.

## Licence

GPL-3.0-only, like emaldo-local.
