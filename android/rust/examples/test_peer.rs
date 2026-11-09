//! Local test peer for tests/android.e2e.ps1; not packaged in the Android app.
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    routing::post,
};
use lira_android::{MobileCore, TestNetwork};
use serde_json::Value;
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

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
        .with_state(Arc::new(Mutex::new(core)));
    axum::serve(listener, app).await?;
    Ok(())
}
async fn request(State(core): State<Arc<Mutex<MobileCore>>>, body: String) -> Json<Value> {
    let result = tokio::task::spawn_blocking(move || {
        if serde_json::from_str::<Value>(&body)
            .ok()
            .is_some_and(|request| request["action"] == "fixture_tone")
        {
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
