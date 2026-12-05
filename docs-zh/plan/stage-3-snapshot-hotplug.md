# Stage 3：模板快照、快照恢复 + PCI 热插拔与矩阵压测

## 背景上下文
请阅读 [../ARCHITECTURE.md](../ARCHITECTURE.md)、[../DECISIONS.md](../DECISIONS.md) 和 [../DESIGN.md](../DESIGN.md)，并确保 Stage 1 与 Stage 2 的所有验收标准均已通过。

## 目标
实现矩阵快速启动路径：
1. 对一台已启动的通用模板 VM 制作快照（`S0`：`vmlinux.bin` + 内含 PID-1 `matrix-guest-agent` 的 `initramfs.cpio.gz` + `vsock`，**不含**任务/Agent/可写盘，也**不含**网卡）。
2. 基于 `S0` 以零拷贝 CoW 内存并发恢复新沙箱 VM，并在运行时进行 **PCI 热插拔**（通过 `vm.add-disk` 热插拔堆叠任务 EROFS 层、Agent EROFS、持久化 `rw.ext4`；通过 `vm.add-net` 热插拔独立 TAP/MAC 网卡）。
3. 在 `matrix-guest-agent` 中增加 `NETLINK_KOBJECT_UEVENT` 监听线程，收到内核块设备热插拔事件后立即挂载磁盘，随后完成 `overlayfs` 组装、网卡配置与 RNG 熵池重置。
4. 实现 `matrixvm bench`，对多任务 × 多 Agent 矩阵对比**冷启动**与**快照恢复 + 热插拔**性能，输出批处理总耗时、单实例耗时与逐函数聚合统计。

## 实现任务

### 1. `matrix-core`（`ch.rs` & `vsock.rs`）
新增 Cloud Hypervisor REST 客户端方法：
- `vm_snapshot(dest_dir)` → `PUT /api/v1/vm.snapshot`（`destination_url: "file://<dest_dir>"`）
- `vm_restore(staged_dir)` → `PUT /api/v1/vm.restore`（`source_url: "file://<staged_dir>"`，**`memory_restore_mode: "CopyOnWrite"`**，`prefault: false`）——注意：在 Cloud Hypervisor `v55.0` 中若省略 `memory_restore_mode`，默认使用立即拷贝 `"Copy"`！
- `vm_add_disk(disk_config)` → `PUT /api/v1/vm.add-disk`（`{ path, image_type: "Raw", readonly, direct: false, serial }`）——`v55.0` 必填 `"image_type": "Raw"`！
- `vm_add_net(net_config)` → `PUT /api/v1/vm.add-net`（`{ tap, mac }`）

新增 `GuestRequest` 变体：
- `DropCaches`
- `ReseedRng { seed_hex: String }`

### 2. Guest Agent 热插拔监听器（`crates/matrix-guest-agent`）
- 启动时拉起后台线程监听 `NETLINK_KOBJECT_UEVENT`（协议号 `15`，组播组 `1`）。
- 收到 `SUBSYSTEM=block`、`ACTION=add` 且 `DEVTYPE=disk`（忽略分区）的 `vd*` 设备事件时：
  - 读取 `/sys/block/<dev>/serial`，在共享 `MountedMap` 互斥锁下先抢占 `serial -> Mounting`（若已为 `Mounting`/`Mounted` 则跳过，避免 netlink 监听与兜底 `/sys/block` 扫描重复挂载），并 `mkdir -p` 目标挂载目录。
  - **立即执行挂载**：
    - `task-*` → `mount -t erofs -o ro /dev/<dev> /mnt/task/<serial>`
    - `agent` → `mount -t erofs -o ro /dev/<dev> /opt/agent`
    - `rw-scratch` → `mount -t ext4 /dev/<dev> /mnt/rw`
  - 将状态更新为 `Mounted { mount_start_ms, mount_duration_ms }`（或 `Failed(err)`）并唤醒 `Condvar` 等待者；若发生 netlink `ENOBUFS` 溢出，重新扫描 `/sys/block` 补齐未认领的 serial。
- 更新 `MountSandbox` 处理逻辑：
  - 在条件变量上等待（带超时，如 5 秒），直到所有请求的 `task_serials`、`agent_serial`、`rw_serial` 均达到 `Mounted` 状态（先执行一次带锁抢占的 `/sys/block` 扫描以兼容冷启动或预挂载场景）。
  - 组装 `overlayfs`、只读 `/opt/agent` bind-mount 与虚拟文件系统挂载，并返回 uevent 自动挂载耗时与 overlayfs 组装耗时。
- 实现 `DropCaches`（`sync` + 向 `/proc/sys/vm/drop_caches` 写入 `"3"`）与 `ReseedRng`：先通过 **`RNDADDENTROPY`** 混入 32 字节宿主机种子，再通过 **`RNDRESEEDCRNG`** 强制内核立即重置 CRNG（两个 `ioctl` 均须成功才返回 `Ok`）。
- 确保 `ConfigureNet` 能按 MAC 匹配新热插拔出来的网卡（如有必要短暂等待 `/sys/class/net/*/address` 或 netlink `SUBSYSTEM=net` 事件出现），并配置 IP、默认路由与 DNS。
- 重新静态编译 `musl` 版 `matrix-guest-agent`，并通过 `scripts/build-initramfs.sh` 重新打包 `<data-dir>/assets/initramfs.cpio.gz`。

### 3. 守护进程快照与恢复（`crates/matrixvmd`）
- **`POST /v1/vms/{id}/snapshot`（`{ name }`）：**
  - 若 `<data-dir>/snapshots/<name>` 已存在则返回 `409 Conflict`（快照发布后不可变）。
  - 若 VM 处于 `Running`，先通过 `vsock` 调用 `DropCaches`，再执行 `vm_pause`，并**将 `vm.json` 更新为 `Paused` 且向 `audit.jsonl` 追加 `vm_paused`**。
  - 在临时目录 `<data-dir>/snapshots/.tmp-<name>-<rand>/` 中暂存：先 `mkdir -p <tmp>/ch/`，调用 `vm_snapshot` 输出到 `<tmp>/ch/`，写入 `<tmp>/meta.json`（记录快照名、`snapshot_sha256`、`kernel_sha256`、`initramfs_sha256`、`is_template`、`created_at`），再通过 `rename()` 原子发布到 `<data-dir>/snapshots/<name>`（目标已存在则返回 `409`，出错时删除 `<tmp>`，不阻塞后续重试）。
  - 记录耗时 Span（`guest_drop_caches`、`ch_vm_pause`、`ch_vm_snapshot`）与审计事件 `vm_snapshotted`。
- **`POST /v1/vms/restore`（`{ id?, snapshot, task, agent }`）：**
  0. **校验与预留：** 若 `meta.is_template == false` 或保存的 `config.json` 包含任何 `disks` 或 `net`，返回 `400/409` 拒绝。原子创建 `vms/<id>/`（若已存在则返回 `409 Conflict`），在分配资源**之前**即以 `Starting` 持久化 `vms/<id>/vm.json`（记录 `snapshot` 与 `snapshot_sha256`），拉起 VMM 后立即写入 PID，失败时仅回滚本请求创建的资源！
  1. `stage_restore_dir`：创建 `vms/<id>/restore/`，符号链接 `snapshots/<snap>/ch/` 下的 `state.json` 与 `memory-ranges`，复制 `config.json` 并重写 `vsock.socket` → `vms/<id>/vsock.sock` 以及 `serial.file` → `vms/<id>/serial.log`。
  2. `prepare_rw_disk`：从 `template-rw.ext4` 稀疏克隆 `vms/<id>/rw.ext4`。
  3. `allocate_network`：分配唯一 IP/MAC 并创建挂载至 `matrixbr0` 的 TAP `mtap-<short_id>`。
  4. `vmm_spawn`：启动 `cloud-hypervisor --api-socket vms/<id>/ch.sock`。
  5. `ch_vm_restore`：调用 `PUT /api/v1/vm.restore`（`memory_restore_mode: "CopyOnWrite"`，`prefault: false`）。
  6. `ch_vm_resume`：调用 `PUT /api/v1/vm.resume`。
  7. `ch_hotplug_disks`：依次调用 `vm_add_disk`（`image_type: "Raw"`）热插拔所有任务 EROFS 层（`task-0..N`）、`agent` EROFS 及 `rw.ext4`（`rw-scratch`）。
  8. `ch_hotplug_net`：调用 `vm_add_net` 热插拔新 TAP 与 MAC。
  9. `vsock_connect`：向 `vms/<id>/vsock.sock` 建立全新 `vsock` 连接。
  10. `guest_reseed_rng` + `guest_mount_sandbox` + `guest_configure_net`（统一顺序：先 `MountSandbox` 后 `ConfigureNet`；将客户机侧 Span 合并进 `OperationTiming`）。
  11. 更新 VM 状态为 `Running`，持久化 `vm.json`，写入 `audit.jsonl` 与 `timings.jsonl`。

### 4. CLI 与矩阵压测（`crates/matrixvm`）
- 新增 `matrixvm snapshot <vm-id> --name <snap-name>`
- 新增 `matrixvm restore --snapshot <snap-name> --task <name> --agent <name> [--name <id>]`
- 新增 `matrixvm bench --mode <cold|restore|compare> --tasks <t1,t2,...> --agents <a1,a2,...> [--snapshot <snap-name>] [--concurrency 4] [--cmd "<verify cmd>"] [--json]`：
  - 以限定并发度（`--concurrency`）启动全部 `tasks × agents` 组合。
  - 若指定 `--cmd`，在每个就绪沙箱中通过 `exec` 执行验证命令，随后干净关闭所有 VM。
  - 输出报告包含：
    1. **请求到就绪（request-to-ready）启动延迟指标**（与 exec/shutdown 分离）以及**完整批处理墙钟耗时**与吞吐量（VMs/sec）
    2. **单实例耗时明细表**（VM ID、task、agent、启动耗时 ms、执行耗时 ms、关机耗时 ms、各关键阶段耗时）
    3. **逐函数延迟聚合表**（每个宿主机/客户机 Span 的 `min`、`mean`、`p50`、`p95`、`max`）
    4. `--mode compare` 时在相同缓存条件下并排对比 `cold` 与 `restore`，客观报告实测加速比。

## 验收标准
- [ ] `matrixvm boot --template` → `matrixvm snapshot <id> --name base-s0` 能成功生成不可变模板快照（并拒绝覆盖已有 `base-s0` 或恢复非模板快照）。
- [ ] `matrixvm restore --snapshot base-s0 --task <t> --agent <a>` 通过 PCI 热插拔成功启动就绪沙箱；客户机 netlink 监听器无需人工干预即自动挂载热插拔磁盘。
- [ ] 从同一份 `base-s0` 快照**并发恢复 4 台及以上 VM** 全部成功，并满足：
  - 验证 CoW 文件内存映射生效（`/proc/<vmm-pid>/smaps` 中可见 `memory-ranges` 以 `MAP_PRIVATE`/共享页方式映射）
  - 无共享根盘损坏风险（未挂载基础根盘——完全从 `initramfs` 启动）
  - 每个克隆实例拥有独立不冲突的 IP/MAC、出站网络正常，且克隆实例之间东西向互通被阻断
  - 每个克隆实例拥有宿主机上独立的持久化 `rw.ext4`（实例 A 的写入不会出现在实例 B 中）
  - 经 `ReseedRng` 后各克隆实例的 CRNG 输出互不相同
- [ ] `matrixvm bench --mode compare --tasks t1,t2 --agents a1,a2 --snapshot base-s0 --concurrency 2` 以 0 失败完成，所有 VM 干净退出（无残留进程与 TAP），并分开输出请求到就绪启动延迟、完整批处理耗时、单实例耗时与逐函数明细，对比 `cold` 与 `restore`。
- [ ] 更新仓库根目录 `README.md`，补充快速上手命令与本机实测压测结果示例。
