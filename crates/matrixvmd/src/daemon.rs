mod snapshots;
mod tty;

use std::{
    collections::{BTreeMap, HashSet},
    fs, io,
    net::Ipv4Addr,
    os::unix::net::SocketAddr,
    path::{Component, Path, PathBuf},
    process::Child,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use matrix_core::{
    ch::{self, Disk},
    http::{Request, Response},
    model::{
        AgentManifest, ArtifactDigests, AuditEvent, BootRequest, CreateAgent, CreateTask,
        DEFAULT_EXEC_TIMEOUT, ExecOperation, ExecRequest, ExecResult, MAX_EXEC_TIMEOUT,
        OperationTiming, RestoreRequest, SnapshotRequest, TaskManifest, VmOperation, VmRecord,
        VmState, VmStatus,
    },
    net::{self, IpPool},
    storage,
    telemetry::{AuditLogger, SpanRecorder, timestamp_ms},
    vsock::{self, GuestRequest},
};
use serde_json::{Value, json};

use crate::process;

const VM_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const PERSISTENT_RW_MARKER: &str = "persistent-rw";

struct ApiError {
    status: u16,
    error: anyhow::Error,
}

type ApiResult<T> = std::result::Result<T, ApiError>;

enum Launch {
    Boot,
    Restore,
    Start,
}

impl ApiError {
    fn new(status: u16, error: impl Into<anyhow::Error>) -> Self {
        Self {
            status,
            error: error.into(),
        }
    }

    fn message(status: u16, message: &str) -> Self {
        Self::new(status, anyhow::anyhow!("{message}"))
    }

    fn from_image(error: anyhow::Error) -> Self {
        let status = if error
            .downcast_ref::<io::Error>()
            .is_some_and(|err| err.kind() == io::ErrorKind::AlreadyExists)
        {
            409
        } else {
            400
        };
        Self::new(status, error)
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        Self::new(500, error)
    }
}

impl From<io::Error> for ApiError {
    fn from(error: io::Error) -> Self {
        Self::new(500, error)
    }
}

struct Vm {
    dir: PathBuf,
    record: Mutex<VmRecord>,
    lifecycle: Mutex<()>,
    exec_gate: RwLock<()>,
    child: Mutex<Option<Child>>,
    journal: AuditLogger,
}

impl Vm {
    fn new(dir: PathBuf, record: VmRecord) -> Self {
        Self {
            journal: AuditLogger::new(&dir),
            dir,
            record: Mutex::new(record),
            lifecycle: Mutex::new(()),
            exec_gate: RwLock::new(()),
            child: Mutex::new(None),
        }
    }

    fn record(&self) -> VmRecord {
        self.record.lock().unwrap().clone()
    }

    fn status_with_timings(&self) -> Result<VmStatus> {
        Ok(VmStatus {
            vm: self.record(),
            timings: Some(self.journal.timings()?),
        })
    }

    fn save(&self, mut record: VmRecord) -> Result<VmRecord> {
        record.updated_at = timestamp_ms();
        let mut current = self.record.lock().unwrap();
        storage::write_json(&self.dir.join("vm.json"), &record)?;
        *current = record.clone();
        Ok(record)
    }

    fn persist_vmm_state(&self, state: VmState) -> Result<VmRecord> {
        // Cloud Hypervisor has already transitioned. Keep the in-memory state accurate
        // even if the disk write fails.
        let mut record = self.record.lock().unwrap();
        record.state = state;
        record.updated_at = timestamp_ms();
        storage::write_json(&self.dir.join("vm.json"), &*record)?;
        Ok(record.clone())
    }

    fn audit(&self, record: &VmRecord, event: &str, details: Value) {
        if let Err(error) = self.journal.audit(&AuditEvent {
            timestamp_ms: timestamp_ms(),
            event,
            vm_id: &record.id,
            state: record.state,
            digests: &record.digests,
            details,
        }) {
            eprintln!("VM {} audit log: {error:#}", record.id);
        }
    }

    fn timing(&self, timing: &OperationTiming) {
        if let Err(error) = self.journal.timing(timing) {
            eprintln!("VM {} timing log: {error:#}", timing.vm_id);
        }
    }

    fn ch(&self) -> ch::Client {
        ch::Client::new(self.dir.join("ch.sock"))
    }

    fn guest(&self) -> vsock::Client {
        vsock::Client::new(self.dir.join("vsock.sock"))
    }
}

#[derive(Default)]
struct NetworkPool {
    ips: IpPool,
    taps: HashSet<String>,
}

impl NetworkPool {
    fn allocate(&mut self, tap: &str) -> Result<Ipv4Addr> {
        ensure!(!self.taps.contains(tap), "TAP name collision for {tap}");
        let ip = self.ips.allocate()?;
        self.taps.insert(tap.into());
        Ok(ip)
    }

    fn recover(&mut self, record: &VmRecord) -> Result<()> {
        if record.template {
            return Ok(());
        }
        let ip = record.ip.context("live VM is missing its IP")?;
        let tap = record.tap.as_ref().context("live VM is missing its TAP")?;
        ensure!(
            *tap == net::tap_name(&record.id),
            "unexpected TAP {tap} for {}",
            record.id
        );
        ensure!(!self.taps.contains(tap), "duplicate live TAP {tap}");
        self.ips.reserve(ip)?;
        self.taps.insert(tap.clone());
        Ok(())
    }

    fn release(&mut self, ip: Ipv4Addr, tap: &str) {
        self.ips.release(ip);
        self.taps.remove(tap);
    }
}

pub struct Daemon {
    data: PathBuf,
    ch_bin: PathBuf,
    vms: RwLock<BTreeMap<String, Arc<Vm>>>,
    net: Mutex<NetworkPool>,
}

impl Daemon {
    pub fn open(data: PathBuf, ch_bin: PathBuf) -> Result<Self> {
        let vm_dir = data.join("vms");
        fs::create_dir_all(&vm_dir)?;
        let mut vms = BTreeMap::new();
        for entry in fs::read_dir(&vm_dir)? {
            let entry = entry?;
            let path = entry.path();
            if !entry.file_type()?.is_dir() || !path.join("vm.json").try_exists()? {
                continue;
            }
            let record: VmRecord = storage::read_json(&path.join("vm.json"))?;
            storage::validate_name(&record.id)?;
            ensure!(
                entry.file_name() == std::ffi::OsStr::new(&record.id),
                "VM record ID differs from directory name"
            );
            vms.insert(record.id.clone(), Arc::new(Vm::new(path, record)));
        }
        let daemon = Self {
            data,
            ch_bin,
            vms: RwLock::new(vms),
            net: Mutex::new(NetworkPool::default()),
        };
        daemon.recover()?;
        Ok(daemon)
    }

    fn recover(&self) -> Result<()> {
        let mut cleanup = Vec::new();
        for vm in self.vms.read().unwrap().values() {
            let mut record = vm.record();
            let socket = vm.dir.join("ch.sock");
            if matches!(record.state, VmState::Running | VmState::Paused)
                && let Some(pid) = process::locate(&socket, record.pid)?
                && let Ok(info) = vm.ch().vm_info()
                && matches!(info.state.as_str(), "Running" | "Paused")
            {
                self.net.lock().unwrap().recover(&record)?;
                let state = if info.state == "Running" {
                    VmState::Running
                } else {
                    VmState::Paused
                };
                if record.pid != Some(pid) || record.state != state {
                    record.pid = Some(pid);
                    record.state = state;
                    record = vm.save(record)?;
                }
                vm.audit(&record, "vm_recovered", json!({ "pid": pid }));
                continue;
            }
            cleanup.push(Arc::clone(vm));
        }

        for vm in cleanup {
            let mut record = vm.record();
            let socket = vm.dir.join("ch.sock");
            let pid = process::locate(&socket, record.pid)?;
            if pid.is_some() {
                if let Err(error) = vm.ch().vmm_shutdown() {
                    eprintln!("VM {} recovery vmm.shutdown: {error:#}", record.id);
                }
                if process::wait_or_kill(&vm.child, &socket, pid)? {
                    eprintln!(
                        "VM {} recovery forcibly stopped Cloud Hypervisor",
                        record.id
                    );
                }
            }
            if let Some(tap) = &record.tap {
                ensure!(
                    *tap == net::tap_name(&record.id),
                    "unexpected TAP {tap} for {}",
                    record.id
                );
                if !self.net.lock().unwrap().taps.contains(tap) {
                    net::delete_tap(tap)?;
                }
            }
            clear_sockets(&vm.dir)?;
            if record.state == VmState::Starting {
                if !vm.dir.join(PERSISTENT_RW_MARKER).try_exists()? {
                    remove_file(&vm.dir.join("rw.ext4"))?;
                }
                remove_restore_dir(&vm.dir)?;
            }
            if !matches!(record.state, VmState::Failed | VmState::Stopped)
                || pid.is_some()
                || record.pid.is_some()
                || record.tap.is_some()
                || record.ip.is_some()
                || record.mac.is_some()
            {
                record.state = match record.state {
                    VmState::Stopping | VmState::Stopped => VmState::Stopped,
                    _ => VmState::Failed,
                };
                record.pid = None;
                record.ip = None;
                record.mac = None;
                record.tap = None;
                let reason = "recovered inactive or interrupted VM";
                if record.state == VmState::Failed {
                    record.error = Some(reason.into());
                }
                let record = vm.save(record)?;
                vm.audit(&record, "vm_recovered", json!({ "reason": reason }));
            }
        }
        for tap in net::existing_taps()? {
            if !self.net.lock().unwrap().taps.contains(&tap) {
                net::delete_tap(&tap)?;
            }
        }
        Ok(())
    }

    pub fn shutdown_all(&self) {
        let vms: Vec<_> = self.vms.read().unwrap().values().cloned().collect();
        for vm in vms {
            let record = vm.record();
            if matches!(
                record.state,
                VmState::Starting | VmState::Running | VmState::Paused | VmState::Stopping
            ) || record.pid.is_some()
                || record.tap.is_some()
            {
                match self.shutdown(&vm) {
                    Ok(_) => (),
                    Err(error) => eprintln!(
                        "VM {} shutdown on daemon exit: {:#}",
                        vm.record().id,
                        error.error
                    ),
                }
            }
        }
    }

    pub fn overview(&self) -> Result<Value> {
        let vms: Vec<_> = self.vms.read().unwrap().values().cloned().collect();
        let (mut running, mut paused, mut stopped, mut transitioning, mut failed, mut templates) =
            (0, 0, 0, 0, 0, 0);
        let mut instances = Vec::with_capacity(vms.len());
        for vm in vms {
            let status = vm.status_with_timings()?;
            match status.vm.state {
                VmState::Running => running += 1,
                VmState::Paused => paused += 1,
                VmState::Stopped => stopped += 1,
                VmState::Starting | VmState::Stopping => transitioning += 1,
                VmState::Failed => failed += 1,
            }
            templates += usize::from(status.vm.template);
            instances.push(status);
        }
        let images = storage::list_images(&self.data.join("images"))?;
        let tasks: Vec<_> = images.tasks.into_iter().map(|image| image.name).collect();
        let agents: Vec<_> = images.agents.into_iter().map(|image| image.name).collect();
        let mut snapshots = Vec::new();
        match fs::read_dir(self.data.join("snapshots")) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    if let Ok(name) = entry.file_name().into_string()
                        && storage::validate_name(&name).is_ok()
                        && entry.file_type()?.is_dir()
                    {
                        snapshots.push(name);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        snapshots.sort();
        Ok(json!({
            "generated_at_ms": timestamp_ms(),
            "counts": {
                "total": instances.len(), "running": running, "paused": paused,
                "stopped": stopped, "transitioning": transitioning, "failed": failed,
                "templates": templates,
            },
            "images": { "tasks": tasks, "agents": agents, "snapshots": snapshots },
            "vms": instances,
        }))
    }

    pub fn inspect_vm(&self, id: &str) -> Result<Option<VmStatus>> {
        let Some(vm) = self.vms.read().unwrap().get(id).cloned() else {
            return Ok(None);
        };
        vm.status_with_timings().map(Some)
    }

    pub fn dispatch(&self, request: Request) -> Response {
        match self.route(request) {
            Ok(response) => response,
            Err(error) => Response::error(error.status, &format!("{:#}", error.error)),
        }
    }

    fn route(&self, request: Request) -> ApiResult<Response> {
        let (path, query) = request
            .target
            .split_once('?')
            .unwrap_or((&request.target, ""));
        let segments: Vec<_> = path.split('/').collect();
        let images = self.data.join("images");
        let response = match (request.method.as_str(), segments.as_slice()) {
            ("POST", ["", "v1", "images", "tasks"]) => {
                let input: CreateTask = body(&request)?;
                validate_path(&input.workdir)?;
                validate_env(&input.env)?;
                let manifest =
                    storage::create_task(&images, input).map_err(ApiError::from_image)?;
                Response::from_json(201, &manifest)?
            }
            ("POST", ["", "v1", "images", "agents"]) => {
                let input: CreateAgent = body(&request)?;
                validate_path(&input.bin_dir)?;
                if !Path::new(&input.bin_dir).starts_with("/opt/agent") {
                    return Err(ApiError::message(
                        400,
                        "agent bin_dir must be under /opt/agent",
                    ));
                }
                validate_env(&input.env)?;
                let manifest =
                    storage::create_agent(&images, input).map_err(ApiError::from_image)?;
                Response::from_json(201, &manifest)?
            }
            ("GET", ["", "v1", "images"]) => {
                Response::from_json(200, &storage::list_images(&images)?)?
            }
            ("POST", ["", "v1", "vms", "boot"]) => {
                Response::from_json(201, &self.boot(body(&request)?)?)?
            }
            ("POST", ["", "v1", "vms", "restore"]) => {
                let input: RestoreRequest = body(&request)?;
                Response::from_json(201, &self.restore(input)?)?
            }
            ("POST", ["", "v1", "vms", id, "start"]) => {
                Response::from_json(200, &self.start_vm((*id).into())?)?
            }
            ("POST", ["", "v1", "vms", id, "snapshot"]) => {
                let input: SnapshotRequest = body(&request)?;
                Response::from_json(201, &self.snapshot(self.vm(id)?.as_ref(), input)?)?
            }
            ("POST", ["", "v1", "vms", id, "pause"]) => {
                Response::from_json(200, &self.pause(self.vm(id)?.as_ref())?)?
            }
            ("POST", ["", "v1", "vms", id, "resume"]) => {
                Response::from_json(200, &self.resume(self.vm(id)?.as_ref())?)?
            }
            ("POST", ["", "v1", "vms", id, "shutdown"]) => {
                Response::from_json(200, &self.shutdown(self.vm(id)?.as_ref())?)?
            }
            ("POST", ["", "v1", "vms", id, "exec"]) => {
                Response::from_json(200, &self.exec(self.vm(id)?.as_ref(), body(&request)?)?)?
            }
            ("DELETE", ["", "v1", "vms", id]) => {
                self.remove(self.vm(id)?.as_ref(), remove_force(query, &request)?)?;
                Response::from_json(200, &json!({ "id": id, "removed": true }))?
            }
            ("GET", ["", "v1", "vms"]) => {
                let vms: Vec<_> = self
                    .vms
                    .read()
                    .unwrap()
                    .values()
                    .map(|vm| vm.record())
                    .collect();
                Response::from_json(200, &vms)?
            }
            ("GET", ["", "v1", "vms", id]) => {
                let vm = self.vm(id)?;
                let timings = if query == "timings=true" {
                    Some(vm.journal.timings()?)
                } else {
                    None
                };
                Response::from_json(
                    200,
                    &VmStatus {
                        vm: vm.record(),
                        timings,
                    },
                )?
            }
            _ => return Err(ApiError::message(404, "unknown endpoint")),
        };
        Ok(response)
    }

    fn vm(&self, id: &str) -> ApiResult<Arc<Vm>> {
        self.vms
            .read()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::message(404, "unknown VM"))
    }

    fn boot(&self, input: BootRequest) -> ApiResult<VmOperation> {
        let spans = SpanRecorder::new();
        boot_memory_bytes(input.mem_mib).map_err(|err| ApiError::new(400, err))?;
        if input.vcpus == 0 {
            return Err(ApiError::message(400, "vcpus must be at least 1"));
        }
        let manifests = match (input.template, &input.task, &input.agent) {
            (true, None, None) => None,
            (false, Some(task), Some(agent)) => Some(
                self.sandbox_images(task, agent)
                    .map_err(|err| ApiError::new(400, err))?,
            ),
            _ => {
                return Err(ApiError::message(
                    400,
                    "provide both task and agent, or use template mode",
                ));
            }
        };
        let mut record = starting_record(input.id, input.vcpus, input.mem_mib);
        record.template = input.template;
        record.task = input.task;
        record.agent = input.agent;
        self.launch(
            record,
            Launch::Boot,
            spans,
            |vm, record, spans, tap_created| {
                self.cold_boot(vm, record, manifests, Launch::Boot, spans, tap_created)
            },
        )
    }

    fn sandbox_images(&self, task: &str, agent: &str) -> Result<(TaskManifest, AgentManifest)> {
        let images = self.data.join("images");
        let task = storage::task_manifest(&images, task)?;
        let agent = storage::agent_manifest(&images, agent)?;
        Ok((task, agent))
    }

    fn start_vm(&self, id: String) -> ApiResult<VmOperation> {
        let spans = SpanRecorder::new();
        storage::validate_name(&id).map_err(|err| ApiError::new(400, err))?;
        let vm = self.vm(&id)?;
        let _lifecycle = vm.lifecycle.lock().unwrap();
        self.require_registered(&id, &vm)?;
        let mut record = vm.record();
        if record.template {
            return Err(ApiError::message(409, "cannot start a template VM"));
        }
        if record.state != VmState::Stopped {
            return Err(ApiError::message(409, "VM is not stopped"));
        }
        match fs::metadata(vm.dir.join("rw.ext4")) {
            Ok(metadata) if metadata.is_file() => (),
            Ok(_) => {
                return Err(ApiError::message(
                    409,
                    "VM writable disk rw.ext4 is not a file",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(ApiError::message(
                    409,
                    "VM writable disk rw.ext4 is missing",
                ));
            }
            Err(error) => Err(error).context("check VM writable disk rw.ext4")?,
        }

        // Write the marker before publishing Starting so crash recovery preserves the disk.
        storage::write_json(&vm.dir.join(PERSISTENT_RW_MARKER), &true)?;
        record.state = VmState::Starting;
        record.error = None;
        record = vm.save(record)?;
        self.launch_locked(
            &vm,
            record,
            Launch::Start,
            spans,
            |vm, record, spans, tap_created| {
                clear_sockets(&vm.dir)?;
                remove_restore_dir(&vm.dir)?;
                remove_dir_or_link(&vm.dir.join("restore-source"))?;
                let manifests = spans.measure("validate_start_images", || -> Result<_> {
                    let task = record.task.as_deref().context("VM has no task image")?;
                    let agent = record.agent.as_deref().context("VM has no agent image")?;
                    let (task, agent) = self.sandbox_images(task, agent)?;
                    for path in task
                        .layers
                        .iter()
                        .map(|layer| &layer.path)
                        .chain([&agent.path])
                    {
                        ensure!(
                            path.is_file(),
                            "VM image file {} is missing or is not a file",
                            path.display()
                        );
                    }
                    Ok((task, agent))
                })?;
                self.cold_boot(
                    vm,
                    record,
                    Some(manifests),
                    Launch::Start,
                    spans,
                    tap_created,
                )
            },
        )
    }

    fn launch(
        &self,
        mut record: VmRecord,
        launch: Launch,
        spans: SpanRecorder,
        start: impl FnOnce(&Vm, &mut VmRecord, &mut SpanRecorder, &mut bool) -> Result<()>,
    ) -> ApiResult<VmOperation> {
        storage::validate_name(&record.id).map_err(|err| ApiError::new(400, err))?;
        let dir = self.data.join("vms").join(&record.id);
        for socket in ["ch.sock", "vsock.sock"] {
            SocketAddr::from_pathname(dir.join(socket)).map_err(|err| ApiError::new(400, err))?;
        }
        if let Err(error) = fs::create_dir(&dir) {
            return Err(if error.kind() == io::ErrorKind::AlreadyExists {
                ApiError::message(409, "VM ID already exists")
            } else {
                error.into()
            });
        }

        let vm = Arc::new(Vm::new(dir, record.clone()));
        record = match vm.save(record) {
            Ok(saved) => saved,
            Err(error) => {
                let _ = fs::remove_dir(&vm.dir);
                return Err(error.into());
            }
        };
        let _lifecycle = vm.lifecycle.lock().unwrap();
        self.vms
            .write()
            .unwrap()
            .insert(record.id.clone(), Arc::clone(&vm));
        self.launch_locked(&vm, record, launch, spans, start)
    }

    fn launch_locked(
        &self,
        vm: &Vm,
        mut record: VmRecord,
        launch: Launch,
        mut spans: SpanRecorder,
        start: impl FnOnce(&Vm, &mut VmRecord, &mut SpanRecorder, &mut bool) -> Result<()>,
    ) -> ApiResult<VmOperation> {
        let (op, success, failure) = match launch {
            Launch::Boot => ("boot", "vm_created", "vm_boot_failed"),
            Launch::Restore => ("restore", "vm_restored", "vm_restore_failed"),
            Launch::Start => ("start", "vm_started", "vm_start_failed"),
        };
        vm.audit(&record, "vm_starting", Value::Null);

        let mut tap_created = false;
        let outcome = start(vm, &mut record, &mut spans, &mut tap_created).and_then(|()| {
            record.state = VmState::Running;
            record = vm.save(record.clone())?;
            Ok(())
        });
        if let Err(error) = outcome {
            let mut warnings = vec![];
            self.rollback_launch(vm, &mut record, tap_created, launch, &mut warnings);
            record.state = VmState::Failed;
            record.error = Some(format!("{error:#}"));
            vm.save(record.clone())?;
            let timing = spans.finish(op, &record);
            vm.timing(&timing);
            vm.audit(&record, failure, json!({ "operation": op, "error": record.error, "warnings": warnings, "duration_ms": timing.total_ms }));
            for warning in warnings {
                eprintln!("VM {} rollback: {warning}", record.id);
            }
            return Err(ApiError::new(502, error));
        }
        let timing = spans.finish(op, &record);
        vm.timing(&timing);
        let mut details = json!({
            "operation": op, "task": record.task, "agent": record.agent, "template": record.template,
            "ip": record.ip, "mac": record.mac, "tap": record.tap, "duration_ms": timing.total_ms,
        });
        if let Some(snapshot) = &record.snapshot {
            details["snapshot"] = json!(snapshot);
        }
        vm.audit(&record, success, details);
        Ok(VmOperation {
            vm: record,
            timing,
            warnings: Vec::new(),
        })
    }

    fn cold_boot(
        &self,
        vm: &Vm,
        record: &mut VmRecord,
        manifests: Option<(TaskManifest, AgentManifest)>,
        launch: Launch,
        spans: &mut SpanRecorder,
        tap_created: &mut bool,
    ) -> Result<()> {
        let memory_bytes = boot_memory_bytes(record.mem_mib)?;
        ensure!(record.vcpus > 0, "vcpus must be at least 1");
        let assets = self.data.join("assets");
        let kernel = assets.join("vmlinux.bin");
        let initramfs = assets.join("initramfs.cpio.gz");
        record.digests = spans.measure("hash_boot_assets", || -> Result<_> {
            Ok(ArtifactDigests {
                kernel_sha256: storage::sha256(&kernel)?,
                initramfs_sha256: storage::sha256(&initramfs)
                    .context("pack the Stage 1 guest agent with scripts/build-initramfs.sh")?,
                task_sha256s: manifests
                    .as_ref()
                    .map(|(task, _)| task_digests(task))
                    .unwrap_or_default(),
                agent_sha256: manifests.as_ref().map(|(_, agent)| agent.sha256.clone()),
                snapshot_sha256: None,
            })
        })?;
        record.snapshot = None;
        *record = vm.save(record.clone())?;
        let (disks, task_serials) = if let Some((task, agent)) = &manifests {
            if matches!(launch, Launch::Boot) {
                self.create_rw_disk(vm, spans)?;
            }
            self.prepare_sandbox(vm, record, task, agent, spans, tap_created)?
        } else {
            (Vec::new(), Vec::new())
        };

        let ch = self.spawn_vmm(vm, record, spans)?;
        let vsock_path = vm.dir.join("vsock.sock");
        let serial = vm.dir.join("serial.log");
        let config = ch::VmConfig {
            kernel: &kernel,
            initramfs: &initramfs,
            vsock: &vsock_path,
            serial: &serial,
            vcpus: record.vcpus,
            memory_bytes,
            disks,
            network: vm_network(record),
        };
        spans.measure("ch_vm_create", || ch.vm_create(&config))?;
        spans.measure("ch_vm_boot", || ch.vm_boot())?;
        audit_disks(vm, record, &config.disks);

        let guest = wait_for_guest(vm, spans)?;
        if let Some((task, agent)) = manifests {
            configure_sandbox(&guest, record, task_serials, task, agent, spans)?;
        }
        Ok(())
    }

    fn create_rw_disk(&self, vm: &Vm, spans: &mut SpanRecorder) -> Result<()> {
        spans.measure("prepare_rw_disk", || {
            storage::clone_rw_disk(
                &self.data.join("assets/template-rw.ext4"),
                &vm.dir.join("rw.ext4"),
            )
        })
    }

    fn prepare_sandbox(
        &self,
        vm: &Vm,
        record: &mut VmRecord,
        task: &TaskManifest,
        agent: &AgentManifest,
        spans: &mut SpanRecorder,
        tap_created: &mut bool,
    ) -> Result<(Vec<Disk>, Vec<String>)> {
        let mut disks = Vec::new();
        let mut task_serials = Vec::new();
        for (index, layer) in task.layers.iter().enumerate() {
            let serial = format!("task-{index}");
            task_serials.push(serial.clone());
            disks.push(Disk {
                path: layer.path.clone(),
                readonly: true,
                serial,
            });
        }
        disks.push(Disk {
            path: agent.path.clone(),
            readonly: true,
            serial: "agent".into(),
        });
        disks.push(Disk {
            path: vm.dir.join("rw.ext4"),
            readonly: false,
            serial: "rw-scratch".into(),
        });

        spans.measure("allocate_network", || -> Result<()> {
            net::check_bridge()?;
            let tap = net::tap_name(&record.id);
            let ip = self.net.lock().unwrap().allocate(&tap)?;
            record.tap = Some(tap.clone());
            record.ip = Some(ip);
            record.mac = Some(net::mac_for(ip));
            *record = vm.save(record.clone())?;
            net::create_tap(&tap)?;
            *tap_created = true;
            net::attach_tap(&tap)
        })?;
        vm.audit(
            record,
            "vm_network_attached",
            json!({ "ip": record.ip, "mac": record.mac, "tap": record.tap }),
        );
        Ok((disks, task_serials))
    }

    fn spawn_vmm(
        &self,
        vm: &Vm,
        record: &mut VmRecord,
        spans: &mut SpanRecorder,
    ) -> Result<ch::Client> {
        let child = spans.measure("vmm_spawn", || process::spawn(&self.ch_bin, &vm.dir))?;
        record.pid = Some(child.id());
        *vm.child.lock().unwrap() = Some(child);
        *record = vm.save(record.clone())?;
        let ch = vm.ch();
        spans.measure("ch_api_ready", || {
            ch.wait_for_api(|| process::check_child(&vm.child))
        })?;
        Ok(ch)
    }

    fn rollback_launch(
        &self,
        vm: &Vm,
        record: &mut VmRecord,
        tap_created: bool,
        launch: Launch,
        warnings: &mut Vec<String>,
    ) {
        if vm.child.lock().unwrap().is_some() {
            if let Err(error) = vm.ch().vmm_shutdown() {
                warnings.push(format!("vmm.shutdown: {error:#}"));
            }
            match process::wait_or_kill(&vm.child, &vm.dir.join("ch.sock"), record.pid) {
                Ok(_) => {
                    record.pid = None;
                    *vm.child.lock().unwrap() = None;
                }
                Err(error) => {
                    warnings.push(format!("wait for VMM: {error:#}"));
                    record.pid = vm.child.lock().unwrap().as_ref().map(Child::id);
                    return;
                }
            }
        }
        if let Err(error) = self.cleanup_network(record, tap_created) {
            warnings.push(format!("clean up network: {error:#}"));
        }
        if let Err(error) = clear_sockets(&vm.dir) {
            warnings.push(format!("clean up sockets: {error:#}"));
        }
        if !matches!(launch, Launch::Start)
            && let Err(error) = remove_file(&vm.dir.join("rw.ext4"))
        {
            warnings.push(format!("remove failed launch's writable disk: {error:#}"));
        }
        if record.snapshot.is_some()
            && let Err(error) = remove_restore_dir(&vm.dir)
        {
            warnings.push(format!(
                "remove failed launch's restore directory: {error:#}"
            ));
        }
    }

    fn cleanup_network(&self, record: &mut VmRecord, delete_tap: bool) -> Result<()> {
        if let (Some(ip), Some(tap)) = (record.ip, record.tap.as_deref()) {
            if delete_tap {
                net::delete_tap(tap)?;
            }
            self.net.lock().unwrap().release(ip, tap);
        }
        record.ip = None;
        record.tap = None;
        record.mac = None;
        Ok(())
    }

    fn exec(&self, vm: &Vm, request: ExecRequest) -> ApiResult<ExecOperation> {
        let mut spans = SpanRecorder::new();
        let _exec = vm.exec_gate.read().unwrap();
        let record = vm.record();
        validate_exec(
            &record,
            &request.cmd,
            &request.env,
            request.workdir.as_deref(),
        )?;
        let secs = request.timeout_secs.unwrap_or(DEFAULT_EXEC_TIMEOUT);
        if !(1..=MAX_EXEC_TIMEOUT).contains(&secs) {
            return Err(ApiError::message(400, "timeout_secs must be in 1..=3600"));
        }
        let details = json!({ "cmd": request.cmd, "workdir": request.workdir });
        let request = GuestRequest::Exec(request);
        let result: Result<ExecResult> = (|| {
            let response = spans.measure("guest_exec", || {
                vm.guest().call(&request, Duration::from_secs(secs + 10))
            })?;
            let (guest_spans, payload) = response.into_result()?;
            spans.guest_spans(guest_spans);
            Ok(serde_json::from_value(payload)?)
        })();
        let timing = spans.finish("exec", &record);
        vm.timing(&timing);
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                vm.audit(
                    &record,
                    "exec_failed",
                    json!({
                        "cmd": details["cmd"], "workdir": details["workdir"],
                        "error": format!("{error:#}"), "duration_ms": timing.total_ms,
                    }),
                );
                return Err(ApiError::new(502, error));
            }
        };
        vm.audit(&record, "exec_completed", json!({
            "cmd": details["cmd"], "workdir": details["workdir"], "exit_code": result.exit_code,
            "duration_ms": result.duration_ms, "timed_out": result.timed_out, "output_truncated": result.output_truncated,
            "stdout": result.stdout.chars().take(512).collect::<String>(),
            "stderr": result.stderr.chars().take(512).collect::<String>(),
        }));
        Ok(ExecOperation { result, timing })
    }

    fn pause(&self, vm: &Vm) -> ApiResult<VmOperation> {
        let mut spans = SpanRecorder::new();
        let _lifecycle = vm.lifecycle.lock().unwrap();
        spans.measure("validate_state", || {
            require_state(&vm.record(), VmState::Running, "pause")
        })?;
        let _drained = spans.measure("drain_exec", || vm.exec_gate.write().unwrap());
        spans
            .measure("ch_vm_pause", || vm.ch().vm_pause())
            .map_err(|error| ApiError::new(502, error))?;
        let record = spans.measure("persist_state", || vm.persist_vmm_state(VmState::Paused))?;
        let timing = spans.finish("pause", &record);
        vm.timing(&timing);
        vm.audit(
            &record,
            "vm_paused",
            json!({ "duration_ms": timing.total_ms }),
        );
        Ok(VmOperation {
            vm: record,
            timing,
            warnings: vec![],
        })
    }

    fn resume(&self, vm: &Vm) -> ApiResult<VmOperation> {
        let mut spans = SpanRecorder::new();
        let _lifecycle = vm.lifecycle.lock().unwrap();
        spans.measure("validate_state", || {
            require_state(&vm.record(), VmState::Paused, "resume")
        })?;
        spans
            .measure("ch_vm_resume", || vm.ch().vm_resume())
            .map_err(|error| ApiError::new(502, error))?;
        let record = spans.measure("persist_state", || vm.persist_vmm_state(VmState::Running))?;
        let ping = spans.measure("vsock_ping_verify", || {
            vm.guest().wait_ready(Duration::from_secs(5))?.into_result()
        });
        let timing = spans.finish("resume", &record);
        vm.timing(&timing);
        vm.audit(
            &record,
            "vm_resumed",
            json!({
                "duration_ms": timing.total_ms,
                "guest_verified": ping.is_ok(),
                "guest_error": ping.as_ref().err().map(|error| format!("{error:#}")),
            }),
        );
        ping.context("VM resumed but guest Ping verification failed")
            .map_err(|error| ApiError::new(502, error))?;
        Ok(VmOperation {
            vm: record,
            timing,
            warnings: vec![],
        })
    }

    fn shutdown(&self, vm: &Vm) -> ApiResult<VmOperation> {
        let spans = SpanRecorder::new();
        let _lifecycle = vm.lifecycle.lock().unwrap();
        let record = vm.record();
        self.require_registered(&record.id, vm)?;
        self.shutdown_locked(vm, record, spans)
    }

    fn shutdown_locked(
        &self,
        vm: &Vm,
        mut record: VmRecord,
        mut spans: SpanRecorder,
    ) -> ApiResult<VmOperation> {
        let previous = record.state;
        if previous == VmState::Stopped {
            let timing = spans.finish("shutdown", &record);
            return Ok(VmOperation {
                vm: record,
                timing,
                warnings: vec![],
            });
        }
        record.state = VmState::Stopping;
        record = vm.save(record)?;
        vm.audit(&record, "vm_stopping", Value::Null);
        // State becomes Stopping before taking the exclusive gate to reject new Execs.
        let _drained = spans.measure("drain_exec", || vm.exec_gate.write().unwrap());
        let mut warnings = Vec::new();
        let ch = vm.ch();
        let guest_shutdown = (|| -> Result<()> {
            if previous == VmState::Paused {
                spans
                    .measure("ch_resume_for_shutdown", || ch.vm_resume())
                    .context("could not resume guest for shutdown")?;
            }
            if matches!(previous, VmState::Running | VmState::Paused) {
                let (guest_spans, _) = spans
                    .measure("guest_shutdown_sync", || {
                        vm.guest()
                            .call(&GuestRequest::Shutdown, VM_RPC_TIMEOUT)?
                            .into_result()
                    })
                    .context("guest did not confirm filesystem sync")?;
                spans.guest_spans(guest_spans);
            }
            Ok(())
        })();
        if let Err(error) = guest_shutdown {
            let warning = format!("unflushed forced stop: {error:#}");
            vm.audit(
                &record,
                "vm_shutdown_unflushed",
                json!({ "warning": warning }),
            );
            warnings.push(warning);
        }

        if record.pid.is_some() {
            if let Err(error) = spans.measure("ch_vm_shutdown", || ch.vm_shutdown()) {
                warnings.push(format!("vm.shutdown: {error:#}"));
            }
            if let Err(error) = spans.measure("ch_vmm_shutdown", || ch.vmm_shutdown()) {
                warnings.push(format!("vmm.shutdown: {error:#}"));
            }
        }
        let cleanup: Result<()> = (|| {
            let forced = spans.measure("vmm_exit_wait", || {
                process::wait_or_kill(&vm.child, &vm.dir.join("ch.sock"), record.pid)
            })?;
            if forced {
                warnings.push("Cloud Hypervisor did not exit in time and was killed".into());
            }
            record.pid = None;
            *vm.child.lock().unwrap() = None;
            spans.measure("cleanup_network", || {
                self.cleanup_network(&mut record, true)
            })?;
            clear_sockets(&vm.dir)?;
            Ok(())
        })();
        if let Err(error) = &cleanup {
            warnings.push(format!("shutdown cleanup: {error:#}"));
        }
        for warning in &warnings {
            eprintln!("VM {} shutdown: {warning}", record.id);
        }
        record.state = if cleanup.is_ok() {
            VmState::Stopped
        } else {
            VmState::Failed
        };
        record.error = if warnings.is_empty() {
            None
        } else {
            Some(warnings.join("; "))
        };
        let record = vm.save(record)?;
        let timing = spans.finish("shutdown", &record);
        vm.timing(&timing);
        vm.audit(
            &record,
            if cleanup.is_ok() {
                "vm_shutdown"
            } else {
                "vm_shutdown_failed"
            },
            json!({ "warnings": warnings, "duration_ms": timing.total_ms }),
        );
        cleanup.map_err(|err| ApiError::new(502, err))?;
        Ok(VmOperation {
            vm: record,
            timing,
            warnings,
        })
    }

    fn require_registered(&self, id: &str, vm: &Vm) -> ApiResult<()> {
        let registered = self.vms.read().unwrap();
        if registered
            .get(id)
            .is_some_and(|current| std::ptr::eq(current.as_ref(), vm))
        {
            Ok(())
        } else {
            Err(ApiError::message(404, "unknown VM"))
        }
    }

    fn remove(&self, vm: &Vm, force: bool) -> ApiResult<()> {
        // Launch and shutdown hold the lifecycle lock while transitioning. Check
        // before waiting so a request against a transitioning VM can fail promptly.
        check_removable_state(vm.record().state)?;
        let _lifecycle = vm.lifecycle.lock().unwrap();
        let record = vm.record();
        let id = record.id.clone();
        self.require_registered(&id, vm)?;
        check_removable_state(record.state)?;

        let active = matches!(record.state, VmState::Running | VmState::Paused);
        if active && !force {
            return Err(ApiError::message(
                409,
                "VM is active; shut it down first or pass --force",
            ));
        }
        // A failed launch or shutdown can still own resources if cleanup failed.
        if active || record.pid.is_some() || record.tap.is_some() {
            self.shutdown_locked(vm, record, SpanRecorder::new())?;
        }

        fs::remove_dir_all(&vm.dir)
            .with_context(|| format!("remove VM directory {}", vm.dir.display()))?;
        let mut registered = self.vms.write().unwrap();
        // The directory may already have been reserved again by a new launch.
        if registered
            .get(&id)
            .is_some_and(|current| std::ptr::eq(current.as_ref(), vm))
        {
            registered.remove(&id);
        }
        Ok(())
    }
}

fn check_removable_state(state: VmState) -> ApiResult<()> {
    if matches!(state, VmState::Starting | VmState::Stopping) {
        return Err(ApiError::message(409, "VM is transitioning"));
    }
    Ok(())
}

fn remove_force(query: &str, request: &Request) -> ApiResult<bool> {
    #[derive(serde::Deserialize)]
    struct RemoveOptions {
        force: Option<bool>,
    }

    let query_force = match query {
        "" => None,
        "force=true" => Some(true),
        "force=false" => Some(false),
        _ => return Err(ApiError::message(400, "expected force=true or force=false")),
    };
    let body_force = if request.body.is_empty() {
        None
    } else {
        body::<RemoveOptions>(request)?.force
    };
    if let (Some(query), Some(body)) = (query_force, body_force)
        && query != body
    {
        return Err(ApiError::message(400, "conflicting force query and body"));
    }
    Ok(query_force.or(body_force).unwrap_or(false))
}

fn validate_exec(
    record: &VmRecord,
    cmd: &[String],
    env: &[String],
    workdir: Option<&str>,
) -> ApiResult<()> {
    if record.template {
        return Err(ApiError::message(
            409,
            "template VMs cannot execute commands",
        ));
    }
    if record.state != VmState::Running {
        let message = if record.state == VmState::Paused {
            "VM is paused"
        } else {
            "VM is not running"
        };
        return Err(ApiError::message(409, message));
    }
    if cmd.first().is_none_or(String::is_empty) || cmd.iter().any(|arg| arg.contains('\0')) {
        return Err(ApiError::message(
            400,
            "a command with valid arguments is required",
        ));
    }
    validate_env(env)?;
    if let Some(workdir) = workdir {
        validate_path(workdir)?;
    }
    Ok(())
}

fn starting_record(id: Option<String>, vcpus: u8, mem_mib: u64) -> VmRecord {
    let now = timestamp_ms();
    VmRecord {
        id: id.unwrap_or_else(|| format!("vm-{}", storage::new_id())),
        state: VmState::Starting,
        template: false,
        snapshot: None,
        task: None,
        agent: None,
        vcpus,
        mem_mib,
        pid: None,
        ip: None,
        mac: None,
        tap: None,
        created_at: now,
        updated_at: now,
        digests: ArtifactDigests::default(),
        error: None,
    }
}

fn boot_memory_bytes(mem_mib: u64) -> Result<u64> {
    mem_mib
        .checked_mul(1024 * 1024)
        .filter(|bytes| *bytes != 0)
        .context("invalid mem_mib")
}

fn task_digests(task: &TaskManifest) -> Vec<String> {
    task.layers
        .iter()
        .map(|layer| layer.sha256.clone())
        .collect()
}

fn vm_network(record: &VmRecord) -> Option<ch::Network<'_>> {
    record
        .tap
        .as_deref()
        .zip(record.mac.as_deref())
        .map(|(tap, mac)| ch::Network { tap, mac })
}

fn audit_disks(vm: &Vm, record: &VmRecord, disks: &[Disk]) {
    vm.audit(
        record,
        "vm_disks_attached",
        json!({ "serials": disks.iter().map(|disk| &disk.serial).collect::<Vec<_>>() }),
    );
}

fn wait_for_guest(vm: &Vm, spans: &mut SpanRecorder) -> Result<vsock::Client> {
    let guest = vm.guest();
    let ready = spans.measure("vsock_connect", || {
        guest.wait_ready(Duration::from_secs(30))
    })?;
    spans.guest_spans(ready.into_result()?.0);
    Ok(guest)
}

fn guest_rpc(
    guest: &vsock::Client,
    spans: &mut SpanRecorder,
    name: &str,
    request: &GuestRequest,
) -> Result<()> {
    let (guest_spans, _) =
        spans.measure(name, || guest.call(request, VM_RPC_TIMEOUT)?.into_result())?;
    spans.guest_spans(guest_spans);
    Ok(())
}

fn configure_sandbox(
    guest: &vsock::Client,
    record: &VmRecord,
    task_serials: Vec<String>,
    task: TaskManifest,
    agent: AgentManifest,
    spans: &mut SpanRecorder,
) -> Result<()> {
    let mut env = task.env;
    env.extend(agent.env);
    guest_rpc(
        guest,
        spans,
        "guest_mount_sandbox",
        &GuestRequest::MountSandbox {
            task_serials,
            agent_serial: "agent".into(),
            agent_bin_dir: agent.bin_dir,
            rw_serial: "rw-scratch".into(),
            default_env: env,
            default_workdir: task.workdir,
        },
    )?;
    guest_rpc(
        guest,
        spans,
        "guest_configure_net",
        &GuestRequest::ConfigureNet {
            ip_cidr: format!("{}/16", record.ip.context("VM has no IP")?),
            gateway: net::GATEWAY.into(),
            dns: vec!["1.1.1.1".into(), "8.8.8.8".into()],
            mac: record.mac.clone(),
        },
    )
}

fn remove_restore_dir(vm_dir: &Path) -> Result<()> {
    remove_dir_or_link(&vm_dir.join("restore"))
}

fn remove_dir_or_link(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            fs::remove_dir_all(path).with_context(|| format!("remove {}", path.display()))
        }
        Ok(_) => remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("check {}", path.display())),
    }
}

fn require_state(record: &VmRecord, expected: VmState, operation: &str) -> ApiResult<()> {
    if record.state != expected {
        return Err(ApiError::new(
            409,
            anyhow::anyhow!(
                "cannot {operation} VM {} in {:?} state; expected {expected:?}",
                record.id,
                record.state
            ),
        ));
    }
    Ok(())
}

fn clear_sockets(dir: &Path) -> Result<()> {
    for name in ["ch.sock", "vsock.sock"] {
        remove_file(&dir.join(name))?;
    }
    Ok(())
}

fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}

fn validate_env(env: &[String]) -> ApiResult<()> {
    for variable in env {
        if variable.contains('\0')
            || variable
                .split_once('=')
                .is_none_or(|(name, _)| name.is_empty())
        {
            return Err(ApiError::message(400, "environment entries must be K=V"));
        }
    }
    Ok(())
}

fn validate_path(path: &str) -> ApiResult<()> {
    let guest_path = Path::new(path);
    if !guest_path.is_absolute()
        || path.contains('\0')
        || guest_path
            .components()
            .any(|part| part == Component::ParentDir)
    {
        return Err(ApiError::message(
            400,
            "guest path must be absolute and cannot contain '..'",
        ));
    }
    Ok(())
}

fn body<T: serde::de::DeserializeOwned>(request: &Request) -> ApiResult<T> {
    request.json().map_err(|error| ApiError::new(400, error))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) struct TestDaemon(pub(crate) Arc<Daemon>);

    impl TestDaemon {
        pub(crate) fn new() -> Self {
            let data = std::env::temp_dir().join(format!("mvm-{}", storage::new_id()));
            fs::create_dir(&data).unwrap();
            fs::create_dir(data.join("vms")).unwrap();
            Self(Arc::new(Daemon {
                data,
                ch_bin: PathBuf::new(),
                vms: RwLock::new(BTreeMap::new()),
                net: Mutex::new(NetworkPool::default()),
            }))
        }

        fn vm(&self, id: &str, state: VmState) -> Arc<Vm> {
            let mut record = starting_record(Some(id.into()), 1, 256);
            record.state = state;
            let dir = self.0.data.join("vms").join(id);
            fs::create_dir(&dir).unwrap();
            let vm = Arc::new(Vm::new(dir, record.clone()));
            vm.save(record).unwrap();
            self.0
                .vms
                .write()
                .unwrap()
                .insert(id.into(), Arc::clone(&vm));
            vm
        }

        fn delete(&self, id: &str, suffix: &str, body: &[u8]) -> Response {
            self.0.dispatch(Request {
                method: "DELETE".into(),
                target: format!("/v1/vms/{id}{suffix}"),
                body: body.into(),
            })
        }

        fn start(&self, id: &str) -> Response {
            self.0.dispatch(Request {
                method: "POST".into(),
                target: format!("/v1/vms/{id}/start"),
                body: Vec::new(),
            })
        }
    }

    impl Drop for TestDaemon {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0.data);
        }
    }

    #[test]
    fn start_rejects_missing_vm() {
        let daemon = TestDaemon::new();
        assert_eq!(daemon.start("missing").status, 404);
        assert_eq!(daemon.start("invalid name").status, 400);
    }

    #[test]
    fn start_rejects_template_vm() -> Result<()> {
        let daemon = TestDaemon::new();
        let vm = daemon.vm("template", VmState::Stopped);
        let mut record = vm.record();
        record.template = true;
        vm.save(record)?;

        let response = daemon.start("template");
        assert_eq!(response.status, 409);
        let body: Value = serde_json::from_slice(&response.body)?;
        assert_eq!(body["error"], "cannot start a template VM");
        assert_eq!(vm.record().state, VmState::Stopped);
        Ok(())
    }

    #[test]
    fn start_rejects_non_stopped_vms() -> Result<()> {
        let daemon = TestDaemon::new();
        for (id, state) in [
            ("running", VmState::Running),
            ("paused", VmState::Paused),
            ("starting", VmState::Starting),
            ("stopping", VmState::Stopping),
            ("failed", VmState::Failed),
        ] {
            let vm = daemon.vm(id, state);
            let response = daemon.start(id);
            assert_eq!(response.status, 409);
            let body: Value = serde_json::from_slice(&response.body)?;
            assert_eq!(body["error"], "VM is not stopped");
            assert_eq!(vm.record().state, state);
        }
        Ok(())
    }

    #[test]
    fn start_rejects_stopped_vm_without_writable_disk() -> Result<()> {
        let daemon = TestDaemon::new();
        let vm = daemon.vm("stopped", VmState::Stopped);

        let response = daemon.start("stopped");
        assert_eq!(response.status, 409);
        let body: Value = serde_json::from_slice(&response.body)?;
        assert_eq!(body["error"], "VM writable disk rw.ext4 is missing");
        assert_eq!(vm.record().state, VmState::Stopped);
        Ok(())
    }

    #[test]
    fn failed_start_preserves_writable_disk_and_records_failure() -> Result<()> {
        let daemon = TestDaemon::new();
        let vm = daemon.vm("stopped", VmState::Stopped);
        let rw = vm.dir.join("rw.ext4");
        fs::write(&rw, b"guest data")?;
        fs::write(vm.dir.join("ch.sock"), [])?;
        fs::write(vm.dir.join("vsock.sock"), [])?;
        fs::create_dir(vm.dir.join("restore"))?;
        std::os::unix::fs::symlink(&rw, vm.dir.join("restore-source"))?;

        let response = daemon.start("stopped");
        assert_eq!(response.status, 502);
        assert_eq!(fs::read(&rw)?, b"guest data");
        for path in ["ch.sock", "vsock.sock", "restore", "restore-source"] {
            assert!(
                matches!(fs::symlink_metadata(vm.dir.join(path)), Err(error) if error.kind() == io::ErrorKind::NotFound)
            );
        }
        let record: VmRecord = storage::read_json(&vm.dir.join("vm.json"))?;
        assert_eq!(record.state, VmState::Failed);
        assert_eq!(record.error.as_deref(), Some("VM has no task image"));
        assert_eq!(vm.journal.timings()?[0].op, "start");
        let audit = fs::read_to_string(vm.dir.join("audit.jsonl"))?;
        let event: Value = serde_json::from_str(audit.lines().last().unwrap())?;
        assert_eq!(event["event"], "vm_start_failed");
        assert_eq!(event["details"]["operation"], "start");
        Ok(())
    }

    #[test]
    fn overview_includes_counts_images_and_timing_history() -> Result<()> {
        let daemon = TestDaemon::new();
        let vm = daemon.vm("runner", VmState::Running);
        let mut record = vm.record();
        record.template = true;
        record.snapshot = Some("base".into());
        let record = vm.save(record)?;
        let mut spans = SpanRecorder::new();
        spans.measure("ch_vm_boot", || ());
        vm.timing(&spans.finish("boot", &record));
        for (id, state) in [
            ("paused", VmState::Paused),
            ("stopped", VmState::Stopped),
            ("starting", VmState::Starting),
            ("stopping", VmState::Stopping),
            ("failed", VmState::Failed),
        ] {
            daemon.vm(id, state);
        }
        fs::create_dir_all(daemon.0.data.join("snapshots/base"))?;
        fs::create_dir_all(daemon.0.data.join("snapshots/.tmp-base"))?;

        let overview = daemon.0.overview()?;
        assert!(overview["generated_at_ms"].as_u64().unwrap() > 0);
        assert_eq!(
            overview["counts"],
            json!({
                "total": 6, "running": 1, "paused": 1, "stopped": 1,
                "transitioning": 2, "failed": 1, "templates": 1,
            })
        );
        assert_eq!(
            overview["images"],
            json!({"tasks": [], "agents": [], "snapshots": ["base"]})
        );
        let instances = overview["vms"].as_array().unwrap();
        let runner = instances.iter().find(|vm| vm["id"] == "runner").unwrap();
        assert_eq!(runner["snapshot"], "base");
        assert_eq!(runner["timings"][0]["spans"][0]["name"], "ch_vm_boot");
        assert_eq!(
            *runner,
            serde_json::to_value(daemon.0.inspect_vm("runner")?.unwrap())?
        );
        let stopped = instances.iter().find(|vm| vm["id"] == "stopped").unwrap();
        assert_eq!(stopped["timings"], json!([]));
        Ok(())
    }

    #[test]
    fn remove_rejects_transitions_and_requires_force_for_active_vms() {
        let daemon = TestDaemon::new();
        for (id, state) in [("start", VmState::Starting), ("stop", VmState::Stopping)] {
            let vm = daemon.vm(id, state);
            let _transition = vm.lifecycle.lock().unwrap();
            let response = daemon.delete(id, "?force=true", b"");
            assert_eq!(response.status, 409);
            let body: Value = serde_json::from_slice(&response.body).unwrap();
            assert_eq!(body["error"], "VM is transitioning");
            assert!(vm.dir.exists());
        }

        for (id, state, query, body) in [
            ("running", VmState::Running, "?force=true", b"".as_slice()),
            (
                "paused",
                VmState::Paused,
                "",
                br#"{"force":true}"#.as_slice(),
            ),
        ] {
            let vm = daemon.vm(id, state);
            let response = daemon.delete(id, "", b"");
            assert_eq!(response.status, 409);
            let error: Value = serde_json::from_slice(&response.body).unwrap();
            assert_eq!(
                error["error"],
                "VM is active; shut it down first or pass --force"
            );
            assert_eq!(
                daemon
                    .delete(id, "?force=false", br#"{"force":true}"#)
                    .status,
                400
            );
            assert_eq!(daemon.delete(id, "?force=yes", b"").status, 400);
            assert_eq!(vm.record().state, state);
            assert_eq!(
                daemon.delete(id, query, body).json::<Value>().unwrap(),
                json!({
                    "id": id, "removed": true,
                })
            );
            assert_eq!(vm.record().state, VmState::Stopped);
            assert!(!vm.dir.exists());
            assert_eq!(daemon.delete(id, "", b"").status, 404);
        }
    }

    #[test]
    fn boot_and_restore_can_reuse_an_id_without_stale_requests_touching_it() {
        let daemon = TestDaemon::new();
        for (id, launch) in [("boot", Launch::Boot), ("restore", Launch::Restore)] {
            let old = daemon.vm(id, VmState::Failed);
            fs::write(old.dir.join("rw.ext4"), b"old data").unwrap();
            assert_eq!(daemon.delete(id, "", b"").status, 200);
            assert!(!old.dir.exists());

            let launched = daemon.0.launch(
                starting_record(Some(id.into()), 1, 256),
                launch,
                SpanRecorder::new(),
                |vm, record, _, _| {
                    let saved: VmRecord = storage::read_json(&vm.dir.join("vm.json"))?;
                    assert_eq!(saved.state, VmState::Starting);
                    assert_eq!(saved.id, record.id);
                    assert!(!vm.dir.join("rw.ext4").exists());
                    fs::write(vm.dir.join("rw.ext4"), b"new data")?;
                    Ok(())
                },
            );
            assert!(matches!(launched, Ok(operation) if operation.vm.state == VmState::Running));
            assert!(matches!(daemon.0.remove(&old, true), Err(error) if error.status == 404));
            assert!(matches!(daemon.0.shutdown(&old), Err(error) if error.status == 404));
            assert_eq!(fs::read(old.dir.join("rw.ext4")).unwrap(), b"new data");
            assert!(matches!(daemon.0.vm(id), Ok(vm) if vm.record().state == VmState::Running));
        }
    }
}
