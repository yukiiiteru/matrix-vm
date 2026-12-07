# Stage 0：宿主机依赖清单、客户机内核与 VM 资产准备

## 背景上下文
开始前请阅读 [../ARCHITECTURE.md](../ARCHITECTURE.md)、[../DECISIONS.md](../DECISIONS.md) 和 [../DESIGN.md](../DESIGN.md)。

## 目标
安装/校验所有必需的宿主机依赖，并在 `scripts/` 下编写可复现脚本，使 Cloud Hypervisor 能够启动我们编译的 `vmlinux.bin` 内核（已开启 `CONFIG_EROFS_FS=y`）+ 极简 `initramfs.cpio.gz`（以 Guest Agent 作为 PID 1），同时完成宿主机网桥 + NAT 配置与离线测试夹具准备。

---

## 完整宿主机依赖清单（Ubuntu / Debian x86_64）

请在 `scripts/check-env.sh` 中列出并逐项校验以下**所有**依赖：

| 类别 | 组件 / 软件包 | 用途 |
|---|---|---|
| **虚拟化** | `/dev/kvm`（当前用户具备读写权限） | KVM 硬件虚拟化加速 |
| **VMM** | `cloud-hypervisor`（`v55.0` 静态二进制，`cap_net_admin+ep`） | MicroVM 监控器（启动、暂停/恢复、快照/恢复、PCI 热插拔） |
| **VMM CLI** | `ch-remote`（`v55.0` 静态二进制） | 可选，用于手动调试 Cloud Hypervisor API Socket |
| **Rust 工具链** | `rustup`、`rustc`（$\ge$ 1.88）、`cargo` + `x86_64-unknown-linux-musl` 编译目标 | 编译工作区与静态 `matrix-guest-agent` PID 1 二进制 |
| **文件系统工具** | `erofs-utils`（`mkfs.erofs`） | 构建只读 EROFS 任务与 Agent 镜像 |
| **文件系统工具** | `e2fsprogs`（`mkfs.ext4`、`debugfs`） | 格式化并检查持久化稀疏 `rw.ext4` 磁盘 |
| **Initramfs 工具** | `cpio`、`gzip` | 打包 `<data-dir>/assets/initramfs.cpio.gz` |
| **网络工具** | `iproute2`（`ip`）、`iptables`、`libcap2-bin`（`setcap`） | 创建 `matrixbr0`、TAP 设备、NAT 规则及 VMM 权限 |
| **内核编译依赖** | `git`、`build-essential`、`flex`、`bison`、`bc`、`libelf-dev`、`libssl-dev` | 编译开启 `CONFIG_EROFS_FS=y` 的 `cloud-hypervisor/linux`（`ch-7.2.8`）内核 |
| **常用工具** | `curl`、`jq` | 下载资产与查看 JSON 输出 |
| **测试夹具** | `busybox-static` | 极简 rootfs 测试夹具（`scripts/build-fixtures.sh`） |

### 参考安装命令（Ubuntu / Debian）

```bash
# 1. 系统软件包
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

# 2. Cloud Hypervisor v55.0 静态二进制
CH_VER=v55.0
curl -fL "https://github.com/cloud-hypervisor/cloud-hypervisor/releases/download/${CH_VER}/cloud-hypervisor-static" \
  -o /tmp/cloud-hypervisor
curl -fL "https://github.com/cloud-hypervisor/cloud-hypervisor/releases/download/${CH_VER}/ch-remote-static" \
  -o /tmp/ch-remote
sudo install -m 0755 /tmp/cloud-hypervisor /usr/local/bin/cloud-hypervisor
sudo install -m 0755 /tmp/ch-remote /usr/local/bin/ch-remote
sudo setcap cap_net_admin+ep /usr/local/bin/cloud-hypervisor

# 3. 为 matrix-guest-agent 添加静态 musl 编译目标
rustup target add x86_64-unknown-linux-musl
```

---

## 必须交付物

### 1. 环境校验脚本（`scripts/check-env.sh`）
检查上表中的每一项依赖（KVM 读写权限、`cloud-hypervisor`、`mkfs.erofs`、`mkfs.ext4`、`cpio`、`ip`、`iptables`、`rustc`/`cargo`、`x86_64-unknown-linux-musl` 目标、内核编译工具），缺失任意一项时立即报错并输出明确安装提示。

### 2. 宿主机网桥与 NAT 配置（`scripts/setup-net.sh` & `scripts/teardown-net.sh`）
- 创建网桥 `matrixbr0`，配置 IP `172.26.0.1/16` 并启用（UP）。
- 开启 IPv4 转发（`net.ipv4.ip_forward=1`）。
- 为 `172.26.0.0/16` 经由宿主机默认出网网卡（`<uplink>`）的流量配置 `MASQUERADE` NAT 规则，丢弃经宿主机路由的沙箱间流量（`iptables -I FORWARD -i matrixbr0 -o matrixbr0 -j DROP`），并将 `FORWARD` 放行规则限定为 `matrixbr0 <-> <uplink>`（及 `ESTABLISHED,RELATED`）。
- L2 直连隔离在 `matrixvmd` 挂载 TAP 时通过网桥端口隔离实现（`bridge link set dev mtap-<short_id> isolated on`），同时阻断 L2 直连与经宿主机路由的 L3 东西向流量，保留网关与出站访问。
- 保证幂等性（可安全重复执行）。
- `matrixvmd` 权限说明：若通过外部命令调用 `ip`/`bridge`，需以 `root` 运行 `matrixvmd`（因为 `cap_net_admin+ep` 不会跨 `execve` 继承给 `ip`/`bridge`）；若以非 root + `cap_net_admin+ep` 运行，则需使用进程内 TAP ioctl 与 netlink。

### 3. 客户机内核编译（`scripts/build-kernel.sh`）
基于 `cloud-hypervisor/linux` 的 `ch-7.2.8` 分支与 `ch_defconfig` 编译 `<data-dir>/assets/vmlinux.bin`（`ch_defconfig` 已内置 `CONFIG_PVH=y`、`CONFIG_ACPI=y`、`CONFIG_HOTPLUG_PCI=y`、`CONFIG_HOTPLUG_PCI_ACPI=y`、`CONFIG_VIRTIO_PCI=y`、`CONFIG_VIRTIO_BLK=y`、`CONFIG_VIRTIO_NET=y`、`CONFIG_VIRTIO_VSOCKETS=y`、`CONFIG_HW_RANDOM_VIRTIO=y`、`CONFIG_EXT4_FS=y`、`CONFIG_OVERLAY_FS=y`）。

**重要：** 上游 `ch_defconfig` 禁用了 `CONFIG_MISC_FILESYSTEMS`，而在 Linux 7.2 中 `CONFIG_EROFS_FS` 依赖于该选项。必须先开启 `CONFIG_MISC_FILESYSTEMS=y`，并在 `make olddefconfig` 后断言 `.config` 中存在 `CONFIG_EROFS_FS=y`：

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

### 4. 极简 `initramfs` 打包脚本（`scripts/build-initramfs.sh`）
编写 `scripts/build-initramfs.sh <init-binary> <output-cpio-gz>`，以非 root 方式打包约 3–5 MiB 的极简 `initramfs.cpio.gz`：
- 将 `<init-binary>` 放入 `/init`（权限 `0755`）。
- 预先创建空目录：`/proc`、`/sys`、`/dev`、`/etc`、`/mnt/task`、`/mnt/rw`、`/mnt/sandbox`、`/opt/agent`。
- 可选放入 `/bin/busybox` 方便调试。
- 使用 `find . | cpio -o -H newc | gzip -9 > <output-cpio-gz>` 打包。
- 在 Stage 0 验证阶段（Stage 1 编译 `matrix-guest-agent` 之前），先用 `busybox-static` 制作一份临时冒烟测试 initramfs：其 `/init` 挂载 `/proc`，**逐一校验** `/proc/filesystems` 中均存在 `erofs`、`overlay` 和 `ext4`（缺一即报错），随后执行 `poweroff -f` 干净关机（注意：BusyBox 作为 PID 1 时必须加 `-f`）。

### 5. 预格式化持久化可写盘模板（`scripts/build-rw-template.sh`）
创建 `<data-dir>/assets/template-rw.ext4`：
- 创建 2 GiB 稀疏文件（`truncate -s 2G`），使用 `mkfs.ext4 -F -q` 格式化（可选预创建 `/upper` 和 `/work`）。
- 在 Stage 1+ 中，每台 VM 的 `rw.ext4` 只需稀疏拷贝/reflink 该模板文件（耗时 < 5 ms）。

### 6. 离线测试夹具（`scripts/build-fixtures.sh`）
准备本地夹具源目录（供 Stage 1 的 `matrixvm image create-task` / `create-agent` 使用）：
- **2 个及以上极简 rootfs 任务夹具**（例如基于 `busybox-static` 的极简 rootfs，含 `/bin/sh`、`/etc`、`/tmp` 及带有不同示例文件/脚本的 `/testbed`；另准备一个拆分为 `base-rootfs` + `task-delta` 的双层夹具用于验证堆叠 EROFS）。
- **2 个及以上模拟 Agent Harness 夹具**（如 `mock-codex` 与 `mock-claude`，每个在 `/bin/<agent>` 内包含可执行脚本或静态二进制，打印 Agent 标识、检查 `/testbed`、向 `/testbed/result.txt` 写入持久化结果，并可选测试出站网络）。

## 验收标准
- [ ] `scripts/check-env.sh` 通过，全部依赖均已就绪。
- [ ] `scripts/setup-net.sh` 成功创建 `matrixbr0` 并配置 NAT。
- [ ] `<data-dir>/assets/vmlinux.bin` 配合 Stage 0 冒烟 `initramfs.cpio.gz`（`console=ttyS0 rdinit=/init`）在 `cloud-hypervisor` 下成功启动，逐一确认 `/proc/filesystems` 中存在 `erofs`、`overlay` 与 `ext4`，并通过 `poweroff -f` 干净退出。
- [ ] `<data-dir>/assets/template-rw.ext4` 存在且为稀疏文件。
- [ ] 离线任务与 Agent 测试夹具目录已就绪，可直接进入 Stage 1。
