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
    Multiaddr, PeerId, Swarm, gossipsub, mdns,
    multiaddr::Protocol,
    swarm::{NetworkBehaviour, SwarmEvent, dial_opts::DialOpts},
};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{mpsc, oneshot},
    time::{self, Instant, MissedTickBehavior},
};

use crate::{
    call, social,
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
    Send(Conversation, String, oneshot::Sender<Result<(), RoomError>>),
    AddChannel(String, String, oneshot::Sender<Result<(), RoomError>>),
    AddGroup(GroupInfo, oneshot::Sender<Result<(), RoomError>>),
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
    pub text: String,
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
    pub members: Vec<Member>,
    pub messages: VecDeque<Message>,
}

#[derive(NetworkBehaviour)]
struct Behaviour {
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
    fn record(&mut self, author: Member, text: String, local_only: bool) {
        if self.messages.len() == MAX_HISTORY {
            self.messages.pop_front();
        }
        self.sequence += 1;
        self.messages.push_back(Message {
            sequence: self.sequence,
            author,
            text,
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
    local: Member,
    addresses: Vec<Multiaddr>,
    discovery: bool,
}

impl Node {
    pub fn new(
        room: String,
        name: String,
        discovery: bool,
        listen: Multiaddr,
        peers: Vec<Multiaddr>,
        profile: Option<&Path>,
    ) -> Result<(Self, Handle), ErrorBox> {
        let (social, identity) = social::Store::open(profile, name)?;
        let mut swarm = libp2p::SwarmBuilder::with_existing_identity(identity)
            .with_tokio()
            .with_quic()
            .with_behaviour(|key| {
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
        swarm.listen_on(listen)?;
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
                groups: BTreeMap::from([(room.clone(), group)]),
                default_group: room,
                local,
                discovery,
                addresses: Vec::new(),
            },
            handle,
        ))
    }

    #[cfg(feature = "native-media")]
    pub fn native_streams(&self) -> libp2p_stream::Control {
        self.swarm.behaviour().native.new_control()
    }

    pub async fn run(mut self) -> Result<(), ErrorBox> {
        let mut heartbeat = time::interval(HEARTBEAT);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut call_heartbeat = time::interval(Duration::from_secs(3));
        call_heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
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
                            let _ = Self::publish(&mut self.swarm, &group.topic, &Packet::Media { event });
                        }
                    }
                }
                command = self.commands.recv() => match command {
                    Some(Command::Snapshot(conversation, reply)) => {
                        let _ = reply.send(self.snapshot(conversation));
                    }
                    Some(Command::Send(conversation, text, reply)) => {
                        let _ = reply.send(self.send(conversation, text));
                    }
                    Some(Command::AddChannel(group, channel, reply)) => {
                        let _ = reply.send(self.add_channel(&group, channel));
                    }
                    Some(Command::AddGroup(info, reply)) => {
                        let _ = reply.send(self.add_group(info));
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
                num_established,
                ..
            } if num_established.get() == 1 => {
                self.share_profile(peer_id);
            }
            SwarmEvent::NewListenAddr { address, .. } => {
                let address = address.with(Protocol::P2p(*self.swarm.local_peer_id()));
                println!("Endereço P2P: {address}");
                self.addresses.push(address);
            }
            SwarmEvent::ExpiredListenAddr { address, .. } => {
                let address = address.with(Protocol::P2p(*self.swarm.local_peer_id()));
                self.addresses.retain(|current| current != &address);
            }
            SwarmEvent::ListenerClosed { reason, .. } => {
                reason?;
                return Err(io::Error::other("A porta UDP do Lira foi fechada.").into());
            }
            SwarmEvent::ListenerError { error, .. } => eprintln!("Falha na escuta P2P: {error}"),
            SwarmEvent::OutgoingConnectionError { error, .. } => {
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
                if let Some(group) = topic
                    .as_str()
                    .strip_prefix(TOPIC_PREFIX)
                    .and_then(|code| self.groups.get(code))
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
                    && let Some(group) = message
                        .topic
                        .as_str()
                        .strip_prefix(TOPIC_PREFIX)
                        .and_then(|code| self.groups.get_mut(code))
                    && let Ok(packet) = serde_json::from_slice::<Packet>(&message.data)
                {
                    match packet {
                        Packet::Media { event } => {
                            if group
                                .call
                                .receive(self.swarm.local_peer_id(), author, event)
                                && let Some(event) = group.call.presence(&self.local.name)
                            {
                                let _ = Self::publish(
                                    &mut self.swarm,
                                    &group.topic,
                                    &Packet::Media { event },
                                );
                            }
                        }
                        packet => Self::receive(group, author, packet),
                    }
                }
            }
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
            let sent = Self::publish(&mut self.swarm, &group.topic, &Packet::Media { event });
            if signaling && !matches!(sent, Ok(true)) {
                return Err(RoomError::Unavailable);
            }
        }
        Ok(view)
    }

    fn add_group(&mut self, info: GroupInfo) -> Result<(), RoomError> {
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
            let _ = Self::publish(swarm, &group.topic, &Packet::Channels { channels });
        }
    }

    fn announce(swarm: &mut Swarm<Behaviour>, group: &Group, name: &str) {
        let packet = Packet::Presence {
            name: name.to_owned(),
        };
        if let Err(error) = Self::publish(swarm, &group.topic, &packet) {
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
            Packet::Chat { name, text } => (name, Some((GENERAL.into(), text))),
            Packet::ChannelChat {
                channel,
                name,
                text,
            } => (name, Some((channel, text))),
        };
        let Ok(name) = wire::nickname(&name) else {
            return;
        };
        group.expire_presence();
        if group.presence.len() >= MAX_MEMBERS && !group.presence.contains_key(&author) {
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
        if let Some((code, text)) = message
            && let Ok(text) = wire::chat_text(&text)
            && let Ok(channel) = wire::channel_code(&code)
            && group.add_channel(channel.clone()).is_ok()
            && let Some(history) = group.channels.get_mut(&channel)
        {
            history.record(member, text, false);
        }
    }

    fn send(&mut self, conversation: Conversation, text: String) -> Result<(), RoomError> {
        let group = self
            .groups
            .get_mut(conversation.group.as_deref().unwrap_or(&self.default_group))
            .ok_or(RoomError::UnknownGroup)?;
        let channel = conversation.channel.unwrap_or_else(|| GENERAL.into());
        let history = group
            .channels
            .get_mut(&channel)
            .ok_or(RoomError::UnknownChannel)?;
        let name = self.local.name.clone();
        let packet = if channel == GENERAL {
            Packet::Chat {
                name,
                text: text.clone(),
            }
        } else {
            Packet::ChannelChat {
                channel,
                name,
                text: text.clone(),
            }
        };
        match Self::publish(&mut self.swarm, &group.topic, &packet) {
            Ok(has_peers) => {
                history.record(self.local.clone(), text, !has_peers);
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
        topic: &gossipsub::IdentTopic,
        packet: &Packet,
    ) -> Result<bool, ErrorBox> {
        let data = serde_json::to_vec(packet)?;
        match swarm.behaviour_mut().gossip.publish(topic.clone(), data) {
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
                "Olá, Bob!".into(),
                reply,
            ))
            .await
            .unwrap();
        assert!(result.await.unwrap().is_ok());

        time::timeout(Duration::from_secs(5), async {
            loop {
                let view = snapshot(&bob_handle).await;
                if let Some(message) = view.messages.front() {
                    assert_eq!(message.text, "Olá, Bob!");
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
                "Só na mesa".into(),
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
                    .any(|message| message.text == "Só na mesa")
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
