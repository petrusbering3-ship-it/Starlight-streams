#!/usr/bin/env bash
# Starlight Streams - removes the power agent from a Linux gaming PC (Sunshine is left alone).
if [ "$(id -u)" -ne 0 ]; then
    exec sudo bash "$0" "$@"
fi

systemctl disable --now starlight-power-agent starlight-power-agent-update.timer starlight-wol 2>/dev/null
rm -f /etc/systemd/system/starlight-power-agent.service \
    /etc/systemd/system/starlight-power-agent-update.service \
    /etc/systemd/system/starlight-power-agent-update.timer \
    /etc/systemd/system/starlight-wol.service \
    /etc/starlight-power-agent.env
systemctl daemon-reload
rm -rf /opt/starlight-power-agent /var/lib/starlight
echo "The Starlight power agent is removed."
