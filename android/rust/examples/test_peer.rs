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
        core.lock()
            .map(|core| core.request(&body))
            .unwrap_or_else(|_| serde_json::json!({"ok":false}))
    })
    .await;
    Json(result.unwrap_or_else(|_| serde_json::json!({"ok":false})))
}
