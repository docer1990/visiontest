use serde_json::{Value, json};
use std::fs;
use std::io::Write;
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
            .env("VISIONTEST_EXPERIMENTAL_RUST_HOST", "1")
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
    }
    assert!(!f.0.join("mcp.jsonl").exists());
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
        assert!(records.iter().any(|r| r["stage"] == "invocation"
            && r["operation"] == name
            && r["invocationSequence"] == seq));
    }
    assert!(!f.0.join("ignored").exists());
}
