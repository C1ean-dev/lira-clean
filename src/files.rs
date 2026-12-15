//! Transferência de arquivos do chat (grupo e DM), compartilhada
//! entre desktop e Android: mesmo protocolo, mesmos limites.
//!
//! `/lira-clean/chat-file/1`: anexo de canal/DM servido a quem tem o
//! id (e, na DM, só ao destinatário). `/lira-clean/chat-file/2`: anexo
//! de grupo de internet com prova do convite (`file_proof`), retomada
//! por offset+prefixo e recusa de downgrade para o protocolo antigo.

use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use crate::{
    internet::Invite,
    room::{Command, Conversation, Handle, RoomError},
    social::Action,
    wire::{self, Attachment, Content, MAX_ATTACHMENT_BYTES},
};
use futures::{AsyncRead, AsyncReadExt, AsyncWriteExt, StreamExt};
use libp2p::{PeerId, StreamProtocol, swarm::Stream};
use libp2p_stream::Control;
use sha2::{Digest, Sha256};
use tokio::{
    fs::{self, File},
    io::{AsyncSeekExt as _, AsyncWriteExt as _},
    sync::{Semaphore, oneshot},
    time::timeout,
};
use tokio_util::compat::TokioAsyncReadCompatExt as _;

const PROTOCOL: StreamProtocol = StreamProtocol::new("/lira-clean/chat-file/1");
const PRIVATE_PROTOCOL: StreamProtocol = StreamProtocol::new("/lira-clean/chat-file/2");
const HANDSHAKE: Duration = Duration::from_secs(15);
const TRANSFER: Duration = Duration::from_secs(600);

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn random_id() -> io::Result<String> {
    let mut bytes = [0_u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
        .map_err(|_| io::Error::other("aleatoriedade indisponível"))?;
    Ok(hex(&bytes))
}

fn room_error(error: RoomError) -> String {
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

/// Arquivo temporário no mesmo diretório do destino (rename atômico),
/// sem dependência nova: some no `Drop` se não for persistido.
struct TempFile {
    path: PathBuf,
    persisted: bool,
}

impl TempFile {
    fn new_in(directory: &Path) -> io::Result<Self> {
        for _ in 0..16 {
            let path = directory.join(format!(".lira-tmp-{}", random_id()?));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => {
                    return Ok(Self {
                        path,
                        persisted: false,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other(
            "não foi possível criar arquivo temporário",
        ))
    }

    fn reopen(&self) -> io::Result<std::fs::File> {
        std::fs::OpenOptions::new().write(true).open(&self.path)
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn persist(mut self, destination: impl AsRef<Path>) -> io::Result<()> {
        std::fs::rename(&self.path, destination.as_ref())?;
        self.persisted = true;
        Ok(())
    }

    fn persist_noclobber(mut self, destination: &Path) -> io::Result<()> {
        std::fs::hard_link(&self.path, destination)?;
        let _ = std::fs::remove_file(&self.path);
        self.persisted = true;
        Ok(())
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if !self.persisted {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub enum Destination {
    Channel(Conversation),
    Friend(String),
}

#[derive(Clone)]
pub struct Files {
    directory: PathBuf,
    control: Control,
    local: PeerId,
}

impl Files {
    pub fn new(
        runtime: &tokio::runtime::Handle,
        directory: PathBuf,
        mut control: Control,
        handle: Handle,
        local: PeerId,
        test_rate: Option<u64>,
    ) -> io::Result<Self> {
        let mut incoming = control.accept(PROTOCOL).map_err(io::Error::other)?;
        let mut private = control.accept(PRIVATE_PROTOCOL).map_err(io::Error::other)?;
        let files = Self {
            directory,
            control,
            local,
        };
        let directory = files.directory.clone();
        runtime.spawn(async move {
            let permits = Arc::new(Semaphore::new(4));
            loop {
                let (peer, stream, secured) = tokio::select! {
                    connection = incoming.next() => match connection {
                        Some((peer, stream)) => (peer, stream, false), None => break,
                    },
                    connection = private.next() => match connection {
                        Some((peer, stream)) => (peer, stream, true), None => break,
                    },
                };
                if let Ok(permit) = permits.clone().try_acquire_owned() {
                    let directory = directory.clone();
                    let handle = handle.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        if secured {
                            let _ = timeout(
                                TRANSFER,
                                serve_private(&directory, &handle, peer, stream, test_rate),
                            )
                            .await;
                        } else {
                            let _ =
                                timeout(TRANSFER, serve(&directory, peer, stream, test_rate)).await;
                        }
                    });
                }
            }
        });
        Ok(files)
    }

    pub async fn send(
        &self,
        handle: &Handle,
        destination: &Destination,
        path: &Path,
    ) -> Result<(), String> {
        let recipient = match destination {
            Destination::Channel(_) => "",
            Destination::Friend(peer) => peer,
        };
        let scope = match destination {
            Destination::Channel(Conversation {
                group: Some(group), ..
            }) if group.starts_with("internet/") => {
                if group_invite(handle, group.clone()).await?.is_none() {
                    return Err("Convite do grupo indisponível.".into());
                }
                Some(group.clone())
            }
            _ => None,
        };
        let attachment = self
            .stage(path, recipient, scope.as_deref())
            .await
            .map_err(|error| error.to_string())?;
        let id = attachment.id.clone();
        let content = Content {
            text: String::new(),
            attachment: Some(attachment),
        };
        let (reply, result) = oneshot::channel();
        let command = match destination {
            Destination::Channel(Conversation { group, channel }) => Command::Send(
                Conversation {
                    group: group.clone(),
                    channel: channel.clone(),
                },
                content,
                reply,
            ),
            Destination::Friend(peer) => Command::SocialAction(
                Action::Message {
                    peer: peer.clone(),
                    id,
                    content,
                },
                reply,
            ),
        };
        handle
            .send(command)
            .await
            .map_err(|_| "Nó P2P indisponível.".to_owned())?;
        result
            .await
            .map_err(|_| "Nó P2P indisponível.".to_owned())?
            .map_err(room_error)
    }

    async fn stage(
        &self,
        path: &Path,
        recipient: &str,
        scope: Option<&str>,
    ) -> io::Result<Attachment> {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| io::Error::other("Nome de arquivo inválido."))?;
        let metadata = fs::metadata(path).await?;
        if !metadata.is_file() || metadata.len() > MAX_ATTACHMENT_BYTES {
            return Err(io::Error::other("Escolha um arquivo de até 100 MB."));
        }
        fs::create_dir_all(&self.directory).await?;
        let input = File::open(path).await?.compat();
        let temporary = TempFile::new_in(&self.directory)?;
        let output = File::from_std(temporary.reopen()?);
        let (size, sha256) = copy_file(input, output, MAX_ATTACHMENT_BYTES).await?;
        let attachment = Attachment {
            id: random_id()?,
            name: name.to_owned(),
            size,
            sha256,
        };
        attachment.validate().map_err(io::Error::other)?;
        let data = self.directory.join(&attachment.id);
        temporary.persist_noclobber(&data)?;
        if let Err(error) = fs::write(data.with_extension("peer"), recipient).await {
            let _ = fs::remove_file(data).await;
            return Err(error);
        }
        if let Some(scope) = scope
            && let Err(error) = fs::write(data.with_extension("scope"), scope).await
        {
            let _ = fs::remove_file(data.with_extension("peer")).await;
            let _ = fs::remove_file(data).await;
            return Err(error);
        }
        Ok(attachment)
    }

    pub async fn download(
        mut self,
        author: Option<PeerId>,
        attachment: Attachment,
        path: PathBuf,
        invite: Option<Invite>,
    ) -> io::Result<()> {
        attachment.validate().map_err(io::Error::other)?;
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("Destino inválido."))?;
        let temporary = TempFile::new_in(parent)?;
        let size = attachment.size;
        if let (Some(peer), Some(invite)) = (author, invite) {
            timeout(
                TRANSFER,
                self.resume_private(peer, &invite, &attachment, temporary.path()),
            )
            .await??;
            temporary.persist(path)?;
            return Ok(());
        }
        let output = File::from_std(temporary.reopen()?);
        let (received, digest) = if let Some(peer) = author {
            let mut stream = timeout(HANDSHAKE, self.control.open_stream(peer, PROTOCOL))
                .await
                .map_err(|_| io::Error::other("O remetente não respondeu."))?
                .map_err(|_| {
                    io::Error::other("O remetente está offline ou o arquivo está indisponível.")
                })?;
            timeout(HANDSHAKE, async {
                stream.write_all(attachment.id.as_bytes()).await?;
                stream.flush().await?;
                let mut status = [0];
                stream.read_exact(&mut status).await?;
                if status != [1] {
                    return Err(io::Error::other("Arquivo indisponível no remetente."));
                }
                Ok(())
            })
            .await??;
            timeout(TRANSFER, copy_file(stream, output, size)).await??
        } else {
            let input = File::open(self.directory.join(&attachment.id))
                .await?
                .compat();
            copy_file(input, output, size).await?
        };
        if received != size || !digest.eq_ignore_ascii_case(&attachment.sha256) {
            return Err(io::Error::other(
                "O arquivo recebido está incompleto ou corrompido.",
            ));
        }
        temporary.persist(path)?;
        Ok(())
    }

    async fn resume_private(
        &mut self,
        peer: PeerId,
        invite: &Invite,
        attachment: &Attachment,
        path: &Path,
    ) -> io::Result<()> {
        let mut attempts = 0;
        loop {
            let (offset, prefix) = digest_file(path).await?;
            if offset > attachment.size {
                return Err(io::Error::other("Arquivo parcial inválido."));
            }
            let transfer = async {
                let stream = timeout(HANDSHAKE, async {
                    let mut stream = self
                        .control
                        .open_stream(peer, PRIVATE_PROTOCOL)
                        .await
                        .map_err(|_| {
                            io::Error::new(io::ErrorKind::NotConnected, "Remetente indisponível.")
                        })?;
                    let mut request = attachment.id.as_bytes().to_vec();
                    request.extend(offset.to_be_bytes());
                    request.extend(prefix);
                    stream.write_all(&request).await?;
                    stream.flush().await?;
                    let mut challenge = [0; 32];
                    stream.read_exact(&mut challenge).await?;
                    request.extend(self.local.to_bytes());
                    stream
                        .write_all(&invite.file_proof(&challenge, &request))
                        .await?;
                    stream.flush().await?;
                    let mut status = [0];
                    stream.read_exact(&mut status).await?;
                    if status != [1] {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "Acesso ao arquivo recusado.",
                        ));
                    }
                    Ok::<_, io::Error>(stream)
                })
                .await
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        "O remetente demorou a autenticar a transferência.",
                    )
                })??;
                let output = fs::OpenOptions::new().append(true).open(path).await?;
                let (copied, _) = copy_file(stream, output, attachment.size - offset).await?;
                if copied != attachment.size - offset {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Transferência interrompida.",
                    ));
                }
                Ok(())
            };
            let result = transfer.await;
            match result {
                Ok(()) => {
                    let (received, hash) = digest_file(path).await?;
                    if received == attachment.size
                        && hex(&hash).eq_ignore_ascii_case(&attachment.sha256)
                    {
                        return Ok(());
                    }
                    return Err(io::Error::other(
                        "O arquivo recebido está incompleto ou corrompido.",
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Err(error),
                _ if attempts >= 20 => {
                    return Err(io::Error::other(
                        "A transferência foi interrompida. Tente novamente.",
                    ));
                }
                _ => {
                    attempts += 1;
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }
}

async fn serve(
    directory: &Path,
    peer: PeerId,
    mut stream: Stream,
    test_rate: Option<u64>,
) -> io::Result<()> {
    let mut id = [0; 32];
    timeout(HANDSHAKE, stream.read_exact(&mut id)).await??;
    let id = std::str::from_utf8(&id)
        .ok()
        .filter(|id| wire::valid_attachment_id(id))
        .ok_or_else(|| io::Error::other("Identificador de anexo inválido."))?;
    let path = directory.join(id);
    let allowed = fs::read_to_string(path.with_extension("peer"))
        .await
        .is_ok_and(|recipient| recipient.is_empty() || recipient == peer.to_string());
    let input = if allowed && !fs::try_exists(path.with_extension("scope")).await? {
        File::open(path).await.ok()
    } else {
        None
    };
    if let Some(input) = input {
        stream.write_all(&[1]).await?;
        send_file(
            input.compat().take(MAX_ATTACHMENT_BYTES),
            &mut stream,
            test_rate,
        )
        .await?;
    } else {
        stream.write_all(&[0]).await?;
    }
    stream.close().await
}

async fn group_invite(handle: &Handle, group: String) -> Result<Option<Invite>, String> {
    let (reply, result) = oneshot::channel();
    handle
        .send(Command::GroupInvite(group, reply))
        .await
        .map_err(|_| "Nó P2P indisponível.".to_owned())?;
    timeout(Duration::from_secs(3), result)
        .await
        .map_err(|_| "O nó P2P demorou a responder.".to_owned())?
        .map_err(|_| "Nó P2P indisponível.".to_owned())
}

async fn serve_private(
    directory: &Path,
    handle: &Handle,
    peer: PeerId,
    mut stream: Stream,
    test_rate: Option<u64>,
) -> io::Result<()> {
    let mut request = [0; 72];
    timeout(HANDSHAKE, stream.read_exact(&mut request)).await??;
    let mut challenge = [0; 32];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut challenge)
        .map_err(|_| io::Error::other("aleatoriedade indisponível"))?;
    stream.write_all(&challenge).await?;
    stream.flush().await?;
    let mut proof = [0; 32];
    timeout(HANDSHAKE, stream.read_exact(&mut proof)).await??;
    let id = std::str::from_utf8(&request[..32])
        .ok()
        .filter(|id| wire::valid_attachment_id(id));
    let authorized = async {
        let id = id.ok_or_else(|| io::Error::other("Anexo inválido."))?;
        let path = directory.join(id);
        let scope = fs::read_to_string(path.with_extension("scope")).await?;
        let invite = group_invite(handle, scope)
            .await
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("Grupo indisponível."))?;
        let mut bound_request = request.to_vec();
        bound_request.extend(peer.to_bytes());
        if !invite.verify_file_proof(&challenge, &bound_request, &proof) {
            return Err(io::Error::other("Acesso recusado."));
        }
        let offset = u64::from_be_bytes(request[32..40].try_into().map_err(io::Error::other)?);
        let metadata = fs::metadata(&path).await?;
        if metadata.len() > MAX_ATTACHMENT_BYTES || offset > metadata.len() {
            return Err(io::Error::other("Trecho inválido."));
        }
        let (read, hash) = digest_prefix(&path, offset).await?;
        if read != offset || hash.as_slice() != &request[40..] {
            return Err(io::Error::other("Trecho inválido."));
        }
        let mut input = File::open(path).await?;
        input.seek(std::io::SeekFrom::Start(offset)).await?;
        Ok::<_, io::Error>((input, metadata.len() - offset))
    }
    .await;
    match authorized {
        Ok((input, remaining)) => {
            stream.write_all(&[1]).await?;
            send_file(input.compat().take(remaining), &mut stream, test_rate).await?;
        }
        Err(_) => {
            stream.write_all(&[0]).await?;
        }
    }
    stream.close().await
}

async fn send_file(
    mut input: impl AsyncRead + Unpin,
    output: &mut Stream,
    test_rate: Option<u64>,
) -> io::Result<()> {
    let Some(rate) = test_rate.filter(|rate| *rate > 0) else {
        futures::io::copy(input, output).await?;
        return Ok(());
    };
    let started = tokio::time::Instant::now();
    let mut sent = 0_u64;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = input.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        output.write_all(&buffer[..read]).await?;
        output.flush().await?;
        sent += read as u64;
        tokio::time::sleep_until(started + Duration::from_secs_f64(sent as f64 / rate as f64))
            .await;
    }
}

async fn digest_file(path: &Path) -> io::Result<(u64, [u8; 32])> {
    digest_prefix(path, MAX_ATTACHMENT_BYTES + 1).await
}

async fn digest_prefix(path: &Path, limit: u64) -> io::Result<(u64, [u8; 32])> {
    let mut input = File::open(path).await?;
    let mut hash = Sha256::new();
    let mut count = 0;
    let mut buffer = vec![0; 64 * 1024];
    while count < limit {
        let maximum = (limit - count).min(buffer.len() as u64) as usize;
        let read = tokio::io::AsyncReadExt::read(&mut input, &mut buffer[..maximum]).await?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
        count += read as u64;
    }
    Ok((count, hash.finalize().into()))
}

async fn copy_file(
    mut input: impl AsyncRead + Unpin,
    mut output: File,
    limit: u64,
) -> io::Result<(u64, String)> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut size = 0;
    loop {
        let read = match timeout(Duration::from_secs(30), input.read(&mut buffer)).await {
            Ok(Ok(read)) => read,
            Ok(Err(error)) => {
                output.flush().await?;
                return Err(error);
            }
            Err(_) => {
                output.flush().await?;
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "A transferência parou de receber dados.",
                ));
            }
        };
        if read == 0 {
            break;
        }
        size += read as u64;
        if size > limit {
            return Err(io::Error::other("O arquivo excede o tamanho permitido."));
        }
        let bytes = &buffer[..read];
        hash.update(bytes);
        output.write_all(bytes).await?;
    }
    output.flush().await?;
    output.sync_all().await?;
    Ok((size, hex(&hash.finalize())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{internet::routing::Settings, room::Node};

    #[tokio::test]
    async fn private_attachment_rejects_wrong_secret_and_legacy_downgrade() {
        let data = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let (sender, sender_handle) = Node::with_internet(
            "local".into(),
            "Remetente".into(),
            false,
            format!("/ip4/127.0.0.1/tcp/{port}").parse().unwrap(),
            vec![],
            None,
            Some(Settings::default()),
        )
        .unwrap();
        let sender_id = sender.native_identity().public().to_peer_id();
        let sender_files = Files::new(
            &tokio::runtime::Handle::current(),
            data.path().join("cache"),
            sender.native_streams(),
            sender_handle.clone(),
            sender_id,
            None,
        )
        .unwrap();
        let sender = tokio::spawn(sender.run());
        let (receiver, receiver_handle) = Node::new(
            "local".into(),
            "Leitor".into(),
            false,
            "/ip4/127.0.0.1/tcp/0".parse().unwrap(),
            vec![
                format!("/ip4/127.0.0.1/tcp/{port}/p2p/{sender_id}")
                    .parse()
                    .unwrap(),
            ],
            None,
        )
        .unwrap();
        let receiver_files = Files::new(
            &tokio::runtime::Handle::current(),
            data.path().join("received"),
            receiver.native_streams(),
            receiver_handle,
            receiver.native_identity().public().to_peer_id(),
            None,
        )
        .unwrap();
        let receiver = tokio::spawn(receiver.run());
        let invite = Invite::create("Arquivos privados").unwrap();
        let (reply, result) = oneshot::channel();
        sender_handle
            .send(Command::JoinInternet(invite.clone(), reply))
            .await
            .unwrap();
        result.await.unwrap().unwrap();
        let path = data.path().join("arquivo.bin");
        fs::write(&path, b"conteudo privado").await.unwrap();
        let attachment = sender_files
            .stage(&path, "", Some(&invite.group_id()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let wrong = Invite::create("Outro grupo").unwrap();
        let rejected = receiver_files
            .clone()
            .download(
                Some(sender_id),
                attachment.clone(),
                data.path().join("errado.bin"),
                Some(wrong),
            )
            .await
            .unwrap_err();
        assert_eq!(rejected.kind(), io::ErrorKind::PermissionDenied);
        assert!(!data.path().join("errado.bin").exists());
        assert!(
            receiver_files
                .clone()
                .download(
                    Some(sender_id),
                    attachment.clone(),
                    data.path().join("legado.bin"),
                    None
                )
                .await
                .is_err()
        );
        let partial = data.path().join("parcial.bin");
        fs::write(&partial, b"conteudo").await.unwrap();
        receiver_files
            .clone()
            .resume_private(sender_id, &invite, &attachment, &partial)
            .await
            .unwrap();
        assert_eq!(fs::read(&partial).await.unwrap(), b"conteudo privado");
        fs::write(&partial, b"errado").await.unwrap();
        let rejected = receiver_files
            .clone()
            .resume_private(sender_id, &invite, &attachment, &partial)
            .await
            .unwrap_err();
        assert_eq!(rejected.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&partial).await.unwrap(), b"errado");
        let destination = data.path().join("correto.bin");
        receiver_files
            .download(
                Some(sender_id),
                attachment,
                destination.clone(),
                Some(invite),
            )
            .await
            .unwrap();
        assert_eq!(fs::read(destination).await.unwrap(), b"conteudo privado");
        sender.abort();
        receiver.abort();
    }
}
