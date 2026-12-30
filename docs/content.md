# Compression and caching

Both features are off by default. Each directive is optional and applies to all routes.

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
- **Invalidation** clears all entries after a successful or redirected upstream write, including other URLs that might be affected. A configuration reload also starts a fresh cache.
- **Limits** are 1,024 entries, a 16 MiB budget for stored payloads, keys and headers, and 1 MiB per body before and after compression. Up to 16 responses can fill the cache simultaneously. Extra requests continue without waiting for space. Least recently used entries are evicted first.
