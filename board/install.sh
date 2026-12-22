#!/bin/bash
# Runs on the board as root, started by scripts/install-on-board.sh.
#   install.sh             install or update; keeps settings and recordings
#   install.sh --uninstall removes the program; keeps settings and recordings
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"
[ "$(id -u)" = 0 ] || { echo "must run as root" >&2; exit 1; }
units=(coral-security-cam.service coral-security-cam-firewall.service)
opt=/opt/coral-security-cam
data=/var/lib/coral-security-cam

if [ "${1:-}" = --uninstall ]; then
  systemctl disable --now "${units[@]}" || true
  rm -f "${units[@]/#//etc/systemd/system/}" /usr/local/sbin/coral-cam-user
  rm -rf "$opt"
  systemctl daemon-reload
  echo "Removed. Settings and recordings are still in $data."
  exit 0
fi

id coral-cam >/dev/null 2>&1 ||
  useradd --system --user-group --home-dir "$data" --no-create-home --shell /usr/sbin/nologin coral-cam
install -d -o coral-cam -g coral-cam -m 700 "$data"
install -d -m 755 "$opt"
# install replaces files instead of writing into the running program
install -m 755 coral-security-cam libtensorflowlite_c.so "$opt/"
install -m 644 person.tflite "$opt/"
install -m 755 coral-cam-user /usr/local/sbin/
install -m 644 "${units[@]}" /etc/systemd/system/
systemctl daemon-reload

users="$(runuser -u coral-cam -- "$opt/coral-security-cam" count-users --data "$data")" ||
  { echo "The logins couldn't be read. Fix that, then run the installer again." >&2; exit 1; }
if [ "$users" = 0 ]; then
  read -rp "Name for logging in to the camera's website [admin]: " name
  /usr/local/sbin/coral-cam-user "${name:-admin}"
fi
systemctl enable "${units[@]}"
systemctl restart "${units[@]}"

echo "Waiting for the camera to start..."
for _ in $(seq 60); do
  if (exec 3<>/dev/tcp/127.0.0.1/8443) 2>/dev/null; then
    # the camera or detector would fail within a few seconds
    sleep 8
    if [ "$(systemctl show -p NRestarts --value coral-security-cam)" = 0 ] && systemctl is-active -q coral-security-cam; then
      echo "The camera is running and will start at boot. Open one of:"
      ip -4 -o addr show scope global up | awk '$2 ~ /^(wlan|usb)/ {split($4, a, "/"); print "  https://" a[1] ":8443"}'
      exit 0
    fi
    break
  fi
  sleep 1
done
echo "The camera didn't start properly. Its last messages:" >&2
journalctl -u coral-security-cam -n 15 --no-pager >&2
exit 1
