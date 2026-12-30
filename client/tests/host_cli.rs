use visiontest::host_cli::{HostCommand, parse_command};

fn parse(arguments: &[&str]) -> Result<HostCommand, String> {
    parse_command(
        &arguments
            .iter()
            .map(|arg| (*arg).into())
            .collect::<Vec<_>>(),
    )
    .map_err(|error| error.message)
}

#[test]
fn command_options_are_validated_before_preparing_backend_work() {
    for (arguments, expected) in [
        (&["get_device_info"][..], "missing option --platform"),
        (
            &["get_device_info", "-p", "windows"],
            "invalid value for -p: invalid choice: windows. (choose from android, ios)",
        ),
        (
            &["get_device_info", "-p", "android", "--bad"],
            "no such option --bad",
        ),
        (
            &["screenshot", "-p", "ios", "--output"],
            "option --output requires a value",
        ),
        (
            &["screenshot", "-p", "ios", "--json"],
            "no such option --json",
        ),
    ] {
        assert_eq!(parse(arguments).unwrap_err(), expected);
    }
}

#[test]
fn command_preparation_carries_platform_and_presentation_options() {
    assert!(matches!(
        parse(&["get_device_info", "--platform=android", "--json"]),
        Ok(HostCommand::DeviceInfo { json: true, .. })
    ));
    match parse(&["screenshot", "-p", "ios", "--output=./file name.png"]).unwrap() {
        HostCommand::Screenshot { output, .. } => {
            assert_eq!(output.as_deref(), Some("./file name.png"))
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn screenshot_destination_is_normalized_against_caller_directory() {
    let directory = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let command = parse(&[
        "screenshot",
        "-p",
        "ios",
        "--output",
        "ignored/../capture.png",
    ])
    .unwrap();
    let result = command
        .render(
            br#"{"result":{"success":true,"pngBase64":"YQ=="}}"#,
            &directory,
        )
        .unwrap();
    assert_eq!(
        result,
        format!(
            "Screenshot saved to {}",
            directory.join("capture.png").display()
        )
    );
    assert_eq!(std::fs::read(directory.join("capture.png")).unwrap(), b"a");
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn help_flags_are_recognized_only_outside_option_values() {
    let help = |args: &[&str]| {
        visiontest::host_cli::command_help(
            &args.iter().map(|arg| (*arg).into()).collect::<Vec<_>>(),
        )
    };
    assert!(help(&["screenshot", "-p", "ios", "--output", "--help"]).is_none());
    assert!(help(&["get_device_info", "--platform", "-h"]).is_none());
    assert!(help(&["screenshot", "--output", "-h", "--help"]).is_some());
    assert!(help(&["screenshot", "--output=-h", "--help"]).is_some());
}

#[test]
fn action_help_identifies_supported_platforms_and_default_app_scope() {
    for name in ["handle_alert", "dismiss_keyboard"] {
        let help = visiontest::host_cli::command_help(&[name.into(), "--help".into()]).unwrap();
        assert!(help.contains("--platform=ios") && !help.contains("android"));
        assert!(help.contains("active app"));
        assert_eq!(help.contains("SpringBoard"), name == "handle_alert");
    }
    for name in ["press_key", "press_back", "clear_text"] {
        let help = visiontest::host_cli::command_help(&[name.into(), "--help".into()]).unwrap();
        assert!(help.contains("--platform=android") && !help.contains("android|ios"));
    }
}

#[test]
fn element_commands_forward_only_native_parameters() {
    for name in ["find_element", "wait_for_element"] {
        let mut args = vec![
            name,
            "-p",
            "ios",
            "--text",
            "Go",
            "--text-contains=o",
            "--resource-id=submit",
            "--class-name=Button",
            "--content-description=Send",
            "--bundle-id=app",
            "--json",
        ];
        if name == "wait_for_element" {
            args.extend(["--timeout=30000", "--gone"]);
        }
        let command = parse(&args).unwrap();
        assert_eq!(
            command.request(),
            serde_json::json!({
                "jsonrpc":"2.0", "id":1, "method":"ui.findElement",
                "params":{"text":"Go", "textContains":"o", "resourceId":"submit",
                    "className":"Button", "contentDescription":"Send", "bundleId":"app"}
            })
        );
        assert!(!command.is_action());
    }
    let elements = parse(&[
        "get_interactive_elements",
        "-p",
        "ios",
        "--bundle-id",
        "app",
        "--include-disabled",
        "--json",
    ])
    .unwrap();
    assert_eq!(
        elements.request(),
        serde_json::json!({
            "jsonrpc":"2.0", "id":1, "method":"ui.getInteractiveElements",
            "params":{"includeDisabled":true, "bundleId":"app"}
        })
    );
    assert_eq!(
        parse(&["get_interactive_elements", "-p", "android"])
            .unwrap()
            .request()["params"],
        serde_json::json!({})
    );
}

#[test]
fn element_commands_reject_bad_selectors_scopes_and_timeout_before_dispatch() {
    for name in ["find_element", "wait_for_element"] {
        for args in [
            &["-p", "ios", "--bundle-id=app"][..],
            &["-p", "ios", "--text=x", "--class-name= "],
            &["-p", "ios", "--text=x", "--bundle-id= "],
            &["-p", "android", "--text=x", "--bundle-id=app"],
        ] {
            let error = parse(&[&[name][..], args].concat()).unwrap_err();
            assert!(
                error.contains("selector") || error.contains("--bundle-id"),
                "{error}"
            );
        }
    }
    for value in ["-1", "0", "30001", "xyz", "2147483648"] {
        let error = parse(&[
            "wait_for_element",
            "-p",
            "android",
            "--text=x",
            "--timeout",
            value,
        ])
        .unwrap_err();
        assert!(error.contains("timeout"), "{error}");
    }
    assert!(parse(&["find_element", "-p", "ios", "--text=x", "--gone"]).is_err());
    assert!(
        parse(&[
            "get_interactive_elements",
            "-p",
            "android",
            "--bundle-id=app"
        ])
        .is_err()
    );
    for name in ["find_element", "get_interactive_elements"] {
        let error = visiontest::host_cli::parse_flow_step(
            name,
            &[],
            visiontest::read_operations::Platform::Ios,
        )
        .unwrap_err();
        assert_eq!(error.message, format!("no such command {name}"));
    }
}

fn render(args: &[&str], body: &str) -> anyhow::Result<String> {
    parse(args)
        .unwrap()
        .render(body.as_bytes(), std::path::Path::new("."))
}

#[test]
fn inspection_preserves_raw_or_validates_unwrapped_native_results() {
    for name in ["find_element", "get_interactive_elements"] {
        let mut args = vec![name, "-p", "android"];
        if name == "find_element" {
            args.push("--text=x");
        }
        assert_eq!(
            render(&args, "  raw response  ").unwrap(),
            "  raw response  "
        );
        args.push("--json");
        let rpc = r#"{"id":1,"error":{"code":-32601,"message":"unknown","data":[1]}}"#;
        assert_eq!(
            render(&args, rpc).unwrap(),
            r#"{"error":{"code":-32601,"data":[1],"message":"unknown"}}"#
        );
        assert!(render(&args, r#"{"error":{"code":"1","message":"bad"}}"#).is_err());
    }
    let find = ["find_element", "-p", "android", "--text=x", "--json"];
    assert_eq!(
        render(
            &find,
            r#"{"result":{"found":false,"error":"returned","extra":3}}"#
        )
        .unwrap(),
        r#"{"error":"returned","extra":3,"found":false}"#
    );
    for invalid in [
        r#"{"found":"true"}"#,
        r#"{"found":true,"text":null}"#,
        r#"{"found":false,"isClickable":1}"#,
        r#"{"found":true,"error":false}"#,
    ] {
        assert!(render(&find, &format!(r#"{{"result":{invalid}}}"#)).is_err());
    }
    let elements = ["get_interactive_elements", "-p", "ios", "--json"];
    for invalid in [
        r#"{"success":true,"count":2147483648,"elements":[]}"#,
        r#"{"success":true,"count":1,"elements":[{"value":2}]}"#,
        r#"{"success":false,"count":1,"elements":[null]}"#,
        r#"{"success":true,"count":1,"elements":[{"centerX":0.5}]}"#,
    ] {
        assert!(render(&elements, &format!(r#"{{"result":{invalid}}}"#)).is_err());
    }
    assert_eq!(
        render(
            &elements,
            r#"{"result":{"success":false,"count":0,"elements":[],"error":"returned"}}"#
        )
        .unwrap(),
        r#"{"count":0,"elements":[],"error":"returned","success":false}"#
    );
}

#[test]
fn inspection_rejects_reserved_number_keys_only_when_decoding_responses() {
    let elements = ["get_interactive_elements", "-p", "ios", "--json"];
    let compact = ["get_interactive_elements", "-p", "ios", "--compact"];
    let find = ["find_element", "-p", "android", "--text=x", "--json"];
    let wait = ["wait_for_element", "-p", "android", "--text=x", "--gone"];
    let rpc_error = r#"{"error":{"code":{"$serde_json::private::Number":"1"},"message":"bad"}}"#;
    for (args, raw) in [
        (
            &elements[..],
            r#"{"result":{"success":true,"count":{"$serde_json::private::Number":"1"},"elements":[]}}"#,
        ),
        (
            &compact,
            r#"{"result":{"success":true,"count":1,"elements":[{"centerX":{"\u0024serde_json::private::Number":"1"}}]}}"#,
        ),
        (&find, rpc_error),
        (
            &wait,
            r#"{"result":{"found":false,"extra":{"\u0024serde_json::private::Number":"1"}}}"#,
        ),
    ] {
        assert!(render(args, raw).is_err(), "{raw}");
    }
    assert_eq!(render(&find[..4], rpc_error).unwrap(), rpc_error);
    assert_eq!(
        render(
            &find,
            r#"{"result":{"found":true,"text":"$serde_json::private::Number"}}"#
        )
        .unwrap(),
        r#"{"found":true,"text":"$serde_json::private::Number"}"#
    );
}

#[test]
fn malformed_wait_found_diagnostic_limits_the_response_at_a_utf8_boundary() {
    let wait = ["wait_for_element", "-p", "android", "--text=x"];
    let prefix = "findElement response has no boolean 'found' field: ";
    let short = r#"{"result":{"found":"yes"}}"#;
    assert_eq!(
        render(&wait, short).unwrap_err().to_string(),
        format!("{prefix}{short}")
    );
    let mut excerpt = String::from(r#"{"result":{"found":null,"text":""#);
    excerpt.push_str(&"a".repeat(4095 - excerpt.len()));
    let long = format!("{excerpt}🙂tail\"}}}}");
    let error = render(&wait, &long).unwrap_err().to_string();
    assert_eq!(error, format!("{prefix}{excerpt}…"));
}

#[test]
fn compact_options_are_host_only_and_require_valid_region_and_type() {
    let get = ["get_interactive_elements", "-p", "android"];
    for invalid in [
        &["--include-bounds"][..],
        &["--type=Button"],
        &["--region=0,0,1,1"],
        &["--compact", "--type= "],
        &["--compact", "--region=1,2,3"],
        &["--compact", "--region=1,-1,2,3"],
        &["--compact", "--region=1,2,3,0"],
        &["--compact", "--region=2147483647,0,1,1"],
        &["--compact", "--region=0,1,1,2147483647"],
    ] {
        assert!(parse(&[&get[..], invalid].concat()).is_err());
    }
    let args = [
        &get[..],
        &[
            "--compact",
            "--include-bounds",
            "--region=0, 0,10,10",
            "--type=Button",
        ],
    ]
    .concat();
    assert_eq!(
        parse(&args).unwrap().request()["params"],
        serde_json::json!({})
    );
    let response = r#"{"result":{"success":true,"count":3,"elements":[
        {"text":"Save","resourceId":"save","className":"Button","centerX":0,"centerY":9,
        "bounds":"[0,0]","isEnabled":false,"isClickable":true,"isCheckable":false,"isLongClickable":false,"isScrollable":true},
        {"resourceId":"save","className":"Button","centerX":10,"centerY":0},
        {"resourceId":"save","className":"Other","centerX":5,"centerY":5}
    ]}}"#;
    let value: serde_json::Value = serde_json::from_str(&render(&args, response).unwrap()).unwrap();
    assert_eq!(
        value,
        serde_json::json!({"success":true,"format":"compact-v1","count":1,"observedCount":3,
        "elements":[{"selector":{"resourceId":"save"},"selectorMatches":3,"type":"Button","centerX":0,
        "centerY":9,"bounds":"[0,0]","label":"Save","enabled":false,"clickable":true,
        "checkable":false,"longClickable":false,"scrollable":true}]})
    );
}

#[test]
fn compact_checks_excluded_entries_and_preserves_returned_failures() {
    let args = [
        "get_interactive_elements",
        "-p",
        "ios",
        "--compact",
        "--json",
        "--type=Button",
        "--region=0,0,1,1",
    ];
    for element in [
        r#"{"centerX":1}"#,
        r#"{"centerX":1,"centerY":2,"value":null}"#,
    ] {
        assert!(
            render(
                &args,
                &format!(r#"{{"result":{{"success":true,"count":1,"elements":[{element}]}}}}"#)
            )
            .is_err()
        );
    }
    for failure in [
        r#"{"error":{"code":-1,"message":"failed"}}"#,
        r#"{"result":{"count":0,"elements":[],"error":"failed","success":false}}"#,
    ] {
        let v: serde_json::Value = serde_json::from_str(&render(&args, failure).unwrap()).unwrap();
        assert!(v.get("error").is_some());
        assert!(v.get("format").is_none());
    }
}

#[test]
fn ios_compact_matches_identifier_label_or_value_once_per_element() {
    let args = ["get_interactive_elements", "-p", "ios", "--compact"];
    let result = render(
        &args,
        r#"{"result":{"success":true,"count":4,"elements":[
        {"resourceId":"A","contentDescription":"A","text":"A","value":"A"},
        {"text":"B","contentDescription":"A","value":"C"},
        {"text":"C","resourceId":"","value":"C"},
        {"bounds":"","text":""}
    ]}}"#,
    )
    .unwrap();
    let value: serde_json::Value = serde_json::from_str(&result).unwrap();
    assert_eq!(
        value["elements"],
        serde_json::json!([
            {"selector":{"resourceId":"A"},"selectorMatches":2,"label":"A"},
            {"selector":{"contentDescription":"A"},"selectorMatches":2,"label":"B","contentDescription":"A","value":"C"},
            {"selector":{"text":"C"},"selectorMatches":2,"label":"C"},
            {"selector":null}
        ])
    );
}

#[test]
fn wait_reports_the_matching_condition_and_validates_final_results() {
    for (gone, condition) in [(true, "gone"), (false, "appeared")] {
        let mut args = vec!["wait_for_element", "-p", "ios", "--text=x"];
        if gone {
            args.push("--gone");
        }
        let response =
            serde_json::json!({"result":{"found":!gone, "error":"returned", "extra":42}})
                .to_string();
        assert_eq!(
            render(&args, &response).unwrap(),
            format!("Element {condition}.")
        );
        let invalid = serde_json::json!({"result":{"found":!gone, "value":3}}).to_string();
        assert!(render(&args, &invalid).is_err());
        args.push("--json");
        let value: serde_json::Value =
            serde_json::from_str(&render(&args, &response).unwrap()).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"found":!gone,"error":"returned","extra":42,
            "condition":condition,"satisfied":true})
        );
    }
}

#[test]
fn gone_never_accepts_a_missing_or_malformed_found_flag_or_an_rpc_error() {
    let args = ["wait_for_element", "-p", "android", "--text=x", "--gone"];
    for invalid in [
        "bad",
        "{}",
        r#"{"result":{}}"#,
        r#"{"result":{"found":"false"}}"#,
        r#"{"error":{"code":-1,"message":"offline"}}"#,
        r#"{"result":{"found":false},"error":{}}"#,
    ] {
        assert!(render(&args, invalid).is_err(), "{invalid}");
    }
}

#[test]
fn element_help_is_local_and_distinguishes_option_values() {
    for (name, values) in [
        (
            "find_element",
            &[
                "--text",
                "--text-contains",
                "--resource-id",
                "--class-name",
                "--content-description",
            ][..],
        ),
        ("get_interactive_elements", &["--type", "--region"]),
        ("wait_for_element", &["--text", "--timeout"]),
    ] {
        let help = visiontest::host_cli::command_help(&[name.into(), "--help".into()]).unwrap();
        assert!(help.contains("--platform") && help.contains("--json"));
        for option in values.iter().chain(["--bundle-id"].iter()) {
            assert!(help.contains(option));
            assert!(
                visiontest::host_cli::command_help(&[name.into(), (*option).into(), "-h".into()])
                    .is_none()
            );
        }
    }
}

#[test]
fn element_actions_build_one_native_request_for_each_target() {
    use serde_json::json;
    for platform in ["android", "ios"] {
        for (args, method, params) in [
            (
                &["tap_on_element", "--text=Save"][..],
                "ui.tapOnElement",
                json!({"text":"Save","timeoutMs":10000}),
            ),
            (
                &["long_press", "--x", "0", "--y=2147483647"],
                "ui.longPress",
                json!({"x":0,"y":2147483647}),
            ),
            (
                &["double_tap", "--class-name=Button", "--timeout=30000"],
                "ui.doubleTap",
                json!({"className":"Button","timeoutMs":30000}),
            ),
            (&["input_text", ""], "ui.inputText", json!({"text":""})),
            (
                &[
                    "input_text",
                    " New ",
                    "--target-text=Old",
                    "--target-text-contains=o",
                    "--target-resource-id=id",
                    "--target-class-name=Field",
                    "--target-content-description=Name",
                    "--timeout=1",
                ],
                "ui.inputText",
                json!({"text":" New ","targetText":"Old","targetTextContains":"o","targetResourceId":"id","targetClassName":"Field","targetContentDescription":"Name","timeoutMs":1}),
            ),
            (
                &["swipe_on_element", "left", "--resource-id=card"],
                "ui.swipeOnElement",
                json!({"direction":"left","speed":"normal","resourceId":"card"}),
            ),
        ] {
            let cmd = parse(&[args, &["-p", platform, "--json"]].concat()).unwrap();
            assert!(cmd.is_action());
            assert_eq!(
                cmd.request(),
                json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
            );
        }
    }
    for (args, params) in [
        (
            &[
                "tap_on_element",
                "--text-contains=Go",
                "--content-description=Save",
            ][..],
            json!({"textContains":"Go","contentDescription":"Save","timeoutMs":10000}),
        ),
        (
            &["long_press", "--text=Go"],
            json!({"text":"Go","timeoutMs":10000}),
        ),
        (
            &["double_tap", "--resource-id=go"],
            json!({"resourceId":"go","timeoutMs":10000}),
        ),
        (
            &["input_text", "--target-text=Name", "--", "--help"],
            json!({"text":"--help","targetText":"Name","timeoutMs":10000}),
        ),
        (&["input_text", ""], json!({"text":""})),
        (
            &["swipe_on_element", "right", "--text=Go", "--speed=fast"],
            json!({"text":"Go","direction":"right","speed":"fast"}),
        ),
    ] {
        let mut expected = params;
        expected["bundleId"] = json!("app");
        let args = [&args[..1], &["-p", "ios", "--bundle-id=app"], &args[1..]].concat();
        assert_eq!(parse(&args).unwrap().request()["params"], expected);
    }
}

#[test]
fn element_actions_reject_invalid_targets_before_dispatch() {
    for name in [
        "tap_on_element",
        "long_press",
        "double_tap",
        "swipe_on_element",
        "input_text",
    ] {
        let valid = match name {
            "input_text" => vec![name, "abc", "--target-text=Go"],
            "swipe_on_element" => vec![name, "up", "--text=Go"],
            _ => vec![name, "--text=Go"],
        };
        for invalid in [
            &["-p", "android", "--bundle-id=app"][..],
            &["-p", "ios", "--bundle-id= "],
            &["-p", "ios", "--timeout=30001"],
            &["-p", "android", "--timeout=0"],
            &["-p", "android", "--timeout=1.5"],
        ] {
            let error = parse(&[&valid, invalid].concat()).unwrap_err();
            assert!(
                error.contains("bundle-id") || error.contains("timeout"),
                "{name}: {error}"
            );
        }
    }
    for name in ["long_press", "double_tap"] {
        for (args, expected) in [
            (&[][..], "exactly one target"),
            (&["--x=1"], "Both x and y"),
            (&["--x=0", "--y=-1"], "nonnegative"),
            (&["--x=0", "--y=2147483648"], "integer"),
            (&["--x=0", "--y=1", "--text=Go"], "exactly one target"),
            (
                &["--x=0", "--y=1", "--timeout=1"],
                "only valid with selectors",
            ),
            (
                &["--x=0", "--y=1", "--bundle-id=app"],
                "only valid with selectors",
            ),
            (&["--text= "], "blank"),
        ] {
            let error = parse(&[&[name, "-p", "ios"][..], args].concat()).unwrap_err();
            assert!(error.contains(expected), "{name}: {error}");
        }
    }
    for args in [
        &["tap_on_element", "--bundle-id=app"][..],
        &["tap_on_element", "--text=x", "--class-name= "],
        &["swipe_on_element", "left", "--bundle-id=app"],
        &["swipe_on_element", "UP", "--text=Go"],
        &["swipe_on_element", "left", "--speed=FAST", "--text=Go"],
        &["swipe_on_element", "left", "--timeout=10", "--text=Go"],
        &["input_text", "hi", "--timeout=1"],
        &["input_text", "hi", "--target-text= "],
        &["input_text", "hi", "--text=Go"],
        &["input_text", "hi", "--x=1", "--y=2"],
        &["input_text", "--target-resource-id=go"],
        &["input_text", "hello", "extra"],
    ] {
        let error = parse(&[args, &["-p", "ios"]].concat()).unwrap_err();
        assert!(!error.contains("no such command"), "{error}");
    }
}

#[test]
fn element_action_help_respects_selector_values_and_literal_input() {
    use visiontest::host_cli::command_help;
    for name in [
        "tap_on_element",
        "input_text",
        "long_press",
        "double_tap",
        "swipe_on_element",
    ] {
        let help = command_help(&[name.into(), "--help".into()]).unwrap();
        assert!(help.starts_with(&format!("Usage: visiontest {name} [<options>]")));
        assert!(
            help.contains("--bundle-id")
                && help.contains("--json")
                && help.contains("--platform=(android|ios)")
        );
        assert_eq!(help.contains("--target-text"), name == "input_text");
        assert_eq!(
            help.contains("--x="),
            matches!(name, "long_press" | "double_tap")
        );
        assert_eq!(help.contains("--speed="), name == "swipe_on_element");
        assert_eq!(help.contains("--timeout="), name != "swipe_on_element");
        let selector = if name == "input_text" {
            "--target-text"
        } else {
            "--text"
        };
        assert!(command_help(&[name.into(), selector.into(), "--help".into()]).is_none());
    }
    assert!(command_help(&["input_text".into(), "--".into(), "--help".into()]).is_none());
}

#[test]
fn element_tap_text_requires_confirmed_success_but_json_preserves_returned_failures() {
    let args = ["tap_on_element", "-p", "ios", "--text=Go"];
    let success = r#" {"jsonrpc":"2.0","id":1,"result":{"success":true,"extra":42}}"#;
    assert_eq!(render(&args, success).unwrap(), success);
    for (field, message, result) in [
        (
            r#""result":{"success":false,"error":"blocked","extra":42}"#,
            "blocked",
            r#"{"error":"blocked","extra":42,"success":false}"#,
        ),
        (
            r#""error":{"code":-32601,"message":"missing","data":1}"#,
            "missing",
            r#"{"error":{"code":-32601,"data":1,"message":"missing"}}"#,
        ),
        (
            r#""result":{"success":false}"#,
            "automation server reported an unsuccessful operation",
            r#"{"success":false}"#,
        ),
    ] {
        let raw = format!(r#"{{"jsonrpc":"2.0","id":1,{field}}}"#);
        assert_eq!(
            render(&args, &raw).unwrap_err().to_string(),
            format!("Element tap failed: {message}")
        );
        assert_eq!(
            render(&[&args[..], &["--json"]].concat(), &raw).unwrap(),
            result
        );
        for other in [
            &["input_text", "hi"][..],
            &["long_press", "--text=go"],
            &["double_tap", "--x=1", "--y=2"],
            &["swipe_on_element", "left", "--text=go"],
        ] {
            let mut other = [other, &["-p", "android"]].concat();
            assert_eq!(render(&other, &raw).unwrap(), raw);
            other.push("--json");
            assert_eq!(render(&other, &raw).unwrap(), result);
        }
    }
}

#[test]
fn element_action_combined_errors_follow_cli_order() {
    let bad = parse(&[
        "swipe_on_element",
        "RIGHT",
        "--text=go",
        "--speed=FAST",
        "-p",
        "android",
    ])
    .unwrap_err();
    assert!(bad.contains("<DIRECTION>") && bad.contains("--speed"));
    let bad = parse(&[
        "long_press",
        "--x=0",
        "--y=1",
        "--bundle-id=app",
        "--timeout=100",
        "-p",
        "ios",
    ])
    .unwrap_err();
    assert_eq!(bad, "timeoutMs is only valid with selectors");
}

#[test]
fn management_commands_validate_before_device_access() {
    for platform in ["android", "ios"] {
        for name in ["available_device", "list_apps"] {
            parse(&[name, "-p", platform, "--json"]).unwrap();
        }
        for name in [
            "automation_server_status",
            "start_automation_server",
            "stop_automation_server",
        ] {
            parse(&[name, "-p", platform]).unwrap();
            assert!(parse(&[name, "-p", platform, "--json"]).is_err());
        }
        for name in ["info_app", "launch_app"] {
            parse(&[name, "com.example.app", "-p", platform]).unwrap();
            for id in ["bad", "a..bb", "com.1bad", "com.app;ls", ""] {
                assert!(parse(&[name, id, "-p", platform]).is_err());
            }
            assert!(parse(&[name, "-p", platform]).is_err());
        }
    }
    parse(&["info_app", "-p", "ios", "_foo.my-app", "--json"]).unwrap();
    assert!(parse(&["info_app", "-p", "android", "com.a"]).is_err());
    assert!(parse(&["launch_app", "-p", "ios", "com.app", "--json"]).is_err());
    parse(&["install_automation_server", "-p", "android"]).unwrap();
    assert_eq!(
        parse_command(&["install_automation_server", "-p", "ios"].map(String::from))
            .unwrap_err()
            .code,
        5
    );
}

#[test]
fn management_mutations_obey_the_platform_fence() {
    for name in [
        "install_automation_server",
        "start_automation_server",
        "stop_automation_server",
    ] {
        assert!(
            parse(&[name, "-p", "android"]).unwrap().is_action(),
            "{name}"
        );
    }
    assert!(
        parse(&["launch_app", "-p", "ios", "dev.demo"])
            .unwrap()
            .is_action()
    );
    for name in ["list_apps", "available_device", "automation_server_status"] {
        assert!(!parse(&[name, "-p", "android"]).unwrap().is_action());
    }
}

#[test]
fn action_output_preserves_results_and_errors_for_every_supported_platform() {
    use serde_json::{Value, json};
    use visiontest::host_cli::parse_flow_step;
    use visiontest::read_operations::Platform;

    for (action, only) in [
        ("tap_by_coordinates 1 2", None),
        ("tap_on_element --text Login", None),
        ("input_text hello", None),
        ("long_press --x 1 --y 2", None),
        ("double_tap --text Login", None),
        ("swipe_direction left", None),
        ("swipe 1 2 3 4", None),
        ("swipe_on_element left --text Carousel", None),
        ("press_home", None),
        ("press_back", Some("android")),
        ("press_key enter", Some("android")),
        ("clear_text", Some("android")),
        ("dismiss_keyboard", Some("ios")),
        ("handle_alert accept", Some("ios")),
    ] {
        let step: Vec<String> = action.split_whitespace().map(String::from).collect();
        for (name, platform) in [("android", Platform::Android), ("ios", Platform::Ios)] {
            let mut args = step.clone();
            args.extend(["-p", name, "--json"].map(String::from));
            if only.is_some_and(|supported| supported != name) {
                assert_eq!(parse_command(&args).unwrap_err().code, 5, "{args:?}");
                continue;
            }

            let mut options = step[1..].to_vec();
            options.push("--json".into());
            let failure = parse_flow_step(&step[0], &options, platform).unwrap_err();
            assert_eq!(failure.code, 2, "{args:?}");
            assert!(failure.message.contains("--json"), "{args:?}");

            let render_result = |body: Value| {
                let mut reply = body;
                reply["jsonrpc"] = json!("2.0");
                reply["id"] = json!(1);
                parse_command(&args)
                    .unwrap()
                    .render(&serde_json::to_vec(&reply)?, std::path::Path::new("."))
            };
            for body in [
                json!({"result":{"success":true,"extra":{"values":[null, 3]}}}),
                json!({"result":{"success":false,"error":"blocked"}}),
                json!({"error":{"code":-32601,"message":"Unknown method","data":{"detail":null},"extra":true}}),
            ] {
                let output = render_result(body.clone()).unwrap();
                let actual: Value = serde_json::from_str(&output).unwrap();
                assert_eq!(&actual, body.get("result").unwrap_or(&body), "{args:?}");
            }
            for invalid in [
                json!({"result":{}}),
                json!({"result":{"success":"true"}}),
                json!({"result":{"success":false,"error":null}}),
                json!({"result":{"success":true},"error":{"code":-1,"message":"bad"}}),
                json!({"error":{"code":"-1","message":"bad"}}),
            ] {
                assert!(
                    render_result(invalid.clone()).is_err(),
                    "{args:?} {invalid}"
                );
            }
            args.pop();
            let raw = br#"{"jsonrpc":"2.0", "id":1, "result":{"success":true}}"#;
            let response = parse_command(&args)
                .unwrap()
                .render(raw, std::path::Path::new("."))
                .unwrap();
            assert_eq!(response.as_bytes(), raw, "{args:?}");
        }
    }
}
