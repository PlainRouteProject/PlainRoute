#!/bin/sh
# Run from the repository root. No ports are published.
set -eu
image=${IMAGE:-plainroute:local}
trials=${TRIALS:-3}
duration=${DURATION:-30}
label_base=${LABEL:-plainroute}
case "$label_base" in *[!A-Za-z0-9._-]*) echo "invalid LABEL" >&2; exit 2;; esac
clients=${CLIENTS:-24}
dir=target/bench-$(date +%Y%m%d-%H%M%S)-$$
mkdir -p "$dir"
case "$(uname -s)" in
  MINGW*|MSYS*) root=$(pwd -W); export MSYS_NO_PATHCONV=1 ;;
  *) root=$(pwd) ;;
esac
out="$root/$dir"
echo "Results in $dir"
cp benchmarks/plainroute.conf "$dir/proxy.conf"
if [ -n "${WORKERS:-}" ]; then
    case "$WORKERS" in *[!0-9]*) echo "invalid WORKERS" >&2; exit 2;; esac
    printf '\nworkers %s\n' "$WORKERS" >> "$dir/proxy.conf"
fi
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
    proxy=$(docker run --network none -d -v "$out/proxy.conf:/bench/plainroute.conf:ro" "$@")
    sleep 2
    if ! docker run --rm --network "container:$proxy" --pid "container:$proxy" \
        -e GOMAXPROCS -e HTTP_PID=1 -e RUN="$label" -v "$out:/out" \
        --entrypoint /out/measure golang:1.26 \
        "http,$clients,3,$duration,$label"; then
        docker logs --tail 10 "$proxy" >&2
        exit 1
    fi
    cleanup
}
i=1
while [ "$i" -le "$trials" ]; do
    if [ "$image" = direct ]; then
        docker run --rm --network none -e GOMAXPROCS -e RUN="$label_base-$i" -v "$out:/out" \
            --entrypoint /out/measure golang:1.26 "direct,$clients,3,$duration,$label_base-$i"
    else
        run_proxy "$label_base-$i" --entrypoint /bin/sh "$image" -ec 'exec plainroute run /bench/plainroute.conf >/dev/null'
    fi
    i=$((i + 1))
done
