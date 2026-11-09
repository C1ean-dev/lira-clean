use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};

use futures::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, StreamExt as _};
use libp2p::{PeerId, StreamProtocol, identity::Keypair};
use libp2p_stream::Control;
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, broadcast, watch};

use super::{Invite, now};

const CONTROL: StreamProtocol = StreamProtocol::new("/lira-clean/live-control/1");
const DATA: StreamProtocol = StreamProtocol::new("/lira-clean/live-data/1");
const MAX_FRAME: usize = 1024 * 1024;
const LEASE: u64 = 15 * 60;
const STREAM_IDLE: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct Branch {
    parent: PeerId,
    forwarding: bool,
    seen: u64,
}

pub struct Tree {
    source: PeerId,
    branches: BTreeMap<PeerId, Branch>,
    unavailable: BTreeMap<PeerId, u64>,
}

impl Tree {
    pub fn new(source: PeerId) -> Self {
        Self {
            source,
            branches: BTreeMap::new(),
            unavailable: BTreeMap::new(),
        }
    }

    pub fn assign(&mut self, peer: PeerId, forwarding: bool) -> Option<Vec<PeerId>> {
        self.assign_avoiding(peer, forwarding, None)
    }

    fn assign_avoiding(
        &mut self,
        peer: PeerId,
        forwarding: bool,
        avoid: Option<PeerId>,
    ) -> Option<Vec<PeerId>> {
        let time = now();
        self.branches.retain(|_, branch| branch.seen + LEASE > time);
        self.unavailable.retain(|_, until| *until > time);
        if let Some(failed) = avoid
            && (failed == self.source || self.branches.contains_key(&failed))
        {
            // A reported failure applies to subsequent assignments too. Otherwise
            // recovering viewers take turns selecting the departed forwarder.
            self.unavailable.insert(failed, time + 10);
        }
        if peer == self.source {
            return None;
        }
        if let Some(branch) = self.branches.get_mut(&peer) {
            branch.forwarding = forwarding;
            branch.seen = time;
            if let Some(path) = self.path(peer) {
                return Some(path);
            }
            self.branches.remove(&peer);
        }
        let mut parents = vec![(0, self.source)];
        parents.extend(
            self.branches
                .iter()
                .filter(|(_, branch)| branch.forwarding)
                .filter_map(|(id, _)| {
                    self.path(*id)
                        .filter(|path| {
                            path.iter()
                                .all(|id| *id == self.source || !self.unavailable.contains_key(id))
                        })
                        .map(|path| (path.len(), *id))
                }),
        );
        parents.sort_unstable();
        for (_, parent) in parents
            .into_iter()
            .filter(|(_, parent)| !self.unavailable.contains_key(parent))
        {
            if self
                .branches
                .values()
                .filter(|branch| branch.parent == parent)
                .count()
                < 3
            {
                self.branches.insert(
                    peer,
                    Branch {
                        parent,
                        forwarding,
                        seen: time,
                    },
                );
                return self.path(peer);
            }
        }
        None
    }

    pub fn remove(&mut self, peer: PeerId) {
        let mut removed = BTreeSet::from([peer]);
        loop {
            let next: Vec<_> = self
                .branches
                .iter()
                .filter(|(_, branch)| removed.contains(&branch.parent))
                .map(|(id, _)| *id)
                .filter(|id| !removed.contains(id))
                .collect();
            if next.is_empty() {
                break;
            }
            removed.extend(next);
        }
        self.branches.retain(|id, _| !removed.contains(id));
    }

    fn path(&self, peer: PeerId) -> Option<Vec<PeerId>> {
        let mut path = vec![peer];
        while *path.last()? != self.source {
            let next = self.branches.get(path.last()?)?.parent;
            if path.contains(&next) || path.len() > 24 {
                return None;
            }
            path.push(next);
        }
        path.reverse();
        Some(path)
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct Hop {
    source: PeerId,
    stream: String,
    parent: PeerId,
    child: PeerId,
    expires: u64,
}
#[derive(Serialize, Deserialize, Clone)]
struct SignedHop {
    body: Vec<u8>,
    signature: Vec<u8>,
}
#[derive(Serialize, Deserialize, Clone)]
struct Ticket {
    public_key: Vec<u8>,
    hops: Vec<SignedHop>,
}
#[derive(Serialize, Deserialize)]
struct Request {
    stream: String,
    proof: Vec<u8>,
    forwarding: bool,
    failed: Option<PeerId>,
}

impl Ticket {
    fn verify(&self, stream: &str, parent: PeerId, child: PeerId) -> Option<(PeerId, Hop)> {
        if self.hops.is_empty() || self.hops.len() > 24 {
            return None;
        }
        let key = libp2p::identity::PublicKey::try_decode_protobuf(&self.public_key).ok()?;
        let source = key.to_peer_id();
        let mut previous = source;
        let mut visited = BTreeSet::from([source]);
        let mut last = None;
        for signed in &self.hops {
            if signed.body.len() > 512 || !key.verify(&signed.body, &signed.signature) {
                return None;
            }
            let hop: Hop = serde_json::from_slice(&signed.body).ok()?;
            if hop.source != source
                || hop.stream != stream
                || hop.parent != previous
                || hop.expires <= now()
                || hop.expires > now() + LEASE + 30
                || !visited.insert(hop.child)
            {
                return None;
            }
            previous = hop.child;
            last = Some(hop);
        }
        let hop = last?;
        (hop.parent == parent && hop.child == child).then_some((source, hop))
    }
}

struct Track {
    packets: broadcast::Sender<Arc<Vec<u8>>>,
    children: Arc<Semaphore>,
    publisher: Option<(Invite, Tree)>,
    upstream: Option<watch::Sender<bool>>,
    upstream_parent: Option<PeerId>,
    expires: u64,
    generation: u64,
}

struct State {
    key: Keypair,
    tracks: BTreeMap<String, Track>,
    public_forwarders: Vec<PeerId>,
    next_upstream: u64,
}

pub struct Hub {
    state: Arc<Mutex<State>>,
    control: Control,
    forwarding: Arc<AtomicBool>,
    listeners: Vec<tokio::task::JoinHandle<()>>,
}

pub fn stream_id(source: PeerId, session: &str, lane: u8) -> String {
    format!("{source}/{session}/{lane}")
}

impl Hub {
    pub fn forwarding_children(&self) -> usize {
        self.state
            .lock()
            .map(|state| {
                state
                    .tracks
                    .values()
                    .map(|track| 3 - track.children.available_permits())
                    .sum()
            })
            .unwrap_or_default()
    }
    pub fn new(
        runtime: &tokio::runtime::Handle,
        key: Keypair,
        mut control: Control,
        forwarding: bool,
    ) -> io::Result<Self> {
        let local = key.public().to_peer_id();
        let state = Arc::new(Mutex::new(State {
            key,
            tracks: BTreeMap::new(),
            public_forwarders: Vec::new(),
            next_upstream: 0,
        }));
        let forwarding = Arc::new(AtomicBool::new(forwarding));
        let mut requests = control.accept(CONTROL).map_err(io::Error::other)?;
        let mut streams = control.accept(DATA).map_err(io::Error::other)?;
        let control_state = state.clone();
        let listener = runtime.spawn(async move {
            let permits = Arc::new(Semaphore::new(32));
            while let Some((peer, mut socket)) = requests.next().await {
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    continue;
                };
                let state = control_state.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = tokio::time::timeout(Duration::from_secs(5), async {
                        let request: Request = read_json(&mut socket).await?;
                        let ticket = assign(&state, peer, request);
                        write_json(&mut socket, &ticket).await?;
                        socket.close().await
                    })
                    .await;
                });
            }
        });
        let data_state = state.clone();
        let data_forwarding = forwarding.clone();
        let data_control = control.clone();
        let data_listener = runtime.spawn(async move {
            let permits = Arc::new(Semaphore::new(32));
            while let Some((peer, mut socket)) = streams.next().await {
                let Ok(permit) = permits.clone().try_acquire_owned() else { continue; };
                let state = data_state.clone();
                let forwarding = data_forwarding.clone();
                let control = data_control.clone();
                tokio::spawn(async move {
                    let accepted = tokio::time::timeout(Duration::from_secs(5), async {
                        let ticket: Ticket = read_json(&mut socket).await?;
                        let signed = ticket.hops.last().ok_or_else(invalid)?;
                        let hop: Hop = serde_json::from_slice(&signed.body).map_err(|_| invalid())?;
                        let (source, hop) = ticket.verify(&hop.stream, local, peer).ok_or_else(invalid)?;
                        let (packets, child, upstream) = {
                            let mut inner = state.lock().map_err(|_| invalid())?;
                            inner.tracks.retain(|_, track| {
                                let keep = track.publisher.is_some() || track.expires > now();
                                if !keep && let Some(stop) = &track.upstream { stop.send_replace(true); }
                                keep
                            });
                            if inner.tracks.len() >= 128 && !inner.tracks.contains_key(&hop.stream) { return Err(invalid()); }
                            let generation = inner.next_upstream;
                            inner.next_upstream = inner.next_upstream.wrapping_add(1);
                            let track = inner.tracks.entry(hop.stream.clone()).or_insert_with(new_track);
                            track.expires = hop.expires;
                            if track.publisher.is_none() && !forwarding.load(Relaxed) { return Err(invalid()); }
                            let child = track.children.clone().try_acquire_owned().map_err(|_| invalid())?;
                            let upstream = if source != local && track.upstream.is_none() {
                                let (stop, receive) = watch::channel(false);
                                track.upstream = Some(stop);
                                track.generation = generation;
                                let mut parent_ticket = ticket.clone();
                                parent_ticket.hops.pop();
                                let parent: Hop = serde_json::from_slice(&parent_ticket.hops.last().ok_or_else(invalid)?.body).map_err(|_| invalid())?;
                                track.upstream_parent = Some(parent.parent);
                                Some((parent_ticket, track.packets.clone(), receive, generation))
                            } else { None };
                            (track.packets.subscribe(), child, upstream)
                        };
                        if let Some((parent_ticket, packets, cancel, generation)) = upstream {
                            spawn_upstream(state.clone(), control, hop.stream.clone(), parent_ticket, packets, cancel, generation);
                        }
                        socket.write_all(&[1]).await?;
                        socket.flush().await?;
                        Ok::<_, io::Error>((hop, packets, child))
                    }).await;
                    drop(permit);
                    if let Ok(Ok((hop, mut packets, _child))) = accepted {
                        let life = Duration::from_secs(hop.expires.saturating_sub(now()));
                        let video = hop.stream.ends_with("/3");
                        let (mut reader, mut writer) = socket.split();
                        let sending = async {
                            while let Some(packet) = relay_packet(&mut packets, video).await {
                                tokio::time::timeout(STREAM_IDLE, write_bytes(&mut writer, &packet)).await.map_err(|_| invalid())??;
                            }
                            Ok::<_, io::Error>(())
                        };
                        let mut closed = [0];
                        tokio::select! { _ = tokio::time::timeout(life, sending) => {}, _ = reader.read(&mut closed) => {} }
                    }
                });
            }
        });
        Ok(Self {
            state,
            control,
            forwarding,
            listeners: vec![listener, data_listener],
        })
    }

    pub fn set_forwarding(&self, enabled: bool) {
        self.forwarding.store(enabled, Relaxed);
        if !enabled && let Ok(mut state) = self.state.lock() {
            state.tracks.retain(|_, track| {
                if track.publisher.is_some() {
                    return true;
                }
                if let Some(stop) = &track.upstream {
                    stop.send_replace(true);
                }
                false
            });
        }
    }

    pub fn set_public_forwarders(&self, peers: Vec<PeerId>) {
        if let Ok(mut state) = self.state.lock() {
            state.public_forwarders = peers;
        }
    }

    pub fn begin(&self, session: &str, invite: Invite) {
        if let Ok(mut state) = self.state.lock() {
            let peer = state.key.public().to_peer_id();
            let public_forwarders = state.public_forwarders.clone();
            for lane in 1..=3 {
                state
                    .tracks
                    .entry(stream_id(peer, session, lane))
                    .or_insert_with(|| {
                        let mut track = new_track();
                        let mut tree = Tree::new(peer);
                        for forwarder in &public_forwarders {
                            let _ = tree.assign(*forwarder, true);
                        }
                        track.publisher = Some((invite.clone(), tree));
                        track
                    });
            }
        }
    }

    pub fn clear(&self) {
        if let Ok(mut state) = self.state.lock() {
            for track in state.tracks.values_mut() {
                if let Some(stop) = track.upstream.take() {
                    stop.send_replace(true);
                }
            }
            state.tracks.clear();
        }
    }

    pub fn publish(&self, session: &str, lane: u8, sequence: u64, bytes: &[u8]) -> io::Result<()> {
        let state = self.state.lock().map_err(|_| invalid())?;
        let peer = state.key.public().to_peer_id();
        let stream = stream_id(peer, session, lane);
        let track = state.tracks.get(&stream).ok_or_else(invalid)?;
        let (invite, _) = track.publisher.as_ref().ok_or_else(invalid)?;
        let mut clear = sequence.to_be_bytes().to_vec();
        clear.extend(stream.as_bytes());
        clear.push(0);
        clear.extend(bytes);
        let encrypted = invite.seal(&peer, &clear)?;
        let mut signed = stream.as_bytes().to_vec();
        signed.extend(&encrypted);
        let signature = state.key.sign(&signed).map_err(|_| invalid())?;
        let mut packet = signature;
        packet.extend(encrypted);
        if packet.len() > MAX_FRAME {
            return Err(invalid());
        }
        let _ = track.packets.send(Arc::new(packet));
        Ok(())
    }

    pub fn subscribe(
        &self,
        runtime: &tokio::runtime::Handle,
        source: PeerId,
        session: String,
        lane: u8,
        invite: Invite,
        callback: Arc<dyn Fn(Vec<u8>) + Send + Sync>,
    ) -> watch::Sender<bool> {
        let (stop, mut cancel) = watch::channel(false);
        let mut control = self.control.clone();
        let local = self
            .state
            .lock()
            .map(|state| state.key.public().to_peer_id())
            .unwrap_or(source);
        let forwarding = self.forwarding.clone();
        let state = self.state.clone();
        runtime.spawn(async move {
            let stream = stream_id(source, &session, lane);
            let mut failed = None;
            let mut sequence = None;
            loop {
                if *cancel.borrow_and_update() { break; }
                let run = async {
                    let mut socket = tokio::time::timeout(STREAM_IDLE, control.open_stream(source, CONTROL)).await.map_err(|_| invalid())?.map_err(io::Error::other)?;
                    let mut context = stream.as_bytes().to_vec();
                    context.extend(local.to_bytes());
                    write_json(&mut socket, &Request { stream: stream.clone(), proof: invite.file_proof(b"lira/live/v1", &context).to_vec(), forwarding: forwarding.load(Relaxed), failed }).await?;
                    let ticket: Option<Ticket> = tokio::time::timeout(Duration::from_secs(5), read_json(&mut socket)).await.map_err(|_| invalid())??;
                    let ticket = match ticket {
                        Some(ticket) => ticket,
                        None => { failed = None; return Err::<(), io::Error>(invalid()); }
                    };
                    let signed = ticket.hops.last().ok_or_else(invalid)?;
                    let hop: Hop = serde_json::from_slice(&signed.body).map_err(|_| invalid())?;
                    if ticket.verify(&stream, hop.parent, local).map(|(peer, _)| peer) != Some(source) { return Err(invalid()); }
                    failed = Some(hop.parent);
                    let public_key = libp2p::identity::PublicKey::try_decode_protobuf(&ticket.public_key).map_err(io::Error::other)?;
                    // Viewing and forwarding share one upstream. Opening a second
                    // socket for the same branch would consume its parent's fan-out.
                    let (mut packets, upstream) = {
                        let mut inner = state.lock().map_err(|_| invalid())?;
                        let generation = inner.next_upstream;
                        inner.next_upstream = inner.next_upstream.wrapping_add(1);
                        let track = inner.tracks.entry(stream.clone()).or_insert_with(new_track);
                        track.expires = hop.expires;
                        // A child can reconnect with an older signed ticket while
                        // this viewer is recovering. Replace that shared upstream
                        // when the source assigns us a different parent, rather
                        // than retrying the old route and blaming the new parent.
                        if track.upstream_parent != Some(hop.parent)
                            && let Some(stop) = track.upstream.take()
                        { stop.send_replace(true); }
                        let upstream = if track.upstream.is_none() {
                            let (stop, cancel) = watch::channel(false);
                            track.upstream = Some(stop);
                            track.upstream_parent = Some(hop.parent);
                            track.generation = generation;
                            Some((track.packets.clone(), cancel, generation))
                        } else { None };
                        (track.packets.subscribe(), upstream)
                    };
                    if let Some((packets, cancel, generation)) = upstream {
                        spawn_upstream(state.clone(), control.clone(), stream.clone(), ticket, packets, cancel, generation);
                    }
                    let life = tokio::time::sleep(Duration::from_secs(hop.expires.saturating_sub(now())));
                    tokio::pin!(life);
                    loop {
                        let packet = tokio::select! {
                            packet = packets.recv() => match packet {
                                Ok(packet) if packet.is_empty() => return Err(invalid()),
                                Ok(packet) => packet,
                                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(_) => return Err(invalid()),
                            },
                            _ = &mut life => return Err(invalid())
                        };
                        let clear = validate_frame(&packet, &stream, source, &public_key, &invite, &mut sequence)?;
                        callback(clear);
                    }
                };
                tokio::select! { _ = run => {}, _ = cancel.changed() => break }
                // Consumers must also see transport loss, not just a source
                // refusing a route. A received frame clears this waiting state.
                callback(Vec::new());
                tokio::select! { _ = tokio::time::sleep(Duration::from_millis(500)) => {}, _ = cancel.changed() => break }
            }
        });
        stop
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.clear();
        for task in &self.listeners {
            task.abort();
        }
    }
}

async fn relay_packet(
    packets: &mut broadcast::Receiver<Arc<Vec<u8>>>,
    video: bool,
) -> Option<Arc<Vec<u8>>> {
    loop {
        match packets.recv().await {
            Ok(packet) if !packet.is_empty() => return Some(packet),
            // Shed only this child's video socket once it cannot keep up with
            // the bounded queue. Its subscriber can then request a new route.
            Err(broadcast::error::RecvError::Lagged(_)) if !video => continue,
            _ => return None,
        }
    }
}

fn spawn_upstream(
    state: Arc<Mutex<State>>,
    control: Control,
    stream: String,
    ticket: Ticket,
    packets: broadcast::Sender<Arc<Vec<u8>>>,
    cancel: watch::Receiver<bool>,
    generation: u64,
) {
    tokio::spawn(async move {
        let _ = receive_chain(control, ticket, packets.clone(), cancel).await;
        if let Ok(mut state) = state.lock()
            && let Some(track) = state.tracks.get_mut(&stream)
            && track.generation == generation
        {
            track.upstream = None;
            track.upstream_parent = None;
            let _ = packets.send(Arc::new(Vec::new()));
        }
    });
}

fn new_track() -> Track {
    Track {
        packets: broadcast::channel(32).0,
        children: Arc::new(Semaphore::new(3)),
        publisher: None,
        upstream: None,
        upstream_parent: None,
        expires: now() + LEASE,
        generation: 0,
    }
}

fn assign(state: &Mutex<State>, peer: PeerId, request: Request) -> Option<Ticket> {
    let mut state = state.lock().ok()?;
    let forwarders = state.public_forwarders.clone();
    let mut context = request.stream.as_bytes().to_vec();
    context.extend(peer.to_bytes());
    let (invite, tree) = state.tracks.get_mut(&request.stream)?.publisher.as_mut()?;
    if !invite.verify_file_proof(b"lira/live/v1", &context, &request.proof) {
        return None;
    }
    for forwarder in forwarders {
        let _ = tree.assign(forwarder, true);
    }
    let failed = request.failed.filter(|failed| *failed != peer);
    if failed.is_some() {
        // Reparent this receiver while keeping its downstream viewers attached.
        // Dropping the whole subtree leaves live sockets consuming slots on a
        // topology the source no longer knows about.
        tree.branches.remove(&peer);
    }
    let path = tree.assign_avoiding(peer, request.forwarding, failed)?;
    let public_key = state.key.public().encode_protobuf();
    let expires = now() + LEASE;
    let source = path[0];
    let mut hops = Vec::new();
    for pair in path.windows(2) {
        let body = serde_json::to_vec(&Hop {
            source,
            stream: request.stream.clone(),
            parent: pair[0],
            child: pair[1],
            expires,
        })
        .ok()?;
        let signature = state.key.sign(&body).ok()?;
        hops.push(SignedHop { body, signature });
    }
    Some(Ticket { public_key, hops })
}

async fn receive_chain(
    mut control: Control,
    ticket: Ticket,
    packets: broadcast::Sender<Arc<Vec<u8>>>,
    mut cancel: watch::Receiver<bool>,
) -> io::Result<()> {
    let hop: Hop = serde_json::from_slice(&ticket.hops.last().ok_or_else(invalid)?.body)
        .map_err(|_| invalid())?;
    let key = libp2p::identity::PublicKey::try_decode_protobuf(&ticket.public_key)
        .map_err(io::Error::other)?;
    let mut socket = tokio::time::timeout(STREAM_IDLE, control.open_stream(hop.parent, DATA))
        .await
        .map_err(|_| invalid())?
        .map_err(io::Error::other)?;
    tokio::time::timeout(STREAM_IDLE, write_json(&mut socket, &ticket))
        .await
        .map_err(|_| invalid())??;
    let mut ack = [0];
    tokio::time::timeout(STREAM_IDLE, socket.read_exact(&mut ack))
        .await
        .map_err(|_| invalid())??;
    if ack != [1] {
        return Err(invalid());
    }
    let deadline = tokio::time::sleep(Duration::from_secs(hop.expires.saturating_sub(now())));
    tokio::pin!(deadline);
    loop {
        let packet = tokio::select! {
            packet = tokio::time::timeout(STREAM_IDLE, read_bytes(&mut socket)) => packet.map_err(|_| invalid())??,
            _ = cancel.changed() => return Ok(()),
            _ = &mut deadline => return Ok(()),
        };
        if packets.receiver_count() == 0 {
            return Ok(());
        }
        let (signature, ciphertext) = packet.split_at_checked(64).ok_or_else(invalid)?;
        let mut signed = hop.stream.as_bytes().to_vec();
        signed.extend(ciphertext);
        if !key.verify(&signed, signature) {
            return Err(invalid());
        }
        let _ = packets.send(Arc::new(packet));
    }
}

fn validate_frame(
    packet: &[u8],
    stream: &str,
    source: PeerId,
    key: &libp2p::identity::PublicKey,
    invite: &Invite,
    last: &mut Option<u64>,
) -> io::Result<Vec<u8>> {
    let (signature, ciphertext) = packet.split_at_checked(64).ok_or_else(invalid)?;
    let mut signed = stream.as_bytes().to_vec();
    signed.extend(ciphertext);
    if !key.verify(&signed, signature) {
        return Err(invalid());
    }
    let clear = invite.open(&source, ciphertext).ok_or_else(invalid)?;
    let sequence = u64::from_be_bytes(
        clear
            .get(..8)
            .ok_or_else(invalid)?
            .try_into()
            .map_err(io::Error::other)?,
    );
    if last.is_some_and(|last| sequence <= last) {
        return Err(invalid());
    }
    let rest = clear
        .get(8..)
        .and_then(|rest| rest.strip_prefix(stream.as_bytes()))
        .and_then(|rest| rest.strip_prefix(&[0]))
        .ok_or_else(invalid)?;
    *last = Some(sequence);
    Ok(rest.to_vec())
}

async fn write_json(
    socket: &mut (impl AsyncWrite + Unpin),
    value: &impl Serialize,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    if bytes.len() > 64 * 1024 {
        return Err(invalid());
    }
    write_bytes(socket, &bytes).await
}
async fn read_json<T: for<'de> Deserialize<'de>>(
    socket: &mut (impl AsyncRead + Unpin),
) -> io::Result<T> {
    let bytes = read_bytes(socket).await?;
    if bytes.len() > 64 * 1024 {
        return Err(invalid());
    }
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}
async fn write_bytes(socket: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> io::Result<()> {
    socket
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .await?;
    socket.write_all(bytes).await?;
    socket.flush().await
}
async fn read_bytes(socket: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    let mut length = [0; 4];
    socket.read_exact(&mut length).await?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_FRAME {
        return Err(invalid());
    }
    let mut bytes = vec![0; length];
    socket.read_exact(&mut bytes).await?;
    Ok(bytes)
}
fn invalid() -> io::Error {
    io::Error::other("A rota da live está indisponível.")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[tokio::test]
    async fn transport_failure_notifies_the_viewer_and_cancellation_stops_retries() {
        let behaviour = libp2p_stream::Behaviour::new();
        let hub = Hub::new(
            &tokio::runtime::Handle::current(),
            Keypair::generate_ed25519(),
            behaviour.new_control(),
            false,
        )
        .unwrap();
        // Without a stream provider the dial cannot complete. Once the normal
        // transport deadline expires, the viewer must be told to reconnect.
        drop(behaviour);
        let (notice, mut received) = tokio::sync::mpsc::unbounded_channel();
        let stop = hub.subscribe(
            &tokio::runtime::Handle::current(),
            PeerId::random(),
            "a".repeat(32),
            3,
            Invite::create("Reconexão da tela").unwrap(),
            Arc::new(move |bytes| {
                let _ = notice.send(bytes);
            }),
        );
        let packet = tokio::time::timeout(STREAM_IDLE + Duration::from_secs(2), received.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(packet.is_empty());
        stop.send_replace(true);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), received.recv())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn slow_video_child_is_shed_without_closing_the_remaining_child() {
        let (packets, mut slow) = broadcast::channel(2);
        let mut remaining = packets.subscribe();
        for frame in 1..=3 {
            let bytes = Arc::new(vec![frame]);
            packets.send(bytes.clone()).unwrap();
            let received = relay_packet(&mut remaining, true).await.unwrap();
            assert!(Arc::ptr_eq(&received, &bytes));
        }
        assert!(relay_packet(&mut slow, true).await.is_none());
        packets.send(Arc::new(vec![4])).unwrap();
        assert_eq!(
            relay_packet(&mut remaining, true).await.unwrap().as_slice(),
            &[4]
        );
    }

    #[test]
    fn a_reported_failed_forwarder_is_not_reassigned_to_other_viewers() {
        let source = PeerId::random();
        let mut tree = Tree::new(source);
        let forwarders: Vec<_> = (0..3).map(|_| PeerId::random()).collect();
        for &peer in &forwarders {
            assert_eq!(tree.assign(peer, true), Some(vec![source, peer]));
        }
        let viewer = PeerId::random();
        let path = tree.assign(viewer, true).unwrap();
        let failed = path[1];
        tree.branches.remove(&viewer);
        let recovered = tree.assign_avoiding(viewer, true, Some(failed)).unwrap();
        assert!(!recovered.contains(&failed));
        // A different receiver has not yet reported the failure itself.
        for _ in 0..12 {
            let path = tree.assign(PeerId::random(), true).unwrap();
            assert!(!path.contains(&failed));
        }
    }

    #[test]
    fn recovering_viewer_uses_a_free_direct_slot_without_moving_its_sibling() {
        let source = PeerId::random();
        let mut tree = Tree::new(source);
        let parent = PeerId::random();
        let spare = PeerId::random();
        tree.assign(parent, true).unwrap();
        tree.assign(spare, false).unwrap();
        tree.assign(PeerId::random(), false).unwrap();
        let viewer = PeerId::random();
        let sibling = PeerId::random();
        assert_eq!(
            tree.assign(viewer, false),
            Some(vec![source, parent, viewer])
        );
        let sibling_path = tree.assign(sibling, false).unwrap();

        tree.remove(spare);
        // Same single-edge removal used when the viewer reports a failed hop.
        tree.branches.remove(&viewer);
        assert_eq!(
            tree.assign_avoiding(viewer, false, Some(parent)),
            Some(vec![source, viewer])
        );
        assert_eq!(tree.assign(sibling, false), Some(sibling_path));
    }
}
