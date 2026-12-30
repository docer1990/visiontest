"""Reproduce the upgrade-only fixture from the historical shadow JAR (see docs/legacy-daemon.md)."""
import sys
from zipfile import ZipFile, ZipInfo, ZIP_DEFLATED

# Preserve bytecode and build identity. Omit third-party mobile and MCP libraries.
with ZipFile(sys.argv[1]) as source, ZipFile(sys.argv[2], "w") as target:
    for name in sorted(source.namelist()):
        if name.startswith(("kotlin/reflect/jvm/", "kotlin/reflect/full/")):
            continue
        if name.startswith((
            "com/sun/jna/darwin-aarch64/", "com/sun/jna/darwin-x86-64/",
            "com/sun/jna/linux-aarch64/", "com/sun/jna/linux-x86-64/",
        )) or name in ("META-INF/MANIFEST.MF", "daemon-build.sha256") or (
            name.endswith(".class") and name.startswith((
                "com/sun/jna/", "dev/visiontest/", "kotlin/", "kotlinx/coroutines/", "kotlinx/serialization/",
            ))
        ):
            target.writestr(ZipInfo(name), source.read(name), compress_type=ZIP_DEFLATED)
