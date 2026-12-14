//! ublk daemon binary entry point.
//!
//! Manages all ublk devices in a single process. Can be run standalone
//! (via systemd or directly) or spawned programmatically via `UblkDaemonClient`.
//! Communicates over a Unix domain socket, HTTP REST API, and Prometheus metrics.

#[cfg(target_os = "linux")]
mod linux_impl {
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::path::PathBuf;
    use std::sync::Arc;

    use anyhow::{Context, Result};
    use clap::Parser;
    use log::LevelFilter;
    use nix::unistd::Pid;

    use overlaybd::image_service::ImageService;
    use storage_util::io_ring::spawn_io_ring_worker;
    use uvm_ublk::setup_tracing;
    use uvm_ublk_daemon::{
        http_api, metrics, server::UblkDaemonServer, PoolConfig, UBLK_F_UPDATE_SIZE,
    };

#[derive(Debug, Parser)]
#[command(
    name = "uvm-ublk-daemon",
    about = "Centralized ublk device manager daemon. Manages all ublk devices in a single process."
)]
struct Cli {
    /// Path to the Unix domain socket for control communication.
    #[arg(long)]
    socket_path: PathBuf,

    /// Path to overlaybd global config JSON.
    #[arg(long)]
    global_config: PathBuf,

    /// Path to the OverlayBD global config used only by overlaybd-resize.
    /// If omitted, reuses --global-config.
    #[arg(long)]
    resize_global_config: Option<PathBuf>,

    /// Path to kata-containers TOML config. Pool settings are read from [pool.block].
    #[arg(long)]
    config: Option<PathBuf>,

    /// Log level: off, error, warn, info, debug, trace.
    #[arg(long, default_value = "info")]
    log_level: String,

    /// Optional log file path. If omitted, logs to stderr.
    #[arg(long)]
    log_file: Option<PathBuf>,

    /// HTTP listen address for Prometheus metrics. Empty string disables it.
    #[arg(long, default_value = "0.0.0.0:9103")]
    metrics_listen_addr: String,

    /// HTTP listen address for the REST API (curl-accessible RPC endpoints).
    /// Empty string disables it.
    #[arg(long, default_value = "0.0.0.0:9102")]
    http_listen_addr: String,

    /// Enable warm pool for overlaybd devices.
    #[arg(long)]
    enable_pool: bool,

    /// Override warm pool low watermark.
    #[arg(long)]
    pool_low_watermark: Option<usize>,

    /// Override warm pool high watermark.
    #[arg(long)]
    pool_high_watermark: Option<usize>,

    /// Override whether the overlaybd pool prewarms after first image use.
    #[arg(long)]
    pool_startup_prewarm: Option<bool>,

    /// P2P layer publish URL for peer-to-peer registry acceleration.
    #[arg(long)]
    p2p_publish_url: Option<String>,
}

    fn parse_log_level(s: &str) -> LevelFilter {
        match s.to_lowercase().as_str() {
            "off" => LevelFilter::Off,
            "error" => LevelFilter::Error,
            "warn" => LevelFilter::Warn,
            "info" => LevelFilter::Info,
            "debug" => LevelFilter::Debug,
            "trace" => LevelFilter::Trace,
            _ => LevelFilter::Info,
        }
    }

fn default_pool_config() -> PoolConfig {
    PoolConfig {
        low_watermark: 2,
        high_watermark: 64,
        maintenance_enabled: false,
        startup_prewarm: true,
    }
}

fn apply_pool_overrides(mut config: PoolConfig, cli: &Cli) -> PoolConfig {
    if let Some(value) = cli.pool_low_watermark {
        config.low_watermark = value;
    }
    if let Some(value) = cli.pool_high_watermark {
        config.high_watermark = value;
    }
    if let Some(value) = cli.pool_startup_prewarm {
        config.startup_prewarm = value;
    }
    config
}

fn pidfd_open(pid: Pid) -> Result<OwnedFd> {
    let ret = unsafe { libc::syscall(libc::SYS_pidfd_open, pid.as_raw() as libc::c_int, 0u32) };
    if ret < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            tracing::warn!("parent process already exited before pidfd_open");
            std::process::exit(0);
        }
        return Err(err).context("pidfd_open");
    }
    Ok(unsafe { OwnedFd::from_raw_fd(ret as i32) })
}

    pub fn run() -> Result<()> {
        let cli = Cli::parse();

    let level = parse_log_level(&cli.log_level);
    setup_tracing(cli.log_file.clone(), level)?;

    tracing::info!(
        socket = %cli.socket_path.display(),
        global_config = %cli.global_config.display(),
        "starting uvm-ublk-daemon"
    );

    // Capture parent PID on the main thread before entering async.
    let parent_pid = nix::unistd::getppid();

    // Raise fd limit for managing many ublk devices concurrently.
    if let Err(e) = nix::sys::resource::setrlimit(
        nix::sys::resource::Resource::RLIMIT_NOFILE,
        1_048_576,
        1_048_576,
    ) {
        tracing::warn!(error = ?e, "failed to raise RLIMIT_NOFILE");
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .context("build tokio runtime")?;

    rt.block_on(async {
        let (metrics_shutdown_tx, metrics_shutdown_rx) = tokio::sync::watch::channel(false);
        let (http_shutdown_tx, http_shutdown_rx) = tokio::sync::watch::channel(false);

        // Create the default ImageService from the global config.
        let default_image_service = ImageService::from_config_path(&cli.global_config)
            .await
            .with_context(|| {
                format!(
                    "create ImageService from global config: {}",
                    cli.global_config.display()
                )
            })?;

        // Create the shared control io_uring ring.
        let (ctrl_ring, _ctrl_handle) =
            spawn_io_ring_worker::<io_uring::squeue::Entry128>(0);

        let resize_global_config = cli
            .resize_global_config
            .clone()
            .unwrap_or_else(|| cli.global_config.clone());

        let mut server = UblkDaemonServer::new_with_p2p_publish_url(
            cli.socket_path.clone(),
            ctrl_ring,
            default_image_service,
            resize_global_config,
            cli.p2p_publish_url.clone(),
        );

        if cli.enable_pool {
            let features = server.detect_ublk_features().await?;
            let update_size_supported = features & UBLK_F_UPDATE_SIZE != 0;
            let pool_config = apply_pool_overrides(default_pool_config(), &cli);
            tracing::info!(
                features = format!("{features:#x}"),
                update_size_supported,
                low = pool_config.low_watermark,
                high = pool_config.high_watermark,
                "enabling warm pool"
            );
            server.enable_pool(pool_config, features);
        }

        // Snapshot daemon state for the metrics and HTTP API servers.
        let daemon_state = server.state();

        // Start metrics server (needs state for live device counts).
        metrics::spawn(&cli.metrics_listen_addr, daemon_state.clone(), metrics_shutdown_rx)
            .await
            .context("start ublk daemon metrics server")?;

        // Start HTTP API server (curl-accessible REST endpoints).
        http_api::spawn(&cli.http_listen_addr, daemon_state, http_shutdown_rx)
            .await
            .context("start HTTP API server")?;

        let server = Arc::new(server);

        // Monitor parent process death and signals for shutdown.
        let shutdown_server = {
            let s = Arc::clone(&server);
            let metrics_shutdown_tx = metrics_shutdown_tx.clone();
            let http_shutdown_tx = http_shutdown_tx.clone();
            async move {
                let mut sigterm =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .expect("install SIGTERM handler");
                let mut sigint =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                        .expect("install SIGINT handler");

                // Parent-death monitor via pidfd.
                let pidfd = match pidfd_open(parent_pid) {
                    Ok(fd) => Some(tokio::io::unix::AsyncFd::with_interest(
                        fd,
                        tokio::io::Interest::READABLE,
                    ).expect("async pidfd")),
                    Err(e) => {
                        tracing::warn!(error = ?e, "pidfd_open failed; parent-death monitoring disabled");
                        None
                    }
                };

                tokio::select! {
                    _ = sigterm.recv() => {
                        tracing::info!("received SIGTERM");
                    }
                    _ = sigint.recv() => {
                        tracing::info!("received SIGINT");
                    }
                    _ = async {
                        if let Some(mut fd) = pidfd {
                            loop {
                                let _ = fd.readable_mut().await;
                            }
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        tracing::info!("parent process exited");
                    }
                }
                s.request_shutdown();
                let _ = metrics_shutdown_tx.send(true);
                let _ = http_shutdown_tx.send(true);
            }
        };

        tokio::spawn(shutdown_server);

        let result = server
            .run_with_ready_signal(|| {
                println!("ready");
                use std::io::Write;
                std::io::stdout().flush().context("flush ready signal")
            })
            .await;

        let _ = metrics_shutdown_tx.send(true);
        let _ = http_shutdown_tx.send(true);
        result
    })
    }
}

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux_impl::run()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("uvm-ublk-daemon is only supported on Linux");
    std::process::exit(1);
}
