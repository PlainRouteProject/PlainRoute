"""Run in an isolated Linux container. See benchmarks/validation.md."""
import http.client
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

PORT = 18081
BIN = "/tmp/plainroute"
OUT = Path("/out")
CONF = Path("/tmp/soak.conf")
DURATION = int(sys.argv[1])
INTERVAL = max(3, min(300, DURATION // 4))
BODY = b"plainroute" * 100
done = threading.Event()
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


def snapshot(proc, state):
    if proc.poll() is None:
        status = Path(f"/proc/{proc.pid}/status").read_text()
        stats["rss_kib"] = int(re.search(r"VmRSS:\s+(\d+)", status)[1])
        stats["rss_peak_kib"] = max(stats["rss_peak_kib"], stats["rss_kib"])
        stats["fds"] = len(os.listdir(f"/proc/{proc.pid}/fd"))
    row = dict(state=state, seconds=round(time.monotonic()-start, 1),
               duration=DURATION, utc=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), **stats)
    line = json.dumps(row)
    with (OUT / "samples.jsonl").open("a") as out:
        print(line, file=out)
    print(line, flush=True)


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
    traffic = threading.Thread(target=client)
    traffic.start()
    next_reload = start+INTERVAL
    generation = 0
    try:
        while True:
            assert proc.poll() is None and traffic.is_alive() and not done.is_set()
            now = time.monotonic()
            if now >= start+DURATION:
                break
            c = http.client.HTTPConnection("127.0.0.1", PORT, timeout=5)
            try:
                get(c, "/", generation)
                get(c, "/live")
                get(c, "/ready")
                get(c, "/metrics")
                if now >= next_reload:
                    before = stats["requests"]
                    CONF.write_text("invalid directive\n")
                    control("reload", False)
                    stats["rejected"] += 1
                    get(c, "/", generation)
                    generation += 1
                    config(port, generation)
                    control("reload")
                    get(c, "/", generation)
                    stats["reloads"] += 1
                    next_reload = time.monotonic()+INTERVAL
                    if stats["requests"] == before:
                        time.sleep(.2)
                    assert stats["requests"] > before
            finally:
                c.close()
            snapshot(proc, "running")
            done.wait(max(0, min(60, start+DURATION-time.monotonic(), next_reload-time.monotonic())))
    finally:
        done.set()
        traffic.join(8)
    assert not stats["errors"] and stats["requests"] > 0 and stats["reloads"] > 0
    control("stop")
    assert proc.wait(15) == 0
    with Path("/tmp/test.log").open() as f:
        assert all(json.loads(line)["request_id"] for line in f)
    snapshot(proc, "passed")


if __name__ == "__main__":
    assert DURATION >= 10 and __debug__
    shutil.copyfile("/input/plainroute", BIN)
    os.chmod(BIN, 0o700)
    origin = ThreadingHTTPServer(("127.0.0.1", 0), Origin)
    threading.Thread(target=origin.serve_forever, daemon=True).start()
    config(origin.server_port, 0)
    with tempfile.TemporaryFile() as logs:
        proxy = subprocess.Popen([BIN, "run", CONF], stdout=subprocess.DEVNULL, stderr=logs)
        try:
            run(proxy, origin.server_port)
        except BaseException as e:
            stats["failure"] = repr(e)
            snapshot(proxy, "failed")
            logs.seek(max(0, logs.tell()-1500))
            print(logs.read().decode(errors="replace"))
            raise
        finally:
            if proxy.poll() is None:
                proxy.kill()
                proxy.wait()
            origin.shutdown()
