//! 对运行中的测试服务器进行多房间全局压测，创建独立测试账号。
#[path = "support/client.rs"]
mod client;
#[path = "support/workload.rs"]
mod workload;
use anyhow::{Context, Result};

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let base = args.get(1).context("usage: load_test HOST:PORT ROOMS")?;
    let rooms: usize = args.get(2).context("missing room count")?.parse()?;
    workload::play_rooms(base, rooms).await?;
    Ok(())
}
