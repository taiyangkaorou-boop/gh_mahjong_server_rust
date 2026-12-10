#[path = "../examples/support/client.rs"]
mod client;
#[path = "../examples/support/workload.rs"]
mod workload;
use anyhow::{Context, Result, ensure};
use client::Client;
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

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires GBMJ_TEST_DATABASE_URL, creates four disposable accounts per room"]
async fn concurrent_rooms_play_to_settlement() -> Result<()> {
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
    let result = workload::play_rooms(&base, rooms).await;
    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(30), server).await???;
    let ids = result?;
    let db = sqlx::PgPool::connect(&url).await?;
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM match_seats WHERE match_id = ANY($1) AND jsonb_array_length(replay) > 0")
        .bind(&ids).fetch_one(&db).await?;
    ensure!(persisted as usize == rooms * 4, "missing per-seat replays");
    Ok(())
}

#[tokio::test]
#[ignore = "requires GBMJ_TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
async fn legacy_room_reconnect_bots_settlement_and_private_replay() -> Result<()> {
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
    back.send(Cmd::C2sGameSync, &C2sGameSync {}).await?;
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
    let result = back.play(deal).await?;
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
