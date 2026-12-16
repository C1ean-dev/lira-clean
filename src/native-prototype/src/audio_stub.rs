//! Áudio fora do Windows: mesma API de `audio.rs`, sem captura/saída reais.
//!
//! As fontes de fixture (tom sintético dos testes) funcionam igual; as
//! fontes de dispositivo reportam indisponibilidade pelo canal de status
//! em vez de fingir um microfone. A reprodução drena o mixer e descarta
//! as amostras, para as filas de voz recebida não acumularem atraso.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
        mpsc::Sender,
    },
    thread,
    time::Duration,
};

use lira_clean::social::Audio;

use crate::link::{FRAME_SAMPLES, Incoming, Kind, Outgoing};
use crate::microphone::fixture_frame;
pub use crate::microphone::{MicSettings, Microphone, STEREO_FIXTURE, VOICE_FIXTURE};

#[derive(Clone, Copy)]
pub enum Source {
    Microphone,
    Window(u32),
    System,
    Fixture,
    FixtureMicrophone,
}

impl Source {
    fn kind(self) -> Kind {
        match self {
            Self::Microphone | Self::FixtureMicrophone => Kind::Mic,
            Self::Window(_) | Self::System | Self::Fixture => Kind::WindowSound,
        }
    }
}

pub struct Job(Arc<AtomicBool>);

impl Job {
    fn start(run: impl FnOnce(&AtomicBool) + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let running = Arc::clone(&stop);
        thread::spawn(move || run(&running));
        Self(stop)
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
    }
}

pub fn capture(
    source: Source,
    output: Outgoing,
    result: Sender<std::result::Result<(), String>>,
) -> Job {
    let audio = Audio::default();
    let mic = Microphone::new(&audio, Arc::new(AtomicU32::new(0)));
    capture_with(source, output, result, audio, mic)
}

pub fn capture_with(
    source: Source,
    output: Outgoing,
    result: Sender<std::result::Result<(), String>>,
    preferences: Audio,
    mut mic: Microphone,
) -> Job {
    Job::start(move |stop| {
        if matches!(source, Source::Fixture | Source::FixtureMicrophone) {
            let _ = result.send(Ok(()));
            let mut time = 0_u32;
            while !stop.load(Relaxed) {
                let frame = fixture_frame(
                    &mut time,
                    matches!(source, Source::FixtureMicrophone).then_some(&mut mic),
                    &preferences.input,
                );
                output.media(source.kind(), pcm(&frame));
                thread::sleep(Duration::from_millis(10));
            }
        } else {
            let _ = result.send(Err("Captura de áudio indisponível nesta plataforma.".into()));
        }
    })
}

fn pcm(frame: &[f32; FRAME_SAMPLES]) -> Vec<u8> {
    frame
        .iter()
        .flat_map(|sample| ((sample.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_le_bytes())
        .collect()
}

pub fn play(incoming: Arc<Mutex<Incoming>>, error: Sender<String>) -> Job {
    play_mixed(
        Audio::default(),
        Arc::new(AtomicU32::new(0)),
        error,
        move |frames| {
            if let Ok(mut received) = incoming.lock() {
                for sample in frames {
                    *sample = received.next_sample();
                }
            }
        },
    )
}

pub fn play_mixed(
    _preferences: Audio,
    _microphone: Arc<AtomicU32>,
    _error: Sender<String>,
    mix: impl Fn(&mut [f32]) + Send + 'static,
) -> Job {
    // Sem saída física fora do Windows: consome o mixer em tempo real e
    // descarta, mantendo os indicadores de voz recebida honestos.
    Job::start(move |stop| {
        let mut frames = [0.0_f32; 480];
        while !stop.load(Relaxed) {
            frames.fill(0.0);
            mix(&mut frames);
            thread::sleep(Duration::from_millis(10));
        }
    })
}

pub type Devices = Vec<(String, String)>;

pub fn devices() -> (Devices, Devices) {
    Default::default()
}
