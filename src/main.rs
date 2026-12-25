#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod cache;
mod decoder;
mod heif_wic;
mod platform;
mod scanner;
mod video;
mod win_blur;

use std::path::PathBuf;

use app::PhotustApp;
use egui::ViewportBuilder;

fn main() -> eframe::Result<()> {
    // Capture the desktop/Explorer BEFORE creating the window (~3 ms via BitBlt)
    // so Photust shows the exact Picasa see-through dark overlay reliably on every GPU!
    let backdrop = win_blur::capture_screen_rgba();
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
