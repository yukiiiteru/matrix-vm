# Stage-by-Stage Implementation Plan

This directory contains self-contained implementation prompts designed to be executed in order by a coding agent.

Before starting any stage, read:
- [ARCHITECTURE.md](../ARCHITECTURE.md) — System architecture & goals
- [DECISIONS.md](../DECISIONS.md) — Architectural rationale & constraints
- [DESIGN.md](../DESIGN.md) — Concrete Rust workspace, APIs, protocols, and schemas

## Execution Order

1. **[Stage 0 — Host Dependencies, Kernel & VM Assets](stage-0-setup.md):** Install/verify all host dependencies (Cloud Hypervisor `v55.0`, `erofs-utils`, Rust `musl` target, kernel build tools), build guest `vmlinux.bin` (`ch-7.2.8` `ch_defconfig` + `CONFIG_EROFS_FS=y`), create `initramfs.cpio.gz` builder & `template-rw.ext4`, set up host bridge + NAT, and create offline test fixtures.
2. **[Stage 1 — Boot, Shutdown, Images & Telemetry](stage-1-boot-shutdown.md):** Implement Cargo workspace (`matrix-core`, `matrixvmd`, `matrixvm`, static PID-1 `matrix-guest-agent`), image build CLI (`create-task`, `create-agent`), cold boot with TAP networking + stacked RO EROFS + persistent `rw.ext4` + `overlayfs` + namespace `chroot`, `exec`, `shutdown`, and full per-function timing & audit logs.
3. **[Stage 2 — Pause & Resume](stage-2-pause-resume.md):** Add `pause` and `resume` lifecycle operations across `matrix-core`, `matrixvmd`, and `matrixvm` with state validation, timing, and tests.
4. **[Stage 3 — Snapshot, Restore + PCI Hotplug & Matrix Benchmark](stage-3-snapshot-hotplug.md):** Add template snapshotting, concurrent `restore` with `virtio-blk-pci` & `virtio-net-pci` hotplug, netlink uevent auto-mounting in PID-1 `matrix-guest-agent`, and `matrixvm bench` comparing cold boot vs. snapshot+hotplug.

## Guiding Principle
This is a **PoC**. Prefer simple, direct, well-tested code over complex abstractions. Complete and verify all acceptance criteria of Stage $N$ before moving to Stage $N+1$.
