# Conditional routes

Available in the v0.4.0 source. The short `route /path -> backend` form still works. Use a block to add request conditions, authentication or a proxy cache policy.

```text
listen 127.0.0.1:8080
site example.test {
    route /catalog {
        method GET HEAD
        header X-Tier preview
        query lang en
        cache 30s
        proxy http://127.0.0.1:3002
    }

    route regex ^/items/[0-9]+$ {
        proxy http://127.0.0.1:3001
    }

    proxy http://127.0.0.1:3000
}
```

With this configuration, the following request goes to port 3002. Omit the header or change the language and it goes to 3000.

```sh
curl -H 'Host: example.test' -H 'X-Tier: preview' 'http://127.0.0.1:8080/catalog?lang=en'
```

## How matching works

1. Select the site and apply its rewrite rules. Look at the resulting path, excluding the query string.
2. Try explicit prefixes longer than `/` in descending length. A prefix ends at a path boundary. For example, `/api` matches `/api/items` and skips `/apix`.
3. Try regex routes in file order. Plainroute compiles patterns when loading the configuration. Use anchors for full paths. Patterns occupy one token and use Rust regex syntax. Capture substitution is unavailable. Use a proxy destination for a regex route.
4. Try root routes. At the same literal prefix, conditional blocks run in file order before the unconditional fallback. A miss without a fallback returns 404.

All conditions in a block must match. A method line accepts any of the listed methods. Header names are case insensitive. Values are exact and case sensitive. Query parameters use form decoding, including percent escapes and `+` for spaces. A missing or repeated value for a tested name fails that condition.

Each block needs one destination. Use `proxy` with a URL or pool name, or `static` for a literal prefix. A route can specify [authentication](auth.md) and a proxy can override its [cache lifetime](content.md). A failed authentication check stops processing. A condition alone only selects a route. Use site authentication to protect all fallbacks.
