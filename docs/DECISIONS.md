# Architecture Decision Records (ADRs)

This document explains **why** each architectural choice was selected over the main alternatives.

---

## ADR-01: Cloud Hypervisor vs. Firecracker

**Decision:** Use **Cloud Hypervisor** as the VMM.

| Criterion | Cloud Hypervisor (Chosen) | Firecracker |
|---|---|---|
| Runtime `virtio-blk-pci` hotplug | **Yes** (`PUT /api/v1/vm.add-disk`) | **No** (uses `virtio-mmio`, fixed device slots) |
| Runtime `virtio-net-pci` hotplug | **Yes** (`PUT /api/v1/vm.add-net`) | **No** |
| Lifecycle APIs (`boot`, `shutdown`, `pause`, `resume`, `snapshot`, `restore`) | **Yes** | **Yes** |
| `virtio-vsock` | **Yes** | **Yes** |
| Snapshot memory sharing | `MAP_PRIVATE` CoW + optional on-demand/prefault | `MAP_PRIVATE` CoW + UFFD |

**Why:** Runtime PCI hotplug (`vm.add-disk` + `vm.add-net`) lets a single universal template snapshot attach an arbitrary number of stacked task EROFS layers, an agent EROFS, a persistent RW disk, and a fresh non-colliding NIC *after* restore—with native Linux kernel uevents and zero stale-cache or fixed-size placeholder workarounds.

---

## ADR-02: Stacked Read-Only EROFS vs. QCOW2 Backing Chains vs. Raw ext4 Copies

**Decision:** Use **stacked read-only EROFS images** ($1..N$ layers) + **1 per-VM persistent sparse ext4 disk**, composed inside the guest via `overlayfs`.

| Option | Pros | Cons | Verdict |
|---|---|---|---|
| **Stacked RO EROFS + `overlayfs`** | 1:1 fit with OCI/SWE-bench layers; compressed; zero-copy mount; strong host page-cache sharing across VMs; VMM-agnostic | Requires guest-side `overlayfs` mount; PCI slot count grows with layer count (mitigated by capping/squashing to 1–3 logical layers like `base`+`env`+`instance`) | **Chosen** |
| **QCOW2 backing chain** (`base ← env ← task ← run.qcow2`) | Only 1 virtual block device per VM; no guest `overlayfs`; easy host-side disk branching | Block-level CoW cannot import OCI tar layers directly without replaying onto mounted ext4; uncompressed ext4; L1/L2 metadata overhead; not supported by Firecracker | Rejected as primary (viable alternative for non-OCI imperative builds) |
| **Per-combination pre-baked ext4** | Simplest guest mount | $O(T \times A)$ storage & build explosion; zero cross-task sharing | Rejected |

**Why:** Real agent evaluation benchmarks (such as SWE-bench) distribute task environments as layered OCI images (`base` → `env` → `instance`). EROFS maps directly to immutable OCI layers, maximizes host page-cache deduplication across thousands of sandboxes, and stays portable across VMMs.

---

## ADR-03: Persistent RW Block Disk vs. `tmpfs` Upper Layer

**Decision:** Back `overlayfs` `upperdir`/`workdir` with a **per-VM persistent sparse ext4 block disk (`rw.ext4`)** rather than `tmpfs`.

**Why:**
- Changes written to the task workspace (code patches, build outputs, logs, test artifacts) are critical context and **must persist** on the host after VM shutdown or failure for inspection, diff extraction, and audit.
- Disk-heavy builds inside a task won't exhaust guest RAM.
- Creating a sparse `rw.ext4` via `mkfs.ext4` (or cloning a pre-formatted empty `template-rw.ext4` via filesystem `reflink`/sparse copy) takes <1–5 ms and consumes near-zero host blocks until written.

---

## ADR-04: Rootfs-Only Task Model vs. Dual (Workspace + Rootfs) Modes

**Decision:** Support **rootfs-only** task images (`overlayfs` + `pivot_root`/`chroot` + RO `/opt/agent` bind-mount).

**Why:**
- Real benchmark tasks (e.g., SWE-bench) carry heterogeneous OS libraries, Python/Conda environments, and compilers—not just source files in `/root/task`.
- Supporting a single unified rootfs path keeps the PoC lean and avoids maintaining two parallel mounting/execution code paths, while still allowing lightweight synthetic test tasks (e.g., minimal Alpine/BusyBox rootfs + test scripts).

---

## ADR-05: Universal Template Snapshot + PCI Hotplug vs. Per-Task Snapshots vs. Placeholder Slot Swapping

**Decision:** Use **1 universal template snapshot (`S0`) + runtime `virtio-blk-pci` & `virtio-net-pci` hotplug** as the primary fast path.

| Option | Storage | Kernel/VMM Complexity | Tradeoff |
|---|---|---|---|
| **Universal `S0` + PCI Hotplug** | $O(1)$ snapshot + $O(T+A)$ EROFS | Clean: fresh PCI devices emit kernel uevents; no stale block cache or size mismatch | Cold task services inside rootfs start on demand |
| **Placeholder EROFS Swap at Restore** (required for Firecracker) | $O(1)$ snapshot + $O(T+A)$ EROFS | Tricky: must drop caches before snapshot + call `BLKFLSBUF` after restore (to avoid stale sector-0/superblock cache) AND use fixed virtual sparse sizes or `PATCH /drives` to avoid capacity mismatch; no `add` uevent | Documented as Firecracker portability path; unnecessary on Cloud Hypervisor |
| **Per-Task Snapshots (`S(task_i)`)** | $O(T)$ snapshots + $O(A)$ EROFS | Clean, and keeps task daemons warm | Higher snapshot storage & less cross-task RAM CoW sharing; fits naturally as an optional Tier-1 cache in the snapshot graph later |

**Why:** PCI hotplug on Cloud Hypervisor avoids every stale-cache and capacity-mismatch hazard of backing-file replacement while keeping snapshot storage at $O(1)$.

---

## ADR-06: Guest Agent as PID 1 in Minimal `initramfs` + `vsock` from Stage 1

**Decision:** Run the static `matrix-guest-agent` binary directly as **PID 1 (`/init`) inside a minimal `initramfs.cpio.gz`** (no `systemd`, no base OS root disk), communicating over **`virtio-vsock`** starting in Stage 1.

| Option | Cold Boot | Template RAM (`S0`) | Base Asset Setup | Shared-Disk Risk |
|---|---|---|---|---|
| **Static Guest Agent as PID 1 in `initramfs`** | **~80–150 ms** | **~15–25 MiB** | ~3–5 MiB `cpio.gz` (no `debootstrap`/cloud-image) | **None** (zero base disk!) |
| **`systemd` on RO `base-os.img` (Ubuntu/Debian)** | ~1–2 s (or 5–30 s with `cloud-init`) | ~100+ MiB | Requires `debootstrap` or stripping `ubuntu-cloud-image` + RO `fstab` tweaks | Must keep `base-os.img` strictly RO |

**Why:**
- Task sandboxes run OCI/SWE-bench rootfs environments inside a mount+PID namespace and do not need `systemd` in the outer VM init layer.
- Booting directly from a tiny `initramfs` eliminates building and maintaining a base OS disk image, cuts template snapshot RAM by ~4–5×, makes cold boot an order of magnitude faster, and guarantees concurrent restored clones have zero shared base-disk state.
- Introducing `matrix-guest-agent` + `vsock` in Stage 1 provides one consistent mechanism for mounting EROFS/`rw.ext4`/`overlayfs`, configuring networking via netlink, executing sandbox commands, and collecting guest-side timing spans—so Stage 3 simply adds netlink uevent watching inside the same binary.

---

## ADR-07: Hotplugged `virtio-net-pci` vs. Pre-Attached NIC with Host Netns NAT

**Decision:** Use host bridge + per-VM TAP devices with NAT by default; in Stage 3 snapshot restore, **hotplug `virtio-net-pci` (`vm.add-net`)** after resume.

**Why:**
- Full outbound network access is required for real AI agents calling LLM APIs.
- If a NIC were baked into `S0`, all restored clones would wake up with identical MAC/IP addresses and collide on the bridge.
- Hotplugging `virtio-net-pci` after `vm.resume` (matching `vm.add-disk`) avoids host network-namespace NAT complexity while giving every clone a clean, unique TAP, MAC, and IP.

---

## ADR-08: `cloud-hypervisor/linux` (`ch_defconfig` + `CONFIG_EROFS_FS=y`) vs. Distro Kernel

**Decision:** Build the guest kernel from `cloud-hypervisor/linux` (`ch-7.2.8`) starting from `ch_defconfig` with `CONFIG_MISC_FILESYSTEMS=y` and `CONFIG_EROFS_FS=y` enabled.

**Why:**
- `ch_defconfig` strips legacy PC hardware and builds in PVH direct boot (`CONFIG_PVH=y`), ACPI PCI hotplug (`CONFIG_HOTPLUG_PCI_ACPI=y`), `overlayfs`, `ext4`, and all `virtio` drivers (`blk`, `net`, `vsock`, `rng`) for minimal size and sub-second boot.
- Upstream `ch_defconfig` disables `CONFIG_MISC_FILESYSTEMS` (which gates `CONFIG_EROFS_FS`), so explicitly enabling `CONFIG_MISC_FILESYSTEMS=y` and `CONFIG_EROFS_FS=y` (plus xattr/zip options) gives us an official Cloud Hypervisor-tested kernel with native EROFS support.
