# Stage 2：暂停与恢复（Pause & Resume）生命周期

## 背景上下文
请阅读 [../DESIGN.md](../DESIGN.md)，并确保 Stage 1 的所有验收标准均已通过。

## 目标
在 `matrix-core`、`matrixvmd` 和 `matrixvm` 中完整实现 `pause` 与 `resume` 生命周期管理，包含严格的状态机校验、审计日志与耗时遥测。

## 实现任务

### 1. `matrix-core`（`ch.rs`）
新增 Cloud Hypervisor REST 客户端方法：
- `vm_pause(&self)` → `PUT /api/v1/vm.pause`
- `vm_resume(&self)` → `PUT /api/v1/vm.resume`

### 2. `matrixvmd`
新增 HTTP 接口：
- `POST /v1/vms/{id}/pause`：
  - 校验当前状态必须为 `Running`（否则返回 `409 Conflict`）。
  - 记录耗时 Span（`validate_state`、`ch_vm_pause`、`persist_state`）。
  - 将状态更新为 `Paused`，持久化 `vm.json`，向 `audit.jsonl` 追加 `vm_paused`，向 `timings.jsonl` 追加耗时记录。
- `POST /v1/vms/{id}/resume`：
  - 校验当前状态必须为 `Paused`（否则返回 `409 Conflict`）。
  - 记录耗时 Span（`validate_state`、`ch_vm_resume`、`vsock_ping_verify`、`persist_state`）。
  - 在 `ch_vm_resume` 成功后立即将状态持久化为 `Running`（防止后续 `vsock_ping_verify` 失败导致 `vm.json` 仍错误显示 `Paused`），向 `audit.jsonl` 追加 `vm_resumed`，向 `timings.jsonl` 追加耗时记录。
- 确保在 VM 处于 `Paused` 状态时，`POST /v1/vms/{id}/exec` 返回 `409 Conflict`。
- 确保 `POST /v1/vms/{id}/shutdown` 在 `Running` 和 `Paused` **两种状态**下都能干净关机并回收资源：若处于 `Paused`，先短暂 `vm_resume` → `GuestRequest::Shutdown`（刷新 `rw.ext4` 脏页）→ `vm_shutdown` → `vmm_shutdown`（若客户机 RPC 超时，在 `audit.jsonl` 中记录未刷盘强制关机告警后再兜底 `vm_shutdown` + `vmm_shutdown`）。

### 3. `matrixvm` CLI
新增命令：
- `matrixvm pause <vm-id>`（打印状态与逐函数耗时明细）
- `matrixvm resume <vm-id>`（打印状态与逐函数耗时明细）

## 验收标准
- [ ] 启动一台沙箱 VM（`Running`），通过 `exec` 检查客户机状态或启动后台任务。
- [ ] `matrixvm pause <id>` 将 VM 切换为 `Paused` 并输出耗时明细。
- [ ] 在 `Paused` 状态下重复调用 `matrixvm pause <id>` 或调用 `matrixvm exec <id> -- ...` 返回明确的状态冲突错误。
- [ ] `matrixvm resume <id>` 将 VM 恢复为 `Running` 并输出耗时明细，随后 `matrixvm exec <id> -- ...` 可继续正常执行，文件系统状态与网络连接保持完整。
- [ ] 在沙箱内写入文件后立即 `pause`，再直接对 `Paused` 状态的 VM 执行 `matrixvm shutdown <id>`：确认干净退出（无残留 VMM 进程或 TAP 设备），**且**写入的文件已持久化保存在 `vms/<id>/rw.ext4` 中。
- [ ] `audit.jsonl` 与 `timings.jsonl` 正确记录了 `pause` 与 `resume` 操作。
