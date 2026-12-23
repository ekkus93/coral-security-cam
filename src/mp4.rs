//! Writes H.264 as a fragmented MP4: every chunk is playable as soon as it is
//! on disk, so a power cut loses at most the last chunk.

use crate::Result;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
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

/// Describes the pictures of a chunk, given as duration, bytes and key frame.
fn moof(sequence: u32, time: u64, samples: &[(u32, u32, bool)]) -> Vec<u8> {
    let run = words(&samples.iter().flat_map(|&(duration, size, key)| [duration, size, if key { KEY } else { 0x0101_0000 }]).collect::<Vec<_>>());
    let size = (MOOF + run.len()) as u32;
    let trun = boxed(b"trun", &[&words(&[0x0000_0701, samples.len() as u32, size + 8]), &run]);
    let tfdt = boxed(b"tfdt", &[&words(&[0x0100_0000]), &time.to_be_bytes()]);
    let traf = boxed(b"traf", &[&boxed(b"tfhd", &[&words(&[0x0002_0000, 1])]), &tfdt, &trun]);
    boxed(b"moof", &[&boxed(b"mfhd", &[&words(&[0, sequence])]), &traf])
}
/// Marks a key frame.
const KEY: u32 = 0x0200_0000;
/// Bytes of a moof without its samples, and where its sequence number is.
const MOOF: usize = 8 + 16 + 8 + 16 + 20 + 20;
const SEQUENCE: usize = 8 + 12;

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
        let run: Vec<_> = samples.iter().map(|s| (s.duration, s.data.len() as u32, s.key)).collect();
        bytes.extend(moof(self.sequence + 1, self.time, &run));
        bytes.extend(words(&[samples.iter().map(|s| s.data.len()).sum::<usize>() as u32 + 8]));
        bytes.extend(b"mdat");
        for s in samples { bytes.extend(&s.data) }
        Ok(Part { bytes, ticks: samples.iter().map(|s| u64::from(s.duration)).sum(), duration_at, sets: sets.clone() })
    }

    /// Bytes in the file so far.
    pub fn size(&self) -> u64 { self.len }

    /// Writes a part made by `prepare`. If that fails, for example because the
    /// disk is full, also returns the bytes that were written all the same;
    /// call `trim` then.
    pub fn append(&mut self, part: Part) -> std::result::Result<(), (u64, crate::Error)> {
        if self.out.is_none() { self.out = Some(File::create(&self.path).map_err(|e| (0, e.into()))?) }
        let Some(out) = &mut self.out else { return Err((0, "no clip file".into())) };
        let mut written = 0;
        while written < part.bytes.len() {
            match out.write(&part.bytes[written..]) {
                Ok(n) if n > 0 => written += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                r => return Err((written as u64, r.err().unwrap_or_else(|| ErrorKind::WriteZero.into()).into())),
            }
        }
        self.len += part.size();
        self.time += part.ticks;
        self.sequence += 1;
        (self.duration_at, self.sets) = (part.duration_at, Some(part.sets));
        Ok(())
    }

    /// Removes what a failed `append` left. `finish` tries it again.
    pub fn trim(&mut self) {
        if let Some(out) = &mut self.out { let _ = out.set_len(self.len).and_then(|_| out.seek(SeekFrom::Start(self.len))); }
    }

    #[cfg(test)]
    pub fn write_chunk(&mut self, samples: &[Sample], sets: &(Vec<u8>, Vec<u8>)) -> Result<()> {
        self.append(self.prepare(samples, sets)?).map_err(|e| { self.trim(); e.1 })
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
    /// fails, the clip needs a `copy`.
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
        let ftyp = boxed(b"ftyp", &[b"iso5", &words(&[ORIGINAL]), b"iso5iso6mp41"]);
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

fn word(b: &[u8]) -> u32 { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) }

/// The minor version, which players ignore, tells whether `copy` made the file.
/// Then all of it had reached the disk before it got the clip's name.
const ORIGINAL: u32 = 512;
const COPIED: u32 = 513;
const VERSION: usize = 12;

/// The most that a header or a moof can take up.
const HEAD_MAX: u64 = 1 << 20;

/// Goes through a clip chunk by chunk. Our clips are all built the same way, so
/// each header is compared with the one that would have been written.
struct Reader { file: File, len: u64, at: u64, ticks: u64, duration_at: u64, noted: u32, copied: bool }

#[derive(Debug, PartialEq)]
enum Next {
    Chunk,
    End,
    /// The start of a chunk that wasn't written completely, and nothing else.
    Unfinished,
    /// There may be more video behind it.
    Damaged,
}

impl Reader {
    /// `None` if the file doesn't start like one of our clips.
    fn open(path: &Path) -> Result<Option<Self>> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        let mut r = Self { file, len, at: 0, ticks: 0, duration_at: 0, noted: 0, copied: false };
        let head = r.read(0, 36)?;
        if head.len() < 36 { return Ok(None) }
        let size = 28 + u64::from(word(&head[28..]));
        if size > HEAD_MAX { return Ok(None) }
        let head = r.read(0, size)?;
        let Some((mut expected, duration_at)) = rebuilt(&head) else { return Ok(None) };
        r.copied = word(&head[VERSION..]) == COPIED;
        if r.copied { expected[VERSION..VERSION + 4].copy_from_slice(&COPIED.to_be_bytes()) }
        let d = duration_at as usize;
        if head.len() != expected.len() || head[..d] != expected[..d] || head[d + 4..] != expected[d + 4..] { return Ok(None) }
        (r.at, r.duration_at, r.noted) = (size, duration_at, word(&head[d..]));
        Ok(Some(r))
    }

    /// Fewer bytes than `n` at the end of the file.
    fn read(&mut self, at: u64, n: u64) -> Result<Vec<u8>> {
        self.file.seek(SeekFrom::Start(at))?;
        let mut b = vec![];
        (&mut self.file).take(n).read_to_end(&mut b)?;
        Ok(b)
    }

    fn next(&mut self) -> Result<Next> {
        let left = self.len.saturating_sub(self.at);
        if left == 0 { return Ok(Next::End) }
        let size = self.read(self.at, 4)?;
        let size = if size.len() == 4 { u64::from(word(&size)) } else { 0 };
        let known = size > MOOF as u64 && size < HEAD_MAX && (size - MOOF as u64).is_multiple_of(12);
        if known {
            let mut head = self.read(self.at, size + 8)?;
            let there = head.len();
            head.resize(size as usize + 8, 0);
            let samples: Vec<_> = head[MOOF..size as usize].as_chunks::<12>().0.iter().map(|s| (word(s), word(&s[4..]), word(&s[8..]) == KEY)).collect();
            let bytes = samples.iter().map(|s| u64::from(s.1)).sum::<u64>() + 8;
            let mut expected = moof(word(&head[SEQUENCE..]), self.ticks, &samples);
            // a sum that doesn't fit is found to be wrong below
            expected.extend(words(&[u32::try_from(bytes).unwrap_or(0)]));
            expected.extend(b"mdat");
            if head == expected && size + bytes <= left {
                self.ticks += samples.iter().map(|s| u64::from(s.0)).sum::<u64>();
                self.at += size + bytes;
                return Ok(Next::Chunk);
            }
            // a power cut can leave zeros for what wasn't written
            let written = head[..there].iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
            let rest = if written == head.len() { true } else { self.only_zeros(self.at + written as u64)? };
            return Ok(if head[..written] == expected[..written] && rest { Next::Unfinished } else { Next::Damaged });
        }
        // not even the size was written completely
        Ok(if self.only_zeros(self.at + 4)? && size < HEAD_MAX { Next::Unfinished } else { Next::Damaged })
    }

    fn only_zeros(&mut self, mut at: u64) -> Result<bool> {
        loop {
            let b = self.read(at, 1 << 16)?;
            if b.is_empty() { return Ok(true) }
            if b.iter().any(|b| *b != 0) { return Ok(false) }
            at += b.len() as u64;
        }
    }
}

/// What the start of a clip should look like, going by the picture size and
/// H.264 parameters in it. Also returns where the total length is.
fn rebuilt(head: &[u8]) -> Option<(Vec<u8>, u64)> {
    let after = |name: &[u8; 4]| head.windows(4).position(|w| w == name).map(|i| &head[i + 4..]);
    let short = |b: &[u8], at: usize| Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?));
    let (avc1, avcc) = (after(b"avc1")?, after(b"avcC")?);
    let sps = avcc.get(8..)?.get(..short(avcc, 6)?.into())?;
    let rest = avcc.get(8 + sps.len() + 1..)?;
    let pps = rest.get(2..)?.get(..short(rest, 0)?.into())?;
    Mp4Writer::new(Path::new(""), short(avc1, 24)?, short(avc1, 26)?).header(&(sps.to_vec(), pps.to_vec())).ok()
}

/// The start of a clip as a complete file: whole chunks until `limit` seconds
/// are reached. Works while the clip is still being written; `safe` is how much
/// of it can be relied on then.
pub fn first_seconds(path: &Path, limit: f64, safe: Option<u64>) -> Result<Option<Vec<u8>>> {
    let Some(mut r) = Reader::open(path)? else {
        // nothing in it yet
        if std::fs::metadata(path)?.len() < 36 { return Ok(None) }
        return Err("damaged clip".into());
    };
    r.len = r.len.min(safe.unwrap_or(u64::MAX));
    let (mut end, mut ticks) = (r.at, 0);
    loop {
        // also looks at the chunk after the last one that is needed, as only
        // its start time tells whether the lengths before it are right
        match r.next()? {
            Next::Chunk if ticks as f64 >= limit * TIMESCALE as f64 => break,
            Next::Chunk => (end, ticks) = (r.at, r.ticks),
            Next::End | Next::Unfinished => break,
            Next::Damaged => return Err("damaged clip".into()),
        }
    }
    if ticks == 0 { return Ok(None) }
    let mut out = r.read(0, end)?;
    if out.len() as u64 != end { return Err("the clip became shorter".into()) }
    let at = r.duration_at as usize;
    out[at..at + 4].copy_from_slice(&((ticks * 1000 / TIMESCALE) as u32).to_be_bytes());
    Ok(Some(out))
}

/// What is in a clip, up to an unfinished end.
#[derive(Debug, PartialEq)]
pub struct Found {
    pub seconds: f64,
    /// Bytes without the unfinished end.
    pub size: u64,
    /// There is no unfinished end, and the length is filled in.
    pub complete: bool,
    /// Made by `copy`, so all of it is on the disk.
    pub copied: bool,
    duration_at: u64,
    ms: u32,
}

/// Looks through a clip without changing it. `None` if there is no complete
/// chunk, the file isn't built like ours, or it is damaged with more video
/// behind that.
pub fn inspect(path: &Path) -> Result<Option<Found>> {
    let Some(mut r) = Reader::open(path)? else { return Ok(None) };
    loop {
        match r.next()? {
            Next::Chunk => {}
            Next::End | Next::Unfinished => break,
            Next::Damaged => return Ok(None),
        }
    }
    if r.ticks == 0 { return Ok(None) }
    let ms = (r.ticks * 1000 / TIMESCALE) as u32;
    Ok(Some(Found { seconds: r.ticks as f64 / TIMESCALE as f64, size: r.at, complete: r.at == r.len && r.noted == ms, copied: r.copied, duration_at: r.duration_at, ms }))
}

/// Whether `copy` made this file; false if there is none.
pub fn is_copy(path: &Path) -> std::io::Result<bool> {
    let mut head = [0; VERSION + 4];
    match File::open(path).and_then(|mut f| f.read_exact(&mut head)) {
        Ok(()) => Ok(word(&head[VERSION..]) == COPIED),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::UnexpectedEof) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Makes sure that new names in a directory survive a power cut.
pub fn sync_dir(dir: &Path) -> std::io::Result<()> { File::open(dir)?.sync_all() }

/// Completes a clip: writes what was found in it, without an unfinished end and
/// with its length, to a new file that replaces it. Also for data that may not
/// have reached the disk although it can still be read. On failure the clip
/// stays as it was; also returns the bytes that were written all the same.
pub fn copy(path: &Path, found: &Found) -> std::result::Result<(), (u64, crate::Error)> {
    let tmp = path.with_extension("tmp");
    let mut written = 0;
    let mut run = || -> Result<()> {
        let (mut from, mut to) = (File::open(path)?.take(found.size), File::create(&tmp)?);
        let mut buffer = vec![0; 1 << 16];
        let mut left = found.size;
        while left > 0 {
            let n = buffer.len().min(left as usize);
            from.read_exact(&mut buffer[..n])?;
            if left == found.size {
                let at = found.duration_at as usize;
                if at + 4 > n { return Err("damaged clip".into()) }
                buffer[VERSION..VERSION + 4].copy_from_slice(&COPIED.to_be_bytes());
                buffer[at..at + 4].copy_from_slice(&found.ms.to_be_bytes());
            }
            left -= n as u64;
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
    // not removed here: until the caller has noted the bytes, the file tells them
    r.map_err(|e| (written, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Completes a clip as the store does, but without asking for room.
    fn repair(path: &Path) -> Result<Option<f64>> {
        let Some(f) = inspect(path)? else { return Ok(None) };
        if !f.complete {
            copy(path, &f).map_err(|e| e.1)?;
            assert_eq!(inspect(path)?, Some(Found { complete: true, copied: true, seconds: f.seconds, size: f.size, duration_at: f.duration_at, ms: f.ms }));
        }
        Ok(Some(f.seconds))
    }
    /// Without the mark of a copy.
    fn plain(path: &Path) -> Vec<u8> {
        let mut b = std::fs::read(path).unwrap();
        b[VERSION..VERSION + 4].copy_from_slice(&ORIGINAL.to_be_bytes());
        b
    }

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
        let next = part.bytes;
        assert!((w.finish().unwrap() - 0.1333).abs() < 0.001);
        let file = std::fs::read(&path).unwrap();
        // cut in the middle of a second chunk
        let mut cut = file.clone();
        let second = file.windows(4).position(|w| w == b"moof").unwrap() - 4;
        cut.extend(&next[..next.len() - 3]);
        // never finished, so the length is still missing
        let at = file.windows(4).position(|w| w == b"mehd").unwrap() + 8;
        cut[at..at + 4].fill(0);
        std::fs::write(&path, &cut).unwrap();
        assert!((repair(&path).unwrap().unwrap() - 0.1333).abs() < 0.001);
        assert_eq!(plain(&path), file);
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
        // any wrong byte in any header, with video behind it or not
        let headers: Vec<usize> = (0..boxes[2]).chain([2, 4, 6].iter().flat_map(|&i| boxes[i]..boxes[i + 1] + 8)).collect();
        let duration = find(b"mehd") + 8;
        let mut harmless = vec![];
        for &at in &headers { for wrong in [0, 0x7f, good[at] ^ 1] {
            if wrong == good[at] { continue }
            let mut b = good.clone();
            b[at] = wrong;
            std::fs::write(&path, &b).unwrap();
            match repair(&path).unwrap() {
                None => {
                    assert!(std::fs::read(&path).unwrap() == b, "{at} was changed");
                    if at >= boxes[2] || !(duration..duration + 4).contains(&at) { assert!(first_seconds(&path, 30.0, None).is_err(), "{at} would be sent") }
                }
                Some(s) => { assert!(s == 3.0 || boxes[2] <= at, "{at}: {s}"); assert_eq!(std::fs::metadata(&path).unwrap().len(), good.len() as u64, "{at} cost video"); harmless.push(at) }
            }
        } }
        harmless.dedup();
        // the total length is filled in again; the others don't matter to a player
        let allowed = |at: &usize| (duration..duration + 4).contains(at) || *at == VERSION + 3 || [2, 4, 6].iter().any(|&i| (boxes[i] + SEQUENCE..boxes[i] + SEQUENCE + 4).contains(at))
            // picture size and H.264 parameters can be anything
            // only a next chunk could tell that the last picture's length is wrong
            || (boxes[6] + MOOF..boxes[6] + MOOF + 4).contains(at)
            || (find(b"avc1") + 28..find(b"avc1") + 32).contains(at) || (find(b"avcC") + 4..boxes[2]).contains(at);
        assert!(harmless.iter().all(allowed), "{harmless:?}");
        // a stretch of zeros in the middle
        for (from, to) in [(boxes[4], boxes[4] + 4), (boxes[4], boxes[5]), (boxes[4], boxes[6]), (boxes[5], boxes[5] + 8), (boxes[3], boxes[6] + 2)] {
            let mut b = good.clone();
            b[from..to].fill(0);
            std::fs::write(&path, &b).unwrap();
            for _ in 0..2 { assert_eq!(repair(&path).unwrap(), None, "{from} {to}"); }
            assert!(std::fs::read(&path).unwrap() == b && first_seconds(&path, 30.0, None).is_err());
        }
        // cut anywhere in the last chunk, also with zeros instead of the rest
        for len in boxes[6]..good.len() { for zeros in [0, 1, 4096] {
            let b = [&good[..len], &vec![0; zeros][..]].concat();
            if b.len() >= good.len() && len >= boxes[7] + 8 { continue } // looks complete
            std::fs::write(&path, &b).unwrap();
            assert_eq!(repair(&path).unwrap(), Some(2.0), "{len} {zeros}");
            assert!(std::fs::read(&path).unwrap()[boxes[2]..] == good[boxes[2]..boxes[6]]);
        } }
        // zeros instead of the end
        for i in [6, 7] { for part in 0..8 {
            std::fs::write(&path, [&good[..boxes[i] + part], &[0; 4096][..]].concat()).unwrap();
            assert_eq!(repair(&path).unwrap(), Some(2.0), "{i} {part}");
        } }
        // only the end is missing
        for (len, seconds) in [(boxes[7] + 9, 2.0), (boxes[6] + 3, 2.0), (boxes[5] + 8, 1.0), (good.len() - 1, 2.0)] {
            std::fs::write(&path, &good[..len]).unwrap();
            assert_eq!(repair(&path).unwrap(), Some(seconds));
            assert_eq!(first_seconds(&path, 30.0, None).unwrap().unwrap(), std::fs::read(&path).unwrap());
        }
    }

    #[test]
    fn a_copy_replaces_the_clip_or_leaves_it() {
        use std::os::unix::fs::MetadataExt;
        let path = crate::test_dir().join("mp4-copy-test.mp4");
        let mut w = Mp4Writer::new(&path, 1280, 720);
        for _ in 0..3 { w.write_chunk(&[Sample { data: vec![7; 70_000], key: true, duration: 90_000 }], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap() }
        w.finish().unwrap();
        let data = std::fs::read(&path).unwrap();
        let found = inspect(&path).unwrap().unwrap();
        assert!(found.complete && !found.copied && found.size == data.len() as u64 && !is_copy(&path).unwrap());
        let first = std::fs::metadata(&path).unwrap().ino();
        copy(&path, &found).unwrap();
        assert!(plain(&path) == data && std::fs::metadata(&path).unwrap().ino() != first && is_copy(&path).unwrap());
        // a full disk, a clip that became shorter, and a name that is taken
        std::fs::write(&path, &data).unwrap();
        let tmp = path.with_extension("tmp");
        std::os::unix::fs::symlink("/dev/full", &tmp).unwrap();
        assert_eq!(copy(&path, &found).unwrap_err().0, 0);
        std::fs::remove_file(&tmp).unwrap();
        std::fs::write(&path, &data[..100_000]).unwrap();
        assert_eq!(copy(&path, &found).unwrap_err().0, 65536);
        assert_eq!(std::fs::metadata(&tmp).unwrap().len(), 65536, "tells what was written");
        std::fs::remove_file(&tmp).unwrap();
        assert!(std::fs::read(&path).unwrap() == data[..100_000]);
        std::fs::create_dir(&tmp).unwrap();
        assert_eq!(copy(&path, &found).unwrap_err().0, 0);
        std::fs::remove_dir(&tmp).unwrap();
        // only what is known to be safe goes into an email
        std::fs::write(&path, &data).unwrap();
        assert_eq!(first_seconds(&path, 30.0, Some(found.size - 1)).unwrap().unwrap().len() as u64, found.size - 70_108);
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
