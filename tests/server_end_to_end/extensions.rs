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
