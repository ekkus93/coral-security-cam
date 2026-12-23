//! What the full-disk test may fill: only a file system in memory that it makes
//! for itself, and no further than a ceiling.
use std::{ffi::{CStr, CString}, fs::{self, File}, io, os::{fd::{AsRawFd, FromRawFd, OwnedFd}, unix::fs::MetadataExt}, path::Path, ptr};

pub const SIZE: u64 = 8 << 20;

/// A new, empty tmpfs of SIZE that is attached to no directory: it is not in the
/// mount table, the way in is this process's `/proc/self/fd`, and it is gone once
/// what is returned is closed. Nothing is taken from outside, so there is nothing
/// to point elsewhere. Don't resolve such a path to a name (`canonicalize`): it
/// would be one on the real disk. Only the namespace that
/// scripts/test-full-disk.sh makes (or root) may do this.
pub fn new() -> Result<File, String> { made(SIZE) }

/// Mounts and checks; only the tests ask for another size than SIZE.
fn made(size: u64) -> Result<File, String> {
    let disk = mount(size).map_err(|e| format!("no disk can be made, use scripts/test-full-disk.sh: {e}"))?;
    check(&disk, &[".", "/", "/tmp"].map(Path::new))?;
    Ok(disk)
}

fn mount(size: u64) -> io::Result<File> {
    fn done(result: libc::c_long) -> io::Result<libc::c_long> {
        if result < 0 { Err(io::Error::last_os_error()) } else { Ok(result) }
    }
    // SAFETY: only for a system call that has just returned a new descriptor.
    let owned = |result| done(result).map(|fd| File::from(unsafe { OwnedFd::from_raw_fd(fd as i32) }));
    // SAFETY: the name ends in zero.
    let fs = owned(unsafe { libc::syscall(libc::SYS_fsopen, c"tmpfs".as_ptr(), libc::FSOPEN_CLOEXEC) })?;
    let config = |command: libc::c_uint, key: Option<&CStr>, value: Option<&CStr>| {
        let [key, value] = [key, value].map(|s| s.map_or(ptr::null(), CStr::as_ptr));
        // SAFETY: the strings end in zero and outlive the call.
        done(unsafe { libc::syscall(libc::SYS_fsconfig, fs.as_raw_fd(), command, key, value, 0) })
    };
    config(libc::FSCONFIG_SET_STRING, Some(c"size"), Some(&CString::new(size.to_string())?))?;
    config(libc::FSCONFIG_SET_STRING, Some(c"mode"), Some(c"0700"))?;
    config(libc::FSCONFIG_CMD_CREATE, None, None)?;
    // SAFETY: takes no pointers.
    owned(unsafe { libc::syscall(libc::SYS_fsmount, fs.as_raw_fd(), libc::FSMOUNT_CLOEXEC, 0) })
}

/// Looks at what is open, before anything is written there: a tmpfs of SIZE,
/// empty, and none of the file systems that `others` are on.
fn check(disk: &File, others: &[&Path]) -> Result<(), &'static str> {
    // SAFETY: fstatfs fills the struct on success.
    let fs = unsafe {
        let mut s: libc::statfs = std::mem::zeroed();
        if libc::fstatfs(disk.as_raw_fd(), &mut s) != 0 { return Err("unknown file system") }
        s
    };
    if fs.f_type as i64 != 0x0102_1994 { return Err("not a tmpfs") }
    if fs.f_blocks as u64 * fs.f_bsize as u64 != SIZE { return Err("not of the expected size") }
    if fs::read_dir(format!("/proc/self/fd/{}", disk.as_raw_fd())).map_err(|_| "unreadable")?.next().is_some() { return Err("not empty") }
    let device = disk.metadata().map_err(|_| "unknown device")?.dev();
    for other in others {
        if fs::metadata(other).map_err(|_| "unknown device")?.dev() == device { return Err("not a disk of its own") }
    }
    Ok(())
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
    use std::{os::unix::fs::PermissionsExt, process::Command};

    #[test]
    fn refuses_what_is_not_a_new_disk() {
        // real directories, which must never be filled; they are only looked at
        for dir in [&*crate::test_dir(), "/".as_ref(), "/proc".as_ref()] {
            assert_eq!(check(&File::open(dir).unwrap(), &[]), Err("not a tmpfs"), "{}", dir.display());
        }
    }

    #[test]
    fn the_full_disk_test_cannot_be_started_directly() {
        // as root, or inside a namespace already, it would get a disk of its own and run
        if new().is_ok() {
            eprintln!("skipped: disks can be made here");
            return
        }
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "pipeline::tests::works_on_a_full_disk", "--ignored"]).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(!out.status.success() && said.contains("no disk can be made") && said.contains("Operation not permitted"), "{said}");
    }

    /// Runs `in_a_namespace` where disks can be made.
    #[test]
    fn makes_private_disks() {
        let namespace = ["--map-root-user", "--mount", "--propagation", "private"];
        if !Command::new("unshare").args(namespace).arg("true").status().is_ok_and(|s| s.success()) {
            eprintln!("skipped: no namespaces here, so scripts/test-full-disk.sh can't run either");
            return
        }
        let out = Command::new("unshare").args(namespace).arg(std::env::current_exe().unwrap())
            .args(["--exact", "small_disk::tests::in_a_namespace", "--ignored", "--nocapture"]).env("IN_NAMESPACE", "1").output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("looked at the disks"), "{said}{}", String::from_utf8_lossy(&out.stderr));
    }

    /// Alone in its process, so nothing else opens a descriptor in between.
    #[test]
    #[ignore]
    fn in_a_namespace() {
        // only from makes_private_disks
        if std::env::var_os("IN_NAMESPACE").is_none() { return }
        let mounts = || fs::read_to_string("/proc/self/mountinfo").unwrap();
        let before = mounts();
        let [a, b] = [new().unwrap(), new().unwrap()];
        let path = |disk: &File| format!("/proc/self/fd/{}", disk.as_raw_fd());
        let [in_a, in_b] = [&a, &b].map(path);
        let (on_a, on_b) = (a.metadata().unwrap(), b.metadata().unwrap());
        assert_ne!(on_a.dev(), on_b.dev());
        assert_eq!(fs::metadata(&in_a).unwrap().permissions().mode() & 0o7777, 0o700);
        // attached nowhere
        assert_eq!(mounts(), before);
        for dev in [on_a.dev(), on_b.dev()] {
            let number = format!(" {}:{} ", libc::major(dev), libc::minor(dev));
            assert!(!before.contains(&number), "{number}");
        }
        // programs started from here don't get it
        assert!(!Command::new("test").args(["-e", &in_a]).status().unwrap().success());
        // usable as a directory, and nothing of one is on the other
        fs::write(format!("{in_a}/new"), "x").unwrap();
        fs::rename(format!("{in_a}/new"), format!("{in_a}/file")).unwrap();
        assert_eq!(fs::read_dir(&in_b).unwrap().count(), 0);

        assert_eq!(check(&a, &[]), Err("not empty"));
        assert_eq!(check(&b, &[Path::new(&in_b)]), Err("not a disk of its own"));
        assert_eq!(check(&b, &[Path::new("/nowhere")]), Err("unknown device"));
        // smaller, larger and without a limit
        for size in [SIZE / 2, SIZE * 2, 0] { assert_eq!(made(size).unwrap_err(), "not of the expected size", "{size}") }

        drop(a);
        assert_eq!(fs::metadata(&in_a).unwrap_err().kind(), io::ErrorKind::NotFound);
        println!("looked at the disks");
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
