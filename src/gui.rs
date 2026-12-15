//! The settings window. Only exists while it's open.

use crate::ipc;
use crate::util::{home, instance, wide, Res};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::path::Path;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::windows::WindowBuilderExtWindows;
use tao::window::{Icon, Theme, WindowBuilder};
use windows::core::{w, Interface, PCWSTR};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HWND, SIZE};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use wry::{WebContext, WebViewBuilder};

enum Ev {
    Reply(String),
    Pick(u64),
}

pub fn run() {
    let title = if instance() == "snag" { "Snag" } else { "Snag (test)" };
    unsafe {
        let t = wide(title);
        // The class tao gives its windows, so a File Explorer window called "Snag" doesn't match.
        if let Ok(h) = FindWindowW(w!("Window Class"), PCWSTR(t.as_ptr())) {
            let _ = ShowWindow(h, SW_RESTORE);
            let _ = SetForegroundWindow(h);
            return;
        }
    }
    let events = EventLoopBuilder::<Ev>::with_user_event().build();
    let mut px = crate::icon::draw(64, [255, 201, 60], [240, 240, 236], true);
    px.chunks_mut(4).for_each(|p| p.swap(0, 2));
    let window = WindowBuilder::new()
        .with_title(title)
        .with_inner_size(LogicalSize::new(1060.0, 720.0))
        .with_min_inner_size(LogicalSize::new(720.0, 520.0))
        .with_theme(Some(Theme::Dark))
        .with_window_icon(Icon::from_rgba(px.clone(), 64, 64).ok())
        .with_taskbar_icon(Icon::from_rgba(px, 64, 64).ok())
        .with_background_color((24, 25, 28, 255))
        .build(&events)
        .unwrap();

    let proxy = events.create_proxy();
    let mut ctx = WebContext::new(Some(home().join("window")));
    let view = WebViewBuilder::new_with_web_context(&mut ctx)
        .with_background_color((24, 25, 28, 255))
        .with_custom_protocol("snag".into(), |_, req| {
            let path = req.uri().path().to_string();
            let (mime, body): (&str, Cow<'static, [u8]>) = match path.strip_prefix("/thumb/") {
                Some(p) => ("image/bmp", thumb(&decode(p)).unwrap_or_default().into()),
                None => match path.as_str() {
                    "/style.css" => ("text/css", include_bytes!("../ui/style.css")[..].into()),
                    "/app.js" => ("text/javascript", include_bytes!("../ui/app.js")[..].into()),
                    _ => ("text/html; charset=utf-8", include_bytes!("../ui/index.html")[..].into()),
                },
            };
            wry::http::Response::builder().status(if body.is_empty() { 404 } else { 200 }).header("Content-Type", mime).body(body).unwrap()
        })
        .with_navigation_handler(|u| u.starts_with("http://snag.") || u.starts_with("snag:"))
        .with_ipc_handler(move |req| {
            let Ok(v) = serde_json::from_str::<Value>(req.body()) else { return };
            let id = v["id"].as_u64().unwrap_or(0);
            if v["cmd"] == "pick" {
                let _ = proxy.send_event(Ev::Pick(id));
                return;
            }
            let proxy = proxy.clone();
            std::thread::spawn(move || {
                let r = local(&v).unwrap_or_else(|| ipc::ask(&v)).unwrap_or_else(|e| json!({ "error": e.to_string() }));
                let _ = proxy.send_event(Ev::Reply(format!("reply({id},{r})")));
            });
        })
        .with_url("snag://app/")
        .build(&window)
        .unwrap();

    events.run(move |e, _, flow| {
        *flow = ControlFlow::Wait;
        match e {
            Event::UserEvent(Ev::Reply(js)) => {
                let _ = view.evaluate_script(&js);
            }
            Event::UserEvent(Ev::Pick(id)) => {
                use tao::platform::windows::WindowExtWindows;
                let r = json!({ "path": pick(HWND(window.hwnd() as _)).ok() });
                let _ = view.evaluate_script(&format!("reply({id},{r})"));
            }
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => *flow = ControlFlow::Exit,
            _ => {}
        }
    });
}

/// Things the window does by itself, without the recorder.
fn local(v: &Value) -> Option<Res<Value>> {
    let path = v["path"].as_str().unwrap_or("");
    let known = || {
        let saved = std::fs::read_to_string(home().join("clips.json")).unwrap_or_default();
        serde_json::from_str::<Value>(&saved).ok().and_then(|c| c.as_array().map(|a| a.iter().any(|c| c["path"] == path))).unwrap_or(false)
    };
    let done = |r: Res<()>| Some(r.map(|_| json!({})));
    match v["cmd"].as_str()? {
        "open" if known() => done(shell(path)),
        "show" if known() => done(std::process::Command::new("explorer.exe").raw(format!("/select,\"{path}\"")).map_err(Into::into)),
        "copy" if known() => done(copy_file(path)),
        "folder" => done(if Path::new(path).is_dir() { shell(path) } else { Err("That folder doesn't exist yet.".into()) }),
        "open" | "show" | "copy" => Some(Err("not one of your clips".into())),
        _ => None,
    }
}

trait Raw {
    fn raw(&mut self, a: String) -> std::io::Result<()>;
}
impl Raw for std::process::Command {
    fn raw(&mut self, a: String) -> std::io::Result<()> {
        use std::os::windows::process::CommandExt;
        self.raw_arg(a).spawn().map(|_| ())
    }
}

fn shell(path: &str) -> Res<()> {
    if !Path::new(path).exists() {
        return Err("That file isn't there any more.".into());
    }
    let p = wide(path);
    unsafe { ShellExecuteW(None, w!("open"), PCWSTR(p.as_ptr()), None, None, SW_SHOWNORMAL) };
    Ok(())
}

/// Puts the file on the clipboard, ready to paste into Discord.
fn copy_file(path: &str) -> Res<()> {
    if !Path::new(path).exists() {
        return Err("That file isn't there any more.".into());
    }
    unsafe {
        let names = wide(path);
        let head = std::mem::size_of::<DROPFILES>();
        let m = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, head + (names.len() + 1) * 2)?;
        let p = GlobalLock(m) as *mut u8;
        (p as *mut DROPFILES).write_unaligned(DROPFILES { pFiles: head as u32, fWide: true.into(), ..Default::default() });
        std::ptr::copy_nonoverlapping(names.as_ptr() as *const u8, p.add(head), names.len() * 2);
        let _ = GlobalUnlock(m);
        let put = || -> windows::core::Result<()> {
            OpenClipboard(None)?;
            let r = EmptyClipboard().and_then(|_| SetClipboardData(15, Some(HANDLE(m.0))).map(|_| ())); // CF_HDROP
            let _ = CloseClipboard();
            r
        };
        if let Err(e) = put() {
            let _ = GlobalFree(Some(m));
            return Err(e.into());
        }
        Ok(())
    }
}

fn pick(owner: HWND) -> windows::core::Result<String> {
    unsafe {
        let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        d.SetOptions(d.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
        d.Show(Some(owner))?;
        let p = d.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as _));
        Ok(s)
    }
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%' && i + 2 < b.len()).then(|| u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16).ok()).flatten();
        match hex {
            Some(v) => {
                out.push(v);
                i += 3
            }
            None => {
                out.push(b[i]);
                i += 1
            }
        }
    }
    String::from_utf8_lossy(&out).into()
}

/// The same thumbnail File Explorer shows, as a BMP.
fn thumb(path: &str) -> Option<Vec<u8>> {
    if !path.to_lowercase().ends_with(".mp4") {
        return None;
    }
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let p = wide(path);
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(p.as_ptr()), None).ok()?;
        let f: IShellItemImageFactory = item.cast().ok()?;
        let bmp = f.GetImage(SIZE { cx: 320, cy: 320 }, SIIGBF_THUMBNAILONLY | SIIGBF_RESIZETOFIT).ok()?;
        let mut b = BITMAP::default();
        GetObjectW(bmp.into(), std::mem::size_of::<BITMAP>() as i32, Some(&mut b as *mut _ as _));
        let (w, h) = (b.bmWidth, b.bmHeight);
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER { biSize: 40, biWidth: w, biHeight: h, biPlanes: 1, biBitCount: 24, ..Default::default() },
            ..Default::default()
        };
        let mut px = vec![0u8; ((w * 3 + 3) / 4 * 4 * h) as usize];
        let dc = GetDC(None);
        GetDIBits(dc, bmp, 0, h as u32, Some(px.as_mut_ptr() as _), &mut info, DIB_RGB_COLORS);
        ReleaseDC(None, dc);
        let _ = DeleteObject(bmp.into());
        let mut out = b"BM".to_vec();
        out.extend((54 + px.len() as u32).to_le_bytes());
        out.extend([0u8; 4]);
        out.extend(54u32.to_le_bytes());
        for v in [40u32, w as u32, h as u32, 1 | 24 << 16, 0, px.len() as u32, 0, 0, 0, 0] {
            out.extend(v.to_le_bytes())
        }
        out.extend(px);
        Some(out)
    }
}
