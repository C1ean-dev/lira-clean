use super::timing::Playout;
use super::video::AvcPicture;
use std::{
    collections::VecDeque,
    io,
    sync::Arc,
    time::{Duration, Instant},
};
pub const FRAME_SAMPLES: usize = 480;
const MAX_JPEG: usize = 640 * 480 * 3;
const MAX_AUDIO_QUEUE: usize = FRAME_SAMPLES * 12;

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Kind {
    Leave = 0,
    Join = 1,
    StopShare = 2,
    Share = 3,
    MuteMic = 4,
    OpenMic = 5,
    Mic = 6,
    WindowSound = 7,
    Picture = 8,
    VoiceLevel = 9,
    VoiceRequest = 10,
    PictureEnhanced = 11,
}

impl Kind {
    pub fn read(id: u8, size: usize) -> io::Result<Self> {
        match (id, size) {
            (0, 0) => Ok(Self::Leave),
            (1, 0) => Ok(Self::Join),
            (2, 0) => Ok(Self::StopShare),
            (3, 0) => Ok(Self::Share),
            (4, 0) => Ok(Self::MuteMic),
            (5, 0) => Ok(Self::OpenMic),
            (6, size) if size == FRAME_SAMPLES * 2 => Ok(Self::Mic),
            (7, size) if size == FRAME_SAMPLES * 2 => Ok(Self::WindowSound),
            (8, 1..=MAX_JPEG) => Ok(Self::Picture),
            (11, 1..=MAX_JPEG) => Ok(Self::PictureEnhanced),
            (9, 2) => Ok(Self::VoiceLevel),
            (10, 1) => Ok(Self::VoiceRequest),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Pacote local inválido",
            )),
        }
    }
}

#[derive(Default)]
pub struct Incoming {
    pub connected: bool,
    pub joined: bool,
    pub sharing: bool,
    pub microphone: bool,
    pub picture: Option<Vec<u8>>,
    pub window_level: f32,
    pub voice_level: f32,
    pub screen_datagram: bool,
    voice_gain: Option<f32>,
    live_gain: Option<f32>,
    enhancement_at: Option<Instant>,
    picture_arrivals: VecDeque<(Instant, usize)>,
    window_audio: VecDeque<f32>,
    voice_audio: VecDeque<f32>,
    playout: Playout,
    interframe: bool,
    next_picture: Option<u64>,
    needs_keyframe: bool,
    last_keyframe_request: Option<Instant>,
}

impl Incoming {
    pub fn connected() -> Self {
        Self {
            connected: true,
            ..Self::default()
        }
    }
    pub fn voice_gain(&self) -> f32 {
        self.voice_gain.unwrap_or(1.0)
    }

    pub fn set_voice_gain(&mut self, gain: f32) {
        self.voice_gain = Some(gain.clamp(0.0, 2.0));
    }

    pub fn live_gain(&self) -> f32 {
        self.live_gain.unwrap_or(1.0)
    }

    pub fn set_live_gain(&mut self, gain: f32) {
        self.live_gain = Some(gain.clamp(0.0, 2.0));
    }

    pub fn next_sample(&mut self) -> f32 {
        self.next_sample_with_voice(true)
    }

    pub fn next_sample_with_voice(&mut self, voice_enabled: bool) -> f32 {
        let voice = self.voice_audio.pop_front().unwrap_or_default() * self.voice_gain();
        let window = self.window_audio.pop_front().unwrap_or_default() * self.live_gain();
        (if voice_enabled {
            voice + window
        } else {
            window
        })
        .clamp(-1.0, 1.0)
    }

    pub fn receive(&mut self, kind: Kind, payload: Vec<u8>, joined: bool, quiet: bool) {
        self.receive_at(kind, payload, joined, quiet, None, Instant::now());
    }

    pub(super) fn receive_at(
        &mut self,
        kind: Kind,
        payload: Vec<u8>,
        joined: bool,
        quiet: bool,
        stamp: Option<i64>,
        now: Instant,
    ) {
        match kind {
            Kind::Join => self.joined = true,
            Kind::Leave => {
                let voice_gain = self.voice_gain;
                let live_gain = self.live_gain;
                *self = Self {
                    connected: true,
                    voice_gain,
                    live_gain,
                    ..Self::default()
                }
            }
            Kind::Share => self.sharing = true,
            Kind::StopShare => {
                self.sharing = false;
                self.clear_screen();
            }
            Kind::OpenMic => self.microphone = true,
            Kind::MuteMic => {
                self.microphone = false;
                self.voice_level = 0.0;
                self.voice_audio.clear();
            }
            Kind::Picture | Kind::PictureEnhanced if joined && self.joined && self.sharing => {
                if matches!(kind, Kind::PictureEnhanced) {
                    self.enhancement_at = Some(now);
                }
                self.picture_arrivals
                    .retain(|(time, _)| now.duration_since(*time) < Duration::from_secs(1));
                if self.picture_arrivals.len() == 120 {
                    self.picture_arrivals.pop_front();
                }
                self.picture_arrivals.push_back((now, payload.len()));
                if let Some(stamp) = stamp {
                    self.playout.video(stamp, payload, now);
                } else {
                    self.picture = Some(payload);
                }
            }
            Kind::Mic if joined && self.joined && self.microphone => {
                self.voice_level = receive_sound(&mut self.voice_audio, &payload, quiet);
            }
            Kind::WindowSound if joined && self.joined && self.sharing => {
                self.window_level =
                    receive_sound(&mut self.window_audio, &payload, quiet || stamp.is_some());
                if let Some(stamp) = stamp {
                    self.playout.audio(stamp, &payload, now, quiet);
                }
            }
            _ => {}
        }
    }

    pub fn clear_media(&mut self) {
        self.clear_screen();
        self.clear_voice();
    }

    pub fn take_picture(&mut self) -> Option<Vec<u8>> {
        self.take_picture_at(Instant::now())
    }

    pub(super) fn take_picture_at(&mut self, now: Instant) -> Option<Vec<u8>> {
        let packet = self.playout.picture(now).or_else(|| self.picture.take())?;
        if AvcPicture::is_interframe(&packet) {
            self.interframe = true;
            let Some(frame) = AvcPicture::read(&packet) else {
                self.invalidate_video();
                return None;
            };
            let number = frame.sequence?;
            if frame.temporal_layer == Some(1) {
                // Enhancement loss is harmless. It may be decoded only after
                // the base it references; intentional filtering needs no IDR.
                if self.next_picture != number.checked_add(1) {
                    return None;
                }
                return Some(packet);
            }
            if !frame.keyframe && self.next_picture != Some(number) {
                self.invalidate_video();
                return None;
            }
            self.next_picture = number.checked_add(1);
            self.needs_keyframe = false;
        } else {
            self.interframe = false;
            self.next_picture = None;
            self.needs_keyframe = false;
        }
        Some(packet)
    }

    pub fn invalidate_video(&mut self) {
        if self.interframe {
            self.next_picture = None;
            self.needs_keyframe = true;
        }
    }

    pub fn waiting_for_keyframe(&self) -> bool {
        self.interframe && self.next_picture.is_none()
    }

    pub(super) fn take_keyframe_request(&mut self, now: Instant) -> bool {
        if !self.needs_keyframe
            || self.last_keyframe_request.is_some_and(|last| {
                now.saturating_duration_since(last) < Duration::from_millis(500)
            })
        {
            return false;
        }
        self.needs_keyframe = false;
        self.last_keyframe_request = Some(now);
        true
    }

    pub(super) fn mix(&mut self, samples: &mut [f32], voice: bool, now: Instant) {
        let cursor = self.playout.audio_cursor(now, samples.len());
        let live_gain = self.live_gain();
        for (offset, sample) in samples.iter_mut().enumerate() {
            let timed = cursor.map_or(0.0, |cursor| {
                self.playout.sample(cursor.saturating_add(offset as i64)) * live_gain
            });
            *sample += (self.next_sample_with_voice(voice) + timed).clamp(-1.0, 1.0);
        }
    }

    pub(super) fn reset_playout(&mut self) {
        self.playout = Playout::default();
        self.invalidate_video();
    }

    pub fn receiving_enhancement(&self) -> bool {
        self.enhancement_at
            .is_some_and(|at| at.elapsed() < Duration::from_millis(700))
    }

    pub fn screen_uses_common_clock(&self) -> bool {
        self.playout.has_audio(Instant::now())
    }

    pub fn picture_rates(&self) -> (usize, usize) {
        let now = Instant::now();
        self.picture_arrivals
            .iter()
            .rev()
            .take_while(|(time, _)| now.duration_since(*time) < Duration::from_secs(1))
            .fold((0, 0), |(frames, bytes), (_, size)| {
                (frames + 1, bytes + size)
            })
    }

    pub fn clear_screen(&mut self) {
        self.screen_datagram = false;
        self.enhancement_at = None;
        self.interframe = false;
        self.next_picture = None;
        self.needs_keyframe = false;
        self.last_keyframe_request = None;
        self.reset_playout();
        self.picture = None;
        self.picture_arrivals.clear();
        self.window_level = 0.0;
        self.window_audio.clear();
    }

    pub fn clear_voice(&mut self) {
        self.voice_level = 0.0;
        self.voice_audio.clear();
    }
}

fn receive_sound(queue: &mut VecDeque<f32>, payload: &[u8], quiet: bool) -> f32 {
    if queue.len() >= MAX_AUDIO_QUEUE {
        queue.drain(..FRAME_SAMPLES);
    }
    let mut peak = 0.0_f32;
    for bytes in payload.as_chunks::<2>().0 {
        let sample = f32::from(i16::from_le_bytes(*bytes)) / 32768.0;
        peak = peak.max(sample.abs());
        if !quiet {
            queue.push_back(sample);
        }
    }
    peak
}

#[derive(Clone)]
pub struct Outgoing(Arc<SendMedia>);

type SendMedia = dyn Fn(Kind, Vec<u8>, bool, Instant) -> io::Result<()> + Send + Sync;

impl Outgoing {
    pub fn new(
        send: impl Fn(Kind, Vec<u8>, bool) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self::with_capture_time(move |kind, bytes, control, _| send(kind, bytes, control))
    }

    /// Preserva o instante real de captura para transportes de mídia externos.
    pub fn with_capture_time(
        send: impl Fn(Kind, Vec<u8>, bool, Instant) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(send))
    }

    pub fn media(&self, kind: Kind, bytes: Vec<u8>) {
        self.media_at(kind, bytes, Instant::now());
    }

    pub fn media_at(&self, kind: Kind, bytes: Vec<u8>, captured: Instant) {
        let _ = self.0(kind, bytes, false, captured);
    }

    pub fn control(&self, kind: Kind) -> io::Result<()> {
        self.0(kind, Vec::new(), true, Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_picture_blocks_dependents_until_an_idr() {
        let start = Instant::now();
        let mut incoming = Incoming::connected();
        incoming.receive(Kind::Join, Vec::new(), true, false);
        incoming.receive(Kind::Share, Vec::new(), true, false);
        let packet = |number, keyframe| {
            let nal: &[u8] = if keyframe {
                &[0, 0, 0, 1, 0x67, 100]
            } else {
                &[0, 0, 0, 1, 0x41, 0x80]
            };
            AvcPicture::wrap_interframe(96, 64, nal, number, keyframe)
        };
        for (number, keyframe) in [(0, true), (1, false), (3, false), (4, false)] {
            let Some(bytes) = packet(number, keyframe) else {
                panic!("test packet")
            };
            incoming.receive_at(
                Kind::Picture,
                bytes,
                true,
                false,
                Some(number as i64 * 480),
                start,
            );
        }
        let due = start + Duration::from_millis(205);
        for sequence in [0, 1] {
            assert_eq!(
                incoming
                    .take_picture_at(due)
                    .as_deref()
                    .and_then(AvcPicture::read)
                    .and_then(|picture| picture.sequence),
                Some(sequence),
            );
        }
        assert!(incoming.take_picture_at(due).is_none());
        assert!(incoming.waiting_for_keyframe());
        assert!(incoming.take_keyframe_request(due));
        assert!(incoming.take_picture_at(due).is_none());
        assert!(!incoming.take_keyframe_request(due));

        let Some(bytes) = packet(5, true) else {
            panic!("test IDR")
        };
        incoming.receive_at(Kind::Picture, bytes, true, false, Some(2_400), due);
        assert!(
            incoming
                .take_picture_at(due + Duration::from_millis(5))
                .is_some()
        );
        assert!(!incoming.waiting_for_keyframe());
        incoming.reset_playout();
        assert!(incoming.take_keyframe_request(due + Duration::from_millis(500)));
    }
    #[test]
    fn svc_base_survives_enhancement_filtering_and_requests_recovery_only_for_base_loss() {
        let mut rest = &include_bytes!("../../tests/fixtures/screen-vp9-svc.ivf")[32..];
        let mut frames = Vec::new();
        while let Some((header, data)) = rest.split_first_chunk::<12>() {
            let size = u32::from_le_bytes(
                header[..4]
                    .try_into()
                    .unwrap_or_else(|_| panic!("IVF size")),
            ) as usize;
            let (frame, tail) = data.split_at(size);
            frames.push(frame);
            rest = tail;
        }
        let mut incoming = Incoming {
            joined: true,
            sharing: true,
            ..Incoming::connected()
        };
        // No enhancement is required to decode consecutive base frames.
        for index in [0, 2, 4, 6] {
            incoming.picture = AvcPicture::wrap_svc(64, 48, frames[index], (index / 2) as u64, 0);
            assert!(incoming.take_picture().is_some());
            assert!(!incoming.waiting_for_keyframe());
        }
        // Rejoin the enhancement layer at the current base; no decoder reset.
        incoming.picture = AvcPicture::wrap_svc(64, 48, frames[7], 3, 1);
        assert!(incoming.take_picture().is_some());
        incoming.picture = AvcPicture::wrap_svc(64, 48, frames[10], 5, 0);
        assert!(incoming.take_picture().is_none());
        assert!(incoming.take_keyframe_request(Instant::now()));
        incoming.picture = AvcPicture::wrap_svc(64, 48, frames[0], 10, 0);
        assert!(incoming.take_picture().is_some());
        assert!(!incoming.waiting_for_keyframe());
    }
    #[test]
    fn svc_cross_lane_arrivals_keep_decode_order() {
        let start = Instant::now();
        let mut incoming = Incoming {
            joined: true,
            sharing: true,
            ..Incoming::connected()
        };
        for (base, layer, stamp) in [(0, 0, 0), (1, 0, 800), (0, 1, 400)] {
            let compressed = if base == 0 && layer == 0 {
                &[0x83, 0x49, 0x83, 0x42][..]
            } else {
                &[0x87][..]
            };
            let packet = AvcPicture::wrap_svc(64, 48, compressed, base, layer)
                .unwrap_or_else(|| panic!("SVC packet"));
            incoming.receive_at(
                if layer == 0 {
                    Kind::Picture
                } else {
                    Kind::PictureEnhanced
                },
                packet,
                true,
                false,
                Some(stamp),
                start,
            );
        }
        let due = start + Duration::from_millis(180);
        for (base, layer) in [(0, 0), (0, 1), (1, 0)] {
            let packet = incoming
                .take_picture_at(due)
                .unwrap_or_else(|| panic!("due picture"));
            let picture = AvcPicture::read(&packet).unwrap_or_else(|| panic!("valid picture"));
            assert_eq!(
                (picture.sequence, picture.temporal_layer),
                (Some(base), Some(layer))
            );
        }
        assert!(!incoming.waiting_for_keyframe());
    }
}
