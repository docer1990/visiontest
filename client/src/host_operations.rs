use crate::host_cli::HostCommand;
use crate::host_http::{HostHttp, HttpError};
use crate::inspection::{Inspection, InspectionOutput, Operation, WaitCompletion};
use crate::read_operations::Platform;
use crate::trace::{Metric, Span, Stage};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

mod flow_read;
pub use flow_read::{FlowReadFailure, flow_read};

use crate::trace::trace_result;

#[derive(Debug)]
pub enum McpFailure {
    WaitTimeout,
    WaitProtocol,
    AdbInit,
}

impl McpFailure {
    pub fn render(self, message: &str) -> String {
        match self {
            Self::WaitTimeout => format!("Operation timed out: {message} [Code: ERR_TIMEOUT]"),
            Self::WaitProtocol => {
                format!("Command execution failed (code: -1): {message} [Code: ERR_CMD_FAILED]")
            }
            Self::AdbInit => format!("ADB initialization failed: {message} [Code: ERR_ADB_INIT]"),
        }
    }
}

/// Evidence for one failed operation. Only a validated action reply confirms
/// an action. A stop cause alone says nothing about dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureState {
    BeforeDispatch,
    Read,
    ConfirmedAction,
    /// A management command exited with a status, without a native RPC reply.
    ConfirmedProcess,
    UncertainMutation,
}

impl FailureState {
    pub fn for_action(error: &HttpError) -> Self {
        if error.possibly_dispatched() {
            Self::UncertainMutation
        } else {
            Self::BeforeDispatch
        }
    }

    pub fn requires_fence(self) -> bool {
        self == Self::UncertainMutation
    }

    pub fn replies(self) -> ActionReplies {
        if self == Self::ConfirmedAction {
            ActionReplies::Received
        } else {
            ActionReplies::None
        }
    }

    pub fn diagnostic(self, mut message: String) -> String {
        if self.requires_fence() {
            message.push_str("; action outcome is uncertain, do not replay");
        }
        message
    }

    pub fn flow_status(self) -> (&'static str, &'static str) {
        if self.requires_fence() {
            ("uncertain", "unknown")
        } else {
            ("failed", "confirmed")
        }
    }

    pub fn trace_outcome(self) -> Option<bool> {
        (!self.requires_fence()).then_some(false)
    }
}

/// Evidence for the whole execution. A later uncertain mutation cannot
/// erase an earlier confirmed reply, even if the output stream closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionReplies {
    None,
    Received,
}

impl ActionReplies {
    pub fn include(&mut self, other: Self) {
        if other == Self::Received {
            *self = other;
        }
    }

    pub fn received(self) -> bool {
        self == Self::Received
    }
}

/// Thrown failures only. Normally returned native failures remain in Ok.
#[derive(Debug)]
pub struct OperationFailure {
    state: FailureState,
    pub mcp_failure: Option<McpFailure>,
    pub code: u8,
    pub stop: Option<OperationStop>,
    pub http_status: Option<u16>,
    pub message: String,
}

impl OperationFailure {
    fn new(state: FailureState, code: u8, message: impl Into<String>) -> Self {
        Self {
            state,
            code,
            message: state.diagnostic(message.into()),
            stop: None,
            http_status: None,
            mcp_failure: None,
        }
    }

    pub fn before_dispatch(code: u8, message: impl Into<String>) -> Self {
        Self::new(FailureState::BeforeDispatch, code, message)
    }

    pub fn confirmed_action(message: impl Into<String>) -> Self {
        Self::new(FailureState::ConfirmedAction, 1, message)
    }

    pub fn uncertain_mutation(message: impl Into<String>) -> Self {
        Self::new(FailureState::UncertainMutation, 1, message)
    }

    pub(crate) fn read(message: impl Into<String>) -> Self {
        Self::new(FailureState::Read, 1, message)
    }

    pub(crate) fn confirmed_process(message: impl Into<String>) -> Self {
        Self::new(FailureState::ConfirmedProcess, 1, message)
    }

    pub(crate) fn adb_init(stop: Option<OperationStop>) -> Self {
        Self {
            stop,
            mcp_failure: Some(McpFailure::AdbInit),
            ..Self::read("Unable to start ADB")
        }
    }

    pub fn state(&self) -> FailureState {
        self.state
    }

    pub fn with_stop(mut self, stop: Option<OperationStop>) -> Self {
        self.stop = stop;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationStop {
    Timeout,
    Cancelled,
}

impl OperationStop {
    pub fn from_inventory(error: &anyhow::Error) -> Option<Self> {
        use crate::host_process::InventoryStop;
        match error.downcast_ref::<InventoryStop>()? {
            InventoryStop::Cancelled => Some(Self::Cancelled),
            InventoryStop::Timeout => Some(Self::Timeout),
        }
    }

    pub fn from_http(error: &HttpError) -> Option<Self> {
        match error {
            HttpError::Deadline { .. } => Some(Self::Timeout),
            HttpError::Cancelled { .. } => Some(Self::Cancelled),
            _ => None,
        }
    }
}

impl HttpError {
    pub fn flow_kind(&self) -> &'static str {
        match self {
            Self::Deadline { .. } => "TimeoutException",
            Self::Cancelled { .. } => "InterruptedException",
            Self::Status { .. } => "CommandExecutionException",
            Self::Transport { .. } | Self::BodyTooLarge => "IOException",
        }
    }
}

pub struct RpcSession<'a> {
    pub http: &'a HostHttp,
    pub invalidate: Option<&'a dyn Fn()>,
}

fn invalidates_session(error: &HttpError) -> bool {
    !matches!(
        error,
        HttpError::Cancelled {
            possibly_dispatched: false
        }
    )
}

pub fn execute_operation_if(
    command: HostCommand,
    ctx: &crate::management::Context<'_>,
) -> Result<String, OperationFailure> {
    if let HostCommand::Management { op, json, .. } = command {
        return ctx.execute(&op, json);
    }
    let (cwd, deadline, cancelled, can_send) = (ctx.cwd, ctx.deadline, ctx.cancelled, ctx.can_send);
    let platform = command.platform();
    let http = HostHttp::traced(platform, ctx.trace)
        .map_err(|error| OperationFailure::before_dispatch(1, error.to_string()))?;
    check_health(platform, &http, deadline, cancelled)?;
    let session = RpcSession {
        http: &http,
        invalidate: (ctx.mode == crate::management::Mode::Daemon)
            .then_some(&crate::management::cleanup),
    };
    let request = command.request();
    execute_healthy(
        command,
        cwd,
        deadline,
        cancelled,
        ctx.trace,
        |deadline, parent| send_rpc_if(&session, &request, deadline, cancelled, can_send, parent),
    )
}

pub fn check_health(
    platform: Platform,
    http: &HostHttp,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<(), OperationFailure> {
    let healthy = http.health(
        deadline.min(Instant::now() + Duration::from_secs(5)),
        cancelled,
    );
    if cancelled.load(Ordering::Relaxed) {
        return Err(OperationFailure::before_dispatch(1, "Request cancelled")
            .with_stop(Some(OperationStop::Cancelled)));
    }
    if !matches!(healthy, Ok(true)) {
        return Err(OperationFailure::before_dispatch(
            3,
            match platform {
                Platform::Android => {
                    "Automation server is not running. Use 'start_automation_server' first."
                }
                Platform::Ios => {
                    "iOS automation server is not running. Use 'ios_start_automation_server' first."
                }
            },
        )
        .with_stop(healthy.as_ref().err().and_then(OperationStop::from_http)));
    }
    Ok(())
}

fn http_failure(error: HttpError, action: bool) -> OperationFailure {
    let state = if action {
        FailureState::for_action(&error)
    } else {
        FailureState::Read
    };
    OperationFailure {
        stop: OperationStop::from_http(&error),
        http_status: match &error {
            HttpError::Status { code, .. } => Some(*code),
            _ => None,
        },
        ..OperationFailure::new(state, 1, error.to_string())
    }
}

pub fn rpc_deadline(command: &HostCommand, outer: Instant) -> Instant {
    let timeout = match command {
        HostCommand::Action {
            action: crate::actions::Action::Element(_),
            params,
            ..
        } => params["timeoutMs"]
            .as_u64()
            .map(|ms| Duration::from_millis(ms + 10_000)),
        _ => None,
    };
    outer.min(Instant::now() + timeout.unwrap_or(Duration::from_secs(30)))
}

fn execute_healthy(
    command: HostCommand,
    cwd: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
    trace: Option<&Span>,
    mut send: impl FnMut(Instant, Option<&Span>) -> Result<Vec<u8>, HttpError>,
) -> Result<String, OperationFailure> {
    if let HostCommand::Inspection(inspection) = &command
        && inspection.is_wait()
    {
        return match poll(inspection, deadline, cancelled, trace, send, |raw, gone| {
            Ok(inspection
                .match_wait(raw, gone)?
                .map(WaitCompletion::Matched))
        }) {
            Ok(output) => {
                if let Some(trace) = trace {
                    trace.operation_outcome(true);
                }
                Ok(output)
            }
            Err(PollError::Timeout(message)) => Err(OperationFailure {
                mcp_failure: Some(McpFailure::WaitTimeout),
                ..OperationFailure::read(message).with_stop(Some(OperationStop::Timeout))
            }),
            Err(PollError::Protocol(error)) => Err(OperationFailure {
                mcp_failure: Some(McpFailure::WaitProtocol),
                ..OperationFailure::read(error.to_string())
            }),
            Err(PollError::Http(error)) => Err(http_failure(error, false)),
            Err(PollError::Cancelled) => Err(OperationFailure::read("Request cancelled")
                .with_stop(Some(OperationStop::Cancelled))),
        };
    }
    let action = command.is_action();
    let raw = send(rpc_deadline(&command, deadline), trace)
        .map_err(|error| http_failure(error, action))?;
    let mcp_action = matches!(
        &command,
        HostCommand::Action {
            output: crate::actions::ActionOutput::Mcp,
            ..
        }
    );
    let mcp_inspection = matches!(&command, HostCommand::Inspection(inspection) if inspection.output == InspectionOutput::Mcp);
    match command.render_traced(&raw, cwd, trace) {
        Ok(result) => Ok(result),
        Err(error) if error.is::<crate::host_cli::ConfirmedTapFailure>() => protocol_failure(
            mcp_action,
            OperationFailure::confirmed_action(error.to_string()),
        ),
        Err(error) if action => Err(OperationFailure::uncertain_mutation(error.to_string())),
        Err(error) => protocol_failure(mcp_inspection, OperationFailure::read(error.to_string())),
    }
}

fn protocol_failure(mcp: bool, error: OperationFailure) -> Result<String, OperationFailure> {
    if mcp {
        Ok(format!(
            "Command execution failed (code: -1): {} [Code: ERR_CMD_FAILED]",
            error.message
        ))
    } else {
        Err(error)
    }
}

enum PollError {
    Timeout(String),
    Http(HttpError),
    Protocol(anyhow::Error),
    Cancelled,
}

fn poll<T>(
    inspection: &Inspection,
    outer_deadline: Instant,
    cancelled: &AtomicBool,
    trace: Option<&Span>,
    send: impl FnMut(Instant, Option<&Span>) -> Result<Vec<u8>, HttpError>,
    inspect: impl Fn(&[u8], bool) -> anyhow::Result<Option<WaitCompletion<T>>>,
) -> Result<T, PollError> {
    let span = trace.map(|parent| parent.child(Stage::Poll));
    let result = poll_until_matched(
        inspection,
        outer_deadline,
        cancelled,
        span.as_ref(),
        send,
        inspect,
    );
    if let Some(span) = span {
        match &result {
            Ok(completion) => {
                span.operation_outcome(matches!(completion, WaitCompletion::Matched(_)));
                span.finish(0);
            }
            Err(PollError::Timeout(_)) => span.timeout(),
            Err(PollError::Cancelled | PollError::Http(HttpError::Cancelled { .. })) => {
                span.cancelled()
            }
            Err(_) => span.finish(1),
        }
    }
    result.map(|completion| match completion {
        WaitCompletion::Matched(value) | WaitCompletion::Failed(value) => value,
    })
}

fn poll_until_matched<T>(
    inspection: &Inspection,
    outer_deadline: Instant,
    cancelled: &AtomicBool,
    trace: Option<&Span>,
    mut send: impl FnMut(Instant, Option<&Span>) -> Result<Vec<u8>, HttpError>,
    inspect: impl Fn(&[u8], bool) -> anyhow::Result<Option<WaitCompletion<T>>>,
) -> Result<WaitCompletion<T>, PollError> {
    let Operation::Wait { gone, timeout } = inspection.operation else {
        unreachable!("Only wait commands poll")
    };
    const INTERVAL: Duration = Duration::from_millis(500);
    let started = Instant::now();
    let deadline = outer_deadline.min(started + timeout);
    let timed_out = || {
        let condition = if gone { "still present" } else { "not found" };
        let message = format!(
            "Element {condition} after {}ms (waited up to {}ms; {})",
            started.elapsed().as_millis(),
            timeout.as_millis(),
            inspection.describe()
        );
        Err(PollError::Timeout(message))
    };
    let check_cancelled = || {
        if cancelled.load(Ordering::Acquire) {
            return Err(PollError::Cancelled);
        }
        Ok(())
    };
    loop {
        check_cancelled()?;
        if Instant::now() >= deadline {
            return timed_out();
        }
        if let Some(span) = trace {
            span.metric(Metric::PollCount, 1);
        }
        let raw = match send(deadline, trace) {
            Ok(raw) => raw,
            Err(HttpError::Deadline { .. }) => return timed_out(),
            Err(error) => return Err(PollError::Http(error)),
        };
        let result = trace_result(trace, Stage::ResponseProcess, |_| inspect(&raw, gone));
        check_cancelled()?;
        if Instant::now() >= deadline {
            return timed_out();
        }
        match result {
            Ok(Some(text)) => return Ok(text),
            Err(error) => return Err(PollError::Protocol(error)),
            Ok(None) => (),
        }
        let waiting = Instant::now();
        let next = waiting + INTERVAL;
        if next > deadline {
            return timed_out();
        }
        let delay = trace.map(|parent| parent.child(Stage::PollWait));
        while let Some(left) = next.checked_duration_since(Instant::now())
            && !cancelled.load(Ordering::Acquire)
        {
            std::thread::sleep(left.min(Duration::from_millis(25)));
        }
        if let (Some(parent), Some(delay)) = (trace, delay) {
            let elapsed = waiting.elapsed().as_nanos() as u64;
            parent.metric(Metric::WaitNs, elapsed);
            delay.metric(Metric::WaitNs, elapsed);
            check_cancelled()?;
            delay.finish(0);
        }
    }
}

pub fn send_rpc_if(
    session: &RpcSession<'_>,
    request: &serde_json::Value,
    deadline: Instant,
    cancelled: &AtomicBool,
    can_send: impl FnOnce() -> bool,
    trace: Option<&Span>,
) -> Result<Vec<u8>, HttpError> {
    let http = session.http;
    let prepare = trace.map(|trace| trace.child(Stage::RequestPrepare));
    let body = request.to_string();
    if let Some(prepare) = prepare {
        prepare.finish(0);
    }
    let raw = http
        .post_json_traced(body.as_bytes(), deadline, cancelled, can_send, trace)
        .inspect_err(|error| {
            if let Some(invalidate) = session.invalidate
                && invalidates_session(error)
            {
                invalidate();
            }
        })?;
    if let Some(parent) = trace {
        let response = parent.child(Stage::ResponseProcess);
        if let Some(success) = response_outcome(&raw) {
            response.operation_outcome(success);
        }
        response.finish(0);
    }
    Ok(raw)
}

fn response_outcome(raw: &[u8]) -> Option<bool> {
    // Bound trace-only parsing independently of the operation's own protocol checks.
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for &byte in raw {
        match byte {
            _ if escaped => escaped = false,
            b'\\' if quoted => escaped = true,
            b'"' => quoted = !quoted,
            b'[' | b'{' if !quoted => {
                depth += 1;
                if depth > 64 {
                    return None;
                }
            }
            b']' | b'}' if !quoted => depth = depth.checked_sub(1)?,
            _ => {}
        }
    }
    let body = crate::actions::parse_response_envelope(raw).ok()?;
    match (body.get("result"), body.get("error")) {
        (None, Some(error)) if error.is_object() => Some(false),
        (Some(result), None) => result["success"].as_bool(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_cancellation_before_rpc_dispatch_preserves_session() {
        assert!(!invalidates_session(&HttpError::Cancelled {
            possibly_dispatched: false
        }));
        assert!(invalidates_session(&HttpError::Cancelled {
            possibly_dispatched: true
        }));
        assert!(invalidates_session(&HttpError::Transport {
            source: anyhow::anyhow!("connection refused"),
            possibly_dispatched: false
        }));
    }

    use super::*;
    use crate::inspection::{InspectionKind, InspectionOutput};
    use serde_json::json;

    #[test]
    fn stopping_a_probe_preserves_the_cli_code_and_the_reason() {
        let http = HostHttp::for_platform(Platform::Android).unwrap();
        for (cancelled, code, stop) in [
            (true, 1, OperationStop::Cancelled),
            (false, 3, OperationStop::Timeout),
        ] {
            let error = check_health(
                Platform::Android,
                &http,
                Instant::now(),
                &AtomicBool::new(cancelled),
            )
            .unwrap_err();
            assert_eq!((error.code, error.stop), (code, Some(stop)));
        }
    }

    #[test]
    fn stop_causes_are_independent_of_dispatch_and_read_failures_never_fence() {
        for possibly_dispatched in [false, true] {
            for action in [false, true] {
                for (error, stop) in [
                    (
                        HttpError::Deadline {
                            possibly_dispatched,
                        },
                        OperationStop::Timeout,
                    ),
                    (
                        HttpError::Cancelled {
                            possibly_dispatched,
                        },
                        OperationStop::Cancelled,
                    ),
                ] {
                    let failure = http_failure(error, action);
                    let expected = match (action, possibly_dispatched) {
                        (false, _) => FailureState::Read,
                        (true, false) => FailureState::BeforeDispatch,
                        (true, true) => FailureState::UncertainMutation,
                    };
                    assert_eq!(failure.state(), expected);
                    assert_eq!(failure.stop, Some(stop));
                    assert_eq!(failure.state().replies(), ActionReplies::None);
                    assert_eq!(
                        failure.state().requires_fence(),
                        action && possibly_dispatched
                    );
                    assert_eq!(
                        failure.message.contains("do not replay"),
                        action && possibly_dispatched
                    );
                }
            }
        }
    }

    #[test]
    fn rpc_deadlines_preserve_action_uncertainty_and_ignore_error_prose() {
        for possibly_dispatched in [false, true] {
            let error = http_failure(
                HttpError::Deadline {
                    possibly_dispatched,
                },
                true,
            );
            assert_eq!(error.stop, Some(OperationStop::Timeout));
            assert_eq!(error.state().requires_fence(), possibly_dispatched);
        }
        let status = http_failure(
            HttpError::Status {
                code: 504,
                body: b"timeout: request cancelled".to_vec(),
            },
            false,
        );
        assert_eq!(status.stop, None);
        assert_eq!(status.http_status, Some(504));
    }

    #[test]
    fn trace_keeps_handled_screenshot_failures_as_returned_cli_results() {
        for (stage, response, message) in [
            ("screenshot.parse", json!({}), "response missing 'result'"),
            (
                "screenshot.parse",
                json!({"result":{"success":false,"error":"private"}}),
                "failed on the iOS automation server: private",
            ),
            (
                "screenshot.decode",
                json!({"result":{"success":true,"pngBase64":"!"}}),
                "invalid base64 PNG data",
            ),
            (
                "screenshot.write",
                json!({"result":{"success":true,"pngBase64":"AQID"}}),
                "unable to write PNG",
            ),
        ] {
            let cwd = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            let path = cwd.join("trace.jsonl");
            let session =
                crate::trace::Session::open(&path, "cli", "test", Instant::now()).unwrap();
            let invocation = session
                .invocation("screenshot", Some(Platform::Ios))
                .unwrap();
            let operation = invocation.child(Stage::Operation);
            let render = |trace| {
                HostCommand::Screenshot {
                    platform: Platform::Ios,
                    output: Some(".".into()), // Replacing a directory with a PNG must fail.
                }
                .render_traced(response.to_string().as_bytes(), &cwd, trace)
                .unwrap()
            };
            let output = render(Some(&operation));
            assert_eq!(output, render(None));
            assert!(output.contains(message), "{output}");
            operation.finish(0);
            invocation.finish(0);
            assert!(session.close());
            let text = std::fs::read_to_string(path).unwrap();
            std::fs::remove_dir_all(cwd).unwrap();
            assert!(!text.contains("private") && !text.contains("AQID"));
            let records: Vec<serde_json::Value> = text
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            for name in [stage, "operation"] {
                let event = records.iter().find(|r| r["stage"] == name).unwrap();
                assert_eq!(event["outcome"], "returned", "{event}");
                assert_eq!(event["operationOutcome"], "failure");
                assert!(event.get("errorCategory").is_none());
                assert!(event.get("metrics").is_none());
            }
        }
    }

    #[test]
    fn trace_measures_screenshot_stages_and_polling_without_recording_payloads() {
        let cwd = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let path = cwd.join("trace.jsonl");
        let session = crate::trace::Session::open(&path, "cli", "test", Instant::now()).unwrap();
        let screenshot = HostCommand::Screenshot {
            platform: Platform::Ios,
            output: Some("private.png".into()),
        };
        for (command, name) in [
            (screenshot, "screenshot"),
            (wait(true, None, InspectionOutput::Json), "wait_for_element"),
        ] {
            let trace = session.invocation(name, Some(Platform::Ios)).unwrap();
            let mut attempts = 0;
            execute_healthy(
                command,
                &cwd,
                Instant::now() + Duration::from_secs(3),
                &AtomicBool::new(false),
                Some(&trace),
                |_, _| {
                    let result = if name == "screenshot" {
                        json!({"success":true,"pngBase64":"AQID"})
                    } else {
                        attempts += 1;
                        json!({"found":attempts < 3})
                    };
                    Ok(json!({"result":result}).to_string().into_bytes())
                },
            )
            .unwrap();
            trace.finish(0);
        }
        assert!(session.close());
        let contents = std::fs::read_to_string(path).unwrap();
        std::fs::remove_dir_all(cwd).unwrap();
        assert!(
            !contents.contains("private.png")
                && !contents.contains("AQID")
                && !contents.contains("Save")
        );
        let events: Vec<serde_json::Value> = contents
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let stage = |name: &str| {
            events
                .iter()
                .find(|e| e["stage"] == name)
                .unwrap_or_else(|| panic!("Missing stage {name}"))
        };
        assert_eq!(stage("screenshot.parse")["outcome"], "returned");
        assert_eq!(stage("screenshot.decode")["metrics"]["decodedBytes"], 3);
        assert_eq!(stage("screenshot.write")["outcome"], "returned");
        for name in ["screenshot.parse", "screenshot.decode", "screenshot.write"] {
            assert_eq!(stage(name)["operationOutcome"], "success");
        }
        assert_eq!(stage("poll")["metrics"]["pollCount"], 3);
        assert_eq!(stage("poll")["operationOutcome"], "success");
        let waits: Vec<_> = events
            .iter()
            .filter(|e| e["stage"] == "poll.wait")
            .map(|e| e["metrics"]["waitNs"].as_u64().unwrap())
            .collect();
        assert_eq!(waits.len(), 2);
        assert!(waits.iter().all(|&wait| wait > 0));
        assert_eq!(
            stage("poll")["metrics"]["waitNs"],
            waits.iter().sum::<u64>()
        );
        assert_eq!(stage("response.process")["outcome"], "returned");
        assert!(
            events
                .iter()
                .filter(|e| e["stage"] == "invocation")
                .all(|e| e["operationOutcome"] == "success")
        );
    }

    fn wait(gone: bool, timeout: Option<u64>, output: InspectionOutput) -> HostCommand {
        let mut args = json!({"text":"Save", "bundleId":"app"});
        if let Some(timeout) = timeout {
            args["timeoutMs"] = json!(timeout);
        }
        HostCommand::inspection(
            Platform::Ios,
            InspectionKind::Wait { gone },
            Some(&args),
            output,
        )
        .unwrap()
    }

    fn run(
        command: HostCommand,
        cancelled: &AtomicBool,
        send: impl FnMut(Instant, Option<&Span>) -> Result<Vec<u8>, HttpError>,
    ) -> Result<String, String> {
        execute_healthy(
            command,
            Path::new("."),
            Instant::now() + Duration::from_secs(35),
            cancelled,
            None,
            send,
        )
        .map_err(|error| error.message)
    }

    #[test]
    fn waits_poll_until_each_requested_transition_with_one_shared_deadline() {
        for gone in [true, false] {
            let start = Instant::now();
            let mut polls = vec![];
            let output = run(
                wait(gone, None, InspectionOutput::Text),
                &AtomicBool::new(false),
                |deadline, _| {
                    polls.push(deadline);
                    let found = if polls.len() == 1 { gone } else { !gone };
                    Ok(json!({"result":{"found":found}}).to_string().into_bytes())
                },
            )
            .unwrap();
            assert_eq!(polls.len(), 2);
            assert_eq!(polls[0], polls[1]);
            assert!(
                polls[0] >= start + Duration::from_secs(10)
                    && polls[0] < start + Duration::from_secs(11)
            );
            assert!(start.elapsed() >= Duration::from_millis(500));
            assert_eq!(
                output,
                if gone {
                    "Element gone."
                } else {
                    "Element appeared."
                }
            );
        }
    }

    #[test]
    fn wait_preserves_the_outer_deadline_and_rejects_late_replies() {
        let deadline = Instant::now() + Duration::from_millis(10);
        let result = execute_healthy(
            wait(true, None, InspectionOutput::Text),
            Path::new("."),
            deadline,
            &AtomicBool::new(false),
            None,
            |limit, _| {
                assert_eq!(limit, deadline);
                std::thread::sleep(Duration::from_millis(15));
                Ok(br#"{"result":{"found":false}}"#.to_vec())
            },
        );
        assert_eq!(result.unwrap_err().stop, Some(OperationStop::Timeout));
    }

    #[test]
    fn short_wait_names_the_budget_condition_and_selectors_without_an_extra_poll() {
        for gone in [true, false] {
            let mut polls = 0;
            let error = run(
                wait(gone, Some(100), InspectionOutput::Json),
                &AtomicBool::new(false),
                |_, _| {
                    polls += 1;
                    Ok(json!({"result":{"found":gone}}).to_string().into_bytes())
                },
            )
            .unwrap_err();
            assert_eq!(polls, 1);
            assert!(
                error.contains(if gone { "still present" } else { "not found" }),
                "{error}"
            );
            assert!(
                error.contains("100ms") && error.contains("text='Save', bundleId='app'"),
                "{error}"
            );
        }
    }

    #[test]
    fn wait_cancellation_interrupts_the_delay_before_a_second_poll() {
        let cancelled = AtomicBool::new(false);
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let session = crate::trace::Session::open(&path, "cli", "test", Instant::now()).unwrap();
        let trace = session
            .invocation("wait_for_element", Some(Platform::Ios))
            .unwrap();
        std::thread::scope(|scope| {
            let mut polls = 0;
            let start = Instant::now();
            let result = execute_healthy(
                wait(true, None, InspectionOutput::Text),
                Path::new("."),
                start + Duration::from_secs(3),
                &cancelled,
                Some(&trace),
                |_, _| {
                    polls += 1;
                    scope.spawn(|| {
                        std::thread::sleep(Duration::from_millis(30));
                        cancelled.store(true, Ordering::Release);
                    });
                    Ok(br#"{"result":{"found":true}}"#.to_vec())
                },
            );
            let error = result.unwrap_err();
            assert_eq!(error.stop, Some(OperationStop::Cancelled));
            assert!(error.message.contains("cancelled"));
            assert_eq!(polls, 1);
            assert!(start.elapsed() < Duration::from_millis(450));
        });
        trace.cancelled();
        assert!(session.close());
        let contents = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let events: Vec<serde_json::Value> = contents
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let poll = events.iter().find(|e| e["stage"] == "poll").unwrap();
        let delay = events.iter().find(|e| e["stage"] == "poll.wait").unwrap();
        assert_eq!(poll["outcome"], "cancelled");
        assert_eq!(delay["outcome"], "cancelled");
        assert!(delay["metrics"]["waitNs"].as_u64().is_some_and(|ns| ns > 0));
        assert_eq!(poll["metrics"]["waitNs"], delay["metrics"]["waitNs"]);
    }

    #[test]
    fn mcp_wait_distinguishes_deadline_errors_and_protocol_errors() {
        for (response, stop, message) in [
            (
                r#"{"result":{"found":true}}"#,
                Some(OperationStop::Timeout),
                "still present",
            ),
            (r#"{"result":{}}"#, None, "boolean 'found'"),
        ] {
            let error = execute_healthy(
                wait(true, Some(100), InspectionOutput::Mcp),
                Path::new("."),
                Instant::now() + Duration::from_secs(35),
                &AtomicBool::new(false),
                None,
                |_, _| Ok(response.as_bytes().to_vec()),
            )
            .unwrap_err();
            assert_eq!(error.stop, stop);
            assert!(error.message.contains(message), "{error:?}");
            assert!(!error.message.contains("[Code:"));
        }
    }

    #[test]
    fn tap_failures_only_fence_on_unconfirmed_replies() {
        use crate::actions::{ActionOutput, ElementAction};
        let command = |output| {
            HostCommand::element_action(
                Platform::Android,
                ElementAction::Tap,
                Some(&json!({"text":"Go"})),
                output,
            )
            .unwrap()
        };
        for (raw, uncertain) in [
            (
                r#"{"jsonrpc":"2.0","id":1,"result":{"success":false,"error":"blocked"}}"#,
                false,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":-1,"message":"blocked"}}"#,
                false,
            ),
            (
                r#"{"jsonrpc":"2.0","id":2,"result":{"success":false}}"#,
                true,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1,"result":{"success":"false"}}"#,
                true,
            ),
        ] {
            for output in [ActionOutput::Text, ActionOutput::Mcp] {
                let mut sent = 0;
                let reply = execute_healthy(
                    command(output),
                    Path::new("."),
                    Instant::now() + Duration::from_secs(45),
                    &AtomicBool::new(false),
                    None,
                    |_, _| {
                        sent += 1;
                        Ok(raw.as_bytes().to_vec())
                    },
                );
                assert_eq!(sent, 1);
                if output == ActionOutput::Mcp && !uncertain {
                    assert_eq!(
                        reply.unwrap(),
                        "Command execution failed (code: -1): Element tap failed: blocked [Code: ERR_CMD_FAILED]"
                    );
                } else {
                    let failure = reply.unwrap_err();
                    assert_eq!(failure.state().requires_fence(), uncertain);
                    assert_eq!(failure.state().replies().received(), !uncertain);
                    assert_eq!(failure.message.contains("do not replay"), uncertain);
                    if !uncertain {
                        assert_eq!(failure.message, "Element tap failed: blocked");
                    }
                }
            }
        }
    }

    #[test]
    fn element_action_deadlines_include_native_grace_and_respect_the_outer_limit() {
        use crate::actions::{ActionOutput, ElementAction};
        for (kind, args, expected_ms) in [
            (
                ElementAction::Tap,
                json!({"text":"Go","timeoutMs":30000}),
                40000,
            ),
            (
                ElementAction::InputText,
                json!({"text":"","targetText":"Name","timeoutMs":1}),
                10001,
            ),
            (ElementAction::LongPress, json!({"resourceId":"id"}), 20000),
            (ElementAction::DoubleTap, json!({"x":0,"y":0}), 30000),
            (
                ElementAction::Swipe,
                json!({"direction":"left","text":"Go"}),
                30000,
            ),
        ] {
            for outer in [1, 45] {
                let command = HostCommand::element_action(
                    Platform::Ios,
                    kind,
                    Some(&args),
                    ActionOutput::Text,
                )
                .unwrap();
                let started = Instant::now();
                let limit = started + Duration::from_secs(outer);
                let mut sent = 0;
                execute_healthy(
                    command,
                    Path::new("."),
                    limit,
                    &AtomicBool::new(false),
                    None,
                    |deadline, _| {
                        let budget = Duration::from_millis(expected_ms);
                        assert!(deadline >= (started + budget).min(limit));
                        assert!(
                            deadline <= (Instant::now() + budget).min(limit),
                            "{kind:?} {deadline:?}"
                        );
                        sent += 1;
                        Ok(br#"{"jsonrpc":"2.0","id":1,"result":{"success":true}}"#.to_vec())
                    },
                )
                .unwrap();
                assert_eq!(sent, 1);
            }
        }
    }
}
