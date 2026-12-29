use crate::host_daemon::{Fences, Request};
use crate::host_flow;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use visiontest::host_cli::{HostCommand, parse_command};
use visiontest::host_operations::{OperationFailure, OperationStop, execute_operation_if};
use visiontest::host_process::run_inventory;
use visiontest::management::{self, Mode, Operation};
use visiontest::read_operations::Platform;
use visiontest::target_admission::{AdmissionError, admit_target_for};
use visiontest::trace::{Span, Stage};

pub fn finish_span(span: &Span, code: u8, stop: Option<OperationStop>) {
    match stop {
        Some(OperationStop::Timeout) => span.timeout(),
        Some(OperationStop::Cancelled) => span.cancelled(),
        None => span.finish(code),
    }
}

pub struct ExecutionOutput {
    pub streams: (u8, String, String),
    pub stop: Option<OperationStop>,
    pub received_reply: bool,
}

enum Prepared {
    Command(HostCommand),
    Flow(host_flow::Flow, Instant),
}

pub struct Job {
    prepared: Prepared,
    cwd: std::path::PathBuf,
    environment: BTreeMap<String, String>,
    routing: BTreeMap<String, String>,
}

impl Job {
    pub fn queue_deadline(&self, cutoff: Instant) -> Instant {
        match &self.prepared {
            Prepared::Flow(_, deadline) => cutoff.min(*deadline),
            Prepared::Command(_) => cutoff,
        }
    }

    pub fn expired(self, cancelled: &AtomicBool) -> ExecutionOutput {
        let message = "Daemon queue wait expired before execution";
        match self.prepared {
            Prepared::Command(_) => ExecutionOutput {
                stop: Some(OperationStop::Timeout),
                streams: (1, String::new(), message.into()),
                received_reply: false,
            },
            Prepared::Flow(flow, deadline) => flow.run(
                cancelled,
                deadline,
                |_| {
                    Err(OperationFailure {
                        code: 1,
                        stop: Some(OperationStop::Timeout),
                        http_status: None,
                        mcp_failure: None,
                        received_reply: false,
                        uncertain: false,
                        message: message.into(),
                    })
                },
                &|| false,
                || {},
                host_flow::RunContext::default(),
            ),
        }
    }
}

pub fn prepare(
    request: &Value,
    cancelled: &dyn Fn() -> bool,
    read_input: &mut dyn FnMut() -> anyhow::Result<Vec<u8>>,
) -> Result<Job, OperationFailure> {
    let invalid = || OperationFailure {
        code: 1,
        stop: None,
        http_status: None,
        mcp_failure: None,
        received_reply: false,
        uncertain: false,
        message: "Invalid daemon execution request".into(),
    };
    let args: Vec<String> =
        serde_json::from_value(request["arguments"].clone()).map_err(|_| invalid())?;
    let cwd = request["cwd"]
        .as_str()
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .filter(|path| !path.as_os_str().as_encoded_bytes().contains(&0))
        .ok_or_else(invalid)?;
    let environment: BTreeMap<String, String> =
        serde_json::from_value(request["environment"].clone()).map_err(|_| invalid())?;
    if environment
        .iter()
        .any(|(key, value)| key.is_empty() || key.contains(['=', '\0']) || value.contains('\0'))
    {
        return Err(invalid());
    }
    let routing = if let Some(value) = request.get("routingProperties") {
        serde_json::from_value::<BTreeMap<String, String>>(value.clone()).map_err(|_| invalid())?
    } else {
        BTreeMap::new()
    };
    if routing.keys().any(|key| key != "ANDROID_ADB_SERVER_PORT") {
        return Err(invalid());
    }
    let prepared = if args.first().is_some_and(|arg| arg == "flow") {
        let usage = |error: anyhow::Error| OperationFailure {
            code: host_flow::preflight_code(&error),
            message: format!("{error:#}"),
            stop: None,
            http_status: None,
            mcp_failure: None,
            received_reply: false,
            uncertain: false,
        };
        let mut flow = host_flow::parse(&args).map_err(usage)?;
        flow.invalidate_session = Some(management::cleanup);
        flow.prepare(cwd, cancelled, read_input).map_err(usage)?;
        let deadline = flow.deadline();
        Prepared::Flow(flow, deadline)
    } else {
        Prepared::Command(parse_command(&args).map_err(|error| OperationFailure {
            code: error.code,
            message: error.message,
            stop: None,
            http_status: None,
            mcp_failure: None,
            received_reply: false,
            uncertain: false,
        })?)
    };
    Ok(Job {
        prepared,
        cwd: cwd.to_owned(),
        environment,
        routing,
    })
}

pub fn execute(job: Job, request: &Request, fences: &Fences) -> ExecutionOutput {
    let command = matches!(job.prepared, Prepared::Command(_));
    let mut output = with_warnings(|warn| dispatch(job, request, fences, warn));
    // A disconnect during evidence or recording cleanup cannot replace a flow's primary failure.
    if command && output.stop.is_none() && request.cancelled.load(Ordering::Acquire) {
        output.stop = Some(OperationStop::Cancelled);
    }
    output
}

fn with_warnings(
    run: impl FnOnce(&dyn Fn(&str)) -> Result<ExecutionOutput, OperationFailure>,
) -> ExecutionOutput {
    let warnings = std::cell::RefCell::new(String::new());
    let mut output = run(&|message| {
        let mut warnings = warnings.borrow_mut();
        warnings.push_str(message);
        warnings.push('\n');
    })
    .unwrap_or_else(ExecutionOutput::from);
    output.streams.2.insert_str(0, &warnings.into_inner());
    output
}

fn finish_admission(
    admission: Result<Option<String>, AdmissionError>,
    request: &Request,
    accepted: impl FnOnce(&Option<String>),
    cleanup: impl FnOnce(),
) -> Result<Option<String>, OperationFailure> {
    let failure = |error: AdmissionError, stop| OperationFailure {
        code: error.exit_code(),
        stop,
        http_status: None,
        mcp_failure: None,
        received_reply: false,
        uncertain: false,
        message: error.to_string(),
    };
    if !request.can_send() {
        return Err(failure(
            AdmissionError::Rejected("Request cancelled".into()),
            Some(OperationStop::Cancelled),
        ));
    }
    admission.inspect(accepted).map_err(|error| {
        cleanup();
        let stop = error.stop();
        failure(error, stop)
    })
}

impl From<OperationFailure> for ExecutionOutput {
    fn from(error: OperationFailure) -> Self {
        Self {
            stop: error.stop,
            streams: (error.code, String::new(), error.message),
            received_reply: error.received_reply,
        }
    }
}

fn dispatch(
    job: Job,
    request: &Request,
    fences: &Fences,
    warn: &dyn Fn(&str),
) -> Result<ExecutionOutput, OperationFailure> {
    let cancelled = &request.cancelled;
    let Job {
        prepared,
        cwd,
        environment,
        routing,
    } = job;
    let cwd = cwd.as_path();
    let (platform, mutation) = match &prepared {
        Prepared::Command(command) => (command.platform(), command.is_action()),
        Prepared::Flow(flow, _) => (flow.platform, flow.mutates_device()),
    };
    let fence = fences.platform(platform);
    let recording = matches!(&prepared, Prepared::Flow(flow, _) if flow.recording_requested());
    let diagnostics = matches!(&prepared,Prepared::Command(HostCommand::Management{op,..}) if !op.requires_target(platform));
    let admit = |deadline: Option<Instant>| {
        if mutation && fence.load(Ordering::Acquire) {
            return Err(OperationFailure {
                message: "Platform fenced after an uncertain action. Restart the native backend and daemon before further actions.".into(),
                code: 1, stop: None, http_status: None, mcp_failure: None, received_reply: false, uncertain: false,
            });
        }
        let admission = if diagnostics {
            match platform {
                Platform::Android => {
                    visiontest::target_admission::check_adb_routing(&environment, &routing)
                        .map(|_| None)
                }
                Platform::Ios => Ok(None),
            }
        } else {
            let discovery = request
                .trace
                .as_ref()
                .map(|t| t.child(Stage::DeviceDiscovery));
            let result = admit_target_for(
                platform,
                cwd,
                &environment,
                &routing,
                recording,
                |program, args| {
                    let stage = match platform {
                        Platform::Android => Stage::Adb,
                        Platform::Ios => Stage::Simctl,
                    };
                    let output = management::trace_output(discovery.as_ref(), stage, || {
                        run_inventory(
                            program,
                            args,
                            cwd,
                            &environment,
                            deadline.map_or_else(
                                || Instant::now() + Duration::from_secs(5),
                                |end| end.min(Instant::now() + Duration::from_secs(5)),
                            ),
                            cancelled,
                        )
                    })
                    .map_err(AdmissionError::Inventory)?;
                    if !output.status.success() {
                        return Err(AdmissionError::Rejected(format!(
                            "Daemon target inventory failed: {}",
                            String::from_utf8_lossy(&output.stderr)
                        )));
                    }
                    Ok(String::from_utf8_lossy(&output.stdout).into())
                },
            )
            .map(Some);
            if let Some(span) = discovery {
                let error = result.as_ref().err();
                finish_span(
                    &span,
                    u8::from(error.is_some()),
                    error.and_then(AdmissionError::stop),
                );
            }
            result
        };
        finish_admission(
            admission,
            request,
            |target| {
                management::check_config(cwd, &environment);
                if let Some(target) = target {
                    management::admit(platform, target)
                }
            },
            management::cleanup,
        )
    };
    Ok(match prepared {
        Prepared::Flow(flow, deadline) => flow.run(
            cancelled,
            deadline,
            |startup| admit(Some(startup)),
            &|| request.can_send(),
            || {
                management::cleanup();
                fence.store(true, Ordering::Release);
            },
            host_flow::RunContext {
                environment: Some(&environment),
                trace: request.trace.as_ref(),
            },
        ),
        Prepared::Command(command) => {
            let target = admit(None)?;
            let stdout = run_operation(
                command,
                cwd,
                cancelled,
                || request.can_send(),
                &environment,
                CliMode::Daemon(target.as_deref(), warn),
                request.trace.as_ref(),
            )
            .inspect_err(|error| {
                if error.uncertain {
                    management::cleanup();
                    fence.store(true, Ordering::Release);
                }
            })?;
            ExecutionOutput {
                stop: None,
                streams: command_output(stdout, mutation, crate::protocol::OUTPUT),
                received_reply: mutation,
            }
        }
    })
}

pub enum CliMode<'a> {
    Standalone,
    Daemon(Option<&'a str>, &'a dyn Fn(&str)),
}

pub fn run_operation(
    command: HostCommand,
    cwd: &Path,
    cancelled: &AtomicBool,
    can_send: impl Fn() -> bool,
    environment: &BTreeMap<String, String>,
    mode: CliMode<'_>,
    trace: Option<&visiontest::trace::Span>,
) -> Result<String, OperationFailure> {
    let budget = if matches!(
        command,
        HostCommand::Management {
            op: Operation::Start
                | Operation::Install
                | Operation::List
                | Operation::Info(_)
                | Operation::Launch(_),
            ..
        }
    ) {
        200
    } else if matches!(
        command,
        HostCommand::Action {
            action: visiontest::actions::Action::Element(_),
            ..
        }
    ) {
        45
    } else {
        35
    };
    let print_warning = |message: &str| {
        use std::io::Write;
        let _ = writeln!(std::io::stderr().lock(), "{message}");
    };
    let (mode, target, warn) = match mode {
        CliMode::Standalone => (Mode::Standalone, None, &print_warning as &dyn Fn(&str)),
        CliMode::Daemon(target, warn) => (Mode::Daemon, target, warn),
    };
    let operation = trace.map(|t| t.child(visiontest::trace::Stage::Operation));
    let ctx = management::Context {
        trace: operation.as_ref(),
        warn,
        platform: command.platform(),
        cwd,
        environment,
        target,
        mode,
        deadline: Instant::now() + Duration::from_secs(budget),
        cancelled,
        fenced: false,
        can_send: &can_send,
    };
    let result = execute_operation_if(command, &ctx).map_err(|mut error| {
        if error.code == 3 {
            error.message =
                "Automation server is not running. Run 'start_automation_server' first.".into();
        }
        error
    });
    if let Some(span) = operation {
        match &result {
            Ok(_) => span.finish(0),
            Err(error) => finish_span(&span, error.code, error.stop),
        }
    }
    result
}

// The daemon adds a final newline when needed. A confirmed action must not
// fall through to the generic output-limit error or trigger a platform fence.
fn command_output(stdout: String, action: bool, limit: usize) -> (u8, String, String) {
    if action && crate::host_daemon::output_size(&stdout) > limit {
        return (
            1,
            String::new(),
            "Action reply received but could not be printed within the daemon output limit. Please do not replay the action to recover the output.".into(),
        );
    }
    (0, stdout, String::new())
}

#[cfg(test)]
mod tests {
    #[test]
    fn flow_admission_preserves_cancellation_for_pending_eof_and_cancelled_requests() {
        for pending_eof in [true, false] {
            let (request, client) = Request::test_pair();
            let job = prepare(
                &serde_json::json!({
                    "arguments": ["flow", "-p", "android", "--step", "press_home", "--json"],
                    "cwd": "/",
                    "environment": {"ANDROID_ADB_SERVER_PORT": "invalid"}
                }),
                &|| false,
                &mut || unreachable!(),
            )
            .unwrap();
            if pending_eof {
                drop(client);
                assert!(!request.cancelled.load(Ordering::Acquire));
            } else {
                request.cancelled.store(true, Ordering::Release);
            }
            let output = execute(job, &request, &Fences::default());
            let (code, stdout, stderr) = output.streams;
            let report: Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(code, 1);
            assert_eq!(stderr, "Request cancelled");
            assert_eq!(report["error"]["type"], "AdmissionError");
            assert_eq!(report["steps"][0]["status"], "skipped");
            assert_eq!(output.stop, Some(OperationStop::Cancelled));
        }
    }

    #[test]
    fn disconnected_admission_skips_session_updates_and_cleanup() {
        let (request, client) = Request::test_pair();
        drop(client);
        assert!(!request.cancelled.load(Ordering::Acquire));
        for admission in [
            Ok(Some("A".into())),
            Err(AdmissionError::Rejected("failed".into())),
        ] {
            let result = finish_admission(
                admission,
                &request,
                |_| panic!("updated"),
                || panic!("cleaned"),
            );
            assert!(result.is_err());
        }
    }

    #[test]
    fn cancelled_admission_skips_session_updates_and_cleanup() {
        let (request, _client) = Request::test_pair();
        request.cancelled.store(true, Ordering::Release);
        assert!(
            finish_admission(
                Err(AdmissionError::Rejected("cancelled".into())),
                &request,
                |_| panic!(),
                || panic!()
            )
            .is_err()
        );
        assert!(
            finish_admission(Ok(Some("A".into())), &request, |_| panic!(), || panic!()).is_err()
        );
        request.cancelled.store(false, Ordering::Release);
        let mut cleaned = false;
        assert!(
            finish_admission(
                Err(AdmissionError::Rejected("failed".into())),
                &request,
                |_| panic!(),
                || cleaned = true
            )
            .is_err()
        );
        assert!(cleaned);
    }

    #[test]
    fn daemon_warnings_precede_errors_and_leave_stdout_intact() {
        for code in [0, 1] {
            let output = with_warnings(|warn| {
                warn("missing override");
                if code == 0 {
                    Ok(ExecutionOutput {
                        stop: None,
                        streams: (0, "ok".into(), String::new()),
                        received_reply: true,
                    })
                } else {
                    Err(OperationFailure {
                        code,
                        message: "failed".into(),
                        uncertain: false,
                        stop: None,
                        http_status: None,
                        mcp_failure: None,
                        received_reply: false,
                    })
                }
            });
            assert_eq!(output.streams.0, code);
            assert_eq!(output.streams.1, if code == 0 { "ok" } else { "" });
            assert_eq!(
                output.streams.2,
                if code == 0 {
                    "missing override\n"
                } else {
                    "missing override\nfailed"
                }
            );
        }
    }

    use super::*;

    #[test]
    fn action_output_counts_only_a_missing_newline_and_uses_bytes() {
        for text in ["abc", "abc\n"] {
            assert_eq!(
                command_output(text.into(), true, 4),
                (0, text.into(), String::new())
            );
        }
        for text in ["abcd", "éé", "abcd\n"] {
            let (code, stdout, stderr) = command_output(text.into(), true, 4);
            assert_eq!(code, 1);
            assert!(stdout.is_empty());
            assert!(stderr.contains("do not replay"));
        }
    }
}
