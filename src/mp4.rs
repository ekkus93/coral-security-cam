//! Writes H.264 as a fragmented MP4: every chunk is playable as soon as it is
//! on disk, so a power cut loses at most the last chunk.

use crate::{Result};
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Ticks per second of all sample times.
pub const TIMESCALE: u64 = 90_000;

/// One encoded picture.
#[derive(Debug, Clone)]
pub struct Sample {
    /// NAL units with 4-byte length prefixes, without SPS/PPS.
    pub data: Vec<u8>,
    pub key: bool,
    pub duration: u32,
}

/// Splits an Annex B stream (00 00 01 start codes) into NAL units.
pub fn nal_units(stream: &[u8]) -> Vec<&[u8]> {
    let mut starts = vec![];
    let mut i = 0;
    while i + 3 <= stream.len() {
        if stream[i..i + 3] == [0, 0, 1] {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let ends = starts.iter().skip(1).map(|s| s - 3).chain([stream.len()]);
    starts.iter().zip(ends).map(|(&s, e)| {
        let nal = &stream[s..e];
        // a NAL unit never ends in 0; such bytes belong to the next start code
        &nal[..nal.iter().rposition(|b| *b != 0).map_or(0, |p| p + 1)]
    }).filter(|n| !n.is_empty()).collect()
}

/// Encoded picture without its parameter sets, which go to `sets`.
pub fn sample_from_annex_b(stream: &[u8], duration: u32, sets: &mut Option<(Vec<u8>, Vec<u8>)>) -> Sample {
    let (mut data, mut key, mut sps, mut pps) = (vec![], false, None, None);
    for nal in nal_units(stream) {
        match nal[0] & 0x1f {
            7 => sps = Some(nal.to_vec()),
            8 => pps = Some(nal.to_vec()),
            kind => {
                key |= kind == 5;
                data.extend((nal.len() as u32).to_be_bytes());
                data.extend(nal);
            }
        }
    }
    if let (Some(s), Some(p)) = (sps, pps) { *sets = Some((s, p)) }
    Sample { data, key, duration }
}

fn boxed(kind: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let len = 8 + parts.iter().map(|p| p.len()).sum::<usize>();
    let mut b = Vec::with_capacity(len);
    b.extend((len as u32).to_be_bytes());
    b.extend(kind);
    for p in parts { b.extend(*p) }
    b
}
fn words(w: &[u32]) -> Vec<u8> {
    w.iter().flat_map(|w| w.to_be_bytes()).collect()
}
const MATRIX: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];

/// Bytes that are ready to be appended to a clip.
pub struct Part { bytes: Vec<u8>, ticks: u64, duration_at: u64, sets: (Vec<u8>, Vec<u8>) }

impl Part {
    /// All that will be written, including boxes and headers.
    pub fn size(&self) -> u64 { self.bytes.len() as u64 }
}

pub struct Mp4Writer {
    path: PathBuf,
    /// Created with the first chunk, so that there are no empty clips.
    out: Option<File>,
    /// Syncing failed. The system reports that only once, so a later success
    /// says nothing about what was written before.
    unsure: bool,
    len: u64,
    size: (u16, u16),
    sets: Option<(Vec<u8>, Vec<u8>)>,
    duration_at: u64,
    sequence: u32,
    time: u64,
}

impl Mp4Writer {
    pub fn new(path: &Path, width: u16, height: u16) -> Self {
        Self { path: path.into(), out: None, unsure: false, len: 0, size: (width, height), sets: None, duration_at: 0, sequence: 0, time: 0 }
    }

    pub fn seconds(&self) -> f64 {
        self.time as f64 / TIMESCALE as f64
    }

    /// Puts pictures, starting with a key frame, into the form for `append`.
    pub fn prepare(&self, samples: &[Sample], sets: &(Vec<u8>, Vec<u8>)) -> Result<Part> {
        let (mut bytes, duration_at) = match &self.sets {
            None => self.header(sets)?,
            Some(s) if s != sets => return Err("H.264 parameters changed within a clip".into()),
            Some(_) => (vec![], self.duration_at),
        };
        if !samples.first().is_some_and(|s| s.key) {
            return Err("chunk doesn't start with a key frame".into());
        }
        let mut run = vec![];
        for s in samples {
            run.extend(words(&[s.duration, s.data.len() as u32, if s.key { 0x0200_0000 } else { 0x0101_0000 }]));
        }
        let moof = |offset: u32| {
            let trun = boxed(b"trun", &[&words(&[0x0000_0701, samples.len() as u32, offset]), &run]);
            let tfdt = boxed(b"tfdt", &[&words(&[0x0100_0000]), &self.time.to_be_bytes()]);
            let traf = boxed(b"traf", &[&boxed(b"tfhd", &[&words(&[0x0002_0000, 1])]), &tfdt, &trun]);
            boxed(b"moof", &[&boxed(b"mfhd", &[&words(&[0, self.sequence + 1])]), &traf])
        };
        let len = moof(0).len() as u32;
        bytes.extend(moof(len + 8));
        bytes.extend(words(&[samples.iter().map(|s| s.data.len()).sum::<usize>() as u32 + 8]));
        bytes.extend(b"mdat");
        for s in samples { bytes.extend(&s.data) }
        Ok(Part { bytes, ticks: samples.iter().map(|s| u64::from(s.duration)).sum(), duration_at, sets: sets.clone() })
    }

    /// Writes a part made by `prepare`. If that fails, for example because the
    /// disk is full, the clip stays as it was; also returns the bytes that
    /// were written all the same.
    pub fn append(&mut self, part: Part) -> std::result::Result<(), (u64, crate::Error)> {
        if self.out.is_none() { self.out = Some(File::create(&self.path).map_err(|e| (0, e.into()))?) }
        let Some(out) = &mut self.out else { return Err((0, "no clip file".into())) };
        let mut written = 0;
        while written < part.bytes.len() {
            match out.write(&part.bytes[written..]) {
                Ok(n) if n > 0 => written += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                r => {
                    // `finish` tries this again
                    let _ = out.set_len(self.len).and_then(|_| out.seek(SeekFrom::Start(self.len)));
                    return Err((written as u64, r.err().unwrap_or_else(|| ErrorKind::WriteZero.into()).into()));
                }
            }
        }
        self.len += part.size();
        self.time += part.ticks;
        self.sequence += 1;
        (self.duration_at, self.sets) = (part.duration_at, Some(part.sets));
        Ok(())
    }

    pub fn write_chunk(&mut self, samples: &[Sample], sets: &(Vec<u8>, Vec<u8>)) -> Result<()> {
        self.append(self.prepare(samples, sets)?).map_err(|e| e.1)
    }

    /// Everything from here on fails, as on a broken disk.
    #[cfg(test)]
    pub fn break_file(&mut self) { self.out = Some(File::open("/dev/null").unwrap()) }

    /// As if a sync had failed.
    #[cfg(test)]
    pub fn fail_sync(&mut self) { self.unsure = true }

    /// Makes sure that what was written so far survives a power cut. Fails for
    /// good once it has failed, see `unsure`.
    pub fn sync(&mut self) -> Result<()> {
        if self.unsure { return Err("an earlier part may not have reached the disk".into()) }
        let r = self.out.as_ref().map_or(Ok(()), File::sync_data);
        self.unsure = r.is_err();
        Ok(r?)
    }

    /// Fills in the total length and syncs to disk. Returns seconds. If this
    /// fails, the clip needs `repair` and `copy`.
    pub fn finish(mut self) -> Result<f64> {
        if let Some(out) = &mut self.out && self.time > 0 {
            let ms = (self.time * 1000 / TIMESCALE) as u32;
            out.set_len(self.len)?;
            out.seek(SeekFrom::Start(self.duration_at))?;
            out.write_all(&ms.to_be_bytes())?;
            out.sync_all()?;
            if self.unsure { return Err("part of it may not have reached the disk".into()) }
        }
        Ok(self.seconds())
    }

    /// The start of the file, and where the total length goes.
    fn header(&self, (sps, pps): &(Vec<u8>, Vec<u8>)) -> Result<(Vec<u8>, u64)> {
        if sps.len() < 4 { return Err("bad SPS".into()) }
        let (w, h) = self.size;
        let ftyp = boxed(b"ftyp", &[b"iso5", &words(&[512]), b"iso5iso6mp41"]);
        let avcc = boxed(b"avcC", &[&[1, sps[1], sps[2], sps[3], 0xff, 0xe1], &(sps.len() as u16).to_be_bytes(), sps,
            &[1], &(pps.len() as u16).to_be_bytes(), pps]);
        let avc1 = boxed(b"avc1", &[&[0, 0, 0, 0, 0, 0, 0, 1], &[0; 16], &w.to_be_bytes(), &h.to_be_bytes(),
            &words(&[0x48_0000, 0x48_0000, 0]), &[0, 1], &[0; 32], &[0, 0x18, 0xff, 0xff], &avcc]);
        let stbl = boxed(b"stbl", &[&boxed(b"stsd", &[&words(&[0, 1]), &avc1]), &boxed(b"stts", &[&words(&[0, 0])]),
            &boxed(b"stsc", &[&words(&[0, 0])]), &boxed(b"stsz", &[&words(&[0, 0, 0])]), &boxed(b"stco", &[&words(&[0, 0])])]);
        let dinf = boxed(b"dinf", &[&boxed(b"dref", &[&words(&[0, 1]), &boxed(b"url ", &[&words(&[1])])])]);
        let minf = boxed(b"minf", &[&boxed(b"vmhd", &[&words(&[1, 0, 0])]), &dinf, &stbl]);
        let hdlr = boxed(b"hdlr", &[&words(&[0, 0]), b"vide", &[0; 12], b"video\0"]);
        let mdhd = boxed(b"mdhd", &[&words(&[0, 0, 0, TIMESCALE as u32, 0, 0x55c4_0000])]);
        let mdia = boxed(b"mdia", &[&mdhd, &hdlr, &minf]);
        let tkhd = boxed(b"tkhd", &[&words(&[3, 0, 0, 1, 0, 0, 0, 0, 0, 0]), &words(&MATRIX),
            &words(&[u32::from(w) << 16, u32::from(h) << 16])]);
        let mvhd = boxed(b"mvhd", &[&words(&[0, 0, 0, 1000, 0, 0x10000, 0x0100_0000, 0, 0]), &words(&MATRIX), &[0; 24], &words(&[2])]);
        let mehd = boxed(b"mehd", &[&words(&[0, 0])]);
        let trex = boxed(b"trex", &[&words(&[0, 1, 1, 0, 0, 0])]);
        let trak = boxed(b"trak", &[&tkhd, &mdia]);
        // moov header + mvhd + trak + mvex header + mehd header and version
        let duration_at = (ftyp.len() + 8 + mvhd.len() + trak.len() + 8 + 12) as u64;
        let moov = boxed(b"moov", &[&mvhd, &trak, &boxed(b"mvex", &[&mehd, &trex])]);
        Ok(([ftyp, moov].concat(), duration_at))
    }
}

/// The start of a clip as a complete file: whole chunks until `limit` seconds
/// are reached. Works while the clip is still being written.
pub fn first_seconds(path: &Path, limit: f64) -> Result<Option<Vec<u8>>> {
    let mut f = BufReader::new(File::open(path)?);
    let (mut out, mut ticks) = (vec![], 0);
    while (ticks as f64) < limit * TIMESCALE as f64 {
        // ftyp and moov come first, then pairs of moof and mdat
        let mut pair = vec![];
        let mut chunk = None;
        for _ in 0..2 {
            let mut head = [0; 8];
            match f.read_exact(&mut head) {
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
                r => r?,
            }
            let size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
            if size < 8 { return Err("damaged clip".into()) }
            let start = pair.len() + 8;
            pair.extend(head);
            if (&mut f).take(size - 8).read_to_end(&mut pair)? as u64 != size - 8 { break }
            match &head[4..] {
                b"moof" => chunk = Some(moof_chunk(&pair[start..])?),
                b"mdat" => match chunk {
                    Some((t, bytes)) if bytes + 8 == size => ticks += t,
                    _ => return Err("damaged clip".into()),
                },
                b"moov" => {}
                _ => continue,
            }
            if &head[4..] != b"moof" { out.append(&mut pair) }
        }
        if !pair.is_empty() || f.fill_buf()?.is_empty() { break }
    }
    if ticks == 0 { return Ok(None) }
    let at = out.windows(4).position(|w| w == b"mehd").ok_or("clip without mehd")? + 8;
    out[at..at + 4].copy_from_slice(&((ticks * 1000 / TIMESCALE) as u32).to_be_bytes());
    Ok(Some(out))
}

/// Length and bytes of the chunk that a moof (without its box header) describes.
fn moof_chunk(b: &[u8]) -> Result<(u64, u64)> {
    // sizes of mfhd, traf header, tfhd, tfdt and trun header, as written above
    let samples = b.get(16 + 8 + 16 + 20 + 20..).ok_or("short moof")?;
    let word = |b: &[u8]| u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    Ok(samples.as_chunks::<12>().0.iter().fold((0, 0), |(ticks, bytes), s| (ticks + word(s), bytes + word(&s[4..]))))
}

/// Writes all of a clip to a new file that replaces it, for data that may not
/// have reached the disk although it can still be read. On failure the clip
/// stays as it was; also returns the bytes that were written all the same.
pub fn copy(path: &Path) -> std::result::Result<(), (u64, crate::Error)> {
    let tmp = path.with_extension("tmp");
    let mut written = 0;
    let mut run = || -> Result<()> {
        let (mut from, mut to) = (File::open(path)?, File::create(&tmp)?);
        let mut buffer = vec![0; 1 << 16];
        loop {
            let n = match from.read(&mut buffer) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                r => r?,
            };
            if n == 0 { break }
            let mut done = 0;
            while done < n {
                match to.write(&buffer[done..n]) {
                    Ok(0) => return Err(std::io::Error::from(ErrorKind::WriteZero).into()),
                    Ok(m) => { done += m; written += m as u64 }
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        to.sync_all()?;
        Ok(std::fs::rename(&tmp, path)?)
    };
    let r = run();
    r.map_err(|e| { let _ = std::fs::remove_file(&tmp); (written, e) })
}

/// Whether a moov (without its box header) has all that a player needs.
fn can_start(b: &[u8]) -> bool {
    [b"trak", b"avcC", b"trex", b"mehd"].iter().all(|name| b.windows(4).any(|w| w == *name))
}

/// Whether only the start of the name was written, and zeros for the rest.
fn unfinished(name: &[u8], whole: &[u8; 4]) -> bool {
    let n = name.iter().position(|b| *b == 0).unwrap_or(4);
    name[..n] == whole[..n] && name[n..].iter().all(|b| *b == 0)
}

/// Cuts off a chunk that a power cut left half written and fills in the
/// length. Returns that in seconds, or `None` if there is no complete chunk or
/// the file isn't built like ours; then it is left alone.
/// A complete clip isn't changed either, so this can also be used as a check.
pub fn repair(path: &Path) -> Result<Option<f64>> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let (mut at, mut good, mut ticks) = (0, 0, 0u64);
    // ticks and bytes that the last moof announced
    let mut pending = None;
    let (mut duration_at, mut noted) = (None, 0);
    while at + 8 <= len {
        f.seek(SeekFrom::Start(at))?;
        let mut head = [0; 8];
        f.read_exact(&mut head)?;
        let size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
        // Is this the incomplete end, or damage with more video behind it?
        let next = if pending.is_some() { b"mdat" } else { b"moof" };
        if duration_at.is_some() && &head[4..] != next {
            if unfinished(&head[4..], next) { break }
            return Ok(None);
        }
        if size < 8 || at + size > len { break }
        let mut body = || -> Result<Vec<u8>> {
            let mut b = vec![0; size as usize - 8];
            f.read_exact(&mut b)?;
            Ok(b)
        };
        match &head[4..] {
            b"ftyp" if at == 0 => {}
            b"moov" if duration_at.is_none() && size < 1 << 20 => {
                let b = body()?;
                if !can_start(&b) { return Ok(None) }
                let Some(i) = b.windows(4).position(|w| w == b"mehd") else { return Ok(None) };
                let Some(ms) = b.get(i + 8..i + 12) else { return Ok(None) };
                duration_at = Some(at + 8 + i as u64 + 8);
                noted = u32::from_be_bytes([ms[0], ms[1], ms[2], ms[3]]);
            }
            b"moof" if duration_at.is_some() && size < 1 << 20 => {
                let Ok(chunk) = moof_chunk(&body()?) else { return Ok(None) };
                pending = Some(chunk);
            }
            b"mdat" => match pending.take() {
                Some((t, bytes)) if bytes + 8 == size => { ticks += t; good = at + size }
                _ => return Ok(None),
            },
            _ => return Ok(None),
        }
        at += size;
    }
    let Some(duration_at) = duration_at.filter(|_| ticks > 0) else { return Ok(None) };
    let ms = (ticks * 1000 / TIMESCALE) as u32;
    if good != len || noted != ms {
        let mut f = File::options().write(true).open(path)?;
        f.set_len(good)?;
        f.seek(SeekFrom::Start(duration_at))?;
        f.write_all(&ms.to_be_bytes())?;
        f.sync_all()?;
    }
    Ok(Some(ticks as f64 / TIMESCALE as f64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_nal_units() {
        let s = [0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 0, 0, 3, 1];
        assert_eq!(nal_units(&s), [&[0x67, 1][..], &[0x68, 2], &[0x65, 0, 0, 3, 1]]);
        let mut sets = None;
        let sample = sample_from_annex_b(&s, 6000, &mut sets);
        assert!(sample.key);
        assert_eq!(sample.data, [0, 0, 0, 5, 0x65, 0, 0, 3, 1]);
        assert_eq!(sets, Some((vec![0x67, 1], vec![0x68, 2])));
    }

    #[test]
    fn length_lands_in_mehd() {
        let path = crate::test_dir().join(format!("mp4-test-{}.mp4", std::process::id()));
        let mut w = Mp4Writer::new(&path, 1280, 720);
        let sets = (vec![0x67, 66, 0, 31], vec![0x68, 1]);
        let sample = |key| Sample { data: vec![0, 0, 0, 1, 9], key, duration: 6000 };
        w.write_chunk(&[sample(true), sample(false)], &sets).unwrap();
        assert!(w.write_chunk(&[sample(false)], &sets).is_err());
        let part = w.prepare(&[sample(true)], &sets).unwrap();
        assert_eq!(part.size(), 8 + 16 + 8 + 16 + 20 + 20 + 12 + 8 + 5, "all boxes and one picture");
        assert!((w.finish().unwrap() - 0.1333).abs() < 0.001);
        let file = std::fs::read(&path).unwrap();
        // cut in the middle of a second chunk
        let mut cut = file.clone();
        let second = file.windows(4).position(|w| w == b"moof").unwrap() - 4;
        cut.extend(&file[second..file.len() - 3]);
        // never finished, so the length is still missing
        let at = file.windows(4).position(|w| w == b"mehd").unwrap() + 8;
        cut[at..at + 4].fill(0);
        std::fs::write(&path, &cut).unwrap();
        assert!((repair(&path).unwrap().unwrap() - 0.1333).abs() < 0.001);
        assert_eq!(std::fs::read(&path).unwrap(), file);
        std::fs::write(&path, &file[..second + 9]).unwrap();
        assert_eq!(repair(&path).unwrap(), None);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(file[at..at + 4], 133u32.to_be_bytes());
        // the boxes add up to the file
        let mut i = 0;
        while i < file.len() { i += u32::from_be_bytes(file[i..i + 4].try_into().unwrap()) as usize }
        assert_eq!(i, file.len());
    }

    #[test]
    fn only_repairs_what_it_understands() {
        let path = crate::test_dir().join("mp4-shape-test.mp4");
        let mut w = Mp4Writer::new(&path, 1280, 720);
        for _ in 0..3 { w.write_chunk(&[Sample { data: vec![0, 0, 0, 1, 9], key: true, duration: 90_000 }], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap() }
        w.finish().unwrap();
        let good = std::fs::read(&path).unwrap();
        let mut boxes = vec![];
        let mut i = 0;
        while i < good.len() { boxes.push(i); i += u32::from_be_bytes(good[i..i + 4].try_into().unwrap()) as usize }
        assert_eq!(boxes.len(), 8);
        let find = |name: &[u8]| good.windows(4).position(|w| w == name).unwrap();
        let renamed = |at: usize| { let mut b = good.clone(); b[at..at + 4].copy_from_slice(b"free"); b };
        let without = |i: usize| [&good[..boxes[i]], good.get(*boxes.get(i + 1).unwrap_or(&good.len())..).unwrap()].concat();
        let mut longer = good.clone();
        longer[boxes[4] + 3] += 1; // a moof that swallows a byte of its mdat
        let mut other = good.clone();
        let size = other[boxes[2]..].windows(4).position(|w| w == b"trun").unwrap() + boxes[2] + 4 + 12 + 4;
        other[size + 3] += 1; // announces more than there is
        for (what, b) in [("moov", renamed(boxes[1] + 4)), ("trak", renamed(find(b"trak"))), ("avcC", renamed(find(b"avcC"))), ("trex", renamed(find(b"trex"))), ("mehd", renamed(find(b"mehd"))),
            ("no moov", without(1)), ("no moof", without(4)), ("no mdat", without(3)), ("moof renamed", renamed(boxes[4] + 4)), ("mdat renamed", renamed(boxes[5] + 4)), ("size", longer), ("bytes", other)] {
            std::fs::write(&path, &b).unwrap();
            assert_eq!(repair(&path).unwrap_or(None), None, "{what}");
            assert!(std::fs::read(&path).unwrap() == b, "{what} was changed");
        }
        // zeros instead of the end
        for i in [6, 7] { for part in 0..8 {
            std::fs::write(&path, [&good[..boxes[i] + part], &[0; 4096][..]].concat()).unwrap();
            assert_eq!(repair(&path).unwrap(), Some(2.0), "{i} {part}");
        } }
        // only the end is missing
        for (len, seconds) in [(boxes[7] + 9, 2.0), (boxes[6] + 3, 2.0), (boxes[5] + 8, 1.0), (good.len() - 1, 2.0)] {
            std::fs::write(&path, &good[..len]).unwrap();
            assert_eq!(repair(&path).unwrap(), Some(seconds));
            assert_eq!(first_seconds(&path, 30.0).unwrap().unwrap(), std::fs::read(&path).unwrap());
        }
    }

    #[test]
    fn a_copy_replaces_the_clip_or_leaves_it() {
        use std::os::unix::fs::MetadataExt;
        let path = crate::test_dir().join("mp4-copy-test.mp4");
        let data: Vec<u8> = (0..200_000u32).map(|i| ((i * 7) >> 3) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let first = std::fs::metadata(&path).unwrap().ino();
        copy(&path).unwrap();
        assert!(std::fs::read(&path).unwrap() == data && std::fs::metadata(&path).unwrap().ino() != first);
        // a full disk
        let tmp = path.with_extension("tmp");
        std::os::unix::fs::symlink("/dev/full", &tmp).unwrap();
        assert_eq!(copy(&path).unwrap_err().0, 0);
        assert!(std::fs::read(&path).unwrap() == data && std::fs::symlink_metadata(&tmp).is_err());
    }

    #[test]
    fn a_failed_sync_is_not_forgotten() {
        let mut w = Mp4Writer::new(&crate::test_dir().join("mp4-sync-test.mp4"), 1280, 720);
        w.write_chunk(&[Sample { data: vec![0, 0, 0, 1, 9], key: true, duration: 6000 }], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap();
        w.sync().unwrap();
        w.fail_sync();
        for _ in 0..2 { assert!(w.sync().is_err(), "the system would call it a success now") }
        assert!(w.finish().is_err());
    }

    #[test]
    fn a_failed_write_leaves_the_clip_as_it_was() {
        let path = crate::test_dir().join("mp4-full-test.mp4");
        let sets = (vec![0x67, 66, 0, 31], vec![0x68, 1]);
        let sample = Sample { data: vec![0, 0, 0, 1, 9], key: true, duration: 6000 };
        let mut w = Mp4Writer::new(&path, 1280, 720);
        w.write_chunk(std::slice::from_ref(&sample), &sets).unwrap();
        // /dev/full fails like a full disk
        let real = w.out.replace(File::options().write(true).open("/dev/full").unwrap());
        assert!(w.write_chunk(std::slice::from_ref(&sample), &sets).is_err());
        w.out = real;
        w.write_chunk(std::slice::from_ref(&sample), &sets).unwrap();
        assert!((w.finish().unwrap() - 2.0 / 15.0).abs() < 0.001);
        assert!((repair(&path).unwrap().unwrap() - 2.0 / 15.0).abs() < 0.001);
        // nothing written, no file
        std::fs::remove_file(&path).unwrap();
        assert_eq!(Mp4Writer::new(&path, 1280, 720).finish().unwrap(), 0.0);
        assert!(!path.exists());
    }
}
