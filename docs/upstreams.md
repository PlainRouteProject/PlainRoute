# Upstreams and protocols

Start with a single backend. By default, Plainroute keeps the original path and query, sends the backend address as `Host` and passes the client's original authority in `X-Forwarded-Host`. Use [`preserve_host`](sites.md#limits-headers-and-logs) inside a site block for applications that build links from the public hostname.

```text
listen 127.0.0.1:8080
route example.test / -> https://api.example.test
```

Use a URL containing only the scheme, host and optional port. The default port is 80 for HTTP and 443 for HTTPS. Plainroute resolves each hostname to one address when it loads the configuration. Reload to pick up a DNS change, or set [`dns_refresh`](#resilience) on a named pool.

## Trust a private certificate authority

```text
listen 127.0.0.1:8080
route example.test / -> https://10.2.0.10:8443 sni api.internal ca pki/roots.pem
```

HTTPS verifies the server certificate chain and name against the system trust store by default. The optional `ca` path selects a PEM bundle of trusted certificates for that backend. Relative paths start in the configuration directory. An empty or malformed bundle fails configuration validation. Replace the bundle and reload to rotate trust.

By default the backend URL supplies the name to verify. Use `sni` to select and verify a different certificate name when connecting by IP. It leaves the backend HTTP authority unchanged. A failed TLS handshake on a direct route returns `502`. Active checks use the same certificate and protocol settings as proxy requests.

## Share traffic across a pool

```text
listen 127.0.0.1:8080

pool api {
    server https://api1.internal ca pki/roots.pem weight 3
    server https://api2.internal ca pki/roots.pem
    health /ready every 5s timeout 2s
}

route example.test / -> api
```

The default policy is `balance round_robin`. Each weight is an integer from 1 through 65535 and defaults to 1. With both servers healthy the first server above receives three requests out of every four. Plainroute spreads the requests across the cycle.

For work that varies in duration, add `balance least_connections` inside the pool. Plainroute chooses the lowest count of active requests divided by weight. Weighted round robin breaks ties. Each WebSocket occupies one slot until the tunnel closes. Each active HTTP/2 stream counts separately. Idle keep-alive connections do not affect selection.

Both policies exclude unhealthy servers. With a `health` directive, every server starts out of rotation until a GET returns a 2xx status. An error, timeout or other status removes the server until its next success. If no server is ready, the client receives `503`. Without checks all servers are eligible immediately.

## Resilience

These optional settings apply to a named pool. Each is disabled by default.

```text
listen 127.0.0.1:8080
timeout connect 500ms

pool api {
    server https://api1.internal
    server https://api2.internal
    retry 1
    circuit_breaker 3 cooldown 10s
    dns_refresh 30s
}

route example.test / -> api
```

**Retry a connection.** `retry 1` allows one extra attempt on a different eligible server if the initial connection fails or times out. Set the number of extra attempts from 0 to 15. Each attempt gets its own connect timeout. Plainroute tries each member at most once per request. It only retries bodyless `GET` and `HEAD` requests before sending anything upstream. Requests with `Upgrade`, `Expect` or `Transfer-Encoding` are excluded. Responses, certificate failures and disconnects after sending a request never trigger a retry.

**Temporarily skip a failing server.** `circuit_breaker 3 cooldown 10s` opens that server's circuit after three consecutive upstream failures. Connection failures count even when another server handles the request. Upstream transport errors and HTTP 5xx responses also count. A successful exchange with a status below 500 clears the failure count. Client cancellations leave it unchanged. After the cooldown one request can test the server. Success restores normal traffic and failure restarts the cooldown. If you also configure `health`, the server must pass its active check to receive traffic. When no server is eligible, Plainroute returns `503`.

**Refresh hostnames.** `dns_refresh 30s` asks the system resolver for each hostname every 30 seconds. The first returned address is used. A failed refresh keeps the last address. After an address change, existing requests continue on their original connections. New requests use the replacement address with the same HTTP authority, TLS name, trust settings and protocol. Its passive history starts fresh and any configured active check must succeed first. IP literals are skipped.

Use positive durations in `ms` or `s`, up to `86400s`. The minimum refresh interval is `100ms`. The circuit threshold accepts 1 through 65535 consecutive failures. Run `cargo test --test http_proxy resilience::` for loopback tests.

## Discover services

Use one `discover` directive in place of fixed `server` entries and `dns_refresh` to balance across the current set of addresses for a service.

```text
listen 127.0.0.1:8080
pool api {
    discover dns http://api.example.test:3000 every 10s
    health /ready every 5s timeout 1s
    balance least_connections
    retry 1
}
route * / -> api
```

For Docker, put the proxy and replicas on the same user-defined network with a shared service alias, then replace the discovery line with the following.

```text
discover docker http://api:3000 every 5s
```

Plainroute queries the system resolver, which uses Docker’s embedded DNS on these networks. It needs no Docker engine socket or API token. For services that publish a virtual IP, the resolver returns that VIP. Use a DNS name that lists individual replicas for per-replica health checks.

Both modes start the lookup in the background. Until a member is available, requests receive 503. Each successful answer replaces the membership with up to 256 unique addresses, including IPv6 where available. New members wait for any configured health check. Removed addresses receive no new selections. Existing requests keep their original selection and retries. The request authority and TLS name use the service hostname. The usual `h2`, `ca` and `sni` options follow the optional refresh interval.

The default interval is five seconds. Use `every` with a duration between 100ms and 86400s. Empty, failed or oversized answers leave the last good set in place for DNS. Docker mode clears the set after three consecutive failed answers to handle removed services. A later successful lookup restores membership. Use active checks to reject unresponsive members between lookups.

## HTTP/2, gRPC and WebSocket

```text
listen 127.0.0.1:8443 https
tls cert.pem key.pem

route example.test /echo.Service -> http://127.0.0.1:50051 h2
route example.test /chat -> http://127.0.0.1:9000
route example.test / -> https://api.internal h2 ca pki/roots.pem
```

TLS listeners negotiate HTTP/2 or HTTP/1.1 through ALPN. A cleartext listener also accepts HTTP/2 prior knowledge using the HTTP/2 connection preface.

Backends use HTTP/1.1 by default. Add `h2` to a direct backend or individual pool server for HTTP/2. With `http://` this requires a backend that speaks cleartext HTTP/2 from the first byte. With `https://` Plainroute offers HTTP/2 via ALPN. A TLS backend that omits ALPN can fall back to HTTP/1.1.

Use HTTP/2 on both sides for native gRPC. The first route above covers methods such as `/echo.Service/Watch`. For WebSocket, use HTTP/1.1 Upgrade and leave `h2` off the backend. Set `timeout read` and `timeout write` to accommodate the expected idle intervals of long-running streams.

Run `cargo test --test http_proxy protocols::` for the loopback tests. They cover certificate verification, trust rotation, health checks, balancing, HTTP/2 multiplexing, gRPC streaming and cancellation, and WebSocket text, binary and close frames.
