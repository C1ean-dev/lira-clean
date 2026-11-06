use std::{
    collections::BTreeMap,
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

#[path = "style.rs"]
mod style;

use style::{Icon, THEMES, Theme};

pub use style::configure as configure_ui;

enum Dialog {
    Group {
        name: String,
        code: String,
        joining: bool,
    },
    Channel(String),
    Profile {
        profile: social::Profile,
        audio_tab: bool,
    },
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

    fn select(&mut self, group: String, channel: String) {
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

    fn group_rail(&mut self, ui: &mut egui::Ui, theme: &Theme) {
        ui.vertical_centered(|ui| {
            if Icon::Lira
                .button(ui, "Amizades do Lira", 44.0, false, theme)
                .clicked()
            {
                self.open_friends(None);
            }
            theme.rule(ui);
            for group in self.snapshot.groups.clone() {
                let selected = !self.friends && group.code == self.group;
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
                if response.on_hover_text(&group.name).clicked() {
                    let channel = if self.group == group.code {
                        self.channel.clone()
                    } else {
                        wire::GENERAL_CHANNEL.into()
                    };
                    self.select(group.code, channel);
                }
            }
            theme.rule(ui);
            for (icon, label, joining) in [
                (Icon::Plus, "Criar grupo", false),
                (Icon::Join, "Entrar com código", true),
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

    fn sidebar(&mut self, ui: &mut egui::Ui, theme: &Theme) {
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
            let clicked = ui
                .push_id(&channel, |ui| {
                    ui.add_sized(
                        [ui.available_width(), 34.0],
                        egui::Button::new(format!("# {channel}"))
                            .truncate()
                            .frame_when_inactive(channel == self.channel)
                            .selected(channel == self.channel),
                    )
                    .clicked()
                })
                .inner;
            if clicked {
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
        ui.label(RichText::new("Código público").color(theme.muted).small());
        ui.add(egui::Label::new(RichText::new(&self.group).color(theme.accent)).truncate());
        if ui.button("Copiar código").clicked() {
            ui.ctx().copy_text(self.group.clone());
        }
        if ui
            .add(egui::Button::new("Conexão P2P").frame(false))
            .clicked()
        {
            self.p2p = !self.p2p;
        }
        if self.p2p {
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
        theme.rule(ui);
        let mut edit = false;
        ui.horizontal(|ui| {
            let name = &self.snapshot.local.name;
            style::avatar(ui, name, 30.0, theme);
            ui.allocate_ui_with_layout(
                egui::vec2((ui.available_width() - 36.0).max(36.0), 36.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    edit = ui
                        .add(
                            egui::Button::new(RichText::new(name).font(style::pixel(18.0)))
                                .truncate()
                                .frame(false),
                        )
                        .on_hover_text("Editar perfil")
                        .clicked();
                    ui.label(RichText::new("• Nó local").color(style::ONLINE).small());
                },
            );
            edit |= Icon::Settings
                .button(ui, "Editar perfil", 29.0, false, theme)
                .clicked();
        });
        if edit && let Some(view) = &self.social {
            self.notice.clear();
            self.dialog = Some(Dialog::Profile {
                profile: view.profile.clone(),
                audio_tab: false,
            });
            (self.inputs, self.outputs) = audio::devices();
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

    fn center(&mut self, ui: &mut egui::Ui, theme: &Theme) {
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
        let title = if self.friends {
            card.as_ref()
                .map_or_else(|| "Amizades".to_owned(), |card| card.name.clone())
        } else {
            format!("# {}", self.channel)
        };
        egui::Panel::top("chat_header")
            .exact_size(59.0)
            .show_separator_line(false)
            .frame(style::panel(style::CHAT, 20, 0))
            .show_inside(ui, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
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
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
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
            .show_separator_line(false)
            .frame(style::panel(style::CHAT, 20, 12))
            .show_inside(ui, |ui| self.composer(ui, name, theme));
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
        egui::ScrollArea::vertical()
            .id_salt("messages")
            .stick_to_bottom(true)
            .show(ui, |ui| {
                style::panel(style::CHAT, 20, 12).show(ui, |ui| {
                    if self.friends {
                        if let Some(view) = &self.social {
                            for message in &view.messages {
                                let sender = if message.mine {
                                    &view.profile.card.name
                                } else {
                                    name.unwrap_or("Amigo")
                                };
                                Self::message_row(ui, sender, &message.text, false, theme);
                            }
                        }
                    } else {
                        for message in &self.snapshot.messages {
                            Self::message_row(
                                ui,
                                &message.author.name,
                                &message.text,
                                message.local_only,
                                theme,
                            );
                        }
                    }
                });
            });
    }

    fn composer(&mut self, ui: &mut egui::Ui, friend: Option<&str>, theme: &Theme) {
        theme.rule(ui);
        let prompt = friend.map_or_else(
            || format!("Mensagem em #{}", self.channel),
            |name| format!("Mensagem para {name}"),
        );
        let mut send = false;
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 48.0).max(40.0);
            let entry = edit(ui, "Mensagem", &mut self.message, false, |editor| {
                editor
                    .hint_text(&prompt)
                    .desired_width(width)
                    .margin(egui::Margin::symmetric(10, 10))
            });
            send = entry.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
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
    }

    fn message_row(ui: &mut egui::Ui, sender: &str, text: &str, local: bool, theme: &Theme) {
        ui.horizontal_top(|ui| {
            style::avatar(ui, sender, 32.0, theme);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.label(
                    RichText::new(sender)
                        .font(style::pixel(18.0))
                        .color(theme.accent),
                );
                let content = ui.label(text);
                content.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Label,
                        true,
                        format!("{sender}: {text}"),
                    )
                });
                if local {
                    ui.label(RichText::new("Só neste nó").small().color(theme.muted));
                }
            });
        });
        ui.add_space(6.0);
    }

    fn call_ui(&mut self, ui: &mut egui::Ui, theme: &Theme) {
        style::panel(style::CHAT, 20, 8).show(ui, |ui| self.call_controls(ui, theme));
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

    fn share_picker(&mut self, ctx: &egui::Context) {
        if !self.show_share || self.call.is_none() {
            return;
        }
        let mut open = true;
        egui::Window::new("Compartilhar tela")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(420.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label("Escolha um monitor ou uma janela.");
                if ui.button("Atualizar janelas").clicked() {
                    self.sources();
                }
                egui::ScrollArea::vertical()
                    .id_salt("sources")
                    .max_height(208.0)
                    .show(ui, |ui| {
                        for (index, (_, title)) in self.sources.iter().enumerate() {
                            if ui
                                .add_sized(
                                    [ui.available_width(), 32.0],
                                    egui::Button::new(title)
                                        .truncate()
                                        .selected(self.selected_source == Some(index)),
                                )
                                .on_hover_text(title)
                                .clicked()
                            {
                                self.selected_source = Some(index);
                            }
                        }
                    });
                ui.checkbox(&mut self.share_sound, "Compartilhar áudio da fonte");
                let online = self
                    .media
                    .peers()
                    .iter()
                    .any(|peer| peer.online.load(Relaxed));
                if ui
                    .add_enabled(
                        online && self.selected_source.is_some(),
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
    }

    fn forms(&mut self, ctx: &egui::Context) {
        let Some(mut form) = self.dialog.take() else {
            return;
        };
        let mut open = true;
        let mut save = false;
        let title = match &form {
            Dialog::Group { joining: true, .. } => "Entrar com código",
            Dialog::Group { .. } => "Criar grupo",
            Dialog::Channel(_) => "Criar canal",
            Dialog::Profile { .. } => "Configurações",
        };
        egui::Window::new(title)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(360.0)
            .max_height(440.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                match &mut form {
                    Dialog::Group {
                        name,
                        code,
                        joining,
                    } => {
                        if !*joining {
                            field(ui, "Nome do grupo", name, false);
                        }
                        ui.label(
                            RichText::new("Compartilhe o código com quem vai participar.").weak(),
                        );
                        field(ui, "Código do grupo", code, false);
                        save = ui.button("Confirmar grupo").clicked();
                    }
                    Dialog::Channel(code) => {
                        field(ui, "Código do canal", code, false);
                        save = ui.button("Confirmar canal").clicked();
                    }
                    Dialog::Profile { profile, audio_tab } => {
                        save = self.profile_form(ui, profile, audio_tab);
                    }
                }
                if !self.notice.is_empty() {
                    ui.colored_label(Color32::LIGHT_RED, &self.notice);
                }
            });
        if save && self.save_dialog(&form) {
            open = false;
        }
        if open {
            self.dialog = Some(form);
        }
    }

    fn profile_form(
        &self,
        ui: &mut egui::Ui,
        profile: &mut social::Profile,
        audio_tab: &mut bool,
    ) -> bool {
        ui.horizontal(|ui| {
            for (label, audio) in [("Seu perfil", false), ("Voz e áudio", true)] {
                if ui
                    .add(egui::Button::new(label).selected(*audio_tab == audio))
                    .clicked()
                {
                    *audio_tab = audio;
                }
            }
        });
        ui.separator();
        egui::ScrollArea::vertical()
            .max_height(300.0)
            .show(ui, |ui| {
                if *audio_tab {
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
                    ui.add(
                        egui::Slider::new(&mut settings.volume, 0..=200).text("Volume da saída %"),
                    );
                    ui.add(
                        egui::Slider::new(&mut settings.microphone, 0..=200)
                            .text("Ganho do microfone %"),
                    );
                    ui.heading("Processamento");
                    ui.checkbox(&mut settings.noise, "Supressão de ruído RNNoise");
                    ui.checkbox(&mut settings.echo, "Cancelamento de eco do Windows");
                    ui.checkbox(&mut settings.attenuation, "Atenuar enquanto falo");
                    ui.checkbox(&mut settings.sounds, "Efeitos sonoros do Lira");
                    ui.small(
                        "As preferências são aplicadas ao abrir a próxima chamada ou microfone.",
                    );
                } else {
                    ui.label("Seu nome e sua descrição aparecem para seus amigos.");
                    field(ui, "Nickname", &mut profile.card.name, false);
                    field(ui, "Descrição", &mut profile.card.bio, true);
                }
            });
        ui.separator();
        ui.button("Salvar configurações").clicked()
    }

    fn save_dialog(&mut self, form: &Dialog) -> bool {
        let result = match form {
            Dialog::Group { name, code, .. } => wire::room_code(code.trim())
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
            Dialog::Profile { profile, .. } => self
                .core
                .action(|reply| Command::SaveProfile(profile.clone(), reply)),
        };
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

fn edit<'a>(
    ui: &mut egui::Ui,
    name: &str,
    value: &'a mut String,
    multiline: bool,
    configure: impl FnOnce(egui::TextEdit<'a>) -> egui::TextEdit<'a>,
) -> egui::Response {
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
    let editor = if multiline {
        egui::TextEdit::multiline(value)
    } else {
        egui::TextEdit::singleline(value)
    };
    let response = ui.add(configure(editor.id(id)));
    ui.ctx().accesskit_node_builder(id, |node| {
        node.set_label(name);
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
        let theme = &THEMES[self.theme];
        egui::Panel::left("group_rail")
            .exact_size(66.0)
            .frame(
                style::panel(style::RAIL, 6, 8)
                    .stroke(egui::Stroke::new(1.0_f32, theme.rule.gamma_multiply(0.43))),
            )
            .show_inside(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| self.group_rail(ui, theme));
            });
        egui::Panel::left("channels")
            .exact_size(180.0)
            .frame(
                style::panel(style::SIDEBAR, 0, 0)
                    .stroke(egui::Stroke::new(1.0_f32, theme.rule.gamma_multiply(0.43))),
            )
            .show_inside(ui, |ui| {
                egui::Panel::top("group_header")
                    .exact_size(59.0)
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
                            let title = if self.friends { "Amizades" } else { group_name };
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
                egui::Panel::bottom("profile_dock")
                    .show_separator_line(false)
                    .frame(style::panel(style::SIDEBAR, 10, 8))
                    .show_inside(ui, |ui| self.profile_dock(ui, theme));
                egui::ScrollArea::vertical().show(ui, |ui| {
                    style::panel(style::SIDEBAR, 12, 8).show(ui, |ui| self.sidebar(ui, theme));
                });
            });
        egui::CentralPanel::default()
            .frame(style::panel(style::CHAT, 0, 0))
            .show_inside(ui, |ui| self.center(ui, theme));
        self.share_picker(&ctx);
        self.forms(&ctx);
        ctx.request_repaint_after(Duration::from_millis(80));
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.leave();
    }
}
