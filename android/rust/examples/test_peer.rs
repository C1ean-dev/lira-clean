//! Local test peer for tests/android.e2e.ps1; not packaged in the Android app.
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    routing::post,
};
use lira_android::{MobileCore, TestNetwork};
use lira_clean::media::link::Kind;
use serde_json::Value;
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone)]
struct PeerState {
    core: Arc<Mutex<MobileCore>>,
    screen: Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() != 3 {
        return Err("Use test_peer PROFILE CATALOG PORT".into());
    }
    let profile = args[0].clone();
    let catalog = args[1].clone();
    let core = tokio::task::spawn_blocking(move || {
        MobileCore::start(
            Path::new(&profile),
            TestNetwork {
                loopback: true,
                catalog: Some(catalog),
            },
        )
    })
    .await??;
    let listener =
        tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, args[2].parse::<u16>()?))
            .await?;
    let app = Router::new()
        .route("/api", post(request))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(PeerState {
            core: Arc::new(Mutex::new(core)),
            screen: Arc::default(),
        });
    axum::serve(listener, app).await?;
    Ok(())
}
async fn request(State(state): State<PeerState>, body: String) -> Json<Value> {
    let core = state.core;
    let action = serde_json::from_str::<Value>(&body).ok();
    if action.as_ref().is_some_and(|request| {
        request["action"] == "fixture_screen" || request["action"] == "fixture_stop_screen"
    }) {
        let outgoing = core.lock().ok().and_then(|core| core.fixture_output());
        let Some(outgoing) = outgoing else {
            return Json(serde_json::json!({"ok":false,"error":"Sem chamada para transmitir"}));
        };
        let mut screen = state.screen.lock().await;
        if let Some(previous) = screen.take() {
            previous.abort();
            let _ = previous.await;
            let _ = outgoing.control(Kind::StopShare);
        }
        let Some(action) = action else {
            return Json(serde_json::json!({"ok":false}));
        };
        if action["action"] == "fixture_stop_screen" {
            let _ = outgoing.control(Kind::StopShare);
            return Json(serde_json::json!({"ok":true}));
        }
        let width = action["width"].as_u64().unwrap_or(96).clamp(1, 640) as u16;
        let height = action["height"].as_u64().unwrap_or(64).clamp(1, 480) as u16;
        let duration = action["duration_ms"]
            .as_u64()
            .unwrap_or(10_000)
            .clamp(1000, 60_000);
        *screen = Some(tokio::spawn(async move {
            let mut jpeg = Vec::new();
            let pixels = [64, 192, 224].repeat(usize::from(width) * usize::from(height));
            if jpeg_encoder::Encoder::new(&mut jpeg, 72)
                .encode(&pixels, width, height, jpeg_encoder::ColorType::Rgb)
                .is_err()
                || outgoing.control(Kind::Share).is_err()
            {
                return;
            }
            let audio: Vec<_> = (0..480)
                .flat_map(|sample| {
                    let phase = sample as f32 * std::f32::consts::TAU * 400.0 / 48_000.0;
                    ((phase.sin() * 7_000.0) as i16).to_le_bytes()
                })
                .collect();
            let mut timer = tokio::time::interval(Duration::from_millis(10));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            for index in 0..duration / 10 {
                timer.tick().await;
                if index % 8 == 0 {
                    outgoing.media(Kind::Picture, jpeg.clone());
                }
                outgoing.media(Kind::WindowSound, audio.clone());
            }
            let _ = outgoing.control(Kind::StopShare);
        }));
        return Json(serde_json::json!({"ok":true}));
    }
    let result = tokio::task::spawn_blocking(move || {
        if action.is_some_and(|request| request["action"] == "fixture_tone") {
            let Ok(core) = core.lock() else {
                return serde_json::json!({"ok":false});
            };
            let result = core.request(r#"{"action":"microphone","enabled":true}"#);
            if result["ok"] != true {
                return result;
            }
            for frame in 0..200 {
                let samples = (0..480)
                    .map(|sample| {
                        (((frame * 480 + sample) as f32 * std::f32::consts::TAU * 440.0 / 48000.0)
                            .sin()
                            * 4000.0) as i16
                    })
                    .collect::<Vec<_>>();
                core.capture(&samples);
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            return serde_json::json!({"ok":true});
        }
        core.lock()
            .map(|core| core.request(&body))
            .unwrap_or_else(|_| serde_json::json!({"ok":false}))
    })
    .await;
    Json(result.unwrap_or_else(|_| serde_json::json!({"ok":false})))
}
