<div class="cover">
<div class="cover-copy">

# Plainroute

Route HTTP and HTTPS traffic, balance requests across backends and serve static files with a Rust reverse proxy.

[Quick start →](quick-start.md) [Download v0.3.0 ↗](https://github.com/PlainRouteProject/PlainRoute/releases/tag/v0.3.0)

</div>
</div>

The sections on [conditional routing](advanced.md), [authentication](auth.md), [TCP and UDP](streams.md), [discovery](upstreams.md), [disk caching](content.md), [administration](admin.md) and [live upgrades](upgrade.md) describe the v0.4.0 source. Build from source to use those features with this guide.

## One host, two routes

A single configuration can serve your website and send API requests to a separate process. Save this as `plainroute.conf` next to your `public` directory.

```text
listen 127.0.0.1:8080

route example.test /api -> http://127.0.0.1:3000
route example.test / -> static ./public
```

| Request to `example.test` | Destination |
| --- | --- |
| `/api/users` | The backend at `127.0.0.1:3000/api/users` |
| `/apiary.svg` | The local file `public/apiary.svg` |
| `/` | The index page in `public` |

Plainroute picks the longest matching path on a segment boundary. See [route matching](routing.md) for wildcard routes and single-page apps.

## Where to go next

- **Starting locally?** [Run the bundled site](quick-start.md) without a backend, then add a route and reload.
- **Moving from Nginx?** [Check an existing configuration offline](migration.md) and review the generated draft.
- **Running multiple services?** [Group domains into sites](sites.md), [balance traffic](upstreams.md) and [monitor health](operations.md).
