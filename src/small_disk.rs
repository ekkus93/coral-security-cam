//! What the full-disk test may fill: only the file system that
//! scripts/test-full-disk.sh made in memory for this very run, and no further
//! than a ceiling.
use std::{fs::{self, File, Permissions}, io, os::{fd::AsRawFd, unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt}}, path::Path};

pub const SIZE: u64 = 8 << 20;

/// Takes over the disk that the script hands on: where it is, a descriptor open
/// on it, and the token in the name of its mount. It works once per mount, and
/// nothing is changed unless everything is right. What is checked is what is
/// open, so use what this returns through `/proc/self/fd`: another directory
/// with the same name later on changes nothing then.
pub fn claim(dir: Option<&str>, fd: Option<&str>, token: Option<&str>) -> Result<File, &'static str> {
    let (Some(dir), Some(fd), Some(token)) = (dir, fd, token) else { return Err("nothing was handed over: use scripts/test-full-disk.sh") };
    let fd: u32 = fd.parse().ok().filter(|&n| n > 2).ok_or("not a descriptor")?;
    if token.len() != 32 || !token.bytes().all(|b| b.is_ascii_hexdigit()) { return Err("not a token") }
    // opened anew, which stays on the same mount, so that it can be locked
    let f = File::options().read(true).custom_flags(libc::O_DIRECTORY).open(format!("/proc/self/fd/{fd}")).map_err(|_| "no directory is open there")?;
    // only one at a time gets to look at the mark set below
    f.try_lock().map_err(|_| "in use already")?;
    let own = f.as_raw_fd();
    // SAFETY: fstatfs fills the struct on success.
    let fs = unsafe {
        let mut s: libc::statfs = std::mem::zeroed();
        if libc::fstatfs(own, &mut s) != 0 { return Err("unknown file system") }
        s
    };
    if fs.f_type as i64 != 0x0102_1994 { return Err("not a tmpfs") }
    if fs.f_blocks as u64 * fs.f_bsize as u64 != SIZE { return Err("not of the expected size") }
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{own}")).map_err(|_| "unknown mount")?;
    let id = info.lines().find_map(|l| l.strip_prefix("mnt_id:")).ok_or("unknown mount")?.trim();
    // number, parent, device, root in it, where it is, options, tags, "-", type, name
    let mounts = fs::read_to_string("/proc/self/mountinfo").map_err(|_| "unknown mount")?;
    let mounts: Vec<Vec<&str>> = mounts.lines().map(|l| l.split(' ').collect()).collect();
    let m = mounts.iter().find(|m| m[0] == id).ok_or("unknown mount")?;
    if m.get(6) != Some(&"-") { return Err("others can see this mount") }
    if m.get(8) != Some(&format!("small-{token}").as_str()) { return Err("not the mount made for this run") }
    let place = fs::read_link(format!("/proc/self/fd/{own}")).map_err(|_| "unknown place")?;
    if m[3] != "/" || Path::new(m[4]) != place { return Err("only a part of a mount") }
    if mounts.iter().filter(|o| o[2] == m[2]).count() != 1 { return Err("mounted more than once") }
    // a link on the way there, or something else put there since it was opened
    let opened = f.metadata().map_err(|_| "unknown directory")?;
    let there = fs::symlink_metadata(dir).map_err(|_| "nothing there")?;
    if Path::new(dir) != place || (there.dev(), there.ino()) != (opened.dev(), opened.ino()) { return Err("not what is at that place") }
    if fs::read_dir(format!("/proc/self/fd/{own}")).map_err(|_| "unreadable")?.next().is_some() { return Err("not empty") }
    // As mounted, all three times are the same. Adding or removing anything
    // moves two of them, and the mark below survives emptying it again.
    let times = [(opened.atime(), opened.atime_nsec()), (opened.mtime(), opened.mtime_nsec()), (opened.ctime(), opened.ctime_nsec())];
    if opened.mode() & 0o7777 != 0o700 || times != [times[0]; 3] { return Err("used before") }
    f.set_permissions(Permissions::from_mode(0o750)).map_err(|_| "can't be marked as used")?;
    Ok(f)
}

/// Made-up video for one chunk, only if it fits under what is left of the ceiling.
pub fn media(left: &mut u64, bytes: usize) -> Option<Vec<u8>> {
    *left = left.checked_sub(bytes as u64)?;
    Some(crate::mp4::fake(bytes, 7, true, 1).data)
}

/// Writes zeros until no more go in, and never more than the ceiling: in large
/// pieces, then byte by byte. Returns how much was written and the last error.
pub fn fill(to: &mut impl io::Write, ceiling: u64) -> (u64, Option<io::ErrorKind>) {
    let zeros = [0; 1 << 16];
    let (mut left, mut error) = (ceiling, None);
    for size in [zeros.len(), 1] {
        while left > 0 {
            match to.write(&zeros[..left.min(size as u64) as usize]) {
                // nothing went in, and trying forever wouldn't change that
                Ok(0) => break,
                Ok(n) => left = left.saturating_sub(n as u64),
                Err(e) => { error = Some(e.kind()); break }
            }
        }
    }
    (ceiling - left, error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::fs::symlink, path::PathBuf, process::Command, time::Duration};

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn open(dir: &Path) -> (File, String) {
        let f = File::open(dir).unwrap();
        let fd = f.as_raw_fd().to_string();
        (f, fd)
    }

    #[test]
    fn refuses_a_missing_or_malformed_handoff() {
        let dir = crate::test_dir();
        let (_f, fd) = open(&dir);
        let (d, fd, t) = (dir.to_str(), Some(fd.as_str()), Some(TOKEN));
        for (dir, fd, token) in [(None, fd, t), (d, None, t), (d, fd, None)] { assert!(claim(dir, fd, token).unwrap_err().starts_with("nothing was handed over")) }
        for fd in ["", "x", "-1", "0", "2", "3.5", "/"] { assert_eq!(claim(d, Some(fd), t).unwrap_err(), "not a descriptor", "{fd}") }
        for token in ["", "0123", &TOKEN[1..], &format!("{TOKEN}0"), &"g".repeat(32)] { assert_eq!(claim(d, fd, Some(token)).unwrap_err(), "not a token", "{token}") }
        assert_eq!(claim(d, Some("999999"), t).unwrap_err(), "no directory is open there");
        let file = File::open(file!()).unwrap();
        assert_eq!(claim(d, Some(&file.as_raw_fd().to_string()), t).unwrap_err(), "no directory is open there");
        // real directories, which must never be filled
        for dir in [&*dir, "/".as_ref(), "/proc".as_ref()] {
            let (_f, fd) = open(dir);
            assert_eq!(claim(dir.to_str(), Some(&fd), t).unwrap_err(), "not a tmpfs", "{}", dir.display());
        }
    }

    #[test]
    fn the_full_disk_test_cannot_be_started_directly() {
        let mut run = Command::new(std::env::current_exe().unwrap());
        run.args(["--exact", "pipeline::tests::works_on_a_full_disk", "--ignored"]);
        for name in ["SMALL_DISK", "SMALL_DISK_FD", "SMALL_DISK_TOKEN"] { run.env_remove(name); }
        let out = run.output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(!out.status.success() && said.contains("nothing was handed over"), "{said}");
    }

    /// Runs `on_mounts` where it may mount things that nobody else sees.
    #[test]
    fn refuses_other_mounts() {
        let namespace = ["--map-root-user", "--mount", "--propagation", "private"];
        if !Command::new("unshare").args(namespace).arg("true").status().is_ok_and(|s| s.success()) {
            eprintln!("skipped: no private mounts here, so scripts/test-full-disk.sh can't run either");
            return
        }
        let base = crate::test_dir().join(format!("mounts-{}", std::process::id()));
        fs::create_dir(&base).unwrap();
        let out = Command::new("unshare").args(namespace).arg(std::env::current_exe().unwrap())
            .args(["--exact", "small_disk::tests::on_mounts", "--ignored"]).env("MOUNTS_IN", &base).output().unwrap();
        // the mounts went with the namespace
        fs::remove_dir_all(&base).unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("1 passed"), "{said}{}", String::from_utf8_lossy(&out.stderr));
    }

    fn mount(args: &[&str], from: &str, to: &Path) {
        assert!(Command::new("mount").args(args).arg(from).arg(to).status().unwrap().success(), "mount {args:?}");
    }

    /// A new directory with a new mount on it, as the script makes it.
    fn disk(base: &Path, name: &str, options: &str) -> PathBuf {
        let dir = base.join(name);
        fs::create_dir(&dir).unwrap();
        mount(&["-t", "tmpfs", "-o", options], &format!("small-{TOKEN}"), &dir);
        dir
    }

    /// Why it is refused, having checked that nothing was touched.
    fn refused(dir: &Path, handed: &str) -> &'static str {
        let look = || {
            let m = fs::metadata(format!("/proc/self/fd/{handed}")).unwrap();
            (m.mode(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec(), fs::read_dir(format!("/proc/self/fd/{handed}")).unwrap().count())
        };
        let before = look();
        let why = claim(dir.to_str(), Some(handed), Some(TOKEN)).unwrap_err();
        assert_eq!(look(), before, "{why}");
        why
    }

    #[test]
    #[ignore]
    fn on_mounts() {
        // only from refuses_other_mounts
        let Some(base) = std::env::var_os("MOUNTS_IN") else { return };
        let base = fs::canonicalize(base).unwrap();
        const NEW: &str = "size=8m,mode=700,noatime";
        // the right one, once
        let right = disk(&base, "right", NEW);
        let (_f, fd) = open(&right);
        let other = "f".repeat(32);
        assert_eq!(claim(right.to_str(), Some(&fd), Some(&other)).unwrap_err(), "not the mount made for this run");
        let claimed = claim(right.to_str(), Some(&fd), Some(TOKEN)).unwrap();
        assert_eq!(refused(&right, &fd), "in use already");
        drop(claimed);
        assert_eq!(refused(&right, &fd), "used before");

        let case = |name, options| { let dir = disk(&base, name, options); let (f, fd) = open(&dir); (dir, f, fd) };
        // emptied again, which shows in its times, or marked
        let (dir, _f, fd) = case("emptied", NEW);
        std::thread::sleep(Duration::from_millis(50));
        fs::write(dir.join("file"), "x").unwrap();
        assert_eq!(refused(&dir, &fd), "not empty");
        fs::remove_file(dir.join("file")).unwrap();
        assert_eq!(refused(&dir, &fd), "used before");
        let (dir, _f, fd) = case("marked", "size=8m,mode=750,noatime");
        assert_eq!(refused(&dir, &fd), "used before");
        for (name, options) in [("small", "size=4m,mode=700"), ("large", "size=16m,mode=700"), ("unlimited", "mode=700")] {
            let (dir, _f, fd) = case(name, options);
            assert_eq!(refused(&dir, &fd), "not of the expected size", "{name}");
        }
        let dir = base.join("ramfs");
        fs::create_dir(&dir).unwrap();
        mount(&["-t", "ramfs"], &format!("small-{TOKEN}"), &dir);
        let (_f, fd) = open(&dir);
        assert_eq!(refused(&dir, &fd), "not a tmpfs");

        let (dir, _f, fd) = case("shared", NEW);
        mount(&["--make-shared"], "none", &dir);
        assert_eq!(refused(&dir, &fd), "others can see this mount");

        // a directory on it
        let (dir, _f, _) = case("parent", NEW);
        fs::create_dir(dir.join("in")).unwrap();
        let (_in, fd) = open(&dir.join("in"));
        assert_eq!(refused(&dir.join("in"), &fd), "only a part of a mount");
        // such a directory mounted by itself
        let part = base.join("part");
        fs::create_dir(&part).unwrap();
        mount(&["--bind"], dir.join("in").to_str().unwrap(), &part);
        assert!(Command::new("umount").arg("-l").arg(&dir).status().unwrap().success());
        let (_part, fd) = open(&part);
        assert_eq!(refused(&part, &fd), "only a part of a mount");

        let (dir, _f, fd) = case("twice", NEW);
        let again = base.join("again");
        fs::create_dir(&again).unwrap();
        mount(&["--bind"], dir.to_str().unwrap(), &again);
        assert_eq!(refused(&dir, &fd), "mounted more than once");

        // a link to it, or on the way to it
        let (dir, _f, fd) = case("linked", NEW);
        symlink(&dir, base.join("link")).unwrap();
        symlink(&base, base.join("way")).unwrap();
        for path in [base.join("link"), base.join("way/linked")] { assert_eq!(refused(&path, &fd), "not what is at that place", "{}", path.display()) }
        // something else put there, the same size and name
        mount(&["-t", "tmpfs", "-o", NEW], &format!("small-{TOKEN}"), &dir);
        assert_eq!(refused(&dir, &fd), "not what is at that place");
    }

    /// Takes what it is told to, and notes what it was asked to take.
    struct Sink { takes: fn(usize) -> io::Result<usize>, asked: Vec<usize> }

    impl io::Write for Sink {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.asked.push(data.len());
            assert!(self.asked.len() < 10_000, "doesn't stop");
            (self.takes)(data.len())
        }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }

    fn filled(takes: fn(usize) -> io::Result<usize>, ceiling: u64) -> (u64, Option<io::ErrorKind>, Vec<usize>) {
        let mut sink = Sink { takes, asked: vec![] };
        let (written, error) = fill(&mut sink, ceiling);
        (written, error, sink.asked)
    }

    #[test]
    fn filling_stops_at_the_ceiling() {
        // never full
        assert_eq!(filled(Ok, 150_000), (150_000, None, vec![65_536, 65_536, 18_928]));
        assert_eq!(filled(Ok, 0), (0, None, vec![]));
        // short writes count for what went in, and no request passes the ceiling
        let (written, error, asked) = filled(|n| Ok(n.min(40_000)), 100_000);
        assert_eq!((written, error, asked), (100_000, None, vec![65_536, 60_000, 20_000]));
        // nothing goes in: once with each size
        assert_eq!(filled(|_| Ok(0), 100_000), (0, None, vec![65_536, 1]));
        let full = |_| Err(io::ErrorKind::StorageFull.into());
        assert_eq!(filled(full, 100_000), (0, Some(io::ErrorKind::StorageFull), vec![65_536, 1]));
    }

    #[test]
    fn video_stops_at_the_ceiling() {
        let mut left = 1000;
        assert_eq!(media(&mut left, 600).map(|v| v.len()), Some(600));
        for more in [401, usize::MAX] { assert!(media(&mut left, more).is_none() && left == 400) }
        assert_eq!(media(&mut left, 400).map(|v| v.len()), Some(400));
        assert!(media(&mut left, 1).is_none());
    }
}
