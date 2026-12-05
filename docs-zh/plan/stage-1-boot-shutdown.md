# Stage 1：启动、关机、镜像管理与耗时遥测

## 背景上下文
请阅读 [../ARCHITECTURE.md](../ARCHITECTURE.md) 与 [../DESIGN.md](../DESIGN.md)，并确认 Stage 0 生成的资产已位于 `<data-dir>/assets/` 下。

## 目标
实现核心 Rust 工作区（`matrix-core`、`matrixvmd`、`matrixvm`、`matrix-guest-agent`），完整支持：
1. 创建并列出任务镜像（堆叠只读 EROFS）与 Agent 镜像（只读 EROFS）。
2. 冷启动 Cloud Hypervisor microVM，使用 `vmlinux.bin` + `initramfs.cpio.gz`（PID-1 `matrix-guest-agent`），包含完整网络访问、堆叠任务 EROFS 层、Agent EROFS、持久化 `rw.ext4` 与 `virtio-vsock`。
3. 通过 PID-1 `matrix-guest-agent` 在客户机内挂载并组装沙箱 rootfs，在挂载 + PID 命名空间内（`chroot` / `MS_MOVE`）执行命令（且 `/opt/agent/bin` 已加入 `PATH`），验证写入持久化到 `rw.ext4`，并实现干净关机。
4. 记录并输出批处理总耗时、单实例耗时、逐函数/逐阶段细分耗时以及 JSONL 审计日志。

## 范围界定（本阶段暂不实现 Pause/Resume 与 Snapshot/Hotplug）
Stage 1 聚焦于 **镜像管理 + 冷启动 + Exec + 关机 + 耗时遥测**。

## 实现任务

### 1. Cargo 工作区与 `crates/matrix-core`
创建根 `Cargo.toml` 工作区，包含以下成员：
- `crates/matrix-core`
- `crates/matrixvmd`
- `crates/matrixvm`
- `crates/matrix-guest-agent`

在 `matrix-core` 中实现：
- **数据模型（`model.rs`）：** `VmState`（`Starting`、`Running`、`Paused`、`Stopping`、`Stopped`、`Failed`）、`VmRecord`、`TaskManifest`、`AgentManifest`、`OperationTiming`、`TimingSpan`、`AuditEvent`。
- **Cloud Hypervisor 客户端（`ch.rs`）：** 基于 Unix Domain Socket（`ch.sock`）的异步 HTTP/1.1 客户端，实现 `vm_create`（所有文件型磁盘均需传 `"image_type": "Raw"`）、`vm_boot`、`vm_shutdown`、`vmm_shutdown`（`PUT /api/v1/vmm.shutdown`）、`vm_info`。
- **Vsock 协议（`vsock.rs`）：**
  - 长度前缀 JSON 编解码（`[u32 BE len][json]`）。
  - `GuestRequest`（`Ping`、`MountSandbox`、`ConfigureNet`、`Exec`、`Shutdown`）与 `GuestResponse`。
  - 宿主机客户端连接 `vsock.sock`，完成 Cloud Hypervisor 握手（`CONNECT 5000\n` → `OK <port>\n`），并在客户机启动期间带退避重试。
- **存储管理（`storage.rs`）：**
  - `create_erofs(src_dir, dst_path)`：调用 `mkfs.erofs` 并计算 SHA-256。
  - `create_rw_disk(template_rw, dst_path)`：从 `template-rw.ext4` 稀疏克隆（`cp --sparse=always --reflink=auto` 或 Rust 稀疏复制）。
  - 读写 `TaskManifest`（支持 1..N 个 `layers`）与 `AgentManifest`。
- **网络管理（`net.rs`）：**
  - 从 `172.26.0.0/16` 分配唯一 IP 及确定性单播 MAC。
  - 创建 TAP `mtap-<short_id>`、启用并挂载到 `matrixbr0`，开启网桥端口隔离（`bridge link set dev mtap-<short_id> isolated on`），关机时彻底清理。
- **遥测与审计（`telemetry.rs`）：**
  - `SpanRecorder`：使用单调时钟记录每个函数/阶段的 `start_ms`、`duration_ms`、`source: Host | Guest`，生成 `OperationTiming`。
  - 追加写入 `audit.jsonl` 和 `timings.jsonl`。

### 2. Guest Agent（`crates/matrix-guest-agent` — `initramfs` 中的 PID 1）
- 使用 `x86_64-unknown-linux-musl` 静态编译（`cargo build --release --target x86_64-unknown-linux-musl -p matrix-guest-agent`），并通过 `scripts/build-initramfs.sh` 打包进 `<data-dir>/assets/initramfs.cpio.gz`。
- 直接作为 **PID 1（`/init`）**运行：
  - 启动时挂载 `proc` 到 `/proc`、`sysfs` 到 `/sys`、`devtmpfs` 到 `/dev`，创建 `/dev/pts`（`devpts`），建立 `/dev/fd -> /proc/self/fd` 与 `/dev/std{in,out,err} -> /proc/self/fd/{0,1,2}` 符号链接，并创建 `/mnt/task`、`/mnt/rw`、`/mnt/sandbox`、`/opt/agent`。
  - 运行**集中式 `SIGCHLD` 回收器**，用互斥锁保护派生与 `active_exec_pids` 注册（防止极短命子进程在注册前被丢弃，并静默回收孤儿僵尸进程）。
  - 绝不从 PID 1 panic 或意外退出（在 RPC 处理中捕获 panic；优雅处理 `Shutdown`）。
- 绑定 `AF_VSOCK`（`VMADDR_CID_ANY`，端口 `5000`），循环接受宿主机连接。
- 实现以下 RPC：
  - `Ping`：返回单调运行时间。
  - `MountSandbox`：
    - 扫描 `/sys/block/vd*/serial` 识别 `task-0..N`、`agent`、`rw-scratch`，先 `mkdir -p` 挂载点目录。
    - 将每个 `task-*` 以只读 `erofs` 挂载到 `/mnt/task/<serial>`。
    - 将 `agent` 以只读 `erofs` 挂载到 `/opt/agent`。
    - 将 `rw-scratch` 以 `ext4` 挂载到 `/mnt/rw`，创建 `/mnt/rw/upper` 和 `/mnt/rw/work`。
    - 在 `/mnt/sandbox` 挂载 `overlayfs`（`lowerdir` 自顶向下排列：`task-(N-1):...:task-0`，`upperdir=/mnt/rw/upper`，`workdir=/mnt/rw/work`）。
    - 分两步将 `/opt/agent` bind-mount 至 `/mnt/sandbox/opt/agent`（先 `MS_BIND`，再 `MS_BIND | MS_REMOUNT | MS_RDONLY`）。
    - 挂载 `/sys`、`/dev`（`--rbind`，已携带 PID 1 的 `/dev/pts`，**不要**重复挂载第二个 `devpts`）与 `/dev/shm`（`tmpfs`）。*（不要在此挂载 `/proc`，而是在每次 `Exec` 子进程的新 PID 命名空间内重新挂载！）*
    - 返回客户机侧细分耗时（`guest_mount_devices`、`guest_mount_overlay`、`guest_mount_virtfs`）。
  - `ConfigureNet`：启用 `lo` 并按 MAC 或 `/sys/class/net` 中首个非 `lo` 网卡定位 virtio 网卡，直接通过 netlink（如 `rtnetlink` crate 或 netlink/ioctl 系统调用，无需外部 `iproute2` 二进制）配置 IP/掩码与默认网关，并同时写入 `/etc/` 与 `/mnt/sandbox/etc/` 的 `hosts` 和 `resolv.conf`（**写入前先 `unlink` 已有符号链接**）。
  - `Exec`：
    - 通过**自重执行 helper**（`/init --exec-child ...`）或 `clone(CLONE_NEWNS | CLONE_NEWPID | SIGCHLD)` 派生子进程，避免修改父线程命名空间（`ENOMEM` 问题）及在多线程 `fork()` 后运行 Rust 分配代码。
    - 在自重执行 helper 中：调用 `unshare(CLONE_NEWNS | CLONE_NEWPID)` 后再 **`fork()` 一次**，使内层子进程以 PID 1 进入新 PID 命名空间，并由该 helper 负责 `timeout_secs` 超时（超时向内层子进程发 `SIGKILL` 清理整个内层命名空间与所有后代进程并回收）；在内层子进程中将挂载设为私有（`MS_REC | MS_PRIVATE`），通过 `chdir("/mnt/sandbox")` + `chroot(".")` + `chdir("/")` 切换根目录（可选先 `MS_MOVE` 到 `/`），**重新挂载 `proc` 到 `/proc`**，**先**合并任务/Agent/请求 `env`，再将 `agent_bin_dir`（来自 `MountSandbox`）前置到合并后的 `PATH`，切换 `workdir` 并返回 `{ exit_code, stdout, stderr, duration_ms }`。
  - `Shutdown`：停止接收新 `Exec`，等待活跃 `Exec` 完成，按由深到浅顺序仅卸载实际创建的挂载点（`/mnt/sandbox/opt/agent`、`/mnt/sandbox/dev/shm`、`/mnt/sandbox/dev/pts`、`/mnt/sandbox/dev`、`/mnt/sandbox/sys`、`/mnt/sandbox`、`/mnt/rw`），最后调用 `sync()`（无盘 `--template` VM 仅等待并 `sync()`）。

### 3. 守护进程（`crates/matrixvmd`）
- 监听 Unix Socket（`--socket`，默认 `/run/matrix-vm/matrixvmd.sock`）的 HTTP/JSON 服务，支持 `--data-dir`（默认 `/var/lib/matrix-vm`）与 `--ch-bin`。
- 实现 `docs-zh/DESIGN.md` 中定义的接口：
  - `POST /v1/images/tasks`、`POST /v1/images/agents`、`GET /v1/images`
  - `POST /v1/vms/boot`：
    - 原子创建 `vms/<id>/`（若已存在则返回 `409 Conflict`），在分配资源前先以 `Starting` 状态持久化 `vm.json`，拉起 VMM 后立即写入 PID，失败时仅回滚本请求创建的资源。
    - 支持 `--template` 模式：仅启动 `vmlinux.bin` + `initramfs.cpio.gz` + `vsock`（跳过网络分配、`rw.ext4`、`MountSandbox` 和 `ConfigureNet`，并拒绝在模板 VM 上执行 `exec`）。
    - 常规模式挂载所有磁盘时传 `"image_type": "Raw"`，并统一按 **`MountSandbox` → `ConfigureNet`** 顺序调用（与 Stage 3 一致）。
  - `POST /v1/vms/{id}/exec`（拒绝模板 VM）
  - `POST /v1/vms/{id}/shutdown`：先经由 `vsock` 发送 `GuestRequest::Shutdown`（刷盘并卸载 `rw.ext4`），再依次调用 `PUT /api/v1/vm.shutdown` 与 `PUT /api/v1/vmm.shutdown`，等待 VMM 退出（仅超时时 `SIGKILL` 兜底），最后清理 TAP。
  - `GET /v1/vms`、`GET /v1/vms/{id}`
- 守护进程启动恢复：对 `<data-dir>/matrixvmd.lock` 获取独占 `flock`，清理残留 `matrixvmd.sock`，根据存活的 `Running`/`Paused` VM（经 `ch.sock` `vm.info` 校验）重建活跃 IP/TAP 占用表，对滞留在 `Starting`/`Stopping` 的 VM 通过 `vms/<id>/ch.sock` 调用 `vmm.shutdown` 或扫描 `/proc/*/cmdline` 精确匹配 `vms/<id>/ch.sock` 后再 `SIGKILL`，最后清理死 PID 记录和孤立 `mtap-*` 接口。
- 记录 `boot` 的逐函数耗时：
  `prepare_rw_disk`、`allocate_network`、`vmm_spawn`、`ch_vm_create`、`ch_vm_boot`、`vsock_connect`、`guest_mount_sandbox`、`guest_configure_net`（并合并客户机侧子 Span）。
- 记录 `shutdown` 的逐函数耗时：
  `guest_shutdown_sync`、`ch_vm_shutdown`、`ch_vmm_shutdown`、`vmm_exit_wait`、`cleanup_network`。

### 4. CLI 客户端（`crates/matrixvm`）
实现以下命令：
- `matrixvm image create-task <name> --from-dir <dir> [--base-layer <erofs>...] [--env K=V]... [--workdir <dir>]`
- `matrixvm image create-agent <name> --from-dir <dir> [--bin-dir /opt/agent/bin] [--env K=V]...`
- `matrixvm image list`
- `matrixvm boot --task <name> --agent <name> [--vcpus 2] [--mem-mib 1024] [--name <id>]`
- `matrixvm boot --template [--vcpus 2] [--mem-mib 1024] [--name <id>]`
- `matrixvm exec <vm-id> [--workdir <dir>] [--env K=V]... -- <cmd...>`
- `matrixvm shutdown <vm-id>`
- `matrixvm list` / `matrixvm status <vm-id> [--timings]`

以清晰表格打印总耗时与逐函数耗时明细（并支持 `--json` 输出）。

## 验收标准
- [ ] `cargo build --workspace` 编译通过无报错。
- [ ] `matrixvm image create-task` 成功构建单层任务 EROFS 与双层堆叠任务 EROFS；`matrixvm image create-agent` 成功构建模拟 Agent EROFS。
- [ ] `matrixvm boot --task <t> --agent <a>` 成功冷启动 VM，打印总耗时与逐函数耗时明细，状态转为 `Running`。
- [ ] `matrixvm exec <id> -- which <agent-bin>` 解析为 `<agent_bin_dir>/<agent-bin>`，连续执行多次 `exec` 均成功（验证无 `ENOMEM` / `ECHILD` 问题且 `/proc` 仅显示沙箱内 PID），且在任务 rootfs 内运行模拟 Agent 成功。
- [ ] 向 `/opt/agent` 写入文件会返回只读文件系统错误（`EROFS`）。
- [ ] 向任务工作目录写入的文件在 `matrixvm shutdown <id>` 后依然**持久化保存**于宿主机 `vms/<id>/rw.ext4` 中（可通过 `debugfs` 或重新挂载验证）。
- [ ] 沙箱内出站网络正常（如可 `ping` 网关 `172.26.0.1` 并完成 DNS/HTTP 请求）。
- [ ] `vms/<id>/audit.jsonl` 与 `vms/<id>/timings.jsonl` 包含带产物 SHA-256 摘要的有效结构化记录。
- [ ] `matrixvm shutdown <id>` 干净终止 Cloud Hypervisor 进程并删除 `mtap-<short_id>`。
