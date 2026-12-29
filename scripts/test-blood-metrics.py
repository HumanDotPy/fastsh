"""Verify the Blood metrics ledger writer, reader, charts, alerts and rotation."""
import json
from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def check(blood: Path, baseline: Path | None = None) -> None:
    with tempfile.TemporaryDirectory() as folder:
        path = Path(folder) / "metrics.jsonl"
        env = {**os.environ, "FASTSH_METRICS_PATH": str(path), "FASTSH_NO_METRICS": "0",
               "FASTSH_NATIVE_ONLY": "1", "LOCALAPPDATA": folder, "USERPROFILE": folder,
               "HOME": folder, "APPDATA": folder}
        env.pop("FASTSH_ROOT", None)

        def cli(exe: Path, *args: str, data: str = "") -> str:
            return subprocess.run([exe, *args], cwd=folder, env=env, encoding="utf-8",
                                  input=data, capture_output=True, timeout=15, check=True).stdout

        targets = (baseline, blood) if baseline is not None else (blood,)
        for exe in targets:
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
            snap = json.loads(cli(blood, "stats", "--window", "all", "--json"))
            assert snap["total_ledger_events"] == 5
            assert snap["filtered_events"] == 5
            assert snap["totals"]["events"] == 5
            assert snap["totals"]["commands"] == 6
            assert snap["totals"]["batches"] == 2
            assert snap["totals"]["turns_avoided"] == 2
            assert snap["totals"]["failed_jobs"] == 0
            assert snap["totals"]["timed_out_jobs"] == 0
            if baseline is not None:
                ref = json.loads(cli(baseline, "stats", "--window", "all", "--json"))
                for field in ("total_ledger_events", "filtered_events", "oldest_ts", "latest_ts"):
                    assert ref[field] == snap[field], (exe.name, field, ref[field], snap[field])
                for field, expected in ref["totals"].items():
                    assert snap["totals"][field] == expected, (exe.name, field, snap["totals"][field], expected)
            env["FASTSH_NO_METRICS"] = "1"
            cli(exe, "run", "--no-stdin", "echo off")
            assert path.read_text(encoding="utf-8") == ledger

        env["FASTSH_NO_METRICS"] = "0"
        workers = [baseline, blood] * 12 if baseline is not None else [blood] * 24
        with ThreadPoolExecutor(max_workers=6) as pool:
            list(pool.map(lambda reader: cli(reader, "run", "echo ok"), workers))
        events = [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]
        assert len(events) == 29

        row = json.dumps(events[-1]) + "\n"
        path.write_bytes(row.encode() * (8388608 // len(row) + 1))
        cli(blood, "run", "echo rotate")
        lines = path.read_text(encoding="utf-8").splitlines()
        assert len(lines) == 2000 and json.loads(lines[-1])["op_sig"] != events[-1]["op_sig"]

        # Deliberately write newest first so truncating in ledger order loses the newest calls.
        rows = [dict(events[-1], ts=1773100800000 - i * 1000, client="codex", ms=i,
                     web_hits=1, effective_raw_b=20000 + i, sent_b=50,
                     op_sig="1234567890abcdef", ops=["cd", "echo"],
                     failed=int(i in (0, 1, 300, 401)), timed_out=int(i == 320)) for i in range(425)]
        path.write_text("".join(json.dumps(e) + "\n" for e in rows), encoding="utf-8")
        for dates in [("2026-03-07", "2026-03-10"), ("2026-03-08", "2026-03-08"),
                      ("2026-03-01", "2026-04-30"), ("2026-03-09", "2026-03-10")]:
            candidate = json.loads(cli(blood, "stats", "--from", dates[0], "--to", dates[1], "--json"))
            if baseline is not None:
                reference = json.loads(cli(baseline, "stats", "--from", dates[0], "--to", dates[1], "--json"))
                for key in ("buckets", "timeline", "agent_totals", "moments", "catches", "live", "activity"):
                    assert candidate[key] == reference[key], (dates, key)
                assert [e["ts"] for e in candidate["recent"]] == [e["ts"] for e in reference["recent"]]
                assert candidate["alerts"] == [a for a in reference["alerts"] if a["kind"] == "failure_loop"]
            else:
                assert isinstance(candidate["buckets"], list)
                assert candidate["total_ledger_events"] == 425
        assert candidate["filtered_events"] == 425
        assert candidate["totals"]["failed_jobs"] == 4
        assert candidate["totals"]["timed_out_jobs"] == 1
        assert candidate["alerts"][0]["kind"] == "failure_loop"
        assert candidate["alerts"][0]["params"]["streak"] == 3
        assert len(candidate["live"]["rows"][0]["bars"]) == 400
        assert len(candidate["recent"]) == 50
        assert candidate["recent"][0]["ts"] == 1773100800000
        print("Ledger totals, charts, concurrent appends and rotation passed")


if __name__ == "__main__":
    blood_path = Path(sys.argv[1]).resolve(strict=True)
    baseline_path = Path(sys.argv[2]).resolve(strict=True) if len(sys.argv) > 2 else None
    check(blood_path, baseline_path)
