# Operating Plainroute

Use the [local example](https://github.com/PlainRouteProject/PlainRoute/blob/main/plainroute.production.conf) with two HTTP services on ports 3000 and 3001. Check the file with the same environment and permissions as the service. Start it, then use `curl -H "Host: api.test" http://127.0.0.1:8080/ready`.

## Logs

```text
request_id on
log_format json
access_log logs/access.log
error_log logs/errors.log
log_rotate 100MiB keep 5
```

- Create the directory first and grant the service write access. Paths are relative to the main configuration. Each site can override either destination separately. The default access destination is buffered stdout. The error file receives request failures and responses at or above 400. Process diagnostics continue to use stderr.
- `log_format text` is the default. Choose `json` for one JSON object per line. Use `off` to suppress access entries while retaining a configured error file. Neither the query string nor request headers are fields. Paths can still contain private information.
- For a space-separated subset, use `log_format timestamp_ms request_id site method path status duration_ms`. Other fields include `host`, `client`, `upstream` and `error`. Prefer JSON for machine parsing.
- `request_id on` generates 32 hexadecimal characters from 16 random bytes for each HTTP request that reaches the request filter. Plainroute overwrites the incoming and upstream response `X-Request-ID`, including on a cache hit. The feature is off by default. Early TLS or HTTP parsing failures have no application request ID.
- Rotation happens before writing a line that would put a nonempty file over the threshold. A single line can exceed the threshold. `keep` accepts 1 through 100. Reserve the adjacent names `.1` through `.N` for backups, with `.1` the newest. Use a private directory per instance and only one rotation mechanism. File operations run on the blocking thread pool, and slow storage can delay request completion. No automatic compression or shipping is enabled.

## Probes and Prometheus

```text
health /live
ready /ready
metrics /metrics
```

The paths are optional and distinct. Restrict access to your monitoring network. These global endpoints share the regular listeners, with the same admission limits and client IP policy as other requests. Do not mount them on public listeners without appropriate access controls.

- `GET` and `HEAD` on the health path return 200 when the service can handle requests. Readiness also requires at least one available member in **each named pool**, including unused pools. It returns 503 while a pool is unavailable. Direct upstream URLs without pools do not participate. Use [active checks](upstreams.md) to verify reachability. Neither probe contacts the backend synchronously. Probes run before site redirects and rewrites.
- The [metrics endpoint](policy.md) runs after redirects and rewrites. Scrape it over the appropriate scheme with a matching host. `plainroute_site_requests_total{site,status}` counts responses. `plainroute_site_request_duration_seconds` is a histogram with `site` and cumulative `le` buckets. Each site's first configured name identifies all its aliases. Unrecognized hosts cannot create new series. Metrics for a removed site, a renamed primary or a site with collection disabled are discarded. Legacy routes contribute only to global totals.
- Import [grafana.json](grafana.json) into Grafana and select the Prometheus data source. Use a source scoped to the intended deployment. The panels show rates, connections, per-site p99, 5xx share and pool health. Site and pool graphs require those configuration blocks.

## Worker tuning

`upstream_idle 128` sets the idle upstream connection pool size per Pingora proxy instance, with separate instances for HTTP and cleartext HTTP/2 on each worker. The allowed range is 1 through 65536. This is a retention setting, separate from concurrent request limits. Changing it or `workers` requires a restart. Start with defaults and compare CPU, backend connections and tail latency under your traffic mix. See the [validation procedure](https://github.com/PlainRouteProject/PlainRoute/blob/main/benchmarks/validation.md).
