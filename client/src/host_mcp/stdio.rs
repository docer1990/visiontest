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
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Cursor;
    use visiontest::read_operations::Platform;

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
