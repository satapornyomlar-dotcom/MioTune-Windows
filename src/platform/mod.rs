//! Windows OS platform integrations: System Tray, Global Hotkeys, Direct2D Native Overlay,
//! working-set RAM trimming, dark titlebar, and native CSV file picker.

pub mod hotkeys;
pub mod instance;
pub mod overlay;
pub mod tray;

use std::path::PathBuf;

/// Unified events emitted by System Tray, Global Hotkeys, Native Direct2D Overlay, and Audio Engine.
#[derive(Debug, Clone)]
pub enum PlatformEvent {
    TogglePlayPause,
    NextTrack,
    PrevTrack,
    StopPlayback,
    TrackEnded,
    Seek(f64),
    SetVolume(f32),
    ToggleShuffle,
    CycleRepeat,
    PlayPlaylist(String),
    ToggleOverlay,
    OverlayOpacityChanged(u8),
    ShowMainWindow {
        focus_search: bool,
        overlay_browse: bool,
    },
    ActivateMainWindow,
    HideMainWindowToTray,
    ToggleMainWindow,
    Quit,
}

/// Trims the Windows process working set once (`SetProcessWorkingSetSize(-1, -1)`) when
/// hiding MioTune to the System Tray so RAM drops toward ~20-35 MB while gaming.
pub fn trim_working_set_once() {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
        #[allow(unsafe_code)]
        unsafe {
            let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
        }
    }
}

/// Returns `true` if a saved window's top-left logical position `(x, y)` still lands on a
/// connected display (guards against invisible off-screen windows after disconnecting a monitor).
pub fn is_window_pos_on_screen(x: f32, y: f32, width: f32, height: f32) -> bool {
    if !x.is_finite() || !y.is_finite() || x < -10_000.0 || y < -10_000.0 {
        return false;
    }
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromPoint};
        use windows::Win32::UI::HiDpi::GetDpiForSystem;

        #[allow(unsafe_code)]
        unsafe {
            let scale = (GetDpiForSystem().max(96) as f32) / 96.0;
            // Probe both top-left titlebar grip and approximate window center in physical pixels
            let probes = [
                ((x + 60.0) * scale, (y + 30.0) * scale),
                ((x + width * 0.5) * scale, (y + height * 0.5) * scale),
                (x + 60.0, y + 30.0),
            ];
            probes.iter().any(|&(px, py)| {
                let hmon = MonitorFromPoint(
                    POINT {
                        x: px.round() as i32,
                        y: py.round() as i32,
                    },
                    MONITOR_DEFAULTTONULL,
                );
                !hmon.is_invalid()
            })
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (width, height);
        true
    }
}

/// Restores and brings an existing MioTune main window to the foreground (e.g. when a second
/// launch signals the running instance while it is minimized or hidden in the System Tray).
pub fn focus_main_window_hwnd(hwnd_raw: isize) {
    #[cfg(target_os = "windows")]
    {
        if hwnd_raw == 0 {
            return;
        }
        use std::ffi::c_void;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            IsIconic, IsWindowVisible, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
        };
        #[allow(unsafe_code)]
        unsafe {
            let hwnd = HWND(hwnd_raw as *mut c_void);
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else if !IsWindowVisible(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            let _ = SetForegroundWindow(hwnd);
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hwnd_raw;
    }
}

/// Enables Windows 10/11 immersive dark titlebar AND seamless `#030303` caption color on Windows 11
/// (Windows 10 safely ignores `DWMWA_CAPTION_COLOR` without error).
pub fn enable_dark_titlebar(hwnd_raw: isize) {
    #[cfg(target_os = "windows")]
    {
        if hwnd_raw == 0 {
            return;
        }
        use std::ffi::c_void;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Dwm::{
            DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
            DwmSetWindowAttribute,
        };
        #[allow(unsafe_code)]
        unsafe {
            let hwnd = HWND(hwnd_raw as *mut c_void);
            let dark: i32 = 1;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&raw const dark).cast::<c_void>(),
                std::mem::size_of::<i32>() as u32,
            );
            // COLORREF is 0x00BBGGRR: `#030303` blends the native Win11 caption bar seamlessly
            // into MioTune's `#030303` top bar while keeping native snap/minimize/close controls.
            let caption_color: u32 = 0x0003_0303;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_CAPTION_COLOR,
                (&raw const caption_color).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );
            let border_color: u32 = 0x001E_1E1E;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                (&raw const border_color).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hwnd_raw;
    }
}

/// Opens a native Windows file dialog filtered to `.csv` files (call from a background thread).
pub fn pick_csv_file_dialog(owner_hwnd: Option<isize>) -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        use std::ffi::{OsString, c_void};
        use std::os::windows::ffi::OsStringExt;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::Controls::Dialogs::{
            GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
        };
        use windows::core::{PCWSTR, PWSTR};

        let mut file_buf = vec![0u16; 32_768];
        let filter: Vec<u16> = "CSV Files (*.csv)\0*.csv\0All Files (*.*)\0*.*\0\0"
            .encode_utf16()
            .collect();
        let title: Vec<u16> = "Select Exportify / Playlist CSV File\0"
            .encode_utf16()
            .collect();

        let owner = owner_hwnd
            .filter(|&h| h != 0)
            .map(|h| HWND(h as *mut c_void))
            .unwrap_or_default();

        let mut ofn = OPENFILENAMEW {
            lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
            hwndOwner: owner,
            lpstrFilter: PCWSTR(filter.as_ptr()),
            nFilterIndex: 1,
            lpstrFile: PWSTR(file_buf.as_mut_ptr()),
            nMaxFile: file_buf.len() as u32,
            lpstrTitle: PCWSTR(title.as_ptr()),
            Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
            ..Default::default()
        };

        #[allow(unsafe_code)]
        let ok = unsafe { GetOpenFileNameW(&raw mut ofn).as_bool() };
        if !ok {
            return None;
        }

        let end = file_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(file_buf.len());
        if end == 0 {
            return None;
        }
        Some(PathBuf::from(OsString::from_wide(&file_buf[..end])))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = owner_hwnd;
        None
    }
}
