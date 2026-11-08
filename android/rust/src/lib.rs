//! Android's small UI bridge; all room and transport logic stays in lira-clean.
use futures::{FutureExt as _, StreamExt as _};
use lira_clean::{
    internet::{Invite, directory, routing::Settings},
    room::{Command, Conversation, Handle, Node},
    wire,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::{runtime::Runtime, sync::oneshot};

#[cfg(target_os = "android")]
mod jni_bridge;

type Result<T> = std::result::Result<T, String>;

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
    runtime: Runtime,
    handle: Handle,
    wake: std::sync::Arc<tokio::sync::Notify>,
    failure: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    testing: bool,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Snapshot { group: Option<String> },
    Create { name: String },
    Join { invite: String },
    Send { group: String, text: String },
    Invite { group: String },
    Leave { group: String },
    Profile,
    SaveName { name: String },
    Catalogs,
    CallAlerts,
    StartCall { group: String },
    EndCall { group: String },
    Configure { config: directory::Config },
    Sync,
}

impl MobileCore {
    pub fn start(path: &Path, test: TestNetwork) -> Result<Self> {
        std::fs::create_dir_all(path).map_err(|_| "Não foi possível abrir o perfil.".to_owned())?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|_| "Não foi possível iniciar a rede.".to_owned())?;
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
            .map_err(|_| {
                "Não foi possível abrir a rede e o perfil. Tente novamente quando houver conexão."
                    .to_owned()
            })?;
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
                .map_err(|_| "Configuração de catálogos inválida.".to_owned())?;
            (
                node.require_internet_groups(None)
                    .map_err(|_| "Não foi possível restaurar as salas.".to_owned())?,
                handle,
            )
        };
        let wake = node.catalog_waker();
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
            runtime,
            handle,
            wake,
            failure,
            testing: test.loopback,
        })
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
            Request::Snapshot { group } => serde_json::to_value(
                self.ask(|reply| {
                    Command::Snapshot(
                        Conversation {
                            group,
                            channel: None,
                        },
                        reply,
                    )
                })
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
            Request::Send { group, text } => {
                let text = wire::chat_text(&text).map_err(str::to_owned)?;
                self.ask(|reply| {
                    Command::Send(
                        Conversation {
                            group: Some(group),
                            channel: None,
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
                if !self.testing {
                    return Err("Comando disponível apenas no participante de teste.".into());
                }
                // Signaling-only, used by the local peer fixture. Android UI
                // never claims to capture audio until its audio backend exists.
                self.ask(|reply| {
                    Command::Call(
                        lira_clean::call::Request {
                            group,
                            session: "aabbccddeeff00112233445566778899".into(),
                            channel: None,
                            action: lira_clean::call::Action::JoinNative,
                        },
                        reply,
                    )
                })
                .await?
                .map_err(room_error)?;
                Ok(Value::Null)
            }
            Request::EndCall { group } => {
                if !self.testing {
                    return Err("Comando disponível apenas no participante de teste.".into());
                }
                self.ask(|reply| {
                    Command::Call(
                        lira_clean::call::Request {
                            group,
                            session: "aabbccddeeff00112233445566778899".into(),
                            channel: None,
                            action: lira_clean::call::Action::Leave,
                        },
                        reply,
                    )
                })
                .await?
                .map_err(room_error)?;
                Ok(Value::Null)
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
