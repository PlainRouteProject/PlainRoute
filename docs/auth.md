# Authentication

Use one `auth` directive in a site or a route block. Apply site authentication to protect all applications on that site. Use route authentication when only one destination needs a check. Use HTTPS for clients sending passwords, session cookies or tokens.

Site authentication runs after health and readiness probes and the HTTP-to-HTTPS upgrade, before site path rules. Route authentication runs after rewriting, when the destination is known. When both are present the request must pass both checks. A failed check ends the request instead of trying a fallback. A global metrics endpoint is evaluated before route lookup, so restrict its network access separately.

For sites that use route authentication, the effective path must be unambiguous. Repeated slashes, backslashes, semicolons, dot segments, trailing dots or spaces, and percent-encoded ASCII other than interior spaces return 400. Keep public and private files in separate roots. Use site authentication when a backend folds case or treats multiple paths as equivalent.

Authenticated routes bypass Plainroute's shared content cache. Plainroute removes the client's `Authorization` header before applying site header edits and sending the request upstream. Cookies still reach the application unless a header rule removes them.

## Basic

```text
site staff.example.com {
    https certs/staff.pem certs/staff.key
    auth basic secrets/users
    proxy http://127.0.0.1:3000
}
```

The password file contains one `username:hash` per line. Generate a salted Argon2id PHC string for each password. Keep this file readable only by the service account and its administrators, outside the static root. For example, on a machine with Python and [argon2-cffi](https://argon2-cffi.readthedocs.io/) installed, run the following in the directory containing the main configuration. The command creates a new file and prompts without echoing the password.

```sh
mkdir -p secrets
umask 077
python3 - <<'PY'
from argon2 import PasswordHasher
from getpass import getpass

password = getpass("Password for operator: ")
if not password:
    raise SystemExit("Empty passwords are not allowed")
with open("secrets/users", "x", encoding="utf-8") as users:
    print("operator:" + PasswordHasher().hash(password), file=users)
PY
```

Passwords and usernames use UTF-8. Usernames must be unique and cannot include colons or whitespace. Blank lines and lines beginning with `#` are ignored. Use Argon2id version 19 with 8192–65536 KiB, 2–10 iterations, 1–8 lanes, a salt of at least 8 bytes and a hash of at least 16 bytes. Two password verifications can run concurrently across the process. Further simultaneous checks receive 503. Use this method for low-volume access.

Run `plainroute check plainroute.conf` and `plainroute reload plainroute.conf` after rotating the password file or local verification keys. Relative paths start at the main configuration directory.

## JWT bearer tokens

```text
site api.example.com {
    https certs/api.pem certs/api.key
    auth jwt https://id.example.com/keys issuer https://id.example.com audience orders
    proxy http://127.0.0.1:3000
}
```

The verifier expects `Authorization: Bearer <token>`. It matches the token's `kid` against a configured JSON Web Key Set (JWKS) and verifies the signature, exact issuer, audience membership, expiration and optional not-before timestamp. Use Unix seconds for `exp` and `nbf`. There is no clock skew allowance. Supported public signing keys are RS256 (2048–4096 bits), ES256 (P-256) and EdDSA (Ed25519). Provide a distinct key ID for each signing key. Never distribute private keys in the JWKS.

For offline validation, replace the URL with a file such as `secrets/keys.json`. Remote sets are fetched on demand, capped at 1 MiB and cached for five minutes. An unknown key can trigger an earlier refresh, limited to one fetch per 15 seconds. Publish new keys ahead of rotation. Expired key sets cannot authorize requests if refreshing fails. Checking the configuration validates the remote URL without making a network request.

## Forward authentication

```text
site example.com {
    https certs/site.pem certs/site.key
    route /staff {
        auth forward http://127.0.0.1:9000/check
        proxy http://127.0.0.1:3000
    }
    static public
}
```

Each matching request sends a GET to the configured endpoint with the incoming `Authorization` and `Cookie` headers, and proxy-generated `X-Forwarded-Method`, `X-Forwarded-Host`, `X-Forwarded-Proto` and `X-Forwarded-Uri` (effective path and query). Keep credentials out of query strings. The check omits the body. The endpoint must be trusted and reachable independently of the protected route.

A 2xx response permits access. The client receives 401 or 403 for an explicit denial. Other status codes, connection failures and timeouts result in 503. Plainroute passes a 401 challenge through but does not copy identity headers from the verifier. Applications should ignore or remove client-provided identity headers with [request header rules](sites.md#limits-headers-and-logs).

Both forward authentication and remote JWKS require HTTPS with a trusted public certificate or HTTP on a literal loopback address. Plainroute follows no redirects and allows up to three seconds for each request.
