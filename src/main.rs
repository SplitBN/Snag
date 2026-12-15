#![windows_subsystem = "windows"]
#![allow(unsafe_op_in_unsafe_fn)]

mod app;
mod audio;
mod config;
mod devices;
mod encoder;
mod games;
mod gui;
mod hub;
mod icon;
mod install;
mod ipc;
mod mix;
mod mp4;
mod save;
mod state;
mod util;
mod video;

use config::{Config, Device};
use std::time::Duration;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::Media::Audio::{eCapture, eConsole};
use windows::Win32::Media::MediaFoundation::{MFStartup, MFSTARTUP_FULL, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};

/// Holds the "already running" lock, or None if another copy has it.
fn claim() -> Option<HANDLE> {
    let n = app::mutex_name();
    unsafe {
        let h = CreateMutexW(None, false, PCWSTR(n.as_ptr())).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(h);
            return None;
        }
        Some(h)
    }
}

/// Start a fresh copy and leave. The new one waits for this one to be gone.
pub fn restart() -> ! {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).args(["--background", "--again"]).spawn();
    }
    std::process::exit(1)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |a: &str| args.iter().any(|x| x == a);
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    if let Some(i) = args.iter().position(|a| a == "--ask") {
        let v = args.get(i + 1).and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
        let out = ipc::ask(&v).unwrap_or_else(|e| serde_json::json!({ "error": e.to_string() }));
        let _ = std::fs::write(util::home().join("answer.json"), out.to_string());
        return;
    }
    for (flag, f) in [("--install", install::install as fn() -> util::Res<()>), ("--uninstall", install::uninstall)] {
        if has(flag) {
            if let Err(e) = f() {
                logf!("{flag}: {e}");
                std::process::exit(1)
            }
            return;
        }
    }
    if has("--window") {
        return gui::run();
    }
    if args.is_empty() && install::should_install() {
        if let Err(e) = install::install_and_open() {
            logf!("install: {e}");
            std::process::exit(1)
        }
        return;
    }

    let mut lock = claim();
    for _ in 0..if has("--again") { 100 } else { 0 } {
        if lock.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
        lock = claim();
    }
    if lock.is_none() {
        // Already running, so opening Snag again just shows its window.
        if !has("--background") {
            gui::run()
        }
        return;
    }

    let started = util::now();
    std::panic::set_hook(Box::new(move |p| {
        logf!("crashed: {p}");
        // Come straight back, unless it dies right at startup over and over.
        if util::now() - started > 10 * util::SEC {
            restart()
        }
    }));
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
            logf!("Media Foundation: {e}")
        }
    }
    let cfg = Config::load().unwrap_or_else(|| {
        // First run: pin whatever mic Windows uses now, so it can't be swapped later.
        let mic = || -> windows::core::Result<Device> { devices::describe(&unsafe { devices::enumerator()?.GetDefaultAudioEndpoint(eCapture, eConsole)? }) };
        let c = Config { mic: mic().ok(), ..Default::default() };
        let _ = c.save();
        c
    });
    if !has("--background") {
        app::open_window()
    }
    app::run(cfg);
}
