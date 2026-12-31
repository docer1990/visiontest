use super::*;
use visiontest::trace::Session;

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
        let Dispatch::Reply(reply) = prepare_call(json!(1), &json!({"name":name,"arguments":args}))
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
fn queued_action_keeps_its_execution_budget_but_expires_in_queue() {
    let prepare = || {
        let Dispatch::ToolCall(_, call) = prepare_call(json!(1), &json!({"name":"ios_press_home"}))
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
