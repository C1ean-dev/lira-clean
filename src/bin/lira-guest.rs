//! Cliente convidado headless do Lira normal (100% Rust).
//!
//! Uso:
//!   lira-guest --invite '<LIRA-ALL:...|lira://join?invite=...|SALA>' \
//!              --name Clean [--identity-file caminho] [--channel general]
//! Linhas do stdin viram chat de grupo cifrado no canal; eventos da sala
//! são impressos no stdout. A identidade P-256 é persistida (hex do
//! escalar) no arquivo indicado, criado com permissão 0600 no Unix.

use std::io::{BufRead, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use lira_clean::lira_compat::transport::{GuestConfig, GuestEvent, connect_guest};
use lira_clean::lira_compat::{Identity, parse_invite};

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

fn load_or_create_identity(path: Option<&str>) -> Result<Identity, Box<dyn std::error::Error>> {
    if let Some(path) = path {
        if let Ok(text) = std::fs::read_to_string(path) {
            let hex = text.trim();
            let bytes: Vec<u8> = (0..hex.len())
                .step_by(2)
                .filter_map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
                .collect();
            if bytes.len() == 32 {
                return Ok(Identity::from_scalar_bytes(&bytes)?);
            }
        }
        let identity = Identity::generate()?;
        let hex: String = identity
            .scalar_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        std::fs::write(path, format!("{hex}\n"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        return Ok(identity);
    }
    Ok(Identity::generate()?)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let mut invite = String::new();
    let mut name = "Clean".to_string();
    let mut channel = "general".to_string();
    let mut identity_file: Option<String> = None;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--invite" => {
                index += 1;
                invite = args.get(index).cloned().unwrap_or_default();
            }
            "--name" => {
                index += 1;
                name = args.get(index).cloned().unwrap_or_default();
            }
            "--channel" => {
                index += 1;
                channel = args.get(index).cloned().unwrap_or_default();
            }
            "--identity-file" => {
                index += 1;
                identity_file = args.get(index).cloned();
            }
            other => return Err(format!("argumento desconhecido: {other}").into()),
        }
        index += 1;
    }
    if invite.is_empty() {
        return Err("uso: lira-guest --invite <convite> --name <nome>".into());
    }
    let parsed = parse_invite(&invite, now_ms())?;
    let identity = load_or_create_identity(identity_file.as_deref())?;
    println!("identidade: {}", identity.fingerprint());
    let game_id = format!("clean-{}", &identity.fingerprint()[..16]);
    let mut client = connect_guest(GuestConfig {
        invite: parsed,
        name,
        game_id,
        identity,
        signaling_url: None,
        ice_servers: None,
    })
    .await?;
    println!(
        "conectado como {} na sala {} (host {})",
        client.peer_id(),
        client.room(),
        client.host_peer_id()
    );
    let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::channel::<String>(32);
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(line) if !line.trim().is_empty() => {
                    if stdin_tx.blocking_send(line).is_err() {
                        return;
                    }
                }
                _ => return,
            }
        }
    });
    loop {
        tokio::select! {
            Some(event) = client.events().recv() => {
                match event {
                    GuestEvent::HostVerified { fingerprint, sas_code } => {
                        println!("host verificado: {fingerprint} (SAS {sas_code})");
                    }
                    GuestEvent::Roster(players) => {
                        let names: Vec<String> = players.iter()
                            .map(|player| player.name.clone()).collect();
                        println!("participantes: {}", names.join(", "));
                    }
                    GuestEvent::Channels(channels) => {
                        let names: Vec<String> = channels.iter()
                            .map(|channel| format!("#{} ({})", channel.name, channel.id))
                            .collect();
                        println!("canais: {}", names.join(", "));
                    }
                    GuestEvent::Chat(message) => {
                        println!(
                            "[{}] {}: {}",
                            message.get("channelId").and_then(|v| v.as_str()).unwrap_or("?"),
                            message.get("senderName").and_then(|v| v.as_str()).unwrap_or("?"),
                            message.get("content").and_then(|v| v.as_str()).unwrap_or_default(),
                        );
                    }
                    GuestEvent::System(text) => println!("sistema: {text}"),
                    GuestEvent::Closed(reason) => {
                        println!("encerrado: {reason}");
                        break;
                    }
                }
                let _ = std::io::stdout().flush();
            }
            Some(line) = stdin_rx.recv() => {
                if let Err(error) = client.send_group_chat(&channel, &line).await {
                    eprintln!("envio falhou: {error}");
                }
            }
            else => break,
        }
    }
    client.close().await;
    Ok(())
}
