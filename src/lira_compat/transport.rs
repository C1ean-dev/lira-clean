//! Transporte convidado 100% Rust para conversar com o Lira normal.
//!
//! Fluxo: PeerServer (WSS, code.run) -> oferta WebRTC com data channel
//! reliable e serialização `binary` (BinaryPack + chunks) do PeerJS ->
//! handshake E2EE com binding DTLS conferindo o `hostKeyFp` do convite ->
//! `PLAYER_JOIN` mínimo -> `MAP_SYNC`/roster/canais -> chat de grupo cifrado
//! (Sender Keys escopo `room`), com handshake pairwise via relay do host para
//! cada participante.
//!
//! Armadilhas do PeerJS (verificadas no bundle 1.5.5):
//! - o default do Lira é BinaryPack (`serialization: "binary"`), que suporta
//!   chunking (`{ __peerData, n, total, data }`) acima de 16300 bytes — isso
//!   permite receber `MAP_SYNC` completo com todas as zonas e casas;
//! - o modo `json` recusa mensagens >= 16300 bytes (sem chunking) e fica
//!   apenas no transporte de amigos (`friends_transport`);
//! - mensagens pesadas sem uso no cliente leve (`CUSTOM_ASSETS_SYNC`,
//!   `floors`/`walls` do `MAP_SYNC`) são puladas no decoder BinaryPack.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures::io::{AsyncRead, AsyncWrite};
use serde_json::Value;
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio_util::compat::TokioAsyncReadCompatExt;
use webrtc::api::interceptor_registry::configure_rtcp_reports;
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::{APIBuilder, setting_engine::SettingEngine};
use webrtc::data_channel::{RTCDataChannel, data_channel_init::RTCDataChannelInit};
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::nack::generator::Generator as NackGenerator;
use webrtc::interceptor::nack::responder::Responder as NackResponder;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::policy::bundle_policy::RTCBundlePolicy;
use webrtc::peer_connection::policy::ice_transport_policy::RTCIceTransportPolicy;
use webrtc::peer_connection::policy::rtcp_mux_policy::RTCRtcpMuxPolicy;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::rtcp::payload_feedbacks::receiver_estimated_maximum_bitrate::ReceiverEstimatedMaximumBitrate;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

use super::binarypack::{self, ChunkAssembler, IncomingFrame};
use super::media::{
    AnnexBAccessUnits, RtpReorderBuffer, VideoFrameAssembler, VoiceDecoder, VoiceEncoder,
    call_eligible, drop_incoming_for_glare, embedded_signal, lira_media_sdp, media_answer_signal,
    media_candidate_signal, media_offer_signal_with_options, parse_embedded_signal, pcm_energy,
};
use super::sframe::{
    CallDtlsSignalPayload, SFrameContext, SFrameMediaKind, normalize_h264_prefix_start_codes,
    sign_call_dtls_signal, verify_call_dtls_signal,
};
use super::{
    CHAT_FILE_CHUNK_BYTES, ChatFileOffer, CompatError, EncryptedAttachmentDescriptor,
    GroupEnvelope, HandshakePayload, IceServer, Identity, MAX_CHAT_FILE_BYTES,
    MAX_INLINE_ATTACHMENT_BYTES, PairwiseRatchets, ParsedInvite, PeerSignal, SIGNALING_HOST,
    SenderKeyDistribution, SenderKeys, SessionManager, TURN_CREDENTIALS_URL, TURN_METERED_URL,
    build_candidate_signal, build_group_chat_payload_with_options, build_heartbeat_signal,
    build_leave_signal, build_offer_signal_with_serialization, build_player_join_at_muted,
    create_chat_file_id, decrypt_attachment, default_stun_servers, dtls_fingerprint_from_sdp,
    encrypt_attachment, fingerprint_of_public_key_b64, guest_peer_id, network_message,
    parse_peer_signal, parse_turn_response, random_uuid_v4, standard_b64_decode,
    standard_b64_encode, validate_chat_message,
};

pub use super::media::{EncodedVideoFrame, MediaConfig, MediaStats, VideoCodec, VoicePcmSource};
pub use super::{
    ChatAttachment as CompatChatAttachment, ChatFileOffer as CompatChatFileOffer,
    MAX_CHAT_FILE_BYTES as COMPAT_MAX_CHAT_FILE_BYTES,
    MAX_INLINE_ATTACHMENT_BYTES as COMPAT_MAX_INLINE_ATTACHMENT_BYTES, decode_data_url,
    guess_mime_type, is_previewable_image_mime,
};

/// Teto do serializer JSON do PeerJS (chunkedMTU); acima disso o host
/// recusa a mensagem.
pub const MAX_JSON_MESSAGE_BYTES: usize = 16_299;

#[derive(Debug)]
pub struct TransportError(pub String);

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for TransportError {}

impl From<CompatError> for TransportError {
    fn from(error: CompatError) -> Self {
        Self(error.to_string())
    }
}

type Result<T> = std::result::Result<T, TransportError>;

fn terr<T>(message: impl Into<String>) -> Result<T> {
    Err(TransportError(message.into()))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlayerInfo {
    pub peer_id: String,
    pub name: String,
    /// `gameId` publicado no roster (`u-…` no Lira atual); é o
    /// `userId` para adicionar como amigo a partir da sala.
    pub game_id: Option<String>,
    pub identity_key: Option<String>,
    pub e2ee_version: u64,
    pub is_host: bool,
    /// Posição/zona publicadas no roster (elegibilidade de mídia).
    pub position: PlayerPosition,
    pub is_screen_sharing: bool,
    /// `true` quando o cliente exige clique explícito antes de assistir à live (`LIVE_VIEW`).
    pub live_opt_in: bool,
}

pub use super::media::PlayerPosition;

mod locations;
pub use locations::VoiceArea;

#[derive(Debug, Clone, PartialEq)]
pub struct ChannelInfo {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum GuestEvent {
    /// Handshake com o host verificado (fingerprint + SAS para conferência).
    HostVerified {
        fingerprint: String,
        sas_code: String,
    },
    Roster(Vec<PlayerInfo>),
    VoiceAreas(Vec<VoiceArea>),
    Channels(Vec<ChannelInfo>),
    Chat(Value),
    /// Chamada de mídia mesh conectada (DTLS-SRTP; `e2ee_media` é
    /// sempre `false` enquanto não há SFrame — ver docs/lira-compat.md).
    MediaConnected {
        peer_id: String,
        /// `"main"` ou `"live-voice"`.
        kind: String,
        /// `"in"` ou `"out"`.
        direction: String,
        e2ee_media: bool,
    },
    /// Estatísticas cumulativas de uma trilha recebida (áudio/vídeo).
    MediaStats(MediaStats),
    /// Frame de vídeo codificado recebido (só com
    /// `MediaConfig::emit_video_frames`): H264 Annex-B ou VP8 cru.
    MediaVideoFrame {
        peer_id: String,
        codec: String,
        keyframe: bool,
        data: Vec<u8>,
    },
    MediaClosed {
        peer_id: String,
        kind: String,
        reason: String,
    },
    /// PCM de voz recebido e decodificado (só com
    /// `MediaConfig::emit_voice_pcm`): mono 48 kHz, blocos de até
    /// 960 amostras (20 ms; o resto de um pacote maior vem no bloco
    /// seguinte). Tempo real: se o consumidor atrasar, blocos são
    /// descartados em vez de bloquear a recepção.
    MediaVoicePcm {
        peer_id: String,
        samples: Vec<i16>,
    },
    /// Mensagem direta cifrada recebida na sala (`E2EE_DIRECT_ENVELOPE`,
    /// `kind: "dm"`), incluindo pedidos/respostas de amizade enviados no espaço.
    DirectMessage {
        peer_id: String,
        game_id: Option<String>,
        message: Value,
    },
    /// Recibo de entrega/leitura de DM cifrado na sala (`kind: "dm-receipt"`).
    DirectReceipt {
        peer_id: String,
        game_id: Option<String>,
        receipt: Value,
    },
    System(String),
    Closed(String),
}

#[derive(Clone)]
pub struct GuestConfig {
    pub invite: ParsedInvite,
    pub name: String,
    pub game_id: String,
    pub identity: Identity,
    /// Override para testes locais (`ws://127.0.0.1:porta/peerjs`).
    /// Em produção fica `None` e usa o code.run via WSS.
    pub signaling_url: Option<String>,
    /// ICE servers explícitos; `None` busca TURN nos endpoints do
    /// signaling e junta com os STUN padrão do Lira.
    pub ice_servers: Option<Vec<IceServer>>,
    /// Só candidatos relay (TURN) no data channel e na mídia.
    pub ice_relay_only: bool,
    /// Voz/tela mesh (aceitar/iniciar chamadas, tom, tela sintética).
    pub media: MediaConfig,
}

#[derive(Debug, Clone)]
pub struct OutgoingChatFile {
    pub file_id: String,
    pub name: String,
    pub mime_type: String,
    pub size: u64,
    pub path: PathBuf,
    pub message_id: Option<String>,
}

enum Command {
    SelectVoiceArea {
        zone_id: Option<String>,
        house_id: Option<String>,
    },
    TeleportToPeer(String),
    SendChat {
        channel_id: String,
        content: String,
        file: Option<OutgoingChatFile>,
        reply: oneshot::Sender<Result<()>>,
    },
    RequestChatFileChunk {
        sender_peer_id: String,
        file_id: String,
        request_id: String,
        offset: u64,
        expected_len: usize,
        reply: oneshot::Sender<Result<Vec<u8>>>,
    },
    SendDirectMessage {
        peer_id: String,
        message: Value,
        reply: oneshot::Sender<Result<()>>,
    },
    SendDirectReceipt {
        peer_id: String,
        receipt: Value,
    },
    SetScreenSharing(Option<VoicePcmSource>),
    WatchScreen(Option<String>),
    RequestVideoKeyframe(String),
    SetCamera(bool),
    SetMicrophone(bool),
    Close,
}

/// Parte clonável do cliente convidado (comandos + microfone), para
/// quem consome os eventos numa task e comanda de outra (ex.: a UI
/// Android). Obtida com [`GuestClient::handle`] ou
/// [`GuestClient::into_handle_and_events`].
#[derive(Clone)]
pub struct GuestHandle {
    peer_id: String,
    host_peer_id: String,
    room: String,
    commands: mpsc::Sender<Command>,
    video_frames: mpsc::Sender<EncodedVideoFrame>,
    voice_pcm: Option<VoicePcmSource>,
    screen_feedback: ScreenFeedback,
}

pub const SCREEN_MIN_BITRATE: u32 = 2_500_000;
pub const SCREEN_MAX_BITRATE: u32 = 15_000_000;
pub const SCREEN_DEFAULT_BITRATE: u32 = 8_000_000;
pub const SCREEN_FPS: u32 = 60;
pub const SCREEN_FRAME_INTERVAL: Duration =
    Duration::from_nanos(1_000_000_000u64.div_ceil(SCREEN_FPS as u64));
pub const SCREEN_WIDTH: usize = 1920;
pub const SCREEN_HEIGHT: usize = 1080;
const LIVE_VIEW_TTL: Duration = Duration::from_secs(30);
const LIVE_VIEW_REFRESH_INTERVAL: Duration = Duration::from_secs(10);
const SCREEN_REMB_HOLD: Duration = Duration::from_secs(4);

/// Feedback do encoder compartilhado por todos os espectadores da live.
#[derive(Clone)]
pub struct ScreenFeedback {
    pub bitrate: Arc<AtomicU32>,
    pub keyframes: Arc<AtomicU64>,
    pub watching: Arc<AtomicBool>,
    reports: Arc<std::sync::Mutex<BTreeMap<String, (u32, Instant)>>>,
}

impl Default for ScreenFeedback {
    fn default() -> Self {
        Self {
            bitrate: Arc::new(AtomicU32::new(SCREEN_DEFAULT_BITRATE)),
            keyframes: Arc::new(AtomicU64::new(0)),
            watching: Arc::new(AtomicBool::new(true)),
            reports: Arc::default(),
        }
    }
}

impl ScreenFeedback {
    fn report(&self, connection: &str, bitrate: f32) {
        if !bitrate.is_finite() || bitrate <= 0.0 {
            return;
        }
        if let Ok(mut reports) = self.reports.lock() {
            reports.insert(connection.to_owned(), (bitrate as u32, Instant::now()));
        }
        self.refresh();
    }

    fn remove(&self, connection: &str) {
        if let Ok(mut reports) = self.reports.lock() {
            reports.remove(connection);
        }
        self.refresh();
    }

    fn refresh(&self) {
        if let Ok(mut reports) = self.reports.lock() {
            reports.retain(|_, (_, at)| at.elapsed() < Duration::from_secs(8));
            let ceiling = reports
                .values()
                .map(|(rate, _)| *rate)
                .min()
                .unwrap_or(SCREEN_DEFAULT_BITRATE)
                .clamp(SCREEN_MIN_BITRATE, SCREEN_MAX_BITRATE);
            // Degraus evitam reiniciar o encoder para oscilações pequenas.
            self.bitrate.store(
                (ceiling / 500_000 * 500_000).max(SCREEN_MIN_BITRATE),
                Ordering::Relaxed,
            );
        }
    }
}

impl GuestHandle {
    pub fn screen_feedback(&self) -> ScreenFeedback {
        self.screen_feedback.clone()
    }

    /// Captura em tempo real: canal dedicado separado dos comandos de controle
    /// para não bloquear ações da sala nem acumular atraso.
    pub fn try_send_screen_frame(&self, frame: EncodedVideoFrame) -> bool {
        self.video_frames.try_send(frame).is_ok()
    }

    /// Declara qual live remota estamos assistindo explicitamente (`Some(peer_id)`)
    /// ou encerra a visualização (`None`), enviando `LIVE_VIEW` ao apresentador.
    pub fn set_watch_screen(&self, peer_id: Option<String>) -> Result<()> {
        self.commands
            .try_send(Command::WatchScreen(peer_id))
            .map_err(|_| TransportError("não foi possível atualizar a visualização da live".into()))
    }

    /// Solicita um novo keyframe (RTCP PLI) para a live remota de `peer_id`
    /// quando o decodificador local perde referência (ex.: descarte ou erro H.264).
    pub fn request_video_keyframe(&self, peer_id: String) -> Result<()> {
        self.commands
            .try_send(Command::RequestVideoKeyframe(peer_id))
            .map_err(|_| TransportError("não foi possível solicitar keyframe da live".into()))
    }
    /// Seleciona uma área anunciada na sessão, sem alterar o canal de texto.
    pub fn select_voice_area(
        &self,
        zone_id: Option<String>,
        house_id: Option<String>,
    ) -> Result<()> {
        self.commands
            .try_send(Command::SelectVoiceArea { zone_id, house_id })
            .map_err(|_| TransportError("não foi possível trocar a área de voz".into()))
    }

    /// Teleporta o convidado para a posição/área exata de um participante.
    pub fn teleport_to_peer(&self, peer_id: String) -> Result<()> {
        self.commands
            .try_send(Command::TeleportToPeer(peer_id))
            .map_err(|_| TransportError("não foi possível teleportar até o participante".into()))
    }

    pub fn peer_id(&self) -> &str {
        &self.peer_id
    }

    pub fn host_peer_id(&self) -> &str {
        &self.host_peer_id
    }

    pub fn room(&self) -> &str {
        &self.room
    }

    pub async fn send_group_chat(&self, channel_id: &str, content: &str) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.commands
            .send(Command::SendChat {
                channel_id: channel_id.to_string(),
                content: content.to_string(),
                file: None,
                reply,
            })
            .await
            .map_err(|_| TransportError("cliente encerrado".to_string()))?;
        result
            .await
            .map_err(|_| TransportError("cliente encerrado".to_string()))?
    }

    pub async fn send_group_chat_file(
        &self,
        channel_id: &str,
        content: &str,
        file: OutgoingChatFile,
    ) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.commands
            .send(Command::SendChat {
                channel_id: channel_id.to_string(),
                content: content.to_string(),
                file: Some(file),
                reply,
            })
            .await
            .map_err(|_| TransportError("cliente encerrado".to_string()))?;
        result
            .await
            .map_err(|_| TransportError("cliente encerrado".to_string()))?
    }

    /// Baixa um arquivo anunciado por `fileOffer` via `E2EE_DIRECT_ENVELOPE`
    /// (`fileTransfer`), em lotes de 4 pedaços de 128 KiB, compatível com
    /// `Lira/src/p2p/chatFileTransfer.ts`.
    pub async fn download_chat_file(
        &self,
        sender_peer_id: &str,
        offer: ChatFileOffer,
        destination: PathBuf,
    ) -> Result<()> {
        if offer.size == 0 || offer.size > MAX_CHAT_FILE_BYTES {
            return terr("tamanho de arquivo inválido");
        }
        let request_id = create_chat_file_id()?;
        let temp_path = destination.with_extension(format!(
            "{}part",
            destination
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| format!("{e}."))
                .unwrap_or_default()
        ));
        if let Some(parent) = destination.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| TransportError(format!("pasta de destino: {error}")))?;
        }
        let mut out = tokio::fs::File::create(&temp_path)
            .await
            .map_err(|error| TransportError(format!("arquivo de destino: {error}")))?;
        let chunk_size = CHAT_FILE_CHUNK_BYTES as u64;
        let batch_bytes = 4 * chunk_size;
        let transfer: Result<()> = async {
            use tokio::io::AsyncWriteExt as _;
            let mut start = 0_u64;
            while start < offer.size {
                let batch_end = (start + batch_bytes).min(offer.size);
                let mut receivers = Vec::new();
                let mut offset = start;
                while offset < batch_end {
                    let expected_len = (offer.size - offset).min(chunk_size) as usize;
                    let (reply, rx) = oneshot::channel();
                    self.commands
                        .send(Command::RequestChatFileChunk {
                            sender_peer_id: sender_peer_id.to_string(),
                            file_id: offer.id.clone(),
                            request_id: request_id.clone(),
                            offset,
                            expected_len,
                            reply,
                        })
                        .await
                        .map_err(|_| TransportError("cliente encerrado".to_string()))?;
                    receivers.push(rx);
                    offset += chunk_size;
                }
                for rx in receivers {
                    let bytes = tokio::time::timeout(Duration::from_secs(30), rx)
                        .await
                        .map_err(|_| {
                            TransportError("Tempo esgotado durante o download do arquivo.".into())
                        })?
                        .map_err(|_| {
                            TransportError("Conexão interrompida durante o download.".into())
                        })??;
                    out.write_all(&bytes).await.map_err(|error| {
                        TransportError(format!("erro ao gravar arquivo: {error}"))
                    })?;
                }
                start = batch_end;
            }
            out.flush()
                .await
                .map_err(|error| TransportError(format!("erro ao finalizar arquivo: {error}")))?;
            Ok(())
        }
        .await;
        drop(out);
        if let Err(error) = transfer {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(error);
        }
        if tokio::fs::try_exists(&destination).await.unwrap_or(false) {
            let _ = tokio::fs::remove_file(&destination).await;
        }
        tokio::fs::rename(&temp_path, &destination)
            .await
            .map_err(|error| TransportError(format!("não foi possível salvar o arquivo: {error}")))
    }

    /// Envia uma DM (ou pedido/resposta de amizade) cifrada via
    /// `E2EE_DIRECT_ENVELOPE` pela sala para um participante conectado.
    pub async fn send_direct_message(&self, peer_id: &str, message: Value) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.commands
            .send(Command::SendDirectMessage {
                peer_id: peer_id.to_string(),
                message,
                reply,
            })
            .await
            .map_err(|_| TransportError("cliente encerrado".to_string()))?;
        result
            .await
            .map_err(|_| TransportError("cliente encerrado".to_string()))?
    }

    /// Envia recibo de entrega/leitura de DM pela sala (`kind: "dm-receipt"`).
    pub async fn send_direct_receipt(&self, peer_id: &str, receipt: Value) -> Result<()> {
        self.commands
            .send(Command::SendDirectReceipt {
                peer_id: peer_id.to_string(),
                receipt,
            })
            .await
            .map_err(|_| TransportError("cliente encerrado".to_string()))
    }

    /// Envia um frame de tela já codificado para todas as chamadas
    /// principais ativas (a captura/encode é do chamador; no Windows,
    /// do native-prototype). Declare `set_screen_sharing(true)` antes
    /// para o Lira exibir a tela.
    pub async fn send_screen_frame(&self, frame: EncodedVideoFrame) -> Result<()> {
        self.video_frames
            .send(frame)
            .await
            .map_err(|_| TransportError("cliente encerrado".to_string()))
    }

    /// Declara (ou retira) `isScreenSharing` via `PLAYER_UPDATE`, como o
    /// Lira faz ao compartilhar tela.
    pub async fn set_screen_sharing(&self, sharing: bool) -> Result<()> {
        self.set_screen_audio(sharing.then(VoicePcmSource::new))
            .await
    }

    /// Some inicia uma live (fonte desativada = silêncio), None encerra.
    pub async fn set_screen_audio(&self, source: Option<VoicePcmSource>) -> Result<()> {
        self.commands
            .send(Command::SetScreenSharing(source))
            .await
            .map_err(|_| TransportError("cliente encerrado".to_string()))
    }

    /// Declara (ou retira) a câmera via `PLAYER_UPDATE`
    /// (`isCameraOff: false`, `isScreenSharing: false`), como o Lira
    /// faz ao ligar a câmera. Os frames viajam na mesma trilha de
    /// vídeo principal (`send_screen_frame`); sem a migração de voz
    /// para `live-voice`, que é só do compartilhamento de tela.
    pub async fn set_camera(&self, camera: bool) -> Result<()> {
        self.commands
            .send(Command::SetCamera(camera))
            .await
            .map_err(|_| TransportError("cliente encerrado".to_string()))
    }

    /// Estado real do microfone (sempre `false` sem fonte PCM).
    pub fn microphone(&self) -> bool {
        self.voice_pcm
            .as_ref()
            .is_some_and(|source| source.microphone())
    }

    /// Liga/desliga o microfone real: o efeito no áudio é imediato
    /// (fila limpa no mute) e o `isMuted` é republicado via
    /// `PLAYER_UPDATE`. Sem fonte PCM configurada é erro.
    pub async fn set_microphone(&self, enabled: bool) -> Result<()> {
        let Some(source) = &self.voice_pcm else {
            return terr("microfone real não configurado neste cliente");
        };
        source.set_microphone(enabled);
        self.commands
            .send(Command::SetMicrophone(enabled))
            .await
            .map_err(|_| TransportError("cliente encerrado".to_string()))
    }

    /// Empurra PCM do microfone (48 kHz mono `i16`, qualquer tamanho
    /// de bloco; o Android manda 480 amostras a cada 10 ms) para a
    /// fila que o codificador de voz consome em frames de 20 ms.
    /// Devolve as amostras aceitas (0 com o microfone desligado).
    /// Síncrono e sem bloqueio, para caber no callback de captura.
    pub fn send_voice_pcm(&self, samples: &[i16]) -> Result<usize> {
        let Some(source) = &self.voice_pcm else {
            return terr("microfone real não configurado neste cliente");
        };
        Ok(source.push(samples))
    }

    pub async fn close(&self) {
        let _ = self.commands.send(Command::Close).await;
    }

    /// Fecha sem esperar (ex.: `Drop`): enfileira o encerramento se
    /// houver espaço no canal de comandos.
    pub fn close_now(&self) {
        let _ = self.commands.try_send(Command::Close);
    }
}

pub struct GuestClient {
    handle: GuestHandle,
    events: mpsc::Receiver<GuestEvent>,
}

impl GuestClient {
    pub fn peer_id(&self) -> &str {
        self.handle.peer_id()
    }

    pub fn host_peer_id(&self) -> &str {
        self.handle.host_peer_id()
    }

    pub fn room(&self) -> &str {
        self.handle.room()
    }

    pub fn events(&mut self) -> &mut mpsc::Receiver<GuestEvent> {
        &mut self.events
    }

    /// Handle clonável para comandar de outra task/thread.
    pub fn handle(&self) -> GuestHandle {
        self.handle.clone()
    }

    /// Separa comandos de eventos (consumir eventos numa task e
    /// comandar de outra, sem `&mut` compartilhado).
    pub fn into_handle_and_events(self) -> (GuestHandle, mpsc::Receiver<GuestEvent>) {
        (self.handle, self.events)
    }

    pub async fn send_group_chat(&self, channel_id: &str, content: &str) -> Result<()> {
        self.handle.send_group_chat(channel_id, content).await
    }

    pub async fn send_screen_frame(&self, frame: EncodedVideoFrame) -> Result<()> {
        self.handle.send_screen_frame(frame).await
    }

    pub async fn set_screen_sharing(&self, sharing: bool) -> Result<()> {
        self.handle.set_screen_sharing(sharing).await
    }

    pub async fn set_camera(&self, camera: bool) -> Result<()> {
        self.handle.set_camera(camera).await
    }

    pub fn microphone(&self) -> bool {
        self.handle.microphone()
    }

    pub async fn set_microphone(&self, enabled: bool) -> Result<()> {
        self.handle.set_microphone(enabled).await
    }

    pub fn send_voice_pcm(&self, samples: &[i16]) -> Result<usize> {
        self.handle.send_voice_pcm(samples)
    }

    pub async fn close(self) {
        self.handle.close().await;
    }
}

pub(crate) trait WsStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> WsStream for T {}

pub(crate) type WsSender = soketto::connection::Sender<Box<dyn WsStream>>;

/// Destino do handshake WebSocket com o PeerServer.
struct SignalingTarget {
    /// Cabeçalho `Host` do handshake, com a porta quando conhecida.
    host: String,
    /// Nome do certificado TLS, **sem** porta: o SNI rejeita
    /// `host:porta` com "nome TLS inválido" e derrubava a entrada antes
    /// do OFFER (inclusive no tier `public`, que é `0.peerjs.com`).
    tls_host: String,
    resource: String,
    secure: bool,
    connect_host: String,
}

fn signaling_target(signaling_url: Option<&str>) -> Result<SignalingTarget> {
    match signaling_url {
        Some(url) => {
            let parsed = url::Url::parse(url)
                .map_err(|_| TransportError("signaling_url inválida".to_string()))?;
            let host = parsed
                .host_str()
                .ok_or_else(|| TransportError("signaling_url sem host".to_string()))?
                .to_string();
            let port = parsed.port_or_known_default().unwrap_or(80);
            let mut resource = parsed.path().to_string();
            if resource.is_empty() {
                resource = "/peerjs".to_string();
            }
            let connect_host = format!("{host}:{port}");
            Ok(SignalingTarget {
                host: connect_host.clone(),
                tls_host: host,
                resource,
                secure: parsed.scheme() == "wss",
                connect_host,
            })
        }
        None => Ok(SignalingTarget {
            host: SIGNALING_HOST.to_string(),
            tls_host: SIGNALING_HOST.to_string(),
            resource: "/peerjs".to_string(),
            secure: true,
            connect_host: format!("{SIGNALING_HOST}:443"),
        }),
    }
}

pub(crate) async fn connect_websocket(
    signaling_url: Option<&str>,
    peer_id: &str,
) -> Result<(WsSender, mpsc::Receiver<String>)> {
    let token = random_uuid_v4()?;
    let SignalingTarget {
        host,
        tls_host,
        resource,
        secure,
        connect_host,
    } = signaling_target(signaling_url)?;
    let resource = format!("{resource}?key=peerjs&id={peer_id}&token={token}");
    let tcp = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::net::TcpStream::connect(&connect_host),
    )
    .await
    .map_err(|_| TransportError("timeout conectando no PeerServer".to_string()))?
    .map_err(|error| TransportError(format!("PeerServer inacessível: {error}")))?;
    let socket: Box<dyn WsStream> = if secure {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|error| TransportError(error.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = futures_rustls::TlsConnector::from(Arc::new(config));
        // `tls_host` vem sem porta: o SNI só aceita o nome do host, e o
        // `ServerName` já é `'static` por vir de um `String` próprio.
        let server_name = rustls::pki_types::ServerName::try_from(tls_host)
            .map_err(|_| TransportError("nome TLS inválido".to_string()))?;
        let tls = tokio::time::timeout(
            Duration::from_secs(15),
            connector.connect(server_name, tcp.compat()),
        )
        .await
        .map_err(|_| TransportError("timeout TLS no PeerServer".to_string()))?
        .map_err(|error| TransportError(format!("TLS do PeerServer falhou: {error}")))?;
        Box::new(tls)
    } else {
        Box::new(tcp.compat())
    };
    let mut client = soketto::handshake::Client::new(socket, &host, &resource);
    match tokio::time::timeout(Duration::from_secs(15), client.handshake()).await {
        Ok(Ok(soketto::handshake::ServerResponse::Accepted { .. })) => {}
        Ok(Ok(_)) => return terr("PeerServer recusou o handshake WebSocket"),
        Ok(Err(error)) => return terr(format!("handshake WebSocket falhou: {error}")),
        Err(_) => return terr("timeout no handshake WebSocket"),
    }
    let mut builder = client.into_builder();
    builder.set_max_message_size(256 * 1024);
    let (sender, mut receiver) = builder.finish();
    let (tx, rx) = mpsc::channel::<String>(128);
    tokio::spawn(async move {
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            match receiver.receive_data(&mut buffer).await {
                Ok(_) => {
                    if let Ok(text) = std::str::from_utf8(&buffer) {
                        if tx.send(text.to_string()).await.is_err() {
                            return;
                        }
                    }
                }
                Err(_) => return,
            }
        }
    });
    Ok((sender, rx))
}

async fn ws_send(sender: &Arc<Mutex<WsSender>>, value: &Value) -> Result<()> {
    let text = value.to_string();
    let mut sender = sender.lock().await;
    sender
        .send_text_owned(text)
        .await
        .map_err(|error| TransportError(format!("envio ao PeerServer falhou: {error}")))?;
    sender
        .flush()
        .await
        .map_err(|error| TransportError(format!("envio ao PeerServer falhou: {error}")))
}

pub(crate) fn fetch_turn_servers() -> Vec<IceServer> {
    let mut servers = default_stun_servers();
    for url in [TURN_CREDENTIALS_URL, TURN_METERED_URL] {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(4)))
            .build()
            .new_agent();
        if let Ok(mut response) = agent.get(url).call() {
            if let Ok(text) = response.body_mut().read_to_string() {
                if text.len() <= 64 * 1024 {
                    if let Ok(value) = serde_json::from_str::<Value>(&text) {
                        if let Ok(turn) = parse_turn_response(&value, now_ms()) {
                            servers.extend(turn);
                            break;
                        }
                    }
                }
            }
        }
    }
    servers
}

pub(crate) fn rtc_configuration(ice_servers: &[IceServer], relay_only: bool) -> RTCConfiguration {
    RTCConfiguration {
        ice_servers: ice_servers
            .iter()
            .map(|server| RTCIceServer {
                urls: server.urls.clone(),
                username: server.username.clone().unwrap_or_default(),
                credential: server.credential.clone().unwrap_or_default(),
            })
            .collect(),
        ice_transport_policy: if relay_only {
            RTCIceTransportPolicy::Relay
        } else {
            RTCIceTransportPolicy::All
        },
        bundle_policy: RTCBundlePolicy::MaxBundle,
        rtcp_mux_policy: RTCRtcpMuxPolicy::Require,
        ..Default::default()
    }
}

/// Conecta como convidado e só retorna depois do handshake E2EE com o
/// host verificado e do `PLAYER_JOIN` enviado.
///
/// Tiers de sinalização na ordem do Lira (`SIGNALING_TIERS` em
/// `PeerManager.ts:138`). O host registra o id num só servidor em
/// `createRoom`, começando em `render` e caindo para os seguintes se o
/// registro falhar (`tryNextTier`, `:1497-1532`). Por isso um id válido
/// pode não existir no `render`: sem tentar o `public`, o OFFER fica na
/// fila de um destino inexistente e o PeerServer devolve EXPIRE.
const SIGNALING_TIERS: &[&str] = &["render", "public"];

/// URL do tier. `render` é o default de produção (`SIGNALING_HOST`);
/// `public` é o PeerServer público do PeerJS (`PeerManager.ts:229-234`).
fn signaling_url_for_tier(tier: &str) -> Option<&'static str> {
    match tier {
        "public" => Some("wss://0.peerjs.com/peerjs"),
        _ => None,
    }
}

/// O host não está neste servidor de sinalização. Vale tentar o próximo
/// tier; qualquer outro erro (id em uso, TLS, SDP) é definitivo.
fn host_missing_on_tier(error: &TransportError) -> bool {
    const MARKERS: [&str; 3] = [
        "EXPIRE do PeerServer",
        "host saiu antes de responder",
        "timeout aguardando ANSWER do host",
    ];
    MARKERS.iter().any(|marker| error.0.contains(marker))
}

pub async fn connect_guest(config: GuestConfig) -> Result<GuestClient> {
    connect_guest_over_tiers(config, None).await
}

/// Resolve a sequência de URLs de sinalização (`None` = `SIGNALING_HOST` /
/// tier primário `render`, `Some(url)` = tier explícito ou fallback `public`).
fn resolve_tier_urls(
    tier_urls: Option<Vec<String>>,
    signaling_url: Option<&str>,
) -> Vec<Option<String>> {
    if let Some(urls) = tier_urls {
        urls.into_iter().map(Some).collect()
    } else if let Some(url) = signaling_url {
        vec![Some(url.to_string())]
    } else {
        SIGNALING_TIERS
            .iter()
            .map(|tier| signaling_url_for_tier(tier).map(str::to_string))
            .collect()
    }
}

/// `tier_urls` existe para os testes exercitarem o fallback com
/// PeerServers locais; produção passa `None` e usa os tiers do Lira.
async fn connect_guest_over_tiers(
    config: GuestConfig,
    tier_urls: Option<Vec<String>>,
) -> Result<GuestClient> {
    let invite = config.invite.clone();
    let peer_id = match &invite.direct {
        Some(direct) => direct.guest.clone(),
        None => guest_peer_id(&invite.room)?,
    };
    let ice_servers = match config.ice_servers.clone() {
        Some(servers) => servers,
        None => tokio::task::spawn_blocking(fetch_turn_servers)
            .await
            .unwrap_or_else(|_| default_stun_servers()),
    };
    // Com `signaling_url` explícita (testes/loopback) só existe um tier.
    let urls = resolve_tier_urls(tier_urls, config.signaling_url.as_deref());
    let mut last_error = None;
    for url in urls {
        match connect_guest_at_tier(&config, &peer_id, &ice_servers, url.as_deref()).await {
            Ok(client) => return Ok(client),
            Err(error) if host_missing_on_tier(&error) => last_error = Some(error),
            Err(error) => return Err(error),
        }
    }
    Err(last_error
        .map(|error| {
            TransportError(format!(
                "{error}: o anfitrião não está registrado em nenhum servidor de sinalização conhecido"
            ))
        })
        .unwrap_or_else(|| TransportError("nenhum tier de sinalização disponível".to_string())))
}

async fn connect_guest_at_tier(
    config: &GuestConfig,
    peer_id: &str,
    ice_servers: &[IceServer],
    signaling_url: Option<&str>,
) -> Result<GuestClient> {
    let config = GuestConfig {
        signaling_url: signaling_url.map(str::to_string),
        ice_servers: Some(ice_servers.to_vec()),
        ..config.clone()
    };
    let invite = config.invite.clone();
    let ice_servers = ice_servers.to_vec();
    let (ws_sender, mut ws_incoming) =
        connect_websocket(config.signaling_url.as_deref(), &peer_id).await?;
    let ws_sender = Arc::new(Mutex::new(ws_sender));
    // Aguarda OPEN do PeerServer.
    let open_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let remaining = open_deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, ws_incoming.recv()).await {
            Ok(Some(text)) => match parse_peer_signal(&text) {
                Ok(PeerSignal::Open { .. }) => break,
                Ok(PeerSignal::IdTaken) => {
                    return terr("peer id já está em uso no PeerServer (ID-TAKEN)");
                }
                Ok(PeerSignal::Error { message }) => return terr(message),
                _ => continue,
            },
            _ => return terr("PeerServer não confirmou o registro (OPEN)"),
        }
    }

    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }
    let mut settings = SettingEngine::default();
    settings.set_include_loopback_candidate(true);
    settings.set_ice_multicast_dns_mode(webrtc::ice::mdns::MulticastDnsMode::Disabled);
    let api = APIBuilder::new().with_setting_engine(settings).build();
    let rtc_config = rtc_configuration(&ice_servers, config.ice_relay_only);
    let peer = Arc::new(
        api.new_peer_connection(rtc_config)
            .await
            .map_err(|error| TransportError(error.to_string()))?,
    );
    let connection_id = format!("dc_{}", random_uuid_v4()?.replace('-', ""));
    let channel = peer
        .create_data_channel(
            &connection_id,
            Some(RTCDataChannelInit {
                ordered: Some(true),
                ..Default::default()
            }),
        )
        .await
        .map_err(|error| TransportError(error.to_string()))?;

    let (dc_tx, dc_rx) = mpsc::channel::<Vec<u8>>(2048);
    channel.on_message(Box::new(move |message| {
        if message.data.len() <= 64 * 1024 {
            let _ = dc_tx.try_send(message.data.to_vec());
        }
        Box::pin(async {})
    }));
    let (open_tx, open_rx) = oneshot::channel::<()>();
    let open_tx = Arc::new(Mutex::new(Some(open_tx)));
    channel.on_open(Box::new(move || {
        let open_tx = open_tx.clone();
        Box::pin(async move {
            if let Some(tx) = open_tx.lock().await.take() {
                let _ = tx.send(());
            }
        })
    }));
    let (closed_tx, closed_rx) = mpsc::channel::<String>(4);
    {
        let closed_tx = closed_tx.clone();
        channel.on_close(Box::new(move || {
            let _ = closed_tx.try_send("data channel fechado".to_string());
            Box::pin(async {})
        }));
    }
    peer.on_peer_connection_state_change(Box::new(move |state| {
        if matches!(
            state,
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
        ) {
            let _ = closed_tx.try_send(format!("WebRTC {state}"));
        }
        Box::pin(async {})
    }));
    // Trickle ICE para o host via PeerServer. Candidatos gerados antes
    // do OFFER ficam em fila: o host PeerJS descarta CANDIDATE de uma
    // conexão que ainda não conhece.
    let candidate_gate: Arc<Mutex<Option<Vec<Value>>>> = Arc::new(Mutex::new(Some(Vec::new())));
    {
        let ws_sender = ws_sender.clone();
        let host_peer_id = invite.host_peer_id.clone();
        let connection_id = connection_id.clone();
        let candidate_gate = candidate_gate.clone();
        peer.on_ice_candidate(Box::new(move |candidate| {
            let ws_sender = ws_sender.clone();
            let host_peer_id = host_peer_id.clone();
            let connection_id = connection_id.clone();
            let candidate_gate = candidate_gate.clone();
            Box::pin(async move {
                if let Some(candidate) = candidate {
                    if let Ok(mut init) = candidate.to_json() {
                        if init.sdp_mid.as_deref() == Some("") {
                            init.sdp_mid = Some("0".to_string());
                        }
                        if let Ok(value) = serde_json::to_value(&init) {
                            let queued = {
                                let mut gate = candidate_gate.lock().await;
                                match gate.as_mut() {
                                    Some(queue) => {
                                        queue.push(value.clone());
                                        true
                                    }
                                    None => false,
                                }
                            };
                            if !queued {
                                let _ = ws_send(
                                    &ws_sender,
                                    &build_candidate_signal(&host_peer_id, &connection_id, value),
                                )
                                .await;
                            }
                        }
                    }
                }
            })
        }));
    }

    let offer = peer
        .create_offer(None)
        .await
        .map_err(|error| TransportError(error.to_string()))?;
    // Espera o gathering (com teto) para embutir candidatos no SDP do
    // OFFER — trickle continua como complemento. Sem isso, pares que
    // descartam CANDIDATE precoce nunca conectam.
    let mut gathering_complete = peer.gathering_complete_promise().await;
    peer.set_local_description(offer)
        .await
        .map_err(|error| TransportError(error.to_string()))?;
    let _ = tokio::time::timeout(Duration::from_secs(8), gathering_complete.recv()).await;
    let local_sdp = peer
        .local_description()
        .await
        .map(|description| description.sdp)
        .ok_or_else(|| TransportError("SDP local indisponível".to_string()))?;
    let metadata = if invite.host_key_fp.is_some() {
        serde_json::json!({})
    } else {
        serde_json::json!({
            "player": { "id": peer_id, "name": config.name, "gameId": config.game_id }
        })
    };
    ws_send(
        &ws_sender,
        &build_offer_signal_with_serialization(
            &invite.host_peer_id,
            &connection_id,
            &local_sdp,
            metadata,
            "binary",
        ),
    )
    .await?;
    // Libera os candidatos ICE segurados antes do OFFER.
    let held_candidates = candidate_gate.lock().await.take().unwrap_or_default();
    for value in held_candidates {
        let _ = ws_send(
            &ws_sender,
            &build_candidate_signal(&invite.host_peer_id, &connection_id, value),
        )
        .await;
    }

    // Aguarda ANSWER + candidatos do host.
    let mut remote_sdp: Option<String> = None;
    let mut queued_candidates: Vec<Value> = Vec::new();
    let answer_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while remote_sdp.is_none() {
        let remaining = answer_deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, ws_incoming.recv()).await {
            Ok(Some(text)) => match parse_peer_signal(&text) {
                Ok(PeerSignal::Answer {
                    src,
                    connection_id: answer_connection,
                    sdp,
                    ..
                }) if src == invite.host_peer_id && answer_connection == connection_id => {
                    remote_sdp = Some(sdp);
                }
                Ok(PeerSignal::Candidate {
                    src,
                    connection_id: candidate_connection,
                    candidate,
                    ..
                }) if src == invite.host_peer_id && candidate_connection == connection_id => {
                    if queued_candidates.len() < 64 {
                        queued_candidates.push(candidate);
                    }
                }
                Ok(PeerSignal::Expire { src }) if src == invite.host_peer_id => {
                    return terr("host não respondeu (EXPIRE do PeerServer)");
                }
                Ok(PeerSignal::Leave { src }) if src == invite.host_peer_id => {
                    return terr("host saiu antes de responder");
                }
                _ => {}
            },
            _ => return terr("timeout aguardando ANSWER do host"),
        }
    }
    let remote_sdp = remote_sdp.unwrap_or_default();
    let local_dtls = dtls_fingerprint_from_sdp(&local_sdp);
    let remote_dtls = dtls_fingerprint_from_sdp(&remote_sdp);
    if local_dtls.is_none() || remote_dtls.is_none() {
        return terr("SDP sem fingerprint DTLS; binding impossível");
    }
    let answer = RTCSessionDescription::answer(remote_sdp)
        .map_err(|error| TransportError(error.to_string()))?;
    peer.set_remote_description(answer)
        .await
        .map_err(|error| TransportError(error.to_string()))?;
    for candidate in queued_candidates {
        if let Ok(init) = serde_json::from_value::<RTCIceCandidateInit>(candidate) {
            let _ = peer.add_ice_candidate(init).await;
        }
    }
    // Enquanto o canal não abre, continua consumindo CANDIDATE do host
    // (trickle chega depois do ANSWER).
    let mut open_rx = open_rx;
    let open_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let remaining = open_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return terr("timeout abrindo o data channel com o host");
        }
        tokio::select! {
            opened = &mut open_rx => {
                opened.map_err(|_| {
                    TransportError("data channel fechou antes de abrir".to_string())
                })?;
                break;
            }
            text = ws_incoming.recv() => {
                match text.as_deref().map(parse_peer_signal) {
                    Some(Ok(PeerSignal::Candidate {
                        src,
                        connection_id: candidate_connection,
                        candidate,
                        ..
                    })) if src == invite.host_peer_id
                        && candidate_connection == connection_id =>
                    {
                        if let Ok(init) =
                            serde_json::from_value::<RTCIceCandidateInit>(candidate)
                        {
                            let _ = peer.add_ice_candidate(init).await;
                        }
                    }
                    Some(Ok(PeerSignal::Expire { src })) if src == invite.host_peer_id => {
                        return terr("host não respondeu (EXPIRE do PeerServer)");
                    }
                    Some(Ok(PeerSignal::Leave { src })) if src == invite.host_peer_id => {
                        return terr("host saiu antes de responder");
                    }
                    None => return terr("PeerServer fechou a conexão"),
                    _ => {}
                }
            }
            _ = tokio::time::sleep(remaining) => {
                return terr("timeout abrindo o data channel com o host");
            }
        }
    }

    let voice_pcm = config.media.voice_pcm.clone();
    let (events_tx, events_rx) = mpsc::channel::<GuestEvent>(512);
    let (commands_tx, commands_rx) = mpsc::channel::<Command>(32);
    let (video_tx, video_rx) = mpsc::channel::<EncodedVideoFrame>(64);
    let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();
    let (media_internal_tx, media_internal_rx) = mpsc::channel::<MediaInternal>(64);
    let screen_feedback = ScreenFeedback::default();
    let state = GuestState {
        screen_feedback: screen_feedback.clone(),
        ice_servers,
        media_calls: BTreeMap::new(),
        media_attempts: BTreeMap::new(),
        media_internal_tx,
        media_announced: false,
        sframe_contexts: BTreeMap::new(),
        pending_call_dtls: BTreeMap::new(),
        screen_audio: watch::Sender::new(config.media.screen_test.then(VoicePcmSource::new)),
        watched_screen_peer: None,
        live_viewers: BTreeMap::new(),
        live_asking_peers: BTreeSet::new(),
        local_camera: false,
        local_position: PlayerPosition::default(),
        map_catalog: locations::MapVoiceCatalog::default(),
        chunk_assembler: ChunkAssembler::new(),
        next_peer_data_id: Arc::new(AtomicU32::new(1)),
        pending_media_candidates: BTreeMap::new(),
        config,
        peer_id: peer_id.to_string(),
        connection_id,
        local_dtls,
        remote_dtls,
        peer,
        channel,
        ws_sender,
        sessions: SessionManager::new(),
        ratchets: PairwiseRatchets::new(),
        sender_keys: SenderKeys::new(),
        roster: BTreeMap::new(),
        joined: false,
        pending_group: Vec::new(),
        pending_chats: Vec::new(),
        shared_files: BTreeMap::new(),
        pending_file_chunks: BTreeMap::new(),
        events: events_tx,
        ready: Some(ready_tx),
    };
    tokio::spawn(state.run(
        ws_incoming,
        dc_rx,
        closed_rx,
        commands_rx,
        video_rx,
        media_internal_rx,
    ));
    match tokio::time::timeout(Duration::from_secs(20), ready_rx).await {
        Ok(Ok(Ok(()))) => Ok(GuestClient {
            handle: GuestHandle {
                peer_id: peer_id.to_string(),
                host_peer_id: invite.host_peer_id.clone(),
                room: invite.room.clone(),
                commands: commands_tx,
                video_frames: video_tx,
                voice_pcm,
                screen_feedback,
            },
            events: events_rx,
        }),
        Ok(Ok(Err(error))) => Err(error),
        _ => terr("timeout no handshake E2EE com o host"),
    }
}

// ------------------------------------------------------------ mídia mesh

enum MediaInternal {
    Connected {
        peer_id: String,
        kind: String,
        connection_id: String,
    },
    Closed {
        peer_id: String,
        kind: String,
        connection_id: String,
        reason: String,
    },
}

struct MediaCall {
    connection_id: String,
    outgoing: bool,
    e2ee_media: bool,
    sframe: Option<Arc<std::sync::Mutex<SFrameContext>>>,
    pc: Arc<RTCPeerConnection>,
    video_track: Option<Arc<TrackLocalStaticSample>>,
    rx_watching: Option<watch::Sender<bool>>,
    rx_pli: Option<watch::Sender<u64>>,
    tx_live_audio_gate: Option<watch::Sender<bool>>,
    tx_watching_since: Arc<std::sync::Mutex<Option<Instant>>>,
    created: tokio::time::Instant,
    connected: bool,
    remote_set: bool,
    queued_candidates: Vec<Value>,
    candidate_gate: Arc<Mutex<Option<Vec<Value>>>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl MediaCall {
    async fn shutdown(mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
        let _ = self.pc.close().await;
    }
}

/// fmtp H.264 anunciado: High profile nível 4.2 (`64002a`, suporta 1080p60)
/// compatível com o codificador High do Clean e com a transmissão Full HD do
/// Lira normal. O payload é lido também pelos testes, então fica num só lugar.
const H264_FMTP: &str = "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=64002a";

/// Bitrate anunciado por REMB ao remetente de tela (15 Mbps, mesmo teto
/// `SCREEN_MAX_BITRATE` do Lira normal).
const VIDEO_REMB_BITRATE_BPS: f32 = SCREEN_MAX_BITRATE as f32;
const VIDEO_PLI_THROTTLE: Duration = Duration::from_millis(600);

/// API WebRTC de mídia: Opus + H264 > VP9 > VP8 (ordem de registro é a
/// preferência no SDP), com NACK/PLI/SR/RR e REMB explícito.
///
/// Não usamos `register_default_interceptors` porque o receptor TWCC da
/// `interceptor-0.15.0` usa um canal de tamanho 1 (gerando jitter artificial
/// em cada pacote RTP) e omite `set_base` ao quebrar feedback em múltiplos
/// pacotes, o que faz o GCC do Chromium derrubar o bitrate da live para
/// ~180 kbps. Com `goog-remb` + REMB periódico + NACK/PLI, o remetente sobe
/// direto para a taxa real da transmissão.
fn media_api() -> Result<webrtc::api::API> {
    let mut media_engine = MediaEngine::default();
    let video_feedback = vec![
        webrtc::rtp_transceiver::RTCPFeedback {
            typ: "goog-remb".to_string(),
            parameter: String::new(),
        },
        webrtc::rtp_transceiver::RTCPFeedback {
            typ: "ccm".to_string(),
            parameter: "fir".to_string(),
        },
    ];
    let codecs = [
        (
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: "audio/opus".to_string(),
                    clock_rate: 48000,
                    channels: 2,
                    sdp_fmtp_line: "minptime=10;useinbandfec=1".to_string(),
                    rtcp_feedback: vec![],
                },
                payload_type: 111,
                ..Default::default()
            },
            RTPCodecType::Audio,
        ),
        (
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: "video/H264".to_string(),
                    clock_rate: 90000,
                    channels: 0,
                    // O ffmpeg codifica High (`-profile:v high`), então
                    // anunciar Baseline era mentir no SDP: o Lira negocia
                    // pelo que está escrito aqui e o decodificador pode
                    // recusar o fluxo. High também é o que o
                    // `getH264ProfileScore` do Lira prefere (6400 > 4200).
                    sdp_fmtp_line: H264_FMTP.to_string(),
                    rtcp_feedback: video_feedback.clone(),
                },
                payload_type: 102,
                ..Default::default()
            },
            RTPCodecType::Video,
        ),
        (
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: "video/VP9".to_string(),
                    clock_rate: 90000,
                    channels: 0,
                    sdp_fmtp_line: "profile-id=0".to_string(),
                    rtcp_feedback: video_feedback.clone(),
                },
                payload_type: 98,
                ..Default::default()
            },
            RTPCodecType::Video,
        ),
        (
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: "video/VP8".to_string(),
                    clock_rate: 90000,
                    channels: 0,
                    sdp_fmtp_line: String::new(),
                    rtcp_feedback: video_feedback,
                },
                payload_type: 96,
                ..Default::default()
            },
            RTPCodecType::Video,
        ),
    ];
    for (codec, kind) in codecs {
        media_engine
            .register_codec(codec, kind)
            .map_err(|error| TransportError(error.to_string()))?;
    }
    media_engine.register_feedback(
        webrtc::rtp_transceiver::RTCPFeedback {
            typ: "nack".to_string(),
            parameter: String::new(),
        },
        RTPCodecType::Video,
    );
    media_engine.register_feedback(
        webrtc::rtp_transceiver::RTCPFeedback {
            typ: "nack".to_string(),
            parameter: "pli".to_string(),
        },
        RTPCodecType::Video,
    );
    let mut registry = Registry::new();
    registry.add(Box::new(NackResponder::builder()));
    // Intervalo curto (25 ms) + `skip_last_n(2)` para tolerar 1-2 pacotes
    // fora de ordem na LAN sem NACK espúrio, mas recuperar perdas dentro da
    // janela de reordenação (`RtpReorderBuffer`) e da janela SRTP (512).
    registry.add(Box::new(
        NackGenerator::builder()
            .with_interval(Duration::from_millis(25))
            .with_skip_last_n(2),
    ));
    let registry = configure_rtcp_reports(registry);
    let mut settings = SettingEngine::default();
    settings.set_include_loopback_candidate(true);
    settings.set_ice_multicast_dns_mode(webrtc::ice::mdns::MulticastDnsMode::Disabled);
    // A 15 Mbps (~1500 pps), a janela padrão de 64 pacotes cobre só 42 ms e
    // derrubava retransmissões NACK legítimas; 512 pacotes cobrem ~340 ms.
    settings.set_srtp_replay_protection_window(512);
    Ok(APIBuilder::new()
        .with_setting_engine(settings)
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .build())
}

fn next_chunk_id(counter: &AtomicU32) -> u32 {
    loop {
        let current = counter.fetch_add(1, Ordering::Relaxed);
        if current != 0 {
            return current;
        }
    }
}

async fn send_binary_dc(
    channel: &Arc<RTCDataChannel>,
    next_data_id: &AtomicU32,
    message: &Value,
) -> Result<()> {
    let frames = binarypack::encode_frames(message, || next_chunk_id(next_data_id))
        .map_err(|error| TransportError(format!("serialização BinaryPack: {error}")))?;
    let paced = frames.len() > 8;
    for frame in frames {
        if paced {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while channel.buffered_amount().await > 256 * 1024 {
                if tokio::time::Instant::now() >= deadline {
                    return terr("canal de dados congestionado ao enviar arquivo");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        channel
            .send(&Bytes::from(frame))
            .await
            .map_err(|error| TransportError(error.to_string()))?;
    }
    Ok(())
}

/// Envia um sinal de mídia pela rota embutida no data channel do host
/// (como o `directSignaling` do Lira, que encaminha entre convidados);
/// cai para o PeerServer se o canal falhar. Uma rota só por sinal: duplicar
/// OFFER fecha a chamada existente no PeerJS do outro lado.
async fn send_media_signal_route(
    channel: &Arc<RTCDataChannel>,
    next_data_id: &AtomicU32,
    ws_sender: &Arc<Mutex<WsSender>>,
    src: &str,
    signal: &Value,
) -> Result<()> {
    let embedded = embedded_signal(src, signal);
    if send_binary_dc(channel, next_data_id, &embedded)
        .await
        .is_ok()
    {
        return Ok(());
    }
    ws_send(ws_sender, signal).await
}

fn spawn_audio_sender(
    track: Arc<TrackLocalStaticSample>,
    tone_hz: Option<f32>,
    voice_pcm: Option<VoicePcmSource>,
    sframe: Option<Arc<std::sync::Mutex<SFrameContext>>>,
    mut screen_audio: Option<watch::Receiver<Option<VoicePcmSource>>>,
    mut live_audio_allowed: Option<watch::Receiver<bool>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // Na live, a trilha principal muda para o som da fonte (ou silêncio
        // quando o espectador ainda não clicou para assistir). A auxiliar
        // `live-voice` nunca troca seu microfone pelo som da tela.
        let build_encoder =
            |screen_rx: &mut Option<watch::Receiver<Option<VoicePcmSource>>>,
             gate_rx: &mut Option<watch::Receiver<bool>>| {
                let screen_src = screen_rx
                    .as_mut()
                    .and_then(|rx| rx.borrow_and_update().clone());
                let allowed = gate_rx.as_mut().is_none_or(|rx| *rx.borrow_and_update());
                let (effective_tone, input) = match screen_src {
                    Some(_) if !allowed => (None, Some(VoicePcmSource::new())),
                    Some(src) => (tone_hz, Some(src)),
                    None => (tone_hz, voice_pcm.clone()),
                };
                VoiceEncoder::with_pcm(effective_tone, input)
            };
        let Ok(mut encoder) = build_encoder(&mut screen_audio, &mut live_audio_allowed) else {
            return;
        };
        let mut interval = tokio::time::interval(super::media::VOICE_FRAME_DURATION);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut consecutive_errors = 0_u32;
        loop {
            let next_frame = encoder.next_live_frame(&mut interval);
            let frame = match (&mut screen_audio, &mut live_audio_allowed) {
                (Some(srx), Some(grx)) => {
                    tokio::select! {
                        biased;
                        updated = srx.changed() => {
                            if updated.is_err() { return; }
                            let Ok(next) = build_encoder(&mut screen_audio, &mut live_audio_allowed) else { return };
                            encoder = next;
                            continue;
                        }
                        updated = grx.changed() => {
                            if updated.is_err() { return; }
                            let Ok(next) = build_encoder(&mut screen_audio, &mut live_audio_allowed) else { return };
                            encoder = next;
                            continue;
                        }
                        frame = next_frame => frame,
                    }
                }
                (Some(srx), None) => {
                    tokio::select! {
                        biased;
                        updated = srx.changed() => {
                            if updated.is_err() { return; }
                            let Ok(next) = build_encoder(&mut screen_audio, &mut live_audio_allowed) else { return };
                            encoder = next;
                            continue;
                        }
                        frame = next_frame => frame,
                    }
                }
                _ => next_frame.await,
            };
            let Ok(frame) = frame else { return };
            let payload = if let Some(ctx) = &sframe {
                let Ok(mut guard) = ctx.lock() else {
                    continue;
                };
                let Ok(encrypted) = guard.encrypt_frame(&frame, SFrameMediaKind::Audio, false)
                else {
                    continue;
                };
                encrypted
            } else {
                frame
            };
            let sample = Sample {
                data: Bytes::from(payload),
                duration: super::media::VOICE_FRAME_DURATION,
                ..Default::default()
            };
            match track.write_sample(&sample).await {
                Ok(()) => consecutive_errors = 0,
                Err(_) => {
                    consecutive_errors += 1;
                    if consecutive_errors > 250 {
                        return;
                    }
                }
            }
        }
    })
}

/// Tela sintética: ffmpeg externo gerando H264 Annex-B (testsrc 640x360
/// 10 fps), access units alimentando a trilha. Sem ffmpeg, avisa e sai.
/// A leitura do stdout roda numa thread (tokio sem feature `process`).
fn spawn_screen_test_sender(
    track: Arc<TrackLocalStaticSample>,
    events: mpsc::Sender<GuestEvent>,
    sframe: Option<Arc<std::sync::Mutex<SFrameContext>>>,
) -> tokio::task::JoinHandle<()> {
    let (unit_tx, mut unit_rx) = mpsc::channel::<Vec<u8>>(32);
    std::thread::spawn(move || {
        use std::io::Read;
        let mut child = match std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=640x360:rate=10",
                "-c:v",
                "libx264",
                "-profile:v",
                "baseline",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "10",
                "-bf",
                "0",
                "-b:v",
                "800k",
                "-maxrate",
                "800k",
                "-bufsize",
                "1600k",
                "-x264-params",
                "aud=1:repeat-headers=1",
                "-f",
                "h264",
                "pipe:1",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                let _ = events.blocking_send(GuestEvent::System(format!(
                    "tela sintética indisponível (ffmpeg): {error}"
                )));
                return;
            }
        };
        let Some(mut stdout) = child.stdout.take() else {
            return;
        };
        let mut splitter = AnnexBAccessUnits::default();
        let mut buffer = [0_u8; 16384];
        loop {
            match stdout.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    for unit in splitter.push(&buffer[..read]) {
                        if unit_tx.blocking_send(unit).is_err() {
                            let _ = child.kill();
                            return;
                        }
                    }
                }
            }
        }
        let _ = child.kill();
    });
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(100));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while let Some(unit) = unit_rx.recv().await {
            ticker.tick().await;
            let payload = if let Some(ctx) = &sframe {
                let normalized = normalize_h264_prefix_start_codes(&unit);
                let Ok(mut guard) = ctx.lock() else {
                    continue;
                };
                let Ok(encrypted) = guard.encrypt_frame(&normalized, SFrameMediaKind::Video, true)
                else {
                    continue;
                };
                encrypted
            } else {
                unit
            };
            let sample = Sample {
                data: Bytes::from(payload),
                duration: Duration::from_millis(100),
                ..Default::default()
            };
            if track.write_sample(&sample).await.is_err() {
                return;
            }
        }
    })
}

/// Loop de recepção de uma trilha remota: decifra SFrame (quando ativo),
/// conta pacotes/bytes, decodifica Opus medindo RMS/pico, monta frames de
/// vídeo, envia REMB/PLI em trilhas de vídeo e emite estatísticas cumulativas.
#[allow(clippy::too_many_arguments)]
fn spawn_media_receiver(
    pc: Arc<RTCPeerConnection>,
    track: Arc<webrtc::track::track_remote::TrackRemote>,
    peer_id: String,
    call_kind: String,
    sframe: Option<Arc<std::sync::Mutex<SFrameContext>>>,
    events: mpsc::Sender<GuestEvent>,
    emit_video_frames: bool,
    emit_voice_pcm: bool,
    mut rx_watching: Option<watch::Receiver<bool>>,
    mut rx_pli: Option<watch::Receiver<u64>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let codec = track.codec().capability.mime_type.clone();
        let kind = if codec.to_ascii_lowercase().starts_with("audio/") {
            "audio"
        } else {
            "video"
        }
        .to_string();
        let pcm_stream_key = if call_kind == "main" {
            peer_id.clone()
        } else {
            format!("{peer_id}::{call_kind}")
        };
        let media_ssrc = track.ssrc();
        let mut stats = MediaStats {
            peer_id: peer_id.clone(),
            kind: kind.clone(),
            codec: codec.clone(),
            packets: 0,
            bytes: 0,
            audio_rms: 0.0,
            audio_peak: 0.0,
            frames: 0,
            keyframes: 0,
        };
        let mut decoder = VoiceDecoder::new();
        let mut reorder = RtpReorderBuffer::default();
        let mut assembler = VideoFrameAssembler::default();
        let mut energy_sum_squares = 0.0_f64;
        let mut energy_packets = 0_u64;
        let mut buffer = vec![0_u8; 8192];
        let mut last_emit = tokio::time::Instant::now();
        let mut last_remb: Option<tokio::time::Instant> = None;
        let mut last_pli: Option<tokio::time::Instant> = None;
        let mut watching_video = rx_watching
            .as_mut()
            .is_some_and(|rx| *rx.borrow_and_update());
        let mut awaiting_watch_keyframe = watching_video;
        let mut pli_retry = tokio::time::interval(VIDEO_PLI_THROTTLE);
        pli_retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let send_rtcp_feedback =
            |pc: &Arc<RTCPeerConnection>, media_ssrc: u32, send_remb: bool, send_pli: bool| {
                let pc = pc.clone();
                async move {
                    let mut rtcp_packets: Vec<Box<dyn webrtc::rtcp::packet::Packet + Send + Sync>> =
                        Vec::with_capacity(2);
                    if send_remb {
                        rtcp_packets.push(Box::new(ReceiverEstimatedMaximumBitrate {
                            sender_ssrc: 0,
                            bitrate: VIDEO_REMB_BITRATE_BPS,
                            ssrcs: vec![media_ssrc],
                        }));
                    }
                    if send_pli {
                        rtcp_packets.push(Box::new(PictureLossIndication {
                            sender_ssrc: 0,
                            media_ssrc,
                        }));
                    }
                    if !rtcp_packets.is_empty() {
                        let _ = pc.write_rtcp(&rtcp_packets).await;
                    }
                }
            };
        loop {
            let packet = if kind == "video"
                && let (Some(watch_rx), Some(pli_rx)) = (&mut rx_watching, &mut rx_pli)
            {
                tokio::select! {
                    changed = watch_rx.changed() => {
                        if changed.is_ok() {
                            let now_watching = *watch_rx.borrow_and_update();
                            if now_watching && !watching_video {
                                reorder.reset();
                                assembler.reset();
                                awaiting_watch_keyframe = true;
                                last_pli = Some(tokio::time::Instant::now());
                                last_remb = Some(tokio::time::Instant::now());
                                send_rtcp_feedback(&pc, media_ssrc, true, true).await;
                            } else if !now_watching {
                                awaiting_watch_keyframe = false;
                                reorder.reset();
                                assembler.reset();
                            }
                            watching_video = now_watching;
                        }
                        continue;
                    }
                    changed = pli_rx.changed() => {
                        if changed.is_ok() {
                            let _ = *pli_rx.borrow_and_update();
                            if watching_video {
                                awaiting_watch_keyframe = true;
                                if last_pli.is_none_or(|at| at.elapsed() >= VIDEO_PLI_THROTTLE) {
                                    last_pli = Some(tokio::time::Instant::now());
                                    last_remb = Some(tokio::time::Instant::now());
                                    send_rtcp_feedback(&pc, media_ssrc, true, true).await;
                                }
                            }
                        }
                        continue;
                    }
                    _ = pli_retry.tick(), if watching_video && awaiting_watch_keyframe => {
                        if last_pli.is_none_or(|at| at.elapsed() >= VIDEO_PLI_THROTTLE) {
                            last_pli = Some(tokio::time::Instant::now());
                            last_remb = Some(tokio::time::Instant::now());
                            send_rtcp_feedback(&pc, media_ssrc, true, true).await;
                        }
                        continue;
                    }
                    read = track.read(&mut buffer) => {
                        match read {
                            Ok((packet, _)) => packet,
                            Err(_) => break,
                        }
                    }
                }
            } else {
                match track.read(&mut buffer).await {
                    Ok((packet, _)) => packet,
                    Err(_) => break,
                }
            };
            stats.packets += 1;
            stats.bytes += packet.payload.len() as u64;
            if kind == "audio" {
                let clear_payload = if let Some(ctx) = &sframe {
                    let Ok(mut guard) = ctx.lock() else {
                        continue;
                    };
                    // Fail-closed: descarta pacote que não autenticar no SFrame.
                    let Ok(plain) = guard.decrypt_frame(&packet.payload) else {
                        continue;
                    };
                    plain
                } else {
                    packet.payload.to_vec()
                };
                // Um pacote só decodifica uma vez (decoder stateful):
                // com PCM ligado a energia sai do PCM decodificado.
                let decoded = if emit_voice_pcm {
                    decoder.decode_pcm(&clear_payload).map(|pcm| {
                        let energy = pcm_energy(&pcm);
                        for chunk in pcm.chunks(super::media::VOICE_FRAME_SAMPLES) {
                            // Tempo real: consumidor atrasado perde o
                            // bloco em vez de travar a recepção/stats.
                            let _ = events.try_send(GuestEvent::MediaVoicePcm {
                                peer_id: pcm_stream_key.clone(),
                                samples: chunk.to_vec(),
                            });
                        }
                        energy
                    })
                } else {
                    decoder.decode_energy(&clear_payload)
                };
                if let Some((rms, peak)) = decoded {
                    energy_sum_squares += rms * rms;
                    energy_packets += 1;
                    stats.audio_rms = (energy_sum_squares / energy_packets as f64).sqrt();
                    stats.audio_peak = stats.audio_peak.max(peak);
                }
            } else {
                let mut need_pli = (last_pli.is_none() || awaiting_watch_keyframe)
                    && last_pli.is_none_or(|at| at.elapsed() >= VIDEO_PLI_THROTTLE);

                let ordered = reorder.push(
                    packet.header.sequence_number,
                    packet.header.timestamp,
                    packet.header.marker,
                    packet.payload.to_vec(),
                    Instant::now(),
                );
                for pkt in ordered {
                    if pkt.seq_gap && (assembler.keyframes > 0 || watching_video) {
                        if last_pli.is_none_or(|at| at.elapsed() >= VIDEO_PLI_THROTTLE) {
                            need_pli = true;
                        }
                    }
                    if pkt.payload.is_empty() {
                        continue;
                    }
                    let prev_dropped = assembler.dropped_frames;
                    let assembled = assembler.push_rtp(
                        &codec,
                        pkt.timestamp,
                        pkt.seq_gap,
                        &pkt.payload,
                        pkt.marker,
                    );
                    if assembler.dropped_frames > prev_dropped && watching_video {
                        awaiting_watch_keyframe = true;
                        if last_pli.is_none_or(|at| at.elapsed() >= VIDEO_PLI_THROTTLE) {
                            need_pli = true;
                        }
                    }
                    let Some((frame, keyframe)) = assembled else {
                        continue;
                    };
                    let clear_frame = if let Some(ctx) = &sframe {
                        match ctx
                            .lock()
                            .ok()
                            .and_then(|mut g| g.decrypt_frame(&frame).ok())
                        {
                            Some(plain) => Some(plain),
                            None => {
                                if watching_video {
                                    awaiting_watch_keyframe = true;
                                }
                                if last_pli.is_none_or(|at| at.elapsed() >= VIDEO_PLI_THROTTLE) {
                                    need_pli = true;
                                }
                                None
                            }
                        }
                    } else {
                        Some(frame)
                    };
                    if let Some(frame) = clear_frame {
                        if keyframe {
                            awaiting_watch_keyframe = false;
                        } else if watching_video && awaiting_watch_keyframe {
                            // Aguardando IDR após perda/reentrada: não envia P-frames
                            // órfãos que apenas provocariam `dsRefLost` no decoder.
                            continue;
                        }
                        if emit_video_frames
                            && events
                                .try_send(GuestEvent::MediaVideoFrame {
                                    peer_id: peer_id.clone(),
                                    codec: codec.clone(),
                                    keyframe,
                                    data: frame,
                                })
                                .is_err()
                            && watching_video
                        {
                            awaiting_watch_keyframe = true;
                            if last_pli.is_none_or(|at| at.elapsed() >= VIDEO_PLI_THROTTLE) {
                                need_pli = true;
                            }
                        }
                    }
                }

                let need_remb = last_remb.is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
                if need_remb || need_pli {
                    if need_remb {
                        last_remb = Some(tokio::time::Instant::now());
                    }
                    if need_pli {
                        last_pli = Some(tokio::time::Instant::now());
                    }
                    send_rtcp_feedback(&pc, media_ssrc, need_remb, need_pli).await;
                }
            }
            if kind == "video" {
                stats.frames = assembler.frames;
                stats.keyframes = assembler.keyframes;
            }
            if last_emit.elapsed() >= Duration::from_secs(1) {
                last_emit = tokio::time::Instant::now();
                let _ = events.try_send(GuestEvent::MediaStats(stats.clone()));
            }
        }
        if stats.packets > 0 {
            let _ = events.send(GuestEvent::MediaStats(stats)).await;
        }
    })
}

struct PendingChat {
    channel_id: String,
    content: String,
    file: Option<OutgoingChatFile>,
    reply: oneshot::Sender<Result<()>>,
    deadline: tokio::time::Instant,
}

struct SharedChatFile {
    path: PathBuf,
    size: u64,
    zone_id: Option<String>,
}

struct PendingFileChunk {
    sender_peer_id: String,
    file_id: String,
    expected_len: usize,
    reply: oneshot::Sender<Result<Vec<u8>>>,
}

struct LiveViewerState {
    watch: bool,
    at: Instant,
}

struct GuestState {
    config: GuestConfig,
    screen_feedback: ScreenFeedback,
    ice_servers: Vec<IceServer>,
    media_calls: BTreeMap<(String, String), MediaCall>,
    media_attempts: BTreeMap<String, (u32, tokio::time::Instant)>,
    media_internal_tx: mpsc::Sender<MediaInternal>,
    media_announced: bool,
    sframe_contexts: BTreeMap<String, Arc<std::sync::Mutex<SFrameContext>>>,
    pending_call_dtls: BTreeMap<(String, String), String>,
    screen_audio: watch::Sender<Option<VoicePcmSource>>,
    watched_screen_peer: Option<String>,
    live_viewers: BTreeMap<String, LiveViewerState>,
    live_asking_peers: BTreeSet<String>,
    local_camera: bool,
    local_position: PlayerPosition,
    map_catalog: locations::MapVoiceCatalog,
    chunk_assembler: ChunkAssembler,
    next_peer_data_id: Arc<AtomicU32>,
    pending_media_candidates: BTreeMap<String, Vec<Value>>,
    peer_id: String,
    connection_id: String,
    local_dtls: Option<String>,
    remote_dtls: Option<String>,
    peer: Arc<RTCPeerConnection>,
    channel: Arc<RTCDataChannel>,
    ws_sender: Arc<Mutex<WsSender>>,
    sessions: SessionManager,
    ratchets: PairwiseRatchets,
    sender_keys: SenderKeys,
    roster: BTreeMap<String, PlayerInfo>,
    joined: bool,
    pending_group: Vec<GroupEnvelope>,
    pending_chats: Vec<PendingChat>,
    shared_files: BTreeMap<String, SharedChatFile>,
    pending_file_chunks: BTreeMap<(String, u64), PendingFileChunk>,
    events: mpsc::Sender<GuestEvent>,
    ready: Option<oneshot::Sender<Result<()>>>,
}

impl GuestState {
    fn host_peer_id(&self) -> &str {
        &self.config.invite.host_peer_id
    }

    async fn send_dc(&self, message: &Value) -> Result<()> {
        send_binary_dc(&self.channel, &self.next_peer_data_id, message).await
    }

    async fn start_handshake_with(&mut self, target_peer_id: &str) -> Result<()> {
        if self.sessions.session(target_peer_id).is_some() {
            return Ok(());
        }
        let is_host = target_peer_id == self.host_peer_id();
        let payload = self.sessions.start_handshake(
            &self.config.identity,
            &self.peer_id,
            target_peer_id,
            if is_host {
                self.local_dtls.as_deref()
            } else {
                None
            },
            if is_host {
                self.remote_dtls.as_deref()
            } else {
                None
            },
            now_ms(),
        )?;
        self.send_dc(&network_message(
            "E2EE_HANDSHAKE",
            &self.peer_id,
            serde_json::to_value(payload).map_err(|_| TransportError("handshake".to_string()))?,
            now_ms(),
        ))
        .await
    }

    async fn on_session_established(&mut self, peer_id: &str) {
        let Some(session) = self.sessions.session(peer_id) else {
            return;
        };
        let (send_chain, recv_chain, root_key) = (
            session.send_chain_key,
            session.recv_chain_key,
            session.root_key,
        );
        self.ratchets.init_session(peer_id, send_chain, recv_chain);
        if let Ok(sframe) = SFrameContext::from_root_key(&root_key, &self.peer_id, peer_id) {
            self.sframe_contexts
                .insert(peer_id.to_string(), Arc::new(std::sync::Mutex::new(sframe)));
        }
        if peer_id == self.host_peer_id() && !self.joined {
            let fingerprint = session.remote_fingerprint.clone();
            let sas_code = session.sas_code.clone();
            let join = build_player_join_at_muted(
                &self.peer_id,
                &self.config.game_id,
                &self.config.name,
                &self.config.identity,
                now_ms(),
                self.local_position.x,
                self.local_position.y,
                self.config.media.is_muted(),
            );
            match join {
                Ok(join) => match self.send_dc(&join).await {
                    Ok(()) => {
                        self.joined = true;
                        self.publish_voice_areas().await;
                        self.announce_media_state().await;
                        let _ = self
                            .events
                            .send(GuestEvent::HostVerified {
                                fingerprint,
                                sas_code,
                            })
                            .await;
                        if let Some(ready) = self.ready.take() {
                            let _ = ready.send(Ok(()));
                        }
                    }
                    Err(error) => {
                        if let Some(ready) = self.ready.take() {
                            let _ = ready.send(Err(error));
                        }
                    }
                },
                Err(error) => {
                    if let Some(ready) = self.ready.take() {
                        let _ = ready.send(Err(error.into()));
                    }
                }
            }
        }
        self.flush_pending_chats().await;
    }

    async fn handle_handshake(&mut self, payload: HandshakePayload) {
        let from = payload.from.clone();
        let is_host = from == self.host_peer_id();
        let expected = if is_host {
            self.config.invite.host_key_fp.clone()
        } else {
            self.roster
                .get(&from)
                .and_then(|player| player.identity_key.as_deref())
                .and_then(|key| fingerprint_of_public_key_b64(key).ok())
        };
        let result = self.sessions.handle_handshake(
            &self.config.identity,
            &payload,
            &self.peer_id,
            if is_host {
                self.local_dtls.as_deref()
            } else {
                None
            },
            if is_host {
                self.remote_dtls.as_deref()
            } else {
                None
            },
            expected.as_deref(),
            now_ms(),
        );
        match result {
            Ok((new_session, reply)) => {
                if let Some(reply) = reply {
                    if let Ok(value) = serde_json::to_value(reply) {
                        let _ = self
                            .send_dc(&network_message(
                                "E2EE_HANDSHAKE",
                                &self.peer_id,
                                value,
                                now_ms(),
                            ))
                            .await;
                    }
                }
                if new_session {
                    self.on_session_established(&from).await;
                }
            }
            Err(error) => {
                let _ = self
                    .events
                    .send(GuestEvent::System(format!(
                        "handshake E2EE rejeitado de {from}: {error}"
                    )))
                    .await;
                if is_host && !self.joined {
                    if let Some(ready) = self.ready.take() {
                        let _ = ready.send(Err(TransportError(format!(
                            "host não provou a identidade esperada: {error}"
                        ))));
                    }
                }
            }
        }
    }

    async fn handle_key_distribution(&mut self, sender_id: &str, payload: &Value) {
        let Some(session) = self.sessions.session(sender_id) else {
            return;
        };
        let pinned = session.remote_identity_pub.clone();
        let Some(envelope_value) = payload.get("envelope") else {
            return;
        };
        let Ok(envelope) =
            serde_json::from_value::<crate::lira_compat::DirectEnvelope>(envelope_value.clone())
        else {
            return;
        };
        if envelope.sender_id != sender_id || envelope.recipient_id != self.peer_id {
            return;
        }
        let Ok(raw) = self.ratchets.decrypt_json(sender_id, &envelope) else {
            return;
        };
        let Ok(distribution) = serde_json::from_value::<SenderKeyDistribution>(raw) else {
            return;
        };
        if distribution.sender_id != sender_id
            || distribution.scope != payload.get("scope").and_then(Value::as_str).unwrap_or("")
            || distribution.epoch != payload.get("epoch").and_then(Value::as_u64).unwrap_or(0)
        {
            return;
        }
        if self
            .sender_keys
            .accept_distribution(&distribution, &pinned)
            .is_ok()
        {
            self.flush_pending_group().await;
        }
    }

    async fn deliver_group_envelope(&mut self, envelope: GroupEnvelope) -> bool {
        if let Some(zone_id) = envelope.scope.strip_prefix("zone:") {
            if self.local_position.zone_id.as_deref() != Some(zone_id) {
                return true;
            }
        } else if envelope.scope != "room" {
            return true;
        }
        let Some(session) = self.sessions.session(&envelope.sender_id) else {
            return false;
        };
        let pinned = session.remote_identity_pub.clone();
        if !self
            .sender_keys
            .has_inbound(&envelope.sender_id, &envelope.scope)
        {
            return false;
        }
        match self.sender_keys.decrypt_group_json(&envelope, &pinned) {
            Ok(plain) => {
                if let Some(mut message) = plain.get("message").cloned() {
                    let remote_game_id = self
                        .roster
                        .get(&envelope.sender_id)
                        .and_then(|player| player.game_id.as_deref());
                    let msg_sender = message.get("senderId").and_then(Value::as_str);
                    let valid_author = msg_sender == Some(envelope.sender_id.as_str())
                        || (remote_game_id.is_some() && msg_sender == remote_game_id);
                    if !valid_author {
                        return true;
                    }
                    if let Some(enc_value) = message.get("encryptedAttachment").cloned() {
                        let Ok(desc) =
                            serde_json::from_value::<EncryptedAttachmentDescriptor>(enc_value)
                        else {
                            return true;
                        };
                        if envelope
                            .attachment_digest
                            .as_deref()
                            .is_some_and(|digest| digest != desc.digest_b64)
                        {
                            return true;
                        }
                        let Ok((attachment, _)) = decrypt_attachment(&desc) else {
                            return true;
                        };
                        let Ok(att_value) = serde_json::to_value(&attachment) else {
                            return true;
                        };
                        if let Some(obj) = message.as_object_mut() {
                            obj.remove("encryptedAttachment");
                            obj.insert("attachment".to_string(), att_value);
                        }
                    }
                    if let Some(zone_id) = envelope.scope.strip_prefix("zone:")
                        && let Some(obj) = message.as_object_mut()
                    {
                        obj.insert(
                            "channelId".to_string(),
                            Value::String("current-zone".to_string()),
                        );
                        obj.insert("zoneId".to_string(), Value::String(zone_id.to_string()));
                    }
                    if validate_chat_message(&message).is_ok() {
                        let _ = self.events.send(GuestEvent::Chat(message)).await;
                    }
                }
                true
            }
            Err(_) => true, // adulterado/replay: descarta sem reter
        }
    }

    async fn flush_pending_group(&mut self) {
        let pending = std::mem::take(&mut self.pending_group);
        for envelope in pending {
            if !self.deliver_group_envelope(envelope.clone()).await && self.pending_group.len() < 64
            {
                self.pending_group.push(envelope);
            }
        }
    }

    async fn handle_media_signal(&mut self, src: &str, signal: &Value) {
        let payload = signal.get("payload").cloned().unwrap_or(Value::Null);
        if payload.get("type").and_then(Value::as_str) != Some("media") {
            return;
        }
        let connection_id = payload
            .get("connectionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        match signal.get("type").and_then(Value::as_str) {
            Some("OFFER") => {
                let sdp = payload
                    .pointer("/sdp/sdp")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let metadata = payload.get("metadata").cloned().unwrap_or(Value::Null);
                self.handle_media_offer(src, &connection_id, &sdp, &metadata)
                    .await;
            }
            Some("ANSWER") => {
                let sdp = payload
                    .pointer("/sdp/sdp")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                self.handle_media_answer(src, &connection_id, &sdp).await;
            }
            Some("CANDIDATE") => {
                if let Some(candidate) = payload.get("candidate").cloned() {
                    self.handle_media_candidate(src, &connection_id, candidate)
                        .await;
                }
            }
            _ => {}
        }
    }

    async fn handle_dc_message(&mut self, bytes: &[u8]) {
        let assembled = match binarypack::classify_frame(bytes) {
            Ok(IncomingFrame::Close) => return,
            Ok(IncomingFrame::Chunk(chunk)) => {
                let Some(full) = self.chunk_assembler.push(chunk) else {
                    return;
                };
                Some(full)
            }
            Ok(IncomingFrame::Message) => None,
            Err(_) => return,
        };
        let payload_bytes = assembled.as_deref().unwrap_or(bytes);
        let Ok(Some(message)) = binarypack::decode_network_message(payload_bytes) else {
            return;
        };
        // Sinalização direta embutida (directSignaling do Lira): o host
        // encaminha OFFER/ANSWER/CANDIDATE de mídia entre convidados.
        if message.get("__liraSignalHello").is_some() {
            return;
        }
        if message.get("__liraSignal").is_some() {
            if let Some((src, dst, inner)) = parse_embedded_signal(&message) {
                if dst == self.peer_id
                    && (src == self.host_peer_id() || self.roster.contains_key(&src))
                {
                    self.handle_media_signal(&src, &inner).await;
                }
            }
            return;
        }
        let Some(kind) = message.get("type").and_then(Value::as_str) else {
            return;
        };
        let sender_id = message
            .get("senderId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let payload = message.get("payload").cloned().unwrap_or(Value::Null);
        match kind {
            "E2EE_HANDSHAKE" => {
                if let Ok(payload) = serde_json::from_value::<HandshakePayload>(payload) {
                    if payload.from == sender_id && payload.to == self.peer_id {
                        self.handle_handshake(payload).await;
                    }
                }
            }
            "E2EE_CALL_SIGNAL" => {
                if let Ok(signal) = serde_json::from_value::<CallDtlsSignalPayload>(payload)
                    && signal.to == self.peer_id
                    && let Some(session) = self.sessions.session(&sender_id)
                    && verify_call_dtls_signal(
                        &sender_id,
                        &signal,
                        &session.remote_identity_pub,
                        now_ms(),
                    )
                    .is_ok()
                {
                    self.pending_call_dtls.insert(
                        (sender_id.clone(), signal.connection_id.clone()),
                        signal.dtls_fingerprint,
                    );
                }
            }
            "E2EE_KEY_DISTRIBUTION" => {
                if payload.get("to").and_then(Value::as_str) == Some(self.peer_id.as_str()) {
                    self.handle_key_distribution(&sender_id, &payload).await;
                }
            }
            "E2EE_DIRECT_ENVELOPE" => {
                self.handle_direct_envelope(&sender_id, &payload).await;
            }
            "E2EE_GROUP_ENVELOPE" => {
                if let Ok(envelope) = serde_json::from_value::<GroupEnvelope>(payload) {
                    let allowed_scope = envelope.scope == "room"
                        || envelope.scope.strip_prefix("zone:").is_some_and(|zone_id| {
                            self.local_position.zone_id.as_deref() == Some(zone_id)
                        });
                    if envelope.sender_id == sender_id && allowed_scope {
                        if !self.deliver_group_envelope(envelope.clone()).await {
                            let _ = self.start_handshake_with(&envelope.sender_id).await;
                            if self.pending_group.len() < 64 {
                                self.pending_group.push(envelope);
                            }
                        }
                    }
                }
            }
            "MAP_SYNC"
                if sender_id == self.host_peer_id() || self.roster.contains_key(&sender_id) =>
            {
                if let Some(map) = payload.get("mapData").filter(|map| map.is_object()) {
                    self.map_catalog = locations::MapVoiceCatalog::from_map(map);
                    self.publish_voice_areas().await;
                }
            }
            "MAP_EDIT"
                if sender_id == self.host_peer_id() || self.roster.contains_key(&sender_id) =>
            {
                if self.map_catalog.apply_map_edit(&payload) {
                    self.publish_voice_areas().await;
                }
            }
            "ROOM_LOCK_TOGGLE"
                if sender_id == self.host_peer_id() || self.roster.contains_key(&sender_id) =>
            {
                if self.map_catalog.apply_room_lock_toggle(&payload) {
                    self.publish_voice_areas().await;
                }
            }
            "PLAYER_JOIN" | "PLAYER_UPDATE" => {
                if let Some(player) = payload.get("player") {
                    let peer_id = if sender_id.is_empty() {
                        player
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string()
                    } else {
                        sender_id.clone()
                    };
                    if !peer_id.is_empty()
                        && peer_id != self.peer_id
                        && (self.roster.len() < 512 || self.roster.contains_key(&peer_id))
                    {
                        let existing = self.roster.get(&peer_id).cloned();
                        let text_field = |field: &str| {
                            player
                                .get(field)
                                .and_then(Value::as_str)
                                .filter(|value| !value.is_empty())
                                .map(str::to_string)
                        };
                        let position = locations::player_position(
                            player,
                            existing.as_ref().map(|p| &p.position),
                        );
                        let info = PlayerInfo {
                            name: player
                                .get("name")
                                .and_then(Value::as_str)
                                .map(|name| name.chars().take(64).collect())
                                .or_else(|| existing.as_ref().map(|p| p.name.clone()))
                                .unwrap_or_else(|| "Player".to_string()),
                            game_id: text_field("gameId")
                                .map(|game_id| game_id.chars().take(64).collect())
                                .or_else(|| existing.as_ref().and_then(|p| p.game_id.clone())),
                            identity_key: text_field("identityKey")
                                .or_else(|| existing.as_ref().and_then(|p| p.identity_key.clone())),
                            e2ee_version: player
                                .get("e2eeVersion")
                                .and_then(Value::as_u64)
                                .unwrap_or_else(|| existing.as_ref().map_or(0, |p| p.e2ee_version)),
                            is_host: peer_id == self.host_peer_id(),
                            position,
                            is_screen_sharing: player
                                .get("isScreenSharing")
                                .and_then(Value::as_bool)
                                .unwrap_or_else(|| {
                                    existing.as_ref().is_some_and(|p| p.is_screen_sharing)
                                }),
                            live_opt_in: player
                                .get("liveOptIn")
                                .and_then(Value::as_bool)
                                .unwrap_or_else(|| {
                                    existing.as_ref().is_some_and(|p| p.live_opt_in)
                                }),
                            peer_id: peer_id.clone(),
                        };
                        let prev_zone = existing
                            .as_ref()
                            .and_then(|player| player.position.zone_id.clone());
                        let next_zone = info.position.zone_id.clone();
                        let was_sharing = existing.as_ref().is_some_and(|p| p.is_screen_sharing);
                        let started_sharing = !was_sharing && info.is_screen_sharing;
                        let stopped_sharing = was_sharing && !info.is_screen_sharing;
                        let is_new = existing.is_none();
                        self.roster.insert(peer_id.clone(), info);
                        if prev_zone != next_zone
                            && let Some(old_zone) = prev_zone
                        {
                            let scope = format!("zone:{old_zone}");
                            self.sender_keys.unmark_peer(&peer_id);
                            self.sender_keys.clear_remote_peer_scope(&peer_id, &scope);
                            let _ = self.sender_keys.rotate_scope(&scope);
                        }
                        if stopped_sharing
                            && self.watched_screen_peer.as_deref() == Some(peer_id.as_str())
                        {
                            self.watched_screen_peer = None;
                            if let Some(call) =
                                self.media_calls.get(&(peer_id.clone(), "main".to_string()))
                                && let Some(tx) = &call.rx_watching
                            {
                                let _ = tx.send(false);
                            }
                        }
                        let roster: Vec<PlayerInfo> = self.roster.values().cloned().collect();
                        let _ = self.events.send(GuestEvent::Roster(roster)).await;
                        self.publish_voice_areas().await;
                        self.sync_live_viewers();
                        if started_sharing
                            && self
                                .media_calls
                                .get(&(peer_id.clone(), "main".to_string()))
                                .is_some_and(|call| call.connected)
                        {
                            let watching =
                                self.watched_screen_peer.as_deref() == Some(peer_id.as_str());
                            self.send_live_view(&peer_id, watching).await;
                        }
                        if is_new
                            && peer_id != self.host_peer_id()
                            && self.roster[&peer_id].e2ee_version >= 1
                            && self.peer_id < peer_id
                        {
                            let _ = self.start_handshake_with(&peer_id).await;
                        }
                        // A entrada é sempre no corredor. Só aproxime as coordenadas
                        // para voz por proximidade se o host também estiver nele.
                        if is_new
                            && peer_id == self.host_peer_id()
                            && self.local_position.zone_id.is_none()
                            && self.local_position.house_id.is_none()
                            && self.roster[&peer_id].position.zone_id.is_none()
                            && self.roster[&peer_id].position.house_id.is_none()
                        {
                            let host = self.roster[&peer_id].position.clone();
                            self.local_position.x = host.x;
                            self.local_position.y = host.y;
                            let _ = self
                                .send_dc(&network_message(
                                    "PLAYER_UPDATE",
                                    &self.peer_id.clone(),
                                    serde_json::json!({ "player": {
                                        "id": self.peer_id,
                                        "x": host.x, "y": host.y,
                                        "currentZoneId": null, "currentHouseId": null,
                                    }}),
                                    now_ms(),
                                ))
                                .await;
                            let _ = self
                                .send_dc(&network_message(
                                    "PLAYER_MOVE",
                                    &self.peer_id.clone(),
                                    serde_json::json!({
                                        "x": host.x, "y": host.y,
                                        "direction": "down", "isMoving": false,
                                    }),
                                    now_ms(),
                                ))
                                .await;
                        }
                        self.reconcile_media().await;
                    }
                }
            }
            "PLAYER_MOVE" => {
                if let Some(player) = self.roster.get_mut(&sender_id) {
                    if let Some(x) = payload.get("x").and_then(Value::as_f64) {
                        player.position.x = x;
                    }
                    if let Some(y) = payload.get("y").and_then(Value::as_f64) {
                        player.position.y = y;
                    }
                }
                self.reconcile_media().await;
            }
            "PLAYER_LEAVE" => {
                let peer_id = payload
                    .get("peerId")
                    .and_then(Value::as_str)
                    .unwrap_or(&sender_id)
                    .to_string();
                self.close_media_call(&peer_id, "main", "participante saiu")
                    .await;
                self.close_media_call(&peer_id, "live-voice", "participante saiu")
                    .await;
                self.live_viewers.remove(&peer_id);
                self.live_asking_peers.remove(&peer_id);
                if self.watched_screen_peer.as_deref() == Some(peer_id.as_str()) {
                    self.watched_screen_peer = None;
                }
                self.sync_live_viewers();
                if self.roster.remove(&peer_id).is_some() {
                    self.sessions.remove_peer(&peer_id);
                    self.ratchets.remove_session(&peer_id);
                    self.sender_keys.clear_remote_peer(&peer_id);
                    self.sender_keys.unmark_peer(&peer_id);
                    // Quem saiu não lê o futuro: rotaciona nossa Sender Key.
                    let _ = self.sender_keys.rotate_scope("room");
                    let roster: Vec<PlayerInfo> = self.roster.values().cloned().collect();
                    let _ = self.events.send(GuestEvent::Roster(roster)).await;
                    self.publish_voice_areas().await;
                }
            }
            "CHANNELS_SYNC" => {
                if sender_id == self.host_peer_id() {
                    if let Some(channels) = payload.get("channels").and_then(Value::as_array) {
                        let channels: Vec<ChannelInfo> = channels
                            .iter()
                            .take(100)
                            .filter_map(|channel| {
                                Some(ChannelInfo {
                                    id: channel.get("id")?.as_str()?.to_string(),
                                    name: channel
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .chars()
                                        .take(64)
                                        .collect(),
                                })
                            })
                            .collect();
                        let _ = self.events.send(GuestEvent::Channels(channels)).await;
                    }
                }
            }
            "HEARTBEAT" => {
                if sender_id == self.host_peer_id() {
                    let client_timestamp = message.get("timestamp").cloned().unwrap_or(Value::Null);
                    let _ = self
                        .send_dc(&network_message(
                            "HEARTBEAT_ACK",
                            &self.peer_id,
                            serde_json::json!({ "clientTimestamp": client_timestamp }),
                            now_ms(),
                        ))
                        .await;
                }
            }
            "CHAT_MESSAGE" => {
                // Texto plano só do sistema via host; resto é downgrade.
                if sender_id == self.host_peer_id() {
                    if let Some(chat) = payload.get("message") {
                        let author = chat.get("senderId").and_then(Value::as_str);
                        if author == Some("sistema") || author == Some("system") {
                            if let Some(content) = chat.get("content").and_then(Value::as_str) {
                                let _ = self
                                    .events
                                    .send(GuestEvent::System(content.chars().take(512).collect()))
                                    .await;
                            }
                        }
                    }
                }
            }
            "VERSION_INCOMPATIBLE" => {
                if sender_id == self.host_peer_id() {
                    let _ = self
                        .events
                        .send(GuestEvent::System(
                            "host considera este cliente desatualizado".to_string(),
                        ))
                        .await;
                }
            }
            "LIVE_VIEW" => {
                if !sender_id.is_empty()
                    && sender_id != self.peer_id
                    && payload.get("to").and_then(Value::as_str) == Some(self.peer_id.as_str())
                {
                    let watch = payload.get("watch").and_then(Value::as_bool) == Some(true);
                    let was_watching = self.is_peer_watching_our_live(&sender_id);
                    self.live_asking_peers.insert(sender_id.clone());
                    self.live_viewers.insert(
                        sender_id.clone(),
                        LiveViewerState {
                            watch,
                            at: Instant::now(),
                        },
                    );
                    let now_watching = self.is_peer_watching_our_live(&sender_id);
                    self.sync_live_viewers();
                    if !was_watching && now_watching && self.screen_audio.borrow().is_some() {
                        self.screen_feedback
                            .keyframes
                            .fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            // CUSTOM_ASSETS_*, INDIVIDUAL_LIBRARY, SPOTIFY_*,
            // HOST_TRANSFER etc.: cliente leve não renderiza mapa
            // nem assets; ignorar é seguro porque nada é executado.
            _ => {}
        }
    }

    async fn handle_direct_envelope(&mut self, sender_id: &str, payload: &Value) {
        let Ok(envelope) =
            serde_json::from_value::<crate::lira_compat::DirectEnvelope>(payload.clone())
        else {
            return;
        };
        if envelope.sender_id != sender_id || envelope.recipient_id != self.peer_id {
            return;
        }
        if !self.ratchets.has_session(sender_id) {
            return;
        }
        let Ok(decoded) = self.ratchets.decrypt_json(sender_id, &envelope) else {
            return;
        };
        let kind = payload
            .get("kind")
            .and_then(Value::as_str)
            .or_else(|| decoded.get("kind").and_then(Value::as_str))
            .unwrap_or_else(|| {
                if decoded.get("receipt").is_some() {
                    "dm-receipt"
                } else {
                    "dm"
                }
            });
        let game_id = self
            .roster
            .get(sender_id)
            .and_then(|player| player.game_id.clone());
        match kind {
            "dm" => {
                if let Some(ft) = decoded.get("fileTransfer") {
                    self.handle_file_transfer(sender_id, ft).await;
                    return;
                }
                if let Some(mut message) = decoded.get("message").cloned() {
                    if let Some(enc_value) = message.get("encryptedAttachment").cloned()
                        && let Ok(desc) =
                            serde_json::from_value::<EncryptedAttachmentDescriptor>(enc_value)
                        && let Ok((attachment, _)) = decrypt_attachment(&desc)
                        && let Ok(att_value) = serde_json::to_value(&attachment)
                        && let Some(obj) = message.as_object_mut()
                    {
                        obj.remove("encryptedAttachment");
                        obj.insert("attachment".to_string(), att_value);
                    }
                    let _ = self
                        .events
                        .send(GuestEvent::DirectMessage {
                            peer_id: sender_id.to_string(),
                            game_id,
                            message,
                        })
                        .await;
                }
            }
            "dm-receipt" => {
                if let Some(receipt) = decoded.get("receipt") {
                    let _ = self
                        .events
                        .send(GuestEvent::DirectReceipt {
                            peer_id: sender_id.to_string(),
                            game_id,
                            receipt: receipt.clone(),
                        })
                        .await;
                }
            }
            _ => {}
        }
    }

    async fn send_direct_envelope(
        &mut self,
        target_peer_id: &str,
        kind: &str,
        plaintext: Value,
    ) -> Result<()> {
        if !self.ratchets.has_session(target_peer_id) {
            return terr("sessão E2EE com o participante na sala ainda não está pronta");
        }
        let envelope = self
            .ratchets
            .encrypt_json(target_peer_id, &self.peer_id, target_peer_id, &plaintext)
            .map_err(|error| TransportError(format!("cifragem DM na sala: {error}")))?;
        let mut payload = serde_json::to_value(&envelope)
            .map_err(|error| TransportError(format!("serialização DM na sala: {error}")))?;
        if let Some(object) = payload.as_object_mut() {
            object.insert("kind".to_string(), Value::String(kind.to_string()));
        }
        self.send_dc(&network_message(
            "E2EE_DIRECT_ENVELOPE",
            &self.peer_id,
            payload,
            now_ms(),
        ))
        .await
    }

    async fn handle_file_transfer(&mut self, sender_id: &str, packet: &Value) {
        let Some(kind) = packet.get("type").and_then(Value::as_str) else {
            return;
        };
        let Some(file_id) = packet
            .get("fileId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 64)
        else {
            return;
        };
        let Some(request_id) = packet
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 64)
        else {
            return;
        };
        let Some(offset) = packet.get("offset").and_then(Value::as_u64) else {
            return;
        };
        if offset >= MAX_CHAT_FILE_BYTES || !offset.is_multiple_of(CHAT_FILE_CHUNK_BYTES as u64) {
            return;
        }
        match kind {
            "request" => {
                let mut chunk_b64 = None;
                if let Some(shared) = self.shared_files.get(file_id) {
                    let zone_ok = match &shared.zone_id {
                        None => true,
                        Some(zone_id) => {
                            self.local_position.zone_id.as_deref() == Some(zone_id.as_str())
                                && self.roster.get(sender_id).is_some_and(|player| {
                                    player.position.zone_id.as_deref() == Some(zone_id.as_str())
                                })
                        }
                    };
                    if zone_ok && offset < shared.size {
                        let to_read =
                            (shared.size - offset).min(CHAT_FILE_CHUNK_BYTES as u64) as usize;
                        let path = shared.path.clone();
                        if let Ok(bytes) = async {
                            use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
                            let mut file = tokio::fs::File::open(&path).await?;
                            file.seek(std::io::SeekFrom::Start(offset)).await?;
                            let mut buf = vec![0u8; to_read];
                            file.read_exact(&mut buf).await?;
                            Ok::<Vec<u8>, std::io::Error>(buf)
                        }
                        .await
                        {
                            chunk_b64 = Some(standard_b64_encode(&bytes));
                        }
                    }
                }
                let reply = match chunk_b64 {
                    Some(data) => serde_json::json!({
                        "fileTransfer": {
                            "type": "chunk",
                            "fileId": file_id,
                            "requestId": request_id,
                            "offset": offset,
                            "data": data,
                        }
                    }),
                    None => serde_json::json!({
                        "fileTransfer": {
                            "type": "missing",
                            "fileId": file_id,
                            "requestId": request_id,
                            "offset": offset,
                        }
                    }),
                };
                let _ = self.send_direct_envelope(sender_id, "dm", reply).await;
            }
            "missing" => {
                let key = (request_id.to_string(), offset);
                if let Some(pending) = self.pending_file_chunks.get(&key)
                    && pending.sender_peer_id == sender_id
                    && pending.file_id == file_id
                    && let Some(pending) = self.pending_file_chunks.remove(&key)
                {
                    let _ = pending.reply.send(terr(
                        "Arquivo indisponível. O remetente precisa estar conectado.",
                    ));
                }
            }
            "chunk" => {
                let key = (request_id.to_string(), offset);
                if let Some(pending) = self.pending_file_chunks.get(&key)
                    && pending.sender_peer_id == sender_id
                    && pending.file_id == file_id
                    && let Some(pending) = self.pending_file_chunks.remove(&key)
                {
                    let res = packet
                        .get("data")
                        .and_then(Value::as_str)
                        .ok_or_else(|| TransportError("chunk sem dados".into()))
                        .and_then(|data| {
                            standard_b64_decode(data, CHAT_FILE_CHUNK_BYTES).map_err(|_| {
                                TransportError(
                                    "O arquivo recebido está incompleto ou inválido.".into(),
                                )
                            })
                        })
                        .and_then(|bytes| {
                            if bytes.len() != pending.expected_len {
                                terr("O arquivo recebido está incompleto ou inválido.")
                            } else {
                                Ok(bytes)
                            }
                        });
                    let _ = pending.reply.send(res);
                }
            }
            _ => {}
        }
    }

    async fn flush_pending_chats(&mut self) {
        let mut still_pending = Vec::new();
        for chat in std::mem::take(&mut self.pending_chats) {
            match self
                .try_send_chat(&chat.channel_id, &chat.content, chat.file.as_ref())
                .await
            {
                Ok(true) => {
                    let _ = chat.reply.send(Ok(()));
                }
                Ok(false) => {
                    if tokio::time::Instant::now() >= chat.deadline {
                        let _ = chat.reply.send(Err(TransportError(
                            "sessões E2EE com a sala não ficaram prontas".to_string(),
                        )));
                    } else {
                        still_pending.push(chat);
                    }
                }
                Err(error) => {
                    let _ = chat.reply.send(Err(error));
                }
            }
        }
        self.pending_chats = still_pending;
    }

    /// Retorna `false` se ainda faltam sessões (chat fica pendente).
    async fn try_send_chat(
        &mut self,
        channel_id: &str,
        content: &str,
        file: Option<&OutgoingChatFile>,
    ) -> Result<bool> {
        let zone_id: Option<String> = if channel_id == "current-zone" {
            let Some(current) = self.local_position.zone_id.clone() else {
                return terr("entre em uma sala para enviar mensagens nela");
            };
            Some(current)
        } else if let Some(target_zone) = channel_id.strip_prefix("zone:") {
            if self.local_position.zone_id.as_deref() != Some(target_zone) {
                return terr("entre nessa sala para enviar mensagens nela");
            }
            Some(target_zone.to_string())
        } else {
            None
        };
        let scope = match &zone_id {
            Some(zid) => format!("zone:{zid}"),
            None => "room".to_string(),
        };
        let recipients: Vec<String> = if let Some(zid) = &zone_id {
            self.roster
                .values()
                .filter(|player| {
                    player.position.zone_id.as_deref() == Some(zid.as_str())
                        && (player.peer_id == self.host_peer_id() || player.e2ee_version >= 1)
                })
                .map(|player| player.peer_id.clone())
                .collect()
        } else {
            let mut list = vec![self.host_peer_id().to_string()];
            for player in self.roster.values() {
                if player.peer_id != self.host_peer_id() && player.e2ee_version >= 1 {
                    list.push(player.peer_id.clone());
                }
            }
            list
        };
        // Se for um arquivo grande (`fileOffer`), registra já como compartilhável
        // mesmo antes de alguém entrar ou responder.
        let mut encrypted_attachment: Option<EncryptedAttachmentDescriptor> = None;
        let mut file_offer: Option<ChatFileOffer> = None;
        if let Some(outgoing) = file {
            if outgoing.size == 0 || outgoing.size > MAX_CHAT_FILE_BYTES {
                return terr("arquivo vazio ou acima do limite de 1 GB");
            }
            if outgoing.size <= MAX_INLINE_ATTACHMENT_BYTES as u64 {
                let raw_bytes = tokio::fs::read(&outgoing.path)
                    .await
                    .map_err(|error| TransportError(format!("leitura do arquivo: {error}")))?;
                if raw_bytes.len() > MAX_INLINE_ATTACHMENT_BYTES {
                    return terr("arquivo acima do limite inline");
                }
                encrypted_attachment = Some(encrypt_attachment(
                    &outgoing.file_id,
                    &outgoing.name,
                    &outgoing.mime_type,
                    &raw_bytes,
                )?);
            } else {
                if self.shared_files.len() >= 64
                    && let Some(oldest) = self.shared_files.keys().next().cloned()
                {
                    self.shared_files.remove(&oldest);
                }
                self.shared_files.insert(
                    outgoing.file_id.clone(),
                    SharedChatFile {
                        path: outgoing.path.clone(),
                        size: outgoing.size,
                        zone_id: zone_id.clone(),
                    },
                );
                file_offer = Some(ChatFileOffer {
                    id: outgoing.file_id.clone(),
                    name: outgoing.name.clone(),
                    size: outgoing.size,
                    mime_type: outgoing.mime_type.clone(),
                });
            }
        }
        if recipients.is_empty() {
            return Ok(true);
        }
        let mut missing = false;
        for recipient in &recipients {
            if self.sessions.session(recipient).is_none() {
                missing = true;
                let _ = self.start_handshake_with(recipient).await;
            }
        }
        if missing {
            return Ok(false);
        }
        for recipient in &recipients {
            if self.sender_keys.needs_distribution(&scope, recipient) {
                let distribution = self.sender_keys.export_distribution(
                    &scope,
                    &self.peer_id,
                    &self.config.identity,
                )?;
                let epoch = distribution.epoch;
                let envelope = self.ratchets.encrypt_json(
                    recipient,
                    &self.peer_id,
                    recipient,
                    &serde_json::to_value(&distribution)
                        .map_err(|_| TransportError("distribuição".to_string()))?,
                )?;
                self.send_dc(&network_message(
                    "E2EE_KEY_DISTRIBUTION",
                    &self.peer_id,
                    serde_json::json!({
                        "to": recipient,
                        "scope": scope,
                        "epoch": epoch,
                        "envelope": envelope,
                    }),
                    now_ms(),
                ))
                .await?;
                self.sender_keys.mark_distributed(&scope, recipient);
            }
        }
        let attachment_digest = encrypted_attachment
            .as_ref()
            .map(|att| att.digest_b64.clone());
        let payload = build_group_chat_payload_with_options(
            &self.peer_id,
            &self.config.name,
            channel_id,
            zone_id.as_deref(),
            content,
            now_ms(),
            file.and_then(|f| f.message_id.as_deref()),
            encrypted_attachment.as_ref(),
            file_offer.as_ref(),
        )?;
        let envelope = self.sender_keys.encrypt_group_json_with_digest(
            &scope,
            &self.peer_id,
            &self.config.identity,
            &payload,
            attachment_digest.as_deref(),
        )?;
        self.send_dc(&network_message(
            "E2EE_GROUP_ENVELOPE",
            &self.peer_id,
            serde_json::to_value(envelope)
                .map_err(|_| TransportError("envelope de grupo".to_string()))?,
            now_ms(),
        ))
        .await?;
        Ok(true)
    }

    async fn send_media_signal(&self, signal: &Value) -> Result<()> {
        send_media_signal_route(
            &self.channel,
            &self.next_peer_data_id,
            &self.ws_sender,
            &self.peer_id,
            signal,
        )
        .await
    }

    async fn flush_media_candidates(&self, peer_id: &str, kind: &str) {
        let Some(call) = self
            .media_calls
            .get(&(peer_id.to_string(), kind.to_string()))
        else {
            return;
        };
        let connection_id = call.connection_id.clone();
        let held = call.candidate_gate.lock().await.take().unwrap_or_default();
        for candidate in held {
            let _ = self
                .send_media_signal(&media_candidate_signal(peer_id, &connection_id, candidate))
                .await;
        }
    }

    async fn close_media_call(&mut self, peer_id: &str, kind: &str, reason: &str) {
        if let Some(call) = self
            .media_calls
            .remove(&(peer_id.to_string(), kind.to_string()))
        {
            if kind == "main" && self.watched_screen_peer.as_deref() == Some(peer_id) {
                self.watched_screen_peer = None;
            }
            self.screen_feedback.remove(&call.connection_id);
            call.shutdown().await;
            self.sync_live_viewers();
            let _ = self
                .events
                .send(GuestEvent::MediaClosed {
                    peer_id: peer_id.to_string(),
                    kind: kind.to_string(),
                    reason: reason.to_string(),
                })
                .await;
        }
    }

    /// Cria a PeerConnection de mídia (áudio sempre; vídeo na chamada
    /// principal) com trilhas de envio e recepção ligadas.
    async fn send_call_dtls_signal(
        &self,
        peer_id: &str,
        connection_id: &str,
        kind: &str,
        local_sdp: &str,
    ) {
        let Some(local_dtls) = dtls_fingerprint_from_sdp(local_sdp) else {
            return;
        };
        let ts = now_ms();
        let payload = sign_call_dtls_signal(
            &self.config.identity,
            &self.peer_id,
            peer_id,
            connection_id,
            &local_dtls,
            kind,
            ts,
        );
        if let Ok(value) = serde_json::to_value(payload) {
            let _ = self
                .send_dc(&network_message(
                    "E2EE_CALL_SIGNAL",
                    &self.peer_id,
                    value,
                    ts,
                ))
                .await;
        }
    }

    async fn create_media_call(
        &mut self,
        peer_id: &str,
        kind: &str,
        outgoing: bool,
        connection_id: String,
        e2ee_media: bool,
    ) -> Result<()> {
        let sframe = if e2ee_media {
            self.sframe_contexts.get(peer_id).cloned()
        } else {
            None
        };
        let effective_e2ee = sframe.is_some();
        let api = media_api()?;
        let pc = Arc::new(
            api.new_peer_connection(rtc_configuration(
                &self.ice_servers,
                self.config.ice_relay_only,
            ))
            .await
            .map_err(|error| TransportError(error.to_string()))?,
        );
        let stream_id = "lira-clean".to_string();
        let audio_track = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: "audio/opus".to_string(),
                clock_rate: 48000,
                channels: 2,
                sdp_fmtp_line: "minptime=10;useinbandfec=1".to_string(),
                rtcp_feedback: vec![],
            },
            format!("audio-{connection_id}"),
            stream_id.clone(),
        ));
        pc.add_track(audio_track.clone())
            .await
            .map_err(|error| TransportError(error.to_string()))?;
        let tx_watching_since: Arc<std::sync::Mutex<Option<Instant>>> = Arc::default();
        let (rx_watching_tx, rx_watching_rx) = if kind == "main" {
            let initial = self.watched_screen_peer.as_deref() == Some(peer_id);
            let (tx, rx) = watch::channel(initial);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let (rx_pli_tx, rx_pli_rx) = if kind == "main" {
            let (tx, rx) = watch::channel(0_u64);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let (tx_live_audio_tx, tx_live_audio_rx) = if kind == "main" {
            let initial = self.is_peer_watching_our_live(peer_id);
            let (tx, rx) = watch::channel(initial);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let mut video_feedback_task = None;
        let video_track = if kind == "main" {
            let track = Arc::new(TrackLocalStaticSample::new(
                RTCRtpCodecCapability {
                    mime_type: "video/H264".to_string(),
                    clock_rate: 90000,
                    channels: 0,
                    sdp_fmtp_line: H264_FMTP.to_string(),
                    rtcp_feedback: vec![],
                },
                format!("video-{connection_id}"),
                stream_id,
            ));
            let sender = pc
                .add_track(track.clone())
                .await
                .map_err(|error| TransportError(error.to_string()))?;
            let feedback = self.screen_feedback.clone();
            let connection = connection_id.clone();
            let watching_since = tx_watching_since.clone();
            video_feedback_task = Some(tokio::spawn(async move {
                let mut last_keyframe = None::<Instant>;
                while let Ok((packets, _)) = sender.read_rtcp().await {
                    let active_since = watching_since.lock().ok().and_then(|guard| *guard);
                    for packet in packets {
                        if let Some(remb) = packet.as_any().downcast_ref::<ReceiverEstimatedMaximumBitrate>() {
                            // Só aceite REMB de quem está assistindo à live há pelo menos
                            // `SCREEN_REMB_HOLD` (espelhando `SCREEN_START_HOLD_MS` do Lira):
                            // evita que o REMB inicial baixo (~300 kbps) estrangule o encoder.
                            if active_since.is_some_and(|since| since.elapsed() >= SCREEN_REMB_HOLD) {
                                feedback.report(&connection, remb.bitrate);
                            }
                        } else if (packet.as_any().is::<PictureLossIndication>()
                            || packet.as_any().is::<webrtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest>())
                            && active_since.is_some()
                            && last_keyframe.is_none_or(|at| at.elapsed() >= VIDEO_PLI_THROTTLE)
                        {
                            last_keyframe = Some(Instant::now());
                            feedback.keyframes.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                feedback.remove(&connection);
            }));
            Some(track)
        } else {
            None
        };

        // Trickle ICE com gate até o OFFER/ANSWER sair (o PeerJS descarta
        // CANDIDATE de conexão desconhecida).
        let candidate_gate: Arc<Mutex<Option<Vec<Value>>>> = Arc::new(Mutex::new(Some(Vec::new())));
        {
            let channel = self.channel.clone();
            let next_data_id = self.next_peer_data_id.clone();
            let ws_sender = self.ws_sender.clone();
            let src = self.peer_id.clone();
            let dst = peer_id.to_string();
            let connection_id = connection_id.clone();
            let candidate_gate = candidate_gate.clone();
            pc.on_ice_candidate(Box::new(move |candidate| {
                let channel = channel.clone();
                let next_data_id = next_data_id.clone();
                let ws_sender = ws_sender.clone();
                let src = src.clone();
                let dst = dst.clone();
                let connection_id = connection_id.clone();
                let candidate_gate = candidate_gate.clone();
                Box::pin(async move {
                    if let Some(candidate) = candidate {
                        if let Ok(mut init) = candidate.to_json() {
                            if init.sdp_mid.as_deref() == Some("") {
                                init.sdp_mid = Some("0".to_string());
                            }
                            if let Ok(value) = serde_json::to_value(&init) {
                                let queued = {
                                    let mut gate = candidate_gate.lock().await;
                                    match gate.as_mut() {
                                        Some(queue) => {
                                            if queue.len() < 64 {
                                                queue.push(value.clone());
                                            }
                                            true
                                        }
                                        None => false,
                                    }
                                };
                                if !queued {
                                    let _ = send_media_signal_route(
                                        &channel,
                                        &next_data_id,
                                        &ws_sender,
                                        &src,
                                        &media_candidate_signal(&dst, &connection_id, value),
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                })
            }));
        }
        {
            let events = self.events.clone();
            let peer_id = peer_id.to_string();
            let call_kind = kind.to_string();
            let sframe = sframe.clone();
            let emit_video_frames = self.config.media.emit_video_frames;
            let emit_voice_pcm = self.config.media.emit_voice_pcm;
            let pc_for_rtcp = pc.clone();
            let rx_watching = rx_watching_rx.clone();
            let rx_pli = rx_pli_rx.clone();
            pc.on_track(Box::new(move |track, _receiver, _transceiver| {
                let codec = track.codec().capability.mime_type.to_ascii_lowercase();
                // RTX/RED/ULPFEC não são mídia exibível; drena sem stats.
                if !codec.ends_with("/rtx")
                    && !codec.ends_with("/red")
                    && !codec.ends_with("/ulpfec")
                {
                    spawn_media_receiver(
                        pc_for_rtcp.clone(),
                        track,
                        peer_id.clone(),
                        call_kind.clone(),
                        sframe.clone(),
                        events.clone(),
                        emit_video_frames,
                        emit_voice_pcm,
                        rx_watching.clone(),
                        rx_pli.clone(),
                    );
                }
                Box::pin(async {})
            }));
        }
        {
            let internal = self.media_internal_tx.clone();
            let peer_id = peer_id.to_string();
            let kind = kind.to_string();
            let connection_id = connection_id.clone();
            pc.on_peer_connection_state_change(Box::new(move |state| {
                let internal = internal.clone();
                let peer_id = peer_id.clone();
                let kind = kind.clone();
                let connection_id = connection_id.clone();
                Box::pin(async move {
                    match state {
                        RTCPeerConnectionState::Connected => {
                            let _ = internal
                                .send(MediaInternal::Connected {
                                    peer_id,
                                    kind,
                                    connection_id,
                                })
                                .await;
                        }
                        RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                            let _ = internal
                                .send(MediaInternal::Closed {
                                    peer_id,
                                    kind,
                                    connection_id,
                                    reason: format!("WebRTC {state}"),
                                })
                                .await;
                        }
                        _ => {}
                    }
                })
            }));
        }

        let mut tasks = Vec::new();
        tasks.extend(video_feedback_task);
        let voice_pcm = self.config.media.voice_pcm.clone();
        let screen_audio =
            (kind == "main" && voice_pcm.is_some()).then(|| self.screen_audio.subscribe());
        tasks.push(spawn_audio_sender(
            audio_track,
            self.config.media.voice_tone_hz,
            voice_pcm,
            sframe.clone(),
            screen_audio,
            tx_live_audio_rx,
        ));
        if kind == "main" && self.config.media.screen_test {
            if let Some(track) = &video_track {
                tasks.push(spawn_screen_test_sender(
                    track.clone(),
                    self.events.clone(),
                    sframe.clone(),
                ));
            }
        }
        self.media_calls.insert(
            (peer_id.to_string(), kind.to_string()),
            MediaCall {
                connection_id,
                outgoing,
                e2ee_media: effective_e2ee,
                sframe,
                pc,
                video_track,
                rx_watching: rx_watching_tx,
                rx_pli: rx_pli_tx,
                tx_live_audio_gate: tx_live_audio_tx,
                tx_watching_since,
                created: tokio::time::Instant::now(),
                connected: false,
                remote_set: false,
                queued_candidates: Vec::new(),
                candidate_gate,
                tasks,
            },
        );
        self.sync_live_viewers();
        Ok(())
    }

    async fn dial_media(&mut self, peer_id: &str) -> Result<()> {
        self.dial_media_kind(peer_id, "main").await
    }

    /// Disca a chamada auxiliar `live-voice`, que carrega o microfone
    /// enquanto a tela viaja no `main` (mesmo esquema do Lira).
    async fn dial_live_voice(&mut self, peer_id: &str) {
        if self
            .media_calls
            .contains_key(&(peer_id.to_string(), "live-voice".to_string()))
        {
            return;
        }
        if let Err(error) = self.dial_media_kind(peer_id, "live-voice").await {
            let _ = self
                .events
                .send(GuestEvent::System(format!(
                    "chamada de voz da live com {peer_id} falhou: {error}"
                )))
                .await;
        }
    }

    async fn dial_media_kind(&mut self, peer_id: &str, kind: &str) -> Result<()> {
        let connection_id = format!("mc_{}", random_uuid_v4()?.replace('-', ""));
        let e2ee_media = self.sframe_contexts.contains_key(peer_id);
        self.create_media_call(peer_id, kind, true, connection_id.clone(), e2ee_media)
            .await?;
        let result = async {
            let pc = self
                .media_calls
                .get(&(peer_id.to_string(), kind.to_string()))
                .map(|call| call.pc.clone())
                .ok_or_else(|| TransportError("chamada de mídia sumiu".to_string()))?;
            let offer = pc
                .create_offer(None)
                .await
                .map_err(|error| TransportError(error.to_string()))?;
            // webrtc-rs recusa set_local_description com SDP alterado
            // (ErrSDPDoesNotMatchOffer); o transform do Lira vai só no
            // SDP enviado ao par, como o sdpTransform do PeerJS.
            let local_sdp_raw = offer.sdp.clone();
            let sdp = lira_media_sdp(&offer.sdp);
            pc.set_local_description(offer)
                .await
                .map_err(|error| TransportError(error.to_string()))?;
            self.send_media_signal(&media_offer_signal_with_options(
                peer_id,
                &connection_id,
                &sdp,
                kind,
                e2ee_media,
            ))
            .await?;
            if e2ee_media {
                self.send_call_dtls_signal(peer_id, &connection_id, kind, &local_sdp_raw)
                    .await;
            }
            Ok(())
        }
        .await;
        match result {
            Ok(()) => {
                self.flush_media_candidates(peer_id, kind).await;
                Ok(())
            }
            Err(error) => {
                self.close_media_call(peer_id, kind, &format!("falha ao discar: {error}"))
                    .await;
                Err(error)
            }
        }
    }

    async fn handle_media_offer(
        &mut self,
        src: &str,
        connection_id: &str,
        sdp: &str,
        metadata: &Value,
    ) {
        if !self.config.media.enabled || !self.joined {
            return;
        }
        if !self.roster.get(src).is_some_and(|player| {
            call_eligible(
                &self.local_position,
                &player.position,
                self.media_calls.keys().any(|(id, _)| id == src),
            )
        }) {
            return;
        }
        let kind = metadata
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("main")
            .to_string();
        if kind != "main" && kind != "live-voice" {
            return;
        }
        let requested_e2ee = metadata.get("e2eeMedia").and_then(Value::as_bool);
        let has_sframe = self.sframe_contexts.contains_key(src);
        // Se o par exigiu e2eeMedia=true antes de concluirmos o handshake E2EE
        // com ele, inicia o handshake e aguarda a reconciliação (sem downgrade).
        if requested_e2ee == Some(true) && !has_sframe {
            if self.sessions.session(src).is_none() {
                let _ = self.start_handshake_with(src).await;
            }
            return;
        }
        let e2ee_media = requested_e2ee != Some(false) && has_sframe;
        let key = (src.to_string(), kind.clone());
        if let Some(existing) = self.media_calls.get(&key) {
            if existing.connection_id == connection_id {
                return; // duplicada (PeerServer + embutida)
            }
            if kind == "main" && drop_incoming_for_glare(&self.peer_id, src, existing.outgoing) {
                return;
            }
            self.close_media_call(src, &kind, "substituída por nova chamada")
                .await;
        }
        let result: Result<()> = async {
            self.create_media_call(src, &kind, false, connection_id.to_string(), e2ee_media)
                .await?;
            let pc = self
                .media_calls
                .get(&key)
                .map(|call| call.pc.clone())
                .ok_or_else(|| TransportError("chamada de mídia sumiu".to_string()))?;
            let offer = RTCSessionDescription::offer(sdp.to_string())
                .map_err(|error| TransportError(error.to_string()))?;
            pc.set_remote_description(offer)
                .await
                .map_err(|error| TransportError(error.to_string()))?;
            if let Some(call) = self.media_calls.get_mut(&key) {
                call.remote_set = true;
            }
            self.apply_pending_media_candidates(src, &kind).await;
            let answer = pc
                .create_answer(None)
                .await
                .map_err(|error| TransportError(error.to_string()))?;
            let local_sdp_raw = answer.sdp.clone();
            let answer_sdp = lira_media_sdp(&answer.sdp);
            pc.set_local_description(answer)
                .await
                .map_err(|error| TransportError(error.to_string()))?;
            self.send_media_signal(&media_answer_signal(src, connection_id, &answer_sdp))
                .await?;
            if e2ee_media {
                self.send_call_dtls_signal(src, connection_id, &kind, &local_sdp_raw)
                    .await;
            }
            Ok(())
        }
        .await;
        match result {
            Ok(()) => self.flush_media_candidates(src, &kind).await,
            Err(error) => {
                self.close_media_call(src, &kind, &format!("falha ao atender: {error}"))
                    .await;
            }
        }
    }

    async fn apply_pending_media_candidates(&mut self, peer_id: &str, kind: &str) {
        let key = (peer_id.to_string(), kind.to_string());
        let Some(call) = self.media_calls.get_mut(&key) else {
            return;
        };
        let connection_id = call.connection_id.clone();
        let mut candidates = std::mem::take(&mut call.queued_candidates);
        if let Some(pending) = self.pending_media_candidates.remove(&connection_id) {
            candidates.extend(pending);
        }
        let pc = call.pc.clone();
        for candidate in candidates {
            if let Ok(init) = serde_json::from_value::<RTCIceCandidateInit>(candidate) {
                let _ = pc.add_ice_candidate(init).await;
            }
        }
    }

    async fn handle_media_answer(&mut self, src: &str, connection_id: &str, sdp: &str) {
        let key = self
            .media_calls
            .iter()
            .find(|((peer, _), call)| peer == src && call.connection_id == connection_id)
            .map(|(key, _)| key.clone());
        let Some(key) = key else {
            return;
        };
        if self
            .media_calls
            .get(&key)
            .is_some_and(|call| call.remote_set)
        {
            return;
        }
        let pc = match self.media_calls.get(&key) {
            Some(call) => call.pc.clone(),
            None => return,
        };
        let answer = match RTCSessionDescription::answer(sdp.to_string()) {
            Ok(answer) => answer,
            Err(_) => return,
        };
        if pc.set_remote_description(answer).await.is_ok() {
            if let Some(call) = self.media_calls.get_mut(&key) {
                call.remote_set = true;
            }
            let (peer_id, kind) = key;
            self.apply_pending_media_candidates(&peer_id, &kind).await;
        }
    }

    async fn handle_media_candidate(&mut self, src: &str, connection_id: &str, candidate: Value) {
        let key = self
            .media_calls
            .iter()
            .find(|((peer, _), call)| peer == src && call.connection_id == connection_id)
            .map(|(key, _)| key.clone());
        match key {
            Some(key) => {
                let (pc, remote_set) = match self.media_calls.get(&key) {
                    Some(call) => (call.pc.clone(), call.remote_set),
                    None => return,
                };
                if remote_set {
                    if let Ok(init) = serde_json::from_value::<RTCIceCandidateInit>(candidate) {
                        let _ = pc.add_ice_candidate(init).await;
                    }
                } else if let Some(call) = self.media_calls.get_mut(&key) {
                    if call.queued_candidates.len() < 64 {
                        call.queued_candidates.push(candidate);
                    }
                }
            }
            None => {
                // CANDIDATE antes do OFFER (trickle): guarda como o
                // lost-messages do PeerJS.
                if self.pending_media_candidates.len() <= 64 {
                    let pending = self
                        .pending_media_candidates
                        .entry(connection_id.to_string())
                        .or_default();
                    if pending.len() < 64 {
                        pending.push(candidate);
                    }
                }
            }
        }
    }

    /// A mudança de ambiente encerra mídia nos dois sentidos, inclusive live-voice.
    async fn reconcile_media(&mut self) {
        if !self.config.media.enabled || !self.joined {
            return;
        }
        let local = self.local_position.clone();
        let mut to_close = Vec::new();
        for ((peer_id, kind), call) in &self.media_calls {
            let eligible = self
                .roster
                .get(peer_id)
                .is_some_and(|player| call_eligible(&local, &player.position, true));
            let negotiating_too_long =
                !call.connected && call.created.elapsed() > Duration::from_secs(20);
            if !eligible || negotiating_too_long {
                to_close.push((peer_id.clone(), kind.clone(), eligible));
            }
        }
        for (peer_id, kind, eligible) in to_close {
            self.close_media_call(&peer_id, &kind, "inelegível ou negociação expirada")
                .await;
            if !eligible {
                self.media_attempts.remove(&peer_id);
                continue;
            }
            self.media_attempts.insert(
                peer_id,
                (1, tokio::time::Instant::now() + Duration::from_secs(5)),
            );
        }
        let now = tokio::time::Instant::now();
        let targets: Vec<String> = self
            .roster
            .values()
            .filter(|player| {
                call_eligible(&local, &player.position, false)
                    && !self
                        .media_calls
                        .contains_key(&(player.peer_id.clone(), "main".to_string()))
                    && self
                        .media_attempts
                        .get(&player.peer_id)
                        .is_none_or(|(attempts, next)| *attempts < 20 && now >= *next)
            })
            .map(|player| player.peer_id.clone())
            .collect();
        for peer_id in targets {
            match self.dial_media(&peer_id).await {
                Ok(()) => {
                    self.media_attempts.remove(&peer_id);
                }
                Err(_) => {
                    let attempts = self
                        .media_attempts
                        .get(&peer_id)
                        .map(|(attempts, _)| *attempts)
                        .unwrap_or(0)
                        + 1;
                    let backoff = Duration::from_secs((5 * u64::from(attempts)).min(30));
                    self.media_attempts
                        .insert(peer_id, (attempts, now + backoff));
                }
            }
        }
    }

    /// Declara estado de mídia (tom/tela) via PLAYER_UPDATE parcial,
    /// como o Lira faz ao desmutar/compartilhar.
    async fn announce_media_state(&mut self) {
        if self.media_announced || !self.joined {
            return;
        }
        if self.config.media.voice_tone_hz.is_none() && !self.config.media.screen_test {
            return;
        }
        self.media_announced = true;
        let player = serde_json::json!({
            "id": self.peer_id,
            "isMuted": self.config.media.is_muted(),
            "isCameraOff": !self.config.media.screen_test,
            "isScreenSharing": self.config.media.screen_test,
            "liveOptIn": true,
        });
        let _ = self
            .send_dc(&network_message(
                "PLAYER_UPDATE",
                &self.peer_id,
                serde_json::json!({ "player": player }),
                now_ms(),
            ))
            .await;
    }

    fn is_peer_watching_our_live(&self, peer_id: &str) -> bool {
        if let Some(req) = self.live_viewers.get(peer_id) {
            return req.watch && req.at.elapsed() <= LIVE_VIEW_TTL;
        }
        let opt_in = self.live_asking_peers.contains(peer_id)
            || self
                .roster
                .get(peer_id)
                .is_some_and(|player| player.live_opt_in);
        !opt_in
    }

    fn sync_live_viewers(&mut self) {
        let sharing = self.screen_audio.borrow().is_some();
        let mut any_viewer = self.local_camera;
        for ((peer_id, kind), call) in &self.media_calls {
            if kind != "main" {
                continue;
            }
            let watching = sharing && call.connected && self.is_peer_watching_our_live(peer_id);
            if watching {
                any_viewer = true;
            }
            if let Some(tx) = &call.tx_live_audio_gate {
                tx.send_if_modified(|current| {
                    if *current != watching {
                        *current = watching;
                        true
                    } else {
                        false
                    }
                });
            }
            if let Ok(mut since) = call.tx_watching_since.lock() {
                if watching || self.local_camera {
                    if since.is_none() {
                        *since = Some(Instant::now());
                    }
                } else {
                    *since = None;
                    self.screen_feedback.remove(&call.connection_id);
                }
            }
        }
        self.screen_feedback
            .watching
            .store(any_viewer, Ordering::Relaxed);
    }

    async fn send_live_view(&self, sharer_id: &str, watch: bool) {
        if !self.joined || sharer_id.is_empty() || sharer_id == self.peer_id {
            return;
        }
        let _ = self
            .send_dc(&network_message(
                "LIVE_VIEW",
                &self.peer_id,
                serde_json::json!({
                    "to": sharer_id,
                    "watch": watch,
                    "h": if watch { 1080 } else { 0 },
                }),
                now_ms(),
            ))
            .await;
    }

    async fn refresh_live_views(&self) {
        let sharers: Vec<(String, bool)> = self
            .roster
            .iter()
            .filter(|(peer_id, player)| {
                player.is_screen_sharing
                    && self
                        .media_calls
                        .get(&((*peer_id).clone(), "main".to_string()))
                        .is_some_and(|call| call.connected)
            })
            .map(|(peer_id, _)| {
                let watching = self.watched_screen_peer.as_deref() == Some(peer_id.as_str());
                (peer_id.clone(), watching)
            })
            .collect();
        for (sharer, watching) in sharers {
            self.send_live_view(&sharer, watching).await;
        }
    }

    async fn set_watch_screen(&mut self, target: Option<String>) {
        let target = target.filter(|id| !id.is_empty() && id != &self.peer_id);
        if self.watched_screen_peer == target {
            if let Some(peer_id) = &target {
                if let Some(call) = self.media_calls.get(&(peer_id.clone(), "main".to_string()))
                    && let Some(tx) = &call.rx_watching
                {
                    let _ = tx.send(true);
                }
                self.send_live_view(peer_id, true).await;
            }
            return;
        }
        if let Some(previous) = self.watched_screen_peer.take() {
            if let Some(call) = self
                .media_calls
                .get(&(previous.clone(), "main".to_string()))
                && let Some(tx) = &call.rx_watching
            {
                let _ = tx.send(false);
            }
            if self
                .roster
                .get(&previous)
                .is_some_and(|player| player.is_screen_sharing)
            {
                self.send_live_view(&previous, false).await;
            }
        }
        if let Some(peer_id) = target {
            self.watched_screen_peer = Some(peer_id.clone());
            if let Some(call) = self.media_calls.get(&(peer_id.clone(), "main".to_string()))
                && let Some(tx) = &call.rx_watching
            {
                let _ = tx.send(true);
            }
            self.send_live_view(&peer_id, true).await;
        }
    }

    async fn send_encoded_screen_frame(&self, frame: EncodedVideoFrame) {
        let sharing = self.screen_audio.borrow().is_some();
        for ((peer_id, kind), call) in &self.media_calls {
            if kind != "main" {
                continue;
            }
            if sharing && !self.is_peer_watching_our_live(peer_id) {
                continue;
            }
            if let Some(track) = &call.video_track {
                let payload = if let Some(ctx) = &call.sframe {
                    let normalized = normalize_h264_prefix_start_codes(&frame.data);
                    let Ok(mut guard) = ctx.lock() else {
                        continue;
                    };
                    let Ok(encrypted) =
                        guard.encrypt_frame(&normalized, SFrameMediaKind::Video, frame.keyframe)
                    else {
                        continue;
                    };
                    encrypted
                } else {
                    frame.data.clone()
                };
                let sample = Sample {
                    data: Bytes::from(payload),
                    duration: frame.duration,
                    ..Default::default()
                };
                let _ = track.write_sample(&sample).await;
            }
        }
    }

    async fn run(
        mut self,
        mut ws_incoming: mpsc::Receiver<String>,
        mut dc_incoming: mpsc::Receiver<Vec<u8>>,
        mut closed: mpsc::Receiver<String>,
        mut commands: mpsc::Receiver<Command>,
        mut video_frames: mpsc::Receiver<EncodedVideoFrame>,
        mut media_internal: mpsc::Receiver<MediaInternal>,
    ) {
        // Registra o link de sinalização direta no host (sem o hello, o
        // host descarta sinais embutidos e não encaminha os nossos).
        let _ = self
            .send_dc(&serde_json::json!({ "__liraSignalHello": 1 }))
            .await;
        // Handshake com o host antes de qualquer PLAYER_JOIN.
        if let Err(error) = self
            .start_handshake_with(&self.host_peer_id().to_string())
            .await
        {
            if let Some(ready) = self.ready.take() {
                let _ = ready.send(Err(error));
            }
            return;
        }
        let mut heartbeat = tokio::time::interval(Duration::from_secs(3));
        let mut live_view_refresh = tokio::time::interval(LIVE_VIEW_REFRESH_INTERVAL);
        let mut ws_heartbeat = tokio::time::interval(Duration::from_secs(20));
        loop {
            tokio::select! {
                Some(text) = ws_incoming.recv() => {
                    match parse_peer_signal(&text) {
                        Ok(PeerSignal::Offer { src, connection_id, connection_type, sdp, metadata, .. })
                            if connection_type == "media" => {
                            self.handle_media_offer(&src, &connection_id, &sdp, &metadata).await;
                        }
                        Ok(PeerSignal::Answer { src, connection_id, connection_type, sdp })
                            if connection_type == "media" => {
                            self.handle_media_answer(&src, &connection_id, &sdp).await;
                        }
                        Ok(PeerSignal::Candidate { src, connection_id, connection_type, candidate })
                            if connection_type == "media" => {
                            self.handle_media_candidate(&src, &connection_id, candidate).await;
                        }
                        Ok(PeerSignal::Candidate { src, connection_id, candidate, .. })
                            if src == self.host_peer_id() && connection_id == self.connection_id => {
                            if let Ok(init) = serde_json::from_value::<RTCIceCandidateInit>(candidate) {
                                let _ = self.peer.add_ice_candidate(init).await;
                            }
                        }
                        Ok(PeerSignal::Leave { src }) | Ok(PeerSignal::Expire { src })
                            if src == self.host_peer_id() => {
                            let _ = self.events.send(GuestEvent::Closed("host saiu".to_string())).await;
                            break;
                        }
                        Ok(PeerSignal::Leave { src }) => {
                            self.close_media_call(&src, "main", "par saiu do PeerServer").await;
                            self.close_media_call(&src, "live-voice", "par saiu do PeerServer").await;
                        }
                        _ => {}
                    }
                }
                Some(internal) = media_internal.recv() => {
                    match internal {
                        MediaInternal::Connected { peer_id, kind, connection_id } => {
                            let key = (peer_id.clone(), kind.clone());
                            if let Some(call) = self.media_calls.get_mut(&key) {
                                if call.connection_id == connection_id && !call.connected {
                                    call.connected = true;
                                    if kind == "main" {
                                        self.screen_feedback.keyframes.fetch_add(1, Ordering::Relaxed);
                                    }
                                    self.media_attempts.remove(&peer_id);
                                    let direction = if call.outgoing { "out" } else { "in" };
                                    let peer_is_sharing = kind == "main"
                                        && self
                                            .roster
                                            .get(&peer_id)
                                            .is_some_and(|player| player.is_screen_sharing);
                                    let watch_peer = peer_id.clone();
                                    let e2ee_media = call.e2ee_media;
                                    let _ = self.events.send(GuestEvent::MediaConnected {
                                        peer_id,
                                        kind,
                                        direction: direction.to_string(),
                                        e2ee_media,
                                    }).await;
                                    self.sync_live_viewers();
                                    let needs_voice = key.1 == "main" && self.screen_audio.borrow().is_some()
                                        && self.config.media.voice_pcm.is_some();
                                    if needs_voice {
                                        self.dial_live_voice(&watch_peer).await;
                                    }
                                    if peer_is_sharing {
                                        let watching =
                                            self.watched_screen_peer.as_deref() == Some(watch_peer.as_str());
                                        self.send_live_view(&watch_peer, watching).await;
                                    }
                                }
                            }
                        }
                        MediaInternal::Closed { peer_id, kind, connection_id, reason } => {
                            let key = (peer_id.clone(), kind.clone());
                            let current = self.media_calls.get(&key)
                                .is_some_and(|call| call.connection_id == connection_id);
                            if current {
                                self.close_media_call(&peer_id, &kind, &reason).await;
                                let attempts = self.media_attempts.get(&peer_id)
                                    .map(|(attempts, _)| *attempts).unwrap_or(0) + 1;
                                self.media_attempts.insert(peer_id, (
                                    attempts,
                                    tokio::time::Instant::now() + Duration::from_secs(5),
                                ));
                            }
                        }
                    }
                }
                Some(bytes) = dc_incoming.recv() => {
                    self.handle_dc_message(&bytes).await;
                }
                Some(reason) = closed.recv() => {
                    let _ = self.events.send(GuestEvent::Closed(reason)).await;
                    break;
                }
                Some(frame) = video_frames.recv() => {
                    self.send_encoded_screen_frame(frame).await;
                }
                Some(command) = commands.recv() => {
                    match command {
                        Command::SelectVoiceArea { zone_id, house_id } => {
                            self.select_voice_area(zone_id, house_id).await;
                        }
                        Command::TeleportToPeer(peer_id) => {
                            self.teleport_to_peer(&peer_id).await;
                        }
                        Command::SendChat { channel_id, content, file, reply } => {
                            self.pending_chats.push(PendingChat {
                                channel_id,
                                content,
                                file,
                                reply,
                                deadline: tokio::time::Instant::now() + Duration::from_secs(10),
                            });
                            self.flush_pending_chats().await;
                        }
                        Command::RequestChatFileChunk {
                            sender_peer_id,
                            file_id,
                            request_id,
                            offset,
                            expected_len,
                            reply,
                        } => {
                            if !self.ratchets.has_session(&sender_peer_id) {
                                let _ = self.start_handshake_with(&sender_peer_id).await;
                                let _ = reply.send(terr(
                                    "Sessão E2EE com o remetente não está pronta para baixar o arquivo.",
                                ));
                                continue;
                            }
                            let key = (request_id.clone(), offset);
                            self.pending_file_chunks.insert(
                                key.clone(),
                                PendingFileChunk {
                                    sender_peer_id: sender_peer_id.clone(),
                                    file_id: file_id.clone(),
                                    expected_len,
                                    reply,
                                },
                            );
                            let packet = serde_json::json!({
                                "fileTransfer": {
                                    "type": "request",
                                    "fileId": file_id,
                                    "requestId": request_id,
                                    "offset": offset,
                                }
                            });
                            if let Err(error) =
                                self.send_direct_envelope(&sender_peer_id, "dm", packet).await
                                && let Some(pending) = self.pending_file_chunks.remove(&key)
                            {
                                let _ = pending.reply.send(Err(error));
                            }
                        }
                        Command::SendDirectMessage { peer_id, message, reply } => {
                            let res = self
                                .send_direct_envelope(
                                    &peer_id,
                                    "dm",
                                    serde_json::json!({ "kind": "dm", "message": message }),
                                )
                                .await;
                            let _ = reply.send(res);
                        }
                        Command::SendDirectReceipt { peer_id, receipt } => {
                            let _ = self
                                .send_direct_envelope(
                                    &peer_id,
                                    "dm-receipt",
                                    serde_json::json!({ "kind": "dm-receipt", "receipt": receipt }),
                                )
                                .await;
                        }
                        Command::WatchScreen(peer_id) => {
                            self.set_watch_screen(peer_id).await;
                        }
                        Command::RequestVideoKeyframe(peer_id) => {
                            if let Some(call) = self.media_calls.get(&(peer_id, "main".to_string()))
                                && let Some(tx) = &call.rx_pli
                            {
                                tx.send_modify(|seq| *seq = seq.wrapping_add(1));
                            }
                        }
                        Command::SetScreenSharing(source) => {
                            let sharing = source.is_some();
                            if !sharing {
                                self.live_viewers.clear();
                            }
                            self.screen_audio.send_replace(source);
                            self.sync_live_viewers();
                            if sharing && self.screen_feedback.watching.load(Ordering::Relaxed) {
                                self.screen_feedback.keyframes.fetch_add(1, Ordering::Relaxed);
                            }
                            let player = serde_json::json!({
                                "id": self.peer_id,
                                "isCameraOff": !(sharing || self.local_camera),
                                "isScreenSharing": sharing,
                                "liveOptIn": true,
                            });
                            let _ = self.send_dc(&network_message(
                                "PLAYER_UPDATE", &self.peer_id,
                                serde_json::json!({ "player": player }), now_ms(),
                            )).await;
                            // Como o Lira (`PeerManager.ts:3725-3750`), a voz
                            // migra para a chamada auxiliar `live-voice`
                            // enquanto a tela viaja no `main`. Sem discá-la,
                            // o `main` carrega microfone (o Lira põe
                            // silêncio lá) e quem só escuta a auxiliar fica
                            // sem voz.
                            let peers: Vec<String> = self
                                .media_calls
                                .keys()
                                .filter(|(_, kind)| kind == "main")
                                .map(|(peer, _)| peer.clone())
                                .collect();
                            for peer in peers {
                                if sharing {
                                    self.dial_live_voice(&peer).await;
                                } else {
                                    self.close_media_call(&peer, "live-voice", "tela encerrada")
                                        .await;
                                }
                            }
                        }
                        Command::SetCamera(camera) => {
                            self.local_camera = camera;
                            self.sync_live_viewers();
                            if self.joined {
                                let sharing =
                                    self.screen_audio.borrow().is_some();
                                let player = serde_json::json!({
                                    "id": self.peer_id,
                                    "isCameraOff": !(camera || sharing),
                                    "isScreenSharing": sharing,
                                    "liveOptIn": true,
                                });
                                let _ = self.send_dc(&network_message(
                                    "PLAYER_UPDATE", &self.peer_id,
                                    serde_json::json!({ "player": player }), now_ms(),
                                )).await;
                            }
                        }
                        Command::SetMicrophone(enabled) => {
                            if let Some(source) = &self.config.media.voice_pcm {
                                source.set_microphone(enabled);
                            }
                            if self.joined {
                                let player = serde_json::json!({
                                    "id": self.peer_id,
                                    "isMuted": !enabled,
                                });
                                let _ = self.send_dc(&network_message(
                                    "PLAYER_UPDATE", &self.peer_id,
                                    serde_json::json!({ "player": player }), now_ms(),
                                )).await;
                            }
                        }
                        Command::Close => break,
                    }
                }
                _ = heartbeat.tick() => {
                    self.screen_feedback.refresh();
                    self.sync_live_viewers();
                    if self.joined {
                        let _ = self.send_dc(&network_message(
                            "HEARTBEAT", &self.peer_id, serde_json::json!({}), now_ms(),
                        )).await;
                    }
                    self.flush_pending_chats().await;
                    self.reconcile_media().await;
                }
                _ = live_view_refresh.tick() => {
                    self.refresh_live_views().await;
                }
                _ = ws_heartbeat.tick() => {
                    let _ = ws_send(&self.ws_sender, &build_heartbeat_signal()).await;
                }
                else => break,
            }
        }
        if let Some(ready) = self.ready.take() {
            let _ = ready.send(Err(TransportError(
                "conexão encerrada antes do handshake".to_string(),
            )));
        }
        let media_keys: Vec<(String, String)> = self.media_calls.keys().cloned().collect();
        for (peer_id, kind) in media_keys {
            self.close_media_call(&peer_id, &kind, "cliente encerrado")
                .await;
        }
        let _ = self
            .send_dc(&serde_json::json!({ "__peerData": { "type": "close" } }))
            .await;
        let _ = ws_send(&self.ws_sender, &build_leave_signal(self.host_peer_id())).await;
        let _ = self.channel.close().await;
        let _ = self.peer.close().await;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::lira_compat::parse_invite;

    #[test]
    fn live_feedback_uses_slowest_viewer_and_recovers_after_disconnect() {
        let feedback = ScreenFeedback::default();
        assert_eq!(
            feedback.bitrate.load(Ordering::Relaxed),
            SCREEN_DEFAULT_BITRATE
        );
        feedback.report("fast", 20_000_000.0);
        assert_eq!(feedback.bitrate.load(Ordering::Relaxed), SCREEN_MAX_BITRATE);
        feedback.report("slow", 3_800_000.0);
        assert_eq!(feedback.bitrate.load(Ordering::Relaxed), 3_500_000);
        feedback.report("very-slow", 300_000.0);
        assert_eq!(feedback.bitrate.load(Ordering::Relaxed), SCREEN_MIN_BITRATE);
        feedback.remove("very-slow");
        feedback.report("slow", f32::NAN);
        assert_eq!(feedback.bitrate.load(Ordering::Relaxed), 3_500_000);
        feedback.remove("slow");
        assert_eq!(feedback.bitrate.load(Ordering::Relaxed), SCREEN_MAX_BITRATE);
        feedback.remove("fast");
        assert_eq!(
            feedback.bitrate.load(Ordering::Relaxed),
            SCREEN_DEFAULT_BITRATE
        );
    }

    /// Host fake em loopback: PeerServer WS local (soketto server) +
    /// PeerConnection webrtc-rs respondendo como o host do Lira
    /// (handshake E2EE, PLAYER_JOIN, roster, canais, chat de grupo) e
    /// atendendo a chamada de mídia mesh (tom Opus + tela sintética nos
    /// dois sentidos, sinalização embutida no data channel).
    /// Exercita o cliente convidado de ponta a ponta sem rede externa.
    // Requer UDP loopback (ICE) ou TURN/TCP relay-only via
    // LIRA_TEST_TURN_URL (ex.: turn:127.0.0.1:3478?transport=tcp, user/
    // pass LIRA_TEST_TURN_USER/PASS, padrão lira/lira-local): na VM de
    // desenvolvimento o envio UDP é bloqueado (EPERM), então roda com
    // --ignored onde houver UDP ou com o TURN local de pé.
    /// Offer/answer de mídia com SDP transformado (Opus FEC/DTX +
    /// H264>VP9>VP8) é aceito pelo webrtc-rs dos dois lados.
    #[tokio::test]
    async fn media_offer_answer_sdp_transform_accepted() {
        async fn peer_with_tracks() -> Arc<RTCPeerConnection> {
            let pc = Arc::new(
                media_api()
                    .unwrap()
                    .new_peer_connection(RTCConfiguration::default())
                    .await
                    .unwrap(),
            );
            for (mime, clock, channels, fmtp, id) in [
                ("audio/opus", 48000, 2, "minptime=10;useinbandfec=1", "a1"),
                ("video/H264", 90000, 0, H264_FMTP, "v1"),
            ] {
                let track = Arc::new(TrackLocalStaticSample::new(
                    RTCRtpCodecCapability {
                        mime_type: mime.to_string(),
                        clock_rate: clock,
                        channels,
                        sdp_fmtp_line: fmtp.to_string(),
                        rtcp_feedback: vec![],
                    },
                    id.to_string(),
                    "stream".to_string(),
                ));
                pc.add_track(track).await.unwrap();
            }
            pc
        }
        let caller = peer_with_tracks().await;
        let offer = caller.create_offer(None).await.unwrap();
        let offer_sdp = lira_media_sdp(&offer.sdp);
        assert!(offer_sdp.contains("usedtx=1"), "{offer_sdp}");
        assert!(offer_sdp.contains("maxaveragebitrate=48000"));
        // O profile anunciado tem de casar com o que o ffmpeg codifica
        // (`-profile:v high` em avc.rs); Baseline aqui já causou recusa.
        assert!(
            offer_sdp.contains("profile-level-id=64002a"),
            "H264 High Level 4.2 no fmtp: {offer_sdp}"
        );
        assert!(
            offer_sdp.contains("b=AS:15000"),
            "teto de banda Full HD no m=video: {offer_sdp}"
        );
        assert!(
            !offer_sdp.contains("transport-cc"),
            "receptor TWCC bugado da interceptor-0.15 deve ficar desativado: {offer_sdp}"
        );
        assert!(!offer_sdp.contains("profile-level-id=42001f"));
        let video_line = offer_sdp
            .lines()
            .find(|line| line.starts_with("m=video"))
            .unwrap();
        let payloads: Vec<&str> = video_line.split_whitespace().skip(3).collect();
        assert_eq!(
            payloads.first(),
            Some(&"102"),
            "H264 primeiro: {video_line}"
        );
        caller.set_local_description(offer).await.unwrap();
        let callee = peer_with_tracks().await;
        callee
            .set_remote_description(RTCSessionDescription::offer(offer_sdp).unwrap())
            .await
            .unwrap();
        let answer = callee.create_answer(None).await.unwrap();
        let answer_sdp = lira_media_sdp(&answer.sdp);
        callee.set_local_description(answer).await.unwrap();
        caller
            .set_remote_description(RTCSessionDescription::answer(answer_sdp).unwrap())
            .await
            .unwrap();
        let _ = caller.close().await;
        let _ = callee.close().await;
    }

    /// O host registra o peer id num único servidor de sinalização. Se ele
    /// não estiver no primeiro tier, o PeerServer devolve EXPIRE e a
    /// entrada falhava com "host não respondeu" — mesmo com a sala viva no
    /// tier seguinte. Aqui o convidado tem de cair para o segundo servidor.
    #[test]
    fn expire_on_first_tier_tries_the_next_one() {
        assert!(host_missing_on_tier(&TransportError(
            "host não respondeu (EXPIRE do PeerServer)".to_string()
        )));
        assert!(host_missing_on_tier(&TransportError(
            "timeout aguardando ANSWER do host".to_string()
        )));
        // Erros definitivos não podem queimar tempo caindo de tier.
        assert!(!host_missing_on_tier(&TransportError(
            "peer id já está em uso no PeerServer (ID-TAKEN)".to_string()
        )));
        assert!(!host_missing_on_tier(&TransportError(
            "SDP sem fingerprint DTLS; binding impossível".to_string()
        )));
    }

    /// Os tiers reais de produção: o `render` é o default do Lira e o
    /// `public` é o PeerServer público do PeerJS.
    #[test]
    fn signaling_tiers_match_lira_order() {
        assert_eq!(SIGNALING_TIERS, ["render", "public"]);
        assert_eq!(signaling_url_for_tier("render"), None);
        assert_eq!(
            signaling_url_for_tier("public"),
            Some("wss://0.peerjs.com/peerjs")
        );
        // O tier primário `render` (None -> SIGNALING_HOST) NÃO pode ser
        // descartado por `filter_map`, senão o convidado só consulta 0.peerjs.com.
        assert_eq!(
            resolve_tier_urls(None, None),
            vec![None, Some("wss://0.peerjs.com/peerjs".to_string())]
        );
    }

    /// O SNI TLS não aceita porta: `host:443` vira "nome TLS inválido" e
    /// a entrada na sala morria antes de qualquer OFFER — inclusive no
    /// tier `public`, que é `0.peerjs.com:443`. O cabeçalho `Host` do
    /// WebSocket, porém, leva a porta.
    #[test]
    fn signaling_target_keeps_port_out_of_tls_name() {
        let render = signaling_target(None).unwrap();
        assert_eq!(render.host, SIGNALING_HOST);
        assert_eq!(render.tls_host, SIGNALING_HOST);
        assert_eq!(render.connect_host, format!("{SIGNALING_HOST}:443"));
        assert!(render.secure);
        assert_eq!(render.resource, "/peerjs");

        let public = signaling_target(Some("wss://0.peerjs.com/peerjs")).unwrap();
        assert_eq!(public.host, "0.peerjs.com:443");
        assert_eq!(public.tls_host, "0.peerjs.com");
        assert!(public.secure);
        assert_eq!(public.resource, "/peerjs");
        // O nome sem porta é aceito pelo rustls; com porta, não.
        assert!(rustls::pki_types::ServerName::try_from(public.tls_host.clone()).is_ok());
        assert!(rustls::pki_types::ServerName::try_from(public.host.clone()).is_err());

        let local = signaling_target(Some("ws://127.0.0.1:9000/peerjs")).unwrap();
        assert_eq!(local.tls_host, "127.0.0.1");
        assert!(!local.secure);
    }

    /// Fallback real de sinalização: o primeiro PeerServer devolve EXPIRE
    /// (host não registrado ali) e o convidado precisa reconectar no
    /// segundo e mandar o OFFER para ele. Sem isso a entrada morria com
    /// "host não respondeu (EXPIRE do PeerServer)" mesmo com a sala viva
    /// no outro servidor.
    #[tokio::test]
    async fn guest_falls_back_to_next_signaling_tier_on_expire() {
        use tokio::sync::oneshot;

        /// Sobe um PeerServer mínimo que aceita um convidado, responde
        /// OPEN, guarda o primeiro OFFER e então executa `after_offer`.
        async fn fake_peer_server(
            after_offer: impl FnOnce(&str) -> Value + Send + 'static,
        ) -> (u16, oneshot::Receiver<Value>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (offer_tx, offer_rx) = oneshot::channel();
            tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut server = soketto::handshake::Server::new(tcp.compat());
                let request = server.receive_request().await.unwrap();
                let key = request.key();
                server
                    .send_response(&soketto::handshake::server::Response::Accept {
                        key,
                        protocol: None,
                    })
                    .await
                    .unwrap();
                let mut builder = server.into_builder();
                builder.set_max_message_size(256 * 1024);
                let (mut sender, mut receiver) = builder.finish();
                sender
                    .send_text(r#"{"type":"OPEN","payload":"guest"}"#)
                    .await
                    .unwrap();
                sender.flush().await.unwrap();
                let mut buffer = Vec::new();
                loop {
                    buffer.clear();
                    match receiver.receive_data(&mut buffer).await {
                        Ok(_) => {}
                        Err(_) => return,
                    }
                    let Ok(value) = serde_json::from_slice::<Value>(&buffer) else {
                        continue;
                    };
                    if value["type"] != "OFFER" {
                        continue;
                    }
                    let host = value["dst"].as_str().unwrap_or_default().to_string();
                    let reply = after_offer(&host);
                    let _ = sender.send_text_owned(reply.to_string()).await;
                    let _ = sender.flush().await;
                    let _ = offer_tx.send(value);
                    // Mantém o WS aberto: fechar logo após o EXPIRE/LEAVE
                    // faria o cliente ver `None` (timeout) antes do texto.
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    return;
                }
            });
            (port, offer_rx)
        }

        // Tier 1: host não está aqui -> EXPIRE imediato.
        let (first_port, first_offer) = fake_peer_server(|host| {
            serde_json::json!({ "type": "EXPIRE", "src": host, "dst": "lira-ROOM-peer-test" })
        })
        .await;
        // Tier 2: host existe; responde LEAVE para encerrar o teste sem
        // precisar de um host WebRTC completo.
        let (second_port, second_offer) =
            fake_peer_server(|host| serde_json::json!({ "type": "LEAVE", "src": host })).await;

        let host_identity = Identity::generate().unwrap();
        let payload = serde_json::json!({
            "version": 1, "room": "ROOM", "signaling": "public",
            "hostPeerId": "lira-ROOM-s-0123456789abcdef0123456789abcdef-host",
            "hostKeyFp": host_identity.fingerprint(),
        });
        let invite = parse_invite(
            &format!(
                "LIRA-ALL:{}",
                crate::lira_compat::b64url_encode(payload.to_string().as_bytes())
            ),
            now_ms(),
        )
        .unwrap();

        let result = connect_guest_over_tiers(
            GuestConfig {
                invite,
                name: "Clean".to_string(),
                game_id: "game-clean".to_string(),
                identity: Identity::generate().unwrap(),
                signaling_url: None,
                ice_servers: Some(Vec::new()),
                ice_relay_only: false,
                media: MediaConfig::default(),
            },
            Some(vec![
                format!("ws://127.0.0.1:{first_port}/peerjs"),
                format!("ws://127.0.0.1:{second_port}/peerjs"),
            ]),
        )
        .await;

        // O primeiro servidor recebeu o OFFER e devolveu EXPIRE...
        let first = tokio::time::timeout(Duration::from_secs(5), first_offer)
            .await
            .expect("tier 1 recebeu OFFER")
            .unwrap();
        assert_eq!(
            first["dst"],
            "lira-ROOM-s-0123456789abcdef0123456789abcdef-host"
        );
        // ...e o convidado reconectou e mandou o mesmo OFFER ao segundo.
        let second = tokio::time::timeout(Duration::from_secs(10), second_offer)
            .await
            .expect("tier 2 recebeu OFFER após o EXPIRE")
            .unwrap();
        assert_eq!(second["dst"], first["dst"]);
        // A falha final é do LEAVE do tier 2, não do EXPIRE do tier 1:
        // prova que o fallback realmente aconteceu.
        let error = match result {
            Ok(_) => panic!("host não completa a conexão"),
            Err(error) => error,
        };
        assert!(error.0.contains("host saiu antes de responder"), "{error}");
    }

    #[tokio::test]
    #[ignore = "requer UDP loopback para ICE"]
    async fn guest_talks_to_fake_lira_host_over_loopback() {
        run_loopback(false, false).await;
    }

    #[tokio::test]
    #[ignore = "requer UDP loopback para ICE"]
    async fn guest_joins_occupied_house_without_map_over_loopback() {
        run_loopback(true, false).await;
    }

    /// Host envia `MAP_SYNC` real (> 40 KB com grade 68x40) fragmentado em
    /// chunks BinaryPack contendo zona aberta, zona trancada e casa com cômodo,
    /// seguido de `MAP_EDIT` ao vivo. O convidado precisa listar tanto as zonas
    /// (inclusive vazias) quanto as casas com seus nomes reais.
    #[tokio::test]
    #[ignore = "requer UDP loopback para ICE"]
    async fn guest_receives_chunked_map_sync_zones_and_houses_over_loopback() {
        run_loopback(true, true).await;
    }

    async fn run_loopback(in_house: bool, send_large_map: bool) {
        // --- PeerServer fake: roteia por dst entre convidado e host ---
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (host_signal_tx, mut host_signal_rx) = mpsc::channel::<Value>(64);
        let guest_ws: Arc<Mutex<Option<soketto::connection::Sender<_>>>> =
            Arc::new(Mutex::new(None));
        {
            let guest_ws = guest_ws.clone();
            tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut server = soketto::handshake::Server::new(tcp.compat());
                let request = server.receive_request().await.unwrap();
                let key = request.key();
                server
                    .send_response(&soketto::handshake::server::Response::Accept {
                        key,
                        protocol: None,
                    })
                    .await
                    .unwrap();
                let mut builder = server.into_builder();
                builder.set_max_message_size(256 * 1024);
                let (sender, mut receiver) = builder.finish();
                *guest_ws.lock().await = Some(sender);
                // OPEN do PeerServer
                if let Some(sender) = guest_ws.lock().await.as_mut() {
                    let _ = sender
                        .send_text(r#"{"type":"OPEN","payload":"guest"}"#)
                        .await;
                    let _ = sender.flush().await;
                }
                let mut buffer = Vec::new();
                loop {
                    buffer.clear();
                    match receiver.receive_data(&mut buffer).await {
                        Ok(_) => {
                            if let Ok(value) = serde_json::from_slice::<Value>(&buffer) {
                                if host_signal_tx.send(value).await.is_err() {
                                    return;
                                }
                            }
                        }
                        Err(_) => return,
                    }
                }
            });
        }
        let send_to_guest = {
            let guest_ws = guest_ws.clone();
            move |value: Value| {
                let guest_ws = guest_ws.clone();
                async move {
                    // espera o sender existir
                    for _ in 0..100 {
                        if let Some(sender) = guest_ws.lock().await.as_mut() {
                            let _ = sender.send_text_owned(value.to_string()).await;
                            let _ = sender.flush().await;
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
            }
        };

        // --- Host fake ---
        let host_identity = Arc::new(Identity::generate().unwrap());
        let invite_text = {
            let payload = serde_json::json!({
                "version": 1, "room": "ROOM", "signaling": "public",
                "hostPeerId": "lira-ROOM-s-0123456789abcdef0123456789abcdef-host",
                "hostKeyFp": host_identity.fingerprint(),
            });
            format!(
                "LIRA-ALL:{}",
                crate::lira_compat::b64url_encode(payload.to_string().as_bytes())
            )
        };
        let invite = parse_invite(&invite_text, now_ms()).unwrap();
        let host_peer_id = invite.host_peer_id.clone();

        let turn_servers: Vec<IceServer> = std::env::var("LIRA_TEST_TURN_URL")
            .map(|url| {
                vec![IceServer {
                    urls: vec![url],
                    username: Some(
                        std::env::var("LIRA_TEST_TURN_USER").unwrap_or_else(|_| "lira".into()),
                    ),
                    credential: Some(
                        std::env::var("LIRA_TEST_TURN_PASS")
                            .unwrap_or_else(|_| "lira-local".into()),
                    ),
                }]
            })
            .unwrap_or_default();
        let relay_only = !turn_servers.is_empty();
        let guest_identity = Identity::generate().unwrap();
        let guest_fingerprint = guest_identity.fingerprint();
        let mut connect = tokio::spawn(connect_guest(GuestConfig {
            invite,
            name: "Clean".to_string(),
            game_id: "game-clean".to_string(),
            identity: guest_identity,
            signaling_url: Some(format!("ws://127.0.0.1:{port}/peerjs")),
            ice_servers: Some(turn_servers.clone()),
            ice_relay_only: relay_only,
            media: MediaConfig {
                enabled: true,
                voice_tone_hz: Some(440.0),
                voice_pcm: None,
                screen_test: !in_house,
                emit_video_frames: true,
                emit_voice_pcm: false,
            },
        }));

        // Espera OFFER, cria PC do host e responde ANSWER + candidatos.
        let mut offer_sdp = String::new();
        let mut connection_id = String::new();
        let mut guest_peer_id = String::new();
        let mut early_candidates: Vec<Value> = Vec::new();
        while offer_sdp.is_empty() {
            let signal = tokio::time::timeout(Duration::from_secs(10), host_signal_rx.recv())
                .await
                .unwrap()
                .unwrap();
            if signal["type"] == "CANDIDATE" {
                early_candidates.push(signal["payload"]["candidate"].clone());
            }
            if signal["type"] == "OFFER" {
                assert_eq!(signal["payload"]["serialization"], "binary");
                assert_eq!(signal["payload"]["reliable"], true);
                offer_sdp = signal["payload"]["sdp"]["sdp"]
                    .as_str()
                    .unwrap()
                    .to_string();
                connection_id = signal["payload"]["connectionId"]
                    .as_str()
                    .unwrap()
                    .to_string();
                guest_peer_id = "lira-ROOM-peer-test".to_string();
            }
        }
        let _ = guest_peer_id;
        let mut settings = SettingEngine::default();
        settings.set_include_loopback_candidate(true);
        settings.set_ice_multicast_dns_mode(webrtc::ice::mdns::MulticastDnsMode::Disabled);
        let api = APIBuilder::new().with_setting_engine(settings).build();
        let host_pc = Arc::new(
            api.new_peer_connection(rtc_configuration(&turn_servers, relay_only))
                .await
                .unwrap(),
        );
        let (host_dc_tx, mut host_dc_rx) = mpsc::channel::<Arc<RTCDataChannel>>(4);
        host_pc.on_data_channel(Box::new(move |channel| {
            let _ = host_dc_tx.try_send(channel);
            Box::pin(async {})
        }));
        {
            let send_to_guest = send_to_guest.clone();
            let host_peer_id = host_peer_id.clone();
            let connection_id = connection_id.clone();
            host_pc.on_ice_candidate(Box::new(move |candidate| {
                let send_to_guest = send_to_guest.clone();
                let host_peer_id = host_peer_id.clone();
                let connection_id = connection_id.clone();
                Box::pin(async move {
                    if let Some(candidate) = candidate {
                        if let Ok(mut init) = candidate.to_json() {
                            if init.sdp_mid.as_deref() == Some("") {
                                init.sdp_mid = Some("0".to_string());
                            }
                            let _ = send_to_guest(serde_json::json!({
                                "type": "CANDIDATE", "src": host_peer_id,
                                "payload": { "type": "data", "connectionId": connection_id,
                                             "candidate": serde_json::to_value(&init).unwrap() },
                            }))
                            .await;
                        }
                    }
                })
            }));
        }
        host_pc
            .set_remote_description(RTCSessionDescription::offer(offer_sdp.clone()).unwrap())
            .await
            .unwrap();
        for candidate in early_candidates {
            if let Ok(init) = serde_json::from_value::<RTCIceCandidateInit>(candidate) {
                let _ = host_pc.add_ice_candidate(init).await;
            }
        }
        let answer = host_pc.create_answer(None).await.unwrap();
        let mut gathering_complete = host_pc.gathering_complete_promise().await;
        host_pc.set_local_description(answer).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(8), gathering_complete.recv()).await;
        let answer_sdp = host_pc.local_description().await.unwrap().sdp;
        send_to_guest(serde_json::json!({
            "type": "ANSWER", "src": host_peer_id,
            "payload": { "type": "data", "connectionId": connection_id,
                         "sdp": { "type": "answer", "sdp": answer_sdp } },
        }))
        .await;
        // candidatos do convidado que chegarem
        {
            let host_pc = host_pc.clone();
            tokio::spawn(async move {
                while let Some(signal) = host_signal_rx.recv().await {
                    if signal["type"] == "CANDIDATE" {
                        if let Ok(init) = serde_json::from_value::<RTCIceCandidateInit>(
                            signal["payload"]["candidate"].clone(),
                        ) {
                            let _ = host_pc.add_ice_candidate(init).await;
                        }
                    }
                }
            });
        }
        let host_channel = tokio::time::timeout(Duration::from_secs(30), host_dc_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(host_channel.ordered());
        assert_eq!(host_channel.max_retransmits(), None);
        let host_next_chunk_id = Arc::new(AtomicU32::new(1));
        let (host_msg_tx, mut host_msg_rx) = mpsc::channel::<Value>(64);
        host_channel.on_message(Box::new(move |message| {
            assert!(!message.is_string, "BinaryPack do PeerJS é binário");
            if let Ok(value) = binarypack::unpack_value(&message.data) {
                let _ = host_msg_tx.try_send(value);
            }
            Box::pin(async {})
        }));
        let (host_open_tx, host_open_rx) = oneshot::channel::<()>();
        let host_open_tx = Arc::new(Mutex::new(Some(host_open_tx)));
        host_channel.on_open(Box::new(move || {
            let host_open_tx = host_open_tx.clone();
            Box::pin(async move {
                if let Some(tx) = host_open_tx.lock().await.take() {
                    let _ = tx.send(());
                }
            })
        }));
        tokio::time::timeout(Duration::from_secs(30), host_open_rx)
            .await
            .unwrap()
            .unwrap();

        // Host se apresenta e inicia handshake (como o Lira normal).
        let local_dtls = dtls_fingerprint_from_sdp(&answer_sdp);
        let remote_dtls = dtls_fingerprint_from_sdp(&offer_sdp);
        let mut host_sessions = SessionManager::new();
        let mut host_ratchets = PairwiseRatchets::new();
        let mut host_sender_keys = SenderKeys::new();
        let mut guest_id = String::new();
        let mut joined = false;
        let mut chat_received: Option<Value> = None;
        let mut client: Option<GuestClient> = None;
        // Mídia: host fake atende a chamada mesh do convidado.
        let (host_media_events_tx, mut host_media_events_rx) = mpsc::channel::<GuestEvent>(256);
        let mut host_media_pc: Option<Arc<RTCPeerConnection>> = None;
        let mut host_media_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
        let mut host_sframe: Option<Arc<std::sync::Mutex<SFrameContext>>> = None;
        let mut host_offer_dtls: Option<(String, String)> = None;
        let mut host_call_dtls_verified = false;
        let mut screen_sharing_announced = false;
        let mut house_announced = false;
        let mut house_requested = false;
        let mut saw_map_zones = !send_large_map;
        let mut saw_edited_zone = !send_large_map;
        let mut map_edit_sent = false;
        let mut guest_audio_rms = 0.0_f64;
        let mut guest_video_frames = 0_u64;
        let mut guest_video_keyframe = false;
        let mut guest_media_connected = false;
        let mut host_audio_rms = 0.0_f64;
        let mut host_video_frames = 0_u64;
        let mut host_dm_received: Option<String> = None;
        let mut guest_dm_received: Option<String> = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        // primeiro descobre o peer id do convidado pelo handshake dele
        while chat_received.is_none()
            || host_dm_received.is_none()
            || guest_dm_received.is_none()
            || !saw_map_zones
            || !saw_edited_zone
            || !host_call_dtls_verified
            || guest_audio_rms <= 0.01
            || (!in_house && guest_video_frames == 0)
            || host_audio_rms <= 0.01
            || (!in_house && host_video_frames == 0)
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timeout no fluxo host fake"
            );
            tokio::select! {
                result = &mut connect, if client.is_none() => {
                    client = Some(result.unwrap().unwrap());
                    // manda chat de grupo; deve chegar cifrado no host
                    client.as_ref().unwrap()
                        .send_group_chat("general", "olá do clean")
                        .await
                        .unwrap();
                    // manda DM cifrada via E2EE_DIRECT_ENVELOPE para o host
                    client.as_ref().unwrap()
                        .handle()
                        .send_direct_message(
                            &host_peer_id,
                            serde_json::json!({
                                "id": "dm-clean-1",
                                "senderId": "u-guest000000000000001",
                                "senderName": "Visitante",
                                "channelId": "dm-host",
                                "recipientId": "u-host0000000000000001",
                                "content": "oi privado do clean",
                                "timestamp": now_ms(),
                            }),
                        )
                        .await
                        .unwrap();
                }
                Some(message) = host_msg_rx.recv() => {
                    let kind = message["type"].as_str().unwrap_or_default().to_string();
                    let sender = message["senderId"].as_str().unwrap_or_default().to_string();
                    if guest_id.is_empty() && !sender.is_empty() {
                        guest_id = sender.clone();
                        // host inicia o handshake dele também
                        let init = host_sessions.start_handshake(
                            &host_identity, &host_peer_id, &guest_id,
                            local_dtls.as_deref(), remote_dtls.as_deref(), now_ms(),
                        ).unwrap();
                        send_binary_dc(
                            &host_channel,
                            &host_next_chunk_id,
                            &network_message(
                                "E2EE_HANDSHAKE",
                                &host_peer_id,
                                serde_json::to_value(init).unwrap(),
                                now_ms(),
                            ),
                        )
                        .await
                        .unwrap();
                    }
                    if message.get("__liraSignal").is_some() {
                        if let Some((src, _dst, inner)) = parse_embedded_signal(&message) {
                            let payload = inner["payload"].clone();
                            let connection_id =
                                payload["connectionId"].as_str().unwrap_or_default().to_string();
                            match inner["type"].as_str() {
                                Some("OFFER") => {
                                    assert_eq!(payload["type"], "media");
                                    assert_eq!(payload["metadata"]["e2eeMedia"], true);
                                    let offer_sdp_str = payload["sdp"]["sdp"].as_str().unwrap();
                                    if let Some(fp) = dtls_fingerprint_from_sdp(offer_sdp_str) {
                                        host_offer_dtls = Some((connection_id.clone(), fp));
                                    }
                                    let media_pc = Arc::new(
                                        media_api()
                                            .unwrap()
                                            .new_peer_connection(rtc_configuration(
                                                &turn_servers,
                                                relay_only,
                                            ))
                                            .await
                                            .unwrap(),
                                    );
                                    let audio_track = Arc::new(TrackLocalStaticSample::new(
                                        RTCRtpCodecCapability {
                                            mime_type: "audio/opus".to_string(),
                                            clock_rate: 48000,
                                            channels: 2,
                                            sdp_fmtp_line: "minptime=10;useinbandfec=1"
                                                .to_string(),
                                            rtcp_feedback: vec![],
                                        },
                                        "host-audio".to_string(),
                                        "host-stream".to_string(),
                                    ));
                                    media_pc.add_track(audio_track.clone()).await.unwrap();
                                    let video_track = Arc::new(TrackLocalStaticSample::new(
                                        RTCRtpCodecCapability {
                                            mime_type: "video/H264".to_string(),
                                            clock_rate: 90000,
                                            channels: 0,
                                            sdp_fmtp_line: H264_FMTP.to_string(),
                                            rtcp_feedback: vec![],
                                        },
                                        "host-video".to_string(),
                                        "host-stream".to_string(),
                                    ));
                                    media_pc.add_track(video_track.clone()).await.unwrap();
                                    {
                                        let events = host_media_events_tx.clone();
                                        let src = src.clone();
                                        let pc_for_rtcp = media_pc.clone();
                                        let sframe = host_sframe.clone();
                                        media_pc.on_track(Box::new(move |track, _, _| {
                                            spawn_media_receiver(
                                                pc_for_rtcp.clone(),
                                                track,
                                                src.clone(),
                                                "main".to_string(),
                                                sframe.clone(),
                                                events.clone(),
                                                false,
                                                false,
                                                None,
                                                None,
                                            );
                                            Box::pin(async {})
                                        }));
                                    }
                                    {
                                        let channel = host_channel.clone();
                                        let host_next_chunk_id = host_next_chunk_id.clone();
                                        let host_peer_id = host_peer_id.clone();
                                        let guest_id = src.clone();
                                        let connection_id = connection_id.clone();
                                        media_pc.on_ice_candidate(Box::new(move |candidate| {
                                            let channel = channel.clone();
                                            let host_next_chunk_id = host_next_chunk_id.clone();
                                            let host_peer_id = host_peer_id.clone();
                                            let guest_id = guest_id.clone();
                                            let connection_id = connection_id.clone();
                                            Box::pin(async move {
                                                if let Some(candidate) = candidate {
                                                    if let Ok(mut init) = candidate.to_json() {
                                                        if init.sdp_mid.as_deref() == Some("") {
                                                            init.sdp_mid = Some("0".to_string());
                                                        }
                                                        let signal = embedded_signal(
                                                            &host_peer_id,
                                                            &media_candidate_signal(
                                                                &guest_id,
                                                                &connection_id,
                                                                serde_json::to_value(&init)
                                                                    .unwrap(),
                                                            ),
                                                        );
                                                        let _ = send_binary_dc(
                                                            &channel,
                                                            &host_next_chunk_id,
                                                            &signal,
                                                        )
                                                        .await;
                                                    }
                                                }
                                            })
                                        }));
                                    }
                                    media_pc
                                        .set_remote_description(
                                            RTCSessionDescription::offer(
                                                payload["sdp"]["sdp"]
                                                    .as_str()
                                                    .unwrap()
                                                    .to_string(),
                                            )
                                            .unwrap(),
                                        )
                                        .await
                                        .unwrap();
                                    let answer = media_pc.create_answer(None).await.unwrap();
                                    let answer_sdp_raw = answer.sdp.clone();
                                    let answer_sdp = lira_media_sdp(&answer.sdp);
                                    media_pc.set_local_description(answer).await.unwrap();
                                    host_media_tasks.push(spawn_audio_sender(
                                        audio_track,
                                        Some(660.0),
                                        None,
                                        host_sframe.clone(),
                                        None,
                                        None,
                                    ));
                                    if !in_house {
                                        host_media_tasks.push(spawn_screen_test_sender(
                                            video_track,
                                            host_media_events_tx.clone(),
                                            host_sframe.clone(),
                                        ));
                                    }
                                    host_media_pc = Some(media_pc);
                                    let signal = embedded_signal(
                                        &host_peer_id,
                                        &media_answer_signal(&src, &connection_id, &answer_sdp),
                                    );
                                    send_binary_dc(&host_channel, &host_next_chunk_id, &signal)
                                        .await
                                        .unwrap();
                                    if let Some(answer_dtls) =
                                        dtls_fingerprint_from_sdp(&answer_sdp_raw)
                                    {
                                        let ts = now_ms();
                                        let dtls_signal = sign_call_dtls_signal(
                                            &host_identity,
                                            &host_peer_id,
                                            &src,
                                            &connection_id,
                                            &answer_dtls,
                                            "main",
                                            ts,
                                        );
                                        send_binary_dc(
                                            &host_channel,
                                            &host_next_chunk_id,
                                            &network_message(
                                                "E2EE_CALL_SIGNAL",
                                                &host_peer_id,
                                                serde_json::to_value(dtls_signal).unwrap(),
                                                ts,
                                            ),
                                        )
                                        .await
                                        .unwrap();
                                    }
                                }
                                Some("CANDIDATE") => {
                                    if let Some(media_pc) = &host_media_pc {
                                        if let Ok(init) =
                                            serde_json::from_value::<RTCIceCandidateInit>(
                                                payload["candidate"].clone(),
                                            )
                                        {
                                            let _ = media_pc.add_ice_candidate(init).await;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    match kind.as_str() {
                        "PLAYER_UPDATE" => {
                            let player = &message["payload"]["player"];
                            if player["currentHouseId"] == "furn-a" {
                                assert!(house_requested, "entrou na casa antes da seleção");
                                assert_eq!(player["currentZoneId"], "house-zone-furn-a");
                                house_announced = true;
                            }
                            if message["payload"]["player"]["isScreenSharing"] == true {
                                screen_sharing_announced = true;
                            }
                        }
                        "E2EE_HANDSHAKE" => {
                            let payload: HandshakePayload =
                                serde_json::from_value(message["payload"].clone()).unwrap();
                            let (new_session, reply) = host_sessions.handle_handshake(
                                &host_identity, &payload, &host_peer_id,
                                local_dtls.as_deref(), remote_dtls.as_deref(),
                                Some(&guest_fingerprint), now_ms(),
                            ).unwrap();
                            if let Some(reply) = reply {
                                send_binary_dc(
                                    &host_channel,
                                    &host_next_chunk_id,
                                    &network_message(
                                        "E2EE_HANDSHAKE",
                                        &host_peer_id,
                                        serde_json::to_value(reply).unwrap(),
                                        now_ms(),
                                    ),
                                )
                                .await
                                .unwrap();
                            }
                            if new_session {
                                let session = host_sessions.session(&guest_id).unwrap();
                                host_ratchets.init_session(
                                    &guest_id, session.send_chain_key, session.recv_chain_key,
                                );
                                host_sframe = Some(Arc::new(std::sync::Mutex::new(
                                    SFrameContext::from_root_key(
                                        &session.root_key,
                                        &host_peer_id,
                                        &guest_id,
                                    )
                                    .unwrap(),
                                )));
                                // MAP_SYNC grande (> 40 KB) fragmentado em chunks, igual ao Lira
                                if send_large_map {
                                    let floor_row = vec![serde_json::json!("wood_parquet"); 68];
                                    let floors = vec![Value::Array(floor_row); 40];
                                    let map_sync = network_message(
                                        "MAP_SYNC",
                                        &host_peer_id,
                                        serde_json::json!({
                                            "mapData": {
                                                "id": "empty_workspace",
                                                "name": "Espaço #1",
                                                "width": 68,
                                                "height": 40,
                                                "floors": floors,
                                                "zones": [
                                                    { "id": "zone-private", "name": "Nova Sala Privada", "isLocked": false },
                                                    { "id": "zone-locked", "name": "Cofre", "isLocked": true }
                                                ],
                                                "furniture": [
                                                    { "id": "furn-a", "houseName": "Casa da Vila" }
                                                ],
                                                "houseInteriors": {
                                                    "furn-a": {
                                                        "name": "Casa da Vila",
                                                        "zones": [
                                                            { "id": "studio", "name": "Estúdio", "isLocked": false }
                                                        ]
                                                    }
                                                }
                                            }
                                        }),
                                        now_ms(),
                                    );
                                    send_binary_dc(&host_channel, &host_next_chunk_id, &map_sync)
                                        .await
                                        .unwrap();
                                }
                                // roster + canais como o host do Lira
                                for outgoing in [
                                    network_message("PLAYER_JOIN", &host_peer_id, serde_json::json!({
                                        "player": { "id": host_peer_id, "name": "Host",
                                            "x": 0, "y": 0,
                                            "currentHouseId": in_house.then_some("furn-a"),
                                            "currentZoneId": in_house.then_some("house-zone-furn-a"),
                                            "identityKey": host_identity.public_key_b64(),
                                            "e2eeVersion": 2, "appVersion": "1.1.218" }
                                    }), now_ms()),
                                    network_message("CHANNELS_SYNC", &host_peer_id, serde_json::json!({
                                        "channels": [{ "id": "general", "name": "geral" }]
                                    }), now_ms()),
                                ] {
                                    send_binary_dc(&host_channel, &host_next_chunk_id, &outgoing)
                                        .await
                                        .unwrap();
                                }
                            }
                        }
                        "PLAYER_JOIN" => {
                            joined = true;
                            assert!(message["payload"]["player"]["currentZoneId"].is_null());
                            assert!(message["payload"]["player"]["currentHouseId"].is_null());
                            assert_eq!(message["payload"]["player"]["appVersion"], "1.1.218");
                            assert_eq!(message["payload"]["player"]["e2eeVersion"], 2);
                        }
                        "E2EE_KEY_DISTRIBUTION" => {
                            let envelope: crate::lira_compat::DirectEnvelope = serde_json::from_value(
                                message["payload"]["envelope"].clone(),
                            ).unwrap();
                            let raw = host_ratchets.decrypt_json(&guest_id, &envelope).unwrap();
                            let distribution: SenderKeyDistribution =
                                serde_json::from_value(raw).unwrap();
                            let pinned = host_sessions.session(&guest_id)
                                .unwrap().remote_identity_pub.clone();
                            host_sender_keys.accept_distribution(&distribution, &pinned).unwrap();
                        }
                        "E2EE_CALL_SIGNAL" => {
                            let signal: CallDtlsSignalPayload =
                                serde_json::from_value(message["payload"].clone()).unwrap();
                            assert_eq!(signal.to, host_peer_id);
                            let pinned = host_sessions
                                .session(&guest_id)
                                .unwrap()
                                .remote_identity_pub
                                .clone();
                            verify_call_dtls_signal(&guest_id, &signal, &pinned, now_ms()).unwrap();
                            if let Some((conn_id, expected_fp)) = &host_offer_dtls {
                                assert_eq!(&signal.connection_id, conn_id);
                                assert_eq!(&signal.dtls_fingerprint, expected_fp);
                                host_call_dtls_verified = true;
                            }
                        }
                        "E2EE_DIRECT_ENVELOPE" => {
                            let envelope: crate::lira_compat::DirectEnvelope =
                                serde_json::from_value(message["payload"].clone()).unwrap();
                            let plain = host_ratchets.decrypt_json(&guest_id, &envelope).unwrap();
                            host_dm_received = plain["message"]["content"]
                                .as_str()
                                .map(str::to_string);
                            // Host responde DM cifrada de volta pela sala.
                            let reply_env = host_ratchets
                                .encrypt_json(
                                    &guest_id,
                                    &host_peer_id,
                                    &guest_id,
                                    &serde_json::json!({
                                        "kind": "dm",
                                        "message": {
                                            "id": "dm-host-1",
                                            "senderId": host_peer_id,
                                            "senderName": "Host",
                                            "channelId": "dm-guest",
                                            "recipientId": guest_id,
                                            "content": "oi privado do host",
                                            "timestamp": now_ms(),
                                        }
                                    }),
                                )
                                .unwrap();
                            let mut payload = serde_json::to_value(reply_env).unwrap();
                            payload["kind"] = Value::String("dm".to_string());
                            send_binary_dc(
                                &host_channel,
                                &host_next_chunk_id,
                                &network_message(
                                    "E2EE_DIRECT_ENVELOPE",
                                    &host_peer_id,
                                    payload,
                                    now_ms(),
                                ),
                            )
                            .await
                            .unwrap();
                        }
                        "E2EE_GROUP_ENVELOPE" => {
                            let envelope: GroupEnvelope =
                                serde_json::from_value(message["payload"].clone()).unwrap();
                            let pinned = host_sessions.session(&guest_id)
                                .unwrap().remote_identity_pub.clone();
                            let plain = host_sender_keys
                                .decrypt_group_json(&envelope, &pinned).unwrap();
                            chat_received = Some(plain["message"].clone());
                        }
                        _ => {}
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(100)) => {
                    if let Some(client) = client.as_mut() {
                        while let Ok(event) = client.events().try_recv() {
                            match event {
                                GuestEvent::VoiceAreas(areas) => {
                                    if send_large_map {
                                        let has_zone = areas.iter().any(|a| {
                                            a.name == "Nova Sala Privada"
                                                && a.zone_id.as_deref() == Some("zone-private")
                                                && a.house_id.is_none()
                                        });
                                        let has_house = areas.iter().any(|a| {
                                            a.name == "Casa da Vila"
                                                && a.house_id.as_deref() == Some("furn-a")
                                        });
                                        let has_room = areas.iter().any(|a| {
                                            a.name == "Casa da Vila · Estúdio"
                                                && a.zone_id.as_deref() == Some("studio")
                                                && a.house_id.as_deref() == Some("furn-a")
                                        });
                                        let has_locked = areas.iter().any(|a| a.name == "Cofre");
                                        if has_zone && has_house && has_room {
                                            assert!(!has_locked, "zona trancada não deve aparecer");
                                            saw_map_zones = true;
                                            if !map_edit_sent {
                                                map_edit_sent = true;
                                                let edit = network_message(
                                                    "MAP_EDIT",
                                                    &host_peer_id,
                                                    serde_json::json!({
                                                        "action": "add_zone",
                                                        "data": {
                                                            "zone": {
                                                                "id": "zone-live",
                                                                "name": "Sala Criada Ao Vivo",
                                                                "isLocked": false
                                                            }
                                                        }
                                                    }),
                                                    now_ms(),
                                                );
                                                send_binary_dc(
                                                    &host_channel,
                                                    &host_next_chunk_id,
                                                    &edit,
                                                )
                                                .await
                                                .unwrap();
                                            }
                                        }
                                        if areas.iter().any(|a| {
                                            a.name == "Sala Criada Ao Vivo"
                                                && a.zone_id.as_deref() == Some("zone-live")
                                                && a.house_id.is_none()
                                        }) {
                                            saw_edited_zone = true;
                                        }
                                    }
                                    if in_house
                                        && let Some(area) = areas.iter().find(|a| {
                                            a.zone_id.as_deref() == Some("house-zone-furn-a")
                                                && a.house_id.as_deref() == Some("furn-a")
                                                && !a.selected
                                                && (!send_large_map || !a.occupants.is_empty())
                                        })
                                    {
                                        assert_eq!(area.occupants, ["Host"]);
                                        if !house_requested {
                                            assert!(areas.iter().any(|a| a.selected && a.zone_id.is_none() && a.house_id.is_none()));
                                            house_requested = true;
                                            client
                                                .handle()
                                                .select_voice_area(
                                                    area.zone_id.clone(),
                                                    area.house_id.clone(),
                                                )
                                                .unwrap();
                                        }
                                    }
                                }
                                GuestEvent::DirectMessage { message, .. } => {
                                    guest_dm_received = message["content"]
                                        .as_str()
                                        .map(str::to_string);
                                }
                                GuestEvent::MediaConnected { e2ee_media, .. } => {
                                    assert!(
                                        e2ee_media,
                                        "com sessão E2EE estabelecida, e2eeMedia deve ser true"
                                    );
                                    guest_media_connected = true;
                                }
                                GuestEvent::MediaStats(stats) => {
                                    if stats.kind == "audio" {
                                        guest_audio_rms = guest_audio_rms.max(stats.audio_rms);
                                    } else {
                                        guest_video_frames = guest_video_frames.max(stats.frames);
                                    }
                                }
                                GuestEvent::MediaVideoFrame { keyframe, data, .. } => {
                                    assert!(!data.is_empty());
                                    guest_video_keyframe |= keyframe;
                                }
                                _ => {}
                            }
                        }
                    }
                    while let Ok(event) = host_media_events_rx.try_recv() {
                        if let GuestEvent::MediaStats(stats) = event {
                            if stats.kind == "audio" {
                                host_audio_rms = host_audio_rms.max(stats.audio_rms);
                            } else {
                                host_video_frames = host_video_frames.max(stats.frames);
                            }
                        }
                    }
                }
                else => break,
            }
        }
        assert!(joined, "PLAYER_JOIN não chegou ao host");
        assert!(guest_media_connected, "chamada de mídia não conectou");
        if in_house {
            assert!(house_announced, "PLAYER_UPDATE da casa não chegou");
            let client = client.as_mut().unwrap();
            client.handle().select_voice_area(None, None).unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(event) = client.events().recv().await {
                    if matches!(event, GuestEvent::MediaClosed { .. }) {
                        return;
                    }
                }
                panic!("sessão fechada antes de sair da casa");
            })
            .await
            .unwrap();
            if send_large_map {
                client
                    .handle()
                    .select_voice_area(Some("zone-private".to_string()), None)
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(5), async {
                    while let Some(message) = host_msg_rx.recv().await {
                        if message["type"] == "PLAYER_UPDATE"
                            && message["payload"]["player"]["currentZoneId"] == "zone-private"
                        {
                            assert!(message["payload"]["player"]["currentHouseId"].is_null());
                            return;
                        }
                    }
                    panic!("canal do host fechou antes do PLAYER_UPDATE da zona");
                })
                .await
                .unwrap();
            }
        } else {
            assert!(
                screen_sharing_announced,
                "PLAYER_UPDATE isScreenSharing não chegou"
            );
            assert!(guest_video_keyframe, "nenhum keyframe de vídeo recebido");
        }
        let chat = chat_received.unwrap();
        assert_eq!(chat["content"], "olá do clean");
        assert_eq!(chat["channelId"], "general");
        assert_eq!(host_dm_received.as_deref(), Some("oi privado do clean"));
        assert_eq!(guest_dm_received.as_deref(), Some("oi privado do host"));
        for task in host_media_tasks {
            task.abort();
        }
        if let Some(client) = client {
            client.close().await;
        }
    }
}
