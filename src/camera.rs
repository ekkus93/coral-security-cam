//! V4L2 streaming capture (YUYV, memory-mapped buffers).

use crate::Result;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

const CAPTURE: u32 = 1; // V4L2_BUF_TYPE_VIDEO_CAPTURE
const MMAP: u32 = 1; // V4L2_MEMORY_MMAP
const FIELD_NONE: u32 = 1;
const BUF_FLAG_ERROR: u32 = 0x40;
const YUYV: u32 = u32::from_le_bytes(*b"YUYV");
/// This many incomplete frames in a row (3 s) mean the camera delivers no
/// pictures; better to fail than to watch nothing without saying so.
const MAX_SHORT: u32 = 90;

// Layouts from linux/videodev2.h on 64-bit; sizes are checked below.
#[repr(C, align(8))]
struct Format {
    kind: u32,
    _pad: u32,
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    bytesperline: u32,
    sizeimage: u32,
    _rest: [u32; 44],
}
#[repr(C)]
struct StreamParm {
    kind: u32,
    capability: u32,
    capturemode: u32,
    numerator: u32,
    denominator: u32,
    _rest: [u32; 46],
}
#[repr(C)]
struct RequestBuffers {
    count: u32,
    kind: u32,
    memory: u32,
    _rest: [u32; 2],
}
#[repr(C)]
#[derive(Default)]
struct Buffer {
    index: u32,
    kind: u32,
    bytesused: u32,
    flags: u32,
    field: u32,
    _pad: u32,
    timestamp: [u64; 2],
    timecode: [u32; 4],
    sequence: u32,
    memory: u32,
    offset: u64,
    length: u32,
    _rest: [u32; 3],
}
const _: () = assert!(size_of::<Format>() == 208);
const _: () = assert!(size_of::<StreamParm>() == 204);
const _: () = assert!(size_of::<RequestBuffers>() == 20);
const _: () = assert!(size_of::<Buffer>() == 88);

const fn request<T>(dir: u64, nr: u64) -> u64 {
    dir << 30 | (size_of::<T>() as u64) << 16 | (b'V' as u64) << 8 | nr
}
const S_FMT: u64 = request::<Format>(3, 5);
const REQBUFS: u64 = request::<RequestBuffers>(3, 8);
const QUERYBUF: u64 = request::<Buffer>(3, 9);
const QBUF: u64 = request::<Buffer>(3, 15);
const DQBUF: u64 = request::<Buffer>(3, 17);
const STREAMON: u64 = request::<i32>(1, 18);
const STREAMOFF: u64 = request::<i32>(1, 19);
const S_PARM: u64 = request::<StreamParm>(3, 22);

struct Mapping {
    ptr: *mut libc::c_void,
    len: usize,
}
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: ptr/len come from a successful mmap and are unmapped once.
        unsafe { libc::munmap(self.ptr, self.len) };
    }
}

/// Bytes in a YUYV frame (two per pixel).
fn frame_size(width: u32, height: u32) -> Result<usize> {
    (width as usize).checked_mul(height as usize).and_then(|n| n.checked_mul(2))
        .filter(|n| (1..=isize::MAX as usize).contains(n))
        .ok_or_else(|| format!("invalid frame size {width}x{height}").into())
}

/// Whether a dequeued buffer holds a whole frame inside its mapping.
/// `bytesused` is the payload (linux/videodev2.h), so 0 means no data.
fn complete(bytesused: u32, frame: usize, mapped: usize) -> bool {
    let used = bytesused as usize;
    frame <= used && used <= mapped
}

/// Counts incomplete frames in a row.
fn count_short(run: &mut u32, complete: bool) -> Result<()> {
    *run = if complete { 0 } else { *run + 1 };
    if *run >= MAX_SHORT {
        return Err(format!("camera sent {MAX_SHORT} incomplete frames in a row").into());
    }
    Ok(())
}

pub struct Camera {
    buffers: Vec<Mapping>,
    file: File,
    width: usize,
    height: usize,
    frame_len: usize,
    short: u32,
}

impl Camera {
    pub fn open(path: &str, width: u32, height: u32, fps: u32) -> Result<Self> {
        let frame_len = frame_size(width, height)?;
        let file = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK).open(path)?;
        let mut cam = Self { buffers: Vec::new(), file, width: width as usize, height: height as usize, frame_len, short: 0 };

        let mut f = Format {
            kind: CAPTURE, _pad: 0, width, height, pixelformat: YUYV, field: FIELD_NONE,
            bytesperline: 0, sizeimage: 0, _rest: [0; 44],
        };
        cam.ioctl(S_FMT, &mut f)?;
        if (f.width, f.height, f.pixelformat, f.bytesperline) != (width, height, YUYV, width.saturating_mul(2)) {
            return Err(format!("camera chose {}x{} stride {}", f.width, f.height, f.bytesperline).into());
        }
        let mut p = StreamParm {
            kind: CAPTURE, capability: 0, capturemode: 0, numerator: 1, denominator: fps, _rest: [0; 46],
        };
        cam.ioctl(S_PARM, &mut p)?;
        let mut r = RequestBuffers { count: 4, kind: CAPTURE, memory: MMAP, _rest: [0; 2] };
        cam.ioctl(REQBUFS, &mut r)?;
        for index in 0..r.count {
            let mut b = Self::buffer(index);
            cam.ioctl(QUERYBUF, &mut b)?;
            let len = b.length as usize;
            if len < cam.frame_len {
                return Err("camera buffer smaller than a frame".into());
            }
            // SAFETY: offset and length were given by the driver for this descriptor.
            let ptr = unsafe {
                libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_SHARED,
                    cam.file.as_raw_fd(), b.offset as u32 as libc::off_t)
            };
            if ptr == libc::MAP_FAILED {
                return Err(io::Error::last_os_error().into());
            }
            cam.buffers.push(Mapping { ptr, len });
            cam.ioctl(QBUF, &mut Self::buffer(index))?;
        }
        cam.ioctl(STREAMON, &mut (CAPTURE as i32))?;
        Ok(cam)
    }

    /// How many frames the driver can hold until they are fetched.
    pub fn buffers(&self) -> usize { self.buffers.len() }

    pub fn width(&self) -> usize { self.width }

    pub fn height(&self) -> usize { self.height }

    pub fn frame_len(&self) -> usize { self.frame_len }

    /// Waits for the next frame and passes it to `use_frame` before giving the
    /// buffer back to the driver. The mapping is slow to read (uncached), so
    /// copy it once. `use_frame` is called for every frame, so that callers can
    /// count them, but gets `None` if the frame is incomplete. Returns whether
    /// the frame is incomplete or the driver flagged it as damaged.
    pub fn next(&mut self, use_frame: impl FnOnce(Option<&[u8]>)) -> Result<bool> {
        let mut p = libc::pollfd { fd: self.file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        loop {
            // SAFETY: one valid pollfd.
            match unsafe { libc::poll(&mut p, 1, 3000) } {
                0 => return Err("camera timeout".into()),
                n if n < 0 => {
                    let e = io::Error::last_os_error();
                    if e.kind() != io::ErrorKind::Interrupted {
                        return Err(e.into());
                    }
                }
                _ => break,
            }
        }
        let mut b = Self::buffer(0);
        self.ioctl(DQBUF, &mut b)?;
        let map = self.buffers.get(b.index as usize).ok_or("bad buffer index")?;
        let complete = complete(b.bytesused, self.frame_len, map.len);
        // SAFETY: the mapping is live and at least frame_len long (checked by
        // complete()), and the driver doesn't write to a dequeued buffer.
        use_frame(complete.then(|| unsafe { std::slice::from_raw_parts(map.ptr.cast(), self.frame_len) }));
        let damaged = !complete || b.flags & BUF_FLAG_ERROR != 0;
        self.ioctl(QBUF, &mut Self::buffer(b.index))?;
        count_short(&mut self.short, complete)?;
        Ok(damaged)
    }

    fn buffer(index: u32) -> Buffer {
        Buffer { index, kind: CAPTURE, memory: MMAP, ..Buffer::default() }
    }

    fn ioctl<T>(&self, req: u64, arg: &mut T) -> io::Result<()> {
        // SAFETY: req encodes size_of::<T>() and T matches the kernel's layout.
        match unsafe { libc::ioctl(self.file.as_raw_fd(), req as _, arg as *mut T) } {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        let _ = self.ioctl(STREAMOFF, &mut (CAPTURE as i32));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_sizes_are_checked() {
        assert_eq!(frame_size(1280, 720).unwrap(), 1_843_200);
        assert!(frame_size(0, 720).is_err() && frame_size(1280, 0).is_err());
        assert!(frame_size(u32::MAX, u32::MAX).is_err());
    }

    #[test]
    fn short_payloads_are_rejected() {
        assert!(complete(100, 100, 128) && complete(128, 100, 128));
        assert!(!complete(0, 100, 128) && !complete(99, 100, 128));
        // more than was mapped
        assert!(!complete(129, 100, 128) && !complete(100, 100, 99));
    }

    #[test]
    fn only_a_long_run_of_short_frames_is_an_error() {
        let mut run = 0;
        for _ in 1..MAX_SHORT { count_short(&mut run, false).unwrap() }
        count_short(&mut run, true).unwrap();
        for _ in 1..MAX_SHORT { count_short(&mut run, false).unwrap() }
        assert!(count_short(&mut run, false).is_err());
    }
}
