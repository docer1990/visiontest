use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use visiontest::host_cli::{ReadCommand, parse_read_command};
use visiontest::host_process::run_inventory;
use visiontest::host_reads::{ReadFailure, execute_read};
use visiontest::target_admission::{AdmissionError, admit_target};

pub fn execute(request: &Value, cancelled: &AtomicBool) -> (u8, String, String) {
    match dispatch(request, cancelled) {
        Ok(mut stdout) => {
            stdout.push('\n');
            (0, stdout, String::new())
        }
        Err(error) => (error.code, String::new(), error.message),
    }
}

fn dispatch(request: &Value, cancelled: &AtomicBool) -> Result<String, ReadFailure> {
    let invalid = || ReadFailure {
        code: 1,
        http_status: None,
        message: "Invalid daemon execution request".into(),
    };
    let args: Vec<String> =
        serde_json::from_value(request["arguments"].clone()).map_err(|_| invalid())?;
    let command = parse_read_command(&args).map_err(|message| ReadFailure {
        code: 2,
        message,
        http_status: None,
    })?;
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
    admit_target(
        command.platform(),
        cwd,
        &environment,
        &routing,
        |program, args| {
            let output = run_inventory(
                program,
                args,
                cwd,
                &environment,
                Instant::now() + Duration::from_secs(5),
                cancelled,
            )
            .map_err(|error| AdmissionError::Rejected(error.to_string()))?;
            if !output.status.success() {
                return Err(AdmissionError::Rejected(format!(
                    "Daemon target inventory failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                )));
            }
            Ok(String::from_utf8_lossy(&output.stdout).into())
        },
    )
    .map_err(|error| ReadFailure {
        code: error.exit_code(),
        http_status: None,
        message: error.to_string(),
    })?;
    run_read(command, cwd, cancelled)
}

pub fn run_read(
    command: ReadCommand,
    cwd: &Path,
    cancelled: &AtomicBool,
) -> Result<String, ReadFailure> {
    execute_read(
        command,
        cwd,
        Instant::now() + Duration::from_secs(35),
        cancelled,
    )
    .map_err(|mut error| {
        if error.code == 3 {
            error.message =
                "Automation server is not running. Run 'start_automation_server' first.".into();
        }
        error
    })
}
