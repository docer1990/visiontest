use crate::host_flow;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use visiontest::host_cli::{HostCommand, parse_command};
use visiontest::host_operations::{OperationFailure, execute_operation};
use visiontest::host_process::run_inventory;
use visiontest::target_admission::{AdmissionError, admit_target};

pub fn execute(
    request: &Value,
    cancelled: &AtomicBool,
    read_input: &mut dyn FnMut() -> anyhow::Result<Vec<u8>>,
) -> (u8, String, String) {
    match dispatch(request, cancelled, read_input) {
        Ok(result) => result,
        Err(error) => (error.code, String::new(), error.message),
    }
}

fn dispatch(
    request: &Value,
    cancelled: &AtomicBool,
    read_input: &mut dyn FnMut() -> anyhow::Result<Vec<u8>>,
) -> Result<(u8, String, String), OperationFailure> {
    enum Prepared {
        Command(HostCommand),
        Flow(host_flow::Flow),
    }

    let invalid = || OperationFailure {
        code: 1,
        http_status: None,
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
            code: 2,
            message: error.to_string(),
            http_status: None,
            uncertain: false,
        };
        let mut flow = host_flow::parse(&args).map_err(usage)?;
        flow.prepare(cwd, read_input).map_err(usage)?;
        Prepared::Flow(flow)
    } else {
        Prepared::Command(parse_command(&args).map_err(|error| OperationFailure {
            code: error.code,
            message: error.message,
            http_status: None,
            uncertain: false,
        })?)
    };
    let platform = match &prepared {
        Prepared::Command(command) => command.platform(),
        Prepared::Flow(flow) => flow.platform,
    };
    admit_target(platform, cwd, &environment, &routing, |program, args| {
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
    })
    .map_err(|error| OperationFailure {
        code: error.exit_code(),
        http_status: None,
        uncertain: false,
        message: error.to_string(),
    })?;
    Ok(match prepared {
        Prepared::Flow(flow) => flow.run(cancelled),
        Prepared::Command(command) => {
            let mut stdout = run_operation(command, cwd, cancelled)?;
            stdout.push('\n');
            (0, stdout, String::new())
        }
    })
}

pub fn run_operation(
    command: HostCommand,
    cwd: &Path,
    cancelled: &AtomicBool,
) -> Result<String, OperationFailure> {
    execute_operation(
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
