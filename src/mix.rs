//! Makes the combined track when a file is saved. Each source gets one volume for the whole
//! file, so quiet and loud moments inside a clip stay exactly as they were.

use crate::audio::{Aac, FRAME, FRAME_TIME};
use crate::config::Config;
use crate::hub::*;
use crate::util::Res;
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;

/// Where each source lands with its slider at 100%: voices a little above the game.
const VOICE: f32 = -18.0;
const GAME: f32 = -22.0;
/// Never turn anything up more than this, so a quiet room doesn't become loud hiss.
const MOST: f32 = 12.0;

/// What the rest of the program needs to know about a block of sound without decoding it.
#[derive(Clone, Copy, Default)]
pub struct Level {
    /// Mean square after weighting by how loud the ear finds it (ITU-R BS.1770), both sides added.
    pub power: f32,
    pub peak: f32,
}

/// The two BS.1770 filters at 48 kHz.
#[derive(Default)]
pub struct Meter([[f64; 4]; 2]);

impl Meter {
    pub fn measure(&mut self, pcm: &[f32]) -> Level {
        let (mut sum, mut peak) = (0.0f64, 0.0f32);
        for pair in pcm.chunks_exact(2) {
            for (z, &x) in self.0.iter_mut().zip(pair) {
                peak = peak.max(x.abs());
                let x = x as f64 + 1e-18; // keeps silence from grinding through denormals
                let a = 1.53512485958697 * x + z[0];
                z[0] = -2.69169618940638 * x + 1.69065929318241 * a + z[1];
                z[1] = 1.19839281085285 * x - 0.73248077421585 * a;
                let b = a + z[2];
                z[2] = -2.0 * a + 1.99004745483398 * b + z[3];
                z[3] = a - 0.99007225036621 * b;
                sum += b * b;
            }
        }
        Level { power: (sum / (pcm.len() / 2).max(1) as f64) as f32, peak }
    }
}

/// Loudness of the parts where something is actually happening, in LUFS. None if that's under a second. Anything below `floor` counts as silence.
pub fn loudness(l: &[Level], floor: f64) -> Option<f32> {
    let db = |p: f64| -0.691 + 10.0 * p.max(1e-12).log10();
    // 0.4 s windows, a new one every 0.1 s.
    let w: Vec<f64> = l.windows(19).step_by(5).map(|w| w.iter().map(|l| l.power as f64).sum::<f64>() / 19.0).collect();
    let above = |limit: f64| {
        let v: Vec<f64> = w.iter().copied().filter(|p| db(*p) > limit).collect();
        (v.len() >= 7).then(|| v.iter().sum::<f64>() / v.len() as f64)
    };
    let rough = db(above(floor)?);
    Some(db(above((rough - 10.0).max(floor))?) as f32)
}

/// One volume for each of SYSTEM, DISCORD and MIC. `last` remembers each source's previous
/// correction for clips where it barely made a sound.
pub fn gains(cfg: &Config, levels: [&[Level]; 3], last: &mut [f32; 3]) -> [f32; 3] {
    let slider = [cfg.game_volume, cfg.discord_volume, cfg.mic_volume];
    let mut g = [0.0; 3];
    let mut heard = [None; 3];
    for i in 0..3 {
        if cfg.balance {
            // Typing and breathing reach about -44 on a live mic; talking is far above that.
            heard[i] = loudness(levels[i], if i == 2 { -40.0 } else { -50.0 });
            if let Some(l) = heard[i] {
                last[i] = (if i == 0 { GAME } else { VOICE } - l).clamp(-30.0, MOST)
            }
        }
        let fix = if cfg.balance { last[i] } else { 0.0 };
        g[i] = 10f32.powf(fix / 20.0) * slider[i] as f32 / 100.0;
    }
    // If the loud moments would overshoot, turn everything down together so the balance holds. The
    // top half percent is left to `soft`, or one scream would make the whole clip quiet.
    let n = levels.iter().map(|l| l.len()).max().unwrap_or(0);
    let mut tops: Vec<f32> = (0..n).map(|k| (0..3).map(|i| levels[i].get(k).map_or(0.0, |l| l.peak * g[i])).sum::<f32>()).collect();
    tops.sort_by(f32::total_cmp);
    let top = tops.get(n.saturating_sub(1 + n / 200)).copied().unwrap_or(0.0);
    let trim = (0.9 / top.max(0.9)).max(0.63);
    let g = g.map(|v| v * trim);
    let t = |v: Option<f32>| v.map_or("quiet".into(), |v| format!("{v:.1}"));
    crate::logf!(
        "levels: game {} discord {} mic {} LUFS, volumes {:.4} {:.4} {:.4}",
        t(heard[0]), t(heard[1]), t(heard[2]), g[0], g[1], g[2]
    );
    g
}

/// AAC back to sound.
struct Decoder {
    mft: IMFTransform,
    cb: u32,
}

impl Decoder {
    fn new() -> Res<Self> {
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&CMSAACDecMFT, None, CLSCTX_INPROC_SERVER)?;
            let i = MFCreateMediaType()?;
            i.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            i.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            i.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
            i.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            i.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            i.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            // The tail of HEAACWAVEINFO, then the same stream description the MP4 carries.
            i.SetBlob(&MF_MT_USER_DATA, &[0, 0, 0x29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x90])?;
            mft.SetInputType(0, &i, 0)?;
            let mut n = 0;
            loop {
                let o = mft.GetOutputAvailableType(0, n)?;
                if o.GetGUID(&MF_MT_SUBTYPE)? == MFAudioFormat_Float && o.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)? == 2 {
                    mft.SetOutputType(0, &o, 0)?;
                    break;
                }
                n += 1;
            }
            let cb = mft.GetOutputStreamInfo(0)?.cbSize.max(1 << 14);
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            Ok(Self { mft, cb })
        }
    }

    fn feed(&mut self, data: &[u8], out: &mut VecDeque<f32>) -> Res<()> {
        unsafe {
            let buf = MFCreateMemoryBuffer(data.len() as u32)?;
            let mut p = std::ptr::null_mut();
            buf.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
            buf.Unlock()?;
            buf.SetCurrentLength(data.len() as u32)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&buf)?;
            self.mft.ProcessInput(0, &s, 0)?;
        }
        self.pull(out)
    }

    fn end(&mut self, out: &mut VecDeque<f32>) -> Res<()> {
        unsafe { self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)? }
        self.pull(out)
    }

    fn pull(&mut self, out: &mut VecDeque<f32>) -> Res<()> {
        unsafe {
            loop {
                let o = MFCreateSample()?;
                o.AddBuffer(&MFCreateMemoryBuffer(self.cb)?)?;
                let mut b = [MFT_OUTPUT_DATA_BUFFER { pSample: ManuallyDrop::new(Some(o.clone())), ..Default::default() }];
                let mut status = 0;
                let r = self.mft.ProcessOutput(0, &mut b, &mut status);
                ManuallyDrop::drop(&mut b[0].pSample);
                ManuallyDrop::drop(&mut b[0].pEvents);
                match r {
                    Ok(()) => {
                        let b = o.ConvertToContiguousBuffer()?;
                        let (mut p, mut n) = (std::ptr::null_mut(), 0);
                        b.Lock(&mut p, None, Some(&mut n))?;
                        out.extend(std::slice::from_raw_parts(p as *const f32, n as usize / 4));
                        let _ = b.Unlock();
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }
}

pub type Feed<'a> = Box<dyn Iterator<Item = Res<(i64, std::borrow::Cow<'a, [u8]>)>> + 'a>;

struct Source<'a> {
    feed: Feed<'a>,
    gain: f32,
    dec: Decoder,
    /// Times of packets that went in, oldest first. Each comes out as exactly one block.
    times: VecDeque<i64>,
    pcm: VecDeque<f32>,
    ended: bool,
}

const BLOCK: usize = FRAME as usize * 2;

impl Source<'_> {
    /// Time of the next block, decoding as much as needed to have it ready.
    fn next(&mut self) -> Res<Option<i64>> {
        while self.pcm.len() < BLOCK {
            if self.ended {
                return Ok(None);
            }
            match self.feed.next() {
                Some(p) => {
                    let (t, d) = p?;
                    self.times.push_back(t);
                    self.dec.feed(&d, &mut self.pcm)?
                }
                None => {
                    self.ended = true;
                    self.dec.end(&mut self.pcm)?
                }
            }
        }
        Ok(self.times.front().copied())
    }
}

/// Mix packets of several tracks into new packets with the same timestamps.
pub fn mix<'a>(sources: Vec<(Feed<'a>, f32)>, mut sink: impl FnMut(Vec<u8>, i64) -> Res<()>) -> Res<()> {
    let mut src = vec![];
    for (feed, gain) in sources {
        src.push(Source { feed, gain, dec: Decoder::new()?, times: VecDeque::new(), pcm: VecDeque::new(), ended: false })
    }
    let mut enc = Aac::new()?;
    let mut sum = [0.0f32; BLOCK];
    loop {
        let mut heads = vec![];
        for s in &mut src {
            heads.push(s.next()?)
        }
        let Some(t) = heads.iter().flatten().min().copied() else { break };
        sum.fill(0.0);
        for (s, h) in src.iter_mut().zip(heads) {
            // Every track is cut into the same blocks, so "same time" only has to survive rounding.
            if h.is_some_and(|h| h - t < FRAME_TIME / 2) {
                s.times.pop_front();
                for (a, v) in sum.iter_mut().zip(s.pcm.drain(..BLOCK)) {
                    *a += v * s.gain
                }
            }
        }
        for v in sum.iter_mut() {
            *v = soft(*v)
        }
        for (d, at) in enc.encode(&sum, t)? {
            sink(d, at)?
        }
    }
    for (d, at) in enc.finish()? {
        sink(d, at)?
    }
    Ok(())
}

/// Leaves normal levels untouched and rounds off peaks instead of crackling.
fn soft(x: f32) -> f32 {
    let a = x.abs();
    if a <= 0.9 {
        x
    } else {
        x.signum() * (0.9 + 0.1 * ((a - 0.9) / 0.1).tanh())
    }
}

/// Packets of one buffered track, as a feed for `mix`.
pub fn from_packets(p: &[Packet]) -> Feed<'_> {
    Box::new(p.iter().map(|p| Ok((p.pts, std::borrow::Cow::Borrowed(&p.data[..])))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(secs: f32, vol: f32) -> Vec<Level> {
        let mut m = Meter::default();
        let pcm: Vec<f32> = (0..(secs * 48000.0) as usize).flat_map(|i| {
            let v = (i as f32 * 997.0 / 48000.0 * std::f32::consts::TAU).sin() * vol;
            [v, v]
        }).collect();
        pcm.chunks_exact(BLOCK).map(|b| m.measure(b)).collect()
    }

    #[test]
    fn meter_matches_the_standard() {
        // A full-scale 997 Hz sine on both sides reads 0 LUFS.
        assert!((loudness(&tone(3.0, 1.0), -50.0).unwrap()).abs() < 0.1);
        assert!((loudness(&tone(3.0, 0.1), -50.0).unwrap() + 20.0).abs() < 0.1);
    }

    #[test]
    fn pauses_do_not_count_and_silence_is_left_alone() {
        let mut l = tone(3.0, 0.1);
        l.extend(vec![Level::default(); 1500]);
        assert!((loudness(&l, -50.0).unwrap() + 20.0).abs() < 1.0);
        assert!(loudness(&vec![Level::default(); 1500], -50.0).is_none());
    }
}
