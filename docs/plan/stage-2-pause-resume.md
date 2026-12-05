# Stage 2: Pause & Resume Lifecycle

## Context
Read [../DESIGN.md](../DESIGN.md) and ensure all Stage 1 acceptance criteria pass before starting.

## Goal
Add full `pause` and `resume` lifecycle support across `matrix-core`, `matrixvmd`, and `matrixvm` with strict state validation, audit logging, and timing telemetry.

## Implementation Tasks

### 1. `matrix-core` (`ch.rs`)
Add Cloud Hypervisor REST client methods:
- `vm_pause(&self)` → `PUT /api/v1/vm.pause`
- `vm_resume(&self)` → `PUT /api/v1/vm.resume`

### 2. `matrixvmd`
Add HTTP endpoints:
- `POST /v1/vms/{id}/pause`:
  - Validate current state is `Running` (return `409 Conflict` otherwise).
  - Record spans (`validate_state`, `ch_vm_pause`, `persist_state`).
  - Update state to `Paused`, persist `vm.json`, append `vm_paused` to `audit.jsonl` and timing to `timings.jsonl`.
- `POST /v1/vms/{id}/resume`:
  - Validate current state is `Paused` (return `409 Conflict` otherwise).
  - Record spans (`validate_state`, `ch_vm_resume`, `vsock_ping_verify`, `persist_state`).
  - Persist state as `Running` immediately after `ch_vm_resume` succeeds (so a subsequent `vsock_ping_verify` failure never leaves `vm.json` falsely saying `Paused`), append `vm_resumed` to `audit.jsonl` and timing to `timings.jsonl`.
- Ensure `POST /v1/vms/{id}/exec` rejects requests when state is `Paused` (`409 Conflict`).
- Ensure `POST /v1/vms/{id}/shutdown` works cleanly from **both** `Running` and `Paused` states: if `Paused`, briefly `vm_resume` → `GuestRequest::Shutdown` (to flush dirty `rw.ext4` pages) → `vm_shutdown` → `vmm_shutdown` (if guest RPC times out, log an unflushed forced-stop warning in `audit.jsonl` before falling back to `vm_shutdown` + `vmm_shutdown`).

### 3. `matrixvm` CLI
Add commands:
- `matrixvm pause <vm-id>` (prints status + per-function timing breakdown)
- `matrixvm resume <vm-id>` (prints status + per-function timing breakdown)

## Acceptance Criteria
- [ ] Boot a sandbox VM (`Running`), start a background counter or inspect guest uptime via `exec`.
- [ ] `matrixvm pause <id>` transitions VM to `Paused` and prints timing breakdown.
- [ ] Calling `matrixvm pause <id>` again or `matrixvm exec <id> -- ...` while paused returns a clear state error.
- [ ] `matrixvm resume <id>` transitions VM back to `Running`, prints timing breakdown, and `matrixvm exec <id> -- ...` continues working with full filesystem state and network connectivity intact.
- [ ] Write a file inside the sandbox, immediately `pause`, then `matrixvm shutdown <id>` directly on the `Paused` VM: verify it exits cleanly (no leaked VMM process or TAP interface) **and** the written file is persisted in `vms/<id>/rw.ext4`.
- [ ] `audit.jsonl` and `timings.jsonl` record both `pause` and `resume` operations.
