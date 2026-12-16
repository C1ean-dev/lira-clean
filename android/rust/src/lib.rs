//! Android's small UI bridge; all room and transport logic stays in lira-clean.
use futures::{FutureExt as _, StreamExt as _};
use lira_clean::{
    files::{Destination, Files},
    internet::{Invite, directory, routing::Settings},
    media::{Media, link::Kind},
    room::{Command, Conversation, Handle, Node},
    social::{self as core_social, Avatar},
    wire,
};
#[cfg(target_os = "android")]
use lira_clean::media::video::AvcPicture;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::{runtime::Runtime, sync::oneshot};

mod compat;
#[cfg(target_os = "android")]
mod jni_bridge;
mod social;
mod updates;

type Result<T> = std::result::Result<T, String>;
type AudioMixer = Box<dyn Fn(&mut [f32]) + Send>;

fn room_error(error: lira_clean::room::RoomError) -> String {
    use lira_clean::room::RoomError;
    match error {
        RoomError::UnknownGroup => "Sala não encontrada.",
        RoomError::GroupLimit => "Limite de salas atingido.",
        RoomError::UnknownChannel => "Canal não encontrado.",
        RoomError::ChannelLimit => "Limite de canais atingido.",
        RoomError::Social(message) => message,
        RoomError::Call(_) | RoomError::Unavailable => "A operação está indisponível.",
    }
    .into()
}

/// Explicit debug-only configuration supplied by the instrumentation harness.
/// Production never reads endpoints or identities from Android intents.
#[derive(Default)]
pub struct TestNetwork {
    pub catalog: Option<String>,
    pub loopback: bool,
}

pub struct MobileCore {
    h264: bool,
    svc: bool,
    media: Arc<Media>,
    active_call: Arc<Mutex<Option<ActiveCall>>>,
    output_muted: Arc<AtomicBool>,
    mixer: Mutex<AudioMixer>,
    /// Sessão convidada do Lira normal (compat); antes do runtime
    /// para o `Drop` fechar o cliente antes de o runtime cair.
    compat: compat::CompatSession,
    /// Salas do Hub, amigos e conta do Lira normal.
    social: social::SocialSession,
    /// Nome do perfil em cache (nome padrão do compat).
    profile_name: Arc<Mutex<Option<String>>>,
    files: Files,
    file_jobs: Arc<Mutex<BTreeMap<u64, FileJob>>>,
    next_file_job: AtomicU64,
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    video_sequence: AtomicU64,
    profile_dir: PathBuf,
    runtime: Runtime,
    handle: Handle,
    wake: std::sync::Arc<tokio::sync::Notify>,
    failure: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    updater: updates::AndroidUpdater,
}

impl Drop for MobileCore {
    fn drop(&mut self) {
        // Stop do JNI = drop do core: fecha a sessão compat limpo.
        self.compat.shutdown();
        self.social.shutdown();
    }
}

#[derive(Clone)]
struct ActiveCall {
    group: String,
    session: String,
    microphone: bool,
    /// Fonte de vídeo local na trilha live: "screen" ou "camera".
    sharing: Option<String>,
}

#[derive(Clone)]
struct FileJob {
    done: bool,
    error: Option<String>,
    path: Option<String>,
}

/// Base64 padrão (avatar PNG/GIF até 512 KiB) sem dependência nova.
fn b64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let value = chunk.iter().fold(0_u32, |acc, byte| acc << 8 | u32::from(*byte))
            << (8 * (3 - chunk.len()));
        for index in 0..4 {
            out.push(if index <= chunk.len() {
                TABLE[(value >> (18 - 6 * index) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

fn b64_decode(text: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u32> {
        match byte {
            b'A'..=b'Z' => Some(u32::from(byte - b'A')),
            b'a'..=b'z' => Some(u32::from(byte - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(byte - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = text.bytes().filter(|byte| !byte.is_ascii_whitespace()).collect();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) || bytes.len() > core_social::MAX_AVATAR_DATA {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let padding = chunk.iter().filter(|byte| **byte == b'=').count();
        if padding > 2 {
            return None;
        }
        let mut acc = 0_u32;
        for (index, byte) in chunk.iter().enumerate() {
            acc = acc << 6
                | if *byte == b'=' {
                    if index < 2 {
                        return None;
                    }
                    0
                } else {
                    value(*byte)?
                };
        }
        out.extend_from_slice(&acc.to_be_bytes()[1..4 - padding]);
    }
    Some(out)
}

fn profile_json(profile: &core_social::Profile) -> Value {
    json!({
        "name": profile.card.name,
        "bio": profile.card.bio,
        "name_selected": profile.name_selected,
        "has_avatar": profile.avatar.is_some(),
        "audio": {
            "input": profile.audio.input,
            "input_label": profile.audio.input_label,
            "output": profile.audio.output,
            "output_label": profile.audio.output_label,
            "volume": profile.audio.volume,
            "microphone": profile.audio.microphone,
            "noise": profile.audio.noise,
            "echo": profile.audio.echo,
            "attenuation": profile.audio.attenuation,
            "sounds": profile.audio.sounds,
        },
    })
}

#[derive(Deserialize)]
#[allow(clippy::enum_variant_names)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Snapshot {
        group: Option<String>,
        channel: Option<String>,
    },
    Create {
        name: String,
    },
    Join {
        invite: String,
    },
    AddChannel {
        group: String,
        name: String,
    },
    Send {
        group: String,
        channel: Option<String>,
        text: String,
    },
    Invite {
        group: String,
    },
    Leave {
        group: String,
    },
    Profile,
    SaveName {
        name: String,
    },
    Catalogs,
    CallAlerts,
    StartCall {
        group: String,
    },
    EndCall {
        group: String,
    },
    StopAudioCall,
    CallState,
    Microphone {
        enabled: bool,
    },
    OutputMuted {
        muted: bool,
    },
    WatchLive {
        peer: String,
        watching: bool,
    },
    LiveForwarding {
        enabled: bool,
    },
    Configure {
        config: directory::Config,
    },
    Sync,
    ConfigureUpdates {
        version: String,
        #[serde(default)]
        endpoint: Option<String>,
        #[serde(default)]
        test_mode: bool,
    },
    CheckUpdates,
    UpdateStatus,
    DownloadUpdate,
    MarkUpdateInstalled {
        #[serde(default)]
        uri: Option<String>,
    },
    CompatJoin {
        invite: String,
        #[serde(default)]
        name: Option<String>,
    },
    CompatLeave,
    CompatSend {
        text: String,
        #[serde(default)]
        channel: Option<String>,
    },
    CompatSnapshot,
    CompatVoiceArea {
        zone_id: Option<String>,
        house_id: Option<String>,
    },
    CompatMicrophone {
        enabled: bool,
    },
    CompatVolume {
        peer_id: String,
        percent: u16,
    },
    CompatLiveVolume {
        percent: u16,
    },
    CompatTeleport {
        peer_id: String,
    },
    CallVolume {
        peer: String,
        percent: u16,
    },
    CallLiveVolume {
        peer: String,
        percent: u16,
    },
    SaveBio {
        bio: String,
    },
    SocialSnapshot {
        #[serde(default)]
        hub: bool,
        #[serde(default)]
        thread: Option<String>,
    },
    SocialJoinRoom {
        code: String,
    },
    SocialAddFriend {
        user_id: String,
        #[serde(default)]
        name: String,
    },
    SocialRespondRequest {
        request_id: String,
        accept: bool,
    },
    SocialRemoveFriend {
        user_id: String,
    },
    SocialSendDm {
        user_id: String,
        text: String,
    },
    SocialMarkRead {
        user_id: String,
    },
    SocialJoinFriend {
        user_id: String,
    },
    AccountSubmit {
        mode: String,
        #[serde(default)]
        email: String,
        #[serde(default)]
        password: String,
        #[serde(default)]
        token: String,
    },
    AccountLogout,
    AccountSync,
    CleanSnapshot {
        #[serde(default)]
        peer: Option<String>,
    },
    CleanInvite {
        peer: String,
    },
    CleanAccept {
        peer: String,
    },
    CleanSendDm {
        peer: String,
        text: String,
    },
    SaveAvatar {
        #[serde(default)]
        data: Option<String>,
    },
    AvatarData {
        #[serde(default)]
        peer: Option<String>,
    },
    SaveAudio {
        audio: Value,
    },
    SendFile {
        #[serde(default)]
        group: Option<String>,
        #[serde(default)]
        channel: Option<String>,
        #[serde(default)]
        peer: Option<String>,
        path: String,
    },
    DownloadFile {
        #[serde(default)]
        author: Option<String>,
        attachment: Value,
        #[serde(default)]
        group: Option<String>,
    },
    FileStatus {
        job: u64,
    },
    ShareScreen {
        sharing: bool,
        #[serde(default)]
        source: Option<String>,
    },
    CompatSharing {
        sharing: bool,
    },
    CompatCamera {
        camera: bool,
    },
}

impl Request {
    /// Ações do compat (incl. `join` com convite do Lira normal) não
    /// dependem do nó P2P do Clean: seguem disponíveis mesmo se ele
    /// falhar.
    fn is_compat(&self) -> bool {
        match self {
            Request::CompatJoin { .. }
            | Request::CompatLeave
            | Request::CompatSend { .. }
            | Request::CompatSnapshot
            | Request::CompatVoiceArea { .. }
            | Request::CompatMicrophone { .. }
            | Request::CompatVolume { .. }
            | Request::CompatLiveVolume { .. }
            | Request::CompatTeleport { .. }
            | Request::SocialSnapshot { .. }
            | Request::SocialJoinRoom { .. }
            | Request::SocialAddFriend { .. }
            | Request::SocialRespondRequest { .. }
            | Request::SocialRemoveFriend { .. }
            | Request::SocialSendDm { .. }
            | Request::SocialMarkRead { .. }
            | Request::SocialJoinFriend { .. }
            | Request::AccountSubmit { .. }
            | Request::AccountLogout
            | Request::AccountSync
            | Request::CompatSharing { .. }
            | Request::CompatCamera { .. } => true,
            Request::Join { invite } => compat::is_lira_invite(invite),
            _ => false,
        }
    }
}

impl MobileCore {
    pub fn start(path: &Path, test: TestNetwork) -> Result<Self> {
        std::fs::create_dir_all(path)
            .map_err(|error| format!("Não foi possível abrir o perfil: {error}"))?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("Não foi possível iniciar o runtime da rede: {error}"))?;
        let (node, handle) = {
            let _entered = runtime.enter();
            let listen = if test.loopback {
                "/ip4/127.0.0.1/udp/0/quic-v1"
            } else {
                "/ip4/0.0.0.0/udp/0/quic-v1"
            };
            let (mut node, handle) = Node::with_internet(
                "sala-lira".into(),
                "Visitante".into(),
                false,
                listen
                    .parse()
                    .map_err(|_| "Endereço de rede inválido.".to_owned())?,
                Vec::new(),
                Some(path),
                Some(if test.loopback {
                    Settings::default().without_port_mapping().with_relay_only()
                } else {
                    Settings::default().without_port_mapping()
                }),
            )
            .map_err(|error| format!("Não foi possível criar o nó P2P: {error:?}"))?;
            // Mobile relaying consumes battery/data; users can enable it explicitly.
            let first_run = !path.join("p2p-catalogs.json").exists();
            let mut config = node.catalog_config();
            if first_run {
                config.offer_relay = false;
            }
            if let Some(url) = test.catalog {
                config.sources = vec![directory::Source { url, enabled: true }];
            }
            node = node
                .with_catalog_config(config)
                .map_err(|error| format!("Configuração de catálogos inválida: {error}"))?;
            (
                node.require_internet_groups(None)
                    .map_err(|error| format!("Não foi possível restaurar as salas: {error}"))?,
                handle,
            )
        };
        let wake = node.catalog_waker();
        let media = Arc::new(
            Media::new(
                runtime.handle().clone(),
                node.native_identity().public().to_peer_id(),
                node.native_streams(),
                false,
                node.native_identity(),
                vec![],
            )
            .map_err(|error| format!("Não foi possível iniciar o áudio: {error}"))?,
        );
        let files = Files::new(
            runtime.handle(),
            path.join("attachments"),
            node.native_streams(),
            handle.clone(),
            node.native_identity().public().to_peer_id(),
            None,
        )
        .map_err(|error| format!("Não foi possível iniciar os arquivos: {error}"))?;
        let active_call = Arc::new(Mutex::new(None::<ActiveCall>));
        let output_muted = Arc::new(AtomicBool::new(test.loopback));
        let mixer =
            Mutex::new(Box::new(media.mixer(false, output_muted.clone()))
                as Box<dyn Fn(&mut [f32]) + Send>);
        let failure = std::sync::Arc::new(std::sync::Mutex::new(None));
        let failed = failure.clone();
        runtime.spawn(async move {
            if node.run().await.is_err()
                && let Ok(mut message) = failed.lock()
            {
                *message = Some(
                    "A rede foi interrompida. Feche e abra o aplicativo para reconectar.".into(),
                );
            }
        });
        runtime.spawn({
            let media = media.clone();
            let active = active_call.clone();
            let handle = handle.clone();
            async move {
                loop {
                    let current = active.lock().ok().and_then(|call| call.clone());
                    if let Some(call) = current {
                        let (reply, result) = oneshot::channel();
                        if handle
                            .send(Command::Call(
                                lira_clean::call::Request {
                                    group: call.group.clone(),
                                    session: call.session.clone(),
                                    channel: None,
                                    action: lira_clean::call::Action::Sync {
                                        sharing: call.sharing.is_some(),
                                        screen_audio: false,
                                        after: 0,
                                    },
                                },
                                reply,
                            ))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        if let Ok(Ok(view)) = result.await {
                            let (reply, result) = oneshot::channel();
                            if handle
                                .send(Command::GroupInvite(call.group.clone(), reply))
                                .await
                                .is_err()
                            {
                                break;
                            }
                            if let Ok(invite) = result.await {
                                // Serialize sync and leaving so a late network response
                                // cannot recreate an ended audio session.
                                if let Ok(current) = active.lock()
                                    && current
                                        .as_ref()
                                        .is_some_and(|value| value.session == call.session)
                                {
                                    let _ = media.sync(&call.session, view.peers, invite);
                                }
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(700)).await;
                }
            }
        });
        let worker = handle.clone();
        let notified = wake.clone();
        runtime.spawn(async move {
            loop {
                let (reply, result) = oneshot::channel();
                if worker.send(Command::DirectorySync(reply)).await.is_err() {break;}
                let Ok((config, document)) = result.await else {break;};
                let mut jobs = futures::stream::iter(config.sources.into_iter().filter(|source|source.enabled).map(|source| {
                    let document=document.clone();
                    async move {
                        let url=source.url;
                        let target=url.clone();
                        let result=tokio::task::spawn_blocking(move ||directory::exchange(&target,&document)).await;
                        (url,result)
                    }
                })).buffer_unordered(3);
                while let Some((source,result))=jobs.next().await {
                    if let Ok((document,status))=result && worker.send(Command::MergeDirectory {source,document,status}).await.is_err() {return;}
                }
                tokio::select! {_=tokio::time::sleep(Duration::from_secs(60))=>{},_=notified.notified()=>{}}
                tokio::time::sleep(Duration::from_secs(1)).await;
                let _=notified.notified().now_or_never();
            }
        });
        let updater = updates::AndroidUpdater::start(path, test.loopback, &runtime);
        Ok(Self {
            h264: false,
            svc: cfg!(not(target_os = "android")),
            media,
            active_call,
            output_muted,
            mixer,
            compat: compat::CompatSession::new(path.to_path_buf()),
            social: social::SocialSession::new(path.to_path_buf()),
            profile_name: Arc::new(Mutex::new(None)),
            runtime,
            handle,
            wake,
            failure,
            updater,
            files,
            file_jobs: Arc::new(Mutex::new(BTreeMap::new())),
            next_file_job: AtomicU64::new(1),
            video_sequence: AtomicU64::new(1),
            profile_dir: path.to_path_buf(),
        })
    }

    pub fn capture(&self, samples: &[i16]) {
        if samples.len() != 480 {
            return;
        }
        // Sessão compat conectada com microfone ligado consome o PCM;
        // não duplicar para a chamada antiga do Clean.
        if self.compat.capture(samples) {
            return;
        }
        if let Ok(active) = self.active_call.lock()
            && active.as_ref().is_some_and(|call| call.microphone)
        {
            self.media.outgoing().media(
                Kind::Mic,
                samples
                    .iter()
                    .flat_map(|sample| sample.to_le_bytes())
                    .collect(),
            );
        }
    }
    pub fn playback(&self) -> Vec<i16> {
        let mut samples = [0.0_f32; 480];
        if let Ok(mixer) = self.mixer.lock() {
            mixer(&mut samples);
        }
        // Voz recebida do Lira normal misturada à chamada do Clean,
        // respeitando o mudo de saída (drena e descarta).
        self.compat
            .playback_mix(&mut samples, self.output_muted.load(Relaxed));
        samples
            .iter()
            .map(|sample| (sample.clamp(-1.0, 1.0) * 32767.0) as i16)
            .collect()
    }
    fn call_state(&self) -> Value {
        let active = self.active_call.lock().ok().and_then(|value| value.clone());
        let peers = self.media.peers();
        let connected = peers
            .iter()
            .filter(|peer| peer.online.load(Relaxed))
            .count();
        let peers: Vec<_> = peers
            .iter()
            .filter_map(|peer| {
                let incoming = peer.incoming.lock().ok()?;
                let (fps, bytes) = incoming.picture_rates();
                Some(json!({
                    "id": peer.person.id,
                    "name": peer.person.name,
                    "connected": peer.online.load(Relaxed),
                    "reconnecting": peer.waiting_for_live.load(Relaxed),
                    "level": incoming.voice_level,
                    "sharing": incoming.sharing,
                    "watching": peer.watching(),
                    "screen_level": incoming.window_level,
                    "common_clock": incoming.screen_uses_common_clock(),
                    "data_channel": incoming.screen_datagram,
                    "enhancement": incoming.receiving_enhancement(),
                    "waiting_keyframe": incoming.waiting_for_keyframe(),
                    "fps": fps,
                    "kbps": bytes * 8 / 1000,
                    "volume": (incoming.voice_gain() * 100.0).round() as u16,
                    "live_volume": (incoming.live_gain() * 100.0).round() as u16,
                }))
            })
            .collect();
        json!({
            "active": active.is_some(),
            "group": active.as_ref().map(|value| &value.group),
            "microphone": active.as_ref().is_some_and(|value| value.microphone),
            "sharing": active.as_ref().and_then(|value| value.sharing.clone()),
            "output_muted": self.output_muted.load(Relaxed),
            "live_forwarding": self.media.forwarding(),
            "connected": connected,
            "peers": peers,
        })
    }

    pub fn set_live_forwarding(&self, enabled: bool) {
        self.media.set_forwarding(enabled);
    }

    #[cfg(target_os = "android")]
    fn take_screen_frame(&self, id: &str, full: bool) -> Option<Vec<u8>> {
        self.media.set_video_detail(id, full);
        let peer = self
            .media
            .peers()
            .into_iter()
            .find(|peer| peer.person.id == id)?;
        if !peer.watching() {
            return None;
        }
        peer.incoming.lock().ok()?.take_picture()
    }

    #[cfg(target_os = "android")]
    fn invalidate_screen_frame(&self, id: &str) {
        if let Some(peer) = self
            .media
            .peers()
            .into_iter()
            .find(|peer| peer.person.id == id)
            && let Ok(mut incoming) = peer.incoming.lock()
        {
            incoming.invalidate_video();
        }
    }

    /// Próximo frame de tela da sala compat para o decodificador
    /// Java (cabeçalho de 5 bytes + H.264 Annex-B).
    #[cfg(target_os = "android")]
    fn take_compat_frame(&self) -> Option<Vec<u8>> {
        self.compat.take_video_frame()
    }

    /// Frame H.264 Annex-B codificado no aparelho. Fonte: 0 = tela
    /// na chamada Clean, 1 = tela na sala compat, 2 = câmera na
    /// sala compat, 3 = câmera na chamada Clean (mesma trilha live
    /// do desktop, que não tem trilha de câmera separada).
    #[cfg(target_os = "android")]
    fn push_video_frame(
        &self,
        annex_b: Vec<u8>,
        keyframe: bool,
        width: u16,
        height: u16,
        source: i32,
    ) {
        match source {
            1 | 2 => self.compat.send_video_frame(&self.runtime, annex_b, keyframe),
            _ => {
                let sequence = self.video_sequence.fetch_add(1, Relaxed);
                if let Some(packet) =
                    AvcPicture::wrap_interframe(width, height, &annex_b, sequence, keyframe)
                {
                    self.media.outgoing().media(Kind::Picture, packet);
                }
            }
        }
    }

    /// Host-only helper used by the Android instrumentation peer.
    #[cfg(not(target_os = "android"))]
    pub fn fixture_output(&self) -> Option<lira_clean::media::link::Outgoing> {
        self.active_call.lock().ok()?.as_ref()?;
        Some(self.media.outgoing())
    }

    #[cfg(not(target_os = "android"))]
    pub fn fixture_keyframe_requests(&self) -> Option<Arc<std::sync::atomic::AtomicU64>> {
        self.media.keyframe_requests()
    }

    #[cfg(not(target_os = "android"))]
    pub fn fixture_datagrams(&self, enabled: bool) {
        self.media.set_datagrams(enabled);
    }

    async fn ask<T>(&self, command: impl FnOnce(oneshot::Sender<T>) -> Command) -> Result<T> {
        let (reply, result) = oneshot::channel();
        self.handle
            .send(command(reply))
            .await
            .map_err(|_| "Rede indisponível.".to_owned())?;
        tokio::time::timeout(Duration::from_secs(5), result)
            .await
            .map_err(|_| "A rede demorou para responder. Tente novamente.".to_owned())?
            .map_err(|_| "Rede indisponível.".to_owned())
    }

    pub fn request(&self, input: &str) -> Value {
        // 1 MiB: convite do Lira (até 160 mil caracteres) ou avatar
        // em base64 (até ~683 mil) mais o envelope JSON.
        if input.len() > 1024 * 1024 {
            return json!({"ok":false,"error":"Solicitação muito grande."});
        }
        let result = self.runtime.block_on(async {
            let request: Request =
                serde_json::from_str(input).map_err(|_| "Solicitação inválida.".to_owned())?;
            if !request.is_compat()
                && let Some(message) = self
                    .failure
                    .lock()
                    .map_err(|_| "Rede indisponível.")?
                    .clone()
            {
                return Err(message);
            }
            self.execute(request).await
        });
        match result {
            Ok(data) => json!({"ok":true,"data":data}),
            Err(error) => json!({"ok":false,"error":error}),
        }
    }

    /// Nome para entrar na sala do Lira: o informado (validado) ou o
    /// nome salvo no perfil.
    async fn compat_name(&self, name: Option<String>) -> Result<String> {
        if let Some(name) = name
            && !name.trim().is_empty()
        {
            return wire::nickname(&name).map_err(str::to_owned);
        }
        if let Ok(cached) = self.profile_name.lock()
            && let Some(name) = cached.clone()
        {
            return Ok(name);
        }
        match self.ask(|reply| Command::SocialView(None, reply)).await {
            Ok(view) => {
                let name = view.profile.card.name;
                if let Ok(mut cached) = self.profile_name.lock() {
                    *cached = Some(name.clone());
                }
                Ok(name)
            }
            Err(_) => Ok("Visitante".to_string()),
        }
    }

    /// Poll do social com o contexto atual: nome do perfil, sala
    /// compat (presença/room-entry), DMs diretas da sala e nome
    /// restaurado da conta aplicado ao perfil.
    async fn social_poll(&self, start_link: bool) -> String {
        let name = self
            .compat_name(None)
            .await
            .unwrap_or_else(|_| "Visitante".to_string());
        let (direct, receipts) = self.compat.take_direct();
        self.social.poll(
            self.runtime.handle(),
            &name,
            self.compat.room_context(),
            self.compat.room_user_ids(),
            direct,
            receipts,
            start_link,
        );
        let (dms, receipts) = self.social.take_room_outbound();
        for (peer_id, message) in dms {
            self.compat
                .send_direct(self.runtime.handle(), &peer_id, message, false);
        }
        for (peer_id, receipt) in receipts {
            self.compat
                .send_direct(self.runtime.handle(), &peer_id, receipt, true);
        }
        if let Some(restored) = self.social.take_profile_name()
            && let Ok(name) = wire::nickname(&restored)
        {
            if let Ok(mut profile) = self
                .ask(|reply| Command::SocialView(None, reply))
                .await
                .map(|view| view.profile)
            {
                profile.card.name = name.clone();
                if self
                    .ask(|reply| Command::SaveProfile(profile, reply))
                    .await
                    .is_ok_and(|result| result.is_ok())
                    && let Ok(mut cached) = self.profile_name.lock()
                {
                    *cached = Some(name.clone());
                }
            }
            return name;
        }
        name
    }

    async fn execute(&self, request: Request) -> Result<Value> {
        match request {
            Request::Snapshot { group, channel } => serde_json::to_value(
                self.ask(|reply| Command::Snapshot(Conversation { group, channel }, reply))
                    .await?,
            )
            .map_err(|_| "Resposta inválida.".into()),
            Request::Create { name } => {
                let invite = Invite::create(&name).map_err(str::to_owned)?;
                let group = invite.group_id();
                self.ask(|reply| Command::JoinInternet(invite, reply))
                    .await?
                    .map_err(room_error)?;
                Ok(json!({"group":group}))
            }
            Request::Join { invite } => {
                // Convite do Lira normal entra pelo compat; convites
                // Clean v1/v2/v3 e código puro seguem o fluxo antigo.
                if compat::is_lira_invite(&invite) {
                    let name = self.compat_name(None).await?;
                    let mut snapshot = self.compat.join(
                        &self.runtime,
                        &invite,
                        &name,
                        Some(self.social.user_id()),
                    )?;
                    if let Some(object) = snapshot.as_object_mut() {
                        object.insert("compat".to_string(), json!(true));
                    }
                    return Ok(snapshot);
                }
                let invite = Invite::parse(&invite).map_err(str::to_owned)?;
                let group = invite.group_id();
                self.ask(|reply| Command::JoinInternet(invite, reply))
                    .await?
                    .map_err(room_error)?;
                Ok(json!({"group":group}))
            }
            Request::AddChannel { group, name } => {
                let channel = wire::channel_code(name.trim()).map_err(str::to_owned)?;
                self.ask(|reply| Command::AddChannel(group, channel, reply))
                    .await?
                    .map_err(room_error)?;
                Ok(Value::Null)
            }
            Request::Send {
                group,
                channel,
                text,
            } => {
                let text = wire::chat_text(&text).map_err(str::to_owned)?;
                self.ask(|reply| {
                    Command::Send(
                        Conversation {
                            group: Some(group),
                            channel,
                        },
                        wire::Content::text(text),
                        reply,
                    )
                })
                .await?
                .map_err(room_error)?;
                Ok(Value::Null)
            }
            Request::Invite { group } => Ok(
                json!({"invite":self.ask(|reply|Command::CopyInvite(group,reply)).await?.ok_or("Sala não encontrada.")?}),
            ),
            Request::Leave { group } => {
                let in_call = self
                    .active_call
                    .lock()
                    .map_err(|_| "Chamada indisponível.")?
                    .as_ref()
                    .is_some_and(|call| call.group == group);
                if in_call {
                    Box::pin(self.execute(Request::EndCall {
                        group: group.clone(),
                    }))
                    .await?;
                }
                self.ask(|reply| Command::LeaveGroup(group, reply))
                    .await?
                    .map_err(room_error)?;
                Ok(Value::Null)
            }
            Request::Profile => {
                let profile = self
                    .ask(|reply| Command::SocialView(None, reply))
                    .await?
                    .profile;
                if let Ok(mut cached) = self.profile_name.lock() {
                    *cached = Some(profile.card.name.clone());
                }
                Ok(profile_json(&profile))
            }
            Request::SaveName { name } => {
                let name = wire::nickname(&name).map_err(str::to_owned)?;
                let mut profile = self
                    .ask(|reply| Command::SocialView(None, reply))
                    .await?
                    .profile;
                profile.card.name = name.clone();
                self.ask(|reply| Command::SaveProfile(profile, reply))
                    .await?
                    .map_err(room_error)?;
                if let Ok(mut cached) = self.profile_name.lock() {
                    *cached = Some(name);
                }
                Ok(Value::Null)
            }
            Request::Catalogs => serde_json::to_value(self.ask(Command::DirectoryView).await?)
                .map_err(|_| "Resposta inválida.".into()),
            Request::CallAlerts => serde_json::to_value(self.ask(Command::IncomingCalls).await?)
                .map_err(|_| "Resposta inválida.".into()),
            Request::StartCall { group } => {
                let current = self
                    .active_call
                    .lock()
                    .map_err(|_| "Chamada indisponível.")?
                    .clone();
                if let Some(current) = current {
                    if current.group == group {
                        return Ok(self.call_state());
                    }
                    return Err("Saia da chamada atual antes de entrar em outra sala.".into());
                }
                use ring::rand::{SecureRandom as _, SystemRandom};
                let mut bytes = [0_u8; 16];
                SystemRandom::new()
                    .fill(&mut bytes)
                    .map_err(|_| "Não foi possível criar a sessão.")?;
                let session = bytes
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>();
                self.ask(|reply| {
                    Command::Call(
                        lira_clean::call::Request {
                            group: group.clone(),
                            session: session.clone(),
                            channel: None,
                            action: lira_clean::call::Action::JoinNative {
                                h264: self.h264,
                                interframe: self.h264,
                                svc: self.svc,
                            },
                        },
                        reply,
                    )
                })
                .await?
                .map_err(room_error)?;
                let invite = self
                    .ask(|reply| Command::GroupInvite(group.clone(), reply))
                    .await?;
                self.media
                    .sync(&session, vec![], invite)
                    .map_err(|error| error.to_string())?;
                *self
                    .active_call
                    .lock()
                    .map_err(|_| "Chamada indisponível.")? = Some(ActiveCall {
                    group,
                    session,
                    microphone: false,
                    sharing: None,
                });
                Ok(self.call_state())
            }
            Request::EndCall { group } => {
                let current = self
                    .active_call
                    .lock()
                    .map_err(|_| "Chamada indisponível.")?
                    .clone();
                let Some(current) = current else {
                    return Ok(self.call_state());
                };
                if current.group != group {
                    return Err("A chamada está em outra sala.".into());
                }
                self.ask(|reply| {
                    Command::Call(
                        lira_clean::call::Request {
                            group,
                            session: current.session,
                            channel: None,
                            action: lira_clean::call::Action::Leave,
                        },
                        reply,
                    )
                })
                .await?
                .map_err(room_error)?;
                *self
                    .active_call
                    .lock()
                    .map_err(|_| "Chamada indisponível.")? = None;
                self.media.clear();
                Ok(self.call_state())
            }
            Request::CallState => Ok(self.call_state()),
            Request::StopAudioCall => {
                let current = self
                    .active_call
                    .lock()
                    .map_err(|_| "Chamada indisponível.")?
                    .clone();
                if let Some(call) = current {
                    Box::pin(self.execute(Request::EndCall { group: call.group })).await
                } else {
                    Ok(self.call_state())
                }
            }
            Request::Microphone { enabled } => {
                let mut active = self
                    .active_call
                    .lock()
                    .map_err(|_| "Chamada indisponível.")?;
                let call = active.as_mut().ok_or("Entre na chamada primeiro.")?;
                self.media
                    .outgoing()
                    .control(if enabled {
                        Kind::OpenMic
                    } else {
                        Kind::MuteMic
                    })
                    .map_err(|error| error.to_string())?;
                call.microphone = enabled;
                drop(active);
                Ok(self.call_state())
            }
            Request::OutputMuted { muted } => {
                self.output_muted.store(muted, Relaxed);
                Ok(self.call_state())
            }
            Request::WatchLive { peer, watching } => {
                self.media.set_watching(&peer, watching);
                Ok(self.call_state())
            }
            Request::LiveForwarding { enabled } => {
                self.media.set_forwarding(enabled);
                Ok(json!({"live_forwarding": self.media.forwarding()}))
            }
            Request::Configure { config } => {
                self.ask(|reply| Command::ConfigureDirectory(config, reply))
                    .await?
                    .map_err(room_error)?;
                Ok(Value::Null)
            }
            Request::Sync => {
                self.wake.notify_one();
                Ok(Value::Null)
            }
            Request::ConfigureUpdates {
                version,
                endpoint,
                test_mode,
            } => self.updater.configure(version, endpoint, test_mode),
            Request::CheckUpdates => self.updater.check_now(),
            Request::UpdateStatus => self.updater.status(),
            Request::DownloadUpdate => self.updater.start_download(&self.runtime),
            Request::MarkUpdateInstalled { uri } => self.updater.mark_test_installed(uri),
            Request::CompatJoin { invite, name } => {
                let name = self.compat_name(name).await?;
                self.compat
                    .join(&self.runtime, &invite, &name, Some(self.social.user_id()))
            }
            Request::CompatLeave => Ok(self.compat.leave().await),
            Request::CompatSend { text, channel } => {
                self.compat.send(&self.runtime, &text, channel.as_deref())
            }
            Request::CompatSnapshot => {
                let in_room = self.compat.room_context().is_some();
                self.social_poll(in_room).await;
                Ok(self.compat.snapshot())
            }
            Request::CompatVoiceArea { zone_id, house_id } => {
                self.compat.select_voice_area(zone_id, house_id)
            }
            Request::CompatMicrophone { enabled } => Ok(self.compat.set_microphone(enabled).await),
            Request::CompatVolume { peer_id, percent } => {
                Ok(self.compat.set_peer_volume(&peer_id, percent))
            }
            Request::CompatLiveVolume { percent } => Ok(self.compat.set_live_volume(percent)),
            Request::CompatTeleport { peer_id } => self.compat.teleport(&peer_id),
            Request::CallVolume { peer, percent } => {
                self.media.set_peer_volume(&peer, percent);
                Ok(self.call_state())
            }
            Request::CallLiveVolume { peer, percent } => {
                self.media.set_live_volume(&peer, percent);
                Ok(self.call_state())
            }
            Request::SaveBio { bio } => {
                let mut profile = self
                    .ask(|reply| Command::SocialView(None, reply))
                    .await?
                    .profile;
                profile.card.bio = bio;
                self.ask(|reply| Command::SaveProfile(profile, reply))
                    .await?
                    .map_err(room_error)?;
                Ok(Value::Null)
            }
            Request::SocialSnapshot { hub, thread } => {
                self.social_poll(true).await;
                self.social.set_hub_open(hub);
                Ok(self.social.snapshot(thread.as_deref()))
            }
            Request::SocialJoinRoom { code } => {
                let name = self.social_poll(true).await;
                let invite = self.social.room_invite(&code)?;
                let mut snapshot = self.compat.join_parsed(
                    &self.runtime,
                    invite,
                    &name,
                    Some(self.social.user_id()),
                )?;
                if let Some(object) = snapshot.as_object_mut() {
                    object.insert("compat".to_string(), json!(true));
                }
                Ok(snapshot)
            }
            Request::SocialAddFriend { user_id, name } => {
                let my_name = self.social_poll(true).await;
                self.social
                    .add_friend(self.runtime.handle(), &user_id, &name, &my_name)?;
                Ok(self.social.snapshot(None))
            }
            Request::SocialRespondRequest { request_id, accept } => {
                let my_name = self.social_poll(true).await;
                self.social.respond_request(
                    self.runtime.handle(),
                    &request_id,
                    accept,
                    &my_name,
                )?;
                Ok(self.social.snapshot(None))
            }
            Request::SocialRemoveFriend { user_id } => {
                self.social_poll(true).await;
                self.social.remove_friend(&user_id);
                Ok(self.social.snapshot(None))
            }
            Request::SocialSendDm { user_id, text } => {
                let my_name = self.social_poll(true).await;
                self.social
                    .send_dm(self.runtime.handle(), &user_id, &text, &my_name)?;
                Ok(self.social.snapshot(Some(&user_id)))
            }
            Request::SocialMarkRead { user_id } => {
                self.social_poll(true).await;
                self.social.mark_read(self.runtime.handle(), &user_id);
                Ok(self.social.snapshot(Some(&user_id)))
            }
            Request::SocialJoinFriend { user_id } => {
                let name = self.social_poll(true).await;
                match self
                    .social
                    .join_friend_room(self.runtime.handle(), &user_id)?
                {
                    Some(invite) => {
                        let mut snapshot = self.compat.join_parsed(
                            &self.runtime,
                            invite,
                            &name,
                            Some(self.social.user_id()),
                        )?;
                        if let Some(object) = snapshot.as_object_mut() {
                            object.insert("compat".to_string(), json!(true));
                        }
                        Ok(snapshot)
                    }
                    None => Ok(self.social.snapshot(None)),
                }
            }
            Request::AccountSubmit {
                mode,
                email,
                password,
                token,
            } => {
                self.social_poll(true).await;
                let mode = social::AccountMode::parse(&mode).ok_or("Modo de conta inválido.")?;
                self.social
                    .account_submit(mode, &email, &password, &token)?;
                Ok(self.social.snapshot(None))
            }
            Request::AccountLogout => {
                self.social_poll(true).await;
                self.social.account_logout();
                Ok(self.social.snapshot(None))
            }
            Request::AccountSync => {
                self.social_poll(true).await;
                self.social.account_sync_now();
                self.social_poll(true).await;
                Ok(self.social.snapshot(None))
            }
            Request::CleanSnapshot { peer } => {
                let view = self
                    .ask(|reply| Command::SocialView(peer.clone(), reply))
                    .await?;
                Ok(json!({
                    "local": view.local,
                    "profile": profile_json(&view.profile),
                    "contacts": view.contacts.iter().map(|contact| json!({
                        "id": contact.id,
                        "name": contact.card.name,
                        "bio": contact.card.bio,
                        "relationship": contact.relationship,
                        "online": contact.online,
                        "in_call": contact.in_call,
                        "has_avatar": contact.avatar.is_some(),
                    })).collect::<Vec<_>>(),
                    "messages": view.messages.iter().map(|message| json!({
                        "sequence": message.sequence,
                        "mine": message.mine,
                        "text": message.content.text,
                        "attachment": message.content.attachment,
                    })).collect::<Vec<_>>(),
                }))
            }
            Request::CleanInvite { peer } => {
                self.ask(|reply| {
                    Command::SocialAction(core_social::Action::Invite { peer }, reply)
                })
                .await?
                .map_err(room_error)?;
                Box::pin(self.execute(Request::CleanSnapshot { peer: None })).await
            }
            Request::CleanAccept { peer } => {
                self.ask(|reply| {
                    Command::SocialAction(core_social::Action::Accept { peer }, reply)
                })
                .await?
                .map_err(room_error)?;
                Box::pin(self.execute(Request::CleanSnapshot { peer: None })).await
            }
            Request::CleanSendDm { peer, text } => {
                let text = wire::chat_text(&text).map_err(str::to_owned)?;
                use ring::rand::{SecureRandom as _, SystemRandom};
                let mut bytes = [0_u8; 16];
                SystemRandom::new()
                    .fill(&mut bytes)
                    .map_err(|_| "Não foi possível criar a mensagem.")?;
                let id = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
                self.ask(|reply| {
                    Command::SocialAction(
                        core_social::Action::Message {
                            peer: peer.clone(),
                            id,
                            content: wire::Content::text(text),
                        },
                        reply,
                    )
                })
                .await?
                .map_err(room_error)?;
                Box::pin(self.execute(Request::CleanSnapshot { peer: Some(peer) })).await
            }
            Request::SaveAvatar { data } => {
                let avatar = match data {
                    Some(data) => {
                        let bytes = b64_decode(&data)
                            .ok_or("Imagem de perfil inválida.")?;
                        Some(Avatar::from_bytes(&bytes).ok_or(
                            "Use uma imagem PNG ou GIF de até 512 KB.",
                        )?)
                    }
                    None => None,
                };
                let mut profile = self
                    .ask(|reply| Command::SocialView(None, reply))
                    .await?
                    .profile;
                profile.avatar = avatar;
                self.ask(|reply| Command::SaveProfile(profile.clone(), reply))
                    .await?
                    .map_err(room_error)?;
                Ok(profile_json(&profile))
            }
            Request::AvatarData { peer } => {
                let view = self.ask(|reply| Command::SocialView(None, reply)).await?;
                let avatar = match &peer {
                    Some(peer) => view
                        .contacts
                        .iter()
                        .find(|contact| &contact.id == peer)
                        .and_then(|contact| contact.avatar.clone()),
                    None => view.profile.avatar.clone(),
                };
                Ok(json!({
                    "data": avatar.and_then(|avatar| avatar.bytes()).map(|bytes| b64_encode(&bytes)),
                }))
            }
            Request::SaveAudio { audio } => {
                let mut profile = self
                    .ask(|reply| Command::SocialView(None, reply))
                    .await?
                    .profile;
                let text = |key: &str, current: &String| {
                    audio
                        .get(key)
                        .and_then(Value::as_str)
                        .map(|value| value.chars().take(256).collect::<String>())
                        .unwrap_or_else(|| current.clone())
                };
                let percent = |key: &str, current: u16| {
                    audio
                        .get(key)
                        .and_then(Value::as_u64)
                        .map(|value| value.min(200) as u16)
                        .unwrap_or(current)
                };
                let flag = |key: &str, current: bool| {
                    audio.get(key).and_then(Value::as_bool).unwrap_or(current)
                };
                profile.audio.input = text("input", &profile.audio.input);
                profile.audio.input_label = text("input_label", &profile.audio.input_label);
                profile.audio.output = text("output", &profile.audio.output);
                profile.audio.output_label = text("output_label", &profile.audio.output_label);
                profile.audio.volume = percent("volume", profile.audio.volume);
                profile.audio.microphone = percent("microphone", profile.audio.microphone);
                profile.audio.noise = flag("noise", profile.audio.noise);
                profile.audio.echo = flag("echo", profile.audio.echo);
                profile.audio.attenuation = flag("attenuation", profile.audio.attenuation);
                profile.audio.sounds = flag("sounds", profile.audio.sounds);
                self.ask(|reply| Command::SaveProfile(profile.clone(), reply))
                    .await?
                    .map_err(room_error)?;
                Ok(profile_json(&profile))
            }
            Request::SendFile {
                group,
                channel,
                peer,
                path,
            } => {
                let destination = match peer {
                    Some(peer) => Destination::Friend(peer),
                    None => Destination::Channel(Conversation {
                        group: Some(group.ok_or("Sala não encontrada.")?),
                        channel,
                    }),
                };
                let job = self.next_file_job.fetch_add(1, Relaxed);
                if let Ok(mut jobs) = self.file_jobs.lock() {
                    jobs.retain(|_, state| !state.done);
                    jobs.insert(
                        job,
                        FileJob { done: false, error: None, path: None },
                    );
                }
                let files = self.files.clone();
                let handle = self.handle.clone();
                let jobs = self.file_jobs.clone();
                self.runtime.spawn(async move {
                    let result = files
                        .send(&handle, &destination, Path::new(&path))
                        .await;
                    if let Ok(mut jobs) = jobs.lock()
                        && let Some(state) = jobs.get_mut(&job)
                    {
                        state.done = true;
                        state.error = result.err();
                    }
                });
                Ok(json!({"job": job}))
            }
            Request::DownloadFile {
                author,
                attachment,
                group,
            } => {
                let attachment: wire::Attachment = serde_json::from_value(attachment)
                    .map_err(|_| "Anexo inválido.".to_string())?;
                attachment.validate().map_err(str::to_owned)?;
                let author = match author {
                    Some(author) => Some(
                        author
                            .parse::<libp2p::PeerId>()
                            .map_err(|_| "Autor do arquivo inválido.".to_string())?,
                    ),
                    None => None,
                };
                let invite = match &group {
                    Some(group) if group.starts_with("internet/") => {
                        self.ask(|reply| Command::GroupInvite(group.clone(), reply))
                            .await?
                    }
                    _ => None,
                };
                let job = self.next_file_job.fetch_add(1, Relaxed);
                let directory = self.profile_dir.join("downloads");
                std::fs::create_dir_all(&directory)
                    .map_err(|_| "Não foi possível preparar o download.".to_string())?;
                let destination = directory.join(format!("{job}-{}", attachment.name));
                if let Ok(mut jobs) = self.file_jobs.lock() {
                    jobs.retain(|_, state| !state.done);
                    jobs.insert(
                        job,
                        FileJob { done: false, error: None, path: None },
                    );
                }
                let files = self.files.clone();
                let jobs = self.file_jobs.clone();
                let path = destination.to_string_lossy().into_owned();
                self.runtime.spawn(async move {
                    let result = files
                        .download(author, attachment, destination, invite)
                        .await
                        .map_err(|error| error.to_string());
                    if let Ok(mut jobs) = jobs.lock()
                        && let Some(state) = jobs.get_mut(&job)
                    {
                        state.done = true;
                        match result {
                            Ok(()) => state.path = Some(path),
                            Err(error) => state.error = Some(error),
                        }
                    }
                });
                Ok(json!({"job": job}))
            }
            Request::FileStatus { job } => {
                let jobs = self
                    .file_jobs
                    .lock()
                    .map_err(|_| "Transferência indisponível.".to_string())?;
                let state = jobs.get(&job).ok_or("Transferência não encontrada.")?;
                Ok(json!({
                    "done": state.done,
                    "error": state.error,
                    "path": state.path,
                }))
            }
            Request::ShareScreen { sharing, source } => {
                let mut active = self
                    .active_call
                    .lock()
                    .map_err(|_| "Chamada indisponível.")?;
                let call = active.as_mut().ok_or("Entre na chamada primeiro.")?;
                self.media
                    .outgoing()
                    .control(if sharing { Kind::Share } else { Kind::StopShare })
                    .map_err(|error| error.to_string())?;
                call.sharing = sharing.then(|| {
                    source
                        .filter(|value| value == "camera")
                        .unwrap_or_else(|| "screen".to_string())
                });
                drop(active);
                Ok(self.call_state())
            }
            Request::CompatSharing { sharing } => {
                self.compat.set_sharing(&self.runtime, sharing)
            }
            Request::CompatCamera { camera } => {
                self.compat.set_camera(&self.runtime, camera)
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn mobile_profile_rooms_invites_and_catalogs_survive_restart_and_validate_inputs() {
        let profile = tempfile::tempdir().unwrap();
        let core = MobileCore::start(
            profile.path(),
            TestNetwork {
                loopback: true,
                catalog: Some("http://127.0.0.1:1/catalog".into()),
            },
        )
        .unwrap();
        assert_eq!(
            core.request(r#"{"action":"profile"}"#)["data"]["name_selected"],
            false
        );
        assert_eq!(
            core.request(r#"{"action":"save_name","name":"   "}"#)["ok"],
            false
        );
        assert_eq!(
            core.request(r#"{"action":"profile"}"#)["data"]["name_selected"],
            false
        );
        assert_eq!(
            core.request(r#"{"action":"save_name","name":"Mika Android"}"#)["ok"],
            true
        );
        let created = core.request(r#"{"action":"create","name":"Sala Android"}"#);
        let group = created["data"]["group"].as_str().unwrap();
        let invite =
            core.request(&json!({"action":"invite","group":group}).to_string())["data"]["invite"]
                .as_str()
                .unwrap()
                .to_owned();
        assert!(Invite::parse(&invite).is_ok());
        assert_eq!(
            core.request(
                &json!({"action":"send","group":group,"text":"Olá do Android"}).to_string()
            )["ok"],
            true
        );
        assert_eq!(
            core.request(&json!({"action":"snapshot","group":group}).to_string())["data"]["messages"]
                [0]["text"],
            "Olá do Android"
        );
        assert_eq!(
            core.request(r#"{"action":"join","invite":"inválido"}"#)["ok"],
            false
        );
        assert_eq!(
            core.request(&json!({"action":"send","group":group,"text":""}).to_string())["ok"],
            false
        );
        let peer = core.request(r#"{"action":"snapshot"}"#)["data"]["local"]["id"].clone();
        let joined = core.request(&json!({"action":"start_call","group":group}).to_string());
        assert_eq!(joined["ok"], true);
        assert_eq!(joined["data"]["active"], true);
        assert_eq!(joined["data"]["microphone"], false);
        assert_eq!(
            core.request(r#"{"action":"microphone","enabled":true}"#)["data"]["microphone"],
            true
        );
        core.capture(&[0; 480]);
        assert_eq!(core.playback(), vec![0; 480]); // isolated tests never reach physical output
        assert_eq!(
            core.request(r#"{"action":"stop_audio_call"}"#)["data"]["active"],
            false
        );
        assert_eq!(
            core.request(r#"{"action":"microphone","enabled":true}"#)["ok"],
            false
        );
        drop(core);
        let restored = MobileCore::start(
            profile.path(),
            TestNetwork {
                loopback: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            restored.request(r#"{"action":"profile"}"#)["data"]["name_selected"],
            true
        );
        assert_eq!(
            restored.request(r#"{"action":"profile"}"#)["data"]["name"],
            "Mika Android"
        );
        assert_eq!(
            restored.request(r#"{"action":"snapshot"}"#)["data"]["local"]["id"],
            peer
        );
        let view = restored.request(r#"{"action":"snapshot"}"#);
        assert!(
            view["data"]["groups"]
                .as_array()
                .unwrap()
                .iter()
                .any(|room| room["code"] == group)
        );
        assert_eq!(
            restored.request(r#"{"action":"catalogs"}"#)["data"]["config"]["offer_relay"],
            false
        );
        assert_eq!(
            restored.request(r#"{"action":"call_state"}"#)["data"]["live_forwarding"],
            true
        );
        assert_eq!(
            restored.request(r#"{"action":"live_forwarding","enabled":false}"#)["data"]["live_forwarding"],
            false
        );
        assert_eq!(
            restored.request(r#"{"action":"call_state"}"#)["data"]["live_forwarding"],
            false
        );
        assert_eq!(
            restored.request(r#"{"action":"live_forwarding","enabled":true}"#)["data"]["live_forwarding"],
            true
        );
    }

    #[test]
    fn compat_actions_validate_route_lira_invites_and_keep_clean_flow() {
        let profile = tempfile::tempdir().unwrap();
        let core = MobileCore::start(
            profile.path(),
            TestNetwork {
                loopback: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            core.request(r#"{"action":"save_name","name":"Mika Android"}"#)["ok"],
            true
        );

        // Snapshot inicial do contrato.
        let snapshot = core.request(r#"{"action":"compat_snapshot"}"#);
        assert_eq!(snapshot["ok"], true);
        assert_eq!(snapshot["data"]["active"], false);
        assert_eq!(snapshot["data"]["connecting"], false);
        assert_eq!(snapshot["data"]["room"], Value::Null);
        assert_eq!(snapshot["data"]["microphone"], false);
        assert_eq!(snapshot["data"]["messages"], json!([]));
        assert_eq!(snapshot["data"]["error"], Value::Null);

        // Microfone alterna no snapshot; leave idempotente desliga.
        assert_eq!(
            core.request(r#"{"action":"compat_microphone","enabled":true}"#)["data"]["microphone"],
            true
        );
        let left = core.request(r#"{"action":"compat_leave"}"#);
        assert_eq!(left["data"]["active"], false);
        assert_eq!(left["data"]["microphone"], false);

        // Enviar sem sessão / texto inválido.
        assert_eq!(
            core.request(r#"{"action":"compat_send","text":"olá","channel":null}"#)["ok"],
            false
        );
        assert_eq!(
            core.request(r#"{"action":"compat_send","text":"  "}"#)["ok"],
            false
        );

        // Convite do Lira inválido: erro do compat (pt-BR), sem sessão.
        let invalid =
            core.request(r#"{"action":"compat_join","invite":"LIRA-ALL:!!!","name":null}"#);
        assert_eq!(invalid["ok"], false);
        assert!(
            invalid["error"].as_str().unwrap().contains("Lira"),
            "{invalid}"
        );
        assert_eq!(
            core.request(r#"{"action":"compat_snapshot"}"#)["data"]["active"],
            false
        );

        // `join` roteia convite do Lira para o compat (erro idem) e
        // código puro NÃO vira compat (erro do fluxo Clean).
        let routed =
            core.request(r#"{"action":"join","invite":"lira://join?invite=LIRA-ALL%3A!!!"}"#);
        assert_eq!(routed["ok"], false);
        assert!(
            routed["error"].as_str().unwrap().contains("Lira"),
            "{routed}"
        );
        let room_code = core.request(r#"{"action":"join","invite":"SALA123"}"#);
        assert_eq!(room_code["ok"], false);
        assert!(
            !room_code["error"].as_str().unwrap().contains("Lira"),
            "{room_code}"
        );

        // Convite Clean segue o fluxo antigo retornando {"group":...}.
        let created = core.request(r#"{"action":"create","name":"Sala Clean"}"#);
        let group = created["data"]["group"].as_str().unwrap().to_owned();
        let invite =
            core.request(&json!({"action":"invite","group":group}).to_string())["data"]["invite"]
                .as_str()
                .unwrap()
                .to_owned();
        assert!(invite.starts_with("lira://join/v"));
        let joined = core.request(&json!({"action":"join","invite":invite}).to_string());
        assert_eq!(joined["ok"], true);
        assert_eq!(joined["data"]["group"], group);
        assert!(joined["data"].get("compat").is_none());

        // Captura/playback sem sessão compat: silêncio, sem travar.
        core.capture(&[1000; 480]);
        assert_eq!(core.playback(), vec![0; 480]);
    }

    #[test]
    fn mobile_updater_checks_downloads_verifies_sha256_and_records_test_install() {
        use axum::{Router, body::Body, routing::get};
        use ring::digest::{Context, SHA256};

        let apk_bytes = b"PK\x03\x04-mobile-core-update-apk".to_vec();
        let digest = {
            let mut ctx = Context::new(&SHA256);
            ctx.update(&apk_bytes);
            ctx.finish()
                .as_ref()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };

        let rt = tokio::runtime::Runtime::new().unwrap();
        let (origin, server_task) = rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let origin = format!("http://127.0.0.1:{port}");
            let feed_origin = origin.clone();
            let body_for_asset = apk_bytes.clone();
            let app = Router::new()
                .route(
                    "/updates/lira-clean/latest",
                    get(move || {
                        let feed_origin = feed_origin.clone();
                        let digest = digest.clone();
                        let size = apk_bytes.len() as u64;
                        async move {
                            axum::Json(json!({
                                "version": "999.0.0",
                                "release_url": "https://github.com/C1ean-dev/lira-clean/releases/tag/v999.0.0",
                                "installer": {
                                    "url": format!("{feed_origin}/updates/lira-clean/assets/42"),
                                    "size": 12,
                                    "sha256": "0".repeat(64)
                                },
                                "android": {
                                    "url": format!("{feed_origin}/updates/lira-clean/assets/43"),
                                    "size": size,
                                    "sha256": digest
                                }
                            }))
                        }
                    }),
                )
                .route(
                    "/updates/lira-clean/assets/43",
                    get(move || {
                        let bytes = body_for_asset.clone();
                        async move { Body::from(bytes) }
                    }),
                );
            let task = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            (origin, task)
        });

        let profile = tempfile::tempdir().unwrap();
        let core = MobileCore::start(
            profile.path(),
            TestNetwork {
                loopback: true,
                ..Default::default()
            },
        )
        .unwrap();

        let configured = core.request(
            &json!({
                "action": "configure_updates",
                "version": "0.1.7-preview",
                "endpoint": format!("{origin}/updates/lira-clean/latest"),
                "test_mode": true,
            })
            .to_string(),
        );
        assert_eq!(configured["ok"], true);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut offered = false;
        while std::time::Instant::now() < deadline {
            let status = core.request(r#"{"action":"update_status"}"#);
            if status["data"]["available"]["version"] == "999.0.0" {
                offered = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(offered, "expected update offer 999.0.0");

        assert_eq!(core.request(r#"{"action":"download_update"}"#)["ok"], true);
        let mut ready_path = None;
        while std::time::Instant::now() < deadline {
            let status = core.request(r#"{"action":"update_status"}"#);
            if let Some(path) = status["data"]["ready_path"].as_str() {
                ready_path = Some(path.to_owned());
                break;
            }
            assert_eq!(status["data"]["error"], "");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(ready_path.is_some());
        let ready_path = ready_path.unwrap();
        assert!(Path::new(&ready_path).exists());

        let marked = core.request(
            &json!({
                "action": "mark_update_installed",
                "uri": "content://dev.lira.clean.apk/updates/Lira-Clean-999.0.0.apk",
            })
            .to_string(),
        );
        assert_eq!(marked["ok"], true);
        assert_eq!(marked["data"]["test_started"], true);
        assert!(profile.path().join("update-installer-test.json").exists());

        // Same config re-sent after lifecycle resume must preserve downloaded state.
        let preserved = core.request(
            &json!({
                "action": "configure_updates",
                "version": "0.1.7-preview",
                "endpoint": format!("{origin}/updates/lira-clean/latest"),
                "test_mode": true,
            })
            .to_string(),
        );
        assert_eq!(preserved["data"]["ready_path"], ready_path);

        server_task.abort();
    }

    #[test]
    fn social_actions_snapshot_friends_account_and_volume() {
        let profile = tempfile::tempdir().unwrap();
        let core = MobileCore::start(
            profile.path(),
            TestNetwork {
                loopback: true,
                catalog: Some("http://127.0.0.1:1/catalog".into()),
            },
        )
        .unwrap();
        assert_eq!(
            core.request(r#"{"action":"save_name","name":"Mika Android"}"#)["ok"],
            true
        );
        let snapshot = core.request(r#"{"action":"social_snapshot","hub":false}"#);
        assert_eq!(snapshot["ok"], true, "{snapshot}");
        assert!(
            snapshot["data"]["user_id"]
                .as_str()
                .is_some_and(|id| id.starts_with("u-"))
        );
        assert_eq!(
            snapshot["data"]["hub"]["badges"].as_array().unwrap().len(),
            3
        );
        assert_eq!(snapshot["data"]["account"]["signed_in"], false);

        // Pedido de amizade por código + DM ficam no snapshot/thread.
        let added = core.request(
            r#"{"action":"social_add_friend","user_id":"u-abcdefghijklmnopqrst","name":"Nara"}"#,
        );
        assert_eq!(added["ok"], true, "{added}");
        assert_eq!(added["data"]["requests_out"].as_array().unwrap().len(), 1);
        let sent = core.request(
            r#"{"action":"social_send_dm","user_id":"u-abcdefghijklmnopqrst","text":"oi Nara"}"#,
        );
        assert_eq!(sent["ok"], true, "{sent}");
        assert_eq!(sent["data"]["thread"]["messages"][0]["content"], "oi Nara");
        assert_eq!(
            core.request(r#"{"action":"social_add_friend","user_id":"invalido"}"#)["ok"],
            false
        );
        assert_eq!(
            core.request(r#"{"action":"social_join_room","code":"NAOEXISTE"}"#)["ok"],
            false
        );

        // Conta: modo inválido e e-mail inválido não sobem rede.
        assert_eq!(
            core.request(r#"{"action":"account_submit","mode":"outro"}"#)["ok"],
            false
        );
        assert_eq!(
            core.request(
                r#"{"action":"account_submit","mode":"sign_in","email":"sem-arroba","password":"x"}"#
            )["ok"],
            false
        );

        // Volume por usuário/live aparece no snapshot compat.
        let volume = core.request(r#"{"action":"compat_volume","peer_id":"peer-a","percent":150}"#);
        assert_eq!(volume["ok"], true, "{volume}");
        let live = core.request(r#"{"action":"compat_live_volume","percent":40}"#);
        assert_eq!(live["data"]["live_volume"], 40);
        assert_eq!(live["data"]["sas_code"], Value::Null);
        assert_eq!(
            core.request(r#"{"action":"compat_teleport","peer_id":"peer-a"}"#)["ok"],
            false
        );
        assert_eq!(
            core.request(r#"{"action":"call_volume","peer":"peer-a","percent":50}"#)["ok"],
            true
        );
        assert_eq!(
            core.request(r#"{"action":"save_bio","bio":"Olá do Android"}"#)["ok"],
            true
        );
        assert_eq!(
            core.request(r#"{"action":"profile"}"#)["data"]["bio"],
            "Olá do Android"
        );
    }

    #[test]
    fn clean_friends_avatar_audio_files_and_sharing_actions() {
        let profile = tempfile::tempdir().unwrap();
        let core = MobileCore::start(
            profile.path(),
            TestNetwork {
                loopback: true,
                catalog: Some("http://127.0.0.1:1/catalog".into()),
            },
        )
        .unwrap();
        assert_eq!(
            core.request(r#"{"action":"save_name","name":"Mika Android"}"#)["ok"],
            true
        );

        // Amigos do grupo Clean: snapshot vazio, convite inválido recusado.
        let clean = core.request(r#"{"action":"clean_snapshot"}"#);
        assert_eq!(clean["ok"], true, "{clean}");
        assert_eq!(clean["data"]["contacts"], json!([]));
        assert_eq!(clean["data"]["profile"]["has_avatar"], false);
        assert_eq!(
            core.request(r#"{"action":"clean_invite","peer":"invalido"}"#)["ok"],
            false
        );
        assert_eq!(
            core.request(r#"{"action":"clean_send_dm","peer":"invalido","text":"oi"}"#)["ok"],
            false
        );

        // Avatar: inválido recusado, PNG aceito e devolvido em base64.
        assert_eq!(
            core.request(r#"{"action":"save_avatar","data":"aGVsbG8="}"#)["ok"],
            false
        );
        let saved =
            core.request(r#"{"action":"save_avatar","data":"iVBORw0KGgoxMjM0"}"#);
        assert_eq!(saved["ok"], true, "{saved}");
        assert_eq!(saved["data"]["has_avatar"], true);
        assert_eq!(
            core.request(r#"{"action":"avatar_data"}"#)["data"]["data"],
            "iVBORw0KGgoxMjM0"
        );
        assert_eq!(
            core.request(r#"{"action":"profile"}"#)["data"]["has_avatar"],
            true
        );

        // Áudio: ganhos limitados a 200%, rota e flags persistidos.
        let audio = core.request(
            r#"{"action":"save_audio","audio":{"output":"speaker","output_label":"Alto-falante","volume":250,"microphone":80,"noise":false,"echo":true,"attenuation":true}}"#,
        );
        assert_eq!(audio["ok"], true, "{audio}");
        assert_eq!(audio["data"]["audio"]["volume"], 200);
        assert_eq!(audio["data"]["audio"]["microphone"], 80);
        assert_eq!(audio["data"]["audio"]["output"], "speaker");
        assert_eq!(audio["data"]["audio"]["noise"], false);

        // Arquivos: enviar para a sala e baixar o próprio anexo.
        let created = core.request(r#"{"action":"create","name":"Sala Arquivos"}"#);
        let group = created["data"]["group"].as_str().unwrap().to_owned();
        let source = profile.path().join("relatorio.txt");
        std::fs::write(&source, b"conteudo do arquivo").unwrap();
        let sent = core.request(
            &json!({
                "action": "send_file",
                "group": group,
                "channel": "geral",
                "path": source.to_string_lossy(),
            })
            .to_string(),
        );
        assert_eq!(sent["ok"], true, "{sent}");
        let job = sent["data"]["job"].as_u64().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let status = core.request(&json!({"action":"file_status","job":job}).to_string());
            if status["data"]["done"] == true {
                assert_eq!(status["data"]["error"], Value::Null, "{status}");
                break;
            }
            assert!(std::time::Instant::now() < deadline, "send_file travou");
            std::thread::sleep(Duration::from_millis(50));
        }
        let snapshot = core.request(&json!({"action":"snapshot","group":group}).to_string());
        let attachment = snapshot["data"]["messages"][0]["attachment"].clone();
        assert_eq!(attachment["name"], "relatorio.txt", "{snapshot}");
        let download = core.request(
            &json!({
                "action": "download_file",
                "attachment": attachment,
                "group": group,
            })
            .to_string(),
        );
        assert_eq!(download["ok"], true, "{download}");
        let job = download["data"]["job"].as_u64().unwrap();
        let path = loop {
            let status = core.request(&json!({"action":"file_status","job":job}).to_string());
            if status["data"]["done"] == true {
                assert_eq!(status["data"]["error"], Value::Null, "{status}");
                break status["data"]["path"].as_str().unwrap().to_owned();
            }
            assert!(std::time::Instant::now() < deadline, "download_file travou");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(
            std::fs::read(path).unwrap(),
            b"conteudo do arquivo".to_vec()
        );

        // Compartilhar/câmera sem chamada/sala: erro claro, sem travar.
        assert_eq!(
            core.request(r#"{"action":"share_screen","sharing":true,"source":"screen"}"#)["ok"],
            false
        );
        assert_eq!(
            core.request(r#"{"action":"compat_sharing","sharing":true}"#)["ok"],
            false
        );
        assert_eq!(
            core.request(r#"{"action":"compat_camera","camera":true}"#)["ok"],
            false
        );
        let compat = core.request(r#"{"action":"compat_snapshot"}"#);
        assert_eq!(compat["data"]["sharing"], false);
        assert_eq!(compat["data"]["camera"], false);
    }
}
