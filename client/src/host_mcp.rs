use anyhow::Result;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use visiontest::host_cli::ReadCommand;
use visiontest::host_reads::{ReadFailure, execute_read};
use visiontest::read_operations::Platform;

const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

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
        io::stdout().lock(),
        version,
        interrupted,
        |command, deadline| execute_read(command, &cwd, deadline, interrupted),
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

fn serve_stream(
    mut input: impl BufRead,
    mut output: impl Write,
    version: &str,
    interrupted: &AtomicBool,
    mut execute: impl FnMut(ReadCommand, Instant) -> Result<String, ReadFailure>,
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
        let response = if oversized {
            Some(failure(
                Value::Null,
                -32700,
                "MCP message exceeds line limit",
            ))
        } else {
            match serde_json::from_slice::<Value>(&line) {
                Ok(request) => handle_message(request, version, &mut execute),
                Err(_) => Some(failure(Value::Null, -32700, "Parse error")),
            }
        };
        if let Some(response) = response {
            serde_json::to_writer(&mut output, &response)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
        if oversized {
            break;
        }
    }
    Ok(())
}

fn handle_message(
    request: Value,
    version: &str,
    execute: &mut impl FnMut(ReadCommand, Instant) -> Result<String, ReadFailure>,
) -> Option<Value> {
    let method = request["method"].as_str();
    let id = request
        .get("id")
        .filter(|id| id.is_string() || id.is_number());
    if request["jsonrpc"] != "2.0" || method.is_none() {
        return Some(failure(
            id.cloned().unwrap_or(Value::Null),
            -32600,
            "Invalid Request",
        ));
    }
    if request.get("id").is_some() && id.is_none() {
        return Some(failure(Value::Null, -32600, "Invalid Request"));
    }
    let id = id?;
    let params = &request["params"];
    let result = match method? {
        "initialize" => {
            if params["protocolVersion"].as_str().is_none()
                || !params["capabilities"].is_object()
                || params["clientInfo"]["name"].as_str().is_none()
                || params["clientInfo"]["version"].as_str().is_none()
            {
                return Some(failure(id.clone(), -32602, "Invalid initialize parameters"));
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
        "tools/call" => match call_tool(params, execute) {
            Ok(result) => result,
            Err(error) => return Some(failure(id.clone(), -32603, &error)),
        },
        method => {
            return Some(failure(
                id.clone(),
                -32601,
                &format!("Server does not support {method}"),
            ));
        }
    };
    Some(json!({"jsonrpc":"2.0", "id": id, "result": result}))
}

fn failure(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "error":{"code":code, "message":message, "data":{}}})
}

fn call_tool(
    params: &Value,
    execute: &mut impl FnMut(ReadCommand, Instant) -> Result<String, ReadFailure>,
) -> Result<Value, String> {
    let name = params["name"].as_str().ok_or(
        "Field 'name' is required for type with serial name 'io.modelcontextprotocol.kotlin.sdk.CallToolRequest', but it was missing"
    )?;
    let arguments = params.get("arguments");
    if let Some(value) = arguments.filter(|value| !value.is_object()) {
        let kind = match value {
            Value::Null => "JsonNull",
            Value::Array(_) => "JsonArray",
            _ => "JsonLiteral",
        };
        return Err(format!(
            "Expected JsonObject, but had {kind} as the serialized body of kotlin.collections.LinkedHashMap at element: $.arguments\nJSON input: {value}"
        ));
    }
    let tool = TOOLS
        .iter()
        .find(|tool| tool.name == name)
        .ok_or_else(|| format!("Tool not found: {name}"))?;
    let command = if tool.screenshot {
        let output = match arguments.and_then(|arguments| arguments.get("outputPath")) {
            Some(Value::String(path)) if path.contains('\0') => {
                return Ok(invalid_argument("Invalid screenshot output path"));
            }
            Some(Value::String(path)) => Some(path.clone()),
            Some(_) => return Ok(invalid_argument("Parameter 'outputPath' must be a string")),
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
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let text = match execute(command, deadline) {
        Ok(text) => text,
        Err(_) if Instant::now() >= deadline => format!(
            "Operation timed out: Tool '{name}' timed out after {timeout_ms}ms [Code: ERR_TIMEOUT]"
        ),
        Err(error) => format!("Error: {} [Code: ERR_UNKNOWN]", error.message),
    };
    Ok(text_result(&text))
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
        execute: impl FnMut(ReadCommand, Instant) -> Result<String, ReadFailure>,
    ) -> Vec<Value> {
        let mut output = Vec::new();
        serve_stream(
            Cursor::new(input),
            &mut output,
            "1.0.1",
            &AtomicBool::new(false),
            execute,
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
                Err(ReadFailure { code: 3, message: "iOS automation server is not running. Use 'ios_start_automation_server' first.".into() })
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
    fn eof_finishes_without_emitting_a_reply() {
        assert!(run("", |_, _| panic!("EOF must not query a device")).is_empty());
    }
}
