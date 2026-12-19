//! Mídia mesh (voz/tela) do cliente convidado, compatível com o Lira normal.
//!
//! Protocolo (verificado em `src/p2p/mediaCalls.ts`, `PeerManager.ts` e
//! `directSignaling.ts` do Lira, origin/main `f428273`):
//! - chamadas PeerJS `media` par-a-par (mesh), uma principal por par, mais
//!   a auxiliar `live-voice` de quem compartilha tela;
//! - negociação OFFER/ANSWER/CANDIDATE pelo PeerServer e/ou embutida no
//!   data channel do host como `{__liraSignal:1, message:{type,src,dst,
//!   payload}}` (o host encaminha entre convidados; link só existe depois
//!   do `{__liraSignalHello:1}`);
//! - metadata da chamada principal: `{e2eeMedia: boolean}` — negociado como
//!   `true` quando a sessão E2EE com o par já está estabelecida (SFrame AES-GCM
//!   + prova DTLS `E2EE_CALL_SIGNAL`, compatível com `sframe.ts` e `mediaE2ee.ts`
//!   do Lira). Nunca anunciar `true` sem transformar os frames;
//! - voz Opus 48 kHz com FEC/DTX (`opusVoiceSdp.ts`:
//!   `useinbandfec=1;packetlossperc=10;usedtx=1;maxaveragebitrate=48000`);
//! - elegibilidade por zona igual ou proximidade no corredor (≤10 tiles,
//!   histerese até 11); o convidado sem mapa fica no spawn (0,0), corredor;
//! - vídeo H264 > VP9 > VP8 na ordem de preferência do SDP.
//!
//! Este módulo guarda as peças puras/testáveis (SDP, sinalização,
//! elegibilidade, glare, tom Opus, depacketização, estatísticas); o ciclo
//! de vida das PeerConnections fica em [`super::transport`].

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

/// Configuração de mídia do convidado.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaConfig {
    /// Aceitar e iniciar chamadas de mídia mesh com pares elegíveis.
    pub enabled: bool,
    /// Enviar tom senoidal sintético (Hz) em vez de silêncio na voz.
    /// Ignorado quando `voice_pcm` está presente: microfone real tem
    /// prioridade e microfone desligado é silêncio/DTX, nunca tom.
    pub voice_tone_hz: Option<f32>,
    /// Fonte externa de PCM do microfone (48 kHz mono `i16`). Quando
    /// presente, a trilha de voz da chamada principal codifica esse PCM
    /// em vez de tom/silêncio sintético.
    pub voice_pcm: Option<VoicePcmSource>,
    /// Enviar tela sintética (ffmpeg externo gerando H264 Annex-B).
    pub screen_test: bool,
    /// Emitir `GuestEvent::MediaVideoFrame` com frames codificados
    /// recebidos (H264 Annex-B / VP8). Desligado por padrão (volume).
    pub emit_video_frames: bool,
    /// Emitir `GuestEvent::MediaVoicePcm` com o PCM decodificado
    /// (mono, blocos de até 20 ms) de cada trilha de áudio recebida.
    /// Desligado por padrão (volume: ~50 eventos/s por par).
    pub emit_voice_pcm: bool,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            voice_tone_hz: None,
            voice_pcm: None,
            screen_test: false,
            emit_video_frames: false,
            emit_voice_pcm: false,
        }
    }
}

impl MediaConfig {
    /// `isMuted` honesto para `PLAYER_JOIN`/`PLAYER_UPDATE`: com fonte
    /// PCM é o estado real do microfone; sem ela, tom ligado = desmutado
    /// (comportamento histórico do headless/harness).
    pub fn is_muted(&self) -> bool {
        match &self.voice_pcm {
            Some(source) => !source.microphone(),
            None => self.voice_tone_hz.is_none(),
        }
    }
}

/// Teto da fila de PCM do microfone: 500 ms a 48 kHz. Excesso descarta
/// as amostras mais antigas (tempo real: latência importa mais que
/// continuidade) em vez de crescer sem limite.
pub const MAX_VOICE_PCM_QUEUE_SAMPLES: usize = 48_000 / 2;

struct VoicePcmInner {
    queue: Mutex<VoicePcmRing>,
    changed: tokio::sync::Notify,
    microphone: AtomicBool,
}

struct VoicePcmRing {
    samples: VecDeque<i16>,
    /// Índice monotônico da primeira amostra atualmente em `samples`.
    base_index: u64,
}

impl Default for VoicePcmRing {
    fn default() -> Self {
        Self {
            samples: VecDeque::new(),
            base_index: 0,
        }
    }
}

impl VoicePcmRing {
    fn total_written(&self) -> u64 {
        self.base_index + self.samples.len() as u64
    }

    fn clear(&mut self) {
        self.base_index = self.total_written();
        self.samples.clear();
    }
}

/// Cursor independente por consumidor (um por chamada de áudio enviada),
/// para que múltiplos pares ou `main` + `live-voice` nunca disputem nem
/// roubem amostras da mesma fila do microfone.
#[derive(Default)]
pub struct VoicePcmCursor {
    next_index: Option<u64>,
}

// Um lote de até dois frames ainda pode ser enviado sem perder amostras.
const VOICE_SEND_MAX_LAG_SAMPLES: u64 = 2 * VOICE_FRAME_SAMPLES as u64;

/// Fonte compartilhada de PCM do microfone: quem captura (ex.: WASAPI/Android,
/// blocos de 480 amostras a cada 10 ms) empurra com [`Self::push`] e cada
/// codificador de voz consome seus próprios frames de 20 ms via
/// [`VoicePcmCursor`]. Clonar compartilha o mesmo anel/estado (é um `Arc`).
///
/// O microfone começa **desligado**: `push` com ele desligado descarta
/// as amostras e o codificador emite silêncio/DTX.
#[derive(Clone)]
pub struct VoicePcmSource {
    inner: Arc<VoicePcmInner>,
}

impl Default for VoicePcmSource {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for VoicePcmSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoicePcmSource")
            .field("microphone", &self.microphone())
            .field("queued_samples", &self.queued_samples())
            .finish()
    }
}

impl PartialEq for VoicePcmSource {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl VoicePcmSource {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(VoicePcmInner {
                queue: Mutex::new(VoicePcmRing::default()),
                changed: tokio::sync::Notify::new(),
                microphone: AtomicBool::new(false),
            }),
        }
    }

    pub fn microphone(&self) -> bool {
        self.inner.microphone.load(Ordering::Relaxed)
    }

    /// Cursor posicionado no fim do anel: um consumidor novo (ex.: par que
    /// acabou de entrar na sala) não recebe áudio anterior à entrada.
    fn cursor_at_live_edge(&self) -> VoicePcmCursor {
        VoicePcmCursor {
            next_index: self
                .inner
                .queue
                .lock()
                .map(|ring| ring.total_written())
                .ok(),
        }
    }

    /// Liga/desliga o microfone. Desligar limpa a fila para nenhum
    /// resto de áudio vazar depois do mute.
    pub fn set_microphone(&self, enabled: bool) {
        self.inner.microphone.store(enabled, Ordering::Relaxed);
        if !enabled {
            self.clear();
        }
        self.inner.changed.notify_waiters();
    }

    pub fn clear(&self) {
        if let Ok(mut ring) = self.inner.queue.lock() {
            ring.clear();
        }
    }

    pub fn queued_samples(&self) -> usize {
        self.inner
            .queue
            .lock()
            .map(|ring| ring.samples.len())
            .unwrap_or_default()
    }

    /// Empurra PCM 48 kHz mono. Devolve quantas amostras foram
    /// aceitas (0 com o microfone desligado). Acima do teto, as
    /// amostras mais antigas são descartadas.
    pub fn push(&self, samples: &[i16]) -> usize {
        if !self.microphone() || samples.is_empty() {
            return 0;
        }
        let Ok(mut ring) = self.inner.queue.lock() else {
            return 0;
        };
        // Reconfere sob a trava: um mute concorrente não deixa resto.
        if !self.microphone() {
            ring.clear();
            return 0;
        }
        let accepted = samples.len().min(MAX_VOICE_PCM_QUEUE_SAMPLES);
        let samples = &samples[samples.len() - accepted..];
        let overflow = (ring.samples.len() + accepted).saturating_sub(MAX_VOICE_PCM_QUEUE_SAMPLES);
        if overflow > 0 {
            let drain = overflow.min(ring.samples.len());
            ring.samples.drain(..drain);
            ring.base_index = ring.base_index.saturating_add(drain as u64);
        }
        ring.samples.extend(samples.iter().copied());
        drop(ring);
        self.inner.changed.notify_waiters();
        accepted
    }

    /// Lê um frame completo de 20 ms (960 amostras) para um consumidor
    /// específico sem interferir em outros pares.
    ///
    /// - Com microfone desligado, devolve `Some(silêncio)` (para manter o
    ///   fluxo DTX/readiness);
    /// - Com microfone ligado, devolve `None` enquanto não houver um frame
    ///   completo pronto (evitando preencher meio frame com zeros/craquelado).
    pub fn take_frame_for(
        &self,
        cursor: &mut VoicePcmCursor,
    ) -> Option<[i16; VOICE_FRAME_SAMPLES]> {
        if !self.microphone() {
            cursor.next_index = None;
            self.clear();
            return Some([0_i16; VOICE_FRAME_SAMPLES]);
        }
        let Ok(mut ring) = self.inner.queue.lock() else {
            return None;
        };
        if !self.microphone() {
            ring.clear();
            cursor.next_index = None;
            return Some([0_i16; VOICE_FRAME_SAMPLES]);
        }
        let total = ring.total_written();
        let frame_size = VOICE_FRAME_SAMPLES as u64;
        let latest = total.saturating_sub(frame_size).max(ring.base_index);
        let read_index = cursor
            .next_index
            .filter(|&index| {
                (ring.base_index..=total).contains(&index)
                    && total - index <= VOICE_SEND_MAX_LAG_SAMPLES
            })
            .unwrap_or(latest);
        if total - read_index < frame_size {
            return None;
        }
        let offset = (read_index - ring.base_index) as usize;
        let mut frame = [0_i16; VOICE_FRAME_SAMPLES];
        for (i, slot) in frame.iter_mut().enumerate() {
            if let Some(&sample) = ring.samples.get(offset + i) {
                *slot = sample;
            }
        }
        cursor.next_index = Some(read_index + VOICE_FRAME_SAMPLES as u64);
        Some(frame)
    }

    /// Compatibilidade com o caminho síncrono/testes unitários: lê um frame
    /// do cursor legado (preenchendo com zeros se incompleto).
    fn take_frame(&self, cursor: &mut VoicePcmCursor) -> [i16; VOICE_FRAME_SAMPLES] {
        let mut frame = [0_i16; VOICE_FRAME_SAMPLES];
        if !self.microphone() {
            cursor.next_index = None;
            self.clear();
            return frame;
        }
        if let Ok(mut ring) = self.inner.queue.lock() {
            if !self.microphone() {
                ring.clear();
                cursor.next_index = None;
                return frame;
            }
            let total = ring.total_written();
            let read_index = match cursor.next_index {
                Some(idx) if idx >= ring.base_index && idx <= total => idx,
                _ => ring.base_index,
            };
            let offset = (read_index - ring.base_index) as usize;
            let count = (total.saturating_sub(read_index) as usize).min(VOICE_FRAME_SAMPLES);
            for (i, slot) in frame.iter_mut().take(count).enumerate() {
                if let Some(&sample) = ring.samples.get(offset + i) {
                    *slot = sample;
                }
            }
            cursor.next_index = Some(read_index + count as u64);
        }
        frame
    }
}

/// Estatísticas cumulativas de uma trilha de mídia recebida.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaStats {
    pub peer_id: String,
    /// `"audio"` ou `"video"`.
    pub kind: String,
    /// Mime do codec negociado, ex. `audio/opus`, `video/H264`.
    pub codec: String,
    pub packets: u64,
    pub bytes: u64,
    /// RMS do áudio decodificado (0.0..=1.0); 0 para vídeo.
    pub audio_rms: f64,
    /// Pico do áudio decodificado (0.0..=1.0); 0 para vídeo.
    pub audio_peak: f64,
    /// Frames de vídeo completos (marker RTP); 0 para áudio.
    pub frames: u64,
    pub keyframes: u64,
}

impl MediaStats {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "peerId": self.peer_id,
            "kind": self.kind,
            "codec": self.codec,
            "packets": self.packets,
            "bytes": self.bytes,
            "audioRms": (self.audio_rms * 10000.0).round() / 10000.0,
            "audioPeak": (self.audio_peak * 10000.0).round() / 10000.0,
            "frames": self.frames,
            "keyframes": self.keyframes,
        })
    }
}

/// Codec de vídeo que a API aceita para enviar tela codificada.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Vp9,
    Vp8,
}

impl VideoCodec {
    pub fn mime_type(self) -> &'static str {
        match self {
            Self::H264 => "video/H264",
            Self::Vp9 => "video/VP9",
            Self::Vp8 => "video/VP8",
        }
    }
}

/// Frame de vídeo já codificado para alimentar a trilha de tela.
/// H264 em Annex-B (com SPS/PPS no keyframe), VP8/VP9 bitstream cru.
/// A captura/encode de produção (Windows) fica no native-prototype;
/// aqui o cliente só packetiza e envia.
#[derive(Debug, Clone, PartialEq)]
pub struct EncodedVideoFrame {
    pub codec: VideoCodec,
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub duration: Duration,
}

// ---------------------------------------------------------- sinalização

/// OFFER de mídia no formato PeerJS (`payload.type == "media"`).
pub fn media_offer_signal(dst: &str, connection_id: &str, sdp: &str) -> Value {
    media_offer_signal_with_options(dst, connection_id, sdp, "main", false)
}

/// Como `media_offer_signal`, mas declara o `kind` da chamada (`"main"` ou
/// `"live-voice"`).
pub fn media_offer_signal_with_kind(
    dst: &str,
    connection_id: &str,
    sdp: &str,
    kind: &str,
) -> Value {
    media_offer_signal_with_options(dst, connection_id, sdp, kind, false)
}

/// OFFER de mídia declarando `kind` e `e2eeMedia` (SFrame ativo ou não).
pub fn media_offer_signal_with_options(
    dst: &str,
    connection_id: &str,
    sdp: &str,
    kind: &str,
    e2ee_media: bool,
) -> Value {
    serde_json::json!({
        "type": "OFFER",
        "dst": dst,
        "payload": {
            "type": "media",
            "connectionId": connection_id,
            "metadata": { "e2eeMedia": e2ee_media, "kind": kind },
            "sdp": { "type": "offer", "sdp": sdp },
        },
    })
}

pub fn media_answer_signal(dst: &str, connection_id: &str, sdp: &str) -> Value {
    serde_json::json!({
        "type": "ANSWER",
        "dst": dst,
        "payload": {
            "type": "media",
            "connectionId": connection_id,
            "sdp": { "type": "answer", "sdp": sdp },
        },
    })
}

pub fn media_candidate_signal(dst: &str, connection_id: &str, candidate: Value) -> Value {
    serde_json::json!({
        "type": "CANDIDATE",
        "dst": dst,
        "payload": {
            "type": "media",
            "connectionId": connection_id,
            "candidate": candidate,
        },
    })
}

/// Embrulha um sinal PeerJS para viajar embutido no data channel do host
/// (`directSignaling.ts`): `{__liraSignal:1, message:{type,src,dst,payload}}`.
pub fn embedded_signal(src: &str, signal: &Value) -> Value {
    let mut message = signal.clone();
    if let Some(object) = message.as_object_mut() {
        object.insert("src".to_string(), Value::String(src.to_string()));
    }
    serde_json::json!({ "__liraSignal": 1, "message": message })
}

/// Extrai `(src, dst, sinal)` de um pacote embutido, validando os limites
/// do `valid()` do Lira (ids, connectionId, tamanho total).
pub fn parse_embedded_signal(value: &Value) -> Option<(String, String, Value)> {
    if value.get("__liraSignal").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    let message = value.get("message")?;
    let kind = message.get("type").and_then(Value::as_str)?;
    if !matches!(kind, "OFFER" | "ANSWER" | "CANDIDATE") {
        return None;
    }
    let valid_id = |id: &str| {
        !id.is_empty()
            && id.len() <= 180
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    let src = message.get("src").and_then(Value::as_str)?;
    let dst = message.get("dst").and_then(Value::as_str)?;
    if !valid_id(src) || !valid_id(dst) {
        return None;
    }
    let payload = message.get("payload")?;
    let connection_id = payload.get("connectionId").and_then(Value::as_str)?;
    if connection_id.len() > 180 {
        return None;
    }
    if kind == "OFFER"
        && !matches!(
            payload.get("type").and_then(Value::as_str),
            Some("data" | "media")
        )
    {
        return None;
    }
    if message.to_string().len() > 120_000 {
        return None;
    }
    Some((src.to_string(), dst.to_string(), message.clone()))
}

/// Glare de chamadas simultâneas (`resolveCallGlare` do Lira): se já temos
/// uma chamada de saída para o par, a de entrada cai quando nosso id é o
/// menor; nos outros casos a de entrada substitui a existente.
/// Retorna `true` se a chamada de entrada deve ser descartada.
pub fn drop_incoming_for_glare(my_id: &str, remote_id: &str, existing_is_outgoing: bool) -> bool {
    existing_is_outgoing && my_id < remote_id
}

// ---------------------------------------------------------- elegibilidade

/// Posição/zona de um participante como o Lira a publica no roster.
#[derive(Debug, Clone, PartialEq)]
pub struct PlayerPosition {
    pub x: f64,
    pub y: f64,
    pub zone_id: Option<String>,
    pub house_id: Option<String>,
}

impl Default for PlayerPosition {
    /// Spawn do convidado sem mapa: corredor, sem zona/casa, na posição
    /// padrão de entrada do Lira (18,11) — a mesma que um cliente novo
    /// declara; em (0,0) o convidado ficaria fora do raio de voz de quem
    /// está no spawn e nenhuma chamada de proximidade abriria.
    fn default() -> Self {
        Self {
            x: 18.0,
            y: 11.0,
            zone_id: None,
            house_id: None,
        }
    }
}

/// `arePlayersCallEligible` do Lira: mesma zona, ou ambos no corredor a
/// ≤10 tiles (≤11 se já conectados, histerese).
///
/// A comparação inclui o `house_id` porque os ids de subzona do Lira são
/// escopados por casa (`interior.zones.find(...)` em `resolveZoneDisplay`):
/// duas casas têm ambas um `"studio"` e sem o `house_id` os moradores de
/// casas diferentes se ouviriam. O convidado sem mapa entra na zona e na
/// casa publicadas pelo host (`PLAYER_UPDATE`), então a igualdade vale.
pub fn call_eligible(
    local: &PlayerPosition,
    remote: &PlayerPosition,
    currently_connected: bool,
) -> bool {
    if let (Some(local_zone), Some(remote_zone)) = (&local.zone_id, &remote.zone_id)
        && local_zone == remote_zone
        && local.house_id == remote.house_id
    {
        return true;
    }
    let in_corridor =
        |player: &PlayerPosition| player.zone_id.is_none() && player.house_id.is_none();
    if !in_corridor(local) || !in_corridor(remote) {
        return false;
    }
    let distance = (local.x - remote.x).hypot(local.y - remote.y);
    distance <= if currently_connected { 11.0 } else { 10.0 }
}

// ------------------------------------------------------------------- SDP

/// Porta do `opusVoiceSdp.ts`: FEC em banda, DTX e teto de 48 kbit/s no
/// fmtp do Opus, `ptime:20`/`maxptime:60` na seção de áudio.
pub fn opus_voice_sdp(sdp: &str) -> String {
    if !sdp.contains("m=audio") {
        return sdp.to_string();
    }
    let newline = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let lines: Vec<&str> = sdp.split(newline).collect();
    let parameters = [
        ("useinbandfec", "1"),
        ("packetlossperc", "10"),
        ("usedtx", "1"),
        ("maxaveragebitrate", "48000"),
        ("minptime", "10"),
    ];
    let mut result: Vec<String> = Vec::new();
    let mut start = 0;
    while start < lines.len() {
        let end = (start + 1..lines.len())
            .find(|&index| lines[index].starts_with("m="))
            .unwrap_or(lines.len());
        let mut section: Vec<String> = lines[start..end].iter().map(|l| l.to_string()).collect();
        if section
            .first()
            .is_some_and(|line| line.starts_with("m=audio "))
        {
            let advertised: Vec<&str> = section[0].split_whitespace().skip(3).collect();
            let opus_payloads: Vec<String> = section
                .iter()
                .filter_map(|line| {
                    let rest = line.strip_prefix("a=rtpmap:")?;
                    let (payload, codec) = rest.split_once(' ')?;
                    let codec = codec.trim().to_ascii_lowercase();
                    (matches!(codec.as_str(), "opus/48000" | "opus/48000/2")
                        && advertised.contains(&payload))
                    .then(|| payload.to_string())
                })
                .collect();
            for payload in &opus_payloads {
                let prefix = format!("a=fmtp:{payload} ");
                let index = section.iter().position(|line| line.starts_with(&prefix));
                let mut values: Vec<(String, String)> = Vec::new();
                if let Some(index) = index {
                    for part in section[index][prefix.len()..].split(';') {
                        if let Some((key, value)) = part.trim().split_once('=') {
                            values.push((key.to_ascii_lowercase(), value.to_string()));
                        }
                    }
                }
                for (key, value) in parameters {
                    match values.iter_mut().find(|(existing, _)| existing == key) {
                        Some(existing) => existing.1 = value.to_string(),
                        None => values.push((key.to_string(), value.to_string())),
                    }
                }
                let fmtp = format!(
                    "{prefix}{}",
                    values
                        .iter()
                        .map(|(key, value)| format!("{key}={value}"))
                        .collect::<Vec<_>>()
                        .join(";")
                );
                match index {
                    Some(index) => section[index] = fmtp,
                    None => {
                        let rtpmap = format!("a=rtpmap:{payload} ");
                        match section.iter().position(|line| line.starts_with(&rtpmap)) {
                            Some(position) => section.insert(position + 1, fmtp),
                            None => section.push(fmtp),
                        }
                    }
                }
            }
            if !opus_payloads.is_empty() {
                match section.iter().position(|line| line.starts_with("a=ptime:")) {
                    Some(index) => section[index] = "a=ptime:20".to_string(),
                    None => {
                        let insert = section
                            .iter()
                            .rposition(|line| {
                                line.starts_with("a=fmtp:") || line.starts_with("a=rtpmap:")
                            })
                            .map(|position| position + 1)
                            .unwrap_or(section.len());
                        section.insert(insert, "a=ptime:20".to_string());
                    }
                }
                match section
                    .iter()
                    .position(|line| line.starts_with("a=maxptime:"))
                {
                    Some(index) => section[index] = "a=maxptime:60".to_string(),
                    None => {
                        let insert = section
                            .iter()
                            .position(|line| line.starts_with("a=ptime:"))
                            .map(|position| position + 1)
                            .unwrap_or(section.len());
                        section.insert(insert, "a=maxptime:60".to_string());
                    }
                }
            }
        }
        result.extend(section);
        start = end;
    }
    result.join(newline)
}

/// Reordena os payload types da seção `m=video` por preferência
/// H264 > VP9 > VP8 (depois os demais, na ordem original), como o
/// `prioritizeCodecInSdp` do Lira com aceleração de hardware, anuncia
/// teto de banda `b=AS:15000` (15 Mbps) e `x-google-start-bitrate=8000`
/// / `x-google-max-bitrate=15000` para o BWE do Chromium iniciar a live
/// Full HD direto na taxa real em vez de ficar preso em slow-start de 300 kbps.
pub fn prioritize_video_codecs_sdp(sdp: &str) -> String {
    let newline = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = sdp.split(newline).map(str::to_string).collect();
    let mut start = 0;
    while start < lines.len() {
        let mut end = (start + 1..lines.len())
            .find(|&index| lines[index].starts_with("m="))
            .unwrap_or(lines.len());
        if lines[start].starts_with("m=video ") {
            let codec_of = |lines: &[String], payload: &str| -> String {
                let prefix = format!("a=rtpmap:{payload} ");
                lines
                    .iter()
                    .find_map(|line| line.strip_prefix(&prefix))
                    .and_then(|rest| rest.split('/').next())
                    .unwrap_or_default()
                    .to_ascii_uppercase()
            };
            let rank = |codec: &str| match codec {
                "H264" => 0,
                "VP9" => 1,
                "VP8" => 2,
                _ => 3,
            };
            let mut parts: Vec<String> = lines[start]
                .split_whitespace()
                .map(str::to_string)
                .collect();
            let mut video_payloads: Vec<String> = Vec::new();
            if parts.len() > 3 {
                let mut payloads: Vec<String> = parts.split_off(3);
                // sort_by_key é estável: mantém a ordem dentro do mesmo codec.
                payloads.sort_by_key(|payload| rank(&codec_of(&lines[start..end], payload)));
                video_payloads = payloads
                    .iter()
                    .filter(|payload| {
                        matches!(
                            codec_of(&lines[start..end], payload).as_str(),
                            "H264" | "VP9" | "VP8"
                        )
                    })
                    .cloned()
                    .collect();
                parts.extend(payloads);
                lines[start] = parts.join(" ");
            }
            if !lines[start..end].iter().any(|line| line.starts_with("b=")) {
                let insert_at = if lines
                    .get(start + 1)
                    .is_some_and(|line| line.starts_with("c="))
                {
                    start + 2
                } else {
                    start + 1
                };
                lines.insert(insert_at, "b=AS:15000".to_string());
                end += 1;
            }
            let bitrate_params = [
                ("x-google-start-bitrate", "8000"),
                ("x-google-max-bitrate", "15000"),
            ];
            for payload in &video_payloads {
                let prefix = format!("a=fmtp:{payload} ");
                let existing = (start..end).find(|&idx| lines[idx].starts_with(&prefix));
                let mut values: Vec<(String, String)> = Vec::new();
                if let Some(idx) = existing {
                    for part in lines[idx][prefix.len()..].split(';') {
                        if let Some((key, value)) = part.trim().split_once('=') {
                            values.push((key.to_ascii_lowercase(), value.to_string()));
                        }
                    }
                }
                for (key, value) in bitrate_params {
                    if !values.iter().any(|(existing_key, _)| existing_key == key) {
                        values.push((key.to_string(), value.to_string()));
                    }
                }
                let fmtp = format!(
                    "{prefix}{}",
                    values
                        .iter()
                        .map(|(k, v)| format!("{k}={v}"))
                        .collect::<Vec<_>>()
                        .join(";")
                );
                if let Some(idx) = existing {
                    lines[idx] = fmtp;
                } else {
                    let rtpmap = format!("a=rtpmap:{payload} ");
                    let insert_at = (start..end)
                        .find(|&idx| lines[idx].starts_with(&rtpmap))
                        .map_or(end, |idx| idx + 1);
                    lines.insert(insert_at, fmtp);
                    end += 1;
                }
            }
        }
        start = end;
    }
    lines.join(newline)
}

/// Transformação completa aplicada ao nosso offer/answer, como o
/// `sdpTransform` do Lira: `opusVoiceSdp(zoneVideoSdp(sdp))`.
pub fn lira_media_sdp(sdp: &str) -> String {
    opus_voice_sdp(&prioritize_video_codecs_sdp(sdp))
}

// -------------------------------------------------------------- voz Opus

/// Amostras por frame de voz: 20 ms a 48 kHz mono.
pub const VOICE_FRAME_SAMPLES: usize = 960;
pub const VOICE_FRAME_DURATION: Duration = Duration::from_millis(20);

/// Codificador de voz: PCM externo do microfone, tom senoidal
/// sintético ou silêncio, Opus VoIP 48 kbit/s mono (o SDP anuncia
/// FEC/DTX como o Lira; com PCM externo o encoder também usa
/// FEC/DTX de verdade).
pub struct VoiceEncoder {
    encoder: opus::Encoder,
    tone_hz: Option<f32>,
    phase: f64,
    pcm: Option<VoicePcmSource>,
    cursor: VoicePcmCursor,
}

impl VoiceEncoder {
    pub fn new(tone_hz: Option<f32>) -> Result<Self, String> {
        Self::with_pcm(tone_hz, None)
    }

    /// Com `pcm`, o tom é ignorado: microfone ligado codifica o PCM
    /// da fila e desligado codifica silêncio/DTX.
    pub fn with_pcm(tone_hz: Option<f32>, pcm: Option<VoicePcmSource>) -> Result<Self, String> {
        let mut encoder = opus::Encoder::new(48_000, opus::Channels::Mono, opus::Application::Voip)
            .map_err(|error| error.to_string())?;
        encoder
            .set_bitrate(opus::Bitrate::Bits(48_000))
            .map_err(|error| error.to_string())?;
        if pcm.is_some() {
            // Mesmos parâmetros que o SDP anuncia (opusVoiceSdp.ts).
            let _ = encoder.set_inband_fec(true);
            let _ = encoder.set_packet_loss_perc(10);
            let _ = encoder.set_dtx(true);
        }
        Ok(Self {
            encoder,
            tone_hz,
            phase: 0.0,
            // Um novo participante não deve ouvir áudio anterior à entrada.
            cursor: pcm
                .as_ref()
                .map_or_else(VoicePcmCursor::default, VoicePcmSource::cursor_at_live_edge),
            pcm,
        })
    }

    /// Codifica exatamente um frame de 20 ms (960 amostras mono).
    pub fn encode_pcm(&mut self, samples: &[i16]) -> Result<Vec<u8>, String> {
        if samples.len() != VOICE_FRAME_SAMPLES {
            return Err(format!(
                "frame de voz precisa de {VOICE_FRAME_SAMPLES} amostras, veio {}",
                samples.len()
            ));
        }
        self.encoder
            .encode_vec(samples, 1275)
            .map_err(|error| error.to_string())
    }

    /// Próximo frame Opus de 20 ms (modo bloqueante/determinístico para testes).
    pub fn next_frame(&mut self) -> Result<Vec<u8>, String> {
        if let Some(source) = &self.pcm {
            let pcm = source.take_frame(&mut self.cursor);
            return self.encode_pcm(&pcm);
        }
        self.next_tone_or_silence()
    }

    /// O relógio só marca tom e silêncio. Para voz e som da tela, a captura
    /// acorda todos os pares assim que completa um frame de 20 ms.
    pub(super) async fn next_live_frame(
        &mut self,
        interval: &mut tokio::time::Interval,
    ) -> Result<Vec<u8>, String> {
        let Some(source) = self.pcm.clone() else {
            interval.tick().await;
            return self.next_tone_or_silence();
        };
        loop {
            // Registre antes de ler a fila para não perder um push concorrente.
            let changed = source.inner.changed.notified();
            tokio::pin!(changed);
            if !source.microphone() {
                tokio::select! {
                    _ = &mut changed => continue,
                    _ = interval.tick() => {}
                }
            }
            if let Some(frame) = source.take_frame_for(&mut self.cursor) {
                return self.encode_pcm(&frame);
            }
            changed.await;
        }
    }

    fn next_tone_or_silence(&mut self) -> Result<Vec<u8>, String> {
        let mut pcm = [0_i16; VOICE_FRAME_SAMPLES];
        if let Some(hz) = self.tone_hz {
            let step = 2.0 * std::f64::consts::PI * f64::from(hz) / 48_000.0;
            for sample in &mut pcm {
                *sample = (self.phase.sin() * 0.25 * f64::from(i16::MAX)) as i16;
                self.phase += step;
                if self.phase > 2.0 * std::f64::consts::PI {
                    self.phase -= 2.0 * std::f64::consts::PI;
                }
            }
        }
        self.encode_pcm(&pcm)
    }
}

/// Decodificador Opus para medir energia do áudio recebido.
pub struct VoiceDecoder {
    decoder: Option<opus::Decoder>,
    buffer: Vec<i16>,
}

impl Default for VoiceDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceDecoder {
    pub fn new() -> Self {
        // Estéreo: aceita pacotes mono e estéreo do navegador. Sem
        // libopus o RMS fica zero (decode_energy devolve None).
        Self {
            decoder: opus::Decoder::new(48_000, opus::Channels::Stereo).ok(),
            buffer: vec![0; 5760 * 2],
        }
    }

    /// Decodifica um pacote e devolve `(rms, pico)` normalizados 0..=1,
    /// ou `None` se o pacote não decodifica (DTX/FEC corrompido etc.).
    pub fn decode_energy(&mut self, packet: &[u8]) -> Option<(f64, f64)> {
        let samples = self
            .decoder
            .as_mut()?
            .decode(packet, &mut self.buffer, false)
            .ok()?;
        let count = samples.saturating_mul(2).min(self.buffer.len());
        if count == 0 {
            return Some((0.0, 0.0));
        }
        let mut sum_squares = 0.0_f64;
        let mut peak = 0.0_f64;
        for sample in &self.buffer[..count] {
            let value = f64::from(*sample) / f64::from(i16::MAX);
            sum_squares += value * value;
            peak = peak.max(value.abs());
        }
        Some(((sum_squares / count as f64).sqrt(), peak))
    }

    /// Decodifica um pacote para PCM mono 48 kHz (downmix L/R quando o
    /// pacote é estéreo). Um pacote de 20 ms devolve 960 amostras;
    /// pacotes de 10/40/60 ms devolvem o tamanho correspondente (teto
    /// de 120 ms do Opus = 5760 amostras). `None` se não decodifica.
    /// Não chamar junto com [`Self::decode_energy`] no mesmo pacote:
    /// o decoder é stateful e cada pacote só pode ser decodificado
    /// uma vez — derive a energia do PCM com [`pcm_energy`].
    pub fn decode_pcm(&mut self, packet: &[u8]) -> Option<Vec<i16>> {
        if packet.is_empty() || packet.len() > 4096 {
            return None;
        }
        let samples = self
            .decoder
            .as_mut()?
            .decode(packet, &mut self.buffer, false)
            .ok()?;
        let count = samples.min(self.buffer.len() / 2);
        let mut mono = Vec::with_capacity(count);
        for pair in self.buffer[..count * 2].chunks_exact(2) {
            mono.push(((i32::from(pair[0]) + i32::from(pair[1])) / 2) as i16);
        }
        Some(mono)
    }
}

/// `(rms, pico)` normalizados 0..=1 de um bloco PCM mono.
pub fn pcm_energy(samples: &[i16]) -> (f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    let mut sum_squares = 0.0_f64;
    let mut peak = 0.0_f64;
    for sample in samples {
        let value = f64::from(*sample) / f64::from(i16::MAX);
        sum_squares += value * value;
        peak = peak.max(value.abs());
    }
    ((sum_squares / samples.len() as f64).sqrt(), peak)
}

// ------------------------------------------------- depacketização vídeo

const MAX_REORDER_PACKETS: usize = 64;
const MAX_REORDER_SPAN: u64 = 96;
const MAX_REORDER_AGE: Duration = Duration::from_millis(45);

/// Pacote RTP entregue em ordem pelo [`RtpReorderBuffer`].
#[derive(Debug, PartialEq, Eq)]
pub struct OrderedRtpPacket {
    pub timestamp: u32,
    pub marker: bool,
    pub payload: Vec<u8>,
    pub seq_gap: bool,
}

struct BufferedRtpPacket {
    timestamp: u32,
    marker: bool,
    payload: Vec<u8>,
    received_at: Instant,
}

/// Buffer leve de reordenação RTP (16 bits com wrap-around):
/// - pacotes em ordem passam imediatamente com latência 0;
/// - pacotes fora de ordem (UDP ou retransmissão NACK rápida) são
///   reordenados sem corromper o frame em montagem;
/// - pacotes atrasados/duplicados anteriores à janela já entregue são
///   descartados silenciosamente sem zerar `VideoFrameAssembler`;
/// - perdas definitivas avançam após `MAX_REORDER_AGE`, `MAX_REORDER_PACKETS`
///   ou acúmulo de 3 timestamps distintos, sinalizando `seq_gap = true`.
#[derive(Default)]
pub struct RtpReorderBuffer {
    next_seq: Option<u64>,
    buffered: BTreeMap<u64, BufferedRtpPacket>,
}

impl RtpReorderBuffer {
    pub fn reset(&mut self) {
        self.next_seq = None;
        self.buffered.clear();
    }

    pub fn push(
        &mut self,
        seq: u16,
        timestamp: u32,
        marker: bool,
        payload: Vec<u8>,
        now: Instant,
    ) -> Vec<OrderedRtpPacket> {
        let Some(mut expected) = self.next_seq else {
            let base = (1_u64 << 32) + u64::from(seq);
            self.next_seq = Some(base + 1);
            return vec![OrderedRtpPacket {
                timestamp,
                marker,
                payload,
                seq_gap: false,
            }];
        };

        let delta = seq.wrapping_sub(expected as u16) as i16;
        if delta < 0 {
            // Pacote atrasado ou duplicado (ex.: retransmissão NACK antiga):
            // ignora sem perturbar o frame atual.
            return Vec::new();
        }

        let mut out = Vec::new();
        if delta == 0 {
            out.push(OrderedRtpPacket {
                timestamp,
                marker,
                payload,
                seq_gap: false,
            });
            expected += 1;
            while let Some(pkt) = self.buffered.remove(&expected) {
                out.push(OrderedRtpPacket {
                    timestamp: pkt.timestamp,
                    marker: pkt.marker,
                    payload: pkt.payload,
                    seq_gap: false,
                });
                expected += 1;
            }
            self.next_seq = Some(expected);
            return out;
        }

        let unwrapped = expected + u64::from(delta as u16);
        self.buffered.entry(unwrapped).or_insert(BufferedRtpPacket {
            timestamp,
            marker,
            payload,
            received_at: now,
        });

        loop {
            let too_many = self.buffered.len() > MAX_REORDER_PACKETS;
            let span_too_large = self
                .buffered
                .last_key_value()
                .is_some_and(|(&max_seq, _)| max_seq.saturating_sub(expected) > MAX_REORDER_SPAN);
            let too_old = self.buffered.first_key_value().is_some_and(|(_, pkt)| {
                now.saturating_duration_since(pkt.received_at) >= MAX_REORDER_AGE
            });
            let too_many_frames = {
                let mut ts1 = None;
                let mut ts2 = None;
                self.buffered.values().any(|pkt| match (ts1, ts2) {
                    (None, _) => {
                        ts1 = Some(pkt.timestamp);
                        false
                    }
                    (Some(a), None) if pkt.timestamp != a => {
                        ts2 = Some(pkt.timestamp);
                        false
                    }
                    (Some(a), Some(b)) if pkt.timestamp != a && pkt.timestamp != b => true,
                    _ => false,
                })
            };
            if !(too_many || span_too_large || too_old || too_many_frames) {
                break;
            }
            let Some((seq_k, pkt)) = self.buffered.pop_first() else {
                break;
            };
            out.push(OrderedRtpPacket {
                timestamp: pkt.timestamp,
                marker: pkt.marker,
                payload: pkt.payload,
                seq_gap: seq_k != expected,
            });
            expected = seq_k + 1;
            while let Some(next_pkt) = self.buffered.remove(&expected) {
                out.push(OrderedRtpPacket {
                    timestamp: next_pkt.timestamp,
                    marker: next_pkt.marker,
                    payload: next_pkt.payload,
                    seq_gap: false,
                });
                expected += 1;
            }
        }
        self.next_seq = Some(expected);
        out
    }
}

/// Monta frames de vídeo a partir de payloads RTP (H264/VP8), contando
/// frames/keyframes. VP9 só conta (sem reconstruir o bitstream).
#[derive(Default)]
pub struct VideoFrameAssembler {
    current: Vec<u8>,
    current_keyframe: bool,
    current_timestamp: Option<u32>,
    in_fua: bool,
    corrupted: bool,
    pub frames: u64,
    pub keyframes: u64,
    pub dropped_frames: u64,
}

impl VideoFrameAssembler {
    /// Descarta qualquer frame parcial em andamento (ex.: ao trocar de live).
    pub fn reset(&mut self) {
        self.current.clear();
        self.current_keyframe = false;
        self.current_timestamp = None;
        self.in_fua = false;
        self.corrupted = false;
    }

    /// Alimenta um payload RTP; devolve o frame completo no marker.
    pub fn push(
        &mut self,
        codec_mime: &str,
        payload: &[u8],
        marker: bool,
    ) -> Option<(Vec<u8>, bool)> {
        if payload.is_empty() {
            return None;
        }
        match codec_mime.to_ascii_lowercase().as_str() {
            "video/h264" => self.push_h264(payload),
            "video/vp8" => self.push_vp8(payload),
            _ => {}
        }
        if !marker {
            return None;
        }
        self.current_timestamp = None;
        self.in_fua = false;
        let frame = std::mem::take(&mut self.current);
        let keyframe = std::mem::replace(&mut self.current_keyframe, false);
        let corrupted = std::mem::replace(&mut self.corrupted, false);
        if corrupted || frame.is_empty() {
            if corrupted {
                self.dropped_frames += 1;
            }
            return None;
        }
        self.frames += 1;
        if keyframe {
            self.keyframes += 1;
        }
        Some((frame, keyframe))
    }

    /// Igual a [`Self::push`], mas acompanha o timestamp RTP e perdas de
    /// sequência para nunca concatenar dois frames nem entregar fragmentos
    /// truncados ao SFrame/decoder.
    pub fn push_rtp(
        &mut self,
        codec_mime: &str,
        timestamp: u32,
        seq_gap: bool,
        payload: &[u8],
        marker: bool,
    ) -> Option<(Vec<u8>, bool)> {
        if payload.is_empty() {
            return None;
        }
        if self.current_timestamp.is_some_and(|ts| ts != timestamp) {
            if !self.current.is_empty() {
                self.dropped_frames += 1;
            }
            self.reset();
        }
        self.current_timestamp = Some(timestamp);
        if seq_gap && !self.current.is_empty() {
            self.corrupted = true;
        }
        self.push(codec_mime, payload, marker)
    }

    fn push_h264(&mut self, payload: &[u8]) {
        let Some(&first) = payload.first() else {
            return;
        };
        match first & 0x1F {
            // STAP-A: NALs com tamanho de 2 bytes.
            24 => {
                self.in_fua = false;
                let mut offset = 1;
                while offset + 2 <= payload.len() {
                    let size =
                        usize::from(u16::from_be_bytes([payload[offset], payload[offset + 1]]));
                    offset += 2;
                    if size == 0 || offset + size > payload.len() {
                        self.corrupted = true;
                        return;
                    }
                    self.push_nal(&payload[offset..offset + size]);
                    offset += size;
                }
            }
            // FU-A: fragmentos de um NAL.
            28 if payload.len() >= 2 => {
                let header = payload[1];
                let start = header & 0x80 != 0;
                let end = header & 0x40 != 0;
                if start {
                    let nal_header = (first & 0xE0) | (header & 0x1F);
                    self.current.extend_from_slice(&[0, 0, 0, 1, nal_header]);
                    if header & 0x1F == 5 {
                        self.current_keyframe = true;
                    }
                    self.in_fua = true;
                } else if !self.in_fua {
                    self.corrupted = true;
                    return;
                }
                self.current.extend_from_slice(&payload[2..]);
                if end {
                    self.in_fua = false;
                }
            }
            // NAL único.
            _ => {
                self.in_fua = false;
                self.push_nal(payload);
            }
        }
    }

    fn push_nal(&mut self, nal: &[u8]) {
        if nal.first().is_some_and(|byte| byte & 0x1F == 5) {
            self.current_keyframe = true;
        }
        self.current.extend_from_slice(&[0, 0, 0, 1]);
        self.current.extend_from_slice(nal);
    }

    fn push_vp8(&mut self, payload: &[u8]) {
        // Descritor RFC 7741: X(1) R(1) N(1) S(1) PartID(4), extensões
        // opcionais I/L/T/K conforme os bits.
        let Some(&first) = payload.first() else {
            return;
        };
        let mut offset = 1;
        if first & 0x80 != 0 {
            let Some(&extension) = payload.get(offset) else {
                return;
            };
            offset += 1;
            if extension & 0x80 != 0 {
                // PictureID: 1 byte, ou 2 se o bit M estiver setado.
                let Some(&picture_id) = payload.get(offset) else {
                    return;
                };
                offset += if picture_id & 0x80 != 0 { 2 } else { 1 };
            }
            if extension & 0x40 != 0 {
                offset += 1; // TL0PICIDX
            }
            if extension & 0x20 != 0 || extension & 0x10 != 0 {
                offset += 1; // TID/KEYIDX
            }
        }
        if offset >= payload.len() {
            return;
        }
        let frame = &payload[offset..];
        // Bit 0 do primeiro byte do frame VP8: 0 = keyframe (só no
        // primeiro fragmento, S=1 e PartID=0).
        if first & 0x10 != 0 && first & 0x0F == 0 && frame[0] & 0x01 == 0 {
            self.current_keyframe = true;
        }
        self.current.extend_from_slice(frame);
    }
}

/// Divide um fluxo H264 Annex-B (saída do ffmpeg) em access units,
/// usando AUD (NAL tipo 9) como fronteira quando presente.
#[derive(Default)]
pub struct AnnexBAccessUnits {
    buffer: Vec<u8>,
}

impl AnnexBAccessUnits {
    /// Alimenta bytes; devolve os access units completos (sem o AUD).
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        self.buffer.extend_from_slice(bytes);
        let mut units = Vec::new();
        while let Some((aud_start, _)) = find_aud(&self.buffer, 1) {
            let unit: Vec<u8> = self.buffer.drain(..aud_start).collect();
            let unit = strip_leading_aud(&unit);
            if !unit.is_empty() {
                units.push(unit);
            }
        }
        units
    }

    /// Esvazia o restante no fim do fluxo.
    pub fn finish(&mut self) -> Option<Vec<u8>> {
        let unit = strip_leading_aud(&std::mem::take(&mut self.buffer));
        (!unit.is_empty()).then_some(unit)
    }
}

fn nal_starts(buffer: &[u8]) -> Vec<(usize, usize)> {
    // (início do start code, início do NAL)
    let mut starts = Vec::new();
    let mut index = 0;
    while index + 3 <= buffer.len() {
        if buffer[index] == 0 && buffer[index + 1] == 0 {
            if buffer[index + 2] == 1 {
                starts.push((index, index + 3));
                index += 3;
                continue;
            }
            if index + 4 <= buffer.len() && buffer[index + 2] == 0 && buffer[index + 3] == 1 {
                starts.push((index, index + 4));
                index += 4;
                continue;
            }
        }
        index += 1;
    }
    starts
}

fn find_aud(buffer: &[u8], skip_first: usize) -> Option<(usize, usize)> {
    nal_starts(buffer)
        .into_iter()
        .skip(skip_first)
        .find(|&(_, nal)| buffer.get(nal).is_some_and(|byte| byte & 0x1F == 9))
}

fn strip_leading_aud(unit: &[u8]) -> Vec<u8> {
    let starts = nal_starts(unit);
    if let Some(&(start, nal)) = starts.first()
        && unit.get(nal).is_some_and(|byte| byte & 0x1F == 9)
    {
        if let Some(&(next_start, _)) = starts.get(1) {
            let mut stripped = unit[..start].to_vec();
            stripped.extend_from_slice(&unit[next_start..]);
            return stripped;
        }
        return Vec::new();
    }
    unit.to_vec()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    const SDP: &str = "v=0\r\n\
        m=audio 9 UDP/TLS/RTP/SAVPF 111 126\r\n\
        a=rtpmap:111 opus/48000/2\r\n\
        a=fmtp:111 minptime=10;useinbandfec=1\r\n\
        a=rtpmap:126 telephone-event/8000\r\n\
        m=video 9 UDP/TLS/RTP/SAVPF 96 97 98 102 103\r\n\
        a=rtpmap:96 VP8/90000\r\n\
        a=rtpmap:97 rtx/90000\r\n\
        a=fmtp:97 apt=96\r\n\
        a=rtpmap:98 VP9/90000\r\n\
        a=rtpmap:102 H264/90000\r\n\
        a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f\r\n\
        a=rtpmap:103 rtx/90000\r\n\
        a=fmtp:103 apt=102\r\n";

    #[test]
    fn opus_sdp_matches_lira_voice_parameters() {
        let transformed = lira_media_sdp(SDP);
        assert!(transformed.contains(
            "a=fmtp:111 minptime=10;useinbandfec=1;packetlossperc=10;usedtx=1;maxaveragebitrate=48000"
        ));
        assert!(transformed.contains("a=ptime:20"));
        assert!(transformed.contains("a=maxptime:60"));
        // H264 primeiro, depois VP9, VP8; rtx mantém posição relativa.
        assert!(transformed.contains("m=video 9 UDP/TLS/RTP/SAVPF 102 98 96 97 103"));
        assert!(transformed.contains("b=AS:15000"));
        assert!(transformed.contains(
            "a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f;x-google-start-bitrate=8000;x-google-max-bitrate=15000"
        ));
        assert!(
            transformed
                .contains("a=fmtp:96 x-google-start-bitrate=8000;x-google-max-bitrate=15000")
        );
    }

    #[test]
    fn media_offer_metadata_is_honest_about_sframe() {
        let offer = media_offer_signal("lira-ROOM-host", "mc_abc", "v=0");
        assert_eq!(offer["payload"]["type"], "media");
        assert_eq!(offer["payload"]["metadata"]["e2eeMedia"], false);
        assert_eq!(offer["payload"]["sdp"]["type"], "offer");
        let embedded = embedded_signal("lira-ROOM-peer-1", &offer);
        let (src, dst, inner) = parse_embedded_signal(&embedded).unwrap();
        assert_eq!(src, "lira-ROOM-peer-1");
        assert_eq!(dst, "lira-ROOM-host");
        assert_eq!(inner["payload"]["connectionId"], "mc_abc");
        assert!(parse_embedded_signal(&serde_json::json!({"__liraSignal": 1})).is_none());
        assert!(parse_embedded_signal(&serde_json::json!({"type": "PLAYER_JOIN"})).is_none());
    }

    #[test]
    fn glare_matches_lira_rule() {
        // Saída nossa + id menor: descarta a de entrada.
        assert!(drop_incoming_for_glare("a-peer", "b-peer", true));
        // Saída nossa + id maior: a de entrada substitui.
        assert!(!drop_incoming_for_glare("b-peer", "a-peer", true));
        // Existente de entrada: nova entrada substitui.
        assert!(!drop_incoming_for_glare("a-peer", "b-peer", false));
    }

    #[test]
    fn eligibility_zone_and_corridor_proximity() {
        let local = PlayerPosition::default();
        let near = PlayerPosition {
            x: 24.0,
            y: 19.0,
            ..Default::default()
        };
        assert!(call_eligible(&local, &near, false)); // distância 10
        let far = PlayerPosition {
            x: 29.0,
            y: 11.0,
            ..Default::default()
        };
        assert!(!call_eligible(&local, &far, false));
        assert!(call_eligible(&local, &far, true)); // histerese
        let zoned = PlayerPosition {
            x: 100.0,
            y: 100.0,
            zone_id: Some("zone:1".to_string()),
            house_id: None,
        };
        // Convidado no corredor não chama quem está numa zona.
        assert!(!call_eligible(&local, &zoned, false));
        let local_zoned = PlayerPosition {
            zone_id: Some("zone:1".to_string()),
            ..Default::default()
        };
        assert!(call_eligible(&local_zoned, &zoned, false));
    }

    /// Cenário relatado: host dentro de uma casa. O convidado sem mapa se
    /// posiciona na zona **e** na casa publicadas pelo host, então a
    /// elegibilidade vale nos dois sentidos mesmo com `house_id` conferido.
    #[test]
    fn eligibility_zone_matches_when_guest_follows_host_house() {
        let host = PlayerPosition {
            x: 42.0,
            y: 17.0,
            zone_id: Some("house-zone-furn-a".to_string()),
            house_id: Some("house-furn-a".to_string()),
        };
        let guest = host.clone(); // como `PLAYER_UPDATE` publica
        assert!(call_eligible(&guest, &host, false));
        assert!(call_eligible(&host, &guest, false));

        // Mesma zona em casas diferentes não basta: os ids de subzona do
        // Lira se repetem entre casas.
        let other_house = PlayerPosition {
            house_id: Some("house-furn-b".to_string()),
            ..host.clone()
        };
        assert!(!call_eligible(&guest, &other_house, false));

        // Zona diferente continua inelegível.
        let other_zone = PlayerPosition {
            zone_id: Some("house-zone-furn-b".to_string()),
            ..host.clone()
        };
        assert!(!call_eligible(&guest, &other_zone, false));
    }

    #[test]
    fn tone_encodes_and_decodes_with_energy() {
        let mut encoder = VoiceEncoder::new(Some(440.0)).unwrap();
        let mut decoder = VoiceDecoder::new();
        let mut energy = (0.0, 0.0);
        for _ in 0..10 {
            let frame = encoder.next_frame().unwrap();
            assert!(!frame.is_empty());
            energy = decoder.decode_energy(&frame).unwrap();
        }
        assert!(energy.0 > 0.05, "RMS do tom: {}", energy.0);
        assert!(energy.1 > 0.1);

        let mut silence = VoiceEncoder::new(None).unwrap();
        let mut decoder = VoiceDecoder::new();
        let mut energy = (1.0, 1.0);
        for _ in 0..10 {
            let frame = silence.next_frame().unwrap();
            energy = decoder.decode_energy(&frame).unwrap();
        }
        assert!(energy.0 < 0.01, "RMS do silêncio: {}", energy.0);
    }

    #[test]
    fn pcm_source_mute_discards_and_queue_is_capped() {
        let source = VoicePcmSource::new();
        assert!(!source.microphone());
        // Desligado: nada entra.
        assert_eq!(source.push(&[1000; 480]), 0);
        assert_eq!(source.queued_samples(), 0);

        source.set_microphone(true);
        assert_eq!(source.push(&[1000; 480]), 480);
        assert_eq!(source.push(&[]), 0);
        // Teto de 500 ms: excesso descarta o mais antigo.
        let big = vec![7_i16; MAX_VOICE_PCM_QUEUE_SAMPLES + 960];
        assert_eq!(source.push(&big), MAX_VOICE_PCM_QUEUE_SAMPLES);
        assert_eq!(source.queued_samples(), MAX_VOICE_PCM_QUEUE_SAMPLES);
        let mut cursor = VoicePcmCursor::default();
        let frame = source.take_frame(&mut cursor);
        assert!(frame.iter().all(|sample| *sample == 7));

        // Mute limpa a fila e volta a descartar.
        source.set_microphone(false);
        assert_eq!(source.queued_samples(), 0);
        assert_eq!(source.push(&[1000; 480]), 0);
        assert!(
            source
                .take_frame(&mut cursor)
                .iter()
                .all(|sample| *sample == 0)
        );
    }

    #[test]
    fn each_room_peer_receives_the_entire_microphone_stream() {
        let source = VoicePcmSource::new();
        source.set_microphone(true);
        let encoder = || VoiceEncoder::with_pcm(None, Some(source.clone())).unwrap();
        let mut a = encoder();
        let mut b = encoder();
        let mut decoder = VoiceDecoder::new();
        let tone: Vec<_> = (0..VOICE_FRAME_SAMPLES)
            .map(|i| ((i as f32 * std::f32::consts::TAU / 120.0).sin() * 8000.0) as i16)
            .collect();
        for i in 0..12 {
            source.push(&tone[..480]);
            source.push(&tone[480..]);
            let (first, second) = if i % 2 == 0 {
                (&mut a, &mut b)
            } else {
                (&mut b, &mut a)
            };
            let packet = first.next_frame().unwrap();
            assert_eq!(packet, second.next_frame().unwrap());
            assert!(decoder.decode_energy(&packet).unwrap().0 > 0.05);
        }
        // Nenhum trecho anterior à entrada ou ao mute pode reaparecer:
        // quem entra agora começa no fim do anel, igual a outro recém-chegado.
        source.push(&tone);
        let mut late = encoder();
        assert_eq!(late.next_frame().unwrap(), encoder().next_frame().unwrap());
        source.set_microphone(false);
        source.set_microphone(true);
        source.push(&tone[..480]);
        source.push(&tone[480..]);
        assert_eq!(a.next_frame().unwrap(), b.next_frame().unwrap());
    }

    #[test]
    fn pcm_source_ring_serves_independent_cursors_without_zero_padding() {
        let source = VoicePcmSource::new();
        source.set_microphone(true);
        let mut cursor_a = VoicePcmCursor::default();
        let mut cursor_b = VoicePcmCursor::default();

        // 10 ms (480 amostras) não completam 1 frame de 20 ms:
        // nunca preenche metade com zeros.
        source.push(&[1234_i16; 480]);
        assert!(source.take_frame_for(&mut cursor_a).is_none());
        assert!(source.take_frame_for(&mut cursor_b).is_none());

        // 20 ms acumulados (960 amostras): ambos os cursores leem exatamente
        // o mesmo primeiro frame completo sem roubar amostras um do outro.
        source.push(&[1234_i16; 480]);
        let frame_a = source.take_frame_for(&mut cursor_a).unwrap();
        let frame_b = source.take_frame_for(&mut cursor_b).unwrap();
        assert_eq!(frame_a, frame_b);
        assert!(frame_a.iter().all(|&s| s == 1234));

        // Com mais 480 amostras ainda não emite o próximo frame.
        source.push(&[5678_i16; 480]);
        assert!(source.take_frame_for(&mut cursor_a).is_none());
        source.push(&[5678_i16; 480]);
        let frame_a2 = source.take_frame_for(&mut cursor_a).unwrap();
        let frame_b2 = source.take_frame_for(&mut cursor_b).unwrap();
        assert_eq!(frame_a2, frame_b2);
        assert!(frame_a2.iter().all(|&s| s == 5678));

        // Um par travado volta ao último frame, sem atrasar os outros.
        for value in 1..=4 {
            source.push(&[value; VOICE_FRAME_SAMPLES]);
            assert_eq!(source.take_frame_for(&mut cursor_a).unwrap()[0], value);
        }
        assert_eq!(
            source.take_frame_for(&mut cursor_b).unwrap(),
            [4; VOICE_FRAME_SAMPLES]
        );
        assert!(source.take_frame_for(&mut cursor_b).is_none());
    }

    #[test]
    fn pcm_encoder_roundtrips_through_opus_and_mute_is_silence_not_tone() {
        let source = VoicePcmSource::new();
        // Tom configurado junto: com fonte PCM ele nunca pode vazar.
        let mut encoder = VoiceEncoder::with_pcm(Some(440.0), Some(source.clone())).unwrap();
        let mut decoder = VoiceDecoder::new();

        // Microfone desligado (padrão): silêncio/DTX, não tom.
        let mut energy = (1.0, 1.0);
        for _ in 0..10 {
            let frame = encoder.next_frame().unwrap();
            energy = pcm_energy(&decoder.decode_pcm(&frame).unwrap());
        }
        assert!(energy.0 < 0.01, "RMS do mute: {}", energy.0);

        // Microfone ligado: PCM real (senoide 220 Hz) atravessa o Opus.
        source.set_microphone(true);
        let mut phase = 0.0_f64;
        let mut pcm = Vec::new();
        for _ in 0..10 {
            for _ in 0..VOICE_FRAME_SAMPLES {
                pcm.push((phase.sin() * 0.5 * f64::from(i16::MAX)) as i16);
                phase += 2.0 * std::f64::consts::PI * 220.0 / 48_000.0;
            }
            assert_eq!(
                source.push(&pcm[pcm.len() - VOICE_FRAME_SAMPLES..]),
                VOICE_FRAME_SAMPLES
            );
            let frame = encoder.next_frame().unwrap();
            assert!(!frame.is_empty());
            let decoded = decoder.decode_pcm(&frame).unwrap();
            assert_eq!(decoded.len(), VOICE_FRAME_SAMPLES);
            energy = pcm_energy(&decoded);
        }
        assert!(energy.0 > 0.1, "RMS do PCM real: {}", energy.0);
        assert!(energy.1 > 0.2);

        // Fila vazia com microfone ligado: silêncio (sem tom, sem travar).
        let frame = encoder.next_frame().unwrap();
        assert_eq!(
            decoder.decode_pcm(&frame).unwrap().len(),
            VOICE_FRAME_SAMPLES
        );
    }

    #[test]
    fn voice_codec_rejects_out_of_bounds_frames_and_packets() {
        let mut encoder = VoiceEncoder::new(None).unwrap();
        assert!(encoder.encode_pcm(&[]).is_err());
        assert!(encoder.encode_pcm(&[0; 480]).is_err());
        assert!(
            encoder
                .encode_pcm(&vec![0; VOICE_FRAME_SAMPLES + 1])
                .is_err()
        );
        assert!(encoder.encode_pcm(&[0; VOICE_FRAME_SAMPLES]).is_ok());

        let mut decoder = VoiceDecoder::new();
        assert!(decoder.decode_pcm(&[]).is_none());
        assert!(decoder.decode_pcm(&vec![0_u8; 4097]).is_none());
        assert!(decoder.decode_pcm(&[0xff; 8]).is_none());
        assert_eq!(pcm_energy(&[]), (0.0, 0.0));
    }

    #[test]
    fn media_config_is_muted_reflects_real_microphone() {
        let tone = MediaConfig {
            voice_tone_hz: Some(440.0),
            ..Default::default()
        };
        assert!(!tone.is_muted());
        assert!(MediaConfig::default().is_muted());

        let source = VoicePcmSource::new();
        let config = MediaConfig {
            voice_tone_hz: Some(440.0),
            voice_pcm: Some(source.clone()),
            ..Default::default()
        };
        assert!(config.is_muted(), "mic desligado vence o tom");
        source.set_microphone(true);
        assert!(!config.is_muted());
    }

    #[test]
    fn h264_depacketizes_stap_a_and_fu_a() {
        let mut assembler = VideoFrameAssembler::default();
        // STAP-A com SPS(7) + PPS(8), sem marker.
        let stap = [0x78, 0, 3, 0x67, 0x42, 0x00, 0, 2, 0x68, 0xce];
        assert!(assembler.push("video/H264", &stap, false).is_none());
        // FU-A IDR (tipo 5) em dois fragmentos, marker no segundo.
        assert!(
            assembler
                .push("video/H264", &[0x7c, 0x85, 0x88, 0x84], false)
                .is_none()
        );
        let (frame, keyframe) = assembler
            .push("video/H264", &[0x7c, 0x45, 0x21], true)
            .unwrap();
        assert!(keyframe);
        assert_eq!(
            frame,
            [
                0, 0, 0, 1, 0x67, 0x42, 0x00, //
                0, 0, 0, 1, 0x68, 0xce, //
                0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21,
            ]
        );
        assert_eq!(assembler.frames, 1);
        assert_eq!(assembler.keyframes, 1);
    }

    #[test]
    fn h264_rtp_drops_corrupted_frame_on_loss_and_recovers_on_new_timestamp() {
        let mut assembler = VideoFrameAssembler::default();
        // Frame 1 perdeu o marker (timestamp 1000) -> não deve contaminar frame 2 (timestamp 2500).
        assert!(
            assembler
                .push_rtp("video/H264", 1000, false, &[0x7c, 0x85, 0x88], false)
                .is_none()
        );
        let (frame, keyframe) = assembler
            .push_rtp("video/H264", 2500, false, &[0x65, 0xaa, 0xbb], true)
            .unwrap();
        assert!(keyframe);
        assert_eq!(frame, [0, 0, 0, 1, 0x65, 0xaa, 0xbb]);

        // Frame 3 sofre perda no meio (seq_gap=true) -> descartado no marker.
        assert!(
            assembler
                .push_rtp("video/H264", 4000, false, &[0x7c, 0x81, 0x11], false)
                .is_none()
        );
        assert!(
            assembler
                .push_rtp("video/H264", 4000, true, &[0x7c, 0x41, 0x22], true)
                .is_none()
        );
        // FU-A sem bit S (perdeu início) -> descartado no marker.
        assert!(
            assembler
                .push_rtp("video/H264", 5500, true, &[0x7c, 0x41, 0x33], true)
                .is_none()
        );
        assert_eq!(assembler.frames, 1);
        assert_eq!(assembler.dropped_frames, 3);
    }

    #[test]
    fn rtp_reorder_reorders_packets_across_wrap_and_ignores_late_retransmissions() {
        let mut reorder = RtpReorderBuffer::default();
        let t0 = Instant::now();
        // Chegada fora de ordem atravessando wrap de 16 bits: 65534, 0, 65535, 1.
        let p1 = reorder.push(65534, 1000, false, vec![1], t0);
        assert_eq!(p1.len(), 1);
        assert!(!p1[0].seq_gap);

        // 0 chegou antes de 65535 -> fica no buffer aguardando 65535.
        let p2 = reorder.push(0, 1000, false, vec![3], t0 + Duration::from_millis(1));
        assert!(p2.is_empty());

        // 65535 chega -> libera 65535 e 0 em ordem perfeita sem seq_gap.
        let p3 = reorder.push(65535, 1000, false, vec![2], t0 + Duration::from_millis(2));
        assert_eq!(p3.len(), 2);
        assert_eq!(p3[0].payload, vec![2]);
        assert_eq!(p3[1].payload, vec![3]);
        assert!(!p3[0].seq_gap && !p3[1].seq_gap);

        // Retransmissão atrasada antiga (65520) não corrompe nem muda a sequência esperada.
        let late = reorder.push(65520, 500, true, vec![99], t0 + Duration::from_millis(3));
        assert!(late.is_empty());

        let p4 = reorder.push(1, 1000, true, vec![4], t0 + Duration::from_millis(4));
        assert_eq!(p4.len(), 1);
        assert_eq!(p4[0].payload, vec![4]);
        assert!(!p4[0].seq_gap);
    }

    #[test]
    fn rtp_reorder_advances_past_permanent_loss_with_seq_gap() {
        let mut reorder = RtpReorderBuffer::default();
        let t0 = Instant::now();
        assert_eq!(reorder.push(10, 1000, true, vec![10], t0).len(), 1);
        // Pacote 11 perdido; chegam pacotes 12 (ts=2000), 13 (ts=3000), 14 (ts=4000).
        assert!(
            reorder
                .push(12, 2000, true, vec![12], t0 + Duration::from_millis(16))
                .is_empty()
        );
        assert!(
            reorder
                .push(13, 3000, true, vec![13], t0 + Duration::from_millis(32))
                .is_empty()
        );
        let flushed = reorder.push(14, 4000, true, vec![14], t0 + Duration::from_millis(48));
        assert_eq!(flushed.len(), 3);
        assert!(flushed[0].seq_gap);
        assert_eq!(flushed[0].payload, vec![12]);
        assert!(!flushed[1].seq_gap);
        assert_eq!(flushed[1].payload, vec![13]);
        assert!(!flushed[2].seq_gap);
        assert_eq!(flushed[2].payload, vec![14]);
    }

    #[test]
    fn vp8_depacketizes_descriptor() {
        let mut assembler = VideoFrameAssembler::default();
        // X=1, S=1, PartID=0; extensão I=1 com PictureID de 1 byte;
        // frame keyframe (bit0=0).
        let payload = [0x90, 0x80, 0x2a, 0x10, 0x02, 0x00];
        let (frame, keyframe) = assembler.push("video/VP8", &payload, true).unwrap();
        assert!(keyframe);
        assert_eq!(frame, [0x10, 0x02, 0x00]);
    }

    #[test]
    fn annex_b_splits_access_units_on_aud() {
        let aud = [0, 0, 0, 1, 0x09, 0x10];
        let sps = [0, 0, 0, 1, 0x67, 0x42];
        let idr = [0, 0, 0, 1, 0x65, 0x88];
        let p = [0, 0, 0, 1, 0x41, 0x9a];
        let mut stream = Vec::new();
        for part in [aud, sps, idr, aud, p, aud] {
            stream.extend_from_slice(&part);
        }
        let mut splitter = AnnexBAccessUnits::default();
        // Alimenta em pedaços para exercitar fronteiras de chunk.
        let mut units = Vec::new();
        for chunk in stream.chunks(5) {
            units.extend(splitter.push(chunk));
        }
        assert_eq!(units.len(), 2);
        assert!(units[0].windows(2).any(|w| w == [0x65, 0x88]));
        assert!(units[1].windows(2).any(|w| w == [0x41, 0x9a]));
        assert!(splitter.finish().is_none());
    }

    #[test]
    fn stats_json_is_parseable() {
        let stats = MediaStats {
            peer_id: "lira-ROOM-host".to_string(),
            kind: "audio".to_string(),
            codec: "audio/opus".to_string(),
            packets: 50,
            bytes: 6000,
            audio_rms: 0.123456,
            audio_peak: 0.25,
            frames: 0,
            keyframes: 0,
        };
        let json = stats.to_json();
        assert_eq!(json["peerId"], "lira-ROOM-host");
        assert_eq!(json["packets"], 50);
        assert_eq!(json["audioRms"], 0.1235);
    }
}
