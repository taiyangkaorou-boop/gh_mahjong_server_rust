#[path = "../examples/support/client.rs"]
mod client;
#[path = "server_end_to_end/dissolution.rs"]
mod dissolution;
#[path = "server_end_to_end/extensions.rs"]
mod extensions;
#[path = "server_end_to_end/personal.rs"]
mod personal;
#[path = "server_end_to_end/ranked.rs"]
mod ranked;
#[path = "server_end_to_end/settlement_queue.rs"]
mod settlement_queue;
#[path = "../examples/support/workload.rs"]
mod workload;
use anyhow::{Context, Result, ensure};
use client::{Client, SyncMode};
use gh_mahjong_server_rust::{
    config::Config,
    network::server::serve,
    proto::*,
    storage::{ReplayFrame, Store},
};
use prost::Message;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{net::TcpListener, sync::oneshot};

// 一份数据库同时只允许一个服务进程恢复牌局。
static SERVER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires GBMJ_TEST_DATABASE_URL, creates four disposable accounts per room"]
async fn concurrent_rooms_play_to_settlement() -> Result<()> {
    run_tables(SyncMode::Events).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
async fn snapshots_match_the_current_turn_with_and_without_waits() -> Result<()> {
    for mode in [SyncMode::Snapshot, SyncMode::Waits] {
        run_tables(mode).await?;
    }
    Ok(())
}

async fn run_tables(mode: SyncMode) -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let url = std::env::var("GBMJ_TEST_DATABASE_URL")?;
    let store = Store::open(&url).await?;
    let listen = TcpListener::bind("127.0.0.1:0").await?;
    let base = listen.local_addr()?.to_string();
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(serve(
        listen,
        store,
        Config {
            database_url: url.clone(),
            ..Default::default()
        },
        async {
            let _ = stopped.await;
        },
    ));
    let rooms = std::env::var("GBMJ_TEST_ROOMS")
        .ok()
        .map(|n| n.parse())
        .transpose()?
        .unwrap_or(4);
    let result = workload::play_rooms(&base, rooms, mode).await;
    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(30), server).await???;
    let ids = result?;
    let db = sqlx::PgPool::connect(&url).await?;
    let persisted: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM match_seats WHERE match_id = ANY($1)
         AND (coalesce(octet_length(replay_bin), 0) > 0 OR jsonb_array_length(replay) > 0)",
    )
    .bind(&ids)
    .fetch_one(&db)
    .await?;
    ensure!(persisted as usize == rooms * 4, "missing per-seat replays");
    Ok(())
}

#[tokio::test]
#[ignore = "requires GBMJ_TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
async fn legacy_room_reconnect_bots_settlement_and_private_replay() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let url = std::env::var("GBMJ_TEST_DATABASE_URL")?;
    let store = Store::open(&url).await?;
    let listen = TcpListener::bind("127.0.0.1:0").await?;
    let base = listen.local_addr()?.to_string();
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(serve(
        listen,
        store,
        Config {
            database_url: url,
            gm_token: "integration".into(),
            ..Default::default()
        },
        async {
            let _ = stopped.await;
        },
    ));
    let http = reqwest::Client::new();
    let url = format!("http://{base}");
    let prefix = rand::random::<u32>();
    let mut owner = Client::register(&http, &base, format!("o{prefix:x}")).await?;
    let mut friend = Client::register(&http, &base, format!("f{prefix:x}")).await?;
    owner
        .send(Cmd::C2sFriendAsk, &C2sFriendAsk { peer: friend.uid })
        .await?;
    let request = friend
        .until(Cmd::S2cFriendSync)
        .await?
        .decode_body::<S2cFriendSync>()?;
    assert_eq!(request.pending[0].uid, owner.uid);
    friend
        .send(
            Cmd::C2sFriendResp,
            &C2sFriendResp {
                peer: owner.uid,
                accept: true,
            },
        )
        .await?;
    loop {
        if !owner
            .until(Cmd::S2cFriendSync)
            .await?
            .decode_body::<S2cFriendSync>()?
            .friends
            .is_empty()
        {
            break;
        }
    }
    owner
        .send(
            Cmd::C2sRoomCreate,
            &C2sRoomCreate {
                turn_sec: 120,
                extra_sec: 300,
                sixteen: false,
                ..Default::default()
            },
        )
        .await?;
    let room = owner
        .until(Cmd::S2cRoomState)
        .await?
        .decode_body::<S2cRoomState>()?
        .room_id;
    owner
        .send(Cmd::C2sRoomInvite, &C2sRoomInvite { uid: friend.uid })
        .await?;
    assert_eq!(
        friend
            .until(Cmd::S2cRoomState)
            .await?
            .decode_body::<S2cRoomState>()?
            .invite_hint,
        room
    );
    owner.send(Cmd::C2sRoomSit, &C2sRoomSit { seat: 0 }).await?;
    owner.until(Cmd::S2cRoomState).await?;
    assert_eq!(
        http.get(format!("{url}/gm/api/rooms"))
            .send()
            .await?
            .status(),
        401
    );
    let snap: Value = http
        .post(format!("{url}/gm/api/addbot"))
        .header("X-GM-Token", "integration")
        .json(&json!({"room_id":room}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(snap["added"], 3);
    assert_eq!(snap["seats"][1]["bot"], true);
    owner
        .send(Cmd::C2sRoomReady, &C2sRoomReady { ready: true })
        .await?;
    owner.send(Cmd::C2sRoomStart, &C2sRoomStart {}).await?;
    let deal = owner.until(Cmd::S2cDeal).await?.decode_body::<S2cDeal>()?;
    // 同 uid 顶号触发旧连接清理，验证新连接仍能恢复并继续行牌。
    let mut back = Client::connect(&base, owner.token.clone()).await?;
    back.send(Cmd::C2sGameSync, &C2sGameSync::default()).await?;
    let resume = back
        .until(Cmd::S2cGameSnapshot)
        .await?
        .decode_body::<S2cGameSnapshot>()?;
    assert_eq!(resume.room_id, room);
    assert_eq!(resume.hand, deal.hand);
    assert!(resume.awaiting_action);
    let history: Vec<Value> = http
        .get(format!("{url}/v1/matches"))
        .bearer_auth(&back.token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(history.is_empty());
    let (result, _) = back.play(deal, SyncMode::Events).await?;
    assert_eq!(result.scores.iter().sum::<i32>(), 0);
    assert_ne!(result.hu_kind, 4);
    let endpoint = format!("{url}/v1/replays/{}", result.match_id);
    let replay = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let resp = http.get(&endpoint).bearer_auth(&back.token).send().await?;
            if resp.status() == 200 {
                return resp.json::<Vec<Value>>().await;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await??;
    let raw: Vec<u8> =
        serde_json::from_value(replay.first().context("empty replay")?["envelope"].clone())?;
    assert_eq!(
        Envelope::decode(raw.as_slice())?
            .decode_body::<S2cDeal>()?
            .seat,
        0
    );
    assert_eq!(
        http.get(&endpoint)
            .bearer_auth(&friend.token)
            .send()
            .await?
            .status(),
        404
    );
    let own: Vec<ReplayFrame> = serde_json::from_value(Value::Array(replay.clone()))?;
    assert_eq!(own[0].private_tile.map(u32::from), Some(resume.drawn_tile));
    for seat in 0..4 {
        let target = format!("{endpoint}?seat={seat}");
        let frames: Vec<ReplayFrame> = http
            .get(&target)
            .bearer_auth(&back.token)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let deal = Envelope::decode(frames[0].envelope.as_slice())?.decode_body::<S2cDeal>()?;
        assert_eq!(deal.seat, seat);
        assert_eq!(deal.hand.len(), if seat == 0 { 14 } else { 13 });
        assert_eq!(frames.len(), own.len());
        for (view, original) in frames.iter().zip(&own) {
            assert_eq!(view.at_ms, original.at_ms);
            let env = Envelope::decode(view.envelope.as_slice())?;
            if env.cmd == Cmd::S2cGameEvent as i32 {
                let event = env.decode_body::<S2cGameEvent>()?;
                if event.r#type == ActionType::ActDraw as i32 {
                    assert_eq!(event.tile != 0, event.seat == seat);
                }
            }
        }
        assert_eq!(
            http.get(&target)
                .bearer_auth(&friend.token)
                .send()
                .await?
                .status(),
            404
        );
    }
    assert_eq!(
        http.get(format!("{endpoint}?seat=2"))
            .send()
            .await?
            .status(),
        401
    );
    for invalid in ["-1", "4", "east"] {
        assert_eq!(
            http.get(format!("{endpoint}?seat={invalid}"))
                .bearer_auth(&back.token)
                .send()
                .await?
                .status(),
            400
        );
    }
    let history: Vec<Value> = http
        .get(format!("{url}/v1/matches"))
        .bearer_auth(&back.token)
        .send()
        .await?
        .json()
        .await?;
    ensure!(history.iter().any(|r| r["match_id"] == result.match_id));
    stop.send(()).ok();
    tokio::time::timeout(Duration::from_secs(10), server).await???;
    Ok(())
}

/// 同账号只允许一条连接。测试真实鉴权退出帧、GM 权限和撤销后的 HTTP、WebSocket 会话。
#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
async fn session_replacement_and_manual_bans_revoke_live_access() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let url = std::env::var("GBMJ_TEST_DATABASE_URL")?;
    let store = Store::open(&url).await?;
    let listen = TcpListener::bind("127.0.0.1:0").await?;
    let base = listen.local_addr()?.to_string();
    let (stop, stopped) = oneshot::channel();
    let admin = format!("{:032x}", rand::random::<u128>());
    let server = tokio::spawn(serve(
        listen,
        store,
        Config {
            database_url: url.clone(),
            gm_token: admin.clone(),
            ..Default::default()
        },
        async {
            let _ = stopped.await;
        },
    ));
    let http = reqwest::Client::new();
    let mut first = Client::register(&http, &base, format!("u{:x}", rand::random::<u32>())).await?;
    let mut second = Client::connect(&base, first.token.clone()).await?;
    let expired = first.until(Cmd::S2cAuth).await?;
    ensure!(expired.seq == 0 && expired.code == Code::AuthFail as i32);
    second.send(Cmd::C2sFriendList, &C2sFriendList {}).await?;
    second.until(Cmd::S2cFriendSync).await?;
    let db = sqlx::PgPool::connect(&url).await?;
    let alerts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM reviews WHERE actor=$1 AND kind='multi_login'")
            .bind(second.uid)
            .fetch_one(&db)
            .await?;
    ensure!(alerts == 1);
    let api = format!("http://{base}");
    let token = second.token.clone();
    let uid = second.uid;
    let board = || http.get(format!("{api}/v1/rankings")).bearer_auth(&token);
    ensure!(board().send().await?.status() == 200);
    let decision = |action: &str| {
        http.post(format!("{api}/gm/api/decision"))
            .json(&json!({"action":action,"uid":uid,"hours":1,"reason":"联调复核"}))
    };
    ensure!(
        decision("ban")
            .bearer_auth(&second.token)
            .send()
            .await?
            .status()
            == 401
    );
    ensure!(
        http.get(format!("{api}/gm/api/reviews"))
            .send()
            .await?
            .status()
            == 401
    );
    decision("ban")
        .header("X-GM-Token", &admin)
        .send()
        .await?
        .error_for_status()?;
    let rejected = second.until(Cmd::S2cAuth).await?;
    ensure!(rejected.seq == 0 && rejected.code == Code::AuthFail as i32);
    ensure!(board().send().await?.status() == 401);
    decision("unban")
        .header("X-GM-Token", &admin)
        .send()
        .await?
        .error_for_status()?;
    ensure!(board().send().await?.status() == 401);
    ensure!(Client::connect(&base, second.token).await.is_err());
    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(10), server).await???;
    Ok(())
}

/// 真正终止子进程，避免把优雅关机保存的状态当成崩溃恢复。
struct RunningServer {
    process: std::process::Child,
    logs: std::path::PathBuf,
}
impl Drop for RunningServer {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        if self.logs.parent() == Some(std::env::temp_dir().as_path()) {
            let _ = std::fs::remove_dir_all(&self.logs);
        }
    }
}
async fn launch(base: &str, url: &str) -> Result<RunningServer> {
    let logs = std::env::temp_dir().join(format!("gbmj_test_{:032x}", rand::random::<u128>()));
    std::fs::create_dir(&logs)?;
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_gh_mahjong_server_rust"));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let process = command
        .env("DATABASE_URL", url)
        .env("GBMJ_LISTEN", base)
        .env("GBMJ_LOG_DIR", &logs)
        .env("GBMJ_LOG_LEVEL", "warning")
        .env_remove("GBMJ_GM_TOKEN")
        .spawn()?;
    let mut running = RunningServer { process, logs };
    for _ in 0..300 {
        if let Some(status) = running.process.try_wait()? {
            anyhow::bail!("server exited {status}");
        }
        if reqwest::get(format!("http://{base}/healthz"))
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            return Ok(running);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("server start timed out")
}
async fn sync_player(c: &mut Client) -> Result<S2cGameSnapshot> {
    c.send(
        Cmd::C2sGameSync,
        &C2sGameSync {
            include_waits: true,
        },
    )
    .await?;
    Ok(c.until(Cmd::S2cGameSnapshot).await?.decode_body()?)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL; includes 15 real ten-second intervals"]
async fn ranked_series_survives_two_process_kills_and_finishes_once() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let url = std::env::var("GBMJ_TEST_DATABASE_URL")?;
    let base = TcpListener::bind("127.0.0.1:0")
        .await?
        .local_addr()?
        .to_string();
    let http = reqwest::Client::new();
    let server = launch(&base, &url).await?;
    let mut players = futures_util::future::try_join_all(
        (0..4).map(|_| Client::register(&http, &base, format!("s{:x}", rand::random::<u32>()))),
    )
    .await?;
    let tokens: Vec<_> = players.iter().map(|c| c.token.clone()).collect();
    for p in &mut players {
        p.send(Cmd::C2sMatchJoin, &C2sMatchJoin { sixteen: true })
            .await?;
        // 等待前三人的排队回包，确保首盘座次确定。
        if p.token != tokens[3] {
            p.until(Cmd::S2cMatchState).await?;
        }
    }
    let deal = players[0]
        .until(Cmd::S2cDeal)
        .await?
        .decode_body::<S2cDeal>()?;
    let id = deal.competition.context("ranked room")?.id;
    players[0]
        .act(
            ActionType::ActDiscard,
            deal.turn_id,
            u32::from(deal.hand[0]),
        )
        .await?;
    let event = players[1]
        .until(Cmd::S2cGameEvent)
        .await?
        .decode_body::<S2cGameEvent>()?;
    let turn = if event.r#type() == ActionType::ActDiscard {
        event.turn_id
    } else {
        loop {
            let e = players[1]
                .until(Cmd::S2cGameEvent)
                .await?
                .decode_body::<S2cGameEvent>()?;
            if e.r#type() == ActionType::ActDiscard {
                break e.turn_id;
            }
        }
    };
    players[1].act(ActionType::ActPass, turn, 0).await?;
    let mut before = Vec::new();
    for p in &mut players {
        before.push(sync_player(p).await?);
    }
    ensure!(!before[1].awaiting_action && before[2].awaiting_action);
    drop(server);
    drop(players);
    let server = launch(&base, &url).await?;
    let mut players = Vec::new();
    for token in &tokens {
        let mut p = Client::connect(&base, token.clone()).await?;
        if players.is_empty() {
            let frozen = sync_player(&mut p).await?;
            ensure!((1..=60_000).contains(&frozen.recovery_ms) && frozen.legal_actions.is_empty());
        }
        players.push(p);
    }
    for (p, prev) in players.iter_mut().zip(&before) {
        let mut state = sync_player(p).await?;
        ensure!(state.recovery_ms == 0);
        state.wait_ms = prev.wait_ms;
        ensure!(&state == prev, "resumed seat mismatch");
    }
    for p in &mut players[2..] {
        p.act(ActionType::ActPass, turn, 0).await?;
    }
    let mut after = sync_player(&mut players[1]).await?;
    while after.turn_id == turn {
        after = sync_player(&mut players[1]).await?;
    }
    players[1].act(ActionType::ActHu, after.turn_id, 0).await?;
    let first = players[0]
        .until(Cmd::S2cSettle)
        .await?
        .decode_body::<S2cSettle>()?;
    drop(server);
    drop(players);
    let _server = launch(&base, &url).await?;
    let mut players =
        futures_util::future::try_join_all(tokens.into_iter().map(|t| Client::connect(&base, t)))
            .await?;
    for p in &mut players {
        let recovered = p.until(Cmd::S2cSettle).await?.decode_body::<S2cSettle>()?;
        ensure!(first == recovered);
    }
    for n in 2..=16 {
        let mut banker = None;
        for (i, p) in players.iter_mut().enumerate() {
            let d = p.until(Cmd::S2cDeal).await?.decode_body::<S2cDeal>()?;
            let c = d.competition.context("series dropped")?;
            ensure!(
                c.id == id
                    && c.hand == n
                    && d.wind == 0x41 + (n - 1) / 4
                    && c.players[d.seat as usize] == p.uid
            );
            if d.seat == 0 {
                banker = Some((i, d.turn_id));
            }
        }
        // 显式报和（包括错和）可确定地走完结算路径，避免依赖随机牌型。
        let (i, t) = banker.context("missing banker")?;
        players[i].act(ActionType::ActHu, t, 0).await?;
        for p in &mut players {
            let result = p.until(Cmd::S2cSettle).await?.decode_body::<S2cSettle>()?;
            let c = result.competition.context("settlement missing")?;
            ensure!(c.complete == (n == 16) && c.totals.iter().sum::<i32>() == 0);
            if n == 16 {
                ensure!(c.standard_twelfths.iter().sum::<u32>() == 84);
            }
        }
    }
    let db = sqlx::PgPool::connect(&url).await?;
    let counts:(i64,i64)=sqlx::query_as("SELECT count(DISTINCT h.match_id),count(s.standard_twelfths)
        FROM competition_hands h JOIN competition_scores s USING(match_id) WHERE competition_id=$1 AND ranked")
        .bind(&id).fetch_one(&db).await?;
    ensure!(counts == (16, 4));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL and a real 60 second recovery window"]
async fn unclaimed_table_waits_for_recovery_then_auto_plays() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let url = std::env::var("GBMJ_TEST_DATABASE_URL")?;
    let base = TcpListener::bind("127.0.0.1:0")
        .await?
        .local_addr()?
        .to_string();
    let http = reqwest::Client::new();
    let db = sqlx::PgPool::connect(&url).await?;
    let server = launch(&base, &url).await?;
    let mut player =
        Client::register(&http, &base, format!("r{:x}", rand::random::<u32>())).await?;
    player
        .send(Cmd::C2sPracticeStart, &C2sPracticeStart { bot_level: 3 })
        .await?;
    let room = player
        .until(Cmd::S2cRoomState)
        .await?
        .decode_body::<S2cRoomState>()?
        .room_id;
    player.until(Cmd::S2cDeal).await?;
    let id: String = sqlx::query_scalar("SELECT match_id FROM active_rooms WHERE room_id=$1")
        .bind(&room)
        .fetch_one(&db)
        .await?;
    drop(server);
    drop(player);
    let _restarted = launch(&base, &url).await?;
    tokio::time::sleep(Duration::from_secs(55)).await;
    let waiting: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM active_rooms WHERE match_id=$1)
                AND NOT EXISTS(SELECT 1 FROM active_moves WHERE match_id=$1)",
    )
    .bind(&id)
    .fetch_one(&db)
    .await?;
    ensure!(
        waiting,
        "offline seat acted before the grace period expired"
    );
    tokio::time::timeout(Duration::from_secs(40), async {
        loop {
            let n: i64 = sqlx::query_scalar("SELECT count(*) FROM match_seats WHERE match_id=$1")
                .bind(&id)
                .fetch_one(&db)
                .await?;
            if n == 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        Ok::<(), sqlx::Error>(())
    })
    .await??;
    let active: i64 = sqlx::query_scalar("SELECT count(*) FROM active_rooms WHERE match_id=$1")
        .bind(&id)
        .fetch_one(&db)
        .await?;
    ensure!(active == 0, "settled room still active");
    Ok(())
}
