<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/logo-white.svg">
    <img src="public/logo.svg" width="100" height="100" alt="Plainroute tunnel logo">
  </picture>
</p>

<h1 align="center">Plainroute</h1>

Plainroute is a Rust HTTP and HTTPS reverse proxy and static file server with a small, readable configuration format.

**[Documentation](https://plainrouteproject.github.io/PlainRoute/)** · [Quick start](https://plainrouteproject.github.io/PlainRoute/quick-start.html) · [Example](plainroute.production.conf) · [Configuration reuse](docs/configuration.md) · [Nginx migration](docs/migration.md) · [Traffic limits](docs/policy.md) · [Logs, health probes and Grafana](docs/operations.md) · [Load and soak tests](https://github.com/PlainRouteProject/PlainRoute/blob/main/benchmarks/validation.md)

Try the example with `cargo run --locked -- check plainroute.production.conf`. It uses two loopback backends and one shared settings block.

```text
listen 127.0.0.1:8080
timeout connect 5s
timeout read 30s
timeout write 30s
route example.test / -> http://127.0.0.1:3000
route example.test /api -> http://127.0.0.1:3001
route * / -> http://127.0.0.1:3002
```

The most specific host and then the longest matching path win. A path `/api` matches `/api` and `/api/users`, but not `/apix`. Plainroute forwards the original path unless a rewrite applies. By default, it sets `Host` to the selected upstream's host and port. Requests with no matching route receive HTTP 404.

The timeout directives are optional and accept positive values in milliseconds (`500ms`) or seconds (`5s`). Defaults are 5 seconds for upstream connection and 30 seconds each for upstream reads and writes. Upstream connection failures return 502; upstream timeouts return 504 when a response has not already started. Each completed request writes an access line with method, host, path, status, upstream, duration, and error type.

Plainroute removes incoming `X-Forwarded-*`, `Forwarded`, and `X-Real-IP` headers. It then sets `X-Forwarded-For` to the direct client IP by default (or the address resolved through [trusted proxies](docs/policy.md#trusted-proxies)), `X-Forwarded-Host` to the original `Host`, and `X-Forwarded-Proto` to `http` or `https` based on the client connection. A [site block](docs/sites.md#limits-headers-and-logs) also sets `X-Real-IP` and `X-Forwarded-Port` and can use `preserve_host` to pass the public hostname to the backend.

## v0.4.0 development build

The new features below require a build from this source tree. Links to v0.3.0 refer to the last published release.

- Start with the [advanced example](plainroute.advanced.conf). Use [conditional routes](docs/advanced.md), [Basic, JWT or forward authentication](docs/auth.md) and [disk caching](docs/content.md) for individual applications.
- Route [TCP and UDP](docs/streams.md) traffic or use [DNS and Docker discovery](docs/upstreams.md) to track HTTP backends.
- Enable the [local dashboard and admin API](docs/admin.md) to inspect pool health, reload and purge the cache. Read the [Linux handoff procedure](docs/upgrade.md) before upgrading a running binary.
- Review [load results](benchmarks/v040.md) and [soak verification](docs/soak.md) before a rollout.

```sh
cargo build --release --locked
target/release/plainroute check plainroute.advanced.conf
target/release/plainroute run plainroute.advanced.conf
```

## Multiple sites

[Download v0.3.0 for Linux or Windows](https://github.com/PlainRouteProject/PlainRoute/releases/tag/v0.3.0) and [verify the package](docs/releases.md#installing-a-release). Both archives include the [multi-site example](plainroute.sites.conf).

Group aliases and their policies in a `site` block. This example uses a PEM pair covering both names. Plainroute listens on IPv4 ports 80 and 443 and redirects HTTP requests to the matching HTTPS name.

```text
site app.example.com www.example.com {
    https certs/chain.pem certs/key.pem
    proxy http://127.0.0.1:3000
    preserve_host name
    limit body 64MiB
    timeout read 120s
}
```

For a local example without certificates, run `plainroute run plainroute.sites.conf` and try `curl -H "Host: docs.test" http://127.0.0.1:8080/`. See the [multi-site guide](docs/sites.md) for automatic certificates, header edits, per-site logs and IPv6.

## Try it with Docker

Run the bundled site on [http://127.0.0.1:8080](http://127.0.0.1:8080/) without installing Rust or starting a backend.

```sh
docker run --rm --pull=always -p 127.0.0.1:8080:8080 miladsade96/plainroute:latest
```

Press Ctrl+C to stop. On [Docker Hub](https://hub.docker.com/r/miladsade96/plainroute), `latest` tracks the highest stable release for Linux x86-64. Pin a version such as `miladsade96/plainroute:v0.3.0` or a digest for repeatable deployments. See the [Docker quickstart](docs/docker-hub.md) to proxy another container.

## Configuration guides

- [Site blocks, aliases and service-specific policies](docs/sites.md)
- [Limits, IP access rules, redirects, rewrites and Prometheus](docs/policy.md)
- [Compression and shared caching](docs/content.md)
- [Multiple listeners, SNI, HTTP/3 and automatic HTTPS](docs/listeners.md)
- [HTTPS backends, weighted balancing, HTTP/2, WebSocket and gRPC](docs/upstreams.md)
- [Docker and systemd installation](deploy/README.md)
- [CI checks, downloads and versioned releases](docs/releases.md)
- [Reproducible proxy benchmarks](https://github.com/PlainRouteProject/PlainRoute/blob/main/benchmarks/README.md)

## Static files

<!-- ANCHOR: static-files -->

Point a route at a directory to serve a website. Plainroute resolves relative paths from the configuration file's directory. Absolute paths also work. Both forms must be free of spaces and `#`.

```text
listen 127.0.0.1:8080
route * / -> static ./public
```

Try [plainroute.static.conf](https://github.com/PlainRouteProject/PlainRoute/blob/main/plainroute.static.conf) with the included [example site](https://github.com/PlainRouteProject/PlainRoute/blob/main/public/index.html). Run `cargo run --locked -- run plainroute.static.conf` and open [http://127.0.0.1:8080/](http://127.0.0.1:8080/). The example runs without a backend.

Directory requests use `index.html` by default. To try several files in order, use `route * / -> static ./public index index.html index.htm`.

To serve a single-page application alongside an API, add `spa` to the website route.

```text
listen 127.0.0.1:8080
route example.test /api -> http://127.0.0.1:3000
route example.test / -> static ./dist spa
```

| Request | Result |
| --- | --- |
| `/api/users` | The more specific API route wins, even if the backend returns an error. |
| `/assets/app.js?v=2` | Serve `dist/assets/app.js`. A missing asset returns `404`. |
| `/orders/42` | Serve `dist/index.html` if this extensionless path is missing and `spa` is enabled. |
| `/guide/` | Serve `dist/guide/index.html` for an existing directory, or return `404` if it has no index. |

For a subdirectory mount, `route * /docs -> static ./manual` maps `/docs/start.html` to `manual/start.html`. If `manual/index.html` exists, `/docs` redirects to `/docs/` with status `308`, preserving the query string so relative links resolve inside the directory. Virtual SPA paths keep their original URL.

Website routes use the same host and prefix matching rules as proxy routes. Static routes strip their matched prefix. Proxy routes still forward the original path and query.

Plainroute accepts `GET` and `HEAD`, sets the MIME type from the file extension and uses `application/octet-stream` for unknown types. Other methods return `405`. It streams regular files, never lists directories, and rejects hidden path components, parent traversal and encoded separators. Use a dedicated public directory. Keep configuration files, keys and private data outside it.

The `check` and `reload` commands open each configured root. The optional `spa` flag also requires a readable root `index.html`. An invalid reload keeps the previous routes. Changes to individual files take effect on the next request. Reload after replacing the directory itself.

<!-- ANCHOR_END: static-files -->

## Performance and workers

Plainroute distributes new TCP connections across workers in round-robin order. Each connection stays on one worker, which reuses its own pool of upstream connections. Workers share routing updates, load balancing and health state. A keep-alive client sees new routes on its next request after a reload.

The default `workers auto` uses the available logical CPU count, up to eight workers. To choose a count explicitly, add one line at the top level of the configuration.

```text
workers 4
```

Use an integer from 1 to 256. Changing this setting requires a restart. A reload that changes it leaves the entire running configuration in place.

By default, each worker writes access logs to stdout in batches of about 16 KiB, on a 100 ms timer and during graceful shutdown. Lines from different workers can appear out of order. An abrupt process exit can lose buffered lines. Use [per-site log files](docs/sites.md#limits-headers-and-logs) to separate access and error records by application.

## HTTPS

For one default certificate, add a `tls` line to the configuration. Plainroute terminates TLS and can forward requests to HTTP or HTTPS backends. For separate certificates and HTTP redirects per domain, see [site HTTPS settings](docs/sites.md#https-and-address-families).

```text
listen 127.0.0.1:8443
tls certs/fullchain.pem certs/privkey.pem

route example.test / -> http://127.0.0.1:3000
```

The first file contains the PEM server certificate followed by any intermediate certificates. The second contains its matching unencrypted PEM private key. Use absolute paths or paths relative to the configuration file. Paths are whitespace-separated and cannot contain spaces or `#`. Keep private keys out of version control and restrict access to the account running Plainroute.

For a local test with [plainroute.https.conf](plainroute.https.conf), start an HTTP backend on port 3000. In a fresh checkout with OpenSSL available, create a temporary self-signed certificate for `example.test` and start the proxy.

```sh
mkdir certs
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj "/CN=example.test" -addext "subjectAltName=DNS:example.test" -keyout certs/privkey.pem -out certs/fullchain.pem
plainroute check plainroute.https.conf
plainroute run plainroute.https.conf
```

From another terminal, trust just that test certificate for this request.

```sh
curl --cacert certs/fullchain.pem --resolve example.test:8443:127.0.0.1 https://example.test:8443/
```

To rotate a certificate, replace both files, run `plainroute check plainroute.https.conf`, then `plainroute reload plainroute.https.conf`. Automatic reload watches the configuration file only. Manual reload rereads both PEM files even when their paths are unchanged. Invalid PEM or a mismatched key leaves the running configuration active. Clients still verify hostname, validity dates and trust.

New connections use the new certificate. Existing TLS connections finish on their established sessions. When switching from HTTP to HTTPS, Plainroute rejects subsequent requests on old plaintext connections. TLS handshakes have a 10-second limit. TCP listeners negotiate HTTP/1.1 or HTTP/2 over TLS 1.2 or 1.3. See the [listener guide](docs/listeners.md) for SNI certificates, automatic renewal and optional HTTP/3 over QUIC.

## Load balancing and health checks

Use a named pool to share requests across servers. This example is ready to run from [plainroute.pool.conf](plainroute.pool.conf).

```text
listen 127.0.0.1:8080
reload auto
timeout shutdown 30s

pool app {
    server http://127.0.0.1:3000
    server http://127.0.0.1:3001
    health /health
}

route example.test / -> app
```

By default, Plainroute sends each request to the next healthy server in round-robin order, including requests on a reused client connection. Routes pointing to the same pool share its rotation and health state. A pool needs at least one distinct HTTP or HTTPS server. Pool names are case-sensitive and start with a letter, followed by letters, digits, underscores or hyphens.

The optional `health /health` line starts an independent HTTP GET check for each server at startup. The first successful check admits that server to the rotation. Any final `2xx` status passes. Other statuses, connection errors and timeouts remove the server until its next success. Checks use the server's own `Host`, ignore the response body and do not follow redirects. State changes go to stderr.

To customize the defaults, write `health /ready every 5s timeout 2s`. The interval is the wait after each check finishes. The timeout covers connecting through receipt of the final response headers. Both accept `ms` and `s`. Leave out the health line to rotate over all servers without probes.

With no healthy server, including before the first success, a matching route returns `503`. A failure between checks can still return `502` or `504`. See [upstream resilience](docs/upstreams.md#resilience) for optional pre-send connection retries, circuit breaking and DNS refresh.

Run two local HTTP services with a working `/health` endpoint on ports 3000 and 3001. Validate the file with `cargo run --locked -- check plainroute.pool.conf` and start the proxy with `cargo run --locked -- run plainroute.pool.conf`. In another terminal, repeat `curl.exe -H "Host: example.test" http://127.0.0.1:8080/` and watch the `upstream` field in the access log.

## Reload and graceful shutdown

<!-- ANCHOR: reload -->

Start with `plainroute run`. The default file is `plainroute.conf`. From another terminal, run `plainroute check` to validate edits and `plainroute reload` to apply them. Run `plainroute stop` to start draining requests. With a custom file, use the same path for each command.

```powershell
plainroute check plainroute.pool.conf
plainroute run plainroute.pool.conf

# From another terminal in the same directory
plainroute reload plainroute.pool.conf
plainroute stop plainroute.pool.conf
```

Both settings are optional.

| Setting | Default | Behavior |
| --- | --- | --- |
| `reload auto` | `reload manual` | Watch the file and apply changes after two identical reads 250 ms apart. |
| `timeout shutdown 30s` | `30s` | Limit the time for active requests to finish. Accepts positive `ms` and `s` durations. |

Manual reload works in both modes. To enable automatic reload on a running instance, add `reload auto` and run `plainroute reload` once. To turn it off, save `reload manual` or remove the line. Save complete configurations in one operation where possible.

Plainroute validates the whole file, resolves upstream names and binds any new listen address before switching. If any step fails, the running configuration stays active and the file on disk stays as edited. Fix the file or retry a transient failure with `reload`. The `check` command validates configuration without reserving the port. Errors and reload events appear on stderr.

Each request keeps its original route and timeouts until completion. The next request on a keep-alive connection uses the new configuration. Unchanged pools keep their probe tasks and round-robin position. When membership changes, servers with the same host, resolved address and health settings in the same named pool keep their health state. New checked servers wait for their first successful probe.

The `stop` command acknowledges the start of shutdown. Plainroute stops accepting connections, closes idle connections and exits when active requests finish or the shutdown timeout expires. Ctrl+C and Unix SIGTERM also start graceful shutdown. The local control channel uses a Windows named pipe or Unix domain socket. No management port is needed. Use the same user and configuration path for control commands, even when the file is temporarily missing or invalid.

<!-- ANCHOR_END: reload -->

## Development

With a local Rust toolchain, CMake, and the Visual Studio C++ Build Tools on Windows, use Cargo directly:

```powershell
cargo test --locked
cargo run --locked -- check plainroute.conf
cargo run --locked
```

Running the binary without arguments loads `plainroute.conf` from the current directory and starts the proxy. With Cargo, use `cargo run --locked -- reload` and `cargo run --locked -- stop` from another terminal.

The Rust integration tests start local backends and check request bodies, headers, sequential requests, upstream failures, and timeouts without Docker. The native Windows smoke test starts a temporary backend in Docker, forwards one request through Plainroute, verifies an unmatched host gets 404, and cleans up:

```powershell
.\scripts\smoke-native.ps1
```

You can also build and run through Docker Desktop without native build tools:

```powershell
.\scripts\dev.ps1 test
.\scripts\dev.ps1 check
.\scripts\dev.ps1 run
```

The Docker `run` command uses `plainroute.docker.conf`, publishes port 8080 on the Windows loopback interface, and forwards matching requests to an app on the Windows host at port 3000. Start that app before sending a request with `Host: example.test`. `./scripts/dev.ps1 smoke` starts a temporary NGINX backend and checks both a successful route and a 404 response.

For a quick local test, start a backend on port 3000 and send a request with `Host: example.test` to port 8080. The supplied configuration uses the loopback interface, so it is not exposed on other network interfaces.

Repeat `listen` to bind multiple addresses. Each HTTP or HTTPS upstream hostname resolves to one address when the configuration loads.

## Documentation site

The [Plainroute book](https://plainrouteproject.github.io/PlainRoute/) uses [mdBook 0.5.4](https://github.com/rust-lang/mdBook/releases/tag/v0.5.4). Edit chapters in [docs](docs/) and register new ones in [SUMMARY.md](docs/SUMMARY.md). Run these commands from the repository root with mdBook and Python 3.9 or later installed.

```sh
mdbook build
python scripts/check-book.py
mdbook serve --open
```

The generated site stays in `target/book`. The [Pages workflow](.github/workflows/pages.yml) checks documentation changes in pull requests and publishes from `main`.

## Roadmap

See the [Plainroute roadmap](ROADMAP.md) for the phase history, verification and remaining performance target.
