use std::{
    collections::VecDeque,
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
        mpsc::Sender,
    },
    thread,
    time::Duration,
};

use lira_clean::social::Audio;
use nnnoiseless::DenoiseState;
use wasapi::{
    AudioClient, AudioClientProperties, Device, DeviceEnumerator, Direction, SampleType,
    StreamCategory, StreamMode, WaveFormat,
};

use crate::link::{FRAME_SAMPLES, Incoming, Kind, Outgoing};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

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
    capture_with(
        source,
        output,
        result,
        Audio::default(),
        Arc::new(AtomicU32::new(0)),
    )
}

pub fn capture_with(
    source: Source,
    output: Outgoing,
    result: Sender<std::result::Result<(), String>>,
    preferences: Audio,
    level: Arc<AtomicU32>,
) -> Job {
    Job::start(move |stop| {
        if matches!(source, Source::Fixture | Source::FixtureMicrophone) {
            let _ = result.send(Ok(()));
            let mut time = 0_u32;
            while !stop.load(Relaxed) {
                let frame = std::array::from_fn(|_| {
                    let angle = std::f32::consts::TAU * 480.0 * time as f32 / 48_000.0;
                    time = (time + 1) % 48_000;
                    angle.sin() * 0.25
                });
                output.media(source.kind(), pcm(&frame));
                thread::sleep(Duration::from_millis(10));
            }
        } else if let Err(error) =
            capture_device(source, &output, &result, &preferences, &level, stop)
        {
            let _ = result.send(Err(error.to_string()));
        }
    })
}

fn shared() -> StreamMode {
    StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: 0,
    }
}

fn float_stereo() -> WaveFormat {
    WaveFormat::new(32, 32, &SampleType::Float, 48_000, 2, None)
}

fn capture_device(
    source: Source,
    output: &Outgoing,
    result: &Sender<std::result::Result<(), String>>,
    preferences: &Audio,
    level: &AtomicU32,
    stop: &AtomicBool,
) -> Result<()> {
    wasapi::initialize_mta().ok()?;
    let mut client = match source {
        Source::Window(pid) => AudioClient::new_application_loopback_client(pid, true)?,
        Source::System => AudioClient::new_application_loopback_client(std::process::id(), false)?,
        Source::Microphone => {
            device(&preferences.input, &Direction::Capture)?.get_iaudioclient()?
        }
        Source::Fixture | Source::FixtureMicrophone => return Ok(()),
    };
    if matches!(source, Source::Microphone) && preferences.echo {
        let _ = client.set_properties(
            AudioClientProperties::new().set_category(StreamCategory::Communications),
        );
    }
    client.initialize_client(&float_stereo(), &Direction::Capture, &shared())?;
    if matches!(source, Source::Microphone)
        && preferences.echo
        && let Ok(control) = client.get_aec_control()
    {
        let _ = control.set_echo_cancellation_render_endpoint(
            (!preferences.output.is_empty()).then(|| preferences.output.clone()),
        );
    }
    let event = client.set_get_eventhandle()?;
    let capture = client.get_audiocaptureclient()?;
    let mut samples = VecDeque::new();
    let microphone = matches!(source, Source::Microphone);
    let mut rnnoise = (microphone && preferences.noise).then(DenoiseState::new);
    client.start_stream()?;
    let _ = result.send(Ok(()));
    while !stop.load(Relaxed) {
        while capture.get_next_packet_size()?.unwrap_or(0) > 0 {
            capture.read_from_device_to_deque(&mut samples)?;
        }
        let read_at = std::time::Instant::now();
        while samples.len() >= FRAME_SAMPLES * 8 && !stop.load(Relaxed) {
            // The first frame in a WASAPI batch is older than the last one.
            let queued = Duration::from_secs_f64(samples.len() as f64 / (8.0 * 48_000.0));
            let captured = read_at.checked_sub(queued).unwrap_or(read_at);
            let mut bytes = samples.drain(..FRAME_SAMPLES * 8);
            let frame = std::array::from_fn(|_| {
                let left = f32::from_le_bytes(std::array::from_fn(|_| bytes.next().unwrap_or(0)));
                let right = f32::from_le_bytes(std::array::from_fn(|_| bytes.next().unwrap_or(0)));
                ((left + right) / 2.0).clamp(-1.0, 1.0)
            });
            let mut frame = frame;
            if let Some(filter) = &mut rnnoise {
                let mut filtered = [0.0; FRAME_SAMPLES];
                filter.process_frame(&mut filtered, &frame.map(|sample| sample * 32768.0));
                frame = filtered.map(|sample| sample / 32768.0);
            }
            if microphone {
                let gain = f32::from(preferences.microphone) / 100.0;
                frame = frame.map(|sample| sample * gain);
                level.store(
                    frame
                        .iter()
                        .fold(0.0_f32, |peak, sample| peak.max(sample.abs()))
                        .to_bits(),
                    Relaxed,
                );
            }
            output.media_at(source.kind(), pcm(&frame), captured);
        }
        let _ = event.wait_for_event(80);
    }
    client.stop_stream()?;
    Ok(())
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
    preferences: Audio,
    microphone: Arc<AtomicU32>,
    error: Sender<String>,
    mix: impl Fn(&mut [f32]) + Send + 'static,
) -> Job {
    Job::start(move |stop| {
        if let Err(failure) = play_device(&preferences, &microphone, &mix, stop) {
            let _ = error.send(failure.to_string());
        }
    })
}

fn play_device(
    preferences: &Audio,
    microphone: &AtomicU32,
    mix: &impl Fn(&mut [f32]),
    stop: &AtomicBool,
) -> Result<()> {
    wasapi::initialize_mta().ok()?;
    let device = device(&preferences.output, &Direction::Render)?;
    let mut client = device.get_iaudioclient()?;
    client.initialize_client(&float_stereo(), &Direction::Render, &shared())?;
    let event = client.set_get_eventhandle()?;
    let render = client.get_audiorenderclient()?;
    let mut output = Vec::new();
    let mut mono = Vec::new();
    client.start_stream()?;
    while !stop.load(Relaxed) {
        let frames = client.get_available_space_in_frames()? as usize;
        if frames == 0 {
            let _ = event.wait_for_event(20);
            continue;
        }
        output.clear();
        mono.clear();
        mono.resize(frames, 0.0);
        mix(&mut mono);
        let mut gain = f32::from(preferences.volume) / 100.0;
        if preferences.attenuation && f32::from_bits(microphone.load(Relaxed)) >= 0.025 {
            gain *= 0.35;
        }
        for value in &mono {
            let sample = (value * gain).clamp(-1.0, 1.0).to_le_bytes();
            output.extend_from_slice(&sample);
            output.extend_from_slice(&sample);
        }
        render.write_to_device(frames, &output, None)?;
        let _ = event.wait_for_event(80);
    }
    client.stop_stream()?;
    Ok(())
}

fn device(id: &str, direction: &Direction) -> Result<Device> {
    let enumerator = DeviceEnumerator::new()?;
    if !id.is_empty()
        && let Ok(device) = enumerator.get_device(id)
    {
        return Ok(device);
    }
    Ok(enumerator.get_default_device(direction)?)
}

pub type Devices = Vec<(String, String)>;

pub fn devices() -> (Devices, Devices) {
    fn list(enumerator: &DeviceEnumerator, direction: &Direction) -> Result<Devices> {
        let collection = enumerator.get_device_collection(direction)?;
        Ok((0..collection.get_nbr_devices()?)
            .filter_map(|index| {
                let device = collection.get_device_at_index(index).ok()?;
                Some((device.get_id().ok()?, device.get_friendlyname().ok()?))
            })
            .collect())
    }
    thread::spawn(|| {
        let Ok(()) = wasapi::initialize_mta().ok() else {
            return Default::default();
        };
        let Ok(enumerator) = DeviceEnumerator::new() else {
            return Default::default();
        };
        (
            list(&enumerator, &Direction::Capture).unwrap_or_default(),
            list(&enumerator, &Direction::Render).unwrap_or_default(),
        )
    })
    .join()
    .unwrap_or_default()
}
