# Soak testing

Use a soak to check that one candidate keeps serving traffic while configurations change. It sends about ten requests per second to a local origin. Use the separate proxy benchmark for throughput and latency.

## Quick check

From the repository root, use a Linux Docker engine with the candidate image available locally. The commands below use a POSIX shell and a host Python 3 interpreter for independent verification. Substitute your image tag for `plainroute:local`.

```sh
IMAGE=plainroute:local DURATION=90 WAIT=1 sh benchmarks/soak.sh
```

`WAIT=1` runs in the foreground and returns the runner's exit status. Choose `DURATION=60` for a one-minute check. Each run prints a unique report directory and a verification command. Replace `RUN_ID` with the suffix printed for that run.

```sh
python3 -B benchmarks/verify_soak.py target/plainroute-soak-RUN_ID/report --duration 90
```

The expected duration must match the requested test length. A 60-second or 90-second success only covers that interval.

## Dedicated 24-hour run

Use an idle machine with sleep disabled. Keep Docker running and avoid concurrent load tests, builds and changes to the report directory. Start the default 86,400-second run in the background.

```sh
IMAGE=plainroute:local sh benchmarks/soak.sh
```

Save the container name and report path printed at startup. The launcher copies the executable out of the selected image, records the image ID and starts an isolated Linux container. The proxy and Python origin share one CPU, a 512 MiB memory limit and a 128 MiB temporary filesystem. External networking is disabled during the test.

Follow progress with `docker logs -f NAME`. Use `docker stop NAME` to interrupt the test. The container is removed at exit. Keep the report directory, which survives container removal.

- `image-id` identifies the candidate image.
- `samples.jsonl` contains the live samples and the terminal result. The runner flushes each sample to disk.
- `summary.json` contains the final result when the runner can write one. A forced kill, reboot or disk failure can leave only part of the evidence.

After the container exits, verify the report using the default 24-hour duration. Replace `RUN_ID` below with the suffix printed by the launcher.

```sh
python3 -B benchmarks/verify_soak.py target/plainroute-soak-RUN_ID/report
```

Accept a run only on exit code zero and a final `passed` result. The verifier reads the sample log independently of the summary. An explicit interruption, missing terminal record, malformed sample, duration mismatch or failed check returns a nonzero exit code. Keep incomplete evidence for diagnosis and start a fresh run. Do not combine runs.

## What passes

- A background client checks status, response body and request IDs. Health, readiness, site metrics and the expected configuration generation must stay correct. Samples must show ongoing traffic, with at least one successful background request per elapsed second on average and zero errors.
- Every five minutes, the runner submits an invalid change and verifies the old generation, then installs and checks a valid change on the same connection. Short runs use a shorter interval. Every accepted reload must have a matching rejection. A 24-hour run requires 287 completed pairs before its deadline.
- The verifier checks each live sample for positive resident memory (RSS) and file descriptor counts. This workload allows at most 256 MiB RSS and 256 descriptors. Starting with the first sample after 60 seconds, or halfway through a shorter run, growth above that sample is limited to 64 MiB RSS and 32 descriptors. These are soak acceptance thresholds. Inspect the series for slower growth even on a passing run.
- Sampling gaps above 75 seconds fail verification. The last live sample must cover the entire duration before shutdown. The proxy must then stop cleanly and the retained access logs must contain records with request IDs.

Run the verifier's tests without Docker using `python3 -B -m unittest discover -s benchmarks -p test_soak.py`.
