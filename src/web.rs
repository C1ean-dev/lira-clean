use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Query, Request, State, rejection::JsonRejection},
    http::{Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::{
    call,
    room::{Command, Conversation, GroupInfo, Handle, RoomError, Snapshot},
    social, wire,
};

const CSP: &str = "default-src 'self'; connect-src 'self' https://lira-signaling.onrender.com wss://lira-signaling.onrender.com https://*.peerjs.com wss://*.peerjs.com ws: wss:; script-src 'self' 'wasm-unsafe-eval'; object-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'";

#[derive(Clone)]
struct LocalOrigin {
    host: String,
    origin: String,
    desktop_token: Option<String>,
}

pub fn router(handle: Handle, host: String, desktop_token: Option<String>) -> Router {
    let origin = LocalOrigin {
        origin: format!("http://{host}"),
        host,
        desktop_token,
    };
    Router::new()
        .route(
            "/",
            get(|| async {
                asset(
                    "text/html; charset=utf-8",
                    include_bytes!("../ui/index.html"),
                )
            }),
        )
        .route(
            "/room.css",
            get(|| async { asset("text/css; charset=utf-8", include_bytes!("../ui/room.css")) }),
        )
        .route(
            "/room.js",
            get(|| async {
                asset(
                    "text/javascript; charset=utf-8",
                    include_bytes!("../ui/room.js"),
                )
            }),
        )
        .route(
            "/call.js",
            get(|| async {
                asset(
                    "text/javascript; charset=utf-8",
                    include_bytes!("../ui/call.js"),
                )
            }),
        )
        .route(
            "/rtc.js",
            get(|| async {
                asset(
                    "text/javascript; charset=utf-8",
                    include_bytes!("../ui/rtc.js"),
                )
            }),
        )
        .route(
            "/settings.js",
            get(|| async {
                asset(
                    "text/javascript; charset=utf-8",
                    include_bytes!("../ui/settings.js"),
                )
            }),
        )
        .route(
            "/audio.js",
            get(|| async {
                asset(
                    "text/javascript; charset=utf-8",
                    include_bytes!("../ui/audio.js"),
                )
            }),
        )
        .route(
            "/lira-bridge.js",
            get(|| async {
                asset(
                    "text/javascript; charset=utf-8",
                    include_bytes!("../ui/lira-bridge.js"),
                )
            }),
        )
        .route("/assets/{file}", get(artwork))
        .route("/api/room", get(snapshot))
        .route("/api/messages", post(send))
        .route("/api/groups", post(add_group))
        .route("/api/channels", post(add_channel))
        .route("/api/call", post(call_update))
        .route("/api/profile", post(save_profile))
        .route("/api/social", get(social_view).post(social_action))
        .layer(DefaultBodyLimit::max(wire::MAX_PACKET))
        .layer(middleware::from_fn_with_state(origin, local_only))
        .with_state(handle)
}

async fn local_only(State(local): State<LocalOrigin>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    let desktop_token = headers
        .get("x-lira-desktop")
        .and_then(|value| value.to_str().ok());
    if (local.desktop_token.is_some() && desktop_token != local.desktop_token.as_deref())
        || host != Some(local.host.as_str())
        || (headers.contains_key(header::ORIGIN) && origin != Some(local.origin.as_str()))
        || (request.method() == Method::POST && origin != Some(local.origin.as_str()))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static(CSP),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    response
}

fn asset(content_type: &'static str, bytes: &'static [u8]) -> Response {
    ([(header::CONTENT_TYPE, content_type)], bytes).into_response()
}

async fn artwork(axum::extract::Path(file): axum::extract::Path<String>) -> Response {
    match file.as_str() {
        "rnnoise-worklet.js" => asset(
            "text/javascript; charset=utf-8",
            include_bytes!("../ui/assets/rnnoise-worklet.js"),
        ),
        "rnnoise.js" => asset(
            "text/javascript; charset=utf-8",
            include_bytes!("../ui/assets/rnnoise.js"),
        ),
        "rnnoise.wasm" => asset(
            "application/wasm",
            include_bytes!("../ui/assets/rnnoise.wasm"),
        ),
        "RNNoise-Jitsi-LICENSE.txt" => asset(
            "text/plain; charset=utf-8",
            include_bytes!("../ui/assets/RNNoise-Jitsi-LICENSE.txt"),
        ),
        "RNNoise-Xiph-COPYING.txt" => asset(
            "text/plain; charset=utf-8",
            include_bytes!("../ui/assets/RNNoise-Xiph-COPYING.txt"),
        ),
        "lira.svg" => asset("image/svg+xml", include_bytes!("../ui/assets/lira.svg")),
        "pixelify.ttf" => asset("font/ttf", include_bytes!("../ui/assets/pixelify.ttf")),
        "martian.ttf" => asset("font/ttf", include_bytes!("../ui/assets/martian.ttf")),
        "peerjs.min.js" => asset(
            "text/javascript; charset=utf-8",
            include_bytes!("../ui/assets/peerjs.min.js"),
        ),
        "peerjs-LICENSE.txt" => asset(
            "text/plain; charset=utf-8",
            include_bytes!("../ui/assets/peerjs-LICENSE.txt"),
        ),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

#[derive(Serialize)]
struct Problem {
    error: &'static str,
}

struct ApiError(StatusCode, &'static str);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(Problem { error: self.1 })).into_response()
    }
}

fn unavailable() -> ApiError {
    ApiError(
        StatusCode::SERVICE_UNAVAILABLE,
        "O nó local está indisponível. Tente novamente.",
    )
}

async fn snapshot(
    State(handle): State<Handle>,
    Query(query): Query<Conversation>,
) -> Result<Json<Snapshot>, ApiError> {
    let (reply, result) = oneshot::channel();
    handle
        .try_send(Command::Snapshot(query, reply))
        .map_err(|_| unavailable())?;
    result.await.map(Json).map_err(|_| unavailable())
}

#[derive(Deserialize)]
struct Draft {
    #[serde(flatten)]
    conversation: Conversation,
    text: String,
}

async fn send(
    State(handle): State<Handle>,
    payload: Result<Json<Draft>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let Json(draft) =
        payload.map_err(|error| ApiError(error.status(), "A mensagem enviada é inválida."))?;
    let text =
        wire::chat_text(&draft.text).map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let (reply, result) = oneshot::channel();
    handle
        .try_send(Command::Send(
            draft.conversation,
            wire::Content::text(text),
            reply,
        ))
        .map_err(|_| unavailable())?;
    result
        .await
        .map_err(|_| unavailable())?
        .map_err(|error| room_error(error, "A mensagem não foi enviada. Tente novamente."))?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct GroupRequest {
    code: String,
    name: Option<String>,
}

async fn add_group(
    State(handle): State<Handle>,
    payload: Result<Json<GroupRequest>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let Json(payload) =
        payload.map_err(|error| ApiError(error.status(), "Os dados do grupo são inválidos."))?;
    let code =
        wire::room_code(&payload.code).map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let name = match payload.name {
        Some(name) => {
            wire::nickname(&name).map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?
        }
        None => code.clone(),
    };
    let (reply, result) = oneshot::channel();
    handle
        .try_send(Command::AddGroup(GroupInfo { code, name }, reply))
        .map_err(|_| unavailable())?;
    result
        .await
        .map_err(|_| unavailable())?
        .map_err(|error| room_error(error, "Não foi possível abrir o grupo. Tente novamente."))?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct ChannelRequest {
    group: String,
    channel: String,
}

async fn add_channel(
    State(handle): State<Handle>,
    payload: Result<Json<ChannelRequest>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let Json(request) =
        payload.map_err(|error| ApiError(error.status(), "Dados de canal inválidos."))?;
    let channel = wire::channel_code(&request.channel)
        .map_err(|error| ApiError(StatusCode::BAD_REQUEST, error))?;
    let (reply, result) = oneshot::channel();
    handle
        .try_send(Command::AddChannel(request.group, channel, reply))
        .map_err(|_| unavailable())?;
    result
        .await
        .map_err(|_| unavailable())?
        .map_err(|error| room_error(error, "Não foi possível criar o canal."))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn call_update(
    State(handle): State<Handle>,
    payload: Result<Json<call::Request>, JsonRejection>,
) -> Result<Json<call::View>, ApiError> {
    let Json(request) =
        payload.map_err(|error| ApiError(error.status(), "Dados de chamada inválidos."))?;
    let (reply, result) = oneshot::channel();
    handle
        .try_send(Command::Call(request, reply))
        .map_err(|_| unavailable())?;
    result
        .await
        .map_err(|_| unavailable())?
        .map(Json)
        .map_err(|error| room_error(error, "Não foi possível comunicar com a chamada."))
}

#[derive(Deserialize)]
struct SocialQuery {
    peer: Option<String>,
}

async fn social_view(
    State(handle): State<Handle>,
    Query(query): Query<SocialQuery>,
) -> Result<Json<social::View>, ApiError> {
    let (reply, result) = oneshot::channel();
    handle
        .try_send(Command::SocialView(query.peer, reply))
        .map_err(|_| unavailable())?;
    result.await.map(Json).map_err(|_| unavailable())
}

async fn save_profile(
    State(handle): State<Handle>,
    payload: Result<Json<social::Profile>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let Json(profile) = payload.map_err(|error| ApiError(error.status(), "Perfil inválido."))?;
    social_command(&handle, |reply| Command::SaveProfile(profile, reply)).await
}

async fn social_action(
    State(handle): State<Handle>,
    payload: Result<Json<social::Action>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let Json(action) = payload.map_err(|error| ApiError(error.status(), "Ação inválida."))?;
    social_command(&handle, |reply| Command::SocialAction(action, reply)).await
}

async fn social_command(
    handle: &Handle,
    command: impl FnOnce(oneshot::Sender<Result<(), RoomError>>) -> Command,
) -> Result<StatusCode, ApiError> {
    let (reply, result) = oneshot::channel();
    handle.try_send(command(reply)).map_err(|_| unavailable())?;
    result
        .await
        .map_err(|_| unavailable())?
        .map_err(|error| room_error(error, "Não foi possível concluir a ação."))?;
    Ok(StatusCode::NO_CONTENT)
}

fn room_error(error: RoomError, unavailable_message: &'static str) -> ApiError {
    match error {
        RoomError::UnknownGroup => ApiError(
            StatusCode::NOT_FOUND,
            "Este grupo não está aberto neste nó.",
        ),
        RoomError::UnknownChannel => {
            ApiError(StatusCode::NOT_FOUND, "Canal não encontrado neste grupo.")
        }
        RoomError::ChannelLimit => ApiError(StatusCode::CONFLICT, "O grupo já tem 32 canais."),
        RoomError::GroupLimit => ApiError(
            StatusCode::CONFLICT,
            "O limite de 32 grupos neste nó foi atingido.",
        ),
        RoomError::Call(call::Error::Invalid) => {
            ApiError(StatusCode::BAD_REQUEST, "Dados de chamada inválidos.")
        }
        RoomError::Call(call::Error::Taken) => ApiError(
            StatusCode::CONFLICT,
            "Este usuário já está em chamada em outra aba.",
        ),
        RoomError::Call(call::Error::Inactive) => {
            ApiError(StatusCode::GONE, "Sua sessão de chamada expirou.")
        }
        RoomError::Call(call::Error::PeerGone) => {
            ApiError(StatusCode::NOT_FOUND, "O participante saiu da chamada.")
        }
        RoomError::Social(message) => ApiError(StatusCode::CONFLICT, message),
        RoomError::Unavailable => ApiError(StatusCode::SERVICE_UNAVAILABLE, unavailable_message),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[tokio::test]
    async fn desktop_ui_requires_the_window_credential() {
        let (handle, _) = tokio::sync::mpsc::channel(1);
        let app = router(
            handle,
            "127.0.0.1:4317".into(),
            Some("local-credential".into()),
        );
        for (token, status) in [
            (None, StatusCode::FORBIDDEN),
            (Some("wrong"), StatusCode::FORBIDDEN),
            (Some("local-credential"), StatusCode::OK),
        ] {
            let mut request = Request::get("/").header(header::HOST, "127.0.0.1:4317");
            if let Some(token) = token {
                request = request.header("x-lira-desktop", token);
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), status);
        }
    }

    #[tokio::test]
    async fn blocks_cross_origin_posts_and_dns_rebinding() {
        let (handle, _receiver) = tokio::sync::mpsc::channel(1);
        let app = router(handle, "127.0.0.1:4317".into(), None);
        for (host, origin) in [
            ("evil.example", "http://evil.example"),
            ("127.0.0.1:4317", "https://evil.example"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::post("/api/messages")
                        .header(header::HOST, host)
                        .header(header::ORIGIN, origin)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        let response = app
            .oneshot(
                Request::post("/api/messages")
                    .header(header::HOST, "127.0.0.1:4317")
                    .header(header::ORIGIN, "http://127.0.0.1:4317")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"text":"   "}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}
