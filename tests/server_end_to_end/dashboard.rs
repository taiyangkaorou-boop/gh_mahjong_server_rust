//! 管理概览必须独立鉴权，且不得等待一张忙桌拖住其余房间。
use super::*;

impl Running {
    async fn overview(&self) -> Result<Value> {
        let r = self
            .http
            .get(format!("http://{}/gm/api/overview", self.base))
            .header("X-GM-Token", ADMIN)
            .send()
            .await?
            .error_for_status()?;
        ensure!(r.headers()["cache-control"] == "private, no-store");
        Ok(r.json::<Value>().await?)
    }
}

#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
async fn overview_is_disabled_without_a_token_and_requires_the_gm_header() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let disabled = Running::configured("").await?;
    for path in ["/gm", "/gm/api/overview", "/gm/api/rooms"] {
        ensure!(
            disabled
                .http
                .get(format!("http://{}{path}", disabled.base))
                .header("X-GM-Token", ADMIN)
                .send()
                .await?
                .status()
                == 404
        );
    }
    disabled.shutdown().await?;
    let s = Running::open().await?;
    let mut p = s.player().await?;
    let mut w = s.player().await?;
    let mut first = s.player().await?;
    let mut second = s.player().await?;
    let mut third = s.player().await?;
    let endpoint = format!("http://{}/gm/api/overview", s.base);
    for req in [
        s.http.get(&endpoint),
        s.http.get(&endpoint).bearer_auth(&p.token),
        s.http.get(&endpoint).query(&[("token", ADMIN)]),
        s.http.get(&endpoint).header("X-GM-Token", "incorrect"),
    ] {
        ensure!(req.send().await?.status() == 401);
    }
    p.send(Cmd::C2sPracticeStart, &C2sPracticeStart { bot_level: 1 })
        .await?;
    let room = p
        .until(Cmd::S2cRoomState)
        .await?
        .decode_body::<S2cRoomState>()?;
    let deal = p.until(Cmd::S2cDeal).await?.decode_body::<S2cDeal>()?;
    w.send(
        Cmd::C2sWatch,
        &C2sWatch {
            room_id: room.room_id.clone(),
            mode: WatchMode::Delayed.into(),
            ..Default::default()
        },
    )
    .await?;
    w.until(Cmd::S2cWatchState).await?;
    first
        .send(Cmd::C2sMatchJoin, &C2sMatchJoin::default())
        .await?;
    second
        .send(Cmd::C2sMatchJoin, &C2sMatchJoin { sixteen: true })
        .await?;
    third
        .send(Cmd::C2sRankedJoin, &C2sRankedJoin { total_hands: 4 })
        .await?;
    for queued in [&mut first, &mut second, &mut third] {
        queued.until(Cmd::S2cMatchState).await?;
    }
    let report = s.overview().await?;
    ensure!(report["online"] == 5 && report["connections"] == 5);
    ensure!(
        report["casual_queue"] == 1
            && report["competition_queue"] == 1
            && report["ranked_queue"] == 1
    );
    ensure!(
        report["storage"]["checkpoints"]
            .as_i64()
            .unwrap_or_default()
            >= 1
    );
    let item = report["rooms"]
        .as_array()
        .context("room list")?
        .iter()
        .find(|v| v["room_id"] == room.room_id)
        .context("practice room")?;
    ensure!(item["bot_level"] == 1 && item["delayed_spectators"] == 1 && item["spectators"] == 1);
    ensure!(
        item["mode"] == MatchMode::Practice as i32
            && item["total_hands"] == 1
            && item["match_id"].is_string()
    );
    let text = report.to_string();
    for secret in [
        "wall",
        "replay",
        "payload",
        "pass_hash",
        "legal_actions",
        "drawn_tile",
        "private_tile",
        ADMIN,
        &p.token,
    ] {
        ensure!(!text.contains(secret));
    }
    let pool = sqlx::PgPool::connect(&std::env::var("GBMJ_TEST_DATABASE_URL")?).await?;
    let mut gate = pool.begin().await?;
    sqlx::query("SELECT uid FROM accounts WHERE uid=$1 FOR UPDATE")
        .bind(p.uid)
        .execute(&mut *gate)
        .await?;
    p.act(ActionType::ActHu, deal.turn_id, 0).await?;
    let result = p.until(Cmd::S2cSettle).await?.decode_body::<S2cSettle>()?;
    let report = s.overview().await?;
    ensure!(report["storage"]["pending"] == 1 && report["storage"]["retrying"] == 1);
    ensure!(
        report["incidents"][0]["kind"] == "settlement"
            && report["incidents"][0]["match_id"] == result.match_id
    );
    gate.rollback().await?;
    s.shutdown().await
}

#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
async fn failed_storage_probe_preserves_the_directory_and_recovers_on_next_read() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let s = Running::open().await?;
    let mut p = s.player().await?;
    p.send(Cmd::C2sRoomCreate, &C2sRoomCreate::default())
        .await?;
    let state = p
        .until(Cmd::S2cRoomState)
        .await?
        .decode_body::<S2cRoomState>()?;
    let pool = sqlx::PgPool::connect(&std::env::var("GBMJ_TEST_DATABASE_URL")?).await?;
    let mut gate = pool.begin().await?;
    sqlx::query("LOCK TABLE active_rooms IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *gate)
        .await?;
    let report = tokio::time::timeout(Duration::from_secs(4), s.overview()).await??;
    ensure!(report["storage"].is_null() && report["incidents"][0]["kind"] == "storage_probe");
    ensure!(
        report["rooms"]
            .as_array()
            .context("rooms")?
            .iter()
            .any(|r| r["room_id"] == state.room_id)
    );
    gate.rollback().await?;
    let healthy = s.overview().await?;
    ensure!(healthy["storage"]["pending"] == 0 && healthy["storage"]["oldest_pending_sec"] == 0);
    ensure!(healthy["incidents"][0]["kind"] == "storage_probe");
    s.shutdown().await
}

#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
async fn one_blocked_table_is_reported_without_hiding_responsive_rooms() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let s = Running::open().await?;
    let mut owner = s.player().await?;
    let mut other = s.player().await?;
    owner
        .send(Cmd::C2sPracticeStart, &C2sPracticeStart { bot_level: 1 })
        .await?;
    let busy = owner
        .until(Cmd::S2cRoomState)
        .await?
        .decode_body::<S2cRoomState>()?;
    let d = owner.until(Cmd::S2cDeal).await?.decode_body::<S2cDeal>()?;
    other
        .send(Cmd::C2sRoomCreate, &C2sRoomCreate::default())
        .await?;
    let free = other
        .until(Cmd::S2cRoomState)
        .await?
        .decode_body::<S2cRoomState>()?;
    let pool = sqlx::PgPool::connect(&std::env::var("GBMJ_TEST_DATABASE_URL")?).await?;
    let mut gate = pool.begin().await?;
    let pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM active_rooms WHERE room_id=$1 FOR UPDATE")
            .bind(&busy.room_id)
            .fetch_one(&mut *gate)
            .await?;
    owner.act(ActionType::ActHu, d.turn_id, 0).await?;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let locked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(&pool)
            .await?;
            if locked {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    let old = s
        .http
        .get(format!("http://{}/gm/api/rooms", s.base))
        .header("X-GM-Token", ADMIN);
    let legacy = tokio::time::timeout(Duration::from_secs(2), old.send())
        .await
        .context("one blocked table stalled the room list")??
        .json::<Value>()
        .await?;
    let report = tokio::time::timeout(Duration::from_secs(2), s.overview()).await??;
    for response in [legacy, report] {
        ensure!(response["unavailable_rooms"] == 1);
        ensure!(
            response["rooms"]
                .as_array()
                .context("rooms")?
                .iter()
                .any(|r| r["room_id"] == free.room_id)
        );
    }
    gate.rollback().await?;
    owner.until(Cmd::S2cSettle).await?;
    ensure!(s.overview().await?["unavailable_rooms"] == 0);
    s.shutdown().await
}
