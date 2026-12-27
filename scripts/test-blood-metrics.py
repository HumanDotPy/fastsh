"""Compare the two ledger readers on isolated CLI and MCP workloads."""
import json
from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def check(blood: Path, baseline: Path) -> None:
    with tempfile.TemporaryDirectory() as folder:
        path = Path(folder) / "metrics.jsonl"
        env = {**os.environ, "FASTSH_METRICS_PATH": str(path), "FASTSH_NO_METRICS": "0",
               "FASTSH_NATIVE_ONLY": "1", "LOCALAPPDATA": folder, "USERPROFILE": folder,
               "HOME": folder, "APPDATA": folder}
        env.pop("FASTSH_ROOT", None)

        def cli(exe: Path, *args: str, data: str = "") -> str:
            return subprocess.run([exe, *args], cwd=folder, env=env, encoding="utf-8",
                                  input=data, capture_output=True, timeout=15, check=True).stdout

        for exe in (baseline, blood):
            env["FASTSH_NO_METRICS"] = "off"
            path.unlink(missing_ok=True)
            cli(exe, "run", "--no-stdin", "echo sensitive-token")
            cli(exe, "batch", "echo sensitive-token", "echo ok")
            calls = [("run", {"cmd": "echo sensitive-token"}),
                     ("run_batch", {"cmds": ["echo hello", "echo sensitive-token"]}),
                     ("session", {"action": "list"})]
            payloads = [dict(jsonrpc="2.0", id=0, method="initialize",
                             params=dict(protocolVersion="2025-06-18", capabilities={},
                                         clientInfo=dict(name="codex", version="1.0"))),
                        dict(jsonrpc="2.0", method="notifications/initialized")]
            payloads.extend(dict(jsonrpc="2.0", id=i, method="tools/call",
                                 params=dict(name=name, arguments=args))
                            for i, (name, args) in enumerate(calls, 1))
            cli(exe, "mcp", data="".join(json.dumps(p) + "\n" for p in payloads))
            ledger = path.read_text(encoding="utf-8")
            assert "sensitive-token" not in ledger and folder not in ledger
            assert len(ledger.splitlines()) == 5, (exe.name, len(ledger.splitlines()))
            snaps = [json.loads(cli(reader, "stats", "--window", "all", "--json"))
                     for reader in (baseline, blood)]
            for field in ("total_ledger_events", "filtered_events", "oldest_ts", "latest_ts"):
                assert snaps[0][field] == snaps[1][field], (exe.name, field, [s[field] for s in snaps])
            for field, expected in snaps[0]["totals"].items():
                actual = snaps[1]["totals"][field]
                assert actual == expected, (exe.name, field, actual, expected)
            env["FASTSH_NO_METRICS"] = "1"
            cli(exe, "run", "--no-stdin", "echo off")
            assert path.read_text(encoding="utf-8") == ledger
        env["FASTSH_NO_METRICS"] = "0"
        with ThreadPoolExecutor(max_workers=6) as pool:
            list(pool.map(lambda reader: cli(reader, "run", "echo ok"), [baseline, blood] * 12))
        events = [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]
        assert len(events) == 29
        row = json.dumps(events[-1]) + "\n"
        path.write_bytes(row.encode() * (8388608 // len(row) + 1))
        cli(blood, "run", "echo rotate")
        lines = path.read_text(encoding="utf-8").splitlines()
        assert len(lines) == 2000 and json.loads(lines[-1])["op_sig"] != events[-1]["op_sig"]
        print("Both readers agree on totals, concurrent appends and rotation passed")


if __name__ == "__main__":
    check(Path(sys.argv[1]).resolve(strict=True), Path(sys.argv[2]).resolve(strict=True))
