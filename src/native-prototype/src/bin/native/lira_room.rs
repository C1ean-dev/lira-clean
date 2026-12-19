//! Sala do Lira normal dentro da UI nativa (compat, sem mapa 2D).
//!
//! Espelha a sessão do Android (`android/rust/src/compat.rs`): conexão
//! assíncrona numa task do runtime do núcleo, identidade P-256 persistida
//! no perfil (0600 no Unix), tetos de roster/canais/mensagens e voz com
//! PCM real. A mais que o Android: frames de vídeo recebidos são
//! enfileirados para a UI decodificar (H.264 Annex-B via FFmpeg, ver
//! `avc::Decoder::new_annex_b`) e mostrar a tela compartilhada.
//!
//! A mídia usa SFrame (AES-256-GCM por frame) e prova DTLS assinada
//! (`E2EE_CALL_SIGNAL`) quando a sessão E2EE com o par está estabelecida,
//! espelhando o Lira normal; o chat de grupo é cifrado de ponta a ponta
//! (Sender Keys).

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use lira_clean::{
    lira_compat::{
        CompatError, IceServer, Identity, MAX_INVITE_LEN, ParsedInvite, create_chat_file_id,
        friends::FriendsStore,
        parse_invite, random_uuid_v4,
        transport::{
            COMPAT_MAX_CHAT_FILE_BYTES, COMPAT_MAX_INLINE_ATTACHMENT_BYTES, ChannelInfo,
            CompatChatAttachment, CompatChatFileOffer, EncodedVideoFrame, GuestConfig, GuestEvent,
            GuestHandle, MediaConfig, OutgoingChatFile, PlayerInfo, SCREEN_FRAME_INTERVAL,
            ScreenFeedback, VideoCodec, VoiceArea, VoicePcmSource, connect_guest, decode_data_url,
            guess_mime_type, is_previewable_image_mime,
        },
    },
    wire,
};
use serde_json::Value;
use tokio::runtime::Handle;

const MAX_MESSAGES: usize = 200;
const MAX_ROSTER: usize = 128;
const MAX_CHANNELS: usize = 64;
const MAX_MEDIA_PEERS: usize = 64;
/// Frames de vídeo aguardando decodificação na UI (tempo real: o excesso
/// descarta os mais antigos, mantendo o último keyframe quando possível).
const MAX_PENDING_FRAMES: usize = 64;
/// Teto do buffer de jitter de áudio por trilha: 240 ms a 48 kHz.
const MAX_PLAYBACK_SAMPLES_PER_PEER: usize = 11_520;
/// Pré-buffer inicial antes de iniciar reprodução (60 ms a 48 kHz).
const PLAYBACK_PRIME_SAMPLES: usize = 2_880;
/// Pré-buffer após underrun (40 ms a 48 kHz) para retomar sem novo clique.
const PLAYBACK_REPRIME_SAMPLES: usize = 1_920;
/// Alvo de latência ao descartar excesso acumulado (80 ms a 48 kHz).
const PLAYBACK_TARGET_TRIM_SAMPLES: usize = 3_840;
/// Rampa suave de 2 ms (96 amostras a 48 kHz) para evitar estalos em
/// início, underrun ou descarte de excesso.
const PLAYBACK_FADE_SAMPLES: usize = 96;
/// Mantém o estado da trilha de áudio por 5 s sem pacotes antes de limpar.
const PLAYBACK_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PLAYBACK_PEERS: usize = 64;
const VOICE_LEVEL_UPDATE_INTERVAL: Duration = Duration::from_millis(40);
const IDENTITY_FILE: &str = "lira-compat-identity.bin";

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

/// O convite é do Lira normal (e não do Lira Clean)? Mesma regra do
/// Android: só os formatos inequívocos. Convites Clean são
/// `lira://join/v1|v2|v3/...` e código de sala puro é ambíguo.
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
/// `lira-compat-identity.bin` (0600 no Unix). Arquivo corrompido é
/// regenerado; nunca logar o conteúdo. Mesma regra do Android.
pub fn load_or_create_identity(profile_dir: &Path) -> Result<Identity, String> {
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
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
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

/// `gameId` = `userId` `u-…` persistido (migra do antigo
/// `clean-<fp16>` sem tocar na identidade P-256).
pub fn game_id(profile_dir: &Path, identity: &Identity) -> String {
    FriendsStore::load_or_create(profile_dir)
        .map(|store| store.user_id)
        .unwrap_or_else(|_| format!("clean-{}", &identity.fingerprint()[..16]))
}

fn capped(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

#[derive(Clone)]
pub struct RosterEntry {
    pub id: String,
    pub name: String,
    /// `gameId` (`u-…`) para adicionar como amigo a partir da sala.
    pub game_id: Option<String>,
    pub is_host: bool,
    pub is_screen_sharing: bool,
    /// Onde a pessoa está no mapa do Lira: "em uma casa", "numa zona"
    /// ou `None` no corredor. A seleção da chamada usa `State::voice_areas`.
    pub place: Option<&'static str>,
    pub zone_id: Option<String>,
    pub house_id: Option<String>,
}

#[derive(Clone)]
pub struct ChannelEntry {
    pub id: String,
    pub name: String,
}

#[derive(Clone)]
pub struct AttachmentEntry {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub mime_type: String,
    /// Bytes decodificados em memória (anexos inline recebidos <= 15 MiB ou prévias locais).
    pub inline_bytes: Option<Arc<Vec<u8>>>,
    /// Caminho local quando o arquivo foi enviado por este cliente.
    pub local_path: Option<PathBuf>,
    /// PeerId do remetente (para baixar `fileOffer` via P2P).
    pub sender_peer_id: String,
    /// `true` quando anunciado como `fileOffer` (> 15 MiB, download sob demanda).
    pub is_offer: bool,
}

#[derive(Clone)]
pub struct MessageEntry {
    pub id: String,
    pub sender_name: String,
    pub channel_id: String,
    pub content: String,
    pub attachment: Option<AttachmentEntry>,
    pub mine: bool,
}

#[derive(Clone)]
pub struct PendingFrame {
    pub codec: String,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

#[derive(Clone)]
pub struct IncomingDirectMessage {
    pub peer_id: String,
    pub game_id: Option<String>,
    pub message: Value,
}

#[derive(Clone)]
pub struct IncomingDirectReceipt {
    pub game_id: Option<String>,
    pub receipt: Value,
}

#[derive(Default)]
pub struct State {
    pub active: bool,
    pub connecting: bool,
    pub room: Option<String>,
    pub peer_id: Option<String>,
    pub host_peer_id: Option<String>,
    pub host_fingerprint: Option<String>,
    pub sas_code: Option<String>,
    pub name: String,
    pub roster: Vec<RosterEntry>,
    pub voice_areas: Vec<VoiceArea>,
    pub channels: Vec<ChannelEntry>,
    pub messages: Vec<MessageEntry>,
    /// Pares de mídia conectados (peer, tipo) e se a mídia é E2EE (SFrame).
    pub media_peers: Vec<(String, String, bool)>,
    /// Nível de voz recebido por par (RMS + instante da última amostra).
    pub voice_levels: BTreeMap<String, (f64, Instant)>,
    /// Quem está compartilhando tela e sendo assistido explicitamente pelo usuário.
    pub screen_peer: Option<String>,
    /// Live selecionada pelo usuário via botão "Assistir à live" (opt-in).
    pub watched_screen_peer: Option<String>,
    pub screen_codec: Option<String>,
    /// Taxas medidas entre amostras de estatísticas da trilha RTP ativa.
    pub screen_rate: Option<(u32, u32)>, // FPS, kbps
    screen_rate_sample: Option<(Instant, u64, u64)>,
    pub screen_dropped: u64,
    pub screen_needs_keyframe: bool,
    pub pending_frames: VecDeque<PendingFrame>,
    pub pending_dms: VecDeque<IncomingDirectMessage>,
    pub pending_receipts: VecDeque<IncomingDirectReceipt>,
    pub sharing: bool,
    pub file_status: Option<String>,
    pub error: Option<String>,
}

impl State {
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

    pub fn default_channel(&self) -> String {
        self.channels
            .first()
            .map(|channel| channel.id.clone())
            .unwrap_or_else(|| "general".to_string())
    }
}

fn base_peer_id(stream_key: &str) -> &str {
    stream_key
        .split_once("::")
        .map_or(stream_key, |(base, _)| base)
}

fn pcm_rms(samples: &[i16]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let energy = samples
        .iter()
        .map(|sample| {
            let value = f64::from(*sample) / 32_768.0;
            value * value
        })
        .sum::<f64>()
        / samples.len() as f64;
    energy.sqrt()
}

struct PeerJitterStream {
    queue: VecDeque<i16>,
    primed: bool,
    prime_target: usize,
    fade_in_remaining: usize,
    last_sample: f32,
    fade_out_start: f32,
    fade_out_remaining: usize,
    last_push: Instant,
}

impl PeerJitterStream {
    fn new() -> Self {
        Self {
            queue: VecDeque::with_capacity(MAX_PLAYBACK_SAMPLES_PER_PEER),
            primed: false,
            prime_target: PLAYBACK_PRIME_SAMPLES,
            fade_in_remaining: 0,
            last_sample: 0.0,
            fade_out_start: 0.0,
            fade_out_remaining: 0,
            last_push: Instant::now(),
        }
    }

    fn push(&mut self, samples: &[i16]) {
        self.last_push = Instant::now();
        let accepted = samples.len().min(MAX_PLAYBACK_SAMPLES_PER_PEER);
        let samples = &samples[samples.len() - accepted..];
        if self.queue.len() + accepted > MAX_PLAYBACK_SAMPLES_PER_PEER {
            let keep = PLAYBACK_TARGET_TRIM_SAMPLES.saturating_sub(accepted);
            let drain = self.queue.len().saturating_sub(keep);
            if drain > 0 {
                self.queue.drain(..drain);
                if self.primed {
                    self.fade_in_remaining = PLAYBACK_FADE_SAMPLES;
                }
            }
        }
        self.queue.extend(samples.iter().copied());
    }

    fn mix_into(&mut self, output: &mut [f32], muted: bool, gain: f32) {
        if !self.primed {
            if self.queue.len() >= self.prime_target {
                self.primed = true;
                self.fade_in_remaining = PLAYBACK_FADE_SAMPLES;
                self.fade_out_remaining = 0;
            } else {
                self.apply_fade_out(output, muted);
                return;
            }
        }
        let gain = gain.clamp(0.0, 2.0);
        for (index, slot) in output.iter_mut().enumerate() {
            if let Some(sample) = self.queue.pop_front() {
                let mut value = (f32::from(sample) / 32_768.0) * gain;
                if self.fade_in_remaining > 0 {
                    let step = PLAYBACK_FADE_SAMPLES - self.fade_in_remaining;
                    value *= step as f32 / PLAYBACK_FADE_SAMPLES as f32;
                    self.fade_in_remaining -= 1;
                }
                self.last_sample = value;
                if !muted {
                    *slot += value;
                }
            } else {
                // Underrun: faz rampa suave até zero em vez de cortar seco
                // (evita estalo/craquelado) e exige novo pré-buffer de 40 ms.
                self.primed = false;
                self.prime_target = PLAYBACK_REPRIME_SAMPLES;
                self.fade_out_start = self.last_sample;
                self.fade_out_remaining = PLAYBACK_FADE_SAMPLES;
                self.last_sample = 0.0;
                self.apply_fade_out(&mut output[index..], muted);
                break;
            }
        }
    }

    fn apply_fade_out(&mut self, output: &mut [f32], muted: bool) {
        for slot in output {
            if self.fade_out_remaining == 0 {
                break;
            }
            let ratio = self.fade_out_remaining as f32 / PLAYBACK_FADE_SAMPLES as f32;
            let value = self.fade_out_start * ratio;
            self.fade_out_remaining -= 1;
            if !muted {
                *slot += value;
            }
        }
    }
}

/// Buffer de reprodução da voz e áudio de live recebidos: uma trilha com
/// jitter buffer por `(peer, tipo)` (`main` e `live-voice` separados), com
/// controle de volume individual por usuário e volume separado para a live.
struct Playback {
    peers: BTreeMap<String, PeerJitterStream>,
    peer_volumes: BTreeMap<String, f32>,
    live_volume: f32,
    screen_peer: Option<String>,
    sharing_peers: BTreeSet<String>,
}

impl Default for Playback {
    fn default() -> Self {
        Self {
            peers: BTreeMap::new(),
            peer_volumes: BTreeMap::new(),
            live_volume: 1.0,
            screen_peer: None,
            sharing_peers: BTreeSet::new(),
        }
    }
}

impl Playback {
    fn peer_volume(&self, peer_id: &str) -> f32 {
        self.peer_volumes.get(peer_id).copied().unwrap_or(1.0)
    }

    fn set_peer_volume(&mut self, peer_id: &str, gain: f32) {
        if peer_id.is_empty() || peer_id.len() > 512 {
            return;
        }
        let gain = gain.clamp(0.0, 2.0);
        if (gain - 1.0).abs() < 0.005 {
            self.peer_volumes.remove(peer_id);
        } else {
            self.peer_volumes.insert(peer_id.to_string(), gain);
        }
    }

    fn live_volume(&self) -> f32 {
        self.live_volume
    }

    fn set_live_volume(&mut self, gain: f32) {
        self.live_volume = gain.clamp(0.0, 2.0);
    }

    fn set_screen_peer(&mut self, peer_id: Option<String>) {
        self.screen_peer = peer_id;
    }

    fn set_sharing_peers(&mut self, peers: BTreeSet<String>) {
        self.sharing_peers = peers;
    }

    fn push(&mut self, stream_key: &str, samples: &[i16]) {
        if stream_key.is_empty() || stream_key.len() > 512 || samples.is_empty() {
            return;
        }
        if !self.peers.contains_key(stream_key) && self.peers.len() >= MAX_PLAYBACK_PEERS {
            return;
        }
        self.peers
            .entry(stream_key.to_string())
            .or_insert_with(PeerJitterStream::new)
            .push(samples);
    }

    fn mix_into(&mut self, output: &mut [f32], muted: bool) {
        let live_voice_bases: BTreeSet<String> = self
            .peers
            .keys()
            .filter_map(|key| key.strip_suffix("::live-voice").map(str::to_string))
            .collect();
        let peer_volumes = self.peer_volumes.clone();
        let live_volume = self.live_volume;
        let screen_peer = self.screen_peer.clone();
        let sharing_peers = self.sharing_peers.clone();
        for (stream_key, stream) in &mut self.peers {
            let gain = if let Some(base) = stream_key.strip_suffix("::live-voice") {
                peer_volumes.get(base).copied().unwrap_or(1.0)
            } else if screen_peer.as_deref() == Some(stream_key.as_str()) {
                live_volume
            } else if sharing_peers.contains(stream_key) {
                // Live ativa ainda não assistida: mantém o som da live mudo
                // sem afetar a voz do apresentador em `::live-voice`.
                0.0
            } else if live_voice_bases.contains(stream_key) {
                live_volume
            } else {
                peer_volumes.get(stream_key).copied().unwrap_or(1.0)
            };
            stream.mix_into(output, muted, gain);
        }
        if !muted {
            for slot in output {
                *slot = slot.clamp(-1.0, 1.0);
            }
        }
        let now = Instant::now();
        self.peers.retain(|_, stream| {
            !stream.queue.is_empty()
                || stream.fade_out_remaining > 0
                || now.saturating_duration_since(stream.last_push) < PLAYBACK_IDLE_TIMEOUT
        });
    }

    fn remove_stream(&mut self, peer_id: &str, kind: &str) {
        if kind == "main" {
            self.peers.remove(peer_id);
            if self.screen_peer.as_deref() == Some(peer_id) {
                self.screen_peer = None;
            }
        } else {
            self.peers.remove(&format!("{peer_id}::{kind}"));
        }
    }

    fn clear(&mut self) {
        self.peers.clear();
        self.screen_peer = None;
        self.sharing_peers.clear();
    }
}

fn is_peer_sharing(state: &State, peer_id: &str) -> bool {
    state
        .roster
        .iter()
        .any(|player| player.id == peer_id && player.is_screen_sharing)
}

fn clear_screen(state: &mut State) {
    state.screen_peer = None;
    state.screen_codec = None;
    state.screen_rate = None;
    state.screen_rate_sample = None;
    state.screen_dropped = 0;
    state.screen_needs_keyframe = false;
    state.pending_frames.clear();
}

fn sync_screen_peer(state: &mut State, playback: &mut Playback) {
    let sharing_peers: BTreeSet<String> = state
        .roster
        .iter()
        .filter(|player| player.is_screen_sharing)
        .map(|player| player.id.clone())
        .collect();
    playback.set_sharing_peers(sharing_peers);

    let keep_watched = state
        .watched_screen_peer
        .as_deref()
        .is_some_and(|peer_id| is_peer_sharing(state, peer_id));
    if !keep_watched {
        state.watched_screen_peer = None;
    }
    let next_screen = state.watched_screen_peer.clone();
    if state.screen_peer != next_screen {
        clear_screen(state);
        state.screen_peer = next_screen;
    }
    playback.set_screen_peer(state.screen_peer.clone());
}

fn apply_event(state: &mut State, playback: &mut Playback, event: GuestEvent) {
    match event {
        GuestEvent::HostVerified {
            fingerprint,
            sas_code,
        } => {
            state.host_fingerprint = Some(fingerprint);
            state.sas_code = Some(sas_code);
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
                    place: if player.position.house_id.is_some() {
                        Some("em uma casa")
                    } else if player.position.zone_id.is_some() {
                        Some("numa zona")
                    } else {
                        None
                    },
                    zone_id: player.position.zone_id.map(|id| capped(&id, 512)),
                    house_id: player.position.house_id.map(|id| capped(&id, 512)),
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
            let (id, sender_id, content) = (text("id"), text("senderId"), text("content"));
            let mut attachment = None;
            if let Some(att_val) = message.get("attachment")
                && let Ok(att) = serde_json::from_value::<CompatChatAttachment>(att_val.clone())
                && let Ok((decoded_mime, bytes)) =
                    decode_data_url(&att.data_url, COMPAT_MAX_INLINE_ATTACHMENT_BYTES)
            {
                let mime_type = if att.mime_type.is_empty() {
                    decoded_mime
                } else {
                    capped(&att.mime_type, 128)
                };
                attachment = Some(AttachmentEntry {
                    id: capped(&att.id, 64),
                    name: capped(&att.name, 255),
                    size: att.size.max(bytes.len() as u64),
                    mime_type,
                    inline_bytes: Some(Arc::new(bytes)),
                    local_path: None,
                    sender_peer_id: capped(sender_id, 512),
                    is_offer: false,
                });
            } else if let Some(offer_val) = message.get("fileOffer")
                && let Ok(offer) = serde_json::from_value::<CompatChatFileOffer>(offer_val.clone())
                && offer.size > 0
                && offer.size <= COMPAT_MAX_CHAT_FILE_BYTES
            {
                attachment = Some(AttachmentEntry {
                    id: capped(&offer.id, 64),
                    name: capped(&offer.name, 255),
                    size: offer.size,
                    mime_type: if offer.mime_type.is_empty() {
                        "application/octet-stream".to_string()
                    } else {
                        capped(&offer.mime_type, 128)
                    },
                    inline_bytes: None,
                    local_path: None,
                    sender_peer_id: capped(sender_id, 512),
                    is_offer: true,
                });
            }
            if id.is_empty() || sender_id.is_empty() || (content.is_empty() && attachment.is_none())
            {
                return;
            }
            let raw_channel = text("channelId");
            let zone_id = text("zoneId");
            let channel_id = if raw_channel == "current-zone" && !zone_id.is_empty() {
                format!("zone:{}", capped(zone_id, 500))
            } else {
                capped(raw_channel, 512)
            };
            let mine = state.peer_id.as_deref() == Some(sender_id);
            state.push_message(MessageEntry {
                id: capped(id, 512),
                sender_name: capped(text("senderName"), 64),
                channel_id,
                content: capped(content, 4000),
                attachment,
                mine,
            });
        }
        GuestEvent::MediaConnected {
            peer_id,
            kind,
            e2ee_media,
            ..
        } => {
            let entry = (capped(&peer_id, 512), capped(&kind, 32), e2ee_media);
            if let Some(existing) = state
                .media_peers
                .iter_mut()
                .find(|existing| existing.0 == entry.0 && existing.1 == entry.1)
            {
                *existing = entry;
            } else if state.media_peers.len() < MAX_MEDIA_PEERS {
                state.media_peers.push(entry);
            }
            sync_screen_peer(state, playback);
        }
        GuestEvent::MediaStats(stats) => {
            if stats.kind == "audio" {
                state.voice_levels.insert(
                    capped(&stats.peer_id, 512),
                    (stats.audio_rms, Instant::now()),
                );
            } else if stats.kind == "video"
                && state.screen_peer.as_deref() == Some(stats.peer_id.as_str())
            {
                let now = Instant::now();
                if let Some((at, frames, bytes)) = state.screen_rate_sample {
                    let elapsed = now.duration_since(at).as_secs_f64();
                    if elapsed > 0.0 && stats.frames >= frames && stats.bytes >= bytes {
                        state.screen_rate = Some((
                            ((stats.frames - frames) as f64 / elapsed).round() as u32,
                            ((stats.bytes - bytes) as f64 * 8.0 / elapsed / 1000.0).round() as u32,
                        ));
                    }
                }
                state.screen_rate_sample = Some((now, stats.frames, stats.bytes));
            }
        }
        GuestEvent::MediaVideoFrame {
            peer_id,
            codec,
            keyframe,
            data,
        } => {
            let capped_peer = capped(&peer_id, 512);
            // Só aceita frames da live que o usuário clicou para assistir
            // (e enquanto o par ainda declara `isScreenSharing: true`).
            if state.watched_screen_peer.as_deref() != Some(capped_peer.as_str())
                || !is_peer_sharing(state, &capped_peer)
            {
                return;
            }
            if state.screen_peer.as_deref() != Some(capped_peer.as_str()) {
                state.screen_peer = Some(capped_peer.clone());
                playback.set_screen_peer(Some(capped_peer));
            }
            state.screen_codec = Some(capped(&codec, 64));
            if state.screen_needs_keyframe {
                if !keyframe {
                    return;
                }
                state.screen_needs_keyframe = false;
            }
            if state.pending_frames.len() >= MAX_PENDING_FRAMES {
                // Tempo real: descarta até o próximo keyframe (ou tudo,
                // se não houver) em vez de acumular atraso nem entregar
                // P-frames órfãos sem pedir IDR ao remetente.
                let mut kept_keyframe = false;
                while let Some(front) = state.pending_frames.front() {
                    if front.keyframe && state.pending_frames.len() <= MAX_PENDING_FRAMES / 2 {
                        kept_keyframe = true;
                        break;
                    }
                    state.pending_frames.pop_front();
                    state.screen_dropped += 1;
                }
                if !kept_keyframe && !keyframe {
                    state.screen_needs_keyframe = true;
                    return;
                }
            }
            state.pending_frames.push_back(PendingFrame {
                codec: capped(&codec, 64),
                keyframe,
                data,
            });
        }
        GuestEvent::MediaVoicePcm { peer_id, samples } => {
            if !samples.is_empty() {
                state.voice_levels.insert(
                    capped(base_peer_id(&peer_id), 512),
                    (pcm_rms(&samples), Instant::now()),
                );
            }
            playback.push(&peer_id, &samples);
        }
        GuestEvent::MediaClosed { peer_id, kind, .. } => {
            state
                .media_peers
                .retain(|peer| !(peer.0 == peer_id && peer.1 == kind));
            if kind == "main" {
                if state.watched_screen_peer.as_deref() == Some(peer_id.as_str()) {
                    state.watched_screen_peer = None;
                }
                if state.screen_peer.as_deref() == Some(peer_id.as_str()) {
                    clear_screen(state);
                }
            }
            if !state.media_peers.iter().any(|peer| peer.0 == peer_id) {
                state.voice_levels.remove(&peer_id);
            }
            playback.remove_stream(&peer_id, &kind);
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
            state.pending_dms.push_back(IncomingDirectMessage {
                peer_id: capped(&peer_id, 512),
                game_id: game_id.as_deref().map(|id| capped(id, 64)),
                message,
            });
        }
        GuestEvent::DirectReceipt {
            peer_id: _,
            game_id,
            receipt,
        } => {
            if state.pending_receipts.len() >= 256 {
                state.pending_receipts.pop_front();
            }
            state.pending_receipts.push_back(IncomingDirectReceipt {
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
                sender_name: "Sistema".to_string(),
                channel_id,
                content,
                attachment: None,
                mine: false,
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

/// Overrides só para teste local (flags `--fixture-lira-*`, exigem
/// `--fixture-audio --mute-audio`): signaling/TURN em loopback. Em
/// produção ficam vazios e valem code.run + TURN do signaling.
#[derive(Clone, Default)]
pub struct Overrides {
    pub signaling_url: Option<String>,
    pub ice_servers: Option<Vec<IceServer>>,
    pub ice_relay_only: bool,
}

pub struct Session {
    profile_dir: PathBuf,
    state: Arc<Mutex<State>>,
    playback: Arc<Mutex<Playback>>,
    handle: Arc<Mutex<Option<GuestHandle>>>,
    repaint: Arc<Mutex<Option<eframe::egui::Context>>>,
    voice: VoicePcmSource,
    generation: Arc<AtomicU64>,
    overrides: Overrides,
}

impl Session {
    pub fn new(profile_dir: PathBuf, overrides: Overrides) -> Self {
        Self {
            profile_dir,
            state: Arc::new(Mutex::new(State::default())),
            playback: Arc::new(Mutex::new(Playback::default())),
            handle: Arc::new(Mutex::new(None)),
            repaint: Arc::new(Mutex::new(None)),
            voice: VoicePcmSource::new(),
            generation: Arc::new(AtomicU64::new(0)),
            overrides,
        }
    }

    pub fn set_repaint_context(&self, ctx: eframe::egui::Context) {
        let mut guard = lock(&self.repaint);
        if guard.is_none() {
            *guard = Some(ctx);
        }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    pub fn active(&self) -> bool {
        let state = lock(&self.state);
        state.active || state.connecting
    }

    /// Fonte PCM para a captura do microfone empurrar amostras
    /// (48 kHz mono i16); o estado liga/desliga é o da sessão.
    pub fn voice_source(&self) -> VoicePcmSource {
        self.voice.clone()
    }

    /// Mixer para a saída de áudio existente (`audio::play_mixed`):
    /// soma a voz recebida da sala do Lira no buffer de saída.
    pub fn mixer(
        &self,
        output_muted: Arc<std::sync::atomic::AtomicBool>,
    ) -> impl Fn(&mut [f32]) + Send + 'static {
        let playback = Arc::clone(&self.playback);
        move |frames| {
            let muted = output_muted.load(Ordering::Relaxed);
            lock(&playback).mix_into(frames, muted);
        }
    }

    /// Valida o convite e inicia a conexão em task. Convite inválido é
    /// erro (pt-BR) e não derruba uma sessão já ativa.
    pub fn join(&self, runtime: &Handle, invite: &str, name: &str) -> Result<(), String> {
        if invite.trim().len() > MAX_INVITE_LEN {
            return Err("Convite do Lira grande demais.".into());
        }
        let parsed = parse_invite(invite, now_ms()).map_err(compat_error_pt)?;
        self.join_parsed(runtime, parsed, name)
    }

    /// Entra com convite já parseado (ex.: sala do Hub ou convite
    /// recebido de um amigo via room-entry).
    pub fn join_parsed(
        &self,
        runtime: &Handle,
        parsed: ParsedInvite,
        name: &str,
    ) -> Result<(), String> {
        let identity = load_or_create_identity(&self.profile_dir)?;
        let name = capped(name.trim(), 64);
        let name = if name.is_empty() {
            "Visitante".to_string()
        } else {
            name
        };
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(handle) = lock(&self.handle).take() {
            handle.close_now();
        }
        lock(&self.playback).clear();
        *lock(&self.state) = State {
            active: true,
            connecting: true,
            room: Some(parsed.room.clone()),
            host_peer_id: Some(parsed.host_peer_id.clone()),
            host_fingerprint: parsed.host_key_fp.clone(),
            name: name.clone(),
            ..State::default()
        };
        let config = GuestConfig {
            invite: parsed,
            name,
            game_id: game_id(&self.profile_dir, &identity),
            identity,
            signaling_url: self.overrides.signaling_url.clone(),
            ice_servers: self.overrides.ice_servers.clone(),
            ice_relay_only: self.overrides.ice_relay_only,
            media: MediaConfig {
                enabled: true,
                voice_tone_hz: None,
                voice_pcm: Some(self.voice.clone()),
                screen_test: false,
                emit_video_frames: true,
                emit_voice_pcm: true,
            },
        };
        let state = Arc::clone(&self.state);
        let playback = Arc::clone(&self.playback);
        let handle_slot = Arc::clone(&self.handle);
        let repaint = Arc::clone(&self.repaint);
        let voice = self.voice.clone();
        let generation_counter = Arc::clone(&self.generation);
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
                        let stale = lock(&handle_slot).take();
                        if let Some(handle) = stale {
                            handle.close().await;
                        }
                        return;
                    }
                    let mut last_voice_level_ui: BTreeMap<String, Instant> = BTreeMap::new();
                    while let Some(event) = events.recv().await {
                        if !current(generation) {
                            break;
                        }
                        // Caminho rápido de áudio: empurra no jitter buffer sem
                        // esperar a trava da UI (`state`), evitando engasgos/estalos
                        // enquanto um frame de vídeo ou a interface redesenha.
                        if let GuestEvent::MediaVoicePcm { peer_id, samples } = event {
                            lock(&playback).push(&peer_id, &samples);
                            if !samples.is_empty() {
                                let key = capped(base_peer_id(&peer_id), 512);
                                let now = Instant::now();
                                let due = last_voice_level_ui.get(&key).is_none_or(|at| {
                                    now.saturating_duration_since(*at)
                                        >= VOICE_LEVEL_UPDATE_INTERVAL
                                });
                                if due && let Ok(mut guard) = state.try_lock() {
                                    guard
                                        .voice_levels
                                        .insert(key.clone(), (pcm_rms(&samples), now));
                                    last_voice_level_ui.insert(key, now);
                                }
                            }
                            continue;
                        }
                        let closed = matches!(event, GuestEvent::Closed(_));
                        let video_peer = match &event {
                            GuestEvent::MediaVideoFrame { peer_id, .. } => Some(peer_id.clone()),
                            _ => None,
                        };
                        let (needs_pli, wake_ui) = {
                            let mut guard = lock(&state);
                            let was_waiting = guard.screen_needs_keyframe;
                            let was_empty = guard.pending_frames.is_empty();
                            apply_event(&mut guard, &mut lock(&playback), event);
                            (
                                !was_waiting && guard.screen_needs_keyframe,
                                was_empty && !guard.pending_frames.is_empty(),
                            )
                        };
                        if let Some(peer_id) = video_peer {
                            if needs_pli {
                                let _ = handle.request_video_keyframe(peer_id);
                            }
                            if (wake_ui || needs_pli)
                                && let Some(ctx) = lock(&repaint).as_ref()
                            {
                                ctx.request_repaint();
                            }
                        }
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
        Ok(())
    }

    /// Sai da sala (idempotente). Se a conexão ainda estava abrindo,
    /// ela é fechada quando terminar de abrir (geração invalidada).
    pub fn leave(&self, runtime: &Handle) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        let handle = lock(&self.handle).take();
        self.voice.set_microphone(false);
        lock(&self.playback).clear();
        *lock(&self.state) = State::default();
        if let Some(handle) = handle {
            runtime.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(2), handle.close()).await;
            });
        }
    }

    /// Envia chat de grupo cifrado. Eco local imediato (o envelope não
    /// volta para o autor); falha aparece em `error` do estado.
    pub fn send(&self, runtime: &Handle, text: &str, channel: &str) -> Result<(), String> {
        let text = wire::chat_text(text).map_err(str::to_owned)?;
        let handle = match lock(&self.handle).clone() {
            Some(handle) => handle,
            None if lock(&self.state).connecting => {
                return Err("Aguarde a conexão com a sala do Lira.".into());
            }
            None => return Err("Entre numa sala do Lira primeiro.".into()),
        };
        let channel = if channel.trim().is_empty() {
            lock(&self.state).default_channel()
        } else {
            capped(channel.trim(), 512)
        };
        {
            let mut state = lock(&self.state);
            if !state.active {
                return Err("Entre numa sala do Lira primeiro.".into());
            }
            let message = MessageEntry {
                id: random_uuid_v4()
                    .map_err(|_| "Não foi possível criar a mensagem.".to_string())?,
                sender_name: state.name.clone(),
                channel_id: channel.clone(),
                content: text.clone(),
                attachment: None,
                mine: true,
            };
            state.push_message(message);
        }
        let generation = self.generation.load(Ordering::Relaxed);
        let state = Arc::clone(&self.state);
        let generation_counter = Arc::clone(&self.generation);
        runtime.spawn(async move {
            if let Err(error) = handle.send_group_chat(&channel, &text).await
                && generation_counter.load(Ordering::Relaxed) == generation
            {
                lock(&state).error = Some(format!("Não foi possível enviar a mensagem: {error}"));
            }
        });
        Ok(())
    }

    /// Envia qualquer tipo de arquivo na sala/canal atual do Lira:
    /// até 15 MiB vai inline cifrado (`encryptedAttachment`), acima até 1 GiB
    /// vai como `fileOffer` servido sob demanda por P2P (`fileTransfer`).
    pub fn send_file(
        &self,
        runtime: &Handle,
        path: PathBuf,
        caption: &str,
        channel: &str,
    ) -> Result<(), String> {
        let meta = std::fs::metadata(&path)
            .map_err(|error| format!("Não foi possível abrir o arquivo: {error}"))?;
        if !meta.is_file() {
            return Err("Escolha um arquivo válido para enviar.".into());
        }
        let size = meta.len();
        if size == 0 {
            return Err("O arquivo selecionado está vazio.".into());
        }
        if size > COMPAT_MAX_CHAT_FILE_BYTES {
            return Err("O arquivo excede o limite de 1 GB.".into());
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| capped(n, 255))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "arquivo".to_string());
        let mime_type = guess_mime_type(&name).to_string();
        let caption = caption.trim();
        let caption_text = if caption.is_empty() {
            String::new()
        } else {
            wire::chat_text(caption).map_err(str::to_owned)?
        };
        let handle = match lock(&self.handle).clone() {
            Some(handle) => handle,
            None if lock(&self.state).connecting => {
                return Err("Aguarde a conexão com a sala do Lira.".into());
            }
            None => return Err("Entre numa sala do Lira primeiro.".into()),
        };
        let channel = if channel.trim().is_empty() {
            lock(&self.state).default_channel()
        } else {
            capped(channel.trim(), 512)
        };
        let file_id = create_chat_file_id()
            .map_err(|_| "Não foi possível gerar o identificador do arquivo.".to_string())?;
        let message_id = random_uuid_v4()
            .map_err(|_| "Não foi possível criar a mensagem do arquivo.".to_string())?;
        let inline_bytes = if size <= COMPAT_MAX_INLINE_ATTACHMENT_BYTES as u64
            && is_previewable_image_mime(&mime_type)
        {
            std::fs::read(&path).ok().map(Arc::new)
        } else {
            None
        };
        {
            let mut state = lock(&self.state);
            if !state.active {
                return Err("Entre numa sala do Lira primeiro.".into());
            }
            let sender_id = state.peer_id.clone().unwrap_or_default();
            let sender_name = state.name.clone();
            state.file_status = Some(format!("Enviando {name}…"));
            state.push_message(MessageEntry {
                id: message_id.clone(),
                sender_name,
                channel_id: channel.clone(),
                content: caption_text.clone(),
                attachment: Some(AttachmentEntry {
                    id: file_id.clone(),
                    name: name.clone(),
                    size,
                    mime_type: mime_type.clone(),
                    inline_bytes,
                    local_path: Some(path.clone()),
                    sender_peer_id: sender_id,
                    is_offer: size > COMPAT_MAX_INLINE_ATTACHMENT_BYTES as u64,
                }),
                mine: true,
            });
        }
        let outgoing = OutgoingChatFile {
            file_id,
            name: name.clone(),
            mime_type,
            size,
            path,
            message_id: Some(message_id),
        };
        let generation = self.generation.load(Ordering::Relaxed);
        let state = Arc::clone(&self.state);
        let generation_counter = Arc::clone(&self.generation);
        runtime.spawn(async move {
            let result = handle
                .send_group_chat_file(&channel, &caption_text, outgoing)
                .await;
            if generation_counter.load(Ordering::Relaxed) == generation {
                let mut guard = lock(&state);
                match result {
                    Ok(()) => guard.file_status = Some(format!("Arquivo enviado: {name}")),
                    Err(error) => {
                        guard.file_status = None;
                        guard.error = Some(format!("Não foi possível enviar {name}: {error}"));
                    }
                }
            }
        });
        Ok(())
    }

    /// Salva um anexo recebido (inline em memória, arquivo local ou download P2P de `fileOffer`).
    pub fn save_attachment(
        &self,
        runtime: &Handle,
        attachment: &AttachmentEntry,
        destination: PathBuf,
    ) -> Result<(), String> {
        let name = attachment.name.clone();
        if let Some(bytes) = &attachment.inline_bytes {
            std::fs::write(&destination, bytes.as_slice())
                .map_err(|error| format!("Não foi possível salvar {name}: {error}"))?;
            lock(&self.state).file_status = Some(format!("Arquivo salvo: {name}"));
            return Ok(());
        }
        if let Some(local_path) = &attachment.local_path {
            std::fs::copy(local_path, &destination)
                .map_err(|error| format!("Não foi possível salvar {name}: {error}"))?;
            lock(&self.state).file_status = Some(format!("Arquivo salvo: {name}"));
            return Ok(());
        }
        if !attachment.is_offer {
            return Err(format!("Conteúdo de {name} indisponível."));
        }
        let Some(handle) = lock(&self.handle).clone() else {
            return Err("Entre numa sala do Lira primeiro.".into());
        };
        let offer = CompatChatFileOffer {
            id: attachment.id.clone(),
            name: attachment.name.clone(),
            size: attachment.size,
            mime_type: attachment.mime_type.clone(),
        };
        let sender_peer_id = attachment.sender_peer_id.clone();
        lock(&self.state).file_status = Some(format!("Baixando {name}…"));
        let generation = self.generation.load(Ordering::Relaxed);
        let state = Arc::clone(&self.state);
        let generation_counter = Arc::clone(&self.generation);
        runtime.spawn(async move {
            let result = handle
                .download_chat_file(&sender_peer_id, offer, destination)
                .await;
            if generation_counter.load(Ordering::Relaxed) == generation {
                let mut guard = lock(&state);
                match result {
                    Ok(()) => guard.file_status = Some(format!("Arquivo salvo: {name}")),
                    Err(error) => {
                        guard.file_status = None;
                        guard.error = Some(format!("Não foi possível baixar {name}: {error}"));
                    }
                }
            }
        });
        Ok(())
    }

    pub fn select_voice_area(&self, area: &VoiceArea) {
        self.set_watch_screen(None);
        if let Some(handle) = lock(&self.handle).clone()
            && let Err(error) =
                handle.select_voice_area(area.zone_id.clone(), area.house_id.clone())
        {
            lock(&self.state).error = Some(error.to_string());
        }
    }

    pub fn teleport_to_peer(&self, peer_id: &str) {
        self.set_watch_screen(None);
        if let Some(handle) = lock(&self.handle).clone()
            && let Err(error) = handle.teleport_to_peer(peer_id.to_string())
        {
            lock(&self.state).error = Some(error.to_string());
        }
    }

    /// Inicia (`Some(peer_id)`) ou encerra (`None`) a visualização explícita da live
    /// de um participante na sala, notificando o remetente via `LIVE_VIEW`.
    pub fn set_watch_screen(&self, peer_id: Option<String>) {
        let target = peer_id
            .map(|id| capped(&id, 512))
            .filter(|id| !id.is_empty());
        {
            let mut state = lock(&self.state);
            let mut playback = lock(&self.playback);
            state.watched_screen_peer = target.clone();
            sync_screen_peer(&mut state, &mut playback);
        }
        if let Some(handle) = lock(&self.handle).clone()
            && let Err(error) = handle.set_watch_screen(target)
        {
            lock(&self.state).error = Some(error.to_string());
        }
    }

    /// Solicita um novo keyframe (RTCP PLI) para a live remota de `peer_id`.
    pub fn request_video_keyframe(&self, peer_id: &str) {
        if let Some(handle) = lock(&self.handle).clone() {
            let _ = handle.request_video_keyframe(peer_id.to_string());
        }
    }

    pub fn peer_volume(&self, peer_id: &str) -> u16 {
        (lock(&self.playback).peer_volume(peer_id) * 100.0).round() as u16
    }

    pub fn set_peer_volume(&self, peer_id: &str, percent: u16) {
        let clamped = percent.min(200);
        lock(&self.playback).set_peer_volume(peer_id, f32::from(clamped) / 100.0);
    }

    pub fn live_volume(&self) -> u16 {
        (lock(&self.playback).live_volume() * 100.0).round() as u16
    }

    pub fn set_live_volume(&self, percent: u16) {
        let clamped = percent.min(200);
        lock(&self.playback).set_live_volume(f32::from(clamped) / 100.0);
    }

    pub fn drain_direct_messages(
        &self,
    ) -> (Vec<IncomingDirectMessage>, Vec<IncomingDirectReceipt>) {
        let mut state = lock(&self.state);
        (
            state.pending_dms.drain(..).collect(),
            state.pending_receipts.drain(..).collect(),
        )
    }

    pub fn room_user_ids(&self) -> BTreeMap<String, String> {
        let state = lock(&self.state);
        if !state.active {
            return BTreeMap::new();
        }
        state
            .roster
            .iter()
            .filter_map(|player| {
                player
                    .game_id
                    .as_ref()
                    .map(|game_id| (game_id.clone(), player.id.clone()))
            })
            .collect()
    }

    pub fn send_direct_message(&self, runtime: &Handle, peer_id: &str, message: Value) -> bool {
        let Some(handle) = lock(&self.handle).clone() else {
            return false;
        };
        let peer_id = peer_id.to_string();
        runtime.spawn(async move {
            let _ = handle.send_direct_message(&peer_id, message).await;
        });
        true
    }

    pub fn send_direct_receipt(&self, runtime: &Handle, peer_id: &str, receipt: Value) {
        let Some(handle) = lock(&self.handle).clone() else {
            return;
        };
        let peer_id = peer_id.to_string();
        runtime.spawn(async move {
            let _ = handle.send_direct_receipt(&peer_id, receipt).await;
        });
    }

    /// Liga/desliga o microfone real (a captura é da UI; aqui só o
    /// estado republicado via `PLAYER_UPDATE`).
    pub fn set_microphone(&self, runtime: &Handle, enabled: bool) {
        let Some(handle) = lock(&self.handle).clone() else {
            self.voice.set_microphone(enabled);
            return;
        };
        let state = Arc::clone(&self.state);
        runtime.spawn(async move {
            if let Err(error) = handle.set_microphone(enabled).await {
                lock(&state).error =
                    Some(format!("Não foi possível alternar o microfone: {error}"));
            }
        });
    }

    /// Uma fonte desativada mantém a live sem som. None encerra a live.
    pub fn set_sharing(&self, runtime: &Handle, audio: Option<VoicePcmSource>) {
        lock(&self.state).sharing = audio.is_some();
        if let Some(handle) = lock(&self.handle).clone() {
            runtime.spawn(async move {
                let _ = handle.set_screen_audio(audio).await;
            });
        }
    }

    /// Sink direto de H.264 Annex-B para WebRTC: não passa pelo envelope
    /// AvcPicture de 720p do transporte próprio Clean.
    pub fn screen_sink(
        &self,
    ) -> Option<(
        impl Fn(Vec<u8>, Instant) + Send + Sync + 'static,
        ScreenFeedback,
    )> {
        let handle = lock(&self.handle).clone()?;
        let feedback = handle.screen_feedback();
        let keyframes = feedback.keyframes.clone();
        let state = Mutex::new((None::<Instant>, true));
        Some((
            move |packet: Vec<u8>, captured: Instant| {
                let keyframe = lira_native_prototype::avc::h264_keyframe(&packet);
                let mut state = lock(&state);
                if state.1 && !keyframe {
                    return;
                }
                let encoded = EncodedVideoFrame {
                    codec: VideoCodec::H264,
                    data: packet,
                    keyframe,
                    duration: state.0.map_or(SCREEN_FRAME_INTERVAL, |last| {
                        captured
                            .saturating_duration_since(last)
                            .clamp(SCREEN_FRAME_INTERVAL, Duration::from_secs(2))
                    }),
                };
                if handle.try_send_screen_frame(encoded) {
                    *state = (Some(captured), false);
                } else {
                    // Não envie dependências de um frame descartado. Solicite
                    // um IDR para retomar, evitando corromper o vídeo remoto.
                    state.1 = true;
                    keyframes.fetch_add(1, Ordering::Relaxed);
                }
            },
            feedback,
        ))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        if let Some(handle) = lock(&self.handle).take() {
            handle.close_now();
        }
        self.voice.set_microphone(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_only_unambiguous_lira_invites() {
        assert!(is_lira_invite("LIRA-ALL:abc"));
        assert!(is_lira_invite("LIRA-DIRECT:abc"));
        assert!(is_lira_invite("lira://join?invite=LIRA-ALL%3Aabc"));
        assert!(is_lira_invite(
            "https://exemplo.test/join#invite=LIRA-ALL%3Aabc"
        ));
        assert!(!is_lira_invite("lira://join/v1/abc"));
        assert!(!is_lira_invite("lira://join/v3/abc"));
        assert!(!is_lira_invite("sala-qualquer"));
        assert!(!is_lira_invite(""));
    }

    #[test]
    fn long_invites_are_recognized_beyond_group_name_limit() {
        // Regressão: convite longo colado no nome do grupo caía no limite
        // de 48 caracteres; o roteamento depende de reconhecer o formato.
        let payload = "A".repeat(400);
        assert!(is_lira_invite(&format!("LIRA-ALL:{payload}")));
        assert!(is_lira_invite(&format!(
            "https://p01--lira--tj9yvq5j5cgs.code.run/join#invite=LIRA-ALL%3A{payload}"
        )));
        assert!(is_lira_invite(&format!(
            "lira://join?invite=LIRA-ALL%3A{payload}"
        )));
    }

    #[test]
    fn identity_persists_in_profile_with_private_permissions() {
        let directory = tempfile::tempdir().unwrap();
        let first = load_or_create_identity(directory.path()).unwrap();
        let second = load_or_create_identity(directory.path()).unwrap();
        assert_eq!(first.fingerprint(), second.fingerprint());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(directory.path().join(IDENTITY_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        std::fs::write(directory.path().join(IDENTITY_FILE), b"curto").unwrap();
        let regenerated = load_or_create_identity(directory.path()).unwrap();
        assert_ne!(regenerated.fingerprint(), first.fingerprint());
    }

    #[test]
    fn pending_frames_drop_oldest_and_keep_keyframe() {
        let mut state = State {
            active: true,
            watched_screen_peer: Some("host".into()),
            roster: vec![RosterEntry {
                id: "host".into(),
                name: "Host".into(),
                game_id: None,
                is_host: true,
                is_screen_sharing: true,
                place: None,
                zone_id: None,
                house_id: None,
            }],
            ..State::default()
        };
        let mut playback = Playback::default();
        for index in 0..(MAX_PENDING_FRAMES + 10) {
            apply_event(
                &mut state,
                &mut playback,
                GuestEvent::MediaVideoFrame {
                    peer_id: "host".into(),
                    codec: "video/H264".into(),
                    keyframe: index == MAX_PENDING_FRAMES + 9,
                    data: vec![index as u8],
                },
            );
        }
        assert!(state.pending_frames.len() <= MAX_PENDING_FRAMES);
        assert_eq!(state.screen_peer.as_deref(), Some("host"));
        assert!(
            state
                .pending_frames
                .back()
                .is_some_and(|frame| frame.keyframe)
        );
    }

    #[test]
    fn ignores_dummy_video_without_active_live_and_clears_when_live_ends() {
        let mut state = State {
            active: true,
            ..State::default()
        };
        let mut playback = Playback::default();
        let make_player = |peer_id: &str, name: &str, sharing: bool| PlayerInfo {
            peer_id: peer_id.into(),
            name: name.into(),
            game_id: None,
            identity_key: None,
            e2ee_version: 2,
            is_host: peer_id == "host",
            position: Default::default(),
            is_screen_sharing: sharing,
            live_opt_in: true,
        };

        // Host conecta na chamada `main` sem live (Lira envia trilha dummy de vídeo),
        // enquanto `other` está numa live em outra área (sem mídia conectada).
        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::Roster(vec![
                make_player("host", "Player", false),
                make_player("other", "Outro", true),
            ]),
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
        assert!(state.pending_frames.is_empty());
        assert!(playback.screen_peer.is_none());

        // Host inicia uma live: NÃO abre automaticamente nem enfileira vídeo
        // antes de o usuário clicar em "Assistir à live".
        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::Roster(vec![make_player("host", "Player", true)]),
        );
        assert!(state.screen_peer.is_none());
        assert!(playback.screen_peer.is_none());
        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::MediaVideoFrame {
                peer_id: "host".into(),
                codec: "video/H264".into(),
                keyframe: true,
                data: vec![0, 0, 0, 1, 0x65, 0x88],
            },
        );
        assert!(state.screen_peer.is_none());
        assert!(state.pending_frames.is_empty());

        // Usuário clica para assistir: palco e volume da live ativam e frames passam.
        state.watched_screen_peer = Some("host".into());
        sync_screen_peer(&mut state, &mut playback);
        assert_eq!(state.screen_peer.as_deref(), Some("host"));
        assert_eq!(playback.screen_peer.as_deref(), Some("host"));
        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::MediaVideoFrame {
                peer_id: "host".into(),
                codec: "video/H264".into(),
                keyframe: true,
                data: vec![0, 0, 0, 1, 0x65, 0x88],
            },
        );
        assert_eq!(state.screen_codec.as_deref(), Some("video/H264"));
        assert_eq!(state.pending_frames.len(), 1);

        // Host encerra a live mantendo a chamada de voz aberta (volta à trilha dummy).
        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::Roster(vec![make_player("host", "Player", false)]),
        );
        assert!(state.screen_peer.is_none());
        assert!(state.watched_screen_peer.is_none());
        assert!(state.screen_codec.is_none());
        assert!(state.pending_frames.is_empty());
        assert!(playback.screen_peer.is_none());

        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::MediaVideoFrame {
                peer_id: "host".into(),
                codec: "video/H264".into(),
                keyframe: true,
                data: vec![0, 0, 0, 1, 0x65, 0x00],
            },
        );
        assert!(state.screen_peer.is_none());
        assert!(state.pending_frames.is_empty());
    }

    #[test]
    fn playback_separates_main_and_live_voice_and_fades_underrun() {
        let mut playback = Playback::default();
        // Empurra 60 ms em `peer` (main) e 60 ms em `peer::live-voice` em paralelo.
        let main_pcm = vec![8_192_i16; PLAYBACK_PRIME_SAMPLES];
        let live_pcm = vec![8_192_i16; PLAYBACK_PRIME_SAMPLES];
        playback.push("peer-a", &main_pcm);
        playback.push("peer-a::live-voice", &live_pcm);

        // Após a rampa de fade-in (96 amostras), ambas as trilhas somam ~0.5
        // em vez de intercalar sequencialmente na mesma fila.
        let mut out = vec![0.0_f32; 480];
        playback.mix_into(&mut out, false);
        assert!(out[0].abs() < 0.01, "deve iniciar com rampa suave");
        assert!(
            (out[200] - 0.5).abs() < 0.02,
            "main + live-voice devem mixar em paralelo (esperado ~0.5, veio {})",
            out[200]
        );

        // Drena o restante até causar underrun e confirma rampa suave (sem queda brusca).
        let mut tail = vec![0.0_f32; PLAYBACK_PRIME_SAMPLES];
        playback.mix_into(&mut tail, false);
        let underrun_idx = PLAYBACK_PRIME_SAMPLES - 480;
        assert!(
            tail[underrun_idx] > 0.4,
            "início do fade-out deve partir do nível anterior"
        );
        assert!(
            tail[underrun_idx + PLAYBACK_FADE_SAMPLES / 2] > 0.1
                && tail[underrun_idx + PLAYBACK_FADE_SAMPLES / 2] < 0.4,
            "meio do fade-out deve decair suavemente"
        );
        assert_eq!(tail[underrun_idx + PLAYBACK_FADE_SAMPLES + 1], 0.0);

        // Remover apenas live-voice mantém main intacta.
        playback.push("peer-a", &main_pcm);
        playback.push("peer-a::live-voice", &live_pcm);
        playback.remove_stream("peer-a", "live-voice");
        assert!(playback.peers.contains_key("peer-a"));
        assert!(!playback.peers.contains_key("peer-a::live-voice"));
    }

    #[test]
    fn playback_applies_independent_user_voice_and_live_volumes() {
        let mut playback = Playback::default();
        let pcm = vec![8_192_i16; PLAYBACK_PRIME_SAMPLES]; // 0.25 amplitude
        playback.set_screen_peer(Some("sharer".into()));
        playback.set_live_volume(0.2); // 20% live -> 0.05
        playback.set_peer_volume("sharer", 1.6); // 160% voice -> 0.40
        playback.push("sharer", &pcm); // live audio (main while screen sharing)
        playback.push("sharer::live-voice", &pcm); // sharer's mic

        let mut out = vec![0.0_f32; 480];
        playback.mix_into(&mut out, false);
        assert!(
            (out[200] - 0.45).abs() < 0.02,
            "live (0.05) + voz (0.40) devem somar ~0.45, veio {}",
            out[200]
        );

        // Silenciar a live mantém apenas a voz do apresentador.
        playback.set_live_volume(0.0);
        let mut out2 = vec![0.0_f32; 480];
        playback.mix_into(&mut out2, false);
        assert!(
            (out2[200] - 0.40).abs() < 0.02,
            "com live silenciada deve tocar só a voz (~0.40), veio {}",
            out2[200]
        );
    }

    #[test]
    fn playback_mutes_unwatched_live_audio_but_keeps_sharer_voice() {
        let mut playback = Playback::default();
        let pcm = vec![8_192_i16; PLAYBACK_PRIME_SAMPLES]; // 0.25 amplitude
        playback.set_sharing_peers(BTreeSet::from(["sharer".to_string()]));
        playback.set_screen_peer(None);
        playback.set_live_volume(1.0);
        playback.set_peer_volume("sharer", 1.0);
        playback.push("sharer", &pcm); // som da live (não assistida)
        playback.push("sharer::live-voice", &pcm); // microfone do apresentador

        let mut out = vec![0.0_f32; 480];
        playback.mix_into(&mut out, false);
        assert!(
            (out[200] - 0.25).abs() < 0.02,
            "live não assistida deve ficar muda enquanto a voz segue em ~0.25, veio {}",
            out[200]
        );

        // Ao clicar para assistir, o som da live volta a mixar junto com a voz.
        playback.set_screen_peer(Some("sharer".into()));
        let mut out2 = vec![0.0_f32; 480];
        playback.mix_into(&mut out2, false);
        assert!(
            (out2[200] - 0.50).abs() < 0.02,
            "ao assistir à live, live + voz devem somar ~0.50, veio {}",
            out2[200]
        );
    }

    #[test]
    fn zone_chat_and_attachments_parse_and_route_by_room() {
        let mut state = State {
            active: true,
            peer_id: Some("guest-1".into()),
            ..State::default()
        };
        let mut playback = Playback::default();

        // Mensagem da sala atual (`current-zone` + `zoneId`) com anexo inline sem texto.
        let raw_pdf = b"%PDF-1.4 teste";
        let data_url = format!(
            "data:application/pdf;base64,{}",
            lira_clean::lira_compat::standard_b64_encode(raw_pdf)
        );
        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::Chat(serde_json::json!({
                "id": "m-att-1",
                "senderId": "host-1",
                "senderName": "Player",
                "channelId": "current-zone",
                "zoneId": "house-zone-igreja",
                "content": "",
                "timestamp": 1_700_000_000_000_i64,
                "attachment": {
                    "id": "att-1",
                    "name": "prova.pdf",
                    "size": raw_pdf.len(),
                    "type": "application/pdf",
                    "dataUrl": data_url,
                }
            })),
        );
        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].channel_id, "zone:house-zone-igreja");
        let att = state.messages[0].attachment.as_ref().unwrap();
        assert_eq!(att.name, "prova.pdf");
        assert!(!att.is_offer);
        assert_eq!(att.inline_bytes.as_deref().unwrap().as_slice(), raw_pdf);

        // Oferta de arquivo grande (`fileOffer`) sem texto.
        apply_event(
            &mut state,
            &mut playback,
            GuestEvent::Chat(serde_json::json!({
                "id": "m-offer-1",
                "senderId": "host-1",
                "senderName": "Player",
                "channelId": "general",
                "content": "",
                "timestamp": 1_700_000_001_000_i64,
                "fileOffer": {
                    "id": "offer-1",
                    "name": "video.mp4",
                    "size": 25_000_000,
                    "type": "video/mp4",
                }
            })),
        );
        assert_eq!(state.messages.len(), 2);
        assert_eq!(state.messages[1].channel_id, "general");
        let offer = state.messages[1].attachment.as_ref().unwrap();
        assert_eq!(offer.name, "video.mp4");
        assert!(offer.is_offer);
        assert_eq!(offer.size, 25_000_000);
        assert_eq!(offer.sender_peer_id, "host-1");
    }
}
