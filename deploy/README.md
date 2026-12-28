# Deploying Plainroute on Linux

The sample configuration serves `/srv/plainroute` on port 8080. Replace it with your own routes before exposing it to clients.

## Docker

```sh
docker build -t plainroute:local .
docker run --name plainroute -d -p 127.0.0.1:8080:8080 \
  -v "$PWD/deploy:/etc/plainroute:ro" \
  -v plainroute-state:/var/lib/plainroute plainroute:local
curl -f http://127.0.0.1:8080/
docker exec plainroute plainroute check
docker exec plainroute plainroute reload
docker stop -t 40 plainroute
```

The image runs as UID and GID 10001. Give that user read access to configuration, site files and any mounted certificates. Mount the whole configuration directory so atomic file replacements are visible. Keep private keys outside web roots. The state volume holds the ACME cache. For HTTP/3, publish UDP and TCP on the same HTTPS port. Use the same external and internal port to keep `Alt-Svc` accurate. A backend at `127.0.0.1` runs in the same container. Use the backend's service name for another container on the same Docker network.

To package a previously tested Linux binary with BuildKit, pass `--build-context builder=DIR` to `docker build`. The directory must contain `plainroute` and `etc/ssl/certs/ca-certificates.crt`. Use a binary compatible with Debian trixie. `bash scripts/test-image.sh plainroute:local` checks startup, invalid and valid reloads, and SIGTERM on an isolated network.

## systemd

Start from a clean installation with the release binary in the current directory. These commands install the sample configuration and site.

```sh
sudo install -m755 plainroute /usr/local/bin/plainroute
sudo install -D -m644 deploy/plainroute.conf /etc/plainroute/plainroute.conf
sudo install -d /srv/plainroute
sudo install -m644 public/* /srv/plainroute/
sudo install -m644 deploy/plainroute.service /etc/systemd/system/
sudo systemd-analyze verify /etc/systemd/system/plainroute.service
sudo systemctl daemon-reload
sudo systemctl enable --now plainroute
curl -f http://127.0.0.1:8080/
sudo systemctl reload plainroute
sudo journalctl -u plainroute -n 25
sudo systemctl stop plainroute
```

The unit uses a dynamic account, private temporary files and a writable state directory at `/var/lib/plainroute`. Serve content outside home directories. To use manual private keys, provide them through a restricted group and grant the service that supplementary group with a systemd override. Use `systemctl reload` so the control command runs as the service account. Keep `TimeoutStopSec` and the Docker stop timeout above the configured drain timeout. Increase the service timeout if your configuration takes longer to resolve or drain.

For an upgrade, keep the previous binary or image and its configuration. Validate the new configuration and smoke test on a separate port, then restart with the new binary. Restore the previous pair and restart to roll back. Back up the private ACME state separately.
