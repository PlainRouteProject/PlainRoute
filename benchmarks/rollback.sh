#!/bin/sh
# Exercise old -> candidate -> old on one isolated loopback socket. No host ports.
set -eu
old=${PREVIOUS:-miladsade96/plainroute:v0.2.1}
new=${IMAGE:-plainroute:local}
case "$(uname -s)" in MINGW*|MSYS*) export MSYS_NO_PATHCONV=1 ;; esac
lab=$(docker run --network none -d --rm python:3.13-slim sleep 240)
id=
cleanup() {
    if [ -n "$id" ]; then docker rm -f "$id" >/dev/null || true; fi
    docker rm -f "$lab" >/dev/null || true
}
trap cleanup EXIT
trap 'exit 1' INT TERM
check() {
    image=$1
    generation=$2
    id=$(docker run --network "container:$lab" -d --entrypoint /bin/sh "$image" -ec '
        printf "listen 127.0.0.1:8080\n%s\nroute * / -> static /srv/plainroute\n" "$1" > /tmp/rollback.conf
        plainroute check /tmp/rollback.conf
        exec plainroute run /tmp/rollback.conf
    ' sh "$generation")
    docker exec -i "$lab" python - "$generation" <<'PY'
import http.client
import sys
import time
for _ in range(50):
    try:
        conn = http.client.HTTPConnection("127.0.0.1", 8080, timeout=3)
        conn.request("GET", "/")
        response = conn.getresponse()
        assert response.status == 200 and b"plainroute" in response.read().lower()
        assert bool(response.getheader("X-Request-ID")) == bool(sys.argv[1])
        conn.close()
        break
    except ConnectionRefusedError:
        time.sleep(.1)
else:
    raise RuntimeError("proxy failed to start")
PY
    docker stop -t 35 "$id" >/dev/null
    test "$(docker inspect -f '{{.State.ExitCode}}' "$id")" = 0
    docker rm "$id" >/dev/null
    id=
    echo "$image passed"
}
check "$old" ""
check "$new" "request_id on"
check "$old" ""
