use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use libp2p::{PeerId, identity::Keypair};
use serde::{Deserialize, Serialize};

use crate::{call, wire};

const CONTACT_LIMIT: usize = 64;
const MESSAGE_LIMIT: usize = 100;
pub const MAX_AVATAR_BYTES: usize = 512 * 1024;
pub const MAX_AVATAR_DATA: usize = MAX_AVATAR_BYTES.div_ceil(3) * 4;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct Avatar(Arc<str>);

impl Avatar {
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Self::valid_bytes(bytes).then(|| Self(STANDARD.encode(bytes).into()))
    }

    pub fn bytes(&self) -> Option<Vec<u8>> {
        if self.0.len() > MAX_AVATAR_DATA {
            return None;
        }
        let bytes = STANDARD.decode(&*self.0).ok()?;
        Self::valid_bytes(&bytes).then_some(bytes)
    }

    fn valid_bytes(bytes: &[u8]) -> bool {
        bytes.len() <= MAX_AVATAR_BYTES
            && (bytes.starts_with(b"\x89PNG\r\n\x1a\n")
                || bytes.starts_with(b"GIF87a")
                || bytes.starts_with(b"GIF89a"))
    }
}

fn validate_avatar(avatar: &Option<Avatar>) -> Result<(), &'static str> {
    if avatar
        .as_ref()
        .is_some_and(|avatar| avatar.bytes().is_none())
    {
        return Err("Imagem de perfil inválida.");
    }
    Ok(())
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Audio {
    pub input: String,
    pub input_label: String,
    pub output: String,
    pub output_label: String,
    pub volume: u16,
    pub microphone: u16,
    pub noise: bool,
    pub echo: bool,
    pub attenuation: bool,
    pub sounds: bool,
}

impl Default for Audio {
    fn default() -> Self {
        Self {
            input: String::new(),
            input_label: String::new(),
            output: String::new(),
            output_label: String::new(),
            volume: 100,
            microphone: 100,
            noise: true,
            echo: true,
            attenuation: false,
            sounds: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Card {
    pub name: String,
    pub bio: String,
}

impl Card {
    fn validate(mut self) -> Result<Self, &'static str> {
        self.name = wire::nickname(&self.name)?;
        self.bio = self.bio.trim().replace("\r\n", "\n");
        if self.bio.chars().count() > 160 || self.bio.chars().any(|c| c.is_control() && c != '\n') {
            return Err("Use até 160 caracteres na descrição.");
        }
        Ok(self)
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Profile {
    #[serde(flatten)]
    pub card: Card,
    #[serde(default)]
    pub name_selected: bool,
    #[serde(default)]
    pub audio: Audio,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<Avatar>,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Relationship {
    Incoming,
    Outgoing,
    Friend,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct DirectMessage {
    id: String,
    pub sequence: u64,
    #[serde(flatten)]
    pub content: wire::Content,
    pub mine: bool,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Contact {
    pub card: Card,
    pub relationship: Relationship,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<Avatar>,
    #[serde(default)]
    pub messages: VecDeque<DirectMessage>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Data {
    key: Vec<u8>,
    profile: Profile,
    #[serde(default)]
    contacts: BTreeMap<String, Contact>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    internet_groups: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    internet_contacts: BTreeMap<String, crate::internet::routing::SignedContact>,
}

pub struct Store {
    data: Data,
    path: Option<PathBuf>,
    _lock: Option<File>,
}

impl Store {
    pub(crate) fn internet_groups(&self) -> impl Iterator<Item = crate::internet::Invite> + '_ {
        self.data
            .internet_groups
            .iter()
            .filter_map(|link| crate::internet::Invite::parse(link).ok())
    }

    pub(crate) fn remember_group(
        &mut self,
        invite: &crate::internet::Invite,
    ) -> Result<(), &'static str> {
        self.update(|data| {
            if let Some(link) = data.internet_groups.iter_mut().find(|link| {
                crate::internet::Invite::parse(link)
                    .is_ok_and(|saved| saved.group_id() == invite.group_id())
            }) {
                *link = invite.link();
            } else {
                data.internet_groups.push(invite.link());
            }
        })
    }

    pub(crate) fn internet_contacts(&self) -> Vec<crate::internet::routing::SignedContact> {
        self.data.internet_contacts.values().cloned().collect()
    }

    pub(crate) fn forget_group(
        &mut self,
        group: &str,
        replacement: Option<&crate::internet::Invite>,
    ) -> Result<(), &'static str> {
        self.update(|data| {
            data.internet_groups.retain(|link| {
                crate::internet::Invite::parse(link)
                    .map_or(true, |invite| invite.group_id() != group)
            });
            if let Some(invite) = replacement {
                data.internet_groups.push(invite.link());
            }
        })
    }

    pub(crate) fn remember_contact(
        &mut self,
        peer: PeerId,
        contact: crate::internet::routing::SignedContact,
    ) {
        let id = peer.to_string();
        if self.data.internet_contacts.get(&id) == Some(&contact) {
            return;
        }
        let _ = self.update(|data| {
            if data.internet_contacts.len() >= 64 && !data.internet_contacts.contains_key(&id) {
                data.internet_contacts.pop_first();
            }
            data.internet_contacts.insert(id, contact);
        });
    }

    pub fn open(
        path: Option<&Path>,
        name: String,
    ) -> Result<(Self, Keypair), Box<dyn std::error::Error + Send + Sync>> {
        let (path, lock) = if let Some(directory) = path {
            fs::create_dir_all(directory)?;
            let file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(directory.join("profile.lock"))?;
            file.try_lock()
                .map_err(|_| io::Error::other("Este perfil já está aberto em outro nó."))?;
            (Some(directory.join("profile.json")), Some(file))
        } else {
            (None, None)
        };

        let data = match path.as_ref().map(fs::read).transpose() {
            Ok(Some(bytes)) => Some(serde_json::from_slice::<Data>(&bytes)?),
            Ok(None) => None,
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let (mut data, key) = if let Some(data) = data {
            let key = Keypair::from_protobuf_encoding(&data.key)?;
            (data, key)
        } else {
            let key = Keypair::generate_ed25519();
            (
                Data {
                    key: key.to_protobuf_encoding()?,
                    profile: Profile {
                        name_selected: name != "Visitante",
                        card: Card {
                            name,
                            bio: String::new(),
                        },
                        audio: Audio::default(),
                        avatar: None,
                    },
                    contacts: BTreeMap::new(),
                    internet_groups: Vec::new(),
                    internet_contacts: BTreeMap::new(),
                },
                key,
            )
        };
        // Existing named profiles and explicit CLI identities already chose a name.
        // Legacy default profiles are prompted once, including when keeping Visitante.
        data.profile.name_selected |= data.profile.card.name != "Visitante";
        let store = Self {
            data,
            path,
            _lock: lock,
        };
        store.save(&store.data)?;
        Ok((store, key))
    }

    fn save(&self, data: &Data) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let temporary = path.with_extension("tmp");
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        serde_json::to_writer(&mut file, data)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        fs::rename(temporary, path)
    }

    fn update(&mut self, change: impl FnOnce(&mut Data)) -> Result<(), &'static str> {
        let mut next = self.data.clone();
        change(&mut next);
        self.save(&next).map_err(|error| {
            eprintln!("Falha ao salvar perfil: {error}");
            "Não foi possível salvar os dados do perfil."
        })?;
        self.data = next;
        Ok(())
    }

    pub fn profile(&self) -> &Profile {
        &self.data.profile
    }
    pub fn contacts(&self) -> &BTreeMap<String, Contact> {
        &self.data.contacts
    }
    pub fn contact(&self, peer: &PeerId) -> Option<&Contact> {
        self.data.contacts.get(&peer.to_string())
    }
    pub fn is_friend(&self, peer: &PeerId) -> bool {
        self.contact(peer)
            .is_some_and(|contact| contact.relationship == Relationship::Friend)
    }

    pub fn set_profile(&mut self, mut profile: Profile) -> Result<(), &'static str> {
        profile.card = profile.card.validate()?;
        profile.name_selected = true;
        if profile.avatar != self.data.profile.avatar {
            validate_avatar(&profile.avatar)?;
        }
        if profile.audio.volume > 200
            || profile.audio.microphone > 200
            || [
                &profile.audio.input,
                &profile.audio.output,
                &profile.audio.input_label,
                &profile.audio.output_label,
            ]
            .iter()
            .any(|s| s.len() > 256)
        {
            return Err("Configurações de áudio inválidas.");
        }
        self.update(|data| data.profile = profile)
    }

    pub fn invite(&mut self, peer: PeerId, card: Card, incoming: bool) -> Result<(), &'static str> {
        let card = card.validate()?;
        let id = peer.to_string();
        let next = if incoming {
            Relationship::Incoming
        } else {
            Relationship::Outgoing
        };
        if let Some(contact) = self.data.contacts.get(&id) {
            if contact.relationship == Relationship::Friend || contact.relationship == next {
                return Ok(());
            }
            return self.accept(peer, card);
        }
        if self.data.contacts.len() >= CONTACT_LIMIT {
            return Err("O limite de contatos foi atingido.");
        }
        self.update(|data| {
            data.contacts.insert(
                id,
                Contact {
                    card,
                    relationship: next,
                    avatar: None,
                    messages: VecDeque::new(),
                },
            );
        })
    }

    pub fn accept(&mut self, peer: PeerId, card: Card) -> Result<(), &'static str> {
        let card = card.validate()?;
        let id = peer.to_string();
        if !self.data.contacts.contains_key(&id) {
            return Err("Solicitação de amizade não encontrada.");
        }
        self.update(|data| {
            if let Some(contact) = data.contacts.get_mut(&id) {
                contact.card = card;
                contact.relationship = Relationship::Friend;
            }
        })
    }

    pub fn refresh_contact(&mut self, peer: PeerId, card: Card) -> Result<(), &'static str> {
        let card = card.validate()?;
        if self.contact(&peer).is_none() {
            return Err("Contato não encontrado.");
        }
        let id = peer.to_string();
        if self
            .contact(&peer)
            .is_some_and(|contact| contact.card.name == card.name && contact.card.bio == card.bio)
        {
            return Ok(());
        }
        self.update(|data| {
            if let Some(contact) = data.contacts.get_mut(&id) {
                contact.card = card;
            }
        })
    }

    pub fn refresh_avatar(
        &mut self,
        peer: PeerId,
        avatar: Option<Avatar>,
    ) -> Result<(), &'static str> {
        let id = peer.to_string();
        let contact = self
            .data
            .contacts
            .get(&id)
            .ok_or("Contato não encontrado.")?;
        if contact.avatar == avatar {
            return Ok(());
        }
        validate_avatar(&avatar)?;
        self.update(|data| {
            if let Some(contact) = data.contacts.get_mut(&id) {
                contact.avatar = avatar;
            }
        })
    }

    pub fn message(
        &mut self,
        peer: PeerId,
        id: String,
        mut content: wire::Content,
        mine: bool,
    ) -> Result<(), &'static str> {
        content.validate()?;
        if !valid_message_id(&id) {
            return Err("Identificador de mensagem inválido.");
        }
        let contact = self
            .contact(&peer)
            .filter(|contact| contact.relationship == Relationship::Friend)
            .ok_or("Esta pessoa ainda não é sua amiga.")?;
        if contact
            .messages
            .iter()
            .any(|message| message.id == id && message.mine == mine)
        {
            return Ok(());
        }
        let sequence = contact
            .messages
            .back()
            .map_or(1, |message| message.sequence + 1);
        let peer = peer.to_string();
        self.update(|data| {
            if let Some(contact) = data.contacts.get_mut(&peer) {
                if contact.messages.len() == MESSAGE_LIMIT {
                    contact.messages.pop_front();
                }
                contact.messages.push_back(DirectMessage {
                    id,
                    sequence,
                    content,
                    mine,
                });
            }
        })
    }
}

pub fn valid_message_id(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    Invite {
        peer: String,
    },
    Accept {
        peer: String,
    },
    Message {
        peer: String,
        id: String,
        #[serde(flatten)]
        content: wire::Content,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Packet {
    Invite {
        card: Card,
    },
    Accept {
        card: Card,
    },
    Profile {
        card: Card,
    },
    Avatar {
        avatar: Option<Avatar>,
    },
    Message {
        id: String,
        #[serde(flatten)]
        content: wire::Content,
    },
    Media {
        event: call::Event,
    },
    /// Room state authenticated with the invitation's shared secret.
    Room {
        group: String,
        sealed: Vec<u8>,
    },
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Reply {
    pub ok: bool,
    pub card: Option<Card>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<Vec<u8>>,
}

#[derive(Serialize)]
pub struct ContactView {
    pub id: String,
    pub card: Card,
    pub relationship: Relationship,
    #[serde(skip)]
    pub avatar: Option<Avatar>,
    pub online: bool,
    pub in_call: bool,
}

#[derive(Serialize)]
pub struct View {
    pub local: String,
    pub profile: Profile,
    pub contacts: Vec<ContactView>,
    pub messages: VecDeque<DirectMessage>,
}
