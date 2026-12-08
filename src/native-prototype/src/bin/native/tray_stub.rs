//! Bandeja fora do Windows: sem ícone, a janela segue acessível
//! normalmente (minimizar não esconde o aplicativo).

use eframe::egui::Context;

pub struct Tray;

impl Tray {
    pub fn new(_ctx: &Context, _title: &str) -> Result<Self, String> {
        Ok(Self)
    }

    pub fn update(&mut self, _ctx: &Context) {}
}
