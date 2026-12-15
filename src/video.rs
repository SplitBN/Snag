//! Records a whole monitor. Any failure (game switching mode, driver reset, sleep, monitor
//! unplugged) ends the session, and the outer loop starts a new one. It never gives up.

use crate::devices::{find_monitor, Monitor};
use crate::encoder::{Encoder, Settings};
use crate::config::{Config, Device};
use crate::hub::Hub;
use crate::state::{set, Extra, Health, State};
use crate::util::{fault, now, Res, SEC};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::core::{factory, Interface};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::*;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

/// What one capture thread feeds: the main monitor, or one of the extra ones.
struct Target<'a> {
    st: &'a Arc<State>,
    extra: Option<&'a Arc<Extra>>,
}

impl Target<'_> {
    fn hub(&self) -> &Arc<Hub> { self.extra.map(|e| &e.hub).unwrap_or(&self.st.hub) }
    fn health(&self) -> &Mutex<Health> { self.extra.map(|e| &e.video).unwrap_or(&self.st.video) }
    fn frames(&self) -> &AtomicU64 { self.extra.map(|e| &e.frames).unwrap_or(&self.st.frames) }
    fn dropped(&self) -> &AtomicU64 { self.extra.map(|e| &e.dropped).unwrap_or(&self.st.dropped) }
    fn reopened(&self) -> &AtomicU64 { self.extra.map(|e| &e.reopened).unwrap_or(&self.st.reopened) }
    fn size(&self) -> &Mutex<(u32, u32)> { self.extra.map(|e| &e.size).unwrap_or(&self.st.size) }
    fn monitor(&self, cfg: &Config) -> Option<Device> {
        match self.extra { Some(e) => Some(e.dev.clone()), None => cfg.monitor.clone() }
    }
    fn gone(&self) -> bool {
        self.st.quit.load(SeqCst) || self.extra.map(|e| e.stop.load(SeqCst)).unwrap_or(false)
    }
    /// Extra monitors only keep a replay; recordings are of the main one.
    fn wanted(&self) -> bool {
        match self.extra { Some(_) => self.st.cfg().replay, None => wanted(self.st) }
    }
    /// Extra monitors get the same bits per pixel as the main one, so a smaller screen costs less.
    fn mbps(&self, cfg: &Config, out: (u32, u32)) -> u32 {
        let main = *self.st.size.lock().unwrap();
        if self.extra.is_none() || main.0 == 0 { return cfg.mbps }
        let k = (out.0 as f64 * out.1 as f64) / (main.0 as f64 * main.1 as f64);
        ((cfg.mbps as f64 * k).round() as u32).clamp(2, cfg.mbps)
    }
}

pub fn run(st: Arc<State>) {
    run_for(Target { st: &st, extra: None })
}

/// Keeps one capture thread going for each extra monitor in the settings.
pub fn extras(st: Arc<State>) {
    while !st.quit.load(SeqCst) {
        let cfg = st.cfg();
        let mut list = st.extras.lock().unwrap_or_else(|e| e.into_inner());
        list.retain(|e| {
            let keep = cfg.screens.iter().any(|s| s.monitor.id == e.dev.id);
            if !keep { e.stop.store(true, SeqCst) }
            keep
        });
        let mut changed = false;
        for s in &cfg.screens {
            if !list.iter().any(|e| e.dev.id == s.monitor.id) {
                let e = Arc::new(Extra::new(s.monitor.clone(), cfg.clip_secs));
                let (st2, e2) = (st.clone(), e.clone());
                let _ = std::thread::Builder::new().name("screen+".into()).spawn(move || run_for(Target { st: &st2, extra: Some(&e2) }));
                list.push(e);
                changed = true;
            }
        }
        // Same order as the settings, so key N saves monitor N.
        if changed { list.sort_by_key(|e| cfg.screens.iter().position(|s| s.monitor.id == e.dev.id)) }
        for e in list.iter() { e.hub.set_keep(cfg.clip_secs) }
        drop(list);
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn run_for(t: Target) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    let mut fails = 0u32;
    while !t.gone() {
        if !t.wanted() {
            set(t.health(), true, "off");
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        let began = now();
        match session(&t) {
            Ok(why) => {
                crate::logf!("capture ended{}: {why}", t.extra.map(|e| format!(" on {}", e.dev.name)).unwrap_or_default());
                fails = 0
            }
            Err(e) => {
                if now() - began > 10 * SEC {
                    fails = 0
                }
                fails += 1;
                let e = e.to_string();
                let friendly = if e.contains("monitor") || e.contains("encoder") { &e } else { "reconnecting to the screen" };
                if set(t.health(), false, friendly) || fails % 60 == 0 {
                    crate::logf!("capture failed (try {fails}): {e}")
                }
                std::thread::sleep(Duration::from_millis((fails as u64 * 100).min(1500)));
            }
        }
    }
}

fn wanted(st: &State) -> bool {
    st.cfg().replay || st.recording_since.load(SeqCst) != 0
}

struct Timer(HANDLE);

impl Timer {
    fn new() -> Res<Self> {
        unsafe { Ok(Self(CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0)?)) }
    }
    fn until(&self, t: i64) {
        let due = now() - t;
        if due >= 0 {
            return;
        }
        unsafe {
            if SetWaitableTimer(self.0, &due, 0, None, None, false).is_ok() {
                WaitForSingleObject(self.0, 1000);
            }
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn device_for(m: &Monitor) -> Res<(ID3D11Device, ID3D11DeviceContext)> {
    unsafe {
        let f: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut pick = None;
        let mut i = 0;
        while let Ok(a) = f.EnumAdapters1(i) {
            i += 1;
            let mut j = 0;
            while let Ok(o) = a.EnumOutputs(j) {
                j += 1;
                if o.GetDesc()?.Monitor.0 as isize == m.handle {
                    pick = Some(a.clone())
                }
            }
        }
        let adapter: IDXGIAdapter = pick.ok_or("monitor not found on any graphics card")?.cast()?;
        let (mut d, mut c) = (None, None);
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut d),
            None,
            Some(&mut c),
        )?;
        let (d, c) = (d.unwrap(), c.unwrap());
        let _ = d.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
        // Our work per frame is tiny, so let it go ahead of a game that has the GPU maxed out.
        let _ = d.cast::<IDXGIDevice>()?.SetGPUThreadPriority(7);
        Ok((d, c))
    }
}

/// Converts captured frames to the encoder's format on the GPU, scaling and letterboxing if needed.
struct Converter {
    dev: ID3D11Device,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext1,
    out: (u32, u32),
    input: (u32, u32),
    proc: Option<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)>,
    ring: Vec<(ID3D11Texture2D, Option<ID3D11VideoProcessorOutputView>)>,
    at: usize,
}

impl Converter {
    fn new(dev: &ID3D11Device, ctx: &ID3D11DeviceContext, out: (u32, u32)) -> Res<Self> {
        let mut ring = vec![];
        for _ in 0..10 {
            let d = D3D11_TEXTURE2D_DESC {
                Width: out.0,
                Height: out.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
                ..Default::default()
            };
            let mut t = None;
            unsafe { dev.CreateTexture2D(&d, None, Some(&mut t))? };
            ring.push((t.unwrap(), None));
        }
        Ok(Self { dev: dev.clone(), vdev: dev.cast()?, vctx: ctx.cast()?, out, input: (0, 0), proc: None, ring, at: 0 })
    }

    unsafe fn prepare(&mut self, size: (u32, u32)) -> Res<()> {
        let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
        let d = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: size.0,
            InputHeight: size.1,
            OutputFrameRate: rate,
            OutputWidth: self.out.0,
            OutputHeight: self.out.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let e = self.vdev.CreateVideoProcessorEnumerator(&d)?;
        let p = self.vdev.CreateVideoProcessor(&e, 0)?;
        let v = &self.vctx;
        v.VideoProcessorSetStreamAutoProcessingMode(&p, 0, false);
        v.VideoProcessorSetStreamFrameFormat(&p, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        v.VideoProcessorSetStreamColorSpace1(&p, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
        v.VideoProcessorSetOutputColorSpace1(&p, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
        let k = (self.out.0 as f64 / size.0 as f64).min(self.out.1 as f64 / size.1 as f64);
        let (w, h) = ((size.0 as f64 * k).round() as i32, (size.1 as f64 * k).round() as i32);
        let (x, y) = ((self.out.0 as i32 - w) / 2, (self.out.1 as i32 - h) / 2);
        let src = RECT { left: 0, top: 0, right: size.0 as i32, bottom: size.1 as i32 };
        let dst = RECT { left: x, top: y, right: x + w, bottom: y + h };
        v.VideoProcessorSetStreamSourceRect(&p, 0, true, Some(&src));
        v.VideoProcessorSetStreamDestRect(&p, 0, true, Some(&dst));
        let black = D3D11_VIDEO_COLOR { Anonymous: D3D11_VIDEO_COLOR_0 { YCbCr: D3D11_VIDEO_COLOR_YCbCrA { Y: 16.0 / 255.0, Cb: 0.5, Cr: 0.5, A: 1.0 } } };
        v.VideoProcessorSetOutputBackgroundColor(&p, true, &black);
        for (_, view) in self.ring.iter_mut() {
            *view = None
        }
        self.input = size;
        self.proc = Some((e, p));
        Ok(())
    }

    fn convert(&mut self, src: &ID3D11Texture2D, size: (u32, u32)) -> Res<ID3D11Texture2D> {
        unsafe {
            if self.input != size || self.proc.is_none() {
                self.prepare(size)?
            }
            let (e, p) = self.proc.as_ref().unwrap();
            self.at = (self.at + 1) % self.ring.len();
            let slot = &mut self.ring[self.at];
            if slot.1.is_none() {
                let d = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC { ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D, ..Default::default() };
                self.vdev.CreateVideoProcessorOutputView(&slot.0, e, &d, Some(&mut slot.1))?;
            }
            let d = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC { FourCC: 0, ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D, ..Default::default() };
            let mut view = None;
            self.vdev.CreateVideoProcessorInputView(src, e, &d, Some(&mut view))?;
            let mut s = [D3D11_VIDEO_PROCESSOR_STREAM { Enable: true.into(), pInputSurface: ManuallyDrop::new(view), ..Default::default() }];
            let r = self.vctx.VideoProcessorBlt(p, slot.1.as_ref().unwrap(), 0, &s);
            ManuallyDrop::drop(&mut s[0].pInputSurface);
            r?;
            self.dev.GetDeviceRemovedReason()?;
            Ok(slot.0.clone())
        }
    }
}

const PIXELS: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

struct Capture {
    item: GraphicsCaptureItem,
    token: i64,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    closed: Arc<AtomicBool>,
    size: SizeInt32,
}

impl Capture {
    fn open(rt: &IDirect3DDevice, m: &Monitor) -> Res<Self> {
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(HMONITOR(m.handle as _))? };
        let size = item.Size()?;
        let closed = Arc::new(AtomicBool::new(false));
        let c2 = closed.clone();
        let token = item.Closed(&TypedEventHandler::new(move |_, _| {
            c2.store(true, SeqCst);
            Ok(())
        }))?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(rt, PIXELS, 3, size)?;
        let cap = Self { session: pool.CreateCaptureSession(&item)?, item, token, pool, closed, size };
        let _ = cap.session.SetIsBorderRequired(false);
        let _ = cap.session.SetIsCursorCaptureEnabled(true);
        let _ = cap.session.SetMinUpdateInterval(TimeSpan { Duration: 10_000 });
        cap.session.StartCapture()?;
        Ok(cap)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.item.RemoveClosed(self.token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

fn session(tg: &Target) -> Res<&'static str> {
    let st = tg.st;
    let cfg = st.cfg();
    let want = tg.monitor(&cfg);
    let gen = st.video_gen.load(SeqCst);
    if fault("screen") {
        return Err("lost the screen (test)".into());
    }
    let m = find_monitor(&want).ok_or_else(|| match &want {
        Some(d) => format!("monitor {} isn't connected", d.name),
        None => "no monitor connected".to_string(),
    })?;
    let (dev, ctx) = device_for(&m)?;
    let rt: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dev.cast::<IDXGIDevice>()?)? }.cast()?;
    let mut cap = Capture::open(&rt, &m)?;
    let native = (cap.size.Width.max(2) as u32, cap.size.Height.max(2) as u32);
    let h = if cfg.height == 0 { native.1 } else { cfg.height.min(native.1) };
    let out = (((native.0 as u64 * h as u64 / native.1 as u64) as u32) & !1, h & !1);

    let mut conv = Converter::new(&dev, &ctx, out)?;
    let s2 = st.clone();
    let main = tg.extra.is_none();
    let on_split = move || {
        if main { s2.notify(crate::state::Kind::Info, "Recording stopped", "Video settings changed. What you had is saved.") }
    };
    let mbps = tg.mbps(&cfg, out);
    let enc = Encoder::new(&dev, &Settings { w: out.0, h: out.1, fps: cfg.fps, mbps }, tg.hub().clone(), Arc::new(on_split))?;
    *tg.size().lock().unwrap() = out;
    crate::logf!("capturing {} at {}x{}, {} fps, {} Mbps", m.dev.name, out.0, out.1, cfg.fps, mbps);

    let timer = Timer::new()?;
    let step = SEC / cfg.fps as i64;
    let start = now();
    let mut n: i64 = 0;
    let mut cur: Option<ID3D11Texture2D> = None;
    let mut check = start + SEC;
    let base = tg.frames().load(Relaxed);
    // A still screen and a capture that quietly died look the same: no new frames. Reopening tells
    // them apart, because a live one always delivers the current picture straight away.
    let mut fresh = now();
    let mut patience = 3 * SEC;
    let mut reopened = 0i64;
    loop {
        n += 1;
        let mut due = start + n * SEC / cfg.fps as i64;
        let t = now();
        if t > due + step {
            let skip = (t - due) / step;
            n += skip;
            tg.dropped().fetch_add(skip as u64, Relaxed);
            due = start + n * SEC / cfg.fps as i64;
        }
        timer.until(due);

        if st.quit.load(SeqCst) {
            return Ok("quitting");
        }
        if tg.gone() {
            tg.hub().clear();
            return Ok("monitor taken off the list");
        }
        if st.video_gen.load(SeqCst) != gen {
            return Ok("starting over");
        }
        if fault("screen") {
            return Err("lost the screen (test)".into());
        }
        if cap.closed.load(SeqCst) {
            return Ok("the screen went away");
        }
        if enc.shared.failed.load(SeqCst) {
            return Err("encoder stopped".into());
        }
        if t > check {
            check = t + SEC;
            if find_monitor(&want).map(|x| x.handle) != Some(m.handle) {
                return Ok("monitor changed");
            }
            if !tg.wanted() {
                tg.hub().clear();
                return Ok("replay turned off");
            }
        }

        if reopened != 0 && now() - reopened > 2 * SEC {
            return Err("the screen stopped sending pictures".into());
        }
        if reopened == 0 && now() - fresh > patience {
            cap = Capture::open(&rt, &m)?;
            reopened = now();
            tg.reopened().fetch_add(1, Relaxed);
        }

        // Newest frame wins. If nothing on screen changed, the last one is sent again for free.
        let mut newest = None;
        while let Ok(f) = cap.pool.TryGetNextFrame() {
            // Dead until told otherwise (test): throw away what arrives.
            if !fault("frozen") {
                newest = Some(f)
            }
        }
        if let Some(f) = newest {
            // Nothing moving: check again less and less often, up to every 20 s.
            patience = if reopened != 0 { (patience * 2).min(20 * SEC) } else { 3 * SEC };
            fresh = now();
            reopened = 0;
            let cs = f.ContentSize()?;
            if cs.Width != cap.size.Width || cs.Height != cap.size.Height {
                crate::logf!("screen is now {}x{}", cs.Width, cs.Height);
                cap.size = SizeInt32 { Width: cs.Width.max(1), Height: cs.Height.max(1) };
                let _ = f.Close();
                cap.pool.Recreate(&rt, PIXELS, 3, cap.size)?;
            } else {
                let tex: ID3D11Texture2D = unsafe { f.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()? };
                cur = Some(conv.convert(&tex, (cs.Width as u32, cs.Height as u32))?);
                let _ = f.Close();
            }
        }
        if let Some(tex) = &cur {
            if enc.submit(tex, due, step)? {
                set(tg.health(), true, "on");
            } else {
                tg.dropped().fetch_add(1, Relaxed);
            }
            tg.frames().store(base + enc.shared.frames.load(Relaxed), Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs one raw BGRA picture (SNAG_TEST_IN, W x H) through the converter and writes the NV12 result to SNAG_TEST_OUT.
    #[test]
    #[ignore]
    fn convert_file() {
        let env = |k: &str| std::env::var(k).unwrap();
        let (w, h): (u32, u32) = (env("SNAG_TEST_W").parse().unwrap(), env("SNAG_TEST_H").parse().unwrap());
        let raw = std::fs::read(env("SNAG_TEST_IN")).unwrap();
        unsafe {
            let (mut d, mut c) = (None, None);
            D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1]), D3D11_SDK_VERSION, Some(&mut d), None, Some(&mut c)).unwrap();
            let (d, c) = (d.unwrap(), c.unwrap());
            let mut desc = D3D11_TEXTURE2D_DESC {
                Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32, ..Default::default()
            };
            let mut src = None;
            d.CreateTexture2D(&desc, None, Some(&mut src)).unwrap();
            let src = src.unwrap();
            c.UpdateSubresource(&src, 0, None, raw.as_ptr() as _, w * 4, 0);
            let mut conv = Converter::new(&d, &c, (w, h)).unwrap();
            let out = conv.convert(&src, (w, h)).unwrap();
            desc.Format = DXGI_FORMAT_NV12;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut st = None;
            d.CreateTexture2D(&desc, None, Some(&mut st)).unwrap();
            let st = st.unwrap();
            c.CopyResource(&st, &out);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            c.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
            let mut res = vec![];
            for row in 0..(h * 3 / 2) as usize {
                res.extend_from_slice(std::slice::from_raw_parts((m.pData as *const u8).add(row * m.RowPitch as usize), w as usize));
            }
            c.Unmap(&st, 0);
            std::fs::write(env("SNAG_TEST_OUT"), res).unwrap();
        }
    }
}
