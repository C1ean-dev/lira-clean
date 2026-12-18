//! FFmpeg bridge with a software H.264 fallback for Windows screen sharing.
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::{
    ffi::OsString,
    io::{self, Read, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use eframe::egui::ColorImage;
use lira_clean::lira_compat::transport::{SCREEN_FPS, SCREEN_MAX_BITRATE};
use lira_clean::media::video::AvcPicture;

const MAX_TAG: usize = 1024 * 1024;
const MAX_COMPAT_TAG: usize = 4 * 1024 * 1024;
/// FPS do fluxo de tela. O Lira normal aceita até `SCREEN_MAX_FRAMERATE
/// = 60`; 12 fps deixava a tela travada. 30 é o compromisso de CPU.
const SHARE_FPS: u32 = 30;
#[derive(Clone, Copy)]
struct EncodeProfile {
    fps: u32,
    bitrate: u32,
    compat: bool,
}

impl EncodeProfile {
    fn native() -> Self {
        Self {
            fps: SHARE_FPS,
            bitrate: 2_500_000,
            compat: false,
        }
    }

    fn lira(bitrate: u32) -> Self {
        Self {
            fps: SCREEN_FPS,
            bitrate: bitrate.clamp(500_000, SCREEN_MAX_BITRATE),
            compat: true,
        }
    }
}
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const ENCODERS: &[(&str, &[&str])] = &[
    ("h264_amf", &["-profile:v", "high", "-usage", "lowlatency"]),
    (
        "h264_nvenc",
        &["-profile:v", "high", "-tune", "ull", "-zerolatency", "1"],
    ),
    ("h264_qsv", &["-profile:v", "high", "-async_depth", "1"]),
    (
        "h264_mf",
        &[
            "-profile:v",
            "100",
            "-hw_encoding",
            "1",
            "-scenario",
            "display_remoting",
        ],
    ),
];

fn executable() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|path| path.join(name))
        .find(|path| path.is_file())
}

pub fn svc_available() -> bool {
    static SVC: OnceLock<bool> = OnceLock::new();
    *SVC.get_or_init(|| {
        command()
            .ok()
            .and_then(|mut command| command.args(["-h", "encoder=libvpx-vp9"]).output().ok())
            .is_some_and(|output| {
                output.status.success() && output.stdout.starts_with(b"Encoder libvpx-vp9 ")
            })
    })
}

pub fn available() -> bool {
    static DECODER: OnceLock<bool> = OnceLock::new();
    *DECODER.get_or_init(|| {
        command()
            .ok()
            .and_then(|mut command| command.args(["-h", "decoder=h264"]).output().ok())
            .is_some_and(|output| {
                output.status.success() && output.stdout.starts_with(b"Decoder h264 ")
            })
    })
}

fn command() -> io::Result<Command> {
    let mut command = Command::new(
        executable()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "FFmpeg indisponível"))?,
    );
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    command
        .args(["-hide_banner", "-loglevel", "error", "-nostdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    Ok(command)
}

#[cfg(windows)]
struct SoftwareAvc {
    encoder: openh264::encoder::Encoder,
    yuv: openh264::formats::YUVBuffer,
    size: [u16; 2],
    start: Instant,
    profile: EncodeProfile,
}

#[cfg(windows)]
impl SoftwareAvc {
    fn new(size: [u16; 2], profile: EncodeProfile) -> Option<Self> {
        use openh264::encoder::{
            BitRate, EncoderConfig, FrameRate, IntraFramePeriod, Level, Profile, RateControlMode,
        };
        let config = EncoderConfig::new()
            .profile(Profile::High)
            .bitrate(BitRate::from_bps(profile.bitrate))
            .max_frame_rate(FrameRate::from_hz(profile.fps as f32))
            .intra_frame_period(IntraFramePeriod::from_num_frames(profile.fps * 2));
        let config = if profile.compat {
            config
                .level(Level::Level_4_2)
                .rate_control_mode(RateControlMode::Bitrate)
        } else {
            config
        };
        let encoder = openh264::encoder::Encoder::with_api_config(
            openh264::OpenH264API::from_source(),
            config,
        )
        .ok()?;
        Some(Self {
            encoder,
            yuv: openh264::formats::YUVBuffer::new(size[0].into(), size[1].into()),
            size,
            start: Instant::now(),
            profile,
        })
    }

    fn encode(&mut self, rgb: &[u8], sequence: &AtomicU64, request: bool) -> Option<Vec<u8>> {
        use openh264::{Timestamp, encoder::FrameType, formats::RgbSliceU8};
        let [w, h] = self.size;
        self.yuv
            .read_rgb8(RgbSliceU8::new(rgb, (w.into(), h.into())));
        if request {
            self.encoder.force_intra_frame();
        }
        let timestamp = Timestamp::from_millis(self.start.elapsed().as_millis() as u64);
        let stream = self.encoder.encode_at(&self.yuv, timestamp).ok()?;
        if stream.frame_type() == FrameType::Skip {
            return None;
        }
        if self.profile.compat {
            return Some(stream.to_vec());
        }
        AvcPicture::wrap_interframe(
            w,
            h,
            &stream.to_vec(),
            sequence.fetch_add(1, Relaxed),
            stream.frame_type() == FrameType::IDR,
        )
    }
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

type Captured = (Vec<u8>, Instant);

struct Encoder {
    _process: Process,
    active: Arc<AtomicBool>,
    input: SyncSender<Captured>,
    progress: Receiver<()>,
    last_output: Instant,
}

impl Encoder {
    fn start(
        width: u16,
        height: u16,
        index: usize,
        sequence: Option<Arc<AtomicU64>>,
        profile: EncodeProfile,
        mut output: impl FnMut(Vec<u8>, Instant) + Send + 'static,
    ) -> Option<Self> {
        let svc = index == ENCODERS.len();
        let mut cmd = command().ok()?;
        cmd.args([
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgb24",
            "-video_size",
            &format!("{width}x{height}"),
            "-framerate",
            &profile.fps.to_string(),
            "-i",
            "pipe:0",
            "-an",
        ]);
        if svc {
            cmd.args(["-c:v", "libvpx-vp9", "-pix_fmt", "yuv420p", "-profile:v", "0",
                "-deadline", "realtime", "-cpu-used", "8", "-threads", "2",
                "-lag-in-frames", "0", "-auto-alt-ref", "0", "-error-resilient", "1",
                "-g", "24", "-b:v", "700k", "-ts-parameters",
                "ts_number_layers=2:ts_target_bitrate=420,700:ts_rate_decimator=2,1:ts_periodicity=2:ts_layer_id=0,1:ts_layering_mode=2",
                "-fps_mode", "passthrough", "-flush_packets", "1", "-f", "ivf", "pipe:1"]);
        } else {
            let (codec, options) = ENCODERS.get(index)?;
            cmd.args([
                "-c:v",
                codec,
                "-pix_fmt",
                "nv12",
                "-g",
                &(if sequence.is_some() {
                    profile.fps * 2
                } else {
                    1
                })
                .to_string(),
                "-bf",
                "0",
                // 2,5 Mbps é o piso que o Lira normal usa em tela
                // (`SCREEN_DEFAULT_MIN_BITRATE`); 700 kbps em 1280×720
                // deixava o texto ilegível.
                "-b:v",
                &profile.bitrate.to_string(),
                "-maxrate",
                &(if profile.compat {
                    profile.bitrate
                } else {
                    3_000_000
                })
                .to_string(),
                "-bufsize",
                &(if profile.compat {
                    profile.bitrate / 2
                } else {
                    1_500_000
                })
                .to_string(),
            ])
            .args(*options)
            .args([
                "-fps_mode",
                "passthrough",
                "-flush_packets",
                "1",
                "-f",
                "flv",
                "-flvflags",
                "no_duration_filesize",
                "pipe:1",
            ]);
        }
        let mut process = Process(cmd.spawn().ok()?);
        let mut stdin = process.0.stdin.take()?;
        let stdout = process.0.stdout.take()?;
        let (input, frames) = mpsc::sync_channel::<Captured>(2);
        let (stamp, stamps) = mpsc::channel();
        let (sent, progress) = mpsc::sync_channel(1);
        let active = Arc::new(AtomicBool::new(true));
        let running = active.clone();
        thread::spawn(move || {
            let mut pixels = Vec::new();
            loop {
                let captured = match frames.recv_timeout(Duration::from_millis(400)) {
                    Ok((rgb, captured)) => {
                        pixels = rgb;
                        Some(captured)
                    }
                    // Windows capture may stop producing frames for a still
                    // screen. Keep the encoder and the live route moving.
                    Err(RecvTimeoutError::Timeout) if !pixels.is_empty() => None,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                if stamp.send(captured).is_err() || stdin.write_all(&pixels).is_err() {
                    break;
                }
            }
        });
        thread::spawn(move || {
            let send = |bytes| {
                let captured = stamps.recv().map_err(io::Error::other)?;
                if running.load(Relaxed) {
                    // A refresh still represents the current image. Dating it
                    // at output avoids discarding it as a late moving frame.
                    output(bytes, captured.unwrap_or_else(Instant::now));
                    let _ = sent.try_send(());
                }
                Ok(())
            };
            if svc {
                let _ = read_ivf(stdout, width, height, sequence.as_deref(), send);
            } else {
                let _ = read_flv(
                    stdout,
                    width,
                    height,
                    sequence.as_deref(),
                    profile.compat,
                    send,
                );
            }
        });
        Some(Self {
            _process: process,
            active,
            input,
            progress,
            last_output: Instant::now(),
        })
    }

    fn submit(&self, rgb: &[u8], captured: Instant) {
        let _ = self.input.try_send((rgb.to_vec(), captured));
    }

    fn healthy(&mut self) -> bool {
        match self.progress.try_recv() {
            Ok(()) => {
                self.last_output = Instant::now();
                true
            }
            Err(TryRecvError::Empty) => self.last_output.elapsed() < Duration::from_secs(2),
            Err(TryRecvError::Disconnected) => false,
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.active.store(false, Relaxed);
    }
}

pub struct LiveEncoder {
    input: SyncSender<Captured>,
    running: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl LiveEncoder {
    pub fn start(
        size: [u16; 2],
        keyframes: Option<Arc<AtomicU64>>,
        output: impl Fn(Vec<u8>, Instant) + Send + Sync + 'static,
    ) -> Self {
        Self::start_mode(size, keyframes, false, None, output)
    }

    pub fn start_svc(
        size: [u16; 2],
        keyframes: Option<Arc<AtomicU64>>,
        output: impl Fn(Vec<u8>, Instant) + Send + Sync + 'static,
    ) -> Self {
        Self::start_mode(size, keyframes, true, None, output)
    }

    pub fn start_compat(
        size: [u16; 2],
        keyframes: Option<Arc<AtomicU64>>,
        bitrate: Arc<AtomicU32>,
        output: impl Fn(Vec<u8>, Instant) + Send + Sync + 'static,
    ) -> Self {
        Self::start_mode(size, keyframes, false, Some(bitrate), output)
    }

    fn start_mode(
        size: [u16; 2],
        keyframes: Option<Arc<AtomicU64>>,
        svc: bool,
        compat_bitrate: Option<Arc<AtomicU32>>,
        output: impl Fn(Vec<u8>, Instant) + Send + Sync + 'static,
    ) -> Self {
        let (input, frames) = mpsc::sync_channel::<Captured>(2);
        let running = Arc::new(AtomicBool::new(true));
        let active = running.clone();
        let output = Arc::new(output);
        let worker = thread::spawn(move || {
            let sequence = (svc || keyframes.is_some()).then(|| Arc::new(AtomicU64::new(0)));
            let mut observed = keyframes.as_ref().map(|requests| requests.load(Relaxed));
            let mut last = None::<Captured>;
            let mut encoder = None::<Encoder>;
            #[cfg(windows)]
            let mut software = None::<SoftwareAvc>;
            #[cfg(windows)]
            let mut last_frame = None::<Instant>;
            let mut backend = if svc { ENCODERS.len() } else { 0 };
            let mut profile = compat_bitrate
                .as_ref()
                .map_or_else(EncodeProfile::native, |rate| {
                    EncodeProfile::lira(rate.load(Relaxed))
                });
            let mut last_rate_change = Instant::now();
            while active.load(Relaxed) {
                let fresh = match frames.recv_timeout(Duration::from_millis(40)) {
                    Ok(frame) => {
                        last = Some(frame);
                        true
                    }
                    Err(RecvTimeoutError::Timeout) => false,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                let Some((rgb, captured)) = &last else {
                    continue;
                };
                if let Some(rate) = &compat_bitrate {
                    let desired = EncodeProfile::lira(rate.load(Relaxed));
                    // Reduza rápido quando necessário; aumente gradualmente,
                    // evitando reiniciar por variações pequenas do REMB.
                    let elapsed = last_rate_change.elapsed();
                    let down =
                        desired.bitrate < profile.bitrate && elapsed >= Duration::from_millis(800);
                    let up = desired.bitrate > profile.bitrate && elapsed >= Duration::from_secs(3);
                    if down || up {
                        profile.bitrate = if up {
                            desired.bitrate.min(profile.bitrate + 2_000_000)
                        } else {
                            desired.bitrate
                        };
                        encoder = None;
                        #[cfg(windows)]
                        {
                            software = None;
                        }
                        last_rate_change = Instant::now();
                    }
                }
                if encoder.as_mut().is_some_and(|encoder| !encoder.healthy()) {
                    encoder = None;
                    backend += 1;
                }
                let requested = keyframes.as_ref().map(|requests| requests.load(Relaxed));
                #[cfg(windows)]
                if !svc
                    && backend >= ENCODERS.len()
                    && let Some(sequence) = &sequence
                {
                    // A sala do Lira aceita H.264, mas não o JPEG de reserva
                    // do transporte nativo. Reutilize o último quadro estático
                    // para novos espectadores e pedidos de keyframe.
                    let refresh = requested != observed
                        || last_frame.is_some_and(|at| at.elapsed() >= Duration::from_secs(2));
                    if software.is_none() {
                        software = SoftwareAvc::new(size, profile);
                        last_frame = None;
                    }
                    let Some(software) = &mut software else { break };
                    if (fresh || refresh || last_frame.is_none())
                        && let Some(packet) = software.encode(rgb, sequence, refresh)
                    {
                        last_frame = Some(Instant::now());
                        output(packet, if fresh { *captured } else { Instant::now() });
                    }
                    observed = requested;
                    continue;
                }
                if requested != observed {
                    observed = requested;
                    encoder = None;
                }
                if (!svc && backend >= ENCODERS.len()) || (svc && backend > ENCODERS.len()) {
                    break;
                }
                if encoder.is_none() {
                    let sink = output.clone();
                    let enabled = active.clone();
                    encoder = Encoder::start(
                        size[0],
                        size[1],
                        backend,
                        sequence.clone(),
                        profile,
                        move |packet, at| {
                            if enabled.load(Relaxed) {
                                sink(packet, at);
                            }
                        },
                    );
                    if let Some(encoder) = &encoder {
                        encoder.submit(rgb, if fresh { *captured } else { Instant::now() });
                    } else {
                        backend += 1;
                        if svc {
                            break;
                        }
                    }
                } else if fresh && let Some(encoder) = &encoder {
                    encoder.submit(rgb, *captured);
                }
            }
            active.store(false, Relaxed);
        });
        Self {
            input,
            running,
            worker: Some(worker),
        }
    }

    pub fn submit(&self, rgb: &[u8], captured: Instant) -> bool {
        if !self.running.load(Relaxed) {
            return false;
        }
        let _ = self.input.try_send((rgb.to_vec(), captured));
        true
    }
}

impl Drop for LiveEncoder {
    fn drop(&mut self) {
        self.running.store(false, Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Fluxo H.264 inválido")
}

fn read_flv(
    mut input: impl Read,
    width: u16,
    height: u16,
    sequence: Option<&AtomicU64>,
    compat: bool,
    mut send: impl FnMut(Vec<u8>) -> io::Result<()>,
) -> io::Result<()> {
    let mut header = [0; 9];
    input.read_exact(&mut header)?;
    if !header.starts_with(b"FLV") || header[5..] != [0, 0, 0, 9] {
        return Err(invalid());
    }
    let mut previous = [0; 4];
    input.read_exact(&mut previous)?;
    let mut configuration = Vec::new();
    loop {
        let mut tag = [0; 11];
        input.read_exact(&mut tag)?;
        let size = u32::from_be_bytes([0, tag[1], tag[2], tag[3]]) as usize;
        if size > if compat { MAX_COMPAT_TAG } else { MAX_TAG } {
            return Err(invalid());
        }
        let mut data = vec![0; size];
        input.read_exact(&mut data)?;
        input.read_exact(&mut previous)?;
        if tag[0] != 9 || data.len() < 5 || data[0] & 15 != 7 {
            continue;
        }
        match data[1] {
            0 => configuration = parameter_sets(&data[5..]).ok_or_else(invalid)?,
            1 => {
                let mut access_unit = Vec::new();
                let keyframe =
                    append_access_unit(&mut access_unit, &data[5..]).ok_or_else(invalid)?;
                if configuration.is_empty() || (sequence.is_none() && !keyframe) {
                    return Err(invalid());
                }
                let mut annex_b = if keyframe {
                    configuration.clone()
                } else {
                    Vec::new()
                };
                annex_b.extend_from_slice(&access_unit);
                if compat {
                    send(annex_b)?;
                    continue;
                }
                let packet = if let Some(sequence) = sequence {
                    AvcPicture::wrap_interframe(
                        width,
                        height,
                        &annex_b,
                        sequence.fetch_add(1, Relaxed),
                        keyframe,
                    )
                } else {
                    AvcPicture::wrap(width, height, &annex_b)
                };
                send(packet.ok_or_else(invalid)?)?;
            }
            _ => {}
        }
    }
}

fn ivf_header(width: u16, height: u16) -> Vec<u8> {
    let mut header = b"DKIF\0\0\x20\0VP90".to_vec();
    header.extend_from_slice(&width.to_le_bytes());
    header.extend_from_slice(&height.to_le_bytes());
    header.extend_from_slice(&12_u32.to_le_bytes());
    header.extend_from_slice(&1_u32.to_le_bytes());
    header.extend_from_slice(&[0; 8]);
    header
}

fn read_ivf(
    mut input: impl Read,
    width: u16,
    height: u16,
    sequence: Option<&AtomicU64>,
    mut send: impl FnMut(Vec<u8>) -> io::Result<()>,
) -> io::Result<()> {
    let mut header = [0; 32];
    input.read_exact(&mut header)?;
    if header[..16] != ivf_header(width, height)[..16] {
        return Err(invalid());
    }
    let sequence = sequence.ok_or_else(invalid)?;
    loop {
        let mut header = [0; 12];
        input.read_exact(&mut header)?;
        let size = u32::from_le_bytes(header[..4].try_into().map_err(|_| invalid())?) as usize;
        let timestamp = u64::from_le_bytes(header[4..].try_into().map_err(|_| invalid())?);
        if size == 0 || size > MAX_TAG {
            return Err(invalid());
        }
        let mut data = vec![0; size];
        input.read_exact(&mut data)?;
        let layer = (timestamp % 2) as u8;
        let base = if layer == 0 {
            sequence.fetch_add(1, Relaxed)
        } else {
            sequence.load(Relaxed).checked_sub(1).ok_or_else(invalid)?
        };
        send(AvcPicture::wrap_svc(width, height, &data, base, layer).ok_or_else(invalid)?)?;
    }
}

fn parameter_sets(config: &[u8]) -> Option<Vec<u8>> {
    let (header, mut rest) = config.split_first_chunk::<6>()?;
    // AVCDecoderConfigurationRecord with a four-byte NAL length and High profile.
    if header[0] != 1 || header[1] != 100 || header[4] & 3 != 3 {
        return None;
    }
    let mut bytes = Vec::new();
    let sps = header[5] & 31;
    if sps == 0 {
        return None;
    }
    for _ in 0..sps {
        rest = append_parameter_set(&mut bytes, rest)?;
    }
    let (&pps, mut rest) = rest.split_first()?;
    if pps == 0 {
        return None;
    }
    for _ in 0..pps {
        rest = append_parameter_set(&mut bytes, rest)?;
    }
    Some(bytes)
}

fn append_parameter_set<'a>(output: &mut Vec<u8>, input: &'a [u8]) -> Option<&'a [u8]> {
    let (length, bytes) = input.split_first_chunk::<2>()?;
    let (nal, rest) = bytes.split_at_checked(usize::from(u16::from_be_bytes(*length)))?;
    output.extend_from_slice(&[0, 0, 0, 1]);
    output.extend_from_slice(nal);
    Some(rest)
}

fn append_access_unit(output: &mut Vec<u8>, mut input: &[u8]) -> Option<bool> {
    let mut picture = None;
    while !input.is_empty() {
        let (length, bytes) = input.split_first_chunk::<4>()?;
        let (nal, rest) = bytes.split_at_checked(u32::from_be_bytes(*length) as usize)?;
        let &header = nal.first()?;
        match header & 31 {
            1 => picture = Some(picture.unwrap_or(false)),
            5 => picture = Some(true),
            _ => {}
        }
        output.extend_from_slice(&[0, 0, 0, 1]);
        output.extend_from_slice(nal);
        input = rest;
    }
    picture
}

pub struct Decoder {
    _process: Process,
    /// Dimensões da fonte (antes da escala de saída).
    size: [u16; 2],
    svc: bool,
    input: SyncSender<Vec<u8>>,
    output: Receiver<ColorImage>,
    dropped: Arc<AtomicU64>,
}

impl Decoder {
    pub fn new(width: u16, height: u16) -> Option<Self> {
        Self::start(width, height, false)
    }
    pub fn new_svc(width: u16, height: u16) -> Option<Self> {
        Self::start(width, height, true)
    }
    pub fn codec(&self) -> u8 {
        if self.svc { 2 } else { 1 }
    }

    /// Dimensões de saída do decoder H.264 Annex-B: preserva até Full HD
    /// (1920×1080) e reduz fontes maiores (ex.: 4K) mantendo a proporção.
    pub fn annex_b_output_size(width: u16, height: u16) -> Option<[u16; 2]> {
        if !(16..=3840).contains(&width) || !(16..=2160).contains(&height) {
            return None;
        }
        let scale = (1920.0 / f32::from(width))
            .min(1080.0 / f32::from(height))
            .min(1.0);
        let out_width = ((f32::from(width) * scale) as u16 & !1).max(2);
        let out_height = ((f32::from(height) * scale) as u16 & !1).max(2);
        Some([out_width, out_height])
    }

    /// Decoder para H.264 Annex-B recebido de fora (tela do Lira normal):
    /// preserva até Full HD (1920×1080) mantendo a proporção. Quando a fonte já
    /// está dentro de 1920×1080, decodifica na resolução nativa sem reescalar.
    pub fn new_annex_b(width: u16, height: u16) -> Option<Self> {
        Self::new_annex_b_with_repaint(width, height, None)
    }

    pub fn new_annex_b_with_repaint(
        width: u16,
        height: u16,
        repaint: Option<eframe::egui::Context>,
    ) -> Option<Self> {
        let [out_width, out_height] = Self::annex_b_output_size(width, height)?;
        // O H.264 codifica macroblocos de 16 pixels; 1080p pode utilizar
        // 1088 linhas antes do crop indicado pelo SPS.
        let max_pixels = u32::from(width).div_ceil(16) * 16 * u32::from(height).div_ceil(16) * 16;
        Self::start_scaled(
            width, height, out_width, out_height, false, max_pixels, 4, 8, repaint,
        )
    }

    pub fn source_size(&self) -> [u16; 2] {
        self.size
    }

    fn start(width: u16, height: u16, svc: bool) -> Option<Self> {
        Self::start_scaled(
            width,
            height,
            width,
            height,
            svc,
            u32::from(width).div_ceil(16) * 16 * u32::from(height).div_ceil(16) * 16,
            1,
            2,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_scaled(
        width: u16,
        height: u16,
        out_width: u16,
        out_height: u16,
        svc: bool,
        max_pixels: u32,
        threads: u8,
        input_queue: usize,
        repaint: Option<eframe::egui::Context>,
    ) -> Option<Self> {
        let max_pixels = max_pixels.to_string();
        let threads_arg = threads.max(1).to_string();
        let mut cmd = command().ok()?;
        cmd.args([
            "-flags",
            "low_delay",
            "-threads",
            &threads_arg,
            // Evite que o decoder acumule vários quadros esperando o
            // frame threading. Threads de slice ainda podem operar em paralelo.
            "-thread_type",
            "slice",
            "-max_pixels",
            &max_pixels,
            "-probesize",
            "32",
            "-analyzeduration",
            "0",
            "-f",
            if svc { "ivf" } else { "h264" },
            "-i",
            "pipe:0",
            "-an",
        ]);
        if out_width != width || out_height != height {
            let scale = OsString::from(format!("scale={out_width}:{out_height}"));
            cmd.arg("-vf").arg(scale);
        }
        cmd.args([
            "-threads",
            &threads_arg,
            "-pix_fmt",
            "rgb24",
            "-fps_mode",
            "passthrough",
            "-flush_packets",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        let mut process = Process(cmd.spawn().ok()?);
        let mut stdin = process.0.stdin.take()?;
        let mut stdout = process.0.stdout.take()?;
        let (input, units) = mpsc::sync_channel::<Vec<u8>>(input_queue.max(2));
        let (pictures, output) = mpsc::sync_channel(1);
        let dropped = Arc::new(AtomicU64::new(0));
        let overflow = dropped.clone();
        thread::spawn(move || {
            if svc && stdin.write_all(&ivf_header(width, height)).is_err() {
                return;
            }
            while let Ok(unit) = units.recv() {
                if stdin.write_all(&unit).is_err() {
                    break;
                }
            }
        });
        thread::spawn(move || {
            let size = [usize::from(out_width), usize::from(out_height)];
            let mut pixels = vec![0; size[0] * size[1] * 3];
            while stdout.read_exact(&mut pixels).is_ok() {
                match pictures.try_send(ColorImage::from_rgb(size, &pixels)) {
                    Ok(()) => {
                        if let Some(ctx) = &repaint {
                            ctx.request_repaint();
                        }
                    }
                    Err(mpsc::TrySendError::Full(_)) => {
                        overflow.fetch_add(1, Relaxed);
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => break,
                }
            }
        });
        Some(Self {
            _process: process,
            size: [width, height],
            svc,
            input,
            output,
            dropped,
        })
    }

    pub fn accepts(&self, frame: &AvcPicture<'_>) -> bool {
        self.size == [frame.width, frame.height] && self.svc == frame.temporal_layer.is_some()
    }

    pub fn submit(&self, frame: &AvcPicture<'_>) -> bool {
        let mut bytes = Vec::with_capacity(frame.annex_b.len() + 6);
        if self.svc {
            bytes.extend_from_slice(&(frame.annex_b.len() as u32).to_le_bytes());
            let time =
                frame.sequence.unwrap_or(0) * 2 + u64::from(frame.temporal_layer.unwrap_or(0));
            bytes.extend_from_slice(&time.to_le_bytes());
        }
        bytes.extend_from_slice(frame.annex_b);
        // Mark the boundary now so a single static frame can be decoded
        // without waiting for another capture or for end-of-stream.
        if !self.svc {
            bytes.extend_from_slice(&[0, 0, 0, 1, 9, 0xf0]);
        }
        self.input.try_send(bytes).is_ok()
    }

    /// Envia uma unidade de acesso Annex-B crua (sem o envelope
    /// `AvcPicture` do transporte próprio).
    pub fn submit_annex_b(&self, annex_b: &[u8]) -> bool {
        if self.svc || annex_b.is_empty() || annex_b.len() > MAX_COMPAT_TAG {
            return false;
        }
        let mut bytes = Vec::with_capacity(annex_b.len() + 6);
        bytes.extend_from_slice(annex_b);
        bytes.extend_from_slice(&[0, 0, 0, 1, 9, 0xf0]);
        self.input.try_send(bytes).is_ok()
    }

    pub fn picture(&self) -> io::Result<Option<ColorImage>> {
        match self.output.try_recv() {
            Ok(frame) => Ok(Some(frame)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Decoder encerrado",
            )),
        }
    }

    pub fn take_dropped(&self) -> u64 {
        self.dropped.swap(0, Relaxed)
    }
}

/// Dimensões de um fluxo H.264 Annex-B, lidas do SPS do primeiro
/// keyframe. Devolve `None` para SPS ausente/malformado ou dimensões
/// fora de 16×16..=3840×2160 (teto do decoder de prévia).
pub fn h264_dimensions(annex_b: &[u8]) -> Option<[u16; 2]> {
    let sps = annex_b_nals(annex_b).find(|nal| nal.first().is_some_and(|b| b & 31 == 7))?;
    parse_sps_dimensions(sps)
}

pub fn h264_keyframe(annex_b: &[u8]) -> bool {
    annex_b_nals(annex_b).any(|nal| nal.first().is_some_and(|b| b & 31 == 5))
}

fn annex_b_nals(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut starts = Vec::new();
    let mut index = 0;
    while index + 3 <= data.len() {
        if data[index..].starts_with(&[0, 0, 0, 1]) {
            starts.push((index, index + 4));
            index += 4;
        } else if data[index..].starts_with(&[0, 0, 1]) {
            starts.push((index, index + 3));
            index += 3;
        } else {
            index += 1;
        }
    }
    let bounds: Vec<(usize, usize)> = starts
        .iter()
        .enumerate()
        .map(|(i, &(_, from))| {
            let to = starts.get(i + 1).map_or(data.len(), |&(at, _)| at);
            (from, to)
        })
        .collect();
    bounds
        .into_iter()
        .filter_map(move |(from, to)| data.get(from..to))
}

struct BitReader<'a> {
    bytes: &'a [u8],
    bit: usize,
}

impl BitReader<'_> {
    fn bit(&mut self) -> Option<u32> {
        let byte = *self.bytes.get(self.bit / 8)?;
        let value = u32::from(byte >> (7 - self.bit % 8) & 1);
        self.bit += 1;
        Some(value)
    }

    fn bits(&mut self, count: usize) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            value = value << 1 | self.bit()?;
        }
        Some(value)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1_u32 << zeros) - 1 + self.bits(zeros)?)
    }

    fn se(&mut self) -> Option<i32> {
        let code = self.ue()? as i32;
        Some(if code % 2 == 0 {
            -code / 2
        } else {
            (code + 1) / 2
        })
    }
}

fn parse_sps_dimensions(nal: &[u8]) -> Option<[u16; 2]> {
    // RBSP: remove os bytes de emulação (00 00 03 -> 00 00).
    let mut rbsp = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &byte in nal.get(1..)? {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        rbsp.push(byte);
    }
    let mut reader = BitReader {
        bytes: &rbsp,
        bit: 0,
    };
    let profile = reader.bits(8)?;
    reader.bits(8)?; // constraint flags
    reader.bits(8)?; // level
    reader.ue()?; // sps id
    let mut chroma_format = 1;
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format = reader.ue()?;
        if chroma_format == 3 {
            reader.bit()?; // separate_colour_plane
        }
        reader.ue()?; // bit_depth_luma_minus8
        reader.ue()?; // bit_depth_chroma_minus8
        reader.bit()?; // qpprime_y_zero_transform_bypass
        if reader.bit()? == 1 {
            // seq_scaling_matrix_present: pula as listas presentes.
            let lists = if chroma_format == 3 { 12 } else { 8 };
            for list in 0..lists {
                if reader.bit()? == 1 {
                    let size = if list < 6 { 16 } else { 64 };
                    let mut last = 8;
                    let mut next = 8;
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + reader.se()?).rem_euclid(256);
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    reader.ue()?; // log2_max_frame_num_minus4
    match reader.ue()? {
        // pic_order_cnt_type
        0 => {
            reader.ue()?;
        }
        1 => {
            reader.bit()?;
            reader.se()?;
            reader.se()?;
            for _ in 0..reader.ue()? {
                reader.se()?;
            }
        }
        _ => {}
    }
    reader.ue()?; // max_num_ref_frames
    reader.bit()?; // gaps_in_frame_num_value_allowed
    let width_mbs = reader.ue()?.checked_add(1)?;
    let height_map = reader.ue()?.checked_add(1)?;
    let frame_mbs_only = reader.bit()? == 1;
    if !frame_mbs_only {
        reader.bit()?; // mb_adaptive_frame_field
    }
    reader.bit()?; // direct_8x8_inference
    let (mut crop_x, mut crop_y) = (0_u32, 0_u32);
    if reader.bit()? == 1 {
        let (left, right, top, bottom) = (reader.ue()?, reader.ue()?, reader.ue()?, reader.ue()?);
        let (sub_x, sub_y) = match chroma_format {
            0 => (1, 1),
            1 => (2, 2),
            2 => (2, 1),
            _ => (1, 1),
        };
        crop_x = (left + right) * sub_x;
        crop_y = (top + bottom) * sub_y * if frame_mbs_only { 1 } else { 2 };
    }
    let width = width_mbs.checked_mul(16)?.checked_sub(crop_x)?;
    let height = height_map
        .checked_mul(16 * if frame_mbs_only { 1 } else { 2 })?
        .checked_sub(crop_y)?;
    if !(16..=3840).contains(&width) || !(16..=2160).contains(&height) {
        return None;
    }
    Some([width as u16, height as u16])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn software_live_produces_decodable_hd_keyframes() {
        use openh264::formats::YUVSource;
        let mut encoder = SoftwareAvc::new([1280, 720], EncodeProfile::native()).unwrap();
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        let rgb = [32, 160, 224].repeat(1280 * 720);
        let sequence = AtomicU64::new(0);
        for i in 0..2 {
            let packet = encoder.encode(&rgb, &sequence, i > 0).unwrap();
            let frame = AvcPicture::read(&packet).unwrap();
            assert!(frame.keyframe);
            assert_eq!(frame.sequence, Some(i));
            let picture = decoder.decode(frame.annex_b).unwrap().unwrap();
            assert_eq!(picture.dimensions(), (1280, 720));
        }
    }

    #[cfg(windows)]
    #[test]
    fn lira_full_hd_profile_produces_raw_decodable_h264() {
        use openh264::formats::YUVSource;
        let profile = EncodeProfile::lira(15_000_000);
        assert_eq!(profile.fps, 60);
        assert_eq!(profile.bitrate, 15_000_000);
        let mut encoder = SoftwareAvc::new([1920, 1080], profile).unwrap();
        let rgb = [32, 160, 224].repeat(1920 * 1080);
        let sequence = AtomicU64::new(0);
        let frame = encoder.encode(&rgb, &sequence, true).unwrap();
        // A saída Lira é Annex-B sem o envelope de 720p do Clean.
        assert!(AvcPicture::read(&frame).is_none());
        assert!(h264_keyframe(&frame));
        assert_eq!(h264_dimensions(&frame), Some([1920, 1080]));
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        let picture = decoder.decode(&frame).unwrap().unwrap();
        assert_eq!(picture.dimensions(), (1920, 1080));
        if available() {
            let decoder = Decoder::new_annex_b(1920, 1080).unwrap();
            assert!(decoder.submit_annex_b(&frame));
            // Simule unidades sucessivas da live; o demuxer raw do FFmpeg
            // pode aguardar a próxima unidade antes de emitir a primeira.
            for _ in 0..4 {
                assert!(decoder.submit_annex_b(&frame));
            }
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                if let Some(image) = decoder.picture().unwrap() {
                    assert_eq!(image.size, [1920, 1080]);
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "Full HD não foi decodificado pelo FFmpeg"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn converts_only_independent_access_units() {
        let mut bytes = Vec::new();
        assert_eq!(
            append_access_unit(&mut bytes, &[0, 0, 0, 2, 0x65, 0xaa]),
            Some(true)
        );
        assert_eq!(bytes, [0, 0, 0, 1, 0x65, 0xaa]);
        assert_eq!(
            append_access_unit(&mut Vec::new(), &[0, 0, 0, 2, 0x41, 0xaa]),
            Some(false)
        );
        assert_eq!(
            append_access_unit(&mut Vec::new(), &[0, 0, 0, 9, 0x65]),
            None
        );
    }

    #[test]
    fn sps_dimensions_from_real_encoder_output() {
        // SPS gerado pelo libx264 para 1280x720 (High profile).
        let sps: [u8; 26] = [
            0x67, 0x64, 0x00, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05, 0xbb, 0x01, 0x10, 0x00, 0x00,
            0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x00, 0x20, 0xf1, 0x83, 0x19, 0x60,
        ];
        let mut annex_b = vec![0, 0, 0, 1];
        annex_b.extend_from_slice(&sps);
        annex_b.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0]);
        assert_eq!(h264_dimensions(&annex_b), Some([1280, 720]));
        assert_eq!(h264_dimensions(&[]), None);
        assert_eq!(h264_dimensions(&[0, 0, 0, 1, 0x65, 0x88]), None);
        assert_eq!(h264_dimensions(&[0, 0, 0, 1, 0x67, 0x64]), None);
    }

    #[test]
    #[ignore = "requires FFmpeg and a hardware H.264 encoder"]
    fn hardware_high_profile_round_trip() {
        let rgb = [32, 160, 224].repeat(640 * 480);
        let decoder = Decoder::new(640, 480).expect("FFmpeg decoder");
        for index in 0..ENCODERS.len() {
            let (ready, pictures) = mpsc::sync_channel(3);
            let Some(mut encoder) = Encoder::start(
                640,
                480,
                index,
                None,
                EncodeProfile::native(),
                move |bytes, _| {
                    let _ = ready.try_send(bytes);
                },
            ) else {
                continue;
            };
            encoder.submit(&rgb, Instant::now());
            for _ in 0..100 {
                thread::sleep(Duration::from_millis(20));
                if let Ok(packet) = pictures.try_recv() {
                    let picture = AvcPicture::read(&packet).expect("independent High frame");
                    decoder.submit(&picture);
                    for _ in 0..25 {
                        if let Ok(Some(image)) = decoder.picture() {
                            assert_eq!(image.size, [640, 480]);
                            let center = image.pixels[640 * 240 + 320];
                            assert!(center.b() > center.g() && center.g() > center.r());
                            return;
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                    panic!("The decoder did not display a single H.264 High picture");
                } else if !encoder.healthy() {
                    break;
                }
            }
        }
        panic!("No hardware encoder produced a decodable H.264 High picture");
    }

    #[test]
    #[ignore = "requires FFmpeg and a hardware H.264 encoder"]
    fn hardware_interframe_restarts_on_keyframe_request() {
        let requests = Arc::new(AtomicU64::new(0));
        let (send, frames) = mpsc::channel();
        let encoder = LiveEncoder::start([320, 180], Some(requests.clone()), move |packet, _| {
            let _ = send.send(packet);
        });
        let rgb = [32, 160, 224].repeat(320 * 180);
        let decoder = Decoder::new(320, 180).expect("FFmpeg decoder");
        let decode = |picture: &AvcPicture<'_>| {
            assert!(decoder.submit(picture));
            assert!((0..25).any(|_| {
                thread::sleep(Duration::from_millis(20));
                decoder.picture().is_ok_and(|image| image.is_some())
            }));
        };
        assert!(encoder.submit(&rgb, Instant::now()));
        let first = frames
            .recv_timeout(Duration::from_secs(6))
            .expect("first IDR");
        let first = AvcPicture::read(&first).expect("AVC packet");
        assert_eq!(first.sequence, Some(0));
        assert!(first.keyframe);
        decode(&first);
        let dependent = frames
            .recv_timeout(Duration::from_secs(2))
            .expect("P frame");
        let dependent = AvcPicture::read(&dependent).expect("AVC packet");
        assert_eq!(dependent.sequence, Some(1));
        assert!(!dependent.keyframe);
        decode(&dependent);
        requests.fetch_add(1, Relaxed);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let packet = frames
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("requested IDR");
            let frame = AvcPicture::read(&packet).expect("AVC packet");
            if frame.keyframe {
                assert!(frame.sequence > dependent.sequence);
                decode(&frame);
                return;
            }
            assert!(Instant::now() < deadline);
        }
    }
    #[test]
    #[ignore = "requires FFmpeg with libvpx-vp9"]
    fn svc_one_encoder_decodes_both_layers_and_the_base_alone() {
        let (send, packets) = mpsc::channel();
        let requests = Arc::new(AtomicU64::new(0));
        let encoder = LiveEncoder::start_svc([64, 48], Some(requests.clone()), move |packet, _| {
            let _ = send.send(packet);
        });
        let full = Decoder::new_svc(64, 48).expect("VP9 decoder");
        let base = Decoder::new_svc(64, 48).expect("VP9 base decoder");
        let decode = |decoder: &Decoder, frame: &AvcPicture<'_>| {
            assert!(decoder.submit(frame));
            let deadline = Instant::now() + Duration::from_millis(800);
            loop {
                if let Ok(Some(picture)) = decoder.picture() {
                    break picture;
                }
                assert!(
                    Instant::now() < deadline,
                    "VP9 decoder must display a still picture promptly"
                );
                thread::sleep(Duration::from_millis(10));
            }
        };
        for index in 0..12 {
            let rgb = [32 + index * 5, 160, 224].repeat(64 * 48);
            assert!(encoder.submit(&rgb, Instant::now()));
            let packet = packets
                .recv_timeout(Duration::from_secs(4))
                .expect("SVC frame");
            let frame = AvcPicture::read(&packet).expect("L1T2 packet");
            assert_eq!(frame.temporal_layer, Some(index % 2));
            let all = decode(&full, &frame);
            if frame.temporal_layer == Some(0) {
                let selected = decode(&base, &frame);
                assert_eq!(all.pixels, selected.pixels);
            }
        }
        requests.fetch_add(1, Relaxed);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let packet = packets
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("requested VP9 keyframe");
            let frame = AvcPicture::read(&packet).expect("SVC packet");
            if frame.keyframe {
                assert!(frame.sequence.is_some_and(|sequence| sequence >= 6));
                assert_eq!(frame.temporal_layer, Some(0));
                decode(&base, &frame);
                break;
            }
        }
    }

    #[test]
    fn annex_b_decoder_preserves_full_hd_and_scales_4k() {
        assert_eq!(Decoder::annex_b_output_size(1920, 1080), Some([1920, 1080]));
        assert_eq!(Decoder::annex_b_output_size(1280, 720), Some([1280, 720]));
        assert_eq!(Decoder::annex_b_output_size(3840, 2160), Some([1920, 1080]));
        assert_eq!(Decoder::annex_b_output_size(8, 8), None);
    }
}
