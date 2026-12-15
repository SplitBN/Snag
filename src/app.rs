//! The background half: tray icon, hotkeys, popups, and keeping an eye on the recorder.

use crate::config::{Config, Key};
use crate::devices::find_monitor;
use crate::state::{Kind, State};
use crate::util::{instance, now, wide, SEC};
use crate::{audio, games, icon, ipc, save, video};
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering::*};
use std::sync::{Arc, Mutex, OnceLock};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Input::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const TRAY: u32 = WM_APP + 1;
const REBIND: u32 = WM_APP + 2;
const NOTICE: u32 = WM_APP + 3;
const TICK: usize = 1;
const HIDE: usize = 2;

static ST: OnceLock<Arc<State>> = OnceLock::new();
static MAIN: AtomicIsize = AtomicIsize::new(0);
static TOAST: AtomicIsize = AtomicIsize::new(0);
static TASKBAR: AtomicU32 = AtomicU32::new(0);
static SHOWN: Mutex<Option<(String, String, Kind, f32)>> = Mutex::new(None);

fn st() -> &'static Arc<State> {
    ST.get().unwrap()
}

pub fn run(cfg: Config) {
    let state = Arc::new(State::new(cfg));
    let _ = ST.set(state.clone());
    crate::logf!("started, version {}", env!("CARGO_PKG_VERSION"));
    set_autostart(state.cfg().autostart);
    save::recover(&state);
    audio::start(&state);
    let s = state.clone();
    std::thread::Builder::new().name("screen".into()).spawn(move || video::run(s)).unwrap();
    let s = state.clone();
    std::thread::Builder::new().name("screens".into()).spawn(move || video::extras(s)).unwrap();
    let s = state.clone();
    std::thread::Builder::new().name("ipc".into()).spawn(move || ipc::serve(s)).unwrap();

    unsafe {
        let inst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        let cls = WNDCLASSW { lpfnWndProc: Some(main_proc), hInstance: inst, lpszClassName: w!("SnagMain"), ..Default::default() };
        RegisterClassW(&cls);
        let cls = WNDCLASSW { lpfnWndProc: Some(toast_proc), hInstance: inst, lpszClassName: w!("SnagToast"), ..Default::default() };
        RegisterClassW(&cls);
        TASKBAR.store(RegisterWindowMessageW(w!("TaskbarCreated")), SeqCst);
        let main = CreateWindowExW(WINDOW_EX_STYLE(0), w!("SnagMain"), w!("SnagBackground"), WS_OVERLAPPED, 0, 0, 0, 0, None, None, Some(inst), None).unwrap();
        MAIN.store(main.0 as isize, SeqCst);
        let ex = WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_LAYERED;
        let toast = CreateWindowExW(ex, w!("SnagToast"), w!(""), WS_POPUP, 0, 0, 10, 10, None, None, Some(inst), None).unwrap();
        TOAST.store(toast.0 as isize, SeqCst);
        let _ = SetLayeredWindowAttributes(toast, COLORREF(0), 245, LWA_ALPHA);
        // Our own popups shouldn't end up in the clips.
        if !crate::util::fault("hide") {
            let _ = SetWindowDisplayAffinity(toast, WDA_EXCLUDEFROMCAPTURE);
        }
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(toast, DWMWA_WINDOW_CORNER_PREFERENCE, &corner as *const _ as _, 4);

        tray(NIM_ADD);
        bind(main);
        SetTimer(Some(main), TICK, 500, None);
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
        tray(NIM_DELETE);
    }
    // Give a running recording a moment to finish its file.
    state.hub.detach();
    for _ in 0..600 {
        if state.recording_since.load(SeqCst) == 0 && !state.saving.load(SeqCst) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    state.quit.store(true, SeqCst);
    std::thread::sleep(std::time::Duration::from_millis(150));
    crate::logf!("stopped");
}

pub fn quit() {
    unsafe {
        let _ = PostMessageW(Some(HWND(MAIN.load(SeqCst) as _)), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

/// Switch to new settings, restarting only the parts that changed.
pub fn apply(st: &State, new: Config) -> std::io::Result<()> {
    let new = new.sane();
    let old = st.cfg();
    new.save()?;
    st.put_cfg(new.clone());
    st.hub.set_keep(new.clip_secs);
    if (&old.monitor, old.height, old.fps, old.mbps) != (&new.monitor, new.height, new.fps, new.mbps) {
        st.video_gen.fetch_add(1, SeqCst);
    }
    if old.mic != new.mic {
        st.mic_gone_since.store(0, SeqCst);
        st.mic_back_at.store(0, SeqCst);
        st.audio_gen.fetch_add(1, SeqCst);
    }
    if old.autostart != new.autostart {
        set_autostart(new.autostart)
    }
    if old.folders != new.folders {
        games::forget()
    }
    unsafe {
        let _ = PostMessageW(Some(HWND(MAIN.load(SeqCst) as _)), REBIND, WPARAM(0), LPARAM(0));
    }
    Ok(())
}

pub fn set_autostart(on: bool) {
    if std::env::var_os("SNAG_HOME").is_some() {
        return;
    }
    unsafe {
        let mut k = HKEY::default();
        if RegCreateKeyW(HKEY_CURRENT_USER, w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run"), &mut k).is_err() {
            return;
        }
        if on {
            let cmd = wide(&format!("\"{}\" --background", std::env::current_exe().unwrap_or_default().display()));
            let bytes = std::slice::from_raw_parts(cmd.as_ptr() as *const u8, cmd.len() * 2);
            let _ = RegSetValueExW(k, w!("Snag"), None, REG_SZ, Some(bytes));
        } else {
            let _ = RegDeleteValueW(k, w!("Snag"));
        }
        let _ = RegCloseKey(k);
    }
}

// ---- hotkeys ------------------------------------------------------------------------------

/// Two routes for every key. RegisterHotKey works even over apps running as admin, but fails if
/// another program took the combination first. Raw input can't be taken by anyone. Whichever
/// arrives first wins and the other is ignored.
/// Hotkey ids: 1 clip, 2 record, SCREEN_KEYS + n clip of extra monitor n.
const SCREEN_KEYS: i32 = 10;

fn keys(c: &Config) -> Vec<(i32, Key, String)> {
    let mut v = vec![(1, c.clip_key.clone(), "Clip".to_string()), (2, c.record_key.clone(), "Record".to_string())];
    for (n, s) in c.screens.iter().enumerate() {
        v.push((SCREEN_KEYS + n as i32, s.key.clone(), format!("{} clip", s.monitor.name)));
    }
    v
}

unsafe fn bind(h: HWND) {
    let c = st().cfg();
    let mut taken = vec![];
    for n in 0..crate::config::MAX_SCREENS as i32 {
        let _ = UnregisterHotKey(Some(h), SCREEN_KEYS + n);
    }
    for (id, k, what) in keys(&c) {
        let _ = UnregisterHotKey(Some(h), id);
        // A bare key would be swallowed from every other program, so those go through raw input only.
        if k.vk == 0 || !(k.ctrl || k.alt || k.shift) {
            continue;
        }
        let mut m = MOD_NOREPEAT;
        if k.ctrl { m |= MOD_CONTROL }
        if k.alt { m |= MOD_ALT }
        if k.shift { m |= MOD_SHIFT }
        if RegisterHotKey(Some(h), id, m, k.vk as u32).is_err() {
            taken.push(what)
        }
    }
    *st().hotkey_note.lock().unwrap() = if taken.is_empty() {
        String::new()
    } else {
        format!("{} key is also used by another app. It still works here, but that app will react too.", taken.join(" and "))
    };
    let dev = RAWINPUTDEVICE { usUsagePage: 1, usUsage: 6, dwFlags: RIDEV_INPUTSINK, hwndTarget: h };
    if let Err(e) = RegisterRawInputDevices(&[dev], std::mem::size_of::<RAWINPUTDEVICE>() as u32) {
        crate::logf!("raw input: {e}")
    }
}

unsafe fn raw_key(l: LPARAM) {
    static HELD: Mutex<Vec<u16>> = Mutex::new(vec![]);
    let mut r = RAWINPUT::default();
    let mut n = std::mem::size_of::<RAWINPUT>() as u32;
    if GetRawInputData(HRAWINPUT(l.0 as _), RID_INPUT, Some(&mut r as *mut _ as _), &mut n, std::mem::size_of::<RAWINPUTHEADER>() as u32) == u32::MAX || r.header.dwType != RIM_TYPEKEYBOARD.0 {
        return;
    }
    let vk = r.data.keyboard.VKey;
    let up = r.data.keyboard.Flags as u32 & RI_KEY_BREAK != 0;
    if learn(vk, up) {
        return;
    }
    let c = st().cfg();
    for (id, k, _) in keys(&c) {
        let k = &k;
        if vk != k.vk || vk == 0 {
            continue;
        }
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        if up {
            held.retain(|v| *v != vk)
        } else if matches(k) && !held.contains(&vk) {
            held.push(vk);
            drop(held);
            fire(id)
        }
    }
}

pub enum Learn {
    Idle,
    Waiting,
    Got(Option<Key>),
}
pub static LEARN: Mutex<Learn> = Mutex::new(Learn::Idle);

/// While the window is asking for a new key, take the next one pressed. Going through raw input
/// means combinations another program has claimed (like NVIDIA's Alt+F10) can still be chosen.
fn learn(vk: u16, up: bool) -> bool {
    let mut l = LEARN.lock().unwrap_or_else(|e| e.into_inner());
    if !matches!(*l, Learn::Waiting) {
        return false;
    }
    let modifier = matches!(vk, 0x10..=0x12 | 0x5b | 0x5c | 0xa0..=0xa5 | 0 | 0xff);
    if !up && !modifier {
        let down = |v: VIRTUAL_KEY| unsafe { GetAsyncKeyState(v.0 as i32) } < 0;
        let k = Key { ctrl: down(VK_CONTROL), alt: down(VK_MENU), shift: down(VK_SHIFT), vk };
        *l = Learn::Got((vk != VK_ESCAPE.0).then_some(k));
    }
    true
}

/// Extra modifiers are fine, so holding Shift to sprint doesn't stop a clip.
fn matches(k: &Key) -> bool {
    let down = |v: VIRTUAL_KEY| unsafe { GetAsyncKeyState(v.0 as i32) } < 0;
    (!k.ctrl || down(VK_CONTROL)) && (!k.alt || down(VK_MENU)) && (!k.shift || down(VK_SHIFT))
}

fn fire(id: i32) {
    if !matches!(*LEARN.lock().unwrap_or_else(|e| e.into_inner()), Learn::Idle) {
        return;
    }
    static LAST: Mutex<[i64; 32]> = Mutex::new([0; 32]);
    let mut l = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(slot) = l.get_mut(id as usize) else { return };
    if now() - *slot < SEC * 6 / 10 {
        return;
    }
    *slot = now();
    drop(l);
    match id {
        1 => save::clip(st()),
        2 => save::toggle_recording(st()),
        n => save::clip_screen(st(), (n - SCREEN_KEYS) as usize),
    }
}

// ---- main window --------------------------------------------------------------------------

unsafe extern "system" fn main_proc(h: HWND, m: u32, wp: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        WM_HOTKEY => fire(wp.0 as i32),
        WM_INPUT => {
            raw_key(l);
            return DefWindowProcW(h, m, wp, l);
        }
        WM_TIMER if wp.0 == TICK => tick(),
        REBIND => bind(h),
        NOTICE => notices(),
        TRAY => match l.0 as u32 {
            WM_LBUTTONUP => open_window(),
            WM_RBUTTONUP => menu(h),
            _ => {}
        },
        WM_CLOSE => PostQuitMessage(0),
        WM_ENDSESSION if wp.0 != 0 => PostQuitMessage(0),
        _ if m == TASKBAR.load(SeqCst) && m != 0 => tray(NIM_ADD),
        _ => return DefWindowProcW(h, m, wp, l),
    }
    LRESULT(0)
}

unsafe fn tick() {
    static LAST_FRAMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static STUCK: AtomicU32 = AtomicU32::new(0);
    static WARNED: AtomicU32 = AtomicU32::new(0);
    let st = st();
    let c = st.cfg();
    games::sample(st, find_monitor(&c.monitor).map(|m| m.handle).unwrap_or(0));

    // Capture claims to be fine but no frames are coming out: kick it, then restart the app.
    let frames = st.frames.load(Relaxed);
    let on = { let v = st.video.lock().unwrap(); v.ok && v.text == "on" };
    if on && frames == LAST_FRAMES.swap(frames, Relaxed) {
        match STUCK.fetch_add(1, Relaxed) + 1 {
            10 => {
                crate::logf!("no frames for 5 s, restarting capture");
                st.video_gen.fetch_add(1, SeqCst);
            }
            40 => {
                crate::logf!("capture is stuck, restarting Snag");
                crate::restart();
            }
            _ => {}
        }
    } else {
        STUCK.store(0, Relaxed)
    }

    // The Quadcast drops out for ~11 s after Windows starts, so don't cry wolf before 20.
    let gone = st.mic_gone_since.load(SeqCst);
    if gone != 0 && now() - gone > 20 * SEC {
        if WARNED.swap(1, Relaxed) == 0 {
            let name = c.mic.as_ref().map(|m| m.name.clone()).unwrap_or_default();
            st.notify(Kind::Bad, "Your mic is disconnected", format!("{name}. Still recording everything else."));
        }
    } else if gone == 0 && WARNED.swap(0, Relaxed) == 1 {
        st.notify(Kind::Good, "Your mic is back", c.mic.as_ref().map(|m| m.name.clone()).unwrap_or_default());
    }

    tray(NIM_MODIFY);
    notices()
}

/// Tell the window thread there's something to show, so popups appear at once.
pub fn wake() {
    let h = MAIN.load(SeqCst);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as _)), NOTICE, WPARAM(0), LPARAM(0));
        }
    }
}

unsafe fn notices() {
    // A warning keeps the popup for a moment; anything behind it waits for a later tick.
    static HOLD: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
    while now() >= HOLD.load(Relaxed) {
        let Some(n) = st().notices.lock().unwrap().pop_front() else { return };
        if n.kind == Kind::Bad {
            HOLD.store(now() + 2 * SEC, Relaxed)
        }
        show(n.title, n.text, n.kind)
    }
}

pub fn summary(st: &State) -> (&'static str, String) {
    let c = st.cfg();
    let v = st.video.lock().unwrap().clone();
    let m = st.mic.lock().unwrap().clone();
    let gone = st.mic_gone_since.load(SeqCst);
    if st.recording_since.load(SeqCst) != 0 {
        ("recording", "Recording".into())
    } else if !c.replay {
        ("off", "Replay is off".into())
    } else if !v.ok {
        ("bad", if v.text.is_empty() { "Starting".into() } else { v.text })
    } else if gone != 0 && now() - gone > 3 * SEC {
        ("bad", m.text)
    } else {
        ("ready", format!("Ready to clip the last {} s", c.clip_secs))
    }
}

unsafe fn tray(op: NOTIFY_ICON_MESSAGE) {
    static PREV: Mutex<(String, isize)> = Mutex::new((String::new(), 0));
    let (kind, text) = if op == NIM_DELETE { ("off", String::new()) } else { summary(st()) };
    let mut prev = PREV.lock().unwrap_or_else(|e| e.into_inner());
    let key = format!("{kind}{text}");
    if op == NIM_MODIFY && prev.0 == key {
        return;
    }
    let dot = match kind {
        "recording" => [255, 69, 58],
        "ready" => [255, 201, 60],
        "bad" => [255, 120, 40],
        _ => [120, 120, 120],
    };
    let frame = if kind == "off" { [120, 120, 120] } else { [240, 240, 236] };
    let size = GetSystemMetrics(SM_CXSMICON).max(16);
    let ico = make_icon(size as usize, dot, frame);
    let mut d = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: HWND(MAIN.load(SeqCst) as _),
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: TRAY,
        hIcon: ico,
        ..Default::default()
    };
    for (a, b) in d.szTip.iter_mut().take(127).zip(format!("Snag: {text}").encode_utf16()) {
        *a = b
    }
    let ok = Shell_NotifyIconW(op, &d).as_bool();
    if prev.1 != 0 {
        let _ = DestroyIcon(HICON(prev.1 as _));
    }
    // At sign-in the taskbar may not exist yet; leaving the key empty retries on the next tick.
    if !ok && op == NIM_MODIFY {
        Shell_NotifyIconW(NIM_ADD, &d).as_bool();
        *prev = (String::new(), ico.0 as isize);
    } else {
        *prev = (if ok { key } else { String::new() }, ico.0 as isize);
    }
}

unsafe fn make_icon(size: usize, dot: [u8; 3], frame: [u8; 3]) -> HICON {
    let px = icon::draw(size, dot, frame, false);
    let mask = vec![0u8; size.div_ceil(16) * 2 * size];
    let color = CreateBitmap(size as i32, size as i32, 1, 32, Some(px.as_ptr() as _));
    let mask = CreateBitmap(size as i32, size as i32, 1, 1, Some(mask.as_ptr() as _));
    let i = CreateIconIndirect(&ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color }).unwrap_or_default();
    let _ = DeleteObject(color.into());
    let _ = DeleteObject(mask.into());
    i
}

unsafe fn menu(h: HWND) {
    let Ok(m) = CreatePopupMenu() else { return };
    let c = st().cfg();
    let rec = st().recording_since.load(SeqCst) != 0;
    let items: [(usize, &str); 7] = [
        (1, "Open Snag"),
        (2, "Save clip"),
        (3, if rec { "Stop recording" } else { "Start recording" }),
        (4, if c.replay { "Turn replay off" } else { "Turn replay on" }),
        (5, "Open clips folder"),
        (0, ""),
        (6, "Quit"),
    ];
    for (id, t) in items {
        let w = wide(t);
        let _ = AppendMenuW(m, if id == 0 { MF_SEPARATOR } else { MF_STRING }, id, PCWSTR(w.as_ptr()));
    }
    let _ = SetMenuDefaultItem(m, 1, 0);
    let mut p = POINT::default();
    let _ = GetCursorPos(&mut p);
    let _ = SetForegroundWindow(h);
    let pick = TrackPopupMenu(m, TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN, p.x, p.y, None, h, None);
    let _ = DestroyMenu(m);
    match pick.0 {
        1 => open_window(),
        2 => save::clip(st()),
        3 => save::toggle_recording(st()),
        4 => {
            let mut n = (*c).clone();
            n.replay = !n.replay;
            let _ = apply(st(), n);
        }
        5 => {
            let d = wide(&c.save_dir);
            ShellExecuteW(None, w!("open"), PCWSTR(d.as_ptr()), None, None, SW_SHOWNORMAL);
        }
        6 => PostQuitMessage(0),
        _ => {}
    }
}

pub fn open_window() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).arg("--window").spawn();
    }
}

// ---- popup --------------------------------------------------------------------------------

unsafe fn show(title: String, text: String, kind: Kind) {
    let c = st().cfg();
    if c.sounds {
        beep(kind)
    }
    // Problems are always shown; turning popups off only hides the routine ones.
    if !c.popups && kind != Kind::Bad {
        return;
    }
    let h = HWND(TOAST.load(SeqCst) as _);
    let Some(mon) = find_monitor(&c.monitor).or_else(|| find_monitor(&None)) else { return };
    let (mut dx, mut dy) = (96, 96);
    let _ = GetDpiForMonitor(HMONITOR(mon.handle as _), MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
    let k = dx as f32 / 96.0;
    let (w, hh, gap) = ((360.0 * k) as i32, (68.0 * k) as i32, (20.0 * k) as i32);
    *SHOWN.lock().unwrap() = Some((title, text, kind, k));
    let _ = SetWindowPos(h, Some(HWND_TOPMOST), mon.rect.right - w - gap, mon.rect.top + gap, w, hh, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    let _ = InvalidateRect(Some(h), None, true);
    let stay = match kind {
        Kind::Bad => 6000,
        Kind::Busy => 60_000,
        _ => 2600,
    };
    SetTimer(Some(h), HIDE, stay, None);
    let _ = UpdateWindow(h);
}

unsafe extern "system" fn toast_proc(h: HWND, m: u32, wp: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        WM_TIMER => {
            let _ = KillTimer(Some(h), HIDE);
            let _ = ShowWindow(h, SW_HIDE);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(h, &mut ps);
            let mut r = RECT::default();
            let _ = GetClientRect(h, &mut r);
            if let Some((title, text, kind, k)) = &*SHOWN.lock().unwrap() {
                let rgb = |r: u32, g: u32, b: u32| COLORREF(r | g << 8 | b << 16);
                let fill = |r: RECT, c: COLORREF| {
                    let b = CreateSolidBrush(c);
                    FillRect(dc, &r, b);
                    let _ = DeleteObject(b.into());
                };
                let px = |v: f32| (v * k) as i32;
                fill(r, rgb(28, 29, 32));
                let accent = match kind { Kind::Good => rgb(255, 201, 60), Kind::Info => rgb(150, 152, 158), Kind::Busy => rgb(28, 29, 32), Kind::Bad => rgb(255, 105, 70) };
                let (brush, pen) = (CreateSolidBrush(accent), if *kind == Kind::Busy { CreatePen(PS_SOLID, px(2.0).max(1), rgb(255, 201, 60)).into() } else { GetStockObject(NULL_PEN) });
                let (ob, op) = (SelectObject(dc, brush.into()), SelectObject(dc, pen));
                let (cx, cy, rad) = (px(26.0), r.bottom / 2, px(6.0));
                let _ = Ellipse(dc, cx - rad, cy - rad, cx + rad + 1, cy + rad + 1);
                SelectObject(dc, ob);
                SelectObject(dc, op);
                let _ = DeleteObject(brush.into());
                let _ = DeleteObject(pen);
                SetBkMode(dc, TRANSPARENT);
                let line = |s: &str, size: f32, weight: i32, color: COLORREF, top: f32| {
                    let f = CreateFontW(-px(size), 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI"));
                    let old = SelectObject(dc, f.into());
                    SetTextColor(dc, color);
                    let mut t: Vec<u16> = s.encode_utf16().collect();
                    let mut b = RECT { left: px(48.0), top: px(top), right: r.right - px(14.0), bottom: r.bottom };
                    DrawTextW(dc, &mut t, &mut b, DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                    SelectObject(dc, old);
                    let _ = DeleteObject(f.into());
                };
                line(title, 15.0, 600, rgb(244, 244, 240), 14.0);
                line(text, 13.0, 400, rgb(168, 170, 176), 36.0);
            }
            let _ = EndPaint(h, &ps);
        }
        _ => return DefWindowProcW(h, m, wp, l),
    }
    LRESULT(0)
}

/// Short synthesised tones: a tick for the key press, rising for saved, low double for a problem.
fn beep(kind: Kind) {
    static SOUNDS: OnceLock<[Arc<Vec<f32>>; 3]> = OnceLock::new();
    let s = SOUNDS.get_or_init(|| {
        [tone(&[(784.0, 0.07), (1175.0, 0.16)], 0.16), tone(&[(330.0, 0.13), (0.0, 0.05), (262.0, 0.22)], 0.3), tone(&[(784.0, 0.06)], 0.12)].map(Arc::new)
    });
    audio::play(s[match kind { Kind::Bad => 1, Kind::Busy => 2, _ => 0 }].clone())
}

fn tone(notes: &[(f32, f32)], vol: f32) -> Vec<f32> {
    let mut pcm = vec![];
    for (f, len) in notes {
        let n = (len * 48000.0) as usize;
        for i in 0..n {
            let t = i as f32 / 48000.0;
            let env = (t / 0.005).min(1.0) * (1.0 - i as f32 / n as f32).powf(1.5);
            let v = (t * f * std::f32::consts::TAU).sin() * env * vol;
            pcm.extend([v, v]);
        }
    }
    pcm
}

#[allow(dead_code)]
pub fn mutex_name() -> Vec<u16> {
    wide(&format!("Local\\{}-running", instance()))
}
