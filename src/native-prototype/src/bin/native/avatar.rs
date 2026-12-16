use std::{
    fs::File,
    io::{Cursor, Read},
    path::Path,
    time::{Duration, Instant},
};

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions, load::SizedTexture};
use image::{
    AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits,
    codecs::gif::GifDecoder, imageops::FilterType,
};
use lira_clean::social::{Avatar, MAX_AVATAR_BYTES};

use super::style::{self, Theme};

const SIDE: u32 = 96;
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_GIF_FRAMES: usize = 120;
const INVALID: &str = "Não foi possível ler a imagem do avatar.";

pub fn import(path: &Path) -> Result<Avatar, &'static str> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|_| INVALID)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err("Escolha um arquivo de até 16 MB.");
    }
    from_bytes(&bytes)
}

pub fn from_data_url(url: &str) -> Option<Avatar> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let (prefix, data) = url.split_once(',')?;
    if !prefix.starts_with("data:image/") || !prefix.ends_with(";base64") || data.len() > 2_000_000
    {
        return None;
    }
    from_bytes(&STANDARD.decode(data).ok()?).ok()
}

fn from_bytes(bytes: &[u8]) -> Result<Avatar, &'static str> {
    let format = image::guess_format(bytes).map_err(|_| INVALID)?;
    if format == ImageFormat::Gif {
        if bytes.len() > MAX_AVATAR_BYTES {
            return Err("Escolha um GIF de até 512 KB.");
        }
        gif_frames(bytes)?;
        return Avatar::from_bytes(bytes).ok_or(INVALID);
    }
    if !matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP
    ) {
        return Err("Escolha uma imagem PNG, JPG, WebP ou GIF.");
    }
    let image = square(read_image(bytes, format, 8192)?);
    let mut output = Cursor::new(Vec::new());
    image
        .write_to(&mut output, ImageFormat::Png)
        .map_err(|_| INVALID)?;
    Avatar::from_bytes(&output.into_inner()).ok_or(INVALID)
}

fn limits(side: u32, allocation: u64) -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(side);
    limits.max_image_height = Some(side);
    limits.max_alloc = Some(allocation);
    limits
}

fn read_image(
    bytes: &[u8],
    format: ImageFormat,
    max_side: u32,
) -> Result<DynamicImage, &'static str> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits(max_side, 128 * 1024 * 1024));
    reader.decode().map_err(|_| INVALID)
}

fn square(image: DynamicImage) -> DynamicImage {
    let side = image.width().min(image.height());
    image
        .crop_imm(
            (image.width() - side) / 2,
            (image.height() - side) / 2,
            side,
            side,
        )
        .resize_exact(SIDE, SIDE, FilterType::Triangle)
}

fn pixels(image: DynamicImage) -> ColorImage {
    ColorImage::from_rgba_unmultiplied([SIDE as usize; 2], &image.to_rgba8())
}

struct Frame {
    end_ms: u64,
    image: ColorImage,
}

fn gif_frames(bytes: &[u8]) -> Result<Vec<Frame>, &'static str> {
    let mut decoder = GifDecoder::new(Cursor::new(bytes)).map_err(|_| INVALID)?;
    decoder
        .set_limits(limits(512, 16 * 1024 * 1024))
        .map_err(|_| "Escolha um GIF de até 512 × 512 pixels.")?;
    let mut frames = Vec::new();
    let mut end_ms = 0;
    for frame in decoder.into_frames() {
        if frames.len() == MAX_GIF_FRAMES {
            return Err("Escolha um GIF com até 120 quadros.");
        }
        let frame = frame.map_err(|_| INVALID)?;
        let (numer, denom) = frame.delay().numer_denom_ms();
        end_ms += u64::from(numer).div_ceil(u64::from(denom)).max(30);
        frames.push(Frame {
            end_ms,
            image: pixels(square(DynamicImage::ImageRgba8(frame.into_buffer()))),
        });
    }
    if frames.is_empty() {
        return Err(INVALID);
    }
    Ok(frames)
}

#[derive(Clone, Copy)]
pub struct Image {
    texture: SizedTexture,
    animated: bool,
}

impl Image {
    pub fn show(ui: &mut egui::Ui, image: Option<Self>, name: &str, size: f32, theme: &Theme) {
        if let Some(image) = image {
            let label = if image.animated {
                format!("Avatar de {name} · GIF animado")
            } else {
                format!("Avatar de {name}")
            };
            ui.add(
                egui::Image::new(image.texture)
                    .fit_to_exact_size(egui::Vec2::splat(size))
                    .corner_radius(6)
                    .alt_text(label),
            );
        } else {
            style::avatar(ui, name, size, theme);
        }
    }
}

#[derive(Default)]
pub struct Preview {
    source: Option<Avatar>,
    animation: Option<Animation>,
}

impl Preview {
    pub fn image(&mut self, ctx: &egui::Context, source: Option<&Avatar>) -> Option<Image> {
        if self.source.as_ref() != source {
            self.source = source.cloned();
            self.animation = source.and_then(|source| Animation::new(ctx, source));
        }
        self.animation
            .as_mut()
            .map(|animation| animation.image(ctx))
    }
}

struct Animation {
    frames: Vec<Frame>,
    start: Instant,
    index: usize,
    texture: TextureHandle,
}

impl Animation {
    fn new(ctx: &egui::Context, source: &Avatar) -> Option<Self> {
        let bytes = source.bytes()?;
        let frames = if bytes.starts_with(b"GIF") {
            gif_frames(&bytes).ok()?
        } else {
            vec![Frame {
                end_ms: 0,
                image: pixels(square(read_image(&bytes, ImageFormat::Png, SIDE).ok()?)),
            }]
        };
        let texture = ctx.load_texture(
            "avatar",
            frames.first()?.image.clone(),
            TextureOptions::LINEAR,
        );
        Some(Self {
            frames,
            start: Instant::now(),
            index: 0,
            texture,
        })
    }

    fn image(&mut self, ctx: &egui::Context) -> Image {
        let animated = self.frames.len() > 1;
        if animated && let Some(last) = self.frames.last() {
            let position = self.start.elapsed().as_millis() as u64 % last.end_ms;
            let index = self
                .frames
                .partition_point(|frame| frame.end_ms <= position);
            let frame = &self.frames[index];
            if index != self.index {
                self.index = index;
                self.texture
                    .set(frame.image.clone(), TextureOptions::LINEAR);
            }
            ctx.request_repaint_after(Duration::from_millis(frame.end_ms - position));
        }
        Image {
            texture: SizedTexture::from_handle(&self.texture),
            animated,
        }
    }
}
