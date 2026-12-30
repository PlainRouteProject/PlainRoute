# v0.3.0 validation

The final local Rust suite passed on Linux (34 unit and 101 integration tests) and Windows (33 unit and 99 integration tests). Both platforms passed Clippy with warnings denied. The bundled examples were checked locally with a temporary certificate for the HTTPS example. The local Docker image passed its entrypoint, reload and shutdown checks.

## Throughput

**The 100,000 successful requests/s median goal remains open.** Six 30-second trials of v0.3.0 with 256 persistent clients produced 77,841, 91,375, 79,688, 97,586, 100,777, 97,357 successful requests/s in order. All 16,340,670 responses matched the expected status, length and bytes. The backend received the same number of requests. The best 30-second trial reached 100,777 RPS. The combined median was 5.6% below target.

Each row below gives medians. CPU is expressed in logical cores, and RSS is the end-of-trial sample. [Raw observations](v030.jsonl) include the control runs and the full concurrency sweep.

| Build | Clients | Successful RPS | p50 ms | p95 ms | p99 ms | Proxy cores | Driver + origin cores | RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| v0.2.1 (3 trials) | 24 | 63,652 | 0.341 | 0.755 | 1.085 | 4.16 | 4.06 | 21.1 |
| v0.3.0 (3 trials) | 24 | 49,335 | 0.423 | 1.019 | 1.718 | 3.88 | 3.80 | 23.0 |
| v0.2.1 (3 trials) | 256 | 74,101 | 2.601 | 8.875 | 14.488 | 6.01 | 4.15 | 33.2 |
| v0.3.0 (first 3) | 256 | 79,688 | 2.495 | 8.032 | 11.980 | 5.81 | 4.14 | 35.1 |
| v0.3.0 (second 3) | 256 | 97,586 | 2.052 | 6.455 | 9.966 | 6.19 | 4.36 | 35.2 |
| v0.3.0 (all 6) | 256 | 94,366 | 2.139 | 6.694 | 10.271 | 6.12 | 4.28 | 35.2 |

At 256 clients the v0.2.1 control ranged from 65,448 to 100,283 RPS. The wide range prompted a second set of candidate runs. The first candidate series preceded this control, the second followed it. A low-rate, isolated soak ran during the high-concurrency v0.2.1 control and second candidate series. All runs shared the same host, and the measurements cannot isolate the effect of an individual code change.

At 24 clients the candidate median was 22.5% lower. A subsequent back-to-back pair of 15-second runs measured 53,309 for v0.2.1 and 51,857 for v0.3.0 (2.7% lower). Host conditions varied considerably. The older build also slowed when retested. Treat the lower result as a possible regression and profile on isolated machines before making performance claims. Throughput at 256 clients is a separate experiment and cannot establish a speedup over the 24-client baseline.

The following exploratory trials each ran for 15 seconds on v0.3.0. Eight workers is the default on this host.

| Clients | Workers | Successful RPS | p99 ms |
| ---: | ---: | ---: | ---: |
| 24 | 4 | 53,318 | 1.097 |
| 24 | 8 | 51,857 | 1.435 |
| 96 | 8 | 74,838 | 5.936 |
| 256 | 4 | 50,181 | 15.039 |
| 256 | 6 | 63,549 | 13.756 |
| 256 | 8 | 90,431 | 10.084 |
| 1024 | 8 | 77,403 | 40.688 |

Three additional 15-second controls changed only the Go driver and origin parallelism. At 256 clients, GOMAXPROCS 4 and 6 measured 77,340 and 73,870 RPS. At 96 clients GOMAXPROCS 6 measured 74,582 RPS.

The 19 candidate trials together completed 31,081,804 proxy requests with zero measured errors. The driver observed zero additional backend connections during the timed intervals after warm-up. Direct loopback to the Go origin measured 430,416 RPS at 24 clients with the proxy absent. Exclude that control from all proxy rates.

### Reproduce

Run from the repository root with Docker and a POSIX shell. The host used Docker Desktop with Linux containers, an Intel Core i5-12450HX and 12 logical CPUs. Both proxy and the Go 1.26 client/origin shared that CPU budget. The driver uses HTTP/1.1 over loopback, one outstanding request per connection, a fixed 1 KiB response, three seconds of warm-up, no client retries, no TLS, no caching or compression, and default access logging redirected to `/dev/null`. See [the driver](measure.go). The samples measure this synthetic workload. Use separate load generators and representative TLS, payloads, logs and origins before sizing a deployment.

```sh
docker build -t plainroute:local .
IMAGE=miladsade96/plainroute:v0.2.1 LABEL=baseline sh benchmarks/proxy.sh
IMAGE=plainroute:local LABEL=candidate sh benchmarks/proxy.sh
IMAGE=miladsade96/plainroute:v0.2.1 LABEL=old-load CLIENTS=256 sh benchmarks/proxy.sh
IMAGE=plainroute:local LABEL=load CLIENTS=256 TRIALS=6 sh benchmarks/proxy.sh
IMAGE=plainroute:local LABEL=stress CLIENTS=1024 DURATION=15 TRIALS=1 sh benchmarks/proxy.sh
IMAGE=direct LABEL=direct CLIENTS=24 DURATION=15 TRIALS=1 sh benchmarks/proxy.sh
```

Set `WORKERS` to test an explicit worker count. Use `python benchmarks/summarize.py target/bench-... --require-goal` on a single results directory to require at least three 30-second proxy trials with matching successful responses and a median of at least 100,000 RPS. Each run writes results under a new `target/bench-*` directory. The driver aborts on a mismatch. During the original 24-client candidate run the shell script was edited while running, which produced a shell error after all three measurements and cleanup. All three JSON records passed independent validation. The updated script subsequently ran the back-to-back comparison, parameter sweeps and all 256-client trials successfully.

The benchmarked Linux release binary (before the offline importer review) was built with Rust 1.98.1. Its SHA-256 digest is `124ac73a39628e2df73ee5676e8a8f91d87220c494308204791f929fdfdc2c7d`.

## Monitoring

Run `python benchmarks/monitoring.py plainroute:local` from the repository root with Docker. The test imports the dashboard into a disposable Grafana 12.3.2 instance, provisions a Prometheus 3.5.0 data source, scrapes a running proxy and evaluates each query through the data source. The containers share an isolated loopback namespace with no published ports. The local validation returned data for all six panels.

## Soak and rollback

```sh
IMAGE=plainroute:local DURATION=15 sh benchmarks/soak.sh
IMAGE=plainroute:local sh benchmarks/soak.sh
IMAGE=plainroute:local PREVIOUS=miladsade96/plainroute:v0.2.1 sh benchmarks/rollback.sh
```

The soak copies the candidate executable to an isolated Linux container with one CPU, a 512 MiB memory limit and no external network. It uses a local Python origin and about ten requests per second. It checks bodies, IDs, health, readiness, scrapes, memory samples, file descriptors, rolling logs and the effective configuration after reloads. Every five minutes it tries an invalid candidate, checks the previous generation, installs a valid change, and verifies the new header on an existing socket while another client keeps sending requests. The default duration is 86,400 seconds. Keep Docker running and prevent sleep. Inspect the printed `target/plainroute-soak-*/report/samples.jsonl` file for a final `passed` record. An interruption, a missing final record, or a `failed` record leaves the gate open. Review RSS and descriptor trends before accepting a run. The 15-second smoke run completed 148 traffic requests with four valid and four rejected reloads. The first 24-hour run stopped after 40 minutes without a final record. A fresh run started on the reviewed image. The 24-hour gate remains open.

The isolated rollback rehearsal passed for the old image, the candidate and the old image again on the same socket. It checked the default static page and confirmed the candidate-only response ID disappeared on rollback. This is a functional restart rehearsal. For deployment, retain the previous image **and** its compatible configuration. Plan traffic draining and rollback separately from a config reload.

## Multi-site pilot

A private Nginx snapshot was checked offline. External TLS settings, header rules and maps triggered manual review. The [migration guide](../docs/migration.md) describes the supported subset.

A separately reviewed candidate ran against Nginx with temporary certificates and mock loopback backends. Checks covered SNI, Host, upstream selection, redirects, file fallback, logs, IPv4, IPv6 and upload boundaries. The pilot also exposed differences in WebSocket acceptance and forwarded scheme headers. Validate these behaviors with application owners before cutover. No private inputs, endpoints or production traffic are part of the test suite.
