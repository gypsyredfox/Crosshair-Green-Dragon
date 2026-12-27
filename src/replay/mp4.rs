//! MP4 files, written directly. A clip has everything known beforehand, so its index goes first and any player or site
//! opens it at once. A recording grows in small complete pieces (a crash or a power cut leaves a playable file) and
//! becomes an ordinary MP4 when it is stopped.

use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

/// What the video and the sound are, for the file's index.
#[derive(Clone, Default)]
pub struct Format {
    pub width: u32,
    pub height: u32,
    /// Units per second of the video times.
    pub scale: u32,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    /// Primaries, transfer and matrix, as the video says; zeros = BT.709.
    pub colour: [u16; 3],
    /// AudioSpecificConfig; empty = no sound.
    pub aac: Vec<u8>,
}

pub const AUDIO_RATE: u32 = 48_000;
pub const AAC_FRAME: u32 = 1024;

/// One picture or one block of sound: size in bytes, time until the next one, whether playing can start here.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    pub size: u32,
    pub dur: u32,
    pub key: bool,
}

fn boxed(name: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let n = 8 + parts.iter().map(|p| p.len()).sum::<usize>();
    let mut v = Vec::with_capacity(n);
    v.extend((n as u32).to_be_bytes());
    v.extend(name);
    parts.iter().for_each(|p| v.extend(*p));
    v
}
fn be32(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_be_bytes()).collect()
}
fn be16(v: &[u16]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_be_bytes()).collect()
}

const MATRIX: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];
const MOVIE_SCALE: u32 = 1000;

fn ftyp() -> Vec<u8> {
    boxed(b"ftyp", &[b"mp42", &be32(&[0]), b"isommp42avc1"])
}

fn descriptor(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut v = vec![tag, body.len() as u8];
    v.extend(body);
    v
}

fn video_entry(f: &Format) -> Vec<u8> {
    let mut c = vec![1, f.sps[1], f.sps[2], f.sps[3], 0xFF, 0xE1];
    c.extend(be16(&[f.sps.len() as u16]));
    c.extend(&f.sps);
    c.push(1);
    c.extend(be16(&[f.pps.len() as u16]));
    c.extend(&f.pps);
    if f.sps[1] >= 100 {
        c.extend([0xFD, 0xF8, 0xF8, 0]); // 4:2:0, 8 bits
    }
    let colour = boxed(b"colr", &[b"nclx", &be16(if f.colour == [0; 3] { &[1; 3] } else { &f.colour }), &[0]]);
    let mut head = vec![0; 6];
    head.extend(be16(&[1, 0, 0]));
    head.extend(be32(&[0, 0, 0]));
    head.extend(be16(&[f.width as u16, f.height as u16]));
    head.extend(be32(&[0x48_0000, 0x48_0000, 0]));
    head.extend(be16(&[1]));
    head.extend([0; 32]);
    head.extend(be16(&[24, 0xFFFF]));
    boxed(b"avc1", &[&head, &boxed(b"avcC", &[&c]), &colour])
}

fn audio_entry(f: &Format) -> Vec<u8> {
    let mut dec = vec![0x40, 0x15, 0, 0, 0];
    dec.extend(be32(&[192_000, 192_000]));
    dec.extend(descriptor(5, &f.aac));
    let mut es = vec![0, 0, 0];
    es.extend(descriptor(4, &dec));
    es.extend(descriptor(6, &[2]));
    let mut head = vec![0; 6];
    head.extend(be16(&[1]));
    head.extend(be32(&[0, 0]));
    head.extend(be16(&[2, 16, 0, 0]));
    head.extend(be32(&[AUDIO_RATE << 16]));
    boxed(b"mp4a", &[&head, &boxed(b"esds", &[&be32(&[0]), &descriptor(3, &es)])])
}

/// The tables of one track. `chunks`: file position and number of samples of each contiguous run.
fn tables(entry: Vec<u8>, samples: &[Sample], chunks: &[(u64, u32)], video: bool) -> Vec<u8> {
    let stsd = boxed(b"stsd", &[&be32(&[0, 1]), &entry]);
    let mut runs: Vec<(u32, u32)> = vec![];
    for s in samples {
        match runs.last_mut() {
            Some(r) if r.1 == s.dur => r.0 += 1,
            _ => runs.push((1, s.dur)),
        }
    }
    let stts = boxed(b"stts", &[&be32(&[0, runs.len() as u32]), &be32(&runs.iter().flat_map(|r| [r.0, r.1]).collect::<Vec<_>>())]);
    let mut map: Vec<u32> = vec![];
    let mut last = 0;
    for (i, c) in chunks.iter().enumerate() {
        if c.1 != last {
            map.extend([i as u32 + 1, c.1, 1]);
            last = c.1;
        }
    }
    let stsc = boxed(b"stsc", &[&be32(&[0, map.len() as u32 / 3]), &be32(&map)]);
    let stsz = boxed(b"stsz", &[&be32(&[0, 0, samples.len() as u32]), &be32(&samples.iter().map(|s| s.size).collect::<Vec<_>>())]);
    let big = chunks.iter().any(|c| c.0 > u32::MAX as u64);
    let pos: Vec<u8> = if big { chunks.iter().flat_map(|c| c.0.to_be_bytes()).collect() } else { chunks.iter().flat_map(|c| (c.0 as u32).to_be_bytes()).collect() };
    let stco = boxed(if big { b"co64" } else { b"stco" }, &[&be32(&[0, chunks.len() as u32]), &pos]);
    let stss = if video && !samples.is_empty() {
        let k: Vec<u32> = samples.iter().enumerate().filter(|s| s.1.key).map(|s| s.0 as u32 + 1).collect();
        boxed(b"stss", &[&be32(&[0, k.len() as u32]), &be32(&k)])
    } else {
        vec![]
    };
    boxed(b"stbl", &[&stsd, &stts, &stss, &stsc, &stsz, &stco])
}

fn track(f: &Format, video: bool, samples: &[Sample], chunks: &[(u64, u32)]) -> Vec<u8> {
    let scale = if video { f.scale } else { AUDIO_RATE };
    let dur: u64 = samples.iter().map(|s| s.dur as u64).sum();
    let movie = dur * MOVIE_SCALE as u64 / scale as u64;
    let (id, w, h) = if video { (1, f.width << 16, f.height << 16) } else { (2, 0, 0) };
    let mut tk = be32(&[7, 0, 0, id, 0, movie as u32, 0, 0]);
    tk.extend(be16(&[0, 0, if video { 0 } else { 0x100 }, 0]));
    tk.extend(be32(&MATRIX));
    tk.extend(be32(&[w, h]));
    // Version 1: a recording of many hours does not fit 32-bit times at this scale.
    let mut md = be32(&[0x0100_0000, 0, 0, 0, 0, scale]);
    md.extend(dur.to_be_bytes());
    md.extend(be16(&[0x55C4, 0]));
    let hdlr = boxed(b"hdlr", &[&be32(&[0, 0]), if video { b"vide" } else { b"soun" }, &[0; 12], if video { b"Video\0" } else { b"Sound\0" }]);
    let head = if video { boxed(b"vmhd", &[&be32(&[1, 0, 0])]) } else { boxed(b"smhd", &[&be32(&[0, 0])]) };
    let dinf = boxed(b"dinf", &[&boxed(b"dref", &[&be32(&[0, 1]), &boxed(b"url ", &[&be32(&[1])])])]);
    let minf = boxed(b"minf", &[&head, &dinf, &tables(if video { video_entry(f) } else { audio_entry(f) }, samples, chunks, video)]);
    boxed(b"trak", &[&boxed(b"tkhd", &[&tk]), &boxed(b"mdia", &[&boxed(b"mdhd", &[&md]), &hdlr, &minf])])
}

type Table<'a> = (&'a [Sample], &'a [(u64, u32)]);

fn moov(f: &Format, video: Table, audio: Table, growing: bool) -> Vec<u8> {
    let secs = |s: &[Sample], scale: u32| s.iter().map(|x| x.dur as u64).sum::<u64>() * MOVIE_SCALE as u64 / scale as u64;
    let dur = secs(video.0, f.scale).max(secs(audio.0, AUDIO_RATE)) as u32;
    let mut mv = be32(&[0, 0, 0, MOVIE_SCALE, dur, 0x10000]);
    mv.extend(be16(&[0x100, 0]));
    mv.extend(be32(&[0, 0]));
    mv.extend(be32(&MATRIX));
    mv.extend(be32(&[0, 0, 0, 0, 0, 0, 3]));
    let v = track(f, true, video.0, video.1);
    let a = if f.aac.is_empty() { vec![] } else { track(f, false, audio.0, audio.1) };
    let ex = if growing {
        let t = |id| boxed(b"trex", &[&be32(&[0, id, 1, 0, 0, 0])]);
        boxed(b"mvex", &[&t(1), &t(2)])
    } else {
        vec![]
    };
    boxed(b"moov", &[&boxed(b"mvhd", &[&mv]), &v, &a, &ex])
}

/// Where each stretch of samples goes: about a second of video, then the sound that plays with it, and so on.
/// Returns (is video, first sample, count) in file order.
pub fn interleave(f: &Format, video: &[Sample], audio: &[Sample]) -> Vec<(bool, usize, usize)> {
    let (mut v, mut a, mut vt, mut at) = (0, 0, 0u64, 0u64);
    let mut out = vec![];
    while v < video.len() || a < audio.len() {
        let start = v;
        while v < video.len() && (v == start || !video[v].key) && v - start < 120 {
            vt += video[v].dur as u64;
            v += 1;
        }
        if v > start {
            out.push((true, start, v - start));
        }
        let start = a;
        while a < audio.len() && (v == video.len() || at * f.scale as u64 <= vt * AUDIO_RATE as u64) {
            at += audio[a].dur as u64;
            a += 1;
        }
        if a > start {
            out.push((false, start, a - start));
        }
    }
    out
}

/// Header of a clip: everything before its data. The data that follows must be laid out as `order` says.
pub fn clip_header(f: &Format, video: &[Sample], audio: &[Sample], order: &[(bool, usize, usize)]) -> Vec<u8> {
    let bytes = |s: &[Sample]| s.iter().map(|x| x.size as u64).sum::<u64>();
    let total = bytes(video) + bytes(audio);
    let start = ftyp();
    let chunks = |base: u64| {
        let (mut v, mut a, mut at) = (vec![], vec![], base);
        for &(is_video, first, n) in order {
            let s = if is_video { video } else { audio };
            if is_video { &mut v } else { &mut a }.push((at, n as u32));
            at += bytes(&s[first..first + n]);
        }
        (v, a)
    };
    // The index holds file positions, which depend on its own size: laid out until the two agree.
    let mut size = 0;
    loop {
        let base = (start.len() + size) as u64 + 16;
        let (v, a) = chunks(base);
        let m = moov(f, (video, &v), (audio, &a), false);
        if m.len() == size {
            let mut out = start;
            out.extend(m);
            out.extend(be32(&[1]));
            out.extend(b"mdat");
            out.extend((total + 16).to_be_bytes());
            return out;
        }
        size = m.len();
    }
}

/// A recording in progress.
pub struct Recording {
    out: BufWriter<File>,
    at: u64,
    cover: u64,
    format: Format,
    video: Vec<Sample>,
    audio: Vec<Sample>,
    chunks: [Vec<(u64, u32)>; 2],
    time: [u64; 2],
    seq: u32,
}

impl Recording {
    pub fn create(path: &Path, format: Format) -> io::Result<Recording> {
        let mut out = BufWriter::with_capacity(1 << 20, File::create(path)?);
        let head = ftyp();
        out.write_all(&head)?;
        // Room for the header that turns the pieces into one block of data when the recording ends.
        out.write_all(&boxed(b"free", &[&[0; 8]]))?;
        let m = moov(&format, (&[], &[]), (&[], &[]), true);
        out.write_all(&m)?;
        let cover = head.len() as u64;
        Ok(Recording { out, at: cover + 16 + m.len() as u64, cover, format, video: vec![], audio: vec![], chunks: [vec![], vec![]], time: [0; 2], seq: 0 })
    }

    /// Adds a piece: pictures from a key picture on, and the sound that goes with them.
    pub fn push(&mut self, video: &[Sample], vdata: &[u8], audio: &[Sample], adata: &[u8]) -> io::Result<()> {
        self.seq += 1;
        let traf = |id: u32, time: u64, s: &[Sample], offset: u32| {
            let rows: Vec<u32> = s.iter().flat_map(|x| [x.dur, x.size, if x.key { 0x0200_0000 } else { 0x0101_0000 }]).collect();
            let mut td = be32(&[0x0100_0000]);
            td.extend(time.to_be_bytes());
            boxed(b"traf", &[&boxed(b"tfhd", &[&be32(&[0x0002_0000, id])]), &boxed(b"tfdt", &[&td]), &boxed(b"trun", &[&be32(&[0x0000_0701, s.len() as u32, offset]), &be32(&rows)])])
        };
        let build = |base: u32| {
            let head = boxed(b"mfhd", &[&be32(&[0, self.seq])]);
            let v = if video.is_empty() { vec![] } else { traf(1, self.time[0], video, base) };
            let a = if audio.is_empty() { vec![] } else { traf(2, self.time[1], audio, base + vdata.len() as u32) };
            boxed(b"moof", &[&head, &v, &a])
        };
        let size = build(0).len() as u32;
        let m = build(size + 8);
        self.out.write_all(&m)?;
        self.out.write_all(&be32(&[8 + (vdata.len() + adata.len()) as u32]))?;
        self.out.write_all(b"mdat")?;
        self.out.write_all(vdata)?;
        self.out.write_all(adata)?;
        self.out.flush()?;
        let data = self.at + m.len() as u64 + 8;
        if !video.is_empty() {
            self.chunks[0].push((data, video.len() as u32));
        }
        if !audio.is_empty() {
            self.chunks[1].push((data + vdata.len() as u64, audio.len() as u32));
        }
        self.time[0] += video.iter().map(|s| s.dur as u64).sum::<u64>();
        self.time[1] += audio.iter().map(|s| s.dur as u64).sum::<u64>();
        self.video.extend(video);
        self.audio.extend(audio);
        self.at = data + (vdata.len() + adata.len()) as u64;
        Ok(())
    }

    /// Length so far, in seconds.
    pub fn seconds(&self) -> f64 {
        self.time[0] as f64 / self.format.scale as f64
    }

    /// Ends the file as an ordinary MP4: full index at the end, the pieces covered by one data block.
    pub fn finish(mut self) -> io::Result<()> {
        let m = moov(&self.format, (&self.video, &self.chunks[0]), (&self.audio, &self.chunks[1]), false);
        self.out.write_all(&m)?;
        self.out.flush()?;
        let mut head = be32(&[1]);
        head.extend(b"mdat");
        head.extend((self.at - self.cover).to_be_bytes());
        // Last, in a single write: until here the file is still valid in its growing form.
        self.out.seek(SeekFrom::Start(self.cover))?;
        self.out.write_all(&head)?;
        self.out.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format() -> Format {
        Format { colour: [0; 3], width: 640, height: 360, scale: 60_000, sps: super::super::h264::sps(640, 360, 60, 31), pps: super::super::h264::pps(true, true), aac: vec![0x11, 0x90] }
    }
    fn find(b: &[u8], n: &[u8]) -> usize {
        b.windows(n.len()).position(|w| w == n).unwrap()
    }

    #[test]
    fn clip_points_at_its_data() {
        let v: Vec<Sample> = (0..150).map(|i| Sample { size: 100 + i, dur: 1000, key: i % 60 == 0 }).collect();
        let a: Vec<Sample> = (0..118).map(|_| Sample { size: 50, dur: 1024, key: true }).collect();
        let f = format();
        let order = interleave(&f, &v, &a);
        assert_eq!(order.iter().filter(|o| o.0).map(|o| o.2).sum::<usize>(), v.len());
        assert_eq!(order.iter().filter(|o| !o.0).map(|o| o.2).sum::<usize>(), a.len());
        let h = clip_header(&f, &v, &a, &order);
        // The first chunk of video starts right after the header.
        let i = find(&h, b"stco");
        assert_eq!(u32::from_be_bytes(h[i + 12..i + 16].try_into().unwrap()) as usize, h.len());
    }

    #[test]
    fn a_recording_ends_as_one_plain_file() {
        let p = std::env::temp_dir().join(format!("cgd-mp4-{}.mp4", std::process::id()));
        let mut r = Recording::create(&p, format()).unwrap();
        for _ in 0..3 {
            r.push(&[Sample { size: 4, dur: 1000, key: true }, Sample { size: 3, dur: 2000, key: false }], b"VVVVvvv", &[Sample { size: 2, dur: 1024, key: true }], b"aa").unwrap();
        }
        assert!((r.seconds() - 0.15).abs() < 1e-9);
        r.finish().unwrap();
        let b = std::fs::read(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        // ftyp, one data block, index: nothing else at the top level.
        let (mut at, mut names) = (0usize, vec![]);
        while at < b.len() {
            let n = u32::from_be_bytes(b[at..at + 4].try_into().unwrap()) as usize;
            names.push(b[at + 4..at + 8].to_vec());
            at += if n == 1 { u64::from_be_bytes(b[at + 8..at + 16].try_into().unwrap()) as usize } else { n };
        }
        assert_eq!(names, vec![b"ftyp".to_vec(), b"mdat".to_vec(), b"moov".to_vec()]);
        let last = b.windows(4).rposition(|w| w == b"stco").unwrap(); // sound track
        let pos = u32::from_be_bytes(b[last + 12..last + 16].try_into().unwrap()) as usize;
        assert_eq!(&b[pos..pos + 2], b"aa");
    }
}
