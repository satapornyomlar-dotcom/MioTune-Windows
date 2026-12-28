//! Windows OS platform integrations: System Tray, Global Hotkeys, Direct2D Native Overlay,
//! working-set RAM trimming, dark titlebar, and native CSV file picker.

pub mod hotkeys;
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

/// Enables Windows 10/11 immersive dark titlebar on the main native window.
pub fn enable_dark_titlebar(hwnd_raw: isize) {
    #[cfg(target_os = "windows")]
    {
        if hwnd_raw == 0 {
            return;
        }
        use std::ffi::c_void;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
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
