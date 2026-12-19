//! Captura de tela fora do Windows: mesma API de `video.rs`, sem fontes.
//!
//! Compartilhar tela/janela usa Graphics Capture (Windows); aqui `start`
//! e `capture_thumbnail` reportam indisponibilidade e a lista de fontes
//! da UI fica vazia. A decodificação JPEG recebida é portátil e igual.

use std::{
    io::Cursor,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64},
    },
    time::Duration,
};

use eframe::egui::ColorImage;
use jpeg_decoder::{Decoder, PixelFormat};
use lira_clean::media::video::{SHARE_MAX_HEIGHT, SHARE_MAX_WIDTH};

use crate::link::Outgoing;

pub const JPEG: u8 = 0;
pub const AVC_INTRA: u8 = 1;
pub const AVC_INTERFRAME: u8 = 2;
pub const VP9_SVC: u8 = 3;

pub struct VideoOptions {
    pub mode: Arc<AtomicU8>,
    pub keyframes: Option<Arc<AtomicU64>>,
    pub preview: Arc<Mutex<Option<ColorImage>>>,
    pub compat_bitrate: Option<Arc<AtomicU32>>,
    pub compat_watching: Option<Arc<AtomicBool>>,
}

/// Sessão de captura que nunca inicia fora do Windows; existe só para a
/// UI guardar o mesmo tipo nos dois sistemas.
pub struct Session;

impl Session {
    pub fn stop(self) -> Result<(), String> {
        Ok(())
    }

    pub fn is_finished(&self) -> bool {
        true
    }
}

pub fn start<T>(_source: T, _output: Outgoing) -> Result<Session, String> {
    Err("Compartilhamento de tela indisponível nesta plataforma.".into())
}

pub fn start_with_codecs<T>(
    _source: T,
    _output: Outgoing,
    _hardware: Option<VideoOptions>,
) -> Result<Session, String> {
    Err("Compartilhamento de tela indisponível nesta plataforma.".into())
}

pub fn capture_thumbnail<T>(
    _source: T,
    _timeout: Duration,
    _cancelled: &AtomicBool,
) -> Result<ColorImage, String> {
    Err("Prévia de tela indisponível nesta plataforma.".into())
}

pub fn decode(jpeg: Vec<u8>) -> Option<ColorImage> {
    let mut decoder = Decoder::new(Cursor::new(jpeg));
    decoder.set_max_decoding_buffer_size(
        usize::from(SHARE_MAX_WIDTH) * usize::from(SHARE_MAX_HEIGHT) * 3,
    );
    let pixels = decoder.decode().ok()?;
    let info = decoder.info()?;
    if info.pixel_format != PixelFormat::RGB24
        || info.width > SHARE_MAX_WIDTH
        || info.height > SHARE_MAX_HEIGHT
    {
        return None;
    }
    Some(ColorImage::from_rgb(
        [usize::from(info.width), usize::from(info.height)],
        &pixels,
    ))
}
