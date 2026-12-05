use std::{net::Ipv4Addr, path::PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEFAULT_SOCKET: &str = "/run/matrix-vm/matrixvmd.sock";
pub const DEFAULT_DATA_DIR: &str = "/var/lib/matrix-vm";
pub const DEFAULT_AGENT_BIN: &str = "/opt/agent/bin";
pub const DEFAULT_WORKDIR: &str = "/testbed";
pub const DEFAULT_EXEC_TIMEOUT: u64 = 60;
pub const MAX_EXEC_TIMEOUT: u64 = 3600;

pub const fn default_vcpus() -> u8 {
    2
}

pub const fn default_mem_mib() -> u64 {
    1024
}

fn default_workdir() -> String {
    DEFAULT_WORKDIR.into()
}

fn default_agent_bin() -> String {
    DEFAULT_AGENT_BIN.into()
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum VmState {
    Starting,
    Running,
    Paused,
    Stopping,
    Stopped,
    Failed,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct VmRecord {
    pub id: String,
    pub state: VmState,
    pub template: bool,
    pub task: Option<String>,
    pub agent: Option<String>,
    pub vcpus: u8,
    pub mem_mib: u64,
    pub pid: Option<u32>,
    pub ip: Option<Ipv4Addr>,
    pub mac: Option<String>,
    pub tap: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
    pub digests: ArtifactDigests,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ArtifactDigests {
    pub kernel_sha256: String,
    pub initramfs_sha256: String,
    pub task_sha256s: Vec<String>,
    pub agent_sha256: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TaskLayer {
    pub path: PathBuf,
    pub sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TaskManifest {
    pub name: String,
    pub layers: Vec<TaskLayer>,
    pub env: Vec<String>,
    pub workdir: String,
    pub created_at: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AgentManifest {
    pub name: String,
    pub path: PathBuf,
    pub sha256: String,
    pub bin_dir: String,
    pub env: Vec<String>,
    pub created_at: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct CreateTask {
    pub name: String,
    pub from_dir: PathBuf,
    #[serde(default)]
    pub base_layers: Vec<PathBuf>,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default = "default_workdir")]
    pub workdir: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct CreateAgent {
    pub name: String,
    pub from_dir: PathBuf,
    #[serde(default = "default_agent_bin")]
    pub bin_dir: String,
    #[serde(default)]
    pub env: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Images {
    pub tasks: Vec<TaskManifest>,
    pub agents: Vec<AgentManifest>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct BootRequest {
    pub id: Option<String>,
    #[serde(default)]
    pub template: bool,
    pub task: Option<String>,
    pub agent: Option<String>,
    #[serde(default = "default_vcpus")]
    pub vcpus: u8,
    #[serde(default = "default_mem_mib")]
    pub mem_mib: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ExecRequest {
    pub cmd: Vec<String>,
    #[serde(default)]
    pub env: Vec<String>,
    pub workdir: Option<String>,
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: f64,
    pub timed_out: bool,
    pub output_truncated: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct VmOperation {
    pub vm: VmRecord,
    pub timing: OperationTiming,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ExecOperation {
    #[serde(flatten)]
    pub result: ExecResult,
    pub timing: OperationTiming,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct VmStatus {
    #[serde(flatten)]
    pub vm: VmRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timings: Option<Vec<OperationTiming>>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct OperationTiming {
    pub op: String,
    pub vm_id: String,
    pub task: Option<String>,
    pub agent: Option<String>,
    pub total_ms: f64,
    pub spans: Vec<TimingSpan>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum TimingSpan {
    Host {
        name: String,
        start_ms: f64,
        duration_ms: f64,
    },
    Guest {
        name: String,
        clock: GuestClock,
        guest_offset_ms: f64,
        duration_ms: f64,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestClock {
    GuestMonotonic,
}

#[derive(Debug, Serialize)]
pub struct AuditEvent<'a> {
    pub timestamp_ms: u64,
    pub event: &'a str,
    pub vm_id: &'a str,
    pub state: VmState,
    pub digests: &'a ArtifactDigests,
    pub details: Value,
}
