use libp2p::{Multiaddr, multiaddr::Protocol};
use serde::{Deserialize, Serialize};

pub const GENERAL_CHANNEL: &str = "geral";

pub const MAX_PACKET: usize = 48 * 1024;
pub const MAX_MESSAGE: usize = 500;
pub const MAX_ATTACHMENT_BYTES: u64 = 100 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Attachment {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

impl Attachment {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !valid_attachment_id(&self.id)
            || self.sha256.len() != 64
            || !self.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
            || self.name.is_empty()
            || self.name.encode_utf16().count() > 255
            || self.name.ends_with(['.', ' '])
            || self
                .name
                .chars()
                .any(|ch| disallowed(ch) || "\\/:*?\"<>|".contains(ch))
            || self.size > MAX_ATTACHMENT_BYTES
        {
            return Err("Anexo inválido. O limite por arquivo é de 100 MB.");
        }
        Ok(())
    }
}

pub fn valid_attachment_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Content {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment: Option<Attachment>,
}

impl Content {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            attachment: None,
        }
    }

    pub fn validate(&mut self) -> Result<(), &'static str> {
        if let Some(attachment) = &self.attachment {
            attachment.validate()?;
            if self.text.trim().is_empty() {
                self.text.clear();
                return Ok(());
            }
        }
        self.text = chat_text(&self.text)?;
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ChatProof {
    pub sent_at: u64,
    pub nonce: String,
    pub public_key: String,
    pub signature: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, Ord, PartialEq, PartialOrd)]
pub struct HistoryCursor {
    pub sent_at: u64,
    pub signature: String,
}

#[derive(Deserialize, Serialize)]
pub struct HistoryEntry {
    pub channel: String,
    pub name: String,
    pub content: Content,
    pub proof: ChatProof,
}

#[derive(Deserialize, Serialize)]
pub struct HistoryPage {
    pub entries: Vec<HistoryEntry>,
    pub more: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Packet {
    Presence {
        name: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        has_history: bool,
    },
    Routes {
        contact: crate::internet::routing::SignedContact,
    },
    Catalog {
        document: crate::internet::directory::Document,
    },
    Chat {
        name: String,
        #[serde(flatten)]
        content: Content,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proof: Option<ChatProof>,
    },
    ChannelChat {
        channel: String,
        name: String,
        #[serde(flatten)]
        content: Content,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proof: Option<ChatProof>,
    },
    HistoryRequest {
        after: Option<HistoryCursor>,
    },
    Channels {
        channels: Vec<String>,
    },
    Media {
        event: crate::call::Event,
    },
}

pub fn room_code(value: &str) -> Result<String, &'static str> {
    if !(1..=32).contains(&value.len())
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err("Use de 1 a 32 letras minúsculas, números ou hífens para o código da sala.");
    }
    Ok(value.to_owned())
}

pub fn channel_code(value: &str) -> Result<String, &'static str> {
    room_code(value).map_err(|_| "Use de 1 a 32 letras minúsculas, números ou hífens no canal.")
}

pub fn nickname(value: &str) -> Result<String, &'static str> {
    let value = value.trim();
    if !(1..=24).contains(&value.chars().count()) || value.chars().any(disallowed) {
        return Err("Use de 1 a 24 caracteres no nome, sem quebras de linha.");
    }
    Ok(value.to_owned())
}

pub fn chat_text(value: &str) -> Result<String, &'static str> {
    let value = value.trim();
    if !(1..=MAX_MESSAGE).contains(&value.chars().count()) || value.chars().any(disallowed) {
        return Err("Escreva uma mensagem de 1 a 500 caracteres em uma linha.");
    }
    Ok(value.to_owned())
}

fn disallowed(character: char) -> bool {
    character.is_control() || matches!(character, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

pub fn peer_address(value: &str) -> Result<Multiaddr, &'static str> {
    let error = "Use um endereço /ip4/.../udp/.../quic-v1/p2p/... válido.";
    let address: Multiaddr = value.parse().map_err(|_| error)?;
    if quic_peer(&address).is_none() {
        return Err(error);
    }
    Ok(address)
}

pub fn quic_peer(address: &Multiaddr) -> Option<libp2p::PeerId> {
    let mut parts = address.iter();
    match (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) {
        (
            Some(Protocol::Ip4(ip)),
            Some(Protocol::Udp(port)),
            Some(Protocol::QuicV1),
            Some(Protocol::P2p(id)),
            None,
        ) if !ip.is_unspecified() && port != 0 => Some(id),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_room_and_chat_boundaries() {
        assert_eq!(room_code("sala-2"), Ok("sala-2".into()));
        assert!(room_code("#sala").is_err());
        assert!(room_code(&"a".repeat(33)).is_err());
        assert_eq!(nickname("  Lívia  "), Ok("Lívia".into()));
        assert!(nickname("Lira\u{202e}abc").is_err());
        assert!(chat_text("\u{2003}").is_err());
        assert!(chat_text("uma\nlinha").is_err());
        assert!(chat_text(&"🪴".repeat(500)).is_ok());
        assert!(chat_text(&"á".repeat(501)).is_err());
        assert!(peer_address("/ip4/127.0.0.1/tcp/5000").is_err());
        let mut attachment = Attachment {
            id: "a".repeat(32),
            name: "relatório.zip".into(),
            size: MAX_ATTACHMENT_BYTES,
            sha256: "b".repeat(64),
        };
        assert!(attachment.validate().is_ok());
        attachment.size += 1;
        assert!(attachment.validate().is_err());
        attachment.size = 1;
        attachment.name = "..\\relatório.zip".into();
        assert!(attachment.validate().is_err());
    }
}
