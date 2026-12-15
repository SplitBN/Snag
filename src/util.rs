use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::SystemInformation::GetLocalTime;

pub type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Monotonic time in 100 ns units. Same clock WASAPI and Windows.Graphics.Capture stamp with.
pub fn now() -> i64 {
    static FREQ: OnceLock<i64> = OnceLock::new();
    let f = *FREQ.get_or_init(|| unsafe {
        let mut f = 0;
        let _ = QueryPerformanceFrequency(&mut f);
        f.max(1)
    });
    let mut c = 0;
    unsafe { let _ = QueryPerformanceCounter(&mut c); }
    (c as i128 * 10_000_000 / f as i128) as i64
}

pub const SEC: i64 = 10_000_000;

/// SNAG_HOME gives tests their own config, pipe and mutex so they never touch the real install.
pub fn home() -> PathBuf {
    let p = match std::env::var_os("SNAG_HOME") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("Snag"),
    };
    let _ = std::fs::create_dir_all(&p);
    p
}

pub fn instance() -> String {
    if std::env::var_os("SNAG_HOME").is_some() { "snag-test".into() } else { "snag".into() }
}

/// Test copies can be told to lose a device by creating a file in their home folder.
pub fn fault(what: &str) -> bool {
    instance() != "snag" && home().join(format!("fault-{what}")).exists()
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub fn from_wide(w: &[u16]) -> String {
    String::from_utf16_lossy(&w[..w.iter().position(|c| *c == 0).unwrap_or(w.len())])
}

/// (year, month, day, hour, minute, second)
pub fn local_time() -> (u16, u16, u16, u16, u16, u16) {
    let t = unsafe { GetLocalTime() };
    (t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

pub fn log(msg: &str) {
    static LOCK: Mutex<()> = Mutex::new(());
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = home().join("snag.log");
    if std::fs::metadata(&path).map(|m| m.len() > 1_000_000).unwrap_or(false) {
        let _ = std::fs::rename(&path, home().join("snag.old.log"));
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let (y, mo, d, h, mi, s) = local_time();
        let _ = writeln!(f, "{y}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}  {msg}");
    }
}

#[macro_export]
macro_rules! logf { ($($t:tt)*) => { $crate::util::log(&format!($($t)*)) } }
