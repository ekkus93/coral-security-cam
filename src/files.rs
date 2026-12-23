//! Saving files so that they survive interruptions, and opening what belongs
//! to a visit without being led to other files.

use crate::Result;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

/// The new content is in place, but a power cut could still bring back the old
/// one. Only a complete new `write_atomic` makes that certain, as the system
/// reports such a problem just once.
#[derive(Debug)]
pub struct Unsynced(io::Error);
impl std::fmt::Display for Unsynced {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { write!(f, "saved, but it may not survive a power cut: {}", self.0) }
}
impl std::error::Error for Unsynced {}

/// Replaces a file so that a power cut leaves either the old or the new one.
/// After an error the old one is still there, unless it is `Unsynced`.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    // never writes to a file that a link leads to
    if let Err(e) = fs::remove_file(&tmp) && e.kind() != ErrorKind::NotFound { return Err(e.into()) }
    // some of these files hold secrets: for this user only
    let mut f = File::options().write(true).create_new(true).mode(0o600).open(&tmp)?;
    f.write_all(data).and_then(|_| f.sync_all()).and_then(|_| fs::rename(&tmp, path)).inspect_err(|_| { let _ = fs::remove_file(&tmp); })?;
    sync_dir(path.parent().ok_or("no directory")?).map_err(|e| Unsynced(e).into())
}

/// Whether `write_atomic` put the new content in place, even if that isn't certain to last.
pub fn in_place(r: &Result<()>) -> bool { r.as_ref().err().is_none_or(|e| e.is::<Unsynced>()) }

/// Makes sure that new names in a directory survive a power cut.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    if broken::is(dir) { return Err(io::Error::other("sync failed")) }
    File::open(dir)?.sync_all()
}

/// Directories that can't be synced, as on a failing disk.
#[cfg(test)]
pub mod broken {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    static DIRS: Mutex<Vec<PathBuf>> = Mutex::new(vec![]);
    pub fn is(dir: &Path) -> bool { DIRS.lock().unwrap().iter().any(|d| d == dir) }
    pub fn set(dir: &Path, broken: bool) {
        let mut all = DIRS.lock().unwrap();
        all.retain(|d| d != dir);
        if broken { all.push(dir.into()) }
    }
}

/// To find out whether a line in a file is complete.
pub fn checksum(text: &str) -> u32 { text.bytes().fold(0x811c_9dc5, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193)) }

/// Which file it is, whatever its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId { dev: u64, ino: u64 }

/// Changes whenever the file or its content does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp { pub id: FileId, len: u64, changed: (i64, i64), modified: (i64, i64) }

impl Stamp {
    pub fn of(f: &File) -> io::Result<Self> {
        let m = f.metadata()?;
        Ok(Self { id: FileId { dev: m.dev(), ino: m.ino() }, len: m.len(), changed: (m.ctime(), m.ctime_nsec()), modified: (m.mtime(), m.mtime_nsec()) })
    }
}

/// A visit's directory. It stays the same one if something else gets its name.
#[derive(Debug)]
pub struct Folder(File);

impl Folder {
    /// `None` if there is none. Not if it is a link; only the directory with
    /// all visits may be one, as when they are on another disk.
    pub fn open(visits: &Path, id: i64) -> io::Result<Option<Self>> {
        match open_at(&File::open(visits)?, &id.to_string(), libc::O_DIRECTORY) {
            Ok(f) => Ok(Some(Self(f))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn id(&self) -> io::Result<FileId> { Ok(Stamp::of(&self.0)?.id) }

    /// Only a plain file of its own, not a link to one of another visit.
    pub fn file(&self, name: &str) -> io::Result<File> {
        // doesn't wait for the other end of a pipe
        let f = open_at(&self.0, name, libc::O_NONBLOCK)?;
        let m = f.metadata()?;
        if !m.is_file() || m.nlink() > 1 { return Err(foreign(name)) }
        Ok(f)
    }

    pub fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        let mut b = vec![];
        self.file(name)?.read_to_end(&mut b)?;
        Ok(b)
    }

    /// Removes a file unless it is a link, or another one than `known`. Does
    /// nothing if there is none.
    pub fn remove(&self, name: &str, known: Option<FileId>) -> io::Result<()> {
        let f = match self.file(name) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            f => f?,
        };
        if known.is_some_and(|k| Stamp::of(&f).map(|s| s.id).ok() != Some(k)) { return Err(io::Error::other(format!("{name} was replaced"))) }
        let name = CString::new(name)?;
        // SAFETY: the directory is open and the name is a C string.
        if unsafe { libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), 0) } != 0 { return Err(io::Error::last_os_error()) }
        Ok(())
    }

    /// Names of everything in it.
    pub fn names(&self) -> io::Result<Vec<String>> {
        // the same directory, not whatever has its name now
        fs::read_dir(format!("/proc/self/fd/{}", self.0.as_raw_fd()))?.map(|e| Ok(e?.file_name().to_string_lossy().into_owned())).collect()
    }
}

fn foreign(name: &str) -> io::Error { io::Error::other(format!("{name} is a link or no plain file, so it isn't used")) }

fn open_at(dir: &File, name: &str, flags: i32) -> io::Result<File> {
    let c = CString::new(name)?;
    // SAFETY: the directory is open and the name is a C string.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | flags) };
    if fd >= 0 {
        // SAFETY: nobody else has this new descriptor.
        return Ok(unsafe { File::from_raw_fd(fd) });
    }
    let e = io::Error::last_os_error();
    Err(if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) { foreign(name) } else { e })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    fn fresh(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("files-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn tells_whether_the_new_content_is_in_place() {
        let dir = fresh("atomic");
        let f = dir.join("a.json");
        write_atomic(&f, b"1").unwrap();
        // before the rename
        fs::create_dir(dir.join("a.tmp")).unwrap();
        let r = write_atomic(&f, b"2");
        assert!(r.is_err() && !in_place(&r));
        assert_eq!(fs::read(&f).unwrap(), b"1");
        fs::remove_dir(dir.join("a.tmp")).unwrap();
        // after it
        broken::set(&dir, true);
        let r = write_atomic(&f, b"3");
        assert!(r.is_err() && in_place(&r));
        assert_eq!(fs::read(&f).unwrap(), b"3");
        broken::set(&dir, false);
        assert!(in_place(&write_atomic(&f, b"4")));
        // a link can't lead it to another file
        fs::write(dir.join("other"), "x").unwrap();
        symlink(dir.join("other"), dir.join("a.tmp")).unwrap();
        write_atomic(&f, b"5").unwrap();
        assert_eq!((fs::read(&f).unwrap(), fs::read(dir.join("other")).unwrap()), (b"5".to_vec(), b"x".to_vec()));
        assert!(fs::symlink_metadata(&f).unwrap().is_file());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn opens_only_what_belongs_to_the_visit() {
        let dir = fresh("folder");
        for id in ["1", "2"] {
            fs::create_dir(dir.join(id)).unwrap();
            fs::write(dir.join(id).join("p.jpg"), id).unwrap();
        }
        let one = Folder::open(&dir, 1).unwrap().unwrap();
        assert_eq!(one.read("p.jpg").unwrap(), b"1");
        assert!(Folder::open(&dir, 3).unwrap().is_none());
        assert!(Folder::open(&dir.join("none"), 1).is_err(), "not the same as a deleted visit");
        // links of both kinds, a directory and a pipe
        symlink("../2/p.jpg", dir.join("1/soft")).unwrap();
        fs::hard_link(dir.join("2/p.jpg"), dir.join("1/hard")).unwrap();
        fs::create_dir(dir.join("1/dir")).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(dir.join("1/pipe")).status().unwrap().success());
        for name in ["soft", "hard", "dir", "pipe"] {
            assert!(one.read(name).is_err_and(|e| e.kind() != ErrorKind::NotFound), "{name}");
            assert!(one.remove(name, None).is_err(), "{name}");
            assert!(fs::symlink_metadata(dir.join("1").join(name)).is_ok(), "{name}");
        }
        symlink("2", dir.join("4")).unwrap();
        assert!(Folder::open(&dir, 4).is_err());
        // the open directory stays the right one
        fs::rename(dir.join("1"), dir.join("old")).unwrap();
        fs::rename(dir.join("4"), dir.join("1")).unwrap();
        assert_eq!(one.read("p.jpg").unwrap(), b"1");
        // only the known file is removed
        let known = Stamp::of(&one.file("p.jpg").unwrap()).unwrap().id;
        fs::write(dir.join("new"), "n").unwrap();
        fs::rename(dir.join("new"), dir.join("old/p.jpg")).unwrap();
        assert!(one.remove("p.jpg", Some(known)).is_err());
        assert_eq!(one.read("p.jpg").unwrap(), b"n");
        one.remove("p.jpg", None).unwrap();
        one.remove("p.jpg", None).unwrap();
        assert!(!one.names().unwrap().contains(&"p.jpg".to_string()));
        fs::remove_dir_all(dir).unwrap();
    }
}
