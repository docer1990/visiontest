use crate::host_cli::HostCommand;
use crate::host_http::{HostHttp, HttpError};
use crate::read_operations::Platform;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub struct OperationFailure {
    pub code: u8,
    pub http_status: Option<u16>,
    pub message: String,
    pub uncertain: bool,
}

pub fn execute_operation(
    command: HostCommand,
    cwd: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<String, OperationFailure> {
    execute_operation_if(command, cwd, deadline, cancelled, || true)
}

pub fn execute_operation_if(
    command: HostCommand,
    cwd: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
    can_send: impl FnOnce() -> bool,
) -> Result<String, OperationFailure> {
    let platform = command.platform();
    let failure = |message| OperationFailure {
        code: 1,
        message,
        http_status: None,
        uncertain: false,
    };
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
    let raw =
        send_rpc_if(&http, &command.request(), deadline, cancelled, can_send).map_err(|error| {
            let uncertain = command.is_action() && error.possibly_dispatched();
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
        })?;
    let action = command.is_action();
    command.render(&raw, cwd).map_err(|error| {
        if action {
            OperationFailure {
                uncertain: true,
                ..failure(format!(
                    "{error}; action outcome is uncertain, do not replay"
                ))
            }
        } else {
            failure(error.to_string())
        }
    })
}

pub fn send_rpc(
    http: &HostHttp,
    request: &serde_json::Value,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<Vec<u8>, HttpError> {
    send_rpc_if(http, request, deadline, cancelled, || true)
}

fn send_rpc_if(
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
