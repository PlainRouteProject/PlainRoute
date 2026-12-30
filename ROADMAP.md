# Plainroute roadmap

The [README](README.md) links to configuration and deployment guides. The throughput goal below remains open.

## Completed

| Phase | Delivered |
| --- | --- |
| 1 | Configuration parser and the `check` command |
| 2 | HTTP reverse proxy with host and path routing |
| 3 | Upstream timeouts, forwarding headers and access logs |
| 4 | Round-robin load balancing and active health checks |
| 5 | Hot reload and graceful shutdown |
| 6 | HTTPS termination and certificate rotation on reload |
| 6.5 | Configurable workers, per-worker connection pools, batched access logs and ThinLTO release builds |
| 7 | [Static file serving](README.md#static-files) with directory indexes, MIME types, confined file access and opt-in SPA fallback alongside API routes |

### Phase 6.5 — Proxy performance

The performance target remains open. With 24 persistent connections, the median rose from 46,911 to 89,940 successful HTTP requests per second, short of the 100,000 goal. HTTPS rose from 41,499 to 78,599. HTTP CPU use rose from 1.93 to 5.34 logical cores and p99 latency rose from 0.970 to 1.038 ms.

| Persistent connections | HTTP RPS | HTTP p99 (ms) | HTTPS RPS | HTTPS p99 (ms) |
| ---: | ---: | ---: | ---: | ---: |
| 24 | 89,940 | 1.038 | 78,599 | 1.115 |
| 96 | 83,145 | 7.000 | 63,799 | 8.215 |
| 1,024 | 96,962 | 27.547 | 69,211 | 50.235 |

The 24 and 96 rows show medians of three 30-second trials per protocol. The stress row shows one 30-second trial per protocol. In the HTTP stress test, the proxy opened zero new upstream connections after warm-up, down from 48,618. All 32,296,276 measured responses in these 14 trials passed status, size, content and backend count checks.

These are local Linux release builds on an i5-12450HX. The driver, proxy and single HTTP backend shared one Docker container on WSL2. Each HTTP/1.1 client requested a 1 KiB response, one request at a time. Access logs went to `/dev/null`. Warm-up, connection setup and TLS handshakes were excluded. See the [phase 6 baseline](.ecc/benchmarks/plainroute-815f7aa-linux.json) and [phase 6.5 results](.ecc/benchmarks/plainroute-phase65-linux.json) for the controls, trial ranges and resource use. The [phase 12 comparison](benchmarks/README.md) separates the driver and proxy processes on a shared host. A dedicated load-generator machine is still needed for a capacity estimate.

## Implemented after phase 7

| Phase | Feature | Verification |
| --- | --- | --- |
| 8 | [Request limits](docs/policy.md) | Rate windows, concurrent connections, declared and chunked uploads |
| 9 | [Compression and caching](docs/content.md) | gzip, Brotli, cache variants, expiry, invalidation and memory limits |
| 10 | [Prometheus](docs/policy.md#prometheus) | Status counters, latency histogram and health transitions across reloads |
| 11 | [Automatic HTTPS](docs/listeners.md#automatic-https-with-lets-encrypt) | Offline ACME issuance, TLS-ALPN-01 and failed renewal with the previous certificate retained. Public issuance requires a domain. |
| 12 | [Proxy benchmarks](benchmarks/README.md) | Repeatable HTTP/1.1 comparison against NGINX, Caddy and Traefik |
| 13 | [Multiple listeners](docs/listeners.md) | HTTP and HTTPS together, transactional TCP bind on reload |
| 14 | [SNI](docs/listeners.md#select-a-certificate-by-domain) | Multiple certificates, unknown and absent names, rotation |
| 15 | [HTTPS upstreams](docs/upstreams.md) | Chain and hostname validation for requests and health checks |
| 16 | [Rewriting and redirects](docs/policy.md#path-handling) | Queries, prefix boundaries, loop detection and HTTPS redirects |
| 17 | [IP access](docs/policy.md#admission-and-limits) | IPv4, IPv6, CIDRs, mapped addresses, block precedence |
| 18 | [Weighted and least connections](docs/upstreams.md) | Distribution, active requests, failure and recovery |
| 19 | [HTTP/2 and HTTP/3](docs/listeners.md) | Multiplexed HTTP/2 on both hops, QUIC requests and UDP fallback |
| 20 | [WebSocket and gRPC](docs/upstreams.md) | Upgrade, text, binary, close, unary and streaming RPCs, trailers, status and cancellation |
| 21 | [Docker and systemd](deploy/README.md) | Lifecycle checks in [test-image.sh](scripts/test-image.sh) and [test-systemd.sh](scripts/test-systemd.sh) |
| 22 | [GitHub Actions and releases](docs/releases.md) | Linux and Windows checks, archive verification, SHA-256 checksums, GitHub Releases, versioned Docker Hub images, verified `latest` and [Docker Hub page](docs/docker-hub.md) sync |

## [v0.2.0](https://github.com/PlainRouteProject/PlainRoute/releases/tag/v0.2.0) — Multi-site deployments (released)

| Phase | Scope | Acceptance criteria |
| --- | --- | --- |
| 23 | Site blocks and aliases | Per-site routing, request body limits and upstream timeouts, with compatible global defaults |
| 24 | Request and response headers | Preserve the public host, generate forwarding headers and set or remove application headers |
| 25 | HTTP redirects and address families | Redirect known hosts to their own HTTPS origin, preserve path and query, select IPv4 and IPv6 independently |
| 26 | Multiple automatic certificates | Issue and renew independent certificates with SNI, isolated state, reload and offline challenge tests |
| 27 | Service logs and migration verification | Per-site access and error logs and isolated compatibility checks against a multi-service Nginx configuration |

See the [multi-site guide](docs/sites.md) for configuration and rollout checks.

## v0.3.0 — Production readiness and throughput

| Phase | Deliverable | Acceptance check |
| --- | --- | --- |
| 28 | Trusted proxies, real client IP, memory and concurrency admission, header bounds and idle timeouts | Ignore untrusted forwarding, enforce per-site limits and exercise reload under load |
| 29 | Request processing and upstream connection reuse | Compare v0.2.1 and v0.3.0 with the same uncached 1 KiB proxy workload, track p99, CPU, RSS, errors and new connections. Target a median of 100,000 successful requests/s |
| 30 | Structured and configurable logging, request IDs and file rotation | Correlate requests across both hops and logs, check escaping and retention |
| 31 | Site metrics, Grafana dashboard and health endpoint | Scrape bounded site labels, check reload continuity and endpoint behavior |
| 32 | Upstream resilience | Exercise safe retries, passive failures, circuit recovery and DNS refresh |
| 33 | Configuration reuse | Test includes, environment values, shared snippets and transactional reload |
| 34 | Nginx migration assistant | Convert a documented subset, report unsupported input and validate before rollout |
| 35 | Deployment validation | Record load, run a 24-hour soak with periodic reloads, verify an isolated multi-service pilot and rehearse rollback before any live cutover |

See the [example configuration](plainroute.production.conf), [operator guide](docs/operations.md), [configuration reuse](docs/configuration.md), [migration assistant](docs/migration.md) and [validation report](benchmarks/validation.md).

The local implementation covers phases 28–35. With 256 clients, one 30-second trial reached 100,777 RPS and the six-trial median was 94,366 RPS. The median throughput goal, 24-hour soak sign-off and live rollout remain open. The isolated pilot and rollback rehearsal have run.

## Phase 36 — Documentation (completed)

[The mdBook site](https://plainrouteproject.github.io/PlainRoute/) publishes from main via GitHub Pages. Pull requests build the book and check rendered references. The repository and Docker Hub both link to it.

## v0.4.0 — Production readiness and advanced proxying

| Phase | Deliverable | Acceptance check |
| --- | --- | --- |
| 37 | Throughput | Compare uncached 1 KiB proxy responses with v0.3.0. Report each 30-second run at 256 clients, errors, backend counts and p99. Target 100,000 successful RPS in every run and every five-second window. |
| 38 | Stability | Track RSS, descriptors and reloads under load. Preserve failure evidence, test interrupted runs and complete a 24-hour soak before production sign-off. |
| 39 | Conditional routing | Match paths by prefix and regex with method, header and query conditions. Check priority, fallbacks and validation. |
| 40 | Advanced caching | Bound persistent disk usage, serve eligible stale entries on failure and purge via an authenticated control plane. |
| 41 | Authentication | Exercise Basic, JWT and forward auth. Reject invalid credentials and unavailable verification. |
| 42 | TCP and UDP proxy | Verify bidirectional traffic, isolation, limits and reload on loopback. |
| 43 | Service discovery | Track DNS and Docker service membership, including refresh and resolution failures. |
| 44 | Admin API | Require a credential on a dedicated loopback listener for status, reload and cache purge. |
| 45 | Dashboard | Show live service and upstream state and control actions from the admin listener. |
| 46 | Binary upgrades | On Linux transfer listening sockets between compatible binaries, keep the old process serving on failed startup, and drain existing traffic after handoff. |

### v0.4.0 implementation and verification

- **37 — Implemented, sustained target open.** All three 30-second trials cleared 100,000 RPS. The median was 109,428. One five-second window fell short. A 60-second run averaged 106,874 RPS with two windows below target.
- **38 — Implemented, long-run validation open.** A 90-second soak passed and the verifier rejected a deliberate interruption. The 24-hour soak is required before production approval.
- **39–45 — Implemented and tested.** See the [example](plainroute.advanced.conf), [conditional routes](docs/advanced.md), [cache](docs/content.md), [authentication](docs/auth.md), [stream listeners](docs/streams.md), [service discovery](docs/upstreams.md) and [admin console](docs/admin.md).
- **46 — Implemented and tested for Linux HTTP and HTTPS.** A compatible process inherits HTTP, HTTPS and optional admin listeners and drains existing HTTP traffic. HTTP/3 and raw TCP or UDP deployments need a rolling deployment. See [upgrade limits](docs/upgrade.md).

See the [validation report and raw data](benchmarks/v040.md) for conditions, checks and repeat commands.
