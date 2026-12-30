# Quick start

Serve the example site on your own machine, then change its URL without restarting the server. You need Docker with Linux containers or an [extracted release](releases.md#installing-a-release). Use an available TCP port, here 8080.

## Start the sample site

### With Docker

The image comes with a site and a working configuration. Start a temporary container and check its configuration.

```sh
docker run --rm -d --name plainroute-demo -p 127.0.0.1:8080:8080 miladsade96/plainroute:v0.3.0
docker exec plainroute-demo plainroute check
```

Open [localhost:8080](http://127.0.0.1:8080/). When you finish, stop the container.

```sh
docker stop -t 40 plainroute-demo
```

To proxy your own service from a container, follow [Proxy an application](docker-hub.md#proxy-an-application). For the rest of this walkthrough, use the extracted release with the container stopped.

### With a Linux or Windows binary

Open a terminal in the extracted directory. On Windows, use `./plainroute.exe` in place of `./plainroute`. Validate the sample and leave the second command running.

```sh
./plainroute check plainroute.static.conf
./plainroute run plainroute.static.conf
```

In a second terminal in the same directory, request the home page. On Windows, use `curl.exe` for the HTTP examples.

```sh
curl -I http://127.0.0.1:8080/
```

Expect `200 OK`. If the server cannot bind, check whether another process is using port 8080.

## Change a route

Save the following in `plainroute.static.conf`. The path to `public` is relative to that file.

```text
listen 127.0.0.1:8080
route * /demo -> static ./public
```

Validate and reload using the same configuration path.

```sh
./plainroute check plainroute.static.conf
./plainroute reload plainroute.static.conf
curl -I http://127.0.0.1:8080/demo/
curl -I http://127.0.0.1:8080/
```

The site now responds at `/demo/` with status 200. The old path returns 404. If a reload fails, Plainroute keeps serving the previous configuration. Restore `route * / -> static ./public` to return to the original path.

## Stop the server

```sh
./plainroute stop plainroute.static.conf
```

Next, [add a reverse proxy route](routing.md) or [configure multiple domains](sites.md).
