#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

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
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("MioTune")
        .with_inner_size([1080.0, 700.0])
        .with_min_inner_size([720.0, 500.0]);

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
        Box::new(|cc| Ok(Box::new(MioTuneApp::new(cc)))),
    )
}
