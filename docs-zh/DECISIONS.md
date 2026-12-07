# 架构决策记录（ADRs）

本文档说明每项核心架构选型**为什么**选择当前方案，而不是其他备选方案。

---

## ADR-01：选择 Cloud Hypervisor 而非 Firecracker

**决策：** 使用 **Cloud Hypervisor** 作为 VMM。

| 评估维度 | Cloud Hypervisor（已选） | Firecracker |
|---|---|---|
| 运行时 `virtio-blk-pci` 热插拔 | **支持**（`PUT /api/v1/vm.add-disk`） | **不支持**（采用 `virtio-mmio`，设备槽位固定） |
| 运行时 `virtio-net-pci` 热插拔 | **支持**（`PUT /api/v1/vm.add-net`） | **不支持** |
| 完整生命周期 API（`boot`、`shutdown`、`pause`、`resume`、`snapshot`、`restore`） | **支持** | **支持** |
| `virtio-vsock` | **支持** | **支持** |
| 快照内存共享 | `MAP_PRIVATE` CoW + 支持按需加载/预加载 | `MAP_PRIVATE` CoW + UFFD |

**选择理由：** 运行时 PCI 热插拔（`vm.add-disk` + `vm.add-net`）允许单一通用模板快照在恢复**之后**，按需挂载任意数量的任务 EROFS 层、Agent EROFS、持久化 RW 磁盘以及独立不冲突的网卡——原生触发 Linux 内核 uevent，彻底规避了占位盘替换方案中的脏缓存和固定容量问题。

---

## ADR-02：选择堆叠只读 EROFS + 持久化 RW 块盘，而非 QCOW2 Backing Chain 或全量 ext4 副本

**决策：** 使用**堆叠只读 EROFS 镜像**（$1..N$ 层）+ **每 VM 1 块持久化稀疏 ext4 磁盘**，并在客户机内通过 `overlayfs` 组合。

| 备选方案 | 优点 | 缺点 | 结论 |
|---|---|---|---|
| **堆叠只读 EROFS + `overlayfs`** | 与 OCI/SWE-bench 分层模型 1:1 契合；支持压缩；零拷贝挂载；跨 VM 宿主机页缓存共享效果极佳；不绑定特定 VMM | 需要客户机内执行 `overlayfs` 挂载；层数过多会占用 PCI 槽位（实践中收敛为 1–3 个逻辑层如 `base`+`env`+`instance` 即可解决） | **已选** |
| **QCOW2 Backing Chain**（`base ← env ← task ← run.qcow2`） | 每台 VM 只需挂载 1 块虚拟块设备；无需客户机内 `overlayfs`；宿主机侧易于做磁盘分支 | 属于块级 CoW，无法直接导入 OCI tar 层（必须先挂载父 ext4 再逐层回放）；ext4 不压缩；跨多层链存在 L1/L2 元数据查找开销；Firecracker 不支持 QCOW2 | 不作为主方案（适合非 OCI 的命令式构建场景） |
| **按组合预烘焙全量 ext4** | 客户机挂载最简单 | $O(T \times A)$ 存储与构建爆炸；无法跨任务共享层 | 淘汰 |

**选择理由：** 真实的 Agent 评测基准（如 SWE-bench）以分层 OCI 镜像（`base` → `env` → `instance`）分发任务环境。EROFS 与不可变 OCI 层天然映射，能在数千个沙箱之间最大化宿主机页缓存复用，且具备良好的 VMM 可移植性。

---

## ADR-03：选择持久化 RW 块磁盘而非 `tmpfs` 上层

**决策：** 使用**每 VM 独立的持久化稀疏 ext4 块磁盘（`rw.ext4`）**作为 `overlayfs` 的 `upperdir`/`workdir`，而不是 `tmpfs`。

**选择理由：**
- 任务工作目录中写入的内容（代码补丁、构建产物、日志、测试输出）是关键任务上下文，在 VM 关机或异常退出后**必须持久化保留**在宿主机上，便于检查、提取 diff 和审计。
- 磁盘密集型构建任务不会耗尽客户机内存。
- 通过对预格式化的空白 `template-rw.ext4` 执行稀疏拷贝/reflink 创建每 VM 的 `rw.ext4`，耗时低于 1–5 ms，且在发生实际写入前几乎不占用宿主机磁盘块。

---

## ADR-04：统一采用纯 Rootfs 任务模型，而非双模式（Workspace + Rootfs）

**决策：** 仅支持**纯 Rootfs** 任务镜像模式（`overlayfs` + `pivot_root`/`chroot` + 只读 `/opt/agent` bind-mount）。

**选择理由：**
- 真实的评测任务（如 SWE-bench）往往包含异构的 OS 依赖库、Python/Conda 环境与编译器，而不仅仅是 `/root/task` 下的纯源码目录。
- 统一为单一 Rootfs 执行路径可以让 PoC 保持精简，避免维护两套并行的挂载与执行逻辑，同时依然可以方便地构建轻量合成测试 Rootfs（例如极简 Alpine/Debian Rootfs + 测试脚本）。

---

## ADR-05：选择单一通用模板快照 + PCI 热插拔，而非每任务快照或占位盘替换

**决策：** 采用 **1 份通用模板快照（`S0`）+ 运行时 `virtio-blk-pci` 与 `virtio-net-pci` 热插拔**作为主快速路径。

| 方案 | 存储复杂度 | 内核/VMM 复杂度 | 权衡分析 |
|---|---|---|---|
| **通用 `S0` + PCI 热插拔** | $O(1)$ 快照 + $O(T+A)$ EROFS | 干净可靠：全新 PCI 设备触发内核 uevent，无旧缓存或容量不匹配问题 | 任务内的后台服务需按需启动 |
| **恢复时替换空白占位 EROFS**（Firecracker 常用方案） | $O(1)$ 快照 + $O(T+A)$ EROFS | 陷阱较多：快照前需清缓存、恢复后必须调用 `BLKFLSBUF`（避免读到快照内存里缓存的旧 0 号扇区/超级块），且需采用固定虚拟大小的稀疏文件或 `PATCH /drives` 处理容量变化；不会自动触发 `add` uevent | 作为 Firecracker 可移植方案记录在案；在 Cloud Hypervisor 下无必要使用 |
| **每任务快照（`S(task_i)`）** | $O(T)$ 快照 + $O(A)$ EROFS | 干净，且可保持任务后台服务处于热状态 | 快照存储占用更大，跨任务内存 CoW 共享率更低；适合未来作为快照图的 Tier-1 可选缓存层 |

**选择理由：** Cloud Hypervisor 的 PCI 热插拔既保持了 $O(1)$ 的模板快照存储复杂度，又彻底避开了占位盘替换带来的块设备页缓存污染与容量不匹配隐患。

---

## ADR-06：将静态 Guest Agent 作为极简 `initramfs` 中的 PID 1，并从 Stage 1 起使用 `vsock`

**决策：** 将静态编译的 `matrix-guest-agent` 二进制直接作为**极简 `initramfs.cpio.gz` 中的 PID 1（`/init`）**运行（无需 `systemd`，也无需基础 OS 根磁盘），并从 Stage 1 起通过 **`virtio-vsock`** 与宿主机通信。

| 方案 | 冷启动耗时 | 模板内存占用（`S0`） | 基础资产构建 | 共享盘损坏风险 |
|---|---|---|---|---|
| **静态 Guest Agent 作为 `initramfs` 的 PID 1** | **约 80–150 ms** | **约 15–25 MiB** | 约 3–5 MiB `cpio.gz`（无需 `debootstrap`/云镜像） | **无**（零基础根盘） |
| **只读 `base-os.img`（Ubuntu/Debian）上的 `systemd`** | 约 1–2 s（带 `cloud-init` 时达 5–30 s） | 100+ MiB | 需 `debootstrap` 或裁剪 `ubuntu-cloud-image` + 只读 `fstab` 改造 | 必须严格保持 `base-os.img` 只读 |

**选择理由：**
- 任务沙箱本身是在挂载 + PID 命名空间内运行 OCI/SWE-bench rootfs 环境，外层 VM 并不需要 `systemd`。
- 直接从极小 `initramfs` 启动省去了构建和维护基础 OS 磁盘镜像的麻烦，将模板快照内存占用降低约 4–5 倍，冷启动快一个数量级，并彻底消除了并发恢复 VM 之间的共享根盘风险。
- 从 Stage 1 起就引入 `matrix-guest-agent` + `vsock`，使 EROFS/`rw.ext4`/`overlayfs` 挂载、基于 netlink 的网卡配置、沙箱内命令执行以及客户机侧精细耗时采集从一开始就走同一套清晰通道；到 Stage 3 只需在同一二进制内增量加入 netlink uevent 监听即可。

---

## ADR-07：快照恢复时热插拔 `virtio-net-pci`，而非预挂载网卡 + 宿主机 Netns NAT

**决策：** 默认通过宿主机网桥 + 每 VM 独立 TAP 设备 + NAT 提供完整联网能力；在 Stage 3 快照恢复路径中，在 `vm.resume` 之后通过 **`vm.add-net`** 动态热插拔网卡。

**选择理由：**
- 真实 AI Agent 调用 LLM API 需要默认具备完整的出站网络访问能力。
- 如果将网卡固化在模板快照 `S0` 中，所有恢复出来的克隆 VM 会拥有相同的 MAC/IP 并在网桥上冲突。
- 在 `vm.resume` 后热插拔 `virtio-net-pci`（与 `vm.add-disk` 保持一致），无需复杂的宿主机多网络命名空间 NAT 编排，即可为每台恢复出来的 VM 分配干净、唯一的 TAP、MAC 与 IP。

---

## ADR-08：基于 `cloud-hypervisor/linux`（`ch_defconfig` + `CONFIG_EROFS_FS=y`）构建内核，而非发行版通用内核

**决策：** 从 `cloud-hypervisor/linux`（`ch-7.2.8`）仓库出发，以 `ch_defconfig` 为基础并开启 `CONFIG_MISC_FILESYSTEMS=y` 与 `CONFIG_EROFS_FS=y` 编译客户机内核。

**选择理由：**
- `ch_defconfig` 移除了所有传统 PC 硬件驱动，内置 PVH 直接启动（`CONFIG_PVH=y`）、ACPI PCI 热插拔（`CONFIG_HOTPLUG_PCI_ACPI=y`）、`overlayfs`、`ext4` 及全部 `virtio` 驱动（`blk`、`net`、`vsock`、`rng`），兼顾极小体积与极速启动。
- 上游 `ch_defconfig` 默认禁用了 `CONFIG_MISC_FILESYSTEMS`（`CONFIG_EROFS_FS` 依赖于该选项），因此显式开启 `CONFIG_MISC_FILESYSTEMS=y` 和 `CONFIG_EROFS_FS=y`（及 xattr/zip 选项）即可获得经 Cloud Hypervisor 官方验证且原生支持 EROFS 的内核。
