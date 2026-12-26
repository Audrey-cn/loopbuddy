"""CI lifecycle checks. Use a temporary home, never make a model request."""
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import time

cli = Path(sys.argv[1]).resolve()
if os.name == "nt":
    cli = cli.with_suffix(".exe")

def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]

def get(number, path):
    conn = http.client.HTTPConnection("127.0.0.1", number, timeout=2)
    try:
        conn.request("GET", path)
        res = conn.getresponse()
        assert res.status == 200
        return json.loads(res.read())
    finally:
        conn.close()

def stop(process):
    if process.poll() is None:
        if os.name == "nt":
            process.terminate()
        else:
            process.send_signal(signal.SIGINT)
        try:
            process.wait(timeout=6)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
            raise

with tempfile.TemporaryDirectory() as tmp:
    env = dict(os.environ, HOME=tmp, USERPROFILE=tmp, LOOPBUDDY_CONFIG_DIR=tmp,
               WORKBUDDY_AUTH_FILE=tmp+"/absent.cn", WORKBUDDY_AI_AUTH_FILE=tmp+"/absent.global")
    def run(*args):
        return subprocess.check_output([cli, *args], env=env, encoding="utf-8", timeout=8)
    def query(*args):
        if args[0] == "doctor":
            report = subprocess.run([cli, *args, "--json"], env=env, encoding="utf-8", capture_output=True, timeout=8)
            assert report.returncode == 2 and not json.loads(report.stdout)["ok"]
            output = report.stdout
        else:
            output = run(*args, "--json")
        assert "local-audit-placeholder" not in output
        return json.loads(output)
    default = port()
    path = Path(tmp, "config.json")
    path.write_text(json.dumps({"port":default,"variant":"cn","api_key":"local-audit-placeholder"}))
    baseline = path.read_bytes()
    for override in [False, True]:
        number = port() if override else default
        flags = ["--port",str(number),"--variant","global"] if override else []
        process = subprocess.Popen([cli,"serve",*flags], env=env, stdout=subprocess.DEVNULL)
        try:
            for _ in range(120):
                assert process.poll() is None
                try:
                    health = get(number, "/health")
                    break
                except OSError:
                    time.sleep(.05)
            else:
                raise RuntimeError("Listener did not start")
            assert health["service"] == "loopbuddy"
            status = get(number,"/status")
            opts = ["--port", str(number)] if override else []
            snap = query("status",*opts)
            assert snap["running"], "CLI does not see the running server"
            assert snap["port"] == number and snap["metrics"] == status["metrics"]
            assert snap["variant"] == ("global" if override else "cn")
            assert snap["version"] == status["version"] == health["version"]
            checks = {c["id"]: c["status"] for c in query("doctor",*opts)["checks"]}
            assert checks["server"] == "ok" and checks["account"] != "ok"
            assert query("usage")["requests"] == 0
        finally:
            stop(process)
        assert path.read_bytes() == baseline
    offline = query("status")
    assert offline["running"] is False and offline["server_state"] == "offline", offline["server_state"]
    assert str(path) in run("status")
    with socket.socket() as busy:
        busy.bind(("127.0.0.1", 0))
        busy.listen()
        blocked = str(busy.getsockname()[1])
        conflict = subprocess.run([cli, "serve", "--port", blocked, "--variant", "global"],
                                  env=env, capture_output=True, timeout=6)
        assert conflict.returncode != 0 and path.read_bytes() == baseline
        assert query("status","--port",blocked)["server_state"] in ("occupied","unknown")
    # Real CLI, local-only model directory fixture. Never call a model or use WorkBuddy.
    class Catalog(BaseHTTPRequestHandler):
        def do_GET(self):
            assert self.path == "/v1/models" and not self.headers.get("Authorization")
            seen.append(self.path)
            self.send_response(200 if len(seen) == 1 else 307)
            self.send_header("Location", "/should-not-follow")
            self.end_headers()
            self.wfile.write(b'{"object":"list","data":[{"id":"tiny"}]}')
    seen = []
    with ThreadingHTTPServer(("127.0.0.1", 0), Catalog) as catalog:
        upstream = catalog.server_port
        Thread(target=catalog.serve_forever, daemon=True).start()
        for flags in [["--port",str(upstream)], ["--variant","global"]]:
            bad = subprocess.run([cli,"serve","--local-model-port",str(upstream),*flags],
                                 env=env, capture_output=True, timeout=6)
            assert bad.returncode != 0
        process = subprocess.Popen([cli,"serve","--local-model-port",str(upstream)], env=env,
                                   stdout=subprocess.DEVNULL)
        try:
            for _ in range(120):
                assert process.poll() is None, "local model server exited"
                try:
                    assert get(default, "/status")["local_model_port"] == upstream
                    break
                except OSError:
                    time.sleep(.05)
            else:
                raise RuntimeError("Local listener did not start")
            snap = query("status")
            assert snap["local_model_port"] == upstream and snap["account_error"] is None
            report = json.loads(run("doctor","--json"))
            assert report["ok"] and "local_model" in [c["id"] for c in report["checks"]]
            assert seen == []
            for code in [401, 200, 502]:
                conn = http.client.HTTPConnection("127.0.0.1", default, timeout=3)
                try:
                    headers = {} if code == 401 else {"Authorization":"Bearer local-audit-placeholder"}
                    conn.request("GET", "/v1/models", headers=headers)
                    res = conn.getresponse()
                    reply = json.loads(res.read())
                    assert res.status == code, reply
                    if code == 200:
                        assert reply["data"] == [{"id":"tiny"}]
                finally:
                    conn.close()
            assert len(seen) == 2
        finally:
            stop(process)
            catalog.shutdown()
        assert path.read_bytes() == baseline
        print("PASS temporary local model port, diagnostics, catalog, no auth forwarding or redirects")
    path.write_text('{"variant":"cn"}')
    first = query("status")
    assert first["api_key_preview"] == query("status")["api_key_preview"]
    assert len(json.loads(path.read_text())["api_key"]) >= 16
    path.write_text("{bad")
    report = subprocess.run([cli, "doctor", "--json"], env=env, encoding="utf-8", capture_output=True, timeout=8)
    assert report.returncode == 1 and json.loads(report.stdout)["checks"][0]["id"] == "config"
    assert path.read_text() == "{bad"
    print("PASS CLI lifecycle, temporary port/region, diagnostics, usage, busy port rollback")
