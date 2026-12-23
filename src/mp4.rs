//! Writes H.264 as a fragmented MP4: every chunk is playable as soon as it is
//! on disk, so a power cut loses at most the last chunk.

use crate::Result;
use std::fs::File;
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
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

/// NAL units of one picture. A later slice of the same picture is fine, but not
/// the start of another one, so this finds wrong sample sizes.
#[derive(Default)]
struct Picture { slices: usize }

impl Picture {
    /// Takes the first two bytes of a NAL unit. False if it doesn't belong there.
    fn takes(&mut self, first: [u8; 2], key: bool) -> bool {
        match first[0] {
            // the first bit after the type is set in a picture's first slice only
            b if b & 0x80 == 0 && b & 0x1f == if key { 5 } else { 1 } => {
                self.slices += 1;
                (first[1] & 0x80 != 0) == (self.slices == 1)
            }
            // extra information and delimiters, before the slices
            b => b & 0x80 == 0 && matches!(b & 0x1f, 6 | 9) && self.slices == 0,
        }
    }
}

/// The longest that one picture can be shown, far more than the camera ever does.
const LONGEST: u32 = 60 * TIMESCALE as u32;

/// Whether the table of a chunk makes sense: duration, bytes and key frame.
fn table_ok(samples: &[(u32, u32, bool)]) -> bool {
    samples.first().is_some_and(|s| s.2) && samples.iter().all(|&(duration, size, _)| (1..=LONGEST).contains(&duration) && size >= 6)
}

/// Whether a picture is built as the table says. The same check as for clips
/// that are read, so that none is written that couldn't be.
fn picture_ok(s: &Sample) -> bool {
    let (mut p, mut rest) = (Picture::default(), &s.data[..]);
    while !rest.is_empty() {
        let Some((n, after)) = rest.split_first_chunk::<4>() else { return false };
        let n = u32::from_be_bytes(*n) as usize;
        if n < 2 || n > after.len() || after[n - 1] == 0 || !p.takes([after[0], after[1]], s.key) { return false }
        rest = &after[n..];
    }
    p.slices > 0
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
        if !table_ok(&run) || !samples.iter().all(picture_ok) { return Err("the encoder sent a picture that can't be stored".into()) }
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
        let (w, h) = self.size;
        // type 7 and 8, which matter to players; 0 at the end isn't part of either
        let set = |s: &[u8], kind, least| (least..=256).contains(&s.len()) && s[0] & 0x9f == kind && s[0] & 0x60 != 0 && s[s.len() - 1] != 0;
        if !set(sps, 7, 4) || !set(pps, 8, 2) { return Err("bad H.264 parameters".into()) }
        if !(16..=8192).contains(&w) || !(16..=8192).contains(&h) { return Err("bad picture size".into()) }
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

/// How well to look at a clip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Look {
    /// Only at the headers.
    Quick,
    /// Also at the start of every picture. Before anything is shown, sent or replaced.
    Full,
}

/// Goes through a clip chunk by chunk. Our clips are all built the same way, so
/// each header is compared with the one that would have been written.
struct Reader { file: File, len: u64, at: u64, ticks: u64, sequence: u32, look: Look, duration_at: u64, noted: u32, copied: bool }

#[derive(Debug, PartialEq)]
enum Next {
    Chunk,
    End,
    /// The start of a chunk that wasn't written completely, and nothing else.
    Unfinished,
    /// There may be more video behind it.
    Damaged,
}

/// What the pictures of a chunk look like.
#[derive(PartialEq)]
enum Pictures {
    Whole,
    /// Right up to the end of the file, or up to nothing but zeros.
    Cut,
    Wrong,
}

impl Reader {
    /// `None` if the file doesn't start like one of our clips.
    fn open(file: File, look: Look) -> Result<Option<Self>> {
        let len = file.metadata()?.len();
        let mut r = Self { file, len, at: 0, ticks: 0, sequence: 0, look, duration_at: 0, noted: 0, copied: false };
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
    fn read(&self, at: u64, n: u64) -> Result<Vec<u8>> {
        let mut b = vec![0; n.min(self.len.saturating_sub(at)) as usize];
        let n = self.fill(at, &mut b)?;
        b.truncate(n);
        Ok(b)
    }

    /// Returns how many bytes there are.
    fn fill(&self, at: u64, b: &mut [u8]) -> Result<usize> {
        let most = self.len.saturating_sub(at).min(b.len() as u64) as usize;
        let mut done = 0;
        while done < most {
            match self.file.read_at(&mut b[done..most], at + done as u64) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(done)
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
            let sequence = word(&head[SEQUENCE..]);
            let mut expected = moof(sequence, self.ticks, &samples);
            // a sum that doesn't fit is found to be wrong below
            expected.extend(words(&[u32::try_from(bytes).unwrap_or(0)]));
            expected.extend(b"mdat");
            if head == expected {
                if sequence <= self.sequence || !table_ok(&samples) { return Ok(Next::Damaged) }
                let whole = size + bytes <= left;
                let start = self.at + size + 8;
                // A wrong length can hide what follows. So a chunk that seems
                // to go beyond the end is always looked at closely.
                match if whole && self.look == Look::Quick { Pictures::Whole } else { self.pictures(start, &samples)? } {
                    Pictures::Whole if whole => {
                        self.ticks += samples.iter().map(|s| u64::from(s.0)).sum::<u64>();
                        self.at += size + bytes;
                        self.sequence = sequence;
                        return Ok(Next::Chunk);
                    }
                    Pictures::Cut if !self.chunk_after(start)? => return Ok(Next::Unfinished),
                    _ => return Ok(Next::Damaged),
                }
            }
            // a power cut can leave zeros for what wasn't written
            let written = head[..there].iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
            let rest = if written == head.len() { true } else { self.only_zeros(self.at + written as u64)? };
            // only its end is missing, so this can't be the whole header
            return Ok(if written < head.len() && head[..written] == expected[..written] && rest { Next::Unfinished } else { Next::Damaged });
        }
        // not even the size was written completely
        Ok(if self.only_zeros(self.at + 4)? && size < HEAD_MAX { Next::Unfinished } else { Next::Damaged })
    }

    /// Goes through the pictures of a chunk by their own lengths, which have to
    /// agree with the sizes in its header.
    fn pictures(&self, start: u64, samples: &[(u32, u32, bool)]) -> Result<Pictures> {
        let wrong = |at| Ok(if self.only_zeros(at)? { Pictures::Cut } else { Pictures::Wrong });
        let mut at = start;
        for &(_, size, key) in samples {
            let (end, mut picture) = (at + u64::from(size), Picture::default());
            while at < end {
                let mut b = [0; 6];
                let there = self.fill(at, &mut b)?;
                // it ends with a complete picture, so its size is what is wrong
                if there == 0 && picture.slices > 0 { return Ok(Pictures::Wrong) }
                if there < b.len() { return if at + 6 <= end { Ok(Pictures::Cut) } else { wrong(at) } }
                let n = u64::from(word(&b));
                if n < 2 || at + 4 + n > end || !picture.takes([b[4], b[5]], key) { return wrong(at) }
                at += 4 + n;
                if at > self.len { return Ok(Pictures::Cut) }
            }
            if picture.slices == 0 { return Ok(Pictures::Wrong) }
        }
        // the end of the last one may not have been written; it is never 0
        let mut last = [0];
        self.fill(at - 1, &mut last)?;
        if last[0] == 0 { wrong(at - 1) } else { Ok(Pictures::Whole) }
    }

    /// Whether the start of another chunk follows somewhere. These bytes can't
    /// be part of a picture, where three zeros in a row are never stored.
    fn chunk_after(&self, mut at: u64) -> Result<bool> {
        const START: &[u8; 16] = b"moof\0\0\0\x10mfhd\0\0\0\0";
        loop {
            let b = self.read(at, 1 << 16)?;
            if b.windows(START.len()).any(|w| w == START) { return Ok(true) }
            if b.len() < 1 << 16 { return Ok(false) }
            at += (b.len() - START.len()) as u64;
        }
    }

    fn only_zeros(&self, mut at: u64) -> Result<bool> {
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
pub fn first_seconds(file: File, limit: f64, safe: Option<u64>) -> Result<Option<Vec<u8>>> {
    let len = file.metadata()?.len();
    let Some(mut r) = Reader::open(file, Look::Full)? else {
        // nothing in it yet
        if len < 36 { return Ok(None) }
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
/// chunk, the file isn't built like ours, or it is damaged in any other way
/// than a missing end.
pub fn inspect(file: File, look: Look) -> Result<Option<Found>> {
    let Some(mut r) = Reader::open(file, look)? else { return Ok(None) };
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

/// Whether `copy` made this file.
pub fn is_copy(file: &File) -> std::io::Result<bool> {
    let mut version = [0; 4];
    match file.read_exact_at(&mut version, VERSION as u64) {
        Ok(()) => Ok(word(&version) == COPIED),
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    }
}

/// Completes a clip: writes what was found in it, without an unfinished end and
/// with its length, to a new file next to it, ending in `.tmp`, that can replace
/// it. Also for data that may not have reached the disk although it can still be
/// read. On failure also returns the bytes that were written all the same.
/// `file` is the clip that was looked at. `progress` gets the bytes of each write.
pub fn copy(path: &Path, file: &File, found: &Found, mut progress: impl FnMut(u64)) -> std::result::Result<(), (u64, crate::Error)> {
    let tmp = path.with_extension("tmp");
    let mut written = 0;
    let mut run = || -> Result<()> {
        let mut to = File::create_new(&tmp)?;
        let mut buffer = vec![0; 1 << 16];
        let mut at = 0;
        while at < found.size {
            let n = buffer.len().min((found.size - at) as usize);
            file.read_exact_at(&mut buffer[..n], at)?;
            if at == 0 {
                let d = found.duration_at as usize;
                if d + 4 > n { return Err("damaged clip".into()) }
                buffer[VERSION..VERSION + 4].copy_from_slice(&COPIED.to_be_bytes());
                buffer[d..d + 4].copy_from_slice(&found.ms.to_be_bytes());
            }
            at += n as u64;
            let mut done = 0;
            while done < n {
                match to.write(&buffer[done..n]) {
                    Ok(0) => return Err(std::io::Error::from(ErrorKind::WriteZero).into()),
                    Ok(m) => { done += m; written += m as u64; progress(m as u64) }
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        #[cfg(test)]
        if crate::files::broken::is(&tmp) { return Err("sync failed".into()) }
        Ok(to.sync_all()?)
    };
    let r = run();
    // not removed here: until the caller has noted the bytes, the file tells them
    r.map_err(|e| (written, e))
}

/// A made-up picture of this size that the checks accept.
#[cfg(test)]
pub fn fake(size: usize, mark: u8, key: bool, duration: u32) -> Sample {
    let mut data = vec![mark.max(1); size];
    data[..4].copy_from_slice(&(size as u32 - 4).to_be_bytes());
    data[4..6].copy_from_slice(&[if key { 0x65 } else { 0x41 }, 0x88]);
    Sample { data, key, duration }
}

#[cfg(test)]
pub fn copy_over(path: &Path, file: &File, found: &Found, progress: impl FnMut(u64)) -> std::result::Result<(), (u64, crate::Error)> {
    copy(path, file, found, progress)?;
    std::fs::rename(path.with_extension("tmp"), path).map_err(|e| (found.size, e.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Completes a clip as the store does, but without asking for room.
    fn repair(path: &Path) -> Result<Option<f64>> {
        let file = File::open(path)?;
        let Some(f) = inspect(file.try_clone()?, Look::Full)? else { return Ok(None) };
        if !f.complete {
            copy_over(path, &file, &f, |_| ()).map_err(|e| e.1)?;
            assert_eq!(inspect(File::open(path)?, Look::Full)?, Some(Found { complete: true, copied: true, seconds: f.seconds, size: f.size, duration_at: f.duration_at, ms: f.ms }));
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
        let sample = |key| fake(6, 1, key, 6000);
        w.write_chunk(&[sample(true), sample(false)], &sets).unwrap();
        assert!(w.write_chunk(&[sample(false)], &sets).is_err());
        let part = w.prepare(&[sample(true)], &sets).unwrap();
        assert_eq!(part.size(), 8 + 16 + 8 + 16 + 20 + 20 + 12 + 8 + 6, "all boxes and one picture");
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
        for _ in 0..3 { w.write_chunk(&[fake(6, 1, true, 90_000)], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap() }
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
                    if at >= boxes[2] || !(duration..duration + 4).contains(&at) { assert!(first_seconds(File::open(&path).unwrap(), 30.0, None).is_err(), "{at} would be sent") }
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
            assert!(std::fs::read(&path).unwrap() == b && first_seconds(File::open(&path).unwrap(), 30.0, None).is_err());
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
            assert_eq!(first_seconds(File::open(&path).unwrap(), 30.0, None).unwrap().unwrap(), std::fs::read(&path).unwrap());
        }
    }

    #[test]
    fn a_copy_replaces_the_clip_or_leaves_it() {
        use std::os::unix::fs::MetadataExt;
        let path = crate::test_dir().join("mp4-copy-test.mp4");
        let mut w = Mp4Writer::new(&path, 1280, 720);
        for _ in 0..3 { w.write_chunk(&[fake(70_000, 7, true, 90_000)], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap() }
        w.finish().unwrap();
        let data = std::fs::read(&path).unwrap();
        let file = || File::open(&path).unwrap();
        let found = inspect(file(), Look::Full).unwrap().unwrap();
        assert!(found.complete && !found.copied && found.size == data.len() as u64 && !is_copy(&file()).unwrap());
        let first = std::fs::metadata(&path).unwrap().ino();
        copy_over(&path, &file(), &found, |_| ()).unwrap();
        assert!(plain(&path) == data && std::fs::metadata(&path).unwrap().ino() != first && is_copy(&file()).unwrap());
        // a full disk, a clip that became shorter, and a name that is taken
        std::fs::write(&path, &data).unwrap();
        let tmp = path.with_extension("tmp");
        std::os::unix::fs::symlink("/dev/full", &tmp).unwrap();
        assert_eq!(copy_over(&path, &file(), &found, |_| ()).unwrap_err().0, 0, "never through a link");
        std::fs::remove_file(&tmp).unwrap();
        // the file that was looked at, whatever has its name now
        let looked_at = file();
        std::fs::rename(&path, path.with_extension("old")).unwrap();
        std::fs::write(&path, b"other").unwrap();
        copy_over(&path, &looked_at, &found, |_| ()).unwrap();
        assert!(plain(&path) == data);
        std::fs::write(&path, &data).unwrap();
        std::fs::write(&path, &data[..100_000]).unwrap();
        assert_eq!(copy_over(&path, &file(), &found, |_| ()).unwrap_err().0, 65536);
        assert_eq!(std::fs::metadata(&tmp).unwrap().len(), 65536, "tells what was written");
        std::fs::remove_file(&tmp).unwrap();
        assert!(std::fs::read(&path).unwrap() == data[..100_000]);
        std::fs::create_dir(&tmp).unwrap();
        assert_eq!(copy_over(&path, &file(), &found, |_| ()).unwrap_err().0, 0);
        std::fs::remove_dir(&tmp).unwrap();
        // only what is known to be safe goes into an email
        std::fs::write(&path, &data).unwrap();
        assert_eq!(first_seconds(File::open(&path).unwrap(), 30.0, Some(found.size - 1)).unwrap().unwrap().len() as u64, found.size - 70_108);
    }

    #[test]
    fn a_failed_sync_is_not_forgotten() {
        let mut w = Mp4Writer::new(&crate::test_dir().join("mp4-sync-test.mp4"), 1280, 720);
        w.write_chunk(&[fake(6, 1, true, 6000)], &(vec![0x67, 66, 0, 31], vec![0x68, 1])).unwrap();
        w.sync().unwrap();
        w.fail_sync();
        for _ in 0..2 { assert!(w.sync().is_err(), "the system would call it a success now") }
        assert!(w.finish().is_err());
    }

    #[test]
    fn a_failed_write_leaves_the_clip_as_it_was() {
        let path = crate::test_dir().join("mp4-full-test.mp4");
        let sets = (vec![0x67, 66, 0, 31], vec![0x68, 1]);
        let sample = fake(6, 1, true, 6000);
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

    #[test]
    fn a_wrong_length_does_not_hide_later_video() {
        let path = crate::test_dir().join("mp4-hidden-test.mp4");
        let sets = (vec![0x67, 66, 0, 31], vec![0x68, 1]);
        let mut w = Mp4Writer::new(&path, 1280, 720);
        for _ in 0..4 { w.write_chunk(&[fake(5000, 7, true, 45_000), fake(3000, 7, false, 45_000)], &sets).unwrap() }
        w.finish().unwrap();
        let good = std::fs::read(&path).unwrap();
        let moofs: Vec<usize> = good.windows(4).enumerate().filter(|(_, w)| w == b"moof").map(|(i, _)| i - 4).collect();
        let mdat = |i: usize| moofs[i] + MOOF + 2 * 12;
        let add = |b: &mut Vec<u8>, at: usize, n: u32| { let v = word(&b[at..]) + n; b[at..at + 4].copy_from_slice(&v.to_be_bytes()) };
        let untouched = |b: &[u8], what: &str| {
            std::fs::write(&path, b).unwrap();
            for look in [Look::Quick, Look::Full] { for _ in 0..2 { assert_eq!(inspect(File::open(&path).unwrap(), look).unwrap(), None, "{what}") } }
            assert!(repair(&path).unwrap().is_none() && std::fs::read(&path).unwrap() == b, "{what}");
            assert!(first_seconds(File::open(&path).unwrap(), 30.0, None).is_err(), "{what}");
        };
        // each sample in turn, the box around them, and even the picture's own length
        for (i, moof) in moofs.iter().enumerate() { for sample in 0..2 { for own in [false, true] {
            let mut b = good.clone();
            add(&mut b, moof + MOOF + sample * 12 + 4, 2_000_000);
            add(&mut b, mdat(i), 2_000_000);
            if own { add(&mut b, mdat(i) + 8 + sample * 5000, 2_000_000) }
            // the last one looks just like a clip that was cut off when all three lengths agree
            if own && i == 3 { continue }
            untouched(&b, &format!("{i} {sample} {own}"));
        } } }
        for size in [0, HEAD_MAX as u32 + 12, 5000] {
            let mut b = good.clone();
            b[moofs[1]..moofs[1] + 4].copy_from_slice(&size.to_be_bytes());
            untouched(&b, &format!("moof of {size}"));
        }
        // really cut off, anywhere in the pictures of the last chunk
        for len in (mdat(3) + 8..good.len()).step_by(97) {
            std::fs::write(&path, &good[..len]).unwrap();
            assert_eq!(repair(&path).unwrap(), Some(3.0), "{len}");
            assert!(std::fs::read(&path).unwrap()[moofs[0]..] == good[moofs[0]..moofs[3]]);
            // the file has its length, but not all of its content
            let b = [&good[..len], &vec![0; good.len() - len][..]].concat();
            std::fs::write(&path, b).unwrap();
            assert_eq!(repair(&path).unwrap(), Some(3.0), "{len} and zeros");
        }
        // zeros in the middle, with video behind them
        let mut b = good.clone();
        b[mdat(1) + 5000..moofs[2]].fill(0);
        std::fs::write(&path, &b).unwrap();
        assert!(inspect(File::open(&path).unwrap(), Look::Full).unwrap().is_none() && first_seconds(File::open(&path).unwrap(), 30.0, None).is_err());
    }

    #[test]
    fn refuses_impossible_pictures_and_parameters() {
        let path = crate::test_dir().join("mp4-fields-test.mp4");
        let sets = (vec![0x67, 66, 0, 31], vec![0x68, 1]);
        let new = || Mp4Writer::new(&path, 1280, 720);
        let mut w = new();
        for _ in 0..2 { w.write_chunk(&[fake(500, 7, true, 45_000), fake(300, 7, false, 45_000)], &sets).unwrap() }
        w.finish().unwrap();
        let good = std::fs::read(&path).unwrap();
        let at = |name: &[u8; 4], n: usize| good.windows(4).enumerate().filter(|(_, w)| w == name).nth(n).unwrap().0;
        let avcc = at(b"avcC", 0) + 4;
        for chunk in 0..2 {
            let table = at(b"moof", chunk) - 4 + MOOF;
            let data = at(b"mdat", chunk) + 4;
            let set = |at: usize, bytes: &[u8]| { let mut b = good.clone(); b[at..at + bytes.len()].copy_from_slice(bytes); b };
            let sizes = |a: u32, b: u32| { let mut f = good.clone(); f[table + 4..table + 8].copy_from_slice(&a.to_be_bytes()); f[table + 16..table + 20].copy_from_slice(&b.to_be_bytes()); f };
            for (what, b) in [
                ("no key frame", set(table + 8, &0x0101_0000u32.to_be_bytes())), ("key frame that isn't one", set(data + 4, &[0x41])), ("key frame in between", set(table + 20, &KEY.to_be_bytes())),
                ("no duration", set(table, &[0; 4])), ("no duration", set(table + 12, &[0; 4])), ("very long", set(table, &[0x7f; 4])),
                ("all in one", sizes(800, 0)), ("all in the other", sizes(0, 800)), ("a byte moved", sizes(501, 299)), ("a byte moved", sizes(499, 301)), ("two in one", sizes(794, 6)),
                ("no type", set(data + 4, &[0x60])), ("parameters", set(data + 4, &[0x67])), ("not the first slice", set(data + 5, &[0x08])), ("forbidden bit", set(data + 4, &[0xe5])),
                ("SPS type", set(avcc + 8, &[0x60])), ("SPS length", set(avcc + 6, &[0, 3])), ("SPS length", set(avcc + 6, &[0xff, 0xff])), ("PPS type", set(avcc + 15, &[0x67])),
                ("PPS length", set(avcc + 13, &[0, 0])), ("PPS length", set(avcc + 13, &[0, 1])), ("PPS length", set(avcc + 13, &[0x40, 0])), ("width", set(at(b"avc1", 0) + 28, &[0, 0])),
            ] {
                std::fs::write(&path, &b).unwrap();
                assert!(repair(&path).unwrap().is_none() && std::fs::read(&path).unwrap() == b, "{what} in {chunk}");
                assert!(first_seconds(File::open(&path).unwrap(), 30.0, None).is_err(), "{what} in {chunk}");
            }
        }
        // the same isn't written either
        let bad = |s: Sample| new().prepare(&[fake(9, 1, true, 100), s], &sets).is_err();
        let with = |change: fn(&mut Sample)| { let mut s = fake(20, 1, false, 100); change(&mut s); s };
        assert!(!bad(with(|_| ())));
        let changes: [fn(&mut Sample); 9] = [|s| s.duration = 0, |s| s.duration = u32::MAX, |s| s.data.clear(), |s| s.data.truncate(4), |s| s.data[3] += 1, |s| s.data[3] -= 1, |s| s.data[4] = 0x65, |s| s.key = true, |s| s.data[5] = 0];
        for (i, change) in changes.into_iter().enumerate() { assert!(bad(with(change)), "{i}") }
        for (sps, pps) in [(vec![0x60, 66, 0, 31], vec![0x68, 1]), (vec![0x67, 66, 0], vec![0x68, 1]), (vec![0x67; 257], vec![0x68, 1]), (vec![0x67, 66, 0, 31], vec![0x67, 1]), (vec![0x67, 66, 0, 31], vec![0x68]), (vec![0x67, 66, 0, 0], vec![0x68, 1])] {
            assert!(new().prepare(&[fake(9, 1, true, 100)], &(sps, pps)).is_err());
        }
        // several slices make one picture
        let (a, b) = (fake(9, 1, true, 100), fake(9, 1, true, 100));
        let mut second = b.data.clone();
        second[5] = 0x08;
        assert!(new().prepare(&[Sample { data: [a.data.clone(), second].concat(), ..a.clone() }], &sets).is_ok());
        assert!(new().prepare(&[Sample { data: [a.data.clone(), b.data].concat(), ..a }], &sets).is_err());
    }
}
