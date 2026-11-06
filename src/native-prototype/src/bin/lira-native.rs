#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[path = "native/app.rs"]
mod app;
#[path = "native/media.rs"]
mod media;

use std::{
    error::Error,
    io,
    path::PathBuf,
    process::{Child, Command as Process},
    sync::mpsc::Sender,
    thread,
    time::{Duration, Instant},
};

use eframe::egui;
use libp2p::Multiaddr;
use lira_clean::{
    room::{Command, Conversation, Handle, Node, RoomError},
    wire,
};
use tokio::{runtime::Runtime, sync::oneshot};

pub type ErrorBox = Box<dyn Error + Send + Sync>;

struct Options {
    name: String,
    peers: Vec<Multiaddr>,
    directory: PathBuf,
    local_pair: bool,
    second: bool,
    quiet: bool,
    fixture: bool,
    show_fixture: bool,
}

impl Options {
    fn parse() -> Result<Self, ErrorBox> {
        let mut args = std::env::args_os().skip(1);
        let mut result = Self {
            name: "Visitante".into(),
            peers: Vec::new(),
            directory: std::env::var_os("APPDATA")
                .map(PathBuf::from)
                .ok_or_else(|| io::Error::other("Pasta de dados do Windows indisponível"))?
                .join("Lira Nativo"),
            local_pair: false,
            second: false,
            quiet: false,
            fixture: false,
            show_fixture: false,
        };
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("--nome") => {
                    let value = args
                        .next()
                        .ok_or_else(|| io::Error::other("Informe o nome"))?;
                    result.name =
                        wire::nickname(&value.to_string_lossy()).map_err(io::Error::other)?;
                }
                Some("--peer") => {
                    let value = args
                        .next()
                        .ok_or_else(|| io::Error::other("Informe o endereço P2P"))?;
                    result.peers.push(
                        wire::peer_address(&value.to_string_lossy()).map_err(io::Error::other)?,
                    );
                }
                Some("--dados") => {
                    result.directory = args
                        .next()
                        .map(PathBuf::from)
                        .ok_or_else(|| io::Error::other("Informe a pasta de dados"))?
                }
                Some("--duas-contas") => result.local_pair = true,
                Some("--segunda-conta") => result.second = true,
                Some("--mute-audio") => result.quiet = true,
                Some("--fixture-audio") => result.fixture = true,
                Some("--fonte-teste") => result.show_fixture = true,
                _ => return Err(io::Error::other("Argumento do Lira Nativo inválido").into()),
            }
        }
        result.fixture &= result.quiet;
        Ok(result)
    }
}

pub struct Core {
    pub runtime: Runtime,
    handle: Handle,
}

impl Core {
    fn start(options: &Options) -> Result<(Self, libp2p_stream::Control), ErrorBox> {
        let runtime = Runtime::new()?;
        let profile = if options.local_pair || options.second {
            options
                .directory
                .join("teste")
                .join(if options.second { "Nara" } else { "Mika" })
        } else {
            options.directory.join("profile")
        };
        let (node, handle) = {
            let _guard = runtime.enter();
            Node::new(
                "sala-lira".into(),
                options.name.clone(),
                !options.local_pair && !options.second,
                "/ip4/0.0.0.0/udp/0/quic-v1".parse()?,
                options.peers.clone(),
                Some(&profile),
            )?
        };
        let streams = node.native_streams();
        runtime.spawn(node.run());
        Ok((Self { runtime, handle }, streams))
    }

    pub fn ask<T: Send>(
        &self,
        build: impl FnOnce(oneshot::Sender<T>) -> Command,
    ) -> Result<T, String> {
        let (tx, rx) = oneshot::channel();
        self.handle
            .try_send(build(tx))
            .map_err(|_| "Nó P2P indisponível.".to_owned())?;
        self.runtime
            .block_on(async { tokio::time::timeout(Duration::from_millis(180), rx).await })
            .map_err(|_| "O nó P2P demorou a responder.".to_owned())?
            .map_err(|_| "O nó P2P foi encerrado.".to_owned())
    }

    pub fn action(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<(), RoomError>>) -> Command,
    ) -> Result<(), String> {
        self.ask(build)?.map_err(room_error)
    }

    pub fn background(
        &self,
        action: lira_clean::social::Action,
        result: Sender<Result<(), String>>,
    ) {
        let handle = self.handle.clone();
        self.runtime.spawn(async move {
            let (tx, rx) = oneshot::channel();
            let outcome = match handle.send(Command::SocialAction(action, tx)).await {
                Ok(()) => rx
                    .await
                    .map_err(|_| "Nó P2P indisponível.".to_owned())
                    .and_then(|result| result.map_err(room_error)),
                Err(_) => Err("Nó P2P indisponível.".to_owned()),
            };
            let _ = result.send(outcome);
        });
    }
}

pub fn room_error(error: RoomError) -> String {
    use lira_clean::call::Error;
    match error {
        RoomError::UnknownGroup => "Grupo não encontrado.",
        RoomError::GroupLimit => "Limite de grupos atingido.",
        RoomError::UnknownChannel => "Canal não encontrado.",
        RoomError::ChannelLimit => "Limite de canais atingido.",
        RoomError::Social(message) => message,
        RoomError::Call(Error::Taken) => "Já existe uma chamada para esta conta.",
        RoomError::Call(Error::Inactive) => "Esta chamada terminou.",
        RoomError::Call(Error::PeerGone) => "A outra conta saiu da chamada.",
        RoomError::Call(Error::Invalid) | RoomError::Unavailable => "A operação está indisponível.",
    }
    .to_owned()
}

pub fn id() -> Result<String, String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

struct Second(Child);

impl Drop for Second {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn open_second(core: &Core, options: &Options) -> Result<Second, ErrorBox> {
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let snapshot = core
            .ask(|reply| Command::Snapshot(Conversation::default(), reply))
            .map_err(io::Error::other)?;
        if let Some(address) = snapshot
            .addresses
            .iter()
            .find(|address| address.starts_with("/ip4/127.0.0.1/"))
        {
            let mut command = Process::new(std::env::current_exe()?);
            command
                .args(["--segunda-conta", "--nome", "Nara", "--peer", address])
                .arg("--dados")
                .arg(&options.directory);
            if options.quiet {
                command.arg("--mute-audio");
            }
            if options.fixture {
                command.arg("--fixture-audio");
            }
            return Ok(Second(command.spawn()?));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("A conta Mika não publicou o endereço P2P.").into());
        }
        thread::sleep(Duration::from_millis(40));
    }
}

fn main() -> Result<(), ErrorBox> {
    if let Err(error) = run() {
        let message = error.to_string();
        let _ = eframe::run_ui_native(
            "Lira Nativo - Falha ao iniciar",
            Default::default(),
            move |ui, _| {
                ui.heading("Falha ao iniciar o Lira");
                ui.label(&message);
            },
        );
        return Err(error);
    }
    Ok(())
}

fn window_icon() -> Option<egui::IconData> {
    let ico = include_bytes!("../../../../desktop/lira.ico");
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    let entries = ico.get(6..6 + count * 16)?;
    let entry = entries
        .as_chunks::<16>()
        .0
        .iter()
        .find(|entry| entry[0] == 48)?;
    let len = u32::from_le_bytes(entry[8..12].try_into().ok()?) as usize;
    let offset = u32::from_le_bytes(entry[12..16].try_into().ok()?) as usize;
    eframe::icon_data::from_png_bytes(ico.get(offset..offset.checked_add(len)?)?).ok()
}

fn run() -> Result<(), ErrorBox> {
    let mut options = Options::parse()?;
    if options.show_fixture {
        return lira_native_prototype::run_fixture()
            .map_err(|error| io::Error::other(error.to_string()).into());
    }
    if options.local_pair {
        options.name = "Mika".into();
    }
    let (core, control) = Core::start(&options)?;
    let _second = if options.local_pair {
        Some(open_second(&core, &options)?)
    } else {
        None
    };
    let snapshot = core
        .ask(|reply| Command::Snapshot(Conversation::default(), reply))
        .map_err(io::Error::other)?;
    let media = media::Media::new(
        core.runtime.handle().clone(),
        snapshot.local.id.parse()?,
        control,
        options.quiet,
    )?;
    let marker = if options.quiet { " [--muted]" } else { "" };
    let title = format!("Lira Clean Nativo — {}{marker}", snapshot.local.name);
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1100.0, 720.0])
        .with_min_inner_size([640.0, 530.0]);
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(icon);
    }
    if options.local_pair || options.second {
        viewport = viewport
            .with_inner_size([660.0, 650.0])
            .with_position([if options.second { 675.0 } else { 14.0 }, 46.0]);
    }
    let native = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        &title,
        native,
        Box::new(move |context| {
            app::configure_ui(&context.egui_ctx);
            Ok(Box::new(app::App::new(
                core,
                media,
                snapshot,
                options.quiet,
                options.fixture,
            )))
        }),
    )
    .map_err(|error| io::Error::other(error.to_string()))?;
    Ok(())
}
