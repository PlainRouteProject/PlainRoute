#!/bin/sh
# Use a private, immutable copy of the binary from the candidate image.
set -eu
image=${IMAGE:-plainroute:local}
duration=${DURATION:-86400}
case "${WAIT:-0}" in
  0) set -- -d ;;
  1) set -- ;;
  *) echo "WAIT must be 0 or 1" >&2; exit 2 ;;
esac
case "$duration" in ''|*[!0-9]*) echo "DURATION must be seconds" >&2; exit 2;; esac
[ "$duration" -ge 10 ] || exit 2
case "$(uname -s)" in
  MINGW*|MSYS*) root=$(pwd -W); export MSYS_NO_PATHCONV=1 ;;
  *) root=$(pwd) ;;
esac
run="plainroute-soak-$(date +%Y%m%d-%H%M%S)-$$"
dir="$root/target/$run"
mkdir -p "$root/target"
mkdir "$dir" "$dir/input" "$dir/report"
cp benchmarks/soak.py benchmarks/verify_soak.py "$dir/input/"
cid=$(docker create --network none "$image")
trap 'docker rm "$cid" >/dev/null' EXIT
docker cp "$cid:/usr/local/bin/plainroute" "$dir/input/plainroute"
docker inspect --format '{{.Image}}' "$cid" > "$dir/report/image-id"
echo "Report in target/$run/report/samples.jsonl"
echo "Verify with python3 -B benchmarks/verify_soak.py target/$run/report --duration $duration"
echo "Follow with docker logs -f $run"
echo "Stop early with docker stop $run"
docker run "$@" --init --rm --name "$run" --network none --cpus=1 --memory=512m \
    --user "$(id -u):$(id -g)" --read-only --tmpfs /tmp:rw,exec,nosuid,size=128m \
    -v "$dir/input:/input:ro" -v "$dir/report:/out" \
    python:3.13-slim python -B /input/soak.py "$duration"
