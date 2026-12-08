//! Transporte convidado 100% Rust para conversar com o Lira normal.
//!
//! Fluxo: PeerServer (WSS, code.run) -> oferta WebRTC com data channel
//! reliable e serialização `json` do PeerJS -> handshake E2EE com binding
//! DTLS conferindo o `hostKeyFp` do convite -> `PLAYER_JOIN` mínimo ->
//! roster/canais -> chat de grupo cifrado (Sender Keys escopo `room`),
//! com handshake pairwise via relay do host para cada participante.
//!
//! Armadilhas do PeerJS (verificadas no bundle 1.5.4):
//! - o default do Lira é BinaryPack; quem oferece escolhe, e nós
//!   declaramos `serialization: "json"` no OFFER;
//! - o JSON do PeerJS viaja como frame **binário** SCTP (TextEncoder),
//!   não como texto — enviar `send_text` quebra o host;
//! - mensagem JSON >= 16300 bytes é recusada pelo serializer (sem
//!   chunking no modo json): mapa/assets grandes do host simplesmente
//!   não chegam (e nós os ignoraríamos), e nosso envio respeita o teto.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures::io::{AsyncRead, AsyncWrite};
use serde_json::Value;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::compat::TokioAsyncReadCompatExt;
use webrtc::api::{APIBuilder, setting_engine::SettingEngine};
use webrtc::data_channel::{RTCDataChannel, data_channel_init::RTCDataChannelInit};
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;

use super::{
    CompatError, GroupEnvelope, HandshakePayload, IceServer, Identity, PairwiseRatchets,
    ParsedInvite, PeerSignal, SIGNALING_HOST, SenderKeyDistribution, SenderKeys, SessionManager,
    TURN_CREDENTIALS_URL, TURN_METERED_URL, build_candidate_signal, build_group_chat_payload,
    build_heartbeat_signal, build_leave_signal, build_offer_signal, build_player_join,
    default_stun_servers, dtls_fingerprint_from_sdp, fingerprint_of_public_key_b64, guest_peer_id,
    network_message, parse_peer_signal, parse_turn_response, random_uuid_v4, validate_chat_message,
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
    pub identity_key: Option<String>,
    pub e2ee_version: u64,
    pub is_host: bool,
}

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
    Channels(Vec<ChannelInfo>),
    Chat(Value),
    System(String),
    Closed(String),
}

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
}

enum Command {
    SendChat {
        channel_id: String,
        content: String,
        reply: oneshot::Sender<Result<()>>,
    },
    Close,
}

pub struct GuestClient {
    peer_id: String,
    host_peer_id: String,
    room: String,
    events: mpsc::Receiver<GuestEvent>,
    commands: mpsc::Sender<Command>,
}

impl GuestClient {
    pub fn peer_id(&self) -> &str {
        &self.peer_id
    }

    pub fn host_peer_id(&self) -> &str {
        &self.host_peer_id
    }

    pub fn room(&self) -> &str {
        &self.room
    }

    pub fn events(&mut self) -> &mut mpsc::Receiver<GuestEvent> {
        &mut self.events
    }

    pub async fn send_group_chat(&self, channel_id: &str, content: &str) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.commands
            .send(Command::SendChat {
                channel_id: channel_id.to_string(),
                content: content.to_string(),
                reply,
            })
            .await
            .map_err(|_| TransportError("cliente encerrado".to_string()))?;
        result
            .await
            .map_err(|_| TransportError("cliente encerrado".to_string()))?
    }

    pub async fn close(self) {
        let _ = self.commands.send(Command::Close).await;
    }
}

trait WsStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> WsStream for T {}

type WsSender = soketto::connection::Sender<Box<dyn WsStream>>;

async fn connect_websocket(
    signaling_url: Option<&str>,
    peer_id: &str,
) -> Result<(WsSender, mpsc::Receiver<String>)> {
    let token = random_uuid_v4()?;
    let (host, resource, secure, connect_host) = match signaling_url {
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
            (
                format!("{host}:{port}"),
                resource,
                parsed.scheme() == "wss",
                format!("{host}:{port}"),
            )
        }
        None => (
            SIGNALING_HOST.to_string(),
            "/peerjs".to_string(),
            true,
            format!("{SIGNALING_HOST}:443"),
        ),
    };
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
        let server_name = rustls::pki_types::ServerName::try_from(SIGNALING_HOST)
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

fn fetch_turn_servers() -> Vec<IceServer> {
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

/// Conecta como convidado e só retorna depois do handshake E2EE com o
/// host verificado e do `PLAYER_JOIN` enviado.
pub async fn connect_guest(config: GuestConfig) -> Result<GuestClient> {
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
    let rtc_config = RTCConfiguration {
        ice_servers: ice_servers
            .iter()
            .map(|server| RTCIceServer {
                urls: server.urls.clone(),
                username: server.username.clone().unwrap_or_default(),
                credential: server.credential.clone().unwrap_or_default(),
            })
            .collect(),
        ..Default::default()
    };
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

    let (dc_tx, dc_rx) = mpsc::channel::<Vec<u8>>(256);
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
        &build_offer_signal(&invite.host_peer_id, &connection_id, &local_sdp, metadata),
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
                }) if src == invite.host_peer_id && answer_connection == connection_id => {
                    remote_sdp = Some(sdp);
                }
                Ok(PeerSignal::Candidate {
                    src,
                    connection_id: candidate_connection,
                    candidate,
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

    let (events_tx, events_rx) = mpsc::channel::<GuestEvent>(256);
    let (commands_tx, commands_rx) = mpsc::channel::<Command>(32);
    let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();
    let state = GuestState {
        config,
        peer_id: peer_id.clone(),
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
        events: events_tx,
        ready: Some(ready_tx),
    };
    tokio::spawn(state.run(ws_incoming, dc_rx, closed_rx, commands_rx));
    match tokio::time::timeout(Duration::from_secs(20), ready_rx).await {
        Ok(Ok(Ok(()))) => Ok(GuestClient {
            peer_id,
            host_peer_id: invite.host_peer_id.clone(),
            room: invite.room.clone(),
            events: events_rx,
            commands: commands_tx,
        }),
        Ok(Ok(Err(error))) => Err(error),
        _ => terr("timeout no handshake E2EE com o host"),
    }
}

struct PendingChat {
    channel_id: String,
    content: String,
    reply: oneshot::Sender<Result<()>>,
    deadline: tokio::time::Instant,
}

struct GuestState {
    config: GuestConfig,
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
    events: mpsc::Sender<GuestEvent>,
    ready: Option<oneshot::Sender<Result<()>>>,
}

impl GuestState {
    fn host_peer_id(&self) -> &str {
        &self.config.invite.host_peer_id
    }

    async fn send_dc(&self, message: &Value) -> Result<()> {
        let bytes = serde_json::to_vec(message)
            .map_err(|_| TransportError("serialização da mensagem".to_string()))?;
        if bytes.len() > MAX_JSON_MESSAGE_BYTES {
            return terr("mensagem acima do teto JSON do PeerJS (16300 bytes)");
        }
        // JSON do PeerJS é frame binário, não texto.
        self.channel
            .send(&Bytes::from(bytes))
            .await
            .map_err(|error| TransportError(error.to_string()))?;
        Ok(())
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
        let (send_chain, recv_chain) = (session.send_chain_key, session.recv_chain_key);
        self.ratchets.init_session(peer_id, send_chain, recv_chain);
        if peer_id == self.host_peer_id() && !self.joined {
            let fingerprint = session.remote_fingerprint.clone();
            let sas_code = session.sas_code.clone();
            let join = build_player_join(
                &self.peer_id,
                &self.config.game_id,
                &self.config.name,
                &self.config.identity,
                now_ms(),
            );
            match join {
                Ok(join) => match self.send_dc(&join).await {
                    Ok(()) => {
                        self.joined = true;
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
                if let Some(message) = plain.get("message") {
                    if validate_chat_message(message).is_ok()
                        && message.get("senderId").and_then(Value::as_str)
                            == Some(envelope.sender_id.as_str())
                    {
                        let _ = self.events.send(GuestEvent::Chat(message.clone())).await;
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

    async fn handle_dc_message(&mut self, bytes: &[u8]) {
        let Ok(message) = serde_json::from_slice::<Value>(bytes) else {
            return;
        };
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
            "E2EE_KEY_DISTRIBUTION" => {
                if payload.get("to").and_then(Value::as_str) == Some(self.peer_id.as_str()) {
                    self.handle_key_distribution(&sender_id, &payload).await;
                }
            }
            "E2EE_GROUP_ENVELOPE" => {
                if let Ok(envelope) = serde_json::from_value::<GroupEnvelope>(payload) {
                    if envelope.sender_id == sender_id && envelope.scope == "room" {
                        if !self.deliver_group_envelope(envelope.clone()).await {
                            let _ = self.start_handshake_with(&envelope.sender_id).await;
                            if self.pending_group.len() < 64 {
                                self.pending_group.push(envelope);
                            }
                        }
                    }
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
                    if !peer_id.is_empty() && peer_id != self.peer_id && self.roster.len() < 512 {
                        let info = PlayerInfo {
                            name: player
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("Player")
                                .chars()
                                .take(64)
                                .collect(),
                            identity_key: player
                                .get("identityKey")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                            e2ee_version: player
                                .get("e2eeVersion")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            is_host: peer_id == self.host_peer_id(),
                            peer_id: peer_id.clone(),
                        };
                        let is_new = !self.roster.contains_key(&peer_id);
                        self.roster.insert(peer_id.clone(), info);
                        let roster: Vec<PlayerInfo> = self.roster.values().cloned().collect();
                        let _ = self.events.send(GuestEvent::Roster(roster)).await;
                        if is_new
                            && peer_id != self.host_peer_id()
                            && self.roster[&peer_id].e2ee_version >= 1
                            && self.peer_id < peer_id
                        {
                            let _ = self.start_handshake_with(&peer_id).await;
                        }
                    }
                }
            }
            "PLAYER_LEAVE" => {
                let peer_id = payload
                    .get("peerId")
                    .and_then(Value::as_str)
                    .unwrap_or(&sender_id)
                    .to_string();
                if self.roster.remove(&peer_id).is_some() {
                    self.sessions.remove_peer(&peer_id);
                    self.ratchets.remove_session(&peer_id);
                    self.sender_keys.clear_remote_peer(&peer_id);
                    self.sender_keys.unmark_peer(&peer_id);
                    // Quem saiu não lê o futuro: rotaciona nossa Sender Key.
                    let _ = self.sender_keys.rotate_scope("room");
                    let roster: Vec<PlayerInfo> = self.roster.values().cloned().collect();
                    let _ = self.events.send(GuestEvent::Roster(roster)).await;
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
            // MAP_SYNC, CUSTOM_ASSETS_*, INDIVIDUAL_LIBRARY, SPOTIFY_*,
            // LIVE_*, HOST_TRANSFER etc.: cliente leve não renderiza mapa
            // nem assets; ignorar é seguro porque nada é executado.
            _ => {}
        }
    }

    async fn flush_pending_chats(&mut self) {
        let mut still_pending = Vec::new();
        for chat in std::mem::take(&mut self.pending_chats) {
            match self.try_send_chat(&chat.channel_id, &chat.content).await {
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
    async fn try_send_chat(&mut self, channel_id: &str, content: &str) -> Result<bool> {
        let mut recipients: Vec<String> = vec![self.host_peer_id().to_string()];
        for player in self.roster.values() {
            if player.peer_id != self.host_peer_id() && player.e2ee_version >= 1 {
                recipients.push(player.peer_id.clone());
            }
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
            if self.sender_keys.needs_distribution("room", recipient) {
                let distribution = self.sender_keys.export_distribution(
                    "room",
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
                        "scope": "room",
                        "epoch": epoch,
                        "envelope": envelope,
                    }),
                    now_ms(),
                ))
                .await?;
                self.sender_keys.mark_distributed("room", recipient);
            }
        }
        let payload = build_group_chat_payload(
            &self.peer_id,
            &self.config.name,
            channel_id,
            content,
            now_ms(),
        )?;
        let envelope = self.sender_keys.encrypt_group_json(
            "room",
            &self.peer_id,
            &self.config.identity,
            &payload,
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

    async fn run(
        mut self,
        mut ws_incoming: mpsc::Receiver<String>,
        mut dc_incoming: mpsc::Receiver<Vec<u8>>,
        mut closed: mpsc::Receiver<String>,
        mut commands: mpsc::Receiver<Command>,
    ) {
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
        let mut ws_heartbeat = tokio::time::interval(Duration::from_secs(20));
        loop {
            tokio::select! {
                Some(text) = ws_incoming.recv() => {
                    match parse_peer_signal(&text) {
                        Ok(PeerSignal::Candidate { src, connection_id, candidate })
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
                        _ => {}
                    }
                }
                Some(bytes) = dc_incoming.recv() => {
                    self.handle_dc_message(&bytes).await;
                }
                Some(reason) = closed.recv() => {
                    let _ = self.events.send(GuestEvent::Closed(reason)).await;
                    break;
                }
                Some(command) = commands.recv() => {
                    match command {
                        Command::SendChat { channel_id, content, reply } => {
                            self.pending_chats.push(PendingChat {
                                channel_id,
                                content,
                                reply,
                                deadline: tokio::time::Instant::now() + Duration::from_secs(10),
                            });
                            self.flush_pending_chats().await;
                        }
                        Command::Close => break,
                    }
                }
                _ = heartbeat.tick() => {
                    if self.joined {
                        let _ = self.send_dc(&network_message(
                            "HEARTBEAT", &self.peer_id, serde_json::json!({}), now_ms(),
                        )).await;
                    }
                    self.flush_pending_chats().await;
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

    /// Host fake em loopback: PeerServer WS local (soketto server) +
    /// PeerConnection webrtc-rs respondendo como o host do Lira
    /// (handshake E2EE, PLAYER_JOIN, roster, canais, chat de grupo).
    /// Exercita o cliente convidado de ponta a ponta sem rede externa.
    // Requer UDP loopback (ICE): na VM de desenvolvimento o envio UDP
    // é bloqueado (EPERM), então roda com --ignored onde houver UDP.
    #[tokio::test]
    #[ignore = "requer UDP loopback para ICE"]
    async fn guest_talks_to_fake_lira_host_over_loopback() {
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

        let guest_identity = Identity::generate().unwrap();
        let guest_fingerprint = guest_identity.fingerprint();
        let mut connect = tokio::spawn(connect_guest(GuestConfig {
            invite,
            name: "Clean".to_string(),
            game_id: "game-clean".to_string(),
            identity: guest_identity,
            signaling_url: Some(format!("ws://127.0.0.1:{port}/peerjs")),
            ice_servers: Some(vec![]),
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
                assert_eq!(signal["payload"]["serialization"], "json");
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
            api.new_peer_connection(RTCConfiguration::default())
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
        let host_channel = tokio::time::timeout(Duration::from_secs(10), host_dc_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(host_channel.ordered());
        assert_eq!(host_channel.max_retransmits(), None);
        let (host_msg_tx, mut host_msg_rx) = mpsc::channel::<Value>(64);
        host_channel.on_message(Box::new(move |message| {
            assert!(!message.is_string, "JSON do PeerJS é binário");
            if let Ok(value) = serde_json::from_slice::<Value>(&message.data) {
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
        tokio::time::timeout(Duration::from_secs(10), host_open_rx)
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
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        // primeiro descobre o peer id do convidado pelo handshake dele
        while chat_received.is_none() {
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
                        let bytes = serde_json::to_vec(&network_message(
                            "E2EE_HANDSHAKE", &host_peer_id,
                            serde_json::to_value(init).unwrap(), now_ms(),
                        )).unwrap();
                        host_channel.send(&Bytes::from(bytes)).await.unwrap();
                    }
                    match kind.as_str() {
                        "E2EE_HANDSHAKE" => {
                            let payload: HandshakePayload =
                                serde_json::from_value(message["payload"].clone()).unwrap();
                            let (new_session, reply) = host_sessions.handle_handshake(
                                &host_identity, &payload, &host_peer_id,
                                local_dtls.as_deref(), remote_dtls.as_deref(),
                                Some(&guest_fingerprint), now_ms(),
                            ).unwrap();
                            if let Some(reply) = reply {
                                let bytes = serde_json::to_vec(&network_message(
                                    "E2EE_HANDSHAKE", &host_peer_id,
                                    serde_json::to_value(reply).unwrap(), now_ms(),
                                )).unwrap();
                                host_channel.send(&Bytes::from(bytes)).await.unwrap();
                            }
                            if new_session {
                                let session = host_sessions.session(&guest_id).unwrap();
                                host_ratchets.init_session(
                                    &guest_id, session.send_chain_key, session.recv_chain_key,
                                );
                                // roster + canais como o host do Lira
                                for outgoing in [
                                    network_message("PLAYER_JOIN", &host_peer_id, serde_json::json!({
                                        "player": { "id": host_peer_id, "name": "Host",
                                            "identityKey": host_identity.public_key_b64(),
                                            "e2eeVersion": 2, "appVersion": "1.1.218" }
                                    }), now_ms()),
                                    network_message("CHANNELS_SYNC", &host_peer_id, serde_json::json!({
                                        "channels": [{ "id": "general", "name": "geral" }]
                                    }), now_ms()),
                                ] {
                                    let bytes = serde_json::to_vec(&outgoing).unwrap();
                                    host_channel.send(&Bytes::from(bytes)).await.unwrap();
                                }
                            }
                        }
                        "PLAYER_JOIN" => {
                            joined = true;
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
                else => break,
            }
        }
        assert!(joined, "PLAYER_JOIN não chegou ao host");
        let chat = chat_received.unwrap();
        assert_eq!(chat["content"], "olá do clean");
        assert_eq!(chat["channelId"], "general");
        if let Some(client) = client {
            client.close().await;
        }
    }
}
