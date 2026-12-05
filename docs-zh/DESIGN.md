# Matrix-VM PoC 详细设计规格

本文档定义了 Rust PoC（`matrix-core`、`matrixvmd`、`matrixvm`、`matrix-guest-agent`）的具体实现规格。实现应保持精简、聚焦 PoC 目标，**避免过度设计**。

---

## 1. Cargo 工作区结构

```text
matrix-vm/
├── Cargo.toml                  # Rust workspace 根目录
├── docs/                       # 英文架构、ADR、设计与分阶段计划
├── docs-zh/                    # 中文文档镜像
├── scripts/                    # 宿主机环境、内核/基础镜像构建与测试夹具脚本
└── crates/
    ├── matrix-core/            # 共享数据模型、CH 客户端、vsock 协议、存储、网络、遥测
    ├── matrixvmd/              # 控制面守护进程（基于 UDS 的 HTTP/JSON）
    ├── matrixvm/               # CLI 客户端
    └── matrix-guest-agent/     # 静态 musl PID-1 init（打包进 initramfs，负责 vsock RPC、挂载、netlink、exec）
```

### 各 Crate 职责划分
- **`matrix-core`**
  - `model`：`VmState`、`VmRecord`、`TaskManifest`、`AgentManifest`、`SnapshotRecord`。
  - `ch`：面向 Cloud Hypervisor REST API 的轻量级 HTTP/1.1-over-Unix-Socket 客户端。
  - `vsock`：长度前缀 JSON 帧协议（`[u32 BE len][json]`）及 Cloud Hypervisor 宿主机 UDS 握手协议（`CONNECT 5000\n` → `OK <port>\n`）。
  - `storage`：EROFS 构建（`mkfs.erofs`）、SHA-256 摘要计算、从 `template-rw.ext4` 克隆稀疏 `rw.ext4`。
  - `net`：网桥检查、IP 地址池分配（`172.26.0.2..172.26.255.254`）、确定性 MAC 生成、TAP 创建/挂载/清理。
  - `telemetry`：`SpanRecorder`（逐函数/逐阶段单调计时器）、`TimingReport`、`BenchSummary`（p50/p95/p99）、JSONL 格式 `AuditLogger`。
- **`matrixvmd`**
  - 维护内存与磁盘持久化的 VM 注册表、IP/TAP 分配器以及 Cloud Hypervisor 子进程句柄。
  - 在 `/run/matrix-vm/matrixvmd.sock` 上提供轻量 HTTP/JSON API（支持通过 `--socket` 配置，数据目录通过 `--data-dir` 配置，默认 `/var/lib/matrix-vm`）。
  - **宿主机权限：** 创建/挂载/删除 `mtap-*` TAP 接口时，若通过外部命令调用 `ip`/`bridge`，需以 root 运行 `matrixvmd`（推荐 PoC 做法，因为 `cap_net_admin+ep` 不会跨 `execve` 继承给 `ip`/`bridge`）；若以非 root + `cap_net_admin+ep` 运行，则必须使用进程内 TAP ioctl 与 netlink。
  - **ID 预留、失败回滚与启动恢复：** 启动时对 `<data-dir>/matrixvmd.lock` 获取独占 `flock`。原子创建 `vms/<id>/`（若已存在则返回 `409 Conflict`，防止覆盖已停止 VM 的 `rw.ext4` 或同名并发冲突），在分配 TAP/磁盘/VMM **之前**即以 `state: Starting` 持久化 `vm.json`，拉起 VMM 后立即写入其 PID，失败时仅回滚本请求创建的资源；守护进程启动时清理残留的 `matrixvmd.sock`，根据存活的 `Running`/`Paused` VM（经 `ch.sock` `vm.info` 校验）重建活跃 IP/TAP 占用表，对滞留在 `Starting`/`Stopping` 的 VM 经 `vms/<id>/ch.sock` 调用 `vmm.shutdown` 或扫描 `/proc/*/cmdline` 精确匹配 `vms/<id>/ch.sock` 后再 `SIGKILL`，随后清理死 PID 记录与孤立 `mtap-*`。
  - 在 `shutdown` 或守护进程退出时清理 TAP 设备与子进程。
- **`matrixvm`**
  - 基于 `clap` 的 CLI，通过 UDS 将请求发送给 `matrixvmd`，并以可读表格或 `--json` 格式输出结果（包含逐函数耗时表）。
- **`matrix-guest-agent`**
  - 静态编译的 Rust 二进制（`x86_64-unknown-linux-musl`），打包为 `<data-dir>/assets/initramfs.cpio.gz` 中的 `/init`。
  - 直接作为 **PID 1** 运行：挂载 `/proc`、`/sys`、`/dev`（`devtmpfs`）、`/dev/pts`，创建 `/dev/fd -> /proc/self/fd` 与 `/dev/std{in,out,err}` 符号链接，创建 `/mnt/{task,rw,sandbox}` 和 `/opt/agent`，运行集中式僵尸/`Exec` 子进程回收器（`SIGCHLD`），监听 `AF_VSOCK`（`VMADDR_CID_ANY`，端口 `5000`），通过 netlink（或内置静态 `ip`/ioctl）配置网卡，执行挂载/命令执行/关机 RPC，并在 Stage 3 启动 `NETLINK_KOBJECT_UEVENT` 监听线程实现热插拔即刻挂载。

---

## 2. 宿主机目录与状态布局

```text
<data-dir>/                         # 默认: /var/lib/matrix-vm（开发模式可用 ./data）
├── assets/
│   ├── vmlinux.bin                 # 客户机内核（ch-7.2.8 ch_defconfig + CONFIG_EROFS_FS=y）
│   ├── initramfs.cpio.gz           # 极简 initramfs（包含静态 matrix-guest-agent 作为 /init）
│   └── template-rw.ext4            # 预格式化空白稀疏 ext4（例如虚拟容量 2 GiB，实际约 1 MiB）
├── images/
│   ├── tasks/<name>/
│   │   ├── manifest.json           # { name, layers: [{path, sha256}], env, workdir, created_at }
│   │   └── layer-0.erofs           # （或引用共享层以支持 SWE-bench 多层栈）
│   └── agents/<name>/
│       ├── manifest.json           # { name, path, sha256, bin_dir, env, created_at }
│       └── agent.erofs
├── snapshots/<snap-name>/          # 创建后不可变（禁止覆盖同名快照）
│   ├── meta.json                   # { name, snapshot_sha256, parent, kernel_sha256, initramfs_sha256, created_at, is_template }
│   └── ch/                         # Cloud Hypervisor 原生快照输出目录
│       ├── config.json
│       ├── state.json
│       └── memory-ranges
└── vms/<vm-id>/
    ├── vm.json                     # 持久化 VmRecord（状态、pid、ip、mac、tap、各产物摘要）
    ├── ch.sock                     # Cloud Hypervisor API UDS
    ├── vsock.sock                  # Cloud Hypervisor virtio-vsock 宿主机 UDS
    ├── serial.log                  # 客户机内核与 PID-1 串口日志
    ├── rw.ext4                     # 每 VM 持久化可写 ext4（upperdir/workdir）
    ├── restore/                    # 仅 Stage 3：指向 state.json/memory-ranges 的符号链接 + 重写后的 config.json
    ├── audit.jsonl                 # 追加写入的结构化审计日志
    └── timings.jsonl               # 追加写入的所有生命周期操作耗时记录
```

---

## 3. CLI 命令行规格（`matrixvm`）

```bash
# 镜像管理（构建只读 EROFS + SHA-256 清单）
matrixvm image create-task <name> --from-dir <dir> [--base-layer <erofs>...] [--env K=V]... [--workdir /testbed]
matrixvm image create-agent <name> --from-dir <dir> [--bin-dir /opt/agent/bin] [--env K=V]...
matrixvm image list

# Stage 1：冷启动与关机
matrixvm boot --task <name> --agent <name> [--vcpus 2] [--mem-mib 1024] [--name <id>]
matrixvm boot --template [--vcpus 2] [--mem-mib 1024] [--name <id>]   # 仅启动内核 + initramfs + vsock（用于制作模板快照 S0）
matrixvm exec <vm-id> [--workdir <dir>] [--env K=V]... -- <cmd...>
matrixvm shutdown <vm-id>
matrixvm list
matrixvm status <vm-id> [--timings]

# Stage 2：暂停与恢复
matrixvm pause <vm-id>
matrixvm resume <vm-id>

# Stage 3：快照、快照恢复 + 热插拔、矩阵压测
matrixvm snapshot <vm-id> --name <snap-name>
matrixvm restore --snapshot <snap-name> --task <name> --agent <name> [--name <id>]
matrixvm bench --mode <cold|restore|compare> \
  --tasks <t1,t2,...> --agents <a1,a2,...> \
  [--snapshot <snap-name>] [--concurrency 4] [--cmd "<verify cmd>"] [--json]
```

---

## 4. 守护进程 HTTP-over-UDS API（`matrixvmd`）

所有接口均返回 JSON，并在生命周期操作响应中包含 `timing: OperationTiming`。

| 方法与路径 | 用途 | 请求体 |
|---|---|---|
| `POST /v1/images/tasks` | 构建/注册任务 EROFS 镜像栈 | `{ name, from_dir, base_layers[], env[], workdir }` |
| `POST /v1/images/agents` | 构建/注册 Agent EROFS 镜像 | `{ name, from_dir, bin_dir, env[] }` |
| `GET /v1/images` | 列出所有任务与 Agent 镜像清单 | — |
| `POST /v1/vms/boot` | 冷启动沙箱 VM 或模板 VM | `{ id?, template, task?, agent?, vcpus, mem_mib }` |
| `POST /v1/vms/{id}/shutdown` | 优雅关机并清理 TAP/进程 | `{}` |
| `POST /v1/vms/{id}/pause` | 暂停运行中的 VM | `{}` |
| `POST /v1/vms/{id}/resume` | 恢复已暂停的 VM | `{}` |
| `POST /v1/vms/{id}/snapshot` | 对已暂停（或自动暂停的）VM 制作快照 | `{ name }` |
| `POST /v1/vms/restore` | 恢复模板快照并热插拔磁盘与网卡 | `{ id?, snapshot, task, agent }` |
| `POST /v1/vms/{id}/exec` | 在沙箱 rootfs 内执行命令 | `{ cmd[], env[], workdir?, timeout_secs? }` |
| `GET /v1/vms` | 列出所有 VM | — |
| `GET /v1/vms/{id}` | 获取 VM 详情、状态与历史耗时 | — |

---

## 5. Cloud Hypervisor 集成细节

### 5.1 使用的 REST 接口（经由 `vms/<id>/ch.sock`）
- `PUT /api/v1/vm.create` — 配置 `payload.kernel`、`payload.initramfs`、`payload.cmdline`、`cpus`、`memory`、`disks`、`net`、`vsock`、`serial`。
- `PUT /api/v1/vm.boot` — 启动 vCPU。
- `PUT /api/v1/vm.pause` / `PUT /api/v1/vm.resume` — 冻结/解冻 vCPU。
- `PUT /api/v1/vm.snapshot` — `{ "destination_url": "file://<snapshots>/.tmp-<name>-<rand>/ch" }`（先创建 `<tmp>/ch/`，完成后再通过 `rename()` 原子发布）。
- `PUT /api/v1/vm.restore` — `{ "source_url": "file://<vms>/<id>/restore", "memory_restore_mode": "CopyOnWrite", "prefault": false }`。
- `PUT /api/v1/vm.add-disk` — 热插拔 `DiskConfig { path, image_type: "Raw", readonly, direct: false, serial }`。
- `PUT /api/v1/vm.add-net` — 热插拔 `NetConfig { tap, mac }`。
- `PUT /api/v1/vm.shutdown` — 停止客户机 VM。
- `PUT /api/v1/vmm.shutdown` — 干净退出 `cloud-hypervisor` VMM 进程（注意：仅调用 `vm.shutdown` **不会**让 VMM 进程退出！）。

### 5.2 关键配置规范
1. **内核 + `initramfs` 直接启动（无基础根磁盘）：** 配置 `payload.kernel = "<assets>/vmlinux.bin"`、`payload.initramfs = "<assets>/initramfs.cpio.gz"`、`payload.cmdline = "console=ttyS0 rdinit=/init"`。由于不挂载基础 OS 磁盘，从 `S0` 并发恢复的多台克隆 VM 不存在共享根盘状态，绝不会相互损坏。
2. **必填 `image_type: "Raw"` 与确定性块设备 `serial`（`v55.0`）：**
   Cloud Hypervisor `v55.0` 要求在 `vm.create` 与 `vm.add-disk` 中为所有文件型磁盘指定 `"image_type": "Raw"`：
   - 任务 EROFS 层：`serial = "task-0"`、`"task-1"`、...、`"task-(N-1)"`（`image_type: "Raw", readonly: true, direct: false`）
   - Agent EROFS：`serial = "agent"`（`image_type: "Raw", readonly: true, direct: false`）
   - 持久化可写盘：`serial = "rw-scratch"`（`image_type: "Raw", readonly: false, direct: false`）
3. **写时复制（CoW）内存恢复与模板快照守卫（`v55.0`）：**
   - `vm.restore` 若省略 `memory_restore_mode`，在 `v55.0` 中默认为 `"Copy"`（立即拷贝，不共享内存）。必须显式传入 `"memory_restore_mode": "CopyOnWrite", "prefault": false`（配合私有文件映射内存 `shared: false`）以确保并发克隆体共享未修改的快照内存页。
   - `POST /v1/vms/restore` 在分配资源前**必须**拒绝 `is_template == false` 的快照，并校验保存的 `config.json` 中 `disks` 与 `net` 均为空。
4. **并发快照恢复暂存目录（`vms/<id>/restore/`）：**
   - 符号链接 `state.json` → `<snapshot>/ch/state.json`
   - 符号链接 `memory-ranges` → `<snapshot>/ch/memory-ranges`（零拷贝！）
   - 复制 `<snapshot>/ch/config.json` 并重写：
     - `vsock.socket` → `<vms>/<id>/vsock.sock`
     - `serial.file` → `<vms>/<id>/serial.log`
5. **优雅关机以保障 `rw.ext4` 持久化：**
   - 直接调用 `vm.shutdown` 会在客户机内存中仍存在未刷盘的 ext4 脏页时立刻停止 vCPU。
   - 关机流程：若 VM 处于 `Paused` 状态则先短暂 `vm_resume`；经由 `vsock` 发送 `GuestRequest::Shutdown`（停止接收新 `Exec`、等待活跃 `Exec` 完成，按由深到浅顺序仅卸载实际创建的挂载点——`/mnt/sandbox/opt/agent`、`/mnt/sandbox/dev/shm`、`/mnt/sandbox/dev/pts`、`/mnt/sandbox/dev`、`/mnt/sandbox/sys`、`/mnt/sandbox`、`/mnt/rw`——再调用 `sync()`；对无盘 `--template` VM 仅等待并 `sync()`）；随后依次调用 `PUT /api/v1/vm.shutdown` 与 `PUT /api/v1/vmm.shutdown`，等待 VMM 进程退出（仅超时时 `SIGKILL` 兜底，并在客户机 RPC 超时时记录未刷盘强制关机告警）。
6. **宿主机 `virtio-vsock` 连接协议：**
   - 客户机固定监听 `AF_VSOCK`、`VMADDR_CID_ANY`、端口 `5000`（VM 配置 `cid: 3`）。
   - 宿主机连接 Unix Socket `<vms>/<id>/vsock.sock`，发送 ASCII 文本 `"CONNECT 5000\n"`，读取一行响应并校验以 `"OK "` 开头，随后进行长度前缀 JSON 帧通信。
   - 注意：已建立的 `vsock` 连接不会在快照/恢复周期中保持存活；宿主机在 `vm.resume` 后必须重新发起新的 `vsock` 连接。

---

## 6. Guest Agent 协议与行为（`matrix-guest-agent`）

### 6.1 帧格式
`vsock` 流上的每条消息格式为：
```text
[4 字节大端 u32 长度 N][N 字节 UTF-8 JSON]
```

### 6.2 请求 / 响应定义（按 `"type"` 字段区分的 JSON）

```rust
// 请求（Host -> Guest）
enum GuestRequest {
    Ping,
    DropCaches,
    ReseedRng { seed_hex: String }, // 先 RNDADDENTROPY 再 RNDRESEEDCRNG（两者均须成功）
    ConfigureNet {
        ip_cidr: String,      // 例如 "172.26.0.10/16"
        gateway: String,      // 例如 "172.26.0.1"
        dns: Vec<String>,     // 例如 ["1.1.1.1", "8.8.8.8"]
        mac: Option<String>,  // 若提供则按 MAC 精准匹配新热插拔的网卡
    },
    MountSandbox {
        task_serials: Vec<String>, // 自底向上排列: ["task-0", "task-1", ...]
        agent_serial: String,      // "agent"
        agent_bin_dir: String,     // 例如 "/opt/agent/bin"（来自 AgentManifest）
        rw_serial: String,         // "rw-scratch"
        default_env: Vec<String>,  // 来自任务与 Agent 清单
        default_workdir: String,   // 例如 "/testbed" 或 "/"
    },
    Exec {
        cmd: Vec<String>,
        env: Vec<String>,
        workdir: Option<String>,
        timeout_secs: Option<u64>,
    },
    Shutdown, // 拒绝新 exec，等待活跃 exec，由深到浅卸载已建挂载点，sync()
}

// 响应（Guest -> Host）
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

### 6.3 沙箱挂载、网络与执行流程
1. **设备发现与即时挂载：**
   - **Stage 1（冷启动）：** 收到 `MountSandbox` 时扫描 `/sys/block/vd*/serial`，先 `mkdir -p` 创建目标目录，再将各 `task-*` 以 `-t erofs -o ro` 挂载到 `/mnt/task/<serial>`，`agent` 以 `-t erofs -o ro` 挂载到 `/opt/agent`，`rw-scratch` 以 `-t ext4` 挂载到 `/mnt/rw`。
   - **Stage 3（热插拔）：** 后台线程监听 `NETLINK_KOBJECT_UEVENT`（组播组 `1`），过滤 `SUBSYSTEM=block`、`ACTION=add` 且 `DEVTYPE=disk`（忽略分区事件），读取 `/sys/block/<dev>/serial`、`mkdir -p` 并**立刻挂载**至 `/mnt/task/<serial>`、`/opt/agent` 或 `/mnt/rw`，将耗时记入共享的 `MountedRegistry`。当 `MountSandbox` 到达时，已挂载设备直接跳过（0 ms），在途设备通过条件变量短暂等待。
2. **OverlayFS、虚拟文件系统与统一 RPC 顺序（`/mnt/sandbox`）：**
   - Stage 1 与 Stage 3 统一按 **`MountSandbox` → `ConfigureNet`** 的顺序调用（确保写入 DNS 时 `/mnt/sandbox/etc` 已存在）。
   - `MountSandbox`：创建 `/mnt/rw/upper` 和 `/mnt/rw/work`，在 `/mnt/sandbox` 挂载 `overlayfs`（`lowerdir=/mnt/task/task-(N-1):...:/mnt/task/task-0,upperdir=/mnt/rw/upper,workdir=/mnt/rw/work`），分两步将 `/opt/agent` 只读 bind-mount 至 `/mnt/sandbox/opt/agent`（先 `MS_BIND`，再 `MS_BIND | MS_REMOUNT | MS_RDONLY`），并挂载 `/sys`、`/dev`（`--rbind`，已携带 PID 1 的 `/dev/pts`，**不要**重复挂载第二个 `devpts`）与 `/dev/shm`（`tmpfs`）。*（注意：不在此处挂载 `/proc`，而是在每次 `Exec` 子进程的新 PID 命名空间内重新挂载！）*
   - `ConfigureNet`：启用 `lo` 与匹配的 virtio 网卡，配置 IP/掩码与默认路由，并同时写入 `/etc/` 与 `/mnt/sandbox/etc/` 下的 `hosts`（`127.0.0.1 localhost`）和 `resolv.conf`（**写入前先 `unlink` 已有符号链接**，防止 Ubuntu `systemd-resolved` 悬空软链导致 `ENOENT`）。
3. **命令执行（`Exec`）与集中式子进程回收器：**
   - **禁止**在共享/处理线程中先 `unshare(CLONE_NEWPID)` 再 `fork()`（首个子进程退出后该线程后续 `fork()` 会永久返回 `ENOMEM`），也应避免在多线程进程（含 netlink 线程）的 `fork()` 与 `execve()` 之间运行任意 Rust 分配代码。
   - 正确做法：通过**自重执行 helper**（`/init --exec-child ...`，或 `clone(CLONE_NEWNS | CLONE_NEWPID | SIGCHLD)`）启动子进程。在自重执行 helper 中：
     1. 调用 `unshare(CLONE_NEWNS | CLONE_NEWPID)` 后再 **`fork()` 一次**，使内层子进程以 PID 1 真正进入新 PID 命名空间。由该 helper 负责执行 `timeout_secs` 超时控制：超时后向内层子进程发送 `SIGKILL`（终止内层 PID 1 会自动清理整个子命名空间及所有后代进程）、回收子进程并返回超时状态。
     2. 在内层子进程中：将挂载设为私有（`MS_REC | MS_PRIVATE`），通过 `chdir("/mnt/sandbox")` + `chroot(".")` + `chdir("/")` 切换根目录（可选先 `mount(".", "/", NULL, MS_MOVE, NULL)`；注意外层根为 `initramfs` 时 `pivot_root(2)` 会返回 `EINVAL`），重新挂载 `proc` 到 `/proc`，**先**合并任务/Agent/请求 `env`，再将 `agent_bin_dir`（如 `/opt/agent/bin`）前置到合并后的 `PATH`，切换 `workdir` 并 `execvp(cmd)`。
   - **集中式 `SIGCHLD` 回收器（无竞态）：** PID 1 运行单一回收器，并用互斥锁保护“派生子进程 + 注册到 `active_exec_pids`”（避免极短命子进程在注册前被回收丢弃）；命中已注册 PID 时投递退出状态，未命中的孤儿僵尸进程直接静默回收。
   - *（PoC 范围说明：Stage 1 基于已准备好的 rootfs 目录构建任务镜像；OCI tar 白名单删除文件/opaque 目录转换及非 root `User` 强制执行作为后续生产扩展。）*

---

## 7. 遥测与审计数据格式

### 7.1 单次操作耗时（`timings.jsonl`）
每次操作均记录宿主机总墙钟耗时、宿主机侧 Span（`start_ms` 相对宿主机请求起始时间）以及客户机侧 Span（使用客户机单调时钟，记录 `duration_ms` 与客户机局部 `guest_offset_ms`，无需宿主机↔客户机时钟同步）：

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

### 7.2 基准压测报告（`matrixvm bench`）
输出内容包括：
- **批处理总耗时**（`total_batch_ms`）及吞吐量（`instances_per_sec`）。
- **单实例耗时明细**（实例 ID、`(task, agent)`、`total_ms` 及各关键函数 Span）。
- **逐函数聚合统计**（按 Span 名称统计所有实例的 `min`、`mean`、`p50`、`p95`、`max`；在 `--mode compare` 模式下并排展示 `cold` 与 `restore` 的加速比）。

### 7.3 审计日志（`audit.jsonl`）
以追加 JSONL 格式记录：
- `vm_created` / `vm_restored`（包含 `task_sha256s`、`agent_sha256`、`snapshot_name`、`ip`、`mac`）
- `vm_paused` / `vm_resumed` / `vm_snapshotted` / `vm_shutdown`
- `exec_completed`（`cmd`、`workdir`、`exit_code`、`duration_ms`）
