#[cfg_attr(not(windows), path = "audio_stub.rs")]
pub mod audio;
pub mod avc;
pub mod link;
mod microphone;
#[cfg_attr(not(windows), path = "video_stub.rs")]
pub mod video;

use eframe::egui::{self, Color32, ViewportBuilder};
use std::time::Duration;

pub const FIXTURE_TITLE: &str = "Fonte nativa de teste";

pub fn run_fixture() -> eframe::Result<()> {
    eframe::run_ui_native(
        FIXTURE_TITLE,
        eframe::NativeOptions {
            persist_window: false,
            viewport: ViewportBuilder::default()
                .with_inner_size([260.0, 140.0])
                .with_position([1050.0, 90.0]),
            ..Default::default()
        },
        |ui, _frame| {
            let phase = ui.input(|input| input.time).sin();
            ui.heading("Imagem em movimento");
            let (bounds, _) = ui.allocate_exact_size(egui::vec2(200.0, 70.0), egui::Sense::hover());
            ui.painter().rect_filled(
                bounds,
                0.0,
                if phase > 0.0 {
                    Color32::LIGHT_BLUE
                } else {
                    Color32::LIGHT_GREEN
                },
            );
            ui.ctx().request_repaint_after(Duration::from_millis(80));
        },
    )
}
