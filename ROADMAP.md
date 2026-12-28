# Plainroute roadmap

**Next up is phase 7, static file serving.** The [README](README.md) describes the configuration supported today.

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

### Phase 6.5 — Proxy performance

The performance target remains open. With 24 persistent connections, the median rose from 46,911 to 89,940 successful HTTP requests per second, short of the 100,000 goal. HTTPS rose from 41,499 to 78,599. HTTP CPU use rose from 1.93 to 5.34 logical cores and p99 latency rose from 0.970 to 1.038 ms.

| Persistent connections | HTTP RPS | HTTP p99 (ms) | HTTPS RPS | HTTPS p99 (ms) |
| ---: | ---: | ---: | ---: | ---: |
| 24 | 89,940 | 1.038 | 78,599 | 1.115 |
| 96 | 83,145 | 7.000 | 63,799 | 8.215 |
| 1,024 | 96,962 | 27.547 | 69,211 | 50.235 |

The 24 and 96 rows show medians of three 30-second trials per protocol. The stress row shows one 30-second trial per protocol. In the HTTP stress test, the proxy opened zero new upstream connections after warm-up, down from 48,618. All 32,296,276 measured responses in these 14 trials passed status, size, content and backend count checks.

These are local Linux release builds on an i5-12450HX. The driver, proxy and single HTTP backend shared one Docker container on WSL2. Each HTTP/1.1 client requested a 1 KiB response, one request at a time. Access logs went to `/dev/null`. Warm-up, connection setup and TLS handshakes were excluded. See the [phase 6 baseline](.ecc/benchmarks/plainroute-815f7aa-linux.json) and [phase 6.5 results](.ecc/benchmarks/plainroute-phase65-linux.json) for the controls, trial ranges and resource use. Recheck sustained throughput with a separate load generator in phase 12.

## Planned

Keep existing configurations working. For each new setting, include a short example, a useful validation error and a test of the default behavior.

### Serving and operating applications

| Phase | Feature | What to verify |
| --- | --- | --- |
| 7 | Static file serving | Serve index files with the correct MIME type. Keep file access inside the configured root and let API routes take precedence over an optional SPA fallback. |
| 8 | Request limits | Enforce request rates, concurrent connection limits and maximum request body sizes. Test each limit at its boundary. |
| 9 | Compression and caching | Negotiate gzip or Brotli, keep cached variants separate and respect cache directives and expiry. |
| 10 | Monitoring and metrics | Expose Prometheus metrics for request counts, response status, latency and upstream health. |
| 11 | Automatic HTTPS | Obtain and renew a Let's Encrypt certificate through ACME. Keep the active certificate if renewal fails. Start with the single listener from phase 6. |
| 12 | Performance and benchmarks | Record throughput, latency, CPU and memory under equivalent workloads for Plainroute, NGINX, Caddy and Traefik. Publish the configurations and commands so later phases can repeat the comparison. |

### Listeners, routing and upstreams

| Phase | Feature | What to verify |
| --- | --- | --- |
| 13 | Multiple listeners | Serve HTTP and HTTPS simultaneously. If a new address fails to bind during reload, keep all current listeners running. |
| 14 | Server Name Indication (SNI) | Select different certificates for domains sharing one HTTPS listener. Test missing and unknown names, then rotate one certificate without affecting the others. |
| 15 | HTTPS upstreams | Connect to HTTPS backends for both proxy traffic and health checks. Verify the certificate chain and hostname, including failure cases. |
| 16 | URL rewriting and redirects | Rewrite a path internally or return a redirect to the client. Test query strings, redirect loops and HTTP-to-HTTPS redirects across listeners. |
| 17 | IP allowlist and blocklist | Match IPv4 and IPv6 addresses and CIDR ranges. Define precedence for overlapping rules and test the behavior of unmatched clients. |
| 18 | Weighted load balancing and least connections | Verify traffic distribution with unequal weights and selection by active connection count. Both policies must skip unhealthy servers and handle recovery. |

### Protocols, packaging and releases

| Phase | Feature | What to verify |
| --- | --- | --- |
| 19 | HTTP/2 and HTTP/3 | Test HTTP/2 negotiation and multiplexing on client and upstream connections. Test HTTP/3 over QUIC on the client side and fallback when UDP is unavailable. |
| 20 | WebSocket and gRPC proxying | Run dedicated end-to-end tests for each protocol as described below. |
| 21 | Docker image and Linux systemd service | Ship a runtime image alongside the existing development image and provide a systemd unit. Test startup, configuration reload and graceful shutdown in both environments. |
| 22 | GitHub Actions and automated releases | Run formatting, Clippy and tests on Windows and Linux. For version tags, publish release binaries, checksums and the Docker image only after checks pass. |

### Dependencies and protocol tests

- **WebSocket** can use HTTP/1.1 independently of phase 19. Test the upgrade handshake, bidirectional text and binary messages, and clean connection closure.
- **gRPC** needs HTTP/2 on both sides of the proxy. Test unary and streaming calls, trailers, status propagation and cancellation. HTTP/3 can proceed separately.
- **GitHub Actions** checks can start before phase 21. Automated image publication depends on the runtime image from that phase.
