//! Perfil do Lira. O catálogo é empacotado, as capas são opcionais.
use super::{
    avatar, edit, field,
    style::{self, Theme},
};
use crate::lira_social::Social;
use eframe::egui::{self, Color32, RichText, TextureHandle, Ui, vec2};
use lira_clean::{
    lira_compat::friends::{PublicProfile, STATUSES, profile_status},
    social::{Avatar, Profile},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::Cursor,
    sync::{LazyLock, mpsc},
    time::Duration,
};

#[derive(Deserialize)]
struct Game {
    id: String,
    name: String,
    category: String,
    genre: String,
    cover: String,
    accent: String,
}

#[derive(Deserialize)]
struct Style {
    id: String,
    name: String,
    start: String,
    end: String,
}

#[derive(Deserialize)]
struct Catalog {
    games: Vec<Game>,
    banners: Vec<Style>,
    plates: Vec<Style>,
    frames: Vec<Style>,
}

// IDs, categorias e provedores de src/data/profileCatalog.ts do Lira.
static CATALOG: LazyLock<Catalog> = LazyLock::new(|| {
    serde_json::from_str(include_str!("profile_catalog.json")).expect("catálogo do perfil")
});

fn icon(ctx: &egui::Context, id: &'static str) -> Option<TextureHandle> {
    let key = egui::Id::new(("profile-icon", id));
    if let Some(texture) = ctx.data(|data| data.get_temp::<TextureHandle>(key)) {
        return Some(texture);
    }
    let bytes: &[u8] = match id {
        "available" => include_bytes!("../../../assets/profile/terra.png"),
        "focusing" => include_bytes!("../../../assets/profile/lua_roxa.png"),
        "busy" => include_bytes!("../../../assets/profile/marte.png"),
        "away" => include_bytes!("../../../assets/profile/ausente.png"),
        "retro" => include_bytes!("../../../assets/profile/retro.png"),
        _ => return None,
    };
    let mut image = image::load_from_memory(bytes).ok()?;
    if id == "retro" {
        // Quadro frontal down_0 do personagem padrão do Lira.
        image = image.crop_imm(0, 0, 160, 208);
    } else {
        image = image.thumbnail(48, 48);
    }
    let pixels = egui::ColorImage::from_rgba_unmultiplied(
        [image.width() as usize, image.height() as usize],
        &image.to_rgba8(),
    );
    let texture = ctx.load_texture(id, pixels, egui::TextureOptions::LINEAR);
    ctx.data_mut(|data| data.insert_temp(key, texture.clone()));
    Some(texture)
}

fn color(hex: &str) -> Color32 {
    Color32::from_hex(hex).unwrap_or(Color32::GRAY)
}

fn preset<'a>(styles: &'a [Style], id: &str) -> &'a Style {
    styles.iter().find(|s| s.id == id).unwrap_or(&styles[0])
}

fn gradient(ui: &Ui, rect: egui::Rect, start: Color32, end: Color32) {
    let mut mesh = egui::Mesh::default();
    for (pos, tint) in [
        (rect.left_top(), start),
        (rect.right_top(), end),
        (rect.left_bottom(), start.gamma_multiply(0.72)),
        (rect.right_bottom(), end.gamma_multiply(0.72)),
    ] {
        mesh.colored_vertex(pos, tint);
    }
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(2, 1, 3);
    ui.painter().add(mesh);
}

fn date(ms: i64) -> Option<String> {
    let date = time::OffsetDateTime::from_unix_timestamp(ms / 1000).ok()?;
    let month = [
        "jan", "fev", "mar", "abr", "mai", "jun", "jul", "ago", "set", "out", "nov", "dez",
    ][date.month() as usize - 1];
    Some(format!("{} de {month}. de {}", date.day(), date.year()))
}

fn fetch_cover(agent: &ureq::Agent, game: &Game) -> Option<egui::ColorImage> {
    let data = agent
        .get(&game.cover)
        .call()
        .ok()?
        .body_mut()
        .with_config()
        .limit(2 * 1024 * 1024)
        .read_to_vec()
        .ok()?;
    let mut reader = image::ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(1600);
    limits.max_image_height = Some(2000);
    limits.max_alloc = Some(24 * 1024 * 1024);
    reader.limits(limits);
    let image =
        reader
            .decode()
            .ok()?
            .resize_to_fill(200, 268, image::imageops::FilterType::Triangle);
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [200, 268],
        &image.to_rgba8(),
    ))
}

#[derive(Default)]
pub(super) struct Covers {
    images: HashMap<&'static str, Option<TextureHandle>>,
    queue: Option<mpsc::Sender<&'static Game>>,
    results: Option<mpsc::Receiver<(&'static str, egui::ColorImage)>>,
}

impl Covers {
    fn request(&mut self, ctx: &egui::Context, game: &'static Game) {
        if self.images.contains_key(game.id.as_str()) || cfg!(test) {
            return;
        }
        self.images.insert(&game.id, None);
        if self.queue.is_none() {
            let (tx, rx) = mpsc::channel::<&'static Game>();
            let (done, results) = mpsc::channel();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let agent: ureq::Agent = ureq::Agent::config_builder()
                    .timeout_global(Some(Duration::from_secs(5)))
                    .max_redirects(0)
                    .build()
                    .into();
                while let Ok(game) = rx.recv() {
                    if let Some(image) = fetch_cover(&agent, game) {
                        if done.send((game.id.as_str(), image)).is_err() {
                            break;
                        }
                        ctx.request_repaint();
                    }
                }
            });
            self.queue = Some(tx);
            self.results = Some(results);
        }
        if let Some(tx) = &self.queue {
            let _ = tx.send(game);
        }
    }

    fn card(
        &mut self,
        ui: &mut Ui,
        game: &'static Game,
        width: f32,
        selected: bool,
        enabled: bool,
        accent: Color32,
    ) -> bool {
        let (rect, response) = ui.allocate_exact_size(
            vec2(width, width * 1.33),
            if enabled {
                egui::Sense::click()
            } else {
                egui::Sense::hover()
            },
        );
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::Button, enabled, selected, &game.name)
        });
        if ui.is_rect_visible(rect) {
            self.request(ui.ctx(), game);
            if let Some(results) = &self.results {
                while let Ok((id, image)) = results.try_recv() {
                    self.images.insert(
                        id,
                        Some(
                            ui.ctx()
                                .load_texture(id, image, egui::TextureOptions::LINEAR),
                        ),
                    );
                }
            }
            let painter = ui.painter_at(rect);
            if let Some(Some(texture)) = self.images.get(game.id.as_str()) {
                egui::Image::new(texture)
                    .corner_radius(8)
                    .paint_at(ui, rect);
            } else {
                let tint = color(&game.accent);
                painter.rect_filled(rect, 8, tint.gamma_multiply(0.22));
                let text = painter.layout(
                    game.name.clone(),
                    style::pixel((width * 0.16).clamp(12., 19.)),
                    Color32::WHITE,
                    width - 8.,
                );
                painter.galley(rect.center() - text.size() * 0.5, text, Color32::WHITE);
                painter.rect_filled(
                    egui::Rect::from_center_size(
                        rect.center_bottom() - vec2(0., 9.),
                        vec2(width * 0.35, 3.),
                    ),
                    2,
                    tint,
                );
            }
            if selected || response.hovered() {
                painter.rect_stroke(
                    rect,
                    8,
                    egui::Stroke::new(if selected { 3.0_f32 } else { 1.0_f32 }, accent),
                    egui::StrokeKind::Inside,
                );
            }
            if selected {
                let center = rect.right_top() + vec2(-13., 13.);
                painter.circle_filled(center, 9., accent);
                painter.text(
                    center,
                    egui::Align2::CENTER_CENTER,
                    "✓",
                    egui::FontId::proportional(13.),
                    Color32::BLACK,
                );
            }
        }
        let response = response.on_hover_text(format!("{} · {}", game.name, game.genre));
        enabled
            && response
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
    }
}

pub(super) struct Draft {
    pub target: String,
    pub info: PublicProfile,
    pub note: String,
    pub status: &'static str,
    pub changed_picture: bool,
    query: String,
    category: &'static str,
    page: usize,
    activity: bool,
    styling: bool,
}

impl Draft {
    pub fn new(social: &Social) -> Self {
        let payload = social.profile_payload();
        let mut info = PublicProfile::parse(&payload["profile"]).unwrap_or_default();
        for (id, styles) in [
            (&mut info.banner_preset, &CATALOG.banners),
            (&mut info.nameplate, &CATALOG.plates),
            (&mut info.avatar_frame, &CATALOG.frames),
        ] {
            *id = preset(styles, id).id.clone();
        }
        info.member_since.get_or_insert(social.member_since());
        Self {
            target: social.user_id().into(),
            note: social.note(social.user_id()),
            status: profile_status(payload).0,
            info,
            changed_picture: false,
            query: String::new(),
            category: "Todos",
            page: 1,
            activity: false,
            styling: false,
        }
    }

    pub fn payload(&self, current: &Value, profile: &Profile) -> Value {
        let mut payload = current.clone();
        let mut info = self.info.clone();
        info.bio = profile.card.bio.trim().replace("\r\n", "\n");
        info.handle = info.handle.trim().to_owned();
        info.pronouns = info.pronouns.trim().to_owned();
        let mut nested = payload["profile"].as_object().cloned().unwrap_or_default();
        if nested
            .get("bannerPreset")
            .and_then(Value::as_str)
            .unwrap_or("obsidian")
            != info.banner_preset
        {
            nested.remove("bannerColor");
            nested.remove("bannerImage");
        }
        nested.extend(json!(info).as_object().unwrap().clone());
        payload["profile"] = Value::Object(nested);
        if payload["status"] != self.status {
            payload["status"] = json!(self.status);
            payload["statusText"] = json!(profile_status(&payload).1);
            payload["statusEmoji"] = json!("");
        }
        if self.changed_picture || payload.get("profilePicture").is_none() {
            payload["profilePicture"] = json!(picture_url(profile.avatar.as_ref()));
        }
        payload
    }

    pub fn identity(
        &mut self,
        ui: &mut Ui,
        name: &str,
        image: Option<avatar::Image>,
        theme: &Theme,
    ) {
        let banner = preset(&CATALOG.banners, &self.info.banner_preset);
        let plate = preset(&CATALOG.plates, &self.info.nameplate);
        let frame = preset(&CATALOG.frames, &self.info.avatar_frame);
        let (rect, _) =
            ui.allocate_exact_size(vec2(ui.available_width(), 86.), egui::Sense::hover());
        gradient(
            ui,
            rect.shrink2(vec2(0., 12.)).translate(vec2(0., -12.)),
            color(&banner.start),
            color(&banner.end),
        );
        let avatar_rect = egui::Rect::from_min_size(rect.min + vec2(12., 19.), vec2(62., 62.));
        ui.painter()
            .rect_filled(avatar_rect.expand(4.), 10, style::CHAT);
        if frame.id != "none" {
            ui.painter().rect_stroke(
                avatar_rect.expand(3.),
                10,
                egui::Stroke::new(3.0_f32, color(&frame.start)),
                egui::StrokeKind::Inside,
            );
        }
        if image.is_none()
            && let Some(sprite) = icon(ui.ctx(), "retro")
        {
            egui::Image::new(&sprite).paint_at(ui, avatar_rect.shrink2(vec2(9., 2.)));
        } else {
            ui.scope_builder(egui::UiBuilder::new().max_rect(avatar_rect), |ui| {
                avatar::Image::show(ui, image, name, 62., theme);
            });
        }
        let badge =
            egui::Rect::from_center_size(avatar_rect.right_bottom() - vec2(1., 5.), vec2(17., 17.));
        ui.painter().circle_filled(badge.center(), 10., style::CHAT);
        if let Some(texture) = icon(ui.ctx(), self.status) {
            egui::Image::new(&texture).paint_at(ui, badge);
        } else {
            ui.painter()
                .circle_stroke(badge.center(), 6., egui::Stroke::new(1.5_f32, theme.muted));
        }
        let label = egui::Rect::from_min_max(
            rect.min + vec2(89., 23.),
            rect.right_bottom() - vec2(6., 25.),
        );
        if plate.id != "none" {
            gradient(ui, label, color(&plate.start), color(&plate.end));
        }
        let name = if name.trim().is_empty() {
            "Player"
        } else {
            name
        };
        ui.painter_at(label).text(
            label.left_center() + vec2(6., 0.),
            egui::Align2::LEFT_CENTER,
            name,
            style::pixel(22.),
            Color32::WHITE,
        );
        let handle = if self.info.handle.trim().is_empty() {
            name.to_lowercase()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(".")
        } else {
            self.info.handle.trim().into()
        };
        let prefix = if handle.starts_with(['@', '.']) {
            ""
        } else {
            "@"
        };
        ui.painter_at(rect).text(
            rect.left_bottom() + vec2(93., -5.),
            egui::Align2::LEFT_BOTTOM,
            format!("{prefix}{handle}"),
            egui::FontId::proportional(14.),
            theme.muted,
        );
    }

    pub fn fields(&mut self, ui: &mut Ui, profile: &mut Profile) {
        if self.styling {
            for (label, id, styles) in [
                ("Banner", &mut self.info.banner_preset, &CATALOG.banners),
                ("Placa de nome", &mut self.info.nameplate, &CATALOG.plates),
                ("Moldura", &mut self.info.avatar_frame, &CATALOG.frames),
            ] {
                egui::ComboBox::from_label(label)
                    .selected_text(&preset(styles, id).name)
                    .show_ui(ui, |ui| {
                        for item in styles {
                            ui.selectable_value(id, item.id.clone(), &item.name);
                        }
                    });
            }
            limited(ui, "Identificador", &mut self.info.handle, 28);
            limited(ui, "Pronomes", &mut self.info.pronouns, 28);
        }
        field(ui, "Nickname", &mut profile.card.name, false);
        ui.horizontal_wrapped(|ui| {
            for (id, label) in STATUSES {
                let button = if let Some(texture) = icon(ui.ctx(), id) {
                    egui::Button::image_and_text(
                        egui::Image::new((texture.id(), vec2(17., 17.))),
                        label,
                    )
                } else {
                    egui::Button::new(label)
                };
                if ui.add(button.selected(self.status == id)).clicked() {
                    self.status = id;
                }
            }
        });
        if self.status == "invisible" {
            ui.small("Offline para amigos. Sua sala fica oculta na lista de amizades.");
        }
        field(ui, "Descrição", &mut profile.card.bio, true);
        self.private_fields(ui);
    }

    pub fn private_fields(&mut self, ui: &mut Ui) {
        if let Some(since) = self.info.member_since.and_then(date) {
            ui.small(format!("Membro desde {since}"));
        }
        limited(ui, "Nota privada", &mut self.note, 500);
        ui.small("Só você vê esta nota neste dispositivo.");
    }

    pub fn style_button(&mut self, ui: &mut Ui) {
        if ui
            .add(egui::Button::new("Editar estilo").selected(self.styling))
            .clicked()
        {
            self.styling = !self.styling;
        }
    }

    pub fn mural(
        &mut self,
        ui: &mut Ui,
        covers: &mut Covers,
        theme: &Theme,
        activity: &[String],
        own: bool,
    ) {
        ui.horizontal(|ui| {
            if ui
                .add(egui::Button::new("Mural").selected(!self.activity))
                .clicked()
            {
                self.activity = false;
            }
            if ui
                .add(egui::Button::new("Atividade").selected(self.activity))
                .clicked()
            {
                self.activity = true;
            }
        });
        ui.separator();
        if self.activity {
            ui.heading("Atividade atual");
            for item in activity {
                ui.label(item);
            }
            return;
        }
        ui.horizontal(|ui| {
            ui.strong(if own {
                "Jogos que eu jogo"
            } else {
                "Jogos no mural"
            });
            ui.label(RichText::new(format!("{}/16", self.info.games.len())).color(theme.muted));
        });
        if own {
            ui.small("Clique em um jogo para adicionar ou remover.");
            if edit(ui, "Buscar jogo", &mut self.query, false, |editor| {
                editor
                    .hint_text("Buscar jogo ou gênero")
                    .desired_width(f32::INFINITY)
                    .char_limit(64)
            })
            .changed()
            {
                self.page = 1;
            }
            ui.horizontal_wrapped(|ui| {
                for category in [
                    "Todos",
                    "Competitivo",
                    "RPG & Aventura",
                    "Sandbox & Cozy",
                    "Coop & Terror",
                    "Esportes",
                    "No mural",
                ] {
                    if ui
                        .add(
                            egui::Button::new(RichText::new(category).small())
                                .selected(self.category == category),
                        )
                        .clicked()
                    {
                        self.category = category;
                        self.page = 1;
                    }
                }
            });
        }
        let query = self.query.trim().to_lowercase();
        let games: Vec<_> = CATALOG
            .games
            .iter()
            .filter(|game| {
                if !own {
                    return self.info.games.contains(&game.id);
                }
                (self.category == "Todos"
                    || self.category == game.category
                    || self.category == "No mural" && self.info.games.contains(&game.id))
                    && (game.name.to_lowercase().contains(&query)
                        || game.genre.to_lowercase().contains(&query)
                        || game.id.contains(&query))
            })
            .collect();
        if games.is_empty() {
            ui.label(if own && self.category != "No mural" {
                "Nenhum jogo encontrado."
            } else {
                "Nenhum jogo no mural."
            });
            return;
        }
        if own && self.info.games.len() >= 16 {
            ui.colored_label(
                theme.accent,
                "Mural cheio. Remova um jogo para escolher outro.",
            );
        }
        let count = if own {
            (self.page * 10).min(games.len())
        } else {
            games.len()
        };
        let cols = ((ui.available_width() / 84.) as usize).clamp(2, 5);
        let width = ((ui.available_width() - 6. * (cols - 1) as f32) / cols as f32)
            .floor()
            .min(124.);
        for row in games[..count].chunks(cols) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.;
                for game in row {
                    let selected = self.info.games.contains(&game.id);
                    let enabled = own && (selected || self.info.games.len() < 16);
                    if covers.card(ui, game, width, own && selected, enabled, theme.accent) {
                        if selected {
                            self.info.games.retain(|id| id != &game.id);
                        } else {
                            self.info.games.push(game.id.clone());
                        }
                    }
                }
            });
        }
        if own {
            ui.vertical_centered(|ui| {
                ui.small(format!("Mostrando {count} de {} jogos", games.len()));
                if count < games.len() && ui.button("Carregar mais jogos").clicked() {
                    self.page += 1;
                }
            });
        }
    }
}

fn limited(ui: &mut Ui, label: &str, text: &mut String, limit: usize) {
    ui.label(label);
    edit(ui, label, text, false, |editor| {
        editor.desired_width(f32::INFINITY).char_limit(limit)
    });
}

fn picture_url(avatar: Option<&Avatar>) -> String {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let Some(bytes) = avatar.and_then(Avatar::bytes) else {
        return String::new();
    };
    let format = if bytes.starts_with(b"GIF") {
        "gif"
    } else {
        "png"
    };
    format!("data:image/{format};base64,{}", STANDARD.encode(bytes))
}

pub fn restore(profile: &mut Profile, payload: &Value) {
    if let Some(info) = PublicProfile::parse(&payload["profile"]) {
        profile.card.bio = info.bio;
    }
    if let Some(url) = payload["profilePicture"].as_str() {
        if url.is_empty() {
            profile.avatar = None;
        } else if let Some(image) = avatar::from_data_url(url) {
            profile.avatar = Some(image);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lira_clean::lira_compat::friends::Presence;

    #[test]
    fn profile_from_lira_caps_games_and_keeps_account_extensions_private() {
        let mut games = vec!["valorant".to_string(), "valorant".to_string()];
        games.extend(CATALOG.games.iter().map(|game| game.id.clone()));
        assert_eq!(CATALOG.games.len(), 64);
        let account = json!({
            "status":"busy", "profilePicture":"data:image/png;base64,AA==",
            "profile":{"bio":"Perfil vindo do Lira", "memberSince":1700000000000_i64,
                "handle":"mika", "games":games,"custom":"privado"},
            "unknown":"privado"
        });
        let mut profile: Profile =
            serde_json::from_value(json!({"name":"Mika","bio":"antiga"})).unwrap();
        restore(&mut profile, &account);
        assert_eq!(profile.card.bio, "Perfil vindo do Lira");
        assert!(profile.avatar.is_none());
        let mut presence = Presence::local("mika", "Mika", None, 1);
        presence.apply_profile(&account);
        let packet = presence.to_value();
        assert!(!packet.to_string().contains("privado"));
        let peer = Presence::parse(&packet, "mika", 2).unwrap();
        assert_eq!(peer.status_text.as_deref(), Some("Ocupado"));
        let public = peer.profile.unwrap();
        assert_eq!(public.games.len(), 16);
        assert_eq!(public.games.iter().filter(|g| *g == "valorant").count(), 1);
        assert_eq!(public.handle, "mika");
        assert_eq!(public.member_since, Some(1700000000000));
    }
}
