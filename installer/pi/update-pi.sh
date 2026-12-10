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

# The Pi's network cable may go straight to the gaming PC, or to a switch or the router:
# - something gives the Pi an address (a router, or a switch with the router on it): an ordinary
#   home network connection (starlight-lan), the pc is found on it
# - nothing answers (the PC straight on the cable, or a switch with only the Pi and the PC): the
#   cable trick, the Pi gives the PC an address (starlight-pc)
# Never the cable trick when something answers: handing out addresses on a home network breaks it.
# Only on Pis set up with the cable trick; checked every run (changes nothing when already set).
smart_cable() {
    command -v nmcli >/dev/null || return 0
    nmcli -t -f NAME connection show 2>/dev/null | grep -qx starlight-pc || return 0

    if ! nmcli -t -f NAME connection show 2>/dev/null | grep -qx starlight-lan; then
        nmcli connection add type ethernet ifname eth0 con-name starlight-lan \
            ipv4.method auto ipv4.dhcp-timeout 30 ipv4.may-fail no ipv6.method auto \
            connection.autoconnect yes connection.autoconnect-priority 200 >/dev/null 2>&1 || return 0
    fi
    # The cable trick only from the watcher below, after nothing answered
    if [ "$(nmcli -g connection.autoconnect connection show starlight-pc 2>/dev/null)" != "no" ]; then
        nmcli connection modify starlight-pc connection.autoconnect no >/dev/null 2>&1 || true
    fi
    # Once: the cable trick may be on from before while the cable now goes to a switch or the router.
    # Asked again (up to 30 s without network on the cable), never during a stream
    if [ ! -f "$DEST/cable-checked" ] \
        && ! { [ -n "$(find "$DEST/streams.txt" -mmin -3 2>/dev/null)" ] && [ "$(cat "$DEST/streams.txt")" -gt 0 ]; }; then
        if nmcli -t -f NAME,DEVICE connection show --active 2>/dev/null | grep -qx "starlight-pc:eth0"; then
            nmcli --wait 40 connection up starlight-lan >/dev/null 2>&1 \
                || nmcli connection up starlight-pc >/dev/null 2>&1 || true
        fi
        touch "$DEST/cable-checked"
    fi

    local watcher='#!/usr/bin/env bash
# Starlight Streams: the cable trick only when nothing on the network cable gives the Pi an
# address (see smart_cable in update-pi.sh). Looks every 5 s.
waited=0
while sleep 5; do
    if [ "$(cat /sys/class/net/eth0/carrier 2>/dev/null)" = 1 ] \
        && [ "$(nmcli -g GENERAL.STATE device show eth0 2>/dev/null | cut -d" " -f1)" != 100 ]; then
        waited=$((waited + 5))
        if [ "$waited" -ge 20 ]; then
            # Asked once more (up to 30 s): a router or switch to the router answers
            if ! nmcli --wait 40 connection up starlight-lan >/dev/null 2>&1; then
                nmcli connection up starlight-pc >/dev/null 2>&1
            fi
            waited=0
        fi
    else
        waited=0
    fi
done'
    if [ "$(cat "$DEST/cable-watch.sh" 2>/dev/null)" != "$watcher" ]; then
        echo "$watcher" > "$DEST/cable-watch.sh"
        chmod +x "$DEST/cable-watch.sh"
        cat > /etc/systemd/system/starlight-cable.service <<UNIT
[Unit]
Description=Starlight Streams: the cable trick only when the cable goes to the gaming PC
After=NetworkManager.service

[Service]
ExecStart=$DEST/cable-watch.sh
Restart=always

[Install]
WantedBy=multi-user.target
UNIT
        systemctl daemon-reload
        systemctl enable starlight-cable.service >/dev/null 2>&1 || true
        systemctl restart starlight-cable.service >/dev/null 2>&1 || true
    fi
}
smart_cable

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
