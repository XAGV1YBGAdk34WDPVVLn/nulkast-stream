#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod config;
mod pipeline;
mod platform;
mod protocol;
mod stats;
mod ui;

use eframe::egui;

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "nulkast=info".into()),
        )
        .init();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("NulKast — Zero-Copy NVIDIA Game Streamer")
            .with_inner_size([660.0, 580.0])
            .with_min_inner_size([620.0, 540.0]),
        ..Default::default()
    };

    eframe::run_native(
        "NulKast",
        options,
        Box::new(|cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            Ok(Box::new(ui::NulKastApp::new()))
        }),
    )
}
