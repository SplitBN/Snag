//! A small MP4 writer. Clips are written with the index first; recordings are written as
//! fragments (so a crash still leaves a playable file) and turned into a normal MP4 at the end.

use std::io::{self, Seek, SeekFrom, Write};

#[derive(Clone)]
pub enum Kind {
    Video { w: u32, h: u32, sps: Vec<u8>, pps: Vec<u8> },
    Audio,
}

#[derive(Clone)]
pub struct Track {
    pub kind: Kind,
    pub name: &'static str,
    /// Media-time units to skip at the start so every track begins at the same instant.
    pub skip: u32,
    pub default_on: bool,
}

#[derive(Clone, Copy)]
pub struct Sample { pub size: u32, pub dur: u32, pub key: bool }

#[derive(Clone, Copy)]
struct Chunk { offset: u64, samples: u32 }

#[derive(Default, Clone)]
pub struct Index { samples: Vec<Sample>, chunks: Vec<Chunk> }

impl Index {
    fn push_chunk(&mut self, offset: u64, s: &[Sample]) {
        self.samples.extend_from_slice(s);
        self.chunks.push(Chunk { offset, samples: s.len() as u32 });
    }
    fn dur(&self) -> u64 { self.samples.iter().map(|s| s.dur as u64).sum() }
}

pub const VIDEO_SCALE: u32 = 90_000;
pub const AUDIO_SCALE: u32 = 48_000;
const MOVIE_SCALE: u32 = 1000;

impl Track {
    pub fn scale(&self) -> u32 { if matches!(self.kind, Kind::Video { .. }) { VIDEO_SCALE } else { AUDIO_SCALE } }
}

struct B(Vec<u8>);
impl B {
    fn u8(&mut self, v: u8) { self.0.push(v) }
    fn u16(&mut self, v: u16) { self.0.extend(v.to_be_bytes()) }
    fn u32(&mut self, v: u32) { self.0.extend(v.to_be_bytes()) }
    fn u64(&mut self, v: u64) { self.0.extend(v.to_be_bytes()) }
    fn raw(&mut self, v: &[u8]) { self.0.extend_from_slice(v) }
    fn zero(&mut self, n: usize) { self.0.resize(self.0.len() + n, 0) }
    fn bx(&mut self, tag: &[u8; 4], f: impl FnOnce(&mut B)) {
        let at = self.0.len();
        self.u32(0);
        self.raw(tag);
        f(self);
        let n = (self.0.len() - at) as u32;
        self.0[at..at + 4].copy_from_slice(&n.to_be_bytes());
    }
    fn matrix(&mut self) {
        for v in [0x10000u32, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000] { self.u32(v) }
    }
}

fn ftyp() -> Vec<u8> {
    let mut b = B(vec![]);
    b.bx(b"ftyp", |b| { b.raw(b"isom"); b.u32(0x200); b.raw(b"isomiso6avc1mp41") });
    b.0
}

fn moov(tracks: &[Track], idx: &[Index], fragmented: bool) -> Vec<u8> {
    let mut b = B(vec![]);
    let movie_dur = |t: &Track, i: &Index| (i.dur().saturating_sub(t.skip as u64)) * MOVIE_SCALE as u64 / t.scale() as u64;
    let total = tracks.iter().zip(idx).map(|(t, i)| movie_dur(t, i)).max().unwrap_or(0) as u32;
    b.bx(b"moov", |b| {
        b.bx(b"mvhd", |b| {
            b.zero(12); b.u32(MOVIE_SCALE); b.u32(total);
            b.u32(0x10000); b.u16(0x100); b.zero(10); b.matrix(); b.zero(24);
            b.u32(tracks.len() as u32 + 1);
        });
        for (n, (t, i)) in tracks.iter().zip(idx).enumerate() { trak(b, n as u32 + 1, t, i, movie_dur(t, i) as u32) }
        if fragmented {
            b.bx(b"mvex", |b| for n in 0..tracks.len() {
                b.bx(b"trex", |b| { b.u32(0); b.u32(n as u32 + 1); b.u32(1); b.zero(12) });
            });
        }
    });
    b.0
}

fn trak(b: &mut B, id: u32, t: &Track, i: &Index, movie_dur: u32) {
    let (w, h) = match t.kind { Kind::Video { w, h, .. } => (w, h), _ => (0, 0) };
    let video = w > 0;
    b.bx(b"trak", |b| {
        b.bx(b"tkhd", |b| {
            b.u32(if t.default_on { 3 } else { 2 });
            b.zero(8); b.u32(id); b.zero(4); b.u32(movie_dur); b.zero(8);
            b.u16(0); b.u16(if video { 0 } else { 1 });
            b.u16(if video { 0 } else { 0x100 }); b.u16(0);
            b.matrix(); b.u32(w << 16); b.u32(h << 16);
        });
        if t.skip > 0 {
            b.bx(b"edts", |b| b.bx(b"elst", |b| { b.u32(0); b.u32(1); b.u32(movie_dur); b.u32(t.skip); b.u32(0x10000) }));
        }
        b.bx(b"mdia", |b| {
            b.bx(b"mdhd", |b| { b.zero(12); b.u32(t.scale()); b.u32(i.dur() as u32); b.u16(0x55c4); b.u16(0) });
            b.bx(b"hdlr", |b| {
                b.zero(8); b.raw(if video { b"vide" } else { b"soun" }); b.zero(12);
                b.raw(t.name.as_bytes()); b.u8(0);
            });
            b.bx(b"minf", |b| {
                if video { b.bx(b"vmhd", |b| { b.u32(1); b.zero(8) }) } else { b.bx(b"smhd", |b| b.zero(8)) }
                b.bx(b"dinf", |b| b.bx(b"dref", |b| { b.u32(0); b.u32(1); b.bx(b"url ", |b| b.u32(1)) }));
                stbl(b, t, i);
            });
        });
        // `name` is what NVIDIA writes and ffprobe shows; `©nam` is what mpv shows.
        b.bx(b"udta", |b| {
            b.bx(b"name", |b| b.raw(t.name.as_bytes()));
            b.bx(b"\xa9nam", |b| { b.u16(t.name.len() as u16); b.u16(0x55c4); b.raw(t.name.as_bytes()) });
        });
    });
}

fn stbl(b: &mut B, t: &Track, i: &Index) {
    b.bx(b"stbl", |b| {
        b.bx(b"stsd", |b| {
            b.u32(0); b.u32(1);
            match &t.kind {
                Kind::Video { w, h, sps, pps } => b.bx(b"avc1", |b| {
                    b.zero(6); b.u16(1); b.zero(16); b.u16(*w as u16); b.u16(*h as u16);
                    b.u32(0x480000); b.u32(0x480000); b.u32(0); b.u16(1); b.zero(32); b.u16(24); b.u16(0xffff);
                    b.bx(b"avcC", |b| {
                        b.raw(&[1, sps[1], sps[2], sps[3], 0xff, 0xe1]);
                        b.u16(sps.len() as u16); b.raw(sps);
                        b.u8(1); b.u16(pps.len() as u16); b.raw(pps);
                        if sps[1] >= 100 { b.raw(&[0xfd, 0xf8, 0xf8, 0]) }
                    });
                    b.bx(b"colr", |b| { b.raw(b"nclx"); b.u16(1); b.u16(1); b.u16(1); b.u8(0) });
                }),
                Kind::Audio => b.bx(b"mp4a", |b| {
                    b.zero(6); b.u16(1); b.zero(8); b.u16(2); b.u16(16); b.zero(4); b.u32(AUDIO_SCALE << 16);
                    b.bx(b"esds", |b| {
                        b.u32(0);
                        b.raw(&[3, 25, 0, 0, 0, 4, 17, 0x40, 0x15, 0, 0, 0]);
                        b.u32(192_000); b.u32(192_000);
                        b.raw(&[5, 2, 0x11, 0x90, 6, 1, 2]); // AAC-LC, 48 kHz, stereo
                    });
                }),
            }
        });
        b.bx(b"stts", |b| {
            let mut runs: Vec<(u32, u32)> = vec![];
            for s in &i.samples {
                match runs.last_mut() { Some(r) if r.1 == s.dur => r.0 += 1, _ => runs.push((1, s.dur)) }
            }
            b.u32(0); b.u32(runs.len() as u32);
            for (n, d) in runs { b.u32(n); b.u32(d) }
        });
        if matches!(t.kind, Kind::Video { .. }) && !i.samples.is_empty() {
            let keys: Vec<u32> = i.samples.iter().enumerate().filter(|(_, s)| s.key).map(|(n, _)| n as u32 + 1).collect();
            b.bx(b"stss", |b| { b.u32(0); b.u32(keys.len() as u32); for k in keys { b.u32(k) } });
        }
        b.bx(b"stsc", |b| {
            let mut runs: Vec<(u32, u32)> = vec![];
            for (n, c) in i.chunks.iter().enumerate() {
                if runs.last().map(|r| r.1) != Some(c.samples) { runs.push((n as u32 + 1, c.samples)) }
            }
            b.u32(0); b.u32(runs.len() as u32);
            for (first, n) in runs { b.u32(first); b.u32(n); b.u32(1) }
        });
        b.bx(b"stsz", |b| { b.u32(0); b.u32(0); b.u32(i.samples.len() as u32); for s in &i.samples { b.u32(s.size) } });
        if i.chunks.last().map(|c| c.offset > u32::MAX as u64).unwrap_or(false) {
            b.bx(b"co64", |b| { b.u32(0); b.u32(i.chunks.len() as u32); for c in &i.chunks { b.u64(c.offset) } });
        } else {
            b.bx(b"stco", |b| { b.u32(0); b.u32(i.chunks.len() as u32); for c in &i.chunks { b.u32(c.offset as u32) } });
        }
    });
}

/// One run of consecutive samples from a single track.
pub struct Run<'a> { pub track: usize, pub samples: Vec<Sample>, pub data: Vec<&'a [u8]> }

/// Write a finished clip in one go, index first.
pub fn write_clip(w: &mut impl Write, tracks: &[Track], runs: &[Run]) -> io::Result<()> {
    let head = ftyp();
    let build = |base: u64| {
        let mut idx = vec![Index::default(); tracks.len()];
        let mut at = base;
        for r in runs {
            idx[r.track].push_chunk(at, &r.samples);
            at += r.samples.iter().map(|s| s.size as u64).sum::<u64>();
        }
        (moov(tracks, &idx, false), at)
    };
    // The index size depends only on whether offsets need 64 bits, so two passes settle it.
    let guess = build(0).0.len() as u64;
    let mut base = head.len() as u64 + guess + 16;
    let (mut m, mut end) = build(base);
    if m.len() as u64 != guess {
        base = head.len() as u64 + m.len() as u64 + 16;
        (m, end) = build(base);
    }
    w.write_all(&head)?;
    w.write_all(&m)?;
    w.write_all(&1u32.to_be_bytes())?;
    w.write_all(b"mdat")?;
    w.write_all(&(end - base + 16).to_be_bytes())?;
    for r in runs { for d in &r.data { w.write_all(d)? } }
    w.flush()
}

pub struct Recorder<W: Write + Seek> {
    w: W,
    tracks: Vec<Track>,
    idx: Vec<Index>,
    times: Vec<u64>,
    at: u64,
    hole: u64,
    seq: u32,
}

impl<W: Write + Seek> Recorder<W> {
    pub fn new(mut w: W, tracks: Vec<Track>) -> io::Result<Self> {
        let head = ftyp();
        let hole = head.len() as u64;
        w.write_all(&head)?;
        // 16 spare bytes: at the end they become the header of one big mdat that swallows the fragments.
        w.write_all(&16u32.to_be_bytes())?;
        w.write_all(b"free\0\0\0\0\0\0\0\0")?;
        let idx = vec![Index::default(); tracks.len()];
        let m = moov(&tracks, &idx, true);
        w.write_all(&m)?;
        let times = vec![0; tracks.len()];
        Ok(Self { w, tracks, idx, times, at: hole + 16 + m.len() as u64, hole, seq: 0 })
    }

    pub fn fragment(&mut self, runs: &[Run]) -> io::Result<()> {
        if runs.is_empty() { return Ok(()) }
        self.seq += 1;
        let build = |moof_len: u32| {
            let mut b = B(vec![]);
            let mut off = moof_len + 8;
            b.bx(b"moof", |b| {
                b.bx(b"mfhd", |b| { b.u32(0); b.u32(self.seq) });
                for r in runs {
                    b.bx(b"traf", |b| {
                        b.bx(b"tfhd", |b| { b.u32(0x020000); b.u32(r.track as u32 + 1) });
                        b.bx(b"tfdt", |b| { b.u32(0x0100_0000); b.u64(self.times[r.track]) });
                        b.bx(b"trun", |b| {
                            b.u32(0x0701); b.u32(r.samples.len() as u32); b.u32(off);
                            for s in &r.samples {
                                b.u32(s.dur); b.u32(s.size);
                                b.u32(if s.key { 0x0200_0000 } else { 0x0101_0000 });
                            }
                        });
                    });
                    off += r.samples.iter().map(|s| s.size).sum::<u32>();
                }
            });
            (b.0, off - moof_len)
        };
        let len = build(0).0.len() as u32;
        let (m, mdat) = build(len);
        self.w.write_all(&m)?;
        self.w.write_all(&mdat.to_be_bytes())?;
        self.w.write_all(b"mdat")?;
        let mut at = self.at + m.len() as u64 + 8;
        for r in runs {
            for d in &r.data { self.w.write_all(d)? }
            self.idx[r.track].push_chunk(at, &r.samples);
            at += r.samples.iter().map(|s| s.size as u64).sum::<u64>();
            self.times[r.track] += r.samples.iter().map(|s| s.dur as u64).sum::<u64>();
        }
        self.at = at;
        self.w.flush()
    }

    /// Where each packet of a track sits in the file: (offset, length, duration).
    pub fn packets(&self, track: usize) -> Vec<(u64, u32, u32)> {
        let i = &self.idx[track];
        let mut s = i.samples.iter();
        let mut out = Vec::with_capacity(i.samples.len());
        for c in &i.chunks {
            let mut at = c.offset;
            for s in s.by_ref().take(c.samples as usize) {
                out.push((at, s.size, s.dur));
                at += s.size as u64;
            }
        }
        out
    }

    /// Add a whole audio track after the fact, listed right after the video. Until `finish` the
    /// file stays playable without it.
    pub fn add_track(&mut self, track: Track, samples: &[Sample], data: &[u8]) -> io::Result<()> {
        self.w.seek(SeekFrom::Start(self.at))?;
        self.w.write_all(&(data.len() as u32 + 8).to_be_bytes())?;
        self.w.write_all(b"mdat")?;
        self.w.write_all(data)?;
        let mut at = self.at + 8;
        let mut idx = Index::default();
        for s in samples.chunks(24) {
            idx.push_chunk(at, s);
            at += s.iter().map(|s| s.size as u64).sum::<u64>();
        }
        self.at = at;
        for t in &mut self.tracks[1..] { t.default_on = false }
        self.tracks.insert(1, track);
        self.idx.insert(1, idx);
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<W> {
        let m = moov(&self.tracks, &self.idx, false);
        self.w.seek(SeekFrom::Start(self.at))?;
        self.w.write_all(&m)?;
        self.w.flush()?;
        self.w.seek(SeekFrom::Start(self.hole))?;
        self.w.write_all(&1u32.to_be_bytes())?;
        self.w.write_all(b"mdat")?;
        self.w.write_all(&(self.at - self.hole).to_be_bytes())?;
        self.w.flush()?;
        Ok(self.w)
    }
}
