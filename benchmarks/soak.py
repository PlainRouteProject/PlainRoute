"""Run in an isolated Linux container. See docs/soak.md."""
import http.client
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from verify_soak import reload_interval, samples, verify

PORT = 18081
BIN = "/tmp/plainroute"
OUT = Path("/out")
CONF = Path("/tmp/soak.conf")
DURATION = int(sys.argv[1])
INTERVAL = reload_interval(DURATION)
BODY = b"plainroute" * 100
done = threading.Event()
interrupted = None
stats = dict(requests=0, reloads=0, rejected=0, errors=0, rss_peak_kib=0)
start = time.monotonic()


class Origin(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Length", str(len(BODY)))
        self.send_header("X-Origin-ID", self.headers.get("X-Request-ID", "-"))
        self.end_headers()
        self.wfile.write(BODY)

    def log_message(self, *args):
        pass


def config(port, generation):
    text = f"""listen 127.0.0.1:{PORT}
workers 2
timeout header 5s
timeout keepalive 30s
limit requests 32
limit memory 256MiB
limit header 16KiB
request_id on
log_format json
access_log /tmp/test.log
log_rotate 1MiB keep 2
metrics /metrics
health /live
ready /ready
pool local {{
  server http://127.0.0.1:{port}
  health /live every 1s timeout 500ms
  circuit_breaker 3 cooldown 5s
}}
site soak.test {{
  response_header X-Generation {generation}
  proxy local
}}
"""
    CONF.write_text(text)


def stop(signum, frame):
    global interrupted
    interrupted = signal.Signals(signum).name
    done.set()


def check_stop():
    if interrupted:
        raise InterruptedError(interrupted)


def append(row):
    line = json.dumps(row)
    with (OUT / "samples.jsonl").open("a", encoding="utf-8") as out:
        print(line, file=out, flush=True)
        os.fsync(out.fileno())
    print(line, flush=True)


def snapshot(proc, state):
    if state == "running":
        if proc.poll() is not None:
            raise RuntimeError(f"proxy exited with status {proc.returncode}")
        status = Path(f"/proc/{proc.pid}/status").read_text()
        stats["rss_kib"] = int(re.search(r"VmRSS:\s+(\d+)", status)[1])
        stats["rss_peak_kib"] = max(stats["rss_peak_kib"], stats["rss_kib"])
        stats["fds"] = len(os.listdir(f"/proc/{proc.pid}/fd"))
    row = dict(state=state, seconds=round(time.monotonic() - start, 3),
               duration=DURATION, utc=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), **stats)
    append(row)
    return row


def summary(data):
    path = OUT / "summary.tmp"
    path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
    path.replace(OUT / "summary.json")


def get(conn, path, generation=None):
    conn.request("GET", path, headers={"Host": "soak.test"})
    resp = conn.getresponse()
    body = resp.read()
    assert resp.status == 200, (path, resp.status)
    if path == "/":
        assert body == BODY
        request_id = resp.getheader("X-Request-ID")
        assert request_id and resp.getheader("X-Origin-ID") == request_id
        if generation is not None:
            assert resp.getheader("X-Generation") == str(generation)
    elif path == "/metrics":
        assert b'plainroute_site_requests_total{site="soak.test"' in body
    else:
        assert body == b"ok\n"


def client():
    conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=5)
    try:
        while not done.is_set():
            get(conn, "/")
            stats["requests"] += 1
            done.wait(0.1)
    except Exception as exc:
        stats.update(errors=stats["errors"]+1, last_error=repr(exc))
        done.set()
    finally:
        conn.close()


def control(command, success=True):
    result = subprocess.run([BIN, command, CONF], capture_output=True, timeout=15)
    assert (result.returncode == 0) == success, result.stderr[-400:]
    if not success:
        assert b"invalid" in result.stderr, result.stderr[-400:]


def run(proc, port):
    global start
    for _ in range(100):
        check_stop()
        try:
            with_connection = http.client.HTTPConnection("127.0.0.1", PORT, timeout=2)
            try:
                get(with_connection, "/ready")
                break
            finally:
                with_connection.close()
        except (OSError, AssertionError):
            assert proc.poll() is None
            time.sleep(.1)
    else:
        raise RuntimeError("proxy did not become ready")
    start = time.monotonic()
    snapshot(proc, "running")
    traffic = threading.Thread(target=client)
    traffic.start()
    next_reload = start + INTERVAL
    generation = 0
    try:
        while True:
            check_stop()
            assert proc.poll() is None and traffic.is_alive() and not done.is_set()
            now = time.monotonic()
            if now >= start + DURATION:
                break
            c = http.client.HTTPConnection("127.0.0.1", PORT, timeout=5)
            try:
                get(c, "/", generation)
                get(c, "/live")
                get(c, "/ready")
                get(c, "/metrics")
                if now >= next_reload:
                    before = stats["requests"]
                    socket = c.sock
                    CONF.write_text("invalid directive\n")
                    control("reload", False)
                    stats["rejected"] += 1
                    get(c, "/", generation)
                    generation += 1
                    config(port, generation)
                    control("reload")
                    get(c, "/", generation)
                    assert socket is not None and c.sock is socket, "connection lost during reload"
                    stats["reloads"] += 1
                    next_reload = start + (generation + 1) * INTERVAL
                    deadline = time.monotonic() + 2
                    while stats["requests"] == before and time.monotonic() < deadline:
                        if done.wait(.05):
                            check_stop()
                            break
                    assert stats["requests"] > before
            finally:
                c.close()
            snapshot(proc, "running")
            deadline = min(start + DURATION, next_reload)
            done.wait(max(0, min(60, deadline - time.monotonic())))
    finally:
        done.set()
        traffic.join(8)
    check_stop()
    assert not traffic.is_alive() and not stats["errors"] and proc.poll() is None
    # Shutdown and log checking are outside the measured interval.
    last = snapshot(proc, "running")
    control("stop")
    exit_code = proc.wait(15)
    assert exit_code == 0, exit_code
    records = 0
    for path in Path("/tmp").glob("test.log*"):
        with path.open() as log:
            for line in log:
                assert json.loads(line)["request_id"]
                records += 1
    assert records, "empty access log"
    passed = dict(last, state="passed", exit_code=exit_code, log_records=records)
    result = verify([*samples(OUT), passed], DURATION)
    check_stop()
    append(passed)
    summary(result)


def main():
    if not __debug__ or DURATION < 10:
        raise ValueError("use Python without -O and a duration of at least 10s")
    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    # A previous run's terminal record must never certify a new run.
    (OUT / "samples.jsonl").touch(exist_ok=False)
    proxy = origin = None
    with tempfile.TemporaryFile() as logs:
        try:
            shutil.copyfile("/input/plainroute", BIN)
            os.chmod(BIN, 0o700)
            origin = ThreadingHTTPServer(("127.0.0.1", 0), Origin)
            threading.Thread(target=origin.serve_forever, daemon=True).start()
            config(origin.server_port, 0)
            proxy = subprocess.Popen([BIN, "run", CONF], stdout=subprocess.DEVNULL, stderr=logs)
            run(proxy, origin.server_port)
        except BaseException as exc:
            stats["failure"] = interrupted or repr(exc)
            row = snapshot(proxy, "interrupted" if interrupted else "failed")
            summary(row)
            logs.seek(max(0, logs.tell() - 1500))
            print(logs.read().decode(errors="replace"), file=sys.stderr)
            raise
        finally:
            if proxy is not None and proxy.poll() is None:
                proxy.kill()
                proxy.wait()
            if origin is not None:
                origin.shutdown()


if __name__ == "__main__":
    main()
