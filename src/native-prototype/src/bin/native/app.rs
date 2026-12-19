use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering::Relaxed},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use eframe::egui::{
    self, Color32, RichText, StrokeKind, TextureHandle, TextureOptions, WidgetInfo, WidgetType,
};
use lira_clean::lira_compat::transport::VoicePcmSource;
use lira_clean::media::video::AvcPicture;
use lira_clean::{
    call::{self, Action as CallAction},
    room::{Command, Conversation, Snapshot},
    social::{self, Relationship},
    wire,
};
use lira_native_prototype::{FIXTURE_TITLE, audio, avc, link::Kind, video};
#[cfg(windows)]
use windows_capture::{monitor::Monitor, window::Window};

use crate::{
    Core, context, files, id, lira_room,
    lira_social::{self, Screen as LiraScreen},
    media::Media,
    reports, room_error, updates, window,
};

#[path = "avatar.rs"]
mod avatar;
#[path = "profile.rs"]
mod profile;
#[path = "style.rs"]
pub(crate) mod style;

use style::{Icon, THEMES, Theme};

pub use style::configure as configure_ui;

const RAIL_WIDTH: f32 = 66.0;
const CHANNELS_WIDTH: f32 = 208.0;
const CHANNELS_MIN_WIDTH: f32 = 180.0;
const CHANNELS_MAX_WIDTH: f32 = 360.0;
const CHAT_MIN_WIDTH: f32 = 280.0;
const COMPACT_BREAKPOINT: f32 = 600.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MainLayout {
    Compact,
    Wide,
}

fn main_layout(width: f32) -> MainLayout {
    if width < COMPACT_BREAKPOINT {
        MainLayout::Compact
    } else {
        MainLayout::Wide
    }
}

fn navigation_width_bounds(viewport_width: f32) -> (f32, f32) {
    let min = RAIL_WIDTH + CHANNELS_MIN_WIDTH;
    let max = (viewport_width - CHAT_MIN_WIDTH)
        .clamp(RAIL_WIDTH + CHANNELS_WIDTH, RAIL_WIDTH + CHANNELS_MAX_WIDTH);
    (min, max)
}

enum Dialog {
    Group {
        name: String,
        code: String,
        joining: bool,
    },
    Channel(String),
    LeaveGroup {
        code: String,
        name: String,
    },
    Profile {
        profile: social::Profile,
        /// 0 = perfil, 1 = voz e áudio, 2 = conta do Lira.
        tab: u8,
    },
}

/// Tile de participante no palco da sala do Lira normal.
struct CompatTile {
    name: String,
    is_host: bool,
    sharing: bool,
    watching: bool,
    speaking: bool,
    /// Só o próprio microfone é conhecido; `None` para os demais.
    mic_on: Option<bool>,
    is_self: bool,
    place: Option<&'static str>,
    roster_entry: Option<lira_room::RosterEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CompatParticipantAction {
    Teleport(String),
    AddFriend { game_id: String, name: String },
    CopyFriendCode(String),
    SetVolume { peer_id: String, percent: u16 },
    WatchLive(String),
    StopWatchingLive,
}

/// Retângulo centrado em `area` com a proporção de `image` preservada
/// (a prévia da tela nunca distorce).
fn fit_rect(area: egui::Rect, image: egui::Vec2) -> egui::Rect {
    if image.x <= 0.0 || image.y <= 0.0 || area.width() <= 0.0 || area.height() <= 0.0 {
        return area;
    }
    let scale = (area.width() / image.x).min(area.height() / image.y);
    egui::Rect::from_center_size(area.center(), image * scale)
}

#[derive(Default)]
struct LivePreview {
    frame: Arc<Mutex<Option<egui::ColorImage>>>,
    texture: Option<TextureHandle>,
    expanded: bool,
}

impl LivePreview {
    fn show(&mut self, ui: &mut egui::Ui, size: egui::Vec2, theme: &Theme, mic_on: bool) {
        let frame = self.frame.try_lock().ok().and_then(|mut slot| slot.take());
        if let Some(frame) = frame {
            if let Some(texture) = &mut self.texture {
                texture.set(frame, TextureOptions::LINEAR);
            } else {
                self.texture = Some(ui.ctx().load_texture(
                    "local-live",
                    frame,
                    TextureOptions::LINEAR,
                ));
            }
        }
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
        let hovered = response.hovered() || response.has_focus();
        ui.painter().rect_filled(rect, 10.0, style::RAIL);
        if let Some(texture) = &self.texture {
            egui::Image::new(texture)
                .corner_radius(8)
                .paint_at(ui, fit_rect(rect.shrink(2.0), texture.size_vec2()));
        } else {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "Aguardando imagem.",
                egui::FontId::proportional(12.0),
                theme.muted,
            );
        }
        let border = if hovered { theme.accent } else { theme.rule };
        ui.painter().rect_stroke(
            rect,
            10.0,
            egui::Stroke::new(1.0_f32, border),
            StrokeKind::Inside,
        );
        let inner = rect.shrink(6.0);
        let mut overlay = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(inner)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        let badge = egui::Frame::new()
            .fill(Color32::from_black_alpha(205))
            .corner_radius(6)
            .inner_margin(egui::Margin::symmetric(6, 3));
        badge.show(&mut overlay, |ui| {
            ui.small(RichText::new("AO VIVO · tela").color(style::ERROR).strong());
        });
        let mic = egui::Rect::from_min_size(
            egui::pos2(inner.left(), inner.bottom() - 22.0),
            egui::Vec2::splat(22.0),
        );
        let mut identity = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(egui::Rect::from_min_max(mic.min, inner.max))
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        badge.show(&mut identity, |ui| {
            ui.add_space(16.0);
            ui.small(RichText::new("Você").color(Color32::WHITE));
        });
        Icon::Microphone(!mic_on).paint(
            ui,
            mic.shrink(3.0),
            if mic_on { style::ONLINE } else { style::ERROR },
        );
        let Some(texture) = &self.texture else { return };
        let expand = egui::Rect::from_min_size(
            egui::pos2(inner.right() - 24.0, inner.top()),
            egui::Vec2::splat(24.0),
        );
        ui.painter().rect_filled(expand, 6.0, badge.fill);
        Icon::Expand(false).paint(ui, expand.shrink(3.0), Color32::WHITE);
        let label = "Ampliar prévia da sua transmissão";
        response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, label));
        if response
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(label)
            .clicked()
        {
            self.expanded = true;
        }
        if self.expanded {
            let modal =
                egui::Modal::new(egui::Id::new("local-live-preview")).show(ui.ctx(), |ui| {
                    let bounds = ui.ctx().content_rect().size() * 0.8;
                    let size = fit_rect(
                        egui::Rect::from_min_size(egui::Pos2::ZERO, bounds),
                        texture.size_vec2(),
                    )
                    .size();
                    ui.set_width(size.x.max(240.0));
                    ui.horizontal(|ui| {
                        ui.strong("Sua transmissão");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if Icon::Expand(true)
                                .button(ui, "Fechar prévia", 30.0, false, theme)
                                .clicked()
                            {
                                ui.close();
                            }
                        });
                    });
                    ui.vertical_centered(|ui| {
                        let [width, height] = texture.size();
                        ui.add(egui::Image::new(texture).fit_to_exact_size(size).alt_text(
                            format!("Prévia local da transmissão · {width} × {height} px"),
                        ));
                    });
                });
            if modal.should_close() {
                self.expanded = false;
            }
        }
    }
}

#[derive(Clone, Copy)]
enum ShareSource {
    #[cfg(windows)]
    Window(Window),
    #[cfg(windows)]
    Display(Monitor),
    /// Fora do Windows não há captura de tela/janela (ver video_stub.rs);
    /// a variante existe para o tipo ser o mesmo nos dois sistemas.
    #[cfg(not(windows))]
    #[allow(dead_code)]
    Unavailable,
}

impl ShareSource {
    fn is_window(self) -> bool {
        #[cfg(windows)]
        {
            matches!(self, Self::Window(_))
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    fn video(
        self,
        outgoing: lira_native_prototype::link::Outgoing,
        hardware: Option<video::VideoOptions>,
    ) -> Result<video::Session, String> {
        match self {
            #[cfg(windows)]
            Self::Window(window) => video::start_with_codecs(window, outgoing, hardware),
            #[cfg(windows)]
            Self::Display(display) => video::start_with_codecs(display, outgoing, hardware),
            #[cfg(not(windows))]
            Self::Unavailable => video::start_with_codecs((), outgoing, hardware),
        }
    }

    fn audio(self) -> Result<audio::Source, String> {
        match self {
            #[cfg(windows)]
            Self::Window(window) => window
                .process_id()
                .map(audio::Source::Window)
                .map_err(|error| error.to_string()),
            #[cfg(windows)]
            Self::Display(_) => Ok(audio::Source::System),
            #[cfg(not(windows))]
            Self::Unavailable => {
                Err("Compartilhamento de tela indisponível nesta plataforma.".into())
            }
        }
    }

    fn thumbnail(
        self,
        timeout: Duration,
        cancelled: &AtomicBool,
    ) -> Result<egui::ColorImage, String> {
        match self {
            #[cfg(windows)]
            Self::Window(window) => video::capture_thumbnail(window, timeout, cancelled),
            #[cfg(windows)]
            Self::Display(display) => video::capture_thumbnail(display, timeout, cancelled),
            #[cfg(not(windows))]
            Self::Unavailable => video::capture_thumbnail((), timeout, cancelled),
        }
    }
}

#[derive(Default)]
enum SourcePreview {
    #[default]
    Pending,
    Ready(TextureHandle),
    Unavailable,
}

struct PreviewJob {
    cancelled: Arc<AtomicBool>,
    active_windows: Arc<AtomicBool>,
    results: Receiver<(usize, Option<egui::ColorImage>)>,
}

impl Drop for PreviewJob {
    fn drop(&mut self) {
        self.cancelled.store(true, Relaxed);
    }
}

struct Recording {
    _job: audio::Job,
    mic_settings: Arc<audio::MicSettings>,
    result: Receiver<Result<(), String>>,
    active: bool,
}

impl Recording {
    fn new(
        source: audio::Source,
        media: &Media,
        profile: social::Audio,
        level: Arc<AtomicU32>,
    ) -> Self {
        Self::with_outgoing(source, media.outgoing(), profile, level)
    }

    fn with_outgoing(
        source: audio::Source,
        outgoing: lira_native_prototype::link::Outgoing,
        profile: social::Audio,
        level: Arc<AtomicU32>,
    ) -> Self {
        let (result, rx) = mpsc::channel();
        let mic = audio::Microphone::new(&profile, level);
        Self {
            mic_settings: Arc::clone(&mic.settings),
            _job: audio::capture_with(source, outgoing, result, profile, mic),
            result: rx,
            active: false,
        }
    }

    fn check(&mut self) -> Result<(), String> {
        while let Ok(result) = self.result.try_recv() {
            result?;
            self.active = true;
        }
        Ok(())
    }
}

pub struct App {
    core: Core,
    media: Media,
    snapshot: Snapshot,
    social: Option<social::View>,
    first_name: String,
    group: String,
    channel: String,
    friends: bool,
    friend: Option<String>,
    message: String,
    drafts: BTreeMap<String, String>,
    show_people: bool,
    dialog: Option<Dialog>,
    inputs: audio::Devices,
    outputs: audio::Devices,
    notice: String,
    next_refresh: Instant,
    actions: Receiver<Result<(), String>>,
    action_results: Sender<Result<(), String>>,
    call: Option<String>,
    quiet: bool,
    fixture: bool,
    microphone: Option<Recording>,
    shared_audio: Option<Recording>,
    level: Arc<AtomicU32>,
    screen: Option<video::Session>,
    live_preview: LivePreview,
    hardware_video: Arc<AtomicU8>,
    playback: Option<(audio::Job, Receiver<String>)>,
    output_muted: Arc<AtomicBool>,
    sources: Vec<(ShareSource, String)>,
    source_previews: Vec<SourcePreview>,
    preview_job: Option<PreviewJob>,
    selected_source: Option<usize>,
    preview: Option<(video::Session, Receiver<Vec<u8>>)>,
    preview_image: Option<TextureHandle>,
    share_windows: bool,
    show_share: bool,
    share_sound: bool,
    pictures: BTreeMap<String, (TextureHandle, u8)>,
    decoders: BTreeMap<String, avc::Decoder>,
    picture_info: Option<String>,
    fullscreen_peer: Option<String>,
    fullscreen_active: bool,
    own_avatar: avatar::Preview,
    friend_avatar: avatar::Preview,
    draft_avatar: avatar::Preview,
    profile_editor: Option<profile::Draft>,
    covers: profile::Covers,
    viewing_friend: bool,
    p2p: bool,
    theme: usize,
    window: window::Layout,
    tray: Option<crate::tray::Tray>,
    tray_attempted: bool,
    files: files::Files,
    file_job: Option<(Receiver<Result<(), String>>, &'static str)>,
    file_status: &'static str,
    reports: Arc<reports::Reports>,
    report_panel: reports::Panel,
    last_notice: String,
    last_diagnostic_state: String,
    updater: updates::Updater,
    network: crate::network::Panel,
    /// Sala do Lira normal (compat, sem mapa 2D) dentro da mesma UI.
    compat: lira_room::Session,
    show_compat: bool,
    /// Layout compacto (janela estreita) e canais recolhidos nele.
    compact_layout: bool,
    compact_channels_open: bool,
    /// Chat da sala do Lira aberto por padrão: ao entrar na sala o usuário
    /// cai no chat de texto; o palco de chamada só aparece quando há alguém
    /// na mesma chamada (ou tela compartilhada).
    compat_chat_open: bool,
    /// Prévia da tela compartilhada da sala do Lira em tela cheia.
    compat_fullscreen: bool,
    /// Último volume não-zero da live (para restaurar ao desmutar).
    compat_live_prev_volume: u16,
    compat_channel: String,
    compat_last_zone: Option<String>,
    compat_message: String,
    compat_image_textures: BTreeMap<String, Option<TextureHandle>>,
    compat_texture: Option<TextureHandle>,
    compat_texture_peer: Option<String>,
    compat_decoder: Option<avc::Decoder>,
    compat_awaiting_keyframe: bool,
    compat_display_sample: Option<(Instant, u32)>,
    compat_display_fps: u32,
    compat_mic: Option<Recording>,
    compat_playback: Option<(audio::Job, Receiver<String>)>,
    /// O seletor de fontes está aberto para a sala do Lira (e não para
    /// a chamada do grupo) / a tela está sendo enviada para ela.
    compat_picker: bool,
    compat_sharing: bool,
    compat_video_mode: Arc<AtomicU8>,
    fixture_invite: Option<(String, Option<String>)>,
    fixture_join_attempted: bool,
    /// Salas/amigos/conta do Lira normal (Hub, presença/DM, Supabase).
    social_lira: lira_social::Social,
    lira_screen: Option<LiraScreen>,
    fixture_open_account: bool,
    fixture_chat_sent: bool,
    last_compat_error: String,
}

impl App {
    pub fn new(
        core: Core,
        media: Media,
        snapshot: Snapshot,
        quiet: bool,
        fixture: bool,
        window: window::Layout,
        files: files::Files,
        compat: lira_room::Session,
        fixture_invite: Option<(String, Option<String>)>,
        mut social_lira: lira_social::Social,
        lira_screen: Option<LiraScreen>,
        fixture_open_account: bool,
    ) -> Self {
        social_lira.set_screen(lira_screen, core.runtime.handle());
        let (action_results, actions) = mpsc::channel();
        let reports = core.reports.clone();
        let updater = updates::Updater::new(core.update_config.clone());
        Self {
            group: snapshot.room.clone(),
            channel: snapshot.channel.clone(),
            core,
            media,
            snapshot,
            social: None,
            first_name: String::new(),
            friends: false,
            friend: None,
            message: String::new(),
            drafts: BTreeMap::new(),
            show_people: false,
            dialog: None,
            inputs: Vec::new(),
            outputs: Vec::new(),
            notice: String::new(),
            next_refresh: Instant::now(),
            actions,
            action_results,
            call: None,
            quiet,
            fixture,
            microphone: None,
            shared_audio: None,
            level: Arc::new(AtomicU32::new(0)),
            screen: None,
            live_preview: LivePreview::default(),
            hardware_video: Arc::new(AtomicU8::new(video::JPEG)),
            playback: None,
            output_muted: Arc::new(AtomicBool::new(false)),
            sources: Vec::new(),
            source_previews: Vec::new(),
            preview_job: None,
            selected_source: None,
            preview: None,
            preview_image: None,
            share_windows: false,
            show_share: false,
            share_sound: false,
            pictures: Default::default(),
            decoders: Default::default(),
            picture_info: None,
            fullscreen_peer: None,
            fullscreen_active: false,
            own_avatar: Default::default(),
            friend_avatar: Default::default(),
            draft_avatar: Default::default(),
            profile_editor: None,
            covers: Default::default(),
            viewing_friend: false,
            p2p: false,
            theme: 0,
            window,
            tray: None,
            tray_attempted: false,
            files,
            file_job: None,
            file_status: "",
            reports,
            report_panel: Default::default(),
            last_notice: String::new(),
            last_diagnostic_state: String::new(),
            updater,
            network: Default::default(),
            compat,
            show_compat: false,
            compact_layout: false,
            compact_channels_open: false,
            compat_chat_open: true,
            compat_fullscreen: false,
            compat_live_prev_volume: 100,
            compat_channel: String::new(),
            compat_last_zone: None,
            compat_message: String::new(),
            compat_image_textures: BTreeMap::new(),
            compat_texture: None,
            compat_texture_peer: None,
            compat_decoder: None,
            compat_awaiting_keyframe: false,
            compat_display_sample: None,
            compat_display_fps: 0,
            compat_mic: None,
            compat_playback: None,
            compat_picker: false,
            compat_sharing: false,
            compat_video_mode: Arc::new(AtomicU8::new(video::AVC_INTERFRAME)),
            fixture_invite,
            fixture_join_attempted: false,
            social_lira,
            lira_screen,
            fixture_open_account,
            fixture_chat_sent: false,
            last_compat_error: String::new(),
        }
    }

    fn profile_audio(&self) -> social::Audio {
        self.social
            .as_ref()
            .map(|view| view.profile.audio.clone())
            .unwrap_or_default()
    }

    fn choose_first_name(&mut self, ui: &mut egui::Ui) {
        ui.heading("Como você quer ser chamado?");
        ui.label("Escolha o nome que as pessoas verão nas salas e chamadas.");
        ui.label("Seu nome");
        let edit = edit(ui, "Seu nome", &mut self.first_name, false, |editor| {
            editor.char_limit(24)
        });
        let valid = wire::nickname(&self.first_name).is_ok();
        let save = ui
            .add_enabled(valid, egui::Button::new("Continuar"))
            .clicked()
            || (valid
                && edit.lost_focus()
                && ui.input(|input| input.key_pressed(egui::Key::Enter)));
        if save && let Some(view) = &self.social {
            let mut profile = view.profile.clone();
            profile.card.name = self.first_name.clone();
            profile.name_selected = true;
            let result = self
                .core
                .action(|reply| Command::SaveProfile(profile.clone(), reply));
            if self.report(result) {
                if let Some(view) = &mut self.social {
                    view.profile = profile;
                }
                self.next_refresh = Instant::now();
            }
        }
        if !self.notice.is_empty() {
            ui.label(&self.notice);
        }
    }

    fn diagnostic_state(&self) -> String {
        let audio = self.profile_audio();
        format!(
            "p2p={}; known_groups={}; participants={}; call_participants={}; private_conversation={}; call_active={}; microphone_active={}; screen_active={}; screen_audio_active={}; playback_active={}; download_or_upload_active={}; live_forwarding={}; muted_test={}; rnnoise={}; echo={}; output_volume={}; microphone_gain={}",
            self.snapshot.internet_status.unwrap_or("indisponível"),
            self.snapshot.groups.len(),
            self.snapshot.members.len(),
            self.snapshot.call_members.len(),
            self.friends,
            self.call.is_some(),
            self.microphone.as_ref().is_some_and(|mic| mic.active),
            self.screen.is_some(),
            self.shared_audio.as_ref().is_some_and(|audio| audio.active),
            self.playback.is_some(),
            self.file_job.is_some(),
            self.media.forwarding(),
            self.quiet,
            audio.noise,
            audio.echo,
            audio.volume,
            audio.microphone
        ) + &format!("; lira_room={}", self.compat.active())
    }

    fn record_diagnostics(&mut self) {
        if self.notice != self.last_notice {
            if !self.notice.is_empty() {
                self.reports
                    .record("ERROR", "application-error", &self.notice);
            }
            self.last_notice = self.notice.clone();
        }
        let state = self.diagnostic_state();
        if state != self.last_diagnostic_state {
            self.reports
                .record("INFO", "connection-media-state", &state);
            self.last_diagnostic_state = state;
        }
    }

    fn report(&mut self, result: Result<(), String>) -> bool {
        match result {
            Ok(()) => {
                self.notice.clear();
                true
            }
            Err(error) => {
                self.notice = error;
                false
            }
        }
    }

    fn conversation(&self) -> Conversation {
        Conversation {
            group: Some(self.group.clone()),
            channel: Some(self.channel.clone()),
        }
    }

    fn group_or_dm(&self) -> String {
        self.friend
            .as_ref()
            .map(|peer| format!("dm/{peer}"))
            .unwrap_or_else(|| self.group.clone())
    }

    fn refresh(&mut self) {
        if Instant::now() < self.next_refresh {
            return;
        }
        self.next_refresh = Instant::now() + Duration::from_millis(350);
        if let Ok(snapshot) = self
            .core
            .ask(|reply| Command::Snapshot(self.conversation(), reply))
        {
            self.snapshot = snapshot;
        }
        if let Ok(social) = self
            .core
            .ask(|reply| Command::SocialView(self.friend.clone(), reply))
        {
            self.social = Some(social);
        }
        if let Some(session) = self.call.clone() {
            let request = CallAction::Sync {
                sharing: self.screen.is_some(),
                screen_audio: self.shared_audio.as_ref().is_some_and(|audio| audio.active),
                after: 0,
            };
            match self.call_action(session.clone(), request) {
                Ok(view) => {
                    let _ = self.sync_media(&session, view.peers);
                }
                Err(error) => {
                    self.leave();
                    self.notice = error;
                }
            }
        }
    }

    fn call_action(&self, session: String, action: CallAction) -> Result<call::View, String> {
        let request = call::Request {
            group: self.group_or_dm(),
            session,
            action,
            channel: (!self.friends).then(|| self.channel.clone()),
        };
        self.core
            .ask(|reply| Command::Call(request, reply))?
            .map_err(room_error)
    }

    fn join(&mut self) {
        let result = id().and_then(|session| {
            let h264 = avc::available();
            let view = self.call_action(
                session.clone(),
                CallAction::JoinNative {
                    h264,
                    interframe: h264,
                    svc: avc::svc_available(),
                },
            )?;
            self.sync_media(&session, view.peers)?;
            self.call = Some(session);
            self.start_playback(true);
            Ok(())
        });
        self.report(result);
    }

    fn sync_media(&self, session: &str, peers: Vec<call::Participant>) -> Result<(), String> {
        if let Ok(forwarders) = self.core.forwarders.lock() {
            self.media.set_public_forwarders(forwarders.clone());
        }
        let invite = if self.friends {
            None
        } else {
            self.core
                .ask(|reply| Command::GroupInvite(self.group.clone(), reply))?
        };
        let mode = if call::all_viewers_support_svc(&peers)
            && avc::svc_available()
            && invite.is_some()
            && (!self.fixture || std::env::var_os("LIRA_TEST_SVC").is_some())
        {
            video::VP9_SVC
        } else if !call::all_viewers_support_h264(&peers)
            || (self.fixture && std::env::var_os("LIRA_TEST_H264").is_none())
        {
            video::JPEG
        } else if invite.is_some() && call::all_viewers_support_interframe(&peers) {
            video::AVC_INTERFRAME
        } else {
            video::AVC_INTRA
        };
        self.hardware_video.store(mode, Relaxed);
        self.media
            .sync(session, peers, invite)
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    fn leave(&mut self) {
        if !self.compat_sharing {
            self.stop_share();
        }
        self.stop_mic();
        self.playback = None;
        self.media.clear();
        self.pictures.clear();
        self.decoders.clear();
        self.picture_info = None;
        self.fullscreen_peer = None;
        self.show_share = false;
        self.clear_all_previews();
        if let Some(session) = self.call.take() {
            let _ = self.call_action(session, CallAction::Leave);
        }
    }

    fn stop_mic(&mut self) {
        self.microphone = None;
        self.level.store(0, Relaxed);
        let _ = self.media.outgoing().control(Kind::MuteMic);
    }

    fn start_mic(&mut self) {
        let _ = self.media.outgoing().control(Kind::OpenMic);
        self.microphone = Some(Recording::new(
            if self.fixture {
                audio::Source::FixtureMicrophone
            } else {
                audio::Source::Microphone
            },
            &self.media,
            self.profile_audio(),
            Arc::clone(&self.level),
        ));
    }

    fn start_playback(&mut self, play_join_sound: bool) {
        if self.quiet {
            return;
        }
        self.playback = None;
        let preferences = self.profile_audio();
        let mixer = self.media.mixer(
            play_join_sound && preferences.sounds,
            Arc::clone(&self.output_muted),
        );
        let (status, errors) = mpsc::channel();
        let job = audio::play_mixed(preferences, Arc::clone(&self.level), status, mixer);
        self.playback = Some((job, errors));
    }

    fn sources(&mut self) {
        self.clear_all_previews();
        self.sources.clear();
        #[cfg(windows)]
        {
            if let Ok(displays) = Monitor::enumerate() {
                self.sources
                    .extend(displays.into_iter().enumerate().map(|(i, display)| {
                        (ShareSource::Display(display), format!("Tela {}", i + 1))
                    }));
            }
            match Window::enumerate() {
                Ok(windows) => {
                    self.sources
                        .extend(windows.into_iter().filter_map(|window| {
                            let title = window.title().ok()?;
                            (!title.is_empty() && !title.starts_with("Lira Clean Nativo — "))
                                .then_some((ShareSource::Window(window), title))
                        }));
                    if self.fixture {
                        self.sources
                            .sort_by_key(|(_, title)| title != FIXTURE_TITLE);
                    }
                }
                Err(error) => self.notice = error.to_string(),
            }
        }
        self.start_source_previews();
    }

    fn start_source_previews(&mut self) {
        self.source_previews = std::iter::repeat_with(SourcePreview::default)
            .take(self.sources.len())
            .collect();
        if self.sources.is_empty() {
            return;
        }
        let queue: VecDeque<_> = self
            .sources
            .iter()
            .enumerate()
            .map(|(index, (source, _))| (index, *source, source.is_window()))
            .collect();
        let queue = Arc::new(Mutex::new(queue));
        let cancelled = Arc::new(AtomicBool::new(false));
        let active_windows = Arc::new(AtomicBool::new(self.share_windows));
        let (sender, results) = mpsc::channel();
        let workers = self.sources.len().min(2);
        for _ in 0..workers {
            let queue = Arc::clone(&queue);
            let cancelled = Arc::clone(&cancelled);
            let active_windows = Arc::clone(&active_windows);
            let sender = sender.clone();
            thread::spawn(move || {
                while !cancelled.load(Relaxed) {
                    let next = {
                        let Ok(mut pending) = queue.lock() else {
                            break;
                        };
                        let prefer_windows = active_windows.load(Relaxed);
                        let position = pending
                            .iter()
                            .position(|(_, _, is_window)| *is_window == prefer_windows)
                            .unwrap_or(0);
                        pending.remove(position)
                    };
                    let Some((index, source, _)) = next else {
                        break;
                    };
                    let image = source
                        .thumbnail(Duration::from_millis(400), &cancelled)
                        .ok();
                    if cancelled.load(Relaxed) || sender.send((index, image)).is_err() {
                        break;
                    }
                }
            });
        }
        self.preview_job = Some(PreviewJob {
            cancelled,
            active_windows,
            results,
        });
    }

    fn clear_preview(&mut self) {
        if let Some((capture, _)) = self.preview.take() {
            let _ = capture.stop();
        }
        self.preview_image = None;
        self.selected_source = None;
    }

    fn clear_all_previews(&mut self) {
        self.clear_preview();
        self.preview_job = None;
        self.source_previews.clear();
    }

    fn select_source(&mut self, index: usize) {
        self.clear_preview();
        self.notice.clear();
        let source = self.sources[index].0;
        let (send, frames) = mpsc::sync_channel(1);
        let local = lira_native_prototype::link::Outgoing::new(move |kind, bytes, _| {
            if matches!(kind, Kind::Picture) {
                let _ = send.try_send(bytes);
            }
            Ok(())
        });
        match source.video(local, None) {
            Ok(capture) => {
                self.preview = Some((capture, frames));
                self.selected_source = Some(index);
            }
            Err(error) => self.notice = error,
        }
    }

    fn share(&mut self) {
        let Some((target, title)) = self
            .selected_source
            .and_then(|index| self.sources.get(index))
        else {
            return;
        };
        let sound = if !self.share_sound {
            Ok(None)
        } else if self.fixture && title == FIXTURE_TITLE {
            Ok(Some(audio::Source::Fixture))
        } else {
            target.audio().map(Some)
        };
        let target = *target;
        self.clear_all_previews();
        if self.compat_picker {
            self.share_compat(target, sound);
            return;
        }
        let outgoing = self.media.outgoing();
        let _ = outgoing.control(Kind::Share);
        match target.video(
            outgoing.clone(),
            Some(video::VideoOptions {
                mode: self.hardware_video.clone(),
                keyframes: self.media.keyframe_requests(),
                preview: Arc::clone(&self.live_preview.frame),
                compat_bitrate: None,
                compat_watching: None,
            }),
        ) {
            Ok(session) => {
                self.screen = Some(session);
                self.notice.clear();
                match sound {
                    Ok(source) => {
                        self.shared_audio = source.map(|source| {
                            Recording::new(
                                source,
                                &self.media,
                                self.profile_audio(),
                                Arc::clone(&self.level),
                            )
                        });
                    }
                    Err(error) => self.notice = format!("Falha no áudio da tela: {error}"),
                }
            }
            Err(error) => {
                let _ = outgoing.control(Kind::StopShare);
                self.notice = error;
            }
        }
    }

    fn stop_share(&mut self) {
        self.live_preview = LivePreview::default();
        self.shared_audio = None;
        if let Some(screen) = self.screen.take() {
            let _ = screen.stop();
        }
        let _ = self.media.outgoing().control(Kind::StopShare);
        if self.compat_sharing {
            self.compat_sharing = false;
            self.compat.set_sharing(self.core.runtime.handle(), None);
        }
    }

    fn check_media(&mut self) {
        if let Some((job, success)) = &self.file_job {
            let result = match job.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err("A transferência foi interrompida.".into()))
                }
                Err(mpsc::TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                self.file_status = if result.is_ok() { success } else { "" };
                self.file_job = None;
                self.report(result);
                self.next_refresh = Instant::now();
            }
        }
        if let Some(mic) = &mut self.microphone
            && let Err(error) = mic.check()
        {
            self.stop_mic();
            self.notice = format!("Falha no microfone: {error}");
        }
        if let Some(audio) = &mut self.shared_audio
            && let Err(error) = audio.check()
        {
            self.shared_audio = None;
            self.notice = format!("Falha no áudio da janela: {error}");
        }
        if self
            .screen
            .as_ref()
            .is_some_and(video::Session::is_finished)
        {
            self.stop_share();
        }
        if let Some((_, errors)) = &self.playback
            && let Ok(error) = errors.try_recv()
        {
            self.playback = None;
            self.notice = format!("Falha na saída de áudio: {error}");
        }
        if let Some(mic) = &mut self.compat_mic
            && let Err(error) = mic.check()
        {
            self.stop_compat_mic();
            self.notice = format!("Falha no microfone: {error}");
        }
        if let Some((_, errors)) = &self.compat_playback
            && let Ok(error) = errors.try_recv()
        {
            self.compat_playback = None;
            self.notice = format!("Falha na saída de áudio: {error}");
            // Sem o job a mistura é descartada em silêncio e o convidado
            // fica ouvindo nada. Reabre a saída enquanto estiver na sala;
            // `start_compat_playback` respeita `--mute-audio` (`quiet`).
            if self.compat.active() {
                self.start_compat_playback();
            }
        }
        while let Ok(result) = self.actions.try_recv() {
            self.report(result);
            self.next_refresh = Instant::now();
        }
    }

    fn draft_key(&self) -> String {
        match (&self.friend, self.friends) {
            (Some(friend), _) => format!("dm/{friend}"),
            (_, true) => String::new(),
            _ => format!("{}/{}", self.group, self.channel),
        }
    }

    fn save_draft(&mut self) {
        let key = self.draft_key();
        if !key.is_empty() && !self.message.is_empty() {
            self.drafts.insert(key, std::mem::take(&mut self.message));
        }
    }

    fn clear_lira_screen(&mut self) {
        if self.lira_screen.take().is_some() {
            let runtime = self.core.runtime.handle().clone();
            self.social_lira.set_screen(None, &runtime);
        }
    }

    fn open_lira_screen(&mut self, screen: LiraScreen) {
        self.show_compat = false;
        self.friends = false;
        self.friend = None;
        self.lira_screen = Some(screen);
        let runtime = self.core.runtime.handle().clone();
        self.social_lira.set_screen(Some(screen), &runtime);
    }

    fn select(&mut self, group: String, channel: String) {
        self.show_compat = false;
        self.clear_lira_screen();
        self.save_draft();
        if self.friends || self.group != group {
            self.leave();
        }
        self.group = group;
        self.channel = channel;
        self.friends = false;
        self.friend = None;
        self.message = self.drafts.remove(&self.draft_key()).unwrap_or_default();
        self.next_refresh = Instant::now();
        self.refresh();
    }

    fn open_friends(&mut self, peer: Option<String>) {
        self.show_compat = false;
        self.clear_lira_screen();
        self.save_draft();
        if !self.friends || self.friend != peer {
            self.leave();
        }
        self.friends = true;
        self.friend = peer;
        self.message = self.drafts.remove(&self.draft_key()).unwrap_or_default();
        self.next_refresh = Instant::now();
        self.refresh();
    }

    fn send_text(&mut self) {
        let text = match wire::chat_text(&self.message) {
            Ok(text) => text,
            Err(error) => {
                self.notice = error.to_owned();
                return;
            }
        };
        if let Some(peer) = self.friend.clone() {
            match id() {
                Ok(id) => {
                    self.core.background(
                        social::Action::Message {
                            peer,
                            id,
                            content: wire::Content::text(text),
                        },
                        self.action_results.clone(),
                    );
                    self.message.clear();
                }
                Err(error) => self.notice = error,
            }
        } else if !self.friends {
            let result = self.core.action(|reply| {
                Command::Send(self.conversation(), wire::Content::text(text), reply)
            });
            if self.report(result) {
                self.message.clear();
                self.next_refresh = Instant::now();
            }
        }
    }

    fn start_file_job(
        &mut self,
        pending: &'static str,
        success: &'static str,
        job: impl Future<Output = Result<(), String>> + Send + 'static,
    ) {
        let (done, result) = mpsc::channel();
        self.file_job = Some((result, success));
        self.file_status = pending;
        self.notice.clear();
        self.core.runtime.spawn(async move {
            let _ = done.send(job.await);
        });
    }

    fn attach(&mut self, paths: Vec<PathBuf>) {
        let destination = self.friend.clone().map_or_else(
            || files::Destination::Channel(self.conversation()),
            files::Destination::Friend,
        );
        let files = self.files.clone();
        let handle = self.core.handle.clone();
        let (pending, success) = if paths.len() == 1 {
            ("Enviando arquivo…", "Arquivo enviado")
        } else {
            ("Enviando arquivos…", "Arquivos enviados")
        };
        self.start_file_job(pending, success, async move {
            let mut failures = Vec::new();
            for path in paths {
                if let Err(error) = files.send(&handle, &destination, &path).await {
                    failures.push(format!(
                        "{}: {error}",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    ));
                }
            }
            if failures.is_empty() {
                Ok(())
            } else {
                Err(failures.join("\n"))
            }
        });
    }

    fn chat_drop(&mut self, ui: &egui::Ui, theme: &Theme) {
        if self.report_panel.open
            || (!self.show_compat && self.friends && self.friend.is_none())
            || self.dialog.is_some()
            || self.show_share
        {
            return;
        }
        let paths: Vec<_> = ui.ctx().input_mut(|input| {
            std::mem::take(&mut input.raw.dropped_files)
                .into_iter()
                .filter_map(|file| file.path)
                .collect()
        });
        let busy = !self.show_compat && self.file_job.is_some();
        if !paths.is_empty() {
            if self.show_compat {
                self.send_compat_files(paths);
            } else if busy {
                self.notice = "Aguarde a transferência atual e solte os arquivos novamente.".into();
            } else {
                self.attach(paths);
            }
        }
        if ui.input(|input| !input.raw.hovered_files.is_empty()) {
            let rect = ui.max_rect().shrink(8.0);
            let painter = ui.ctx().layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("chat_drop"),
            ));
            painter.rect_filled(rect, 8.0, style::CHAT.gamma_multiply(0.95));
            painter.rect_stroke(
                rect,
                8.0,
                egui::Stroke::new(2.0_f32, theme.accent),
                egui::StrokeKind::Inside,
            );
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                if busy {
                    "Aguarde a transferência atual"
                } else {
                    "Solte os arquivos para enviar"
                },
                egui::FontId::proportional(18.0),
                theme.ink,
            );
        }
    }

    fn save_attachment(
        &mut self,
        frame: &eframe::Frame,
        author: &str,
        attachment: wire::Attachment,
    ) {
        let peer = if author == self.snapshot.local.id {
            None
        } else if let Ok(peer) = author.parse() {
            Some(peer)
        } else {
            self.notice = "Remetente do arquivo inválido.".into();
            return;
        };
        if let Some(path) = rfd::FileDialog::new()
            .set_parent(frame)
            .set_title("Salvar arquivo do chat")
            .set_file_name(&attachment.name)
            .save_file()
        {
            let files = self.files.clone();
            let invite = if self.friends {
                None
            } else {
                match self
                    .core
                    .ask(|reply| Command::GroupInvite(self.group.clone(), reply))
                {
                    Ok(invite) => invite,
                    Err(error) => {
                        self.notice = error;
                        return;
                    }
                }
            };
            self.start_file_job("Salvando arquivo…", "Arquivo salvo", async move {
                files
                    .download(peer, attachment, path, invite)
                    .await
                    .map_err(|error| error.to_string())
            });
        }
    }

    /// Entra numa sala do Lira normal pelo convite colado (ou pelo
    /// convite de fixture). Devolve `true` para fechar o diálogo.
    fn join_compat_parsed(&mut self, invite: lira_clean::lira_compat::ParsedInvite) -> bool {
        let name = self.snapshot.local.name.clone();
        match self
            .compat
            .join_parsed(self.core.runtime.handle(), invite, &name)
        {
            Ok(()) => {
                self.notice.clear();
                self.friends = false;
                self.friend = None;
                self.clear_lira_screen();
                self.show_compat = true;
                self.compat_chat_open = true;
                self.compat_channel.clear();
                self.compat_last_zone = None;
                self.compat_image_textures.clear();
                self.start_compat_playback();
                true
            }
            Err(error) => {
                self.notice = error;
                false
            }
        }
    }

    fn join_compat(&mut self, invite: &str) -> bool {
        let name = self.snapshot.local.name.clone();
        match self.compat.join(self.core.runtime.handle(), invite, &name) {
            Ok(()) => {
                self.notice.clear();
                self.friends = false;
                self.friend = None;
                self.clear_lira_screen();
                self.show_compat = true;
                self.compat_chat_open = true;
                self.compat_channel.clear();
                self.compat_last_zone = None;
                self.compat_image_textures.clear();
                self.start_compat_playback();
                true
            }
            Err(error) => {
                self.notice = error;
                false
            }
        }
    }

    fn leave_compat(&mut self) {
        self.stop_compat_mic();
        if self.compat_sharing {
            self.stop_share();
        }
        self.compat.leave(self.core.runtime.handle());
        self.compat_playback = None;
        self.compat_texture = None;
        self.compat_texture_peer = None;
        self.compat_decoder = None;
        self.compat_image_textures.clear();
        self.compat_last_zone = None;
        self.compat_channel.clear();
        self.compat_fullscreen = false;
        self.show_compat = false;
    }

    fn sync_compat_zone_channel(
        &mut self,
        voice_areas: &[lira_clean::lira_compat::transport::VoiceArea],
        channels: &[lira_room::ChannelEntry],
    ) {
        let current_zone = voice_areas
            .iter()
            .find(|area| area.selected)
            .and_then(|area| area.zone_id.clone());
        if current_zone != self.compat_last_zone {
            self.compat_last_zone = current_zone.clone();
            if let Some(zone_id) = current_zone {
                self.compat_channel = format!("zone:{zone_id}");
                self.compat_chat_open = true;
            } else if self.compat_channel.starts_with("zone:") {
                self.compat_channel = channels
                    .first()
                    .map(|channel| channel.id.clone())
                    .unwrap_or_else(|| "general".into());
            }
        }
        if self.compat_channel.is_empty()
            && let Some(first) = channels.first()
        {
            self.compat_channel = first.id.clone();
        }
    }

    fn send_compat_files(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let channel = if self.compat_channel.is_empty() {
            self.compat.state().default_channel()
        } else {
            self.compat_channel.clone()
        };
        let mut caption = std::mem::take(&mut self.compat_message);
        let mut errors = Vec::new();
        for (index, path) in paths.into_iter().enumerate() {
            let text = if index == 0 {
                std::mem::take(&mut caption)
            } else {
                String::new()
            };
            if let Err(error) =
                self.compat
                    .send_file(self.core.runtime.handle(), path, &text, &channel)
            {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            self.notice.clear();
        } else {
            self.notice = errors.join("\n");
        }
    }

    fn save_compat_attachment(
        &mut self,
        frame: Option<&eframe::Frame>,
        attachment: &lira_room::AttachmentEntry,
    ) {
        let safe_name = sanitize_compat_filename(&attachment.name);
        let mut dialog = rfd::FileDialog::new()
            .set_title("Salvar arquivo do chat")
            .set_file_name(&safe_name);
        if let Some(frame) = frame {
            dialog = dialog.set_parent(frame);
        }
        if let Some(path) = dialog.save_file() {
            if let Err(error) =
                self.compat
                    .save_attachment(self.core.runtime.handle(), attachment, path)
            {
                self.notice = error;
            } else {
                self.notice.clear();
            }
        }
    }

    fn compat_image_texture(
        &mut self,
        ctx: &egui::Context,
        attachment: &lira_room::AttachmentEntry,
    ) -> Option<TextureHandle> {
        if !lira_clean::lira_compat::is_previewable_image_mime(&attachment.mime_type) {
            return None;
        }
        if let Some(cached) = self.compat_image_textures.get(&attachment.id) {
            return cached.clone();
        }
        let bytes = attachment.inline_bytes.as_ref()?;
        let decoded = image::load_from_memory(bytes).ok().map(|img| {
            let resized = if img.width() > 640 || img.height() > 640 {
                img.thumbnail(640, 640)
            } else {
                img
            };
            let rgba = resized.to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            let color = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
            ctx.load_texture(
                format!("compat-att-{}", attachment.id),
                color,
                TextureOptions::LINEAR,
            )
        });
        if self.compat_image_textures.len() >= 24
            && let Some(oldest) = self.compat_image_textures.keys().next().cloned()
        {
            self.compat_image_textures.remove(&oldest);
        }
        self.compat_image_textures
            .insert(attachment.id.clone(), decoded.clone());
        decoded
    }

    fn start_compat_playback(&mut self) {
        if self.quiet {
            return;
        }
        self.compat_playback = None;
        let (status, errors) = mpsc::channel();
        let job = audio::play_mixed(
            self.profile_audio(),
            Arc::clone(&self.level),
            status,
            self.compat.mixer(Arc::clone(&self.output_muted)),
        );
        self.compat_playback = Some((job, errors));
    }

    fn compat_recording(&self, source: audio::Source, voice: VoicePcmSource) -> Recording {
        let outgoing = lira_native_prototype::link::Outgoing::new(move |kind, bytes, _| {
            if matches!(kind, Kind::Mic | Kind::WindowSound) {
                let samples: Vec<i16> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| i16::from_le_bytes(*pair))
                    .collect();
                voice.push(&samples);
            }
            Ok(())
        });
        Recording::with_outgoing(
            source,
            outgoing,
            self.profile_audio(),
            Arc::clone(&self.level),
        )
    }

    fn start_compat_mic(&mut self) {
        self.compat_mic = Some(self.compat_recording(
            if self.fixture {
                audio::Source::FixtureMicrophone
            } else {
                audio::Source::Microphone
            },
            self.compat.voice_source(),
        ));
        self.compat.set_microphone(self.core.runtime.handle(), true);
    }

    fn stop_compat_mic(&mut self) {
        if self.compat_mic.take().is_some() {
            self.compat
                .set_microphone(self.core.runtime.handle(), false);
        }
        self.level.store(0, Relaxed);
    }

    /// Compartilha a fonte escolhida no seletor com a sala do Lira:
    /// mesma captura/encode da chamada do grupo, pacotes H.264
    /// Annex-B enviados pela sessão compat.
    fn share_compat(&mut self, target: ShareSource, sound: Result<Option<audio::Source>, String>) {
        let Some((sink, feedback)) = self.compat.screen_sink() else {
            self.notice = "Entre numa sala do Lira primeiro.".into();
            return;
        };
        let outgoing = lira_native_prototype::link::Outgoing::with_capture_time(
            move |kind, bytes, _, captured| {
                if matches!(kind, Kind::Picture) {
                    sink(bytes, captured);
                }
                Ok(())
            },
        );
        match target.video(
            outgoing,
            Some(video::VideoOptions {
                mode: Arc::clone(&self.compat_video_mode),
                keyframes: Some(feedback.keyframes),
                preview: Arc::clone(&self.live_preview.frame),
                compat_bitrate: Some(feedback.bitrate),
                compat_watching: Some(feedback.watching),
            }),
        ) {
            Ok(session) => {
                self.screen = Some(session);
                self.compat_sharing = true;
                self.compat_picker = false;
                self.notice.clear();
                let pcm = VoicePcmSource::new();
                match sound {
                    Ok(Some(source)) => {
                        pcm.set_microphone(true);
                        self.shared_audio = Some(self.compat_recording(source, pcm.clone()));
                    }
                    Ok(None) => {}
                    Err(error) => self.notice = format!("Falha no áudio da tela: {error}"),
                }
                self.compat
                    .set_sharing(self.core.runtime.handle(), Some(pcm));
            }
            Err(error) => self.notice = error,
        }
    }

    /// Decodifica os frames H.264 recebidos da sala do Lira para a
    /// textura da prévia (FFmpeg ou OpenH264 embutido).
    fn process_compat_video(&mut self, ctx: &egui::Context) {
        self.compat.set_repaint_context(ctx.clone());
        let (frames, active_screen_peer) = {
            let mut state = self.compat.state();
            (
                state.pending_frames.drain(..).collect::<Vec<_>>(),
                state.screen_peer.clone(),
            )
        };
        if !self.compat.active() || active_screen_peer.is_none() {
            self.compat_texture = None;
            self.compat_texture_peer = None;
            self.compat_decoder = None;
            self.compat_awaiting_keyframe = false;
            self.compat_display_sample = None;
            self.compat_display_fps = 0;
            return;
        }
        if self.compat_texture_peer.as_deref() != active_screen_peer.as_deref() {
            self.compat_texture = None;
            self.compat_decoder = None;
            self.compat_awaiting_keyframe = false;
            self.compat_texture_peer = active_screen_peer.clone();
            self.compat_display_sample = None;
            self.compat_display_fps = 0;
        }
        let mut dropped = 0;
        let mut need_pli = false;
        for frame in frames {
            if !frame.codec.to_ascii_lowercase().contains("h264") {
                continue;
            }
            if frame.keyframe {
                self.compat_awaiting_keyframe = false;
                if let Some([width, height]) =
                    lira_native_prototype::avc::h264_dimensions(&frame.data)
                {
                    if self
                        .compat_decoder
                        .as_ref()
                        .is_none_or(|decoder| decoder.source_size() != [width, height])
                    {
                        self.compat_decoder = avc::Decoder::new_annex_b_with_repaint(
                            width,
                            height,
                            Some(ctx.clone()),
                        );
                    }
                } else if self.compat_decoder.is_none() {
                    self.compat_decoder =
                        avc::Decoder::new_annex_b_with_repaint(1920, 1080, Some(ctx.clone()));
                }
            } else if self.compat_awaiting_keyframe {
                continue;
            }
            if let Some(decoder) = &self.compat_decoder {
                if !decoder.submit_annex_b(&frame.data) {
                    dropped += 1;
                    self.compat_awaiting_keyframe = true;
                    need_pli = true;
                }
            }
        }
        if let Some(decoder) = &self.compat_decoder {
            dropped += decoder.take_dropped();
            if decoder.take_keyframe_requests() > 0 {
                self.compat_awaiting_keyframe = true;
                need_pli = true;
            }
            let latest = match decoder.picture() {
                Ok(image) => image,
                Err(_) => {
                    self.compat_decoder = None;
                    self.compat_awaiting_keyframe = true;
                    need_pli = true;
                    None
                }
            };
            if let Some(image) = latest {
                let (_, count) = self
                    .compat_display_sample
                    .get_or_insert((Instant::now(), 0));
                *count += 1;
                if let Some(texture) = &mut self.compat_texture {
                    texture.set(image, TextureOptions::LINEAR);
                } else {
                    self.compat_texture =
                        Some(ctx.load_texture("tela do Lira", image, TextureOptions::LINEAR));
                }
            }
        }
        if need_pli && let Some(peer_id) = active_screen_peer.as_deref() {
            self.compat.request_video_keyframe(peer_id);
        }
        if let Some((at, count)) = &mut self.compat_display_sample {
            let elapsed = at.elapsed().as_secs_f64();
            if elapsed >= 1.0 {
                self.compat_display_fps = (f64::from(*count) / elapsed).round() as u32;
                *at = Instant::now();
                *count = 0;
            }
        }
        if dropped > 0 {
            self.compat.state().screen_dropped += dropped;
        }
    }

    fn compat_live_stats(&self, ui: &mut egui::Ui, theme: &Theme) {
        let Some(texture) = &self.compat_texture else {
            return;
        };
        let [width, height] = texture.size();
        let state = self.compat.state();
        ui.small(RichText::new(format!("H.264 · {width} × {height} px")).color(theme.muted));
        if let Some((fps, kbps)) = state.screen_rate {
            ui.small(
                RichText::new(format!(
                    "{fps} FPS recebidos · {kbps} kbps · {} FPS exibidos · {} descartes locais",
                    self.compat_display_fps, state.screen_dropped
                ))
                .color(theme.muted),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn compat_participant_menu(
        ui: &egui::Ui,
        response: &egui::Response,
        player: &lira_room::RosterEntry,
        can_add: bool,
        already_friend: bool,
        volume: u16,
        action: &mut Option<CompatParticipantAction>,
    ) {
        context::menu(ui, response, |ui| {
            let header = if player.is_host {
                format!("{} (host)", player.name)
            } else {
                player.name.clone()
            };
            ui.label(RichText::new(header).strong());
            ui.separator();
            let mut vol = volume;
            ui.label(RichText::new(format!("Volume da voz: {vol}%")).small());
            if ui
                .add(egui::Slider::new(&mut vol, 0..=200).show_value(false))
                .changed()
            {
                *action = Some(CompatParticipantAction::SetVolume {
                    peer_id: player.id.clone(),
                    percent: vol,
                });
            }
            ui.horizontal(|ui| {
                let mute_label = if volume == 0 {
                    "Ativar voz"
                } else {
                    "Silenciar voz"
                };
                if ui.small_button(mute_label).clicked() {
                    *action = Some(CompatParticipantAction::SetVolume {
                        peer_id: player.id.clone(),
                        percent: if volume == 0 { 100 } else { 0 },
                    });
                }
                if volume != 100 && ui.small_button("100%").clicked() {
                    *action = Some(CompatParticipantAction::SetVolume {
                        peer_id: player.id.clone(),
                        percent: 100,
                    });
                }
            });
            ui.separator();
            if ui.button("Teleportar").clicked() {
                *action = Some(CompatParticipantAction::Teleport(player.id.clone()));
                context::close(ui);
            }
            if let Some(game_id) = &player.game_id {
                if can_add {
                    if ui.button("Adicionar amigo").clicked() {
                        *action = Some(CompatParticipantAction::AddFriend {
                            game_id: game_id.clone(),
                            name: player.name.clone(),
                        });
                        context::close(ui);
                    }
                } else if already_friend {
                    ui.add_enabled(false, egui::Button::new("Já é amigo"));
                }
                if lira_clean::lira_compat::friends::is_user_id(game_id)
                    && ui.button("Copiar código de amigo").clicked()
                {
                    *action = Some(CompatParticipantAction::CopyFriendCode(game_id.clone()));
                    context::close(ui);
                }
            }
        });
    }

    fn stop_watching_compat_live(&mut self) {
        self.compat_fullscreen = false;
        self.compat_texture = None;
        self.compat_texture_peer = None;
        self.compat_decoder = None;
        self.compat_display_sample = None;
        self.compat_display_fps = 0;
        self.compat.set_watch_screen(None);
    }

    fn apply_compat_participant_action(
        &mut self,
        ctx: &egui::Context,
        action: CompatParticipantAction,
    ) {
        match action {
            CompatParticipantAction::Teleport(peer_id) => {
                if self.compat_sharing {
                    self.stop_share();
                }
                self.compat.teleport_to_peer(&peer_id);
            }
            CompatParticipantAction::AddFriend { game_id, name } => {
                let runtime = self.core.runtime.handle().clone();
                let my_name = self.snapshot.local.name.clone();
                if let Err(error) = self
                    .social_lira
                    .add_friend(&runtime, &game_id, &name, &my_name)
                {
                    self.notice = error;
                } else {
                    self.flush_social_room_outbound(&runtime);
                }
            }
            CompatParticipantAction::CopyFriendCode(game_id) => {
                ctx.copy_text(game_id);
                self.notice = "Código de amigo copiado.".into();
            }
            CompatParticipantAction::SetVolume { peer_id, percent } => {
                self.compat.set_peer_volume(&peer_id, percent);
            }
            CompatParticipantAction::WatchLive(peer_id) => {
                self.compat_fullscreen = false;
                self.compat_texture = None;
                self.compat_texture_peer = None;
                self.compat_decoder = None;
                self.compat_display_sample = None;
                self.compat_display_fps = 0;
                self.compat.set_watch_screen(Some(peer_id));
            }
            CompatParticipantAction::StopWatchingLive => {
                self.stop_watching_compat_live();
            }
        }
    }

    fn flush_social_room_outbound(&mut self, runtime: &tokio::runtime::Handle) {
        let (out_dms, out_receipts) = self.social_lira.take_room_outbound();
        for (peer_id, message) in out_dms {
            self.compat.send_direct_message(runtime, &peer_id, message);
        }
        for (peer_id, receipt) in out_receipts {
            self.compat.send_direct_receipt(runtime, &peer_id, receipt);
        }
    }

    fn compat_live_volume_controls(&mut self, ui: &mut egui::Ui, theme: &Theme) {
        let mut live_vol = self.compat.live_volume();
        ui.label(RichText::new("Volume da live").small().color(theme.muted));
        let slider = ui.add(
            egui::Slider::new(&mut live_vol, 0..=200)
                .suffix("%")
                .custom_formatter(|v, _| format!("{}%", v.round() as u16)),
        );
        if slider.changed() {
            if live_vol > 0 {
                self.compat_live_prev_volume = live_vol;
            }
            self.compat.set_live_volume(live_vol);
        }
        let mute_label = if live_vol == 0 {
            "Ativar som da live"
        } else {
            "Silenciar live"
        };
        if ui.small_button(mute_label).clicked() {
            if live_vol == 0 {
                let restore = self.compat_live_prev_volume.clamp(10, 200);
                self.compat.set_live_volume(restore);
            } else {
                self.compat_live_prev_volume = live_vol;
                self.compat.set_live_volume(0);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_compat_participant_row(
        ui: &mut egui::Ui,
        theme: &Theme,
        id_salt: impl std::hash::Hash,
        player: &lira_room::RosterEntry,
        speaking: bool,
        can_add: bool,
        already_friend: bool,
        volume: u16,
        avatar_size: f32,
        indented: bool,
        action: &mut Option<CompatParticipantAction>,
    ) {
        let mut label = player.name.clone();
        if player.is_host {
            label.push_str(" (host)");
        }
        if player.is_screen_sharing {
            label.push_str(" · tela");
        }
        if volume == 0 {
            label.push_str(" · mudo");
        }
        let response = ui
            .push_id(id_salt, |ui| {
                let frame = egui::Frame::new()
                    .corner_radius(6)
                    .inner_margin(egui::Margin {
                        left: if indented { 16 } else { 4 },
                        right: 4,
                        top: 2,
                        bottom: 2,
                    });
                let inner = frame.show(ui, |ui| {
                    ui.set_min_width((ui.available_width() - 4.0).max(40.0));
                    ui.horizontal(|ui| {
                        style::avatar(ui, &player.name, avatar_size, theme);
                        if speaking {
                            let (dot, _) =
                                ui.allocate_exact_size(egui::vec2(6.0, 6.0), egui::Sense::hover());
                            ui.painter().circle_filled(dot.center(), 3.0, style::ONLINE);
                        }
                        ui.add(
                            egui::Label::new(RichText::new(&label).size(if indented {
                                12.0
                            } else {
                                13.0
                            }))
                            .truncate(),
                        );
                    });
                });
                let row_id = ui.make_persistent_id(("compat-participant", &player.id));
                let interact = ui.interact(inner.response.rect, row_id, egui::Sense::click());
                if interact.hovered() {
                    ui.painter().rect_filled(
                        inner.response.rect,
                        6.0,
                        theme.accent.gamma_multiply(0.10),
                    );
                }
                ui.ctx().accesskit_node_builder(row_id, |node| {
                    node.set_label(label.clone());
                });
                interact
            })
            .inner;
        Self::compat_participant_menu(
            ui,
            &response,
            player,
            can_add,
            already_friend,
            volume,
            action,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn compat_voice_selector<'a>(
        ui: &mut egui::Ui,
        theme: &Theme,
        areas: &'a [lira_clean::lira_compat::transport::VoiceArea],
        roster: &[lira_room::RosterEntry],
        voice_levels: &BTreeMap<String, (f64, Instant)>,
        local_name: &str,
        local_sharing: bool,
        social_lira: &lira_social::Social,
        compat: &lira_room::Session,
        participant_action: &mut Option<CompatParticipantAction>,
    ) -> Option<&'a lira_clean::lira_compat::transport::VoiceArea> {
        let mut clicked = None;
        let now = Instant::now();
        egui::ScrollArea::vertical()
            .id_salt("lira-voice")
            .max_height(240.0)
            .show(ui, |ui| {
                for area in areas {
                    let duplicate_name =
                        areas.iter().filter(|other| other.name == area.name).count() > 1;
                    let button_label = if duplicate_name && !area.occupants.is_empty() {
                        format!("{} · {}", area.name, area.occupants.join(", "))
                    } else {
                        area.name.clone()
                    };
                    let response = ui.push_id((&area.house_id, &area.zone_id), |ui| {
                        ui.add_sized(
                            [ui.available_width(), 30.0],
                            egui::Button::new(&button_label)
                                .selected(area.selected)
                                .truncate(),
                        )
                        .on_hover_text(&button_label)
                    });
                    if response.inner.clicked() && !area.selected {
                        clicked = Some(area);
                    }
                    // Lista usuários presentes neste canal de voz logo abaixo do botão,
                    // com ícone de avatar e menu de contexto (botão direito).
                    if area.selected && !local_name.is_empty() {
                        egui::Frame::new()
                            .corner_radius(6)
                            .inner_margin(egui::Margin {
                                left: 16,
                                right: 4,
                                top: 2,
                                bottom: 2,
                            })
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    style::avatar(ui, local_name, 18.0, theme);
                                    let mut text = format!("{local_name} (você)");
                                    if local_sharing {
                                        text.push_str(" · tela");
                                    }
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(text).size(12.0).color(theme.ink),
                                        )
                                        .truncate(),
                                    );
                                });
                            });
                    }
                    let mut shown_names = Vec::new();
                    for player in roster
                        .iter()
                        .filter(|p| p.zone_id == area.zone_id && p.house_id == area.house_id)
                    {
                        shown_names.push(player.name.as_str());
                        let speaking = voice_levels.get(&player.id).is_some_and(|(rms, at)| {
                            *rms > 0.01 && now.duration_since(*at) < Duration::from_secs(2)
                        });
                        let can_add = player
                            .game_id
                            .as_deref()
                            .is_some_and(|id| social_lira.can_add(id));
                        let already_friend = player
                            .game_id
                            .as_deref()
                            .is_some_and(|id| social_lira.is_friend(id));
                        Self::render_compat_participant_row(
                            ui,
                            theme,
                            ("voice-member", &area.house_id, &area.zone_id, &player.id),
                            player,
                            speaking,
                            can_add,
                            already_friend,
                            compat.peer_volume(&player.id),
                            18.0,
                            true,
                            participant_action,
                        );
                    }
                    // Fallback para ocupantes anunciados em `VoiceArea` antes do roster detalhado.
                    for occupant in &area.occupants {
                        if shown_names.iter().any(|name| *name == occupant) {
                            continue;
                        }
                        egui::Frame::new()
                            .corner_radius(6)
                            .inner_margin(egui::Margin {
                                left: 16,
                                right: 4,
                                top: 2,
                                bottom: 2,
                            })
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    style::avatar(ui, occupant, 18.0, theme);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(occupant).size(12.0).color(theme.muted),
                                        )
                                        .truncate(),
                                    );
                                });
                            });
                    }
                    ui.add_space(2.0);
                }
            });
        clicked
    }

    fn compat_sidebar(&mut self, ui: &mut egui::Ui, theme: &Theme) {
        let (channels, areas, roster, voice_levels, connecting, error, sas, unencrypted_media) = {
            let state = self.compat.state();
            (
                state.channels.clone(),
                state.voice_areas.clone(),
                state.roster.clone(),
                state.voice_levels.clone(),
                state.connecting,
                state.error.clone(),
                state.sas_code.clone(),
                state.media_peers.iter().any(|(_, _, e2ee)| !*e2ee),
            )
        };
        let mut participant_action = None;
        self.sync_compat_zone_channel(&areas, &channels);
        if !areas.is_empty() {
            ui.label(RichText::new("Canais de voz").color(theme.muted).size(11.0));
            if let Some(area) = Self::compat_voice_selector(
                ui,
                theme,
                &areas,
                &roster,
                &voice_levels,
                &self.snapshot.local.name,
                self.compat_sharing,
                &self.social_lira,
                &self.compat,
                &mut participant_action,
            ) {
                if self.compat_sharing {
                    self.stop_share();
                }
                self.compat.select_voice_area(area);
            }
            theme.rule(ui);
        }
        ui.label(
            RichText::new("Canais de texto")
                .color(theme.muted)
                .size(11.0),
        );
        if connecting {
            ui.label("Conectando à sala do Lira…");
        }
        for channel in &channels {
            let selected = channel.id == self.compat_channel;
            let response = ui.push_id(("lira-channel", &channel.id), |ui| {
                ui.add_sized(
                    [ui.available_width(), 34.0],
                    egui::Button::new(format!("# {}", channel.name))
                        .truncate()
                        .frame_when_inactive(selected)
                        .selected(selected),
                )
            });
            if response.inner.clicked() {
                self.compat_channel = channel.id.clone();
                self.compat_chat_open = true;
            }
        }
        if let Some(active_area) = areas
            .iter()
            .find(|area| area.selected && area.zone_id.is_some())
            && let Some(zone_id) = active_area.zone_id.as_deref()
        {
            let zone_channel_id = format!("zone:{zone_id}");
            let selected = self.compat_channel == zone_channel_id;
            let response = ui.push_id(("lira-channel-zone", zone_id), |ui| {
                ui.add_sized(
                    [ui.available_width(), 34.0],
                    egui::Button::new(format!("# {}", active_area.name))
                        .truncate()
                        .frame_when_inactive(selected)
                        .selected(selected),
                )
            });
            if response.inner.clicked() {
                self.compat_channel = zone_channel_id;
                self.compat_chat_open = true;
            }
        }
        ui.add_space(6.0);
        theme.rule(ui);
        ui.label(RichText::new("Participantes").color(theme.muted).size(11.0));
        let now = Instant::now();
        for player in &roster {
            let speaking = voice_levels.get(&player.id).is_some_and(|(rms, at)| {
                *rms > 0.01 && now.duration_since(*at) < Duration::from_secs(2)
            });
            let can_add = player
                .game_id
                .as_deref()
                .is_some_and(|id| self.social_lira.can_add(id));
            let already_friend = player
                .game_id
                .as_deref()
                .is_some_and(|id| self.social_lira.is_friend(id));
            Self::render_compat_participant_row(
                ui,
                theme,
                ("roster-member", &player.id),
                player,
                speaking,
                can_add,
                already_friend,
                self.compat.peer_volume(&player.id),
                21.0,
                false,
                &mut participant_action,
            );
        }
        if let Some(action) = participant_action {
            self.apply_compat_participant_action(ui.ctx(), action);
        }
        if let Some(error) = error {
            ui.colored_label(style::ERROR, error);
        }
        // Segurança da sala, discreta na barra lateral (não na faixa
        // de controles): host verificado/SAS e o aviso de mídia sem
        // E2EE seguem sempre visíveis enquanto a sala está aberta.
        ui.add_space(6.0);
        theme.rule(ui);
        if let Some(sas) = &sas {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Host verificado · SAS {sas}"))
                        .small()
                        .color(theme.muted),
                )
                .wrap(),
            );
        }
        let security_notice = if unencrypted_media {
            "Chat cifrado de ponta a ponta; voz/tela sem SFrame nesta chamada."
        } else {
            "Chat e mídia cifrados de ponta a ponta (E2EE + SFrame)."
        };
        ui.add(egui::Label::new(RichText::new(security_notice).small().color(theme.muted)).wrap());
    }

    /// Filtra o roster da sala para manter apenas quem está na mesma chamada
    /// que o usuário (mídia conectada, compartilhando tela ou na mesma zona/casa
    /// selecionada). Quem está em outro canal de voz não entra no palco.
    fn compat_call_peers<'a>(
        roster: &'a [lira_room::RosterEntry],
        voice_areas: &[lira_clean::lira_compat::transport::VoiceArea],
        media_peers: &[(String, String, bool)],
        screen_peer: Option<&str>,
    ) -> Vec<&'a lira_room::RosterEntry> {
        let selected_area = voice_areas.iter().find(|area| area.selected);
        let in_named_area =
            selected_area.is_some_and(|area| area.zone_id.is_some() || area.house_id.is_some());
        roster
            .iter()
            .filter(|player| {
                let media_connected = media_peers
                    .iter()
                    .any(|(peer_id, _, _)| peer_id == &player.id);
                let sharing_to_us = screen_peer == Some(player.id.as_str());
                let same_named_area = in_named_area
                    && selected_area.is_some_and(|area| {
                        area.zone_id == player.zone_id && area.house_id == player.house_id
                    });
                media_connected || sharing_to_us || same_named_area
            })
            .collect()
    }

    /// Tiles de participantes na mesma chamada que o usuário (peers + você),
    /// na ordem host primeiro. `speaking` vem do nível de voz recebido.
    fn compat_tiles(
        &self,
        call_peers: &[&lira_room::RosterEntry],
        voice_levels: &BTreeMap<String, (f64, Instant)>,
        screen_peer: Option<&str>,
    ) -> Vec<CompatTile> {
        let mut tiles: Vec<CompatTile> = call_peers
            .iter()
            .map(|player| CompatTile {
                name: player.name.clone(),
                is_host: player.is_host,
                sharing: player.is_screen_sharing || screen_peer == Some(player.id.as_str()),
                watching: screen_peer == Some(player.id.as_str()),
                speaking: voice_levels
                    .get(&player.id)
                    .is_some_and(|(rms, at)| *rms > 0.02 && at.elapsed() < Duration::from_secs(2)),
                mic_on: None,
                is_self: false,
                place: player.place,
                roster_entry: Some((*player).clone()),
            })
            .collect();
        tiles.sort_by_key(|tile| !tile.is_host);
        tiles.push(CompatTile {
            name: self.snapshot.local.name.clone(),
            is_host: false,
            sharing: self.compat_sharing,
            watching: false,
            speaking: false,
            mic_on: Some(self.compat_mic.is_some()),
            is_self: true,
            place: None,
            roster_entry: None,
        });
        if self.compat_sharing {
            tiles.rotate_right(1);
        }
        tiles
    }

    /// Um tile de participante (coluna lateral ou grade sem tela).
    fn compat_tile(
        &mut self,
        ui: &mut egui::Ui,
        tile: &CompatTile,
        size: egui::Vec2,
        theme: &Theme,
        action: &mut Option<CompatParticipantAction>,
    ) {
        if tile.is_self && tile.sharing {
            self.live_preview
                .show(ui, size, theme, tile.mic_on == Some(true));
            return;
        }
        let stroke = if tile.speaking {
            egui::Stroke::new(2.0_f32, style::ONLINE)
        } else {
            egui::Stroke::new(1.0_f32, theme.rule.gamma_multiply(0.65))
        };
        let remote_volume = tile
            .roster_entry
            .as_ref()
            .map(|player| self.compat.peer_volume(&player.id));
        let (frame_rect, controls_top) = ui
            .allocate_ui_with_layout(size, egui::Layout::top_down(egui::Align::Center), |ui| {
                let mut controls_top: Option<f32> = None;
                let rect = egui::Frame::new()
                    .fill(style::CONTROL)
                    .stroke(stroke)
                    .corner_radius(10)
                    .inner_margin(egui::Margin::symmetric(8, 8))
                    .show(ui, |ui| {
                        ui.set_min_size(egui::vec2(
                            (size.x - 18.0).max(40.0),
                            (size.y - 18.0).max(40.0),
                        ));
                        ui.vertical_centered(|ui| {
                            let avatar_size = if size.y >= 170.0 && !tile.sharing {
                                44.0
                            } else {
                                30.0
                            };
                            style::avatar(ui, &tile.name, avatar_size, theme);
                            let mut label = tile.name.clone();
                            if tile.is_self {
                                label.push_str(" (você)");
                            }
                            ui.add(egui::Label::new(RichText::new(label).strong()).truncate());
                            ui.horizontal_wrapped(|ui| {
                                if tile.is_host {
                                    ui.small(RichText::new("HOST").color(theme.accent).strong());
                                }
                                if tile.sharing {
                                    style::status_dot(ui, 3.5, style::ERROR);
                                    ui.small(
                                        RichText::new("AO VIVO · tela")
                                            .color(style::ERROR)
                                            .strong(),
                                    );
                                }
                                if tile.speaking {
                                    ui.small(
                                        RichText::new("Falando").color(style::ONLINE).strong(),
                                    );
                                }
                                if let Some(place) = tile.place {
                                    ui.small(RichText::new(place).color(theme.muted));
                                }
                                match tile.mic_on {
                                    Some(true) => {
                                        ui.small(
                                            RichText::new("Microfone ativo").color(style::ONLINE),
                                        );
                                    }
                                    Some(false) => {
                                        ui.small(
                                            RichText::new("Microfone silenciado")
                                                .color(theme.muted),
                                        );
                                    }
                                    None => {}
                                }
                            });
                            if !tile.is_self
                                && tile.sharing
                                && let Some(player) = &tile.roster_entry
                            {
                                ui.add_space(2.0);
                                let btn_rect = ui
                                    .push_id(("compat-tile-watch", &player.id), |ui| {
                                        if tile.watching {
                                            let resp = ui.small_button("Parar de assistir");
                                            if resp.clicked() {
                                                *action =
                                                    Some(CompatParticipantAction::StopWatchingLive);
                                            }
                                            resp.rect
                                        } else {
                                            let resp = ui.button("Assistir à live");
                                            if resp.clicked() {
                                                *action = Some(CompatParticipantAction::WatchLive(
                                                    player.id.clone(),
                                                ));
                                            }
                                            resp.rect
                                        }
                                    })
                                    .inner;
                                controls_top = Some(
                                    controls_top
                                        .map_or(btn_rect.top(), |top| top.min(btn_rect.top())),
                                );
                            }
                            if let (Some(player), Some(mut vol)) =
                                (&tile.roster_entry, remote_volume)
                            {
                                ui.add_space(2.0);
                                let row = ui
                                    .push_id(("compat-tile-vol", &player.id), |ui| {
                                        ui.horizontal(|ui| {
                                            ui.label(RichText::new("Vol").small().color(
                                                if vol == 0 { style::ERROR } else { theme.muted },
                                            ));
                                            ui.spacing_mut().slider_width =
                                                (size.x - 94.0).clamp(42.0, 110.0);
                                            let resp = ui.add(
                                                egui::Slider::new(&mut vol, 0..=200)
                                                    .suffix("%")
                                                    .custom_formatter(|v, _| {
                                                        format!("{}%", v.round() as u16)
                                                    }),
                                            );
                                            if resp.changed() {
                                                *action =
                                                    Some(CompatParticipantAction::SetVolume {
                                                        peer_id: player.id.clone(),
                                                        percent: vol,
                                                    });
                                            }
                                        })
                                        .response
                                        .rect
                                    })
                                    .inner;
                                controls_top =
                                    Some(controls_top.map_or(row.top(), |top| top.min(row.top())));
                            }
                        });
                    })
                    .response
                    .rect;
                (rect, controls_top)
            })
            .inner;
        if let Some(player) = &tile.roster_entry {
            let menu_rect = match controls_top {
                Some(top) if top > frame_rect.top() + 8.0 => {
                    egui::Rect::from_min_max(frame_rect.min, egui::pos2(frame_rect.max.x, top))
                }
                _ => frame_rect,
            };
            let tile_id = ui.make_persistent_id(("compat-stage-tile", &player.id));
            let response = ui.interact(menu_rect, tile_id, egui::Sense::click());
            let can_add = player
                .game_id
                .as_deref()
                .is_some_and(|id| self.social_lira.can_add(id));
            let already_friend = player
                .game_id
                .as_deref()
                .is_some_and(|id| self.social_lira.is_friend(id));
            Self::compat_participant_menu(
                ui,
                &response,
                player,
                can_add,
                already_friend,
                remote_volume.unwrap_or(100),
                action,
            );
        }
    }

    /// Palco da chamada: com tela compartilhada, a prévia grande domina
    /// a área e os participantes ficam numa coluna ao lado; sem tela,
    /// grade de tiles ocupando a área principal.
    fn compat_stage(
        &mut self,
        ui: &mut egui::Ui,
        theme: &Theme,
        call_peers: &[&lira_room::RosterEntry],
        voice_levels: &BTreeMap<String, (f64, Instant)>,
        screen_peer: Option<&str>,
        screen_codec: Option<&str>,
    ) {
        let tiles = self.compat_tiles(call_peers, voice_levels, screen_peer);
        let mut participant_action = None;
        let Some(peer_id) = screen_peer else {
            // Sem tela: grade de participantes como numa chamada normal.
            let area = ui.available_size();
            let count = tiles.len().max(1);
            let cols = (count as f32).sqrt().ceil() as usize;
            let rows = count.div_ceil(cols);
            let spacing = 10.0;
            let tile_size = egui::vec2(
                ((area.x - spacing * (cols as f32 + 1.0)) / cols as f32).max(120.0),
                ((area.y - spacing * (rows as f32 + 1.0)) / rows as f32).max(110.0),
            );
            egui::ScrollArea::vertical()
                .id_salt("lira-stage-grid")
                .show(ui, |ui| {
                    ui.add_space(spacing);
                    for row in tiles.chunks(cols) {
                        ui.horizontal(|ui| {
                            ui.add_space(spacing);
                            for tile in row {
                                self.compat_tile(
                                    ui,
                                    tile,
                                    tile_size,
                                    theme,
                                    &mut participant_action,
                                );
                                ui.add_space(spacing);
                            }
                        });
                        ui.add_space(spacing);
                    }
                });
            if let Some(action) = participant_action {
                self.apply_compat_participant_action(ui.ctx(), action);
            }
            return;
        };
        // Com tela: participantes em coluna ao lado da prévia. Com o
        // chat aberto a coluna recolhe (a lista da barra lateral segue
        // visível) para a tela não ficar espremida entre os dois.
        let show_participants = !self.compat_chat_open && ui.available_width() >= 520.0;
        if show_participants {
            egui::Panel::right("lira_participants")
                .exact_size(184.0)
                .resizable(false)
                .show_separator_line(false)
                .frame(style::panel(style::CHAT, 8, 8))
                .show_inside(ui, |ui| {
                    ui.label(RichText::new("Participantes").color(theme.muted).size(11.0));
                    egui::ScrollArea::vertical()
                        .id_salt("lira-participants")
                        .show(ui, |ui| {
                            for tile in &tiles {
                                self.compat_tile(
                                    ui,
                                    tile,
                                    egui::vec2(ui.available_width(), 124.0),
                                    theme,
                                    &mut participant_action,
                                );
                                ui.add_space(8.0);
                            }
                        });
                });
        }
        if let Some(action) = participant_action {
            self.apply_compat_participant_action(ui.ctx(), action);
        }
        let name = call_peers
            .iter()
            .find(|player| player.id == peer_id)
            .map(|player| player.name.as_str())
            .unwrap_or("Participante");
        style::panel(style::CHAT, 12, 8).show(ui, |ui| {
            let mut stop_watching = false;
            ui.horizontal_wrapped(|ui| {
                ui.strong(format!("Tela de {name}"));
                style::status_dot(ui, 3.5, style::ERROR);
                ui.small(RichText::new("AO VIVO").color(style::ERROR).strong());
                ui.separator();
                self.compat_live_volume_controls(ui, theme);
                if ui.small_button("Parar de assistir").clicked() {
                    stop_watching = true;
                }
                self.compat_live_stats(ui, theme);
            });
            if stop_watching {
                self.stop_watching_compat_live();
                ui.ctx().request_repaint();
                return;
            }
            let area = ui.available_size();
            let (rect, _) = ui.allocate_exact_size(area, egui::Sense::hover());
            ui.painter().rect_filled(rect, 10.0, style::RAIL);
            if let Some(texture) = &self.compat_texture {
                let image_rect = fit_rect(rect.shrink(4.0), texture.size_vec2());
                ui.painter().image(
                    texture.id(),
                    image_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            } else {
                let note = if screen_codec
                    .is_some_and(|codec| !codec.to_ascii_lowercase().contains("h264"))
                {
                    "Prévia indisponível para o codec recebido."
                } else {
                    "Aguardando imagem…"
                };
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    note,
                    egui::FontId::proportional(13.0),
                    theme.muted,
                );
            }
            if self.compat_sharing && !show_participants {
                let size = egui::vec2((rect.width() * 0.32).clamp(150.0, 220.0), 100.0);
                let pip = egui::Rect::from_min_size(rect.min + egui::Vec2::splat(8.0), size);
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(pip));
                self.live_preview
                    .show(&mut child, size, theme, self.compat_mic.is_some());
            }
            let button_rect = egui::Rect::from_min_size(
                egui::pos2(rect.right() - 52.0, rect.bottom() - 52.0),
                egui::vec2(40.0, 40.0),
            );
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(button_rect));
            if Icon::Expand(false)
                .call_button(&mut child, "Tela cheia", theme, false, false)
                .clicked()
            {
                self.compat_fullscreen = true;
                ui.ctx().request_repaint();
            }
        });
    }

    /// Tela compartilhada da sala do Lira ocupando a janela inteira
    /// (viewport em fullscreen; Esc ou o botão restauram o layout).
    /// Devolve `false` quando não há mais tela para mostrar.
    fn compat_fullscreen_view(&mut self, ui: &mut egui::Ui, theme: &Theme) -> bool {
        let (screen_peer, roster) = {
            let state = self.compat.state();
            (state.screen_peer.clone(), state.roster.clone())
        };
        let Some(peer_id) = screen_peer.filter(|_| self.show_compat) else {
            self.compat_fullscreen = false;
            return false;
        };
        if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.compat_fullscreen = false;
            return false;
        }
        self.sync_fullscreen_viewport(ui.ctx(), true);
        let name = roster
            .iter()
            .find(|player| player.id == peer_id)
            .map(|player| player.name.as_str())
            .unwrap_or("Participante")
            .to_owned();
        egui::CentralPanel::default()
            .frame(style::panel(style::RAIL, 14, 10))
            .show_inside(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(format!("Tela de {name}"));
                    style::status_dot(ui, 3.5, style::ERROR);
                    ui.small(RichText::new("AO VIVO").color(style::ERROR).strong());
                    ui.separator();
                    self.compat_live_volume_controls(ui, theme);
                    if ui.small_button("Parar de assistir").clicked() {
                        self.stop_watching_compat_live();
                        ui.ctx().request_repaint();
                    }
                    self.compat_live_stats(ui, theme);
                    if Icon::Expand(true)
                        .call_button(ui, "Sair da tela cheia", theme, true, false)
                        .clicked()
                    {
                        self.compat_fullscreen = false;
                        ui.ctx().request_repaint();
                    }
                });
                let area = ui.available_size();
                let (rect, _) = ui.allocate_exact_size(area, egui::Sense::hover());
                if let Some(texture) = &self.compat_texture {
                    let image_rect = fit_rect(rect, texture.size_vec2());
                    ui.painter().image(
                        texture.id(),
                        image_rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                } else {
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "Aguardando imagem…",
                        egui::FontId::proportional(14.0),
                        theme.muted,
                    );
                }
            });
        true
    }

    fn compat_center(&mut self, ui: &mut egui::Ui, theme: &Theme, frame: Option<&eframe::Frame>) {
        let (
            channels,
            roster,
            voice_areas,
            media_peers,
            messages,
            active,
            screen_peer,
            screen_codec,
            voice_levels,
            file_status,
        ) = {
            let state = self.compat.state();
            (
                state.channels.clone(),
                state.roster.clone(),
                state.voice_areas.clone(),
                state.media_peers.clone(),
                state.messages.clone(),
                state.active,
                state.screen_peer.clone(),
                state.screen_codec.clone(),
                state.voice_levels.clone(),
                state.file_status.clone(),
            )
        };
        self.sync_compat_zone_channel(&voice_areas, &channels);
        let channel_name = if let Some(zone_id) = self.compat_channel.strip_prefix("zone:") {
            voice_areas
                .iter()
                .find(|area| area.selected && area.zone_id.as_deref() == Some(zone_id))
                .or_else(|| {
                    voice_areas
                        .iter()
                        .find(|area| area.zone_id.as_deref() == Some(zone_id))
                })
                .map(|area| area.name.clone())
                .unwrap_or_else(|| "Sala".into())
        } else {
            channels
                .iter()
                .find(|channel| channel.id == self.compat_channel)
                .map(|channel| channel.name.clone())
                .unwrap_or_else(|| "general".into())
        };
        let call_peers =
            Self::compat_call_peers(&roster, &voice_areas, &media_peers, screen_peer.as_deref());
        let in_call_with_others =
            !call_peers.is_empty() || screen_peer.is_some() || self.compat_sharing;
        let compact_center = ui.available_width() < 360.0;
        let header_pad = if compact_center { 12 } else { 20 };
        egui::Panel::top("lira_chat_header")
            .exact_size(59.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(style::panel(style::CHAT, header_pad, 0))
            .show_inside(ui, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let logs_label = if compact_center {
                        "Logs"
                    } else {
                        "Enviar logs"
                    };
                    if ui
                        .button(logs_label)
                        .on_hover_text("Reportar um problema com os logs do Nativo")
                        .clicked()
                    {
                        self.report_panel.open = true;
                    }
                    let label = format!("Tema · {}", theme.name);
                    if Icon::Theme(self.theme)
                        .button(ui, &label, 38.0, true, theme)
                        .clicked()
                    {
                        self.theme = (self.theme + 1) % THEMES.len();
                        THEMES[self.theme].apply(ui.ctx());
                    }
                    if !in_call_with_others {
                        self.compat_header_controls(ui, theme, active);
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("# {channel_name}")).font(style::pixel(29.0)),
                            )
                            .truncate(),
                        );
                        if !compact_center {
                            ui.label(
                                RichText::new(if active {
                                    format!(
                                        "Sala do Lira normal · {} participantes",
                                        roster.len() + 1
                                    )
                                } else {
                                    "Sala do Lira normal".to_owned()
                                })
                                .small()
                                .color(theme.muted),
                            );
                        }
                    });
                });
            });
        theme.rule(ui);
        if !in_call_with_others {
            // Ninguém na mesma chamada que o usuário: mostra direto o chat de texto.
            self.compat_chat_body(
                ui,
                &channel_name,
                &messages,
                file_status.as_deref(),
                theme,
                frame,
            );
            return;
        }
        if screen_peer.is_none() && self.compat_chat_open {
            // Há pessoas na mesma chamada (sem tela compartilhada) com chat aberto:
            // faixa redimensionável no topo com apenas quem está na mesma chamada
            // e o chat de texto ocupando o restante da tela.
            let any_remote_sharing = call_peers.iter().any(|player| player.is_screen_sharing);
            let expanded_strip = self.compat_sharing || any_remote_sharing;
            let max_stage = (ui.available_height() * 0.55).max(150.0);
            egui::Panel::top("lira_call_stage")
                .resizable(true)
                .default_size(if expanded_strip { 224.0 } else { 168.0 })
                .min_size(if expanded_strip {
                    184.0_f32.min(max_stage)
                } else {
                    124.0
                })
                .max_size(max_stage)
                .show_separator_line(false)
                .frame(style::panel(style::CHAT, 0, 0))
                .show_inside(ui, |ui| {
                    // Preserve a altura escolhida mesmo quando só há a prévia:
                    // a margem abaixo dos cartões não deve encolher o painel a cada quadro.
                    if expanded_strip {
                        ui.set_min_height(ui.available_height());
                    }
                    let tiles = self.compat_tiles(&call_peers, &voice_levels, None);
                    style::panel(style::CHAT, header_pad, 8).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(if tiles.len() == 1 {
                                    "Na chamada · 1 pessoa".to_owned()
                                } else {
                                    format!("Na chamada · {} pessoas", tiles.len())
                                })
                                .small()
                                .color(theme.muted),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    self.compat_call_buttons_rtl(ui, theme, active, true);
                                },
                            );
                        });
                        ui.add_space(6.0);
                        let tile_height = (ui.available_height() - 4.0).clamp(72.0, 190.0);
                        let tile_width = ((ui.available_width()
                            - 10.0 * (tiles.len() as f32 - 1.0))
                            / tiles.len().max(1) as f32)
                            .clamp(150.0, 260.0);
                        let mut strip_action = None;
                        egui::ScrollArea::horizontal()
                            .id_salt("lira-call-strip")
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    for tile in &tiles {
                                        self.compat_tile(
                                            ui,
                                            tile,
                                            egui::vec2(tile_width, tile_height),
                                            theme,
                                            &mut strip_action,
                                        );
                                        ui.add_space(10.0);
                                    }
                                });
                            });
                        if let Some(action) = strip_action {
                            self.apply_compat_participant_action(ui.ctx(), action);
                        }
                    });
                    let rect = ui.max_rect();
                    ui.painter().hline(
                        rect.x_range(),
                        rect.bottom(),
                        egui::Stroke::new(1.0_f32, theme.rule.gamma_multiply(0.43)),
                    );
                });
            self.compat_chat_body(
                ui,
                &channel_name,
                &messages,
                file_status.as_deref(),
                theme,
                frame,
            );
            return;
        }
        // Com tela compartilhada (ou quando o usuário recolheu o chat):
        // palco principal com a tela/participantes da mesma chamada e chat
        // recolhível e redimensionável ao lado (ou embaixo em janela estreita).
        if self.compat_chat_open {
            if compact_center {
                let max_h = (ui.available_height() * 0.65).max(160.0);
                egui::Panel::bottom("lira_chat_compact")
                    .resizable(true)
                    .default_size((ui.available_height() * 0.42).clamp(130.0, 280.0))
                    .min_size(110.0)
                    .max_size(max_h)
                    .show_separator_line(false)
                    .frame(style::panel(style::SIDEBAR, 0, 0))
                    .show_inside(ui, |ui| {
                        self.compat_chat_body(
                            ui,
                            &channel_name,
                            &messages,
                            file_status.as_deref(),
                            theme,
                            frame,
                        )
                    });
            } else {
                let max_w = (ui.available_width() * 0.55).max(260.0);
                egui::Panel::right("lira_chat")
                    .resizable(true)
                    .default_size(300.0)
                    .min_size(240.0)
                    .max_size(max_w)
                    .show_separator_line(false)
                    .frame(style::panel(style::SIDEBAR, 0, 0))
                    .show_inside(ui, |ui| {
                        let rect = ui.max_rect();
                        ui.painter().vline(
                            rect.left(),
                            rect.y_range(),
                            egui::Stroke::new(1.0_f32, theme.rule.gamma_multiply(0.43)),
                        );
                        self.compat_chat_body(
                            ui,
                            &channel_name,
                            &messages,
                            file_status.as_deref(),
                            theme,
                            frame,
                        )
                    });
            }
        }
        let stage_rect = ui.available_rect_before_wrap();
        self.compat_stage(
            ui,
            theme,
            &call_peers,
            &voice_levels,
            screen_peer.as_deref(),
            screen_codec.as_deref(),
        );
        self.compat_call_pill(ui, theme, active, stage_rect);
    }

    fn compat_header_controls(&mut self, ui: &mut egui::Ui, theme: &Theme, active: bool) {
        self.compat_call_buttons_rtl(ui, theme, active, false);
    }

    fn compat_call_buttons_rtl(
        &mut self,
        ui: &mut egui::Ui,
        theme: &Theme,
        active: bool,
        show_chat_toggle: bool,
    ) {
        if Icon::Leave
            .call_button(ui, "Sair da sala", theme, false, true)
            .clicked()
        {
            self.leave_compat();
        }
        if show_chat_toggle
            && Icon::Chat
                .call_button(ui, "Chat", theme, self.compat_chat_open, false)
                .clicked()
        {
            self.compat_chat_open = !self.compat_chat_open;
        }
        if self.compat_sharing {
            if Icon::Screen(true)
                .call_button(ui, "Parar compartilhamento", theme, true, false)
                .clicked()
            {
                self.stop_share();
            }
        } else if ui
            .add_enabled_ui(active, |ui| {
                Icon::Screen(false).call_button(ui, "Compartilhar tela", theme, false, false)
            })
            .inner
            .clicked()
        {
            self.sources();
            self.compat_picker = true;
            self.show_share = true;
        }
        let mic_on = self.compat_mic.is_some();
        let mic_label = if mic_on {
            "Desativar microfone"
        } else {
            "Ativar microfone"
        };
        if ui
            .add_enabled_ui(active, |ui| {
                Icon::Microphone(!mic_on).call_button(ui, mic_label, theme, mic_on, !mic_on)
            })
            .inner
            .clicked()
        {
            if mic_on {
                self.stop_compat_mic();
            } else {
                self.start_compat_mic();
            }
        }
    }

    /// Controles da chamada numa pílula flutuante compacta, só do
    /// tamanho dos 4 ícones, centralizada e sobreposta à parte
    /// inferior do palco — sem faixa de largura total nem textos em
    /// volta. O texto de cada ação vive no tooltip/rótulo acessível;
    /// status, SAS e o aviso sem E2EE ficam no cabeçalho/barra
    /// lateral.
    fn compat_call_pill(
        &mut self,
        ui: &mut egui::Ui,
        theme: &Theme,
        active: bool,
        stage_rect: egui::Rect,
    ) {
        // 4 botões de 40px + 3 espaços de 12px + margem interna.
        let pill_size = egui::vec2(4.0 * 40.0 + 3.0 * 12.0 + 20.0, 40.0 + 16.0);
        let pill_rect = egui::Rect::from_min_size(
            egui::pos2(
                stage_rect.center().x - pill_size.x / 2.0,
                stage_rect.bottom() - pill_size.y - 14.0,
            ),
            pill_size,
        );
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(pill_rect));
        style::call_pill(theme).show(&mut child, |ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            ui.horizontal(|ui| {
                let mic_on = self.compat_mic.is_some();
                let mic_label = if mic_on {
                    "Desativar microfone"
                } else {
                    "Ativar microfone"
                };
                if ui
                    .add_enabled_ui(active, |ui| {
                        Icon::Microphone(!mic_on).call_button(ui, mic_label, theme, mic_on, !mic_on)
                    })
                    .inner
                    .clicked()
                {
                    if mic_on {
                        self.stop_compat_mic();
                    } else {
                        self.start_compat_mic();
                    }
                }
                if self.compat_sharing {
                    if Icon::Screen(true)
                        .call_button(ui, "Parar compartilhamento", theme, true, false)
                        .clicked()
                    {
                        self.stop_share();
                    }
                } else if ui
                    .add_enabled_ui(active, |ui| {
                        Icon::Screen(false).call_button(
                            ui,
                            "Compartilhar tela",
                            theme,
                            false,
                            false,
                        )
                    })
                    .inner
                    .clicked()
                {
                    self.sources();
                    self.compat_picker = true;
                    self.show_share = true;
                }
                if Icon::Chat
                    .call_button(ui, "Chat", theme, self.compat_chat_open, false)
                    .clicked()
                {
                    self.compat_chat_open = !self.compat_chat_open;
                }
                if Icon::Leave
                    .call_button(ui, "Sair da sala", theme, false, true)
                    .clicked()
                {
                    self.leave_compat();
                }
            });
        });
    }

    fn compat_chat_body(
        &mut self,
        ui: &mut egui::Ui,
        channel_name: &str,
        messages: &[lira_room::MessageEntry],
        file_status: Option<&str>,
        theme: &Theme,
        frame: Option<&eframe::Frame>,
    ) {
        egui::Panel::bottom("lira_composer")
            .resizable(false)
            .show_separator_line(false)
            .frame(style::panel(style::SIDEBAR, 12, 12))
            .show_inside(ui, |ui| {
                self.compat_composer(ui, channel_name, file_status, theme, frame)
            });
        let visible: Vec<_> = messages
            .iter()
            .filter(|message| {
                self.compat_channel.is_empty() || message.channel_id == self.compat_channel
            })
            .collect();
        if visible.is_empty() {
            style::empty(
                ui,
                "Ainda sem mensagens",
                "Dê um oi para começar a conversa.",
                Icon::Chat,
                theme,
            );
            return;
        }
        let mut to_save: Option<lira_room::AttachmentEntry> = None;
        egui::ScrollArea::vertical()
            .id_salt("lira-messages")
            .stick_to_bottom(true)
            .show(ui, |ui| {
                style::panel(style::SIDEBAR, 12, 12).show(ui, |ui| {
                    for message in visible {
                        let sender = if message.mine {
                            format!("{} (você)", message.sender_name)
                        } else {
                            message.sender_name.clone()
                        };
                        let preview_tex = message
                            .attachment
                            .as_ref()
                            .and_then(|att| self.compat_image_texture(ui.ctx(), att));
                        ui.push_id(("lira-message", &message.id), |ui| {
                            ui.horizontal_top(|ui| {
                                style::avatar(ui, &sender, 28.0, theme);
                                ui.vertical(|ui| {
                                    ui.strong(&sender);
                                    if !message.content.is_empty() {
                                        let label = ui.add(
                                            egui::Label::new(&message.content)
                                                .wrap()
                                                .sense(egui::Sense::click()),
                                        );
                                        context::menu(ui, &label, |ui| {
                                            if ui.button("Copiar mensagem").clicked() {
                                                ui.ctx().copy_text(message.content.clone());
                                                context::close(ui);
                                            }
                                        });
                                    }
                                    if let Some(att) = &message.attachment {
                                        if let Some(tex) = preview_tex {
                                            let size = tex.size_vec2();
                                            let max_w = ui.available_width().clamp(120.0, 320.0);
                                            let max_h = 220.0_f32;
                                            let scale = (max_w / size.x.max(1.0))
                                                .min(max_h / size.y.max(1.0))
                                                .min(1.0);
                                            let draw_size = size * scale;
                                            ui.add(
                                                egui::Image::new((tex.id(), draw_size))
                                                    .corner_radius(6.0),
                                            );
                                        }
                                        ui.horizontal_wrapped(|ui| {
                                            let button = ui.add(
                                                egui::Button::new(format!("Salvar {}", att.name))
                                                    .truncate(),
                                            );
                                            if button.clicked() {
                                                to_save = Some(att.clone());
                                            }
                                            context::menu(ui, &button, |ui| {
                                                if ui.button("Salvar arquivo").clicked() {
                                                    to_save = Some(att.clone());
                                                    context::close(ui);
                                                }
                                                if ui.button("Copiar nome do arquivo").clicked() {
                                                    ui.ctx().copy_text(att.name.clone());
                                                    context::close(ui);
                                                }
                                            });
                                            let size_text = format_compat_file_size(att.size);
                                            let meta = if att.is_offer {
                                                format!("{size_text} · P2P")
                                            } else {
                                                size_text
                                            };
                                            ui.small(RichText::new(meta).color(theme.muted));
                                        });
                                    }
                                });
                            });
                            ui.add_space(6.0);
                        });
                    }
                });
            });
        if let Some(attachment) = to_save {
            self.save_compat_attachment(frame, &attachment);
        }
    }

    fn compat_composer(
        &mut self,
        ui: &mut egui::Ui,
        channel_name: &str,
        file_status: Option<&str>,
        theme: &Theme,
        frame: Option<&eframe::Frame>,
    ) {
        theme.rule(ui);
        let mut send = false;
        ui.horizontal(|ui| {
            if Icon::Plus
                .button(ui, "Enviar arquivo", 38.0, false, theme)
                .clicked()
            {
                let mut dialog = rfd::FileDialog::new().set_title("Escolher arquivo do chat");
                if let Some(frame) = frame {
                    dialog = dialog.set_parent(frame);
                }
                if let Some(path) = dialog.pick_file() {
                    self.send_compat_files(vec![path]);
                }
            }
            let width = (ui.available_width() - 48.0).max(40.0);
            let entry = edit(ui, "Mensagem", &mut self.compat_message, false, |editor| {
                editor
                    .hint_text(format!("Mensagem em #{channel_name}"))
                    .desired_width(width)
                    .margin(egui::Margin::symmetric(10, 10))
            });
            send = entry.lost_focus()
                && ui.input(|input| input.key_pressed(egui::Key::Enter))
                && !context::blocks_send(ui.ctx());
            let valid = wire::chat_text(&self.compat_message).is_ok();
            send |= ui
                .add_enabled_ui(valid, |ui| {
                    Icon::Send
                        .button(ui, "Enviar mensagem", 38.0, false, theme)
                        .clicked()
                })
                .inner;
            send &= valid;
        });
        if send {
            let text = std::mem::take(&mut self.compat_message);
            let channel = if self.compat_channel.is_empty() {
                self.compat.state().default_channel()
            } else {
                self.compat_channel.clone()
            };
            if let Err(error) = self
                .compat
                .send(self.core.runtime.handle(), &text, &channel)
            {
                self.compat_message = text;
                self.notice = error;
            } else {
                self.notice.clear();
            }
        }
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Enter para enviar")
                    .color(theme.muted)
                    .small(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let count = self.compat_message.chars().count();
                let color = if count > wire::MAX_MESSAGE {
                    style::ERROR
                } else {
                    theme.muted
                };
                ui.label(
                    RichText::new(format!("{count}/{}", wire::MAX_MESSAGE))
                        .color(color)
                        .small(),
                );
            });
        });
        if !self.notice.is_empty() {
            ui.colored_label(style::ERROR, &self.notice);
        }
        if let Some(status) = file_status
            && !status.is_empty()
        {
            ui.label(RichText::new(status).color(theme.muted).small());
        }
    }

    fn group_rail(&mut self, ui: &mut egui::Ui, theme: &Theme) {
        ui.vertical_centered(|ui| {
            if Icon::Lira
                .button_selected(
                    ui,
                    "Amizades",
                    44.0,
                    false,
                    self.friends && self.lira_screen.is_none(),
                    theme,
                )
                .clicked()
            {
                self.open_friends(None);
            }
            if Icon::Globe
                .button_selected(
                    ui,
                    "Salas disponíveis",
                    44.0,
                    false,
                    self.lira_screen == Some(LiraScreen::Rooms),
                    theme,
                )
                .clicked()
            {
                self.open_lira_screen(LiraScreen::Rooms);
            }
            if Icon::People
                .button_selected(
                    ui,
                    "Amigos do Lira",
                    44.0,
                    false,
                    self.lira_screen == Some(LiraScreen::Friends),
                    theme,
                )
                .clicked()
            {
                self.open_lira_screen(LiraScreen::Friends);
            }
            theme.rule(ui);
            if self.compact_layout {
                let label = if self.compact_channels_open {
                    "Ocultar canais"
                } else {
                    "Mostrar canais"
                };
                if Icon::Channels
                    .button(ui, label, 44.0, false, theme)
                    .clicked()
                {
                    self.compact_channels_open = !self.compact_channels_open;
                }
                theme.rule(ui);
            }
            for group in self.snapshot.groups.clone() {
                let selected =
                    !self.friends && self.lira_screen.is_none() && group.code == self.group;
                let fill = if selected {
                    theme.accent
                } else {
                    style::CONTROL
                };
                let ink = if selected { style::RAIL } else { theme.accent };
                let response = ui
                    .push_id(&group.code, |ui| {
                        ui.add_sized(
                            [44.0, 44.0],
                            egui::Button::new(
                                RichText::new(style::initials(&group.name))
                                    .font(style::pixel(19.0))
                                    .color(ink),
                            )
                            .fill(fill)
                            .corner_radius(22)
                            .stroke(egui::Stroke::new(1.0_f32, theme.rule)),
                        )
                    })
                    .inner;
                response.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::Button,
                        true,
                        selected,
                        &group.name,
                    )
                });
                context::menu(ui, &response, |ui| {
                    ui.label(&group.name);
                    if ui.button("Abrir grupo").clicked() {
                        self.select(group.code.clone(), wire::GENERAL_CHANNEL.into());
                        context::close(ui);
                    }
                    if ui.button("Copiar convite").clicked() {
                        match self
                            .core
                            .ask(|reply| Command::CopyInvite(group.code.clone(), reply))
                        {
                            Ok(Some(link)) => ui.ctx().copy_text(link),
                            Ok(None) => self.notice = "Convite indisponível.".into(),
                            Err(error) => self.notice = error,
                        }
                        context::close(ui);
                    }
                    if ui.button("Criar canal").clicked() {
                        self.select(group.code.clone(), wire::GENERAL_CHANNEL.into());
                        self.dialog = Some(Dialog::Channel(String::new()));
                        if self.compact_layout {
                            self.compact_channels_open = true;
                        }
                        context::close(ui);
                    }
                    if ui.button("Ver participantes").clicked() {
                        self.select(group.code.clone(), wire::GENERAL_CHANNEL.into());
                        self.show_people = true;
                        if self.compact_layout {
                            self.compact_channels_open = true;
                        }
                        context::close(ui);
                    }
                    if ui.button("Conexão P2P").clicked() {
                        self.select(group.code.clone(), wire::GENERAL_CHANNEL.into());
                        self.p2p = true;
                        context::close(ui);
                    }
                    ui.separator();
                    if ui.button("Sair do grupo").clicked() {
                        self.dialog = Some(Dialog::LeaveGroup {
                            code: group.code.clone(),
                            name: group.name.clone(),
                        });
                        context::close(ui);
                    }
                });
                if response.on_hover_text(&group.name).clicked() {
                    let channel = if self.group == group.code {
                        self.channel.clone()
                    } else {
                        wire::GENERAL_CHANNEL.into()
                    };
                    self.select(group.code, channel);
                }
            }
            if self.compat.active() {
                theme.rule(ui);
                let selected = self.show_compat;
                let fill = if selected {
                    theme.accent
                } else {
                    style::CONTROL
                };
                let ink = if selected { style::RAIL } else { theme.accent };
                let response = ui.add_sized(
                    [44.0, 44.0],
                    egui::Button::new(RichText::new("LN").font(style::pixel(17.0)).color(ink))
                        .fill(fill)
                        .corner_radius(22)
                        .stroke(egui::Stroke::new(1.0_f32, theme.rule)),
                );
                response.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::Button,
                        true,
                        selected,
                        "Sala do Lira normal",
                    )
                });
                if response.on_hover_text("Sala do Lira normal").clicked() {
                    self.clear_lira_screen();
                    self.show_compat = true;
                    self.friends = false;
                    self.friend = None;
                }
            }
            theme.rule(ui);
            for (icon, label, joining) in [
                (Icon::Plus, "Criar grupo", false),
                (Icon::Join, "Entrar com convite", true),
            ] {
                if icon.button(ui, label, 40.0, true, theme).clicked() {
                    self.notice.clear();
                    self.dialog = Some(Dialog::Group {
                        name: String::new(),
                        code: String::new(),
                        joining,
                    });
                }
            }
        });
    }

    fn channels_content(&mut self, ui: &mut egui::Ui, theme: &Theme) {
        egui::Panel::top("group_header")
            .exact_size(59.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(style::panel(style::SIDEBAR, 14, 0))
            .show_inside(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    let group_name = self
                        .snapshot
                        .groups
                        .iter()
                        .find(|group| group.code == self.group)
                        .map_or(self.group.as_str(), |group| &group.name);
                    let title = if self.lira_screen.is_some() {
                        "Lira normal"
                    } else if self.show_compat {
                        "Lira normal"
                    } else if self.friends {
                        "Amizades"
                    } else {
                        group_name
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(title)
                                .font(style::pixel(23.0))
                                .color(theme.accent),
                        )
                        .truncate(),
                    );
                });
            });
        theme.rule(ui);
        egui::ScrollArea::vertical().show(ui, |ui| {
            style::panel(style::SIDEBAR, 12, 8).show(ui, |ui| self.sidebar(ui, theme));
        });
    }

    fn sidebar(&mut self, ui: &mut egui::Ui, theme: &Theme) {
        if let Some(screen) = self.lira_screen {
            for (label, target) in [
                ("Salas disponíveis", LiraScreen::Rooms),
                ("Amigos do Lira", LiraScreen::Friends),
            ] {
                let selected = screen == target;
                if ui
                    .add_sized(
                        [ui.available_width(), 36.0],
                        egui::Button::new(label)
                            .frame_when_inactive(selected)
                            .selected(selected),
                    )
                    .clicked()
                {
                    self.open_lira_screen(target);
                }
            }
            ui.add_space(6.0);
            theme.rule(ui);
            ui.label(
                RichText::new("Seu código de amigo")
                    .color(theme.muted)
                    .size(11.0),
            );
            ui.label(
                RichText::new(self.social_lira.user_id())
                    .monospace()
                    .small(),
            );
            if ui.small_button("Copiar código").clicked() {
                ui.ctx().copy_text(self.social_lira.user_id().to_string());
            }
            ui.add_space(6.0);
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Salas públicas e amigos do Lira normal, sem mapa 2D. A conta fica em Configurações.",
                    )
                    .small()
                    .color(theme.muted),
                )
                .wrap(),
            );
            return;
        }
        if self.show_compat {
            self.compat_sidebar(ui, theme);
            return;
        }
        if self.friends {
            self.friends_list(ui);
            return;
        }
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Canais de texto")
                    .color(theme.muted)
                    .size(11.0),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if Icon::Plus
                    .button(ui, "Criar canal", 30.0, false, theme)
                    .clicked()
                {
                    self.notice.clear();
                    self.dialog = Some(Dialog::Channel(String::new()));
                }
            });
        });
        for channel in self.snapshot.channels.clone() {
            let response = ui
                .push_id(&channel, |ui| {
                    ui.add_sized(
                        [ui.available_width(), 34.0],
                        egui::Button::new(format!("# {channel}"))
                            .truncate()
                            .frame_when_inactive(channel == self.channel)
                            .selected(channel == self.channel),
                    )
                })
                .inner;
            context::menu(ui, &response, |ui| {
                if ui.button("Abrir canal").clicked() {
                    self.select(self.group.clone(), channel.clone());
                    context::close(ui);
                }
                if ui.button("Copiar nome do canal").clicked() {
                    ui.ctx().copy_text(format!("#{channel}"));
                    context::close(ui);
                }
                if ui.button("Criar canal").clicked() {
                    self.dialog = Some(Dialog::Channel(String::new()));
                    context::close(ui);
                }
            });
            if response.clicked() {
                self.select(self.group.clone(), channel.clone());
            }
            for member in &self.snapshot.call_members {
                if member.channel == channel {
                    ui.horizontal(|ui| {
                        ui.add_space(12.0);
                        style::avatar(ui, &member.name, 21.0, theme);
                        let label = ui.add(egui::Label::new(&member.name).truncate());
                        let initial = member.name.chars().next().unwrap_or('?');
                        label.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::WidgetType::Label,
                                true,
                                format!("[{initial}] {}", member.name),
                            )
                        });
                    });
                }
            }
        }
        ui.add_space(6.0);
        theme.rule(ui);
        ui.label(RichText::new("Convite do grupo").color(theme.muted).small());
        if ui.button("Copiar convite").clicked() {
            match self
                .core
                .ask(|reply| Command::CopyInvite(self.group.clone(), reply))
            {
                Ok(Some(link)) => ui.ctx().copy_text(link),
                Ok(None) => self.notice = "Convite indisponível.".into(),
                Err(error) => self.notice = error,
            }
        }
        if ui
            .add(egui::Button::new("Conexão P2P").frame(false))
            .clicked()
        {
            self.p2p = !self.p2p;
        }
        if self.p2p {
            if let Some(status) = self.snapshot.internet_status {
                ui.label(status);
                if status.contains("acesso externo não confirmado") {
                    ui.label("A internet pode exigir outro participante acessível ou um relay.");
                }
            }
            for address in &self.snapshot.addresses {
                if ui
                    .add_sized(
                        [ui.available_width(), 30.0],
                        egui::Button::new(address).truncate(),
                    )
                    .on_hover_text(address)
                    .clicked()
                {
                    ui.ctx().copy_text(address.clone());
                }
            }
        }
        if self.show_people {
            theme.rule(ui);
            self.people(ui);
        }
    }

    fn profile_dock(&mut self, ui: &mut egui::Ui, theme: &Theme) {
        let mut edit = false;
        let mut tab = 0u8;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            let name = &self.snapshot.local.name;
            let image = self.own_avatar.image(
                ui.ctx(),
                self.social
                    .as_ref()
                    .and_then(|view| view.profile.avatar.as_ref()),
            );
            avatar::Image::show(ui, image, name, 30.0, theme);
            let controls_width = 3.0 * 30.0 + 2.0 * 16.0 + 5.0 * ui.spacing().item_spacing.x;
            ui.allocate_ui_with_layout(
                egui::vec2((ui.available_width() - controls_width).max(24.0), 32.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.spacing_mut().interact_size.y = 17.0;
                    ui.spacing_mut().button_padding = egui::Vec2::ZERO;
                    let response = ui
                        .add(
                            egui::Button::new(RichText::new(name).font(style::pixel(18.0)))
                                .truncate()
                                .frame(false),
                        )
                        .on_hover_text("Editar perfil");
                    edit = response.clicked();
                    context::menu(ui, &response, |ui| {
                        if ui.button("Editar perfil").clicked() {
                            edit = true;
                            context::close(ui);
                        }
                        if ui.button("Configurar áudio").clicked() {
                            edit = true;
                            tab = 1;
                            context::close(ui);
                        }
                        if ui.button("Conta do Lira").clicked() {
                            edit = true;
                            tab = 2;
                            context::close(ui);
                        }
                        if ui.button("Copiar meu nome").clicked() {
                            ui.ctx().copy_text(name.clone());
                            context::close(ui);
                        }
                    });
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "• {}",
                                lira_clean::lira_compat::friends::profile_status(
                                    self.social_lira.profile_payload()
                                )
                                .1
                            ))
                            .color(style::ONLINE)
                            .small(),
                        )
                        .truncate(),
                    );
                },
            );

            let mic_muted = if self.show_compat {
                self.compat_mic.is_none()
            } else {
                self.microphone.is_none()
            };
            let mic_label = if mic_muted {
                "Ativar microfone"
            } else {
                "Silenciar microfone"
            };
            if ui
                .add_enabled_ui(self.call.is_some() || self.show_compat, |ui| {
                    Icon::Microphone(mic_muted).dock_button(ui, mic_label, theme)
                })
                .inner
                .clicked()
            {
                if self.show_compat {
                    if mic_muted {
                        self.start_compat_mic();
                    } else {
                        self.stop_compat_mic();
                    }
                } else if mic_muted {
                    self.start_mic();
                } else {
                    self.stop_mic();
                }
            }
            self.dock_devices(ui, theme, true);

            let output_muted = self.output_muted.load(Relaxed);
            let output_label = if output_muted {
                "Ativar áudio"
            } else {
                "Desativar áudio"
            };
            if Icon::Headphones(output_muted)
                .dock_button(ui, output_label, theme)
                .clicked()
            {
                self.output_muted.store(!output_muted, Relaxed);
            }
            self.dock_devices(ui, theme, false);

            edit |= Icon::Settings
                .dock_button(ui, "Editar perfil", theme)
                .clicked();
        });
        if edit && let Some(view) = &self.social {
            self.notice.clear();
            self.dialog = Some(Dialog::Profile {
                profile: view.profile.clone(),
                tab,
            });
            self.refresh_devices();
        }
    }

    fn refresh_devices(&mut self) {
        (self.inputs, self.outputs) = if self.fixture {
            (
                vec![
                    ("fixture-input".into(), "Microfone de teste".into()),
                    (
                        audio::STEREO_FIXTURE.into(),
                        "Microfone estéreo de teste".into(),
                    ),
                    (audio::VOICE_FIXTURE.into(), "Voz baixa de teste".into()),
                ],
                vec![("fixture-output".into(), "Headset de teste".into())],
            )
        } else {
            audio::devices()
        };
    }

    fn dock_devices(&mut self, ui: &mut egui::Ui, theme: &Theme, input: bool) {
        let (button, title) = if input {
            ("Selecionar microfone", "Entrada de áudio")
        } else {
            ("Selecionar saída de áudio", "Saída de áudio")
        };
        let response = ui
            .add_enabled_ui(self.social.is_some(), |ui| {
                Icon::Chevron.dock_button(ui, button, theme)
            })
            .inner;
        if response.clicked() {
            self.refresh_devices();
        }
        let choice = egui::Popup::menu(&response)
            .anchor(ui.max_rect().left_top())
            .align(egui::RectAlign::TOP_START)
            .gap(12.0)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                let audio = &self.social.as_ref()?.profile.audio;
                let (devices, id) = if input {
                    (&self.inputs, &audio.input)
                } else {
                    (&self.outputs, &audio.output)
                };
                ui.set_width(235.0);
                ui.label(RichText::new(title).strong());
                ui.separator();
                egui::ScrollArea::vertical()
                    .max_height(220.0)
                    .show(ui, |ui| device_options(ui, devices, id))
                    .inner
            })
            .and_then(|popup| popup.inner);
        if let Some((id, label)) = choice {
            self.save_dock_device(input, id, label);
        }
    }

    fn save_dock_device(&mut self, input: bool, id: String, label: String) {
        let Some(view) = &self.social else { return };
        let mut profile = view.profile.clone();
        let audio = &mut profile.audio;
        let (selected, name) = if input {
            (&mut audio.input, &mut audio.input_label)
        } else {
            (&mut audio.output, &mut audio.output_label)
        };
        if *selected == id && *name == label {
            return;
        }
        let changed = *selected != id;
        *selected = id;
        *name = label;
        let restart_mic = changed && self.microphone.is_some() && (input || audio.echo);
        let result = self
            .core
            .action(|reply| Command::SaveProfile(profile.clone(), reply));
        if self.report(result) {
            if let Some(view) = &mut self.social {
                view.profile = profile;
            }
            if restart_mic {
                self.stop_mic();
                self.start_mic();
            }
            if changed && !input && self.call.is_some() {
                self.start_playback(false);
            }
        }
    }

    fn friends_list(&mut self, ui: &mut egui::Ui) {
        let Some(view) = &self.social else { return };
        let mut select = None;
        for contact in &view.contacts {
            match contact.relationship {
                Relationship::Incoming => {
                    if ui
                        .button(format!("Aceitar {}", contact.card.name))
                        .clicked()
                    {
                        self.core.background(
                            social::Action::Accept {
                                peer: contact.id.clone(),
                            },
                            self.action_results.clone(),
                        );
                    }
                }
                Relationship::Outgoing => {
                    ui.label(format!("Convite para {}", contact.card.name));
                }
                Relationship::Friend => {
                    let presence = if contact.in_call {
                        "Em chamada"
                    } else if contact.online {
                        "Online"
                    } else {
                        "Offline"
                    };
                    let response = ui.add(
                        egui::Button::new(format!("{} · {presence}", contact.card.name))
                            .selected(self.friend.as_ref() == Some(&contact.id)),
                    );
                    if response.clicked() {
                        select = Some(contact.id.clone());
                    }
                    context::menu(ui, &response, |ui| {
                        if ui.button("Abrir conversa").clicked() {
                            select = Some(contact.id.clone());
                            context::close(ui);
                        }
                        if ui.button("Copiar nome").clicked() {
                            ui.ctx().copy_text(contact.card.name.clone());
                            context::close(ui);
                        }
                    });
                }
            }
        }
        if let Some(peer) = select {
            self.open_friends(Some(peer));
        }
    }

    fn people(&mut self, ui: &mut egui::Ui) {
        ui.heading("Usuários");
        ui.small("A chamada da sala dispensa amizade.");
        ui.label(format!("{} (você)", self.snapshot.local.name));
        let mut conversation = None;
        for member in &self.snapshot.members {
            if member.id == self.snapshot.local.id {
                continue;
            }
            let contact = self
                .social
                .as_ref()
                .is_some_and(|view| view.contacts.iter().any(|contact| contact.id == member.id));
            let response = ui.add(
                egui::Label::new(&member.name)
                    .selectable(false)
                    .sense(egui::Sense::click()),
            );
            let mut invite = !contact
                && ui
                    .small_button(format!("Adicionar {}", member.name))
                    .on_hover_text("Enviar solicitação de amizade")
                    .clicked();
            context::menu(ui, &response, |ui| {
                if ui.button("Copiar nome").clicked() {
                    ui.ctx().copy_text(member.name.clone());
                    context::close(ui);
                }
                let friend = self.social.as_ref().is_some_and(|view| {
                    view.contacts.iter().any(|entry| {
                        entry.id == member.id && entry.relationship == Relationship::Friend
                    })
                });
                if friend && ui.button("Abrir conversa").clicked() {
                    conversation = Some(member.id.clone());
                    context::close(ui);
                }
                if !contact && ui.button("Enviar solicitação de amizade").clicked() {
                    invite = true;
                    context::close(ui);
                }
            });
            if invite {
                self.core.background(
                    social::Action::Invite {
                        peer: member.id.clone(),
                    },
                    self.action_results.clone(),
                );
            }
        }
        if let Some(peer) = conversation {
            self.open_friends(Some(peer));
        }
    }

    fn center(&mut self, ui: &mut egui::Ui, theme: &Theme, frame: &eframe::Frame) {
        if let Some(screen) = self.lira_screen {
            let runtime = self.core.runtime.handle().clone();
            let my_name = self.snapshot.local.name.clone();
            let participants: Vec<(String, Option<String>)> = self
                .compat
                .state()
                .roster
                .iter()
                .map(|player| (player.name.clone(), player.game_id.clone()))
                .collect();
            let mut action = None;
            match screen {
                LiraScreen::Rooms => {
                    style::panel(style::CHAT, 18, 14).show(ui, |ui| {
                        action = self.social_lira.render_rooms(ui, theme);
                    });
                }
                LiraScreen::Friends => {
                    self.social_lira
                        .render_friends(ui, theme, &runtime, &my_name, &participants);
                }
            }
            if let Some(action) = action {
                match action {
                    lira_social::Action::JoinParsed(invite) => {
                        self.join_compat_parsed(invite);
                    }
                    lira_social::Action::JoinInvite(invite) => {
                        self.join_compat(&invite);
                    }
                }
            }
            return;
        }
        if self.show_compat {
            self.compat_center(ui, theme, Some(frame));
            return;
        }
        let contact = self.friend.as_ref().and_then(|peer| {
            self.social
                .as_ref()?
                .contacts
                .iter()
                .find(|contact| &contact.id == peer)
        });
        let card = contact.map(|contact| contact.card.clone());
        let friend_avatar = self.friend_avatar.image(
            ui.ctx(),
            contact.and_then(|contact| contact.avatar.as_ref()),
        );
        let title = if self.friends {
            card.as_ref()
                .map_or_else(|| "Amizades".to_owned(), |card| card.name.clone())
        } else {
            format!("# {}", self.channel)
        };
        let compact_center = ui.available_width() < 380.0;
        let pad = if compact_center { 12 } else { 20 };
        egui::Panel::top("chat_header")
            .exact_size(59.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(style::panel(style::CHAT, pad, 0))
            .show_inside(ui, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.updater.button(ui);
                    let logs_label = if compact_center {
                        "Logs"
                    } else {
                        "Enviar logs"
                    };
                    if ui
                        .button(logs_label)
                        .on_hover_text("Reportar um problema com os logs do Nativo")
                        .clicked()
                    {
                        self.report_panel.open = true;
                    }
                    let label = format!("Tema · {}", theme.name);
                    if Icon::Theme(self.theme)
                        .button(ui, &label, 38.0, true, theme)
                        .clicked()
                    {
                        self.theme = (self.theme + 1) % THEMES.len();
                        THEMES[self.theme].apply(ui.ctx());
                    }
                    if !self.friends
                        && Icon::People
                            .button(ui, "Usuários do grupo", 38.0, false, theme)
                            .clicked()
                    {
                        self.show_people = !self.show_people;
                        if self.compact_layout && self.show_people {
                            self.compact_channels_open = true;
                        }
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        if card.is_some() {
                            avatar::Image::show(ui, friend_avatar, &title, 32.0, theme);
                        }
                        ui.add(
                            egui::Label::new(RichText::new(&title).font(style::pixel(29.0)))
                                .truncate(),
                        );
                    });
                });
            });
        theme.rule(ui);
        if self.friends && self.friend.is_none() {
            style::empty(
                ui,
                "Suas amizades",
                "Escolha um amigo para conversar.",
                Icon::People,
                theme,
            );
            return;
        }
        let name = card.as_ref().map(|card| card.name.as_str());
        if let Some(card) = &card
            && !card.bio.is_empty()
        {
            ui.label(RichText::new(&card.bio).color(theme.muted));
        }
        self.call_ui(ui, theme);
        theme.rule(ui);
        egui::Panel::bottom("composer")
            .resizable(false)
            .show_separator_line(false)
            .frame(style::panel(style::CHAT, pad, 12))
            .show_inside(ui, |ui| self.composer(ui, name, theme, frame));
        let messages_empty = if self.friends {
            self.social
                .as_ref()
                .is_none_or(|view| view.messages.is_empty())
        } else {
            self.snapshot.messages.is_empty()
        };
        if messages_empty {
            style::empty(
                ui,
                "Ainda sem mensagens",
                "Dê um oi para começar a conversa.",
                Icon::Chat,
                theme,
            );
            return;
        }
        let own_avatar = self.own_avatar.image(
            ui.ctx(),
            self.social
                .as_ref()
                .and_then(|view| view.profile.avatar.as_ref()),
        );
        let mut download = None;
        let can_download = self.file_job.is_none();
        egui::ScrollArea::vertical()
            .id_salt("messages")
            .stick_to_bottom(true)
            .show(ui, |ui| {
                style::panel(style::CHAT, pad, 12).show(ui, |ui| {
                    if self.friends {
                        if let (Some(view), Some(peer)) = (&self.social, &self.friend) {
                            for message in &view.messages {
                                let sender = if message.mine {
                                    &view.profile.card.name
                                } else {
                                    name.unwrap_or("Amigo")
                                };
                                let image = if message.mine {
                                    own_avatar
                                } else {
                                    friend_avatar
                                };
                                if let Some(attachment) = ui
                                    .push_id(("dm-message", message.sequence), |ui| {
                                        Self::message_row(
                                            ui,
                                            sender,
                                            &message.content,
                                            false,
                                            image,
                                            theme,
                                            can_download,
                                        )
                                    })
                                    .inner
                                {
                                    let author = if message.mine { &view.local } else { peer };
                                    download = Some((author.clone(), attachment));
                                }
                            }
                        }
                    } else {
                        for message in &self.snapshot.messages {
                            if let Some(attachment) = ui
                                .push_id(("group-message", message.sequence), |ui| {
                                    Self::message_row(
                                        ui,
                                        &message.author.name,
                                        &message.content,
                                        message.local_only,
                                        own_avatar.filter(|_| {
                                            message.author.id == self.snapshot.local.id
                                        }),
                                        theme,
                                        can_download,
                                    )
                                })
                                .inner
                            {
                                download = Some((message.author.id.clone(), attachment));
                            }
                        }
                    }
                });
            });
        if let Some((author, attachment)) = download {
            self.save_attachment(frame, &author, attachment);
        }
    }

    fn composer(
        &mut self,
        ui: &mut egui::Ui,
        friend: Option<&str>,
        theme: &Theme,
        frame: &eframe::Frame,
    ) {
        theme.rule(ui);
        let prompt = friend.map_or_else(
            || format!("Mensagem em #{}", self.channel),
            |name| format!("Mensagem para {name}"),
        );
        let mut send = false;
        ui.horizontal(|ui| {
            if ui
                .add_enabled_ui(self.file_job.is_none(), |ui| {
                    Icon::Plus.button(ui, "Enviar arquivo", 38.0, false, theme)
                })
                .inner
                .clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .set_parent(frame)
                    .set_title("Escolher arquivo do chat")
                    .pick_file()
            {
                self.attach(vec![path]);
            }
            let width = (ui.available_width() - 48.0).max(40.0);
            let entry = edit(ui, "Mensagem", &mut self.message, false, |editor| {
                editor
                    .hint_text(&prompt)
                    .desired_width(width)
                    .margin(egui::Margin::symmetric(10, 10))
            });
            send = entry.lost_focus()
                && ui.input(|input| input.key_pressed(egui::Key::Enter))
                && !context::blocks_send(ui.ctx());
            let valid = wire::chat_text(&self.message).is_ok();
            send |= ui
                .add_enabled_ui(valid, |ui| {
                    Icon::Send
                        .button(ui, "Enviar mensagem", 38.0, false, theme)
                        .clicked()
                })
                .inner;
            send &= valid;
        });
        if send {
            self.send_text();
        }
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Enter para enviar")
                    .color(theme.muted)
                    .small(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let count = self.message.chars().count();
                let color = if count > wire::MAX_MESSAGE {
                    style::ERROR
                } else {
                    theme.muted
                };
                ui.label(
                    RichText::new(format!("{count}/{}", wire::MAX_MESSAGE))
                        .color(color)
                        .small(),
                );
            });
        });
        if !self.notice.is_empty() {
            ui.colored_label(style::ERROR, &self.notice);
        }
        if !self.file_status.is_empty() {
            ui.small(self.file_status);
        }
    }

    fn message_row(
        ui: &mut egui::Ui,
        sender: &str,
        content: &wire::Content,
        local: bool,
        image: Option<avatar::Image>,
        theme: &Theme,
        can_download: bool,
    ) -> Option<wire::Attachment> {
        let mut download = None;
        let mut text_response = None;
        let row = ui.horizontal_top(|ui| {
            avatar::Image::show(ui, image, sender, 32.0, theme);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.label(
                    RichText::new(sender)
                        .font(style::pixel(18.0))
                        .color(theme.accent),
                );
                let text = &content.text;
                if !text.is_empty() {
                    let response = ui.add(egui::Label::new(text).sense(egui::Sense::click()));
                    response.widget_info(|| {
                        egui::WidgetInfo::labeled(
                            egui::WidgetType::Label,
                            true,
                            format!("{sender}: {text}"),
                        )
                    });
                    text_response = Some(response);
                    for token in text.split_whitespace() {
                        let link = token
                            .trim_matches(['(', ')', '[', ']', '<', '>', '"', '.', ',', ';', '!']);
                        if (link.starts_with("https://") || link.starts_with("http://"))
                            && let Ok(url) = url::Url::parse(link)
                        {
                            let response = ui.hyperlink_to(link, url.as_str());
                            context::menu(ui, &response, |ui| {
                                if ui.button("Abrir link").clicked() {
                                    ui.ctx().open_url(egui::OpenUrl::new_tab(url.as_str()));
                                    context::close(ui);
                                }
                                if ui.button("Copiar endereço do link").clicked() {
                                    ui.ctx().copy_text(url.to_string());
                                    context::close(ui);
                                }
                            });
                        }
                    }
                }
                if let Some(attachment) = &content.attachment {
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(
                                can_download,
                                egui::Button::new(format!("Salvar {}", attachment.name)).truncate(),
                            )
                            .clicked()
                        {
                            download = Some(attachment.clone());
                        }
                        ui.small(format!("{} KB", attachment.size.div_ceil(1024)));
                    });
                }
                if local {
                    ui.label(RichText::new("Só neste nó").small().color(theme.muted));
                }
            });
        });
        let mut show_menu = |ui: &mut egui::Ui| {
            if ui
                .add_enabled(
                    !content.text.is_empty(),
                    egui::Button::new("Copiar mensagem"),
                )
                .clicked()
            {
                ui.ctx().copy_text(content.text.clone());
                context::close(ui);
            }
            if let Some(attachment) = &content.attachment {
                if ui.button("Copiar nome do arquivo").clicked() {
                    ui.ctx().copy_text(attachment.name.clone());
                    context::close(ui);
                }
                if ui
                    .add_enabled(can_download, egui::Button::new("Salvar anexo"))
                    .clicked()
                {
                    download = Some(attachment.clone());
                    context::close(ui);
                }
            }
        };
        if let Some(response) = text_response {
            context::menu(ui, &response, &mut show_menu);
        }
        context::menu(ui, &row.response, show_menu);
        ui.add_space(6.0);
        download
    }

    fn call_ui(&mut self, ui: &mut egui::Ui, theme: &Theme) {
        let pad = if ui.available_width() < 380.0 { 12 } else { 20 };
        style::panel(style::CHAT, pad, 8).show(ui, |ui| self.call_controls(ui, theme));
        if self.call.is_some()
            && !self.friends
            && self.snapshot.internet_status.is_some()
            && self
                .media
                .peers()
                .iter()
                .any(|peer| peer.waiting_for_live.load(Relaxed))
        {
            ui.label("Aguardando capacidade da live");
        }
    }

    fn sync_fullscreen_viewport(&mut self, ctx: &egui::Context, active: bool) {
        if self.fullscreen_active != active {
            self.fullscreen_active = active;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(active));
        }
    }

    fn process_call_video(&mut self, ctx: &egui::Context) {
        let peers = self.media.peers();
        self.pictures
            .retain(|id, _| peers.iter().any(|peer| &peer.person.id == id));
        self.decoders
            .retain(|id, _| peers.iter().any(|peer| &peer.person.id == id));
        for peer in &peers {
            let watching = peer.watching();
            let (sharing, picture) = {
                let Ok(mut incoming) = peer.incoming.lock() else {
                    continue;
                };
                (
                    incoming.sharing,
                    if incoming.sharing && watching {
                        incoming.take_picture()
                    } else {
                        None
                    },
                )
            };
            if !sharing || !watching {
                self.pictures.remove(&peer.person.id);
                self.decoders.remove(&peer.person.id);
                continue;
            }
            let mut decoded = None;
            if let Some(packet) = picture {
                if let Some(frame) = AvcPicture::read(&packet) {
                    if self
                        .decoders
                        .get(&peer.person.id)
                        .is_none_or(|decoder| !decoder.accepts(&frame))
                    {
                        self.decoders.remove(&peer.person.id);
                        if frame.keyframe
                            && let Some(decoder) = if frame.temporal_layer.is_some() {
                                avc::Decoder::new_svc(frame.width, frame.height)
                            } else {
                                avc::Decoder::new(frame.width, frame.height)
                            }
                        {
                            self.decoders.insert(peer.person.id.clone(), decoder);
                        }
                    }
                    if self
                        .decoders
                        .get(&peer.person.id)
                        .is_none_or(|decoder| !decoder.submit(&frame))
                        && let Ok(mut incoming) = peer.incoming.lock()
                    {
                        incoming.invalidate_video();
                    }
                } else {
                    self.decoders.remove(&peer.person.id);
                    decoded = video::decode(packet).map(|image| (image, 0));
                }
            }
            if let Some(decoder) = self.decoders.get(&peer.person.id) {
                match decoder.picture() {
                    Ok(image) => decoded = image.map(|image| (image, decoder.codec())),
                    Err(_) => {
                        self.decoders.remove(&peer.person.id);
                        if let Ok(mut incoming) = peer.incoming.lock() {
                            incoming.invalidate_video();
                        }
                    }
                }
            }
            if let Some((image, h264)) = decoded {
                if let Some((texture, codec)) = self.pictures.get_mut(&peer.person.id) {
                    texture.set(image, TextureOptions::LINEAR);
                    *codec = h264;
                } else {
                    self.pictures.insert(
                        peer.person.id.clone(),
                        (
                            ctx.load_texture(&peer.person.id, image, TextureOptions::LINEAR),
                            h264,
                        ),
                    );
                }
            }
        }
        if let Some(active) = &self.fullscreen_peer {
            let valid = peers.iter().any(|peer| {
                &peer.person.id == active
                    && peer.watching()
                    && peer.incoming.lock().is_ok_and(|incoming| incoming.sharing)
            });
            if !valid {
                self.fullscreen_peer = None;
            }
        }
        if let Some(info_id) = &self.picture_info {
            let valid = peers.iter().any(|peer| {
                &peer.person.id == info_id
                    && peer.watching()
                    && self.pictures.contains_key(&peer.person.id)
            });
            if !valid {
                self.picture_info = None;
            }
        }
    }

    fn render_peer_stats(
        ui: &mut egui::Ui,
        peer: &lira_clean::media::Peer,
        texture: &TextureHandle,
        h264: u8,
        rates: (usize, usize),
        common_clock: bool,
        datagram: bool,
    ) {
        let [width, height] = texture.size();
        let codec = match h264 {
            2 => "VP9 SVC",
            1 => "H.264 High",
            _ => "JPEG",
        };
        ui.group(|ui| {
            ui.strong("Estatísticas da transmissão");
            if h264 == 2 {
                ui.small(
                    if peer
                        .incoming
                        .lock()
                        .is_ok_and(|incoming| incoming.receiving_enhancement())
                    {
                        "Camadas temporais: base + adicional"
                    } else {
                        "Camadas temporais: base"
                    },
                );
            }
            ui.label(format!(
                "{codec} · {width} × {height} · {} FPS · {} kbps recebidos",
                rates.0,
                rates.1 * 8 / 1000
            ));
            ui.small(if peer.waiting_for_live.load(Relaxed) {
                "Reconectando à transmissão"
            } else if peer.online.load(Relaxed) {
                "Chamada conectada"
            } else {
                "Reconectando à chamada"
            });
            if common_clock {
                ui.small("Relógio comum de áudio e vídeo");
            }
            ui.small(if datagram {
                "DataChannel · sem retransmissão"
            } else {
                "Stream de compatibilidade"
            });
            if peer
                .incoming
                .lock()
                .is_ok_and(|incoming| incoming.waiting_for_keyframe())
            {
                ui.small("Aguardando quadro-chave");
            }
        });
    }

    fn fullscreen_live_view(&mut self, ui: &mut egui::Ui, peer_id: &str) -> bool {
        let peers = self.media.peers();
        let Some(peer) = peers.into_iter().find(|peer| peer.person.id == peer_id) else {
            return false;
        };
        let (sharing, rates, window_level, common_clock, datagram) = {
            let Ok(incoming) = peer.incoming.lock() else {
                return false;
            };
            (
                incoming.sharing,
                incoming.picture_rates(),
                incoming.window_level,
                incoming.screen_uses_common_clock(),
                incoming.screen_datagram,
            )
        };
        if !sharing || !peer.watching() {
            return false;
        }
        self.media.set_video_detail(&peer.person.id, true);
        if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.fullscreen_peer = None;
            return false;
        }
        self.sync_fullscreen_viewport(ui.ctx(), true);
        egui::CentralPanel::default()
            .frame(style::panel(style::RAIL, 14, 10))
            .show_inside(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(format!("Tela de {}", peer.person.name));
                    let expanded = self.picture_info.as_ref() == Some(&peer.person.id);
                    if ui
                        .add(egui::Button::new("i").selected(expanded))
                        .on_hover_text("Estatísticas da transmissão")
                        .clicked()
                    {
                        self.picture_info = if expanded {
                            None
                        } else {
                            Some(peer.person.id.clone())
                        };
                    }
                    if ui.button("Sair da tela cheia").clicked() {
                        self.fullscreen_peer = None;
                        ui.ctx().request_repaint();
                    }
                    if ui.button("Parar de assistir").clicked() {
                        self.fullscreen_peer = None;
                        if self.picture_info.as_ref() == Some(&peer.person.id) {
                            self.picture_info = None;
                        }
                        self.pictures.remove(&peer.person.id);
                        self.decoders.remove(&peer.person.id);
                        self.media.set_watching(&peer.person.id, false);
                        ui.ctx().request_repaint();
                    }
                    let mut live_vol = self.media.live_volume(&peer.person.id);
                    ui.label(RichText::new("Volume da live").small());
                    if ui
                        .add(
                            egui::Slider::new(&mut live_vol, 0..=200)
                                .suffix("%")
                                .custom_formatter(|v, _| format!("{}%", v.round() as u16)),
                        )
                        .changed()
                    {
                        self.media.set_live_volume(&peer.person.id, live_vol);
                    }
                    if window_level > 0.02 {
                        ui.small("Som da janela recebido");
                    }
                });
                if let Some((texture, h264)) = self.pictures.get(&peer.person.id) {
                    if self.picture_info.as_ref() == Some(&peer.person.id) {
                        Self::render_peer_stats(
                            ui,
                            &peer,
                            texture,
                            *h264,
                            rates,
                            common_clock,
                            datagram,
                        );
                    }
                    let available = ui.available_size();
                    ui.centered_and_justified(|ui| {
                        ui.add(egui::Image::new(texture).max_size(available));
                    });
                } else {
                    ui.centered_and_justified(|ui| {
                        ui.label("Aguardando imagem…");
                    });
                }
            });
        true
    }

    fn call_controls(&mut self, ui: &mut egui::Ui, theme: &Theme) {
        if self.call.is_none() {
            let label = if self.friends {
                "Entrar na chamada privada"
            } else {
                "Entrar na chamada"
            };
            ui.horizontal_wrapped(|ui| {
                if ui.button(label).clicked() {
                    self.join();
                }
                if !self.friends {
                    ui.label(
                        RichText::new("Chamada de voz do grupo")
                            .small()
                            .color(theme.muted),
                    );
                }
            });
            return;
        }
        let peers = self.media.peers();
        let online = peers
            .iter()
            .filter(|peer| peer.online.load(Relaxed))
            .count();
        ui.label(if online > 0 {
            format!("Chamada conectada · {online} pares")
        } else {
            "Aguardando participantes".to_owned()
        });
        if ui.button("Sair da chamada").clicked() {
            self.leave();
        }
        if self.microphone.is_none() {
            ui.small("Microfone silenciado");
        } else if self.microphone.as_ref().is_some_and(|mic| mic.active) {
            ui.small(if self.profile_audio().noise {
                "Microfone ativo com RNNoise"
            } else {
                "Microfone ativo"
            });
        }
        ui.horizontal_wrapped(|ui| {
            if self.screen.is_some() {
                if ui.button("Parar compartilhamento").clicked() {
                    self.stop_share();
                }
                if self.shared_audio.as_ref().is_some_and(|audio| audio.active) {
                    ui.label(
                        RichText::new("Som da janela ativo")
                            .small()
                            .color(style::ONLINE),
                    );
                }
            } else if ui.button("Compartilhar tela").clicked() {
                self.sources();
                self.show_share = true;
            }
        });
        if self.screen.is_some() && !self.compat_sharing {
            let size = egui::vec2(ui.available_width().min(240.0), 135.0);
            self.live_preview
                .show(ui, size, theme, self.microphone.is_some());
        }
        for peer in peers {
            let watching = peer.watching();
            let in_fullscreen = self.fullscreen_peer.as_ref() == Some(&peer.person.id);
            self.media.set_video_detail(
                &peer.person.id,
                in_fullscreen || ui.available_width() >= 480.0,
            );
            let (
                joined,
                microphone,
                voice_level,
                sharing,
                rates,
                window_level,
                common_clock,
                datagram,
            ) = {
                let Ok(incoming) = peer.incoming.lock() else {
                    continue;
                };
                (
                    incoming.joined,
                    incoming.microphone,
                    incoming.voice_level,
                    incoming.sharing,
                    incoming.picture_rates(),
                    incoming.window_level,
                    incoming.screen_uses_common_clock(),
                    incoming.screen_datagram,
                )
            };
            if joined {
                ui.push_id(("native-peer-vol", &peer.person.id), |ui| {
                    ui.horizontal(|ui| {
                        let mut vol = self.media.peer_volume(&peer.person.id);
                        ui.small(format!("Volume de {}", peer.person.name));
                        if ui
                            .add(
                                egui::Slider::new(&mut vol, 0..=200)
                                    .suffix("%")
                                    .custom_formatter(|v, _| format!("{}%", v.round() as u16)),
                            )
                            .changed()
                        {
                            self.media.set_peer_volume(&peer.person.id, vol);
                        }
                    });
                });
            }
            if joined && !microphone {
                ui.small(format!("Microfone de {} silenciado", peer.person.name));
            }
            if self.quiet && voice_level > 0.02 {
                ui.small(format!("Voz de {} recebida", peer.person.name));
            }
            if self.quiet && self.fixture && joined && microphone {
                ui.small(format!(
                    "Pico de voz de {}: {:.0}%",
                    peer.person.name,
                    voice_level * 100.0
                ));
            }
            if !sharing {
                continue;
            }
            if !watching {
                ui.group(|ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.small(format!("Tela de {}", peer.person.name));
                        if ui.button("Assistir à live").clicked() {
                            self.media.set_watching(&peer.person.id, true);
                        }
                    });
                });
                continue;
            }
            ui.horizontal_wrapped(|ui| {
                ui.small(format!("Tela de {}", peer.person.name));
                if ui
                    .button(if in_fullscreen {
                        "Sair da tela cheia"
                    } else {
                        "Tela cheia"
                    })
                    .clicked()
                {
                    self.fullscreen_peer = if in_fullscreen {
                        None
                    } else {
                        Some(peer.person.id.clone())
                    };
                }
                if ui.button("Parar de assistir").clicked() {
                    if in_fullscreen {
                        self.fullscreen_peer = None;
                    }
                    if self.picture_info.as_ref() == Some(&peer.person.id) {
                        self.picture_info = None;
                    }
                    self.pictures.remove(&peer.person.id);
                    self.decoders.remove(&peer.person.id);
                    self.media.set_watching(&peer.person.id, false);
                }
                let mut live_vol = self.media.live_volume(&peer.person.id);
                ui.small("Volume da live");
                if ui
                    .add(
                        egui::Slider::new(&mut live_vol, 0..=200)
                            .suffix("%")
                            .custom_formatter(|v, _| format!("{}%", v.round() as u16)),
                    )
                    .changed()
                {
                    self.media.set_live_volume(&peer.person.id, live_vol);
                }
            });
            if let Some((texture, h264)) = self.pictures.get(&peer.person.id) {
                let video = ui.add(
                    egui::Image::new(texture)
                        .max_width(ui.available_width())
                        .max_height(240.0),
                );
                let info = egui::Rect::from_min_size(
                    video.rect.min + egui::vec2(6.0, 6.0),
                    egui::vec2(26.0, 26.0),
                );
                let expanded = self.picture_info.as_ref() == Some(&peer.person.id);
                if ui
                    .put(info, egui::Button::new("i").selected(expanded))
                    .on_hover_text("Estatísticas da transmissão")
                    .clicked()
                {
                    self.picture_info = if expanded {
                        None
                    } else {
                        Some(peer.person.id.clone())
                    };
                }
                if expanded {
                    Self::render_peer_stats(
                        ui,
                        &peer,
                        texture,
                        *h264,
                        rates,
                        common_clock,
                        datagram,
                    );
                }
            } else {
                ui.small("Aguardando imagem…");
            }
            if window_level > 0.02 {
                ui.small("Som da janela recebido");
            }
        }
    }

    fn source_card(&self, ui: &mut egui::Ui, index: usize, width: f32, theme: &Theme) -> bool {
        let title = &self.sources[index].1;
        let selected = self.selected_source == Some(index);
        let thumb_height = 128.0;
        let height = thumb_height + 34.0;
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
        response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, title));
        let hovered = response.hovered() || response.has_focus();
        let fill = if selected || hovered {
            style::CONTROL
        } else {
            style::CHAT
        };
        let stroke = if selected {
            egui::Stroke::new(2.0_f32, theme.accent)
        } else if hovered {
            egui::Stroke::new(1.5_f32, theme.accent.gamma_multiply(0.75))
        } else {
            egui::Stroke::new(1.0_f32, theme.rule.gamma_multiply(0.65))
        };
        let painter = ui.painter();
        painter.rect(rect, 8.0, fill, stroke, StrokeKind::Inside);
        let inner = rect.shrink(6.0);
        let thumb_rect =
            egui::Rect::from_min_size(inner.min, egui::vec2(inner.width(), thumb_height));
        painter.rect_filled(thumb_rect, 6.0, style::RAIL);
        let preview = self.source_previews.get(index);
        let texture = if selected {
            self.preview_image.as_ref().or(match preview {
                Some(SourcePreview::Ready(tex)) => Some(tex),
                _ => None,
            })
        } else if let Some(SourcePreview::Ready(tex)) = preview {
            Some(tex)
        } else {
            None
        };
        if let Some(tex) = texture {
            let size = tex.size_vec2();
            if size.x > 0.0 && size.y > 0.0 {
                let scale = (thumb_rect.width() / size.x).min(thumb_rect.height() / size.y);
                let drawn = egui::vec2(size.x * scale, size.y * scale);
                let fit = egui::Rect::from_center_size(thumb_rect.center(), drawn);
                painter.image(
                    tex.id(),
                    fit,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
        } else {
            let status = if matches!(preview, Some(SourcePreview::Unavailable)) {
                "Prévia indisponível"
            } else {
                "Carregando prévia…"
            };
            painter.text(
                thumb_rect.center(),
                egui::Align2::CENTER_CENTER,
                status,
                egui::FontId::proportional(11.0),
                theme.muted,
            );
        }
        let title_rect = egui::Rect::from_min_max(
            egui::pos2(inner.left() + 2.0, thumb_rect.bottom() + 4.0),
            egui::pos2(inner.right() - 2.0, inner.bottom()),
        );
        painter.with_clip_rect(title_rect).text(
            egui::pos2(title_rect.left(), title_rect.center().y),
            egui::Align2::LEFT_CENTER,
            title,
            egui::FontId::proportional(12.0),
            if selected { theme.accent } else { theme.ink },
        );
        response.on_hover_text(title).clicked()
    }

    fn share_picker(&mut self, ctx: &egui::Context, theme: &Theme) {
        if !self.show_share || (self.call.is_none() && !self.compat_picker) {
            if self.preview.is_some()
                || self.preview_job.is_some()
                || !self.source_previews.is_empty()
            {
                self.clear_all_previews();
            }
            return;
        }
        if let Some(job) = &self.preview_job {
            job.active_windows.store(self.share_windows, Relaxed);
            while let Ok((index, image)) = job.results.try_recv() {
                if let Some(slot) = self.source_previews.get_mut(index) {
                    *slot = match image {
                        Some(image) => SourcePreview::Ready(ctx.load_texture(
                            format!("source-preview-{index}"),
                            image,
                            TextureOptions::LINEAR,
                        )),
                        None => SourcePreview::Unavailable,
                    };
                }
            }
        }
        if let Some((capture, frames)) = &self.preview {
            if capture.is_finished() {
                self.clear_preview();
                self.notice = "A fonte deixou de estar disponível.".into();
            } else if let Ok(bytes) = frames.try_recv()
                && let Some(image) = video::decode(bytes)
            {
                if let Some(texture) = &mut self.preview_image {
                    texture.set(image, TextureOptions::LINEAR);
                } else {
                    self.preview_image =
                        Some(ctx.load_texture("prévia local", image, TextureOptions::LINEAR));
                }
            }
        }
        if self
            .source_previews
            .iter()
            .any(|preview| matches!(preview, SourcePreview::Pending))
            || (self.preview.is_some() && self.preview_image.is_none())
        {
            ctx.request_repaint_after(Duration::from_millis(40));
        }
        let mut open = true;
        egui::Window::new("Compartilhar tela")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(620.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (windows, label) in [(false, "Telas"), (true, "Janelas")] {
                        if ui
                            .selectable_label(self.share_windows == windows, label)
                            .clicked()
                            && self.share_windows != windows
                        {
                            self.clear_preview();
                            self.share_windows = windows;
                        }
                    }
                    if ui.button("Atualizar janelas").clicked() {
                        self.sources();
                    }
                });
                ui.separator();
                let mut selected = None;
                let matching: Vec<usize> = self
                    .sources
                    .iter()
                    .enumerate()
                    .filter(|(_, (source, _))| source.is_window() == self.share_windows)
                    .map(|(index, _)| index)
                    .collect();
                egui::ScrollArea::vertical()
                    .id_salt("sources")
                    .max_height(300.0)
                    .show(ui, |ui| {
                        if matching.is_empty() {
                            ui.label("Nenhuma fonte disponível.");
                            return;
                        }
                        let spacing = ui.spacing().item_spacing.x;
                        let card_width = ((ui.available_width() - spacing) / 2.0).max(200.0);
                        for row in matching.chunks(2) {
                            ui.horizontal(|ui| {
                                for &index in row {
                                    if self.source_card(ui, index, card_width, theme) {
                                        selected = Some(index);
                                    }
                                }
                            });
                        }
                    });
                if let Some(index) = selected {
                    self.select_source(index);
                }
                ui.separator();
                if self.selected_source.is_some() {
                    ui.small(if self.preview_image.is_some() {
                        "Prévia da fonte pronta"
                    } else if self.preview.is_some() {
                        "Aguardando imagem…"
                    } else {
                        "Selecione uma fonte para conferir a imagem."
                    });
                } else {
                    ui.small("Clique em uma fonte para selecionar.");
                }
                ui.small("Resolução automática · FPS automático");
                ui.checkbox(&mut self.share_sound, "Compartilhar áudio da fonte");
                let online = if self.compat_picker {
                    self.compat.active()
                } else {
                    self.media
                        .peers()
                        .iter()
                        .any(|peer| peer.online.load(Relaxed))
                };
                if ui
                    .add_enabled(
                        online && self.preview_image.is_some(),
                        egui::Button::new("Iniciar compartilhamento"),
                    )
                    .clicked()
                {
                    self.share();
                    self.show_share = self.screen.is_none();
                }
                if !self.notice.is_empty() {
                    ui.colored_label(style::ERROR, &self.notice);
                }
            });
        self.show_share &= open;
        if !self.show_share {
            self.clear_all_previews();
        }
    }

    fn forms(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        self.forms_with_picker(ctx, || {
            rfd::FileDialog::new()
                .set_parent(frame)
                .set_title("Escolher arquivo de avatar")
                .add_filter("Imagens e GIFs", &["png", "jpg", "jpeg", "webp", "gif"])
                .pick_file()
        });
    }

    fn forms_with_picker(
        &mut self,
        ctx: &egui::Context,
        pick_avatar: impl FnOnce() -> Option<PathBuf>,
    ) {
        if self.dialog.is_none()
            && let Some(id) = self.social_lira.requested_profile.take()
            && let Some(friend) = self.social_lira.friend_profile(&id)
            && let Some(view) = &self.social
        {
            let mut editor = profile::Draft::new(&self.social_lira);
            editor.status = if self.social_lira.is_online(&id) {
                lira_clean::lira_compat::friends::STATUSES
                    .into_iter()
                    .find(|(key, _)| Some(*key) == friend.status.as_deref())
                    .map_or("available", |(key, _)| key)
            } else {
                "invisible"
            };
            editor.info = friend.profile.map(|p| *p).unwrap_or_default();
            editor.note = self.social_lira.note(&id);
            editor.target = id;
            let mut profile = view.profile.clone();
            profile.card.name = friend.name;
            profile.card.bio = editor.info.bio.clone();
            profile.avatar = friend.picture.as_deref().and_then(avatar::from_data_url);
            self.profile_editor = Some(editor);
            self.viewing_friend = true;
            self.notice.clear();
            self.dialog = Some(Dialog::Profile { profile, tab: 0 });
        }
        let Some(mut form) = self.dialog.take() else {
            return;
        };
        let mut open = true;
        let mut save = false;
        let mut cancelled = false;
        let title = match &form {
            Dialog::Group { joining: true, .. } => "Entrar com convite",
            Dialog::Group { .. } => "Criar grupo",
            Dialog::Channel(_) => "Criar canal",
            Dialog::LeaveGroup { .. } => "Sair do grupo",
            Dialog::Profile { .. } if self.viewing_friend => "Perfil do amigo",
            Dialog::Profile { .. } => "Configurações",
        };
        let wide = matches!(form, Dialog::Profile { tab: 0, .. });
        let max_modal_width =
            (ctx.content_rect().width() - 32.0).clamp(300.0, if wide { 960. } else { 460. });
        egui::Window::new(title)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(420.0_f32.min(max_modal_width))
            .max_width(max_modal_width)
            .max_height((ctx.content_rect().height()-32.).clamp(260.,740.))
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_max_width((max_modal_width - 24.0).max(276.0));
                if wide {ui.set_width(max_modal_width-24.); }
                match &mut form {
                    Dialog::Group {
                        name,
                        code,
                        joining,
                    } => {
                        if !*joining {
                            field(ui, "Nome do grupo", name, false);
                            if lira_room::is_lira_invite(name)
                                || lira_clean::internet::Invite::parse(name).is_ok()
                            {
                                ui.label(RichText::new("Isso parece um convite. Ao confirmar, você entra na sala/grupo em vez de criar um novo.").weak());
                            } else {
                                ui.label(RichText::new("Para entrar numa sala do Lira normal ou grupo existente, use “Entrar com convite” e cole o link lá.").weak());
                            }
                        }
                        if *joining {
                            ui.label(RichText::new("Cole o link/convite completo: sala do Lira normal (LIRA-ALL:, lira://join ou link /join) ou grupo do Lira Clean. Pode ser longo.").weak());
                            field(ui, "Link de convite", code, true);
                        }
                        save = ui.button(if *joining { "Entrar" } else { "Confirmar grupo" }).clicked();
                    }
                    Dialog::Channel(code) => {
                        field(ui, "Código do canal", code, false);
                        save = ui.button("Confirmar canal").clicked();
                    }
                    Dialog::LeaveGroup { name, .. } => {
                        ui.label(format!("Sair de “{name}”?"));
                        ui.label("Só sua conta sai. Os outros participantes continuam no grupo.");
                        ui.label("Para voltar, você precisará do convite.");
                        if ui.button("Cancelar").clicked() {
                            cancelled = true;
                        }
                        save = ui.button("Confirmar saída do grupo").clicked();
                    }
                    Dialog::Profile { profile, tab } => {
                        save = self.profile_form(ui, profile, tab, pick_avatar);
                    }
                }
                if !self.notice.is_empty() {
                    ui.colored_label(Color32::LIGHT_RED, &self.notice);
                }
            });
        if cancelled {
            open = false;
        }
        if save && self.save_dialog(&form) {
            open = false;
        }
        if open {
            self.dialog = Some(form);
        } else {
            self.draft_avatar = Default::default();
            self.profile_editor = None;
            self.viewing_friend = false;
        }
    }

    fn profile_form(
        &mut self,
        ui: &mut egui::Ui,
        profile: &mut social::Profile,
        tab: &mut u8,
        pick_avatar: impl FnOnce() -> Option<PathBuf>,
    ) -> bool {
        if self.viewing_friend {
            self.profile_panel(ui, profile, pick_avatar);
            return ui.button("Salvar nota").clicked();
        }
        ui.horizontal_wrapped(|ui| {
            for (label, value) in [("Seu perfil", 0u8), ("Voz e áudio", 1), ("Conta", 2)] {
                if ui
                    .add(egui::Button::new(label).selected(*tab == value))
                    .clicked()
                {
                    *tab = value;
                }
            }
        });
        ui.separator();
        if *tab == 0 {
            self.profile_panel(ui, profile, pick_avatar);
        } else {
            egui::ScrollArea::vertical()
            .max_height(400.0)
            .show(ui, |ui| {
                if *tab == 2 {
                    let theme = &THEMES[self.theme];
                    let my_name = profile.card.name.clone();
                    self.social_lira.render_account(ui, theme, &my_name);
                } else if *tab == 1 {
                    let settings = &mut profile.audio;
                    ui.heading("Dispositivos");
                    device_picker(
                        ui,
                        "Entrada de áudio",
                        &self.inputs,
                        &mut settings.input,
                        &mut settings.input_label,
                    );
                    device_picker(
                        ui,
                        "Saída de áudio",
                        &self.outputs,
                        &mut settings.output,
                        &mut settings.output_label,
                    );
                    let volume = ui.add(
                        egui::Slider::new(&mut settings.volume, 0..=200).text("Volume da saída %"),
                    );
                    let gain = ui.add(
                        egui::Slider::new(&mut settings.microphone, 0..=200)
                            .text("Ganho do microfone %"),
                    );
                    if (volume.hovered() || gain.hovered())
                        && ui.ctx().output(|output| output.cursor_icon) == egui::CursorIcon::Default
                    {
                        ui.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    ui.heading("Processamento");
                    ui.checkbox(&mut settings.noise, "Supressão de ruído RNNoise");
                    ui.checkbox(&mut settings.echo, "Cancelamento de eco do Windows");
                    ui.checkbox(&mut settings.attenuation, "Atenuar enquanto falo");
                    ui.checkbox(&mut settings.sounds, "Efeitos sonoros do Lira");
                    ui.small(
                        "O RNNoise também ajusta o volume de vozes baixas. O ganho manual (até +18 dB) e o RNNoise são aplicados ao salvar. As demais preferências valem ao reabrir a chamada ou o microfone.",
                    );
                }
            });
        }
        ui.separator();
        if ui.button("Enviar logs").clicked() {
            self.report_panel.open = true;
        }
        if ui.button("Rede P2P e catálogos").clicked() {
            self.network.open(&self.core);
        }
        self.updater.settings(ui);
        ui.button("Salvar configurações").clicked()
    }

    fn profile_panel(
        &mut self,
        ui: &mut egui::Ui,
        profile: &mut social::Profile,
        pick_avatar: impl FnOnce() -> Option<PathBuf>,
    ) {
        let theme = &THEMES[self.theme];
        let editor = self
            .profile_editor
            .get_or_insert_with(|| profile::Draft::new(&self.social_lira));
        let own = !self.viewing_friend;
        let mut activity = Vec::new();
        if own {
            if let Some((_, label)) = lira_clean::lira_compat::friends::STATUSES
                .iter()
                .find(|(id, _)| *id == editor.status)
            {
                activity.push(format!("Status · {label}"));
            }
            let room = self.compat.state();
            if room.active
                && let Some(code) = &room.room
            {
                activity.push(format!("Sala do Lira · {code}"));
            }
            if self.call.is_some() || self.compat_mic.is_some() {
                activity.push("Em chamada de voz".into());
            }
            if self.screen.is_some() {
                activity.push("Compartilhando tela".into());
            }
        } else if let Some(friend) = self.social_lira.friend_profile(&editor.target) {
            activity.push(friend.status_text.unwrap_or_else(|| "Offline".into()));
            if friend.in_room
                && let Some(room) = friend.room_name.or(friend.room_code)
            {
                activity.push(format!("Sala · {room}"));
            }
        } else {
            activity.push("Offline".into());
        }
        let image = self.draft_avatar.image(ui.ctx(), profile.avatar.as_ref());
        let identity = |ui: &mut egui::Ui, editor: &mut profile::Draft| {
            editor.identity(ui, &profile.card.name, image, theme);
            if own {
                ui.horizontal_wrapped(|ui| {
                    editor.style_button(ui);
                    if ui.button("Escolher avatar").clicked() {
                        self.reports
                            .record("INFO", "avatar-picker-opened", "profile-avatar");
                        let selected = pick_avatar();
                        self.reports.record(
                            "INFO",
                            "avatar-picker-closed",
                            if selected.is_some() {
                                "file-selected"
                            } else {
                                "cancelled"
                            },
                        );
                        if let Some(path) = selected {
                            match avatar::import(&path) {
                                Ok(avatar) => {
                                    profile.avatar = Some(avatar);
                                    editor.changed_picture = true;
                                    self.notice.clear();
                                }
                                Err(error) => self.notice = error.into(),
                            }
                        }
                    }
                    if profile.avatar.is_some() && ui.small_button("Remover avatar").clicked() {
                        profile.avatar = None;
                        editor.changed_picture = true;
                        self.notice.clear();
                    }
                });
                editor.fields(ui, profile);
            } else {
                if !editor.info.pronouns.is_empty() {
                    ui.small(&editor.info.pronouns);
                }
                if !profile.card.bio.is_empty() {
                    ui.strong("Sobre mim");
                    ui.label(&profile.card.bio);
                }
                editor.private_fields(ui);
            }
        };
        let mut mural = |ui: &mut egui::Ui, editor: &mut profile::Draft| {
            editor.mural(ui, &mut self.covers, theme, &activity, own)
        };
        let height = (ui.ctx().content_rect().height() - 250.).clamp(170., 490.);
        let scroll = |id| {
            egui::ScrollArea::vertical()
                .id_salt(id)
                .max_height(height)
                .auto_shrink([false, false])
        };
        let width = ui.available_width();
        if width >= 690. {
            ui.horizontal_top(|ui| {
                let left = (width * 0.40).floor();
                ui.allocate_ui_with_layout(
                    egui::vec2(left, height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        scroll("profile-details").show(ui, |ui| identity(ui, editor));
                    },
                );
                ui.separator();
                ui.vertical(|ui| {
                    scroll("profile-mural").show(ui, |ui| mural(ui, editor));
                });
            });
        } else {
            scroll("profile-compact").show(ui, |ui| {
                identity(ui, editor);
                ui.separator();
                mural(ui, editor);
            });
        }
    }

    fn save_dialog(&mut self, form: &Dialog) -> bool {
        // Convite colado no campo de nome (Criar grupo) não é nome: roteia
        // para entrar, em vez do erro seco de 48 caracteres do nome.
        if let Dialog::Group {
            name,
            joining: false,
            ..
        } = form
        {
            if lira_room::is_lira_invite(name) {
                return self.join_compat(name.trim());
            }
        }
        let result = match form {
            Dialog::Group {
                name,
                code,
                joining,
            } => {
                if *joining && lira_room::is_lira_invite(code) {
                    return self.join_compat(code);
                }
                let invite = if *joining {
                    lira_clean::internet::Invite::parse(code)
                } else if lira_clean::internet::Invite::parse(name).is_ok() {
                    // Convite do Clean colado no nome do grupo: entrar, não criar.
                    lira_clean::internet::Invite::parse(name)
                } else {
                    lira_clean::internet::Invite::create(name)
                };
                invite.map_err(str::to_owned).and_then(|invite| {
                    let code = invite.group_id();
                    self.core
                        .action(|reply| Command::JoinInternet(invite, reply))?;
                    self.select(code, wire::GENERAL_CHANNEL.into());
                    Ok(())
                })
            }
            Dialog::Channel(code) => wire::channel_code(code.trim())
                .map_err(str::to_owned)
                .and_then(|code| {
                    let group = self.group.clone();
                    self.core
                        .action(|reply| Command::AddChannel(group.clone(), code.clone(), reply))?;
                    self.select(group, code);
                    Ok(())
                }),
            Dialog::LeaveGroup { code, .. } => {
                if &self.group == code {
                    self.leave();
                }
                self.core
                    .action(|reply| Command::LeaveGroup(code.clone(), reply))
                    .and_then(|()| {
                        if &self.group == code {
                            let snapshot = self
                                .core
                                .ask(|reply| Command::Snapshot(Conversation::default(), reply))?;
                            self.select(snapshot.room, wire::GENERAL_CHANNEL.into());
                        }
                        Ok(())
                    })
            }
            Dialog::Profile { .. } if self.viewing_friend => {
                let editor = self.profile_editor.as_ref().unwrap();
                self.social_lira
                    .save_profile(&editor.target, &editor.note, None)
            }
            Dialog::Profile { profile, .. } => {
                self.reports
                    .record("INFO", "profile-save-requested", "settings-form");
                self.core
                    .action(|reply| Command::SaveProfile(profile.clone(), reply))
                    .and_then(|()| {
                        for recording in self.microphone.iter().chain(&self.compat_mic) {
                            recording.mic_settings.update(&profile.audio);
                        }
                        if let Some(editor) = &self.profile_editor {
                            let payload =
                                editor.payload(self.social_lira.profile_payload(), profile);
                            self.social_lira.save_profile(
                                &editor.target,
                                &editor.note,
                                Some(payload),
                            )?;
                        }
                        Ok(())
                    })
            }
        };
        if matches!(form, Dialog::Profile { .. }) {
            self.reports.record(
                if result.is_ok() { "INFO" } else { "ERROR" },
                "profile-save-result",
                if result.is_ok() { "saved" } else { "failed" },
            );
        }
        self.next_refresh = Instant::now();
        self.report(result)
    }
}

fn field(ui: &mut egui::Ui, name: &str, value: &mut String, multiline: bool) -> egui::Response {
    ui.label(name);
    let width = ui.available_width();
    edit(ui, name, value, multiline, |editor| {
        editor
            .desired_width(width)
            .desired_rows(if multiline { 3 } else { 1 })
            .margin(egui::Margin::symmetric(10, 7))
    })
}

fn edit(
    ui: &mut egui::Ui,
    name: &str,
    value: &mut String,
    multiline: bool,
    configure: impl for<'a> FnOnce(egui::TextEdit<'a>) -> egui::TextEdit<'a>,
) -> egui::Response {
    context::edit(ui, name, value, multiline, configure)
}

fn device_picker(
    ui: &mut egui::Ui,
    label: &str,
    devices: &audio::Devices,
    id: &mut String,
    name: &mut String,
) {
    egui::ComboBox::from_label(label)
        .selected_text(if name.is_empty() {
            "Padrão do sistema"
        } else {
            name.as_str()
        })
        .show_ui(ui, |ui| {
            if let Some((device, label)) = device_options(ui, devices, id) {
                *id = device;
                *name = label;
            }
        });
}

fn device_options(
    ui: &mut egui::Ui,
    devices: &audio::Devices,
    selected: &str,
) -> Option<(String, String)> {
    let devices = std::iter::once(("", "")).chain(
        devices
            .iter()
            .map(|(id, name)| (id.as_str(), name.as_str())),
    );
    let mut choice = None;
    for (id, name) in devices {
        let label = if id.is_empty() {
            "Padrão do sistema"
        } else {
            name
        };
        let active = selected == id;
        let response = ui.add(egui::Button::selectable(active, label).truncate());
        if active {
            response.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::WidgetType::SelectableLabel,
                    true,
                    true,
                    format!("Selecionado: {label}"),
                )
            });
        }
        if response.on_hover_text(label).clicked() {
            choice = Some((id.to_owned(), name.to_owned()));
            ui.close();
        }
    }
    choice
}

impl eframe::App for App {
    fn persist_egui_memory(&self) -> bool {
        false
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        self.window.save(storage);
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.tray_attempted {
            self.tray_attempted = true;
            let marker = if self.quiet { " [--muted]" } else { "" };
            let title = format!("Lira Clean Nativo — {}{marker}", self.snapshot.local.name);
            match crate::tray::Tray::new(ctx,&title) {
                Ok(tray)=>self.tray=Some(tray),
                Err(_)=>self.notice="A bandeja não pôde ser criada. A janela continuará acessível pela barra de tarefas.".into(),
            }
        }
        if let Some(tray) = &mut self.tray {
            tray.update(ctx);
        }
        self.updater.poll(ctx);
        self.window.update(ctx);
        if let Some((invite, _)) = self.fixture_invite.clone()
            && !self.fixture_join_attempted
        {
            // Convite direto é de uso único: uma tentativa só.
            self.fixture_join_attempted = true;
            self.join_compat(&invite);
        }
        if let Some(error) = self.compat.state().error.clone()
            && error != self.last_compat_error
        {
            self.last_compat_error = error.clone();
            self.notice = error;
        }
        if let Some((_, Some(chat))) = self.fixture_invite.clone()
            && !self.fixture_chat_sent
            && self.compat.state().peer_id.is_some()
        {
            let channel = self.compat.state().default_channel();
            if self
                .compat
                .send(self.core.runtime.handle(), &chat, &channel)
                .is_ok()
            {
                self.fixture_chat_sent = true;
            }
        }
        // Hub/amigos/conta do Lira normal.
        {
            let runtime = self.core.runtime.handle().clone();
            let my_name = self.snapshot.local.name.clone();
            let (room, local_room_peer) = {
                let state = self.compat.state();
                let ctx = match (&state.room, &state.host_peer_id) {
                    (Some(code), Some(host)) if state.active => Some(lira_social::RoomContext {
                        code: code.clone(),
                        name: None,
                        host_peer_id: host.clone(),
                        host_fingerprint: state.host_fingerprint.clone(),
                    }),
                    _ => None,
                };
                (ctx, state.peer_id.clone())
            };
            self.social_lira
                .sync_room_peers(self.compat.room_user_ids(), &my_name);
            let (incoming_dms, incoming_receipts) = self.compat.drain_direct_messages();
            for dm in incoming_dms {
                self.social_lira.ingest_room_dm(
                    &runtime,
                    &dm.peer_id,
                    dm.game_id.as_deref(),
                    local_room_peer.as_deref(),
                    dm.message,
                );
            }
            for receipt in incoming_receipts {
                self.social_lira
                    .ingest_room_receipt(receipt.game_id.as_deref(), &receipt.receipt);
            }
            for action in self.social_lira.poll(&runtime, &my_name, room) {
                match action {
                    lira_social::Action::JoinParsed(invite) => {
                        self.join_compat_parsed(invite);
                    }
                    lira_social::Action::JoinInvite(invite) => {
                        self.join_compat(&invite);
                    }
                }
            }
            self.flush_social_room_outbound(&runtime);
            if let Some(view) = &self.social
                && let Some(name) = self.social_lira.take_profile_name()
            {
                let mut profile = view.profile.clone();
                profile.card.name = name;
                profile::restore(&mut profile, self.social_lira.profile_payload());
                let result = self
                    .core
                    .action(|reply| Command::SaveProfile(profile.clone(), reply));
                if result.is_ok()
                    && let Some(view) = &mut self.social
                {
                    if !self.viewing_friend
                        && let Some(Dialog::Profile { profile: draft, .. }) = &mut self.dialog
                    {
                        draft.card = profile.card.clone();
                        draft.avatar = profile.avatar.clone();
                        self.profile_editor = None;
                    }
                    view.profile = profile;
                } else if let Err(error) = result {
                    self.notice = error;
                }
            }
            if self.fixture_open_account
                && self.dialog.is_none()
                && let Some(view) = &self.social
            {
                self.fixture_open_account = false;
                self.dialog = Some(Dialog::Profile {
                    profile: view.profile.clone(),
                    tab: 2,
                });
            }
        }
        self.check_media();
        self.refresh();
        self.record_diagnostics();
        ctx.request_repaint_after(Duration::from_millis(
            if self.show_compat && self.compat.state().screen_peer.is_some() {
                16
            } else if self.decoders.is_empty() && !self.show_compat {
                80
            } else {
                32
            },
        ));
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if self
            .social
            .as_ref()
            .is_none_or(|view| !view.profile.name_selected)
        {
            egui::CentralPanel::default().show_inside(ui, |ui| {
                if self.social.is_some() {
                    self.choose_first_name(ui);
                } else {
                    ui.label("Abrindo seu perfil…");
                }
            });
            ui.ctx().request_repaint_after(Duration::from_millis(100));
            return;
        }
        let ctx = ui.ctx().clone();
        let theme = &THEMES[self.theme];
        if self.show_compat {
            self.process_compat_video(&ctx);
        }
        if self.compat_fullscreen && self.compat_fullscreen_view(ui, theme) {
            style::update_pointer(&ctx);
            return;
        }
        if self.call.is_some() {
            self.process_call_video(&ctx);
            if let Some(peer_id) = self.fullscreen_peer.clone()
                && self.fullscreen_live_view(ui, &peer_id)
            {
                style::update_pointer(&ctx);
                return;
            }
        } else {
            self.fullscreen_peer = None;
        }
        self.sync_fullscreen_viewport(&ctx, false);
        let viewport_width = ui.available_width();
        self.compact_layout = main_layout(viewport_width) == MainLayout::Compact;
        let border_stroke = egui::Stroke::new(1.0_f32, theme.rule.gamma_multiply(0.43));
        let dock_card = style::panel(style::CONTROL, 8, 7)
            .corner_radius(9)
            .stroke(egui::Stroke::new(1.0_f32, theme.rule.gamma_multiply(0.65)));
        if self.compact_layout {
            egui::Panel::bottom("profile_dock_compact")
                .resizable(false)
                .show_separator_line(false)
                .frame(style::panel(style::SIDEBAR, 4, 4))
                .show_inside(ui, |ui| {
                    dock_card.show(ui, |ui| {
                        ui.set_width((ui.available_width() - 2.0).max(0.0));
                        self.profile_dock(ui, theme);
                    });
                });
            let rail_rect = egui::Panel::left("group_rail_compact")
                .exact_size(RAIL_WIDTH)
                .resizable(false)
                .show_separator_line(false)
                .frame(style::panel(style::RAIL, 6, 8))
                .show_inside(ui, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| self.group_rail(ui, theme));
                })
                .response
                .rect;
            ui.painter()
                .vline(rail_rect.right(), rail_rect.y_range(), border_stroke);
            if self.compact_channels_open {
                let height = (ui.available_height() * 0.4).clamp(160.0, 320.0);
                egui::Panel::top("channels_compact")
                    .exact_size(height)
                    .resizable(false)
                    .show_separator_line(false)
                    .frame(style::panel(style::SIDEBAR, 0, 0))
                    .show_inside(ui, |ui| {
                        let rect = ui.max_rect();
                        ui.painter()
                            .hline(rect.x_range(), rect.bottom(), border_stroke);
                        self.channels_content(ui, theme);
                    });
            }
        } else {
            let (min_width, max_width) = navigation_width_bounds(viewport_width);
            // Frames internos sem `outer_margin` nem `stroke` no próprio
            // `Panel`: no egui 0.34 um `Panel::bottom` com stroke/outer_margin
            // soma essa folga ao `min_rect` a cada frame e empurra o painel
            // redimensionável para `max_width`, impedindo encolher.
            egui::Panel::left("navigation")
                .resizable(true)
                .default_size(RAIL_WIDTH + CHANNELS_WIDTH)
                .min_size(min_width)
                .max_size(max_width)
                .show_separator_line(false)
                .frame(style::panel(style::SIDEBAR, 0, 0))
                .show_inside(ui, |ui| {
                    egui::Panel::bottom("profile_dock")
                        .resizable(false)
                        .show_separator_line(false)
                        .frame(style::panel(style::SIDEBAR, 4, 4))
                        .show_inside(ui, |ui| {
                            dock_card.show(ui, |ui| {
                                ui.set_width((ui.available_width() - 2.0).max(0.0));
                                self.profile_dock(ui, theme);
                            });
                        });
                    let rail_rect = egui::Panel::left("group_rail")
                        .exact_size(RAIL_WIDTH)
                        .resizable(false)
                        .show_separator_line(false)
                        .frame(style::panel(style::RAIL, 6, 8))
                        .show_inside(ui, |ui| {
                            egui::ScrollArea::vertical().show(ui, |ui| self.group_rail(ui, theme));
                        })
                        .response
                        .rect;
                    ui.painter()
                        .vline(rail_rect.right(), rail_rect.y_range(), border_stroke);
                    let channels_rect = egui::CentralPanel::default()
                        .frame(style::panel(style::SIDEBAR, 0, 0))
                        .show_inside(ui, |ui| self.channels_content(ui, theme))
                        .response
                        .rect;
                    ui.painter().vline(
                        channels_rect.right(),
                        channels_rect.y_range(),
                        border_stroke,
                    );
                });
        }
        egui::CentralPanel::default()
            .frame(style::panel(style::CHAT, 0, 0))
            .show_inside(ui, |ui| {
                let background = ui.interact(
                    ui.max_rect(),
                    ui.id().with("chat-context"),
                    egui::Sense::click(),
                );
                self.chat_drop(ui, theme);
                self.center(ui, theme, frame);
                context::menu(ui, &background, |ui| {
                    let clipboard = context::clipboard_text();
                    if ui
                        .add_enabled(
                            clipboard.is_some(),
                            egui::Button::new("Colar no campo de mensagem"),
                        )
                        .clicked()
                    {
                        if let Some(text) = clipboard {
                            let cleaned = text.replace(['\r', '\n'], " ");
                            if self.show_compat {
                                self.compat_message.push_str(&cleaned);
                            } else {
                                self.message.push_str(&cleaned);
                            }
                        }
                        context::close(ui);
                    }
                    if ui
                        .add_enabled(
                            self.show_compat || self.file_job.is_none(),
                            egui::Button::new("Enviar arquivo…"),
                        )
                        .clicked()
                    {
                        context::close(ui);
                        if let Some(path) = rfd::FileDialog::new()
                            .set_parent(frame)
                            .set_title("Escolher arquivo do chat")
                            .pick_file()
                        {
                            if self.show_compat {
                                self.send_compat_files(vec![path]);
                            } else {
                                self.attach(vec![path]);
                            }
                        }
                    }
                });
            });
        self.share_picker(&ctx, theme);
        self.forms(&ctx, frame);
        self.report_panel
            .show(&ctx, frame, &self.reports, &self.diagnostic_state());
        self.updater.show(&ctx);
        self.network.show(&ctx, &self.core);
        style::update_pointer(&ctx);
    }
}

fn sanitize_compat_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .take(200)
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "arquivo".to_string()
    } else {
        trimmed.to_string()
    }
}

fn format_compat_file_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.reports
            .record("INFO", "shutdown", "Aplicativo encerrado.");
        self.stop_compat_mic();
        if self.compat_sharing {
            self.stop_share();
        }
        self.compat.leave(self.core.runtime.handle());
        self.leave();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::accesskit::{Action, ActionRequest, NodeId, TreeId};

    fn test_app(directory: &std::path::Path) -> App {
        let options = crate::Options {
            name: "Mika".into(),
            peers: vec![],
            bootstrap: vec![],
            no_discovery: true,
            relay_only: false,
            p2p_config: None,
            listen: "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
            directory: directory.into(),
            local_pair: false,
            second: false,
            quiet: true,
            fixture: true,
            file_rate: None,
            show_fixture: false,
            report_endpoint: None,
            update_endpoint: None,
            catalog_endpoint: None,
            lira_invite: None,
            lira_chat: None,
            lira_signaling: None,
            lira_turn: None,
            lira_turn_user: None,
            lira_turn_pass: None,
            lira_relay_only: false,
            lira_hub: None,
            lira_account: None,
            lira_screen: None,
            lira_seed: false,
        };
        let reports = reports::Reports::open(&options.profile_path(), None);
        let (core, streams) = Core::start(&options, None, reports).unwrap();
        let snapshot = core
            .ask(|reply| Command::Snapshot(Conversation::default(), reply))
            .unwrap();
        let local = core.identity.public().to_peer_id();
        let media = Media::new(
            core.runtime.handle().clone(),
            local,
            streams.clone(),
            true,
            core.identity.clone(),
            vec![],
        )
        .unwrap();
        let files = files::Files::new(
            core.runtime.handle(),
            directory.join("attachments"),
            streams,
            core.handle.clone(),
            local,
            None,
        )
        .unwrap();
        let social = core.ask(|reply| Command::SocialView(None, reply)).unwrap();
        let social_lira = lira_social::Social::new(
            directory.into(),
            lira_social::Overrides {
                // Teste sem rede: signaling/Hub em loopback morto.
                signaling_url: Some("ws://127.0.0.1:9/peerjs".into()),
                hub_url: Some("ws://127.0.0.1:9/rooms".into()),
                ..Default::default()
            },
            core.runtime.handle(),
            &snapshot.local.name,
        );
        let mut app = App::new(
            core,
            media,
            snapshot,
            true,
            true,
            window::Layout::load(None),
            files,
            lira_room::Session::new(directory.into(), lira_room::Overrides::default()),
            None,
            social_lira,
            None,
            false,
        );
        app.social = Some(social);
        app
    }

    fn accesskit_button(output: &egui::FullOutput, label: &str) -> Option<NodeId> {
        output
            .platform_output
            .accesskit_update
            .as_ref()?
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some(label) && !node.is_disabled())
            .map(|(id, _)| *id)
    }

    fn accesskit_click(target: NodeId) -> egui::Event {
        egui::Event::AccessKitActionRequest(ActionRequest {
            target_tree: TreeId::ROOT,
            target_node: target,
            action: Action::Click,
            data: None,
        })
    }

    #[test]
    fn profile_mural_and_status_survive_reopening_and_respect_privacy() {
        use lira_clean::lira_compat::friends::{Presence, PublicProfile};
        let data = tempfile::tempdir().unwrap();
        let mut app = test_app(data.path());
        let ctx = egui::Context::default();
        configure_ui(&ctx);
        ctx.enable_accesskit();
        let frame = |app: &mut App, events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1100., 860.),
                    )),
                    events,
                    ..Default::default()
                },
                |_| app.forms_with_picker(&ctx, || None),
            )
        };
        let open = |app: &mut App| {
            app.dialog = Some(Dialog::Profile {
                profile: app.social.as_ref().unwrap().profile.clone(),
                tab: 0,
            });
            let _ = frame(app, vec![]);
            let _ = frame(app, vec![]);
        };
        let click = |app: &mut App, label: &str| {
            let output = frame(app, vec![]);
            let button = accesskit_button(&output, label)
                .unwrap_or_else(|| panic!("controle ausente: {label}"));
            let _ = frame(app, vec![accesskit_click(button)]);
            frame(app, vec![])
        };
        let has_text = |output: &egui::FullOutput, text: &str| {
            output
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .any(|(_, node)| node.label() == Some(text) || node.value() == Some(text))
        };
        open(&mut app);
        let output = click(&mut app, "Invisível");
        assert!(accesskit_button(&output, "Mural").is_some());
        let output = click(&mut app, "Carregar mais jogos");
        assert!(has_text(&output, "Mostrando 20 de 64 jogos"));
        let output = click(&mut app, "VALORANT");
        assert!(has_text(&output, "1/16"));
        app.profile_editor.as_mut().unwrap().note = "Nota pessoal".into();
        click(&mut app, "Salvar configurações");
        assert!(app.dialog.is_none(), "{}", app.notice);
        let payload = app.social_lira.profile_payload();
        assert_eq!(
            PublicProfile::parse(&payload["profile"]).unwrap().games,
            ["valorant"]
        );
        assert!(!payload.to_string().contains("Nota pessoal"));
        let mut presence = Presence::local("test", "Mika", Some(("SALA", "Grupo")), 1);
        presence.apply_profile(payload);
        assert!(!presence.in_room && presence.room_code.is_none() && presence.room_name.is_none());
        assert_eq!(presence.status_text.as_deref(), Some("Offline"));
        open(&mut app);
        assert_eq!(app.profile_editor.as_ref().unwrap().note, "Nota pessoal");
        let output = click(&mut app, "No mural");
        assert!(accesskit_button(&output, "VALORANT").is_some());
        assert!(accesskit_button(&output, "Minecraft").is_none());
        let output = click(&mut app, "VALORANT");
        assert!(has_text(&output, "Nenhum jogo no mural."));
    }

    #[test]
    fn profile_saves_after_avatar_selection_without_a_native_dialog_or_audio_devices() {
        use std::cell::Cell;
        let data = tempfile::tempdir().unwrap();
        let mut app = test_app(data.path());
        let mut profile = app.social.as_ref().unwrap().profile.clone();
        profile.card.bio = "Perfil editado pela janela nativa".into();
        app.dialog = Some(Dialog::Profile { profile, tab: 0 });
        let image = data.path().join("avatar.png");
        image::RgbImage::from_pixel(12, 12, image::Rgb([10, 160, 180]))
            .save(&image)
            .unwrap();
        let ctx = egui::Context::default();
        configure_ui(&ctx);
        ctx.enable_accesskit();
        let choices = Cell::new(0);
        let mut frame = |events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(660.0, 650.0),
                    )),
                    events,
                    ..Default::default()
                },
                |_| {
                    app.forms_with_picker(&ctx, || {
                        choices.set(choices.get() + 1);
                        Some(image.clone())
                    })
                },
            )
        };
        let _ = frame(vec![]);
        let output = frame(vec![]);
        let save = accesskit_button(&output, "Salvar configurações").unwrap();
        let choose = accesskit_button(&output, "Escolher avatar").unwrap();
        let _ = frame(vec![accesskit_click(choose)]);
        let output = frame(vec![]);
        assert_eq!(
            choices.get(),
            1,
            "A single action must open the picker once"
        );
        assert_eq!(
            accesskit_button(&output, "Salvar configurações"),
            Some(save),
            "Save must retain its action target after adding avatar controls"
        );
        let _ = frame(vec![accesskit_click(save)]);
        drop(frame);
        assert!(
            app.dialog.is_none(),
            "Saving must close the settings form: {}",
            app.notice
        );
        let saved = app
            .core
            .ask(|reply| Command::SocialView(None, reply))
            .unwrap()
            .profile;
        assert_eq!(saved.card.bio, "Perfil editado pela janela nativa");
        assert!(saved.avatar.is_some());
    }

    #[test]
    fn live_watch_fullscreen_and_source_previews_follow_user_controls() {
        let data = tempfile::tempdir().unwrap();
        let mut app = test_app(data.path());
        assert!(app.media.forwarding());
        let remote_peer: libp2p::PeerId = libp2p::identity::Keypair::generate_ed25519()
            .public()
            .to_peer_id();
        let remote_id = remote_peer.to_string();
        let local_peer = libp2p::identity::Keypair::generate_ed25519()
            .public()
            .to_peer_id();
        let session = "a".repeat(32);
        let mut call = call::Call::default();
        let _ = call.update(
            "Mika",
            call::Request {
                group: "grupo".into(),
                session: session.clone(),
                channel: None,
                action: call::Action::JoinNative {
                    h264: false,
                    interframe: false,
                    svc: false,
                },
            },
        );
        call.receive(
            &local_peer,
            remote_peer,
            call::Event::Presence {
                session: "b".repeat(32),
                name: "Nara".into(),
                active: true,
                channel: "geral".into(),
                sharing: true,
                screen_audio: false,
                native: true,
                h264: false,
                interframe: false,
                svc: false,
            },
        );
        let (view, _) = call
            .update(
                "Mika",
                call::Request {
                    group: "grupo".into(),
                    session: session.clone(),
                    channel: None,
                    action: call::Action::Sync {
                        sharing: false,
                        screen_audio: false,
                        after: 0,
                    },
                },
            )
            .unwrap();
        app.call = Some(session.clone());
        app.media.sync(&session, view.peers, None).unwrap();
        let peer = app.media.peers().remove(0);
        {
            let mut incoming = peer.incoming.lock().unwrap();
            incoming.receive(Kind::Join, Vec::new(), true, true);
            incoming.receive(Kind::Share, Vec::new(), true, true);
        }

        let ctx = egui::Context::default();
        configure_ui(&ctx);
        ctx.enable_accesskit();
        let run_app = |app: &mut App, events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(820.0, 680.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    app.process_call_video(&ctx);
                    if let Some(peer_id) = app.fullscreen_peer.clone()
                        && app.fullscreen_live_view(ui, &peer_id)
                    {
                        return;
                    }
                    egui::CentralPanel::default().show_inside(ui, |ui| {
                        app.call_ui(ui, &THEMES[0]);
                    });
                    app.share_picker(&ctx, &THEMES[0]);
                },
            )
        };

        let _ = run_app(&mut app, vec![]);
        let output = run_app(&mut app, vec![]);
        assert!(accesskit_button(&output, "Ajudar a distribuir a live (usa upload)").is_none());
        let watch = accesskit_button(&output, "Assistir à live").expect("Watch button required");
        assert!(accesskit_button(&output, "Tela cheia").is_none());
        assert!(!peer.watching());

        let _ = run_app(&mut app, vec![accesskit_click(watch)]);
        let output = run_app(&mut app, vec![]);
        assert!(peer.watching());
        let fullscreen =
            accesskit_button(&output, "Tela cheia").expect("Fullscreen button required");
        assert!(accesskit_button(&output, "Parar de assistir").is_some());

        let _ = run_app(&mut app, vec![accesskit_click(fullscreen)]);
        let output = run_app(&mut app, vec![]);
        assert_eq!(app.fullscreen_peer.as_deref(), Some(remote_id.as_str()));
        let exit =
            accesskit_button(&output, "Sair da tela cheia").expect("Exit fullscreen required");

        let _ = run_app(&mut app, vec![accesskit_click(exit)]);
        let output = run_app(&mut app, vec![]);
        assert!(app.fullscreen_peer.is_none());
        let stop = accesskit_button(&output, "Parar de assistir").unwrap();

        let _ = run_app(&mut app, vec![accesskit_click(stop)]);
        let output = run_app(&mut app, vec![]);
        assert!(!peer.watching());
        assert!(accesskit_button(&output, "Assistir à live").is_some());

        #[cfg(windows)]
        if let Ok(displays) = Monitor::enumerate()
            && let Some(first) = displays.into_iter().next()
        {
            app.sources = vec![(ShareSource::Display(first), "Tela 1".into())];
            let tex = ctx.load_texture(
                "test-thumb",
                egui::ColorImage::filled([16, 9], Color32::from_rgb(40, 120, 200)),
                TextureOptions::LINEAR,
            );
            app.source_previews = vec![SourcePreview::Ready(tex)];
            app.show_share = true;
            let _ = run_app(&mut app, vec![]);
            let output = run_app(&mut app, vec![]);
            assert!(accesskit_button(&output, "Tela 1").is_some());
            app.show_share = false;
            let _ = run_app(&mut app, vec![]);
            assert!(app.source_previews.is_empty());
        }
    }
    #[test]
    fn compat_voice_selects_the_house_of_the_displayed_participant() {
        use lira_clean::lira_compat::transport::VoiceArea;
        let data = tempfile::tempdir().unwrap();
        let app = test_app(data.path());
        let ctx = egui::Context::default();
        configure_ui(&ctx);
        ctx.enable_accesskit();
        let areas = ["Mika", "Nara"].map(|name| VoiceArea {
            name: "Casa".into(),
            zone_id: Some(format!("house-zone-{name}")),
            house_id: Some(name.into()),
            selected: false,
            occupants: vec![name.into()],
        });
        let voice_levels = BTreeMap::new();
        let mut selected = None;
        let mut action = None;
        let mut render = |events| {
            ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    if let Some(area) = App::compat_voice_selector(
                        ui,
                        &THEMES[0],
                        &areas,
                        &[],
                        &voice_levels,
                        "Mika",
                        false,
                        &app.social_lira,
                        &app.compat,
                        &mut action,
                    ) {
                        selected = Some(area);
                    }
                },
            )
        };
        let _ = render(vec![]);
        let output = render(vec![]);
        let button = accesskit_button(&output, "Casa · Nara").unwrap();
        let _ = render(vec![accesskit_click(button)]);
        assert_eq!(selected, Some(&areas[1]));
    }

    #[test]
    fn compat_voice_lists_zones_and_houses_and_selects_empty_zone() {
        use lira_clean::lira_compat::transport::VoiceArea;
        let data = tempfile::tempdir().unwrap();
        let app = test_app(data.path());
        let ctx = egui::Context::default();
        configure_ui(&ctx);
        ctx.enable_accesskit();
        let areas = [
            VoiceArea {
                name: "Corredor Geral".into(),
                zone_id: None,
                house_id: None,
                selected: true,
                occupants: vec![],
            },
            VoiceArea {
                name: "Nova Sala Privada".into(),
                zone_id: Some("zone-private".into()),
                house_id: None,
                selected: false,
                occupants: vec![],
            },
            VoiceArea {
                name: "Casa da Vila".into(),
                zone_id: Some("house-zone-furn-a".into()),
                house_id: Some("furn-a".into()),
                selected: false,
                occupants: vec!["Player".into()],
            },
        ];
        let roster = vec![lira_room::RosterEntry {
            id: "host-peer".into(),
            name: "Player".into(),
            game_id: Some("u-hostfriend0000000001".into()),
            is_host: true,
            is_screen_sharing: false,
            place: Some("em uma casa"),
            zone_id: Some("house-zone-furn-a".into()),
            house_id: Some("furn-a".into()),
        }];
        let voice_levels = BTreeMap::new();
        let render = |events| {
            let mut selected = None;
            let mut action = None;
            let output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    if let Some(area) = App::compat_voice_selector(
                        ui,
                        &THEMES[0],
                        &areas,
                        &roster,
                        &voice_levels,
                        "Mika",
                        false,
                        &app.social_lira,
                        &app.compat,
                        &mut action,
                    ) {
                        selected = Some(area);
                    }
                },
            );
            (output, selected, action)
        };
        let _ = render(vec![]);
        let (output, _, _) = render(vec![]);
        let has_label = |output: &egui::FullOutput, text: &str| {
            output
                .platform_output
                .accesskit_update
                .as_ref()
                .is_some_and(|update| {
                    update
                        .nodes
                        .iter()
                        .any(|(_, node)| node.label() == Some(text) || node.value() == Some(text))
                })
        };
        assert!(accesskit_button(&output, "Corredor Geral").is_some());
        assert!(accesskit_button(&output, "Casa da Vila").is_some());
        assert!(
            has_label(&output, "Player (host)"),
            "participante listado abaixo do canal de voz"
        );
        assert!(
            has_label(&output, "Mika (você)"),
            "usuário local listado abaixo do canal selecionado"
        );
        let zone_button = accesskit_button(&output, "Nova Sala Privada").unwrap();
        let (_, selected, _) = render(vec![accesskit_click(zone_button)]);
        assert_eq!(selected, Some(&areas[1]));

        // Menu de contexto com botão direito (AccessKit ShowContextMenu) no participante:
        // exibe Teleportar, Adicionar amigo e Copiar código de amigo.
        let (output, _, _) = render(vec![]);
        let participant_node = output
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find_map(|(id, node)| {
                (node.label() == Some("Player (host)")
                    && node.supports_action(egui::accesskit::Action::ShowContextMenu))
                .then_some(*id)
            })
            .expect("participante oferece menu de contexto");
        let open_menu = egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
            action: egui::accesskit::Action::ShowContextMenu,
            target_tree: egui::accesskit::TreeId::ROOT,
            target_node: participant_node,
            data: None,
        });
        let _ = render(vec![open_menu]);
        let (output, _, _) = render(vec![]);
        let teleport_btn =
            accesskit_button(&output, "Teleportar").expect("opção Teleportar no menu");
        assert!(
            accesskit_button(&output, "Adicionar amigo").is_some(),
            "opção Adicionar amigo no menu"
        );
        assert!(
            accesskit_button(&output, "Copiar código de amigo").is_some(),
            "opção Copiar código de amigo no menu"
        );
        let mute_voice_btn =
            accesskit_button(&output, "Silenciar voz").expect("controle de volume da voz no menu");
        let (_, _, vol_action) = render(vec![accesskit_click(mute_voice_btn)]);
        assert_eq!(
            vol_action,
            Some(CompatParticipantAction::SetVolume {
                peer_id: "host-peer".into(),
                percent: 0,
            })
        );
        let (_, _, action) = render(vec![accesskit_click(teleport_btn)]);
        assert_eq!(
            action,
            Some(CompatParticipantAction::Teleport("host-peer".into()))
        );
    }

    #[test]
    fn compat_call_layout_chat_and_fullscreen_follow_user_controls() {
        let data = tempfile::tempdir().unwrap();
        let mut app = test_app(data.path());
        app.show_compat = true;
        {
            let mut state = app.compat.state();
            state.active = true;
            state.name = "Mika".into();
            state.channels = vec![lira_room::ChannelEntry {
                id: "general".into(),
                name: "general".into(),
            }];
            state.roster = vec![lira_room::RosterEntry {
                id: "host-1".into(),
                game_id: None,
                name: "Lira".into(),
                is_host: true,
                is_screen_sharing: true,
                place: Some("em uma casa"),
                zone_id: Some("house-zone-a".into()),
                house_id: Some("a".into()),
            }];
            state.media_peers = vec![("host-1".into(), "main".into(), false)];
            state.watched_screen_peer = Some("host-1".into());
            state.screen_peer = Some("host-1".into());
            state.screen_codec = Some("video/H264".into());
            state.screen_rate = Some((60, 12_000));
            state.screen_dropped = 2;
            state.sas_code = Some("12345 67890".into());
            state.messages = vec![lira_room::MessageEntry {
                id: "msg-1".into(),
                sender_name: "Lira".into(),
                channel_id: "general".into(),
                content: "Olá do Lira normal".into(),
                attachment: None,
                mine: false,
            }];
        }
        let ctx = egui::Context::default();
        configure_ui(&ctx);
        ctx.enable_accesskit();
        app.compat_display_fps = 57;
        app.compat_texture = Some(ctx.load_texture(
            "tela de teste",
            egui::ColorImage::filled([1920, 1080], Color32::from_rgb(124, 58, 237)),
            TextureOptions::LINEAR,
        ));
        let run_app = |app: &mut App, events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1100.0, 720.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    if app.compat_fullscreen && app.compat_fullscreen_view(ui, &THEMES[0]) {
                        return;
                    }
                    egui::CentralPanel::default().show_inside(ui, |ui| {
                        app.compat_center(ui, &THEMES[0], None);
                    });
                },
            )
        };
        let has_label = |output: &egui::FullOutput, label: &str| {
            output
                .platform_output
                .accesskit_update
                .as_ref()
                .is_some_and(|update| {
                    update
                        .nodes
                        .iter()
                        .any(|(_, node)| node.label() == Some(label))
                })
        };

        // Palco com tela: chat abre por padrão ao lado da prévia e pode ser recolhido.
        let _ = run_app(&mut app, vec![]);
        let output = run_app(&mut app, vec![]);
        // Labels estáticos usam value no AccessKit; os controles usam label.
        let has_stat = |text: &str| {
            output
                .platform_output
                .accesskit_update
                .as_ref()
                .is_some_and(|update| {
                    update
                        .nodes
                        .iter()
                        .any(|(_, node)| node.value() == Some(text) || node.label() == Some(text))
                })
        };
        assert!(has_stat("H.264 · 1920 × 1080 px"));
        assert!(has_stat(
            "60 FPS recebidos · 12000 kbps · 57 FPS exibidos · 2 descartes locais"
        ));
        let fullscreen =
            accesskit_button(&output, "Tela cheia").expect("Fullscreen button on preview");
        let chat = accesskit_button(&output, "Chat").expect("Chat toggle required");
        assert!(accesskit_button(&output, "Ativar microfone").is_some());
        assert!(accesskit_button(&output, "Compartilhar tela").is_some());
        assert!(accesskit_button(&output, "Sair da sala").is_some());
        // Controle de volume da live visível e funcional na barra da prévia.
        let mute_live = accesskit_button(&output, "Silenciar live")
            .expect("botão Silenciar live na barra da prévia");
        assert_eq!(app.compat.live_volume(), 100);
        let _ = run_app(&mut app, vec![accesskit_click(mute_live)]);
        let output = run_app(&mut app, vec![]);
        assert_eq!(app.compat.live_volume(), 0);
        let unmute_live = accesskit_button(&output, "Ativar som da live")
            .expect("botão Ativar som da live quando silenciada");
        let _ = run_app(&mut app, vec![accesskit_click(unmute_live)]);
        let output = run_app(&mut app, vec![]);
        assert_eq!(app.compat.live_volume(), 100);
        assert!(app.compat_chat_open);
        assert!(
            has_label(&output, "Mensagem"),
            "chat starts open alongside the preview"
        );
        // Recolher o chat deixa a prévia dominar o palco.
        let _ = run_app(&mut app, vec![accesskit_click(chat)]);
        let output = run_app(&mut app, vec![]);
        assert!(!app.compat_chat_open);
        assert!(!has_label(&output, "Mensagem"), "chat collapses on toggle");
        // Sem faixa de texto embaixo: status/SAS/voz/E2EE não cercam
        // mais os botões (vivem no cabeçalho/barra lateral).
        for text in [
            "Na sala do Lira · 2 participantes",
            "Host verificado · SAS 12345 67890",
            "Voz de Lira recebida",
            "Chat e mídia cifrados de ponta a ponta (E2EE + SFrame).",
            "Chat cifrado de ponta a ponta; voz/tela sem SFrame nesta chamada.",
        ] {
            assert!(!has_label(&output, text), "bottom strip text gone: {text}");
        }
        // Pílula compacta: os 4 ícones agrupados (196px), perto da
        // base do palco e sem ocupar a largura toda.
        let bounds = |label: &str| {
            output
                .platform_output
                .accesskit_update
                .as_ref()
                .and_then(|update| {
                    update
                        .nodes
                        .iter()
                        .find(|(_, node)| node.label() == Some(label))
                        .and_then(|(_, node)| node.bounds())
                })
                .unwrap_or_else(|| panic!("bounds for {label}"))
        };
        let mic = bounds("Ativar microfone");
        let leave = bounds("Sair da sala");
        assert!(
            (leave.x1 - mic.x0 - 196.0).abs() < 1.0,
            "pill only wraps the icons: mic={mic:?} leave={leave:?}"
        );
        assert!(
            mic.y0 > 600.0 && leave.y1 <= 720.0,
            "pill floats at the bottom of the stage: mic={mic:?}"
        );

        // Dois ouvintes da sala recebem a mesma captura acionada pelo botão.
        use lira_clean::lira_compat::media::{VOICE_FRAME_SAMPLES, VoiceDecoder, VoiceEncoder};
        let source = app.compat.voice_source();
        let mut listeners = [(); 2].map(|_| {
            (
                VoiceEncoder::with_pcm(None, Some(source.clone())).unwrap(),
                VoiceDecoder::new(),
            )
        });
        let mic = accesskit_button(&output, "Ativar microfone").unwrap();
        let _ = run_app(&mut app, vec![accesskit_click(mic)]);
        let output = run_app(&mut app, vec![]);
        assert!(app.compat_mic.is_some());
        let deadline = Instant::now() + Duration::from_secs(3);
        while source.queued_samples() < 3 * VOICE_FRAME_SAMPLES {
            assert!(
                Instant::now() < deadline,
                "sem captura do microfone de teste"
            );
            thread::sleep(Duration::from_millis(10));
        }
        for _ in 0..3 {
            for (encoder, decoder) in &mut listeners {
                let packet = encoder.next_frame().unwrap();
                let (rms, _) = decoder.decode_energy(&packet).unwrap();
                assert!(rms > 0.05, "voz incompleta para um ouvinte: {rms}");
            }
        }
        let mic =
            accesskit_button(&output, "Desativar microfone").expect("Mic icon label flips when on");
        let _ = run_app(&mut app, vec![accesskit_click(mic)]);
        let output = run_app(&mut app, vec![]);
        assert!(app.compat_mic.is_none());
        assert!(!source.microphone());
        assert_eq!(source.queued_samples(), 0);
        assert!(accesskit_button(&output, "Ativar microfone").is_some());

        // Reabrir chat ao lado sem tirar a prévia nem o fullscreen.
        let chat = accesskit_button(&output, "Chat").unwrap();
        let _ = run_app(&mut app, vec![accesskit_click(chat)]);
        let output = run_app(&mut app, vec![]);
        assert!(app.compat_chat_open);
        assert!(
            has_label(&output, "Mensagem"),
            "composer visible with chat open"
        );
        assert!(accesskit_button(&output, "Tela cheia").is_some());
        let chat = accesskit_button(&output, "Chat").unwrap();
        let _ = run_app(&mut app, vec![accesskit_click(chat)]);
        let output = run_app(&mut app, vec![]);
        assert!(!app.compat_chat_open);
        assert!(!has_label(&output, "Mensagem"));

        // Fullscreen pela prévia e volta pelo botão.
        let _ = run_app(&mut app, vec![accesskit_click(fullscreen)]);
        let output = run_app(&mut app, vec![]);
        assert!(app.compat_fullscreen);
        let exit =
            accesskit_button(&output, "Sair da tela cheia").expect("Exit fullscreen required");
        let _ = run_app(&mut app, vec![accesskit_click(exit)]);
        let output = run_app(&mut app, vec![]);
        assert!(!app.compat_fullscreen);
        assert!(accesskit_button(&output, "Tela cheia").is_some());

        // Esc também sai do fullscreen.
        let fullscreen = accesskit_button(&output, "Tela cheia").unwrap();
        let _ = run_app(&mut app, vec![accesskit_click(fullscreen)]);
        let _ = run_app(&mut app, vec![]);
        assert!(app.compat_fullscreen);
        let _ = run_app(
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
        );
        assert!(!app.compat_fullscreen);

        // Parar de assistir volta para a grade de chamada com botão "Assistir à live";
        // clicar em "Assistir à live" reabre o palco da transmissão.
        let stop_watch = accesskit_button(&output, "Parar de assistir")
            .expect("botão Parar de assistir na barra da prévia");
        let _ = run_app(&mut app, vec![accesskit_click(stop_watch)]);
        let output = run_app(&mut app, vec![]);
        assert!(app.compat.state().screen_peer.is_none());
        let watch_again = accesskit_button(&output, "Assistir à live")
            .expect("botão Assistir à live deve aparecer enquanto o par transmite");
        let _ = run_app(&mut app, vec![accesskit_click(watch_again)]);
        let _ = run_app(&mut app, vec![]);
        assert_eq!(app.compat.state().screen_peer.as_deref(), Some("host-1"));

        // Sem tela compartilhada: grade de participantes, sem fullscreen.
        {
            let mut state = app.compat.state();
            state.watched_screen_peer = None;
            state.screen_peer = None;
            state.roster[0].is_screen_sharing = false;
        }
        let _ = run_app(&mut app, vec![]);
        let output = run_app(&mut app, vec![]);
        assert!(accesskit_button(&output, "Tela cheia").is_none());
        assert!(accesskit_button(&output, "Chat").is_some());
        assert!(accesskit_button(&output, "Ativar microfone").is_some());
    }

    #[test]
    fn local_live_preview_updates_expands_and_clears_without_a_remote_peer() {
        let data = tempfile::tempdir().unwrap();
        let mut app = test_app(data.path());
        app.show_compat = true;
        app.compat.state().active = true;
        app.compat_sharing = true;
        let ctx = egui::Context::default();
        configure_ui(&ctx);
        ctx.enable_accesskit();
        let render = |app: &mut App, events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1100.0, 720.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show_inside(ui, |ui| {
                        app.compat_center(ui, &THEMES[0], None);
                    });
                },
            )
        };
        let label = "Ampliar prévia da sua transmissão";
        let output = render(&mut app, vec![]);
        assert!(accesskit_button(&output, label).is_none());
        let frames = Arc::clone(&app.live_preview.frame);
        *frames.lock().unwrap() = Some(egui::ColorImage::filled([1920, 1080], Color32::BLUE));
        let output = render(&mut app, vec![]);
        let id = app.live_preview.texture.as_ref().unwrap().id();
        let drawn_width = |output: &egui::FullOutput| {
            output
                .shapes
                .iter()
                .filter(|s| s.shape.texture_id() == id)
                .map(|s| {
                    s.shape
                        .visual_bounding_rect()
                        .intersect(s.clip_rect)
                        .width()
                })
                .fold(0.0_f32, f32::max)
        };
        let thumbnail = drawn_width(&output);
        assert!(thumbnail > 80.0 && thumbnail <= 260.0);
        let expand = accesskit_button(&output, label).unwrap();
        let _ = render(&mut app, vec![accesskit_click(expand)]);
        let mut detail = egui::ColorImage::filled([1920, 1080], Color32::GREEN);
        detail.pixels[1] = Color32::RED;
        *frames.lock().unwrap() = Some(detail);
        let output = render(&mut app, vec![]);
        assert!(drawn_width(&output) > thumbnail * 2.0);
        assert!(
            accesskit_button(&output, "Prévia local da transmissão · 1920 × 1080 px").is_some()
        );
        assert!(output.textures_delta.set.iter().any(|(tex, delta)| {
            let egui::ImageData::Color(image) = &delta.image;
            *tex == id
                && image.size == [1920, 1080]
                && image.pixels[0] == Color32::GREEN
                && image.pixels[1] == Color32::RED
        }));
        let close = accesskit_button(&output, "Fechar prévia").unwrap();
        let _ = render(&mut app, vec![accesskit_click(close)]);
        let output = render(&mut app, vec![]);
        assert!(!app.live_preview.expanded);
        assert_eq!(drawn_width(&output), thumbnail);
        let stop = accesskit_button(&output, "Parar compartilhamento").unwrap();
        let _ = render(&mut app, vec![accesskit_click(stop)]);
        let output = render(&mut app, vec![]);
        assert_eq!(drawn_width(&output), 0.0);
        assert!(app.live_preview.texture.is_none());
        assert!(!Arc::ptr_eq(&app.live_preview.frame, &frames));
        assert!(accesskit_button(&output, label).is_none());
    }

    #[test]
    fn compat_opens_into_text_chat_and_shows_only_same_call_participants() {
        use lira_clean::lira_compat::transport::VoiceArea;
        let data = tempfile::tempdir().unwrap();
        let mut app = test_app(data.path());
        app.show_compat = true;
        {
            let mut state = app.compat.state();
            state.active = true;
            state.channels = vec![lira_room::ChannelEntry {
                id: "general".into(),
                name: "general".into(),
            }];
            state.voice_areas = vec![
                VoiceArea {
                    zone_id: None,
                    house_id: None,
                    name: "Corredor Geral".into(),
                    selected: true,
                    occupants: vec![],
                },
                VoiceArea {
                    zone_id: Some("zone-private".into()),
                    house_id: None,
                    name: "Nova Sala Privada".into(),
                    selected: false,
                    occupants: vec!["Lira".into()],
                },
                VoiceArea {
                    zone_id: Some("house-zone-b".into()),
                    house_id: Some("b".into()),
                    name: "Igreja".into(),
                    selected: false,
                    occupants: vec!["Ana".into()],
                },
            ];
            state.roster = vec![
                lira_room::RosterEntry {
                    id: "peer-lira".into(),
                    game_id: None,
                    name: "Lira".into(),
                    is_host: true,
                    is_screen_sharing: false,
                    place: Some("numa zona"),
                    zone_id: Some("zone-private".into()),
                    house_id: None,
                },
                lira_room::RosterEntry {
                    id: "peer-ana".into(),
                    game_id: None,
                    name: "Ana".into(),
                    is_host: false,
                    is_screen_sharing: false,
                    place: Some("em uma casa"),
                    zone_id: Some("house-zone-b".into()),
                    house_id: Some("b".into()),
                },
            ];
        }
        let ctx = egui::Context::default();
        configure_ui(&ctx);
        ctx.enable_accesskit();
        let run_app = |app: &mut App| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1100.0, 720.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show_inside(ui, |ui| {
                        app.compat_center(ui, &THEMES[0], None);
                    });
                },
            )
        };
        let has_text = |output: &egui::FullOutput, text: &str| {
            output
                .platform_output
                .accesskit_update
                .as_ref()
                .is_some_and(|update| {
                    update
                        .nodes
                        .iter()
                        .any(|(_, node)| node.label() == Some(text) || node.value() == Some(text))
                })
        };

        // 1. Ninguém na mesma chamada: abre direto no chat de texto, sem tiles.
        let _ = run_app(&mut app);
        let output = run_app(&mut app);
        assert!(has_text(&output, "Mensagem"));
        assert!(!has_text(&output, "Na chamada · 2 pessoas"));
        assert!(!has_text(&output, "Lira"));
        assert!(!has_text(&output, "Ana"));

        // 2. Usuário entra na mesma zona que Lira (Ana continua em outra casa):
        // aparecem apenas Lira e o usuário, mantendo o chat de texto visível.
        {
            let mut state = app.compat.state();
            state.voice_areas[0].selected = false;
            state.voice_areas[1].selected = true;
        }
        let _ = run_app(&mut app);
        let output = run_app(&mut app);
        assert!(has_text(&output, "Mensagem"));
        assert!(has_text(&output, "Na chamada · 2 pessoas"));
        assert!(has_text(&output, "Lira"));
        assert!(has_text(&output, "Mika (você)"));
        assert!(!has_text(&output, "Ana"));
    }

    #[test]
    fn navigation_panel_resize_keeps_dragged_width_without_drift() {
        let data = tempfile::tempdir().unwrap();
        let mut app = test_app(data.path());
        let ctx = egui::Context::default();
        configure_ui(&ctx);
        let theme = &THEMES[0];
        let border_stroke = egui::Stroke::new(1.0_f32, theme.rule.gamma_multiply(0.43));
        let dock_card = style::panel(style::CONTROL, 8, 7)
            .corner_radius(9)
            .stroke(egui::Stroke::new(1.0_f32, theme.rule.gamma_multiply(0.65)));

        let mut step = |events: Vec<egui::Event>| -> f32 {
            let mut width = 0.0;
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1100.0, 720.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let (min_width, max_width) = navigation_width_bounds(ui.available_width());
                    let resp = egui::Panel::left("navigation")
                        .resizable(true)
                        .default_size(RAIL_WIDTH + CHANNELS_WIDTH)
                        .min_size(min_width)
                        .max_size(max_width)
                        .show_separator_line(false)
                        .frame(style::panel(style::SIDEBAR, 0, 0))
                        .show_inside(ui, |ui| {
                            egui::Panel::bottom("profile_dock")
                                .resizable(false)
                                .show_separator_line(false)
                                .frame(style::panel(style::SIDEBAR, 4, 4))
                                .show_inside(ui, |ui| {
                                    dock_card.show(ui, |ui| {
                                        ui.set_width((ui.available_width() - 2.0).max(0.0));
                                        app.profile_dock(ui, theme);
                                    });
                                });
                            let rail_rect = egui::Panel::left("group_rail")
                                .exact_size(RAIL_WIDTH)
                                .resizable(false)
                                .show_separator_line(false)
                                .frame(style::panel(style::RAIL, 6, 8))
                                .show_inside(ui, |ui| {
                                    egui::ScrollArea::vertical()
                                        .show(ui, |ui| app.group_rail(ui, theme));
                                })
                                .response
                                .rect;
                            ui.painter().vline(
                                rail_rect.right(),
                                rail_rect.y_range(),
                                border_stroke,
                            );
                            let channels_rect = egui::CentralPanel::default()
                                .frame(style::panel(style::SIDEBAR, 0, 0))
                                .show_inside(ui, |ui| app.channels_content(ui, theme))
                                .response
                                .rect;
                            ui.painter().vline(
                                channels_rect.right(),
                                channels_rect.y_range(),
                                border_stroke,
                            );
                        });
                    width = resp.response.rect.width();
                    egui::CentralPanel::default().show_inside(ui, |_ui| {});
                },
            );
            width
        };

        // Largura inicial estável (sem deriva progressiva a cada frame).
        let w0 = step(vec![]);
        for _ in 0..5 {
            let w = step(vec![]);
            assert!((w - w0).abs() < 1.0, "drift sem arraste: {w0} -> {w}");
        }
        assert!(
            (w0 - (RAIL_WIDTH + CHANNELS_WIDTH)).abs() < 1.5,
            "largura inicial inesperada: {w0}"
        );

        // Arrasta a borda direita para 360px e solta: deve permanecer em ~360px.
        let drag = |from: f32, to: f32, step: &mut dyn FnMut(Vec<egui::Event>) -> f32| {
            let _ = step(vec![egui::Event::PointerMoved(egui::pos2(from, 300.0))]);
            let _ = step(vec![egui::Event::PointerButton {
                pos: egui::pos2(from, 300.0),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }]);
            let _ = step(vec![egui::Event::PointerMoved(egui::pos2(to, 300.0))]);
            let _ = step(vec![egui::Event::PointerMoved(egui::pos2(to, 300.0))]);
            let _ = step(vec![egui::Event::PointerButton {
                pos: egui::pos2(to, 300.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }]);
        };

        drag(w0, 360.0, &mut step);
        let widened = step(vec![]);
        assert!((widened - 360.0).abs() <= 2.0, "não alargou: {widened}");
        for _ in 0..5 {
            let w = step(vec![]);
            assert!((w - widened).abs() <= 1.0, "voltou após alargar: {w}");
        }

        // Arrasta de volta para 252px e solta: deve encolher e permanecer lá.
        drag(widened, 252.0, &mut step);
        let shrunk = step(vec![]);
        assert!((shrunk - 252.0).abs() <= 2.0, "não encolheu: {shrunk}");
        for _ in 0..5 {
            let w = step(vec![]);
            assert!((w - shrunk).abs() <= 1.0, "voltou após encolher: {w}");
        }
    }
    #[test]
    fn main_layout_switches_to_compact_below_breakpoint_and_keeps_sidebar_in_bounds() {
        assert_eq!(main_layout(389.0), MainLayout::Compact);
        assert_eq!(main_layout(599.9), MainLayout::Compact);
        assert_eq!(main_layout(600.0), MainLayout::Wide);
        assert_eq!(main_layout(1100.0), MainLayout::Wide);
        let default_width = RAIL_WIDTH + CHANNELS_WIDTH;
        for viewport in [600.0, 660.0, 1100.0] {
            let (min, max) = navigation_width_bounds(viewport);
            assert_eq!(min, RAIL_WIDTH + CHANNELS_MIN_WIDTH);
            assert!(min <= default_width && default_width <= max);
            assert!(max <= viewport - CHAT_MIN_WIDTH + f32::EPSILON);
        }
        assert_eq!(navigation_width_bounds(660.0).1, 380.0);
        assert_eq!(
            navigation_width_bounds(1100.0).1,
            RAIL_WIDTH + CHANNELS_MAX_WIDTH
        );
    }

    #[test]
    fn compact_channels_toggle_shows_and_hides_sidebar_within_narrow_window() {
        let data = tempfile::tempdir().unwrap();
        let mut app = test_app(data.path());
        app.compact_layout = true;
        app.compact_channels_open = false;
        let ctx = egui::Context::default();
        configure_ui(&ctx);
        ctx.enable_accesskit();
        let run = |app: &mut App, events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(390.0, 480.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let theme = &THEMES[0];
                    egui::Panel::bottom("profile_dock_compact")
                        .resizable(false)
                        .show_separator_line(false)
                        .show_inside(ui, |ui| app.profile_dock(ui, theme));
                    egui::Panel::left("group_rail_compact")
                        .exact_size(RAIL_WIDTH)
                        .resizable(false)
                        .show_inside(ui, |ui| {
                            egui::ScrollArea::vertical().show(ui, |ui| app.group_rail(ui, theme));
                        });
                    if app.compact_channels_open {
                        let height = (ui.available_height() * 0.4).clamp(160.0, 320.0);
                        egui::Panel::top("channels_compact")
                            .exact_size(height)
                            .resizable(false)
                            .show_separator_line(false)
                            .show_inside(ui, |ui| app.channels_content(ui, theme));
                    }
                    egui::CentralPanel::default().show_inside(ui, |ui| {
                        ui.label("chat compacto");
                    });
                },
            )
        };
        let has_node = |output: &egui::FullOutput, label: &str| {
            output
                .platform_output
                .accesskit_update
                .as_ref()
                .is_some_and(|update| {
                    update
                        .nodes
                        .iter()
                        .any(|(_, node)| node.label() == Some(label) || node.value() == Some(label))
                })
        };
        let bounds = |output: &egui::FullOutput, label: &str| {
            output
                .platform_output
                .accesskit_update
                .as_ref()
                .and_then(|update| {
                    update
                        .nodes
                        .iter()
                        .find(|(_, node)| {
                            node.label() == Some(label) || node.value() == Some(label)
                        })
                        .and_then(|(_, node)| node.bounds())
                })
                .unwrap_or_else(|| panic!("bounds for {label}"))
        };
        let assert_inside = |output: &egui::FullOutput, label: &str| {
            let rect = bounds(output, label);
            assert!(
                rect.x0 >= 0.0 && rect.y0 >= 0.0 && rect.x1 <= 390.0 && rect.y1 <= 480.0,
                "{label} outside compact window: {rect:?}"
            );
        };

        let _ = run(&mut app, vec![]);
        let output = run(&mut app, vec![]);
        let toggle = accesskit_button(&output, "Mostrar canais").expect("compact toggle required");
        assert!(!has_node(&output, "Canais de texto"));
        assert_inside(&output, "Mostrar canais");
        assert_inside(&output, "Editar perfil");

        let _ = run(&mut app, vec![accesskit_click(toggle)]);
        let output = run(&mut app, vec![]);
        assert!(app.compact_channels_open);
        let hide = accesskit_button(&output, "Ocultar canais").expect("open toggle label");
        assert!(accesskit_button(&output, "Mostrar canais").is_none());
        assert!(has_node(&output, "Canais de texto"));
        assert!(accesskit_button(&output, "Copiar convite").is_some());
        for label in ["Ocultar canais", "Canais de texto", "Copiar convite"] {
            assert_inside(&output, label);
        }

        let _ = run(&mut app, vec![accesskit_click(hide)]);
        let output = run(&mut app, vec![]);
        assert!(!app.compact_channels_open);
        assert!(accesskit_button(&output, "Mostrar canais").is_some());
        assert!(!has_node(&output, "Canais de texto"));
        assert!(accesskit_button(&output, "Copiar convite").is_none());
    }

    #[test]
    fn lira_rooms_friends_and_account_screens_follow_user_controls() {
        let data = tempfile::tempdir().unwrap();
        let mut app = test_app(data.path());
        let ctx = egui::Context::default();
        configure_ui(&ctx);
        ctx.enable_accesskit();
        let run = |app: &mut App, events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1100.0, 720.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::Panel::left("test-rail")
                        .exact_size(66.0)
                        .show_inside(ui, |ui| app.group_rail(ui, &THEMES[0]));
                    egui::Panel::left("test-sidebar")
                        .exact_size(208.0)
                        .show_inside(ui, |ui| app.sidebar(ui, &THEMES[0]));
                    egui::CentralPanel::default().show_inside(ui, |ui| {
                        let runtime = app.core.runtime.handle().clone();
                        let my_name = app.snapshot.local.name.clone();
                        match app.lira_screen {
                            Some(LiraScreen::Rooms) => {
                                let _ = app.social_lira.render_rooms(ui, &THEMES[0]);
                            }
                            Some(LiraScreen::Friends) => {
                                app.social_lira.render_friends(
                                    ui,
                                    &THEMES[0],
                                    &runtime,
                                    &my_name,
                                    &[],
                                );
                            }
                            None => {
                                ui.label("grupo");
                            }
                        }
                    });
                    app.forms_with_picker(&ctx, || None);
                },
            )
        };

        // Rail -> Salas disponíveis (Hub em loopback morto no teste:
        // a tela abre e mostra Atualizar mesmo offline).
        let _ = run(&mut app, vec![]);
        let output = run(&mut app, vec![]);
        let rooms = accesskit_button(&output, "Salas disponíveis")
            .expect("rail must offer Salas disponíveis");
        let _ = run(&mut app, vec![accesskit_click(rooms)]);
        assert_eq!(app.lira_screen, Some(LiraScreen::Rooms));
        let output = run(&mut app, vec![]);
        assert!(accesskit_button(&output, "Atualizar").is_some());

        // Sidebar -> Amigos do Lira, com adicionar por código.
        let friends =
            accesskit_button(&output, "Amigos do Lira").expect("sidebar must offer Amigos do Lira");
        let _ = run(&mut app, vec![accesskit_click(friends)]);
        assert_eq!(app.lira_screen, Some(LiraScreen::Friends));
        let output = run(&mut app, vec![]);
        let send = accesskit_button(&output, "Enviar pedido").unwrap();
        let copy = accesskit_button(&output, "Copiar").unwrap();
        let right_edge = |id| {
            output
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .find(|(node_id, _)| *node_id == id)
                .unwrap()
                .1
                .bounds()
                .unwrap()
                .x1
        };
        assert!(
            (right_edge(copy) - right_edge(send)).abs() < 60.0,
            "a lista de amigos deve ocupar o painel inteiro sem conversa aberta"
        );

        // Configurações -> aba Conta com fluxo de entrar.
        let profile = app.social.as_ref().unwrap().profile.clone();
        app.dialog = Some(Dialog::Profile { profile, tab: 0 });
        let _ = run(&mut app, vec![]);
        let output = run(&mut app, vec![]);
        let account = accesskit_button(&output, "Conta").expect("settings must offer Conta");
        let _ = run(&mut app, vec![accesskit_click(account)]);
        let output = run(&mut app, vec![]);
        assert!(accesskit_button(&output, "Entrar").is_some());
        assert!(accesskit_button(&output, "Criar conta").is_some());
        assert!(accesskit_button(&output, "Esqueci a senha").is_some());

        // Regressão: a aba Conta não pode expandir a janela de Configurações a cada frame.
        // Meça só a janela, sem incluir os campos da lista de amigos ao fundo.
        let modal_width = || {
            ctx.memory(|memory| memory.area_rect(egui::Id::new("Configurações")))
                .expect("janela de Configurações aberta")
                .width()
        };
        let mut width_after_5 = 0.0;
        let mut width_after_20 = 0.0;
        for step in 1..=20 {
            let _ = run(&mut app, vec![]);
            if step == 5 {
                width_after_5 = modal_width();
            }
            if step == 20 {
                width_after_20 = modal_width();
            }
        }
        assert!(
            width_after_20 <= 480.0,
            "janela de Configurações expandiu além do limite na aba Conta: {width_after_20}"
        );
        assert!(
            (width_after_20 - width_after_5).abs() <= 1.0,
            "largura da aba Conta continuou crescendo entre frames: {width_after_5} -> {width_after_20}"
        );
    }

    #[test]
    fn compat_entering_room_switches_chat_channel_and_shows_attachments() {
        use lira_clean::lira_compat::transport::VoiceArea;
        let data = tempfile::tempdir().unwrap();
        let mut app = test_app(data.path());
        app.show_compat = true;
        {
            let mut state = app.compat.state();
            state.active = true;
            state.channels = vec![
                lira_room::ChannelEntry {
                    id: "general".into(),
                    name: "general".into(),
                },
                lira_room::ChannelEntry {
                    id: "social".into(),
                    name: "social".into(),
                },
            ];
            state.voice_areas = vec![
                VoiceArea {
                    zone_id: None,
                    house_id: None,
                    name: "Corredor Geral".into(),
                    selected: false,
                    occupants: vec![],
                },
                VoiceArea {
                    zone_id: Some("house-zone-igreja".into()),
                    house_id: Some("igreja".into()),
                    name: "Igreja".into(),
                    selected: true,
                    occupants: vec!["Player".into()],
                },
            ];
            state.messages = vec![lira_room::MessageEntry {
                id: "m-1".into(),
                sender_name: "Player".into(),
                channel_id: "zone:house-zone-igreja".into(),
                content: String::new(),
                attachment: Some(lira_room::AttachmentEntry {
                    id: "att-1".into(),
                    name: "prova.pdf".into(),
                    size: 2_097_152,
                    mime_type: "application/pdf".into(),
                    inline_bytes: Some(Arc::new(b"%PDF-1.7".to_vec())),
                    local_path: None,
                    sender_peer_id: "host-1".into(),
                    is_offer: false,
                }),
                mine: false,
            }];
        }
        let ctx = egui::Context::default();
        configure_ui(&ctx);
        ctx.enable_accesskit();
        let run = |app: &mut App| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1100.0, 720.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    egui::Panel::left("sidebar_test")
                        .exact_size(240.0)
                        .show_inside(ui, |ui| app.compat_sidebar(ui, &THEMES[0]));
                    egui::CentralPanel::default().show_inside(ui, |ui| {
                        app.compat_center(ui, &THEMES[0], None);
                    });
                },
            )
        };

        let _ = run(&mut app);
        let output = run(&mut app);
        assert_eq!(app.compat_channel, "zone:house-zone-igreja");
        assert!(accesskit_button(&output, "# Igreja").is_some());
        assert!(accesskit_button(&output, "Enviar arquivo").is_some());
        assert!(accesskit_button(&output, "Salvar prova.pdf").is_some());

        // Ao sair da sala de volta ao Corredor Geral, volta para #general.
        {
            let mut state = app.compat.state();
            state.voice_areas[0].selected = true;
            state.voice_areas[1].selected = false;
        }
        let _ = run(&mut app);
        let output = run(&mut app);
        assert_eq!(app.compat_channel, "general");
        assert!(accesskit_button(&output, "# Igreja").is_none());
        assert!(accesskit_button(&output, "Salvar prova.pdf").is_none());
    }
}
