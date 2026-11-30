#!/usr/bin/env bash
# Starlight Streams - power agent for a gaming PC that runs Linux.
# Works on every distro with systemd: Ubuntu, Debian, Kali, Mint, Pop!_OS, Arch, Manjaro, EndeavourOS,
# Fedora, openSUSE, ... The program is a static build, so the same file runs everywhere.
# Run from the unpacked folder:  sudo bash install.sh
set -e
if [ "$(id -u)" -ne 0 ]; then
    exec sudo bash "$0" "$@"
fi

SRC="$(cd "$(dirname "$0")" && pwd)"
DEST=/opt/starlight-power-agent
PORT=47900
trap 'echo; echo "Something went wrong (line $LINENO). Send a screenshot of this message."' ERR

echo
echo "=== Starlight Streams - Linux gaming PC ==="
echo

if ! command -v systemctl >/dev/null || [ ! -d /run/systemd/system ]; then
    echo "This needs a Linux with systemd (almost every desktop distro has it)."
    exit 1
fi

# -- Which distro (for its package manager and the Sunshine tip)
. /etc/os-release 2>/dev/null || true
FAMILY="$ID $ID_LIKE"
install_packages() {
    if command -v apt-get >/dev/null; then
        apt-get update -qq || true
        DEBIAN_FRONTEND=noninteractive apt-get install -y -qq "$@"
    elif command -v pacman >/dev/null; then
        pacman -S --needed --noconfirm "$@"
    elif command -v dnf >/dev/null; then
        dnf install -y -q "$@"
    elif command -v zypper >/dev/null; then
        zypper -n -q install "$@"
    else
        echo "Install these yourself if they're missing: $*"
    fi
}
echo "Distro: ${PRETTY_NAME:-unknown}"
missing=()
command -v ethtool >/dev/null || missing+=(ethtool)
command -v curl >/dev/null || missing+=(curl)
command -v python3 >/dev/null || missing+=(python3)
if [ ${#missing[@]} -gt 0 ]; then
    echo "Installing: ${missing[*]}"
    install_packages "${missing[@]}"
fi

# -- Questions
TOKEN=""
until [[ "$TOKEN" =~ ^[A-Za-z0-9]+$ ]]; do
    read -r -p "Power password (letters a-z and numbers only, the same one as on the Raspberry Pi): " TOKEN
done

# -- The program
ARCH="$(uname -m)"
case "$ARCH" in
    x86_64|amd64) ARCH=x86_64 ;;
    aarch64|arm64) ARCH=aarch64 ;;
    *) echo "Unsupported processor: $ARCH (x86_64 and ARM64 are supported)"; exit 1 ;;
esac
if [ ! -f "$SRC/starlight-power-agent" ]; then
    echo "starlight-power-agent is missing next to this script."
    exit 1
fi
echo "Installing in $DEST ..."
systemctl stop starlight-power-agent 2>/dev/null || true
mkdir -p "$DEST" /var/lib/starlight
cp "$SRC/starlight-power-agent" "$SRC/update.sh" "$SRC/uninstall.sh" "$DEST/"
chmod +x "$DEST/starlight-power-agent" "$DEST/update.sh" "$DEST/uninstall.sh"
echo "$ARCH" > "$DEST/arch.txt"

# The password only readable by root
umask 077
echo "STARLIGHT_TOKEN=$TOKEN" > /etc/starlight-power-agent.env
umask 022

cat > /etc/systemd/system/starlight-power-agent.service <<UNIT
[Unit]
Description=Starlight Streams power agent
After=network-online.target
Wants=network-online.target

[Service]
EnvironmentFile=/etc/starlight-power-agent.env
ExecStart=$DEST/starlight-power-agent --token \${STARLIGHT_TOKEN} --port $PORT
WorkingDirectory=$DEST
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
UNIT

# -- Auto update every 5 minutes (and the Update button in Starlight)
cat > /etc/systemd/system/starlight-power-agent-update.service <<UNIT
[Unit]
Description=Starlight Streams power agent update
After=network-online.target
Wants=network-online.target

[Service]
Type=oneshot
ExecStart=$DEST/update.sh
UNIT
cat > /etc/systemd/system/starlight-power-agent-update.timer <<UNIT
[Unit]
Description=Starlight Streams power agent update, checks every 5 minutes

[Timer]
OnBootSec=2min
OnUnitActiveSec=5min

[Install]
WantedBy=timers.target
UNIT

# -- Wake-on-LAN on the network cable (set again at every start: many drivers forget it)
WIRED=""
DEFAULT_DEV="$(ip route show default 2>/dev/null | awk '{for (i = 1; i < NF; i++) if ($i == "dev") { print $(i + 1); exit }}')"
for dev in $DEFAULT_DEV $(ls /sys/class/net); do
    if [ -e "/sys/class/net/$dev/device" ] && [ ! -e "/sys/class/net/$dev/wireless" ] && [ "$(cat /sys/class/net/$dev/type 2>/dev/null)" = "1" ]; then
        WIRED="$dev"
        break
    fi
done
ETHTOOL="$(command -v ethtool || true)"
if [ -n "$WIRED" ] && [ -n "$ETHTOOL" ]; then
    cat > /etc/systemd/system/starlight-wol.service <<UNIT
[Unit]
Description=Starlight Streams: Wake-on-LAN on $WIRED
After=network.target

[Service]
Type=oneshot
ExecStart=$ETHTOOL -s $WIRED wol g

[Install]
WantedBy=multi-user.target
UNIT
    # NetworkManager can switch it off again: tell it too
    if command -v nmcli >/dev/null; then
        CONNECTION="$(nmcli -t -f NAME,DEVICE connection show --active 2>/dev/null | awk -F: -v dev="$WIRED" '$2 == dev { print $1; exit }')"
        [ -n "$CONNECTION" ] && nmcli connection modify "$CONNECTION" 802-3-ethernet.wake-on-lan magic >/dev/null 2>&1 || true
    fi
    echo "Wake-on-LAN: on for $WIRED"
else
    echo "No network cable found: turning the PC on from far away (Wake-on-LAN) needs a cable."
fi

# -- Firewall (only if one is running)
if command -v ufw >/dev/null && ufw status 2>/dev/null | grep -q "Status: active"; then
    ufw allow "$PORT/tcp" >/dev/null
elif command -v firewall-cmd >/dev/null && firewall-cmd --state >/dev/null 2>&1; then
    firewall-cmd --permanent --add-port="$PORT/tcp" >/dev/null && firewall-cmd --reload >/dev/null
fi

systemctl daemon-reload
systemctl enable --now starlight-power-agent >/dev/null
systemctl enable --now starlight-power-agent-update.timer >/dev/null
[ -f /etc/systemd/system/starlight-wol.service ] && systemctl enable --now starlight-wol >/dev/null || true

# -- Sunshine (streams the screen); not installed by this script, it differs per distro
if ! command -v sunshine >/dev/null && ! (command -v flatpak >/dev/null && flatpak info dev.lizardbyte.app.Sunshine >/dev/null 2>&1); then
    echo
    echo "Sunshine is not installed yet. It streams the screen; install it like this:"
    case "$FAMILY" in
        *arch*) echo "  Arch / Manjaro / EndeavourOS:  yay -S sunshine   (from the AUR)" ;;
        *fedora*|*rhel*) echo "  Fedora:  sudo dnf copr enable lizardbyte/stable && sudo dnf install Sunshine" ;;
        *debian*|*ubuntu*|*kali*) echo "  Ubuntu / Debian / Kali / Mint:  the .deb for your version from https://github.com/LizardByte/Sunshine/releases/latest" ;;
        *) echo "  Any distro:  flatpak install flathub dev.lizardbyte.app.Sunshine" ;;
    esac
    echo "  Then open https://localhost:47990 and make a Sunshine user name and password."
fi

IP=""
[ -n "$WIRED" ] && IP="$(ip -4 -o addr show dev "$WIRED" 2>/dev/null | awk '{print $4}' | cut -d/ -f1 | head -n1)"
[ -z "$IP" ] && IP="$(hostname -I 2>/dev/null | awk '{print $1}')"

echo
echo "=== Done! ==="
echo "1. In Starlight Streams press 'Add PC' and type this address: $IP"
echo "2. Press the PC to pair it, and type the PIN under 'PIN' on https://localhost:47990"
echo "3. Turn on 'Wake on LAN' in the BIOS and turn off 'ErP' / 'Deep Sleep', so the PC can be turned on again."
echo "The power agent updates itself. Remove it again with: sudo $DEST/uninstall.sh"
