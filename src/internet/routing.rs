use std::{
    collections::{BTreeMap, HashMap},
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

use libp2p::{
    Multiaddr, PeerId, Swarm, autonat,
    core::transport::ListenerId,
    dcutr, identify, identity, kad,
    multiaddr::Protocol,
    relay,
    swarm::{NetworkBehaviour, dial_opts::DialOpts},
};
use serde::{Deserialize, Serialize};

use super::now;

const DHT_PROTOCOL: &str = "/lira-clean/kad/1.0.0";
const IDENTIFY_PROTOCOL: &str = "/lira-clean/internet/1.0.0";
const CONTACT_TTL: Duration = Duration::from_secs(180);
const MAX_CONTACT_BYTES: usize = 4096;
const MAX_RECORD_BYTES: usize = 16 * 1024;
const MAX_ROUTES: usize = 8;
const ENTRY_TTL: u64 = 7 * 24 * 60 * 60;

#[derive(Clone, Default)]
pub struct Settings {
    seeds: BTreeMap<PeerId, Vec<Multiaddr>>,
    local: bool,
    relay_only: bool,
    disable_port_mapping: bool,
}

impl Settings {
    pub(crate) fn allow_loopback(&mut self, listen: &Multiaddr) {
        if loopback(listen) {
            self.local = true;
        }
    }
    pub fn new(addresses: Vec<Multiaddr>) -> io::Result<Self> {
        let local = !addresses.is_empty() && addresses.iter().all(loopback);
        let mut seeds: BTreeMap<PeerId, Vec<Multiaddr>> = BTreeMap::new();
        for address in addresses {
            let peer = endpoint(&address, local)
                .ok_or_else(|| io::Error::other("Endereço de nó público inválido."))?;
            let entries = seeds.entry(peer).or_default();
            if !entries.contains(&address) {
                entries.push(address);
            }
        }
        Ok(Self {
            seeds,
            local,
            relay_only: false,
            disable_port_mapping: false,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.seeds.is_empty()
    }

    pub(crate) fn is_local(&self) -> bool {
        self.local
    }

    pub(crate) fn can_host(&self) -> bool {
        !self.relay_only
    }

    pub(crate) fn port_mapping(&self) -> bool {
        self.can_host() && !self.local && !self.disable_port_mapping
    }

    pub fn with_relay_only(mut self) -> Self {
        self.relay_only = true;
        self
    }

    pub fn without_port_mapping(mut self) -> Self {
        self.disable_port_mapping = true;
        self
    }
}

fn loopback(address: &Multiaddr) -> bool {
    match address.iter().next() {
        Some(Protocol::Ip4(ip)) => ip.is_loopback(),
        Some(Protocol::Ip6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

fn endpoint(address: &Multiaddr, local: bool) -> Option<PeerId> {
    endpoint_scope(address, local, false)
}

pub fn public_endpoint(address: &Multiaddr) -> Option<PeerId> {
    endpoint(address, false)
}

pub fn secure_websocket(address: &Multiaddr) -> bool {
    address
        .iter()
        .any(|part| matches!(part, Protocol::Tls | Protocol::Wss(_)))
        && address
            .iter()
            .any(|part| matches!(part, Protocol::Ws(_) | Protocol::Wss(_)))
}

pub(crate) fn network_transport(
    key: &identity::Keypair,
) -> Result<
    libp2p::core::transport::Boxed<(PeerId, libp2p::core::muxing::StreamMuxerBox)>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    network_transport_config(key, libp2p::websocket::tls::Config::client())
}
fn network_transport_config(
    key: &identity::Keypair,
    tls: libp2p::websocket::tls::Config,
) -> Result<
    libp2p::core::transport::Boxed<(PeerId, libp2p::core::muxing::StreamMuxerBox)>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    use libp2p::{
        Transport as _,
        core::{muxing::StreamMuxerBox, upgrade},
        dns, noise, quic, tcp, yamux,
    };
    let tcp = tcp::tokio::Transport::new(tcp::Config::default())
        .upgrade(upgrade::Version::V1Lazy)
        .authenticate(noise::Config::new(key).map_err(io::Error::other)?)
        .multiplex(yamux::Config::default())
        .timeout(Duration::from_secs(20))
        .map(|(peer, muxer), _| (peer, StreamMuxerBox::new(muxer)));
    let quic = quic::tokio::Transport::new(quic::Config::new(key))
        .map(|(peer, muxer), _| (peer, StreamMuxerBox::new(muxer)));
    let direct =
        dns::tokio::Transport::system(tcp.or_transport(quic).map(|either, _| either.into_inner()))?;
    // WebSocket must see the original DNS name for TLS SNI and certificate
    // validation. An outer DNS transport would replace it with an IP first.
    Ok(websocket_transport_config(key, tls)?
        .or_transport(direct)
        .map(|either, _| either.into_inner())
        .boxed())
}
fn websocket_transport_config(
    key: &identity::Keypair,
    tls: libp2p::websocket::tls::Config,
) -> Result<
    libp2p::core::transport::Boxed<(PeerId, libp2p::core::muxing::StreamMuxerBox)>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    use libp2p::{
        Transport as _,
        core::{muxing::StreamMuxerBox, upgrade},
        dns, noise, tcp, websocket, yamux,
    };
    let tcp = dns::tokio::Transport::system(tcp::tokio::Transport::new(
        tcp::Config::default().nodelay(true),
    ))?;
    let mut websocket = websocket::Config::new(tcp);
    websocket.set_tls_config(tls);
    websocket
        .set_max_redirects(0)
        .set_max_data_size(1024 * 1024);
    Ok(websocket
        .upgrade(upgrade::Version::V1Lazy)
        .authenticate(noise::Config::new(key).map_err(io::Error::other)?)
        .multiplex(yamux::Config::default())
        .timeout(Duration::from_secs(20))
        .map(|(peer, muxer), _| (peer, StreamMuxerBox::new(muxer)))
        .boxed())
}

fn endpoint_scope(address: &Multiaddr, local: bool, lan: bool) -> Option<PeerId> {
    let mut parts = address.iter().peekable();
    match parts.next()? {
        Protocol::Ip4(ip) if local && ip.is_loopback() => {}
        Protocol::Ip4(ip)
            if (lan || !ip.is_private())
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_unspecified()
                && !ip.is_broadcast()
                && !ip.is_multicast()
                && !ip.is_documentation()
                && ip.octets()[0] != 0
                && ip.octets()[0] < 224
                && !(ip.octets()[0] == 100 && (64..=127).contains(&ip.octets()[1])) => {}
        Protocol::Ip6(ip) if local && ip.is_loopback() => {}
        Protocol::Ip6(ip)
            if super::directory::public_ip(ip.into())
                || (lan && ip.segments()[0] & 0xfe00 == 0xfc00) => {}
        Protocol::Dns(host) | Protocol::Dns4(host) | Protocol::Dns6(host)
            if super::directory::public_host(&host) => {}
        _ => return None,
    }
    let tcp = match parts.next()? {
        Protocol::Udp(port) if port != 0 && parts.next() == Some(Protocol::QuicV1) => false,
        Protocol::Tcp(port) if port != 0 => true,
        _ => return None,
    };
    let mut tls = false;
    if parts.peek() == Some(&Protocol::Tls) {
        parts.next();
        tls = true;
    }
    if matches!(parts.peek(), Some(Protocol::Ws(_) | Protocol::Wss(_))) {
        if !tcp {
            return None;
        }
        let protocol = parts.next()?;
        let (path, secure) = match protocol {
            Protocol::Ws(path) => (path, tls),
            Protocol::Wss(path) => (path, true),
            _ => return None,
        };
        if (!secure && !local)
            || !path.starts_with('/')
            || path.len() > 256
            || path.chars().any(char::is_control)
        {
            return None;
        }
    } else if tls {
        return None;
    }
    match (parts.next(), parts.next()) {
        (Some(Protocol::P2p(peer)), None) => Some(peer),
        _ => None,
    }
}

fn route(address: &Multiaddr, peer: PeerId, local: bool) -> bool {
    route_scope(address, peer, local, false)
}

fn route_scope(address: &Multiaddr, peer: PeerId, local: bool, lan: bool) -> bool {
    if endpoint_scope(address, local, lan) == Some(peer) {
        return secure_websocket(address)
            || !matches!(
                address.iter().next(),
                Some(Protocol::Dns(_) | Protocol::Dns4(_) | Protocol::Dns6(_))
            );
    }
    let mut relay = Multiaddr::empty();
    let mut parts = address.iter();
    while let Some(part) = parts.next() {
        if part == Protocol::P2pCircuit {
            return endpoint_scope(&relay, local, lan).is_some_and(|relay| relay != peer)
                && parts.next() == Some(Protocol::P2p(peer))
                && parts.next().is_none();
        }
        relay.push(part);
    }
    false
}

pub(crate) fn identify(key: &identity::Keypair) -> identify::Behaviour {
    identify::Behaviour::new(identify::Config::new(
        IDENTIFY_PROTOCOL.to_owned(),
        key.public(),
    ))
}

pub(crate) fn dht(peer: PeerId, server: bool) -> kad::Behaviour<kad::store::MemoryStore> {
    let mut config = kad::Config::new(libp2p::StreamProtocol::new(DHT_PROTOCOL));
    config
        .set_query_timeout(Duration::from_secs(10))
        .set_record_ttl(Some(CONTACT_TTL))
        .set_record_filtering(kad::StoreInserts::FilterBoth)
        .set_publication_interval(None)
        .set_replication_interval(None)
        .set_provider_record_ttl(Some(CONTACT_TTL))
        .set_provider_publication_interval(Some(Duration::from_secs(45)));
    let mut kad = kad::Behaviour::with_config(peer, kad::store::MemoryStore::new(peer), config);
    kad.set_mode(Some(if server {
        kad::Mode::Server
    } else {
        kad::Mode::Client
    }));
    kad
}

#[derive(NetworkBehaviour)]
pub(crate) struct Client {
    policy: ConnectionPolicy,
    pub kad: kad::Behaviour<kad::store::MemoryStore>,
    pub identify: identify::Behaviour,
    pub relay: relay::client::Behaviour,
    pub dcutr: libp2p::swarm::behaviour::toggle::Toggle<dcutr::Behaviour>,
    pub nat: autonat::v1::Behaviour,
    pub relay_server: libp2p::swarm::behaviour::toggle::Toggle<relay::Behaviour>,
    pub upnp: libp2p::swarm::behaviour::toggle::Toggle<libp2p::upnp::tokio::Behaviour>,
}

impl Client {
    pub fn new(
        key: &identity::Keypair,
        relay: relay::client::Behaviour,
        settings: &Settings,
    ) -> Self {
        let peer = key.public().to_peer_id();
        let mut kad = dht(peer, settings.local && !settings.relay_only);
        let mut nat = autonat::v1::Behaviour::new(
            peer,
            autonat::v1::Config {
                use_connected: !settings.relay_only,
                only_global_ips: !settings.local,
                ..Default::default()
            },
        );
        for (&seed, addresses) in &settings.seeds {
            if seed == peer {
                continue;
            }
            for address in addresses {
                kad.add_address(&seed, address.clone());
            }
            nat.add_server(seed, None);
        }
        let members = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let public_relay = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut limits = relay::Config {
            max_reservations: 32,
            max_circuits: 64,
            max_circuits_per_peer: 8,
            max_circuit_bytes: 128 * 1024 * 1024,
            max_circuit_duration: Duration::from_secs(900),
            ..Default::default()
        };
        for limiters in [
            &mut limits.reservation_rate_limiters,
            &mut limits.circuit_src_rate_limiters,
        ] {
            let allowed = Arc::clone(&members);
            let public_relay = Arc::clone(&public_relay);
            limiters.push(Box::new(
                move |peer: PeerId, _: &Multiaddr, _: std::time::Instant| {
                    public_relay.load(std::sync::atomic::Ordering::Relaxed)
                        || allowed.lock().is_ok_and(|members| members.contains(&peer))
                },
            ));
        }
        Self {
            policy: ConnectionPolicy {
                relay_only: settings.relay_only,
                seeds: settings.seeds.keys().copied().collect(),
                members,
                public_relay,
            },
            kad,
            identify: identify(key),
            relay,
            nat,
            relay_server: (!settings.relay_only)
                .then(|| relay::Behaviour::new(peer, limits))
                .into(),
            upnp: (!settings.relay_only && !settings.local && !settings.disable_port_mapping)
                .then(libp2p::upnp::tokio::Behaviour::default)
                .into(),
            dcutr: (!settings.relay_only)
                .then(|| dcutr::Behaviour::new(peer))
                .into(),
        }
    }
    pub fn relay_members(&mut self, members: impl Iterator<Item = PeerId>) {
        if let Ok(mut allowed) = self.policy.members.lock() {
            *allowed = members.take(128).collect();
        }
    }
    pub fn public_relay(&self, enabled: bool) {
        self.policy
            .public_relay
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }
}

pub(crate) struct ConnectionPolicy {
    relay_only: bool,
    seeds: std::collections::BTreeSet<PeerId>,
    members: Arc<Mutex<std::collections::BTreeSet<PeerId>>>,
    public_relay: Arc<std::sync::atomic::AtomicBool>,
}

impl ConnectionPolicy {
    fn check(
        &self,
        peer: PeerId,
        addresses: &[&Multiaddr],
    ) -> Result<libp2p::swarm::dummy::ConnectionHandler, libp2p::swarm::ConnectionDenied> {
        if !self.relay_only
            || self.seeds.contains(&peer)
            || addresses
                .iter()
                .any(|address| address.iter().any(|part| part == Protocol::P2pCircuit))
        {
            Ok(libp2p::swarm::dummy::ConnectionHandler)
        } else {
            Err(libp2p::swarm::ConnectionDenied::new(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Rota direta desativada neste cliente.",
            )))
        }
    }
}

impl NetworkBehaviour for ConnectionPolicy {
    type ConnectionHandler = libp2p::swarm::dummy::ConnectionHandler;
    type ToSwarm = std::convert::Infallible;

    fn handle_pending_outbound_connection(
        &mut self,
        _: libp2p::swarm::ConnectionId,
        peer: Option<PeerId>,
        addresses: &[Multiaddr],
        _: libp2p::core::Endpoint,
    ) -> Result<Vec<Multiaddr>, libp2p::swarm::ConnectionDenied> {
        // Reject automatic DHT/Identify direct dials before they can occupy the
        // peer's pending dial and starve an authenticated relay route.
        if let Some(peer) = peer {
            self.check(peer, &addresses.iter().collect::<Vec<_>>())?;
        }
        Ok(Vec::new())
    }

    fn handle_established_inbound_connection(
        &mut self,
        _: libp2p::swarm::ConnectionId,
        peer: PeerId,
        local: &Multiaddr,
        remote: &Multiaddr,
    ) -> Result<Self::ConnectionHandler, libp2p::swarm::ConnectionDenied> {
        self.check(peer, &[local, remote])
    }
    fn handle_established_outbound_connection(
        &mut self,
        _: libp2p::swarm::ConnectionId,
        peer: PeerId,
        address: &Multiaddr,
        _: libp2p::core::Endpoint,
        _: libp2p::core::transport::PortUse,
    ) -> Result<Self::ConnectionHandler, libp2p::swarm::ConnectionDenied> {
        self.check(peer, &[address])
    }

    fn on_swarm_event(&mut self, _: libp2p::swarm::FromSwarm) {}
    fn on_connection_handler_event(
        &mut self,
        _: PeerId,
        _: libp2p::swarm::ConnectionId,
        event: std::convert::Infallible,
    ) {
        match event {}
    }
    fn poll(
        &mut self,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<libp2p::swarm::ToSwarm<Self::ToSwarm, std::convert::Infallible>> {
        std::task::Poll::Pending
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Contact {
    public_key: Vec<u8>,
    addresses: Vec<Multiaddr>,
    expires: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    #[serde(default)]
    relay: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedContact {
    data: Vec<u8>,
    signature: Vec<u8>,
}

impl SignedContact {
    fn new(key: &identity::Keypair, addresses: Vec<Multiaddr>) -> Option<Self> {
        let data = serde_json::to_vec(&Contact {
            public_key: key.public().encode_protobuf(),
            addresses,
            expires: now() + CONTACT_TTL.as_secs(),
            group: None,
            relay: false,
        })
        .ok()?;
        let signature = key.sign(&data).ok()?;
        Some(Self { data, signature })
    }

    fn verify(&self, local: bool) -> Option<(PeerId, Contact)> {
        let (peer, contact) = self.verify_scope(local, false, CONTACT_TTL.as_secs())?;
        contact.group.is_none().then_some((peer, contact))
    }

    fn verify_scope(&self, local: bool, lan: bool, ttl: u64) -> Option<(PeerId, Contact)> {
        if self.data.len() > MAX_CONTACT_BYTES {
            return None;
        }
        let mut contact: Contact = serde_json::from_slice(&self.data).ok()?;
        let current = now();
        if contact.expires <= current
            || contact.expires > current + ttl + 60
            || contact.addresses.len() > MAX_ROUTES
        {
            return None;
        }
        let key = identity::PublicKey::try_decode_protobuf(&contact.public_key).ok()?;
        if !key.verify(&self.data, &self.signature) {
            return None;
        }
        let peer = key.to_peer_id();
        contact
            .addresses
            .retain(|address| route_scope(address, peer, local, lan));
        (!contact.addresses.is_empty()).then_some((peer, contact))
    }

    pub fn for_entry(
        key: &identity::Keypair,
        group: &str,
        mut addresses: Vec<Multiaddr>,
        local: bool,
        relay: bool,
    ) -> Option<Self> {
        let peer = key.public().to_peer_id();
        addresses.retain(|address| route_scope(address, peer, local, true));
        addresses.sort();
        addresses.dedup();
        addresses.sort_by_key(|address| {
            if endpoint(address, false).is_some() {
                0
            } else if address.iter().any(|part| part == Protocol::P2pCircuit) {
                1
            } else {
                2
            }
        });
        addresses.truncate(MAX_ROUTES);
        if addresses.is_empty() {
            return None;
        }
        let data = serde_json::to_vec(&Contact {
            public_key: key.public().encode_protobuf(),
            addresses,
            expires: now() / 60 * 60 + ENTRY_TTL,
            group: Some(group.to_owned()),
            relay,
        })
        .ok()?;
        let signature = key.sign(&data).ok()?;
        Some(Self { data, signature })
    }

    pub fn entry(&self, group: &str, local: bool) -> Option<(PeerId, Vec<Multiaddr>)> {
        let (peer, contact) = self.verify_scope(local, true, ENTRY_TTL)?;
        (contact.group.as_deref() == Some(group)).then_some((peer, contact.addresses))
    }
}

fn contact_key(peer: PeerId) -> kad::RecordKey {
    let mut bytes = b"/lira/contact/v1/".to_vec();
    bytes.extend(peer.to_bytes());
    kad::RecordKey::new(&bytes)
}

fn read_record(record: &kad::Record, local: bool) -> Option<(PeerId, Contact, SignedContact)> {
    if record.value.len() > MAX_RECORD_BYTES {
        return None;
    }
    let signed: SignedContact = serde_json::from_slice(&record.value).ok()?;
    let (peer, contact) = signed.verify(local)?;
    (record.key == contact_key(peer)).then_some((peer, contact, signed))
}

pub(crate) struct Routing {
    pub settings: Settings,
    key: identity::Keypair,
    listeners: HashMap<PeerId, (ListenerId, std::time::Instant)>,
    attempts: HashMap<PeerId, usize>,
    queries: HashMap<kad::QueryId, PeerId>,
    lookups: HashMap<PeerId, std::time::Instant>,
    direct_attempts: HashMap<PeerId, std::time::Instant>,
    pub advertised: bool,
    entries: BTreeMap<PeerId, Vec<Multiaddr>>,
    entry_attempts: HashMap<PeerId, (std::time::Instant, u32)>,
    relay_retry: HashMap<PeerId, std::time::Instant>,
    reservations: std::collections::HashSet<PeerId>,
    fixed_seeds: std::collections::BTreeSet<PeerId>,
    catalog_seeds: std::collections::BTreeSet<PeerId>,
}

impl Routing {
    pub fn new(settings: Settings, key: identity::Keypair) -> Self {
        let fixed_seeds = settings.seeds.keys().copied().collect();
        Self {
            settings,
            key,
            listeners: HashMap::new(),
            attempts: HashMap::new(),
            queries: HashMap::new(),
            lookups: HashMap::new(),
            direct_attempts: HashMap::new(),
            advertised: false,
            entries: BTreeMap::new(),
            entry_attempts: HashMap::new(),
            relay_retry: HashMap::new(),
            reservations: Default::default(),
            fixed_seeds,
            catalog_seeds: Default::default(),
        }
    }

    pub fn add_seeds(&mut self, settings: Settings, client: &mut Client) {
        self.fixed_seeds.extend(settings.seeds.keys().copied());
        self.settings.local = if self.settings.seeds.is_empty() {
            settings.local
        } else {
            self.settings.local && settings.local
        };
        for (peer, addresses) in settings.seeds {
            if self.settings.seeds.len() >= 32 && !self.settings.seeds.contains_key(&peer) {
                break;
            }
            for address in &addresses {
                client.kad.add_address(&peer, address.clone());
            }
            client.nat.add_server(peer, None);
            client.policy.seeds.insert(peer);
            self.settings.seeds.insert(peer, addresses);
        }
    }

    pub fn catalog_seeds(&mut self, addresses: Vec<Multiaddr>, client: &mut Client) {
        let Ok(settings) = Settings::new(addresses) else {
            return;
        };
        let incoming: std::collections::BTreeSet<_> = settings.seeds.keys().copied().collect();
        for peer in self
            .catalog_seeds
            .difference(&incoming)
            .copied()
            .collect::<Vec<_>>()
        {
            if !self.fixed_seeds.contains(&peer) {
                self.settings.seeds.remove(&peer);
                client.policy.seeds.remove(&peer);
                client.kad.remove_peer(&peer);
                client.nat.remove_server(&peer);
            }
        }
        self.catalog_seeds = incoming;
        for (peer, addresses) in settings.seeds.into_iter().take(32) {
            if peer == self.key.public().to_peer_id() {
                continue;
            }
            if self.settings.seeds.len() >= 64 && !self.settings.seeds.contains_key(&peer) {
                break;
            }
            for address in &addresses {
                client.kad.add_address(&peer, address.clone());
            }
            client.policy.seeds.insert(peer);
            client.nat.add_server(peer, None);
            self.settings.seeds.insert(peer, addresses);
        }
    }
    pub fn advertisement(
        &self,
        addresses: Vec<Multiaddr>,
        relay: bool,
    ) -> Option<super::directory::Advertisement> {
        let peer = self.key.public().to_peer_id();
        let mut addresses: Vec<_> = addresses
            .into_iter()
            .filter(|address| public_endpoint(address) == Some(peer))
            .collect();
        addresses.sort();
        addresses.dedup();
        addresses.truncate(8);
        super::directory::Advertisement::sign(&self.key, addresses, relay, false).ok()
    }

    pub fn fill_relays<B: NetworkBehaviour>(&mut self, swarm: &mut Swarm<B>) {
        let lost: Vec<_> = self
            .listeners
            .iter()
            .filter_map(|(peer, (listener, started))| {
                ((!self.settings.seeds.contains_key(peer) && !self.entries.contains_key(peer))
                    || (!swarm.is_connected(peer) && started.elapsed() > Duration::from_secs(5))
                    || (!self.reservations.contains(peer)
                        && started.elapsed() > Duration::from_secs(30)))
                .then_some((*peer, *listener))
            })
            .collect();
        for (peer, listener) in lost {
            self.listeners.remove(&peer);
            self.failed_relay(peer);
            swarm.remove_listener(listener);
        }
        for (&peer, addresses) in self.settings.seeds.iter().chain(self.entries.iter()) {
            if self.listeners.len() == 2 {
                break;
            }
            if peer == *swarm.local_peer_id()
                || self.listeners.contains_key(&peer)
                || addresses.is_empty()
                || self
                    .relay_retry
                    .get(&peer)
                    .is_some_and(|at| *at > std::time::Instant::now())
            {
                continue;
            }
            let next = self.attempts.entry(peer).or_default();
            let index = *next % addresses.len();
            *next = next.wrapping_add(1);
            if let Ok(listener) =
                swarm.listen_on(addresses[index].clone().with(Protocol::P2pCircuit))
            {
                self.listeners
                    .insert(peer, (listener, std::time::Instant::now()));
            }
        }
    }

    pub fn forget_listener(&mut self, listener: ListenerId) -> bool {
        let peer = self
            .listeners
            .iter()
            .find_map(|(peer, (active, _))| (*active == listener).then_some(*peer));
        if let Some(peer) = peer {
            self.listeners.remove(&peer);
            self.failed_relay(peer);
        }
        peer.is_some()
    }

    fn failed_relay(&mut self, peer: PeerId) {
        self.reservations.remove(&peer);
        let attempt = self.attempts.get(&peer).copied().unwrap_or(1);
        let delay = 2u64.pow((attempt as u32).min(5)) + u64::from(peer.to_bytes()[0] % 3);
        self.relay_retry
            .insert(peer, std::time::Instant::now() + Duration::from_secs(delay));
    }

    pub fn reserved(&mut self, peer: PeerId) {
        self.reservations.insert(peer);
        self.attempts.remove(&peer);
        self.relay_retry.remove(&peer);
    }

    pub fn network_changed<B: NetworkBehaviour>(&mut self, swarm: &mut Swarm<B>) {
        for (_, (listener, _)) in self.listeners.drain() {
            swarm.remove_listener(listener);
        }
        self.reservations.clear();
        self.relay_retry.clear();
        self.entry_attempts.clear();
        self.direct_attempts.clear();
        self.lookups.clear();
        self.queries.clear();
        self.advertised = false;
    }

    pub fn seed(&self, peer: &PeerId) -> bool {
        self.settings.seeds.contains_key(peer)
    }

    pub fn public_address(&self, address: &Multiaddr) -> bool {
        address
            .clone()
            .with_p2p(self.key.public().to_peer_id())
            .is_ok_and(|address| endpoint(&address, false).is_some())
    }

    pub fn accepts_record(&self, source: PeerId, record: &kad::Record) -> bool {
        read_record(record, self.settings.local).is_some_and(|(peer, _, _)| peer == source)
    }

    pub fn entry(&self, group: &str, addresses: Vec<Multiaddr>) -> Option<SignedContact> {
        SignedContact::for_entry(
            &self.key,
            group,
            addresses,
            self.settings.local,
            !self.settings.relay_only,
        )
    }

    pub fn connect_entry<B: NetworkBehaviour>(
        &mut self,
        swarm: &mut Swarm<B>,
        entry: &SignedContact,
        group: &str,
    ) {
        let Some((peer, mut addresses)) = entry.entry(group, self.settings.local) else {
            return;
        };
        if peer == *swarm.local_peer_id() {
            return;
        }
        if self.settings.relay_only {
            addresses.retain(|address| address.iter().any(|part| part == Protocol::P2pCircuit));
        }
        if swarm.is_connected(&peer)
            || addresses.is_empty()
            || self
                .entry_attempts
                .get(&peer)
                .is_some_and(|(at, failures)| {
                    at.elapsed()
                        < Duration::from_secs(
                            2u64.pow((*failures).min(5)) + u64::from(peer.to_bytes()[0] % 3),
                        )
                })
        {
            return;
        }
        self.entry_attempts
            .retain(|_, (at, _)| at.elapsed() < Duration::from_secs(120));
        if self.entry_attempts.len() >= 128 {
            return;
        }
        let failures = self
            .entry_attempts
            .get(&peer)
            .map_or(1, |(_, failures)| failures.saturating_add(1));
        self.entry_attempts
            .insert(peer, (std::time::Instant::now(), failures));
        let _ = swarm.dial(
            DialOpts::peer_id(peer)
                .condition(libp2p::swarm::dial_opts::PeerCondition::Always)
                .addresses(addresses)
                .build(),
        );
    }

    pub fn participant_relay(&mut self, entry: &SignedContact, group: &str, client: &mut Client) {
        let Some((peer, contact)) = entry.verify_scope(self.settings.local, true, ENTRY_TTL) else {
            return;
        };
        if contact.group.as_deref() != Some(group) || peer == self.key.public().to_peer_id() {
            return;
        }
        let direct: Vec<_> = contact
            .addresses
            .into_iter()
            .filter(|address| endpoint_scope(address, self.settings.local, true) == Some(peer))
            .collect();
        for address in &direct {
            client.kad.add_address(&peer, address.clone());
        }
        client.nat.add_server(peer, None);
        if contact.relay
            && !direct.is_empty()
            && (self.entries.len() < 32 || self.entries.contains_key(&peer))
        {
            self.entries.insert(peer, direct);
        }
    }

    pub fn entry_attempts_succeeded(&mut self, peer: PeerId) {
        self.entry_attempts.remove(&peer);
    }

    pub fn maintain(&self, client: &mut Client) {
        for (peer, addresses) in &self.settings.seeds {
            for address in addresses {
                client.kad.add_address(peer, address.clone());
            }
        }
        let _ = client.kad.bootstrap();
    }

    pub fn publish(
        &mut self,
        kad: &mut kad::Behaviour<kad::store::MemoryStore>,
        addresses: Vec<Multiaddr>,
    ) {
        let peer = self.key.public().to_peer_id();
        let addresses = addresses
            .into_iter()
            .filter(|address| {
                route(address, peer, self.settings.local)
                    && (!self.settings.relay_only
                        || address.iter().any(|part| part == Protocol::P2pCircuit))
            })
            .take(MAX_ROUTES)
            .collect::<Vec<_>>();
        self.advertised = false;
        if addresses.is_empty() {
            return;
        }
        let Some(contact) = SignedContact::new(&self.key, addresses) else {
            return;
        };
        let Ok(value) = serde_json::to_vec(&contact) else {
            return;
        };
        if value.len() <= MAX_RECORD_BYTES {
            self.advertised = kad
                .put_record(kad::Record::new(contact_key(peer), value), kad::Quorum::One)
                .is_ok();
        }
    }

    pub fn lookup(&mut self, kad: &mut kad::Behaviour<kad::store::MemoryStore>, peer: PeerId) {
        use kad::store::RecordStore as _;
        // A failed circuit can return immediately while a departed peer's signed
        // contact is still valid. Avoid a lookup -> dial -> failure feedback loop
        // that consumes the relay's quota and prevents healthy peers recovering.
        if self
            .lookups
            .get(&peer)
            .is_some_and(|started| started.elapsed() < Duration::from_secs(2))
        {
            return;
        }
        if self.queries.len() < 64 && !self.queries.values().any(|pending| *pending == peer) {
            self.lookups
                .retain(|_, started| started.elapsed() < Duration::from_secs(60));
            if self.lookups.len() >= 256 {
                return;
            }
            self.lookups.insert(peer, std::time::Instant::now());
            // Fetch current routes after a relay changes instead of returning
            // an older locally cached record for the entire contact lifetime.
            kad.store_mut().remove(&contact_key(peer));
            self.queries.insert(kad.get_record(contact_key(peer)), peer);
        }
    }

    pub fn pending(&self) -> usize {
        self.queries.len()
    }

    pub fn upgrade_direct<B: NetworkBehaviour>(
        &mut self,
        swarm: &mut Swarm<B>,
        record: &SignedContact,
        direct: &std::collections::HashSet<PeerId>,
    ) {
        if self.settings.relay_only {
            return;
        }
        let Some((peer, contact)) = record.verify(self.settings.local) else {
            return;
        };
        if !swarm.is_connected(&peer)
            || direct.contains(&peer)
            || self
                .direct_attempts
                .get(&peer)
                .is_some_and(|started| started.elapsed() < Duration::from_secs(30))
        {
            return;
        }
        let addresses: Vec<_> = contact
            .addresses
            .into_iter()
            .filter(|address| endpoint(address, self.settings.local) == Some(peer))
            .collect();
        if addresses.is_empty() {
            return;
        }
        self.direct_attempts
            .retain(|_, started| started.elapsed() < Duration::from_secs(120));
        if self.direct_attempts.len() >= 64 {
            return;
        }
        self.direct_attempts.insert(peer, std::time::Instant::now());
        let _ = swarm.dial(
            DialOpts::peer_id(peer)
                .condition(libp2p::swarm::dial_opts::PeerCondition::Always)
                .addresses(addresses)
                .build(),
        );
    }

    pub fn record(
        &mut self,
        id: kad::QueryId,
        result: kad::GetRecordResult,
        last: bool,
    ) -> Option<SignedContact> {
        let expected = self.queries.get(&id).copied();
        if last {
            self.queries.remove(&id);
        }
        let Ok(kad::GetRecordOk::FoundRecord(found)) = result else {
            return None;
        };
        let (peer, _, signed) = read_record(&found.record, self.settings.local)?;
        (expected == Some(peer)).then_some(signed)
    }

    pub fn dial<B: NetworkBehaviour>(
        &self,
        swarm: &mut Swarm<B>,
        record: &SignedContact,
    ) -> Option<PeerId> {
        let (peer, mut contact) = record.verify(self.settings.local)?;
        contact.addresses.retain(|address| {
            if !address.iter().any(|part| part == Protocol::P2pCircuit) {
                return true;
            }
            let prefix: Multiaddr = address
                .iter()
                .take_while(|part| *part != Protocol::P2pCircuit)
                .collect();
            let Some(relay) = endpoint(&prefix, self.settings.local) else {
                return false;
            };
            self.settings.seeds.get(&relay).is_some_and(|routes| {
                !matches!(
                    prefix.iter().next(),
                    Some(Protocol::Dns(_) | Protocol::Dns4(_) | Protocol::Dns6(_))
                ) || routes.contains(&prefix)
            })
        });
        if self.settings.relay_only {
            contact
                .addresses
                .retain(|address| address.iter().any(|part| part == Protocol::P2pCircuit));
        }
        // A reservation may already exist on the second bootstrap relay before
        // that address reaches the DHT. Authenticate the destination PeerID over
        // either reserved relay while its signed contact is being refreshed.
        for routes in self.settings.seeds.values().take(2) {
            for address in routes.iter().take(2) {
                let fallback = address
                    .clone()
                    .with(Protocol::P2pCircuit)
                    .with(Protocol::P2p(peer));
                if !contact.addresses.contains(&fallback) {
                    contact.addresses.push(fallback);
                }
            }
        }
        contact
            .addresses
            .sort_by_key(|address| address.iter().any(|part| part == Protocol::P2pCircuit));
        for address in &contact.addresses {
            swarm.add_peer_address(peer, address.clone());
        }
        if peer != *swarm.local_peer_id()
            && !swarm.is_connected(&peer)
            && !contact.addresses.is_empty()
        {
            let _ = swarm.dial(
                DialOpts::peer_id(peer)
                    .condition(libp2p::swarm::dial_opts::PeerCondition::Always)
                    .addresses(contact.addresses)
                    .build(),
            );
        }
        Some(peer)
    }
}

#[derive(NetworkBehaviour)]
struct PublicNode {
    kad: kad::Behaviour<kad::store::MemoryStore>,
    identify: identify::Behaviour,
    relay: relay::Behaviour,
    nat: autonat::v1::Behaviour,
    #[cfg(feature = "native-media")]
    native: libp2p_stream::Behaviour,
}

pub async fn run_public_node(
    directory: &std::path::Path,
    listen: Vec<Multiaddr>,
    public: Vec<Multiaddr>,
    seeds: Settings,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    run_public_node_with_media(directory, listen, public, seeds, false).await
}

pub async fn run_public_node_with_media(
    directory: &std::path::Path,
    listen: Vec<Multiaddr>,
    public: Vec<Multiaddr>,
    seeds: Settings,
    forwarding: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    run_public_node_configured(directory, listen, public, seeds, forwarding, relay_config()).await
}

pub fn relay_config() -> relay::Config {
    relay::Config {
        max_circuits: 512,
        max_circuits_per_peer: 64,
        max_circuit_bytes: 1024 * 1024 * 1024,
        max_circuit_duration: Duration::from_secs(900),
        circuit_src_rate_limiters: Vec::new(),
        ..Default::default()
    }
    .circuit_src_per_peer(
        std::num::NonZeroU32::new(64).unwrap_or(std::num::NonZeroU32::MIN),
        Duration::from_secs(2),
    )
    .circuit_src_per_ip(
        std::num::NonZeroU32::new(512).unwrap_or(std::num::NonZeroU32::MIN),
        Duration::from_secs(1),
    )
}

pub async fn run_public_node_configured(
    directory: &std::path::Path,
    listen: Vec<Multiaddr>,
    public: Vec<Multiaddr>,
    seeds: Settings,
    forwarding: bool,
    relay: relay::Config,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    run_public_node_catalogued(
        directory,
        listen,
        public,
        seeds,
        forwarding,
        relay,
        Vec::new(),
    )
    .await
}

pub async fn run_public_node_catalogued(
    directory: &std::path::Path,
    listen: Vec<Multiaddr>,
    public: Vec<Multiaddr>,
    seeds: Settings,
    forwarding: bool,
    relay: relay::Config,
    catalogs: Vec<String>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    #[cfg(not(feature = "native-media"))]
    if forwarding {
        return Err(io::Error::other(
            "Compile o nó com --features native-media para distribuir mídia.",
        )
        .into());
    }
    use futures::StreamExt as _;
    use kad::store::RecordStore as _;
    use libp2p::swarm::SwarmEvent;

    let (_profile, key) = crate::social::Store::open(Some(directory), "Nó público do Lira".into())?;
    let local = !listen.is_empty() && listen.iter().all(loopback);
    let peer = key.public().to_peer_id();
    let catalog_key = key.clone();
    #[cfg(feature = "native-media")]
    let media_key = key.clone();
    let mut swarm = libp2p::SwarmBuilder::with_existing_identity(key)
        .with_tokio()
        .with_other_transport(network_transport)?
        .with_behaviour(|key| PublicNode {
            kad: dht(peer, true),
            identify: identify(key),
            relay: relay::Behaviour::new(peer, relay),
            nat: autonat::v1::Behaviour::new(
                peer,
                autonat::v1::Config {
                    use_connected: false,
                    only_global_ips: !local,
                    ..Default::default()
                },
            ),
            #[cfg(feature = "native-media")]
            native: libp2p_stream::Behaviour::new(),
        })?
        .with_swarm_config(|config| config.with_idle_connection_timeout(Duration::from_secs(60)))
        .build();
    #[cfg(feature = "native-media")]
    let _media = if forwarding {
        Some(super::live::Hub::new(
            &tokio::runtime::Handle::current(),
            media_key,
            swarm.behaviour_mut().native.new_control(),
            true,
        )?)
    } else {
        None
    };
    for addr in listen {
        swarm.listen_on(addr)?;
    }
    let mut advertised = Vec::new();
    for addr in public {
        let full = addr
            .clone()
            .with_p2p(peer)
            .map_err(|_| io::Error::other("PeerID público incorreto."))?;
        if endpoint(&full, local) != Some(peer) {
            return Err(io::Error::other("Endereço público inválido.").into());
        }
        advertised.push(full.clone());
        swarm.add_external_address(full);
    }
    for (seed, addresses) in seeds.seeds {
        if seed == peer {
            continue;
        }
        for addr in addresses {
            swarm.behaviour_mut().kad.add_address(&seed, addr);
        }
    }
    let mut discovered = public_catalogs(directory, catalog_key, advertised, catalogs, local)?;
    let mut maintenance = tokio::time::interval(Duration::from_secs(30));
    loop {
        tokio::select! {
            Some(addresses)=discovered.recv()=> {
                if let Ok(settings)=Settings::new(addresses) {
                    for (candidate,addresses) in settings.seeds { if candidate!=peer {for address in addresses {swarm.behaviour_mut().kad.add_address(&candidate,address);}} }
                    let _=swarm.behaviour_mut().kad.bootstrap();
                }
            }
            _ = maintenance.tick() => { let _ = swarm.behaviour_mut().kad.bootstrap(); }
            event = swarm.select_next_some() => match event {
                SwarmEvent::NewListenAddr { address, .. } => {
                    let address = address.with(Protocol::P2p(peer));
                    println!("Nó P2P do Lira: {address}");
                    if endpoint(&address, local).is_some() { swarm.add_external_address(address); }
                }
                SwarmEvent::Behaviour(PublicNodeEvent::Identify(identify::Event::Received { peer_id, info, .. })) => {
                    if info.protocols.iter().any(|protocol| protocol.as_ref() == DHT_PROTOCOL) {
                        for address in info.listen_addrs.into_iter().take(MAX_ROUTES) {
                            if let Ok(address) = address.with_p2p(peer_id) && endpoint(&address, local) == Some(peer_id) {
                                swarm.behaviour_mut().kad.add_address(&peer_id, address);
                            }
                        }
                    }
                }
                SwarmEvent::Behaviour(PublicNodeEvent::Kad(kad::Event::InboundRequest { request })) => {
                    match request {
                        kad::InboundRequest::PutRecord { source, record: Some(record), .. } => {
                            if read_record(&record, local).is_some_and(|(peer, _, _)| peer == source) {
                                let _ = swarm.behaviour_mut().kad.store_mut().put(record);
                            }
                        }
                        kad::InboundRequest::AddProvider { record: Some(record) } if record.key.as_ref().len() == 32 => {
                            let _ = swarm.behaviour_mut().kad.store_mut().add_provider(record);
                        }
                        _ => {}
                    }
                }
                SwarmEvent::ListenerClosed { reason, .. } => {
                    reason?;
                    return Err(io::Error::other("Uma porta pública do Lira foi fechada.").into());
                }
                _ => {}
            }
        }
    }
}

fn public_catalogs(
    directory: &std::path::Path,
    key: identity::Keypair,
    addresses: Vec<Multiaddr>,
    catalogs: Vec<String>,
    local: bool,
) -> io::Result<tokio::sync::mpsc::Receiver<Vec<Multiaddr>>> {
    use super::directory::{Advertisement, Config, Directory, Source, exchange};
    let (sender, receiver) = tokio::sync::mpsc::channel(4);
    if catalogs.is_empty() {
        return Ok(receiver);
    }
    let mut config = Config {
        sources: catalogs
            .into_iter()
            .map(|url| Source { url, enabled: true })
            .collect(),
        offer_relay: true,
    };
    config.validate()?;
    let allow_local = local
        && config
            .sources
            .iter()
            .all(|source| source.url.starts_with("http://"));
    let mut cache = Directory::load(Some(directory), allow_local);
    cache.configure(config)?;
    tokio::spawn(async move {
        let mut first_round = true;
        loop {
            cache.own(Advertisement::sign(&key, addresses.clone(), true, local).ok());
            let document = cache.document(16);
            let mut changed = false;
            for source in cache
                .config()
                .sources
                .clone()
                .into_iter()
                .filter(|source| source.enabled)
            {
                let document = document.clone();
                if let Ok((mut document, _)) =
                    tokio::task::spawn_blocking(move || exchange(&source.url, &document)).await
                {
                    if allow_local {
                        document.sources.clear();
                    }
                    changed |= cache.merge(document);
                }
            }
            if sender.send(cache.addresses()).await.is_err() {
                return;
            }
            let delay = if changed {
                1
            } else if first_round {
                5
            } else {
                60
            };
            first_round = false;
            tokio::select! {_=sender.closed()=>return,_=tokio::time::sleep(Duration::from_secs(delay))=>{}}
        }
    });
    Ok(receiver)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn an_advertised_public_participant_accepts_an_anonymous_relay_reservation() {
        use futures::StreamExt as _;
        use libp2p::{noise, swarm::SwarmEvent, tcp, yamux};
        let key = identity::Keypair::generate_ed25519();
        let peer = key.public().to_peer_id();
        let local = Settings::new(vec![
            format!("/ip4/127.0.0.1/tcp/1/p2p/{peer}").parse().unwrap(),
        ])
        .unwrap();
        let mut server = libp2p::SwarmBuilder::with_existing_identity(key)
            .with_tokio()
            .with_tcp(
                tcp::Config::default(),
                noise::Config::new,
                yamux::Config::default,
            )
            .unwrap()
            .with_relay_client(noise::Config::new, yamux::Config::default)
            .unwrap()
            .with_behaviour(|key, relay| Client::new(key, relay, &local))
            .unwrap()
            .with_swarm_config(|config| {
                config.with_idle_connection_timeout(Duration::from_secs(60))
            })
            .build();
        assert!(server.behaviour().policy.members.lock().unwrap().is_empty());
        server.behaviour().public_relay(true);
        assert!(
            server
                .behaviour()
                .policy
                .public_relay
                .load(std::sync::atomic::Ordering::Relaxed)
        );
        server
            .listen_on("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .unwrap();
        let address = loop {
            if let SwarmEvent::NewListenAddr { address, .. } = server.select_next_some().await {
                break address.with(Protocol::P2p(peer));
            }
        };
        server.add_external_address(address.clone());
        let server_task = tokio::spawn(async move {
            loop {
                server.select_next_some().await;
            }
        });
        let settings = Settings::new(vec![address.clone()])
            .unwrap()
            .with_relay_only();
        let mut client = libp2p::SwarmBuilder::with_new_identity()
            .with_tokio()
            .with_tcp(
                tcp::Config::default(),
                noise::Config::new,
                yamux::Config::default,
            )
            .unwrap()
            .with_relay_client(noise::Config::new, yamux::Config::default)
            .unwrap()
            .with_behaviour(|key, relay| Client::new(key, relay, &settings))
            .unwrap()
            .with_swarm_config(|config| {
                config.with_idle_connection_timeout(Duration::from_secs(60))
            })
            .build();
        client
            .listen_on(address.with(Protocol::P2pCircuit))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let event = client.select_next_some().await;
                if let SwarmEvent::Behaviour(ClientEvent::Relay(
                    relay::client::Event::ReservationReqAccepted { .. },
                )) = event
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        server_task.abort();
    }

    #[tokio::test]
    async fn wss_validates_tls_certificates_and_authenticates_the_destination_peer() {
        use futures::StreamExt as _;
        use libp2p::{
            swarm::{SwarmEvent, dummy},
            websocket::tls,
        };
        let rcgen::CertifiedKey { cert, key_pair } =
            rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let certificate = tls::Certificate::new(cert.der().to_vec());
        let server_tls = tls::Config::new(
            tls::PrivateKey::new(key_pair.serialize_der()),
            [certificate.clone()],
        )
        .unwrap();
        let server_key = identity::Keypair::generate_ed25519();
        let peer = server_key.public().to_peer_id();
        let mut server = Swarm::new(
            websocket_transport_config(&server_key, server_tls).unwrap(),
            dummy::Behaviour,
            peer,
            libp2p::swarm::Config::with_tokio_executor(),
        );
        server
            .listen_on("/ip4/127.0.0.1/tcp/0/tls/ws".parse().unwrap())
            .unwrap();
        let address = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let SwarmEvent::NewListenAddr { address, .. } = server.select_next_some().await {
                    break address;
                }
            }
        })
        .await
        .unwrap();
        let port = address
            .iter()
            .find_map(|part| {
                if let Protocol::Tcp(port) = part {
                    Some(port)
                } else {
                    None
                }
            })
            .unwrap();
        let server_task = tokio::spawn(async move {
            loop {
                server.select_next_some().await;
            }
        });
        for (trusted, correct_peer) in [(false, true), (true, true), (true, false)] {
            let client_key = identity::Keypair::generate_ed25519();
            let mut builder = tls::Config::builder();
            if trusted {
                builder.add_trust(&certificate).unwrap();
            }
            let transport = network_transport_config(&client_key, builder.finish()).unwrap();
            let mut client = Swarm::new(
                transport,
                dummy::Behaviour,
                client_key.public().to_peer_id(),
                libp2p::swarm::Config::with_tokio_executor(),
            );
            let expected = if correct_peer {
                peer
            } else {
                identity::Keypair::generate_ed25519().public().to_peer_id()
            };
            client
                .dial(
                    format!("/dns4/localhost/tcp/{port}/tls/ws/p2p/{expected}")
                        .parse::<Multiaddr>()
                        .unwrap(),
                )
                .unwrap();
            let connected = tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    match client.select_next_some().await {
                        SwarmEvent::ConnectionEstablished { peer_id, .. } => {
                            assert_eq!(peer_id, peer);
                            break true;
                        }
                        SwarmEvent::OutgoingConnectionError { .. } => break false,
                        _ => {}
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(connected, trusted && correct_peer);
        }
        server_task.abort();
    }

    #[test]
    fn public_relay_addresses_accept_secure_websocket_paths_and_reject_plain_public_websocket() {
        let peer = identity::Keypair::generate_ed25519().public().to_peer_id();
        let address: Multiaddr =
            format!("/dns4/relay.example.com/tcp/443/tls/x-parity-ws/%2Fp2p%2Frelay/p2p/{peer}")
                .parse()
                .unwrap();
        assert_eq!(public_endpoint(&address), Some(peer));
        assert!(secure_websocket(&address));
        let plain: Multiaddr = format!("/dns4/relay.example.com/tcp/80/ws/p2p/{peer}")
            .parse()
            .unwrap();
        assert_eq!(public_endpoint(&plain), None);
    }

    #[test]
    fn room_entry_routes_are_bound_to_the_signer_group_and_expiration() {
        let key = identity::Keypair::generate_ed25519();
        let peer = key.public().to_peer_id();
        let address = format!("/ip4/127.0.0.1/tcp/4001/p2p/{peer}")
            .parse()
            .unwrap();
        let group = "internet/test-room";
        let entry = SignedContact::for_entry(&key, group, vec![address], true, true).unwrap();
        assert!(entry.entry(group, true).is_some());
        assert!(entry.entry("internet/another-room", true).is_none());
        assert!(entry.entry(group, false).is_none());
        assert!(entry.verify(true).is_none());
        let mut forged = entry.clone();
        forged.signature[0] ^= 1;
        assert!(forged.entry(group, true).is_none());
        let mut expired: Contact = serde_json::from_slice(&entry.data).unwrap();
        expired.expires = now() - 1;
        let data = serde_json::to_vec(&expired).unwrap();
        let expired = SignedContact {
            signature: key.sign(&data).unwrap(),
            data,
        };
        assert!(expired.entry(group, true).is_none());
    }

    #[test]
    fn expired_or_forged_peer_contacts_are_rejected() {
        let key = identity::Keypair::generate_ed25519();
        let peer = key.public().to_peer_id();
        let address = format!("/ip4/8.8.8.8/tcp/4001/p2p/{peer}").parse().unwrap();
        let signed = SignedContact::new(&key, vec![address]).unwrap();
        assert!(signed.verify(false).is_some());
        let mut contact: Contact = serde_json::from_slice(&signed.data).unwrap();
        contact.expires = now().saturating_sub(1);
        let data = serde_json::to_vec(&contact).unwrap();
        let expired = SignedContact {
            signature: key.sign(&data).unwrap(),
            data,
        };
        assert!(expired.verify(false).is_none());
        let forged = SignedContact {
            data: signed.data,
            signature: vec![0; 64],
        };
        assert!(forged.verify(false).is_none());
    }

    #[test]
    fn relay_only_blocks_direct_connections_even_when_other_behaviours_discover_them() {
        let peer = identity::Keypair::generate_ed25519().public().to_peer_id();
        let relay = identity::Keypair::generate_ed25519().public().to_peer_id();
        let mut policy = ConnectionPolicy {
            relay_only: true,
            seeds: [relay].into(),
            members: Arc::default(),
            public_relay: Arc::default(),
        };
        let direct = format!("/ip4/127.0.0.1/udp/4001/quic-v1/p2p/{peer}")
            .parse()
            .unwrap();
        let circuit = format!("/ip4/127.0.0.1/tcp/4001/p2p/{relay}/p2p-circuit/p2p/{peer}")
            .parse()
            .unwrap();
        assert!(policy.check(peer, &[&direct]).is_err());
        assert!(policy.check(peer, &[&circuit]).is_ok());
        assert!(policy.check(relay, &[&direct]).is_ok());
        let id = libp2p::swarm::ConnectionId::new_unchecked(0);
        let role = libp2p::core::Endpoint::Dialer;
        assert!(
            policy
                .handle_pending_outbound_connection(id, Some(peer), &[], role)
                .is_err()
        );
        assert!(
            policy
                .handle_pending_outbound_connection(id, Some(peer), &[direct], role)
                .is_err()
        );
        assert!(
            policy
                .handle_pending_outbound_connection(id, Some(peer), &[circuit], role)
                .is_ok()
        );
    }
}
