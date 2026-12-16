//! 对运行中的测试服务器进行多房间全局压测，创建独立测试账号。
use super::client::{Client, SyncMode};
use anyhow::{Result, ensure};
use futures_util::{StreamExt, TryStreamExt, stream};
use gh_mahjong_server_rust::proto::*;
use std::{collections::HashSet, time::Instant};

pub async fn play_rooms(base: &str, rooms: usize, mode: SyncMode) -> Result<Vec<String>> {
    ensure!((1..=2500).contains(&rooms), "expected 1..2500 rooms");
    let count = rooms * 4;
    let http = reqwest::Client::new();
    let prefix = rand::random::<u32>();
    let clients: Vec<_> = stream::iter(0..count)
        .map(|i| Client::register(&http, base, format!("lt{prefix:08x}{i:04x}")))
        .buffer_unordered(32)
        .try_collect()
        .await?;
    let start = Instant::now();
    let results: Vec<_> = stream::iter(clients)
        .map(|mut c| async move {
            c.send(Cmd::C2sMatchJoin, &C2sMatchJoin::default()).await?;
            let deal = c.until(Cmd::S2cDeal).await?.decode_body()?;
            let (settle, samples) = c.play(deal, mode).await?;
            ensure!(
                settle.hu_kind == 0 && settle.scores == [0; 4],
                "expected draw"
            );
            Ok::<_, anyhow::Error>((settle.match_id, start.elapsed().as_millis(), samples))
        })
        .buffer_unordered(count)
        .try_collect()
        .await?;
    let ids: HashSet<_> = results.iter().map(|r| r.0.clone()).collect();
    ensure!(ids.len() == rooms, "unexpected number of settled games");
    let mut ms: Vec<_> = results.iter().map(|r| r.1).collect();
    ms.sort_unstable();
    println!(
        "clients={count} rooms={} completed={} play_ms={} client_p50_ms={} client_p95_ms={}",
        rooms,
        ids.len(),
        ms[count - 1],
        ms[(count - 1) / 2],
        ms[(count - 1) * 95 / 100]
    );
    if mode != SyncMode::Events {
        let mut samples: Vec<_> = results.into_iter().flat_map(|r| r.2).collect();
        ensure!(!samples.is_empty(), "expected snapshot samples");
        samples.sort_unstable();
        let n = samples.len();
        println!(
            "mode={mode:?} snapshots={n} sync_p50_us={} sync_p95_us={} sync_p99_us={} sync_max_us={}",
            samples[(n - 1) / 2],
            samples[(n - 1) * 95 / 100],
            samples[(n - 1) * 99 / 100],
            samples[n - 1]
        );
    }
    Ok(ids.into_iter().collect())
}
