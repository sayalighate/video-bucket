use anyhow::Result;
use video_bucket::{status::StatusConfig, status_server};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cfg = StatusConfig::from_env()?;
    let bind = cfg.bind.clone();
    let state = status_server::build_state(cfg);
    status_server::spawn_sampler(state.clone());
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    tracing::info!("server status listening on http://{bind}");
    axum::serve(listener, status_server::router(state))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
