# Stage 3: Template Snapshot, Restore + PCI Hotplug & Matrix Benchmark

## Context
Read [../ARCHITECTURE.md](../ARCHITECTURE.md), [../DECISIONS.md](../DECISIONS.md), and [../DESIGN.md](../DESIGN.md). Ensure Stage 1 and Stage 2 acceptance criteria pass before starting.

## Goal
Implement the fast matrix launch path:
1. Snapshot a booted template VM (`S0`: `vmlinux.bin` + `initramfs.cpio.gz` with PID-1 `matrix-guest-agent` + `vsock`, **no** task/agent/rw disks and **no** NIC).
2. Restore new sandbox VMs concurrently from `S0` with zero-copy CoW memory and **runtime PCI hotplug** (`vm.add-disk` for stacked task EROFS layers, agent EROFS, persistent `rw.ext4`; `vm.add-net` for unique TAP/MAC).
3. Add a `NETLINK_KOBJECT_UEVENT` watcher in `matrix-guest-agent` so hotplugged block devices are mounted immediately upon kernel notification, followed by `overlayfs` composition, NIC configuration, and RNG reseeding.
4. Implement `matrixvm bench` to benchmark a matrix of tasks × agents comparing **cold boot** vs. **snapshot restore + hotplug**, reporting total duration, per-instance duration, and per-function aggregates.

## Implementation Tasks

### 1. `matrix-core` (`ch.rs` & `vsock.rs`)
Add Cloud Hypervisor REST methods:
- `vm_snapshot(dest_dir)` → `PUT /api/v1/vm.snapshot` (`destination_url: "file://<dest_dir>"`)
- `vm_restore(staged_dir)` → `PUT /api/v1/vm.restore` (`source_url: "file://<staged_dir>"`, **`memory_restore_mode: "CopyOnWrite"`**, `prefault: false`) — note: omitting `memory_restore_mode` in Cloud Hypervisor `v55.0` defaults to eager `"Copy"`!
- `vm_add_disk(disk_config)` → `PUT /api/v1/vm.add-disk` (`{ path, image_type: "Raw", readonly, direct: false, serial }`) — `"image_type": "Raw"` is required in `v55.0`!
- `vm_add_net(net_config)` → `PUT /api/v1/vm.add-net` (`{ tap, mac }`)

Add `GuestRequest` variants:
- `DropCaches`
- `ReseedRng { seed_hex: String }`

### 2. Guest Agent Hotplug Watcher (`crates/matrix-guest-agent`)
- Spawn a background thread on startup listening on `NETLINK_KOBJECT_UEVENT` (protocol `15`, multicast group `1`).
- On `ACTION=add`, `SUBSYSTEM=block`, and `DEVTYPE=disk` (ignoring partitions) for `vd*`:
  - Read `/sys/block/<dev>/serial`, claim `serial -> Mounting` under the shared `MountedMap` mutex (skipping if already `Mounting`/`Mounted` so the netlink watcher and fallback `/sys/block` scan never double-mount the same serial), and run `mkdir -p` for the target mountpoint.
  - Immediately mount:
    - `task-*` → `mount -t erofs -o ro /dev/<dev> /mnt/task/<serial>`
    - `agent` → `mount -t erofs -o ro /dev/<dev> /opt/agent`
    - `rw-scratch` → `mount -t ext4 /dev/<dev> /mnt/rw`
  - Update `MountedMap` with `Mounted { mount_start_ms, mount_duration_ms }` (or `Failed(err)`) and notify waiters on the `Condvar`. On netlink `ENOBUFS` overflow, rescan `/sys/block` for any unclaimed serials.
- Update `MountSandbox` handler:
  - Wait (with timeout, e.g., 5s) on the condvar until all requested `task_serials`, `agent_serial`, and `rw_serial` reach `Mounted` in `MountedMap` (running the same lock-claimed `/sys/block` scan once first to handle cold-boot or pre-attached devices).
  - Assemble `overlayfs`, RO `/opt/agent` bind-mount, and virtual FS mounts, returning both the uevent auto-mount timings and overlayfs mount timings!
- Implement `DropCaches` (`sync` + write `"3"` to `/proc/sys/vm/drop_caches`) and `ReseedRng`: first mix the 32-byte host seed via **`RNDADDENTROPY`**, then force immediate CRNG reseed via **`RNDRESEEDCRNG`** (both ioctls must succeed before returning `Ok`).
- Ensure `ConfigureNet` detects the newly hotplugged NIC by MAC (waiting briefly via `/sys/class/net/*/address` or netlink `SUBSYSTEM=net` if needed) and brings it up with IP + default route + DNS.
- Rebuild the static `musl` `matrix-guest-agent` and repack `<data-dir>/assets/initramfs.cpio.gz` via `scripts/build-initramfs.sh`.

### 3. Daemon Snapshot & Restore (`crates/matrixvmd`)
- **`POST /v1/vms/{id}/snapshot` (`{ name }`):**
  - Reject with `409 Conflict` if `<data-dir>/snapshots/<name>` already exists (snapshots are immutable once published).
  - If VM is `Running`, call `DropCaches` over `vsock`, then `vm_pause`, and **update `vm.json` to `Paused` + append `vm_paused` to `audit.jsonl`**.
  - Stage under `<data-dir>/snapshots/.tmp-<name>-<rand>/`: `mkdir -p <tmp>/ch/`, call `vm_snapshot` into `<tmp>/ch/`, write `<tmp>/meta.json` (recording snapshot name, `snapshot_sha256`, `kernel_sha256`, `initramfs_sha256`, `is_template`, `created_at`), then atomically publish via `rename()` to `<data-dir>/snapshots/<name>` (fail with `409` if destination exists, and remove `<tmp>` on any error so failed attempts never block retries).
  - Record spans (`guest_drop_caches`, `ch_vm_pause`, `ch_vm_snapshot`) and audit event `vm_snapshotted`.
- **`POST /v1/vms/restore` (`{ id?, snapshot, task, agent }`):**
  0. **Validate & reserve:** Reject with `400/409` if `meta.is_template == false` or saved `config.json` contains any `disks` or `net`. Atomically create `vms/<id>/` (returning `409 Conflict` if it already exists), persist `vms/<id>/vm.json` as `Starting` (recording `snapshot` + `snapshot_sha256`) *before* allocating resources, record the VMM PID immediately on spawn, and roll back only resources owned by this request on failure!
  1. `stage_restore_dir`: create `vms/<id>/restore/`, symlink `state.json` & `memory-ranges` from `snapshots/<snap>/ch/`, copy `config.json` rewriting `vsock.socket` → `vms/<id>/vsock.sock` and `serial.file` → `vms/<id>/serial.log`.
  2. `prepare_rw_disk`: clone sparse `template-rw.ext4` → `vms/<id>/rw.ext4`.
  3. `allocate_network`: allocate unique IP/MAC + create TAP `mtap-<short_id>` on `matrixbr0`.
  4. `vmm_spawn`: spawn `cloud-hypervisor --api-socket vms/<id>/ch.sock`.
  5. `ch_vm_restore`: `PUT /api/v1/vm.restore` (`memory_restore_mode: "CopyOnWrite"`, `prefault: false`).
  6. `ch_vm_resume`: `PUT /api/v1/vm.resume`.
  7. `ch_hotplug_disks`: call `vm_add_disk` (`image_type: "Raw"`) for each task EROFS layer (`task-0..N`), `agent` EROFS, and `rw.ext4` (`rw-scratch`).
  8. `ch_hotplug_net`: call `vm_add_net` with the new TAP + MAC.
  9. `vsock_connect`: open fresh `vsock` connection to `vms/<id>/vsock.sock`.
  10. `guest_reseed_rng` + `guest_mount_sandbox` + `guest_configure_net` (unified order: `MountSandbox` before `ConfigureNet`; merge guest timing spans into `OperationTiming`).
  11. Mark VM `Running`, persist `vm.json`, write `audit.jsonl` and `timings.jsonl`.

### 4. CLI & Matrix Benchmark (`crates/matrixvm`)
- Add `matrixvm snapshot <vm-id> --name <snap-name>`
- Add `matrixvm restore --snapshot <snap-name> --task <name> --agent <name> [--name <id>]`
- Add `matrixvm bench --mode <cold|restore|compare> --tasks <t1,t2,...> --agents <a1,a2,...> [--snapshot <snap-name>] [--concurrency 4] [--cmd "<verify cmd>"] [--json]`:
  - Launches all `tasks × agents` combinations with bounded concurrency (`--concurrency`).
  - Optionally runs `--cmd` via `exec` on each sandbox to prove readiness, then shuts each VM down cleanly.
  - Reports:
    1. **Request-to-ready launch metrics** (separate from exec/shutdown!) AND **full batch wall-clock duration** + throughput (VMs/sec)
    2. **Per-instance duration table** (VM ID, task, agent, launch ms, exec ms, shutdown ms, key stages)
    3. **Per-function latency summary** (`min`, `mean`, `p50`, `p95`, `max` for every host and guest span)
    4. When `--mode compare`, prints a side-by-side comparison of `cold` vs `restore` under matching cache conditions and reports the measured speedup objectively.

## Acceptance Criteria
- [ ] `matrixvm boot --template` → `matrixvm snapshot <id> --name base-s0` creates an immutable template snapshot (and rejects overwriting `base-s0` or restoring a non-template snapshot).
- [ ] `matrixvm restore --snapshot base-s0 --task <t> --agent <a>` launches a ready sandbox via PCI hotplug; guest netlink watcher automatically mounts hotplugged disks without manual intervention.
- [ ] Launching **4+ restored VMs concurrently** from the same `base-s0` snapshot succeeds with:
  - Verified CoW file-backed memory mapping (`memory-ranges` mapped `MAP_PRIVATE` / shared pages in `/proc/<vmm-pid>/smaps`)
  - No shared root-disk corruption (zero base disk attached—booted from `initramfs`)
  - Distinct non-colliding IPs/MACs, working outbound networking in every clone, and peer-to-peer traffic blocked between clones
  - Distinct persistent `rw.ext4` files on the host (writes in clone A do not appear in clone B)
  - Distinct CRNG output after `ReseedRng`
- [ ] `matrixvm bench --mode compare --tasks t1,t2 --agents a1,a2 --snapshot base-s0 --concurrency 2` completes with 0 failures, shuts down all VMs cleanly (no leaked processes/TAPs), and reports request-to-ready launch latency, full batch duration, per-instance duration, and per-function breakdown comparing `cold` vs `restore`.
- [ ] Update root `README.md` with quickstart commands and sample benchmark output measured on this host.
