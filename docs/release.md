# Release Process

## Prerequisites

Prepare a release from the repository root on the commit intended for publication.

1. Confirm the working tree is clean:

   ```bash
   git status --short
   ```

   A clean tree produces no output.

2. Choose `X.Y.Z` and update the version declarations to that value:

   - Package `version` in `client/Cargo.toml` for local CLI and MCP builds. Refresh the package version in `client/Cargo.lock` as well.
   - `version` in `app/build.gradle.kts` for the Kotlin reference host
   - `versionName` in `automation-server/build.gradle.kts`

   Increment Android `versionCode` so existing installations can upgrade.

3. Confirm the versions agree and commit the version change before tagging. The release tag is the same value with a `v` prefix: `vX.Y.Z`.
4. Ensure the GitHub CLI is authenticated before using it for remote checks:

   ```bash
   gh auth status
   ```

## Local verification

Run the [repository gate](../AGENTS.md#verification), then
[build and smoke-test the native CLI](../CONTRIBUTING.md#build-and-smoke-test-the-cli)
without Java. The live Kotlin daemon upgrade check uses the reference JAR
separately. The release workflow also runs the iOS tests and automation-server
smoke check on macOS. With the server running, the Rust host reads device
information, captures a screenshot, waits for a fixture control and records
a tap followed by a wait for the resulting screen.

Release-specific changes and upgrade steps are recorded in
[the VisionTest 1.0.1 notes](releases/1.0.1.md).

The Android emulator smoke workflow runs nightly on the default branch. A green
nightly result does not verify a release branch. After pushing the release
branch and its final release commit, dispatch the workflow on that branch and
wait for that run to pass:

```bash
release_branch=$(git branch --show-current)
gh workflow run android-emulator-smoke.yaml --ref "$release_branch"
gh run list --workflow android-emulator-smoke.yaml --branch "$release_branch"
gh run view RUN_ID
```

Confirm the successful run tested the intended release commit. The commit that
will receive the release tag must include the version updates and remain
unchanged after the smoke run.

## Verify the release matrix before tagging

Run the Release workflow manually on the intended branch to exercise the
four installer jobs and active Kotlin daemon upgrades without publishing.

```bash
gh workflow run release.yaml --ref "$release_branch"
gh run list --workflow release.yaml --branch "$release_branch"
gh run view RUN_ID
```

A branch dispatch uses `v0.0.0-ci`. Check the tested commit and each matrix
result. The `legacy-daemon` artifact is only for CI compatibility checks.
Only a tag push can run the publish job.

## Publish

Create and push the release tag only after the clean-tree and version checks
pass, the local build is green, and the Android emulator smoke run succeeds on
the exact commit intended for release:

```bash
git tag vX.Y.Z
git push origin vX.Y.Z
```

Tags matching `v*` trigger `.github/workflows/release.yaml`.

## Pipeline outputs

The release publishes these assets. Each binary, APK, and archive has a
matching `.sha256` file.

| Asset | Purpose |
| --- | --- |
| `visiontest-linux-x86_64`, `visiontest-linux-arm64` | Rust CLI for Linux |
| `visiontest-darwin-x86_64`, `visiontest-darwin-arm64` | Rust CLI for macOS |
| `automation-server.apk`, `automation-server-test.apk` | Android app and instrumentation server |
| `ios-automation-server.tar.gz` | Portable macOS arm64 XCUITest bundle |
| `install.sh`, `run-visiontest.sh` | Installer and source launcher |

The package job stages both Android APKs and the iOS archive. Each native job
builds the Rust executable with `VISIONTEST_VERSION` set to the tag without
its leading `v`. Keep the reference JAR out of release staging. Require a
fresh install and an upgrade on Linux and macOS, each on arm64 and x86_64,
before publishing.

To exercise the installer on one host, place the matching executable, server
artifacts and checksums in `release-staging/` and run the offline smoke test
with the actual tag.

```bash
python3 client/installer-smoke.py release-staging vX.Y.Z
```

This test supplies staged files through a local substitute for `curl`. It
checks an install without Java, checksum failure during upgrade, replacement
of the legacy launcher and JAR, and MCP startup. Use the separate
[compatibility test](../CONTRIBUTING.md#build-and-smoke-test-the-cli) to
exercise a live Kotlin daemon.

## Verification

Inspect the workflow run and published release:

```bash
gh run list --workflow release.yaml
gh release view vX.Y.Z
```

Confirm the run for `vX.Y.Z` completed successfully and the release contains every asset listed above. To inspect an individual run in more detail, copy its database ID from `gh run list` and use:

```bash
gh run view RUN_ID
```

## Recovery

If the workflow fails, keep the tag and release state intact while diagnosing it:

```bash
gh run list --workflow release.yaml
gh run view RUN_ID --log-failed
```

Identify the failing job first: Kotlin tests, native CLI build or smoke test, Android tests, iOS tests or bundle, or release staging. Reproduce the corresponding command locally where the required platform is available. For a transient runner or network failure, retry only the failed jobs:

```bash
gh run rerun RUN_ID --failed
```

For a source or configuration defect, fix it on a new commit and make an explicit release decision with the maintainers; publishing a new patch version is the normal non-destructive path.

Do not delete or recreate a published tag or GitHub Release as a routine retry. Rewriting a published release is destructive for downstream users and requires an explicit rollback or replacement decision.
