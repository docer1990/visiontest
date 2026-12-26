use crate::host_cli::HostCommand;
use crate::host_http::{HostHttp, HttpError};
use crate::inspection::{Inspection, InspectionOutput, Operation};
use crate::read_operations::Platform;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct OperationFailure {
    pub code: u8,
    pub http_status: Option<u16>,
    pub message: String,
    pub uncertain: bool,
    pub received_reply: bool,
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
    let http = HostHttp::for_platform(platform).map_err(|error| failure(error.to_string()))?;
    let healthy = http
        .health(
            deadline.min(Instant::now() + Duration::from_secs(5)),
            cancelled,
        )
        .unwrap_or(false);
    if cancelled.load(Ordering::Relaxed) {
        return Err(failure("Request cancelled".into()));
    }
    if !healthy {
        return Err(OperationFailure {
            code: 3,
            http_status: None,
            received_reply: false,
            uncertain: false,
            message: match platform {
                Platform::Android => {
                    "Automation server is not running. Use 'start_automation_server' first."
                }
                Platform::Ios => {
                    "iOS automation server is not running. Use 'ios_start_automation_server' first."
                }
            }
            .into(),
        });
    }
    let request = command.request();
    execute_healthy(command, cwd, deadline, cancelled, |deadline| {
        send_rpc_if(&http, &request, deadline, cancelled, can_send).inspect_err(|error| {
            if ctx.mode == crate::management::Mode::Daemon && invalidates_session(error) {
                crate::management::cleanup();
            }
        })
    })
}

fn failure(message: String) -> OperationFailure {
    OperationFailure {
        code: 1,
        message,
        http_status: None,
        received_reply: false,
        uncertain: false,
    }
}

fn http_failure(error: HttpError, action: bool) -> OperationFailure {
    let uncertain = action && error.possibly_dispatched();
    OperationFailure {
        code: 1,
        http_status: match &error {
            HttpError::Status { code, .. } => Some(*code),
            _ => None,
        },
        message: if uncertain {
            format!("{error}; action outcome is uncertain, do not replay")
        } else {
            error.to_string()
        },
        received_reply: false,
        uncertain,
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
    mut send: impl FnMut(Instant) -> Result<Vec<u8>, HttpError>,
) -> Result<String, OperationFailure> {
    if let HostCommand::Inspection(inspection) = &command
        && let Operation::Wait { gone, timeout } = inspection.operation
    {
        return poll(inspection, gone, timeout, deadline, cancelled, send);
    }
    let action = command.is_action();
    let raw =
        send(rpc_deadline(&command, deadline)).map_err(|error| http_failure(error, action))?;
    let mcp_action = matches!(
        &command,
        HostCommand::Action {
            output: crate::actions::ActionOutput::Mcp,
            ..
        }
    );
    let mcp_inspection = matches!(&command, HostCommand::Inspection(inspection) if inspection.output == InspectionOutput::Mcp);
    match command.render(&raw, cwd) {
        Ok(result) => Ok(result),
        Err(error) if error.is::<crate::host_cli::ConfirmedTapFailure>() => {
            protocol_failure(mcp_action, error).map_err(|error| OperationFailure {
                received_reply: true,
                ..error
            })
        }
        Err(error) if action => Err(OperationFailure {
            uncertain: true,
            ..failure(format!(
                "{error}; action outcome is uncertain, do not replay"
            ))
        }),
        Err(error) => protocol_failure(mcp_inspection, error),
    }
}

fn protocol_failure(mcp: bool, error: anyhow::Error) -> Result<String, OperationFailure> {
    if mcp {
        Ok(format!(
            "Command execution failed (code: -1): {error} [Code: ERR_CMD_FAILED]"
        ))
    } else {
        Err(failure(error.to_string()))
    }
}

fn poll(
    inspection: &Inspection,
    gone: bool,
    timeout: Duration,
    outer_deadline: Instant,
    cancelled: &AtomicBool,
    mut send: impl FnMut(Instant) -> Result<Vec<u8>, HttpError>,
) -> Result<String, OperationFailure> {
    const INTERVAL: Duration = Duration::from_millis(500);
    let started = Instant::now();
    let deadline = outer_deadline.min(started + timeout);
    let mcp = inspection.output == InspectionOutput::Mcp;
    let timed_out = || {
        let condition = if gone { "still present" } else { "not found" };
        let message = format!(
            "Element {condition} after {}ms (waited up to {}ms; {})",
            started.elapsed().as_millis(),
            timeout.as_millis(),
            inspection.describe()
        );
        if mcp {
            Ok(format!(
                "Operation timed out: {message} [Code: ERR_TIMEOUT]"
            ))
        } else {
            Err(failure(message))
        }
    };
    let check_cancelled = || {
        if cancelled.load(Ordering::Acquire) {
            return Err(failure("Request cancelled".into()));
        }
        Ok(())
    };
    loop {
        check_cancelled()?;
        if Instant::now() >= deadline {
            return timed_out();
        }
        let raw = match send(deadline) {
            Ok(raw) => raw,
            Err(HttpError::Deadline { .. }) => return timed_out(),
            Err(error) => return Err(http_failure(error, false)),
        };
        let result = inspection.match_wait(&raw, gone);
        check_cancelled()?;
        if Instant::now() >= deadline {
            return timed_out();
        }
        match result {
            Ok(Some(text)) => return Ok(text),
            Err(error) => return protocol_failure(mcp, error),
            Ok(None) => (),
        }
        let next = Instant::now() + INTERVAL;
        if next > deadline {
            return timed_out();
        }
        while let Some(left) = next.checked_duration_since(Instant::now()) {
            check_cancelled()?;
            std::thread::sleep(left.min(Duration::from_millis(25)));
        }
    }
}

pub fn send_rpc_if(
    http: &HostHttp,
    request: &serde_json::Value,
    deadline: Instant,
    cancelled: &AtomicBool,
    can_send: impl FnOnce() -> bool,
) -> Result<Vec<u8>, HttpError> {
    http.post_json_if(
        request.to_string().as_bytes(),
        deadline,
        cancelled,
        can_send,
    )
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
        send: impl FnMut(Instant) -> Result<Vec<u8>, HttpError>,
    ) -> Result<String, String> {
        execute_healthy(
            command,
            Path::new("."),
            Instant::now() + Duration::from_secs(35),
            cancelled,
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
                |deadline| {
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
            |limit| {
                assert_eq!(limit, deadline);
                std::thread::sleep(Duration::from_millis(15));
                Ok(br#"{"result":{"found":false}}"#.to_vec())
            },
        );
        assert!(result.is_err());
    }

    #[test]
    fn short_wait_names_the_budget_condition_and_selectors_without_an_extra_poll() {
        for gone in [true, false] {
            let mut polls = 0;
            let error = run(
                wait(gone, Some(100), InspectionOutput::Json),
                &AtomicBool::new(false),
                |_| {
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
        std::thread::scope(|scope| {
            let mut polls = 0;
            let start = Instant::now();
            let result = run(wait(true, None, InspectionOutput::Text), &cancelled, |_| {
                polls += 1;
                scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(30));
                    cancelled.store(true, Ordering::Release);
                });
                Ok(br#"{"result":{"found":true}}"#.to_vec())
            });
            assert!(result.unwrap_err().contains("cancelled"));
            assert_eq!(polls, 1);
            assert!(start.elapsed() < Duration::from_millis(450));
        });
    }

    #[test]
    fn mcp_wait_distinguishes_deadline_errors_and_protocol_errors() {
        for (response, code) in [
            (r#"{"result":{"found":true}}"#, "ERR_TIMEOUT"),
            (r#"{"result":{}}"#, "ERR_CMD_FAILED"),
        ] {
            let output = run(
                wait(true, Some(100), InspectionOutput::Mcp),
                &AtomicBool::new(false),
                |_| Ok(response.as_bytes().to_vec()),
            )
            .unwrap();
            assert!(output.contains(code), "{output}");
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
                    |_| {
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
                    assert_eq!(failure.uncertain, uncertain);
                    assert_eq!(failure.received_reply, !uncertain);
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
                    |deadline| {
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
