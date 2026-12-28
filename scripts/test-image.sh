#!/usr/bin/env bash
# Exercise the packaged entrypoint with no host ports or external network.
set -euo pipefail
image=${1:-plainroute:local}
case "$(uname -s)" in MINGW*|MSYS*) export MSYS_NO_PATHCONV=1 ;; esac
id=$(docker run --network none -d "$image")
cleanup() {
    docker logs --tail 12 "$id"
    docker rm -f "$id" >/dev/null
}
trap cleanup EXIT
probe() {
    docker exec "$id" bash -ec 'exec 3<>/dev/tcp/127.0.0.1/8080
      printf "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n" >&3
      cat <&3' | tr -d '\r' | grep -q "^HTTP/1.1 $1 "
}
docker exec "$id" plainroute check
test "$(docker exec "$id" id -u)" = 10001
probe 200
configure() {
    printf 'listen 0.0.0.0:8080\n%s\n' "$1" | docker exec --user 0 -i "$id" sh -ec 'cat >/etc/plainroute/plainroute.conf'
}
configure 'invalid'
if docker exec "$id" plainroute reload; then exit 1; fi
probe 200
configure 'route * /new -> static /srv/plainroute'
docker exec "$id" plainroute reload
probe 404
docker stop -t 40 "$id" >/dev/null
test "$(docker inspect -f '{{.State.ExitCode}}' "$id")" = 0
