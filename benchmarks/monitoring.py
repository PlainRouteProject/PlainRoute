"""Verify the bundled Grafana dashboard against a temporary Prometheus scrape."""
import json
import subprocess
import sys
import tempfile
from pathlib import Path

smoke = r'''
import json, time, urllib.parse, urllib.request
from urllib.error import HTTPError, URLError

def request(url, data=None):
    raw = None if data is None else json.dumps(data).encode()
    req = urllib.request.Request("http://127.0.0.1:" + url, raw,
                                 {"Content-Type": "application/json"})
    with urllib.request.urlopen(req,timeout=4) as resp:
        return resp.read()

def api(url, data=None):
    return json.loads(request(url, data))

for _ in range(90):
    try:
        assert b"plainroute" in request("8080/").lower()
        assert api("3000/api/health")["database"] == "ok"
        request("9090/-/ready")
        break
    except (OSError,AssertionError):
        time.sleep(1)
else:
    raise RuntimeError("services failed to start")
api("3000/api/datasources", dict(name="test", uid="test", type="prometheus",
                               url="http://127.0.0.1:9090", access="proxy"))
dashboard = json.loads(open("/lab/grafana.json").read().replace("$"+"{DS_PROMETHEUS}","test"))
result = api("3000/api/dashboards/db", dict(dashboard=dashboard))
assert result["status"]=="success", result
panels = api("3000/api/dashboards/uid/"+dashboard["uid"])["dashboard"]["panels"]
assert len(panels)==6
for _ in range(10):
    request("8080/")
    time.sleep(.5)
for panel in panels:
    expr = panel["targets"][0]["expr"].replace("$__rate_interval","1m")
    url="3000/api/datasources/proxy/uid/test/api/v1/query?"+urllib.parse.urlencode(dict(query=expr))
    reply=api(url)
    assert reply["status"]=="success" and reply["data"]["result"],(expr,reply)
    values=[float(v["value"][1]) for v in reply["data"]["result"]]
    assert all(v >= 0 for v in values), (expr, values)
    print("ok",panel["title"],values)
'''


def docker(*args):
    return subprocess.check_output(["docker", *args], text=True, timeout=160).strip()


with tempfile.TemporaryDirectory() as name:
    base = Path(name)
    base.chmod(0o755)
    (base / "grafana.json").write_bytes(Path("docs/grafana.json").read_bytes())
    (base / "check.py").write_text(smoke, encoding="utf-8")
    (base / "prom.yml").write_text("""global:
  scrape_interval: 1s
scrape_configs:
  - job_name: plainroute
    static_configs:
      - targets: ["127.0.0.1:8080"]
""")
    (base / "app.conf").write_text("""listen 127.0.0.1:8080
metrics /metrics
pool test {
    server http://127.0.0.1:9090
}
site * {
    static /srv/plainroute
}
""")
    ids = []
    try:
        def spawn(*args):
            network = "container:"+ids[0] if ids else "none"
            ids.append(docker("run","--rm","-d","--network",network,
                              "-v",f"{base}:/lab:ro", *args))

        spawn(sys.argv[1] if len(sys.argv)>1 else "plainroute:local", "run", "/lab/app.conf")
        spawn("prom/prometheus:v3.5.0", "--config.file=/lab/prom.yml", "--storage.tsdb.path=/tmp/prom")
        spawn("-e", "GF_AUTH_ANONYMOUS_ENABLED=true", "-e", "GF_AUTH_ANONYMOUS_ORG_ROLE=Admin",
              "-e", "GF_ANALYTICS_REPORTING_ENABLED=false", "-e", "GF_PLUGINS_PREINSTALL_DISABLED=true",
              "grafana/grafana:12.3.2")
        print(docker("run", "--rm", "--network", "container:"+ids[0],
                     "-v",f"{base}:/lab:ro", "python:3.13-slim","python","/lab/check.py"))
    except Exception:
        for cid in ids:
            print(docker("logs","--tail","3",cid))
        raise
    finally:
        for cid in reversed(ids):
            subprocess.run(["docker","rm","-f",cid], stdout=subprocess.DEVNULL)
