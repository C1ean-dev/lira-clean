//! Android's small UI bridge; all room and transport logic stays in lira-clean.
use futures::{FutureExt as _, StreamExt as _};
use lira_clean::{
    internet::{Invite, directory, routing::Settings},
    media::{Media, link::Kind},
    room::{Command, Conversation, Handle, Node},
    wire,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::{runtime::Runtime, sync::oneshot};

#[cfg(target_os = "android")]
mod jni_bridge;

type Result<T> = std::result::Result<T, String>;
type AudioMixer = Box<dyn Fn(&mut [f32]) + Send>;

fn room_error(error: lira_clean::room::RoomError) -> String {
    use lira_clean::room::RoomError;
    match error {
        RoomError::UnknownGroup => "Sala não encontrada.",
        RoomError::GroupLimit => "Limite de salas atingido.",
        RoomError::UnknownChannel => "Canal não encontrado.",
        RoomError::ChannelLimit => "Limite de canais atingido.",
        RoomError::Social(message) => message,
        RoomError::Call(_) | RoomError::Unavailable => "A operação está indisponível.",
    }
    .into()
}

/// Explicit debug-only configuration supplied by the instrumentation harness.
/// Production never reads endpoints or identities from Android intents.
#[derive(Default)]
pub struct TestNetwork {
    pub catalog: Option<String>,
    pub loopback: bool,
}

pub struct MobileCore {
    h264: bool,
    svc: bool,
    media: Arc<Media>,
    active_call: Arc<Mutex<Option<ActiveCall>>>,
    output_muted: Arc<AtomicBool>,
    mixer: Mutex<AudioMixer>,
    runtime: Runtime,
    handle: Handle,
    wake: std::sync::Arc<tokio::sync::Notify>,
    failure: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

#[derive(Clone)]
struct ActiveCall {
    group: String,
    session: String,
    microphone: bool,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Snapshot {
        group: Option<String>,
        channel: Option<String>,
    },
    Create {
        name: String,
    },
    Join {
        invite: String,
    },
    AddChannel {
        group: String,
        name: String,
    },
    Send {
        group: String,
        channel: Option<String>,
        text: String,
    },
    Invite {
        group: String,
    },
    Leave {
        group: String,
    },
    Profile,
    SaveName {
        name: String,
    },
    Catalogs,
    CallAlerts,
    StartCall {
        group: String,
    },
    EndCall {
        group: String,
    },
    StopAudioCall,
    CallState,
    Microphone {
        enabled: bool,
    },
    OutputMuted {
        muted: bool,
    },
    Configure {
        config: directory::Config,
    },
    Sync,
}

impl MobileCore {
    pub fn start(path: &Path, test: TestNetwork) -> Result<Self> {
        std::fs::create_dir_all(path)
            .map_err(|error| format!("Não foi possível abrir o perfil: {error}"))?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("Não foi possível iniciar o runtime da rede: {error}"))?;
        let (node, handle) = {
            let _entered = runtime.enter();
            let listen = if test.loopback {
                "/ip4/127.0.0.1/udp/0/quic-v1"
            } else {
                "/ip4/0.0.0.0/udp/0/quic-v1"
            };
            let (mut node, handle) = Node::with_internet(
                "sala-lira".into(),
                "Visitante".into(),
                false,
                listen
                    .parse()
                    .map_err(|_| "Endereço de rede inválido.".to_owned())?,
                Vec::new(),
                Some(path),
                Some(if test.loopback {
                    Settings::default().without_port_mapping().with_relay_only()
                } else {
                    Settings::default().without_port_mapping()
                }),
            )
            .map_err(|error| format!("Não foi possível criar o nó P2P: {error:?}"))?;
            // Mobile relaying consumes battery/data; users can enable it explicitly.
            let first_run = !path.join("p2p-catalogs.json").exists();
            let mut config = node.catalog_config();
            if first_run {
                config.offer_relay = false;
            }
            if let Some(url) = test.catalog {
                config.sources = vec![directory::Source { url, enabled: true }];
            }
            node = node
                .with_catalog_config(config)
                .map_err(|error| format!("Configuração de catálogos inválida: {error}"))?;
            (
                node.require_internet_groups(None)
                    .map_err(|error| format!("Não foi possível restaurar as salas: {error}"))?,
                handle,
            )
        };
        let wake = node.catalog_waker();
        let media = Arc::new(
            Media::new(
                runtime.handle().clone(),
                node.native_identity().public().to_peer_id(),
                node.native_streams(),
                false,
                node.native_identity(),
                vec![],
            )
            .map_err(|error| format!("Não foi possível iniciar o áudio: {error}"))?,
        );
        let active_call = Arc::new(Mutex::new(None::<ActiveCall>));
        let output_muted = Arc::new(AtomicBool::new(test.loopback));
        let mixer =
            Mutex::new(Box::new(media.mixer(false, output_muted.clone()))
                as Box<dyn Fn(&mut [f32]) + Send>);
        let failure = std::sync::Arc::new(std::sync::Mutex::new(None));
        let failed = failure.clone();
        runtime.spawn(async move {
            if node.run().await.is_err()
                && let Ok(mut message) = failed.lock()
            {
                *message = Some(
                    "A rede foi interrompida. Feche e abra o aplicativo para reconectar.".into(),
                );
            }
        });
        runtime.spawn({
            let media = media.clone();
            let active = active_call.clone();
            let handle = handle.clone();
            async move {
                loop {
                    let current = active.lock().ok().and_then(|call| call.clone());
                    if let Some(call) = current {
                        let (reply, result) = oneshot::channel();
                        if handle
                            .send(Command::Call(
                                lira_clean::call::Request {
                                    group: call.group.clone(),
                                    session: call.session.clone(),
                                    channel: None,
                                    action: lira_clean::call::Action::Sync {
                                        sharing: false,
                                        screen_audio: false,
                                        after: 0,
                                    },
                                },
                                reply,
                            ))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        if let Ok(Ok(view)) = result.await {
                            let (reply, result) = oneshot::channel();
                            if handle
                                .send(Command::GroupInvite(call.group.clone(), reply))
                                .await
                                .is_err()
                            {
                                break;
                            }
                            if let Ok(invite) = result.await {
                                // Serialize sync and leaving so a late network response
                                // cannot recreate an ended audio session.
                                if let Ok(current) = active.lock()
                                    && current
                                        .as_ref()
                                        .is_some_and(|value| value.session == call.session)
                                {
                                    let _ = media.sync(&call.session, view.peers, invite);
                                }
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(700)).await;
                }
            }
        });
        let worker = handle.clone();
        let notified = wake.clone();
        runtime.spawn(async move {
            loop {
                let (reply, result) = oneshot::channel();
                if worker.send(Command::DirectorySync(reply)).await.is_err() {break;}
                let Ok((config, document)) = result.await else {break;};
                let mut jobs = futures::stream::iter(config.sources.into_iter().filter(|source|source.enabled).map(|source| {
                    let document=document.clone();
                    async move {
                        let url=source.url;
                        let target=url.clone();
                        let result=tokio::task::spawn_blocking(move ||directory::exchange(&target,&document)).await;
                        (url,result)
                    }
                })).buffer_unordered(3);
                while let Some((source,result))=jobs.next().await {
                    if let Ok((document,status))=result && worker.send(Command::MergeDirectory {source,document,status}).await.is_err() {return;}
                }
                tokio::select! {_=tokio::time::sleep(Duration::from_secs(60))=>{},_=notified.notified()=>{}}
                tokio::time::sleep(Duration::from_secs(1)).await;
                let _=notified.notified().now_or_never();
            }
        });
        Ok(Self {
            h264: false,
            svc: cfg!(not(target_os = "android")),
            media,
            active_call,
            output_muted,
            mixer,
            runtime,
            handle,
            wake,
            failure,
        })
    }

    pub fn capture(&self, samples: &[i16]) {
        if samples.len() != 480 {
            return;
        }
        if let Ok(active) = self.active_call.lock()
            && active.as_ref().is_some_and(|call| call.microphone)
        {
            self.media.outgoing().media(
                Kind::Mic,
                samples
                    .iter()
                    .flat_map(|sample| sample.to_le_bytes())
                    .collect(),
            );
        }
    }
    pub fn playback(&self) -> Vec<i16> {
        let mut samples = [0.0_f32; 480];
        if let Ok(mixer) = self.mixer.lock() {
            mixer(&mut samples);
        }
        samples
            .iter()
            .map(|sample| (sample.clamp(-1.0, 1.0) * 32767.0) as i16)
            .collect()
    }
    fn call_state(&self) -> Value {
        let active = self.active_call.lock().ok().and_then(|value| value.clone());
        let peers = self.media.peers();
        let connected = peers
            .iter()
            .filter(|peer| peer.online.load(Relaxed))
            .count();
        let peers: Vec<_> = peers
            .iter()
            .filter_map(|peer| {
                let incoming = peer.incoming.lock().ok()?;
                let (fps, bytes) = incoming.picture_rates();
                Some(json!({
                    "id": peer.person.id,
                    "name": peer.person.name,
                    "connected": peer.online.load(Relaxed),
                    "reconnecting": peer.waiting_for_live.load(Relaxed),
                    "level": incoming.voice_level,
                    "sharing": incoming.sharing,
                    "screen_level": incoming.window_level,
                    "common_clock": incoming.screen_uses_common_clock(),
                    "data_channel": incoming.screen_datagram,
                    "enhancement": incoming.receiving_enhancement(),
                    "waiting_keyframe": incoming.waiting_for_keyframe(),
                    "fps": fps,
                    "kbps": bytes * 8 / 1000,
                }))
            })
            .collect();
        json!({
            "active": active.is_some(),
            "group": active.as_ref().map(|value| &value.group),
            "microphone": active.as_ref().is_some_and(|value| value.microphone),
            "output_muted": self.output_muted.load(Relaxed),
            "connected": connected,
            "peers": peers,
        })
    }

    #[cfg(target_os = "android")]
    fn take_screen_frame(&self, id: &str, full: bool) -> Option<Vec<u8>> {
        self.media.set_video_detail(id, full);
        self.media
            .peers()
            .into_iter()
            .find(|peer| peer.person.id == id)?
            .incoming
            .lock()
            .ok()?
            .take_picture()
    }

    #[cfg(target_os = "android")]
    fn invalidate_screen_frame(&self, id: &str) {
        if let Some(peer) = self
            .media
            .peers()
            .into_iter()
            .find(|peer| peer.person.id == id)
            && let Ok(mut incoming) = peer.incoming.lock()
        {
            incoming.invalidate_video();
        }
    }

    /// Host-only helper used by the Android instrumentation peer.
    #[cfg(not(target_os = "android"))]
    pub fn fixture_output(&self) -> Option<lira_clean::media::link::Outgoing> {
        self.active_call.lock().ok()?.as_ref()?;
        Some(self.media.outgoing())
    }

    #[cfg(not(target_os = "android"))]
    pub fn fixture_keyframe_requests(&self) -> Option<Arc<std::sync::atomic::AtomicU64>> {
        self.media.keyframe_requests()
    }

    #[cfg(not(target_os = "android"))]
    pub fn fixture_datagrams(&self, enabled: bool) {
        self.media.set_datagrams(enabled);
    }

    async fn ask<T>(&self, command: impl FnOnce(oneshot::Sender<T>) -> Command) -> Result<T> {
        let (reply, result) = oneshot::channel();
        self.handle
            .send(command(reply))
            .await
            .map_err(|_| "Rede indisponível.".to_owned())?;
        tokio::time::timeout(Duration::from_secs(5), result)
            .await
            .map_err(|_| "A rede demorou para responder. Tente novamente.".to_owned())?
            .map_err(|_| "Rede indisponível.".to_owned())
    }

    pub fn request(&self, input: &str) -> Value {
        if input.len() > 64 * 1024 {
            return json!({"ok":false,"error":"Solicitação muito grande."});
        }
        let result = self.runtime.block_on(async {
            if let Some(message) = self
                .failure
                .lock()
                .map_err(|_| "Rede indisponível.")?
                .clone()
            {
                return Err(message);
            }
            let request: Request =
                serde_json::from_str(input).map_err(|_| "Solicitação inválida.".to_owned())?;
            self.execute(request).await
        });
        match result {
            Ok(data) => json!({"ok":true,"data":data}),
            Err(error) => json!({"ok":false,"error":error}),
        }
    }

    async fn execute(&self, request: Request) -> Result<Value> {
        match request {
            Request::Snapshot { group, channel } => serde_json::to_value(
                self.ask(|reply| Command::Snapshot(Conversation { group, channel }, reply))
                    .await?,
            )
            .map_err(|_| "Resposta inválida.".into()),
            Request::Create { name } => {
                let invite = Invite::create(&name).map_err(str::to_owned)?;
                let group = invite.group_id();
                self.ask(|reply| Command::JoinInternet(invite, reply))
                    .await?
                    .map_err(room_error)?;
                Ok(json!({"group":group}))
            }
            Request::Join { invite } => {
                let invite = Invite::parse(&invite).map_err(str::to_owned)?;
                let group = invite.group_id();
                self.ask(|reply| Command::JoinInternet(invite, reply))
                    .await?
                    .map_err(room_error)?;
                Ok(json!({"group":group}))
            }
            Request::AddChannel { group, name } => {
                let channel = wire::channel_code(name.trim()).map_err(str::to_owned)?;
                self.ask(|reply| Command::AddChannel(group, channel, reply))
                    .await?
                    .map_err(room_error)?;
                Ok(Value::Null)
            }
            Request::Send {
                group,
                channel,
                text,
            } => {
                let text = wire::chat_text(&text).map_err(str::to_owned)?;
                self.ask(|reply| {
                    Command::Send(
                        Conversation {
                            group: Some(group),
                            channel,
                        },
                        wire::Content::text(text),
                        reply,
                    )
                })
                .await?
                .map_err(room_error)?;
                Ok(Value::Null)
            }
            Request::Invite { group } => Ok(
                json!({"invite":self.ask(|reply|Command::CopyInvite(group,reply)).await?.ok_or("Sala não encontrada.")?}),
            ),
            Request::Leave { group } => {
                let in_call = self
                    .active_call
                    .lock()
                    .map_err(|_| "Chamada indisponível.")?
                    .as_ref()
                    .is_some_and(|call| call.group == group);
                if in_call {
                    Box::pin(self.execute(Request::EndCall {
                        group: group.clone(),
                    }))
                    .await?;
                }
                self.ask(|reply| Command::LeaveGroup(group, reply))
                    .await?
                    .map_err(room_error)?;
                Ok(Value::Null)
            }
            Request::Profile => serde_json::to_value(
                self.ask(|reply| Command::SocialView(None, reply))
                    .await?
                    .profile,
            )
            .map_err(|_| "Resposta inválida.".into()),
            Request::SaveName { name } => {
                let name = wire::nickname(&name).map_err(str::to_owned)?;
                let mut profile = self
                    .ask(|reply| Command::SocialView(None, reply))
                    .await?
                    .profile;
                profile.card.name = name;
                self.ask(|reply| Command::SaveProfile(profile, reply))
                    .await?
                    .map_err(room_error)?;
                Ok(Value::Null)
            }
            Request::Catalogs => serde_json::to_value(self.ask(Command::DirectoryView).await?)
                .map_err(|_| "Resposta inválida.".into()),
            Request::CallAlerts => serde_json::to_value(self.ask(Command::IncomingCalls).await?)
                .map_err(|_| "Resposta inválida.".into()),
            Request::StartCall { group } => {
                let current = self
                    .active_call
                    .lock()
                    .map_err(|_| "Chamada indisponível.")?
                    .clone();
                if let Some(current) = current {
                    if current.group == group {
                        return Ok(self.call_state());
                    }
                    return Err("Saia da chamada atual antes de entrar em outra sala.".into());
                }
                use ring::rand::{SecureRandom as _, SystemRandom};
                let mut bytes = [0_u8; 16];
                SystemRandom::new()
                    .fill(&mut bytes)
                    .map_err(|_| "Não foi possível criar a sessão.")?;
                let session = bytes
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>();
                self.ask(|reply| {
                    Command::Call(
                        lira_clean::call::Request {
                            group: group.clone(),
                            session: session.clone(),
                            channel: None,
                            action: lira_clean::call::Action::JoinNative {
                                h264: self.h264,
                                interframe: self.h264,
                                svc: self.svc,
                            },
                        },
                        reply,
                    )
                })
                .await?
                .map_err(room_error)?;
                let invite = self
                    .ask(|reply| Command::GroupInvite(group.clone(), reply))
                    .await?;
                self.media
                    .sync(&session, vec![], invite)
                    .map_err(|error| error.to_string())?;
                *self
                    .active_call
                    .lock()
                    .map_err(|_| "Chamada indisponível.")? = Some(ActiveCall {
                    group,
                    session,
                    microphone: false,
                });
                Ok(self.call_state())
            }
            Request::EndCall { group } => {
                let current = self
                    .active_call
                    .lock()
                    .map_err(|_| "Chamada indisponível.")?
                    .clone();
                let Some(current) = current else {
                    return Ok(self.call_state());
                };
                if current.group != group {
                    return Err("A chamada está em outra sala.".into());
                }
                self.ask(|reply| {
                    Command::Call(
                        lira_clean::call::Request {
                            group,
                            session: current.session,
                            channel: None,
                            action: lira_clean::call::Action::Leave,
                        },
                        reply,
                    )
                })
                .await?
                .map_err(room_error)?;
                *self
                    .active_call
                    .lock()
                    .map_err(|_| "Chamada indisponível.")? = None;
                self.media.clear();
                Ok(self.call_state())
            }
            Request::CallState => Ok(self.call_state()),
            Request::StopAudioCall => {
                let current = self
                    .active_call
                    .lock()
                    .map_err(|_| "Chamada indisponível.")?
                    .clone();
                if let Some(call) = current {
                    Box::pin(self.execute(Request::EndCall { group: call.group })).await
                } else {
                    Ok(self.call_state())
                }
            }
            Request::Microphone { enabled } => {
                let mut active = self
                    .active_call
                    .lock()
                    .map_err(|_| "Chamada indisponível.")?;
                let call = active.as_mut().ok_or("Entre na chamada primeiro.")?;
                self.media
                    .outgoing()
                    .control(if enabled {
                        Kind::OpenMic
                    } else {
                        Kind::MuteMic
                    })
                    .map_err(|error| error.to_string())?;
                call.microphone = enabled;
                drop(active);
                Ok(self.call_state())
            }
            Request::OutputMuted { muted } => {
                self.output_muted.store(muted, Relaxed);
                Ok(self.call_state())
            }
            Request::Configure { config } => {
                self.ask(|reply| Command::ConfigureDirectory(config, reply))
                    .await?
                    .map_err(room_error)?;
                Ok(Value::Null)
            }
            Request::Sync => {
                self.wake.notify_one();
                Ok(Value::Null)
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn mobile_profile_rooms_invites_and_catalogs_survive_restart_and_validate_inputs() {
        let profile = tempfile::tempdir().unwrap();
        let core = MobileCore::start(
            profile.path(),
            TestNetwork {
                loopback: true,
                catalog: Some("http://127.0.0.1:1/catalog".into()),
            },
        )
        .unwrap();
        assert_eq!(
            core.request(r#"{"action":"profile"}"#)["data"]["name_selected"],
            false
        );
        assert_eq!(
            core.request(r#"{"action":"save_name","name":"   "}"#)["ok"],
            false
        );
        assert_eq!(
            core.request(r#"{"action":"profile"}"#)["data"]["name_selected"],
            false
        );
        assert_eq!(
            core.request(r#"{"action":"save_name","name":"Mika Android"}"#)["ok"],
            true
        );
        let created = core.request(r#"{"action":"create","name":"Sala Android"}"#);
        let group = created["data"]["group"].as_str().unwrap();
        let invite =
            core.request(&json!({"action":"invite","group":group}).to_string())["data"]["invite"]
                .as_str()
                .unwrap()
                .to_owned();
        assert!(Invite::parse(&invite).is_ok());
        assert_eq!(
            core.request(
                &json!({"action":"send","group":group,"text":"Olá do Android"}).to_string()
            )["ok"],
            true
        );
        assert_eq!(
            core.request(&json!({"action":"snapshot","group":group}).to_string())["data"]["messages"]
                [0]["text"],
            "Olá do Android"
        );
        assert_eq!(
            core.request(r#"{"action":"join","invite":"inválido"}"#)["ok"],
            false
        );
        assert_eq!(
            core.request(&json!({"action":"send","group":group,"text":""}).to_string())["ok"],
            false
        );
        let peer = core.request(r#"{"action":"snapshot"}"#)["data"]["local"]["id"].clone();
        let joined = core.request(&json!({"action":"start_call","group":group}).to_string());
        assert_eq!(joined["ok"], true);
        assert_eq!(joined["data"]["active"], true);
        assert_eq!(joined["data"]["microphone"], false);
        assert_eq!(
            core.request(r#"{"action":"microphone","enabled":true}"#)["data"]["microphone"],
            true
        );
        core.capture(&[0; 480]);
        assert_eq!(core.playback(), vec![0; 480]); // isolated tests never reach physical output
        assert_eq!(
            core.request(r#"{"action":"stop_audio_call"}"#)["data"]["active"],
            false
        );
        assert_eq!(
            core.request(r#"{"action":"microphone","enabled":true}"#)["ok"],
            false
        );
        drop(core);
        let restored = MobileCore::start(
            profile.path(),
            TestNetwork {
                loopback: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            restored.request(r#"{"action":"profile"}"#)["data"]["name_selected"],
            true
        );
        assert_eq!(
            restored.request(r#"{"action":"profile"}"#)["data"]["name"],
            "Mika Android"
        );
        assert_eq!(
            restored.request(r#"{"action":"snapshot"}"#)["data"]["local"]["id"],
            peer
        );
        let view = restored.request(r#"{"action":"snapshot"}"#);
        assert!(
            view["data"]["groups"]
                .as_array()
                .unwrap()
                .iter()
                .any(|room| room["code"] == group)
        );
        assert_eq!(
            restored.request(r#"{"action":"catalogs"}"#)["data"]["config"]["offer_relay"],
            false
        );
    }
}
