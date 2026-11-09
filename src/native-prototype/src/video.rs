use std::{
    error::Error,
    io::Cursor,
    sync::{Arc, Mutex},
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

use crate::link::{Kind, Outgoing};

type ErrorBox = Box<dyn Error + Send + Sync>;

pub struct Capture {
    output: Outgoing,
    next_frame: Option<Instant>,
    rgb: Vec<u8>,
}

pub type Session = CaptureControl<Capture, ErrorBox>;

pub fn start<T>(source: T, output: Outgoing) -> Result<Session, String>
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
        output,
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
    type Flags = Outgoing;
    type Error = ErrorBox;

    fn new(context: Context<Outgoing>) -> Result<Self, ErrorBox> {
        Ok(Self {
            output: context.flags,
            next_frame: None,
            rgb: Vec::new(),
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
        let width = ((source_width as f32 * scale) as usize).max(1);
        let height = ((source_height as f32 * scale) as usize).max(1);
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
        self.output.media(Kind::Picture, jpeg);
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
