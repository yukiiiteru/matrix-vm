# 分阶段实现计划

本目录包含面向编码 Agent 的、自包含的分阶段实现提示文档，请严格按顺序执行。

在开始任何阶段前，请先阅读：
- [ARCHITECTURE.md](../ARCHITECTURE.md) — 系统架构与目标
- [DECISIONS.md](../DECISIONS.md) — 架构选型理由与约束
- [DESIGN.md](../DESIGN.md) — 具体 Rust 工作区结构、API、协议与数据格式

## 执行顺序

1. **[Stage 0 — 宿主机依赖清单、内核与 VM 资产准备](stage-0-setup.md)：** 安装/校验全部宿主机依赖（Cloud Hypervisor `v55.0`、`erofs-utils`、Rust `musl` 目标、内核编译工具），编译客户机 `vmlinux.bin`（`ch-7.2.8` `ch_defconfig` + `CONFIG_EROFS_FS=y`），准备 `initramfs.cpio.gz` 打包脚本与 `template-rw.ext4`，配置宿主机网桥与 NAT，并准备离线测试夹具。
2. **[Stage 1 — 启动、关机、镜像管理与耗时遥测](stage-1-boot-shutdown.md)：** 实现 Cargo 工作区（`matrix-core`、`matrixvmd`、`matrixvm`、静态 PID-1 `matrix-guest-agent`）、镜像构建命令（`create-task`、`create-agent`）、冷启动（含 TAP 网络 + 堆叠只读 EROFS + 持久化 `rw.ext4` + `overlayfs` + 命名空间 `chroot`）、`exec`、`shutdown`，以及完整的逐函数耗时与审计日志。
3. **[Stage 2 — 暂停与恢复](stage-2-pause-resume.md)：** 在 `matrix-core`、`matrixvmd` 和 `matrixvm` 中新增 `pause` 与 `resume` 生命周期操作、状态校验、耗时记录与验证测试。
4. **[Stage 3 — 模板快照、快照恢复 + PCI 热插拔与矩阵压测](stage-3-snapshot-hotplug.md)：** 实现模板快照、并发 `restore` 与 `virtio-blk-pci`/`virtio-net-pci` 热插拔、PID-1 `matrix-guest-agent` 内的 netlink uevent 即刻挂载，以及用于对比冷启动与快照热插拔性能的 `matrixvm bench`。

## 指导原则
本项目为 **PoC**。优先采用简单、直接、可验证的实现，避免不必要的过度抽象。务必完成并验证第 $N$ 阶段的所有验收标准后，再进入第 $N+1$ 阶段。
