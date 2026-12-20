use anyhow::Context;
use gh_mahjong_server_rust::{config::Config, network::server::serve, storage::Store, telemetry};
use std::{path::PathBuf, process::ExitCode};

#[tokio::main]
async fn main() -> ExitCode {
    let _logs = match telemetry::init() {
        Ok(guard) => guard,
        Err(error) => {
            eprintln!("FATAL log initialization failed: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    match run().await {
        Ok(()) => {
            tracing::info!("server stopped");
            ExitCode::SUCCESS
        }
        Err(error) => {
            telemetry::fatal(&error);
            ExitCode::FAILURE
        }
    }
}

async fn run() -> anyhow::Result<()> {
    let path = std::env::args_os().nth(1).map(PathBuf::from);
    let cfg = Config::load(path.as_deref()).context("load server configuration")?;
    let store = Store::open_with_pool(&cfg.database_url, cfg.db_max_connections)
        .await
        .map_err(|error| match error {
            sqlx::Error::Configuration(_) => {
                anyhow::anyhow!("invalid database connection configuration")
            }
            other => anyhow::Error::from(other),
        })
        .context("initialize PostgreSQL")?;
    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .with_context(|| format!("bind server to {}", cfg.listen))?;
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
