//! Cliente convidado headless do Lira normal (100% Rust).
//!
//! Uso:
//!   lira-guest --invite '<LIRA-ALL:...|lira://join?invite=...|SALA>' \
//!              --name Clean [--identity-file caminho] [--channel general] \
//!              [--signaling-url ws://127.0.0.1:9000/peerjs] \
//!              [--turn-url turn:127.0.0.1:3478?transport=tcp \
//!               --turn-user lira --turn-pass lira-local --ice-relay-only] \
//!              [--voice-tone 440] [--screen-test]
//! Linhas do stdin viram chat de grupo cifrado no canal; eventos da sala
//! são impressos no stdout. Mídia mesh (voz/tela) é aceita/iniciada com
//! pares elegíveis; estatísticas recebidas saem como linhas parseáveis
//! `MEDIA {json}` e conexões como `MEDIA_CONNECTED {json}`. A identidade
//! P-256 é persistida (hex do escalar) no arquivo indicado, criado com
//! permissão 0600 no Unix.

use std::io::{BufRead, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use lira_clean::lira_compat::IceServer;
use lira_clean::lira_compat::friends::FriendsStore;
use lira_clean::lira_compat::transport::{GuestConfig, GuestEvent, MediaConfig, connect_guest};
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
    let mut signaling_url: Option<String> = None;
    let mut turn_url: Option<String> = None;
    let mut turn_user: Option<String> = None;
    let mut turn_pass: Option<String> = None;
    let mut ice_relay_only = false;
    let mut voice_tone_hz: Option<f32> = None;
    let mut screen_test = false;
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
            "--signaling-url" => {
                index += 1;
                signaling_url = args.get(index).cloned();
            }
            "--turn-url" => {
                index += 1;
                turn_url = args.get(index).cloned();
            }
            "--turn-user" => {
                index += 1;
                turn_user = args.get(index).cloned();
            }
            "--turn-pass" => {
                index += 1;
                turn_pass = args.get(index).cloned();
            }
            "--ice-relay-only" => ice_relay_only = true,
            "--voice-tone" => {
                index += 1;
                voice_tone_hz = args
                    .get(index)
                    .and_then(|value| value.parse::<f32>().ok())
                    .filter(|hz| *hz > 0.0 && *hz < 20_000.0);
                if voice_tone_hz.is_none() {
                    return Err("--voice-tone espera frequência em Hz (ex.: 440)".into());
                }
            }
            "--screen-test" => screen_test = true,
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
    // gameId = userId u-… persistido (migra do antigo clean-<fp16>
    // sem tocar na identidade P-256). Sem --identity-file, gera um
    // efêmero só para esta execução.
    let game_id = match identity_file.as_deref() {
        Some(path) => {
            let profile = std::path::Path::new(path)
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."));
            FriendsStore::load_or_create(profile)
                .map(|store| store.user_id)
                .unwrap_or_else(|_| format!("clean-{}", &identity.fingerprint()[..16]))
        }
        None => lira_clean::lira_compat::friends::generate_user_id()
            .unwrap_or_else(|_| format!("clean-{}", &identity.fingerprint()[..16])),
    };
    println!("userId: {game_id}");
    let mut client = connect_guest(GuestConfig {
        invite: parsed,
        name,
        game_id,
        identity,
        signaling_url,
        ice_servers: turn_url.map(|url| {
            vec![IceServer {
                urls: vec![url],
                username: turn_user,
                credential: turn_pass,
            }]
        }),
        ice_relay_only,
        media: MediaConfig {
            enabled: true,
            voice_tone_hz,
            voice_pcm: None,
            screen_test,
            emit_video_frames: false,
            emit_voice_pcm: false,
        },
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
                    GuestEvent::VoiceAreas(areas) => {
                        println!("VOICE_AREAS {}", serde_json::json!(areas));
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
                    GuestEvent::DirectMessage { peer_id, message, .. } => {
                        println!(
                            "[dm:{}] {}: {}",
                            peer_id,
                            message.get("senderName").and_then(|v| v.as_str()).unwrap_or("?"),
                            message.get("content").and_then(|v| v.as_str()).unwrap_or_default(),
                        );
                    }
                    GuestEvent::DirectReceipt { .. } => {}
                    GuestEvent::MediaConnected { peer_id, kind, direction, e2ee_media } => {
                        println!(
                            "MEDIA_CONNECTED {}",
                            serde_json::json!({
                                "peerId": peer_id,
                                "kind": kind,
                                "direction": direction,
                                "e2eeMedia": e2ee_media,
                            })
                        );
                    }
                    GuestEvent::MediaStats(stats) => {
                        println!("MEDIA {}", stats.to_json());
                    }
                    GuestEvent::MediaVideoFrame { peer_id, codec, keyframe, data } => {
                        println!(
                            "MEDIA_FRAME {}",
                            serde_json::json!({
                                "peerId": peer_id,
                                "codec": codec,
                                "keyframe": keyframe,
                                "bytes": data.len(),
                            })
                        );
                    }
                    GuestEvent::MediaClosed { peer_id, kind, reason } => {
                        println!(
                            "MEDIA_CLOSED {}",
                            serde_json::json!({
                                "peerId": peer_id,
                                "kind": kind,
                                "reason": reason,
                            })
                        );
                    }
                    GuestEvent::MediaVoicePcm { peer_id, samples } => {
                        println!("MEDIA_PCM {peer_id} {} amostras", samples.len());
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
