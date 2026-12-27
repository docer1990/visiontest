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
    pub kind: &'static str,
    pub code: u8,
    pub message: String,
}

impl FlowReadFailure {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            code: 1,
            message: message.into(),
        }
    }

    fn protocol(error: anyhow::Error) -> Self {
        Self::new("CommandExecutionException", error.to_string())
    }
}

impl From<HttpError> for FlowReadFailure {
    fn from(error: HttpError) -> Self {
        let kind = match error {
            HttpError::Deadline { .. } => "TimeoutException",
            HttpError::Cancelled { .. } => "InterruptedException",
            HttpError::Status { .. } => "CommandExecutionException",
            HttpError::Transport { .. } | HttpError::BodyTooLarge => "IOException",
        };
        Self::new(kind, error.to_string())
    }
}

fn check_budget(deadline: Instant, cancelled: &AtomicBool) -> Result<(), FlowReadFailure> {
    if cancelled.load(Ordering::Acquire) {
        return Err(FlowReadFailure::new(
            "InterruptedException",
            "Flow execution cancelled",
        ));
    }
    if Instant::now() >= deadline {
        return Err(FlowReadFailure::new(
            "TimeoutException",
            "Flow execution deadline exceeded",
        ));
    }
    Ok(())
}

pub fn flow_read(
    command: &HostCommand,
    backend: &HostHttp,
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
    let readiness = check_health(command.platform(), backend, deadline, cancelled);
    check_budget(deadline, cancelled)?;
    readiness.map_err(|error| FlowReadFailure {
        kind: "CliExit",
        code: error.code,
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
        |limit| send_rpc_if(backend, &request, limit, cancelled, can_send),
    )
}

fn read_healthy(
    command: &HostCommand,
    cwd: &Path,
    artifacts: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
    trace: Option<&Span>,
    mut send: impl FnMut(Instant) -> Result<Vec<u8>, HttpError>,
) -> Result<Value, FlowReadFailure> {
    if let HostCommand::Inspection(inspection) = command
        && matches!(inspection.operation, Operation::Wait { .. })
    {
        return poll(inspection, deadline, cancelled, trace, send, |raw, gone| {
            inspection.flow_wait(raw, gone)
        })
        .map_err(|error| match error {
            PollError::Timeout(message) => FlowReadFailure::new("TimeoutException", message),
            PollError::Protocol(error) => FlowReadFailure::protocol(error),
            PollError::Http(error) => error.into(),
            PollError::Cancelled => {
                FlowReadFailure::new("InterruptedException", "Flow execution cancelled")
            }
        });
    }
    let raw = send(rpc_deadline(command, deadline))?;
    check_budget(deadline, cancelled)?;
    let result = trace_result(trace, Stage::ResponseProcess, |span| {
        let result = match command {
            HostCommand::Inspection(inspection) => inspection
                .structured_result(&raw)
                .map_err(FlowReadFailure::protocol)?,
            HostCommand::Hierarchy { .. } => save_hierarchy(&raw, artifacts)?,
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
                match save_screenshot_traced(*platform, &raw, &path, span) {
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
        if let Some(span) = span {
            span.operation_outcome(result["success"] == true);
        }
        Ok(result)
    })?;
    check_budget(deadline, cancelled)?;
    Ok(result)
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
            |_| Ok(body.to_string().into_bytes()),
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
                &http,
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
            |deadline| {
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
            |_| {
                polls += 1;
                Ok(br#"{"result":{"found":true}}"#.to_vec())
            },
        )
        .unwrap_err();
        assert_eq!(polls, 1);
        assert_eq!(error.kind, "TimeoutException");
    }
}
