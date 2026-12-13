//! Hiding and restoring Windows' own taskbar.
//!
//! While ours runs on every screen, Windows' bar is switched to auto-hide and
//! its windows are hidden. With a primary-only dock, only the main taskbar is
//! hidden: auto-hide is system-wide. The restore marker is written *before*
//! anything changes, so quit, the watchdog and the next start can put it back.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Shell::{ABM_GETSTATE, ABM_GETTASKBARPOS, ABM_SETSTATE, ABS_AUTOHIDE, APPBARDATA, SHAppBarMessage};
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_OBJECT_SHOW, FindWindowExW, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, OBJID_WINDOW, SW_HIDE, SW_SHOWNA, ShowWindow,
    WINEVENT_OUTOFCONTEXT,
};
use windows::core::{PCWSTR, w};

use super::geometry::{Side, side_from_abe};
use super::{winwatch, workarea};
use crate::config::BarMonitors;
use crate::layout::RectI;
use crate::log;

static HIDE_SECONDARY_TRAYS: AtomicBool = AtomicBool::new(true);

/// What to put back when Windows' bar is restored.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Marker {
    pub autohide_was: bool,
    pub monitors: BarMonitors,
}

impl Marker {
    pub fn to_text(&self) -> String {
        let monitors = match self.monitors {
            BarMonitors::All => "all",
            BarMonitors::Primary => "primary",
        };
        format!("autohide_was={}\nmonitors={monitors}\n", u8::from(self.autohide_was))
    }

    pub fn parse(s: &str) -> Option<Marker> {
        let autohide_was = match s.lines().find_map(|l| l.strip_prefix("autohide_was="))? {
            "1" => true,
            "0" => false,
            _ => return None,
        };
        let monitors = match s.lines().find_map(|l| l.strip_prefix("monitors=")) {
            Some("primary") => BarMonitors::Primary,
            Some("all") | None => BarMonitors::All,
            Some(_) => return None,
        };
        Some(Marker { autohide_was, monitors })
    }
}

/// The marker as found on disk: no file means nothing to restore; a file we
/// can't read still means Windows' bar may be hidden, so restore it with
/// auto-hide off (Windows' default).
pub fn marker_from_file(text: Option<&str>) -> Option<Marker> {
    text.map(|t| {
        Marker::parse(t).unwrap_or(Marker {
            autohide_was: false,
            monitors: BarMonitors::All,
        })
    })
}

pub fn marker_path() -> PathBuf {
    crate::config::data_dir().join("taskbar-hidden.txt")
}

/// Writes the marker atomically (temp file, then rename).
pub fn write_marker(m: &Marker) -> std::io::Result<()> {
    let path = marker_path();
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, m.to_text())?;
    std::fs::rename(&tmp, &path)
}

pub fn read_marker() -> Option<Marker> {
    let text = std::fs::read(marker_path()).ok().map(|b| String::from_utf8_lossy(&b).into_owned());
    marker_from_file(text.as_deref())
}

pub fn clear_marker() {
    let path = marker_path();
    if path.exists()
        && let Err(e) = std::fs::remove_file(&path)
    {
        log::debug(&format!("taskbar marker not removed: {e}"));
    }
}

fn windows_of_class(class: PCWSTR) -> Vec<HWND> {
    let me = std::process::id();
    let mut out = Vec::new();
    let mut after: Option<HWND> = None;
    unsafe {
        while let Ok(h) = FindWindowExW(None, after, class, None) {
            if h.is_invalid() {
                break;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, Some(&mut pid));
            if pid != me {
                out.push(h);
            }
            after = Some(h);
        }
    }
    out
}

/// Windows' taskbar windows (main and per-monitor), never ours.
pub fn explorer_trays() -> Vec<HWND> {
    let mut all = windows_of_class(w!("Shell_TrayWnd"));
    all.extend(windows_of_class(w!("Shell_SecondaryTrayWnd")));
    all
}

/// Where Windows' taskbars are (screen px), only those shown or hidden.
fn tray_rects(shown: bool) -> Vec<RectI> {
    explorer_trays()
        .into_iter()
        .filter(|h| unsafe { IsWindowVisible(*h).as_bool() } == shown)
        .filter_map(|h| {
            let mut r = RECT::default();
            unsafe { GetWindowRect(h, &mut r) }.ok()?;
            Some(RectI { left: r.left, top: r.top, right: r.right, bottom: r.bottom })
        })
        .collect()
}

/// Where Windows' taskbars are while hidden: space Windows may still count
/// as taken.
pub fn hidden_tray_rects() -> Vec<RectI> {
    tray_rects(false)
}

/// Windows' main taskbar window (Explorer's `Shell_TrayWnd`), never ours.
pub fn explorer_main_tray() -> Option<HWND> {
    windows_of_class(w!("Shell_TrayWnd")).into_iter().next()
}

fn appbar_data(hwnd: HWND, lparam: isize) -> APPBARDATA {
    APPBARDATA { cbSize: size_of::<APPBARDATA>() as u32, hWnd: hwnd, lParam: LPARAM(lparam), ..Default::default() }
}

fn autohide_on(main: HWND) -> bool {
    let mut d = appbar_data(main, 0);
    let state = unsafe { SHAppBarMessage(ABM_GETSTATE, &mut d) } as u32;
    state & ABS_AUTOHIDE != 0
}

fn set_autohide(main: HWND, on: bool) {
    let mut d = appbar_data(main, if on { ABS_AUTOHIDE as isize } else { 0 });
    unsafe {
        SHAppBarMessage(ABM_SETSTATE, &mut d);
    }
}

/// The edge Windows' own taskbar is on; `None` when Windows can't say.
pub fn windows_side() -> Option<Side> {
    let mut d = appbar_data(HWND::default(), 0);
    let ok = unsafe { SHAppBarMessage(ABM_GETTASKBARPOS, &mut d) } != 0;
    if ok { side_from_abe(d.uEdge) } else { None }
}

/// Hides Windows' taskbar, saving what to restore first. An existing
/// marker (a restore that didn't finish) is kept, so the original setting
/// is never overwritten by our own auto-hide.
pub fn hide(monitors: BarMonitors) -> Result<Marker, String> {
    let main = explorer_main_tray().ok_or("Windows' taskbar was not found")?;
    let m = match read_marker() {
        Some(m) => m,
        None => {
            let m = Marker { autohide_was: autohide_on(main), monitors };
            write_marker(&m).map_err(|e| format!("can't save the taskbar marker: {e}"))?;
            m
        }
    };
    HIDE_SECONDARY_TRAYS.store(monitors == BarMonitors::All, Ordering::Relaxed);
    if monitors == BarMonitors::All {
        set_autohide(main, true);
    }
    rehide(monitors);
    Ok(m)
}

/// Hides Windows' taskbar windows again (Explorer may re-show them).
pub fn rehide(monitors: BarMonitors) {
    for h in trays_in_scope(monitors) {
        unsafe {
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
}

/// Whether a window of that class is a taskbar of Windows'.
fn is_tray_class(class: &str) -> bool {
    matches!(class, "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
}

fn taskbar_in_scope(class: &str, monitors: BarMonitors) -> bool {
    match monitors {
        BarMonitors::All => is_tray_class(class),
        BarMonitors::Primary => class == "Shell_TrayWnd",
    }
}

fn trays_in_scope(monitors: BarMonitors) -> Vec<HWND> {
    explorer_trays()
        .into_iter()
        .filter(|h| taskbar_in_scope(&winwatch::class_of(*h), monitors))
        .collect()
}

/// Hides Windows' taskbar the moment Explorer shows it, for as long as this
/// lives: Explorer does so on its own now and then (an app asking for
/// attention, a screen coming or going), without any window coming to the
/// front, and its bar would stay beside ours until the next click.
pub struct Keeper(HWINEVENTHOOK);

impl Keeper {
    /// Watches the Explorer that runs now; `None` without one.
    pub fn start() -> Option<Keeper> {
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(explorer_main_tray()?, Some(&mut pid));
            // 0 would mean every process.
            if pid == 0 {
                return None;
            }
            let hook = SetWinEventHook(EVENT_OBJECT_SHOW, EVENT_OBJECT_SHOW, None, Some(on_show), pid, 0, WINEVENT_OUTOFCONTEXT);
            (!hook.is_invalid()).then_some(Keeper(hook))
        }
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        unsafe {
            let _ = UnhookWinEvent(self.0);
        }
    }
}

unsafe extern "system" fn on_show(_hook: HWINEVENTHOOK, _event: u32, hwnd: HWND, object: i32, child: i32, _thread: u32, _time: u32) {
    let class = winwatch::class_of(hwnd);
    let monitors = if HIDE_SECONDARY_TRAYS.load(Ordering::Relaxed) { BarMonitors::All } else { BarMonitors::Primary };
    let should_hide = taskbar_in_scope(&class, monitors);
    if object == OBJID_WINDOW.0 && child == 0 && should_hide {
        // Not `ShowWindowAsync`: a hide still on its way could overtake
        // `restore`.
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

/// Shows Windows' taskbar again with its original auto-hide setting and
/// removes the marker. `docks`: the strips our docks held.
pub fn restore(m: &Marker, docks: &[RectI]) {
    for h in trays_in_scope(m.monitors) {
        unsafe {
            let _ = ShowWindow(h, SW_SHOWNA);
        }
    }
    if m.monitors == BarMonitors::All {
        match explorer_main_tray() {
            Some(main) => set_autohide(main, m.autohide_was),
            None => log::debug("restore: Windows' taskbar was not found"),
        }
    }
    let here = if m.monitors == BarMonitors::All && m.autohide_was {
        Vec::new()
    } else {
        tray_rects(true)
    };
    workarea::give_back(docks, &here);
    clear_marker();
}

/// At start: a marker left by a run that didn't end cleanly means Windows'
/// bar may still be hidden; put it back before anything else.
pub fn recover_at_startup() {
    if let Some(m) = read_marker() {
        log::debug("taskbar: restoring Windows' taskbar left hidden by an earlier run");
        restore(&m, &[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_round_trips() {
        for v in [true, false] {
            for monitors in [BarMonitors::All, BarMonitors::Primary] {
                let marker = Marker { autohide_was: v, monitors };
                assert_eq!(Marker::parse(&marker.to_text()), Some(marker));
            }
        }
    }

    #[test]
    fn old_markers_restore_every_taskbar() {
        assert_eq!(
            Marker::parse("autohide_was=1\n"),
            Some(Marker {
                autohide_was: true,
                monitors: BarMonitors::All
            })
        );
    }

    #[test]
    fn only_windows_taskbars_are_kept_hidden() {
        assert!(is_tray_class("Shell_TrayWnd") && is_tray_class("Shell_SecondaryTrayWnd"));
        // The desktop, File Explorer, Start's and Alt+Tab's window.
        for other in ["Progman", "WorkerW", "CabinetWClass", "XamlExplorerHostIslandWindow", ""] {
            assert!(!is_tray_class(other), "{other}");
        }
    }

    #[test]
    fn primary_mode_leaves_secondary_windows_taskbars_alone() {
        assert!(taskbar_in_scope("Shell_TrayWnd", BarMonitors::Primary));
        assert!(!taskbar_in_scope("Shell_SecondaryTrayWnd", BarMonitors::Primary));
        assert!(taskbar_in_scope("Shell_TrayWnd", BarMonitors::All));
        assert!(taskbar_in_scope("Shell_SecondaryTrayWnd", BarMonitors::All));
        assert!(!taskbar_in_scope("CabinetWClass", BarMonitors::All));
    }

    #[test]
    fn unreadable_marker_still_restores_with_autohide_off() {
        assert_eq!(marker_from_file(None), None);
        assert_eq!(
            marker_from_file(Some("garbage")),
            Some(Marker {
                autohide_was: false,
                monitors: BarMonitors::All
            })
        );
        assert_eq!(
            marker_from_file(Some("autohide_was=1\n")),
            Some(Marker {
                autohide_was: true,
                monitors: BarMonitors::All
            })
        );
    }
}
