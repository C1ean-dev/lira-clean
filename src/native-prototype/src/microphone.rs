use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering::Relaxed},
};

use lira_clean::social::Audio;
use nnnoiseless::DenoiseState;

use crate::link::FRAME_SAMPLES;

pub const STEREO_FIXTURE: &str = "fixture-stereo";
pub const VOICE_FIXTURE: &str = "fixture-voice";

// nnnoiseless synthesizes the previous 10 ms block (overlap-add). Keep the
// matching input so a weak consonant can be restored without adding an echo.
struct SpeechFilter {
    denoiser: Box<DenoiseState<'static>>,
    previous: [f32; FRAME_SAMPLES],
    gain: f32,
    dry_mix: f32,
    hold: u8,
}

impl SpeechFilter {
    fn new() -> Self {
        Self {
            denoiser: DenoiseState::new(),
            previous: [0.0; FRAME_SAMPLES],
            gain: 1.0,
            dry_mix: 0.0,
            hold: 0,
        }
    }

    fn process(&mut self, input: [f32; FRAME_SAMPLES]) -> [f32; FRAME_SAMPLES] {
        let mut output = [0.0; FRAME_SAMPLES];
        let probability = self
            .denoiser
            .process_frame(&mut output, &input.map(|sample| sample * 32768.0));
        let mut output = output.map(|sample| sample / 32768.0);
        self.level_voice(&mut output, probability);
        self.previous = input;
        output
    }

    fn level_voice(&mut self, output: &mut [f32; FRAME_SAMPLES], probability: f32) {
        let rms = |samples: &[f32; FRAME_SAMPLES]| {
            (samples.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32).sqrt()
        };
        let wet = rms(output);
        let dry = rms(&self.previous);
        let mut gain = self.gain;
        // VAD controls compensation only, never whether a frame is sent.
        // Aim for -20 dBFS, with at most +12 dB before the user's slider.
        if probability >= 0.5 && wet >= 0.002 {
            self.hold = 15;
            let target = (0.1 / wet).clamp(1.0, 4.0);
            gain += (target - gain) * if target < gain { 0.5 } else { 0.2 };
        } else if self.hold > 0 {
            self.hold -= 1;
        } else {
            gain += (1.0 - gain) * 0.2;
        }

        // Only soften deep suppression within speech. Fade back to fully
        // denoised audio over 150 ms instead of gating quiet syllable endings.
        let mix = (0.25 - wet / dry.max(0.002)).max(0.0) * f32::from(self.hold) / 15.0;
        for (i, sample) in output.iter_mut().enumerate() {
            let t = (i + 1) as f32 / FRAME_SAMPLES as f32;
            let blend = self.dry_mix + t * (mix - self.dry_mix);
            *sample += blend * (self.previous[i] - *sample);
            *sample *= self.gain + t * (gain - self.gain);
        }
        self.gain = gain;
        self.dry_mix = mix;
    }
}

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
    filter: Option<SpeechFilter>,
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
            frame = self
                .filter
                .get_or_insert_with(SpeechFilter::new)
                .process(frame);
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
        let requested = if percent <= 100 {
            f32::from(percent) / 100.0
        } else {
            (f32::from(percent - 100) * 0.03).exp2()
        };
        self.limit = if self.filter.is_none() && percent <= 100 {
            8.0
        } else {
            (self.limit * 1.05).min(0.95 / peak.max(0.001))
        };
        let gain = requested.min(self.limit);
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
    if input == VOICE_FIXTURE
        && let Some(mic) = mic
    {
        // Quiet synthetic vowel with varying pitch and syllable stress.
        use std::f32::consts::TAU;
        let stereo = std::array::from_fn(|_| {
            let t = *time as f32 / 48_000.0;
            *time = (*time + 1) % 24_000;
            let phase = TAU * (124.0 * t + 2.0 * (1.0 - (TAU * 2.0 * t).cos()));
            let wave = phase.sin()
                + 0.9 * (2.0 * phase).sin()
                + 0.8 * (4.0 * phase).sin()
                + 0.7 * (5.0 * phase).sin()
                + 0.5 * (12.0 * phase).sin()
                + 0.4 * (18.0 * phase).sin();
            [0.012 * wave * (0.75 + 0.25 * (TAU * 4.0 * t).sin()); 2]
        });
        return mic.capture(&stereo);
    }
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
    fn quiet_voice_survives_rnnoise_and_opus_without_dropping_syllables() {
        use lira_clean::lira_compat::media::{VoiceDecoder, VoiceEncoder, VoicePcmSource};
        let source = VoicePcmSource::new();
        source.set_microphone(true);
        let mut encoder = VoiceEncoder::with_pcm(None, Some(source.clone())).unwrap();
        let mut decoder = VoiceDecoder::new();
        let mut mic = Microphone::new(&Audio::default(), Arc::new(AtomicU32::new(0)));
        let mut time = 0;
        for packet in 0..100 {
            for _ in 0..2 {
                let frame = fixture_frame(&mut time, Some(&mut mic), VOICE_FIXTURE);
                source.push(&frame.map(|s| (s * 32767.0).round() as i16));
            }
            let (rms, peak) = decoder
                .decode_energy(&encoder.next_frame().unwrap())
                .unwrap();
            // Allow the denoiser, gain ramp and Opus lookahead to settle.
            if packet >= 5 {
                assert!(rms > 0.02, "weak or missing voice at {packet}: {rms}");
                assert!(peak < 0.2, "excessive boost at {packet}: {peak}");
            }
        }
    }

    #[test]
    fn compensation_preserves_a_suppressed_ending_then_releases_background() {
        let mut filter = SpeechFilter::new();
        filter.previous.fill(0.02);
        for _ in 0..20 {
            filter.level_voice(&mut [0.02; FRAME_SAMPLES], 0.9);
        }
        let mut ending = [0.0; FRAME_SAMPLES];
        filter.level_voice(&mut ending, 0.0);
        assert!(ending[FRAME_SAMPLES - 1] > 0.01);
        for _ in 0..50 {
            ending.fill(0.0);
            filter.level_voice(&mut ending, 0.0);
        }
        assert_eq!(ending, [0.0; FRAME_SAMPLES]);
        assert!((filter.gain - 1.0).abs() < 0.005);
    }

    #[test]
    fn automatic_gain_respects_mute_and_limits_loud_peaks_at_unity() {
        let mut mic = Microphone::new(&Audio::default(), Arc::new(AtomicU32::new(0)));
        let mut time = 0;
        for _ in 0..40 {
            fixture_frame(&mut time, Some(&mut mic), VOICE_FIXTURE);
        }
        let mut loud = [0.0; FRAME_SAMPLES];
        loud[10] = 2.0;
        mic.process(&mut loud);
        assert!((loud[10] - 0.95).abs() < 1e-6);
        mic.settings.gain.store(0, Relaxed);
        let muted = fixture_frame(&mut time, Some(&mut mic), VOICE_FIXTURE);
        assert_eq!(muted, [0.0; FRAME_SAMPLES]);
        assert_eq!(f32::from_bits(mic.level.load(Relaxed)), 0.0);
    }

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
