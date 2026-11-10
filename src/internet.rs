use std::{io, time::SystemTime};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chacha20poly1305::{KeyInit as _, XChaCha20Poly1305, aead::AeadInPlace as _};
use ring::{
    hmac,
    rand::{SecureRandom as _, SystemRandom},
};
use serde::{Deserialize, Serialize};

pub mod bootstrap;
pub mod directory;
#[cfg(feature = "native-media")]
pub mod live;
#[cfg(feature = "native-media")]
mod live_datagram;
pub(crate) mod port_mapping;
pub mod routing;

const INVITE_PREFIX: &str = "lira://join/v1/";
const ROUTED_INVITE_PREFIX: &str = "lira://join/v2/";
const CATALOG_INVITE_PREFIX: &str = "lira://join/v3/";
const INVALID_INVITE: &str = "Convite de internet inválido.";
const MAX_NAME_BYTES: usize = 48 * 4;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Invite {
    id: [u8; 32],
    secret: [u8; 32],
    name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    entries: Vec<routing::SignedContact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    directory: Option<directory::Document>,
}

impl Invite {
    pub fn create(name: &str) -> Result<Self, &'static str> {
        let name = name.trim();
        if !valid_name(name) {
            return Err("Use de 1 a 48 caracteres no nome do grupo.");
        }
        let mut invite = Self {
            id: [0; 32],
            secret: [0; 32],
            name: name.to_owned(),
            entries: Vec::new(),
            directory: None,
        };
        let rng = SystemRandom::new();
        rng.fill(&mut invite.id)
            .map_err(|_| "Não foi possível gerar o convite.")?;
        rng.fill(&mut invite.secret)
            .map_err(|_| "Não foi possível gerar o convite.")?;
        Ok(invite)
    }

    pub fn parse(link: &str) -> Result<Self, &'static str> {
        if let Some(token) = link
            .trim()
            .strip_prefix(CATALOG_INVITE_PREFIX)
            .or_else(|| link.trim().strip_prefix(ROUTED_INVITE_PREFIX))
        {
            if token.len() > 32 * 1024 {
                return Err(INVALID_INVITE);
            }
            let data = URL_SAFE_NO_PAD.decode(token).map_err(|_| INVALID_INVITE)?;
            let mut invite: Self = serde_json::from_slice(&data).map_err(|_| INVALID_INVITE)?;
            if !valid_name(&invite.name) || invite.entries.len() > 4 {
                return Err(INVALID_INVITE);
            }
            if let Some(document) = &mut invite.directory {
                if !document.bounded() || document.nodes.len() > 4 {
                    return Err(INVALID_INVITE);
                }
                document
                    .nodes
                    .retain(|record| record.verify_cached(true).is_some());
                document
                    .sources
                    .retain(|source| directory::source_url(source, false).is_ok());
            }
            let group = invite.group_id();
            // An old address must not invalidate the room's durable identity.
            invite
                .entries
                .retain(|entry| entry.entry(&group, true).is_some());
            return Ok(invite);
        }
        let token = link
            .trim()
            .strip_prefix(INVITE_PREFIX)
            .ok_or(INVALID_INVITE)?;
        if token.len() > (64 + MAX_NAME_BYTES) * 4 / 3 + 2 {
            return Err(INVALID_INVITE);
        }
        let raw = URL_SAFE_NO_PAD.decode(token).map_err(|_| INVALID_INVITE)?;
        let id = raw
            .get(..32)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or(INVALID_INVITE)?;
        let secret = raw
            .get(32..64)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or(INVALID_INVITE)?;
        let name = std::str::from_utf8(raw.get(64..).ok_or(INVALID_INVITE)?)
            .map_err(|_| INVALID_INVITE)?;
        if !valid_name(name) {
            return Err(INVALID_INVITE);
        }
        Ok(Self {
            id,
            secret,
            name: name.to_owned(),
            entries: Vec::new(),
            directory: None,
        })
    }

    pub fn link(&self) -> String {
        if !self.entries.is_empty() || self.directory.is_some() {
            let mut bounded = self.clone();
            loop {
                if let Ok(data) = serde_json::to_vec(&bounded)
                    && data.len() <= 24 * 1024
                {
                    let prefix = if bounded.directory.is_some() {
                        CATALOG_INVITE_PREFIX
                    } else {
                        ROUTED_INVITE_PREFIX
                    };
                    return format!("{prefix}{}", URL_SAFE_NO_PAD.encode(data));
                }
                if let Some(directory) = &mut bounded.directory
                    && directory.nodes.pop().is_some()
                {
                    continue;
                }
                if bounded.entries.pop().is_some() {
                    continue;
                }
                if let Some(directory) = &mut bounded.directory
                    && directory.sources.pop().is_some()
                {
                    continue;
                }
                break;
            }
        }
        let mut raw = Vec::with_capacity(64 + self.name.len());
        raw.extend(self.id);
        raw.extend(self.secret);
        raw.extend(self.name.as_bytes());
        format!("{INVITE_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw))
    }

    pub(crate) fn with_directory(mut self, mut document: directory::Document) -> Self {
        document.nodes.truncate(4);
        document.sources.truncate(directory::MAX_SOURCES);
        if !document.nodes.is_empty() || !document.sources.is_empty() {
            self.directory = Some(document);
        }
        self
    }
    pub(crate) fn directory(&self) -> directory::Document {
        self.directory.clone().unwrap_or_default()
    }

    pub fn group_id(&self) -> String {
        format!("internet/{}", URL_SAFE_NO_PAD.encode(self.id))
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn same_group(&self, other: &Self) -> bool {
        self.id == other.id && self.secret == other.secret
    }

    pub(crate) fn discovery(&self) -> [u8; 32] {
        self.derive(b"lira/discovery/v1", &[])
    }

    pub(crate) fn topic(&self) -> String {
        format!(
            "lira-clean/internet/v1/{}",
            URL_SAFE_NO_PAD.encode(self.derive(b"lira/topic/v1", &[]))
        )
    }

    pub(crate) fn seal(&self, author: &libp2p::PeerId, data: &[u8]) -> io::Result<Vec<u8>> {
        let key = self.chat_key(author);
        let mut nonce = [0; 24];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| crypto_error())?;
        let mut ciphertext = now().to_be_bytes().to_vec();
        ciphertext.extend(data);
        key.encrypt_in_place((&nonce).into(), &self.id, &mut ciphertext)
            .map_err(|_| crypto_error())?;
        let mut packet = nonce.to_vec();
        packet.extend(ciphertext);
        Ok(packet)
    }

    pub(crate) fn open(&self, author: &libp2p::PeerId, packet: &[u8]) -> Option<Vec<u8>> {
        let (nonce, ciphertext) = packet.split_at_checked(24)?;
        let mut data = ciphertext.to_vec();
        self.chat_key(author)
            .decrypt_in_place(nonce.into(), &self.id, &mut data)
            .ok()?;
        let created = u64::from_be_bytes(data.get(..8)?.try_into().ok()?);
        (created.abs_diff(now()) <= 90).then(|| data[8..].to_vec())
    }

    fn chat_key(&self, author: &libp2p::PeerId) -> XChaCha20Poly1305 {
        let key = self.derive(b"lira/chat/v1", &author.to_bytes());
        XChaCha20Poly1305::new((&key).into())
    }

    pub fn file_proof(&self, challenge: &[u8], request: &[u8]) -> [u8; 32] {
        let key = self.derive(b"lira/file-access/v1", &[]);
        let mut proof = hmac::Context::with_key(&hmac::Key::new(hmac::HMAC_SHA256, &key));
        proof.update(challenge);
        proof.update(request);
        let mut result = [0; 32];
        result.copy_from_slice(proof.sign().as_ref());
        result
    }

    pub fn verify_file_proof(&self, challenge: &[u8], request: &[u8], proof: &[u8]) -> bool {
        let key = self.derive(b"lira/file-access/v1", &[]);
        let mut data = challenge.to_vec();
        data.extend(request);
        hmac::verify(&hmac::Key::new(hmac::HMAC_SHA256, &key), &data, proof).is_ok()
    }

    fn derive(&self, label: &[u8], context: &[u8]) -> [u8; 32] {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &self.secret);
        let mut input = hmac::Context::with_key(&key);
        input.update(label);
        input.update(&self.id);
        input.update(context);
        let mut output = [0; 32];
        output.copy_from_slice(input.sign().as_ref());
        output
    }

    pub(crate) fn entries(&self) -> &[routing::SignedContact] {
        &self.entries
    }

    pub(crate) fn with_entry(&self, entry: routing::SignedContact) -> Self {
        let mut invite = self.clone();
        let group = self.group_id();
        if let Some((peer, _)) = entry.entry(&group, true) {
            invite.entries.retain(|current| {
                current
                    .entry(&group, true)
                    .is_some_and(|(id, _)| id != peer)
            });
            invite.entries.insert(0, entry);
            invite.entries.truncate(4);
        }
        invite
    }
}

fn valid_name(name: &str) -> bool {
    (1..=48).contains(&name.chars().count()) && !name.chars().any(char::is_control)
}

fn crypto_error() -> io::Error {
    io::Error::other("Não foi possível criptografar a mensagem do grupo.")
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn group_packets_authenticate_the_author_and_reject_tampering() {
        let invite = Invite::create("Amigos").unwrap();
        let author = libp2p::identity::Keypair::generate_ed25519()
            .public()
            .to_peer_id();
        let other_author = libp2p::identity::Keypair::generate_ed25519()
            .public()
            .to_peer_id();
        let mut packet = invite.seal(&author, b"mensagem privada").unwrap();
        assert_eq!(invite.open(&author, &packet).unwrap(), b"mensagem privada");
        assert!(invite.open(&other_author, &packet).is_none());
        assert!(
            Invite::create("Outro grupo")
                .unwrap()
                .open(&author, &packet)
                .is_none()
        );
        packet[25] ^= 1;
        assert!(invite.open(&author, &packet).is_none());
        let proof = invite.file_proof(b"nonce", b"arquivo e destinatario");
        assert!(invite.verify_file_proof(b"nonce", b"arquivo e destinatario", &proof));
        assert!(!invite.verify_file_proof(b"nonce", b"outro arquivo", &proof));
    }
}
