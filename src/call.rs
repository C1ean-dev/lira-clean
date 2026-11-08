use std::{
    collections::{BTreeMap, VecDeque},
    time::Duration,
};

use libp2p::PeerId;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::wire::{self, GENERAL_CHANNEL};

const LOCAL_TTL: Duration = Duration::from_secs(25);
const REMOTE_TTL: Duration = Duration::from_secs(12);
const MAX_PEERS: usize = 16;
const MAX_SIGNALS: usize = 32;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SdpKind {
    Offer,
    Answer,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Description {
    #[serde(rename = "type")]
    kind: SdpKind,
    sdp: String,
    revision: u32,
}

impl Description {
    fn valid(&self) -> bool {
        self.revision > 0 && self.sdp.starts_with("v=0\r\n") && self.sdp.len() <= 20 * 1024
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    Join,
    JoinNative,
    Sync {
        sharing: bool,
        #[serde(default)]
        screen_audio: bool,
        after: u64,
    },
    Leave,
    Signal {
        to: String,
        to_session: String,
        description: Description,
    },
}

#[derive(Deserialize)]
pub struct Request {
    pub group: String,
    pub session: String,
    pub channel: Option<String>,
    #[serde(flatten)]
    pub action: Action,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Presence {
        session: String,
        name: String,
        active: bool,
        #[serde(default = "default_channel")]
        channel: String,
        sharing: bool,
        #[serde(default)]
        screen_audio: bool,
        #[serde(default)]
        native: bool,
    },
    Signal {
        session: String,
        to: String,
        to_session: String,
        description: Description,
    },
}

#[derive(Clone, Serialize)]
pub struct Participant {
    pub id: String,
    pub session: String,
    pub name: String,
    pub sharing: bool,
    pub screen_audio: bool,
    native: bool,
}

#[derive(Serialize)]
pub struct RosterEntry {
    pub id: String,
    pub name: String,
    pub channel: String,
    pub session: String,
}

struct Remote {
    channel: String,
    participant: Participant,
    seen: Instant,
}

struct Local {
    session: String,
    channel: String,
    sharing: bool,
    screen_audio: bool,
    native: bool,
    seen: Instant,
    signals: VecDeque<Signal>,
    sequence: u64,
}

#[derive(Clone, Serialize)]
struct Signal {
    sequence: u64,
    from: String,
    session: String,
    description: Description,
}

#[derive(Default, Serialize)]
pub struct View {
    pub peers: Vec<Participant>,
    signals: Vec<Signal>,
}

#[derive(Default)]
pub struct Call {
    local: Option<Local>,
    remote: BTreeMap<PeerId, Remote>,
    internet: bool,
}

#[derive(Debug)]
pub enum Error {
    Invalid,
    Taken,
    Inactive,
    PeerGone,
}

fn default_channel() -> String {
    GENERAL_CHANNEL.to_owned()
}

fn valid_session(session: &str) -> bool {
    session.len() == 32 && session.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl Call {
    pub(crate) fn internet() -> Self {
        Self {
            internet: true,
            ..Self::default()
        }
    }
    pub fn update(&mut self, name: &str, request: Request) -> Result<(View, Option<Event>), Error> {
        self.expire();
        if !valid_session(&request.session) {
            return Err(Error::Invalid);
        }

        if matches!(request.action, Action::Join | Action::JoinNative) {
            let native = matches!(request.action, Action::JoinNative);
            match &mut self.local {
                Some(local) if local.session != request.session || local.native != native => {
                    return Err(Error::Taken);
                }
                Some(local) => local.seen = Instant::now(),
                None => {
                    self.local = Some(Local {
                        session: request.session,
                        channel: request.channel.unwrap_or_else(default_channel),
                        sharing: false,
                        screen_audio: false,
                        native,
                        seen: Instant::now(),
                        signals: VecDeque::new(),
                        sequence: 0,
                    })
                }
            }
            return Ok((self.view(0), self.presence(name)));
        }

        let local = self
            .local
            .as_mut()
            .filter(|local| local.session == request.session);
        if matches!(request.action, Action::Leave) {
            let event = local.map(|local| Event::Presence {
                session: local.session.clone(),
                name: name.to_owned(),
                active: false,
                channel: local.channel.clone(),
                sharing: false,
                screen_audio: false,
                native: local.native,
            });
            if event.is_some() {
                self.local = None;
            }
            return Ok((View::default(), event));
        }

        let local = local.ok_or(Error::Inactive)?;
        match request.action {
            Action::Sync {
                sharing,
                screen_audio,
                after,
            } => {
                local.seen = Instant::now();
                let screen_audio = sharing && screen_audio;
                let changed = local.sharing != sharing || local.screen_audio != screen_audio;
                local.sharing = sharing;
                local.screen_audio = screen_audio;
                Ok((
                    self.view(after),
                    changed.then(|| self.presence(name)).flatten(),
                ))
            }
            Action::Signal {
                to,
                to_session,
                description,
            } => {
                if !description.valid() {
                    return Err(Error::Invalid);
                }
                let peer = to.parse::<PeerId>().map_err(|_| Error::Invalid)?;
                if self
                    .remote
                    .get(&peer)
                    .is_none_or(|remote| remote.participant.session != to_session)
                {
                    return Err(Error::PeerGone);
                }
                Ok((
                    View::default(),
                    Some(Event::Signal {
                        session: local.session.clone(),
                        to,
                        to_session,
                        description,
                    }),
                ))
            }
            Action::Join | Action::JoinNative | Action::Leave => Err(Error::Invalid),
        }
    }

    pub fn receive(&mut self, local_peer: &PeerId, author: PeerId, event: Event) -> bool {
        self.expire();
        match event {
            Event::Presence {
                session,
                name,
                active,
                channel,
                sharing,
                screen_audio,
                native,
            } if valid_session(&session) => {
                let known = self.remote.get(&author);
                if !active {
                    if known.is_some_and(|remote| remote.participant.session == session) {
                        self.remote.remove(&author);
                    }
                    return false;
                }
                let Ok(name) = wire::nickname(&name) else {
                    return false;
                };
                let Ok(channel) = wire::channel_code(&channel) else {
                    return false;
                };
                let is_new = known.is_none_or(|remote| remote.participant.session != session);
                if !self.internet && known.is_none() && self.remote.len() >= MAX_PEERS {
                    return false;
                }
                self.remote.insert(
                    author,
                    Remote {
                        channel,
                        participant: Participant {
                            id: author.to_string(),
                            session,
                            name,
                            sharing,
                            screen_audio: sharing && screen_audio,
                            native,
                        },
                        seen: Instant::now(),
                    },
                );
                is_new
            }
            Event::Signal {
                session,
                to,
                to_session,
                description,
            } if valid_session(&session) && description.valid() && to == local_peer.to_string() => {
                if let Some(local) = self
                    .local
                    .as_mut()
                    .filter(|local| local.session == to_session)
                {
                    if local.signals.len() == MAX_SIGNALS {
                        local.signals.pop_front();
                    }
                    local.sequence += 1;
                    local.signals.push_back(Signal {
                        sequence: local.sequence,
                        from: author.to_string(),
                        session,
                        description,
                    });
                }
                false
            }
            _ => false,
        }
    }

    pub fn heartbeat(&mut self, name: &str) -> Option<Event> {
        self.expire();
        self.presence(name)
    }

    pub fn presence(&self, name: &str) -> Option<Event> {
        self.local.as_ref().map(|local| Event::Presence {
            session: local.session.clone(),
            name: name.to_owned(),
            active: true,
            channel: local.channel.clone(),
            sharing: local.sharing,
            screen_audio: local.screen_audio,
            native: local.native,
        })
    }

    pub fn has_remote(&mut self) -> bool {
        self.expire();
        !self.remote.is_empty()
    }

    pub fn has_local(&mut self) -> bool {
        self.expire();
        self.local.is_some()
    }

    pub fn roster(&mut self, id: &str, name: &str) -> Vec<RosterEntry> {
        self.expire();
        let local = self.local.iter().map(|local| RosterEntry {
            id: id.to_owned(),
            name: name.to_owned(),
            channel: local.channel.clone(),
            session: local.session.clone(),
        });
        let remote = self.remote.values().map(|remote| RosterEntry {
            id: remote.participant.id.clone(),
            name: remote.participant.name.clone(),
            channel: remote.channel.clone(),
            session: remote.participant.session.clone(),
        });
        local.chain(remote).collect()
    }

    fn expire(&mut self) {
        if self
            .local
            .as_ref()
            .is_some_and(|local| local.seen.elapsed() >= LOCAL_TTL)
        {
            self.local = None;
        }
        self.remote
            .retain(|_, remote| remote.seen.elapsed() < REMOTE_TTL);
    }

    fn view(&self, after: u64) -> View {
        View {
            peers: self
                .remote
                .values()
                .filter(|remote| {
                    self.local
                        .as_ref()
                        .is_some_and(|local| local.native == remote.participant.native)
                })
                .map(|remote| remote.participant.clone())
                .collect(),
            signals: self
                .local
                .iter()
                .flat_map(|local| &local.signals)
                .filter(|signal| signal.sequence > after)
                .cloned()
                .collect(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn request(session: &str, action: Action) -> Request {
        Request {
            group: "sala".into(),
            session: session.into(),
            channel: None,
            action,
        }
    }

    #[test]
    fn routes_signals_to_the_intended_session_and_rejects_stale_tabs() {
        let a = "a".repeat(32);
        let b = "b".repeat(32);
        let c = "c".repeat(32);
        let local = PeerId::random();
        let remote = PeerId::random();
        let mut call = Call::default();
        call.update("Ana", request(&a, Action::Join)).unwrap();
        assert!(matches!(
            call.update("Ana", request(&b, Action::Join)),
            Err(Error::Taken)
        ));
        assert!(call.receive(
            &local,
            remote,
            Event::Presence {
                session: b.clone(),
                name: "Bia".into(),
                active: true,
                channel: "jogos".into(),
                sharing: false,
                screen_audio: false,
                native: false,
            }
        ));
        let roster = call.roster(&local.to_string(), "Ana");
        assert_eq!(roster.len(), 2);
        assert_eq!(roster[0].channel, GENERAL_CHANNEL);
        assert_eq!(roster[1].channel, "jogos");
        let description = Description {
            kind: SdpKind::Offer,
            revision: 1,
            sdp: "v=0\r\n".into(),
        };
        for target in [&c, &a] {
            call.receive(
                &local,
                remote,
                Event::Signal {
                    session: b.clone(),
                    to: local.to_string(),
                    to_session: target.clone(),
                    description: description.clone(),
                },
            );
        }
        let (view, _) = call
            .update(
                "Ana",
                request(
                    &a,
                    Action::Sync {
                        sharing: false,
                        screen_audio: false,
                        after: 0,
                    },
                ),
            )
            .unwrap();
        assert_eq!(view.signals.len(), 1);
        assert_eq!(view.signals[0].from, remote.to_string());
        let (view, _) = call
            .update(
                "Ana",
                request(
                    &a,
                    Action::Sync {
                        sharing: false,
                        screen_audio: false,
                        after: 1,
                    },
                ),
            )
            .unwrap();
        assert!(view.signals.is_empty());
        call.update("Ana", request(&a, Action::Leave)).unwrap();
        assert_eq!(call.roster(&local.to_string(), "Ana").len(), 1);
        assert!(matches!(
            call.update(
                "Ana",
                request(
                    &a,
                    Action::Sync {
                        sharing: false,
                        screen_audio: false,
                        after: 0
                    }
                )
            ),
            Err(Error::Inactive)
        ));
    }
}
