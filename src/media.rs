//! Shared encrypted voice and live transport for desktop and mobile.
pub mod link;
mod timing;
pub mod video;
use std::{
    collections::BTreeMap,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use self::link::{Incoming, Kind, Outgoing};
use crate::call::Participant;
use crate::internet::{
    Invite,
    live::{Hub, LivePacket},
};
use futures::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, StreamExt};
use libp2p::{PeerId, StreamProtocol, swarm::Stream};
use libp2p_stream::Control;
use tokio::{
    runtime::Handle,
    sync::{Semaphore, broadcast, watch},
    time::{sleep, timeout},
};

const LEGACY_PROTOCOL: StreamProtocol = StreamProtocol::new("/lira-clean/native-media/1");
const PROTOCOL: StreamProtocol = StreamProtocol::new("/lira-clean/native-media/2");
const HANDSHAKE: Duration = Duration::from_secs(3);

#[derive(Default, Clone, Copy)]
struct Flags {
    mic: bool,
    sharing: bool,
}

type Packet = (Kind, Vec<u8>);

pub struct Peer {
    pub person: Participant,
    pub incoming: Arc<Mutex<Incoming>>,
    pub online: AtomicBool,
    modern: AtomicBool,
    tracks: AtomicU32,
    activity: AtomicU32,
    wants_voice: AtomicBool,
    request_voice: watch::Sender<bool>,
    wants_live: AtomicBool,
    live: Mutex<BTreeMap<u8, watch::Sender<bool>>>,
    live_generation: AtomicU64,
    video_detail: Mutex<Option<(Instant, bool)>>,
    pub waiting_for_live: AtomicBool,
    stop: watch::Sender<bool>,
}

impl Peer {
    fn new(person: Participant) -> Self {
        Self {
            person,
            incoming: Arc::new(Mutex::new(Incoming::default())),
            online: AtomicBool::new(false),
            modern: AtomicBool::new(false),
            tracks: AtomicU32::new(0),
            activity: AtomicU32::new(0),
            wants_voice: AtomicBool::new(true),
            request_voice: watch::channel(true).0,
            wants_live: AtomicBool::new(false),
            live: Mutex::new(BTreeMap::new()),
            live_generation: AtomicU64::new(0),
            video_detail: Mutex::new(None),
            waiting_for_live: AtomicBool::new(false),
            stop: watch::channel(false).0,
        }
    }

    pub fn watching(&self) -> bool {
        self.wants_live.load(Relaxed)
    }
}

struct Scope {
    session: String,
    invite: Option<Invite>,
    peers: BTreeMap<PeerId, Arc<Peer>>,
    bus: Bus,
}

#[derive(Clone)]
struct Bus {
    packets: broadcast::Sender<Packet>,
    flags: Arc<Mutex<Flags>>,
    quiet: bool,
    level: Arc<AtomicU32>,
    internet: Option<Arc<InternetBus>>,
}

struct InternetBus {
    hub: Arc<Hub>,
    session: String,
    screen: Mutex<opus::Encoder>,
    audio_lookahead: i64,
    clock: Instant,
    timestamps: [Mutex<Option<i64>>; 3],
    video_budget: Mutex<(std::time::Instant, f64)>,
}

impl InternetBus {
    fn new(hub: Arc<Hub>, session: String, invite: Invite) -> io::Result<Self> {
        let mut screen = encoder(2)?;
        let audio_lookahead = i64::from(screen.get_lookahead().map_err(io::Error::other)?);
        hub.begin(&session, invite);
        Ok(Self {
            hub,
            session,
            screen: Mutex::new(screen),
            audio_lookahead,
            clock: Instant::now(),
            timestamps: Default::default(),
            video_budget: Mutex::new((std::time::Instant::now(), 250_000.0)),
        })
    }

    fn send(&self, kind: Kind, bytes: Vec<u8>, captured: Instant) -> io::Result<()> {
        let lane = lane(kind);
        let mut previous = self.timestamps[usize::from(lane - 2)]
            .lock()
            .map_err(|_| io::Error::other("Relógio da transmissão indisponível."))?;
        let estimated = timing::ticks(captured.saturating_duration_since(self.clock));
        let stamp = if lane == 2 {
            let estimated = (estimated - self.audio_lookahead).max(0);
            previous.map_or(estimated, |last| {
                let expected = last + link::FRAME_SAMPLES as i64;
                let drift = estimated - expected;
                if drift > timing::ticks(Duration::from_millis(50)) {
                    estimated
                } else {
                    expected + drift.clamp(-1, 1)
                }
            })
        } else {
            previous.map_or(estimated, |last| estimated.max(last + 1))
        };
        let bytes = match lane {
            2 => {
                let mut encoder = self
                    .screen
                    .lock()
                    .map_err(|_| io::Error::other("Codificador indisponível."))?;
                let pcm: Vec<_> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|sample| i16::from_le_bytes(*sample))
                    .collect();
                encoder.encode_vec(&pcm, 1275).map_err(io::Error::other)?
            }
            3 | 4 => {
                let mut budget = self
                    .video_budget
                    .lock()
                    .map_err(|_| io::Error::other("Vídeo indisponível."))?;
                let now = std::time::Instant::now();
                budget.1 = (budget.1 + now.duration_since(budget.0).as_secs_f64() * 125_000.0)
                    .min(250_000.0);
                budget.0 = now;
                if bytes.len() as f64 > budget.1 {
                    return Ok(());
                }
                budget.1 -= bytes.len() as f64;
                bytes
            }
            _ => return Ok(()),
        };
        self.hub
            .publish(&self.session, lane, timing::sequence(stamp), &bytes)?;
        *previous = Some(stamp);
        Ok(())
    }
}

pub struct Media {
    runtime: Handle,
    local: PeerId,
    control: Control,
    scope: Arc<Mutex<Option<Scope>>>,
    quiet: bool,
    listener: tokio::task::JoinHandle<()>,
    hub: Arc<Hub>,
}

impl Media {
    pub fn new(
        runtime: Handle,
        local: PeerId,
        mut control: Control,
        quiet: bool,
        identity: libp2p::identity::Keypair,
        forwarders: Vec<PeerId>,
    ) -> io::Result<Self> {
        let hub = Arc::new(Hub::new(&runtime, identity, control.clone(), true)?);
        hub.set_public_forwarders(forwarders);
        let mut incoming = control.accept(PROTOCOL).map_err(io::Error::other)?;
        let mut legacy = control.accept(LEGACY_PROTOCOL).map_err(io::Error::other)?;
        let scope = Arc::new(Mutex::new(None::<Scope>));
        let listener = runtime.spawn({
            let scope = Arc::clone(&scope);
            async move {
                let permits = Arc::new(Semaphore::new(16));
                loop {
                    let (id, stream, modern) = tokio::select! {
                        next = incoming.next() => match next { Some((id, stream)) => (id, stream, true), None => break },
                        next = legacy.next() => match next { Some((id, stream)) => (id, stream, false), None => break },
                    };
                    if id >= local {
                        continue;
                    }
                    let authorized = scope.lock().ok().and_then(|scope| {
                        let active = scope.as_ref()?;
                        Some((
                            active.session.clone(),
                            Arc::clone(active.peers.get(&id)?),
                            active.bus.clone(),
                        ))
                    });
                    if let (Some((session, peer, bus)), Ok(permit)) =
                        (authorized, permits.clone().try_acquire_owned())
                    {
                        tokio::spawn(async move {
                            if let Ok(Ok((stream, track))) =
                                timeout(HANDSHAKE, accept(stream, &peer.person.session, &session, modern))
                                    .await
                            {
                                drop(permit);
                                exchange(stream, &peer, &bus, track, modern).await;
                            }
                        });
                    }
                }
            }
        });
        Ok(Self {
            runtime,
            local,
            control,
            scope,
            quiet,
            listener,
            hub,
        })
    }

    pub fn outgoing(&self) -> Outgoing {
        let bus = self
            .scope
            .lock()
            .ok()
            .and_then(|scope| scope.as_ref().map(|active| active.bus.clone()));
        Outgoing::with_capture_time(move |kind, bytes, control, captured| {
            let Some(bus) = &bus else { return Ok(()) };
            if matches!(kind, Kind::Mic) {
                let peak = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|sample| i16::from_le_bytes(*sample).unsigned_abs())
                    .max()
                    .unwrap_or_default();
                bus.level.store(u32::from(peak), Relaxed);
            }
            if control && let Ok(mut flags) = bus.flags.lock() {
                match kind {
                    Kind::Share => flags.sharing = true,
                    Kind::StopShare => flags.sharing = false,
                    Kind::OpenMic => flags.mic = true,
                    Kind::MuteMic => {
                        flags.mic = false;
                        bus.level.store(0, Relaxed);
                    }
                    _ => {}
                }
            }
            if lane(kind) > 1
                && let Some(internet) = &bus.internet
            {
                return internet.send(kind, bytes, captured);
            }
            let _ = bus.packets.send((kind, bytes));
            Ok(())
        })
    }

    pub fn peers(&self) -> Vec<Arc<Peer>> {
        self.scope
            .lock()
            .ok()
            .and_then(|scope| Some(scope.as_ref()?.peers.values().cloned().collect()))
            .unwrap_or_default()
    }

    /// UI demand expires when the view stops polling, including backgrounding.
    pub fn set_video_detail(&self, id: &str, full: bool) {
        if let Some(peer) = self.peers().into_iter().find(|peer| peer.person.id == id)
            && let Ok(mut detail) = peer.video_detail.lock()
        {
            *detail = Some((Instant::now(), full));
        }
    }

    pub fn peer_volume(&self, id: &str) -> u16 {
        self.peers()
            .into_iter()
            .find(|peer| peer.person.id == id)
            .and_then(|peer| peer.incoming.lock().ok().map(|inc| inc.voice_gain()))
            .map_or(100, |gain| (gain * 100.0).round() as u16)
    }

    pub fn set_peer_volume(&self, id: &str, percent: u16) {
        let gain = f32::from(percent.min(200)) / 100.0;
        if let Some(peer) = self.peers().into_iter().find(|peer| peer.person.id == id)
            && let Ok(mut incoming) = peer.incoming.lock()
        {
            incoming.set_voice_gain(gain);
        }
    }

    pub fn live_volume(&self, id: &str) -> u16 {
        self.peers()
            .into_iter()
            .find(|peer| peer.person.id == id)
            .and_then(|peer| peer.incoming.lock().ok().map(|inc| inc.live_gain()))
            .map_or(100, |gain| (gain * 100.0).round() as u16)
    }

    pub fn set_live_volume(&self, id: &str, percent: u16) {
        let gain = f32::from(percent.min(200)) / 100.0;
        if let Some(peer) = self.peers().into_iter().find(|peer| peer.person.id == id)
            && let Ok(mut incoming) = peer.incoming.lock()
        {
            incoming.set_live_gain(gain);
        }
    }

    pub fn set_datagrams(&self, enabled: bool) {
        self.hub.set_datagrams(enabled);
    }

    pub fn keyframe_requests(&self) -> Option<Arc<AtomicU64>> {
        let scope = self.scope.lock().ok()?;
        let current = scope.as_ref()?;
        let internet = current.bus.internet.as_ref()?;
        self.hub.keyframe_requests(&internet.session)
    }

    pub fn mixer(
        &self,
        sounds: bool,
        muted: Arc<AtomicBool>,
    ) -> impl Fn(&mut [f32]) + Send + 'static {
        let scope = Arc::clone(&self.scope);
        let tone = AtomicU32::new(if sounds { 4_800 } else { 0 });
        move |samples| {
            if let Ok(scope) = scope.lock()
                && let Some(current) = scope.as_ref()
            {
                let selected = active_microphones(&current.peers);
                let now = Instant::now();
                for (id, peer) in &current.peers {
                    if let Ok(mut incoming) = peer.incoming.lock() {
                        incoming.mix(samples, selected.contains(id), now);
                    }
                }
            }
            let mut remaining = tone.load(Relaxed);
            for sample in samples.iter_mut() {
                if remaining == 0 {
                    break;
                }
                let time = (4_800 - remaining) as f32 / 48_000.0;
                *sample +=
                    (std::f32::consts::TAU * 660.0 * time).sin() * remaining as f32 / 48_000.0;
                remaining -= 1;
            }
            tone.store(remaining, Relaxed);
            if muted.load(Relaxed) {
                samples.fill(0.0);
            }
        }
    }

    pub fn sync(
        &self,
        session: &str,
        people: Vec<Participant>,
        invite: Option<Invite>,
    ) -> io::Result<()> {
        let Ok(mut scope) = self.scope.lock() else {
            return Err(io::Error::other("A chamada está indisponível."));
        };
        if scope
            .as_ref()
            .is_some_and(|current| current.session != session)
        {
            end(scope.take());
        }
        if scope.is_none() {
            let internet = invite
                .clone()
                .map(|invite| InternetBus::new(self.hub.clone(), session.to_owned(), invite))
                .transpose()?
                .map(Arc::new);
            *scope = Some(Scope {
                session: session.to_owned(),
                invite: invite.clone(),
                peers: BTreeMap::new(),
                bus: Bus {
                    packets: broadcast::channel(24).0,
                    flags: Default::default(),
                    quiet: self.quiet,
                    level: Arc::new(AtomicU32::new(0)),
                    internet,
                },
            });
        }
        let Some(current) = scope.as_mut() else {
            return Err(io::Error::other("A chamada está indisponível."));
        };
        current.invite = invite.clone();
        let wanted: BTreeMap<PeerId, Participant> = people
            .into_iter()
            .filter_map(|person| {
                let id = person.id.parse().ok()?;
                Some((id, person))
            })
            .collect();
        current.peers.retain(|id, peer| {
            let keep = wanted
                .get(id)
                .is_some_and(|person| person.session == peer.person.session);
            if !keep {
                stop_peer(peer);
            }
            keep
        });
        let bus = current.bus.clone();
        for (id, person) in wanted {
            current.peers.entry(id).or_insert_with(|| {
                let peer = Arc::new(Peer::new(person));
                if self.local < id {
                    for track in 0..if bus.internet.is_some() { 2 } else { 4 } {
                        self.runtime.spawn(dial(
                            self.control.clone(),
                            id,
                            session.to_owned(),
                            Arc::clone(&peer),
                            bus.clone(),
                            track,
                        ));
                    }
                }
                peer
            });
        }
        let selected = active_microphones(&current.peers);
        for (id, peer) in &current.peers {
            let requested = selected.contains(id);
            if !requested && let Ok(mut incoming) = peer.incoming.lock() {
                incoming.clear_voice();
            }
            peer.request_voice.send_if_modified(|current| {
                if *current == requested {
                    false
                } else {
                    *current = requested;
                    true
                }
            });
            if let Some(invite) = &invite {
                self.subscribe_live(*id, peer, invite);
            }
        }
        Ok(())
    }

    pub fn clear(&self) {
        if let Ok(mut scope) = self.scope.lock() {
            end(scope.take());
        }
        self.hub.clear();
    }

    pub fn forwarding(&self) -> bool {
        self.hub.forwarding()
    }

    pub fn set_forwarding(&self, enabled: bool) {
        if self.hub.forwarding() == enabled {
            return;
        }
        self.hub.set_forwarding(enabled);
        if let Ok(scope) = self.scope.lock()
            && let Some(scope) = scope.as_ref()
        {
            for (id, peer) in &scope.peers {
                if let Ok(mut subscriptions) = peer.live.lock() {
                    peer.live_generation.fetch_add(1, Relaxed);
                    for (_, stop) in std::mem::take(&mut *subscriptions) {
                        stop.send_replace(true);
                    }
                }
                if let Some(invite) = &scope.invite {
                    self.subscribe_live(*id, peer, invite);
                }
            }
        }
    }

    pub fn set_watching(&self, id: &str, watching: bool) {
        let Ok(scope) = self.scope.lock() else {
            return;
        };
        let Some(scope) = scope.as_ref() else {
            return;
        };
        let Some((peer_id, peer)) = scope.peers.iter().find(|(_, peer)| peer.person.id == id)
        else {
            return;
        };
        peer.wants_live.store(watching, Relaxed);
        if !watching {
            peer.live_generation.fetch_add(1, Relaxed);
            if let Ok(mut subscriptions) = peer.live.lock() {
                for (_, stop) in std::mem::take(&mut *subscriptions) {
                    stop.send_replace(true);
                }
            }
            peer.waiting_for_live.store(false, Relaxed);
            if let Ok(mut incoming) = peer.incoming.lock() {
                incoming.clear_screen();
            }
        } else if let Some(invite) = &scope.invite {
            self.subscribe_live(*peer_id, peer, invite);
        }
    }

    pub fn set_public_forwarders(&self, peers: Vec<PeerId>) {
        self.hub.set_public_forwarders(peers);
    }

    fn subscribe_live(&self, id: PeerId, peer: &Arc<Peer>, invite: &Invite) {
        let Ok(mut subscriptions) = peer.live.lock() else {
            return;
        };
        let (sharing, request_keyframe) =
            peer.incoming.lock().map_or((false, false), |mut incoming| {
                let watching = peer.wants_live.load(Relaxed);
                (
                    incoming.sharing,
                    incoming.sharing && watching && incoming.take_keyframe_request(Instant::now()),
                )
            });
        if !sharing {
            peer.wants_live.store(false, Relaxed);
        }
        let watching = peer.wants_live.load(Relaxed);
        if request_keyframe {
            self.hub
                .request_keyframe(&self.runtime, id, &peer.person.session, invite);
        }
        if !sharing || !watching {
            if !subscriptions.is_empty() || !sharing {
                peer.live_generation.fetch_add(1, Relaxed);
                for track in [2, 3, 4] {
                    if let Some(stop) = subscriptions.remove(&track) {
                        stop.send_replace(true);
                    }
                }
            }
            peer.waiting_for_live.store(false, Relaxed);
            return;
        }
        let detail = peer.person.svc
            && peer.video_detail.lock().ok().is_some_and(|detail| {
                detail.is_some_and(|(at, full)| full && at.elapsed() < Duration::from_secs(1))
            });
        if !detail && let Some(stop) = subscriptions.remove(&4) {
            stop.send_replace(true);
        }
        for track in 2..=if detail { 4 } else { 3 } {
            if !sharing || subscriptions.contains_key(&track) {
                continue;
            }
            let peer = peer.clone();
            let Ok(decoder) = opus::Decoder::new(48_000, opus::Channels::Mono) else {
                continue;
            };
            let decoder = Mutex::new(decoder);
            let quiet = self.quiet;
            let session = peer.person.session.clone();
            let generation = peer.live_generation.load(Relaxed);
            let callback = Arc::new(move |packet: Option<LivePacket>| {
                let Ok(mut incoming) = peer.incoming.lock() else {
                    return;
                };
                // Cancellation can race an already received packet. A previous
                // subscription must not repaint or refill audio after a restart.
                if generation != peer.live_generation.load(Relaxed)
                    || *peer.stop.borrow()
                    || !incoming.joined
                    || !incoming.sharing
                {
                    return;
                }
                let Some(LivePacket {
                    sequence,
                    bytes,
                    datagram,
                }) = packet
                else {
                    if track == 3 && !peer.waiting_for_live.swap(true, Relaxed) {
                        incoming.reset_playout();
                    }
                    return;
                };
                if track == 3 {
                    incoming.screen_datagram = datagram;
                }
                let stamp = timing::timestamp(sequence);
                if track == 2 && stamp.is_some() && peer.waiting_for_live.load(Relaxed) {
                    return;
                }
                let kind = match track {
                    1 => Kind::Mic,
                    2 => Kind::WindowSound,
                    4 => Kind::PictureEnhanced,
                    _ => Kind::Picture,
                };
                let bytes = if track < 3 {
                    let Ok(mut decoder) = decoder.lock() else {
                        return;
                    };
                    let mut pcm = [0_i16; 480];
                    let Ok(count) = decoder.decode(&bytes, &mut pcm, false) else {
                        return;
                    };
                    pcm[..count]
                        .iter()
                        .flat_map(|sample| sample.to_le_bytes())
                        .collect()
                } else {
                    bytes
                };
                if track == 3 {
                    peer.waiting_for_live.store(false, Relaxed);
                }
                incoming.receive_at(kind, bytes, true, quiet, stamp, Instant::now());
            });
            subscriptions.insert(
                track,
                self.hub.subscribe_packets(
                    &self.runtime,
                    id,
                    session,
                    track,
                    invite.clone(),
                    callback,
                ),
            );
        }
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        self.clear();
        self.listener.abort();
    }
}

fn end(scope: Option<Scope>) {
    if let Some(scope) = scope {
        for peer in scope.peers.into_values() {
            stop_peer(&peer);
        }
    }
}

fn stop_peer(peer: &Peer) {
    peer.stop.send_replace(true);
    peer.live_generation.fetch_add(1, Relaxed);
    if let Ok(mut subscriptions) = peer.live.lock() {
        for (_, stop) in std::mem::take(&mut *subscriptions) {
            stop.send_replace(true);
        }
    }
    if let Ok(mut incoming) = peer.incoming.lock() {
        *incoming = Incoming::default();
    }
    peer.waiting_for_live.store(false, Relaxed);
}

fn encoder(track: u8) -> io::Result<opus::Encoder> {
    let mut encoder = opus::Encoder::new(
        48_000,
        opus::Channels::Mono,
        if track == 1 {
            opus::Application::Voip
        } else {
            opus::Application::Audio
        },
    )
    .map_err(io::Error::other)?;
    encoder
        .set_bitrate(opus::Bitrate::Bits(if track == 1 {
            32_000
        } else {
            64_000
        }))
        .map_err(io::Error::other)?;
    Ok(encoder)
}

async fn dial(
    mut control: Control,
    id: PeerId,
    session: String,
    peer: Arc<Peer>,
    bus: Bus,
    track: u8,
) {
    let mut cancel = peer.stop.subscribe();
    while !*cancel.borrow_and_update() {
        if track != 0 && (!peer.modern.load(Relaxed) || !peer.online.load(Relaxed)) {
            tokio::select! { _ = sleep(Duration::from_millis(100)) => {}, _ = cancel.changed() => break }
            continue;
        }
        let start = async {
            let (stream, modern) = match control.open_stream(id, PROTOCOL).await {
                Ok(stream) => (stream, true),
                Err(_) if track == 0 => (
                    control
                        .open_stream(id, LEGACY_PROTOCOL)
                        .await
                        .map_err(io::Error::other)?,
                    false,
                ),
                Err(error) => return Err(io::Error::other(error)),
            };
            let stream = connect(stream, &session, &peer.person.session, track, modern).await?;
            Ok::<_, io::Error>((stream, modern))
        };
        let socket = tokio::select! {
            socket = timeout(HANDSHAKE, start) => socket,
            _ = cancel.changed() => break,
        };
        if let Ok(Ok((stream, modern))) = socket {
            exchange(stream, &peer, &bus, track, modern).await;
        }
        tokio::select! {
            _ = sleep(Duration::from_millis(600)) => {},
            _ = cancel.changed() => break,
        }
    }
}

async fn connect(
    mut stream: Stream,
    local: &str,
    remote: &str,
    track: u8,
    modern: bool,
) -> io::Result<Stream> {
    stream.write_all(local.as_bytes()).await?;
    stream.write_all(remote.as_bytes()).await?;
    if modern {
        stream.write_all(&[track]).await?;
    }
    stream.flush().await?;
    let mut ack = [0];
    stream.read_exact(&mut ack).await?;
    if ack != [1] {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Sessão de mídia recusada",
        ));
    }
    Ok(stream)
}

async fn accept(
    mut stream: Stream,
    remote: &str,
    local: &str,
    modern: bool,
) -> io::Result<(Stream, u8)> {
    let mut header = [0; 64];
    stream.read_exact(&mut header).await?;
    if &header[..32] != remote.as_bytes() || &header[32..] != local.as_bytes() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Sessão de mídia inválida",
        ));
    }
    let mut track = [0];
    if modern {
        stream.read_exact(&mut track).await?;
    }
    if track[0] > 3 {
        return Err(io::Error::other("Trilha de mídia inválida."));
    }
    stream.write_all(&[1]).await?;
    stream.flush().await?;
    Ok((stream, track[0]))
}

async fn exchange(stream: Stream, peer: &Peer, bus: &Bus, track: u8, modern: bool) {
    let mut cancel = peer.stop.subscribe();
    let mask = 1 << track;
    if *cancel.borrow_and_update() || peer.tracks.fetch_or(mask, Relaxed) & mask != 0 {
        return;
    }
    if track == 0 {
        peer.modern.store(modern, Relaxed);
        peer.online.store(true, Relaxed);
    }
    let (reader, writer) = stream.split();
    tokio::select! {
        biased;
        _ = cancel.changed() => {},
        _ = read(reader, peer, bus.quiet, track, modern) => {},
        _ = write(writer, peer, bus, track, modern) => {},
    }
    if track == 0
        && let Ok(mut incoming) = peer.incoming.lock()
    {
        *incoming = Incoming::default();
    }
    peer.tracks.fetch_and(!mask, Relaxed);
    if track == 0 {
        peer.online.store(false, Relaxed);
    }
}

async fn read(
    mut stream: impl AsyncRead + Unpin,
    peer: &Peer,
    quiet: bool,
    track: u8,
    modern: bool,
) -> io::Result<()> {
    let mut header = [0; 5];
    let mut decoder = opus::Decoder::new(48_000, opus::Channels::Mono).map_err(io::Error::other)?;
    loop {
        stream.read_exact(&mut header).await?;
        let size = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
        let compressed =
            modern && (header[0] == Kind::Mic as u8 || header[0] == Kind::WindowSound as u8);
        let kind = if compressed && (1..=1275).contains(&size) {
            if header[0] == Kind::Mic as u8 {
                Kind::Mic
            } else {
                Kind::WindowSound
            }
        } else {
            Kind::read(header[0], size)?
        };
        if modern && lane(kind) != track {
            return Err(io::Error::other("Pacote em trilha incorreta."));
        }
        let mut bytes = vec![0; size];
        stream.read_exact(&mut bytes).await?;
        if matches!(kind, Kind::VoiceLevel) {
            peer.activity
                .store(u32::from(u16::from_be_bytes([bytes[0], bytes[1]])), Relaxed);
            continue;
        }
        if matches!(kind, Kind::VoiceRequest) {
            peer.wants_voice.store(bytes[0] == 1, Relaxed);
            continue;
        }
        if matches!(kind, Kind::MuteMic | Kind::Leave) {
            peer.activity.store(0, Relaxed);
        }
        if matches!(kind, Kind::StopShare | Kind::Leave) {
            peer.wants_live.store(false, Relaxed);
            peer.live_generation.fetch_add(1, Relaxed);
            if let Ok(mut subscriptions) = peer.live.lock() {
                for (_, stop) in std::mem::take(&mut *subscriptions) {
                    stop.send_replace(true);
                }
            }
            peer.waiting_for_live.store(false, Relaxed);
        }
        if matches!(
            kind,
            Kind::WindowSound | Kind::Picture | Kind::PictureEnhanced
        ) && !peer.wants_live.load(Relaxed)
        {
            continue;
        }
        if compressed {
            let mut pcm = [0_i16; 480];
            let count = decoder
                .decode(&bytes, &mut pcm, false)
                .map_err(io::Error::other)?;
            bytes = pcm[..count]
                .iter()
                .flat_map(|sample| sample.to_le_bytes())
                .collect();
        }
        if let Ok(mut incoming) = peer.incoming.lock()
            && !*peer.stop.borrow()
        {
            incoming.receive(kind, bytes, true, quiet);
        }
    }
}

async fn write(
    mut stream: impl AsyncWrite + Unpin,
    peer: &Peer,
    bus: &Bus,
    track: u8,
    modern: bool,
) -> io::Result<()> {
    let mut packets = bus.packets.subscribe();
    let mut encoder = opus::Encoder::new(
        48_000,
        opus::Channels::Mono,
        if track == 1 {
            opus::Application::Voip
        } else {
            opus::Application::Audio
        },
    )
    .map_err(io::Error::other)?;
    encoder
        .set_bitrate(opus::Bitrate::Bits(if track == 1 {
            32_000
        } else {
            64_000
        }))
        .map_err(io::Error::other)?;
    if !modern || track == 0 {
        write_packet(&mut stream, Kind::Join, &[]).await?;
        write_flags(&mut stream, bus).await?;
    }
    let mut activity = tokio::time::interval(Duration::from_millis(200));
    loop {
        let packet = tokio::select! {
            packet = packets.recv() => packet,
            _ = activity.tick(), if modern && track == 0 => {
                let peak = if bus.flags.lock().is_ok_and(|flags| flags.mic) { bus.level.load(Relaxed) as u16 } else { 0 };
                write_packet(&mut stream, Kind::VoiceLevel, &peak.to_be_bytes()).await?;
                let requested = *peer.request_voice.borrow();
                write_packet(&mut stream, Kind::VoiceRequest, &[u8::from(requested)]).await?;
                continue;
            }
        };
        match packet {
            Ok((kind, bytes)) if !modern || lane(kind) == track => {
                if modern && track == 1 && !peer.wants_voice.load(Relaxed) {
                    continue;
                }
                let bytes = if modern && (track == 1 || track == 2) {
                    let pcm: Vec<i16> = bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|sample| i16::from_le_bytes(*sample))
                        .collect();
                    encoder.encode_vec(&pcm, 1275).map_err(io::Error::other)?
                } else {
                    bytes
                };
                write_packet(&mut stream, kind, &bytes).await?;
            }
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(_)) if !modern || track == 0 => {
                write_flags(&mut stream, bus).await?
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return Ok(()),
        }
    }
}

fn lane(kind: Kind) -> u8 {
    match kind {
        Kind::Mic => 1,
        Kind::WindowSound => 2,
        Kind::Picture => 3,
        Kind::PictureEnhanced => 4,
        _ => 0,
    }
}

fn active_microphones(peers: &BTreeMap<PeerId, Arc<Peer>>) -> std::collections::BTreeSet<PeerId> {
    rank_microphones(
        peers
            .iter()
            .map(|(id, peer)| (*id, peer.activity.load(Relaxed))),
    )
}

fn rank_microphones(
    levels: impl Iterator<Item = (PeerId, u32)>,
) -> std::collections::BTreeSet<PeerId> {
    let mut ranked: Vec<_> = levels.collect();
    ranked.sort_by(|(left_id, left), (right_id, right)| {
        right.cmp(left).then_with(|| left_id.cmp(right_id))
    });
    ranked.into_iter().take(8).map(|(id, _)| id).collect()
}

async fn write_flags(stream: &mut (impl AsyncWrite + Unpin), bus: &Bus) -> io::Result<()> {
    let flags = bus.flags.lock().map(|flags| *flags).unwrap_or_default();
    write_packet(
        stream,
        if flags.mic {
            Kind::OpenMic
        } else {
            Kind::MuteMic
        },
        &[],
    )
    .await?;
    write_packet(
        stream,
        if flags.sharing {
            Kind::Share
        } else {
            Kind::StopShare
        },
        &[],
    )
    .await
}

async fn write_packet(
    stream: &mut (impl AsyncWrite + Unpin),
    kind: Kind,
    bytes: &[u8],
) -> io::Result<()> {
    let len = (bytes.len() as u32).to_be_bytes();
    stream
        .write_all(&[kind as u8, len[0], len[1], len[2], len[3]])
        .await?;
    stream.write_all(bytes).await?;
    stream.flush().await
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn encrypted_video_microphone_and_screen_audio_arrive_on_separate_tracks_before_output() {
        use crate::{
            call,
            internet::routing::{Settings, run_public_node},
            room::{Command, Node},
        };
        use tokio::sync::oneshot;
        let data = tempfile::tempdir().unwrap();
        let relay_data = data.path().join("relay");
        let (store, key) = crate::social::Store::open(Some(&relay_data), "relay".into()).unwrap();
        let relay_peer = key.public().to_peer_id();
        drop(store);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let relay = tokio::spawn(async move {
            run_public_node(
                &relay_data,
                vec![format!("/ip4/127.0.0.1/tcp/{port}").parse().unwrap()],
                vec![],
                Settings::default(),
            )
            .await
        });
        sleep(Duration::from_millis(100)).await;
        let settings = Settings::new(vec![
            format!("/ip4/127.0.0.1/tcp/{port}/p2p/{relay_peer}")
                .parse()
                .unwrap(),
        ])
        .unwrap()
        .with_relay_only();
        let invite = Invite::create("Trilhas independentes").unwrap();
        let group = invite.group_id();
        let runtime = Handle::current();
        let mut actors = Vec::new();
        for index in 0..2 {
            let (node, handle) = Node::with_internet(
                "local".into(),
                format!("Fonte {index}"),
                false,
                "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
                vec![],
                None,
                Some(settings.clone()),
            )
            .unwrap();
            let media = Media::new(
                runtime.clone(),
                node.native_identity().public().to_peer_id(),
                node.native_streams(),
                true,
                node.native_identity(),
                vec![],
            )
            .unwrap();
            let task = tokio::spawn(node.run());
            let (reply, result) = oneshot::channel();
            handle
                .send(Command::JoinInternet(invite.clone(), reply))
                .await
                .unwrap();
            result.await.unwrap().unwrap();
            let session = format!("{:032x}", index + 1);
            let (reply, result) = oneshot::channel();
            handle
                .send(Command::Call(
                    call::Request {
                        group: group.clone(),
                        session: session.clone(),
                        channel: None,
                        action: call::Action::JoinNative {
                            h264: false,
                            interframe: false,
                            svc: false,
                        },
                    },
                    reply,
                ))
                .await
                .unwrap();
            result.await.unwrap().unwrap();
            media.sync(&session, vec![], Some(invite.clone())).unwrap();
            actors.push((media, handle, task, session));
        }
        let outgoing = actors[0].0.outgoing();
        outgoing.control(Kind::OpenMic).unwrap();
        outgoing.control(Kind::Share).unwrap();
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 72)
            .encode(
                &[20, 80, 160].repeat(16 * 16),
                16,
                16,
                jpeg_encoder::ColorType::Rgb,
            )
            .unwrap();
        let tone = |frequency: f32| {
            (0..480)
                .flat_map(|sample| {
                    (((sample as f32 * frequency).sin() * 8000.0) as i16).to_le_bytes()
                })
                .collect::<Vec<u8>>()
        };
        assert!(actors[0].0.forwarding());
        assert!(actors[1].0.forwarding());
        let source_id = actors[0].0.local.to_string();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut watching_started = false;
        let mut quiet_ticks = 0_u8;
        let mut microphone_muted = false;
        loop {
            for (index, (media, handle, _, session)) in actors.iter().enumerate() {
                let (reply, result) = oneshot::channel();
                handle
                    .send(Command::Call(
                        call::Request {
                            group: group.clone(),
                            session: session.clone(),
                            channel: None,
                            action: call::Action::Sync {
                                sharing: index == 0,
                                screen_audio: index == 0,
                                after: 0,
                            },
                        },
                        reply,
                    ))
                    .await
                    .unwrap();
                media
                    .sync(
                        session,
                        result.await.unwrap().unwrap().peers,
                        Some(invite.clone()),
                    )
                    .unwrap();
            }
            if !microphone_muted {
                outgoing.media(Kind::Mic, tone(0.13));
            }
            outgoing.media(Kind::WindowSound, tone(0.23));
            outgoing.media(Kind::Picture, jpeg.clone());
            if let Some(peer) = actors[1].0.peers().first() {
                let mut incoming = peer.incoming.lock().unwrap();
                if !watching_started {
                    assert!(!peer.watching());
                    assert!(incoming.take_picture().is_none());
                    assert_eq!(incoming.window_level, 0.0);
                    if incoming.sharing {
                        quiet_ticks += 1;
                        if quiet_ticks >= 8 {
                            drop(incoming);
                            watching_started = true;
                            actors[1].0.set_watching(&source_id, true);
                            continue;
                        }
                    }
                } else if incoming.take_picture().is_some_and(|picture| {
                    jpeg_decoder::Decoder::new(std::io::Cursor::new(picture))
                        .decode()
                        .is_ok()
                }) && incoming.window_level > 0.01
                {
                    if microphone_muted && incoming.voice_level == 0.0 && !incoming.microphone {
                        break;
                    }
                    if !microphone_muted && incoming.voice_level > 0.01 {
                        drop(incoming);
                        microphone_muted = true;
                        outgoing.control(Kind::MuteMic).unwrap();
                    }
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "[--muted] O vídeo e as duas trilhas não chegaram independentemente pelo relay."
            );
            sleep(Duration::from_millis(30)).await;
        }
        let viewer = actors[1].0.peers().remove(0);
        // Redundant forwarding confirmation must not tear down an active stream.
        actors[1].0.set_forwarding(true);
        {
            let incoming = viewer.incoming.lock().unwrap();
            let (frames, bytes) = incoming.picture_rates();
            assert!(frames > 0 && bytes >= jpeg.len());
            // Signals were measured, but quiet mode never queued physical output.
            assert!(incoming.window_level > 0.01);
            assert!(incoming.screen_uses_common_clock());
        }
        outgoing.control(Kind::StopShare).unwrap();
        timeout(Duration::from_secs(5), async {
            while viewer.incoming.lock().unwrap().sharing {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert!(!viewer.watching());
        {
            let mut incoming = viewer.incoming.lock().unwrap();
            assert!(incoming.take_picture().is_none());
            assert!(!incoming.screen_uses_common_clock());
            assert_eq!(incoming.picture_rates(), (0, 0));
            assert_eq!(incoming.window_level, 0.0);
            assert_eq!(incoming.next_sample(), 0.0);
        }
        // Drive subscription teardown, then start again with the same peer ID.
        // Re-entering must require opting in again before establishing media.
        for (media, _, _, session) in &actors {
            let people = media
                .peers()
                .iter()
                .map(|peer| peer.person.clone())
                .collect();
            media.sync(session, people, Some(invite.clone())).unwrap();
        }
        outgoing.control(Kind::Share).unwrap();
        let mut re_watched = false;
        timeout(Duration::from_secs(15), async {
            loop {
                for (media, _, _, session) in &actors {
                    let people = media
                        .peers()
                        .iter()
                        .map(|peer| peer.person.clone())
                        .collect();
                    media.sync(session, people, Some(invite.clone())).unwrap();
                }
                outgoing.media(Kind::Picture, jpeg.clone());
                outgoing.media(Kind::WindowSound, tone(0.23));
                {
                    let mut incoming = viewer.incoming.lock().unwrap();
                    if !re_watched {
                        assert!(!viewer.watching());
                        assert!(incoming.take_picture().is_none());
                        assert_eq!(incoming.window_level, 0.0);
                        if incoming.sharing {
                            drop(incoming);
                            re_watched = true;
                            actors[1].0.set_watching(&source_id, true);
                        }
                    } else if incoming.take_picture().is_some() && incoming.window_level > 0.01 {
                        break;
                    }
                }
                sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap();
        actors[1].0.clear();
        {
            let mut incoming = viewer.incoming.lock().unwrap();
            assert!(!incoming.sharing && !incoming.joined);
            assert!(incoming.take_picture().is_none());
            assert!(!incoming.screen_uses_common_clock());
            assert_eq!(incoming.picture_rates(), (0, 0));
            assert_eq!(incoming.next_sample(), 0.0);
        }
        for (media, _, task, _) in actors {
            media.clear();
            task.abort();
        }
        relay.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn nine_network_microphones_deliver_only_the_eight_selected_tracks_without_audio_output()
    {
        use crate::{
            call,
            internet::routing::{Settings, run_public_node},
            room::{Command, Node},
        };
        use tokio::sync::oneshot;
        let data = tempfile::tempdir().unwrap();
        let relay_data = data.path().join("relay");
        let (store, key) = crate::social::Store::open(Some(&relay_data), "relay".into()).unwrap();
        let relay_peer = key.public().to_peer_id();
        drop(store);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let relay = tokio::spawn(async move {
            run_public_node(
                &relay_data,
                vec![format!("/ip4/127.0.0.1/tcp/{port}").parse().unwrap()],
                vec![],
                Settings::default(),
            )
            .await
        });
        sleep(Duration::from_millis(100)).await;
        let settings = Settings::new(vec![
            format!("/ip4/127.0.0.1/tcp/{port}/p2p/{relay_peer}")
                .parse()
                .unwrap(),
        ])
        .unwrap()
        .with_relay_only();
        let invite = Invite::create("Nove microfones ativos").unwrap();
        let group = invite.group_id();
        let runtime = Handle::current();
        let mut actors = Vec::new();
        for index in 0..10 {
            let (node, handle) = Node::with_internet(
                "local".into(),
                format!("Fonte {index}"),
                false,
                "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
                vec![],
                None,
                Some(settings.clone()),
            )
            .unwrap();
            let media = Media::new(
                runtime.clone(),
                node.native_identity().public().to_peer_id(),
                node.native_streams(),
                true,
                node.native_identity(),
                vec![],
            )
            .unwrap();
            media.set_forwarding(true);
            let task = tokio::spawn(node.run());
            let (reply, result) = oneshot::channel();
            handle
                .send(Command::JoinInternet(invite.clone(), reply))
                .await
                .unwrap();
            result.await.unwrap().unwrap();
            let session = format!("{:032x}", index + 1);
            let (reply, result) = oneshot::channel();
            handle
                .send(Command::Call(
                    call::Request {
                        group: group.clone(),
                        session: session.clone(),
                        channel: None,
                        action: call::Action::JoinNative {
                            h264: false,
                            interframe: false,
                            svc: false,
                        },
                    },
                    reply,
                ))
                .await
                .unwrap();
            result.await.unwrap().unwrap();
            media.sync(&session, vec![], Some(invite.clone())).unwrap();
            if index > 0 {
                media.outgoing().control(Kind::OpenMic).unwrap();
            }
            actors.push((media, handle, task, session));
        }
        let mut boosted = false;
        let mut deadline = tokio::time::Instant::now() + Duration::from_secs(45);
        loop {
            for (media, handle, _, session) in &actors {
                let (reply, result) = oneshot::channel();
                handle
                    .send(Command::Call(
                        call::Request {
                            group: group.clone(),
                            session: session.clone(),
                            channel: None,
                            action: call::Action::Sync {
                                sharing: false,
                                screen_audio: false,
                                after: 0,
                            },
                        },
                        reply,
                    ))
                    .await
                    .unwrap();
                media
                    .sync(
                        session,
                        result.await.unwrap().unwrap().peers,
                        Some(invite.clone()),
                    )
                    .unwrap();
            }
            for (index, (media, _, _, _)) in actors.iter().enumerate().skip(1) {
                let amplitude = if boosted && index == 1 {
                    24_000.0
                } else {
                    index as f32 * 2000.0
                };
                let pcm: Vec<u8> = (0..480)
                    .flat_map(|sample| {
                        (((sample as f32 * 0.13).sin() * amplitude) as i16).to_le_bytes()
                    })
                    .collect();
                media.outgoing().media(Kind::Mic, pcm);
            }
            let peers = actors[0].0.peers();
            let active = peers
                .iter()
                .filter(|peer| peer.activity.load(Relaxed) > 0)
                .count();
            let received = peers
                .iter()
                .filter(|peer| peer.incoming.lock().unwrap().voice_level > 0.01)
                .count();
            let excluded = if boosted {
                actors[2].0.local
            } else {
                actors[1].0.local
            };
            let excluded_is_silent = peers.iter().any(|peer| {
                peer.person.id == excluded.to_string()
                    && peer.incoming.lock().unwrap().voice_level == 0.0
            });
            if active == 9 && received == 8 && excluded_is_silent {
                if boosted {
                    break;
                }
                boosted = true;
                deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "[--muted] active={active}, received={received}, boosted={boosted}; peers={:?}",
                peers
                    .iter()
                    .map(|peer| (
                        peer.person.name.clone(),
                        peer.activity.load(Relaxed),
                        peer.incoming.lock().unwrap().voice_level,
                        peer.online.load(Relaxed),
                        peer.live
                            .lock()
                            .unwrap()
                            .keys()
                            .copied()
                            .collect::<Vec<_>>()
                    ))
                    .collect::<Vec<_>>()
            );
            sleep(Duration::from_millis(50)).await;
        }
        for (media, _, task, _) in actors {
            media.clear();
            task.abort();
        }
        relay.abort();
    }

    #[test]
    fn nine_active_sources_select_eight_and_switch_when_activity_changes() {
        let mut peers = Vec::new();
        for index in 1..=9 {
            let id = libp2p::identity::Keypair::generate_ed25519()
                .public()
                .to_peer_id();
            peers.push((id, index * 100));
        }
        let quietest = peers[0].0;
        let selected = rank_microphones(peers.iter().copied());
        assert_eq!(selected.len(), 8);
        assert!(!selected.contains(&quietest));
        peers[0].1 = 1000;
        assert!(rank_microphones(peers.iter().copied()).contains(&quietest));
        assert_eq!(rank_microphones(peers.iter().copied()).len(), 8);
    }

    #[test]
    fn opus_preserves_microphone_and_screen_audio_before_muted_output() {
        for track in [1, 2] {
            let mut encoder = encoder(track).unwrap();
            let mut decoder = opus::Decoder::new(48_000, opus::Channels::Mono).unwrap();
            let samples: Vec<i16> = (0..480)
                .map(|index| ((index as f32 * 0.13).sin() * 8000.0) as i16)
                .collect();
            let mut decoded = [0; 480];
            for _ in 0..4 {
                let encoded = encoder.encode_vec(&samples, 1275).unwrap();
                assert_eq!(decoder.decode(&encoded, &mut decoded, false).unwrap(), 480);
            }
            assert!(decoded.iter().any(|sample| sample.unsigned_abs() > 1000));
        }
    }
}
