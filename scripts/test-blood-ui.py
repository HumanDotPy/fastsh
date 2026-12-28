"""Exercise the embedded dashboard with a private ledger and no desktop launch."""
from concurrent.futures import ThreadPoolExecutor
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import tempfile
import time


def check(exe: Path) -> None:
    with tempfile.TemporaryDirectory() as home:
        path = Path(home) / "metrics.jsonl"
        env = {**os.environ, "FASTSH_METRICS_PATH": str(path), "FASTSH_NO_METRICS": "0",
               "HOME": home, "USERPROFILE": home, "LOCALAPPDATA": home, "APPDATA": home}
        env.pop("FASTSH_ROOT", None)
        now = int(time.time() * 1000)
        path.write_text("".join(json.dumps(dict(v=1, ts=now-i, jobs=1, builtin=1, ms=i,
            client="codex" if i % 2 else "cli", project="a+b", ops=["echo"],
            failed=i % 2, op_sig="abcdef123456", effective_raw_b=100, sent_b=20)) + "\n"
            for i in range(6)), encoding="utf8")
        with subprocess.Popen([exe, "ui", "--no-open"], stdout=subprocess.PIPE,
                              cwd=home, env=env, text=True) as proc, ThreadPoolExecutor(1) as pool:
            try:
                assert proc.stdout is not None
                line = pool.submit(proc.stdout.readline).result(timeout=10)
                found = re.search(r"http://127\.0\.0\.1:(\d+)/", line)
                assert found, (line, proc.poll())
                port = int(found[1])

                def call(route: str, code: int = 200, method: str = "GET",
                         **headers: str) -> bytes:
                    conn = HTTPConnection("127.0.0.1", port, timeout=4)
                    try:
                        conn.request(method, route, headers=headers)
                        resp = conn.getresponse()
                        data = resp.read()
                        assert resp.status == code, (route, resp.status, data[:100])
                        assert resp.getheader("X-Frame-Options") == "DENY"
                        return data
                    finally:
                        conn.close()

                with socket.create_connection(("127.0.0.1", port), timeout=4) as idle:
                    idle.sendall(b"GET / HTTP/1.1\r\n")
                    html = call("/").decode()
                    token = re.search(r'const TOKEN = "([0-9a-f]{64})"', html)
                    assert token and "__FASTSH_" not in html
                    auth = {"X-Fastsh-Token": token[1]}
                    call("/api/ping", 204)
                    call("/api/snapshot", 403, Host="example.invalid")
                    call("/api/stop", 403, "POST")
                    call("/api/stop", 403, "POST", Origin="https://example.invalid", **auth)
                    call("/api/snapshot?window=invalid", 400)
                    snap = json.loads(call("/api/snapshot?window=all"))
                    assert snap["totals"]["events"] == 6
                    assert snap["agent_totals"]["calls"] == 3
                    assert snap["agent_totals"]["kept_b"] == 240
                    assert snap["recent"][0]["ts"] == now
                    assert snap["by_client"][0]["commands"] == 3
                    assert snap["by_project"][0]["events"] == 6
                    assert snap["by_op"][0]["median_ms"] == 3
                    assert snap["by_op"][0]["total_ms"] == 15
                    assert snap["alerts"][0]["params"]["streak"] == 3
                    assert sum(snap["activity"]["lanes"][1]["stuck"]) == 3
                    filtered = json.loads(call("/api/snapshot?client=cli&project=a%2Bb"))
                    assert filtered["filtered_events"] == 3
                    assert filtered["agent_totals"]["calls"] == 3
                    assert json.loads(call("/api/selftest", 200, "POST", **auth))["events_added"] == 2
                    cleared = json.loads(call("/api/alerts/clear", 200, "POST", **auth))
                    marker = Path(str(path) + ".alerts-cleared")
                    assert int(marker.read_text()) == cleared["cleared_at"]
                    after = json.loads(call("/api/snapshot"))
                    assert after["filtered_events"] == 8
                    assert after["totals"]["commands"] == 11
                    assert after["totals"]["dag_batches"] == 1
                    assert not after["alerts"]
                    assert sum(after["activity"]["lanes"][1]["stuck"]) == 0
                    assert sum(after["activity"]["lanes"][1]["failed"]) == 3
                    call("/api/goodbye", 200, "POST", **auth)
                    call("/api/stop", 200, "POST", **auth)
                assert proc.wait(5) == 0
            finally:
                if proc.poll() is None:
                    proc.kill()


if __name__ == "__main__":
    check(Path(sys.argv[1]).resolve(strict=True))
    print("Embedded dashboard, filters, preconnect, CSRF and shutdown passed")
