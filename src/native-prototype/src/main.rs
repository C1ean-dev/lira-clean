#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{
    error::Error,
    io::{self, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    process::{Child, Command},
    sync::{
        Arc,
        atomic::Ordering::Relaxed,
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};

use eframe::egui::{self, Color32, RichText, TextureHandle, TextureOptions, ViewportBuilder};
#[cfg(windows)]
use windows_capture::window::Window;
#[cfg(not(windows))]
type Window = ();

use lira_native_prototype::{
    audio,
    link::{Kind, Link, Outgoing},
    video,
};

const TITLE: &str = "Lira Nativo";
const SECRET_ENV: &str = "LIRA_NATIVE_PROTOTYPE_SECRET";
const PORT_ENV: &str = "LIRA_NATIVE_PROTOTYPE_PORT";

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let flag = |name: &str| args.iter().any(|arg| arg == name);
    if flag("--fonte-teste") {
        return lira_native_prototype::run_fixture().map_err(Into::into);
    }
    let quiet = flag("--mute-audio");
    let fixture = quiet && flag("--fixture-audio");
    let nara = flag("--segunda-conta");
    let (socket, _child) = if nara {
        (connect_to_mika()?, None)
    } else {
        open_pair(quiet, fixture)?
    };
    let link = Link::open(socket, quiet)?;
    let name = if nara { "Nara" } else { "Mika" };
    let marker = if quiet { " [--muted]" } else { "" };
    let title = format!("{TITLE} - {name}{marker}");
    let options = eframe::NativeOptions {
        persist_window: false,
        viewport: ViewportBuilder::default()
            .with_inner_size([490.0, 650.0])
            .with_min_inner_size([370.0, 500.0])
            .with_position([if nara { 540.0 } else { 24.0 }, 70.0]),
        ..Default::default()
    };
    eframe::run_native(
        &title,
        options,
        Box::new(move |context| {
            context.egui_ctx.set_visuals(egui::Visuals::dark());
            Ok(Box::new(Prototype::new(name, link, quiet, fixture)))
        }),
    )?;
    Ok(())
}

struct SecondAccount(Child);

impl Drop for SecondAccount {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn open_pair(
    quiet: bool,
    fixture: bool,
) -> Result<(TcpStream, Option<SecondAccount>), Box<dyn Error>> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let mut nonce = [0; 32];
    getrandom::fill(&mut nonce).map_err(|error| io::Error::other(error.to_string()))?;
    let secret: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
    let mut process = Command::new(std::env::current_exe()?);
    process
        .arg("--segunda-conta")
        .env(PORT_ENV, listener.local_addr()?.port().to_string())
        .env(SECRET_ENV, &secret);
    if quiet {
        process.arg("--mute-audio");
    }
    if fixture {
        process.arg("--fixture-audio");
    }
    let child = SecondAccount(process.spawn()?);

    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        match listener.accept() {
            Ok((mut socket, _)) => {
                socket.set_nonblocking(false)?;
                socket.set_read_timeout(Some(Duration::from_millis(500)))?;
                let mut offered = [0; 64];
                if socket.read_exact(&mut offered).is_ok() && offered == secret.as_bytes() {
                    socket.set_read_timeout(None)?;
                    return Ok((socket, Some(child)));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(40))
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "Nara não conectou ao protótipo local",
    )
    .into())
}

fn connect_to_mika() -> Result<TcpStream, Box<dyn Error>> {
    let port = std::env::var(PORT_ENV)?.parse::<u16>()?;
    let secret = std::env::var(SECRET_ENV)?;
    let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    socket.write_all(secret.as_bytes())?;
    Ok(socket)
}

struct Capture {
    _job: audio::Job,
    status: Receiver<Result<(), String>>,
    active: bool,
}

impl Capture {
    fn start(source: audio::Source, outgoing: Outgoing) -> Self {
        let (tx, status) = mpsc::channel();
        Self {
            _job: audio::capture(source, outgoing, tx),
            status,
            active: false,
        }
    }

    fn update(&mut self) -> Result<(), String> {
        while let Ok(result) = self.status.try_recv() {
            result?;
            self.active = true;
        }
        Ok(())
    }
}

struct Prototype {
    name: &'static str,
    link: Link,
    quiet: bool,
    fixture: bool,
    microphone: Option<Capture>,
    shared_audio: Option<Capture>,
    screen: Option<video::Session>,
    playback: Option<audio::Job>,
    playback_error: Receiver<String>,
    windows: Vec<(Window, String)>,
    selected: Option<usize>,
    texture: Option<TextureHandle>,
    notice: String,
}

impl Prototype {
    fn new(name: &'static str, link: Link, quiet: bool, fixture: bool) -> Self {
        let (errors, playback_error) = mpsc::channel();
        let playback = (!quiet).then(|| audio::play(Arc::clone(&link.incoming), errors));
        let mut app = Self {
            name,
            link,
            quiet,
            fixture,
            microphone: None,
            shared_audio: None,
            screen: None,
            playback,
            playback_error,
            windows: Vec::new(),
            selected: None,
            texture: None,
            notice: String::new(),
        };
        app.refresh_windows();
        app
    }

    fn refresh_windows(&mut self) {
        self.selected = None;
        #[cfg(windows)]
        match Window::enumerate() {
            Ok(windows) => {
                self.windows = windows
                    .into_iter()
                    .filter_map(|window| {
                        let title = window.title().ok()?;
                        (!title.is_empty() && !title.starts_with(TITLE)).then_some((window, title))
                    })
                    .collect();
                if self.fixture {
                    self.windows
                        .sort_by_key(|(_, title)| title != lira_native_prototype::FIXTURE_TITLE);
                }
            }
            Err(error) => self.notice = error.to_string(),
        }
        #[cfg(not(windows))]
        {
            self.windows.clear();
            self.notice = "Compartilhamento de janela indisponível nesta plataforma.".into();
        }
    }

    fn send(&mut self, kind: Kind) -> bool {
        if let Err(error) = self.link.outgoing.control(kind) {
            self.notice = error.to_string();
            return false;
        }
        true
    }

    fn join(&mut self) {
        if self.send(Kind::Join) {
            self.link.joined.store(true, Relaxed);
            self.notice.clear();
        }
    }

    fn leave(&mut self) {
        self.stop_share();
        self.stop_mic();
        self.link.joined.store(false, Relaxed);
        if let Ok(mut remote) = self.link.incoming.lock() {
            remote.clear_media();
        }
        self.texture = None;
        self.send(Kind::Leave);
    }

    fn stop_mic(&mut self) {
        if self.microphone.take().is_some() {
            self.send(Kind::MuteMic);
        }
    }

    fn start_mic(&mut self) {
        if self.send(Kind::OpenMic) {
            self.notice.clear();
            self.microphone = Some(Capture::start(
                audio::Source::Microphone,
                self.link.outgoing.clone(),
            ));
        }
    }

    fn stop_share(&mut self) {
        self.shared_audio = None;
        if let Some(capture) = self.screen.take() {
            let _ = capture.stop();
            self.send(Kind::StopShare);
        }
    }

    fn start_share(&mut self) {
        #[cfg(not(windows))]
        {
            self.notice = "Compartilhamento de janela indisponível nesta plataforma.".into();
        }
        #[cfg(windows)]
        {
            let Some((window, title)) = self.selected.and_then(|index| self.windows.get(index))
            else {
                return;
            };
            let window = *window;
            let source = if self.fixture && title == lira_native_prototype::FIXTURE_TITLE {
                audio::Source::Fixture
            } else {
                match window.process_id() {
                    Ok(pid) => audio::Source::Window(pid),
                    Err(error) => {
                        self.notice = error.to_string();
                        return;
                    }
                }
            };
            if !self.send(Kind::Share) {
                return;
            }
            match video::start(window, self.link.outgoing.clone()) {
                Ok(screen) => {
                    self.notice.clear();
                    self.screen = Some(screen);
                    self.shared_audio = Some(Capture::start(source, self.link.outgoing.clone()));
                }
                Err(error) => {
                    self.send(Kind::StopShare);
                    self.notice = error;
                }
            }
        }
    }

    fn refresh_media(&mut self) {
        if let Some(microphone) = &mut self.microphone
            && let Err(error) = microphone.update()
        {
            self.stop_mic();
            self.notice = format!("Falha ao abrir o microfone: {error}");
        }
        if let Some(shared_audio) = &mut self.shared_audio
            && let Err(error) = shared_audio.update()
        {
            self.shared_audio = None;
            self.notice = format!("Falha ao capturar o som da janela: {error}");
        }
        if self
            .screen
            .as_ref()
            .is_some_and(video::Session::is_finished)
        {
            self.stop_share();
            self.notice = "A janela compartilhada foi fechada.".to_owned();
        }
        if let Ok(error) = self.playback_error.try_recv() {
            self.playback = None;
            self.notice = format!("Falha na saída de som: {error}");
        }
    }

    fn interface(&mut self, ui: &mut egui::Ui) {
        self.refresh_media();
        let (connected, remote_joined, sharing, remote_mic, window_level, voice_level, picture) =
            if let Ok(mut remote) = self.link.incoming.lock() {
                (
                    remote.connected,
                    remote.joined,
                    remote.sharing,
                    remote.microphone,
                    remote.window_level,
                    remote.voice_level,
                    remote.picture.take(),
                )
            } else {
                (false, false, false, false, 0.0, 0.0, None)
            };
        let joined = self.link.joined.load(Relaxed);
        if !connected && joined {
            self.stop_share();
            self.stop_mic();
            self.link.joined.store(false, Relaxed);
        }
        let in_call = joined && remote_joined;
        if !in_call && self.screen.is_some() {
            self.stop_share();
        }
        if in_call && sharing {
            if let Some(image) = picture.and_then(video::decode) {
                if let Some(texture) = &mut self.texture {
                    texture.set(image, TextureOptions::LINEAR);
                } else {
                    self.texture = Some(ui.ctx().load_texture(
                        "janela remota",
                        image,
                        TextureOptions::LINEAR,
                    ));
                }
            }
        } else {
            self.texture = None;
        }

        ui.heading(
            RichText::new(format!("[ LIRA NATIVO ] {}", self.name))
                .monospace()
                .color(Color32::from_rgb(208, 176, 255)),
        );
        ui.label("Protótipo de mídia · duas contas locais");
        if self.quiet {
            ui.label("[--muted] Saída local silenciada");
        }
        ui.separator();
        ui.label(if in_call {
            "Chamada conectada"
        } else if !connected {
            "Outra conta desconectada"
        } else {
            "Contas conectadas no mesmo PC"
        });
        ui.horizontal(|ui| {
            if joined {
                if ui.button("Sair da chamada").clicked() {
                    self.leave();
                }
            } else if ui
                .add_enabled(connected, egui::Button::new("Entrar na chamada"))
                .clicked()
            {
                self.join();
            }
            let label = if self.microphone.is_some() {
                "Silenciar microfone"
            } else {
                "Ativar microfone"
            };
            if ui
                .add_enabled(joined && connected, egui::Button::new(label))
                .clicked()
            {
                if self.microphone.is_some() {
                    self.stop_mic();
                } else {
                    self.start_mic();
                }
            }
        });
        ui.label(match &self.microphone {
            None => "Microfone silenciado",
            Some(mic) if mic.active => "Microfone ativo com RNNoise",
            Some(_) => "Abrindo microfone",
        });

        ui.separator();
        ui.heading("Compartilhar janela");
        if self.screen.is_some() {
            if ui.button("Parar compartilhamento").clicked() {
                self.stop_share();
            }
            ui.label(
                if self.shared_audio.as_ref().is_some_and(|audio| audio.active) {
                    "Som da janela ativo"
                } else {
                    "Capturando imagem da janela"
                },
            );
        } else {
            if ui.button("Atualizar janelas").clicked() {
                self.refresh_windows();
            }
            egui::ScrollArea::vertical()
                .id_salt("janelas")
                .max_height(110.0)
                .show(ui, |ui| {
                    for (index, (_, title)) in self.windows.iter().enumerate() {
                        let choice =
                            egui::Button::new(title).selected(self.selected == Some(index));
                        if ui.add(choice).clicked() {
                            self.selected = Some(index);
                        }
                    }
                });
            if ui
                .add_enabled(
                    in_call && self.selected.is_some(),
                    egui::Button::new("Compartilhar janela com som"),
                )
                .clicked()
            {
                self.start_share();
            }
        }

        ui.separator();
        ui.heading("Recebido na chamada");
        if in_call {
            ui.label(if remote_mic {
                "Microfone remoto ativo"
            } else {
                "Microfone remoto silenciado"
            });
            ui.label(if voice_level >= 0.02 {
                "Som do microfone recebido"
            } else {
                "Aguardando som do microfone"
            });
            ui.label(if window_level >= 0.02 {
                "Som da janela recebido"
            } else {
                "Aguardando som da janela"
            });
            if let Some(texture) = &self.texture {
                ui.label("Imagem recebida");
                ui.add(
                    egui::Image::new(texture)
                        .max_width(ui.available_width())
                        .max_height(220.0),
                );
            }
        }
        if !self.notice.is_empty() {
            ui.colored_label(Color32::LIGHT_RED, &self.notice);
        }
        ui.ctx().request_repaint_after(Duration::from_millis(60));
    }
}

impl eframe::App for Prototype {
    fn persist_egui_memory(&self) -> bool {
        false
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show_inside(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| self.interface(ui));
        });
    }
}

impl Drop for Prototype {
    fn drop(&mut self) {
        self.stop_share();
        self.stop_mic();
    }
}
