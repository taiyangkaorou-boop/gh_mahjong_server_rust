//! 观战用户无权获得个人快照、即时排位信息、其他人的手牌或牌谱。
use super::*;

async fn watch(p: &mut Client, room_id: &str, mode: WatchMode) -> Result<()> {
    p.send(
        Cmd::C2sWatch,
        &C2sWatch {
            mode: mode.into(),
            room_id: room_id.into(),
            ..Default::default()
        },
    )
    .await
}

#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
async fn concealed_kong_and_supplement_are_private_after_real_room_recovery() -> Result<()> {
    use rand::{SeedableRng, rngs::StdRng, seq::SliceRandom};
    use sqlx::types::Json;

    let _exclusive = SERVER.lock().await;
    let s = Running::open().await?;
    let mut owner = s.player().await?;
    owner
        .send(Cmd::C2sPracticeStart, &C2sPracticeStart { bot_level: 1 })
        .await?;
    let room = owner
        .until(Cmd::S2cRoomState)
        .await?
        .decode_body::<S2cRoomState>()?;
    owner.until(Cmd::S2cDeal).await?;
    s.shutdown().await?;

    // 只对隔离库内尚未行牌的测试桌重排原牌墙，把四张 0x11 固定在庄家的前四个发牌位置。
    let pool = sqlx::PgPool::connect(&std::env::var("GBMJ_TEST_DATABASE_URL")?).await?;
    let Json(mut wall): Json<Vec<u8>> = sqlx::query_scalar(
        "SELECT header->'wall' FROM active_rooms WHERE room_id=$1 AND last_step=0",
    )
    .bind(&room.room_id)
    .fetch_one(&pool)
    .await?;
    wall.sort_unstable();
    wall.retain(|&v| v != 0x11);
    ensure!(wall.len() == 140);
    wall.shuffle(&mut StdRng::seed_from_u64(89));
    for position in [0, 4, 8, 12] {
        wall.insert(position, 0x11);
    }
    let changed = sqlx::query(
        "UPDATE active_rooms SET header=jsonb_set(header,'{wall}',$2::jsonb)
         WHERE room_id=$1 AND last_step=0",
    )
    .bind(&room.room_id)
    .bind(Json(&wall))
    .execute(&pool)
    .await?;
    ensure!(changed.rows_affected() == 1);
    let s = Running::open().await?;
    let mut owner = Client::connect(&s.base, owner.token).await?;
    let mut viewer = s.player().await?;
    watch(&mut viewer, &room.room_id, WatchMode::Live).await?;
    viewer.until(Cmd::S2cWatchFrame).await?;
    let before = sync_player(&mut owner).await?;
    let kong = before
        .legal_actions
        .iter()
        .find(|a| a.r#type() == ActionType::ActGangAn && a.tile == 0x11)
        .context("concealed kong offered")?;
    owner.send(Cmd::C2sAction, kong).await?;
    let frame = viewer
        .until(Cmd::S2cWatchFrame)
        .await?
        .decode_body::<S2cWatchFrame>()?;
    for action in [ActionType::ActGangAn, ActionType::ActDraw] {
        let e = frame
            .events
            .iter()
            .find(|e| e.r#type() == action)
            .context("public event")?;
        ensure!(e.tile == 0 && e.tiles.is_empty());
    }
    let table = frame.board.context("public table")?;
    let visible = &table.seats[0].melds[0];
    ensure!(visible.r#type() == ActionType::ActGangAn && visible.tiles.is_empty());
    let after = sync_player(&mut owner).await?;
    ensure!(after.seats[0].melds[0].tiles == [0x11; 4] && after.drawn_tile != 0);
    owner.act(ActionType::ActHu, after.turn_id, 0).await?;
    let end = owner
        .until(Cmd::S2cSettle)
        .await?
        .decode_body::<S2cSettle>()?;
    let db = Store::open(&std::env::var("GBMJ_TEST_DATABASE_URL")?).await?;
    for seat in 0..4u8 {
        let frames = db
            .replay_for_seat(owner.uid, &end.match_id, Some(seat))
            .await?
            .context("missing seat replay")?;
        let mut found = false;
        for frame in frames {
            let e = Envelope::decode(frame.envelope.as_slice())?;
            if e.cmd == Cmd::S2cGameEvent as i32
                && e.decode_body::<S2cGameEvent>()?.r#type() == ActionType::ActGangAn
            {
                ensure!(frame.private_tile == (seat == 0).then_some(0x11));
                found = true;
            }
        }
        ensure!(found);
    }
    s.shutdown().await
}

#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
async fn live_view_is_public_and_never_grants_a_seat_or_replay() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let server = Running::open().await?;
    let mut owner = server.player().await?;
    let mut watcher = server.player().await?;
    owner
        .send(Cmd::C2sPracticeStart, &C2sPracticeStart { bot_level: 2 })
        .await?;
    let info = owner
        .until(Cmd::S2cRoomState)
        .await?
        .decode_body::<S2cRoomState>()?;
    let deal = owner.until(Cmd::S2cDeal).await?.decode_body::<S2cDeal>()?;
    watcher
        .send(
            Cmd::C2sRoomJoin,
            &C2sRoomJoin {
                room_id: info.room_id.clone(),
                accept_sixteen: false,
                ..Default::default()
            },
        )
        .await?;
    watcher.until(Cmd::S2cRoomState).await?;
    watch(&mut watcher, "", WatchMode::Live).await?;
    let ack = watcher.until(Cmd::S2cWatchState).await?;
    ensure!(ack.seq == 1 && ack.decode_body::<S2cWatchState>()?.delay_ms == 0);
    let frame = watcher.next().await?;
    ensure!(frame.cmd == Cmd::S2cWatchFrame as i32);
    let frame = frame.decode_body::<S2cWatchFrame>()?;
    let board = frame.board.context("board")?;
    ensure!(frame.room_id == info.room_id && frame.mode == MatchMode::Practice as i32);
    ensure!(board.seats.iter().map(|s| s.hand_count).collect::<Vec<_>>() == [14, 13, 13, 13]);
    ensure!(frame.events.is_empty() && frame.result.is_none());
    watcher
        .send(
            Cmd::C2sGameSync,
            &C2sGameSync {
                include_waits: true,
            },
        )
        .await?;
    rejected(&mut watcher, Code::PermDenied).await?;
    watcher.act(ActionType::ActHu, deal.turn_id, 0).await?;
    rejected(&mut watcher, Code::PermDenied).await?;
    watch(&mut owner, "", WatchMode::Live).await?;
    rejected(&mut owner, Code::PermDenied).await?;
    owner.act(ActionType::ActHu, deal.turn_id, 0).await?;
    let actual = owner
        .until(Cmd::S2cSettle)
        .await?
        .decode_body::<S2cSettle>()?;
    let last = watcher.next().await?;
    ensure!(last.cmd == Cmd::S2cWatchFrame as i32);
    let public = last
        .decode_body::<S2cWatchFrame>()?
        .result
        .context("public result")?;
    ensure!(public.match_id == actual.match_id && public.scores == actual.scores);
    let replay = server
        .http
        .get(format!(
            "http://{}/v1/replays/{}",
            server.base, actual.match_id
        ))
        .bearer_auth(&watcher.token)
        .send()
        .await?;
    ensure!(replay.status() == 404);
    watch(&mut watcher, "", WatchMode::Off).await?;
    watcher.until(Cmd::S2cWatchState).await?;
    server.shutdown().await
}

#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL and the full spectator delay"]
async fn ranked_result_waits_fifteen_seconds_after_a_blocked_commit() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let server = Running::open().await?;
    let pool = sqlx::PgPool::connect(&std::env::var("GBMJ_TEST_DATABASE_URL")?).await?;
    let mut players = Vec::new();
    for _ in 0..4 {
        let mut p = server.player().await?;
        p.send(Cmd::C2sRankedJoin, &C2sRankedJoin { total_hands: 4 })
            .await?;
        p.until(Cmd::S2cMatchState).await?;
        players.push(p);
    }
    let room = players[0]
        .until(Cmd::S2cRoomState)
        .await?
        .decode_body::<S2cRoomState>()?;
    let deal = players[0]
        .until(Cmd::S2cDeal)
        .await?
        .decode_body::<S2cDeal>()?;
    let mut viewer = server.player().await?;
    watch(&mut viewer, &room.room_id, WatchMode::Live).await?;
    rejected(&mut viewer, Code::PermDenied).await?;
    let subscribed = std::time::Instant::now();
    watch(&mut viewer, &room.room_id, WatchMode::Delayed).await?;
    let ack = viewer.next().await?;
    ensure!(
        ack.cmd == Cmd::S2cWatchState as i32
            && ack.decode_body::<S2cWatchState>()?.delay_ms == 15_000
    );
    let mut gate = pool.begin().await?;
    let pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM active_rooms WHERE room_id=$1 FOR UPDATE")
            .bind(&room.room_id)
            .fetch_one(&mut *gate)
            .await?;
    players[0].act(ActionType::ActHu, deal.turn_id, 0).await?;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(&pool)
            .await?;
            if blocked {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    tokio::time::sleep(Duration::from_millis(850)).await;
    let unlock = std::time::Instant::now();
    gate.rollback().await?;
    let end = players[0]
        .until(Cmd::S2cSettle)
        .await?
        .decode_body::<S2cSettle>()?;
    // 用 next 断言中间没有提前泄露比赛结果的普通房间通知。
    let first = viewer.next().await?;
    ensure!(subscribed.elapsed() >= Duration::from_secs(15));
    ensure!(
        first.cmd == Cmd::S2cWatchFrame as i32
            && first.decode_body::<S2cWatchFrame>()?.result.is_none()
    );
    let last = viewer.next().await?;
    ensure!(unlock.elapsed() >= Duration::from_secs(15));
    ensure!(last.cmd == Cmd::S2cWatchFrame as i32);
    let frame = last.decode_body::<S2cWatchFrame>()?;
    ensure!(frame.result.context("delayed result")?.match_id == end.match_id);
    ensure!(frame.competition.context("competition")?.hand == 1);
    players[0]
        .send(
            Cmd::C2sDissolve,
            &C2sDissolve {
                vote_id: String::new(),
                agree: Some(true),
            },
        )
        .await?;
    let vote = players[0]
        .until(Cmd::S2cDissolveState)
        .await?
        .decode_body::<S2cDissolveState>()?;
    ensure!(vote.eligible.len() == 4 && !vote.eligible.contains(&viewer.uid));
    for p in &mut players[1..] {
        p.send(
            Cmd::C2sDissolve,
            &C2sDissolve {
                vote_id: vote.vote_id.clone(),
                agree: Some(true),
            },
        )
        .await?;
    }
    players[0].until(Cmd::S2cRoomExit).await?;
    server.shutdown().await
}
