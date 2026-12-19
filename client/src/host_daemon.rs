use crate::protocol::{CHUNK, CONTROL, Connection, FRAME, OUTPUT, VERSION, valid_build};
use crate::runtime::Runtime;
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(25);
const IDLE: Duration = Duration::from_secs(15 * 60);
const DRAIN: Duration = Duration::from_secs(30);
const QUEUE_AGE: Duration = Duration::from_secs(30);
const REQUEST_AGE: Duration = Duration::from_secs(7200);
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

type ReadInput<'a> = dyn FnMut() -> Result<Vec<u8>> + 'a;
type Execute<'a> = dyn for<'input> Fn(
        &Value,
        &AtomicBool,
        &Fences,
        &'input mut ReadInput<'input>,
    ) -> (u8, String, String)
    + Sync
    + 'a;

struct Request {
    message: Value,
    socket: UnixStream,
    accepted: Instant,
    cancelled: AtomicBool,
    input: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
}

impl Request {
    fn id(&self) -> &str {
        self.message["requestId"].as_str().unwrap()
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

struct State {
    queued: VecDeque<Arc<Request>>,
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
    execute: impl for<'input> Fn(
        &Value,
        &AtomicBool,
        &Fences,
        &'input mut ReadInput<'input>,
    ) -> (u8, String, String)
    + Sync,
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
        if idle && !self.fences.any() && now.duration_since(state.last_activity) >= IDLE {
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
        for request in state.queued.drain(..) {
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
                        "active": state.active.is_some(), "queued": state.queued.len(), "fenced": self.fences.any(),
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
                    );
                }
                if let Err(error) = validate_request(&message) {
                    return respond(&connection, id, 1, "", &error.to_string());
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
        let request = Arc::new(Request {
            message,
            socket: stream,
            accepted: Instant::now(),
            cancelled: AtomicBool::new(false),
            input: Mutex::new(None),
        });
        let admitted = {
            let mut state = self.state.lock().unwrap();
            if state.stop_at.is_some()
                || self.closed.load(Ordering::Relaxed)
                || state.queued.len() == MAX_QUEUE
            {
                false
            } else {
                state.queued.push_back(Arc::clone(&request));
                state.last_activity = Instant::now();
                true
            }
        };
        if !admitted {
            return respond(
                connection,
                request.id(),
                1,
                "",
                "Daemon busy; request was not executed",
            );
        }
        let mut expired = false;
        let _ = self.receive_controls(connection, &request, &mut expired);
        if expired {
            respond(
                connection,
                request.id(),
                1,
                "",
                "Daemon queue wait expired before execution",
            )?;
        }
        // Losing the control socket cancels any in-flight operation.
        request.cancel();
        self.dequeue(&request);
        Ok(())
    }

    fn receive_controls(
        &self,
        connection: &Connection<'_>,
        request: &Arc<Request>,
        expired: &mut bool,
    ) -> Result<()> {
        let deadline = request.accepted + REQUEST_AGE + QUEUE_AGE;
        let mut bytes = Vec::new();
        loop {
            let frame = connection.receive(deadline, || {
                if request.accepted.elapsed() >= QUEUE_AGE && self.dequeue(request) {
                    *expired = true;
                    bail!("Daemon queue wait expired before execution");
                }
                Ok(())
            })?;
            ensure!(
                frame["requestId"] == request.id(),
                "Daemon control identity mismatch"
            );
            match frame["kind"].as_str() {
                Some("cancel") => return Ok(()),
                Some("input") => {
                    let mut input = request.input.lock().unwrap();
                    ensure!(input.is_some(), "Unsolicited daemon input");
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
                        input
                            .take()
                            .unwrap()
                            .send(std::mem::take(&mut bytes))
                            .context("Daemon input was cancelled")?;
                    }
                }
                _ => bail!("Unexpected daemon execution control"),
            }
        }
    }

    fn dequeue(&self, request: &Arc<Request>) -> bool {
        let mut state = self.state.lock().unwrap();
        let Some(index) = state
            .queued
            .iter()
            .position(|item| Arc::ptr_eq(item, request))
        else {
            return false;
        };
        state.queued.remove(index);
        state.last_activity = Instant::now();
        true
    }

    fn work(&self, execute: &Execute<'_>) {
        while !self.closed.load(Ordering::Relaxed) {
            let request = {
                let mut state = self.state.lock().unwrap();
                let request = state.queued.pop_front();
                if let Some(request) = &request {
                    state.active = Some((Arc::clone(request), Instant::now()));
                }
                request
            };
            let Some(request) = request else {
                thread::sleep(POLL);
                continue;
            };
            if !request.cancelled.load(Ordering::Relaxed) {
                let _ = self.execute(&request, execute);
            }
            let _ = request.socket.shutdown(Shutdown::Both);
            let mut state = self.state.lock().unwrap();
            state.active = None;
            state.last_activity = Instant::now();
        }
    }

    fn execute(&self, request: &Request, execute: &Execute<'_>) -> Result<()> {
        let connection = Connection::new(request.socket.try_clone()?, &request.cancelled)?;
        if request.accepted.elapsed() >= QUEUE_AGE {
            return respond(
                &connection,
                request.id(),
                1,
                "",
                "Daemon queue wait expired before execution",
            );
        }
        let (code, stdout, stderr) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            execute(
                &request.message,
                &request.cancelled,
                &self.fences,
                &mut || {
                    let (sender, receiver) = mpsc::channel();
                    *request.input.lock().unwrap() = Some(sender);
                    connection
                        .send(&json!({"kind": "stdin-request", "requestId": request.id()}))?;
                    let deadline = Instant::now() + Duration::from_secs(3600);
                    loop {
                        ensure!(
                            !request.cancelled.load(Ordering::Relaxed),
                            "Daemon input cancelled"
                        );
                        ensure!(Instant::now() < deadline, "Timed out reading daemon stdin");
                        match receiver.recv_timeout(POLL) {
                            Ok(input) => return Ok(input),
                            Err(mpsc::RecvTimeoutError::Timeout) => (),
                            Err(mpsc::RecvTimeoutError::Disconnected) => {
                                bail!("Cannot read daemon stdin")
                            }
                        }
                    }
                },
            )
        }))
        .unwrap_or_else(|_| (1, String::new(), "Daemon execution failed".into()));
        respond(&connection, request.id(), code, &stdout, &stderr)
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
    connection.send(&json!({"kind": "completion", "requestId": id, "exitCode": code}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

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
    fn disconnect_cancels_active_request_without_restarting_it() -> Result<()> {
        let build = "a".repeat(64);
        let host = test_host(&build);
        let (entered, observed) = mpsc::channel();
        let (cancelled, confirmation) = mpsc::channel();
        let execute = |_: &Value, flag: &AtomicBool, _: &Fences, _: &mut ReadInput<'_>| {
            entered.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while !flag.load(Ordering::Relaxed) && Instant::now() < deadline {
                thread::sleep(POLL);
            }
            cancelled.send(flag.load(Ordering::Relaxed)).unwrap();
            (0, String::new(), String::new())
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
