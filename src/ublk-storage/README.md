# ublk-storage

OverlayBD + ublk device management for kata-containers.

## Directory Structure

```
src/ublk-storage/
├── uvm-ublk-daemon/       # Daemon process: manages all ublk devices in one process
│   ├── src/
│   │   ├── main.rs        # Binary entry point (CLI, signal handling, startup)
│   │   ├── server.rs      # RPC handlers (create/delete/acquire/release/restack/pack-recording)
│   │   ├── client.rs      # Rust client (spawns daemon as child, RPC over Unix socket)
│   │   ├── protocol.rs    # Wire protocol (DaemonRequest/DaemonResponse, length-prefixed JSON)
│   │   ├── runtime.rs     # OverlayBD runtime directory materialization + resize tool
│   │   ├── http_api.rs    # HTTP REST API (curl-accessible, mirrors all RPCs)
│   │   └── metrics.rs     # Prometheus metrics endpoint
│   └── deploy/
│       ├── README.md      # Daemon operation guide (CLI, API, systemd)
│       └── uvm-ublk-daemon.service  # systemd unit file
├── uvm-ublk/              # ublk kernel interface (ctrl/dev/queue via io_uring)
├── overlaybd/             # OverlayBD image layer (ImageFile, ImageService, LSMT, ZFile, cache)
├── storage-util/          # Shared utilities (io_uring worker, mmap, aligned buffer)
├── warm-pool/             # Generic warm pool (watermark-based maintenance)
├── linux-cap/             # Linux capability detection and configuration
└── object-store-operator/ # S3/OSS object storage backend
```

## Build

All crates are workspace members. Build the daemon binary:

```bash
cargo build --release -p uvm-ublk-daemon
```

Build all ublk-storage crates:

```bash
cargo build --release \
  -p uvm-ublk-daemon \
  -p uvm-ublk \
  -p overlaybd \
  -p storage-util \
  -p warm-pool \
  -p linux-cap \
  -p object-store-operator
```

The daemon binary is at `target/release/uvm-ublk-daemon`.

## Requirements

- **Linux only** — requires `ublk_drv` kernel module and `/dev/ublk-control`
- **Kernel 6.8+** — recommended for `UBLK_F_UPDATE_SIZE` (dynamic device resize)
- **Rust toolchain** — managed by workspace `rust-toolchain.toml`
- **C libraries** — `lz4-sys`, `zstd` (compiled automatically by Cargo)
- **ublk-sys** — FFI bindings from `github.com/ublk-org/libublk-rs` (git dependency)

## Quick Start

### 1. Load ublk kernel module

```bash
sudo modprobe ublk_drv
```

### 2. Create the OverlayBD global config

```bash
sudo mkdir -p /etc/kata-containers /var/lib/kata-containers/overlaybd-cache
sudo tee /etc/kata-containers/overlaybd-global.json <<'EOF'
{
  "registryFsVersion": "v2",
  "ioEngine": 0,
  "cacheConfig": {
    "cacheType": "file",
    "cacheDir": "/var/lib/kata-containers/overlaybd-cache",
    "cacheSizeGB": 4,
    "refillSize": 262144
  }
}
EOF
```

### 3. Run the daemon

```bash
sudo ./target/release/uvm-ublk-daemon \
  --socket-path /run/kata-containers/ublk-daemon.sock \
  --global-config /etc/kata-containers/overlaybd-global.json \
  --enable-pool \
  --pool-low-watermark 2 \
  --pool-high-watermark 64
```

### 4. Verify it's running

```bash
curl http://localhost:9102/health
# {"status":"ok"}

curl http://localhost:9103/metrics
# ublk_daemon_devices_total 0
# ublk_daemon_pool_idle_total 0
```

## Communication Interfaces

| Interface | Default | Protocol | Use Case |
|-----------|---------|----------|----------|
| Unix socket RPC | `/run/kata-containers/ublk-daemon.sock` | 4-byte BE length + JSON | Rust client (`UblkDaemonClient`) |
| HTTP REST API | `0.0.0.0:9102` | HTTP/JSON | curl / manual operation |
| Prometheus metrics | `0.0.0.0:9103` | HTTP text | Monitoring |

## Daemon Operation

See [deploy/README.md](uvm-ublk-daemon/deploy/README.md) for:
- Complete CLI argument reference
- All 15 HTTP API endpoints with curl examples
- Prometheus metrics reference
- systemd service deployment
- Rust client API usage
