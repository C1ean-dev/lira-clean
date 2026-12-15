use std::sync::Arc;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontFamily, FontId, Frame, Margin, Pos2, Rect, Response,
    RichText, Sense, Shadow, Shape, Stroke, StrokeKind, TextStyle, Ui, WidgetInfo, WidgetType,
    pos2, vec2,
};

pub const RAIL: Color32 = Color32::from_rgb(0x10, 0x0c, 0x18);
pub const SIDEBAR: Color32 = Color32::from_rgb(0x13, 0x0e, 0x1c);
pub const CHAT: Color32 = Color32::from_rgb(0x15, 0x10, 0x20);
pub const CONTROL: Color32 = Color32::from_rgb(0x1e, 0x16, 0x2b);
pub const ONLINE: Color32 = Color32::from_rgb(0xb9, 0xe9, 0x9f);
pub const ERROR: Color32 = Color32::from_rgb(0xff, 0xb0, 0xbd);

const PIXELIFY: &str = "Pixelify Sans";
const MARTIAN: &str = "Martian Mono";

pub struct Theme {
    pub name: &'static str,
    pub ink: Color32,
    pub accent: Color32,
    pub muted: Color32,
    pub rule: Color32,
}

pub const THEMES: [Theme; 3] = [
    Theme {
        name: "Noite",
        ink: Color32::from_rgb(0xf3, 0xec, 0xff),
        accent: Color32::from_rgb(0xd1, 0xb5, 0xff),
        muted: Color32::from_rgb(0xc1, 0xb0, 0xd2),
        rule: Color32::from_rgb(0x82, 0x69, 0x98),
    },
    Theme {
        name: "Dia",
        ink: Color32::from_rgb(0xff, 0xf3, 0xdf),
        accent: Color32::from_rgb(0xf5, 0xcc, 0x85),
        muted: Color32::from_rgb(0xd2, 0xbe, 0xa0),
        rule: Color32::from_rgb(0xa1, 0x84, 0x60),
    },
    Theme {
        name: "Natureza",
        ink: Color32::from_rgb(0xee, 0xf8, 0xe9),
        accent: Color32::from_rgb(0xb9, 0xe9, 0x9f),
        muted: Color32::from_rgb(0xb4, 0xc8, 0xad),
        rule: Color32::from_rgb(0x6b, 0x88, 0x62),
    },
];

impl Theme {
    pub fn apply(&self, ctx: &egui::Context) {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = SIDEBAR;
        visuals.window_fill = SIDEBAR;
        visuals.extreme_bg_color = RAIL;
        visuals.override_text_color = Some(self.ink);
        visuals.weak_text_color = Some(self.muted);
        visuals.error_fg_color = ERROR;
        visuals.window_stroke = Stroke::new(1.0_f32, self.rule);
        visuals.window_corner_radius = CornerRadius::same(12);
        visuals.selection.bg_fill = CONTROL;
        visuals.selection.stroke = Stroke::new(1.0_f32, self.accent);
        let states = &mut visuals.widgets;
        for widget in [
            &mut states.inactive,
            &mut states.hovered,
            &mut states.active,
            &mut states.open,
        ] {
            widget.bg_fill = CONTROL;
            widget.weak_bg_fill = CONTROL;
            widget.bg_stroke = Stroke::new(1.0_f32, self.rule.gamma_multiply(0.72));
            widget.corner_radius = CornerRadius::same(8);
            widget.expansion = 0.0;
        }
        states.hovered.bg_stroke.color = self.accent;
        states.active.bg_stroke.color = self.accent;
        states.open.bg_stroke.color = self.accent;
        ctx.set_visuals(visuals);
    }

    pub fn rule(&self, ui: &mut Ui) {
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
        ui.painter().extend(Shape::dashed_line(
            &[rect.left_center(), rect.right_center()],
            Stroke::new(1.0_f32, self.rule.gamma_multiply(0.48)),
            2.0,
            2.0,
        ));
    }
}

pub fn configure(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        PIXELIFY.into(),
        Arc::new(egui::FontData::from_static(include_bytes!(
            "../../../../../ui/assets/pixelify.ttf"
        ))),
    );
    fonts.font_data.insert(
        MARTIAN.into(),
        Arc::new(egui::FontData::from_static(include_bytes!(
            "../../../../../ui/assets/martian.ttf"
        ))),
    );
    fonts.families.insert(
        FontFamily::Name(PIXELIFY.into()),
        vec![PIXELIFY.into(), MARTIAN.into()],
    );
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        fonts
            .families
            .entry(family)
            .or_default()
            .insert(0, MARTIAN.into());
    }
    ctx.set_fonts(fonts);
    THEMES[0].apply(ctx);
    ctx.global_style_mut(|style| {
        style.text_styles.insert(TextStyle::Heading, pixel(25.0));
        style
            .text_styles
            .insert(TextStyle::Body, FontId::proportional(13.0));
        style
            .text_styles
            .insert(TextStyle::Button, FontId::proportional(12.0));
        style
            .text_styles
            .insert(TextStyle::Small, FontId::proportional(11.0));
        style.spacing.item_spacing = vec2(8.0, 8.0);
        style.spacing.button_padding = vec2(10.0, 6.0);
        style.spacing.interact_size.y = 32.0;
    });
}

pub fn update_pointer(ctx: &egui::Context) {
    // Keep cursors already chosen for text, links, and resizing.
    if ctx.output(|output| output.cursor_icon) != egui::CursorIcon::Default {
        return;
    }
    let hovered = ctx.interaction_snapshot(|snapshot| snapshot.hovered.clone());
    if hovered.iter().any(|&id| {
        ctx.read_response(id).is_some_and(|response| {
            response.enabled() && response.sense.senses_click() && !response.sense.senses_drag()
        })
    }) {
        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
    }
}

pub fn pixel(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(PIXELIFY.into()))
}

pub fn panel(fill: Color32, x: i8, y: i8) -> Frame {
    Frame::new()
        .fill(fill)
        .inner_margin(Margin::symmetric(x, y))
}

/// Pílula flutuante dos controles da chamada: fundo arredondado
/// translúcido com sombra, só do tamanho dos ícones que envolve.
pub fn call_pill(theme: &Theme) -> Frame {
    Frame::new()
        .fill(Color32::from_rgba_unmultiplied(0x1e, 0x16, 0x2b, 235))
        .stroke(Stroke::new(1.0_f32, theme.rule.gamma_multiply(0.65)))
        .corner_radius(28)
        .inner_margin(Margin::symmetric(10, 8))
        .shadow(Shadow {
            offset: [0, 4],
            blur: 12,
            spread: 0,
            color: Color32::from_black_alpha(120),
        })
}

pub fn initials(name: &str) -> String {
    name.split(|ch: char| !ch.is_alphanumeric())
        .filter_map(|word| word.chars().next())
        .take(2)
        .flat_map(char::to_uppercase)
        .take(2)
        .collect()
}

pub fn avatar(ui: &mut Ui, name: &str, size: f32, theme: &Theme) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    ui.painter().rect(
        rect,
        6.0,
        CONTROL,
        Stroke::new(1.0_f32, theme.rule),
        StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        initials(name),
        pixel((size * 0.5).clamp(11.0, 17.0)),
        theme.accent,
    );
}

pub fn avatar_with_status(
    ui: &mut Ui,
    name: &str,
    size: f32,
    online: bool,
    ring_bg: Color32,
    theme: &Theme,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    let radius = (size * 0.24).clamp(6.0, 10.0);
    ui.painter().rect(
        rect,
        radius,
        CONTROL,
        Stroke::new(1.0_f32, theme.rule),
        StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        initials(name),
        pixel((size * 0.46).clamp(11.0, 17.0)),
        theme.accent,
    );
    let dot_center = pos2(rect.right() - 2.5, rect.bottom() - 2.5);
    let dot_r = (size * 0.11).clamp(3.0, 4.2);
    ui.painter().circle_filled(dot_center, dot_r + 1.8, ring_bg);
    ui.painter().circle_filled(
        dot_center,
        dot_r,
        if online {
            ONLINE
        } else {
            theme.muted.gamma_multiply(0.55)
        },
    );
}

pub fn status_dot(ui: &mut Ui, radius: f32, color: Color32) {
    let side = radius * 2.0 + 2.0;
    let (rect, _) = ui.allocate_exact_size(vec2(side, side), Sense::hover());
    ui.painter().circle_filled(rect.center(), radius, color);
}

pub fn lock_icon(ui: &mut Ui, size: f32, color: Color32) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    let s = size / 16.0;
    let pt = |x: f32, y: f32| pos2(rect.left() + x * s, rect.top() + y * s);
    let stroke = Stroke::new((1.2 * s).max(1.0), color);
    let body = Rect::from_min_max(pt(3.0, 7.5), pt(13.0, 14.5));
    ui.painter()
        .rect_stroke(body, 2.0 * s, stroke, StrokeKind::Inside);
    let shackle: Vec<Pos2> = (0..=8)
        .map(|i| {
            let angle = std::f32::consts::PI * (i as f32 / 8.0);
            pt(8.0 - 2.8 * angle.cos(), 7.5 - 3.8 * angle.sin())
        })
        .collect();
    ui.painter().line(shackle, stroke);
    response
}

pub fn check_icon(ui: &mut Ui, size: f32, double: bool, color: Color32) -> Response {
    let width = if double { size * 1.35 } else { size };
    let (rect, response) = ui.allocate_exact_size(vec2(width, size), Sense::hover());
    let s = size / 16.0;
    let pt = |x: f32, y: f32| pos2(rect.left() + x * s, rect.top() + y * s);
    let stroke = Stroke::new((1.25 * s).max(1.0), color);
    ui.painter()
        .line(vec![pt(2.5, 8.5), pt(6.0, 12.0), pt(13.0, 4.5)], stroke);
    if double {
        ui.painter()
            .line(vec![pt(8.5, 12.0), pt(11.5, 12.0), pt(18.5, 4.5)], stroke);
    }
    response
}

pub fn empty(ui: &mut Ui, title: &str, description: &str, icon: Icon, theme: &Theme) {
    let size = ui.available_size();
    ui.allocate_ui_with_layout(size, egui::Layout::top_down(egui::Align::Center), |ui| {
        ui.add_space(((size.y - 108.0) / 2.0).max(0.0));
        let (rect, _) = ui.allocate_exact_size(vec2(35.0, 35.0), Sense::hover());
        icon.paint(ui, rect, theme.accent);
        ui.add_space(8.0);
        ui.label(RichText::new(title).font(pixel(24.0)));
        ui.label(RichText::new(description).color(theme.muted));
    });
}

pub enum Icon {
    Lira,
    Plus,
    Join,
    People,
    Theme(usize),
    Send,
    Chat,
    Globe,
    Channels,
    Settings,
    Microphone(bool),
    Headphones(bool),
    Chevron,
    Screen(bool),
    Leave,
    Expand(bool),
}

impl Icon {
    pub fn button(
        self,
        ui: &mut Ui,
        label: &str,
        size: f32,
        round: bool,
        theme: &Theme,
    ) -> Response {
        self.button_selected(ui, label, size, round, false, theme)
    }

    pub fn button_selected(
        self,
        ui: &mut Ui,
        label: &str,
        size: f32,
        round: bool,
        selected: bool,
        theme: &Theme,
    ) -> Response {
        let (rect, response) = ui.allocate_exact_size(vec2(size, size), Sense::click());
        response.widget_info(|| {
            if selected {
                WidgetInfo::selected(WidgetType::Button, ui.is_enabled(), true, label)
            } else {
                WidgetInfo::labeled(WidgetType::Button, ui.is_enabled(), label)
            }
        });
        let hovered = response.hovered() || response.has_focus();
        let radius = if round { size / 2.0 } else { 8.0 };
        let fill = if selected {
            theme.accent.gamma_multiply(0.18)
        } else if hovered {
            CONTROL
        } else {
            Color32::TRANSPARENT
        };
        let border = if selected || hovered {
            theme.accent
        } else {
            theme.rule.gamma_multiply(0.78)
        };
        let border_width = if selected { 1.4_f32 } else { 1.0_f32 };
        if selected || hovered || !matches!(self, Self::Lira) {
            ui.painter().rect(
                rect,
                radius,
                fill,
                Stroke::new(border_width, border),
                StrokeKind::Inside,
            );
        }
        let icon_size = if matches!(self, Self::Lira) {
            size * 0.78
        } else {
            20.0
        };
        self.paint(
            ui,
            Rect::from_center_size(rect.center(), vec2(icon_size, icon_size)),
            theme.accent,
        );
        response.on_hover_text(label)
    }

    pub fn dock_button(self, ui: &mut Ui, label: &str, theme: &Theme) -> Response {
        let arrow = matches!(self, Self::Chevron);
        let muted = matches!(self, Self::Microphone(true) | Self::Headphones(true));
        let (rect, response) =
            ui.allocate_exact_size(vec2(if arrow { 16.0 } else { 30.0 }, 32.0), Sense::click());
        response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, ui.is_enabled(), label));
        let hovered = response.hovered() || response.has_focus();
        if hovered || muted {
            ui.painter()
                .rect_filled(rect, 6.0, if hovered { SIDEBAR } else { RAIL });
        }
        let ink = if muted {
            ERROR
        } else if arrow {
            theme.muted
        } else {
            theme.accent
        };
        let size = if arrow { 14.0 } else { 20.0 };
        self.paint(
            ui,
            Rect::from_center_size(rect.center(), vec2(size, size)),
            ink,
        );
        response.on_hover_text(label)
    }

    /// Botão circular compacto da barra de chamada (mic, tela, chat,
    /// sair): ícone vetorial, tooltip e rótulo acessível com o mesmo
    /// texto, estado selecionado em destaque e perigo em vermelho.
    pub fn call_button(
        self,
        ui: &mut Ui,
        label: &str,
        theme: &Theme,
        selected: bool,
        danger: bool,
    ) -> Response {
        let size = 40.0;
        let (rect, response) = ui.allocate_exact_size(vec2(size, size), Sense::click());
        response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, ui.is_enabled(), label));
        let enabled = ui.is_enabled();
        let hovered = enabled && (response.hovered() || response.has_focus());
        let danger_fill = Color32::from_rgb(0x5a, 0x1f, 0x2e);
        let danger_hover = Color32::from_rgb(0x7a, 0x28, 0x3d);
        let (fill, border, ink) = if !enabled {
            (CONTROL, theme.rule.gamma_multiply(0.5), theme.muted)
        } else if danger {
            (
                if hovered { danger_hover } else { danger_fill },
                if hovered {
                    ERROR
                } else {
                    ERROR.gamma_multiply(0.75)
                },
                ERROR,
            )
        } else if selected {
            (CONTROL, theme.accent, theme.accent)
        } else {
            (
                if hovered { SIDEBAR } else { CONTROL },
                if hovered {
                    theme.accent
                } else {
                    theme.rule.gamma_multiply(0.78)
                },
                theme.ink,
            )
        };
        ui.painter().rect(
            rect,
            size / 2.0,
            fill,
            Stroke::new(1.0_f32, border),
            StrokeKind::Inside,
        );
        self.paint(
            ui,
            Rect::from_center_size(rect.center(), vec2(20.0, 20.0)),
            ink,
        );
        response.on_hover_text(label)
    }

    pub fn paint(&self, ui: &Ui, rect: Rect, ink: Color32) {
        let painter = ui.painter();
        let point = |x: f32, y: f32| {
            pos2(
                rect.left() + x * rect.width() / 24.0,
                rect.top() + y * rect.height() / 24.0,
            )
        };
        let stroke = Stroke::new(1.2_f32, ink);
        let path = |pairs: &[(f32, f32)]| {
            let points: Vec<Pos2> = pairs.iter().map(|&(x, y)| point(x, y)).collect();
            painter.add(Shape::line(points, stroke));
        };
        let circle = |x, y, r| painter.circle_stroke(point(x, y), r * rect.width() / 24.0, stroke);
        match self {
            Self::Lira => {
                path(&[(5., 2.), (8., 2.), (8., 4.5), (5., 4.5), (5., 2.)]);
                path(&[(16., 2.), (19., 2.), (19., 4.5), (16., 4.5), (16., 2.)]);
                path(&[
                    (6.5, 4.5),
                    (5., 6.),
                    (5., 14.),
                    (8., 18.),
                    (16., 18.),
                    (19., 14.),
                    (19., 6.),
                    (17.5, 4.5),
                ]);
                path(&[(4., 6.), (20., 6.)]);
                for x in [8., 10., 12., 14., 16.] {
                    path(&[(x, 6.), (x, 18.)]);
                }
                path(&[(10., 18.), (10., 22.)]);
                path(&[(14., 18.), (14., 22.)]);
                path(&[(7., 22.), (17., 22.)]);
            }
            Self::Plus => {
                path(&[(5., 12.), (19., 12.)]);
                path(&[(12., 5.), (12., 19.)]);
            }
            Self::Join => {
                path(&[(13., 4.), (20., 4.), (20., 20.), (13., 20.)]);
                path(&[(3., 12.), (15., 12.), (10., 7.)]);
                path(&[(15., 12.), (10., 17.)]);
            }
            Self::People => {
                circle(12., 7., 3.);
                path(&[
                    (6., 20.),
                    (6., 16.),
                    (9., 13.),
                    (15., 13.),
                    (18., 16.),
                    (18., 20.),
                ]);
                path(&[(4., 9.), (2., 11.), (2., 15.)]);
                path(&[(20., 9.), (22., 11.), (22., 15.)]);
            }
            Self::Theme(1) => {
                circle(12., 12., 4.);
                for i in 0..8 {
                    let (y, x) = (i as f32 * std::f32::consts::FRAC_PI_4).sin_cos();
                    path(&[(12. + x * 7., 12. + y * 7.), (12. + x * 9., 12. + y * 9.)]);
                }
            }
            Self::Theme(2) => {
                path(&[
                    (5., 19.),
                    (5., 12.),
                    (9., 6.),
                    (20., 4.),
                    (18., 15.),
                    (12., 19.),
                    (5., 19.),
                ]);
                path(&[(3., 21.), (15., 9.)]);
            }
            Self::Theme(_) => path(&[
                (11., 3.),
                (7., 4.),
                (4., 8.),
                (4., 14.),
                (8., 19.),
                (14., 20.),
                (19., 17.),
                (21., 13.),
                (16., 14.),
                (12., 12.),
                (10., 8.),
                (11., 3.),
            ]),
            Self::Send => {
                path(&[(3., 4.), (21., 12.), (3., 20.), (7., 12.), (3., 4.)]);
                path(&[(7., 12.), (17., 12.)]);
            }
            Self::Chat => {
                path(&[
                    (2., 3.),
                    (22., 3.),
                    (22., 17.),
                    (11., 17.),
                    (5., 22.),
                    (5., 17.),
                    (2., 17.),
                    (2., 3.),
                ]);
                path(&[(6., 9.), (18., 9.)]);
                path(&[(6., 13.), (14., 13.)]);
            }
            Self::Globe => {
                circle(12., 12., 9.);
                path(&[(3., 12.), (21., 12.)]);
                let mut left_meridian = [(0.0_f32, 0.0_f32); 13];
                let mut right_meridian = [(0.0_f32, 0.0_f32); 13];
                for i in 0..13 {
                    let t = -std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * (i as f32 / 12.0);
                    let dx = 4.2 * t.cos();
                    let y = 12.0 + 9.0 * t.sin();
                    left_meridian[i] = (12.0 - dx, y);
                    right_meridian[i] = (12.0 + dx, y);
                }
                path(&left_meridian);
                path(&right_meridian);
            }
            Self::Channels => {
                path(&[(3., 4.), (21., 4.), (21., 20.), (3., 20.), (3., 4.)]);
                path(&[(9., 4.), (9., 20.)]);
                path(&[(12., 8.), (18., 8.)]);
                path(&[(12., 12.), (18., 12.)]);
                path(&[(12., 16.), (18., 16.)]);
            }
            Self::Settings => {
                path(&[
                    (10., 3.),
                    (14., 3.),
                    (15., 6.),
                    (19., 7.),
                    (21., 11.),
                    (19., 13.),
                    (19., 17.),
                    (15., 20.),
                    (12., 19.),
                    (9., 20.),
                    (5., 17.),
                    (5., 13.),
                    (3., 11.),
                    (5., 7.),
                    (9., 6.),
                    (10., 3.),
                ]);
                circle(12., 12., 3.);
            }
            Self::Microphone(muted) => {
                path(&[
                    (9., 5.),
                    (10., 3.),
                    (14., 3.),
                    (15., 5.),
                    (15., 11.),
                    (14., 13.),
                    (10., 13.),
                    (9., 11.),
                    (9., 5.),
                ]);
                path(&[
                    (6., 10.),
                    (6., 13.),
                    (8., 16.),
                    (12., 17.),
                    (16., 16.),
                    (18., 13.),
                    (18., 10.),
                ]);
                path(&[(12., 17.), (12., 21.)]);
                path(&[(9., 21.), (15., 21.)]);
                if *muted {
                    path(&[(3., 3.), (21., 21.)]);
                }
            }
            Self::Headphones(muted) => {
                path(&[
                    (4., 13.),
                    (4., 10.),
                    (5., 7.),
                    (8., 4.),
                    (12., 3.),
                    (16., 4.),
                    (19., 7.),
                    (20., 10.),
                    (20., 13.),
                ]);
                path(&[
                    (4., 13.),
                    (8., 13.),
                    (8., 21.),
                    (5., 20.),
                    (4., 18.),
                    (4., 13.),
                ]);
                path(&[
                    (20., 13.),
                    (16., 13.),
                    (16., 21.),
                    (19., 20.),
                    (20., 18.),
                    (20., 13.),
                ]);
                if *muted {
                    path(&[(3., 3.), (21., 21.)]);
                }
            }
            Self::Chevron => path(&[(6., 10.), (12., 16.), (18., 10.)]),
            Self::Screen(sharing) => {
                path(&[(3., 5.), (21., 5.), (21., 16.), (3., 16.), (3., 5.)]);
                path(&[(12., 16.), (12., 20.)]);
                path(&[(8., 20.), (16., 20.)]);
                if *sharing {
                    path(&[(12., 14.), (12., 8.)]);
                    path(&[(9., 10.5), (12., 7.5), (15., 10.5)]);
                }
            }
            Self::Leave => {
                path(&[(14., 3.), (5., 3.), (5., 21.), (14., 21.)]);
                path(&[(11., 12.), (21., 12.)]);
                path(&[(17., 8.), (21., 12.), (17., 16.)]);
            }
            Self::Expand(full) => {
                if *full {
                    path(&[(9., 4.), (9., 9.), (4., 9.)]);
                    path(&[(15., 4.), (15., 9.), (20., 9.)]);
                    path(&[(9., 20.), (9., 15.), (4., 15.)]);
                    path(&[(15., 20.), (15., 15.), (20., 15.)]);
                } else {
                    path(&[(4., 9.), (4., 4.), (9., 4.)]);
                    path(&[(20., 9.), (20., 4.), (15., 4.)]);
                    path(&[(4., 15.), (4., 20.), (9., 20.)]);
                    path(&[(20., 15.), (20., 20.), (15., 20.)]);
                }
            }
        }
    }
}
