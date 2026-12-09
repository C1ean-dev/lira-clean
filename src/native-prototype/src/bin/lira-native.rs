#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[path = "native/app.rs"]
mod app;
#[path = "native/context.rs"]
mod context;
#[path = "native/files.rs"]
mod files;
#[path = "native/lira_room.rs"]
mod lira_room;
#[path = "native/lira_social.rs"]
mod lira_social;
#[path = "native/media.rs"]
mod media;
#[path = "native/network.rs"]
mod network;
#[path = "native/reports.rs"]
mod reports;
#[cfg_attr(windows, path = "native/tray.rs")]
#[cfg_attr(not(windows), path = "native/tray_stub.rs")]
mod tray;
#[path = "native/updates.rs"]
mod updates;
#[path = "native/window.rs"]
mod window;

use std::{
    error::Error,
    io::{self, Read as _, Write as _},
    path::PathBuf,
    process::{Child, Command as Process, Stdio},
    sync::{Arc, Mutex, mpsc::Sender},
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
    bootstrap: Vec<Multiaddr>,
    no_discovery: bool,
    relay_only: bool,
    p2p_config: Option<PathBuf>,
    listen: Multiaddr,
    directory: PathBuf,
    local_pair: bool,
    second: bool,
    quiet: bool,
    fixture: bool,
    file_rate: Option<u64>,
    show_fixture: bool,
    report_endpoint: Option<String>,
    update_endpoint: Option<String>,
    catalog_endpoint: Option<String>,
    /// Teste local da sala do Lira normal (exige --fixture-audio
    /// --mute-audio): convite para entrar ao abrir, chat opcional após
    /// conectar e overrides de signaling/TURN em loopback.
    lira_invite: Option<String>,
    lira_chat: Option<String>,
    lira_signaling: Option<String>,
    lira_turn: Option<String>,
    lira_turn_user: Option<String>,
    lira_turn_pass: Option<String>,
    lira_relay_only: bool,
    /// Fixture local de salas/amigos/conta do Lira normal.
    lira_hub: Option<String>,
    lira_account: Option<String>,
    lira_screen: Option<String>,
    lira_seed: bool,
}

/// Pasta de dados padrão: `%APPDATA%\Lira Nativo` no Windows;
/// `~/.local/share/Lira Nativo` fora dele (a UI também abre no Linux,
/// sem captura WASAPI/Graphics Capture — ver os stubs de plataforma).
fn data_directory() -> Result<PathBuf, ErrorBox> {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return Ok(PathBuf::from(appdata).join("Lira Nativo"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        return Ok(PathBuf::from(home).join(".local/share/Lira Nativo"));
    }
    Err(io::Error::other("Pasta de dados indisponível").into())
}

impl Options {
    fn parse() -> Result<Self, ErrorBox> {
        let mut args = std::env::args_os().skip(1);
        let mut result = Self {
            name: "Visitante".into(),
            peers: Vec::new(),
            bootstrap: Vec::new(),
            no_discovery: false,
            relay_only: false,
            p2p_config: None,
            listen: "/ip4/0.0.0.0/udp/0/quic-v1".parse()?,
            directory: data_directory()?,
            local_pair: false,
            second: false,
            quiet: false,
            fixture: false,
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
                Some("--p2p-bootstrap") => {
                    let address = args
                        .next()
                        .ok_or_else(|| io::Error::other("Informe o endereço do nó público."))?;
                    result.bootstrap.push(address.to_string_lossy().parse()?);
                }
                Some("--no-discovery") => result.no_discovery = true,
                Some("--p2p-listen") => {
                    result.listen = args
                        .next()
                        .ok_or_else(|| io::Error::other("Informe o endereço de escuta."))?
                        .to_string_lossy()
                        .parse()?;
                }
                Some("--p2p-relay-only") => result.relay_only = true,
                Some("--p2p-config") => {
                    result.p2p_config =
                        Some(args.next().map(PathBuf::from).ok_or_else(|| {
                            io::Error::other("Informe o arquivo de nós públicos.")
                        })?);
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
                Some("--fixture-file-rate") => {
                    let rate = args.next().ok_or_else(|| {
                        io::Error::other("Informe a taxa de transferência de teste.")
                    })?;
                    result.file_rate = Some(
                        rate.to_string_lossy()
                            .parse::<std::num::NonZeroU64>()?
                            .get(),
                    );
                }
                Some("--fonte-teste") => result.show_fixture = true,
                Some("--fixture-report-url") => {
                    result.report_endpoint = Some(
                        args.next()
                            .ok_or_else(|| {
                                io::Error::other("Informe o endereço do servidor de teste.")
                            })?
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
                Some("--fixture-update-url") => {
                    result.update_endpoint = Some(
                        args.next()
                            .ok_or_else(|| {
                                io::Error::other("Informe o serviço de atualização de teste.")
                            })?
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
                Some("--fixture-catalog-url") => {
                    result.catalog_endpoint = Some(
                        args.next()
                            .ok_or_else(|| io::Error::other("Informe o catálogo de teste."))?
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
                Some("--fixture-lira-invite") => {
                    result.lira_invite = Some(
                        args.next()
                            .ok_or_else(|| io::Error::other("Informe o convite do Lira."))?
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
                Some("--fixture-lira-chat") => {
                    result.lira_chat = Some(
                        args.next()
                            .ok_or_else(|| io::Error::other("Informe a mensagem de teste."))?
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
                Some("--fixture-lira-signaling") => {
                    result.lira_signaling = Some(
                        args.next()
                            .ok_or_else(|| io::Error::other("Informe o signaling local do Lira."))?
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
                Some("--fixture-lira-turn") => {
                    result.lira_turn = Some(
                        args.next()
                            .ok_or_else(|| io::Error::other("Informe o TURN local."))?
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
                Some("--fixture-lira-turn-user") => {
                    result.lira_turn_user = Some(
                        args.next()
                            .ok_or_else(|| io::Error::other("Informe o usuário do TURN local."))?
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
                Some("--fixture-lira-turn-pass") => {
                    result.lira_turn_pass = Some(
                        args.next()
                            .ok_or_else(|| io::Error::other("Informe a senha do TURN local."))?
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
                Some("--fixture-lira-relay-only") => result.lira_relay_only = true,
                Some("--fixture-lira-hub") => {
                    result.lira_hub = Some(
                        args.next()
                            .ok_or_else(|| io::Error::other("Informe o Hub local do Lira."))?
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
                Some("--fixture-lira-account") => {
                    result.lira_account = Some(
                        args.next()
                            .ok_or_else(|| io::Error::other("Informe a conta local do Lira."))?
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
                Some("--fixture-lira-screen") => {
                    result.lira_screen = Some(
                        args.next()
                            .ok_or_else(|| {
                                io::Error::other("Informe a tela do Lira (salas, amigos ou conta).")
                            })?
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
                Some("--fixture-lira-seed") => result.lira_seed = true,
                _ => return Err(io::Error::other("Argumento do Lira Nativo inválido").into()),
            }
        }
        result.fixture &= result.quiet;
        for endpoint in [
            &result.report_endpoint,
            &result.update_endpoint,
            &result.catalog_endpoint,
        ]
        .into_iter()
        .flatten()
        {
            let url = url::Url::parse(endpoint)?;
            if !result.fixture
                || url.scheme() != "http"
                || url.host_str() != Some("127.0.0.1")
                || url.username() != ""
                || url.password().is_some()
            {
                return Err(io::Error::other("O servidor de relatórios de teste exige --fixture-audio, --mute-audio e endereço HTTP 127.0.0.1.").into());
            }
        }
        if (result.lira_invite.is_some()
            || result.lira_chat.is_some()
            || result.lira_signaling.is_some()
            || result.lira_turn.is_some()
            || result.lira_relay_only
            || result.lira_hub.is_some()
            || result.lira_account.is_some()
            || result.lira_screen.is_some()
            || result.lira_seed)
            && !result.fixture
        {
            return Err(io::Error::other(
                "O teste da sala do Lira exige --fixture-audio e --mute-audio.",
            )
            .into());
        }
        if let Some(signaling) = &result.lira_signaling {
            let url = url::Url::parse(signaling)?;
            if url.scheme() != "ws" || url.host_str() != Some("127.0.0.1") {
                return Err(io::Error::other(
                    "O signaling de teste do Lira precisa ser ws://127.0.0.1.",
                )
                .into());
            }
        }
        if let Some(hub) = &result.lira_hub {
            let url = url::Url::parse(hub)?;
            if url.scheme() != "ws" || url.host_str() != Some("127.0.0.1") {
                return Err(
                    io::Error::other("O Hub de teste do Lira precisa ser ws://127.0.0.1.").into(),
                );
            }
        }
        if let Some(account) = &result.lira_account {
            let url = url::Url::parse(account)?;
            if url.scheme() != "http" || url.host_str() != Some("127.0.0.1") {
                return Err(io::Error::other(
                    "A conta de teste do Lira precisa ser http://127.0.0.1.",
                )
                .into());
            }
        }
        if let Some(screen) = &result.lira_screen
            && !matches!(screen.as_str(), "salas" | "amigos" | "conta")
        {
            return Err(io::Error::other(
                "A tela de teste do Lira precisa ser salas, amigos ou conta.",
            )
            .into());
        }
        if result.file_rate.is_some() && !result.fixture {
            return Err(
                io::Error::other("A taxa de teste exige --fixture-audio e --mute-audio.").into(),
            );
        }
        Ok(result)
    }

    fn profile_path(&self) -> PathBuf {
        if self.local_pair || self.second {
            self.directory
                .join("teste")
                .join(if self.second { "Nara" } else { "Mika" })
        } else {
            self.directory.join("profile")
        }
    }
}

pub struct Core {
    pub runtime: Runtime,
    pub profile: PathBuf,
    handle: Handle,
    identity: libp2p::identity::Keypair,
    forwarders: Arc<Mutex<Vec<libp2p::PeerId>>>,
    reports: Arc<reports::Reports>,
    update_config: updates::Config,
    catalog_sync: Arc<tokio::sync::Notify>,
}

impl Core {
    fn start(
        options: &Options,
        initial: Option<lira_clean::internet::Invite>,
        reports: Arc<reports::Reports>,
    ) -> Result<(Self, libp2p_stream::Control), ErrorBox> {
        let runtime = Runtime::new()?;
        let profile = options.profile_path();
        let mut bootstrap = lira_clean::internet::bootstrap::Bootstrap::load(
            &profile,
            options.p2p_config.as_deref(),
        )?;
        let mut addresses = options.bootstrap.clone();
        addresses.extend(bootstrap.addresses.clone());
        let forwarders = Arc::new(Mutex::new(bootstrap.media_nodes.clone()));
        let (node, handle) = {
            let _guard = runtime.enter();
            let (mut node, handle) = Node::with_internet(
                "sala-lira".into(),
                options.name.clone(),
                !options.local_pair && !options.second && !options.no_discovery,
                options.listen.clone(),
                options.peers.clone(),
                Some(&profile),
                Some(
                    lira_clean::internet::routing::Settings::new(addresses).map(|settings| {
                        let settings = if options.fixture {
                            settings.without_port_mapping()
                        } else {
                            settings
                        };
                        if options.relay_only {
                            settings.with_relay_only()
                        } else {
                            settings
                        }
                    })?,
                ),
            )?;
            if let Some(endpoint) = &options.catalog_endpoint {
                let mut config = node.catalog_config();
                for source in &mut config.sources {
                    if source.url == lira_clean::internet::directory::DEFAULT_URL {
                        source.enabled = false;
                    }
                }
                if !config.sources.iter().any(|source| source.url == *endpoint) {
                    config
                        .sources
                        .push(lira_clean::internet::directory::Source {
                            url: endpoint.clone(),
                            enabled: true,
                        });
                }
                node = node.with_catalog_config(config)?;
            }
            let diagnostics = reports.clone();
            (
                node.require_internet_groups(initial)?
                    .with_diagnostics(move |event, detail| {
                        diagnostics.record("INFO", event, detail);
                    }),
                handle,
            )
        };
        let streams = node.native_streams();
        let catalog_sync = node.catalog_waker();
        let identity = node.native_identity();
        let node_reports = reports.clone();
        runtime.spawn(async move {
            if let Err(error) = node.run().await {
                node_reports.record("ERROR", "p2p-stopped", &error.to_string());
            }
        });
        if !options.local_pair
            && !options.second
            && (!options.fixture || options.catalog_endpoint.is_some())
        {
            let node = handle.clone();
            let wake = catalog_sync.clone();
            runtime.spawn(async move {
                use futures::{FutureExt as _, StreamExt as _};
                loop {
                    let (reply,result)=oneshot::channel();
                    if node.send(Command::DirectorySync(reply)).await.is_err() {break;}
                    let Ok((config,document))=result.await else {break;};
                    let mut jobs=futures::stream::iter(config.sources.into_iter().filter(|source|source.enabled).map(|source| {
                        let document=document.clone();
                        async move {
                            let url=source.url;
                            let target=url.clone();
                            let result=tokio::task::spawn_blocking(move ||lira_clean::internet::directory::exchange(&target,&document)).await;
                            (url,result)
                        }
                    })).buffer_unordered(3);
                    while let Some((source,result))=jobs.next().await {
                        if let Ok((document,status))=result && node.send(Command::MergeDirectory {source,document,status}).await.is_err() {return;}
                    }
                    tokio::select! { _=tokio::time::sleep(Duration::from_secs(60))=>{}, _=wake.notified()=>{} }
                    // Coalesce notifications received during HTTP work and this
                    // short window. The next snapshot includes all of them.
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let _=wake.notified().now_or_never();
                }
            });
        }
        if !options.local_pair && !options.second && !bootstrap.public_key.is_empty() {
            let runtime_handle = runtime.handle().clone();
            let node = handle.clone();
            let current_forwarders = forwarders.clone();
            let reports = reports.clone();
            runtime.spawn(async move {
                loop {
                    let fetched_reports = reports.clone();
                    let fetched = runtime_handle
                        .spawn_blocking(move || {
                            match bootstrap
                                .fetch()
                                .and_then(|manifest| bootstrap.accept(manifest))
                            {
                                Ok(()) => fetched_reports.record(
                                    "INFO",
                                    "bootstrap-updated",
                                    "Lista assinada de nós públicos atualizada.",
                                ),
                                Err(error) => fetched_reports.record(
                                    "ERROR",
                                    "bootstrap-update",
                                    &error.to_string(),
                                ),
                            }
                            bootstrap
                        })
                        .await;
                    let Ok(current) = fetched else {
                        break;
                    };
                    bootstrap = current;
                    if let Ok(mut peers) = current_forwarders.lock() {
                        *peers = bootstrap.media_nodes.clone();
                    }
                    let _ = bootstrap.save(&profile);
                    if let Ok(settings) =
                        lira_clean::internet::routing::Settings::new(bootstrap.addresses.clone())
                        && node.send(Command::UpdateBootstrap(settings)).await.is_err()
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_secs(6 * 60 * 60)).await;
                }
            });
        }
        Ok((
            Self {
                runtime,
                profile: options.profile_path(),
                handle,
                identity,
                forwarders,
                reports,
                catalog_sync,
                update_config: updates::Config {
                    profile: options.profile_path(),
                    endpoint: options.update_endpoint.clone(),
                    test_mode: options.fixture,
                },
            },
            streams,
        ))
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
    Ok(hex(&bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

struct Second(Child);

impl Drop for Second {
    fn drop(&mut self) {
        // Nara saves its placement when the pipe closes.
        drop(self.0.stdin.take());
        let deadline = Instant::now() + Duration::from_millis(1500);
        while matches!(self.0.try_wait(), Ok(None)) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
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
        if let Some(address) = snapshot.addresses.iter().find(|address| {
            address.starts_with("/ip4/127.0.0.1/") && wire::peer_address(address).is_ok()
        }) {
            let mut command = Process::new(std::env::current_exe()?);
            command
                .args(["--segunda-conta", "--nome", "Nara", "--peer", address])
                .arg("--dados")
                .arg(&options.directory)
                .stdin(Stdio::piped());
            if options.quiet {
                command.arg("--mute-audio");
            }
            if options.fixture {
                command.arg("--fixture-audio");
            }
            let invite = core
                .ask(|reply| Command::CopyInvite(snapshot.room.clone(), reply))?
                .ok_or_else(|| io::Error::other("Convite do grupo de teste indisponível."))?;
            let mut second = Second(command.spawn()?);
            let input = second
                .0
                .stdin
                .as_mut()
                .ok_or_else(|| io::Error::other("Canal de teste indisponível."))?;
            writeln!(input, "{invite}")?;
            input.flush()?;
            return Ok(second);
        }
        if Instant::now() >= deadline {
            return Err(
                io::Error::other("A conta Mika não publicou um endereço QUIC local.").into(),
            );
        }
        thread::sleep(Duration::from_millis(40));
    }
}

fn main() -> Result<(), ErrorBox> {
    if let Err(error) = run() {
        let message = error.to_string();
        let _ = eframe::run_ui_native(
            "Lira Nativo - Falha ao iniciar",
            eframe::NativeOptions {
                persist_window: false,
                ..Default::default()
            },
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
    let reports = reports::Reports::open(&options.profile_path(), options.report_endpoint.clone());
    reports.record(
        "INFO",
        "startup",
        &format!(
            "Lira Clean Nativo {}; muted={}; fixture={}; relay_only={}",
            updates::VERSION,
            options.quiet,
            options.fixture,
            options.relay_only
        ),
    );
    let panic_reports = reports.clone();
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Panic payloads can contain user data. Retain only the source location.
        let location = info
            .location()
            .map(|location| format!("{}:{}", location.file(), location.line()))
            .unwrap_or_default();
        panic_reports.record("ERROR", "panic", &location);
        previous_hook(info);
    }));
    let initial = if options.second {
        let mut link = String::new();
        io::stdin().read_line(&mut link)?;
        Some(lira_clean::internet::Invite::parse(&link).map_err(io::Error::other)?)
    } else {
        None
    };
    let (core, control) = Core::start(&options, initial, reports.clone()).inspect_err(|error| {
        reports.record("ERROR", "startup-failed", &error.to_string());
    })?;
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
        control.clone(),
        options.quiet,
        core.identity.clone(),
        core.forwarders
            .lock()
            .map(|peers| peers.clone())
            .unwrap_or_default(),
    )?;
    let files = files::Files::new(
        core.runtime.handle(),
        options.profile_path().join("attachments"),
        control,
        core.handle.clone(),
        snapshot.local.id.parse()?,
        options.file_rate,
    )?;
    let marker = if options.quiet { " [--muted]" } else { "" };
    let title = format!("Lira Clean Nativo — {}{marker}", snapshot.local.name);
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1100.0, 720.0])
        .with_min_inner_size(window::MIN_SIZE);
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
        persist_window: false,
        persistence_path: Some(options.profile_path().join("window.ron")),
        ..Default::default()
    };
    eframe::run_native(
        &title,
        native,
        Box::new(move |context| {
            app::configure_ui(&context.egui_ctx);
            crate::context::spelling::initialize(&context.egui_ctx);
            if options.second {
                let ctx = context.egui_ctx.clone();
                thread::spawn(move || {
                    let _ = io::stdin().read(&mut [0]);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                });
            }
            let compat = lira_room::Session::new(
                options.profile_path(),
                lira_room::Overrides {
                    signaling_url: options.lira_signaling.clone(),
                    ice_servers: options.lira_turn.clone().map(|url| {
                        vec![lira_clean::lira_compat::IceServer {
                            urls: vec![url],
                            username: options.lira_turn_user.clone(),
                            credential: options.lira_turn_pass.clone(),
                        }]
                    }),
                    ice_relay_only: options.lira_relay_only,
                },
            );
            let fixture_invite = options
                .lira_invite
                .clone()
                .map(|invite| (invite, options.lira_chat.clone()));
            let social_lira = lira_social::Social::new(
                options.profile_path(),
                lira_social::Overrides {
                    hub_url: options.lira_hub.clone(),
                    signaling_url: options.lira_signaling.clone(),
                    ice_servers: options.lira_turn.clone().map(|url| {
                        vec![lira_clean::lira_compat::IceServer {
                            urls: vec![url],
                            username: options.lira_turn_user.clone(),
                            credential: options.lira_turn_pass.clone(),
                        }]
                    }),
                    ice_relay_only: options.lira_relay_only,
                    account_url: options.lira_account.clone(),
                    seed_fixture: options.lira_seed,
                },
                core.runtime.handle(),
                &snapshot.local.name,
            );
            let lira_screen = match options.lira_screen.as_deref() {
                Some("salas") => Some(lira_social::Screen::Rooms),
                Some("amigos") => Some(lira_social::Screen::Friends),
                _ => None,
            };
            let fixture_open_account = options.lira_screen.as_deref() == Some("conta");
            Ok(Box::new(app::App::new(
                core,
                media,
                snapshot,
                options.quiet,
                options.fixture,
                window::Layout::load(context.storage),
                files,
                compat,
                fixture_invite,
                social_lira,
                lira_screen,
                fixture_open_account,
            )))
        }),
    )
    .map_err(|error| io::Error::other(error.to_string()))?;
    Ok(())
}
