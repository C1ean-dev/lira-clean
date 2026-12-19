use std::{
    error::Error,
    io::Cursor,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use eframe::egui::{Color32, ColorImage};
use jpeg_decoder::{Decoder, PixelFormat};
use jpeg_encoder::{ColorType, Encoder};
use lira_clean::lira_compat::transport::{SCREEN_FRAME_INTERVAL, SCREEN_HEIGHT, SCREEN_WIDTH};
use lira_clean::media::video::{SHARE_MAX_HEIGHT, SHARE_MAX_WIDTH};
use windows_capture::{
    capture::{CaptureControl, Context, GraphicsCaptureApiHandler},
    frame::Frame,
    graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl},
    settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
        GraphicsCaptureItemType, MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    },
};

use crate::{
    avc,
    link::{Kind, Outgoing},
};

type ErrorBox = Box<dyn Error + Send + Sync>;

pub struct Capture {
    output: Outgoing,
    next_frame: Option<Instant>,
    next_preview: Option<Instant>,
    rgb: Vec<u8>,
    hardware: Option<VideoOptions>,
    encoder: Option<avc::LiveEncoder>,
    encoder_size: [u16; 2],
    encoder_mode: u8,
    attempted_encoder: bool,
}

pub const JPEG: u8 = 0;
pub const AVC_INTRA: u8 = 1;
pub const AVC_INTERFRAME: u8 = 2;
pub const VP9_SVC: u8 = 3;

/// Ritmo da captura para tela em movimento. O Lira normal vai até
/// `SCREEN_MAX_FRAMERATE = 60`; 12 fps era o motivo do compartilhamento
/// parecer travado (a tela do outro lado pulava).
const SHARE_FRAME_INTERVAL: Duration = Duration::from_millis(33);
const LIVE_PREVIEW_INTERVAL: Duration = Duration::from_millis(125);
pub struct VideoOptions {
    pub mode: Arc<AtomicU8>,
    pub keyframes: Option<Arc<AtomicU64>>,
    pub preview: Arc<Mutex<Option<ColorImage>>>,
    /// Presente apenas na integração WebRTC com o Lira (não no protocolo Clean).
    pub compat_bitrate: Option<Arc<AtomicU32>>,
    /// Indica se algum espectador está assistindo à live compat (evita codificar sem audiência).
    pub compat_watching: Option<Arc<AtomicBool>>,
}

pub type Session = CaptureControl<Capture, ErrorBox>;

pub fn start<T>(source: T, output: Outgoing) -> Result<Session, String>
where
    T: TryInto<GraphicsCaptureItemType> + Send + 'static,
    T::Error: std::fmt::Display,
{
    start_with_codecs(source, output, None)
}

pub fn start_with_codecs<T>(
    source: T,
    output: Outgoing,
    hardware: Option<VideoOptions>,
) -> Result<Session, String>
where
    T: TryInto<GraphicsCaptureItemType> + Send + 'static,
    T::Error: std::fmt::Display,
{
    let detail = Arc::new(Mutex::new(None));
    let settings = Settings::new(
        CaptureSource(source, detail.clone()),
        CursorCaptureSettings::Default,
        DrawBorderSettings::Default,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Rgba8,
        (output, hardware),
    );
    Capture::start_free_threaded(settings).map_err(|error| {
        detail
            .lock()
            .ok()
            .and_then(|message| message.clone())
            .unwrap_or_else(|| error.to_string())
    })
}

fn downscale_rgb(
    source: &[u8],
    stride: usize,
    source_width: usize,
    source_height: usize,
    width: usize,
    height: usize,
    rgb: &mut Vec<u8>,
) -> bool {
    let needed = width * height * 3;
    rgb.resize(needed, 0);
    if width == source_width && height == source_height {
        for row in 0..height {
            let offset = row * stride;
            let Some(src_row) = source.get(offset..offset + width * 4) else {
                rgb.clear();
                return false;
            };
            let dst_row = &mut rgb[row * width * 3..(row + 1) * width * 3];
            for (src_px, dst_px) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(3)) {
                dst_px[0] = src_px[0];
                dst_px[1] = src_px[1];
                dst_px[2] = src_px[2];
            }
        }
        return true;
    }
    for row in 0..height {
        let offset = (row * source_height / height) * stride;
        let dst_row = &mut rgb[row * width * 3..(row + 1) * width * 3];
        for (column, dst_px) in dst_row.chunks_exact_mut(3).enumerate() {
            let index = offset + (column * source_width / width) * 4;
            let Some(pixel) = source.get(index..index + 3) else {
                rgb.clear();
                return false;
            };
            dst_px.copy_from_slice(pixel);
        }
    }
    true
}

fn scaled_dimensions(
    source_width: usize,
    source_height: usize,
    max_width: usize,
    max_height: usize,
) -> Option<[usize; 2]> {
    if source_width == 0 || source_height == 0 || max_width == 0 || max_height == 0 {
        return None;
    }
    let scale = (max_width as f32 / source_width as f32)
        .min(max_height as f32 / source_height as f32)
        .min(1.0);
    let width = ((source_width as f32 * scale) as usize).max(1);
    let height = ((source_height as f32 * scale) as usize).max(1);
    Some([width, height])
}

/// A prévia local não passa pelo limite de resolução do codificador de rede.
/// Mantenha os detalhes da fonte até 4K (também em orientação vertical),
/// inclusive no cartão pequeno, para ampliar sem esperar outro quadro.
fn live_preview_image(
    source: &[u8],
    stride: usize,
    source_width: usize,
    source_height: usize,
) -> Option<ColorImage> {
    let (max_width, max_height) = if source_height > source_width {
        (2160, 3840)
    } else {
        (3840, 2160)
    };
    let [width, height] = scaled_dimensions(source_width, source_height, max_width, max_height)?;
    let row_bytes = source_width.checked_mul(4)?;
    if stride < row_bytes {
        return None;
    }
    // Use diretamente os pixels da captura, sem criar outro buffer RGB nem
    // tratar o canal alfa da janela como transparência na interface.
    let mut pixels = Vec::with_capacity(width * height);
    for y in 0..height {
        let offset = (y * source_height / height) * stride;
        let row = source.get(offset..offset + row_bytes)?;
        if width == source_width {
            pixels.extend(
                row.chunks_exact(4)
                    .map(|pixel| Color32::from_rgb(pixel[0], pixel[1], pixel[2])),
            );
        } else {
            pixels.extend((0..width).map(|x| {
                let i = (x * source_width / width) * 4;
                Color32::from_rgb(row[i], row[i + 1], row[i + 2])
            }));
        }
    }
    Some(ColorImage::new([width, height], pixels))
}

struct ThumbnailCapture {
    sender: Option<mpsc::SyncSender<ColorImage>>,
}

impl GraphicsCaptureApiHandler for ThumbnailCapture {
    type Flags = mpsc::SyncSender<ColorImage>;
    type Error = ErrorBox;

    fn new(context: Context<Self::Flags>) -> Result<Self, ErrorBox> {
        Ok(Self {
            sender: Some(context.flags),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), ErrorBox> {
        let mut buffer = frame.buffer()?;
        let source_width = buffer.width() as usize;
        let source_height = buffer.height() as usize;
        if let Some([width, height]) = scaled_dimensions(source_width, source_height, 288, 162) {
            let stride = buffer.row_pitch() as usize;
            let mut rgb = Vec::new();
            if downscale_rgb(
                buffer.as_raw_buffer(),
                stride,
                source_width,
                source_height,
                width,
                height,
                &mut rgb,
            ) && let Some(sender) = self.sender.take()
            {
                let _ = sender.try_send(ColorImage::from_rgb([width, height], &rgb));
            }
        }
        capture_control.stop();
        Ok(())
    }
}

pub fn capture_thumbnail<T>(
    source: T,
    timeout: Duration,
    cancelled: &AtomicBool,
) -> Result<ColorImage, String>
where
    T: TryInto<GraphicsCaptureItemType> + Send + 'static,
    T::Error: std::fmt::Display,
{
    if cancelled.load(Relaxed) {
        return Err("Cancelado".into());
    }
    let detail = Arc::new(Mutex::new(None));
    let cursor = if GraphicsCaptureApi::is_cursor_settings_supported().unwrap_or(false) {
        CursorCaptureSettings::WithoutCursor
    } else {
        CursorCaptureSettings::Default
    };
    let border = if GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false) {
        DrawBorderSettings::WithoutBorder
    } else {
        DrawBorderSettings::Default
    };
    let (sender, frames) = mpsc::sync_channel(1);
    let settings = Settings::new(
        CaptureSource(source, detail.clone()),
        cursor,
        border,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Rgba8,
        sender,
    );
    let session = ThumbnailCapture::start_free_threaded(settings).map_err(|error| {
        detail
            .lock()
            .ok()
            .and_then(|message| message.clone())
            .unwrap_or_else(|| error.to_string())
    })?;
    let deadline = Instant::now() + timeout;
    let mut result = Err("Tempo esgotado na prévia.".into());
    loop {
        if let Ok(image) = frames.try_recv() {
            result = Ok(image);
            break;
        }
        if cancelled.load(Relaxed) || session.is_finished() || Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    let _ = session.stop();
    if result.is_err()
        && let Ok(image) = frames.try_recv()
    {
        return Ok(image);
    }
    result
}

struct CaptureSource<T>(T, Arc<Mutex<Option<String>>>);

impl<T: TryInto<GraphicsCaptureItemType>> TryInto<GraphicsCaptureItemType> for CaptureSource<T>
where
    T::Error: std::fmt::Display,
{
    type Error = T::Error;
    fn try_into(self) -> Result<GraphicsCaptureItemType, Self::Error> {
        self.0.try_into().inspect_err(|error| {
            if let Ok(mut message) = self.1.lock() {
                *message = Some(format!("Não foi possível capturar a fonte: {error}"));
            }
        })
    }
}

impl GraphicsCaptureApiHandler for Capture {
    type Flags = (Outgoing, Option<VideoOptions>);
    type Error = ErrorBox;

    fn new(context: Context<Self::Flags>) -> Result<Self, ErrorBox> {
        let (output, hardware) = context.flags;
        Ok(Self {
            output,
            next_frame: None,
            next_preview: None,
            rgb: Vec::new(),
            hardware,
            encoder: None,
            encoder_size: [0, 0],
            encoder_mode: JPEG,
            attempted_encoder: false,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _: InternalCaptureControl,
    ) -> Result<(), ErrorBox> {
        let now = Instant::now();
        let compat = self
            .hardware
            .as_ref()
            .is_some_and(|options| options.compat_bitrate.is_some());
        let interval = if compat {
            SCREEN_FRAME_INTERVAL
        } else {
            SHARE_FRAME_INTERVAL
        };
        // Jitter de timestamps de captura não deve descartar todo segundo
        // quadro de um monitor de 60 Hz (intervalos de ~16,67 ms).
        let tolerance = if compat {
            Duration::from_millis(1)
        } else {
            Duration::ZERO
        };
        let send_frame = self.next_frame.is_none_or(|next| now + tolerance >= next);
        let update_preview =
            self.hardware.is_some() && self.next_preview.is_none_or(|next| now >= next);
        if !send_frame && !update_preview {
            return Ok(());
        }

        let mut buffer = frame.buffer()?;
        let source_width = buffer.width() as usize;
        let source_height = buffer.height() as usize;
        if source_width == 0 || source_height == 0 {
            return Ok(());
        }
        let stride = buffer.row_pitch() as usize;
        // A cadência da prévia é independente do JPEG/codec e do upload. Use
        // a mesma captura, mantendo só o último quadro sem bloquear a UI.
        if update_preview && let Some(options) = &self.hardware {
            self.next_preview = Some(now + LIVE_PREVIEW_INTERVAL);
            if let Some(image) =
                live_preview_image(buffer.as_raw_buffer(), stride, source_width, source_height)
                && let Ok(mut preview) = options.preview.try_lock()
            {
                *preview = Some(image);
            }
        }
        if !send_frame {
            return Ok(());
        }
        let (max_width, max_height) = if compat {
            (SCREEN_WIDTH, SCREEN_HEIGHT)
        } else {
            (usize::from(SHARE_MAX_WIDTH), usize::from(SHARE_MAX_HEIGHT))
        };
        let Some([mut width, mut height]) =
            scaled_dimensions(source_width, source_height, max_width, max_height)
        else {
            return Ok(());
        };
        let mode = self
            .hardware
            .as_ref()
            .map_or(JPEG, |options| options.mode.load(Relaxed));
        let hardware = mode != JPEG && width >= 16 && height >= 16;
        if hardware {
            width &= !1;
            height &= !1;
        }
        if !downscale_rgb(
            buffer.as_raw_buffer(),
            stride,
            source_width,
            source_height,
            width,
            height,
            &mut self.rgb,
        ) {
            return Ok(());
        }
        if hardware && let Some(options) = &self.hardware {
            let size = [width as u16, height as u16];
            if self.encoder_size != size || self.encoder_mode != mode {
                self.encoder = None;
                self.encoder_size = size;
                self.encoder_mode = mode;
                self.attempted_encoder = false;
            }
            if !self.attempted_encoder {
                let output = self.output.clone();
                let allowed = options.mode.clone();
                let keyframes = if mode == AVC_INTERFRAME || mode == VP9_SVC {
                    options.keyframes.clone()
                } else {
                    None
                };
                let sink = move |packet: Vec<u8>, captured| {
                    if allowed.load(Relaxed) == mode {
                        let kind = if lira_clean::media::video::AvcPicture::read(&packet)
                            .is_some_and(|frame| frame.temporal_layer == Some(1))
                        {
                            Kind::PictureEnhanced
                        } else {
                            Kind::Picture
                        };
                        output.media_at(kind, packet, captured);
                    }
                };
                self.encoder = Some(if let Some(bitrate) = &options.compat_bitrate {
                    avc::LiveEncoder::start_compat(
                        size,
                        keyframes,
                        bitrate.clone(),
                        options.compat_watching.clone(),
                        sink,
                    )
                } else if mode == VP9_SVC {
                    avc::LiveEncoder::start_svc(size, keyframes, sink)
                } else {
                    avc::LiveEncoder::start(size, keyframes, sink)
                });
                self.attempted_encoder = true;
            }
            if self
                .encoder
                .as_ref()
                .is_some_and(|encoder| encoder.submit(&self.rgb, now))
            {
                self.next_frame = Some(if compat {
                    self.next_frame.map_or(now + interval, |next| {
                        (next + interval).max(now + interval - tolerance)
                    })
                } else {
                    now + interval
                });
                return Ok(());
            }
            self.encoder = None;
        } else {
            self.encoder = None;
            self.encoder_size = [0, 0];
            self.attempted_encoder = false;
        }
        // A sala Lira não entende JPEG. Tente novamente H.264 em vez de
        // produzir uma transmissão que o espectador não consegue decodificar.
        if compat {
            self.attempted_encoder = false;
            self.next_frame = Some(now + Duration::from_millis(100));
            return Ok(());
        }
        let mut jpeg = Vec::new();
        Encoder::new(&mut jpeg, 72).encode(
            &self.rgb,
            width as u16,
            height as u16,
            ColorType::Rgb,
        )?;
        // Keep headroom under the Internet video budget when a detailed image
        // requires a larger JPEG. The capture source can also update less often.
        let interval =
            Duration::from_secs_f64(jpeg.len() as f64 / 110_000.0).max(SHARE_FRAME_INTERVAL);
        self.next_frame = Some(now + interval);
        self.output.media_at(Kind::Picture, jpeg, now);
        Ok(())
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    struct UnavailableSource;
    impl TryInto<GraphicsCaptureItemType> for UnavailableSource {
        type Error = &'static str;
        fn try_into(self) -> Result<GraphicsCaptureItemType, Self::Error> {
            Err("Windows recusou a fonte (0x80070057)")
        }
    }

    #[test]
    fn capture_source_preserves_the_windows_error_for_the_interface() {
        let detail = Arc::new(Mutex::new(None));
        let result: Result<GraphicsCaptureItemType, _> =
            CaptureSource(UnavailableSource, detail.clone()).try_into();
        assert!(result.is_err());
        assert_eq!(
            detail.lock().unwrap().as_deref(),
            Some("Não foi possível capturar a fonte: Windows recusou a fonte (0x80070057)")
        );
    }

    #[test]
    fn picker_accepts_hd_preview_and_limits_larger_images() {
        for (width, height) in [(1280, 720), (1281, 720), (1280, 721)] {
            let rgb = vec![42; usize::from(width) * usize::from(height) * 3];
            let mut jpeg = Vec::new();
            Encoder::new(&mut jpeg, 72)
                .encode(&rgb, width, height, ColorType::Rgb)
                .unwrap();
            assert_eq!(decode(jpeg).is_some(), width == 1280 && height == 720);
        }
    }

    #[test]
    fn thumbnail_dimensions_fit_within_bounds_and_preserve_aspect() {
        assert_eq!(scaled_dimensions(1920, 1080, 288, 162), Some([288, 162]));
        assert_eq!(scaled_dimensions(1080, 1920, 288, 162), Some([91, 162]));
        assert_eq!(scaled_dimensions(160, 90, 288, 162), Some([160, 90]));
        assert_eq!(scaled_dimensions(0, 100, 288, 162), None);
    }

    #[test]
    fn live_preview_preserves_source_pixels_beyond_network_resolution() {
        let (width, height) = (1920, 1080);
        let stride = width * 4 + 16;
        let mut source = vec![0; stride * height];
        // Detalhes de um pixel (texto fino), inclusive na última linha;
        // o padding e alfa da captura não devem alterar a imagem.
        let offset = (height - 1) * stride + (width - 2) * 4;
        source[offset..offset + 8].copy_from_slice(&[255, 0, 0, 0, 0, 255, 0, 0]);
        let image = live_preview_image(&source, stride, width, height).unwrap();
        assert_eq!(image.size, [width, height]);
        assert_eq!(image.pixels[width * height - 2], Color32::RED);
        assert_eq!(image.pixels[width * height - 1], Color32::GREEN);
        assert!(live_preview_image(&source[..4], stride, width, height).is_none());
    }
}
