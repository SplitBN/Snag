//! The window is a separate program that talks to the recorder over a local pipe, one JSON line
//! each way. If the window hangs or crashes, recording and hotkeys don't notice.

use crate::config::Config;
use crate::hub::{DISCORD, MIC, SYSTEM};
use crate::state::State;
use crate::util::{instance, now, wide, Res, SEC};
use crate::{app, devices, save};
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::sync::atomic::Ordering::*;
use std::sync::Arc;
use std::time::Duration;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_PIPE_CONNECTED, HANDLE};
use windows::Win32::Storage::FileSystem::{FlushFileBuffers, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Pipes::*;

fn name() -> String {
    format!("\\\\.\\pipe\\{}-{}", instance(), std::env::var("USERNAME").unwrap_or_default())
}

pub fn ask(req: &Value) -> Res<Value> {
    let mut last = None;
    for _ in 0..40 {
        match OpenOptions::new().read(true).write(true).open(name()) {
            Ok(mut f) => {
                f.write_all(format!("{req}\n").as_bytes())?;
                let mut s = String::new();
                BufReader::new(f).read_line(&mut s)?;
                return Ok(serde_json::from_str(&s)?);
            }
            Err(e) => last = Some(e),
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err(last.unwrap().into())
}

pub fn serve(st: Arc<State>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let n = wide(&name());
        let h = loop {
            let h = CreateNamedPipeW(
                PCWSTR(n.as_ptr()),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1, 1 << 16, 1 << 16, 0, None,
            );
            if !h.is_invalid() {
                break h;
            }
            std::thread::sleep(Duration::from_millis(500));
        };
        while !st.quit.load(SeqCst) {
            if ConnectNamedPipe(h, None).is_err() && GetLastError() != ERROR_PIPE_CONNECTED {
                std::thread::sleep(Duration::from_millis(50));
                let _ = DisconnectNamedPipe(h);
                continue;
            }
            if let Some(line) = read_line(h) {
                let a = match serde_json::from_str::<Value>(&line) {
                    Ok(v) => answer(&st, &v).unwrap_or_else(|e| json!({ "error": e.to_string() })),
                    Err(e) => json!({ "error": e.to_string() }),
                };
                let s = format!("{a}\n");
                let mut b = s.as_bytes();
                while !b.is_empty() {
                    let mut n = 0;
                    if WriteFile(h, Some(b), Some(&mut n), None).is_err() || n == 0 {
                        break;
                    }
                    b = &b[n as usize..];
                }
                let _ = FlushFileBuffers(h);
            }
            let _ = DisconnectNamedPipe(h);
        }
        let _ = CloseHandle(h);
    }
}

unsafe fn read_line(h: HANDLE) -> Option<String> {
    let mut out = vec![];
    let mut b = [0u8; 4096];
    while out.last() != Some(&b'\n') && out.len() < 1 << 20 {
        let mut n = 0;
        if ReadFile(h, Some(&mut b), Some(&mut n), None).is_err() || n == 0 {
            return None;
        }
        out.extend_from_slice(&b[..n as usize]);
    }
    String::from_utf8(out).ok()
}

fn answer(st: &Arc<State>, v: &Value) -> Res<Value> {
    Ok(match v["cmd"].as_str().unwrap_or("") {
        "status" => status(st),
        "setup" => json!({
            "config": &*st.cfg(),
            "mics": devices::mics(),
            "monitors": devices::monitors().iter().map(|m| json!({
                "id": m.dev.id, "name": m.dev.name, "primary": m.primary,
                "w": m.rect.right - m.rect.left, "h": m.rect.bottom - m.rect.top })).collect::<Vec<_>>(),
        }),
        "config" => {
            let c: Config = serde_json::from_value(v["config"].clone())?;
            app::apply(st, c)?;
            json!({ "config": &*st.cfg() })
        }
        "clip" => {
            match v["screen"].as_u64() {
                Some(n) => save::clip_screen(st, n as usize),
                None => save::clip(st),
            }
            json!({})
        }
        "record" => {
            save::toggle_recording(st);
            json!({})
        }
        "learn" => {
            let mut l = app::LEARN.lock().unwrap_or_else(|e| e.into_inner());
            let out = match &*l {
                app::Learn::Got(k) => json!({ "done": true, "key": k }),
                _ => json!({ "done": false }),
            };
            let stop = v["stop"] == true || out["done"] == true;
            *l = if stop { app::Learn::Idle } else { app::Learn::Waiting };
            out
        }
        "quit" => {
            app::quit();
            json!({})
        }
        x => return Err(format!("unknown command {x}").into()),
    })
}

fn status(st: &State) -> Value {
    let (kind, text) = app::summary(st);
    let (held, bytes) = st.hub.held();
    let health = |h: &std::sync::Mutex<crate::state::Health>| {
        let h = h.lock().unwrap_or_else(|e| e.into_inner());
        json!({ "ok": h.ok, "text": h.text })
    };
    let rec = st.recording_since.load(SeqCst);
    let mut seen: Vec<Value> = vec![];
    for (_, folder, exe) in st.seen.lock().unwrap_or_else(|e| e.into_inner()).iter().rev() {
        if !exe.is_empty() && !seen.iter().any(|s| s["exe"] == exe.as_str()) {
            seen.push(json!({ "exe": exe, "folder": folder }))
        }
    }
    let t = now();
    json!({
        "kind": kind, "text": text,
        "held": held, "mb": bytes >> 20,
        "frames": st.frames.load(Relaxed), "dropped": st.dropped.load(Relaxed), "reopened": st.reopened.load(Relaxed), "t": t / 10_000,
        "size": *st.size.lock().unwrap(),
        "video": health(&st.video), "mic": health(&st.mic), "system": health(&st.system), "discord": health(&st.discord),
        "mic_gone": st.mic_gone_since.load(SeqCst) != 0,
        "recording": if rec != 0 { (t - rec) as f64 / SEC as f64 } else { 0.0 },
        "saving": st.saving.load(SeqCst),
        "now": st.seen.lock().unwrap().back().map(|s| s.1.clone()).unwrap_or_default(),
        "strip": [st.hub.strip(SYSTEM - 1, 120), st.hub.strip(DISCORD - 1, 120), st.hub.strip(MIC - 1, 120)],
        "clips": &*st.clips.lock().unwrap(),
        "apps": seen,
        "hotkeys": &*st.hotkey_note.lock().unwrap(),
        "screens": st.extras.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|e| json!({
            "id": e.dev.id, "name": e.dev.name, "video": health(&e.video), "size": *e.size.lock().unwrap(),
            "frames": e.frames.load(Relaxed), "dropped": e.dropped.load(Relaxed),
            "held": e.hub.held().0, "mb": e.hub.held().1 >> 20, "saving": e.saving.load(SeqCst),
        })).collect::<Vec<_>>(),
    })
}
