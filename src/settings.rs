//! User settings, stored as JSON.

use crate::{Result, detect::Detection, schedule::Schedule};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Rectangle in fractions of the picture.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Zone { pub x: f32, pub y: f32, pub w: f32, pub h: f32 }

impl Zone {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        (self.x..self.x + self.w).contains(&x) && (self.y..self.y + self.h).contains(&y)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Record visits. When off, only the live view and room status work.
    pub armed: bool,
    /// Hours in which visits are recorded, if `armed`.
    pub schedule: Schedule,
    /// Lowest score that counts as a person.
    pub threshold: f32,
    /// People whose centre is in one of these are ignored.
    pub ignore: Vec<Zone>,
    /// People less tall than this part of the picture are ignored: they are far away.
    pub min_size: f32,
    /// Seconds without anyone before a visit is over.
    pub empty_after: u32,
    /// Longest clip per visit in seconds.
    pub max_clip: u32,
    /// Most video to write in 24 hours, to spare the flash storage.
    pub daily_mb: u32,
    /// Space for visits; the oldest are deleted first.
    pub storage_mb: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self { armed: true, schedule: Schedule::default(), threshold: 0.5, ignore: vec![], min_size: 0.0, empty_after: 30, max_clip: 60, daily_mb: 500, storage_mb: 1000 }
    }
}

impl Settings {
    pub const MAX_ZONES: usize = 20;

    pub fn load(path: &Path) -> Result<Self> {
        match fs::read(path) {
            Ok(b) => { let s: Self = serde_json::from_slice(&b)?; s.check()?; Ok(s) }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn check(&self) -> Result<()> {
        let zone_ok = |z: &Zone| [z.x, z.y, z.w, z.h].iter().all(|v| (0.0..=1.0).contains(v));
        if !(0.1..=0.95).contains(&self.threshold) { return Err("Threshold must be between 0.1 and 0.95".into()) }
        if !(0.0..=0.8).contains(&self.min_size) { return Err("The smallest person can be at most 80% of the picture".into()) }
        self.schedule.check()?;
        if self.ignore.len() > Self::MAX_ZONES || !self.ignore.iter().all(zone_ok) { return Err("Bad ignore zone".into()) }
        if !(5..=3600).contains(&self.empty_after) { return Err("Visit end must be between 5 and 3600 seconds".into()) }
        if !(10..=3600).contains(&self.max_clip) { return Err("Clip length must be between 10 and 3600 seconds".into()) }
        if !(100..=100_000).contains(&self.storage_mb) { return Err("Storage must be at least 100 MB".into()) }
        if self.daily_mb > self.storage_mb { return Err("The daily limit can't be larger than the space for visits".into()) }
        Ok(())
    }

    pub fn too_small(&self, d: &Detection) -> bool {
        d.bbox[2].min(1.0) - d.bbox[0].max(0.0) < self.min_size
    }

    pub fn ignores(&self, d: &Detection) -> bool {
        if self.too_small(d) { return true }
        let [y0, x0, y1, x1] = d.bbox;
        let (x, y) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
        self.ignore.iter().any(|z| z.contains(x, y))
    }
}

/// Replaces a file so that a power cut leaves either the old or the new one.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    // some of these files hold secrets: for this user only
    let mut f = File::options().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_and_zones() {
        let mut s = Settings::default();
        s.check().unwrap();
        s.ignore.push(Zone { x: 0.0, y: 0.0, w: 0.5, h: 0.5 });
        let at = |bbox| Detection { class: 0, score: 0.9, bbox };
        assert!(s.ignores(&at([0.1, 0.1, 0.3, 0.3])));
        assert!(!s.ignores(&at([0.1, 0.4, 0.3, 0.9])));
        s.min_size = 0.3;
        s.check().unwrap();
        assert!(s.ignores(&at([0.6, 0.6, 0.8, 0.9])) && !s.ignores(&at([0.6, 0.6, 0.95, 0.7])));
        // only the part inside the picture counts
        assert!(s.ignores(&at([0.8, 0.6, 1.2, 0.9])));
        s.min_size = 0.9;
        assert!(s.check().is_err());
        s.min_size = 0.0;
        s.threshold = f32::NAN;
        assert!(s.check().is_err());
        assert!(serde_json::from_str::<Settings>(r#"{"armed":false}"#).is_ok_and(|s| !s.armed && s.empty_after == 30));
    }
}
