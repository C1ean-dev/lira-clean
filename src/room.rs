mod history;
mod social_net;

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    error::Error,
    io,
    path::Path,
    time::Duration,
};

use futures::StreamExt;
use libp2p::{
    Multiaddr, PeerId, Swarm, gossipsub, kad, mdns, noise,
    swarm::{
        ConnectionId, NetworkBehaviour, SwarmEvent, behaviour::toggle::Toggle, dial_opts::DialOpts,
    },
    yamux,
};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{mpsc, oneshot},
    time::{self, Instant, MissedTickBehavior},
};

use crate::internet::directory;
use crate::internet::port_mapping;
use crate::{
    call,
    internet::{Invite, routing},
    social,
    wire::{self, GENERAL_CHANNEL as GENERAL, Packet},
};

type Diagnostics = std::sync::Arc<dyn Fn(&str, &str) + Send + Sync>;

fn transport(address: &Multiaddr) -> &'static str {
    use libp2p::multiaddr::Protocol;
    if routing::secure_websocket(address) {
        "wss"
    } else if address.iter().any(|part| matches!(part, Protocol::Ws(_))) {
        "ws"
    } else if address.iter().any(|part| part == Protocol::QuicV1) {
        "quic"
    } else if address.iter().any(|part| matches!(part, Protocol::Tcp(_))) {
        "tcp"
    } else {
        "other"
    }
}

const HEARTBEAT: Duration = Duration::from_secs(15);
const PRESENCE_TTL: Duration = Duration::from_secs(45);
const MAX_MEMBERS: usize = 128;
const MAX_HISTORY: usize = 100;
const MAX_GROUPS: usize = 32;
const MAX_CHANNELS: usize = 32;
const TOPIC_PREFIX: &str = "lira-clean/v1/";

type ErrorBox = Box<dyn Error + Send + Sync>;
pub type Handle = mpsc::Sender<Command>;

#[derive(Default, Deserialize)]
pub struct Conversation {
    pub group: Option<String>,
    pub channel: Option<String>,
}

pub enum Command {
    Snapshot(Conversation, oneshot::Sender<Snapshot>),
    Send(
        Conversation,
        wire::Content,
        oneshot::Sender<Result<(), RoomError>>,
    ),
    AddChannel(String, String, oneshot::Sender<Result<(), RoomError>>),
    AddGroup(GroupInfo, oneshot::Sender<Result<(), RoomError>>),
    JoinInternet(Invite, oneshot::Sender<Result<(), RoomError>>),
    LeaveGroup(String, oneshot::Sender<Result<(), RoomError>>),
    CopyInvite(String, oneshot::Sender<Option<String>>),
    GroupInvite(String, oneshot::Sender<Option<Invite>>),
    UpdateBootstrap(routing::Settings),
    DirectoryView(oneshot::Sender<directory::View>),
    IncomingCalls(oneshot::Sender<Vec<CallNotice>>),
    DirectorySync(oneshot::Sender<(directory::Config, directory::Document)>),
    ConfigureDirectory(directory::Config, oneshot::Sender<Result<(), RoomError>>),
    MergeDirectory {
        source: String,
        document: directory::Document,
        status: String,
    },
    SocialView(Option<String>, oneshot::Sender<social::View>),
    SaveProfile(social::Profile, social_net::ActionReply),
    SocialAction(social::Action, social_net::ActionReply),
    Call(
        call::Request,
        oneshot::Sender<Result<call::View, RoomError>>,
    ),
}

#[derive(Clone, Serialize)]
pub struct Member {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Serialize)]
pub struct Message {
    pub sequence: u64,
    pub author: Member,
    #[serde(flatten)]
    pub content: wire::Content,
    pub local_only: bool,
    #[serde(skip)]
    proof: Option<wire::ChatProof>,
}

#[derive(Clone, Serialize)]
pub struct GroupInfo {
    pub code: String,
    pub name: String,
}

#[derive(Clone, Serialize)]
pub struct CallNotice {
    pub key: String,
    pub group: String,
    pub room: String,
    pub caller: String,
    pub private: bool,
}

#[derive(Debug)]
pub enum RoomError {
    UnknownGroup,
    GroupLimit,
    UnknownChannel,
    ChannelLimit,
    Call(call::Error),
    Social(&'static str),
    Unavailable,
}

#[derive(Serialize)]
pub struct Snapshot {
    pub room: String,
    pub channel: String,
    pub channels: Vec<String>,
    pub call_members: Vec<call::RosterEntry>,
    pub groups: Vec<GroupInfo>,
    pub local: Member,
    pub addresses: Vec<String>,
    pub discovery: bool,
    pub internet_enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub internet_status: Option<&'static str>,
    pub members: Vec<Member>,
    pub messages: VecDeque<Message>,
}

#[derive(NetworkBehaviour)]
struct Behaviour {
    // Reject disallowed routes before other behaviours record an established connection.
    internet: Toggle<routing::Client>,
    gossip: gossipsub::Behaviour,
    social: social_net::Behaviour,
    discovery: libp2p::swarm::behaviour::toggle::Toggle<mdns::tokio::Behaviour>,
    #[cfg(feature = "native-media")]
    native: libp2p_stream::Behaviour,
}

struct Presence {
    member: Member,
    seen: Instant,
}

struct Group {
    info: GroupInfo,
    topic: gossipsub::IdentTopic,
    presence: BTreeMap<PeerId, Presence>,
    channels: BTreeMap<String, History>,
    call: call::Call,
    invite: Option<Invite>,
    was_online: bool,
    history_peers: HashSet<PeerId>,
}

#[derive(Default)]
struct History {
    messages: VecDeque<Message>,
    sequence: u64,
}

impl Group {
    fn new(info: GroupInfo) -> Self {
        Self {
            topic: gossipsub::IdentTopic::new(format!("{TOPIC_PREFIX}{}", info.code)),
            info,
            presence: BTreeMap::new(),
            channels: BTreeMap::from([(GENERAL.into(), History::default())]),
            call: call::Call::default(),
            invite: None,
            was_online: false,
            history_peers: HashSet::new(),
        }
    }

    fn internet(invite: Invite) -> Self {
        let mut group = Self::new(GroupInfo {
            code: invite.group_id(),
            name: invite.name().to_owned(),
        });
        group.topic = gossipsub::IdentTopic::new(invite.topic());
        group.invite = Some(invite);
        group.call = call::Call::internet();
        group
    }

    fn read(&self, author: &PeerId, data: &[u8]) -> Option<Packet> {
        match &self.invite {
            Some(invite) => serde_json::from_slice(&invite.open(author, data)?).ok(),
            None => serde_json::from_slice(data).ok(),
        }
    }

    fn expire_presence(&mut self) {
        self.presence
            .retain(|_, presence| presence.seen.elapsed() < PRESENCE_TTL);
    }

    fn add_channel(&mut self, channel: String) -> Result<(), RoomError> {
        if !self.channels.contains_key(&channel) {
            if self.channels.len() >= MAX_CHANNELS {
                return Err(RoomError::ChannelLimit);
            }
            self.channels.insert(channel, History::default());
        }
        Ok(())
    }
}

pub struct Node {
    swarm: Swarm<Behaviour>,
    social: social::Store,
    direct_calls: BTreeMap<PeerId, call::Call>,
    pending_social: HashMap<social_net::RequestId, social_net::Pending>,
    pending_history: HashMap<social_net::RequestId, social_net::HistorySync>,
    history_deliveries: HashMap<social_net::InboundId, (String, wire::HistoryPage)>,
    commands: mpsc::Receiver<Command>,
    groups: BTreeMap<String, Group>,
    default_group: String,
    internet_only: bool,
    local: Member,
    addresses: Vec<Multiaddr>,
    discovery: bool,
    routing: Option<routing::Routing>,
    connections: HashMap<ConnectionId, (PeerId, bool)>,
    listener: libp2p::core::transport::ListenerId,
    listen_routes: HashMap<libp2p::core::transport::ListenerId, Multiaddr>,
    restart_listeners: Vec<(Multiaddr, Instant)>,
    diagnostics: Option<Diagnostics>,
    network_events: Option<mpsc::Receiver<port_mapping::Event>>,
    network_ports: Option<tokio::sync::watch::Sender<Vec<port_mapping::Port>>>,
    connected_since: HashMap<ConnectionId, Instant>,
    started: Instant,
    reachability_confirmed: bool,
    directory: directory::Directory,
    directory_sync: std::sync::Arc<tokio::sync::Notify>,
    identity: libp2p::identity::Keypair,
}

impl Node {
    pub fn catalog_waker(&self) -> std::sync::Arc<tokio::sync::Notify> {
        self.directory_sync.clone()
    }
    pub fn catalog_config(&self) -> directory::Config {
        self.directory.config().clone()
    }
    pub fn with_catalog_config(mut self, config: directory::Config) -> Result<Self, ErrorBox> {
        self.directory.configure(config)?;
        Ok(self)
    }
    fn refresh_directory(&mut self) {
        let mut addresses = self.addresses.clone();
        addresses.extend(
            self.swarm
                .external_addresses()
                .filter_map(|address| address.clone().with_p2p(*self.swarm.local_peer_id()).ok()),
        );
        let offering = self
            .routing
            .as_ref()
            .is_some_and(|routing| routing.settings.can_host());
        let own = if offering {
            self.routing.as_ref().and_then(|routing| {
                routing.advertisement(addresses, self.directory.config().offer_relay)
            })
        } else {
            None
        };
        let offering = own
            .as_ref()
            .and_then(|record| record.verify(false))
            .is_some_and(|info| info.relay);
        if self.directory.own(own) {
            self.directory_sync.notify_one();
        }
        if let Some(client) = self.swarm.behaviour_mut().internet.as_mut() {
            client.public_relay(offering);
            if let Some(routing) = &mut self.routing {
                routing.catalog_seeds(self.directory.addresses(), client);
            }
        }
    }
    pub fn with_diagnostics(
        mut self,
        callback: impl Fn(&str, &str) + Send + Sync + 'static,
    ) -> Self {
        self.diagnostics = Some(std::sync::Arc::new(callback));
        self
    }

    fn diagnostic(&self, event: &str, detail: &str) {
        if let Some(callback) = &self.diagnostics {
            callback(event, detail);
        }
    }

    fn update_network_ports(&self) {
        if let Some(ports) = &self.network_ports {
            let mut current: Vec<_> = self
                .addresses
                .iter()
                .filter_map(|address| {
                    let mut address = address.clone();
                    address.pop();
                    port_mapping::Port::from_address(&address)
                })
                .collect();
            current.sort();
            current.dedup();
            current.truncate(16);
            ports.send_if_modified(|previous| {
                if *previous == current {
                    false
                } else {
                    *previous = current;
                    true
                }
            });
        }
    }

    fn network_event(&mut self, event: port_mapping::Event) {
        match event {
            port_mapping::Event::NetworkChanged => {
                self.reachability_confirmed = false;
                if let Some(client) = self.swarm.behaviour().internet.as_ref() {
                    client.public_relay(false);
                }
                self.diagnostic(
                    "p2p-network-changed",
                    "route-changed; refreshing-addresses-and-reservations",
                );
                let old: Vec<_> = self.swarm.external_addresses().cloned().collect();
                for address in old {
                    self.swarm.remove_external_address(&address);
                }
                self.addresses.retain(|address| {
                    !address
                        .iter()
                        .any(|part| part == libp2p::multiaddr::Protocol::P2pCircuit)
                });
                if let Some(routing) = &mut self.routing {
                    routing.network_changed(&mut self.swarm);
                    if let Some(client) = self.swarm.behaviour_mut().internet.as_mut() {
                        if routing.settings.port_mapping() {
                            client.upnp = Some(libp2p::upnp::tokio::Behaviour::default()).into();
                        }
                        client.kad.set_mode(Some(kad::Mode::Client));
                    }
                }
                let peers: Vec<_> = self.swarm.connected_peers().copied().collect();
                for peer in peers {
                    let _ = self.swarm.disconnect_peer_id(peer);
                }
                self.discover_internet();
            }
            port_mapping::Event::Mapped(address, method) => {
                let public = self
                    .routing
                    .as_ref()
                    .is_some_and(|r| r.public_address(&address));
                self.diagnostic(
                    "p2p-port-mapping",
                    &format!(
                        "method={method}; public={public}; transport={}",
                        transport(&address)
                    ),
                );
                // A lease is a routing candidate, not proof of end-to-end reachability.
                // AutoNAT still confirms reachability for the UI status.
                if public {
                    if let Some(client) = self.swarm.behaviour_mut().internet.as_mut() {
                        client.nat.probe_address(address.clone());
                    }
                    self.swarm.add_external_address(address);
                    self.directory_sync.notify_one();
                }
            }
            port_mapping::Event::Expired(address) => {
                self.swarm.remove_external_address(&address);
                self.directory_sync.notify_one();
                self.diagnostic("p2p-port-mapping-expired", "removed-stale-candidate");
            }
            port_mapping::Event::Status(status) => {
                self.diagnostic("p2p-port-mapping-unavailable", status)
            }
        }
    }

    fn restart_listeners(&mut self) {
        let pending = std::mem::take(&mut self.restart_listeners);
        for (address, at) in pending {
            if Instant::now() < at {
                self.restart_listeners.push((address, at));
                continue;
            }
            match self.swarm.listen_on(address.clone()) {
                Ok(listener) => {
                    self.listen_routes.insert(listener, address);
                    self.diagnostic("p2p-listener-restarted", "listening-again");
                }
                Err(_) => self
                    .restart_listeners
                    .push((address, Instant::now() + Duration::from_secs(10))),
            }
        }
    }
    fn leave_group(&mut self, code: &str) -> Result<(), RoomError> {
        if !self
            .groups
            .get(code)
            .is_some_and(|group| group.invite.is_some())
        {
            return Err(RoomError::UnknownGroup);
        }
        let replacement = if self.groups.len() == 1 {
            Some(Invite::create("Meu grupo").map_err(RoomError::Social)?)
        } else {
            None
        };
        let replacement = replacement.map(Group::internet);
        if let Some(group) = &replacement {
            self.swarm
                .behaviour_mut()
                .gossip
                .subscribe(&group.topic)
                .map_err(|_| RoomError::Unavailable)?;
        }
        if let Err(error) = self.social.forget_group(
            code,
            replacement.as_ref().and_then(|group| group.invite.as_ref()),
        ) {
            if let Some(group) = &replacement {
                let _ = self.swarm.behaviour_mut().gossip.unsubscribe(&group.topic);
            }
            return Err(RoomError::Social(error));
        }
        if let Some(group) = self.groups.remove(code) {
            self.pending_history.retain(|_, sync| sync.group != code);
            let _ = self.swarm.behaviour_mut().gossip.unsubscribe(&group.topic);
            if let Some(invite) = group.invite
                && let Some(internet) = self.swarm.behaviour_mut().internet.as_mut()
            {
                internet
                    .kad
                    .stop_providing(&kad::RecordKey::new(&invite.discovery()));
            }
        }
        if let Some(group) = replacement {
            self.groups.insert(group.info.code.clone(), group);
        }
        if self.default_group == code
            && let Some(next) = self.groups.keys().next()
        {
            self.default_group = next.clone();
        }
        Ok(())
    }

    pub fn require_internet_groups(mut self, initial: Option<Invite>) -> Result<Self, ErrorBox> {
        if self.routing.is_none() {
            return Err(io::Error::other("A conexão de internet precisa estar habilitada.").into());
        }
        self.internet_only = true;
        self.groups.retain(|_, group| {
            if group.invite.is_some() {
                return true;
            }
            let _ = self.swarm.behaviour_mut().gossip.unsubscribe(&group.topic);
            false
        });
        let saved: Vec<_> = self.social.internet_groups().take(MAX_GROUPS).collect();
        let first = saved.first().map(Invite::group_id);
        for invite in saved {
            self.join_internet(invite)
                .map_err(|_| io::Error::other("Não foi possível restaurar o grupo de internet."))?;
        }
        if let Some(invite) = initial {
            self.default_group = invite.group_id();
            self.join_internet(invite)
                .map_err(|_| io::Error::other("Não foi possível abrir o grupo de internet."))?;
        } else if let Some(first) = first {
            self.default_group = first;
        } else {
            let invite = Invite::create("Meu grupo").map_err(io::Error::other)?;
            self.default_group = invite.group_id();
            self.join_internet(invite)
                .map_err(|_| io::Error::other("Não foi possível criar o grupo de internet."))?;
        }
        Ok(self)
    }

    fn join_internet(&mut self, invite: Invite) -> Result<(), RoomError> {
        self.diagnostic(
            "p2p-room-join",
            &format!("signed_route_hints={}", invite.entries().len()),
        );
        if self.routing.is_none() {
            return Err(RoomError::Social(
                "A conexão de internet está desativada nesta instância.",
            ));
        }
        let code = invite.group_id();
        if let Some(existing) = self.groups.get_mut(&code) {
            return if existing
                .invite
                .as_ref()
                .is_some_and(|current| current.same_group(&invite))
            {
                if let Some(current) = &mut existing.invite {
                    for entry in invite.entries() {
                        *current = current.with_entry(entry.clone());
                    }
                    self.social
                        .remember_group(current)
                        .map_err(RoomError::Social)?;
                }
                self.directory.merge(invite.directory());
                self.discover_internet();
                self.directory_sync.notify_one();
                Ok(())
            } else {
                Err(RoomError::Social(
                    "O segredo deste convite não corresponde ao grupo salvo.",
                ))
            };
        }
        if self.groups.len() >= MAX_GROUPS {
            return Err(RoomError::GroupLimit);
        }
        let group = Group::internet(invite.clone());
        self.swarm
            .behaviour_mut()
            .gossip
            .subscribe(&group.topic)
            .map_err(|_| RoomError::Unavailable)?;
        if let Err(error) = self.social.remember_group(&invite) {
            let _ = self.swarm.behaviour_mut().gossip.unsubscribe(&group.topic);
            return Err(RoomError::Social(error));
        }
        self.groups.insert(code, group);
        self.directory.merge(invite.directory());
        self.discover_internet();
        self.directory_sync.notify_one();
        Ok(())
    }

    fn discover_internet(&mut self) {
        self.restart_listeners();
        self.refresh_directory();
        let catalog = self.directory.document(4);
        let invitations: Vec<_> = self
            .groups
            .values()
            .filter_map(|group| group.invite.clone())
            .collect();
        let Some(routing) = &mut self.routing else {
            return;
        };
        routing.fill_relays(&mut self.swarm);
        for invite in &invitations {
            for entry in invite.entries() {
                routing.connect_entry(&mut self.swarm, entry, &invite.group_id());
            }
        }
        let direct = self
            .connections
            .values()
            .filter_map(|(peer, relayed)| (!relayed).then_some(*peer))
            .collect();
        for contact in self.social.internet_contacts() {
            routing.upgrade_direct(&mut self.swarm, &contact, &direct);
        }
        let mut addresses = self.addresses.clone();
        addresses.extend(
            self.swarm
                .external_addresses()
                .filter_map(|address| address.clone().with_p2p(*self.swarm.local_peer_id()).ok()),
        );
        let Some(internet) = self.swarm.behaviour_mut().internet.as_mut() else {
            return;
        };
        for group in self.groups.values_mut() {
            group.expire_presence();
        }
        internet.relay_members(
            self.groups
                .values()
                .filter(|group| group.invite.is_some())
                .flat_map(|group| group.presence.keys().copied()),
        );
        for invite in &invitations {
            for entry in invite.entries() {
                routing.participant_relay(entry, &invite.group_id(), internet);
            }
        }
        routing.maintain(internet);
        routing.publish(&mut internet.kad, addresses.clone());
        for invite in self
            .groups
            .values()
            .filter_map(|group| group.invite.as_ref())
        {
            let key = kad::RecordKey::new(&invite.discovery());
            if routing.advertised {
                let _ = internet.kad.start_providing(key.clone());
            }
            internet.kad.get_providers(key);
        }
        for group in self.groups.values().filter(|group| group.invite.is_some()) {
            if let Some(entry) = routing.entry(&group.info.code, addresses.clone()) {
                let _ = Self::publish(&mut self.swarm, group, &Packet::Routes { contact: entry });
            }
            let _ = Self::publish(
                &mut self.swarm,
                group,
                &Packet::Catalog {
                    document: catalog.clone(),
                },
            );
        }
    }

    fn copy_invite(&mut self, code: &str) -> Option<String> {
        let catalog = self.directory.document(4);
        let mut invite = self.groups.get(code)?.invite.clone()?;
        let mut addresses = self.addresses.clone();
        addresses.extend(
            self.swarm
                .external_addresses()
                .filter_map(|address| address.clone().with_p2p(*self.swarm.local_peer_id()).ok()),
        );
        if let Some(entry) = self.routing.as_ref()?.entry(code, addresses) {
            invite = invite.with_entry(entry);
        }
        Some(invite.with_directory(catalog).link())
    }

    fn on_internet(&mut self, event: routing::ClientEvent) {
        match &event {
            routing::ClientEvent::Relay(libp2p::relay::client::Event::ReservationReqAccepted {
                relay_peer_id,
                ..
            }) => {
                if let Some(routing) = &mut self.routing {
                    routing.reserved(*relay_peer_id);
                }
                self.diagnostic("p2p-relay-reserved", "reservation-active-or-renewed");
            }
            routing::ClientEvent::Dcutr(event) => self.diagnostic(
                "p2p-hole-punch",
                if event.result.is_ok() {
                    "success"
                } else {
                    "failed-using-existing-route"
                },
            ),
            routing::ClientEvent::Nat(libp2p::autonat::v1::Event::StatusChanged {
                new, ..
            }) => self.diagnostic(
                "p2p-nat",
                match new {
                    libp2p::autonat::v1::NatStatus::Public(_) => "public",
                    libp2p::autonat::v1::NatStatus::Private => "private",
                    libp2p::autonat::v1::NatStatus::Unknown => "unknown",
                },
            ),
            routing::ClientEvent::Upnp(event) => self.diagnostic(
                "p2p-upnp",
                match event {
                    libp2p::upnp::Event::NewExternalAddr { .. } => "mapped",
                    libp2p::upnp::Event::ExpiredExternalAddr { .. } => "expired",
                    _ => "unavailable-or-non-public",
                },
            ),
            _ => {}
        }
        let Some(routing) = &mut self.routing else {
            return;
        };
        match event {
            routing::ClientEvent::Identify(libp2p::identify::Event::Received {
                peer_id,
                info,
                ..
            }) => {
                let Some(internet) = self.swarm.behaviour_mut().internet.as_mut() else {
                    return;
                };
                if routing.seed(&peer_id)
                    || self
                        .groups
                        .values()
                        .any(|group| group.presence.contains_key(&peer_id))
                {
                    for address in info.listen_addrs.into_iter().take(8) {
                        internet.kad.add_address(&peer_id, address);
                    }
                    let _ = internet.kad.bootstrap();
                }
            }
            routing::ClientEvent::Nat(libp2p::autonat::v1::Event::StatusChanged {
                new: libp2p::autonat::v1::NatStatus::Public(address),
                ..
            }) => {
                self.reachability_confirmed = routing.settings.can_host();
                self.swarm.add_external_address(address);
                self.directory_sync.notify_one();
                if let Some(internet) = self.swarm.behaviour_mut().internet.as_mut() {
                    internet.kad.set_mode(Some(if routing.settings.can_host() {
                        kad::Mode::Server
                    } else {
                        kad::Mode::Client
                    }));
                }
            }
            routing::ClientEvent::Nat(libp2p::autonat::v1::Event::StatusChanged {
                old, ..
            }) => {
                self.reachability_confirmed = false;
                if let libp2p::autonat::v1::NatStatus::Public(address) = old {
                    self.swarm.remove_external_address(&address);
                }
                if let Some(internet) = self.swarm.behaviour_mut().internet.as_mut() {
                    internet.kad.set_mode(Some(
                        if routing.settings.can_host() && routing.settings.is_local() {
                            kad::Mode::Server
                        } else {
                            kad::Mode::Client
                        },
                    ));
                }
            }
            routing::ClientEvent::Kad(kad::Event::InboundRequest { request }) => {
                use kad::store::RecordStore as _;
                if let Some(client) = self.swarm.behaviour_mut().internet.as_mut() {
                    match request {
                        kad::InboundRequest::PutRecord {
                            source,
                            record: Some(record),
                            ..
                        } if routing.accepts_record(source, &record) => {
                            let _ = client.kad.store_mut().put(record);
                        }
                        kad::InboundRequest::AddProvider {
                            record: Some(record),
                        } if self
                            .groups
                            .values()
                            .filter_map(|group| group.invite.as_ref())
                            .any(|invite| record.key.as_ref() == invite.discovery()) =>
                        {
                            let _ = client.kad.store_mut().add_provider(record);
                        }
                        _ => {}
                    }
                }
            }
            routing::ClientEvent::Upnp(libp2p::upnp::Event::NewExternalAddr { .. }) => {
                self.directory_sync.notify_one();
                if let Some(client) = self.swarm.behaviour_mut().internet.as_mut() {
                    client.kad.set_mode(Some(kad::Mode::Server));
                }
            }
            routing::ClientEvent::Kad(kad::Event::OutboundQueryProgressed {
                id,
                result,
                step,
                ..
            }) => match result {
                kad::QueryResult::GetProviders(Ok(kad::GetProvidersOk::FoundProviders {
                    providers,
                    ..
                })) => {
                    let local = *self.swarm.local_peer_id();
                    let connected: std::collections::HashSet<_> = self
                        .connections
                        .values()
                        .filter_map(|(peer, _)| (!routing.seed(peer)).then_some(*peer))
                        .collect();
                    let available = 6_usize.saturating_sub(connected.len() + routing.pending());
                    if let Some(internet) = self.swarm.behaviour_mut().internet.as_mut() {
                        for peer in providers
                            .into_iter()
                            .filter(|peer| *peer != local && !connected.contains(peer))
                            .take(available)
                        {
                            routing.lookup(&mut internet.kad, peer);
                        }
                    }
                }
                kad::QueryResult::GetRecord(result) => {
                    if let Some(contact) = routing.record(id, result, step.last)
                        && let Some(peer) = routing.dial(&mut self.swarm, &contact)
                    {
                        self.social.remember_contact(peer, contact);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    pub fn new(
        room: String,
        name: String,
        discovery: bool,
        listen: Multiaddr,
        peers: Vec<Multiaddr>,
        profile: Option<&Path>,
    ) -> Result<(Self, Handle), ErrorBox> {
        Self::with_internet(room, name, discovery, listen, peers, profile, None)
    }

    pub fn with_internet(
        room: String,
        name: String,
        discovery: bool,
        listen: Multiaddr,
        peers: Vec<Multiaddr>,
        profile: Option<&Path>,
        mut settings: Option<routing::Settings>,
    ) -> Result<(Self, Handle), ErrorBox> {
        if let Some(settings) = &mut settings {
            settings.allow_loopback(&listen);
        }
        let (social, identity) = social::Store::open(profile, name)?;
        let directory = directory::Directory::load(
            profile,
            settings
                .as_ref()
                .is_some_and(|settings| settings.is_local()),
        );
        let routing = settings
            .as_ref()
            .map(|settings| routing::Routing::new(settings.clone(), identity.clone()));
        let mut swarm = libp2p::SwarmBuilder::with_existing_identity(identity.clone())
            .with_tokio()
            .with_other_transport(routing::network_transport)?
            .with_relay_client(noise::Config::new, yamux::Config::default)?
            .with_behaviour(|key, relay| {
                let config = gossipsub::ConfigBuilder::default()
                    .validation_mode(gossipsub::ValidationMode::Strict)
                    .max_transmit_size(wire::MAX_PACKET)
                    .build()
                    .map_err(io::Error::other)?;
                let gossip = gossipsub::Behaviour::new(
                    gossipsub::MessageAuthenticity::Signed(key.clone()),
                    config,
                )?;
                let discovery = discovery
                    .then(|| {
                        mdns::tokio::Behaviour::new(
                            mdns::Config::default(),
                            key.public().to_peer_id(),
                        )
                    })
                    .transpose()?
                    .into();
                Ok(Behaviour {
                    gossip,
                    discovery,
                    internet: settings
                        .as_ref()
                        .map(|settings| routing::Client::new(key, relay, settings))
                        .into(),
                    social: social_net::behaviour(),
                    #[cfg(feature = "native-media")]
                    native: libp2p_stream::Behaviour::new(),
                })
            })?
            .with_swarm_config(|config| {
                config.with_idle_connection_timeout(Duration::from_secs(60))
            })
            .build();
        let group = Group::new(GroupInfo {
            code: room.clone(),
            name: room.clone(),
        });
        swarm.behaviour_mut().gossip.subscribe(&group.topic)?;
        let mut groups = BTreeMap::from([(room.clone(), group)]);
        if routing.is_some() {
            for invite in social.internet_groups().take(MAX_GROUPS - 1) {
                let group = Group::internet(invite);
                swarm.behaviour_mut().gossip.subscribe(&group.topic)?;
                groups.insert(group.info.code.clone(), group);
            }
        }
        let listener = swarm.listen_on(listen.clone())?;
        let mut listen_routes = HashMap::from([(listener, listen.clone())]);
        if routing.is_some() {
            use libp2p::multiaddr::Protocol;
            if let Some(ip @ (Protocol::Ip4(_) | Protocol::Ip6(_))) = listen.iter().next() {
                let tcp: Multiaddr = [ip.clone(), Protocol::Tcp(0)].into_iter().collect();
                if let Ok(listener) = swarm.listen_on(tcp.clone()) {
                    listen_routes.insert(listener, tcp);
                }
                if matches!(ip, Protocol::Ip4(address) if address.is_unspecified()) {
                    for address in ["/ip6/::/udp/0/quic-v1", "/ip6/::/tcp/0"] {
                        let address: Multiaddr = address.parse()?;
                        if let Ok(listener) = swarm.listen_on(address.clone()) {
                            listen_routes.insert(listener, address);
                        }
                    }
                }
            }
        }
        for address in peers {
            swarm.dial(address)?;
        }
        let local = Member {
            id: swarm.local_peer_id().to_string(),
            name: social.profile().card.name.clone(),
        };
        let (handle, commands) = mpsc::channel(32);
        Ok((
            Self {
                swarm,
                social,
                direct_calls: BTreeMap::new(),
                pending_social: HashMap::new(),
                pending_history: HashMap::new(),
                history_deliveries: HashMap::new(),
                commands,
                groups,
                default_group: room,
                internet_only: false,
                local,
                discovery,
                routing,
                connections: HashMap::new(),
                listener,
                listen_routes,
                restart_listeners: Vec::new(),
                diagnostics: None,
                network_events: None,
                network_ports: None,
                connected_since: HashMap::new(),
                started: Instant::now(),
                reachability_confirmed: false,
                directory,
                directory_sync: std::sync::Arc::new(tokio::sync::Notify::new()),
                identity,
                addresses: Vec::new(),
            },
            handle,
        ))
    }

    #[cfg(feature = "native-media")]
    pub fn native_streams(&self) -> libp2p_stream::Control {
        self.swarm.behaviour().native.new_control()
    }

    #[cfg(feature = "native-media")]
    pub fn native_identity(&self) -> libp2p::identity::Keypair {
        self.identity.clone()
    }

    pub async fn run(mut self) -> Result<(), ErrorBox> {
        self.diagnostic("p2p-started", "network-engine-started");
        if let Some(routing) = &self.routing {
            self.diagnostic(
                "p2p-discovery",
                if routing.settings.is_empty() {
                    "no-public-bootstrap; invite-routes-required"
                } else {
                    "public-bootstrap-configured"
                },
            );
            if !routing.settings.is_local() {
                let (ports, receiver) = tokio::sync::watch::channel(Vec::new());
                let (events, network_events) = mpsc::channel(32);
                tokio::spawn(port_mapping::run(
                    receiver,
                    events,
                    routing.settings.port_mapping(),
                ));
                self.network_ports = Some(ports);
                self.network_events = Some(network_events);
            }
        }
        if let Some(routing) = &self.routing {
            for contact in self.social.internet_contacts() {
                routing.dial(&mut self.swarm, &contact);
            }
        }
        let mut discovery = time::interval(Duration::from_secs(5));
        discovery.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut heartbeat = time::interval(HEARTBEAT);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut call_heartbeat = time::interval(Duration::from_secs(3));
        call_heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                event = async { match &mut self.network_events { Some(events) => events.recv().await, None => std::future::pending().await } } => {
                    if let Some(event) = event { self.network_event(event); }
                    else { self.network_events = None; }
                },
                _ = discovery.tick(), if self.routing.is_some() => self.discover_internet(),
                _ = heartbeat.tick() => {
                    for group in self.groups.values_mut() {
                        group.expire_presence();
                        Self::announce(&mut self.swarm, group, &self.local.name);
                    }
                }
                _ = call_heartbeat.tick() => {
                    self.direct_heartbeat();
                    self.sync_room_members();
                    for group in self.groups.values_mut() {
                        if let Some(event) = group.call.heartbeat(&self.local.name) {
                            let _ = Self::publish(&mut self.swarm, group, &Packet::Media { event });
                        }
                    }
                }
                command = self.commands.recv() => match command {
                    Some(Command::Snapshot(conversation, reply)) => {
                        let _ = reply.send(self.snapshot(conversation));
                    }
                    Some(Command::Send(conversation, content, reply)) => {
                        let _ = reply.send(self.send(conversation, content));
                    }
                    Some(Command::AddChannel(group, channel, reply)) => {
                        let _ = reply.send(self.add_channel(&group, channel));
                    }
                    Some(Command::AddGroup(info, reply)) => {
                        let _ = reply.send(self.add_group(info));
                    }
                    Some(Command::JoinInternet(invite, reply)) => {
                        let _ = reply.send(self.join_internet(invite));
                    }
                    Some(Command::LeaveGroup(code, reply)) => { let _ = reply.send(self.leave_group(&code)); }
                    Some(Command::CopyInvite(code, reply)) => {
                        let _ = reply.send(self.copy_invite(&code));
                    }
                    Some(Command::GroupInvite(code, reply)) => {
                        let _ = reply.send(self.groups.get(&code).and_then(|group| group.invite.clone()));
                    }
                    Some(Command::UpdateBootstrap(settings)) => {
                        if let (Some(routing), Some(client)) = (&mut self.routing, self.swarm.behaviour_mut().internet.as_mut()) {
                            routing.add_seeds(settings, client);
                        }
                    }
                    Some(Command::DirectoryView(reply)) => { self.refresh_directory(); let _=reply.send(self.directory.view()); }
                    Some(Command::IncomingCalls(reply)) => { let _=reply.send(self.incoming_calls()); }
                    Some(Command::DirectorySync(reply)) => { self.refresh_directory(); let _=reply.send((self.directory.config().clone(),self.directory.document(16))); }
                    Some(Command::ConfigureDirectory(config,reply)) => {
                        let result=self.directory.configure(config).map_err(|_|RoomError::Social("Use catálogos HTTPS públicos ou HTTP em 127.0.0.1, sem senhas ou parâmetros."));
                        if result.is_ok() { self.refresh_directory(); self.directory_sync.notify_one(); }
                        let _=reply.send(result);
                    }
                    Some(Command::MergeDirectory {source,document,status}) => {
                        if self.directory.config().sources.iter().any(|item|item.enabled && item.url==source) {
                            let count=document.nodes.len();
                            if self.directory.merge(document) { self.directory_sync.notify_one(); }
                            self.diagnostic("p2p-catalog-sync",&format!("provider={}; received_nodes={count}; result={status}",if source==directory::DEFAULT_URL {"code-run"}else{"configured"}));
                            self.directory.result(source,status,count);
                            self.refresh_directory();
                        }
                    }
                    Some(Command::SocialView(peer, reply)) => {
                        let _ = reply.send(self.social_view(peer));
                    }
                    Some(Command::SaveProfile(profile, reply)) => {
                        let _ = reply.send(self.save_profile(profile));
                    }
                    Some(Command::SocialAction(action, reply)) => self.social_action(action, reply),
                    Some(Command::Call(request, reply)) => {
                        let _ = reply.send(self.call(request));
                    }
                    None => return Ok(()),
                },
                event = self.swarm.select_next_some() => self.on_event(event)?,
            }
        }
    }

    fn on_event(&mut self, event: SwarmEvent<BehaviourEvent>) -> Result<(), ErrorBox> {
        match event {
            SwarmEvent::Behaviour(BehaviourEvent::Social(event)) => self.on_social_event(event),
            SwarmEvent::ConnectionEstablished {
                peer_id,
                connection_id,
                endpoint,
                num_established,
                ..
            } => {
                self.connected_since.insert(connection_id, Instant::now());
                self.diagnostic(
                    "p2p-connected",
                    &format!(
                        "route={}; transport={}; elapsed_since_start_ms={}",
                        if endpoint.is_relayed() {
                            "relay"
                        } else {
                            "direct"
                        },
                        transport(endpoint.get_remote_address()),
                        self.started.elapsed().as_millis()
                    ),
                );
                if let Some(routing) = &mut self.routing {
                    routing.entry_attempts_succeeded(peer_id);
                }
                if self.routing.is_some() {
                    self.connections
                        .insert(connection_id, (peer_id, endpoint.is_relayed()));
                    if !endpoint.is_relayed() {
                        let circuits: Vec<_> = self
                            .connections
                            .iter()
                            .filter_map(|(id, (peer, relayed))| {
                                (*peer == peer_id && *relayed).then_some(*id)
                            })
                            .collect();
                        for circuit in circuits {
                            self.swarm.close_connection(circuit);
                        }
                    }
                }
                if num_established.get() == 1
                    && !self
                        .routing
                        .as_ref()
                        .is_some_and(|routing| routing.seed(&peer_id))
                {
                    self.share_profile(peer_id, true);
                }
            }
            SwarmEvent::ConnectionClosed {
                connection_id,
                peer_id,
                num_established,
                ..
            } => {
                if num_established == 0 {
                    self.forget_history_peer(peer_id);
                }
                let lifetime = self
                    .connected_since
                    .remove(&connection_id)
                    .map_or(0, |at| at.elapsed().as_millis());
                self.diagnostic(
                    "p2p-disconnected",
                    &format!("connection_lifetime_ms={lifetime}"),
                );
                self.connections.remove(&connection_id);
            }
            SwarmEvent::NewListenAddr { address, .. } => {
                let Ok(address) = address.with_p2p(*self.swarm.local_peer_id()) else {
                    return Ok(());
                };
                println!("Endereço P2P: {address}");
                if self.routing.as_ref().is_some_and(|routing| {
                    routing.settings.is_local() || routing.public_address(&address)
                }) {
                    self.swarm.add_external_address(address.clone());
                }
                self.addresses.push(address);
                self.directory_sync.notify_one();
                self.update_network_ports();
                self.diagnostic("p2p-listener", "new-local-route");
            }
            SwarmEvent::ExpiredListenAddr { address, .. } => {
                let Ok(address) = address.with_p2p(*self.swarm.local_peer_id()) else {
                    return Ok(());
                };
                self.addresses.retain(|current| current != &address);
                self.directory_sync.notify_one();
                self.swarm.remove_external_address(&address);
                self.update_network_ports();
                self.diagnostic("p2p-listener-expired", "local-route-removed");
            }
            SwarmEvent::ListenerClosed {
                listener_id,
                reason,
                ..
            } => {
                if self
                    .routing
                    .as_mut()
                    .is_some_and(|routing| routing.forget_listener(listener_id))
                {
                    self.diagnostic("p2p-relay-lost", "retry-with-backoff-or-alternate-relay");
                    return Ok(());
                }
                if self.routing.is_some()
                    && let Some(address) = self.listen_routes.remove(&listener_id)
                {
                    self.restart_listeners
                        .push((address, Instant::now() + Duration::from_secs(2)));
                    self.diagnostic("p2p-listener-closed", "restart-scheduled");
                    return Ok(());
                }
                if listener_id != self.listener {
                    return Ok(());
                }
                reason?;
                return Err(io::Error::other("A porta UDP do Lira foi fechada.").into());
            }
            SwarmEvent::ListenerError { error, .. } => eprintln!("Falha na escuta P2P: {error}"),
            SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
                if let libp2p::swarm::DialError::Denied { cause } = &error {
                    self.diagnostic(
                        "p2p-policy-reason",
                        &cause
                            .source()
                            .map_or_else(|| cause.to_string(), ToString::to_string),
                    );
                }
                self.diagnostic(
                    "p2p-dial-failed",
                    match &error {
                        libp2p::swarm::DialError::Transport(_) => "transport-or-timeout",
                        libp2p::swarm::DialError::NoAddresses => "no-addresses",
                        libp2p::swarm::DialError::WrongPeerId { .. } => "identity-mismatch",
                        libp2p::swarm::DialError::Denied { .. } => "policy-denied",
                        _ => "dial-unavailable",
                    },
                );
                if let Some(peer) = peer_id
                    && let Some(routing) = &mut self.routing
                    && !routing.seed(&peer)
                    && let Some(internet) = self.swarm.behaviour_mut().internet.as_mut()
                {
                    routing.lookup(&mut internet.kad, peer);
                }
                eprintln!("Falha ao conectar a um par: {error}");
            }
            SwarmEvent::Behaviour(BehaviourEvent::Discovery(mdns::Event::Discovered(peers))) => {
                for (id, address) in peers {
                    if &id != self.swarm.local_peer_id() && wire::quic_peer(&address) == Some(id) {
                        let options = DialOpts::peer_id(id).addresses(vec![address]).build();
                        let _ = self.swarm.dial(options);
                    }
                }
            }
            SwarmEvent::Behaviour(BehaviourEvent::Gossip(gossipsub::Event::Subscribed {
                topic,
                peer_id,
            })) => {
                let catalog = self.directory.document(4);
                let code = self
                    .groups
                    .values()
                    .find(|group| group.topic.hash() == topic)
                    .map(|group| group.info.code.clone());
                if let Some(code) = code {
                    self.send_room_state(peer_id, &code);
                    let group = &self.groups[&code];
                    Self::announce(&mut self.swarm, group, &self.local.name);
                    if group.invite.is_some() {
                        let _ = Self::publish(
                            &mut self.swarm,
                            group,
                            &Packet::Catalog { document: catalog },
                        );
                    }
                    // Exchange durable recovery hints as soon as a new member
                    // subscribes, before the next periodic discovery tick.
                    if group.invite.is_some()
                        && let Some(routing) = &self.routing
                    {
                        let mut addresses = self.addresses.clone();
                        addresses.extend(self.swarm.external_addresses().filter_map(|address| {
                            address.clone().with_p2p(*self.swarm.local_peer_id()).ok()
                        }));
                        if let Some(contact) = routing.entry(&group.info.code, addresses) {
                            let _ =
                                Self::publish(&mut self.swarm, group, &Packet::Routes { contact });
                        }
                    }
                }
            }
            SwarmEvent::Behaviour(BehaviourEvent::Gossip(gossipsub::Event::Message {
                message,
                ..
            })) => {
                if let Some(author) = message.source
                    && &author != self.swarm.local_peer_id()
                    && let Some(group) = self
                        .groups
                        .values_mut()
                        .find(|group| group.topic.hash() == message.topic)
                    && let Some(packet) = group.read(&author, &message.data)
                {
                    group.was_online = true;
                    let history_group = match &packet {
                        Packet::Presence {
                            name,
                            has_history: true,
                        } if wire::nickname(name).is_ok() => Some(group.info.code.clone()),
                        _ => None,
                    };
                    match packet {
                        Packet::Catalog { document } => {
                            if group.invite.is_some() {
                                if self.directory.merge(document) {
                                    self.directory_sync.notify_one();
                                }
                                self.refresh_directory();
                            }
                        }
                        Packet::Routes { contact } => {
                            let code = group.info.code.clone();
                            if group.invite.is_some()
                                && contact
                                    .entry(&code, true)
                                    .is_some_and(|(peer, _)| peer == author)
                            {
                                if let Some(invite) = &mut group.invite {
                                    let updated = invite.with_entry(contact.clone());
                                    if updated.link() != invite.link() {
                                        let _ = self.social.remember_group(&updated);
                                        *invite = updated;
                                    }
                                }
                                if let Some(routing) = &mut self.routing {
                                    routing.connect_entry(&mut self.swarm, &contact, &code);
                                    if let Some(client) =
                                        self.swarm.behaviour_mut().internet.as_mut()
                                    {
                                        routing.participant_relay(&contact, &code, client);
                                    }
                                }
                            }
                        }
                        Packet::Media { event } => {
                            if group
                                .call
                                .receive(self.swarm.local_peer_id(), author, event)
                                && let Some(event) = group.call.presence(&self.local.name)
                            {
                                let _ =
                                    Self::publish(&mut self.swarm, group, &Packet::Media { event });
                            }
                        }
                        packet => Self::receive(group, author, packet),
                    }
                    if let Some(code) = history_group {
                        self.sync_group_history(author, &code);
                    }
                }
            }
            SwarmEvent::Behaviour(BehaviourEvent::Internet(event)) => self.on_internet(event),
            _ => {}
        }
        Ok(())
    }

    fn call(&mut self, request: call::Request) -> Result<call::View, RoomError> {
        if let Some(id) = request.group.strip_prefix("dm/") {
            let peer = id
                .parse()
                .map_err(|_| RoomError::Social("Usuário inválido."))?;
            return self.direct_call(peer, request);
        }
        let group = self
            .groups
            .get_mut(&request.group)
            .ok_or(RoomError::UnknownGroup)?;
        if matches!(
            request.action,
            call::Action::Join | call::Action::JoinNative { .. }
        ) && let Some(channel) = &request.channel
            && !group.channels.contains_key(channel)
        {
            return Err(RoomError::UnknownChannel);
        }
        let (view, event) = group
            .call
            .update(&self.local.name, request)
            .map_err(RoomError::Call)?;
        if let Some(event) = event {
            let signaling = matches!(event, call::Event::Signal { .. });
            let packet = Packet::Media { event };
            let sent = Self::publish(&mut self.swarm, group, &packet);
            let code = group.info.code.clone();
            let peers: Vec<_> = group.presence.keys().take(128).copied().collect();
            let mut direct = false;
            for peer in peers {
                direct |= self.send_room_packet(peer, &code, &packet);
            }
            if signaling && !matches!(sent, Ok(true)) && !direct {
                return Err(RoomError::Unavailable);
            }
        }
        Ok(view)
    }

    fn add_group(&mut self, info: GroupInfo) -> Result<(), RoomError> {
        if self.internet_only {
            return Err(RoomError::Social(
                "Entre no grupo com um convite de internet.",
            ));
        }
        if self.groups.contains_key(&info.code) {
            return Ok(());
        }
        if self.groups.len() >= MAX_GROUPS {
            return Err(RoomError::GroupLimit);
        }
        let group = Group::new(info);
        self.swarm
            .behaviour_mut()
            .gossip
            .subscribe(&group.topic)
            .map_err(|error| {
                eprintln!("Falha ao inscrever no grupo: {error}");
                RoomError::Unavailable
            })?;
        Self::announce(&mut self.swarm, &group, &self.local.name);
        self.groups.insert(group.info.code.clone(), group);
        Ok(())
    }

    fn add_channel(&mut self, code: &str, channel: String) -> Result<(), RoomError> {
        let group = self.groups.get_mut(code).ok_or(RoomError::UnknownGroup)?;
        group.add_channel(channel)?;
        Self::announce_channels(&mut self.swarm, group);
        Ok(())
    }

    fn announce_channels(swarm: &mut Swarm<Behaviour>, group: &Group) {
        if group.channels.len() > 1 {
            let channels = group.channels.keys().cloned().collect();
            let _ = Self::publish(swarm, group, &Packet::Channels { channels });
        }
    }

    fn announce(swarm: &mut Swarm<Behaviour>, group: &Group, name: &str) {
        let packet = Packet::Presence {
            name: name.to_owned(),
            has_history: group.has_history(),
        };
        if let Err(error) = Self::publish(swarm, group, &packet) {
            eprintln!("Falha ao anunciar presença: {error}");
        }
        Self::announce_channels(swarm, group);
    }

    fn receive(group: &mut Group, author: PeerId, packet: Packet) {
        let (name, message) = match packet {
            Packet::Presence { name, .. } => (name, None),
            Packet::Media { .. }
            | Packet::Routes { .. }
            | Packet::Catalog { .. }
            | Packet::HistoryRequest { .. } => return,
            Packet::Channels { channels } => {
                for code in channels.into_iter().take(MAX_CHANNELS) {
                    if let Ok(channel) = wire::channel_code(&code) {
                        let _ = group.add_channel(channel);
                    }
                }
                return;
            }
            Packet::Chat {
                name,
                content,
                proof,
            } => (name, Some((GENERAL.into(), content, proof))),
            Packet::ChannelChat {
                channel,
                name,
                content,
                proof,
            } => (name, Some((channel, content, proof))),
        };
        let Ok(name) = wire::nickname(&name) else {
            return;
        };
        group.expire_presence();
        if group.invite.is_none()
            && group.presence.len() >= MAX_MEMBERS
            && !group.presence.contains_key(&author)
        {
            return;
        }
        let member = Member {
            id: author.to_string(),
            name,
        };
        group.presence.insert(
            author,
            Presence {
                member: member.clone(),
                seen: Instant::now(),
            },
        );
        if let Some((code, mut content, proof)) = message
            && content.validate().is_ok()
            && let Ok(channel) = wire::channel_code(&code)
            && proof.as_ref().is_none_or(|proof| {
                proof.author(&group.info.code, &channel, &member.name, &content) == Some(author)
            })
            && group.add_channel(channel.clone()).is_ok()
            && let Some(history) = group.channels.get_mut(&channel)
        {
            history.record(member, content, proof, false);
        }
    }

    fn send(
        &mut self,
        conversation: Conversation,
        mut content: wire::Content,
    ) -> Result<(), RoomError> {
        content.validate().map_err(RoomError::Social)?;
        let group = self
            .groups
            .get_mut(conversation.group.as_deref().unwrap_or(&self.default_group))
            .ok_or(RoomError::UnknownGroup)?;
        let channel = conversation.channel.unwrap_or_else(|| GENERAL.into());
        if !group.channels.contains_key(&channel) {
            return Err(RoomError::UnknownChannel);
        }
        let name = self.local.name.clone();
        let proof = group
            .invite
            .as_ref()
            .map(|_| {
                wire::ChatProof::sign(&self.identity, &group.info.code, &channel, &name, &content)
            })
            .transpose()
            .map_err(|error| {
                eprintln!("Falha ao assinar mensagem: {error}");
                RoomError::Unavailable
            })?;
        let packet = if channel == GENERAL {
            Packet::Chat {
                name,
                content: content.clone(),
                proof: proof.clone(),
            }
        } else {
            Packet::ChannelChat {
                channel: channel.clone(),
                name,
                content: content.clone(),
                proof: proof.clone(),
            }
        };
        match Self::publish(&mut self.swarm, group, &packet) {
            Ok(has_peers) => {
                if let Some(history) = group.channels.get_mut(&channel) {
                    history.record(self.local.clone(), content, proof, !has_peers);
                }
                Ok(())
            }
            Err(error) => {
                eprintln!("Falha ao publicar mensagem: {error}");
                Err(RoomError::Unavailable)
            }
        }
    }

    fn publish(
        swarm: &mut Swarm<Behaviour>,
        group: &Group,
        packet: &Packet,
    ) -> Result<bool, ErrorBox> {
        let data = serde_json::to_vec(packet)?;
        let data = match &group.invite {
            Some(invite) => invite.seal(swarm.local_peer_id(), &data)?,
            None => data,
        };
        match swarm
            .behaviour_mut()
            .gossip
            .publish(group.topic.clone(), data)
        {
            Ok(_) => Ok(true),
            Err(gossipsub::PublishError::NoPeersSubscribedToTopic) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn incoming_calls(&mut self) -> Vec<CallNotice> {
        let mut notices = Vec::new();
        for group in self.groups.values_mut() {
            if group.call.has_local() {
                continue;
            }
            for member in group.call.roster(&self.local.id, &self.local.name) {
                if member.id == self.local.id {
                    continue;
                }
                notices.push(CallNotice {
                    key: format!("group:{}:{}:{}", group.info.code, member.id, member.session),
                    group: group.info.code.clone(),
                    room: group.info.name.clone(),
                    caller: member.name,
                    private: false,
                });
            }
        }
        for (peer, call) in &mut self.direct_calls {
            if call.has_local() {
                continue;
            }
            let Some(contact) = self
                .social
                .contact(peer)
                .filter(|contact| contact.relationship == social::Relationship::Friend)
            else {
                continue;
            };
            for member in call.roster(&self.local.id, &self.local.name) {
                if member.id == self.local.id {
                    continue;
                }
                notices.push(CallNotice {
                    key: format!("private:{peer}:{}", member.session),
                    group: format!("dm/{peer}"),
                    room: contact.card.name.clone(),
                    caller: member.name,
                    private: true,
                });
            }
        }
        notices.truncate(64);
        notices
    }

    fn snapshot(&mut self, conversation: Conversation) -> Snapshot {
        let room = conversation
            .group
            .filter(|code| self.groups.contains_key(code))
            .unwrap_or_else(|| self.default_group.clone());
        let internet_status = self
            .groups
            .get(&room)
            .filter(|group| group.invite.is_some())
            .map(|group| {
                let routes: Vec<_> = self
                    .connections
                    .values()
                    .filter(|(peer, _)| group.presence.contains_key(peer))
                    .collect();
                if routes.iter().any(|(_, relayed)| !relayed) {
                    "Conectado diretamente"
                } else if !routes.is_empty() {
                    "Conectado via relay"
                } else if group.was_online {
                    "Reconectando"
                } else if self.reachability_confirmed
                    && self.routing.as_ref().is_some_and(|routing| {
                        self.swarm
                            .external_addresses()
                            .any(|address| routing.public_address(address))
                    })
                {
                    "Pronto para receber participantes pelo convite"
                } else if self
                    .routing
                    .as_ref()
                    .is_some_and(|routing| routing.settings.is_empty())
                {
                    "Aguardando pelo convite · acesso externo não confirmado"
                } else {
                    "Buscando participantes"
                }
            });
        let (members, messages, channels, channel, call_members) = self
            .groups
            .get_mut(&room)
            .map(|group| {
                group.expire_presence();
                let channel = conversation
                    .channel
                    .filter(|channel| group.channels.contains_key(channel))
                    .unwrap_or_else(|| GENERAL.into());
                let messages = group
                    .channels
                    .get(&channel)
                    .map(|history| history.messages.clone())
                    .unwrap_or_default();
                (
                    group
                        .presence
                        .values()
                        .map(|presence| presence.member.clone())
                        .collect(),
                    messages,
                    group.channels.keys().cloned().collect(),
                    channel,
                    group.call.roster(&self.local.id, &self.local.name),
                )
            })
            .unwrap_or_default();
        Snapshot {
            room,
            channel,
            channels,
            call_members,
            groups: self
                .groups
                .values()
                .map(|group| group.info.clone())
                .collect(),
            local: self.local.clone(),
            addresses: self.addresses.iter().map(ToString::to_string).collect(),
            discovery: self.discovery,
            internet_enabled: self.routing.is_some(),
            internet_status,
            members,
            messages,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    async fn snapshot(handle: &Handle) -> Snapshot {
        snapshot_for(handle, None).await
    }

    async fn snapshot_for(handle: &Handle, code: Option<&str>) -> Snapshot {
        let (reply, result) = oneshot::channel();
        handle
            .send(Command::Snapshot(
                Conversation {
                    group: code.map(str::to_owned),
                    channel: None,
                },
                reply,
            ))
            .await
            .unwrap();
        result.await.unwrap()
    }

    async fn add_group(handle: &Handle, code: &str) {
        let (reply, result) = oneshot::channel();
        handle
            .send(Command::AddGroup(
                GroupInfo {
                    code: code.into(),
                    name: code.into(),
                },
                reply,
            ))
            .await
            .unwrap();
        assert!(result.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn incoming_call_notices_track_sessions_and_exclude_answered_calls_and_non_contacts() {
        let (mut node, _) = Node::new(
            "alerts".into(),
            "Mika".into(),
            false,
            "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
            vec![],
            None,
        )
        .unwrap();
        let local = *node.swarm.local_peer_id();
        let remote = PeerId::random();
        let presence = |session: &str, active: bool| call::Event::Presence {
            session: session.into(),
            name: "Nara".into(),
            active,
            channel: "geral".into(),
            sharing: false,
            screen_audio: false,
            native: true,
            h264: false,
            interframe: false,
            svc: false,
        };
        let first = "a".repeat(32);
        let second = "b".repeat(32);
        node.groups
            .get_mut("alerts")
            .unwrap()
            .call
            .receive(&local, remote, presence(&first, true));
        let initial = node.incoming_calls();
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].caller, "Nara");
        assert_eq!(node.incoming_calls()[0].key, initial[0].key);
        node.groups.get_mut("alerts").unwrap().call.receive(
            &local,
            remote,
            presence(&first, false),
        );
        assert!(node.incoming_calls().is_empty());
        node.groups.get_mut("alerts").unwrap().call.receive(
            &local,
            remote,
            presence(&second, true),
        );
        assert_ne!(node.incoming_calls()[0].key, initial[0].key);
        node.call(call::Request {
            group: "alerts".into(),
            session: "c".repeat(32),
            channel: None,
            action: call::Action::JoinNative {
                h264: false,
                interframe: false,
                svc: false,
            },
        })
        .unwrap();
        assert!(node.incoming_calls().is_empty());
        let mut unknown = call::Call::default();
        unknown.receive(&local, remote, presence(&first, true));
        node.direct_calls.insert(remote, unknown);
        assert!(node.incoming_calls().is_empty());
    }

    #[tokio::test]
    async fn network_change_removes_old_external_routes_and_restarts_a_closed_listener() {
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let collected = events.clone();
        let (mut node, _handle) = Node::with_internet(
            "test".into(),
            "test".into(),
            false,
            "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
            vec![],
            None,
            Some(routing::Settings::default()),
        )
        .unwrap();
        node = node.with_diagnostics(move |event, _| {
            collected.lock().unwrap().push(event.to_owned());
        });
        let stale: Multiaddr = "/ip4/8.8.8.8/tcp/4001".parse().unwrap();
        node.swarm.add_external_address(stale);
        node.network_event(port_mapping::Event::NetworkChanged);
        assert_eq!(node.swarm.external_addresses().count(), 0);
        let listener = node.listener;
        let address = node.listen_routes[&listener].clone();
        node.on_event(SwarmEvent::ListenerClosed {
            listener_id: listener,
            addresses: vec![],
            reason: Err(io::Error::new(io::ErrorKind::ConnectionAborted, "test")),
        })
        .unwrap();
        assert_eq!(node.restart_listeners.len(), 1);
        node.restart_listeners[0].1 = Instant::now();
        node.restart_listeners();
        assert!(node.restart_listeners.is_empty());
        assert!(node.listen_routes.values().any(|route| *route == address));
        let events = events.lock().unwrap();
        assert!(events.iter().any(|event| event == "p2p-network-changed"));
        assert!(events.iter().any(|event| event == "p2p-listener-restarted"));
    }

    #[tokio::test]
    async fn forced_relay_clients_do_not_offer_hosting_after_a_public_nat_probe() {
        let (mut node, _) = Node::with_internet(
            "test".into(),
            "test".into(),
            false,
            "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
            vec![],
            None,
            Some(routing::Settings::default().with_relay_only()),
        )
        .unwrap();
        node.on_internet(routing::ClientEvent::Nat(
            libp2p::autonat::v1::Event::StatusChanged {
                old: libp2p::autonat::v1::NatStatus::Unknown,
                new: libp2p::autonat::v1::NatStatus::Public(
                    "/ip4/8.8.8.8/tcp/4001".parse().unwrap(),
                ),
            },
        ));
        let client = node.swarm.behaviour().internet.as_ref().unwrap();
        assert!(matches!(client.kad.mode(), kad::Mode::Client));
        assert!(!client.relay_server.is_enabled());
        assert!(!client.upnp.is_enabled());
    }

    #[tokio::test]
    async fn signed_presence_and_chat_over_quic_are_scoped_to_the_room() {
        let listen: Multiaddr = "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap();
        let (alice, alice_handle) = Node::new(
            "estudio".into(),
            "Alice".into(),
            false,
            listen.clone(),
            vec![],
            None,
        )
        .unwrap();
        let alice_task = tokio::spawn(alice.run());
        let address = time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(address) = snapshot(&alice_handle).await.addresses.first() {
                    break wire::peer_address(address).unwrap();
                }
                time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();

        let (bob, bob_handle) = Node::new(
            "estudio".into(),
            "Bob".into(),
            false,
            listen.clone(),
            vec![address.clone()],
            None,
        )
        .unwrap();
        let bob_task = tokio::spawn(bob.run());
        let (other, other_handle) = Node::new(
            "outra-sala".into(),
            "Eve".into(),
            false,
            listen,
            vec![address],
            None,
        )
        .unwrap();
        let other_task = tokio::spawn(other.run());

        time::timeout(Duration::from_secs(15), async {
            loop {
                let alice_view = snapshot(&alice_handle).await;
                let bob_view = snapshot(&bob_handle).await;
                if alice_view
                    .members
                    .iter()
                    .any(|member| member.id == bob_view.local.id)
                    && bob_view
                        .members
                        .iter()
                        .any(|member| member.id == alice_view.local.id)
                {
                    break;
                }
                time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();

        // Let the GossipSub mesh heartbeat settle before publishing chat.
        time::sleep(Duration::from_secs(1)).await;
        let (reply, result) = oneshot::channel();
        alice_handle
            .send(Command::Send(
                Conversation::default(),
                wire::Content::text("Olá, Bob!"),
                reply,
            ))
            .await
            .unwrap();
        assert!(result.await.unwrap().is_ok());

        time::timeout(Duration::from_secs(5), async {
            loop {
                let view = snapshot(&bob_handle).await;
                if let Some(message) = view.messages.front() {
                    assert_eq!(message.content.text, "Olá, Bob!");
                    assert_eq!(message.author.id, snapshot(&alice_handle).await.local.id);
                    assert!(!message.local_only);
                    break;
                }
                time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert!(snapshot(&other_handle).await.messages.is_empty());
        assert!(snapshot(&other_handle).await.members.is_empty());

        // Subscribe dynamically without leaving the startup group.
        let group = "mesa-de-jogos";
        add_group(&alice_handle, group).await;
        add_group(&other_handle, group).await;
        add_group(&other_handle, group).await;
        let alice_id = snapshot(&alice_handle).await.local.id;
        let other_id = snapshot(&other_handle).await.local.id;
        time::timeout(Duration::from_secs(20), async {
            loop {
                let alice = snapshot_for(&alice_handle, Some(group)).await;
                let eve = snapshot_for(&other_handle, Some(group)).await;
                if alice.members.iter().any(|member| member.id == other_id)
                    && eve.members.iter().any(|member| member.id == alice_id)
                {
                    assert_eq!(eve.groups.len(), 2);
                    break;
                }
                time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();

        let (reply, result) = oneshot::channel();
        alice_handle
            .send(Command::Send(
                Conversation {
                    group: Some(group.into()),
                    channel: None,
                },
                wire::Content::text("Só na mesa"),
                reply,
            ))
            .await
            .unwrap();
        assert!(result.await.unwrap().is_ok());
        time::timeout(Duration::from_secs(5), async {
            loop {
                if snapshot_for(&other_handle, Some(group))
                    .await
                    .messages
                    .iter()
                    .any(|message| message.content.text == "Só na mesa")
                {
                    break;
                }
                time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert!(snapshot(&other_handle).await.messages.is_empty());
        assert_eq!(snapshot(&bob_handle).await.messages.len(), 1);

        for (handle, task) in [
            (alice_handle, alice_task),
            (bob_handle, bob_task),
            (other_handle, other_task),
        ] {
            drop(handle);
            task.await.unwrap().unwrap();
        }
    }
}
