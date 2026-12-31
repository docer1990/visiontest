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
            Err(OperationFailure {
                code: 3,
                stop: None,
                http_status: None,
                mcp_failure: None,
                received_reply: false,
                uncertain: false,
                message:
                    "iOS automation server is not running. Use 'ios_start_automation_server' first."
                        .into(),
            })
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
