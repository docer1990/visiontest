use crate::host_dispatch::{self, ExecutionOutput, Job, Queued};
use crate::protocol::{CHUNK, CONTROL, Connection, FRAME, OUTPUT, VERSION, valid_build};
use crate::runtime::Runtime;
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io;
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use visiontest::host_operations::{ActionReplies, OperationStop};
use visiontest::trace::{DIAGNOSTIC, Metric, Session, Span};

const POLL: Duration = Duration::from_millis(25);
const IDLE: Duration = Duration::from_secs(15 * 60);
const DRAIN: Duration = Duration::from_secs(30);
const QUEUE_AGE: Duration = Duration::from_secs(30);
const REQUEST_AGE: Duration = Duration::from_secs(7200);
const MAX_PREPARING: usize = 8;
const MAX_QUEUE: usize = 32;
const MAX_CONNECTIONS: usize = 64;

#[derive(Default)]
pub struct Fences {
    android: AtomicBool,
    ios: AtomicBool,
}

impl Fences {
    pub fn platform(&self, platform: visiontest::read_operations::Platform) -> &AtomicBool {
        use visiontest::read_operations::Platform;
        match platform {
            Platform::Android => &self.android,
            Platform::Ios => &self.ios,
        }
    }
    fn any(&self) -> bool {
        self.android.load(Ordering::Acquire) || self.ios.load(Ordering::Acquire)
    }
}

type Execute<'a> = dyn Fn(Job, &Request, &Fences) -> ExecutionOutput + Sync + 'a;

pub(crate) struct Request {
    id: String,
    socket: UnixStream,
    accepted: Instant,
    pub(crate) cancelled: AtomicBool,
    pub(crate) trace: Option<Span>,
    trace_failed: bool,
}

impl Request {
    #[cfg(test)]
    pub(crate) fn test_pair() -> (Self, UnixStream) {
        let (socket, client) = UnixStream::pair().unwrap();
        (
            Self {
                id: "test".into(),
                socket,
                accepted: Instant::now(),
                trace: None,
                trace_failed: false,
                cancelled: AtomicBool::new(false),
            },
            client,
        )
    }

    fn finish_trace(&self, code: u8, stop: Option<OperationStop>, stderr: &mut String) {
        if let Some(span) = &self.trace {
            host_dispatch::finish_span(span, code, stop);
        }
        if self.trace_failed
            || self
                .trace
                .as_ref()
                .is_some_and(|span| !span.close_session())
        {
            stderr.insert_str(0, &format!("{DIAGNOSTIC}\n"));
        }
    }

    fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn can_send(&self) -> bool {
        if self.cancelled.load(Ordering::Acquire) {
            return false;
        }
        #[cfg(target_os = "linux")]
        if crate::protocol::check_reply_stream(&socket2::SockRef::from(&self.socket)).is_err() {
            return false;
        }
        !control_pending(&self.socket).unwrap_or(true)
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

struct State {
    preparing: usize,
    queued: VecDeque<(Arc<Request>, Queued<Job>)>,
    active: Option<(Arc<Request>, Instant)>,
    stop_at: Option<Instant>,
    last_activity: Instant,
}

struct Host<'a> {
    version: &'a str,
    build: &'a str,
    state: Mutex<State>,
    fences: Fences,
    closed: AtomicBool,
}

pub fn serve(
    runtime: &Runtime,
    version: &str,
    build: &str,
    interrupted: &AtomicBool,
    execute: impl Fn(Job, &Request, &Fences) -> ExecutionOutput + Sync,
) -> Result<()> {
    let Some(lease) = runtime.bind_host(version, build)? else {
        return Ok(());
    };
    let listener = lease.listener();
    listener.set_nonblocking(true)?;
    let host = Host {
        version,
        build,
        state: Mutex::new(State {
            preparing: 0,
            queued: VecDeque::new(),
            active: None,
            stop_at: None,
            last_activity: Instant::now(),
        }),
        fences: Fences::default(),
        closed: AtomicBool::new(false),
    };

    let result = thread::scope(|scope| {
        let worker = thread::Builder::new().spawn_scoped(scope, || host.work(&execute))?;
        let mut handlers = Vec::<thread::ScopedJoinHandle<'_, ()>>::new();
        let result = loop {
            let finished = handlers.extract_if(.., |handler| handler.is_finished());
            for handler in finished {
                let _ = handler.join();
            }
            if host.should_close(interrupted.load(Ordering::Relaxed)) {
                break Ok(());
            }
            match listener.accept() {
                Ok((stream, _)) if handlers.len() < MAX_CONNECTIONS => {
                    let host = &host;
                    let handler = thread::Builder::new().spawn_scoped(scope, move || {
                        let _ = host.handle(stream);
                    });
                    match handler {
                        Ok(handler) => handlers.push(handler),
                        Err(error) => break Err(error),
                    }
                }
                Ok(_) => (),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
                Err(error) => break Err(error),
            }
        };
        host.close();
        for handler in handlers {
            let _ = handler.join();
        }
        let _ = worker.join();
        result
    });
    visiontest::management::cleanup();
    result.context("Daemon socket accept failed")
}

impl Host<'_> {
    fn should_close(&self, interrupted: bool) -> bool {
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        if let Some((request, started)) = &state.active
            && now.duration_since(*started) >= REQUEST_AGE
        {
            request.cancel();
        }
        let idle = state.active.is_none() && state.queued.is_empty();
        if idle
            && state.preparing == 0
            && !self.fences.any()
            && now.duration_since(state.last_activity) >= IDLE
        {
            state.stop_at.get_or_insert(now);
        }
        interrupted
            || state
                .stop_at
                .is_some_and(|deadline| idle || now >= deadline)
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        let mut state = self.state.lock().unwrap();
        for (request, _) in state.queued.drain(..) {
            request.cancel();
        }
        if let Some((request, _)) = &state.active {
            request.cancel();
        }
    }

    fn handle(&self, stream: UnixStream) -> Result<()> {
        stream.set_nonblocking(false)?;
        let connection = Connection::new(stream.try_clone()?, &self.closed)?;
        let hello = connection.receive(Instant::now() + CONTROL, || Ok(()))?;
        let remote_version = hello["appVersion"].as_str().unwrap_or_default();
        let remote_build = hello["build"].as_str().unwrap_or_default();
        ensure!(
            hello["kind"] == "hello"
                && hello["protocol"].as_u64() == Some(VERSION)
                && !remote_version.trim().is_empty()
                && remote_version.encode_utf16().count() <= 128
                && valid_build(remote_build),
            "Invalid daemon hello"
        );
        let compatible = remote_version == self.version && remote_build == self.build;
        connection.send(&json!({
            "kind": "ready", "protocol": VERSION, "appVersion": self.version, "build": self.build,
        }))?;
        let message = connection.receive(Instant::now() + CONTROL, || Ok(()))?;
        match message["kind"].as_str() {
            Some("status") => {
                let status = {
                    let state = self.state.lock().unwrap();
                    json!({"kind": "status", "details": {
                        "running": state.stop_at.is_none(),
                        "pid": std::process::id(), "compatible": compatible,
                        "initializationCount": 0, "reuseCount": 0,
                        "preparing": state.preparing, "active": state.active.is_some(), "queued": state.queued.len(), "fenced": self.fences.any(),
                    }})
                };
                connection.send(&status)
            }
            Some("stop") => {
                let mut state = self.state.lock().unwrap();
                state.stop_at.get_or_insert_with(|| Instant::now() + DRAIN);
                connection.send(&json!({"kind": "stop", "accepted": true}))
            }
            Some("execute") => {
                let id = request_id(&message).unwrap_or("daemon");
                if !compatible {
                    return respond(
                        &connection,
                        id,
                        1,
                        "",
                        "Incompatible daemon application build; run 'visiontest daemon stop' then retry explicitly",
                        ActionReplies::None,
                    );
                }
                if let Err(error) = validate_request(&message) {
                    return respond(
                        &connection,
                        id,
                        1,
                        "",
                        &error.to_string(),
                        ActionReplies::None,
                    );
                }
                self.handle_execution(&connection, stream, message)
            }
            _ => bail!("Expected daemon request"),
        }
    }

    fn handle_execution(
        &self,
        connection: &Connection<'_>,
        stream: UnixStream,
        message: Value,
    ) -> Result<()> {
        let entry = Instant::now();
        let id = request_id(&message)?;
        let flow = message["arguments"][0] == "flow";
        if flow {
            let mut state = self.state.lock().unwrap();
            if state.stop_at.is_some() || state.preparing >= MAX_PREPARING {
                drop(state);
                return respond(
                    connection,
                    id,
                    1,
                    "",
                    "Daemon busy; request was not executed",
                    ActionReplies::None,
                );
            }
            state.preparing += 1;
        }
        let path = message["tracePath"]
            .as_str()
            .filter(|path| !path.trim().is_empty());
        let trace = path.and_then(|path| {
            use visiontest::read_operations::Platform;
            let file = Path::new(message["cwd"].as_str()?).join(path);
            // Only the elapsed client interval crosses the process boundary.
            let origin = message["traceClientPrepareNs"]
                .as_u64()
                .filter(|&ns| ns <= i64::MAX as u64)
                .and_then(|ns| entry.checked_sub(Duration::from_nanos(ns)))
                .unwrap_or(entry);
            let session = Session::open(&file, "cli", self.version, origin).ok()?;
            let platform = match message["tracePlatform"].as_str() {
                Some("android") => Some(Platform::Android),
                Some("ios") => Some(Platform::Ios),
                _ => None,
            };
            let span = session.invocation_at(
                crate::trace_operation(message["arguments"][0].as_str().unwrap_or("")),
                platform,
                entry,
            )?;
            if let Some(ns) = message["traceIpcHandshakeNs"].as_u64()
                && u128::from(ns) <= entry.duration_since(origin).as_nanos()
            {
                span.metric(Metric::IpcHandshakeNs, ns);
            }
            Some(span)
        });
        let trace_failed = path.is_some() && trace.is_none();
        let job = host_dispatch::prepare(
            &message,
            &|| file_cancelled(&self.closed, &stream),
            &mut || read_input(connection, id),
        );
        if flow {
            let mut state = self.state.lock().unwrap();
            state.preparing -= 1;
            state.last_activity = Instant::now();
        }
        if let Some(span) = &trace {
            span.prepared(job.as_ref().err().map_or(0, |error| error.code));
        }
        let job = match job {
            Ok(job) => job,
            Err(mut error) => {
                if let Some(span) = &trace {
                    span.finish(error.code);
                }
                if trace_failed || trace.is_some_and(|span| !span.close_session()) {
                    error.message.insert_str(0, &format!("{DIAGNOSTIC}\n"));
                }
                return respond(
                    connection,
                    id,
                    error.code,
                    "",
                    &error.message,
                    ActionReplies::None,
                );
            }
        };
        // A cancellation or disconnect may have arrived while parsing a large
        // flow or reading its file. No further input is legal after preflight.
        if control_pending(&stream)? {
            return Ok(());
        }
        let request = Arc::new(Request {
            id: id.to_owned(),
            socket: stream,
            accepted: Instant::now(),
            trace,
            trace_failed,
            cancelled: AtomicBool::new(false),
        });
        drop(message);
        let queue_deadline = job.queue_deadline(request.accepted + QUEUE_AGE);
        let admitted = {
            let mut state = self.state.lock().unwrap();
            if state.stop_at.is_some()
                || self.closed.load(Ordering::Relaxed)
                || state.queued.len() == MAX_QUEUE
            {
                false
            } else {
                let queued = Queued::new(job, request.trace.clone());
                state.queued.push_back((Arc::clone(&request), queued));
                state.last_activity = Instant::now();
                true
            }
        };
        if !admitted {
            let mut message = "Daemon busy; request was not executed".to_owned();
            request.finish_trace(1, None, &mut message);
            return respond(
                connection,
                request.id(),
                1,
                "",
                &message,
                ActionReplies::None,
            );
        }
        if let Ok(Some(job)) = self.wait_for_control(&request, queue_deadline) {
            let (code, stdout, mut stderr) = job.expired(&request.cancelled).streams;
            request.finish_trace(code, Some(OperationStop::Timeout), &mut stderr);
            return respond(
                connection,
                request.id(),
                code,
                &stdout,
                &stderr,
                ActionReplies::None,
            );
        }
        // Losing the control socket cancels any in-flight operation.
        request.cancel();
        self.dequeue(&request);
        Ok(())
    }

    // Leave control input readable until request.cancel() so the worker can
    // detect it too. Only the owner of the queued job may report expiry.
    fn wait_for_control(
        &self,
        request: &Arc<Request>,
        queue_deadline: Instant,
    ) -> io::Result<Option<Job>> {
        let deadline = request.accepted + REQUEST_AGE + QUEUE_AGE;
        let mut queued_until = Some(queue_deadline);
        while !self.closed.load(Ordering::Acquire) && Instant::now() < deadline {
            let mut wait_ms = 100;
            if let Some(end) = queued_until {
                let left = end.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    if let Some(job) = self.dequeue(request) {
                        return Ok(Some(job));
                    }
                    queued_until = None;
                } else {
                    wait_ms = left.as_millis().clamp(1, 100) as i32;
                }
            }
            if poll_control(&request.socket, wait_ms)? {
                break;
            }
        }
        Ok(None)
    }

    fn dequeue(&self, request: &Arc<Request>) -> Option<Job> {
        let mut state = self.state.lock().unwrap();
        let index = state
            .queued
            .iter()
            .position(|(item, _)| Arc::ptr_eq(item, request))?;
        let (_, job) = state.queued.remove(index)?;
        state.last_activity = Instant::now();
        Some(job.dequeue())
    }

    fn work(&self, execute: &Execute<'_>) {
        while !self.closed.load(Ordering::Relaxed) {
            let request = {
                let mut state = self.state.lock().unwrap();
                let request = state.queued.pop_front();
                if let Some((request, _)) = &request {
                    state.active = Some((Arc::clone(request), Instant::now()));
                }
                request
            };
            let Some((request, job)) = request else {
                thread::sleep(POLL);
                continue;
            };
            let _ = self.execute(&request, job.dequeue(), execute);
            let _ = request.socket.shutdown(Shutdown::Both);
            let mut state = self.state.lock().unwrap();
            state.active = None;
            state.last_activity = Instant::now();
        }
    }

    fn execute(&self, request: &Request, job: Job, execute: &Execute<'_>) -> Result<()> {
        // The control handler may still be waiting to process a queued cancel or EOF.
        if !request.can_send() {
            return Ok(());
        }
        let connection = Connection::new(request.socket.try_clone()?, &request.cancelled)?;
        if Instant::now() >= job.queue_deadline(request.accepted + QUEUE_AGE) {
            let (code, stdout, mut stderr) = job.expired(&request.cancelled).streams;
            request.finish_trace(code, Some(OperationStop::Timeout), &mut stderr);
            return respond(
                &connection,
                request.id(),
                code,
                &stdout,
                &stderr,
                ActionReplies::None,
            );
        }
        let executing = request.trace.as_ref().map(|span| (span, Instant::now()));
        let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            execute(job, request, &self.fences)
        }))
        .unwrap_or_else(|_| ExecutionOutput {
            stop: None,
            streams: (1, String::new(), "Daemon execution failed".into()),
            replies: ActionReplies::None,
        });
        if let Some((span, started)) = executing {
            span.metric(Metric::ExecutionNs, host_dispatch::elapsed_ns(started));
        }
        let (code, stdout, mut stderr) = output.streams;
        request.finish_trace(code, output.stop, &mut stderr);
        respond(
            &connection,
            request.id(),
            code,
            &stdout,
            &stderr,
            output.replies,
        )
    }
}

pub(crate) fn file_cancelled(closed: &AtomicBool, stream: &UnixStream) -> bool {
    closed.load(Ordering::Acquire) || control_pending(stream).unwrap_or(true)
}

fn control_pending(stream: &UnixStream) -> io::Result<bool> {
    poll_control(stream, 0)
}

fn poll_control(stream: &UnixStream, timeout_ms: i32) -> io::Result<bool> {
    let mut fd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: the borrowed stream keeps this descriptor valid during poll.
        match unsafe { libc::poll(&mut fd, 1, timeout_ms) } {
            -1 => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
            count => return Ok(count != 0),
        }
    }
}

fn read_input(connection: &Connection<'_>, id: &str) -> Result<Vec<u8>> {
    connection.send(&json!({"kind":"stdin-request","requestId":id}))?;
    let deadline = Instant::now() + Duration::from_secs(3600);
    let mut bytes = Vec::new();
    loop {
        let frame = connection.receive(deadline, || Ok(()))?;
        ensure!(frame["requestId"] == id, "Daemon control identity mismatch");
        ensure!(frame["kind"] == "input", "Daemon input cancelled");
        let data = frame["data"]
            .as_str()
            .context("Missing daemon input data")?;
        ensure!(
            data.len() <= CHUNK.div_ceil(3) * 4,
            "Daemon input chunk exceeds the limit"
        );
        let chunk = STANDARD
            .decode(data)
            .context("Invalid base64 daemon input")?;
        ensure!(
            chunk.len() <= CHUNK && bytes.len() + chunk.len() <= FRAME,
            "Daemon stdin exceeds 8 MiB"
        );
        bytes.extend(chunk);
        if frame["eof"]
            .as_bool()
            .context("Missing daemon input EOF flag")?
        {
            return Ok(bytes);
        }
    }
}

fn request_id(message: &Value) -> Result<&str> {
    message["requestId"]
        .as_str()
        .filter(|id| !id.trim().is_empty() && id.encode_utf16().count() <= 128)
        .context("Invalid request identity")
}

fn validate_request(message: &Value) -> Result<()> {
    request_id(message)?;
    let cwd = message["cwd"]
        .as_str()
        .context("Invalid caller directory")?;
    ensure!(
        !cwd.contains('\0') && Path::new(cwd).is_absolute(),
        "Caller directory must be absolute"
    );
    let arguments = message["arguments"]
        .as_array()
        .context("Invalid arguments")?;
    ensure!(arguments.iter().all(Value::is_string), "Invalid arguments");
    let environment = message["environment"]
        .as_object()
        .context("Invalid environment")?;
    for (name, value) in environment {
        ensure!(
            !name.is_empty()
                && !name.contains(['=', '\0'])
                && value.as_str().is_some_and(|value| !value.contains('\0')),
            "Invalid process environment"
        );
    }
    let logging = message["loggingProperties"]
        .as_object()
        .context("Invalid loggingProperties")?;
    ensure!(
        logging.values().all(Value::is_string),
        "Invalid loggingProperties"
    );
    if let Some(routing) = message.get("routingProperties") {
        let routing = routing.as_object().context("Invalid routingProperties")?;
        ensure!(
            routing
                .iter()
                .all(|(key, value)| key == "ANDROID_ADB_SERVER_PORT" && value.is_string()),
            "Invalid caller routing property"
        );
    }
    if let Some(terminal) = message.get("terminal") {
        ensure!(
            ["width", "height"].iter().all(|axis| terminal[axis]
                .as_u64()
                .is_some_and(|value| (1..=10000).contains(&value)))
                && terminal.get("interactive").is_none_or(Value::is_boolean),
            "Invalid caller terminal dimensions"
        );
    }
    Ok(())
}

fn newline_needed(output: &str) -> bool {
    !output.is_empty() && !output.ends_with('\n')
}

pub(crate) fn output_size(output: &str) -> usize {
    output
        .len()
        .saturating_add(usize::from(newline_needed(output)))
}

fn respond(
    connection: &Connection<'_>,
    id: &str,
    code: u8,
    stdout: &str,
    stderr: &str,
    replies: ActionReplies,
) -> Result<()> {
    let total = output_size(stdout).saturating_add(output_size(stderr));
    let (code, stdout, stderr) = if total > OUTPUT {
        (1, "", "Daemon output limit exceeded\n")
    } else {
        (code, stdout, stderr)
    };
    for (kind, output) in [("stdout", stdout), ("stderr", stderr)] {
        for bytes in output.as_bytes().chunks(CHUNK) {
            connection
                .send(&json!({"kind": kind, "requestId": id, "data": STANDARD.encode(bytes)}))?;
        }
        if newline_needed(output) {
            connection.send(&json!({"kind": kind, "requestId": id, "data": "Cg=="}))?;
        }
    }
    connection.send(&json!({"kind": "completion", "requestId": id, "exitCode": code, "receivedActionReply":replies.received()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn confirmed_tap_failure_reaches_completion_frame() -> Result<()> {
        let output = ExecutionOutput::from(
            visiontest::host_operations::OperationFailure::confirmed_action(
                "Element tap failed: blocked",
            ),
        );
        let (client, server) = UnixStream::pair()?;
        let interrupted = AtomicBool::new(false);
        let reader = Connection::new(client, &interrupted)?;
        let writer = Connection::new(server, &interrupted)?;
        let (code, stdout, stderr) = output.streams;
        respond(&writer, "tap", code, &stdout, &stderr, output.replies)?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let frame = reader.receive(deadline, || Ok(()))?;
            if frame["kind"] == "completion" {
                assert_eq!(frame["exitCode"], 1);
                assert_eq!(frame["receivedActionReply"], true);
                return Ok(());
            }
            assert_eq!(frame["kind"], "stderr");
        }
    }

    #[test]
    fn regression_idle_shutdown_preserves_fences_until_explicit_stop() {
        let host = test_host("test");
        host.state.lock().unwrap().last_activity = Instant::now() - IDLE;
        host.fences.ios.store(true, Ordering::Release);
        assert!(!host.should_close(false));
        host.state.lock().unwrap().stop_at = Some(Instant::now());
        assert!(host.should_close(false));
        let fresh = test_host("test");
        fresh.state.lock().unwrap().last_activity = Instant::now() - IDLE;
        assert!(fresh.should_close(false));
    }

    fn test_host(build: &str) -> Host<'_> {
        Host {
            version: "test",
            build,
            state: Mutex::new(State {
                preparing: 0,
                queued: VecDeque::new(),
                active: None,
                stop_at: None,
                last_activity: Instant::now(),
            }),
            fences: Fences::default(),
            closed: AtomicBool::new(false),
        }
    }

    fn request(environment: Value) -> Value {
        json!({
            "kind": "execute",
            "requestId": "my-request",
            "arguments": ["get_device_info", "-p", "android"],
            "cwd": "/tmp",
            "loggingProperties": {},
            "environment": environment,
        })
    }

    #[test]
    fn daemon_preparation_includes_the_forwarded_client_interval() -> Result<()> {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let mut message = request(json!({}));
        message["arguments"] = json!(["get_device_info"]);
        let mut trace = crate::CliTrace {
            path: Some(path.to_string_lossy().into_owned()),
            entry: Instant::now() - Duration::from_secs(2),
            version: "test",
            operation: "get_device_info",
            platform: None,
            span: None,
            stop: None,
            failed: false,
        };
        trace.forward(&mut message);
        let (_client, server) = UnixStream::pair()?;
        let interrupted = AtomicBool::new(false);
        let connection = Connection::new(server.try_clone()?, &interrupted)?;
        test_host("test").handle_execution(&connection, server, message.clone())?;
        let text = std::fs::read_to_string(&path)?;
        std::fs::remove_file(path)?;
        let records = text
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        let stage = |name: &str| records.iter().find(|r| r["stage"] == name).unwrap();
        let prepare = stage("cli.prepare");
        assert_eq!(prepare["startOffsetNs"], 0);
        assert!(prepare["durationNs"].as_u64().unwrap() >= 2_000_000_000);
        assert_eq!(
            stage("invocation")["startOffsetNs"],
            message["traceClientPrepareNs"]
        );
        assert_eq!(prepare["errorCategory"], "validation");
        Ok(())
    }

    #[test]
    fn preflight_detects_pending_cancellation_and_disconnect() -> Result<()> {
        let (client, server) = UnixStream::pair()?;
        assert!(!control_pending(&server)?);
        let flag = AtomicBool::new(false);
        Connection::new(client, &flag)?.send(&json!({"kind":"cancel"}))?;
        assert!(control_pending(&server)?);
        let (client, server) = UnixStream::pair()?;
        drop(client);
        assert!(control_pending(&server)?);
        Ok(())
    }

    #[test]
    fn rejects_invalid_request_environment() {
        assert!(validate_request(&request(json!({"A=B": "value"}))).is_err());
    }

    #[test]
    fn status_and_stop_work_across_builds() -> Result<()> {
        let build = "a".repeat(64);
        let host = test_host(&build);
        thread::scope(|scope| {
            let interrupted = AtomicBool::new(false);
            for kind in ["status", "stop"] {
                let (client, server) = UnixStream::pair()?;
                let handler = scope.spawn(|| host.handle(server));
                let connection = Connection::new(client, &interrupted)?;
                connection.handshake("test", &"b".repeat(64), false)?;
                let response = connection.control(kind)?;
                if kind == "status" {
                    assert_eq!(response["details"]["running"], true);
                    assert_eq!(response["details"]["compatible"], false);
                } else {
                    assert_eq!(response["accepted"], true);
                }
                handler.join().unwrap()?;
            }
            assert!(host.should_close(false));
            Ok(())
        })
    }

    #[test]
    fn control_handler_leaves_cancel_visible_until_flag_is_set() -> Result<()> {
        let host = test_host("test");
        let (client, socket) = UnixStream::pair()?;
        let interrupted = AtomicBool::new(false);
        let peer = Connection::new(client, &interrupted)?;
        let request = Arc::new(Request {
            id: "my-request".into(),
            socket,
            accepted: Instant::now(),
            trace: None,
            trace_failed: false,
            cancelled: AtomicBool::new(false),
        });
        peer.send(&json!({"kind":"cancel","requestId":request.id()}))?;
        assert!(
            host.wait_for_control(&request, request.accepted + QUEUE_AGE)?
                .is_none()
        );
        assert!(control_pending(&request.socket)?);
        Ok(())
    }

    #[test]
    fn dispatch_checks_for_late_control_input_without_waiting_for_handler() -> Result<()> {
        for disconnect in [true, false] {
            let (client, socket) = UnixStream::pair()?;
            let request = Request {
                id: "my-request".into(),
                socket,
                accepted: Instant::now(),
                trace: None,
                trace_failed: false,
                cancelled: AtomicBool::new(false),
            };
            assert!(request.can_send());
            let flag = AtomicBool::new(false);
            let peer = Connection::new(client, &flag)?;
            if disconnect {
                drop(peer);
            } else {
                peer.send(&json!({"kind":"cancel","requestId":request.id()}))?;
            }
            assert!(!request.cancelled.load(Ordering::Acquire));
            assert!(!request.can_send());
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dispatch_stops_when_client_only_shuts_down_its_read_half() -> Result<()> {
        let (client, socket) = UnixStream::pair()?;
        let request = Request {
            id: "my-request".into(),
            socket,
            accepted: Instant::now(),
            trace: None,
            trace_failed: false,
            cancelled: AtomicBool::new(false),
        };
        assert!(request.can_send());
        client.shutdown(Shutdown::Read)?;
        assert!(!request.cancelled.load(Ordering::Acquire));
        assert!(
            !request.can_send(),
            "client can no longer receive the result"
        );
        Ok(())
    }

    #[test]
    fn queued_flow_expires_before_target_discovery() -> Result<()> {
        let (_peer, socket) = UnixStream::pair()?;
        let mut message = request(json!({"PATH": "/no-inventory-tools"}));
        message["arguments"] = json!([
            "flow",
            "-p",
            "ios",
            "--step",
            "press_home",
            "--step",
            "press_home",
            "--timeout",
            "1",
            "--json"
        ]);
        let job = host_dispatch::prepare(&message, &|| false, &mut || unreachable!())
            .map_err(|error| anyhow::anyhow!(error.message))?;
        let pending = Request {
            id: "my-request".into(),
            socket,
            accepted: Instant::now(),
            trace: None,
            trace_failed: false,
            cancelled: AtomicBool::new(false),
        };
        thread::sleep(Duration::from_millis(2));
        let fences = Fences::default();
        let output = host_dispatch::execute(job, &pending, &fences);
        let (code, stdout, stderr) = output.streams;
        let report: Value = serde_json::from_str(&stdout)?;
        assert_eq!(report["error"]["type"], "TimeoutException", "{stderr}");
        assert!(stderr.contains("before target discovery"));
        assert_eq!(code, 1);
        assert!(report["failedStep"].is_null());
        assert_eq!(report["skippedSteps"], json!(["step-1", "step-2"]));
        assert!(!output.replies.received());
        assert!(!fences.any());
        Ok(())
    }

    #[test]
    fn queued_action_checks_socket_before_control_handler_runs() -> Result<()> {
        let host = test_host("test");
        for disconnect in [false, true] {
            let (client, socket) = UnixStream::pair()?;
            let mut message = request(json!({}));
            message["arguments"] = json!(["press_home", "-p", "ios"]);
            let job = host_dispatch::prepare(&message, &|| false, &mut || unreachable!())
                .map_err(|error| anyhow::anyhow!(error.message))?;
            let pending = Request {
                id: "my-request".into(),
                socket,
                accepted: Instant::now(),
                trace: None,
                trace_failed: false,
                cancelled: AtomicBool::new(false),
            };
            let interrupted = AtomicBool::new(false);
            let peer = Connection::new(client, &interrupted)?;
            if disconnect {
                drop(peer);
            } else {
                peer.send(&json!({"kind":"cancel","requestId":pending.id()}))?;
            }
            // The handler has not yet observed EOF or consumed the cancel frame.
            let dispatched = AtomicBool::new(false);
            let result = host.execute(&pending, job, &|_, _, _| {
                dispatched.store(true, Ordering::Relaxed);
                ExecutionOutput {
                    stop: None,
                    streams: (0, String::new(), String::new()),
                    replies: ActionReplies::None,
                }
            });
            assert!(!dispatched.load(Ordering::Relaxed));
            result?;
        }
        Ok(())
    }

    #[test]
    fn disconnect_cancels_active_request_without_restarting_it() -> Result<()> {
        let build = "a".repeat(64);
        let host = test_host(&build);
        let (entered, observed) = mpsc::channel();
        let (cancelled, confirmation) = mpsc::channel();
        let execute = |_: Job, request: &Request, _: &Fences| {
            let flag = &request.cancelled;
            entered.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while !flag.load(Ordering::Relaxed) && Instant::now() < deadline {
                thread::sleep(POLL);
            }
            cancelled.send(flag.load(Ordering::Relaxed)).unwrap();
            ExecutionOutput {
                stop: None,
                streams: (0, String::new(), String::new()),
                replies: ActionReplies::None,
            }
        };
        thread::scope(|scope| {
            let worker = scope.spawn(|| host.work(&execute));
            let exercise = || -> Result<()> {
                let (client, server) = UnixStream::pair()?;
                let handler = scope.spawn(|| host.handle(server));
                let interrupted = AtomicBool::new(false);
                let connection = Connection::new(client, &interrupted)?;
                connection.handshake("test", &build, true)?;
                connection.send(&request(json!({})))?;
                observed.recv_timeout(Duration::from_secs(2))?;
                drop(connection);
                handler.join().unwrap()?;
                assert!(confirmation.recv_timeout(Duration::from_secs(2))?);
                assert!(observed.try_recv().is_err());
                Ok(())
            };
            let result = exercise();
            host.close();
            worker.join().unwrap();
            result
        })
    }
}
