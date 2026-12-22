//! Board health readings for the benchmarks.

use crate::Result;
use std::fs;
use std::time::Duration;

fn read(path: &str) -> i64 {
    fs::read_to_string(path).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(-1)
}

/// Hottest thermal zone in degrees C.
pub fn temperature() -> f64 {
    (0..8).map(|i| read(&format!("/sys/class/thermal/thermal_zone{i}/temp"))).max().unwrap_or(-1) as f64 / 1000.0
}

pub fn cpu_mhz() -> i64 {
    read("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq") / 1000
}

/// (total, idle) jiffies of all cores since boot.
pub fn cpu_ticks() -> Result<(u64, u64)> {
    let s = fs::read_to_string("/proc/stat")?;
    let v: Vec<u64> = s.lines().next().ok_or("empty /proc/stat")?.split_whitespace().skip(1).take(8)
        .map(str::parse).collect::<std::result::Result<_, _>>()?;
    Ok((v.iter().sum(), v[3] + v[4]))
}

/// Percentage of all cores busy between two `cpu_ticks` readings.
pub fn busy_percent(before: (u64, u64), after: (u64, u64)) -> f64 {
    100.0 * (1.0 - (after.1 - before.1) as f64 / (after.0 - before.0).max(1) as f64)
}

/// (median, 95th percentile) in milliseconds.
pub fn median_p95(v: &mut [Duration]) -> (f64, f64) {
    v.sort();
    let at = |p: usize| v.get((v.len() * p / 100).min(v.len().saturating_sub(1))).map_or(f64::NAN, |d| d.as_secs_f64() * 1e3);
    (at(50), at(95))
}
