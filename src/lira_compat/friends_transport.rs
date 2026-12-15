//! Transporte do link de amigos do Lira normal: PeerServer (code.run)
//! com peer id `lirafriend-<userId>` + WebRTC data channel `json` do
//! PeerJS, 100% Rust. Espelha `FriendsNetwork` +
//! `FriendsPresenceService` do Lira:
//!
//! - discagem para contatos (amigos + pedidos pendentes) com redial
//!   backoff, ping 5 s, link cai sem ouvir por 16 s;
//! - handshake E2EE (`e2ee-hello`) com binding DTLS e pin de
//!   identidade por amigo; depois dele, DM/recibo/room-entry só
//!   cifrados pelo ratchet pairwise (DM claro só no bootstrap, e
//!   nunca para amigo com pin/sessão — anti-downgrade);
//! - presença só para quem está na nossa lista de amigos;
//! - entrada na sala do amigo via `room-entry` cifrado, timeout 6 s.
//!
//! Sem chamada 1:1 (não existe no Lira). O modelo/pacotes ficam em
//! [`super::friends`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use serde_json::Value;
use tokio::sync::{Mutex, mpsc, oneshot};
use webrtc::api::APIBuilder;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;

use super::binarypack::{self, ChunkAssembler, IncomingFrame};
use super::friends::{
    DmWire, E2eeKind, FriendPacket, Presence, Receipt, RoomEntry, bye_packet, dm_packet,
    e2ee_hello_packet, e2ee_packet, friend_peer_id, ping_packet, presence_packet, receipt_packet,
    user_id_from_friend_peer_id,
};
use super::transport::{
    MAX_JSON_MESSAGE_BYTES, WsSender, connect_websocket, fetch_turn_servers, rtc_configuration,
};
use super::{
    IceServer, Identity, PairwiseRatchets, PeerSignal, SessionManager, build_answer_signal,
    build_candidate_signal, build_heartbeat_signal, build_offer_signal_with_serialization,
    default_stun_servers, dtls_fingerprint_from_sdp, parse_peer_signal, random_uuid_v4,
};

const PUBLIC_SIGNALING_WSS: &str = "wss://0.peerjs.com/peerjs";
const MAX_FRIEND_FRAME_BYTES: usize = 64 * 1024;

const TICK: Duration = Duration::from_secs(1);
const PING_INTERVAL: Duration = Duration::from_secs(5);
const LINK_TIMEOUT: Duration = Duration::from_secs(16);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const PRESENCE_RESEND: Duration = Duration::from_secs(10);
const ROOM_ENTRY_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_PENDING_DIALS: usize = 8;
const MAX_LINKS: usize = 64;
const REDIAL_DELAYS: [Duration; 7] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
];

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

pub struct FriendsConfig {
    pub user_id: String,
    pub identity: Identity,
    /// Override para teste local (`ws://127.0.0.1:porta/peerjs`).
    pub signaling_url: Option<String>,
    pub ice_servers: Option<Vec<IceServer>>,
    pub ice_relay_only: bool,
    /// Amigos (presença mútua) e contatos para discar (amigos +
    /// pedidos pendentes).
    pub friends: Vec<String>,
    pub contacts: Vec<String>,
    /// Fingerprint de identidade fixado por amigo.
    pub pinned: BTreeMap<String, String>,
    pub presence: Presence,
}

#[derive(Debug, Clone)]
pub enum FriendsEvent {
    /// Registro no PeerServer subiu/caiu.
    Signaling(bool),
    LinkOpen {
        user_id: String,
    },
    LinkClose {
        user_id: String,
    },
    /// Handshake E2EE estabelecido (pin para guardar no perfil).
    Authenticated {
        user_id: String,
        identity_key: String,
        fingerprint: String,
    },
    Presence {
        user_id: String,
        presence: Option<Presence>,
    },
    Dm {
        user_id: String,
        message: DmWire,
        encrypted: bool,
    },
    Receipt {
        user_id: String,
        receipt: Receipt,
    },
    /// Pedido de entrada na nossa sala (responder com
    /// [`FriendsHandle::respond_room_entry`]).
    RoomEntryRequest {
        user_id: String,
        request_id: String,
        room_code: String,
    },
    Error(String),
}

enum Command {
    SetContacts {
        friends: Vec<String>,
        contacts: Vec<String>,
        pinned: BTreeMap<String, String>,
    },
    SetPresence(Presence),
    Dial(String),
    Disconnect(String),
    SendDm {
        user_id: String,
        message: DmWire,
        reply: oneshot::Sender<Result<bool, String>>,
    },
    SendReceipt {
        user_id: String,
        receipt: Receipt,
        reply: oneshot::Sender<Result<bool, String>>,
    },
    RequestRoomEntry {
        user_id: String,
        room_code: String,
        reply: oneshot::Sender<Result<String, String>>,
    },
    RespondRoomEntry {
        user_id: String,
        packet: RoomEntry,
    },
    Stop,
}

#[derive(Clone)]
pub struct FriendsHandle {
    commands: mpsc::Sender<Command>,
}

impl FriendsHandle {
    pub fn set_contacts(
        &self,
        friends: Vec<String>,
        contacts: Vec<String>,
        pinned: BTreeMap<String, String>,
    ) {
        let _ = self.commands.try_send(Command::SetContacts {
            friends,
            contacts,
            pinned,
        });
    }

    pub fn set_presence(&self, presence: Presence) {
        let _ = self.commands.try_send(Command::SetPresence(presence));
    }

    /// Disca agora (ignora o backoff), ex.: adicionar por userId.
    pub fn dial(&self, user_id: &str) {
        let _ = self.commands.try_send(Command::Dial(user_id.to_string()));
    }

    pub fn disconnect(&self, user_id: &str) {
        let _ = self
            .commands
            .try_send(Command::Disconnect(user_id.to_string()));
    }

    /// Envia DM; devolve se foi cifrada. Erro se offline ou se há
    /// pin/sessão mas o ratchet ainda não está pronto (não rebaixa
    /// para claro).
    pub async fn send_dm(&self, user_id: &str, message: DmWire) -> Result<bool, String> {
        let (reply, result) = oneshot::channel();
        self.commands
            .send(Command::SendDm {
                user_id: user_id.to_string(),
                message,
                reply,
            })
            .await
            .map_err(|_| "link de amigos encerrado".to_string())?;
        result
            .await
            .map_err(|_| "link de amigos encerrado".to_string())?
    }

    pub async fn send_receipt(&self, user_id: &str, receipt: Receipt) -> Result<bool, String> {
        let (reply, result) = oneshot::channel();
        self.commands
            .send(Command::SendReceipt {
                user_id: user_id.to_string(),
                receipt,
                reply,
            })
            .await
            .map_err(|_| "link de amigos encerrado".to_string())?;
        result
            .await
            .map_err(|_| "link de amigos encerrado".to_string())?
    }

    /// Pede o convite `LIRA-ALL` da sala atual do amigo (timeout 6 s).
    pub async fn request_room_entry(
        &self,
        user_id: &str,
        room_code: &str,
    ) -> Result<String, String> {
        let (reply, result) = oneshot::channel();
        self.commands
            .send(Command::RequestRoomEntry {
                user_id: user_id.to_string(),
                room_code: room_code.to_string(),
                reply,
            })
            .await
            .map_err(|_| "link de amigos encerrado".to_string())?;
        result
            .await
            .map_err(|_| "link de amigos encerrado".to_string())?
    }

    pub fn respond_room_entry(&self, user_id: &str, packet: RoomEntry) {
        let _ = self.commands.try_send(Command::RespondRoomEntry {
            user_id: user_id.to_string(),
            packet,
        });
    }

    pub fn stop(&self) {
        let _ = self.commands.try_send(Command::Stop);
    }
}

enum Internal {
    Channel {
        user_id: String,
        connection_id: String,
        channel: Arc<RTCDataChannel>,
    },
    Message {
        user_id: String,
        connection_id: String,
        data: Vec<u8>,
    },
    Open {
        user_id: String,
        connection_id: String,
    },
    Close {
        user_id: String,
        connection_id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkSerialization {
    Binary,
    Json,
}

impl LinkSerialization {
    fn from_offer(value: &str) -> Self {
        if value.eq_ignore_ascii_case("json") {
            Self::Json
        } else {
            // PeerJS `peer.connect(..., { reliable: true })` usa `binary` por padrão.
            Self::Binary
        }
    }
}

fn next_chunk_id(counter: &AtomicU32) -> u32 {
    loop {
        let current = counter.fetch_add(1, Ordering::Relaxed);
        if current != 0 {
            return current;
        }
    }
}

struct Link {
    connection_id: String,
    tier: usize,
    serialization: LinkSerialization,
    outgoing: bool,
    open: bool,
    pc: Arc<RTCPeerConnection>,
    channel: Option<Arc<RTCDataChannel>>,
    chunks: ChunkAssembler,
    next_chunk_id: AtomicU32,
    local_dtls: Option<String>,
    remote_dtls: Option<String>,
    remote_set: bool,
    queued_candidates: Vec<Value>,
    candidate_gate: Arc<Mutex<Option<Vec<Value>>>>,
    created: tokio::time::Instant,
    last_heard: tokio::time::Instant,
    last_ping: tokio::time::Instant,
}

type WsSenderSlot = Arc<Mutex<Option<WsSender>>>;

struct SignalingTierState {
    url: Option<String>,
    ws_sender: WsSenderSlot,
    registered: bool,
    retry_at: Option<tokio::time::Instant>,
    backoff: Duration,
}

struct Manager {
    config: FriendsConfig,
    ice_servers: Vec<IceServer>,
    api: webrtc::api::API,
    events: mpsc::Sender<FriendsEvent>,
    internal_tx: mpsc::Sender<Internal>,
    tiers: Vec<SignalingTierState>,
    signaling_announced: bool,
    dial_tier: BTreeMap<String, usize>,
    links: BTreeMap<String, Link>,
    redial: BTreeMap<String, (usize, tokio::time::Instant)>,
    sessions: SessionManager,
    ratchets: PairwiseRatchets,
    authenticated: BTreeSet<String>,
    presence_shared: BTreeSet<String>,
    pending_room_entries: BTreeMap<
        String,
        (
            String,
            tokio::time::Instant,
            oneshot::Sender<Result<String, String>>,
        ),
    >,
    last_presence_sent: tokio::time::Instant,
    last_ws_heartbeat: tokio::time::Instant,
}

impl Manager {
    fn any_tier_registered(&self) -> bool {
        self.tiers.iter().any(|tier| tier.registered)
    }

    async fn sync_signaling_status(&mut self) {
        let registered = self.any_tier_registered();
        if registered != self.signaling_announced {
            self.signaling_announced = registered;
            self.emit(FriendsEvent::Signaling(registered)).await;
        }
    }

    async fn emit(&self, event: FriendsEvent) {
        let _ = self.events.send(event).await;
    }

    async fn send_signal(&self, tier: usize, value: &Value) -> Result<(), String> {
        let Some(state) = self.tiers.get(tier) else {
            return Err("PeerServer inválido".to_string());
        };
        let mut slot = state.ws_sender.lock().await;
        let Some(sender) = slot.as_mut() else {
            return Err("PeerServer desconectado".to_string());
        };
        sender
            .send_text_owned(value.to_string())
            .await
            .map_err(|error| format!("envio ao PeerServer falhou: {error}"))?;
        sender
            .flush()
            .await
            .map_err(|error| format!("envio ao PeerServer falhou: {error}"))
    }

    async fn connect_signaling_tier(&mut self, tier: usize) -> Option<mpsc::Receiver<String>> {
        let url = self.tiers.get(tier)?.url.clone();
        let peer_id = friend_peer_id(&self.config.user_id);
        match connect_websocket(url.as_deref(), &peer_id).await {
            Ok((sender, incoming)) => {
                if let Some(state) = self.tiers.get(tier) {
                    *state.ws_sender.lock().await = Some(sender);
                }
                Some(incoming)
            }
            Err(error) => {
                // Só reporta erro se nenhum outro servidor de sinalização estiver ativo.
                if !self.any_tier_registered() && tier == 0 {
                    self.emit(FriendsEvent::Error(format!("Amigos do Lira: {error}")))
                        .await;
                }
                None
            }
        }
    }

    fn schedule_redial(&mut self, user_id: &str) {
        let attempts = self
            .redial
            .get(user_id)
            .map_or(0, |(attempts, _)| *attempts);
        let delay = REDIAL_DELAYS[attempts.min(REDIAL_DELAYS.len() - 1)];
        self.redial.insert(
            user_id.to_string(),
            (attempts + 1, tokio::time::Instant::now() + delay),
        );
    }

    async fn close_link(&mut self, user_id: &str, notify: bool) {
        if let Some(link) = self.links.remove(user_id) {
            let _ = link.pc.close().await;
        }
        self.authenticated.remove(user_id);
        self.sessions.remove_peer(user_id);
        self.ratchets.remove_session(user_id);
        self.presence_shared.remove(user_id);
        if let Some((_, _, reply)) = self.pending_room_entries.remove(user_id) {
            let _ = reply.send(Err(
                "A conexão com seu amigo foi encerrada antes de entrar na sala.".to_string(),
            ));
        }
        if notify {
            self.emit(FriendsEvent::LinkClose {
                user_id: user_id.to_string(),
            })
            .await;
        }
    }

    async fn send_dc(&self, user_id: &str, value: &Value) -> Result<(), String> {
        let link = self
            .links
            .get(user_id)
            .filter(|link| link.open)
            .ok_or_else(|| "amigo desconectado".to_string())?;
        let channel = link
            .channel
            .clone()
            .ok_or_else(|| "amigo desconectado".to_string())?;
        match link.serialization {
            LinkSerialization::Binary => {
                let frames =
                    binarypack::encode_frames(value, || next_chunk_id(&link.next_chunk_id))
                        .map_err(|error| format!("serialização BinaryPack: {error}"))?;
                for frame in frames {
                    channel
                        .send(&Bytes::from(frame))
                        .await
                        .map_err(|error| error.to_string())?;
                }
                Ok(())
            }
            LinkSerialization::Json => {
                let bytes = serde_json::to_vec(value).map_err(|_| "serialização".to_string())?;
                if bytes.len() > MAX_JSON_MESSAGE_BYTES {
                    return Err("mensagem acima do teto JSON do PeerJS".to_string());
                }
                // JSON do PeerJS é frame binário, não texto.
                channel
                    .send(&Bytes::from(bytes))
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            }
        }
    }

    async fn send_presence_to(&mut self, user_id: &str) {
        if !self.config.friends.iter().any(|friend| friend == user_id) {
            return;
        }
        // Com pin, presença só depois do handshake autenticado.
        if self.config.pinned.contains_key(user_id) && !self.authenticated.contains(user_id) {
            return;
        }
        let mut presence = self.config.presence.clone();
        presence.last_heartbeat = now_ms();
        if self
            .send_dc(user_id, &presence_packet(&presence))
            .await
            .is_ok()
        {
            self.presence_shared.insert(user_id.to_string());
        }
    }

    async fn start_handshake(&mut self, user_id: &str) {
        let (local_dtls, remote_dtls) = match self.links.get(user_id) {
            Some(link) => (link.local_dtls.clone(), link.remote_dtls.clone()),
            None => return,
        };
        match self.sessions.start_handshake(
            &self.config.identity,
            &self.config.user_id,
            user_id,
            local_dtls.as_deref(),
            remote_dtls.as_deref(),
            now_ms(),
        ) {
            Ok(payload) => {
                let _ = self.send_dc(user_id, &e2ee_hello_packet(&payload)).await;
            }
            Err(error) => {
                self.emit(FriendsEvent::Error(format!(
                    "Handshake com amigo falhou: {error}"
                )))
                .await;
            }
        }
    }

    async fn on_authenticated(&mut self, user_id: &str) {
        let Some(session) = self.sessions.session(user_id) else {
            return;
        };
        let (send_chain, recv_chain) = (session.send_chain_key, session.recv_chain_key);
        let identity_key = session.remote_identity_pub.clone();
        let fingerprint = session.remote_fingerprint.clone();
        self.ratchets.init_session(user_id, send_chain, recv_chain);
        if self.authenticated.insert(user_id.to_string()) {
            self.emit(FriendsEvent::Authenticated {
                user_id: user_id.to_string(),
                identity_key,
                fingerprint,
            })
            .await;
            if !self.presence_shared.contains(user_id) {
                self.send_presence_to(user_id).await;
            }
        }
    }

    fn wire_channel(&self, channel: Arc<RTCDataChannel>, user_id: &str, connection_id: &str) {
        let tx = self.internal_tx.clone();
        let (user, connection) = (user_id.to_string(), connection_id.to_string());
        channel.on_message(Box::new(move |message| {
            if message.data.len() <= MAX_FRIEND_FRAME_BYTES {
                let _ = tx.try_send(Internal::Message {
                    user_id: user.clone(),
                    connection_id: connection.clone(),
                    data: message.data.to_vec(),
                });
            }
            Box::pin(async {})
        }));
        let tx = self.internal_tx.clone();
        let (user, connection) = (user_id.to_string(), connection_id.to_string());
        channel.on_open(Box::new(move || {
            let _ = tx.try_send(Internal::Open {
                user_id: user.clone(),
                connection_id: connection.clone(),
            });
            Box::pin(async {})
        }));
        let tx = self.internal_tx.clone();
        let (user, connection) = (user_id.to_string(), connection_id.to_string());
        channel.on_close(Box::new(move || {
            let _ = tx.try_send(Internal::Close {
                user_id: user.clone(),
                connection_id: connection.clone(),
            });
            Box::pin(async {})
        }));
    }

    async fn new_pc(
        &mut self,
        user_id: &str,
        connection_id: &str,
        tier: usize,
        serialization: LinkSerialization,
        outgoing: bool,
    ) -> Result<Arc<RTCPeerConnection>, String> {
        let ws_sender = self
            .tiers
            .get(tier)
            .map(|state| state.ws_sender.clone())
            .ok_or_else(|| "PeerServer inválido".to_string())?;
        let config: RTCConfiguration =
            rtc_configuration(&self.ice_servers, self.config.ice_relay_only);
        let pc = Arc::new(
            self.api
                .new_peer_connection(config)
                .await
                .map_err(|error| error.to_string())?,
        );
        // Candidatos antes do OFFER/ANSWER ficam em fila (o PeerJS
        // descarta CANDIDATE de conexão que ainda não conhece).
        let gate: Arc<Mutex<Option<Vec<Value>>>> = Arc::new(Mutex::new(Some(Vec::new())));
        {
            let peer_id = friend_peer_id(user_id);
            let connection = connection_id.to_string();
            let gate = gate.clone();
            pc.on_ice_candidate(Box::new(move |candidate| {
                let ws_sender = ws_sender.clone();
                let peer_id = peer_id.clone();
                let connection = connection.clone();
                let gate = gate.clone();
                Box::pin(async move {
                    let Some(candidate) = candidate else { return };
                    let Ok(mut init) = candidate.to_json() else {
                        return;
                    };
                    if init.sdp_mid.as_deref() == Some("") {
                        init.sdp_mid = Some("0".to_string());
                    }
                    let Ok(value) = serde_json::to_value(&init) else {
                        return;
                    };
                    let queued = {
                        let mut gate = gate.lock().await;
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
                        let signal = build_candidate_signal(&peer_id, &connection, value);
                        let mut slot = ws_sender.lock().await;
                        if let Some(sender) = slot.as_mut() {
                            let _ = sender.send_text_owned(signal.to_string()).await;
                            let _ = sender.flush().await;
                        }
                    }
                })
            }));
        }
        {
            let tx = self.internal_tx.clone();
            let user = user_id.to_string();
            let connection = connection_id.to_string();
            pc.on_peer_connection_state_change(Box::new(move |state| {
                if matches!(
                    state,
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
                ) {
                    let _ = tx.try_send(Internal::Close {
                        user_id: user.clone(),
                        connection_id: connection.clone(),
                    });
                }
                Box::pin(async {})
            }));
        }
        if !outgoing {
            let tx = self.internal_tx.clone();
            let user = user_id.to_string();
            let connection = connection_id.to_string();
            let internal_tx = self.internal_tx.clone();
            pc.on_data_channel(Box::new(move |channel| {
                // Liga os handlers já no callback para não perder a
                // primeira mensagem (e2ee-hello) do par.
                let message_tx = internal_tx.clone();
                let (message_user, message_connection) = (user.clone(), connection.clone());
                channel.on_message(Box::new(move |message| {
                    if message.data.len() <= MAX_FRIEND_FRAME_BYTES {
                        let _ = message_tx.try_send(Internal::Message {
                            user_id: message_user.clone(),
                            connection_id: message_connection.clone(),
                            data: message.data.to_vec(),
                        });
                    }
                    Box::pin(async {})
                }));
                let open_tx = internal_tx.clone();
                let (open_user, open_connection) = (user.clone(), connection.clone());
                channel.on_open(Box::new(move || {
                    let _ = open_tx.try_send(Internal::Open {
                        user_id: open_user.clone(),
                        connection_id: open_connection.clone(),
                    });
                    Box::pin(async {})
                }));
                let close_tx = internal_tx.clone();
                let (close_user, close_connection) = (user.clone(), connection.clone());
                channel.on_close(Box::new(move || {
                    let _ = close_tx.try_send(Internal::Close {
                        user_id: close_user.clone(),
                        connection_id: close_connection.clone(),
                    });
                    Box::pin(async {})
                }));
                let _ = tx.try_send(Internal::Channel {
                    user_id: user.clone(),
                    connection_id: connection.clone(),
                    channel,
                });
                Box::pin(async {})
            }));
        }
        self.links.insert(
            user_id.to_string(),
            Link {
                connection_id: connection_id.to_string(),
                tier,
                serialization,
                outgoing,
                open: false,
                pc: pc.clone(),
                channel: None,
                chunks: ChunkAssembler::default(),
                next_chunk_id: AtomicU32::new(1),
                local_dtls: None,
                remote_dtls: None,
                remote_set: false,
                queued_candidates: Vec::new(),
                candidate_gate: gate,
                created: tokio::time::Instant::now(),
                last_heard: tokio::time::Instant::now(),
                last_ping: tokio::time::Instant::now(),
            },
        );
        Ok(pc)
    }

    async fn flush_candidates(&mut self, user_id: &str) {
        let Some(link) = self.links.get(user_id) else {
            return;
        };
        let connection_id = link.connection_id.clone();
        let tier = link.tier;
        let gate = link.candidate_gate.clone();
        let queued = gate.lock().await.take().unwrap_or_default();
        for candidate in queued {
            let _ = self
                .send_signal(
                    tier,
                    &build_candidate_signal(&friend_peer_id(user_id), &connection_id, candidate),
                )
                .await;
        }
    }

    fn pick_dial_tier(&self, user_id: &str) -> Option<usize> {
        let preferred = self.dial_tier.get(user_id).copied().unwrap_or(0);
        if self.tiers.get(preferred).is_some_and(|t| t.registered) {
            return Some(preferred);
        }
        self.tiers.iter().position(|t| t.registered)
    }

    async fn dial(&mut self, user_id: &str) {
        let Some(tier) = self.pick_dial_tier(user_id) else {
            return;
        };
        if user_id == self.config.user_id
            || self.links.contains_key(user_id)
            || self.links.len() >= MAX_LINKS
        {
            return;
        }
        let pending = self.links.values().filter(|link| !link.open).count();
        if pending >= MAX_PENDING_DIALS {
            return;
        }
        let Ok(uuid) = random_uuid_v4() else { return };
        let connection_id = format!("dc_{}", uuid.replace('-', ""));
        let result = async {
            let pc = self
                .new_pc(
                    user_id,
                    &connection_id,
                    tier,
                    LinkSerialization::Binary,
                    true,
                )
                .await?;
            let channel = pc
                .create_data_channel(
                    &connection_id,
                    Some(RTCDataChannelInit {
                        ordered: Some(true),
                        ..Default::default()
                    }),
                )
                .await
                .map_err(|error| error.to_string())?;
            self.wire_channel(channel.clone(), user_id, &connection_id);
            if let Some(link) = self.links.get_mut(user_id) {
                link.channel = Some(channel);
            }
            let offer = pc
                .create_offer(None)
                .await
                .map_err(|error| error.to_string())?;
            pc.set_local_description(offer)
                .await
                .map_err(|error| error.to_string())?;
            let local_sdp = pc
                .local_description()
                .await
                .map(|description| description.sdp)
                .ok_or_else(|| "SDP local indisponível".to_string())?;
            if let Some(link) = self.links.get_mut(user_id) {
                link.local_dtls = dtls_fingerprint_from_sdp(&local_sdp);
            }
            self.send_signal(
                tier,
                &build_offer_signal_with_serialization(
                    &friend_peer_id(user_id),
                    &connection_id,
                    &local_sdp,
                    serde_json::json!({}),
                    "binary",
                ),
            )
            .await?;
            Ok::<(), String>(())
        }
        .await;
        match result {
            Ok(()) => self.flush_candidates(user_id).await,
            Err(_) => {
                self.close_link(user_id, false).await;
                self.schedule_redial(user_id);
            }
        }
    }

    async fn handle_offer(
        &mut self,
        tier: usize,
        src: &str,
        connection_id: &str,
        serialization: &str,
        sdp: &str,
    ) {
        let Some(user_id) = user_id_from_friend_peer_id(src) else {
            return;
        };
        if user_id == self.config.user_id || sdp.len() > 64 * 1024 {
            return;
        }
        if let Some(existing) = self.links.get(&user_id) {
            if existing.connection_id == connection_id || existing.open {
                return;
            }
            // Glare: os dois discaram. O menor userId mantém a
            // discagem dele; o outro aceita a recebida.
            if existing.outgoing && self.config.user_id < user_id {
                return;
            }
            self.close_link(&user_id, false).await;
        }
        if self.links.len() >= MAX_LINKS {
            return;
        }
        self.dial_tier.insert(user_id.clone(), tier);
        let mode = LinkSerialization::from_offer(serialization);
        let result = async {
            let pc = self
                .new_pc(&user_id, connection_id, tier, mode, false)
                .await?;
            if let Some(link) = self.links.get_mut(&user_id) {
                link.remote_dtls = dtls_fingerprint_from_sdp(sdp);
            }
            let offer =
                RTCSessionDescription::offer(sdp.to_string()).map_err(|error| error.to_string())?;
            pc.set_remote_description(offer)
                .await
                .map_err(|error| error.to_string())?;
            let queued = match self.links.get_mut(&user_id) {
                Some(link) => {
                    link.remote_set = true;
                    std::mem::take(&mut link.queued_candidates)
                }
                None => Vec::new(),
            };
            for candidate in queued {
                if let Ok(init) = serde_json::from_value::<RTCIceCandidateInit>(candidate) {
                    let _ = pc.add_ice_candidate(init).await;
                }
            }
            let answer = pc
                .create_answer(None)
                .await
                .map_err(|error| error.to_string())?;
            pc.set_local_description(answer)
                .await
                .map_err(|error| error.to_string())?;
            let local_sdp = pc
                .local_description()
                .await
                .map(|description| description.sdp)
                .ok_or_else(|| "SDP local indisponível".to_string())?;
            if let Some(link) = self.links.get_mut(&user_id) {
                link.local_dtls = dtls_fingerprint_from_sdp(&local_sdp);
            }
            self.send_signal(tier, &build_answer_signal(src, connection_id, &local_sdp))
                .await?;
            Ok::<(), String>(())
        }
        .await;
        match result {
            Ok(()) => self.flush_candidates(&user_id).await,
            Err(_) => self.close_link(&user_id, false).await,
        }
    }

    async fn handle_signal(&mut self, tier: usize, text: &str) {
        match parse_peer_signal(text) {
            Ok(PeerSignal::Open { .. }) => {
                if let Some(state) = self.tiers.get_mut(tier) {
                    state.registered = true;
                    state.backoff = Duration::from_secs(2);
                }
                self.sync_signaling_status().await;
            }
            Ok(PeerSignal::IdTaken) => {
                if tier == 0 {
                    self.emit(FriendsEvent::Error(
                        "Seu código de amigo já está em uso em outra janela do Lira. Feche a outra janela para usar amigos aqui."
                            .to_string(),
                    ))
                    .await;
                }
                self.drop_signaling_tier(tier, Duration::from_secs(30))
                    .await;
            }
            Ok(PeerSignal::Error { message }) => {
                if !self.any_tier_registered() {
                    self.emit(FriendsEvent::Error(format!("Amigos do Lira: {message}")))
                        .await;
                }
            }
            Ok(PeerSignal::Offer {
                src,
                connection_id,
                connection_type,
                serialization,
                sdp,
                ..
            }) if connection_type == "data" => {
                self.handle_offer(tier, &src, &connection_id, &serialization, &sdp)
                    .await;
            }
            Ok(PeerSignal::Answer {
                src,
                connection_id,
                sdp,
                ..
            }) => {
                let Some(user_id) = user_id_from_friend_peer_id(&src) else {
                    return;
                };
                let pc = match self.links.get_mut(&user_id) {
                    Some(link)
                        if link.tier == tier
                            && link.connection_id == connection_id
                            && !link.remote_set =>
                    {
                        link.remote_dtls = dtls_fingerprint_from_sdp(&sdp);
                        link.remote_set = true;
                        Some((link.pc.clone(), std::mem::take(&mut link.queued_candidates)))
                    }
                    _ => None,
                };
                if let Some((pc, queued)) = pc
                    && let Ok(answer) = RTCSessionDescription::answer(sdp)
                    && pc.set_remote_description(answer).await.is_ok()
                {
                    for candidate in queued {
                        if let Ok(init) = serde_json::from_value::<RTCIceCandidateInit>(candidate) {
                            let _ = pc.add_ice_candidate(init).await;
                        }
                    }
                }
            }
            Ok(PeerSignal::Candidate {
                src,
                connection_id,
                candidate,
                ..
            }) => {
                let Some(user_id) = user_id_from_friend_peer_id(&src) else {
                    return;
                };
                let pc = match self.links.get_mut(&user_id) {
                    Some(link) if link.tier == tier && link.connection_id == connection_id => {
                        if link.remote_set {
                            Some(link.pc.clone())
                        } else {
                            if link.queued_candidates.len() < 64 {
                                link.queued_candidates.push(candidate.clone());
                            }
                            None
                        }
                    }
                    _ => None,
                };
                if let Some(pc) = pc
                    && let Ok(init) = serde_json::from_value::<RTCIceCandidateInit>(candidate)
                {
                    let _ = pc.add_ice_candidate(init).await;
                }
            }
            Ok(PeerSignal::Expire { src }) | Ok(PeerSignal::Leave { src }) => {
                if let Some(user_id) = user_id_from_friend_peer_id(&src)
                    && self
                        .links
                        .get(&user_id)
                        .is_some_and(|link| link.tier == tier && !link.open)
                {
                    self.close_link(&user_id, false).await;
                    // Se o amigo não está nesse servidor de sinalização e há outro
                    // tier registrado (ex.: render -> public 0.peerjs.com), tenta
                    // o próximo imediatamente antes de entrar em backoff.
                    let next_tier = (tier + 1) % self.tiers.len().max(1);
                    if next_tier != tier
                        && self.tiers.get(next_tier).is_some_and(|t| t.registered)
                        && self.dial_tier.get(&user_id).copied().unwrap_or(0) == tier
                    {
                        self.dial_tier.insert(user_id.clone(), next_tier);
                        self.dial(&user_id).await;
                    } else {
                        self.dial_tier.insert(user_id.clone(), 0);
                        self.schedule_redial(&user_id);
                    }
                }
            }
            _ => {}
        }
    }

    async fn drop_signaling_tier(&mut self, tier: usize, retry_in: Duration) {
        if let Some(state) = self.tiers.get_mut(tier) {
            state.registered = false;
            *state.ws_sender.lock().await = None;
            state.retry_at = Some(tokio::time::Instant::now() + retry_in);
        }
        self.sync_signaling_status().await;
    }

    async fn handle_packet(&mut self, user_id: &str, data: &[u8]) {
        let serialization = match self.links.get_mut(user_id) {
            Some(link) => {
                link.last_heard = tokio::time::Instant::now();
                link.serialization
            }
            None => return,
        };
        let value = match serialization {
            LinkSerialization::Binary => {
                let assembled = match binarypack::classify_frame(data) {
                    Ok(IncomingFrame::Close) => {
                        self.close_link(user_id, true).await;
                        return;
                    }
                    Ok(IncomingFrame::Chunk(chunk)) => {
                        let Some(full) = self
                            .links
                            .get_mut(user_id)
                            .and_then(|link| link.chunks.push(chunk))
                        else {
                            return;
                        };
                        Some(full)
                    }
                    Ok(IncomingFrame::Message) => None,
                    Err(_) => {
                        // Compatibilidade: se o par enviou JSON cru, aceita.
                        let Ok(val) = serde_json::from_slice::<Value>(data) else {
                            return;
                        };
                        return self.handle_decoded_packet(user_id, val).await;
                    }
                };
                let payload_bytes = assembled.as_deref().unwrap_or(data);
                let Ok(val) = binarypack::unpack_value(payload_bytes) else {
                    return;
                };
                val
            }
            LinkSerialization::Json => {
                let Ok(val) = serde_json::from_slice::<Value>(data) else {
                    return;
                };
                if val.pointer("/__peerData/type").and_then(Value::as_str) == Some("close") {
                    self.close_link(user_id, true).await;
                    return;
                }
                val
            }
        };
        self.handle_decoded_packet(user_id, value).await;
    }

    async fn handle_decoded_packet(&mut self, user_id: &str, value: Value) {
        let Some(packet) = FriendPacket::parse(&value, user_id, &self.config.user_id, now_ms())
        else {
            return;
        };
        match packet {
            FriendPacket::Ping => {}
            FriendPacket::Bye => {
                self.close_link(user_id, true).await;
                if self
                    .config
                    .contacts
                    .iter()
                    .any(|contact| contact == user_id)
                {
                    self.schedule_redial(user_id);
                }
            }
            FriendPacket::Presence(presence) => {
                // Presença só de amigo mútuo (está na nossa lista).
                if self.config.friends.iter().any(|friend| friend == user_id) {
                    self.emit(FriendsEvent::Presence {
                        user_id: user_id.to_string(),
                        presence,
                    })
                    .await;
                }
            }
            FriendPacket::Dm(message) => {
                if self.authenticated.contains(user_id)
                    || self.ratchets.has_session(user_id)
                    || self.config.pinned.contains_key(user_id)
                {
                    self.emit(FriendsEvent::Error(format!(
                        "DM sem criptografia bloqueada de {user_id} durante sessão E2EE."
                    )))
                    .await;
                    return;
                }
                self.emit(FriendsEvent::Dm {
                    user_id: user_id.to_string(),
                    message,
                    encrypted: false,
                })
                .await;
            }
            FriendPacket::Receipt(receipt) => {
                if self.authenticated.contains(user_id)
                    || self.ratchets.has_session(user_id)
                    || self.config.pinned.contains_key(user_id)
                {
                    return;
                }
                self.emit(FriendsEvent::Receipt {
                    user_id: user_id.to_string(),
                    receipt,
                })
                .await;
            }
            FriendPacket::E2eeHello(payload) => {
                let (local_dtls, remote_dtls) = match self.links.get(user_id) {
                    Some(link) => (link.local_dtls.clone(), link.remote_dtls.clone()),
                    None => return,
                };
                let expected = self.config.pinned.get(user_id).cloned();
                let result = self.sessions.handle_handshake(
                    &self.config.identity,
                    &payload,
                    &self.config.user_id,
                    local_dtls.as_deref(),
                    remote_dtls.as_deref(),
                    expected.as_deref(),
                    now_ms(),
                );
                match result {
                    Ok((new_session, reply)) => {
                        if let Some(reply) = reply {
                            let _ = self.send_dc(user_id, &e2ee_hello_packet(&reply)).await;
                        }
                        if new_session {
                            self.on_authenticated(user_id).await;
                        }
                    }
                    Err(error) => {
                        self.emit(FriendsEvent::Error(format!(
                            "Handshake E2EE rejeitado de {user_id}: {error}"
                        )))
                        .await;
                        self.close_link(user_id, true).await;
                    }
                }
            }
            FriendPacket::E2ee { kind, envelope } => {
                if !self.authenticated.contains(user_id) || !self.ratchets.has_session(user_id) {
                    return;
                }
                let Ok(decoded) = self.ratchets.decrypt_json(user_id, &envelope) else {
                    self.emit(FriendsEvent::Error(format!(
                        "Falha ao descriptografar pacote E2EE de {user_id}."
                    )))
                    .await;
                    return;
                };
                match kind {
                    E2eeKind::Dm => {
                        let raw = decoded.get("message").cloned().unwrap_or(decoded);
                        if let Some(message) =
                            DmWire::parse(&raw, user_id, &self.config.user_id, now_ms())
                        {
                            self.emit(FriendsEvent::Dm {
                                user_id: user_id.to_string(),
                                message,
                                encrypted: true,
                            })
                            .await;
                        }
                    }
                    E2eeKind::Receipt => {
                        let raw = decoded.get("receipt").cloned().unwrap_or(decoded);
                        if let Some(FriendPacket::Receipt(receipt)) = FriendPacket::parse(
                            &serde_json::json!({ "t": "receipt", "receipt": raw }),
                            user_id,
                            &self.config.user_id,
                            now_ms(),
                        ) {
                            self.emit(FriendsEvent::Receipt {
                                user_id: user_id.to_string(),
                                receipt,
                            })
                            .await;
                        }
                    }
                    E2eeKind::RoomEntry => {
                        let Some(packet) = RoomEntry::parse(&decoded) else {
                            return;
                        };
                        match packet {
                            RoomEntry::Request {
                                request_id,
                                room_code,
                            } => {
                                self.emit(FriendsEvent::RoomEntryRequest {
                                    user_id: user_id.to_string(),
                                    request_id,
                                    room_code,
                                })
                                .await;
                            }
                            RoomEntry::ResponseInvite { request_id, invite } => {
                                if let Some((pending_id, _, reply)) =
                                    self.pending_room_entries.remove(user_id)
                                    && pending_id == request_id
                                {
                                    let _ = reply.send(Ok(invite));
                                }
                            }
                            RoomEntry::ResponseError { request_id, error } => {
                                if let Some((pending_id, _, reply)) =
                                    self.pending_room_entries.remove(user_id)
                                    && pending_id == request_id
                                {
                                    let _ =
                                        reply.send(Err(RoomEntry::error_pt(&error).to_string()));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    async fn send_encrypted(
        &mut self,
        user_id: &str,
        kind: E2eeKind,
        payload: Value,
    ) -> Result<(), String> {
        let envelope = self
            .ratchets
            .encrypt_json(user_id, &self.config.user_id, user_id, &payload)
            .map_err(|error| error.to_string())?;
        self.send_dc(user_id, &e2ee_packet(kind, &envelope)).await
    }

    async fn send_dm(&mut self, user_id: &str, message: DmWire) -> Result<bool, String> {
        if self.ratchets.has_session(user_id) && self.authenticated.contains(user_id) {
            self.send_encrypted(
                user_id,
                E2eeKind::Dm,
                serde_json::json!({ "message": message.to_value() }),
            )
            .await?;
            return Ok(true);
        }
        if self.authenticated.contains(user_id) || self.config.pinned.contains_key(user_id) {
            return Err(
                "Ainda não há uma conexão autenticada com seu amigo. Tente novamente em instantes."
                    .to_string(),
            );
        }
        self.send_dc(user_id, &dm_packet(&message)).await?;
        Ok(false)
    }

    async fn tick(&mut self) {
        let now = tokio::time::Instant::now();
        if self.any_tier_registered() {
            let contacts = self.config.contacts.clone();
            for contact in contacts {
                if self.links.contains_key(&contact) {
                    continue;
                }
                let due = self.redial.get(&contact).is_none_or(|(_, at)| *at <= now);
                if due {
                    self.dial(&contact).await;
                }
            }
        }
        let mut to_close = Vec::new();
        let mut to_ping = Vec::new();
        for (user_id, link) in &mut self.links {
            if link.open {
                if now.duration_since(link.last_heard) > LINK_TIMEOUT {
                    to_close.push(user_id.clone());
                } else if now.duration_since(link.last_ping) >= PING_INTERVAL {
                    link.last_ping = now;
                    to_ping.push(user_id.clone());
                }
            } else if now.duration_since(link.created) > CONNECT_TIMEOUT {
                to_close.push(user_id.clone());
            }
        }
        for user_id in to_ping {
            let _ = self.send_dc(&user_id, &ping_packet()).await;
        }
        for user_id in to_close {
            let was_open = self.links.get(&user_id).is_some_and(|link| link.open);
            self.close_link(&user_id, was_open).await;
            if self
                .config
                .contacts
                .iter()
                .any(|contact| contact == &user_id)
            {
                self.schedule_redial(&user_id);
            }
        }
        if now.duration_since(self.last_presence_sent) >= PRESENCE_RESEND {
            self.last_presence_sent = now;
            let friends = self.config.friends.clone();
            for friend in friends {
                if self.links.get(&friend).is_some_and(|link| link.open) {
                    self.send_presence_to(&friend).await;
                }
            }
        }
        let expired: Vec<String> = self
            .pending_room_entries
            .iter()
            .filter(|(_, (_, deadline, _))| *deadline <= now)
            .map(|(user_id, _)| user_id.clone())
            .collect();
        for user_id in expired {
            if let Some((_, _, reply)) = self.pending_room_entries.remove(&user_id) {
                let _ = reply.send(Err(
                    "Seu amigo não respondeu ao pedido para entrar. Tente novamente ou peça a ele um convite."
                        .to_string(),
                ));
            }
        }
        if now.duration_since(self.last_ws_heartbeat) >= Duration::from_secs(20) {
            self.last_ws_heartbeat = now;
            let heartbeat = build_heartbeat_signal();
            for tier_idx in 0..self.tiers.len() {
                if self.tiers[tier_idx].registered {
                    let _ = self.send_signal(tier_idx, &heartbeat).await;
                }
            }
        }
    }
}

/// Sobe o link de amigos numa task. Para com [`FriendsHandle::stop`]
/// ou quando o receptor de eventos cai.
pub fn spawn_friends(config: FriendsConfig, events: mpsc::Sender<FriendsEvent>) -> FriendsHandle {
    let (commands, mut command_rx) = mpsc::channel::<Command>(64);
    tokio::spawn(async move {
        let ice_servers = match config.ice_servers.clone() {
            Some(servers) => servers,
            None => tokio::task::spawn_blocking(fetch_turn_servers)
                .await
                .unwrap_or_else(|_| default_stun_servers()),
        };
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        }
        let mut settings = SettingEngine::default();
        settings.set_include_loopback_candidate(true);
        settings.set_ice_multicast_dns_mode(webrtc::ice::mdns::MulticastDnsMode::Disabled);
        let api = APIBuilder::new().with_setting_engine(settings).build();
        let (internal_tx, mut internal_rx) = mpsc::channel::<Internal>(256);
        let tier_urls: Vec<Option<String>> = match &config.signaling_url {
            Some(url) => vec![Some(url.clone())],
            None => vec![None, Some(PUBLIC_SIGNALING_WSS.to_string())],
        };
        let now = tokio::time::Instant::now();
        let tiers: Vec<SignalingTierState> = tier_urls
            .into_iter()
            .map(|url| SignalingTierState {
                url,
                ws_sender: Arc::new(Mutex::new(None)),
                registered: false,
                retry_at: Some(now),
                backoff: Duration::from_secs(2),
            })
            .collect();
        let (ws_signal_tx, mut ws_signal_rx) = mpsc::channel::<(usize, Option<String>)>(128);
        let mut tier_connected = vec![false; tiers.len()];
        let mut manager = Manager {
            config,
            ice_servers,
            api,
            events,
            internal_tx,
            tiers,
            signaling_announced: false,
            dial_tier: BTreeMap::new(),
            links: BTreeMap::new(),
            redial: BTreeMap::new(),
            sessions: SessionManager::new(),
            ratchets: PairwiseRatchets::new(),
            authenticated: BTreeSet::new(),
            presence_shared: BTreeSet::new(),
            pending_room_entries: BTreeMap::new(),
            last_presence_sent: now,
            last_ws_heartbeat: now,
        };
        let mut ticker = tokio::time::interval(TICK);
        loop {
            tokio::select! {
                command = command_rx.recv() => {
                    match command {
                        Some(Command::SetContacts { friends, contacts, pinned }) => {
                            manager.config.friends = friends;
                            manager.config.contacts = contacts;
                            manager.config.pinned = pinned;
                            manager.redial.retain(|user_id, _| {
                                manager.config.contacts.iter().any(|c| c == user_id)
                            });
                            // Amigo novo (aceite) recebe presença já,
                            // sem esperar o reenvio periódico.
                            let friends = manager.config.friends.clone();
                            for friend in friends {
                                if manager.links.get(&friend).is_some_and(|link| link.open) {
                                    manager.send_presence_to(&friend).await;
                                }
                            }
                        }
                        Some(Command::SetPresence(presence)) => {
                            manager.config.presence = presence;
                            let friends = manager.config.friends.clone();
                            for friend in friends {
                                if manager.links.get(&friend).is_some_and(|link| link.open) {
                                    manager.send_presence_to(&friend).await;
                                }
                            }
                        }
                        Some(Command::Dial(user_id)) => {
                            manager.redial.remove(&user_id);
                            if !manager.config.contacts.iter().any(|c| c == &user_id) {
                                manager.config.contacts.push(user_id.clone());
                            }
                            manager.dial(&user_id).await;
                        }
                        Some(Command::Disconnect(user_id)) => {
                            manager.close_link(&user_id, true).await;
                        }
                        Some(Command::SendDm { user_id, message, reply }) => {
                            let result = manager.send_dm(&user_id, message).await;
                            let _ = reply.send(result);
                        }
                        Some(Command::SendReceipt { user_id, receipt, reply }) => {
                            let result = if manager.ratchets.has_session(&user_id)
                                && manager.authenticated.contains(&user_id)
                            {
                                manager.send_encrypted(
                                    &user_id,
                                    E2eeKind::Receipt,
                                    serde_json::json!({ "receipt": receipt.to_value() }),
                                ).await.map(|()| true)
                            } else if manager.authenticated.contains(&user_id)
                                || manager.config.pinned.contains_key(&user_id)
                            {
                                Err("sessão E2EE ainda não pronta".to_string())
                            } else {
                                manager.send_dc(&user_id, &receipt_packet(&receipt))
                                    .await.map(|()| false)
                            };
                            let _ = reply.send(result);
                        }
                        Some(Command::RequestRoomEntry { user_id, room_code, reply }) => {
                            if !manager.config.friends.iter().any(|f| f == &user_id) {
                                let _ = reply.send(Err(RoomEntry::error_pt("not-friends").to_string()));
                            } else if !manager.links.get(&user_id).is_some_and(|link| link.open) {
                                let _ = reply.send(Err("Seu amigo está desconectado. Confira se ele ainda está online.".to_string()));
                            } else if !manager.authenticated.contains(&user_id)
                                || !manager.ratchets.has_session(&user_id)
                            {
                                let _ = reply.send(Err("Ainda não há uma conexão autenticada com seu amigo. Tente novamente em instantes.".to_string()));
                            } else if manager.pending_room_entries.contains_key(&user_id) {
                                let _ = reply.send(Err("Já existe uma tentativa de entrada na sala deste amigo.".to_string()));
                            } else {
                                match random_uuid_v4() {
                                    Ok(request_id) => {
                                        let packet = RoomEntry::Request {
                                            request_id: request_id.clone(),
                                            room_code,
                                        };
                                        match manager.send_encrypted(&user_id, E2eeKind::RoomEntry, packet.to_value()).await {
                                            Ok(()) => {
                                                manager.pending_room_entries.insert(
                                                    user_id,
                                                    (request_id, tokio::time::Instant::now() + ROOM_ENTRY_TIMEOUT, reply),
                                                );
                                            }
                                            Err(error) => { let _ = reply.send(Err(error)); }
                                        }
                                    }
                                    Err(_) => { let _ = reply.send(Err("Não foi possível criar o pedido.".to_string())); }
                                }
                            }
                        }
                        Some(Command::RespondRoomEntry { user_id, packet }) => {
                            let _ = manager.send_encrypted(&user_id, E2eeKind::RoomEntry, packet.to_value()).await;
                        }
                        Some(Command::Stop) | None => {
                            let open: Vec<String> = manager.links.iter()
                                .filter(|(_, link)| link.open)
                                .map(|(user_id, _)| user_id.clone())
                                .collect();
                            for user_id in open {
                                let _ = manager.send_dc(&user_id, &bye_packet()).await;
                            }
                            let users: Vec<String> = manager.links.keys().cloned().collect();
                            for user_id in users {
                                manager.close_link(&user_id, false).await;
                            }
                            return;
                        }
                    }
                }
                internal = internal_rx.recv() => {
                    match internal {
                        Some(Internal::Channel { user_id, connection_id, channel }) => {
                            if let Some(link) = manager.links.get_mut(&user_id)
                                && link.connection_id == connection_id
                            {
                                link.channel = Some(channel);
                            }
                        }
                        Some(Internal::Open { user_id, connection_id }) => {
                            let opened = match manager.links.get_mut(&user_id) {
                                Some(link) if link.connection_id == connection_id && !link.open => {
                                    link.open = true;
                                    link.last_heard = tokio::time::Instant::now();
                                    link.last_ping = tokio::time::Instant::now();
                                    true
                                }
                                _ => false,
                            };
                            if opened {
                                manager.redial.remove(&user_id);
                                manager.emit(FriendsEvent::LinkOpen { user_id: user_id.clone() }).await;
                                manager.start_handshake(&user_id).await;
                                if !manager.config.pinned.contains_key(&user_id) {
                                    manager.send_presence_to(&user_id).await;
                                }
                            }
                        }
                        Some(Internal::Message { user_id, connection_id, data }) => {
                            if manager.links.get(&user_id)
                                .is_some_and(|link| link.connection_id == connection_id)
                            {
                                manager.handle_packet(&user_id, &data).await;
                            }
                        }
                        Some(Internal::Close { user_id, connection_id }) => {
                            if manager.links.get(&user_id)
                                .is_some_and(|link| link.connection_id == connection_id)
                            {
                                let was_open = manager.links.get(&user_id).is_some_and(|link| link.open);
                                manager.close_link(&user_id, was_open).await;
                                if manager.config.contacts.iter().any(|c| c == &user_id) {
                                    manager.schedule_redial(&user_id);
                                }
                            }
                        }
                        None => return,
                    }
                }
                Some((tier, signal)) = ws_signal_rx.recv() => {
                    match signal {
                        Some(text) => manager.handle_signal(tier, &text).await,
                        None => {
                            if let Some(slot) = tier_connected.get_mut(tier) {
                                *slot = false;
                            }
                            let needs_backoff = manager
                                .tiers
                                .get(tier)
                                .is_some_and(|state| {
                                    state
                                        .retry_at
                                        .is_none_or(|at| at <= tokio::time::Instant::now())
                                });
                            if needs_backoff {
                                let backoff = manager.tiers[tier].backoff;
                                manager.tiers[tier].backoff =
                                    (backoff * 2).min(Duration::from_secs(30));
                                manager.drop_signaling_tier(tier, backoff).await;
                            } else if let Some(state) = manager.tiers.get_mut(tier) {
                                // Retry já agendado (ex.: ID-TAKEN 30 s).
                                state.registered = false;
                                *state.ws_sender.lock().await = None;
                                manager.sync_signaling_status().await;
                            }
                        }
                    }
                }
                _ = ticker.tick() => {
                    let now = tokio::time::Instant::now();
                    for tier in 0..manager.tiers.len() {
                        let due = !tier_connected[tier]
                            && manager.tiers[tier].retry_at.is_some_and(|at| at <= now);
                        if !due {
                            continue;
                        }
                        manager.tiers[tier].retry_at = None;
                        if let Some(mut incoming) = manager.connect_signaling_tier(tier).await {
                            tier_connected[tier] = true;
                            let tx = ws_signal_tx.clone();
                            tokio::spawn(async move {
                                while let Some(text) = incoming.recv().await {
                                    if tx.send((tier, Some(text))).await.is_err() {
                                        return;
                                    }
                                }
                                let _ = tx.send((tier, None)).await;
                            });
                        } else {
                            let backoff = manager.tiers[tier].backoff;
                            manager.tiers[tier].backoff =
                                (backoff * 2).min(Duration::from_secs(30));
                            manager.tiers[tier].retry_at =
                                Some(tokio::time::Instant::now() + backoff);
                        }
                    }
                    manager.tick().await;
                }
            }
        }
    });
    FriendsHandle { commands }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::collections::HashMap;
    use tokio_util::compat::TokioAsyncReadCompatExt as _;

    #[test]
    fn link_serialization_defaults_to_binary_and_respects_json() {
        assert_eq!(LinkSerialization::from_offer(""), LinkSerialization::Binary);
        assert_eq!(
            LinkSerialization::from_offer("binary"),
            LinkSerialization::Binary
        );
        assert_eq!(
            LinkSerialization::from_offer("default"),
            LinkSerialization::Binary
        );
        assert_eq!(
            LinkSerialization::from_offer("json"),
            LinkSerialization::Json
        );
        assert_eq!(
            LinkSerialization::from_offer("JSON"),
            LinkSerialization::Json
        );
    }

    /// Dois managers reais conversando por PeerServer fake em
    /// loopback: presença mútua, DM cifrada pelo ratchet e
    /// room-entry cifrado. Requer UDP loopback (ICE) ou TURN/TCP
    /// relay-only via LIRA_TEST_TURN_URL/USER/PASS (VM bloqueia UDP).
    #[tokio::test]
    #[ignore = "requer UDP loopback ou TURN local para ICE"]
    async fn two_friends_presence_dm_and_room_entry_over_loopback() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        type WsSender =
            soketto::connection::Sender<tokio_util::compat::Compat<tokio::net::TcpStream>>;
        let peers: Arc<Mutex<HashMap<String, WsSender>>> = Arc::new(Mutex::new(HashMap::new()));
        tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    return;
                };
                let peers = peers.clone();
                tokio::spawn(async move {
                    let mut server = soketto::handshake::Server::new(tcp.compat());
                    let Ok(request) = server.receive_request().await else {
                        return;
                    };
                    let path = request.path().to_string();
                    let peer_id = path
                        .split("id=")
                        .nth(1)
                        .and_then(|rest| rest.split('&').next())
                        .unwrap_or_default()
                        .to_string();
                    let key = request.key();
                    if server
                        .send_response(&soketto::handshake::server::Response::Accept {
                            key,
                            protocol: None,
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let mut builder = server.into_builder();
                    builder.set_max_message_size(256 * 1024);
                    let (sender, mut receiver) = builder.finish();
                    peers.lock().await.insert(peer_id.clone(), sender);
                    if let Some(sender) = peers.lock().await.get_mut(&peer_id) {
                        let _ = sender
                            .send_text(
                                &serde_json::json!({ "type": "OPEN", "payload": peer_id })
                                    .to_string(),
                            )
                            .await;
                        let _ = sender.flush().await;
                    }
                    let mut buffer = Vec::new();
                    loop {
                        buffer.clear();
                        match receiver.receive_data(&mut buffer).await {
                            Ok(_) => {
                                let Ok(mut value) = serde_json::from_slice::<Value>(&buffer) else {
                                    continue;
                                };
                                let Some(dst) =
                                    value.get("dst").and_then(Value::as_str).map(str::to_string)
                                else {
                                    continue; // HEARTBEAT etc.
                                };
                                value["src"] = Value::String(peer_id.clone());
                                if let Some(sender) = peers.lock().await.get_mut(&dst) {
                                    let _ = sender.send_text(&value.to_string()).await;
                                    let _ = sender.flush().await;
                                }
                            }
                            Err(_) => return,
                        }
                    }
                });
            }
        });

        let turn: Option<Vec<IceServer>> = std::env::var("LIRA_TEST_TURN_URL").ok().map(|url| {
            vec![IceServer {
                urls: vec![url],
                username: Some(
                    std::env::var("LIRA_TEST_TURN_USER").unwrap_or_else(|_| "lira".into()),
                ),
                credential: Some(
                    std::env::var("LIRA_TEST_TURN_PASS").unwrap_or_else(|_| "lira-local".into()),
                ),
            }]
        });
        let relay_only = turn.is_some();
        let ana = "u-aaaaaaaaaaaaaaaaaaaa";
        let bia = "u-bbbbbbbbbbbbbbbbbbbb";
        let config = |me: &str, other: &str, name: &str| FriendsConfig {
            user_id: me.to_string(),
            identity: Identity::generate().unwrap(),
            signaling_url: Some(format!("ws://127.0.0.1:{port}/peerjs")),
            ice_servers: turn.clone(),
            ice_relay_only: relay_only,
            friends: vec![other.to_string()],
            contacts: vec![other.to_string()],
            pinned: BTreeMap::new(),
            presence: Presence::local(me, name, Some(("SALA1", "Sala da Ana")), now_ms()),
        };
        let (ana_tx, mut ana_rx) = mpsc::channel::<FriendsEvent>(64);
        let (bia_tx, mut bia_rx) = mpsc::channel::<FriendsEvent>(64);
        let ana_handle = spawn_friends(config(ana, bia, "Ana"), ana_tx);
        let bia_handle = spawn_friends(config(bia, ana, "Bia"), bia_tx);

        // Presença + autenticação dos dois lados.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let (mut ana_ready, mut bia_ready) = (false, false);
        while !(ana_ready && bia_ready) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timeout presença/auth"
            );
            tokio::select! {
                Some(event) = ana_rx.recv() => {
                    if matches!(event, FriendsEvent::Authenticated { .. }) {
                        ana_ready = true;
                    }
                }
                Some(event) = bia_rx.recv() => {
                    if matches!(event, FriendsEvent::Presence { presence: Some(_), .. }) {
                        bia_ready = true;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }

        // DM cifrada Ana -> Bia.
        let wire = DmWire {
            id: "dm-teste-1".to_string(),
            sender_id: ana.to_string(),
            sender_name: "Ana".to_string(),
            recipient_id: bia.to_string(),
            content: "oi, Bia".to_string(),
            timestamp: now_ms(),
            friend_request: None,
        };
        let encrypted = ana_handle.send_dm(bia, wire).await.unwrap();
        assert!(encrypted, "DM entre amigos autenticados deve ser cifrada");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            assert!(tokio::time::Instant::now() < deadline, "timeout DM");
            if let Ok(Some(FriendsEvent::Dm {
                message, encrypted, ..
            })) = tokio::time::timeout(Duration::from_secs(2), bia_rx.recv()).await
            {
                assert!(encrypted);
                assert_eq!(message.content, "oi, Bia");
                break;
            }
        }

        // Room-entry cifrado Bia -> Ana, Ana responde convite.
        let entry = tokio::spawn({
            let bia_handle = bia_handle.clone();
            async move { bia_handle.request_room_entry(ana, "SALA1").await }
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            assert!(tokio::time::Instant::now() < deadline, "timeout room-entry");
            if let Ok(Some(FriendsEvent::RoomEntryRequest {
                user_id,
                request_id,
                room_code,
            })) = tokio::time::timeout(Duration::from_secs(2), ana_rx.recv()).await
            {
                assert_eq!(room_code, "SALA1");
                ana_handle.respond_room_entry(
                    &user_id,
                    RoomEntry::ResponseInvite {
                        request_id,
                        invite: "LIRA-ALL:teste".to_string(),
                    },
                );
                break;
            }
        }
        assert_eq!(entry.await.unwrap().unwrap(), "LIRA-ALL:teste");
        ana_handle.stop();
        bia_handle.stop();
    }
}
