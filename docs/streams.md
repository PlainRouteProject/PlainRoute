# TCP and UDP proxy

Forward raw connections or datagrams without parsing HTTP. Each block listens on its own socket and has exactly one fixed destination. These blocks can run alone or alongside HTTP sites.

```text
tcp 5432 {
    proxy 127.0.0.1:15432
    timeout connect 3s
    timeout idle 300s
    limit connections 200
}

udp 127.0.0.1:5353 {
    proxy 127.0.0.1:1053
    timeout idle 10s
    limit connections 64
}
```

A bare port binds to IPv4 loopback. Use `0.0.0.0:5432` or `[::]:5432` explicitly to accept external traffic on the corresponding address family. Port 0 asks the operating system for an available listener. The startup output reports the bound address. The target accepts `host:port`, including bracketed IPv6. Plainroute resolves the destination when it loads the configuration. Reload to resolve it again.

HTTP authentication, access rules, logging, caching and TLS termination do not apply to these sockets. Restrict access with a firewall and backend authentication. The backend sees the proxy as its peer. TLS or other protocol data passes through unchanged.

## Session limits

- **TCP** relays both directions and supports half-close. The default connection timeout is five seconds. The default idle timeout is 300 seconds without activity in either direction. A listener accepts up to 1,024 concurrent connections by default. Excess connections close.
- **UDP** uses one connected upstream socket per client IP and source port. A listener allows up to 128 associations by default. Each expires after 30 seconds of inactivity. Extra clients or packets beyond two queued datagrams per association can be dropped.

Use positive `ms` or `s` durations up to 86,400 seconds. Set `limit connections` between 1 and 65,536 for each TCP listener, or 1 and 512 for each UDP listener.

## Reload and stop

A bind failure rejects the candidate configuration and leaves the previous listeners serving. Established TCP connections retain their original target. Changes to a UDP block reset its associations. Unchanged UDP blocks retain their client mappings. Shutdown closes UDP associations and allows TCP transfers to drain up to the configured shutdown timeout.
