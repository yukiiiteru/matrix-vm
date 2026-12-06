mod bench;
mod tty;

use std::{
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use matrix_core::{
    http,
    model::{
        AgentManifest, BootRequest, CreateAgent, CreateTask, DEFAULT_AGENT_BIN, DEFAULT_SOCKET,
        DEFAULT_WORKDIR, ExecOperation, ExecRequest, Images, MAX_EXEC_TIMEOUT, OperationTiming,
        RestoreRequest, SnapshotOperation, SnapshotRequest, TaskManifest, TimingSpan, VmOperation,
        VmRecord, VmStatus, default_mem_mib, default_vcpus,
    },
    storage::validate_name,
};
use serde::{Serialize, de::DeserializeOwned};

#[derive(Parser)]
#[command(about = "Manage Matrix-VM images and sandbox VMs")]
struct Cli {
    #[arg(long, global = true, default_value = DEFAULT_SOCKET)]
    socket: PathBuf,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create and list task and agent images.
    Image {
        #[command(subcommand)]
        command: ImageCommand,
    },
    /// Create and start a new sandbox or diskless template VM
    Run {
        #[arg(long, conflicts_with_all = ["task", "agent"])]
        template: bool,
        #[arg(long, required_unless_present = "template")]
        task: Option<String>,
        #[arg(long, required_unless_present = "template")]
        agent: Option<String>,
        #[arg(long, default_value_t = default_vcpus())]
        vcpus: u8,
        #[arg(long, default_value_t = default_mem_mib())]
        mem_mib: u64,
        #[arg(long)]
        name: Option<String>,
    },
    /// Run a command in a sandbox, optionally with an interactive TTY.
    Exec {
        #[arg(short, long, requires = "tty")]
        interactive: bool,
        #[arg(short, long, requires = "interactive")]
        tty: bool,
        id: String,
        #[arg(long)]
        workdir: Option<String>,
        #[arg(long = "env", value_name = "K=V")]
        env: Vec<String>,
        #[arg(long)]
        timeout_secs: Option<u64>,
        #[arg(last = true, required = true, value_name = "CMD")]
        cmd: Vec<String>,
    },
    /// Pause a running VM.
    Pause { id: String },
    /// Resume a paused VM.
    Resume { id: String },
    /// Save a named snapshot of a VM.
    Snapshot {
        id: String,
        #[arg(long)]
        name: String,
    },
    /// Start a sandbox from a template snapshot.
    Restore {
        #[arg(long)]
        snapshot: String,
        #[arg(long)]
        task: String,
        #[arg(long)]
        agent: String,
        #[arg(long)]
        name: Option<String>,
    },
    /// Benchmark cold boot, snapshot restore, or both across task and agent pairs.
    Bench(bench::Args),
    /// Shut down a VM and retain its writable disk.
    Shutdown { id: String },
    /// Start a stopped VM and reattach its persistent writable disk
    Start { name: String },
    /// Delete a VM and its local data, including its writable disk.
    #[command(visible_alias = "rm")]
    Remove {
        id: String,
        /// Shut down an active VM before removing it.
        #[arg(long)]
        force: bool,
    },
    /// List VMs and their states.
    List,
    /// Show a VM's state and optionally its operation timings.
    Status {
        id: String,
        #[arg(long)]
        timings: bool,
    },
}

#[derive(Subcommand)]
enum ImageCommand {
    /// Build and register an EROFS task image from a root filesystem directory.
    CreateTask {
        name: String,
        #[arg(long)]
        from_dir: PathBuf,
        #[arg(long = "base-layer", value_name = "EROFS")]
        base_layers: Vec<PathBuf>,
        #[arg(long = "env", value_name = "K=V")]
        env: Vec<String>,
        #[arg(long, default_value = DEFAULT_WORKDIR)]
        workdir: String,
    },
    /// Build and register an EROFS agent image from a directory.
    CreateAgent {
        name: String,
        #[arg(long)]
        from_dir: PathBuf,
        #[arg(long, default_value = DEFAULT_AGENT_BIN)]
        bin_dir: String,
        #[arg(long = "env", value_name = "K=V")]
        env: Vec<String>,
    },
    /// List registered task and agent images.
    List,
}

fn main() -> Result<ExitCode> {
    let cli = Cli::parse();
    let client = Client {
        socket: &cli.socket,
        json: cli.json,
    };
    match cli.command {
        Command::Image { command } => client.image(command)?,
        Command::Run {
            template,
            task,
            agent,
            vcpus,
            mem_mib,
            name,
        } => {
            let request = BootRequest {
                id: name,
                template,
                task,
                agent,
                vcpus,
                mem_mib,
            };
            let response: VmOperation = client.post("/v1/vms/boot", &request)?;
            client.vm_operation(&response)?;
        }
        Command::Exec {
            interactive: _,
            tty,
            id,
            workdir,
            env,
            timeout_secs,
            cmd,
        } => {
            validate_name(&id)?;
            if tty {
                return tty::run(client.socket, &id, cmd, env, workdir, timeout_secs);
            }
            let input = ExecRequest {
                cmd,
                env,
                workdir,
                timeout_secs,
            };
            let response: ExecOperation = client.post(&format!("/v1/vms/{id}/exec"), &input)?;
            if client.json {
                print_json(&response)?;
            } else {
                print!("{}", response.result.stdout);
                eprint!("{}", response.result.stderr);
                eprintln!("\n{}", timing_table(&response.timing));
                if response.result.timed_out {
                    eprintln!("Command timed out.");
                }
                if response.result.output_truncated {
                    eprintln!("Command output was truncated.");
                }
            }
            return Ok(ExitCode::from(response.result.exit_code.clamp(0, 255) as u8));
        }
        Command::Pause { id } => client.vm_action(&id, "pause")?,
        Command::Resume { id } => client.vm_action(&id, "resume")?,
        Command::Snapshot { id, name } => {
            validate_name(&id)?;
            validate_name(&name)?;
            let request = SnapshotRequest { name };
            let response: SnapshotOperation =
                client.post(&format!("/v1/vms/{id}/snapshot"), &request)?;
            if client.json {
                print_json(&response)?;
            } else {
                println!("Created snapshot {}", response.snapshot.name);
                print_vms(std::slice::from_ref(&response.vm));
                println!("\n{}", timing_table(&response.timing));
            }
        }
        Command::Restore {
            snapshot,
            task,
            agent,
            name,
        } => {
            let request = RestoreRequest {
                id: name,
                snapshot,
                task,
                agent,
            };
            let response: VmOperation = client.post("/v1/vms/restore", &request)?;
            client.vm_operation(&response)?;
        }
        Command::Bench(args) => return bench::run(&client, args),
        Command::Shutdown { id } => client.vm_action(&id, "shutdown")?,
        Command::Start { name } => client.vm_action(&name, "start")?,
        Command::Remove { id, force } => {
            validate_name(&id)?;
            let query = if force { "?force=true" } else { "" };
            let response: serde_json::Value = client
                .request("DELETE", &format!("/v1/vms/{id}{query}"), &[])?
                .json()?;
            if client.json {
                print_json(&response)?;
            } else {
                println!("Removed VM {id}");
            }
        }
        Command::List => {
            let vms: Vec<VmRecord> = client.get("/v1/vms")?;
            if client.json {
                print_json(&vms)?;
            } else {
                print_vms(&vms);
            }
        }
        Command::Status { id, timings } => {
            validate_name(&id)?;
            let suffix = if timings { "?timings=true" } else { "" };
            let status: VmStatus = client.get(&format!("/v1/vms/{id}{suffix}"))?;
            if client.json {
                print_json(&status)?;
            } else {
                print_vms(std::slice::from_ref(&status.vm));
                if let Some(error) = &status.vm.error {
                    eprintln!("{error}");
                }
                for timing in status.timings.iter().flatten() {
                    println!("\n{}", timing_table(timing));
                }
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

struct Client<'a> {
    socket: &'a Path,
    json: bool,
}

impl Client<'_> {
    fn get<T: DeserializeOwned>(&self, target: &str) -> Result<T> {
        self.request("GET", target, &[])?.json()
    }

    fn post<T: DeserializeOwned>(&self, target: &str, body: &impl Serialize) -> Result<T> {
        self.post_response(target, body)?.json()
    }

    fn post_response(&self, target: &str, body: &impl Serialize) -> Result<http::Response> {
        self.request("POST", target, &serde_json::to_vec(body)?)
    }

    fn request(&self, method: &str, target: &str, body: &[u8]) -> Result<http::Response> {
        let timeout = Duration::from_secs(MAX_EXEC_TIMEOUT + 120);
        http::call(self.socket, method, target, body, timeout)
    }

    fn vm_action(&self, id: &str, action: &str) -> Result<()> {
        validate_name(id)?;
        let response: VmOperation =
            self.post(&format!("/v1/vms/{id}/{action}"), &serde_json::json!({}))?;
        self.vm_operation(&response)
    }

    fn image(&self, command: ImageCommand) -> Result<()> {
        match command {
            ImageCommand::CreateTask {
                name,
                from_dir,
                base_layers,
                env,
                workdir,
            } => {
                let input = CreateTask {
                    name,
                    from_dir: absolute(&from_dir)?,
                    base_layers: base_layers
                        .iter()
                        .map(|path| absolute(path))
                        .collect::<Result<_>>()?,
                    env,
                    workdir,
                };
                let task: TaskManifest = self.post("/v1/images/tasks", &input)?;
                if self.json {
                    print_json(&task)?;
                } else {
                    println!(
                        "Created task {} with {} layer(s)",
                        task.name,
                        task.layers.len()
                    );
                    for layer in task.layers {
                        println!("{}  {}", layer.sha256, layer.path.display());
                    }
                }
            }
            ImageCommand::CreateAgent {
                name,
                from_dir,
                bin_dir,
                env,
            } => {
                let input = CreateAgent {
                    name,
                    from_dir: absolute(&from_dir)?,
                    bin_dir,
                    env,
                };
                let agent: AgentManifest = self.post("/v1/images/agents", &input)?;
                if self.json {
                    print_json(&agent)?;
                } else {
                    println!(
                        "Created agent {}\n{}  {}",
                        agent.name,
                        agent.sha256,
                        agent.path.display()
                    );
                }
            }
            ImageCommand::List => {
                let images: Images = self.get("/v1/images")?;
                if self.json {
                    print_json(&images)?;
                } else {
                    println!("{:<8} {:<24} LAYERS", "TYPE", "NAME");
                    for task in &images.tasks {
                        println!("{:<8} {:<24} {}", "task", task.name, task.layers.len());
                    }
                    for agent in &images.agents {
                        println!("{:<8} {:<24} 1", "agent", agent.name);
                    }
                }
            }
        }
        Ok(())
    }

    fn vm_operation(&self, operation: &VmOperation) -> Result<()> {
        if self.json {
            print_json(operation)?;
        } else {
            print_vms(std::slice::from_ref(&operation.vm));
            println!("\n{}", timing_table(&operation.timing));
            for warning in &operation.warnings {
                eprintln!("Warning: {warning}");
            }
        }
        Ok(())
    }
}

fn absolute(path: &Path) -> Result<PathBuf> {
    path.canonicalize()
        .with_context(|| format!("resolve {}", path.display()))
}

fn print_json(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn print_vms(vms: &[VmRecord]) {
    println!(
        "{:<24} {:<10} {:<20} {:<16} {:<15} PID",
        "VM", "STATE", "TASK", "AGENT", "IP"
    );
    for vm in vms {
        let task = if vm.template {
            "(template)"
        } else {
            vm.task.as_deref().unwrap_or("-")
        };
        println!(
            "{:<24} {:<10} {:<20} {:<16} {:<15} {}",
            vm.id,
            format!("{:?}", vm.state),
            task,
            vm.agent.as_deref().unwrap_or("-"),
            vm.ip.map_or_else(|| "-".into(), |ip| ip.to_string()),
            vm.pid.map_or_else(|| "-".into(), |pid| pid.to_string()),
        );
    }
}

fn timing_table(timing: &OperationTiming) -> String {
    use std::fmt::Write;
    let mut table = format!(
        "{} {}  {:.2} ms\n",
        timing.op, timing.vm_id, timing.total_ms
    );
    let _ = writeln!(
        table,
        "{:<32} {:<7} {:>13} {:>13}",
        "SPAN", "CLOCK", "OFFSET (MS)", "DURATION (MS)"
    );
    for span in &timing.spans {
        let (name, clock, offset, duration) = match span {
            TimingSpan::Host {
                name,
                start_ms,
                duration_ms,
            } => (name, "host", start_ms, duration_ms),
            TimingSpan::Guest {
                name,
                guest_offset_ms,
                duration_ms,
                ..
            } => (name, "guest", guest_offset_ms, duration_ms),
        };
        let _ = writeln!(
            table,
            "{name:<32} {clock:<7} {offset:>13.2} {duration:>13.2}"
        );
    }
    table
}
