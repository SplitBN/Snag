//! `snag.exe --install` copies itself into place, adds a Start menu entry and starts up.
//! `snag.exe --uninstall` undoes that. Clips and settings are left alone.

use crate::ipc;
use crate::util::{wide, Res};
use std::path::PathBuf;
use std::time::Duration;
use windows::core::{Interface, PCWSTR};
use windows::Win32::System::Com::*;
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

fn folder(var: &str, rest: &str) -> Res<PathBuf> {
    Ok(PathBuf::from(std::env::var_os(var).ok_or("missing folder")?).join(rest))
}

fn shortcut() -> Res<PathBuf> {
    folder("APPDATA", "Microsoft\\Windows\\Start Menu\\Programs\\Snag.lnk")
}

fn stop_running() {
    let _ = ipc::ask(&serde_json::json!({ "cmd": "quit" }));
    std::thread::sleep(Duration::from_millis(1500));
}

fn installed_exe() -> Res<PathBuf> {
    folder("LOCALAPPDATA", "Programs\\Snag\\snag.exe")
}

/// True when this is a downloaded copy run by double-click, which should install itself rather
/// than run (and register for startup) from Downloads. Test copies never do.
pub fn should_install() -> bool {
    if std::env::var_os("SNAG_HOME").is_some() { return false }
    let (Ok(me), Ok(home)) = (std::env::current_exe(), installed_exe()) else { return false };
    let same = |a: &PathBuf, b: &PathBuf| match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    !same(&me, &home)
}

/// Install (or update) from a downloaded copy, then open the settings window.
pub fn install_and_open() -> Res<()> {
    install()?;
    std::process::Command::new(installed_exe()?).arg("--window").spawn()?;
    Ok(())
}

pub fn install() -> Res<()> {
    let dir = folder("LOCALAPPDATA", "Programs\\Snag")?;
    std::fs::create_dir_all(&dir)?;
    let to = dir.join("snag.exe");
    stop_running();
    let from = std::env::current_exe()?;
    // An open settings window keeps the old file in use. It can still be moved aside.
    let old = dir.join("snag.old.exe");
    let _ = std::fs::remove_file(&old);
    if std::fs::OpenOptions::new().write(true).open(&to).is_err() {
        let _ = std::fs::rename(&to, &old);
    }
    let mut r = Ok(0);
    for _ in 0..40 {
        r = std::fs::copy(&from, &to);
        if r.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    r?;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let l: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        let (exe, about) = (wide(&to.display().to_string()), wide("Instant replay and screen recording"));
        l.SetPath(PCWSTR(exe.as_ptr()))?;
        l.SetDescription(PCWSTR(about.as_ptr()))?;
        let at = wide(&shortcut()?.display().to_string());
        l.cast::<IPersistFile>()?.Save(PCWSTR(at.as_ptr()), true)?;
    }
    // The recorder adds itself to startup when it runs, according to the setting.
    std::process::Command::new(&to).arg("--background").spawn()?;
    crate::logf!("installed to {}", to.display());
    Ok(())
}

pub fn uninstall() -> Res<()> {
    stop_running();
    crate::app::set_autostart(false);
    let _ = std::fs::remove_file(shortcut()?);
    let _ = std::fs::remove_file(installed_exe()?);
    Ok(())
}
