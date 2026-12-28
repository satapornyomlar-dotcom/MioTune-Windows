//! Windows Native Win32 + Direct2D / DirectWrite / WIC Steam-Style Overlay.
//!
//! Ported from legacy MioTune (`overlay.rs`) with ZERO Tauri dependencies, wired directly
//! to MioTune Windows Native via `PlatformEvent` and `tokio::runtime::Handle`:
//! - Never steals foreground focus from games or browsers (`WS_EX_NOACTIVATE` + `MA_NOACTIVATE`)
//! - Shuffle, Repeat (`off`/`all`/`one`), Prev/Play-Pause/Next, Red Seek bar, Volume + Mute
//! - Collapsible vertical Opacity slider (`25%..=100%`) synced with `overlay_config.json`
//! - Collapsible bottom Playlist Drawer that auto-collapses immediately on selection
//! - Zero-CPU blocking Win32 message loop; progress timer runs ONLY while visible & playing.

use crate::core::storage::{
    MAX_OVERLAY_OPACITY, MIN_OVERLAY_OPACITY, OverlayConfig, load_overlay_config,
    save_overlay_config,
};
use crate::platform::PlatformEvent;
use std::path::PathBuf;
#[cfg(not(target_os = "windows"))]
use std::sync::{Arc, mpsc};
use tokio::runtime::Handle;

#[derive(Debug, Clone)]
pub struct OverlayPlaylistItem {
    pub id: String,
    pub name: String,
    pub track_count: usize,
    pub is_liked: bool,
}

#[derive(Debug, Clone)]
pub struct OverlaySyncPayload {
    pub title: String,
    pub artist: String,
    pub thumbnail: String,
    pub duration_secs: f64,
    pub position_secs: f64,
    pub is_playing: bool,
    pub volume: f32,
    pub shuffle_enabled: bool,
    pub repeat_mode: String,
    pub active_playlist_id: Option<String>,
    pub playlists: Vec<OverlayPlaylistItem>,
}

#[cfg(not(target_os = "windows"))]
pub struct OverlayController {
    config: std::sync::Mutex<OverlayConfig>,
    data_dir: PathBuf,
}

#[cfg(not(target_os = "windows"))]
impl OverlayController {
    pub fn new(
        data_dir: PathBuf,
        _rt: Handle,
        _event_tx: mpsc::Sender<PlatformEvent>,
        _wake_cb: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let cfg = load_overlay_config(&data_dir);
        Self {
            config: std::sync::Mutex::new(cfg),
            data_dir,
        }
    }

    pub fn start(&self) {}
    pub fn attach_main_hwnd(&self, _hwnd_raw: isize) {}
    pub fn get_config(&self) -> OverlayConfig {
        self.config.lock().map(|g| g.clone()).unwrap_or_default()
    }
    pub fn update_config_settings(&self, enabled: bool, shortcut: String) -> OverlayConfig {
        let mut cfg = self.get_config();
        cfg.enabled = enabled;
        cfg.shortcut = shortcut;
        if let Ok(mut g) = self.config.lock() {
            *g = cfg.clone();
        }
        let _ = save_overlay_config(&self.data_dir, &cfg);
        cfg
    }
    pub fn set_opacity(&self, opacity: u8) -> OverlayConfig {
        let mut cfg = self.get_config();
        cfg.opacity = opacity.clamp(MIN_OVERLAY_OPACITY, MAX_OVERLAY_OPACITY);
        if let Ok(mut g) = self.config.lock() {
            *g = cfg.clone();
        }
        let _ = save_overlay_config(&self.data_dir, &cfg);
        cfg
    }
    pub fn sync_playback(&self, _payload: OverlaySyncPayload) {}
    pub fn toggle_from_hotkey(&self) {}
    pub fn hide_overlay(&self) {}
    pub fn on_main_shown_externally(&self) {}
    pub fn on_main_hidden(&self, _restore_prev_fg_if_overlay_opened: bool) {}
    pub fn set_main_overlay_styles(&self, _no_activate: bool, _topmost: bool) {}
    pub fn restore_previous_foreground(&self) {}
    pub fn is_visible(&self) -> bool {
        false
    }
    pub fn is_expanded_from_overlay(&self) -> bool {
        false
    }
    pub fn return_to_mini_overlay(&self) {}
    pub fn set_overlay_typing_focus(&self, _typing: bool) {}
    pub fn destroy(&self) {}
}

#[cfg(target_os = "windows")]
mod win_impl {
    #![allow(unsafe_code)]

    use super::{
        Handle, MAX_OVERLAY_OPACITY, MIN_OVERLAY_OPACITY, OverlayConfig, OverlayPlaylistItem,
        OverlaySyncPayload, PathBuf, PlatformEvent, load_overlay_config, save_overlay_config,
    };
    use reqwest::Client;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{
        COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
    };
    use windows::Win32::Graphics::Direct2D::Common::{
        D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED,
        D2D1_FIGURE_END_CLOSED, D2D1_PIXEL_FORMAT, D2D_RECT_F,
    };
    use windows::Win32::Graphics::Direct2D::{
        D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_BRUSH_PROPERTIES,
        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BRUSH_PROPERTIES, D2D1_CAP_STYLE_ROUND,
        D2D1_DASH_STYLE_SOLID, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_ELLIPSE, D2D1_EXTEND_MODE_CLAMP,
        D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT, D2D1_LINE_JOIN_ROUND,
        D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
        D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES,
        D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1Bitmap, ID2D1DCRenderTarget,
        ID2D1Factory, ID2D1SolidColorBrush, ID2D1StrokeStyle,
    };
    use windows::Win32::Graphics::DirectWrite::{
        DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_NORMAL,
        DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT, DWRITE_TEXT_ALIGNMENT_CENTER,
        DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TRIMMING,
        DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP, DWriteCreateFactory,
        IDWriteFactory, IDWriteTextFormat,
    };
    use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::Win32::Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
        CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC,
        GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, MONITOR_DEFAULTTONEAREST, MONITORINFO,
        MonitorFromPoint, ReleaseDC, SelectObject,
    };
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
        WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
        WICDecodeMetadataCacheOnLoad,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
    };
    use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_EXSTYLE,
        GWLP_USERDATA, GetCursorPos, GetForegroundWindow, GetMessageW, GetWindowRect, HTCLOSE,
        HTMINBUTTON, HWND_NOTOPMOST, HWND_TOPMOST, IDC_ARROW, IDC_HAND, IDC_SIZEALL, IsIconic,
        IsWindow, IsWindowVisible, KillTimer, LoadCursorW, MA_NOACTIVATE, MSG, PostMessageW,
        PostQuitMessage, RegisterClassExW, SW_HIDE, SW_RESTORE, SW_SHOW, SW_SHOWNOACTIVATE,
        SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetCursor, SetForegroundWindow,
        SetTimer, SetWindowPos, ShowWindow, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow,
        WM_APP, WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_LBUTTONDOWN, WM_LBUTTONUP,
        WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCACTIVATE, WM_NCLBUTTONDOWN,
        WM_SETCURSOR, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_POPUP,
    };
    use windows::core::{PCWSTR, w};
    use windows_numerics::{Matrix3x2, Vector2};

    #[inline]
    #[allow(non_snake_case)]
    fn pt(x: f32, y: f32) -> Vector2 {
        Vector2 { X: x, Y: y }
    }

    static MAIN_NO_ACTIVATE_GUARD: AtomicBool = AtomicBool::new(false);
    const MAIN_SUBCLASS_ID: usize = 0x4D49_4F02;

    const WM_MOUSELEAVE_MSG: u32 = 0x02A3;
    const WM_CAPTURECHANGED_MSG: u32 = 0x0215;
    const WM_NCLBUTTONUP_MSG: u32 = 0x00A2;
    const WM_SYSCOMMAND_MSG: u32 = 0x0112;
    const SC_MINIMIZE_CMD: usize = 0xF020;
    const SC_CLOSE_CMD: usize = 0xF060;

    const WM_APP_SHOW: u32 = WM_APP + 1;
    const WM_APP_HIDE: u32 = WM_APP + 2;
    const WM_APP_REDRAW: u32 = WM_APP + 3;
    const WM_APP_COVER: u32 = WM_APP + 4;
    const WM_APP_DESTROY: u32 = WM_APP + 5;

    const TIMER_TICK_ID: usize = 1;
    const TIMER_TICK_MS: u32 = 250;

    // Logical DIP layout (Steam-style translucent card)
    const PAD: f32 = 10.0;
    const CARD_W: f32 = 282.0;
    const OPACITY_STRIP_W: f32 = 34.0;
    const CARD_H: f32 = 198.0;
    const CARD_R: f32 = 12.0;

    const PL_DRAWER_HEADER_H: f32 = 24.0;
    const PL_ROW_H: f32 = 34.0;
    const PL_MAX_VISIBLE_ROWS: usize = 4;

    const HEADER_H: f32 = 34.0;
    const ART_SIZE: f32 = 40.0;
    const ART_X: f32 = PAD + 14.0;
    const ART_Y: f32 = PAD + 44.0;

    const OP_BTN_L: f32 = PAD + CARD_W - 32.0;
    const OP_BTN_T: f32 = PAD + 44.0;
    const OP_BTN_R: f32 = PAD + CARD_W - 10.0;
    const OP_BTN_B: f32 = PAD + 66.0;

    const OP_STRIP_L: f32 = PAD + CARD_W;
    const OP_STRIP_CX: f32 = PAD + CARD_W + OPACITY_STRIP_W * 0.5;
    const OP_Y_TOP: f32 = PAD + 40.0;
    const OP_Y_BOT: f32 = PAD + 168.0;

    const SEEK_X1: f32 = PAD + 14.0;
    const SEEK_X2: f32 = PAD + CARD_W - 14.0;
    const SEEK_Y: f32 = PAD + 98.0;

    const CTRL_Y: f32 = PAD + 139.0;
    const PLAY_CX: f32 = PAD + CARD_W * 0.5;
    const PREV_CX: f32 = PLAY_CX - 48.0;
    const NEXT_CX: f32 = PLAY_CX + 48.0;
    const SHUF_CX: f32 = PREV_CX - 46.0;
    const REP_CX: f32 = NEXT_CX + 46.0;

    const FOOTER_DIV_Y: f32 = PAD + 165.0;
    const VOL_Y: f32 = PAD + 181.0;
    const MUTE_CX: f32 = PAD + 22.0;
    const VOL_X1: f32 = PAD + 38.0;
    const VOL_X2: f32 = PAD + CARD_W - 46.0;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum HitZone {
        None,
        Drag,
        PlaylistsBtn,
        SearchBtn,
        ExpandBtn,
        CloseBtn,
        OpacityToggleBtn,
        OpacityBar,
        SeekBar,
        ShuffleBtn,
        PrevBtn,
        PlayBtn,
        NextBtn,
        RepeatBtn,
        MuteBtn,
        VolBar,
        PlaylistDrawer,
        PlaylistItem(usize),
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum DragMode {
        None,
        Window,
        Seek,
        Volume,
        Opacity,
    }

    #[derive(Clone)]
    struct PlaybackSnapshot {
        title: String,
        artist: String,
        thumbnail: String,
        duration_secs: f64,
        position_secs: f64,
        synced_at: Instant,
        is_playing: bool,
        volume: f32,
        last_nonzero_volume: f32,
        shuffle_enabled: bool,
        repeat_mode: String,
        active_playlist_id: Option<String>,
        playlists: Vec<OverlayPlaylistItem>,
    }

    impl Default for PlaybackSnapshot {
        fn default() -> Self {
            Self {
                title: "No track playing".to_string(),
                artist: "MioTune".to_string(),
                thumbnail: String::new(),
                duration_secs: 0.0,
                position_secs: 0.0,
                synced_at: Instant::now(),
                is_playing: false,
                volume: 0.8,
                last_nonzero_volume: 0.8,
                shuffle_enabled: false,
                repeat_mode: "off".to_string(),
                active_playlist_id: None,
                playlists: Vec::new(),
            }
        }
    }

    impl PlaybackSnapshot {
        fn live_position(&self) -> f64 {
            if !self.is_playing || self.duration_secs <= 0.0 {
                return self.position_secs.clamp(0.0, self.duration_secs.max(0.0));
            }
            let elapsed = self.synced_at.elapsed().as_secs_f64();
            (self.position_secs + elapsed).clamp(0.0, self.duration_secs)
        }
    }

    struct PendingCover {
        bytes: Vec<u8>,
    }

    struct SharedState {
        playback: Mutex<PlaybackSnapshot>,
        pending_cover: Mutex<Option<PendingCover>>,
        last_cover_url: Mutex<String>,
        config: Mutex<OverlayConfig>,
        opacity_pct: AtomicU8,
        data_dir: PathBuf,
        rt: Handle,
        event_tx: mpsc::Sender<PlatformEvent>,
        wake_cb: Arc<dyn Fn() + Send + Sync>,
        main_hwnd: AtomicIsize,
        overlay_hwnd: AtomicIsize,
        thread_started: AtomicBool,
        is_visible: AtomicBool,
        was_main_open_before_overlay: AtomicBool,
        overlay_opened_main: AtomicBool,
        overlay_session_seq: AtomicU64,
        prev_foreground_hwnd: AtomicIsize,
        fg_after_auto_hide: AtomicIsize,
        http: Client,
    }

    impl SharedState {
        fn emit(&self, ev: PlatformEvent) {
            let _ = self.event_tx.send(ev);
            (self.wake_cb)();
        }
    }

    pub struct OverlayController {
        shared: Arc<SharedState>,
    }

    impl OverlayController {
        pub fn new(
            data_dir: PathBuf,
            rt: Handle,
            event_tx: mpsc::Sender<PlatformEvent>,
            wake_cb: Arc<dyn Fn() + Send + Sync>,
        ) -> Self {
            let cfg = load_overlay_config(&data_dir);
            let http = Client::builder()
                .timeout(Duration::from_secs(6))
                .user_agent("MioTune-Overlay")
                .build()
                .unwrap_or_else(|_| Client::new());

            let init_opacity = cfg.opacity.clamp(MIN_OVERLAY_OPACITY, MAX_OVERLAY_OPACITY);
            Self {
                shared: Arc::new(SharedState {
                    playback: Mutex::new(PlaybackSnapshot::default()),
                    pending_cover: Mutex::new(None),
                    last_cover_url: Mutex::new(String::new()),
                    config: Mutex::new(cfg),
                    opacity_pct: AtomicU8::new(init_opacity),
                    data_dir,
                    rt,
                    event_tx,
                    wake_cb,
                    main_hwnd: AtomicIsize::new(0),
                    overlay_hwnd: AtomicIsize::new(0),
                    thread_started: AtomicBool::new(false),
                    is_visible: AtomicBool::new(false),
                    was_main_open_before_overlay: AtomicBool::new(false),
                    overlay_opened_main: AtomicBool::new(false),
                    overlay_session_seq: AtomicU64::new(0),
                    prev_foreground_hwnd: AtomicIsize::new(0),
                    fg_after_auto_hide: AtomicIsize::new(0),
                    http,
                }),
            }
        }

        /// Lazily starts the Windows Direct2D/DirectWrite/WIC overlay thread at most once.
        /// Deferring this until the user first toggles the overlay avoids loading Direct3D 11 /
        /// Direct2D GPU driver DLLs (~25-30 MB RAM) during normal desktop playback.
        pub fn start(&self) {
            if self.shared.thread_started.swap(true, Ordering::SeqCst) {
                return;
            }
            let shared = Arc::clone(&self.shared);
            let _ = std::thread::Builder::new()
                .name("miotune-overlay".to_string())
                .spawn(move || {
                    run_overlay_thread(shared);
                });
        }

        pub fn attach_main_hwnd(&self, hwnd_raw: isize) {
            if hwnd_raw == 0 {
                return;
            }
            self.shared.main_hwnd.store(hwnd_raw, Ordering::SeqCst);
            let hwnd = HWND(hwnd_raw as *mut c_void);
            unsafe {
                let dark: i32 = 1;
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_USE_IMMERSIVE_DARK_MODE,
                    (&raw const dark).cast::<c_void>(),
                    std::mem::size_of::<i32>() as u32,
                );
                let _ = SetWindowSubclass(
                    hwnd,
                    Some(main_overlay_subclass_proc),
                    MAIN_SUBCLASS_ID,
                    0,
                );
            }
        }

        pub fn is_visible(&self) -> bool {
            self.shared.is_visible.load(Ordering::Relaxed)
        }

        pub fn get_config(&self) -> OverlayConfig {
            self.shared
                .config
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default()
        }

        pub fn update_config_settings(&self, enabled: bool, shortcut: String) -> OverlayConfig {
            let mut cfg = self.get_config();
            cfg.enabled = enabled;
            cfg.shortcut = shortcut;
            if let Ok(mut g) = self.shared.config.lock() {
                *g = cfg.clone();
            }
            if !enabled {
                self.hide_overlay();
            }
            let _ = save_overlay_config(&self.shared.data_dir, &cfg);
            cfg
        }

        pub fn set_opacity(&self, opacity: u8) -> OverlayConfig {
            let clamped = opacity.clamp(MIN_OVERLAY_OPACITY, MAX_OVERLAY_OPACITY);
            self.shared.opacity_pct.store(clamped, Ordering::SeqCst);
            let mut cfg = self.get_config();
            cfg.opacity = clamped;
            if let Ok(mut g) = self.shared.config.lock() {
                *g = cfg.clone();
            }
            if self.shared.is_visible.load(Ordering::Relaxed) {
                post_msg_shared(&self.shared, WM_APP_REDRAW);
            }
            let dir = self.shared.data_dir.clone();
            let cfg_clone = cfg.clone();
            self.shared.rt.spawn_blocking(move || {
                let _ = save_overlay_config(&dir, &cfg_clone);
            });
            cfg
        }

        pub fn sync_playback(&self, payload: OverlaySyncPayload) {
            let mut should_fetch_cover: Option<String> = None;

            if let Ok(mut pb) = self.shared.playback.lock() {
                let vol = payload.volume.clamp(0.0, 1.0);
                pb.title = if payload.title.trim().is_empty() {
                    "No track playing".to_string()
                } else {
                    payload.title
                };
                pb.artist = if payload.artist.trim().is_empty() {
                    "MioTune".to_string()
                } else {
                    payload.artist
                };
                pb.duration_secs = payload.duration_secs.max(0.0);
                pb.position_secs = payload.position_secs.max(0.0);
                pb.synced_at = Instant::now();
                pb.is_playing = payload.is_playing;
                pb.volume = vol;
                if vol > 0.005 {
                    pb.last_nonzero_volume = vol;
                }
                pb.shuffle_enabled = payload.shuffle_enabled;
                pb.repeat_mode = match payload.repeat_mode.as_str() {
                    "all" | "one" => payload.repeat_mode,
                    _ => "off".to_string(),
                };
                pb.active_playlist_id = payload.active_playlist_id;
                pb.playlists = payload.playlists;
                if pb.thumbnail != payload.thumbnail {
                    pb.thumbnail = payload.thumbnail.clone();
                }
            }

            if !self.shared.thread_started.load(Ordering::Relaxed) {
                return;
            }

            if let Ok(mut last_url) = self.shared.last_cover_url.lock()
                && *last_url != payload.thumbnail
            {
                *last_url = payload.thumbnail.clone();
                if payload.thumbnail.starts_with("http://")
                    || payload.thumbnail.starts_with("https://")
                {
                    should_fetch_cover = Some(payload.thumbnail);
                } else {
                    if let Ok(mut pending) = self.shared.pending_cover.lock() {
                        *pending = Some(PendingCover { bytes: Vec::new() });
                    }
                    post_msg_shared(&self.shared, WM_APP_COVER);
                }
            }

            if self.shared.is_visible.load(Ordering::Relaxed) {
                post_msg_shared(&self.shared, WM_APP_REDRAW);
            }

            if let Some(url) = should_fetch_cover {
                spawn_cover_fetch(&self.shared, url);
            }
        }

        pub fn toggle_from_hotkey(&self) {
            if !self.get_config().enabled {
                return;
            }
            self.shared.overlay_session_seq.fetch_add(1, Ordering::SeqCst);

            let main_visible = is_main_hwnd_visible(&self.shared);
            if main_visible || self.shared.overlay_opened_main.load(Ordering::SeqCst) {
                let was_overlay_expanded = self
                    .shared
                    .overlay_opened_main
                    .swap(false, Ordering::SeqCst);

                set_main_overlay_styles_raw(&self.shared, false, false);
                hide_main_hwnd_raw(&self.shared);
                self.shared.emit(PlatformEvent::HideMainWindowToTray);

                if was_overlay_expanded {
                    let cur_fg = unsafe { GetForegroundWindow().0 as isize };
                    if cur_fg == self.shared.main_hwnd.load(Ordering::Relaxed) || cur_fg == 0 {
                        restore_previous_foreground_raw(&self.shared);
                    }
                    self.shared
                        .was_main_open_before_overlay
                        .store(false, Ordering::SeqCst);
                } else {
                    let exposed = capture_external_foreground_raw(&self.shared);
                    self.shared
                        .fg_after_auto_hide
                        .store(exposed, Ordering::SeqCst);
                    self.shared
                        .was_main_open_before_overlay
                        .store(true, Ordering::SeqCst);
                }
                self.shared.is_visible.store(true, Ordering::SeqCst);
                self.start();
                post_msg_shared(&self.shared, WM_APP_SHOW);
            } else if !self.shared.is_visible.load(Ordering::SeqCst) {
                capture_external_foreground_raw(&self.shared);
                self.shared
                    .was_main_open_before_overlay
                    .store(false, Ordering::SeqCst);
                self.shared.is_visible.store(true, Ordering::SeqCst);
                self.start();
                post_msg_shared(&self.shared, WM_APP_SHOW);
            } else {
                hide_overlay_smart(&self.shared);
            }
        }

        pub fn hide_overlay(&self) {
            self.shared.overlay_session_seq.fetch_add(1, Ordering::SeqCst);
            self.shared
                .was_main_open_before_overlay
                .store(false, Ordering::SeqCst);
            self.shared.is_visible.store(false, Ordering::SeqCst);
            post_msg_shared(&self.shared, WM_APP_HIDE);
        }

        pub fn on_main_shown_externally(&self) {
            self.shared.overlay_session_seq.fetch_add(1, Ordering::SeqCst);
            self.shared
                .was_main_open_before_overlay
                .store(false, Ordering::SeqCst);
            self.shared
                .overlay_opened_main
                .store(false, Ordering::SeqCst);
            set_main_overlay_styles_raw(&self.shared, false, false);
            if self.shared.is_visible.load(Ordering::Relaxed) {
                self.shared.is_visible.store(false, Ordering::SeqCst);
                post_msg_shared(&self.shared, WM_APP_HIDE);
            }
        }

        /// Called whenever the main window is hidden externally (via `X` close or System Tray).
        /// Clears stale overlay-session flags so a subsequent `Alt+M` never steals focus to an
        /// unrelated prior window, and optionally returns focus if this window had been expanded
        /// from the overlay.
        pub fn on_main_hidden(&self, restore_prev_fg_if_overlay_opened: bool) {
            let was_expanded = self
                .shared
                .overlay_opened_main
                .swap(false, Ordering::SeqCst);
            self.shared
                .was_main_open_before_overlay
                .store(false, Ordering::SeqCst);
            set_main_overlay_styles_raw(&self.shared, false, false);
            if restore_prev_fg_if_overlay_opened && was_expanded {
                restore_previous_foreground_raw(&self.shared);
            }
        }

        pub fn set_main_overlay_styles(&self, no_activate: bool, topmost: bool) {
            set_main_overlay_styles_raw(&self.shared, no_activate, topmost);
        }

        pub fn is_expanded_from_overlay(&self) -> bool {
            self.shared.overlay_opened_main.load(Ordering::Relaxed)
        }

        /// Collapses the overlay-expanded main window straight back to the compact Mini Overlay.
        pub fn return_to_mini_overlay(&self) {
            if !self.get_config().enabled {
                return;
            }
            self.shared.overlay_session_seq.fetch_add(1, Ordering::SeqCst);
            self.shared
                .overlay_opened_main
                .store(false, Ordering::SeqCst);
            self.shared
                .was_main_open_before_overlay
                .store(false, Ordering::SeqCst);
            set_main_overlay_styles_raw(&self.shared, false, false);
            hide_main_hwnd_raw(&self.shared);
            self.shared.emit(PlatformEvent::HideMainWindowToTray);
            let cur_fg = unsafe { GetForegroundWindow().0 as isize };
            if cur_fg == self.shared.main_hwnd.load(Ordering::Relaxed) || cur_fg == 0 {
                restore_previous_foreground_raw(&self.shared);
            }
            self.shared.is_visible.store(true, Ordering::SeqCst);
            self.start();
            post_msg_shared(&self.shared, WM_APP_SHOW);
        }

        /// Temporarily toggles `WS_EX_NOACTIVATE` on an overlay-expanded main window so the user
        /// can type into Search / inputs smoothly without breaking overlay topmost behavior.
        pub fn set_overlay_typing_focus(&self, typing: bool) {
            if !self.shared.overlay_opened_main.load(Ordering::Relaxed) {
                return;
            }
            let raw = self.shared.main_hwnd.load(Ordering::Relaxed);
            if raw == 0 {
                return;
            }
            let hwnd = HWND(raw as *mut c_void);
            if typing {
                set_main_overlay_styles_raw(&self.shared, false, true);
                unsafe {
                    let _ = SetForegroundWindow(hwnd);
                }
            } else {
                set_main_overlay_styles_raw(&self.shared, true, true);
                let cur_fg = unsafe { GetForegroundWindow().0 as isize };
                if cur_fg == raw {
                    restore_previous_foreground_raw(&self.shared);
                }
            }
        }

        pub fn restore_previous_foreground(&self) {
            restore_previous_foreground_raw(&self.shared);
        }

        pub fn destroy(&self) {
            MAIN_NO_ACTIVATE_GUARD.store(false, Ordering::SeqCst);
            self.shared.overlay_session_seq.fetch_add(1, Ordering::SeqCst);
            self.shared.is_visible.store(false, Ordering::SeqCst);
            post_msg_shared(&self.shared, WM_APP_DESTROY);
        }
    }

    fn post_msg_shared(shared: &SharedState, msg: u32) {
        let raw = shared.overlay_hwnd.load(Ordering::Relaxed);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(raw as *mut c_void)), msg, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn is_main_hwnd_visible(shared: &SharedState) -> bool {
        let raw = shared.main_hwnd.load(Ordering::Relaxed);
        if raw == 0 {
            return false;
        }
        unsafe {
            let hwnd = HWND(raw as *mut c_void);
            IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool()
        }
    }

    fn hide_main_hwnd_raw(shared: &SharedState) {
        let raw = shared.main_hwnd.load(Ordering::Relaxed);
        if raw != 0 {
            unsafe {
                let _ = ShowWindow(HWND(raw as *mut c_void), SW_HIDE);
            }
        }
    }

    fn capture_external_foreground_raw(shared: &SharedState) -> isize {
        let fg = unsafe { GetForegroundWindow() };
        let fg_raw = fg.0 as isize;
        let main_raw = shared.main_hwnd.load(Ordering::Relaxed);
        let overlay_raw = shared.overlay_hwnd.load(Ordering::Relaxed);
        if fg_raw != 0 && fg_raw != main_raw && fg_raw != overlay_raw {
            shared.prev_foreground_hwnd.store(fg_raw, Ordering::SeqCst);
            fg_raw
        } else {
            0
        }
    }

    fn restore_previous_foreground_raw(shared: &SharedState) {
        let prev = shared.prev_foreground_hwnd.load(Ordering::SeqCst);
        let main_raw = shared.main_hwnd.load(Ordering::Relaxed);
        let overlay_raw = shared.overlay_hwnd.load(Ordering::Relaxed);
        if prev != 0 && prev != main_raw && prev != overlay_raw {
            unsafe {
                let hwnd = HWND(prev as *mut c_void);
                if IsWindow(Some(hwnd)).as_bool() && IsWindowVisible(hwnd).as_bool() {
                    let _ = SetForegroundWindow(hwnd);
                }
            }
        }
    }

    fn hide_overlay_smart(shared: &SharedState) {
        shared.is_visible.store(false, Ordering::SeqCst);
        post_msg_shared(shared, WM_APP_HIDE);
        let should_consider_restore = shared
            .was_main_open_before_overlay
            .swap(false, Ordering::SeqCst);
        if should_consider_restore {
            let fg_after_hide = shared.fg_after_auto_hide.swap(0, Ordering::SeqCst);
            let cur_fg = unsafe { GetForegroundWindow().0 as isize };
            let overlay_raw = shared.overlay_hwnd.load(Ordering::Relaxed);
            if fg_after_hide == 0 || cur_fg == fg_after_hide || cur_fg == overlay_raw {
                set_main_overlay_styles_raw(shared, false, false);
                shared.emit(PlatformEvent::ShowMainWindow {
                    focus_search: false,
                    overlay_browse: false,
                });
            }
        }
    }

    fn set_main_overlay_styles_raw(shared: &SharedState, no_activate: bool, topmost: bool) {
        MAIN_NO_ACTIVATE_GUARD.store(no_activate, Ordering::SeqCst);
        let raw = shared.main_hwnd.load(Ordering::Relaxed);
        if raw == 0 {
            return;
        }
        let hwnd = HWND(raw as *mut c_void);
        unsafe {
            let ex = get_ex_style(hwnd);
            let flag = WS_EX_NOACTIVATE.0 as isize;
            let next_ex = if no_activate { ex | flag } else { ex & !flag };
            if next_ex != ex {
                set_ex_style(hwnd, next_ex);
            }
            let insert_after = if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST };
            let _ = SetWindowPos(
                hwnd,
                Some(insert_after),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }

    unsafe extern "system" fn main_overlay_subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _uid_subclass: usize,
        _dw_ref_data: usize,
    ) -> LRESULT {
        unsafe {
            if MAIN_NO_ACTIVATE_GUARD.load(Ordering::Relaxed) {
                match msg {
                    WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
                    WM_NCACTIVATE if wparam.0 != 0 => {
                        return DefSubclassProc(hwnd, msg, WPARAM(0), lparam);
                    }
                    WM_NCLBUTTONDOWN | WM_NCLBUTTONUP_MSG => {
                        let hit = wparam.0 as u32;
                        if hit == HTCLOSE || hit == HTMINBUTTON {
                            MAIN_NO_ACTIVATE_GUARD.store(false, Ordering::SeqCst);
                            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                            return LRESULT(0);
                        }
                    }
                    WM_SYSCOMMAND_MSG => {
                        let cmd = wparam.0 & 0xFFF0;
                        if cmd == SC_CLOSE_CMD || cmd == SC_MINIMIZE_CMD {
                            MAIN_NO_ACTIVATE_GUARD.store(false, Ordering::SeqCst);
                            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                            return LRESULT(0);
                        }
                    }
                    _ => {}
                }
            }
            DefSubclassProc(hwnd, msg, wparam, lparam)
        }
    }

    fn expand_main_from_overlay(shared: &SharedState, focus_search: bool) {
        capture_external_foreground_raw(shared);
        shared.overlay_session_seq.fetch_add(1, Ordering::SeqCst);
        shared
            .was_main_open_before_overlay
            .store(false, Ordering::SeqCst);
        shared.overlay_opened_main.store(true, Ordering::SeqCst);
        shared.is_visible.store(false, Ordering::SeqCst);
        post_msg_shared(shared, WM_APP_HIDE);

        let raw = shared.main_hwnd.load(Ordering::Relaxed);
        if raw != 0 {
            let hwnd = HWND(raw as *mut c_void);
            unsafe {
                if focus_search {
                    set_main_overlay_styles_raw(shared, false, true);
                    if IsIconic(hwnd).as_bool() {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                    } else {
                        let _ = ShowWindow(hwnd, SW_SHOW);
                    }
                    let _ = SetForegroundWindow(hwnd);
                } else {
                    set_main_overlay_styles_raw(shared, true, true);
                    if IsIconic(hwnd).as_bool() {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                    }
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
        }

        shared.emit(PlatformEvent::ShowMainWindow {
            focus_search,
            overlay_browse: !focus_search,
        });
    }

    struct GdiSurface {
        mem_dc: HDC,
        bitmap: HBITMAP,
        old_obj: HGDIOBJ,
        px_w: i32,
        px_h: i32,
    }

    impl GdiSurface {
        unsafe fn new(px_w: i32, px_h: i32) -> Option<Self> {
            unsafe {
                let screen_dc = GetDC(None);
                let mem_dc = CreateCompatibleDC(Some(screen_dc));
                if mem_dc.is_invalid() {
                    let _ = ReleaseDC(None, screen_dc);
                    return None;
                }
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: px_w,
                        biHeight: -px_h,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut bits: *mut c_void = std::ptr::null_mut();
                let bitmap =
                    match CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                        Ok(b) => b,
                        Err(_) => {
                            let _ = DeleteDC(mem_dc);
                            let _ = ReleaseDC(None, screen_dc);
                            return None;
                        }
                    };
                let old_obj = SelectObject(mem_dc, HGDIOBJ(bitmap.0));
                let _ = ReleaseDC(None, screen_dc);
                Some(Self {
                    mem_dc,
                    bitmap,
                    old_obj,
                    px_w,
                    px_h,
                })
            }
        }
    }

    impl Drop for GdiSurface {
        fn drop(&mut self) {
            unsafe {
                SelectObject(self.mem_dc, self.old_obj);
                let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
                let _ = DeleteDC(self.mem_dc);
            }
        }
    }

    struct OverlayResources {
        d2d_factory: ID2D1Factory,
        _dwrite_factory: IDWriteFactory,
        wic_factory: Option<IWICImagingFactory>,
        rt: ID2D1DCRenderTarget,
        round_stroke: ID2D1StrokeStyle,
        fmt_header: IDWriteTextFormat,
        fmt_title: IDWriteTextFormat,
        fmt_artist: IDWriteTextFormat,
        fmt_time_left: IDWriteTextFormat,
        fmt_time_right: IDWriteTextFormat,
        fmt_opacity_pct: IDWriteTextFormat,
        fmt_note: IDWriteTextFormat,
        fmt_pl_header: IDWriteTextFormat,
        fmt_pl_title: IDWriteTextFormat,
        fmt_pl_sub: IDWriteTextFormat,
        fmt_badge: IDWriteTextFormat,
        surface: GdiSurface,
        cover_bitmap: Option<ID2D1Bitmap>,
    }

    impl OverlayResources {
        unsafe fn new(dpi: u32) -> Option<Self> {
            unsafe {
                let d2d_factory: ID2D1Factory =
                    D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()?;
                let dwrite_factory: IDWriteFactory =
                    DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
                let wic_factory: Option<IWICImagingFactory> =
                    CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok();

                let rt = create_dc_rt(&d2d_factory)?;
                let round_stroke = d2d_factory
                    .CreateStrokeStyle(
                        &D2D1_STROKE_STYLE_PROPERTIES {
                            startCap: D2D1_CAP_STYLE_ROUND,
                            endCap: D2D1_CAP_STYLE_ROUND,
                            dashCap: D2D1_CAP_STYLE_ROUND,
                            lineJoin: D2D1_LINE_JOIN_ROUND,
                            miterLimit: 10.0,
                            dashStyle: D2D1_DASH_STYLE_SOLID,
                            dashOffset: 0.0,
                        },
                        None,
                    )
                    .ok()?;

                let fmt_header = make_text_format(
                    &dwrite_factory,
                    w!("Segoe UI"),
                    DWRITE_FONT_WEIGHT_SEMI_BOLD,
                    12.0,
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    true,
                )?;
                let fmt_title = make_text_format(
                    &dwrite_factory,
                    w!("Segoe UI"),
                    DWRITE_FONT_WEIGHT_BOLD,
                    13.0,
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    true,
                )?;
                let fmt_artist = make_text_format(
                    &dwrite_factory,
                    w!("Segoe UI"),
                    DWRITE_FONT_WEIGHT_NORMAL,
                    11.5,
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    true,
                )?;
                let fmt_time_left = make_text_format(
                    &dwrite_factory,
                    w!("Consolas"),
                    DWRITE_FONT_WEIGHT_NORMAL,
                    11.0,
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    false,
                )?;
                let fmt_time_right = make_text_format(
                    &dwrite_factory,
                    w!("Consolas"),
                    DWRITE_FONT_WEIGHT_NORMAL,
                    11.0,
                    DWRITE_TEXT_ALIGNMENT_TRAILING,
                    false,
                )?;
                let fmt_opacity_pct = make_text_format(
                    &dwrite_factory,
                    w!("Consolas"),
                    DWRITE_FONT_WEIGHT_NORMAL,
                    10.5,
                    DWRITE_TEXT_ALIGNMENT_CENTER,
                    false,
                )?;
                let fmt_note = make_text_format(
                    &dwrite_factory,
                    w!("Segoe UI Symbol"),
                    DWRITE_FONT_WEIGHT_BOLD,
                    16.0,
                    DWRITE_TEXT_ALIGNMENT_CENTER,
                    false,
                )?;
                let fmt_pl_header = make_text_format(
                    &dwrite_factory,
                    w!("Segoe UI"),
                    DWRITE_FONT_WEIGHT_SEMI_BOLD,
                    10.0,
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    false,
                )?;
                let fmt_pl_title = make_text_format(
                    &dwrite_factory,
                    w!("Segoe UI"),
                    DWRITE_FONT_WEIGHT_SEMI_BOLD,
                    11.5,
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    true,
                )?;
                let fmt_pl_sub = make_text_format(
                    &dwrite_factory,
                    w!("Segoe UI"),
                    DWRITE_FONT_WEIGHT_NORMAL,
                    10.0,
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    true,
                )?;
                let fmt_badge = make_text_format(
                    &dwrite_factory,
                    w!("Segoe UI"),
                    DWRITE_FONT_WEIGHT_BOLD,
                    8.5,
                    DWRITE_TEXT_ALIGNMENT_CENTER,
                    false,
                )?;

                let (px_w, px_h) = scaled_size(dpi, false, 0.0);
                let surface = GdiSurface::new(px_w, px_h)?;

                Some(Self {
                    d2d_factory,
                    _dwrite_factory: dwrite_factory,
                    wic_factory,
                    rt,
                    round_stroke,
                    fmt_header,
                    fmt_title,
                    fmt_artist,
                    fmt_time_left,
                    fmt_time_right,
                    fmt_opacity_pct,
                    fmt_note,
                    fmt_pl_header,
                    fmt_pl_title,
                    fmt_pl_sub,
                    fmt_badge,
                    surface,
                    cover_bitmap: None,
                })
            }
        }

        unsafe fn recreate_rt(&mut self) {
            unsafe {
                if let Some(rt) = create_dc_rt(&self.d2d_factory) {
                    self.rt = rt;
                    self.cover_bitmap = None;
                }
            }
        }

        unsafe fn ensure_surface_size(&mut self, dpi: u32, opacity_bar_open: bool, drawer_h: f32) {
            unsafe {
                let (px_w, px_h) = scaled_size(dpi, opacity_bar_open, drawer_h);
                if (self.surface.px_w != px_w || self.surface.px_h != px_h)
                    && let Some(s) = GdiSurface::new(px_w, px_h)
                {
                    self.surface = s;
                }
            }
        }

        unsafe fn decode_cover(&mut self, bytes: &[u8]) {
            unsafe {
                self.cover_bitmap = None;
                if bytes.is_empty() {
                    return;
                }
                let Some(wic) = self.wic_factory.as_ref() else {
                    return;
                };
                let Ok(stream) = wic.CreateStream() else {
                    return;
                };
                if stream.InitializeFromMemory(bytes).is_err() {
                    return;
                }
                let Ok(decoder) = wic.CreateDecoderFromStream(
                    &stream,
                    std::ptr::null(),
                    WICDecodeMetadataCacheOnLoad,
                ) else {
                    return;
                };
                let Ok(frame) = decoder.GetFrame(0) else {
                    return;
                };
                let Ok(converter) = wic.CreateFormatConverter() else {
                    return;
                };
                if converter
                    .Initialize(
                        &frame,
                        &GUID_WICPixelFormat32bppPBGRA,
                        WICBitmapDitherTypeNone,
                        None,
                        0.0,
                        WICBitmapPaletteTypeCustom,
                    )
                    .is_err()
                {
                    return;
                }
                let Ok(scaler) = wic.CreateBitmapScaler() else {
                    return;
                };
                if scaler
                    .Initialize(&converter, 80, 80, WICBitmapInterpolationModeFant)
                    .is_err()
                {
                    return;
                }
                if let Ok(bmp) = self.rt.CreateBitmapFromWicBitmap(&scaler, None) {
                    self.cover_bitmap = Some(bmp);
                }
            }
        }
    }

    unsafe fn create_dc_rt(factory: &ID2D1Factory) -> Option<ID2D1DCRenderTarget> {
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        unsafe { factory.CreateDCRenderTarget(&props).ok() }
    }

    unsafe fn make_text_format(
        dwrite: &IDWriteFactory,
        family: PCWSTR,
        weight: DWRITE_FONT_WEIGHT,
        size: f32,
        align: DWRITE_TEXT_ALIGNMENT,
        ellipsis: bool,
    ) -> Option<IDWriteTextFormat> {
        unsafe {
            let fmt = dwrite
                .CreateTextFormat(
                    family,
                    None,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!(""),
                )
                .ok()?;
            let _ = fmt.SetTextAlignment(align);
            let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            if ellipsis && let Ok(sign) = dwrite.CreateEllipsisTrimmingSign(&fmt) {
                let trimming = DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    delimiter: 0,
                    delimiterCount: 0,
                };
                let _ = fmt.SetTrimming(&trimming, &sign);
            }
            Some(fmt)
        }
    }

    #[inline]
    fn card_total_w(opacity_bar_open: bool) -> f32 {
        if opacity_bar_open {
            CARD_W + OPACITY_STRIP_W
        } else {
            CARD_W
        }
    }

    #[inline]
    fn playlist_drawer_height(open: bool, count: usize) -> f32 {
        if !open {
            0.0
        } else if count == 0 {
            PL_DRAWER_HEADER_H + 36.0
        } else {
            PL_DRAWER_HEADER_H + (count.min(PL_MAX_VISIBLE_ROWS) as f32) * PL_ROW_H + 8.0
        }
    }

    #[inline]
    fn card_total_h(drawer_h: f32) -> f32 {
        CARD_H + drawer_h
    }

    #[inline]
    fn scaled_size(dpi: u32, opacity_bar_open: bool, drawer_h: f32) -> (i32, i32) {
        let s = (dpi.max(96) as f32) / 96.0;
        let win_w = card_total_w(opacity_bar_open) + PAD * 2.0;
        let win_h = card_total_h(drawer_h) + PAD * 2.0;
        ((win_w * s).round() as i32, (win_h * s).round() as i32)
    }

    #[inline]
    fn rgba(r: u8, g: u8, b: u8, a: f32) -> D2D1_COLOR_F {
        D2D1_COLOR_F {
            r: (r as f32) / 255.0,
            g: (g as f32) / 255.0,
            b: (b as f32) / 255.0,
            a,
        }
    }

    #[inline]
    fn format_mmss(secs: f64) -> String {
        let total = secs.max(0.0).floor() as u64;
        let hours = total / 3600;
        let mins = (total % 3600) / 60;
        let rem = total % 60;
        if hours > 0 {
            format!("{hours}:{mins:02}:{rem:02}")
        } else {
            format!("{mins:02}:{rem:02}")
        }
    }

    #[inline]
    fn lparam_x(lp: LPARAM) -> i32 {
        (lp.0 as u32 & 0xFFFF) as i16 as i32
    }

    #[inline]
    fn lparam_y(lp: LPARAM) -> i32 {
        ((lp.0 as u32 >> 16) & 0xFFFF) as i16 as i32
    }

    #[inline]
    fn wheel_delta(wp: WPARAM) -> i16 {
        ((wp.0 as u32 >> 16) & 0xFFFF) as i16
    }

    #[inline]
    fn in_rect(x: f32, y: f32, l: f32, t: f32, r: f32, b: f32) -> bool {
        x >= l && x <= r && y >= t && y <= b
    }

    #[inline]
    fn in_circle(x: f32, y: f32, cx: f32, cy: f32, r: f32) -> bool {
        let dx = x - cx;
        let dy = y - cy;
        dx * dx + dy * dy <= r * r
    }

    fn header_btn_rect(index_from_right: usize) -> (f32, f32, f32, f32) {
        let right_edge = PAD + CARD_W - 10.0;
        let size = 22.0;
        let gap = 4.0;
        let r = right_edge - (index_from_right as f32) * (size + gap);
        let l = r - size;
        let t = PAD + 6.0;
        let b = t + size;
        (l, t, r, b)
    }

    fn hit_test(
        dip_x: f32,
        dip_y: f32,
        opacity_bar_open: bool,
        playlist_drawer_open: bool,
        playlist_count: usize,
        playlist_scroll: usize,
    ) -> HitZone {
        let total_w = card_total_w(opacity_bar_open);
        let drawer_h = playlist_drawer_height(playlist_drawer_open, playlist_count);
        let total_h = card_total_h(drawer_h);

        if !in_rect(dip_x, dip_y, PAD, PAD, PAD + total_w, PAD + total_h) {
            return HitZone::None;
        }
        if opacity_bar_open && dip_x >= OP_STRIP_L {
            if in_rect(
                dip_x,
                dip_y,
                OP_STRIP_L,
                PAD + 28.0,
                PAD + total_w,
                PAD + CARD_H - 18.0,
            ) {
                return HitZone::OpacityBar;
            }
            return HitZone::OpacityToggleBtn;
        }
        if playlist_drawer_open && dip_y >= PAD + CARD_H {
            let list_top = PAD + CARD_H + PL_DRAWER_HEADER_H;
            if dip_y >= list_top && playlist_count > 0 {
                let rel_row = ((dip_y - list_top) / PL_ROW_H).floor() as isize;
                if rel_row >= 0 && (rel_row as usize) < PL_MAX_VISIBLE_ROWS {
                    let item_idx = playlist_scroll + (rel_row as usize);
                    if item_idx < playlist_count
                        && in_rect(
                            dip_x,
                            dip_y,
                            PAD + 8.0,
                            list_top,
                            PAD + CARD_W - 8.0,
                            PAD + total_h - 4.0,
                        )
                    {
                        return HitZone::PlaylistItem(item_idx);
                    }
                }
            }
            return HitZone::PlaylistDrawer;
        }
        let (cl, ct, cr, cb) = header_btn_rect(0);
        if in_rect(dip_x, dip_y, cl, ct, cr, cb) {
            return HitZone::CloseBtn;
        }
        let (el, et, er, eb) = header_btn_rect(1);
        if in_rect(dip_x, dip_y, el, et, er, eb) {
            return HitZone::ExpandBtn;
        }
        let (sl, st, sr, sb) = header_btn_rect(2);
        if in_rect(dip_x, dip_y, sl, st, sr, sb) {
            return HitZone::SearchBtn;
        }
        let (pl, pt, pr, pb) = header_btn_rect(3);
        if in_rect(dip_x, dip_y, pl, pt, pr, pb) {
            return HitZone::PlaylistsBtn;
        }
        if dip_y <= PAD + HEADER_H {
            return HitZone::Drag;
        }
        if in_rect(dip_x, dip_y, OP_BTN_L, OP_BTN_T, OP_BTN_R, OP_BTN_B) {
            return HitZone::OpacityToggleBtn;
        }
        if in_rect(
            dip_x,
            dip_y,
            SEEK_X1 - 6.0,
            SEEK_Y - 11.0,
            SEEK_X2 + 6.0,
            SEEK_Y + 11.0,
        ) {
            return HitZone::SeekBar;
        }
        if in_circle(dip_x, dip_y, PLAY_CX, CTRL_Y, 20.0) {
            return HitZone::PlayBtn;
        }
        if in_circle(dip_x, dip_y, PREV_CX, CTRL_Y, 16.0) {
            return HitZone::PrevBtn;
        }
        if in_circle(dip_x, dip_y, NEXT_CX, CTRL_Y, 16.0) {
            return HitZone::NextBtn;
        }
        if in_circle(dip_x, dip_y, SHUF_CX, CTRL_Y, 15.0) {
            return HitZone::ShuffleBtn;
        }
        if in_circle(dip_x, dip_y, REP_CX, CTRL_Y, 15.0) {
            return HitZone::RepeatBtn;
        }
        if in_rect(
            dip_x,
            dip_y,
            PAD + 10.0,
            VOL_Y - 12.0,
            MUTE_CX + 12.0,
            VOL_Y + 12.0,
        ) {
            return HitZone::MuteBtn;
        }
        if in_rect(
            dip_x,
            dip_y,
            VOL_X1 - 4.0,
            VOL_Y - 12.0,
            VOL_X2 + 6.0,
            VOL_Y + 12.0,
        ) {
            return HitZone::VolBar;
        }
        HitZone::Drag
    }

    struct OverlayWndState {
        shared: Arc<SharedState>,
        res: OverlayResources,
        dpi: u32,
        opacity_bar_open: bool,
        playlist_drawer_open: bool,
        playlist_scroll: usize,
        hot: HitZone,
        drag: DragMode,
        drag_start_cursor: POINT,
        drag_start_win: POINT,
        tracking_mouse: bool,
        timer_running: bool,
        seek_preview_secs: Option<f64>,
        last_drag_paint: Instant,
        last_vol_emit: Instant,
        last_opacity_emit: Instant,
        last_drawn_sec: i64,
        last_drawn_playing: bool,
    }

    impl OverlayWndState {
        fn current_playlist_count(&self) -> usize {
            self.shared
                .playback
                .lock()
                .map(|p| p.playlists.len())
                .unwrap_or(0)
        }

        fn current_drawer_h(&self) -> f32 {
            playlist_drawer_height(self.playlist_drawer_open, self.current_playlist_count())
        }

        unsafe fn ensure_timer(&mut self, hwnd: HWND) {
            unsafe {
                let visible = self.shared.is_visible.load(Ordering::Relaxed);
                let playing = self
                    .shared
                    .playback
                    .lock()
                    .map(|p| p.is_playing && p.duration_secs > 0.0)
                    .unwrap_or(false);
                let need_timer = visible && playing;
                if need_timer && !self.timer_running {
                    let _ = SetTimer(Some(hwnd), TIMER_TICK_ID, TIMER_TICK_MS, None);
                    self.timer_running = true;
                } else if !need_timer && self.timer_running {
                    let _ = KillTimer(Some(hwnd), TIMER_TICK_ID);
                    self.timer_running = false;
                }
            }
        }

        unsafe fn paint(&mut self, hwnd: HWND) {
            unsafe {
                let snap = self
                    .shared
                    .playback
                    .lock()
                    .map(|p| p.clone())
                    .unwrap_or_default();

                let max_scroll = snap.playlists.len().saturating_sub(PL_MAX_VISIBLE_ROWS);
                if self.playlist_scroll > max_scroll {
                    self.playlist_scroll = max_scroll;
                }
                let drawer_h =
                    playlist_drawer_height(self.playlist_drawer_open, snap.playlists.len());
                let (px_w, px_h) = scaled_size(self.dpi, self.opacity_bar_open, drawer_h);
                let size_changed =
                    self.res.surface.px_w != px_w || self.res.surface.px_h != px_h;
                self.res
                    .ensure_surface_size(self.dpi, self.opacity_bar_open, drawer_h);
                if size_changed {
                    let mut rc = RECT::default();
                    if GetWindowRect(hwnd, &mut rc).is_ok() {
                        let (cx, cy) = clamp_pos_to_monitor(rc.left, rc.top, px_w, px_h);
                        let _ = SetWindowPos(
                            hwnd,
                            Some(HWND_TOPMOST),
                            cx,
                            cy,
                            px_w,
                            px_h,
                            SWP_NOACTIVATE,
                        );
                    }
                }

                let cur_pos = self
                    .seek_preview_secs
                    .unwrap_or_else(|| snap.live_position());
                self.last_drawn_sec = cur_pos.floor() as i64;
                self.last_drawn_playing = snap.is_playing;

                let rect = RECT {
                    left: 0,
                    top: 0,
                    right: self.res.surface.px_w,
                    bottom: self.res.surface.px_h,
                };

                if self.res.rt.BindDC(self.res.surface.mem_dc, &rect).is_err() {
                    self.res.recreate_rt();
                    let _ = self.res.rt.BindDC(self.res.surface.mem_dc, &rect);
                }

                let dpi_f = self.dpi.max(96) as f32;
                self.res.rt.SetDpi(dpi_f, dpi_f);
                self.res
                    .rt
                    .SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                self.res
                    .rt
                    .SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);

                self.res.rt.BeginDraw();
                self.res.rt.Clear(Some(&D2D1_COLOR_F {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 0.0,
                }));

                let opacity_pct = self
                    .shared
                    .opacity_pct
                    .load(Ordering::Relaxed)
                    .clamp(MIN_OVERLAY_OPACITY, MAX_OVERLAY_OPACITY);

                let _ = self.draw_card(&snap, cur_pos, opacity_pct, drawer_h);

                if self.res.rt.EndDraw(None, None).is_err() {
                    self.res.recreate_rt();
                    return;
                }

                let screen_dc = GetDC(None);
                let size = SIZE {
                    cx: self.res.surface.px_w,
                    cy: self.res.surface.px_h,
                };
                let pt_src = POINT { x: 0, y: 0 };
                let alpha_u8 = ((opacity_pct as f32 / 100.0) * 255.0)
                    .round()
                    .clamp(64.0, 255.0) as u8;
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: alpha_u8,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let _ = UpdateLayeredWindow(
                    hwnd,
                    Some(screen_dc),
                    None,
                    Some(&size),
                    Some(self.res.surface.mem_dc),
                    Some(&pt_src),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                );
                let _ = ReleaseDC(None, screen_dc);
            }
        }

        unsafe fn draw_card(
            &self,
            snap: &PlaybackSnapshot,
            cur_pos: f64,
            opacity_pct: u8,
            drawer_h: f32,
        ) -> windows::core::Result<()> {
            unsafe {
                let rt = &self.res.rt;
                let total_w = card_total_w(self.opacity_bar_open);
                let total_h = card_total_h(drawer_h);

                for (expand, dy, alpha) in [
                    (7.0_f32, 3.0_f32, 0.08_f32),
                    (4.0, 2.0, 0.14),
                    (1.5, 1.0, 0.22),
                ] {
                    let sh_brush = rt.CreateSolidColorBrush(&rgba(0, 0, 0, alpha), None)?;
                    let sh_rect = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: PAD - expand,
                            top: PAD - expand + dy,
                            right: PAD + total_w + expand,
                            bottom: PAD + total_h + expand + dy,
                        },
                        radiusX: CARD_R + expand * 0.5,
                        radiusY: CARD_R + expand * 0.5,
                    };
                    rt.FillRoundedRectangle(&sh_rect, &sh_brush);
                }

                let card_rect = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: PAD,
                        top: PAD,
                        right: PAD + total_w,
                        bottom: PAD + total_h,
                    },
                    radiusX: CARD_R,
                    radiusY: CARD_R,
                };
                let bg_brush = rt.CreateSolidColorBrush(&rgba(16, 18, 22, 0.94), None)?;
                rt.FillRoundedRectangle(&card_rect, &bg_brush);

                let border_color = if self.drag == DragMode::Window {
                    rgba(255, 0, 51, 0.50)
                } else {
                    rgba(255, 255, 255, 0.14)
                };
                let border_brush = rt.CreateSolidColorBrush(&border_color, None)?;
                rt.DrawRoundedRectangle(&card_rect, &border_brush, 1.0, None);

                let div_brush = rt.CreateSolidColorBrush(&rgba(255, 255, 255, 0.09), None)?;
                rt.DrawLine(
                    pt(PAD + 1.0, PAD + HEADER_H),
                    pt(PAD + CARD_W - 1.0, PAD + HEADER_H),
                    &div_brush,
                    1.0,
                    None,
                );

                let dot_cx = PAD + 18.0;
                let dot_cy = PAD + HEADER_H * 0.5;
                let glow_brush = rt.CreateSolidColorBrush(&rgba(255, 0, 51, 0.28), None)?;
                rt.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: pt(dot_cx, dot_cy),
                        radiusX: 7.5,
                        radiusY: 7.5,
                    },
                    &glow_brush,
                );
                let accent_brush = rt.CreateSolidColorBrush(&rgba(255, 0, 51, 1.0), None)?;
                rt.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: pt(dot_cx, dot_cy),
                        radiusX: 4.5,
                        radiusY: 4.5,
                    },
                    &accent_brush,
                );

                let white_brush = rt.CreateSolidColorBrush(&rgba(245, 245, 248, 0.96), None)?;
                let header_text: Vec<u16> = "MioTune Overlay".encode_utf16().collect();
                let header_rect = D2D_RECT_F {
                    left: PAD + 30.0,
                    top: PAD + 2.0,
                    right: PAD + CARD_W - 118.0,
                    bottom: PAD + HEADER_H - 1.0,
                };
                rt.DrawText(
                    &header_text,
                    &self.res.fmt_header,
                    &header_rect,
                    &white_brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );

                let hover_fill = rt.CreateSolidColorBrush(&rgba(255, 255, 255, 0.14), None)?;
                let active_fill = rt.CreateSolidColorBrush(&rgba(255, 0, 51, 0.24), None)?;
                let icon_muted = rt.CreateSolidColorBrush(&rgba(255, 255, 255, 0.68), None)?;
                let icon_bright = rt.CreateSolidColorBrush(&rgba(255, 255, 255, 0.98), None)?;

                // Playlists Drawer button (index 3)
                let (pl_l, pl_t, pl_r, pl_b) = header_btn_rect(3);
                let pl_hot = self.hot == HitZone::PlaylistsBtn;
                if self.playlist_drawer_open || pl_hot {
                    let bg = if self.playlist_drawer_open {
                        &active_fill
                    } else {
                        &hover_fill
                    };
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: pl_l,
                                top: pl_t,
                                right: pl_r,
                                bottom: pl_b,
                            },
                            radiusX: 5.0,
                            radiusY: 5.0,
                        },
                        bg,
                    );
                }
                let pl_brush = if self.playlist_drawer_open {
                    &accent_brush
                } else if pl_hot {
                    &icon_bright
                } else {
                    &icon_muted
                };
                let pcx = (pl_l + pl_r) * 0.5;
                let pcy = (pl_t + pl_b) * 0.5;
                rt.DrawLine(
                    pt(pcx - 5.2, pcy - 3.8),
                    pt(pcx + 4.8, pcy - 3.8),
                    pl_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(pcx - 5.2, pcy),
                    pt(pcx + 1.8, pcy),
                    pl_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(pcx - 5.2, pcy + 3.8),
                    pt(pcx + 0.5, pcy + 3.8),
                    pl_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                self.fill_triangle(
                    pt(pcx + 2.4, pcy + 0.6),
                    pt(pcx + 6.4, pcy + 3.2),
                    pt(pcx + 2.4, pcy + 5.8),
                    pl_brush,
                )?;

                // Search button (index 2)
                let (sl, st, sr, sb) = header_btn_rect(2);
                let s_hot = self.hot == HitZone::SearchBtn;
                if s_hot {
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: sl,
                                top: st,
                                right: sr,
                                bottom: sb,
                            },
                            radiusX: 5.0,
                            radiusY: 5.0,
                        },
                        &hover_fill,
                    );
                }
                let sb_brush = if s_hot { &icon_bright } else { &icon_muted };
                let scx = (sl + sr) * 0.5 - 1.2;
                let scy = (st + sb) * 0.5 - 1.2;
                rt.DrawEllipse(
                    &D2D1_ELLIPSE {
                        point: pt(scx, scy ),
                        radiusX: 4.3,
                        radiusY: 4.3,
                    },
                    sb_brush,
                    1.5,
                    None,
                );
                rt.DrawLine(
                    pt(scx + 3.1, scy + 3.1),
                    pt(scx + 6.4, scy + 6.4),
                    sb_brush,
                    1.6,
                    &self.res.round_stroke,
                );

                // Expand button (index 1)
                let (el, et, er, eb) = header_btn_rect(1);
                let e_hot = self.hot == HitZone::ExpandBtn;
                if e_hot {
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: el,
                                top: et,
                                right: er,
                                bottom: eb,
                            },
                            radiusX: 5.0,
                            radiusY: 5.0,
                        },
                        &hover_fill,
                    );
                }
                let eb_brush = if e_hot { &icon_bright } else { &icon_muted };
                let ecx = (el + er) * 0.5;
                let ecy = (et + eb) * 0.5;
                rt.DrawLine(
                    pt(ecx - 4.5, ecy + 4.5),
                    pt(ecx + 4.5, ecy - 4.5),
                    eb_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(ecx + 0.5, ecy - 4.5),
                    pt(ecx + 4.5, ecy - 4.5),
                    eb_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(ecx + 4.5, ecy - 4.5),
                    pt(ecx + 4.5, ecy - 0.5),
                    eb_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(ecx - 4.5, ecy + 0.5),
                    pt(ecx - 4.5, ecy + 4.5),
                    eb_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(ecx - 4.5, ecy + 4.5),
                    pt(ecx - 0.5, ecy + 4.5),
                    eb_brush,
                    1.5,
                    &self.res.round_stroke,
                );

                // Close button X (index 0)
                let (cl, ct, cr, cb) = header_btn_rect(0);
                let c_hot = self.hot == HitZone::CloseBtn;
                if c_hot {
                    let close_hover = rt.CreateSolidColorBrush(&rgba(255, 0, 51, 0.28), None)?;
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: cl,
                                top: ct,
                                right: cr,
                                bottom: cb,
                            },
                            radiusX: 5.0,
                            radiusY: 5.0,
                        },
                        &close_hover,
                    );
                }
                let cb_brush = if c_hot { &icon_bright } else { &icon_muted };
                let ccx = (cl + cr) * 0.5;
                let ccy = (ct + cb) * 0.5;
                rt.DrawLine(
                    pt(ccx - 4.0, ccy - 4.0),
                    pt(ccx + 4.0, ccy + 4.0),
                    cb_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(ccx + 4.0, ccy - 4.0),
                    pt(ccx - 4.0, ccy + 4.0),
                    cb_brush,
                    1.5,
                    &self.res.round_stroke,
                );

                // Cover art
                let art_rr = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: ART_X,
                        top: ART_Y,
                        right: ART_X + ART_SIZE,
                        bottom: ART_Y + ART_SIZE,
                    },
                    radiusX: 6.0,
                    radiusY: 6.0,
                };
                if let Some(bmp) = self.res.cover_bitmap.as_ref() {
                    let bmp_props = D2D1_BITMAP_BRUSH_PROPERTIES {
                        extendModeX: D2D1_EXTEND_MODE_CLAMP,
                        extendModeY: D2D1_EXTEND_MODE_CLAMP,
                        interpolationMode: D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                    };
                    let scale = ART_SIZE / 80.0;
                    let brush_props = D2D1_BRUSH_PROPERTIES {
                        opacity: 1.0,
                        transform: Matrix3x2 {
                            M11: scale,
                            M12: 0.0,
                            M21: 0.0,
                            M22: scale,
                            M31: ART_X,
                            M32: ART_Y,
                        },
                    };
                    if let Ok(bmp_brush) =
                        rt.CreateBitmapBrush(bmp, Some(&bmp_props), Some(&brush_props))
                    {
                        rt.FillRoundedRectangle(&art_rr, &bmp_brush);
                    }
                } else {
                    let fallback_bg = rt.CreateSolidColorBrush(&rgba(182, 12, 48, 1.0), None)?;
                    rt.FillRoundedRectangle(&art_rr, &fallback_bg);
                    let note: Vec<u16> = "♪".encode_utf16().collect();
                    rt.DrawText(
                        &note,
                        &self.res.fmt_note,
                        &art_rr.rect,
                        &white_brush,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }

                let text_left = ART_X + ART_SIZE + 11.0;
                let text_right = OP_BTN_L - 6.0;
                let title_u16: Vec<u16> = snap.title.encode_utf16().collect();
                let artist_u16: Vec<u16> = snap.artist.encode_utf16().collect();
                let artist_brush = rt.CreateSolidColorBrush(&rgba(255, 255, 255, 0.58), None)?;

                rt.DrawText(
                    &title_u16,
                    &self.res.fmt_title,
                    &D2D_RECT_F {
                        left: text_left,
                        top: ART_Y + 2.0,
                        right: text_right,
                        bottom: ART_Y + 21.0,
                    },
                    &white_brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
                rt.DrawText(
                    &artist_u16,
                    &self.res.fmt_artist,
                    &D2D_RECT_F {
                        left: text_left,
                        top: ART_Y + 21.0,
                        right: text_right,
                        bottom: ART_Y + 39.0,
                    },
                    &artist_brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );

                // Opacity Toggle Button
                let op_hot = self.hot == HitZone::OpacityToggleBtn;
                if self.opacity_bar_open || op_hot {
                    let op_bg = if self.opacity_bar_open {
                        rt.CreateSolidColorBrush(&rgba(255, 0, 51, 0.24), None)?
                    } else {
                        rt.CreateSolidColorBrush(&rgba(255, 255, 255, 0.14), None)?
                    };
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: OP_BTN_L,
                                top: OP_BTN_T,
                                right: OP_BTN_R,
                                bottom: OP_BTN_B,
                            },
                            radiusX: 5.0,
                            radiusY: 5.0,
                        },
                        &op_bg,
                    );
                }
                let op_icon_brush = if self.opacity_bar_open || op_hot {
                    &icon_bright
                } else {
                    &icon_muted
                };
                self.draw_contrast_icon(
                    (OP_BTN_L + OP_BTN_R) * 0.5,
                    (OP_BTN_T + OP_BTN_B) * 0.5,
                    5.0,
                    op_icon_brush,
                )?;

                // Seek bar
                let ratio = if snap.duration_secs > 0.0 {
                    (cur_pos / snap.duration_secs).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                let seek_fill_x = SEEK_X1 + (SEEK_X2 - SEEK_X1) * ratio;
                let track_bg = rt.CreateSolidColorBrush(&rgba(255, 255, 255, 0.22), None)?;

                rt.DrawLine(
                    pt(SEEK_X1, SEEK_Y),
                    pt(SEEK_X2, SEEK_Y),
                    &track_bg,
                    4.5,
                    &self.res.round_stroke,
                );
                if seek_fill_x > SEEK_X1 + 0.5 {
                    rt.DrawLine(
                        pt(SEEK_X1, SEEK_Y),
                        pt(seek_fill_x, SEEK_Y),
                        &accent_brush,
                        4.5,
                        &self.res.round_stroke,
                    );
                }

                let thumb_r = if self.hot == HitZone::SeekBar || self.drag == DragMode::Seek {
                    6.8
                } else {
                    5.8
                };
                let thumb_glow = rt.CreateSolidColorBrush(&rgba(255, 0, 51, 0.35), None)?;
                rt.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: pt(seek_fill_x, SEEK_Y),
                        radiusX: thumb_r + 3.0,
                        radiusY: thumb_r + 3.0,
                    },
                    &thumb_glow,
                );
                rt.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: pt(seek_fill_x, SEEK_Y),
                        radiusX: thumb_r,
                        radiusY: thumb_r,
                    },
                    &accent_brush,
                );
                rt.DrawEllipse(
                    &D2D1_ELLIPSE {
                        point: pt(seek_fill_x, SEEK_Y),
                        radiusX: thumb_r,
                        radiusY: thumb_r,
                    },
                    &white_brush,
                    1.7,
                    None,
                );

                let time_brush = rt.CreateSolidColorBrush(&rgba(255, 255, 255, 0.76), None)?;
                let left_time: Vec<u16> = format_mmss(cur_pos).encode_utf16().collect();
                let right_time: Vec<u16> = format_mmss(snap.duration_secs).encode_utf16().collect();
                let time_rect = D2D_RECT_F {
                    left: SEEK_X1,
                    top: SEEK_Y + 8.0,
                    right: SEEK_X2,
                    bottom: SEEK_Y + 23.0,
                };
                rt.DrawText(
                    &left_time,
                    &self.res.fmt_time_left,
                    &time_rect,
                    &time_brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
                rt.DrawText(
                    &right_time,
                    &self.res.fmt_time_right,
                    &time_rect,
                    &time_brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );

                // Shuffle button
                if self.hot == HitZone::ShuffleBtn {
                    rt.FillEllipse(
                        &D2D1_ELLIPSE {
                            point: pt(SHUF_CX, CTRL_Y),
                            radiusX: 14.5,
                            radiusY: 14.5,
                        },
                        &hover_fill,
                    );
                }
                let shuf_brush = if snap.shuffle_enabled {
                    &accent_brush
                } else if self.hot == HitZone::ShuffleBtn {
                    &icon_bright
                } else {
                    &icon_muted
                };
                rt.DrawLine(
                    pt(SHUF_CX - 6.0, CTRL_Y + 4.2),
                    pt(SHUF_CX + 5.2, CTRL_Y - 4.2),
                    shuf_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(SHUF_CX + 1.8, CTRL_Y - 4.5),
                    pt(SHUF_CX + 5.6, CTRL_Y - 4.4),
                    shuf_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(SHUF_CX + 5.6, CTRL_Y - 4.4),
                    pt(SHUF_CX + 5.2, CTRL_Y - 0.8),
                    shuf_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(SHUF_CX - 6.0, CTRL_Y - 4.2),
                    pt(SHUF_CX - 2.0, CTRL_Y - 1.2),
                    shuf_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(SHUF_CX + 1.4, CTRL_Y + 1.3),
                    pt(SHUF_CX + 5.2, CTRL_Y + 4.2),
                    shuf_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(SHUF_CX + 1.8, CTRL_Y + 4.5),
                    pt(SHUF_CX + 5.6, CTRL_Y + 4.4),
                    shuf_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(SHUF_CX + 5.6, CTRL_Y + 4.4),
                    pt(SHUF_CX + 5.2, CTRL_Y + 0.8),
                    shuf_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                if snap.shuffle_enabled {
                    rt.FillEllipse(
                        &D2D1_ELLIPSE {
                            point: pt(SHUF_CX, CTRL_Y + 11.2),
                            radiusX: 1.9,
                            radiusY: 1.9,
                        },
                        &accent_brush,
                    );
                }

                // Prev button
                if self.hot == HitZone::PrevBtn {
                    rt.FillEllipse(
                        &D2D1_ELLIPSE {
                            point: pt(PREV_CX, CTRL_Y),
                            radiusX: 16.0,
                            radiusY: 16.0,
                        },
                        &hover_fill,
                    );
                }
                let prev_brush = if self.hot == HitZone::PrevBtn {
                    &icon_bright
                } else {
                    &white_brush
                };
                rt.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: PREV_CX - 6.5,
                            top: CTRL_Y - 5.5,
                            right: PREV_CX - 4.3,
                            bottom: CTRL_Y + 5.5,
                        },
                        radiusX: 0.8,
                        radiusY: 0.8,
                    },
                    prev_brush,
                );
                self.fill_triangle(
                    pt(PREV_CX - 3.6, CTRL_Y),
                    pt(PREV_CX + 6.2, CTRL_Y - 5.8),
                    pt(PREV_CX + 6.2, CTRL_Y + 5.8),
                    prev_brush,
                )?;

                // Play / Pause circle
                let play_r = if self.hot == HitZone::PlayBtn {
                    20.0
                } else {
                    18.8
                };
                let pure_white = rt.CreateSolidColorBrush(&rgba(255, 255, 255, 1.0), None)?;
                rt.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: pt(PLAY_CX, CTRL_Y),
                        radiusX: play_r,
                        radiusY: play_r,
                    },
                    &pure_white,
                );
                let dark_icon = rt.CreateSolidColorBrush(&rgba(12, 13, 16, 1.0), None)?;
                if snap.is_playing {
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: PLAY_CX - 5.5,
                                top: CTRL_Y - 6.8,
                                right: PLAY_CX - 1.8,
                                bottom: CTRL_Y + 6.8,
                            },
                            radiusX: 1.0,
                            radiusY: 1.0,
                        },
                        &dark_icon,
                    );
                    rt.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: PLAY_CX + 1.8,
                                top: CTRL_Y - 6.8,
                                right: PLAY_CX + 5.5,
                                bottom: CTRL_Y + 6.8,
                            },
                            radiusX: 1.0,
                            radiusY: 1.0,
                        },
                        &dark_icon,
                    );
                } else {
                    self.fill_triangle(
                        pt(PLAY_CX - 4.5, CTRL_Y - 7.0),
                        pt(PLAY_CX + 7.2, CTRL_Y),
                        pt(PLAY_CX - 4.5, CTRL_Y + 7.0),
                        &dark_icon,
                    )?;
                }

                // Next button
                if self.hot == HitZone::NextBtn {
                    rt.FillEllipse(
                        &D2D1_ELLIPSE {
                            point: pt(NEXT_CX, CTRL_Y),
                            radiusX: 16.0,
                            radiusY: 16.0,
                        },
                        &hover_fill,
                    );
                }
                let next_brush = if self.hot == HitZone::NextBtn {
                    &icon_bright
                } else {
                    &white_brush
                };
                self.fill_triangle(
                    pt(NEXT_CX - 6.2, CTRL_Y - 5.8),
                    pt(NEXT_CX + 3.6, CTRL_Y),
                    pt(NEXT_CX - 6.2, CTRL_Y + 5.8),
                    next_brush,
                )?;
                rt.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: NEXT_CX + 4.3,
                            top: CTRL_Y - 5.5,
                            right: NEXT_CX + 6.5,
                            bottom: CTRL_Y + 5.5,
                        },
                        radiusX: 0.8,
                        radiusY: 0.8,
                    },
                    next_brush,
                );

                // Repeat button (off / all / one)
                let rep_active = snap.repeat_mode == "all" || snap.repeat_mode == "one";
                if self.hot == HitZone::RepeatBtn {
                    rt.FillEllipse(
                        &D2D1_ELLIPSE {
                            point: pt(REP_CX, CTRL_Y),
                            radiusX: 14.5,
                            radiusY: 14.5,
                        },
                        &hover_fill,
                    );
                }
                let rep_brush = if rep_active {
                    &accent_brush
                } else if self.hot == HitZone::RepeatBtn {
                    &icon_bright
                } else {
                    &icon_muted
                };
                rt.DrawLine(
                    pt(REP_CX - 5.5, CTRL_Y - 4.0),
                    pt(REP_CX + 5.2, CTRL_Y - 4.0),
                    rep_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(REP_CX - 5.5, CTRL_Y - 4.0),
                    pt(REP_CX - 5.5, CTRL_Y - 0.5),
                    rep_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(REP_CX + 2.6, CTRL_Y - 6.5),
                    pt(REP_CX + 5.5, CTRL_Y - 4.0),
                    rep_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(REP_CX + 2.6, CTRL_Y - 1.5),
                    pt(REP_CX + 5.5, CTRL_Y - 4.0),
                    rep_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(REP_CX + 5.5, CTRL_Y + 4.0),
                    pt(REP_CX - 5.2, CTRL_Y + 4.0),
                    rep_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(REP_CX + 5.5, CTRL_Y + 4.0),
                    pt(REP_CX + 5.5, CTRL_Y + 0.5),
                    rep_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(REP_CX - 2.6, CTRL_Y + 1.5),
                    pt(REP_CX - 5.5, CTRL_Y + 4.0),
                    rep_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                rt.DrawLine(
                    pt(REP_CX - 2.6, CTRL_Y + 6.5),
                    pt(REP_CX - 5.5, CTRL_Y + 4.0),
                    rep_brush,
                    1.5,
                    &self.res.round_stroke,
                );
                if snap.repeat_mode == "one" {
                    let bx = REP_CX + 6.8;
                    let by = CTRL_Y - 6.2;
                    rt.FillEllipse(
                        &D2D1_ELLIPSE {
                            point: pt(bx, by ),
                            radiusX: 5.0,
                            radiusY: 5.0,
                        },
                        &accent_brush,
                    );
                    let one_u16: Vec<u16> = "1".encode_utf16().collect();
                    rt.DrawText(
                        &one_u16,
                        &self.res.fmt_badge,
                        &D2D_RECT_F {
                            left: bx - 5.0,
                            top: by - 5.5,
                            right: bx + 5.0,
                            bottom: by + 5.5,
                        },
                        &pure_white,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
                if rep_active {
                    rt.FillEllipse(
                        &D2D1_ELLIPSE {
                            point: pt(REP_CX, CTRL_Y + 11.2),
                            radiusX: 1.9,
                            radiusY: 1.9,
                        },
                        &accent_brush,
                    );
                }

                // Volume footer
                rt.DrawLine(
                    pt(SEEK_X1, FOOTER_DIV_Y),
                    pt(SEEK_X2, FOOTER_DIV_Y),
                    &div_brush,
                    1.0,
                    None,
                );
                let spk_brush = if self.hot == HitZone::MuteBtn {
                    &icon_bright
                } else {
                    &icon_muted
                };
                rt.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: MUTE_CX - 6.0,
                            top: VOL_Y - 2.4,
                            right: MUTE_CX - 2.5,
                            bottom: VOL_Y + 2.4,
                        },
                        radiusX: 0.7,
                        radiusY: 0.7,
                    },
                    spk_brush,
                );
                self.fill_triangle(
                    pt(MUTE_CX - 4.0, VOL_Y),
                    pt(MUTE_CX + 1.5, VOL_Y - 5.2),
                    pt(MUTE_CX + 1.5, VOL_Y + 5.2),
                    spk_brush,
                )?;
                if snap.volume <= 0.005 {
                    rt.DrawLine(
                        pt(MUTE_CX + 3.5, VOL_Y - 2.6),
                        pt(MUTE_CX + 7.5, VOL_Y + 2.6),
                        &accent_brush,
                        1.4,
                        &self.res.round_stroke,
                    );
                    rt.DrawLine(
                        pt(MUTE_CX + 7.5, VOL_Y - 2.6),
                        pt(MUTE_CX + 3.5, VOL_Y + 2.6),
                        &accent_brush,
                        1.4,
                        &self.res.round_stroke,
                    );
                } else {
                    rt.DrawLine(
                        pt(MUTE_CX + 4.2, VOL_Y - 2.4),
                        pt(MUTE_CX + 4.2, VOL_Y + 2.4),
                        spk_brush,
                        1.3,
                        &self.res.round_stroke,
                    );
                    if snap.volume > 0.45 {
                        rt.DrawLine(
                            pt(MUTE_CX + 6.8, VOL_Y - 4.0),
                            pt(MUTE_CX + 6.8, VOL_Y + 4.0),
                            spk_brush,
                            1.3,
                            &self.res.round_stroke,
                        );
                    }
                }

                let vol = snap.volume.clamp(0.0, 1.0);
                let vol_fill_x = VOL_X1 + (VOL_X2 - VOL_X1) * vol;
                rt.DrawLine(
                    pt(VOL_X1, VOL_Y),
                    pt(VOL_X2, VOL_Y),
                    &track_bg,
                    3.6,
                    &self.res.round_stroke,
                );
                if vol_fill_x > VOL_X1 + 0.5 {
                    rt.DrawLine(
                        pt(VOL_X1, VOL_Y),
                        pt(vol_fill_x, VOL_Y),
                        &pure_white,
                        3.6,
                        &self.res.round_stroke,
                    );
                }
                let vol_thumb_r = if self.hot == HitZone::VolBar || self.drag == DragMode::Volume {
                    5.6
                } else {
                    4.8
                };
                rt.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: pt(vol_fill_x, VOL_Y),
                        radiusX: vol_thumb_r,
                        radiusY: vol_thumb_r,
                    },
                    &pure_white,
                );
                let pct = (vol * 100.0).round() as i32;
                let pct_u16: Vec<u16> = format!("{pct}%").encode_utf16().collect();
                rt.DrawText(
                    &pct_u16,
                    &self.res.fmt_time_right,
                    &D2D_RECT_F {
                        left: VOL_X2 + 4.0,
                        top: VOL_Y - 8.0,
                        right: SEEK_X2,
                        bottom: VOL_Y + 8.0,
                    },
                    &time_brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );

                // Collapsible Right Opacity Strip
                if self.opacity_bar_open {
                    rt.DrawLine(
                        pt(OP_STRIP_L, PAD + 2.0),
                        pt(OP_STRIP_L, PAD + total_h - 2.0),
                        &div_brush,
                        1.0,
                        None,
                    );
                    self.draw_contrast_icon(OP_STRIP_CX, PAD + 17.0, 4.8, &icon_muted)?;
                    let op_ratio = ((opacity_pct as f32) - (MIN_OVERLAY_OPACITY as f32))
                        / ((MAX_OVERLAY_OPACITY - MIN_OVERLAY_OPACITY) as f32);
                    let op_ratio = op_ratio.clamp(0.0, 1.0);
                    let op_thumb_y = OP_Y_BOT - (OP_Y_BOT - OP_Y_TOP) * op_ratio;

                    rt.DrawLine(
                        pt(OP_STRIP_CX, OP_Y_TOP),
                        pt(OP_STRIP_CX, OP_Y_BOT),
                        &track_bg,
                        4.0,
                        &self.res.round_stroke,
                    );
                    if OP_Y_BOT - op_thumb_y > 0.5 {
                        rt.DrawLine(
                            pt(OP_STRIP_CX, OP_Y_BOT),
                            pt(OP_STRIP_CX, op_thumb_y),
                            &accent_brush,
                            4.0,
                            &self.res.round_stroke,
                        );
                    }
                    let op_r =
                        if self.hot == HitZone::OpacityBar || self.drag == DragMode::Opacity {
                            6.4
                        } else {
                            5.4
                        };
                    rt.FillEllipse(
                        &D2D1_ELLIPSE {
                            point: pt(OP_STRIP_CX, op_thumb_y),
                            radiusX: op_r + 2.6,
                            radiusY: op_r + 2.6,
                        },
                        &thumb_glow,
                    );
                    rt.FillEllipse(
                        &D2D1_ELLIPSE {
                            point: pt(OP_STRIP_CX, op_thumb_y),
                            radiusX: op_r,
                            radiusY: op_r,
                        },
                        &pure_white,
                    );
                    rt.DrawEllipse(
                        &D2D1_ELLIPSE {
                            point: pt(OP_STRIP_CX, op_thumb_y),
                            radiusX: op_r,
                            radiusY: op_r,
                        },
                        &accent_brush,
                        1.8,
                        None,
                    );
                    let op_u16: Vec<u16> = format!("{opacity_pct}").encode_utf16().collect();
                    rt.DrawText(
                        &op_u16,
                        &self.res.fmt_opacity_pct,
                        &D2D_RECT_F {
                            left: OP_STRIP_L + 1.0,
                            top: OP_Y_BOT + 8.0,
                            right: PAD + total_w - 1.0,
                            bottom: PAD + CARD_H - 4.0,
                        },
                        &time_brush,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }

                // Collapsible Bottom Playlist Drawer
                if self.playlist_drawer_open {
                    let drawer_top = PAD + CARD_H;
                    rt.DrawLine(
                        pt(PAD + 1.0, drawer_top),
                        pt(PAD + CARD_W - 1.0, drawer_top),
                        &div_brush,
                        1.0,
                        None,
                    );
                    let pl_head_u16: Vec<u16> = "PLAYLISTS".encode_utf16().collect();
                    rt.DrawText(
                        &pl_head_u16,
                        &self.res.fmt_pl_header,
                        &D2D_RECT_F {
                            left: SEEK_X1,
                            top: drawer_top + 4.0,
                            right: SEEK_X1 + 100.0,
                            bottom: drawer_top + PL_DRAWER_HEADER_H,
                        },
                        &artist_brush,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                    let scrollable = snap.playlists.len() > PL_MAX_VISIBLE_ROWS;
                    let hint_str = if scrollable {
                        "Scroll · Click"
                    } else {
                        "Click to play"
                    };
                    let hint_u16: Vec<u16> = hint_str.encode_utf16().collect();
                    rt.DrawText(
                        &hint_u16,
                        &self.res.fmt_time_right,
                        &D2D_RECT_F {
                            left: SEEK_X1 + 100.0,
                            top: drawer_top + 4.0,
                            right: SEEK_X2,
                            bottom: drawer_top + PL_DRAWER_HEADER_H,
                        },
                        &artist_brush,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );

                    let list_top = drawer_top + PL_DRAWER_HEADER_H;
                    if snap.playlists.is_empty() {
                        let empty_u16: Vec<u16> = "No playlists yet".encode_utf16().collect();
                        rt.DrawText(
                            &empty_u16,
                            &self.res.fmt_pl_sub,
                            &D2D_RECT_F {
                                left: SEEK_X1,
                                top: list_top + 4.0,
                                right: SEEK_X2,
                                bottom: list_top + 28.0,
                            },
                            &artist_brush,
                            D2D1_DRAW_TEXT_OPTIONS_CLIP,
                            DWRITE_MEASURING_MODE_NATURAL,
                        );
                    } else {
                        let row_right = if scrollable {
                            PAD + CARD_W - 18.0
                        } else {
                            PAD + CARD_W - 10.0
                        };
                        let row_active_bg =
                            rt.CreateSolidColorBrush(&rgba(255, 0, 51, 0.17), None)?;
                        let row_active_border =
                            rt.CreateSolidColorBrush(&rgba(255, 0, 51, 0.42), None)?;
                        let row_hover_bg =
                            rt.CreateSolidColorBrush(&rgba(255, 255, 255, 0.10), None)?;
                        let badge_liked_bg =
                            rt.CreateSolidColorBrush(&rgba(255, 0, 51, 0.22), None)?;
                        let badge_pl_bg =
                            rt.CreateSolidColorBrush(&rgba(255, 255, 255, 0.10), None)?;

                        let visible_rows = snap
                            .playlists
                            .len()
                            .saturating_sub(self.playlist_scroll)
                            .min(PL_MAX_VISIBLE_ROWS);

                        for row_i in 0..visible_rows {
                            let item_idx = self.playlist_scroll + row_i;
                            let item = &snap.playlists[item_idx];
                            let ry_top = list_top + (row_i as f32) * PL_ROW_H;
                            let ry_bot = ry_top + PL_ROW_H - 3.0;
                            let row_rr = D2D1_ROUNDED_RECT {
                                rect: D2D_RECT_F {
                                    left: PAD + 10.0,
                                    top: ry_top,
                                    right: row_right,
                                    bottom: ry_bot,
                                },
                                radiusX: 7.0,
                                radiusY: 7.0,
                            };
                            let is_active =
                                snap.active_playlist_id.as_deref() == Some(item.id.as_str());
                            let is_hot = self.hot == HitZone::PlaylistItem(item_idx);
                            if is_active {
                                rt.FillRoundedRectangle(&row_rr, &row_active_bg);
                                rt.DrawRoundedRectangle(&row_rr, &row_active_border, 1.0, None);
                            } else if is_hot {
                                rt.FillRoundedRectangle(&row_rr, &row_hover_bg);
                            }

                            let icon_l = PAD + 16.0;
                            let icon_t = ry_top + 5.5;
                            let icon_rr = D2D1_ROUNDED_RECT {
                                rect: D2D_RECT_F {
                                    left: icon_l,
                                    top: icon_t,
                                    right: icon_l + 20.0,
                                    bottom: icon_t + 20.0,
                                },
                                radiusX: 5.0,
                                radiusY: 5.0,
                            };
                            rt.FillRoundedRectangle(
                                &icon_rr,
                                if item.is_liked {
                                    &badge_liked_bg
                                } else {
                                    &badge_pl_bg
                                },
                            );
                            let glyph_u16: Vec<u16> = (if item.is_liked { "♥" } else { "♫" })
                                .encode_utf16()
                                .collect();
                            rt.DrawText(
                                &glyph_u16,
                                &self.res.fmt_opacity_pct,
                                &icon_rr.rect,
                                if item.is_liked {
                                    &accent_brush
                                } else {
                                    &white_brush
                                },
                                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                                DWRITE_MEASURING_MODE_NATURAL,
                            );

                            let name_l = icon_l + 27.0;
                            let name_r = row_right - 22.0;
                            let name_u16: Vec<u16> = item.name.encode_utf16().collect();
                            rt.DrawText(
                                &name_u16,
                                &self.res.fmt_pl_title,
                                &D2D_RECT_F {
                                    left: name_l,
                                    top: ry_top + 2.0,
                                    right: name_r,
                                    bottom: ry_top + 17.0,
                                },
                                &white_brush,
                                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                                DWRITE_MEASURING_MODE_NATURAL,
                            );
                            let sub_str = if item.track_count == 1 {
                                "1 song".to_string()
                            } else {
                                format!("{} songs", item.track_count)
                            };
                            let sub_u16: Vec<u16> = sub_str.encode_utf16().collect();
                            rt.DrawText(
                                &sub_u16,
                                &self.res.fmt_pl_sub,
                                &D2D_RECT_F {
                                    left: name_l,
                                    top: ry_top + 16.0,
                                    right: name_r,
                                    bottom: ry_bot - 1.0,
                                },
                                &artist_brush,
                                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                                DWRITE_MEASURING_MODE_NATURAL,
                            );

                            let tri_cx = row_right - 11.0;
                            let tri_cy = (ry_top + ry_bot) * 0.5;
                            let tri_brush = if is_active {
                                &accent_brush
                            } else if is_hot {
                                &icon_bright
                            } else {
                                &icon_muted
                            };
                            self.fill_triangle(
                                pt(tri_cx - 2.8, tri_cy - 4.0),
                                pt(tri_cx + 3.8, tri_cy),
                                pt(tri_cx - 2.8, tri_cy + 4.0),
                                tri_brush,
                            )?;
                        }

                        if scrollable {
                            let track_top = list_top + 2.0;
                            let track_bot =
                                list_top + (PL_MAX_VISIBLE_ROWS as f32) * PL_ROW_H - 5.0;
                            let track_h = (track_bot - track_top).max(16.0);
                            let ratio_vis =
                                (PL_MAX_VISIBLE_ROWS as f32) / (snap.playlists.len() as f32);
                            let thumb_h = (track_h * ratio_vis).clamp(18.0, track_h);
                            let max_scroll = snap
                                .playlists
                                .len()
                                .saturating_sub(PL_MAX_VISIBLE_ROWS)
                                .max(1) as f32;
                            let scroll_frac =
                                (self.playlist_scroll as f32 / max_scroll).clamp(0.0, 1.0);
                            let thumb_top = track_top + (track_h - thumb_h) * scroll_frac;
                            let sb_x = PAD + CARD_W - 11.5;
                            let sb_brush =
                                rt.CreateSolidColorBrush(&rgba(255, 255, 255, 0.28), None)?;
                            rt.DrawLine(
                                pt(sb_x, thumb_top),
                                pt(sb_x, thumb_top + thumb_h),
                                &sb_brush,
                                3.0,
                                &self.res.round_stroke,
                            );
                        }
                    }
                }

                Ok(())
            }
        }

        unsafe fn draw_contrast_icon(
            &self,
            cx: f32,
            cy: f32,
            r: f32,
            brush: &ID2D1SolidColorBrush,
        ) -> windows::core::Result<()> {
            unsafe {
                self.res.rt.DrawEllipse(
                    &D2D1_ELLIPSE {
                        point: pt(cx, cy ),
                        radiusX: r,
                        radiusY: r,
                    },
                    brush,
                    1.3,
                    None,
                );
                let geom = self.res.d2d_factory.CreatePathGeometry()?;
                let sink = geom.Open()?;
                let steps = 8usize;
                let start_angle = std::f32::consts::FRAC_PI_2;
                let end_angle = std::f32::consts::FRAC_PI_2 * 3.0;
                let p0 = pt(cx + r * start_angle.cos(), cy + r * start_angle.sin());
                sink.BeginFigure(p0, D2D1_FIGURE_BEGIN_FILLED);
                for i in 1..=steps {
                    let t = (i as f32) / (steps as f32);
                    let ang = start_angle + (end_angle - start_angle) * t;
                    sink.AddLine(pt(cx + r * ang.cos(), cy + r * ang.sin()));
                }
                sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                sink.Close()?;
                self.res.rt.FillGeometry(&geom, brush, None);
                Ok(())
            }
        }

        unsafe fn fill_triangle(
            &self,
            p0: Vector2,
            p1: Vector2,
            p2: Vector2,
            brush: &ID2D1SolidColorBrush,
        ) -> windows::core::Result<()> {
            unsafe {
                let geom = self.res.d2d_factory.CreatePathGeometry()?;
                let sink = geom.Open()?;
                sink.BeginFigure(p0, D2D1_FIGURE_BEGIN_FILLED);
                sink.AddLine(p1);
                sink.AddLine(p2);
                sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                sink.Close()?;
                self.res.rt.FillGeometry(&geom, brush, None);
                Ok(())
            }
        }

        fn apply_seek_from_dip(&mut self, dip_x: f32) -> Option<f64> {
            let dur = self
                .shared
                .playback
                .lock()
                .map(|p| p.duration_secs)
                .unwrap_or(0.0);
            if dur <= 0.0 {
                return None;
            }
            let ratio = ((dip_x - SEEK_X1) / (SEEK_X2 - SEEK_X1)).clamp(0.0, 1.0) as f64;
            let target = ratio * dur;
            self.seek_preview_secs = Some(target);
            Some(target)
        }

        fn apply_volume_from_dip(&mut self, dip_x: f32, force_emit: bool) {
            let vol = ((dip_x - VOL_X1) / (VOL_X2 - VOL_X1)).clamp(0.0, 1.0);
            if let Ok(mut pb) = self.shared.playback.lock() {
                pb.volume = vol;
                if vol > 0.005 {
                    pb.last_nonzero_volume = vol;
                }
            }
            if force_emit || self.last_vol_emit.elapsed() >= Duration::from_millis(32) {
                self.last_vol_emit = Instant::now();
                self.shared.emit(PlatformEvent::SetVolume(vol));
            }
        }

        fn apply_opacity_from_dip(&mut self, dip_y: f32, force_emit: bool) {
            let ratio = ((OP_Y_BOT - dip_y) / (OP_Y_BOT - OP_Y_TOP)).clamp(0.0, 1.0);
            let span = (MAX_OVERLAY_OPACITY - MIN_OVERLAY_OPACITY) as f32;
            let pct = ((MIN_OVERLAY_OPACITY as f32) + ratio * span)
                .round()
                .clamp(MIN_OVERLAY_OPACITY as f32, MAX_OVERLAY_OPACITY as f32)
                as u8;
            self.set_opacity_live(pct, force_emit);
        }

        fn set_opacity_live(&mut self, pct: u8, force_emit: bool) {
            let clamped = pct.clamp(MIN_OVERLAY_OPACITY, MAX_OVERLAY_OPACITY);
            self.shared.opacity_pct.store(clamped, Ordering::SeqCst);
            if let Ok(mut cfg) = self.shared.config.lock() {
                cfg.opacity = clamped;
            }
            if force_emit || self.last_opacity_emit.elapsed() >= Duration::from_millis(32) {
                self.last_opacity_emit = Instant::now();
                self.shared
                    .emit(PlatformEvent::OverlayOpacityChanged(clamped));
            }
        }

        unsafe fn toggle_opacity_bar(&mut self, hwnd: HWND) {
            unsafe {
                self.opacity_bar_open = !self.opacity_bar_open;
                let drawer_h = self.current_drawer_h();
                let (px_w, px_h) = scaled_size(self.dpi, self.opacity_bar_open, drawer_h);
                let mut rc = RECT::default();
                if GetWindowRect(hwnd, &mut rc).is_ok() {
                    let (cx, cy) = clamp_pos_to_monitor(rc.left, rc.top, px_w, px_h);
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        cx,
                        cy,
                        px_w,
                        px_h,
                        SWP_NOACTIVATE,
                    );
                }
                self.paint(hwnd);
            }
        }

        unsafe fn set_playlist_drawer(&mut self, hwnd: HWND, open: bool) {
            unsafe {
                self.playlist_drawer_open = open;
                if !open {
                    self.playlist_scroll = 0;
                    if matches!(self.hot, HitZone::PlaylistDrawer | HitZone::PlaylistItem(_)) {
                        self.hot = HitZone::None;
                    }
                }
                let drawer_h = self.current_drawer_h();
                let (px_w, px_h) = scaled_size(self.dpi, self.opacity_bar_open, drawer_h);
                let mut rc = RECT::default();
                if GetWindowRect(hwnd, &mut rc).is_ok() {
                    let (cx, cy) = clamp_pos_to_monitor(rc.left, rc.top, px_w, px_h);
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        cx,
                        cy,
                        px_w,
                        px_h,
                        SWP_NOACTIVATE,
                    );
                }
                self.paint(hwnd);
            }
        }
    }

    fn persist_opacity_async(shared: &SharedState, opacity: u8) {
        let cfg_to_save = {
            if let Ok(mut cfg) = shared.config.lock() {
                cfg.opacity = opacity.clamp(MIN_OVERLAY_OPACITY, MAX_OVERLAY_OPACITY);
                cfg.clone()
            } else {
                return;
            }
        };
        let dir = shared.data_dir.clone();
        shared.rt.spawn_blocking(move || {
            let _ = save_overlay_config(&dir, &cfg_to_save);
        });
    }

    fn persist_position_async(shared: &SharedState, x: i32, y: i32) {
        let cfg_to_save = {
            if let Ok(mut cfg) = shared.config.lock() {
                if cfg.x == Some(x) && cfg.y == Some(y) {
                    return;
                }
                cfg.x = Some(x);
                cfg.y = Some(y);
                cfg.clone()
            } else {
                return;
            }
        };
        let dir = shared.data_dir.clone();
        shared.rt.spawn_blocking(move || {
            let _ = save_overlay_config(&dir, &cfg_to_save);
        });
    }

    unsafe fn clamp_pos_to_monitor(x: i32, y: i32, w: i32, h: i32) -> (i32, i32) {
        unsafe {
            let center = POINT {
                x: x + w / 2,
                y: y + h / 2,
            };
            let hmon = MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                let work = mi.rcWork;
                let margin = 8;
                let min_x = work.left - margin;
                let max_x = (work.right - w + margin).max(min_x);
                let min_y = work.top - margin;
                let max_y = (work.bottom - h + margin).max(min_y);
                (x.clamp(min_x, max_x), y.clamp(min_y, max_y))
            } else {
                (x, y)
            }
        }
    }

    unsafe fn initial_position(shared: &SharedState, w: i32, h: i32) -> (i32, i32) {
        unsafe {
            if let Ok(cfg) = shared.config.lock()
                && let (Some(x), Some(y)) = (cfg.x, cfg.y)
            {
                return clamp_pos_to_monitor(x, y, w, h);
            }
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                let x = (mi.rcWork.right - w - 20).max(mi.rcWork.left + 12);
                let y = mi.rcWork.top + 32;
                (x, y)
            } else {
                (60, 60)
            }
        }
    }

    #[cfg(target_pointer_width = "64")]
    unsafe fn get_user_data(hwnd: HWND) -> isize {
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(hwnd, GWLP_USERDATA) }
    }

    #[cfg(target_pointer_width = "64")]
    unsafe fn set_user_data(hwnd: HWND, val: isize) -> isize {
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(hwnd, GWLP_USERDATA, val)
        }
    }

    #[cfg(target_pointer_width = "64")]
    unsafe fn get_ex_style(hwnd: HWND) -> isize {
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(hwnd, GWL_EXSTYLE) }
    }

    #[cfg(target_pointer_width = "64")]
    unsafe fn set_ex_style(hwnd: HWND, val: isize) -> isize {
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(hwnd, GWL_EXSTYLE, val)
        }
    }

    fn run_overlay_thread(shared: Arc<SharedState>) {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);

            let Ok(hmod) = GetModuleHandleW(None) else {
                shared.thread_started.store(false, Ordering::SeqCst);
                return;
            };
            let hinstance = HINSTANCE(hmod.0);
            let class_name = w!("MioTuneNativeOverlayWnd");

            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(overlay_wnd_proc),
                hInstance: hinstance,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: class_name,
                ..Default::default()
            };
            RegisterClassExW(&wc);

            let init_dpi = 96_u32;
            let (init_w, init_h) = scaled_size(init_dpi, false, 0.0);
            let (init_x, init_y) = initial_position(&shared, init_w, init_h);

            let Ok(hwnd) = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class_name,
                w!("MioTune Overlay"),
                WS_POPUP,
                init_x,
                init_y,
                init_w,
                init_h,
                None,
                None,
                Some(hinstance),
                None,
            ) else {
                shared.thread_started.store(false, Ordering::SeqCst);
                return;
            };

            let actual_dpi = {
                let d = GetDpiForWindow(hwnd);
                if d >= 96 { d } else { 96 }
            };
            let (px_w, px_h) = scaled_size(actual_dpi, false, 0.0);
            let (pos_x, pos_y) = initial_position(&shared, px_w, px_h);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                pos_x,
                pos_y,
                px_w,
                px_h,
                SWP_NOACTIVATE,
            );

            let Some(res) = OverlayResources::new(actual_dpi) else {
                let _ = DestroyWindow(hwnd);
                shared.thread_started.store(false, Ordering::SeqCst);
                return;
            };

            let state = Box::new(OverlayWndState {
                shared: Arc::clone(&shared),
                res,
                dpi: actual_dpi,
                opacity_bar_open: false,
                playlist_drawer_open: false,
                playlist_scroll: 0,
                hot: HitZone::None,
                drag: DragMode::None,
                drag_start_cursor: POINT::default(),
                drag_start_win: POINT::default(),
                tracking_mouse: false,
                timer_running: false,
                seek_preview_secs: None,
                last_drag_paint: Instant::now(),
                last_vol_emit: Instant::now(),
                last_opacity_emit: Instant::now(),
                last_drawn_sec: -1,
                last_drawn_playing: false,
            });

            set_user_data(hwnd, Box::into_raw(state) as isize);
            shared.overlay_hwnd.store(hwnd.0 as isize, Ordering::SeqCst);

            // If we were lazily started by toggle_from_hotkey, show immediately and fetch current cover.
            if shared.is_visible.load(Ordering::SeqCst) {
                post_msg_shared(&shared, WM_APP_SHOW);
            }
            let init_thumb = shared
                .playback
                .lock()
                .map(|pb| pb.thumbnail.clone())
                .unwrap_or_default();
            if init_thumb.starts_with("http://") || init_thumb.starts_with("https://") {
                if let Ok(mut last_url) = shared.last_cover_url.lock() {
                    *last_url = init_thumb.clone();
                }
                spawn_cover_fetch(&shared, init_thumb);
            }

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            shared.overlay_hwnd.store(0, Ordering::SeqCst);
            shared.is_visible.store(false, Ordering::SeqCst);
            shared.thread_started.store(false, Ordering::SeqCst);
        }
    }

    fn spawn_cover_fetch(shared: &Arc<SharedState>, url: String) {
        let rt = shared.rt.clone();
        let shared = Arc::clone(shared);
        rt.spawn(async move {
            if let Ok(resp) = shared.http.get(&url).send().await
                && resp.status().is_success()
                && let Ok(bytes) = resp.bytes().await
                && !bytes.is_empty()
                && bytes.len() <= 2 * 1024 * 1024
            {
                let still_current = shared
                    .last_cover_url
                    .lock()
                    .map(|u| *u == url)
                    .unwrap_or(false);
                if still_current {
                    if let Ok(mut pending) = shared.pending_cover.lock() {
                        *pending = Some(PendingCover {
                            bytes: bytes.to_vec(),
                        });
                    }
                    post_msg_shared(&shared, WM_APP_COVER);
                }
            }
        });
    }

    unsafe extern "system" fn overlay_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe {
            let ptr = get_user_data(hwnd);
            if ptr == 0 {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let st = &mut *(ptr as *mut OverlayWndState);

            match msg {
                WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
                WM_APP_SHOW => {
                    if let Ok(mut pending) = st.shared.pending_cover.lock()
                        && let Some(cov) = pending.take()
                    {
                        st.res.decode_cover(&cov.bytes);
                    }
                    let dpi = GetDpiForWindow(hwnd);
                    if dpi >= 96 && dpi != st.dpi {
                        st.dpi = dpi;
                    }
                    let drawer_h = st.current_drawer_h();
                    let (px_w, px_h) = scaled_size(st.dpi, st.opacity_bar_open, drawer_h);
                    let mut rc = RECT::default();
                    let (pos_x, pos_y) = if GetWindowRect(hwnd, &mut rc).is_ok() {
                        clamp_pos_to_monitor(rc.left, rc.top, px_w, px_h)
                    } else {
                        initial_position(&st.shared, px_w, px_h)
                    };
                    st.shared.is_visible.store(true, Ordering::SeqCst);
                    st.paint(hwnd);
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        pos_x,
                        pos_y,
                        px_w,
                        px_h,
                        SWP_NOACTIVATE,
                    );
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    st.ensure_timer(hwnd);
                    LRESULT(0)
                }
                WM_APP_HIDE => {
                    st.drag = DragMode::None;
                    st.hot = HitZone::None;
                    st.seek_preview_secs = None;
                    st.playlist_drawer_open = false;
                    st.playlist_scroll = 0;
                    let _ = ReleaseCapture();
                    st.shared.is_visible.store(false, Ordering::SeqCst);
                    st.ensure_timer(hwnd);
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    LRESULT(0)
                }
                WM_APP_REDRAW => {
                    if st.shared.is_visible.load(Ordering::Relaxed) {
                        st.paint(hwnd);
                        st.ensure_timer(hwnd);
                    }
                    LRESULT(0)
                }
                WM_APP_COVER => {
                    if let Ok(mut pending) = st.shared.pending_cover.lock()
                        && let Some(cov) = pending.take()
                    {
                        st.res.decode_cover(&cov.bytes);
                    }
                    if st.shared.is_visible.load(Ordering::Relaxed) {
                        st.paint(hwnd);
                    }
                    LRESULT(0)
                }
                WM_APP_DESTROY => {
                    let _ = DestroyWindow(hwnd);
                    LRESULT(0)
                }
                WM_TIMER => {
                    if wparam.0 == TIMER_TICK_ID
                        && st.shared.is_visible.load(Ordering::Relaxed)
                        && st.drag == DragMode::None
                    {
                        let (sec_now, playing_now) = st
                            .shared
                            .playback
                            .lock()
                            .map(|p| (p.live_position().floor() as i64, p.is_playing))
                            .unwrap_or((-1, false));
                        if sec_now != st.last_drawn_sec || playing_now != st.last_drawn_playing {
                            st.paint(hwnd);
                        }
                        if !playing_now {
                            st.ensure_timer(hwnd);
                        }
                    }
                    LRESULT(0)
                }
                WM_DPICHANGED => {
                    let new_dpi = (wparam.0 & 0xFFFF) as u32;
                    if new_dpi >= 96 && new_dpi != st.dpi {
                        st.dpi = new_dpi;
                        let drawer_h = st.current_drawer_h();
                        let (px_w, px_h) = scaled_size(new_dpi, st.opacity_bar_open, drawer_h);
                        let mut rc = RECT::default();
                        if GetWindowRect(hwnd, &mut rc).is_ok() {
                            let (cx, cy) = clamp_pos_to_monitor(rc.left, rc.top, px_w, px_h);
                            let _ = SetWindowPos(
                                hwnd,
                                Some(HWND_TOPMOST),
                                cx,
                                cy,
                                px_w,
                                px_h,
                                SWP_NOACTIVATE,
                            );
                        }
                        if st.shared.is_visible.load(Ordering::Relaxed) {
                            st.paint(hwnd);
                        }
                    }
                    LRESULT(0)
                }
                WM_SETCURSOR => {
                    let cursor_id = match st.drag {
                        DragMode::Window => IDC_SIZEALL,
                        DragMode::Seek | DragMode::Volume | DragMode::Opacity => IDC_HAND,
                        DragMode::None => match st.hot {
                            HitZone::Drag => IDC_SIZEALL,
                            HitZone::None | HitZone::PlaylistDrawer => IDC_ARROW,
                            _ => IDC_HAND,
                        },
                    };
                    if let Ok(cur) = LoadCursorW(None, cursor_id) {
                        SetCursor(Some(cur));
                    }
                    LRESULT(1)
                }
                WM_LBUTTONDOWN => {
                    let scale = (st.dpi.max(96) as f32) / 96.0;
                    let dip_x = (lparam_x(lparam) as f32) / scale;
                    let dip_y = (lparam_y(lparam) as f32) / scale;
                    let pl_count = st.current_playlist_count();
                    let zone = hit_test(
                        dip_x,
                        dip_y,
                        st.opacity_bar_open,
                        st.playlist_drawer_open,
                        pl_count,
                        st.playlist_scroll,
                    );
                    st.hot = zone;

                    match zone {
                        HitZone::Drag => {
                            let mut pt = POINT::default();
                            let mut rc = RECT::default();
                            if GetCursorPos(&mut pt).is_ok() && GetWindowRect(hwnd, &mut rc).is_ok()
                            {
                                st.drag = DragMode::Window;
                                st.drag_start_cursor = pt;
                                st.drag_start_win = POINT {
                                    x: rc.left,
                                    y: rc.top,
                                };
                                SetCapture(hwnd);
                                st.paint(hwnd);
                            }
                        }
                        HitZone::PlaylistsBtn => {
                            let next_open = !st.playlist_drawer_open;
                            st.set_playlist_drawer(hwnd, next_open);
                        }
                        HitZone::PlaylistItem(idx) => {
                            let picked_id = st.shared.playback.lock().ok().and_then(|mut pb| {
                                let id = pb.playlists.get(idx).map(|p| p.id.clone())?;
                                pb.active_playlist_id = Some(id.clone());
                                Some(id)
                            });
                            if let Some(id) = picked_id {
                                st.shared.emit(PlatformEvent::PlayPlaylist(id));
                            }
                            // Auto-collapse immediately after choosing a playlist
                            st.set_playlist_drawer(hwnd, false);
                        }
                        HitZone::PlaylistDrawer => {}
                        HitZone::ShuffleBtn => {
                            if let Ok(mut pb) = st.shared.playback.lock() {
                                pb.shuffle_enabled = !pb.shuffle_enabled;
                            }
                            st.shared.emit(PlatformEvent::ToggleShuffle);
                            st.paint(hwnd);
                        }
                        HitZone::RepeatBtn => {
                            if let Ok(mut pb) = st.shared.playback.lock() {
                                pb.repeat_mode = match pb.repeat_mode.as_str() {
                                    "off" => "all".to_string(),
                                    "all" => "one".to_string(),
                                    _ => "off".to_string(),
                                };
                            }
                            st.shared.emit(PlatformEvent::CycleRepeat);
                            st.paint(hwnd);
                        }
                        HitZone::OpacityToggleBtn => {
                            st.toggle_opacity_bar(hwnd);
                        }
                        HitZone::OpacityBar => {
                            st.drag = DragMode::Opacity;
                            SetCapture(hwnd);
                            st.apply_opacity_from_dip(dip_y, true);
                            st.last_drag_paint = Instant::now();
                            st.paint(hwnd);
                        }
                        HitZone::SeekBar => {
                            if st.apply_seek_from_dip(dip_x).is_some() {
                                st.drag = DragMode::Seek;
                                SetCapture(hwnd);
                                st.last_drag_paint = Instant::now();
                                st.paint(hwnd);
                            }
                        }
                        HitZone::VolBar => {
                            st.drag = DragMode::Volume;
                            SetCapture(hwnd);
                            st.apply_volume_from_dip(dip_x, true);
                            st.last_drag_paint = Instant::now();
                            st.paint(hwnd);
                        }
                        HitZone::PlayBtn => {
                            st.shared.emit(PlatformEvent::TogglePlayPause);
                        }
                        HitZone::PrevBtn => {
                            st.shared.emit(PlatformEvent::PrevTrack);
                        }
                        HitZone::NextBtn => {
                            st.shared.emit(PlatformEvent::NextTrack);
                        }
                        HitZone::MuteBtn => {
                            let next_vol = if let Ok(mut pb) = st.shared.playback.lock() {
                                if pb.volume > 0.005 {
                                    pb.last_nonzero_volume = pb.volume;
                                    pb.volume = 0.0;
                                } else {
                                    pb.volume = pb.last_nonzero_volume.clamp(0.15, 1.0);
                                }
                                pb.volume
                            } else {
                                0.8
                            };
                            st.shared.emit(PlatformEvent::SetVolume(next_vol));
                            st.paint(hwnd);
                        }
                        HitZone::CloseBtn => {
                            hide_overlay_smart(&st.shared);
                        }
                        HitZone::ExpandBtn => {
                            expand_main_from_overlay(&st.shared, false);
                        }
                        HitZone::SearchBtn => {
                            expand_main_from_overlay(&st.shared, true);
                        }
                        HitZone::None => {}
                    }
                    LRESULT(0)
                }
                WM_MOUSEMOVE => {
                    if !st.tracking_mouse {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        if TrackMouseEvent(&mut tme).is_ok() {
                            st.tracking_mouse = true;
                        }
                    }

                    match st.drag {
                        DragMode::Window => {
                            let mut cur = POINT::default();
                            if GetCursorPos(&mut cur).is_ok() {
                                let nx = st.drag_start_win.x + (cur.x - st.drag_start_cursor.x);
                                let ny = st.drag_start_win.y + (cur.y - st.drag_start_cursor.y);
                                let drawer_h = st.current_drawer_h();
                                let (px_w, px_h) =
                                    scaled_size(st.dpi, st.opacity_bar_open, drawer_h);
                                let (cx, cy) = clamp_pos_to_monitor(nx, ny, px_w, px_h);
                                let _ = SetWindowPos(
                                    hwnd,
                                    Some(HWND_TOPMOST),
                                    cx,
                                    cy,
                                    0,
                                    0,
                                    SWP_NOSIZE | SWP_NOACTIVATE,
                                );
                            }
                        }
                        DragMode::Seek => {
                            let scale = (st.dpi.max(96) as f32) / 96.0;
                            let dip_x = (lparam_x(lparam) as f32) / scale;
                            if st.apply_seek_from_dip(dip_x).is_some()
                                && st.last_drag_paint.elapsed() >= Duration::from_millis(14)
                            {
                                st.last_drag_paint = Instant::now();
                                st.paint(hwnd);
                            }
                        }
                        DragMode::Volume => {
                            let scale = (st.dpi.max(96) as f32) / 96.0;
                            let dip_x = (lparam_x(lparam) as f32) / scale;
                            st.apply_volume_from_dip(dip_x, false);
                            if st.last_drag_paint.elapsed() >= Duration::from_millis(14) {
                                st.last_drag_paint = Instant::now();
                                st.paint(hwnd);
                            }
                        }
                        DragMode::Opacity => {
                            let scale = (st.dpi.max(96) as f32) / 96.0;
                            let dip_y = (lparam_y(lparam) as f32) / scale;
                            st.apply_opacity_from_dip(dip_y, false);
                            if st.last_drag_paint.elapsed() >= Duration::from_millis(14) {
                                st.last_drag_paint = Instant::now();
                                st.paint(hwnd);
                            }
                        }
                        DragMode::None => {
                            let scale = (st.dpi.max(96) as f32) / 96.0;
                            let dip_x = (lparam_x(lparam) as f32) / scale;
                            let dip_y = (lparam_y(lparam) as f32) / scale;
                            let pl_count = st.current_playlist_count();
                            let next_hot = hit_test(
                                dip_x,
                                dip_y,
                                st.opacity_bar_open,
                                st.playlist_drawer_open,
                                pl_count,
                                st.playlist_scroll,
                            );
                            if next_hot != st.hot {
                                st.hot = next_hot;
                                st.paint(hwnd);
                            }
                        }
                    }
                    LRESULT(0)
                }
                WM_LBUTTONUP => {
                    match st.drag {
                        DragMode::Window => {
                            st.drag = DragMode::None;
                            let _ = ReleaseCapture();
                            let mut rc = RECT::default();
                            if GetWindowRect(hwnd, &mut rc).is_ok() {
                                persist_position_async(&st.shared, rc.left, rc.top);
                            }
                            st.paint(hwnd);
                        }
                        DragMode::Seek => {
                            st.drag = DragMode::None;
                            let _ = ReleaseCapture();
                            if let Some(target_secs) = st.seek_preview_secs.take() {
                                if let Ok(mut pb) = st.shared.playback.lock() {
                                    pb.position_secs = target_secs;
                                    pb.synced_at = Instant::now();
                                }
                                st.shared.emit(PlatformEvent::Seek(target_secs));
                            }
                            st.paint(hwnd);
                        }
                        DragMode::Volume => {
                            st.drag = DragMode::None;
                            let _ = ReleaseCapture();
                            let scale = (st.dpi.max(96) as f32) / 96.0;
                            let dip_x = (lparam_x(lparam) as f32) / scale;
                            st.apply_volume_from_dip(dip_x, true);
                            st.paint(hwnd);
                        }
                        DragMode::Opacity => {
                            st.drag = DragMode::None;
                            let _ = ReleaseCapture();
                            let scale = (st.dpi.max(96) as f32) / 96.0;
                            let dip_y = (lparam_y(lparam) as f32) / scale;
                            st.apply_opacity_from_dip(dip_y, true);
                            let cur_op = st.shared.opacity_pct.load(Ordering::Relaxed);
                            persist_opacity_async(&st.shared, cur_op);
                            st.paint(hwnd);
                        }
                        DragMode::None => {}
                    }
                    LRESULT(0)
                }
                WM_MOUSELEAVE_MSG => {
                    st.tracking_mouse = false;
                    if st.drag == DragMode::None && st.hot != HitZone::None {
                        st.hot = HitZone::None;
                        st.paint(hwnd);
                    }
                    LRESULT(0)
                }
                WM_CAPTURECHANGED_MSG => {
                    if st.drag != DragMode::None {
                        st.drag = DragMode::None;
                        st.seek_preview_secs = None;
                        if st.shared.is_visible.load(Ordering::Relaxed) {
                            st.paint(hwnd);
                        }
                    }
                    LRESULT(0)
                }
                WM_MOUSEWHEEL => {
                    let delta = wheel_delta(wparam);
                    if st.playlist_drawer_open
                        && matches!(st.hot, HitZone::PlaylistDrawer | HitZone::PlaylistItem(_))
                    {
                        let pl_count = st.current_playlist_count();
                        let max_scroll = pl_count.saturating_sub(PL_MAX_VISIBLE_ROWS);
                        let next_scroll = if delta > 0 {
                            st.playlist_scroll.saturating_sub(1)
                        } else {
                            (st.playlist_scroll + 1).min(max_scroll)
                        };
                        if next_scroll != st.playlist_scroll {
                            st.playlist_scroll = next_scroll;
                            st.paint(hwnd);
                        }
                        return LRESULT(0);
                    }
                    if st.opacity_bar_open && st.hot == HitZone::OpacityBar {
                        let cur = st.shared.opacity_pct.load(Ordering::Relaxed) as i32;
                        let step = if delta > 0 { 5 } else { -5 };
                        let next = (cur + step)
                            .clamp(MIN_OVERLAY_OPACITY as i32, MAX_OVERLAY_OPACITY as i32)
                            as u8;
                        st.set_opacity_live(next, true);
                        persist_opacity_async(&st.shared, next);
                        st.paint(hwnd);
                        return LRESULT(0);
                    }
                    let step = if delta > 0 { 0.05_f32 } else { -0.05_f32 };
                    let next_vol = if let Ok(mut pb) = st.shared.playback.lock() {
                        pb.volume = (pb.volume + step).clamp(0.0, 1.0);
                        if pb.volume > 0.005 {
                            pb.last_nonzero_volume = pb.volume;
                        }
                        pb.volume
                    } else {
                        0.8
                    };
                    st.shared.emit(PlatformEvent::SetVolume(next_vol));
                    st.paint(hwnd);
                    LRESULT(0)
                }
                WM_DESTROY => {
                    if st.timer_running {
                        let _ = KillTimer(Some(hwnd), TIMER_TICK_ID);
                    }
                    let raw = set_user_data(hwnd, 0);
                    if raw != 0 {
                        drop(Box::from_raw(raw as *mut OverlayWndState));
                    }
                    PostQuitMessage(0);
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub use win_impl::OverlayController;
