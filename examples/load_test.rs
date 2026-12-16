//! 对运行中的测试服务器进行多房间全局压测，创建独立测试账号。
#[path = "support/client.rs"]
mod client;
#[path = "support/workload.rs"]
mod workload;
use anyhow::{Context, Result, ensure};
use client::SyncMode;

fn sync_mode(args: &[String]) -> Result<SyncMode> {
    ensure!(args.len() <= 1, "only one sync mode is allowed");
    Ok(match args.first().map(String::as_str) {
        None => SyncMode::Events,
        Some("--sync") => SyncMode::Snapshot,
        Some("--waits") => SyncMode::Waits,
        _ => anyhow::bail!("expected --sync or --waits"),
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let base = args
        .get(1)
        .context("usage: load_test HOST:PORT ROOMS [--sync|--waits]")?;
    let rooms: usize = args.get(2).context("missing room count")?.parse()?;
    workload::play_rooms(base, rooms, sync_mode(&args[3..])?).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_protocol_and_explicit_snapshot_modes() {
        assert_eq!(sync_mode(&[]).unwrap(), SyncMode::Events);
        assert_eq!(sync_mode(&["--sync".into()]).unwrap(), SyncMode::Snapshot);
        assert_eq!(sync_mode(&["--waits".into()]).unwrap(), SyncMode::Waits);
        assert!(sync_mode(&["--other".into()]).is_err());
        assert!(sync_mode(&["--waits".into(), "--sync".into()]).is_err());
    }
}
