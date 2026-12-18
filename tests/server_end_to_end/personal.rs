//! 账号级查询的鉴权、缓存和玩法分类。
use super::*;

#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
async fn personal_rating_starts_at_silver_and_does_not_replace_official_rankings() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let url = std::env::var("GBMJ_TEST_DATABASE_URL")?;
    let base = TcpListener::bind("127.0.0.1:0")
        .await?
        .local_addr()?
        .to_string();
    let _server = launch(&base, &url).await?;
    let http = reqwest::Client::new();
    let player = Client::register(&http, &base, format!("rs{:08x}", rand::random::<u32>())).await?;
    let endpoint = format!("http://{base}/v1/rating");
    ensure!(http.get(&endpoint).send().await?.status() == 401);
    let reply = http
        .get(&endpoint)
        .bearer_auth(&player.token)
        .send()
        .await?
        .error_for_status()?;
    ensure!(reply.headers()["cache-control"] == "private, no-store");
    let rating = reply.json::<Value>().await?;
    ensure!(rating == json!({"rating":1500,"tier":"silver","rated_series":0,"recent":[]}));
    let old = http
        .get(format!("http://{base}/v1/rankings"))
        .bearer_auth(&player.token)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    ensure!(
        old.as_array()
            .context("rankings list")?
            .iter()
            .all(|r| r["uid"] != player.uid)
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
async fn stats_are_private_and_distinguish_practice_from_unclassified_history() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let url = std::env::var("GBMJ_TEST_DATABASE_URL")?;
    let base = TcpListener::bind("127.0.0.1:0")
        .await?
        .local_addr()?
        .to_string();
    let _server = launch(&base, &url).await?;
    let http = reqwest::Client::new();
    let mut p = Client::register(&http, &base, format!("pc{:08x}", rand::random::<u32>())).await?;
    let other = Client::register(&http, &base, format!("pn{:08x}", rand::random::<u32>())).await?;
    let endpoint = format!("http://{base}/v1/stats");
    ensure!(http.get(&endpoint).send().await?.status() == 401);
    ensure!(
        http.get(&endpoint)
            .bearer_auth("invalid")
            .send()
            .await?
            .status()
            == 401
    );
    p.send(Cmd::C2sPracticeStart, &C2sPracticeStart { bot_level: 3 })
        .await?;
    let deal = p.until(Cmd::S2cDeal).await?.decode_body::<S2cDeal>()?;
    p.act(ActionType::ActHu, deal.turn_id, 0).await?;
    let end = p.until(Cmd::S2cSettle).await?.decode_body::<S2cSettle>()?;
    let reply = http
        .get(&endpoint)
        .bearer_auth(&p.token)
        .send()
        .await?
        .error_for_status()?;
    ensure!(reply.headers()["cache-control"] == "private, no-store");
    let stats = reply.json::<Value>().await?;
    ensure!(stats["overall"]["hands"] == 1 && stats["overall"]["total_score"] == end.scores[0]);
    ensure!(stats["by_mode"][0]["mode"] == 3 && stats["completed_series"] == 0);
    let foreign = http
        .get(format!("{endpoint}?uid={}", p.uid))
        .bearer_auth(&other.token)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    ensure!(foreign["overall"]["hands"] == 0 && foreign["overall"]["win_rate"] == 0.0);
    Ok(())
}
