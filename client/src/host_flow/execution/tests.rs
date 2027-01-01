use super::*;
use crate::host_flow::{STEP_BUDGET, words};
use std::io::{BufRead, BufReader, Read};
use std::net::{TcpListener, TcpStream};
use std::thread;
use visiontest::host_http::HttpError;
use visiontest::trace::Span;

#[test]
fn cancellation_cannot_silently_skip_required_observations() {
    let flow = parse(&words(&[
        "flow",
        "-p",
        "ios",
        "--step",
        "press_home",
        "--observe",
        "hierarchy",
    ]))
    .unwrap();
    let http = HostHttp::for_platform(Platform::Ios).unwrap();
    let mut failure = None;
    let cancelled = AtomicBool::new(true);
    let mut remaining = 1000;
    let mut collector = observations::Collector {
        flow: &flow,
        http: Some(&http),
        cancelled: &cancelled,
        can_send: &|| false,
        remaining: &mut remaining,
        monitor: None,
    };
    let records = collector.collect(flow.deadline(), &mut failure, false);
    let failure = failure.unwrap();
    assert_eq!(failure.kind, "InterruptedException");
    assert_eq!(failure.stop, Some(OperationStop::Cancelled));
    assert_eq!(failure.state, FailureState::Read);
    assert_eq!(records[0]["status"], "failed");
}

#[test]
fn recording_discovery_uses_the_startup_deadline() {
    let flow = parse(&words(&[
        "flow",
        "-p",
        "android",
        "--step",
        "press_home",
        "--record",
    ]))
    .unwrap();
    let start = Instant::now();
    let overall = start + Duration::from_secs(120);
    let limit = flow.admission_deadline(start, overall);
    assert_eq!(limit, start + Duration::from_secs(10));
    assert_eq!(
        flow.admission_deadline(start, start + Duration::from_secs(1)),
        start + Duration::from_secs(1)
    );
}

#[test]
fn recorder_startup_preserves_cancellation_after_admission() {
    let flow = parse(&words(&[
        "flow",
        "-p",
        "ios",
        "--step",
        "press_home",
        "--record",
        "--json",
    ]))
    .unwrap();
    let cancelled = AtomicBool::new(false);
    let deadline = flow.deadline();
    let output = flow.run(
        &cancelled,
        deadline,
        |_| {
            cancelled.store(true, Ordering::Release);
            Ok(Some("admitted".into()))
        },
        &|| false,
        || unreachable!(),
        RunContext::default(),
    );
    let (code, stdout, stderr) = output.streams;
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(code, 1);
    assert_eq!(stderr, "Recording cancelled");
    assert_eq!(report["recording"]["phase"], "start");
    assert_eq!(report["error"]["type"], "RecordingException");
    assert_eq!(report["steps"][0]["status"], "skipped");
    assert_eq!(output.stop, Some(OperationStop::Cancelled));
}

#[test]
fn failed_recording_admission_skips_all_requested_reads() {
    let flow = parse(&words(&[
        "flow",
        "-p",
        "android",
        "--step",
        "screenshot",
        "--record",
        "--observe",
        "hierarchy",
        "--on-failure",
        "screenshot",
        "--json",
    ]))
    .unwrap();
    let output = flow.run(
        &AtomicBool::new(false),
        Instant::now(),
        |_| unreachable!(),
        &|| false,
        || unreachable!(),
        RunContext::default(),
    );
    let report: Value = serde_json::from_str(&output.streams.1).unwrap();
    assert_eq!(report["recording"]["phase"], "start");
    for key in ["steps", "observations", "evidence"] {
        assert_eq!(report[key][0]["status"], "skipped");
    }
}

fn serve_reply(raw: &str, trace: Option<&Span>) -> (HostHttp, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let http = HostHttp::new(listener.local_addr().unwrap())
        .unwrap()
        .with_trace(trace);
    let raw = raw.to_owned();
    let server = thread::spawn(move || {
        for (method, body) in [("GET /health", ""), ("POST /jsonrpc", raw.as_str())] {
            let (mut socket, _) = listener.accept().unwrap();
            assert!(read_request(&mut socket).0.starts_with(method));
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    (http, server)
}

#[test]
fn interactive_observations_preserve_unrelated_satisfied_fields() {
    let flow = parse(&words(&[
        "flow",
        "-p",
        "ios",
        "--step",
        "press_home",
        "--observe",
        "interactive-elements",
    ]))
    .unwrap();
    let result = json!({"success":true,"count":0,"elements":[],"satisfied":false});
    let (http, server) = serve_reply(&json!({"result":result}).to_string(), None);
    let observation = observations::read(
        &flow,
        &flow.observations.interactive,
        &http,
        flow.deadline(),
        &AtomicBool::new(false),
        &|| true,
    );
    server.join().unwrap();
    assert_eq!(observation.ok(), Some(result));
}

#[test]
fn returned_read_failure_does_not_count_as_an_action_reply() {
    let flow = parse(&words(&[
        "flow",
        "-p",
        "ios",
        "--step",
        "screenshot",
        "--step",
        "press_home",
    ]))
    .unwrap();
    let (http, server) = serve_reply(r#"{"result":{"success":true,"pngBase64":"!"}}"#, None);
    let (report, failure, replies) = execute(
        &flow,
        Ok(http),
        &AtomicBool::new(false),
        flow.deadline(),
        &|| true,
        None,
    );
    server.join().unwrap();
    assert_eq!(report["steps"][0]["result"]["success"], false);
    assert_eq!(report["steps"][1]["status"], "skipped");
    assert_eq!(failure.unwrap().state, FailureState::Read);
    assert_eq!(replies, ActionReplies::None);
}

#[test]
fn action_response_trace_preserves_returned_failures_and_uncertainty() {
    let flow = parse(&words(&["flow", "-p", "ios", "--step", "press_home"])).unwrap();
    let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let session = visiontest::trace::Session::open(&path, "cli", "test", Instant::now()).unwrap();
    let nested = |n| {
        format!(
            r#"{{"result":{{"success":true,"text":"\"[[[","extra":{}0{}}}}}"#,
            "[".repeat(n),
            "]".repeat(n)
        )
    };
    let cases = [
        (r#"{"result":{"success":true}}"#, "success", "succeeded"),
        (r#"{"result":{"success":false}}"#, "failure", "failed"),
        (
            r#"{"error":{"code":-1,"message":"blocked"}}"#,
            "failure",
            "failed",
        ),
        (r#"{"result":{"success":"true"}}"#, "unknown", "uncertain"),
        (
            r#"{"result":{"success":true},"error":null}"#,
            "unknown",
            "uncertain",
        ),
        (
            r#"{"result":{"success":false,"success":true}}"#,
            "unknown",
            "uncertain",
        ),
        (
            r#"{"result":{"success":true,"extra":{"$serde_json::private::Number":"5"}}}"#,
            "unknown",
            "uncertain",
        ),
        ("{", "unknown", "uncertain"),
        (&nested(62), "success", "succeeded"),
        (&nested(63), "unknown", "succeeded"),
    ];
    for (body, _, status) in cases {
        let trace = session.invocation("flow", Some(Platform::Ios)).unwrap();
        let raw = body.replacen('{', r#"{"jsonrpc":"2.0","id":1,"#, 1);
        let (http, server) = serve_reply(&raw, Some(&trace));
        let (report, _, replies) = execute(
            &flow,
            Ok(http),
            &AtomicBool::new(false),
            flow.deadline(),
            &|| true,
            None,
        );
        server.join().unwrap();
        assert_eq!(report["steps"][0]["status"], status);
        assert_eq!(replies.received(), status != "uncertain", "{body}");
        trace.finish(0);
    }
    assert!(session.close());
    let contents = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    let responses = contents
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["stage"] == "response.process")
        .map(|event| {
            assert_eq!(event["outcome"], "returned");
            event["operationOutcome"].clone()
        })
        .collect::<Vec<_>>();
    assert_eq!(responses, cases.map(|(_, outcome, _)| outcome));
}

#[test]
fn accepted_post_disconnect_reports_uncertain_and_does_not_send_second_tap() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let http = HostHttp::new(listener.local_addr().unwrap()).unwrap();
    let server = thread::spawn(move || {
        let (mut health, _) = listener.accept().unwrap();
        let (method, body) = read_request(&mut health);
        assert_eq!(method, "GET /health HTTP/1.1");
        assert!(body.is_empty());
        health
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        drop(health);
        let (mut mutation, _) = listener.accept().unwrap();
        let (method, bytes) = read_request(&mut mutation);
        assert_eq!(method, "POST /jsonrpc HTTP/1.1");
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"jsonrpc":"2.0","id":1,"method":"ui.tapByCoordinates","params":{"x":100,"y":200}})
        );
        drop(mutation);
        listener
    });
    let flow = parse(&words(&[
        "flow",
        "-p",
        "ios",
        "--step",
        "tap_by_coordinates 100 200",
        "--step",
        "tap_by_coordinates 300 400",
        "--json",
    ]))
    .unwrap();
    let (report, failure, replies) = execute(
        &flow,
        Ok(http),
        &AtomicBool::new(false),
        flow.deadline(),
        &|| true,
        None,
    );
    let listener = server.join().unwrap();
    listener.set_nonblocking(true).unwrap();
    assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    assert_eq!(report["exitCode"], 1);
    assert_eq!(report["failedStep"], "step-1");
    assert_eq!(report["steps"][0]["status"], "uncertain");
    assert_eq!(report["steps"][0]["certainty"], "unknown");
    assert_eq!(report["steps"][1]["status"], "skipped");
    assert_eq!(report["skippedSteps"], json!(["step-2"]));
    assert_eq!(replies, ActionReplies::None);
    assert_eq!(failure.unwrap().state, FailureState::UncertainMutation);
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("do not replay")
    );
}

#[test]
fn discovery_failure_after_flow_deadline_reports_timeout() {
    let flow = parse(&words(&[
        "flow",
        "-p",
        "ios",
        "--step",
        "press_home",
        "--json",
    ]))
    .unwrap();
    let deadline = Instant::now() + Duration::from_millis(20);
    let output = flow.run(
        &AtomicBool::new(false),
        deadline,
        |_| {
            thread::sleep(deadline.saturating_duration_since(Instant::now()));
            Err(OperationFailure::before_dispatch(
                4,
                "No available simulator",
            ))
        },
        &|| unreachable!(),
        || unreachable!(),
        RunContext::default(),
    );
    let (code, stdout, stderr) = output.streams;
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["error"]["type"], "TimeoutException", "{stderr}");
    assert_eq!(code, 1);
    assert_eq!(report["skippedSteps"], json!(["step-1"]));
    assert_eq!(output.replies, ActionReplies::None);
    assert_eq!(output.stop, Some(OperationStop::Timeout));
}

#[test]
fn late_validated_replies_time_out_with_confirmed_evidence() {
    let expired = Instant::now();
    for reply in [
        json!({"result":{"success":true,"details":"done"}}),
        json!({"result":{"success":false,"error":"outside viewport"}}),
        json!({"error":{"code":-32000,"message":"outside viewport"}}),
    ] {
        let mut envelope = reply.clone();
        envelope["jsonrpc"] = json!("2.0");
        envelope["id"] = json!(1);
        let failure = classify_response(&serde_json::to_vec(&envelope).unwrap(), expired)
            .expect_err("late reply must stop the flow");
        assert_eq!(failure.kind, "TimeoutException");
        assert_eq!(failure.stop, Some(OperationStop::Timeout));
        assert_eq!(failure.state, FailureState::ConfirmedAction);
        assert_eq!(failure.state.replies(), ActionReplies::Received);
        assert_eq!(
            failure.result,
            reply.get("result").unwrap_or(&reply).clone()
        );
    }
    let malformed = br#"{"jsonrpc":"2.0","id":1,"result":{"success":"true"}}"#;
    let failure = classify_response(malformed, expired).unwrap_err();
    assert_eq!(failure.state, FailureState::UncertainMutation);
    assert!(failure.result.is_null());
}

#[test]
fn interrupted_actions_preserve_stop_reason_on_both_sides_of_dispatch() {
    for possibly_dispatched in [false, true] {
        let cancelled = Failure::from_action_http(&HttpError::Cancelled {
            possibly_dispatched,
        });
        assert_eq!(cancelled.stop, Some(OperationStop::Cancelled));
        let expected = if possibly_dispatched {
            FailureState::UncertainMutation
        } else {
            FailureState::BeforeDispatch
        };
        assert_eq!(cancelled.state, expected);
        let timeout = Failure::from_action_http(&HttpError::Deadline {
            possibly_dispatched,
        });
        assert_eq!(timeout.stop, Some(OperationStop::Timeout));
        assert_eq!(timeout.state, expected);
    }
}

#[test]
fn regression_only_matching_action_replies_confirm_dispatch() {
    let deadline = Instant::now() + STEP_BUDGET;
    for raw in [
        r#"{"jsonrpc":"2.0","id":1,"result":{"success":true},"error":null}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":null,"error":{"code":-1,"message":"bad"}}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":{"success":false,"success":true}}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":{"success":true,"error":null,"error":"bad"}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-1,"message":"a","message":"b"}}"#,
        r#"{"jsonrpc":"2.0","id":2,"id":1,"result":{"success":true}}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":{"success":false},"result":{"success":true}}"#,
        r#"{"jsonrpc":"1.0","jsonrpc":"2.0","id":1,"result":{"success":true}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":null,"error":{"code":-1,"message":"bad"}}"#,
        r#"{"jsonrpc":"1.0","id":1,"result":{"success":true}}"#,
        r#"{"jsonrpc":"2.0","id":2,"result":{"success":true}}"#,
        r#"{"jsonrpc":"2.0","id":"1","error":{"code":-1,"message":"bad"}}"#,
        r#"{"jsonrpc":"2.0","id":1.00000000000000001,"result":{"success":true}}"#,
        r#"{"result":{"success":true}}"#,
    ] {
        assert!(
            classify_response(raw.as_bytes(), deadline)
                .err()
                .is_some_and(|f| f.state == FailureState::UncertainMutation),
            "{raw}"
        );
    }
    assert!(
        classify_response(
            br#"{"jsonrpc":"2.0","id":1.0,"result":{"success":true}}"#,
            deadline
        )
        .is_ok()
    );
}

#[test]
fn regression_http_diagnostic_is_bounded() {
    let error = HttpError::Status {
        code: 503,
        body: vec![0xff; 65536],
    };
    assert!(error.to_string().len() < 8192);
}

#[test]
fn confirmed_errors_and_malformed_action_responses_remain_distinct() {
    for (raw, expected) in [
        (
            r#"{"jsonrpc":"2.0","id":1,"result":{"success":false,"error":"outside viewport"}}"#,
            FailureState::ConfirmedAction,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1.0,"error":{"code":-32000,"message":"outside viewport"}}"#,
            FailureState::ConfirmedAction,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"result":{"success":"false"}}"#,
            FailureState::UncertainMutation,
        ),
    ] {
        let result = classify_response(raw.as_bytes(), Instant::now() + STEP_BUDGET)
            .err()
            .unwrap();
        assert_eq!(result.state, expected, "{raw}");
    }
}

fn read_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut method = String::new();
    reader.read_line(&mut method).unwrap();
    let mut size = 0;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            size = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; size];
    reader.read_exact(&mut body).unwrap();
    (method.trim_end().into(), body)
}
