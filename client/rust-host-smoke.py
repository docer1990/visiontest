"""Exercise the Rust host against local Android and iOS wire fixtures."""

import http.server
import json
import os
from pathlib import Path
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager


MUTATIONS = {
    "ui.tapOnElement", "ui.inputText", "ui.longPress", "ui.doubleTap", "ui.swipeOnElement",
    "ui.tapByCoordinates", "ui.swipe", "ui.swipeByDirection", "device.pressHome",
    "device.pressBack", "ui.clearText", "ui.pressKey", "ui.dismissKeyboard", "ui.handleAlert",
}


class Backend(http.server.BaseHTTPRequestHandler):
    def hold_response(self, phase):
        hold = self.server.hold
        if hold is None or hold[0] != phase:
            return False
        _, entered, release = hold
        entered.set()
        release.wait(timeout=20)
        return True

    def log_message(self, *_):
        pass

    def send_json(self, payload, *, pad_to=0):
        body = payload if isinstance(payload, bytes) else json.dumps(payload).encode().ljust(pad_to)
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        assert self.path == "/health"
        self.server.health_checks += 1
        if getattr(self.server, "unavailable_once", False):
            self.server.unavailable_once = False
            self.send_error(503)
            return
        if self.hold_response("health"):
            return
        if len(self.server.actions) >= self.server.pause_after:
            self.hold_response("before_health_success")
        try:
            self.send_json({"status": "ok"})
        except (BrokenPipeError, ConnectionResetError):
            # A cancelled probe can disconnect before we release it.
            pass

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
        method = request["method"]
        if method in ("ui.findElement", "ui.getInteractiveElements"):
            self.server.inspections.append((method, request["params"]))
            replies = self.server.inspection_replies
            reply = replies.pop(0) if len(replies) > 1 else replies[0]
            self.send_json({"jsonrpc": "2.0", "id": request["id"], **reply})
            if len(self.server.inspections) == 2:
                self.server.second_poll.set()
            return
        if method in MUTATIONS:
            self.server.actions.append((method, request["params"]))
            if self.hold_response("action"):
                return
            reply = self.server.action_reply
            if isinstance(reply, list):
                reply = reply.pop(0)
            if reply is None:
                self.close_connection = True
                return
            if isinstance(reply, bytes):
                self.send_json(reply)
                return
            self.send_json(
                {"jsonrpc": "2.0", "id": request["id"], **reply},
                pad_to=self.server.action_reply_size,
            )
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
        elif request["method"] == "ui.dumpHierarchy":
            if self.hold_response("expire_evidence"):
                return
            self.hold_response("hierarchy")
            self.server.hierarchy_requests.append(request["params"])
            if request["params"].get("bundleId") == "com.example.missing":
                self.send_json({
                    "jsonrpc": "2.0", "id": request["id"],
                    "error": {"code": -32000, "message": "App not available"},
                })
                return
            result = {"success": True, "hierarchy": self.server.hierarchy}
        else:
            assert request["method"] == "ui.screenshot"
            result = {"success": True, "pngBase64": "iVBORw0KGgo="}
        self.send_json({"jsonrpc": "2.0", "id": request["id"], "result": result})


def fixture_executable(path, body):
    path.write_text("#!/bin/sh\n" + body)
    path.chmod(0o700)


@contextmanager
def expect_inspection(server, method, params, *replies):
    before = server.health_checks
    server.inspections.clear()
    server.second_poll.clear()
    server.inspection_replies = list(replies)
    yield
    assert server.health_checks == before + 1, server.health_checks - before
    assert server.inspections == [(method, params)] * len(replies), server.inspections


def tool_call(request_id, name, arguments):
    return (json.dumps({
        "jsonrpc": "2.0", "id": request_id, "method": "tools/call",
        "params": {"name": name, "arguments": arguments},
    }) + "\n").encode()


def check_element_cancellation(binary, env, root, platform, server):
    entered, release = threading.Event(), threading.Event()
    name = platform + "_input_text"
    before = len(server.actions)
    with subprocess.Popen([binary, "serve"], env=env, cwd=root, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as client:
        server.hold = ("action", entered, release)
        try:
            client.stdin.write(tool_call(1, name, {"text": "first"}))
            client.stdin.flush()
            assert entered.wait(timeout=5)
            cancel = b'{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}\n'
            output, errors = client.communicate(cancel + tool_call(2, name, {"text": "second"}), timeout=5)
            assert client.returncode == 0 and json.loads(output)["id"] == 2, (output, errors)
            assert b"fenced" in output and server.actions[before:] == [("ui.inputText", {"text": "first"})]
        finally:
            release.set()
            server.hold = None
            if client.poll() is None:
                client.kill()


def check_element_actions(cli, platform, server):
    prefix = platform + "_"
    cases = [
        ("tap_on_element", "--text Save", "ui.tapOnElement", {"text": "Save", "timeoutMs": 10000}),
        ("input_text", "hello --target-resource-id field", "ui.inputText",
         {"text": "hello", "targetResourceId": "field", "timeoutMs": 10000}),
        ("long_press", "--x 0 --y 20", "ui.longPress", {"x": 0, "y": 20}),
        ("double_tap", "--text Save --timeout 100", "ui.doubleTap", {"text": "Save", "timeoutMs": 100}),
        ("swipe_on_element", "left --text Card", "ui.swipeOnElement",
         {"direction": "left", "speed": "normal", "text": "Card"}),
    ]
    for command, options, method, params in cases:
        for mode in ((), ("--standalone",)):
            before = len(server.actions)
            call = cli(*mode, command, "-p", platform, *options.split(), "--json")
            assert call.returncode == 0 and json.loads(call.stdout)["success"], call
            assert server.actions[before:] == [(method, params)]
        name = command if platform == "android" and command == "tap_on_element" else prefix + command
        before = len(server.actions)
        reply = cli("serve", input_data=tool_call(1, name, params))
        assert json.loads(json.loads(reply.stdout)["result"]["content"][0]["text"])["result"]["success"]
        assert server.actions[before:] == [(method, params)]
    before = len(server.actions)
    steps = [arg for cmd, opts, _, _ in cases for arg in ("--step", f"{cmd} {opts}")]
    invalid = cli("flow", "-p", platform, *steps, "--step", "double_tap --x 1")
    assert invalid.returncode == 2 and len(server.actions) == before
    flow = cli("flow", "-p", platform, *steps, "--json")
    assert flow.returncode == 0 and server.actions[before:] == [(m, p) for _, _, m, p in cases], flow
    server.action_reply = None
    try:
        before = len(server.actions)
        lost = cli("--standalone", "flow", "-p", platform, *steps, "--json")
        assert lost.returncode == 1 and b"do not replay" in lost.stderr, lost
        assert server.actions[before:] == [(cases[0][2], cases[0][3])]
    finally:
        server.action_reply = {"result": {"success": True, "extra": "preserved"}}


def check_lost_recorded_reply(cli, closed_stdout, root, server, env, mode):
    flow = (*mode, "flow", "-p", "ios", "--record", "--json", "--step", "press_home",
            "--step", "tap_by_coordinates 100 200", "--step", "dismiss_keyboard")
    confirmed = {"success": True, "extra": "first reply"}
    for closed in (False, True):
        # A lost reply fences iOS for the lifetime of this daemon.
        directory = root / ("closed-daemon" if closed else "lost-daemon")
        environment = dict(env, VISIONTEST_DAEMON_DIR=str(directory))
        server.action_reply = [{"result": confirmed}, None]
        before = len(server.actions)
        try:
            if closed:
                result = closed_stdout(*flow, standalone=False, environment=environment)
                assert b"reply received" in result.stderr, result
            else:
                result = cli(*flow, environment=environment)
                report = json.loads(result.stdout)
                assert report["failedStep"] == "step-2" and report["skippedSteps"] == ["step-3"], report
                assert [(s["status"], s["certainty"]) for s in report["steps"]] == [
                    ("succeeded", "confirmed"), ("uncertain", "unknown"), ("skipped", "not_executed"),
                ], report
                assert [s["result"] for s in report["steps"]] == [confirmed, None, None], report
                assert report["error"] == report["steps"][1]["error"], report
                assert "action outcome is uncertain" in report["error"]["message"], report
                assert report["recording"]["phase"] == "finalize" and report["recording"]["path"] is None, report
            assert result.returncode == 1 and b"action outcome is uncertain, do not replay" in result.stderr, result
            if not mode:
                blocked = cli("press_home", "-p", "ios", environment=environment)
                assert b"fenced" in blocked.stderr, blocked
            assert server.actions[before:] == [
                ("device.pressHome", {}), ("ui.tapByCoordinates", {"x": 100, "y": 200}),
            ], server.actions[before:]
        finally:
            if not mode:
                cli("daemon", "stop", environment=environment)


def check_recording(cli, closed_stdout, root, server, binary, env):
    # The fixture emits a single structurally addressable H.264 sample.
    def words(*values):
        return b"".join(n.to_bytes(4, "big") for n in values)

    def atom(name, content):
        return words(len(content) + 8) + name + content

    visual = bytearray(78)
    for index in (7, 25, 27, 41):
        visual[index] = 1
    avc = bytes([1, 66, 0, 30, 255, 225, 0, 2, 103, 66, 1, 0, 2, 104, 128])
    description = atom(b"stsd", words(0, 1) + atom(b"avc1", visual + atom(b"avcC", avc)))
    tables = (description + atom(b"stsz", words(0, 0, 1, 5)) + atom(b"stco", words(0, 1, 28))
              + atom(b"stsc", words(0, 1, 1, 1, 1)))
    reference = atom(b"dinf", atom(b"dref", words(0, 1) + atom(b"url ", words(1))))
    media = atom(b"mdia", atom(b"hdlr", words(0, 0) + b"vide" + words(0, 0, 0))
                 + atom(b"minf", reference + atom(b"stbl", tables)))
    movie = (atom(b"ftyp", b"isom" + words(0) + b"isom") + atom(b"mdat", words(1) + b"e")
             + atom(b"moov", atom(b"trak", media)))
    (root / "movie").write_bytes(movie)
    (root / "recorder.py").write_text("""
import pathlib, signal, sys, time
path = pathlib.Path(sys.argv[1])
def stop(*args):
    if pathlib.Path("slow-stop").exists():
        time.sleep(2.2)
    path.write_bytes(pathlib.Path("movie").read_bytes())
    sys.exit(0)
signal.signal(signal.SIGINT, stop)
if pathlib.Path("fail-start").exists():
    sys.exit(5)
print("Recording started", file=sys.stderr, flush=True)
while not pathlib.Path("exit-gate").exists():
    time.sleep(.01)
stop()
""")
    normal = server.action_reply
    inventory = root / "bin" / "xcrun"
    original = inventory.read_text()
    try:
        inventory.write_text(original.replace('"udid":"fixture"', '"udid":null'))
        for mode in ((), ("--standalone",)):
            before = (root / "commands").read_text()
            invalid = cli(*mode, "flow", "-p", "ios", "--record", "--json", "--step", "press_home")
            assert invalid.returncode == 1, invalid
            assert b"Malformed simctl device inventory" in invalid.stdout, invalid
            assert "simctl io" not in (root / "commands").read_text()[len(before):]
    finally:
        inventory.write_text(original)
    for mode in ((), ("--standalone",)):
        flow = (*mode, "flow", "-p", "ios", "--record", "--json", "--step", "press_home",
                "--observe", "hierarchy", "--on-failure", "screenshot")
        (root / "fail-start").touch()
        before = server.health_checks
        result = cli(*flow)
        (root / "fail-start").unlink()
        report = json.loads(result.stdout)
        assert result.returncode == 1 and report["recording"]["phase"] == "start", result
        assert server.health_checks == before and report["evidence"][0]["status"] == "skipped"
        result = cli(*flow)
        assert result.returncode == 0, result
        report = json.loads(result.stdout)
        video = Path(report["recording"]["path"])
        assert video.read_bytes() == movie
        assert video.stat().st_mode & 0o777 == 0o600
        assert video.parent.stat().st_mode & 0o777 == 0o700
        assert video.parent == Path(report["observations"][0]["result"]["path"]).parent
        assert not list(video.parent.glob(".*"))
        (root / "movie").write_bytes(b"invalid")
        try:
            for failure in (False, True):
                if failure:
                    server.action_reply = {"result": {"success": False, "error": "primary"}}
                result = cli(*flow)
                report = json.loads(result.stdout)
                assert result.returncode == 1 and report["recording"]["phase"] == "finalize", result
                assert report["recording"]["path"] is None
                if failure:
                    assert report["error"]["message"] == "primary"
                    assert report["evidence"][0]["status"] == "succeeded"
                else:
                    assert report["steps"][0]["status"] == "succeeded" and report["failedStep"] is None
            check_lost_recorded_reply(cli, closed_stdout, root, server, env, mode)
        finally:
            server.action_reply = normal
            (root / "movie").write_bytes(movie)

    entered, release = threading.Event(), threading.Event()
    server.hold = ("action", entered, release)
    (root / "slow-stop").touch()
    try:
        with subprocess.Popen([binary, *flow], cwd=root, env=env, stdin=subprocess.DEVNULL,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE) as running:
            assert entered.wait(5)
            running.send_signal(signal.SIGTERM)
            stdout, stderr = running.communicate(timeout=10)
            assert running.returncode == 1 and stdout, (stdout, stderr)
            report = json.loads(stdout)
            assert report["steps"][0]["status"] == "uncertain" and b"do not replay" in stderr
            assert Path(report["recording"]["path"]).read_bytes() == movie
    finally:
        release.set()
        (root / "slow-stop").unlink()
    entered, release = threading.Event(), threading.Event()
    server.hold = ("action", entered, release)
    before = len(server.actions)

    def disconnect():
        if entered.wait(5):
            (root / "exit-gate").touch()
    watcher = threading.Thread(target=disconnect)
    watcher.start()
    try:
        result = cli(*flow, "--step", "press_home")
        report = json.loads(result.stdout)
        assert result.returncode == 1 and report["recording"]["phase"] == "record", result
        assert report["error"]["type"] == "RecordingException", report
        assert b"do not replay" in result.stderr, result
        assert Path(report["recording"]["path"]).read_bytes() == movie
        assert [s["status"] for s in report["steps"]] == ["uncertain", "skipped"]
        assert report["evidence"][0]["status"] == "succeeded"
        assert len(server.actions) == before + 1
    finally:
        server.hold = None
        release.set()
        watcher.join()


def check_flow_reads(cli, platform, server, root):
    scope = ("--bundle-id", "example.app") if platform == "ios" else ()
    absent = {"result": {"found": False}}
    full = {"result": {"success": True, "count": 0, "elements": []}}
    normal = server.action_reply
    try:
        for mode in ((), ("--standalone",)):
            flow = (*mode, "flow", "-p", platform, "--json")
            before = server.health_checks
            invalid = cli(*flow, "--step", "press_home", "--step", "wait_for_element --gone",
                          "--record", "--observe", "hierarchy")
            assert invalid.returncode == 2 and not invalid.stdout, invalid
            assert server.health_checks == before
            server.inspection_replies = [absent, full]
            server.inspections.clear()
            trace_path = f"trace-{platform}-{'standalone' if mode else 'daemon'}.jsonl"
            result = cli(*mode, "--trace-performance", trace_path, "flow", "-p", platform, "--json",
                         *scope, "--stdin", "--observe", "screenshot", "--observe", "hierarchy",
                         "--observe", "interactive-elements", "--compact", "--on-failure", "screenshot",
                         input_data=b"wait_for_element --text Gone --gone\nscreenshot --output 'relative path.png'\n")
            assert result.returncode == 0, result
            report = json.loads(result.stdout)
            assert "recording" not in report and b"pngBase64" not in result.stdout
            trace = (root / trace_path).read_text()
            assert "example.app" not in trace and "relative path" not in trace and "Gone" not in trace
            spans = [json.loads(line) for line in trace.splitlines()]
            assert spans[-1]["complete"] and spans[-1]["invocationsCompleted"] == 1
            check_poll_parents(spans)
            assert {"operation", "component.init", "http.exchange", "poll", "screenshot.write"} <= {
                span.get("stage") for span in spans if span.get("operation") == "flow"
            }, spans
            assert report["steps"][0]["result"] == {"found": False, "condition": "gone", "satisfied": True}
            assert server.inspections == [
                ("ui.findElement", {"text": "Gone"}),
                ("ui.getInteractiveElements", {"bundleId": "example.app"} if scope else {}),
            ], server.inspections
            assert Path(report["steps"][1]["result"]["path"]) == root.resolve() / "relative path.png"
            png, xml, elements = [r["result"] for r in report["observations"]]
            assert Path(png["path"]).read_bytes() == b"\x89PNG\r\n\x1a\n"
            assert Path(xml["path"]).read_text() == server.hierarchy
            assert Path(xml["path"]).parent == Path(png["path"]).parent
            assert Path(xml["path"]).parent.parent == root.resolve() / "flow-artifacts"
            assert elements["format"] == "compact-v1" and report["evidence"][0]["status"] == "skipped"
            assert server.hierarchy_requests[-1] == ({"bundleId": "example.app"} if scope else {})

            server.action_reply = {"result": {"success": False, "error": "original"}}
            server.inspection_replies = [{"error": {"code": -32000, "message": "secondary"}}]
            failed = cli(*flow, "--step", "press_home", "--step", "screenshot",
                         "--observe", "hierarchy", "--on-failure", "interactive-elements",
                         "--on-failure", "screenshot")
            assert failed.returncode == 1, failed
            report = json.loads(failed.stdout)
            assert report["error"]["message"] == "original" and report["failedStep"] == "step-1"
            assert report["observations"][0]["status"] == report["steps"][1]["status"] == "skipped"
            assert [r["status"] for r in report["evidence"]] == ["failed", "succeeded"]
            assert report["evidence"][0]["error"]["type"] == "RpcError"
            entered, release = threading.Event(), threading.Event()
            server.hold = ("expire_evidence", entered, release)
            try:
                expired = cli(*flow, "--step", "press_home", "--evidence-timeout", "300",
                              "--on-failure", "hierarchy", "--on-failure", "screenshot")
                report = json.loads(expired.stdout)
                assert entered.is_set() and report["error"]["message"] == "original", expired
                assert [r["status"] for r in report["evidence"]] == ["failed", "skipped"], report
            finally:
                server.hold = None
                release.set()
            server.action_reply = normal
            failed = cli(*flow, "--step", "screenshot", "--observe", "interactive-elements",
                         "--observe", "screenshot", "--on-failure", "hierarchy")
            assert failed.returncode == 1, failed
            report = json.loads(failed.stdout)
            assert report["steps"][0]["status"] == "succeeded" and report["failedStep"] is None
            assert [r["status"] for r in report["observations"]] == ["failed", "skipped"]
            assert report["evidence"][0]["status"] == "succeeded"
            text = cli(*mode, "flow", "-p", platform, "--step", "screenshot", "--observe", "hierarchy",
                       "--on-failure", "screenshot")
            assert text.returncode == 0 and b"Final hierarchy:" in text.stdout, text
            assert b"Evidence screenshot:" in text.stdout and Path(os.fsdecode(text.stdout.splitlines()[1])).is_file()
    finally:
        server.action_reply = normal
        server.inspections.clear()
        server.inspection_replies = [absent]


def check_poll_parents(records):
    poll, = (r for r in records if r.get("stage") == "poll")
    count = poll["metrics"]["pollCount"]
    assert count > 0
    children = [r["stage"] for r in records if r.get("parentSpanId") == poll["spanId"]]
    for stage, expected in [("request.prepare", count), ("http.exchange", count),
                            ("response.process", 2 * count)]:
        assert children.count(stage) == expected, (stage, children)
    health = [r for r in records if r.get("stage") == "health"]
    assert health and all(r["parentSpanId"] == poll["parentSpanId"] for r in health), health


def check_cli_trace(path, outcome, *stages):
    records = [json.loads(line) for line in path.read_text().splitlines()]
    path.unlink()
    assert records[-1].get("complete") is True, records[-1]
    for stage in (*stages, "operation", "invocation"):
        event, = (r for r in records if r.get("stage") == stage)
        assert event["outcome"] == outcome, event
        if outcome != "thrown":
            assert "errorCategory" not in event, event
    return records


def check_cancelled_evidence(cli, binary, env, root, server):
    trace = root / "cancelled-evidence.jsonl"
    entered, release = threading.Event(), threading.Event()
    normal = server.action_reply
    server.action_reply = {"result": {"success": False, "error": "original"}}
    server.hold = ("expire_evidence", entered, release)
    with subprocess.Popen(
        [binary, "--trace-performance", trace, "flow", "-p", "ios", "--step", "press_home",
         "--on-failure", "hierarchy", "--evidence-timeout", "15000"],
        env=env, cwd=root, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as client:
        try:
            assert entered.wait(timeout=5), "failure evidence did not start"
            client.kill()
            client.wait(timeout=5)
            deadline = time.monotonic() + 5
            while json.loads(cli("daemon", "status", "--json").stdout)["active"]:
                assert time.monotonic() < deadline, "daemon did not cancel evidence"
                time.sleep(0.05)
            records = check_cli_trace(trace, "thrown")
            assert any(r.get("stage") == "http.exchange" and r["outcome"] == "cancelled"
                       for r in records), records
        finally:
            server.action_reply = normal
            server.hold = None
            release.set()
            if client.poll() is None:
                client.kill()


def check_cli_http_cancellation(binary, env, root, server):
    trace = root / "cancelled.jsonl"
    entered, release = threading.Event(), threading.Event()
    before = len(server.actions)
    server.hold = ("action", entered, release)
    with subprocess.Popen(
        [binary, "--standalone", "--trace-performance", trace, "press_home", "-p", "android"],
        env=env, cwd=root, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as client:
        try:
            assert entered.wait(timeout=5), "action was not dispatched"
            client.send_signal(signal.SIGTERM)
            output, error = client.communicate(timeout=5)
            assert client.returncode == 1 and not output and b"do not replay" in error, error
            assert len(server.actions) == before + 1
            check_cli_trace(trace, "cancelled", "http.exchange")
        finally:
            server.hold = None
            release.set()
            if client.poll() is None:
                client.kill()


def check_inspection(cli, platform, server, root, env):
    ios = platform == "ios"
    scope = {"bundleId": "example.app"} if ios else {}
    options = ("-p", platform) + (("--bundle-id", "example.app") if ios else ())
    selector = {"resourceId": "save", **scope}
    find = "ui.findElement"
    interactive = "ui.getInteractiveElements"
    present = {"result": {"found": True, "text": "Save", "extra": 7}}
    raw = {"jsonrpc": "2.0", "id": 1, **present}
    absent = {"result": {"found": False}}
    error = {"error": {"code": -32000, "message": "Lookup failed"}}
    geometry = {"bounds": "[0,0][10,10]", "centerX": 5, "centerY": 5}
    elements = [
        {"className": "Button", "resourceId": "save", "isEnabled": False, **geometry},
        {"className": "Button", "resourceId": "save", "centerX": 10, "centerY": 5},
        {"className": "Label", **geometry},
    ]
    full = {"result": {"success": True, "count": 3, "elements": elements}}
    compact = {
        "success": True, "format": "compact-v1", "count": 1, "observedCount": 3,
        "elements": [{
            "selector": {"resourceId": "save"}, "selectorMatches": 2,
            "type": "Button", "enabled": False, **geometry,
        }],
    }

    def mcp(name, args, outcome=None):
        payload = tool_call(1, ("ios_" if ios else "") + name, args)
        trace = root / "mcp-wait.jsonl"
        environment = dict(env, VISIONTEST_TRACE_PERFORMANCE=str(trace)) if outcome else env
        result = cli("serve", input_data=payload, environment=environment)
        assert result.returncode == 0, result
        if outcome:
            check_poll_parents(check_cli_trace(trace, outcome, "poll"))
        return json.loads(result.stdout)["result"]["content"][0]["text"]

    before = server.health_checks
    server.inspections.clear()
    for mode in ((), ("--standalone",)):
        for args in [
            ("find_element",),
            ("wait_for_element", "--text", "Save", "--timeout", "0"),
            ("get_interactive_elements", "--region", "0,0,10,10"),
        ]:
            invalid = cli(*mode, *args, *options)
            assert invalid.returncode == 2 and not invalid.stdout, invalid
    assert "ERR_INVALID_ARG" in mcp("find_element", scope)
    assert "ERR_INVALID_ARG" in mcp("wait_for_element", {**selector, "timeoutMs": 30001})
    assert "ERR_INVALID_ARG" in mcp("get_interactive_elements", {"type": "Button"})
    assert server.health_checks == before and not server.inspections

    for mode in ((), ("--standalone",)):
        wait = (*mode, "wait_for_element", *options, "--resource-id", "save")
        with expect_inspection(server, find, selector, present):
            result = cli(*mode, "find_element", *options, "--resource-id", "save")
            assert result.returncode == 0 and json.loads(result.stdout) == raw, result
        for reply, expected in [(present, present["result"]), (error, error)]:
            with expect_inspection(server, find, selector, reply):
                result = cli(*mode, "find_element", *options, "--resource-id", "save", "--json")
                assert result.returncode == 0 and json.loads(result.stdout) == expected, result
        with expect_inspection(server, interactive, scope, full):
            result = cli(*mode, "get_interactive_elements", *options, "--json")
            assert result.returncode == 0 and json.loads(result.stdout) == full["result"], result
        for flags in [("--compact",), ("--compact", "--json")]:
            with expect_inspection(server, interactive, scope, full):
                result = cli(*mode, "get_interactive_elements", *options, *flags)
                assert result.returncode == 0, result
                projected = json.loads(result.stdout)
                assert projected["format"] == "compact-v1"
                assert projected["count"] == projected["observedCount"] == len(elements)
                assert projected["elements"][0] == {
                    "selector": {"resourceId": "save"}, "selectorMatches": 2,
                    "type": "Button", "enabled": False,
                }
        with expect_inspection(server, interactive, {**scope, "includeDisabled": True}, full):
            result = cli(*mode, "get_interactive_elements", *options, "--include-disabled",
                         "--compact", "--type", "Button", "--region", "0,0,10,10", "--include-bounds")
            assert result.returncode == 0 and json.loads(result.stdout) == compact, result
        with expect_inspection(server, find, selector, absent, present):
            result = cli(*wait)
            assert result.returncode == 0 and result.stdout == b"Element appeared.\n", result
        with expect_inspection(server, find, selector, present, absent):
            result = cli(*wait, "--gone", "--json")
            assert result.returncode == 0 and json.loads(result.stdout) == {
                "found": False, "condition": "gone", "satisfied": True,
            }, result
        trace = root / "wait.jsonl"
        with expect_inspection(server, find, selector, error):
            result = cli("--trace-performance", trace, *wait, "--gone")
            assert result.returncode == 1 and not result.stdout and b"Lookup failed" in result.stderr, result
            check_poll_parents(check_cli_trace(trace, "thrown", "poll"))
        with expect_inspection(server, find, selector, absent):
            result = cli("--trace-performance", trace, *wait, "--timeout", "300")
            assert result.returncode == 1 and not result.stdout, result
            assert b"not found" in result.stderr and b"waited up to 300ms" in result.stderr, result
            check_poll_parents(check_cli_trace(trace, "timeout", "poll"))

    with expect_inspection(server, find, selector, present):
        assert json.loads(mcp("find_element", selector)) == raw
    with expect_inspection(server, interactive, {**scope, "includeDisabled": True}, full):
        assert json.loads(mcp("get_interactive_elements", {
            **scope, "includeDisabled": True, "compact": True,
            "type": "Button", "region": "0,0,10,10", "includeBounds": True,
        })) == compact
    with expect_inspection(server, find, selector, absent, present):
        assert json.loads(mcp("wait_for_element", selector)) == raw
    with expect_inspection(server, find, selector, present, absent):
        description = "resourceId='save'" + (", bundleId='example.app'" if ios else "")
        assert mcp("wait_until_gone", selector) == f"Element is no longer present ({description})."
    with expect_inspection(server, find, selector, present, {"result": {"found": "false"}}):
        message = mcp("wait_until_gone", selector, "thrown")
        assert "ERR_CMD_FAILED" in message and "boolean 'found'" in message, message
    with expect_inspection(server, find, selector, present):
        message = mcp("wait_until_gone", {**selector, "timeoutMs": 300}, "timeout")
        assert "ERR_TIMEOUT" in message and "still present" in message, message


def check_wait_cancellation(binary, env, root, platform, server):
    absent = {"result": {"found": False}}
    selector = {"text": "Missing"}
    name = "ios_wait_for_element" if platform == "ios" else "wait_for_element"
    with expect_inspection(server, "ui.findElement", selector, absent, absent), subprocess.Popen(
        [binary, "serve"], env=env, cwd=root, stdin=subprocess.PIPE,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as client:
        try:
            client.stdin.write(tool_call(1, name, selector))
            client.stdin.flush()
            assert server.second_poll.wait(timeout=5), "wait did not poll twice"
            cancel = b'{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}\n'
            output, errors = client.communicate(cancel, timeout=3)
            assert client.returncode == 0 and not output, (output, errors)
        finally:
            if client.poll() is None:
                client.kill()


def check_flow_probe_timeout(cli, ios, root, step, mode, diagnostic):
    entered, release = threading.Event(), threading.Event()
    ios.hold = ("health", entered, release)
    trace = root / "probe-timeout.jsonl"
    before = len(ios.actions)
    try:
        result = cli(*mode, "--trace-performance", trace, "flow", "-p", "ios", "--json",
                     "--step-timeout", "15000", "--step", step)
        assert entered.is_set() and result.returncode == 3, result
        report = json.loads(result.stdout)
        assert report["error"] == {"type": "CliExit", "message": diagnostic}, report
        assert result.stderr.decode().strip() == diagnostic, result
        assert report["steps"][0]["certainty"] == "confirmed" and len(ios.actions) == before
        check_cli_trace(trace, "timeout", "health")
    finally:
        ios.hold = None
        release.set()


def check_step_timeouts(cli, ios, root):
    check_flow_probe_timeout(cli, ios, root, "press_home", (),
                             "Automation server is not running. Run 'start_automation_server' first.")
    check_flow_probe_timeout(cli, ios, root, "screenshot", ("--standalone",),
                             "iOS automation server is not running. Use 'ios_start_automation_server' first.")
    flow = ("flow", "-p", "ios", "--json", "--step-timeout", "500",
            "--step", "press_home", "--step", "tap_by_coordinates 100 200")
    before = len(ios.actions)
    for phase, first in [("health", ("failed", "confirmed")), ("action", ("uncertain", "unknown"))]:
        entered, release = threading.Event(), threading.Event()
        ios.hold = (phase, entered, release)
        try:
            trace = root / "step-timeout.jsonl"
            result = cli("--trace-performance", trace, *flow)
            assert entered.is_set() and result.returncode == 1, (phase, result)
            check_cli_trace(trace, "timeout")
            report = json.loads(result.stdout)
            assert report["error"]["type"] == "TimeoutException", report
            assert [(step["status"], step["certainty"]) for step in report["steps"]] == [
                first, ("skipped", "not_executed"),
            ], report
        finally:
            ios.hold = None
            release.set()
        fenced = json.loads(cli("daemon", "status", "--json").stdout)["fenced"]
        if phase == "health":
            assert not fenced and len(ios.actions) == before, (fenced, ios.actions)
        else:
            assert fenced and b"do not replay" in result.stderr, result
            blocked = cli("press_home", "-p", "ios")
            assert b"fenced" in blocked.stderr, blocked
            assert ios.actions[before:] == [("device.pressHome", {})], ios.actions


def check_blocked_mcp_output(binary, env, root, android):
    def call(request_id, name):
        return (json.dumps({
            "jsonrpc": "2.0", "id": request_id, "method": "tools/call", "params": {"name": name},
        }) + "\n").encode()

    before = len(android.actions)
    with subprocess.Popen(
        [binary, "serve"], env=env, cwd=root, stdin=subprocess.PIPE,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as client:
        try:
            android.hierarchy = "z" * (2 * 1024 * 1024)
            client.stdin.write(call(1, "get_ui_hierarchy"))
            client.stdin.flush()
            assert select.select([client.stdout], [], [], 5)[0]
            android.hierarchy = "<hierarchy/>"
            # Leave stdout full until all eight action deadlines have passed.
            for request_id in range(2, 10):
                client.stdin.write(call(request_id, "android_press_home"))
            client.stdin.flush()
            time.sleep(11)
            for request_id in (10, 11):
                client.stdin.write(call(request_id, "get_ui_hierarchy"))
            client.stdin.flush()
            time.sleep(0.25)
            output, errors = client.communicate(timeout=10)
        finally:
            android.hierarchy = "<hierarchy/>"
            if client.poll() is None:
                client.kill()
        assert client.returncode == 0, errors
        replies = [json.loads(line) for line in output.splitlines()]
        assert sorted(reply["id"] for reply in replies) == list(range(1, 12))
        for reply in replies:
            assert "error" not in reply, reply.get("error")
            text = reply["result"]["content"][0]["text"]
            if 2 <= reply["id"] <= 9:
                assert "ERR_TIMEOUT" in text, reply["id"]
            else:
                assert json.loads(text)["result"]["success"]
        assert len(android.actions) == before


def check_inventory_timeout(cli, root, env):
    slow = root / "slow-bin"
    slow.mkdir()
    fixture_executable(slow / "adb", "exec /bin/sleep 15")
    fixture_executable(slow / "xcrun", "exec /bin/sleep 60")
    environment = dict(env, PATH=str(slow))
    # A slow iOS admission must not consume the Android request's queue budget.
    ios_env = dict(environment, VISIONTEST_DAEMON_DIR=str(root / "slow-ios"))

    def check(case):
        platform, mode, command = case
        trace = root / f"{platform}-{mode}-{command}.jsonl"
        if mode == "mcp":
            result = cli("serve", input_data=tool_call(1, "available_device_android", {}),
                         environment=dict(environment, VISIONTEST_TRACE_PERFORMANCE=str(trace)))
            assert result.returncode == 0, result
            text = json.loads(result.stdout)["result"]["content"][0]["text"]
            assert text == "ADB initialization failed: Unable to start ADB [Code: ERR_ADB_INIT]", text
        else:
            flags = ["--standalone"] if mode == "standalone" else []
            ios = platform == "ios"
            result = cli(*flags, "--trace-performance", trace, command, "-p", platform,
                         environment=ios_env if ios else environment, timeout=45 if ios else 20)
            assert result.returncode == 1 and not result.stdout, result
            message = b"Unable to start ADB" if platform == "android" else b"Inventory command deadline exceeded"
            assert message in result.stderr, result
        records = [json.loads(line) for line in trace.read_text().splitlines()]
        assert records[-1]["complete"]
        stages = ["adb" if platform == "android" else "simctl", "device.discovery", "invocation"]
        if command == "available_device":
            stages.append("operation")
        for stage in stages:
            event, = (r for r in records if r.get("stage") == stage)
            assert event["outcome"] == "timeout" and "errorCategory" not in event, event
            if stage == "simctl":
                assert event["durationNs"] >= 30_000_000_000, event

    cases = [
        ("ios", "standalone", "available_device"),
        ("ios", "daemon", "get_device_info"),
        ("android", "standalone", "available_device"),
        ("android", "daemon", "available_device"),
        ("android", "mcp", "available_device"),
    ]
    try:
        with ThreadPoolExecutor(max_workers=len(cases)) as workers:
            list(workers.map(check, cases))
    finally:
        cli("daemon", "stop", environment=ios_env)


def check_management_trace(binary, env, root, servers):
    # Keep artifact discovery independent of the source tree and any local builds.
    cwd = root / "trace-management"
    cwd.mkdir()
    executable = shutil.copy2(binary, cwd / "visiontest")
    trace = cwd / "trace.jsonl"
    environment = dict(env, VISIONTEST_DIR=str(cwd), VISIONTEST_TRACE_PERFORMANCE=str(trace))

    def check(platform, command, expected, message, app=None, code=0, offline=False):
        android = platform == "android"
        tool = command if android else "ios_" + command
        if android and app:
            tool += "_android"
        args = {("packageName" if android else "bundleId"): app} if app else {}
        for mcp in (False, True):
            servers[9008 if android else 9009].unavailable_once = offline
            argv = ["serve"] if mcp else [
                "--standalone", "--trace-performance", trace, command, "-p", platform, *args.values(),
            ]
            result = subprocess.run([executable, *argv], cwd=cwd, env=environment, timeout=10,
                                    input=tool_call(1, tool, args) if mcp else b"", capture_output=True)
            assert result.returncode == (0 if mcp else code), result
            if mcp:
                text = json.loads(result.stdout)["result"]["content"][0]["text"]
            else:
                text = (result.stderr if code else result.stdout).decode()
            assert message in text, result
            records = [json.loads(line) for line in trace.read_text().splitlines()]
            trace.unlink()
            operation, = (r for r in records if r.get("stage") == "operation")
            assert operation["operationOutcome"] == expected, operation
            assert operation["outcome"] == ("thrown" if code and not mcp else "returned"), operation

    for platform in ("android", "ios"):
        check(platform, "launch_app", "success", "Successfully launched", "dev.demo")
        check(platform, "launch_app", "failure",
              "Error launching app" if platform == "android" else "Failed to launch app",
              "dev.missing", code=1)
        check(platform, "automation_server_status", "success", "is running and accessible")
        check(platform, "automation_server_status", "failure", "is not running", offline=True)
    check("android", "install_automation_server", "failure", "Automation server APK not found")
    (cwd / "automation-server-test.apk").touch()
    check("android", "install_automation_server", "failure", "Main APK not found")
    check("ios", "start_automation_server", "failure", "Neither pre-built", offline=True)


def check_management(cli, binary, env, root, servers):
    app = "dev.demo"
    log = root / "commands"
    apk = root / "automation-server-test.apk"
    apk.touch()
    (root / "automation-server.apk").touch()
    env = dict(env, VISION_TEST_APK_PATH=apk.name)
    before = [server.health_checks for server in servers.values()]
    for mode in ((), ("--standalone",)):
        for platform in ("android", "ios"):
            for name in ("info_app", "launch_app"):
                invalid = cli(*mode, name, "-p", platform, "bad;name", environment=env)
                assert invalid.returncode == 2, invalid
            assert cli(*mode, "launch_app", "-p", platform, app, "--json").returncode == 2
        assert cli(*mode, "install_automation_server", "-p", "ios").returncode == 5
    assert not log.exists()
    assert not (root / "daemon").exists()

    def tool(name, args=None):
        call = subprocess.run([binary, "serve"], input=tool_call(1, name, args or {}),
                              env=env, cwd=root, capture_output=True, timeout=15, check=True)
        return json.loads(call.stdout)["result"]["content"][0]["text"]

    assert "ERR_INVALID_ARG" in tool("ios_launch_app", {"bundleId": "bad"})
    assert "ERR_INVALID_ARG" in tool("info_app_android", {"packageName": 42})
    assert not log.exists()
    for platform in ("android", "ios"):
        android = platform == "android"
        key = "packageName" if android else "bundleId"
        for name in ("available_device", "list_apps", "info_app", "launch_app"):
            identifier = (app,) if name in ("info_app", "launch_app") else ()
            mcp_name = name + "_android" if android else "ios_" + name
            text = tool(mcp_name, {key: app} if identifier else {})
            expected = {"available_device": "Device found:", "list_apps": "Found these apps: dev.demo",
                        "info_app": "App Information for dev.demo:", "launch_app": "Successfully launched"}
            assert expected[name] in text, text
            for mode in ((), ("--standalone",)):
                args = (*mode, name, "-p", platform, *identifier)
                result = cli(*args, environment=env)
                assert result.returncode == 0 and result.stdout.decode().rstrip() == text.rstrip(), result
                if name != "launch_app":
                    result = cli(*args, "--json", environment=env)
                    assert result.returncode == 0, result
                    value = json.loads(result.stdout)
                    if name == "available_device":
                        assert value["id"] == "fixture" and value["modelName"] == "Phone", value
                    elif name == "list_apps":
                        assert value == {"apps": [app]}, value
                    else:
                        assert value["id"] == app and value["rawInfo"], value
    assert [s.health_checks for s in servers.values()] == before
    for platform in ("android", "ios"):
        for name, phrase in [("automation_server_status", "is running and accessible"),
                             ("start_automation_server", "is already running"),
                             ("stop_automation_server", "not running" if platform == "ios" else "still responds"),
                             ("install_automation_server", "installed successfully")]:
            if platform == "ios" and name == "install_automation_server":
                continue
            text = tool(("ios_" if platform == "ios" else "") + name)
            assert phrase in text, text
            for mode in ((), ("--standalone",)):
                result = cli(*mode, name, "-p", platform, environment=env)
                assert result.returncode == 0 and result.stdout.decode().strip() == text, result
    calls = log.read_text()
    assert calls.count("monkey -p dev.demo") == calls.count("simctl launch fixture dev.demo") == 3, calls
    assert calls.count("install -r") == 6 and calls.count("forward --remove tcp:9008") == 3, calls
    fallback = dict(env, VISIONTEST_DIR=str(root), VISION_TEST_APK_PATH="missing.apk")
    for mode in ((), ("--standalone",)):
        installed = cli(*mode, "install_automation_server", "-p", "android", environment=fallback)
        assert installed.returncode == 0 and b"installed successfully" in installed.stdout, installed
        assert b"missing.apk" in installed.stderr and b"missing.apk" not in installed.stdout, installed
    bundle = root / "ios-automation-server"
    bundle.mkdir()
    (bundle / "fixture.xctestrun").touch()
    fixture_executable(root / "bin/xcodebuild", """
echo "$*" > xcode-args
exec /bin/sleep 30
""")
    ios_env = dict(env, VISIONTEST_DIR=str(root), VISION_TEST_IOS_PROJECT_PATH="missing.xcodeproj")
    servers[9009].unavailable_once = True
    started = cli("start_automation_server", "-p", "ios", environment=ios_env)
    assert b"started successfully (pre-built bundle)" in started.stdout, started
    assert b"missing.xcodeproj" in started.stderr and b"missing.xcodeproj" not in started.stdout, started
    args = (root / "xcode-args").read_text()
    assert args.startswith("test-without-building -xctestrun ")
    assert "-destination platform=iOS Simulator,id=fixture " in args, args
    inventory = root / "bin/xcrun"
    original = inventory.read_text()
    inventory.write_text("#!/bin/sh\nexit 1\n")
    try:
        stopped = cli("stop_automation_server", "-p", "ios", environment=ios_env)
        assert b"stopped successfully" in stopped.stdout, stopped
        again = cli("stop_automation_server", "-p", "ios", environment=ios_env)
        assert b"not running" in again.stdout, again
    finally:
        inventory.write_text(original)
    for read in (("get_device_info",), ("flow", "--step", "screenshot"),
                 ("flow", "--step", "wait_for_element --text Save")):
        servers[9009].unavailable_once = True
        restarted = cli("start_automation_server", "-p", "ios", environment=ios_env)
        assert b"started successfully" in restarted.stdout, restarted
        servers[9009].fail_posts = True
        try:
            failed = cli(*read, "-p", "ios", environment=ios_env)
            assert failed.returncode == 1, failed
            disposed = cli("stop_automation_server", "-p", "ios", environment=ios_env)
            assert b"not running" in disposed.stdout, disposed
            assert not json.loads(cli("daemon", "status", "--json").stdout)["fenced"]
        finally:
            servers[9009].fail_posts = False
    disconnected = dict(env, PATH=str(root / "absent"))
    for platform in ("android", "ios"):
        result = cli("automation_server_status", "-p", platform, environment=disconnected)
        assert result.returncode == 0 and b"is running" in result.stdout, result
    result = cli("stop_automation_server", "-p", "ios", environment=disconnected)
    assert result.returncode == 0 and b"not running" in result.stdout, result
    assert cli("stop_automation_server", "-p", "android", environment=disconnected).returncode == 1
    assert cli("automation_server_status", "-p", "android",
               environment=dict(env, ANDROID_ADB_SERVER_PORT="5099")).returncode == 1


def smoke(binary):
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="vt-rust-", dir="/tmp")))
        bin_dir = root / "bin"
        bin_dir.mkdir()
        fixture_executable(bin_dir / "adb", r"""
echo "$*" >> commands
if [ "$1" = -H ]; then shift 4; fi
case "$*" in
    devices) printf 'List of devices attached\nfixture\tdevice\n' ;;
    "forward --list") echo 'fixture tcp:9008 tcp:9008' ;;
    "-s fixture shell getprop") echo '[ro.product.model]: [Phone]' ;;
    "-s fixture shell pm list packages") echo package:dev.demo ;;
    "-s fixture shell dumpsys package dev.demo") echo versionName=1 ;;
    "-s fixture shell monkey -p dev.demo "*) echo 'Events injected: 1' ;;
    "-s fixture shell monkey -p dev.missing "*) echo 'Monkey aborted' ;;
    "-s fixture install -r "*|"-s fixture shell am force-stop "*|"-s fixture forward --remove tcp:9008") exit 0 ;;
    *) exit 5 ;;
esac
""")
        fixture_executable(bin_dir / "xcrun", """
echo "$*" >> commands
case "$*" in
    "simctl list devices available --json") echo '{"devices":{"com.apple.CoreSimulator.SimRuntime.iOS-18":[{"state":"Shutdown","udid":"other","name":"Phone"}],"com.apple.CoreSimulator.SimRuntime.iOS-26":[{"state":"Booted","udid":"fixture","name":"Phone","deviceTypeIdentifier":"fixture.Phone"}]}}' ;;
    "simctl io fixture recordVideo --codec=h264 "*) exec /usr/bin/python3 recorder.py "$6" ;;
    "simctl listapps fixture") echo '{"dev.demo" = { };}' ;;
    "simctl get_app_container fixture dev.demo") echo /Apps/demo ;;
    "simctl launch fixture dev.demo") echo 'dev.demo: 123' ;;
    *) exit 5 ;;
esac
""")
        env = {
            "PATH": str(bin_dir),
            "LANG": "C",
            "JAVA_HOME": str(root / "absent-java"),
            "VISIONTEST_DAEMON_DIR": str(root / "daemon"),
        }

        def cli(*args, input_data=None, environment=env, timeout=20):
            return subprocess.run(
                [binary, *args], env=environment, cwd=root, capture_output=True, timeout=timeout,
                **({"stdin": subprocess.DEVNULL} if input_data is None else {"input": input_data}),
                check=False,
            )

        for mode in ((), ("--standalone",)):
            help_result = cli(*mode, "flow", "--help")
            assert help_result.returncode == 0 and b"--timeout" in help_result.stdout, help_result
            assert cli(*mode, "flow", "-p", "ios", "--step", "--help").returncode == 2
            assert cli(*mode, "flow", "-p", "ios", "--step", "press_back").returncode == 5
        def closed_stdout(*args, standalone=True, environment=env):
            reader, writer = os.pipe()
            os.close(reader)
            with os.fdopen(writer, "wb") as output:
                return subprocess.run(
                    [binary, *(["--standalone"] if standalone else []), *args], env=environment, cwd=root,
                    stdout=output, stderr=subprocess.PIPE, timeout=10,
                )

        invalid = cli("get_device_info")
        assert invalid.returncode == 2, invalid
        assert not (root / "daemon").exists()
        for mode in ((), ("--standalone",)):
            for platform, bundle in (("android", "com.example.fixture"), ("ios", " ")):
                invalid = cli(*mode, "get_ui_hierarchy", "-p", platform, "--bundle-id", bundle)
                assert invalid.returncode == 2, invalid
        assert not (root / "daemon").exists()
        invalid_init = cli("init", "--agent", "codex,unknown")
        assert invalid_init.returncode == 2, invalid_init
        assert not (root / ".agents").exists()
        init = cli("init", "--agent", "codex")
        assert init.returncode == 0, init
        assert "name: visiontest" in (root / ".agents/skills/visiontest/SKILL.md").read_text()
        assert not (root / "daemon").exists()
        servers = {}
        for port in (9008, 9009):
            server = stack.enter_context(http.server.ThreadingHTTPServer(("127.0.0.1", port), Backend))
            servers[port] = server
            server.health_checks = 0
            server.inspections = []
            server.inspection_replies = [{"result": {"found": False}}]
            server.second_poll = threading.Event()
            server.hierarchy_requests = []
            server.hierarchy = "<hierarchy/>"
            server.actions = []
            server.hold = None
            server.pause_after = 0
            server.action_reply_size = 0
            server.action_reply = {"result": {"success": True, "extra": "preserved"}}
            server.fail_posts = False
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            stack.callback(server.shutdown)

        stack.callback(cli, "daemon", "stop")
        check_management(cli, binary, env, root, servers)
        check_management_trace(binary, env, root, servers)
        check_inventory_timeout(cli, root, env)
        for platform in ("android", "ios"):
            info = cli("get_device_info", "-p", platform, "--json")
            assert info.returncode == 0, info
            assert json.loads(info.stdout)["productName"] == "fixture"
            direct = cli("--standalone", "get_device_info", "-p", platform, "--json")
            assert direct.returncode == 0 and json.loads(direct.stdout) == json.loads(info.stdout), direct
            shot = cli("screenshot", "-p", platform, "--output", f"evidence/{platform}.png")
            assert shot.returncode == 0, shot
            assert (root / "evidence" / f"{platform}.png").read_bytes() == b"\x89PNG\r\n\x1a\n"

        for mode in ((), ("--standalone",)):
            for platform in ("android", "ios"):
                scope = ("--bundle-id", "com.example.fixture") if platform == "ios" else ()
                hierarchy = cli(*mode, "get_ui_hierarchy", "-p", platform, *scope)
                assert hierarchy.returncode == 0, hierarchy
                assert json.loads(hierarchy.stdout) == {
                    "jsonrpc": "2.0", "id": 1,
                    "result": {"success": True, "hierarchy": "<hierarchy/>"},
                }, hierarchy

        messages = [
            {"id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "smoke", "version": "1"}}},
            {"method": "notifications/initialized"},
            {"id": 2, "method": "tools/list"},
            {"id": 3, "method": "tools/call", "params": {"name": "android_get_device_info", "arguments": {}}},
            {"id": 4, "method": "tools/call", "params": {"name": "ios_screenshot", "arguments": {"outputPath": "evidence/mcp.png"}}},
            {"id": 5, "method": "tools/call", "params": {"name": "get_ui_hierarchy"}},
            {"id": 6, "method": "tools/call", "params": {"name": "ios_get_ui_hierarchy", "arguments": {"bundleId": "com.example.fixture"}}},
            {"id": 7, "method": "tools/call", "params": {"name": "ios_get_ui_hierarchy", "arguments": {"bundleId": 123}}},
        ]
        payload = "".join(json.dumps({"jsonrpc": "2.0", **msg}) + "\n" for msg in messages).encode()
        mcp = subprocess.run([binary, "serve", "ignored"], input=payload, env=env, cwd=root, capture_output=True, timeout=20)
        assert mcp.returncode == 0, mcp
        responses = {message["id"]: message for message in map(json.loads, mcp.stdout.splitlines())}
        assert responses[1]["result"]["serverInfo"]["name"] == "vision-test", responses
        tools = responses[2]["result"]["tools"]
        assert len(tools) == 52, [tool["name"] for tool in tools]
        for request_id in (5, 6):
            assert json.loads(responses[request_id]["result"]["content"][0]["text"])["result"]["hierarchy"] == "<hierarchy/>"
        assert responses[7]["result"]["content"][0]["text"] == (
            "Invalid argument: Parameter 'bundleId' must be a string [Code: ERR_INVALID_ARG]"
        ), responses
        assert servers[9008].hierarchy_requests == [{}] * 3
        assert servers[9009].hierarchy_requests == [{"bundleId": "com.example.fixture"}] * 3
        unscoped = cli("get_ui_hierarchy", "-p", "ios")
        assert unscoped.returncode == 0 and servers[9009].hierarchy_requests[-1] == {}, unscoped
        missing = cli("get_ui_hierarchy", "-p", "ios", "--bundle-id", "com.example.missing")
        assert missing.returncode == 0, missing
        assert json.loads(missing.stdout)["error"] == {"code": -32000, "message": "App not available"}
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

        android = servers[9008]
        ios = servers[9009]
        for platform, backend in (("android", android), ("ios", ios)):
            check_element_actions(cli, platform, backend)
            check_element_cancellation(binary, env, root, platform, backend)
            check_flow_reads(cli, platform, backend, root)
            check_inspection(cli, platform, backend, root, env)
            check_wait_cancellation(binary, env, root, platform, backend)
        check_cli_http_cancellation(binary, env, root, android)
        check_cancelled_evidence(cli, binary, env, root, ios)
        check_recording(cli, closed_stdout, root, ios, binary, env)
        timeout_env = dict(env, VISIONTEST_DAEMON_DIR=str(root / "timeout-daemon"))

        def timeout_cli(*args):
            return cli(*args, environment=timeout_env)

        try:
            check_step_timeouts(timeout_cli, ios, root)
        finally:
            timeout_cli("daemon", "stop")
        actions = [
            ("android", "tap_by_coordinates", ("-4", "20"), "ui.tapByCoordinates", {"x": -4, "y": 20}),
            ("android", "swipe", ("1", "2", "3", "4"), "ui.swipe",
             {"startX": 1, "startY": 2, "endX": 3, "endY": 4, "steps": 20}),
            ("ios", "swipe_direction", ("up", "--speed", "fast"), "ui.swipeByDirection",
             {"direction": "up", "distance": "medium", "speed": "fast"}),
            ("ios", "press_home", (), "device.pressHome", {}),
            ("android", "press_back", (), "device.pressBack", {}),
            ("android", "clear_text", (), "ui.clearText", {}),
            ("android", "press_key", ("ENTER",), "ui.pressKey", {"action": "enter"}),
            ("ios", "dismiss_keyboard", ("--bundle-id", "example.app"), "ui.dismissKeyboard", {"bundleId": "example.app"}),
            ("ios", "handle_alert", ("accept", "--button-label", "Continue"), "ui.handleAlert",
             {"action": "accept", "buttonLabel": "Continue"}),
        ]
        for platform, command, options, method, params in actions:
            backend = android if platform == "android" else ios
            for mode in ((), ("--standalone",)):
                before = len(backend.actions)
                result = cli(*mode, command, "-p", platform, *options, "--json")
                assert result.returncode == 0, result
                assert json.loads(result.stdout) == {"success": True, "extra": "preserved"}, result
                assert backend.actions[before:] == [(method, params)], backend.actions

        assert cli("press_back", "-p", "ios").returncode == 5
        assert cli("dismiss_keyboard", "-p", "android").returncode == 5
        assert cli("swipe", "-p", "android", "1", "2", "3", "4", "--steps=0").returncode == 2

        action_calls = [
            ("android_tap_by_coordinates", {"x": -4, "y": 20}),
            ("ios_swipe_direction", {"direction": "up", "speed": "fast"}),
            ("ios_handle_alert", {"action": "ACCEPT", "buttonLabel": "Continue"}),
            ("android_press_key", {"keyCode": -1}),
        ]
        payload = "".join(json.dumps({
            "jsonrpc": "2.0", "id": index, "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        }) + "\n" for index, (name, arguments) in enumerate(action_calls)).encode()
        called = subprocess.run([binary, "serve"], input=payload, env=env, cwd=root, capture_output=True, timeout=20)
        assert called.returncode == 0, called
        texts = {
            response["id"]: response["result"]["content"][0]["text"]
            for response in map(json.loads, called.stdout.splitlines())
        }
        assert len(texts) == 4, texts
        assert texts[3] == "Invalid argument: keyCode must be nonnegative [Code: ERR_INVALID_ARG]", texts
        assert all(json.loads(texts[index])["result"]["success"] for index in range(3)), texts
        assert android.actions[-1] == ("ui.tapByCoordinates", {"x": -4, "y": 20})
        assert ios.actions[-2:] == [
            ("ui.swipeByDirection", {"direction": "up", "distance": "medium", "speed": "fast"}),
            ("ui.handleAlert", {"action": "accept", "buttonLabel": "Continue"}),
        ]

        # EOF on stdin alone must drain the calls above. With no reply reader,
        # even the first queued action must be discarded before device dispatch.
        counts = len(android.actions), len(ios.actions)
        reader, writer = os.pipe()
        os.close(reader)
        with os.fdopen(writer, "wb") as output:
            disconnected = subprocess.run(
                [binary, "serve"], input=payload.splitlines(keepends=True)[0], env=env, cwd=root,
                stdout=output, stderr=subprocess.PIPE, timeout=20,
            )
        assert disconnected.returncode == 1, disconnected
        assert (len(android.actions), len(ios.actions)) == counts, disconnected

        # Interrupt or disconnect after the worker starts a successful health probe.
        for interrupt in (False, True):
            entered, release = threading.Event(), threading.Event()
            android.hold = ("before_health_success", entered, release)
            with subprocess.Popen(
                [binary, "serve"], env=env, cwd=root, stdin=subprocess.PIPE,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            ) as probing:
                try:
                    probing.stdin.write(payload.splitlines(keepends=True)[0])
                    probing.stdin.flush()
                    assert entered.wait(timeout=5), "MCP did not start /health"
                    if interrupt:
                        probing.send_signal(signal.SIGTERM)
                    else:
                        probing.stdin.close()
                        probing.stdout.close()
                finally:
                    android.hold = None
                    release.set()
                assert probing.wait(timeout=10) == (0 if interrupt else 1), probing.stderr.read()
                assert len(android.actions) == counts[0], android.actions[counts[0]:]

        # Linux poll can still report a writable Unix stream after peer SHUT_RD.
        if sys.platform == "linux":
            entered, release = threading.Event(), threading.Event()
            android.hold = ("before_health_success", entered, release)
            peer, writer = socket.socketpair()
            with peer, writer, subprocess.Popen(
                [binary, "serve"], env=env, cwd=root, stdin=subprocess.PIPE,
                stdout=writer, stderr=subprocess.PIPE,
            ) as probing:
                try:
                    probing.stdin.write(payload.splitlines(keepends=True)[0])
                    probing.stdin.close()
                    assert entered.wait(timeout=5), "MCP did not start /health"
                    peer.shutdown(socket.SHUT_RD)
                finally:
                    android.hold = None
                    release.set()
                assert probing.wait(timeout=10) == 1, probing.stderr.read()
                assert len(android.actions) == counts[0], android.actions[counts[0]:]

        # Expire the action while the single worker is still serving a longer read.
        entered, release = threading.Event(), threading.Event()
        android.hold = ("hierarchy", entered, release)
        with subprocess.Popen(
            [binary, "serve"], env=env, cwd=root, stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        ) as waiting:
            try:
                waiting.stdin.write(b'{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"get_ui_hierarchy"}}\n')
                waiting.stdin.flush()
                assert entered.wait(timeout=5)
                waiting.stdin.write(payload.splitlines(keepends=True)[0])
                waiting.stdin.close()
                assert select.select([waiting.stdout], [], [], 14)[0], "action timeout delayed by read"
                timeout = json.loads(waiting.stdout.readline())
                assert timeout["id"] == 0 and "ERR_TIMEOUT" in timeout["result"]["content"][0]["text"], timeout
            finally:
                android.hold = None
                release.set()
            assert waiting.wait(timeout=5) == 0, waiting.stderr.read()
            assert json.loads(waiting.stdout.readline())["id"] == 9
            assert not waiting.stdout.read()
        assert len(android.actions) == counts[0]

        check_blocked_mcp_output(binary, env, root, android)

        # A short flow timeout must release its queue slot while the worker is busy.
        entered, release = threading.Event(), threading.Event()
        android.hold = ("before_health_success", entered, release)
        with subprocess.Popen(
            [binary, "get_device_info", "-p", "android"], env=env, cwd=root,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        ) as busy:
            try:
                assert entered.wait(timeout=5)
                queued = subprocess.run(
                    [binary, "flow", "-p", "android", "--step", "press_home", "--timeout", "50", "--json"],
                    env=env, cwd=root, capture_output=True, timeout=3,
                )
                assert queued.returncode == 1, queued
                report = json.loads(queued.stdout)
                assert report["error"]["type"] == "TimeoutException", report
                assert report["skippedSteps"] == ["step-1"], report
                assert json.loads(cli("daemon", "status", "--json").stdout)["queued"] == 0
            finally:
                android.hold = None
                release.set()
            assert busy.wait(timeout=5) == 0
        assert len(android.actions) == counts[0]

        # A dead daemon client must not dispatch the current action or fence the platform.
        for arguments, completed in [
            (["press_home"], 0),
            (["flow", "--step", "press_home", "--step", "press_back"], 1),
        ]:
            before = len(android.actions)
            entered, release = threading.Event(), threading.Event()
            android.pause_after = before + completed
            android.hold = ("before_health_success", entered, release)
            with subprocess.Popen(
                [binary, *arguments, "-p", "android"], env=env, cwd=root,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            ) as probing:
                try:
                    assert entered.wait(timeout=5), "daemon did not start /health"
                    probing.kill()
                    probing.wait(timeout=5)
                finally:
                    android.hold = None
                    android.pause_after = 0
                    release.set()
            # This serialized read completes only after the cancelled job leaves the worker.
            assert cli("get_device_info", "-p", "android").returncode == 0
            assert android.actions[before:] == [("device.pressHome", {})] * completed
            assert not json.loads(cli("daemon", "status", "--json").stdout)["fenced"]

        # A valid raw reply can fit HTTP exactly but leave no room for the CLI newline.
        before = len(android.actions)
        android.action_reply_size = 64 * 1024 * 1024
        large = cli("press_back", "-p", "android")
        android.action_reply_size = 0
        assert large.returncode == 1 and not large.stdout, large.returncode
        assert b"reply received" in large.stderr and b"do not replay" in large.stderr, large.stderr
        assert android.actions[before:] == [("device.pressBack", {})]
        assert not json.loads(cli("daemon", "status", "--json").stdout)["fenced"]

        for args in [("press_home",), ("flow", "--step", "press_home")]:
            before = len(android.actions)
            broken = closed_stdout(*args, "-p", "android", "--json")
            assert broken.returncode == 1 and b"do not replay" in broken.stderr, broken
            assert b"panicked" not in broken.stderr and b"uncertain" not in broken.stderr, broken
            assert android.actions[before:] == [("device.pressHome", {})]
        success = {"result": {"success": True}}
        failure = {"result": {"success": False, "error": "returned failure"}}
        rpc_error = {"error": {"code": -32000, "message": "returned RPC error"}}
        for replies, message in [
            ([failure], b"returned failure"), ([rpc_error], b"returned RPC error"),
            ([success, failure], b"returned failure"), ([success, None], b"outcome is uncertain"),
        ]:
            android.action_reply = replies.copy()
            before = len(android.actions)
            broken = closed_stdout("flow", "-p", "android", "--step", "press_home", "--step", "press_home", "--json")
            assert broken.returncode == 1 and message in broken.stderr, broken
            assert b"reply received" in broken.stderr and b"do not replay" in broken.stderr, broken
            assert len(android.actions) == before + len(replies)
        android.action_reply = {"result": {"success": False, "error": "returned failure"}}
        result = cli("press_back", "-p", "android", "--json")
        assert result.returncode == 0 and json.loads(result.stdout)["success"] is False, result
        android.action_reply = {"error": {"code": -32000, "message": "returned RPC error"}}
        result = cli("press_back", "-p", "android", "--json")
        assert result.returncode == 0 and json.loads(result.stdout) == android.action_reply, result
        android.action_reply = {"result": {"success": "invalid"}}
        before = len(android.actions)
        result = cli("press_back", "-p", "android", "--json")
        assert result.returncode == 1 and not result.stdout, result
        assert b"uncertain" in result.stderr, result
        assert json.loads(cli("daemon", "status", "--json").stdout)["fenced"]
        assert b"fenced" in cli("press_back", "-p", "android").stderr
        for name in ("start_automation_server", "install_automation_server", "stop_automation_server"):
            assert b"fenced" in cli(name, "-p", "android").stderr
        read_only = cli("flow", "-p", "android", "--step", "screenshot", "--json")
        assert read_only.returncode == 0 and json.loads(read_only.stdout)["success"], read_only
        assert b"fenced" in cli("launch_app", "-p", "android", "dev.demo").stderr
        assert cli("automation_server_status", "-p", "android").returncode == 0
        assert android.actions[before:] == [("device.pressBack", {})]
        assert b"uncertain" in cli("--standalone", "press_back", "-p", "android").stderr

        android.action_reply = {"result": {"success": True}, "error": None}
        before = len(android.actions)
        tap = json.loads(payload.splitlines()[0])
        repeated = "".join(json.dumps(dict(tap, id=i)) + "\n" for i in (1, 2)).encode()
        malformed = subprocess.run(
            [binary, "serve"], input=repeated, env=env, cwd=root,
            capture_output=True, timeout=20,
        )
        assert b"action outcome is uncertain" in malformed.stdout, malformed
        assert b"fenced" in malformed.stdout and len(android.actions) == before + 1, malformed
        (root / "actions.flow").write_text("# A flow with two actions\npress_home\nswipe_direction down\n")
        for options, input_data in [
            (("--file", "actions.flow"), None),
            (("--stdin",), b"press_home\nswipe_direction down\n"),
        ]:
            for mode in ((), ("--standalone",)):
                result = cli(*mode, "flow", "-p", "ios", "--json", *options, input_data=input_data)
                assert result.returncode == 0, result
                assert [step["command"] for step in json.loads(result.stdout)["steps"]] == [
                    "press_home", "swipe_direction",
                ], result
        before = len(ios.actions)
        with subprocess.Popen(
            [binary, "flow", "-p", "ios", "--step", "press_home", "--stdin"],
            env=env, cwd=root, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ) as invalid_flow:
            try:
                assert invalid_flow.wait(timeout=5) == 2
            finally:
                if invalid_flow.poll() is None:
                    invalid_flow.kill()
        assert len(ios.actions) == before
        invalid_flow = cli("flow", "-p", "ios", "--stdin", input_data=b"press_home\npress_back\n")
        assert invalid_flow.returncode == 5 and len(ios.actions) == before, invalid_flow

        os.mkfifo(root / "pipe")
        flow_args = ("flow", "-p", "ios", "--json")
        assert cli(*flow_args, "--file", "pipe").returncode == 2
        with subprocess.Popen(
            [binary, *flow_args, "--stdin"], env=env, cwd=root, stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        ) as waiting:
            deadline = time.monotonic() + 5
            while True:
                state = json.loads(cli("daemon", "status", "--json").stdout)
                if state.get("preparing") or state["active"]:
                    break
                assert time.monotonic() < deadline
            assert not state["active"] and state["queued"] == 0, state
            assert cli("get_device_info", "-p", "ios", "--json").returncode == 0
            assert waiting.poll() is None
            waiting.send_signal(signal.SIGINT)
            waiting.wait(timeout=5)
            message = waiting.stderr.read()
            assert waiting.returncode != 0 and b"Interrupted" in message and b"uncertain" not in message, message
        oversized = cli(*flow_args, "--stdin", input_data=b"x" * (8388608 + 1))
        assert oversized.returncode == 2 and b"uncertain" not in oversized.stderr, oversized
        assert cli(*flow_args, "--stdin", input_data=b"press_home\n" * 4097).returncode == 2
        inventory = bin_dir / "xcrun"
        original = inventory.read_text()
        inventory.write_text("#!/bin/sh\n/bin/sleep 0.3\n" + original)
        expired = cli(*flow_args, "--timeout", "50", "--step", "press_home")
        assert expired.returncode == 1 and json.loads(expired.stdout)["skippedSteps"] == ["step-1"], expired
        inventory.write_text("""#!/bin/sh
echo '{"devices":{}}'
""")
        missing = cli(*flow_args, "--step", "press_home")
        assert missing.returncode == 4 and json.loads(missing.stdout)["exitCode"] == 4, missing
        text = cli("flow", "-p", "ios", "--step", "press_home")
        assert text.returncode == 4 and b"none available" in text.stdout, text
        assert b"failed step" not in text.stdout, text
        rejected = closed_stdout(*flow_args, "--step", "press_home", standalone=False)
        assert rejected.returncode == 4 and b"none available" in rejected.stderr, rejected
        assert b"uncertain" not in rejected.stderr and b"do not replay" not in rejected.stderr, rejected
        # Once the daemon starts discovery it has received EOF.
        inventory.write_text("#!/bin/sh\n: > admitted\n/bin/sleep 3\n" + original)
        with subprocess.Popen(
            [binary, *flow_args, "--stdin"], env=env, cwd=root, stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        ) as submitted:
            submitted.stdin.write(b"press_home\n")
            submitted.stdin.close()
            deadline = time.monotonic() + 5
            while not (root / "admitted").exists():
                assert time.monotonic() < deadline
                time.sleep(0.02)
            submitted.send_signal(signal.SIGINT)
            submitted.wait(timeout=5)
            message = submitted.stderr.read()
            assert submitted.returncode != 0 and b"do not replay" in message, message
        inventory.write_text(original)
        assert len(ios.actions) == before
        confirmed = closed_stdout(*flow_args, "--step", "press_home", standalone=False)
        assert confirmed.returncode == 1 and b"do not replay" in confirmed.stderr, confirmed
        assert b"uncertain" not in confirmed.stderr and len(ios.actions) == before + 1, confirmed
        ios.action_reply = [success, failure]
        partial = closed_stdout(*flow_args, "--step", "press_home", "--step", "press_home", standalone=False)
        assert partial.returncode == 1 and b"returned failure" in partial.stderr, partial
        assert b"do not replay" in partial.stderr and b"uncertain" not in partial.stderr, partial
        assert len(ios.actions) == before + 3
        # Preserve numeric spellings on the wire, including precision beyond a float.
        ios.action_reply = [
            b'{"jsonrpc":"2.0","id":1.00,"result":{"success":true}}',
            b'{"jsonrpc":"2.0","id":1e0,"result":{"success":true}}',
        ]
        before = len(ios.actions)
        equivalent = cli(*flow_args, "--step", "press_home", "--step", "press_home")
        assert equivalent.returncode == 0, equivalent
        assert ios.actions[before:] == [("device.pressHome", {})] * 2
        # Android is already fenced. Verify iOS can still dispatch a new action.
        ios.action_reply = success
        following = cli("press_home", "-p", "ios", "--json")
        assert following.returncode == 0, following
        assert ios.actions[before:] == [("device.pressHome", {})] * 3
        for reply in (
            b'{"jsonrpc":"2.0","id":1.00000000000000001,"result":{"success":true}}',
            b'{"jsonrpc":"2.0","id":1,"result":{"success":false,"success":true}}',
            b'{"jsonrpc":"2.0","id":1,"result":{"success":true,"error":"a","error":"b"}}',
            b'{"jsonrpc":"2.0","id":1,"error":{"code":-1,"code":-2,"message":"bad"}}',
            b'{"jsonrpc":"2.0","id":2,"id":1,"result":{"success":true}}',
            b'{"jsonrpc":"2.0","id":1,"result":{"success":false},"result":{"success":true}}',
        ):
            ios.action_reply = reply
            before = len(ios.actions)
            invalid = cli("--standalone", *flow_args, "--step", "press_home", "--step", "press_home")
            assert invalid.returncode == 1 and b"do not replay" in invalid.stderr, invalid
            assert [step["status"] for step in json.loads(invalid.stdout)["steps"]] == ["uncertain", "skipped"]
            assert ios.actions[before:] == [("device.pressHome", {})]
        for mode in ((), ("--standalone",)):
            ios.action_reply = None if mode else {"id": 2, "result": {"success": True}}
            before = len(ios.actions)
            flow = (*mode, "flow", "-p", "ios", "--step", "tap_by_coordinates 100 200")
            invalid_flow = cli(*flow, "--step", "tap_by_coordinates invalid 400", "--json")
            assert invalid_flow.returncode == 2, invalid_flow
            assert len(ios.actions) == before, ios.actions
            failed_flow = cli(*flow, "--step", "press_home", "--json")
            assert failed_flow.returncode == 1, failed_flow
            report = json.loads(failed_flow.stdout)
            assert [(step["status"], step["certainty"]) for step in report["steps"]] == [
                ("uncertain", "unknown"), ("skipped", "not_executed")
            ], report
            assert ios.actions[before:] == [("ui.tapByCoordinates", {"x": 100, "y": 200})], ios.actions
        before = len(ios.actions)
        blocked = cli("press_home", "-p", "ios")
        assert b"fenced" in blocked.stderr and len(ios.actions) == before, blocked
        assert cli("get_device_info", "-p", "ios").returncode == 0
        interrupted = cli("--standalone", "press_home", "-p", "ios", "--json")
        assert interrupted.returncode == 1 and b"action outcome is uncertain" in interrupted.stderr, interrupted
        assert ios.actions[before:] == [("device.pressHome", {})], ios.actions

        before = len(ios.actions)
        broken = closed_stdout("flow", "-p", "ios", "--step", "press_home", "--step", "press_home", "--json")
        assert broken.returncode == 1 and b"action outcome is uncertain, do not replay" in broken.stderr, broken
        assert ios.actions[before:] == [("device.pressHome", {})]

        status = cli("daemon", "status", "--json")
        assert status.returncode == 0 and json.loads(status.stdout)["running"], status
        pid = json.loads(status.stdout)["pid"]
        assert os.getsid(pid) == pid, status
        stop = cli("daemon", "stop", "--json")
        assert stop.returncode == 0 and json.loads(stop.stdout)["accepted"], stop


if __name__ == "__main__":
    executable = str(Path(sys.argv[1]).resolve())
    smoke(executable)
