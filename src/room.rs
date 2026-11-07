mod social_net;

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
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
    tcp, yamux,
};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{mpsc, oneshot},
    time::{self, Instant, MissedTickBehavior},
};

use crate::{
    call,
    internet::{Invite, routing},
    social,
    wire::{self, GENERAL_CHANNEL as GENERAL, Packet},
};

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
}

#[derive(Clone, Serialize)]
pub struct GroupInfo {
    pub code: String,
    pub name: String,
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

impl History {
    fn record(&mut self, author: Member, content: wire::Content, local_only: bool) {
        if self.messages.len() == MAX_HISTORY {
            self.messages.pop_front();
        }
        self.sequence += 1;
        self.messages.push_back(Message {
            sequence: self.sequence,
            author,
            content,
            local_only,
        });
    }
}

pub struct Node {
    swarm: Swarm<Behaviour>,
    social: social::Store,
    direct_calls: BTreeMap<PeerId, call::Call>,
    pending_social: HashMap<social_net::RequestId, social_net::Pending>,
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
    #[cfg(feature = "native-media")]
    native_identity: libp2p::identity::Keypair,
}

impl Node {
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
        if self.routing.is_none() {
            return Err(RoomError::Social(
                "A conexão de internet está desativada nesta instância.",
            ));
        }
        let code = invite.group_id();
        if let Some(existing) = self.groups.get(&code) {
            return if existing
                .invite
                .as_ref()
                .is_some_and(|current| current.same_group(&invite))
            {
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
        self.discover_internet();
        Ok(())
    }

    fn discover_internet(&mut self) {
        let Some(routing) = &mut self.routing else {
            return;
        };
        routing.fill_relays(&mut self.swarm);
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
        routing.maintain(internet);
        routing.publish(&mut internet.kad, addresses);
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
    }

    fn on_internet(&mut self, event: routing::ClientEvent) {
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
                if routing.seed(&peer_id) {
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
                self.swarm.add_external_address(address);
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
        settings: Option<routing::Settings>,
    ) -> Result<(Self, Handle), ErrorBox> {
        let (social, identity) = social::Store::open(profile, name)?;
        #[cfg(feature = "native-media")]
        let native_identity = identity.clone();
        let routing = settings
            .as_ref()
            .map(|settings| routing::Routing::new(settings.clone(), identity.clone()));
        let mut swarm = libp2p::SwarmBuilder::with_existing_identity(identity)
            .with_tokio()
            .with_tcp(
                tcp::Config::default(),
                noise::Config::new,
                yamux::Config::default,
            )?
            .with_quic()
            .with_dns()?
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
        let listener = swarm.listen_on(listen)?;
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
                commands,
                groups,
                default_group: room,
                internet_only: false,
                local,
                discovery,
                routing,
                connections: HashMap::new(),
                listener,
                #[cfg(feature = "native-media")]
                native_identity,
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
        self.native_identity.clone()
    }

    pub async fn run(mut self) -> Result<(), ErrorBox> {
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
                _ = discovery.tick(), if self.routing.is_some() => self.discover_internet(),
                _ = heartbeat.tick() => {
                    for group in self.groups.values_mut() {
                        group.expire_presence();
                        Self::announce(&mut self.swarm, group, &self.local.name);
                    }
                }
                _ = call_heartbeat.tick() => {
                    self.direct_heartbeat();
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
                        let _ = reply.send(self.groups.get(&code).and_then(|group| group.invite.as_ref()).map(Invite::link));
                    }
                    Some(Command::GroupInvite(code, reply)) => {
                        let _ = reply.send(self.groups.get(&code).and_then(|group| group.invite.clone()));
                    }
                    Some(Command::UpdateBootstrap(settings)) => {
                        if let (Some(routing), Some(client)) = (&mut self.routing, self.swarm.behaviour_mut().internet.as_mut()) {
                            routing.add_seeds(settings, client);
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
            SwarmEvent::ConnectionClosed { connection_id, .. } => {
                self.connections.remove(&connection_id);
            }
            SwarmEvent::NewListenAddr { address, .. } => {
                let Ok(address) = address.with_p2p(*self.swarm.local_peer_id()) else {
                    return Ok(());
                };
                println!("Endereço P2P: {address}");
                self.addresses.push(address);
            }
            SwarmEvent::ExpiredListenAddr { address, .. } => {
                let Ok(address) = address.with_p2p(*self.swarm.local_peer_id()) else {
                    return Ok(());
                };
                self.addresses.retain(|current| current != &address);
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
                ..
            })) => {
                if let Some(group) = self
                    .groups
                    .values()
                    .find(|group| group.topic.hash() == topic)
                {
                    Self::announce(&mut self.swarm, group, &self.local.name);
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
                    match packet {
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
            call::Action::Join | call::Action::JoinNative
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
            let sent = Self::publish(&mut self.swarm, group, &Packet::Media { event });
            if signaling && !matches!(sent, Ok(true)) {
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
        };
        if let Err(error) = Self::publish(swarm, group, &packet) {
            eprintln!("Falha ao anunciar presença: {error}");
        }
        Self::announce_channels(swarm, group);
    }

    fn receive(group: &mut Group, author: PeerId, packet: Packet) {
        let (name, message) = match packet {
            Packet::Presence { name } => (name, None),
            Packet::Media { .. } => return,
            Packet::Channels { channels } => {
                for code in channels.into_iter().take(MAX_CHANNELS) {
                    if let Ok(channel) = wire::channel_code(&code) {
                        let _ = group.add_channel(channel);
                    }
                }
                return;
            }
            Packet::Chat { name, content } => (name, Some((GENERAL.into(), content))),
            Packet::ChannelChat {
                channel,
                name,
                content,
            } => (name, Some((channel, content))),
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
        if let Some((code, mut content)) = message
            && content.validate().is_ok()
            && let Ok(channel) = wire::channel_code(&code)
            && group.add_channel(channel.clone()).is_ok()
            && let Some(history) = group.channels.get_mut(&channel)
        {
            history.record(member, content, false);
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
        let packet = if channel == GENERAL {
            Packet::Chat {
                name,
                content: content.clone(),
            }
        } else {
            Packet::ChannelChat {
                channel: channel.clone(),
                name,
                content: content.clone(),
            }
        };
        match Self::publish(&mut self.swarm, group, &packet) {
            Ok(has_peers) => {
                if let Some(history) = group.channels.get_mut(&channel) {
                    history.record(self.local.clone(), content, !has_peers);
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
                if self
                    .routing
                    .as_ref()
                    .is_none_or(|routing| routing.settings.is_empty())
                {
                    "Configure os nós públicos"
                } else if routes.iter().any(|(_, relayed)| !relayed) {
                    "Conectado diretamente"
                } else if !routes.is_empty() {
                    "Conectado via relay"
                } else if group.was_online {
                    "Reconectando"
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
