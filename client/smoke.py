#!/usr/bin/env python3
"""Exercise the Java-free host and optionally upgrade a live Kotlin daemon."""
import json
import os
from pathlib import Path
import re
import selectors
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor


def run(argv, env, cwd, args, stdin=b""):
    proc = subprocess.run(
        [*argv, *args], env=env, cwd=cwd, input=stdin, capture_output=True, timeout=25
    )
    return proc.returncode, proc.stdout, proc.stderr


def mcp_tools(argv, env, cwd):
    initialize = {
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "clientInfo": {"name": "native-cli-smoke", "version": "1"},
        },
    }
    with subprocess.Popen(
        argv, env=env, cwd=cwd,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as process:
        def exchange(request):
            process.stdin.write((json.dumps(request) + "\n").encode())
            process.stdin.flush()
            if "id" not in request:
                return
            with selectors.DefaultSelector() as selector:
                selector.register(process.stdout, selectors.EVENT_READ)
                assert selector.select(15), f"MCP {request['method']} timed out"
            response = json.loads(process.stdout.readline())
            assert response["id"] == request["id"], response
            return response["result"]

        try:
            assert exchange(initialize)["serverInfo"]["name"] == "vision-test"
            exchange({"jsonrpc": "2.0", "method": "notifications/initialized"})
            tools = exchange({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})["tools"]
            inventory = {tool["name"]: tool for tool in tools}
            assert len(inventory) == len(tools) == 52
            return inventory
        finally:
            process.terminate()
            process.wait(timeout=10)


def check_mcp(binary, env, cwd):
    tools = mcp_tools([binary], env, cwd)
    assert tools == mcp_tools([binary, "serve", "ignored"], env, cwd)
    return tools


def compare_reference(jvm, native_tools, cwd, commands):
    reference = mcp_tools(jvm, os.environ, cwd)
    assert reference.keys() == native_tools.keys()
    for name, tool in reference.items():
        native = native_tools[name]
        assert native["description"] == tool["description"], name
        schema = tool["inputSchema"]
        actual = native["inputSchema"]
        assert actual.get("required") == schema.get("required"), name
        assert actual["type"] == schema["type"], name
        # Rust supplies typed options for gestures and iOS hierarchy where Kotlin declared none.
        for key, prop in schema["properties"].items():
            assert actual["properties"][key] == prop, (name, key)
    code, help_text, _ = run(jvm, os.environ, cwd, ["--help"])
    assert code == 0
    legacy = re.findall(rb"^  ([a-z_]+) +\S", help_text.split(b"Commands:\n", 1)[1], re.MULTILINE)
    assert set(legacy) == set(commands) - {b"daemon", b"serve"}, legacy


def check_install(binary, jar, env, cwd, commands):
    home = Path(cwd) / "home"
    prefix = home / "custom install"
    bin_dir = home / ".local/bin"
    install_env = os.environ | {
        "HOME": str(home), "VISIONTEST_DIR": str(prefix),
        "VISIONTEST_DAEMON_DIR": cwd, "JAVA_HOME": str(home / "missing"),
        "PATH": f"{bin_dir}:{os.environ['PATH']}",
    }
    installer = Path(__file__).resolve().parents[1] / "install.sh"
    args = [str(installer), "--local-client", binary]
    first = run(["bash"], install_env, cwd, args)
    assert first[0] == 0, first
    installed = bin_dir / "visiontest"
    assert installed.is_symlink() and installed.resolve() == prefix / "visiontest"
    assert not (prefix / "visiontest.jar").exists()
    tools = check_mcp(str(installed), env, cwd)

    legacy = prefix / "visiontest.jar"
    legacy.write_bytes(b"previous JAR")
    checksum = prefix / "visiontest.jar.sha256"
    checksum.write_bytes(b"previous checksum")
    old_client = home / "legacy-client"
    old_client.write_text(
        '#!/bin/sh\n'
        'if [ "$1" = --version ]; then echo "visiontest version 1.0.0"; exit 0; fi\n'
        '[ "$*" = "init --help" ] && [ "${VISIONTEST_EXPERIMENTAL_RUST_HOST:-}" = 1 ]\n'
    )
    rejected = run(["bash"], install_env | {"VISIONTEST_EXPERIMENTAL_RUST_HOST": "1"},
                   cwd, [str(installer), "--local-client", str(old_client)])
    assert rejected[0] == 1 and b"Expected a Java-free" in rejected[2], rejected
    assert installed.read_bytes() == Path(binary).read_bytes()
    assert legacy.read_bytes() == b"previous JAR"
    assert checksum.read_bytes() == b"previous checksum"

    installed.unlink()
    installed.write_text("#!/bin/sh\nexit 99\n")
    installed.chmod(0o755)
    if jar:
        shutil.copyfile(jar, legacy)
        java = Path(os.environ["JAVA_HOME"]) / "bin/java" if os.getenv("JAVA_HOME") else "java"
        jvm = [str(java), "-jar", jar]
        compare_reference(jvm, tools, cwd, commands)
        legacy_env = os.environ | {"VISIONTEST_DAEMON_DIR": cwd}
        old = run([str(java), "-jar", str(legacy)], legacy_env,
                  cwd, ["daemon", "start", "--json"])
        assert old[0] == 0, old
        pid = json.loads(old[1])["pid"]
    upgrade = run(["bash"], install_env, cwd, args)
    assert upgrade[0] == 0 and installed.is_symlink(), upgrade
    assert not legacy.exists() and not checksum.exists()
    if jar:
        def invoke(*args):
            return run([str(installed)], env, cwd, args)

        rejected = invoke("press_home", "-p", "ios")
        assert rejected[0] == 1 and b"Incompatible daemon application build" in rejected[2], rejected
        status = json.loads(invoke("daemon", "status", "--json")[1])
        assert status["pid"] == pid and not status["compatible"], status
        assert json.loads(invoke("daemon", "stop", "--json")[1])["accepted"]
        wait_stopped(cwd)
        started = json.loads(invoke("daemon", "start", "--json")[1])
        reverse = run(jvm, legacy_env, cwd, ["daemon", "status", "--json"])
        status = json.loads(reverse[1])
        assert status["pid"] == started["pid"] and not status["compatible"], reverse
        stop = run(jvm, legacy_env, cwd, ["daemon", "stop", "--json"])
        assert json.loads(stop[1])["accepted"], stop
        wait_stopped(cwd)
    direct = run(["bash"], install_env | {"VISIONTEST_DIR": str(bin_dir)}, cwd, args)
    assert direct[0] == 0, direct
    assert installed.is_file() and not installed.is_symlink()
    assert run([str(installed)], env, cwd, ["--version"])[0] == 0


def check_interrupted_output(binary, env, cwd):
    reader, writer = os.pipe()
    try:
        os.set_blocking(writer, False)
        while True:
            try:
                os.write(writer, b"x" * 4096)
            except BlockingIOError:
                break
        os.set_blocking(writer, True)
        with subprocess.Popen(
            [binary, "flow", "--help"], env=env, cwd=cwd,
            stdin=subprocess.DEVNULL, stdout=writer, stderr=subprocess.PIPE,
        ) as process:
            try:
                time.sleep(0.5)
                assert process.poll() is None, "Expected the full pipe to block CLI output"
                process.terminate()
                assert process.wait(timeout=4) == 1, "Expected an interrupted exit"
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait()
    finally:
        os.close(writer)
        os.close(reader)


def check_lifecycle_json(invoke, workdir):
    def result(*args):
        code, stdout, stderr = invoke(["daemon", *args, "--json"])
        assert code == 0 and not stderr, (args, code, stdout, stderr)
        return json.loads(stdout)

    assert result("stop") == {"accepted": False}
    started = result("start")
    assert type(started["pid"]) is int and started["pid"] > 0, started
    assert started == {"running": True, "pid": result("status")["pid"]}, started
    assert result("start") == started
    assert result("stop") == {"accepted": True}
    wait_stopped(workdir)
    assert result("status") == {"running": False}


def wait_stopped(workdir):
    for _ in range(100):
        if not (Path(workdir) / "ready.json").exists():
            break
        time.sleep(0.05)
    else:
        raise AssertionError("Owned daemon did not release its registration")


def check_source_launcher(binary, cwd):
    root = Path(cwd) / "source checkout"
    client = root / "app/build/libs/visiontest"
    client.parent.mkdir(parents=True)
    client.symlink_to(binary)
    launcher = root / "run-visiontest.sh"
    shutil.copyfile(Path(__file__).resolve().parents[1] / launcher.name, launcher)
    tools = root / "tools"
    tools.mkdir()
    for tool in ("dirname", "readlink"):
        (tools / tool).symlink_to(shutil.which(tool))

    def fake_sdk(path, serial):
        adb = path / "platform-tools/adb"
        adb.parent.mkdir(parents=True)
        adb.write_text(
            '#!/bin/sh\nif [ "$1" = devices ]; then\n'
            f"  printf 'List of devices attached\\n{serial}\\tdevice\\n'\n"
            "else\n  echo '[ro.product.model]: [fixture]'\nfi\n"
        )
        adb.chmod(0o700)

    def selected(env):
        result = run(["/bin/bash", launcher], env, cwd,
                     ["--standalone", "available_device", "-p", "android", "--json"])
        assert result[0] == 0, result
        return json.loads(result[1])["id"]

    explicit = root / "explicit"
    fake_sdk(explicit, "configured")
    for name in ("Library/Android/sdk", "Android/Sdk"):
        home = root / name.split("/")[0]
        fake_sdk(home / name, "discovered")
        env = {"HOME": str(home), "PATH": str(tools)}
        assert selected(env) == "discovered"
        for key in ("ANDROID_HOME", "ANDROID_SDK_ROOT"):
            assert selected(env | {key: str(explicit)}) == "configured"
        assert selected(env | {"ANDROID_HOME": "", "ANDROID_SDK_ROOT": str(explicit)}) == "configured"
        assert selected(env | {"ANDROID_HOME": str(explicit), "ANDROID_SDK_ROOT": str(home / name)}) == "configured"
        on_path = env | {"PATH": f"{tools}:{explicit}/platform-tools"}
        assert selected(on_path) == "configured"
        assert selected(on_path | {"ANDROID_HOME": "", "ANDROID_SDK_ROOT": ""}) == "configured"


def main():
    binary = str(Path(sys.argv[1]).resolve())
    jar = str(Path(sys.argv[2]).resolve()) if len(sys.argv) > 2 else None
    with tempfile.TemporaryDirectory(prefix="vt-", dir="/tmp") as workdir:
        workdir = str(Path(workdir).resolve())
        check_source_launcher(binary, workdir)
        env = os.environ | {"VISIONTEST_DAEMON_DIR": workdir, "PATH": workdir,
                            "JAVA_HOME": workdir, "VISIONTEST_JAR": str(Path(workdir) / "absent")}
        native = lambda args, **kw: run([binary], env, workdir, args, **kw)
        try:
            status = native(["daemon", "status", "--json"])
            assert status[0] == 0 and json.loads(status[1]) == {"running": False}, status
            check_lifecycle_json(native, workdir)
            check_lifecycle_json(
                lambda args: native(["--trace-performance", str(Path(workdir) / "lifecycle.jsonl"), *args]),
                workdir,
            )
            root_help = native(["--help"])[1]
            commands = re.findall(rb"^  ([a-z_]+) +\S", root_help, re.MULTILINE)
            assert len(commands) == len(set(commands)) == 32, commands
            check_install(binary, jar, env, workdir, commands)
            assert native(["--version"])[1].startswith(b"visiontest version ")
            linked_runtime = Path(workdir) / "runtime-link"
            linked_runtime.symlink_to(workdir, target_is_directory=True)
            unsafe = run([binary], env | {"VISIONTEST_DAEMON_DIR": str(linked_runtime)},
                         workdir, ["daemon", "status"])
            assert unsafe[0] == 1 and b"Unsafe daemon path" in unsafe[2], unsafe

            build = "0" * 64
            version = native(["--version"])[1].decode().strip().split()[-1]
            stale_metadata = Path(workdir) / "ready.json"
            stale_metadata.write_text(json.dumps({
                "pid": 1, "protocol": 1, "appVersion": version, "build": build,
            }))
            stale_metadata.chmod(0o600)
            socket_path = Path(workdir) / "s"
            with socket.socket(socket.AF_UNIX) as stale:
                stale.bind(str(socket_path))
            socket_path.chmod(0o600)
            stale_status = native(["daemon", "status"])
            assert stale_status[0] == 1, stale_status
            with ThreadPoolExecutor(max_workers=8) as pool:
                results = list(pool.map(native, [["daemon", "start"]] * 8))
            assert all(result[0] == 0 for result in results), results
            assert len(set(results)) == 1, results
            started = json.loads(native(["daemon", "status", "--json"])[1])
            assert started["running"] and started["compatible"], started
            check_interrupted_output(binary, env, workdir)
            adb = Path(workdir) / "platform-tools" / "adb"
            adb.parent.mkdir()
            adb.write_text("#!/bin/sh\n/usr/bin/touch adb-invoked\nexit 1\n")
            adb.chmod(0o700)
            options = Path(workdir) / "java-options"
            options.write_text("-DANDROID_ADB_SERVER_PORT=5010\n")
            fake_adb_env = env | {
                "ANDROID_HOME": workdir,
                "ANDROID_SDK_ROOT": workdir,
                "PATH": f"{adb.parent}:{env['PATH']}",
            }
            for name, value in (
                ("JDK_JAVA_OPTIONS", f"@{options}"),
                ("JDK_JAVA_OPTIONS", "-cp # -DANDROID_ADB_SERVER_PORT=5010"),
                ("JAVA_TOOL_OPTIONS", "-Dexample=1\r-DANDROID_ADB_SERVER_PORT=5010"),
                ("_JAVA_OPTIONS", f"-XX:VMOptionsFile={options}"),
            ):
                rejected = run(
                    [binary], fake_adb_env | {name: value}, workdir, ["get_device_info", "-p", "android"],
                )
                assert rejected[0] == 1 and name.encode() in rejected[2], rejected
                assert not (Path(workdir) / "adb-invoked").exists()
            for name in commands:
                command = name.decode()
                if command in ("serve", "daemon"):
                    continue
                help_result = native([command, "--help"])
                assert help_result[0] == 0 and command.encode() in help_result[1], help_result
                if command == "init":
                    continue
                for platform in ("android", "ios"):
                    args = [command, "--platform", platform, "--unrecognized-option"]
                    result = native(args)
                    assert result[0] == 2 and not result[1], (args, result)
                    assert native(["--standalone", *args]) == result, args
            for args in (
                ["install_automation_server", "--platform", "ios"],
                ["press_back", "--platform", "ios"],
                ["dismiss_keyboard", "--platform", "android"],
            ):
                assert native(args)[0] == 5, args
            args = ["flow", "--platform", "ios", "--stdin", "--json"]
            assert native(args, stdin=b"unknown_command\n")[0] == 2
            status = json.loads(native(["daemon", "status", "--json"])[1])
            assert status["pid"] == started["pid"] and status["initializationCount"] == 0, status
            assert native(["--standalone", "flow", "--platform", "invalid"])[0] == 2
            assert native(["init", "--agent", "codex"])[0] == 0
            assert (Path(workdir) / ".agents/skills/visiontest/SKILL.md").is_file()
        finally:
            if (Path(workdir) / "ready.json").is_file():
                stopped = native(["daemon", "stop"])
                assert stopped[0] == 0, stopped
            wait_stopped(workdir)
        assert json.loads(native(["daemon", "status", "--json"])[1]) == {"running": False}


if __name__ == "__main__":
    main()
