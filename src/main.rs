use gh_mahjong_server_rust::{config::Config, network::server::serve, storage::Store};
use std::path::PathBuf;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let path = std::env::args_os().nth(1).map(PathBuf::from);
    let cfg = Config::load(path.as_deref())?;
    let store = Store::open(&cfg.database_url).await?;
    let listener = tokio::net::TcpListener::bind(cfg.listen).await?;
    tracing::info!(address=%listener.local_addr()?,"mahjong server listening");
    serve(listener, store, cfg, shutdown()).await
}
async fn shutdown() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {_=term.recv()=>{},_=tokio::signal::ctrl_c()=>{}};
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}
