//! Shared playout clock for timestamped Internet screen media.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use super::{link::FRAME_SAMPLES, video::AvcPicture};

const RATE: i64 = 48_000;
const PREROLL: i64 = RATE * 160 / 1000;
const MAX_AHEAD: i64 = RATE / 2;
// Cover the whole 500 ms admission window even at 120 pictures/s. Eight
// slots could discard every picture before its scheduled playout time after
// the audio channel initially buffered packets. Keep a separate byte limit.
const MAX_VIDEO_FRAMES: usize = 64;
const MAX_VIDEO_BYTES: usize = 2 * 1024 * 1024;
const VIDEO_LATE: i64 = RATE * 80 / 1000;
const CORRECTION: i64 = RATE / 1000;
const TIMESTAMPED: u64 = 1 << 63;

pub(super) fn ticks(duration: Duration) -> i64 {
    (duration.as_nanos() * RATE as u128 / 1_000_000_000).min(i64::MAX as u128) as i64
}

pub(super) fn timestamp(sequence: u64) -> Option<i64> {
    (sequence & TIMESTAMPED != 0).then_some((sequence & !TIMESTAMPED) as i64)
}

pub(super) fn sequence(tick: i64) -> u64 {
    TIMESTAMPED | tick.max(0) as u64
}

struct Clock {
    origin: Instant,
    offset: i64,
    last_packet: Instant,
    adjustment_at: Instant,
    minimum_offset: i64,
}

impl Clock {
    fn position(&self, now: Instant) -> i64 {
        ticks(now.saturating_duration_since(self.origin)).saturating_sub(self.offset)
    }

    fn observe(&mut self, stamp: i64, now: Instant) {
        let candidate = ticks(now.saturating_duration_since(self.origin))
            .saturating_sub(stamp)
            .saturating_add(PREROLL);
        self.minimum_offset = self.minimum_offset.min(candidate);
        self.last_packet = now;
        if now.saturating_duration_since(self.adjustment_at) >= Duration::from_secs(1) {
            // Arrival spikes should not move the clock for both tracks. Use
            // the earliest transit estimate in the window and correct slowly.
            let correction = self.minimum_offset.saturating_sub(self.offset);
            self.offset = self
                .offset
                .saturating_add(correction.clamp(-CORRECTION, CORRECTION));
            self.minimum_offset = i64::MAX;
            self.adjustment_at = now;
        }
    }
}

#[derive(Default)]
pub(super) struct Playout {
    clock: Option<Clock>,
    audio: VecDeque<(i64, Box<[i16; FRAME_SAMPLES]>)>,
    audio_next: Option<i64>,
    last_audio: Option<Instant>,
    video: VecDeque<(i64, Vec<u8>)>,
}

impl Playout {
    fn admit(&mut self, stamp: i64, now: Instant, late: i64) -> bool {
        if self.clock.as_ref().is_some_and(|clock| {
            now.saturating_duration_since(clock.last_packet) >= Duration::from_secs(1)
        }) {
            *self = Self::default();
        }
        let clock = self.clock.get_or_insert_with(|| Clock {
            origin: now,
            offset: PREROLL.saturating_sub(stamp),
            last_packet: now,
            adjustment_at: now,
            minimum_offset: i64::MAX,
        });
        let ahead = stamp.saturating_sub(clock.position(now));
        if !(-late..=MAX_AHEAD).contains(&ahead) {
            return false;
        }
        clock.observe(stamp, now);
        true
    }

    pub(super) fn audio(&mut self, stamp: i64, pcm: &[u8], now: Instant, quiet: bool) {
        if pcm.len() != FRAME_SAMPLES * 2 || !self.admit(stamp, now, FRAME_SAMPLES as i64) {
            return;
        }
        self.last_audio = Some(now);
        if quiet {
            return;
        }
        let bytes = pcm.as_chunks::<2>().0;
        self.audio.push_back((
            stamp,
            Box::new(std::array::from_fn(|index| {
                i16::from_le_bytes(bytes[index])
            })),
        ));
        if self.audio.len() > 32 {
            self.audio.pop_front();
        }
    }

    pub(super) fn video(&mut self, stamp: i64, jpeg: Vec<u8>, now: Instant) {
        if self.admit(stamp, now, VIDEO_LATE) {
            // Base and enhancement travel on different subscriptions. Arrival
            // order must not reverse their decoding dependencies.
            let index = self.video.partition_point(|(time, _)| *time <= stamp);
            self.video.insert(index, (stamp, jpeg));
            let mut bytes: usize = self.video.iter().map(|(_, frame)| frame.len()).sum();
            while self.video.len() > MAX_VIDEO_FRAMES || bytes > MAX_VIDEO_BYTES {
                if let Some((_, frame)) = self.video.pop_front() {
                    bytes -= frame.len();
                } else {
                    break;
                }
            }
        }
    }

    pub(super) fn cursor(&self, now: Instant) -> Option<i64> {
        Some(self.clock.as_ref()?.position(now))
    }

    pub(super) fn audio_cursor(&mut self, now: Instant, samples: usize) -> Option<i64> {
        let position = self.cursor(now)?;
        let start = self.audio_next.map_or(position, |next| {
            let drift = position.saturating_sub(next);
            if drift.unsigned_abs() > PREROLL as u64 / 2 {
                position
            } else {
                next.saturating_add(drift.clamp(-1, 1))
            }
        });
        self.audio_next = Some(start.saturating_add(samples as i64));
        Some(start)
    }

    pub(super) fn has_audio(&self, now: Instant) -> bool {
        self.last_audio
            .is_some_and(|last| now.saturating_duration_since(last) < Duration::from_millis(500))
    }

    pub(super) fn sample(&mut self, cursor: i64) -> f32 {
        while let Some((stamp, frame)) = self.audio.front() {
            let index = cursor.saturating_sub(*stamp);
            if index < 0 {
                break;
            }
            if let Some(value) = frame.get(index as usize) {
                return f32::from(*value) / 32768.0;
            }
            self.audio.pop_front();
        }
        0.0
    }

    pub(super) fn picture(&mut self, now: Instant) -> Option<Vec<u8>> {
        let cursor = self.cursor(now)?;
        let mut latest = None;
        while self
            .video
            .front()
            .is_some_and(|(stamp, _)| *stamp <= cursor)
        {
            if self.video.front().is_some_and(|(stamp, frame)| {
                AvcPicture::is_interframe(frame) && cursor.saturating_sub(*stamp) <= VIDEO_LATE
            }) {
                // Dependent pictures must reach the decoder in order.
                return self.video.pop_front().map(|(_, frame)| frame);
            }
            if let Some((stamp, frame)) = self.video.pop_front()
                && cursor.saturating_sub(stamp) <= VIDEO_LATE
            {
                latest = Some(frame);
            }
        }
        latest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measure(playout: &mut Playout, start: Instant, first_stamp: i64) {
        const MARKERS: usize = 20;
        let mut audio = [None; MARKERS];
        let mut video = [None; MARKERS];
        let mut deliveries = Vec::new();
        for marker in 0..MARKERS {
            let capture_ms = marker as u64 * 80;
            let stamp = first_stamp + ticks(Duration::from_millis(capture_ms));
            if marker != 3 {
                deliveries.push((capture_ms + [20, 60, 30][marker % 3], stamp, marker, true));
            }
            if marker != 7 {
                deliveries.push((capture_ms + [85, 130, 65][marker % 3], stamp, marker, false));
            }
        }
        deliveries.sort_unstable();
        let mut deliveries = deliveries.into_iter().peekable();
        let mut next_audio = 0;
        for ms in 0..1_800 {
            let now = start + Duration::from_millis(ms);
            while deliveries
                .peek()
                .is_some_and(|(arrival, _, _, _)| *arrival == ms)
            {
                let Some((_, stamp, marker, sound)) = deliveries.next() else {
                    break;
                };
                if sound {
                    let mut pcm = [0; FRAME_SAMPLES * 2];
                    pcm[..2].copy_from_slice(&(1_000 * (marker as i16 + 1)).to_le_bytes());
                    playout.audio(stamp, &pcm, now, false);
                } else {
                    playout.video(stamp, vec![marker as u8], now);
                }
            }
            if let Some(cursor) = playout.audio_cursor(now, 48) {
                for index in 0..48 {
                    let value = (playout.sample(cursor + index) * 32768.0) as i16;
                    if value != 0 {
                        let marker = (value / 1_000 - 1) as usize;
                        if audio[marker].is_none() {
                            audio[marker] = Some(ms);
                            next_audio += 1;
                        }
                    }
                }
            }
            if let Some(frame) = playout.picture(now) {
                video[usize::from(frame[0])] = Some(ms);
            }
        }
        assert_eq!(next_audio, MARKERS - 1);
        assert!(audio[3].is_none() && video[7].is_none());
        for (index, (audio, video)) in audio.into_iter().zip(video).enumerate() {
            if index != 3 && index != 7 {
                assert!(
                    matches!((audio, video), (Some(a), Some(v)) if a.abs_diff(v) <= 3),
                    "marker {index}: audio {audio:?}, video {video:?}"
                );
            }
        }
    }

    #[test]
    fn markers_stay_within_three_ms_before_device_output_with_jitter_loss_and_reconnect() {
        let now = Instant::now();
        let mut playout = Playout::default();
        measure(&mut playout, now, 48_000);
        // The receiver clears its scheduled data when the video route fails.
        playout = Playout::default();
        assert!(playout.picture(now + Duration::from_secs(2)).is_none());
        measure(&mut playout, now + Duration::from_secs(3), 192_000);
    }

    #[test]
    fn clock_corrects_drift_without_following_arrival_spikes() {
        let now = Instant::now();
        let mut playout = Playout::default();
        for step in 0..=80 {
            let capture = Duration::from_millis(step * 100);
            let stamp = ticks(capture) + step as i64 * 3;
            let jitter = if step % 3 == 0 { 0 } else { 35 };
            let arrival = now + capture + Duration::from_millis(jitter);
            assert!(playout.admit(stamp, arrival, 0));
        }
        let end = now + Duration::from_secs(8);
        let expected = 8 * RATE + 80 * 3 - PREROLL;
        assert!(
            playout
                .cursor(end)
                .is_some_and(|cursor| cursor.abs_diff(expected) <= 48)
        );
    }

    #[test]
    fn timed_sequence_keeps_old_media_payloads_compatible() {
        assert_eq!(timestamp(70), None);
        assert_eq!(timestamp(sequence(48_000)), Some(48_000));
        assert!(sequence(48_001) > sequence(48_000));
    }
    #[test]
    fn a_delayed_first_audio_packet_does_not_starve_video_playout() {
        let start = Instant::now();
        let mut playout = Playout::default();
        // The first audio frame spent 160 ms establishing its independent
        // DataChannel. Subsequent audio and video arrive promptly.
        let pcm = [0; FRAME_SAMPLES * 2];
        playout.audio(0, &pcm, start, true);
        let mut displayed = 0;
        for step in 0..100 {
            let now = start + Duration::from_millis(step * 30);
            let stamp = ticks(Duration::from_millis(160 + step * 30));
            playout.audio(stamp, &pcm, now, true);
            playout.video(stamp, vec![step as u8], now);
            if playout.picture(now).is_some() {
                displayed += 1;
            }
        }
        assert!(
            displayed >= 80,
            "an early audio backlog must not permanently starve current video: {displayed}"
        );
    }
}
