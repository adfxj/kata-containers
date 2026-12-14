//! Prometheus metrics HTTP server for the ublk daemon.
//!
//! Spawns a background HTTP server that exposes Prometheus metrics on the
//! configured listen address (default `0.0.0.0:9103`). Disabled when the
//! listen address is empty.

use std::convert::Infallible;
use std::net::SocketAddr;

use anyhow::{Context, Result};
use hyper::service::service_fn;
use hyper::{Body, Request, Response, StatusCode};
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::server::DaemonState;

/// Spawns the metrics server in a background task.
///
/// Returns immediately. The server runs until `shutdown_rx` receives `true`
/// or the task is cancelled.
pub async fn spawn(
    listen_addr: &str,
    state: DaemonState,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<()> {
    if listen_addr.is_empty() {
        tracing::info!("metrics server disabled (empty listen address)");
        return Ok(());
    }

    let addr: SocketAddr = listen_addr
        .parse()
        .with_context(|| format!("parse metrics listen address: {listen_addr}"))?;

    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind metrics server on {addr}"))?;

    tracing::info!(addr = %addr, "metrics server listening");

    let mut shutdown_rx = shutdown_rx;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                accept_result = listener.accept() => {
                    match accept_result {
                        Ok((stream, peer_addr)) => {
                            tracing::trace!(peer = %peer_addr, "metrics connection");
                            let state = state.clone();
                            tokio::spawn(async move {
                                let svc = service_fn(move |req| {
                                    let state = state.clone();
                                    async move { handle_metrics_request(req, state).await }
                                });
                                let _ = hyper::server::conn::Http::new()
                                    .serve_connection(stream, svc)
                                    .await;
                            });
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "metrics accept error");
                        }
                    }
                }
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        tracing::info!("metrics server shutting down");
                        break;
                    }
                }
            }
        }
    });

    Ok(())
}

async fn handle_metrics_request(
    _req: Request<Body>,
    state: DaemonState,
) -> Result<Response<Body>, Infallible> {
    let metrics_text = render_metrics(&state);
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/plain; version=0.0.4")
        .body(Body::from(metrics_text))
        .unwrap())
}

/// Render Prometheus-format metrics from the daemon's live state.
fn render_metrics(state: &DaemonState) -> String {
    let devices_total = state.devices_count();
    let pool_idle = state.pool_idle_count();
    let pool_active_exclusive = state.pool_active_exclusive_count();
    let pool_active_shared = state.pool_active_shared_count();
    let pack_recordings = state.pack_recordings_count();

    let mut output = String::new();

    output.push_str("# HELP ublk_daemon_devices_total Total raw ublk devices managed by the daemon.\n");
    output.push_str("# TYPE ublk_daemon_devices_total gauge\n");
    output.push_str(&format!("ublk_daemon_devices_total {devices_total}\n"));

    output.push_str("# HELP ublk_daemon_pool_idle_total Idle devices in the warm pool.\n");
    output.push_str("# TYPE ublk_daemon_pool_idle_total gauge\n");
    output.push_str(&format!("ublk_daemon_pool_idle_total {pool_idle}\n"));

    output.push_str("# HELP ublk_daemon_pool_active_exclusive_total Active exclusive devices checked out from the warm pool.\n");
    output.push_str("# TYPE ublk_daemon_pool_active_exclusive_total gauge\n");
    output.push_str(&format!("ublk_daemon_pool_active_exclusive_total {pool_active_exclusive}\n"));

    output.push_str("# HELP ublk_daemon_pool_active_shared_total Active shared devices (memory snapshot) refcounted in the warm pool.\n");
    output.push_str("# TYPE ublk_daemon_pool_active_shared_total gauge\n");
    output.push_str(&format!("ublk_daemon_pool_active_shared_total {pool_active_shared}\n"));

    output.push_str("# HELP ublk_daemon_pack_recordings_total Active startup pack recordings.\n");
    output.push_str("# TYPE ublk_daemon_pack_recordings_total gauge\n");
    output.push_str(&format!("ublk_daemon_pack_recordings_total {pack_recordings}\n"));

    output
}
