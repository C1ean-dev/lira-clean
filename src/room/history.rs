use std::{io, time::SystemTime};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use libp2p::{PeerId, identity};
use ring::rand::{SecureRandom as _, SystemRandom};

use super::{ErrorBox, Group, History, MAX_HISTORY, Member, Message};
use crate::wire::{self, ChatProof, Content, HistoryCursor, HistoryEntry, HistoryPage};

// A full page fits in the room envelope even with maximum-size Unicode text
// and attachment names. Each peer advances only after receiving its last page.
pub(super) const PAGE_SIZE: usize = 12;

impl ChatProof {
    pub(super) fn order(&self) -> (u64, &str) {
        (self.sent_at, &self.signature)
    }

    fn payload(
        &self,
        group: &str,
        channel: &str,
        name: &str,
        content: &Content,
    ) -> serde_json::Result<Vec<u8>> {
        serde_json::to_vec(&(
            "lira/group-chat/v1",
            group,
            channel,
            name,
            content,
            self.sent_at,
            &self.nonce,
        ))
    }

    pub(super) fn sign(
        key: &identity::Keypair,
        group: &str,
        channel: &str,
        name: &str,
        content: &Content,
    ) -> Result<Self, ErrorBox> {
        let mut nonce = [0; 16];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| io::Error::other("Não foi possível identificar a mensagem."))?;
        let sent_at = u64::try_from(
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)?
                .as_nanos(),
        )?;
        let mut proof = Self {
            sent_at,
            nonce: URL_SAFE_NO_PAD.encode(nonce),
            public_key: URL_SAFE_NO_PAD.encode(key.public().encode_protobuf()),
            signature: String::new(),
        };
        proof.signature =
            URL_SAFE_NO_PAD.encode(key.sign(&proof.payload(group, channel, name, content)?)?);
        Ok(proof)
    }

    pub(super) fn author(
        &self,
        group: &str,
        channel: &str,
        name: &str,
        content: &Content,
    ) -> Option<PeerId> {
        if self.nonce.len() != 22 || self.signature.len() != 86 || self.public_key.len() > 64 {
            return None;
        }
        let key = identity::PublicKey::try_decode_protobuf(
            &URL_SAFE_NO_PAD.decode(&self.public_key).ok()?,
        )
        .ok()?;
        let signature = URL_SAFE_NO_PAD.decode(&self.signature).ok()?;
        key.verify(
            &self.payload(group, channel, name, content).ok()?,
            &signature,
        )
        .then(|| key.to_peer_id())
    }

    pub(super) fn cursor(&self) -> HistoryCursor {
        HistoryCursor {
            sent_at: self.sent_at,
            signature: self.signature.clone(),
        }
    }
}

impl History {
    pub(super) fn record(
        &mut self,
        author: Member,
        content: Content,
        proof: Option<ChatProof>,
        local_only: bool,
    ) {
        let count = self.messages.len();
        let mut position = count;
        if let Some(proof) = &proof {
            for (index, message) in self.messages.iter_mut().enumerate() {
                if let Some(previous) = &message.proof {
                    if previous.signature == proof.signature {
                        message.local_only &= local_only;
                        return;
                    }
                    if position == count && previous.order() > proof.order() {
                        position = index;
                    }
                }
            }
        }
        self.sequence += 1;
        self.messages.insert(
            position,
            Message {
                sequence: self.sequence,
                author,
                content,
                local_only,
                proof,
            },
        );
        if self.messages.len() > MAX_HISTORY {
            self.messages.pop_front();
        }
    }
}

impl Group {
    pub(super) fn has_history(&self) -> bool {
        self.channels.values().any(|history| {
            history
                .messages
                .iter()
                .any(|message| message.proof.is_some())
        })
    }

    pub(super) fn history_page(&self, after: Option<&HistoryCursor>) -> HistoryPage {
        let mut candidates: Vec<_> = self
            .channels
            .iter()
            .flat_map(|(channel, history)| {
                history.messages.iter().filter_map(move |message| {
                    let proof = message.proof.as_ref()?;
                    after
                        .is_none_or(|after| {
                            proof.order() > (after.sent_at, after.signature.as_str())
                        })
                        .then_some((channel, message, proof))
                })
            })
            .collect();
        candidates.sort_unstable_by(|a, b| a.2.order().cmp(&b.2.order()));
        HistoryPage {
            more: candidates.len() > PAGE_SIZE,
            entries: candidates
                .into_iter()
                .take(PAGE_SIZE)
                .map(|(channel, message, proof)| HistoryEntry {
                    channel: channel.clone(),
                    name: message.author.name.clone(),
                    content: message.content.clone(),
                    proof: proof.clone(),
                })
                .collect(),
        }
    }

    pub(super) fn mark_history_shared(&mut self, page: &HistoryPage) {
        for entry in &page.entries {
            if let Some(history) = self.channels.get_mut(&entry.channel)
                && let Some(message) = history.messages.iter_mut().find(|message| {
                    message
                        .proof
                        .as_ref()
                        .is_some_and(|proof| proof.signature == entry.proof.signature)
                })
            {
                message.local_only = false;
            }
        }
    }

    pub(super) fn import_history(&mut self, entry: HistoryEntry) {
        let HistoryEntry {
            channel,
            name,
            mut content,
            proof,
        } = entry;
        if content.validate().is_ok()
            && let Ok(name) = wire::nickname(&name)
            && let Ok(channel) = wire::channel_code(&channel)
            && let Some(author) = proof.author(&self.info.code, &channel, &name, &content)
            && self.add_channel(channel.clone()).is_ok()
            && let Some(history) = self.channels.get_mut(&channel)
        {
            history.record(
                Member {
                    id: author.to_string(),
                    name,
                },
                content,
                Some(proof),
                false,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::internet::Invite;

    #[test]
    fn history_preserves_author_and_order_across_pages_and_rejects_tampering()
    -> Result<(), ErrorBox> {
        let invite = Invite::create("Projeto").map_err(io::Error::other)?;
        let mut sender = Group::internet(invite.clone());
        let mut receiver = Group::internet(invite);
        let key = identity::Keypair::generate_ed25519();
        let channel = wire::GENERAL_CHANNEL;
        let name = "Mika";
        for index in 0..=PAGE_SIZE {
            let content = Content::text(index.to_string());
            let proof = ChatProof::sign(&key, &sender.info.code, channel, name, &content)?;
            assert_eq!(
                proof.author(&sender.info.code, channel, name, &content),
                Some(key.public().to_peer_id())
            );
            assert!(
                proof
                    .author(&sender.info.code, "outra", name, &content)
                    .is_none()
            );
            assert!(
                proof
                    .author("outro-grupo", channel, name, &content)
                    .is_none()
            );
            assert!(
                proof
                    .author(&sender.info.code, channel, "Nara", &content)
                    .is_none()
            );
            assert!(
                proof
                    .author(&sender.info.code, channel, name, &Content::text("alterada"))
                    .is_none()
            );
            sender.import_history(HistoryEntry {
                channel: channel.into(),
                name: name.into(),
                content,
                proof,
            });
        }
        let first = sender.history_page(None);
        assert!(first.more);
        let cursor = first
            .entries
            .last()
            .ok_or_else(|| io::Error::other("Página vazia"))?
            .proof
            .cursor();
        let last = sender.history_page(Some(&cursor));
        assert!(!last.more);
        assert_eq!(last.entries.len(), 1);
        // The latest message can arrive live before the earlier history.
        for entry in last.entries.into_iter().chain(first.entries) {
            receiver.import_history(entry);
        }
        for entry in sender.history_page(None).entries {
            receiver.import_history(entry);
        }
        let messages = &receiver.channels[channel].messages;
        assert_eq!(messages.len(), PAGE_SIZE + 1);
        for (index, message) in messages.iter().enumerate() {
            assert_eq!(message.content.text, index.to_string());
            assert_eq!(message.author.id, key.public().to_peer_id().to_string());
        }
        Ok(())
    }
}
