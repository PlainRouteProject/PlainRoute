#!/bin/sh
# Run from the repository root. No ports are published.
set -eu
image=${IMAGE:-plainroute:local}
trials=${TRIALS:-3}
duration=${DURATION:-15}
clients=${CLIENTS:-24}
dir=target/bench-$(date +%Y%m%d-%H%M%S)-$$
mkdir -p "$dir"
case "$(uname -s)" in
  MINGW*|MSYS*) root=$(pwd -W); export MSYS_NO_PATHCONV=1 ;;
  *) root=$(pwd) ;;
esac
out="$root/$dir"
echo "Results in $dir"
docker run --rm --network none -v "$root/benchmarks:/src:ro" -v "$out:/out" \
    -v plainroute-go-cache:/cache -e GOCACHE=/cache \
    -w /src -e CGO_ENABLED=0 golang:1.26 go build -o /out/measure measure.go
proxy=
cleanup() {
    if [ -n "$proxy" ]; then docker rm -f "$proxy" >/dev/null; proxy=; fi
}
trap cleanup EXIT
trap 'exit 1' INT TERM
run_proxy() {
    label=$1
    shift
    proxy=$(docker run --network none -d -v "$root/benchmarks:/bench:ro" "$@")
    sleep 2
    if ! docker run --rm --network "container:$proxy" --pid "container:$proxy" \
        -e HTTP_PID=1 -e RUN="$label" -v "$out:/out" \
        --entrypoint /out/measure golang:1.26 \
        "http,$clients,3,$duration,$label"; then
        docker logs --tail 10 "$proxy" >&2
        exit 1
    fi
    cleanup
}
i=1
while [ "$i" -le "$trials" ]; do
    run_proxy "plainroute-$i" --entrypoint /bin/sh "$image" -ec 'exec plainroute run /bench/plainroute.conf >/dev/null'
    run_proxy "nginx-$i" --entrypoint /bin/sh nginx:1.27-alpine -ec 'exec nginx -c /bench/nginx.conf -g "daemon off;" >/dev/null'
    run_proxy "caddy-$i" --entrypoint /bin/sh caddy:2.11.9-alpine -ec 'exec caddy run --config /bench/Caddyfile >/dev/null'
    run_proxy "traefik-$i" --entrypoint /bin/sh traefik:v3.6 -ec 'exec traefik --entrypoints.web.address=127.0.0.1:19872 --providers.file.filename=/bench/traefik.yml --accesslog=true >/dev/null'
    i=$((i + 1))
done
