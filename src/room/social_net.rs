use libp2p::request_response::{self, Message};
use std::time::Duration;

use super::{
    MAX_CHANNELS, MAX_HISTORY, Node, PeerId, RoomError, call, history::PAGE_SIZE, oneshot, wire,
};
use crate::social::{self, Card, Packet, Relationship, Reply};

pub(super) type Behaviour = request_response::json::Behaviour<Packet, Reply>;
pub(super) type Event = request_response::Event<Packet, Reply>;
pub(super) type RequestId = request_response::OutboundRequestId;
pub(super) type InboundId = request_response::InboundRequestId;
pub(super) type ActionReply = oneshot::Sender<Result<(), RoomError>>;

pub(super) struct Pending {
    action: social::Action,
    reply: ActionReply,
}

const MAX_HISTORY_SYNCS: usize = 16;
const MAX_HISTORY_PAGES: usize = (MAX_CHANNELS * MAX_HISTORY).div_ceil(PAGE_SIZE);

pub(super) struct HistorySync {
    peer: PeerId,
    pub(super) group: String,
    after: Option<wire::HistoryCursor>,
    pages: usize,
}

struct HistoryReply {
    sealed: Vec<u8>,
    group: String,
    page: wire::HistoryPage,
}

pub(super) fn behaviour() -> Behaviour {
    Behaviour::with_codec(
        request_response::json::codec::Codec::default()
            .set_request_size_maximum((wire::MAX_PACKET + social::MAX_AVATAR_DATA) as u64)
            // The sealed room page is encoded as a JSON byte array.
            .set_response_size_maximum((4 * (wire::MAX_PACKET + 64) + 512) as u64),
        [(
            libp2p::StreamProtocol::new("/lira-clean/private/1"),
            request_response::ProtocolSupport::Full,
        )],
        request_response::Config::default()
            .with_request_timeout(Duration::from_secs(4))
            .with_max_concurrent_streams(32),
    )
}

impl Node {
    pub(super) fn social_view(&mut self, selected: Option<String>) -> social::View {
        let contacts = self
            .social
            .contacts()
            .iter()
            .filter_map(|(id, contact)| {
                let peer = id.parse::<PeerId>().ok()?;
                let online = self.swarm.is_connected(&peer);
                Some(social::ContactView {
                    id: id.clone(),
                    card: contact.card.clone(),
                    relationship: contact.relationship,
                    avatar: contact.avatar.clone(),
                    online,
                    in_call: online
                        && self
                            .direct_calls
                            .get_mut(&peer)
                            .is_some_and(call::Call::has_remote),
                })
            })
            .collect();
        let messages = selected
            .as_deref()
            .and_then(|id| self.social.contacts().get(id))
            .filter(|contact| contact.relationship == Relationship::Friend)
            .map(|contact| contact.messages.clone())
            .unwrap_or_default();
        social::View {
            local: self.local.id.clone(),
            profile: self.social.profile().clone(),
            contacts,
            messages,
        }
    }

    pub(super) fn save_profile(&mut self, profile: social::Profile) -> Result<(), RoomError> {
        let avatar_changed = profile.avatar != self.social.profile().avatar;
        self.social
            .set_profile(profile)
            .map_err(RoomError::Social)?;
        self.local.name.clone_from(&self.social.profile().card.name);
        for group in self.groups.values() {
            Self::announce(&mut self.swarm, group, &self.local.name);
        }
        let friends: Vec<_> = self
            .social
            .contacts()
            .iter()
            .filter(|(_, contact)| contact.relationship == Relationship::Friend)
            .filter_map(|(id, _)| id.parse::<PeerId>().ok())
            .collect();
        for peer in friends {
            self.share_profile(peer, avatar_changed);
        }
        Ok(())
    }

    pub(super) fn share_profile(&mut self, peer: PeerId, include_avatar: bool) {
        if self.social.is_friend(&peer) && self.swarm.is_connected(&peer) {
            self.send_private(
                peer,
                Packet::Profile {
                    card: self.social.profile().card.clone(),
                },
            );
            if include_avatar {
                self.share_avatar(peer);
            }
        }
    }

    fn share_avatar(&mut self, peer: PeerId) {
        self.send_private(
            peer,
            Packet::Avatar {
                avatar: self.social.profile().avatar.clone(),
            },
        );
    }

    pub(super) fn social_action(&mut self, action: social::Action, reply: ActionReply) {
        match self.prepare_social_action(&action) {
            Ok((peer, packet)) => {
                let request = self.send_private(peer, packet);
                self.pending_social
                    .insert(request, Pending { action, reply });
            }
            Err(error) => {
                let _ = reply.send(Err(error));
            }
        }
    }

    fn prepare_social_action(
        &mut self,
        action: &social::Action,
    ) -> Result<(PeerId, Packet), RoomError> {
        use social::Action;
        let id = match action {
            Action::Invite { peer } | Action::Accept { peer } | Action::Message { peer, .. } => {
                peer
            }
        };
        let peer = id
            .parse::<PeerId>()
            .map_err(|_| RoomError::Social("Usuário inválido."))?;
        if &peer == self.swarm.local_peer_id() || !self.swarm.is_connected(&peer) {
            return Err(RoomError::Social("Este usuário está offline."));
        }
        let card = self.social.profile().card.clone();
        let contact = self.social.contact(&peer);
        let packet = match action {
            Action::Invite { .. } => {
                if contact.is_some_and(|c| c.relationship != Relationship::Outgoing) {
                    return Err(RoomError::Social(
                        "Já existe uma amizade ou solicitação com esta pessoa.",
                    ));
                }
                let target = contact
                    .map(|c| c.card.clone())
                    .or_else(|| {
                        self.groups.values().find_map(|group| {
                            group.presence.get(&peer).map(|presence| Card {
                                name: presence.member.name.clone(),
                                bio: String::new(),
                            })
                        })
                    })
                    .ok_or(RoomError::Social(
                        "Pessoa não encontrada em um grupo aberto.",
                    ))?;
                self.social
                    .invite(peer, target, false)
                    .map_err(RoomError::Social)?;
                Packet::Invite { card }
            }
            Action::Accept { .. }
                if contact.is_some_and(|c| c.relationship == Relationship::Incoming) =>
            {
                Packet::Accept { card }
            }
            Action::Message { id, content, .. } if self.social.is_friend(&peer) => {
                if !social::valid_message_id(id) {
                    return Err(RoomError::Social("Identificador de mensagem inválido."));
                }
                let mut content = content.clone();
                content.validate().map_err(RoomError::Social)?;
                Packet::Message {
                    id: id.clone(),
                    content,
                }
            }
            _ => {
                return Err(RoomError::Social(
                    "Não há uma amizade ou solicitação válida.",
                ));
            }
        };
        Ok((peer, packet))
    }

    pub(super) fn on_social_event(&mut self, event: Event) {
        match event {
            Event::Message { peer, message, .. } => match message {
                Message::Request {
                    request_id,
                    request,
                    channel,
                    ..
                } => {
                    let include_card =
                        matches!(&request, Packet::Invite { .. } | Packet::Accept { .. });
                    let accepted = matches!(&request, Packet::Accept { .. });
                    let result = self.receive_private(peer, request);
                    let ok = result.is_ok();
                    let card = (ok && include_card).then(|| self.social.profile().card.clone());
                    let (history, delivery) = match result.ok().flatten() {
                        Some(history) => {
                            (Some(history.sealed), Some((history.group, history.page)))
                        }
                        None => (None, None),
                    };
                    if self
                        .swarm
                        .behaviour_mut()
                        .social
                        .send_response(channel, Reply { ok, card, history })
                        .is_ok()
                        && let Some(delivery) = delivery
                    {
                        self.history_deliveries.insert(request_id, delivery);
                    }
                    if ok && accepted {
                        self.share_avatar(peer);
                    }
                }
                Message::Response {
                    request_id,
                    response,
                    ..
                } => {
                    if let Some(pending) = self.pending_social.remove(&request_id) {
                        let result = self.complete_social_action(peer, pending.action, response);
                        let _ = pending.reply.send(result);
                    } else if let Some(sync) = self.pending_history.remove(&request_id) {
                        self.receive_history_page(sync, response);
                    }
                }
            },
            Event::OutboundFailure { request_id, .. } => {
                if let Some(pending) = self.pending_social.remove(&request_id) {
                    let _ = pending.reply.send(Err(RoomError::Social(
                        "Não foi possível entregar. Tente novamente com a pessoa online.",
                    )));
                }
                if let Some(sync) = self.pending_history.remove(&request_id)
                    && let Some(group) = self.groups.get_mut(&sync.group)
                {
                    group.history_peers.remove(&sync.peer);
                }
            }
            Event::ResponseSent { request_id, .. } => {
                if let Some((code, page)) = self.history_deliveries.remove(&request_id)
                    && let Some(group) = self.groups.get_mut(&code)
                {
                    group.mark_history_shared(&page);
                }
            }
            Event::InboundFailure { request_id, .. } => {
                self.history_deliveries.remove(&request_id);
            }
        }
    }

    fn complete_social_action(
        &mut self,
        peer: PeerId,
        action: social::Action,
        response: Reply,
    ) -> Result<(), RoomError> {
        if !response.ok {
            return Err(RoomError::Social(
                "A outra conta recusou ou não conseguiu salvar a solicitação.",
            ));
        }
        match action {
            social::Action::Invite { .. } => {
                if let Some(card) = response.card {
                    self.social
                        .refresh_contact(peer, card)
                        .map_err(RoomError::Social)?;
                }
            }
            social::Action::Accept { .. } => {
                let card = response
                    .card
                    .ok_or(RoomError::Social("Perfil da outra conta indisponível."))?;
                self.social.accept(peer, card).map_err(RoomError::Social)?;
                self.share_avatar(peer);
            }
            social::Action::Message { id, content, .. } => {
                self.social
                    .message(peer, id, content, true)
                    .map_err(RoomError::Social)?;
            }
        }
        Ok(())
    }

    fn receive_private(
        &mut self,
        peer: PeerId,
        packet: Packet,
    ) -> Result<Option<HistoryReply>, &'static str> {
        match packet {
            Packet::Room { group, sealed } => {
                return self.receive_room_state(peer, &group, &sealed);
            }
            Packet::Invite { card } => self.social.invite(peer, card, true),
            Packet::Accept { card }
                if self
                    .social
                    .contact(&peer)
                    .is_some_and(|c| c.relationship != Relationship::Incoming) =>
            {
                self.social.accept(peer, card)
            }
            Packet::Profile { card } if self.social.is_friend(&peer) => {
                self.social.refresh_contact(peer, card)
            }
            Packet::Avatar { avatar } => self.social.refresh_avatar(peer, avatar),
            Packet::Message { id, content } => self.social.message(peer, id, content, false),
            Packet::Media { event } if self.social.is_friend(&peer) => {
                let call = self.direct_calls.entry(peer).or_default();
                if call.receive(self.swarm.local_peer_id(), peer, event)
                    && let Some(event) = call.presence(&self.local.name)
                {
                    self.send_private(peer, Packet::Media { event });
                }
                Ok(())
            }
            _ => Err("Ação privada não autorizada."),
        }
        .map(|()| None)
    }

    fn send_private(&mut self, peer: PeerId, packet: Packet) -> RequestId {
        self.swarm
            .behaviour_mut()
            .social
            .send_request(&peer, packet)
    }

    pub(super) fn send_room_state(&mut self, peer: PeerId, code: &str) {
        let presence = wire::Packet::Presence {
            name: self.local.name.clone(),
            has_history: self.groups.get(code).is_some_and(super::Group::has_history),
        };
        self.send_room_packet(peer, code, &presence);
        let event = self
            .groups
            .get(code)
            .and_then(|group| group.call.presence(&self.local.name));
        if let Some(event) = event {
            self.send_room_packet(peer, code, &wire::Packet::Media { event });
        }
    }

    pub(super) fn send_room_packet(
        &mut self,
        peer: PeerId,
        code: &str,
        packet: &wire::Packet,
    ) -> bool {
        self.request_room(peer, code, packet).is_some()
    }

    fn request_room(
        &mut self,
        peer: PeerId,
        code: &str,
        packet: &wire::Packet,
    ) -> Option<RequestId> {
        if peer == *self.swarm.local_peer_id() || !self.swarm.is_connected(&peer) {
            return None;
        }
        let sealed = self.groups.get(code).and_then(|group| {
            let invite = group.invite.as_ref()?;
            invite
                .seal(
                    self.swarm.local_peer_id(),
                    &serde_json::to_vec(packet).ok()?,
                )
                .ok()
        })?;
        Some(self.send_private(
            peer,
            Packet::Room {
                group: code.to_owned(),
                sealed,
            },
        ))
    }

    pub(super) fn sync_group_history(&mut self, peer: PeerId, code: &str) {
        if self.pending_history.len() >= MAX_HISTORY_SYNCS
            || !self
                .groups
                .get(code)
                .is_some_and(|group| group.invite.is_some() && !group.history_peers.contains(&peer))
        {
            return;
        }
        if self.request_history_page(HistorySync {
            peer,
            group: code.to_owned(),
            after: None,
            pages: 0,
        }) && let Some(group) = self.groups.get_mut(code)
        {
            group.history_peers.insert(peer);
        }
    }

    fn request_history_page(&mut self, sync: HistorySync) -> bool {
        let request = wire::Packet::HistoryRequest {
            after: sync.after.clone(),
        };
        if let Some(id) = self.request_room(sync.peer, &sync.group, &request) {
            self.pending_history.insert(id, sync);
            return true;
        }
        false
    }

    fn receive_history_page(&mut self, mut sync: HistorySync, response: Reply) {
        let Some(group) = self.groups.get_mut(&sync.group) else {
            return;
        };
        let Some(page) = response
            .history
            .filter(|sealed| response.ok && sealed.len() <= wire::MAX_PACKET + 64)
            .and_then(|sealed| group.invite.as_ref()?.open(&sync.peer, &sealed))
            .and_then(|clear| serde_json::from_slice::<wire::HistoryPage>(&clear).ok())
        else {
            return;
        };
        if page.entries.len() > PAGE_SIZE || (page.more && page.entries.len() != PAGE_SIZE) {
            return;
        }
        for entry in page.entries {
            let cursor = entry.proof.cursor();
            if sync.after.as_ref().is_some_and(|after| cursor <= *after) {
                return;
            }
            sync.after = Some(cursor);
            group.import_history(entry);
        }
        sync.pages += 1;
        if page.more && sync.pages < MAX_HISTORY_PAGES {
            self.request_history_page(sync);
        }
    }

    pub(super) fn forget_history_peer(&mut self, peer: PeerId) {
        self.pending_history.retain(|_, sync| sync.peer != peer);
        for group in self.groups.values_mut() {
            group.history_peers.remove(&peer);
        }
    }

    fn receive_room_state(
        &mut self,
        peer: PeerId,
        code: &str,
        sealed: &[u8],
    ) -> Result<Option<HistoryReply>, &'static str> {
        if sealed.len() > wire::MAX_PACKET + 64 {
            return Err("Estado da sala muito grande.");
        }
        let group = self.groups.get_mut(code).ok_or("Sala não encontrada.")?;
        let invite = group
            .invite
            .as_ref()
            .ok_or("Convite da sala obrigatório.")?;
        let clear = invite
            .open(&peer, sealed)
            .ok_or("Convite da sala inválido.")?;
        let packet: wire::Packet =
            serde_json::from_slice(&clear).map_err(|_| "Estado da sala inválido.")?;
        let (reply, has_history) = match packet {
            wire::Packet::Presence { name, has_history } => {
                wire::nickname(&name)?;
                group.expire_presence();
                let unknown = !group.presence.contains_key(&peer);
                Self::receive(group, peer, wire::Packet::Presence { name, has_history });
                (unknown, has_history)
            }
            wire::Packet::Media { event } => (
                group.call.receive(self.swarm.local_peer_id(), peer, event),
                false,
            ),
            wire::Packet::HistoryRequest { after } => {
                let page = group.history_page(after.as_ref());
                let clear = serde_json::to_vec(&page).map_err(|_| "Histórico inválido.")?;
                if clear.len() > wire::MAX_PACKET {
                    return Err("Página de histórico muito grande.");
                }
                let sealed = invite
                    .seal(self.swarm.local_peer_id(), &clear)
                    .map_err(|_| "Histórico indisponível.")?;
                return Ok(Some(HistoryReply {
                    sealed,
                    group: code.to_owned(),
                    page,
                }));
            }
            _ => return Err("Estado da sala inválido."),
        };
        if reply {
            self.send_room_state(peer, code);
        }
        if has_history {
            self.sync_group_history(peer, code);
        }
        Ok(None)
    }

    pub(super) fn sync_room_members(&mut self) {
        let targets: Vec<_> = self
            .groups
            .iter_mut()
            // Idle room members already exchange presence on subscription and
            // over GossipSub. Only active callers need this 3-second fallback;
            // a large live audience must not generate an all-to-all RPC storm.
            .filter_map(|(code, group)| {
                (group.invite.is_some() && group.call.has_local()).then_some((code, group))
            })
            .flat_map(|(code, group)| {
                group
                    .presence
                    .keys()
                    .take(128)
                    .map(move |peer| (*peer, code.clone()))
            })
            .collect();
        for (peer, code) in targets {
            self.send_room_state(peer, &code);
        }
    }

    pub(super) fn direct_call(
        &mut self,
        peer: PeerId,
        mut request: call::Request,
    ) -> Result<call::View, RoomError> {
        if !self.social.is_friend(&peer) {
            return Err(RoomError::Social(
                "Chamadas privadas são para amizades aceitas.",
            ));
        }
        let connected = self.swarm.is_connected(&peer);
        if !connected
            && matches!(
                request.action,
                call::Action::Join | call::Action::JoinNative { .. } | call::Action::Signal { .. }
            )
        {
            return Err(RoomError::Social("Seu amigo está offline."));
        }
        request.channel = None;
        let (view, event) = self
            .direct_calls
            .entry(peer)
            .or_default()
            .update(&self.local.name, request)
            .map_err(RoomError::Call)?;
        if connected && let Some(event) = event {
            self.send_private(peer, Packet::Media { event });
        }
        Ok(view)
    }

    pub(super) fn direct_heartbeat(&mut self) {
        for (peer, call) in &mut self.direct_calls {
            if self.swarm.is_connected(peer)
                && let Some(event) = call.heartbeat(&self.local.name)
            {
                self.swarm
                    .behaviour_mut()
                    .social
                    .send_request(peer, Packet::Media { event });
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::internet::{Invite, routing::Settings};

    #[tokio::test]
    async fn invitation_authenticates_room_presence_and_call_without_friendship() {
        let (mut node, _) = Node::with_internet(
            "local".into(),
            "Mika".into(),
            false,
            "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
            vec![],
            None,
            Some(Settings::default().without_port_mapping()),
        )
        .unwrap();
        let invite = Invite::create("Sala compartilhada").unwrap();
        let code = invite.group_id();
        node.join_internet(invite.clone()).unwrap();
        let remote = libp2p::identity::Keypair::generate_ed25519()
            .public()
            .to_peer_id();
        let presence = wire::Packet::Presence {
            name: "Nara".into(),
            has_history: false,
        };
        let sealed = invite
            .seal(&remote, &serde_json::to_vec(&presence).unwrap())
            .unwrap();
        assert!(node.receive_room_state(remote, &code, &sealed).is_ok());
        assert_eq!(node.groups[&code].presence[&remote].member.name, "Nara");
        assert!(node.social.contacts().is_empty());
        let event = call::Event::Presence {
            session: "a".repeat(32),
            name: "Nara".into(),
            active: true,
            channel: wire::GENERAL_CHANNEL.into(),
            sharing: false,
            screen_audio: false,
            native: true,
            h264: false,
            interframe: false,
            svc: false,
        };
        let sealed = invite
            .seal(
                &remote,
                &serde_json::to_vec(&wire::Packet::Media { event }).unwrap(),
            )
            .unwrap();
        assert!(node.receive_room_state(remote, &code, &sealed).is_ok());
        let local = *node.swarm.local_peer_id();
        assert_eq!(
            node.groups
                .get_mut(&code)
                .unwrap()
                .call
                .roster(&local.to_string(), "Mika")[0]
                .name,
            "Nara"
        );
        assert!(node.social.contacts().is_empty());

        let forged = libp2p::identity::Keypair::generate_ed25519()
            .public()
            .to_peer_id();
        assert!(node.receive_room_state(forged, &code, &sealed).is_err());
        let other = Invite::create("Outra sala").unwrap();
        let sealed = other
            .seal(&remote, &serde_json::to_vec(&presence).unwrap())
            .unwrap();
        assert!(node.receive_room_state(remote, &code, &sealed).is_err());
        assert!(
            node.receive_room_state(remote, &other.group_id(), &sealed)
                .is_err()
        );
        assert!(
            node.receive_room_state(remote, &code, &vec![0; wire::MAX_PACKET + 65])
                .is_err()
        );
        let private = call::Event::Presence {
            session: "b".repeat(32),
            name: "Nara".into(),
            active: true,
            channel: wire::GENERAL_CHANNEL.into(),
            sharing: false,
            screen_audio: false,
            native: true,
            h264: false,
            interframe: false,
            svc: false,
        };
        assert!(
            node.receive_private(remote, Packet::Media { event: private })
                .is_err()
        );
        assert!(node.direct_calls.is_empty());
    }

    #[tokio::test]
    async fn room_state_converges_over_direct_transport_without_gossip_or_friendship() {
        use futures::StreamExt as _;
        let make = |name: &str| {
            Node::with_internet(
                "local".into(),
                name.into(),
                false,
                "/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap(),
                vec![],
                None,
                Some(Settings::default().without_port_mapping()),
            )
            .unwrap()
            .0
        };
        let mut alice = make("Alice");
        let mut bob = make("Bob");
        let invite = Invite::create("Sala sem amizade").unwrap();
        let code = invite.group_id();
        for node in [&mut alice, &mut bob] {
            node.join_internet(invite.clone()).unwrap();
            let topic = node.groups[&code].topic.clone();
            node.swarm.behaviour_mut().gossip.unsubscribe(&topic);
            node.call(call::Request {
                group: code.clone(),
                session: if node.local.name == "Alice" { "a" } else { "b" }.repeat(32),
                channel: None,
                action: call::Action::JoinNative {
                    h264: false,
                    interframe: false,
                    svc: false,
                },
            })
            .unwrap();
        }
        let alice_id = *alice.swarm.local_peer_id();
        let bob_id = *bob.swarm.local_peer_id();
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut dialing = false;
            let mut announced = false;
            loop {
                tokio::select! {
                    event = alice.swarm.select_next_some() => alice.on_event(event).unwrap(),
                    event = bob.swarm.select_next_some() => bob.on_event(event).unwrap(),
                }
                if !dialing && let Some(address) = alice.addresses.first() {
                    bob.swarm.dial(address.clone()).unwrap();
                    dialing = true;
                }
                if !announced
                    && alice.swarm.is_connected(&bob_id)
                    && bob.swarm.is_connected(&alice_id)
                {
                    alice.send_room_state(bob_id, &code);
                    announced = true;
                }
                if alice.groups[&code].presence.contains_key(&bob_id)
                    && bob.groups[&code].presence.contains_key(&alice_id)
                    && alice
                        .groups
                        .get_mut(&code)
                        .unwrap()
                        .call
                        .roster(&alice_id.to_string(), "Alice")
                        .len()
                        == 2
                    && bob
                        .groups
                        .get_mut(&code)
                        .unwrap()
                        .call
                        .roster(&bob_id.to_string(), "Bob")
                        .len()
                        == 2
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(alice.social.contacts().is_empty());
        assert!(bob.social.contacts().is_empty());
        bob.call(call::Request {
            group: code.clone(),
            session: "b".repeat(32),
            channel: None,
            action: call::Action::Leave,
        })
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    event = alice.swarm.select_next_some() => alice.on_event(event).unwrap(),
                    event = bob.swarm.select_next_some() => bob.on_event(event).unwrap(),
                }
                if alice
                    .groups
                    .get_mut(&code)
                    .unwrap()
                    .call
                    .roster(&alice_id.to_string(), "Alice")
                    .len()
                    == 1
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn choosing_default_name_is_persistent_and_legacy_custom_names_are_preserved() {
        let path = tempfile::tempdir().unwrap();
        let (mut store, _) = social::Store::open(Some(path.path()), "Visitante".into()).unwrap();
        assert!(!store.profile().name_selected);
        let mut invalid = store.profile().clone();
        invalid.card.name = " ".into();
        assert!(store.set_profile(invalid).is_err());
        assert!(!store.profile().name_selected);
        store.set_profile(store.profile().clone()).unwrap();
        drop(store);
        let (store, _) = social::Store::open(Some(path.path()), "Visitante".into()).unwrap();
        assert!(store.profile().name_selected);
        assert_eq!(store.profile().card.name, "Visitante");
        drop(store);
        let file = path.path().join("profile.json");
        let mut data: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        data["profile"]
            .as_object_mut()
            .unwrap()
            .remove("name_selected");
        data["profile"]["name"] = "Nome existente".into();
        std::fs::write(&file, serde_json::to_vec(&data).unwrap()).unwrap();
        let (store, _) = social::Store::open(Some(path.path()), "Visitante".into()).unwrap();
        assert!(store.profile().name_selected);
        assert_eq!(store.profile().card.name, "Nome existente");
    }
}
