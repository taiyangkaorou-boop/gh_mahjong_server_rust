use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use gh_mahjong_server_rust::proto::*;
use prost::Message;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message as Ws,
};

pub struct Client {
    pub uid: i64,
    pub token: String,
    pub socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
}
impl Client {
    pub async fn register(http: &reqwest::Client, base: &str, name: String) -> Result<Self> {
        let credentials = json!({"user":name,"pass":format!("p{:x}",rand::random::<u64>())});
        http.post(format!("http://{base}/v1/register"))
            .json(&credentials)
            .send()
            .await?
            .error_for_status()?;
        let login: Value = http
            .post(format!("http://{base}/v1/login"))
            .json(&credentials)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Self::connect(
            base,
            login["token"].as_str().context("login token")?.to_owned(),
        )
        .await
    }
    pub async fn connect(base: &str, token: String) -> Result<Self> {
        let (socket, _) = connect_async(format!("ws://{base}/ws")).await?;
        let mut c = Self {
            uid: 0,
            socket,
            token,
        };
        c.send(
            Cmd::C2sAuth,
            &C2sAuth {
                token: c.token.clone(),
            },
        )
        .await?;
        let auth = c.until(Cmd::S2cAuth).await?;
        ensure!(auth.code == 0, "auth code {}", auth.code);
        c.uid = auth.decode_body::<S2cAuth>()?.uid;
        Ok(c)
    }
    pub async fn send(&mut self, cmd: Cmd, body: &impl Message) -> Result<()> {
        self.socket
            .send(Ws::Binary(
                Envelope::with_body(1, cmd, Code::Ok, body)
                    .encode_to_vec()
                    .into(),
            ))
            .await?;
        Ok(())
    }
    pub async fn next(&mut self) -> Result<Envelope> {
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(30), self.socket.next())
                .await?
                .context("socket closed")??;
            match msg {
                Ws::Binary(b) => {
                    let env = Envelope::decode(b)?;
                    ensure!(env.cmd != Cmd::S2cError as i32, "server error {}", env.code);
                    return Ok(env);
                }
                Ws::Ping(data) => self.socket.send(Ws::Pong(data)).await?,
                Ws::Close(_) => anyhow::bail!("server closed connection"),
                _ => {}
            }
        }
    }
    pub async fn until(&mut self, cmd: Cmd) -> Result<Envelope> {
        loop {
            let e = self.next().await?;
            if e.cmd == cmd as i32 {
                return Ok(e);
            }
        }
    }
    /// 仅依靠旧客户端可见事件完成整局，用于同时验证摸牌隐私和响应时序。
    pub async fn play(&mut self, deal: S2cDeal) -> Result<S2cSettle> {
        let seat = deal.seat;
        if seat == deal.banker {
            self.act(
                ActionType::ActDiscard,
                deal.turn_id,
                u32::from(*deal.hand.last().context("empty hand")?),
            )
            .await?;
        }
        loop {
            let env = self.next().await?;
            if env.cmd == Cmd::S2cSettle as i32 {
                return Ok(env.decode_body()?);
            }
            if env.cmd != Cmd::S2cGameEvent as i32 {
                continue;
            }
            let e = env.decode_body::<S2cGameEvent>()?;
            match ActionType::try_from(e.r#type)? {
                ActionType::ActDraw if e.seat == seat => {
                    ensure!(e.tile != 0, "own draw hidden");
                    self.act(ActionType::ActDiscard, e.turn_id, e.tile).await?;
                }
                ActionType::ActDraw => ensure!(e.tile == 0, "opponent draw exposed"),
                ActionType::ActDiscard | ActionType::ActGangJia if e.seat != seat => {
                    self.act(ActionType::ActPass, e.turn_id, 0).await?
                }
                _ => {}
            }
        }
    }
    pub async fn act(&mut self, kind: ActionType, turn_id: u32, tile: u32) -> Result<()> {
        self.send(
            Cmd::C2sAction,
            &C2sAction {
                turn_id,
                r#type: kind.into(),
                tile,
                chi_mid: 0,
            },
        )
        .await
    }
}
