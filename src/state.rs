use crate::config::Config;
use crate::hub::Hub;
use std::collections::VecDeque;
use std::sync::atomic::*;
use std::sync::{Arc, Mutex, RwLock};

/// Everything the threads share.
pub struct State {
    pub hub: Arc<Hub>,
    cfg: RwLock<Arc<Config>>,
    /// Bumped when settings change so the capture threads start over with the new ones.
    pub video_gen: AtomicU32,
    pub audio_gen: AtomicU32,
    pub video: Mutex<Health>,
    pub mic: Mutex<Health>,
    pub system: Mutex<Health>,
    pub discord: Mutex<Health>,
    /// Main process of the Discord being recorded on its own track, 0 if it isn't running.
    pub discord_pid: AtomicU32,
    /// Volume correction each source got last time, in dB.
    pub last_fix: Mutex<[f32; 3]>,
    pub frames: AtomicU64,
    pub dropped: AtomicU64,
    /// Times the screen capture was reopened to check it was still alive.
    pub reopened: AtomicU64,
    pub size: Mutex<(u32, u32)>,
    /// When the mic went away, 0 if it's there.
    pub mic_gone_since: AtomicI64,
    /// When the mic last came back, 0 if it never left.
    pub mic_back_at: AtomicI64,
    /// (time, folder, exe) of what was on the recorded monitor, twice a second.
    pub seen: Mutex<VecDeque<(i64, String, String)>>,
    pub recording_since: AtomicI64,
    pub saving: AtomicBool,
    pub clips: Mutex<Vec<Saved>>,
    pub notices: Mutex<VecDeque<Notice>>,
    pub hotkey_note: Mutex<String>,
    pub extras: Mutex<Vec<Arc<Extra>>>,
    pub quit: AtomicBool,
}

/// One extra monitor being kept in replay. Sound comes from the main buffer.
pub struct Extra {
    pub dev: crate::config::Device,
    pub hub: Arc<Hub>,
    pub video: Mutex<Health>,
    pub frames: AtomicU64,
    pub dropped: AtomicU64,
    pub reopened: AtomicU64,
    pub size: Mutex<(u32, u32)>,
    pub saving: AtomicBool,
    /// Set when the monitor was taken off the list.
    pub stop: AtomicBool,
}

impl Extra {
    pub fn new(dev: crate::config::Device, keep: u32) -> Self {
        let hub = Arc::new(Hub::default());
        hub.set_keep(keep);
        Self { dev, hub, video: Default::default(), frames: 0.into(), dropped: 0.into(), reopened: 0.into(),
            size: Default::default(), saving: false.into(), stop: false.into() }
    }
}

#[derive(Clone, Default, PartialEq)]
pub struct Health {
    pub ok: bool,
    pub text: String,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Saved {
    pub path: String,
    pub folder: String,
    pub secs: f64,
    pub bytes: u64,
    pub when: String,
    pub recording: bool,
    /// "ok", "silent", "missing" or "off"
    pub mic: String,
}

pub struct Notice {
    pub title: String,
    pub text: String,
    pub kind: Kind,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Good,
    Info,
    /// Work in progress: stays up until the result replaces it.
    Busy,
    Bad,
}

impl State {
    pub fn new(cfg: Config) -> Self {
        let hub = Arc::new(Hub::default());
        hub.set_keep(cfg.clip_secs);
        Self {
            hub,
            cfg: RwLock::new(Arc::new(cfg)),
            video_gen: 0.into(),
            audio_gen: 0.into(),
            video: Default::default(),
            mic: Default::default(),
            system: Default::default(),
            discord: Default::default(),
            discord_pid: 0.into(),
            last_fix: Default::default(),
            frames: 0.into(),
            dropped: 0.into(),
            reopened: 0.into(),
            size: Default::default(),
            mic_gone_since: 0.into(),
            mic_back_at: 0.into(),
            seen: Default::default(),
            recording_since: 0.into(),
            saving: false.into(),
            clips: Mutex::new(load_clips()),
            notices: Default::default(),
            hotkey_note: Default::default(),
            extras: Default::default(),
            quit: false.into(),
        }
    }

    pub fn cfg(&self) -> Arc<Config> {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn put_cfg(&self, c: Config) {
        *self.cfg.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(c)
    }

    pub fn notify(&self, kind: Kind, title: impl Into<String>, text: impl Into<String>) {
        let n = Notice { title: title.into(), text: text.into(), kind };
        crate::logf!("notice: {} / {}", n.title, n.text);
        if let Ok(mut q) = self.notices.lock() {
            q.push_back(n)
        }
        crate::app::wake()
    }

    pub fn add_clip(&self, c: Saved) {
        if let Ok(mut v) = self.clips.lock() {
            v.insert(0, c);
            v.truncate(40);
            let _ = std::fs::write(crate::util::home().join("clips.json"), serde_json::to_string(&*v).unwrap_or_default());
        }
    }
}

fn load_clips() -> Vec<Saved> {
    std::fs::read_to_string(crate::util::home().join("clips.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Returns true if this changed anything.
pub fn set(h: &Mutex<Health>, ok: bool, text: &str) -> bool {
    let mut g = h.lock().unwrap_or_else(|e| e.into_inner());
    if g.ok == ok && g.text == text {
        return false;
    }
    *g = Health { ok, text: text.into() };
    true
}
