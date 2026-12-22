//! Writes H.264 as a fragmented MP4: every chunk is playable as soon as it is
//! on disk, so a power cut loses at most the last chunk.

use crate::Result;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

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

pub struct Mp4Writer {
    out: BufWriter<File>,
    size: (u16, u16),
    sets: Option<(Vec<u8>, Vec<u8>)>,
    duration_at: u64,
    sequence: u32,
    time: u64,
}

impl Mp4Writer {
    pub fn create(path: &Path, width: u16, height: u16) -> Result<Self> {
        Ok(Self { out: BufWriter::new(File::create(path)?), size: (width, height), sets: None, duration_at: 0, sequence: 0, time: 0 })
    }

    pub fn seconds(&self) -> f64 {
        self.time as f64 / TIMESCALE as f64
    }

    /// Appends pictures starting with a key frame.
    pub fn write_chunk(&mut self, samples: &[Sample], sets: &(Vec<u8>, Vec<u8>)) -> Result<()> {
        match &self.sets {
            None => { self.write_header(sets)?; self.sets = Some(sets.clone()) }
            Some(s) if s != sets => return Err("H.264 parameters changed within a clip".into()),
            Some(_) => {}
        }
        if !samples.first().is_some_and(|s| s.key) {
            return Err("chunk doesn't start with a key frame".into());
        }
        self.sequence += 1;
        let mut run = vec![];
        for s in samples {
            run.extend(words(&[s.duration, s.data.len() as u32, if s.key { 0x0200_0000 } else { 0x0101_0000 }]));
        }
        let moof = |offset: u32| {
            let trun = boxed(b"trun", &[&words(&[0x0000_0701, samples.len() as u32, offset]), &run]);
            let tfdt = boxed(b"tfdt", &[&words(&[0x0100_0000]), &self.time.to_be_bytes()]);
            let traf = boxed(b"traf", &[&boxed(b"tfhd", &[&words(&[0x0002_0000, 1])]), &tfdt, &trun]);
            boxed(b"moof", &[&boxed(b"mfhd", &[&words(&[0, self.sequence])]), &traf])
        };
        let len = moof(0).len() as u32;
        let head = moof(len + 8);
        self.out.write_all(&head)?;
        let bytes: usize = samples.iter().map(|s| s.data.len()).sum();
        self.out.write_all(&words(&[bytes as u32 + 8]))?;
        self.out.write_all(b"mdat")?;
        for s in samples { self.out.write_all(&s.data)? }
        self.time += samples.iter().map(|s| u64::from(s.duration)).sum::<u64>();
        self.out.flush()?;
        Ok(())
    }

    /// Fills in the total length and syncs to disk. Returns seconds.
    pub fn finish(mut self) -> Result<f64> {
        if self.duration_at > 0 {
            let ms = (self.time * 1000 / TIMESCALE) as u32;
            self.out.seek(SeekFrom::Start(self.duration_at))?;
            self.out.write_all(&ms.to_be_bytes())?;
        }
        self.out.flush()?;
        self.out.get_ref().sync_all()?;
        Ok(self.seconds())
    }

    fn write_header(&mut self, (sps, pps): &(Vec<u8>, Vec<u8>)) -> Result<()> {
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
        self.duration_at = (ftyp.len() + 8 + mvhd.len() + trak.len() + 8 + 12) as u64;
        let moov = boxed(b"moov", &[&mvhd, &trak, &boxed(b"mvex", &[&mehd, &trex])]);
        self.out.write_all(&ftyp)?;
        self.out.write_all(&moov)?;
        Ok(())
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
        let mut chunk_ticks = 0;
        for _ in 0..2 {
            let mut head = [0; 8];
            if f.read_exact(&mut head).is_err() { break }
            let size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
            if size < 8 { return Err("damaged clip".into()) }
            let start = pair.len() + 8;
            pair.extend(head);
            if (&mut f).take(size - 8).read_to_end(&mut pair)? as u64 != size - 8 { break }
            match &head[4..] {
                b"moof" => chunk_ticks = moof_ticks(&pair[start..])?,
                b"mdat" => ticks += chunk_ticks,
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

/// Length of the chunk that a moof (without its box header) describes.
fn moof_ticks(b: &[u8]) -> Result<u64> {
    // sizes of mfhd, traf header, tfhd, tfdt and trun header, as written above
    let samples = b.get(16 + 8 + 16 + 20 + 20..).ok_or("short moof")?;
    Ok(samples.as_chunks::<12>().0.iter().map(|s| u64::from(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))).sum())
}

/// Cuts off a chunk that a power cut left half written. Returns the clip's
/// length in seconds, or `None` if it holds no complete chunk.
pub fn repair(path: &Path) -> Result<Option<f64>> {
    let mut f = File::options().read(true).write(true).open(path)?;
    let len = f.metadata()?.len();
    let (mut at, mut good, mut ticks, mut pending) = (0, 0, 0u64, 0u64);
    while at + 8 <= len {
        f.seek(SeekFrom::Start(at))?;
        let mut head = [0; 8];
        f.read_exact(&mut head)?;
        let size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
        if size < 8 || at + size > len { break }
        match &head[4..] {
            b"moof" => {
                let mut b = vec![0; size as usize - 8];
                f.read_exact(&mut b)?;
                pending = moof_ticks(&b)?;
            }
            b"mdat" => { ticks += pending; good = at + size }
            _ => {}
        }
        at += size;
    }
    if ticks == 0 { return Ok(None) }
    f.set_len(good)?;
    f.sync_all()?;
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
        let mut w = Mp4Writer::create(&path, 1280, 720).unwrap();
        let sets = (vec![0x67, 66, 0, 31], vec![0x68, 1]);
        let sample = |key| Sample { data: vec![0, 0, 0, 1, 9], key, duration: 6000 };
        w.write_chunk(&[sample(true), sample(false)], &sets).unwrap();
        assert!(w.write_chunk(&[sample(false)], &sets).is_err());
        assert!((w.finish().unwrap() - 0.1333).abs() < 0.001);
        let file = std::fs::read(&path).unwrap();
        // cut in the middle of a second chunk
        let mut cut = file.clone();
        let second = file.windows(4).position(|w| w == b"moof").unwrap() - 4;
        cut.extend(&file[second..file.len() - 3]);
        std::fs::write(&path, &cut).unwrap();
        assert!((repair(&path).unwrap().unwrap() - 0.1333).abs() < 0.001);
        assert_eq!(std::fs::read(&path).unwrap(), file);
        std::fs::write(&path, &file[..second + 9]).unwrap();
        assert_eq!(repair(&path).unwrap(), None);
        std::fs::remove_file(&path).unwrap();
        let at = file.windows(4).position(|w| w == b"mehd").unwrap();
        assert_eq!(file[at + 8..at + 12], 133u32.to_be_bytes());
        // the boxes add up to the file
        let mut i = 0;
        while i < file.len() { i += u32::from_be_bytes(file[i..i + 4].try_into().unwrap()) as usize }
        assert_eq!(i, file.len());
    }
}
