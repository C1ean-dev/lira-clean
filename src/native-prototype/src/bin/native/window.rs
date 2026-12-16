use display_info::DisplayInfo;
use eframe::egui::{self, Pos2, Rect, Vec2, ViewportCommand};
use serde::{Deserialize, Serialize};
use std::time::Duration;

const KEY: &str = "placement";
pub const MIN_SIZE: Vec2 = egui::vec2(390.0, 480.0);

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
        self.fit_to_area(area, display.scale_factor.max(1.0));
        Some(self)
    }

    fn fit_to_area(&mut self, area: Rect, scale: f32) {
        let borders = (self.outer_size_px / self.scale - self.inner_size).max(Vec2::ZERO);
        let largest_size = (area.size() / scale - borders).max(MIN_SIZE);
        self.inner_size = self.inner_size.clamp(MIN_SIZE, largest_size);
        let size = (self.inner_size + borders) * scale;
        self.position_px = self
            .position_px
            .clamp(area.min, area.min + (area.size() - size).max(Vec2::ZERO));
    }
}

struct Restoring {
    target: Placement,
    started: Option<f64>,
    settled_since: Option<f64>,
    previous_scale: Option<f32>,
}

impl Restoring {
    fn new(target: Placement) -> Self {
        Self {
            target,
            started: None,
            settled_since: None,
            previous_scale: None,
        }
    }

    /// `None` completes restoration; otherwise wait for the window manager.
    fn step(
        &mut self,
        current: Option<Placement>,
        scale: f32,
        now: f64,
    ) -> Option<Vec<ViewportCommand>> {
        let started = *self.started.get_or_insert(now);
        if now - started >= 3.0 {
            return None;
        }
        let stable_scale = self.previous_scale == Some(scale);
        self.previous_scale = Some(scale);
        let positioned = current
            .is_some_and(|current| current.position_px.distance(self.target.position_px) <= 2.0);
        let sized = current
            .is_some_and(|current| (current.inner_size - self.target.inner_size).length() <= 2.0);
        if positioned && sized && stable_scale {
            let since = *self.settled_since.get_or_insert(now);
            if now - since >= 0.12 {
                return None;
            }
        } else {
            self.settled_since = None;
        }
        let mut commands = Vec::new();
        if !positioned {
            // Moving can change DPI asynchronously. Resize only after the move
            // is observed and two updates agree on the conversion scale.
            commands.push(ViewportCommand::OuterPosition(
                self.target.position_px / scale,
            ));
        } else if !sized && stable_scale {
            commands.push(ViewportCommand::InnerSize(self.target.inner_size));
        }
        Some(commands)
    }
}

pub struct Layout {
    last: Option<Placement>,
    restoring: Option<Restoring>,
}

impl Layout {
    pub fn load(storage: Option<&dyn eframe::Storage>) -> Self {
        let saved = storage.and_then(|storage| eframe::get_value::<Placement>(storage, KEY));
        Self {
            last: saved,
            restoring: saved
                .and_then(Placement::fit_to_displays)
                .map(Restoring::new),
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
            (!viewport.minimized.unwrap_or(false)
                && !viewport.fullscreen.unwrap_or(false)
                && inner.is_positive())
            .then_some(Placement {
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
        if let Some(restoring) = &mut self.restoring {
            if ctx.input(|input| input.pointer.any_down()) {
                self.restoring = None;
            } else {
                let now = ctx.input(|input| input.time);
                if let Some(commands) = restoring.step(current, scale, now) {
                    for command in commands {
                        ctx.send_viewport_cmd(command);
                    }
                    ctx.request_repaint_after(Duration::from_millis(20));
                    return;
                }
                let maximize = restoring.target.maximized_at.is_some();
                self.restoring = None;
                if maximize {
                    self.last = current;
                    ctx.send_viewport_cmd(ViewportCommand::Maximized(true));
                    return;
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn secondary_window() -> Placement {
        Placement {
            position_px: egui::pos2(1962.0, 42.0),
            outer_size_px: egui::vec2(1836.0, 956.0),
            inner_size: egui::vec2(1836.0 / 1.25 - 16.0, 956.0 / 1.25 - 39.0),
            scale: 1.25,
            maximized_at: None,
        }
    }

    #[test]
    fn fitting_a_valid_secondary_window_preserves_its_physical_geometry() {
        let saved = secondary_window();
        let mut fitted = saved;
        fitted.fit_to_area(
            Rect::from_min_size(egui::pos2(1920.0, 0.0), egui::vec2(1920.0, 1080.0)),
            1.25,
        );
        assert_eq!(fitted.position_px, saved.position_px);
        assert_eq!(fitted.inner_size, saved.inner_size);
    }

    #[test]
    fn an_oversized_or_disconnected_placement_is_still_clamped_to_the_display() {
        let mut fitted = secondary_window();
        fitted.fit_to_area(
            Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 960.0)),
            1.0,
        );
        let borders = fitted.outer_size_px / fitted.scale - secondary_window().inner_size;
        let bounds = Rect::from_min_size(fitted.position_px, fitted.inner_size + borders);
        assert!(Rect::from_min_max(Pos2::ZERO, egui::pos2(1280.0, 960.0)).contains_rect(bounds));
        assert!(fitted.inner_size.x >= MIN_SIZE.x && fitted.inner_size.y >= MIN_SIZE.y);
    }

    #[test]
    fn restoration_moves_before_resizing_and_waits_for_the_new_dpi() {
        let target = secondary_window();
        let mut restoring = Restoring::new(target);
        let mut current = Placement {
            position_px: egui::pos2(14.0, 46.0),
            inner_size: egui::vec2(660.0, 650.0),
            scale: 1.0,
            ..target
        };
        let commands = restoring.step(Some(current), 1.0, 0.0).unwrap();
        assert!(
            matches!(commands.as_slice(), [ViewportCommand::OuterPosition(position)] if *position == target.position_px)
        );
        // More than three frames can elapse before the window manager moves it.
        for frame in 1..=8 {
            assert!(
                restoring
                    .step(Some(current), 1.0, frame as f64 * 0.02)
                    .is_some()
            );
        }
        current.position_px = target.position_px;
        current.scale = 1.25;
        assert!(
            restoring
                .step(Some(current), 1.25, 0.20)
                .unwrap()
                .is_empty()
        );
        let commands = restoring.step(Some(current), 1.25, 0.22).unwrap();
        assert!(
            matches!(commands.as_slice(), [ViewportCommand::InnerSize(size)] if *size == target.inner_size)
        );
        assert!(restoring.step(Some(target), 1.25, 0.24).is_some());
        assert!(restoring.step(Some(target), 1.25, 0.38).is_none());
    }

    #[test]
    fn a_transient_matching_frame_does_not_finish_restoration() {
        let target = secondary_window();
        let mut restoring = Restoring::new(target);
        assert!(restoring.step(Some(target), 1.25, 0.0).is_some());
        assert!(restoring.step(Some(target), 1.25, 0.02).is_some());
        let changed = Placement {
            inner_size: egui::vec2(660.0, 650.0),
            ..target
        };
        assert!(restoring.step(Some(changed), 1.25, 0.10).is_some());
        assert!(restoring.step(Some(target), 1.25, 0.15).is_some());
        assert!(restoring.step(Some(target), 1.25, 0.20).is_some());
        assert!(restoring.step(Some(target), 1.25, 0.30).is_none());
    }

    #[test]
    fn an_unresponsive_window_manager_does_not_leave_restoration_running_forever() {
        let mut restoring = Restoring::new(secondary_window());
        assert!(restoring.step(None, 1.0, 10.0).is_some());
        assert!(restoring.step(None, 1.0, 12.9).is_some());
        assert!(restoring.step(None, 1.0, 13.0).is_none());
    }
}
