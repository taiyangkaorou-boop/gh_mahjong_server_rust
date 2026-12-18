//! 协商解散必须保留已结算的盘、释放所有成员，不能让重启或换座改变表决权。
use super::*;

async fn agree(p: &mut Client, id: &str) -> Result<S2cDissolveState> {
    p.send(
        Cmd::C2sDissolve,
        &C2sDissolve {
            vote_id: id.into(),
            agree: Some(true),
        },
    )
    .await?;
    loop {
        let s = p
            .until(Cmd::S2cDissolveState)
            .await?
            .decode_body::<S2cDissolveState>()?;
        if s.agreed.contains(&p.uid) {
            return Ok(s);
        }
    }
}

#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
async fn acknowledged_vote_and_rejection_preserve_the_action_clock_across_process_kills()
-> Result<()> {
    let _exclusive = SERVER.lock().await;
    let url = std::env::var("GBMJ_TEST_DATABASE_URL")?;
    let base = TcpListener::bind("127.0.0.1:0")
        .await?
        .local_addr()?
        .to_string();
    let mut server = launch(&base, &url).await?;
    let http = reqwest::Client::new();
    let mut players = Vec::new();
    for n in 0..4 {
        let mut p =
            Client::register(&http, &base, format!("tc{:08x}", rand::random::<u32>())).await?;
        p.send(Cmd::C2sMatchJoin, &C2sMatchJoin::default()).await?;
        if n < 3 {
            p.until(Cmd::S2cMatchState).await?;
        }
        players.push(p);
    }
    let tokens = players.iter().map(|p| p.token.clone()).collect::<Vec<_>>();
    let deal = players[0]
        .until(Cmd::S2cDeal)
        .await?
        .decode_body::<S2cDeal>()?;
    let mut id = String::new();
    for reject in [false, true] {
        // 用投票前后的两次快照夹住提交时刻，断言不依赖机器或数据库速度。
        tokio::time::sleep(Duration::from_millis(200)).await;
        let before = sync_player(&mut players[0]).await?;
        if reject {
            players[1]
                .send(
                    Cmd::C2sDissolve,
                    &C2sDissolve {
                        vote_id: id.clone(),
                        agree: Some(false),
                    },
                )
                .await?;
            let denied = players[1]
                .until(Cmd::S2cDissolveState)
                .await?
                .decode_body::<S2cDissolveState>()?;
            ensure!(denied.status() == DissolveStatus::Rejected);
        } else {
            id = agree(&mut players[0], "").await?.vote_id;
        }
        let after = sync_player(&mut players[0]).await?;
        drop(server);
        players.clear();
        server = launch(&base, &url).await?;
        for token in &tokens {
            let mut p = Client::connect(&base, token.clone()).await?;
            if players.is_empty() {
                let state = p
                    .until(Cmd::S2cRoomState)
                    .await?
                    .decode_body::<S2cRoomState>()?;
                ensure!(state.dissolve.is_some() != reject);
                let frozen = sync_player(&mut p).await?;
                ensure!(
                    frozen.recovery_ms > 0
                        && frozen.legal_actions.is_empty()
                        && frozen.turn_id == deal.turn_id
                );
                ensure!(
                    (after.wait_ms..=before.wait_ms).contains(&frozen.wait_ms),
                    "vote clock {} should be in [{},{}]",
                    frozen.wait_ms,
                    after.wait_ms,
                    before.wait_ms
                );
            }
            players.push(p);
        }
    }
    players[0]
        .act(
            ActionType::ActDiscard,
            deal.turn_id,
            u32::from(deal.hand[0]),
        )
        .await?;
    let after = sync_player(&mut players[0]).await?;
    let pool = sqlx::PgPool::connect(&url).await?;
    let (step, has_vote_clock): (i32, bool) = sqlx::query_as(
        "SELECT last_step, header ? 'vote_elapsed' FROM active_rooms WHERE room_id=$1",
    )
    .bind(&after.room_id)
    .fetch_one(&pool)
    .await?;
    ensure!(step == 1 && !has_vote_clock);
    let close = agree(&mut players[0], "").await?;
    for p in &mut players[1..] {
        agree(p, &close.vote_id).await?;
    }
    players[0].until(Cmd::S2cRoomExit).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
async fn dissolution_before_first_settlement_leaves_no_history_and_releases_player() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let url = std::env::var("GBMJ_TEST_DATABASE_URL")?;
    let base = TcpListener::bind("127.0.0.1:0")
        .await?
        .local_addr()?
        .to_string();
    let _server = launch(&base, &url).await?;
    let pool = sqlx::PgPool::connect(&url).await?;
    let mut p = Client::register(
        &reqwest::Client::new(),
        &base,
        format!("ev{:08x}", rand::random::<u32>()),
    )
    .await?;
    p.send(Cmd::C2sPracticeStart, &C2sPracticeStart { bot_level: 1 })
        .await?;
    let room = p
        .until(Cmd::S2cRoomState)
        .await?
        .decode_body::<S2cRoomState>()?;
    p.until(Cmd::S2cDeal).await?;
    let id: String = sqlx::query_scalar("SELECT match_id FROM active_rooms WHERE room_id=$1")
        .bind(&room.room_id)
        .fetch_one(&pool)
        .await?;
    let vote = agree(&mut p, "").await?;
    ensure!(vote.status() == DissolveStatus::Passed && vote.eligible == [p.uid]);
    let exit = p
        .until(Cmd::S2cRoomExit)
        .await?
        .decode_body::<S2cRoomExit>()?;
    ensure!(!exit.kicked && exit.room_id == room.room_id);
    p.send(Cmd::C2sRoomCreate, &C2sRoomCreate::default())
        .await?;
    p.until(Cmd::S2cRoomState).await?;
    let saved: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM active_rooms WHERE match_id=$1)
              + (SELECT count(*) FROM matches WHERE match_id=$1)
              + (SELECT count(*) FROM competition_dissolutions WHERE competition_id=$1)
              + (SELECT count(*) FROM settlement_jobs WHERE match_id=$1)",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await?;
    ensure!(saved == 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
async fn unanimous_vote_survives_intermission_and_restart_keeps_one_unrated_hand() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let url = std::env::var("GBMJ_TEST_DATABASE_URL")?;
    let base = TcpListener::bind("127.0.0.1:0")
        .await?
        .local_addr()?
        .to_string();
    let server = launch(&base, &url).await?;
    let http = reqwest::Client::new();
    let mut players = Vec::new();
    for n in 0..4 {
        let mut p =
            Client::register(&http, &base, format!("vt{:08x}", rand::random::<u32>())).await?;
        p.send(Cmd::C2sMatchJoin, &C2sMatchJoin { sixteen: true })
            .await?;
        if n < 3 {
            p.until(Cmd::S2cMatchState).await?;
        }
        players.push(p);
    }
    let deal = players[0]
        .until(Cmd::S2cDeal)
        .await?
        .decode_body::<S2cDeal>()?;
    let id = deal.competition.context("competition")?.id;
    let vote = agree(&mut players[0], "").await?;
    ensure!(vote.eligible.len() == 4 && vote.status() == DissolveStatus::Pending);
    players[0].act(ActionType::ActHu, deal.turn_id, 0).await?;
    let end = players[0]
        .until(Cmd::S2cSettle)
        .await?
        .decode_body::<S2cSettle>()?;
    ensure!(agree(&mut players[1], &vote.vote_id).await?.agreed.len() == 2);
    let tokens = players.iter().map(|p| p.token.clone()).collect::<Vec<_>>();
    drop(server);
    drop(players);
    let _new = launch(&base, &url).await?;
    let mut players = Vec::new();
    for t in tokens {
        let mut p = Client::connect(&base, t).await?;
        let room = p
            .until(Cmd::S2cRoomState)
            .await?
            .decode_body::<S2cRoomState>()?;
        let restored = room.dissolve.context("restored vote")?;
        if players.len() == 3 {
            ensure!(room.recovery_ms == 0 && (1..=10_000).contains(&room.next_hand_ms));
        }
        ensure!(
            restored.vote_id == vote.vote_id
                && restored.agreed.len() == 2
                && restored.remaining_ms <= vote.remaining_ms
        );
        players.push(p);
    }
    ensure!(agree(&mut players[2], &vote.vote_id).await?.agreed.len() == 3);
    ensure!(agree(&mut players[3], &vote.vote_id).await?.status() == DissolveStatus::Passed);
    for p in &mut players {
        p.until(Cmd::S2cRoomExit).await?;
        let list = http
            .get(format!("http://{base}/v1/series"))
            .bearer_auth(&p.token)
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        ensure!(list[0]["series_id"] == id && list[0]["dissolved"] == true);
        let history = http
            .get(format!("http://{base}/v1/series/{id}"))
            .bearer_auth(&p.token)
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        ensure!(
            history["dissolved"] == true
                && history["finished"] == false
                && history["completed_hands"] == 1
        );
        ensure!(
            history["hands"][0]["match_id"] == end.match_id
                && history["table_points_x12"].is_null()
        );
    }
    let other = Client::register(&http, &base, format!("ext{:08x}", rand::random::<u32>())).await?;
    ensure!(
        http.get(format!("http://{base}/v1/series/{id}"))
            .bearer_auth(other.token)
            .send()
            .await?
            .status()
            == 404
    );
    let pool = sqlx::PgPool::connect(&url).await?;
    let points: i64 = sqlx::query_scalar(
        "SELECT count(standard_twelfths) FROM competition_scores WHERE match_id=$1",
    )
    .bind(&end.match_id)
    .fetch_one(&pool)
    .await?;
    ensure!(points == 0);
    Ok(())
}
