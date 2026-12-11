use crate::host_cli::ReadCommand;
use crate::host_http::{HostHttp, HttpError};
use crate::read_operations::Platform;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub struct ReadFailure {
    pub code: u8,
    pub http_status: Option<u16>,
    pub message: String,
}

pub fn execute_read(
    command: ReadCommand,
    cwd: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<String, ReadFailure> {
    let platform = command.platform();
    let failure = |message| ReadFailure {
        code: 1,
        message,
        http_status: None,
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
        return Err(ReadFailure {
            code: 3,
            http_status: None,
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
    let raw = http
        .post_json(
            &serde_json::to_vec(&command.request()).map_err(|error| failure(error.to_string()))?,
            deadline.min(Instant::now() + Duration::from_secs(30)),
            cancelled,
        )
        .map_err(|error| ReadFailure {
            code: 1,
            http_status: match &error {
                HttpError::Status { code, .. } => Some(*code),
                _ => None,
            },
            message: error.to_string(),
        })?;
    command
        .render(&raw, cwd)
        .map_err(|error| failure(error.to_string()))
}
