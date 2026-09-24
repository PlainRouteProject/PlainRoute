# Plainroute

Plainroute is an early Rust HTTP reverse proxy with a small, readable configuration format.

```text
listen 127.0.0.1:8080
route example.test / -> http://127.0.0.1:3000
route example.test /api -> http://127.0.0.1:3001
route * / -> http://127.0.0.1:3002
```

The most specific host and then the longest matching path win. A path `/api` matches `/api` and `/api/users`, but not `/apix`. Plainroute forwards the original request path and sets `Host` to the selected upstream's host and port. Requests with no matching route receive HTTP 404.

With a local Rust toolchain, CMake, and the Visual Studio C++ Build Tools on Windows, use Cargo directly:

```powershell
cargo test --locked
cargo run --locked -- check plainroute.conf
cargo run --locked
```

Running the binary without arguments loads `plainroute.conf` from the current directory and starts the proxy. `check` validates the configuration without starting it. Both `check` and `run` accept an optional configuration path.

The native Windows smoke test starts a temporary backend in Docker, forwards one request through Plainroute, verifies an unmatched host gets 404, and cleans up:

```powershell
.\scripts\smoke-native.ps1
```

You can also build and run through Docker Desktop without native build tools:

```powershell
.\scripts\dev.ps1 test
.\scripts\dev.ps1 check
.\scripts\dev.ps1 run
```

The Docker `run` command uses `plainroute.docker.conf`, publishes port 8080 on the Windows loopback interface, and forwards matching requests to an app on the Windows host at port 3000. Start that app before sending a request with `Host: example.test`. `./scripts/dev.ps1 smoke` starts a temporary NGINX backend and checks both a successful route and a 404 response.

For a quick local test, start a backend on port 3000 and send a request with `Host: example.test` to port 8080. The supplied configuration uses the loopback interface, so it is not exposed on other network interfaces.

This first version accepts one `listen` address and HTTP upstreams. It resolves upstream hostnames when the configuration loads. TLS, configuration reload, load balancing, and static-file serving are future work.
