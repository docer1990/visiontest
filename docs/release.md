# Release Process

## Prerequisites

Prepare a release from the repository root on the commit intended for publication.

1. Confirm the working tree is clean:

   ```bash
   git status --short
   ```

   A clean tree produces no output.

2. Choose `X.Y.Z` and update both version declarations to that value:

   - `version` in `app/build.gradle.kts`, which becomes the JAR `Implementation-Version` and CLI/MCP version
   - `versionName` in `automation-server/build.gradle.kts`

   Increment Android `versionCode` so existing installations can upgrade.

3. Confirm both files agree and commit the version change before tagging. The release tag is the same value with a `v` prefix: `vX.Y.Z`.
4. Ensure the GitHub CLI is authenticated before using it for remote checks:

   ```bash
   gh auth status
   ```

## Local verification

Run the [repository gate](../AGENTS.md#verification), then
[build and smoke-test the native CLI](../CONTRIBUTING.md#build-and-smoke-test-the-cli)
against the release JAR. The release workflow also runs the iOS tests and
automation-server smoke check on macOS.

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

The release publishes these assets. Each binary, APK, JAR, and archive has a
matching `.sha256` file.

| Asset | Purpose |
| --- | --- |
| `visiontest-linux-x86_64`, `visiontest-linux-arm64` | Rust CLI for Linux |
| `visiontest-darwin-x86_64`, `visiontest-darwin-arm64` | Rust CLI for macOS |
| `visiontest.jar` | Shared Kotlin daemon and MCP server JAR |
| `automation-server.apk`, `automation-server-test.apk` | Android app and instrumentation server |
| `ios-automation-server.tar.gz` | Portable macOS arm64 XCUITest bundle |
| `install.sh`, `run-visiontest.sh` | Installer and source launcher |

The package job stages the JAR, both APKs, and the archive from the iOS build
job. Each native CLI job builds against that same JAR, verifies the pair, and
runs the isolated CLI smoke test. The publish job gathers the artifacts after
all four native jobs pass.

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
