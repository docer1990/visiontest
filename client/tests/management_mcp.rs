use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

fn tool(root: &Path, name: &str, body: &str) {
    let path = root.join(name);
    fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn calls(root: &Path, calls: &[(&str, Value)]) -> Vec<String> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_visiontest"))
        .arg("serve")
        .current_dir(root)
        .env_clear()
        .env("VISIONTEST_EXPERIMENTAL_RUST_HOST", "1")
        .env("PATH", root)
        .env("VISIONTEST_DIR", root)
        .env("VISION_TEST_IOS_PROJECT_PATH", "missing.xcodeproj")
        .stderr(Stdio::piped())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for (id, (name, arguments)) in calls.iter().enumerate() {
        let request = json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
                             "params":{"name":name,"arguments":arguments}});
        writeln!(stdin, "{request}").unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    if calls
        .iter()
        .any(|(name, _)| *name == "ios_start_automation_server")
    {
        let warnings = String::from_utf8(output.stderr).unwrap();
        assert!(warnings.contains("missing.xcodeproj"), "{warnings}");
    }
    let mut replies = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    replies.sort_by_key(|reply| reply["id"].as_u64().unwrap());
    assert_eq!(replies.len(), calls.len());
    replies
        .iter()
        .map(|reply| {
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .into()
        })
        .collect()
}

#[test]
fn signalled_simulator_boot_fences_later_boots_but_allows_booted_reads() {
    for signal in ["boot", "bootstatus"] {
        let root = std::env::temp_dir().join(format!("visiontest-boot-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("signal"), signal).unwrap();
        tool(
            &root,
            "xcrun",
            r#"
case "$2" in
list)
    state=Shutdown
    if [ -f second ]; then state=Booted; elif [ -f first ]; then : > second; else : > first; fi
    echo "{\"devices\":{\"x.iOS-26\":[{\"udid\":\"A\",\"state\":\"$state\"}]}}";;
boot|bootstatus)
    echo "$2" >> attempts
    read -r signal < signal || :
    if [ "$2" = "$signal" ]; then kill -TERM $$; fi;;
listapps) echo '{"dev.demo" = { };}';;
get_app_container) echo /Demo;;
esac"#,
        );
        let info = ("ios_info_app", json!({"bundleId":"dev.demo"}));
        let list = ("ios_list_apps", json!({}));
        let results = calls(&root, &[list.clone(), info.clone(), list, info]);
        assert!(results[0].contains("outcome is uncertain"), "{results:?}");
        assert_eq!(results[1], visiontest::management::MCP_FENCED);
        assert_eq!(results[2], "Found these apps: dev.demo");
        assert!(results[3].contains("Container Path: /Demo"));
        let attempts = fs::read_to_string(root.join("attempts")).unwrap();
        assert_eq!(
            attempts,
            if signal == "boot" {
                "boot\n"
            } else {
                "boot\nbootstatus\n"
            }
        );
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn missing_bootstatus_executable_after_successful_boot_fences_mcp() {
    let root = std::env::temp_dir().join(format!("visiontest-boot-gap-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&root).unwrap();
    tool(
        &root,
        "xcrun",
        r#"
case "$2" in
list) echo '{"devices":{"x.iOS-26":[{"udid":"A","state":"Shutdown"}]}}';;
boot) /bin/chmod -x "$0";;
*) exit 5;;
esac"#,
    );
    let replies = calls(
        &root,
        &[
            ("ios_list_apps", json!({})),
            ("ios_launch_app", json!({"bundleId":"dev.demo"})),
        ],
    );
    fs::remove_dir_all(root).unwrap();
    assert!(replies[0].contains("do not replay"), "{replies:?}");
    assert_eq!(replies[1], visiontest::management::MCP_FENCED);
}

#[test]
fn lifecycle_tools_report_platform_discovery_failures() {
    let root = std::env::temp_dir().join(format!("visiontest-discovery-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&root).unwrap();
    tool(&root, "xcrun", "echo 'inventory unavailable' >&2; exit 23");
    let bundle = root.join("ios-automation-server");
    fs::create_dir(&bundle).unwrap();
    fs::write(bundle.join("fixture.xctestrun"), []).unwrap();
    let results = calls(
        &root,
        &[
            ("install_automation_server", json!({})),
            ("start_automation_server", json!({})),
            ("stop_automation_server", json!({})),
            ("ios_start_automation_server", json!({})),
        ],
    );
    for result in &results[..3] {
        assert_eq!(
            result,
            "ADB initialization failed: Unable to start ADB [Code: ERR_ADB_INIT]"
        );
    }
    assert_eq!(
        results[3],
        "iOS simulator error: Failed to list devices: inventory unavailable [Code: ERR_IOS_SIMULATOR]"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn signalled_android_instrumentation_fences_mcp_and_daemon_retries() {
    let root = Path::new("/tmp").join(uuid::Uuid::new_v4().to_string());
    fs::create_dir(&root).unwrap();
    tool(
        &root,
        "adb",
        r#"
case "$*" in
    *devices) printf 'List of devices attached\nfixture\tdevice\n';;
    *"forward --list"|*"forward tcp:9008 tcp:9008") exit 0;;
    *"am instrument "*) echo launch >> attempts; kill -TERM $$;;
    *) exit 5;;
esac"#,
    );
    let start = ("start_automation_server", json!({}));
    let replies = calls(&root, &[start.clone(), start]);
    let attempts = root.join("attempts");
    assert_eq!(fs::read_to_string(&attempts).unwrap(), "launch\n");
    assert!(replies[0].contains("do not replay"), "{replies:?}");
    assert_eq!(replies[1], visiontest::management::MCP_FENCED);

    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_visiontest"))
            .args(args)
            .current_dir(&root)
            .env_clear()
            .env("VISIONTEST_EXPERIMENTAL_RUST_HOST", "1")
            .env("VISIONTEST_DAEMON_DIR", root.join("daemon"))
            .env("PATH", &root)
            .output()
            .unwrap()
    };
    let start = ["start_automation_server", "-p", "android"];
    let first = cli(&start);
    let second = cli(&start);
    let status = cli(&["daemon", "status", "--json"]);
    let stop = cli(&["daemon", "stop"]);
    assert!(stop.status.success(), "{stop:?}");
    assert_eq!(first.status.code(), Some(1), "{first:?}");
    assert!(
        String::from_utf8_lossy(&first.stderr).contains("do not replay"),
        "{first:?}"
    );
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("fenced"),
        "{second:?}"
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&status.stdout).unwrap()["fenced"],
        true
    );
    assert_eq!(fs::read_to_string(attempts).unwrap(), "launch\nlaunch\n");
    fs::remove_dir_all(root).unwrap();
}
