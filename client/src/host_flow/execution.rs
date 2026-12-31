use super::preflight::read_standalone_input;
use super::reporting::bounded_result;
use super::{Failure, Flow, Input, RunContext, observations, parse, preflight_code, video};
use crate::host_dispatch::{ExecutionOutput, finish_span};
use anyhow::Result;
use serde_json::{Value, json};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use visiontest::actions::action_response;
use visiontest::host_cli::HostCommand;
use visiontest::host_http::HostHttp;
use visiontest::host_operations::{
    OperationStop, RpcSession, check_health, rpc_deadline, send_rpc_if,
};
use visiontest::read_operations::{Platform, RpcOutcome};
use visiontest::trace::Stage;

impl Flow {
    pub fn deadline(&self) -> Instant {
        Instant::now() + self.flow_budget
    }

    fn admission_deadline(&self, start: Instant, deadline: Instant) -> Instant {
        if self.record {
            deadline.min(start + Duration::from_secs(10))
        } else {
            deadline
        }
    }

    pub fn run(
        self,
        cancelled: &AtomicBool,
        deadline: Instant,
        admit: impl FnOnce(
            Instant,
        )
            -> Result<Option<String>, visiontest::host_operations::OperationFailure>,
        can_send: &dyn Fn() -> bool,
        on_uncertain: impl FnOnce(),
        context: RunContext,
    ) -> ExecutionOutput {
        let startup = self.admission_deadline(Instant::now(), deadline);
        let admission = if Instant::now() >= startup {
            Err(Failure::new(
                1,
                "TimeoutException",
                "Flow deadline exceeded before target discovery",
            ))
        } else {
            let result = admit(startup);
            if Instant::now() >= startup {
                Err(Failure::new(
                    1,
                    "TimeoutException",
                    "Flow deadline exceeded during target discovery",
                ))
            } else {
                result.map_err(|e| Failure {
                    stop: e.stop,
                    ..Failure::new(e.code, "AdmissionError", e.message)
                })
            }
        };
        let operation = context.trace.map(|t| t.child(Stage::Operation));
        let backend = admission.and_then(|target| {
            HostHttp::traced(self.platform, operation.as_ref())
                .map(|http| (http, target))
                .map_err(|e| Failure::new(1, "IOException", e.to_string()))
        });
        let (report, failure, received_reply) = if self.record {
            let environment;
            let env = if let Some(env) = context.environment {
                env
            } else {
                environment = crate::caller_environment();
                &environment
            };
            self.recorded(backend, cancelled, deadline, startup, can_send, env)
        } else {
            execute(
                &self,
                backend.map(|(http, _)| http),
                cancelled,
                deadline,
                can_send,
                None,
            )
        };
        let stop = failure.as_ref().and_then(|f| match f.kind {
            "TimeoutException" => Some(OperationStop::Timeout),
            "InterruptedException" => Some(OperationStop::Cancelled),
            _ => f.stop,
        });
        if let Some(span) = operation {
            if !failure.as_ref().is_some_and(|f| f.uncertain) {
                span.operation_outcome(failure.is_none());
            }
            finish_span(&span, failure.as_ref().map_or(0, |f| f.code), stop);
        }
        if failure.as_ref().is_some_and(|f| f.uncertain) {
            on_uncertain();
        }
        let streams = self.report_streams(&report, failure);
        ExecutionOutput {
            stop,
            streams,
            received_reply,
        }
    }
}

pub fn run_standalone(
    args: &[String],
    cancelled: &std::sync::Arc<AtomicBool>,
    trace: &mut crate::CliTrace,
) -> Result<u8> {
    let mut received_reply = false;
    let (code, stdout, stderr) = match parse(args) {
        Ok(mut flow) => match flow.prepare(
            &std::env::current_dir()?,
            &|| cancelled.load(Ordering::Acquire),
            &mut || read_standalone_input(cancelled),
        ) {
            Ok(()) => {
                trace.platform = Some(flow.platform);
                trace.start(0);
                let deadline = flow.deadline();
                let output = flow.run(
                    cancelled,
                    deadline,
                    |_| Ok(None),
                    &|| true,
                    || {},
                    RunContext {
                        environment: None,
                        trace: trace.span.as_ref(),
                    },
                );
                trace.stop = output.stop;
                received_reply = output.received_reply;
                output.streams
            }
            Err(error) => (preflight_code(&error), String::new(), format!("{error:#}")),
        },
        Err(error) => (preflight_code(&error), String::new(), format!("{error:#}")),
    };
    crate::bound_output_on_interrupt(cancelled)?;
    let written = crate::write_standalone_output(&stdout, received_reply);
    if !stderr.is_empty() {
        let _ = writeln!(io::stderr().lock(), "{stderr}");
    }
    if let Err(error) = written {
        let _ = writeln!(io::stderr().lock(), "{error:#}");
        return Ok(1);
    }
    Ok(code)
}

pub(super) fn execute(
    flow: &Flow,
    backend: Result<HostHttp, Failure>,
    cancelled: &AtomicBool,
    deadline: Instant,
    can_send: &dyn Fn() -> bool,
    monitor: Option<&video::Monitor>,
) -> (Value, Option<Failure>, bool) {
    let Input::Inline(prepared) = &flow.input else {
        unreachable!("flow inputs must be prepared")
    };
    let (http, mut failure) = match backend {
        Ok(http) => (Some(http), None),
        Err(error) => (None, Some(error)),
    };
    // Reserve room for step metadata, skipped IDs and duplicated error diagnostics.
    let mut remaining = crate::protocol::OUTPUT * 3 / 4;
    let mut received_reply = false;
    let mut failed_step = None;
    let mut skipped = Vec::new();
    let mut steps = Vec::with_capacity(prepared.len());

    let active = monitor.map_or(cancelled, video::Monitor::cancelled);
    let allowed = || {
        !cancelled.load(Ordering::Acquire)
            && can_send()
            && monitor.and_then(video::Monitor::check).is_none()
    };
    for (index, step) in prepared.iter().enumerate() {
        if failure.is_none() {
            failure = monitor.and_then(video::Monitor::check);
        }
        let id = format!("step-{}", index + 1);
        let (status, certainty, result, error) = if failure.is_some() {
            skipped.push(id.clone());
            ("skipped", "not_executed", Value::Null, Value::Null)
        } else {
            match perform_step(
                flow,
                &step.command,
                http.as_ref().expect("admitted flow"),
                deadline.min(Instant::now() + flow.step_budget),
                active,
                &allowed,
            ) {
                Ok(result) => ("succeeded", "confirmed", result, Value::Null),
                Err(mut outcome) => {
                    outcome = video::interruption(outcome, monitor);
                    if outcome.uncertain {
                        outcome
                            .message
                            .push_str("; action outcome is uncertain, do not replay");
                    }
                    let (status, certainty) = if outcome.uncertain {
                        ("uncertain", "unknown")
                    } else {
                        ("failed", "confirmed")
                    };
                    let report = (status, certainty, outcome.result.take(), outcome.error());
                    failure = Some(outcome);
                    failed_step = Some(id.clone());
                    report
                }
            }
        };
        // The output-loss warning concerns actions, including confirmed failures.
        received_reply |= step.command.is_action() && !result.is_null();
        let result = bounded_result(result, &mut remaining);
        steps.push(json!({
            "id": id, "command": step.name, "status": status, "certainty": certainty,
            "result": result, "error": error
        }));
    }
    if failure.is_none() {
        failure = monitor.and_then(video::Monitor::check);
    }
    let mut collector = observations::Collector {
        flow,
        http: http.as_ref(),
        cancelled: active,
        can_send: &allowed,
        monitor,
        remaining: &mut remaining,
    };
    let observations = collector.collect(deadline, &mut failure, false);
    if failure.is_none() {
        failure = monitor.and_then(video::Monitor::check);
    }
    collector.cancelled = cancelled;
    collector.can_send = can_send;
    let evidence = collector.collect(Instant::now() + flow.evidence_budget, &mut failure, true);
    (
        json!({
            "schemaVersion": 1,
            "platform": match flow.platform { Platform::Android => "android", Platform::Ios => "ios" },
            "success": failure.is_none(),
            "exitCode": failure.as_ref().map_or(0, |failure| failure.code),
            "steps": steps,
            "failedStep": failed_step,
            "skippedSteps": skipped,
            "observations": observations,
            "evidence": evidence,
            "error": failure.as_ref().map(Failure::error)
        }),
        failure,
        received_reply,
    )
}

fn perform_step(
    flow: &Flow,
    command: &HostCommand,
    http: &HostHttp,
    deadline: Instant,
    cancelled: &AtomicBool,
    can_send: &dyn Fn() -> bool,
) -> Result<Value, Failure> {
    if !command.is_action() {
        return observations::read(flow, command, http, deadline, cancelled, can_send);
    }
    let readiness = check_health(command.platform(), http, deadline, cancelled);
    if cancelled.load(Ordering::Relaxed) {
        return Err(Failure::new(
            1,
            "InterruptedException",
            "Flow execution cancelled",
        ));
    }
    if Instant::now() >= deadline {
        return Err(Failure::step_timeout());
    }
    readiness.map_err(|error| Failure {
        stop: error.stop,
        ..Failure::new(
            3,
            "CliExit",
            "Automation server is not running. Run 'start_automation_server' first.",
        )
    })?;
    let raw = send_rpc_if(
        &RpcSession {
            http,
            invalidate: None,
        },
        &command.request(),
        rpc_deadline(command, deadline),
        cancelled,
        can_send,
        http.trace(),
    )
    .map_err(Failure::from_http)?;
    classify_response(&raw, deadline)
}

fn classify_response(raw: &[u8], deadline: Instant) -> Result<Value, Failure> {
    let malformed = |message: String| {
        let mut failure = Failure::new(1, "CommandExecutionException", message);
        failure.uncertain = true;
        failure
    };
    let outcome = match action_response(raw).map_err(|error| malformed(error.to_string()))? {
        RpcOutcome::Error(error) => {
            let message = error["message"].as_str().unwrap_or("Operation failed");
            let mut failure = Failure::new(1, "RpcError", message);
            failure.result = json!({"error": error});
            Err(failure)
        }
        RpcOutcome::Result(result) if result["success"] == true => Ok(result),
        RpcOutcome::Result(result) => {
            let message = result["error"].as_str().unwrap_or("Operation failed");
            let mut failure = Failure::new(1, "OperationFailure", message);
            failure.result = result;
            Err(failure)
        }
    };
    if Instant::now() >= deadline {
        let mut timeout = Failure::step_timeout();
        timeout.result = outcome.unwrap_or_else(|failure| failure.result);
        return Err(timeout);
    }
    outcome
}

#[cfg(test)]
mod tests {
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
        assert_eq!(failure.unwrap().kind, "InterruptedException");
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
    fn action_response_trace_preserves_returned_failures_and_uncertainty() {
        let flow = parse(&words(&["flow", "-p", "ios", "--step", "press_home"])).unwrap();
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let session =
            visiontest::trace::Session::open(&path, "cli", "test", Instant::now()).unwrap();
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
            let (report, _, _) = execute(
                &flow,
                Ok(http),
                &AtomicBool::new(false),
                flow.deadline(),
                &|| true,
                None,
            );
            server.join().unwrap();
            assert_eq!(report["steps"][0]["status"], status);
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
        let (report, failure, received_reply) = execute(
            &flow,
            Ok(http),
            &AtomicBool::new(false),
            flow.deadline(),
            &|| true,
            None,
        );
        let listener = server.join().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
        assert_eq!(report["exitCode"], 1);
        assert_eq!(report["failedStep"], "step-1");
        assert_eq!(report["steps"][0]["status"], "uncertain");
        assert_eq!(report["steps"][0]["certainty"], "unknown");
        assert_eq!(report["steps"][1]["status"], "skipped");
        assert_eq!(report["skippedSteps"], json!(["step-2"]));
        assert!(!received_reply);
        assert!(failure.unwrap().uncertain);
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
                Err(visiontest::host_operations::OperationFailure {
                    received_reply: false,
                    code: 4,
                    message: "No available simulator".into(),
                    stop: None,
                    http_status: None,
                    mcp_failure: None,
                    uncertain: false,
                })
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
        assert!(!output.received_reply);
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
            assert!(!failure.uncertain);
            assert_eq!(
                failure.result,
                reply.get("result").unwrap_or(&reply).clone()
            );
        }
        let malformed = br#"{"jsonrpc":"2.0","id":1,"result":{"success":"true"}}"#;
        let failure = classify_response(malformed, expired).unwrap_err();
        assert!(failure.uncertain);
        assert!(failure.result.is_null());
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
                    .is_some_and(|f| f.uncertain),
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
                false,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1.0,"error":{"code":-32000,"message":"outside viewport"}}"#,
                false,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1,"result":{"success":"false"}}"#,
                true,
            ),
        ] {
            let result = classify_response(raw.as_bytes(), Instant::now() + STEP_BUDGET)
                .err()
                .unwrap();
            assert_eq!(result.uncertain, expected, "{raw}");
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
}
