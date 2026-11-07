use display_info::DisplayInfo;
use eframe::egui::{self, Pos2, Rect, Vec2, ViewportCommand};
use serde::{Deserialize, Serialize};

const KEY: &str = "placement";
pub const MIN_SIZE: Vec2 = egui::vec2(640.0, 530.0);

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Placement {
    position_px: Pos2,
    outer_size_px: Vec2,
    inner_size: Vec2,
    scale: f32,
    maximized_at: Option<Pos2>,
}

impl Placement {
    fn fit_to_displays(mut self) -> Option<Self> {
        if !self.position_px.is_finite()
            || !self.outer_size_px.is_finite()
            || !self.inner_size.is_finite()
            || !self.scale.is_finite()
            || self.scale <= 0.0
        {
            return None;
        }
        let window = Rect::from_min_size(self.position_px, self.outer_size_px);
        let displays = DisplayInfo::all().ok()?;
        let (display, area) = displays
            .iter()
            .map(|display| {
                let origin = egui::pos2(display.x as f32, display.y as f32);
                let size = egui::vec2(display.width as f32, display.height as f32);
                (display, Rect::from_min_size(origin, size))
            })
            .max_by(|(a, area_a), (b, area_b)| {
                let has_maximized_center = |area: &Rect| {
                    self.maximized_at
                        .is_some_and(|center| area.contains(center))
                };
                let overlap = |area: &Rect| {
                    let size = area.intersect(window).size().max(Vec2::ZERO);
                    size.x * size.y
                };
                has_maximized_center(area_a)
                    .cmp(&has_maximized_center(area_b))
                    .then_with(|| overlap(area_a).total_cmp(&overlap(area_b)))
                    .then_with(|| a.is_primary.cmp(&b.is_primary))
            })?;
        let scale = display.scale_factor.max(1.0);
        let borders = (self.outer_size_px / self.scale - self.inner_size).max(Vec2::ZERO);
        let largest_size = (area.size() / scale - borders).max(MIN_SIZE);
        self.inner_size = self.inner_size.clamp(MIN_SIZE, largest_size);
        let size = (self.inner_size + borders) * scale;
        self.position_px = self
            .position_px
            .clamp(area.min, area.min + (area.size() - size).max(Vec2::ZERO));
        Some(self)
    }
}

pub struct Layout {
    last: Option<Placement>,
    restoring: Option<(Placement, u8)>,
}

impl Layout {
    pub fn load(storage: Option<&dyn eframe::Storage>) -> Self {
        let saved = storage.and_then(|storage| eframe::get_value::<Placement>(storage, KEY));
        Self {
            last: saved,
            restoring: saved
                .and_then(Placement::fit_to_displays)
                .map(|placement| (placement, 3)),
        }
    }

    pub fn save(&self, storage: &mut dyn eframe::Storage) {
        if let Some(placement) = &self.last {
            eframe::set_value(storage, KEY, placement);
        }
    }

    pub fn update(&mut self, ctx: &egui::Context) {
        let scale = ctx.pixels_per_point();
        let current = ctx.input(|input| {
            let viewport = input.viewport();
            let outer = viewport.outer_rect?;
            let inner = viewport.inner_rect?;
            (!viewport.minimized.unwrap_or(false) && inner.is_positive()).then_some(Placement {
                position_px: outer.min * scale,
                outer_size_px: outer.size() * scale,
                inner_size: inner.size(),
                scale,
                maximized_at: viewport
                    .maximized
                    .unwrap_or(false)
                    .then(|| outer.center() * scale),
            })
        });
        if let Some((target, attempts)) = &mut self.restoring {
            let settled = current.is_some_and(|current| {
                current.position_px.distance(target.position_px) <= 2.0
                    && (current.inner_size - target.inner_size).length() <= 2.0
            });
            if !settled && *attempts > 0 {
                *attempts -= 1;
                // egui converts this command using the window's current DPI.
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(target.position_px / scale));
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(target.inner_size));
                ctx.request_repaint();
                return;
            }
            let maximize = target.maximized_at.is_some();
            self.restoring = None;
            if maximize {
                self.last = current;
                ctx.send_viewport_cmd(ViewportCommand::Maximized(true));
                return;
            }
        }
        if let Some(current) = current {
            if current.maximized_at.is_some() {
                if let Some(last) = &mut self.last {
                    last.maximized_at = current.maximized_at;
                }
            } else {
                self.last = Some(current);
            }
        }
    }
}
