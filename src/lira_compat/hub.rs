//! Cliente do Hub de salas públicas do Lira normal (relay JSON `/rooms`).
//!
//! O Lira anuncia em três relays (EMQX e HiveMQ via MQTT + o JSON do
//! code.run). O Clean implementa o relay JSON
//! (`wss://p01--lira--tj9yvq5j5cgs.code.run/rooms`, `READY`
//! protocolVersion 1 → `QUERY_ROOMS`, refresh ~3 s com a tela aberta);
//! os relays MQTT ficam como pendência documentada
//! (`docs/lira-salas-amigos-conta.md`) — a UI mostra os badges deles
//! como não conectados em vez de fingir cobertura.
//!
//! Segurança: anúncio assinado (MQTT/BroadcastChannel) só entra com
//! assinatura P-256 válida e frescor ±20 s
//! ([`super::verify_hub_announcement`]) e fixa o assinante (pin) por
//! código de sala. O relay JSON remove a assinatura no servidor
//! (metadata sanitizada, sala amarrada à conexão do host); como no
//! Lira, anúncio sem assinatura só é aceito quando não há assinante
//! conhecido para o código, e nunca sobrescreve/fecha sala assinada.
//! Anúncio velho/repetido após um `UNREGISTER_ROOM` assinado não
//! ressuscita a sala. Salas sem heartbeat por mais de 20 s são
//! podadas (prune), como no Lira.

use std::collections::BTreeMap;

use serde_json::Value;

use super::{
    HubEventKind, ParsedInvite, VerifiedRoomAnnouncement, parse_unsigned_hub_announcement,
    verify_hub_announcement,
};

/// Sem heartbeat por mais que isto, a sala sai da lista (regra do Lira).
pub const ROOM_STALE_MS: i64 = 20_000;
/// Pin de assinante é esquecido depois disto (2× o stale, como o Lira).
pub const SIGNER_PIN_MS: i64 = 40_000;
/// Teto de salas simultâneas na lista (anti-DoS de memória).
pub const MAX_ROOMS: usize = 512;
/// Teto de uma mensagem do relay.
pub const MAX_HUB_MESSAGE_BYTES: usize = 256 * 1024;
/// Teto do corpo JSON de `GET /published-rooms`.
pub const MAX_PUBLISHED_ROOMS_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayStatus {
    Connecting,
    Connected,
    Disconnected,
}

impl RelayStatus {
    pub fn label_pt(self) -> &'static str {
        match self {
            Self::Connecting => "Conectando…",
            Self::Connected => "Conectado",
            Self::Disconnected => "Não conectado",
        }
    }
}

/// Badge de servidor exibido na tela de salas (espelha o Lira).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayBadge {
    pub name: &'static str,
    pub host: &'static str,
    pub status: RelayStatus,
}

/// Os três relays do Hub (EMQX, HiveMQ e JSON do code.run), na ordem
/// dos badges da UI.
pub fn relay_badges(statuses: [RelayStatus; 3]) -> Vec<RelayBadge> {
    vec![
        RelayBadge {
            name: "EMQX",
            host: "broker.emqx.io",
            status: statuses[0],
        },
        RelayBadge {
            name: "HiveMQ",
            host: "broker.hivemq.com",
            status: statuses[1],
        },
        RelayBadge {
            name: "Lira",
            host: super::SIGNALING_HOST,
            status: statuses[2],
        },
    ]
}

/// Brokers MQTT públicos do Hub e tópico dos anúncios (mesmos do Lira).
pub const MQTT_BROKERS: [(&str, &str); 2] = [
    ("EMQX", "wss://broker.emqx.io:8084/mqtt"),
    ("HiveMQ", "wss://broker.hivemq.com:8884/mqtt"),
];
pub const MQTT_TOPIC: &str = "lira_public_hub/events";

struct SignerPin {
    fingerprint: String,
    timestamp: i64,
    closed: bool,
}

/// Lista viva de salas públicas verificadas, com pin de assinante,
/// prune e mesclagem com salas publicadas no servidor Lira
/// (`/published-rooms`). Pura (sem rede) para caber em teste unitário.
#[derive(Default)]
pub struct RoomDirectory {
    rooms: BTreeMap<String, VerifiedRoomAnnouncement>,
    published_rooms: BTreeMap<String, VerifiedRoomAnnouncement>,
    seen_at: BTreeMap<String, i64>,
    signers: BTreeMap<String, SignerPin>,
}

impl RoomDirectory {
    pub fn new() -> Self {
        Self::default()
    }

    /// Aplica um evento cru do relay. Devolve `true` se a lista mudou.
    /// Evento inválido/forjado/velho é ignorado em silêncio (o relay é
    /// público; qualquer um pode publicar lixo nele).
    pub fn apply(&mut self, event: &Value, now_ms: i64) -> bool {
        let announcement = match verify_hub_announcement(event, now_ms) {
            Ok(announcement) => announcement,
            Err(_) => match parse_unsigned_hub_announcement(event, now_ms) {
                Ok(announcement) => announcement,
                Err(_) => return false,
            },
        };
        self.apply_verified(announcement, now_ms)
    }

    pub fn apply_verified(&mut self, announcement: VerifiedRoomAnnouncement, now_ms: i64) -> bool {
        let code = announcement.room_code.clone();
        let closed = announcement.kind == HubEventKind::Unregister;
        let signed = announcement.host_key_fp.is_some();
        if let Some(pin) = self.signers.get(&code) {
            // Mesmo pin do Lira: timestamp menor que o último visto, ou
            // assinante diferente (inclui anúncio sem assinatura), ou
            // replay do fechamento = ignorar.
            if announcement.timestamp < pin.timestamp
                || (pin.closed && announcement.timestamp == pin.timestamp)
                || announcement.host_key_fp.as_deref() != Some(pin.fingerprint.as_str())
            {
                return false;
            }
        } else if closed {
            // Sem assinante conhecido: fechamento assinado de sala que
            // nunca vimos não cria pin (evita bloquear o anúncio
            // legítimo seguinte); fechamento sem assinatura (relay
            // JSON) só remove sala também sem assinatura.
            if signed {
                return false;
            }
            return match self.rooms.get(&code) {
                Some(room) if room.host_key_fp.is_none() => {
                    self.seen_at.remove(&code);
                    self.rooms.remove(&code).is_some()
                }
                _ => false,
            };
        }
        if !closed && !self.rooms.contains_key(&code) && self.rooms.len() >= MAX_ROOMS {
            return false;
        }
        if let Some(fingerprint) = &announcement.host_key_fp {
            self.signers.insert(
                code.clone(),
                SignerPin {
                    fingerprint: fingerprint.clone(),
                    timestamp: announcement.timestamp,
                    closed,
                },
            );
        }
        if closed {
            self.seen_at.remove(&code);
            return self.rooms.remove(&code).is_some();
        }
        self.seen_at.insert(code.clone(), now_ms);
        let changed = self.rooms.get(&code) != Some(&announcement);
        self.rooms.insert(code, announcement);
        changed
    }

    /// Remove salas sem heartbeat há mais de [`ROOM_STALE_MS`] e pins
    /// velhos. Devolve `true` se algo saiu.
    pub fn prune(&mut self, now_ms: i64) -> bool {
        let before = self.rooms.len();
        self.rooms.retain(|code, _| {
            self.seen_at
                .get(code)
                .is_some_and(|seen| now_ms - seen <= ROOM_STALE_MS)
        });
        self.seen_at.retain(|code, _| self.rooms.contains_key(code));
        self.signers
            .retain(|_, pin| now_ms - pin.timestamp < SIGNER_PIN_MS);
        self.rooms.len() != before
    }

    /// Substitui a lista de salas publicadas no servidor Lira
    /// (`GET /published-rooms`). Devolve `true` se o conjunto mudou.
    pub fn set_published_rooms(&mut self, rooms: Vec<VerifiedRoomAnnouncement>) -> bool {
        let mut next = BTreeMap::new();
        for mut room in rooms.into_iter().take(MAX_ROOMS) {
            let key = room.room_code.trim().to_ascii_uppercase();
            if key.is_empty() {
                continue;
            }
            room.room_code = key.clone();
            room.is_server_published = true;
            next.insert(key, room);
        }
        if self.published_rooms == next {
            return false;
        }
        self.published_rooms = next;
        true
    }

    pub fn has_published_room(&self, code: &str) -> bool {
        self.published_rooms
            .contains_key(&code.trim().to_ascii_uppercase())
    }

    fn merged_map(&self) -> BTreeMap<String, VerifiedRoomAnnouncement> {
        let mut merged = self.published_rooms.clone();
        for room in self.rooms.values() {
            let key = room.room_code.trim().to_ascii_uppercase();
            if let Some(server_entry) = merged.get_mut(&key) {
                let use_live_host = (!server_entry.has_active_host() && room.has_active_host())
                    || (server_entry.player_count == 0 && room.player_count > 0);
                if use_live_host {
                    server_entry.host_peer_id = room.host_peer_id.clone();
                    server_entry.host_name = room.host_name.clone();
                    if !room.host_color.is_empty() {
                        server_entry.host_color = room.host_color.clone();
                    }
                    server_entry.host_key_fp = room.host_key_fp.clone();
                    server_entry.player_count = room.player_count;
                    server_entry.last_heartbeat = room.last_heartbeat;
                } else if room.has_active_host()
                    && room.last_heartbeat >= server_entry.last_heartbeat
                {
                    server_entry.player_count = server_entry.player_count.max(room.player_count);
                    server_entry.last_heartbeat = room.last_heartbeat;
                }
                server_entry.is_server_published = true;
            } else {
                merged.insert(key, room.clone());
            }
        }
        merged
    }

    /// Salas mescladas (relays + servidor Lira), ordenadas como no Lira
    /// (`playerCount` desc, `isServerPublished` desc, `createdAt` desc) e
    /// filtradas pela busca (nome/host/código/descrição, sem caixa).
    pub fn list(&self, query: &str) -> Vec<VerifiedRoomAnnouncement> {
        let needle = query.trim().to_lowercase();
        let mut rooms: Vec<_> = self
            .merged_map()
            .into_values()
            .filter(|room| {
                needle.is_empty()
                    || room.name.to_lowercase().contains(&needle)
                    || room.host_name.to_lowercase().contains(&needle)
                    || room.room_code.to_lowercase().contains(&needle)
                    || room.description.to_lowercase().contains(&needle)
            })
            .collect();
        rooms.sort_by(|a, b| {
            b.player_count
                .cmp(&a.player_count)
                .then_with(|| b.is_server_published.cmp(&a.is_server_published))
                .then_with(|| b.created_at.cmp(&a.created_at))
                .then_with(|| a.room_code.cmp(&b.room_code))
        });
        rooms
    }

    pub fn get(&self, code: &str) -> Option<&VerifiedRoomAnnouncement> {
        self.rooms
            .get(code)
            .or_else(|| self.published_rooms.get(&code.trim().to_ascii_uppercase()))
    }

    pub fn len(&self) -> usize {
        self.merged_map().len()
    }

    pub fn is_empty(&self) -> bool {
        self.rooms.is_empty() && self.published_rooms.is_empty()
    }
}

/// Deriva a URL HTTP(S) de `GET /published-rooms` a partir do endpoint
/// do Hub. Sem override, aponta para [`super::PUBLISHED_ROOMS_HTTPS`].
/// Fora de loopback, só permite HTTPS para [`super::SIGNALING_HOST`].
pub fn published_rooms_url_for_hub(hub_url: Option<&str>) -> Option<String> {
    let Some(raw) = hub_url else {
        return Some(super::PUBLISHED_ROOMS_HTTPS.to_string());
    };
    let mut parsed = url::Url::parse(raw).ok()?;
    let secure = match parsed.scheme() {
        "wss" | "https" => true,
        "ws" | "http" => false,
        _ => return None,
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?;
    let loopback = matches!(host, "127.0.0.1" | "localhost" | "::1");
    let official = host == super::SIGNALING_HOST;
    if !loopback && (!secure || !official) {
        return None;
    }
    let scheme = if secure { "https" } else { "http" };
    parsed.set_scheme(scheme).ok()?;
    parsed.set_path("/published-rooms");
    parsed.set_query(None);
    parsed.set_fragment(None);
    Some(parsed.to_string())
}

/// Convite compat para entrar numa sala do Hub: o host é o `hostId`
/// anunciado; quando o anúncio era assinado, o handshake E2EE
/// precisa provar o `hostKeyFp` do assinante.
pub fn invite_for_room(room: &VerifiedRoomAnnouncement) -> ParsedInvite {
    ParsedInvite {
        room: room.room_code.clone(),
        host_peer_id: room.host_peer_id.clone(),
        host_key_fp: room.host_key_fp.clone(),
        owner_key_fp: None,
        direct: None,
    }
}

/// `QUERY_ROOMS` para o relay JSON.
pub fn query_rooms_message(now_ms: i64) -> Value {
    serde_json::json!({ "type": "QUERY_ROOMS", "timestamp": now_ms })
}

#[cfg(feature = "lira-compat-transport")]
mod client {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use futures::io::{AsyncRead, AsyncWrite};
    use tokio::sync::mpsc;
    use tokio_util::compat::TokioAsyncReadCompatExt;

    use super::{
        MAX_HUB_MESSAGE_BYTES, MAX_PUBLISHED_ROOMS_BYTES, MQTT_BROKERS, MQTT_TOPIC, RelayStatus,
        RoomDirectory, published_rooms_url_for_hub, query_rooms_message,
    };
    use crate::lira_compat::{
        ROOMS_WSS, SIGNALING_HOST, VerifiedRoomAnnouncement, parse_published_rooms_response,
    };

    fn now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or_default()
    }

    #[derive(Debug, Clone)]
    pub enum HubEvent {
        Status(RelayStatus),
        /// Status de um relay MQTT pelo nome do badge (EMQX/HiveMQ).
        RelayStatus(&'static str, RelayStatus),
        Rooms(Vec<VerifiedRoomAnnouncement>),
        /// Erro legível (pt-BR) da última tentativa; a reconexão segue.
        Error(String),
    }

    pub enum HubCommand {
        QueryNow,
        Stop,
    }

    pub struct HubHandle {
        commands: mpsc::Sender<HubCommand>,
    }

    impl HubHandle {
        pub fn query_now(&self) {
            let _ = self.commands.try_send(HubCommand::QueryNow);
        }

        pub fn stop(&self) {
            let _ = self.commands.try_send(HubCommand::Stop);
        }
    }

    trait WsStream: AsyncRead + AsyncWrite + Unpin + Send {}
    impl<T: AsyncRead + AsyncWrite + Unpin + Send> WsStream for T {}

    type WsSender = soketto::connection::Sender<Box<dyn WsStream>>;

    async fn connect(url: &str) -> Result<(WsSender, mpsc::Receiver<Vec<u8>>), String> {
        let parsed = url::Url::parse(url).map_err(|_| "endereço do Hub inválido".to_string())?;
        let secure = match parsed.scheme() {
            "wss" => true,
            "ws" => false,
            _ => return Err("endereço do Hub inválido".to_string()),
        };
        let host = parsed
            .host_str()
            .ok_or_else(|| "endereço do Hub sem host".to_string())?
            .to_string();
        if parsed.username() != "" || parsed.password().is_some() {
            return Err("endereço do Hub inválido".to_string());
        }
        // Fora de loopback, só os relays oficiais por WSS.
        let loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1");
        let official =
            host == SIGNALING_HOST || host == "broker.emqx.io" || host == "broker.hivemq.com";
        if !loopback && (!secure || !official) {
            return Err("relay do Hub não permitido".to_string());
        }
        let port = parsed.port_or_known_default().unwrap_or(443);
        let resource = if parsed.path().is_empty() {
            "/rooms".to_string()
        } else {
            parsed.path().to_string()
        };
        let tcp = tokio::time::timeout(
            Duration::from_secs(15),
            tokio::net::TcpStream::connect((host.as_str(), port)),
        )
        .await
        .map_err(|_| "timeout conectando no Hub de salas".to_string())?
        .map_err(|error| format!("Hub de salas inacessível: {error}"))?;
        let socket: Box<dyn WsStream> = if secure {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let config = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .map_err(|error| error.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
            let connector = futures_rustls::TlsConnector::from(Arc::new(config));
            let server_name = rustls::pki_types::ServerName::try_from(host.clone())
                .map_err(|_| "nome TLS inválido".to_string())?;
            let tls = tokio::time::timeout(
                Duration::from_secs(15),
                connector.connect(server_name, tcp.compat()),
            )
            .await
            .map_err(|_| "timeout TLS no Hub de salas".to_string())?
            .map_err(|error| format!("TLS do Hub de salas falhou: {error}"))?;
            Box::new(tls)
        } else {
            Box::new(tcp.compat())
        };
        let authority = if (secure && port == 443) || (!secure && port == 80) {
            host.clone()
        } else {
            format!("{host}:{port}")
        };
        let mut client = soketto::handshake::Client::new(socket, &authority, &resource);
        if resource == "/mqtt" {
            client.add_protocol("mqtt");
        }
        match tokio::time::timeout(Duration::from_secs(15), client.handshake()).await {
            Ok(Ok(soketto::handshake::ServerResponse::Accepted { .. })) => {}
            Ok(Ok(_)) => return Err("Hub de salas recusou o handshake WebSocket".to_string()),
            Ok(Err(error)) => return Err(format!("handshake do Hub falhou: {error}")),
            Err(_) => return Err("timeout no handshake do Hub de salas".to_string()),
        }
        let mut builder = client.into_builder();
        builder.set_max_message_size(MAX_HUB_MESSAGE_BYTES);
        let (sender, mut receiver) = builder.finish();
        let (tx, rx) = mpsc::channel::<Vec<u8>>(256);
        tokio::spawn(async move {
            let mut buffer = Vec::new();
            loop {
                buffer.clear();
                match receiver.receive_data(&mut buffer).await {
                    Ok(_) => {
                        if buffer.len() > MAX_HUB_MESSAGE_BYTES {
                            return;
                        }
                        if tx.send(buffer.clone()).await.is_err() {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        });
        Ok((sender, rx))
    }

    async fn send(sender: &mut WsSender, value: &serde_json::Value) -> Result<(), String> {
        sender
            .send_text_owned(value.to_string())
            .await
            .map_err(|error| format!("envio ao Hub falhou: {error}"))?;
        sender
            .flush()
            .await
            .map_err(|error| format!("envio ao Hub falhou: {error}"))
    }

    // ---- MQTT 3.1.1 mínimo sobre WSS (só assinar e ler anúncios) ----

    pub(crate) fn mqtt_packet(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut packet = vec![kind];
        let mut remaining = body.len();
        loop {
            let mut byte = (remaining % 128) as u8;
            remaining /= 128;
            if remaining > 0 {
                byte |= 0x80;
            }
            packet.push(byte);
            if remaining == 0 {
                break;
            }
        }
        packet.extend_from_slice(body);
        packet
    }

    pub(crate) fn mqtt_connect_packet(client_id: &str) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&[0, 4]);
        body.extend_from_slice(b"MQTT");
        body.extend_from_slice(&[4, 0x02, 0, 60]); // v3.1.1, clean session, keepalive 60s
        body.extend_from_slice(&(client_id.len() as u16).to_be_bytes());
        body.extend_from_slice(client_id.as_bytes());
        mqtt_packet(0x10, &body)
    }

    pub(crate) fn mqtt_subscribe_packet(topic: &str) -> Vec<u8> {
        let mut body = vec![0, 1]; // packet id
        body.extend_from_slice(&(topic.len() as u16).to_be_bytes());
        body.extend_from_slice(topic.as_bytes());
        body.push(0); // QoS 0, como o Lira
        mqtt_packet(0x82, &body)
    }

    /// Extrai pacotes MQTT completos do buffer; devolve (tipo, corpo).
    pub(crate) fn mqtt_drain(buffer: &mut Vec<u8>) -> Vec<(u8, Vec<u8>)> {
        let mut packets = Vec::new();
        loop {
            if buffer.len() < 2 {
                break;
            }
            let mut remaining = 0usize;
            let mut multiplier = 1usize;
            let mut header = 1usize;
            let mut complete = false;
            while header < buffer.len() && header <= 5 {
                let byte = buffer[header];
                remaining += (byte & 0x7f) as usize * multiplier;
                multiplier *= 128;
                header += 1;
                if byte & 0x80 == 0 {
                    complete = true;
                    break;
                }
            }
            if !complete || remaining > MAX_HUB_MESSAGE_BYTES {
                if remaining > MAX_HUB_MESSAGE_BYTES {
                    buffer.clear();
                }
                break;
            }
            if buffer.len() < header + remaining {
                break;
            }
            let kind = buffer[0] >> 4;
            let body = buffer[header..header + remaining].to_vec();
            buffer.drain(..header + remaining);
            packets.push((kind, body));
        }
        packets
    }

    /// Payload JSON de um PUBLISH (QoS 0) no tópico esperado.
    pub(crate) fn mqtt_publish_payload(body: &[u8]) -> Option<&[u8]> {
        if body.len() < 2 {
            return None;
        }
        let topic_len = u16::from_be_bytes([body[0], body[1]]) as usize;
        let start = 2 + topic_len;
        if body.len() < start || &body[2..start] != MQTT_TOPIC.as_bytes() {
            return None;
        }
        Some(&body[start..])
    }

    async fn mqtt_relay(
        name: &'static str,
        url: String,
        directory: Arc<Mutex<RoomDirectory>>,
        events: mpsc::Sender<HubEvent>,
    ) {
        let mut backoff = Duration::from_secs(2);
        loop {
            if events
                .send(HubEvent::RelayStatus(name, RelayStatus::Connecting))
                .await
                .is_err()
            {
                return;
            }
            match mqtt_session(&url, &directory, &events, name).await {
                Ok(()) => return, // receptor de eventos caiu
                Err(_) => {
                    if events
                        .send(HubEvent::RelayStatus(name, RelayStatus::Disconnected))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                }
            }
        }
    }

    async fn mqtt_session(
        url: &str,
        directory: &Arc<Mutex<RoomDirectory>>,
        events: &mpsc::Sender<HubEvent>,
        name: &'static str,
    ) -> Result<(), String> {
        let (mut sender, mut incoming) = connect(url).await?;
        let client_id = format!("lira-clean-{}", now_ms());
        sender
            .send_binary(mqtt_connect_packet(&client_id))
            .await
            .map_err(|e| e.to_string())?;
        sender.flush().await.map_err(|e| e.to_string())?;
        let mut buffer: Vec<u8> = Vec::new();
        let mut subscribed = false;
        let mut ping = tokio::time::interval(Duration::from_secs(30));
        ping.tick().await;
        loop {
            tokio::select! {
                message = incoming.recv() => {
                    let Some(bytes) = message else { return Err("relay MQTT fechou".into()) };
                    buffer.extend_from_slice(&bytes);
                    for (kind, body) in mqtt_drain(&mut buffer) {
                        match kind {
                            2 => { // CONNACK
                                if body.get(1) != Some(&0) {
                                    return Err("relay MQTT recusou a conexão".into());
                                }
                                sender.send_binary(mqtt_subscribe_packet(MQTT_TOPIC)).await.map_err(|e| e.to_string())?;
                                sender.flush().await.map_err(|e| e.to_string())?;
                            }
                            9 => { // SUBACK
                                subscribed = true;
                                if events.send(HubEvent::RelayStatus(name, RelayStatus::Connected)).await.is_err() {
                                    return Ok(());
                                }
                            }
                            3 => { // PUBLISH
                                if !subscribed { continue; }
                                if let Some(payload) = mqtt_publish_payload(&body)
                                    && let Ok(value) = serde_json::from_slice::<serde_json::Value>(payload)
                                {
                                    let rooms = {
                                        let mut directory = directory.lock().unwrap_or_else(|e| e.into_inner());
                                        directory.apply(&value, now_ms()).then(|| directory.list(""))
                                    };
                                    if let Some(rooms) = rooms
                                        && events.send(HubEvent::Rooms(rooms)).await.is_err()
                                    {
                                        return Ok(());
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ = ping.tick() => {
                    sender.send_binary(mqtt_packet(0xc0, &[])).await.map_err(|e| e.to_string())?;
                    sender.flush().await.map_err(|e| e.to_string())?;
                }
            }
        }
    }

    fn fetch_published_rooms(url: &str) -> Result<Vec<VerifiedRoomAnnouncement>, String> {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(6)))
            .build()
            .new_agent();
        let mut response = agent
            .get(url)
            .header("Accept", "application/json")
            .call()
            .map_err(|error| format!("falha ao listar salas publicadas: {error}"))?;
        let text = response
            .body_mut()
            .with_config()
            .limit(MAX_PUBLISHED_ROOMS_BYTES as u64)
            .read_to_string()
            .map_err(|error| format!("resposta inválida de salas publicadas: {error}"))?;
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|error| format!("JSON inválido de salas publicadas: {error}"))?;
        Ok(parse_published_rooms_response(&value, now_ms()))
    }

    async fn published_rooms_sync(
        url: String,
        directory: Arc<Mutex<RoomDirectory>>,
        events: mpsc::Sender<HubEvent>,
        refresh: Arc<tokio::sync::Notify>,
        mut stop_rx: tokio::sync::watch::Receiver<bool>,
    ) {
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        interval.tick().await;
        let mut first_success = true;
        loop {
            if *stop_rx.borrow() {
                return;
            }
            let fetch_url = url.clone();
            if let Ok(Ok(published)) =
                tokio::task::spawn_blocking(move || fetch_published_rooms(&fetch_url)).await
            {
                let rooms = {
                    let mut dir = directory.lock().unwrap_or_else(|e| e.into_inner());
                    let changed = dir.set_published_rooms(published);
                    (changed || first_success).then(|| dir.list(""))
                };
                first_success = false;
                if let Some(rooms) = rooms
                    && events.send(HubEvent::Rooms(rooms)).await.is_err()
                {
                    return;
                }
            }
            tokio::select! {
                _ = interval.tick() => {}
                _ = refresh.notified() => {}
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        return;
                    }
                }
            }
        }
    }

    /// Sobe o cliente do Hub numa task: conecta, espera `READY`
    /// protocolVersion 1, manda `QUERY_ROOMS`, repete a cada ~3 s
    /// (refresh com a tela aberta), aplica anúncios verificados na
    /// lista, sincroniza salas publicadas (`GET /published-rooms`),
    /// poda salas velhas e reconecta com backoff. Para com
    /// [`HubHandle::stop`] ou quando o receptor de eventos cai.
    pub fn spawn_hub_client(url: Option<String>, events: mpsc::Sender<HubEvent>) -> HubHandle {
        let (commands, mut command_rx) = mpsc::channel::<HubCommand>(16);
        let fixture = url.is_some();
        let published_url = published_rooms_url_for_hub(url.as_deref());
        let url = url.unwrap_or_else(|| ROOMS_WSS.to_string());
        let directory = Arc::new(Mutex::new(RoomDirectory::new()));
        let refresh_published = Arc::new(tokio::sync::Notify::new());
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        if let Some(published_url) = published_url {
            tokio::spawn(published_rooms_sync(
                published_url,
                directory.clone(),
                events.clone(),
                refresh_published.clone(),
                stop_rx,
            ));
        }
        if !fixture {
            for (name, broker) in MQTT_BROKERS {
                tokio::spawn(mqtt_relay(
                    name,
                    broker.to_string(),
                    directory.clone(),
                    events.clone(),
                ));
            }
        }
        tokio::spawn(async move {
            let directory = directory;
            let mut backoff = Duration::from_secs(2);
            'reconnect: loop {
                if events
                    .send(HubEvent::Status(RelayStatus::Connecting))
                    .await
                    .is_err()
                {
                    let _ = stop_tx.send(true);
                    return;
                }
                let connected = connect(&url).await;
                let (mut sender, mut incoming) = match connected {
                    Ok(pair) => pair,
                    Err(error) => {
                        let _ = events.send(HubEvent::Error(error)).await;
                        let _ = events
                            .send(HubEvent::Status(RelayStatus::Disconnected))
                            .await;
                        tokio::select! {
                            _ = tokio::time::sleep(backoff) => {}
                            command = command_rx.recv() => {
                                match command {
                                    Some(HubCommand::Stop) | None => {
                                        let _ = stop_tx.send(true);
                                        return;
                                    }
                                    Some(HubCommand::QueryNow) => {
                                        refresh_published.notify_one();
                                    }
                                }
                            }
                        }
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                        continue 'reconnect;
                    }
                };
                // Espera o READY protocolVersion 1 antes de consultar
                // (o relay JSON do code.run só aceita depois disso).
                let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(20);
                let mut ready = false;
                while !ready {
                    let remaining =
                        ready_deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    match tokio::time::timeout(remaining, incoming.recv()).await {
                        Ok(Some(bytes)) => {
                            let text = String::from_utf8_lossy(&bytes);
                            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
                                && value.get("type").and_then(serde_json::Value::as_str)
                                    == Some("READY")
                                && value
                                    .get("protocolVersion")
                                    .and_then(serde_json::Value::as_u64)
                                    == Some(1)
                            {
                                ready = true;
                            }
                        }
                        _ => break,
                    }
                }
                if !ready {
                    let _ = events
                        .send(HubEvent::Error(
                            "Hub de salas não confirmou o protocolo (READY).".to_string(),
                        ))
                        .await;
                    let _ = events
                        .send(HubEvent::Status(RelayStatus::Disconnected))
                        .await;
                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {}
                        command = command_rx.recv() => {
                            match command {
                                Some(HubCommand::Stop) | None => {
                                    let _ = stop_tx.send(true);
                                    return;
                                }
                                Some(HubCommand::QueryNow) => {
                                    refresh_published.notify_one();
                                }
                            }
                        }
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                    continue 'reconnect;
                }
                backoff = Duration::from_secs(2);
                if events
                    .send(HubEvent::Status(RelayStatus::Connected))
                    .await
                    .is_err()
                {
                    let _ = stop_tx.send(true);
                    return;
                }
                if send(&mut sender, &query_rooms_message(now_ms()))
                    .await
                    .is_err()
                {
                    continue 'reconnect;
                }
                let mut refresh = tokio::time::interval(Duration::from_secs(3));
                refresh.tick().await;
                let mut prune = tokio::time::interval(Duration::from_secs(5));
                prune.tick().await;
                loop {
                    tokio::select! {
                        message = incoming.recv() => {
                            let Some(bytes) = message else { break };
                            let text = String::from_utf8_lossy(&bytes);
                            if text.len() > MAX_HUB_MESSAGE_BYTES {
                                continue;
                            }
                            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                                let (rooms, refresh_pub) = {
                                    let mut directory = directory.lock().unwrap_or_else(|e| e.into_inner());
                                    let changed = directory.apply(&value, now_ms());
                                    let refresh_pub = value.get("type").and_then(serde_json::Value::as_str)
                                        == Some("UNREGISTER_ROOM")
                                        && value
                                            .get("roomId")
                                            .and_then(serde_json::Value::as_str)
                                            .is_some_and(|code| directory.has_published_room(code));
                                    (changed.then(|| directory.list("")), refresh_pub)
                                };
                                if refresh_pub {
                                    refresh_published.notify_one();
                                }
                                if let Some(rooms) = rooms
                                    && events.send(HubEvent::Rooms(rooms)).await.is_err()
                                {
                                    let _ = stop_tx.send(true);
                                    return;
                                }
                            }
                        }
                        _ = refresh.tick() => {
                            if send(&mut sender, &query_rooms_message(now_ms())).await.is_err() {
                                break;
                            }
                        }
                        _ = prune.tick() => {
                            let rooms = {
                                let mut directory = directory.lock().unwrap_or_else(|e| e.into_inner());
                                directory.prune(now_ms()).then(|| directory.list(""))
                            };
                            if let Some(rooms) = rooms
                                && events.send(HubEvent::Rooms(rooms)).await.is_err()
                            {
                                let _ = stop_tx.send(true);
                                return;
                            }
                        }
                        command = command_rx.recv() => {
                            match command {
                                Some(HubCommand::QueryNow) => {
                                    refresh_published.notify_one();
                                    if send(&mut sender, &query_rooms_message(now_ms())).await.is_err() {
                                        break;
                                    }
                                }
                                Some(HubCommand::Stop) | None => {
                                    let _ = stop_tx.send(true);
                                    return;
                                }
                            }
                        }
                    }
                }
                let _ = events
                    .send(HubEvent::Status(RelayStatus::Disconnected))
                    .await;
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    command = command_rx.recv() => {
                        match command {
                            Some(HubCommand::Stop) | None => {
                                let _ = stop_tx.send(true);
                                return;
                            }
                            Some(HubCommand::QueryNow) => {
                                refresh_published.notify_one();
                            }
                        }
                    }
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        });
        HubHandle { commands }
    }
}

#[cfg(feature = "lira-compat-transport")]
pub use client::{HubCommand, HubEvent, HubHandle, spawn_hub_client};

#[cfg(all(test, feature = "lira-compat-transport"))]
mod mqtt_tests {
    use super::MQTT_TOPIC;
    use super::client::{
        mqtt_connect_packet, mqtt_drain, mqtt_publish_payload, mqtt_subscribe_packet,
    };

    #[test]
    fn mqtt_packets_round_trip() {
        let connect = mqtt_connect_packet("lira-clean-teste");
        assert_eq!(connect[0], 0x10);
        let mut buffer = connect.clone();
        let packets = mqtt_drain(&mut buffer);
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].0, 1);
        assert!(buffer.is_empty());

        let subscribe = mqtt_subscribe_packet(MQTT_TOPIC);
        assert_eq!(subscribe[0], 0x82);

        // PUBLISH QoS 0 montado à mão, payload maior que 127 bytes
        // (remaining length em dois bytes).
        let payload = format!("{{\"type\":\"HEARTBEAT\",\"pad\":\"{}\"}}", "x".repeat(300));
        let mut body = Vec::new();
        body.extend_from_slice(&(MQTT_TOPIC.len() as u16).to_be_bytes());
        body.extend_from_slice(MQTT_TOPIC.as_bytes());
        body.extend_from_slice(payload.as_bytes());
        let mut packet = vec![0x30u8];
        let mut remaining = body.len();
        loop {
            let mut byte = (remaining % 128) as u8;
            remaining /= 128;
            if remaining > 0 {
                byte |= 0x80;
            }
            packet.push(byte);
            if remaining == 0 {
                break;
            }
        }
        packet.extend_from_slice(&body);
        // Fragmentado em dois pedaços, como chega do WebSocket.
        let mut buffer = packet[..10].to_vec();
        assert!(mqtt_drain(&mut buffer).is_empty());
        buffer.extend_from_slice(&packet[10..]);
        let packets = mqtt_drain(&mut buffer);
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].0, 3);
        assert_eq!(
            mqtt_publish_payload(&packets[0].1),
            Some(payload.as_bytes())
        );
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::lira_compat::{Identity, sha256_hex};

    fn identity() -> Identity {
        Identity::from_scalar_bytes(&[7u8; 32]).unwrap()
    }

    fn other_identity() -> Identity {
        Identity::from_scalar_bytes(&[9u8; 32]).unwrap()
    }

    /// Monta um anúncio assinado como o Lira (`publicRoomMetadata` na
    /// ordem fixa, avatar hasheado à parte).
    fn signed_event(
        identity: &Identity,
        kind: &str,
        timestamp: i64,
        code: &str,
        name: &str,
        created_at: i64,
    ) -> Value {
        if kind == "UNREGISTER_ROOM" {
            let bytes = format!(
                "[\"lira:room-announcement:v1\",\"UNREGISTER_ROOM\",{timestamp},\"{code}\",null,null]"
            );
            return serde_json::json!({
                "type": kind,
                "roomId": code,
                "timestamp": timestamp,
                "signature": {
                    "publicKey": identity.public_key_b64(),
                    "value": identity.sign_b64(bytes.as_bytes()),
                },
            });
        }
        let metadata = format!(
            "{{\"id\":\"room-{code}\",\"code\":\"{code}\",\"name\":\"{name}\",\"description\":\"desc {code}\",\"hostId\":\"lira-{code}-host\",\"hostName\":\"Host {code}\",\"hostColor\":\"#111\",\"playerCount\":3,\"maxPlayers\":20,\"color\":\"#222\",\"createdAt\":{created_at},\"lastHeartbeat\":{timestamp},\"zonesCount\":2,\"isOfficial\":false,\"announcementId\":\"ann-{code}\"}}"
        );
        let avatar = "{\"hair\":\"x\"}";
        let avatar_hash = sha256_hex(avatar.as_bytes());
        let bytes = format!(
            "[\"lira:room-announcement:v1\",\"{kind}\",{timestamp},null,{metadata},\"{avatar_hash}\"]"
        );
        let mut event: Value = serde_json::from_str(&format!(
            "{{\"type\":\"{kind}\",\"timestamp\":{timestamp},\"roomInfo\":{{\"id\":\"room-{code}\",\"code\":\"{code}\",\"name\":\"{name}\",\"description\":\"desc {code}\",\"hostId\":\"lira-{code}-host\",\"hostName\":\"Host {code}\",\"hostColor\":\"#111\",\"playerCount\":3,\"maxPlayers\":20,\"color\":\"#222\",\"createdAt\":{created_at},\"lastHeartbeat\":{timestamp},\"zonesCount\":2,\"isOfficial\":false,\"announcementId\":\"ann-{code}\",\"hostAvatar\":{avatar},\"hostKeyFp\":\"{}\"}},\"signature\":{{\"publicKey\":\"{}\",\"value\":\"{}\",\"avatarHash\":\"{avatar_hash}\"}}}}",
            identity.fingerprint(),
            identity.public_key_b64(),
            identity.sign_b64(bytes.as_bytes()),
        ))
        .unwrap();
        let _ = &mut event;
        event
    }

    #[test]
    fn extended_announcement_fields_parse() {
        let now = 1_765_000_000_000;
        let event = signed_event(
            &identity(),
            "ANNOUNCE_ROOM",
            now,
            "SALA1",
            "Sala Um",
            now - 5_000,
        );
        let verified = verify_hub_announcement(&event, now).unwrap();
        assert_eq!(verified.kind, HubEventKind::Announce);
        assert_eq!(verified.name, "Sala Um");
        assert_eq!(verified.description, "desc SALA1");
        assert_eq!(verified.host_color, "#111");
        assert_eq!(verified.color, "#222");
        assert_eq!(verified.created_at, now - 5_000);
        assert_eq!(verified.timestamp, now);
        assert_eq!(verified.announcement_id.as_deref(), Some("ann-SALA1"));
        let invite = invite_for_room(&verified);
        assert_eq!(invite.room, "SALA1");
        assert_eq!(invite.host_peer_id, "lira-SALA1-host");
        assert_eq!(
            invite.host_key_fp.as_deref(),
            Some(identity().fingerprint().as_str())
        );
    }

    #[test]
    fn unregister_verifies_and_closes_room() {
        let now = 1_765_000_000_000;
        let mut directory = RoomDirectory::new();
        assert!(directory.apply(
            &signed_event(&identity(), "ANNOUNCE_ROOM", now, "SALA1", "Sala Um", now),
            now
        ));
        assert_eq!(directory.len(), 1);
        let close = signed_event(
            &identity(),
            "UNREGISTER_ROOM",
            now + 1_000,
            "SALA1",
            "",
            now,
        );
        let verified = verify_hub_announcement(&close, now + 1_000).unwrap();
        assert_eq!(verified.kind, HubEventKind::Unregister);
        assert_eq!(verified.room_code, "SALA1");
        assert!(directory.apply(&close, now + 1_000));
        assert!(directory.is_empty());
        // Replay do anúncio antigo não ressuscita a sala fechada.
        assert!(!directory.apply(
            &signed_event(&identity(), "ANNOUNCE_ROOM", now, "SALA1", "Sala Um", now),
            now + 1_000
        ));
        assert!(directory.is_empty());
    }

    #[test]
    fn signer_pin_blocks_other_signer_and_stale_replay() {
        let now = 1_765_000_000_000;
        let mut directory = RoomDirectory::new();
        assert!(directory.apply(
            &signed_event(&identity(), "ANNOUNCE_ROOM", now, "SALA1", "Sala Um", now),
            now
        ));
        // Outro assinante tentando tomar o código é ignorado…
        assert!(!directory.apply(
            &signed_event(
                &other_identity(),
                "ANNOUNCE_ROOM",
                now + 1_000,
                "SALA1",
                "Falsa",
                now
            ),
            now + 1_000
        ));
        assert_eq!(directory.get("SALA1").unwrap().name, "Sala Um");
        // …inclusive para fechar a sala alheia.
        assert!(!directory.apply(
            &signed_event(
                &other_identity(),
                "UNREGISTER_ROOM",
                now + 2_000,
                "SALA1",
                "",
                now
            ),
            now + 2_000
        ));
        assert_eq!(directory.len(), 1);
        // UNREGISTER de sala nunca vista não cria pin.
        assert!(!directory.apply(
            &signed_event(&other_identity(), "UNREGISTER_ROOM", now, "NOVA1", "", now),
            now
        ));
        assert!(directory.apply(
            &signed_event(
                &identity(),
                "ANNOUNCE_ROOM",
                now + 500,
                "NOVA1",
                "Nova",
                now
            ),
            now + 500
        ));
    }

    #[test]
    fn prune_and_search_and_order() {
        let now = 1_765_000_000_000;
        let mut directory = RoomDirectory::new();
        directory.apply(
            &signed_event(
                &identity(),
                "ANNOUNCE_ROOM",
                now,
                "VELHA",
                "Sala Velha",
                now - 60_000,
            ),
            now,
        );
        directory.apply(
            &signed_event(
                &other_identity(),
                "ANNOUNCE_ROOM",
                now,
                "NOVA1",
                "Sala Nova",
                now - 1_000,
            ),
            now,
        );
        let rooms = directory.list("");
        assert_eq!(rooms[0].room_code, "NOVA1", "createdAt desc");
        assert_eq!(directory.list("velha").len(), 1);
        assert_eq!(directory.list("HOST nova1").len(), 1, "busca por host");
        assert_eq!(directory.list("desc velha").len(), 1, "busca por descrição");
        assert!(directory.list("inexistente").is_empty());
        // Heartbeat renova; sem heartbeat por >20 s a sala é podada.
        directory.apply(
            &signed_event(
                &identity(),
                "HEARTBEAT",
                now + 15_000,
                "VELHA",
                "Sala Velha",
                now - 60_000,
            ),
            now + 15_000,
        );
        assert!(directory.prune(now + 21_000));
        assert_eq!(directory.len(), 1);
        assert!(directory.get("VELHA").is_some());
        assert!(directory.prune(now + 40_000));
        assert!(directory.is_empty());
    }

    #[test]
    fn forged_announcement_is_ignored() {
        let now = 1_765_000_000_000;
        let mut directory = RoomDirectory::new();
        let mut event = signed_event(&identity(), "ANNOUNCE_ROOM", now, "SALA1", "Sala Um", now);
        event["roomInfo"]["name"] = Value::String("Adulterada".to_string());
        assert!(!directory.apply(&event, now));
        assert!(directory.is_empty());
    }

    #[test]
    fn unsigned_json_relay_announcement_lists_and_unregisters() {
        // Formato que o servidor do code.run rebroadcast: sem
        // signature/hostAvatar/hostKeyFp, metadata sanitizada.
        let now = 1_765_000_000_000;
        let announce = serde_json::json!({
            "type": "ANNOUNCE_ROOM",
            "timestamp": now,
            "roomInfo": {
                "id": "room-SALA9", "code": "SALA9", "name": "Sala Nove",
                "hostId": "lira-SALA9-host", "hostName": "Host SALA9",
                "playerCount": 1, "maxPlayers": 20, "color": "#333",
                "createdAt": now - 1_000, "lastHeartbeat": now,
                "zonesCount": 1
            }
        });
        let mut directory = RoomDirectory::new();
        assert!(directory.apply(&announce, now));
        let rooms = directory.list("");
        assert_eq!(rooms.len(), 1);
        assert_eq!(rooms[0].name, "Sala Nove");
        assert_eq!(rooms[0].host_key_fp, None);
        assert_eq!(invite_for_room(&rooms[0]).host_key_fp, None);

        // Assinado do mesmo código assume e fixa o assinante; depois
        // disso, anúncio sem assinatura não sobrescreve nem fecha.
        let signed = signed_event(
            &identity(),
            "HEARTBEAT",
            now + 1_000,
            "SALA9",
            "Sala Nove",
            now - 1_000,
        );
        assert!(directory.apply(&signed, now + 1_000));
        assert!(directory.list("")[0].host_key_fp.is_some());
        let mut unsigned_again = announce.clone();
        unsigned_again["timestamp"] = serde_json::json!(now + 2_000);
        assert!(!directory.apply(&unsigned_again, now + 2_000));
        let unsigned_close = serde_json::json!({
            "type": "UNREGISTER_ROOM", "roomId": "SALA9", "timestamp": now + 3_000
        });
        assert!(!directory.apply(&unsigned_close, now + 3_000));
        assert_eq!(directory.len(), 1);

        // Sala só unsigned fecha com UNREGISTER unsigned do relay.
        let mut directory = RoomDirectory::new();
        assert!(directory.apply(&announce, now));
        let close = serde_json::json!({
            "type": "UNREGISTER_ROOM", "roomId": "SALA9", "timestamp": now + 1_000
        });
        assert!(directory.apply(&close, now + 1_000));
        assert!(directory.is_empty());
    }

    #[test]
    fn published_rooms_parse_merge_prune_and_url() {
        let now = 1_765_000_000_000;
        let owner_fp = identity().fingerprint();
        let active_host_id =
            "lira-ROOM-ACTIVE-1-s-0123456789abcdef0123456789abcdef-host".to_string();
        let payload = serde_json::json!({
            "rooms": [
                {
                    "id": "room-ROOM-0A06F583-E3AE-47F3-B274-78C6BDAF67C7",
                    "code": "ROOM-0A06F583-E3AE-47F3-B274-78C6BDAF67C7",
                    "name": "Espaço #1",
                    "description": "Espaço virtual Lira",
                    "color": "#3b82f6",
                    "maxPlayers": 20,
                    "zonesCount": 1,
                    "createdAt": now - 5_000,
                    "ownerKeyFp": owner_fp,
                    "ownerName": "Player",
                    "isServerPublished": true,
                    "hostId": "",
                    "hostName": "Player",
                    "hostKeyFp": owner_fp,
                    "playerCount": 0,
                    "lastHeartbeat": now - 5_000
                },
                {
                    "code": "ROOM-ACTIVE-1",
                    "name": "Espaço Ativo",
                    "description": "Com host",
                    "color": "#22c55e",
                    "maxPlayers": 25,
                    "createdAt": now - 10_000,
                    "ownerName": "Ana",
                    "isServerPublished": true,
                    "hostId": active_host_id,
                    "hostName": "Ana",
                    "hostKeyFp": other_identity().fingerprint(),
                    "playerCount": 2,
                    "lastHeartbeat": now
                },
                {
                    "code": "codigo invalido com espaco",
                    "name": "Ignorar"
                }
            ]
        });

        let parsed = crate::lira_compat::parse_published_rooms_response(&payload, now);
        assert_eq!(parsed.len(), 2);
        assert!(parsed[0].is_server_published);
        assert!(!parsed[0].has_active_host(), "0 online não tem host ativo");
        assert!(parsed[0].host_peer_id.is_empty());
        assert!(parsed[1].is_server_published);
        assert!(parsed[1].has_active_host());
        assert_eq!(parsed[1].host_peer_id, active_host_id);

        let mut directory = RoomDirectory::new();
        assert!(directory.set_published_rooms(parsed.clone()));
        assert!(!directory.set_published_rooms(parsed), "idempotente");
        assert_eq!(directory.len(), 2);

        // Anúncio ao vivo de uma sala comum + anúncio ao vivo para Espaço #1.
        let regular = serde_json::json!({
            "type": "ANNOUNCE_ROOM",
            "timestamp": now,
            "roomInfo": {
                "id": "room-VILA", "code": "VILA", "name": "Vila.Friends",
                "hostId": "lira-VILA-host", "hostName": "hacidade",
                "playerCount": 1, "maxPlayers": 20, "color": "#4c6ef5",
                "createdAt": now - 1_000, "lastHeartbeat": now, "zonesCount": 1
            }
        });
        assert!(directory.apply(&regular, now));
        let rooms = directory.list("");
        assert_eq!(rooms.len(), 3);
        // Ordem: playerCount desc (2, 1, 0)
        assert_eq!(rooms[0].name, "Espaço Ativo");
        assert_eq!(rooms[1].name, "Vila.Friends");
        assert_eq!(rooms[2].name, "Espaço #1");
        assert!(rooms[2].is_server_published);

        // Quando alguém entra em Espaço #1 e anuncia no relay, mescla o host ao vivo.
        let live_published = serde_json::json!({
            "type": "ANNOUNCE_ROOM",
            "timestamp": now + 1_000,
            "roomInfo": {
                "id": "room-ROOM-0A06F583-E3AE-47F3-B274-78C6BDAF67C7",
                "code": "ROOM-0A06F583-E3AE-47F3-B274-78C6BDAF67C7",
                "name": "Espaço #1",
                "hostId": "lira-ROOM-0A06F583-E3AE-47F3-B274-78C6BDAF67C7-s-abcdef0123456789abcdef0123456789-host",
                "hostName": "Visitante",
                "playerCount": 3, "maxPlayers": 20, "color": "#3b82f6",
                "createdAt": now - 5_000, "lastHeartbeat": now + 1_000, "zonesCount": 1
            }
        });
        assert!(directory.apply(&live_published, now + 1_000));
        let merged = directory.list("Espaço #1");
        assert_eq!(merged.len(), 1);
        assert!(merged[0].is_server_published);
        assert!(merged[0].has_active_host());
        assert_eq!(merged[0].player_count, 3);
        assert_eq!(merged[0].host_name, "Visitante");
        assert_eq!(
            merged[0].host_key_fp, None,
            "relay unsigned não deve reaproveitar ownerKeyFp de outro host"
        );

        // Após prune de >20 s, salas ao vivo expiram, mas as publicadas no servidor permanecem.
        assert!(directory.prune(now + 40_000));
        let after_prune = directory.list("");
        assert_eq!(after_prune.len(), 2);
        let espaco1 = directory.list("Espaço #1");
        assert_eq!(espaco1.len(), 1);
        assert_eq!(espaco1[0].player_count, 0);
        assert!(!espaco1[0].has_active_host());

        // URL derivada do Hub (default, loopback e bloqueio fora de loopback).
        assert_eq!(
            published_rooms_url_for_hub(None).as_deref(),
            Some(crate::lira_compat::PUBLISHED_ROOMS_HTTPS)
        );
        assert_eq!(
            published_rooms_url_for_hub(Some("ws://127.0.0.1:45678/rooms")).as_deref(),
            Some("http://127.0.0.1:45678/published-rooms")
        );
        assert_eq!(
            published_rooms_url_for_hub(Some("wss://evil.example/rooms")),
            None
        );
    }
}
