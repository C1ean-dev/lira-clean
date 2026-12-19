//! Compatibilidade com o Lira normal (cliente Electron/mapa 2D), 100% Rust.
//!
//! Este módulo implementa o lado *convidado* do protocolo atual do Lira:
//! identidade ECDSA P-256, handshake E2EE com binding DTLS, ratchet pairwise,
//! Sender Keys de grupo (escopo `room`), room-control assinado, convites
//! `LIRA-ALL:`/`LIRA-DIRECT:`/`lira://join`, anúncios assinados do Hub
//! `/rooms`, validação de TURN e mensagens de sinalização PeerJS.
//! O transporte WebRTC/WebSocket fica em [`transport`] atrás da feature
//! `lira-compat-transport`. Arquitetura e limites: `docs/lira-compat.md`.
//!
//! Segurança / PC fraco: todo payload vindo de peer é validado com limites
//! duros de tamanho antes de qualquer alocação grande ou trabalho cripto;
//! estado de ratchet só é commitado depois de AEAD + parse validarem
//! (mesma regra do Lira normal, anti-DoS de cadeia).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use hkdf::Hkdf;
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::{PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub mod binarypack;
pub mod friends;
#[cfg(feature = "lira-compat-transport")]
pub mod friends_transport;
pub mod hub;
#[cfg(feature = "lira-compat-transport")]
pub mod media;
pub mod sframe;
#[cfg(feature = "lira-compat-transport")]
pub mod transport;

/// Host público atual do lira-signaling (code.run). O Render está morto;
/// nenhum default pode apontar para `onrender.com`.
pub const SIGNALING_HOST: &str = "p01--lira--tj9yvq5j5cgs.code.run";
pub const SIGNALING_HTTPS: &str = "https://p01--lira--tj9yvq5j5cgs.code.run";
pub const PEERJS_WSS: &str = "wss://p01--lira--tj9yvq5j5cgs.code.run/peerjs";
pub const ROOMS_WSS: &str = "wss://p01--lira--tj9yvq5j5cgs.code.run/rooms";
pub const PUBLISHED_ROOMS_HTTPS: &str = "https://p01--lira--tj9yvq5j5cgs.code.run/published-rooms";
pub const TURN_CREDENTIALS_URL: &str = "https://p01--lira--tj9yvq5j5cgs.code.run/turn/credentials";
pub const TURN_METERED_URL: &str =
    "https://p01--lira--tj9yvq5j5cgs.code.run/turn/metered-credentials";

/// Versão do protocolo do Lira normal que este cliente declara no
/// `PLAYER_JOIN`. Sem isso o host rejeita o convidado como desatualizado.
/// Atualizar junto com o Lira normal quando o mínimo subir.
pub const LIRA_APP_VERSION: &str = "1.1.218";
pub const LIRA_MIN_COMPATIBLE_VERSION: &str = "1.1.211";
pub const LIRA_E2EE_VERSION: u64 = 2;

/// Limites duros para payload de peer (PC fraco / anti-DoS).
pub const MAX_PEER_MESSAGE_BYTES: usize = 1024 * 1024;
/// Limite de anexo inline no chat do Lira (15 MiB brutos, espelhando `MAX_INLINE_FILE_BYTES`).
pub const MAX_INLINE_ATTACHMENT_BYTES: usize = 15 * 1024 * 1024;
/// Limite de arquivo via `fileOffer`/P2P no chat do Lira (1 GiB, espelhando `MAX_CHAT_FILE_BYTES`).
pub const MAX_CHAT_FILE_BYTES: u64 = 1024 * 1024 * 1024;
/// Tamanho do pedaço na transferência P2P de arquivos do chat (`CHAT_FILE_CHUNK_BYTES`).
pub const CHAT_FILE_CHUNK_BYTES: usize = 128 * 1024;
/// Teto do plaintext de envelope de grupo (comporta anexo inline de 15 MiB cifrado em JSON).
pub const MAX_GROUP_ENVELOPE_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_CHAT_CONTENT_CHARS: usize = 4000;
pub const MAX_NAME_CHARS: usize = 64;
pub const MAX_ID_LEN: usize = 512;
pub const MAX_INVITE_LEN: usize = 160_000;
pub const MAX_INVITE_LINK_LEN: usize = 30_000;
pub const MAX_SKIPPED_KEYS: u64 = 256;
const MAX_SEEN_SEQS: usize = 512;
pub const HANDSHAKE_MAX_SKEW_MS: i64 = 300_000;
pub const HUB_MAX_SKEW_MS: i64 = 20_000;
pub const DIRECT_INVITE_MAX_LIFETIME_MS: i64 = 15 * 60_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompatError {
    Invalid(&'static str),
    Signature,
    Replay,
    Downgrade,
    Expired,
    TooLarge,
    Crypto,
}

impl fmt::Display for CompatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(why) => write!(f, "payload inválido: {why}"),
            Self::Signature => write!(f, "assinatura inválida"),
            Self::Replay => write!(f, "replay detectado"),
            Self::Downgrade => write!(f, "downgrade de epoch/versão rejeitado"),
            Self::Expired => write!(f, "expirado ou fora da janela de tempo"),
            Self::TooLarge => write!(f, "payload acima do limite"),
            Self::Crypto => write!(f, "falha criptográfica"),
        }
    }
}
impl std::error::Error for CompatError {}

pub type Result<T> = std::result::Result<T, CompatError>;

fn invalid<T>(why: &'static str) -> Result<T> {
    Err(CompatError::Invalid(why))
}

pub fn b64url_encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn standard_b64_encode(bytes: &[u8]) -> String {
    BASE64_STANDARD.encode(bytes)
}

pub fn standard_b64_decode(value: &str, max_bytes: usize) -> Result<Vec<u8>> {
    if value.len() > max_bytes.saturating_mul(2).saturating_add(8) {
        return Err(CompatError::TooLarge);
    }
    let decoded = BASE64_STANDARD
        .decode(value)
        .map_err(|_| CompatError::Invalid("base64"))?;
    if decoded.len() > max_bytes {
        return Err(CompatError::TooLarge);
    }
    Ok(decoded)
}

pub fn create_chat_file_id() -> Result<String> {
    Ok(b64url_encode(&random_bytes::<16>()?))
}

pub fn guess_mime_type(file_name: &str) -> &'static str {
    let ext = file_name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "txt" | "log" | "md" => "text/plain",
        "csv" => "text/csv",
        "json" => "application/json",
        "xml" => "application/xml",
        "zip" => "application/zip",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}

pub fn is_previewable_image_mime(mime_type: &str) -> bool {
    matches!(
        mime_type.to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif" | "image/bmp"
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatFileOffer {
    pub id: String,
    pub name: String,
    pub size: u64,
    #[serde(rename = "type")]
    pub mime_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatAttachment {
    pub id: String,
    pub name: String,
    pub size: u64,
    #[serde(rename = "type")]
    pub mime_type: String,
    #[serde(rename = "dataUrl")]
    pub data_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncryptedAttachmentDescriptor {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub mime_type: String,
    pub iv: String,
    pub key_b64: String,
    pub digest_b64: String,
    pub ciphertext_b64: String,
}

fn attachment_cipher_digest(iv_b64: &str, ciphertext_b64: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"lira-e2ee-v1-att|");
    hasher.update(iv_b64.as_bytes());
    hasher.update(b"|");
    hasher.update(ciphertext_b64.as_bytes());
    hasher.finalize().into()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn decode_data_url(data_url: &str, max_bytes: usize) -> Result<(String, Vec<u8>)> {
    let rest = data_url
        .strip_prefix("data:")
        .ok_or(CompatError::Invalid("dataUrl"))?;
    let (meta, payload) = rest
        .split_once(',')
        .ok_or(CompatError::Invalid("dataUrl"))?;
    let mime = meta
        .strip_suffix(";base64")
        .ok_or(CompatError::Invalid("dataUrl base64"))?;
    let mime_type = if mime.is_empty() {
        "application/octet-stream".to_string()
    } else {
        mime.chars().take(128).collect()
    };
    let bytes = standard_b64_decode(payload, max_bytes)?;
    Ok((mime_type, bytes))
}

/// Cifra um anexo inline no formato `EncryptedAttachmentDescriptor` do Lira
/// (`src/crypto/attachmentCrypto.ts`).
pub fn encrypt_attachment(
    id: &str,
    name: &str,
    mime_type: &str,
    raw_bytes: &[u8],
) -> Result<EncryptedAttachmentDescriptor> {
    if id.is_empty() || id.len() > 64 || name.is_empty() {
        return invalid("anexo");
    }
    if raw_bytes.len() > MAX_INLINE_ATTACHMENT_BYTES {
        return Err(CompatError::TooLarge);
    }
    let safe_name: String = name.chars().take(255).collect();
    let safe_mime: String = if mime_type.trim().is_empty() {
        "application/octet-stream".to_string()
    } else {
        mime_type.trim().chars().take(128).collect()
    };
    let data_url = format!("data:{safe_mime};base64,{}", standard_b64_encode(raw_bytes));
    let file_key = random_bytes::<32>()?;
    let aad = format!("lira-e2ee-v1-att-aad|{id}|{safe_name}|{safe_mime}");
    let (iv, ciphertext_b64) = aes_gcm_encrypt_with_limit(
        &file_key,
        data_url.as_bytes(),
        aad.as_bytes(),
        MAX_GROUP_ENVELOPE_BYTES,
    )?;
    let digest = attachment_cipher_digest(&iv, &ciphertext_b64);
    Ok(EncryptedAttachmentDescriptor {
        id: id.to_string(),
        name: safe_name,
        size: raw_bytes.len() as u64,
        mime_type: safe_mime,
        iv,
        key_b64: b64url_encode(&file_key),
        digest_b64: b64url_encode(&digest),
        ciphertext_b64,
    })
}

/// Decifra um `EncryptedAttachmentDescriptor` vindo do Lira, conferindo o
/// digest SHA-256 antes do AES-256-GCM e devolvendo `(ChatAttachment, raw_bytes)`.
pub fn decrypt_attachment(
    descriptor: &EncryptedAttachmentDescriptor,
) -> Result<(ChatAttachment, Vec<u8>)> {
    if descriptor.id.is_empty()
        || descriptor.id.len() > 64
        || descriptor.name.is_empty()
        || descriptor.name.chars().count() > 255
        || descriptor.mime_type.chars().count() > 128
        || descriptor.size > MAX_INLINE_ATTACHMENT_BYTES as u64
    {
        return invalid("anexo cifrado");
    }
    let expected = b64url_decode(&descriptor.digest_b64, 32)?;
    let actual = attachment_cipher_digest(&descriptor.iv, &descriptor.ciphertext_b64);
    if !constant_time_eq(&expected, &actual) {
        return Err(CompatError::Crypto);
    }
    let key_vec = b64url_decode(&descriptor.key_b64, 32)?;
    if key_vec.len() != 32 {
        return invalid("chave de anexo");
    }
    let mut file_key = [0u8; 32];
    file_key.copy_from_slice(&key_vec);
    let aad = format!(
        "lira-e2ee-v1-att-aad|{}|{}|{}",
        descriptor.id, descriptor.name, descriptor.mime_type
    );
    let plain = aes_gcm_decrypt_with_limit(
        &file_key,
        &descriptor.iv,
        &descriptor.ciphertext_b64,
        aad.as_bytes(),
        MAX_GROUP_ENVELOPE_BYTES,
    )?;
    let data_url = String::from_utf8(plain).map_err(|_| CompatError::Invalid("dataUrl utf8"))?;
    let (_, raw_bytes) = decode_data_url(&data_url, MAX_INLINE_ATTACHMENT_BYTES)?;
    let attachment = ChatAttachment {
        id: descriptor.id.clone(),
        name: descriptor.name.clone(),
        size: descriptor.size,
        mime_type: descriptor.mime_type.clone(),
        data_url,
    };
    Ok((attachment, raw_bytes))
}

/// Decodifica base64url sem padding de forma estrita (charset, tamanho e
/// forma canônica), com limite de entrada.
pub fn b64url_decode(value: &str, max_bytes: usize) -> Result<Vec<u8>> {
    if value.len() > max_bytes.saturating_mul(2).saturating_add(4) {
        return Err(CompatError::TooLarge);
    }
    if value.is_empty()
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        || value.len() % 4 == 1
    {
        return invalid("base64url");
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| CompatError::Invalid("base64url"))?;
    if decoded.len() > max_bytes || b64url_encode(&decoded) != value {
        return invalid("base64url não canônico");
    }
    Ok(decoded)
}

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut buf = [0u8; N];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut buf)
        .map_err(|_| CompatError::Crypto)?;
    Ok(buf)
}

/// UUID v4 (formato usado nos peer ids `lira-<sala>-peer-<uuid>`).
pub fn random_uuid_v4() -> Result<String> {
    let mut b = random_bytes::<16>()?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    ))
}

pub fn guest_peer_id(room: &str) -> Result<String> {
    Ok(format!("lira-{room}-peer-{}", random_uuid_v4()?))
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_ID_LEN
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
}

fn valid_fingerprint(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Identidade P-256 do Lira normal: ECDSA (assinatura) com a mesma chave
/// pública bruta SEC1 não comprimida (65 bytes, 87 chars b64url) e
/// fingerprint = SHA-256 hex da chave bruta.
#[derive(Clone)]
pub struct Identity {
    signing: SigningKey,
}

impl Identity {
    pub fn generate() -> Result<Self> {
        loop {
            let scalar = random_bytes::<32>()?;
            if let Ok(identity) = Self::from_scalar_bytes(&scalar) {
                return Ok(identity);
            }
        }
    }

    pub fn from_scalar_bytes(scalar: &[u8]) -> Result<Self> {
        let signing =
            SigningKey::from_slice(scalar).map_err(|_| CompatError::Invalid("escalar P-256"))?;
        Ok(Self { signing })
    }

    /// Escalar privado para persistência no perfil. Quem chama é
    /// responsável por guardar com permissão restrita; nunca logar.
    pub fn scalar_bytes(&self) -> [u8; 32] {
        self.signing.to_bytes().into()
    }

    pub fn public_key_bytes(&self) -> [u8; 65] {
        let point = self.signing.verifying_key().to_encoded_point(false);
        let mut out = [0u8; 65];
        out.copy_from_slice(point.as_bytes());
        out
    }

    pub fn public_key_b64(&self) -> String {
        b64url_encode(&self.public_key_bytes())
    }

    pub fn fingerprint(&self) -> String {
        sha256_hex(&self.public_key_bytes())
    }

    /// Assinatura ECDSA P-256/SHA-256 em formato raw `r||s` (64 bytes,
    /// 86 chars b64url), igual ao WebCrypto do Lira normal.
    pub fn sign_b64(&self, data: &[u8]) -> String {
        let signature: Signature = self.signing.sign(data);
        b64url_encode(&signature.to_bytes())
    }
}

fn verifying_key_from_b64(public_key_b64: &str) -> Result<VerifyingKey> {
    if public_key_b64.len() != 87 {
        return invalid("chave pública P-256 deve ter 87 chars b64url");
    }
    let raw = b64url_decode(public_key_b64, 65)?;
    if raw.len() != 65 || raw[0] != 0x04 {
        return invalid("chave pública P-256 SEC1");
    }
    VerifyingKey::from_sec1_bytes(&raw).map_err(|_| CompatError::Invalid("ponto P-256"))
}

pub fn fingerprint_of_public_key_b64(public_key_b64: &str) -> Result<String> {
    let key = verifying_key_from_b64(public_key_b64)?;
    Ok(sha256_hex(key.to_encoded_point(false).as_bytes()))
}

pub fn verify_signature_b64(public_key_b64: &str, signature_b64: &str, data: &[u8]) -> Result<()> {
    if signature_b64.len() != 86 {
        return invalid("assinatura P-256 deve ter 86 chars b64url");
    }
    let raw = b64url_decode(signature_b64, 64)?;
    let signature =
        Signature::from_slice(&raw).map_err(|_| CompatError::Invalid("assinatura P-256"))?;
    let key = verifying_key_from_b64(public_key_b64)?;
    key.verify(data, &signature)
        .map_err(|_| CompatError::Signature)
}

/// JSON canônico compatível com o `JSON.stringify` + replacer de chaves
/// ordenadas do Lira normal (room-control): objetos com chaves ordenadas
/// por unidade UTF-16 (ordem do `Object.keys().sort()` em JS), arrays na
/// ordem, strings com escape do JSON.stringify e números no formato JS.
pub fn canonical_json(value: &Value) -> Result<String> {
    let mut out = String::new();
    write_canonical(value, &mut out, 0)?;
    if out.len() > MAX_PEER_MESSAGE_BYTES {
        return Err(CompatError::TooLarge);
    }
    Ok(out)
}

fn write_canonical(value: &Value, out: &mut String, depth: usize) -> Result<()> {
    if depth > 32 || out.len() > MAX_PEER_MESSAGE_BYTES {
        return Err(CompatError::TooLarge);
    }
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(&js_number(number)?),
        Value::String(text) => write_js_string(text, out),
        Value::Array(items) => {
            if items.len() > 4096 {
                return Err(CompatError::TooLarge);
            }
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical(item, out, depth + 1)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            if map.len() > 1024 {
                return Err(CompatError::TooLarge);
            }
            let mut keys: Vec<&String> = map.keys().collect();
            // JS sort() compara por unidades de código UTF-16.
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_js_string(key, out);
                out.push(':');
                if let Some(item) = map.get(*key) {
                    write_canonical(item, out, depth + 1)?;
                }
            }
            out.push('}');
        }
    }
    Ok(())
}

fn write_js_string(text: &str, out: &mut String) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
}

fn js_number(number: &serde_json::Number) -> Result<String> {
    if let Some(int) = number.as_i64() {
        return Ok(int.to_string());
    }
    if let Some(uint) = number.as_u64() {
        // JS perde precisão acima de 2^53; payloads do Lira não chegam lá.
        return Ok(uint.to_string());
    }
    let value = number.as_f64().ok_or(CompatError::Invalid("número"))?;
    if !value.is_finite() {
        return invalid("número não finito");
    }
    if value == 0.0 {
        return Ok("0".to_string()); // JSON.stringify(-0) === "0"
    }
    if value.fract() == 0.0 && value.abs() < 1e21 {
        return Ok(format!("{value:.0}"));
    }
    // Formato exponencial do JS: 1e+21 / 1.5e-7 (Rust: 1e21 / 1.5e-7).
    let text = format!("{value:e}");
    if let Some((mantissa, exponent)) = text.split_once('e') {
        if let Ok(exp) = exponent.parse::<i32>() {
            if (-6..21).contains(&exp) {
                // JS usa decimal nessa faixa.
                let decimal = format!("{value}");
                return Ok(decimal);
            }
            let sign = if exp >= 0 { "+" } else { "" };
            return Ok(format!("{mantissa}e{sign}{exp}"));
        }
    }
    Ok(text)
}

/// Fingerprints DTLS de um SDP, no formato do Lira normal:
/// `sha-256:aa:bb:...` minúsculo, únicos, ordenados e unidos por vírgula.
pub fn dtls_fingerprint_from_sdp(sdp: &str) -> Option<String> {
    if sdp.len() > 256 * 1024 {
        return None;
    }
    let mut found = BTreeSet::new();
    for line in sdp.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("a=fingerprint:") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let (Some(algo), Some(value), None) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if !algo.eq_ignore_ascii_case("sha-256")
            || value.len() > 200
            || !value.bytes().all(|b| b.is_ascii_hexdigit() || b == b':')
        {
            continue;
        }
        found.insert(format!("sha-256:{}", value.to_ascii_lowercase()));
    }
    if found.is_empty() {
        None
    } else {
        Some(found.into_iter().collect::<Vec<_>>().join(","))
    }
}

// ---------------------------------------------------------------- convites

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectInvite {
    pub version: u64,
    pub kind: String,
    pub session: String,
    pub room: String,
    pub host: String,
    pub guest: String,
    #[serde(rename = "expiresAt")]
    pub expires_at: i64,
    pub description: SessionDescription,
    #[serde(rename = "hostKeyFp", skip_serializing_if = "Option::is_none")]
    pub host_key_fp: Option<String>,
    #[serde(rename = "ownerKeyFp", skip_serializing_if = "Option::is_none")]
    pub owner_key_fp: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDescription {
    #[serde(rename = "type")]
    pub kind: String,
    pub sdp: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedInvite {
    pub room: String,
    /// Peer id do host no PeerServer (determinístico ou aleatório do convite).
    pub host_peer_id: String,
    /// Fingerprint esperado do host; quando presente, o handshake E2EE
    /// precisa provar essa chave antes de qualquer `PLAYER_JOIN`.
    pub host_key_fp: Option<String>,
    pub owner_key_fp: Option<String>,
    /// Oferta direta embutida (SDP), quando o convite a carrega.
    pub direct: Option<DirectInvite>,
}

fn valid_room_code(room: &str) -> bool {
    let mut chars = room.chars();
    match chars.next() {
        Some(first) if first.is_ascii_uppercase() || first.is_ascii_digit() => {}
        _ => return false,
    }
    room.len() <= 100
        && room
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn valid_host_peer_id(id: &str, room: &str) -> bool {
    if id == format!("lira-{room}-host") {
        return true;
    }
    // lira-<ROOM>-s-<32 hex>-host
    let Some(rest) = id.strip_prefix(&format!("lira-{room}-s-")) else {
        return false;
    };
    let Some(hex) = rest.strip_suffix("-host") else {
        return false;
    };
    hex.len() == 32
        && hex
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Peer id de destino para um `hostId` anunciado no Hub. O Lira publica
/// ali o `localPlayer.id`, que só é um peer id do PeerServer quando a
/// sala já está hospedada online; nos demais casos (id estável `u-…`)
/// o destino cai no determinístico da sala.
fn hub_announcement_peer_id(host_id: &str, room: &str) -> String {
    if valid_host_peer_id(host_id, room) {
        host_id.to_string()
    } else {
        format!("lira-{room}-host")
    }
}

fn decode_invite_payload(prefix: &str, text: &str) -> Result<Value> {
    if text.len() > MAX_INVITE_LEN {
        return Err(CompatError::TooLarge);
    }
    let encoded = text
        .trim()
        .strip_prefix(prefix)
        .ok_or(CompatError::Invalid("prefixo de convite"))?;
    let bytes = b64url_decode(encoded, MAX_INVITE_LEN)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| CompatError::Invalid("convite utf-8"))?;
    serde_json::from_str(text).map_err(|_| CompatError::Invalid("convite json"))
}

fn validate_direct_invite(value: &Value, now_ms: i64) -> Result<DirectInvite> {
    let invite: DirectInvite =
        serde_json::from_value(value.clone()).map_err(|_| CompatError::Invalid("direct"))?;
    if invite.version != 1
        || (invite.kind != "offer" && invite.kind != "answer")
        || !valid_room_code(&invite.room)
        || !(8..=80).contains(&invite.session.len())
        || !invite
            .session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        || !valid_host_peer_id(&invite.host, &invite.room)
        || !invite
            .guest
            .starts_with(&format!("lira-{}-peer-", invite.room))
        || invite.guest.len() > 160
        || !invite
            .guest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        || invite.description.kind != invite.kind
        || !invite.description.sdp.starts_with("v=0")
        || invite.description.sdp.len() > 100_000
        || invite
            .host_key_fp
            .as_deref()
            .is_some_and(|fp| !valid_fingerprint(fp))
        || invite
            .owner_key_fp
            .as_deref()
            .is_some_and(|fp| !valid_fingerprint(fp))
    {
        return invalid("direct");
    }
    if invite.expires_at <= now_ms || invite.expires_at > now_ms + DIRECT_INVITE_MAX_LIFETIME_MS {
        return Err(CompatError::Expired);
    }
    Ok(invite)
}

fn parse_all_invite(text: &str, now_ms: i64) -> Result<ParsedInvite> {
    let value = decode_invite_payload("LIRA-ALL:", text)?;
    let obj = value.as_object().ok_or(CompatError::Invalid("all"))?;
    if obj.get("version").and_then(Value::as_u64) != Some(1) {
        return invalid("all version");
    }
    let room = obj
        .get("room")
        .and_then(Value::as_str)
        .filter(|room| valid_room_code(room))
        .ok_or(CompatError::Invalid("all room"))?
        .to_string();
    let host_key_fp = match obj.get("hostKeyFp") {
        None | Some(Value::Null) => None,
        Some(Value::String(fp)) if valid_fingerprint(fp) => Some(fp.clone()),
        _ => return invalid("all hostKeyFp"),
    };
    let owner_key_fp = match obj.get("ownerKeyFp") {
        None | Some(Value::Null) => None,
        Some(Value::String(fp)) if valid_fingerprint(fp) => Some(fp.clone()),
        _ => return invalid("all ownerKeyFp"),
    };
    // 'render' é o nome legado do tier primário; hoje ele aponta para o
    // code.run. 'public' é o PeerServer público (fallback do Lira normal).
    let signaling = match obj.get("signaling") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s == "render" || s == "public" => Some(s.clone()),
        _ => return invalid("all signaling"),
    };
    let host_peer_id = match obj.get("hostPeerId") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) => {
            if signaling.is_none() || host_key_fp.is_none() || !valid_host_peer_id(id, &room) {
                return invalid("all hostPeerId");
            }
            Some(id.clone())
        }
        _ => return invalid("all hostPeerId"),
    };
    // Oferta direta expirada não invalida as outras rotas (regra do Lira).
    let mut direct = None;
    if let Some(raw_direct) = obj.get("direct") {
        if !raw_direct.is_null() {
            let expires = raw_direct
                .get("expiresAt")
                .and_then(Value::as_i64)
                .ok_or(CompatError::Invalid("all direct"))?;
            if raw_direct.get("kind").and_then(Value::as_str) != Some("offer")
                || raw_direct.get("room").and_then(Value::as_str) != Some(room.as_str())
            {
                return invalid("all direct");
            }
            if expires > now_ms {
                direct = Some(validate_direct_invite(raw_direct, now_ms)?);
            }
        }
    }
    if let (Some(owner), Some(offer)) = (&owner_key_fp, &direct) {
        if let Some(offer_owner) = &offer.owner_key_fp {
            if owner != offer_owner {
                return invalid("all ownerKeyFp diverge do direct");
            }
        }
    }
    if signaling.is_none() && direct.is_none() {
        // Sem rota utilizável por este cliente (ex.: só IPv6/LAN).
        return invalid("convite sem rota de sinalização suportada");
    }
    Ok(ParsedInvite {
        host_peer_id: host_peer_id.unwrap_or_else(|| format!("lira-{room}-host")),
        room,
        host_key_fp,
        owner_key_fp,
        direct,
    })
}

/// Aceita: código de sala puro, `LIRA-ALL:`, `LIRA-DIRECT:` (offer),
/// `lira://join?invite=...` e `https://<code.run>/join#invite=...`.
/// Links aninhados e parâmetros extras são rejeitados (regra do Lira).
pub fn parse_invite(input: &str, now_ms: i64) -> Result<ParsedInvite> {
    let value = input.trim();
    if value.len() > MAX_INVITE_LEN {
        return Err(CompatError::TooLarge);
    }
    if let Some(rest) = value.strip_prefix("lira://join") {
        if value.len() > MAX_INVITE_LINK_LEN {
            return Err(CompatError::TooLarge);
        }
        let query = rest
            .strip_prefix('?')
            .ok_or(CompatError::Invalid("link lira://join"))?;
        let mut invite = None;
        for pair in query.split('&') {
            let (key, raw) = pair
                .split_once('=')
                .ok_or(CompatError::Invalid("link lira://join"))?;
            if key != "invite" || invite.is_some() {
                return invalid("link lira://join parâmetros");
            }
            invite = Some(
                url::form_urlencoded::parse(format!("invite={raw}").as_bytes())
                    .next()
                    .map(|(_, value)| value.into_owned())
                    .ok_or(CompatError::Invalid("link lira://join"))?,
            );
        }
        let invite = invite.ok_or(CompatError::Invalid("link lira://join"))?;
        if invite.to_ascii_lowercase().starts_with("lira:")
            || invite.to_ascii_lowercase().starts_with("http")
        {
            return invalid("link aninhado");
        }
        return parse_invite(&invite, now_ms);
    }
    if let Some(fragment) = value
        .strip_prefix("https://p01--lira--tj9yvq5j5cgs.code.run/join#")
        .or_else(|| value.strip_prefix("https://p01--lira--tj9yvq5j5cgs.code.run/join/#"))
    {
        if value.len() > MAX_INVITE_LINK_LEN + 64 {
            return Err(CompatError::TooLarge);
        }
        let mut invite = None;
        for (key, raw) in url::form_urlencoded::parse(fragment.as_bytes()) {
            if key != "invite" || invite.is_some() {
                return invalid("link /join parâmetros");
            }
            invite = Some(raw.into_owned());
        }
        let invite = invite.ok_or(CompatError::Invalid("link /join"))?;
        if invite.to_ascii_lowercase().starts_with("lira:")
            || invite.to_ascii_lowercase().starts_with("http")
        {
            return invalid("link aninhado");
        }
        return parse_invite(&invite, now_ms);
    }
    if value.starts_with("LIRA-ALL:") {
        return parse_all_invite(value, now_ms);
    }
    if value.starts_with("LIRA-DIRECT:") {
        let raw = decode_invite_payload("LIRA-DIRECT:", value)?;
        let direct = validate_direct_invite(&raw, now_ms)?;
        if direct.kind != "offer" {
            return invalid("direct precisa ser offer para entrar");
        }
        return Ok(ParsedInvite {
            host_peer_id: direct.host.clone(),
            room: direct.room.clone(),
            host_key_fp: direct.host_key_fp.clone(),
            owner_key_fp: direct.owner_key_fp.clone(),
            direct: Some(direct),
        });
    }
    if value.starts_with("LIRA-LAN:") {
        return invalid("convite LAN não suportado nesta rodada");
    }
    let room = value.to_ascii_uppercase();
    if !valid_room_code(&room) {
        return invalid("código de sala");
    }
    Ok(ParsedInvite {
        host_peer_id: format!("lira-{room}-host"),
        room,
        host_key_fp: None,
        owner_key_fp: None,
        direct: None,
    })
}

// --------------------------------------------------------------------- Hub

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubEventKind {
    Announce,
    Heartbeat,
    Unregister,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedRoomAnnouncement {
    pub kind: HubEventKind,
    pub room_code: String,
    pub host_peer_id: String,
    pub host_name: String,
    /// Fingerprint do assinante; `None` no relay JSON, cujo servidor
    /// remove a assinatura e sanitiza a metadata (como no Lira).
    pub host_key_fp: Option<String>,
    pub player_count: u64,
    pub max_players: u64,
    /// Nome/descrição/cores da sala (vazios num `UNREGISTER_ROOM`).
    pub name: String,
    pub description: String,
    pub host_color: String,
    pub color: String,
    pub created_at: i64,
    pub last_heartbeat: i64,
    pub zones_count: u64,
    pub is_official: bool,
    /// `true` quando a sala está publicada no servidor Lira (`/published-rooms`).
    pub is_server_published: bool,
    pub announcement_id: Option<String>,
    /// Timestamp assinado do evento (frescor ±20 s já conferido).
    pub timestamp: i64,
}

impl VerifiedRoomAnnouncement {
    /// Indica se há um anfitrião ativo pronto para receber conexões PeerJS.
    pub fn has_active_host(&self) -> bool {
        !self.host_peer_id.is_empty() && (!self.is_server_published || self.player_count > 0)
    }
}

/// Verifica um anúncio do Hub `/rooms` (ANNOUNCE_ROOM/HEARTBEAT assinado):
/// assinatura P-256 sobre
/// `["lira:room-announcement:v1",type,timestamp,roomId,metadata,avatarHash]`
/// (metadata na ordem fixa do Lira, sem hostAvatar/hostKeyFp), timestamp
/// dentro de ±20 s, hash do avatar e `hostKeyFp` derivado da chave que
/// assinou. Anúncio forjado/sem assinatura é rejeitado.
pub fn verify_hub_announcement(event: &Value, now_ms: i64) -> Result<VerifiedRoomAnnouncement> {
    let obj = event.as_object().ok_or(CompatError::Invalid("hub"))?;
    let kind = obj
        .get("type")
        .and_then(Value::as_str)
        .filter(|t| matches!(*t, "ANNOUNCE_ROOM" | "HEARTBEAT" | "UNREGISTER_ROOM"))
        .ok_or(CompatError::Invalid("hub type"))?;
    let event_kind = match kind {
        "ANNOUNCE_ROOM" => HubEventKind::Announce,
        "HEARTBEAT" => HubEventKind::Heartbeat,
        _ => HubEventKind::Unregister,
    };
    let timestamp = obj
        .get("timestamp")
        .and_then(Value::as_i64)
        .ok_or(CompatError::Invalid("hub timestamp"))?;
    if (now_ms - timestamp).abs() > HUB_MAX_SKEW_MS {
        return Err(CompatError::Expired);
    }
    let empty_info = Map::new();
    let room_info = match obj.get("roomInfo") {
        Some(Value::Object(info)) => info,
        None | Some(Value::Null) if event_kind == HubEventKind::Unregister => &empty_info,
        _ => return invalid("hub roomInfo"),
    };
    let has_room_info = obj.get("roomInfo").is_some_and(Value::is_object);
    let signature = obj
        .get("signature")
        .and_then(Value::as_object)
        .ok_or(CompatError::Invalid("hub sem assinatura"))?;
    let public_key = signature
        .get("publicKey")
        .and_then(Value::as_str)
        .ok_or(CompatError::Invalid("hub publicKey"))?;
    let signature_value = signature
        .get("value")
        .and_then(Value::as_str)
        .ok_or(CompatError::Invalid("hub signature"))?;
    let avatar_hash = match signature.get("avatarHash") {
        None | Some(Value::Null) => None,
        Some(Value::String(hash)) if valid_fingerprint(hash) => Some(hash.clone()),
        _ => return invalid("hub avatarHash"),
    };
    // hostAvatar é hasheado como JSON.stringify do objeto recebido; a ordem
    // das chaves é preservada pelo serde_json (preserve_order).
    if let Some(avatar) = room_info.get("hostAvatar") {
        if !avatar.is_null() {
            let serialized = serde_json::to_string(avatar)
                .map_err(|_| CompatError::Invalid("hub hostAvatar"))?;
            if serialized.len() > 64 * 1024 {
                return Err(CompatError::TooLarge);
            }
            if avatar_hash.as_deref() != Some(sha256_hex(serialized.as_bytes()).as_str()) {
                return Err(CompatError::Signature);
            }
        }
    }
    const METADATA_FIELDS: [&str; 15] = [
        "id",
        "code",
        "name",
        "description",
        "hostId",
        "hostName",
        "hostColor",
        "playerCount",
        "maxPlayers",
        "color",
        "createdAt",
        "lastHeartbeat",
        "zonesCount",
        "isOfficial",
        "announcementId",
    ];
    let mut metadata = Map::new();
    for field in METADATA_FIELDS {
        if let Some(value) = room_info.get(field) {
            if !value.is_null() {
                metadata.insert(field.to_string(), value.clone());
            }
        }
    }
    let room_id = obj.get("roomId").cloned().unwrap_or(Value::Null);
    // JSON.stringify do array: ordem dos campos do metadata é a de inserção
    // acima; os valores usam o formato JS (strings/números/bool).
    let mut bytes = String::from("[\"lira:room-announcement:v1\",");
    write_js_string(kind, &mut bytes);
    bytes.push(',');
    bytes.push_str(&timestamp.to_string());
    bytes.push(',');
    match &room_id {
        Value::Null => bytes.push_str("null"),
        Value::String(text) => write_js_string(text, &mut bytes),
        _ => return invalid("hub roomId"),
    }
    if !has_room_info {
        bytes.push_str(",null,");
        match &avatar_hash {
            Some(hash) => write_js_string(hash, &mut bytes),
            None => bytes.push_str("null"),
        }
        bytes.push(']');
        verify_signature_b64(public_key, signature_value, bytes.as_bytes())?;
        let host_key_fp = fingerprint_of_public_key_b64(public_key)?;
        let room_code = obj
            .get("roomId")
            .and_then(Value::as_str)
            .filter(|code| valid_room_code(code))
            .ok_or(CompatError::Invalid("hub roomId"))?
            .to_string();
        return Ok(VerifiedRoomAnnouncement {
            kind: event_kind,
            room_code,
            host_peer_id: String::new(),
            host_name: String::new(),
            host_key_fp: Some(host_key_fp),
            player_count: 0,
            max_players: 0,
            name: String::new(),
            description: String::new(),
            host_color: String::new(),
            color: String::new(),
            created_at: 0,
            last_heartbeat: 0,
            zones_count: 0,
            is_official: false,
            is_server_published: false,
            announcement_id: None,
            timestamp,
        });
    }
    bytes.push_str(",{");
    for (index, (key, value)) in metadata.iter().enumerate() {
        if index > 0 {
            bytes.push(',');
        }
        write_js_string(key, &mut bytes);
        bytes.push(':');
        match value {
            Value::String(text) => {
                if text.chars().count() > 512 {
                    return Err(CompatError::TooLarge);
                }
                write_js_string(text, &mut bytes);
            }
            Value::Number(number) => bytes.push_str(&js_number(number)?),
            Value::Bool(flag) => bytes.push_str(if *flag { "true" } else { "false" }),
            _ => return invalid("hub metadata tipo"),
        }
    }
    bytes.push_str("},");
    match &avatar_hash {
        Some(hash) => write_js_string(hash, &mut bytes),
        None => bytes.push_str("null"),
    }
    bytes.push(']');
    verify_signature_b64(public_key, signature_value, bytes.as_bytes())?;
    let host_key_fp = fingerprint_of_public_key_b64(public_key)?;
    if let Some(claimed) = room_info.get("hostKeyFp").and_then(Value::as_str) {
        if claimed != host_key_fp {
            return Err(CompatError::Signature);
        }
    }
    hub_announcement_fields(room_info, event_kind, timestamp, Some(host_key_fp))
}

/// Campos validados de um anúncio (assinado ou do relay JSON).
fn hub_announcement_fields(
    room_info: &Map<String, Value>,
    event_kind: HubEventKind,
    timestamp: i64,
    host_key_fp: Option<String>,
) -> Result<VerifiedRoomAnnouncement> {
    let text_field = |name: &str| -> Result<String> {
        room_info
            .get(name)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty() && text.chars().count() <= 512)
            .map(str::to_string)
            .ok_or(CompatError::Invalid("hub campo"))
    };
    let count_field = |name: &str| -> Result<u64> {
        room_info
            .get(name)
            .and_then(Value::as_u64)
            .filter(|count| *count <= 100_000)
            .ok_or(CompatError::Invalid("hub contagem"))
    };
    let optional_text = |name: &str, max_chars: usize| -> Result<String> {
        match room_info.get(name) {
            None | Some(Value::Null) => Ok(String::new()),
            Some(Value::String(text)) if text.chars().count() <= max_chars => Ok(text.clone()),
            _ => invalid("hub campo opcional"),
        }
    };
    let optional_count = |name: &str| -> Result<u64> {
        match room_info.get(name) {
            None | Some(Value::Null) => Ok(0),
            Some(value) => value
                .as_u64()
                .filter(|count| *count <= 100_000)
                .ok_or(CompatError::Invalid("hub contagem opcional")),
        }
    };
    let optional_time = |name: &str| -> Result<i64> {
        match room_info.get(name) {
            None | Some(Value::Null) => Ok(0),
            Some(value) => value
                .as_i64()
                .filter(|time| *time >= 0)
                .ok_or(CompatError::Invalid("hub tempo opcional")),
        }
    };
    let room_code = text_field("code")?;
    if !valid_room_code(&room_code) {
        return invalid("hub code");
    }
    // `hostId` do anúncio é o `localPlayer.id` do Lira, que dentro de
    // uma sala hospedada online é o peer id do PeerServer
    // (`createHostPeerId` = `lira-<ROOM>-s-<32 hex>-host`, ver
    // `PeerManager.ts:1476`). Só vale como destino de sinalização
    // nesse formato; qualquer outro valor (o id estável `u-…` de quem
    // ainda não hospedou) nunca está registrado no PeerServer e faria
    // o OFFER expirar.
    let host_peer_id = hub_announcement_peer_id(&text_field("hostId")?, &room_code);
    Ok(VerifiedRoomAnnouncement {
        kind: event_kind,
        host_peer_id,
        room_code,
        host_name: text_field("hostName")?,
        host_key_fp,
        player_count: count_field("playerCount")?,
        max_players: count_field("maxPlayers")?,
        name: text_field("name")?,
        description: optional_text("description", 512)?,
        host_color: optional_text("hostColor", 64)?,
        color: optional_text("color", 64)?,
        created_at: optional_time("createdAt")?,
        last_heartbeat: optional_time("lastHeartbeat")?,
        zones_count: optional_count("zonesCount")?,
        is_official: room_info
            .get("isOfficial")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        is_server_published: room_info
            .get("isServerPublished")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        announcement_id: match room_info.get("announcementId") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) if !text.is_empty() && text.chars().count() <= 512 => {
                Some(text.clone())
            }
            _ => return invalid("hub announcementId"),
        },
        timestamp,
    })
}

/// Anúncio sem assinatura do relay JSON `/rooms`: o servidor do
/// code.run remove `signature`/`hostAvatar`/`hostKeyFp`, sanitiza a
/// metadata e amarra a sala à conexão do host; o Lira aceita esses
/// anúncios quando não conhece um assinante para o código. Aqui só
/// validamos forma/limites/frescor — quem decide pin é o diretório.
/// Evento com assinatura presente é recusado (deve passar por
/// [`verify_hub_announcement`]).
pub fn parse_unsigned_hub_announcement(
    event: &Value,
    now_ms: i64,
) -> Result<VerifiedRoomAnnouncement> {
    let obj = event.as_object().ok_or(CompatError::Invalid("hub"))?;
    if obj.get("signature").is_some_and(|value| !value.is_null()) {
        return invalid("hub assinado");
    }
    let kind = obj
        .get("type")
        .and_then(Value::as_str)
        .filter(|t| matches!(*t, "ANNOUNCE_ROOM" | "HEARTBEAT" | "UNREGISTER_ROOM"))
        .ok_or(CompatError::Invalid("hub type"))?;
    let event_kind = match kind {
        "ANNOUNCE_ROOM" => HubEventKind::Announce,
        "HEARTBEAT" => HubEventKind::Heartbeat,
        _ => HubEventKind::Unregister,
    };
    let timestamp = obj
        .get("timestamp")
        .and_then(Value::as_i64)
        .ok_or(CompatError::Invalid("hub timestamp"))?;
    if (now_ms - timestamp).abs() > HUB_MAX_SKEW_MS {
        return Err(CompatError::Expired);
    }
    if event_kind == HubEventKind::Unregister {
        let room_code = obj
            .get("roomId")
            .and_then(Value::as_str)
            .filter(|code| valid_room_code(code))
            .ok_or(CompatError::Invalid("hub roomId"))?
            .to_string();
        return Ok(VerifiedRoomAnnouncement {
            kind: event_kind,
            room_code,
            host_peer_id: String::new(),
            host_name: String::new(),
            host_key_fp: None,
            player_count: 0,
            max_players: 0,
            name: String::new(),
            description: String::new(),
            host_color: String::new(),
            color: String::new(),
            created_at: 0,
            last_heartbeat: 0,
            zones_count: 0,
            is_official: false,
            is_server_published: false,
            announcement_id: None,
            timestamp,
        });
    }
    let room_info = obj
        .get("roomInfo")
        .and_then(Value::as_object)
        .ok_or(CompatError::Invalid("hub roomInfo"))?;
    hub_announcement_fields(room_info, event_kind, timestamp, None)
}

/// Limite de salas aceitas na resposta de `GET /published-rooms`.
pub const MAX_PUBLISHED_ROOMS: usize = 512;

/// Extrai e valida a lista de salas publicadas no servidor Lira
/// (`GET /published-rooms` → `{ "rooms": [ ... ] }`), espelhando
/// `PublishedRoomsService.listPublishedRooms` do Lira normal.
/// Entradas inválidas são ignoradas individualmente.
pub fn parse_published_rooms_response(value: &Value, now_ms: i64) -> Vec<VerifiedRoomAnnouncement> {
    let Some(items) = value.get("rooms").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut rooms = Vec::with_capacity(items.len().min(MAX_PUBLISHED_ROOMS));
    for item in items.iter().take(MAX_PUBLISHED_ROOMS) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(raw_code) = obj.get("code").and_then(Value::as_str) else {
            continue;
        };
        let room_code = raw_code.trim().to_ascii_uppercase();
        if !valid_room_code(&room_code) {
            continue;
        }
        let clean_text = |key: &str, max_chars: usize| -> Option<String> {
            obj.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty() && text.chars().count() <= max_chars)
                .map(str::to_string)
        };
        let count_or = |key: &str, fallback: u64| -> u64 {
            obj.get(key)
                .and_then(Value::as_u64)
                .filter(|count| *count <= 100_000)
                .unwrap_or(fallback)
        };
        let time_or = |key: &str, fallback: i64| -> i64 {
            obj.get(key)
                .and_then(Value::as_i64)
                .filter(|time| *time >= 0)
                .unwrap_or(fallback)
        };
        let player_count = count_or("playerCount", 0);
        let max_players = count_or("maxPlayers", 25);
        let raw_host_id = clean_text("hostId", MAX_ID_LEN).unwrap_or_default();
        let host_peer_id = if raw_host_id.is_empty() || player_count == 0 {
            String::new()
        } else {
            hub_announcement_peer_id(&raw_host_id, &room_code)
        };
        let host_key_fp = obj
            .get("hostKeyFp")
            .or_else(|| obj.get("ownerKeyFp"))
            .and_then(Value::as_str)
            .filter(|fp| valid_fingerprint(fp))
            .map(str::to_string);
        let color = clean_text("color", 64).unwrap_or_else(|| "#4c6ef5".to_string());
        let host_color = clean_text("hostColor", 64)
            .or_else(|| clean_text("ownerColor", 64))
            .unwrap_or_else(|| color.clone());
        let host_name = clean_text("hostName", 512)
            .or_else(|| clean_text("ownerName", 512))
            .unwrap_or_else(|| "Anfitrião".to_string());
        let name = clean_text("name", 512).unwrap_or_else(|| "Sala Publicada".to_string());
        let description = clean_text("description", 512).unwrap_or_default();
        let created_at = time_or("createdAt", now_ms);
        let last_heartbeat = time_or("lastHeartbeat", now_ms);
        rooms.push(VerifiedRoomAnnouncement {
            kind: HubEventKind::Announce,
            room_code,
            host_peer_id,
            host_name,
            host_key_fp,
            player_count,
            max_players,
            name,
            description,
            host_color,
            color,
            created_at,
            last_heartbeat,
            zones_count: count_or("zonesCount", 0),
            is_official: obj
                .get("isOfficial")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            is_server_published: true,
            announcement_id: None,
            timestamp: last_heartbeat,
        });
    }
    rooms
}

// ------------------------------------------------------- handshake e sessão

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakePayload {
    pub v: u64,
    pub to: String,
    pub from: String,
    pub phase: String,
    #[serde(rename = "sessionNonce")]
    pub session_nonce: String,
    #[serde(rename = "peerNonce", skip_serializing_if = "Option::is_none")]
    pub peer_nonce: Option<String>,
    #[serde(rename = "identityPub")]
    pub identity_pub: String,
    #[serde(rename = "ephemeralPub")]
    pub ephemeral_pub: String,
    #[serde(rename = "dtlsFingerprint", skip_serializing_if = "Option::is_none")]
    pub dtls_fingerprint: Option<String>,
    #[serde(
        rename = "remoteDtlsFingerprint",
        skip_serializing_if = "Option::is_none"
    )]
    pub remote_dtls_fingerprint: Option<String>,
    pub timestamp: i64,
    pub signature: String,
}

pub fn canonical_handshake_string(payload: &HandshakePayload) -> String {
    [
        "lira-e2ee-hs-v1".to_string(),
        payload.v.to_string(),
        payload.phase.clone(),
        payload.from.clone(),
        payload.to.clone(),
        payload.session_nonce.clone(),
        payload.peer_nonce.clone().unwrap_or_default(),
        payload.identity_pub.clone(),
        payload.ephemeral_pub.clone(),
        payload.dtls_fingerprint.clone().unwrap_or_default(),
        payload.remote_dtls_fingerprint.clone().unwrap_or_default(),
        payload.timestamp.to_string(),
    ]
    .join("|")
}

struct PendingHandshake {
    nonce: String,
    ephemeral_secret: SecretKey,
    ephemeral_pub_b64: String,
    established_remote_nonce: Option<String>,
    established_remote_ephemeral: Option<String>,
}

/// Sessão E2EE estabelecida com um peer (host ou participante via relay).
pub struct EstablishedSession {
    pub peer_id: String,
    pub remote_identity_pub: String,
    pub remote_fingerprint: String,
    pub root_key: [u8; 32],
    pub send_chain_key: [u8; 32],
    pub recv_chain_key: [u8; 32],
    pub dtls_bound: bool,
    pub sas_code: String,
}

/// Gerencia handshakes E2EE com vários peers (host + participantes),
/// espelhando o `E2EESessionManager` do Lira normal.
pub struct SessionManager {
    pending: BTreeMap<String, PendingHandshake>,
    sessions: BTreeMap<String, EstablishedSession>,
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionManager {
    pub fn new() -> Self {
        Self {
            pending: BTreeMap::new(),
            sessions: BTreeMap::new(),
        }
    }

    fn ensure_pending(&mut self, remote_peer_id: &str) -> Result<&mut PendingHandshake> {
        if !self.pending.contains_key(remote_peer_id) {
            if self.pending.len() >= 256 {
                return Err(CompatError::TooLarge);
            }
            let secret = loop {
                let scalar = random_bytes::<32>()?;
                if let Ok(secret) = SecretKey::from_slice(&scalar) {
                    break secret;
                }
            };
            let ephemeral_pub_b64 =
                b64url_encode(secret.public_key().to_encoded_point(false).as_bytes());
            self.pending.insert(
                remote_peer_id.to_string(),
                PendingHandshake {
                    nonce: b64url_encode(&random_bytes::<16>()?),
                    ephemeral_secret: secret,
                    ephemeral_pub_b64,
                    established_remote_nonce: None,
                    established_remote_ephemeral: None,
                },
            );
        }
        self.pending
            .get_mut(remote_peer_id)
            .ok_or(CompatError::Crypto)
    }

    fn build_signed(identity: &Identity, mut payload: HandshakePayload) -> HandshakePayload {
        payload.signature = identity.sign_b64(canonical_handshake_string(&payload).as_bytes());
        payload
    }

    pub fn start_handshake(
        &mut self,
        identity: &Identity,
        local_id: &str,
        remote_peer_id: &str,
        local_dtls: Option<&str>,
        remote_dtls: Option<&str>,
        now_ms: i64,
    ) -> Result<HandshakePayload> {
        let pending = self.ensure_pending(remote_peer_id)?;
        Ok(Self::build_signed(
            identity,
            HandshakePayload {
                v: 1,
                to: remote_peer_id.to_string(),
                from: local_id.to_string(),
                phase: "init".to_string(),
                session_nonce: pending.nonce.clone(),
                peer_nonce: None,
                identity_pub: identity.public_key_b64(),
                ephemeral_pub: pending.ephemeral_pub_b64.clone(),
                dtls_fingerprint: local_dtls.map(str::to_string),
                remote_dtls_fingerprint: remote_dtls.map(str::to_string),
                timestamp: now_ms,
                signature: String::new(),
            },
        ))
    }

    /// Verifica e processa um init/ack. Devolve a sessão e, para `init`, o
    /// `ack` assinado a responder. `expected_fingerprint` é o hostKeyFp do
    /// convite/Hub: divergência é MITM e aborta. `local_dtls`/`remote_dtls`
    /// são os fingerprints do nosso SDP e do SDP do peer (binding DTLS);
    /// para peers via relay do host, passe `None` (como o Lira normal).
    #[allow(clippy::too_many_arguments)]
    pub fn handle_handshake(
        &mut self,
        identity: &Identity,
        payload: &HandshakePayload,
        local_id: &str,
        local_dtls: Option<&str>,
        remote_dtls: Option<&str>,
        expected_fingerprint: Option<&str>,
        now_ms: i64,
    ) -> Result<(bool, Option<HandshakePayload>)> {
        if payload.v != 1
            || payload.to != local_id
            || !valid_id(&payload.from)
            || (payload.phase != "init" && payload.phase != "ack")
            || !(8..=128).contains(&payload.session_nonce.len())
            || payload
                .peer_nonce
                .as_deref()
                .is_some_and(|nonce| !(8..=128).contains(&nonce.len()))
            || payload
                .dtls_fingerprint
                .as_deref()
                .is_some_and(|fp| fp.len() > 512)
            || payload
                .remote_dtls_fingerprint
                .as_deref()
                .is_some_and(|fp| fp.len() > 512)
        {
            return invalid("handshake");
        }
        if (now_ms - payload.timestamp).abs() > HANDSHAKE_MAX_SKEW_MS {
            return Err(CompatError::Expired);
        }
        verify_signature_b64(
            &payload.identity_pub,
            &payload.signature,
            canonical_handshake_string(payload).as_bytes(),
        )?;
        let remote_fingerprint = fingerprint_of_public_key_b64(&payload.identity_pub)?;
        if let Some(expected) = expected_fingerprint {
            if !valid_fingerprint(expected) || remote_fingerprint != expected {
                return Err(CompatError::Signature);
            }
        }
        // Binding DTLS: o peer precisa assinar o fingerprint que vemos no
        // SDP dele, e enxergar o mesmo fingerprint nosso.
        if let Some(remote) = remote_dtls {
            if payload.dtls_fingerprint.as_deref() != Some(remote) {
                return Err(CompatError::Signature);
            }
        }
        if let (Some(local), Some(claimed)) = (local_dtls, &payload.remote_dtls_fingerprint) {
            if claimed != local {
                return Err(CompatError::Signature);
            }
        }
        let remote_peer_id = payload.from.clone();
        // Clona os dados do pending para não segurar borrow de `self`
        // enquanto a sessão é inserida.
        let (pending_nonce, pending_ephemeral_pub, pending_secret, same_remote) = {
            let pending = self.ensure_pending(&remote_peer_id)?;
            if payload.phase == "ack"
                && payload.peer_nonce.as_deref() != Some(pending.nonce.as_str())
            {
                return Err(CompatError::Replay);
            }
            let same_remote = pending.established_remote_nonce.as_deref()
                == Some(payload.session_nonce.as_str())
                && pending.established_remote_ephemeral.as_deref()
                    == Some(payload.ephemeral_pub.as_str());
            (
                pending.nonce.clone(),
                pending.ephemeral_pub_b64.clone(),
                pending.ephemeral_secret.clone(),
                same_remote,
            )
        };
        let already = same_remote && self.sessions.contains_key(&remote_peer_id);
        if !already {
            let ephemeral_raw = b64url_decode(&payload.ephemeral_pub, 65)?;
            let remote_ephemeral = PublicKey::from_sec1_bytes(&ephemeral_raw)
                .map_err(|_| CompatError::Invalid("ephemeralPub"))?;
            let dtls_bound = local_dtls.is_some()
                && remote_dtls.is_some()
                && payload.dtls_fingerprint.as_deref() == remote_dtls;
            let dtls_part = if dtls_bound {
                let mut pair = [
                    local_dtls.unwrap_or_default(),
                    remote_dtls.unwrap_or_default(),
                ];
                pair.sort();
                pair.join("|")
            } else {
                "no-dtls".to_string()
            };
            let local_fp = identity.fingerprint();
            let local_is_low = local_fp < remote_fingerprint
                || (local_fp == remote_fingerprint && pending_nonce <= payload.session_nonce);
            let (low_fp, high_fp, low_eph, high_eph, low_nonce, high_nonce) = if local_is_low {
                (
                    local_fp.as_str(),
                    remote_fingerprint.as_str(),
                    pending_ephemeral_pub.as_str(),
                    payload.ephemeral_pub.as_str(),
                    pending_nonce.as_str(),
                    payload.session_nonce.as_str(),
                )
            } else {
                (
                    remote_fingerprint.as_str(),
                    local_fp.as_str(),
                    payload.ephemeral_pub.as_str(),
                    pending_ephemeral_pub.as_str(),
                    payload.session_nonce.as_str(),
                    pending_nonce.as_str(),
                )
            };
            let transcript = Sha256::digest(
                [
                    "lira-e2ee-v1",
                    low_fp,
                    high_fp,
                    low_eph,
                    high_eph,
                    low_nonce,
                    high_nonce,
                    dtls_part.as_str(),
                ]
                .join("|")
                .as_bytes(),
            );
            let shared = p256::ecdh::diffie_hellman(
                pending_secret.to_nonzero_scalar(),
                remote_ephemeral.as_affine(),
            );
            let root_key = hkdf32(shared.raw_secret_bytes(), &transcript, "lira-e2ee-v1-root")?;
            let low_to_high = hkdf32(&root_key, &transcript, "lira-e2ee-v1-l2h")?;
            let high_to_low = hkdf32(&root_key, &transcript, "lira-e2ee-v1-h2l")?;
            let (send_chain_key, recv_chain_key) = if local_is_low {
                (low_to_high, high_to_low)
            } else {
                (high_to_low, low_to_high)
            };
            let sas = derive_sas_code(&root_key, &transcript)?;
            if let Some(pending) = self.pending.get_mut(&remote_peer_id) {
                pending.established_remote_nonce = Some(payload.session_nonce.clone());
                pending.established_remote_ephemeral = Some(payload.ephemeral_pub.clone());
            }
            self.sessions.insert(
                remote_peer_id.clone(),
                EstablishedSession {
                    peer_id: remote_peer_id.clone(),
                    remote_identity_pub: payload.identity_pub.clone(),
                    remote_fingerprint,
                    root_key,
                    send_chain_key,
                    recv_chain_key,
                    dtls_bound,
                    sas_code: sas,
                },
            );
        }
        let reply = if payload.phase == "init" {
            let pending = self.ensure_pending(&remote_peer_id)?;
            Some(Self::build_signed(
                identity,
                HandshakePayload {
                    v: 1,
                    to: remote_peer_id.clone(),
                    from: local_id.to_string(),
                    phase: "ack".to_string(),
                    session_nonce: pending.nonce.clone(),
                    peer_nonce: Some(payload.session_nonce.clone()),
                    identity_pub: identity.public_key_b64(),
                    ephemeral_pub: pending.ephemeral_pub_b64.clone(),
                    dtls_fingerprint: local_dtls.map(str::to_string),
                    remote_dtls_fingerprint: remote_dtls.map(str::to_string),
                    timestamp: now_ms,
                    signature: String::new(),
                },
            ))
        } else {
            None
        };
        Ok((!already, reply))
    }

    pub fn session(&self, peer_id: &str) -> Option<&EstablishedSession> {
        self.sessions.get(peer_id)
    }

    pub fn remove_peer(&mut self, peer_id: &str) {
        self.pending.remove(peer_id);
        self.sessions.remove(peer_id);
    }
}

fn hkdf32(ikm: &[u8], salt: &[u8], info: &str) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    Hkdf::<Sha256>::new(Some(salt), ikm)
        .expand(info.as_bytes(), &mut out)
        .map_err(|_| CompatError::Crypto)?;
    Ok(out)
}

fn derive_sas_code(root_key: &[u8; 32], transcript: &[u8]) -> Result<String> {
    let mut bytes = [0u8; 12];
    Hkdf::<Sha256>::new(Some(transcript), root_key)
        .expand(b"lira-e2ee-v1-sas", &mut bytes)
        .map_err(|_| CompatError::Crypto)?;
    let groups: Vec<String> = (0..6)
        .map(|i| {
            let value = ((u32::from(bytes[i * 2]) << 8) | u32::from(bytes[i * 2 + 1])) % 100_000;
            format!("{value:05}")
        })
        .collect();
    Ok(groups.join(" "))
}

fn chain_step(chain_key: &[u8; 32], info: &str) -> Result<([u8; 32], [u8; 32])> {
    let mut material = [0u8; 64];
    Hkdf::<Sha256>::new(Some(&[]), chain_key)
        .expand(info.as_bytes(), &mut material)
        .map_err(|_| CompatError::Crypto)?;
    let mut next = [0u8; 32];
    let mut message = [0u8; 32];
    next.copy_from_slice(&material[..32]);
    message.copy_from_slice(&material[32..]);
    Ok((next, message))
}

fn aes_gcm_encrypt(key: &[u8; 32], plaintext: &[u8], aad: &[u8]) -> Result<(String, String)> {
    aes_gcm_encrypt_with_limit(key, plaintext, aad, MAX_PEER_MESSAGE_BYTES)
}

fn aes_gcm_encrypt_with_limit(
    key: &[u8; 32],
    plaintext: &[u8],
    aad: &[u8],
    max_bytes: usize,
) -> Result<(String, String)> {
    if plaintext.len() > max_bytes {
        return Err(CompatError::TooLarge);
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| CompatError::Crypto)?;
    let iv = random_bytes::<12>()?;
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&iv),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| CompatError::Crypto)?;
    Ok((b64url_encode(&iv), b64url_encode(&ciphertext)))
}

fn aes_gcm_decrypt(
    key: &[u8; 32],
    iv_b64: &str,
    ciphertext_b64: &str,
    aad: &[u8],
) -> Result<Vec<u8>> {
    aes_gcm_decrypt_with_limit(key, iv_b64, ciphertext_b64, aad, MAX_PEER_MESSAGE_BYTES)
}

fn aes_gcm_decrypt_with_limit(
    key: &[u8; 32],
    iv_b64: &str,
    ciphertext_b64: &str,
    aad: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>> {
    let iv = b64url_decode(iv_b64, 12)?;
    if iv.len() != 12 {
        return invalid("iv");
    }
    let ciphertext = b64url_decode(ciphertext_b64, max_bytes.saturating_add(16))?;
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| CompatError::Crypto)?;
    cipher
        .decrypt(
            Nonce::from_slice(&iv),
            Payload {
                msg: &ciphertext,
                aad,
            },
        )
        .map_err(|_| CompatError::Crypto)
}

// ------------------------------------------------------------------ ratchet

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectEnvelope {
    pub version: u64,
    #[serde(rename = "senderId")]
    pub sender_id: String,
    #[serde(rename = "recipientId")]
    pub recipient_id: String,
    pub seq: u64,
    pub iv: String,
    pub ciphertext: String,
}

struct RatchetState {
    send_chain: [u8; 32],
    send_seq: u64,
    recv_chain: [u8; 32],
    recv_seq: u64,
    skipped: BTreeMap<u64, [u8; 32]>,
    seen: BTreeSet<u64>,
}

/// Ratchet simétrico pairwise (DM e distribuição de Sender Keys),
/// espelhando `PairwiseRatchetManager`: skip até 256, anti-replay e
/// commit de estado só após AEAD + parse JSON validarem.
#[derive(Default)]
pub struct PairwiseRatchets {
    states: BTreeMap<String, RatchetState>,
}

impl PairwiseRatchets {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn init_session(&mut self, peer_id: &str, send_chain: [u8; 32], recv_chain: [u8; 32]) {
        self.states.insert(
            peer_id.to_string(),
            RatchetState {
                send_chain,
                send_seq: 0,
                recv_chain,
                recv_seq: 0,
                skipped: BTreeMap::new(),
                seen: BTreeSet::new(),
            },
        );
    }

    pub fn has_session(&self, peer_id: &str) -> bool {
        self.states.contains_key(peer_id)
    }

    pub fn remove_session(&mut self, peer_id: &str) {
        self.states.remove(peer_id);
    }

    pub fn encrypt_json(
        &mut self,
        peer_id: &str,
        sender_id: &str,
        recipient_id: &str,
        payload: &Value,
    ) -> Result<DirectEnvelope> {
        let state = self
            .states
            .get_mut(peer_id)
            .ok_or(CompatError::Invalid("sem sessão ratchet"))?;
        let seq = state.send_seq;
        let (next, message_key) = chain_step(&state.send_chain, "lira-e2ee-v1-dm-chain")?;
        let aad = format!("lira-e2ee-v1-dm|{sender_id}|{recipient_id}|{seq}");
        let plaintext = serde_json::to_vec(payload).map_err(|_| CompatError::Invalid("json"))?;
        let (iv, ciphertext) = aes_gcm_encrypt(&message_key, &plaintext, aad.as_bytes())?;
        state.send_chain = next;
        state.send_seq = seq + 1;
        Ok(DirectEnvelope {
            version: 1,
            sender_id: sender_id.to_string(),
            recipient_id: recipient_id.to_string(),
            seq,
            iv,
            ciphertext,
        })
    }

    pub fn decrypt_json(&mut self, peer_id: &str, envelope: &DirectEnvelope) -> Result<Value> {
        if envelope.version != 1
            || !valid_id(&envelope.sender_id)
            || !valid_id(&envelope.recipient_id)
        {
            return invalid("envelope direto");
        }
        let state = self
            .states
            .get_mut(peer_id)
            .ok_or(CompatError::Invalid("sem sessão ratchet"))?;
        if state.seen.contains(&envelope.seq) {
            return Err(CompatError::Replay);
        }
        let aad = format!(
            "lira-e2ee-v1-dm|{}|{}|{}",
            envelope.sender_id, envelope.recipient_id, envelope.seq
        );
        if let Some(key) = state.skipped.get(&envelope.seq).copied() {
            let plain = aes_gcm_decrypt(&key, &envelope.iv, &envelope.ciphertext, aad.as_bytes())?;
            let parsed: Value =
                serde_json::from_slice(&plain).map_err(|_| CompatError::Invalid("json"))?;
            state.skipped.remove(&envelope.seq);
            track_seen(&mut state.seen, envelope.seq);
            return Ok(parsed);
        }
        if envelope.seq < state.recv_seq {
            return Err(CompatError::Replay);
        }
        let skip = envelope.seq - state.recv_seq;
        if skip > MAX_SKIPPED_KEYS {
            return Err(CompatError::TooLarge);
        }
        let mut candidate = state.recv_chain;
        let mut pending_skipped = Vec::new();
        for cursor in state.recv_seq..envelope.seq {
            let (next, message_key) = chain_step(&candidate, "lira-e2ee-v1-dm-chain")?;
            pending_skipped.push((cursor, message_key));
            candidate = next;
        }
        let (next, message_key) = chain_step(&candidate, "lira-e2ee-v1-dm-chain")?;
        let plain = aes_gcm_decrypt(
            &message_key,
            &envelope.iv,
            &envelope.ciphertext,
            aad.as_bytes(),
        )?;
        let parsed: Value =
            serde_json::from_slice(&plain).map_err(|_| CompatError::Invalid("json"))?;
        state.recv_chain = next;
        state.recv_seq = envelope.seq + 1;
        for (seq, key) in pending_skipped {
            state.skipped.insert(seq, key);
            while state.skipped.len() > MAX_SKIPPED_KEYS as usize {
                if let Some(oldest) = state.skipped.keys().next().copied() {
                    state.skipped.remove(&oldest);
                }
            }
        }
        track_seen(&mut state.seen, envelope.seq);
        Ok(parsed)
    }
}

fn track_seen(seen: &mut BTreeSet<u64>, seq: u64) {
    seen.insert(seq);
    while seen.len() > MAX_SEEN_SEQS {
        if let Some(oldest) = seen.iter().next().copied() {
            seen.remove(&oldest);
        }
    }
}

// -------------------------------------------------------------- Sender Keys

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SenderKeyDistribution {
    pub version: u64,
    #[serde(rename = "senderId")]
    pub sender_id: String,
    pub scope: String,
    pub epoch: u64,
    pub seq: u64,
    #[serde(rename = "chainKeyB64")]
    pub chain_key_b64: String,
    #[serde(rename = "senderPubB64")]
    pub sender_pub_b64: String,
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupEnvelope {
    pub version: u64,
    #[serde(rename = "senderId")]
    pub sender_id: String,
    pub scope: String,
    pub epoch: u64,
    pub seq: u64,
    pub iv: String,
    pub ciphertext: String,
    pub signature: String,
    #[serde(rename = "attachmentDigest", skip_serializing_if = "Option::is_none")]
    pub attachment_digest: Option<String>,
}

struct OutboundSenderKey {
    epoch: u64,
    chain_key: [u8; 32],
    seq: u64,
    distributed_to: BTreeSet<String>,
}

struct InboundSenderKey {
    epoch: u64,
    chain_key: [u8; 32],
    recv_seq: u64,
    sender_pub_b64: String,
    skipped: BTreeMap<u64, [u8; 32]>,
    seen: BTreeSet<u64>,
}

/// Sender Keys por escopo (`room` nesta rodada; `zone:<id>` é aceito na
/// recepção apenas se a UI pedir — o transporte convidado só usa `room`).
/// Epoch só cresce: distribuição com epoch <= atual é downgrade e cai.
#[derive(Default)]
pub struct SenderKeys {
    outbound: BTreeMap<String, OutboundSenderKey>,
    inbound: BTreeMap<(String, String), InboundSenderKey>,
}

impl SenderKeys {
    pub fn new() -> Self {
        Self::default()
    }

    fn outbound_mut(&mut self, scope: &str) -> Result<&mut OutboundSenderKey> {
        if !self.outbound.contains_key(scope) {
            self.outbound.insert(
                scope.to_string(),
                OutboundSenderKey {
                    epoch: 1,
                    chain_key: random_bytes::<32>()?,
                    seq: 0,
                    distributed_to: BTreeSet::new(),
                },
            );
        }
        self.outbound.get_mut(scope).ok_or(CompatError::Crypto)
    }

    pub fn rotate_scope(&mut self, scope: &str) -> Result<u64> {
        let epoch = self.outbound.get(scope).map_or(1, |state| state.epoch + 1);
        self.outbound.insert(
            scope.to_string(),
            OutboundSenderKey {
                epoch,
                chain_key: random_bytes::<32>()?,
                seq: 0,
                distributed_to: BTreeSet::new(),
            },
        );
        Ok(epoch)
    }

    pub fn needs_distribution(&self, scope: &str, peer_id: &str) -> bool {
        self.outbound
            .get(scope)
            .is_none_or(|state| !state.distributed_to.contains(peer_id))
    }

    pub fn mark_distributed(&mut self, scope: &str, peer_id: &str) {
        if let Some(state) = self.outbound.get_mut(scope) {
            state.distributed_to.insert(peer_id.to_string());
        }
    }

    pub fn unmark_peer(&mut self, peer_id: &str) {
        for state in self.outbound.values_mut() {
            state.distributed_to.remove(peer_id);
        }
    }

    pub fn export_distribution(
        &mut self,
        scope: &str,
        sender_id: &str,
        identity: &Identity,
    ) -> Result<SenderKeyDistribution> {
        let state = self.outbound_mut(scope)?;
        let chain_key_b64 = b64url_encode(&state.chain_key);
        let sign_bytes = format!(
            "lira-e2ee-v1-sk-dist|{sender_id}|{scope}|{}|{}|{chain_key_b64}",
            state.epoch, state.seq
        );
        Ok(SenderKeyDistribution {
            version: 1,
            sender_id: sender_id.to_string(),
            scope: scope.to_string(),
            epoch: state.epoch,
            seq: state.seq,
            chain_key_b64,
            sender_pub_b64: identity.public_key_b64(),
            signature: identity.sign_b64(sign_bytes.as_bytes()),
        })
    }

    /// Aceita distribuição apenas com a chave pública pinada da sessão
    /// pairwise com o remetente (nunca confia no `senderPubB64` solto).
    pub fn accept_distribution(
        &mut self,
        distribution: &SenderKeyDistribution,
        pinned_sender_pub_b64: &str,
    ) -> Result<()> {
        if distribution.version != 1
            || !valid_id(&distribution.sender_id)
            || !valid_id(&distribution.scope)
            || distribution.epoch == 0
            || distribution.sender_pub_b64 != pinned_sender_pub_b64
        {
            return invalid("distribuição sender key");
        }
        let sign_bytes = format!(
            "lira-e2ee-v1-sk-dist|{}|{}|{}|{}|{}",
            distribution.sender_id,
            distribution.scope,
            distribution.epoch,
            distribution.seq,
            distribution.chain_key_b64
        );
        verify_signature_b64(
            pinned_sender_pub_b64,
            &distribution.signature,
            sign_bytes.as_bytes(),
        )?;
        let chain_key = b64url_decode(&distribution.chain_key_b64, 32)?;
        if chain_key.len() != 32 {
            return invalid("chain key sender key");
        }
        let key = (distribution.sender_id.clone(), distribution.scope.clone());
        if let Some(existing) = self.inbound.get(&key) {
            if distribution.epoch <= existing.epoch {
                return Err(CompatError::Downgrade);
            }
        }
        let mut chain = [0u8; 32];
        chain.copy_from_slice(&chain_key);
        self.inbound.insert(
            key,
            InboundSenderKey {
                epoch: distribution.epoch,
                chain_key: chain,
                recv_seq: distribution.seq,
                sender_pub_b64: pinned_sender_pub_b64.to_string(),
                skipped: BTreeMap::new(),
                seen: BTreeSet::new(),
            },
        );
        Ok(())
    }

    pub fn has_inbound(&self, sender_id: &str, scope: &str) -> bool {
        self.inbound
            .contains_key(&(sender_id.to_string(), scope.to_string()))
    }

    pub fn encrypt_group_json(
        &mut self,
        scope: &str,
        sender_id: &str,
        identity: &Identity,
        payload: &Value,
    ) -> Result<GroupEnvelope> {
        self.encrypt_group_json_with_digest(scope, sender_id, identity, payload, None)
    }

    pub fn encrypt_group_json_with_digest(
        &mut self,
        scope: &str,
        sender_id: &str,
        identity: &Identity,
        payload: &Value,
        attachment_digest: Option<&str>,
    ) -> Result<GroupEnvelope> {
        let state = self.outbound_mut(scope)?;
        let (epoch, seq) = (state.epoch, state.seq);
        let (next, message_key) = chain_step(
            &state.chain_key,
            &format!("lira-e2ee-v1-sk|{scope}|{epoch}"),
        )?;
        let digest = attachment_digest.unwrap_or_default();
        let aad = format!("lira-e2ee-v1-group-aad|{sender_id}|{scope}|{epoch}|{seq}|{digest}");
        let plaintext = serde_json::to_vec(payload).map_err(|_| CompatError::Invalid("json"))?;
        let (iv, ciphertext) = aes_gcm_encrypt_with_limit(
            &message_key,
            &plaintext,
            aad.as_bytes(),
            MAX_GROUP_ENVELOPE_BYTES,
        )?;
        let sign_bytes = format!(
            "lira-e2ee-v1-group-msg|{sender_id}|{scope}|{epoch}|{seq}|{iv}|{ciphertext}|{digest}"
        );
        let signature = identity.sign_b64(sign_bytes.as_bytes());
        state.chain_key = next;
        state.seq = seq + 1;
        Ok(GroupEnvelope {
            version: 1,
            sender_id: sender_id.to_string(),
            scope: scope.to_string(),
            epoch,
            seq,
            iv,
            ciphertext,
            signature,
            attachment_digest: attachment_digest.map(str::to_string),
        })
    }

    pub fn decrypt_group_json(
        &mut self,
        envelope: &GroupEnvelope,
        pinned_sender_pub_b64: &str,
    ) -> Result<Value> {
        if envelope.version != 1
            || !valid_id(&envelope.sender_id)
            || !valid_id(&envelope.scope)
            || envelope.epoch == 0
            || envelope
                .attachment_digest
                .as_deref()
                .is_some_and(|digest| digest.len() > 256)
        {
            return invalid("envelope de grupo");
        }
        let key = (envelope.sender_id.clone(), envelope.scope.clone());
        let state = self
            .inbound
            .get_mut(&key)
            .ok_or(CompatError::Invalid("sem sender key"))?;
        if envelope.epoch != state.epoch {
            return Err(CompatError::Downgrade);
        }
        if state.sender_pub_b64 != pinned_sender_pub_b64 {
            return Err(CompatError::Signature);
        }
        let sign_bytes = format!(
            "lira-e2ee-v1-group-msg|{}|{}|{}|{}|{}|{}|{}",
            envelope.sender_id,
            envelope.scope,
            envelope.epoch,
            envelope.seq,
            envelope.iv,
            envelope.ciphertext,
            envelope.attachment_digest.as_deref().unwrap_or_default()
        );
        verify_signature_b64(
            pinned_sender_pub_b64,
            &envelope.signature,
            sign_bytes.as_bytes(),
        )?;
        if state.seen.contains(&envelope.seq) {
            return Err(CompatError::Replay);
        }
        let aad = format!(
            "lira-e2ee-v1-group-aad|{}|{}|{}|{}|{}",
            envelope.sender_id,
            envelope.scope,
            envelope.epoch,
            envelope.seq,
            envelope.attachment_digest.as_deref().unwrap_or_default()
        );
        if let Some(message_key) = state.skipped.get(&envelope.seq).copied() {
            let plain = aes_gcm_decrypt_with_limit(
                &message_key,
                &envelope.iv,
                &envelope.ciphertext,
                aad.as_bytes(),
                MAX_GROUP_ENVELOPE_BYTES,
            )?;
            let parsed: Value =
                serde_json::from_slice(&plain).map_err(|_| CompatError::Invalid("json"))?;
            state.skipped.remove(&envelope.seq);
            track_seen(&mut state.seen, envelope.seq);
            return Ok(parsed);
        }
        if envelope.seq < state.recv_seq {
            return Err(CompatError::Replay);
        }
        let skip = envelope.seq - state.recv_seq;
        if skip > MAX_SKIPPED_KEYS {
            return Err(CompatError::TooLarge);
        }
        let info = format!("lira-e2ee-v1-sk|{}|{}", envelope.scope, envelope.epoch);
        let mut candidate = state.chain_key;
        let mut pending_skipped = Vec::new();
        for cursor in state.recv_seq..envelope.seq {
            let (next, message_key) = chain_step(&candidate, &info)?;
            pending_skipped.push((cursor, message_key));
            candidate = next;
        }
        let (next, message_key) = chain_step(&candidate, &info)?;
        let plain = aes_gcm_decrypt_with_limit(
            &message_key,
            &envelope.iv,
            &envelope.ciphertext,
            aad.as_bytes(),
            MAX_GROUP_ENVELOPE_BYTES,
        )?;
        let parsed: Value =
            serde_json::from_slice(&plain).map_err(|_| CompatError::Invalid("json"))?;
        state.chain_key = next;
        state.recv_seq = envelope.seq + 1;
        for (seq, message_key) in pending_skipped {
            state.skipped.insert(seq, message_key);
            while state.skipped.len() > MAX_SKIPPED_KEYS as usize {
                if let Some(oldest) = state.skipped.keys().next().copied() {
                    state.skipped.remove(&oldest);
                }
            }
        }
        track_seen(&mut state.seen, envelope.seq);
        Ok(parsed)
    }

    pub fn clear_remote_peer(&mut self, sender_id: &str) {
        self.inbound.retain(|(sender, _), _| sender != sender_id);
    }

    pub fn clear_remote_peer_scope(&mut self, sender_id: &str, scope: &str) {
        self.inbound
            .remove(&(sender_id.to_string(), scope.to_string()));
    }

    pub fn clear_scope_inbound(&mut self, scope: &str) {
        self.inbound.retain(|(_, s), _| s != scope);
    }
}

// ------------------------------------------------------------- room-control

/// Tipos protegidos por room-control no Lira normal.
pub const ROOM_CONTROL_TYPES: [&str; 8] = [
    "ROOM_LOCK_TOGGLE",
    "ROOM_KNOCK_REQUEST",
    "ROOM_KNOCK_RESPONSE",
    "ADMIN_MUTE_PARTICIPANT",
    "ADMIN_DEAFEN_PARTICIPANT",
    "MAP_SYNC",
    "MAP_EDIT",
    "HOST_TRANSFER",
];

pub fn is_room_control_type(kind: &str) -> bool {
    ROOM_CONTROL_TYPES.contains(&kind)
}

fn room_control_signing_bytes(
    room_code: &str,
    connection_id: &str,
    signer: &str,
    recipient: &str,
    root_key: &[u8; 32],
    sequence: u64,
    message: &Value,
) -> Result<Vec<u8>> {
    let kind = message
        .get("type")
        .and_then(Value::as_str)
        .ok_or(CompatError::Invalid("room-control type"))?;
    let sender_id = message
        .get("senderId")
        .and_then(Value::as_str)
        .ok_or(CompatError::Invalid("room-control senderId"))?;
    let timestamp = message
        .get("timestamp")
        .cloned()
        .ok_or(CompatError::Invalid("room-control timestamp"))?;
    let payload = message
        .get("payload")
        .cloned()
        .ok_or(CompatError::Invalid("room-control payload"))?;
    let array = Value::Array(vec![
        Value::String("lira-room-control-v1".to_string()),
        Value::String(room_code.to_string()),
        Value::String(connection_id.to_string()),
        Value::String(signer.to_string()),
        Value::String(recipient.to_string()),
        Value::String(b64url_encode(root_key)),
        Value::Number(sequence.into()),
        Value::String(kind.to_string()),
        Value::String(sender_id.to_string()),
        timestamp,
        payload,
    ]);
    Ok(canonical_json(&array)?.into_bytes())
}

/// Canal room-control de uma conexão direta (host): assina com sequência
/// crescente e verifica com anti-replay, igual ao Lira normal. A prova vai
/// em `roomControlProof: {sequence, signature}` na própria mensagem.
pub struct RoomControlChannel {
    connection_id: String,
    sent: u64,
    received: u64,
}

impl RoomControlChannel {
    pub fn new(connection_id: &str) -> Self {
        Self {
            connection_id: connection_id.to_string(),
            sent: 0,
            received: 0,
        }
    }

    pub fn sign(
        &mut self,
        room_code: &str,
        signer: &str,
        recipient: &str,
        root_key: &[u8; 32],
        identity: &Identity,
        message: &Value,
    ) -> Result<Value> {
        let sequence = self.sent + 1;
        let bytes = room_control_signing_bytes(
            room_code,
            &self.connection_id,
            signer,
            recipient,
            root_key,
            sequence,
            message,
        )?;
        let mut signed = message.clone();
        let obj = signed
            .as_object_mut()
            .ok_or(CompatError::Invalid("room-control mensagem"))?;
        obj.insert(
            "roomControlProof".to_string(),
            serde_json::json!({
                "sequence": sequence,
                "signature": identity.sign_b64(&bytes),
            }),
        );
        self.sent = sequence;
        Ok(signed)
    }

    pub fn verify(
        &mut self,
        room_code: &str,
        signer: &str,
        recipient: &str,
        root_key: &[u8; 32],
        remote_identity_pub: &str,
        message: &Value,
    ) -> Result<()> {
        let proof = message
            .get("roomControlProof")
            .and_then(Value::as_object)
            .ok_or(CompatError::Invalid("room-control sem prova"))?;
        let sequence = proof
            .get("sequence")
            .and_then(Value::as_u64)
            .filter(|seq| *seq > 0)
            .ok_or(CompatError::Invalid("room-control sequence"))?;
        let signature = proof
            .get("signature")
            .and_then(Value::as_str)
            .ok_or(CompatError::Invalid("room-control signature"))?;
        if sequence <= self.received {
            return Err(CompatError::Replay);
        }
        let bytes = room_control_signing_bytes(
            room_code,
            &self.connection_id,
            signer,
            recipient,
            root_key,
            sequence,
            message,
        )?;
        verify_signature_b64(remote_identity_pub, signature, &bytes)?;
        self.received = sequence;
        Ok(())
    }
}

// ------------------------------------------------- mensagens da sala (guest)

/// `PLAYER_JOIN` mínimo sem mapa: declara versão/E2EE/identidade e nada de
/// autoridade (sem role/permissions/isOwner/isHost/assets).
pub fn build_player_join(
    peer_id: &str,
    game_id: &str,
    name: &str,
    identity: &Identity,
    now_ms: i64,
) -> Result<Value> {
    build_player_join_at(peer_id, game_id, name, identity, now_ms, 18.0, 11.0)
}

/// `PLAYER_JOIN` numa posição do corredor (ex.: junto ao host, cujo
/// roster chega na introdução antes do join). Entra mutado; quem tem
/// microfone real usa [`build_player_join_at_muted`].
pub fn build_player_join_at(
    peer_id: &str,
    game_id: &str,
    name: &str,
    identity: &Identity,
    now_ms: i64,
    x: f64,
    y: f64,
) -> Result<Value> {
    build_player_join_at_muted(peer_id, game_id, name, identity, now_ms, x, y, true)
}

/// Igual a [`build_player_join_at`], mas declarando o `isMuted` real
/// (microfone ligado antes de entrar já aparece desmutado).
#[allow(clippy::too_many_arguments)]
pub fn build_player_join_at_muted(
    peer_id: &str,
    game_id: &str,
    name: &str,
    identity: &Identity,
    now_ms: i64,
    x: f64,
    y: f64,
    muted: bool,
) -> Result<Value> {
    if !valid_id(peer_id) || !valid_id(game_id) {
        return invalid("player id");
    }
    let name: String = name.trim().chars().take(MAX_NAME_CHARS).collect();
    if name.is_empty() {
        return invalid("player name");
    }
    Ok(serde_json::json!({
        "type": "PLAYER_JOIN",
        "senderId": peer_id,
        "timestamp": now_ms,
        "payload": { "player": {
            "id": peer_id,
            "gameId": game_id,
            "name": name,
            "x": x, "y": y, "currentZoneId": null, "currentHouseId": null,
            "direction": "down",
            "isMoving": false,
            "status": "available",
            "isCameraOff": true,
            "isMuted": muted,
            "liveOptIn": true,
            "appVersion": LIRA_APP_VERSION,
            "minCompatibleVersion": LIRA_MIN_COMPATIBLE_VERSION,
            "identityKey": identity.public_key_b64(),
            "e2eeVersion": LIRA_E2EE_VERSION,
        }},
    }))
}

/// Mensagem de chat de grupo no formato interno do envelope cifrado
/// (`{message: {...}}`), validada nos limites do cliente leve.
pub fn build_group_chat_payload(
    peer_id: &str,
    sender_name: &str,
    channel_id: &str,
    content: &str,
    now_ms: i64,
) -> Result<Value> {
    build_group_chat_payload_with_options(
        peer_id,
        sender_name,
        channel_id,
        None,
        content,
        now_ms,
        None,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_group_chat_payload_with_options(
    peer_id: &str,
    sender_name: &str,
    channel_id: &str,
    zone_id: Option<&str>,
    content: &str,
    now_ms: i64,
    message_id: Option<&str>,
    encrypted_attachment: Option<&EncryptedAttachmentDescriptor>,
    file_offer: Option<&ChatFileOffer>,
) -> Result<Value> {
    let wire_channel = if zone_id.is_some() {
        "current-zone"
    } else {
        channel_id
    };
    if !valid_id(peer_id) || !valid_id(wire_channel) {
        return invalid("chat id");
    }
    if let Some(zid) = zone_id
        && !valid_id(zid)
    {
        return invalid("zone id");
    }
    let content = content.trim();
    let has_media = encrypted_attachment.is_some() || file_offer.is_some();
    if (!has_media && content.is_empty()) || content.chars().count() > MAX_CHAT_CONTENT_CHARS {
        return invalid("chat conteúdo");
    }
    let id = match message_id {
        Some(custom) if valid_id(custom) => custom.to_string(),
        Some(_) => return invalid("message id"),
        None => random_uuid_v4()?,
    };
    let name: String = sender_name.trim().chars().take(MAX_NAME_CHARS).collect();
    let mut msg = Map::new();
    msg.insert("id".to_string(), Value::String(id));
    msg.insert("senderId".to_string(), Value::String(peer_id.to_string()));
    msg.insert("senderName".to_string(), Value::String(name));
    msg.insert(
        "channelId".to_string(),
        Value::String(wire_channel.to_string()),
    );
    msg.insert("content".to_string(), Value::String(content.to_string()));
    msg.insert("timestamp".to_string(), Value::Number(now_ms.into()));
    if let Some(zid) = zone_id {
        msg.insert("zoneId".to_string(), Value::String(zid.to_string()));
    }
    if let Some(att) = encrypted_attachment {
        msg.insert(
            "encryptedAttachment".to_string(),
            serde_json::to_value(att).map_err(|_| CompatError::Invalid("anexo"))?,
        );
    }
    if let Some(offer) = file_offer {
        msg.insert(
            "fileOffer".to_string(),
            serde_json::to_value(offer).map_err(|_| CompatError::Invalid("fileOffer"))?,
        );
    }
    let mut root = Map::new();
    root.insert("message".to_string(), Value::Object(msg));
    Ok(Value::Object(root))
}

/// Valida uma mensagem de chat recebida (já descriptografada) antes de
/// entregar para a UI: autor, canal, tamanho e timestamp sãos.
pub fn validate_chat_message(message: &Value) -> Result<()> {
    let obj = message.as_object().ok_or(CompatError::Invalid("chat"))?;
    let text = |field: &str, max: usize| -> Result<&str> {
        obj.get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.chars().count() <= max)
            .ok_or(CompatError::Invalid("chat campo"))
    };
    text("id", MAX_ID_LEN)?;
    text("senderId", MAX_ID_LEN)?;
    text("senderName", 256)?;
    text("channelId", MAX_ID_LEN)?;
    let has_media = obj.get("attachment").is_some_and(Value::is_object)
        || obj.get("encryptedAttachment").is_some_and(Value::is_object)
        || obj.get("fileOffer").is_some_and(Value::is_object);
    match obj.get("content").and_then(Value::as_str) {
        Some(content)
            if (has_media || !content.is_empty())
                && content.chars().count() <= MAX_CHAT_CONTENT_CHARS * 2 => {}
        _ => return invalid("chat campo"),
    }
    match obj.get("timestamp").and_then(Value::as_i64) {
        Some(ts) if ts >= 0 => Ok(()),
        _ => invalid("chat timestamp"),
    }
}

pub fn network_message(kind: &str, sender_id: &str, payload: Value, now_ms: i64) -> Value {
    serde_json::json!({
        "type": kind,
        "senderId": sender_id,
        "timestamp": now_ms,
        "payload": payload,
    })
}

// --------------------------------------------------------------------- TURN

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IceServer {
    pub urls: Vec<String>,
    pub username: Option<String>,
    pub credential: Option<String>,
}

pub fn default_stun_servers() -> Vec<IceServer> {
    vec![
        IceServer {
            urls: vec!["stun:stun.l.google.com:19302".to_string()],
            username: None,
            credential: None,
        },
        IceServer {
            urls: vec!["stun:global.stun.twilio.com:3478".to_string()],
            username: None,
            credential: None,
        },
    ]
}

fn valid_ice_url(url: &str) -> bool {
    // ^(?:stun|turn)s?:[^\s/?#]+(?:\?transport=(?:udp|tcp))?$
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    if !matches!(scheme, "stun" | "stuns" | "turn" | "turns") {
        return false;
    }
    let (host, query) = match rest.split_once('?') {
        Some((host, query)) => (host, Some(query)),
        None => (rest, None),
    };
    if host.is_empty()
        || host.len() > 256
        || host
            .bytes()
            .any(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'#' | b'@'))
    {
        return false;
    }
    match query {
        None => true,
        Some("transport=udp") | Some("transport=tcp") => true,
        _ => false,
    }
}

/// Valida a resposta `{iceServers, expiresAt}` dos endpoints TURN do
/// signaling, com as mesmas regras do Lira normal: pelo menos um `turn:`,
/// credencial presente em relay e expiração com folga de 60 s.
pub fn parse_turn_response(value: &Value, now_ms: i64) -> Result<Vec<IceServer>> {
    let expires_at = value
        .get("expiresAt")
        .and_then(Value::as_i64)
        .ok_or(CompatError::Invalid("turn expiresAt"))?;
    if expires_at <= now_ms + 60_000 {
        return Err(CompatError::Expired);
    }
    let raw_servers = value
        .get("iceServers")
        .and_then(Value::as_array)
        .filter(|servers| !servers.is_empty() && servers.len() <= 16)
        .ok_or(CompatError::Invalid("turn iceServers"))?;
    let mut servers = Vec::new();
    let mut has_turn = false;
    for raw in raw_servers {
        let urls: Vec<String> = match raw.get("urls") {
            Some(Value::String(url)) => vec![url.clone()],
            Some(Value::Array(urls)) if !urls.is_empty() && urls.len() <= 8 => urls
                .iter()
                .map(|url| {
                    url.as_str()
                        .map(str::to_string)
                        .ok_or(CompatError::Invalid("turn urls"))
                })
                .collect::<Result<Vec<_>>>()?,
            _ => return invalid("turn urls"),
        };
        if !urls.iter().all(|url| valid_ice_url(url)) {
            return invalid("turn url");
        }
        let relay = urls
            .iter()
            .any(|url| url.starts_with("turn:") || url.starts_with("turns:"));
        has_turn |= relay;
        let (username, credential) = if relay {
            let username = raw
                .get("username")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty() && value.len() <= 512)
                .ok_or(CompatError::Invalid("turn username"))?;
            let credential = raw
                .get("credential")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty() && value.len() <= 512)
                .ok_or(CompatError::Invalid("turn credential"))?;
            (Some(username.to_string()), Some(credential.to_string()))
        } else {
            (None, None)
        };
        servers.push(IceServer {
            urls,
            username,
            credential,
        });
    }
    if !has_turn {
        return invalid("turn sem relay");
    }
    Ok(servers)
}

// ------------------------------------------------- sinalização PeerJS (tipos)

/// Mensagens do PeerServer. O servidor só repassa OFFER/ANSWER/CANDIDATE;
/// quem oferece escolhe a serialização do data channel (`json` aqui).
#[derive(Debug, Clone, PartialEq)]
pub enum PeerSignal {
    Open {
        id: String,
    },
    Offer {
        src: String,
        connection_id: String,
        /// `"data"` ou `"media"` (payload.type do PeerJS).
        connection_type: String,
        serialization: String,
        sdp: String,
        metadata: Value,
    },
    Answer {
        src: String,
        connection_id: String,
        connection_type: String,
        sdp: String,
    },
    Candidate {
        src: String,
        connection_id: String,
        connection_type: String,
        candidate: Value,
    },
    Heartbeat,
    Leave {
        src: String,
    },
    Expire {
        src: String,
    },
    IdTaken,
    Error {
        message: String,
    },
}

pub fn parse_peer_signal(text: &str) -> Result<PeerSignal> {
    if text.len() > MAX_PEER_MESSAGE_BYTES {
        return Err(CompatError::TooLarge);
    }
    let value: Value =
        serde_json::from_str(text).map_err(|_| CompatError::Invalid("peer signal json"))?;
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .ok_or(CompatError::Invalid("peer signal type"))?;
    let src = value
        .get("src")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let payload = value.get("payload").cloned().unwrap_or(Value::Null);
    let connection_type = payload
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let connection_id = payload
        .get("connectionId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    match kind {
        "OPEN" => Ok(PeerSignal::Open {
            id: payload
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| src.clone()),
        }),
        "OFFER" => Ok(PeerSignal::Offer {
            src,
            connection_id,
            connection_type,
            serialization: payload
                .get("serialization")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            sdp: payload
                .pointer("/sdp/sdp")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            metadata: payload.get("metadata").cloned().unwrap_or(Value::Null),
        }),
        "ANSWER" => Ok(PeerSignal::Answer {
            src,
            connection_id,
            connection_type,
            sdp: payload
                .pointer("/sdp/sdp")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }),
        "CANDIDATE" => Ok(PeerSignal::Candidate {
            src,
            connection_id,
            connection_type,
            candidate: payload.get("candidate").cloned().unwrap_or(Value::Null),
        }),
        "HEARTBEAT" => Ok(PeerSignal::Heartbeat),
        "LEAVE" => Ok(PeerSignal::Leave { src }),
        "EXPIRE" => Ok(PeerSignal::Expire { src }),
        "ID-TAKEN" => Ok(PeerSignal::IdTaken),
        "ERROR" => Ok(PeerSignal::Error {
            message: payload
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("erro de sinalização")
                .chars()
                .take(256)
                .collect(),
        }),
        _ => invalid("peer signal desconhecido"),
    }
}

pub fn build_offer_signal(dst: &str, connection_id: &str, sdp: &str, metadata: Value) -> Value {
    build_offer_signal_with_serialization(dst, connection_id, sdp, metadata, "json")
}

pub fn build_offer_signal_with_serialization(
    dst: &str,
    connection_id: &str,
    sdp: &str,
    metadata: Value,
    serialization: &str,
) -> Value {
    serde_json::json!({
        "type": "OFFER",
        "dst": dst,
        "payload": {
            "type": "data",
            "connectionId": connection_id,
            "label": connection_id,
            "reliable": true,
            "serialization": serialization,
            "metadata": metadata,
            "sdp": { "type": "offer", "sdp": sdp },
        },
    })
}

pub fn build_answer_signal(dst: &str, connection_id: &str, sdp: &str) -> Value {
    serde_json::json!({
        "type": "ANSWER",
        "dst": dst,
        "payload": {
            "type": "data",
            "connectionId": connection_id,
            "sdp": { "type": "answer", "sdp": sdp },
        },
    })
}

pub fn build_candidate_signal(dst: &str, connection_id: &str, candidate: Value) -> Value {
    serde_json::json!({
        "type": "CANDIDATE",
        "dst": dst,
        "payload": {
            "type": "data",
            "connectionId": connection_id,
            "candidate": candidate,
        },
    })
}

pub fn build_leave_signal(dst: &str) -> Value {
    serde_json::json!({ "type": "LEAVE", "dst": dst })
}

/// Ping de aplicação do cliente PeerJS para o PeerServer não derrubar
/// por idle (o servidor responde HEARTBEAT).
pub fn build_heartbeat_signal() -> Value {
    serde_json::json!({ "type": "HEARTBEAT" })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    // Vetores gerados independentemente com Node WebCrypto (script em /tmp
    // replicando as primitivas do Lira normal), constantes embutidas aqui.
    const ID_A_SCALAR: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const ID_A_PUB: &str =
        "BAIX5hfwtkQ5KCePlpmeaaI6TywVK99tbN9m5bgCgtTtGUp968uXcS0t2jyoWqh2Wlb0X8dYWZZS8ol8ZTBuV5Q";
    const ID_A_FP: &str = "2bad0fd610d99eae443e932a26142bca1e5fa995b4518452827e78ef1f317ff0";
    const ID_B_PUB: &str =
        "BNZak5d8qj0bCBhS_1ennkZfFmBXcwS66tUF3TpIWJzzUBheiVNy32Ih6joTdVfkc_3bZ1XwW9UHw8Uz_OnJEoU";
    const ID_B_FP: &str = "6fc66a90486171ca69b512be185d66a763a68ff2d34cda639e78cff9e98caeab";
    const SIG_A: &str =
        "0IquthGK0YgEXU7En24iap7NW14YEXsm12hCHldvEstIEcdGYKa8NBoSuv_Gm-wMFh2Of1SAR70Cu4MKi70mFQ";
    const NOW: i64 = 1765000000500;

    fn hex_bytes(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    fn identity_a() -> Identity {
        Identity::from_scalar_bytes(&hex_bytes(ID_A_SCALAR)).unwrap()
    }

    #[test]
    fn identity_matches_webcrypto_vector() {
        let identity = identity_a();
        assert_eq!(identity.public_key_b64(), ID_A_PUB);
        assert_eq!(identity.public_key_b64().len(), 87);
        assert_eq!(identity.fingerprint(), ID_A_FP);
        assert_eq!(fingerprint_of_public_key_b64(ID_B_PUB).unwrap(), ID_B_FP);
        verify_signature_b64(ID_A_PUB, SIG_A, b"lira-clean-vector").unwrap();
        assert!(verify_signature_b64(ID_A_PUB, SIG_A, b"outra coisa").is_err());
        // assinatura nossa verifica e tem 86 chars
        let signature = identity.sign_b64(b"abc");
        assert_eq!(signature.len(), 86);
        verify_signature_b64(ID_A_PUB, &signature, b"abc").unwrap();
        // restaurar do escalar persistido mantém a identidade
        let restored = Identity::from_scalar_bytes(&identity.scalar_bytes()).unwrap();
        assert_eq!(restored.fingerprint(), ID_A_FP);
    }

    #[test]
    fn handshake_and_session_match_webcrypto_vector() {
        let init: HandshakePayload = serde_json::from_str(r##"{"v": 1, "to": "lira-ROOM-host", "from": "lira-ROOM-peer-guest1", "phase": "init", "sessionNonce": "CgoKCgoKCgoKCgoKCgoKCg", "identityPub": "BAIX5hfwtkQ5KCePlpmeaaI6TywVK99tbN9m5bgCgtTtGUp968uXcS0t2jyoWqh2Wlb0X8dYWZZS8ol8ZTBuV5Q", "ephemeralPub": "BFGnWAgziY6hsYPL1zUKQJkHjG7xweGOlwzXaDA18l59ARBSJxKwtafP8IFoVIaYSpTmgx7axG5zYPqdg0p6gaE", "dtlsFingerprint": "sha-256:aa:bb:cc", "remoteDtlsFingerprint": "sha-256:dd:ee:ff", "timestamp": 1765000000000, "signature": "z2i6lAtBtEI3mWLR3QyOihHBUFstZJhJmZ9AqBUjRkhEvt5VaDUTeymqhszQAaRKStDkuiQuSGKLIwJU54ytbg"}"##).unwrap();
        assert_eq!(
            canonical_handshake_string(&init),
            "lira-e2ee-hs-v1|1|init|lira-ROOM-peer-guest1|lira-ROOM-host|CgoKCgoKCgoKCgoKCgoKCg||BAIX5hfwtkQ5KCePlpmeaaI6TywVK99tbN9m5bgCgtTtGUp968uXcS0t2jyoWqh2Wlb0X8dYWZZS8ol8ZTBuV5Q|BFGnWAgziY6hsYPL1zUKQJkHjG7xweGOlwzXaDA18l59ARBSJxKwtafP8IFoVIaYSpTmgx7axG5zYPqdg0p6gaE|sha-256:aa:bb:cc|sha-256:dd:ee:ff|1765000000000"
        );
        let ack: HandshakePayload = serde_json::from_str(r##"{"v": 1, "to": "lira-ROOM-peer-guest1", "from": "lira-ROOM-host", "phase": "ack", "sessionNonce": "CwsLCwsLCwsLCwsLCwsLCw", "peerNonce": "CgoKCgoKCgoKCgoKCgoKCg", "identityPub": "BNZak5d8qj0bCBhS_1ennkZfFmBXcwS66tUF3TpIWJzzUBheiVNy32Ih6joTdVfkc_3bZ1XwW9UHw8Uz_OnJEoU", "ephemeralPub": "BFs2iQ2svXyalrt0oe4os9LXW3LgmiDvJc-Ob9ip8DUNDhS-2NRoKjTYNTi9_1uW6JpmZuwNtXRdAvoSEAct91o", "dtlsFingerprint": "sha-256:dd:ee:ff", "remoteDtlsFingerprint": "sha-256:aa:bb:cc", "timestamp": 1765000001000, "signature": "ZqfVN4wV5Drzzi2Esz8S5t_WPOiDwNYK36WVzmodnOGsoIHjy_od_YrAuyNPEbciOyQBsfECn7WW0UrjpQ_Bcw"}"##).unwrap();
        // Lado A (convidado) processa o ack do host B com binding DTLS e
        // hostKeyFp esperado; mas o pending local é aleatório, então para o
        // vetor determinístico validamos assinatura + derivação via sessão
        // montada com os mesmos insumos abaixo.
        verify_signature_b64(
            &ack.identity_pub,
            &ack.signature,
            canonical_handshake_string(&ack).as_bytes(),
        )
        .unwrap();
        // Derivação: transcript/root/chains idênticos ao WebCrypto.
        let transcript = Sha256::digest(
            [
                "lira-e2ee-v1",
                ID_A_FP,
                ID_B_FP,
                "BFGnWAgziY6hsYPL1zUKQJkHjG7xweGOlwzXaDA18l59ARBSJxKwtafP8IFoVIaYSpTmgx7axG5zYPqdg0p6gaE",
                "BFs2iQ2svXyalrt0oe4os9LXW3LgmiDvJc-Ob9ip8DUNDhS-2NRoKjTYNTi9_1uW6JpmZuwNtXRdAvoSEAct91o",
                init.session_nonce.as_str(),
                ack.session_nonce.as_str(),
                "sha-256:aa:bb:cc|sha-256:dd:ee:ff",
            ]
            .join("|")
            .as_bytes(),
        );
        assert_eq!(
            sha256_hex(&transcript),
            sha256_hex(&hex_bytes(
                "f44e6a4a221ecca2241455fb18b092c6164cd017deb24d9e9e36dd803cf00b66"
            ))
        );
        let secret = SecretKey::from_slice(&hex_bytes(
            "3333333333333333333333333333333333333333333333333333333333333333",
        ))
        .unwrap();
        let remote = PublicKey::from_sec1_bytes(&b64url_decode("BFs2iQ2svXyalrt0oe4os9LXW3LgmiDvJc-Ob9ip8DUNDhS-2NRoKjTYNTi9_1uW6JpmZuwNtXRdAvoSEAct91o", 65).unwrap()).unwrap();
        let shared = p256::ecdh::diffie_hellman(secret.to_nonzero_scalar(), remote.as_affine());
        assert_eq!(
            shared.raw_secret_bytes().as_slice(),
            hex_bytes("5238f9f956812e75918895390fa057a2063aa66d4d5eefbe6ecdcf78342d2922")
                .as_slice()
        );
        let root = hkdf32(shared.raw_secret_bytes(), &transcript, "lira-e2ee-v1-root").unwrap();
        assert_eq!(
            root.as_slice(),
            hex_bytes("a48ed26356feac1337ad55552788d6b779bde82322b085f191be80b8fec8b1e6")
                .as_slice()
        );
        let send = hkdf32(&root, &transcript, "lira-e2ee-v1-l2h").unwrap();
        let recv = hkdf32(&root, &transcript, "lira-e2ee-v1-h2l").unwrap();
        assert_eq!(
            send.as_slice(),
            hex_bytes("283018fb1e83383e85b9f020e441cdc3013233f005f4f746eea92aa7bbdedf67")
                .as_slice()
        );
        assert_eq!(
            recv.as_slice(),
            hex_bytes("9b585e2cd6dd1ca4b65aff3f79fd11ab3a12b490c81319eed182073f8c8aabb6")
                .as_slice()
        );
    }

    #[test]
    fn handshake_flow_rejects_tamper_skew_and_wrong_host() {
        let guest = identity_a();
        let host = Identity::generate().unwrap();
        let mut guest_sessions = SessionManager::new();
        let mut host_sessions = SessionManager::new();
        let init = guest_sessions
            .start_handshake(
                &guest,
                "lira-ROOM-peer-g1",
                "lira-ROOM-host",
                Some("sha-256:aa"),
                Some("sha-256:bb"),
                NOW,
            )
            .unwrap();
        // hostKeyFp errado (MITM) cai antes de estabelecer
        let mut probe = SessionManager::new();
        assert!(
            probe
                .handle_handshake(
                    &host,
                    &init,
                    "lira-ROOM-host",
                    Some("sha-256:bb"),
                    Some("sha-256:aa"),
                    Some(ID_B_FP),
                    NOW
                )
                .is_err()
        );
        // skew > 300s cai
        assert!(matches!(
            probe.handle_handshake(
                &host,
                &init,
                "lira-ROOM-host",
                Some("sha-256:bb"),
                Some("sha-256:aa"),
                None,
                NOW + 300_001
            ),
            Err(CompatError::Expired)
        ));
        // DTLS divergente cai
        assert!(
            probe
                .handle_handshake(
                    &host,
                    &init,
                    "lira-ROOM-host",
                    Some("sha-256:bb"),
                    Some("sha-256:cc"),
                    None,
                    NOW
                )
                .is_err()
        );
        // fluxo íntegro: host aceita e responde ack; convidado valida hostKeyFp
        let (new_session, ack) = host_sessions
            .handle_handshake(
                &host,
                &init,
                "lira-ROOM-host",
                Some("sha-256:bb"),
                Some("sha-256:aa"),
                None,
                NOW,
            )
            .unwrap();
        assert!(new_session);
        let ack = ack.unwrap();
        let (new_session, reply) = guest_sessions
            .handle_handshake(
                &guest,
                &ack,
                "lira-ROOM-peer-g1",
                Some("sha-256:aa"),
                Some("sha-256:bb"),
                Some(&host.fingerprint()),
                NOW,
            )
            .unwrap();
        assert!(new_session);
        assert!(reply.is_none());
        let guest_session = guest_sessions.session("lira-ROOM-host").unwrap();
        let host_session = host_sessions.session("lira-ROOM-peer-g1").unwrap();
        assert_eq!(guest_session.root_key, host_session.root_key);
        assert_eq!(guest_session.send_chain_key, host_session.recv_chain_key);
        assert_eq!(guest_session.recv_chain_key, host_session.send_chain_key);
        assert!(guest_session.dtls_bound);
        assert_eq!(guest_session.sas_code, host_session.sas_code);
        // ack adulterado cai na assinatura
        let mut forged = ack.clone();
        forged.ephemeral_pub = guest.public_key_b64();
        let mut fresh = SessionManager::new();
        let _ = fresh.start_handshake(
            &guest,
            "lira-ROOM-peer-g1",
            "lira-ROOM-host",
            None,
            None,
            NOW,
        );
        assert!(
            fresh
                .handle_handshake(&guest, &forged, "lira-ROOM-peer-g1", None, None, None, NOW)
                .is_err()
        );
    }

    #[test]
    fn ratchet_decrypts_webcrypto_vector_and_rejects_replay() {
        let send_chain: [u8; 32] =
            hex_bytes("283018fb1e83383e85b9f020e441cdc3013233f005f4f746eea92aa7bbdedf67")
                .try_into()
                .unwrap();
        let envelope: DirectEnvelope = serde_json::from_str(r##"{"version": 1, "senderId": "lira-ROOM-peer-guest1", "recipientId": "lira-ROOM-host", "seq": 0, "iv": "BwcHBwcHBwcHBwcH", "ciphertext": "RKssFZBNtJisj4R8tjUW1jlI3DnhVt43zKumBljvMNBn"}"##).unwrap();
        let mut ratchets = PairwiseRatchets::new();
        // receptor usa a chain de envio do remetente como recv
        ratchets.init_session("lira-ROOM-host", [9u8; 32], send_chain);
        let plain = ratchets.decrypt_json("lira-ROOM-host", &envelope).unwrap();
        assert_eq!(plain, serde_json::json!({"hello": "mundo"}));
        // replay do mesmo seq cai
        assert!(matches!(
            ratchets.decrypt_json("lira-ROOM-host", &envelope),
            Err(CompatError::Replay)
        ));
        // gap acima de 256 cai sem consumir estado
        let mut far = envelope.clone();
        far.seq = 300;
        assert!(matches!(
            ratchets.decrypt_json("lira-ROOM-host", &far),
            Err(CompatError::TooLarge)
        ));
        // round-trip local com skip/out-of-order
        let mut a = PairwiseRatchets::new();
        let mut b = PairwiseRatchets::new();
        a.init_session("b", [1u8; 32], [2u8; 32]);
        b.init_session("a", [2u8; 32], [1u8; 32]);
        let e0 = a
            .encrypt_json("b", "a", "b", &serde_json::json!({"n": 0}))
            .unwrap();
        let e1 = a
            .encrypt_json("b", "a", "b", &serde_json::json!({"n": 1}))
            .unwrap();
        assert_eq!(
            b.decrypt_json("a", &e1).unwrap(),
            serde_json::json!({"n": 1})
        );
        assert_eq!(
            b.decrypt_json("a", &e0).unwrap(),
            serde_json::json!({"n": 0})
        );
        // adulterar ciphertext não consome a chave do seq
        let e2 = a
            .encrypt_json("b", "a", "b", &serde_json::json!({"n": 2}))
            .unwrap();
        let mut bad = e2.clone();
        bad.ciphertext = b64url_encode(&[0u8; 32]);
        assert!(b.decrypt_json("a", &bad).is_err());
        assert_eq!(
            b.decrypt_json("a", &e2).unwrap(),
            serde_json::json!({"n": 2})
        );
    }

    #[test]
    fn sender_keys_match_webcrypto_vector_and_reject_downgrade() {
        let distribution: SenderKeyDistribution =
            serde_json::from_str(r##"{"version": 1, "senderId": "lira-ROOM-host", "scope": "room", "epoch": 3, "seq": 5, "chainKeyB64": "WlpaWlpaWlpaWlpaWlpaWlpaWlpaWlpaWlpaWlpaWlo", "senderPubB64": "BNZak5d8qj0bCBhS_1ennkZfFmBXcwS66tUF3TpIWJzzUBheiVNy32Ih6joTdVfkc_3bZ1XwW9UHw8Uz_OnJEoU", "signature": "neaZ3jJYVjvT2ti258yMcwgmQ5CEm6S4nKe_VLjL6qQCPe2iS1kv4Cd_tB0Q6nt7zF7OoCZMpvWqpjAKu4Nw6w"}"##).unwrap();
        let envelope: GroupEnvelope = serde_json::from_str(r##"{"version": 1, "senderId": "lira-ROOM-host", "scope": "room", "epoch": 3, "seq": 5, "iv": "CQkJCQkJCQkJCQkJ", "ciphertext": "YtZsK_heV6A4Gj-Fi6IOE5DJ4gbrThFQnefNvcyT_nUmehlOD-pf9N_JUbRSuiBHmG4ju2iXWpNA5Vzq3rWzRLO2dw8fHExJ7ZEzhNar5hCu196U0cY4JRG6F5SBkUYtT_OsXxgEVktaZHAXHBlR0dFIy6MT0ySc71MM_CRH2_db63zJhJ0gksLh_-8BABmLCrfnRiwySkUrSd-nlw", "signature": "gb2qJkkh2f6PBwxs5OiowXITjguCcJn-kXqj2pBzDzCmRW16a4a2Ug2HFZ_RCR1hmCsvmiKcBgSqCc8QD_pb1w"}"##).unwrap();
        let mut keys = SenderKeys::new();
        // chave pinada errada cai
        assert!(keys.accept_distribution(&distribution, ID_A_PUB).is_err());
        keys.accept_distribution(&distribution, ID_B_PUB).unwrap();
        let plain = keys.decrypt_group_json(&envelope, ID_B_PUB).unwrap();
        assert_eq!(plain, serde_json::from_str::<Value>(r##"{"message": {"id": "m1", "senderId": "lira-ROOM-host", "senderName": "Host", "channelId": "general", "content": "olá sala", "timestamp": 1765000002000}}"##).unwrap());
        validate_chat_message(plain.get("message").unwrap()).unwrap();
        // replay cai
        assert!(matches!(
            keys.decrypt_group_json(&envelope, ID_B_PUB),
            Err(CompatError::Replay)
        ));
        // redistribuição com mesmo epoch é downgrade
        assert!(matches!(
            keys.accept_distribution(&distribution, ID_B_PUB),
            Err(CompatError::Downgrade)
        ));
        // envelope adulterado cai na assinatura
        let mut forged = envelope.clone();
        forged.seq = 6;
        assert!(keys.decrypt_group_json(&forged, ID_B_PUB).is_err());
    }

    #[test]
    fn room_control_canonical_matches_js_and_rejects_replay() {
        let message: Value = serde_json::from_str(r##"{"type": "ROOM_LOCK_TOGGLE", "senderId": "lira-ROOM-peer-guest1", "timestamp": 1765000003000, "payload": {"zoneId": "z1", "isLocked": true, "extra": {"b": 2, "a": [1, {"y": 2, "x": 1}]}}}"##).unwrap();
        let root: [u8; 32] =
            hex_bytes("a48ed26356feac1337ad55552788d6b779bde82322b085f191be80b8fec8b1e6")
                .try_into()
                .unwrap();
        let bytes = room_control_signing_bytes(
            "ROOM",
            "dc_abc",
            "lira-ROOM-peer-guest1",
            "lira-ROOM-host",
            &root,
            1,
            &message,
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "[\"lira-room-control-v1\",\"ROOM\",\"dc_abc\",\"lira-ROOM-peer-guest1\",\"lira-ROOM-host\",\"pI7SY1b-rBM3rVVVJ4jWt3m96CMisIXxkb6AuP7IseY\",1,\"ROOM_LOCK_TOGGLE\",\"lira-ROOM-peer-guest1\",1765000003000,{\"extra\":{\"a\":[1,{\"x\":1,\"y\":2}],\"b\":2},\"isLocked\":true,\"zoneId\":\"z1\"}]"
        );
        let mut channel = RoomControlChannel::new("dc_abc");
        let mut signed = message.clone();
        signed.as_object_mut().unwrap().insert(
            "roomControlProof".to_string(),
            serde_json::json!({"sequence": 1, "signature": "bWB1CD4KiwehW2gLRLWtv00SQ_xn4OPvz_xgSIK75fB_yc0e9XWX2cAZiSU9r7f1NUkvOnveACW44YlLKwHuiA"}),
        );
        channel
            .verify(
                "ROOM",
                "lira-ROOM-peer-guest1",
                "lira-ROOM-host",
                &root,
                ID_A_PUB,
                &signed,
            )
            .unwrap();
        assert!(matches!(
            channel.verify(
                "ROOM",
                "lira-ROOM-peer-guest1",
                "lira-ROOM-host",
                &root,
                ID_A_PUB,
                &signed
            ),
            Err(CompatError::Replay)
        ));
        // assinar localmente e verificar no outro lado
        let identity = identity_a();
        let mut signer = RoomControlChannel::new("dc_abc");
        let signed = signer
            .sign(
                "ROOM",
                "lira-ROOM-peer-guest1",
                "lira-ROOM-host",
                &root,
                &identity,
                &message,
            )
            .unwrap();
        let mut verifier = RoomControlChannel::new("dc_abc");
        verifier
            .verify(
                "ROOM",
                "lira-ROOM-peer-guest1",
                "lira-ROOM-host",
                &root,
                ID_A_PUB,
                &signed,
            )
            .unwrap();
        assert!(is_room_control_type("MAP_SYNC"));
        assert!(!is_room_control_type("CHAT_MESSAGE"));
    }

    #[test]
    fn hub_announcement_verifies_and_forgery_fails() {
        let event: Value = serde_json::from_str(r##"{"type": "ANNOUNCE_ROOM", "timestamp": 1765000004000, "roomId": "ROOM", "roomInfo": {"id": "ROOM", "code": "ROOM", "name": "Sala Teste", "description": "desc", "hostId": "lira-ROOM-host", "hostName": "Host", "hostColor": "#fff", "playerCount": 2, "maxPlayers": 20, "color": "#000", "createdAt": 1765000000000, "lastHeartbeat": 1765000004000, "zonesCount": 1, "isOfficial": false, "announcementId": "ann-1", "hostAvatar": {"hair": "x"}, "hostKeyFp": "6fc66a90486171ca69b512be185d66a763a68ff2d34cda639e78cff9e98caeab"}, "signature": {"publicKey": "BNZak5d8qj0bCBhS_1ennkZfFmBXcwS66tUF3TpIWJzzUBheiVNy32Ih6joTdVfkc_3bZ1XwW9UHw8Uz_OnJEoU", "value": "IivNM3UABARNISBZ6yn7al3fN9QBTn04gzn6-GyUEi4StdcMFqtyN7Po9IAo29epjIQXfCnt1ua6ZetK2t5Gsw", "avatarHash": "5af2efed908ab2b718cc51dcd483a774cd422ba39d891f6e1ce101c018e61f28"}}"##).unwrap();
        let verified = verify_hub_announcement(&event, 1765000004000).unwrap();
        assert_eq!(verified.room_code, "ROOM");
        assert_eq!(verified.host_key_fp.as_deref(), Some(ID_B_FP));
        assert_eq!(verified.host_peer_id, "lira-ROOM-host");
        // fora da janela de 20s
        assert!(matches!(
            verify_hub_announcement(&event, 1765000004000 + 20_001),
            Err(CompatError::Expired)
        ));
        // nome adulterado quebra a assinatura
        let mut forged = event.clone();
        forged["roomInfo"]["name"] = Value::String("Sala Falsa".to_string());
        assert!(verify_hub_announcement(&forged, 1765000004000).is_err());
        // hostKeyFp reivindicado divergente cai
        let mut forged = event.clone();
        forged["roomInfo"]["hostKeyFp"] = Value::String(ID_A_FP.to_string());
        assert!(verify_hub_announcement(&forged, 1765000004000).is_err());
        // sem assinatura cai
        let mut unsigned = event;
        unsigned.as_object_mut().unwrap().remove("signature");
        assert!(verify_hub_announcement(&unsigned, 1765000004000).is_err());
    }

    /// O `hostId` do anúncio do Hub é o `localPlayer.id` do Lira. Numa
    /// sala hospedada online isso é o peer id aleatório
    /// (`lira-<ROOM>-s-<32 hex>-host`), mas antes de hospedar o mesmo
    /// campo carrega o id estável do usuário (`u-…`), que nunca está
    /// registrado no PeerServer — mandar o OFFER para ele fazia a fila
    /// expirar e o convidado ver "host não respondeu (EXPIRE)".
    #[test]
    fn hub_host_id_only_used_as_peer_id_when_it_is_one() {
        let room = "SALA1";
        let random = format!("lira-{room}-s-0123456789abcdef0123456789abcdef-host");
        let stable = "u-abcdefghij0123456789";

        assert_eq!(
            hub_announcement_peer_id(&random, room),
            random,
            "peer id aleatório precisa ser preservado como destino"
        );
        assert_eq!(
            hub_announcement_peer_id(stable, room),
            format!("lira-{room}-host"),
            "id estável do usuário não é destino de sinalização"
        );
        assert_eq!(
            hub_announcement_peer_id("lira-OUTRA-host", room),
            format!("lira-{room}-host"),
            "peer id determinístico de outra sala não pode ser usado"
        );
    }

    #[test]
    fn invites_parse_and_reject_invalid_or_expired() {
        let parsed = parse_invite("LIRA-ALL:eyJ2ZXJzaW9uIjoxLCJyb29tIjoiUk9PTSIsInNpZ25hbGluZyI6InB1YmxpYyIsImhvc3RQZWVySWQiOiJsaXJhLVJPT00taG9zdCIsImhvc3RLZXlGcCI6IjZmYzY2YTkwNDg2MTcxY2E2OWI1MTJiZTE4NWQ2NmE3NjNhNjhmZjJkMzRjZGE2MzllNzhjZmY5ZTk4Y2FlYWIiLCJvd25lcktleUZwIjoiNmZjNjZhOTA0ODYxNzFjYTY5YjUxMmJlMTg1ZDY2YTc2M2E2OGZmMmQzNGNkYTYzOWU3OGNmZjllOThjYWVhYiJ9", NOW).unwrap();
        assert_eq!(parsed.room, "ROOM");
        assert_eq!(parsed.host_peer_id, "lira-ROOM-host");
        assert_eq!(parsed.host_key_fp.as_deref(), Some(ID_B_FP));
        // via lira://join e link /join#invite=
        let encoded = url::form_urlencoded::byte_serialize("LIRA-ALL:eyJ2ZXJzaW9uIjoxLCJyb29tIjoiUk9PTSIsInNpZ25hbGluZyI6InB1YmxpYyIsImhvc3RQZWVySWQiOiJsaXJhLVJPT00taG9zdCIsImhvc3RLZXlGcCI6IjZmYzY2YTkwNDg2MTcxY2E2OWI1MTJiZTE4NWQ2NmE3NjNhNjhmZjJkMzRjZGE2MzllNzhjZmY5ZTk4Y2FlYWIiLCJvd25lcktleUZwIjoiNmZjNjZhOTA0ODYxNzFjYTY5YjUxMmJlMTg1ZDY2YTc2M2E2OGZmMmQzNGNkYTYzOWU3OGNmZjllOThjYWVhYiJ9".as_bytes()).collect::<String>();
        assert_eq!(
            parse_invite(&format!("lira://join?invite={encoded}"), NOW)
                .unwrap()
                .room,
            "ROOM"
        );
        assert_eq!(
            parse_invite(
                &format!("https://p01--lira--tj9yvq5j5cgs.code.run/join#invite={encoded}"),
                NOW
            )
            .unwrap()
            .room,
            "ROOM"
        );
        // código puro
        let parsed = parse_invite("sala-1", NOW).unwrap();
        assert_eq!(parsed.room, "SALA-1");
        assert_eq!(parsed.host_peer_id, "lira-SALA-1-host");
        // direct válido dentro da janela; expirado fora
        let parsed = parse_invite("LIRA-DIRECT:eyJ2ZXJzaW9uIjoxLCJraW5kIjoib2ZmZXIiLCJzZXNzaW9uIjoic2VzczEyMzQiLCJyb29tIjoiUk9PTSIsImhvc3QiOiJsaXJhLVJPT00taG9zdCIsImd1ZXN0IjoibGlyYS1ST09NLXBlZXItZ3Vlc3QxIiwiZXhwaXJlc0F0IjoxNzY1MDAwOTAwMDAwLCJkZXNjcmlwdGlvbiI6eyJ0eXBlIjoib2ZmZXIiLCJzZHAiOiJ2PTBcclxuYT1maW5nZXJwcmludDpzaGEtMjU2IEFBOkJCXHJcbiJ9LCJob3N0S2V5RnAiOiI2ZmM2NmE5MDQ4NjE3MWNhNjliNTEyYmUxODVkNjZhNzYzYTY4ZmYyZDM0Y2RhNjM5ZTc4Y2ZmOWU5OGNhZWFiIn0", 1765000000000).unwrap();
        assert!(parsed.direct.is_some());
        assert!(parse_invite("LIRA-DIRECT:eyJ2ZXJzaW9uIjoxLCJraW5kIjoib2ZmZXIiLCJzZXNzaW9uIjoic2VzczEyMzQiLCJyb29tIjoiUk9PTSIsImhvc3QiOiJsaXJhLVJPT00taG9zdCIsImd1ZXN0IjoibGlyYS1ST09NLXBlZXItZ3Vlc3QxIiwiZXhwaXJlc0F0IjoxNzY1MDAwOTAwMDAwLCJkZXNjcmlwdGlvbiI6eyJ0eXBlIjoib2ZmZXIiLCJzZHAiOiJ2PTBcclxuYT1maW5nZXJwcmludDpzaGEtMjU2IEFBOkJCXHJcbiJ9LCJob3N0S2V5RnAiOiI2ZmM2NmE5MDQ4NjE3MWNhNjliNTEyYmUxODVkNjZhNzYzYTY4ZmYyZDM0Y2RhNjM5ZTc4Y2ZmOWU5OGNhZWFiIn0", 1765000900001).is_err());
        // inválidos
        assert!(parse_invite("LIRA-ALL:!!!", NOW).is_err());
        assert!(parse_invite("lira://join?invite=ROOM&extra=1", NOW).is_err());
        assert!(parse_invite("https://example.com/join#invite=ROOM", NOW).is_err());
        assert!(parse_invite("", NOW).is_err());
        assert!(parse_invite(&"A".repeat(MAX_INVITE_LEN + 1), NOW).is_err());
    }

    #[test]
    fn turn_response_validation() {
        let ok = serde_json::json!({
            "iceServers": [
                {"urls": "stun:stun.example.com:3478"},
                {"urls": ["turn:turn.example.com:3478?transport=udp", "turns:turn.example.com:5349"],
                 "username": "u", "credential": "c"}
            ],
            "expiresAt": NOW + 3_600_000
        });
        let servers = parse_turn_response(&ok, NOW).unwrap();
        assert_eq!(servers.len(), 2);
        // sem relay, expirado, url hostil e sem credencial caem
        let mut bad = ok.clone();
        bad["iceServers"] = serde_json::json!([{"urls": "stun:stun.example.com:3478"}]);
        assert!(parse_turn_response(&bad, NOW).is_err());
        let mut bad = ok.clone();
        bad["expiresAt"] = serde_json::json!(NOW + 1000);
        assert!(parse_turn_response(&bad, NOW).is_err());
        let mut bad = ok.clone();
        bad["iceServers"][1]["urls"] = serde_json::json!(["turn:evil.example.com@127.0.0.1:3478"]);
        assert!(parse_turn_response(&bad, NOW).is_err());
        let mut bad = ok;
        bad["iceServers"][1]
            .as_object_mut()
            .unwrap()
            .remove("credential");
        assert!(parse_turn_response(&bad, NOW).is_err());
    }

    #[test]
    fn peer_signals_and_player_join() {
        let offer = build_offer_signal(
            "lira-ROOM-host",
            "dc_1",
            "v=0...",
            serde_json::json!({"player": {"id": "x"}}),
        );
        assert_eq!(offer["payload"]["serialization"], "json");
        assert_eq!(offer["payload"]["reliable"], true);
        let parsed = parse_peer_signal(
            r#"{"type":"ANSWER","src":"lira-ROOM-host","payload":{"type":"data","connectionId":"dc_1","sdp":{"type":"answer","sdp":"v=0"}}}"#,
        )
        .unwrap();
        assert!(matches!(parsed, PeerSignal::Answer { .. }));
        assert!(matches!(
            parse_peer_signal(r#"{"type":"HEARTBEAT"}"#).unwrap(),
            PeerSignal::Heartbeat
        ));
        assert!(matches!(
            parse_peer_signal(r#"{"type":"EXPIRE","src":"lira-ROOM-host"}"#).unwrap(),
            PeerSignal::Expire { .. }
        ));
        assert!(parse_peer_signal("não-json").is_err());

        let identity = identity_a();
        let join =
            build_player_join("lira-ROOM-peer-g1", "game-1", "  Clean  ", &identity, NOW).unwrap();
        let player = &join["payload"]["player"];
        assert_eq!(player["appVersion"], LIRA_APP_VERSION);
        assert_eq!(player["e2eeVersion"], LIRA_E2EE_VERSION);
        assert_eq!(player["liveOptIn"], true);
        assert_eq!(player["identityKey"], ID_A_PUB);
        assert!(player.get("role").is_none());
        assert!(player.get("permissions").is_none());
        assert!(player.get("isHost").is_none());
        assert!(player.get("isOwner").is_none());
    }

    #[test]
    fn dtls_fingerprint_extraction() {
        let sdp = "v=0\r\na=fingerprint:sha-256 AA:BB:CC\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=fingerprint:sha-256 aa:bb:cc\r\n";
        assert_eq!(
            dtls_fingerprint_from_sdp(sdp).as_deref(),
            Some("sha-256:aa:bb:cc")
        );
        assert!(dtls_fingerprint_from_sdp("v=0\r\n").is_none());
    }

    #[test]
    fn attachment_encrypt_decrypt_roundtrip_and_tamper_rejected() {
        let raw = b"%PDF-1.7\nconteudo binario \x00\xff\x10\x20";
        let desc = encrypt_attachment("att-1", "prova.pdf", "application/pdf", raw).unwrap();
        assert_eq!(desc.id, "att-1");
        assert_eq!(desc.name, "prova.pdf");
        assert_eq!(desc.size, raw.len() as u64);
        assert_eq!(desc.mime_type, "application/pdf");

        let (att, decoded) = decrypt_attachment(&desc).unwrap();
        assert_eq!(decoded, raw);
        assert_eq!(att.name, "prova.pdf");
        assert!(att.data_url.starts_with("data:application/pdf;base64,"));

        // Digest adulterado cai
        let mut tampered = desc.clone();
        tampered.digest_b64 = b64url_encode(&[0u8; 32]);
        assert!(decrypt_attachment(&tampered).is_err());

        // Nome (AAD) adulterado cai
        let mut renamed = desc.clone();
        renamed.name = "outro.pdf".to_string();
        assert!(decrypt_attachment(&renamed).is_err());
    }

    #[test]
    fn sender_key_zone_scope_and_attachment_digest() {
        let sender = identity_a();
        let mut out_keys = SenderKeys::new();
        let mut in_keys = SenderKeys::new();
        let scope = "zone:house-zone-igreja";

        let dist = out_keys
            .export_distribution(scope, "lira-ROOM-peer-a", &sender)
            .unwrap();
        in_keys.accept_distribution(&dist, ID_A_PUB).unwrap();

        let desc = encrypt_attachment("f-1", "foto.png", "image/png", &[137, 80, 78, 71]).unwrap();
        let payload = build_group_chat_payload_with_options(
            "lira-ROOM-peer-a",
            "Alice",
            "current-zone",
            Some("house-zone-igreja"),
            "",
            NOW,
            None,
            Some(&desc),
            None,
        )
        .unwrap();
        assert!(validate_chat_message(&payload["message"]).is_ok());

        let env = out_keys
            .encrypt_group_json_with_digest(
                scope,
                "lira-ROOM-peer-a",
                &sender,
                &payload,
                Some(&desc.digest_b64),
            )
            .unwrap();
        assert_eq!(env.scope, scope);
        assert_eq!(
            env.attachment_digest.as_deref(),
            Some(desc.digest_b64.as_str())
        );

        let plain = in_keys.decrypt_group_json(&env, ID_A_PUB).unwrap();
        assert_eq!(plain["message"]["channelId"], "current-zone");
        assert_eq!(plain["message"]["zoneId"], "house-zone-igreja");
        assert_eq!(plain["message"]["content"], "");
        let parsed_desc: EncryptedAttachmentDescriptor =
            serde_json::from_value(plain["message"]["encryptedAttachment"].clone()).unwrap();
        let (_, bytes) = decrypt_attachment(&parsed_desc).unwrap();
        assert_eq!(bytes, vec![137, 80, 78, 71]);
    }
}
