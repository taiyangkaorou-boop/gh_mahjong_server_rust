//! 服务器装配、认证 HTTP 接口、管理端和本人战绩查询。
use super::session;
use crate::{
    config::Config,
    lobby::Lobby,
    proto::Code,
    storage::{MatchRecord, Store, StoreError},
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State, WebSocketUpgrade},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashMap, future::Future, sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, mpsc},
};

#[derive(Clone)]
pub(super) struct Server {
    pub store: Store,
    pub lobby: Lobby,
    slots: Arc<Semaphore>,
    gm_token: Arc<str>,
}

async fn persist(store: Store, mut jobs: mpsc::Receiver<MatchRecord>) {
    while let Some(record) = jobs.recv().await {
        let mut backoff = Duration::from_millis(100);
        while let Err(e) = store.save_match(&record).await {
            tracing::error!(room_id=%record.room, match_id=%record.id, retry_ms=backoff.as_millis() as u64, error=%e, "retrying match transaction");
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(10));
        }
    }
}
/// 运行 HTTP 和二进制 WebSocket 服务，停机时排空已结算对局的持久化队列。
pub async fn serve(
    listener: TcpListener,
    store: Store,
    cfg: Config,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    cfg.validate()?;
    let (writer, jobs) = mpsc::channel(cfg.max_rooms);
    let storage_task = tokio::spawn(persist(store.clone(), jobs));
    let lobby = Lobby::new(writer, cfg.max_rooms);
    let state = Server {
        store,
        lobby: lobby.clone(),
        slots: Arc::new(Semaphore::new(cfg.max_connections)),
        gm_token: cfg.gm_token.trim().into(),
    };
    let mut app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/register", post(register))
        .route("/v1/login", post(login))
        .route("/ws", get(websocket))
        .route("/v1/matches", get(history))
        .route("/v1/replays/{id}", get(replay));
    if !state.gm_token.is_empty() {
        app = app
            .route(
                "/gm",
                get(|| async {
                    (
                        [("Cache-Control", "no-store")],
                        Html(include_str!("gm.html")),
                    )
                }),
            )
            .route("/gm/api/rooms", get(gm_rooms))
            .route("/gm/api/addbot", post(add_bots));
    }
    let app = app.layer(DefaultBodyLimit::max(4096)).with_state(state);
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.await;
            lobby.close().await;
        })
        .await;
    result?;
    storage_task.await?;
    Ok(())
}

async fn websocket(State(s): State<Server>, ws: WebSocketUpgrade) -> Response {
    let Ok(slot) = s.slots.clone().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    ws.max_message_size(65536)
        .max_frame_size(65536)
        .on_upgrade(move |socket| async move {
            let _slot = slot;
            session::run(socket, s).await;
        })
}

fn failure(status: StatusCode, why: &str) -> Response {
    (status, Json(json!({"error":why}))).into_response()
}
#[derive(Deserialize)]
struct Credentials {
    user: String,
    pass: String,
}
async fn register(State(s): State<Server>, body: Bytes) -> Response {
    let Ok(c) = serde_json::from_slice::<Credentials>(&body) else {
        return failure(StatusCode::BAD_REQUEST, "bad json");
    };
    match s.store.register(c.user, c.pass).await {
        Ok(uid) => Json(json!({"uid":uid})).into_response(),
        Err(StoreError::Invalid) => {
            failure(StatusCode::BAD_REQUEST, "invalid username or password")
        }
        Err(StoreError::Duplicate) => failure(StatusCode::CONFLICT, "exists"),
        Err(e) => internal(e),
    }
}
async fn login(State(s): State<Server>, body: Bytes) -> Response {
    let Ok(c) = serde_json::from_slice::<Credentials>(&body) else {
        return failure(StatusCode::BAD_REQUEST, "bad json");
    };
    match s.store.login(c.user, c.pass).await {
        Ok((uid, token)) => Json(json!({"uid":uid,"token":token})).into_response(),
        Err(StoreError::Auth) => failure(StatusCode::UNAUTHORIZED, "auth failed"),
        Err(e) => internal(e),
    }
}
fn internal(e: impl std::fmt::Display) -> Response {
    tracing::error!(error=%e,"request failed");
    failure(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}
async fn authorize(s: &Server, h: &HeaderMap) -> Result<i64, StatusCode> {
    let token = h
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    s.store
        .resolve(token)
        .await
        .map(|r| r.0)
        .map_err(|e| match e {
            StoreError::Auth => StatusCode::UNAUTHORIZED,
            error => {
                tracing::error!(%error, "failed to resolve HTTP session");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        })
}
async fn history(State(s): State<Server>, h: HeaderMap) -> Response {
    let uid = match authorize(&s, &h).await {
        Ok(id) => id,
        Err(status) => return status.into_response(),
    };
    match s.store.history(uid).await {
        Ok(list) => Json(list).into_response(),
        Err(e) => internal(e),
    }
}
#[derive(Deserialize)]
struct ReplayQuery {
    seat: Option<u8>,
}
async fn replay(
    State(s): State<Server>,
    Path(id): Path<String>,
    h: HeaderMap,
    Query(query): Query<ReplayQuery>,
) -> Response {
    let uid = match authorize(&s, &h).await {
        Ok(id) => id,
        Err(status) => return status.into_response(),
    };
    if query.seat.is_some_and(|seat| seat >= 4) {
        return failure(StatusCode::BAD_REQUEST, "invalid seat");
    }
    match s.store.replay_for_seat(uid, &id, query.seat).await {
        Ok(Some(frames)) => {
            ([("Cache-Control", "private, no-store")], Json(frames)).into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => internal(e),
    }
}
fn gm_allowed(s: &Server, h: &HeaderMap, q: &HashMap<String, String>) -> bool {
    let given = h
        .get("X-GM-Token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| q.get("token").map(|v| v.trim()));
    !s.gm_token.is_empty() && given == Some(&*s.gm_token)
}
async fn gm_rooms(
    State(s): State<Server>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !gm_allowed(&s, &h, &q) {
        return failure(StatusCode::UNAUTHORIZED, "auth failed");
    }
    Json(json!({"rooms":s.lobby.admin_rooms().await})).into_response()
}
async fn add_bots(
    State(s): State<Server>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if !gm_allowed(&s, &h, &q) {
        return failure(StatusCode::UNAUTHORIZED, "auth failed");
    }
    let Ok(data) = serde_json::from_slice::<Value>(&body) else {
        return failure(StatusCode::BAD_REQUEST, "bad json");
    };
    let id = data["room_id"].as_str().unwrap_or_default().trim();
    if id.len() != 6 || !id.bytes().all(|b| b.is_ascii_digit()) {
        return failure(StatusCode::BAD_REQUEST, "bad room_id");
    }
    match s.lobby.add_bots(id).await {
        Ok(room) => Json(room).into_response(),
        Err(Code::NotFound) => failure(StatusCode::NOT_FOUND, "not found"),
        Err(Code::RoomFull) => failure(StatusCode::CONFLICT, "room full"),
        Err(_) => failure(StatusCode::CONFLICT, "bad state"),
    }
}
