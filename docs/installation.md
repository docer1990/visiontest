# Installation and distribution

VisionTest runs on macOS and Linux on arm64 and x86_64. Java 17+ runs the Kotlin
daemon and MCP server. Android automation needs Android Platform Tools. iOS
automation needs full Xcode and a compatible simulator runtime.

## Install

```bash
curl -fsSL https://github.com/docer1990/visiontest/releases/latest/download/install.sh | bash
visiontest --version
```

The installer verifies SHA-256 checksums, checks that the Rust executable and
Kotlin JAR come from the same build, and links `~/.local/bin/visiontest` to the
executable. Add `~/.local/bin` to your `PATH` if needed.

The default install directory is `~/.local/share/visiontest`. Set
`VISIONTEST_DIR` before installation to choose a directory under `$HOME`.
Symlinked install directories are rejected.

| File in the install directory | Purpose |
| --- | --- |
| `visiontest` | Native Rust CLI |
| `visiontest.jar` | Kotlin daemon and MCP server |
| `automation-server.apk`, `automation-server-test.apk` | Android app and instrumentation server |
| `ios-automation-server/` | Prebuilt XCUITest bundle on macOS arm64 |
| `version.txt` | Installed release tag |

For a local install, first [build the matching pair](../CONTRIBUTING.md#build-and-smoke-test-the-cli), then run:

```bash
bash install.sh --local-jar app/build/libs/visiontest.jar --local-client app/build/libs/visiontest
```

Local mode skips native server downloads. See the [release guide](release.md)
for release asset names and the [README](../README.md) for CLI and MCP usage.

## Platform setup

On Android, connect and authorize one device or emulator, then run
`visiontest install_automation_server -p android` and
`visiontest start_automation_server -p android`. The Android SDK is needed to
build the APKs from source.

On macOS, check that `xcrun --find simctl` resolves. If full Xcode is installed
in its standard location and the active developer directory points to Command
Line Tools, select Xcode globally:

```bash
sudo xcode-select --switch /Applications/Xcode.app/Contents/Developer
```

For a single terminal session, use
`export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer` instead.
Boot one simulator, then run `visiontest start_automation_server -p ios`.
The prebuilt bundle is available on macOS arm64 and must match the installed
Xcode major version. For Intel Macs or an incompatible bundle, use the
[contributor guide](../CONTRIBUTING.md#ios) to run from the Xcode project.

## Upgrades and recovery

Rerun the installer to update the paired executable and JAR. If an interrupted
upgrade leaves a mismatched pair, rerun the installer before sending device
commands. Stop an older running daemon with `visiontest daemon stop` after the
pair is repaired. If its protocol is incompatible, use its original client to
stop it.

Updating the host CLI does not update the automation app already installed on
Android. Reinstall both APKs with `visiontest install_automation_server -p android`
and restart the server. On iOS, the installer stages and checks the new bundle
before replacing the existing one. Restart the server after updating either
platform. If you have pre-1.0.0 `com.example` automation packages, stop those
servers before starting the current ones.

Rerun `visiontest init --agent <agents>` in each project to refresh the agent
skill. The command replaces the selected skill files.

For a source checkout, `run-visiontest.sh` prefers the built JAR and adjacent
native executable, and falls back to the installed pair when the source JAR is
absent. It can use the JVM entry point when the adjacent native binary has not
been built.
