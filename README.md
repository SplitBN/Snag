# Snag

Instant replay and screen recording for Windows. One small program, no accounts, nothing online.

## Install

1. Download `snag.exe` from [Releases](../../releases/latest).
2. Double-click it. It installs itself to `%LOCALAPPDATA%\Programs\Snag`, adds a Start menu entry,
   starts with Windows and opens its settings. Running a newer download later updates it.
3. Windows may warn that the app is from an unknown publisher (it isn't code-signed):
   **More info → Run anyway**.

Default keys: **Alt+F8** saves the last 45 s, **Alt+F7** starts/stops recording. Clips go to
`Videos\Clips\<game>`. Everything can be changed in the window (tray icon → open).

Got more than one monitor? Under **More monitors**, add one and give it its own key. Snag then keeps
a replay of it too, and that key saves a clip of that monitor (same sound as the main clip, with
the monitor's name at the end of the file name). Recording is always of the main monitor.

Needs Windows 10 2004 or newer, a graphics card with a hardware H.264 encoder (NVIDIA, AMD or Intel)
and WebView2 (built into Windows 11). Only tested on an NVIDIA card so far.

To remove it: `snag.exe --uninstall`. Clips and settings are left alone.

## Building

    cargo build --release
    target\release\snag.exe --install      (or --uninstall)

- `--background` is the recorder: tray icon, hotkeys, replay buffer. `--window` is the settings
  window, a separate process that talks to it over a pipe, so a frozen window can't stop a clip.
- Settings, log and clip list live in `%LOCALAPPDATA%\Snag`. Check `snag.log` first if something's off.
- Set `SNAG_HOME` to a folder to run a test copy beside the real one. Creating `fault-mic` or
  `fault-screen` in that folder makes the test copy lose that device. `SNAG_DISCORD=some.exe`
  makes a test copy treat that program as Discord.
- Open `ui/index.html` through any local web server to work on the window with sample data.

Files have four audio tracks: Mixed (what players play), System sounds, Discord, Microphone. The last
three are untouched. If Windows can't separate programs, Discord stays in System sounds.

| File | Job |
|---|---|
| `video.rs`, `encoder.rs` | screen capture to hardware H.264, all on the GPU |
| `audio.rs` | game sound, Discord and mic, each kept as one unbroken track |
| `mix.rs` | the combined track, made at save time with one volume per source for the whole file |
| `hub.rs` | the replay buffer (one per monitor for pictures, sound only in the main one) |
| `save.rs`, `mp4.rs` | writing clips and crash-safe recordings |
| `games.rs` | which folder a clip belongs in |
| `app.rs` | tray, hotkeys, popups, watchdog |
