use std::{
    error::Error,
    io::Cursor,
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
    last: Option<Instant>,
    rgb: Vec<u8>,
}

pub type Session = CaptureControl<Capture, ErrorBox>;

pub fn start(
    source: impl TryInto<GraphicsCaptureItemType> + Send + 'static,
    output: Outgoing,
) -> Result<Session, String> {
    let settings = Settings::new(
        source,
        CursorCaptureSettings::Default,
        DrawBorderSettings::Default,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Rgba8,
        output,
    );
    Capture::start_free_threaded(settings).map_err(|error| error.to_string())
}

impl GraphicsCaptureApiHandler for Capture {
    type Flags = Outgoing;
    type Error = ErrorBox;

    fn new(context: Context<Outgoing>) -> Result<Self, ErrorBox> {
        Ok(Self {
            output: context.flags,
            last: None,
            rgb: Vec::new(),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _: InternalCaptureControl,
    ) -> Result<(), ErrorBox> {
        let now = Instant::now();
        if self
            .last
            .is_some_and(|last| now.duration_since(last) < Duration::from_millis(125))
        {
            return Ok(());
        }
        self.last = Some(now);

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
