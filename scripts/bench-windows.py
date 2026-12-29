"""Compare Windows shells from the repository root. Requires Python 3.11+, rg, git, pwsh."""
import argparse
import csv
import json
import math
import random
import statistics
import subprocess
import tempfile
import threading
import time
from contextlib import ExitStack
from pathlib import Path

# Commands are fixed, read-only, and must agree on their actual output.
CASES = {
    "dispatch": ("echo ready", "'ready'"),
    "head": ("head -n 30 blood_accel/app/main.blood", "Get-Content blood_accel/app/main.blood -TotalCount 30"),
    "tail": ("tail -n 30 blood_accel/app/commands.blood", "Get-Content blood_accel/app/commands.blood -Tail 30"),
    "select-string": ("rg -c 'fn ' blood_accel/app/commands.blood",
                      "(Select-String -SimpleMatch -CaseSensitive 'fn ' blood_accel/app/commands.blood).Count"),
    "search": ("rg -c 'fn ' blood_accel/app/commands.blood", "rg -c 'fn ' blood_accel/app/commands.blood"),
    "tree": ("rg -l 'priv fn ' blood_accel/app | wc -l", "(rg -l 'priv fn ' blood_accel/app).Count"),
    "hash": ("sha256sum blood_accel/package.lock", "(Get-FileHash blood_accel/package.lock).Hash.ToLowerInvariant()"),
    "git": ("git rev-parse HEAD", "git rev-parse HEAD"),
}
PWSH = ["pwsh", "-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]
LOOP = """
$ErrorActionPreference='Stop'
while ($null -ne ($line=[Console]::ReadLine())) {
    $outputText = (& ([scriptblock]::Create($line))) -join "\n"
    if ($LASTEXITCODE) {exit $LASTEXITCODE}
    [Console]::WriteLine([System.Text.Json.JsonSerializer]::Serialize([string]$outputText,[string]))
}
"""


class Session:
    def __init__(self, stack, exe):
        args = [exe, "mcp"] if exe else [*PWSH, LOOP]
        proc = stack.enter_context(subprocess.Popen(
            args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, encoding="utf8"
        ))
        stack.callback(proc.kill)
        assert proc.stdin and proc.stdout
        # Keep the timeout off the timed request path. A hung child closes
        # its pipe on termination, unblocking readline in the caller.
        self.deadline = time.monotonic() + 15
        closed = threading.Event()

        def watchdog():
            while not closed.wait(1):
                if time.monotonic() > self.deadline:
                    proc.kill()
                    return

        threading.Thread(target=watchdog, daemon=True).start()
        stack.callback(closed.set)
        self.writer, self.reader = proc.stdin, proc.stdout
        self.seq = 0
        self.mcp = bool(exe)
        if exe:
            self.rpc("initialize", dict(protocolVersion="2024-11-05", capabilities={},
                                        clientInfo=dict(name="bench", version="1")))
            self.send(json.dumps(dict(jsonrpc="2.0", method="notifications/initialized")))
        self.deadline = math.inf

    def send(self, line):
        self.writer.write(line + "\n")
        self.writer.flush()

    def rpc(self, method, params):
        self.seq += 1
        self.send(json.dumps(dict(jsonrpc="2.0", id=self.seq, method=method, params=params)))
        while True:
            reply = json.loads(self.reader.readline())
            if reply.get("id") == self.seq:
                return reply["result"]

    def run(self, command):
        self.deadline = time.monotonic() + 15
        try:
            return self.request(command)
        finally:
            self.deadline = math.inf

    def request(self, command):
        if not self.mcp:
            self.send(command)
            return json.loads(self.reader.readline())
        result = self.rpc("tools/call", dict(name="run", arguments=dict(cmd=command, timeout_ms=5000)))
        if result.get("isError"):
            raise RuntimeError(result)
        return result["content"][0]["text"].rstrip().rsplit("\n", 1)[0]


def wc_cases(directory):
    cases = {}
    for name, pattern in [
        ("ascii", b"one two\tthree four five\r\n"),
        ("mixed", "one β\t世界 four 😀\r\n".encode()),
        ("binary", bytes(range(256))),
    ]:
        path = directory / (name + ".bin")
        size = 4 * 1024 * 1024
        path.write_bytes((pattern * (size // len(pattern) + 1))[:size])
        for option in ("", "-m", "-L", "-lwmcL"):
            cases[name + (option or "-default")] = (f"wc {option} {path.as_posix()}", "")
    return cases


def benchmark(exes, warm, count, writer, cases):
    rng = random.Random(73)
    with ExitStack() as stack:
        sessions = {k: Session(stack, v) for k, v in exes.items()} if warm else {}
        samples = {(task, key): [] for task in cases for key in exes}
        expected = {}
        for i in range(-2, count):
            order = list(samples)
            rng.shuffle(order)
            for task, key in order:
                exe = exes[key]
                cmd = cases[task][0 if exe else 1]
                args = [exe, "run", cmd] if exe else [*PWSH, cmd]
                start = time.perf_counter_ns()
                if warm:
                    out = sessions[key].run(cmd)
                else:
                    out = subprocess.check_output(args, encoding="utf8", timeout=15)
                elapsed = (time.perf_counter_ns() - start) / 1e6
                value = out.strip()
                if task == "hash" and exe:
                    value = value.split()[0]
                if not value or expected.setdefault(task, value) != value:
                    raise ValueError((task, key, value[:90], expected.get(task, "")[:90]))
                if i >= 0:
                    samples[task, key].append(elapsed)
        for (task, key), times in samples.items():
            for trial, ms in enumerate(times, 1):
                writer.writerow(["warm" if warm else "fresh", task, key, trial, ms])
            print("warm" if warm else "fresh", task, key,
                  round(statistics.median(times), 3),
                  round(sorted(times)[math.ceil(.95 * count)-1], 3), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--wc", action="store_true", help="Compare wc against a baseline fastsh build")
    parser.add_argument("--exe", type=Path, default=Path("target/blood/fastsh.exe"))
    parser.add_argument("--warm", type=int, default=60)
    parser.add_argument("--fresh", type=int, default=11)
    parser.add_argument("--rg-exe", type=Path, help="Also measure PowerShell bypassing PATH shims")
    parser.add_argument("--csv", type=Path, default=Path("target/windows-timings.csv"))
    opts = parser.parse_args()
    if opts.wc and not opts.baseline:
        parser.error("--wc requires --baseline")
    if opts.rg_exe:
        direct = opts.rg_exe.resolve(strict=True).as_posix().replace("'", "''")
        CASES["direct-rg"] = (CASES["search"][0], f"& '{direct}' -c 'fn ' blood_accel/app/commands.blood")
    engines = {"pwsh": None, "fork": str(opts.exe.resolve())}
    if opts.baseline:
        engines["upstream"] = str(opts.baseline.resolve())
    print("mode task engine median_ms p95_ms")
    with ExitStack() as stack:
        cases = CASES
        if opts.wc:
            del engines["pwsh"]
            directory = stack.enter_context(tempfile.TemporaryDirectory(dir="target"))
            cases = wc_cases(Path(directory).resolve().relative_to(Path.cwd()))
        file = stack.enter_context(opts.csv.open("w", newline="", encoding="utf8"))
        rows = csv.writer(file)
        rows.writerow(["mode", "task", "engine", "trial", "ms"])
        if opts.warm:
            benchmark(engines, True, opts.warm, rows, cases)
        if opts.fresh:
            benchmark(engines, False, opts.fresh, rows, cases)
