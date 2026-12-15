//! Works out which game (or "Desktop") is on the recorded monitor, for naming folders.
//! Only asks Windows for the program's path, the same as Task Manager. Never touches the game.

use crate::state::State;
use crate::util::{from_wide, now, wide, SEC};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::Ordering::*;
use std::sync::Mutex;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST};
use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const DESKTOP: &str = "Desktop";

/// Programs Windows or Steam list as games that aren't.
const NOT_GAMES: &[&str] = &[
    "chrome.exe", "msedge.exe", "brave.exe", "firefox.exe", "opera.exe", "discord.exe", "steam.exe", "steamwebhelper.exe",
    "epicgameslauncher.exe", "explorer.exe", "obs64.exe", "vlc.exe", "mpvnet.exe", "spotify.exe", "wallpaper32.exe", "wallpaper64.exe",
    "ui32.exe", "ui64.exe", "vrserver.exe", "code.exe", "idea64.exe", "riotclientux.exe", "riot client.exe", "blender.exe", "soundpad.exe",
];

const KNOWN: &[(&str, &str)] = &[
    ("valorant-win64-shipping.exe", "Valorant"),
    ("league of legends.exe", "League of Legends"),
    ("leagueclientux.exe", "League of Legends"),
    ("rocketleague.exe", "Rocket League"),
    ("rainbowsix.exe", "Tom Clancy's Rainbow Six Siege"),
    ("cs2.exe", "Counter-Strike 2"),
    ("fortniteclient-win64-shipping.exe", "Fortnite"),
    ("minecraft.windows.exe", "Minecraft"),
    ("robloxplayerbeta.exe", "Roblox"),
];

struct Last { hwnd: isize, folder: String, exe: String }
static LAST: Mutex<Option<Last>> = Mutex::new(None);
static CACHE: Mutex<Option<HashMap<String, Option<String>>>> = Mutex::new(None);

/// Called twice a second.
pub fn sample(st: &State, monitor: isize) {
    let hwnd = unsafe { GetForegroundWindow() };
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    // Clicking something on another monitor doesn't change what's on the recorded one.
    let here = !hwnd.is_invalid() && unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }.0 as isize == monitor;
    if here && last.as_ref().map(|l| l.hwnd) != Some(hwnd.0 as isize) {
        let path = exe_of(hwnd).unwrap_or_default();
        let exe = path.rsplit('\\').next().unwrap_or("").to_string();
        *last = Some(Last { hwnd: hwnd.0 as isize, folder: folder_for(st, hwnd, &path), exe });
    } else if !here {
        let alive = last.as_ref().map(|l| unsafe { IsWindow(Some(HWND(l.hwnd as _))).as_bool() && !IsIconic(HWND(l.hwnd as _)).as_bool() }).unwrap_or(false);
        if !alive {
            *last = None
        }
    }
    let (folder, exe) = last.as_ref().map(|l| (l.folder.clone(), l.exe.clone())).unwrap_or((DESKTOP.into(), String::new()));
    drop(last);
    let mut q = st.seen.lock().unwrap_or_else(|e| e.into_inner());
    q.push_back((now(), folder, exe));
    let rec = st.recording_since.load(SeqCst);
    let mut cut = now() - (st.cfg().clip_secs as i64 + 10) * SEC;
    if rec != 0 {
        cut = cut.min(rec - 5 * SEC)
    }
    while q.front().map(|x| x.0 < cut).unwrap_or(false) {
        q.pop_front();
    }
}

/// Forget cached answers, after the user edits folder names.
pub fn forget() {
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Whatever was on screen for most of that stretch.
pub fn dominant(st: &State, from: i64, to: i64) -> String {
    let q = st.seen.lock().unwrap_or_else(|e| e.into_inner());
    let mut n: HashMap<&str, usize> = HashMap::new();
    for (t, f, _) in q.iter() {
        if *t >= from && *t <= to {
            *n.entry(f).or_default() += 1
        }
    }
    n.into_iter().max_by_key(|x| x.1).map(|x| x.0.to_string()).or_else(|| q.back().map(|x| x.1.clone())).unwrap_or(DESKTOP.into())
}

fn exe_of(hwnd: HWND) -> Option<String> {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n);
        let _ = CloseHandle(h);
        r.ok()?;
        Some(String::from_utf16_lossy(&buf[..n as usize]))
    }
}

fn title(hwnd: HWND) -> String {
    let mut b = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd, &mut b) };
    String::from_utf16_lossy(&b[..n.max(0) as usize])
}

fn folder_for(st: &State, hwnd: HWND, path: &str) -> String {
    let exe = path.rsplit('\\').next().unwrap_or("").to_lowercase();
    if let Some(f) = st.cfg().folders.get(&exe) {
        return if f.trim().is_empty() { DESKTOP.into() } else { f.clone() };
    }
    // Every Java program is javaw.exe, so Minecraft has to be told apart by its window title.
    if exe == "javaw.exe" || exe == "java.exe" {
        let t = title(hwnd).to_lowercase();
        let mc = ["minecraft", "lunar client", "badlion", "alpine client", "feather client"].iter().any(|k| t.starts_with(k));
        return if mc { "Minecraft".into() } else { DESKTOP.into() };
    }
    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    c.get_or_insert_default().entry(path.to_lowercase()).or_insert_with(|| identify(path, &exe)).clone().unwrap_or(DESKTOP.into())
}

fn identify(path: &str, exe: &str) -> Option<String> {
    if path.is_empty() || NOT_GAMES.contains(&exe) {
        return None;
    }
    if let Some((_, n)) = KNOWN.iter().find(|k| k.0 == exe) {
        return Some(n.to_string());
    }
    let lower = path.to_lowercase();
    if let Some(i) = lower.find("\\steamapps\\common\\") {
        let rest = &path[i + 18..];
        let dir = rest.split('\\').next()?;
        return Some(steam_name(&path[..i + 10], dir).unwrap_or(dir.to_string()));
    }
    if let Some(n) = epic_name(&lower) {
        return Some(n);
    }
    if let Some(i) = lower.find("\\xboxgames\\") {
        return path[i + 11..].split('\\').next().map(str::to_string);
    }
    let dir = Path::new(path).parent()?;
    let engine = exe.ends_with("-win64-shipping.exe") || dir.join("UnityPlayer.dll").exists() || dir.join("data.win").exists();
    if engine || windows_says_game(&lower) {
        let stem = Path::new(path).file_stem()?.to_string_lossy().to_string();
        return Some(product_name(path).filter(|p| !p.to_lowercase().contains("unreal") && !p.to_lowercase().contains("bootstrap")).unwrap_or(stem.replace("-Win64-Shipping", "")));
    }
    None
}

fn steam_name(steamapps: &str, dir: &str) -> Option<String> {
    let field = |s: &str, k: &str| -> Option<String> {
        let i = s.find(&format!("\"{k}\""))?;
        s[i + k.len() + 2..].split('"').nth(1).map(str::to_string)
    };
    for e in std::fs::read_dir(steamapps).ok()?.flatten() {
        if e.path().extension().map(|x| x == "acf").unwrap_or(false) {
            let s = std::fs::read_to_string(e.path()).unwrap_or_default();
            if field(&s, "installdir").map(|d| d.eq_ignore_ascii_case(dir)).unwrap_or(false) {
                return field(&s, "name");
            }
        }
    }
    None
}

fn epic_name(lower: &str) -> Option<String> {
    let d = Path::new(&std::env::var("ProgramData").ok()?).join("Epic\\EpicGamesLauncher\\Data\\Manifests");
    for e in std::fs::read_dir(d).ok()?.flatten() {
        let Ok(s) = std::fs::read_to_string(e.path()) else { continue };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) else { continue };
        let at = v["InstallLocation"].as_str().unwrap_or("").replace('/', "\\").to_lowercase();
        if at.len() > 3 && lower.starts_with(&(at.trim_end_matches('\\').to_string() + "\\")) {
            return v["DisplayName"].as_str().map(str::to_string);
        }
    }
    None
}

/// Windows keeps its own list of programs it has recognised as games.
fn windows_says_game(lower: &str) -> bool {
    unsafe {
        let root = wide("System\\GameConfigStore\\Children");
        let mut k = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(root.as_ptr()), None, KEY_READ, &mut k).is_err() {
            return false;
        }
        let mut found = false;
        for i in 0.. {
            let mut name = [0u16; 256];
            let mut n = name.len() as u32;
            if RegEnumKeyExW(k, i, Some(PWSTR(name.as_mut_ptr())), &mut n, None, None, None, None).is_err() {
                break;
            }
            let mut v = [0u16; 1024];
            let mut len = std::mem::size_of_val(&v) as u32;
            let value = wide("MatchedExeFullPath");
            if RegGetValueW(k, PCWSTR(name.as_ptr()), PCWSTR(value.as_ptr()), RRF_RT_REG_SZ, None, Some(v.as_mut_ptr() as _), Some(&mut len)).is_ok()
                && from_wide(&v).to_lowercase() == lower
            {
                found = true;
                break;
            }
        }
        let _ = RegCloseKey(k);
        found
    }
}

fn product_name(path: &str) -> Option<String> {
    unsafe {
        let p = wide(path);
        let n = GetFileVersionInfoSizeW(PCWSTR(p.as_ptr()), None);
        if n == 0 {
            return None;
        }
        let mut data = vec![0u8; n as usize];
        GetFileVersionInfoW(PCWSTR(p.as_ptr()), None, n, data.as_mut_ptr() as _).ok()?;
        let query = |q: &str| -> Option<(*const u16, u32)> {
            let q = wide(q);
            let (mut v, mut len) = (std::ptr::null_mut(), 0);
            (VerQueryValueW(data.as_ptr() as _, PCWSTR(q.as_ptr()), &mut v, &mut len).as_bool() && len > 0).then_some((v as *const u16, len))
        };
        let (t, _) = query("\\VarFileInfo\\Translation")?;
        let (v, len) = query(&format!("\\StringFileInfo\\{:04x}{:04x}\\ProductName", *t, *t.add(1)))?;
        let s = from_wide(std::slice::from_raw_parts(v, len as usize)).trim().to_string();
        (!s.is_empty()).then_some(s)
    }
}

fn key(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Reuse a folder that's already there under a slightly different spelling ("Burglin' Gnomes"
/// and "Burglin Gnomes"), otherwise make the name safe for Windows.
pub fn existing_folder(root: &Path, name: &str) -> String {
    let want = key(name);
    if !want.is_empty() {
        if let Ok(list) = std::fs::read_dir(root) {
            for e in list.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if key(&n) == want && e.path().is_dir() {
                    return n;
                }
            }
        }
    }
    let clean: String = name.chars().filter(|c| !"<>:\"/\\|?*®™©".contains(*c) && !c.is_control()).collect();
    let clean = clean.trim().trim_end_matches('.').trim().to_string();
    let reserved = ["con", "prn", "aux", "nul"].contains(&clean.to_lowercase().as_str());
    if clean.is_empty() || reserved { DESKTOP.into() } else { clean }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn folders() {
        let d = std::env::temp_dir().join("snag-folders");
        for n in ["Human  Fall Flat", "Burglin Gnomes", "Repo"] {
            std::fs::create_dir_all(d.join(n)).unwrap();
        }
        assert_eq!(existing_folder(&d, "Human: Fall Flat"), "Human  Fall Flat");
        assert_eq!(existing_folder(&d, "Burglin' Gnomes"), "Burglin Gnomes");
        assert_eq!(existing_folder(&d, "R.E.P.O."), "Repo");
        assert_eq!(existing_folder(&d, "What: is/this?"), "What isthis");
        assert_eq!(existing_folder(&d, ".."), "Desktop");
    }
}
