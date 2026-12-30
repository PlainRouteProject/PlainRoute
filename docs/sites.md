# Multiple sites in one process

Start with [plainroute.sites.conf](https://github.com/PlainRouteProject/PlainRoute/blob/main/plainroute.sites.conf). It uses a loopback listener and the bundled public directory. Only the API route needs a running backend.

```sh
plainroute check plainroute.sites.conf
plainroute run plainroute.sites.conf
# In another terminal
curl -i -H 'Host: www.docs.test' http://127.0.0.1:8080/
```

## Domains, aliases and routes

Each block starts with one or more exact DNS names. Put each directive on a separate line and close the block with `}`. A `#` starts a comment. Relative paths resolve from the configuration file's directory. Keep paths free of spaces and `#`.

```text
listen 0.0.0.0:80 http
listen [::]:80 http
listen 0.0.0.0:443 https
listen [::]:443 https

limit body 1MiB
timeout connect 5s
timeout read 30s
timeout write 30s

site app.example.com www.example.com {
    https certs/web.pem certs/web.key
    static public spa
    route /api -> http://127.0.0.1:3000
    preserve_host name
    response_header X-Content-Type-Options nosniff
}

site files.example.com {
    https certs/files.pem certs/files.key
    proxy http://127.0.0.1:3001
    ip ipv4
    limit body 64MiB
    timeout read 300s
    timeout write 300s
    access_log logs/files.access.log
    error_log logs/files.error.log
}

site * {
    http_only on
    static public index index.html index.htm
}
```

- A `proxy` or `static` line is short for a route at `/`. You can also use only explicit `route /path -> target` lines. Targets accept the same [upstreams and named pools](upstreams.md) as top-level routes. Use a named pool to share balancing and health state.
- Host matching ignores case and the client port. Aliases share settings. A named site owns its entire path space. An unmatched path returns 404, even with a wildcard route. `site *` handles unknown hosts and cannot configure a certificate or a host-based HTTPS redirect.
- Existing top-level routes can coexist with sites for other hosts. Put all routes for a given name inside its block. Duplicate names and duplicate paths fail validation.
- Each site inherits top-level [path rules](policy.md). A local rule overrides the same source prefix. The longest matching prefix wins and a rewrite runs once. A site may use `rewrite /v1 -> /api` or `redirect /old -> /new 308`.
- Directory requests look for `index.html` by default. `static public index index.html index.htm` checks the listed names in order. `static public spa` uses the root `index.html` as the SPA fallback. Missing files outside that mode return 404.

## HTTPS and address families

With sites and no explicit `listen`, Plainroute opens IPv4 port 80 and adds IPv4 port 443 when certificates are configured. Once you add a listener, list every address and protocol you need. IPv6 listeners are IPv6-only. The sample above serves both families on both ports.

`ip ipv4`, `ip ipv6` or `ip both` (default) selects the incoming address family per site. `http_only on` restricts a site to plaintext HTTP. These checks return 404 at request time. TLS handshakes and certificate selection happen first. Use [allow and block](policy.md) for client IP rules.

`https chain.pem key.pem` selects a certificate by SNI. Its leaf must cover every name in the block. Each `https` directive enables a 301 redirect for plaintext requests to the matching configured name. The path and query survive. The client-supplied port is dropped.

| Site directive | Effect |
| --- | --- |
| `redirect https` | Send HTTP to HTTPS on the same configured name, even if TLS is managed separately. |
| `redirect https:8443 308` | Specify a public port and status. Supported codes are 301, 302, 303, 307 and 308. |
| `redirect https off` | Serve both protocols without the automatic redirect. |

The redirect runs after admission checks and before path rules. A fixed `redirect / -> https://www.example.com` still works. Plainroute does not expand Nginx variables.

### Automatic certificates

```text
acme_email ops@example.com

site app.example.com www.example.com {
    https auto staging
    proxy http://127.0.0.1:3000
}

site api.example.com {
    https auto api-team@example.com staging
    proxy http://127.0.0.1:3001
}
```

This example creates three independent orders with separate keys, storage and renewal schedules. A site can override the optional global contact. Unchanged names keep their renewal tasks during reload. Removing a name stops its task and retains the files. A file-based site and an automatic site can share a listener.

Before running, review the [ACME requirements](listeners.md#automatic-https-with-lets-encrypt), including subscriber terms, DNS, public TCP 443, and persistent private storage. Use staging first. Removing `staging` selects production and a separate cache. `check` does not place orders. For externally managed certificates, keep the file-based syntax and run `check` and `reload` after renewal.

## Limits, headers and logs

Site timeouts override the upstream connection, read and write settings independently. Use positive durations such as `500ms` and `90s`. A site inherits the global body limit unless it sets `limit body 64MiB` or `limit body unlimited`. Declared and streamed bodies are checked. Earlier chunks may have reached the backend before a streaming rejection. Rate and connection limits remain process-wide.

```text
site api.example.com {
    proxy http://127.0.0.1:3000
    preserve_host name
    request_header X-Environment staging
    request_header X-Internal -
    response_header X-Frame-Options DENY
    response_header X-Powered-By -
}
```

| Mode | Upstream Host | X-Forwarded-Host |
| --- | --- | --- |
| `preserve_host off` (default) | Selected upstream | Incoming authority |
| `preserve_host on` | Incoming authority including an explicit port | Incoming authority |
| `preserve_host name` | Lowercase site name or matched alias without port | Same normalized name |

Plainroute rebuilds forwarding headers from the connection. Sites also send `X-Real-IP` for the effective client (the direct peer unless [trusted proxies](policy.md#trusted-proxies) are configured) and `X-Forwarded-Port` for the local port. An outer proxy or container port mapping can change what Plainroute sees. Verify generated application links and client addresses in the intended deployment.

Header values are literal. A single dash removes a field. Each field can be changed once per direction. Framing, upgrades, encodings and request forwarding fields are reserved. WebSocket upgrades are automatic. Response edits also apply to static files, local redirects, [cache hits](content.md) and generated errors after site selection.

The default access log goes to stdout. `access_log` sends that site's records to a file instead. `error_log` also records failed requests and responses with status 400 or above. Process and ACME messages stay on stderr. File records include a Unix timestamp in milliseconds, client address, method, host, path, status, upstream, duration and error type. Query strings, headers and bodies are omitted.

Create private log directories outside static roots. The service must have permission to append. `check` checks directories without creating files. Startup and reload open log files before activating new routes. Reload after rotating logs.

## Migration checks

1. Run `plainroute check` with the intended paths and service identity. Confirm that loopback upstreams run in the same network namespace.
2. On an isolated listener, verify each name, alias, redirect, TLS chain, application header, upload boundary and WebSocket endpoint. Check unknown hosts and each address family separately.
3. Exercise login, callbacks and long-lived operations against staging backends. Reload certificates during testing and confirm that a failed reload leaves the previous configuration active.
4. Switch one service at a time. Keep the previous proxy configuration available until health, error logs and application behavior are verified.
