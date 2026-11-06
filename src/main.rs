//! Nó local e interface de sala do Lira Clean.

use std::{error::Error, io, net::Ipv4Addr, path::PathBuf};

use clap::Parser;
use libp2p::Multiaddr;
use lira_clean::{room, web, wire};
use tokio::{net::TcpListener, sync::oneshot};

#[derive(Parser)]
#[command(version, about = "Sala ASCII com presença e chat P2P")]
struct Options {
    /// Nome exibido na sala.
    #[arg(long, default_value = "Visitante", value_parser = wire::nickname)]
    name: String,
    /// Código público da sala, de 1 a 32 caracteres (a-z, 0-9 ou hífen).
    #[arg(long, default_value = "sala-lira", value_parser = wire::room_code)]
    room: String,
    /// Porta da interface no computador local.
    #[arg(long, default_value_t = 4317)]
    port: u16,
    /// Porta UDP para conexões entre nós. Zero escolhe uma porta livre.
    #[arg(long, default_value_t = 0)]
    udp_port: u16,
    /// Endereço QUIC completo de outro nó, incluindo o Peer ID.
    #[arg(long, value_parser = wire::peer_address)]
    peer: Vec<Multiaddr>,
    /// Diretório local para guardar identidade, perfil, amizades e mensagens privadas.
    #[arg(long)]
    profile: Option<PathBuf>,
    /// Desativa a descoberta automática na rede local.
    #[arg(long)]
    no_discovery: bool,
    #[arg(long, hide = true)]
    desktop: bool,
}

fn desktop_lifetime() -> io::Result<(String, oneshot::Receiver<()>)> {
    let token = std::env::var("LIRA_DESKTOP_TOKEN")
        .ok()
        .filter(|token| token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| io::Error::other("Credencial da janela do Lira inválida."))?;
    let (closed, shutdown) = oneshot::channel();
    std::thread::Builder::new()
        .name("lira-desktop-lifetime".into())
        .spawn(move || {
            let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
            let _ = closed.send(());
        })?;
    Ok((token, shutdown))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let options = Options::parse();
    let (token, parent_closed) = if options.desktop {
        let (token, parent_closed) = desktop_lifetime()?;
        (Some(token), Some(parent_closed))
    } else {
        (None, None)
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, options.port)).await?;
    let authority = listener.local_addr()?.to_string();
    let listen = format!("/ip4/0.0.0.0/udp/{}/quic-v1", options.udp_port).parse()?;
    let (node, handle) = room::Node::new(
        options.room,
        options.name,
        !options.no_discovery,
        listen,
        options.peer,
        options.profile.as_deref(),
    )?;

    println!("Abra http://{authority} para entrar na sala.");
    let mut network = tokio::spawn(node.run());
    let server = axum::serve(listener, web::router(handle, authority, token))
        .with_graceful_shutdown(async {
            if let Some(parent_closed) = parent_closed {
                let _ = parent_closed.await;
            } else if let Err(error) = tokio::signal::ctrl_c().await {
                eprintln!("Falha ao registrar Ctrl+C: {error}");
            }
        });

    tokio::select! {
        result = server => {
            network.abort();
            result?;
        }
        result = &mut network => result??,
    }
    Ok(())
}
