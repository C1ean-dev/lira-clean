use std::{
    error::Error,
    io::Cursor,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use eframe::egui::ColorImage;
use jpeg_decoder::{Decoder, PixelFormat};
use jpeg_encoder::{ColorType, Encoder};
use windows_capture::{
    capture::{CaptureControl, Context, GraphicsCaptureApiHandler},
    frame::Frame,
    graphics_capture_api::InternalCaptureControl,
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

pub struct VideoOptions {
    pub mode: Arc<AtomicU8>,
    pub keyframes: Option<Arc<AtomicU64>>,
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
        if self.next_frame.is_some_and(|next| now < next) {
            return Ok(());
        }

        let mut buffer = frame.buffer()?;
        let source_width = buffer.width() as usize;
        let source_height = buffer.height() as usize;
        if source_width == 0 || source_height == 0 {
            return Ok(());
        }
        let scale = (640.0 / source_width as f32)
            .min(480.0 / source_height as f32)
            .min(1.0);
        let mode = self
            .hardware
            .as_ref()
            .map_or(JPEG, |options| options.mode.load(Relaxed));
        let mut width = ((source_width as f32 * scale) as usize).max(1);
        let mut height = ((source_height as f32 * scale) as usize).max(1);
        let hardware = mode != JPEG && width >= 16 && height >= 16;
        if hardware {
            width &= !1;
            height &= !1;
        }
        let stride = buffer.row_pitch() as usize;
        let source = buffer.as_raw_buffer();
        self.rgb.clear();
        self.rgb.reserve(width * height * 3);
        for row in 0..height {
            let offset = (row * source_height / height) * stride;
            for column in 0..width {
                let index = offset + (column * source_width / width) * 4;
                let Some(pixel) = source.get(index..index + 3) else {
                    return Ok(());
                };
                self.rgb.extend_from_slice(pixel);
            }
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
                self.encoder = Some(if mode == VP9_SVC {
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
                self.next_frame = Some(now + Duration::from_millis(80));
                return Ok(());
            }
            self.encoder = None;
        } else {
            self.encoder = None;
            self.encoder_size = [0, 0];
            self.attempted_encoder = false;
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
            Duration::from_secs_f64(jpeg.len() as f64 / 110_000.0).max(Duration::from_millis(80));
        self.next_frame = Some(now + interval);
        self.output.media_at(Kind::Picture, jpeg, now);
        Ok(())
    }
}

pub fn decode(jpeg: Vec<u8>) -> Option<ColorImage> {
    let mut decoder = Decoder::new(Cursor::new(jpeg));
    decoder.set_max_decoding_buffer_size(640 * 480 * 3);
    let pixels = decoder.decode().ok()?;
    let info = decoder.info()?;
    if info.pixel_format != PixelFormat::RGB24 || info.width > 640 || info.height > 480 {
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
}
