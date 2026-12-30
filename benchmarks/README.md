# Local reverse proxy comparison

See the [v0.4.0 measurements](v040.md) for individual 30-second trials, five-second windows, a longer confirmation run and the short soak.

See [v0.3.0 validation](validation.md) for the version comparison, 256-client trials, stress test, soak and rollback. The historical comparison below uses an earlier build.

The median Plainroute throughput in these trials was 59,895 responses per second. NGINX reached 65,869. The ranges overlap and both were below 100,000. These numbers describe this workload on one shared host. They are unsuitable for production sizing.

| Proxy | Median RPS | RPS range | p50 ms | p95 ms | p99 ms | CPU cores | RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Plainroute | 59895 | 49709–67445 | 0.354 | 0.832 | 1.254 | 4.03 | 21.0 |
| NGINX | 65869 | 55147–67259 | 0.308 | 0.801 | 1.302 | 3.78 | 52.9 |
| Caddy | 30391 | 29999–30694 | 0.686 | 1.731 | 2.357 | 5.68 | 57.0 |
| Traefik | 26914 | 25170–34948 | 0.763 | 1.915 | 2.916 | 5.13 | 108.5 |

Each column is the median of three runs except for the RPS range. The [12 raw samples](results.jsonl) cover 8,151,927 successful responses with zero errors and matching origin counts. The first round overlapped the tail of a Windows link and test run. Host contention, shared CPU time, log formats and differences in worker defaults limit precision. For capacity testing, isolate the origin and traffic generator on separate machines and compare against a direct origin baseline.

## Repeat the experiment

From the repository root with Docker running Linux containers and a POSIX shell, run

```sh
docker build -t plainroute:local .
IMAGE=plainroute:local TRIALS=3 CLIENTS=24 DURATION=15 sh benchmarks/run.sh
```

The script writes JSON Lines to a new `target/bench-*` directory. The [Go driver](measure.go) runs in its own container, sharing the target proxy's network and PID namespaces. Networking is disabled except for loopback. A single Go HTTP origin serves a fixed 1 KiB response. Each of 24 HTTP/1.1 connections issues one outstanding GET at a time, with no retries or pipelining. The driver excludes setup and three seconds of warm-up, then checks status, length and every byte for 15 seconds. It compares completed requests against the origin's own counter. Latencies include client and backend work.

Each proxy starts fresh for each run. Configurations use one backend, persistent connections, no cache or compression, and enabled access logs directed to `/dev/null`. Plainroute runs a Linux release build with its default maximum of eight TCP workers. NGINX uses automatic worker count and an increased downstream request cap to avoid interrupting persistent clients. Its upstream keep-alive defaults still cause some reconnects. CPU is the change in user and system ticks at 100 ticks per second. RSS is sampled at the end. NGINX totals include worker processes and may count shared pages more than once.

Host for these samples was an Intel Core i5-12450HX with Docker Desktop on WSL2, 12 logical CPUs visible. The driver used `golang:1.26`. Compared images were `nginx:1.27-alpine`, `caddy:2.11.9-alpine` and `traefik:v3.6`. The phase 6.5 samples used a different build and trial duration. For change attribution, rerun both builds with the same driver under controlled conditions.
