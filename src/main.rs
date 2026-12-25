#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod cache;
mod decoder;
mod platform;
mod scanner;
mod update;
mod video;
mod watcher;
mod wic;
mod win_blur;

use std::path::PathBuf;

use app::PhotustApp;
use egui::ViewportBuilder;

fn main() -> eframe::Result<()> {
    // Capture the desktop/Explorer BEFORE creating the window (~3 ms via BitBlt)
    // so Photust shows the exact Picasa see-through dark overlay reliably on every GPU!
    // Cap at 1920px on the long edge: on a 4K display this cuts the backdrop's
    // RAM + VRAM footprint from ~33 MB to ~8 MB; the backdrop is darkened and
    // behind the photo, so the softening is invisible.
    let backdrop = win_blur::capture_screen_rgba().map(|(w, h, px)| {
        decoder::resize_rgba_fast(w, h, px, 1920, fast_image_resize::FilterType::Bilinear)
    });
    let initial_target = std::env::args().nth(1).map(PathBuf::from);

    let viewport = ViewportBuilder::default()
        .with_title("Photust")
        .with_decorations(false)
        .with_maximized(true)
        .with_drag_and_drop(true);

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Photust",
        options,
        Box::new(move |_cc| Ok(Box::new(PhotustApp::new(initial_target, backdrop)))),
    )
}
