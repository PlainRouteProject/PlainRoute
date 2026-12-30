# Deploying Plainroute on Linux

The sample configuration serves `/srv/plainroute` on port 8080. Replace it with your own routes before exposing it to clients.

## Docker

The [published image](https://hub.docker.com/r/miladsade96/plainroute) targets `linux/amd64`. Use `docker pull miladsade96/plainroute:latest` to try the newest stable release. For deployments, choose a [version tag](https://hub.docker.com/r/miladsade96/plainroute/tags) or pin a digest. Pulling an update leaves running containers unchanged. Recreate the container to use the new image.

The following commands use the sample configuration in this repository. For a backend on a shared network, see the [reverse proxy example](https://plainrouteproject.github.io/PlainRoute/docker-hub.html#proxy-an-application).

```sh
image=miladsade96/plainroute:v0.3.0
docker pull "$image"
docker run --name plainroute -d -p 127.0.0.1:8080:8080 \
  -v "$PWD/deploy:/etc/plainroute:ro" \
  -v plainroute-state:/var/lib/plainroute "$image"
curl -f http://127.0.0.1:8080/
docker exec plainroute plainroute check
docker exec plainroute plainroute reload
docker stop -t 40 plainroute
docker rm plainroute
```

The image runs as UID and GID 10001. Give that user read access to configuration, site files and any mounted certificates. Mount the whole configuration directory so atomic file replacements are visible. Keep private keys outside web roots. The state volume holds the ACME cache. For HTTP/3, publish UDP and TCP on the same HTTPS port. Use the same external and internal port to keep `Alt-Svc` accurate. A backend at `127.0.0.1` runs in the same container. Use the backend's service name for another container on the same Docker network.

For [per-site logs](https://plainrouteproject.github.io/PlainRoute/sites.html#limits-headers-and-logs), choose writable paths such as `access_log /var/lib/plainroute/app.access.log` and `error_log /var/lib/plainroute/app.error.log`. The example above mounts a persistent volume there. Relative paths resolve under the read-only configuration directory. Reload after rotating log files.

### Build locally

Run `docker build -t plainroute:local .` from the repository root and use `plainroute:local` in place of the published image in `docker run`.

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

The unit uses a dynamic account, private temporary files and a writable state directory at `/var/lib/plainroute`. For file logging, the same absolute paths under `/var/lib/plainroute` work with this unit. Serve content outside home directories. To use manual private keys, provide them through a restricted group and grant the service that supplementary group with a systemd override. Use `systemctl reload` so the control command runs as the service account. Keep `TimeoutStopSec` and the Docker stop timeout above the configured drain timeout. Increase the service timeout if your configuration takes longer to resolve or drain.

For an upgrade, keep the previous binary or image and its configuration. Validate the new configuration and smoke test on a separate port, then restart with the new binary. Restore the previous pair and restart to roll back. Back up the private ACME state separately.
