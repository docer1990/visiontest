use anyhow::Result;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use visiontest::host_cli::ReadCommand;
use visiontest::host_reads::{ReadFailure, execute_read};
use visiontest::read_operations::Platform;

const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_QUEUED_CALLS: usize = 8;

pub fn serve(version: &str, interrupted: &AtomicBool) -> Result<()> {
    // SAFETY: the process owns stdin and duplicates it before borrowing its stream.
    let stdin = unsafe { BorrowedFd::borrow_raw(libc::STDIN_FILENO) }.try_clone_to_owned()?;
    let input = BufReader::new(InterruptibleInput {
        input: File::from(stdin),
        interrupted,
    });
    let cwd = std::env::current_dir()?;
    serve_stream(
        input,
        io::stdout(),
        version,
        interrupted,
        |command, deadline, cancelled| execute_read(command, &cwd, deadline, cancelled),
    )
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

type Pending = Mutex<HashMap<String, Arc<AtomicBool>>>;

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

fn serve_stream(
    input: impl BufRead,
    output: impl Write + Send,
    version: &str,
    interrupted: &AtomicBool,
    mut execute: impl FnMut(ReadCommand, Instant, &AtomicBool) -> Result<String, ReadFailure> + Send,
) -> Result<()> {
    let output = Mutex::new(output);
    let pending = Pending::default();
    let (queue, jobs) = sync_channel::<Job>(MAX_QUEUED_CALLS);
    thread::scope(|scope| {
        let worker = scope.spawn(|| {
            for job in jobs {
                let Job {
                    id,
                    call,
                    cancelled,
                } = job;
                let reply =
                    if cancelled.load(Ordering::Acquire) || interrupted.load(Ordering::Acquire) {
                        None
                    } else {
                        Some(call.run(&mut execute, &cancelled))
                    };
                let send = {
                    let mut pending = pending.lock().unwrap();
                    pending.remove(&id.to_string());
                    !cancelled.load(Ordering::Acquire) && !interrupted.load(Ordering::Acquire)
                };
                if send
                    && let Some(reply) = reply
                    && let Err(error) = write_reply(&output, &success(&id, reply))
                {
                    interrupted.store(true, Ordering::Release);
                    return Err(error);
                }
            }
            Ok(())
        });
        let reading = read_messages(input, &output, version, interrupted, &pending, &queue);
        if reading.is_err() {
            interrupted.store(true, Ordering::Release);
        }
        drop(queue);
        while !worker.is_finished() {
            if interrupted.load(Ordering::Acquire) {
                for cancelled in pending.lock().unwrap().values() {
                    cancelled.store(true, Ordering::Release);
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        let writing = worker
            .join()
            .map_err(|_| anyhow::anyhow!("MCP worker panicked"))?;
        reading.and(writing)
    })
}

fn read_messages(
    mut input: impl BufRead,
    output: &Mutex<impl Write>,
    version: &str,
    interrupted: &AtomicBool,
    pending: &Pending,
    queue: &SyncSender<Job>,
) -> Result<()> {
    let mut line = Vec::new();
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
        } else {
            match serde_json::from_slice::<Value>(&line) {
                Ok(request) => handle_message(request, version),
                Err(_) => Some(Dispatch::Reply(failure(Value::Null, -32700, "Parse error"))),
            }
        };
        match dispatch {
            Some(Dispatch::Reply(reply)) => write_reply(output, &reply)?,
            Some(Dispatch::Cancel(id)) => {
                if let Some(cancelled) = pending.lock().unwrap().get(&id.to_string()) {
                    cancelled.store(true, Ordering::Release);
                }
            }
            Some(Dispatch::ToolCall(id, call)) => {
                if let Err(message) = enqueue(id.clone(), call, pending, queue) {
                    write_reply(output, &failure(id, -32603, message))?;
                }
            }
            None => (),
        }
        if oversized {
            break;
        }
    }
    Ok(())
}

fn enqueue(
    id: Value,
    call: PreparedCall,
    pending: &Pending,
    queue: &SyncSender<Job>,
) -> Result<(), &'static str> {
    let key = id.to_string();
    let mut pending = pending.lock().unwrap();
    if pending.contains_key(&key) {
        return Err("An MCP request with this id is already pending");
    }
    let cancelled = Arc::new(AtomicBool::new(false));
    pending.insert(key.clone(), Arc::clone(&cancelled));
    if let Err(error) = queue.try_send(Job {
        id,
        call,
        cancelled,
    }) {
        pending.remove(&key);
        return Err(match error {
            TrySendError::Full(_) => "MCP tool queue is full",
            TrySendError::Disconnected(_) => "MCP tool worker stopped",
        });
    }
    Ok(())
}

fn write_reply(output: &Mutex<impl Write>, reply: &Value) -> Result<()> {
    let mut output = output.lock().unwrap();
    serde_json::to_writer(&mut *output, reply)?;
    output.write_all(b"\n")?;
    output.flush()?;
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
    command: ReadCommand,
    name: &'static str,
    timeout_ms: u64,
    deadline: Instant,
}

impl PreparedCall {
    fn run(
        self,
        execute: &mut impl FnMut(ReadCommand, Instant, &AtomicBool) -> Result<String, ReadFailure>,
        cancelled: &AtomicBool,
    ) -> Value {
        let timeout = || {
            format!(
                "Operation timed out: Tool '{}' timed out after {}ms [Code: ERR_TIMEOUT]",
                self.name, self.timeout_ms
            )
        };
        let text = if Instant::now() >= self.deadline {
            timeout()
        } else {
            match execute(self.command, self.deadline, cancelled) {
                Ok(text) => text,
                Err(_) if Instant::now() >= self.deadline => timeout(),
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
    let command = if tool.screenshot {
        let output = match arguments.and_then(|arguments| arguments.get("outputPath")) {
            Some(Value::String(path)) if path.contains('\0') => {
                return Dispatch::Reply(success(
                    &id,
                    invalid_argument("Invalid screenshot output path"),
                ));
            }
            Some(Value::String(path)) => Some(path.clone()),
            Some(_) => {
                return Dispatch::Reply(success(
                    &id,
                    invalid_argument("Parameter 'outputPath' must be a string"),
                ));
            }
            None => None,
        };
        ReadCommand::Screenshot {
            platform: tool.platform,
            output,
        }
    } else {
        ReadCommand::DeviceInfo {
            platform: tool.platform,
            json: false,
        }
    };
    let timeout_ms = if tool.screenshot { 30_000 } else { 10_000 };
    Dispatch::ToolCall(
        id,
        PreparedCall {
            command,
            name: tool.name,
            timeout_ms,
            deadline: Instant::now() + Duration::from_millis(timeout_ms),
        },
    )
}

fn invalid_argument(message: &str) -> Value {
    text_result(&format!(
        "Invalid argument: {message} [Code: ERR_INVALID_ARG]"
    ))
}

fn text_result(text: &str) -> Value {
    json!({"content":[{"type":"text", "text":text}], "isError":false, "_meta":{}})
}

struct Tool {
    name: &'static str,
    platform: Platform,
    screenshot: bool,
    description: &'static str,
}

impl Tool {
    fn schema(&self) -> Value {
        let description = if self.screenshot {
            format!(
                "{}\n\nOPTIONAL PARAMETERS:\n- outputPath: Absolute or relative path where the PNG will be written.\n  Relative paths resolve against the MCP server's working directory (typically the\n  user's current project). If the file already exists it will be overwritten.\n  Missing parent directories are created automatically.\n  If omitted, saves to ./screenshots/{}_<yyyyMMdd_HHmmss>.png relative to\n  the server's working directory (i.e. the current project, not the visiontest install dir).\n\nReturns the absolute path of the saved PNG.",
                self.description, self.name
            )
        } else {
            self.description.to_owned()
        };
        json!({
            "name": self.name, "description": description,
            "inputSchema": {"properties": {}, "type":"object"}
        })
    }
}

const TOOLS: [Tool; 4] = [
    Tool {
        name: "android_get_device_info",
        platform: Platform::Android,
        screenshot: false,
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
        screenshot: true,
        description: concat!(
            "Captures a screenshot of the current Android device display and saves it as a PNG file on the host.\n",
            "The automation server must be running first (use start_automation_server)."
        ),
    },
    Tool {
        name: "ios_get_device_info",
        platform: Platform::Ios,
        screenshot: false,
        description: concat!(
            "Gets device information from the iOS simulator via the automation server.\n",
            "The iOS automation server must be running first (use ios_start_automation_server).\n\n",
            "RETURNS:\n- Display size (width x height in pixels)\n- Display rotation\n- iOS version\n- Device model"
        ),
    },
    Tool {
        name: "ios_screenshot",
        platform: Platform::Ios,
        screenshot: true,
        description: concat!(
            "Captures a screenshot of the current iOS simulator display and saves it as a PNG file on the host.\n",
            "The iOS automation server must be running first (use ios_start_automation_server)."
        ),
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn run(
        input: &str,
        mut execute: impl FnMut(ReadCommand, Instant) -> Result<String, ReadFailure> + Send,
    ) -> Vec<Value> {
        let mut output = Vec::new();
        serve_stream(
            Cursor::new(input),
            &mut output,
            "1.0.1",
            &AtomicBool::new(false),
            |command, deadline, _| execute(command, deadline),
        )
        .unwrap();
        String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn handshake_and_tool_discovery_match_kotlin_for_the_read_tools() {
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
                "ios_screenshot"
            ]
        );
        assert!(
            tools
                .iter()
                .all(|tool| tool["inputSchema"] == json!({"properties": {}, "type":"object"}))
        );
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
            ReadCommand::DeviceInfo {
                platform: Platform::Android,
                json: false
            }
        ));
        assert!(
            matches!(&calls[1], ReadCommand::Screenshot { platform: Platform::Ios, output: Some(path) } if path == "artifacts/frame.png")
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
                Err(ReadFailure { code: 3, http_status: None, message: "iOS automation server is not running. Use 'ios_start_automation_server' first.".into() })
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
            "1.0.1",
            &AtomicBool::new(false),
            |_, _, cancelled| {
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
    fn bounded_queue_rejects_excess_calls_and_skips_a_cancelled_waiting_call() {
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
        let mut queued = calls[1..].concat();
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
        let mut attempts = 0;
        let mut output = Vec::new();
        serve_stream(
            input,
            &mut output,
            "1.0.1",
            &AtomicBool::new(false),
            |command, _, cancelled| {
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
        assert_eq!(responses.len(), MAX_QUEUED_CALLS);
        assert_eq!(responses[0]["id"], MAX_QUEUED_CALLS + 2);
        assert_eq!(responses[0]["error"]["message"], "MCP tool queue is full");
        assert!(
            responses
                .iter()
                .all(|response| response["id"] != 1 && response["id"] != 2)
        );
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
