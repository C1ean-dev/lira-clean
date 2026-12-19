//! Sessão convidada do Lira normal (compat) no Android.
//!
//! Contrato JSON com a UI Java (ações `compat_*` em `MobileCore::request`):
//! `compat_join`/`compat_leave`/`compat_send`/`compat_snapshot`/
//! `compat_voice_area`/`compat_microphone` devolvem o snapshot descrito em
//! [`CompatSession::snapshot`]. A conexão roda numa task; `compat_join`
//! retorna na hora com `connecting: true` e a UI acompanha pelo
//! `compat_snapshot` (erro de conexão aparece em `error`).
//!
//! Limites (PC/celular fraco): mensagens ≤ 200, roster ≤ 128, canais
//! ≤ 64, pares/estatísticas de mídia ≤ 64, buffer de reprodução
//! ≤ 200 ms por par (≤ 32 pares), fila de microfone ≤ 500 ms (no
//! núcleo compat). Texto validado com `wire::chat_text`, convite com o
//! teto do `parse_invite` do núcleo.

use lira_clean::{
    lira_compat::{
        CompatError, Identity, MAX_INVITE_LEN, ParsedInvite,
        friends::FriendsStore,
        parse_invite, random_uuid_v4,
        transport::{
            ChannelInfo, EncodedVideoFrame, GuestConfig, GuestEvent, GuestHandle, MediaConfig,
            PlayerInfo, VideoCodec, VoiceArea, VoicePcmSource, connect_guest,
        },
    },
    wire,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::runtime::Runtime;

const MAX_MESSAGES: usize = 200;
const MAX_ROSTER: usize = 128;
const MAX_CHANNELS: usize = 64;
const MAX_MEDIA_PEERS: usize = 64;
const MAX_MEDIA_STATS: usize = 64;
/// Fila de frames de tela recebidos para o decodificador Java:
/// ~2 s a 60 fps ou 8 MiB, o que vier primeiro (descarta o antigo).
const MAX_VIDEO_FRAMES: usize = 120;
const MAX_VIDEO_BYTES: usize = 8 * 1024 * 1024;
const MAX_PLAYBACK_PEERS: usize = 32;
/// 200 ms a 48 kHz por par; excesso descarta o mais antigo.
const MAX_PLAYBACK_SAMPLES_PER_PEER: usize = 9_600;
const IDENTITY_FILE: &str = "lira-compat-identity.bin";

type Result<T> = std::result::Result<T, String>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

/// O convite é do Lira normal (e não do Lira Clean)? Só os formatos
/// inequívocos: `LIRA-ALL:`/`LIRA-DIRECT:`/`lira://join?invite=`/link
/// `/join#invite=`. Código de sala puro é ambíguo e fica no fluxo
/// antigo; convites Clean são `lira://join/v1|v2|v3/...`.
pub fn is_lira_invite(input: &str) -> bool {
    let value = input.trim();
    if value.starts_with("LIRA-ALL:")
        || value.starts_with("LIRA-DIRECT:")
        || value.starts_with("lira://join?invite=")
    {
        return true;
    }
    (value.starts_with("https://") || value.starts_with("http://"))
        && (value.contains("/join#invite=") || value.contains("/join/#invite="))
}

fn compat_error_pt(error: CompatError) -> String {
    match error {
        CompatError::Expired => {
            "Convite do Lira expirado. Peça um convite novo para quem hospeda a sala.".into()
        }
        CompatError::TooLarge => "Convite do Lira grande demais.".into(),
        CompatError::Invalid(why) => format!("Convite do Lira inválido ({why})."),
        _ => format!("Não foi possível usar o convite do Lira: {error}."),
    }
}

/// Identidade P-256 persistida no perfil: 32 bytes crus do escalar em
/// `lira-compat-identity.bin` (0600 no Unix/Android). Arquivo
/// corrompido (tamanho/escalar inválido) é regenerado; nunca logar o
/// conteúdo.
pub(crate) fn load_or_create_identity(profile_dir: &Path) -> Result<Identity> {
    let path = profile_dir.join(IDENTITY_FILE);
    match std::fs::read(&path) {
        Ok(bytes) if bytes.len() == 32 => {
            if let Ok(identity) = Identity::from_scalar_bytes(&bytes) {
                return Ok(identity);
            }
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "Não foi possível ler a identidade do Lira: {error}"
            ));
        }
    }
    let identity =
        Identity::generate().map_err(|_| "Não foi possível criar a identidade do Lira.")?;
    write_private_file(&path, &identity.scalar_bytes())
        .map_err(|error| format!("Não foi possível guardar a identidade do Lira: {error}"))?;
    Ok(identity)
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let temporary = path.with_extension("bin.tmp");
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(&temporary, path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// `gameId` = `userId` `u-…` persistido no perfil (migra do antigo
/// `clean-<fp16>` sem tocar na identidade P-256; mesma regra da UI
/// nativa e do `lira-guest`). A API de amigos/conta do núcleo fica
/// pronta para a UI Android; esta rodada só expõe o `gameId`.
fn game_id(profile_dir: &Path, identity: &Identity) -> String {
    FriendsStore::load_or_create(profile_dir)
        .map(|store| store.user_id)
        .unwrap_or_else(|_| format!("clean-{}", &identity.fingerprint()[..16]))
}

#[derive(Clone)]
struct RosterEntry {
    id: String,
    name: String,
    game_id: Option<String>,
    is_host: bool,
    is_screen_sharing: bool,
}

#[derive(Clone)]
struct ChannelEntry {
    id: String,
    name: String,
}

#[derive(Clone)]
struct MessageEntry {
    id: String,
    sender_id: String,
    sender_name: String,
    channel_id: String,
    content: String,
    timestamp: i64,
}

#[derive(Clone)]
struct MediaPeerEntry {
    peer_id: String,
    kind: String,
    direction: String,
    e2ee_media: bool,
}

#[derive(Clone)]
struct MediaStatEntry {
    peer_id: String,
    kind: String,
    codec: String,
    packets: u64,
    bytes: u64,
    rms: f64,
    keyframes: u64,
    frames: u64,
}

struct VideoFrameEntry {
    peer_id: String,
    keyframe: bool,
    width: u16,
    height: u16,
    data: Vec<u8>,
}

#[derive(Default)]
struct CompatState {
    active: bool,
    connecting: bool,
    room: Option<String>,
    peer_id: Option<String>,
    host_peer_id: Option<String>,
    host_fingerprint: Option<String>,
    sas_code: Option<String>,
    name: String,
    roster: Vec<RosterEntry>,
    voice_areas: Vec<VoiceArea>,
    channels: Vec<ChannelEntry>,
    messages: Vec<MessageEntry>,
    media_peers: Vec<MediaPeerEntry>,
    media_stats: Vec<MediaStatEntry>,
    screen_peer: Option<String>,
    screen_codec: Option<String>,
    sharing: bool,
    camera: bool,
    video_frames: VecDeque<VideoFrameEntry>,
    video_bytes: usize,
    video_dims: Option<(u16, u16)>,
    pending_dms: VecDeque<crate::social::IncomingDirect>,
    pending_receipts: VecDeque<crate::social::IncomingReceipt>,
    error: Option<String>,
}

impl CompatState {
    fn push_message(&mut self, message: MessageEntry) {
        if self
            .messages
            .iter()
            .any(|existing| existing.id == message.id)
        {
            return;
        }
        self.messages.push(message);
        if self.messages.len() > MAX_MESSAGES {
            let excess = self.messages.len() - MAX_MESSAGES;
            self.messages.drain(..excess);
        }
    }

    fn default_channel(&self) -> String {
        self.channels
            .first()
            .map(|channel| channel.id.clone())
            .unwrap_or_else(|| "general".to_string())
    }
}

/// Buffer de reprodução do compat: um fila por par para a mixagem no
/// `playback()` somar quem fala ao mesmo tempo em vez de enfileirar
/// um atrás do outro.
struct CompatPlayback {
    peers: BTreeMap<String, VecDeque<i16>>,
    /// Volume individual por usuário (0.0–2.0), como no desktop.
    peer_volumes: BTreeMap<String, f32>,
    /// Volume do áudio da live/tela compartilhada (0.0–2.0).
    live_volume: f32,
    screen_peer: Option<String>,
}

impl Default for CompatPlayback {
    fn default() -> Self {
        Self {
            peers: BTreeMap::new(),
            peer_volumes: BTreeMap::new(),
            live_volume: 1.0,
            screen_peer: None,
        }
    }
}

impl CompatPlayback {
    fn push(&mut self, peer_id: &str, samples: &[i16]) {
        if peer_id.is_empty() || peer_id.len() > 512 || samples.is_empty() {
            return;
        }
        if !self.peers.contains_key(peer_id) && self.peers.len() >= MAX_PLAYBACK_PEERS {
            return;
        }
        let queue = self.peers.entry(peer_id.to_string()).or_default();
        let accepted = samples.len().min(MAX_PLAYBACK_SAMPLES_PER_PEER);
        let samples = &samples[samples.len() - accepted..];
        let overflow = (queue.len() + accepted).saturating_sub(MAX_PLAYBACK_SAMPLES_PER_PEER);
        if overflow > 0 {
            let drain = overflow.min(queue.len());
            queue.drain(..drain);
        }
        queue.extend(samples.iter().copied());
    }

    /// Soma até `output.len()` amostras de cada par em `output`
    /// (f32 normalizado; quem chama faz o clamp final). Com
    /// `muted`, drena e descarta para não acumular atraso.
    fn mix_into(&mut self, output: &mut [f32], muted: bool) {
        // Mesmo roteamento de ganho do desktop: `peer::live-voice` é o
        // microfone de quem compartilha (volume do usuário); a trilha
        // principal de quem compartilha é o áudio da tela (volume da
        // live); o resto é voz (volume do usuário).
        let live_voice_bases: Vec<String> = self
            .peers
            .keys()
            .filter_map(|key| key.strip_suffix("::live-voice").map(str::to_string))
            .collect();
        let peer_volumes = self.peer_volumes.clone();
        let live_volume = self.live_volume;
        let screen_peer = self.screen_peer.clone();
        for (stream_key, queue) in &mut self.peers {
            let gain = if let Some(base) = stream_key.strip_suffix("::live-voice") {
                peer_volumes.get(base).copied().unwrap_or(1.0)
            } else if screen_peer.as_deref() == Some(stream_key.as_str())
                || live_voice_bases.contains(stream_key)
            {
                live_volume
            } else {
                peer_volumes.get(stream_key).copied().unwrap_or(1.0)
            }
            .clamp(0.0, 2.0);
            let count = queue.len().min(output.len());
            for slot in &mut output[..count] {
                if let Some(sample) = queue.pop_front()
                    && !muted
                {
                    *slot += f32::from(sample) / 32_768.0 * gain;
                }
            }
        }
        self.peers.retain(|_, queue| !queue.is_empty());
    }

    fn peer_volume_percent(&self, peer_id: &str) -> u16 {
        (self.peer_volumes.get(peer_id).copied().unwrap_or(1.0) * 100.0).round() as u16
    }

    fn set_peer_volume(&mut self, peer_id: &str, percent: u16) {
        if peer_id.is_empty() || peer_id.len() > 512 {
            return;
        }
        let gain = f32::from(percent.min(200)) / 100.0;
        if (gain - 1.0).abs() < 0.005 {
            self.peer_volumes.remove(peer_id);
        } else {
            self.peer_volumes.insert(peer_id.to_string(), gain);
        }
    }

    fn remove_peer(&mut self, peer_id: &str) {
        self.peers.remove(peer_id);
    }

    fn clear(&mut self) {
        self.peers.clear();
        self.screen_peer = None;
    }
}

fn capped(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn is_peer_sharing(state: &CompatState, peer_id: &str) -> bool {
    state
        .roster
        .iter()
        .any(|player| player.id == peer_id && player.is_screen_sharing)
}

fn has_main_media(state: &CompatState, peer_id: &str) -> bool {
    state
        .media_peers
        .iter()
        .any(|peer| peer.peer_id == peer_id && peer.kind == "main")
}

fn clear_screen(state: &mut CompatState) {
    state.screen_peer = None;
    state.screen_codec = None;
    state.video_frames.clear();
    state.video_bytes = 0;
    state.video_dims = None;
}

fn sync_screen_peer(state: &mut CompatState, playback: &mut CompatPlayback) {
    let keep_current = state
        .screen_peer
        .as_deref()
        .is_some_and(|peer_id| is_peer_sharing(state, peer_id));
    if !keep_current {
        clear_screen(state);
        if let Some(peer_id) = state
            .roster
            .iter()
            .find(|player| player.is_screen_sharing && has_main_media(state, &player.id))
            .map(|player| player.id.clone())
        {
            state.screen_peer = Some(peer_id);
        }
    }
    playback.screen_peer = state.screen_peer.clone();
}

fn apply_event(state: &mut CompatState, playback: &mut CompatPlayback, event: GuestEvent) {
    match event {
        GuestEvent::HostVerified {
            fingerprint,
            sas_code,
        } => {
            state.host_fingerprint = Some(fingerprint);
            state.sas_code = Some(capped(&sas_code, 64));
            state.error = None;
        }
        GuestEvent::Roster(players) => {
            state.roster = players
                .into_iter()
                .take(MAX_ROSTER)
                .map(|player: PlayerInfo| RosterEntry {
                    id: capped(&player.peer_id, 512),
                    name: capped(&player.name, 64),
                    game_id: player.game_id.as_deref().map(|game_id| capped(game_id, 64)),
                    is_host: player.is_host,
                    is_screen_sharing: player.is_screen_sharing,
                })
                .collect();
            sync_screen_peer(state, playback);
        }
        GuestEvent::VoiceAreas(areas) => state.voice_areas = areas,
        GuestEvent::Channels(channels) => {
            state.channels = channels
                .into_iter()
                .filter(|channel: &ChannelInfo| !channel.id.is_empty())
                .take(MAX_CHANNELS)
                .map(|channel| ChannelEntry {
                    id: capped(&channel.id, 512),
                    name: capped(&channel.name, 64),
                })
                .collect();
        }
        GuestEvent::Chat(message) => {
            let text = |field: &str| {
                message
                    .get(field)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            };
            let (id, sender_id) = (text("id"), text("senderId"));
            let mut content = text("content").to_string();
            let attachment_name = message
                .get("attachment")
                .or_else(|| message.get("fileOffer"))
                .and_then(|att| att.get("name"))
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty());
            if let Some(name) = attachment_name {
                if content.is_empty() {
                    content = format!("[Arquivo: {name}]");
                } else {
                    content = format!("{content}\n[Arquivo: {name}]");
                }
            }
            if id.is_empty() || sender_id.is_empty() || content.is_empty() {
                return;
            }
            let raw_channel = text("channelId");
            let zone_id = text("zoneId");
            let channel_id = if raw_channel == "current-zone" && !zone_id.is_empty() {
                format!("zone:{}", capped(zone_id, 500))
            } else {
                capped(raw_channel, 512)
            };
            let message = MessageEntry {
                id: capped(id, 512),
                sender_id: capped(sender_id, 512),
                sender_name: capped(text("senderName"), 64),
                channel_id,
                content: capped(&content, 4000),
                timestamp: message
                    .get("timestamp")
                    .and_then(Value::as_i64)
                    .unwrap_or_default(),
            };
            state.push_message(message);
        }
        GuestEvent::MediaConnected {
            peer_id,
            kind,
            direction,
            e2ee_media,
        } => {
            let entry = MediaPeerEntry {
                peer_id: capped(&peer_id, 512),
                kind: capped(&kind, 32),
                direction: capped(&direction, 8),
                e2ee_media,
            };
            if let Some(existing) = state
                .media_peers
                .iter_mut()
                .find(|existing| existing.peer_id == entry.peer_id && existing.kind == entry.kind)
            {
                *existing = entry;
            } else if state.media_peers.len() < MAX_MEDIA_PEERS {
                state.media_peers.push(entry);
            }
            sync_screen_peer(state, playback);
        }
        GuestEvent::MediaStats(stats) => {
            let entry = MediaStatEntry {
                peer_id: capped(&stats.peer_id, 512),
                kind: capped(&stats.kind, 32),
                codec: capped(&stats.codec, 64),
                packets: stats.packets,
                bytes: stats.bytes,
                rms: stats.audio_rms,
                keyframes: stats.keyframes,
                frames: stats.frames,
            };
            if let Some(existing) = state
                .media_stats
                .iter_mut()
                .find(|existing| existing.peer_id == entry.peer_id && existing.kind == entry.kind)
            {
                *existing = entry;
            } else if state.media_stats.len() < MAX_MEDIA_STATS {
                state.media_stats.push(entry);
            }
        }
        GuestEvent::MediaVoicePcm { peer_id, samples } => {
            playback.push(&peer_id, &samples);
        }
        GuestEvent::MediaVideoFrame {
            peer_id,
            codec,
            keyframe,
            data,
        } => {
            let capped_peer = capped(&peer_id, 512);
            if !is_peer_sharing(state, &capped_peer) {
                return;
            }
            match state.screen_peer.as_deref() {
                None => {
                    state.screen_peer = Some(capped_peer.clone());
                    playback.screen_peer = state.screen_peer.clone();
                }
                Some(current) if current != capped_peer.as_str() => {
                    return;
                }
                Some(_) => {}
            }
            // Só H.264 vai ao decodificador do aparelho; VP8/VP9
            // ficam no indicador textual (screen_codec no snapshot).
            state.screen_codec = Some(capped(&codec, 64));
            if !codec.to_ascii_lowercase().contains("h264") {
                return;
            }
            if keyframe
                && let Some([width, height]) = lira_clean::media::video::h264_dimensions(&data)
            {
                state.video_dims = Some((width, height));
            }
            let Some((width, height)) = state.video_dims else {
                return;
            };
            if data.len() > MAX_VIDEO_BYTES {
                return;
            }
            while state.video_frames.len() >= MAX_VIDEO_FRAMES
                || state.video_bytes + data.len() > MAX_VIDEO_BYTES
            {
                let Some(old) = state.video_frames.pop_front() else {
                    break;
                };
                state.video_bytes = state.video_bytes.saturating_sub(old.data.len());
            }
            state.video_bytes += data.len();
            state.video_frames.push_back(VideoFrameEntry {
                peer_id: capped_peer,
                keyframe,
                width,
                height,
                data,
            });
        }
        GuestEvent::MediaClosed { peer_id, kind, .. } => {
            state
                .media_peers
                .retain(|peer| !(peer.peer_id == peer_id && peer.kind == kind));
            playback.remove_peer(&peer_id);
            if kind == "main" && state.screen_peer.as_deref() == Some(peer_id.as_str()) {
                clear_screen(state);
            } else {
                state.video_frames.retain(|frame| frame.peer_id != peer_id);
                state.video_bytes = state
                    .video_frames
                    .iter()
                    .map(|frame| frame.data.len())
                    .sum();
            }
            sync_screen_peer(state, playback);
        }
        GuestEvent::DirectMessage {
            peer_id,
            game_id,
            message,
        } => {
            if state.pending_dms.len() >= 256 {
                state.pending_dms.pop_front();
            }
            state.pending_dms.push_back(crate::social::IncomingDirect {
                peer_id: capped(&peer_id, 512),
                game_id: game_id.as_deref().map(|id| capped(id, 64)),
                message,
            });
        }
        GuestEvent::DirectReceipt {
            game_id, receipt, ..
        } => {
            if state.pending_receipts.len() >= 256 {
                state.pending_receipts.pop_front();
            }
            state
                .pending_receipts
                .push_back(crate::social::IncomingReceipt {
                    game_id: game_id.as_deref().map(|id| capped(id, 64)),
                    receipt,
                });
        }
        GuestEvent::System(text) => {
            let content = capped(text.trim(), 512);
            if content.is_empty() {
                return;
            }
            let channel_id = state.default_channel();
            state.push_message(MessageEntry {
                id: random_uuid_v4().unwrap_or_else(|_| format!("sistema-{}", now_ms())),
                sender_id: "sistema".to_string(),
                sender_name: "Sistema".to_string(),
                channel_id,
                content,
                timestamp: now_ms(),
            });
        }
        GuestEvent::Closed(reason) => {
            state.active = false;
            state.connecting = false;
            state.error = Some(if reason.trim().is_empty() {
                "Conexão com a sala do Lira encerrada.".to_string()
            } else {
                format!("Conexão com a sala do Lira encerrada: {reason}")
            });
        }
    }
}

pub struct CompatSession {
    profile_dir: PathBuf,
    state: Arc<Mutex<CompatState>>,
    playback: Arc<Mutex<CompatPlayback>>,
    handle: Arc<Mutex<Option<GuestHandle>>>,
    voice: VoicePcmSource,
    generation: Arc<AtomicU64>,
}

impl CompatSession {
    pub fn new(profile_dir: PathBuf) -> Self {
        Self {
            profile_dir,
            state: Arc::new(Mutex::new(CompatState::default())),
            playback: Arc::new(Mutex::new(CompatPlayback::default())),
            handle: Arc::new(Mutex::new(None)),
            voice: VoicePcmSource::new(),
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Snapshot do contrato com a UI Java.
    pub fn snapshot(&self) -> Value {
        let state = lock(&self.state);
        let playback = lock(&self.playback);
        json!({
            "active": state.active,
            "connecting": state.connecting,
            "room": state.room,
            "peer_id": state.peer_id,
            "host_peer_id": state.host_peer_id,
            "host_fingerprint": state.host_fingerprint,
            "sas_code": state.sas_code,
            "microphone": self.voice.microphone(),
            "voice_areas": state.voice_areas,
            "roster": state.roster.iter().map(|player| json!({
                "id": player.id,
                "name": player.name,
                "game_id": player.game_id,
                "is_host": player.is_host,
                "is_screen_sharing": player.is_screen_sharing,
            })).collect::<Vec<_>>(),
            "channels": state.channels.iter().map(|channel| json!({
                "id": channel.id,
                "name": channel.name,
            })).collect::<Vec<_>>(),
            "messages": state.messages.iter().map(|message| json!({
                "id": message.id,
                "sender_id": message.sender_id,
                "sender_name": message.sender_name,
                "channel_id": message.channel_id,
                "content": message.content,
                "timestamp": message.timestamp,
            })).collect::<Vec<_>>(),
            "media_peers": state.media_peers.iter().map(|peer| json!({
                "peer_id": peer.peer_id,
                "kind": peer.kind,
                "direction": peer.direction,
                "e2ee_media": peer.e2ee_media,
            })).collect::<Vec<_>>(),
            "media_stats": state.media_stats.iter().map(|stats| json!({
                "peer_id": stats.peer_id,
                "kind": stats.kind,
                "codec": stats.codec,
                "packets": stats.packets,
                "bytes": stats.bytes,
                "rms": stats.rms,
                "keyframes": stats.keyframes,
                "frames": stats.frames,
            })).collect::<Vec<_>>(),
            "peer_volumes": state.roster.iter().map(|player| json!({
                "peer_id": player.id,
                "percent": playback.peer_volume_percent(&player.id),
            })).collect::<Vec<_>>(),
            "live_volume": (playback.live_volume * 100.0).round() as u16,
            "sharing": state.sharing,
            "camera": state.camera,
            "screen_peer": state.screen_peer,
            "screen_codec": state.screen_codec,
            "error": state.error,
        })
    }

    /// Contexto da sala para presença/room-entry dos amigos.
    pub fn room_context(&self) -> Option<crate::social::RoomContext> {
        let state = lock(&self.state);
        if !state.active || state.connecting {
            return None;
        }
        Some(crate::social::RoomContext {
            code: state.room.clone()?,
            host_peer_id: state.host_peer_id.clone()?,
            host_fingerprint: state.host_fingerprint.clone(),
        })
    }

    /// Participantes com `userId` conhecido (`user_id -> peer_id`).
    pub fn room_user_ids(&self) -> BTreeMap<String, String> {
        let state = lock(&self.state);
        state
            .roster
            .iter()
            .filter_map(|player| {
                player
                    .game_id
                    .clone()
                    .filter(|game_id| lira_clean::lira_compat::friends::is_user_id(game_id))
                    .map(|game_id| (game_id, player.id.clone()))
            })
            .collect()
    }

    /// Drena DMs/recibos diretos recebidos pela sala.
    pub fn take_direct(
        &self,
    ) -> (
        Vec<crate::social::IncomingDirect>,
        Vec<crate::social::IncomingReceipt>,
    ) {
        let mut state = lock(&self.state);
        (
            state.pending_dms.drain(..).collect(),
            state.pending_receipts.drain(..).collect(),
        )
    }

    /// Envia DM/recibo direto cifrado para um participante da sala.
    pub fn send_direct(
        &self,
        runtime: &tokio::runtime::Handle,
        peer_id: &str,
        message: Value,
        receipt: bool,
    ) {
        let Some(handle) = lock(&self.handle).clone() else {
            return;
        };
        let peer_id = peer_id.to_string();
        runtime.spawn(async move {
            if receipt {
                let _ = handle.send_direct_receipt(&peer_id, message).await;
            } else {
                let _ = handle.send_direct_message(&peer_id, message).await;
            }
        });
    }

    pub fn set_peer_volume(&self, peer_id: &str, percent: u16) -> Value {
        lock(&self.playback).set_peer_volume(peer_id, percent);
        self.snapshot()
    }

    pub fn teleport(&self, peer_id: &str) -> Result<Value> {
        let handle = lock(&self.handle)
            .clone()
            .ok_or("Entre numa sala do Lira primeiro.")?;
        handle
            .teleport_to_peer(peer_id.to_string())
            .map_err(|error| error.to_string())?;
        Ok(self.snapshot())
    }

    pub fn set_live_volume(&self, percent: u16) -> Value {
        lock(&self.playback).live_volume = f32::from(percent.min(200)) / 100.0;
        self.snapshot()
    }

    /// Prepara o estado `connecting` e devolve a geração da sessão.
    /// Sessão anterior (se houver) é encerrada; o microfone mantém o
    /// estado que o usuário deixou (a captura só flui conectado).
    fn begin_session(
        &self,
        room: String,
        host_peer_id: String,
        host_fingerprint: Option<String>,
        name: String,
    ) -> u64 {
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(handle) = lock(&self.handle).take() {
            handle.close_now();
        }
        lock(&self.playback).clear();
        *lock(&self.state) = CompatState {
            active: true,
            connecting: true,
            room: Some(room),
            host_peer_id: Some(host_peer_id),
            host_fingerprint,
            name,
            ..CompatState::default()
        };
        generation
    }

    /// Valida o convite e inicia a conexão em task. Convite inválido
    /// é erro (pt-BR) e não derruba uma sessão já ativa.
    pub fn join(
        &self,
        runtime: &Runtime,
        invite: &str,
        name: &str,
        provided_game_id: Option<String>,
    ) -> Result<Value> {
        if invite.trim().len() > MAX_INVITE_LEN {
            return Err("Convite do Lira grande demais.".into());
        }
        let parsed = parse_invite(invite, now_ms()).map_err(compat_error_pt)?;
        self.join_parsed(runtime, parsed, name, provided_game_id)
    }

    /// Entra com convite já parseado (sala do Hub ou do amigo).
    pub fn join_parsed(
        &self,
        runtime: &Runtime,
        parsed: ParsedInvite,
        name: &str,
        provided_game_id: Option<String>,
    ) -> Result<Value> {
        let identity = load_or_create_identity(&self.profile_dir)?;
        let name = capped(name.trim(), 64);
        let name = if name.is_empty() {
            "Visitante".to_string()
        } else {
            name
        };
        let generation = self.begin_session(
            parsed.room.clone(),
            parsed.host_peer_id.clone(),
            parsed.host_key_fp.clone(),
            name.clone(),
        );
        let config = GuestConfig {
            invite: parsed,
            name,
            game_id: provided_game_id
                .filter(|id| lira_clean::lira_compat::friends::is_user_id(id))
                .unwrap_or_else(|| game_id(&self.profile_dir, &identity)),
            identity,
            signaling_url: None,
            ice_servers: None,
            ice_relay_only: false,
            media: MediaConfig {
                enabled: true,
                voice_tone_hz: None,
                voice_pcm: Some(self.voice.clone()),
                screen_test: false,
                emit_video_frames: true,
                emit_voice_pcm: true,
            },
        };
        let state = self.state.clone();
        let playback = self.playback.clone();
        let handle_slot = self.handle.clone();
        let voice = self.voice.clone();
        let generation_counter = self.generation.clone();
        runtime.spawn(async move {
            let current =
                |generation: u64| generation_counter.load(Ordering::Relaxed) == generation;
            match connect_guest(config).await {
                Ok(client) => {
                    let (handle, mut events) = client.into_handle_and_events();
                    if !current(generation) {
                        handle.close().await;
                        return;
                    }
                    {
                        let mut state = lock(&state);
                        state.peer_id = Some(handle.peer_id().to_string());
                        state.host_peer_id = Some(handle.host_peer_id().to_string());
                        state.room = Some(handle.room().to_string());
                        state.connecting = false;
                        state.active = true;
                    }
                    *lock(&handle_slot) = Some(handle.clone());
                    if !current(generation) {
                        // Saiu enquanto conectava: fecha e não ressuscita.
                        let stale = lock(&handle_slot).take();
                        if let Some(handle) = stale {
                            handle.close().await;
                        }
                        return;
                    }
                    while let Some(event) = events.recv().await {
                        if !current(generation) {
                            break;
                        }
                        let closed = matches!(event, GuestEvent::Closed(_));
                        apply_event(&mut lock(&state), &mut lock(&playback), event);
                        if closed {
                            break;
                        }
                    }
                    if current(generation) {
                        let mut state = lock(&state);
                        if state.active {
                            state.active = false;
                            state.connecting = false;
                            if state.error.is_none() {
                                state.error = Some("Conexão com a sala do Lira encerrada.".into());
                            }
                        }
                        drop(state);
                        lock(&handle_slot).take();
                        voice.set_microphone(false);
                        lock(&playback).clear();
                    }
                }
                Err(error) => {
                    if current(generation) {
                        let mut state = lock(&state);
                        state.active = false;
                        state.connecting = false;
                        state.error =
                            Some(format!("Não foi possível entrar na sala do Lira: {error}"));
                        drop(state);
                        voice.set_microphone(false);
                    }
                }
            }
        });
        Ok(self.snapshot())
    }

    /// Sai da sala (idempotente) e devolve o snapshot inativo. Se a
    /// conexão ainda estava abrindo, ela é fechada quando terminar de
    /// abrir (geração invalidada).
    pub async fn leave(&self) -> Value {
        self.generation.fetch_add(1, Ordering::Relaxed);
        let handle = lock(&self.handle).take();
        self.voice.set_microphone(false);
        lock(&self.playback).clear();
        *lock(&self.state) = CompatState::default();
        if let Some(handle) = handle {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle.close()).await;
        }
        self.snapshot()
    }

    /// Encerramento síncrono para o `Drop` do `MobileCore` (stop do
    /// JNI): invalida a geração, desliga o microfone e enfileira o
    /// fechamento do cliente.
    pub fn shutdown(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        if let Some(handle) = lock(&self.handle).take() {
            handle.close_now();
        }
        self.voice.set_microphone(false);
        lock(&self.playback).clear();
        let mut state = lock(&self.state);
        state.active = false;
        state.connecting = false;
    }

    /// Envia chat de grupo. A mensagem entra no snapshot na hora
    /// (eco local; o envelope cifrado não volta para o autor) e o
    /// envio roda em task — falha aparece em `error` do snapshot.
    pub fn send(&self, runtime: &Runtime, text: &str, channel: Option<&str>) -> Result<Value> {
        let text = wire::chat_text(text).map_err(str::to_owned)?;
        let channel = match channel {
            Some(channel) if !channel.trim().is_empty() => validate_channel(channel)?,
            _ => lock(&self.state).default_channel(),
        };
        let handle = match lock(&self.handle).clone() {
            Some(handle) => handle,
            None if lock(&self.state).connecting => {
                return Err("Aguarde a conexão com a sala do Lira.".into());
            }
            None => return Err("Entre numa sala do Lira primeiro.".into()),
        };
        {
            let mut state = lock(&self.state);
            if !state.active {
                return Err("Entre numa sala do Lira primeiro.".into());
            }
            let message = MessageEntry {
                id: random_uuid_v4()
                    .map_err(|_| "Não foi possível criar a mensagem.".to_string())?,
                sender_id: handle.peer_id().to_string(),
                sender_name: state.name.clone(),
                channel_id: channel.clone(),
                content: text.clone(),
                timestamp: now_ms(),
            };
            state.push_message(message);
        }
        let generation = self.generation.load(Ordering::Relaxed);
        let state = self.state.clone();
        let generation_counter = self.generation.clone();
        runtime.spawn(async move {
            if let Err(error) = handle.send_group_chat(&channel, &text).await
                && generation_counter.load(Ordering::Relaxed) == generation
            {
                lock(&state).error = Some(format!("Não foi possível enviar a mensagem: {error}"));
            }
        });
        Ok(self.snapshot())
    }

    /// Próximo frame de tela recebido para o decodificador Java:
    /// cabeçalho de 5 bytes (largura/altura u16 BE + keyframe u8)
    /// seguido do H.264 Annex-B. `None` sem frame na fila.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn take_video_frame(&self) -> Option<Vec<u8>> {
        let mut state = lock(&self.state);
        let frame = state.video_frames.pop_front()?;
        state.video_bytes = state.video_bytes.saturating_sub(frame.data.len());
        let mut packet = Vec::with_capacity(5 + frame.data.len());
        packet.extend_from_slice(&frame.width.to_be_bytes());
        packet.extend_from_slice(&frame.height.to_be_bytes());
        packet.push(u8::from(frame.keyframe));
        packet.extend_from_slice(&frame.data);
        Some(packet)
    }

    /// Declara compartilhamento de tela do aparelho (MediaProjection
    /// + encoder AVC no Java) e limpa a fila de frames recebidos.
    pub fn set_sharing(&self, runtime: &Runtime, sharing: bool) -> Result<Value> {
        let handle = lock(&self.handle)
            .clone()
            .ok_or("Entre numa sala do Lira primeiro.")?;
        lock(&self.state).sharing = sharing;
        runtime.spawn(async move {
            let _ = handle.set_screen_sharing(sharing).await;
        });
        Ok(self.snapshot())
    }

    /// Declara a câmera do aparelho (`isCameraOff: false` sem
    /// `isScreenSharing`); frames pela mesma trilha de vídeo.
    pub fn set_camera(&self, runtime: &Runtime, camera: bool) -> Result<Value> {
        let handle = lock(&self.handle)
            .clone()
            .ok_or("Entre numa sala do Lira primeiro.")?;
        lock(&self.state).camera = camera;
        runtime.spawn(async move {
            let _ = handle.set_camera(camera).await;
        });
        Ok(self.snapshot())
    }

    /// Frame H.264 Annex-B codificado no aparelho (tela ou câmera)
    /// para a trilha de vídeo principal da sala.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn send_video_frame(&self, runtime: &Runtime, annex_b: Vec<u8>, keyframe: bool) {
        if annex_b.is_empty() || annex_b.len() > MAX_VIDEO_BYTES {
            return;
        }
        let Some(handle) = lock(&self.handle).clone() else {
            return;
        };
        runtime.spawn(async move {
            let _ = handle
                .send_screen_frame(EncodedVideoFrame {
                    codec: VideoCodec::H264,
                    data: annex_b,
                    keyframe,
                    duration: Duration::from_millis(33),
                })
                .await;
        });
    }

    pub fn select_voice_area(
        &self,
        zone_id: Option<String>,
        house_id: Option<String>,
    ) -> Result<Value> {
        let handle = lock(&self.handle)
            .clone()
            .ok_or("Entre numa sala do Lira primeiro.")?;
        handle
            .select_voice_area(zone_id, house_id)
            .map_err(|error| error.to_string())?;
        Ok(self.snapshot())
    }

    /// Liga/desliga o microfone real. Vale antes de entrar (o
    /// `PLAYER_JOIN` já declara o `isMuted` certo) e durante a sessão
    /// (republica via `PLAYER_UPDATE`).
    pub async fn set_microphone(&self, enabled: bool) -> Value {
        self.voice.set_microphone(enabled);
        let handle = lock(&self.handle).clone();
        if let Some(handle) = handle {
            let _ =
                tokio::time::timeout(Duration::from_secs(2), handle.set_microphone(enabled)).await;
        }
        self.snapshot()
    }

    /// Captura do Android (480 amostras/10 ms): consome o PCM quando
    /// a sessão compat está conectada com o microfone ligado — nesse
    /// caso o chamador **não** manda o mesmo áudio para a chamada
    /// antiga do Clean (sem duplicar nem vazar para a sala errada).
    pub fn capture(&self, samples: &[i16]) -> bool {
        if !self.voice.microphone() {
            return false;
        }
        let connected = {
            let state = lock(&self.state);
            state.active && !state.connecting
        };
        if !connected || lock(&self.handle).is_none() {
            return false;
        }
        self.voice.push(samples);
        true
    }

    /// Mistura o PCM recebido do compat na saída do `playback()`.
    pub fn playback_mix(&self, output: &mut [f32], muted: bool) {
        lock(&self.playback).mix_into(output, muted);
    }
}

fn validate_channel(channel: &str) -> Result<String> {
    let channel = channel.trim();
    if channel.is_empty()
        || channel.len() > 512
        || !channel
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'.'))
    {
        return Err("Canal inválido.".into());
    }
    Ok(channel.to_string())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use lira_clean::lira_compat::transport::MediaStats;

    #[test]
    fn lira_invite_recognition_vs_clean_and_room_code() {
        for invite in [
            "LIRA-ALL:abc",
            "  LIRA-DIRECT:abc  ",
            "lira://join?invite=LIRA-ALL%3Aabc",
            "https://p01--lira--tj9yvq5j5cgs.code.run/join#invite=LIRA-ALL%3Aabc",
            "https://p01--lira--tj9yvq5j5cgs.code.run/join/#invite=abc",
        ] {
            assert!(is_lira_invite(invite), "{invite}");
        }
        for invite in [
            "lira://join/v1/abc",
            "lira://join/v2/abc",
            "lira://join/v3/abc",
            "SALA123",
            "sala-lira",
            "",
            "https://exemplo.com/outra#invite=abc",
        ] {
            assert!(!is_lira_invite(invite), "{invite}");
        }
    }

    #[test]
    fn initial_snapshot_matches_contract_shape() {
        let profile = tempfile::tempdir().unwrap();
        let session = CompatSession::new(profile.path().to_path_buf());
        let snapshot = session.snapshot();
        assert_eq!(snapshot["active"], false);
        assert_eq!(snapshot["connecting"], false);
        assert_eq!(snapshot["room"], Value::Null);
        assert_eq!(snapshot["peer_id"], Value::Null);
        assert_eq!(snapshot["host_peer_id"], Value::Null);
        assert_eq!(snapshot["host_fingerprint"], Value::Null);
        assert_eq!(snapshot["microphone"], false);
        assert_eq!(snapshot["roster"], json!([]));
        assert_eq!(snapshot["voice_areas"], json!([]));
        assert_eq!(snapshot["channels"], json!([]));
        assert_eq!(snapshot["messages"], json!([]));
        assert_eq!(snapshot["media_peers"], json!([]));
        assert_eq!(snapshot["media_stats"], json!([]));
        assert_eq!(snapshot["error"], Value::Null);
    }

    #[test]
    fn voice_selector_exposes_house_and_room_separately_from_chat() {
        let profile = tempfile::tempdir().unwrap();
        let session = CompatSession::new(profile.path().to_path_buf());
        let area = VoiceArea {
            zone_id: Some("house-zone-furn-a".into()),
            house_id: Some("furn-a".into()),
            name: "Casa Azul".into(),
            selected: true,
            occupants: vec!["Nara".into()],
        };
        apply_event(
            &mut lock(&session.state),
            &mut lock(&session.playback),
            GuestEvent::VoiceAreas(vec![area]),
        );
        let snapshot = session.snapshot();
        assert_eq!(snapshot["voice_areas"][0]["house_id"], "furn-a");
        assert_eq!(snapshot["voice_areas"][0]["zone_id"], "house-zone-furn-a");
        assert_eq!(snapshot["voice_areas"][0]["occupants"], json!(["Nara"]));
        assert_eq!(snapshot["voice_areas"][0]["selected"], true);
        assert_eq!(snapshot["channels"], json!([]));
    }

    #[test]
    fn identity_persists_with_restricted_permissions_and_recovers_from_corruption() {
        let profile = tempfile::tempdir().unwrap();
        let first = load_or_create_identity(profile.path()).unwrap();
        let path = profile.path().join(IDENTITY_FILE);
        assert_eq!(std::fs::read(&path).unwrap().len(), 32);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let second = load_or_create_identity(profile.path()).unwrap();
        assert_eq!(first.fingerprint(), second.fingerprint());
        assert_eq!(
            game_id(profile.path(), &first),
            game_id(profile.path(), &second)
        );
        assert!(lira_clean::lira_compat::friends::is_user_id(&game_id(
            profile.path(),
            &first
        )));

        std::fs::write(&path, b"corrompido").unwrap();
        let recovered = load_or_create_identity(profile.path()).unwrap();
        assert_ne!(recovered.fingerprint(), first.fingerprint());
        let again = load_or_create_identity(profile.path()).unwrap();
        assert_eq!(recovered.fingerprint(), again.fingerprint());
    }

    #[test]
    fn playback_mixes_peers_caps_and_mute_drains() {
        let mut playback = CompatPlayback::default();
        playback.push("peer-a", &[16_384; 480]);
        playback.push("peer-b", &[16_384; 480]);
        let mut output = [0.0_f32; 480];
        playback.mix_into(&mut output, false);
        assert!(output.iter().all(|sample| (*sample - 1.0).abs() < 0.001));

        // Teto por par: excesso descarta o mais antigo.
        playback.push("peer-a", &vec![1_i16; MAX_PLAYBACK_SAMPLES_PER_PEER + 480]);
        assert_eq!(
            playback.peers["peer-a"].len(),
            MAX_PLAYBACK_SAMPLES_PER_PEER
        );

        // Mudo drena sem som (não acumula atraso).
        let mut output = [0.0_f32; 480];
        playback.mix_into(&mut output, true);
        assert!(output.iter().all(|sample| *sample == 0.0));
        assert_eq!(
            playback.peers["peer-a"].len(),
            MAX_PLAYBACK_SAMPLES_PER_PEER - 480
        );

        // Volume por usuário e da live (mesmo roteamento do desktop).
        let mut playback = CompatPlayback::default();
        playback.set_peer_volume("peer-a", 50);
        playback.push("peer-a", &[16_384; 480]);
        let mut output = [0.0_f32; 480];
        playback.mix_into(&mut output, false);
        assert!(output.iter().all(|sample| (*sample - 0.25).abs() < 0.001));
        assert_eq!(playback.peer_volume_percent("peer-a"), 50);
        playback.set_peer_volume("peer-a", 100);
        assert_eq!(playback.peer_volume_percent("peer-a"), 100);
        // Quem compartilha: main = áudio da tela (live), live-voice = mic (usuário).
        playback.screen_peer = Some("sharer".to_string());
        playback.live_volume = 0.0;
        playback.push("sharer", &[16_384; 480]);
        playback.push("sharer::live-voice", &[16_384; 480]);
        let mut output = [0.0_f32; 480];
        playback.mix_into(&mut output, false);
        assert!(output.iter().all(|sample| (*sample - 0.5).abs() < 0.001));

        // Teto de pares.
        let mut playback = CompatPlayback::default();
        for index in 0..MAX_PLAYBACK_PEERS + 5 {
            playback.push(&format!("peer-{index}"), &[1; 10]);
        }
        assert_eq!(playback.peers.len(), MAX_PLAYBACK_PEERS);
    }

    #[test]
    fn events_update_state_with_caps_and_dedupe() {
        let mut state = CompatState {
            active: true,
            name: "Mika".into(),
            ..CompatState::default()
        };
        let mut playback = CompatPlayback::default();
        let players: Vec<PlayerInfo> = (0..200)
            .map(|index| PlayerInfo {
                peer_id: format!("peer-{index}"),
                name: format!("P{index}"),
                game_id: None,
                identity_key: None,
                e2ee_version: 2,
                is_host: index == 0,
                position: Default::default(),
                is_screen_sharing: index == 1,
                live_opt_in: false,
            })
            .collect();
        apply_event(&mut state, &mut playback, GuestEvent::Roster(players));
        assert_eq!(state.roster.len(), MAX_ROSTER);
        assert!(state.roster[0].is_host);
        assert!(state.roster[1].is_screen_sharing);

        let channels: Vec<ChannelInfo> = (0..100)
            .map(|index| ChannelInfo {
                id: format!("canal-{index}"),
                name: format!("Canal {index}"),
            })
            .collect();
        apply_event(&mut state, &mut playback, GuestEvent::Channels(channels));
        assert_eq!(state.channels.len(), MAX_CHANNELS);
        assert_eq!(state.default_channel(), "canal-0");

        for index in 0..250 {
            apply_event(
                &mut state,
                &mut playback,
                GuestEvent::Chat(json!({
                    "id": format!("msg-{index}"),
                    "senderId": "peer-1",
                    "senderName": "Host",
                    "channelId": "canal-0",
                    "content": format!("olá {index}"),
                    "timestamp": 1_700_000_000_000_i64 + index,
                })),
            );
        }
        assert_eq!(state.messages.len(), MAX_MESSAGES);
        assert_eq!(state.messages[0].content, "olá 50");
        // Duplicada não entra de novo.
        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::Chat(json!({
                "id": "msg-249", "senderId": "peer-1", "senderName": "Host",
                "channelId": "canal-0", "content": "olá 249", "timestamp": 1,
            })),
        );
        assert_eq!(state.messages.len(), MAX_MESSAGES);

        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::MediaConnected {
                peer_id: "peer-0".into(),
                kind: "main".into(),
                direction: "out".into(),
                e2ee_media: false,
            },
        );
        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::MediaStats(MediaStats {
                peer_id: "peer-0".into(),
                kind: "audio".into(),
                codec: "audio/opus".into(),
                packets: 50,
                bytes: 6000,
                audio_rms: 0.25,
                audio_peak: 0.5,
                frames: 0,
                keyframes: 0,
            }),
        );
        assert_eq!(state.media_peers.len(), 1);
        assert!(!state.media_peers[0].e2ee_media);
        assert_eq!(state.media_stats[0].rms, 0.25);

        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::MediaVoicePcm {
                peer_id: "peer-0".into(),
                samples: vec![1000; 960],
            },
        );
        assert_eq!(playback.peers["peer-0"].len(), 960);
        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::MediaClosed {
                peer_id: "peer-0".into(),
                kind: "main".into(),
                reason: "saiu".into(),
            },
        );
        assert!(state.media_peers.is_empty());
        assert!(!playback.peers.contains_key("peer-0"));

        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::Closed("host saiu".into()),
        );
        assert!(!state.active);
        assert!(state.error.as_deref().unwrap().contains("host saiu"));
    }

    #[test]
    fn ignores_dummy_video_without_active_live_and_clears_on_stop() {
        let mut state = CompatState {
            active: true,
            name: "Mika".into(),
            ..CompatState::default()
        };
        let mut playback = CompatPlayback::default();
        let player = |sharing: bool| PlayerInfo {
            peer_id: "host".into(),
            name: "Host".into(),
            game_id: None,
            identity_key: None,
            e2ee_version: 2,
            is_host: true,
            position: Default::default(),
            is_screen_sharing: sharing,
            live_opt_in: false,
        };
        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::Roster(vec![player(false)]),
        );
        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::MediaConnected {
                peer_id: "host".into(),
                kind: "main".into(),
                direction: "out".into(),
                e2ee_media: true,
            },
        );
        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::MediaVideoFrame {
                peer_id: "host".into(),
                codec: "video/H264".into(),
                keyframe: true,
                data: vec![0, 0, 0, 1, 0x67, 0x42],
            },
        );
        assert!(state.screen_peer.is_none());
        assert!(state.screen_codec.is_none());
        assert!(playback.screen_peer.is_none());

        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::Roster(vec![player(true)]),
        );
        assert_eq!(state.screen_peer.as_deref(), Some("host"));
        assert_eq!(playback.screen_peer.as_deref(), Some("host"));
        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::MediaVideoFrame {
                peer_id: "host".into(),
                codec: "video/H264".into(),
                keyframe: false,
                data: vec![0, 0, 0, 1, 0x41],
            },
        );
        assert_eq!(state.screen_codec.as_deref(), Some("video/H264"));

        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::Roster(vec![player(false)]),
        );
        assert!(state.screen_peer.is_none());
        assert!(state.screen_codec.is_none());
        assert!(state.video_frames.is_empty());
        assert!(playback.screen_peer.is_none());
    }

    #[test]
    fn join_validation_send_and_leave_without_network() {
        let profile = tempfile::tempdir().unwrap();
        let session = CompatSession::new(profile.path().to_path_buf());
        let runtime = Runtime::new().unwrap();

        // Convite inválido / grande demais: erro pt-BR, segue inativo.
        let error = session
            .join(&runtime, "LIRA-ALL:!!!", "Mika", None)
            .unwrap_err();
        assert!(error.contains("Convite do Lira"), "{error}");
        let error = session
            .join(&runtime, &"LIRA-ALL:".repeat(20_000), "Mika", None)
            .unwrap_err();
        assert!(error.contains("grande demais"), "{error}");
        assert_eq!(session.snapshot()["active"], false);

        // Enviar sem sessão e texto/canal inválidos.
        assert!(session.send(&runtime, "olá", None).is_err());
        assert!(session.send(&runtime, "   ", None).is_err());
        assert!(session.send(&runtime, &"a".repeat(501), None).is_err());
        assert!(
            session
                .send(&runtime, "olá", Some("canal com espaço"))
                .is_err()
        );

        // Microfone antes de entrar + snapshot connecting simulado.
        let snapshot = runtime.block_on(session.set_microphone(true));
        assert_eq!(snapshot["microphone"], true);
        session.begin_session("SALA".into(), "lira-SALA-host".into(), None, "Mika".into());
        let snapshot = session.snapshot();
        assert_eq!(snapshot["active"], true);
        assert_eq!(snapshot["connecting"], true);
        assert_eq!(snapshot["room"], "SALA");
        assert_eq!(snapshot["host_peer_id"], "lira-SALA-host");
        // Captura não flui enquanto conecta (sem vazar para outra sala).
        assert!(!session.capture(&[1000; 480]));

        let snapshot = runtime.block_on(session.leave());
        assert_eq!(snapshot["active"], false);
        assert_eq!(snapshot["connecting"], false);
        assert_eq!(snapshot["microphone"], false);
        assert_eq!(snapshot["room"], Value::Null);
        // Leave idempotente.
        assert_eq!(runtime.block_on(session.leave())["active"], false);
    }
}
