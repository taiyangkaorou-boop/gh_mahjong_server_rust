//! 原版客户端既要收到鉴权结果，也要收到 WebSocket 的关闭响应。
use super::*;
use futures_util::SinkExt;
use tokio_tungstenite::{
    connect_async,
    tungstenite::protocol::{CloseFrame, frame::coding::CloseCode},
};

#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
async fn normal_close_is_acknowledged_before_and_after_authentication() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let s = Running::open().await?;
    let mut p = s.player().await?;
    let (mut anonymous, _) = connect_async(format!("ws://{}/ws", s.base)).await?;
    let close = CloseFrame {
        code: CloseCode::Normal,
        reason: "退出大厅".into(),
    };
    for ws in [&mut p.socket, &mut anonymous] {
        ws.close(Some(close.clone())).await?;
        let reply = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await?
            .context("server did not reply")??;
        ensure!(
            reply == Ws::Close(Some(close.clone())),
            "missing close acknowledgement"
        );
    }
    s.shutdown().await
}

#[tokio::test]
#[ignore = "requires a disposable GBMJ_TEST_DATABASE_URL"]
async fn auth_failure_and_replacement_report_status_before_closing() -> Result<()> {
    let _exclusive = SERVER.lock().await;
    let s = Running::open().await?;
    let mut first = s.player().await?;
    let mut current = Client::connect(&s.base, first.token.clone()).await?;
    let (mut invalid, _) = connect_async(format!("ws://{}/ws", s.base)).await?;
    invalid
        .send(Ws::Binary(
            Envelope::with_body(
                11,
                Cmd::C2sAuth,
                Code::Ok,
                &C2sAuth {
                    token: "invalid".into(),
                },
            )
            .encode_to_vec()
            .into(),
        ))
        .await?;
    for (ws, expected_seq) in [(&mut first.socket, 0), (&mut invalid, 11)] {
        let envelope = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await?
            .context("missing auth response")??;
        let Ws::Binary(bytes) = envelope else {
            anyhow::bail!("expected status before close")
        };
        let response = Envelope::decode(bytes)?;
        ensure!(
            response.seq == expected_seq
                && response.cmd == Cmd::S2cAuth as i32
                && response.code == Code::AuthFail as i32
        );
        let reply = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await?
            .context("missing close frame")??;
        ensure!(matches!(reply, Ws::Close(_)));
    }
    current.send(Cmd::C2sFriendList, &C2sFriendList {}).await?;
    current.until(Cmd::S2cFriendSync).await?;
    s.shutdown().await
}
