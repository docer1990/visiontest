#!/bin/bash
# VisionTest MCP Server Installer
# Usage: curl -fsSL https://github.com/docer1990/visiontest/releases/latest/download/install.sh | bash
#
# Flags:
#   --local-jar PATH    Use a local JAR instead of downloading from GitHub Releases
#                       (also skips APK/iOS bundle download — useful for testing)
#   --local-client PATH  Use a matching prebuilt Rust binary with --local-jar
#
# Environment variables:
#   VISIONTEST_DIR  — override install directory (default: ~/.local/share/visiontest)

set -eu
umask 077

# ---------- parse flags ----------
LOCAL_JAR=""
LOCAL_CLIENT=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --local-jar|--local-client)
            if [ "$#" -lt 2 ] || [[ "$2" == --* ]]; then
                printf '%s requires a file path argument\n' "$1" >&2
                exit 2
            fi
            if [ "$1" = "--local-jar" ]; then LOCAL_JAR="$2"; else LOCAL_CLIENT="$2"; fi
            shift 2
            ;;
        *) printf 'Unknown installer option %s\n' "$1" >&2; exit 2 ;;
    esac
done
if [ -n "$LOCAL_CLIENT" ] && [ -z "$LOCAL_JAR" ]; then
    printf '%s\n' '--local-client requires --local-jar' >&2
    exit 2
fi

if [ -n "$LOCAL_JAR" ] && [ ! -f "$LOCAL_JAR" ]; then
    printf '  \033[1;31mx\033[0m --local-jar: file not found: %s\n' "$LOCAL_JAR" >&2
    exit 2
fi

REPO="docer1990/visiontest"
BIN_DIR="$HOME/.local/bin"

# ---------- validate install dir ----------

# Treat blank/whitespace-only VISIONTEST_DIR as unset
_VISIONTEST_DIR="${VISIONTEST_DIR:-}"
# Trim leading whitespace
_VISIONTEST_DIR="${_VISIONTEST_DIR#"${_VISIONTEST_DIR%%[![:space:]]*}"}"
# Trim trailing whitespace
_VISIONTEST_DIR="${_VISIONTEST_DIR%"${_VISIONTEST_DIR##*[![:space:]]}"}"
VISIONTEST_HOME="${_VISIONTEST_DIR:-$HOME/.local/share/visiontest}"
unset _VISIONTEST_DIR

# Resolve physical path to avoid symlink escapes out of $HOME
# python3 is the most portable; realpath (without -m) works on both GNU and BSD;
# pwd -P is the last resort for existing directories.
RESOLVED_VISIONTEST_HOME="$VISIONTEST_HOME"
if command -v python3 >/dev/null 2>&1; then
    if RESOLVED_TMP=$(python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$VISIONTEST_HOME" 2>/dev/null); then
        RESOLVED_VISIONTEST_HOME="$RESOLVED_TMP"
    fi
elif command -v realpath >/dev/null 2>&1; then
    if RESOLVED_TMP=$(realpath "$VISIONTEST_HOME" 2>/dev/null); then
        RESOLVED_VISIONTEST_HOME="$RESOLVED_TMP"
    fi
else
    # Fallback when neither python3 nor realpath is available
    if [ -d "$VISIONTEST_HOME" ]; then
        # If the directory already exists, resolve it directly
        RESOLVED_VISIONTEST_HOME=$(cd "$VISIONTEST_HOME" 2>/dev/null && pwd -P || printf '%s' "$VISIONTEST_HOME")
    elif [ ! -e "$VISIONTEST_HOME" ]; then
        # If the target does not exist yet (e.g., first install), resolve its parent
        PARENT_DIR=$(dirname "$VISIONTEST_HOME")
        if [ -d "$PARENT_DIR" ]; then
            RESOLVED_PARENT=$(cd "$PARENT_DIR" 2>/dev/null && pwd -P || printf '%s' "$PARENT_DIR")
            RESOLVED_VISIONTEST_HOME="$RESOLVED_PARENT/$(basename "$VISIONTEST_HOME")"
        fi
    fi
fi

# Reject install dirs that are symlinks themselves (original or resolved path)
if [ -L "$VISIONTEST_HOME" ] || { [ "$RESOLVED_VISIONTEST_HOME" != "$VISIONTEST_HOME" ] && [ -e "$RESOLVED_VISIONTEST_HOME" ] && [ -L "$RESOLVED_VISIONTEST_HOME" ]; }; then
    printf '  \033[1;31mx\033[0m VISIONTEST_DIR must not be a symlink (got: %s)\n' "$VISIONTEST_HOME" >&2
    exit 1
fi

# Ensure resolved install dir is a subdirectory under $HOME (not $HOME itself)
# Note: path traversal via ".." is already neutralized by the realpath resolution above.
case "$RESOLVED_VISIONTEST_HOME" in
    "$HOME"/?*) ;; # OK — under home directory with at least one path component
    *)
        printf '  \033[1;31mx\033[0m VISIONTEST_DIR must be under \$HOME (resolved: %s)\n' "$RESOLVED_VISIONTEST_HOME" >&2
        exit 1
        ;;
esac

# ---------- helpers ----------

info()  { printf '  \033[1;34m>\033[0m %s\n' "$*"; }
warn()  { printf '  \033[1;33m!\033[0m %s\n' "$*"; }
error() { printf '  \033[1;31mx\033[0m %s\n' "$*" >&2; }
ok()    { printf '  \033[1;32m✓\033[0m %s\n' "$*"; }

# ---------- OS / arch detection ----------

detect_platform() {
    OS="$(uname -s)"
    ARCH="$(uname -m)"

    case "$OS" in
        Darwin) PLATFORM="macOS" ;;
        Linux)  PLATFORM="Linux" ;;
        *)      error "Unsupported OS: $OS"; exit 1 ;;
    esac

    case "$ARCH" in
        x86_64|amd64)  ARCH="x86_64" ;;
        arm64|aarch64) ARCH="arm64" ;;
        *)             error "Unsupported architecture: $ARCH"; exit 1 ;;
    esac

    info "Detected $PLATFORM ($ARCH)"
}

# ---------- Java check ----------

check_java() {
    local java_cmd="${JAVA_HOME:+$JAVA_HOME/bin/}java"
    if command -v "$java_cmd" >/dev/null 2>&1; then
        # Prefer java.version property (reliable across vendors); fall back to parsing -version output
        JAVA_VER=$("$java_cmd" -XshowSettings:properties -version 2>&1 | grep '^ *java\.version = ' | sed -E 's/.*= (1\.)?([0-9]*).*/\2/')
        if [ -z "$JAVA_VER" ]; then
            JAVA_VER=$("$java_cmd" -version 2>&1 | head -1 | sed -E 's/.*"(1\.)?([0-9]*).*/\2/')
        fi
        if [ "$JAVA_VER" -ge 17 ] 2>/dev/null; then
            ok "Java $JAVA_VER found"
            return
        fi
        error "Java 17+ is required (found version $JAVA_VER)"
    else
        error "Java is not installed"
    fi

    echo ""
    echo "  Install Java 17+ using one of:"
    if [ "$PLATFORM" = "macOS" ]; then
        echo "    brew install openjdk@17"
        echo "    sdk install java 17.0.13-tem   # via SDKMAN"
    else
        echo "    sudo apt install openjdk-17-jdk   # Debian/Ubuntu"
        echo "    sudo dnf install java-17-openjdk  # Fedora/RHEL"
        echo "    sdk install java 17.0.13-tem      # via SDKMAN"
    fi
    exit 1
}

# ---------- fetch latest release ----------

fetch_latest_version() {
    info "Fetching latest release..."

    # Try GitHub API (works without auth for public repos)
    if command -v curl >/dev/null 2>&1; then
        LATEST_TAG=$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" \
            | grep '"tag_name"' | head -1 | sed 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/')
    elif command -v wget >/dev/null 2>&1; then
        LATEST_TAG=$(wget --server-response -qO- "https://api.github.com/repos/$REPO/releases/latest" 2>/dev/null \
            | grep '"tag_name"' | head -1 | sed 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/')
    else
        error "Neither curl nor wget found"; exit 1
    fi

    if [ -z "$LATEST_TAG" ]; then
        error "Could not determine latest release. Check https://github.com/$REPO/releases"
        exit 1
    fi

    # Validate tag format strictly:
    # - must start with 'v'
    # - followed by a digit and at least one more alphanumeric/punctuation char
    #   (e.g. v0.1.0, v1.0-beta — rejects bare 'v' or single-char like 'v1')
    # - remaining characters must be only [A-Za-z0-9._-]
    case "$LATEST_TAG" in
        v[0-9][0-9A-Za-z._-]*)
            ;; # OK
        *)
            error "Unexpected or invalid release tag format: $LATEST_TAG"
            exit 1
            ;;
    esac

    ok "Latest version: $LATEST_TAG"
}

# ---------- download and verify helper ----------

# Downloads a file and its SHA-256 checksum, verifies integrity, moves to dest.
# Usage: download_and_verify <download_url> <checksum_url> <dest_path> <label>
download_and_verify() {
    local DV_URL="$1"
    local DV_CHECKSUM_URL="$2"
    local DV_DEST="$3"
    local DV_LABEL="$4"

    local DV_TEMP_FILE DV_TEMP_SHA
    DV_TEMP_FILE=$(mktemp "$RESOLVED_VISIONTEST_HOME/${DV_LABEL}.XXXXXX")
    DV_TEMP_SHA=$(mktemp "$RESOLVED_VISIONTEST_HOME/${DV_LABEL}.sha256.XXXXXX")
    # Track temp files for cleanup
    CLEANUP_FILES+=("$DV_TEMP_FILE" "$DV_TEMP_SHA")

    if command -v curl >/dev/null 2>&1; then
        curl -fSL --progress-bar -o "$DV_TEMP_FILE" "$DV_URL"
        curl -fsSL -o "$DV_TEMP_SHA" "$DV_CHECKSUM_URL"
    else
        wget -q --show-progress -O "$DV_TEMP_FILE" "$DV_URL"
        wget -q -O "$DV_TEMP_SHA" "$DV_CHECKSUM_URL"
    fi

    info "Verifying $DV_LABEL checksum..."
    local DV_EXPECTED DV_ACTUAL
    DV_EXPECTED=$(cut -d ' ' -f 1 "$DV_TEMP_SHA")
    if command -v sha256sum >/dev/null 2>&1; then
        DV_ACTUAL=$(sha256sum "$DV_TEMP_FILE" | cut -d ' ' -f 1)
    elif command -v shasum >/dev/null 2>&1; then
        DV_ACTUAL=$(shasum -a 256 "$DV_TEMP_FILE" | cut -d ' ' -f 1)
    else
        error "Cannot verify checksum: neither 'sha256sum' nor 'shasum' is available."
        error "Please install one of these tools and rerun the installer."
        exit 1
    fi

    if [ "$DV_ACTUAL" != "$DV_EXPECTED" ]; then
        error "Checksum verification failed for $DV_LABEL!"
        error "  Expected: $DV_EXPECTED"
        error "  Got:      $DV_ACTUAL"
        error "The download may be incomplete (e.g. network interruption). Please retry."
        exit 1
    fi
    ok "$DV_LABEL checksum verified"

    chmod 600 "$DV_TEMP_FILE"
    mv -f "$DV_TEMP_FILE" "$DV_DEST"
    mv -f "$DV_TEMP_SHA" "${DV_DEST}.sha256"
}

# ---------- stage and verify the matching client and JAR ----------

install_pair() {
    mkdir -p "$RESOLVED_VISIONTEST_HOME"
    chmod 700 "$RESOLVED_VISIONTEST_HOME"
    CLEANUP_FILES=()
    PAIR_STAGE=$(mktemp -d "$RESOLVED_VISIONTEST_HOME/pair.XXXXXX")
    trap 'if [ "${#CLEANUP_FILES[@]}" -gt 0 ]; then rm -f -- "${CLEANUP_FILES[@]}"; fi; rm -rf -- "$PAIR_STAGE"' EXIT

    if [ -n "$LOCAL_JAR" ]; then
        cp "$LOCAL_JAR" "$PAIR_STAGE/visiontest.jar"
        if [ -z "$LOCAL_CLIENT" ]; then
            local builder
            builder="$(dirname "${BASH_SOURCE[0]}")/client/build-client.sh"
            if [ -x "$(dirname "$LOCAL_JAR")/visiontest" ]; then
                LOCAL_CLIENT="$(dirname "$LOCAL_JAR")/visiontest"
            elif [ -x "$builder" ] && command -v cargo >/dev/null 2>&1; then
                "$builder" "$LOCAL_JAR" "$PAIR_STAGE/visiontest"
            else
                error "Provide --local-client with a matching Rust binary built by client/build-client.sh"
                exit 1
            fi
        fi
        if [ -n "$LOCAL_CLIENT" ]; then
            cp "$LOCAL_CLIENT" "$PAIR_STAGE/visiontest"
        fi
    else
        local asset="visiontest-$(printf '%s' "$OS" | tr '[:upper:]' '[:lower:]')-$ARCH"
        local release="https://github.com/$REPO/releases/download/$LATEST_TAG"
        download_and_verify "$release/visiontest.jar" "$release/visiontest.jar.sha256" \
            "$PAIR_STAGE/visiontest.jar" "visiontest.jar"
        download_and_verify "$release/$asset" "$release/$asset.sha256" "$PAIR_STAGE/visiontest" "$asset"
    fi

    chmod 755 "$PAIR_STAGE/visiontest"
    chmod 600 "$PAIR_STAGE/visiontest.jar"
    VISIONTEST_JAR="$PAIR_STAGE/visiontest.jar" "$PAIR_STAGE/visiontest" --internal-check-install
    # Publish both files after verification. During an interrupted upgrade each
    # client checks the JAR before dispatch and reports a mismatch.
    mv -f "$PAIR_STAGE/visiontest.jar" "$RESOLVED_VISIONTEST_HOME/visiontest.jar"
    mv -f "$PAIR_STAGE/visiontest" "$RESOLVED_VISIONTEST_HOME/visiontest"
    printf '%s\n' "$LATEST_TAG" > "$RESOLVED_VISIONTEST_HOME/version.txt"
    chmod 600 "$RESOLVED_VISIONTEST_HOME/version.txt"
}

# ---------- download APKs ----------

download_apks() {
    info "Downloading Android automation APKs..."

    download_and_verify \
        "https://github.com/$REPO/releases/download/$LATEST_TAG/automation-server.apk" \
        "https://github.com/$REPO/releases/download/$LATEST_TAG/automation-server.apk.sha256" \
        "$RESOLVED_VISIONTEST_HOME/automation-server.apk" \
        "automation-server.apk"

    download_and_verify \
        "https://github.com/$REPO/releases/download/$LATEST_TAG/automation-server-test.apk" \
        "https://github.com/$REPO/releases/download/$LATEST_TAG/automation-server-test.apk.sha256" \
        "$RESOLVED_VISIONTEST_HOME/automation-server-test.apk" \
        "automation-server-test.apk"

    ok "APKs installed to $RESOLVED_VISIONTEST_HOME/"
}

# ---------- download iOS bundle (macOS arm64 only) ----------

download_ios_bundle() {
    if [ "$PLATFORM" != "macOS" ]; then
        info "Skipping iOS automation bundle (macOS only)"
        return
    fi

    if [ "$ARCH" != "arm64" ]; then
        info "Skipping iOS automation bundle (pre-built bundle is arm64 only)"
        info "For iOS automation on Intel Mac, build from source: clone the repo and use Xcode"
        return
    fi

    info "Downloading iOS automation bundle..."

    download_and_verify \
        "https://github.com/$REPO/releases/download/$LATEST_TAG/ios-automation-server.tar.gz" \
        "https://github.com/$REPO/releases/download/$LATEST_TAG/ios-automation-server.tar.gz.sha256" \
        "$RESOLVED_VISIONTEST_HOME/ios-automation-server.tar.gz" \
        "ios-automation-server.tar.gz"

    # Validate archive entries: reject absolute paths, parent traversal, and symlinks
    # Done BEFORE removing the existing bundle to avoid data loss on failure
    IOS_ARCHIVE="$RESOLVED_VISIONTEST_HOME/ios-automation-server.tar.gz"
    if tar -tzf "$IOS_ARCHIVE" | grep -qE '(^/|/\.\.(/|$)|^\.\./|^\.\.$)'; then
        error "iOS bundle archive contains unsafe paths (absolute or parent traversal)"
        rm -f "$IOS_ARCHIVE"
        exit 1
    fi
    if tar -tvzf "$IOS_ARCHIVE" | grep -qE '^l'; then
        error "iOS bundle archive contains symbolic links"
        rm -f "$IOS_ARCHIVE"
        exit 1
    fi

    # Extract into a temp directory, then atomically replace the old bundle
    # This avoids deleting a working bundle if extraction fails
    IOS_TMP_DIR="$RESOLVED_VISIONTEST_HOME/ios-automation-server.tmp"
    rm -rf "$IOS_TMP_DIR"
    mkdir -p "$IOS_TMP_DIR"
    chmod 700 "$IOS_TMP_DIR"

    if ! tar -xzf "$IOS_ARCHIVE" --no-same-owner -C "$IOS_TMP_DIR"; then
        error "Failed to extract iOS bundle archive"
        rm -rf "$IOS_TMP_DIR"
        rm -f "$IOS_ARCHIVE" "${IOS_ARCHIVE}.sha256"
        exit 1
    fi

    # Safe swap: backup old bundle, move new one in, then drop backup
    IOS_FINAL_DIR="$RESOLVED_VISIONTEST_HOME/ios-automation-server"
    IOS_BACKUP_DIR="${IOS_FINAL_DIR}.bak.$$"
    if [ -d "$IOS_FINAL_DIR" ]; then
        rm -rf "$IOS_BACKUP_DIR"
        if ! mv "$IOS_FINAL_DIR" "$IOS_BACKUP_DIR"; then
            error "Failed to create backup of existing iOS bundle"
            rm -rf "$IOS_TMP_DIR"
            rm -f "$IOS_ARCHIVE" "${IOS_ARCHIVE}.sha256"
            exit 1
        fi
    fi
    if ! mv "$IOS_TMP_DIR" "$IOS_FINAL_DIR"; then
        error "Failed to install new iOS bundle"
        rm -rf "$IOS_TMP_DIR"
        # Attempt to restore previous bundle if backup exists
        if [ -d "$IOS_BACKUP_DIR" ]; then
            if mv "$IOS_BACKUP_DIR" "$IOS_FINAL_DIR"; then
                info "Restored previous iOS bundle from backup"
            else
                error "Failed to restore previous iOS bundle from backup; manual intervention required"
            fi
        fi
        rm -f "$IOS_ARCHIVE" "${IOS_ARCHIVE}.sha256"
        exit 1
    fi
    rm -rf "$IOS_BACKUP_DIR"
    rm -f "$IOS_ARCHIVE" "${IOS_ARCHIVE}.sha256"

    ok "iOS bundle installed to $IOS_FINAL_DIR/"
}

# ---------- link the installed executable ----------

link_client() {
    mkdir -p "$BIN_DIR"
    if [ "$RESOLVED_VISIONTEST_HOME" -ef "$BIN_DIR" ]; then
        return
    fi
    chmod 755 "$BIN_DIR"
    local link_stage
    link_stage=$(mktemp -d "$BIN_DIR/.visiontest.XXXXXX")
    ln -s "$RESOLVED_VISIONTEST_HOME/visiontest" "$link_stage/visiontest"
    mv -f "$link_stage/visiontest" "$BIN_DIR/visiontest"
    rmdir "$link_stage"
    ok "Linked executable at $BIN_DIR/visiontest"
}

# ---------- ensure PATH ----------

ensure_path() {
    case ":$PATH:" in
        *":$BIN_DIR:"*) return ;;
    esac

    warn "$BIN_DIR is not on your PATH"

    for rc in "$HOME/.bashrc" "$HOME/.zshrc"; do
        if [ -f "$rc" ]; then
            if ! grep -Fq "$BIN_DIR" "$rc" 2>/dev/null; then
                printf '\n# Added by VisionTest installer\nexport PATH="%s:$PATH"\n' "$BIN_DIR" >> "$rc"
                info "Updated $rc"
            fi
        fi
    done

    # Also create .zshrc if on macOS and it doesn't exist (zsh is default)
    if [ "$PLATFORM" = "macOS" ] && [ ! -f "$HOME/.zshrc" ]; then
        printf '# Added by VisionTest installer\nexport PATH="%s:$PATH"\n' "$BIN_DIR" >> "$HOME/.zshrc"
        info "Created $HOME/.zshrc"
    fi

    export PATH="$BIN_DIR:$PATH"
}

# ---------- main ----------

main() {
    echo ""
    printf '  \033[1mVisionTest MCP Server Installer\033[0m\n'
    echo ""

    detect_platform
    check_java

    if [ -n "$LOCAL_JAR" ]; then
        LATEST_TAG="local-dev"
    else
        fetch_latest_version
    fi
    install_pair
    if [ -z "$LOCAL_JAR" ]; then
        download_apks
        download_ios_bundle
    fi

    link_client
    ensure_path

    echo ""
    ok "VisionTest $LATEST_TAG installed successfully!"
    echo ""
    echo "  Installed:"
    echo "    CLI:  $BIN_DIR/visiontest"
    echo "    JAR:  $RESOLVED_VISIONTEST_HOME/visiontest.jar"
    if [ -z "$LOCAL_JAR" ]; then
        echo "    APKs: $RESOLVED_VISIONTEST_HOME/automation-server.apk"
        echo "          $RESOLVED_VISIONTEST_HOME/automation-server-test.apk"
        if [ "$PLATFORM" = "macOS" ] && [ "$ARCH" = "arm64" ]; then
            echo "    iOS:  $RESOLVED_VISIONTEST_HOME/ios-automation-server/"
        elif [ "$PLATFORM" = "macOS" ]; then
            echo "    iOS:  (not installed — pre-built bundle is arm64 only; build from source)"
        else
            echo "    iOS:  (not installed — macOS only)"
        fi
    fi
    echo ""
    echo "  Run the MCP server:"
    echo "    visiontest"
    echo ""
    echo "  For Claude Code, add with:"
    echo "    claude mcp add visiontest -- visiontest"
    echo ""
    echo "  CLI usage (in any project):"
    echo "    visiontest --help"
    echo ""
    echo "  Set up AI agent instructions in a project:"
    echo "    visiontest init --agent claude,opencode,codex"
    echo ""
    echo "  To update later, re-run this script."
    echo ""
}

main
