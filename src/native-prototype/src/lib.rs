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
            let time = ui.input(|input| input.time);
            let phase = time.sin();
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
            // Alteração real em cada quadro, para medir FPS de captura em
            // vez de depender da atualização esporádica de uma janela estática.
            let x = bounds.left() + (time * 180.0 % 180.0) as f32;
            ui.painter().rect_filled(
                egui::Rect::from_min_size(
                    egui::pos2(x, bounds.top()),
                    egui::vec2(20.0, bounds.height()),
                ),
                0.0,
                Color32::DARK_BLUE,
            );
            ui.ctx().request_repaint_after(Duration::from_millis(10));
        },
    )
}
