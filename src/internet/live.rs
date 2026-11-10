use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use futures::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, StreamExt as _};
use libp2p::{PeerId, StreamProtocol, identity::Keypair};
use libp2p_stream::Control;
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, broadcast, watch};
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;

use super::{Invite, live_datagram::Connection, now};

const CONTROL: StreamProtocol = StreamProtocol::new("/lira-clean/live-control/1");
const DATA: StreamProtocol = StreamProtocol::new("/lira-clean/live-data/1");
const DATAGRAM: StreamProtocol = StreamProtocol::new("/lira-clean/live-datagram/1");
pub(super) const MAX_FRAME: usize = 1024 * 1024;
const FANOUT: usize = 3;
const VIDEO_LANE: u8 = 3;
const LEASE: u64 = 15 * 60;
const STREAM_IDLE: Duration = Duration::from_secs(5);
const KEYFRAME_PROOF: &[u8] = b"lira/live/keyframe/v1";

#[derive(Clone)]
struct Branch {
    parent: PeerId,
    forwarding: bool,
    seen: u64,
}

pub struct Tree {
    source: PeerId,
    revision: u64,
    branches: BTreeMap<PeerId, Branch>,
    unavailable: BTreeMap<PeerId, u64>,
}

impl Tree {
    pub fn new(source: PeerId) -> Self {
        Self {
            source,
            revision: 0,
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
                < FANOUT
            {
                self.branches.insert(
                    peer,
                    Branch {
                        parent,
                        forwarding,
                        seen: time,
                    },
                );
                self.revision += 1;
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
    #[serde(default)]
    revision: u64,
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
struct DataOffer {
    #[serde(flatten)]
    ticket: Ticket,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    offer: Option<RTCSessionDescription>,
}
#[derive(Serialize, Deserialize)]
struct Request {
    stream: String,
    proof: Vec<u8>,
    forwarding: bool,
    failed: Option<PeerId>,
    #[serde(default)]
    keyframe: bool,
}

impl Ticket {
    fn verify(&self, stream: &str, parent: PeerId, child: PeerId) -> Option<(PeerId, Hop)> {
        if self.hops.is_empty() || self.hops.len() > 24 {
            return None;
        }
        let key = libp2p::identity::PublicKey::try_decode_protobuf(&self.public_key).ok()?;
        let source = key.to_peer_id();
        let (live, _) = stream_parts(stream)?;
        if live.split_once('/')?.0.parse::<PeerId>().ok()? != source {
            return None;
        }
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
                || last
                    .as_ref()
                    .is_some_and(|last: &Hop| last.revision != hop.revision)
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
    upstream: Option<watch::Sender<bool>>,
    upstream_parent: Option<PeerId>,
    generation: u64,
    datagram: Arc<AtomicBool>,
}

type Children = Arc<Mutex<BTreeMap<PeerId, u8>>>;

struct Child {
    active: Children,
    peer: PeerId,
    lane: u8,
}

impl Drop for Child {
    fn drop(&mut self) {
        if let Ok(mut children) = self.active.lock()
            && let Some(tracks) = children.get_mut(&self.peer)
        {
            *tracks &= !self.lane;
            if *tracks == 0 {
                children.remove(&self.peer);
            }
        }
    }
}

struct Live {
    tracks: BTreeMap<u8, Track>,
    children: Children,
    publisher: Option<(Invite, Tree)>,
    route: Option<(u64, PeerId)>,
    expires: u64,
    keyframes: Arc<AtomicU64>,
    last_keyframe: Option<Instant>,
}

impl Live {
    fn new(expires: u64) -> Self {
        Self {
            tracks: BTreeMap::new(),
            children: Children::default(),
            publisher: None,
            route: None,
            expires,
            keyframes: Arc::default(),
            last_keyframe: None,
        }
    }

    fn admit(&self, peer: PeerId, lane: u8) -> io::Result<Child> {
        let lane = 1 << lane;
        let mut children = self.children.lock().map_err(|_| invalid())?;
        if children.len() >= FANOUT && !children.contains_key(&peer) {
            return Err(invalid());
        }
        let tracks = children.entry(peer).or_default();
        if *tracks & lane != 0 {
            return Err(invalid());
        }
        *tracks |= lane;
        Ok(Child {
            active: self.children.clone(),
            peer,
            lane,
        })
    }

    fn accept_parent(&mut self, hop: &Hop) -> io::Result<()> {
        // Older sources sign a separate route for each track.
        if hop.revision == 0 {
            return Ok(());
        }
        if let Some((revision, parent)) = self.route
            && hop.revision <= revision
        {
            return if parent == hop.parent {
                Ok(())
            } else {
                Err(invalid())
            };
        }
        self.route = Some((hop.revision, hop.parent));
        for track in self.tracks.values_mut() {
            if track.upstream_parent != Some(hop.parent)
                && let Some(stop) = track.upstream.take()
            {
                stop.send_replace(true);
            }
        }
        Ok(())
    }

    fn stop_tracks(&mut self) {
        for track in self.tracks.values_mut() {
            if let Some(stop) = track.upstream.take() {
                stop.send_replace(true);
            }
            let _ = track.packets.send(Arc::new(Vec::new()));
        }
        self.tracks.clear();
        self.route = None;
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.stop_tracks();
    }
}

struct State {
    key: Keypair,
    lives: BTreeMap<String, Live>,
    public_forwarders: Vec<PeerId>,
    next_upstream: u64,
}

pub struct Hub {
    state: Arc<Mutex<State>>,
    control: Control,
    forwarding: Arc<AtomicBool>,
    datagrams: watch::Sender<bool>,
    listeners: Vec<tokio::task::JoinHandle<()>>,
}

pub(crate) struct LivePacket {
    pub sequence: u64,
    pub bytes: Vec<u8>,
    pub datagram: bool,
}

pub fn stream_id(source: PeerId, session: &str, lane: u8) -> String {
    format!("{source}/{session}/{lane}")
}

fn stream_parts(stream: &str) -> Option<(&str, u8)> {
    let (live, lane) = stream.rsplit_once('/')?;
    let lane = match lane {
        "1" => 1,
        "2" => 2,
        "3" => VIDEO_LANE,
        "4" => 4,
        _ => return None,
    };
    Some((live, lane))
}

impl State {
    fn live(&mut self, id: &str, expires: u64) -> io::Result<&mut Live> {
        let time = now();
        self.lives.retain(|_, live| {
            live.publisher.is_some() || live.expires > time || Arc::strong_count(&live.children) > 1
        });
        if self.lives.len() >= 128 && !self.lives.contains_key(id) {
            return Err(invalid());
        }
        let live = self
            .lives
            .entry(id.to_owned())
            .or_insert_with(|| Live::new(expires));
        live.expires = live.expires.max(expires);
        Ok(live)
    }
}

impl Hub {
    pub fn forwarding_children(&self) -> usize {
        self.state
            .lock()
            .map(|state| {
                state
                    .lives
                    .values()
                    .map(|live| {
                        live.children
                            .lock()
                            .map(|children| children.len())
                            .unwrap_or_default()
                    })
                    .sum()
            })
            .unwrap_or_default()
    }

    /// Disabling UDP closes only DataChannel links. Receivers retry by stream.
    pub fn set_datagrams(&self, enabled: bool) {
        self.datagrams.send_replace(enabled);
    }

    pub fn datagram_tracks(&self) -> usize {
        self.state
            .lock()
            .map(|state| {
                state
                    .lives
                    .values()
                    .flat_map(|live| live.tracks.values())
                    .filter(|track| track.datagram.load(Relaxed))
                    .count()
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
            lives: BTreeMap::new(),
            public_forwarders: Vec::new(),
            next_upstream: 0,
        }));
        let forwarding = Arc::new(AtomicBool::new(forwarding));
        let datagrams_enabled = watch::channel(true).0;
        let mut requests = control.accept(CONTROL).map_err(io::Error::other)?;
        let streams = control.accept(DATA).map_err(io::Error::other)?;
        let datagrams = control.accept(DATAGRAM).map_err(io::Error::other)?;
        let mut streams = futures::stream::select(
            streams.map(|(peer, socket)| (peer, socket, false)),
            datagrams.map(|(peer, socket)| (peer, socket, true)),
        );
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
        let data_datagrams = datagrams_enabled.clone();
        let data_listener = runtime.spawn(async move {
            let permits = Arc::new(Semaphore::new(32));
            while let Some((peer, mut socket, datagram)) = streams.next().await {
                let Ok(permit) = permits.clone().try_acquire_owned() else { continue; };
                let state = data_state.clone();
                let forwarding = data_forwarding.clone();
                let control = data_control.clone();
                let mut enabled = data_datagrams.subscribe();
                tokio::spawn(async move {
                    let accepted = tokio::time::timeout(Duration::from_secs(12), async {
                        if datagram && !*enabled.borrow() { return Err(invalid()); }
                        let DataOffer { ticket, offer } = read_json(&mut socket).await?;
                        let signed = ticket.hops.last().ok_or_else(invalid)?;
                        let hop: Hop = serde_json::from_slice(&signed.body).map_err(|_| invalid())?;
                        let (source, hop) = ticket.verify(&hop.stream, local, peer).ok_or_else(invalid)?;
                        let (id, lane) = stream_parts(&hop.stream).ok_or_else(invalid)?;
                        let parent = if source != local {
                            let mut upstream = ticket;
                            upstream.hops.pop();
                            let parent: Hop = serde_json::from_slice(&upstream.hops.last().ok_or_else(invalid)?.body).map_err(|_| invalid())?;
                            Some((upstream, parent))
                        } else { None };
                        let (packets, child, upstream) = {
                            let mut inner = state.lock().map_err(|_| invalid())?;
                            let generation = inner.next_upstream;
                            inner.next_upstream = inner.next_upstream.wrapping_add(1);
                            let live = inner.live(id, hop.expires)?;
                            if (source == local && live.publisher.is_none())
                                || (source != local && !forwarding.load(Relaxed))
                            { return Err(invalid()); }
                            let child = live.admit(peer, lane)?;
                            if let Some((_, parent)) = &parent {
                                live.accept_parent(parent)?;
                            }
                            let track = live.tracks.entry(lane).or_insert_with(new_track);
                            let upstream = if let Some((parent_ticket, parent)) = parent
                                && track.upstream.is_none()
                            {
                                let (stop, receive) = watch::channel(false);
                                track.upstream = Some(stop);
                                track.generation = generation;
                                track.upstream_parent = Some(parent.parent);
                                Some((parent_ticket, track.packets.clone(), receive, generation))
                            } else { None };
                            (track.packets.subscribe(), child, upstream)
                        };
                        if let Some((parent_ticket, packets, cancel, generation)) = upstream {
                            spawn_upstream(state.clone(), control, hop.stream.clone(), parent_ticket, packets, cancel, generation);
                        }
                        let connection = if datagram {
                            let mut connection = Connection::new().await?;
                            let answer = connection.answer(offer.ok_or_else(invalid)?).await?;
                            write_json(&mut socket, &answer).await?;
                            let mut closed = [0];
                            tokio::select! {
                                result = connection.wait_open() => result?,
                                _ = socket.read(&mut closed) => return Err(invalid()),
                            };
                            Some(connection)
                        } else {
                            socket.write_all(&[1]).await?;
                            socket.flush().await?;
                            None
                        };
                        Ok::<_, io::Error>((hop, lane, packets, child, connection))
                    }).await;
                    drop(permit);
                    if let Ok(Ok((hop, lane, mut packets, _child, connection))) = accepted {
                        let life = Duration::from_secs(hop.expires.saturating_sub(now()));
                        let video = lane >= VIDEO_LANE;
                        let (mut reader, mut writer) = socket.split();
                        let sending = async {
                            let mut sequence = 0;
                            let mut pending = match drain_handshake_backlog(&mut packets) {
                                HandshakeBacklog::Stopped => return Ok::<_, io::Error>(()),
                                HandshakeBacklog::Empty => None,
                                HandshakeBacklog::Latest(packet) => Some(packet),
                            };
                            loop {
                                let packet = match pending.take() {
                                    Some(packet) => packet,
                                    None => match relay_packet(&mut packets, video).await {
                                        Some(packet) => packet,
                                        None => break,
                                    },
                                };
                                if let Some(connection) = &connection {
                                    tokio::time::timeout(STREAM_IDLE, connection.send(sequence, &packet)).await.map_err(|_| invalid())??;
                                    sequence += 1;
                                } else {
                                    tokio::time::timeout(STREAM_IDLE, write_bytes(&mut writer, &packet)).await.map_err(|_| invalid())??;
                                }
                            }
                            Ok::<_, io::Error>(())
                        };
                        let mut closed = [0];
                        let disconnected = async {
                            if let Some(connection) = &connection {
                                let mut close = connection.closed();
                                while !*close.borrow_and_update() && *enabled.borrow_and_update() {
                                    tokio::select! {
                                        _ = close.changed() => {},
                                        _ = enabled.changed() => {},
                                    }
                                }
                            } else {
                                futures::future::pending::<()>().await;
                            }
                        };
                        tokio::select! { _ = tokio::time::timeout(life, sending) => {}, _ = reader.read(&mut closed) => {}, _ = disconnected => {} }
                    }
                });
            }
        });
        Ok(Self {
            state,
            control,
            forwarding,
            datagrams: datagrams_enabled,
            listeners: vec![listener, data_listener],
        })
    }

    pub fn forwarding(&self) -> bool {
        self.forwarding.load(Relaxed)
    }

    pub fn set_forwarding(&self, enabled: bool) {
        self.forwarding.store(enabled, Relaxed);
        if !enabled && let Ok(mut state) = self.state.lock() {
            state.lives.retain(|_, live| {
                if live.publisher.is_some() {
                    return true;
                }
                live.stop_tracks();
                Arc::strong_count(&live.children) > 1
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
            let id = format!("{peer}/{session}");
            let live = state
                .lives
                .entry(id)
                .or_insert_with(|| Live::new(now() + LEASE));
            live.publisher
                .get_or_insert_with(|| (invite, Tree::new(peer)));
        }
    }

    pub(crate) fn keyframe_requests(&self, session: &str) -> Option<Arc<AtomicU64>> {
        let state = self.state.lock().ok()?;
        let id = format!("{}/{session}", state.key.public().to_peer_id());
        Some(state.lives.get(&id)?.keyframes.clone())
    }

    pub(crate) fn request_keyframe(
        &self,
        runtime: &tokio::runtime::Handle,
        source: PeerId,
        session: &str,
        invite: &Invite,
    ) {
        let mut control = self.control.clone();
        let Some(local) = self
            .state
            .lock()
            .ok()
            .map(|state| state.key.public().to_peer_id())
        else {
            return;
        };
        let stream = stream_id(source, session, VIDEO_LANE);
        let mut context = stream.as_bytes().to_vec();
        context.extend(local.to_bytes());
        let request = Request {
            stream,
            proof: invite.file_proof(KEYFRAME_PROOF, &context).to_vec(),
            forwarding: false,
            failed: None,
            keyframe: true,
        };
        runtime.spawn(async move {
            let _ = tokio::time::timeout(STREAM_IDLE, async {
                let mut socket = control
                    .open_stream(source, CONTROL)
                    .await
                    .map_err(io::Error::other)?;
                write_json(&mut socket, &request).await?;
                let _: Option<Ticket> = read_json(&mut socket).await?;
                Ok::<_, io::Error>(())
            })
            .await;
        });
    }

    pub fn clear(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.lives.retain(|_, live| {
                live.publisher = None;
                live.stop_tracks();
                // Pending socket tasks still own their admission until they exit.
                Arc::strong_count(&live.children) > 1
            });
        }
    }

    pub fn publish(&self, session: &str, lane: u8, sequence: u64, bytes: &[u8]) -> io::Result<()> {
        let state = self.state.lock().map_err(|_| invalid())?;
        let peer = state.key.public().to_peer_id();
        let stream = stream_id(peer, session, lane);
        let (id, lane) = stream_parts(&stream).ok_or_else(invalid)?;
        let live = state.lives.get(id).ok_or_else(invalid)?;
        let (invite, _) = live.publisher.as_ref().ok_or_else(invalid)?;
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
        if let Some(track) = live.tracks.get(&lane) {
            let _ = track.packets.send(Arc::new(packet));
        }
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
        self.subscribe_packets(
            runtime,
            source,
            session,
            lane,
            invite,
            Arc::new(move |packet| {
                callback(packet.map_or_else(Vec::new, |packet| packet.bytes));
            }),
        )
    }

    pub(crate) fn subscribe_packets(
        &self,
        runtime: &tokio::runtime::Handle,
        source: PeerId,
        session: String,
        lane: u8,
        invite: Invite,
        callback: Arc<dyn Fn(Option<LivePacket>) + Send + Sync>,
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
            let Some((id, _)) = stream_parts(&stream) else { return; };
            let mut failed = None;
            let mut sequence = None;
            loop {
                if *cancel.borrow_and_update() { break; }
                let run = async {
                    let mut socket = tokio::time::timeout(STREAM_IDLE, control.open_stream(source, CONTROL)).await.map_err(|_| invalid())?.map_err(io::Error::other)?;
                    let mut context = stream.as_bytes().to_vec();
                    context.extend(local.to_bytes());
                    write_json(&mut socket, &Request { stream: stream.clone(), proof: invite.file_proof(b"lira/live/v1", &context).to_vec(), forwarding: forwarding.load(Relaxed), failed, keyframe: false }).await?;
                    let ticket: Option<Ticket> = tokio::time::timeout(Duration::from_secs(5), read_json(&mut socket)).await.map_err(|_| invalid())??;
                    let ticket = match ticket {
                        Some(ticket) => ticket,
                        None => { failed = None; return Err::<(), io::Error>(invalid()); }
                    };
                    let signed = ticket.hops.last().ok_or_else(invalid)?;
                    let hop: Hop = serde_json::from_slice(&signed.body).map_err(|_| invalid())?;
                    if ticket.verify(&stream, hop.parent, local).map(|(peer, _)| peer) != Some(source) { return Err(invalid()); }
                    failed = (lane == VIDEO_LANE).then_some(hop.parent);
                    let public_key = libp2p::identity::PublicKey::try_decode_protobuf(&ticket.public_key).map_err(io::Error::other)?;
                    // Viewing and forwarding share one upstream. Opening a second
                    // socket for the same branch would consume its parent's fan-out.
                    let (mut packets, upstream) = {
                        let mut inner = state.lock().map_err(|_| invalid())?;
                        let generation = inner.next_upstream;
                        inner.next_upstream = inner.next_upstream.wrapping_add(1);
                        let live = inner.live(id, hop.expires)?;
                        live.accept_parent(&hop)?;
                        let track = live.tracks.entry(lane).or_insert_with(new_track);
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
                        let mut clear = validate_frame(&packet, &stream, source, &public_key, &invite, &mut sequence)?;
                        clear.datagram = state.lock().ok().and_then(|state| {
                            Some(state.lives.get(id)?.tracks.get(&lane)?.datagram.load(Relaxed))
                        }).unwrap_or_default();
                        callback(Some(clear));
                    }
                };
                tokio::select! { _ = run => {}, _ = cancel.changed() => break }
                // Consumers must also see transport loss, not just a source
                // refusing a route. A received frame clears this waiting state.
                callback(None);
                tokio::select! { _ = tokio::time::sleep(Duration::from_millis(500)) => {}, _ = cancel.changed() => break }
            }
        });
        stop
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.datagrams.send_replace(false);
        self.clear();
        for task in &self.listeners {
            task.abort();
        }
    }
}

enum HandshakeBacklog {
    Empty,
    Latest(Arc<Vec<u8>>),
    Stopped,
}

fn drain_handshake_backlog(packets: &mut broadcast::Receiver<Arc<Vec<u8>>>) -> HandshakeBacklog {
    let mut latest = None;
    loop {
        match packets.try_recv() {
            Ok(packet) if packet.is_empty() => return HandshakeBacklog::Stopped,
            Ok(packet) => latest = Some(packet),
            Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(broadcast::error::TryRecvError::Empty) => {
                return latest.map_or(HandshakeBacklog::Empty, HandshakeBacklog::Latest);
            }
            Err(broadcast::error::TryRecvError::Closed) => return HandshakeBacklog::Stopped,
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
        let datagram = stream_parts(&stream)
            .and_then(|(id, lane)| {
                let state = state.lock().ok()?;
                Some(state.lives.get(id)?.tracks.get(&lane)?.datagram.clone())
            })
            .unwrap_or_default();
        let _ = receive_chain(control, ticket, packets.clone(), cancel, datagram.clone()).await;
        if let Some((id, lane)) = stream_parts(&stream)
            && let Ok(mut state) = state.lock()
            && let Some(live) = state.lives.get_mut(id)
            && let Some(track) = live.tracks.get_mut(&lane)
            && track.generation == generation
        {
            datagram.store(false, Relaxed);
            track.upstream = None;
            track.upstream_parent = None;
            let _ = packets.send(Arc::new(Vec::new()));
        }
    });
}

fn new_track() -> Track {
    Track {
        packets: broadcast::channel(32).0,
        upstream: None,
        upstream_parent: None,
        generation: 0,
        datagram: Arc::default(),
    }
}

fn assign(state: &Mutex<State>, peer: PeerId, request: Request) -> Option<Ticket> {
    let mut state = state.lock().ok()?;
    let forwarders = state.public_forwarders.clone();
    let mut context = request.stream.as_bytes().to_vec();
    context.extend(peer.to_bytes());
    let (id, lane) = stream_parts(&request.stream)?;
    let live = state.lives.get_mut(id)?;
    let (invite, tree) = live.publisher.as_mut()?;
    if request.keyframe {
        if lane == VIDEO_LANE
            && invite.verify_file_proof(KEYFRAME_PROOF, &context, &request.proof)
            && tree
                .branches
                .get(&peer)
                .is_some_and(|branch| branch.seen + LEASE > now())
            && tree.path(peer).is_some()
            && live
                .last_keyframe
                .is_none_or(|last| last.elapsed() >= Duration::from_millis(750))
        {
            live.last_keyframe = Some(Instant::now());
            live.keyframes.fetch_add(1, Relaxed);
        }
        return None;
    }
    if !invite.verify_file_proof(b"lira/live/v1", &context, &request.proof) {
        return None;
    }
    for forwarder in forwarders {
        let _ = tree.assign(forwarder, true);
    }
    // Video leads recovery. An optional or silent audio track must not
    // evict an otherwise healthy branch, nor can an old report move it again.
    let failed = request.failed.filter(|failed| {
        lane == VIDEO_LANE
            && tree
                .branches
                .get(&peer)
                .is_some_and(|branch| branch.parent == *failed)
    });
    if failed.is_some() {
        // Reparent this receiver while keeping its downstream viewers attached.
        // Dropping the whole subtree leaves live sockets consuming slots on a
        // topology the source no longer knows about.
        tree.branches.remove(&peer);
    }
    let path = tree.assign_avoiding(peer, request.forwarding, failed)?;
    let revision = tree.revision;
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
            revision,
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
    datagram: Arc<AtomicBool>,
) -> io::Result<()> {
    let hop: Hop = serde_json::from_slice(&ticket.hops.last().ok_or_else(invalid)?.body)
        .map_err(|_| invalid())?;
    let key = libp2p::identity::PublicKey::try_decode_protobuf(&ticket.public_key)
        .map_err(io::Error::other)?;
    let opening = async {
        for attempt in 0..2 {
            if let Ok(Ok(link)) = tokio::time::timeout(
                Duration::from_secs(7),
                open_datagram(control.clone(), hop.parent, &ticket),
            )
            .await
            {
                return Ok::<_, io::Error>(link);
            }
            // Let the authenticated signalling socket close its old admission.
            tokio::time::sleep(Duration::from_millis(200)).await;
            if attempt == 1 {
                break;
            }
        }
        Ok::<_, io::Error>(LiveLink::Stream(
            fallback_stream(&mut control, hop.parent, &ticket).await?,
        ))
    };
    let mut link = tokio::select! {
        result = opening => result?,
        _ = cancel.changed() => return Ok(()),
    };
    datagram.store(matches!(link, LiveLink::Datagram { .. }), Relaxed);
    let deadline = tokio::time::sleep(Duration::from_secs(hop.expires.saturating_sub(now())));
    tokio::pin!(deadline);
    loop {
        let packet = tokio::select! {
            packet = tokio::time::timeout(STREAM_IDLE, link.recv()) => packet.map_err(|_| invalid()).and_then(|packet| packet),
            _ = cancel.changed() => return Ok(()),
            _ = &mut deadline => return Ok(()),
        };
        let packet = match packet {
            Ok(packet) => packet,
            Err(_) if datagram.swap(false, Relaxed) => {
                drop(link);
                tokio::time::sleep(Duration::from_millis(100)).await;
                link = LiveLink::Stream(fallback_stream(&mut control, hop.parent, &ticket).await?);
                continue;
            }
            Err(error) => return Err(error),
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

enum LiveLink {
    Stream(libp2p::swarm::Stream),
    Datagram {
        socket: libp2p::swarm::Stream,
        channel: Box<Connection>,
    },
}

impl LiveLink {
    async fn recv(&mut self) -> io::Result<Vec<u8>> {
        match self {
            Self::Stream(stream) => read_bytes(stream).await,
            Self::Datagram { socket, channel } => {
                let mut close = [0];
                tokio::select! {
                    packet = channel.recv() => packet,
                    _ = socket.read(&mut close) => Err(invalid()),
                }
            }
        }
    }
}

async fn open_datagram(
    mut control: Control,
    parent: PeerId,
    ticket: &Ticket,
) -> io::Result<LiveLink> {
    let mut socket = control
        .open_stream(parent, DATAGRAM)
        .await
        .map_err(io::Error::other)?;
    let mut connection = Connection::new().await?;
    let offer = connection.offer().await?;
    write_json(
        &mut socket,
        &DataOffer {
            ticket: ticket.clone(),
            offer: Some(offer),
        },
    )
    .await?;
    let answer: RTCSessionDescription = read_json(&mut socket).await?;
    connection.accept(answer).await?;
    connection.wait_open().await?;
    Ok(LiveLink::Datagram {
        socket,
        channel: Box::new(connection),
    })
}

async fn open_stream(
    control: &mut Control,
    parent: PeerId,
    ticket: &Ticket,
) -> io::Result<libp2p::swarm::Stream> {
    let mut socket = tokio::time::timeout(STREAM_IDLE, control.open_stream(parent, DATA))
        .await
        .map_err(|_| invalid())?
        .map_err(io::Error::other)?;
    tokio::time::timeout(STREAM_IDLE, write_json(&mut socket, ticket))
        .await
        .map_err(|_| invalid())??;
    let mut ack = [0];
    tokio::time::timeout(STREAM_IDLE, socket.read_exact(&mut ack))
        .await
        .map_err(|_| invalid())??;
    if ack != [1] {
        return Err(invalid());
    }
    Ok(socket)
}

async fn fallback_stream(
    control: &mut Control,
    parent: PeerId,
    ticket: &Ticket,
) -> io::Result<libp2p::swarm::Stream> {
    // The former DataChannel task may still be releasing its child admission.
    // Retry this parent before reporting a failed branch to the source.
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(socket) = open_stream(control, parent, ticket).await {
                return Ok(socket);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| invalid())?
}

fn validate_frame(
    packet: &[u8],
    stream: &str,
    source: PeerId,
    key: &libp2p::identity::PublicKey,
    invite: &Invite,
    last: &mut Option<u64>,
) -> io::Result<LivePacket> {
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
    Ok(LivePacket {
        sequence,
        bytes: rest.to_vec(),
        datagram: false,
    })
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

    #[test]
    fn keyframe_feedback_requires_the_viewer_and_does_not_move_its_route() {
        let key = Keypair::generate_ed25519();
        let source = key.public().to_peer_id();
        let invite = Invite::create("Pedido de quadro-chave").unwrap();
        let viewer = PeerId::random();
        let stranger = PeerId::random();
        let mut tree = Tree::new(source);
        let route = tree.assign(viewer, false).unwrap();
        let id = format!("{source}/live");
        let mut live = Live::new(now() + LEASE);
        let requests = live.keyframes.clone();
        live.publisher = Some((invite.clone(), tree));
        let state = Mutex::new(State {
            key,
            lives: BTreeMap::from([(id.clone(), live)]),
            public_forwarders: Vec::new(),
            next_upstream: 0,
        });
        let request = |peer: PeerId, domain| {
            let stream = stream_id(source, "live", VIDEO_LANE);
            let mut context = stream.as_bytes().to_vec();
            context.extend(peer.to_bytes());
            assert!(
                assign(
                    &state,
                    peer,
                    Request {
                        stream,
                        proof: invite.file_proof(domain, &context).to_vec(),
                        forwarding: false,
                        failed: None,
                        keyframe: true,
                    }
                )
                .is_none()
            );
        };
        request(stranger, KEYFRAME_PROOF);
        request(viewer, b"lira/live/v1");
        assert_eq!(requests.load(Relaxed), 0);
        request(viewer, KEYFRAME_PROOF);
        request(viewer, KEYFRAME_PROOF);
        assert_eq!(requests.load(Relaxed), 1);
        let state = state.lock().unwrap();
        let (_, tree) = state.lives[&id].publisher.as_ref().unwrap();
        assert_eq!(tree.path(viewer), Some(route));
    }

    #[test]
    fn two_tracks_of_one_child_use_one_slot_until_both_close() {
        let live = Live::new(now() + LEASE);
        let viewer = PeerId::random();
        let audio = live.admit(viewer, 2).unwrap();
        let video = live.admit(viewer, VIDEO_LANE).unwrap();
        let _other = live.admit(PeerId::random(), 2).unwrap();
        let _third = live.admit(PeerId::random(), VIDEO_LANE).unwrap();
        let fourth = PeerId::random();
        assert!(live.admit(viewer, VIDEO_LANE).is_err());
        assert!(live.admit(fourth, 2).is_err());
        drop(video);
        assert!(live.admit(fourth, VIDEO_LANE).is_err());
        drop(audio);
        assert!(live.admit(fourth, VIDEO_LANE).is_ok());
    }

    #[test]
    fn newer_route_cancels_the_other_track_and_rejects_old_parent_tickets() {
        let mut live = Live::new(now() + LEASE);
        let mut hop = Hop {
            source: PeerId::random(),
            stream: String::new(),
            parent: PeerId::random(),
            child: PeerId::random(),
            expires: now() + LEASE,
            revision: 1,
        };
        live.accept_parent(&hop).unwrap();
        let mut audio = new_track();
        let (stop, cancelled) = watch::channel(false);
        audio.upstream = Some(stop);
        audio.upstream_parent = Some(hop.parent);
        live.tracks.insert(2, audio);

        let previous = hop.clone();
        hop.parent = PeerId::random();
        hop.revision += 1;
        live.accept_parent(&hop).unwrap();
        assert!(*cancelled.borrow());
        assert!(live.accept_parent(&previous).is_err());
    }

    #[test]
    fn source_issues_both_tracks_with_one_parent_and_ignores_audio_failure() {
        let key = Keypair::generate_ed25519();
        let source = key.public().to_peer_id();
        let invite = Invite::create("Rota da transmissão").unwrap();
        let mut live = Live::new(now() + LEASE);
        live.publisher = Some((invite.clone(), Tree::new(source)));
        let state = Mutex::new(State {
            key,
            lives: BTreeMap::from([(format!("{source}/live"), live)]),
            public_forwarders: Vec::new(),
            next_upstream: 0,
        });
        let route = |peer: PeerId, lane, forwarding, failed| {
            let stream = stream_id(source, "live", lane);
            let mut context = stream.as_bytes().to_vec();
            context.extend(peer.to_bytes());
            assign(
                &state,
                peer,
                Request {
                    stream,
                    proof: invite.file_proof(b"lira/live/v1", &context).to_vec(),
                    forwarding,
                    failed,
                    keyframe: false,
                },
            )
            .unwrap()
            .hops
            .iter()
            .map(|hop| serde_json::from_slice::<Hop>(&hop.body).unwrap().parent)
            .collect::<Vec<_>>()
        };
        let forwarder = PeerId::random();
        assert_eq!(route(forwarder, 2, true, None), vec![source]);
        for lane in [VIDEO_LANE, 2] {
            assert_eq!(route(PeerId::random(), lane, false, None), vec![source]);
        }
        let viewer = PeerId::random();
        let video = route(viewer, VIDEO_LANE, false, None);
        assert_eq!(video, vec![source, forwarder]);
        assert_eq!(route(viewer, 2, false, Some(forwarder)), video);
    }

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

    #[tokio::test]
    async fn pre_handshake_video_backlog_does_not_shed_new_child() {
        let (packets, mut child) = broadcast::channel(2);
        for frame in 1..=5 {
            packets.send(Arc::new(vec![frame])).unwrap();
        }
        match drain_handshake_backlog(&mut child) {
            HandshakeBacklog::Latest(packet) => assert_eq!(packet.as_slice(), &[5]),
            _ => panic!("Expected latest frame after handshake backlog"),
        }
        for frame in 6..=9 {
            packets.send(Arc::new(vec![frame])).unwrap();
        }
        assert!(relay_packet(&mut child, true).await.is_none());

        let (stopped_tx, mut stopped_child) = broadcast::channel(2);
        for frame in 1..=4 {
            stopped_tx.send(Arc::new(vec![frame])).unwrap();
        }
        stopped_tx.send(Arc::new(Vec::new())).unwrap();
        assert!(matches!(
            drain_handshake_backlog(&mut stopped_child),
            HandshakeBacklog::Stopped
        ));
    }
}
