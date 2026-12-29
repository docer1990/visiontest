use crate::host_daemon::Fences;
use anyhow::Result;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::FileTypeExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use visiontest::actions::{
    Action, DIRECTIONS, DISTANCES, ElementAction, KEY_ACTIONS, SPEEDS, alert_action,
    has_reserved_number_key, key_params,
};
use visiontest::host_cli::HostCommand;
use visiontest::host_operations::{OperationFailure, OperationStop, execute_operation_if};
use visiontest::inspection::{InspectionKind, InspectionOutput};
use visiontest::management::Kind;
use visiontest::read_operations::Platform;
use visiontest::trace::{DIAGNOSTIC, Session, Span, Stage};

const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_QUEUED_CALLS: usize = 8;
// A slot holds one tool response or a bounded batch of immediate replies.
const MAX_READER_BATCH: usize = 128;
const MAX_QUEUED_REPLIES: usize = MAX_QUEUED_CALLS + 2;

pub fn serve(version: &str, interrupted: &AtomicBool, entry: Instant) -> Result<()> {
    // SAFETY: the process owns stdin and duplicates it before borrowing its stream.
    let stdin = unsafe { BorrowedFd::borrow_raw(libc::STDIN_FILENO) }.try_clone_to_owned()?;
    let input = InterruptibleInput {
        input: File::from(stdin),
        interrupted,
    };
    let cwd = std::env::current_dir()?;
    let stdout = io::stdout();
    let environment = crate::caller_environment();
    let path = std::env::var("VISIONTEST_TRACE_PERFORMANCE")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let session = path
        .as_ref()
        .and_then(|path| Session::open(&cwd.join(path), "mcp", version, entry).ok());
    if path.is_some() && session.is_none() {
        let _ = writeln!(io::stderr().lock(), "{DIAGNOSTIC}");
    }
    let result = serve_stream(
        input,
        InterruptibleOutput::new(stdout.as_fd(), interrupted)?,
        Some(stdout.as_fd()),
        version,
        interrupted,
        session.clone(),
        |command, deadline, cancelled, fenced, trace| {
            let ctx = visiontest::management::Context {
                trace,
                platform: command.platform(),
                cwd: &cwd,
                environment: &environment,
                target: None,
                deadline,
                cancelled,
                mode: visiontest::management::Mode::Mcp,
                fenced,
                warn: &|message| {
                    let _ = writeln!(io::stderr().lock(), "{message}");
                },
                can_send: &|| {
                    !interrupted.load(Ordering::Acquire) && check_reply_pipe(stdout.as_fd()).is_ok()
                },
            };
            execute_operation_if(command, &ctx)
        },
    );
    visiontest::management::cleanup();
    if session.is_some_and(|s| !s.close()) {
        let _ = writeln!(io::stderr().lock(), "{DIAGNOSTIC}");
    }
    result
}

struct InterruptibleInput<'a> {
    input: File,
    interrupted: &'a AtomicBool,
}

impl Read for InterruptibleInput<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while !self.interrupted.load(Ordering::Acquire) {
            let mut fd = libc::pollfd {
                fd: self.input.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: fd is initialized and valid throughout this poll call.
            match unsafe { libc::poll(&mut fd, 1, 50) } {
                count if count > 0 => return self.input.read(buffer),
                0 => (),
                _ => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
        }
        Ok(0)
    }
}

// A blocked stdout must be interruptible even if the client keeps its pipe open.
struct InterruptibleOutput<'a> {
    file: File,
    original_flags: Option<i32>,
    interrupted: &'a AtomicBool,
}

impl<'a> InterruptibleOutput<'a> {
    fn new(fd: BorrowedFd<'_>, interrupted: &'a AtomicBool) -> io::Result<Self> {
        let file = File::from(fd.try_clone_to_owned()?);
        let kind = file.metadata()?.file_type();
        // Duplicated descriptors share flags. Leave terminals and regular files alone.
        let original_flags = if kind.is_fifo() || kind.is_socket() {
            let fd = file.as_raw_fd();
            // SAFETY: file owns fd for both fcntl calls.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
            {
                return Err(io::Error::last_os_error());
            }
            Some(flags)
        } else {
            None
        };
        Ok(Self {
            file,
            original_flags,
            interrupted,
        })
    }
}

impl Drop for InterruptibleOutput<'_> {
    fn drop(&mut self) {
        if let Some(flags) = self.original_flags {
            // SAFETY: the clone shares stdout's file status flags and is still open.
            unsafe { libc::fcntl(self.file.as_raw_fd(), libc::F_SETFL, flags) };
        }
    }
}

impl Write for InterruptibleOutput<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        while !self.interrupted.load(Ordering::Acquire) {
            match self.file.write(data) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                result => return result,
            }
            let mut fd = libc::pollfd {
                fd: self.file.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: file owns the single polled descriptor.
            if unsafe { libc::poll(&mut fd, 1, 50) } < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
        Err(io::Error::other("MCP output interrupted"))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[derive(Default)]
struct QueueState {
    jobs: VecDeque<Job>,
    pending: HashMap<String, Arc<AtomicBool>>,
    closed: bool,
}

#[derive(Default)]
struct CallQueue {
    trace: Option<Arc<Session>>,
    state: Mutex<QueueState>,
    changed: Condvar,
}

impl CallQueue {
    // A batching hint only. Admission rechecks capacity under the queue lock.
    fn is_full(&self) -> bool {
        self.state.lock().unwrap().jobs.len() >= MAX_QUEUED_CALLS
    }

    fn enqueue(&self, id: Value, call: PreparedCall) -> Result<(), &'static str> {
        let key = id.to_string();
        let mut state = self.state.lock().unwrap();
        let rejection = if state.closed {
            Some("MCP tool worker stopped")
        } else if state.pending.contains_key(&key) {
            Some("An MCP request with this id is already pending")
        } else if state.jobs.len() >= MAX_QUEUED_CALLS {
            Some("MCP tool queue is full")
        } else {
            None
        };
        if let Some(message) = rejection {
            drop(state);
            if let Some(span) = call.trace {
                span.finish(1);
            }
            return Err(message);
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        state.pending.insert(key, Arc::clone(&cancelled));
        state.jobs.push_back(Job {
            id,
            call,
            cancelled,
        });
        self.changed.notify_all();
        Ok(())
    }

    fn cancel(&self, id: &Value) {
        let mut state = self.state.lock().unwrap();
        let key = id.to_string();
        if let Some(flag) = state.pending.get(&key) {
            flag.store(true, Ordering::Release);
            if let Some(index) = state.jobs.iter().position(|job| job.id == *id) {
                state.jobs.remove(index);
                state.pending.remove(&key);
                self.changed.notify_all();
            }
        }
    }

    fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.changed.notify_all();
    }

    fn abort(&self, interrupted: &AtomicBool) {
        let mut state = self.state.lock().unwrap();
        interrupted.store(true, Ordering::Release);
        state.closed = true;
        for flag in state.pending.values() {
            flag.store(true, Ordering::Release);
        }
        state.jobs.clear();
        self.changed.notify_all();
    }

    fn next(&self) -> Option<Job> {
        let state = self.state.lock().unwrap();
        let mut state = self
            .changed
            .wait_while(state, |s| s.jobs.is_empty() && !s.closed)
            .unwrap();
        let job = state.jobs.pop_front();
        self.changed.notify_all();
        job
    }

    // Only one of the worker and the expiry thread can claim a queued call.
    // A short action deadline can precede an earlier read's deadline.
    fn next_expired(&self, interrupted: &AtomicBool) -> Option<Job> {
        let mut state = self.state.lock().unwrap();
        while !interrupted.load(Ordering::Acquire) {
            if let Some((index, job)) = state
                .jobs
                .iter()
                .enumerate()
                .min_by_key(|(_, job)| job.call.queue_deadline)
            {
                let left = job
                    .call
                    .queue_deadline
                    .saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return state.jobs.remove(index);
                }
                state = self.changed.wait_timeout(state, left).unwrap().0;
            } else if state.closed {
                break;
            } else {
                state = self.changed.wait(state).unwrap();
            }
        }
        None
    }

    fn finish(&self, id: &Value) -> bool {
        self.state
            .lock()
            .unwrap()
            .pending
            .remove(&id.to_string())
            .is_some_and(|flag| !flag.load(Ordering::Acquire))
    }
}

struct Job {
    id: Value,
    call: PreparedCall,
    cancelled: Arc<AtomicBool>,
}

enum Dispatch {
    Reply(Value),
    ToolCall(Value, PreparedCall),
    Cancel(Value),
}

fn check_reply_pipe(output: BorrowedFd<'_>) -> io::Result<()> {
    let mut fd = libc::pollfd {
        fd: output.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    loop {
        // SAFETY: output is borrowed through the entire single-descriptor poll.
        if unsafe { libc::poll(&mut fd, 1, 0) } >= 0 {
            // A full pipe still has a reader. Only terminal events stop dispatch.
            if fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            #[cfg(target_os = "linux")]
            check_unix_reply_socket(output)?;
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(target_os = "linux")]
fn check_unix_reply_socket(output: BorrowedFd<'_>) -> io::Result<()> {
    let mut kind: libc::c_int = 0;
    let mut len = size_of_val(&kind) as libc::socklen_t;
    // SAFETY: output stays open and len describes the writable SO_TYPE buffer.
    let result = unsafe {
        libc::getsockopt(
            output.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&raw mut kind).cast(),
            &mut len,
        )
    };
    if result < 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENOTSOCK) => Ok(()),
            _ => Err(error),
        };
    }
    // Even an empty send would deliver a message on a datagram socket.
    let socket = socket2::SockRef::from(&output);
    if kind == libc::SOCK_STREAM && socket.local_addr()?.is_unix() {
        crate::protocol::check_reply_stream(&socket)?;
    }
    Ok(())
}

fn serve_stream(
    input: impl Read,
    output: impl Write + Send,
    reply_fd: Option<BorrowedFd<'_>>,
    version: &str,
    interrupted: &AtomicBool,
    trace: Option<Arc<Session>>,
    mut execute: impl FnMut(
        HostCommand,
        Instant,
        &AtomicBool,
        bool,
        Option<&Span>,
    ) -> Result<String, OperationFailure>
    + Send,
) -> Result<()> {
    let queue = &CallQueue {
        trace,
        ..CallQueue::default()
    };
    let (replies, receiver) = mpsc::sync_channel(MAX_QUEUED_REPLIES);
    thread::scope(|scope| {
        let writer = scope.spawn(move || {
            let result = write_replies(output, receiver, interrupted);
            if result.is_err() {
                queue.abort(interrupted);
            }
            result
        });
        let expiry_output = replies.clone();
        let expiry = scope.spawn(move || -> Result<()> {
            while let Some(job) = queue.next_expired(interrupted) {
                if let Some(span) = &job.call.trace {
                    span.timeout();
                }
                if queue.finish(&job.id) && !interrupted.load(Ordering::Acquire) {
                    let reply = success(
                        &job.id,
                        text_result(&PreparedCall::timeout_message(
                            job.call.name,
                            PreparedCall::queue_budget_ms(&job.call.command, job.call.timeout_ms),
                        )),
                    );
                    if let Err(error) = enqueue_reply(&expiry_output, reply, None) {
                        queue.abort(interrupted);
                        return Err(error);
                    }
                }
            }
            Ok(())
        });
        let worker_output = replies.clone();
        let worker = scope.spawn(move || {
            let fences = Fences::default();
            while let Some(job) = queue.next() {
                let Job {
                    id,
                    call,
                    cancelled,
                } = job;
                let reply =
                    if cancelled.load(Ordering::Acquire) || interrupted.load(Ordering::Acquire) {
                        None
                    } else {
                        if let Some(fd) = reply_fd
                            && let Err(error) = check_reply_pipe(fd)
                        {
                            queue.abort(interrupted);
                            return Err(error.into());
                        }
                        Some(call.run(&mut execute, &cancelled, &fences))
                    };
                if queue.finish(&id)
                    && !interrupted.load(Ordering::Acquire)
                    && let Some(reply) = reply
                    && let Err(error) = send_worker_reply(&worker_output, success(&id, reply))
                {
                    queue.abort(interrupted);
                    return Err(error);
                }
            }
            Ok(())
        });
        let reading = read_messages(input, &replies, version, interrupted, queue);
        drop(replies);
        if reading.is_err() || interrupted.load(Ordering::Acquire) {
            queue.abort(interrupted);
        } else {
            queue.close();
        }
        while !worker.is_finished() {
            if interrupted.load(Ordering::Acquire) {
                queue.abort(interrupted);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let writing = worker
            .join()
            .map_err(|_| anyhow::anyhow!("MCP worker panicked"))?;
        let timeouts = expiry
            .join()
            .map_err(|_| anyhow::anyhow!("MCP expiry thread panicked"))?;
        let flushed = writer
            .join()
            .map_err(|_| anyhow::anyhow!("MCP writer panicked"))?;
        reading.and(timeouts).and(flushed).and(writing)
    })
}

fn read_messages(
    input: impl Read,
    output: &mpsc::SyncSender<Reply>,
    version: &str,
    interrupted: &AtomicBool,
    queue: &CallQueue,
) -> Result<()> {
    let mut input = BufReader::new(input);
    let mut line = Vec::new();
    let mut batch = Vec::new();
    while !interrupted.load(Ordering::Acquire) {
        line.clear();
        let size = (&mut input)
            .take((MAX_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if size == 0 || interrupted.load(Ordering::Acquire) {
            break;
        }
        let oversized = size > MAX_LINE_BYTES;
        let dispatch = if oversized {
            Some(Dispatch::Reply(failure(
                Value::Null,
                -32700,
                "MCP message exceeds line limit",
            )))
        } else if has_reserved_number_key(&line) {
            Some(Dispatch::Reply(failure(
                Value::Null,
                -32600,
                "Invalid Request",
            )))
        } else {
            match serde_json::from_slice::<Value>(&line) {
                Ok(request) => {
                    let trace = queue
                        .trace
                        .as_ref()
                        .filter(|_| {
                            request["method"] == "tools/call"
                                && request.get("id").is_some_and(valid_id)
                        })
                        .and_then(|session| {
                            let tool = TOOLS.iter().find(|t| request["params"]["name"] == t.name);
                            session.invocation(
                                tool.map_or("other", |t| t.name),
                                tool.map(|t| t.platform),
                            )
                        });
                    let mut dispatch = handle_message(request, version);
                    if let Some(Dispatch::ToolCall(_, call)) = &mut dispatch {
                        call.trace = trace;
                    } else if let Some(span) = trace {
                        span.finish(2);
                    }
                    dispatch
                }
                Err(_) => Some(Dispatch::Reply(failure(Value::Null, -32700, "Parse error"))),
            }
        };
        // Publish earlier replies before waking the worker, but keep consecutive
        // queue rejections together. Never wait for stdout on the input thread.
        if !batch.is_empty()
            && (matches!(dispatch, Some(Dispatch::Cancel(_)))
                || (matches!(dispatch, Some(Dispatch::ToolCall(..))) && !queue.is_full()))
        {
            enqueue_batch(output, std::mem::take(&mut batch), None)?;
        }
        match dispatch {
            Some(Dispatch::Reply(reply)) => batch.push(reply),
            Some(Dispatch::Cancel(id)) => queue.cancel(&id),
            Some(Dispatch::ToolCall(id, call)) => {
                if let Err(message) = queue.enqueue(id.clone(), call) {
                    batch.push(failure(id, -32603, message));
                }
            }
            None => (),
        }
        // Only combine complete lines already in the input buffer. Send before any
        // blocking read, including a read that discards an oversized line's tail.
        if !batch.is_empty()
            && (oversized || batch.len() == MAX_READER_BATCH || !input.buffer().contains(&b'\n'))
        {
            enqueue_batch(output, std::mem::take(&mut batch), None)?;
        }
        if oversized && !line.ends_with(b"\n") {
            input.skip_until(b'\n')?;
        }
    }
    Ok(())
}

struct Reply {
    values: Vec<Value>,
    flushed: Option<mpsc::Sender<()>>,
}

// Only the worker waits for a flush before dispatching the next action.
fn send_worker_reply(output: &mpsc::SyncSender<Reply>, value: Value) -> Result<()> {
    let (flushed, receipt) = mpsc::channel();
    enqueue_reply(output, value, Some(flushed))?;
    receipt
        .recv()
        .map_err(|_| anyhow::anyhow!("MCP reply was not written"))
}

fn enqueue_reply(
    output: &mpsc::SyncSender<Reply>,
    value: Value,
    flushed: Option<mpsc::Sender<()>>,
) -> Result<()> {
    enqueue_batch(output, vec![value], flushed)
}

fn enqueue_batch(
    output: &mpsc::SyncSender<Reply>,
    values: Vec<Value>,
    flushed: Option<mpsc::Sender<()>>,
) -> Result<()> {
    output
        .try_send(Reply { values, flushed })
        .map_err(|error| match error {
            mpsc::TrySendError::Full(_) => anyhow::anyhow!("MCP reply queue is full"),
            mpsc::TrySendError::Disconnected(_) => anyhow::anyhow!("MCP reply writer stopped"),
        })
}

fn write_replies(
    output: impl Write,
    replies: mpsc::Receiver<Reply>,
    interrupted: &AtomicBool,
) -> Result<()> {
    let mut output = BufWriter::new(output);
    for reply in replies {
        if interrupted.load(Ordering::Acquire) {
            break;
        }
        for value in reply.values {
            serde_json::to_writer(&mut output, &value)?;
            output.write_all(b"\n")?;
        }
        output.flush()?;
        if let Some(flushed) = reply.flushed {
            let _ = flushed.send(());
        }
    }
    Ok(())
}

fn handle_message(request: Value, version: &str) -> Option<Dispatch> {
    let method = request["method"].as_str();
    let id = request.get("id").filter(|id| valid_id(id));
    let invalid = || {
        Dispatch::Reply(failure(
            id.cloned().unwrap_or(Value::Null),
            -32600,
            "Invalid Request",
        ))
    };
    if request["jsonrpc"] != "2.0" || request.get("id").is_some() && id.is_none() {
        return Some(invalid());
    }
    let Some(method) = method else {
        return Some(invalid());
    };
    let params = &request["params"];
    if method == "notifications/cancelled" && id.is_none() {
        return params
            .get("requestId")
            .filter(|id| valid_id(id))
            .cloned()
            .map(Dispatch::Cancel);
    }
    let id = id?;
    let error = |code, message| Some(Dispatch::Reply(failure(id.clone(), code, message)));
    let result = match method {
        "initialize" => {
            if params["protocolVersion"].as_str().is_none()
                || !params["capabilities"].is_object()
                || params["clientInfo"]["name"].as_str().is_none()
                || params["clientInfo"]["version"].as_str().is_none()
            {
                return error(-32602, "Invalid initialize parameters");
            }
            json!({
                "protocolVersion": "2024-11-05",
                "serverInfo": {"name": "vision-test", "version": version},
                "capabilities": {
                    "experimental": {}, "sampling": {}, "logging": {}, "tools": {"listChanged": true}
                },
                "_meta": {}
            })
        }
        "ping" => json!({"_meta": {}}),
        "tools/list" => {
            let tools: Vec<_> = TOOLS.iter().map(Tool::schema).collect();
            json!({"tools": tools, "_meta": {}})
        }
        "tools/call" => return Some(prepare_call(id.clone(), params)),
        method => return error(-32601, &format!("Server does not support {method}")),
    };
    Some(Dispatch::Reply(success(id, result)))
}

fn valid_id(id: &Value) -> bool {
    id.is_string() || id.is_number()
}

fn success(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0", "id": id, "result": result})
}

fn failure(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "error":{"code":code, "message":message, "data":{}}})
}

struct PreparedCall {
    trace: Option<Span>,
    command: HostCommand,
    name: &'static str,
    timeout_ms: u64,
    queue_deadline: Instant,
}

impl PreparedCall {
    fn queue_budget_ms(command: &HostCommand, timeout_ms: u64) -> u64 {
        if command.is_action() {
            10_000
        } else {
            timeout_ms
        }
    }

    fn timeout_message(name: &str, timeout_ms: u64) -> String {
        format!(
            "Operation timed out: Tool '{name}' timed out after {timeout_ms}ms [Code: ERR_TIMEOUT]"
        )
    }

    fn run(
        self,
        execute: &mut impl FnMut(
            HostCommand,
            Instant,
            &AtomicBool,
            bool,
            Option<&Span>,
        ) -> Result<String, OperationFailure>,
        cancelled: &AtomicBool,
        fences: &Fences,
    ) -> Value {
        let platform = self.command.platform();
        let fence = fences.platform(platform);
        let action = self.command.is_action();
        let started = Instant::now();
        let fenced = fence.load(Ordering::Acquire);
        let text = if action && fenced {
            if let Some(span) = &self.trace {
                span.finish(1);
            }
            visiontest::management::MCP_FENCED.into()
        } else if started >= self.queue_deadline {
            if let Some(span) = &self.trace {
                span.timeout();
            }
            Self::timeout_message(
                self.name,
                Self::queue_budget_ms(&self.command, self.timeout_ms),
            )
        } else {
            // Record dispatch uncertainty even when the worker suppresses a cancelled reply.
            let deadline = if action {
                started + Duration::from_millis(self.timeout_ms)
            } else {
                self.queue_deadline
            };
            let operation = self.trace.as_ref().map(|t| t.child(Stage::Operation));
            let result = execute(
                self.command,
                deadline,
                cancelled,
                fenced,
                operation.as_ref(),
            );
            let error = result.as_ref().err();
            let code = error.map_or(0, |e| e.code);
            let stop = if cancelled.load(Ordering::Acquire) {
                Some(OperationStop::Cancelled)
            } else {
                // A failed readiness probe is translated into an unreachable server.
                error
                    .filter(|e| e.code != 3)
                    .and_then(|e| e.stop)
                    .or_else(|| {
                        (error.is_some() && Instant::now() >= deadline)
                            .then_some(OperationStop::Timeout)
                    })
            };
            for span in operation.iter().chain(self.trace.iter()) {
                crate::host_dispatch::finish_span(span, code, stop);
            }
            if result.as_ref().is_err_and(|error| error.uncertain) {
                fence.store(true, Ordering::Release);
            }
            match result {
                Ok(text) => text,
                Err(OperationFailure {
                    mcp_failure: Some(kind),
                    message,
                    ..
                }) => kind.render(&message),
                Err(error) if fenced && error.message == visiontest::management::MCP_FENCED => {
                    error.message
                }
                Err(error) if !error.uncertain && Instant::now() >= deadline => {
                    Self::timeout_message(self.name, self.timeout_ms)
                }
                Err(error) if error.code == 4 => match platform {
                    Platform::Android => "No Android device available [Code: ERR_NO_DEVICE]".into(),
                    Platform::Ios => format!(
                        "No iOS simulator available: {} [Code: ERR_NO_SIMULATOR]",
                        error.message
                    ),
                },
                Err(error) if error.code == 2 => format!(
                    "Invalid argument: {} [Code: ERR_INVALID_ARG]",
                    error.message
                ),
                Err(error) => match error.http_status {
                    Some(status) => format!(
                        "Command execution failed (code: {status}): {} [Code: ERR_CMD_FAILED]",
                        error.message
                    ),
                    None => format!("Error: {} [Code: ERR_UNKNOWN]", error.message),
                },
            }
        };
        text_result(&text)
    }
}

fn prepare_call(id: Value, params: &Value) -> Dispatch {
    let invalid = |message| Dispatch::Reply(failure(id.clone(), -32603, message));
    let Some(name) = params["name"].as_str() else {
        return invalid(
            "Field 'name' is required for type with serial name 'io.modelcontextprotocol.kotlin.sdk.CallToolRequest', but it was missing",
        );
    };
    let arguments = params.get("arguments");
    if let Some(value) = arguments.filter(|value| !value.is_object()) {
        let kind = match value {
            Value::Null => "JsonNull",
            Value::Array(_) => "JsonArray",
            _ => "JsonLiteral",
        };
        return invalid(&format!(
            "Expected JsonObject, but had {kind} as the serialized body of kotlin.collections.LinkedHashMap at element: $.arguments\nJSON input: {value}"
        ));
    }
    let Some(tool) = TOOLS.iter().find(|tool| tool.name == name) else {
        return invalid(&format!("Tool not found: {name}"));
    };
    let optional_string = |key| match arguments.and_then(|arguments| arguments.get(key)) {
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("Parameter '{key}' must be a string")),
        None => Ok(None),
    };
    let invalid_argument_reply =
        |message: &str| Dispatch::Reply(success(&id, invalid_argument(message)));
    let (command, timeout_ms) = match tool.operation {
        ToolOperation::Management(kind) => {
            let platform = tool.platform;
            let id = if let Some(key) = kind.id_key(platform) {
                match optional_string(key) {
                    Ok(Some(value)) => Some(value),
                    Ok(None) => {
                        return invalid_argument_reply(&format!(
                            "Missing required parameter '{key}'"
                        ));
                    }
                    Err(message) => return invalid_argument_reply(&message),
                }
            } else {
                None
            };
            let op = match kind.prepare(platform, id.as_deref()) {
                Ok(op) => op,
                Err(message) => return invalid_argument_reply(&message),
            };
            let timeout = match (platform, kind) {
                (Platform::Ios, Kind::Start) => 200_000,
                (Platform::Android, Kind::Start | Kind::Stop) => 30_000,
                _ => 10_000,
            };
            (
                HostCommand::Management {
                    platform,
                    op,
                    json: false,
                },
                timeout,
            )
        }
        ToolOperation::Inspection(kind) => {
            let command = match HostCommand::inspection(
                tool.platform,
                kind,
                arguments,
                InspectionOutput::Mcp,
            ) {
                Ok(command) => command,
                Err(message) => return invalid_argument_reply(&message),
            };
            let timeout_ms = match kind {
                InspectionKind::Wait { .. } => 35_000,
                InspectionKind::Find | InspectionKind::Interactive => 30_000,
            };
            (command, timeout_ms)
        }
        ToolOperation::Screenshot => {
            let output = match optional_string("outputPath") {
                Ok(Some(path)) if path.contains('\0') => {
                    return invalid_argument_reply("Invalid screenshot output path");
                }
                Ok(output) => output,
                Err(message) => return invalid_argument_reply(&message),
            };
            (
                HostCommand::Screenshot {
                    platform: tool.platform,
                    output,
                },
                30_000,
            )
        }
        ToolOperation::Hierarchy => {
            let bundle_id = match tool.platform {
                Platform::Android
                    if arguments.is_some_and(|args| args.get("bundleId").is_some()) =>
                {
                    return invalid_argument_reply("bundleId is only supported on iOS");
                }
                Platform::Android => None,
                Platform::Ios => match optional_string("bundleId") {
                    Ok(Some(id)) if id.trim().is_empty() => {
                        return invalid_argument_reply("bundleId must not be blank");
                    }
                    Ok(bundle_id) => bundle_id,
                    Err(message) => return invalid_argument_reply(&message),
                },
            };
            (
                HostCommand::Hierarchy {
                    platform: tool.platform,
                    bundle_id,
                },
                30_000,
            )
        }
        ToolOperation::Action(Action::Element(kind)) => {
            let command = match HostCommand::element_action(
                tool.platform,
                kind,
                arguments,
                visiontest::actions::ActionOutput::Mcp,
            ) {
                Ok(command) => command,
                Err(message) => return invalid_argument_reply(&message),
            };
            (
                command,
                if kind == ElementAction::Swipe {
                    10_000
                } else {
                    45_000
                },
            )
        }
        ToolOperation::Action(action) => {
            let params = match action_arguments(action, arguments) {
                Ok(params) => params,
                Err(message) => return invalid_argument_reply(&message),
            };
            (
                HostCommand::Action {
                    platform: tool.platform,
                    action,
                    params,
                    output: visiontest::actions::ActionOutput::Mcp,
                },
                10_000,
            )
        }
        ToolOperation::DeviceInfo => (
            HostCommand::DeviceInfo {
                platform: tool.platform,
                json: false,
            },
            10_000,
        ),
    };
    let queue_ms = PreparedCall::queue_budget_ms(&command, timeout_ms);
    Dispatch::ToolCall(
        id,
        PreparedCall {
            trace: None,
            command,
            name: tool.name,
            timeout_ms,
            queue_deadline: Instant::now() + Duration::from_millis(queue_ms),
        },
    )
}

fn action_arguments(action: Action, arguments: Option<&Value>) -> Result<Value, String> {
    let get = |key| arguments.and_then(|arguments| arguments.get(key));
    let string = |key| match get(key) {
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("Parameter '{key}' must be a string")),
        None => Ok(None),
    };
    let integer = |key| {
        get(key)
            .map(|value| {
                value
                    .as_i64()
                    .and_then(|value| i32::try_from(value).ok())
                    .ok_or_else(|| {
                        let shown = value
                            .as_str()
                            .map_or_else(|| value.to_string(), str::to_owned);
                        format!("Parameter '{key}' must be an integer, got '{shown}'")
                    })
            })
            .transpose()
    };

    let mut params = Map::new();
    for &key in action.coordinates() {
        let value = integer(key)?.ok_or_else(|| format!("Missing required parameter '{key}'"))?;
        params.insert(key.into(), json!(value));
    }
    match action {
        Action::Swipe => {
            let steps = integer("steps")?.unwrap_or(20);
            if steps <= 0 {
                return Err("steps must be positive".into());
            }
            params.insert("steps".into(), json!(steps));
        }
        Action::SwipeDirection => {
            let direction = string("direction")?.ok_or("Missing required parameter 'direction'")?;
            if !DIRECTIONS.contains(&direction.to_lowercase().as_str()) {
                return Err(format!(
                    "Invalid direction '{direction}'. Must be one of: {}",
                    DIRECTIONS.join(", ")
                ));
            }
            params.insert("direction".into(), json!(direction));
            for (key, choices, default) in [
                ("distance", DISTANCES, "medium"),
                ("speed", SPEEDS, "normal"),
            ] {
                let value = string(key)?.unwrap_or_else(|| default.into());
                if !choices
                    .iter()
                    .any(|choice| choice.eq_ignore_ascii_case(&value))
                {
                    return Err(format!(
                        "Invalid {key} '{value}'. Must be one of: {}",
                        choices.join(", ")
                    ));
                }
                params.insert(key.into(), json!(value));
            }
        }
        Action::ClearText
            if arguments
                .and_then(Value::as_object)
                .is_some_and(|obj| !obj.is_empty()) =>
        {
            return Err("android_clear_text does not accept arguments".into());
        }
        Action::PressKey => {
            if get("bundleId").is_some() {
                return Err("Android interactions do not support bundleId".into());
            }
            return key_params(integer("keyCode")?, string("action")?);
        }
        Action::HandleAlert => {
            let action = string("action")?.ok_or("Missing required parameter 'action'")?;
            params.insert("action".into(), json!(alert_action(&action)?));
            if let Some(label) = string("buttonLabel")? {
                if label.trim().is_empty() {
                    return Err("buttonLabel must not be blank".into());
                }
                params.insert("buttonLabel".into(), json!(label));
            }
        }
        _ => (),
    }
    if action.app_scoped()
        && let Some(bundle) = string("bundleId")?
    {
        if bundle.trim().is_empty() {
            return Err("bundleId must not be blank".into());
        }
        params.insert("bundleId".into(), json!(bundle));
    }
    Ok(Value::Object(params))
}

fn action_schema(action: Action) -> Value {
    let mut schema = json!({"properties": {}, "type":"object"});
    if !action.coordinates().is_empty() {
        schema["required"] = json!(action.coordinates());
        for &name in action.coordinates() {
            schema["properties"][name] = json!({"type":"integer"});
        }
    }
    if action.app_scoped() {
        schema["properties"]["bundleId"] = json!({"type": "string"});
    }
    match action {
        Action::Swipe => {
            schema["properties"]["steps"] = json!({"type":"integer","minimum":1,"default":20});
        }
        Action::SwipeDirection => {
            schema["required"] = json!(["direction"]);
            schema["properties"]["direction"] = json!({"type":"string","enum":DIRECTIONS});
            schema["properties"]["distance"] =
                json!({"type":"string","enum":DISTANCES,"default":"medium"});
            schema["properties"]["speed"] =
                json!({"type":"string","enum":SPEEDS,"default":"normal"});
        }
        Action::PressKey => {
            schema["properties"]["action"] = json!({"type":"string", "enum":KEY_ACTIONS});
            schema["properties"]["keyCode"] =
                json!({"type":"integer", "minimum":0, "maximum":i32::MAX});
        }
        Action::HandleAlert => {
            schema["required"] = json!(["action"]);
            schema["properties"]["action"] = json!({"type":"string", "enum":["accept", "dismiss"]});
            schema["properties"]["buttonLabel"] = json!({"type":"string"});
        }
        _ => (),
    }
    schema
}

fn invalid_argument(message: &str) -> Value {
    text_result(&format!(
        "Invalid argument: {message} [Code: ERR_INVALID_ARG]"
    ))
}

fn text_result(text: &str) -> Value {
    json!({"content":[{"type":"text", "text":text}], "isError":false, "_meta":{}})
}

enum ToolOperation {
    Management(Kind),
    DeviceInfo,
    Screenshot,
    Hierarchy,
    Inspection(InspectionKind),
    Action(Action),
}

struct Tool {
    name: &'static str,
    platform: Platform,
    operation: ToolOperation,
    description: &'static str,
}

impl Tool {
    fn schema(&self) -> Value {
        let description = if matches!(self.operation, ToolOperation::Screenshot) {
            format!(
                "{}\n\nOPTIONAL PARAMETERS:\n- outputPath: Absolute or relative path where the PNG will be written.\n  Relative paths resolve against the MCP server's working directory (typically the\n  user's current project). If the file already exists it will be overwritten.\n  Missing parent directories are created automatically.\n  If omitted, saves to ./screenshots/{}_<yyyyMMdd_HHmmss>.png relative to\n  the server's working directory (i.e. the current project, not the visiontest install dir).\n\nReturns the absolute path of the saved PNG.",
                self.description, self.name
            )
        } else {
            self.description.to_owned()
        };
        let schema = match self.operation {
            ToolOperation::Management(kind) if kind.id_key(self.platform).is_some() => {
                json!({"type":"object","properties":{},"required":[kind.id_key(self.platform).unwrap()]})
            }
            ToolOperation::Action(Action::Element(kind)) => element_schema(kind, self.platform),
            ToolOperation::Action(action) => action_schema(action),
            ToolOperation::Inspection(InspectionKind::Interactive) => {
                interactive_schema(self.platform)
            }
            ToolOperation::Hierarchy if matches!(self.platform, Platform::Ios) => {
                json!({"type":"object","properties":{"bundleId":{"type":"string"}}})
            }
            _ => json!({"properties": {}, "type":"object"}),
        };
        json!({
            "name": self.name, "description": description,
            "inputSchema": schema
        })
    }
}

fn element_schema(kind: ElementAction, platform: Platform) -> Value {
    let mut schema = json!({"type":"object","properties":{}});
    if kind == ElementAction::Swipe {
        schema["required"] = json!(["direction"]);
        if matches!(platform, Platform::Android) {
            return schema;
        }
        schema["properties"]["direction"] = json!({"type":"string","enum":DIRECTIONS});
        schema["properties"]["speed"] = json!({"type":"string","enum":SPEEDS,"default":"normal"});
    } else {
        schema["properties"]["timeoutMs"] =
            json!({"type":"integer","minimum":1,"maximum":30000,"default":10000});
    }
    let fields = if kind == ElementAction::InputText {
        schema["required"] = json!(["text"]);
        schema["properties"]["text"] = json!({"type":"string"});
        [
            "targetText",
            "targetTextContains",
            "targetResourceId",
            "targetClassName",
            "targetContentDescription",
        ]
    } else {
        [
            "text",
            "textContains",
            "resourceId",
            "className",
            "contentDescription",
        ]
    };
    for key in fields {
        schema["properties"][key] = json!({"type":"string"});
    }
    if matches!(platform, Platform::Ios) {
        schema["properties"]["bundleId"] = json!({"type":"string"});
    }
    if matches!(kind, ElementAction::LongPress | ElementAction::DoubleTap) {
        for key in ["x", "y"] {
            schema["properties"][key] = json!({"type":"integer","minimum":0});
        }
    }
    schema
}

fn interactive_schema(platform: Platform) -> Value {
    let mut properties = json!({
        "compact": {"type":"boolean", "description":"Return compact-v1 JSON (default false)"},
        "type": {"type":"string", "description":"Exact native className; requires compact"},
        "region": {"type":"string", "description":"Center region x,y,width,height in native units; requires compact"},
        "includeBounds": {"type":"boolean", "description":"Retain native bounds and centers; requires compact"},
        "includeDisabled": {"type":"boolean", "description":"Include disabled elements (default false)"}
    });
    if matches!(platform, Platform::Ios) {
        properties["bundleId"] = json!({"type":"string", "description":"App bundle ID (default: foreground app, then SpringBoard)"});
    }
    json!({"type":"object","properties":properties})
}

const TOOLS: [Tool; 52] = [
    Tool {
        name: "android_get_device_info",
        platform: Platform::Android,
        operation: ToolOperation::DeviceInfo,
        description: concat!(
            "Gets device information from the connected Android device via the automation server.\n",
            "The automation server must be running first (use start_automation_server).\n\n",
            "RETURNS:\n- Display size (width x height in pixels)\n",
            "- Display rotation (0, 90, 180, or 270 degrees)\n- SDK version (Android API level)\n\n",
            "USE CASES:\n- Determine screen dimensions for calculating tap/swipe coordinates\n",
            "- Check device orientation before performing gestures\n- Verify SDK version for feature compatibility"
        ),
    },
    Tool {
        name: "android_screenshot",
        platform: Platform::Android,
        operation: ToolOperation::Screenshot,
        description: concat!(
            "Captures a screenshot of the current Android device display and saves it as a PNG file on the host.\n",
            "The automation server must be running first (use start_automation_server)."
        ),
    },
    Tool {
        name: "ios_get_device_info",
        platform: Platform::Ios,
        operation: ToolOperation::DeviceInfo,
        description: concat!(
            "Gets device information from the iOS simulator via the automation server.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n\n",
            "RETURNS:\n- Display size (width x height in pixels)\n- Display rotation\n- iOS version\n- Device model"
        ),
    },
    Tool {
        name: "ios_screenshot",
        platform: Platform::Ios,
        operation: ToolOperation::Screenshot,
        description: concat!(
            "Captures a screenshot of the current iOS simulator display and saves it as a PNG file on the host.\n",
            "The iOS automation server must be running first (use ios_start_automation_server)."
        ),
    },
    Tool {
        name: "get_ui_hierarchy",
        platform: Platform::Android,
        operation: ToolOperation::Hierarchy,
        description: concat!(
            "Gets the COMPLETE UI hierarchy as XML from the current screen.\n",
            "The automation server must be running first (use start_automation_server).\n",
            "\n",
            "PREFER 'get_interactive_elements' for most tasks - it returns a cleaner,\n",
            "filtered list of elements you can actually interact with.\n",
            "\n",
            "USE THIS TOOL WHEN YOU NEED:\n",
            "- Full XML structure with parent-child relationships\n",
            "- Debug why an element isn't found by get_interactive_elements\n",
            "- Analyze layout containers and view hierarchy\n",
            "- Find elements with unusual/custom class names\n",
            "- Inspect raw accessibility properties\n",
            "\n",
            "RETURNS: Verbose XML with ALL elements including:\n",
            "- Layout containers (FrameLayout, LinearLayout, etc.)\n",
            "- Invisible or disabled elements\n",
            "- Every node in the accessibility tree\n",
            "\n",
            "TIP: Start with get_interactive_elements. Only use this if you need\n",
            "the full structure or can't find what you're looking for.",
        ),
    },
    Tool {
        name: "ios_get_ui_hierarchy",
        platform: Platform::Ios,
        operation: ToolOperation::Hierarchy,
        description: concat!(
            "Gets the COMPLETE UI hierarchy as XML from the current iOS simulator screen.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n",
            "\n",
            "PREFER 'ios_get_interactive_elements' for most tasks - it returns a cleaner,\n",
            "filtered list of elements you can actually interact with.\n",
            "\n",
            "USE THIS TOOL WHEN YOU NEED:\n",
            "- Full XML structure with parent-child relationships\n",
            "- Debug why an element isn't found by ios_get_interactive_elements\n",
            "- Analyze layout structure\n",
            "- Inspect raw accessibility properties\n",
            "\n",
            "OPTIONAL PARAMETERS:\n",
            "- bundleId: Bundle ID of the app to query (e.g., \"com.apple.Preferences\").\n",
            "  If not provided, queries springboard (which only shows system UI, not app content).\n",
            "  ALWAYS provide bundleId when inspecting an app's UI.",
        ),
    },
    Tool {
        name: "find_element",
        platform: Platform::Android,
        operation: ToolOperation::Inspection(InspectionKind::Find),
        description: concat!(
            "Finds a UI element on the current screen of the connected Android device.\n",
            "Returns element info including bounds, text, and properties if found.\n",
            "The automation server must be running first (use start_automation_server).\n",
            "\n",
            "Provide at least ONE of these parameters:\n",
            "- text: Exact text match\n",
            "- textContains: Partial text match\n",
            "- resourceId: Resource ID (e.g., \"com.example:id/button\")\n",
            "- className: Class name (e.g., \"android.widget.Button\")\n",
            "- contentDescription: Accessibility content description\n",
            "\n",
            "FLUTTER APP TIP: Flutter apps expose text labels via 'contentDescription' instead of 'text'.\n",
            "If you cannot find an element by 'text', retry using 'contentDescription' with the same value.",
        ),
    },
    Tool {
        name: "get_interactive_elements",
        platform: Platform::Android,
        operation: ToolOperation::Inspection(InspectionKind::Interactive),
        description: concat!(
            "Inspect native UI candidates. The automation server must be running.\n",
            "Set compact for compact-v1 JSON; type, region and includeBounds require compact.\n",
            "Region uses display pixels and matches centers in a half-open rectangle.\n",
            "Set includeDisabled to include disabled candidates.\n",
            "Selectors describe observed elements; actions resolve targets again.\n",
            "Prefer tap_on_element with a stable selector. Use coordinates only when\n",
            "coordinates are the intended target.",
        ),
    },
    Tool {
        name: "ios_find_element",
        platform: Platform::Ios,
        operation: ToolOperation::Inspection(InspectionKind::Find),
        description: concat!(
            "Finds a UI element on the current iOS simulator screen.\n",
            "Returns element info including bounds, text, and properties if found.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n",
            "\n",
            "Provide at least ONE of these parameters:\n",
            "- text: Exact text match\n",
            "- textContains: Partial text match\n",
            "- resourceId: Accessibility identifier\n",
            "- className: Element type name (e.g., \"Button\", \"TextField\")\n",
            "- contentDescription: Accessibility label\n",
            "- bundleId: Bundle ID of the app to search in (e.g., \"com.apple.Preferences\").\n",
            "  If not provided, searches springboard. ALWAYS provide bundleId when searching in an app.",
        ),
    },
    Tool {
        name: "ios_get_interactive_elements",
        platform: Platform::Ios,
        operation: ToolOperation::Inspection(InspectionKind::Interactive),
        description: concat!(
            "Inspect native UI candidates. The automation server must be running.\n",
            "Set compact for compact-v1 JSON; type, region and includeBounds require compact.\n",
            "Region uses screen points and matches centers in a half-open rectangle.\n",
            "Defaults to the foreground app, then SpringBoard. Set bundleId to select an app.\n",
            "Selectors describe observed elements; actions resolve targets again.\n",
            "Prefer ios_tap_on_element with a stable selector. Use coordinates only when\n",
            "coordinates are the intended target.",
        ),
    },
    Tool {
        name: "wait_for_element",
        platform: Platform::Android,
        operation: ToolOperation::Inspection(InspectionKind::Wait { gone: false }),
        description: concat!(
            "Waits for a UI element to appear on the current screen, polling every\n",
            "500ms until it is found or the timeout elapses.\n",
            "The automation server must be running first (use start_automation_server).\n",
            "\n",
            "PREFER THIS over calling 'find_element' in a loop after taps or navigation —\n",
            "one call absorbs the whole wait.\n",
            "\n",
            "Provide at least ONE selector (same as find_element):\n",
            "- text, textContains, resourceId, className, contentDescription\n",
            "\n",
            "OPTIONAL PARAMETERS:\n",
            "- timeoutMs: Max wait in milliseconds (default 10000,\n",
            "  max 30000)\n",
            "\n",
            "RETURNS: The element info (same shape as find_element) as soon as it appears.\n",
            "Fails with a timeout error naming the selectors if it never appears.",
        ),
    },
    Tool {
        name: "wait_until_gone",
        platform: Platform::Android,
        operation: ToolOperation::Inspection(InspectionKind::Wait { gone: true }),
        description: concat!(
            "Waits for a UI element to disappear from the current screen, polling every\n",
            "500ms until it is gone or the timeout elapses.\n",
            "The automation server must be running first (use start_automation_server).\n",
            "\n",
            "USE CASES: loading spinners, dialogs being dismissed, splash screens.\n",
            "\n",
            "Provide at least ONE selector (same as find_element):\n",
            "- text, textContains, resourceId, className, contentDescription\n",
            "\n",
            "OPTIONAL PARAMETERS:\n",
            "- timeoutMs: Max wait in milliseconds (default 10000,\n",
            "  max 30000)\n",
            "\n",
            "Fails with a timeout error if the element is still present at the deadline.\n",
            "A server failure is reported as an error, never as \"gone\".",
        ),
    },
    Tool {
        name: "ios_wait_for_element",
        platform: Platform::Ios,
        operation: ToolOperation::Inspection(InspectionKind::Wait { gone: false }),
        description: concat!(
            "Waits for a UI element to appear on the current iOS simulator screen, polling every\n",
            "500ms until it is found or the timeout elapses.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n",
            "\n",
            "PREFER THIS over calling 'ios_find_element' in a loop after taps or navigation —\n",
            "one call absorbs the whole wait.\n",
            "\n",
            "Provide at least ONE selector (same as ios_find_element):\n",
            "- text, textContains, resourceId, className, contentDescription\n",
            "\n",
            "OPTIONAL PARAMETERS:\n",
            "- bundleId: Bundle ID of the app to search in. ALWAYS provide it when waiting in an app.\n",
            "- timeoutMs: Max wait in milliseconds (default 10000,\n",
            "  max 30000)\n",
            "\n",
            "RETURNS: The element info (same shape as ios_find_element) as soon as it appears.\n",
            "Fails with a timeout error naming the selectors if it never appears.",
        ),
    },
    Tool {
        name: "ios_wait_until_gone",
        platform: Platform::Ios,
        operation: ToolOperation::Inspection(InspectionKind::Wait { gone: true }),
        description: concat!(
            "Waits for a UI element to disappear from the current iOS simulator screen, polling every\n",
            "500ms until it is gone or the timeout elapses.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n",
            "\n",
            "USE CASES: loading spinners, sheets being dismissed, splash screens.\n",
            "\n",
            "Provide at least ONE selector (same as ios_find_element):\n",
            "- text, textContains, resourceId, className, contentDescription\n",
            "\n",
            "OPTIONAL PARAMETERS:\n",
            "- bundleId: Bundle ID of the app to search in. ALWAYS provide it when waiting in an app.\n",
            "- timeoutMs: Max wait in milliseconds (default 10000,\n",
            "  max 30000)\n",
            "\n",
            "Fails with a timeout error if the element is still present at the deadline.\n",
            "A server failure is reported as an error, never as \"gone\".",
        ),
    },
    Tool {
        name: "android_tap_by_coordinates",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::Tap),
        description: concat!(
            "Tap on the Android device screen at the specified (x, y) coordinates.\n",
            "The automation server must be running first (use start_automation_server).\n",
            "\n",
            "WORKFLOW: Prefer calling 'get_interactive_elements' first to locate tappable elements.\n",
            "Each interactive element includes ready-to-use 'centerX' and 'centerY' fields that you can pass\n",
            "directly as the 'x' and 'y' parameters to this tool.\n",
            "If you instead use 'get_ui_hierarchy' or 'find_element', elements expose bounds in the format\n",
            "[left,top][right,bottom] (e.g., [100,200][300,400]). In that case, manually calculate center\n",
            "coordinates: x = (left + right) / 2, y = (top + bottom) / 2.\n",
            "Example (manual calculation): For bounds [100,200][300,400], tap at x=200, y=300.\n",
            "\n",
            "USE CASES:\n",
            "- Tap buttons, links, or interactive elements after locating them\n",
            "- Tap at specific screen positions for gestures or navigation\n",
            "\n",
            "TIP: If you know the element's text or resourceId, use 'find_element' first\n",
            "to get precise bounds rather than guessing coordinates.",
        ),
    },
    Tool {
        name: "android_swipe",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::Swipe),
        description: concat!(
            "Swipe on the Android device screen from one point to another.\n",
            "The automation server must be running first (use start_automation_server).\n",
            "\n",
            "PARAMETERS:\n",
            "- startX, startY: Starting coordinates of the swipe\n",
            "- endX, endY: Ending coordinates of the swipe\n",
            "- steps (optional, default 20): Number of steps in the swipe gesture.\n",
            "  Controls speed and smoothness: lower = faster (10 for quick), higher = slower (50-100 for scrolling).\n",
            "\n",
            "USE CASES:\n",
            "- Scroll lists: swipe from bottom to top (e.g., startY=1500, endY=500)\n",
            "- Navigate carousels: swipe horizontally\n",
            "- Pull-to-refresh: swipe from top to bottom\n",
            "\n",
            "EXAMPLE: To scroll down on a 1080x1920 screen, swipe from (540, 1400) to (540, 600).",
        ),
    },
    Tool {
        name: "android_press_back",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::Back),
        description: concat!(
            "Press the hardware back button on the Android device.\n",
            "The automation server must be running first (use start_automation_server).\n",
            "\n",
            "USE CASES:\n",
            "- Navigate to the previous screen in an app\n",
            "- Dismiss dialogs, popups, or bottom sheets\n",
            "- Close the on-screen keyboard\n",
            "- Exit full-screen or immersive modes\n",
            "- Cancel ongoing operations (e.g., close a search bar)\n",
            "\n",
            "BEHAVIOR:\n",
            "- Equivalent to pressing the physical/virtual back button\n",
            "- Apps may intercept this action for custom behavior\n",
            "- Multiple presses may be needed to fully exit nested screens\n",
            "\n",
            "TIP: Use 'get_ui_hierarchy' after pressing back to verify the expected\n",
            "screen is now displayed before proceeding with further actions.",
        ),
    },
    Tool {
        name: "android_press_home",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::Home),
        description: concat!(
            "Press the hardware home button on the Android device.\n",
            "The automation server must be running first (use start_automation_server).\n",
            "\n",
            "USE CASES:\n",
            "- Return to the device home screen from any app\n",
            "- Minimize the current app without closing it\n",
            "- Exit immersive or full-screen modes\n",
            "- Reset navigation state to a known starting point\n",
            "- Switch context before launching a different app\n",
            "\n",
            "BEHAVIOR:\n",
            "- Equivalent to pressing the physical/virtual home button\n",
            "- The current app moves to the background (not terminated)\n",
            "- Always navigates to the launcher/home screen\n",
            "- Works regardless of app state or navigation depth\n",
            "\n",
            "TIP: Use 'get_ui_hierarchy' after pressing home to confirm you're on the\n",
            "home screen, then use 'launch_app_android' to start a different app.",
        ),
    },
    Tool {
        name: "ios_tap_by_coordinates",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::Tap),
        description: concat!(
            "Tap on the iOS simulator screen at the specified (x, y) coordinates.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n",
            "\n",
            "WORKFLOW: First call 'ios_get_interactive_elements' to locate the target element.\n",
            "Use the centerX, centerY values from the returned elements.",
        ),
    },
    Tool {
        name: "ios_swipe",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::Swipe),
        description: concat!(
            "Swipe on the iOS simulator screen from one point to another.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n",
            "\n",
            "PARAMETERS:\n",
            "- startX, startY: Starting coordinates\n",
            "- endX, endY: Ending coordinates\n",
            "- steps (optional, default 20): Controls speed (maps to duration: steps * 0.05 seconds)",
        ),
    },
    Tool {
        name: "ios_press_home",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::Home),
        description: concat!(
            "Press the home button on the iOS simulator.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n",
            "\n",
            "Returns to the home screen. The current app moves to the background.",
        ),
    },
    Tool {
        name: "android_clear_text",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::ClearText),
        description: "Clears the currently focused editable Android element.",
    },
    Tool {
        name: "android_press_key",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::PressKey),
        description: "Presses one Android key by keyCode or named action: enter, tab, backspace, delete, escape.",
    },
    Tool {
        name: "ios_dismiss_keyboard",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::DismissKeyboard),
        description: "Dismisses a visible iOS software keyboard and verifies that it disappears.",
    },
    Tool {
        name: "ios_handle_alert",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::HandleAlert),
        description: "Accepts or dismisses an app or system alert, optionally by exact button label.",
    },
    Tool {
        name: "android_swipe_direction",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::SwipeDirection),
        description: concat!(
            "Swipe in a direction on the Android device screen.\n",
            "The automation server must be running first (use start_automation_server).\n",
            "\n",
            "SIMPLER than 'android_swipe' - no need to calculate coordinates!\n",
            "Automatically uses screen center and calculates start/end points.\n",
            "\n",
            "PARAMETERS:\n",
            "- direction (required): \"up\", \"down\", \"left\", \"right\"\n",
            "- distance (optional): \"short\" (20%), \"medium\" (40%, default), \"long\" (60%)\n",
            "- speed (optional): \"slow\", \"normal\" (default), \"fast\"\n",
            "\n",
            "DIRECTION BEHAVIOR:\n",
            "- \"up\"    → Finger moves up, content scrolls DOWN (see more below)\n",
            "- \"down\"  → Finger moves down, content scrolls UP (see more above)\n",
            "- \"left\"  → Finger moves left (next item in carousel)\n",
            "- \"right\" → Finger moves right (previous item / go back)\n",
            "\n",
            "EXAMPLES:\n",
            "- Scroll a list down: direction=\"up\"\n",
            "- Scroll a list up: direction=\"down\"\n",
            "- Next carousel item: direction=\"left\"\n",
            "- Pull to refresh: direction=\"down\", distance=\"long\", speed=\"slow\"\n",
            "\n",
            "USE 'android_swipe' instead when you need:\n",
            "- Precise start/end coordinates\n",
            "- Swipe from a specific element\n",
            "- Diagonal swipes",
        ),
    },
    Tool {
        name: "ios_swipe_direction",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::SwipeDirection),
        description: concat!(
            "Swipe in a direction on the iOS simulator screen.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n",
            "\n",
            "SIMPLER than 'ios_swipe' - no need to calculate coordinates!\n",
            "\n",
            "PARAMETERS:\n",
            "- direction (required): \"up\", \"down\", \"left\", \"right\"\n",
            "- distance (optional): \"short\" (20%), \"medium\" (40%, default), \"long\" (60%)\n",
            "- speed (optional): \"slow\", \"normal\" (default), \"fast\"\n",
            "\n",
            "DIRECTION BEHAVIOR:\n",
            "- \"up\"    → Finger moves up, content scrolls DOWN\n",
            "- \"down\"  → Finger moves down, content scrolls UP\n",
            "- \"left\"  → Finger moves left (next item)\n",
            "- \"right\" → Finger moves right (previous item)",
        ),
    },
    Tool {
        name: "android_swipe_on_element",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::Element(ElementAction::Swipe)),
        description: r#"Swipe on a specific UI element in a direction.
The automation server must be running first (use start_automation_server).

PERFECT FOR:
- Carousels and horizontal scrollers
- ViewPagers and tab swiping
- Sliders and seek bars
- Any scrollable element that isn't full-screen

PARAMETERS:
- direction (required): "up", "down", "left", "right"
- At least ONE selector (to find the element):
  - resourceId: e.g., "com.example:id/carousel"
  - text: Exact text match
  - textContains: Partial text match
  - className: e.g., "androidx.recyclerview.widget.RecyclerView"
  - contentDescription: Accessibility label
- speed (optional): "slow", "normal" (default), "fast"

HOW IT WORKS:
1. Finds the element using the provided selector
2. Calculates swipe coordinates within the element's bounds
3. Performs the swipe (70% of element dimension)

EXAMPLES:
- Carousel next: resourceId="carousel", direction="left"
- Carousel previous: resourceId="carousel", direction="right"
- Scroll list in container: className="RecyclerView", direction="up"

USE 'android_swipe_direction' for full-screen scrolling.
USE 'android_swipe' for precise coordinate control."#,
    },
    Tool {
        name: "tap_on_element",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::Element(ElementAction::Tap)),
        description: r#"Waits until a matching Android element is actionable, then taps it. Requires a selector; timeoutMs defaults to 10000ms and has a 30000ms maximum. Does not auto-scroll."#,
    },
    Tool {
        name: "android_long_press",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::Element(ElementAction::LongPress)),
        description: r#"Long-presses exactly one Android target: coordinates or selectors. Selector targets wait until actionable."#,
    },
    Tool {
        name: "android_double_tap",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::Element(ElementAction::DoubleTap)),
        description: r#"Double-taps exactly one Android target: coordinates or selectors. Selector targets wait until actionable."#,
    },
    Tool {
        name: "android_input_text",
        platform: Platform::Android,
        operation: ToolOperation::Action(Action::Element(ElementAction::InputText)),
        description: r#"Types text into the focused element or an optional selector target.
Selector targets wait until editable and focused.

WORKFLOW: Prefer tap_on_element with a stable selector to focus a text field,
then call this tool to type text into it. Use android_tap_by_coordinates only when
coordinates are the intended target."#,
    },
    Tool {
        name: "ios_swipe_on_element",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::Element(ElementAction::Swipe)),
        description: r#"Swipe within a matching iOS element. Requires at least one selector. bundleId scopes the app and is not a selector; defaults to Springboard. resourceId is the accessibility identifier, className the element type, and contentDescription the accessibility label. The automation server must be running."#,
    },
    Tool {
        name: "ios_tap_on_element",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::Element(ElementAction::Tap)),
        description: r#"Waits until a matching iOS element is actionable, then taps it. Requires a selector; bundleId scopes the app and is not a selector. timeoutMs defaults to 10000ms and has a 30000ms maximum. Does not auto-scroll."#,
    },
    Tool {
        name: "ios_long_press",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::Element(ElementAction::LongPress)),
        description: r#"Long-presses exactly one iOS target: coordinates or selectors. Selector targets wait until actionable."#,
    },
    Tool {
        name: "ios_double_tap",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::Element(ElementAction::DoubleTap)),
        description: r#"Double-taps exactly one iOS target: coordinates or selectors. Selector targets wait until actionable."#,
    },
    Tool {
        name: "ios_input_text",
        platform: Platform::Ios,
        operation: ToolOperation::Action(Action::Element(ElementAction::InputText)),
        description: r#"Types text into the focused element or an optional selector target.
Selector targets wait until editable and focused.

WORKFLOW: Prefer ios_tap_on_element with a stable selector to focus a text field,
then call this tool to type text into it. Use ios_tap_by_coordinates only when
coordinates are the intended target."#,
    },
    Tool {
        name: "available_device_android",
        platform: Platform::Android,
        operation: ToolOperation::Management(Kind::Available),
        description: "Returns detailed information about the first available Android device, including model, Android version, SDK version, and device state. Automatically selects the first active device connected via ADB.",
    },
    Tool {
        name: "list_apps_android",
        platform: Platform::Android,
        operation: ToolOperation::Management(Kind::List),
        description: "Returns a complete list of all applications installed on the Android device. Returns package names (e.g., com.example.app) for all installed apps.",
    },
    Tool {
        name: "info_app_android",
        platform: Platform::Android,
        operation: ToolOperation::Management(Kind::Info),
        description: "Returns detailed information about a specific Android application. Requires 'packageName' parameter (e.g., com.example.app). Returns version info, SDK requirements, installation dates, and permissions.",
    },
    Tool {
        name: "launch_app_android",
        platform: Platform::Android,
        operation: ToolOperation::Management(Kind::Launch),
        description: "Launches an Android application on the connected device. Requires 'packageName' parameter (e.g., com.example.app). Uses monkey command to launch the app's main activity.",
    },
    Tool {
        name: "install_automation_server",
        platform: Platform::Android,
        operation: ToolOperation::Management(Kind::Install),
        description: "Installs the automation server APKs on the connected Android device. Run this once before using start_automation_server.",
    },
    Tool {
        name: "start_automation_server",
        platform: Platform::Android,
        operation: ToolOperation::Management(Kind::Start),
        description: "Starts the automation server on the connected Android device. The APKs must be installed first using install_automation_server. Sets up port forwarding and starts the instrumentation server.",
    },
    Tool {
        name: "automation_server_status",
        platform: Platform::Android,
        operation: ToolOperation::Management(Kind::Status),
        description: "Checks if the automation server is running on the connected Android device. Returns server status and connection information.",
    },
    Tool {
        name: "stop_automation_server",
        platform: Platform::Android,
        operation: ToolOperation::Management(Kind::Stop),
        description: "Stops the automation server on the connected Android device.\nForce-stops the instrumentation and server app processes and removes\nthe ADB port forwarding for tcp:9008.\n\nIdempotent: succeeds with an informational message when the server\nis not running. Use 'start_automation_server' to start it again later.",
    },
    Tool {
        name: "ios_available_device",
        platform: Platform::Ios,
        operation: ToolOperation::Management(Kind::Available),
        description: "Returns detailed information about the first available iOS device or simulator. Includes device ID, name, type, state (Booted/Shutdown), iOS version, and model. Prioritizes booted simulators over shutdown ones.",
    },
    Tool {
        name: "ios_list_apps",
        platform: Platform::Ios,
        operation: ToolOperation::Management(Kind::List),
        description: "Returns a complete list of all applications installed on the iOS device or simulator. Returns bundle IDs (e.g., com.apple.mobilesafari) for all installed apps. Device must be booted.",
    },
    Tool {
        name: "ios_info_app",
        platform: Platform::Ios,
        operation: ToolOperation::Management(Kind::Info),
        description: "Returns detailed information about a specific iOS application. Requires 'bundleId' parameter (e.g., com.apple.mobilesafari). Returns bundle ID and app container path. Device must be booted.",
    },
    Tool {
        name: "ios_launch_app",
        platform: Platform::Ios,
        operation: ToolOperation::Management(Kind::Launch),
        description: "Launches an iOS application on the device or simulator. Requires 'bundleId' parameter (e.g., com.apple.mobilesafari). Device must be booted before launching apps.",
    },
    Tool {
        name: "ios_start_automation_server",
        platform: Platform::Ios,
        operation: ToolOperation::Management(Kind::Start),
        description: "Starts the iOS automation server on the booted iOS simulator.\nUses pre-built test bundle if available, otherwise builds from source.\n\nThe server starts on port 9009 and is directly\naccessible at localhost (no port forwarding needed for iOS simulators).",
    },
    Tool {
        name: "ios_automation_server_status",
        platform: Platform::Ios,
        operation: ToolOperation::Management(Kind::Status),
        description: "Checks if the iOS automation server is running on the simulator. Returns server status and connection information.",
    },
    Tool {
        name: "ios_stop_automation_server",
        platform: Platform::Ios,
        operation: ToolOperation::Management(Kind::Stop),
        description: "Stops the iOS automation server running on the simulator.",
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_writer_can_be_aborted_when_timeout_replies_fill_the_queue() {
        let interrupted = &AtomicBool::new(false);
        thread::scope(|scope| {
            let (mut reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
            let timeout = Duration::from_secs(3);
            reader.set_read_timeout(Some(timeout)).unwrap();
            let output = InterruptibleOutput::new(writer.as_fd(), interrupted).unwrap();
            let (tx, rx) = mpsc::sync_channel(MAX_QUEUED_REPLIES);
            let (done, result) = mpsc::channel();
            scope.spawn(move || {
                let _ = done.send(write_replies(output, rx, interrupted));
            });
            enqueue_reply(&tx, json!("x".repeat(2 * 1024 * 1024)), None).unwrap();
            reader.read_exact(&mut [0]).unwrap();
            for id in 0..MAX_QUEUED_REPLIES {
                enqueue_reply(&tx, json!(id), None).unwrap();
            }
            let error = enqueue_reply(&tx, Value::Null, None).unwrap_err();
            assert_eq!(error.to_string(), "MCP reply queue is full");
            CallQueue::default().abort(interrupted);
            assert!(result.recv_timeout(timeout).unwrap().is_err());
        });
    }

    #[test]
    fn directional_swipe_validates_options_before_dispatch() {
        for key in ["distance", "speed"] {
            let args = json!({"direction":"up", (key):"turbo"});
            assert!(
                action_arguments(Action::SwipeDirection, Some(&args))
                    .unwrap_err()
                    .contains(key)
            );
        }
        let args = json!({"direction":"up","distance":"LoNG","speed":"FAST"});
        assert_eq!(
            action_arguments(Action::SwipeDirection, Some(&args)).unwrap(),
            args
        );
    }

    #[test]
    fn regression_action_schemas_describe_required_inputs_and_options() {
        for action in [Action::Tap, Action::Swipe, Action::SwipeDirection] {
            let schema = action_schema(action);
            for name in schema["required"].as_array().unwrap() {
                let key = name.as_str().unwrap();
                assert_eq!(
                    schema["properties"][key]["type"],
                    if key == "direction" {
                        "string"
                    } else {
                        "integer"
                    }
                );
            }
        }
        assert_eq!(
            action_schema(Action::Swipe)["properties"]["steps"]["type"],
            "integer"
        );
        let schema = action_schema(Action::SwipeDirection);
        for (key, values) in [
            ("direction", json!(DIRECTIONS)),
            ("distance", json!(DISTANCES)),
            ("speed", json!(SPEEDS)),
        ] {
            assert_eq!(schema["properties"][key]["enum"], values);
        }
    }
    use std::io::Cursor;

    fn run(
        input: &str,
        mut execute: impl FnMut(HostCommand, Instant) -> Result<String, OperationFailure> + Send,
    ) -> Vec<Value> {
        let mut output = Vec::new();
        serve_stream(
            Cursor::new(input),
            &mut output,
            None,
            "1.0.1",
            &AtomicBool::new(false),
            None,
            |command, deadline, _, _, _| execute(command, deadline),
        )
        .unwrap();
        String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn handshake_and_tool_discovery_describe_read_tools() {
        let output = run(
            concat!(
                r#"{"jsonrpc":"2.0","id":"initialize","method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#,
                "\r\n",
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
                "\n",
            ),
            |_, _| panic!("discovery must not query a device"),
        );
        assert_eq!(output.len(), 2);
        assert_eq!(
            output[0],
            json!({
                "jsonrpc": "2.0", "id": "initialize",
                "result": {
                    "protocolVersion": "2024-11-05",
                    "serverInfo": {"name": "vision-test", "version": "1.0.1"},
                    "capabilities": {"experimental": {}, "sampling": {}, "logging": {}, "tools": {"listChanged": true}},
                    "_meta": {}
                }
            })
        );
        let tools = output[1]["result"]["tools"].as_array().unwrap();
        assert_eq!(
            tools
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "android_get_device_info",
                "android_screenshot",
                "ios_get_device_info",
                "ios_screenshot",
                "get_ui_hierarchy",
                "ios_get_ui_hierarchy",
                "find_element",
                "get_interactive_elements",
                "ios_find_element",
                "ios_get_interactive_elements",
                "wait_for_element",
                "wait_until_gone",
                "ios_wait_for_element",
                "ios_wait_until_gone",
                "android_tap_by_coordinates",
                "android_swipe",
                "android_press_back",
                "android_press_home",
                "ios_tap_by_coordinates",
                "ios_swipe",
                "ios_press_home",
                "android_clear_text",
                "android_press_key",
                "ios_dismiss_keyboard",
                "ios_handle_alert",
                "android_swipe_direction",
                "ios_swipe_direction",
                "android_swipe_on_element",
                "tap_on_element",
                "android_long_press",
                "android_double_tap",
                "android_input_text",
                "ios_swipe_on_element",
                "ios_tap_on_element",
                "ios_long_press",
                "ios_double_tap",
                "ios_input_text",
                "available_device_android",
                "list_apps_android",
                "info_app_android",
                "launch_app_android",
                "install_automation_server",
                "start_automation_server",
                "automation_server_status",
                "stop_automation_server",
                "ios_available_device",
                "ios_list_apps",
                "ios_info_app",
                "ios_launch_app",
                "ios_start_automation_server",
                "ios_automation_server_status",
                "ios_stop_automation_server",
            ]
        );
        assert_eq!(
            tools[5]["inputSchema"],
            json!({"type":"object","properties":{"bundleId":{"type":"string"}}})
        );
        assert!(
            tools
                .iter()
                .take(5)
                .all(|tool| tool["inputSchema"] == json!({"properties": {}, "type":"object"}))
        );
        for prefix in ["", "ios_"] {
            let tool = |name: &str| {
                tools
                    .iter()
                    .find(|t| t["name"] == format!("{prefix}{name}"))
                    .unwrap()
            };
            for name in ["find_element", "wait_for_element", "wait_until_gone"] {
                assert_eq!(
                    tool(name)["inputSchema"],
                    json!({"type":"object","properties":{}})
                );
            }
            let interactive = tool("get_interactive_elements");
            let props = &interactive["inputSchema"]["properties"];
            for key in ["compact", "includeBounds", "includeDisabled"] {
                assert_eq!(props[key]["type"], "boolean");
            }
            for key in ["type", "region"] {
                assert_eq!(props[key]["type"], "string");
            }
            assert_eq!(props.get("bundleId").is_some(), prefix == "ios_");
            let units = if prefix.is_empty() {
                "display pixels"
            } else {
                "screen points"
            };
            assert!(interactive["description"].as_str().unwrap().contains(units));
        }
    }

    #[test]
    fn management_schemas_budgets_and_preflight() {
        for (name, timeout) in [
            ("ios_start_automation_server", 200_000),
            ("start_automation_server", 30_000),
            ("stop_automation_server", 30_000),
            ("ios_stop_automation_server", 10_000),
            ("install_automation_server", 10_000),
        ] {
            let Dispatch::ToolCall(_, call) = prepare_call(json!(1), &json!({"name":name})) else {
                panic!("{name}")
            };
            assert_eq!(call.timeout_ms, timeout);
            assert!(call.command.is_action());
        }
        for (name, key) in [
            ("info_app_android", "packageName"),
            ("launch_app_android", "packageName"),
            ("ios_info_app", "bundleId"),
            ("ios_launch_app", "bundleId"),
        ] {
            let tool = TOOLS.iter().find(|t| t.name == name).unwrap();
            assert_eq!(
                tool.schema()["inputSchema"],
                json!({"type":"object","properties":{},"required":[key]})
            );
            for args in [json!({}), json!({key:123}), json!({key:"x..app"})] {
                let Dispatch::Reply(reply) =
                    prepare_call(json!(1), &json!({"name":name,"arguments":args}))
                else {
                    panic!("{name}")
                };
                assert!(reply.to_string().contains("ERR_INVALID_ARG"));
            }
        }
    }

    #[test]
    fn element_action_budgets_and_validation() {
        for (name, args, ms) in [
            ("ios_tap_on_element", json!({"text":"Go"}), 45000),
            ("android_input_text", json!({"text":""}), 45000),
            (
                "android_swipe_on_element",
                json!({"text":"Go","direction":"left"}),
                10000,
            ),
        ] {
            let Dispatch::ToolCall(_, call) =
                prepare_call(json!(1), &json!({"name":name,"arguments":args}))
            else {
                panic!("{name}")
            };
            assert_eq!(call.timeout_ms, ms);
            assert!(call.queue_deadline <= Instant::now() + Duration::from_secs(10));
            assert!(call.command.is_action());
        }
        for (name, args) in [
            ("ios_long_press", json!({"x":1})),
            ("android_double_tap", json!({"x":1,"y":1,"text":"Go"})),
            ("ios_input_text", json!({"text":"","timeoutMs":5})),
        ] {
            let Dispatch::Reply(reply) =
                prepare_call(json!(1), &json!({"name":name,"arguments":args}))
            else {
                panic!("{name}")
            };
            assert!(reply.to_string().contains("ERR_INVALID_ARG"));
        }
    }

    #[test]
    fn invalid_inspection_arguments_reply_before_queueing() {
        for (name, arguments, reason) in [
            (
                "find_element",
                json!({"text":true}),
                "Parameter 'text' must be a string",
            ),
            (
                "ios_find_element",
                json!({"bundleId":"app"}),
                "At least one selector required (text, textContains, resourceId, className, or contentDescription)",
            ),
            (
                "get_interactive_elements",
                json!({"region":"0,0,1,1"}),
                "type, region and includeBounds require compact",
            ),
            (
                "ios_get_interactive_elements",
                json!({"bundleId":" "}),
                "bundleId must not be blank",
            ),
            (
                "wait_for_element",
                json!({"text":"Save", "timeoutMs":0}),
                "timeoutMs must be between 1 and 30000, got 0",
            ),
            (
                "ios_wait_until_gone",
                json!({"bundleId":"app", "resourceId":" "}),
                "Element selectors must not be blank",
            ),
        ] {
            let Dispatch::Reply(reply) =
                prepare_call(json!(1), &json!({"name":name,"arguments":arguments}))
            else {
                panic!("{name} queued invalid arguments");
            };
            assert_eq!(reply["result"], invalid_argument(reason), "{name}");
        }
    }

    #[test]
    fn inspection_calls_prepare_native_requests_with_kotlin_budgets() {
        for prefix in ["", "ios_"] {
            for (name, arguments, method, params) in [
                (
                    "find_element",
                    json!({"text":"Save"}),
                    "ui.findElement",
                    json!({"text":"Save"}),
                ),
                (
                    "get_interactive_elements",
                    json!({"compact":true,"type":"Button","includeDisabled":true}),
                    "ui.getInteractiveElements",
                    json!({"includeDisabled":true}),
                ),
            ] {
                let name = format!("{prefix}{name}");
                let Dispatch::ToolCall(_, call) =
                    prepare_call(json!(1), &json!({"name":name,"arguments":arguments}))
                else {
                    panic!("{name} did not queue");
                };
                assert_eq!(call.timeout_ms, 30_000);
                assert_eq!(
                    matches!(call.command.platform(), Platform::Ios),
                    prefix == "ios_"
                );
                let request = call.command.request();
                assert_eq!(request["method"], method);
                assert_eq!(request["params"], params);
            }
        }
    }

    #[test]
    fn trace_distinguishes_rpc_stops_from_failed_readiness_before_tool_deadline() {
        for (code, stop, outcome, uncertain) in [
            (1, OperationStop::Timeout, "timeout", true),
            (1, OperationStop::Cancelled, "cancelled", false),
            (3, OperationStop::Timeout, "thrown", false),
        ] {
            let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            let session = Session::open(&path, "mcp", "test", Instant::now()).unwrap();
            let args = json!({"name":"tap_on_element","arguments":{"text":"Save","timeoutMs":100}});
            let Dispatch::ToolCall(_, mut call) = prepare_call(json!(1), &args) else {
                panic!("expected tap");
            };
            call.trace = session.invocation(call.name, Some(Platform::Android));
            let fences = Fences::default();
            let message = if uncertain {
                "RPC deadline exceeded; action outcome is uncertain, do not replay"
            } else if code == 3 {
                "server unavailable"
            } else {
                "ADB initialization failed: Unable to start ADB [Code: ERR_ADB_INIT]"
            };
            let result = call.run(
                &mut |_, deadline, _, _, _| {
                    assert!(Instant::now() < deadline);
                    Err(OperationFailure {
                        code,
                        stop: Some(stop),
                        message: message.into(),
                        uncertain,
                        received_reply: false,
                        http_status: None,
                        mcp_failure: None,
                    })
                },
                &AtomicBool::new(false),
                &fences,
            );
            assert_eq!(
                result,
                text_result(&format!("Error: {message} [Code: ERR_UNKNOWN]"))
            );
            assert_eq!(
                fences.platform(Platform::Android).load(Ordering::Acquire),
                uncertain
            );
            assert!(session.close());
            let contents = std::fs::read_to_string(&path).unwrap();
            std::fs::remove_file(path).unwrap();
            let events: Vec<Value> = contents
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            for name in ["operation", "invocation"] {
                let event = events.iter().find(|e| e["stage"] == name).unwrap();
                assert_eq!(event["outcome"], outcome, "{event}");
                if code == 3 {
                    assert_eq!(event["errorCategory"], "unreachable");
                }
            }
        }
    }

    #[test]
    fn wait_tools_preserve_raw_appearance_and_describe_disappearance() {
        let found = r#"{"jsonrpc":"2.0", "id":1, "result":{"found":true, "extra":42}}"#;
        let absent = r#"{"jsonrpc":"2.0", "id":1, "result":{"found":false}}"#;
        for (prefix, selectors, gone) in [
            (
                "",
                json!({"text":"Save"}),
                "Element is no longer present (text='Save').",
            ),
            (
                "ios_",
                json!({"text":"Save","bundleId":"app"}),
                "Element is no longer present (text='Save', bundleId='app').",
            ),
        ] {
            for (name, raw, expected) in [
                ("wait_for_element", found, found),
                ("wait_until_gone", absent, gone),
            ] {
                let mut arguments = selectors.clone();
                arguments["timeoutMs"] = json!(150);
                let name = format!("{prefix}{name}");
                let Dispatch::ToolCall(_, call) =
                    prepare_call(json!(1), &json!({"name":name,"arguments":arguments}))
                else {
                    panic!("{name} did not queue");
                };
                assert_eq!(call.timeout_ms, 35_000);
                let result = call.run(
                    &mut |command, _, _, _, _| {
                        assert_eq!(command.request()["method"], "ui.findElement");
                        assert_eq!(command.request()["params"], selectors);
                        Ok(command
                            .render(raw.as_bytes(), std::path::Path::new("."))
                            .unwrap())
                    },
                    &AtomicBool::new(false),
                    &Fences::default(),
                );
                assert_eq!(result, text_result(expected), "{name}");
            }
        }
    }

    #[test]
    fn tool_calls_forward_raw_details_and_screenshot_arguments() {
        let mut calls = Vec::new();
        let output = run(
            concat!(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"android_get_device_info"}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ios_screenshot","arguments":{"outputPath":"artifacts/frame.png"}}}"#,
                "\n",
            ),
            |command, _| {
                calls.push(command);
                Ok("native output".into())
            },
        );
        assert!(matches!(
            calls[0],
            HostCommand::DeviceInfo {
                platform: Platform::Android,
                json: false
            }
        ));
        assert!(
            matches!(&calls[1], HostCommand::Screenshot { platform: Platform::Ios, output: Some(path) } if path == "artifacts/frame.png")
        );
        assert_eq!(
            output[0]["result"],
            json!({"content":[{"type":"text","text":"native output"}],"isError":false,"_meta":{}})
        );
    }

    #[test]
    fn tool_errors_match_kotlin_and_invalid_paths_do_not_dispatch() {
        let mut calls = 0;
        let output = run(
            concat!(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"ios_screenshot","arguments":{"outputPath":7}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ios_screenshot","arguments":{"outputPath":"file\u0000.png"}}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"missing"}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"ios_get_device_info"}}"#,
                "\n",
            ),
            |_, _| {
                calls += 1;
                Err(OperationFailure { code: 3, stop: None, http_status: None, mcp_failure: None, received_reply: false, uncertain: false, message: "iOS automation server is not running. Use 'ios_start_automation_server' first.".into() })
            },
        );
        assert_eq!(calls, 1);
        assert_eq!(
            output[0]["result"]["content"][0]["text"],
            "Invalid argument: Parameter 'outputPath' must be a string [Code: ERR_INVALID_ARG]"
        );
        assert_eq!(
            output[1]["result"]["content"][0]["text"],
            "Invalid argument: Invalid screenshot output path [Code: ERR_INVALID_ARG]"
        );
        assert_eq!(
            output[2]["error"],
            json!({"code":-32603,"message":"Tool not found: missing","data":{}})
        );
        assert_eq!(
            output[3]["result"]["content"][0]["text"],
            "Error: iOS automation server is not running. Use 'ios_start_automation_server' first. [Code: ERR_UNKNOWN]"
        );
    }

    #[test]
    fn framing_rejects_malformed_and_oversized_input() {
        let output = run(
            concat!(
                "oops\n",
                r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#,
                "\n",
            ),
            |_, _| panic!("framing errors must not query a device"),
        );
        assert_eq!(output[0]["error"]["code"], -32700);
        assert_eq!(output[0]["id"], Value::Null);
        assert_eq!(output[1]["result"], json!({"_meta":{}}));
        let oversized = " ".repeat(MAX_LINE_BYTES + 1);
        let output = run(&oversized, |_, _| {
            panic!("oversized frame must not query a device")
        });
        assert_eq!(output[0]["error"]["code"], -32700);
    }

    #[test]
    fn oversized_lines_do_not_hide_cancellations_or_dispatch_trailing_bytes() {
        for padding in [MAX_LINE_BYTES, MAX_LINE_BYTES + 1] {
            let queue = CallQueue::default();
            let Dispatch::ToolCall(id, action) =
                prepare_call(json!(1), &json!({"name":"android_press_home"}))
            else {
                unreachable!()
            };
            queue.enqueue(id, action).unwrap();
            let active = queue.next().unwrap();
            let mut input = " ".repeat(padding);
            if padding > MAX_LINE_BYTES {
                input.push_str(r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"android_press_home"}}"#);
            }
            input.push_str(concat!(
                "\n",
                r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
                "\n",
            ));
            let (tx, rx) = mpsc::sync_channel(MAX_QUEUED_REPLIES);
            read_messages(
                input.as_bytes(),
                &tx,
                "test",
                &AtomicBool::new(false),
                &queue,
            )
            .unwrap();
            assert!(active.cancelled.load(Ordering::Acquire));
            queue.close();
            assert!(queue.next().is_none());
            let replies: Vec<_> = rx.try_iter().flat_map(|batch| batch.values).collect();
            assert_eq!(replies.len(), 2);
            assert_eq!(replies[0]["error"]["code"], -32700);
            assert_eq!(replies[1]["id"], 2);
        }
    }

    #[test]
    fn ping_burst_survives_a_slow_but_draining_writer() {
        struct SlowOutput(Vec<u8>);
        impl Write for SlowOutput {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                thread::sleep(Duration::from_millis(2));
                self.0.write(data)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let input: String = (0..256)
            .map(|id| format!("{}\n", json!({"jsonrpc":"2.0","id":id,"method":"ping"})))
            .collect();
        let mut output = SlowOutput(Vec::new());
        serve_stream(
            input.as_bytes(),
            &mut output,
            None,
            "test",
            &AtomicBool::new(false),
            None,
            |_, _, _, _, _| panic!("ping dispatched a tool"),
        )
        .unwrap();
        let replies: Vec<Value> = output
            .0
            .as_slice()
            .lines()
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect();
        assert_eq!(replies.len(), 256);
        for (id, reply) in replies.iter().enumerate() {
            assert_eq!(reply["id"], id);
            assert!(reply["result"].is_object());
        }
    }

    #[test]
    fn private_number_objects_cannot_dispatch_taps() {
        let replies = run(
            r#"{"jsonrpc":"2.0","id":1234567890123456789012345,"method":"tools/call","params":{"name":"android_tap_by_coordinates","arguments":{"x":{"\u0024serde_json::private::Number":"1"},"y":2}}}"#,
            |_, _| panic!("object coordinate dispatched"),
        );
        assert_eq!(replies[0]["error"]["code"], -32600);
        assert!(replies[0]["id"].is_null());
    }

    #[test]
    fn private_number_text_is_allowed_in_string_values() {
        let replies = run(
            concat!(
                r#"{"jsonrpc":"2.0","id":"$serde_json::private::Number","method":"ping"}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1234567890123456789012345,"method":"ping"}"#,
            ),
            |_, _| panic!("ping dispatched"),
        );
        assert_eq!(replies[0]["id"], "$serde_json::private::Number");
        assert_eq!(replies[1]["id"].to_string(), "1234567890123456789012345");
    }

    #[test]
    fn swipe_requires_positive_steps_before_dispatch() {
        for platform in ["ios", "android"] {
            for steps in [-1, 0] {
                let call = json!({"jsonrpc":"2.0","method":"tools/call","id":1,"params":{
                    "name":format!("{platform}_swipe"), "arguments":{
                        "startX":0,"startY":0,"endX":10,"endY":20,"steps":steps
                    }
                }});
                let replies = run(&call.to_string(), |_, _| panic!("invalid swipe dispatched"));
                assert!(
                    replies[0]["result"]["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .contains("steps must be positive")
                );
            }
        }
        assert_eq!(
            action_schema(Action::Swipe)["properties"]["steps"]["minimum"],
            1
        );
    }

    #[test]
    fn queue_reclaims_expired_and_cancelled_slots_without_disturbing_earlier_reads() {
        let queue = CallQueue::default();
        for index in 0..MAX_QUEUED_CALLS {
            let Dispatch::ToolCall(id, mut call) =
                prepare_call(json!(index), &json!({"name":"ios_get_ui_hierarchy"}))
            else {
                unreachable!()
            };
            if index == 1 {
                call.queue_deadline = Instant::now();
            }
            queue.enqueue(id, call).unwrap();
        }
        let interrupted = AtomicBool::new(false);
        let expired = queue.next_expired(&interrupted).unwrap();
        assert_eq!(expired.id, 1);
        assert!(queue.finish(&expired.id));
        queue.cancel(&json!(2));
        for id in [1, 2] {
            let Dispatch::ToolCall(id, call) =
                prepare_call(json!(id), &json!({"name":"ios_press_home"}))
            else {
                unreachable!()
            };
            queue.enqueue(id, call).unwrap();
        }
        let active = queue.next().unwrap();
        assert_eq!(active.id, 0);
        queue.abort(&interrupted);
        assert!(active.cancelled.load(Ordering::Acquire));
        assert!(queue.next().is_none());
        assert!(queue.next_expired(&interrupted).is_none());
    }

    #[test]
    fn queued_action_keeps_its_execution_budget_but_expires_in_queue() {
        let prepare = || {
            let Dispatch::ToolCall(_, call) =
                prepare_call(json!(1), &json!({"name":"ios_press_home"}))
            else {
                unreachable!()
            };
            call
        };
        let cancelled = AtomicBool::new(false);
        let fences = Fences::default();
        let mut call = prepare();
        call.queue_deadline = Instant::now() + Duration::from_secs(1);
        let start = Instant::now();
        let mut observed = None;
        call.run(
            &mut |_, deadline, _, _, _| {
                observed = Some(deadline);
                Ok("ok".into())
            },
            &cancelled,
            &fences,
        );
        assert!(observed.unwrap() >= start + Duration::from_secs(10));

        let mut expired = prepare();
        expired.queue_deadline = Instant::now();
        let result = expired.run(
            &mut |_, _, _, _, _| panic!("expired action dispatched"),
            &cancelled,
            &fences,
        );
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("ERR_TIMEOUT")
        );
        assert!(!fences.platform(Platform::Ios).load(Ordering::Acquire));
    }

    #[test]
    fn hierarchy_rejects_invalid_app_scope_before_dispatch() {
        for (name, bundle) in [
            ("ios_get_ui_hierarchy", " "),
            ("get_ui_hierarchy", "com.example"),
        ] {
            let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                "name":name,"arguments":{"bundleId":bundle}
            }});
            let replies = run(&call.to_string(), |_, _| {
                panic!("invalid app scope dispatched")
            });
            assert!(
                replies[0]["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("ERR_INVALID_ARG")
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reply_probe_does_not_send_empty_datagrams() {
        let (peer, writer) = std::os::unix::net::UnixDatagram::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        check_reply_pipe(writer.as_fd()).unwrap();
        assert_eq!(
            peer.recv(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unix_reply_socket_read_shutdown_prevents_dispatch() {
        use std::net::Shutdown;
        use std::os::unix::net::UnixStream;

        let (mut peer, writer) = UnixStream::pair().unwrap();
        // A peer that has stopped sending can still receive replies.
        peer.shutdown(Shutdown::Write).unwrap();
        check_reply_pipe(writer.as_fd()).unwrap();
        peer.set_nonblocking(true).unwrap();
        assert_eq!(
            peer.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        // Use a fresh pair so the peer's write half stays open during the check.
        let (peer, writer) = UnixStream::pair().unwrap();
        peer.shutdown(Shutdown::Read).unwrap();
        let mut dispatched = false;
        let result = serve_stream(
            Cursor::new(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"android_press_home"}}"#,
            ),
            writer.try_clone().unwrap(),
            Some(writer.as_fd()),
            "test",
            &AtomicBool::new(false),
            None,
            |_, _, _, _, _| {
                dispatched = true;
                Ok("ok".into())
            },
        );
        assert!(
            !dispatched,
            "action dispatched after the peer stopped reading"
        );
        assert_eq!(
            result
                .unwrap_err()
                .downcast_ref::<io::Error>()
                .unwrap()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn lost_reply_reader_stops_a_queued_action_after_a_suppressed_reply() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let first = Cursor::new(concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"ios_get_device_info"}}"#,
            "\n",
        ));
        let next = Cursor::new(concat!(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ios_press_home"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
            "\n",
        ));
        let input = BufReader::new(first.chain(WaitForStart(Some(started_rx), next)));
        let (reader, writer) = io::pipe().unwrap();
        let mut reader = Some(reader);
        let mut calls = 0;
        let error = serve_stream(
            input,
            writer.try_clone().unwrap(),
            Some(writer.as_fd()),
            "test",
            &AtomicBool::new(false),
            None,
            |_, _, cancelled, _, _| {
                calls += 1;
                started_tx.send(()).unwrap();
                let deadline = Instant::now() + Duration::from_secs(2);
                while !cancelled.load(Ordering::Acquire) {
                    assert!(Instant::now() < deadline);
                    thread::yield_now();
                }
                drop(reader.take());
                Ok("suppressed".into())
            },
        )
        .unwrap_err();
        assert_eq!(calls, 1);
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn cancelled_uncertain_action_fences_only_its_platform() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let first = Cursor::new(concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"ios_press_home"}}"#,
            "\n",
        ));
        let next = Cursor::new(concat!(
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ios_press_home"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ios_get_device_info"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"android_press_home"}}"#,
            "\n",
        ));
        let input = BufReader::new(first.chain(WaitForStart(Some(started_rx), next)));
        let mut output = Vec::new();
        let mut calls = Vec::new();
        serve_stream(
            input,
            &mut output,
            None,
            "test",
            &AtomicBool::new(false),
            None,
            |command, deadline, cancelled, _, _| {
                calls.push(command.request()["method"].clone());
                if calls.len() == 1 {
                    started_tx.send(()).unwrap();
                    while !cancelled.load(Ordering::Acquire) {
                        assert!(Instant::now() < deadline);
                        thread::yield_now();
                    }
                    return Err(OperationFailure {
                        code: 1,
                        stop: None,
                        http_status: None,
                        mcp_failure: None,
                        received_reply: false,
                        uncertain: true,
                        message: "interrupted".into(),
                    });
                }
                Ok("ok".into())
            },
        )
        .unwrap();
        assert_eq!(
            calls,
            ["device.pressHome", "device.getInfo", "device.pressHome"]
        );
        let replies: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0]["id"], 2);
        assert!(
            replies[0]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("fenced")
        );
    }

    #[test]
    fn stalled_ping_and_queue_rejection_do_not_block_cancellation() {
        let queue = CallQueue::default();
        let call = json!({"name":"android_press_home"});
        let Dispatch::ToolCall(id, action) = prepare_call(json!(0), &call) else {
            unreachable!()
        };
        queue.enqueue(id, action).unwrap();
        let active = queue.next().unwrap();
        let mut input = String::new();
        let rejected = 256;
        for id in 1..=MAX_QUEUED_CALLS + rejected {
            input.push_str(&format!(
                "{}\n",
                json!({
                    "jsonrpc":"2.0", "id":id, "method":"tools/call", "params":call
                })
            ));
        }
        input.push_str(concat!(
            r#"{"jsonrpc":"2.0","id":"ping","method":"ping"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":0}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
            "\n",
        ));

        // Leave both replies unconsumed until the reader has processed the cancellations.
        thread::scope(|scope| {
            let (tx, rx) = mpsc::sync_channel(MAX_QUEUED_REPLIES);
            let (done, result) = mpsc::channel();
            let queue = &queue;
            scope.spawn(move || {
                let _ = done.send(read_messages(
                    input.as_bytes(),
                    &tx,
                    "test",
                    &AtomicBool::new(false),
                    queue,
                ));
            });
            result
                .recv_timeout(Duration::from_secs(2))
                .expect("stdin reader waited for a reply flush")
                .unwrap();
            assert!(active.cancelled.load(Ordering::Acquire));
            queue.close();
            assert_eq!(queue.next().unwrap().id, 2);
            let replies: Vec<_> = rx.try_iter().flat_map(|batch| batch.values).collect();
            assert_eq!(replies.len(), rejected + 1);
            for (index, reply) in replies[..rejected].iter().enumerate() {
                assert_eq!(reply["id"], MAX_QUEUED_CALLS + index + 1);
                assert_eq!(reply["error"]["code"], -32603);
            }
            assert_eq!(replies[rejected]["id"], "ping");
        });
    }

    #[test]
    fn cancellation_reaches_the_running_tool_and_removes_its_reply() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let first = Cursor::new(concat!(
            r#"{"jsonrpc":"2.0","id":"running","method":"tools/call","params":{"name":"ios_get_device_info"}}"#,
            "\n",
        ));
        let next = Cursor::new(concat!(
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"other"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"running"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":"live","method":"ping"}"#,
            "\n",
        ));
        let input = BufReader::new(first.chain(WaitForStart(Some(started_rx), next)));
        let mut output = Vec::new();
        serve_stream(
            input,
            &mut output,
            None,
            "1.0.1",
            &AtomicBool::new(false),
            None,
            |_, _, cancelled, _, _| {
                started_tx.send(()).unwrap();
                let deadline = Instant::now() + Duration::from_secs(2);
                while !cancelled.load(Ordering::Acquire) {
                    assert!(
                        Instant::now() < deadline,
                        "running tool did not see cancellation"
                    );
                    thread::yield_now();
                }
                Ok("late response".into())
            },
        )
        .unwrap();
        let replies: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            replies,
            [json!({"jsonrpc":"2.0","id":"live","result":{"_meta":{}}})]
        );
    }

    #[test]
    fn bounded_queue_distinguishes_rejections_from_cancelled_calls() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let calls = (1..=MAX_QUEUED_CALLS + 2)
            .map(|id| {
                let name = if id == 1 {
                    "android_get_device_info"
                } else {
                    "ios_get_device_info"
                };
                format!(
                    "{}\n",
                    json!({
                        "jsonrpc":"2.0", "id":id, "method":"tools/call", "params":{"name":name}
                    })
                )
            })
            .collect::<Vec<_>>();
        // Repeat the running id, then fill the queue and overflow it by one.
        let mut queued = calls.concat();
        for id in [2, 1] {
            queued.push_str(&format!(
                "{}\n",
                json!({
                    "jsonrpc":"2.0", "method":"notifications/cancelled", "params":{"requestId":id}
                })
            ));
        }
        let input = BufReader::new(
            Cursor::new(&calls[0]).chain(WaitForStart(Some(started_rx), Cursor::new(queued))),
        );
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let session = Session::open(&path, "mcp", "test", Instant::now()).unwrap();
        let mut attempts = 0;
        let mut output = Vec::new();
        serve_stream(
            input,
            &mut output,
            None,
            "1.0.1",
            &AtomicBool::new(false),
            Some(session.clone()),
            |command, _, cancelled, _, _| {
                attempts += 1;
                if matches!(command.platform(), Platform::Android) {
                    started_tx.send(()).unwrap();
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while !cancelled.load(Ordering::Acquire) {
                        assert!(
                            Instant::now() < deadline,
                            "running tool did not see cancellation"
                        );
                        thread::yield_now();
                    }
                }
                Ok("native output".into())
            },
        )
        .unwrap();
        let responses: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(attempts, MAX_QUEUED_CALLS);
        assert_eq!(responses.len(), MAX_QUEUED_CALLS + 1);
        assert_eq!(responses[0]["id"], 1);
        assert_eq!(responses[0]["error"]["code"], -32603);
        assert_eq!(
            responses[0]["error"]["message"],
            "An MCP request with this id is already pending"
        );
        assert_eq!(responses[1]["id"], MAX_QUEUED_CALLS + 2);
        assert_eq!(responses[1]["error"]["code"], -32603);
        assert_eq!(responses[1]["error"]["message"], "MCP tool queue is full");
        assert!(
            responses[2..]
                .iter()
                .all(|response| response["id"] != 1 && response["id"] != 2)
        );
        assert!(session.close());
        let contents = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let invocations: HashMap<_, _> = contents
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|event| event["stage"] == "invocation")
            .map(|event| {
                (
                    event["invocationSequence"].as_u64().unwrap() as usize,
                    event,
                )
            })
            .collect();
        assert_eq!(invocations.len(), MAX_QUEUED_CALLS + 3);
        for sequence in [2, MAX_QUEUED_CALLS + 3] {
            assert_eq!(invocations[&sequence]["outcome"], "thrown");
        }
        for sequence in [1, 3] {
            assert_eq!(invocations[&sequence]["outcome"], "cancelled");
        }
    }

    struct WaitForStart<R>(Option<std::sync::mpsc::Receiver<()>>, R);

    impl<R: Read> Read for WaitForStart<R> {
        fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
            if let Some(started) = self.0.take() {
                started.recv_timeout(Duration::from_secs(2)).unwrap();
            }
            self.1.read(data)
        }
    }

    #[test]
    fn eof_finishes_without_emitting_a_reply() {
        assert!(run("", |_, _| panic!("EOF must not query a device")).is_empty());
    }
}
