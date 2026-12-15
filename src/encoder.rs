//! Hardware H.264 through Media Foundation (NVENC on NVIDIA cards). Frames stay on the GPU.

use crate::hub::{Hub, Packet, VideoFormat, VIDEO};
use crate::util::Res;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering::*};
use std::sync::Arc;
use windows::core::{Interface, GUID};
use windows::Win32::Foundation::{VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{VARIANT, VT_BOOL};

struct Agile<T>(T);
unsafe impl<T> Send for Agile<T> {}

#[derive(Default)]
pub struct Shared {
    credits: AtomicI32,
    pub failed: AtomicBool,
    pub frames: AtomicU64,
}

pub struct Encoder {
    mft: IMFTransform,
    pub shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    _manager: IMFDXGIDeviceManager,
}

pub struct Settings { pub w: u32, pub h: u32, pub fps: u32, pub mbps: u32 }

fn pack(a: u32, b: u32) -> u64 { (a as u64) << 32 | b as u64 }

fn bool_variant(v: bool) -> VARIANT {
    let mut x = VARIANT::default();
    unsafe {
        (*x.Anonymous.Anonymous).vt = VT_BOOL;
        (*x.Anonymous.Anonymous).Anonymous.boolVal = if v { VARIANT_TRUE } else { VARIANT_FALSE };
    }
    x
}

impl Encoder {
    pub fn new(device: &ID3D11Device, s: &Settings, hub: Arc<Hub>, on_restart: Arc<dyn Fn() + Send + Sync>) -> Res<Self> {
        unsafe {
            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or("no device manager")?;
            manager.ResetDevice(device, token)?;

            let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
            let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
            let (mut list, mut n) = (std::ptr::null_mut(), 0);
            MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input), Some(&output), &mut list, &mut n)?;
            let found: Vec<IMFActivate> = std::slice::from_raw_parts_mut(list, n as usize).iter_mut().filter_map(|a| a.take()).collect();
            CoTaskMemFree(Some(list as _));
            if found.is_empty() { return Err("this PC has no hardware H.264 encoder".into()) }

            // With several GPUs only the encoder belonging to the capturing GPU will accept the device.
            let mut last: Option<windows::core::Error> = None;
            for act in found {
                match Self::setup(&act, &manager, s) {
                    Ok(mft) => {
                        let shared = Arc::new(Shared::default());
                        let gen: IMFMediaEventGenerator = mft.cast()?;
                        let job = Agile((mft.clone(), gen));
                        let (sh, size) = (shared.clone(), (s.w, s.h));
                        let thread = std::thread::Builder::new().name("encoder".into()).spawn(move || {
                            let job = job;
                            let Agile((mft, gen)) = job;
                            if let Err(e) = pump(&mft, &gen, &sh, &hub, size, &*on_restart) {
                                if e.code() != MF_E_SHUTDOWN { crate::logf!("encoder stopped: {e}") }
                            }
                            sh.failed.store(true, SeqCst);
                        })?;
                        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
                        return Ok(Self { mft, shared, thread: Some(thread), _manager: manager });
                    }
                    Err(e) => last = Some(e),
                }
            }
            Err(last.unwrap().into())
        }
    }

    unsafe fn setup(act: &IMFActivate, manager: &IMFDXGIDeviceManager, s: &Settings) -> windows::core::Result<IMFTransform> {
        let mft: IMFTransform = act.ActivateObject()?;
        mft.GetAttributes()?.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
        mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;

        let codec: ICodecAPI = mft.cast()?;
        let set = |what: &GUID, v: VARIANT, name: &str| {
            if let Err(e) = codec.SetValue(what, &v) { crate::logf!("encoder ignored {name}: {e}") }
        };
        let bps = s.mbps * 1_000_000;
        set(&CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32), "rate mode");
        set(&CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(bps), "bitrate");
        // Some encoders never make B-frames and reject the question, which is just as good. Logged anyway,
        // because clips from an encoder that rejects it and then makes them anyway would play out of order.
        set(&CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32), "no B-frames");
        set(&CODECAPI_AVEncMPVGOPSize, VARIANT::from(s.fps), "keyframe interval");
        // Low latency mode is for streaming and gives a softer picture at the same size (measured with the
        // encode_file test on 1440p Rocket League footage: SSIM 16.16 dB on, 16.70 dB off, same speed).
        // Nothing here needs a frame out the instant it went in.
        set(&CODECAPI_AVLowLatencyMode, bool_variant(false), "low latency");

        let common = |t: &IMFMediaType| -> windows::core::Result<()> {
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetUINT64(&MF_MT_FRAME_SIZE, pack(s.w, s.h))?;
            t.SetUINT64(&MF_MT_FRAME_RATE, pack(s.fps, 1))?;
            t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)
        };
        let out = MFCreateMediaType()?;
        common(&out)?;
        out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, bps)?;
        out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
        mft.SetOutputType(0, &out, 0)?;
        let inp = MFCreateMediaType()?;
        common(&inp)?;
        inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        mft.SetInputType(0, &inp, 0)?;
        Ok(mft)
    }

    /// Hand a frame to the encoder. Ok(false) = encoder is busy and the frame was dropped.
    /// The encoder sometimes asks for its next frame a moment late, so wait up to half a frame for it.
    pub fn submit(&self, tex: &ID3D11Texture2D, pts: i64, dur: i64) -> Res<bool> {
        let until = std::time::Instant::now() + std::time::Duration::from_nanos(dur as u64 * 50);
        while self.shared.credits.load(SeqCst) <= 0 {
            if self.shared.failed.load(SeqCst) || std::time::Instant::now() >= until { break }
            std::thread::sleep(std::time::Duration::from_micros(500));
        }
        if self.shared.failed.load(SeqCst) { return Err("encoder failed".into()) }
        if self.shared.credits.load(SeqCst) <= 0 { return Ok(false) }
        unsafe {
            let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false)?;
            let b2: IMF2DBuffer = buf.cast()?;
            buf.SetCurrentLength(b2.GetContiguousLength()?)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&buf)?;
            s.SetSampleTime(pts)?;
            s.SetSampleDuration(dur)?;
            self.mft.ProcessInput(0, &s, 0)?;
        }
        self.shared.credits.fetch_sub(1, SeqCst);
        Ok(true)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(s) = self.mft.cast::<IMFShutdown>() { let _ = s.Shutdown(); }
        }
        if let Some(t) = self.thread.take() { let _ = t.join(); }
    }
}

unsafe fn pump(mft: &IMFTransform, gen: &IMFMediaEventGenerator, sh: &Shared, hub: &Hub, size: (u32, u32), on_restart: &dyn Fn()) -> windows::core::Result<()> {
    let mut have_fmt = false;
    loop {
        let ev = gen.GetEvent(MF_EVENT_FLAG_NONE)?;
        ev.GetStatus()?.ok()?;
        match MF_EVENT_TYPE(ev.GetType()? as i32) {
            t if t == METransformNeedInput => { sh.credits.fetch_add(1, SeqCst); }
            t if t == METransformHaveOutput => {
                let mut out = [MFT_OUTPUT_DATA_BUFFER::default()];
                let mut status = 0;
                let r = mft.ProcessOutput(0, &mut out, &mut status);
                let sample = ManuallyDrop::take(&mut out[0].pSample);
                ManuallyDrop::drop(&mut out[0].pEvents);
                if let Err(e) = r {
                    if e.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                        mft.SetOutputType(0, &mft.GetOutputAvailableType(0, 0)?, 0)?;
                        continue;
                    }
                    return Err(e);
                }
                let Some(sample) = sample else { continue };
                let buf = sample.ConvertToContiguousBuffer()?;
                let (mut p, mut len) = (std::ptr::null_mut(), 0);
                buf.Lock(&mut p, None, Some(&mut len))?;
                let u = split(std::slice::from_raw_parts(p, len as usize));
                let _ = buf.Unlock();
                if let (Some(sps), Some(pps)) = (u.sps, u.pps) {
                    let changed = hub.set_format(VideoFormat { w: size.0, h: size.1, sps, pps });
                    have_fmt = true;
                    if changed { on_restart() }
                }
                if have_fmt && !u.data.is_empty() {
                    hub.push(VIDEO, Packet { data: u.data.into(), pts: sample.GetSampleTime()?, key: u.key, level: Default::default() });
                    sh.frames.fetch_add(1, SeqCst);
                }
            }
            _ => {}
        }
    }
}

struct Unit { data: Vec<u8>, key: bool, sps: Option<Vec<u8>>, pps: Option<Vec<u8>> }

/// Start-code separated stream -> length-prefixed, with the parameter sets pulled out.
fn split(b: &[u8]) -> Unit {
    let mut u = Unit { data: Vec::with_capacity(b.len() + 16), key: false, sps: None, pps: None };
    let mut starts = vec![];
    let mut i = 0;
    while i + 3 <= b.len() {
        if b[i + 2] > 1 { i += 3 }
        else if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 { starts.push(i + 3); i += 3 }
        else { i += 1 }
    }
    for (n, s) in starts.iter().enumerate() {
        let mut e = starts.get(n + 1).map(|x| x - 3).unwrap_or(b.len());
        while e > *s && b[e - 1] == 0 { e -= 1 }
        let nal = &b[*s..e];
        if nal.is_empty() { continue }
        match nal[0] & 0x1f {
            7 => u.sps = Some(nal.to_vec()),
            8 => u.pps = Some(nal.to_vec()),
            9 => {}
            t => {
                if t == 5 { u.key = true }
                u.data.extend((nal.len() as u32).to_be_bytes());
                u.data.extend_from_slice(nal);
            }
        }
    }
    u
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::*;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::*;

    /// Encodes raw NV12 frames (SNAG_TEST_IN, SNAG_TEST_W x SNAG_TEST_H, 60 fps, SNAG_TEST_MBPS or 45)
    /// and writes an Annex B stream to SNAG_TEST_OUT, for comparing picture quality against the input.
    #[test]
    #[ignore]
    fn encode_file() {
        let env = |k: &str| std::env::var(k).unwrap();
        let (w, h): (u32, u32) = (env("SNAG_TEST_W").parse().unwrap(), env("SNAG_TEST_H").parse().unwrap());
        let raw = std::fs::read(env("SNAG_TEST_IN")).unwrap();
        let size = (w * h * 3 / 2) as usize;
        unsafe {
            windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED).ok().unwrap();
            MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
            let (mut d, mut c) = (None, None);
            D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1]), D3D11_SDK_VERSION, Some(&mut d), None, Some(&mut c)).unwrap();
            let (d, c) = (d.unwrap(), c.unwrap());
            let _ = d.cast::<windows::Win32::Graphics::Direct3D11::ID3D11Multithread>().unwrap().SetMultithreadProtected(true);
            let hub = Arc::new(Hub::default());
            hub.set_keep(3600);
            let enc = Encoder::new(&d, &Settings { w, h, fps: 60, mbps: std::env::var("SNAG_TEST_MBPS").map(|v| v.parse().unwrap()).unwrap_or(45) }, hub.clone(), Arc::new(|| {})).unwrap();
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32, ..Default::default()
            };
            let ring: Vec<ID3D11Texture2D> = (0..10).map(|_| { let mut t = None; d.CreateTexture2D(&desc, None, Some(&mut t)).unwrap(); t.unwrap() }).collect();
            let t0 = crate::util::now();
            let frames = raw.len() / size;
            for n in 0..frames {
                let tex = &ring[n % ring.len()];
                c.UpdateSubresource(tex, 0, None, raw[n * size..].as_ptr() as _, w, 0);
                let pts = t0 + n as i64 * crate::util::SEC / 60;
                while !enc.submit(tex, pts, crate::util::SEC / 60).unwrap() { std::thread::sleep(std::time::Duration::from_millis(1)) }
            }
            for _ in 0..200 {
                if enc.shared.frames.load(SeqCst) as usize >= frames { break }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            drop(enc);
            let s = hub.snapshot_with(&hub, 0, i64::MAX).unwrap();
            let mut out = vec![];
            for p in &s.q[VIDEO] {
                if p.key { for ps in [&s.fmt.sps, &s.fmt.pps] { out.extend([0, 0, 0, 1]); out.extend_from_slice(ps) } }
                let mut i = 0;
                while i + 4 <= p.data.len() {
                    let n = u32::from_be_bytes(p.data[i..i + 4].try_into().unwrap()) as usize;
                    out.extend([0, 0, 0, 1]);
                    out.extend_from_slice(&p.data[i + 4..i + 4 + n]);
                    i += 4 + n;
                }
            }
            println!("{} of {} frames, {} bytes", s.q[VIDEO].len(), frames, out.len());
            std::fs::write(env("SNAG_TEST_OUT"), out).unwrap();
        }
    }
}
