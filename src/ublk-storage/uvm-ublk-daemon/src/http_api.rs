//! HTTP REST API for the ublk daemon.
//!
//! Exposes all 14 RPC endpoints as HTTP routes so they can be called with
//! curl or any HTTP client. Runs alongside the Unix socket RPC server and
//! shares the same device state.
//!
//! # Endpoints
//!
//! | Method | Path | Body | RPC |
//! |--------|------|------|-----|
//! | GET  | `/health` | — | health check |
//! | POST | `/api/v1/create-overlaybd` | `{image_config, global_config}` | CreateOverlaybd |
//! | POST | `/api/v1/create-runtime-device` | `{source_image_config, ...}` | CreateOverlaybdRuntimeDevice |
//! | POST | `/api/v1/acquire-overlaybd` | `{image_config, ...}` | AcquireOverlaybd |
//! | POST | `/api/v1/release-overlaybd` | `{dev_id}` | ReleaseOverlaybd |
//! | POST | `/api/v1/delete` | `{dev_id}` | Delete |
//! | POST | `/api/v1/restack-snapshot` | `{dev_id, output_layer_path}` | RestackSnapshot |
//! | POST | `/api/v1/update-size` | `{dev_id, new_sectors}` | UpdateSize |
//! | GET  | `/api/v1/features` | — | GetFeatures |
//! | POST | `/api/v1/notify-sandbox-ready` | `{device_key}` | NotifySandboxReady |
//! | POST | `/api/v1/start-pack-recording` | `{dev_id, output, ...}` | StartPackRecording |
//! | POST | `/api/v1/pack-recording-status` | `{dev_id}` | PackRecordingStatus |
//! | POST | `/api/v1/abort-pack-recording` | `{dev_id}` | AbortPackRecording |
//! | POST | `/api/v1/prefetch-startup-pack` | `{image_config, ...}` | PrefetchStartupPack |
//! | POST | `/api/v1/shutdown` | — | Shutdown |

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use hyper::service::service_fn;
use hyper::{Body, Request, Response, StatusCode};
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::protocol::{AccessMode, DaemonRequest, DaemonResponse};
use overlaybd::config::UpperMode;
use crate::server::{dispatch_request, DaemonState};

/// Spawn the HTTP API server in a background task.
///
/// Returns immediately. The server runs until `shutdown_rx` receives `true`.
pub async fn spawn(
    listen_addr: &str,
    state: DaemonState,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<()> {
    if listen_addr.is_empty() {
        tracing::info!("HTTP API server disabled (empty listen address)");
        return Ok(());
    }

    let addr: SocketAddr = listen_addr
        .parse()
        .with_context(|| format!("parse HTTP API listen address: {listen_addr}"))?;

    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind HTTP API server on {addr}"))?;

    tracing::info!(addr = %addr, "HTTP API server listening");

    let mut shutdown_rx = shutdown_rx;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                accept_result = listener.accept() => {
                    match accept_result {
                        Ok((stream, peer_addr)) => {
                            tracing::debug!(peer = %peer_addr, "HTTP API connection");
                            let state = state.clone();
                            tokio::spawn(async move {
                                let svc = service_fn(move |req| {
                                    let state = state.clone();
                                    async move { handle_http_request(req, state).await }
                                });
                                let _ = hyper::server::conn::Http::new()
                                    .serve_connection(stream, svc)
                                    .await;
                            });
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "HTTP API accept error");
                        }
                    }
                }
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        tracing::info!("HTTP API server shutting down");
                        break;
                    }
                }
            }
        }
    });

    Ok(())
}

async fn handle_http_request(
    req: Request<Body>,
    state: DaemonState,
) -> Result<Response<Body>, Infallible> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    tracing::info!(method = %method, path = %path, "HTTP API request");

    let response = match (method.as_ref(), path.as_str()) {
        ("GET", "/health") => {
            let json = serde_json::json!({"status":"ok"});
            json_response(StatusCode::OK, &json)
        }

        ("POST", "/api/v1/create-overlaybd") => {
            handle_with_body::<CreateOverlaybdBody>(req, state, |body| {
                DaemonRequest::CreateOverlaybd {
                    image_config: body.image_config,
                    global_config: body.global_config,
                }
            })
            .await
        }

        ("POST", "/api/v1/create-runtime-device") => {
            handle_with_body::<CreateRuntimeDeviceBody>(req, state, |body| {
                DaemonRequest::CreateOverlaybdRuntimeDevice {
                    source_image_config: body.source_image_config,
                    global_config: body.global_config,
                    runtime_dir: body.runtime_dir,
                    read_only: body.read_only,
                    runtime_upper_mode: body.runtime_upper_mode,
                    requested_virtual_size: body.requested_virtual_size,
                    known_source_virtual_size: body.known_source_virtual_size,
                    allow_shrink: body.allow_shrink,
                }
            })
            .await
        }

        ("POST", "/api/v1/acquire-overlaybd") => {
            handle_with_body::<AcquireOverlaybdBody>(req, state, |body| {
                DaemonRequest::AcquireOverlaybd {
                    image_config: body.image_config,
                    global_config: body.global_config,
                    virtual_size: body.virtual_size,
                    access_mode: body.access_mode,
                }
            })
            .await
        }

        ("POST", "/api/v1/release-overlaybd") => {
            handle_with_body::<DevIdBody>(req, state, |body| {
                DaemonRequest::ReleaseOverlaybd { dev_id: body.dev_id }
            })
            .await
        }

        ("POST", "/api/v1/delete") => {
            handle_with_body::<DevIdBody>(req, state, |body| {
                DaemonRequest::Delete { dev_id: body.dev_id }
            })
            .await
        }

        ("POST", "/api/v1/restack-snapshot") => {
            handle_with_body::<RestackSnapshotBody>(req, state, |body| {
                DaemonRequest::RestackSnapshot {
                    dev_id: body.dev_id,
                    output_layer_path: body.output_layer_path,
                }
            })
            .await
        }

        ("POST", "/api/v1/update-size") => {
            handle_with_body::<UpdateSizeBody>(req, state, |body| {
                DaemonRequest::UpdateSize {
                    dev_id: body.dev_id,
                    new_sectors: body.new_sectors,
                }
            })
            .await
        }

        ("GET", "/api/v1/features") => {
            let response = dispatch_request(DaemonRequest::GetFeatures, &state)
                .await
                .unwrap_or_else(|err| DaemonResponse::Error {
                    message: format!("{err:#}"),
                });
            daemon_response_to_http(response)
        }

        ("POST", "/api/v1/notify-sandbox-ready") => {
            handle_with_body::<NotifySandboxReadyBody>(req, state, |body| {
                DaemonRequest::NotifySandboxReady {
                    device_key: body.device_key,
                }
            })
            .await
        }

        ("POST", "/api/v1/start-pack-recording") => {
            handle_with_body::<StartPackRecordingBody>(req, state, |body| {
                DaemonRequest::StartPackRecording {
                    dev_id: body.dev_id,
                    output: body.output,
                    max_pages: body.max_pages,
                    min_window_ms: body.min_window_ms,
                    quiet_ms: body.quiet_ms,
                    max_window_ms: body.max_window_ms,
                }
            })
            .await
        }

        ("POST", "/api/v1/pack-recording-status") => {
            handle_with_body::<DevIdBody>(req, state, |body| {
                DaemonRequest::PackRecordingStatus { dev_id: body.dev_id }
            })
            .await
        }

        ("POST", "/api/v1/abort-pack-recording") => {
            handle_with_body::<DevIdBody>(req, state, |body| {
                DaemonRequest::AbortPackRecording { dev_id: body.dev_id }
            })
            .await
        }

        ("POST", "/api/v1/prefetch-startup-pack") => {
            handle_with_body::<PrefetchStartupPackBody>(req, state, |body| {
                DaemonRequest::PrefetchStartupPack {
                    image_config: body.image_config,
                    global_config: body.global_config,
                    url: body.url,
                    pack_size: body.pack_size,
                    index_sha256: body.index_sha256,
                    mem_virtual_size: body.mem_virtual_size,
                    timeout_secs: body.timeout_secs,
                }
            })
            .await
        }

        ("POST", "/api/v1/shutdown") => {
            let response = dispatch_request(DaemonRequest::Shutdown, &state)
                .await
                .unwrap_or_else(|err| DaemonResponse::Error {
                    message: format!("{err:#}"),
                });
            daemon_response_to_http(response)
        }

        _ => error_response(StatusCode::NOT_FOUND, &format!("unknown route: {method} {path}")),
    };

    Ok(response)
}

async fn handle_with_body<T>(
    req: Request<Body>,
    state: DaemonState,
    build_request: impl FnOnce(T) -> DaemonRequest,
) -> Response<Body>
where
    T: serde::de::DeserializeOwned,
{
    let body_bytes = match hyper::body::to_bytes(req.into_body()).await {
        Ok(bytes) => bytes,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, &format!("read body: {e}")),
    };

    let parsed: T = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &format!("parse JSON body: {e}"),
            )
        }
    };

    let request = build_request(parsed);
    let response = dispatch_request(request, &state)
        .await
        .unwrap_or_else(|err| DaemonResponse::Error {
            message: format!("{err:#}"),
        });

    if matches!(response, DaemonResponse::Error { .. } | DaemonResponse::InvalidRequest { .. } | DaemonResponse::TerminalError { .. }) {
        tracing::warn!(response = ?response, "HTTP API error response");
    }

    daemon_response_to_http(response)
}

fn daemon_response_to_http(response: DaemonResponse) -> Response<Body> {
    let json = serde_json::to_value(&response).unwrap_or_else(|_| {
        serde_json::json!({"status":"error","message":"failed to serialize response"})
    });

    let status = match &response {
        DaemonResponse::Error { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        DaemonResponse::InvalidRequest { .. } => StatusCode::BAD_REQUEST,
        DaemonResponse::TerminalError { .. } => StatusCode::CONFLICT,
        _ => StatusCode::OK,
    };

    json_response(status, &json)
}

fn json_response(status: StatusCode, body: &serde_json::Value) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn error_response(status: StatusCode, message: &str) -> Response<Body> {
    let json = serde_json::json!({"status":"error","message":message});
    json_response(status, &json)
}

// ── Request body types ──────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct CreateOverlaybdBody {
    image_config: PathBuf,
    global_config: PathBuf,
}

#[derive(Debug, Deserialize)]
struct CreateRuntimeDeviceBody {
    source_image_config: PathBuf,
    global_config: PathBuf,
    runtime_dir: PathBuf,
    #[serde(default)]
    read_only: bool,
    #[serde(default = "default_upper_mode")]
    runtime_upper_mode: UpperMode,
    #[serde(default)]
    requested_virtual_size: Option<u64>,
    #[serde(default)]
    known_source_virtual_size: Option<u64>,
    #[serde(default)]
    allow_shrink: bool,
}

fn default_upper_mode() -> UpperMode {
    UpperMode::LogStructured
}

#[derive(Debug, Deserialize)]
struct AcquireOverlaybdBody {
    image_config: PathBuf,
    global_config: PathBuf,
    #[serde(default)]
    virtual_size: Option<u64>,
    #[serde(default = "default_access_mode")]
    access_mode: AccessMode,
}

fn default_access_mode() -> AccessMode {
    AccessMode::Exclusive
}

#[derive(Debug, Deserialize)]
struct DevIdBody {
    dev_id: u32,
}

#[derive(Debug, Deserialize)]
struct RestackSnapshotBody {
    dev_id: u32,
    output_layer_path: PathBuf,
}

#[derive(Debug, Deserialize)]
struct UpdateSizeBody {
    dev_id: u32,
    new_sectors: u64,
}

#[derive(Debug, Deserialize)]
struct NotifySandboxReadyBody {
    device_key: String,
}

#[derive(Debug, Deserialize)]
struct StartPackRecordingBody {
    dev_id: u32,
    output: PathBuf,
    max_pages: u32,
    min_window_ms: u64,
    quiet_ms: u64,
    max_window_ms: u64,
}

#[derive(Debug, Deserialize)]
struct PrefetchStartupPackBody {
    image_config: PathBuf,
    global_config: PathBuf,
    url: String,
    pack_size: u64,
    index_sha256: String,
    mem_virtual_size: u64,
    timeout_secs: u64,
}
