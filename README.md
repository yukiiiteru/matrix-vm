# matrix-vm

Matrix-vm is a Rust proof of concept for running a matrix of tasks and agents in Cloud Hypervisor microVMs. It combines read-only EROFS task and agent images with a persistent ext4 disk per VM. A diskless template snapshot supports copy-on-write restore, followed by PCI hotplug of the sandbox disks and network interface.

[English documentation](docs/) · [中文文档](docs-zh/) · [Implementation stages](docs/plan/README.md)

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

### Start the daemon and register images

Start the daemon as root so it can attach TAP interfaces to `matrixbr0`.

```sh
sudo ./target/release/matrixvmd --data-dir "$PWD/data"
```

Use a second terminal in the repository root to register the offline fixtures.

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

### Snapshot, restore, and benchmark

Create a diskless template at the size used for cold launches in the benchmark. The snapshot command pauses the template VM, which you can shut down once the snapshot is saved.

```sh
sudo ./target/release/matrixvm boot --template --name template-s0 --vcpus 1 --mem-mib 256
sudo ./target/release/matrixvm snapshot template-s0 --name base-s0
sudo ./target/release/matrixvm shutdown template-s0

sudo ./target/release/matrixvm restore --snapshot base-s0 \
  --task task-alpha --agent mock-codex --name sandbox-demo
sudo ./target/release/matrixvm exec sandbox-demo -- mock-codex
sudo ./target/release/matrixvm shutdown sandbox-demo

sudo ./target/release/matrixvm bench --mode compare --snapshot base-s0 \
  --tasks task-alpha,task-beta --agents mock-codex,mock-claude \
  --concurrency 2 --vcpus 1 --mem-mib 256 --cmd 'test -r /testbed/task.txt'
```

Compare mode runs cold boot first and restore second. Restore inherits the snapshot's CPU and memory settings. Reuse the same VM size in both modes and record the host cache conditions when reporting comparisons.

The launch table measures each request through VM readiness. Batch duration includes exec and shutdown, and throughput counts successful instances per second. Percentiles interpolate between adjacent samples. Add `--json` for per-instance timings and raw host and guest spans.

## Measured benchmark results

Measured on a 24-core x86_64 Linux 7.3 host with KVM, Cloud Hypervisor `v55.0`, and warm host page cache (`--tasks task-alpha,task-beta --agents mock-codex,mock-claude --concurrency 2 --vcpus 1 --mem-mib 256 --cmd 'test -r /testbed/task.txt'`):

| Mode | Mean launch (ms) | p50 launch (ms) | p95 launch (ms) | Batch (ms) | Instances/s |
| --- | ---: | ---: | ---: | ---: | ---: |
| Cold boot | 688.70 | 690.30 | 694.22 | 1609.46 | 2.49 |
| Snapshot restore + PCI hotplug | 149.55 | 151.46 | 163.61 | 523.31 | 7.64 |
| **Speedup** | **4.61×** | **4.56×** | **4.24×** | **3.08×** | **3.07×** |

Key per-function mean latencies on the restore path:
- `ch_vm_restore` (`CopyOnWrite`): **11.45 ms**, `ch_vm_resume`: **1.25 ms**
- `ch_hotplug_disks` (task EROFS + agent EROFS + `rw.ext4`): **0.89 ms**, `ch_hotplug_net`: **0.64 ms**
- `prepare_rw_disk`: **5.77 ms**, `guest_reseed_rng`: **0.08 ms**, `guest_mount_sandbox`: **7.95 ms**, `guest_configure_net`: **1.29 ms**

### Real-world SWE-bench Lite (5 tasks × 3 real agent harnesses = 15 combinations)

Imported the first 5 SWE-bench Lite images (`swe-astropy-12907`, `swe-astropy-14182`, `swe-django-10914`, `swe-django-10924`, `swe-django-11001` — 11 stacked RO EROFS layers each; **67.1% storage saved** via shared layer deduplication: 1.80 GiB unique vs. 5.46 GiB naive) paired with 3 real hermetic agent harnesses (`codex-cli`, `claude-code-glibc`, `deepseek-harness-node24`). Every VM verified both the agent CLI (`--version`) and the task's Conda Python environment (`import astropy` / `import django`) at `--concurrency 3 --vcpus 2 --mem-mib 1024` (**15/15 succeeded, 0 failures** in both modes):

| Mode | Mean launch (ms) | p50 launch (ms) | p95 launch (ms) | Batch (ms) | Instances/s |
| --- | ---: | ---: | ---: | ---: | ---: |
| Cold boot (15 VMs) | 884.82 | 884.64 | 920.00 | 6351.96 | 2.36 |
| Snapshot restore + 13 PCI hotplugs (15 VMs) | 298.48 | 290.45 | 369.26 | 4287.65 | 3.50 |
| **Speedup** | **2.96×** | **3.05×** | **2.49×** | **1.48×** | **1.48×** |
