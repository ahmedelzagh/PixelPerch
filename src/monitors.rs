//! Monitor enumeration (Win32) plus pure monitor selection and fullscreen detection.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, MONITORINFOF_PRIMARY, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{BOOL, w};

use crate::config::FollowMode;
use crate::layout::RectI;
use crate::log;

static DPI_CACHE: OnceLock<Mutex<HashMap<String, f32>>> = OnceLock::new();

/// All connected monitors with their full rectangles and DPI scale.
pub fn enumerate() -> Vec<MonitorInfo> {
    unsafe extern "system" fn collect(h: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        let list = unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) };
        list.push(h);
        BOOL(1)
    }
    let mut handles: Vec<HMONITOR> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(collect), LPARAM(&mut handles as *mut _ as isize));
    }
    handles.into_iter().filter_map(info_for).collect()
}

/// Monitor info for one HMONITOR; `None` if Windows can't describe it.
/// The work area of the monitor whose rectangle is `screen`, as it is now
/// (bars along its edges left out); `None` when Windows can't say.
pub fn work_area(screen: RectI) -> Option<RectI> {
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromRect};
    let r = RECT { left: screen.left, top: screen.top, right: screen.right, bottom: screen.bottom };
    unsafe {
        let h = MonitorFromRect(&r, MONITOR_DEFAULTTONULL);
        if h.is_invalid() {
            return None;
        }
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(h, &mut mi).as_bool() {
            return None;
        }
        let w = mi.rcWork;
        Some(RectI { left: w.left, top: w.top, right: w.right, bottom: w.bottom })
    }
}

pub fn info_for(h: HMONITOR) -> Option<MonitorInfo> {
    let (id, rect, primary) = unsafe {
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(h, &mut mi as *mut _ as *mut _).as_bool() {
            return None;
        }
        let r = mi.monitorInfo.rcMonitor;
        let name_len = mi.szDevice.iter().position(|&c| c == 0).unwrap_or(mi.szDevice.len());
        (
            String::from_utf16_lossy(&mi.szDevice[..name_len]),
            RectI { left: r.left, top: r.top, right: r.right, bottom: r.bottom },
            mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        )
    };
    let scale = scale_for_monitor(&id, rect);
    Some(MonitorInfo { id, rect, scale, primary })
}

fn scale_for_monitor(id: &str, rect: RectI) -> f32 {
    let cache = DPI_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    match cache.lock() {
        Ok(cache) => {
            if let Some(scale) = cache.get(id) {
                return *scale;
            }
        }
        Err(e) => log::debug(&format!("monitor DPI cache unavailable: {e}")),
    }

    let scale = probe_scale(rect).unwrap_or(1.0);
    match cache.lock() {
        Ok(mut cache) => {
            cache.insert(id.to_string(), scale);
        }
        Err(e) => log::debug(&format!("monitor DPI cache unavailable: {e}")),
    }
    scale
}

/// A hidden window on the monitor gives the DPI API the right awareness context.
fn probe_scale(rect: RectI) -> Option<f32> {
    let instance = match unsafe { GetModuleHandleW(None) } {
        Ok(instance) => instance,
        Err(e) => {
            log::debug(&format!("monitor DPI probe couldn't get the app instance: {e}"));
            return None;
        }
    };
    let hwnd = match unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("Static"),
            w!(""),
            WS_POPUP,
            rect.left,
            rect.top,
            1,
            1,
            None,
            None,
            Some(instance.into()),
            None,
        )
    } {
        Ok(hwnd) => hwnd,
        Err(e) => {
            log::debug(&format!("monitor DPI probe couldn't create a window: {e}"));
            return None;
        }
    };
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if let Err(e) = unsafe { DestroyWindow(hwnd) } {
        log::debug(&format!("monitor DPI probe window couldn't be destroyed: {e}"));
    }
    let scale = dpi_scale(dpi);
    if scale.is_none() {
        log::debug("monitor DPI probe returned zero");
    }
    scale
}

fn dpi_scale(dpi: u32) -> Option<f32> {
    (dpi != 0).then_some(dpi as f32 / 96.0)
}

/// Display and DPI settings can change without changing a monitor's device id.
pub fn invalidate_scale_cache() {
    let Some(cache) = DPI_CACHE.get() else {
        return;
    };
    match cache.lock() {
        Ok(mut cache) => cache.clear(),
        Err(e) => log::debug(&format!("monitor DPI cache unavailable: {e}")),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MonitorInfo {
    /// Device name, e.g. `\\.\DISPLAY1`.
    pub id: String,
    /// Full monitor rectangle (not the work area) in physical pixels.
    pub rect: RectI,
    /// DPI / 96.
    pub scale: f32,
    pub primary: bool,
}

/// Chooses the monitor for the island. Falls back to the primary, then the
/// first monitor; `None` only when there are no monitors.
pub fn pick_monitor<'a>(
    mode: FollowMode,
    fixed: Option<&str>,
    cursor_monitor: Option<&str>,
    monitors: &'a [MonitorInfo],
) -> Option<&'a MonitorInfo> {
    let by_id = |id: Option<&str>| id.and_then(|id| monitors.iter().find(|m| m.id == id));
    let preferred = match mode {
        FollowMode::Follow => by_id(cursor_monitor),
        FollowMode::Fixed => by_id(fixed),
        FollowMode::Primary => None,
    };
    preferred
        .or_else(|| monitors.iter().find(|m| m.primary))
        .or_else(|| monitors.first())
}

/// Window classes that cover the screen but are never "fullscreen apps".
const NEVER_FULLSCREEN: [&str; 4] = ["Progman", "WorkerW", "Shell_TrayWnd", "Windows.UI.Core.CoreWindow"];

/// The desktop's own window. It is behind everything, until "Show desktop"
/// lifts it before the windows that can't be minimised (games).
pub fn is_desktop(class_name: &str) -> bool {
    matches!(class_name, "Progman" | "WorkerW")
}

/// True when a window covers the whole monitor and isn't the desktop or shell.
pub fn is_fullscreen(window: RectI, monitor: RectI, class_name: &str) -> bool {
    if NEVER_FULLSCREEN.contains(&class_name) {
        return false;
    }
    window.left <= monitor.left
        && window.top <= monitor.top
        && window.right >= monitor.right
        && window.bottom >= monitor.bottom
}

/// The monitor under the mouse cursor, if any.
pub fn cursor_monitor() -> Option<MonitorInfo> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromPoint};
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    unsafe {
        let mut pt = POINT::default();
        GetCursorPos(&mut pt).ok()?;
        info_for(MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FollowMode;
    use crate::layout::RectI;

    fn mons() -> Vec<MonitorInfo> {
        vec![
            MonitorInfo { id: r"\.\DISPLAY1".into(), rect: RectI { left: 0, top: 0, right: 1920, bottom: 1080 }, scale: 1.0, primary: true },
            MonitorInfo { id: r"\.\DISPLAY2".into(), rect: RectI { left: 1920, top: 0, right: 4480, bottom: 1440 }, scale: 1.25, primary: false },
        ]
    }

    #[test]
    fn pick_monitor_falls_back_to_primary_when_fixed_missing() {
        let m = mons();
        let p = pick_monitor(FollowMode::Fixed, Some(r"\.\DISPLAY9"), None, &m).unwrap();
        assert_eq!(p.id, r"\.\DISPLAY1");
    }

    #[test]
    fn pick_monitor_fixed_uses_named_monitor() {
        let m = mons();
        assert_eq!(pick_monitor(FollowMode::Fixed, Some(r"\.\DISPLAY2"), None, &m).unwrap().id, r"\.\DISPLAY2");
    }

    #[test]
    fn pick_monitor_follow_uses_cursor_monitor() {
        let m = mons();
        assert_eq!(pick_monitor(FollowMode::Follow, None, Some(r"\.\DISPLAY2"), &m).unwrap().id, r"\.\DISPLAY2");
    }

    #[test]
    fn pick_monitor_primary_ignores_cursor() {
        let m = mons();
        assert_eq!(pick_monitor(FollowMode::Primary, None, Some(r"\.\DISPLAY2"), &m).unwrap().id, r"\.\DISPLAY1");
    }

    #[test]
    fn pick_monitor_without_primary_uses_first() {
        let mut m = mons();
        m[0].primary = false;
        assert_eq!(pick_monitor(FollowMode::Primary, None, None, &m).unwrap().id, r"\.\DISPLAY1");
    }

    #[test]
    fn pick_monitor_empty_is_none() {
        assert!(pick_monitor(FollowMode::Follow, None, Some("x"), &[]).is_none());
    }

    #[test]
    fn fullscreen_requires_full_cover_and_ignores_desktop() {
        let m = RectI { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert!(is_fullscreen(m, m, "Chrome_WidgetWin_1"));
        assert!(!is_fullscreen(m, m, "WorkerW"));
        assert!(!is_fullscreen(m, m, "Progman"));
        assert!(!is_fullscreen(RectI { bottom: 1040, ..m }, m, "Chrome_WidgetWin_1"));
        let bigger = RectI { left: -8, top: -8, right: 1928, bottom: 1088 };
        assert!(is_fullscreen(bigger, m, "UnrealWindow"));
    }

    #[test]
    fn dpi_scale_uses_the_window_dpi_as_a_fraction_of_96() {
        assert_eq!(dpi_scale(120), Some(1.25));
        assert_eq!(dpi_scale(96), Some(1.0));
        assert_eq!(dpi_scale(0), None);
    }
}
