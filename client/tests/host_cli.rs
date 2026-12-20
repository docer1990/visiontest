use visiontest::host_cli::{HostCommand, parse_command};

fn parse(arguments: &[&str]) -> Result<HostCommand, String> {
    parse_command(
        &arguments
            .iter()
            .map(|arg| (*arg).into())
            .collect::<Vec<_>>(),
    )
    .map_err(|error| error.message)
}

#[test]
fn command_options_are_validated_before_preparing_backend_work() {
    for (arguments, expected) in [
        (&["get_device_info"][..], "missing option --platform"),
        (
            &["get_device_info", "-p", "windows"],
            "invalid value for -p: invalid choice: windows. (choose from android, ios)",
        ),
        (
            &["get_device_info", "-p", "android", "--bad"],
            "no such option --bad",
        ),
        (
            &["screenshot", "-p", "ios", "--output"],
            "option --output requires a value",
        ),
        (
            &["screenshot", "-p", "ios", "--json"],
            "no such option --json",
        ),
    ] {
        assert_eq!(parse(arguments).unwrap_err(), expected);
    }
}

#[test]
fn command_preparation_carries_platform_and_presentation_options() {
    assert!(matches!(
        parse(&["get_device_info", "--platform=android", "--json"]),
        Ok(HostCommand::DeviceInfo { json: true, .. })
    ));
    match parse(&["screenshot", "-p", "ios", "--output=./file name.png"]).unwrap() {
        HostCommand::Screenshot { output, .. } => {
            assert_eq!(output.as_deref(), Some("./file name.png"))
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn screenshot_destination_is_normalized_against_caller_directory() {
    let directory = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let command = parse(&[
        "screenshot",
        "-p",
        "ios",
        "--output",
        "ignored/../capture.png",
    ])
    .unwrap();
    let result = command
        .render(
            br#"{"result":{"success":true,"pngBase64":"YQ=="}}"#,
            &directory,
        )
        .unwrap();
    assert_eq!(
        result,
        format!(
            "Screenshot saved to {}",
            directory.join("capture.png").display()
        )
    );
    assert_eq!(std::fs::read(directory.join("capture.png")).unwrap(), b"a");
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn help_flags_are_recognized_only_outside_option_values() {
    let help = |args: &[&str]| {
        visiontest::host_cli::command_help(
            &args.iter().map(|arg| (*arg).into()).collect::<Vec<_>>(),
        )
    };
    assert!(help(&["screenshot", "-p", "ios", "--output", "--help"]).is_none());
    assert!(help(&["get_device_info", "--platform", "-h"]).is_none());
    assert!(help(&["screenshot", "--output", "-h", "--help"]).is_some());
    assert!(help(&["screenshot", "--output=-h", "--help"]).is_some());
}

#[test]
fn action_help_identifies_supported_platforms_and_default_app_scope() {
    for name in ["handle_alert", "dismiss_keyboard"] {
        let help = visiontest::host_cli::command_help(&[name.into(), "--help".into()]).unwrap();
        assert!(help.contains("--platform=ios") && !help.contains("android"));
        assert!(help.contains("active app"));
        assert_eq!(help.contains("SpringBoard"), name == "handle_alert");
    }
    for name in ["press_key", "press_back", "clear_text"] {
        let help = visiontest::host_cli::command_help(&[name.into(), "--help".into()]).unwrap();
        assert!(help.contains("--platform=android") && !help.contains("android|ios"));
    }
}
