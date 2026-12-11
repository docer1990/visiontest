"""Exercise the development Rust host against local Android and iOS wire fixtures."""

import http.server
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import ExitStack


class Backend(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send_json(self, payload):
        body = json.dumps(payload).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        assert self.path == "/health"
        self.send_json({"status": "ok"})

    def do_POST(self):
        assert self.path == "/jsonrpc"
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.server.fail_posts:
            body = b"fixture unavailable"
            self.send_response(503)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        if request["method"] == "ui.tapByCoordinates":
            self.server.taps.append(request["params"])
            self.close_connection = True
            return
        if request["method"] == "device.getInfo":
            result = {
                "success": True,
                "displayWidth": 1080,
                "displayHeight": 1920,
                "displayRotation": 0,
                "productName": "fixture",
                **({"sdkVersion": 36} if self.server.server_port == 9008 else {"osVersion": "26"}),
            }
        else:
            assert request["method"] == "ui.screenshot"
            result = {"success": True, "pngBase64": "iVBORw0KGgo="}
        self.send_json({"jsonrpc": "2.0", "id": request["id"], "result": result})


def fixture_executable(path, body):
    path.write_text("#!/bin/sh\n" + body)
    path.chmod(0o700)


def smoke(binary):
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="vt-rust-", dir="/tmp")))
        bin_dir = root / "bin"
        bin_dir.mkdir()
        fixture_executable(bin_dir / "adb", """
if [ "$5" = devices ]; then
    printf 'List of devices attached\nfixture\tdevice\n'
else
    printf 'fixture tcp:9008 tcp:9008\n'
fi
""")
        fixture_executable(bin_dir / "xcrun", """
printf '%s\n' '{"devices":{"com.apple.CoreSimulator.SimRuntime.iOS-26":[{"state":"Booted","udid":"fixture"}]}}'
""")
        env = {
            "PATH": str(bin_dir),
            "LANG": "C",
            "JAVA_HOME": str(root / "absent-java"),
            "VISIONTEST_EXPERIMENTAL_RUST_HOST": "1",
            "VISIONTEST_DAEMON_DIR": str(root / "daemon"),
        }

        def cli(*args):
            return subprocess.run(
                [binary, *args], env=env, cwd=root, capture_output=True, timeout=20,
                stdin=subprocess.DEVNULL, check=False,
            )

        invalid = cli("get_device_info")
        assert invalid.returncode == 2, invalid
        assert not (root / "daemon").exists()
        invalid_init = cli("init", "--agent", "codex,unknown")
        assert invalid_init.returncode == 2, invalid_init
        assert not (root / ".agents").exists()
        init = cli("init", "--agent", "codex")
        assert init.returncode == 0, init
        assert "name: visiontest" in (root / ".agents/skills/visiontest/SKILL.md").read_text()
        assert not (root / "daemon").exists()
        for port in (9008, 9009):
            server = stack.enter_context(http.server.ThreadingHTTPServer(("127.0.0.1", port), Backend))
            server.taps = []
            server.fail_posts = False
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            stack.callback(server.shutdown)

        stack.callback(cli, "daemon", "stop")
        for platform in ("android", "ios"):
            info = cli("get_device_info", "-p", platform, "--json")
            assert info.returncode == 0, info
            assert json.loads(info.stdout)["productName"] == "fixture"
            direct = cli("--standalone", "get_device_info", "-p", platform, "--json")
            assert direct.returncode == 0 and json.loads(direct.stdout) == json.loads(info.stdout), direct
            shot = cli("screenshot", "-p", platform, "--output", f"evidence/{platform}.png")
            assert shot.returncode == 0, shot
            assert (root / "evidence" / f"{platform}.png").read_bytes() == b"\x89PNG\r\n\x1a\n"

        messages = [
            {"id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "smoke", "version": "1"}}},
            {"method": "notifications/initialized"},
            {"id": 2, "method": "tools/list"},
            {"id": 3, "method": "tools/call", "params": {"name": "android_get_device_info", "arguments": {}}},
            {"id": 4, "method": "tools/call", "params": {"name": "ios_screenshot", "arguments": {"outputPath": "evidence/mcp.png"}}},
        ]
        payload = "".join(json.dumps({"jsonrpc": "2.0", **msg}) + "\n" for msg in messages).encode()
        mcp = subprocess.run([binary, "serve", "ignored"], input=payload, env=env, cwd=root, capture_output=True, timeout=20)
        assert mcp.returncode == 0, mcp
        responses = {message["id"]: message for message in map(json.loads, mcp.stdout.splitlines())}
        assert responses[1]["result"]["serverInfo"]["name"] == "vision-test", responses
        assert len(responses[2]["result"]["tools"]) == 4, responses
        assert "fixture" in responses[3]["result"]["content"][0]["text"], responses
        assert "Screenshot saved to " in responses[4]["result"]["content"][0]["text"], responses
        assert (root / "evidence/mcp.png").read_bytes() == b"\x89PNG\r\n\x1a\n"

        server.fail_posts = True
        failed_mcp = subprocess.run(
            [binary, "serve"], input=payload, env=env, cwd=root, capture_output=True, timeout=20,
        )
        assert failed_mcp.returncode == 0, failed_mcp
        responses = {message["id"]: message for message in map(json.loads, failed_mcp.stdout.splitlines())}
        assert responses[4]["result"]["content"][0]["text"] == (
            "Command execution failed (code: 503): HTTP error: 503 - fixture unavailable [Code: ERR_CMD_FAILED]"
        ), responses
        server.fail_posts = False

        flow = ("--standalone", "flow", "-p", "ios", "--step", "tap_by_coordinates 100 200")
        invalid_flow = cli(*flow, "--step", "tap_by_coordinates invalid 400", "--json")
        assert invalid_flow.returncode == 2, invalid_flow
        assert server.taps == [], server.taps
        failed_flow = cli(*flow, "--step", "tap_by_coordinates 300 400", "--json")
        assert failed_flow.returncode == 1, failed_flow
        report = json.loads(failed_flow.stdout)
        assert [(step["status"], step["certainty"]) for step in report["steps"]] == [
            ("uncertain", "unknown"), ("skipped", "not_executed")
        ], report
        assert server.taps == [{"x": 100, "y": 200}], server.taps

        status = cli("daemon", "status", "--json")
        assert status.returncode == 0 and json.loads(status.stdout)["running"], status
        pid = json.loads(status.stdout)["pid"]
        assert os.getsid(pid) == pid, status
        stop = cli("daemon", "stop", "--json")
        assert stop.returncode == 0 and json.loads(stop.stdout)["accepted"], stop


def check_kotlin_daemon_coexistence(binary, jar):
    with tempfile.TemporaryDirectory(prefix="vt-upgrade-", dir="/tmp") as directory:
        runtime = str(Path(directory) / "daemon")
        kotlin = dict(os.environ, VISIONTEST_DAEMON_DIR=runtime, VISIONTEST_JAR=jar)
        kotlin.pop("VISIONTEST_EXPERIMENTAL_RUST_HOST", None)
        rust = dict(kotlin, VISIONTEST_EXPERIMENTAL_RUST_HOST="1", JAVA_HOME=directory)

        def invoke(environment, *args):
            return subprocess.run(
                [binary, *args], env=environment, capture_output=True, timeout=20,
                stdin=subprocess.DEVNULL, check=False,
            )

        try:
            original = invoke(kotlin, "daemon", "start", "--json")
            assert original.returncode == 0, original
            pid = json.loads(original.stdout)["pid"]
            rejected = invoke(rust, "get_device_info", "-p", "ios")
            assert rejected.returncode == 1 and b"Incompatible daemon application build" in rejected.stderr, rejected
            status = invoke(rust, "daemon", "status", "--json")
            assert status.returncode == 0, status
            assert json.loads(status.stdout)["pid"] == pid
            assert not json.loads(status.stdout)["compatible"]
            stop = invoke(rust, "daemon", "stop", "--json")
            assert stop.returncode == 0 and json.loads(stop.stdout)["accepted"], stop

            deadline = time.monotonic() + 5
            while (Path(runtime) / "ready.json").is_file() and time.monotonic() < deadline:
                time.sleep(0.05)
            started = invoke(rust, "daemon", "start", "--json")
            assert started.returncode == 0, started
            reverse_status = invoke(kotlin, "daemon", "status", "--json")
            assert reverse_status.returncode == 0, reverse_status
            assert not json.loads(reverse_status.stdout)["compatible"]
            reverse_stop = invoke(kotlin, "daemon", "stop", "--json")
            assert reverse_stop.returncode == 0 and json.loads(reverse_stop.stdout)["accepted"], reverse_stop
        finally:
            invoke(kotlin, "daemon", "stop")


if __name__ == "__main__":
    executable = str(Path(sys.argv[1]).resolve())
    smoke(executable)
    if len(sys.argv) > 2:
        check_kotlin_daemon_coexistence(executable, str(Path(sys.argv[2]).resolve()))
