#!/usr/bin/env python3
"""Exercise the release installer offline on its native runner, without Java."""
import filecmp
from pathlib import Path
import platform
import shutil
import stat
import subprocess
import sys
import tempfile

from smoke import check_mcp, run


def installer_path(home):
    tools = home / "tools"
    tools.mkdir()
    # Only expose installer dependencies. The release runners also have a JDK.
    for name in (
        "bash chmod cp cut grep gzip head ln mkdir mktemp mv python3 rm rmdir "
        "sed tar tr uname"
    ).split() + ["sha256sum" if shutil.which("sha256sum") else "shasum"]:
        (tools / name).symlink_to(shutil.which(name))
    curl = tools / "curl"
    curl.write_text(r"""#!/bin/bash
set -eu
url="${!#}"
if [[ "$url" == https://api.github.com/repos/docer1990/visiontest/releases/latest ]]; then
    printf '{"tag_name":"%s"}\n' "$TAG"
    exit
fi
[[ "$url" == "https://github.com/docer1990/visiontest/releases/download/$TAG/"* ]] || exit 1
while [[ "$1" != -o ]]; do shift; done
asset="${url##*/}"
cp "$STAGING/$asset" "$2"
if [[ "$asset" == "${CORRUPT:-}" ]]; then printf x >> "$2"; fi
""")
    curl.chmod(0o700)
    return str(tools)


def check_release(staging, tag, home):
    assert not list(staging.glob("*.jar*")), "JAR in release assets"
    installer = Path(__file__).resolve().parents[1] / "install.sh"
    system = platform.system().lower()
    arch = "arm64" if platform.machine() in ("arm64", "aarch64") else "x86_64"
    asset = f"visiontest-{system}-{arch}"
    prefix = home / ".local/share/visiontest"
    installed = home / ".local/bin/visiontest"
    env = {
        "HOME": str(home), "PATH": installer_path(home),
        "STAGING": str(staging), "TAG": tag,
        "VISIONTEST_DAEMON_DIR": str(home / "daemon"),
    }

    def install(**changes):
        return subprocess.run(
            ["bash", installer], env=env | changes, cwd=home, capture_output=True,
            text=True, timeout=60,
        )

    def verify():
        result = install()
        assert result.returncode == 0, (result.stdout, result.stderr)
        assert installed.is_symlink() and installed.resolve() == prefix / "visiontest"
        assert not list(prefix.glob("*.jar*"))
        assert (prefix / "version.txt").read_text().strip() == tag
        for apk in ("automation-server.apk", "automation-server-test.apk"):
            for name in (apk, apk + ".sha256"):
                assert filecmp.cmp(staging / name, prefix / name, shallow=False), name
                assert stat.S_IMODE((prefix / name).stat().st_mode) == 0o600, name
        ios = prefix / "ios-automation-server"
        if asset == "visiontest-darwin-arm64":
            assert list(ios.glob("*.xctestrun"))
        else:
            assert not ios.exists()
        version = run([installed], env, home, ["--version"])
        assert version == (0, f"visiontest version {tag[1:]}\n".encode(), b""), version
        init = run([installed], env, home, ["init", "--agent", "codex"])
        assert init[0] == 0 and (home / ".agents/skills/visiontest/SKILL.md").is_file(), init
        check_mcp(str(installed), env, str(home))

    verify()
    # A failed upgrade must leave the previous wrapper and JAR usable.
    installed.unlink()
    installed.write_text("#!/bin/sh\nexit 99\n")
    installed.chmod(0o755)
    legacy_jar = prefix / "visiontest.jar"
    legacy_jar.write_bytes(b"old")
    (prefix / "visiontest.jar.sha256").write_text("old checksum")
    previous_apk = prefix / "automation-server.apk"
    previous_apk.write_bytes(b"old APK")
    legacy_client = home / "legacy-client"
    legacy_client.write_text(
        '#!/bin/bash\nif [[ "$1" == --version ]]; then echo "visiontest version 1.0.1"; exit 0; fi\n'
        'test -f "$VISIONTEST_JAR"\n'
    )
    legacy_client.chmod(0o700)
    rejected = subprocess.run(
        ["bash", installer, "--local-client", legacy_client],
        env=env | {"VISIONTEST_JAR": str(legacy_jar)}, cwd=home, capture_output=True, timeout=30,
    )
    assert rejected.returncode and b"Java-free" in rejected.stderr, rejected
    assert not installed.is_symlink() and legacy_jar.read_bytes() == b"old"
    stale = install(TAG=tag + "-stale")
    assert stale.returncode and "Unexpected VisionTest binary version" in stale.stderr, stale
    downloads = [asset, "automation-server-test.apk"]
    if asset == "visiontest-darwin-arm64":
        downloads.append("ios-automation-server.tar.gz")
    for corrupt in downloads:
        failure = install(CORRUPT=corrupt)
        assert failure.returncode and "Checksum verification failed" in failure.stderr, failure
        assert not installed.is_symlink() and legacy_jar.read_bytes() == b"old"
        assert previous_apk.read_bytes() == b"old APK", "Partially upgraded APK pair"
    verify()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="vt-installer-", dir="/tmp") as root:
        check_release(Path(sys.argv[1]).resolve(), sys.argv[2], Path(root).resolve())
