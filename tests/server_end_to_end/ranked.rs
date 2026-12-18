//! 旧队列与按分差匹配的队列相互隔离。分差匹配支持短赛，官方榜仍统计十六盘。
use super::*;

#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL and three real ten-second breaks"]
async fn four_hand_ranked_restart_credits_once_and_keeps_official_queue_separate() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let url = std::env::var("GBMJ_TEST_DATABASE_URL")?;
    let base = TcpListener::bind("127.0.0.1:0")
        .await?
        .local_addr()?
        .to_string();
    let mut server = launch(&base, &url).await?;
    let http = reqwest::Client::new();
    let mut old =
        Client::register(&http, &base, format!("oq{:08x}", rand::random::<u32>())).await?;
    old.send(Cmd::C2sMatchJoin, &C2sMatchJoin { sixteen: true })
        .await?;
    let state = old
        .until(Cmd::S2cMatchState)
        .await?
        .decode_body::<S2cMatchState>()?;
    ensure!(state.queued && state.sixteen && !state.ranked);
    let mut players = Vec::new();
    for _ in 0..4 {
        let mut p =
            Client::register(&http, &base, format!("rq{:08x}", rand::random::<u32>())).await?;
        p.send(Cmd::C2sRankedJoin, &C2sRankedJoin { total_hands: 4 })
            .await?;
        let state = p
            .until(Cmd::S2cMatchState)
            .await?
            .decode_body::<S2cMatchState>()?;
        ensure!(state.queued && state.ranked && !state.sixteen && state.total_hands == 4);
        players.push(p);
    }
    let mut series = String::new();
    let mut opening = String::new();
    for hand in 1..=4 {
        let mut banker = None;
        for (i, p) in players.iter_mut().enumerate() {
            let deal = p.until(Cmd::S2cDeal).await?.decode_body::<S2cDeal>()?;
            let info = deal.competition.context("ranked deal")?;
            ensure!(info.ranked && info.hand == hand && info.total_hands == 4);
            ensure!(info.players[deal.seat as usize] == p.uid);
            if series.is_empty() {
                series = info.id.clone();
            }
            ensure!(info.id == series);
            if deal.seat == 0 {
                banker = Some((i, deal.turn_id));
            }
        }
        if hand == 1 {
            old.send(Cmd::C2sMatchCancel, &C2sMatchCancel {}).await?;
            ensure!(
                !old.until(Cmd::S2cMatchState)
                    .await?
                    .decode_body::<S2cMatchState>()?
                    .queued
            );
        }
        let (i, turn) = banker.context("banker")?;
        players[i].act(ActionType::ActHu, turn, 0).await?;
        for p in &mut players {
            let settlement = p.until(Cmd::S2cSettle).await?.decode_body::<S2cSettle>()?;
            if opening.is_empty() {
                opening = settlement.match_id.clone();
            }
            let info = settlement.competition.context("ranked result")?;
            ensure!(info.hand == hand && info.complete == (hand == 4) && info.total_hands == 4);
            let rating = http
                .get(format!("http://{base}/v1/rating"))
                .bearer_auth(&p.token)
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            ensure!(rating["rated_series"] == i32::from(hand == 4));
            if hand == 4 {
                let score = info.totals[info
                    .players
                    .iter()
                    .position(|&u| u == p.uid)
                    .context("player")?];
                let delta = 8 * info
                    .totals
                    .iter()
                    .map(|&x| i32::from(score > x) - i32::from(score < x))
                    .sum::<i32>();
                ensure!(
                    rating["rating"] == 1500 + delta && rating["recent"][0]["series_id"] == series
                );
                ensure!(info.standard_twelfths.iter().sum::<u32>() == 84);
            }
        }
        if hand == 1 {
            let tokens: Vec<_> = players.iter().map(|p| p.token.clone()).collect();
            drop(server);
            players.clear();
            server = launch(&base, &url).await?;
            for token in tokens {
                players.push(Client::connect(&base, token).await?);
            }
        }
    }
    let p = &players[0];
    let detail = http
        .get(format!("http://{base}/v1/series/{series}"))
        .bearer_auth(&p.token)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    ensure!(
        detail["total_hands"] == 4 && detail["completed_hands"] == 4 && detail["finished"] == true
    );
    let official = http
        .get(format!("http://{base}/v1/rankings"))
        .bearer_auth(&p.token)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    ensure!(
        official
            .as_array()
            .context("official rankings")?
            .iter()
            .all(|r| r["uid"] != p.uid)
    );
    http.post(format!("http://{base}/v1/shares"))
        .bearer_auth(&p.token)
        .json(&json!({"match_id":opening}))
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}
