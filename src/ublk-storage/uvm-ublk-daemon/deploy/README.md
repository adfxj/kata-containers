# uvm-ublk-daemon

Centralized ublk device manager daemon.

Manages all ublk (userspace block) devices in a single long-lived process,
exposing OverlayBD layered images as `/dev/ublkbN` block devices.

## Build

```bash
cargo build --release -p uvm-ublk-daemon
```

Binary: `target/release/uvm-ublk-daemon`

## Prerequisites

### 1. Load ublk kernel module

```bash
sudo modprobe ublk_drv
```

### 2. Create the OverlayBD global config

The `--global-config` file is an OverlayBD global configuration JSON. All fields
are optional (empty `{}` is valid). Create a minimal config:

```bash
sudo mkdir -p /etc/kata-containers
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

#### Key fields

| Field | Default | Description |
|-------|---------|-------------|
| `registryFsVersion` | `"v2"` | Registry protocol version (`"v1"` or `"v2"`) |
| `ioEngine` | `0` | I/O engine (0=psync, 1=io_uring, 2=libaio) |
| `cacheConfig.cacheDir` | `/opt/overlaybd/registry_cache` | Local cache directory for registry layers |
| `cacheConfig.cacheSizeGB` | `4` | Cache size in GiB |
| `cacheConfig.refillSize` | `262144` (256 KiB) | Cache block size (power-of-two, >= 4096) |
| `download.enable` | `false` | Enable background layer download |
| `download.maxMBps` | `100` | Per-layer download rate limit (0=unlimited) |
| `remoteIoWorkers` | `0` | Dedicated remote I/O worker threads (0=use caller runtime) |
| `ossConfig.enable` | `false` | Enable S3/OSS object storage backend |
| `p2pConfig.enable` | `false` | Enable P2P layer acceleration |

A complete empty config `{}` uses all defaults. Only `cacheConfig.cacheDir`
typically needs to be set to a writable directory.

## CLI Usage

```bash
uvm-ublk-daemon \
  --socket-path /run/kata-containers/ublk-daemon.sock \
  --global-config /etc/kata-containers/overlaybd-global.json \
  --http-listen-addr 0.0.0.0:9102 \
  --metrics-listen-addr 0.0.0.0:9103 \
  --log-level info \
  --log-file /var/log/kata-containers/ublk-daemon.log \
  --enable-pool \
  --pool-low-watermark 2 \
  --pool-high-watermark 64 \
  --pool-startup-prewarm true
```

> **Note:** `--resize-global-config` is optional. If omitted, the daemon reuses `--global-config` for the resize tool. Specify a separate config only if you need an isolated `cacheDir` for resize operations.

### CLI Arguments

| Argument | Default | Description |
|----------|---------|-------------|
| `--socket-path` | (required) | Unix socket path for RPC |
| `--global-config` | (required) | OverlayBD global config JSON |
| `--resize-global-config` | same as `--global-config` | OverlayBD config for resize tool (separate cacheDir) |
| `--config` | none | TOML config file path (reserved, not yet implemented) |
| `--log-level` | `info` | Log level: off/error/warn/info/debug/trace |
| `--log-file` | stderr | Log file path |
| `--http-listen-addr` | `0.0.0.0:9102` | HTTP REST API listen address (empty = disabled) |
| `--metrics-listen-addr` | `0.0.0.0:9103` | Prometheus metrics listen address (empty = disabled) |
| `--enable-pool` | false | Enable warm pool for device reuse |
| `--pool-low-watermark` | 2 | Min idle devices to maintain in pool |
| `--pool-high-watermark` | 64 | Max idle devices in pool |
| `--pool-startup-prewarm` | true | Prewarm pool after first image use |
| `--p2p-publish-url` | none | P2P layer publish URL for registry acceleration |

Environment variable `KATA_LOG_FORMAT` controls log output format: `compact` (default), `pretty`, or `json`.

## Key Features

- **Warm Pool** — pre-create idle ublk devices and reuse them via `swap_state` hot-swap, eliminating device creation latency
- **Startup Pack Recording** — record first-touch memory pages during VM boot, prefetch on subsequent restores
- **Shared Device Pool** — multiple VMs restoring from the same memory snapshot share a single read-only ublk device via reference counting
- **Runtime Materialization** — rewrite OverlayBD image.json lower paths and prepare writable upper layers per-sandbox, with automatic rollback on failure
- **Dynamic Resize** — resize ublk devices in-place when kernel supports `UBLK_F_UPDATE_SIZE` (kernel 6.8+)

---

## HTTP API Reference

All endpoints return JSON. Error responses use HTTP status codes:
- `200 OK` — success
- `400 Bad Request` — invalid request
- `404 Not Found` — unknown route
- `409 Conflict` — terminal error
- `500 Internal Server Error` — daemon-side error

### Health Check

```bash
curl http://localhost:9102/health
```

**Response:** `{"status":"ok"}`

---

### POST /api/v1/create-overlaybd

Create a raw ublk device from an already-materialized OverlayBD image config.

```bash
curl -X POST http://localhost:9102/api/v1/create-overlaybd \
  -H 'Content-Type: application/json' \
  -d '{
    "image_config": "/path/to/image.json",
    "global_config": "/etc/kata-containers/overlaybd-global.json"
  }'
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `image_config` | string | yes | Path to OverlayBD image.json |
| `global_config` | string | yes | Path to OverlayBD global config JSON |

**Response:**
```json
{"status":"device_created","dev_id":0,"device_path":"/dev/ublkb0"}
```

---

### POST /api/v1/create-runtime-device

Materialize an OverlayBD runtime directory and create a ublk device for it. Main path for rootfs and extra drives.

```bash
curl -X POST http://localhost:9102/api/v1/create-runtime-device \
  -H 'Content-Type: application/json' \
  -d '{
    "source_image_config": "/snapshots/sandbox-abc/image.json",
    "global_config": "/etc/kata-containers/overlaybd-global.json",
    "runtime_dir": "/run/kata-containers/sandbox-abc/rootfs",
    "read_only": false,
    "runtime_upper_mode": "log_structured",
    "requested_virtual_size": 10737418240,
    "known_source_virtual_size": 5368709120,
    "allow_shrink": false
  }'
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `source_image_config` | string | yes | — | Source OverlayBD image.json path |
| `global_config` | string | yes | — | OverlayBD global config path |
| `runtime_dir` | string | yes | — | Runtime directory to materialize |
| `read_only` | bool | no | `false` | If true, skip writable upper layer |
| `runtime_upper_mode` | string | no | `"log_structured"` | `sparse`, `log_structured`, `hybrid` |
| `requested_virtual_size` | u64 | no | null | Desired device size in bytes |
| `known_source_virtual_size` | u64 | no | null | Source image size (for resize validation) |
| `allow_shrink` | bool | no | `false` | Allow shrinking below source size |

**Response:**
```json
{
  "status": "overlaybd_runtime_device_created",
  "dev_id": 1,
  "device_path": "/dev/ublkb1",
  "actual_virtual_size": 10737418240,
  "runtime_image_config_path": "/run/kata-containers/sandbox-abc/rootfs/image.json"
}
```

---

### POST /api/v1/acquire-overlaybd

Acquire a device from the warm pool. If the pool has an idle device, it is
hot-swapped (via `OverlaybdTarget::swap_state`) to the target image and
returned immediately — no kernel `ADD_DEV`/`START_DEV` needed. If the pool is
empty, a new device is created from scratch.

```bash
curl -X POST http://localhost:9102/api/v1/acquire-overlaybd \
  -H 'Content-Type: application/json' \
  -d '{
    "image_config": "/snapshots/sandbox-abc/image.json",
    "global_config": "/etc/kata-containers/overlaybd-global.json",
    "virtual_size": 10737418240,
    "access_mode": "exclusive"
  }'
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `image_config` | string | yes | — | Path to the target OverlayBD `image.json` file. This describes the layer stack (lower layers + optional writable upper) that the ublk device will serve. The daemon opens it via `ImageService::create_image_file()`. The actual device size is determined by this image config (`image.size_bytes()`). |
| `global_config` | string | yes | — | Path to the OverlayBD global config JSON. Usually the same file passed to `--global-config` at daemon startup (in which case the daemon reuses its cached `ImageService`). If a different path is given, the daemon creates a new `ImageService` with separate cache/download settings. |
| `virtual_size` | u64 | no | null | Optional sanity check: if provided, the daemon verifies it matches the actual image size and returns an error on mismatch. Does NOT set the device size — the device size always comes from `image_config`. |
| `access_mode` | string | no | `"exclusive"` | Device ownership mode (see below). |

**Access modes:**

- `"exclusive"` — one caller owns the device (rootfs, snapshot resume). The
  device is tracked in the active-exclusive map. On `release-overlaybd`, the
  device is swapped to a placeholder image and returned to the idle pool for
  reuse by a future caller.

- `"shared"` — multiple callers share a single read-only device (memory
  snapshot restore). The device is refcounted in the active-shared map,
  keyed by `(image_config, global_config)`. The first acquire creates the
  device; subsequent acquires with the same key increment the refcount and
  return the same `/dev/ublkbN`. The device returns to the idle pool only
  when the last caller calls `release-overlaybd` and the refcount reaches 0.
  This allows multiple VMs restoring from the same memory snapshot to share
  the Linux page cache.

**Response (success):**
```json
{"status":"device_acquired","dev_id":0,"device_path":"/dev/ublkb0"}
```

The returned `device_path` (`/dev/ublkbN`) can be passed to a hypervisor
(e.g. cloud-hypervisor's `--ublk-device` restore option) to mmap as guest
memory.

---

### POST /api/v1/release-overlaybd

Release a device back to the warm pool. Swaps to placeholder image.

```bash
curl -X POST http://localhost:9102/api/v1/release-overlaybd \
  -H 'Content-Type: application/json' \
  -d '{"dev_id": 0}'
```

**Response:** `{"status":"released"}`

---

### POST /api/v1/delete

Force-delete a raw (non-pool) ublk device.

```bash
curl -X POST http://localhost:9102/api/v1/delete \
  -H 'Content-Type: application/json' \
  -d '{"dev_id": 0}'
```

**Response:** `{"status":"deleted"}`

---

### POST /api/v1/restack-snapshot

Seal the live writable upper layer into a new immutable lower layer.

```bash
curl -X POST http://localhost:9102/api/v1/restack-snapshot \
  -H 'Content-Type: application/json' \
  -d '{
    "dev_id": 0,
    "output_layer_path": "/snapshots/sandbox-abc/layer-sealed.data"
  }'
```

**Response:**
```json
{
  "status": "restack_snapshot_created",
  "descriptor": {"digest": "sha256:abc...","size": 1048576},
  "data_stat": {"total_data_size": 2048,"valid_data_size": 1024},
  "ext4_used_bytes": 512
}
```

---

### POST /api/v1/update-size

Dynamically resize a ublk device. Requires `UBLK_F_UPDATE_SIZE` (kernel 6.8+).

```bash
curl -X POST http://localhost:9102/api/v1/update-size \
  -H 'Content-Type: application/json' \
  -d '{"dev_id": 0, "new_sectors": 20971520}'
```

**Response:** `{"status":"size_updated"}`

---

### GET /api/v1/features

Query ublk kernel feature flags.

```bash
curl http://localhost:9102/api/v1/features
```

**Response:**
```json
{"status":"features","flags":1024}
```

Bit 10 (`0x400`) = `UBLK_F_UPDATE_SIZE`.

---

### POST /api/v1/notify-sandbox-ready

Notify that the sandbox has finished booting. Releases held background downloads.

```bash
curl -X POST http://localhost:9102/api/v1/notify-sandbox-ready \
  -H 'Content-Type: application/json' \
  -d '{"device_key": "/snapshots/sandbox-abc/image.json"}'
```

**Response:** `{"status":"ok"}`

---

## Startup Pack Recording

Startup pack is an optimization for accelerating VM memory snapshot restore.
It records which 4 KiB memory pages are accessed (and in what order) during
the first VM boot from a snapshot, then prefetches those pages into the local
OverlayBD cache before subsequent restores — so page faults hit local cache
instead of remote object storage.

**Workflow:**

```
1. First restore:  acquire-overlaybd → start-pack-recording → VM boots
                   → daemon records first-touch pages → recording finishes
                   → trace file written to `output` path

2. Upload the trace file to object storage (external step)

3. Subsequent restores:  prefetch-startup-pack(url=trace file)
                   → daemon downloads trace, prefetches hot pages to cache
                   → acquire-overlaybd → VM boots → page faults hit cache
```

### POST /api/v1/start-pack-recording

Arm a first-touch page recorder on a device.

```bash
curl -X POST http://localhost:9102/api/v1/start-pack-recording \
  -H 'Content-Type: application/json' \
  -d '{
    "dev_id": 0,
    "output": "/snapshots/sandbox-abc/memory-startup.trace",
    "max_pages": 262144,
    "min_window_ms": 500,
    "quiet_ms": 200,
    "max_window_ms": 30000
  }'
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `dev_id` | u32 | yes | Device to record on |
| `output` | string | yes | Trace output path |
| `max_pages` | u32 | yes | Max pages to record (262144 = 1 GiB) |
| `min_window_ms` | u64 | yes | Minimum recording window before quiet check |
| `quiet_ms` | u64 | yes | Quiet period to end recording early |
| `max_window_ms` | u64 | yes | Maximum recording window (hard timeout) |

**Response:** `{"status":"pack_recording","state":{"state":"recording"}}`

---

### POST /api/v1/pack-recording-status

Poll the state of an active pack recording.

```bash
curl -X POST http://localhost:9102/api/v1/pack-recording-status \
  -H 'Content-Type: application/json' \
  -d '{"dev_id": 0}'
```

**Response (done):**
```json
{
  "status": "pack_recording",
  "state": {
    "state": "done",
    "pages": 12345,
    "bytes": 50585600,
    "remote_bytes": 10485760,
    "path": "/snapshots/sandbox-abc/memory-startup.trace"
  }
}
```

---

### POST /api/v1/abort-pack-recording

Cancel an active pack recording (idempotent).

```bash
curl -X POST http://localhost:9102/api/v1/abort-pack-recording \
  -H 'Content-Type: application/json' \
  -d '{"dev_id": 0}'
```

**Response:** `{"status":"ok"}`

---

### POST /api/v1/prefetch-startup-pack

Best-effort: prefetch hot pages into the local OverlayBD cache before VM resume.

```bash
curl -X POST http://localhost:9102/api/v1/prefetch-startup-pack \
  -H 'Content-Type: application/json' \
  -d '{
    "image_config": "/snapshots/sandbox-abc/image.json",
    "global_config": "/etc/kata-containers/overlaybd-global.json",
    "url": "https://oss.example.com/snapshots/abc/memory-startup.pack",
    "pack_size": 268435456,
    "index_sha256": "abc123def456...",
    "mem_virtual_size": 2147483648,
    "timeout_secs": 60
  }'
```

**Response:** `{"status":"ok"}` (always — failures are logged, not returned)

---

### POST /api/v1/shutdown

Gracefully shut down the daemon. Stops all devices, drains the warm pool, aborts all pack recordings, removes the socket file.

```bash
curl -X POST http://localhost:9102/api/v1/shutdown
```

**Response:** `{"status":"ok"}`

---

## Prometheus Metrics

```bash
curl http://localhost:9103/metrics
```

```
# HELP ublk_daemon_devices_total Total raw ublk devices managed by the daemon.
# TYPE ublk_daemon_devices_total gauge
ublk_daemon_devices_total 3

# HELP ublk_daemon_pool_idle_total Idle devices in the warm pool.
# TYPE ublk_daemon_pool_idle_total gauge
ublk_daemon_pool_idle_total 2

# HELP ublk_daemon_pool_active_exclusive_total Active exclusive devices.
# TYPE ublk_daemon_pool_active_exclusive_total gauge
ublk_daemon_pool_active_exclusive_total 1

# HELP ublk_daemon_pool_active_shared_total Active shared devices.
# TYPE ublk_daemon_pool_active_shared_total gauge
ublk_daemon_pool_active_shared_total 0

# HELP ublk_daemon_pack_recordings_total Active startup pack recordings.
# TYPE ublk_daemon_pack_recordings_total gauge
ublk_daemon_pack_recordings_total 0
```

---

## Rust Client API

The daemon can be spawned and controlled programmatically via `UblkDaemonClient`:

```rust
use uvm_ublk_daemon::{
    UblkDaemonClient, UblkDaemonSpawnConfig, PoolConfig,
    CreateOverlaybdRuntimeDeviceRequest, AccessMode,
};
use overlaybd::config::UpperMode;
use std::path::Path;
use std::time::Duration;

let client = UblkDaemonClient::new(UblkDaemonSpawnConfig {
    binary_path: Path::new("/opt/kata/bin/uvm-ublk-daemon"),
    socket_path: "/run/kata-containers/ublk-daemon.sock".into(),
    global_config: Path::new("/etc/kata-containers/overlaybd-global.json"),
    resize_global_config: None,
    app_config: None,
    log_file: Some(Path::new("/var/log/kata-containers/ublk-daemon.log")),
    metrics_listen_addr: "0.0.0.0:9103",
    http_listen_addr: "0.0.0.0:9102",
    pool_config: Some(&PoolConfig {
        low_watermark: 2,
        high_watermark: 64,
        maintenance_enabled: false,
        startup_prewarm: true,
    }),
    p2p_publish_url: None,
    runtime_device_timeout: Duration::from_secs(30),
}).await?;

// Create rootfs device
let device = client.create_overlaybd_runtime_device(
    CreateOverlaybdRuntimeDeviceRequest {
        source_image_config: Path::new("/snapshots/sandbox-abc/image.json"),
        global_config: Path::new("/etc/kata-containers/overlaybd-global.json"),
        runtime_dir: Path::new("/run/kata-containers/sandbox-abc/rootfs"),
        read_only: false,
        runtime_upper_mode: UpperMode::LogStructured,
        requested_virtual_size: Some(10 * 1024 * 1024 * 1024),
        known_source_virtual_size: None,
        allow_shrink: false,
    }
).await?;

// device.dev_id, device.device_path = "/dev/ublkb0"

// Release back to pool
client.release_overlaybd(device.dev_id).await?;

// Shutdown daemon
client.shutdown().await?;
```

---

## systemd Service

Install the service file:

```bash
sudo cp deploy/uvm-ublk-daemon.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now uvm-ublk-daemon
```

The service file is pre-configured with:
- `LimitNOFILE=1048576` (ublk devices + io_uring need many fds)
- `TimeoutStopSec=30` (graceful shutdown: stop all devices, drain pool)
- `ProtectSystem=strict`, `PrivateTmp=true` (security hardening)
- `Restart=on-failure` with 5s backoff

See `uvm-ublk-daemon.service` for the full configuration.
