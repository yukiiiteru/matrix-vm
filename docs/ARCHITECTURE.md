# Matrix-VM Architecture

## 1. Problem & Goal

Long-running AI agent runtime infrastructure must run, govern, and record agents in isolated microVMs. In matrix workloads, **$T$ task images** (e.g., 1,000 SWE-bench / evaluation environments) must each run with **$A$ agent harnesses** (e.g., 10 agents such as Codex, Claude Code, OpenHands), producing **$T \times A = 10{,}000$ ready sandboxes**.

Two naive approaches fail at scale:
- **Pre-baking $T \times A$ images/snapshots:** Storage, build time, and cache invalidation scale quadratically ($O(T \times A)$). Updating one agent harness invalidates 1,000 images.
- **Loading/installing the agent layer at sandbox start:** Causes high startup latency, heavy I/O amplification, network dependency on package registries, and redundant work on every launch.

**Architectural goal:** Reduce stored artifacts and build complexity to **$O(T + A)$** (plus **$O(1)$** universal base VM template) while launching any `(task, agent)` combination as a ready, isolated, network-capable, persistent microVM sandbox in milliseconds to low hundreds of milliseconds.

---

## 2. Core Architectural Principles

1. **Decoupled Immutable Layers ($O(T + A)$):** Task environments and agent harnesses are built and stored independently as content-addressed, read-only **EROFS** block images.
2. **Rootfs-Only Task Model with Stacked Layers:** Every task is a root filesystem composed of $1..N$ stacked read-only EROFS layers (supporting both standalone single-layer task images and multi-layer OCI hierarchies like SWE-bench's `base` + `env` + `instance`).
3. **Persistent Per-Sandbox Writable Delta:** Every sandbox instance gets a dedicated writable block disk (`rw.ext4`) backing an `overlayfs` upper layer. Task changes persist on the host across shutdown, inspection, and auditing.
4. **Universal Base Template Snapshot + Runtime PCI Hotplug:** Rather than cold-booting Linux per sandbox or maintaining $T \times A$ VM snapshots, a single booted template microVM (minimal kernel + `initramfs` with guest agent as PID 1) is snapshotted once. New sandboxes restore from this template with copy-on-write (CoW) memory and dynamically hotplug their task EROFS layers, agent EROFS, persistent RW disk, and network interface.
5. **Hermetic Agent Injection:** Each agent harness is packaged with its own private runtime/libraries inside `/opt/agent` (mounted read-only inside the task rootfs), avoiding OS/glibc/Node.js/Python conflicts with arbitrary task distros.
6. **Observability & Audit First:** Every artifact is content-addressed (SHA-256), and every lifecycle operation records structured audit events and fine-grained timing breakdowns (total batch time, per-instance time, and per-function/stage latency).

---

## 3. High-Level System Architecture

```mermaid
flowchart TB
    CLI["CLI Client (matrixvm)"] -->|HTTP/JSON over UDS| Daemon["Control Plane Daemon (matrixvmd)"]

    subgraph Host["Host Control Plane & Storage"]
        Daemon --> ImageStore["Artifact Store (Content-Addressed)<br/>- vmlinux + initramfs (O(1))<br/>- template snapshot S0 (O(1))<br/>- task layers *.erofs (O(T))<br/>- agent images *.erofs (O(A))"]
        Daemon --> InstanceStore["Per-VM State<br/>- rw.ext4 (persistent RW)<br/>- restore staging dir<br/>- audit.jsonl & timings"]
        Daemon --> NetMgr["Host Networking<br/>Bridge + NAT + TAP Pool"]
    end

    Daemon -->|VMM REST API over UDS| VMM["Cloud Hypervisor (per-VM process)"]
    Daemon -->|virtio-vsock over UDS| GuestAgent

    subgraph Guest["MicroVM Guest (KVM Hardware Boundary)"]
        GuestAgent["Guest Agent (PID 1 in initramfs)<br/>- Netlink uevent watcher<br/>- vsock RPC server<br/>- Mount, NIC & zombie reaper"]
        GuestAgent --> Sandbox["Task Sandbox (mount+PID ns / chroot)<br/>/ = overlayfs(lower=task EROFS stack, upper=rw.ext4)<br/>/opt/agent = RO bind-mount (agent EROFS)<br/>/proc, /sys, /dev, /dev/shm, lo, eth0"]
    end

    VMM -.->|virtio-blk-pci RO/RW| Guest
    VMM -.->|virtio-net-pci TAP| Guest
```

---

## 4. Storage & Filesystem Composition

### 4.1 Artifact Complexity

| Artifact | Mutability | Cardinality | Purpose |
|---|---|---|---|
| Guest Kernel + Minimal `initramfs` | Immutable | $O(1)$ | Boots Linux and runs guest agent directly as PID 1 (no base OS disk needed). |
| Template Snapshot (`S0`) | Read-only | $O(1)$ | Captured state of booted minimal kernel + PID-1 guest agent ready for hotplug. |
| Task Layers (`task-*.erofs`) | Read-only | $O(T)$ (or shared OCI layers) | Rootfs layers of tasks (e.g., SWE-bench `base`, `env`, `instance` or standalone rootfs). |
| Agent Images (`agent-*.erofs`) | Read-only | $O(A)$ | Self-contained agent harnesses (`codex`, `claude-code`, Python/Node harnesses). |
| Sandbox Delta (`rw.ext4`) | Read-write | 1 per VM instance | Persistent `overlayfs` `upperdir`/`workdir` holding all agent/task edits. |

### 4.2 Guest Mount Topology

Inside the microVM, devices are identified deterministically via their `virtio-blk-pci` `serial` attribute (`/sys/block/vdX/serial`):

| `virtio-blk-pci` Serial | Host Backing File | Mode | Guest Mountpoint |
|---|---|---|---|
| `task-0` .. `task-(N-1)` | `layer_0.erofs` .. `layer_{N-1}.erofs` | RO | `/mnt/task/task-0` .. `/mnt/task/task-(N-1)` |
| `agent` | `<agent>.erofs` | RO | `/opt/agent` |
| `rw-scratch` | `vms/<id>/rw.ext4` | RW | `/mnt/rw` (contains `/mnt/rw/upper` and `/mnt/rw/work`) |

The guest agent composes the sandbox root filesystem at `/mnt/sandbox`:

```text
mount -t overlay overlay \
  -o lowerdir=/mnt/task/task-(N-1):...:/mnt/task/task-0,upperdir=/mnt/rw/upper,workdir=/mnt/rw/work \
  /mnt/sandbox

# Virtual filesystems & runtime mounts inside sandbox
mount --bind /opt/agent /mnt/sandbox/opt/agent
mount -o remount,bind,ro /mnt/sandbox/opt/agent
mount -t sysfs sysfs /mnt/sandbox/sys
mount --rbind /dev /mnt/sandbox/dev             # carries /dev/pts from PID 1
mount -t tmpfs tmpfs /mnt/sandbox/dev/shm
# /proc is mounted fresh inside each Exec child's PID namespace
```

### 4.3 Host Page Cache & Memory Sharing

- **Disk sharing:** All RO EROFS files (`task-*.erofs`, `agent-*.erofs`) are attached with host page-cache enabled (`direct = false`). When 50 microVMs run the same agent or share a SWE-bench `env` layer, the host kernel serves hot blocks directly from shared host page cache.
- **Memory sharing:** Template snapshot restoration maps `memory-ranges` via host CoW (`MAP_PRIVATE`, lazy demand paging). Unmodified guest kernel and initramfs pages are shared across all restored VMs; physical RAM is allocated only for pages dirtied by each sandbox.

---

## 5. VM Lifecycle & Two Launch Paths

The control plane manages a strict per-VM state machine:

```mermaid
stateDiagram-v2
    [*] --> Starting: boot / restore
    Starting --> Running: guest ready & mounted
    Starting --> Failed: error
    Running --> Paused: pause
    Paused --> Running: resume
    Paused --> Paused: snapshot (creates artifact)
    Running --> Stopping: shutdown
    Paused --> Stopping: shutdown
    Stopping --> Stopped: VMM exited & resources cleaned
    Failed --> Stopped: cleanup
```

### 5.1 Path A: Direct Cold Boot (Baseline & Template Creation)
1. Control plane allocates VM ID, TAP interface + IP/MAC, and creates sparse `rw.ext4`.
2. Launches VMM process and configures kernel, `initramfs`, `vsock`, TAP `virtio-net-pci`, and attached `virtio-blk-pci` devices (task EROFS layers, agent EROFS, `rw.ext4`).
3. Boots VM; kernel executes the guest agent directly as PID 1 (`/init`).
4. Host connects over `virtio-vsock`, instructs guest agent to mount/verify the sandbox rootfs, configures networking, and marks the VM `Running`.

### 5.2 Path B: Template Snapshot Restore + Runtime Hotplug (Fast Matrix Path)

```mermaid
sequenceDiagram
    participant Daemon as Control Plane
    participant VMM as Cloud Hypervisor
    participant Guest as Guest Agent (PID 1)

    Note over Daemon,Guest: One-time Template Creation
    Daemon->>VMM: Cold boot kernel + initramfs + vsock (NO task/agent/rw/net)
    VMM->>Guest: Boot kernel + guest-agent (PID 1)
    Daemon->>Guest: Wait Ready + Drop caches
    Daemon->>VMM: Pause -> Snapshot (S0)

    Note over Daemon,Guest: Fast Per-Sandbox Launch (repeated 10,000x)
    Daemon->>Daemon: Stage per-VM restore dir (symlink S0 memory/state, rewrite vsock path)
    Daemon->>Daemon: Allocate TAP + IP/MAC & create sparse rw.ext4
    Daemon->>VMM: Spawn VMM & Restore(S0) [starts Paused]
    Daemon->>VMM: Resume
    par Hotplug Devices
        Daemon->>VMM: add-disk (task-0..N RO EROFS, agent RO EROFS, rw-scratch ext4)
        Daemon->>VMM: add-net (TAP + unique MAC)
    end
    VMM-->>Guest: ACPI PCI hotplug IRQ -> kernel uevents
    Guest->>Guest: Netlink watcher detects vdX by serial -> mount EROFS/ext4 immediately
    Daemon->>Guest: vsock ReseedRng + MountSandbox + ConfigureNet
    Guest->>Guest: Reseed CRNG + assemble overlayfs + RO /opt/agent + configure NIC
    Guest-->>Daemon: SandboxReady (with guest-side stage timestamps)
```

### 5.3 Snapshot Graph Model (Extensibility)
Although the PoC focuses on a single universal template `S0`, snapshots are stored as content-addressed graph nodes:
- **Tier 0 (`S0`):** Universal booted base OS ($O(1)$) — zero task/agent/net state.
- **Tier 1 (Optional future cache):** Warm task snapshot `S(task_i)` or warm pair snapshot `S(task_i, agent_j)` with its corresponding CoW disk copy of `rw.ext4`, allowing fast branching/replay for multi-rollout agent evaluation.

---

## 6. Networking Architecture

Sandboxes require full outbound network access by default (e.g., agents calling LLM APIs) plus host↔VM reachability:

- **Host fabric:** A host bridge (e.g., `matrixbr0`, `172.26.0.1/16`) with IP forwarding and `MASQUERADE` NAT rules.
- **Per-VM isolation:** Control plane allocates a unique `/16` IP address, deterministic MAC address, and host TAP device (`mtap-<short_id>`) attached to `matrixbr0` with Linux bridge port isolation enabled (`bridge link set dev mtap-<short_id> isolated on`) plus host `FORWARD` drop for `matrixbr0 -> matrixbr0` (with outbound forwarding scoped to the host uplink), blocking both direct L2 and host-routed L3 peer-to-peer traffic between concurrent sandboxes while preserving gateway and outbound internet access.
- **No snapshot IP/MAC collisions:** Because `S0` is snapshotted with **no NIC attached**, each restored VM receives a brand-new `virtio-net-pci` device via PCI hotplug (`vm.add-net`) and has its IP, default gateway, and `/etc/resolv.conf` applied by the guest agent—eliminating duplicate IP/MAC issues across concurrent clones.
- **Loopback:** The guest brings up `lo` (`127.0.0.1`) and populates `/etc/hosts` so test suites binding localhost ports work reliably.

---

## 7. Sandbox Execution & Hermetic Agent Packaging

### 7.1 Container-Grade Execution Without `dockerd`
To faithfully run OCI/SWE-bench task images inside the microVM without running a Docker daemon:
- **OCI metadata preservation:** Image import extracts `Env`, `WorkingDir`, and (for full OCI imports) `User` into a small manifest (`manifest.json`) stored alongside the task EROFS. *(The PoC builds from prepared rootfs directories; OCI tar whiteout/opaque-dir conversion and non-root `User` enforcement are straightforward production extensions.)*
- **Execution boundary:** Commands run inside a new mount + PID namespace (`clone` / self-re-exec helper + `chroot` / `MS_MOVE`) rooted at `/mnt/sandbox`, mounting a fresh `/proc` inside the child PID namespace, with `/opt/agent/bin` (or manifest `bin_dir`) prepended to `PATH` and task `Env`/`WorkingDir` applied.
- **Virtual FS completeness:** `/sys`, `/dev`, `/dev/pts`, `/dev/fd` (+ `/dev/std{in,out,err}`), `/dev/shm` (`tmpfs`, required by Python `multiprocessing`/`pytest`), and per-namespace `/proc` are mounted before running commands.

### 7.2 Hermetic Agent Harness Images
Agent harnesses must work across heterogeneous task distros (Ubuntu 18.04–24.04, Debian, Alpine):
- **Native static binaries** (e.g., Rust `codex-musl`, standalone Claude Code `musl` build) place binaries directly in `/opt/agent/bin`.
- **Runtime-dependent harnesses** (Node.js or Python agents) bundle their own private runtime (`/opt/agent/runtime/node` or relocatable `python-build-standalone` venv) and wrapper scripts inside `agent.erofs` rather than relying on the task image's runtime. For glibc-linked runtimes to run on musl/Alpine task distros, either use static builds or invoke the binary through its bundled ELF loader (`ld-linux` + `--library-path` / `patchelf`).
- **TLS certificates:** Bundling `ca-certificates.crt` in `/opt/agent/etc/ssl/` (referenced via `SSL_CERT_FILE`) guarantees outbound HTTPS calls work even in minimal task images.

---

## 8. Governance, Audit & Telemetry

### 8.1 Governance & Audit Trail
- **Immutability:** Agent harness code (`/opt/agent`) and task base layers are read-only at both the VMM block layer and guest mount layer, preventing agents from tampering with harness logic or audit instrumentation.
- **Provenance:** Every VM record binds the instance to exact SHA-256 digests of `(kernel, initramfs, template_snapshot, task_layers[], agent_image)`.
- **Audit log:** Control plane appends structured JSONL events for every lifecycle state change, device attachment, and executed command (timestamp, command, exit code, stdout/stderr summary, duration).
- **Host-side network enforcement (future production extension):** Because all VM traffic traverses per-VM TAP devices on the host, domain allowlists, LLM proxy injection, and egress policies can be enforced out-of-guest on the host without trusting guest code.

### 8.2 Multi-Level Timing Telemetry
To evaluate performance rigorously across cold boot and snapshot+hotplug paths, timing spans are captured at three granularities:
1. **Total batch duration:** Wall-clock time to launch $K$ matrix combinations at concurrency $C$, with throughput (sandboxes/sec) and p50/p95/p99 latency.
2. **Per-instance duration:** End-to-end time from request receipt to `SandboxReady`.
3. **Per-function / per-stage breakdown:** Individual timings for `prepare_rw_disk`, `allocate_network`, `vmm_spawn`, `ch_vm_create` / `ch_vm_restore`, `ch_vm_boot` / `ch_vm_resume`, `ch_hotplug_disks`, `ch_hotplug_net`, `vsock_connect`, `guest_mount_devices`, `guest_mount_overlay`, `guest_configure_net`, plus lifecycle ops (`pause`, `resume`, `snapshot`, `shutdown`). Request-to-ready launch latency is reported separately from full batch loops that include command execution and shutdown.
