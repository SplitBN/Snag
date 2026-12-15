use crate::config::Device;
use crate::util::{fault, from_wide};
use windows::core::PCWSTR;
use windows::Win32::Devices::Display::*;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::core::BOOL;

/// "Microphone (2- HyperX Quadcast)" and "Microphone (HyperX Quadcast)" are the same mic.
fn plain(name: &str) -> String {
    let mut out = String::new();
    for (i, part) in name.split('(').enumerate() {
        if i > 0 { out.push('(') }
        let digits = part.chars().take_while(|c| c.is_ascii_digit()).count();
        out.push_str(if digits > 0 && part[digits..].starts_with("- ") { &part[digits + 2..] } else { part });
    }
    out.trim().to_lowercase()
}

pub fn enumerator() -> windows::core::Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

pub fn describe(d: &IMMDevice) -> windows::core::Result<Device> {
    unsafe {
        let raw = d.GetId()?;
        let id = raw.to_string().unwrap_or_default();
        CoTaskMemFree(Some(raw.0 as _));
        let name = d.OpenPropertyStore(STGM_READ)?.GetValue(&PKEY_Device_FriendlyName)?.to_string();
        Ok(Device { id, name })
    }
}

pub fn mics() -> Vec<Device> {
    let list = || -> windows::core::Result<Vec<Device>> {
        unsafe {
            let c = enumerator()?.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
            Ok((0..c.GetCount()?).filter_map(|i| describe(&c.Item(i).ok()?).ok()).collect())
        }
    };
    list().unwrap_or_default()
}

/// Find exactly the mic that was chosen. Never returns a different one.
pub fn find_mic(want: &Device) -> Option<IMMDevice> {
    if fault("mic") {
        return None;
    }
    unsafe {
        let c = enumerator().ok()?.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE).ok()?;
        let all: Vec<_> = (0..c.GetCount().ok()?).filter_map(|i| { let d = c.Item(i).ok()?; Some((describe(&d).ok()?, d)) }).collect();
        all.iter().find(|(x, _)| x.id == want.id)
            .or_else(|| all.iter().find(|(x, _)| plain(&x.name) == plain(&want.name)))
            .map(|(_, d)| d.clone())
    }
}

#[derive(Clone)]
pub struct Monitor { pub dev: Device, pub handle: isize, pub rect: RECT, pub primary: bool }

pub fn monitors() -> Vec<Monitor> {
    unsafe extern "system" fn add(h: HMONITOR, _: HDC, _: *mut RECT, l: LPARAM) -> BOOL {
        (*(l.0 as *mut Vec<HMONITOR>)).push(h);
        true.into()
    }
    let names = monitor_names();
    let mut hs: Vec<HMONITOR> = vec![];
    unsafe { let _ = EnumDisplayMonitors(None, None, Some(add), LPARAM(&mut hs as *mut _ as isize)); }
    let mut out: Vec<Monitor> = hs.into_iter().filter_map(|h| unsafe {
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(h, &mut mi as *mut _ as *mut MONITORINFO).as_bool() { return None }
        let gdi = from_wide(&mi.szDevice);
        let dev = names.iter().find(|n| n.0 == gdi).map(|n| n.1.clone())
            .unwrap_or(Device { id: gdi.clone(), name: gdi.trim_start_matches("\\\\.\\").to_string() });
        Some(Monitor { dev, handle: h.0 as isize, rect: mi.monitorInfo.rcMonitor, primary: mi.monitorInfo.dwFlags & 1 != 0 })
    }).collect();
    out.sort_by_key(|m| (!m.primary, m.rect.left));
    out
}

fn monitor_names() -> Vec<(String, Device)> {
    unsafe {
        let (mut np, mut nm) = (0, 0);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).is_err() { return vec![] }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None).is_err() { return vec![] }
        paths.iter().take(np as usize).map(|p| {
            let mut s = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            s.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            s.header.size = std::mem::size_of_val(&s) as u32;
            s.header.adapterId = p.sourceInfo.adapterId;
            s.header.id = p.sourceInfo.id;
            DisplayConfigGetDeviceInfo(&mut s.header);
            let mut t = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            t.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            t.header.size = std::mem::size_of_val(&t) as u32;
            t.header.adapterId = p.targetInfo.adapterId;
            t.header.id = p.targetInfo.id;
            DisplayConfigGetDeviceInfo(&mut t.header);
            let name = from_wide(&t.monitorFriendlyDeviceName);
            (from_wide(&s.viewGdiDeviceName), Device { id: from_wide(&t.monitorDevicePath), name: if name.is_empty() { "Built-in display".into() } else { name } })
        }).collect()
    }
}

pub fn find_monitor(want: &Option<Device>) -> Option<Monitor> {
    let all = monitors();
    match want {
        None => all.into_iter().find(|m| m.primary),
        Some(w) => all.iter().find(|m| m.dev.id == w.id).cloned()
            .or_else(|| { let same: Vec<_> = all.iter().filter(|m| m.dev.name == w.name).collect(); if same.len() == 1 { Some(same[0].clone()) } else { None } }),
    }
}

#[allow(dead_code)]
pub fn pcw(v: &[u16]) -> PCWSTR { PCWSTR(v.as_ptr()) }

#[cfg(test)]
mod tests {
    use super::plain;
    #[test]
    fn replugged_names_match() {
        assert_eq!(plain("Microphone (2- HyperX Quadcast)"), plain("Microphone (HyperX Quadcast)"));
        assert_ne!(plain("Microphone (Razer Nari Essential)"), plain("Microphone (HyperX Quadcast)"));
    }
}
