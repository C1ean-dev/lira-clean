//! Amigos do Lira normal: identidade `u-…`, presença, pedidos de
//! amizade e DMs (modelo + pacotes do link PeerJS `lirafriend-<userId>`).
//!
//! Espelha `FriendsNetwork`/`FriendsPresenceService` do Lira:
//! - `userId` persistido `u-<20 [a-z0-9]>`, usado também como `gameId`
//!   no `PLAYER_JOIN` compat (migra do antigo `clean-<fp16>` sem tocar
//!   na identidade P-256);
//! - pacotes JSON `{t: ping|bye|presence|dm|receipt|e2ee-hello|e2ee}`,
//!   DM claro só no bootstrap (antes de haver sessão E2EE/pin), depois
//!   só envelope cifrado do ratchet pairwise (`kind: dm|receipt|room-entry`);
//! - presença só para amigos mútuos (quem está na nossa lista; o outro
//!   lado faz o mesmo), pedido de amizade é uma DM com `friendRequest`.
//!
//! O transporte (PeerServer + WebRTC data channel) fica em
//! [`super::friends_transport`]; aqui só modelo, validação com limites
//! e persistência local. Sem chamada 1:1 (não existe no Lira).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{CompatError, DirectEnvelope, HandshakePayload, random_uuid_v4};

pub const FRIEND_PEER_PREFIX: &str = "lirafriend-";
pub const FRIENDS_FILE: &str = "lira-friends.json";
pub const MAX_FRIENDS: usize = 512;
pub const MAX_DM_MESSAGES: usize = 2_000;
pub const MAX_DM_CONTENT_CHARS: usize = 4_000;
pub const MAX_PRESENCE_NAME_CHARS: usize = 60;
/// Teto do payload de conta preservado (perfil/amigo) guardado local.
pub const MAX_ACCOUNT_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;

const USER_ID_ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";

/// `u-<20 [a-z0-9]>`, o formato do Lira (`utils/userId.ts`).
pub fn is_user_id(value: &str) -> bool {
    value.len() == 22
        && value.starts_with("u-")
        && value[2..]
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
}

/// Gera um `userId` novo com amostragem sem viés de módulo.
pub fn generate_user_id() -> Result<String, CompatError> {
    let mut body = String::with_capacity(20);
    let mut buffer = [0u8; 32];
    while body.len() < 20 {
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut buffer)
            .map_err(|_| CompatError::Crypto)?;
        for byte in buffer {
            // 252 = maior múltiplo de 36 abaixo de 256.
            if byte < 252 && body.len() < 20 {
                body.push(USER_ID_ALPHABET[usize::from(byte) % 36] as char);
            }
        }
    }
    Ok(format!("u-{body}"))
}

pub fn friend_peer_id(user_id: &str) -> String {
    format!("{FRIEND_PEER_PREFIX}{user_id}")
}

pub fn user_id_from_friend_peer_id(peer_id: &str) -> Option<String> {
    let user_id = peer_id.strip_prefix(FRIEND_PEER_PREFIX)?;
    is_user_id(user_id).then(|| user_id.to_string())
}

fn capped(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn text_field(value: &Value, field: &str, max_chars: usize) -> Option<String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(|text| capped(text.trim(), max_chars))
        .filter(|text| !text.is_empty())
}

/// A conta pode conter extensões e mídia. Só estes campos públicos e
/// limitados viajam com a presença para amigos mútuos.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PublicProfile {
    pub handle: String,
    pub pronouns: String,
    pub bio: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_since: Option<i64>,
    pub banner_preset: String,
    pub avatar_frame: String,
    pub nameplate: String,
    pub games: Vec<String>,
    pub medals: Vec<String>,
}

impl PublicProfile {
    pub fn parse(value: &Value) -> Option<Self> {
        value.as_object()?;
        let field = |key, len| text_field(value, key, len).unwrap_or_default();
        let ids = |key: &str, limit| {
            let mut ids = Vec::new();
            for id in value
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if !id.is_empty()
                    && id.len() <= 48
                    && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    && !ids.iter().any(|known| known == id)
                {
                    ids.push(id.to_string());
                    if ids.len() == limit {
                        break;
                    }
                }
            }
            ids
        };
        Some(Self {
            handle: field("handle", 28),
            pronouns: field("pronouns", 28),
            bio: field("bio", 240)
                .replace("\r\n", "\n")
                .chars()
                .filter(|c| !c.is_control() || *c == '\n')
                .collect(),
            member_since: value
                .get("memberSince")
                .and_then(Value::as_i64)
                .filter(|ms| *ms > 0),
            banner_preset: field("bannerPreset", 32),
            avatar_frame: field("avatarFrame", 32),
            nameplate: field("nameplate", 32),
            games: ids("games", 16),
            medals: ids("medals", 8),
        })
    }
}

pub const STATUSES: [(&str, &str); 5] = [
    ("available", "Disponível"),
    ("focusing", "Em foco"),
    ("away", "Ausente"),
    ("busy", "Ocupado"),
    ("invisible", "Invisível"),
];

pub fn profile_status(payload: &Value) -> (&'static str, &'static str) {
    STATUSES
        .into_iter()
        .find(|(key, _)| payload["status"] == *key)
        .unwrap_or(STATUSES[0])
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Presence {
    #[serde(rename = "userId")]
    pub user_id: String,
    #[serde(rename = "gameId", skip_serializing_if = "Option::is_none")]
    pub game_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<Box<PublicProfile>>,
    #[serde(rename = "profilePicture", skip_serializing_if = "Option::is_none")]
    pub picture: Option<String>,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(rename = "statusText", skip_serializing_if = "Option::is_none")]
    pub status_text: Option<String>,
    #[serde(rename = "statusEmoji", skip_serializing_if = "Option::is_none")]
    pub status_emoji: Option<String>,
    #[serde(rename = "roomCode", skip_serializing_if = "Option::is_none")]
    pub room_code: Option<String>,
    #[serde(rename = "roomName", skip_serializing_if = "Option::is_none")]
    pub room_name: Option<String>,
    #[serde(rename = "inRoom")]
    pub in_room: bool,
    #[serde(rename = "lastHeartbeat")]
    pub last_heartbeat: i64,
}

impl Presence {
    pub fn local(user_id: &str, name: &str, room: Option<(&str, &str)>, now_ms: i64) -> Self {
        Self {
            user_id: user_id.to_string(),
            game_id: Some(user_id.to_string()),
            profile: None,
            picture: None,
            name: capped(name.trim(), MAX_PRESENCE_NAME_CHARS),
            status: Some("available".to_string()),
            status_text: Some("Disponível".to_string()),
            status_emoji: None,
            room_code: room.map(|(code, _)| code.to_string()),
            room_name: room.map(|(_, room_name)| room_name.to_string()),
            in_room: room.is_some(),
            last_heartbeat: now_ms,
        }
    }

    pub fn apply_profile(&mut self, payload: &Value) {
        let (status, label) = profile_status(payload);
        self.status = Some(status.into());
        self.status_text =
            Some(text_field(payload, "statusText", 80).unwrap_or_else(|| label.into()));
        self.status_emoji = text_field(payload, "statusEmoji", 16);
        self.profile = PublicProfile::parse(&payload["profile"]).map(Box::new);
        // O quadro inteiro do transporte de amizades tem limite de 64 KiB.
        self.picture = payload["profilePicture"]
            .as_str()
            .filter(|src| src.len() <= 48 * 1024 && src.starts_with("data:image/"))
            .map(str::to_owned);
        if status == "invisible" {
            self.status_text = Some("Offline".into());
            self.status_emoji = None;
            self.room_code = None;
            self.room_name = None;
            self.in_room = false;
        }
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Valida presença recebida: o `userId` precisa ser o do link
    /// (ninguém publica presença em nome de outro) e os textos têm
    /// teto. `lastHeartbeat` é o nosso relógio, como no Lira.
    pub fn parse(value: &Value, expected_user_id: &str, now_ms: i64) -> Option<Self> {
        if !value.is_object() {
            return None;
        }
        if let Some(claimed) = value.get("userId").and_then(Value::as_str)
            && claimed != expected_user_id
        {
            return None;
        }
        let mut presence = Self {
            user_id: expected_user_id.to_string(),
            game_id: Some(expected_user_id.to_string()),
            name: text_field(value, "name", MAX_PRESENCE_NAME_CHARS)
                .unwrap_or_else(|| "Amigo".to_string()),
            profile: None,
            picture: None,
            status: None,
            status_text: None,
            status_emoji: None,
            room_code: text_field(value, "roomCode", 100),
            room_name: text_field(value, "roomName", 100),
            in_room: value
                .get("inRoom")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            last_heartbeat: now_ms,
        };
        presence.apply_profile(value);
        Some(presence)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequestStatus {
    Pending,
    Accepted,
    Declined,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FriendRequest {
    #[serde(rename = "requestId")]
    pub request_id: String,
    #[serde(rename = "fromUserId")]
    pub from_user_id: String,
    #[serde(rename = "fromUserName")]
    pub from_user_name: String,
    #[serde(rename = "toUserId")]
    pub to_user_id: String,
    #[serde(rename = "toUserName")]
    pub to_user_name: String,
    pub status: RequestStatus,
}

impl FriendRequest {
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    fn parse(value: &Value) -> Option<Self> {
        let request_id = text_field(value, "requestId", 128)?;
        let from_user_id = text_field(value, "fromUserId", 64)?;
        let to_user_id = text_field(value, "toUserId", 64)?;
        if !is_user_id(&from_user_id) || !is_user_id(&to_user_id) {
            return None;
        }
        let status = match value.get("status").and_then(Value::as_str) {
            Some("pending") => RequestStatus::Pending,
            Some("accepted") => RequestStatus::Accepted,
            Some("declined") => RequestStatus::Declined,
            _ => return None,
        };
        Some(Self {
            request_id,
            from_user_id,
            from_user_name: text_field(value, "fromUserName", MAX_PRESENCE_NAME_CHARS)
                .unwrap_or_else(|| "Amigo".to_string()),
            to_user_id,
            to_user_name: text_field(value, "toUserName", MAX_PRESENCE_NAME_CHARS)
                .unwrap_or_default(),
            status,
        })
    }
}

/// DM no formato do Lira (`ChatMessage` mínimo que o link carrega).
#[derive(Debug, Clone, PartialEq)]
pub struct DmWire {
    pub id: String,
    pub sender_id: String,
    pub sender_name: String,
    pub recipient_id: String,
    pub content: String,
    pub timestamp: i64,
    pub friend_request: Option<FriendRequest>,
}

impl DmWire {
    pub fn to_value(&self) -> Value {
        let mut message = serde_json::json!({
            "id": self.id,
            "senderId": self.sender_id,
            "senderName": self.sender_name,
            "channelId": format!("dm-{}", self.recipient_id),
            "recipientId": self.recipient_id,
            "content": self.content,
            "timestamp": self.timestamp,
            "status": "sent",
        });
        if let Some(request) = &self.friend_request {
            message["friendRequest"] = request.to_value();
        }
        message
    }

    /// Valida DM recebida pelo link de `peer_user_id`. Regras do Lira:
    /// o remetente é o dono do link, exceto a resposta a um pedido
    /// nosso (a mensagem ecoa com `senderId` = nós e
    /// `friendRequest.status` accepted/declined).
    pub fn parse(
        value: &Value,
        peer_user_id: &str,
        local_user_id: &str,
        now_ms: i64,
    ) -> Option<Self> {
        let id = text_field(value, "id", 128)?;
        let friend_request = match value.get("friendRequest") {
            None | Some(Value::Null) => None,
            Some(raw) => Some(FriendRequest::parse(raw)?),
        };
        let sender_id = text_field(value, "senderId", 64).unwrap_or_default();
        let is_request_reply = friend_request.as_ref().is_some_and(|request| {
            request.from_user_id == local_user_id
                && request.to_user_id == peer_user_id
                && request.status != RequestStatus::Pending
        });
        if sender_id != peer_user_id && !is_request_reply {
            return None;
        }
        if let Some(request) = &friend_request
            && !is_request_reply
            && (request.from_user_id != peer_user_id || request.to_user_id != local_user_id)
        {
            return None;
        }
        let content = value
            .get("content")
            .and_then(Value::as_str)
            .map(|text| capped(text, MAX_DM_CONTENT_CHARS))
            .unwrap_or_default();
        let timestamp = value
            .get("timestamp")
            .and_then(Value::as_i64)
            .map(|time| time.min(now_ms))
            .unwrap_or(now_ms);
        Some(Self {
            id,
            sender_id: peer_user_id.to_string(),
            sender_name: text_field(value, "senderName", MAX_PRESENCE_NAME_CHARS)
                .unwrap_or_else(|| "Amigo".to_string()),
            recipient_id: local_user_id.to_string(),
            content,
            timestamp,
            friend_request,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub message_id: Option<String>,
    pub message_ids: Vec<String>,
    pub status: String,
    pub timestamp: i64,
    pub up_to_timestamp: Option<i64>,
}

impl Receipt {
    pub fn to_value(&self) -> Value {
        let mut receipt = serde_json::json!({
            "status": self.status,
            "timestamp": self.timestamp,
        });
        if let Some(id) = &self.message_id {
            receipt["messageId"] = Value::String(id.clone());
        }
        if !self.message_ids.is_empty() {
            receipt["messageIds"] = Value::Array(
                self.message_ids
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            );
        }
        if let Some(up_to) = self.up_to_timestamp {
            receipt["upToTimestamp"] = Value::from(up_to);
        }
        receipt
    }

    fn parse(value: &Value) -> Option<Self> {
        let status = text_field(value, "status", 16)?;
        if !matches!(status.as_str(), "sent" | "delivered" | "read") {
            return None;
        }
        let message_ids = value
            .get("messageIds")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .take(128)
                    .map(|id| capped(id, 128))
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            message_id: text_field(value, "messageId", 128),
            message_ids,
            status,
            timestamp: value.get("timestamp").and_then(Value::as_i64).unwrap_or(0),
            up_to_timestamp: value.get("upToTimestamp").and_then(Value::as_i64),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum E2eeKind {
    Dm,
    Receipt,
    RoomEntry,
}

impl E2eeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dm => "dm",
            Self::Receipt => "receipt",
            Self::RoomEntry => "room-entry",
        }
    }
}

/// Pacote do link de amigos já validado.
#[derive(Debug, Clone, PartialEq)]
pub enum FriendPacket {
    Ping,
    Bye,
    Presence(Option<Presence>),
    Dm(DmWire),
    Receipt(Receipt),
    E2eeHello(Box<HandshakePayload>),
    E2ee {
        kind: E2eeKind,
        envelope: DirectEnvelope,
    },
}

impl FriendPacket {
    pub fn parse(
        value: &Value,
        peer_user_id: &str,
        local_user_id: &str,
        now_ms: i64,
    ) -> Option<Self> {
        match value.get("t").and_then(Value::as_str)? {
            "ping" => Some(Self::Ping),
            "bye" => Some(Self::Bye),
            "presence" => match value.get("presence") {
                None | Some(Value::Null) => Some(Self::Presence(None)),
                Some(raw) => {
                    Presence::parse(raw, peer_user_id, now_ms).map(|p| Self::Presence(Some(p)))
                }
            },
            "dm" => DmWire::parse(value.get("message")?, peer_user_id, local_user_id, now_ms)
                .map(Self::Dm),
            "receipt" => Receipt::parse(value.get("receipt")?).map(Self::Receipt),
            "e2ee-hello" => {
                let payload: HandshakePayload =
                    serde_json::from_value(value.get("payload")?.clone()).ok()?;
                if payload.from != peer_user_id || payload.to != local_user_id {
                    return None;
                }
                Some(Self::E2eeHello(Box::new(payload)))
            }
            "e2ee" => {
                let payload = value.get("payload")?;
                let kind = match payload.get("kind").and_then(Value::as_str)? {
                    "dm" => E2eeKind::Dm,
                    "receipt" => E2eeKind::Receipt,
                    "room-entry" => E2eeKind::RoomEntry,
                    _ => return None,
                };
                let envelope: DirectEnvelope =
                    serde_json::from_value(payload.get("envelope")?.clone()).ok()?;
                if envelope.version != 1
                    || envelope.sender_id != peer_user_id
                    || envelope.recipient_id != local_user_id
                    || envelope.ciphertext.len() > 64 * 1024
                {
                    return None;
                }
                Some(Self::E2ee { kind, envelope })
            }
            _ => None,
        }
    }
}

pub fn ping_packet() -> Value {
    serde_json::json!({ "t": "ping" })
}

pub fn bye_packet() -> Value {
    serde_json::json!({ "t": "bye" })
}

pub fn presence_packet(presence: &Presence) -> Value {
    serde_json::json!({ "t": "presence", "presence": presence.to_value() })
}

pub fn dm_packet(message: &DmWire) -> Value {
    serde_json::json!({ "t": "dm", "message": message.to_value() })
}

pub fn receipt_packet(receipt: &Receipt) -> Value {
    serde_json::json!({ "t": "receipt", "receipt": receipt.to_value() })
}

pub fn e2ee_hello_packet(payload: &HandshakePayload) -> Value {
    serde_json::json!({ "t": "e2ee-hello", "payload": payload })
}

pub fn e2ee_packet(kind: E2eeKind, envelope: &DirectEnvelope) -> Value {
    serde_json::json!({
        "t": "e2ee",
        "payload": { "kind": kind.as_str(), "envelope": envelope },
    })
}

/// Pedido de entrada na sala do amigo (cifrado, `kind: room-entry`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoomEntry {
    Request {
        request_id: String,
        room_code: String,
    },
    ResponseInvite {
        request_id: String,
        invite: String,
    },
    ResponseError {
        request_id: String,
        error: String,
    },
}

impl RoomEntry {
    pub fn to_value(&self) -> Value {
        match self {
            Self::Request {
                request_id,
                room_code,
            } => serde_json::json!({
                "type": "request", "requestId": request_id, "roomCode": room_code,
            }),
            Self::ResponseInvite { request_id, invite } => serde_json::json!({
                "type": "response", "requestId": request_id, "invite": invite,
            }),
            Self::ResponseError { request_id, error } => serde_json::json!({
                "type": "response", "requestId": request_id, "error": error,
            }),
        }
    }

    pub fn parse(value: &Value) -> Option<Self> {
        let request_id = text_field(value, "requestId", 64)?;
        if !request_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return None;
        }
        match value.get("type").and_then(Value::as_str)? {
            "request" => Some(Self::Request {
                request_id,
                room_code: text_field(value, "roomCode", 100)?,
            }),
            "response" => {
                if let Some(error) = text_field(value, "error", 64) {
                    if !matches!(
                        error.as_str(),
                        "not-friends" | "room-changed" | "route-unavailable"
                    ) {
                        return None;
                    }
                    return Some(Self::ResponseError { request_id, error });
                }
                let invite = value.get("invite").and_then(Value::as_str)?;
                if invite.len() > 2_048 {
                    return None;
                }
                Some(Self::ResponseInvite {
                    request_id,
                    invite: invite.to_string(),
                })
            }
            _ => None,
        }
    }

    /// Mensagem pt-BR dos erros de room-entry (textos do Lira).
    pub fn error_pt(error: &str) -> &'static str {
        match error {
            "not-friends" => {
                "A entrada automática exige que vocês estejam na lista de amigos um do outro."
            }
            "room-changed" => "Seu amigo saiu desta sala. Confira em qual sala ele está agora.",
            "route-unavailable" => {
                "A sala do seu amigo está sem uma rota online para entrada automática. Peça um convite completo."
            }
            _ => "Não foi possível entrar na sala do seu amigo.",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FriendRecord {
    pub user_id: String,
    pub name: String,
    #[serde(default)]
    pub friend_since: i64,
    #[serde(default)]
    pub last_seen: i64,
    /// Chave de identidade P-256 fixada no primeiro handshake (pin).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_fingerprint: Option<String>,
    /// Payload `friend:<id>` da conta como veio, para preservar campos
    /// que o Clean não suporta ao escrever de volta.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_payload: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DmMessage {
    pub id: String,
    pub peer_user_id: String,
    pub mine: bool,
    pub sender_name: String,
    pub content: String,
    pub timestamp: i64,
    /// `sent` | `delivered` | `read` (só faz sentido nas minhas).
    #[serde(default = "default_dm_status")]
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub friend_request: Option<FriendRequest>,
}

fn default_dm_status() -> String {
    "sent".to_string()
}

/// Estado local de amigos do Lira: identidade, lista, pedidos e DMs.
/// Persistido em `<perfil>/lira-friends.json` (0600, escrita atômica).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FriendsStore {
    pub user_id: String,
    #[serde(default)]
    pub friends: BTreeMap<String, FriendRecord>,
    #[serde(default)]
    pub requests: Vec<FriendRequest>,
    #[serde(default)]
    pub messages: Vec<DmMessage>,
    /// Amigos removidos localmente aguardando tombstone na conta.
    #[serde(default)]
    pub removed_friend_ids: Vec<String>,
    /// Payload `profile` da conta como veio (preservar desconhecidos).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_payload: Option<Value>,
    /// Notas por conta e destinatário. Nunca entram nos itens sincronizados.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub private_notes: BTreeMap<String, String>,
    #[serde(default)]
    pub created_at_ms: i64,
}

impl FriendsStore {
    pub fn new(user_id: String) -> Self {
        Self {
            user_id,
            friends: BTreeMap::new(),
            requests: Vec::new(),
            messages: Vec::new(),
            removed_friend_ids: Vec::new(),
            profile_payload: None,
            private_notes: BTreeMap::new(),
            created_at_ms: 0,
        }
    }

    pub fn path(profile_dir: &Path) -> PathBuf {
        profile_dir.join(FRIENDS_FILE)
    }

    /// Carrega do perfil ou cria com `userId` novo. Arquivo corrompido
    /// ou com `userId` inválido gera identidade nova preservando o que
    /// der para ler (amigos/pedidos/DMs válidos).
    pub fn load_or_create(profile_dir: &Path) -> Result<Self, String> {
        let path = Self::path(profile_dir);
        match std::fs::read(&path) {
            Ok(bytes) => {
                if bytes.len() > 32 * 1024 * 1024 {
                    return Err("Arquivo de amigos grande demais.".to_string());
                }
                let mut store: Self = serde_json::from_slice(&bytes)
                    .map_err(|_| "Arquivo de amigos do Lira corrompido.".to_string())?;
                if !is_user_id(&store.user_id) {
                    store.user_id = generate_user_id()
                        .map_err(|_| "Não foi possível criar seu código de amigo.")?;
                    store.save(profile_dir)?;
                }
                store.sanitize();
                Ok(store)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let store = Self::new(
                    generate_user_id()
                        .map_err(|_| "Não foi possível criar seu código de amigo.")?,
                );
                store.save(profile_dir)?;
                Ok(store)
            }
            Err(error) => Err(format!("Não foi possível ler seus amigos do Lira: {error}")),
        }
    }

    fn sanitize(&mut self) {
        self.friends.retain(|user_id, record| {
            is_user_id(user_id) && record.user_id == *user_id && *user_id != self.user_id
        });
        while self.friends.len() > MAX_FRIENDS {
            let Some(first) = self.friends.keys().next().cloned() else {
                break;
            };
            self.friends.remove(&first);
        }
        self.requests
            .retain(|request| is_user_id(&request.from_user_id) && is_user_id(&request.to_user_id));
        if self.messages.len() > MAX_DM_MESSAGES {
            let excess = self.messages.len() - MAX_DM_MESSAGES;
            self.messages.drain(..excess);
        }
        self.removed_friend_ids
            .retain(|user_id| is_user_id(user_id) && !self.friends.contains_key(user_id));
    }

    pub fn save(&self, profile_dir: &Path) -> Result<(), String> {
        let bytes = serde_json::to_vec(self)
            .map_err(|_| "Não foi possível guardar seus amigos do Lira.".to_string())?;
        write_private_atomic(&Self::path(profile_dir), &bytes)
            .map_err(|error| format!("Não foi possível guardar seus amigos do Lira: {error}"))
    }

    pub fn is_friend(&self, user_id: &str) -> bool {
        self.friends.contains_key(user_id)
    }

    /// Contatos para discar: amigos + pedidos pendentes (os dois lados),
    /// como o `collectContacts` do Lira.
    pub fn contacts(&self) -> Vec<String> {
        let mut contacts: Vec<String> = self.friends.keys().cloned().collect();
        for request in &self.requests {
            if request.status == RequestStatus::Pending {
                let other = if request.from_user_id == self.user_id {
                    &request.to_user_id
                } else {
                    &request.from_user_id
                };
                if !contacts.contains(other) {
                    contacts.push(other.clone());
                }
            }
        }
        contacts.retain(|user_id| user_id != &self.user_id);
        contacts
    }

    pub fn add_friend(&mut self, user_id: &str, name: &str, now_ms: i64) -> bool {
        if !is_user_id(user_id) || user_id == self.user_id {
            return false;
        }
        self.removed_friend_ids.retain(|removed| removed != user_id);
        if let Some(record) = self.friends.get_mut(user_id) {
            if !name.trim().is_empty() {
                record.name = capped(name.trim(), MAX_PRESENCE_NAME_CHARS);
            }
            return false;
        }
        if self.friends.len() >= MAX_FRIENDS {
            return false;
        }
        self.friends.insert(
            user_id.to_string(),
            FriendRecord {
                user_id: user_id.to_string(),
                name: if name.trim().is_empty() {
                    "Amigo".to_string()
                } else {
                    capped(name.trim(), MAX_PRESENCE_NAME_CHARS)
                },
                friend_since: now_ms,
                last_seen: 0,
                identity_key: None,
                identity_fingerprint: None,
                account_payload: None,
            },
        );
        true
    }

    /// Remover é só local (o outro lado não é avisado), como no Lira.
    pub fn remove_friend(&mut self, user_id: &str) -> bool {
        let removed = self.friends.remove(user_id).is_some();
        if removed && !self.removed_friend_ids.iter().any(|id| id == user_id) {
            self.removed_friend_ids.push(user_id.to_string());
        }
        removed
    }

    /// Cria (ou reaproveita) um pedido pendente nosso para `to_user_id`.
    pub fn outgoing_request(
        &mut self,
        to_user_id: &str,
        to_name: &str,
        my_name: &str,
        now_ms: i64,
    ) -> Option<FriendRequest> {
        if !is_user_id(to_user_id) || to_user_id == self.user_id || self.is_friend(to_user_id) {
            return None;
        }
        if let Some(existing) = self.requests.iter().find(|request| {
            request.from_user_id == self.user_id
                && request.to_user_id == to_user_id
                && request.status == RequestStatus::Pending
        }) {
            return Some(existing.clone());
        }
        let suffix = random_uuid_v4().ok()?;
        let request = FriendRequest {
            request_id: format!("freq-{now_ms}-{}", &suffix[..8]),
            from_user_id: self.user_id.clone(),
            from_user_name: capped(my_name.trim(), MAX_PRESENCE_NAME_CHARS),
            to_user_id: to_user_id.to_string(),
            to_user_name: capped(to_name.trim(), MAX_PRESENCE_NAME_CHARS),
            status: RequestStatus::Pending,
        };
        self.requests.push(request.clone());
        self.push_message(DmMessage {
            id: format!("dm-{}", request.request_id),
            peer_user_id: to_user_id.to_string(),
            mine: true,
            sender_name: request.from_user_name.clone(),
            content: format!(
                "🤝 Enviou uma solicitação de amizade para {}!",
                if request.to_user_name.is_empty() {
                    "você"
                } else {
                    &request.to_user_name
                }
            ),
            timestamp: now_ms,
            status: "sent".to_string(),
            friend_request: Some(request.clone()),
        });
        Some(request)
    }

    /// DM do pedido para enviar pelo link (claro no bootstrap ou
    /// cifrada, conforme a sessão — quem decide é o transporte).
    pub fn request_dm(&self, request: &FriendRequest, my_name: &str, now_ms: i64) -> DmWire {
        // Na resposta (aceitar/recusar), o Lira ecoa a mensagem original:
        // senderId = quem pediu, recipientId = quem respondeu.
        let replying = request.to_user_id == self.user_id;
        DmWire {
            id: format!("dm-{}", request.request_id),
            sender_id: if replying {
                request.from_user_id.clone()
            } else {
                self.user_id.clone()
            },
            sender_name: if replying {
                request.from_user_name.clone()
            } else {
                capped(my_name.trim(), MAX_PRESENCE_NAME_CHARS)
            },
            recipient_id: if replying {
                self.user_id.clone()
            } else {
                request.to_user_id.clone()
            },
            content: format!(
                "🤝 Enviou uma solicitação de amizade para {}!",
                request.to_user_name
            ),
            timestamp: now_ms,
            friend_request: Some(request.clone()),
        }
    }

    /// Registra pedido recebido ou resposta a um pedido nosso.
    /// Devolve o pedido atualizado quando algo mudou.
    pub fn ingest_request(
        &mut self,
        incoming: FriendRequest,
        now_ms: i64,
    ) -> Option<FriendRequest> {
        if incoming.to_user_id == self.user_id && incoming.status == RequestStatus::Pending {
            // Pedido para nós.
            if self.is_friend(&incoming.from_user_id) {
                return None;
            }
            if let Some(existing) = self
                .requests
                .iter_mut()
                .find(|request| request.request_id == incoming.request_id)
            {
                if existing.status == RequestStatus::Pending {
                    return None;
                }
                *existing = incoming.clone();
                return Some(incoming);
            }
            self.requests.push(incoming.clone());
            self.push_message(DmMessage {
                id: format!("dm-{}", incoming.request_id),
                peer_user_id: incoming.from_user_id.clone(),
                mine: false,
                sender_name: incoming.from_user_name.clone(),
                content: "🤝 Enviou uma solicitação de amizade para você!".to_string(),
                timestamp: now_ms,
                status: "delivered".to_string(),
                friend_request: Some(incoming.clone()),
            });
            return Some(incoming);
        }
        if incoming.from_user_id == self.user_id && incoming.status != RequestStatus::Pending {
            // Resposta a um pedido nosso: só vale se conhecemos o pedido.
            let existing = self.requests.iter_mut().find(|request| {
                request.request_id == incoming.request_id
                    && request.from_user_id == self.user_id
                    && request.to_user_id == incoming.to_user_id
            })?;
            if existing.status == incoming.status {
                return None;
            }
            existing.status = incoming.status;
            let updated = existing.clone();
            if updated.status == RequestStatus::Accepted {
                self.add_friend(&updated.to_user_id, &updated.to_user_name, now_ms);
            }
            for message in &mut self.messages {
                if let Some(request) = &mut message.friend_request
                    && request.request_id == updated.request_id
                {
                    request.status = updated.status;
                }
            }
            return Some(updated);
        }
        None
    }

    /// Aceita/recusa um pedido recebido. Devolve o pedido atualizado
    /// para responder pelo link.
    pub fn respond_request(
        &mut self,
        request_id: &str,
        accept: bool,
        now_ms: i64,
    ) -> Option<FriendRequest> {
        let request = self.requests.iter_mut().find(|request| {
            request.request_id == request_id
                && request.to_user_id == self.user_id
                && request.status == RequestStatus::Pending
        })?;
        request.status = if accept {
            RequestStatus::Accepted
        } else {
            RequestStatus::Declined
        };
        let updated = request.clone();
        if accept {
            self.add_friend(&updated.from_user_id, &updated.from_user_name, now_ms);
        }
        for message in &mut self.messages {
            if let Some(request) = &mut message.friend_request
                && request.request_id == updated.request_id
            {
                request.status = updated.status;
            }
        }
        Some(updated)
    }

    pub fn pending_incoming(&self) -> Vec<FriendRequest> {
        self.requests
            .iter()
            .filter(|request| {
                request.to_user_id == self.user_id && request.status == RequestStatus::Pending
            })
            .cloned()
            .collect()
    }

    pub fn pending_outgoing(&self) -> Vec<FriendRequest> {
        self.requests
            .iter()
            .filter(|request| {
                request.from_user_id == self.user_id && request.status == RequestStatus::Pending
            })
            .cloned()
            .collect()
    }

    /// Adiciona DM com dedupe por id e teto total. `true` se entrou.
    pub fn push_message(&mut self, message: DmMessage) -> bool {
        if message.id.is_empty()
            || self
                .messages
                .iter()
                .any(|existing| existing.id == message.id)
        {
            return false;
        }
        self.messages.push(message);
        if self.messages.len() > MAX_DM_MESSAGES {
            let excess = self.messages.len() - MAX_DM_MESSAGES;
            self.messages.drain(..excess);
        }
        true
    }

    pub fn thread(&self, peer_user_id: &str) -> Vec<DmMessage> {
        self.messages
            .iter()
            .filter(|message| message.peer_user_id == peer_user_id)
            .cloned()
            .collect()
    }

    pub fn apply_receipt(&mut self, peer_user_id: &str, receipt: &Receipt) {
        for message in &mut self.messages {
            if !message.mine || message.peer_user_id != peer_user_id {
                continue;
            }
            let by_id = receipt.message_id.as_deref() == Some(message.id.as_str())
                || receipt.message_ids.iter().any(|id| id == &message.id);
            let by_time = receipt
                .up_to_timestamp
                .is_some_and(|up_to| message.timestamp <= up_to);
            if by_id || by_time {
                message.status = receipt.status.clone();
            }
        }
    }

    pub fn touch_last_seen(&mut self, user_id: &str, now_ms: i64) {
        if let Some(record) = self.friends.get_mut(user_id) {
            record.last_seen = now_ms;
        }
    }

    pub fn pin_identity(&mut self, user_id: &str, identity_key: &str, fingerprint: &str) {
        if let Some(record) = self.friends.get_mut(user_id)
            && record.identity_key.is_none()
        {
            record.identity_key = Some(identity_key.to_string());
            record.identity_fingerprint = Some(fingerprint.to_string());
        }
    }

    // ------------------------------------------------------------ conta

    /// Payload `profile` para a conta: parte do payload guardado
    /// (campos desconhecidos preservados) e atualiza nome/`id`.
    pub fn profile_account_payload(&self, name: &str) -> Value {
        let mut payload = match &self.profile_payload {
            Some(Value::Object(object)) => object.clone(),
            _ => Map::new(),
        };
        payload.insert(
            "name".to_string(),
            Value::String(capped(name.trim(), MAX_PRESENCE_NAME_CHARS)),
        );
        // Não sobrescreve um `id` válido vindo da conta (identidade do
        // Lira normal); sem ele, o nosso userId é a identidade.
        let existing_id = payload
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !is_user_id(existing_id) {
            payload.insert("id".to_string(), Value::String(self.user_id.clone()));
        }
        Value::Object(payload)
    }

    /// Aplica `profile` vindo da conta. Devolve `(nome, userId da conta)`.
    pub fn apply_account_profile(&mut self, payload: &Value) -> Option<(String, Option<String>)> {
        if !payload.is_object() || payload.to_string().len() > MAX_ACCOUNT_PAYLOAD_BYTES {
            return None;
        }
        self.profile_payload = Some(payload.clone());
        let name = text_field(payload, "name", MAX_PRESENCE_NAME_CHARS).unwrap_or_default();
        let account_user_id = payload
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| is_user_id(id))
            .map(str::to_string);
        Some((name, account_user_id))
    }

    /// Payload `friend:<id>` para a conta, preservando desconhecidos.
    pub fn friend_account_payload(&self, user_id: &str) -> Option<Value> {
        let record = self.friends.get(user_id)?;
        let mut payload = match &record.account_payload {
            Some(Value::Object(object)) => object.clone(),
            _ => Map::new(),
        };
        payload.insert("id".to_string(), Value::String(user_id.to_string()));
        payload.insert("name".to_string(), Value::String(record.name.clone()));
        payload.insert("gameId".to_string(), Value::String(user_id.to_string()));
        payload.insert(
            "actualUserId".to_string(),
            Value::String(user_id.to_string()),
        );
        if record.friend_since > 0 {
            payload.insert("friendSince".to_string(), Value::from(record.friend_since));
        }
        Some(Value::Object(payload))
    }

    /// Aplica `friend:<id>` da conta (`None` = tombstone: removido em
    /// outro aparelho). Pin de identidade local é preservado.
    pub fn apply_account_friend(
        &mut self,
        user_id: &str,
        payload: Option<&Value>,
        now_ms: i64,
    ) -> bool {
        if !is_user_id(user_id) || user_id == self.user_id {
            return false;
        }
        match payload {
            None => {
                let removed = self.friends.remove(user_id).is_some();
                if !self.removed_friend_ids.iter().any(|id| id == user_id) {
                    self.removed_friend_ids.push(user_id.to_string());
                }
                removed
            }
            Some(payload) => {
                if !payload.is_object()
                    || payload.to_string().len() > MAX_ACCOUNT_PAYLOAD_BYTES
                    || payload.get("id").and_then(Value::as_str) != Some(user_id)
                {
                    return false;
                }
                let name = text_field(payload, "name", MAX_PRESENCE_NAME_CHARS)
                    .unwrap_or_else(|| "Amigo".to_string());
                let friend_since = payload
                    .get("friendSince")
                    .and_then(Value::as_i64)
                    .filter(|time| *time > 0)
                    .unwrap_or(now_ms);
                self.removed_friend_ids.retain(|removed| removed != user_id);
                match self.friends.get_mut(user_id) {
                    Some(record) => {
                        record.name = name;
                        if record.friend_since == 0 {
                            record.friend_since = friend_since;
                        }
                        record.account_payload = Some(payload.clone());
                    }
                    None => {
                        if self.friends.len() >= MAX_FRIENDS {
                            return false;
                        }
                        self.friends.insert(
                            user_id.to_string(),
                            FriendRecord {
                                user_id: user_id.to_string(),
                                name,
                                friend_since,
                                last_seen: 0,
                                identity_key: None,
                                identity_fingerprint: None,
                                account_payload: Some(payload.clone()),
                            },
                        );
                    }
                }
                true
            }
        }
    }
}

/// Escrita atômica com permissão 0600 no Unix (mesma regra da
/// identidade/sessão de conta).
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("tmp");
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    const ME: &str = "u-aaaaaaaaaaaaaaaaaaaa";
    const PEER: &str = "u-bbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn user_id_format_and_generation() {
        assert!(is_user_id(ME));
        assert!(!is_user_id("clean-0123456789abcdef"));
        assert!(!is_user_id("u-curto"));
        assert!(!is_user_id("u-AAAAAAAAAAAAAAAAAAAA"));
        for _ in 0..32 {
            assert!(is_user_id(&generate_user_id().unwrap()));
        }
        assert_eq!(friend_peer_id(ME), format!("lirafriend-{ME}"));
        assert_eq!(
            user_id_from_friend_peer_id(&friend_peer_id(PEER)).as_deref(),
            Some(PEER)
        );
        assert!(user_id_from_friend_peer_id("lira-ROOM-host").is_none());
    }

    #[test]
    fn presence_parse_caps_and_rejects_impersonation() {
        let raw = serde_json::json!({
            "userId": PEER, "gameId": PEER, "name": "Bia",
            "status": "busy", "statusText": "ocupada", "statusEmoji": "🔥",
            "roomCode": "SALA1", "roomName": "Sala Um", "inRoom": true,
            "lastHeartbeat": 1, "profilePicture": "data:image/png;base64,AAAA",
        });
        let presence = Presence::parse(&raw, PEER, 5_000).unwrap();
        assert_eq!(presence.name, "Bia");
        assert_eq!(presence.room_code.as_deref(), Some("SALA1"));
        assert_eq!(presence.last_heartbeat, 5_000, "relógio nosso");
        let forged = serde_json::json!({ "userId": ME, "name": "Eu", "inRoom": false });
        assert!(Presence::parse(&forged, PEER, 5_000).is_none());
        let packet = presence_packet(&Presence::local(ME, "Mika", Some(("SALA1", "Sala Um")), 7));
        match FriendPacket::parse(&packet, ME, PEER, 9).unwrap() {
            FriendPacket::Presence(Some(presence)) => {
                assert_eq!(presence.user_id, ME);
                assert!(presence.in_room);
            }
            other => panic!("pacote inesperado: {other:?}"),
        }
    }

    #[test]
    fn friend_request_roundtrip_accept_and_decline() {
        let now = 1_765_000_000_000;
        let mut mine = FriendsStore::new(ME.to_string());
        let mut peer = FriendsStore::new(PEER.to_string());
        let request = mine.outgoing_request(PEER, "Bia", "Mika", now).unwrap();
        // Reenviar reaproveita o pedido pendente.
        assert_eq!(
            mine.outgoing_request(PEER, "Bia", "Mika", now)
                .unwrap()
                .request_id,
            request.request_id
        );
        // O pedido viaja como DM (claro no bootstrap).
        let wire = mine.request_dm(&request, "Mika", now);
        let packet = dm_packet(&wire);
        let FriendPacket::Dm(received) = FriendPacket::parse(&packet, ME, PEER, now).unwrap()
        else {
            panic!("esperava DM");
        };
        let incoming = received.friend_request.unwrap();
        assert!(peer.ingest_request(incoming, now).is_some());
        assert_eq!(peer.pending_incoming().len(), 1);
        // Aceitar adiciona dos dois lados quando a resposta volta.
        let accepted = peer
            .respond_request(&request.request_id, true, now)
            .unwrap();
        assert!(peer.is_friend(ME));
        let reply = peer.request_dm(&accepted, "Bia", now);
        let FriendPacket::Dm(received) =
            FriendPacket::parse(&dm_packet(&reply), PEER, ME, now).unwrap()
        else {
            panic!("esperava DM de resposta");
        };
        assert!(
            mine.ingest_request(received.friend_request.unwrap(), now)
                .is_some()
        );
        assert!(mine.is_friend(PEER));
        assert!(mine.pending_outgoing().is_empty());
        // Resposta repetida/forjada sem pedido conhecido é ignorada.
        let forged = FriendRequest {
            request_id: "freq-forjado".to_string(),
            from_user_id: ME.to_string(),
            from_user_name: "Mika".to_string(),
            to_user_id: PEER.to_string(),
            to_user_name: "Bia".to_string(),
            status: RequestStatus::Accepted,
        };
        assert!(mine.ingest_request(forged, now).is_none());
    }

    #[test]
    fn dm_parse_rejects_wrong_sender_and_caps_content() {
        let now = 1_765_000_000_000;
        let raw = serde_json::json!({
            "id": "m1", "senderId": ME, "senderName": "Mika",
            "recipientId": PEER, "content": "oi", "timestamp": now,
        });
        assert!(
            DmWire::parse(&raw, PEER, ME, now).is_none(),
            "sender != dono do link"
        );
        let long = serde_json::json!({
            "id": "m2", "senderId": PEER, "senderName": "Bia",
            "recipientId": ME, "content": "x".repeat(9_000), "timestamp": now + 10_000,
        });
        let parsed = DmWire::parse(&long, PEER, ME, now).unwrap();
        assert_eq!(parsed.content.chars().count(), MAX_DM_CONTENT_CHARS);
        assert_eq!(parsed.timestamp, now, "timestamp futuro é cortado");
    }

    #[test]
    fn store_persists_and_migrates_invalid_user_id() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = FriendsStore::load_or_create(dir.path()).unwrap();
        assert!(is_user_id(&store.user_id));
        let user_id = store.user_id.clone();
        store.add_friend(PEER, "Bia", 100);
        store.save(dir.path()).unwrap();
        let loaded = FriendsStore::load_or_create(dir.path()).unwrap();
        assert_eq!(loaded.user_id, user_id, "userId persiste");
        assert!(loaded.is_friend(PEER));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(FriendsStore::path(dir.path()))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn account_payloads_preserve_unknown_fields() {
        let mut store = FriendsStore::new(ME.to_string());
        let (name, account_id) = store
            .apply_account_profile(&serde_json::json!({
                "id": PEER, "name": "Nome da Conta", "avatar": {"hair": "x"},
                "statusText": "oi", "campoFuturo": [1, 2],
            }))
            .unwrap();
        assert_eq!(name, "Nome da Conta");
        assert_eq!(account_id.as_deref(), Some(PEER));
        let payload = store.profile_account_payload("Nome Novo");
        assert_eq!(payload["name"], "Nome Novo");
        assert_eq!(payload["id"], PEER, "id da conta não é sobrescrito");
        assert_eq!(payload["campoFuturo"], serde_json::json!([1, 2]));
        assert_eq!(payload["avatar"]["hair"], "x");

        store.apply_account_friend(
            PEER,
            Some(&serde_json::json!({
                "id": PEER, "name": "Bia", "friendSince": 42,
                "profilePicture": "data:image/png;base64,AAAA", "outro": true,
            })),
            100,
        );
        let payload = store.friend_account_payload(PEER).unwrap();
        assert_eq!(payload["profilePicture"], "data:image/png;base64,AAAA");
        assert_eq!(payload["outro"], true);
        assert_eq!(payload["actualUserId"], PEER);
        // Tombstone remove e registra para não ressuscitar.
        assert!(store.apply_account_friend(PEER, None, 200));
        assert!(!store.is_friend(PEER));
        assert!(store.removed_friend_ids.iter().any(|id| id == PEER));
    }

    #[test]
    fn room_entry_packets_parse() {
        let request = RoomEntry::Request {
            request_id: "abc-123".to_string(),
            room_code: "SALA1".to_string(),
        };
        assert_eq!(RoomEntry::parse(&request.to_value()).unwrap(), request);
        let error = RoomEntry::ResponseError {
            request_id: "abc-123".to_string(),
            error: "not-friends".to_string(),
        };
        assert_eq!(RoomEntry::parse(&error.to_value()).unwrap(), error);
        assert!(
            RoomEntry::parse(&serde_json::json!({
                "type": "response", "requestId": "x", "error": "inventado",
            }))
            .is_none()
        );
    }
}
