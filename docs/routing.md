# Routes and static files

A route matches a request host and a path prefix. Put the backend URL or a static directory after the arrow.

```text
listen 127.0.0.1:8080
route example.test / -> http://127.0.0.1:3000
route example.test /api -> http://127.0.0.1:3001
route * / -> http://127.0.0.1:3002
```

For `example.test`, requests to `/api` and `/api/users` go to port 3001. A request to `/apix` goes to port 3000. The wildcard route handles other hosts. A request without a matching route gets a 404.

## Check the selected backend

Start HTTP services on the three ports and save the configuration as `plainroute.conf`. Run `plainroute run plainroute.conf`, then send these requests in another terminal. Look for each port in the access log's `upstream` field.

```sh
curl -H "Host: example.test" http://127.0.0.1:8080/api/users
curl -H "Host: example.test" http://127.0.0.1:8080/apix
curl -H "Host: other.test" http://127.0.0.1:8080/
```

Use [site blocks](sites.md) to group aliases and set headers for a backend. Use a [rewrite](policy.md#path-handling) to change the path before forwarding it.

## Static files

{{#include ../README.md:static-files}}
