use std::{
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use matrix_core::{
    model::{
        ArtifactDigests, RestoreRequest, SnapshotMeta, SnapshotOperation, SnapshotRequest,
        VmOperation, VmRecord, VmState,
    },
    storage,
    telemetry::{SpanRecorder, timestamp_ms},
    vsock::GuestRequest,
};
use rustix::{
    fs::{CWD, RenameFlags, renameat_with},
    io::Errno,
};
use serde_json::{Value, json};

use super::{
    ApiError, ApiResult, Daemon, Launch, Vm, audit_disks, configure_sandbox, guest_rpc,
    starting_record, task_digests, vm_network, wait_for_guest,
};

const MIB: u64 = 1024 * 1024;

impl Daemon {
    pub(super) fn snapshot(&self, vm: &Vm, input: SnapshotRequest) -> ApiResult<SnapshotOperation> {
        let mut spans = SpanRecorder::new();
        storage::validate_name(&input.name).map_err(|error| ApiError::new(400, error))?;
        let directory = self.data.join("snapshots");
        let destination = directory.join(&input.name);
        let _lifecycle = vm.lifecycle.lock().unwrap();
        let record = vm.record();
        spans.measure("validate_state", || -> ApiResult<()> {
            ensure_snapshot_absent(&destination)?;
            if !matches!(record.state, VmState::Running | VmState::Paused) {
                return Err(ApiError::new(
                    409,
                    anyhow::anyhow!(
                        "cannot snapshot VM {} in {:?} state",
                        record.id,
                        record.state
                    ),
                ));
            }
            Ok(())
        })?;

        let result = (|| -> ApiResult<_> {
            if record.state == VmState::Running {
                let _drained = spans.measure("drain_exec", || vm.exec_gate.write().unwrap());
                guest_rpc(
                    &vm.guest(),
                    &mut spans,
                    "guest_drop_caches",
                    &GuestRequest::DropCaches,
                )
                .map_err(|error| ApiError::new(502, error))?;
                spans
                    .measure("ch_vm_pause", || vm.ch().vm_pause())
                    .map_err(|error| ApiError::new(502, error))?;
                let paused =
                    spans.measure("persist_state", || vm.persist_vmm_state(VmState::Paused))?;
                vm.audit(&paused, "vm_paused", json!({ "snapshot": input.name }));
            }
            let record = vm.record();
            publish_snapshot(&directory, &input.name, &record, |stage| {
                spans
                    .measure("ch_vm_snapshot", || vm.ch().vm_snapshot(stage))
                    .map_err(|error| ApiError::new(502, error))
            })
        })();
        let record = vm.record();
        let timing = spans.finish("snapshot", &record);
        vm.timing(&timing);
        let snapshot = match result {
            Ok(snapshot) => snapshot,
            Err(error) => {
                vm.audit(
                    &record,
                    "vm_snapshot_failed",
                    json!({
                        "snapshot": input.name, "error": format!("{:#}", error.error),
                        "duration_ms": timing.total_ms,
                    }),
                );
                return Err(error);
            }
        };
        vm.audit(
            &record,
            "vm_snapshotted",
            json!({
                "snapshot": snapshot.name, "snapshot_sha256": snapshot.snapshot_sha256,
                "duration_ms": timing.total_ms,
            }),
        );
        Ok(SnapshotOperation {
            snapshot,
            vm: record,
            timing,
        })
    }

    pub(super) fn restore(&self, input: RestoreRequest) -> ApiResult<VmOperation> {
        let mut spans = SpanRecorder::new();
        let (source, task, agent) = spans.measure("validate_restore", || -> ApiResult<_> {
            storage::validate_name(&input.snapshot).map_err(|error| ApiError::new(400, error))?;
            let source = RestoreSource::load(&self.data.join("snapshots").join(&input.snapshot))
                .map_err(|error| ApiError::new(400, error))?;
            let (task, agent) = self
                .sandbox_images(&input.task, &input.agent)
                .map_err(|error| ApiError::new(400, error))?;
            Ok((source, task, agent))
        })?;
        let mut record = starting_record(input.id, source.vcpus, source.mem_mib);
        record.snapshot = Some(input.snapshot);
        record.task = Some(input.task);
        record.agent = Some(input.agent);
        record.digests = ArtifactDigests {
            kernel_sha256: source.meta.kernel_sha256.clone(),
            initramfs_sha256: source.meta.initramfs_sha256.clone(),
            snapshot_sha256: Some(source.meta.snapshot_sha256.clone()),
            task_sha256s: task_digests(&task),
            agent_sha256: Some(agent.sha256.clone()),
        };

        self.launch(
            record,
            Launch::Restore,
            spans,
            |vm, record, spans, tap_created| {
                let stage = spans.measure("stage_restore_dir", || source.stage(&vm.dir))?;
                self.create_rw_disk(vm, spans)?;
                let (disks, task_serials) =
                    self.prepare_sandbox(vm, record, &task, &agent, spans, tap_created)?;
                let ch = self.spawn_vmm(vm, record, spans)?;
                spans.measure("ch_vm_restore", || ch.vm_restore(&stage))?;
                spans.measure("ch_vm_resume", || ch.vm_resume())?;
                spans.measure("ch_hotplug_disks", || -> Result<()> {
                    for disk in &disks {
                        ch.vm_add_disk(disk)
                            .with_context(|| format!("hotplug disk {}", disk.serial))?;
                    }
                    Ok(())
                })?;
                audit_disks(vm, record, &disks);
                let network = vm_network(record).context("restored VM has no TAP or MAC")?;
                spans.measure("ch_hotplug_net", || ch.vm_add_net(&network))?;

                let guest = wait_for_guest(vm, spans)?;
                let mut seed = [0u8; 32];
                File::open("/dev/urandom")?.read_exact(&mut seed)?;
                let seed_hex = faster_hex::hex_string(&seed);
                guest_rpc(
                    &guest,
                    spans,
                    "guest_reseed_rng",
                    &GuestRequest::ReseedRng { seed_hex },
                )?;
                configure_sandbox(&guest, record, task_serials, task, agent, spans)
            },
        )
    }
}

fn ensure_snapshot_absent(path: &Path) -> ApiResult<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(snapshot_conflict()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn snapshot_conflict() -> ApiError {
    ApiError::message(409, "snapshot name already exists")
}

fn publish_snapshot(
    directory: &Path,
    name: &str,
    record: &VmRecord,
    save: impl FnOnce(&Path) -> ApiResult<()>,
) -> ApiResult<SnapshotMeta> {
    fs::create_dir_all(directory)?;
    let staging = directory.join(format!(".tmp-{name}-{}", storage::new_id()));
    fs::create_dir(&staging)?;
    let result = (|| {
        let ch = staging.join("ch");
        fs::create_dir(&ch)?;
        save(&ch)?;
        let meta = SnapshotMeta {
            name: name.into(),
            snapshot_sha256: snapshot_digest(&ch)?,
            parent: None,
            kernel_sha256: record.digests.kernel_sha256.clone(),
            initramfs_sha256: record.digests.initramfs_sha256.clone(),
            is_template: record.template,
            created_at: timestamp_ms(),
        };
        storage::write_json(&staging.join("meta.json"), &meta)?;
        publish_no_replace(&staging, &directory.join(name))?;
        Ok(meta)
    })();
    if result.is_err()
        && let Err(error) = fs::remove_dir_all(&staging)
    {
        eprintln!("remove snapshot staging {}: {error}", staging.display());
    }
    result
}

fn publish_no_replace(staging: &Path, destination: &Path) -> ApiResult<()> {
    // Keep the no-replace guarantee even if another VM publishes the name concurrently.
    match renameat_with(CWD, staging, CWD, destination, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(Errno::EXIST | Errno::NOTEMPTY) => Err(snapshot_conflict()),
        Err(error) => Err(ApiError::from(
            anyhow::Error::from(error)
                .context(format!("publish snapshot {}", destination.display())),
        )),
    }
}

fn snapshot_digest(ch: &Path) -> Result<String> {
    storage::sha256_files(&[&ch.join("config.json"), &ch.join("state.json")])
}

struct RestoreSource {
    ch: PathBuf,
    meta: SnapshotMeta,
    config: Value,
    vcpus: u8,
    mem_mib: u64,
}

impl RestoreSource {
    fn load(directory: &Path) -> Result<Self> {
        let meta: SnapshotMeta = storage::read_json(&directory.join("meta.json"))?;
        ensure!(meta.is_template, "snapshot {} is not a template", meta.name);
        ensure!(
            directory
                .file_name()
                .is_some_and(|name| name == meta.name.as_str()),
            "snapshot metadata name does not match its directory"
        );
        let ch = directory.join("ch");
        let config: Value = storage::read_json(&ch.join("config.json"))?;
        for key in ["disks", "net"] {
            match config.get(key) {
                None | Some(Value::Null) => (),
                Some(Value::Array(entries)) if entries.is_empty() => (),
                _ => anyhow::bail!(
                    "template snapshot {} has non-empty or invalid {key}",
                    meta.name
                ),
            }
        }
        let vcpus = config
            .pointer("/cpus/boot_vcpus")
            .and_then(Value::as_u64)
            .and_then(|n| u8::try_from(n).ok())
            .filter(|&n| n != 0)
            .context("invalid boot_vcpus in snapshot config")?;
        let bytes = config
            .pointer("/memory/size")
            .and_then(Value::as_u64)
            .filter(|&n| n != 0 && n.is_multiple_of(MIB))
            .context("invalid memory size in snapshot config")?;
        Ok(Self {
            ch,
            meta,
            config,
            vcpus,
            mem_mib: bytes / MIB,
        })
    }

    fn stage(self, vm_dir: &Path) -> Result<PathBuf> {
        ensure!(
            self.ch.is_absolute() && vm_dir.is_absolute(),
            "restore paths must be absolute"
        );
        let mut config = self.config;
        for (section, key, filename) in [
            ("vsock", "socket", "vsock.sock"),
            ("serial", "file", "serial.log"),
        ] {
            let device = config
                .get_mut(section)
                .and_then(Value::as_object_mut)
                .with_context(|| format!("snapshot config has no {section} device"))?;
            device.insert(key.into(), serde_json::to_value(vm_dir.join(filename))?);
        }

        let stage = vm_dir.join("restore");
        fs::create_dir(&stage)?;
        for filename in ["state.json", "memory-ranges"] {
            let source = self.ch.join(filename);
            ensure!(
                source.is_file(),
                "snapshot file {} is missing",
                source.display()
            );
            symlink(&source, stage.join(filename))
                .with_context(|| format!("link {}", source.display()))?;
        }
        storage::write_json(&stage.join("config.json"), &config)?;
        Ok(stage)
    }
}
