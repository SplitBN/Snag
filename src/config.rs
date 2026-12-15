use crate::util::home;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub struct Key { pub ctrl: bool, pub alt: bool, pub shift: bool, pub vk: u16 }

/// A device remembered by name as well as ID, because Windows hands out new IDs after a replug.
#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub struct Device { pub id: String, pub name: String }

/// Another monitor kept in replay alongside the main one, with its own clip key.
#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub struct Screen { pub monitor: Device, pub key: Key }

pub const MAX_SCREENS: usize = 8;

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
#[serde(default)]
pub struct Config {
    pub replay: bool,
    pub clip_key: Key,
    pub record_key: Key,
    /// None = whichever monitor is the main one.
    pub monitor: Option<Device>,
    pub clip_secs: u32,
    pub mbps: u32,
    pub fps: u32,
    /// Output height, 0 = same as the monitor.
    pub height: u32,
    /// None = don't record a mic.
    pub mic: Option<Device>,
    /// Levels in the combined track. The separate tracks are always saved untouched.
    pub mic_volume: u32,
    pub discord_volume: u32,
    pub game_volume: u32,
    /// Bring each clip's mic, Discord and game to the same levels first.
    pub balance: bool,
    pub save_dir: String,
    pub autostart: bool,
    pub sounds: bool,
    pub popups: bool,
    /// exe file name (lower case) -> folder name
    pub folders: BTreeMap<String, String>,
    /// More monitors to keep in replay, each saved with its own key.
    pub screens: Vec<Screen>,
}

impl Default for Config {
    fn default() -> Self {
        let videos = std::env::var("USERPROFILE").unwrap_or_default() + "\\Videos\\Clips";
        Self {
            replay: true,
            clip_key: Key { ctrl: false, alt: true, shift: false, vk: 0x77 },
            record_key: Key { ctrl: false, alt: true, shift: false, vk: 0x76 },
            monitor: None, clip_secs: 45, mbps: 45, fps: 60, height: 0,
            mic: None, mic_volume: 100, discord_volume: 100, game_volume: 100, balance: true,
            save_dir: videos, autostart: true, sounds: true, popups: true,
            folders: BTreeMap::new(),
            screens: vec![],
        }
    }
}

impl Config {
    pub fn load() -> Option<Self> {
        let s = std::fs::read_to_string(home().join("config.json")).ok()?;
        match serde_json::from_str::<Self>(&s) {
            Ok(c) => Some(c.sane()),
            Err(e) => {
                crate::logf!("config.json unreadable ({e}); keeping a copy and using defaults");
                let _ = std::fs::copy(home().join("config.json"), home().join("config.bad.json"));
                None
            }
        }
    }
    pub fn save(&self) -> std::io::Result<()> {
        let tmp = home().join("config.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self).unwrap())?;
        std::fs::rename(tmp, home().join("config.json"))
    }
    pub fn sane(mut self) -> Self {
        self.clip_secs = self.clip_secs.clamp(5, 600);
        self.mbps = self.mbps.clamp(2, 150);
        self.fps = self.fps.clamp(24, 144);
        for v in [&mut self.mic_volume, &mut self.discord_volume, &mut self.game_volume] { *v = (*v).min(200) }
        if self.height != 0 { self.height = self.height.clamp(480, 2160) }
        let mut seen = vec![];
        self.screens.retain(|s| { let new = !seen.contains(&s.monitor.id); seen.push(s.monitor.id.clone()); new });
        self.screens.truncate(MAX_SCREENS);
        self
    }
}
