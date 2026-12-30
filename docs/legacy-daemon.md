# Kotlin daemon upgrade fixture

Run `client/test-legacy-upgrade.sh build/visiontest` from the checkout with
JDK 17 and Python 3. The test runs offline, with a temporary installation
and daemon directory. It verifies the SHA-256 before invoking Java. It starts
the old daemon, installs Rust, checks that execution fails without replacing
the running process, reads its status and explicitly stops it. It then
starts Rust, verifies compatibility and exercises status and stop from
the older client.

## Provenance

The published v1.0.1 predates the daemon. The fixture uses the final reference
implementation at [07a5004](https://github.com/docer1990/visiontest/commit/07a5004592d1d56001be6a7b626f34c86cc7af4a),
which still reports version 1.0.1. The embedded build identity distinguishes
same-version hosts. The fixture is for lifecycle checks only. It has no role
in the Rust build, normal test run, installation or release assets.

| Item | SHA-256 |
| --- | --- |
| `client/fixtures/daemon-07a5004.jar` | `f8633ea568e084dbca272c34906b6828ae72cc9035f827548bf4eae2d55b5e65` |
| Embedded `daemon-build.sha256` value | `55600c527dd55856b7b24a124d342f5af75e7b5f50d8e0c9ce5c8a838aae3164` |

## Reproduce the fixture

Run from the repository root with the historical commit available locally.
Only this provenance check uses the historical Gradle build. Use JDK 17,
Python 3.15 and zlib 1.2.12 for the same ZIP encoding.

```bash
set -eo pipefail
tmp=$(mktemp -d)
git archive 07a5004592d1d56001be6a7b626f34c86cc7af4a \
  app gradle gradlew gradle.properties settings.gradle.kts build.gradle.kts \
  automation-server benchmarks/fixtures/android | tar -xf - -C "$tmp"
(cd "$tmp" && ./gradlew :app:shadowJar --no-daemon)
python3 client/fixtures/extract-daemon.py "$tmp/app/build/libs/visiontest.jar" "$tmp/repro.jar"
cmp "$tmp/repro.jar" client/fixtures/daemon-07a5004.jar
```

The extractor sorts entries, fixes ZIP timestamps and preserves original
class bytes, the manifest and the daemon identity. It drops unrelated
libraries and retains JNA native libraries for Linux and macOS on x86_64
and arm64. The fixture includes Kotlin, kotlinx.coroutines and
kotlinx.serialization from JetBrains and Java Native Access from the JNA
contributors under the [Apache License 2.0](../client/fixtures/LICENSE-2.0.txt).
VisionTest's own code is covered by the [project license](../LICENSE).

## Discovery contract

The regular smoke test compares root help and MCP discovery with
[`host-contract.json`](../client/fixtures/host-contract.json). This preserves
the 30 commands listed by the reference host plus `daemon` and `serve`,
and all 52 tool descriptions and schemas. Seven schemas include the Rust
host's additional typed properties for coordinate taps, swipes, directional
swipes and iOS hierarchy. Review fixture changes alongside intentional
changes to the public interface.
