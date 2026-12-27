// SPDX-License-Identifier: GPL-3.0-only
//
// Fallback PV estimate for when the host sends no PV forecast: clear-sky
// irradiance on the panel plane times a fixed factor. Sun position after
// NOAA's simplified equations, clear-sky GHI after Haurwitz, the beam/diffuse
// split after Erbs, isotropic sky. Measured PV of one roof array
// in Denmark was 0.445 of this estimate over a year (0.5 in summer, 0.1-0.3 in
// winter), so the factor defaults to 0.45.

use serde::{Deserialize, Serialize};
use std::f64::consts::PI;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Site {
    pub lat: f64,
    pub lon: f64,
    /// Array peak power, W.
    pub peak_w: f64,
    /// Panel tilt from horizontal, degrees.
    pub tilt: f64,
    /// Panel azimuth, degrees clockwise from north (180 = south).
    pub azimuth: f64,
}

const RAD: f64 = PI / 180.0;

/// Sun (zenith, azimuth) in radians at UNIX time `t`.
fn sun(site: &Site, t: i64) -> (f64, f64) {
    let days = t as f64 / 86_400.0;
    let doy = days.rem_euclid(365.2422);
    // Fractional year, 0 at noon on 1 January.
    let g = 2.0 * PI / 365.2422 * (doy - 0.5);
    let eqt = 229.18
        * (0.000075 + 0.001868 * g.cos() - 0.032077 * g.sin() - 0.014615 * (2.0 * g).cos() - 0.040849 * (2.0 * g).sin());
    let decl = 0.006918 - 0.399912 * g.cos() + 0.070257 * g.sin() - 0.006758 * (2.0 * g).cos() + 0.000907 * (2.0 * g).sin()
        - 0.002697 * (3.0 * g).cos()
        + 0.00148 * (3.0 * g).sin();
    let utc_min = days.rem_euclid(1.0) * 1440.0;
    let solar_min = utc_min + eqt + 4.0 * site.lon;
    let ha = (solar_min / 4.0 - 180.0) * RAD;
    let lat = site.lat * RAD;
    let cos_z = (lat.sin() * decl.sin() + lat.cos() * decl.cos() * ha.cos()).clamp(-1.0, 1.0);
    let zen = cos_z.acos();
    let az = (decl.sin() - lat.sin() * cos_z) / (lat.cos() * zen.sin().max(1e-9));
    let mut az = az.clamp(-1.0, 1.0).acos();
    if ha > 0.0 {
        az = 2.0 * PI - az;
    }
    (zen, az)
}

/// Clear-sky power on the panel plane, W, at UNIX time `t`.
pub fn clear_sky_w(site: &Site, t: i64) -> f64 {
    let (zen, az) = sun(site, t);
    let cos_z = zen.cos();
    if cos_z <= 0.01 {
        return 0.0;
    }
    let ghi = 1098.0 * cos_z * (-0.059 / cos_z).exp();
    // Erbs: diffuse fraction from the clearness index.
    let doy = (t as f64 / 86_400.0).rem_euclid(365.2422);
    let extra = 1367.0 * (1.0 + 0.033 * (2.0 * PI * doy / 365.0).cos());
    let kt = (ghi / (extra * cos_z)).clamp(0.0, 1.0);
    let fd = if kt <= 0.22 {
        1.0 - 0.09 * kt
    } else if kt <= 0.8 {
        0.9511 - 0.1604 * kt + 4.388 * kt.powi(2) - 16.638 * kt.powi(3) + 12.336 * kt.powi(4)
    } else {
        0.165
    };
    let dhi = ghi * fd;
    let dni = (ghi - dhi) / cos_z;
    let tilt = site.tilt * RAD;
    let cos_aoi = cos_z * tilt.cos() + zen.sin() * tilt.sin() * (az - site.azimuth * RAD).cos();
    let poa = dni * cos_aoi.max(0.0) + dhi * (1.0 + tilt.cos()) / 2.0 + ghi * 0.2 * (1.0 - tilt.cos()) / 2.0;
    poa.max(0.0) / 1000.0 * site.peak_w
}

#[cfg(test)]
mod tests {
    use super::*;

    const SITE: Site = Site { lat: 55.0, lon: 10.0, peak_w: 8_000.0, tilt: 25.0, azimuth: 180.0 };

    #[test]
    fn dark_at_night_and_strong_at_summer_noon() {
        // 2026-06-21 00:00 and 11:15 UTC (13:15 local).
        assert_eq!(clear_sky_w(&SITE, 1_782_000_000 - 1_782_000_000 % 86_400), 0.0);
        let noon = 1_782_000_000 - 1_782_000_000 % 86_400 + 11 * 3600 + 900;
        let w = clear_sky_w(&SITE, noon);
        assert!((7_000.0..9_500.0).contains(&w), "{w}");
        // Winter noon is far weaker.
        let dec = 1_797_000_000 - 1_797_000_000 % 86_400 + 11 * 3600;
        let wd = clear_sky_w(&SITE, dec);
        assert!(wd > 1_000.0 && wd < w * 0.7, "{wd}");
    }
}
