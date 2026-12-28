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
- `allow` and `block` accept individual IPv4 or IPv6 addresses and CIDR ranges. Block always wins. With an allow list, unmatched addresses receive 403. Otherwise they pass. IPv4-mapped IPv6 peers match IPv4 rules. The source is the direct peer, even if a client supplies forwarding headers. Behind another proxy these rules see the proxy address.
- `limit rate` counts requests per source IP in one-second windows starting with the first request. Excess requests receive 429. Workers share the 65,536 most recently used addresses. Evicted addresses start a new window. An unchanged rate survives reload.
- `limit body` accepts bytes or binary units such as `4KB`, `8MiB` and `1GB`. Declared oversized requests receive 413 before forwarding. For streaming uploads the proxy stops at the limit and an upstream can already have received earlier chunks. The limit covers HTTP payloads, excluding upgraded WebSocket messages.

## Path handling

Plainroute applies IP and rate limits before path rules. The longest matching prefix wins at a path boundary. A rewrite runs once before the metrics lookup and route selection. A redirect returns a Location header. Both preserve the suffix and query string. For example, `/v1/cart?id=4` above reaches the upstream as `/v2/cart?id=4`.

Redirect codes are 301, 302, 303, 307 and 308. Path redirects default to 308. In a named site, [`redirect https`](sites.md#https-and-address-families) preserves the matched name or alias and defaults to 301. For a fixed destination use an explicit HTTPS URL, for example `redirect / -> https://www.example.com`. These redirects skip secure requests. Local targets begin with a single slash. Validation rejects duplicate sources and cycles through configured prefixes. Check redirects made by your application separately.

## Prometheus

`metrics /metrics` reserves this exact path for GET and HEAD on every host and listener. Keep it on a trusted network. There is no separate authentication or listener for metrics. The exporter returns plain text with no client IPs, URLs or domain names as metric labels.

| Metric | Meaning |
| --- | --- |
| `plainroute_requests_total{status}` | Completed requests by status, including scrapes. Status 0 means no response header was sent. |
| `plainroute_request_duration_seconds` | Histogram with cumulative buckets, count and sum |
| `plainroute_connections` | Currently admitted TCP and QUIC connections |
| `plainroute_upstreams{pool,state}` | Healthy or unhealthy servers by named pool |

Counters survive reload, update while metrics are enabled, and reset on process restart.
