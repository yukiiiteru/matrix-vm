use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::model::{GuestClock, VmRecord};
pub use crate::model::{OperationTiming, TimingSpan};

pub fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

pub fn timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub struct SpanRecorder {
    started: Instant,
    spans: Vec<TimingSpan>,
}

impl Default for SpanRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl SpanRecorder {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            spans: Vec::new(),
        }
    }

    pub fn measure<T>(&mut self, name: &str, action: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let result = action();
        self.spans.push(TimingSpan::Host {
            name: name.into(),
            start_ms: milliseconds(start.duration_since(self.started)),
            duration_ms: milliseconds(start.elapsed()),
        });
        result
    }

    pub fn guest_spans(&mut self, spans: Vec<TimingSpan>) {
        self.spans.extend(
            spans
                .into_iter()
                .filter(|span| matches!(span, TimingSpan::Guest { .. })),
        );
    }

    pub fn finish(self, op: &str, vm: &VmRecord) -> OperationTiming {
        OperationTiming {
            op: op.into(),
            vm_id: vm.id.clone(),
            task: vm.task.clone(),
            agent: vm.agent.clone(),
            total_ms: milliseconds(self.started.elapsed()),
            spans: self.spans,
        }
    }
}

pub fn guest_span(name: &str, origin: Instant, start: Instant) -> TimingSpan {
    TimingSpan::Guest {
        name: name.into(),
        clock: GuestClock::GuestMonotonic,
        guest_offset_ms: milliseconds(start.duration_since(origin)),
        duration_ms: milliseconds(start.elapsed()),
    }
}

#[cfg(feature = "host")]
pub use journal::AuditLogger;

#[cfg(feature = "host")]
mod journal {
    use std::{
        fs::{File, OpenOptions},
        io::{BufRead, BufReader, Write},
        path::{Path, PathBuf},
        sync::Mutex,
    };

    use anyhow::{Context, Result};
    use serde::Serialize;

    use crate::model::{AuditEvent, OperationTiming};

    pub struct AuditLogger {
        dir: PathBuf,
        write_lock: Mutex<()>,
    }

    impl AuditLogger {
        pub fn new(dir: &Path) -> Self {
            Self {
                dir: dir.into(),
                write_lock: Mutex::new(()),
            }
        }

        fn append(&self, name: &str, record: &impl Serialize) -> Result<()> {
            let mut line = serde_json::to_vec(record)?;
            line.push(b'\n');
            let _guard = self.write_lock.lock().unwrap();
            let path = self.dir.join(name);
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .with_context(|| format!("open {}", path.display()))?;
            file.write_all(&line)?;
            Ok(())
        }

        pub fn audit(&self, event: &AuditEvent<'_>) -> Result<()> {
            self.append("audit.jsonl", event)
        }

        pub fn timing(&self, timing: &OperationTiming) -> Result<()> {
            self.append("timings.jsonl", timing)
        }

        pub fn timings(&self) -> Result<Vec<OperationTiming>> {
            let _guard = self.write_lock.lock().unwrap();
            let file = match File::open(self.dir.join("timings.jsonl")) {
                Ok(file) => file,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(err) => return Err(err.into()),
            };
            BufReader::new(file)
                .lines()
                .map(|line| Ok(serde_json::from_str(&line?)?))
                .collect()
        }
    }
}
