use libp2p::request_response::{self, Message};
use std::time::Duration;

use super::{Node, PeerId, RoomError, call, oneshot, wire};
use crate::social::{self, Card, Packet, Relationship, Reply};

pub(super) type Behaviour = request_response::json::Behaviour<Packet, Reply>;
pub(super) type Event = request_response::Event<Packet, Reply>;
pub(super) type RequestId = request_response::OutboundRequestId;
pub(super) type ActionReply = oneshot::Sender<Result<(), RoomError>>;

pub(super) struct Pending {
    action: social::Action,
    reply: ActionReply,
}

pub(super) fn behaviour() -> Behaviour {
    Behaviour::with_codec(
        request_response::json::codec::Codec::default()
            .set_request_size_maximum((wire::MAX_PACKET + social::MAX_AVATAR_DATA) as u64)
            .set_response_size_maximum(2048),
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
                    request, channel, ..
                } => {
                    let include_card =
                        matches!(&request, Packet::Invite { .. } | Packet::Accept { .. });
                    let accepted = matches!(&request, Packet::Accept { .. });
                    let ok = self.receive_private(peer, request).is_ok();
                    let card = (ok && include_card).then(|| self.social.profile().card.clone());
                    let _ = self
                        .swarm
                        .behaviour_mut()
                        .social
                        .send_response(channel, Reply { ok, card });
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
                    }
                }
            },
            Event::OutboundFailure { request_id, .. } => {
                if let Some(pending) = self.pending_social.remove(&request_id) {
                    let _ = pending.reply.send(Err(RoomError::Social(
                        "Não foi possível entregar. Tente novamente com a pessoa online.",
                    )));
                }
            }
            _ => {}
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

    fn receive_private(&mut self, peer: PeerId, packet: Packet) -> Result<(), &'static str> {
        match packet {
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
    }

    fn send_private(&mut self, peer: PeerId, packet: Packet) -> RequestId {
        self.swarm
            .behaviour_mut()
            .social
            .send_request(&peer, packet)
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
                call::Action::Join | call::Action::JoinNative | call::Action::Signal { .. }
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
