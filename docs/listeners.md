# HTTP and HTTPS listeners

Use a separate `listen` line for each address. These listeners share the route
table, policies, workers, and certificates.

```text
listen 0.0.0.0:80 http
listen 0.0.0.0:443 https

tls certs/www-chain.pem certs/www-key.pem
sni api.example.com certs/api-chain.pem certs/api-key.pem

route www.example.com / -> static site
route api.example.com / -> http://127.0.0.1:3000
```

- Addresses use an IP literal and port. Use brackets around IPv6 addresses,
  such as `listen [::1]:8443 https`. Port `0` asks the OS for a free port.
  Startup prints the actual address for each listener in configuration order.
  IPv6 sockets accept IPv6 only. Add an IPv4 listener on the same port for
  dual-stack service. This applies to both TCP and HTTP/3 over UDP.
- A plain `listen 127.0.0.1:8080` retains the single-listener syntax.
  It uses HTTPS when certificates are configured and no other listener
  explicitly specifies `https`. Otherwise it uses HTTP. Specify both
  protocols explicitly when mixing HTTP and HTTPS for clarity.
- HTTP supports HTTP/1.x and prior-knowledge HTTP/2 (h2c). HTTPS negotiates
  HTTP/2 or HTTP/1.1 using ALPN. Enable HTTP/3 separately with `http3 on`.
- To send HTTP clients to one canonical HTTPS origin, add
  `redirect / -> https://www.example.com`. This preserves the path and query.
  The rule applies only to HTTP. It would also redirect API requests in
  the two-domain example above, so use it when the hosts share a destination.

## Select a certificate by domain

The `tls` line sets a default certificate for clients that omit SNI or send an
unrecognized name. Each `sni` line specifies an exact DNS hostname, matched
without regard to case. Its certificate must cover that hostname. You can omit
`tls` and use only `sni` entries to reject TLS handshakes with missing or
unknown names. After the handshake, HTTP routing still uses the request host.

Supply a PEM certificate chain with the leaf first and an unencrypted PEM
private key. Paths are relative to the configuration file. Keep keys outside
all static roots and restrict access to the service account.

## Reload safely

After replacing a key and certificate pair or changing a listener, run

```sh
plainroute check plainroute.conf
plainroute reload plainroute.conf
```

`check` validates the configuration and certificate files without binding ports.
`reload` also rereads certificates when the configuration text has not
changed. Automatic file watching tracks changes to the configuration text.

Plainroute reuses unchanged TCP sockets and binds new TCP addresses before
publishing the new configuration. A bind error or invalid certificate leaves
the previous configuration serving traffic. Existing TLS sessions may finish
using the old certificate. New connections receive the updated certificate.
Plaintext keep-alives cannot continue over a port converted to HTTPS.

## Automatic HTTPS with Let's Encrypt

Use [site blocks](sites.md) with `https auto staging` for independent
orders and renewals per domain and alias. The top-level `tls auto` syntax
below configures one default certificate. Both forms can coexist with
file-based SNI for other names. Each name may have only one certificate
source. Replace the domain and contact email with your own before testing.

```text
listen 0.0.0.0:443 https
tls auto www.example.com ops@example.com staging
route www.example.com / -> http://127.0.0.1:3000
```

1. Review the [Let's Encrypt subscriber agreement](https://letsencrypt.org/repository/).
   Enabling automatic issuance authorizes the ACME client to accept the
   service terms during account registration.
2. Point public DNS at the server. Public TCP port 443 must reach this
   Plainroute instance with TLS intact. If you publish both A and AAAA
   records, test both paths. [TLS-ALPN-01](https://letsencrypt.org/docs/challenge-types/#tls-alpn-01)
   uses a dedicated handshake and does not support wildcard names.
3. Give the service a private, persistent, writable directory outside any
   static root. Set `PLAINROUTE_ACME_DIR` to an absolute path, or use the
   default `.plainroute-acme` directory beside the configuration file. Mount
   it on persistent storage in containers. It contains private keys.
4. Run `plainroute check` to validate settings offline. Start the server and
   watch stderr for the ACME certificate installation message. A new domain
   cannot complete regular TLS handshakes until its first certificate is ready.
5. The [staging environment](https://letsencrypt.org/docs/staging-environment/)
   issues certificates that browsers do not normally trust. Once the challenge
   works, remove `staging` and reload to request a production certificate.
   The two environments have separate caches.

The ACME client schedules renewal automatically and retries failed orders.
A failed order, invalid replacement key pair, or failed write leaves the
last installed certificate active. Monitor expiry and the ACME log messages
so you can resolve DNS, connectivity, or storage problems before expiry.
Unrelated reloads preserve any order in progress.


## HTTP/3

Add `http3 on` to a configuration with an HTTPS listener. Each secure address also listens on UDP at its TCP port. Permit both transports through your firewall. If UDP binding fails, TCP service continues and the affected listener omits the HTTP/3 advertisement. Retry by reloading after the port becomes available. The default is `http3 off`.

Plainroute advertises available QUIC endpoints in `Alt-Svc` on HTTPS content responses for five minutes. It handles QUIC with TLS 1.3 on the control runtime. A flow-controlled in-memory HTTP/2 connection carries streams to the same request handlers, so proxy routing, limits, IP checks, caching and static files see the original client address and HTTPS scheme. QUIC migration and early data are disabled. Upstream connections use HTTP/1.1 or HTTP/2. Use a curl build with HTTP/3 support to verify the UDP path.

```sh
curl --http3-only https://www.example.com/
curl --http2 https://www.example.com/
```
