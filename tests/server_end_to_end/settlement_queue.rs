//! 对照真实进程退出前后的结算通知与四份个人回放。
use super::*;

#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
async fn blocked_archive_is_queued_before_broadcast_and_survives_process_kill() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let url = std::env::var("GBMJ_TEST_DATABASE_URL")?;
    let base = TcpListener::bind("127.0.0.1:0")
        .await?
        .local_addr()?
        .to_string();
    let server = launch(&base, &url).await?;
    let pool = sqlx::PgPool::connect(&url).await?;
    let http = reqwest::Client::new();
    let mut p = Client::register(&http, &base, format!("q{:08x}", rand::random::<u32>())).await?;
    p.send(Cmd::C2sPracticeStart, &C2sPracticeStart { bot_level: 1 })
        .await?;
    let deal = p.until(Cmd::S2cDeal).await?.decode_body::<S2cDeal>()?;
    let mut gate = pool.begin().await?;
    sqlx::query("SELECT uid FROM accounts WHERE uid=$1 FOR UPDATE")
        .bind(p.uid)
        .execute(&mut *gate)
        .await?;
    p.act(ActionType::ActHu, deal.turn_id, 0).await?;
    let result = tokio::time::timeout(Duration::from_secs(3), p.until(Cmd::S2cSettle))
        .await
        .context("blocked history delayed the room")??
        .decode_body::<S2cSettle>()?;
    let state: (bool, bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM settlement_jobs WHERE match_id=$1 AND attempts>0),
                EXISTS(SELECT 1 FROM active_rooms WHERE match_id=$1),
                EXISTS(SELECT 1 FROM matches WHERE match_id=$1)",
    )
    .bind(&result.match_id)
    .fetch_one(&pool)
    .await?;
    ensure!(state == (true, false, false));
    // 另一个账号应能立即收到并读取自己的结算。
    let mut other =
        Client::register(&http, &base, format!("o{:08x}", rand::random::<u32>())).await?;
    other
        .send(Cmd::C2sPracticeStart, &C2sPracticeStart { bot_level: 2 })
        .await?;
    let deal = other.until(Cmd::S2cDeal).await?.decode_body::<S2cDeal>()?;
    other.act(ActionType::ActHu, deal.turn_id, 0).await?;
    let other_end = other
        .until(Cmd::S2cSettle)
        .await?
        .decode_body::<S2cSettle>()?;
    let db = Store::open(&url).await?;
    ensure!(db.replay(other.uid, &other_end.match_id).await?.is_some());
    drop(server);
    gate.rollback().await?;
    let _restarted = launch(&base, &url).await?;
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM settlement_jobs WHERE match_id=$1),
                (SELECT count(*) FROM matches WHERE match_id=$1),
                (SELECT count(*) FROM match_seats WHERE match_id=$1)",
    )
    .bind(&result.match_id)
    .fetch_one(&pool)
    .await?;
    ensure!(counts == (0, 1, 4));
    for seat in 0..4 {
        let frames = db
            .replay_for_seat(p.uid, &result.match_id, Some(seat))
            .await?
            .context("missing view")?;
        let last = frames.last().context("empty replay")?;
        ensure!(Envelope::decode(last.envelope.as_slice())?.decode_body::<S2cSettle>()? == result);
    }
    Ok(())
}
