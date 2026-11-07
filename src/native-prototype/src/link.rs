use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    net::{Shutdown, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::sync_channel,
    },
    thread,
    time::Duration,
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
            (9, 2) => Ok(Self::VoiceLevel),
            (10, 1) => Ok(Self::VoiceRequest),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Pacote local inválido",
            )),
        }
    }
}

struct Packet(Kind, Vec<u8>);

#[derive(Default)]
pub struct Incoming {
    pub connected: bool,
    pub joined: bool,
    pub sharing: bool,
    pub microphone: bool,
    pub picture: Option<Vec<u8>>,
    pub window_level: f32,
    pub voice_level: f32,
    window_audio: VecDeque<f32>,
    voice_audio: VecDeque<f32>,
}

impl Incoming {
    pub fn next_sample(&mut self) -> f32 {
        self.next_sample_with_voice(true)
    }

    pub fn next_sample_with_voice(&mut self, voice_enabled: bool) -> f32 {
        let voice = self.voice_audio.pop_front().unwrap_or_default();
        let window = self.window_audio.pop_front().unwrap_or_default();
        (if voice_enabled {
            voice + window
        } else {
            window
        })
        .clamp(-1.0, 1.0)
    }

    pub fn receive(&mut self, kind: Kind, payload: Vec<u8>, joined: bool, quiet: bool) {
        match kind {
            Kind::Join => self.joined = true,
            Kind::Leave => {
                *self = Self {
                    connected: true,
                    ..Self::default()
                }
            }
            Kind::Share => self.sharing = true,
            Kind::StopShare => {
                self.sharing = false;
                self.picture = None;
                self.window_level = 0.0;
                self.window_audio.clear();
            }
            Kind::OpenMic => self.microphone = true,
            Kind::MuteMic => {
                self.microphone = false;
                self.voice_level = 0.0;
                self.voice_audio.clear();
            }
            Kind::Picture if joined && self.joined && self.sharing => self.picture = Some(payload),
            Kind::Mic if joined && self.joined && self.microphone => {
                self.voice_level = receive_sound(&mut self.voice_audio, &payload, quiet);
            }
            Kind::WindowSound if joined && self.joined && self.sharing => {
                self.window_level = receive_sound(&mut self.window_audio, &payload, quiet);
            }
            _ => {}
        }
    }

    pub fn clear_media(&mut self) {
        self.picture = None;
        self.window_level = 0.0;
        self.voice_level = 0.0;
        self.window_audio.clear();
        self.voice_audio.clear();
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

type SendMedia = dyn Fn(Kind, Vec<u8>, bool) -> io::Result<()> + Send + Sync;

impl Outgoing {
    pub fn new(
        send: impl Fn(Kind, Vec<u8>, bool) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(send))
    }

    pub fn media(&self, kind: Kind, bytes: Vec<u8>) {
        let _ = self.0(kind, bytes, false);
    }

    pub fn control(&self, kind: Kind) -> io::Result<()> {
        self.0(kind, Vec::new(), true)
    }
}

pub struct Link {
    pub outgoing: Outgoing,
    pub incoming: Arc<Mutex<Incoming>>,
    pub joined: Arc<AtomicBool>,
    socket: TcpStream,
}

impl Link {
    pub fn open(socket: TcpStream, quiet: bool) -> io::Result<Self> {
        socket.set_nodelay(true)?;
        socket.set_write_timeout(Some(Duration::from_secs(1)))?;
        let mut reader = socket.try_clone()?;
        let mut writer = socket.try_clone()?;
        let incoming = Arc::new(Mutex::new(Incoming {
            connected: true,
            ..Incoming::default()
        }));
        let joined = Arc::new(AtomicBool::new(false));
        let (send, receive) = sync_channel::<Packet>(24);
        thread::spawn(move || {
            for Packet(kind, bytes) in receive {
                let len = (bytes.len() as u32).to_be_bytes();
                let header = [kind as u8, len[0], len[1], len[2], len[3]];
                if writer
                    .write_all(&header)
                    .and_then(|_| writer.write_all(&bytes))
                    .is_err()
                {
                    break;
                }
            }
            let _ = writer.shutdown(Shutdown::Both);
        });

        let received = Arc::clone(&incoming);
        let local_joined = Arc::clone(&joined);
        thread::spawn(move || {
            let mut header = [0; 5];
            while reader.read_exact(&mut header).is_ok() {
                let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
                let Ok(kind) = Kind::read(header[0], len) else {
                    break;
                };
                let mut bytes = vec![0; len];
                if reader.read_exact(&mut bytes).is_err() {
                    break;
                }
                if let Ok(mut remote) = received.lock() {
                    remote.receive(kind, bytes, local_joined.load(Relaxed), quiet);
                }
            }
            if let Ok(mut remote) = received.lock() {
                *remote = Incoming::default();
            }
            let _ = reader.shutdown(Shutdown::Both);
        });
        Ok(Self {
            outgoing: Outgoing::new(move |kind, bytes, control| {
                if control {
                    send.send(Packet(kind, bytes)).map_err(|_| {
                        io::Error::new(io::ErrorKind::BrokenPipe, "A outra conta foi desconectada")
                    })
                } else {
                    let _ = send.try_send(Packet(kind, bytes));
                    Ok(())
                }
            }),
            incoming,
            joined,
            socket,
        })
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}
