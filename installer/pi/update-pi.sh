#!/usr/bin/env bash
# Starlight Streams - updates the server on the Raspberry Pi to the latest release.
# Runs every 5 minutes (--auto: only when there is a new version and nobody is streaming) and from
# the Update button. --register only sets up that timer (the server does this when it starts).
set -e
if [ "$(id -u)" -ne 0 ]; then
    exec sudo bash "$0" "$@"
fi

REPOSITORY=petrusbering3-ship-it/Starlight-streams
DEST=/opt/starlight-streams

# The exit node (and its page on port 8090) was removed again: clean it up on pis that had it
if [ -f /etc/systemd/system/starlight-exitnode.service ] || [ -f /etc/sysctl.d/99-ts.conf ]; then
    systemctl disable --now starlight-exitnode >/dev/null 2>&1 || true
    rm -f /etc/systemd/system/starlight-exitnode.service "$DEST/exitnode-panel.py" /etc/sysctl.d/99-ts.conf
    systemctl daemon-reload
    tailscale set --advertise-exit-node=false >/dev/null 2>&1 || true
    # Only re-applies the remaining sysctl files; the cable trick (NetworkManager) is not touched
    sysctl --system >/dev/null 2>&1 || true
fi

# Free speed, checked every run (cheap, changes nothing when already set):
# - big network buffers: at high bitrates a single video frame is bigger than Linux' default
#   (~200 KB), packets were dropped and the picture glitched
# - no Wi-Fi power saving: it makes the Wi-Fi doze, which shows as lag spikes in the stream
tune_network() {
    local want="net.core.rmem_max = 16777216
net.core.wmem_max = 16777216
net.core.netdev_max_backlog = 5000"
    if [ "$(cat /etc/sysctl.d/90-starlight.conf 2>/dev/null)" != "$want" ]; then
        echo "$want" > /etc/sysctl.d/90-starlight.conf
        sysctl -p /etc/sysctl.d/90-starlight.conf >/dev/null 2>&1 || true
    fi
    if command -v iw >/dev/null && iw dev wlan0 get power_save 2>/dev/null | grep -q "on"; then
        iw dev wlan0 set power_save off 2>/dev/null || true
    fi
    if command -v nmcli >/dev/null; then
        local wifi
        wifi="$(nmcli -t -f NAME,DEVICE connection show --active 2>/dev/null | awk -F: '$2 == "wlan0" { print $1; exit }')"
        if [ -n "$wifi" ] && ! nmcli -g 802-11-wireless.powersave connection show "$wifi" 2>/dev/null | grep -qE "^2|disable"; then
            # also after restarts (applies the next time the Wi-Fi connects; iw above did it for now)
            nmcli connection modify "$wifi" 802-11-wireless.powersave 2 >/dev/null 2>&1 || true
        fi
    fi
}
tune_network

if [ "$1" = "--register" ]; then
    cat > /etc/systemd/system/starlight-streams-update.service <<UNIT
[Unit]
Description=Starlight Streams auto update
After=network-online.target
Wants=network-online.target

[Service]
Type=oneshot
ExecStart=$DEST/update-pi.sh --auto
UNIT
    cat > /etc/systemd/system/starlight-streams-update.timer <<UNIT
[Unit]
Description=Starlight Streams auto update, checks every 5 minutes

[Timer]
OnBootSec=2min
OnUnitActiveSec=5min

[Install]
WantedBy=timers.target
UNIT
    systemctl daemon-reload
    systemctl enable starlight-streams-update.timer >/dev/null 2>&1
    systemctl restart starlight-streams-update.timer
    exit 0
fi

LATEST=$(curl -fsSL "https://api.github.com/repos/$REPOSITORY/releases/latest" \
    | python3 -c 'import json, sys; print(json.load(sys.stdin)["tag_name"])')
INSTALLED=$(cat "$DEST/version.txt" 2>/dev/null || true)
# Never in the middle of a stream (streams.txt is written every minute by the server while streaming)
if [ "$1" = "--auto" ] && [ -n "$(find "$DEST/streams.txt" -mmin -3 2>/dev/null)" ] \
    && [ "$(cat "$DEST/streams.txt")" -gt 0 ]; then
    echo "Nogen streamer lige nu. Opdaterer, når streamen er slut."
    exit 0
fi
if [ "$1" = "--auto" ] && [ "$LATEST" = "$INSTALLED" ]; then
    echo "Starlight Streams er allerede opdateret ($INSTALLED)."
    exit 0
fi
echo "Opdaterer til $LATEST (installeret: $INSTALLED) ..."

# Download first, so the server keeps running if the download fails
TMP=$(mktemp -d)
curl -fsSL -o "$TMP/pi.tar.gz" "https://github.com/$REPOSITORY/releases/latest/download/Starlight-Streams-Pi.tar.gz"
tar -xzf "$TMP/pi.tar.gz" -C "$TMP"
NEW="$TMP/Starlight-Streams-Pi"

# Always start the server again, also when the update failed. server/ (config and data) is kept
trap 'systemctl start starlight-streams; rm -rf "$TMP"' EXIT
systemctl stop starlight-streams
cp "$NEW/web-server" "$DEST/"
rm -rf "$DEST/static"
cp -r "$NEW/static" "$DEST/"
cp "$NEW/update-pi.sh" "$NEW/uninstall-pi.sh" "$DEST/"
chmod +x "$DEST/web-server" "$DEST/update-pi.sh" "$DEST/uninstall-pi.sh"
echo "Opdateret til $LATEST."
