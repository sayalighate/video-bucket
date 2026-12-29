use anyhow::Result;
use std::io::BufRead;
use video_bucket::{app, auth, config::Config, http};

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("hash-password") {
        eprintln!("Type the admin password, then press Enter:");
        let mut pw = String::new();
        std::io::stdin().lock().read_line(&mut pw)?;
        let pw = pw.trim_end_matches(['\r', '\n']);
        anyhow::ensure!(pw.len() >= 8, "use at least 8 characters");
        println!("{}", auth::hash_password(pw)?);
        return Ok(());
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cfg = Config::from_env()?;
    let bind = cfg.bind.clone();
    let state = app::build_state(cfg)?;
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    tracing::info!("listening on http://{bind}");
    axum::serve(listener, http::router(state))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
