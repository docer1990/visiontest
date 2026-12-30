# Installation and distribution

VisionTest runs on macOS and Linux on arm64 and x86_64. One Rust executable
runs the CLI, daemon, MCP stdio and offline skill installation. No Java installation
is needed. Android automation needs Android Platform Tools. iOS automation needs
macOS, full Xcode and a compatible simulator runtime.

## Install

```bash
curl -fsSL https://github.com/docer1990/visiontest/releases/latest/download/install.sh | bash
visiontest --version
```

The installer verifies SHA-256 checksums, checks the Rust executable's version
against the release tag, and links `~/.local/bin/visiontest` to the
executable. Add `~/.local/bin` to your `PATH` if needed.

The default install directory is `~/.local/share/visiontest`. Set
`VISIONTEST_DIR` before installation to choose a directory under `$HOME`.
Symlinked install directories are rejected.

| File in the install directory | Purpose |
| --- | --- |
| `visiontest` | Rust CLI, daemon and MCP server |
| `automation-server.apk`, `automation-server-test.apk` | Android app and instrumentation server |
| `ios-automation-server/` | Prebuilt XCUITest bundle on macOS arm64 |
| `version.txt` | Installed release tag |

For a local install, first [build the executable](../CONTRIBUTING.md#build-and-smoke-test-the-cli), then run:

```bash
bash install.sh --local-client app/build/libs/visiontest
```

Local mode skips native server downloads. See the [release guide](release.md)
for release asset names and the [README](../README.md) for CLI and MCP usage.

## Platform setup

On Android, connect and authorize one device or emulator, then run
`visiontest install_automation_server -p android` and
`visiontest start_automation_server -p android`. The installer includes both APKs. Building them
from source requires the Android SDK and JDK 17+.

On macOS, check that `xcrun --find simctl` resolves. If full Xcode is installed
in its standard location and the active developer directory points to Command
Line Tools, select Xcode globally:

```bash
sudo xcode-select --switch /Applications/Xcode.app/Contents/Developer
```

For a single terminal session, use
`export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer` instead.
Boot one simulator, then run `visiontest start_automation_server -p ios`.
If discovery times out, run `xcrun simctl list devices available --json`
to check whether Xcode can list the simulators. VisionTest allows up to
30 seconds for this step.

The prebuilt bundle is available on macOS arm64 and must match the installed
Xcode major version. For Intel Macs or an incompatible bundle, use the
[contributor guide](../CONTRIBUTING.md#ios) to run from the Xcode project.

## Upgrades and recovery

Rerun the installer to upgrade. It replaces the executable and removes the
obsolete JAR and checksum from a previous release installation. It leaves a
running daemon in place. Finish any active work before stopping it.

```bash
visiontest daemon status --json
visiontest daemon stop
visiontest daemon status --json
```

The new Rust CLI can check and stop the previous Kotlin daemon without Java.
A stop request can take time to drain. Wait for `{"running":false}` with no PID
before starting another device command. The next command starts the new daemon.
Restart any long-running MCP client session to pick up the new executable.

The CLI refuses device work when the daemon build differs. It never replaces
a live host, falls back to standalone, or replays work automatically. If a
command lost its reply, inspect the app before deciding what to run next.
For an uncertain action, restart the native backend and daemon before further
actions. If an older daemon uses an incompatible control protocol, stop it
with its original client.

Updating the host CLI does not update the automation app already installed on
Android. Reinstall both APKs with `visiontest install_automation_server -p android`
and restart the server. On iOS, the installer stages and checks the new bundle
before replacing the existing one. Restart the server after updating either
platform. If you have pre-1.0.0 `com.example` automation packages, stop those
servers before starting the current ones.

Rerun `visiontest init --agent <agents>` in each project to refresh the agent
skill. The command replaces the selected skill files.

The source launcher `run-visiontest.sh` looks for `app/build/libs/visiontest`,
then a `visiontest` executable beside the script, then the installed executable.
For the source build, if neither `ANDROID_HOME` nor `ANDROID_SDK_ROOT` is set
and `adb` is missing from `PATH`, the launcher checks `~/Library/Android/sdk`
and then `~/Android/Sdk` for an executable `platform-tools/adb`.
