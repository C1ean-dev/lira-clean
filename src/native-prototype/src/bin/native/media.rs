use std::{
    collections::BTreeMap,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
    },
    time::Duration,
};

use futures::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, StreamExt};
use libp2p::{PeerId, StreamProtocol, swarm::Stream};
use libp2p_stream::Control;
use lira_clean::call::Participant;
use lira_native_prototype::link::{Incoming, Kind, Outgoing};
use tokio::{
    runtime::Handle,
    sync::{Semaphore, broadcast, watch},
    time::{sleep, timeout},
};

const PROTOCOL: StreamProtocol = StreamProtocol::new("/lira-clean/native-media/1");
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
    stop: watch::Sender<bool>,
}

impl Peer {
    fn new(person: Participant) -> Self {
        Self {
            person,
            incoming: Arc::new(Mutex::new(Incoming::default())),
            online: AtomicBool::new(false),
            stop: watch::channel(false).0,
        }
    }
}

struct Scope {
    session: String,
    peers: BTreeMap<PeerId, Arc<Peer>>,
    bus: Bus,
}

#[derive(Clone)]
struct Bus {
    packets: broadcast::Sender<Packet>,
    flags: Arc<Mutex<Flags>>,
    quiet: bool,
}

pub struct Media {
    runtime: Handle,
    local: PeerId,
    control: Control,
    scope: Arc<Mutex<Option<Scope>>>,
    quiet: bool,
    listener: tokio::task::JoinHandle<()>,
}

impl Media {
    pub fn new(
        runtime: Handle,
        local: PeerId,
        mut control: Control,
        quiet: bool,
    ) -> io::Result<Self> {
        let mut incoming = control.accept(PROTOCOL).map_err(io::Error::other)?;
        let scope = Arc::new(Mutex::new(None::<Scope>));
        let listener = runtime.spawn({
            let scope = Arc::clone(&scope);
            async move {
                let permits = Arc::new(Semaphore::new(16));
                while let Some((id, stream)) = incoming.next().await {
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
                            if let Ok(Ok(stream)) =
                                timeout(HANDSHAKE, accept(stream, &peer.person.session, &session))
                                    .await
                            {
                                drop(permit);
                                exchange(stream, &peer, &bus).await;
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
        })
    }

    pub fn outgoing(&self) -> Outgoing {
        let bus = self
            .scope
            .lock()
            .ok()
            .and_then(|scope| scope.as_ref().map(|active| active.bus.clone()));
        Outgoing::new(move |kind, bytes, control| {
            let Some(bus) = &bus else { return Ok(()) };
            if control && let Ok(mut flags) = bus.flags.lock() {
                match kind {
                    Kind::Share => flags.sharing = true,
                    Kind::StopShare => flags.sharing = false,
                    Kind::OpenMic => flags.mic = true,
                    Kind::MuteMic => flags.mic = false,
                    _ => {}
                }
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

    pub fn mixer(&self, sounds: bool) -> impl Fn(&mut [f32]) + Send + 'static {
        let scope = Arc::clone(&self.scope);
        let tone = AtomicU32::new(if sounds { 4_800 } else { 0 });
        move |samples| {
            if let Ok(scope) = scope.lock()
                && let Some(current) = scope.as_ref()
            {
                for peer in current.peers.values() {
                    if let Ok(mut incoming) = peer.incoming.lock() {
                        for sample in samples.iter_mut() {
                            *sample += incoming.next_sample();
                        }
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
        }
    }

    pub fn sync(&self, session: &str, people: Vec<Participant>) {
        let Ok(mut scope) = self.scope.lock() else {
            return;
        };
        if scope
            .as_ref()
            .is_some_and(|current| current.session != session)
        {
            end(scope.take());
        }
        let current = scope.get_or_insert_with(|| Scope {
            session: session.to_owned(),
            peers: BTreeMap::new(),
            bus: Bus {
                packets: broadcast::channel(24).0,
                flags: Default::default(),
                quiet: self.quiet,
            },
        });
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
                peer.stop.send_replace(true);
            }
            keep
        });
        let bus = current.bus.clone();
        for (id, person) in wanted {
            current.peers.entry(id).or_insert_with(|| {
                let peer = Arc::new(Peer::new(person));
                if self.local < id {
                    self.runtime.spawn(dial(
                        self.control.clone(),
                        id,
                        session.to_owned(),
                        Arc::clone(&peer),
                        bus.clone(),
                    ));
                }
                peer
            });
        }
    }

    pub fn clear(&self) {
        if let Ok(mut scope) = self.scope.lock() {
            end(scope.take());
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
            peer.stop.send_replace(true);
        }
    }
}

async fn dial(mut control: Control, id: PeerId, session: String, peer: Arc<Peer>, bus: Bus) {
    let mut cancel = peer.stop.subscribe();
    while !*cancel.borrow_and_update() {
        let start = async {
            let stream = control
                .open_stream(id, PROTOCOL)
                .await
                .map_err(io::Error::other)?;
            connect(stream, &session, &peer.person.session).await
        };
        let socket = tokio::select! {
            socket = timeout(HANDSHAKE, start) => socket,
            _ = cancel.changed() => break,
        };
        if let Ok(Ok(stream)) = socket {
            exchange(stream, &peer, &bus).await;
        }
        tokio::select! {
            _ = sleep(Duration::from_millis(600)) => {},
            _ = cancel.changed() => break,
        }
    }
}

async fn connect(mut stream: Stream, local: &str, remote: &str) -> io::Result<Stream> {
    stream.write_all(local.as_bytes()).await?;
    stream.write_all(remote.as_bytes()).await?;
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

async fn accept(mut stream: Stream, remote: &str, local: &str) -> io::Result<Stream> {
    let mut header = [0; 64];
    stream.read_exact(&mut header).await?;
    if &header[..32] != remote.as_bytes() || &header[32..] != local.as_bytes() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Sessão de mídia inválida",
        ));
    }
    stream.write_all(&[1]).await?;
    stream.flush().await?;
    Ok(stream)
}

async fn exchange(stream: Stream, peer: &Peer, bus: &Bus) {
    let mut cancel = peer.stop.subscribe();
    if *cancel.borrow_and_update() || peer.online.swap(true, Relaxed) {
        return;
    }
    let (reader, writer) = stream.split();
    tokio::select! {
        biased;
        _ = cancel.changed() => {},
        _ = read(reader, peer, bus.quiet) => {},
        _ = write(writer, bus) => {},
    }
    if let Ok(mut incoming) = peer.incoming.lock() {
        *incoming = Incoming::default();
    }
    peer.online.store(false, Relaxed);
}

async fn read(mut stream: impl AsyncRead + Unpin, peer: &Peer, quiet: bool) -> io::Result<()> {
    let mut header = [0; 5];
    loop {
        stream.read_exact(&mut header).await?;
        let size = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
        let kind = Kind::read(header[0], size)?;
        let mut bytes = vec![0; size];
        stream.read_exact(&mut bytes).await?;
        if let Ok(mut incoming) = peer.incoming.lock() {
            incoming.receive(kind, bytes, true, quiet);
        }
    }
}

async fn write(mut stream: impl AsyncWrite + Unpin, bus: &Bus) -> io::Result<()> {
    let mut packets = bus.packets.subscribe();
    write_packet(&mut stream, Kind::Join, &[]).await?;
    write_flags(&mut stream, bus).await?;
    loop {
        match packets.recv().await {
            Ok((kind, bytes)) => write_packet(&mut stream, kind, &bytes).await?,
            Err(broadcast::error::RecvError::Lagged(_)) => write_flags(&mut stream, bus).await?,
            Err(broadcast::error::RecvError::Closed) => return Ok(()),
        }
    }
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
