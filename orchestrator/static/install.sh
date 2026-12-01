#!/bin/bash
set -euo pipefail

# cocompute host installer
# Usage: curl -sSf https://host/static/install.sh | COCOMPUTE_URL=https://host bash -s -- --token TOKEN

TOKEN=""
BASE_URL="${COCOMPUTE_URL:-}"
OLLAMA_URL=""
OLLAMA_PORT=""
# Serve an OpenAI-compatible server (llama.cpp, vLLM, LM Studio, Radiance, ...) instead of Ollama.
BACKEND=""
OPENAI_URL=""
OPENAI_API_KEY="${COCOMPUTE_OPENAI_API_KEY:-}"
INSTALL_DIR="$HOME/.cocompute"
AUTO_UPDATE="${COCOMPUTE_AUTO_UPDATE:-true}"

while [[ $# -gt 0 ]]; do
    case $1 in
        --token) TOKEN="$2"; shift 2 ;;
        --ollama-url) OLLAMA_URL="$2"; shift 2 ;;
        --ollama-port) OLLAMA_PORT="$2"; shift 2 ;;
        --backend) BACKEND="$2"; shift 2 ;;
        --openai-url) OPENAI_URL="$2"; shift 2 ;;
        --openai-api-key) OPENAI_API_KEY="$2"; shift 2 ;;
        --no-auto-update) AUTO_UPDATE="false"; shift ;;
        *) echo "Unknown option: $1"; exit 1 ;;
    esac
done

if [ -z "$TOKEN" ]; then
    echo "Usage: curl -sSf <url>/install.sh | bash -s -- --token TOKEN"
    exit 1
fi

# --openai-url implies the OpenAI-compatible backend.
if [ -z "$BACKEND" ] && [ -n "$OPENAI_URL" ]; then
    BACKEND="openai"
fi
case "$BACKEND" in
    ""|ollama) ;;
    openai)
        if [ -z "$OPENAI_URL" ]; then
            echo "Error: --backend openai needs --openai-url (e.g. http://localhost:8080/v1)"
            exit 1
        fi
        ;;
    *) echo "Error: unknown backend '$BACKEND' (use ollama or openai)"; exit 1 ;;
esac

if [ -z "$BASE_URL" ]; then
    echo "Error: BASE_URL not set. Fetch this script from the orchestrator: curl -sSf <url>/install.sh"
    exit 1
fi

# Detect platform. Normalize OS name (uname returns "darwin" on macOS, but our
# release artifacts and orchestrator route use "macos") and arch name.
ARCH=$(uname -m)
OS=$(uname -s | tr '[:upper:]' '[:lower:]')
case "$ARCH" in
    x86_64)        ARCH_NAME="x86_64" ;;
    aarch64|arm64) ARCH_NAME="arm64" ;;
    *)             echo "Unsupported architecture: $ARCH"; exit 1 ;;
esac
case "$OS" in
    darwin) OS_NAME="macos" ;;
    linux)  OS_NAME="linux" ;;
    *)      echo "Unsupported OS: $OS"; exit 1 ;;
esac
PLATFORM="${OS_NAME}-${ARCH_NAME}"

# Fetch orchestrator endpoint ID
echo "Fetching orchestrator info from $BASE_URL..."
NODE_INFO=$(curl -sSf "$BASE_URL/v1/node-info")
ORCHESTRATOR=$(echo "$NODE_INFO" | grep -o '"endpoint_id":"[^"]*"' | cut -d'"' -f4)
if [ -z "$ORCHESTRATOR" ]; then
    echo "Error: could not fetch orchestrator endpoint ID"
    exit 1
fi

install_systemd() {
    local SERVICE_DIR="$HOME/.config/systemd/user"
    mkdir -p "$SERVICE_DIR"

    cat > "$SERVICE_DIR/cocompute-host.service" <<SERVICEEOF
[Unit]
Description=cocompute host
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=$INSTALL_DIR/cocompute-host --orchestrator-url $BASE_URL --setup-token $TOKEN$EXTRA_ARGS
Restart=always
RestartSec=5
Environment=RUST_LOG=info
EnvironmentFile=-$INSTALL_DIR/backend.env

[Install]
WantedBy=default.target
SERVICEEOF

    systemctl --user daemon-reload
    systemctl --user enable --now cocompute-host.service

    # Enable lingering so the service keeps running after logout.
    if ! loginctl show-user "$USER" 2>/dev/null | grep -q "Linger=yes"; then
        echo "Enabling user lingering (requires sudo) so the host stays online after logout..."
        if sudo loginctl enable-linger "$USER"; then
            echo "  Lingering enabled for $USER."
        else
            echo "  WARNING: could not enable lingering. Run manually: sudo loginctl enable-linger $USER"
        fi
    fi

    echo ""
    echo "Service installed and started."
    echo "  Status:  systemctl --user status cocompute-host"
    echo "  Logs:    journalctl --user -u cocompute-host -f"
    echo "  Stop:    systemctl --user stop cocompute-host"
    echo "  Restart: systemctl --user restart cocompute-host"
}

install_launchd() {
    local PLIST_DIR="$HOME/Library/LaunchAgents"
    local PLIST="$PLIST_DIR/ai.cocompute.host.plist"
    local LOG_DIR="$INSTALL_DIR/logs"
    mkdir -p "$PLIST_DIR" "$LOG_DIR"

    # Build plist args
    local PLIST_EXTRA=""
    [ -n "$OLLAMA_URL" ] && PLIST_EXTRA="$PLIST_EXTRA
        <string>--ollama-url</string>
        <string>$OLLAMA_URL</string>"
    [ -n "$OLLAMA_PORT" ] && PLIST_EXTRA="$PLIST_EXTRA
        <string>--ollama-port</string>
        <string>$OLLAMA_PORT</string>"
    [ "$BACKEND" = "openai" ] && PLIST_EXTRA="$PLIST_EXTRA
        <string>--backend</string>
        <string>openai</string>
        <string>--openai-url</string>
        <string>$OPENAI_URL</string>"
    [ "$AUTO_UPDATE" = "true" ] && PLIST_EXTRA="$PLIST_EXTRA
        <string>--auto-update</string>"

    # The backend key goes in the environment, not the argument list.
    local PLIST_ENV=""
    [ "$BACKEND" = "openai" ] && [ -n "$OPENAI_API_KEY" ] && PLIST_ENV="
        <key>COCOMPUTE_OPENAI_API_KEY</key>
        <string>$OPENAI_API_KEY</string>"

    # The plist can hold the backend key, so keep it private to this user.
    : > "$PLIST"
    chmod 600 "$PLIST"

    cat > "$PLIST" <<PLISTEOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>ai.cocompute.host</string>
    <key>ProgramArguments</key>
    <array>
        <string>$INSTALL_DIR/cocompute-host</string>
        <string>--orchestrator-url</string>
        <string>$BASE_URL</string>
        <string>--setup-token</string>
        <string>$TOKEN</string>$PLIST_EXTRA
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardOutPath</key>
    <string>$LOG_DIR/stdout.log</string>
    <key>StandardErrorPath</key>
    <string>$LOG_DIR/stderr.log</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>RUST_LOG</key>
        <string>info</string>$PLIST_ENV
    </dict>
</dict>
</plist>
PLISTEOF

    # Unload if already running
    launchctl bootout "gui/$(id -u)/ai.cocompute.host" 2>/dev/null || true

    launchctl bootstrap "gui/$(id -u)" "$PLIST"

    echo ""
    echo "Service installed and started."
    echo "  Status:  launchctl print gui/$(id -u)/ai.cocompute.host"
    echo "  Logs:    tail -f $LOG_DIR/stderr.log"
    echo "  Stop:    launchctl bootout gui/$(id -u)/ai.cocompute.host"
    echo "  Restart: launchctl kickstart -k gui/$(id -u)/ai.cocompute.host"
}

# Build extra args for ollama config
EXTRA_ARGS=""
[ -n "$OLLAMA_URL" ] && EXTRA_ARGS="$EXTRA_ARGS --ollama-url $OLLAMA_URL"
[ -n "$OLLAMA_PORT" ] && EXTRA_ARGS="$EXTRA_ARGS --ollama-port $OLLAMA_PORT"
[ "$BACKEND" = "openai" ] && EXTRA_ARGS="$EXTRA_ARGS --backend openai --openai-url $OPENAI_URL"
[ "$AUTO_UPDATE" = "true" ] && EXTRA_ARGS="$EXTRA_ARGS --auto-update"

# Main install flow
echo ""
echo "cocompute host installer"
echo "  Platform:      $PLATFORM"
echo "  Orchestrator:  $ORCHESTRATOR"
echo "  Install dir:   $INSTALL_DIR"
echo "  Auto-update:   $AUTO_UPDATE"
[ -n "$OLLAMA_URL" ] && echo "  Ollama URL:    $OLLAMA_URL"
[ -n "$OLLAMA_PORT" ] && echo "  Ollama port:   $OLLAMA_PORT"
[ "$BACKEND" = "openai" ] && echo "  Backend:       OpenAI-compatible server at $OPENAI_URL"
[ "$BACKEND" = "openai" ] && [ -n "$OPENAI_API_KEY" ] && echo "  Backend key:   set"
echo ""

mkdir -p "$INSTALL_DIR"

# Embedded minisign public key. The CI release pipeline signs each host binary
# with the matching secret key; install.sh verifies the signature here before
# executing the binary. This protects against a compromised cocompute.ai serving
# a backdoored binary to fresh installers.
#
# To rotate: regenerate a passwordless keypair (`minisign -G -W`), replace this
# string with the new public key, update MINISIGN_SECRET_KEY in GitHub Actions
# secrets, cut a new release. Old installs continue to work with their
# already-trusted binary.
MINISIGN_PUBKEY="RWTk079UqKo+d0iStb/kLX57UVEZtKTrcGxY1Ap2yF001IQVijA3hbxF"

echo "Downloading cocompute-host for $PLATFORM..."
# -L follows the redirect to GitHub Releases; orchestrator returns 302
curl -sSfL "$BASE_URL/v1/update/$PLATFORM" -o "$INSTALL_DIR/cocompute-host"
echo "  Downloaded binary to $INSTALL_DIR/cocompute-host"

# Fetch the matching minisign signature. If the .minisig is missing (e.g., release
# was cut without signing), the install fails here rather than running an unverified binary.
echo "Downloading signature..."
curl -sSfL "$BASE_URL/v1/update-sig/$PLATFORM.minisig" -o "$INSTALL_DIR/cocompute-host.minisig" || {
    echo "ERROR: signature download failed. Refusing to install an unsigned binary."
    rm -f "$INSTALL_DIR/cocompute-host"
    exit 1
}
echo "  Signature downloaded"

# Verify with minisign if installed; warn-and-continue with a clear message if not.
# Most users will have minisign via brew on macOS or apt on Linux.
if command -v minisign >/dev/null 2>&1; then
    echo "Verifying signature..."
    if ! minisign -V -P "$MINISIGN_PUBKEY" -m "$INSTALL_DIR/cocompute-host" -x "$INSTALL_DIR/cocompute-host.minisig"; then
        echo "ERROR: signature verification FAILED. The binary at $BASE_URL may be compromised."
        echo "       Do NOT run the downloaded binary. Report at security@cocompute.ai."
        rm -f "$INSTALL_DIR/cocompute-host" "$INSTALL_DIR/cocompute-host.minisig"
        exit 1
    fi
    echo "  Signature verified."
else
    echo "WARNING: minisign not installed; cannot verify the binary's signature."
    echo "         Install minisign and re-run for cryptographic protection:"
    echo "           macOS:  brew install minisign"
    echo "           Linux:  apt install minisign  OR  dnf install minisign"
    echo "         Continuing with UNVERIFIED binary in 5 seconds..."
    sleep 5
fi

chmod +x "$INSTALL_DIR/cocompute-host"

cat > "$INSTALL_DIR/config.toml" <<CONFEOF
orchestrator_url = "$BASE_URL"
setup_token = "$TOKEN"
CONFEOF
echo "  Config written to $INSTALL_DIR/config.toml"

# The backend key is read from the environment so it stays out of the process list.
if [ "$BACKEND" = "openai" ] && [ -n "$OPENAI_API_KEY" ]; then
    (umask 077 && printf 'COCOMPUTE_OPENAI_API_KEY=%s\n' "$OPENAI_API_KEY" > "$INSTALL_DIR/backend.env")
    echo "  Backend key written to $INSTALL_DIR/backend.env"
else
    rm -f "$INSTALL_DIR/backend.env"
fi

echo ""
if [ "$OS" = "linux" ]; then
    install_systemd
elif [ "$OS" = "darwin" ]; then
    install_launchd
else
    echo "Unknown OS ($OS). Skipping service install."
    echo "Run manually: $INSTALL_DIR/cocompute-host --orchestrator-url $BASE_URL --setup-token $TOKEN$EXTRA_ARGS"
fi
