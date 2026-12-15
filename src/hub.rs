//! The replay buffer: the last N seconds of encoded video and audio, kept in memory.

use crate::mix::Level;
use crate::util::{now, SEC};
use std::collections::VecDeque;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

pub const VIDEO: usize = 0;
pub const SYSTEM: usize = 1;
pub const DISCORD: usize = 2;
pub const MIC: usize = 3;
/// Tracks in the buffer. The combined one is only made when a file is saved.
pub const TRACKS: usize = 4;
pub const MIXED: usize = 4;

#[derive(Clone)]
pub struct Packet { pub data: Arc<[u8]>, pub pts: i64, pub key: bool, pub level: Level }

#[derive(Clone, PartialEq)]
pub struct VideoFormat { pub w: u32, pub h: u32, pub sps: Vec<u8>, pub pps: Vec<u8> }

pub enum Event { Packet(usize, Packet), Stop }

#[derive(Default)]
struct Inner {
    q: [VecDeque<Packet>; TRACKS],
    fmt: Option<VideoFormat>,
    keep: i64,
    rec: Option<Sender<Event>>,
    /// Peak level per quarter second, for the strip in the window and the "was the mic silent" check.
    peaks: [VecDeque<(i64, f32)>; 3],
}

#[derive(Default)]
pub struct Hub { inner: Mutex<Inner> }

pub struct Snapshot { pub q: [Vec<Packet>; TRACKS], pub fmt: VideoFormat }

const PEAK_STEP: i64 = SEC / 4;

impl Hub {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> { self.inner.lock().unwrap_or_else(|e| e.into_inner()) }

    pub fn set_keep(&self, secs: u32) { self.lock().keep = secs as i64 * SEC }

    pub fn push(&self, track: usize, p: Packet) {
        let mut g = self.lock();
        if let Some(tx) = &g.rec {
            if tx.send(Event::Packet(track, p.clone())).is_err() { g.rec = None }
        }
        g.q[track].push_back(p);
        let cut = now() - g.keep - 3 * SEC;
        while g.q[track].front().map(|p| p.pts < cut).unwrap_or(false) { g.q[track].pop_front(); }
    }

    /// Called when the encoder (re)starts. Same format = old footage still fits, so keep it.
    /// Returns true if a running recording had to be ended because the format changed.
    pub fn set_format(&self, f: VideoFormat) -> bool {
        let mut g = self.lock();
        if g.fmt.as_ref() == Some(&f) { return false }
        g.q[VIDEO].clear();
        g.fmt = Some(f);
        match g.rec.take() { Some(tx) => { let _ = tx.send(Event::Stop); true } None => false }
    }

    pub fn clear(&self) { for q in self.lock().q.iter_mut() { q.clear() } }

    pub fn peak(&self, which: usize, t: i64, v: f32) {
        let mut g = self.lock();
        let cut = now() - g.keep.max(10 * SEC) - 3 * SEC;
        let q = &mut g.peaks[which];
        let slot = t - t.rem_euclid(PEAK_STEP);
        match q.back_mut() { Some(b) if b.0 >= slot => b.1 = b.1.max(v), _ => q.push_back((slot, v)) }
        while q.front().map(|p| p.0 < cut).unwrap_or(false) { q.pop_front(); }
    }

    /// Loudest peak between two moments.
    pub fn loudest(&self, which: usize, from: i64, to: i64) -> f32 {
        self.lock().peaks[which].iter().filter(|p| p.0 + PEAK_STEP > from && p.0 <= to).fold(0.0, |a, p| a.max(p.1))
    }

    /// `n` evenly spaced levels covering the buffer, oldest first.
    pub fn strip(&self, which: usize, n: usize) -> Vec<f32> {
        let g = self.lock();
        let (t, span) = (now(), g.keep.max(SEC));
        let mut out = vec![0.0f32; n];
        for (at, v) in &g.peaks[which] {
            let i = ((at - (t - span)) as f64 / span as f64 * n as f64).floor();
            if i >= 0.0 && (i as usize) < n { let i = i as usize; out[i] = out[i].max(*v) }
        }
        out
    }

    pub fn latest(&self, track: usize) -> i64 { self.lock().q[track].back().map(|p| p.pts).unwrap_or(0) }

    /// (seconds available, bytes held)
    pub fn held(&self) -> (f64, usize) {
        let g = self.lock();
        let first = g.q[VIDEO].iter().find(|p| p.key).map(|p| p.pts);
        let secs = match (first, g.q[VIDEO].back()) { (Some(a), Some(b)) => (b.pts - a).min(g.keep) as f64 / SEC as f64, _ => 0.0 };
        (secs, g.q.iter().flatten().map(|p| p.data.len()).sum())
    }

    /// Everything from the last keyframe at or before `from` up to `to`.
    /// Picture from `pics` (another monitor's buffer), sound from this one.
    pub fn snapshot_with(&self, pics: &Hub, from: i64, to: i64) -> Option<Snapshot> {
        let (fmt, video) = {
            let p = pics.lock();
            let fmt = p.fmt.clone()?;
            let v = &p.q[VIDEO];
            let start = v.iter().rposition(|p| p.key && p.pts <= from).or_else(|| v.iter().position(|p| p.key))?;
            (fmt, v.iter().skip(start).filter(|p| p.pts <= to).cloned().collect::<Vec<_>>())
        };
        let g = self.lock();
        let t0 = video.first()?.pts;
        let mut q: [Vec<Packet>; TRACKS] = Default::default();
        for t in 1..TRACKS {
            q[t] = g.q[t].iter().filter(|p| p.pts + crate::audio::FRAME_TIME > t0 && p.pts <= to).cloned().collect();
        }
        q[VIDEO] = video;
        Some(Snapshot { q, fmt })
    }

    /// Start feeding a recording, beginning from the most recent keyframe.
    pub fn attach(&self, tx: Sender<Event>) -> Option<VideoFormat> {
        let mut g = self.lock();
        let fmt = g.fmt.clone()?;
        let start = g.q[VIDEO].iter().rposition(|p| p.key)?;
        let t0 = g.q[VIDEO][start].pts;
        for p in g.q[VIDEO].iter().skip(start) { let _ = tx.send(Event::Packet(VIDEO, p.clone())); }
        for t in 1..TRACKS {
            for p in g.q[t].iter().filter(|p| p.pts + crate::audio::FRAME_TIME > t0) { let _ = tx.send(Event::Packet(t, p.clone())); }
        }
        g.rec = Some(tx);
        Some(fmt)
    }

    pub fn detach(&self) { if let Some(tx) = self.lock().rec.take() { let _ = tx.send(Event::Stop); } }
}
