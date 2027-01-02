use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Stdio};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let cwd = PathBuf::from("/tmp").join(format!("vt-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir(&cwd).unwrap();
        let adb = cwd.join("adb");
        fs::write(
            &adb,
            "#!/bin/sh\necho 'List of devices attached'\necho 'private-serial\tdevice'\n",
        )
        .unwrap();
        fs::set_permissions(adb, fs::Permissions::from_mode(0o700)).unwrap();
        Self(cwd)
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_visiontest"));
        cmd.current_dir(&self.0)
            .env_clear()
            .env("PATH", &self.0)
            .env("VISIONTEST_DAEMON_DIR", self.0.join("d"))
            .env("VISIONTEST_TRACE_PERFORMANCE", "mcp.jsonl");
        cmd
    }
    fn records(&self, name: &str) -> Vec<Value> {
        let text = fs::read_to_string(self.0.join(name)).unwrap();
        assert!(
            !text.contains("private") && !text.contains(self.0.to_str().unwrap()),
            "{text}"
        );
        let records = text
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(records[0]["type"], "session");
        assert_eq!(records[0]["schemaVersion"], 1);
        let end = records.last().unwrap();
        assert_eq!(end["type"], "session.end");
        assert_eq!(end["complete"], true);
        assert_eq!(end["written"], records.len() - 1);
        assert_eq!(end["invocationsStarted"], end["invocationsCompleted"]);
        assert!(
            records
                .iter()
                .all(|v| v["sessionId"] == records[0]["sessionId"])
        );
        records
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if self.0.join("d").exists() {
            let _ = self.command().args(["daemon", "stop"]).output();
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn cli_routing_and_relative_paths_are_scoped_to_each_caller() {
    let f = Fixture::new();
    for (mode, file) in [
        (&["--standalone"][..], "local.jsonl"),
        (&[][..], "daemon.jsonl"),
        (&[][..], "other.jsonl"),
    ] {
        let out = f
            .command()
            .args(mode)
            .args([
                "--trace-performance",
                file,
                "available_device",
                "-p",
                "android",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(out.stderr.is_empty(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap();
        let records = f.records(file);
        assert_eq!(records[0]["mode"], "cli");
        for stage in ["invocation", "cli.prepare", "operation", "adb"] {
            let span = records
                .iter()
                .find(|r| r["stage"] == stage)
                .unwrap_or_else(|| panic!("{stage} missing from {records:?}"));
            assert_eq!(span["operation"], "available_device");
            assert_eq!(span["platform"], "android");
            assert_eq!(span["invocationSequence"], 1);
            assert!(span["durationNs"].is_u64());
        }
        let stage = |name: &str| records.iter().find(|r| r["stage"] == name).unwrap();
        let invocation = stage("invocation");
        let metrics = &invocation["metrics"];
        if mode.is_empty() {
            let handshake = metrics["ipcHandshakeNs"].as_u64().unwrap();
            let queued = metrics["queueWaitNs"].as_u64().unwrap();
            let execution = metrics["executionNs"].as_u64().unwrap();
            assert!(
                handshake > 0 && handshake <= stage("cli.prepare")["durationNs"].as_u64().unwrap()
            );
            assert!(execution >= stage("operation")["durationNs"].as_u64().unwrap());
            assert!(queued + execution <= invocation["durationNs"].as_u64().unwrap());
        } else {
            for key in ["ipcHandshakeNs", "queueWaitNs", "executionNs"] {
                assert!(metrics.get(key).is_none());
            }
        }
    }
    assert!(!f.0.join("mcp.jsonl").exists());
}

#[test]
fn slow_simulator_discovery_completes_in_standalone_mode() {
    let result = slow_simulator_inventory(&["--standalone", "available_device"]);
    assert_eq!(result["id"], "fixture");
}

#[test]
fn slow_simulator_discovery_completes_during_daemon_admission() {
    let result = slow_simulator_inventory(&["list_apps"]);
    assert_eq!(result["apps"], json!(["dev.demo"]));
}

fn slow_simulator_inventory(args: &[&str]) -> Value {
    let f = Fixture::new();
    let tool = f.0.join("xcrun");
    fs::write(
        &tool,
        r#"#!/bin/sh
case "$*" in
    "simctl list devices available --json")
        /bin/sleep 6
        echo '{"devices":{"com.apple.CoreSimulator.SimRuntime.iOS-26":[{"udid":"fixture","state":"Booted"}]}}' ;;
    "simctl listapps fixture") echo '{"dev.demo" = { };}' ;;
    *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(tool, fs::Permissions::from_mode(0o700)).unwrap();
    let out = f
        .command()
        .args(["--trace-performance", "discovery.jsonl"])
        .args(args)
        .args(["-p", "ios", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let records = f.records("discovery.jsonl");
    let inventory = records.iter().find(|r| r["stage"] == "simctl").unwrap();
    assert_eq!(inventory["outcome"], "returned");
    assert!(inventory["durationNs"].as_u64().unwrap() >= 5_000_000_000);
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn trace_paths_are_normalized_before_opening_the_file() {
    let f = Fixture::new();
    for (name, args) in [
        ("local", &["--version"][..]),
        ("help", &["--standalone", "--help", "get_device_info"][..]),
        (
            "daemon",
            &["available_device", "-p", "android", "--json"][..],
        ),
    ] {
        let out = f
            .command()
            .arg(format!("--trace-performance=adb/../{name}.jsonl"))
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
        f.records(&format!("{name}.jsonl"));
    }
    let out = f
        .command()
        .env("VISIONTEST_TRACE_PERFORMANCE", "adb/../mcp.jsonl")
        .arg("serve")
        .output()
        .unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    f.records("mcp.jsonl");
}

#[test]
fn init_closes_preparation_at_agent_validation() {
    let f = Fixture::new();
    for (agent, code) in [("unknown", 2), ("codex", 0)] {
        let out = f
            .command()
            .args(["--trace-performance", agent, "init", "--agent", agent])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code));
        let records = f.records(agent);
        let prepare = records
            .iter()
            .find(|r| r["stage"] == "cli.prepare")
            .unwrap();
        assert_eq!(
            prepare["outcome"],
            if code == 0 { "returned" } else { "thrown" }
        );
        if code == 2 {
            assert_eq!(prepare["errorCategory"], "validation");
        }
    }
}

#[test]
fn lifecycle_invocation_includes_the_control_response_wait() {
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    let f = Fixture::new();
    let dir = f.0.join("d");
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let listener = UnixListener::bind(dir.join("s")).unwrap();
    let ready =
        json!({"kind":"ready","appVersion":"test","build":"a".repeat(64),"protocol":1,"pid":1});
    fs::write(dir.join("ready.json"), ready.to_string()).unwrap();
    for file in ["s", "ready.json"] {
        fs::set_permissions(dir.join(file), fs::Permissions::from_mode(0o600)).unwrap();
    }
    let delay = Duration::from_millis(100);
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        for (kind, reply) in [
            ("hello", ready),
            (
                "status",
                json!({"kind":"status","details":{"running":true}}),
            ),
        ] {
            let mut size = [0; 4];
            socket.read_exact(&mut size).unwrap();
            let mut data = vec![0; u32::from_be_bytes(size) as usize];
            socket.read_exact(&mut data).unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&data).unwrap()["kind"],
                kind
            );
            if kind == "status" {
                std::thread::sleep(delay);
            }
            let data = serde_json::to_vec(&reply).unwrap();
            socket
                .write_all(&(data.len() as u32).to_be_bytes())
                .unwrap();
            socket.write_all(&data).unwrap();
        }
    });
    let out = f
        .command()
        .args([
            "--trace-performance",
            "status.jsonl",
            "daemon",
            "status",
            "--json",
        ])
        .output()
        .unwrap();
    fs::remove_file(dir.join("ready.json")).unwrap();
    assert!(out.status.success(), "{out:?}");
    server.join().unwrap();
    let records = f.records("status.jsonl");
    let invocation = records.iter().find(|r| r["stage"] == "invocation").unwrap();
    assert!(invocation["durationNs"].as_u64().unwrap() >= delay.as_nanos() as u64);
}

#[test]
fn trace_conflicts_with_posix_and_flock_owners_without_appending() {
    let f = Fixture::new();
    let path = f.0.join("trace");
    fs::write(&path, "unfinished").unwrap();
    for posix in [true, false] {
        let owner = fs::OpenOptions::new().write(true).open(&path).unwrap();
        if posix {
            // SAFETY: owner is live at offset zero. Length zero locks through EOF like FileChannel.
            assert_eq!(
                unsafe { libc::lockf(owner.as_raw_fd(), libc::F_TLOCK, 0) },
                0
            );
        } else {
            owner.try_lock().unwrap();
        }
        let out = f
            .command()
            .args(["--trace-performance=trace", "--version"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            out.stderr,
            b"VisionTest performance trace is unavailable or incomplete.\n"
        );
        assert_eq!(fs::read(&path).unwrap(), b"unfinished");
    }
}

#[test]
fn missing_command_finalizes_tracing_even_if_stdout_is_closed() {
    let f = Fixture::new();
    let help = f.command().arg("--help").output().unwrap().stdout;
    let out = f
        .command()
        .args(["--trace-performance", "trace"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(out.stdout, help);
    assert!(out.stderr.is_empty(), "{out:?}");
    let records = f.records("trace");
    assert!(
        records
            .iter()
            .any(|r| r["stage"] == "invocation" && r["operation"] == "help")
    );

    let out = f
        .command()
        .args(["--standalone", "--trace-performance=."])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(out.stdout, help);
    assert_eq!(
        out.stderr,
        b"VisionTest performance trace is unavailable or incomplete.\n"
    );

    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = f
        .command()
        .arg("--trace-performance=closed")
        .stdout(writer)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    f.records("closed");
    assert!(!f.0.join("d").exists());
}

#[test]
fn trace_validation_and_unavailable_files_preserve_cli_outcomes() {
    let f = Fixture::new();
    for arg in ["--trace-performance", "--trace-performance=  "] {
        let out = f.command().arg(arg).output().unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains("--trace-performance"));
    }
    symlink("untouched", f.0.join("private")).unwrap();
    let out = f
        .command()
        .args(["--trace-performance=private", "--version"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        out.stderr,
        b"VisionTest performance trace is unavailable or incomplete.\n"
    );
    assert!(!f.0.join("untouched").exists());
    let out = f
        .command()
        .args(["--trace-performance=trace", "press_back", "-p", "ios"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(5));
    let records = f.records("trace");
    assert!(
        records
            .iter()
            .any(|r| r["stage"] == "invocation" && r["errorCategory"] == "unsupported_platform")
    );
    assert!(!f.0.join("d").exists());
}

#[test]
fn mcp_uses_one_session_and_never_logs_unknown_names_or_arguments() {
    let f = Fixture::new();
    let mut child = f
        .command()
        .args(["serve", "--trace-performance", "ignored"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    for (id, name) in ["available_device_android", "private-tool"]
        .iter()
        .enumerate()
    {
        let line = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":{"data":"private-argument"}}});
        writeln!(child.stdin.as_mut().unwrap(), "{line}").unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8(out.stdout).unwrap().lines().count(), 2);
    let records = f.records("mcp.jsonl");
    assert_eq!(records[0]["mode"], "mcp");
    assert_eq!(records.last().unwrap()["invocationsStarted"], 2);
    for (seq, name) in [(1, "available_device_android"), (2, "other")] {
        let invocation = records
            .iter()
            .find(|r| {
                r["stage"] == "invocation"
                    && r["operation"] == name
                    && r["invocationSequence"] == seq
            })
            .unwrap();
        let metrics = &invocation["metrics"];
        assert!(metrics.get("ipcHandshakeNs").is_none());
        assert!(metrics.get("executionNs").is_none());
        if seq == 1 {
            let queued = metrics["queueWaitNs"].as_u64().unwrap();
            let operation = records.iter().find(|r| r["stage"] == "operation").unwrap();
            assert_eq!(operation["invocationId"], invocation["invocationId"]);
            assert!(
                queued + operation["durationNs"].as_u64().unwrap()
                    <= invocation["durationNs"].as_u64().unwrap()
            );
        } else {
            assert!(metrics.get("queueWaitNs").is_none());
        }
    }
    assert!(!f.0.join("ignored").exists());
}
