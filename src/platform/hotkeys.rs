//! Global Windows hotkeys via `global-hotkey 0.11`:
//! - Customizable Overlay Toggle shortcut (default `Alt+M`, persisted in `overlay_config.json`)
//! - Hardware Media Keys (`MediaPlayPause`, `MediaTrackNext`, `MediaTrackPrevious`, `MediaStop`)

use crate::core::storage::{DEFAULT_OVERLAY_SHORTCUT, normalize_and_validate_shortcut};
use crate::platform::PlatformEvent;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, mpsc};

/// Manages live global hotkey registrations on the UI Win32 message-pump thread.
pub struct HotkeyController {
    manager: GlobalHotKeyManager,
    id_map: Arc<Mutex<HashMap<u32, PlatformEvent>>>,
    overlay_hotkey: Option<HotKey>,
    media_hotkeys: Vec<HotKey>,
}

impl HotkeyController {
    pub fn new(
        overlay_enabled: bool,
        overlay_shortcut: &str,
        event_tx: mpsc::Sender<PlatformEvent>,
        wake_cb: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        let manager =
            GlobalHotKeyManager::new().map_err(|e| format!("GlobalHotKeyManager failed: {e}"))?;
        let id_map: Arc<Mutex<HashMap<u32, PlatformEvent>>> = Arc::new(Mutex::new(HashMap::new()));

        let map_cb = Arc::clone(&id_map);
        GlobalHotKeyEvent::set_event_handler(Some(move |ev: GlobalHotKeyEvent| {
            if ev.state != HotKeyState::Pressed {
                return;
            }
            let action = map_cb.lock().ok().and_then(|g| g.get(&ev.id).cloned());
            if let Some(act) = action {
                let _ = event_tx.send(act);
                wake_cb();
            }
        }));

        let mut controller = Self {
            manager,
            id_map,
            overlay_hotkey: None,
            media_hotkeys: Vec::new(),
        };

        // Register standard hardware media keys (best-effort; ignore if another app holds one)
        let media_specs = [
            (HotKey::new(None, Code::MediaPlayPause), PlatformEvent::TogglePlayPause),
            (HotKey::new(None, Code::MediaTrackNext), PlatformEvent::NextTrack),
            (HotKey::new(None, Code::MediaTrackPrevious), PlatformEvent::PrevTrack),
            (HotKey::new(None, Code::MediaStop), PlatformEvent::StopPlayback),
        ];
        for (hk, ev) in media_specs {
            if controller.manager.register(hk).is_ok() {
                if let Ok(mut guard) = controller.id_map.lock() {
                    guard.insert(hk.id(), ev);
                }
                controller.media_hotkeys.push(hk);
            }
        }

        if overlay_enabled {
            let norm = normalize_and_validate_shortcut(overlay_shortcut)
                .unwrap_or_else(|_| DEFAULT_OVERLAY_SHORTCUT.to_string());
            let _ = controller.set_overlay_hotkey(true, &norm);
        }

        Ok(controller)
    }

    /// Re-registers (or unregisters) the customizable Overlay toggle hotkey cleanly at runtime.
    pub fn set_overlay_hotkey(&mut self, enabled: bool, shortcut: &str) -> Result<(), String> {
        if let Some(prev) = self.overlay_hotkey.take() {
            let _ = self.manager.unregister(prev);
            if let Ok(mut guard) = self.id_map.lock() {
                guard.remove(&prev.id());
            }
        }

        if !enabled {
            return Ok(());
        }

        let norm = normalize_and_validate_shortcut(shortcut)?;
        let hk = parse_hotkey_string(&norm)?;
        self.manager
            .register(hk)
            .map_err(|e| format!("Could not register shortcut {norm} (may be in use): {e}"))?;

        if let Ok(mut guard) = self.id_map.lock() {
            guard.insert(hk.id(), PlatformEvent::ToggleOverlay);
        }
        self.overlay_hotkey = Some(hk);
        Ok(())
    }
}

impl Drop for HotkeyController {
    fn drop(&mut self) {
        if let Some(hk) = self.overlay_hotkey.take() {
            let _ = self.manager.unregister(hk);
        }
        for hk in self.media_hotkeys.drain(..) {
            let _ = self.manager.unregister(hk);
        }
    }
}

/// Parses a validated MioTune shortcut string (e.g. `"Alt+M"`, `"Ctrl+Shift+F9"`) into a [`HotKey`].
pub fn parse_hotkey_string(raw: &str) -> Result<HotKey, String> {
    let norm = normalize_and_validate_shortcut(raw)?;
    let mut mods = Modifiers::empty();
    let mut main_code: Option<Code> = None;

    for part in norm.split('+') {
        match part {
            "Ctrl" => mods |= Modifiers::CONTROL,
            "Alt" => mods |= Modifiers::ALT,
            "Shift" => mods |= Modifiers::SHIFT,
            "Super" => mods |= Modifiers::META,
            key => {
                main_code = Some(parse_key_code(key)?);
            }
        }
    }

    let code = main_code.ok_or_else(|| "Shortcut missing main key".to_string())?;
    let opt_mods = if mods.is_empty() { None } else { Some(mods) };
    Ok(HotKey::new(opt_mods, code))
}

fn parse_key_code(key: &str) -> Result<Code, String> {
    let code = match key {
        "A" => Code::KeyA,
        "B" => Code::KeyB,
        "C" => Code::KeyC,
        "D" => Code::KeyD,
        "E" => Code::KeyE,
        "F" => Code::KeyF,
        "G" => Code::KeyG,
        "H" => Code::KeyH,
        "I" => Code::KeyI,
        "J" => Code::KeyJ,
        "K" => Code::KeyK,
        "L" => Code::KeyL,
        "M" => Code::KeyM,
        "N" => Code::KeyN,
        "O" => Code::KeyO,
        "P" => Code::KeyP,
        "Q" => Code::KeyQ,
        "R" => Code::KeyR,
        "S" => Code::KeyS,
        "T" => Code::KeyT,
        "U" => Code::KeyU,
        "V" => Code::KeyV,
        "W" => Code::KeyW,
        "X" => Code::KeyX,
        "Y" => Code::KeyY,
        "Z" => Code::KeyZ,
        "0" => Code::Digit0,
        "1" => Code::Digit1,
        "2" => Code::Digit2,
        "3" => Code::Digit3,
        "4" => Code::Digit4,
        "5" => Code::Digit5,
        "6" => Code::Digit6,
        "7" => Code::Digit7,
        "8" => Code::Digit8,
        "9" => Code::Digit9,
        "F1" => Code::F1,
        "F2" => Code::F2,
        "F3" => Code::F3,
        "F4" => Code::F4,
        "F5" => Code::F5,
        "F6" => Code::F6,
        "F7" => Code::F7,
        "F8" => Code::F8,
        "F9" => Code::F9,
        "F10" => Code::F10,
        "F11" => Code::F11,
        "F12" => Code::F12,
        "Space" => Code::Space,
        "Tab" => Code::Tab,
        "Insert" => Code::Insert,
        "Delete" => Code::Delete,
        "Home" => Code::Home,
        "End" => Code::End,
        "PageUp" => Code::PageUp,
        "PageDown" => Code::PageDown,
        "Up" => Code::ArrowUp,
        "Down" => Code::ArrowDown,
        "Left" => Code::ArrowLeft,
        "Right" => Code::ArrowRight,
        "Backquote" => Code::Backquote,
        "Minus" => Code::Minus,
        "Equal" => Code::Equal,
        "BracketLeft" => Code::BracketLeft,
        "BracketRight" => Code::BracketRight,
        "Semicolon" => Code::Semicolon,
        "Quote" => Code::Quote,
        "Comma" => Code::Comma,
        "Period" => Code::Period,
        "Slash" => Code::Slash,
        "Backslash" => Code::Backslash,
        other => return Err(format!("Unsupported hotkey code: {other}")),
    };
    Ok(code)
}
