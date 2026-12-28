#!/usr/bin/env bash
# For a disposable CI VM with systemd. Refuse to replace any installed instance.
set -euo pipefail
binary=${1:?pass the release binary}
unit=/etc/systemd/system/plainroute.service
for path in "$unit" /usr/local/bin/plainroute /etc/plainroute /srv/plainroute; do
    if [[ -e "$path" || -L "$path" ]]; then echo "Already installed at $path" >&2; exit 1; fi
done
sudo install -m755 "$binary" /usr/local/bin/plainroute
sudo install -D -m644 deploy/plainroute.conf /etc/plainroute/plainroute.conf
sudo install -D -m644 public/index.html /srv/plainroute/index.html
sudo install -m644 deploy/plainroute.service "$unit"
sudo systemd-analyze verify "$unit"
sudo systemctl daemon-reload
trap 'sudo systemctl stop plainroute; sudo journalctl -u plainroute -n 25 --no-pager' EXIT
sudo systemctl start plainroute
curl -fsS --retry 8 --retry-connrefused --retry-delay 1 http://127.0.0.1:8080/ | cmp - public/index.html
pid=$(systemctl show -p MainPID --value plainroute)
sudo sed -i 's| / ->| /new ->|' /etc/plainroute/plainroute.conf
sudo systemctl reload plainroute
test "$(systemctl show -p MainPID --value plainroute)" = "$pid"
test "$(curl -sS -o /dev/null -w '%{http_code}' http://127.0.0.1:8080/)" = 404
curl -fsS http://127.0.0.1:8080/new/ | cmp - public/index.html
sudo systemctl stop plainroute
test "$(systemctl show -p Result --value plainroute)" = success
test "$(systemctl show -p ExecMainStatus --value plainroute)" = 0
