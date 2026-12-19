//! Cifragem SFrame e prova DTLS de chamada (`E2EE_CALL_SIGNAL`) compatíveis
//! com `src/crypto/sframe.ts` e `src/crypto/mediaE2ee.ts` do Lira normal.
//!
//! - Derivação de chaves por direção (envio/recepção) via HKDF-SHA256 sobre
//!   `root_key` da sessão E2EE estabelecida;
//! - AES-256-GCM com IV `salt XOR counter_be32` e AAD `prefix || kid || counter || prefixLen`;
//! - Preservação do prefixo não-cifrado de vídeo (H.264 Annex-B até o cabeçalho
//!   do primeiro NAL VCL com escape RBSP 0x03 e magic `0x53 0x48`; VP8/VP9 e
//!   áudio Opus com magic `0x53 0x46`);
//! - Janela anti-replay de 1024 frames, commitada só após autenticação AEAD;
//! - Assinatura ECDSA P-256 do fingerprint DTLS da chamada de mídia
//!   (`lira-e2ee-call-dtls-v1|...`).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use super::{CompatError, HANDSHAKE_MAX_SKEW_MS, Identity, Result, verify_signature_b64};

pub const SFRAME_MAGIC_0: u8 = 0x53; // 'S'
pub const SFRAME_MAGIC_1: u8 = 0x46; // 'F'
pub const SFRAME_MAGIC_H264_1: u8 = 0x48; // 'H'
pub const SFRAME_TRAILER_BYTES: usize = 8; // counter(4) + kid(1) + prefixLen(1) + magic(2)
pub const SFRAME_TAG_BYTES: usize = 16;
pub const SFRAME_MIN_FRAME_BYTES: usize = SFRAME_TAG_BYTES + SFRAME_TRAILER_BYTES;
pub const SFRAME_REPLAY_WINDOW: u32 = 1024;
pub const MAX_SFRAME_COUNTER: u32 = u32::MAX;
const SFRAME_LABEL: &str = "lira-sframe-v1";
const SFRAME_INFO: &[u8] = b"lira-sframe-key-salt";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SFrameMediaKind {
    Audio,
    Video,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SFrameKeyMaterial {
    pub kid: u8,
    pub raw_key: [u8; 32],
    pub salt: [u8; 12],
}

/// Deriva chave AES-256 (32 B) + salt (12 B) por direção, espelhando
/// `deriveMediaKeyMaterial` em `Lira/src/crypto/sframe.ts:45-64`:
/// `hkdfDeriveBytes(rootKey, utf8Bytes("${label}|${senderId}|${recipientId}|${kid}"), 'lira-sframe-key-salt', 44)`.
pub fn derive_media_key_material(
    root_key: &[u8; 32],
    sender_id: &str,
    recipient_id: &str,
    kid: u8,
) -> Result<SFrameKeyMaterial> {
    let salt_input = format!("{SFRAME_LABEL}|{sender_id}|{recipient_id}|{kid}");
    let hk = Hkdf::<Sha256>::new(Some(salt_input.as_bytes()), root_key);
    let mut material = [0u8; 44];
    hk.expand(SFRAME_INFO, &mut material)
        .map_err(|_| CompatError::Crypto)?;
    let mut raw_key = [0u8; 32];
    let mut salt = [0u8; 12];
    raw_key.copy_from_slice(&material[..32]);
    salt.copy_from_slice(&material[32..44]);
    Ok(SFrameKeyMaterial { kid, raw_key, salt })
}

fn trailing_zero_count(bytes: &[u8]) -> usize {
    let mut zeros = 0usize;
    for &byte in bytes.iter().rev() {
        if byte != 0 || zeros >= 2 {
            break;
        }
        zeros += 1;
    }
    zeros
}

fn annex_b_start_code_len(data: &[u8], offset: usize) -> usize {
    if data
        .get(offset..offset + 4)
        .is_some_and(|s| s == [0, 0, 0, 1])
    {
        return 4;
    }
    if data.get(offset..offset + 3).is_some_and(|s| s == [0, 0, 1]) {
        return 3;
    }
    0
}

pub fn is_h264_annex_b(data: &[u8], kind: SFrameMediaKind) -> bool {
    if kind != SFrameMediaKind::Video {
        return false;
    }
    let sc_len = annex_b_start_code_len(data, 0);
    sc_len > 0 && data.len() > sc_len
}

/// Insere bytes de prevenção de emulação RBSP (`0x03`) para que o ciphertext
/// e o trailer não contenham start codes falsos (`00 00 00/01/02/03`).
pub fn escape_h264_emulation_bytes(input: &[u8], initial_zeros: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() + input.len() / 64 + 8);
    let mut zeros = initial_zeros.min(2);
    for &byte in input {
        if zeros >= 2 && byte <= 0x03 {
            out.push(0x03);
            zeros = 0;
        }
        out.push(byte);
        zeros = if byte == 0 { (zeros + 1).min(2) } else { 0 };
    }
    out
}

/// Reverte [`escape_h264_emulation_bytes`].
pub fn unescape_h264_emulation_bytes(input: &[u8], initial_zeros: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut zeros = initial_zeros.min(2);
    for i in 0..input.len() {
        let byte = input[i];
        if zeros >= 2 && byte == 0x03 && input.get(i + 1).is_some_and(|&next| next <= 0x03) {
            zeros = 0;
            continue;
        }
        out.push(byte);
        zeros = if byte == 0 { (zeros + 1).min(2) } else { 0 };
    }
    out
}

pub fn compute_unencrypted_prefix_length(
    data: &[u8],
    kind: SFrameMediaKind,
    is_keyframe: bool,
) -> usize {
    if kind == SFrameMediaKind::Audio {
        return 0;
    }
    if is_h264_annex_b(data, kind) {
        let first_sc_len = annex_b_start_code_len(data, 0);
        let fallback = (first_sc_len + 1).min(data.len()).min(255);
        let mut pos = 0usize;
        let mut sc_len = first_sc_len;
        while sc_len > 0 {
            let nal_header_pos = pos + sc_len;
            let Some(&nal_header) = data.get(nal_header_pos) else {
                break;
            };
            let nal_type = nal_header & 0x1f;
            if (1..=5).contains(&nal_type) {
                // Inclui o primeiro byte do cabeçalho da fatia (`first_mb_in_slice`,
                // `slice_type`, `pps_id`) no prefixo em claro: sem isso, o
                // `VideoRtpDepacketizerH264` do Chromium lê `first_mb_in_slice`
                // sobre o primeiro byte aleatório do ciphertext AES-GCM e descarta
                // ~50% dos P-frames como "não é o primeiro pacote do quadro",
                // quebrando `frame_num` e travando o vídeo remoto em ~0 FPS.
                let prefix_end = (nal_header_pos + 2).min(data.len());
                return if prefix_end <= 255 {
                    prefix_end
                } else {
                    fallback
                };
            }
            let mut next_pos = None;
            let mut next_sc_len = 0usize;
            let mut i = nal_header_pos + 1;
            while i + 2 < data.len() {
                if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
                    if i > nal_header_pos + 1 && data[i - 1] == 0 {
                        next_pos = Some(i - 1);
                        next_sc_len = 4;
                    } else {
                        next_pos = Some(i);
                        next_sc_len = 3;
                    }
                    break;
                }
                i += 1;
            }
            let Some(found) = next_pos else {
                break;
            };
            pos = found;
            sc_len = next_sc_len;
        }
        return fallback;
    }
    let prefix = if is_keyframe { 10 } else { 3 };
    prefix.min(data.len()).min(255)
}

pub fn build_sframe_iv(salt: &[u8; 12], counter: u32) -> [u8; 12] {
    let mut iv = *salt;
    let be = counter.to_be_bytes();
    iv[8] ^= be[0];
    iv[9] ^= be[1];
    iv[10] ^= be[2];
    iv[11] ^= be[3];
    iv
}

fn build_sframe_aad(prefix: &[u8], kid: u8, counter: u32, prefix_len: u8) -> Vec<u8> {
    let mut aad = Vec::with_capacity(prefix.len() + 6);
    aad.extend_from_slice(prefix);
    aad.push(kid);
    aad.extend_from_slice(&counter.to_be_bytes());
    aad.push(prefix_len);
    aad
}

struct SendKeyState {
    kid: u8,
    cipher: Aes256Gcm,
    salt: [u8; 12],
}

struct RecvKeyState {
    cipher: Aes256Gcm,
    salt: [u8; 12],
    max_counter: Option<u32>,
    seen: BTreeSet<u32>,
}

/// Contexto SFrame por par (compartilhado entre áudio/vídeo e chamadas
/// `main`/`live-voice` do mesmo `peerId`, exatamente como em `mediaTransform.worker.ts`).
pub struct SFrameContext {
    send: SendKeyState,
    send_counter: u32,
    recv: BTreeMap<u8, RecvKeyState>,
}

impl SFrameContext {
    pub fn from_root_key(
        root_key: &[u8; 32],
        local_peer_id: &str,
        remote_peer_id: &str,
    ) -> Result<Self> {
        let send_mat = derive_media_key_material(root_key, local_peer_id, remote_peer_id, 0)?;
        let recv_mat = derive_media_key_material(root_key, remote_peer_id, local_peer_id, 0)?;
        Self::from_materials(&send_mat, &recv_mat)
    }

    pub fn from_materials(send: &SFrameKeyMaterial, recv: &SFrameKeyMaterial) -> Result<Self> {
        let send_cipher =
            Aes256Gcm::new_from_slice(&send.raw_key).map_err(|_| CompatError::Crypto)?;
        let recv_cipher =
            Aes256Gcm::new_from_slice(&recv.raw_key).map_err(|_| CompatError::Crypto)?;
        let mut recv_map = BTreeMap::new();
        recv_map.insert(
            recv.kid,
            RecvKeyState {
                cipher: recv_cipher,
                salt: recv.salt,
                max_counter: None,
                seen: BTreeSet::new(),
            },
        );
        Ok(Self {
            send: SendKeyState {
                kid: send.kid,
                cipher: send_cipher,
                salt: send.salt,
            },
            send_counter: 0,
            recv: recv_map,
        })
    }

    /// Cifra um frame codificado (Opus, H.264 Annex-B ou VP8/VP9).
    pub fn encrypt_frame(
        &mut self,
        frame_data: &[u8],
        kind: SFrameMediaKind,
        is_keyframe: bool,
    ) -> Result<Vec<u8>> {
        if self.send_counter == MAX_SFRAME_COUNTER {
            return Err(CompatError::Expired);
        }
        let counter = self.send_counter;
        self.send_counter = self.send_counter.wrapping_add(1);

        let kid = self.send.kid;
        let h264 = is_h264_annex_b(frame_data, kind);
        let prefix_len = compute_unencrypted_prefix_length(frame_data, kind, is_keyframe);
        let prefix = &frame_data[..prefix_len];
        let body = &frame_data[prefix_len..];
        let aad = build_sframe_aad(prefix, kid, counter, prefix_len as u8);
        let iv = build_sframe_iv(&self.send.salt, counter);
        let cipher_bytes = self
            .send
            .cipher
            .encrypt(
                Nonce::from_slice(&iv),
                Payload {
                    msg: body,
                    aad: &aad,
                },
            )
            .map_err(|_| CompatError::Crypto)?;

        if !h264 {
            let mut out =
                Vec::with_capacity(prefix_len + cipher_bytes.len() + SFRAME_TRAILER_BYTES);
            out.extend_from_slice(prefix);
            out.extend_from_slice(&cipher_bytes);
            out.extend_from_slice(&counter.to_be_bytes());
            out.push(kid);
            out.push(prefix_len as u8);
            out.push(SFRAME_MAGIC_0);
            out.push(SFRAME_MAGIC_1);
            return Ok(out);
        }

        let mut raw_tail = Vec::with_capacity(cipher_bytes.len() + 6);
        raw_tail.extend_from_slice(&cipher_bytes);
        raw_tail.extend_from_slice(&counter.to_be_bytes());
        raw_tail.push(kid);
        raw_tail.push(prefix_len as u8);

        let escaped = escape_h264_emulation_bytes(&raw_tail, trailing_zero_count(prefix));
        let mut out = Vec::with_capacity(prefix_len + escaped.len() + 2);
        out.extend_from_slice(prefix);
        out.extend_from_slice(&escaped);
        out.push(SFRAME_MAGIC_0);
        out.push(SFRAME_MAGIC_H264_1);
        Ok(out)
    }

    /// Decifra um frame SFrame (áudio Opus, H.264 Annex-B ou VP8/VP9).
    pub fn decrypt_frame(&mut self, encrypted: &[u8]) -> Result<Vec<u8>> {
        if encrypted.len() < SFRAME_MIN_FRAME_BYTES {
            return Err(CompatError::Invalid("sframe truncado"));
        }
        let magic0 = encrypted[encrypted.len() - 2];
        let magic1 = encrypted[encrypted.len() - 1];
        if magic0 != SFRAME_MAGIC_0 || (magic1 != SFRAME_MAGIC_1 && magic1 != SFRAME_MAGIC_H264_1) {
            return Err(CompatError::Invalid("sframe magic"));
        }

        let (counter, kid, prefix_len, prefix, cipher_and_tag): (u32, u8, usize, &[u8], Vec<u8>) =
            if magic1 == SFRAME_MAGIC_H264_1 {
                let prefix_len = usize::from(encrypted[encrypted.len() - 3]);
                if prefix_len < 4 || prefix_len > encrypted.len() - SFRAME_MIN_FRAME_BYTES {
                    return Err(CompatError::Invalid("sframe h264 prefixLen"));
                }
                let prefix = &encrypted[..prefix_len];
                let unescaped = unescape_h264_emulation_bytes(
                    &encrypted[prefix_len..encrypted.len() - 2],
                    trailing_zero_count(prefix),
                );
                if unescaped.len() < SFRAME_TAG_BYTES + 6 {
                    return Err(CompatError::Invalid("sframe h264 truncado"));
                }
                let tail_start = unescaped.len() - 6;
                let counter = u32::from_be_bytes([
                    unescaped[tail_start],
                    unescaped[tail_start + 1],
                    unescaped[tail_start + 2],
                    unescaped[tail_start + 3],
                ]);
                let kid = unescaped[tail_start + 4];
                let inner_prefix_len = usize::from(unescaped[tail_start + 5]);
                if inner_prefix_len != prefix_len {
                    return Err(CompatError::Invalid("sframe h264 prefixLen divergente"));
                }
                (
                    counter,
                    kid,
                    prefix_len,
                    prefix,
                    unescaped[..tail_start].to_vec(),
                )
            } else {
                let trailer = encrypted.len() - SFRAME_TRAILER_BYTES;
                let counter = u32::from_be_bytes([
                    encrypted[trailer],
                    encrypted[trailer + 1],
                    encrypted[trailer + 2],
                    encrypted[trailer + 3],
                ]);
                let kid = encrypted[trailer + 4];
                let prefix_len = usize::from(encrypted[trailer + 5]);
                if prefix_len > encrypted.len() - SFRAME_MIN_FRAME_BYTES {
                    return Err(CompatError::Invalid("sframe prefixLen"));
                }
                let prefix = &encrypted[..prefix_len];
                (
                    counter,
                    kid,
                    prefix_len,
                    prefix,
                    encrypted[prefix_len..trailer].to_vec(),
                )
            };

        let recv_state = self
            .recv
            .get_mut(&kid)
            .ok_or(CompatError::Invalid("sframe kid desconhecido"))?;
        if recv_state.seen.contains(&counter) {
            return Err(CompatError::Replay);
        }
        if let Some(max_counter) = recv_state.max_counter
            && counter.saturating_add(SFRAME_REPLAY_WINDOW) <= max_counter
        {
            return Err(CompatError::Replay);
        }

        let aad = build_sframe_aad(prefix, kid, counter, prefix_len as u8);
        let iv = build_sframe_iv(&recv_state.salt, counter);
        let body_plain = recv_state
            .cipher
            .decrypt(
                Nonce::from_slice(&iv),
                Payload {
                    msg: &cipher_and_tag,
                    aad: &aad,
                },
            )
            .map_err(|_| CompatError::Crypto)?;

        // Commit anti-replay apenas após autenticação AES-GCM bem-sucedida.
        if recv_state.max_counter.is_none_or(|max| counter > max) {
            recv_state.max_counter = Some(counter);
            if let Some(min_retained) = counter.checked_sub(SFRAME_REPLAY_WINDOW) {
                recv_state.seen.retain(|&seen| seen >= min_retained);
            }
        }
        recv_state.seen.insert(counter);

        let mut out = Vec::with_capacity(prefix_len + body_plain.len());
        out.extend_from_slice(prefix);
        out.extend_from_slice(&body_plain);
        Ok(out)
    }
}

/// Verifica se o frame termina com magic SFrame (`SF` ou `SH`).
pub fn looks_like_sframe(data: &[u8]) -> bool {
    data.len() >= SFRAME_MIN_FRAME_BYTES
        && data[data.len() - 2] == SFRAME_MAGIC_0
        && matches!(data[data.len() - 1], SFRAME_MAGIC_1 | SFRAME_MAGIC_H264_1)
}

/// Garante start codes Annex-B de 4 bytes (`00 00 00 01`) no prefixo em claro
/// de H.264 (SPS/PPS/AUD até o cabeçalho do primeiro NAL VCL). O pacoteador
/// RTP (RFC 6184) remove start codes e o depacoteador do receptor sempre
/// reconstitui 4 bytes; sem essa normalização, start codes de 3 bytes no
/// prefixo divergiriam do AAD autenticado pelo SFrame.
pub fn normalize_h264_prefix_start_codes(data: &[u8]) -> Cow<'_, [u8]> {
    if !is_h264_annex_b(data, SFrameMediaKind::Video) {
        return Cow::Borrowed(data);
    }
    let prefix_end = compute_unencrypted_prefix_length(data, SFrameMediaKind::Video, true);
    let prefix = &data[..prefix_end];
    let mut has_three_byte = false;
    let mut pos = 0usize;
    let mut sc_len = annex_b_start_code_len(prefix, 0);
    let mut nals: Vec<(usize, usize)> = Vec::new();
    while sc_len > 0 {
        if sc_len == 3 {
            has_three_byte = true;
        }
        let nal_start = pos + sc_len;
        if nal_start >= prefix.len() {
            break;
        }
        let mut next_pos = None;
        let mut next_sc_len = 0usize;
        let mut i = nal_start + 1;
        while i + 2 < prefix.len() {
            if prefix[i] == 0 && prefix[i + 1] == 0 && prefix[i + 2] == 1 {
                if i > nal_start + 1 && prefix[i - 1] == 0 {
                    next_pos = Some(i - 1);
                    next_sc_len = 4;
                } else {
                    next_pos = Some(i);
                    next_sc_len = 3;
                }
                break;
            }
            i += 1;
        }
        let nal_end = next_pos.unwrap_or(prefix.len());
        nals.push((nal_start, nal_end));
        let Some(found) = next_pos else {
            break;
        };
        pos = found;
        sc_len = next_sc_len;
    }
    if !has_three_byte {
        return Cow::Borrowed(data);
    }
    let mut out = Vec::with_capacity(data.len() + nals.len());
    for (nal_start, nal_end) in nals {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&prefix[nal_start..nal_end]);
    }
    out.extend_from_slice(&data[prefix_end..]);
    Cow::Owned(out)
}

// -------------------------------------------- E2EE_CALL_SIGNAL (DTLS binding)

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallDtlsSignalPayload {
    pub to: String,
    #[serde(rename = "connectionId")]
    pub connection_id: String,
    #[serde(rename = "dtlsFingerprint")]
    pub dtls_fingerprint: String,
    pub signature: String,
    pub timestamp: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

pub fn canonical_call_dtls_sign_string(
    from: &str,
    to: &str,
    connection_id: &str,
    dtls_fingerprint: &str,
    timestamp: i64,
) -> String {
    format!("lira-e2ee-call-dtls-v1|{from}|{to}|{connection_id}|{dtls_fingerprint}|{timestamp}")
}

pub fn sign_call_dtls_signal(
    identity: &Identity,
    from: &str,
    to: &str,
    connection_id: &str,
    dtls_fingerprint: &str,
    kind: &str,
    timestamp: i64,
) -> CallDtlsSignalPayload {
    let canonical =
        canonical_call_dtls_sign_string(from, to, connection_id, dtls_fingerprint, timestamp);
    let signature = identity.sign_b64(canonical.as_bytes());
    CallDtlsSignalPayload {
        to: to.to_string(),
        connection_id: connection_id.to_string(),
        dtls_fingerprint: dtls_fingerprint.to_string(),
        signature,
        timestamp,
        kind: Some(kind.to_string()),
    }
}

pub fn verify_call_dtls_signal(
    from: &str,
    payload: &CallDtlsSignalPayload,
    expected_sender_pub_b64: &str,
    now_ms: i64,
) -> Result<()> {
    if (now_ms - payload.timestamp).abs() > HANDSHAKE_MAX_SKEW_MS {
        return Err(CompatError::Expired);
    }
    let canonical = canonical_call_dtls_sign_string(
        from,
        &payload.to,
        &payload.connection_id,
        &payload.dtls_fingerprint,
        payload.timestamp,
    );
    verify_signature_b64(
        expected_sender_pub_b64,
        &payload.signature,
        canonical.as_bytes(),
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn audio_and_h264_sframe_roundtrip_and_anti_replay() {
        let root_key = [0x42u8; 32];
        let mut alice = SFrameContext::from_root_key(&root_key, "peer-a", "peer-b").unwrap();
        let mut bob = SFrameContext::from_root_key(&root_key, "peer-b", "peer-a").unwrap();

        // Áudio Opus (conferido contra o vetor gerado pelo WebCrypto do Node/Chromium)
        let opus = vec![0xf8, 0xff, 0xfe, 1, 2, 3, 4, 5, 6];
        let enc_audio = alice
            .encrypt_frame(&opus, SFrameMediaKind::Audio, false)
            .unwrap();
        let enc_hex: String = enc_audio.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            enc_hex, "427069000c0d53edb3831575d544b7a7a7060a2b10978b5fcc0000000000005346",
            "SFrame deve coincidir bit-a-bit com o WebCrypto do Lira normal"
        );
        assert!(looks_like_sframe(&enc_audio));
        assert_eq!(&enc_audio[enc_audio.len() - 2..], &[b'S', b'F']);
        assert_eq!(bob.decrypt_frame(&enc_audio).unwrap(), opus);
        // Replay deve ser rejeitado
        assert_eq!(bob.decrypt_frame(&enc_audio), Err(CompatError::Replay));

        // Vídeo H.264 Annex-B (SPS + PPS + IDR com sequência 00 00 01 no payload)
        let mut h264 = Vec::new();
        h264.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2a]);
        h264.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80]);
        h264.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x00, 0x00, 0x01, 0xaa, 0xbb]);
        let enc_h264 = alice
            .encrypt_frame(&h264, SFrameMediaKind::Video, true)
            .unwrap();
        assert!(looks_like_sframe(&enc_h264));
        assert_eq!(&enc_h264[enc_h264.len() - 2..], &[b'S', b'H']);
        // Prefixo SPS+PPS+IDR_header + 1º byte do cabeçalho da fatia preservado em claro
        // para `VideoRtpDepacketizerH264` ver `first_mb_in_slice == 0`.
        let prefix_len = usize::from(enc_h264[enc_h264.len() - 3]);
        assert_eq!(prefix_len, 22);
        assert_eq!(&enc_h264[..prefix_len], &h264[..prefix_len]);
        assert!(
            !enc_h264[prefix_len..enc_h264.len() - 2]
                .windows(3)
                .any(|w| w == [0, 0, 0] || w == [0, 0, 1])
        );
        assert_eq!(bob.decrypt_frame(&enc_h264).unwrap(), h264);

        // P-frame sem AUD preserva `[00 00 00 01 61 e0]` (6 bytes) no prefixo em claro.
        let p_frame = vec![0, 0, 0, 1, 0x61, 0xe0, 0x00, 0x7e, 0x40, 0x87, 0x80];
        let enc_p = alice
            .encrypt_frame(&p_frame, SFrameMediaKind::Video, false)
            .unwrap();
        let p_prefix_len = usize::from(enc_p[enc_p.len() - 3]);
        assert_eq!(p_prefix_len, 6);
        assert_eq!(&enc_p[..p_prefix_len], &p_frame[..6]);
        assert_eq!(bob.decrypt_frame(&enc_p).unwrap(), p_frame);

        // Normalização de start codes de 3 bytes no prefixo H.264 para 4 bytes
        let three_byte = [
            0, 0, 1, 0x67, 0x64, 0x00, 0x2a, // SPS (3-byte SC)
            0, 0, 1, 0x68, 0xee, 0x3c, 0x80, // PPS (3-byte SC)
            0, 0, 1, 0x65, 0x88, 0xaa, // IDR (3-byte SC)
        ];
        let normalized = normalize_h264_prefix_start_codes(&three_byte);
        assert_eq!(
            &*normalized,
            &[
                0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2a, //
                0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80, //
                0, 0, 0, 1, 0x65, 0x88, 0xaa,
            ]
        );
    }

    #[test]
    fn call_dtls_signal_sign_and_verify() {
        let id = Identity::from_scalar_bytes(&[7u8; 32]).unwrap();
        let now = 1_765_000_000_000;
        let signal = sign_call_dtls_signal(
            &id,
            "peer-a",
            "peer-b",
            "mc_1234",
            "sha-256:aa:bb:cc",
            "main",
            now,
        );
        verify_call_dtls_signal("peer-a", &signal, &id.public_key_b64(), now + 1_000).unwrap();
        assert_eq!(
            verify_call_dtls_signal("peer-a", &signal, &id.public_key_b64(), now + 400_000),
            Err(CompatError::Expired)
        );
    }
}
