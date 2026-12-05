# Stage 1: Boot, Shutdown, Image Creation & Timing Telemetry

## Context
Read [../ARCHITECTURE.md](../ARCHITECTURE.md), [../DESIGN.md](../DESIGN.md), and confirm Stage 0 assets exist under `<data-dir>/assets/`.

## Goal
Implement the core Rust workspace (`matrix-core`, `matrixvmd`, `matrixvm`, `matrix-guest-agent`) supporting:
1. Creating and listing task (stacked RO EROFS) and agent (RO EROFS) images.
2. Cold-booting a Cloud Hypervisor microVM with `vmlinux.bin` + `initramfs.cpio.gz` (PID-1 `matrix-guest-agent`), full networking, stacked task EROFS layers, agent EROFS, persistent `rw.ext4`, and `virtio-vsock`.
3. Mounting and composing the sandbox rootfs inside the guest via PID-1 `matrix-guest-agent`, executing commands inside a mount+PID namespace (`chroot` / `MS_MOVE`) with `/opt/agent/bin` in `PATH`, verifying persistent writes in `rw.ext4`, and cleanly shutting down.
4. Recording and displaying total duration, per-instance duration, and per-function/per-stage timing spans + JSONL audit logs.

## Scope (Do NOT implement Pause/Resume or Snapshot/Hotplug yet)
Keep Stage 1 focused on **Image Management + Cold Boot + Exec + Shutdown + Telemetry**.

## Implementation Tasks

### 1. Cargo Workspace & `crates/matrix-core`
Create `Cargo.toml` workspace with members:
- `crates/matrix-core`
- `crates/matrixvmd`
- `crates/matrixvm`
- `crates/matrix-guest-agent`

In `matrix-core`, implement:
- **Models (`model.rs`):** `VmState` (`Starting`, `Running`, `Paused`, `Stopping`, `Stopped`, `Failed`), `VmRecord`, `TaskManifest`, `AgentManifest`, `OperationTiming`, `TimingSpan`, `AuditEvent`.
- **Cloud Hypervisor Client (`ch.rs`):** Async HTTP/1.1 over Unix domain socket (`ch.sock`) implementing `vm_create` (with `"image_type": "Raw"` on all file-backed disks!), `vm_boot`, `vm_shutdown`, `vmm_shutdown` (`PUT /api/v1/vmm.shutdown`), `vm_info`.
- **Vsock Protocol (`vsock.rs`):**
  - Framed JSON codec (`[u32 BE len][json]`).
  - `GuestRequest` (`Ping`, `MountSandbox`, `ConfigureNet`, `Exec`, `Shutdown`) and `GuestResponse`.
  - Host client connecting to `vsock.sock`, performing Cloud Hypervisor handshake (`CONNECT 5000\n` → `OK <port>\n`), with retry backoff while guest boots.
- **Storage (`storage.rs`):**
  - `create_erofs(src_dir, dst_path)` invoking `mkfs.erofs` + computing SHA-256.
  - `create_rw_disk(template_rw, dst_path)` cloning sparse `template-rw.ext4` (use `cp --sparse=always --reflink=auto` or Rust sparse copy).
  - Read/write `TaskManifest` (supporting 1..N `layers`) and `AgentManifest`.
- **Networking (`net.rs`):**
  - Allocate unique IP from `172.26.0.0/16` + deterministic unicast MAC.
  - Create TAP `mtap-<short_id>`, set UP, attach to `matrixbr0`, enable bridge port isolation (`bridge link set dev mtap-<short_id> isolated on`), and tear down cleanly on shutdown.
- **Telemetry & Audit (`telemetry.rs`):**
  - `SpanRecorder` tracking monotonic wall-clock spans (`start_ms`, `duration_ms`, `source: Host | Guest`) and producing `OperationTiming`.
  - Append-only JSONL writer for `audit.jsonl` and `timings.jsonl`.

### 2. Guest Agent (`crates/matrix-guest-agent` — PID 1 in `initramfs`)
- Compiled statically for `x86_64-unknown-linux-musl` (`cargo build --release --target x86_64-unknown-linux-musl -p matrix-guest-agent`) and packed into `<data-dir>/assets/initramfs.cpio.gz` via `scripts/build-initramfs.sh`.
- Runs directly as **PID 1 (`/init`)**:
  - On startup, mounts `proc` on `/proc`, `sysfs` on `/sys`, `devtmpfs` on `/dev`, creates `/dev/pts` (`devpts`), symlinks `/dev/fd -> /proc/self/fd` and `/dev/std{in,out,err} -> /proc/self/fd/{0,1,2}`, and creates `/mnt/task`, `/mnt/rw`, `/mnt/sandbox`, `/opt/agent`.
  - Runs a **centralized `SIGCHLD` reaper** with a mutex protecting spawn + registration in `active_exec_pids` (delivering exit statuses to the waiting `Exec` call without discarding fast-exiting children, and silently reaping orphaned zombies).
  - Never exits or panics out of PID 1 (catches panics in RPC handlers; handles `Shutdown` cleanly).
- Binds `AF_VSOCK` (`VMADDR_CID_ANY`, port `5000`) and handles connections in a loop.
- Implements:
  - `Ping`: returns monotonic uptime.
  - `MountSandbox`:
    - Discovers block devices by reading `/sys/block/vd*/serial` (`task-0..N`, `agent`, `rw-scratch`), runs `mkdir -p` for mountpoints.
    - Mounts each `task-*` (`erofs`, `MS_RDONLY`) at `/mnt/task/<serial>`.
    - Mounts `agent` (`erofs`, `MS_RDONLY`) at `/opt/agent`.
    - Mounts `rw-scratch` (`ext4`) at `/mnt/rw`, creates `/mnt/rw/upper` and `/mnt/rw/work`.
    - Mounts `overlayfs` at `/mnt/sandbox` (`lowerdir` ordered top-to-bottom: `task-(N-1):...:task-0`, `upperdir=/mnt/rw/upper`, `workdir=/mnt/rw/work`).
    - Bind-mounts `/opt/agent` → `/mnt/sandbox/opt/agent` (`MS_BIND`) and remounts it read-only (`MS_BIND | MS_REMOUNT | MS_RDONLY`).
    - Mounts `/sys`, `/dev` (`--rbind`, which already carries PID 1's `/dev/pts`—do **not** mount a second `devpts`), and `/dev/shm` (`tmpfs`). *(Do NOT mount `/proc` here—mount fresh `proc` inside each `Exec` child's PID namespace!)*
    - Returns guest-side timing spans (`guest_mount_devices`, `guest_mount_overlay`, `guest_mount_virtfs`).
  - `ConfigureNet`: brings up `lo` and the virtio NIC (matched by MAC or first non-`lo` interface in `/sys/class/net`), configures IP/prefix & default gateway directly via netlink (e.g., `rtnetlink` crate or netlink/ioctl syscalls—no external `iproute2` binary required!), and writes `/etc/hosts` and `/etc/resolv.conf` to both `/etc/` and `/mnt/sandbox/etc/` (**unlinking any existing symlink first**).
  - `Exec`:
    - Spawns via a **self-re-exec helper** (`/init --exec-child ...`) or `clone(CLONE_NEWNS | CLONE_NEWPID | SIGCHLD)` so the parent thread's namespaces are never mutated (`ENOMEM` bug) and no Rust allocations run between `fork()` and `execve()`.
    - In the self-re-exec helper: calls `unshare(CLONE_NEWNS | CLONE_NEWPID)` and **`fork()`s once** so the inner child enters the new PID namespace as PID 1, and enforces `timeout_secs` by sending `SIGKILL` to the inner child (killing the entire inner PID namespace and descendants) and reaping it before returning timeout; inside the inner child, sets mounts private (`MS_REC | MS_PRIVATE`), switches root via `chdir("/mnt/sandbox")` + `chroot(".")` + `chdir("/")` (optionally `MS_MOVE` onto `/`), mounts a **fresh `proc` on `/proc`**, merges task + agent + request `env` **first** and then prepends `agent_bin_dir` (from `MountSandbox`) to the resulting `PATH`, sets `workdir`, and returns `{ exit_code, stdout, stderr, duration_ms }`.
  - `Shutdown`: stops accepting new `Exec`s, drains active ones, unmounts **only the mounts actually created** from deepest to shallowest (`/mnt/sandbox/opt/agent`, `/mnt/sandbox/dev/shm`, `/mnt/sandbox/dev/pts`, `/mnt/sandbox/dev`, `/mnt/sandbox/sys`, `/mnt/sandbox`, `/mnt/rw`), and calls `sync()` (no-op + `sync()` for a diskless `--template` VM).

### 3. Daemon (`crates/matrixvmd`)
- HTTP/JSON server listening on Unix socket (`--socket`, default `/run/matrix-vm/matrixvmd.sock`) with `--data-dir` (default `/var/lib/matrix-vm`) and `--ch-bin`.
- Implements endpoints from `docs/DESIGN.md` for:
  - `POST /v1/images/tasks`, `POST /v1/images/agents`, `GET /v1/images`
  - `POST /v1/vms/boot`:
    - Atomically creates `vms/<id>/` (returning `409 Conflict` if it already exists), persists `vm.json` as `Starting` before resource allocation, writes VMM PID on spawn, and rolls back only resources owned by this request on error.
    - Supports `--template` mode: boots `vmlinux.bin` + `initramfs.cpio.gz` + `vsock` **only** (skips network allocation, `rw.ext4`, `MountSandbox`, and `ConfigureNet`; rejects `exec` on template VMs).
    - Normal mode attaches disks with `"image_type": "Raw"` and invokes `MountSandbox` **before** `ConfigureNet` (matching Stage 3 order).
  - `POST /v1/vms/{id}/exec` (rejects template VMs)
  - `POST /v1/vms/{id}/shutdown`: sends `GuestRequest::Shutdown` over `vsock` (flushing & unmounting `rw.ext4`), then calls `PUT /api/v1/vm.shutdown` followed by `PUT /api/v1/vmm.shutdown`, waits for VMM exit (`SIGKILL` fallback on timeout), and cleans up TAP.
  - `GET /v1/vms`, `GET /v1/vms/{id}`
- On daemon startup: acquires exclusive `flock` on `<data-dir>/matrixvmd.lock`, removes stale `matrixvmd.sock`, reconstructs active IP/TAP reservations from live `Running`/`Paused` VMs (verified via `ch.sock` `vm.info`), cleans up any VM left in `Starting`/`Stopping` via `vms/<id>/ch.sock` `vmm.shutdown` or by matching `/proc/*/cmdline` for the exact `vms/<id>/ch.sock` argument before `SIGKILL`, and cleans up dead-PID VMs and orphaned `mtap-*` interfaces.
- Captures per-function spans during `boot`:
  `prepare_rw_disk`, `allocate_network`, `vmm_spawn`, `ch_vm_create`, `ch_vm_boot`, `vsock_connect`, `guest_mount_sandbox`, `guest_configure_net` (plus nested guest spans).
- Captures per-function spans during `shutdown`:
  `guest_shutdown_sync`, `ch_vm_shutdown`, `ch_vmm_shutdown`, `vmm_exit_wait`, `cleanup_network`.

### 4. CLI (`crates/matrixvm`)
Implement:
- `matrixvm image create-task <name> --from-dir <dir> [--base-layer <erofs>...] [--env K=V]... [--workdir <dir>]`
- `matrixvm image create-agent <name> --from-dir <dir> [--bin-dir /opt/agent/bin] [--env K=V]...`
- `matrixvm image list`
- `matrixvm boot --task <name> --agent <name> [--vcpus 2] [--mem-mib 1024] [--name <id>]`
- `matrixvm boot --template [--vcpus 2] [--mem-mib 1024] [--name <id>]`
- `matrixvm exec <vm-id> [--workdir <dir>] [--env K=V]... -- <cmd...>`
- `matrixvm shutdown <vm-id>`
- `matrixvm list` / `matrixvm status <vm-id> [--timings]`

Print a readable summary table showing total duration and per-function span breakdown (and support `--json`).

## Acceptance Criteria
- [ ] `cargo build --workspace` succeeds cleanly.
- [ ] `matrixvm image create-task` builds both a single-layer task EROFS and a 2-layer stacked task EROFS; `matrixvm image create-agent` builds a mock agent EROFS.
- [ ] `matrixvm boot --task <t> --agent <a>` boots a VM, prints total + per-function timing breakdown, and transitions state to `Running`.
- [ ] `matrixvm exec <id> -- which <agent-bin>` resolves `<agent_bin_dir>/<agent-bin>`, running multiple consecutive `exec` calls succeeds (verifying no `ENOMEM` / `ECHILD` bugs and `/proc` shows only sandbox PIDs), and running the mock agent succeeds inside the task rootfs.
- [ ] Writing to `/opt/agent` fails with read-only filesystem (`EROFS`).
- [ ] Writing to the task workspace succeeds and **persists** inside `vms/<id>/rw.ext4` on the host after `matrixvm shutdown <id>` (verified by inspecting `rw.ext4` via `debugfs` or re-mounting).
- [ ] Outbound network access from inside the sandbox works (e.g., `ping` gateway `172.26.0.1` and DNS/HTTP check).
- [ ] `vms/<id>/audit.jsonl` and `vms/<id>/timings.jsonl` contain valid structured records with artifact SHA-256 digests.
- [ ] `matrixvm shutdown <id>` terminates Cloud Hypervisor cleanly and removes `mtap-<short_id>`.
