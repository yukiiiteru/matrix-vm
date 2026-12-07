# Stage 0: Host Dependencies, Guest Kernel & VM Assets

## Context
Read [../ARCHITECTURE.md](../ARCHITECTURE.md), [../DECISIONS.md](../DECISIONS.md), and [../DESIGN.md](../DESIGN.md) before starting.

## Goal
Install/verify all required host dependencies and create reproducible scripts under `scripts/` so Cloud Hypervisor can boot our custom `vmlinux.bin` kernel (with `CONFIG_EROFS_FS=y`) + minimal `initramfs.cpio.gz` (PID-1 guest agent) with host bridge + NAT networking and offline test fixtures.

---

## Complete Host Dependencies Checklist (Ubuntu / Debian x86_64)

List and verify **every** dependency below in `scripts/check-env.sh`:

| Category | Component / Package | Purpose |
|---|---|---|
| **Virtualization** | `/dev/kvm` (RW access for user) | Hardware KVM acceleration |
| **VMM** | `cloud-hypervisor` (`v55.0` static binary, `cap_net_admin+ep`) | MicroVM monitor (boot, pause/resume, snapshot/restore, PCI hotplug) |
| **VMM CLI** | `ch-remote` (`v55.0` static binary) | Optional manual debugging of Cloud Hypervisor API socket |
| **Rust Toolchain** | `rustup`, `rustc` ($\ge$ 1.88), `cargo` + `x86_64-unknown-linux-musl` target | Build workspace + static `matrix-guest-agent` PID 1 binary |
| **Filesystem Tools** | `erofs-utils` (`mkfs.erofs`) | Build read-only EROFS task & agent images |
| **Filesystem Tools** | `e2fsprogs` (`mkfs.ext4`, `debugfs`) | Format & inspect persistent sparse `rw.ext4` disks |
| **Initramfs Tools** | `cpio`, `gzip` | Pack `<data-dir>/assets/initramfs.cpio.gz` |
| **Networking** | `iproute2` (`ip`), `iptables`, `libcap2-bin` (`setcap`) | Create `matrixbr0`, TAP devices, NAT rules, and VMM capabilities |
| **Kernel Build** | `git`, `build-essential`, `flex`, `bison`, `bc`, `libelf-dev`, `libssl-dev` | Compile `cloud-hypervisor/linux` (`ch-7.2.8`) with `CONFIG_EROFS_FS=y` |
| **Utilities** | `curl`, `jq` | Download assets / inspect JSON outputs |
| **Fixtures** | `busybox-static` | Minimal rootfs fixture (`scripts/build-fixtures.sh`) |

### Reference Installation Commands (Ubuntu / Debian)

```bash
# 1. System packages
sudo apt-get update && sudo apt-get install -y \
  erofs-utils \
  e2fsprogs \
  cpio \
  gzip \
  iproute2 \
  iptables \
  libcap2-bin \
  git \
  build-essential \
  flex \
  bison \
  bc \
  libelf-dev \
  libssl-dev \
  curl \
  jq \
  busybox-static

# 2. Cloud Hypervisor v55.0 static binaries
CH_VER=v55.0
curl -fL "https://github.com/cloud-hypervisor/cloud-hypervisor/releases/download/${CH_VER}/cloud-hypervisor-static" \
  -o /tmp/cloud-hypervisor
curl -fL "https://github.com/cloud-hypervisor/cloud-hypervisor/releases/download/${CH_VER}/ch-remote-static" \
  -o /tmp/ch-remote
sudo install -m 0755 /tmp/cloud-hypervisor /usr/local/bin/cloud-hypervisor
sudo install -m 0755 /tmp/ch-remote /usr/local/bin/ch-remote
sudo setcap cap_net_admin+ep /usr/local/bin/cloud-hypervisor

# 3. Rust static musl target for matrix-guest-agent
rustup target add x86_64-unknown-linux-musl
```

---

## Required Deliverables

### 1. Environment Verification (`scripts/check-env.sh`)
Verify every dependency in the table above (KVM RW access, `cloud-hypervisor`, `mkfs.erofs`, `mkfs.ext4`, `cpio`, `ip`, `iptables`, `rustc`/`cargo`, `x86_64-unknown-linux-musl` target, kernel build tools) and fail fast with clear install hints if anything is missing.

### 2. Host Network Bridge Setup (`scripts/setup-net.sh` & `scripts/teardown-net.sh`)
- Create bridge `matrixbr0` with IP `172.26.0.1/16` (UP).
- Enable IPv4 forwarding (`net.ipv4.ip_forward=1`).
- Configure `MASQUERADE` NAT rule for `172.26.0.0/16` exiting the host's default route interface (`<uplink>`), drop routed guest-to-guest traffic (`iptables -I FORWARD -i matrixbr0 -o matrixbr0 -j DROP`), and scope `FORWARD` accept rules to `matrixbr0 <-> <uplink>` (plus `ESTABLISHED,RELATED`).
- Direct L2 peer isolation is enforced at the bridge port level when `matrixvmd` attaches each TAP (`bridge link set dev mtap-<short_id> isolated on`), blocking both direct L2 and host-routed L3 peer traffic between sandboxes while preserving gateway and outbound access.
- Idempotent (safe to run multiple times).
- Note on host privileges for `matrixvmd`: run `matrixvmd` as `root` when shelling out to `ip`/`bridge` (since `cap_net_admin+ep` on `matrixvmd` is not inherited across `execve` by `ip`/`bridge`); non-root execution with `cap_net_admin+ep` requires in-process TAP ioctls and netlink.

### 3. Guest Kernel Build (`scripts/build-kernel.sh`)
Build `<data-dir>/assets/vmlinux.bin` from `cloud-hypervisor/linux` branch `ch-7.2.8` starting from `ch_defconfig` (which already enables `CONFIG_PVH=y`, `CONFIG_ACPI=y`, `CONFIG_HOTPLUG_PCI=y`, `CONFIG_HOTPLUG_PCI_ACPI=y`, `CONFIG_VIRTIO_PCI=y`, `CONFIG_VIRTIO_BLK=y`, `CONFIG_VIRTIO_NET=y`, `CONFIG_VIRTIO_VSOCKETS=y`, `CONFIG_HW_RANDOM_VIRTIO=y`, `CONFIG_EXT4_FS=y`, `CONFIG_OVERLAY_FS=y`).

**Important:** Upstream `ch_defconfig` disables `CONFIG_MISC_FILESYSTEMS`, which gates `CONFIG_EROFS_FS` in Linux 7.2. You **must** enable `CONFIG_MISC_FILESYSTEMS=y` first and assert `CONFIG_EROFS_FS=y` in `.config` after `make olddefconfig`:

```bash
git clone --depth 1 https://github.com/cloud-hypervisor/linux.git -b ch-7.2.8 /tmp/linux-ch
cd /tmp/linux-ch
make ch_defconfig
./scripts/config \
  --enable CONFIG_MISC_FILESYSTEMS \
  --enable CONFIG_EROFS_FS \
  --enable CONFIG_EROFS_FS_XATTR \
  --enable CONFIG_EROFS_FS_ZIP \
  --enable CONFIG_EROFS_FS_ZIP_LZMA \
  --enable CONFIG_EROFS_FS_ZIP_ZSTD
make olddefconfig
grep -q '^CONFIG_EROFS_FS=y$' .config || { echo "ERROR: CONFIG_EROFS_FS was dropped!"; exit 1; }
KCFLAGS="-Wa,-mx86-used-note=no" make bzImage -j "$(nproc)"
cp arch/x86/boot/compressed/vmlinux.bin "<data-dir>/assets/vmlinux.bin"
```

### 4. Minimal `initramfs` Builder (`scripts/build-initramfs.sh`)
Create a script `scripts/build-initramfs.sh <init-binary> <output-cpio-gz>` that packs a tiny rootless `initramfs.cpio.gz` (~3–5 MiB):
- Places `<init-binary>` at `/init` (mode `0755`).
- Creates empty directories: `/proc`, `/sys`, `/dev`, `/etc`, `/mnt/task`, `/mnt/rw`, `/mnt/sandbox`, `/opt/agent`.
- Optionally includes `/bin/busybox` (for debugging if present).
- Packs with `find . | cpio -o -H newc | gzip -9 > <output-cpio-gz>`.
- For Stage 0 verification (before `matrix-guest-agent` is built in Stage 1), build a temporary smoke-test initramfs using `busybox-static` whose `/init` mounts `/proc`, verifies `erofs`, `overlay`, and `ext4` **each individually** in `/proc/filesystems` (failing if any is missing), and calls `poweroff -f` (note: `-f` is required for BusyBox `poweroff` as PID 1).

### 5. Pre-Formatted Persistent RW Template (`scripts/build-rw-template.sh`)
Create `<data-dir>/assets/template-rw.ext4`:
- Sparse 2 GiB file (`truncate -s 2G`) formatted with `mkfs.ext4 -F -q` (optionally pre-creating `/upper` and `/work`).
- Per-VM `rw.ext4` creation in Stage 1+ copies/reflinks this sparse file (<5 ms).

### 6. Offline Test Fixtures (`scripts/build-fixtures.sh`)
Prepare local fixture source directories (used by `matrixvm image create-task` / `create-agent` in Stage 1):
- **2+ minimal rootfs task fixtures** (e.g., `busybox-static` rootfs with `/bin/sh`, `/etc`, `/tmp`, `/testbed` containing distinct task files/scripts—plus a 2-layer fixture split into `base-rootfs` + `task-delta` to test stacked EROFS).
- **2+ mock agent harness fixtures** (e.g., `mock-codex` and `mock-claude`, each containing `/bin/<agent>` executable script/static binary that prints agent identity, inspects `/testbed`, writes a persistent output file `/testbed/result.txt`, and optionally tests outbound networking).

## Acceptance Criteria
- [ ] `scripts/check-env.sh` passes with all dependencies verified.
- [ ] `scripts/setup-net.sh` creates `matrixbr0` with NAT enabled.
- [ ] `<data-dir>/assets/vmlinux.bin` boots under `cloud-hypervisor` with the Stage 0 smoke-test `initramfs.cpio.gz` (`console=ttyS0 rdinit=/init`), confirms **all three** (`erofs`, `overlay`, `ext4`) individually in `/proc/filesystems`, and powers off cleanly via `poweroff -f`.
- [ ] `<data-dir>/assets/template-rw.ext4` exists and is sparse.
- [ ] Offline task and agent fixture directories exist and are ready for Stage 1.
