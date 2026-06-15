use anyhow::{anyhow, Context, Result};
use arc_swap::ArcSwap;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use hyper_util::server::graceful::GracefulShutdown;
use localhost::loader::{load_from_path, resolve_config_path, spawn_watcher, ConfigHandle};
use localhost::proxy;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[derive(clap::Parser, Debug)]
#[command(name = "localhost", version)]
struct Cli {
    /// Path to the TOML config file
    #[arg(short, long)]
    config: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = <Cli as clap::Parser>::parse();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("localhost=info,warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let path = resolve_config_path(cli.config.as_deref())?;
    tracing::info!(path = %path.display(), "loading config");

    let loaded = load_from_path(&path).context("initial config load failed")?;
    let listen = loaded.config.server.listen.clone();
    let handle: ConfigHandle = Arc::new(ArcSwap::from(Arc::new(loaded)));

    // Keep the watcher alive for the program lifetime.
    let _watcher = spawn_watcher(path, handle.clone()).context("starting file watcher")?;

    let addr: SocketAddr = listen.parse().map_err(|e| anyhow!("bad listen address '{listen}': {e}"))?;
    let listener = TcpListener::bind(addr).await.context("bind listener")?;
    tracing::info!(%addr, "listening");

    let graceful = GracefulShutdown::new();
    let mut shutdown = Box::pin(shutdown_signal());

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                tracing::info!("shutdown signal received; draining");
                break;
            }
            accept = listener.accept() => {
                let (stream, peer) = match accept {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!(error = %e, "accept failed");
                        continue;
                    }
                };
                let io = TokioIo::new(stream);
                let handle = handle.clone();
                let client_ip = peer.ip();
                let conn = http1::Builder::new().serve_connection(
                    io,
                    service_fn(move |req| {
                        let handle = handle.clone();
                        async move { proxy::handle(req, handle, client_ip).await }
                    }),
                );
                let fut = graceful.watch(conn);
                tokio::spawn(async move {
                    if let Err(e) = fut.await {
                        tracing::debug!(error = %e, "connection error");
                    }
                });
            }
        }
    }

    // Drain in-flight up to 30s.
    tokio::select! {
        _ = graceful.shutdown() => {
            tracing::info!("clean shutdown complete");
        }
        _ = tokio::time::sleep(Duration::from_secs(30)) => {
            tracing::warn!("shutdown timed out after 30s; forcing exit");
        }
    }
    Ok(())
}

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut sigterm = signal(SignalKind::terminate()).expect("install SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = sigterm.recv() => {}
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
