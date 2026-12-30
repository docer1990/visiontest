use std::io::{PipeWriter, pipe};
use std::process::Command;

fn standalone() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_visiontest"));
    command.arg("--standalone");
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

#[test]
fn rust_client_handles_help_and_argument_errors_before_runtime_setup() {
    for (args, code, message) in [
        (
            &["press_back", "--help"][..],
            0,
            "Usage: visiontest press_back",
        ),
        (
            &["get_device_info", "-h"],
            0,
            "Usage: visiontest get_device_info",
        ),
        (&["daemon", "--help"], 0, "Usage: visiontest daemon"),
        (&["daemon", "unknown"], 2, "Usage: visiontest daemon"),
        (&["press_back"], 2, "missing option --platform"),
        (&["press_back", "-p", "ios"], 5, "only supported on Android"),
        (
            &["flow", "-p", "ios", "--step", "press_back"],
            5,
            "only supported on Android",
        ),
        (
            &["flow", "-p", "ios", "--stdin", "--step", "press_home"],
            2,
            "exactly one flow input",
        ),
        (
            &["press_home", "-p", "android"],
            1,
            "VISIONTEST_DAEMON_DIR must be absolute",
        ),
        (
            &["daemon", "status"],
            1,
            "VISIONTEST_DAEMON_DIR must be absolute",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_visiontest"))
            .env("VISIONTEST_DAEMON_DIR", "relative")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{args:?}: {output:?}");
        let stream = if code == 0 {
            &output.stdout
        } else {
            &output.stderr
        };
        assert!(
            String::from_utf8_lossy(stream).contains(message),
            "{args:?}: {output:?}"
        );
    }
}

#[test]
fn rust_client_handles_closed_pipes_before_daemon_dispatch() {
    let runtime = std::path::Path::new("/tmp").join(uuid::Uuid::new_v4().to_string());
    for (args, code) in [
        (&["--help"][..], 1),
        (&["press_home", "--help"], 1),
        (&["press_home"], 2),
        (&["flow", "-p", "ios", "--step", "press_back"], 5),
        (&["daemon", "status", "--json"], 1),
    ] {
        let status = Command::new(env!("CARGO_BIN_EXE_visiontest"))
            .env("VISIONTEST_DAEMON_DIR", &runtime)
            .args(args)
            .stdout(broken_pipe())
            .stderr(broken_pipe())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(code), "{args:?}");
    }
    if runtime.exists() {
        std::fs::remove_dir_all(runtime).unwrap();
    }
}

#[test]
fn root_information_takes_precedence_over_trailing_commands() {
    let invoke = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_visiontest"))
            .env("VISIONTEST_DAEMON_DIR", "invalid-relative-path")
            .args(args)
            .output()
            .unwrap()
    };
    for flag in ["--help", "-h", "--version"] {
        let expected = invoke(&[flag]);
        assert!(expected.status.success());
        for args in [
            &[flag, "get_device_info"][..],
            &["--standalone", flag, "get_device_info"],
        ] {
            let actual = invoke(args);
            assert!(actual.status.success(), "{args:?}: {actual:?}");
            assert_eq!(actual.stdout, expected.stdout);
            assert!(actual.stderr.is_empty(), "{args:?}: {actual:?}");
        }
    }
    let invalid = invoke(&["--trace-performance=", "--help", "get_device_info"]);
    assert_eq!(invalid.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("--trace-performance"));
}

#[test]
fn root_help_lists_each_command_with_a_description() {
    for flag in ["--help", "-h"] {
        let output = Command::new(env!("CARGO_BIN_EXE_visiontest"))
            .env("VISIONTEST_DAEMON_DIR", "invalid-relative-path")
            .arg(flag)
            .output()
            .unwrap();
        assert!(output.status.success());
        let help = String::from_utf8(output.stdout).unwrap();
        for command in "available_device list_apps info_app launch_app install_automation_server
            start_automation_server stop_automation_server automation_server_status get_device_info
            screenshot get_ui_hierarchy find_element get_interactive_elements wait_for_element
            tap_by_coordinates tap_on_element input_text long_press double_tap swipe swipe_direction
            swipe_on_element press_home press_back clear_text press_key dismiss_keyboard handle_alert
            flow daemon init serve".split_whitespace() {
            let mut rows = help.lines().filter(|row| row.split_whitespace().next() == Some(command));
            let row = rows.next().unwrap_or_else(|| panic!("missing {command}"));
            assert!(row.split_whitespace().count() >= 3, "{row}");
            assert!(rows.next().is_none(), "duplicate {command}");
        }
    }
}
