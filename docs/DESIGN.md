# Matrix-VM PoC Design Specification

This document defines the concrete implementation design for the Rust PoC (`matrix-core`, `matrixvmd`, `matrixvm`, `matrix-guest-agent`). Keep the implementation lean and PoC-scoped—avoid unnecessary abstractions.

---

## 1. Cargo Workspace Layout

```text
matrix-vm/
├── Cargo.toml                  # Rust workspace root
├── docs/                       # Architecture, ADRs, Design, Stage plans
├── scripts/                    # Host setup, kernel/rootfs build, fixture helpers
└── crates/
    ├── matrix-core/            # Shared types, CH client, vsock proto, storage, net, telemetry
    ├── matrixvmd/              # Control-plane daemon (HTTP/JSON over Unix socket)
    ├── matrixvm/               # CLI client
    └── matrix-guest-agent/     # Static musl PID-1 init inside initramfs (vsock RPC, mounts, netlink, exec)
```

### Crate Responsibilities
- **`matrix-core`**
  - `model`: `VmState`, `VmRecord`, `TaskManifest`, `AgentManifest`, `SnapshotRecord`.
  - `ch`: Minimal HTTP/1.1-over-Unix-socket client for Cloud Hypervisor's REST API.
  - `vsock`: Length-prefixed JSON protocol (`[u32 BE len][json]`) + Cloud Hypervisor host UDS handshake (`CONNECT 5000\n` → `OK <port>\n`).
  - `storage`: EROFS creation (`mkfs.erofs`), SHA-256 hashing, sparse `rw.ext4` creation/cloning from `template-rw.ext4`.
  - `net`: Bridge check, IP pool allocator (`172.26.0.2..172.26.255.254`), deterministic MAC generator, TAP creation/attachment/cleanup.
  - `telemetry`: `SpanRecorder` (monotonic timer per function/stage), `TimingReport`, `BenchSummary` (p50/p95/p99), JSONL `AuditLogger`.
- **`matrixvmd`**
  - Holds in-memory + persisted VM registry, IP/TAP allocator, and Cloud Hypervisor child handles.
  - Serves a lightweight HTTP/JSON API on `/run/matrix-vm/matrixvmd.sock` (configurable via `--socket`, data dir via `--data-dir`, default `/var/lib/matrix-vm`).
  - **Host privileges:** Creating/attaching/deleting `mtap-*` interfaces requires running `matrixvmd` as root (recommended for PoC when shelling out to `ip`/`bridge`, since file capabilities like `cap_net_admin+ep` are not inherited across `execve` by `ip`/`bridge`); non-root operation with `cap_net_admin+ep` requires in-process TAP ioctls and netlink instead of shelling out.
  - **ID reservation, failure rollback & startup recovery:** Acquires an exclusive `flock` on `<data-dir>/matrixvmd.lock` on startup. Atomically creates `vms/<id>/` (returning `409 Conflict` if it already exists, so stopped VMs' `rw.ext4` disks and concurrent requests with the same `--name` can never collide), persists `vm.json` with `state: Starting` *before* allocating TAP/disk/VMM, writes the VMM PID into `vm.json` immediately on spawn, and rolls back only resources owned by the creating request on failure. On daemon startup, removes stale `matrixvmd.sock`, reconstructs active IP/TAP reservations from live `Running`/`Paused` VMs (verified via `ch.sock` `vm.info`), and cleans up any VM left in `Starting`/`Stopping` by calling `vmm.shutdown` on `vms/<id>/ch.sock` or locating any process whose `/proc/<pid>/cmdline` contains the exact `vms/<id>/ch.sock` argument before sending `SIGKILL`, then cleans up dead-PID VMs and orphaned `mtap-*` interfaces before admitting new boots.
  - Cleans up TAPs and child processes on `shutdown` or daemon exit.
- **`matrixvm`**
  - `clap`-based CLI forwarding requests to `matrixvmd` over UDS and printing formatted tables or `--json` output (including per-function timing tables).
- **`matrix-guest-agent`**
  - Static Rust binary (`x86_64-unknown-linux-musl`) packed as `/init` inside `<data-dir>/assets/initramfs.cpio.gz`.
  - Runs directly as **PID 1**: mounts `/proc`, `/sys`, `/dev` (`devtmpfs`), `/dev/pts`, creates `/dev/fd -> /proc/self/fd` and `/dev/std{in,out,err}` symlinks, creates `/mnt/{task,rw,sandbox}` and `/opt/agent`, runs a centralized zombie/`Exec` child reaper (`SIGCHLD`), listens on `AF_VSOCK` (`VMADDR_CID_ANY`, port `5000`), configures networking directly via netlink (or bundled static `ip`/ioctl), executes mount/exec/shutdown RPCs, and (in Stage 3) runs a `NETLINK_KOBJECT_UEVENT` watcher thread for immediate hotplug mounting.

---

## 2. Host Directory & State Layout

```text
<data-dir>/                         # default: /var/lib/matrix-vm (or ./data in dev)
├── assets/
│   ├── vmlinux.bin                 # Guest kernel (ch-7.2.8 ch_defconfig + CONFIG_EROFS_FS=y)
│   ├── initramfs.cpio.gz           # Tiny initramfs containing static matrix-guest-agent as /init
│   └── template-rw.ext4            # Pre-formatted sparse empty ext4 (e.g., 2 GiB virtual, ~1 MiB actual)
├── images/
│   ├── tasks/<name>/
│   │   ├── manifest.json           # { name, layers: [{path, sha256}], env, workdir, created_at }
│   │   └── layer-0.erofs           # (or shared layer refs for multi-layer SWE-bench stacks)
│   └── agents/<name>/
│       ├── manifest.json           # { name, path, sha256, bin_dir, env, created_at }
│       └── agent.erofs
├── snapshots/<snap-name>/          # Immutable once created (reject overwriting an existing name)
│   ├── meta.json                   # { name, snapshot_sha256, parent, kernel_sha256, initramfs_sha256, created_at, is_template }
│   └── ch/                         # Cloud Hypervisor native snapshot output
│       ├── config.json
│       ├── state.json
│       └── memory-ranges
└── vms/<vm-id>/
    ├── vm.json                     # Persisted VmRecord (state, pid, ip, mac, tap, digests)
    ├── ch.sock                     # Cloud Hypervisor API UDS
    ├── vsock.sock                  # Cloud Hypervisor virtio-vsock host UDS
    ├── serial.log                  # Guest kernel + PID-1 console log
    ├── rw.ext4                     # Per-VM persistent RW ext4 (upperdir/workdir)
    ├── restore/                    # Stage 3 only: symlinks to state.json/memory-ranges + rewritten config.json
    ├── audit.jsonl                 # Append-only structured audit log
    └── timings.jsonl               # Append-only timing spans for all lifecycle ops
```

---

## 3. CLI Specification (`matrixvm`)

```bash
# Image management (builds RO EROFS + SHA-256 manifest)
matrixvm image create-task <name> --from-dir <dir> [--base-layer <erofs>...] [--env K=V]... [--workdir /testbed]
matrixvm image create-agent <name> --from-dir <dir> [--bin-dir /opt/agent/bin] [--env K=V]...
matrixvm image list

# Stage 1: Cold boot & shutdown
matrixvm boot --task <name> --agent <name> [--vcpus 2] [--mem-mib 1024] [--name <id>]
matrixvm boot --template [--vcpus 2] [--mem-mib 1024] [--name <id>]   # Kernel + initramfs + vsock only (for S0)
matrixvm exec <vm-id> [--workdir <dir>] [--env K=V]... -- <cmd...>
matrixvm shutdown <vm-id>
matrixvm list
matrixvm status <vm-id> [--timings]

# Stage 2: Pause & resume
matrixvm pause <vm-id>
matrixvm resume <vm-id>

# Stage 3: Snapshot, restore + hotplug, and matrix benchmark
matrixvm snapshot <vm-id> --name <snap-name>
matrixvm restore --snapshot <snap-name> --task <name> --agent <name> [--name <id>]
matrixvm bench --mode <cold|restore|compare> \
  --tasks <t1,t2,...> --agents <a1,a2,...> \
  [--snapshot <snap-name>] [--concurrency 4] [--cmd "<verify cmd>"] [--json]
```

---

## 4. Daemon HTTP-over-UDS API (`matrixvmd`)

All endpoints return JSON and include `timing: OperationTiming` on lifecycle operations.

| Method & Path | Purpose | Request Body |
|---|---|---|
| `POST /v1/images/tasks` | Build/register task EROFS stack | `{ name, from_dir, base_layers[], env[], workdir }` |
| `POST /v1/images/agents` | Build/register agent EROFS | `{ name, from_dir, bin_dir, env[] }` |
| `GET /v1/images` | List task & agent manifests | — |
| `POST /v1/vms/boot` | Cold boot sandbox or template VM | `{ id?, template, task?, agent?, vcpus, mem_mib }` |
| `POST /v1/vms/{id}/shutdown` | Graceful shutdown + TAP/proc cleanup | `{}` |
| `POST /v1/vms/{id}/pause` | Pause running VM | `{}` |
| `POST /v1/vms/{id}/resume` | Resume paused VM | `{}` |
| `POST /v1/vms/{id}/snapshot` | Snapshot paused (or auto-paused) VM | `{ name }` |
| `POST /v1/vms/restore` | Restore template + hotplug disks & net | `{ id?, snapshot, task, agent }` |
| `POST /v1/vms/{id}/exec` | Execute command inside sandbox rootfs | `{ cmd[], env[], workdir?, timeout_secs? }` |
| `GET /v1/vms` | List all VMs | — |
| `GET /v1/vms/{id}` | VM details, state, and timing history | — |

---

## 5. Cloud Hypervisor Integration Details

### 5.1 REST Endpoints Used (over `vms/<id>/ch.sock`)
- `PUT /api/v1/vm.create` — Configure `payload.kernel`, `payload.initramfs`, `payload.cmdline`, `cpus`, `memory`, `disks`, `net`, `vsock`, `serial`.
- `PUT /api/v1/vm.boot` — Start vCPUs.
- `PUT /api/v1/vm.pause` / `PUT /api/v1/vm.resume` — Freeze/unfreeze vCPUs.
- `PUT /api/v1/vm.snapshot` — `{ "destination_url": "file://<snapshots>/.tmp-<name>-<rand>/ch" }` (creating `<tmp>/ch/` first, then publishing atomically via `rename()`).
- `PUT /api/v1/vm.restore` — `{ "source_url": "file://<vms>/<id>/restore", "memory_restore_mode": "CopyOnWrite", "prefault": false }`.
- `PUT /api/v1/vm.add-disk` — Hotplug `DiskConfig { path, image_type: "Raw", readonly, direct: false, serial }`.
- `PUT /api/v1/vm.add-net` — Hotplug `NetConfig { tap, mac }`.
- `PUT /api/v1/vm.shutdown` — Stop the guest VM.
- `PUT /api/v1/vmm.shutdown` — Exit the `cloud-hypervisor` VMM process cleanly (note: `vm.shutdown` alone does **not** terminate the VMM process!).

### 5.2 Important Cloud Hypervisor Configuration Rules
1. **Direct Kernel + `initramfs` Boot (No Base Root Disk):** Pass `payload.kernel = "<assets>/vmlinux.bin"`, `payload.initramfs = "<assets>/initramfs.cpio.gz"`, and `payload.cmdline = "console=ttyS0 rdinit=/init"`. Because no base OS disk is attached, concurrent clones restored from `S0` have zero shared root-disk state and cannot corrupt each other.
2. **Required `image_type: "Raw"` & Deterministic Block Serials (`v55.0`):**
   Cloud Hypervisor `v55.0` requires `"image_type": "Raw"` for all file-backed disks in both `vm.create` and `vm.add-disk`:
   - Task EROFS layers: `serial = "task-0"`, `"task-1"`, ..., `"task-(N-1)"` (`image_type: "Raw", readonly: true, direct: false`)
   - Agent EROFS: `serial = "agent"` (`image_type: "Raw", readonly: true, direct: false`)
   - Persistent RW disk: `serial = "rw-scratch"` (`image_type: "Raw", readonly: false, direct: false`)
3. **Copy-on-Write Memory Restore & Template-Only Guard (`v55.0`):**
   - `vm.restore` defaults `memory_restore_mode` to `"Copy"` (eager copy) if omitted. Always pass `"memory_restore_mode": "CopyOnWrite", "prefault": false` (with private/file-backed memory, `shared: false`) so concurrent clones share unmodified snapshot RAM pages.
   - `POST /v1/vms/restore` **must** reject any snapshot where `is_template == false` (and verify the saved `config.json` has empty `disks` and `net`) before allocating resources.
4. **Concurrent Snapshot Restore Staging (`vms/<id>/restore/`):**
   - Symlink `state.json` → `<snapshot>/ch/state.json`
   - Symlink `memory-ranges` → `<snapshot>/ch/memory-ranges` (zero-copy!)
   - Copy `<snapshot>/ch/config.json` and rewrite:
     - `vsock.socket` → `<vms>/<id>/vsock.sock`
     - `serial.file` → `<vms>/<id>/serial.log`
5. **Graceful Shutdown to Guarantee `rw.ext4` Persistence:**
   - Calling `vm.shutdown` directly drops vCPUs while dirty ext4 buffers may still sit in guest RAM.
   - On `shutdown`: if the VM is `Paused`, resume it briefly (`vm_resume`); send `GuestRequest::Shutdown` over `vsock` (which stops new `Exec`s, drains active ones, unmounts only the mounts actually created from deepest to shallowest—`/mnt/sandbox/opt/agent`, `/mnt/sandbox/dev/shm`, `/mnt/sandbox/dev/pts`, `/mnt/sandbox/dev`, `/mnt/sandbox/sys`, `/mnt/sandbox`, `/mnt/rw`—and calls `sync()`; for a diskless `--template` VM, it simply drains and `sync()`s); then call `PUT /api/v1/vm.shutdown` followed by `PUT /api/v1/vmm.shutdown`, and wait for VMM process exit (`SIGKILL` fallback only on timeout, logging an unflushed forced-stop warning if guest RPC timed out).
6. **Host `virtio-vsock` Connection Protocol:**
   - Guest always listens on `AF_VSOCK`, `VMADDR_CID_ANY`, port `5000` (with VM configured with `cid: 3`).
   - Host connects to Unix socket `<vms>/<id>/vsock.sock`, writes ASCII `"CONNECT 5000\n"`, reads a line expecting `"OK <port>\n"`, and then speaks the framed JSON RPC protocol.
   - Note: Open `vsock` connections do not survive snapshot/restore; the host always opens a fresh connection after `vm.resume`.

---

## 6. Guest Agent Protocol & Behavior (`matrix-guest-agent`)

### 6.1 Wire Framing
Each message over the `vsock` stream is:
```text
[4-byte big-endian u32 length N][N bytes UTF-8 JSON]
```

### 6.2 Request / Response Enum (JSON tagged by `"type"`)

```rust
// Requests (Host -> Guest)
enum GuestRequest {
    Ping,
    DropCaches,
    ReseedRng { seed_hex: String }, // RNDADDENTROPY then RNDRESEEDCRNG ioctl (both required)
    ConfigureNet {
        ip_cidr: String,      // e.g. "172.26.0.10/16"
        gateway: String,      // e.g. "172.26.0.1"
        dns: Vec<String>,     // e.g. ["1.1.1.1", "8.8.8.8"]
        mac: Option<String>,  // match newly hotplugged NIC by MAC if provided
    },
    MountSandbox {
        task_serials: Vec<String>, // ordered bottom->top: ["task-0", "task-1", ...]
        agent_serial: String,      // "agent"
        agent_bin_dir: String,     // e.g. "/opt/agent/bin" (from AgentManifest)
        rw_serial: String,         // "rw-scratch"
        default_env: Vec<String>,  // from task + agent manifests
        default_workdir: String,   // e.g. "/testbed" or "/"
    },
    Exec {
        cmd: Vec<String>,
        env: Vec<String>,
        workdir: Option<String>,
        timeout_secs: Option<u64>,
    },
    Shutdown, // reject new execs, drain active, unmount created mounts deepest-first, sync()
}

// Responses (Guest -> Host)
enum GuestResponse {
    Ok {
        spans: Vec<GuestSpan>,
        payload: serde_json::Value,
    },
    Err {
        message: String,
    },
}
```

### 6.3 Sandbox Mount, Networking & Execution Flow
1. **Device discovery & immediate mounting:**
   - **Stage 1 (cold boot):** Scan `/sys/block/vd*/serial` on `MountSandbox`, `mkdir -p` target dirs, mount each `task-*` as `-t erofs -o ro` at `/mnt/task/<serial>`, `agent` as `-t erofs -o ro` at `/opt/agent`, and `rw-scratch` as `-t ext4` at `/mnt/rw`.
   - **Stage 3 (hotplug):** Background thread listens on `NETLINK_KOBJECT_UEVENT` (`KOBJECT_UEVENT` group `1`). Filtering on `SUBSYSTEM=block`, `ACTION=add`, and `DEVTYPE=disk` (ignoring partitions), it reads `/sys/block/<dev>/serial`, runs `mkdir -p`, and **mounts immediately** into `/mnt/task/<serial>`, `/opt/agent`, or `/mnt/rw`, recording the timestamp in a shared `MountedRegistry`. When `MountSandbox` arrives, already-mounted devices are skipped (0 ms) and any still-in-flight device is waited on with a condvar.
2. **OverlayFS, Virtual FS & Unified RPC Order (`/mnt/sandbox`):**
   - Host always invokes `MountSandbox` **before** `ConfigureNet` in both Stage 1 and Stage 3 (so `/mnt/sandbox/etc` already exists when DNS is written).
   - `MountSandbox`: creates `/mnt/rw/upper` and `/mnt/rw/work`, mounts `overlayfs` at `/mnt/sandbox` (`lowerdir=/mnt/task/task-(N-1):...:/mnt/task/task-0,upperdir=/mnt/rw/upper,workdir=/mnt/rw/work`), bind-mounts `/opt/agent` → `/mnt/sandbox/opt/agent` in two steps (`MS_BIND`, then `MS_BIND | MS_REMOUNT | MS_RDONLY`), and mounts `/sys`, `/dev` (`--rbind`, which already carries PID 1's `/dev/pts`—do **not** mount a second `devpts`), and `/dev/shm` (`tmpfs`). *(Note: `/proc` is mounted fresh inside each `Exec` child's PID namespace, not in the outer namespace!)*
   - `ConfigureNet`: brings up `lo` and the matched virtio NIC, assigns IP/prefix + default route, and writes `/etc/hosts` (`127.0.0.1 localhost`) and `/etc/resolv.conf` to both `/etc/` and `/mnt/sandbox/etc/` (**unlinking any existing symlink first**, e.g. dangling `systemd-resolved` symlinks in Ubuntu rootfs images).
3. **Command execution (`Exec`) & Centralized Reaper:**
   - **Never** call `unshare(CLONE_NEWPID)` before `fork()` on a shared/handler thread (which breaks subsequent `fork()` calls with `ENOMEM` once the first child exits), and avoid running arbitrary Rust allocations between `fork()` and `execve()` in a multi-threaded process.
   - Instead, spawn a **self-re-exec helper** (`/init --exec-child ...`, or `clone(CLONE_NEWNS | CLONE_NEWPID | SIGCHLD)`). In the self-re-exec helper:
     1. Call `unshare(CLONE_NEWNS | CLONE_NEWPID)`, then **`fork()` once** so the inner child enters the new PID namespace as PID 1. The helper enforces `timeout_secs`: on deadline expiry it sends `SIGKILL` to the inner child (which terminates the entire inner PID namespace and all descendants), reaps it, and exits with a timeout status.
     2. In the inner child: set mounts private (`MS_REC | MS_PRIVATE`), switch root to `/mnt/sandbox` via `chdir("/mnt/sandbox")` + `chroot(".")` + `chdir("/")` (optionally `mount(".", "/", NULL, MS_MOVE, NULL)` first; note `pivot_root(2)` returns `EINVAL` from `initramfs`), mount a fresh `proc` on `/proc`, merge task + agent + request `env` **first** and then prepend `agent_bin_dir` (e.g., `/opt/agent/bin`) to the resulting `PATH`, `chdir(workdir)`, and `execvp(cmd)`.
   - **Centralized `SIGCHLD` reaper (race-free):** PID 1 runs a single reaper guarded by a mutex around spawn + registration into `active_exec_pids` (so a fast-exiting child cannot be reaped and discarded before registration); registered PIDs deliver their exit status to the waiting `Exec` call, while unknown/orphaned zombie PIDs are silently reaped.
   - *(PoC scope note: Stage 1 builds task images from prepared rootfs directories; OCI tar whiteout/opaque-dir conversion and non-root `User` enforcement are deferred production extensions.)*

---

## 7. Telemetry & Audit Schema

### 7.1 Per-Operation Timing (`timings.jsonl`)
Every operation records total host wall-clock time plus fine-grained host spans (`start_ms` relative to host request start) and guest spans (`clock: "guest_monotonic"`, reporting `duration_ms` and guest-local `guest_offset_ms` so no host↔guest clock sync is required):

```json
{
  "op": "restore",
  "vm_id": "vm-01ab",
  "task": "task-py-01",
  "agent": "codex-mock",
  "total_ms": 68.4,
  "spans": [
    { "name": "stage_restore_dir",    "source": "host",  "start_ms": 0.0,  "duration_ms": 0.8 },
    { "name": "prepare_rw_disk",      "source": "host",  "start_ms": 0.8,  "duration_ms": 1.4 },
    { "name": "allocate_network",     "source": "host",  "start_ms": 2.2,  "duration_ms": 2.1 },
    { "name": "vmm_spawn",            "source": "host",  "start_ms": 4.3,  "duration_ms": 6.2 },
    { "name": "ch_vm_restore",        "source": "host",  "start_ms": 10.5, "duration_ms": 14.3 },
    { "name": "ch_vm_resume",         "source": "host",  "start_ms": 24.8, "duration_ms": 2.0 },
    { "name": "ch_hotplug_disks",     "source": "host",  "start_ms": 26.8, "duration_ms": 9.5 },
    { "name": "ch_hotplug_net",       "source": "host",  "start_ms": 36.3, "duration_ms": 4.2 },
    { "name": "vsock_connect",        "source": "host",  "start_ms": 40.5, "duration_ms": 3.1 },
    { "name": "guest_mount_devices",  "source": "guest", "guest_offset_ms": 0.0, "duration_ms": 4.6 },
    { "name": "guest_mount_overlay",  "source": "guest", "guest_offset_ms": 4.6, "duration_ms": 2.9 },
    { "name": "guest_configure_net",  "source": "guest", "guest_offset_ms": 7.5, "duration_ms": 5.8 }
  ]
}
```

### 7.2 Benchmark Report (`matrixvm bench`)
Outputs:
- **Total batch wall-clock duration** (`total_batch_ms`) and throughput (`instances_per_sec`).
- **Per-instance breakdown** (instance ID, `(task, agent)`, `total_ms`, and every function span).
- **Per-function aggregates** (`min`, `mean`, `p50`, `p95`, `max` across all instances for each span name, comparing `cold` vs `restore` when `--mode compare` is used).

### 7.3 Audit Log (`audit.jsonl`)
Append-only JSONL recording:
- `vm_created` / `vm_restored` (with `task_sha256s`, `agent_sha256`, `snapshot_name`, `ip`, `mac`)
- `vm_paused` / `vm_resumed` / `vm_snapshotted` / `vm_shutdown`
- `exec_completed` (`cmd`, `workdir`, `exit_code`, `duration_ms`)
