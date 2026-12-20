//! 服务器装配、认证 HTTP 接口、管理端和本人战绩查询。
mod operations;
use super::session;
use crate::{
    config::Config,
    lobby::Lobby,
    proto::Code,
    room::actor::Backend,
    storage::{Store, StoreError},
    telemetry::operations::{Incident, IncidentKind},
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{ConnectInfo, DefaultBodyLimit, Path, Query, State, WebSocketUpgrade},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use operations::*;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashMap, future::Future, sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::Semaphore};

#[derive(Clone)]
pub(super) struct Server {
    pub store: Store,
    pub lobby: Lobby,
    slots: Arc<Semaphore>,
    gm_token: Arc<str>,
    started: std::time::Instant,
    max_connections: usize,
    restored: usize,
}

async fn maintain_ranked(lobby: &Lobby) {
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        lobby.match_ranked(std::time::Instant::now()).await;
    }
}

async fn maintain_settlements(store: &Store) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if let Err(err) = store.retry_settlements(false).await {
            store.incidents.push(IncidentKind::Queue, None, None);
            tracing::error!(error=%err,"settlement scan failed");
        }
    }
}

async fn maintain_table_pairs(store: &Store) {
    let mut tick = tokio::time::interval(Duration::from_secs(600));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        if let Err(err) = store.prune_table_pairs().await {
            tracing::warn!(error=%err,"table pair cleanup failed");
        }
    }
}

/// 恢复活动牌局后接入玩家，退出前等待各房间最后一笔事务完成。
pub async fn serve(
    listener: TcpListener,
    store: Store,
    cfg: Config,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    cfg.validate()?;
    let mut store = store
        .with_policy(cfg.policy)
        .with_synchronous_commit(cfg.db_synchronous_commit);
    let mut lease = store.acquire_rooms().await?;
    let auto_pass = (cfg.auto_pass_ms > 0).then(|| Duration::from_millis(cfg.auto_pass_ms));
    let lobby =
        Lobby::new(Backend::Postgres(store.clone()), cfg.max_rooms).with_auto_pass(auto_pass);
    store.retry_settlements(true).await?;
    let restored = lobby.restore(&store).await?;
    let state = Server {
        restored,
        started: std::time::Instant::now(),
        max_connections: cfg.max_connections,
        store: store.clone(),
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
        .route("/v1/stats", get(stats))
        .route("/v1/rating", get(rating))
        .route("/v1/series", get(series_history))
        .route("/v1/series/{id}", get(series_detail))
        .route("/v1/rankings", get(rankings))
        .route("/v1/reports", post(report))
        .route("/v1/shares", post(share))
        .route("/v1/shares/open", post(open_share))
        .route("/v1/favorites", get(favorites).post(favorite))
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
            .route("/gm/api/overview", get(gm_overview))
            .route("/gm/api/reviews", get(reviews))
            .route("/gm/api/decision", post(decision))
            .route("/gm/api/addbot", post(add_bots));
    }
    let app = app.layer(DefaultBodyLimit::max(4096)).with_state(state);
    let result = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        tokio::pin!(shutdown);
        let retry = maintain_settlements(&store);
        let ranked=maintain_ranked(&lobby);
        let cleanup = maintain_table_pairs(&store);
        tokio::pin!(ranked);
        tokio::pin!(retry);
        tokio::pin!(cleanup);
        loop {
            tokio::select! {
                _=&mut shutdown=>break,
                _=&mut retry=>break,
                _=&mut ranked=>break,
                _=&mut cleanup=>break,
                _=tokio::time::sleep(Duration::from_secs(5))=>{
                    if !matches!(tokio::time::timeout(Duration::from_secs(5),sqlx::Connection::ping(&mut lease)).await,Ok(Ok(()))){
                        tracing::error!("database ownership connection lost, stopping server");
                        break;
                    }
                }
            }
        }
        lobby.close().await;
        if !matches!(tokio::time::timeout(Duration::from_secs(5),store.retry_settlements(true)).await,Ok(Ok(()))) {
            tracing::warn!("pending settlements retained for restart");
        }
    })
    .await;
    result?;

    Ok(())
}

async fn websocket(
    State(s): State<Server>,
    ConnectInfo(address): ConnectInfo<std::net::SocketAddr>,
    ws: WebSocketUpgrade,
) -> Response {
    let Ok(slot) = s.slots.clone().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    ws.max_message_size(65536)
        .max_frame_size(65536)
        .on_upgrade(move |socket| async move {
            let _slot = slot;
            session::run(socket, s, address.ip()).await;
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
        Err(StoreError::Banned) => failure(StatusCode::FORBIDDEN, "account suspended"),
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
fn personal<T: serde::Serialize>(data: T) -> Response {
    ([("Cache-Control", "private, no-store")], Json(data)).into_response()
}
async fn rating(State(s): State<Server>, h: HeaderMap) -> Response {
    let uid = match authorize(&s, &h).await {
        Ok(uid) => uid,
        Err(status) => return status.into_response(),
    };
    match s.store.rating(uid).await {
        Ok(report) => personal(report),
        Err(e) => internal(e),
    }
}
async fn stats(State(s): State<Server>, h: HeaderMap) -> Response {
    let uid = match authorize(&s, &h).await {
        Ok(uid) => uid,
        Err(status) => return status.into_response(),
    };
    match s.store.player_stats(uid).await {
        Ok(report) => personal(report),
        Err(e) => internal(e),
    }
}
async fn history(State(s): State<Server>, h: HeaderMap) -> Response {
    let uid = match authorize(&s, &h).await {
        Ok(id) => id,
        Err(status) => return status.into_response(),
    };
    match s.store.history(uid).await {
        Ok(list) => personal(list),
        Err(e) => internal(e),
    }
}
async fn series_history(State(s): State<Server>, h: HeaderMap) -> Response {
    let uid = match authorize(&s, &h).await {
        Ok(uid) => uid,
        Err(status) => return status.into_response(),
    };
    match s.store.series_history(uid).await {
        Ok(items) => personal(items),
        Err(e) => internal(e),
    }
}
async fn series_detail(State(s): State<Server>, h: HeaderMap, Path(id): Path<String>) -> Response {
    let uid = match authorize(&s, &h).await {
        Ok(uid) => uid,
        Err(status) => return status.into_response(),
    };
    match s.store.series_detail(uid, &id).await {
        Ok(Some(item)) => personal(item),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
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
    let code = h.get("X-Replay-Code").and_then(|v| v.to_str().ok());
    match s.store.read_archive(uid, &id, query.seat, code).await {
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
    let Ok(report) = tokio::time::timeout(Duration::from_secs(3), s.lobby.overview()).await else {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "lobby busy");
    };
    personal(
        json!({"rooms":report.rooms,"room_count":report.room_count,"unavailable_rooms":report.unavailable_rooms}),
    )
}

#[derive(serde::Serialize)]
struct AdminOverview {
    #[serde(flatten)]
    lobby: crate::lobby::LobbyOverview,
    connections: usize,
    connection_limit: usize,
    restored: usize,
    uptime_sec: u64,
    storage: Option<crate::storage::StorageHealth>,
    incidents: Vec<Incident>,
}

/// 新接口只读请求头，避免把管理令牌放入查询串。存储探测失败仍可检查房间。
async fn gm_overview(State(s): State<Server>, h: HeaderMap) -> Response {
    if !gm_allowed(&s, &h, &HashMap::new()) {
        return failure(StatusCode::UNAUTHORIZED, "auth failed");
    }
    let (lobby, storage) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(3), s.lobby.overview()),
        tokio::time::timeout(Duration::from_secs(2), s.store.storage_health())
    );
    let Ok(lobby) = lobby else {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "lobby busy");
    };
    let storage = storage.ok().and_then(Result::ok);
    if storage.is_none() {
        s.store
            .incidents
            .push(IncidentKind::StorageProbe, None, None);
    }
    personal(AdminOverview {
        lobby,
        storage,
        connections: s
            .max_connections
            .saturating_sub(s.slots.available_permits()),
        connection_limit: s.max_connections,
        restored: s.restored,
        uptime_sec: s.started.elapsed().as_secs(),
        incidents: s.store.incidents.recent(),
    })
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
    let level = match data.get("bot_level") {
        // 省略时沿用房主设定，未配置的普通桌仍默认普通档。
        None => 0,
        Some(v) => match v.as_u64() {
            Some(n @ 1..=3) => n as u32,
            _ => return failure(StatusCode::BAD_REQUEST, "invalid bot level"),
        },
    };
    match s.lobby.add_bots(id, level).await {
        Ok(room) => Json(room).into_response(),
        Err(Code::NotFound) => failure(StatusCode::NOT_FOUND, "not found"),
        Err(Code::RoomFull) => failure(StatusCode::CONFLICT, "room full"),
        Err(_) => failure(StatusCode::CONFLICT, "bad state"),
    }
}
