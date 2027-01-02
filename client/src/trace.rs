mod native;
use crate::read_operations::Platform;
use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const DIAGNOSTIC: &str = "VisionTest performance trace is unavailable or incomplete.";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Invocation,
    CliPrepare,
    ComponentInit,
    Operation,
    Health,
    RequestPrepare,
    HttpExchange,
    ResponseProcess,
    Poll,
    PollWait,
    ScreenshotParse,
    ScreenshotDecode,
    ScreenshotWrite,
    DeviceDiscovery,
    Adb,
    Simctl,
    ProcessLaunch,
}
impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::Invocation => "invocation",
            Self::CliPrepare => "cli.prepare",
            Self::ComponentInit => "component.init",
            Self::Operation => "operation",
            Self::Health => "health",
            Self::RequestPrepare => "request.prepare",
            Self::HttpExchange => "http.exchange",
            Self::ResponseProcess => "response.process",
            Self::Poll => "poll",
            Self::PollWait => "poll.wait",
            Self::ScreenshotParse => "screenshot.parse",
            Self::ScreenshotDecode => "screenshot.decode",
            Self::ScreenshotWrite => "screenshot.write",
            Self::DeviceDiscovery => "device.discovery",
            Self::Adb => "adb",
            Self::Simctl => "simctl",
            Self::ProcessLaunch => "process.launch",
        }
    }
}

#[derive(Clone, Copy)]
pub enum Metric {
    RequestBytes,
    ResponseBytes,
    DecodedBytes,
    PollCount,
    WaitNs,
    IpcHandshakeNs,
    QueueWaitNs,
    ExecutionNs,
}
impl Metric {
    fn name(self) -> &'static str {
        match self {
            Self::RequestBytes => "requestBytes",
            Self::ResponseBytes => "responseBytes",
            Self::DecodedBytes => "decodedBytes",
            Self::PollCount => "pollCount",
            Self::WaitNs => "waitNs",
            Self::IpcHandshakeNs => "ipcHandshakeNs",
            Self::QueueWaitNs => "queueWaitNs",
            Self::ExecutionNs => "executionNs",
        }
    }
}

fn id() -> String {
    Uuid::new_v4().simple().to_string()
}

#[derive(Default)]
struct Counts {
    started: u64,
    completed: u64,
    dropped: u64,
}

struct Shutdown {
    counts: Counts,
    deadline: Instant,
}

struct Writer {
    counts: Counts,
    sender: mpsc::SyncSender<Value>,
    done: mpsc::Receiver<bool>,
}
pub struct Session {
    id: String,
    origin: Instant,
    shutdown: Arc<OnceLock<Shutdown>>,
    writer: Mutex<Option<Writer>>,
    complete: OnceLock<bool>,
}

fn open_file(path: &Path) -> io::Result<File> {
    let path = crate::host_process::normalize(&std::path::absolute(path)?);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if path.symlink_metadata().is_ok_and(|m| !m.is_file()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    file.try_lock()?;
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;

        // Linux flock does not conflict with FileChannel's POSIX locks. An OFD lock
        // belongs to this open file and survives other daemon requests closing theirs.
        // SAFETY: zero gives a whole-file range and the required zero l_pid.
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = libc::F_WRLCK as _;
        lock.l_whence = libc::SEEK_SET as _;
        // SAFETY: the live descriptor and initialized flock have the required libc layout.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &mut lock) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(file)
}

fn drain(
    mut file: File,
    records: mpsc::Receiver<Value>,
    shutdown: &OnceLock<Shutdown>,
    session: &str,
) -> io::Result<bool> {
    let expired = || {
        shutdown
            .get()
            .is_some_and(|end| Instant::now() >= end.deadline)
    };
    let len = file.metadata()?.len();
    let mut last = [0];
    if len > 0 && file.read_at(&mut last, len - 1)? == 1 && last[0] != b'\n' {
        file.write_all(b"\n")?;
    }
    let mut written = 0u64;
    for event in records {
        if expired() {
            return Ok(false);
        }
        writeln!(file, "{event}")?;
        written += 1;
    }
    let Some(end) = shutdown.get() else {
        return Ok(false);
    };
    let Counts {
        started,
        completed,
        dropped,
    } = end.counts;
    let complete = started == completed && dropped == 0;
    let terminal = json!({"type":"session.end","sessionId":session,"written":written,"dropped":dropped,
        "invocationsStarted":started,"invocationsCompleted":completed,"complete":complete});
    if expired() {
        return Ok(false);
    }
    writeln!(file, "{terminal}")?;
    file.flush()?;
    Ok(complete)
}

impl Session {
    pub fn open(
        path: &Path,
        mode: &'static str,
        version: &str,
        origin: Instant,
    ) -> io::Result<Arc<Self>> {
        let file = open_file(path)?;
        let (sender, records) = mpsc::sync_channel(4096);
        let (finished, done) = mpsc::channel();
        let shutdown = Arc::new(OnceLock::new());
        let shared = shutdown.clone();
        let session = id();
        let writer_id = session.clone();
        std::thread::Builder::new()
            .name("visiontest-trace".into())
            .spawn(move || {
                let complete = drain(file, records, &shared, &writer_id).unwrap_or(false);
                let _ = finished.send(complete);
            })?;
        let session = Arc::new(Self {
            id: session,
            origin,
            shutdown,
            writer: Mutex::new(Some(Writer {
                sender,
                done,
                counts: Counts::default(),
            })),
            complete: OnceLock::new(),
        });
        let mut clock = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: clock points to writable storage for one timespec.
        unsafe {
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut clock);
        }
        let now = Duration::new(clock.tv_sec as u64, clock.tv_nsec as u32);
        session.emit(json!({"type":"session","sessionId":session.id,"mode":mode,"schemaVersion":1,
            "visionTestVersion":version,"originNs":now.saturating_sub(origin.elapsed()).as_nanos()}));
        Ok(session)
    }
    fn emit(&self, value: Value) {
        self.record(value, false);
    }
    fn record(&self, value: Value, completes_invocation: bool) {
        let mut guard = self.writer.lock().unwrap();
        let Some(writer) = guard.as_mut() else { return };
        if writer.sender.try_send(value).is_err() {
            writer.counts.dropped += 1;
        }
        if completes_invocation {
            writer.counts.completed += 1;
        }
    }
    pub fn close(&self) -> bool {
        *self.complete.get_or_init(|| {
            let deadline = Instant::now() + Duration::from_secs(1);
            let Some(Writer {
                sender,
                done,
                counts,
            }) = self.writer.lock().unwrap().take()
            else {
                return false;
            };
            // Removing the writer seals both invocation admission and event accounting.
            let _ = self.shutdown.set(Shutdown { counts, deadline });
            drop(sender);
            done.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or(false)
        })
    }
    pub fn invocation(
        self: &Arc<Self>,
        operation: &'static str,
        platform: Option<Platform>,
    ) -> Option<Span> {
        self.invocation_at(operation, platform, Instant::now())
    }
    pub fn invocation_at(
        self: &Arc<Self>,
        operation: &'static str,
        platform: Option<Platform>,
        start: Instant,
    ) -> Option<Span> {
        let sequence = {
            let mut guard = self.writer.lock().unwrap();
            let writer = guard.as_mut()?;
            writer.counts.started += 1;
            writer.counts.started
        };
        let invocation = Arc::new(Invocation {
            session: self.clone(),
            id: id(),
            sequence,
            operation,
            platform: platform.map(|p| match p {
                Platform::Android => "android",
                Platform::Ios => "ios",
            }),
        });
        Some(Span::new(invocation, Stage::Invocation, None, start))
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

struct Invocation {
    session: Arc<Session>,
    id: String,
    sequence: u64,
    operation: &'static str,
    platform: Option<&'static str>,
}

#[derive(Clone)]
pub struct Span(Arc<ActiveSpan>);
struct ActiveSpan {
    invocation: Arc<Invocation>,
    id: String,
    parent: Option<String>,
    start: Instant,
    stage: Stage,
    finished: AtomicBool,
    success: OnceLock<bool>,
    metrics: Mutex<serde_json::Map<String, Value>>,
}
impl Span {
    fn new(
        invocation: Arc<Invocation>,
        stage: Stage,
        parent: Option<String>,
        start: Instant,
    ) -> Self {
        Self(Arc::new(ActiveSpan {
            invocation,
            stage,
            parent,
            start,
            id: id(),
            finished: AtomicBool::new(false),
            success: OnceLock::new(),
            metrics: Mutex::default(),
        }))
    }
    pub fn child(&self, stage: Stage) -> Self {
        Self::new(
            self.0.invocation.clone(),
            stage,
            Some(self.0.id.clone()),
            Instant::now(),
        )
    }
    pub fn prepared(&self, code: u8) {
        Self::new(
            self.0.invocation.clone(),
            Stage::CliPrepare,
            Some(self.0.id.clone()),
            self.0.invocation.session.origin,
        )
        .finish(code);
    }
    pub fn metric(&self, metric: Metric, count: u64) {
        let mut metrics = self.0.metrics.lock().unwrap();
        let value = metrics.entry(metric.name()).or_insert(Value::from(0));
        *value = Value::from(
            value
                .as_u64()
                .unwrap_or_default()
                .saturating_add(count)
                .min(i64::MAX as u64),
        );
    }
    pub fn operation_outcome(&self, success: bool) {
        let _ = self.0.success.set(success);
    }
    pub fn finish(&self, code: u8) {
        let category = match code {
            0 => None,
            2 => Some("validation"),
            3 => Some("unreachable"),
            4 => Some("device_missing"),
            5 => Some("unsupported_platform"),
            _ => Some("other"),
        };
        self.0
            .end(if code == 0 { "returned" } else { "thrown" }, category);
    }
    pub fn cancelled(&self) {
        self.0.end("cancelled", None);
    }
    pub(crate) fn transport_error(&self) {
        self.0.end("thrown", Some("transport"));
    }
    pub fn timeout(&self) {
        self.0.end("timeout", None);
    }
    pub fn close_session(&self) -> bool {
        self.0.invocation.session.close()
    }
}
impl ActiveSpan {
    fn end(&self, outcome: &str, category: Option<&str>) {
        if self.finished.swap(true, Relaxed) {
            return;
        }
        let invocation = &self.invocation;
        let session = &invocation.session;
        let mut event = json!({"sessionId":session.id,"invocationId":invocation.id,"invocationSequence":invocation.sequence,
            "spanId":self.id,"parentSpanId":self.parent,"process":"host","platform":invocation.platform,
            "operation":invocation.operation,"stage":self.stage.name(),
            "startOffsetNs":self.start.saturating_duration_since(session.origin).as_nanos(),
            "durationNs":self.start.elapsed().as_nanos(),"outcome":outcome,
            "operationOutcome":match self.success.get(){Some(true)=>"success",Some(false)=>"failure",None=>"unknown"}});
        if let Some(category) = category {
            event["errorCategory"] = Value::from(category);
        }
        let metrics = std::mem::take(&mut *self.metrics.lock().unwrap());
        if !metrics.is_empty() {
            event["metrics"] = Value::Object(metrics);
        }
        session.record(event, self.stage == Stage::Invocation);
    }
}
impl Drop for ActiveSpan {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.end("thrown", Some("other"));
        } else {
            self.end("cancelled", None);
        }
    }
}

pub fn trace_result<T, E>(
    parent: Option<&Span>,
    stage: Stage,
    operation: impl FnOnce(Option<&Span>) -> Result<T, E>,
) -> Result<T, E> {
    let span = parent.map(|parent| parent.child(stage));
    let result = operation(span.as_ref());
    if let Some(span) = span {
        span.finish(u8::from(result.is_err()));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_freezes_active_invocations_before_the_writer_drains() {
        let path = std::env::temp_dir().join(id());
        let session = Session::open(&path, "mcp", "test", Instant::now()).unwrap();
        let span = session.invocation("help", None).unwrap();
        // Keep the receiver waiting until the invocation finishes after the cutoff.
        let hold = {
            let writer = session.writer.lock().unwrap();
            writer.as_ref().unwrap().sender.clone()
        };
        let complete = std::thread::scope(|scope| {
            let closing = scope.spawn(|| session.close());
            while session.writer.lock().unwrap().is_some() {
                std::thread::yield_now();
            }
            assert!(session.invocation("version", None).is_none());
            span.finish(0);
            drop(hold);
            closing.join().unwrap()
        });
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let footer: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(footer["type"], "session.end");
        assert_eq!(footer["invocationsStarted"], 1);
        assert_eq!(footer["invocationsCompleted"], 0);
        assert_eq!(footer["complete"], false);
        assert!(!complete);
        assert!(!session.close());
    }

    #[test]
    fn full_queue_drops_without_blocking_and_stalled_writer_has_a_bounded_drain() {
        let (sender, _records) = mpsc::sync_channel(1);
        let (_finish, done) = mpsc::channel();
        let session = Session {
            id: id(),
            origin: Instant::now(),
            shutdown: Arc::default(),
            writer: Mutex::new(Some(Writer {
                sender,
                done,
                counts: Counts::default(),
            })),
            complete: OnceLock::new(),
        };
        session.emit(json!({}));
        session.emit(json!({}));
        let start = Instant::now();
        assert!(!session.close());
        assert_eq!(session.shutdown.get().unwrap().counts.dropped, 1);
        assert!(start.elapsed() < Duration::from_secs(3));
        assert!(!session.close());
    }

    #[test]
    fn writer_error_or_expired_drain_cannot_mark_a_session_complete() {
        let path = std::env::temp_dir().join(id());
        let file = open_file(&path).unwrap();
        let (sender, records) = mpsc::channel();
        sender.send(json!({})).unwrap();
        drop(sender);
        let shutdown = OnceLock::new();
        assert!(drain(File::open(&path).unwrap(), records, &shutdown, "test").is_err());
        let (_, empty) = mpsc::channel();
        shutdown.get_or_init(|| Shutdown {
            counts: Counts::default(),
            deadline: Instant::now(),
        });
        assert!(!drain(file, empty, &shutdown, "test").unwrap());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        std::fs::remove_file(path).unwrap();
    }
}
