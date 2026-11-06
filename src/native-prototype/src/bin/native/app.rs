use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering::Relaxed},
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};

use eframe::egui::{self, Color32, RichText, TextureHandle, TextureOptions};
use lira_clean::{
    call::{self, Action as CallAction},
    room::{Command, Conversation, GroupInfo, Snapshot},
    social::{self, Relationship},
    wire,
};
use lira_native_prototype::{FIXTURE_TITLE, audio, link::Kind, video};
use windows_capture::{monitor::Monitor, window::Window};

use crate::{Core, id, media::Media, room_error};

const THEMES: [(&str, Color32, Color32, Color32); 3] = [
    (
        "Noite",
        Color32::from_rgb(0xf3, 0xec, 0xff),
        Color32::from_rgb(0xd1, 0xb5, 0xff),
        Color32::from_rgb(0x82, 0x69, 0x98),
    ),
    (
        "Dia",
        Color32::from_rgb(0xff, 0xf3, 0xdf),
        Color32::from_rgb(0xf5, 0xcc, 0x85),
        Color32::from_rgb(0xa1, 0x84, 0x60),
    ),
    (
        "Natureza",
        Color32::from_rgb(0xee, 0xf8, 0xe9),
        Color32::from_rgb(0xb9, 0xe9, 0x9f),
        Color32::from_rgb(0x6b, 0x88, 0x62),
    ),
];

fn apply_theme(ctx: &egui::Context, theme: usize) {
    let (_, ink, accent, rule) = THEMES[theme];
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = Color32::from_rgb(0x10, 0x0c, 0x18);
    visuals.window_fill = Color32::from_rgb(0x15, 0x10, 0x20);
    visuals.extreme_bg_color = Color32::from_rgb(0x10, 0x0c, 0x18);
    visuals.override_text_color = Some(ink);
    visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(0x1e, 0x16, 0x2b);
    visuals.widgets.hovered.bg_stroke.color = rule;
    visuals.widgets.active.bg_stroke.color = accent;
    visuals.selection.bg_fill = accent.gamma_multiply(0.35);
    visuals.selection.stroke.color = accent;
    ctx.set_visuals(visuals);
}

pub fn configure_ui(ctx: &egui::Context) {
    const PIXELIFY: &str = "Pixelify Sans";
    const MARTIAN: &str = "Martian Mono";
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
    let display = egui::FontFamily::Name(PIXELIFY.into());
    fonts
        .families
        .insert(display.clone(), vec![PIXELIFY.into(), MARTIAN.into()]);
    fonts
        .families
        .entry(egui::FontFamily::Monospace)
        .or_default()
        .insert(0, MARTIAN.into());
    ctx.set_fonts(fonts);
    ctx.global_style_mut(|style| {
        style
            .text_styles
            .insert(egui::TextStyle::Heading, egui::FontId::new(22.0, display));
    });
    apply_theme(ctx, 0);
}

enum Dialog {
    Group { name: String, code: String },
    Channel(String),
    Profile(social::Profile),
}

#[derive(Clone, Copy)]
enum ShareSource {
    Window(Window),
    Display(Monitor),
}

impl ShareSource {
    fn video(
        self,
        outgoing: lira_native_prototype::link::Outgoing,
    ) -> Result<video::Session, String> {
        match self {
            Self::Window(window) => video::start(window, outgoing),
            Self::Display(display) => video::start(display, outgoing),
        }
    }

    fn audio(self) -> Result<audio::Source, String> {
        match self {
            Self::Window(window) => window
                .process_id()
                .map(audio::Source::Window)
                .map_err(|error| error.to_string()),
            Self::Display(_) => Ok(audio::Source::System),
        }
    }
}

struct Recording {
    _job: audio::Job,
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
        let (result, rx) = mpsc::channel();
        Self {
            _job: audio::capture_with(source, media.outgoing(), result, profile, level),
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
    group: String,
    channel: String,
    friends: bool,
    friend: Option<String>,
    message: String,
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
    playback: Option<audio::Job>,
    playback_errors: Receiver<String>,
    playback_status: Sender<String>,
    sources: Vec<(ShareSource, String)>,
    selected_source: Option<usize>,
    show_share: bool,
    share_sound: bool,
    pictures: std::collections::BTreeMap<String, TextureHandle>,
    p2p: bool,
    theme: usize,
}

impl App {
    pub fn new(core: Core, media: Media, snapshot: Snapshot, quiet: bool, fixture: bool) -> Self {
        let (action_results, actions) = mpsc::channel();
        let (playback_status, playback_errors) = mpsc::channel();
        Self {
            group: snapshot.room.clone(),
            channel: snapshot.channel.clone(),
            core,
            media,
            snapshot,
            social: None,
            friends: false,
            friend: None,
            message: String::new(),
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
            playback: None,
            playback_errors,
            playback_status,
            sources: Vec::new(),
            selected_source: None,
            show_share: false,
            share_sound: false,
            pictures: Default::default(),
            p2p: false,
            theme: 0,
        }
    }

    fn profile_audio(&self) -> social::Audio {
        self.social
            .as_ref()
            .map(|view| view.profile.audio.clone())
            .unwrap_or_default()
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
                Ok(view) => self.media.sync(&session, view.peers),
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
            let view = self.call_action(session.clone(), CallAction::JoinNative)?;
            self.media.sync(&session, view.peers);
            self.call = Some(session);
            self.sources();
            let preferences = self.profile_audio();
            if !self.quiet {
                let mixer = self.media.mixer(preferences.sounds);
                self.playback = Some(audio::play_mixed(
                    preferences,
                    Arc::clone(&self.level),
                    self.playback_status.clone(),
                    mixer,
                ));
            }
            Ok(())
        });
        self.report(result);
    }

    fn leave(&mut self) {
        self.stop_share();
        self.stop_mic();
        self.playback = None;
        self.media.clear();
        self.pictures.clear();
        self.show_share = false;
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
            audio::Source::Microphone,
            &self.media,
            self.profile_audio(),
            Arc::clone(&self.level),
        ));
    }

    fn sources(&mut self) {
        self.selected_source = None;
        self.sources.clear();
        if let Ok(displays) = Monitor::enumerate() {
            self.sources.extend(
                displays
                    .into_iter()
                    .enumerate()
                    .map(|(i, display)| (ShareSource::Display(display), format!("Tela {}", i + 1))),
            );
        }
        match Window::enumerate() {
            Ok(windows) => {
                self.sources
                    .extend(windows.into_iter().filter_map(|window| {
                        let title = window.title().ok()?;
                        (!title.is_empty() && !title.starts_with("Lira - "))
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
        let outgoing = self.media.outgoing();
        let _ = outgoing.control(Kind::Share);
        match target.video(outgoing.clone()) {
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
        self.shared_audio = None;
        if let Some(screen) = self.screen.take() {
            let _ = screen.stop();
        }
        let _ = self.media.outgoing().control(Kind::StopShare);
    }

    fn check_media(&mut self) {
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
        if let Ok(error) = self.playback_errors.try_recv() {
            self.playback = None;
            self.notice = format!("Falha na saída de áudio: {error}");
        }
        while let Ok(result) = self.actions.try_recv() {
            self.report(result);
            self.next_refresh = Instant::now();
        }
    }

    fn select(&mut self, group: String, channel: String) {
        if self.friends || self.group != group {
            self.leave();
        }
        self.group = group;
        self.channel = channel;
        self.friends = false;
        self.friend = None;
        self.message.clear();
        self.next_refresh = Instant::now();
        self.refresh();
    }

    fn open_friends(&mut self, peer: Option<String>) {
        if !self.friends || self.friend != peer {
            self.leave();
        }
        self.friends = true;
        self.friend = peer;
        self.message.clear();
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
                        social::Action::Message { peer, id, text },
                        self.action_results.clone(),
                    );
                    self.message.clear();
                }
                Err(error) => self.notice = error,
            }
        } else if !self.friends {
            let result = self
                .core
                .action(|reply| Command::Send(self.conversation(), text, reply));
            if self.report(result) {
                self.message.clear();
                self.next_refresh = Instant::now();
            }
        }
    }

    fn group_rail(&mut self, ui: &mut egui::Ui) {
        if ui
            .add(
                egui::Button::new(
                    RichText::new("[ LIRA ]")
                        .monospace()
                        .color(Color32::from_rgb(203, 160, 249)),
                )
                .selected(self.friends),
            )
            .on_hover_text("Amizades do Lira")
            .clicked()
        {
            self.open_friends(None);
        }
        ui.separator();
        for group in self.snapshot.groups.clone() {
            let button = egui::Button::new(RichText::new(&group.name).monospace())
                .truncate()
                .corner_radius(14)
                .selected(!self.friends && group.code == self.group);
            if ui
                .add_sized([ui.available_width(), 31.0], button)
                .on_hover_text(&group.name)
                .clicked()
            {
                self.select(group.code, wire::GENERAL_CHANNEL.into());
            }
        }
        if ui
            .add(egui::Button::new("+").corner_radius(14))
            .on_hover_text("Criar ou entrar em grupo")
            .clicked()
        {
            self.dialog = Some(Dialog::Group {
                name: String::new(),
                code: String::new(),
            });
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        if self.friends {
            self.friends_list(ui);
        } else {
            ui.heading("Canais");
            for channel in self.snapshot.channels.clone() {
                if ui
                    .add(
                        egui::Button::new(format!("# {channel}")).selected(channel == self.channel),
                    )
                    .clicked()
                {
                    self.select(self.group.clone(), channel.clone());
                }
                for member in &self.snapshot.call_members {
                    if member.channel == channel {
                        let initial = member.name.chars().next().unwrap_or('?');
                        ui.horizontal(|ui| {
                            ui.add_space(12.0);
                            ui.label(RichText::new(format!("[{initial}] {}", member.name)).small());
                        });
                    }
                }
            }
            if ui.button("Criar canal").clicked() {
                self.dialog = Some(Dialog::Channel(String::new()));
            }
            ui.separator();
            self.people(ui);
        }
    }

    fn profile_dock(&mut self, ui: &mut egui::Ui) {
        if ui
            .button(format!("[ {} ]", self.snapshot.local.name))
            .on_hover_text("Editar perfil")
            .clicked()
            && let Some(view) = &self.social
        {
            self.dialog = Some(Dialog::Profile(view.profile.clone()));
            (self.inputs, self.outputs) = audio::devices();
        }
        if ui
            .button(format!("Tema · {}", THEMES[self.theme].0))
            .clicked()
        {
            self.theme = (self.theme + 1) % THEMES.len();
            apply_theme(ui.ctx(), self.theme);
        }
        if ui.button("Conexão P2P").clicked() {
            self.p2p = !self.p2p;
        }
        if self.p2p {
            for address in &self.snapshot.addresses {
                if ui
                    .button(address)
                    .on_hover_text("Copiar endereço")
                    .clicked()
                {
                    ui.ctx().copy_text(address.clone());
                }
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
                    if ui
                        .add(
                            egui::Button::new(format!("{} · {presence}", contact.card.name))
                                .selected(self.friend.as_ref() == Some(&contact.id)),
                        )
                        .clicked()
                    {
                        select = Some(contact.id.clone());
                    }
                }
            }
        }
        if let Some(peer) = select {
            self.open_friends(Some(peer));
        }
    }

    fn people(&mut self, ui: &mut egui::Ui) {
        ui.heading("Usuários");
        ui.label(format!("{} (você)", self.snapshot.local.name));
        for member in &self.snapshot.members {
            if member.id == self.snapshot.local.id {
                continue;
            }
            let response = ui.add(egui::Label::new(&member.name).sense(egui::Sense::click()));
            let contact = self
                .social
                .as_ref()
                .is_some_and(|view| view.contacts.iter().any(|contact| contact.id == member.id));
            if !contact {
                let mut invite = ui
                    .small_button(format!("Convidar {}", member.name))
                    .clicked();
                response.context_menu(|ui| {
                    if ui.button("Enviar solicitação de amizade").clicked() {
                        invite = true;
                        ui.close();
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
        }
    }

    fn center(&mut self, ui: &mut egui::Ui) {
        if self.friends && self.friend.is_none() {
            ui.heading("Amizades");
            ui.label("Escolha um amigo para conversar.");
            return;
        }
        let card = self
            .friend
            .as_ref()
            .and_then(|peer| {
                self.social
                    .as_ref()?
                    .contacts
                    .iter()
                    .find(|contact| &contact.id == peer)
            })
            .map(|contact| contact.card.clone());
        let name = card.as_ref().map(|card| card.name.as_str());
        ui.heading(
            name.map(str::to_owned)
                .unwrap_or_else(|| format!("# {}", self.channel)),
        );
        if let Some(card) = &card
            && !card.bio.is_empty()
        {
            ui.small(&card.bio);
        }
        self.call_ui(ui);
        egui::Panel::bottom("composer").show_inside(ui, |ui| {
            let entry = field(ui, "Mensagem", &mut self.message, false);
            let enter = entry.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            if ui.button("Enviar mensagem").clicked() || enter {
                self.send_text();
            }
            if !self.notice.is_empty() {
                ui.colored_label(Color32::LIGHT_RED, &self.notice);
            }
        });
        egui::ScrollArea::vertical()
            .id_salt("messages")
            .stick_to_bottom(true)
            .show(ui, |ui| {
                if self.friends {
                    if let Some(view) = &self.social {
                        for message in &view.messages {
                            let sender = if message.mine {
                                &view.profile.card.name
                            } else {
                                name.unwrap_or("Amigo")
                            };
                            ui.label(format!("{sender}: {}", message.text));
                        }
                    }
                } else {
                    for message in &self.snapshot.messages {
                        ui.label(format!("{}: {}", message.author.name, message.text));
                        if message.local_only {
                            ui.small("Só neste nó");
                        }
                    }
                }
            });
    }

    fn call_ui(&mut self, ui: &mut egui::Ui) {
        if self.call.is_none() {
            let label = if self.friends {
                "Entrar na chamada privada"
            } else {
                "Entrar na chamada"
            };
            if ui.button(label).clicked() {
                self.join();
            }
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
        ui.horizontal(|ui| {
            if ui.button("Sair da chamada").clicked() {
                self.leave();
            }
            if self.microphone.is_none() {
                if ui.button("Ativar microfone").clicked() {
                    self.start_mic();
                }
            } else if ui.button("Silenciar microfone").clicked() {
                self.stop_mic();
            }
        });
        if self.microphone.is_none() {
            ui.small("Microfone silenciado");
        } else if self.microphone.as_ref().is_some_and(|mic| mic.active) {
            ui.small(if self.profile_audio().noise {
                "Microfone ativo com RNNoise"
            } else {
                "Microfone ativo"
            });
        }
        if ui
            .add(egui::Button::new("Compartilhar tela").selected(self.show_share))
            .clicked()
        {
            self.show_share = !self.show_share;
        }
        if self.show_share {
            if self.screen.is_some() {
                if ui.button("Parar compartilhamento").clicked() {
                    self.stop_share();
                }
                if self.shared_audio.as_ref().is_some_and(|audio| audio.active) {
                    ui.small("Som da janela ativo");
                }
            } else {
                if ui.button("Atualizar janelas").clicked() {
                    self.sources();
                }
                egui::ScrollArea::vertical()
                    .id_salt("sources")
                    .max_height(88.0)
                    .show(ui, |ui| {
                        for (index, (_, title)) in self.sources.iter().enumerate() {
                            if ui
                                .add(
                                    egui::Button::new(title)
                                        .selected(self.selected_source == Some(index)),
                                )
                                .clicked()
                            {
                                self.selected_source = Some(index);
                            }
                        }
                    });
                ui.checkbox(&mut self.share_sound, "Compartilhar áudio da fonte");
                if ui
                    .add_enabled(
                        online > 0 && self.selected_source.is_some(),
                        egui::Button::new("Iniciar compartilhamento"),
                    )
                    .clicked()
                {
                    self.share();
                }
            }
        }
        self.pictures
            .retain(|id, _| peers.iter().any(|peer| &peer.person.id == id));
        for peer in peers {
            let Ok(mut incoming) = peer.incoming.lock() else {
                continue;
            };
            if incoming.joined && !incoming.microphone {
                ui.small(format!("Microfone de {} silenciado", peer.person.name));
            }
            if !incoming.sharing {
                self.pictures.remove(&peer.person.id);
                continue;
            }
            if let Some(image) = incoming.picture.take().and_then(video::decode) {
                if let Some(texture) = self.pictures.get_mut(&peer.person.id) {
                    texture.set(image, TextureOptions::LINEAR);
                } else {
                    self.pictures.insert(
                        peer.person.id.clone(),
                        ui.ctx()
                            .load_texture(&peer.person.id, image, TextureOptions::LINEAR),
                    );
                }
            }
            if let Some(texture) = self.pictures.get(&peer.person.id) {
                ui.small(format!("Tela de {}", peer.person.name));
                ui.add(
                    egui::Image::new(texture)
                        .max_width(ui.available_width())
                        .max_height(155.0),
                );
            }
            if incoming.window_level > 0.02 {
                ui.small("Som da janela recebido");
            }
        }
    }

    fn forms(&mut self, ctx: &egui::Context) {
        let Some(mut form) = self.dialog.take() else {
            return;
        };
        let mut open = true;
        let mut save = false;
        let title = match &form {
            Dialog::Group { .. } => "Grupo",
            Dialog::Channel(_) => "Canal",
            Dialog::Profile(_) => "Perfil e áudio",
        };
        egui::Window::new(title).open(&mut open).show(ctx, |ui| {
            match &mut form {
                Dialog::Group { name, code } => {
                    field(ui, "Nome do grupo", name, false);
                    field(ui, "Código do grupo", code, false);
                    save = ui.button("Confirmar grupo").clicked();
                }
                Dialog::Channel(code) => {
                    field(ui, "Código do canal", code, false);
                    save = ui.button("Confirmar canal").clicked();
                }
                Dialog::Profile(profile) => {
                    field(ui, "Nickname", &mut profile.card.name, false);
                    field(ui, "Descrição", &mut profile.card.bio, true);
                    let settings = &mut profile.audio;
                    device_picker(ui, "Entrada de áudio", &self.inputs, &mut settings.input, &mut settings.input_label);
                    device_picker(ui, "Saída de áudio", &self.outputs, &mut settings.output, &mut settings.output_label);
                    ui.add(egui::Slider::new(&mut settings.volume, 0..=200).text("Volume da saída %"));
                    ui.add(egui::Slider::new(&mut settings.microphone, 0..=200).text("Ganho do microfone %"));
                    ui.checkbox(&mut settings.noise, "Supressão de ruído RNNoise");
                    ui.checkbox(&mut settings.echo, "Cancelamento de eco do Windows");
                    ui.checkbox(&mut settings.attenuation, "Atenuar enquanto falo");
                    ui.checkbox(&mut settings.sounds, "Efeitos sonoros do Lira");
                    ui.small("As preferências de áudio são aplicadas ao abrir a próxima chamada ou microfone.");
                    save = ui.button("Salvar configurações").clicked();
                }
            }
            if !self.notice.is_empty() { ui.colored_label(Color32::LIGHT_RED, &self.notice); }
        });
        if save && self.save_dialog(&form) {
            open = false;
        }
        if open {
            self.dialog = Some(form);
        }
    }

    fn save_dialog(&mut self, form: &Dialog) -> bool {
        let result = match form {
            Dialog::Group { name, code } => wire::room_code(code.trim())
                .map_err(str::to_owned)
                .and_then(|code| {
                    let name = if name.trim().is_empty() {
                        code.clone()
                    } else {
                        name.trim().to_owned()
                    };
                    if name.chars().count() > 48 || name.chars().any(char::is_control) {
                        return Err("Use até 48 caracteres no nome do grupo.".to_owned());
                    }
                    self.core.action(|reply| {
                        Command::AddGroup(
                            GroupInfo {
                                name,
                                code: code.clone(),
                            },
                            reply,
                        )
                    })?;
                    self.select(code, wire::GENERAL_CHANNEL.into());
                    Ok(())
                }),
            Dialog::Channel(code) => wire::channel_code(code.trim())
                .map_err(str::to_owned)
                .and_then(|code| {
                    let group = self.group.clone();
                    self.core
                        .action(|reply| Command::AddChannel(group.clone(), code.clone(), reply))?;
                    self.select(group, code);
                    Ok(())
                }),
            Dialog::Profile(profile) => self
                .core
                .action(|reply| Command::SaveProfile(profile.clone(), reply)),
        };
        self.next_refresh = Instant::now();
        self.report(result)
    }
}

fn field(ui: &mut egui::Ui, name: &str, value: &mut String, multiline: bool) -> egui::Response {
    use egui::accesskit::{Action, ActionData};

    let id = ui.make_persistent_id(name);
    // egui 0.34 handles typing but needs this action for assistive text entry.
    if let Some(text) = ui.input(|input| {
        input
            .accesskit_action_requests(id, Action::SetValue)
            .filter_map(|request| match &request.data {
                Some(ActionData::Value(text)) => Some(text.to_string()),
                _ => None,
            })
            .last()
    }) {
        *value = if multiline {
            text
        } else {
            text.replace(['\r', '\n'], " ")
        };
    }
    let label = ui.label(name).id;
    let editor = if multiline {
        egui::TextEdit::multiline(value)
    } else {
        egui::TextEdit::singleline(value)
    };
    let response = ui.add(editor.id(id)).labelled_by(label);
    ui.ctx().accesskit_node_builder(id, |node| {
        node.add_action(Action::SetValue);
    });
    response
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
            if ui
                .selectable_label(id.is_empty(), "Padrão do sistema")
                .clicked()
            {
                id.clear();
                name.clear();
            }
            for (device, device_name) in devices {
                if ui.selectable_label(id == device, device_name).clicked() {
                    id.clone_from(device);
                    name.clone_from(device_name);
                }
            }
        });
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.check_media();
        self.refresh();
        let ctx = ui.ctx().clone();
        egui::Panel::left("group_rail")
            .exact_size(105.0)
            .show_inside(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| self.group_rail(ui));
            });
        egui::Panel::left("channels")
            .exact_size(180.0)
            .show_inside(ui, |ui| {
                egui::Panel::bottom("profile_dock").show_inside(ui, |ui| self.profile_dock(ui));
                egui::ScrollArea::vertical().show(ui, |ui| self.sidebar(ui));
            });
        egui::CentralPanel::default().show_inside(ui, |ui| self.center(ui));
        self.forms(&ctx);
        ctx.request_repaint_after(Duration::from_millis(80));
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.leave();
    }
}
