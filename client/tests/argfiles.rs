use std::fs;
use std::process::Command;

#[test]
fn expands_once_in_the_callers_directory_before_runtime_selection() {
    let cwd = std::env::temp_dir().join(format!("visiontest-args-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(cwd.join("sub")).unwrap();
    fs::write(cwd.join("sub/root"), "@command.args").unwrap();
    fs::write(cwd.join("command.args"), "press_back @opts").unwrap();
    fs::write(cwd.join("opts"), "-p ios").unwrap();
    fs::write(cwd.join("empty"), "# comment").unwrap();
    fs::write(cwd.join("sentinel"), "serve").unwrap();
    fs::write(cwd.join("help"), "--standalone --help @missing").unwrap();

    let invoke = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_visiontest"))
            .args(args)
            .current_dir(&cwd)
            .env_clear()
            .env("VISIONTEST_DAEMON_DIR", cwd.join("empty"))
            .output()
            .unwrap()
    };
    for flag in ["--help", "-h", "--version"] {
        let expected = invoke(&[flag]);
        assert!(expected.status.success());
        assert_eq!(invoke(&[flag, "get_device_info", "@missing"]), expected);
    }
    assert_eq!(invoke(&["@help"]), invoke(&["--help"]));

    for (args, code, message) in [
        (&["@sub/root"][..], 5, "only supported on Android"),
        (
            &["--", "press_back", "@opts"],
            5,
            "only supported on Android",
        ),
        (
            &["--", "press_back", "-p", "ios"],
            5,
            "only supported on Android",
        ),
        (&["--", "@missing"], 2, "--"),
        (&["--", "daemon", "stop"], 2, "--"),
        (&["--", "serve"], 2, "--"),
        (&["--", "--internal-rust-daemon-host"], 2, "--"),
        (
            &["--standalone", "@sub/root"],
            5,
            "only supported on Android",
        ),
        (&["@empty"], 1, "Usage: visiontest"),
        (&["@sentinel"], 2, "serve"),
        (&["get_device_info", "@missing"], 2, "missing not found"),
        (&["@missing"], 1, "missing not found"),
        (
            &["--trace-performance", "--help", "@missing"],
            1,
            "missing not found",
        ),
    ] {
        let output = invoke(args);
        assert_eq!(output.status.code(), Some(code), "{args:?} {output:?}");
        let (diagnostic, unused) = if args == ["@empty"] {
            (&output.stdout, &output.stderr)
        } else {
            (&output.stderr, &output.stdout)
        };
        assert!(unused.is_empty(), "{args:?} {output:?}");
        assert!(
            String::from_utf8_lossy(diagnostic).contains(message),
            "{args:?} {output:?}"
        );
    }
    fs::remove_dir_all(cwd).unwrap();
}
