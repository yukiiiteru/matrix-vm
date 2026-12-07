# matrix-vm

Matrix-vm is a Rust proof of concept for running a matrix of tasks and AI agent harnesses in Cloud Hypervisor microVMs. It combines deduplicated read-only EROFS task and agent images ($O(T + A)$) with a persistent sparse ext4 disk per VM (`overlayfs` upper layer) and a single universal diskless template snapshot (`S0`) supporting copy-on-write restore and PCI hotplug of the sandbox disks and network interface.

[2-Page Technical Memo (LaTeX)](docs/MEMO.tex) · [中文备忘录](docs-zh/MEMO.tex) · [English documentation](docs/) · [中文文档](docs-zh/) · [Implementation stages](docs/plan/README.md)

## Quickstart

### Prepare the host

On an x86_64 Linux host with KVM, install the dependencies and Cloud Hypervisor v55.0 using the [Stage 0 setup guide](docs/plan/stage-0-setup.md). Run these commands from the repository root.

```sh
./scripts/check-env.sh
sudo ./scripts/setup-net.sh
./scripts/build-kernel.sh
./scripts/build-rw-template.sh
./scripts/build-fixtures.sh

cargo build --release --workspace
cargo build --release --target x86_64-unknown-linux-musl -p matrix-guest-agent
./scripts/build-initramfs.sh \
  target/x86_64-unknown-linux-musl/release/matrix-guest-agent \
  data/assets/initramfs.cpio.gz
```

### Start the daemon (with optional live dashboard) and register images

Start `matrixvmd` as root so it can attach TAP interfaces to `matrixbr0`. Pass `--web-addr 127.0.0.1:8080` to enable the read-only live observability dashboard on loopback (`http://127.0.0.1:8080`; keep it bound to loopback since it is unauthenticated):

```sh
sudo ./target/release/matrixvmd \
  --data-dir "$PWD/data" \
  --web-addr 127.0.0.1:8080
```

Use a second terminal in the repository root to register the offline fixtures:

```sh
for task in task-alpha task-beta; do
  sudo ./target/release/matrixvm image create-task "$task" \
    --from-dir "data/fixtures/tasks/$task"
done
for agent in mock-codex mock-claude; do
  sudo ./target/release/matrixvm image create-agent "$agent" \
    --from-dir "data/fixtures/agents/$agent"
done
```

### Snapshot, restore, interact, persist, and benchmark

```sh
# 1. Create a universal diskless template snapshot (S0)
sudo ./target/release/matrixvm run --template --name template-s0 --vcpus 1 --mem-mib 256
sudo ./target/release/matrixvm snapshot template-s0 --name base-s0
sudo ./target/release/matrixvm shutdown template-s0

# 2. Restore a sandbox from S0 + hotplug task/agent/rw/net
sudo ./target/release/matrixvm restore --snapshot base-s0 \
  --task task-alpha --agent mock-codex --name sandbox-demo
sudo ./target/release/matrixvm exec sandbox-demo -- mock-codex
sudo ./target/release/matrixvm exec -it sandbox-demo -- /bin/sh

# 3. Persistent rw.ext4 survives shutdown -> start; remove deletes all local VM state
sudo ./target/release/matrixvm shutdown sandbox-demo
sudo ./target/release/matrixvm start sandbox-demo
sudo ./target/release/matrixvm exec sandbox-demo -- cat /testbed/result.txt
sudo ./target/release/matrixvm remove --force sandbox-demo

# 4. Built-in cold vs. restore comparison
sudo ./target/release/matrixvm bench --mode compare --snapshot base-s0 \
  --tasks task-alpha,task-beta --agents mock-codex,mock-claude \
  --concurrency 2 --vcpus 1 --mem-mib 256 --cmd 'test -r /testbed/task.txt'
```

### Configurable 3-way benchmark & offline HTML report

Run [scripts/bench-report.py](scripts/bench-report.py) to benchmark the **dynamic-loading baseline** (cold boot + HTTP `.tar.gz` transfer & unpack into `rw.ext4`) against **cold boot + EROFS** and **snapshot restore + PCI hotplug**, along with agent EROFS build times, storage deduplication, change cost, and a 1,000 × 10 projection. It writes `report.json` and a self-contained offline `report.html`.

**Offline 2×2 fixtures** (runnable immediately after the quickstart above):

```sh
sudo ./scripts/bench-report.py \
  --tasks task-alpha,task-beta \
  --agents mock-codex,mock-claude \
  --snapshot base-s0 \
  --concurrency 2 --vcpus 1 --mem-mib 256 \
  --cmd 'test -r /testbed/task.txt'
```

**Real SWE-bench Lite tasks + hermetic harnesses** (requires `erofs-utils` supporting `--tar=f --ungzip --aufs`, Docker Hub access, and registered hermetic agent images):

```sh
# 1. Import the first 5 SWE-bench Lite tasks
sudo python3 scripts/import-swebench.py

# 2. Build and register hermetic agent images (see "Packaging Hermetic Agent Images" below)
# sudo ./target/release/matrixvm image create-agent <agent-name> \
#   --from-dir /path/to/agent-staging \
#   --env SSL_CERT_FILE=/opt/agent/etc/ssl/ca-certificates.crt

# 3. Run the 3-way benchmark (--create-snapshot builds the 2-vCPU/1024-MiB template on first run)
sudo ./scripts/bench-report.py \
  --tasks swe-astropy-12907,swe-astropy-14182,swe-django-10914,swe-django-10924,swe-django-11001 \
  --agents codex-cli,claude-code-glibc,deepseek-harness-node24 \
  --snapshot base-s0-1g --create-snapshot \
  --concurrency 3 --vcpus 2 --mem-mib 1024 \
  --cmd '(command -v codex >/dev/null && codex --version || (command -v claude >/dev/null && claude --version) || dsh --version) && (python -c "import astropy" 2>/dev/null || python -c "import django")'
```

## Packaging Hermetic Agent Images

Agent images are mounted read-only at `/opt/agent` inside every sandbox, with `/opt/agent/bin` prepended to `PATH`. Because task images vary widely in OS, glibc, and Node.js versions, each agent directory should be **hermetic** (self-contained):

```text
agent-staging/
├── bin/<entrypoint>             # Executable CLI or wrapper script (on PATH)
├── lib/                         # Optional: bundled ld-linux-x86-64.so.2 + .so deps
├── app/ or node/                # Optional: standalone runtime + npm/Python payload
└── etc/ssl/ca-certificates.crt  # CA bundle for HTTPS API calls
```

Register any staging directory with:

```sh
sudo ./target/release/matrixvm image create-agent <name> \
  --from-dir /path/to/agent-staging \
  --bin-dir /opt/agent/bin \
  --env SSL_CERT_FILE=/opt/agent/etc/ssl/ca-certificates.crt
```

### Reference Recipes

All three real harnesses can be installed via `npm` (or copied directly from your host `PATH` if already installed). For any dynamically linked binary, use `ldd` to bundle its loader and shared libraries into `lib/`:

```sh
# Helper: copy a binary's ELF interpreter and shared libraries into <staging>/lib
bundle_libs() {
  bin="$1"; libdir="$2"
  mkdir -p "$libdir"
  ldd "$bin" | awk '/=> \// {print $3} /^\t\// {print $1}' | xargs -r cp -L -t "$libdir"
}
```

1. **Static / self-contained binary (e.g., `codex-cli` from `@openai/codex`):**
   Install via `npm install -g @openai/codex` (or locate the vendor `codex` binary from `PATH`):
   ```sh
   mkdir -p /tmp/agent-codex/{bin,etc/ssl}
   # Copy the native codex binary (from PATH or @openai/codex's vendor directory)
   cp -L "$(readlink -f "$(command -v codex)")" /tmp/agent-codex/bin/codex
   cp /etc/ssl/certs/ca-certificates.crt /tmp/agent-codex/etc/ssl/ca-certificates.crt
   sudo ./target/release/matrixvm image create-agent codex-cli \
     --from-dir /tmp/agent-codex \
     --env SSL_CERT_FILE=/opt/agent/etc/ssl/ca-certificates.crt
   ```
   *(If `command -v codex` resolves to an npm JS shim rather than the native binary, copy the native `codex` executable from the installed `@openai/codex` package's `vendor/x86_64-unknown-linux-musl/codex/codex` directory instead.)*

2. **Dynamically linked glibc binary (e.g., `claude-code-glibc` from `@anthropic-ai/claude-code`):**
   Install via `npm install -g @anthropic-ai/claude-code` (or copy the native glibc binary from `PATH` / `@anthropic-ai/claude-code-linux-x64`):
   ```sh
   mkdir -p /tmp/agent-claude/{bin,lib,etc/ssl}
   cp -L "$(readlink -f "$(command -v claude)")" /tmp/agent-claude/bin/claude.real
   bundle_libs /tmp/agent-claude/bin/claude.real /tmp/agent-claude/lib
   cp /etc/ssl/certs/ca-certificates.crt /tmp/agent-claude/etc/ssl/ca-certificates.crt
   cat > /tmp/agent-claude/bin/claude <<'EOF'
   #!/bin/sh
   exec /opt/agent/lib/ld-linux-x86-64.so.2 \
     --library-path /opt/agent/lib \
     /opt/agent/bin/claude.real "$@"
   EOF
   chmod +x /tmp/agent-claude/bin/claude
   sudo ./target/release/matrixvm image create-agent claude-code-glibc \
     --from-dir /tmp/agent-claude \
     --env SSL_CERT_FILE=/opt/agent/etc/ssl/ca-certificates.crt
   ```

3. **Node.js CLI harness (e.g., `deepseek-harness-node24` from `@deepseek-ai/dsh`):**
   Extract the official standalone Linux x64 Node.js `v24.x` tarball (avoid distro `/usr/bin/node`, which may reference external `/usr/share/nodejs` builtins) into `node/`, bundle `node`'s shared libraries with `bundle_libs`, install `@deepseek-ai/dsh` via `npm`, and add a wrapper:
   ```sh
   mkdir -p /tmp/agent-dsh/{bin,lib,node,app,etc/ssl}
   tar -xJf node-v24.*-linux-x64.tar.xz --strip-components=1 -C /tmp/agent-dsh/node
   bundle_libs /tmp/agent-dsh/node/bin/node /tmp/agent-dsh/lib
   npm install --prefix /tmp/agent-dsh/app @deepseek-ai/dsh
   cp /etc/ssl/certs/ca-certificates.crt /tmp/agent-dsh/etc/ssl/ca-certificates.crt
   cat > /tmp/agent-dsh/bin/dsh <<'EOF'
   #!/bin/sh
   exec /opt/agent/lib/ld-linux-x86-64.so.2 \
     --library-path /opt/agent/lib \
     /opt/agent/node/bin/node /opt/agent/app/node_modules/.bin/dsh "$@"
   EOF
   chmod +x /tmp/agent-dsh/bin/dsh
   sudo ./target/release/matrixvm image create-agent deepseek-harness-node24 \
     --from-dir /tmp/agent-dsh \
     --env SSL_CERT_FILE=/opt/agent/etc/ssl/ca-certificates.crt
   ```

## Running tests

```sh
# Rust workspace unit tests (24 tests across matrix-core, matrix-guest-agent, matrixvm, matrixvmd)
cargo test --workspace

# Benchmark runner & HTML report unit tests (15 tests, no KVM required)
python3 -B -m unittest scripts/test_bench_report.py
```

## Measured benchmark results

Measured on a 24-core x86_64 Linux 7.3 host with KVM, 30 GiB RAM, NVMe SSD, Cloud Hypervisor `v55.0`, and warm host page cache.

### Offline 2×2 fixtures (`concurrency=2`, `1 vCPU`, `256 MiB`)

| Mode | Mean launch (ms) | p50 launch (ms) | p95 launch (ms) | Batch (ms) | Instances/s |
| --- | ---: | ---: | ---: | ---: | ---: |
| Cold boot + EROFS | 688.70 | 690.30 | 694.22 | 1609.46 | 2.49 |
| Snapshot restore + PCI hotplug | 149.55 | 151.46 | 163.61 | 523.31 | 7.64 |
| **Speedup** | **4.61×** | **4.56×** | **4.24×** | **3.08×** | **3.07×** |

### Real-world SWE-bench Lite (5 tasks × 3 real agent harnesses = 15 combinations)

Imported the first 5 SWE-bench Lite OCI images via [scripts/import-swebench.py](scripts/import-swebench.py) (`swe-astropy-12907`, `swe-astropy-14182`, `swe-django-10914`, `swe-django-10924`, `swe-django-11001` — 11 stacked RO EROFS layers each; 21 unique layers across 55 references; **4.40 GiB unique** vs. **13.46 GiB naive** on-disk EROFS = **67.3% saved**, $1 - 4.40/13.46$) paired with 3 real hermetic agent harnesses (`codex-cli`, `claude-code-glibc`, `deepseek-harness-node24`). Every VM verified both the agent CLI (`--version`) and the task's Conda Python environment (`import astropy` / `import django`) at `2 vCPU`, `1024 MiB` (**15/15 passed, 0 failures** across all modes and concurrency levels):

| Mode | Concurrency | Mean launch (ms) | p50 (ms) | p95 (ms) | Instances/s | Per-VM agent dup |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Dynamic loading baseline (cold boot + `.tar.gz` load) | `c=3` | 9,478.30 *(848.7 boot + 8,629.6 load)* | 5,776.21 | 20,671.98 | 0.24 | 800.6 MiB |
| Cold boot + EROFS | `c=3` | 839.13 | 838.03 | 861.60 | 2.49 | **0 B** |
| **Snapshot restore + 13 PCI hotplugs** | `c=3` | **288.19** | **290.97** | **314.58** | **3.58** | **0 B** |
| Dynamic loading baseline (full burst stress) | `c=15` | 13,038.19 *(1,315.9 boot + 11,722.3 load)* | 9,524.57 | 25,498.52 | 0.57 | 800.6 MiB |
| Cold boot + EROFS (full burst stress) | `c=15` | 1,357.82 | 1,374.57 | 1,548.42 | 6.71 | **0 B** |
| **Snapshot restore + 13 PCI hotplugs (stress)** | `c=15` | **455.55** | **459.93** | **481.03** | **9.84** | **0 B** |

- **Restore vs. Dynamic loading:** **32.9×** faster mean launch ($9{,}478 / 288$, **97.0%** cut) / **65.7×** faster p95 at `c=3`; **28.6×** faster mean / **53.0×** faster p95 / **17.3×** higher throughput at `c=15` (baseline uses Python `tarfile` streaming unpack + `chmod` + `du` under warm host cache).
- **Restore vs. Cold EROFS (baseline-independent):** **2.91×** faster mean ($839 / 288$) at `c=3` and **2.98×** faster ($1{,}358 / 456$) at `c=15`.
- **Change cost (host `mkfs.erofs` + SHA-256):** 1-harness rebuild takes **0.35–2.63 s** (`codex-cli` 284 MiB / 348 ms, `claude-code-glibc` 1,008 MiB / 1,167 ms, `deepseek-harness-node24` 1,096 MiB / 2,628 ms); 1-task delta layer conversion (75–593 MiB EROFS) takes **0.48–3.20 s** — with 0 template snapshot rebuilds.

## What Is Real vs. Simplified / Mocked

- **Real:** Cloud Hypervisor `v55.0` KVM microVMs, custom `ch-7.2.8` kernel with `CONFIG_EROFS_FS=y`, static musl PID-1 guest agent over `vsock`, CoW memory snapshots, runtime `virtio-blk-pci` & `virtio-net-pci` hotplug, `overlayfs` over persistent sparse `rw.ext4`, TAP + isolated bridge + NAT, interactive PTY (`exec -it`), real SWE-bench Lite OCI images, real agent harnesses (`codex-cli`, `claude-code`, `deepseek-harness`), live read-only web dashboard, and `audit.jsonl` / `timings.jsonl` telemetry.
- **Simplified / Mocked for PoC scope:** Single-host local daemon (no distributed scheduler or remote S3/OCI CAS streaming), offline synthetic `task-alpha`/`mock-codex` fixtures for quick CI-free smoke tests, no multi-tenant IAM/auth, and no automatic layer garbage collection.
