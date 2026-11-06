use libp2p::{Multiaddr, multiaddr::Protocol};
use serde::{Deserialize, Serialize};

pub const GENERAL_CHANNEL: &str = "geral";

pub const MAX_PACKET: usize = 48 * 1024;
pub const MAX_MESSAGE: usize = 500;

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Packet {
    Presence {
        name: String,
    },
    Chat {
        name: String,
        text: String,
    },
    ChannelChat {
        channel: String,
        name: String,
        text: String,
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
    }
}
