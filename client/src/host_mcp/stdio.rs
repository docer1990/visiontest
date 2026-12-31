use super::calls::prepare_call;
use super::catalog::{TOOLS, Tool};
use super::queue::{CallQueue, Job, MAX_QUEUED_CALLS};
use super::{Dispatch, failure, success};
use crate::host_daemon::Fences;
use anyhow::Result;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::FileTypeExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use visiontest::actions::has_reserved_number_key;
use visiontest::host_cli::HostCommand;
use visiontest::host_operations::{OperationFailure, execute_operation_if};
use visiontest::trace::{DIAGNOSTIC, Session, Span};

const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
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
    let queue = &CallQueue::new(trace);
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
                    let reply = success(&job.id, job.call.queue_timeout_result());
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

#[cfg(test)]
mod tests;
