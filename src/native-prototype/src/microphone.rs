use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering::Relaxed},
};

use lira_clean::social::Audio;
use nnnoiseless::DenoiseState;

use crate::link::FRAME_SAMPLES;

pub const STEREO_FIXTURE: &str = "fixture-stereo";

pub struct MicSettings {
    gain: AtomicU16,
    noise: AtomicBool,
}

impl MicSettings {
    pub fn update(&self, audio: &Audio) {
        self.gain.store(audio.microphone, Relaxed);
        self.noise.store(audio.noise, Relaxed);
    }
}

pub struct Microphone {
    pub settings: Arc<MicSettings>,
    level: Arc<AtomicU32>,
    limit: f32,
    channel: usize,
    filter: Option<Box<DenoiseState<'static>>>,
}

impl Microphone {
    pub fn new(audio: &Audio, level: Arc<AtomicU32>) -> Self {
        Self {
            settings: Arc::new(MicSettings {
                gain: AtomicU16::new(audio.microphone),
                noise: AtomicBool::new(audio.noise),
            }),
            level,
            limit: 8.0,
            channel: 0,
            filter: None,
        }
    }

    // Averaging delayed copies of the same voice creates spectral notches.
    // Stick to one capsule unless the other has at least 12 dB more energy.
    fn select_channel(&mut self, stereo: &[[f32; 2]; FRAME_SAMPLES]) -> [f32; FRAME_SAMPLES] {
        let mut energy = [0.0; 2];
        for [left, right] in stereo {
            energy[0] += left * left;
            energy[1] += right * right;
        }
        let other = 1 - self.channel;
        if energy[other] > 16.0 * energy[self.channel]
            && energy[other] > FRAME_SAMPLES as f32 * 1e-8
        {
            self.channel = other;
        }
        std::array::from_fn(|i| stereo[i][self.channel].clamp(-1.0, 1.0))
    }

    pub(crate) fn capture(&mut self, stereo: &[[f32; 2]; FRAME_SAMPLES]) -> [f32; FRAME_SAMPLES] {
        let mut frame = self.select_channel(stereo);
        if self.settings.noise.load(Relaxed) {
            let filter = self.filter.get_or_insert_with(DenoiseState::new);
            let mut filtered = [0.0; FRAME_SAMPLES];
            filter.process_frame(&mut filtered, &frame.map(|sample| sample * 32768.0));
            frame = filtered.map(|sample| sample / 32768.0);
        } else {
            self.filter = None;
        }
        self.process(&mut frame);
        frame
    }

    fn process(&mut self, frame: &mut [f32; FRAME_SAMPLES]) {
        let percent = self.settings.gain.load(Relaxed);
        let peak = frame.iter().fold(0.0_f32, |p, s| p.max(s.abs()));
        // Linear through unity, then up to three doublings (+18 dB) at 200%.
        // Limit the whole 10 ms block to preserve the waveform. Recover slowly
        // after loud syllables instead of jumping back to full boost.
        let gain = if percent <= 100 {
            self.limit = 8.0;
            f32::from(percent) / 100.0
        } else {
            let requested = (f32::from(percent - 100) * 0.03).exp2();
            self.limit = (self.limit * 1.05).min(0.95 / peak.max(0.001));
            requested.min(self.limit)
        };
        for sample in frame {
            *sample *= gain;
        }
        self.level.store((peak * gain).min(1.0).to_bits(), Relaxed);
    }
}

pub(crate) fn fixture_frame(
    time: &mut u32,
    mic: Option<&mut Microphone>,
    input: &str,
) -> [f32; FRAME_SAMPLES] {
    if input == STEREO_FIXTURE
        && let Some(mic) = mic
    {
        // Two capsules 12 samples apart. Averaging would erase the 2 kHz tone.
        let stereo = std::array::from_fn(|i| {
            let phase = std::f32::consts::TAU * (i % 24) as f32 / 24.0;
            let sample = phase.sin() * 0.04;
            [sample, -sample]
        });
        return mic.capture(&stereo);
    }
    // The basic connectivity probe must stay audible even with RNNoise enabled.
    let mut frame = std::array::from_fn(|_| {
        let angle = std::f32::consts::TAU * 480.0 * *time as f32 / 48_000.0;
        *time = (*time + 1) % 48_000;
        angle.sin() * 0.25
    });
    if let Some(mic) = mic {
        mic.process(&mut frame);
    }
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_stereo_keeps_both_voice_frequencies_and_stays_on_one_channel() {
        let audio = Audio {
            noise: false,
            ..Audio::default()
        };
        let mut mic = Microphone::new(&audio, Arc::new(AtomicU32::new(0)));
        let wave = |i: usize| {
            let phase = std::f32::consts::TAU * (i % 120) as f32 / 120.0;
            0.03 * phase.sin() + 0.02 * (6.0 * phase).sin()
        };
        let stereo = std::array::from_fn(|i| [wave(i), wave(i + 110)]);
        let expected = stereo.map(|pair| pair[0]);
        assert_eq!(mic.capture(&stereo), expected);
        let louder_right = stereo.map(|[l, r]| [l, r * 1.2]);
        assert_eq!(mic.capture(&louder_right), expected);
        let right_only = stereo.map(|[_, r]| [0.0, r]);
        assert_eq!(mic.capture(&right_only), stereo.map(|pair| pair[1]));
    }

    #[test]
    fn stereo_probe_survives_phase_cancellation_and_live_filter_changes() {
        let mut audio = Audio::default();
        let mut mic = Microphone::new(&audio, Arc::new(AtomicU32::new(0)));
        let mut time = 0;
        for noise in [false, true, false] {
            audio.noise = noise;
            mic.settings.update(&audio);
            let mut peak = 0.0;
            for _ in 0..60 {
                let frame = fixture_frame(&mut time, Some(&mut mic), STEREO_FIXTURE);
                peak = frame.iter().fold(0.0_f32, |p, s| p.max(s.abs()));
            }
            if noise {
                assert!(peak < 0.01, "filtered tone: {peak}");
            } else {
                assert!((peak - 0.04).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn live_gain_preserves_unity_and_mute_and_boosts_quiet_input() {
        let level = Arc::new(AtomicU32::new(0));
        let mut mic = Microphone::new(&Audio::default(), Arc::clone(&level));
        for (percent, expected) in [(100, 0.01), (50, 0.005), (200, 0.08), (0, 0.0)] {
            mic.settings.gain.store(percent, Relaxed);
            let mut frame = [-0.01; FRAME_SAMPLES];
            mic.process(&mut frame);
            assert!((frame[0] + expected).abs() < 1e-6);
            assert_eq!(f32::from_bits(level.load(Relaxed)), frame[0].abs());
        }
    }

    #[test]
    fn loud_peak_limits_the_whole_frame_and_boost_recovers_gradually() {
        let mut mic = Microphone::new(
            &Audio {
                microphone: 200,
                ..Audio::default()
            },
            Arc::new(AtomicU32::new(0)),
        );
        let mut frame = [0.4; FRAME_SAMPLES];
        frame[17] = -0.8;
        mic.process(&mut frame);
        assert!((frame[17] + 0.95).abs() < 1e-6);
        assert_eq!(frame[0], -frame[17] / 2.0);
        let mut quiet = [0.01; FRAME_SAMPLES];
        mic.process(&mut quiet);
        assert!((0.01..0.02).contains(&quiet[0]));
        for _ in 0..50 {
            quiet.fill(0.01);
            mic.process(&mut quiet);
        }
        assert!((quiet[0] - 0.08).abs() < 1e-6);
    }
}
