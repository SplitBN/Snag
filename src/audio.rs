//! Three audio sources (game, Discord, mic) that each always produce one unbroken stream. If a device goes away its
//! track carries on as silence, so nothing slips out of sync.

use crate::config::Device;
use crate::devices::{enumerator, find_mic};
use crate::hub::*;
use crate::state::{set, State};
use crate::util::{fault, now, Res, SEC};
use crate::mix::{Level, Meter};
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::*};
use std::sync::{mpsc, Arc};
use std::time::Duration;
use windows::core::{implement, Interface};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
use windows::Win32::System::Com::*;
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::Threading::*;
use windows::Win32::System::Variant::VT_BLOB;

pub const RATE: i64 = 48_000;
pub const FRAME: i64 = 1024;
pub const FRAME_TIME: i64 = FRAME * SEC / RATE;

fn time_of(epoch: i64, sample: i64) -> i64 {
    epoch + (sample as i128 * SEC as i128 / RATE as i128) as i64
}

pub struct Aac {
    mft: IMFTransform,
    cb: u32,
}

impl Aac {
    pub fn new() -> Res<Self> {
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)?;
            let base = |sub| -> windows::core::Result<IMFMediaType> {
                let t = MFCreateMediaType()?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                t.SetGUID(&MF_MT_SUBTYPE, sub)?;
                t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE as u32)?;
                t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                Ok(t)
            };
            let i = base(&MFAudioFormat_PCM)?;
            i.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
            i.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE as u32 * 4)?;
            mft.SetInputType(0, &i, 0)?;
            let o = base(&MFAudioFormat_AAC)?;
            o.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)?;
            mft.SetOutputType(0, &o, 0)?;
            let cb = mft.GetOutputStreamInfo(0)?.cbSize.max(8192);
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            Ok(Self { mft, cb })
        }
    }

    /// Feed one 1024-sample stereo block; returns finished packets with the encoder's own timestamps.
    pub fn encode(&mut self, pcm: &[f32], t: i64) -> Res<Vec<(Vec<u8>, i64)>> {
        unsafe {
            let buf = MFCreateMemoryBuffer(pcm.len() as u32 * 2)?;
            let mut p = std::ptr::null_mut();
            buf.Lock(&mut p, None, None)?;
            let dst = std::slice::from_raw_parts_mut(p as *mut i16, pcm.len());
            for (d, s) in dst.iter_mut().zip(pcm) {
                *d = (s.clamp(-1.0, 1.0) * 32767.0) as i16
            }
            buf.Unlock()?;
            buf.SetCurrentLength(pcm.len() as u32 * 2)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&buf)?;
            s.SetSampleTime(t)?;
            s.SetSampleDuration(FRAME_TIME)?;
            self.mft.ProcessInput(0, &s, 0)?;
        }
        self.pull()
    }

    /// The last packets still inside the encoder.
    pub fn finish(&mut self) -> Res<Vec<(Vec<u8>, i64)>> {
        unsafe { self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)? }
        self.pull()
    }

    fn pull(&mut self) -> Res<Vec<(Vec<u8>, i64)>> {
        unsafe {
            let mut done = vec![];
            loop {
                let o = MFCreateSample()?;
                o.AddBuffer(&MFCreateMemoryBuffer(self.cb)?)?;
                let mut out = [MFT_OUTPUT_DATA_BUFFER { pSample: ManuallyDrop::new(Some(o.clone())), ..Default::default() }];
                let mut status = 0;
                let r = self.mft.ProcessOutput(0, &mut out, &mut status);
                ManuallyDrop::drop(&mut out[0].pSample);
                ManuallyDrop::drop(&mut out[0].pEvents);
                match r {
                    Ok(()) => {
                        let b = o.ConvertToContiguousBuffer()?;
                        let (mut p, mut n) = (std::ptr::null_mut(), 0);
                        b.Lock(&mut p, None, Some(&mut n))?;
                        let v = std::slice::from_raw_parts(p, n as usize).to_vec();
                        let _ = b.Unlock();
                        if !v.is_empty() {
                            done.push((v, o.GetSampleTime()?))
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(done),
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }
}

/// Places incoming audio on a continuous 48 kHz timeline.
struct Line {
    st: Arc<State>,
    track: usize,
    epoch: i64,
    next: i64,
    buf: Vec<f32>,
    enc: Aac,
    meter: Meter,
    /// Levels of blocks still inside the encoder.
    levels: VecDeque<(i64, Level)>,
}

impl Line {
    fn sample_at(&self, t: i64) -> i64 {
        ((t - self.epoch) as i128 * RATE as i128 / SEC as i128) as i64
    }

    fn push(&mut self, at: Option<i64>, pcm: &[f32]) -> Res<()> {
        let mut pcm = pcm;
        if let Some(t) = at {
            let off = self.sample_at(t) - self.next;
            // Under 40 ms is normal jitter. More means a gap or an overlap worth correcting.
            if off > RATE / 25 {
                self.fill(off)?
            } else if off < -RATE / 25 {
                pcm = &pcm[((-off) as usize * 2).min(pcm.len())..];
            }
        }
        self.add(pcm)
    }

    fn fill(&mut self, samples: i64) -> Res<()> {
        let mut left = samples;
        if left > RATE * 5 {
            // The PC slept or stalled. Jump ahead whole blocks rather than encode hours of nothing.
            let jump = (left - RATE) / FRAME * FRAME;
            self.next += jump;
            left -= jump;
        }
        let z = [0.0; FRAME as usize * 2];
        while left > 0 {
            let n = left.min(FRAME);
            self.add(&z[..n as usize * 2])?;
            left -= n
        }
        Ok(())
    }

    /// Nothing arrived lately: keep the track moving with silence, staying 250 ms behind live.
    fn catch_up(&mut self) -> Res<()> {
        let behind = self.sample_at(now()) - RATE / 4 - self.next;
        if behind > 0 {
            self.fill(behind)?
        }
        Ok(())
    }

    fn add(&mut self, pcm: &[f32]) -> Res<()> {
        self.buf.extend_from_slice(pcm);
        self.next += pcm.len() as i64 / 2;
        let full = FRAME as usize * 2;
        while self.buf.len() >= full {
            let block: Vec<f32> = self.buf.drain(..full).collect();
            let first = self.next - self.buf.len() as i64 / 2 - FRAME;
            let t = time_of(self.epoch, first);
            let level = self.meter.measure(&block);
            self.st.hub.peak(self.track - 1, t, level.peak);
            self.levels.push_back((t, level));
            for (d, at) in self.enc.encode(&block, t)? {
                while self.levels.front().is_some_and(|l| l.0 < at - FRAME_TIME / 2) {
                    self.levels.pop_front();
                }
                let level = self.levels.front().map(|l| l.1).unwrap_or_default();
                self.st.hub.push(self.track, Packet { data: d.into(), pts: at, key: true, level });
            }
        }
        Ok(())
    }
}

pub fn start(st: &Arc<State>) {
    let epoch = now();
    st.discord_pid.store(find_discord(), SeqCst);
    for track in [SYSTEM, DISCORD, MIC] {
        let st = st.clone();
        std::thread::Builder::new().name(label(track).into()).spawn(move || run(st, track, epoch)).unwrap();
    }
}

fn label(track: usize) -> &'static str {
    match track {
        MIC => "mic",
        DISCORD => "discord",
        _ => "game sound",
    }
}

fn run(st: Arc<State>, track: usize, epoch: i64) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    let encoder = || loop {
        match Aac::new() {
            Ok(e) => break e,
            Err(e) => {
                crate::logf!("audio encoder: {e}");
                std::thread::sleep(Duration::from_secs(1))
            }
        }
    };
    let mut line = Line { st: st.clone(), track, epoch, next: 0, buf: vec![], enc: encoder(), meter: Meter::default(), levels: VecDeque::new() };
    let health = match track {
        MIC => &st.mic,
        DISCORD => &st.discord,
        _ => &st.system,
    };
    while !st.quit.load(SeqCst) {
        let r = match track {
            MIC => mic(&st, &mut line),
            DISCORD => discord(&st, &mut line),
            _ => system(&st, &mut line),
        };
        if track == SYSTEM && r.is_ok() {
            continue; // Discord came or went: reopen straight away so the game doesn't drop out.
        }
        if let Err(e) = r {
            if set(health, false, &why(&e.to_string(), track, &st)) {
                crate::logf!("{}: {e}", label(track))
            }
            if track == MIC {
                let _ = st.mic_gone_since.compare_exchange(0, now(), SeqCst, SeqCst);
            }
        }
        if let Err(e) = line.catch_up() {
            crate::logf!("audio encoder restarted: {e}");
            line.enc = encoder();
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn why(e: &str, track: usize, st: &State) -> String {
    let name = match track {
        MIC => st.cfg().mic.as_ref().map(|m| m.name.clone()).unwrap_or_default(),
        DISCORD => "Discord".into(),
        _ => "Game sound".into(),
    };
    if e == "missing" {
        format!("{name} is disconnected")
    } else if e.contains("0x8889000A") {
        format!("another app has locked {name}")
    } else if e.contains("0x80070005") {
        "Windows is blocking microphone access".into()
    } else {
        format!("{name}: reconnecting")
    }
}

fn float_format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: 2,
        nSamplesPerSec: RATE as u32,
        nAvgBytesPerSec: RATE as u32 * 8,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

fn mic(st: &Arc<State>, line: &mut Line) -> Res<()> {
    let cfg = st.cfg();
    let Some(want): Option<Device> = cfg.mic.clone() else {
        st.mic_gone_since.store(0, SeqCst);
        set(&st.mic, true, "off");
        return Ok(());
    };
    let dev = find_mic(&want).ok_or("missing")?;
    let client: IAudioClient = unsafe { dev.Activate(CLSCTX_ALL, None)? };
    pull(st, line, &client, 0, &want.name, &|| false)
}

/// Set if this Windows can't record programs separately. Then Discord stays in the game track.
static NO_SPLIT: AtomicBool = AtomicBool::new(false);

fn system(st: &Arc<State>, line: &mut Line) -> Res<()> {
    // Every app's sound, whichever output it uses, minus Discord. Only one program can be left
    // out, so while Discord is closed that's us.
    let pid = st.discord_pid.load(SeqCst);
    let moved = || st.discord_pid.load(SeqCst) != pid;
    match loopback(if pid != 0 { pid } else { unsafe { GetCurrentProcessId() } }, false) {
        Ok(c) => {
            let name = if pid != 0 { "all apps except Discord" } else { "all apps" };
            return pull(st, line, &c, AUDCLNT_STREAMFLAGS_LOOPBACK, name, &moved);
        }
        Err(_) if moved() => return Ok(()),
        Err(e) => crate::logf!("per-app loopback unavailable, using the default output: {e}"),
    }
    NO_SPLIT.store(true, SeqCst);
    let c: IAudioClient = unsafe { enumerator()?.GetDefaultAudioEndpoint(eRender, eConsole)?.Activate(CLSCTX_ALL, None)? };
    pull(st, line, &c, AUDCLNT_STREAMFLAGS_LOOPBACK, "default output", &|| false)
}

fn discord(st: &Arc<State>, line: &mut Line) -> Res<()> {
    static LOOKED: AtomicI64 = AtomicI64::new(0);
    let off = || {
        st.discord_pid.store(0, SeqCst);
        set(&st.discord, true, "off");
    };
    if NO_SPLIT.load(SeqCst) {
        off();
        return Ok(());
    }
    let mut pid = st.discord_pid.load(SeqCst);
    if pid == 0 {
        if now() - LOOKED.load(Relaxed) < 2 * SEC {
            return Ok(());
        }
        LOOKED.store(now(), Relaxed);
        pid = find_discord();
    }
    // A handle pins this exact process, so its number can't be reused for something else meanwhile.
    let alive = match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
        Ok(h) if pid != 0 => Event(h),
        _ => {
            off();
            return Ok(());
        }
    };
    let gone = || unsafe { WaitForSingleObject(alive.0, 0) } == WAIT_OBJECT_0;
    let c = loopback(pid, true)?;
    st.discord_pid.store(pid, SeqCst);
    let r = pull(st, line, &c, AUDCLNT_STREAMFLAGS_LOOPBACK, "Discord", &gone);
    if gone() {
        crate::logf!("Discord closed");
        off()
    }
    r
}

/// Main process of the Discord desktop app, or 0.
fn find_discord() -> u32 {
    let stand_in = (crate::util::instance() != "snag").then(|| std::env::var("SNAG_DISCORD").ok()).flatten();
    let mut all = vec![];
    unsafe {
        let Ok(h) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return 0 };
        let h = Event(h);
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(h.0, &mut e).is_ok();
        while more {
            let n = crate::util::from_wide(&e.szExeFile).to_lowercase();
            if stand_in.as_ref().map_or(matches!(&n[..], "discord.exe" | "discordptb.exe" | "discordcanary.exe"), |s| *s == n) {
                all.push((e.th32ProcessID, e.th32ParentProcessID))
            }
            more = Process32NextW(h.0, &mut e).is_ok();
        }
    }
    // The main process starts all the others. A leftover helper has no children, so it loses.
    let roots = all.iter().filter(|p| !all.iter().any(|q| q.0 == p.1));
    roots.max_by_key(|p| all.iter().filter(|q| q.1 == p.0).count()).map_or(0, |p| p.0)
}

/// Plays one of our own sounds, asking Windows to leave it out of recordings.
pub fn play(pcm: Arc<Vec<f32>>) {
    std::thread::spawn(move || {
        if let Err(e) = play_now(&pcm) {
            crate::logf!("couldn't play a sound: {e}")
        }
    });
}

fn play_now(pcm: &[f32]) -> Res<()> {
    const PREVENT_LOOPBACK_CAPTURE: u32 = 0x0100_0000;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let open = |extra: u32| -> Res<IAudioClient> {
            let c: IAudioClient = enumerator()?.GetDefaultAudioEndpoint(eRender, eConsole)?.Activate(CLSCTX_ALL, None)?;
            let len = pcm.len() as i64 / 2 * SEC / RATE + SEC / 20;
            c.Initialize(AUDCLNT_SHAREMODE_SHARED, extra | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, len, 0, &float_format(), None)?;
            Ok(c)
        };
        let c = open(if fault("hide") { 0 } else { PREVENT_LOOPBACK_CAPTURE }).or_else(|e| {
            crate::logf!("sounds can't be hidden from recordings: {e}");
            open(0)
        })?;
        let r: IAudioRenderClient = c.GetService()?;
        let n = (pcm.len() as u32 / 2).min(c.GetBufferSize()?);
        std::ptr::copy_nonoverlapping(pcm.as_ptr(), r.GetBuffer(n)? as *mut f32, n as usize * 2);
        r.ReleaseBuffer(n, 0)?;
        c.Start()?;
        std::thread::sleep(Duration::from_millis(n as u64 * 1000 / RATE as u64 + 80));
        c.Stop()?;
    }
    Ok(())
}

struct Event(HANDLE);
impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Runs until the source fails, settings change, or `done` says to stop.
fn pull(st: &Arc<State>, line: &mut Line, client: &IAudioClient, flags: u32, name: &str, done: &dyn Fn() -> bool) -> Res<()> {
    let is_mic = line.track == MIC;
    let health = match line.track {
        MIC => &st.mic,
        DISCORD => &st.discord,
        _ => &st.system,
    };
    unsafe {
        let gen = st.audio_gen.load(SeqCst);
        let flags = flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &float_format(), None)?;
        let ev = Event(CreateEventW(None, false, false, None)?);
        client.SetEventHandle(ev.0)?;
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        crate::logf!("listening to {name}");
        let mut last = now();
        let mut heard = false;
        loop {
            WaitForSingleObject(ev.0, 100);
            if st.quit.load(SeqCst) || st.audio_gen.load(SeqCst) != gen || done() {
                let _ = client.Stop();
                return Ok(());
            }
            if is_mic && fault("mic") {
                let _ = client.Stop();
                return Err("missing".into());
            }
            while cap.GetNextPacketSize()? > 0 {
                let (mut p, mut n, mut f, mut qpc) = (std::ptr::null_mut(), 0, 0, 0u64);
                cap.GetBuffer(&mut p, &mut n, &mut f, None, Some(&mut qpc))?;
                let t = (f & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 == 0 && qpc > 0).then_some(qpc as i64);
                let r = if f & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || p.is_null() {
                    line.push(t, &vec![0.0; n as usize * 2])
                } else {
                    line.push(t, std::slice::from_raw_parts(p as *const f32, n as usize * 2))
                };
                cap.ReleaseBuffer(n)?;
                r?;
                last = now();
                if !heard {
                    heard = true;
                    set(health, true, "on");
                    if is_mic && st.mic_gone_since.swap(0, SeqCst) != 0 {
                        st.mic_back_at.store(now(), SeqCst)
                    }
                }
            }
            if now() - last > SEC / 2 {
                line.catch_up()?;
                // A live mic always sends data, even in a silent room. If it stops, reopen it.
                if is_mic && now() - last > 2 * SEC {
                    let _ = client.Stop();
                    return Err("stopped sending audio".into());
                }
                if !is_mic && !heard {
                    set(health, true, "on");
                }
            }
        }
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Done(mpsc::Sender<()>);
impl IActivateAudioInterfaceCompletionHandler_Impl for Done_Impl {
    fn ActivateCompleted(&self, _: windows::core::Ref<'_, IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        let _ = self.0.send(());
        Ok(())
    }
}
impl IAgileObject_Impl for Done_Impl {}

/// Sound of one program and everything it started, or of everything except that.
fn loopback(pid: u32, only: bool) -> Res<IAudioClient> {
    unsafe {
        let mut p = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: if only { PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE } else { PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE },
                },
            },
        };
        let blob = BLOB { cbSize: std::mem::size_of_val(&p) as u32, pBlobData: &mut p as *mut _ as *mut u8 };
        // The blob points at our stack, so this must never be dropped (that would try to free it).
        let pv = ManuallyDrop::new(PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 { vt: VT_BLOB, wReserved1: 0, wReserved2: 0, wReserved3: 0, Anonymous: PROPVARIANT_0_0_0 { blob } }),
            },
        });
        let (tx, rx) = mpsc::channel();
        let h: IActivateAudioInterfaceCompletionHandler = Done(tx).into();
        let op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&*pv), &h)?;
        rx.recv_timeout(Duration::from_secs(3)).map_err(|_| "timed out")?;
        let (mut hr, mut unk) = (windows::core::HRESULT(0), None);
        op.GetActivateResult(&mut hr, &mut unk)?;
        hr.ok()?;
        Ok(unk.ok_or("no client")?.cast()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes a click at sample 51200. Decoding it with ffmpeg puts it back at exactly 51200, so
    /// packets can be stamped with the time of the sound that went in, with no correction.
    #[test]
    #[ignore]
    fn aac_delay() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        }
        let mut e = Aac::new().unwrap();
        let mut out = vec![];
        for b in 0..100i64 {
            let mut pcm = vec![0.0f32; FRAME as usize * 2];
            if b == 50 {
                pcm[0] = 1.0;
                pcm[1] = 1.0;
            }
            for (d, t) in e.encode(&pcm, b * 1_000_000).unwrap() {
                if out.is_empty() {
                    println!("first packet stamped {t} after block {b}");
                }
                let n = d.len() + 7;
                out.extend([0xff, 0xf1, 0x4c, 0x80 | (n >> 11) as u8, (n >> 3) as u8, ((n & 7) << 5) as u8 | 0x1f, 0xfc]);
                out.extend(d);
            }
        }
        std::fs::write(std::env::var("SNAG_OUT").unwrap(), out).unwrap();
    }
}
