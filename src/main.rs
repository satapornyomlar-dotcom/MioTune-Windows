#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use miotune_windows::core::storage::{LocalStore, default_data_dir};
use miotune_windows::platform::instance::SingleInstanceGuard;
use miotune_windows::platform::is_window_pos_on_screen;
use miotune_windows::ui::MioTuneApp;
use std::sync::Arc;

const APP_ICON_PNG: &[u8] = include_bytes!("../assets/app_icon.png");

fn load_window_icon() -> Option<Arc<egui::IconData>> {
    let img = image::load_from_memory(APP_ICON_PNG).ok()?;
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    Some(Arc::new(egui::IconData {
        rgba: rgba.into_raw(),
        width,
        height,
    }))
}

fn main() -> eframe::Result<()> {
    let Some(instance_guard) = SingleInstanceGuard::acquire() else {
        return Ok(());
    };

    let saved_settings = LocalStore::new(default_data_dir()).load_app_settings();

    let (init_w, init_h, init_pos, init_max) = match saved_settings.window {
        Some(w) if w.width.is_finite() && w.height.is_finite() => {
            let width = w.width.clamp(720.0, 3840.0);
            let height = w.height.clamp(500.0, 2160.0);
            let pos = match (w.x, w.y) {
                (Some(x), Some(y)) if is_window_pos_on_screen(x, y, width, height) => Some([x, y]),
                _ => None,
            };
            (width, height, pos, w.maximized)
        }
        _ => (1080.0, 700.0, None, false),
    };

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("MioTune")
        .with_inner_size([init_w, init_h])
        .with_min_inner_size([720.0, 500.0]);

    if let Some([x, y]) = init_pos {
        viewport = viewport.with_position([x, y]);
    }
    if init_max {
        viewport = viewport.with_maximized(true);
    }
    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Glow,
        persist_window: false,
        system_font_fallback: false,
        dithering: false,
        multisampling: 0,
        depth_buffer: 0,
        stencil_buffer: 0,
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "MioTune",
        options,
        Box::new(move |cc| {
            Ok(Box::new(MioTuneApp::new_with_instance_guard(
                cc,
                Some(instance_guard),
            )))
        }),
    )
}
