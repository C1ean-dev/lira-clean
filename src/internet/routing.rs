use std::{
    collections::{BTreeMap, HashMap},
    io,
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

#[derive(Clone, Default)]
pub struct Settings {
    seeds: BTreeMap<PeerId, Vec<Multiaddr>>,
    local: bool,
    relay_only: bool,
}

impl Settings {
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
        })
    }

    pub fn is_empty(&self) -> bool {
        self.seeds.is_empty()
    }

    pub fn with_relay_only(mut self) -> Self {
        self.relay_only = true;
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
    let mut parts = address.iter();
    match parts.next()? {
        Protocol::Ip4(ip) if local && ip.is_loopback() => {}
        Protocol::Ip4(ip)
            if !ip.is_private()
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
        Protocol::Ip6(ip) if ip.segments()[0] & 0xe000 == 0x2000 => {}
        Protocol::Dns(_) | Protocol::Dns4(_) | Protocol::Dns6(_) => {}
        _ => return None,
    }
    match parts.next()? {
        Protocol::Udp(port) if port != 0 && parts.next() == Some(Protocol::QuicV1) => {}
        Protocol::Tcp(port) if port != 0 => {}
        _ => return None,
    }
    match (parts.next(), parts.next()) {
        (Some(Protocol::P2p(peer)), None) => Some(peer),
        _ => None,
    }
}

fn route(address: &Multiaddr, peer: PeerId, local: bool) -> bool {
    if endpoint(address, local) == Some(peer) {
        return !matches!(
            address.iter().next(),
            Some(Protocol::Dns(_) | Protocol::Dns4(_) | Protocol::Dns6(_))
        );
    }
    let mut relay = Multiaddr::empty();
    let mut parts = address.iter();
    while let Some(part) = parts.next() {
        if part == Protocol::P2pCircuit {
            return endpoint(&relay, local).is_some_and(|relay| relay != peer)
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
}

impl Client {
    pub fn new(
        key: &identity::Keypair,
        relay: relay::client::Behaviour,
        settings: &Settings,
    ) -> Self {
        let peer = key.public().to_peer_id();
        let mut kad = dht(peer, false);
        let mut nat = autonat::v1::Behaviour::new(
            peer,
            autonat::v1::Config {
                use_connected: false,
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
        Self {
            policy: ConnectionPolicy {
                relay_only: settings.relay_only,
                seeds: settings.seeds.keys().copied().collect(),
            },
            kad,
            identify: identify(key),
            relay,
            nat,
            dcutr: (!settings.relay_only)
                .then(|| dcutr::Behaviour::new(peer))
                .into(),
        }
    }
}

pub(crate) struct ConnectionPolicy {
    relay_only: bool,
    seeds: std::collections::BTreeSet<PeerId>,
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
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SignedContact {
    data: Vec<u8>,
    signature: Vec<u8>,
}

impl SignedContact {
    fn new(key: &identity::Keypair, addresses: Vec<Multiaddr>) -> Option<Self> {
        let data = serde_json::to_vec(&Contact {
            public_key: key.public().encode_protobuf(),
            addresses,
            expires: now() + CONTACT_TTL.as_secs(),
        })
        .ok()?;
        let signature = key.sign(&data).ok()?;
        Some(Self { data, signature })
    }

    fn verify(&self, local: bool) -> Option<(PeerId, Contact)> {
        if self.data.len() > MAX_CONTACT_BYTES {
            return None;
        }
        let mut contact: Contact = serde_json::from_slice(&self.data).ok()?;
        let current = now();
        if contact.expires <= current
            || contact.expires > current + CONTACT_TTL.as_secs() + 60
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
            .retain(|address| route(address, peer, local));
        (!contact.addresses.is_empty()).then_some((peer, contact))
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
}

impl Routing {
    pub fn new(settings: Settings, key: identity::Keypair) -> Self {
        Self {
            settings,
            key,
            listeners: HashMap::new(),
            attempts: HashMap::new(),
            queries: HashMap::new(),
            lookups: HashMap::new(),
            direct_attempts: HashMap::new(),
            advertised: false,
        }
    }

    pub fn add_seeds(&mut self, settings: Settings, client: &mut Client) {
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

    pub fn fill_relays<B: NetworkBehaviour>(&mut self, swarm: &mut Swarm<B>) {
        let lost: Vec<_> = self
            .listeners
            .iter()
            .filter_map(|(peer, (listener, started))| {
                (!swarm.is_connected(peer) && started.elapsed() > Duration::from_secs(15))
                    .then_some((*peer, *listener))
            })
            .collect();
        for (peer, listener) in lost {
            self.listeners.remove(&peer);
            swarm.remove_listener(listener);
        }
        for (&peer, addresses) in &self.settings.seeds {
            if self.listeners.len() == 2 {
                break;
            }
            if peer == *swarm.local_peer_id() || self.listeners.contains_key(&peer) {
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
        let count = self.listeners.len();
        self.listeners.retain(|_, (active, _)| *active != listener);
        count != self.listeners.len()
    }

    pub fn seed(&self, peer: &PeerId) -> bool {
        self.settings.seeds.contains_key(peer)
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
            let _ = swarm.dial(DialOpts::peer_id(peer).addresses(contact.addresses).build());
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
    #[cfg(not(feature = "native-media"))]
    if forwarding {
        return Err(io::Error::other(
            "Compile o nó com --features native-media para distribuir mídia.",
        )
        .into());
    }
    use futures::StreamExt as _;
    use kad::store::RecordStore as _;
    use libp2p::{noise, swarm::SwarmEvent, tcp, yamux};

    let (_profile, key) = crate::social::Store::open(Some(directory), "Nó público do Lira".into())?;
    let local = !listen.is_empty() && listen.iter().all(loopback);
    let peer = key.public().to_peer_id();
    #[cfg(feature = "native-media")]
    let media_key = key.clone();
    let mut swarm = libp2p::SwarmBuilder::with_existing_identity(key)
        .with_tokio()
        .with_tcp(
            tcp::Config::default(),
            noise::Config::new,
            yamux::Config::default,
        )?
        .with_quic()
        .with_dns()?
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
    for addr in public {
        let full = addr
            .clone()
            .with_p2p(peer)
            .map_err(|_| io::Error::other("PeerID público incorreto."))?;
        if endpoint(&full, local) != Some(peer) {
            return Err(io::Error::other("Endereço público inválido.").into());
        }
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
    let mut maintenance = tokio::time::interval(Duration::from_secs(30));
    loop {
        tokio::select! {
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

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
        let policy = ConnectionPolicy {
            relay_only: true,
            seeds: [relay].into(),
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
    }
}
