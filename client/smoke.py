#!/usr/bin/env python3
"""Compare the paired executable and JAR against one privately owned daemon."""
import json
import os
from pathlib import Path
import re
import selectors
import socket
import subprocess
import sys
import tempfile
import time
import zipfile
from concurrent.futures import ThreadPoolExecutor


def run(argv, env, cwd, args, stdin=b""):
    proc = subprocess.run(
        [*argv, *args], env=env, cwd=cwd, input=stdin, capture_output=True, timeout=25
    )
    return proc.returncode, proc.stdout, proc.stderr


def check_mcp(binary, env, cwd):
    initialize = {
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "clientInfo": {"name": "native-cli-smoke", "version": "1"},
        },
    }
    for args in ([], ["serve", "ignored"]):
        with subprocess.Popen(
            [binary, *args], env=env, cwd=cwd,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        ) as process:
            try:
                process.stdin.write((json.dumps(initialize) + "\n").encode())
                process.stdin.flush()
                with selectors.DefaultSelector() as selector:
                    selector.register(process.stdout, selectors.EVENT_READ)
                    assert selector.select(15), "MCP initialize timed out"
                response = json.loads(process.stdout.readline())
                assert response["id"] == 1 and response["result"]["serverInfo"]["name"]
            finally:
                process.terminate()
                process.wait(timeout=10)


def check_install(binary, jar, env, cwd):
    home = Path(cwd) / "home"
    home.mkdir()
    prefix = home / "custom install"
    bin_dir = home / ".local/bin"
    install_env = env | {
        "HOME": str(home),
        "VISIONTEST_DIR": str(prefix),
        "PATH": f"{bin_dir}:{env['PATH']}",
    }
    install_env.pop("VISIONTEST_JAR")
    installer = Path(__file__).resolve().parents[1] / "install.sh"
    args = [str(installer), "--local-jar", jar, "--local-client", binary]
    first = run(["bash"], install_env, cwd, args)
    assert first[0] == 0, first
    installed = bin_dir / "visiontest"
    assert installed.is_symlink() and installed.resolve() == prefix / "visiontest"
    version = run([str(installed)], install_env, cwd, ["--version"])
    assert version[0] == 0, version
    # Simulate the wrapper left by earlier installers and replace it in place.
    installed.unlink()
    installed.write_text("#!/bin/sh\nexit 99\n")
    installed.chmod(0o755)
    adjacent = Path(jar).with_name("visiontest")
    upgrade_args = args[:-2] if adjacent == Path(binary) else args
    upgrade = run(["bash"], install_env, cwd, upgrade_args)
    assert upgrade[0] == 0 and installed.is_symlink(), upgrade
    assert run([str(installed)], install_env, cwd, ["daemon", "status", "--json"])[0] == 0
    incompatible = Path(cwd) / "incompatible.jar"
    with zipfile.ZipFile(incompatible, "w") as archive:
        archive.writestr("daemon-build.sha256", "0" * 64)
    rejected = run(
        [str(installed)], install_env | {"VISIONTEST_JAR": str(incompatible)}, cwd,
        ["flow", "--platform", "ios", "--stdin"],
    )
    assert rejected[0] == 1 and not rejected[1] and b"reinstall" in rejected[2], rejected

    direct_env = install_env | {"VISIONTEST_DIR": str(bin_dir)}
    direct = run(["bash"], direct_env, cwd, args)
    assert direct[0] == 0, direct
    assert installed.is_file() and not installed.is_symlink()
    assert (bin_dir / "visiontest.jar").is_file()
    assert run([str(installed)], direct_env, cwd, ["--version"])[0] == 0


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
    for _ in range(100):
        if not (Path(workdir) / "ready.json").exists():
            break
        time.sleep(0.05)
    else:
        raise AssertionError("Owned daemon did not release its registration")
    assert result("status") == {"running": False}


def main():
    binary, jar = map(lambda value: str(Path(value).resolve()), sys.argv[1:])
    java = str(Path(os.environ["JAVA_HOME"]) / "bin/java") if os.getenv("JAVA_HOME") else "java"
    with tempfile.TemporaryDirectory(prefix="vt-", dir="/tmp") as workdir:
        workdir = str(Path(workdir).resolve())
        env = os.environ | {"VISIONTEST_JAR": jar, "VISIONTEST_DAEMON_DIR": workdir}
        native = lambda args, **kw: run([binary], env, workdir, args, **kw)
        jvm = lambda args, **kw: run([java, "-jar", jar], env, workdir, args, **kw)
        try:
            status = native(["daemon", "status", "--json"])
            assert status[0] == 0 and json.loads(status[1]) == {"running": False}, status
            check_lifecycle_json(native, workdir)
            check_lifecycle_json(
                lambda args: native(["--trace-performance", str(Path(workdir) / "lifecycle.jsonl"), *args]),
                workdir,
            )
            check_install(binary, jar, env, workdir)
            check_mcp(binary, env, workdir)
            native_help, jvm_help = native(["--help"]), jvm(["--help"])
            assert native_help[0] == jvm_help[0] == 0 and not native_help[2] and not jvm_help[2]
            assert native_help[1].split() == jvm_help[1].split(), (native_help, jvm_help)
            assert native(["--version"]) == jvm(["--version"])
            linked_runtime = Path(workdir) / "runtime-link"
            linked_runtime.symlink_to(workdir, target_is_directory=True)
            unsafe = run([binary], env | {"VISIONTEST_DAEMON_DIR": str(linked_runtime)},
                         workdir, ["daemon", "status"])
            assert unsafe[0] == 1 and b"Unsafe daemon path" in unsafe[2], unsafe

            with zipfile.ZipFile(jar) as archive:
                build = archive.read("daemon-build.sha256").decode().strip()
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
            adb.write_text("#!/bin/sh\ntouch adb-invoked\nexit 1\n")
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
            without_java = env | {"JAVA_HOME": str(Path(workdir) / "missing-jdk")}
            warm_args = ["get_device_info", "--help"]
            assert run([binary], without_java, workdir, warm_args) == jvm(warm_args)
            root_help = native(["--help"])[1].split(b"Commands:\n", 1)[1]
            commands = re.findall(rb"^  ([a-z_]+) +\S", root_help, re.MULTILINE)
            assert b"flow" in commands and b"init" in commands
            for name in commands:
                command = name.decode()
                if command == "init":
                    assert native([command, "--help"]) == jvm([command, "--help"])
                    continue
                for platform in ("android", "ios"):
                    for args in (
                        [command, "--help"],
                        [command, "--platform", platform, "--unrecognized-option"],
                    ):
                        expected = jvm(args)
                        actual = native(args)
                        assert actual == expected and actual[0] in (0, 2), (args, actual, expected)
            for args in (
                ["install_automation_server", "--platform", "ios"],
                ["press_back", "--platform", "ios"],
                ["dismiss_keyboard", "--platform", "android"],
            ):
                expected = jvm(args)
                assert expected[0] == 5 and native(args) == expected, (args, expected)
            args = ["flow", "--platform", "ios", "--stdin", "--json"]
            expected = jvm(args, stdin=b"unknown_command\n")
            assert expected[0] == 2 and native(args, stdin=b"unknown_command\n") == expected
            status = json.loads(native(["daemon", "status", "--json"])[1])
            assert status["pid"] == started["pid"] and status["initializationCount"] == 0, status
            assert native(["--standalone", "flow", "--platform", "invalid"])[0] == 2
            assert native(["init", "--agent", "codex"])[0] == 0
            assert (Path(workdir) / ".agents/skills/visiontest/SKILL.md").is_file()
        finally:
            if (Path(workdir) / "ready.json").is_file():
                stopped = native(["daemon", "stop"])
                assert stopped[0] == 0, stopped
            for _ in range(100):
                if not (Path(workdir) / "ready.json").exists():
                    break
                time.sleep(0.05)
            else:
                raise AssertionError("Owned daemon did not release its registration")
        assert json.loads(native(["daemon", "status", "--json"])[1]) == {"running": False}


if __name__ == "__main__":
    main()
