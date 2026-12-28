//! Native Windows System Tray icon and context menu via `tray-icon 0.29`.

use crate::platform::PlatformEvent;
use std::sync::{Arc, mpsc};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const TRAY_ICON_PNG: &[u8] = include_bytes!("../../assets/tray_32.png");

const ID_SHOW_HIDE: &str = "tray_show_hide";
const ID_PLAY_PAUSE: &str = "tray_play_pause";
const ID_NEXT: &str = "tray_next";
const ID_PREV: &str = "tray_prev";
const ID_TOGGLE_OVERLAY: &str = "tray_toggle_overlay";
const ID_QUIT: &str = "tray_quit";

/// Owns the Windows System Tray icon and keeps it alive for the application lifetime.
pub struct SystemTrayHandle {
    _tray: TrayIcon,
}

impl SystemTrayHandle {
    /// Creates the Windows System Tray icon + menu on the UI thread (must run on the winit Win32
    /// message-loop thread) and routes clicks/menu commands into `event_tx` + `wake_cb`.
    pub fn new(
        event_tx: mpsc::Sender<PlatformEvent>,
        wake_cb: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        let icon = load_tray_icon()?;

        let menu = Menu::new();
        let show_hide = MenuItem::with_id(ID_SHOW_HIDE, "Show / Hide MioTune", true, None);
        let play_pause = MenuItem::with_id(ID_PLAY_PAUSE, "Play / Pause", true, None);
        let next = MenuItem::with_id(ID_NEXT, "Next Track", true, None);
        let prev = MenuItem::with_id(ID_PREV, "Previous Track", true, None);
        let overlay = MenuItem::with_id(ID_TOGGLE_OVERLAY, "Toggle Overlay", true, None);
        let sep1 = PredefinedMenuItem::separator();
        let sep2 = PredefinedMenuItem::separator();
        let quit = MenuItem::with_id(ID_QUIT, "Quit MioTune", true, None);

        menu.append_items(&[
            &show_hide,
            &sep1,
            &play_pause,
            &next,
            &prev,
            &overlay,
            &sep2,
            &quit,
        ])
        .map_err(|e| format!("Failed building tray menu: {e}"))?;

        let tx_click = event_tx.clone();
        let wake_click = Arc::clone(&wake_cb);
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => {
                let _ = tx_click.send(PlatformEvent::ToggleMainWindow);
                wake_click();
            }
            _ => {}
        }));

        let tx_menu = event_tx;
        let wake_menu = wake_cb;
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            let mapped = map_menu_id(&event.id);
            if let Some(ev) = mapped {
                let _ = tx_menu.send(ev);
                wake_menu();
            }
        })));

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("MioTune")
            .with_icon(icon)
            .with_menu_on_left_click(false)
            .build()
            .map_err(|e| format!("Failed creating tray icon: {e}"))?;

        Ok(Self { _tray: tray })
    }
}

fn map_menu_id(id: &MenuId) -> Option<PlatformEvent> {
    match id.0.as_str() {
        ID_SHOW_HIDE => Some(PlatformEvent::ToggleMainWindow),
        ID_PLAY_PAUSE => Some(PlatformEvent::TogglePlayPause),
        ID_NEXT => Some(PlatformEvent::NextTrack),
        ID_PREV => Some(PlatformEvent::PrevTrack),
        ID_TOGGLE_OVERLAY => Some(PlatformEvent::ToggleOverlay),
        ID_QUIT => Some(PlatformEvent::Quit),
        _ => None,
    }
}

fn load_tray_icon() -> Result<Icon, String> {
    if let Ok(img) = image::load_from_memory(TRAY_ICON_PNG) {
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        if let Ok(icon) = Icon::from_rgba(rgba.into_raw(), w, h) {
            return Ok(icon);
        }
    }

    // Programmatic fallback: crisp 32x32 red circle icon so tray creation never fails
    let mut rgba = vec![0u8; 32 * 32 * 4];
    for y in 0..32i32 {
        for x in 0..32i32 {
            let dx = x - 16;
            let dy = y - 16;
            if dx * dx + dy * dy <= 14 * 14 {
                let idx = ((y * 32 + x) * 4) as usize;
                rgba[idx] = 0xFF;
                rgba[idx + 1] = 0x00;
                rgba[idx + 2] = 0x33;
                rgba[idx + 3] = 0xFF;
            }
        }
    }
    Icon::from_rgba(rgba, 32, 32).map_err(|e| e.to_string())
}
