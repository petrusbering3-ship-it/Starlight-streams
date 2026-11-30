#!/usr/bin/env bash
# Starlight Streams - updates the power agent on a Linux gaming PC to the latest release.
# Runs every 5 minutes (starlight-power-agent-update.timer) and from the Update button.
set -e
if [ "$(id -u)" -ne 0 ]; then
    exec sudo bash "$0" "$@"
fi

REPOSITORY=petrusbering3-ship-it/Starlight-streams
DEST=/opt/starlight-power-agent
ARCH="$(cat "$DEST/arch.txt" 2>/dev/null || uname -m)"
case "$ARCH" in
    x86_64|amd64) ARCH=x86_64 ;;
    aarch64|arm64) ARCH=aarch64 ;;
esac

LATEST=$(curl -fsSL "https://api.github.com/repos/$REPOSITORY/releases/latest" \
    | python3 -c 'import json, sys; print(json.load(sys.stdin)["tag_name"])')
INSTALLED=$(cat "$DEST/version.txt" 2>/dev/null || true)
if [ -z "$LATEST" ] || [ "$LATEST" = "$INSTALLED" ]; then
    echo "The power agent is up to date ($INSTALLED)."
    exit 0
fi
echo "Updating to $LATEST (installed: $INSTALLED) ..."

# Download first, so the agent keeps running if the download fails
TMP=$(mktemp -d)
trap 'systemctl start starlight-power-agent; rm -rf "$TMP"' EXIT
curl -fsSL -o "$TMP/pc.tar.gz" "https://github.com/$REPOSITORY/releases/latest/download/Starlight-Streams-PC-Linux-$ARCH.tar.gz"
tar -xzf "$TMP/pc.tar.gz" -C "$TMP"
NEW="$TMP/Starlight-Streams-PC-Linux-$ARCH"

systemctl stop starlight-power-agent
cp "$NEW/starlight-power-agent" "$NEW/update.sh" "$NEW/uninstall.sh" "$DEST/"
chmod +x "$DEST/starlight-power-agent" "$DEST/update.sh" "$DEST/uninstall.sh"
echo "Updated to $LATEST."
