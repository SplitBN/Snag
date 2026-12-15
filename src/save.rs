//! Turns buffered packets into files.

use crate::config::Config;
use crate::games;
use crate::hub::*;
use crate::mix::{self, Level};
use crate::mp4::{self, Run, Sample, Track};
use crate::state::{Extra, Kind, Saved, State};
use crate::util::{local_time, now, Res, SEC};
use std::fs::File;
use std::io::{BufWriter, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::{mpsc, Arc};
use std::time::Duration;

const NAMES: [&str; TRACKS + 1] = ["", "System sounds", "Discord", "Microphone", "Mixed"];
const IN_PROGRESS: &str = "Recording in progress ";
/// Stop was pressed and the file is being finished.
static STOPPING: AtomicBool = AtomicBool::new(false);

/// Which buffer tracks go in the file, in order. The combined track is added in front of these,
/// because players that only play one audio track play the first.
fn layout(mic: bool) -> Vec<usize> {
    if mic { vec![VIDEO, SYSTEM, DISCORD, MIC] } else { vec![VIDEO, SYSTEM, DISCORD] }
}

fn describe(kind: usize, fmt: &VideoFormat, first: bool, skip: u32) -> Track {
    Track {
        kind: if kind == VIDEO { mp4::Kind::Video { w: fmt.w, h: fmt.h, sps: fmt.sps.clone(), pps: fmt.pps.clone() } } else { mp4::Kind::Audio },
        name: NAMES[kind],
        skip,
        default_on: kind == VIDEO || first,
    }
}

fn units(t: i64, scale: u32) -> i64 {
    (t as i128 * scale as i128 + SEC as i128 / 2).div_euclid(SEC as i128) as i64
}

/// Packets of one track with their durations. `next` is the packet after the last one, if known.
fn samples(p: &[Packet], next: Option<&Packet>, t0: i64, scale: u32, fallback: u32) -> Vec<Sample> {
    let at = |p: &Packet| units(p.pts - t0, scale);
    (0..p.len())
        .map(|i| {
            let dur = p.get(i + 1).or(next).map(|n| (at(n) - at(&p[i])).max(1) as u32).unwrap_or(fallback);
            // Audio blocks are always 1024 long; absorb the ±1 from rounding times.
            let dur = if scale == mp4::AUDIO_SCALE && dur.abs_diff(1024) <= 1 { 1024 } else { dur };
            Sample { size: p[i].data.len() as u32, dur, key: p[i].key }
        })
        .collect()
}

fn fallback(kind: usize, fps: u32) -> u32 {
    if kind == VIDEO { mp4::VIDEO_SCALE / fps.max(1) } else { 1024 }
}

/// How far into its first packet an audio track has to start to line up with the video.
fn skip(first: Option<&Packet>, t0: i64) -> u32 {
    first.map(|p| units(t0 - p.pts, mp4::AUDIO_SCALE).max(0) as u32).unwrap_or(0)
}

pub fn clip(st: &Arc<State>) {
    clip_of(st, None)
}

/// Save a clip of extra monitor number `n` in the settings' list.
pub fn clip_screen(st: &Arc<State>, n: usize) {
    let Some(id) = st.cfg().screens.get(n).map(|s| s.monitor.id.clone()) else { return };
    let e = st.extras.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|e| e.dev.id == id).cloned();
    match e {
        Some(e) => clip_of(st, Some(e)),
        None => st.notify(Kind::Bad, "Clip not saved", "That monitor isn't being recorded yet."),
    }
}

fn clip_of(st: &Arc<State>, extra: Option<Arc<Extra>>) {
    if !st.cfg().replay {
        st.notify(Kind::Bad, "Replay is off", "Turn it on in Snag to save clips.");
        return;
    }
    let pressed = now();
    let busy = extra.as_ref().map(|e| &e.saving).unwrap_or(&st.saving);
    if busy.swap(true, SeqCst) {
        return;
    }
    let of = extra.as_ref().map(|e| format!(" of {}", e.dev.name)).unwrap_or_default();
    st.notify(Kind::Busy, format!("Saving clip{of}"), format!("Last {} s", st.cfg().clip_secs));
    let st = st.clone();
    std::thread::spawn(move || {
        com();
        let r = clip_now(&st, pressed, extra.as_ref());
        extra.as_ref().map(|e| &e.saving).unwrap_or(&st.saving).store(false, SeqCst);
        match r {
            Ok(c) => {
                let what = format!("{} · {:.0} s", c.folder, c.secs);
                match c.mic.as_str() {
                    "missing" => st.notify(Kind::Bad, "Clip saved, but your mic was disconnected", what),
                    "silent" => st.notify(Kind::Info, "Clip saved, mic was silent", what),
                    _ => st.notify(Kind::Good, format!("Clip{of} saved"), what),
                }
                st.add_clip(c);
            }
            Err(e) => st.notify(Kind::Bad, "Clip not saved", e.to_string()),
        }
    });
}

fn clip_now(st: &State, pressed: i64, extra: Option<&Arc<Extra>>) -> Res<Saved> {
    let cfg = st.cfg();
    let from = pressed - cfg.clip_secs as i64 * SEC;
    let pics = extra.map(|e| &e.hub).unwrap_or(&st.hub);
    // Audio runs up to a quarter second behind, so wait for it to reach the key press.
    for _ in 0..40 {
        if pics.latest(VIDEO) >= pressed && [SYSTEM, DISCORD, MIC].iter().all(|t| st.hub.latest(*t) >= pressed) {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let snap = st.hub.snapshot_with(pics, from, pressed).ok_or("Nothing recorded yet. Try again in a few seconds.")?;
    let t0 = snap.q[VIDEO][0].pts;
    let secs = (snap.q[VIDEO].last().unwrap().pts - t0) as f64 / SEC as f64;
    if secs < 0.5 {
        return Err("Nothing recorded yet. Try again in a few seconds.".into());
    }

    let mut q: Vec<(usize, &[Packet])> = layout(cfg.mic.is_some()).into_iter().map(|k| (k, &snap.q[k][..])).filter(|(_, p)| !p.is_empty()).collect();
    let mixed = combined(st, &cfg, &q).unwrap_or_else(|e| {
        crate::logf!("combined track: {e}");
        vec![]
    });
    if !mixed.is_empty() {
        q.insert(1, (MIXED, &mixed))
    }
    let tracks: Vec<Track> =
        q.iter().enumerate().map(|(i, (k, p))| describe(*k, &snap.fmt, i == 1, if *k == VIDEO { 0 } else { skip(p.first(), t0) })).collect();

    // Half-second runs of each track in turn, so players can stream from disk without seeking.
    let mut runs = vec![];
    let mut at = vec![0usize; q.len()];
    let mut edge = t0;
    while q.iter().zip(&at).any(|((_, p), a)| *a < p.len()) {
        edge += SEC / 2;
        for (i, (k, q)) in q.iter().enumerate() {
            let end = at[i] + q[at[i]..].iter().take_while(|p| p.pts < edge).count();
            if end > at[i] {
                let part = &q[at[i]..end];
                runs.push(Run {
                    track: i,
                    samples: samples(part, q.get(end), t0, tracks[i].scale(), fallback(*k, cfg.fps)),
                    data: part.iter().map(|p| &p.data[..]).collect(),
                });
                at[i] = end;
            }
        }
    }

    let folder = games::dominant(st, t0, pressed);
    let (path, folder) = target(&cfg.save_dir, &folder, extra.map(|e| e.dev.name.as_str()))?;
    let tmp = path.with_extension("saving");
    let write = || -> Res<u64> {
        let mut w = BufWriter::with_capacity(4 << 20, File::create(&tmp)?);
        mp4::write_clip(&mut w, &tracks, &runs)?;
        let f = w.into_inner().map_err(|e| e.into_error())?;
        f.sync_all()?;
        Ok(f.metadata()?.len())
    };
    let bytes = write().map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e
    })?;
    std::fs::rename(&tmp, &path)?;
    let mic = mic_verdict(st, t0, pressed);
    crate::logf!("saved {} ({secs:.1} s, {} MB, mic {mic}) in {} ms", path.display(), bytes >> 20, (now() - pressed) / 10_000);
    Ok(saved(&path, folder, secs, bytes, false, mic))
}

/// Threads that touch Windows' audio codecs need this first.
fn com() {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
}

fn combined(st: &State, cfg: &Config, q: &[(usize, &[Packet])]) -> Res<Vec<Packet>> {
    let mut levels: [Vec<Level>; 3] = Default::default();
    for (k, p) in &q[1..] {
        levels[k - 1] = p.iter().map(|p| p.level).collect()
    }
    let g = volumes(st, cfg, &levels);
    let mut out = vec![];
    let src = q[1..].iter().map(|(k, p)| (mix::from_packets(p), g[k - 1])).collect();
    mix::mix(src, |d, t| {
        out.push(Packet { data: d.into(), pts: t, key: true, level: Level::default() });
        Ok(())
    })?;
    Ok(out)
}

fn volumes(st: &State, cfg: &Config, l: &[Vec<Level>; 3]) -> [f32; 3] {
    mix::gains(cfg, [&l[0], &l[1], &l[2]], &mut st.last_fix.lock().unwrap_or_else(|e| e.into_inner()))
}

/// The combined track of a recording, made by reading its sound back from the file. The right
/// volumes are only known once it's over.
fn combine_recording(st: &State, cfg: &Config, file: &mut mp4::Recorder<BufWriter<File>>, path: &Path, order: &[usize], first: &[i64; TRACKS], levels: &[Vec<Level>; 3], t0: i64) -> Res<()> {
    let g = volumes(st, cfg, levels);
    let mut src: Vec<(mix::Feed, f32)> = vec![];
    for (i, k) in order.iter().enumerate().skip(1) {
        let mut f = std::io::BufReader::with_capacity(1 << 16, File::open(path)?);
        let (mut samples, start) = (0i64, first[*k]);
        let mut pos = 0;
        src.push((
            Box::new(file.packets(i).into_iter().map(move |(at, n, dur)| {
                f.seek_relative(at as i64 - pos)?;
                let mut d = vec![0; n as usize];
                f.read_exact(&mut d)?;
                pos = at as i64 + n as i64;
                let t = start + samples * SEC / mp4::AUDIO_SCALE as i64;
                samples += dur as i64;
                Ok((t, d.into()))
            })),
            g[k - 1],
        ));
    }
    let (mut data, mut sizes, mut times) = (vec![], vec![], vec![]);
    mix::mix(src, |d, t| {
        data.extend_from_slice(&d);
        sizes.push(d.len() as u32);
        times.push(units(t - t0, mp4::AUDIO_SCALE));
        Ok(())
    })?;
    let Some(at) = times.first().copied() else { return Ok(()) };
    let samples: Vec<Sample> = (0..sizes.len())
        .map(|i| {
            let dur = times.get(i + 1).map_or(1024, |n| (n - times[i]).max(1) as u32);
            Sample { size: sizes[i], dur: if dur.abs_diff(1024) <= 1 { 1024 } else { dur }, key: true }
        })
        .collect();
    let track = Track { kind: mp4::Kind::Audio, name: NAMES[MIXED], skip: (-at).max(0) as u32, default_on: true };
    Ok(file.add_track(track, &samples, &data)?)
}

fn saved(path: &Path, folder: String, secs: f64, bytes: u64, recording: bool, mic: &str) -> Saved {
    let (y, mo, d, h, mi, _) = local_time();
    Saved { path: path.display().to_string(), folder, secs, bytes, when: format!("{y}-{mo:02}-{d:02} {h:02}:{mi:02}"), recording, mic: mic.into() }
}

fn mic_verdict(st: &State, from: i64, to: i64) -> &'static str {
    let gone = st.mic_gone_since.load(SeqCst);
    if st.cfg().mic.is_none() {
        "off"
    } else if gone != 0 || st.mic_back_at.load(SeqCst) > from {
        "missing"
    } else if st.hub.loudest(MIC - 1, from, to) < 0.0002 {
        "silent"
    } else {
        "ok"
    }
}

/// Where the next file goes, creating the game's folder. Falls back to the Videos folder
/// rather than losing the clip if the chosen drive is gone.
/// `screen` names the extra monitor a clip is of, so it can't be mistaken for the main one.
fn target(dir: &str, folder: &str, screen: Option<&str>) -> Res<(PathBuf, String)> {
    let make = |root: &Path| -> std::io::Result<(PathBuf, String)> {
        let name = games::existing_folder(root, folder);
        let d = root.join(&name);
        std::fs::create_dir_all(&d)?;
        let (y, mo, da, h, mi, s) = local_time();
        let mut stem = format!("{name} {y}.{mo:02}.{da:02} - {h:02}.{mi:02}.{s:02}");
        if let Some(m) = screen {
            let m: String = m.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c }).collect();
            stem = format!("{stem} [{}]", m.trim());
        }
        let free = (1..).map(|n| d.join(if n == 1 { format!("{stem}.mp4") } else { format!("{stem} ({n}).mp4") })).find(|p| !p.exists() && !p.with_extension("saving").exists());
        Ok((free.unwrap(), name))
    };
    match make(Path::new(dir)) {
        Ok(x) => Ok(x),
        Err(e) => {
            crate::logf!("can't write to {dir}: {e}");
            let spare = PathBuf::from(std::env::var("USERPROFILE")?).join("Videos").join("Snag");
            Ok(make(&spare)?)
        }
    }
}

pub fn toggle_recording(st: &Arc<State>) {
    if st.recording_since.load(SeqCst) != 0 {
        // Sound arrives slightly after picture, so let it catch up before closing the file.
        if STOPPING.swap(true, SeqCst) {
            return;
        }
        st.notify(Kind::Busy, "Saving recording", clock((now() - st.recording_since.load(SeqCst)) as f64 / SEC as f64));
        let st = st.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            st.hub.detach();
        });
        return;
    }
    if st.recording_since.compare_exchange(0, now(), SeqCst, SeqCst).is_err() {
        return;
    }
    let st = st.clone();
    std::thread::spawn(move || {
        com();
        let began = now();
        let r = record(&st);
        st.hub.detach();
        let gone = st.recording_since.swap(0, SeqCst);
        STOPPING.store(false, SeqCst);
        match r {
            Ok(mut c) => {
                if c.mic == "ok" && st.mic_back_at.load(SeqCst) > gone.min(began) {
                    c.mic = "missing".into()
                }
                st.notify(if c.mic == "missing" { Kind::Bad } else { Kind::Good }, "Recording saved", format!("{} · {}", c.folder, clock(c.secs)));
                st.add_clip(c)
            }
            Err(e) => st.notify(Kind::Bad, "Recording problem", e.to_string()),
        }
    });
}

pub fn clock(s: f64) -> String {
    let s = s as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

fn record(st: &Arc<State>) -> Res<Saved> {
    let cfg = st.cfg();
    let (tx, rx) = mpsc::channel();
    let mut fmt = None;
    for _ in 0..100 {
        fmt = st.hub.attach(tx.clone());
        if fmt.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(tx);
    let fmt = fmt.ok_or("The screen couldn't be captured, so nothing was recorded.")?;
    st.notify(Kind::Info, "Recording", "Press the record key again to stop.");

    let mut root = PathBuf::from(&cfg.save_dir);
    if std::fs::create_dir_all(&root).is_err() {
        root = PathBuf::from(std::env::var("USERPROFILE")?).join("Videos").join("Snag");
        std::fs::create_dir_all(&root)?;
    }
    let (y, mo, d, h, mi, s) = local_time();
    let tmp = root.join(format!("{IN_PROGRESS}{y}.{mo:02}.{d:02} - {h:02}.{mi:02}.{s:02}.mp4"));
    let order = layout(cfg.mic.is_some());
    let mut first = [0i64; TRACKS];
    let mut levels: [Vec<Level>; 3] = Default::default();
    let mut q: [Vec<Packet>; TRACKS] = Default::default();
    let mut file: Option<mp4::Recorder<BufWriter<File>>> = None;
    let mut tracks: Vec<Track> = vec![];
    let (mut t0, mut end) = (0i64, 0i64);
    let mut failed = None;
    loop {
        let ev = rx.recv();
        let stop = !matches!(ev, Ok(Event::Packet(..)));
        let mut flush = stop;
        if let Ok(Event::Packet(k, p)) = ev {
            if k == VIDEO {
                if t0 == 0 {
                    t0 = p.pts
                }
                end = p.pts;
                flush = p.key && q[VIDEO].len() > 1;
            }
            if first[k] == 0 {
                first[k] = p.pts
            }
            if k != VIDEO {
                levels[k - 1].push(p.level)
            }
            q[k].push(p);
        }
        if !flush || q[VIDEO].is_empty() {
            if stop { break } else { continue }
        }
        // Hold the newest packet of each track back: its length is only known once the next arrives.
        let mut step = || -> Res<()> {
            if file.is_none() {
                tracks = order.iter().enumerate().map(|(i, k)| describe(*k, &fmt, i == 1, if *k == VIDEO { 0 } else { skip(q[*k].first(), t0) })).collect();
                file = Some(mp4::Recorder::new(BufWriter::with_capacity(1 << 20, File::create(&tmp)?), tracks.clone())?);
            }
            let runs: Vec<Run> = order.iter().enumerate().filter_map(|(i, k)| {
                let n = if stop { q[*k].len() } else { q[*k].len().saturating_sub(1) };
                (n > 0).then(|| Run {
                    track: i,
                    samples: samples(&q[*k][..n], q[*k].get(n), t0, tracks[i].scale(), fallback(*k, cfg.fps)),
                    data: q[*k][..n].iter().map(|p| &p.data[..]).collect(),
                })
            }).collect();
            file.as_mut().unwrap().fragment(&runs)?;
            Ok(())
        };
        if let Err(e) = step() {
            failed = Some(e);
            break;
        }
        for k in &order {
            let n = if stop { q[*k].len() } else { q[*k].len().saturating_sub(1) };
            q[*k].drain(..n);
        }
        if stop {
            break;
        }
    }
    st.hub.detach();
    let mut file = file.ok_or("Recording was too short to save.")?;
    if let Some(e) = failed {
        // Likely a full or missing drive. The fragments already on disk are playable as they are.
        return Err(format!("Stopped early ({e}). What was recorded is in {}", tmp.display()).into());
    }
    let began = now();
    if let Err(e) = combine_recording(st, &cfg, &mut file, &tmp, &order, &first, &levels, t0) {
        crate::logf!("combined track: {e}")
    }
    crate::logf!("combined track took {} ms", (now() - began) / 10_000);
    let w = file.finish()?;
    let f = w.into_inner().map_err(|e| e.into_error())?;
    f.sync_all()?;
    let bytes = f.metadata()?.len();
    drop(f);
    let folder = games::dominant(st, t0, end);
    let (path, folder) = target(&root.display().to_string(), &folder, None)?;
    std::fs::rename(&tmp, &path)?;
    let secs = (end - t0) as f64 / SEC as f64;
    crate::logf!("recorded {} ({secs:.0} s, {} MB)", path.display(), bytes >> 20);
    let mic = if cfg.mic.is_none() { "off" } else if st.mic_gone_since.load(SeqCst) != 0 { "missing" } else { "ok" };
    Ok(saved(&path, folder, secs, bytes, true, mic))
}

/// Recordings cut off by a crash or power loss are still playable; give them a proper name.
pub fn recover(st: &State) {
    let dir = PathBuf::from(&st.cfg().save_dir);
    let Ok(list) = std::fs::read_dir(&dir) else { return };
    for e in list.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if let Some(rest) = name.strip_prefix(IN_PROGRESS) {
            let d = dir.join("Desktop");
            let _ = std::fs::create_dir_all(&d);
            let to = d.join(format!("Recovered {rest}"));
            if !to.exists() && std::fs::rename(e.path(), &to).is_ok() {
                st.notify(Kind::Info, "Recovered a recording", to.display().to_string())
            }
        }
    }
}
