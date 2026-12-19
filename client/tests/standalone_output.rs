use std::io::{PipeWriter, pipe};
use std::process::Command;

fn standalone() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_visiontest"));
    command
        .env("VISIONTEST_EXPERIMENTAL_RUST_HOST", "1")
        .arg("--standalone");
    command
}

fn broken_pipe() -> PipeWriter {
    let (reader, writer) = pipe().unwrap();
    drop(reader);
    writer
}

#[test]
fn command_help_reports_stdout_failure() {
    check_help_failure("get_device_info");
}

#[test]
fn flow_help_reports_stdout_failure() {
    check_help_failure("flow");
}

fn check_help_failure(command: &str) {
    let output = standalone()
        .args([command, "--help"])
        .stdout(broken_pipe())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("Cannot write standalone output"));
}

#[test]
fn unavailable_stderr_preserves_validation_exit_codes() {
    for (args, code) in [
        (&["get_device_info"][..], 2),
        (&["press_back", "-p", "ios"], 5),
        (&["flow", "--step", "press_back", "-p", "ios"], 5),
    ] {
        let status = standalone()
            .args(args)
            .stderr(broken_pipe())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(code), "{args:?}");
    }
}

#[test]
fn unavailable_stderr_does_not_panic_when_reporting_output_failure() {
    let status = standalone()
        .args(["flow", "--help"])
        .stdout(broken_pipe())
        .stderr(broken_pipe())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
}

#[test]
fn unavailable_stderr_preserves_top_level_failure() {
    use std::os::unix::ffi::OsStrExt;
    let status = standalone()
        .arg(std::ffi::OsStr::from_bytes(b"\xff"))
        .stderr(broken_pipe())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
}
