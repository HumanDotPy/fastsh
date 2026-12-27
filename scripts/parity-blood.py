"""Replay the original shell fixtures without building a Rust test binary.

Run without --allow-bash to measure native coverage. A fallback request
counts as a failure. A fixture format change must never silently lose cases.
"""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile


def fixtures(source: str) -> list[tuple[str, str, str, int]]:
    groups = re.findall(r"async fn (\w+)_match_bash\(\) \{(.*?)    check\(", source, re.S)
    cases: list[tuple[str, str, str, int]] = []
    case = re.compile(r'^\s*\(\s*r#"(.*?)"#,\s*(?:r#"(.*?)"#|("(?:\\.|[^"\\])*")),\s*(-?\d+),\s*\),',
                      re.M | re.S)
    for topic, block in groups:
        count = 0
        for match in case.finditer(block):
            cmd, raw, quoted, status = match.groups()
            expected = raw if raw is not None else json.loads(quoted)
            cases.append((topic, cmd, expected, int(status)))
            count += 1
        if not count or count != block.count("\n        (\n"):
            raise ValueError(f"unparsed fixtures in {topic}")
    if len(groups) != source.count("_match_bash()") or len(cases) < 55:
        raise ValueError("check the fixture format before replaying")
    return cases


def replay(exe: Path, allow_bash: bool, group: str | None = None) -> int:
    src = Path(__file__).resolve().parents[1] / "src/shell/parity_tests.rs"
    cases = fixtures(src.read_text(encoding="utf-8"))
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
    parser.add_argument("--group", help="Replay one named Rust fixture group")
    options = parser.parse_args()
    raise SystemExit(replay(options.exe.resolve(strict=True), options.allow_bash, options.group))
