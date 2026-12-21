//! 新增命令通过真实连接验证，沿用正式版账号和 GM 鉴权。
use super::*;
use futures_util::StreamExt;
use tokio_tungstenite::tungstenite::Message as Ws;

const ADMIN: &str = "local_extensions_test";
#[path = "dashboard.rs"]
mod dashboard;
#[path = "socket_close.rs"]
mod socket_close;
#[path = "spectators.rs"]
mod spectators;
struct Running {
    base: String,
    http: reqwest::Client,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Result<()>>,
}
impl Running {
    async fn open() -> Result<Self> {
        Self::configured(ADMIN).await
    }
    async fn configured(token: &str) -> Result<Self> {
        let url = std::env::var("GBMJ_TEST_DATABASE_URL")?;
        let listen = TcpListener::bind("127.0.0.1:0").await?;
        let base = listen.local_addr()?.to_string();
        let store = Store::open(&url).await?;
        let (stop, done) = oneshot::channel();
        let cfg = Config {
            database_url: url,
            gm_token: token.into(),
            ..Default::default()
        };
        let task = tokio::spawn(serve(listen, store, cfg, async {
            let _ = done.await;
        }));
        Ok(Self {
            base,
            http: reqwest::Client::new(),
            stop,
            task,
        })
    }
    async fn player(&self) -> Result<Client> {
        Client::register(
            &self.http,
            &self.base,
            format!("ex{:08x}", rand::random::<u32>()),
        )
        .await
    }
    async fn shutdown(self) -> Result<()> {
        let _ = self.stop.send(());
        tokio::time::timeout(Duration::from_secs(12), self.task).await???;
        Ok(())
    }
}
async fn rejected(p: &mut Client, code: Code) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(4), async {
        while let Some(frame) = p.socket.next().await {
            if let Ws::Binary(data) = frame? {
                let e = Envelope::decode(data)?;
                if e.cmd == Cmd::S2cError as i32 {
                    ensure!(e.code == code as i32, "unexpected error {}", e.code);
                    return Ok(());
                }
            }
        }
        anyhow::bail!("socket closed before error")
    })
    .await?
}

#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
async fn bot_difficulty_is_owner_only_and_locked_from_deal_to_settlement() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let s = Running::open().await?;
    let mut owner = s.player().await?;
    let mut guest = s.player().await?;
    owner
        .send(
            Cmd::C2sRoomCreate,
            &C2sRoomCreate {
                bot_level: 3,
                ..Default::default()
            },
        )
        .await?;
    let room = owner
        .until(Cmd::S2cRoomState)
        .await?
        .decode_body::<S2cRoomState>()?;
    ensure!(room.bot_level == 3);
    guest
        .send(
            Cmd::C2sRoomJoin,
            &C2sRoomJoin {
                room_id: room.room_id.clone(),
                accept_sixteen: false,
                ..Default::default()
            },
        )
        .await?;
    guest.until(Cmd::S2cRoomState).await?;
    guest
        .send(Cmd::C2sBotDifficulty, &C2sBotDifficulty { level: 1 })
        .await?;
    rejected(&mut guest, Code::PermDenied).await?;
    owner
        .send(Cmd::C2sBotDifficulty, &C2sBotDifficulty { level: 4 })
        .await?;
    rejected(&mut owner, Code::BadAction).await?;
    owner.send(Cmd::C2sRoomSit, &C2sRoomSit { seat: 0 }).await?;
    owner.until(Cmd::S2cRoomState).await?;
    let filled = s
        .http
        .post(format!("http://{}/gm/api/addbot", s.base))
        .header("X-GM-Token", ADMIN)
        .json(&json!({"room_id":room.room_id}))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    ensure!(filled["bot_level"] == 3 && filled["added"] == 3);
    owner.until(Cmd::S2cRoomState).await?;
    for (level, expected) in [(0, 2), (1, 1), (3, 3)] {
        owner
            .send(Cmd::C2sBotDifficulty, &C2sBotDifficulty { level })
            .await?;
        let updated = owner
            .until(Cmd::S2cRoomState)
            .await?
            .decode_body::<S2cRoomState>()?;
        ensure!(updated.bot_level == expected);
    }
    owner
        .send(Cmd::C2sRoomReady, &C2sRoomReady { ready: true })
        .await?;
    owner.send(Cmd::C2sRoomStart, &C2sRoomStart {}).await?;
    let d = owner.until(Cmd::S2cDeal).await?.decode_body::<S2cDeal>()?;
    owner
        .send(Cmd::C2sBotDifficulty, &C2sBotDifficulty { level: 2 })
        .await?;
    rejected(&mut owner, Code::BadState).await?;
    owner.act(ActionType::ActHu, d.turn_id, 0).await?;
    owner.until(Cmd::S2cSettle).await?;
    s.shutdown().await
}

#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
async fn friend_room_settings_support_clock_presets_custom_validation_and_east_format() -> Result<()>
{
    let _exclusive = SERVER.lock().await;
    let s = Running::open().await?;

    // Check clock presets and custom 5+0 creation plus invalid 4+0 rejection.
    for (preset, expected_turn, expected_extra) in [
        (ClockPreset::Standard, 20, 60),
        (ClockPreset::NoReserve, 20, 0),
        (ClockPreset::Fast, 5, 60),
        (ClockPreset::Long, 200, 200),
    ] {
        let mut p = s.player().await?;
        p.send(
            Cmd::C2sRoomCreate,
            &C2sRoomCreate {
                settings: Some(RoomSettings {
                    clock_preset: preset.into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await?;
        let state = p
            .until(Cmd::S2cRoomState)
            .await?
            .decode_body::<S2cRoomState>()?;
        ensure!(state.turn_sec == expected_turn && state.extra_sec == expected_extra);
        let settings = state.settings.context("settings")?;
        ensure!(
            settings.clock_preset == preset as i32
                && settings.turn_sec == expected_turn
                && settings.extra_sec == expected_extra
        );
    }

    let mut invalid = s.player().await?;
    invalid
        .send(
            Cmd::C2sRoomCreate,
            &C2sRoomCreate {
                settings: Some(RoomSettings {
                    clock_preset: ClockPreset::Custom.into(),
                    turn_sec: 4,
                    extra_sec: 0,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await?;
    rejected(&mut invalid, Code::BadAction).await?;

    invalid
        .send(
            Cmd::C2sRoomCreate,
            &C2sRoomCreate {
                settings: Some(RoomSettings {
                    clock_preset: ClockPreset::Custom.into(),
                    turn_sec: 5,
                    extra_sec: 0,
                    game_mode: RoomGameMode::Single.into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await?;
    let custom_state = invalid
        .until(Cmd::S2cRoomState)
        .await?
        .decode_body::<S2cRoomState>()?;
    ensure!(custom_state.turn_sec == 5 && custom_state.extra_sec == 0);

    // Create an East (4-hand) friend room with 20+0 clock.
    let mut players = Vec::new();
    for _ in 0..4 {
        players.push(s.player().await?);
    }
    players[0]
        .send(
            Cmd::C2sRoomCreate,
            &C2sRoomCreate {
                settings: Some(RoomSettings {
                    clock_preset: ClockPreset::NoReserve.into(),
                    game_mode: RoomGameMode::East.into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await?;
    let room = players[0]
        .until(Cmd::S2cRoomState)
        .await?
        .decode_body::<S2cRoomState>()?;
    let settings = room.settings.context("east room settings")?;
    ensure!(
        !room.sixteen
            && settings.game_mode == RoomGameMode::East as i32
            && settings.total_hands == 4
            && settings.turn_sec == 20
            && settings.extra_sec == 0
    );

    // Legacy join without accept_sixteen and bot fill must both be rejected.
    players[1]
        .send(
            Cmd::C2sRoomJoin,
            &C2sRoomJoin {
                room_id: room.room_id.clone(),
                accept_sixteen: false,
                ..Default::default()
            },
        )
        .await?;
    rejected(&mut players[1], Code::BadState).await?;
    players[0]
        .send(
            Cmd::C2sRoomAddBot,
            &C2sRoomAddBot {
                seat: 1,
                fill_all: false,
                bot_level: 2,
            },
        )
        .await?;
    rejected(&mut players[0], Code::BadState).await?;

    for (seat, p) in players.iter_mut().enumerate() {
        if seat > 0 {
            p.send(
                Cmd::C2sRoomJoin,
                &C2sRoomJoin {
                    room_id: room.room_id.clone(),
                    accept_sixteen: true,
                    ..Default::default()
                },
            )
            .await?;
            p.until(Cmd::S2cRoomState).await?;
        }
        p.send(Cmd::C2sRoomSit, &C2sRoomSit { seat: seat as u32 })
            .await?;
        p.until(Cmd::S2cRoomState).await?;
        p.send(Cmd::C2sRoomReady, &C2sRoomReady { ready: true })
            .await?;
        p.until(Cmd::S2cRoomState).await?;
    }
    players[0].send(Cmd::C2sRoomStart, &C2sRoomStart {}).await?;
    let mut turn = 0;
    for p in &mut players {
        let deal = p.until(Cmd::S2cDeal).await?.decode_body::<S2cDeal>()?;
        let comp = deal.competition.context("east competition deal")?;
        ensure!(
            !comp.ranked
                && comp.hand == 1
                && comp.total_hands == 4
                && deal.turn_ms == 20_000
                && deal.extra_left_ms == [0; 4]
        );
        if deal.seat == 0 {
            turn = deal.turn_id;
        }
    }
    let overview = s
        .http
        .get(format!("http://{}/gm/api/overview", s.base))
        .header("X-GM-Token", ADMIN)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    let entry = overview["rooms"]
        .as_array()
        .context("rooms")?
        .iter()
        .find(|r| r["room_id"] == room.room_id)
        .context("east room in overview")?;
    ensure!(entry["total_hands"] == 4 && entry["turn_sec"] == 20 && entry["extra_sec"] == 0);

    players[0].act(ActionType::ActHu, turn, 0).await?;
    let settle = players[0]
        .until(Cmd::S2cSettle)
        .await?
        .decode_body::<S2cSettle>()?;
    let comp = settle.competition.context("east competition settle")?;
    ensure!(!comp.ranked && comp.hand == 1 && comp.total_hands == 4 && !comp.complete);

    let detail = s
        .http
        .get(format!("http://{}/v1/series/{}", s.base, comp.id))
        .bearer_auth(&players[0].token)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    ensure!(
        detail["total_hands"] == 4 && detail["ranked"] == false && detail["completed_hands"] == 1
    );
    let rating = s
        .http
        .get(format!("http://{}/v1/rating", s.base))
        .bearer_auth(&players[0].token)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    ensure!(rating["rated_series"] == 0);
    s.shutdown().await
}

#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
async fn friend_room_extended_options_enforce_privacy_policies_and_rules() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let s = Running::open().await?;
    let mut owner = s.player().await?;
    let mut friend = s.player().await?;
    let mut stranger = s.player().await?;
    owner
        .send(Cmd::C2sFriendAsk, &C2sFriendAsk { peer: friend.uid })
        .await?;
    friend.until(Cmd::S2cFriendSync).await?;
    friend
        .send(
            Cmd::C2sFriendResp,
            &C2sFriendResp {
                peer: owner.uid,
                accept: true,
            },
        )
        .await?;
    friend.until(Cmd::S2cFriendSync).await?;
    owner
        .send(
            Cmd::C2sRoomCreate,
            &C2sRoomCreate {
                settings: Some(RoomSettings {
                    game_mode: RoomGameMode::Single.into(),
                    min_fan: Some(1),
                    hints_policy: HintsPolicy::Disabled.into(),
                    watch_policy: WatchPolicy::Disabled.into(),
                    chat_policy: ChatPolicy::Disabled.into(),
                    flower_policy: FlowerPolicy::NoFlowers.into(),
                    false_hu_policy: FalseHuPolicy::Forbid.into(),
                    allow_bots: Some(false),
                    friends_only: true,
                    ..Default::default()
                }),
                password: "secret".into(),
                ..Default::default()
            },
        )
        .await?;
    let state = owner
        .until(Cmd::S2cRoomState)
        .await?
        .decode_body::<S2cRoomState>()?;
    let settings = state.settings.context("settings")?;
    ensure!(
        settings.has_password
            && settings.friends_only
            && settings.min_fan == Some(1)
            && settings.hints_policy == HintsPolicy::Disabled as i32
            && settings.watch_policy == WatchPolicy::Disabled as i32
            && settings.chat_policy == ChatPolicy::Disabled as i32
            && settings.flower_policy == FlowerPolicy::NoFlowers as i32
            && settings.false_hu_policy == FalseHuPolicy::Forbid as i32
            && settings.allow_bots == Some(false)
    );
    owner
        .send(
            Cmd::C2sChat,
            &C2sChat {
                text: b"hi".to_vec(),
                room_only: true,
            },
        )
        .await?;
    rejected(&mut owner, Code::PermDenied).await?;
    stranger
        .send(
            Cmd::C2sRoomJoin,
            &C2sRoomJoin {
                room_id: state.room_id.clone(),
                accept_sixteen: false,
                password: "secret".into(),
            },
        )
        .await?;
    rejected(&mut stranger, Code::PermDenied).await?;
    friend
        .send(
            Cmd::C2sRoomJoin,
            &C2sRoomJoin {
                room_id: state.room_id.clone(),
                accept_sixteen: false,
                password: "wrong".into(),
            },
        )
        .await?;
    rejected(&mut friend, Code::PermDenied).await?;
    friend
        .send(
            Cmd::C2sRoomJoin,
            &C2sRoomJoin {
                room_id: state.room_id.clone(),
                accept_sixteen: false,
                password: "secret".into(),
            },
        )
        .await?;
    friend.until(Cmd::S2cRoomState).await?;
    stranger
        .send(
            Cmd::C2sWatch,
            &C2sWatch {
                mode: WatchMode::Delayed.into(),
                room_id: state.room_id.clone(),
                password: "secret".into(),
            },
        )
        .await?;
    rejected(&mut stranger, Code::PermDenied).await?;
    s.shutdown().await
}
