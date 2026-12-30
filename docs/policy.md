# Traffic rules and monitoring

All directives below are optional. Top-level settings apply across listeners. A [site](sites.md) can override the body limit and path rules. This example serves a private application.

```text
listen 127.0.0.1:8080
allow 127.0.0.1
allow 192.0.2.0/24
block 192.0.2.12

limit connections 500
limit rate 50/s
limit body 8MB

metrics /metrics
redirect /legacy -> /v2 308
rewrite /v1 -> /v2
route * /v2 -> http://127.0.0.1:3000
```

## Admission and limits

- `limit connections` caps simultaneous client connections across workers and protocols. Excess TCP connections close before HTTP parsing. Excess QUIC connections are refused. Each multiplexed connection counts once. Reducing the limit preserves existing clients.
- `allow` and `block` accept individual IPv4 or IPv6 addresses and CIDR ranges. Block always wins. With an allow list, unmatched addresses receive 403. Otherwise they pass. IPv4-mapped IPv6 peers match IPv4 rules. The source is the direct peer by default. [Trusted proxies](#trusted-proxies) can supply an original client address.
- `limit rate` counts requests per source IP in one-second windows starting with the first request. Excess requests receive 429. Workers share the 65,536 most recently used addresses. Evicted addresses start a new window. An unchanged rate survives reload.
- `limit body` accepts bytes or binary units such as `4KB`, `8MiB` and `1GB`. Declared oversized requests receive 413 before forwarding. For streaming uploads the proxy stops at the limit and an upstream can already have received earlier chunks. The limit covers HTTP payloads, excluding upgraded WebSocket messages.

## Trusted proxies

Use the addresses of the proxies that connect to Plainroute. List an additional network only when you trust those hops to append the actual address they received.

```text
listen 10.1.2.4:8080
trusted_proxy 10.1.2.3
trusted_proxy 2001:db8:40::/64
real_ip X-Forwarded-For

limit rate 100/s
site api.example.com www.example.com {
    limit connections 200
    limit rate 25/s
    proxy http://127.0.0.1:3000
}
```

With a trusted peer, Plainroute walks repeated and comma-separated `X-Forwarded-For` fields from right to left. It stops at the first untrusted IP. For example, when `10.1.2.3` sends `192.0.2.99, 198.51.100.8, 2001:db8:40::2`, the effective client is `198.51.100.8`. Any earlier address is ignored. If all hops are trusted, the leftmost IP wins.

- `X-Forwarded-For` is the default when `trusted_proxy` is present. Use `real_ip X-Real-IP` for proxies that overwrite a single IP field. The `real_ip` directive requires at least one trusted proxy.
- Supply bare IP addresses without ports. Malformed entries in the trusted portion of a chain, or multiple `X-Real-IP` values in single-IP mode, return 400. If the configured field is absent or the peer is untrusted, Plainroute uses the direct peer.
- IP filtering, rate limits and access logs use the effective address. Plainroute replaces incoming forwarding fields and sends only this address in `X-Forwarded-For` and `X-Real-IP` when trust is configured. The scheme still reflects the connection to Plainroute.
- Site rate and connection limits apply **in addition to** global limits. Aliases share a budget. A connection occupies a site slot from its first admitted request for that site until the socket closes, including idle time. Multiplexed streams on the same connection share that slot. Excess site connections receive 503. At capacity, closed slots are reclaimed on demand at intervals of 25 ms.

## Overload and client timeouts

```text
listen 127.0.0.1:8080
limit connections 2000
limit requests 500
limit memory 512MB
limit header 16KB
timeout header 5s
timeout keepalive 30s
route * / -> http://127.0.0.1:3000
```

- `limit requests` caps concurrent requests across workers, sites and protocols. Each HTTP/2 or HTTP/3 stream counts independently. A saturated server returns 503 without forwarding the request. Completion, cancellation and errors release capacity.
- `limit memory` is a soft admission threshold. Plainroute samples process resident memory on Linux via `/proc/self/status` or the Windows working set at most once per 100 ms. At or above the threshold, new requests receive 503. Admission resumes when a sample falls below it. A failed runtime sample also returns 503 until the next sample. Configuration validation checks that the counter is available. Leave room for in-flight work, connections, caches and allocator retention. Use service or container limits to enforce a hard ceiling.
- `limit header` bounds the HTTP/1 request line and header section in bytes, excluding the body. An oversized header receives 431 and the connection closes. HTTP/2 and HTTP/3 also enforce decoded field-section limits, capped at 64 KiB. Their codecs may reject an oversized stream before it reaches HTTP routing. Transport-level rejections bypass access logging and HTTP metrics.
- `timeout header` bounds the initial request header wait after TCP accept or TLS negotiation. For HTTP/1, each subsequent header deadline starts when the next request arrives. HTTP/2 uses it through the first accepted stream. HTTP/3 also limits header resolution on each accepted stream. Time spent streaming a body or waiting for an upstream is separate.
- `timeout keepalive` closes idle HTTP/1 connections between requests. For HTTP/2 and HTTP/3 it applies when no streams are active. Expired connections close without an HTTP response. Enter positive durations such as `500ms` or `30s`, up to `86400s`.

Use sequential requests on HTTP/1 keepalive connections. Pingora closes a connection after its first response if it reads multiple pipelined requests together.

Transport deadlines and protocol parser limits are selected when accepting a connection. After reload, new connections use the new settings. Already open connections still apply the current request policy, including any stricter header size check, once the parser has read a request.

## Path handling

Plainroute applies IP and rate limits before path rules. The longest matching prefix wins at a path boundary. A rewrite runs once before the metrics lookup and route selection. A redirect returns a Location header. Both preserve the suffix and query string. For example, `/v1/cart?id=4` above reaches the upstream as `/v2/cart?id=4`.

Redirect codes are 301, 302, 303, 307 and 308. Path redirects default to 308. In a named site, [`redirect https`](sites.md#https-and-address-families) preserves the matched name or alias and defaults to 301. For a fixed destination use an explicit HTTPS URL, for example `redirect / -> https://www.example.com`. These redirects skip secure requests. Local targets begin with a single slash. Validation rejects duplicate sources and cycles through configured prefixes. Check redirects made by your application separately.

## Prometheus

`metrics /metrics` reserves this exact path for GET and HEAD on every host and listener. Keep it on a trusted network. There is no separate authentication or listener for metrics. The exporter uses configured pool and primary site names. It never uses client addresses, arbitrary Host values or URLs as labels.

| Metric | Meaning |
| --- | --- |
| `plainroute_requests_total{status}` | Completed requests by status, including scrapes. Status 0 means no response header was sent. |
| `plainroute_request_duration_seconds` | Histogram with cumulative buckets, count and sum |
| `plainroute_site_requests_total{site,status}` | Responses per configured site, grouped across aliases |
| `plainroute_site_request_duration_seconds` | Per-site latency histogram |
| `plainroute_connections` | Currently admitted TCP and QUIC connections |
| `plainroute_upstreams{pool,state}` | Healthy or unhealthy servers by named pool |

Counters survive reload, update while metrics are enabled, and reset on process restart.

See [monitoring and health probes](operations.md#probes-and-prometheus) for readiness semantics and the Grafana dashboard.
