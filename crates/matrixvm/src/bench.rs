use std::{
    collections::{BTreeMap, VecDeque},
    process::ExitCode,
    sync::Mutex,
    thread,
    time::Instant,
};

use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use matrix_core::{
    http::Response,
    model::{
        BootRequest, ExecOperation, ExecRequest, OperationTiming, RestoreRequest, TimingSpan,
        VmOperation, VmState,
    },
    storage::{new_id, validate_name},
    telemetry::milliseconds,
};
use serde::Serialize;

use crate::{Client, print_json};

#[derive(clap::Args)]
pub(crate) struct Args {
    #[arg(long, value_enum)]
    mode: Mode,
    #[arg(long, value_delimiter = ',', required = true)]
    tasks: Vec<String>,
    #[arg(long, value_delimiter = ',', required = true)]
    agents: Vec<String>,
    #[arg(long)]
    snapshot: Option<String>,
    #[arg(long, default_value_t = 4)]
    concurrency: usize,
    #[arg(long, default_value_t = 1, help = "vCPUs for cold boot")]
    vcpus: u8,
    #[arg(long, default_value_t = 256, help = "Memory in MiB for cold boot")]
    mem_mib: u64,
    #[arg(long, help = "Shell command to verify each VM after launch")]
    cmd: Option<String>,
    #[arg(long, help = "Keep stopped benchmark VMs instead of removing them")]
    keep: bool,
}

#[derive(Clone, Copy, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Cold,
    Restore,
    Compare,
}

#[derive(Clone, Copy)]
enum Launch<'a> {
    Cold { vcpus: u8, mem_mib: u64 },
    Restore { snapshot: &'a str },
}

impl Launch<'_> {
    fn name(self) -> &'static str {
        match self {
            Self::Cold { .. } => "cold",
            Self::Restore { .. } => "restore",
        }
    }

    fn request(self, client: &Client<'_>, id: &str, task: &str, agent: &str) -> Result<Response> {
        match self {
            Self::Cold { vcpus, mem_mib } => client.post_response(
                "/v1/vms/boot",
                &BootRequest {
                    id: Some(id.into()),
                    template: false,
                    task: Some(task.into()),
                    agent: Some(agent.into()),
                    vcpus,
                    mem_mib,
                },
            ),
            Self::Restore { snapshot } => client.post_response(
                "/v1/vms/restore",
                &RestoreRequest {
                    id: Some(id.into()),
                    snapshot: snapshot.into(),
                    task: task.into(),
                    agent: agent.into(),
                },
            ),
        }
    }
}

#[derive(Serialize)]
struct Report {
    mode: Mode,
    concurrency: usize,
    snapshot: Option<String>,
    batches: Vec<Batch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    comparison: Option<Vec<ComparisonRow>>,
}

#[derive(Serialize)]
struct Batch {
    mode: &'static str,
    launch_latency: Option<Stats>,
    total_batch_ms: f64,
    instances_per_sec: f64,
    succeeded: usize,
    failed: usize,
    instances: Vec<Instance>,
    spans: Vec<SpanStats>,
}

#[derive(Serialize)]
struct Instance {
    vm_id: String,
    task: String,
    agent: String,
    launch_ms: Option<f64>,
    exec_ms: Option<f64>,
    shutdown_ms: Option<f64>,
    vcpus: Option<u8>,
    mem_mib: Option<u64>,
    status: &'static str,
    errors: Vec<String>,
    warnings: Vec<String>,
    timings: Vec<OperationTiming>,
}

#[derive(Debug, PartialEq, Serialize)]
struct Stats {
    count: usize,
    min: f64,
    mean: f64,
    p50: f64,
    p95: f64,
    max: f64,
}

#[derive(Serialize)]
struct SpanStats {
    span: String,
    clock: &'static str,
    #[serde(flatten)]
    stats: Stats,
}

#[derive(Serialize)]
struct ComparisonRow {
    metric: &'static str,
    cold_ms: Option<f64>,
    restore_ms: Option<f64>,
    speedup: Option<f64>,
}

pub(crate) fn run(client: &Client<'_>, args: Args) -> Result<ExitCode> {
    ensure!(args.concurrency > 0, "--concurrency must be at least 1");
    ensure!(args.vcpus > 0, "--vcpus must be at least 1");
    ensure!(
        args.mem_mib > 0 && args.mem_mib.checked_mul(1024 * 1024).is_some(),
        "invalid --mem-mib"
    );
    for name in args.tasks.iter().chain(&args.agents) {
        validate_name(name).with_context(|| format!("invalid task or agent {name:?}"))?;
    }
    let pairs = matrix_pairs(&args.tasks, &args.agents);
    ensure!(
        !pairs.is_empty(),
        "at least one task and one agent are required"
    );
    let cold = Launch::Cold {
        vcpus: args.vcpus,
        mem_mib: args.mem_mib,
    };
    let launches = match args.mode {
        Mode::Cold => vec![cold],
        Mode::Restore | Mode::Compare => {
            let snapshot = args
                .snapshot
                .as_deref()
                .context("--snapshot is required in restore and compare modes")?;
            validate_name(snapshot)?;
            let restore = Launch::Restore { snapshot };
            if matches!(args.mode, Mode::Compare) {
                vec![cold, restore]
            } else {
                vec![restore]
            }
        }
    };

    let batches = launches
        .into_iter()
        .map(|launch| {
            run_batch(launch, &pairs, args.concurrency, |launch, task, agent| {
                run_instance(client, launch, task, agent, args.cmd.as_deref(), args.keep)
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let comparison = match batches.as_slice() {
        [cold, restore] => Some(compare(cold, restore)),
        _ => None,
    };
    let report = Report {
        mode: args.mode,
        concurrency: args.concurrency,
        snapshot: args.snapshot,
        batches,
        comparison,
    };
    if client.json {
        print_json(&report)?;
    } else {
        print_report(&report);
    }
    Ok(if report.batches.iter().any(|batch| batch.failed != 0) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn matrix_pairs<'a>(tasks: &'a [String], agents: &'a [String]) -> Vec<(&'a str, &'a str)> {
    tasks
        .iter()
        .flat_map(|task| {
            agents
                .iter()
                .map(move |agent| (task.as_str(), agent.as_str()))
        })
        .collect()
}

fn run_batch(
    launch: Launch<'_>,
    pairs: &[(&str, &str)],
    concurrency: usize,
    run_vm: impl Fn(Launch<'_>, &str, &str) -> Instance + Sync,
) -> Result<Batch> {
    let queue = Mutex::new(VecDeque::from_iter(pairs.iter().copied().enumerate()));
    let start = Instant::now();
    let work = || {
        let mut rows = Vec::new();
        loop {
            let item = queue.lock().unwrap().pop_front();
            let Some((index, (task, agent))) = item else {
                break;
            };
            rows.push((index, run_vm(launch, task, agent)));
        }
        rows
    };
    let mut rows = thread::scope(|scope| {
        let mut workers = Vec::new();
        for _ in 0..concurrency.min(pairs.len()) {
            workers.push(
                thread::Builder::new()
                    .spawn_scoped(scope, work)
                    .context("spawn benchmark worker")?,
            );
        }
        let mut rows = Vec::with_capacity(pairs.len());
        for worker in workers {
            rows.extend(
                worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("benchmark worker panicked"))?,
            );
        }
        Ok::<_, anyhow::Error>(rows)
    })?;
    let elapsed = start.elapsed();
    rows.sort_unstable_by_key(|&(index, _)| index);
    let instances: Vec<_> = rows.into_iter().map(|(_, instance)| instance).collect();
    let succeeded = instances
        .iter()
        .filter(|instance| instance.errors.is_empty())
        .count();
    let failed = instances.len() - succeeded;
    let spans = aggregate_spans(instances.iter().flat_map(|instance| &instance.timings));
    Ok(Batch {
        mode: launch.name(),
        launch_latency: statistics(
            instances
                .iter()
                .filter_map(|instance| instance.launch_ms)
                .collect(),
        ),
        total_batch_ms: milliseconds(elapsed),
        instances_per_sec: if elapsed.is_zero() {
            0.0
        } else {
            succeeded as f64 / elapsed.as_secs_f64()
        },
        succeeded,
        failed,
        instances,
        spans,
    })
}

fn run_instance(
    client: &Client<'_>,
    launch: Launch<'_>,
    task: &str,
    agent: &str,
    cmd: Option<&str>,
    keep: bool,
) -> Instance {
    let mut instance = Instance {
        vm_id: format!("bench-{}", new_id()),
        task: task.into(),
        agent: agent.into(),
        launch_ms: None,
        exec_ms: None,
        shutdown_ms: None,
        vcpus: None,
        mem_mib: None,
        status: "succeeded",
        errors: Vec::new(),
        warnings: Vec::new(),
        timings: Vec::new(),
    };
    let start = Instant::now();
    let response = launch.request(client, &instance.vm_id, task, agent);
    // A conflicting ID belongs to another request. For other launch errors, the
    // daemon may already have created our VM, including when the response was lost.
    let conflict = response
        .as_ref()
        .is_ok_and(|response| response.status == 409);
    let response = response.and_then(Response::json::<VmOperation>);
    let launch_ms = milliseconds(start.elapsed());
    let launched = match response {
        Ok(response) => {
            instance.vcpus = Some(response.vm.vcpus);
            instance.mem_mib = Some(response.vm.mem_mib);
            instance.warnings.extend(response.warnings);
            instance.timings.push(response.timing);
            if response.vm.state == VmState::Running {
                instance.launch_ms = Some(launch_ms);
                true
            } else {
                instance.errors.push(format!(
                    "launch returned {:?} instead of Running",
                    response.vm.state
                ));
                false
            }
        }
        Err(error) => {
            instance.errors.push(format!("launch failed: {error:#}"));
            false
        }
    };

    if launched && let Some(cmd) = cmd {
        let request = ExecRequest {
            cmd: vec!["/bin/sh".into(), "-c".into(), cmd.into()],
            env: Vec::new(),
            workdir: None,
            timeout_secs: None,
        };
        let start = Instant::now();
        let response =
            client.post::<ExecOperation>(&format!("/v1/vms/{}/exec", instance.vm_id), &request);
        instance.exec_ms = Some(milliseconds(start.elapsed()));
        match response {
            Ok(response) => {
                instance.timings.push(response.timing);
                if response.result.exit_code != 0 {
                    instance.errors.push(format!(
                        "exec exited with code {}",
                        response.result.exit_code
                    ));
                }
            }
            Err(error) => instance.errors.push(format!("exec failed: {error:#}")),
        }
    }

    if !conflict {
        let start = Instant::now();
        let response = client.post_response(
            &format!("/v1/vms/{}/shutdown", instance.vm_id),
            &serde_json::json!({}),
        );
        instance.shutdown_ms = Some(milliseconds(start.elapsed()));
        match response {
            Ok(response) if !launched && response.status == 404 => (),
            result => match result.and_then(Response::json::<VmOperation>) {
                Ok(response) => {
                    instance.warnings.extend(response.warnings);
                    instance.timings.push(response.timing);
                    if response.vm.state != VmState::Stopped {
                        instance.errors.push(format!(
                            "shutdown returned {:?} instead of Stopped",
                            response.vm.state
                        ));
                    }
                }
                Err(error) => instance.errors.push(format!("shutdown failed: {error:#}")),
            },
        }
        if !keep {
            match client.request(
                "DELETE",
                &format!("/v1/vms/{}?force=true", instance.vm_id),
                &[],
            ) {
                Ok(response) if !launched && response.status == 404 => (),
                result => {
                    if let Err(error) = result.and_then(Response::json::<serde_json::Value>) {
                        instance.errors.push(format!("remove failed: {error:#}"));
                    }
                }
            }
        }
    }
    if !instance.errors.is_empty() {
        instance.status = "failed";
    }
    instance
}

fn statistics(mut samples: Vec<f64>) -> Option<Stats> {
    samples.sort_unstable_by(f64::total_cmp);
    let count = samples.len();
    Some(Stats {
        count,
        min: *samples.first()?,
        mean: samples.iter().sum::<f64>() / count as f64,
        p50: percentile(&samples, 0.50),
        p95: percentile(&samples, 0.95),
        max: *samples.last()?,
    })
}

// Interpolate between neighboring samples at rank (n - 1) * p.
fn percentile(sorted: &[f64], p: f64) -> f64 {
    let rank = (sorted.len() - 1) as f64 * p;
    let lower = rank.floor() as usize;
    let upper = rank.ceil() as usize;
    sorted[lower] + (sorted[upper] - sorted[lower]) * rank.fract()
}

fn aggregate_spans<'a>(operations: impl Iterator<Item = &'a OperationTiming>) -> Vec<SpanStats> {
    let mut samples = BTreeMap::<_, Vec<_>>::new();
    for span in operations.flat_map(|timing| &timing.spans) {
        let (name, clock, duration) = match span {
            TimingSpan::Host {
                name, duration_ms, ..
            } => (name, "host", duration_ms),
            TimingSpan::Guest {
                name, duration_ms, ..
            } => (name, "guest_monotonic", duration_ms),
        };
        samples.entry((name, clock)).or_default().push(*duration);
    }
    samples
        .into_iter()
        .filter_map(|((span, clock), durations)| {
            Some(SpanStats {
                span: span.clone(),
                clock,
                stats: statistics(durations)?,
            })
        })
        .collect()
}

fn compare(cold: &Batch, restore: &Batch) -> Vec<ComparisonRow> {
    let cold = cold.launch_latency.as_ref();
    let restore = restore.launch_latency.as_ref();
    [
        (
            "mean",
            cold.map(|stats| stats.mean),
            restore.map(|stats| stats.mean),
        ),
        (
            "p50",
            cold.map(|stats| stats.p50),
            restore.map(|stats| stats.p50),
        ),
        (
            "p95",
            cold.map(|stats| stats.p95),
            restore.map(|stats| stats.p95),
        ),
    ]
    .into_iter()
    .map(|(metric, cold_ms, restore_ms)| {
        let speedup = cold_ms
            .zip(restore_ms)
            .and_then(|(cold, restore)| (restore > 0.0).then(|| cold / restore));
        ComparisonRow {
            metric,
            cold_ms,
            restore_ms,
            speedup,
        }
    })
    .collect()
}

fn print_report(report: &Report) {
    for batch in &report.batches {
        println!("{} batch", batch.mode);
        println!(
            "Elapsed {:.2} ms   Throughput {:.2} instances/s   Succeeded {}   Failed {}",
            batch.total_batch_ms, batch.instances_per_sec, batch.succeeded, batch.failed
        );
        println!();
        println!("Request-to-ready launch latency (ms)");
        print_stats_header();
        if let Some(stats) = &batch.launch_latency {
            print_stats(stats);
        }
        println!();
        println!(
            "{:<32} {:<16} {:<16} {:>11} {:>10} {:>13}  STATUS",
            "VM ID", "TASK", "AGENT", "LAUNCH (MS)", "EXEC (MS)", "SHUTDOWN (MS)"
        );
        for instance in &batch.instances {
            println!(
                "{:<32} {:<16} {:<16} {:>11} {:>10} {:>13}  {}",
                instance.vm_id,
                instance.task,
                instance.agent,
                metric(instance.launch_ms),
                metric(instance.exec_ms),
                metric(instance.shutdown_ms),
                instance.status
            );
            for error in &instance.errors {
                println!("  {error}");
            }
            for warning in &instance.warnings {
                println!("  Warning: {warning}");
            }
        }
        println!();
        println!("Span latency (ms)");
        print!("{:<32} {:<16} ", "SPAN", "CLOCK");
        print_stats_header();
        for span in &batch.spans {
            print!("{:<32} {:<16} ", span.span, span.clock);
            print_stats(&span.stats);
        }
        println!();
    }
    if let Some(comparison) = &report.comparison {
        println!("Request-to-ready comparison");
        println!(
            "{:<8} {:>12} {:>12} {:>10}",
            "METRIC", "COLD (MS)", "RESTORE (MS)", "SPEEDUP"
        );
        for row in comparison {
            let speedup = row
                .speedup
                .map_or_else(|| "-".into(), |value| format!("{value:.2}x"));
            println!(
                "{:<8} {:>12} {:>12} {:>10}",
                row.metric,
                metric(row.cold_ms),
                metric(row.restore_ms),
                speedup
            );
        }
        if let [cold, restore] = report.batches.as_slice()
            && cold
                .instances
                .iter()
                .zip(&restore.instances)
                .any(|(cold, restore)| {
                    cold.vcpus.zip(restore.vcpus).is_some_and(|(a, b)| a != b)
                        || cold
                            .mem_mib
                            .zip(restore.mem_mib)
                            .is_some_and(|(a, b)| a != b)
                })
        {
            println!("Cold boot and restore used different VM sizes.");
        }
    }
}

fn metric(value: Option<f64>) -> String {
    value.map_or_else(|| "-".into(), |value| format!("{value:.2}"))
}

fn print_stats_header() {
    println!(
        "{:>5} {:>9} {:>9} {:>9} {:>9} {:>9}",
        "COUNT", "MIN", "MEAN", "P50", "P95", "MAX"
    );
}

fn print_stats(stats: &Stats) {
    println!(
        "{:>5} {:>9.2} {:>9.2} {:>9.2} {:>9.2} {:>9.2}",
        stats.count, stats.min, stats.mean, stats.p50, stats.p95, stats.max
    );
}

#[cfg(test)]
mod tests {
    use matrix_core::model::GuestClock;

    use super::*;

    #[test]
    fn interpolates_percentiles_and_handles_small_samples() {
        let stats = statistics(vec![40.0, 10.0, 20.0, 50.0, 30.0]).unwrap();
        assert_eq!(stats.p50, 30.0);
        assert!((stats.p95 - 48.0).abs() < 1e-10);
        let stats = statistics(vec![2.0, 8.0]).unwrap();
        assert_eq!(stats.p50, 5.0);
        assert!((stats.p95 - 7.7).abs() < 1e-10);
        let stats = statistics(vec![7.0]).unwrap();
        assert_eq!((stats.p50, stats.p95), (7.0, 7.0));
        assert!(statistics(Vec::new()).is_none());
    }

    #[test]
    fn expands_tasks_in_order_with_agents_in_order_inside_each_task() {
        let tasks = ["beta".into(), "alpha".into()];
        let agents = ["claude".into(), "codex".into()];
        assert_eq!(
            matrix_pairs(&tasks, &agents),
            [
                ("beta", "claude"),
                ("beta", "codex"),
                ("alpha", "claude"),
                ("alpha", "codex")
            ]
        );
    }

    #[test]
    fn aggregates_span_durations_across_instances_by_name_and_clock() {
        let timing = |id: &str, host, guest| OperationTiming {
            op: "exec".into(),
            vm_id: id.into(),
            task: None,
            agent: None,
            total_ms: 500.0,
            spans: vec![
                TimingSpan::Host {
                    name: "guest_exec".into(),
                    start_ms: 42.0,
                    duration_ms: host,
                },
                TimingSpan::Guest {
                    name: "guest_exec".into(),
                    clock: GuestClock::GuestMonotonic,
                    guest_offset_ms: 100.0,
                    duration_ms: guest,
                },
            ],
        };
        let operations = [timing("a", 6.0, 2.0), timing("b", 10.0, 4.0)];
        let summary = aggregate_spans(operations.iter());
        assert_eq!(summary.len(), 2);
        let metrics = |clock| {
            let row = summary.iter().find(|row| row.clock == clock).unwrap();
            assert_eq!(row.span, "guest_exec");
            (
                row.stats.count,
                row.stats.min,
                row.stats.mean,
                row.stats.max,
            )
        };
        assert_eq!(metrics("guest_monotonic"), (2, 2.0, 3.0, 4.0));
        assert_eq!(metrics("host"), (2, 6.0, 8.0, 10.0));
    }
}
