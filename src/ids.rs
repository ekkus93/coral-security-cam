//! Numbers for visits. None is ever given out twice, so an old link never
//! leads to another visit, whatever is known about deleted ones.

use crate::{Result, files::{checksum, write_atomic}};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Older versions used the start in ms since 1970, which stays below this until
/// the year 10889, and later random numbers from 2^52 to 2^53. So nothing
/// between these was used before. JavaScript can hold all of them exactly.
pub const NEW_IDS: i64 = 1 << 48;
const END: i64 = 1 << 52;
/// So many are set aside at once, to write less often. Those that weren't used
/// before a restart are skipped.
const BLOCK: i64 = 64;

/// The files say which number no visit has reached yet. The second is for when
/// the first one gets damaged.
pub struct Ids { files: [PathBuf; 2], next: Mutex<Option<(i64, i64)>> }

impl Ids {
    pub fn new(visits: &Path) -> Self { Self { files: ["next-id", "next-id-2"].map(|f| visits.join(f)), next: Mutex::default() } }

    /// Notes where the numbers start, so that it shows later if that gets lost.
    /// `new`: there is nothing from an earlier start.
    pub fn prepare(&self, new: bool) {
        if !self.files.iter().all(|f| fs::symlink_metadata(f).is_err_and(|e| e.kind() == ErrorKind::NotFound)) { return }
        if !new {
            eprintln!("The files next-id and next-id-2, with the numbers that visits have had, are missing. New visits get numbers from a random place, \
                so it is very unlikely, but not impossible, that an old link leads to a new visit. Restore one of the files from a backup to be certain.");
        }
        // `next` tries again
        if let Err(e) = self.load().and_then(|n| self.write(n)) { eprintln!("can't note where the numbers of visits start: {e}") }
    }

    /// Says that no visit has reached this number. Twice, so that either one is enough.
    fn write(&self, end: i64) -> Result<()> {
        let text = end.to_string();
        let text = format!("{text} {:08x}\n", checksum(&text));
        for f in &self.files { write_atomic(f, text.as_bytes())? }
        Ok(())
    }

    /// Fails rather than giving out a number that may have been used.
    pub fn next(&self) -> Result<i64> {
        let mut state = self.next.lock().unwrap();
        let (next, end) = match *state { Some(s) => s, None => { let n = self.load()?; (n, n) } };
        let mut end = end;
        if next == end {
            end = next + BLOCK;
            if end > END { return Err("there are no numbers left for visits".into()) }
            self.write(end)?;
        }
        *state = Some((next + 1, end));
        Ok(next)
    }

    fn load(&self) -> Result<i64> {
        let mut found = None;
        let mut problem = None;
        for f in &self.files {
            match fs::read_to_string(f) {
                Ok(t) => match read(&t) {
                    Some(n) => found = found.max(Some(n)),
                    None => problem = Some(format!("{} is damaged", f.display())),
                },
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => problem = Some(format!("{}: {e}", f.display())),
            }
        }
        if let Some(n) = found { return Ok(n) }
        if let Some(p) = problem { return Err(format!("can't tell which numbers visits have used: {p}").into()) }
        // The first start, or both files are gone. A random place keeps clear
        // of numbers that are no longer known.
        let mut b = [0; 8];
        getrandom::fill(&mut b)?;
        Ok(NEW_IDS + (u64::from_ne_bytes(b) % (END - NEW_IDS - (1 << 40)) as u64) as i64)
    }
}

fn read(text: &str) -> Option<i64> {
    let (n, sum) = text.strip_suffix('\n')?.split_once(' ')?;
    if format!("{:08x}", checksum(n)) != sum { return None }
    n.parse().ok().filter(|n| (NEW_IDS..=END).contains(n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::broken;

    fn fresh(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ids-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn never_repeats_a_number() {
        let dir = fresh("repeat");
        let mut last = 0;
        for start in 0..5 {
            let ids = Ids::new(&dir);
            for _ in 0..BLOCK + 3 {
                let n = ids.next().unwrap();
                assert!(n > last && (NEW_IDS..END).contains(&n) && n < 1 << 53);
                last = n;
            }
            // one file is enough
            let f = dir.join(["next-id", "next-id-2"][start % 2]);
            if start < 2 { fs::remove_file(f).unwrap() } else { fs::write(f, "12").unwrap() }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_when_it_cannot_know() {
        let dir = fresh("refuse");
        let first = Ids::new(&dir).next().unwrap();
        let good = fs::read(dir.join("next-id")).unwrap();
        for bad in [&b""[..], &good[..good.len() - 1], &good[1..], b"281474976710700 00000000\n"] {
            for f in ["next-id", "next-id-2"] { fs::write(dir.join(f), bad).unwrap() }
            let ids = Ids::new(&dir);
            assert!(ids.next().is_err());
            // it may only have been unreadable for a while
            fs::write(dir.join("next-id-2"), &good).unwrap();
            assert_eq!(ids.next().unwrap(), first + BLOCK);
            fs::write(dir.join("next-id"), &good).unwrap();
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn gives_out_nothing_that_is_not_noted() {
        let dir = fresh("noted");
        let ids = Ids::new(&dir);
        broken::set(&dir, true);
        assert!(ids.next().is_err());
        assert!(ids.next().is_err());
        broken::set(&dir, false);
        let a = ids.next().unwrap();
        // the first file was written, the second one wasn't
        for _ in 1..BLOCK { ids.next().unwrap(); }
        fs::create_dir(dir.join("next-id-2.tmp")).unwrap();
        assert!(ids.next().is_err());
        assert!(Ids::new(&dir).next().is_err());
        fs::remove_dir(dir.join("next-id-2.tmp")).unwrap();
        assert!(Ids::new(&dir).next().unwrap() >= a + BLOCK);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn starts_anywhere_without_any_history() {
        let dir = fresh("history");
        let starts: std::collections::HashSet<i64> = (0..20).map(|_| {
            for f in ["next-id", "next-id-2"] { let _ = fs::remove_file(dir.join(f)); }
            Ids::new(&dir).next().unwrap()
        }).collect();
        assert_eq!(starts.len(), 20);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn notes_the_start_before_the_first_visit() {
        let dir = fresh("prepare");
        Ids::new(&dir).prepare(true);
        assert!(["next-id", "next-id-2"].iter().all(|f| dir.join(f).exists()), "losing one of them must be noticed");
        let first = Ids::new(&dir).next().unwrap();
        // doesn't touch what is there, whatever state it is in
        for (one, other) in [("next-id", "next-id-2"), ("next-id-2", "next-id")] {
            fs::write(dir.join(one), "damaged").unwrap();
            let (kept, saved) = (fs::read(dir.join(other)).unwrap(), dir.join("saved"));
            Ids::new(&dir).prepare(false);
            assert!(fs::read(dir.join(one)).unwrap() == b"damaged" && fs::read(dir.join(other)).unwrap() == kept);
            fs::rename(dir.join(other), &saved).unwrap();
            Ids::new(&dir).prepare(false);
            assert!(Ids::new(&dir).next().is_err());
            fs::rename(saved, dir.join(other)).unwrap();
            assert!(Ids::new(&dir).next().unwrap() > first);
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
