"""Replay the 55 shell parity fixtures directly against the Blood executable.

Run without --allow-bash to measure native coverage. A fallback request
counts as a failure. A fixture format change must never silently lose cases.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile


def fixtures(path: Path) -> list[tuple[str, str, str, int]]:
    rows = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(rows, list) or len(rows) < 55:
        raise ValueError(f"expected at least 55 parity fixtures in {path}")
    return [(row["group"], row["cmd"], row["stdout"], int(row["exit_code"])) for row in rows]


def replay(exe: Path, allow_bash: bool, group: str | None = None) -> int:
    src = Path(__file__).resolve().parents[1] / "tests/parity_fixtures.json"
    cases = fixtures(src)
    if group is not None:
        cases = [case for case in cases if case[0] == group]
        if not cases:
            raise ValueError(f"unknown fixture group {group!r}")
    env = os.environ.copy()
    env["FASTSH_NO_METRICS"] = "1"
    if allow_bash:
        env.pop("FASTSH_NATIVE_ONLY", None)
    else:
        env["FASTSH_NATIVE_ONLY"] = "1"
    refused = wrong = 0
    for i, (topic, cmd, expected, status) in enumerate(cases, 1):
        with tempfile.TemporaryDirectory() as directory:
            proc = subprocess.run(
                [exe, "run", "--json", "--no-stdin", "--timeout-ms", "30000",
                 "--cwd", directory, "--", cmd], env=env, capture_output=True, timeout=35)
            result = json.loads(proc.stdout)
            if result["timed_out"]:
                raise TimeoutError(cmd)
            if result["exit_code"] == 126 and "requires an external shell" in result["stderr"]:
                refused += 1
                print(f"{i:2} {topic} requires a shell   {cmd[:68]}")
            elif (proc.returncode, result["exit_code"], result["stdout"]) != (status, status, expected):
                wrong += 1
                print(f"{i:2} {topic} mismatch   {cmd[:68]}\n{result!r}"[:500])
    mode = "Bash fallback permitted" if allow_bash else f"Bash disabled, {refused} require a shell"
    print(f"{len(cases)-refused-wrong}/{len(cases)} passed, {mode}, {wrong} mismatches")
    return int(bool(refused or wrong))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--allow-bash", action="store_true")
    parser.add_argument("--group", help="Replay one named fixture group")
    options = parser.parse_args()
    raise SystemExit(replay(options.exe.resolve(strict=True), options.allow_bash, options.group))
