//! Local test peer for tests/android.e2e.ps1; not packaged in the Android app.
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    routing::post,
};
use lira_android::{MobileCore, TestNetwork};
use lira_clean::media::{link::Kind, video::AvcPicture};
use serde_json::Value;
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

#[derive(Clone)]
struct PeerState {
    core: Arc<Mutex<MobileCore>>,
    screen: Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
    drop_avc: Arc<AtomicBool>,
}

struct AvcRecovery {
    requests: Arc<AtomicU64>,
    baseline: u64,
    sequence: u64,
    refresh_at: Option<u64>,
    dropped: bool,
}

impl AvcRecovery {
    fn frame(&mut self, index: u64, drop: bool) -> Option<Vec<u8>> {
        const GOP: &[u8] = include_bytes!("../../../tests/fixtures/screen-avc-gop.bin");
        const REFRESH: &[u8] = include_bytes!("../../../tests/fixtures/screen-avc-refresh.h264");
        let (length, bytes) = GOP.split_first_chunk::<4>()?;
        let (idr, dependent) = bytes.split_at_checked(u32::from_be_bytes(*length) as usize)?;
        if drop && !self.dropped {
            self.baseline = self.requests.load(Relaxed);
            self.sequence += 1;
            self.dropped = true;
        }
        let sequence = self.sequence;
        self.sequence += 1;
        if self.dropped {
            if self.refresh_at.is_none() && self.requests.load(Relaxed) > self.baseline {
                // Leave the waiting state visible through the UI snapshot interval.
                self.refresh_at = Some(index + 180);
            }
            if self.refresh_at.is_some_and(|refresh| index >= refresh) {
                return AvcPicture::wrap_interframe(80, 48, REFRESH, sequence, true);
            }
            return AvcPicture::wrap_interframe(96, 64, dependent, sequence, false);
        }
        if sequence.is_multiple_of(2) {
            AvcPicture::wrap_interframe(96, 64, idr, sequence, true)
        } else {
            AvcPicture::wrap_interframe(96, 64, dependent, sequence, false)
        }
    }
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
            drop_avc: Arc::default(),
        });
    axum::serve(listener, app).await?;
    Ok(())
}
async fn request(State(state): State<PeerState>, body: String) -> Json<Value> {
    let core = state.core;
    let action = serde_json::from_str::<Value>(&body).ok();
    if action
        .as_ref()
        .is_some_and(|request| request["action"] == "fixture_stream_media")
    {
        let Ok(core) = core.lock() else {
            return Json(serde_json::json!({"ok":false}));
        };
        core.fixture_datagrams(false);
        return Json(serde_json::json!({"ok":true}));
    }
    if action
        .as_ref()
        .is_some_and(|request| request["action"] == "fixture_drop_avc")
    {
        state.drop_avc.store(true, Relaxed);
        return Json(serde_json::json!({"ok":true}));
    }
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
        state.drop_avc.store(false, Relaxed);
        let mut recovery = if action["interframe"] == true {
            let requests = core
                .lock()
                .ok()
                .and_then(|core| core.fixture_keyframe_requests());
            let Some(requests) = requests else {
                return Json(
                    serde_json::json!({"ok":false,"error":"Sem controle de quadro-chave"}),
                );
            };
            Some(AvcRecovery {
                baseline: requests.load(Relaxed),
                requests,
                sequence: 0,
                refresh_at: None,
                dropped: false,
            })
        } else {
            None
        };
        let svc = action["svc"] == true;
        let mut svc_frames = Vec::new();
        if svc {
            let mut rest = &include_bytes!("../../../tests/fixtures/screen-vp9-svc.ivf")[32..];
            while let Some((header, data)) = rest.split_first_chunk::<12>() {
                let size = u32::from_le_bytes(header[..4].try_into().unwrap_or_default()) as usize;
                let Some((frame, tail)) = data.split_at_checked(size) else {
                    break;
                };
                svc_frames.push(frame);
                rest = tail;
            }
        }
        let picture = if action["h264"] == true {
            let Some(packet) = lira_clean::media::video::AvcPicture::wrap(
                96,
                64,
                include_bytes!("../../../tests/fixtures/screen-avc-high.h264"),
            ) else {
                return Json(serde_json::json!({"ok":false,"error":"Amostra H.264 inválida"}));
            };
            packet
        } else {
            let mut jpeg = Vec::new();
            let pixels = [64, 192, 224].repeat(usize::from(width) * usize::from(height));
            if jpeg_encoder::Encoder::new(&mut jpeg, 72)
                .encode(&pixels, width, height, jpeg_encoder::ColorType::Rgb)
                .is_err()
            {
                return Json(serde_json::json!({"ok":false,"error":"Amostra JPEG inválida"}));
            }
            jpeg
        };
        let duration = action["duration_ms"]
            .as_u64()
            .unwrap_or(10_000)
            .clamp(1000, 60_000);
        *screen = Some(tokio::spawn(async move {
            if outgoing.control(Kind::Share).is_err() {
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
                    let picture_index = index / 8;
                    let packet = if svc {
                        AvcPicture::wrap_svc(
                            64,
                            48,
                            svc_frames[picture_index as usize % svc_frames.len()],
                            picture_index / 2,
                            (picture_index % 2) as u8,
                        )
                    } else if let Some(recovery) = &mut recovery {
                        recovery.frame(index, state.drop_avc.load(Relaxed))
                    } else {
                        Some(picture.clone())
                    };
                    if let Some(packet) = packet {
                        outgoing.media(
                            if svc && picture_index % 2 == 1 {
                                Kind::PictureEnhanced
                            } else {
                                Kind::Picture
                            },
                            packet,
                        );
                    }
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
