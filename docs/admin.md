# Admin API and dashboard

The optional admin server is disabled by default. It runs on a separate loopback HTTP address. Enable it by creating a private token file next to the main configuration. This Linux example refuses to overwrite an existing file.

```sh
(umask 077 && set -C && openssl rand -hex 32 > admin.key)
```

Add the following top-level line, then check the configuration and restart Plainroute.

```text
admin 127.0.0.1:9090 token_file admin.key
```

The token must contain 32 to 256 visible ASCII characters with an optional final newline. Generate a random secret and make it readable only by the operator and service account. Keep it outside static directories and version control. Replacing the token file and running `plainroute reload` rotates it. A failed reload leaves the old token valid. Changing the listener address or enabling or disabling the console requires a restart.

## Console

Open `http://127.0.0.1:9090/` on the server. For a remote server, use an SSH tunnel to that same loopback address and port.

```sh
ssh -N -L 127.0.0.1:9090:127.0.0.1:9090 operator@server
```

The sign-in page and its assets are public on this local socket. Paste the token to request status. The console keeps the token in memory, refreshes every five seconds and asks before reloading or clearing the cache. Sign out after use. The chart estimates request rates from successive samples. Use the load test for precise throughput measurements.

## API

Each API call needs an `Authorization: Bearer <token>` header. Use the configured loopback address or `localhost` with its port. The listener rejects cross-origin browser requests, queries and request bodies. Keep the listener private. Do not publish it through a public HTTP route.

| Method | Path | Result |
| --- | --- | --- |
| GET | `/api/status` | Read the current generation, uptime, HTTP counters, process RSS, listeners, sites, routes and pool health. |
| POST | `/api/reload` | Load the main file and validate before replacing the running configuration. |
| POST | `/api/cache/purge` | Invalidate all entries in the active shared cache. |

```sh
curl -fsS -H "Authorization: Bearer $(cat admin.key)" http://127.0.0.1:9090/api/status
```

Commands return `{"ok":true}` on success. A rejected reload returns 409. See the server log for the validation error. Invalid credentials return 401. There is no remote stop or binary upload endpoint.

HTTP counters span reloads and reset when a new process starts. Errors count 5xx responses and requests without a final status. Direct upstream URLs are separate from named pools. Raw TCP and UDP sessions are outside the HTTP counters.
