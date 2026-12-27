"""Compare one offline CLI example per fastsh registry entry on Windows."""
import argparse
import json
import os
import re
import shutil
import subprocess
import tempfile
from pathlib import Path

COMMANDS = r"""rg beta text
grep alpha text
fd text
find . -name text
ls text
cat text
head -n 1 text
tail -n 1 text
wc -lwmcL text
sort text
uniq text
sed 's/alpha/gamma/g' text
diff text text
[ -f text ]
cut -c 1 text
tr a A <text
tee out <text
xargs echo <text
seq 3
nl text
stat -c %s text
du text
basename a/b
dirname a/b
realpath text
mktemp tmp.XXXXXX >out && test -f "$(cat out)" && rm "$(cat out)"
touch touched && test -f touched
printf '%d' 42
which wc
env X=ok printenv X
date +literal
hostname
whoami
printenv FASTSH_NO_METRICS
time echo ok 2>/dev/null
fold -w 3 text
compact text
awk '{print $1}' text
jq .x sample.json
iconv -f utf-8 -t utf-8 text
outline sample.rs
slice text:1-2
fetch --help
websearch --help
mkdir sub && test -d sub
rm extra && test ! -f extra
cp text copy && cat copy
mv extra moved && cat moved
unset XYZ
cd . && pwd
export ABC=ok && echo "$ABC"
test -f text
echo hi
true
false
:
pwd
exit 7
set -e; echo hello
shopt -s nullglob; echo *.nothing
sleep 0
md5sum text
sha1sum text
sha256sum text
sha384sum text
sha512sum text""".splitlines()


def run(exe: Path, folder: Path, script: str) -> tuple[int, str, str]:
    folder.mkdir()
    try:
        (folder / "text").write_bytes(b"alpha\nbeta\n")
        (folder / "extra").write_bytes(b"abc\n")
        (folder / "sample.json").write_bytes(b'{"x":42}')
        (folder / "sample.rs").write_bytes(b"pub fn demo() {}\n")
        proc = subprocess.run(
            [exe, "run", "--json", "--no-stdin", "--cwd", folder, "--", script],
            capture_output=True,
            timeout=15,
            env={**os.environ, "FASTSH_NO_METRICS": "1"},
        )
        reply = json.loads(proc.stdout)
        expected = {"false": 1, "exit 7": 7}.get(script, 0)
        if reply["timed_out"] or proc.returncode != expected or reply["exit_code"] != expected:
            raise RuntimeError(f"{exe.name} failed on {script!r} (expected {expected})")
        return proc.returncode, reply["stdout"], reply["stderr"]
    finally:
        shutil.rmtree(folder)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", required=True, type=Path)
    parser.add_argument("--exe", type=Path, default=Path("target/release/fastsh.exe"))
    opts = parser.parse_args()
    source = Path(__file__).resolve().parents[1] / "src/shell/exec.rs"
    names = set(re.findall(r'BuiltinSpec::\w+\(\s*"([^"]+)"', source.read_text(encoding="utf8")))
    mismatch = names.symmetric_difference(cmd.split()[0] for cmd in COMMANDS)
    if mismatch:
        raise ValueError(f"Update the command examples for {sorted(mismatch)}")
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp) / "case"
        for script in COMMANDS:
            reference = run(opts.baseline.resolve(strict=True), folder, script)
            candidate = run(opts.exe.resolve(strict=True), folder, script)
            if reference != candidate:
                raise ValueError(f"Different CLI output for {script!r}")
    print(f"{len(names)} registered commands matched")


if __name__ == "__main__":
    main()
