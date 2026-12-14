#![cfg(target_os = "linux")]

//! uvm-ublk-daemon: Centralized ublk device manager daemon for kata-containers.
//!
//! This crate provides:
//! - A daemon server that manages all ublk devices in a single process
//! - A warm pool for pre-creating and reusing ublk devices
//! - Startup pack recording for optimizing VM memory snapshot restore
//! - Runtime directory materialization for OverlayBD devices
//! - A client for spawning and communicating with the daemon
//! - HTTP REST API and Prometheus metrics endpoints

pub mod client;
pub mod http_api;
pub mod metrics;
pub mod protocol;
pub(crate) mod runtime;
pub mod server;

pub use client::{
    CreateOverlaybdRuntimeDeviceRequest, InvalidRequestError, OverlaybdRuntimeDevice,
    RestackSnapshotTerminalFailure, UblkDaemonClient, UblkDaemonSpawnConfig,
};
pub use protocol::{
    AccessMode, DaemonRequest, DaemonResponse, ResizeToolSpec, RestackSnapshotStats,
};
pub use server::UblkDaemonServer;
pub use uvm_ublk::ublk_caps::UBLK_F_UPDATE_SIZE;
pub use warm_pool::PoolConfig;
