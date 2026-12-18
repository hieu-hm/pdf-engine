//! pdf-engine: prints Odoo reports with headless Chrome, as a service shared
//! by any number of Odoo instances. See README.md.

mod api;
mod assets;
mod cdp;
mod compact;
mod config;
mod layout;
mod metrics;
mod pdf;
mod render;

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use tracing::{info, warn};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cfg = config::load()?;
    let chrome = cfg
        .chrome_binary()
        .context("no Chrome found: set `chrome` in the configuration or PDF_ENGINE_CHROME")?;
    let sandbox = cfg.sandbox.unwrap_or_else(config::sandbox_supported);
    let options = cdp::LaunchOptions {
        binary: chrome.clone(),
        sandbox,
        args: cfg.chrome_args.clone(),
        call_timeout: Duration::from_secs(cfg.call_timeout_secs.max(5)),
    };
    let (browsers, tabs) = (cfg.browsers.max(1), cfg.tabs.max(1));
    let pool = cdp::Pool::start(options, browsers, tabs).await?;
    let cache = assets::AssetCache::open(&cfg.cache_dir, cfg.cache_max_mb.saturating_mul(1 << 20))?;
    if cfg.tokens.is_empty() {
        warn!("no token configured: every client is accepted");
    }
    let listen = cfg.listen.clone();
    let state = Arc::new(api::AppState::new(cfg, pool, cache));
    let listener = tokio::net::TcpListener::bind(&listen).await.with_context(|| format!("cannot listen on {listen}"))?;
    info!(%listen, chrome = %chrome.display(), sandbox, browsers, tabs, "pdf-engine {} ready", env!("CARGO_PKG_VERSION"));
    axum::serve(listener, api::router(state.clone()))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    info!("stopping");
    state.pool.shutdown().await;
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("cannot listen for SIGTERM");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
