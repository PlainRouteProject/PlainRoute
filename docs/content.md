# Compression and caching

Compression and caching are opt-in. Use top-level settings as defaults and override caching inside an individual proxy route when needed.

```text
listen 127.0.0.1:8080
compress brotli gzip
cache 60s

route * /api -> http://127.0.0.1:3000
route * / -> static ./public
```

With the [example site](https://github.com/PlainRouteProject/PlainRoute/blob/main/public/index.html) and the config file in the project root, run this request twice to check compression and cache reuse.

```sh
curl -sS -H 'Accept-Encoding: gzip' -D - -o /dev/null http://127.0.0.1:8080/
```

Look for `Content-Encoding: gzip` and `Vary: Accept-Encoding`. The second response includes an `Age` header, which may be zero for an immediate hit.

## Compression

Use `compress gzip`, `compress brotli` or list both formats once. Plainroute follows the client's `Accept-Encoding` preferences, including quality weights, exclusions and wildcards. The configured order breaks ties. Brotli uses the HTTP coding `br`. Clients that omit the header receive the original representation.

Eligible responses have status 200, a known length of at least 256 bytes and a text, JSON, XML, JavaScript or WebAssembly media type. Plainroute compresses incrementally. It leaves existing content encodings, protected digests and `Cache-Control: no-transform` untouched. A compressed representation drops the original ETag and length. A `HEAD` response describes the selected representation without sending a body.

Both features bypass range requests, upgrades, gRPC, event streams and unknown-length responses. Proxy requests with credentials or cookies and responses marked private or setting cookies also bypass both features.

Custom [site](sites.md) request headers bypass the proxy cache. Response edits to `Cache-Control`, `Vary`, `Set-Cookie`, `Expires` or `Pragma` bypass both static and proxy caches. Eligible responses can still be compressed. Plainroute skips compression when a rule sets credentials, cookies or `no-transform`, or changes the response `Vary` field. Other response edits, such as a custom `X-Site`, apply on both misses and hits.

## Shared cache

Use `cache 60s` for a one-minute limit or `cache 500ms` for half a second. A zero or negative duration fails configuration validation. Plainroute stores complete, nonempty 200 responses to bodyless `GET` requests. A hit includes the current `Age` in seconds.

- **Static files** must still pass path and access checks. Each lookup checks modification time, length and the selected index filename. Reload after deploying replacements that preserve timestamps and lengths.
- **Upstream responses** must explicitly allow reuse via `s-maxage`, `max-age`, `Expires` or `public`. The shared lifetime takes precedence over the client lifetime. Plainroute caps it at the configured duration and includes elapsed time from `Date` and `Age`. An expired entry triggers a new fetch. Responses marked `private`, `no-cache` or `no-store` are never stored. Mark personalized responses `private, no-store`.
- **Variants** have separate keys for scheme, host, listener port, HTTP version, effective request target including query, `Accept`, `Accept-Language`, `Accept-Encoding` and `Origin`. Any additional `Vary` field or `Vary: *` prevents storage.
- **Request controls** bypass the cache for conditional requests and requests with `Pragma` or `Cache-Control`. An exception is `Cache-Control: only-if-cached` on proxy GETs, which returns an existing fresh hit or 504. A client refresh such as `Cache-Control: no-cache` drops the matching entry. A `no-store` request bypasses reads and writes.
- **Invalidation** clears all entries after a successful or redirected upstream write, including other URLs that might be affected. A configuration reload also starts a fresh memory cache.
- **Memory limits** are 1,024 entries, a 16 MiB budget for stored payloads, keys and headers, and 1 MiB per body before and after compression. Up to 16 responses can fill the cache simultaneously. Extra requests continue without waiting for space. Least recently used entries are evicted first.

## Persistent cache

Use a dedicated writable directory outside website roots. This example can keep shared upstream responses for five minutes. It can reuse a recently expired response for up to another 30 seconds if the backend fails.

```text
listen 127.0.0.1:8080
cache 5m
cache_disk ./state/cache 256MiB
cache_stale 30s

site example.test {
    route /catalog {
        cache 30s
        proxy http://127.0.0.1:3000
    }
    route /account {
        cache off
        proxy http://127.0.0.1:3000
    }
    proxy http://127.0.0.1:3000
}
```

- Durations accept `ms`, `s`, `m` and `h`. The two options work independently and require caching to be configured. A proxy route can specify its own `cache 30s` or `cache off`. Keep caching disabled for personalized content. Authenticated routes bypass shared storage.
- `cache_disk` stores eligible proxy responses in a SQLite database named `.plainroute-cache.sqlite`. Static files keep using memory. Relative directories resolve against the configuration directory. Validation creates the directory and database if missing. The response headers and payload are stored in plaintext. Restrict access to the service account.
- The size limits database pages, including indexes, with a minimum budget of 1 MiB. Allow separate room for temporary transaction files. When full, Plainroute evicts older rows in batches. A full worker queue can skip lookups or fills. Oversized responses still reach the client. To shrink below the current file size, select an empty directory.
- A restart or reload with the same expanded configuration can reuse unexpired entries. Changing the expanded configuration, route, host, port or request variant isolates the new responses. Reverting a configuration can make its previous entries available again. Purge on backend ownership changes.
- `cache_stale` applies to eligible shared GET responses on connection failures, timeouts, an unavailable pool or upstream HTTP 500, 502, 503 or 504. The proxy tries the backend first. A stale hit has `Age`, `X-Plainroute-Cache: stale` and `Cache-Control: no-store`. The origin's `stale-if-error` can shorten the window. Responses with `must-revalidate`, `proxy-revalidate` or `s-maxage` cannot be served stale. A cache-only request still requires a fresh response.

## Purging cached responses

With the management listener enabled, send a POST request using the admin bearer token. This invalidates every variant and prevents an in-flight fill from repopulating the previous generation. The database reuses free pages after a purge.

```sh
curl -fsS -X POST -H "Authorization: Bearer $PLAINROUTE_ADMIN_TOKEN" \
  http://127.0.0.1:9090/api/cache/purge
```
