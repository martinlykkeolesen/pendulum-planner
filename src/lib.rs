// SPDX-License-Identifier: GPL-3.0-only
//! Pendulum: cost-optimal battery planning for the Emaldo Power Core.

pub mod clearsky;
pub mod dp;
pub mod types;
#[cfg(feature = "lce")]
pub mod lce;

pub use clearsky::Site;
pub use dp::plan;
pub use types::{Balancing, Inputs, Intent, Plan, PlanSlot};

#[cfg(test)]
mod tests;
