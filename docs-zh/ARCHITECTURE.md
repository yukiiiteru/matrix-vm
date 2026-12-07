# Matrix-VM 系统架构

## 1. 问题背景与目标

面向长时运行 AI Agent 的运行时基础设施需要在隔离的 microVM 中运行、治理和记录 Agent。在矩阵（Matrix）负载场景下，**$T$ 个任务镜像**（例如 1,000 个 SWE-bench / 评测环境）需要分别与 **$A$ 个 Agent Harness**（例如 Codex、Claude Code、OpenHands 等 10 个 Agent）组合运行，形成 **$T \times A = 10{,}000$ 个就绪沙箱**。

两种朴素方案在规模化时都会遇到瓶颈：
- **预先烘焙全部 $T \times A$ 个镜像/快照：** 存储空间、构建时间和缓存失效成本均呈二次方增长（$O(T \times A)$）。更新一个 Agent Harness 就会导致 1,000 个镜像失效。
- **在沙箱启动时动态加载/安装 Agent 层：** 导致较高的冷启动延迟、严重的 I/O 放大、对外部包仓库的网络依赖，以及每次启动都重复执行相同工作。

**架构目标：** 将存储产物和构建复杂度降至 **$O(T + A)$**（外加 **$O(1)$** 的通用基础 VM 模板），同时能够以毫秒到百毫秒级延迟，将任意 `(task, agent)` 组合启动为就绪、隔离、可联网且具备持久化能力的 microVM 沙箱。

---

## 2. 核心架构原则

1. **解耦的不可变镜像层（$O(T + A)$）：** 任务环境和 Agent Harness 彼此独立构建，并以内容寻址（Content-Addressed）的只读 **EROFS** 块设备镜像形式存储。
2. **纯 Rootfs 任务模型与多层堆叠：** 每个任务都是一个完整的根文件系统（rootfs），由 $1..N$ 层堆叠的只读 EROFS 镜像组成（既支持单层独立任务镜像，也原生支持类似 SWE-bench 的 `base` + `env` + `instance` 多层 OCI 架构）。
3. **每沙箱独立持久化可写增量层：** 每个沙箱实例分配一块专用的可写块磁盘（`rw.ext4`），作为 `overlayfs` 的可写上层（upperdir）。任务产生的文件变更会持久化保存在宿主机上，支持关机后检查与审计。
4. **单一通用模板快照 + 运行时 PCI 热插拔：** 无需为每个沙箱冷启动 Linux，也无需维护 $T \times A$ 份 VM 快照。系统只需对一台已启动的通用基础模板 microVM（精简内核 + 以 Guest Agent 为 PID 1 的 `initramfs`）制作一次快照；新沙箱基于写时复制（CoW）内存从该模板恢复，随后在运行时动态热插拔任务 EROFS 层、Agent EROFS、持久化 RW 磁盘以及网络接口。
5. **自包含（Hermetic）Agent 注入：** 每个 Agent Harness 将自身的私有运行时/依赖库打包在 `/opt/agent` 内（以只读方式挂载进任务 rootfs），彻底避免与不同任务发行版在 OS/glibc/Node.js/Python 版本上的冲突。
6. **可观测性与审计优先：** 所有产物均通过 SHA-256 进行内容寻址；每次生命周期操作都记录结构化审计日志和细粒度耗时分解（批处理总耗时、单实例耗时、以及逐函数/逐阶段耗时）。

---

## 3. 高层系统架构

```mermaid
flowchart TB
    CLI["CLI 客户端 (matrixvm)"] -->|基于 UDS 的 HTTP/JSON| Daemon["控制面守护进程 (matrixvmd)"]

    subgraph Host["宿主机控制面与存储层"]
        Daemon --> ImageStore["产物存储（内容寻址）<br/>- vmlinux + initramfs (O(1))<br/>- 模板快照 S0 (O(1))<br/>- 任务镜像层 *.erofs (O(T))<br/>- Agent 镜像 *.erofs (O(A))"]
        Daemon --> InstanceStore["每 VM 实例状态<br/>- rw.ext4 (持久化可写层)<br/>- restore 暂存目录<br/>- audit.jsonl 与 timings"]
        Daemon --> NetMgr["宿主机网络<br/>网桥 + NAT + TAP 地址池"]
    end

    Daemon -->|基于 UDS 的 VMM REST API| VMM["Cloud Hypervisor（每 VM 独立进程）"]
    Daemon -->|基于 UDS 的 virtio-vsock| GuestAgent

    subgraph Guest["MicroVM 客户机（KVM 硬件隔离边界）"]
        GuestAgent["Guest Agent（initramfs 内 PID 1）<br/>- Netlink uevent 监听器<br/>- vsock RPC 服务端<br/>- 挂载、网卡配置与僵尸进程回收"]
        GuestAgent --> Sandbox["任务沙箱 (mount+PID ns / chroot)<br/>/ = overlayfs(lower=任务 EROFS 栈, upper=rw.ext4)<br/>/opt/agent = 只读 bind-mount (Agent EROFS)<br/>/proc, /sys, /dev, /dev/shm, lo, eth0"]
    end

    VMM -.->|virtio-blk-pci RO/RW| Guest
    VMM -.->|virtio-net-pci TAP| Guest
```

---

## 4. 存储与文件系统组合

### 4.1 产物复杂度

| 产物类型 | 可变性 | 数量级 | 用途 |
|---|---|---|---|
| 客户机内核 + 精简 `initramfs` | 不可变 | $O(1)$ | 启动 Linux 并直接以 PID 1 运行 Guest Agent（无需基础 OS 磁盘）。 |
| 模板快照 (`S0`) | 只读 | $O(1)$ | 已启动精简内核 + PID-1 Guest Agent 的冻结快照，随时等待接收热插拔设备。 |
| 任务镜像层 (`task-*.erofs`) | 只读 | $O(T)$（或共享 OCI 层） | 任务 rootfs 层（如 SWE-bench 的 `base`、`env`、`instance` 或独立完整 rootfs）。 |
| Agent 镜像 (`agent-*.erofs`) | 只读 | $O(A)$ | 自包含的 Agent Harness（如 `codex`、`claude-code`、Python/Node Harness）。 |
| 沙箱可写盘 (`rw.ext4`) | 可读写 | 每 VM 实例 1 份 | 持久化的 `overlayfs` `upperdir`/`workdir`，保存 Agent 与任务的全部写入。 |

### 4.2 客户机挂载拓扑

在 microVM 内部，块设备通过 `virtio-blk-pci` 的 `serial` 属性（`/sys/block/vdX/serial`）进行确定性识别：

| `virtio-blk-pci` Serial | 宿主机后端文件 | 模式 | 客户机挂载点 |
|---|---|---|---|
| `task-0` .. `task-(N-1)` | `layer_0.erofs` .. `layer_{N-1}.erofs` | RO | `/mnt/task/task-0` .. `/mnt/task/task-(N-1)` |
| `agent` | `<agent>.erofs` | RO | `/opt/agent` |
| `rw-scratch` | `vms/<id>/rw.ext4` | RW | `/mnt/rw`（包含 `/mnt/rw/upper` 和 `/mnt/rw/work`） |

Guest Agent 在 `/mnt/sandbox` 组装最终的沙箱根文件系统：

```text
mount -t overlay overlay \
  -o lowerdir=/mnt/task/task-(N-1):...:/mnt/task/task-0,upperdir=/mnt/rw/upper,workdir=/mnt/rw/work \
  /mnt/sandbox

# 沙箱内部所需的虚拟文件系统与运行时挂载
mount --bind /opt/agent /mnt/sandbox/opt/agent
mount -o remount,bind,ro /mnt/sandbox/opt/agent
mount -t sysfs sysfs /mnt/sandbox/sys
mount --rbind /dev /mnt/sandbox/dev             # 已携带 PID 1 的 /dev/pts
mount -t tmpfs tmpfs /mnt/sandbox/dev/shm
# /proc 在每次 Exec 子进程的新 PID 命名空间内单独挂载
```

### 4.3 宿主机页缓存与内存共享

- **磁盘页缓存共享：** 所有只读 EROFS 文件（`task-*.erofs`、`agent-*.erofs`）均在开启宿主机页缓存（`direct = false`）的情况下挂载。当 50 个 microVM 运行同一个 Agent 或共享同一个 SWE-bench `env` 层时，宿主机内核直接从共享页缓存提供热数据块。
- **内存 CoW 共享：** 模板快照恢复采用宿主机写时复制映射（`MAP_PRIVATE`，按需延迟缺页加载）。所有从模板恢复的 VM 共享未修改的客户机内核与 initramfs 内存页，仅在各自发生写入时才分配物理内存。

---

## 5. VM 生命周期与两条启动路径

控制面为每个 VM 维护严格的状态机：

```mermaid
stateDiagram-v2
    [*] --> Starting: boot / restore
    Starting --> Running: 客户机就绪且挂载完成
    Starting --> Failed: 发生错误
    Running --> Paused: pause
    Paused --> Running: resume
    Paused --> Paused: snapshot (生成快照产物)
    Running --> Stopping: shutdown
    Paused --> Stopping: shutdown
    Stopping --> Stopped: VMM 退出且资源已清理
    Failed --> Stopped: 清理完成
```

### 5.1 路径 A：直接冷启动（基线对比 & 模板构建）
1. 控制面分配 VM ID、TAP 网卡 + IP/MAC，并创建稀疏的 `rw.ext4`。
2. 启动 VMM 进程，配置内核、`initramfs`、`vsock`、TAP `virtio-net-pci` 以及挂载的 `virtio-blk-pci` 设备（任务 EROFS 层、Agent EROFS、`rw.ext4`）。
3. 启动 VM；内核直接以 PID 1（`/init`）执行 Guest Agent。
4. 宿主机通过 `virtio-vsock` 连接 Guest Agent，先触发沙箱 rootfs 挂载与校验，再配置网络，随后将 VM 标记为 `Running`。

### 5.2 路径 B：模板快照恢复 + 运行时热插拔（矩阵快速路径）

```mermaid
sequenceDiagram
    participant Daemon as 控制面守护进程
    participant VMM as Cloud Hypervisor
    participant Guest as Guest Agent (PID 1)

    Note over Daemon,Guest: 一次性模板快照构建
    Daemon->>VMM: 冷启动 kernel + initramfs + vsock（不含 task/agent/rw/net）
    VMM->>Guest: 启动内核 + guest-agent (PID 1)
    Daemon->>Guest: 等待就绪 + 清理页缓存 (DropCaches)
    Daemon->>VMM: Pause -> Snapshot (S0)

    Note over Daemon,Guest: 沙箱快速启动（可重复执行 10,000 次）
    Daemon->>Daemon: 准备每 VM 的 restore 暂存目录（符号链接 S0 内存/状态，重写 vsock 路径）
    Daemon->>Daemon: 分配 TAP + IP/MAC 并克隆稀疏 rw.ext4
    Daemon->>VMM: 启动 VMM 并执行 Restore(S0) [恢复后处于 Paused 状态]
    Daemon->>VMM: Resume
    par 运行时热插拔设备
        Daemon->>VMM: add-disk (task-0..N 只读 EROFS, agent 只读 EROFS, rw-scratch ext4)
        Daemon->>VMM: add-net (TAP + 唯一 MAC)
    end
    VMM-->>Guest: ACPI PCI 热插拔中断 -> 内核发出 uevent
    Guest->>Guest: Netlink 监听器按 serial 识别 vdX -> 立即挂载 EROFS/ext4
    Daemon->>Guest: 通过 vsock 发送 ReseedRng + MountSandbox + ConfigureNet
    Guest->>Guest: 重置 CRNG 熵池 + 组装 overlayfs + 只读 /opt/agent + 配置网卡
    Guest-->>Daemon: 返回 SandboxReady（携带客户机侧各阶段耗时）
```

### 5.3 快照图（Snapshot Graph）扩展模型
尽管当前 PoC 聚焦于单一通用模板 `S0`，快照在设计上依然建模为内容寻址的有向无环图（DAG）节点：
- **Tier 0（`S0`）：** 通用基础 OS 快照（$O(1)$）——不包含任务、Agent 或网络状态。
- **Tier 1（未来可选缓存层）：** 预热任务快照 `S(task_i)` 或预热组合快照 `S(task_i, agent_j)`（配合对应的 `rw.ext4` 写时复制副本），支持多轮 Rollout 评测中的快速分叉（Branching）与回放（Replay）。

---

## 6. 网络架构

沙箱默认具备完整的出站网络访问能力（例如 Agent 调用外部 LLM API）以及宿主机↔VM 互通能力：

- **宿主机网络平面：** 创建宿主机网桥（如 `matrixbr0`，`172.26.0.1/16`），开启 IPv4 转发和 `MASQUERADE` NAT 规则。
- **每 VM 独立配置：** 控制面为每个 VM 分配唯一的 `/16` IP、确定性 MAC 地址以及挂载到 `matrixbr0` 的宿主机 TAP 设备（`mtap-<short_id>`），并在网桥端口上启用隔离（`bridge link set dev mtap-<short_id> isolated on`），同时配合宿主机 `FORWARD` 丢弃 `matrixbr0 -> matrixbr0`（并将出站放行限定在宿主机上联口），同时阻断并发沙箱之间的 L2 直连与经宿主机路由的 L3 东西向互通，并保留网关与出站互联网访问。
- **彻底避免快照恢复的 IP/MAC 冲突：** 由于 `S0` 在制作快照时**不挂载任何网卡**，每个从快照恢复的 VM 都会通过 PCI 热插拔（`vm.add-net`）获得一块全新的 `virtio-net-pci` 网卡，再由 Guest Agent 配置其唯一 IP、默认网关和 `/etc/resolv.conf`，避免并发克隆体之间的网络地址冲突。
- **回环网络（Loopback）：** 客户机启用 `lo`（`127.0.0.1`）并写入 `/etc/hosts`，确保依赖本地端口绑定的测试套件正常工作。

---

## 7. 沙箱执行与自包含 Agent 打包

### 7.1 无需 `dockerd` 的容器级执行环境
为了在 microVM 内部无需运行 Docker 守护进程即可高保真运行 OCI/SWE-bench 任务镜像：
- **保留 OCI 元数据：** 导入任务镜像时提取 `Env`、`WorkingDir` 以及（完整 OCI 导入时的）`User`，保存为随任务 EROFS 一起存放的轻量清单文件（`manifest.json`）。*（当前 PoC 基于已准备好的 rootfs 目录构建；OCI tar 白名单删除文件/opaque 目录转换与非 root `User` 强制执行作为后续生产扩展。）*
- **执行隔离边界：** 命令运行在以 `/mnt/sandbox` 为根的新挂载命名空间 + PID 命名空间内（`clone` / 自重执行 helper + `chroot` / `MS_MOVE`），并在子进程 PID 命名空间内重新挂载 `/proc`，同时将 `/opt/agent/bin`（或清单指定的 `bin_dir`）前置到 `PATH` 并注入任务自身的 `Env` 与 `WorkingDir`。
- **完整的虚拟文件系统：** 在运行命令前挂载 `/sys`、`/dev`、`/dev/pts`、`/dev/fd`（及 `/dev/std{in,out,err}`）、`/dev/shm`（`tmpfs`，Python `multiprocessing` / `pytest` 必需）以及子命名空间独立的 `/proc`。

### 7.2 自包含（Hermetic）Agent Harness 镜像
Agent Harness 必须能够在异构任务发行版（Ubuntu 18.04–24.04、Debian、Alpine）上稳定运行：
- **原生静态二进制**（如 Rust 版 `codex-musl`、独立版 Claude Code `musl` 构建）：直接放入 `/opt/agent/bin`。
- **依赖运行时的 Harness**（Node.js 或 Python Agent）：将其私有运行时（`/opt/agent/runtime/node` 或可重定位的 `python-build-standalone` venv）与包装脚本一并打包进 `agent.erofs`，绝不依赖任务镜像自带的运行时。若需让 glibc 链接的运行时在 musl/Alpine 任务发行版中运行，请使用静态构建，或通过打包的私有 ELF 加载器（`ld-linux` + `--library-path` / `patchelf`）调用。
- **TLS 根证书：** 将 `ca-certificates.crt` 打包在 `/opt/agent/etc/ssl/` 内（通过 `SSL_CERT_FILE` 指向），确保即使在极简任务镜像中也能正常发起出站 HTTPS 请求。

---

## 8. 治理、审计与耗时遥测

### 8.1 治理与审计追踪
- **不可变性保障：** Agent Harness 代码（`/opt/agent`）和任务基础层在 VMM 块设备层与客户机挂载层均为双重只读，防止 Agent 篡改 Harness 逻辑或审计组件。
- **血缘溯源（Provenance）：** 每个 VM 实例记录均严格绑定 `(kernel, initramfs, template_snapshot, task_layers[], agent_image)` 的 SHA-256 摘要。
- **结构化审计日志：** 控制面以追加写入的 JSONL 格式记录每一次生命周期状态变更、设备挂载以及命令执行（时间戳、命令、退出码、输出摘要、耗时）。
- **宿主机侧网络策略执行（未来生产扩展）：** 由于所有 VM 流量都经由宿主机上的独立 TAP 设备进出，域名白名单、LLM 代理注入与出站策略均可在客户机外部（宿主机侧）强制执行，无需信任客户机内代码。

### 8.2 多维度耗时遥测
为了客观评估冷启动路径与快照热插拔路径的性能表现，系统在三个粒度上采集耗时数据：
1. **批处理总耗时：** 在并发度 $C$ 下启动 $K$ 个矩阵组合的墙钟总时间，以及吞吐量（sandboxes/sec）和 p50/p95/p99 延迟。
2. **单实例耗时：** 每个实例从接收请求到 `SandboxReady` 的端到端耗时。
3. **逐函数/逐阶段细分耗时：** 分别统计 `prepare_rw_disk`、`allocate_network`、`vmm_spawn`、`ch_vm_create` / `ch_vm_restore`、`ch_vm_boot` / `ch_vm_resume`、`ch_hotplug_disks`、`ch_hotplug_net`、`vsock_connect`、`guest_mount_devices`、`guest_mount_overlay`、`guest_configure_net` 以及各生命周期操作（`pause`、`resume`、`snapshot`、`shutdown`）的耗时。请求到就绪的启动延迟与包含命令执行和关机的完整批处理循环分开报告。
