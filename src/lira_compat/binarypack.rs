//! Codec compatível com `peerjs-js-binarypack` e chunking do PeerJS (`serialization: "binary"`).
//!
//! O modo `json` do PeerJS recusa mensagens com 16.300 bytes ou mais, impedindo
//! que `MAP_SYNC` chegue ao cliente nativo. O modo `binary` usa BinaryPack
//! (semelhante ao MessagePack, mas com prefixos próprios para strings e raw) e
//! fragmenta payloads maiores que `PEERJS_CHUNKED_MTU` em pacotes
//! `{ __peerData, n, total, data }`.
//!
//! Segurança / PC fraco:
//! - Toda decodificação impõe limites duros de profundidade, tamanho e itens;
//! - Mensagens pesadas não usadas pelo cliente leve (`CUSTOM_ASSETS_SYNC`,
//!   `INDIVIDUAL_LIBRARY`, etc.) são ignoradas sem alocar árvore JSON;
//! - Em `MAP_SYNC`, apenas metadados de voz (`zones`, casas em `furniture` e
//!   `houseInteriors.{name, zones}`) são materializados; grades `floors`/`walls`
//!   são puladas diretamente no fluxo binário.

use std::collections::BTreeMap;
use std::fmt;
use std::time::{Duration, Instant};

use serde_json::{Map, Number, Value};

/// Teto por chunk do PeerJS (`util.chunkedMTU`).
pub const PEERJS_CHUNKED_MTU: usize = 16_300;
/// Limite de um payload reconstruído a partir de chunks (48 MiB, comporta anexos inline de 15 MiB cifrados).
pub const MAX_REASSEMBLED_BYTES: usize = 48 * 1024 * 1024;
/// Limite de chunks por mensagem reconstruída.
pub const MAX_CHUNKS_PER_MESSAGE: usize = 3200;
/// Limite de transferências chunked simultâneas em andamento.
pub const MAX_INFLIGHT_MESSAGES: usize = 8;
/// Limite de chunks de saída (comporta anexos inline de até 15 MiB cifrados).
pub const MAX_OUTGOING_CHUNKS: usize = 3200;
/// Limite de profundidade de aninhamento na decodificação.
const MAX_DEPTH: usize = 32;
/// Limite de elementos materializados em mensagens JSON comuns.
const MAX_JSON_ITEMS: usize = 65_536;
/// Limite de entradas de zonas/casas materializadas em um `MAP_SYNC`.
const MAX_MAP_ENTRIES: usize = 4_096;
/// Tempo máximo para manter uma transferência incompleta em memória.
const CHUNK_TTL: Duration = Duration::from_secs(30);
/// Limite de inteiros seguros no JavaScript (`Number.MAX_SAFE_INTEGER`).
const MAX_JS_SAFE_INT_F64: f64 = 9_007_199_254_740_991.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinaryPackError {
    UnexpectedEof,
    InvalidTag(u8),
    InvalidUtf8,
    InvalidLength,
    DepthExceeded,
    LimitExceeded,
    NotAnObject,
}

impl fmt::Display for BinaryPackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedEof => write!(f, "fim inesperado no payload BinaryPack"),
            Self::InvalidTag(tag) => write!(f, "tag BinaryPack inválida: 0x{tag:02x}"),
            Self::InvalidUtf8 => write!(f, "string UTF-8 inválida em BinaryPack"),
            Self::InvalidLength => write!(f, "comprimento inválido em BinaryPack"),
            Self::DepthExceeded => write!(f, "profundidade máxima excedida em BinaryPack"),
            Self::LimitExceeded => write!(f, "limite de itens/tamanho excedido em BinaryPack"),
            Self::NotAnObject => write!(f, "mensagem BinaryPack não é um objeto"),
        }
    }
}

impl std::error::Error for BinaryPackError {}

/// Um fragmento `{ __peerData, n, total, data }` enviado pelo PeerJS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerChunk {
    pub id: u64,
    pub index: usize,
    pub total: usize,
    pub data: Vec<u8>,
}

/// Classificação rápida de um datagrama recebido no data channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IncomingFrame {
    /// Pacote de encerramento `{ __peerData: { type: "close" } }`.
    Close,
    /// Fragmento de uma mensagem grande.
    Chunk(PeerChunk),
    /// Mensagem completa em um único frame.
    Message,
}

// ------------------------------------------------------------------ Encoder

/// Serializa um [`serde_json::Value`] no formato `peerjs-js-binarypack`.
pub fn pack_value(value: &Value) -> Result<Vec<u8>, BinaryPackError> {
    let mut out = Vec::with_capacity(256);
    encode_value(value, &mut out, 0)?;
    Ok(out)
}

/// Serializa um [`serde_json::Value`] em um ou mais frames BinaryPack prontos
/// para o data channel do PeerJS (fragmentando acima de `PEERJS_CHUNKED_MTU`).
pub fn encode_frames(
    value: &Value,
    mut next_data_id: impl FnMut() -> u32,
) -> Result<Vec<Vec<u8>>, BinaryPackError> {
    let blob = pack_value(value)?;
    if blob.len() <= PEERJS_CHUNKED_MTU {
        return Ok(vec![blob]);
    }
    let total = blob.len().div_ceil(PEERJS_CHUNKED_MTU);
    if total > MAX_OUTGOING_CHUNKS {
        return Err(BinaryPackError::LimitExceeded);
    }
    let id = next_data_id().max(1);
    let mut frames = Vec::with_capacity(total);
    for (index, slice) in blob.chunks(PEERJS_CHUNKED_MTU).enumerate() {
        frames.push(pack_chunk(id, index as u32, total as u32, slice)?);
    }
    Ok(frames)
}

/// Serializa um pacote de chunk `{ __peerData, n, data, total }` no formato PeerJS.
pub fn pack_chunk(
    id: u32,
    index: u32,
    total: u32,
    data: &[u8],
) -> Result<Vec<u8>, BinaryPackError> {
    let mut out = Vec::with_capacity(data.len() + 48);
    out.push(0x84); // fixmap(4)
    encode_str("__peerData", &mut out)?;
    encode_i64(i64::from(id), &mut out);
    encode_str("n", &mut out)?;
    encode_i64(i64::from(index), &mut out);
    encode_str("data", &mut out)?;
    encode_raw(data, &mut out)?;
    encode_str("total", &mut out)?;
    encode_i64(i64::from(total), &mut out);
    Ok(out)
}

fn encode_value(value: &Value, out: &mut Vec<u8>, depth: usize) -> Result<(), BinaryPackError> {
    if depth > MAX_DEPTH {
        return Err(BinaryPackError::DepthExceeded);
    }
    match value {
        Value::Null => out.push(0xc0),
        Value::Bool(false) => out.push(0xc2),
        Value::Bool(true) => out.push(0xc3),
        Value::Number(num) => encode_number(num, out),
        Value::String(s) => encode_str(s, out)?,
        Value::Array(items) => {
            encode_array_len(items.len(), out)?;
            for item in items {
                encode_value(item, out, depth + 1)?;
            }
        }
        Value::Object(map) => {
            encode_map_len(map.len(), out)?;
            for (k, v) in map {
                encode_str(k, out)?;
                encode_value(v, out, depth + 1)?;
            }
        }
    }
    Ok(())
}

fn encode_number(num: &Number, out: &mut Vec<u8>) {
    if let Some(i) = num.as_i64() {
        encode_i64(i, out);
    } else if let Some(u) = num.as_u64() {
        out.push(0xcf);
        out.extend_from_slice(&u.to_be_bytes());
    } else if let Some(f) = num.as_f64() {
        // `peerjs-js-binarypack` tem um bug em `unpack_double` para 0.0
        // (retorna subnormal > 0). O `Packer` JS sempre empacota floats de
        // valor inteiro (ex.: 0.0, 34.0) como inteiros; fazemos o mesmo.
        if f.is_finite()
            && f.fract() == 0.0
            && (-MAX_JS_SAFE_INT_F64..=MAX_JS_SAFE_INT_F64).contains(&f)
        {
            encode_i64(f as i64, out);
        } else if f.is_finite() {
            out.push(0xcb);
            out.extend_from_slice(&f.to_be_bytes());
        } else {
            out.push(0xc0);
        }
    } else {
        out.push(0xc0);
    }
}

fn encode_i64(num: i64, out: &mut Vec<u8>) {
    if (-0x20..=0x7f).contains(&num) {
        out.push(num as i8 as u8);
    } else if (0x00..=0xff).contains(&num) {
        out.push(0xcc);
        out.push(num as u8);
    } else if (-0x80..=0x7f).contains(&num) {
        out.push(0xd0);
        out.push(num as i8 as u8);
    } else if (0x0000..=0xffff).contains(&num) {
        out.push(0xcd);
        out.extend_from_slice(&(num as u16).to_be_bytes());
    } else if (-0x8000..=0x7fff).contains(&num) {
        out.push(0xd1);
        out.extend_from_slice(&(num as i16).to_be_bytes());
    } else if (0x0000_0000..=0xffff_ffff).contains(&num) {
        out.push(0xce);
        out.extend_from_slice(&(num as u32).to_be_bytes());
    } else if (-0x8000_0000..=0x7fff_ffff).contains(&num) {
        out.push(0xd2);
        out.extend_from_slice(&(num as i32).to_be_bytes());
    } else {
        out.push(0xd3);
        out.extend_from_slice(&num.to_be_bytes());
    }
}

fn encode_str(s: &str, out: &mut Vec<u8>) -> Result<(), BinaryPackError> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    if len <= 0x0f {
        out.push(0xb0 | (len as u8));
    } else if len <= 0xffff {
        out.push(0xd8);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else if let Ok(len32) = u32::try_from(len) {
        out.push(0xd9);
        out.extend_from_slice(&len32.to_be_bytes());
    } else {
        return Err(BinaryPackError::InvalidLength);
    }
    out.extend_from_slice(bytes);
    Ok(())
}

fn encode_raw(bytes: &[u8], out: &mut Vec<u8>) -> Result<(), BinaryPackError> {
    let len = bytes.len();
    if len <= 0x0f {
        out.push(0xa0 | (len as u8));
    } else if len <= 0xffff {
        out.push(0xda);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else if let Ok(len32) = u32::try_from(len) {
        out.push(0xdb);
        out.extend_from_slice(&len32.to_be_bytes());
    } else {
        return Err(BinaryPackError::InvalidLength);
    }
    out.extend_from_slice(bytes);
    Ok(())
}

fn encode_array_len(len: usize, out: &mut Vec<u8>) -> Result<(), BinaryPackError> {
    if len <= 0x0f {
        out.push(0x90 | (len as u8));
    } else if len <= 0xffff {
        out.push(0xdc);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else if let Ok(len32) = u32::try_from(len) {
        out.push(0xdd);
        out.extend_from_slice(&len32.to_be_bytes());
    } else {
        return Err(BinaryPackError::InvalidLength);
    }
    Ok(())
}

fn encode_map_len(len: usize, out: &mut Vec<u8>) -> Result<(), BinaryPackError> {
    if len <= 0x0f {
        out.push(0x80 | (len as u8));
    } else if len <= 0xffff {
        out.push(0xde);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else if let Ok(len32) = u32::try_from(len) {
        out.push(0xdf);
        out.extend_from_slice(&len32.to_be_bytes());
    } else {
        return Err(BinaryPackError::InvalidLength);
    }
    Ok(())
}

// ------------------------------------------------------------------ Decoder

struct Decoder<'a> {
    data: &'a [u8],
    pos: usize,
    items: usize,
}

impl<'a> Decoder<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            items: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    fn read_u8(&mut self) -> Result<u8, BinaryPackError> {
        let byte = *self
            .data
            .get(self.pos)
            .ok_or(BinaryPackError::UnexpectedEof)?;
        self.pos += 1;
        Ok(byte)
    }

    fn read_slice(&mut self, len: usize) -> Result<&'a [u8], BinaryPackError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or(BinaryPackError::InvalidLength)?;
        if end > self.data.len() {
            return Err(BinaryPackError::UnexpectedEof);
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u16(&mut self) -> Result<u16, BinaryPackError> {
        let b = self.read_slice(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn read_u32(&mut self) -> Result<u32, BinaryPackError> {
        let b = self.read_slice(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, BinaryPackError> {
        let b = self.read_slice(8)?;
        Ok(u64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_str(&mut self) -> Result<&'a str, BinaryPackError> {
        let tag = self.read_u8()?;
        let len = match tag {
            0xb0..=0xbf => usize::from(tag ^ 0xb0),
            0xd8 => usize::from(self.read_u16()?),
            0xd9 => {
                usize::try_from(self.read_u32()?).map_err(|_| BinaryPackError::InvalidLength)?
            }
            _ => return Err(BinaryPackError::InvalidTag(tag)),
        };
        let bytes = self.read_slice(len)?;
        std::str::from_utf8(bytes).map_err(|_| BinaryPackError::InvalidUtf8)
    }

    fn read_raw(&mut self) -> Result<&'a [u8], BinaryPackError> {
        let tag = self.read_u8()?;
        let len = match tag {
            0xa0..=0xaf => usize::from(tag ^ 0xa0),
            0xda => usize::from(self.read_u16()?),
            0xdb => {
                usize::try_from(self.read_u32()?).map_err(|_| BinaryPackError::InvalidLength)?
            }
            _ => return Err(BinaryPackError::InvalidTag(tag)),
        };
        self.read_slice(len)
    }

    fn read_map_len(&mut self) -> Result<usize, BinaryPackError> {
        let tag = self.read_u8()?;
        match tag {
            0x80..=0x8f => Ok(usize::from(tag ^ 0x80)),
            0xde => Ok(usize::from(self.read_u16()?)),
            0xdf => usize::try_from(self.read_u32()?).map_err(|_| BinaryPackError::InvalidLength),
            _ => Err(BinaryPackError::NotAnObject),
        }
    }

    fn read_array_len(&mut self) -> Result<usize, BinaryPackError> {
        let tag = self.read_u8()?;
        match tag {
            0x90..=0x9f => Ok(usize::from(tag ^ 0x90)),
            0xdc => Ok(usize::from(self.read_u16()?)),
            0xdd => usize::try_from(self.read_u32()?).map_err(|_| BinaryPackError::InvalidLength),
            _ => Err(BinaryPackError::InvalidTag(tag)),
        }
    }

    fn read_non_negative_int(&mut self) -> Result<u64, BinaryPackError> {
        let tag = self.read_u8()?;
        match tag {
            0x00..=0x7f => Ok(u64::from(tag)),
            0xcc => Ok(u64::from(self.read_u8()?)),
            0xcd => Ok(u64::from(self.read_u16()?)),
            0xce => Ok(u64::from(self.read_u32()?)),
            0xcf => self.read_u64(),
            0xd0 => {
                u64::try_from(self.read_u8()? as i8).map_err(|_| BinaryPackError::InvalidLength)
            }
            0xd1 => {
                u64::try_from(self.read_u16()? as i16).map_err(|_| BinaryPackError::InvalidLength)
            }
            0xd2 => {
                u64::try_from(self.read_u32()? as i32).map_err(|_| BinaryPackError::InvalidLength)
            }
            0xd3 => {
                u64::try_from(self.read_u64()? as i64).map_err(|_| BinaryPackError::InvalidLength)
            }
            _ => Err(BinaryPackError::InvalidTag(tag)),
        }
    }

    fn bump_items(&mut self) -> Result<(), BinaryPackError> {
        self.items += 1;
        if self.items > MAX_JSON_ITEMS {
            return Err(BinaryPackError::LimitExceeded);
        }
        Ok(())
    }

    /// Avança o cursor sobre um valor BinaryPack sem alocar nada na heap.
    fn skip_value(&mut self, depth: usize) -> Result<(), BinaryPackError> {
        if depth > MAX_DEPTH {
            return Err(BinaryPackError::DepthExceeded);
        }
        let tag = self.read_u8()?;
        match tag {
            0x00..=0x7f | 0xc0..=0xc3 | 0xd4..=0xd7 | 0xe0..=0xff => Ok(()),
            0xa0..=0xaf => {
                let _ = self.read_slice(usize::from(tag ^ 0xa0))?;
                Ok(())
            }
            0xb0..=0xbf => {
                let _ = self.read_slice(usize::from(tag ^ 0xb0))?;
                Ok(())
            }
            0x90..=0x9f => {
                for _ in 0..usize::from(tag ^ 0x90) {
                    self.skip_value(depth + 1)?;
                }
                Ok(())
            }
            0x80..=0x8f => {
                for _ in 0..usize::from(tag ^ 0x80) {
                    self.skip_value(depth + 1)?;
                    self.skip_value(depth + 1)?;
                }
                Ok(())
            }
            0xcc | 0xd0 => {
                let _ = self.read_slice(1)?;
                Ok(())
            }
            0xcd | 0xd1 => {
                let _ = self.read_slice(2)?;
                Ok(())
            }
            0xca | 0xce | 0xd2 => {
                let _ = self.read_slice(4)?;
                Ok(())
            }
            0xcb | 0xcf | 0xd3 => {
                let _ = self.read_slice(8)?;
                Ok(())
            }
            0xd8 | 0xda => {
                let len = usize::from(self.read_u16()?);
                let _ = self.read_slice(len)?;
                Ok(())
            }
            0xd9 | 0xdb => {
                let len = usize::try_from(self.read_u32()?)
                    .map_err(|_| BinaryPackError::InvalidLength)?;
                let _ = self.read_slice(len)?;
                Ok(())
            }
            0xdc => {
                let len = usize::from(self.read_u16()?);
                for _ in 0..len {
                    self.skip_value(depth + 1)?;
                }
                Ok(())
            }
            0xdd => {
                let len = usize::try_from(self.read_u32()?)
                    .map_err(|_| BinaryPackError::InvalidLength)?;
                for _ in 0..len {
                    self.skip_value(depth + 1)?;
                }
                Ok(())
            }
            0xde => {
                let len = usize::from(self.read_u16()?);
                for _ in 0..len {
                    self.skip_value(depth + 1)?;
                    self.skip_value(depth + 1)?;
                }
                Ok(())
            }
            0xdf => {
                let len = usize::try_from(self.read_u32()?)
                    .map_err(|_| BinaryPackError::InvalidLength)?;
                for _ in 0..len {
                    self.skip_value(depth + 1)?;
                    self.skip_value(depth + 1)?;
                }
                Ok(())
            }
            _ => Err(BinaryPackError::InvalidTag(tag)),
        }
    }

    fn decode_value(&mut self, depth: usize) -> Result<Value, BinaryPackError> {
        if depth > MAX_DEPTH {
            return Err(BinaryPackError::DepthExceeded);
        }
        self.bump_items()?;
        let tag = self.read_u8()?;
        match tag {
            0x00..=0x7f => Ok(Value::Number(Number::from(tag))),
            0xe0..=0xff => Ok(Value::Number(Number::from(tag as i8))),
            0xa0..=0xaf => {
                // Blobs binários fora de chunks (ex.: atlas) não viram arrays gigantes de números.
                let _ = self.read_slice(usize::from(tag ^ 0xa0))?;
                Ok(Value::Null)
            }
            0xb0..=0xbf => {
                let bytes = self.read_slice(usize::from(tag ^ 0xb0))?;
                let s = std::str::from_utf8(bytes).map_err(|_| BinaryPackError::InvalidUtf8)?;
                Ok(Value::String(s.to_owned()))
            }
            0x90..=0x9f => self.decode_array_body(usize::from(tag ^ 0x90), depth),
            0x80..=0x8f => self.decode_map_body(usize::from(tag ^ 0x80), depth),
            0xc0 | 0xc1 | 0xd4..=0xd7 => Ok(Value::Null),
            0xc2 => Ok(Value::Bool(false)),
            0xc3 => Ok(Value::Bool(true)),
            0xca => {
                let b = self.read_slice(4)?;
                let v = f64::from(f32::from_be_bytes([b[0], b[1], b[2], b[3]]));
                Ok(Number::from_f64(v).map_or(Value::Null, Value::Number))
            }
            0xcb => {
                let b = self.read_slice(8)?;
                let v = f64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
                Ok(Number::from_f64(v).map_or(Value::Null, Value::Number))
            }
            0xcc => Ok(Value::Number(Number::from(self.read_u8()?))),
            0xcd => Ok(Value::Number(Number::from(self.read_u16()?))),
            0xce => Ok(Value::Number(Number::from(self.read_u32()?))),
            0xcf => Ok(Value::Number(Number::from(self.read_u64()?))),
            0xd0 => Ok(Value::Number(Number::from(self.read_u8()? as i8))),
            0xd1 => Ok(Value::Number(Number::from(self.read_u16()? as i16))),
            0xd2 => Ok(Value::Number(Number::from(self.read_u32()? as i32))),
            0xd3 => Ok(Value::Number(Number::from(self.read_u64()? as i64))),
            0xd8 => {
                let len = usize::from(self.read_u16()?);
                let bytes = self.read_slice(len)?;
                let s = std::str::from_utf8(bytes).map_err(|_| BinaryPackError::InvalidUtf8)?;
                Ok(Value::String(s.to_owned()))
            }
            0xd9 => {
                let len = usize::try_from(self.read_u32()?)
                    .map_err(|_| BinaryPackError::InvalidLength)?;
                let bytes = self.read_slice(len)?;
                let s = std::str::from_utf8(bytes).map_err(|_| BinaryPackError::InvalidUtf8)?;
                Ok(Value::String(s.to_owned()))
            }
            0xda => {
                let len = usize::from(self.read_u16()?);
                let _ = self.read_slice(len)?;
                Ok(Value::Null)
            }
            0xdb => {
                let len = usize::try_from(self.read_u32()?)
                    .map_err(|_| BinaryPackError::InvalidLength)?;
                let _ = self.read_slice(len)?;
                Ok(Value::Null)
            }
            0xdc => {
                let len = usize::from(self.read_u16()?);
                self.decode_array_body(len, depth)
            }
            0xdd => {
                let len = usize::try_from(self.read_u32()?)
                    .map_err(|_| BinaryPackError::InvalidLength)?;
                self.decode_array_body(len, depth)
            }
            0xde => {
                let len = usize::from(self.read_u16()?);
                self.decode_map_body(len, depth)
            }
            0xdf => {
                let len = usize::try_from(self.read_u32()?)
                    .map_err(|_| BinaryPackError::InvalidLength)?;
                self.decode_map_body(len, depth)
            }
            _ => Err(BinaryPackError::InvalidTag(tag)),
        }
    }

    fn decode_array_body(&mut self, len: usize, depth: usize) -> Result<Value, BinaryPackError> {
        if len > MAX_JSON_ITEMS {
            return Err(BinaryPackError::LimitExceeded);
        }
        let mut out = Vec::with_capacity(len.min(64));
        for _ in 0..len {
            out.push(self.decode_value(depth + 1)?);
        }
        Ok(Value::Array(out))
    }

    fn decode_map_body(&mut self, len: usize, depth: usize) -> Result<Value, BinaryPackError> {
        if len > MAX_JSON_ITEMS {
            return Err(BinaryPackError::LimitExceeded);
        }
        let mut map = Map::with_capacity(len.min(32));
        for _ in 0..len {
            let key = self.read_str()?.to_owned();
            let val = self.decode_value(depth + 1)?;
            map.insert(key, val);
        }
        Ok(Value::Object(map))
    }

    /// Extrai apenas a string de `"type"` no objeto raiz sem alocar o restante.
    fn peek_root_type(&mut self) -> Result<Option<&'a str>, BinaryPackError> {
        let len = self.read_map_len()?;
        for _ in 0..len {
            let key = self.read_str()?;
            if key == "type" {
                if matches!(self.peek(), Some(0xb0..=0xbf | 0xd8 | 0xd9)) {
                    return Ok(Some(self.read_str()?));
                }
                return Ok(None);
            }
            self.skip_value(1)?;
        }
        Ok(None)
    }

    /// Decodifica um `MAP_SYNC` preservando apenas os campos necessários para
    /// listar zonas e casas de voz (`zones`, casas em `furniture` e
    /// `houseInteriors.{name, zones}`). Grades `floors`/`walls` são puladas.
    fn decode_map_sync(&mut self) -> Result<Value, BinaryPackError> {
        let len = self.read_map_len()?;
        let mut root = Map::new();
        for _ in 0..len {
            let key = self.read_str()?;
            match key {
                "type" | "senderId" => {
                    if matches!(self.peek(), Some(0xb0..=0xbf | 0xd8 | 0xd9)) {
                        root.insert(key.to_owned(), Value::String(self.read_str()?.to_owned()));
                    } else {
                        self.skip_value(1)?;
                    }
                }
                "payload" => {
                    let payload = self.decode_map_sync_payload()?;
                    root.insert("payload".to_owned(), payload);
                }
                _ => self.skip_value(1)?,
            }
        }
        Ok(Value::Object(root))
    }

    fn decode_map_sync_payload(&mut self) -> Result<Value, BinaryPackError> {
        if !matches!(self.peek(), Some(0x80..=0x8f | 0xde | 0xdf)) {
            self.skip_value(1)?;
            return Ok(Value::Null);
        }
        let len = self.read_map_len()?;
        let mut payload = Map::new();
        for _ in 0..len {
            let key = self.read_str()?;
            if key == "mapData" {
                let map_data = self.decode_map_data_summary()?;
                payload.insert("mapData".to_owned(), map_data);
            } else {
                self.skip_value(2)?;
            }
        }
        Ok(Value::Object(payload))
    }

    fn decode_map_data_summary(&mut self) -> Result<Value, BinaryPackError> {
        if !matches!(self.peek(), Some(0x80..=0x8f | 0xde | 0xdf)) {
            self.skip_value(2)?;
            return Ok(Value::Null);
        }
        let len = self.read_map_len()?;
        let mut map = Map::new();
        for _ in 0..len {
            let key = self.read_str()?;
            match key {
                "zones" => {
                    let zones = self.decode_zone_list(3)?;
                    map.insert("zones".to_owned(), Value::Array(zones));
                }
                "furniture" => {
                    let houses = self.decode_house_furniture(3)?;
                    map.insert("furniture".to_owned(), Value::Array(houses));
                }
                "houseInteriors" => {
                    let interiors = self.decode_house_interiors(3)?;
                    map.insert("houseInteriors".to_owned(), Value::Object(interiors));
                }
                _ => self.skip_value(3)?,
            }
        }
        Ok(Value::Object(map))
    }

    fn decode_zone_list(&mut self, depth: usize) -> Result<Vec<Value>, BinaryPackError> {
        if !matches!(self.peek(), Some(0x90..=0x9f | 0xdc | 0xdd)) {
            self.skip_value(depth)?;
            return Ok(Vec::new());
        }
        let len = self.read_array_len()?;
        let mut zones = Vec::new();
        for _ in 0..len {
            if !matches!(self.peek(), Some(0x80..=0x8f | 0xde | 0xdf)) {
                self.skip_value(depth + 1)?;
                continue;
            }
            let fields = self.read_map_len()?;
            let mut zone = Map::new();
            for _ in 0..fields {
                let k = self.read_str()?;
                match k {
                    "id" | "name" => {
                        if matches!(self.peek(), Some(0xb0..=0xbf | 0xd8 | 0xd9)) {
                            zone.insert(k.to_owned(), Value::String(self.read_str()?.to_owned()));
                        } else {
                            self.skip_value(depth + 2)?;
                        }
                    }
                    "isLocked" => match self.peek() {
                        Some(0xc2) => {
                            let _ = self.read_u8()?;
                            zone.insert("isLocked".to_owned(), Value::Bool(false));
                        }
                        Some(0xc3) => {
                            let _ = self.read_u8()?;
                            zone.insert("isLocked".to_owned(), Value::Bool(true));
                        }
                        _ => self.skip_value(depth + 2)?,
                    },
                    _ => self.skip_value(depth + 2)?,
                }
            }
            if zones.len() < MAX_MAP_ENTRIES && zone.contains_key("id") {
                zones.push(Value::Object(zone));
            }
        }
        Ok(zones)
    }

    fn decode_house_furniture(&mut self, depth: usize) -> Result<Vec<Value>, BinaryPackError> {
        if !matches!(self.peek(), Some(0x90..=0x9f | 0xdc | 0xdd)) {
            self.skip_value(depth)?;
            return Ok(Vec::new());
        }
        let len = self.read_array_len()?;
        let mut houses = Vec::new();
        for _ in 0..len {
            if !matches!(self.peek(), Some(0x80..=0x8f | 0xde | 0xdf)) {
                self.skip_value(depth + 1)?;
                continue;
            }
            let fields = self.read_map_len()?;
            let mut item = Map::new();
            for _ in 0..fields {
                let k = self.read_str()?;
                match k {
                    "id" | "houseName" | "houseOwnerId" => {
                        if matches!(self.peek(), Some(0xb0..=0xbf | 0xd8 | 0xd9)) {
                            item.insert(k.to_owned(), Value::String(self.read_str()?.to_owned()));
                        } else {
                            self.skip_value(depth + 2)?;
                        }
                    }
                    _ => self.skip_value(depth + 2)?,
                }
            }
            if houses.len() < MAX_MAP_ENTRIES
                && item.contains_key("id")
                && (item.contains_key("houseName") || item.contains_key("houseOwnerId"))
            {
                houses.push(Value::Object(item));
            }
        }
        Ok(houses)
    }

    fn decode_house_interiors(
        &mut self,
        depth: usize,
    ) -> Result<Map<String, Value>, BinaryPackError> {
        if !matches!(self.peek(), Some(0x80..=0x8f | 0xde | 0xdf)) {
            self.skip_value(depth)?;
            return Ok(Map::new());
        }
        let len = self.read_map_len()?;
        let mut interiors = Map::new();
        for _ in 0..len {
            let house_id = self.read_str()?;
            if !matches!(self.peek(), Some(0x80..=0x8f | 0xde | 0xdf)) {
                self.skip_value(depth + 1)?;
                continue;
            }
            let fields = self.read_map_len()?;
            let mut interior = Map::new();
            for _ in 0..fields {
                let k = self.read_str()?;
                match k {
                    "name" => {
                        if matches!(self.peek(), Some(0xb0..=0xbf | 0xd8 | 0xd9)) {
                            interior.insert(
                                "name".to_owned(),
                                Value::String(self.read_str()?.to_owned()),
                            );
                        } else {
                            self.skip_value(depth + 2)?;
                        }
                    }
                    "zones" => {
                        let zones = self.decode_zone_list(depth + 2)?;
                        interior.insert("zones".to_owned(), Value::Array(zones));
                    }
                    _ => self.skip_value(depth + 2)?,
                }
            }
            if interiors.len() < MAX_MAP_ENTRIES {
                interiors.insert(house_id.to_owned(), Value::Object(interior));
            }
        }
        Ok(interiors)
    }
}

/// Decodifica qualquer valor BinaryPack em [`serde_json::Value`].
pub fn unpack_value(bytes: &[u8]) -> Result<Value, BinaryPackError> {
    let mut decoder = Decoder::new(bytes);
    decoder.decode_value(0)
}

/// Classifica um datagrama BinaryPack recebido no data channel sem decodificar
/// o corpo de mensagens normais (detecta `__peerData` de chunk ou close).
pub fn classify_frame(bytes: &[u8]) -> Result<IncomingFrame, BinaryPackError> {
    let mut decoder = Decoder::new(bytes);
    let len = decoder.read_map_len()?;
    let mut peer_data_id: Option<u64> = None;
    let mut is_close = false;
    let mut index: Option<usize> = None;
    let mut total: Option<usize> = None;
    let mut chunk_data: Option<Vec<u8>> = None;

    for _ in 0..len {
        let key = decoder.read_str()?;
        match key {
            "__peerData" => match decoder.peek() {
                Some(0x80..=0x8f | 0xde | 0xdf) => {
                    let sub_len = decoder.read_map_len()?;
                    for _ in 0..sub_len {
                        let sub_key = decoder.read_str()?;
                        if sub_key == "type"
                            && matches!(decoder.peek(), Some(0xb0..=0xbf | 0xd8 | 0xd9))
                            && decoder.read_str()? == "close"
                        {
                            is_close = true;
                        } else {
                            decoder.skip_value(2)?;
                        }
                    }
                }
                _ => {
                    peer_data_id = Some(decoder.read_non_negative_int()?);
                }
            },
            "n" if peer_data_id.is_some() || index.is_none() => {
                if matches!(decoder.peek(), Some(0x00..=0x7f | 0xcc..=0xd3)) {
                    let v = decoder.read_non_negative_int()?;
                    index = usize::try_from(v).ok();
                } else {
                    decoder.skip_value(1)?;
                }
            }
            "total" if peer_data_id.is_some() || total.is_none() => {
                if matches!(decoder.peek(), Some(0x00..=0x7f | 0xcc..=0xd3)) {
                    let v = decoder.read_non_negative_int()?;
                    total = usize::try_from(v).ok();
                } else {
                    decoder.skip_value(1)?;
                }
            }
            "data" if matches!(decoder.peek(), Some(0xa0..=0xaf | 0xda | 0xdb)) => {
                chunk_data = Some(decoder.read_raw()?.to_vec());
            }
            _ => decoder.skip_value(1)?,
        }
    }

    if is_close {
        return Ok(IncomingFrame::Close);
    }
    if let (Some(id), Some(index), Some(total), Some(data)) =
        (peer_data_id, index, total, chunk_data)
    {
        return Ok(IncomingFrame::Chunk(PeerChunk {
            id,
            index,
            total,
            data,
        }));
    }
    if peer_data_id.is_some() {
        return Err(BinaryPackError::InvalidLength);
    }
    Ok(IncomingFrame::Message)
}

fn is_ignored_bulk_type(kind: &str) -> bool {
    matches!(
        kind,
        "CUSTOM_ASSETS_SYNC"
            | "CUSTOM_ASSET_ADD_OR_UPDATE"
            | "CUSTOM_ASSET_DELETE"
            | "INDIVIDUAL_LIBRARY"
            | "WHITEBOARD_STATE"
            | "WHITEBOARD_DELTA"
            | "WHITEBOARD_POINTER"
            | "WHITEBOARD_SNAPSHOT"
    )
}

/// Decodifica uma mensagem de rede completa (single-frame ou já remontada de
/// chunks), ignorando tipos pesados sem uso pelo Clean e filtrando `MAP_SYNC`.
pub fn decode_network_message(bytes: &[u8]) -> Result<Option<Value>, BinaryPackError> {
    let mut peek = Decoder::new(bytes);
    let kind = peek.peek_root_type()?;
    if let Some(kind) = kind {
        if is_ignored_bulk_type(kind) {
            return Ok(None);
        }
        if kind == "MAP_SYNC" {
            let mut decoder = Decoder::new(bytes);
            return Ok(Some(decoder.decode_map_sync()?));
        }
    }
    let mut decoder = Decoder::new(bytes);
    Ok(Some(decoder.decode_value(0)?))
}

// ----------------------------------------------------------- ChunkAssembler

struct InflightTransfer {
    chunks: Vec<Option<Vec<u8>>>,
    received: usize,
    total_bytes: usize,
    started: Instant,
}

/// Remonta mensagens fragmentadas pelo PeerJS (`{ __peerData, n, total, data }`)
/// com limites rígidos de memória e expiração para PC fraco.
#[derive(Default)]
pub struct ChunkAssembler {
    inflight: BTreeMap<u64, InflightTransfer>,
}

impl ChunkAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Recebe um fragmento; devolve o payload concatenado quando todos os
    /// `total` pedaços chegam. Fragmentos inválidos ou acima dos limites são
    /// descartados sem interromper o canal.
    pub fn push(&mut self, chunk: PeerChunk) -> Option<Vec<u8>> {
        if chunk.total == 0
            || chunk.total > MAX_CHUNKS_PER_MESSAGE
            || chunk.index >= chunk.total
            || chunk.data.len() > 64 * 1024
        {
            self.inflight.remove(&chunk.id);
            return None;
        }
        let now = Instant::now();
        self.inflight
            .retain(|_, entry| now.duration_since(entry.started) < CHUNK_TTL);

        if !self.inflight.contains_key(&chunk.id) {
            if self.inflight.len() >= MAX_INFLIGHT_MESSAGES
                && let Some(oldest_id) = self
                    .inflight
                    .iter()
                    .min_by_key(|(_, entry)| entry.started)
                    .map(|(&id, _)| id)
            {
                self.inflight.remove(&oldest_id);
            }
            self.inflight.insert(
                chunk.id,
                InflightTransfer {
                    chunks: vec![None; chunk.total],
                    received: 0,
                    total_bytes: 0,
                    started: now,
                },
            );
        }

        let entry = self.inflight.get_mut(&chunk.id)?;
        if entry.chunks.len() != chunk.total {
            self.inflight.remove(&chunk.id);
            return None;
        }
        if entry.chunks[chunk.index].is_some() {
            return None;
        }
        let Some(next_bytes) = entry.total_bytes.checked_add(chunk.data.len()) else {
            self.inflight.remove(&chunk.id);
            return None;
        };
        if next_bytes > MAX_REASSEMBLED_BYTES {
            self.inflight.remove(&chunk.id);
            return None;
        }
        entry.total_bytes = next_bytes;
        entry.chunks[chunk.index] = Some(chunk.data);
        entry.received += 1;

        if entry.received < chunk.total {
            return None;
        }
        let finished = self.inflight.remove(&chunk.id)?;
        let mut assembled = Vec::with_capacity(finished.total_bytes);
        for part in finished.chunks {
            assembled.extend_from_slice(&part?);
        }
        Some(assembled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn pack_matches_peerjs_binarypack_vectors() {
        // Vetores confirmados diretamente contra `peerjs-js-binarypack` do Lira.
        let vectors = [
            (json!(0), "00"),
            (json!(0.0), "00"),
            (json!(1), "01"),
            (json!(-1), "ff"),
            (json!(-32), "e0"),
            (json!(-33), "d0df"),
            (json!(127), "7f"),
            (json!(128), "cc80"),
            (json!(255), "ccff"),
            (json!(256), "cd0100"),
            (json!(65535), "cdffff"),
            (json!(65536), "ce00010000"),
            (json!(1_797_279_324_405_i64), "d3000001a2763218f5"),
            (json!(1.5), "cb3ff8000000000000"),
            (json!(-0.5), "cbbfe0000000000000"),
            (json!(-12.75), "cbc029800000000000"),
            (json!("olá"), "b46f6cc3a1"),
            (json!(null), "c0"),
            (json!(true), "c3"),
            (json!(false), "c2"),
        ];
        for (value, expected_hex) in vectors {
            let Ok(packed) = pack_value(&value) else {
                panic!("pack falhou para {value}");
            };
            assert_eq!(hex(&packed), expected_hex, "valor {value}");
            let Ok(unpacked) = unpack_value(&packed) else {
                panic!("unpack falhou para {value}");
            };
            if value.is_f64() && value.as_f64() == Some(0.0) {
                assert_eq!(unpacked, json!(0));
            } else {
                assert_eq!(unpacked, value);
            }
        }
    }

    #[test]
    fn chunk_roundtrip_and_out_of_order_reassembly() {
        let large_text = "x".repeat(40_000);
        let original = json!({
            "type": "PLAYER_UPDATE",
            "senderId": "peer-1",
            "payload": { "note": large_text, "ok": true, "x": 0.0, "y": -12.75 },
            "timestamp": 1_797_279_324_405_i64,
        });
        let mut id = 1_u32;
        let Ok(frames) = encode_frames(&original, || {
            let cur = id;
            id += 1;
            cur
        }) else {
            panic!("encode_frames falhou");
        };
        assert_eq!(frames.len(), 3);

        let mut assembler = ChunkAssembler::new();
        // Entrega fora de ordem (2, 0, 1) + duplicado (0).
        let order = [2, 0, 0, 1];
        let mut assembled = None;
        for idx in order {
            let Ok(IncomingFrame::Chunk(chunk)) = classify_frame(&frames[idx]) else {
                panic!("frame {idx} deveria ser Chunk");
            };
            if let Some(full) = assembler.push(chunk) {
                assembled = Some(full);
            }
        }
        let Some(full) = assembled else {
            panic!("mensagem deveria estar completa");
        };
        let Ok(Some(decoded)) = decode_network_message(&full) else {
            panic!("decode_network_message falhou");
        };
        assert_eq!(decoded["type"], "PLAYER_UPDATE");
        assert_eq!(decoded["payload"]["note"], large_text);
        assert_eq!(decoded["payload"]["x"], 0);
        assert_eq!(decoded["payload"]["y"], -12.75);
    }

    #[test]
    fn map_sync_skips_tile_grids_and_preserves_zones_and_houses() {
        // Simula um mapa real do Lira com grade 68x40 (~50 KB), zonas e casas.
        let floor_row: Vec<Value> = vec![json!("wood_parquet"); 68];
        let floors: Vec<Value> = vec![Value::Array(floor_row); 40];
        let wall_row: Vec<Value> = vec![Value::Null; 68];
        let walls: Vec<Value> = vec![Value::Array(wall_row); 40];
        let msg = json!({
            "type": "MAP_SYNC",
            "senderId": "lira-ROOM-host",
            "timestamp": 1_797_279_324_405_i64,
            "payload": {
                "mapData": {
                    "id": "empty_workspace",
                    "name": "Espaço #1",
                    "width": 68,
                    "height": 40,
                    "floors": floors,
                    "walls": walls,
                    "zones": [
                        { "id": "zone-1", "name": "Nova Sala Privada", "isLocked": false, "x": 10, "y": 5 },
                        { "id": "zone-2", "name": "Cofre", "isLocked": true }
                    ],
                    "furniture": [
                        { "id": "chair-1", "defId": "chair", "x": 1, "y": 1 },
                        { "id": "furn-a", "defId": "lira_house_village_red_v1", "houseName": "Casa da Vila" }
                    ],
                    "houseInteriors": {
                        "furn-a": {
                            "name": "Casa da Vila",
                            "floors": [[ "wood_parquet", "wood_parquet" ]],
                            "walls": [[ null, "wood_panel" ]],
                            "zones": [
                                { "id": "studio", "name": "Estúdio", "isLocked": false }
                            ]
                        }
                    }
                }
            }
        });
        let mut id = 1_u32;
        let Ok(frames) = encode_frames(&msg, || {
            let cur = id;
            id += 1;
            cur
        }) else {
            panic!("encode_frames falhou");
        };
        assert!(frames.len() >= 3, "MAP_SYNC real excede 16300 bytes");

        let mut assembler = ChunkAssembler::new();
        let mut full = None;
        for frame in &frames {
            if let Ok(IncomingFrame::Chunk(chunk)) = classify_frame(frame) {
                full = assembler.push(chunk);
            }
        }
        let Some(full) = full else {
            panic!("MAP_SYNC deveria remontar");
        };
        let Ok(Some(decoded)) = decode_network_message(&full) else {
            panic!("decode_network_message falhou");
        };
        let map = &decoded["payload"]["mapData"];
        assert!(map.get("floors").is_none());
        assert!(map.get("walls").is_none());
        assert_eq!(map["zones"][0]["name"], "Nova Sala Privada");
        assert_eq!(map["zones"][1]["isLocked"], true);
        assert_eq!(map["furniture"].as_array().map(Vec::len), Some(1));
        assert_eq!(map["furniture"][0]["houseName"], "Casa da Vila");
        assert_eq!(map["houseInteriors"]["furn-a"]["name"], "Casa da Vila");
        assert_eq!(
            map["houseInteriors"]["furn-a"]["zones"][0]["name"],
            "Estúdio"
        );
        assert!(map["houseInteriors"]["furn-a"].get("floors").is_none());
    }

    #[test]
    fn ignores_custom_assets_sync_and_detects_close_frame() {
        let assets = json!({
            "type": "CUSTOM_ASSETS_SYNC",
            "senderId": "host",
            "payload": { "digest": "abc", "atlas": "huge" },
            "timestamp": 1
        });
        let Ok(packed) = pack_value(&assets) else {
            panic!("pack falhou");
        };
        assert_eq!(classify_frame(&packed), Ok(IncomingFrame::Message));
        assert_eq!(decode_network_message(&packed), Ok(None));

        let close = json!({ "__peerData": { "type": "close" } });
        let Ok(close_bytes) = pack_value(&close) else {
            panic!("pack close falhou");
        };
        assert_eq!(classify_frame(&close_bytes), Ok(IncomingFrame::Close));
    }
}
