use super::*;
use crate::read_operations::{
    RpcOutcome, parse_automation_response, save_screenshot_traced, screenshot_target,
};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use uuid::Uuid;

#[derive(Debug)]
pub struct FlowReadFailure {
    pub result: Value,
    pub kind: &'static str,
    pub code: u8,
    pub stop: Option<OperationStop>,
    pub message: String,
}

impl FlowReadFailure {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            result: Value::Null,
            kind,
            code: 1,
            stop: None,
            message: message.into(),
        }
    }

    fn stopped(stop: OperationStop, message: impl Into<String>) -> Self {
        let kind = match stop {
            OperationStop::Cancelled => "InterruptedException",
            OperationStop::Timeout => "TimeoutException",
        };
        Self {
            stop: Some(stop),
            ..Self::new(kind, message)
        }
    }

    fn protocol(error: anyhow::Error) -> Self {
        Self::new("CommandExecutionException", error.to_string())
    }
}

impl From<HttpError> for FlowReadFailure {
    fn from(error: HttpError) -> Self {
        Self {
            stop: OperationStop::from_http(&error),
            ..Self::new(error.flow_kind(), error.to_string())
        }
    }
}

fn check_budget(deadline: Instant, cancelled: &AtomicBool) -> Result<(), FlowReadFailure> {
    if cancelled.load(Ordering::Acquire) {
        return Err(FlowReadFailure::stopped(
            OperationStop::Cancelled,
            "Flow execution cancelled",
        ));
    }
    if Instant::now() >= deadline {
        return Err(FlowReadFailure::stopped(
            OperationStop::Timeout,
            "Flow execution deadline exceeded",
        ));
    }
    Ok(())
}

pub fn flow_read(
    command: &HostCommand,
    session: RpcSession<'_>,
    cwd: &Path,
    artifacts: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
    can_send: &dyn Fn() -> bool,
) -> Result<Value, FlowReadFailure> {
    if !matches!(
        command,
        HostCommand::Inspection(_) | HostCommand::Screenshot { .. } | HostCommand::Hierarchy { .. }
    ) {
        return Err(FlowReadFailure::new(
            "IllegalArgumentException",
            "Expected a flow read",
        ));
    }
    check_budget(deadline, cancelled)?;
    let backend = session.http;
    let readiness = check_health(command.platform(), backend, deadline, cancelled);
    check_budget(deadline, cancelled)?;
    readiness.map_err(|error| FlowReadFailure {
        result: Value::Null,
        kind: "CliExit",
        code: error.code,
        stop: error.stop,
        message: error.message,
    })?;
    let request = command.request();
    read_healthy(
        command,
        cwd,
        artifacts,
        deadline,
        cancelled,
        backend.trace(),
        |limit, parent| send_rpc_if(&session, &request, limit, cancelled, can_send, parent),
    )
}

fn read_healthy(
    command: &HostCommand,
    cwd: &Path,
    artifacts: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
    trace: Option<&Span>,
    mut send: impl FnMut(Instant, Option<&Span>) -> Result<Vec<u8>, HttpError>,
) -> Result<Value, FlowReadFailure> {
    if let HostCommand::Inspection(inspection) = command
        && inspection.is_wait()
    {
        return poll(inspection, deadline, cancelled, trace, send, |raw, gone| {
            inspection.flow_wait(raw, gone)
        })
        .map_err(|error| match error {
            PollError::Timeout(message) => {
                FlowReadFailure::stopped(OperationStop::Timeout, message)
            }
            PollError::Protocol(error) => FlowReadFailure::protocol(error),
            PollError::Http(error) => error.into(),
            PollError::Cancelled => {
                FlowReadFailure::stopped(OperationStop::Cancelled, "Flow execution cancelled")
            }
        });
    }
    let raw = send(rpc_deadline(command, deadline), trace)?;
    check_budget(deadline, cancelled)?;
    process_reply(command, &raw, cwd, artifacts, deadline, cancelled, trace)
}

fn process_reply(
    command: &HostCommand,
    raw: &[u8],
    cwd: &Path,
    artifacts: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
    trace: Option<&Span>,
) -> Result<Value, FlowReadFailure> {
    let result = match command {
        HostCommand::Inspection(inspection) => inspection
            .structured_result(raw)
            .map_err(FlowReadFailure::protocol)?,
        HostCommand::Hierarchy { .. } => save_hierarchy(raw, artifacts)?,
        HostCommand::Screenshot { platform, output } => {
            let name = output
                .as_ref()
                .filter(|s| !s.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| {
                    let label = match platform {
                        Platform::Android => "android",
                        Platform::Ios => "ios",
                    };
                    format!("screenshots/{label}_flow_{}.png", Uuid::new_v4())
                });
            let path = screenshot_target(cwd, &name);
            match save_screenshot_traced(*platform, raw, &path, trace) {
                Ok(()) => json!({"success":true,"path":path.to_string_lossy()}),
                Err(error) => json!({"success":false,"error":error.to_string()}),
            }
        }
        _ => {
            return Err(FlowReadFailure::new(
                "IllegalArgumentException",
                "Unsupported flow read",
            ));
        }
    };
    match check_budget(deadline, cancelled) {
        Ok(()) => Ok(result),
        Err(error) => Err(FlowReadFailure { result, ..error }),
    }
}

fn save_hierarchy(raw: &[u8], artifacts: &Path) -> Result<Value, FlowReadFailure> {
    let invalid = |message| FlowReadFailure::new("CommandExecutionException", message);
    if crate::actions::has_reserved_number_key(raw) {
        return Err(invalid("Reserved JSON number key"));
    }
    let result = match parse_automation_response(raw).map_err(FlowReadFailure::protocol)? {
        RpcOutcome::Error(error) => return Ok(json!({"error":error})),
        RpcOutcome::Result(result) => result,
    };
    let success = result["success"]
        .as_bool()
        .ok_or_else(|| invalid("Automation result.success must be boolean"))?;
    if result.get("error").is_some_and(|error| !error.is_string()) {
        return Err(invalid("Automation result.error must be a string"));
    }
    if !success {
        let mut failure = json!({"success":false});
        if let Some(error) = result.get("error") {
            failure["error"] = error.clone();
        }
        return Ok(failure);
    }
    let xml = result["hierarchy"]
        .as_str()
        .ok_or_else(|| invalid("Automation result.hierarchy must be a string"))?;
    let path = artifacts.join(format!("{}.xml", Uuid::new_v4()));
    let io = |error: std::io::Error| FlowReadFailure::new("IOException", error.to_string());
    fs::create_dir_all(artifacts).map_err(io)?;
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .map_err(io)?;
    if let Err(error) = file.write_all(xml.as_bytes()) {
        let _ = fs::remove_file(&path);
        return Err(io(error));
    }
    Ok(json!({"success":true,"path":path.to_string_lossy()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspection::InspectionKind;

    fn read(command: &HostCommand, cwd: &Path, body: Value) -> Result<Value, FlowReadFailure> {
        read_healthy(
            command,
            cwd,
            &cwd.join("artifacts"),
            Instant::now() + Duration::from_secs(2),
            &AtomicBool::new(false),
            None,
            |_, _| Ok(body.to_string().into_bytes()),
        )
    }

    #[test]
    fn hierarchy_reports_only_the_artifact_or_the_structured_failure() {
        let command = HostCommand::Hierarchy {
            platform: Platform::Ios,
            bundle_id: Some("app".into()),
        };
        let cwd = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let invalid = read(
            &command,
            &cwd,
            json!({"result":{"success":true,"hierarchy":42}}),
        )
        .unwrap_err();
        assert_eq!(invalid.kind, "CommandExecutionException");
        let rpc = json!({"error":{"code":-1,"message":"blocked"}});
        assert_eq!(read(&command, &cwd, rpc.clone()).unwrap(), rpc);
        assert_eq!(
            read(
                &command,
                &cwd,
                json!({"result":{"success":false,"error":"failed","hierarchy":"hidden"}})
            )
            .unwrap(),
            json!({"success":false,"error":"failed"})
        );
        assert!(!cwd.exists());
        for _ in 0..2 {
            let result = read(
                &command,
                &cwd,
                json!({"result":{"success":true,"hierarchy":"<root/>"}}),
            )
            .unwrap();
            let path = Path::new(result["path"].as_str().unwrap());
            assert!(path.starts_with(cwd.join("artifacts")));
            assert_eq!(path.extension().unwrap(), "xml");
            assert_eq!(fs::read_to_string(path).unwrap(), "<root/>");
            assert_eq!(result, json!({"success":true,"path":path}));
        }
        assert_eq!(fs::read_dir(cwd.join("artifacts")).unwrap().count(), 2);
        fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn interactive_observations_validate_all_fields_before_filtering() {
        let cwd = Path::new(".");
        let command = HostCommand::inspection(
            Platform::Ios,
            InspectionKind::Interactive,
            Some(&json!({"bundleId":"app","compact":true,"type":"Button"})),
            InspectionOutput::Text,
        )
        .unwrap();
        let mut body = json!({"result":{"success":true,"count":2,"elements":[
            {"className":"Button","text":"Send"},{"className":"Label","value":"Send"}
        ]}});
        let projected = read(&command, cwd, body.clone()).unwrap();
        assert_eq!(projected["format"], "compact-v1");
        assert_eq!(projected["count"], 1);
        assert_eq!(projected["elements"][0]["selectorMatches"], 2);
        body["result"]["elements"][1]["value"] = json!(42);
        assert_eq!(
            read(&command, cwd, body).unwrap_err().kind,
            "CommandExecutionException"
        );
    }

    #[test]
    fn flow_screenshots_use_caller_paths_or_unique_names_and_only_report_the_path() {
        let cwd = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let mut paths = std::collections::HashSet::new();
        for output in [None, Some(" "), Some("sub/../images/shot.png")] {
            let command = HostCommand::Screenshot {
                platform: Platform::Android,
                output: output.map(str::to_owned),
            };
            let body = json!({"result":{"success":true,"pngBase64":"AQID"}});
            let result = read(&command, &cwd, body).unwrap();
            let path = Path::new(result["path"].as_str().unwrap());
            if output.is_some_and(|s| !s.trim().is_empty()) {
                assert_eq!(path, cwd.join("images/shot.png"));
            } else {
                assert!(path.starts_with(cwd.join("screenshots")));
                assert!(
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("android_flow_")
                );
            }
            assert!(paths.insert(path.to_owned()));
            assert_eq!(fs::read(path).unwrap(), [1, 2, 3]);
            assert_eq!(result, json!({"success":true,"path":path}));
        }
        fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn late_screenshot_save_keeps_the_confirmed_path_on_timeout() {
        let cwd = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let target = cwd.join("image.png");
        let failure = process_reply(
            &HostCommand::Screenshot {
                platform: Platform::Android,
                output: Some("image.png".into()),
            },
            br#"{"result":{"success":true,"pngBase64":"AQID"}}"#,
            &cwd,
            &cwd,
            Instant::now(),
            &AtomicBool::new(false),
            None,
        )
        .unwrap_err();
        assert_eq!(fs::read(&target).unwrap(), [1, 2, 3]);
        fs::remove_dir_all(cwd).unwrap();
        assert_eq!(failure.kind, "TimeoutException");
        assert_eq!(failure.result, json!({"success":true,"path":target}));
    }

    #[test]
    fn flow_screenshot_failure_preserves_the_original_file() {
        let cwd = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir_all(&cwd).unwrap();
        let target = cwd.join("image.png");
        fs::write(&target, b"before").unwrap();
        let command = HostCommand::Screenshot {
            platform: Platform::Ios,
            output: Some("image.png".into()),
        };
        let result = read(
            &command,
            &cwd,
            json!({"result":{"success":true,"pngBase64":"!"}}),
        )
        .unwrap();
        assert_eq!(result["success"], false);
        assert!(result["error"].as_str().unwrap().contains("invalid base64"));
        assert!(result.get("path").is_none());
        assert_eq!(fs::read(target).unwrap(), b"before");
        fs::remove_dir_all(cwd).unwrap();
    }

    fn wait() -> HostCommand {
        HostCommand::inspection(
            Platform::Ios,
            InspectionKind::Wait { gone: true },
            Some(&json!({"text":"Save", "timeoutMs":1500})),
            InspectionOutput::Text,
        )
        .unwrap()
    }

    #[test]
    fn flow_read_invalidates_only_failed_transports_after_admission() {
        use std::io::{BufRead, BufReader};
        for dispatch in [true, false] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let http = HostHttp::new(listener.local_addr().unwrap()).unwrap();
            let _keep_open = (!dispatch).then(|| listener.try_clone().unwrap());
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                for line in BufReader::new(&socket).lines() {
                    if line.unwrap().is_empty() {
                        break;
                    }
                }
                drop(listener);
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .unwrap();
            });
            let cleaned = std::cell::Cell::new(false);
            let result = flow_read(
                &wait(),
                RpcSession {
                    http: &http,
                    invalidate: Some(&|| cleaned.set(true)),
                },
                Path::new("."),
                Path::new("."),
                Instant::now() + Duration::from_secs(2),
                &AtomicBool::new(false),
                &|| dispatch,
            );
            server.join().unwrap();
            assert_eq!(
                result.unwrap_err().kind,
                if dispatch {
                    "IOException"
                } else {
                    "InterruptedException"
                }
            );
            assert_eq!(cleaned.get(), dispatch);
        }
    }

    #[test]
    fn flow_read_checks_readiness_before_polling() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let http = HostHttp::new(listener.local_addr().unwrap()).unwrap();
        drop(listener);
        for expired in [true, false] {
            let deadline = Instant::now()
                + if expired {
                    Duration::ZERO
                } else {
                    Duration::from_secs(2)
                };
            let error = flow_read(
                &wait(),
                RpcSession {
                    http: &http,
                    invalidate: None,
                },
                Path::new("."),
                Path::new("."),
                deadline,
                &AtomicBool::new(false),
                &|| unreachable!(),
            )
            .unwrap_err();
            if expired {
                assert_eq!(error.kind, "TimeoutException");
            } else {
                assert_eq!(error.code, 3);
            }
        }
    }

    #[test]
    fn poll_trace_distinguishes_matches_from_returned_flow_failures() {
        let path = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let session = crate::trace::Session::open(&path, "cli", "test", Instant::now()).unwrap();
        let cases = [
            (json!({"result":{"found":false}}), "returned", "success"),
            (
                json!({"result":{"success":false,"found":false,"satisfied":true}}),
                "returned",
                "failure",
            ),
            (
                json!({"error":{"code":-1,"message":"blocked"}}),
                "returned",
                "failure",
            ),
            (json!({"result":{"found":null}}), "thrown", "unknown"),
        ];
        for (body, outcome, _) in &cases {
            let trace = session.invocation("flow", Some(Platform::Ios)).unwrap();
            let result = read_healthy(
                &wait(),
                Path::new("."),
                Path::new("."),
                Instant::now() + Duration::from_secs(2),
                &AtomicBool::new(false),
                Some(&trace),
                |_, _| Ok(body.to_string().into_bytes()),
            );
            assert_eq!(result.is_err(), *outcome == "thrown");
            trace.finish(0);
        }
        assert!(session.close());
        let contents = fs::read_to_string(&path).unwrap();
        fs::remove_file(path).unwrap();
        let events: Vec<Value> = contents
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let polls = events
            .iter()
            .filter(|event| event["stage"] == "poll")
            .map(|event| (&event["outcome"], &event["operationOutcome"]))
            .collect::<Vec<_>>();
        assert_eq!(polls.len(), cases.len());
        for ((outcome, operation), (_, expected, expected_operation)) in
            polls.into_iter().zip(cases)
        {
            assert_eq!(outcome, expected);
            assert_eq!(operation, expected_operation);
        }
        assert!(
            events
                .iter()
                .filter(|event| event["stage"] == "invocation")
                .all(|event| event["operationOutcome"] == "unknown")
        );
    }

    #[test]
    fn flow_read_polls_with_one_deadline_and_returns_structured_results() {
        let outer = Instant::now() + Duration::from_secs(1);
        let mut polls = 0;
        let result = read_healthy(
            &wait(),
            Path::new("."),
            Path::new("."),
            outer,
            &AtomicBool::new(false),
            None,
            |deadline, _| {
                assert_eq!(deadline, outer);
                polls += 1;
                Ok(json!({"result":{"found":polls == 1}})
                    .to_string()
                    .into_bytes())
            },
        )
        .unwrap();
        assert_eq!(polls, 2);
        assert_eq!(
            result,
            json!({"found":false,"condition":"gone","satisfied":true})
        );
    }

    #[test]
    fn flow_read_expires_without_an_extra_poll() {
        let mut polls = 0;
        let error = read_healthy(
            &wait(),
            Path::new("."),
            Path::new("."),
            Instant::now() + Duration::from_millis(150),
            &AtomicBool::new(false),
            None,
            |_, _| {
                polls += 1;
                Ok(br#"{"result":{"found":true}}"#.to_vec())
            },
        )
        .unwrap_err();
        assert_eq!(polls, 1);
        assert_eq!(error.kind, "TimeoutException");
    }
}
