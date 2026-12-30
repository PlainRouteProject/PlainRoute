![Plainroute tunnel logo](https://raw.githubusercontent.com/PlainRouteProject/PlainRoute/main/docs/assets/plainroute.png)
# Plainroute

Rust reverse proxy and static file server with automatic HTTPS, HTTP/3 and load balancing.

**[Plainroute documentation](https://plainrouteproject.github.io/PlainRoute/)**

Use a plain text configuration file to route requests by host and path, serve a website or balance traffic across healthy backends. Plainroute also supports HTTP/2, WebSocket and gRPC. You can validate changes before reloading.

## Try it locally

The image includes a sample site, so you can start without a backend. Pull the image and check the bundled configuration without opening a port.

```sh
docker pull miladsade96/plainroute:latest
docker run --rm --network none miladsade96/plainroute:latest check
```

Once you see `configuration OK`, start the server and request the sample page.

```sh
docker run -d --name plainroute -p 127.0.0.1:8080:8080 miladsade96/plainroute:latest
curl -f http://127.0.0.1:8080/
```

Open [http://127.0.0.1:8080](http://127.0.0.1:8080/) in your browser. To remove the sample container, run `docker stop -t 40 plainroute` followed by `docker rm plainroute`.

## Choose a tag

The image targets **Linux x86-64** (`linux/amd64`).

- `latest` tracks the highest stable [GitHub release](https://github.com/PlainRouteProject/PlainRoute/releases).
- A version tag such as `v0.2.1` keeps deployments on a specific release. For an exact image, pin the digest from the [Tags page](https://hub.docker.com/r/miladsade96/plainroute/tags).

## Proxy an application

Suppose your backend is reachable as `api:3000` on a Docker network called `app-net`. Save these two lines as `config/plainroute.conf`.

```text
listen 0.0.0.0:8080
route * / -> http://api:3000
```

With the backend running and the sample container removed, start Plainroute from the directory containing `config/`.

```sh
docker run -d --name plainroute --network app-net \
  -p 127.0.0.1:8080:8080 \
  -v "$PWD/config:/etc/plainroute:ro" \
  -v plainroute-state:/var/lib/plainroute \
  miladsade96/plainroute:latest
curl -f http://127.0.0.1:8080/
```

Mount the whole configuration directory so file replacements are visible. After editing `plainroute.conf`, validate it before reloading.

```sh
docker exec plainroute plainroute check && docker exec plainroute plainroute reload
```

The process runs as UID and GID `10001`. Give it read access to configuration, certificates and site files. Keep the state volume writable for automatic HTTPS. To serve your own site, mount its directory at `/srv/plainroute:ro` and use `route * / -> static /srv/plainroute`.

## Serve multiple domains

Starting with [v0.2.0](https://github.com/PlainRouteProject/PlainRoute/releases/tag/v0.2.0), you can give each application its own limits, headers and aliases. On the same Docker network as above, replace `config/plainroute.conf` with this example and run the check and reload commands again.

```text
listen 0.0.0.0:8080

site docs.test www.docs.test {
    static /srv/plainroute
    response_header X-Site docs
}

site api.test {
    proxy http://api:3000
    preserve_host name
    limit body 64MiB
}
```

The first request serves the bundled site with an `X-Site: docs` header. The second goes to the API with `Host: api.test`.

```sh
curl -i -H 'Host: www.docs.test' http://127.0.0.1:8080/
curl -i -H 'Host: api.test' http://127.0.0.1:8080/
```

## Documentation

- [Configuration and examples](https://github.com/PlainRouteProject/PlainRoute#readme)
- [Docker deployment and upgrades](https://github.com/PlainRouteProject/PlainRoute/blob/main/deploy/README.md#docker)
- [Sites, per-domain certificates and logs](https://github.com/PlainRouteProject/PlainRoute/blob/main/docs/sites.md)
- [TLS, SNI and HTTP/3](https://github.com/PlainRouteProject/PlainRoute/blob/main/docs/listeners.md)
- [Upstreams, health checks and load balancing](https://github.com/PlainRouteProject/PlainRoute/blob/main/docs/upstreams.md)
- [Report an issue](https://github.com/PlainRouteProject/PlainRoute/issues)
