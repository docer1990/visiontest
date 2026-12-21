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
}

pub fn execute_operation_if(
    command: HostCommand,
    cwd: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
    can_send: impl Fn() -> bool,
) -> Result<String, OperationFailure> {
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
        send_rpc_if(&http, &request, deadline, cancelled, &can_send)
    })
}

fn failure(message: String) -> OperationFailure {
    OperationFailure {
        code: 1,
        message,
        http_status: None,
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
        uncertain,
    }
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
    let raw = send(deadline).map_err(|error| http_failure(error, action))?;
    let mcp_inspection = matches!(&command, HostCommand::Inspection(inspection) if inspection.output == InspectionOutput::Mcp);
    match command.render(&raw, cwd) {
        Ok(result) => Ok(result),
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
        deadline.min(Instant::now() + Duration::from_secs(30)),
        cancelled,
        can_send,
    )
}

#[cfg(test)]
mod tests {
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
}
