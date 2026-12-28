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

# Keep the registry smoke set separate from option and pipeline coverage.
FEATURES = r"""xargs -n1 -P2 -t echo item <text
xargs -I{} echo 'item={}' <text
xargs -0 -n1 echo <nul-list
xargs -r echo skip <empty
xargs -n1 printf '<%s>\n' <quoted
find . -maxdepth 1 -type f \( -name text -o -name extra \)
find . -type f -size +0c -name 'sample.*' -print0
find . -type f -newermt @0 -name text -exec echo '{}' \;
find . -type f -name 'sample.*' -exec echo '{}' +
find . -type f -name 'sample.*' -print0 | xargs -0 -n1 echo
fd -t f --changed-within 1d text
stat -c '%s %h %F %n %a' text empty
stat --printf '%n\t%s\n' extra
stat -l text
compact chatter
sort -t: -k2,2n -k1,1 words
sort -V versions
sort -nru numbers
sort -r text extra
printf '+5\n3\n' | sort -n
printf '90071992547409931\n90071992547409930\n' | sort -nu
printf '2000K\n1M\n5\n-1K\n' | sort -h
printf '1.10\n1.9\n1.0~rc1\n1.0\n1.0.1\n' | sort -V
printf 'x 1.10\ny 1.9\nz 1.10\n' | sort -k2V
printf '1.01\n1.1\n' | sort -Vu
printf 'b\nA\na\nB\n_\n' | sort -f
printf 'a  2\nb 1\n' | sort -b -k2,2
printf '2 b\n1 x\n2 a\n' | sort -s -k1,1
awk 'BEGIN {print 1/3}'
awk '{n+=length($1)} END {print n}' text
awk -F: '{sum[$1]+=$2} END {print sum["a"]}' words
jq -c 'sort_by(.n) | map(.name)' array.json
sed -n '1,2s/a/A/gp' text
rg -M 3 alpha text
cut -d: -f2 words
tr a-z A-Z <text
seq -w -s, -2 3 13
seq 1.20 -0.3 -.03
seq 999999999999999999999999999997 999999999999999999999999999999
seq 1 0 3
seq 9 1
printf '%#08x %+d %o %.2f\n' 31 7 12 3.125
printf '%q\n' 'a b' 'x,y' '#hash' ''
printf '%*.*s\n' 6 3 abcdef
printf -v LABEL '%03d-%s' 3 item; echo "$LABEL"
printf -vLABEL '%s' plain; echo "$LABEL"
printf '%d\n' 42 08 12bad 9223372036854775808
printf '%u\n' -1 18446744073709551616
printf '%e %g %.4f' 123.5 3 0.5
printf '%d %x' 0x20 020
printf '%b' 'a\nb\cignored'
printf '\n\nabc\n\n\n' | cat -nbs - text
cat -n extra text
echo new | tee -a text extra; cat text extra
ls -Sr text empty extra
ls -dF . text
ls -R .
ls -1r
ls -S
ls -dF . | cat
mkdir sub; ls | cat
mkdir sub; ls -p | cat
rg alpha text | cat
rg -n alpha text | cat
rg alpha text >out; cat out
du -b text extra
du -sh text extra
du -d0 .
du -h
du -s
basename path/to/name.txt .txt
dirname path/to/name.txt
env -i ALPHA=a BETA=b printenv -0 BETA ALPHA
env -i X=one env -u X printenv X
false | true; echo "${PIPESTATUS[@]}"
true | false | true; echo ${PIPESTATUS[1]}
set -o pipefail; false | true; echo $?
set -o pipefail; false | true""".splitlines()


def run(exe: Path, folder: Path, script: str) -> tuple[int, str, str]:
    folder.mkdir()
    try:
        (folder / "text").write_bytes(b"alpha\nbeta\n")
        (folder / "extra").write_bytes(b"abc\n")
        (folder / "sample.json").write_bytes(b'{"x":42}')
        (folder / "sample.rs").write_bytes(b"pub fn demo() {}\n")
        (folder / "empty").write_bytes(b"")
        (folder / "quoted").write_bytes(b"'a b' c\\ d\n")
        (folder / "nul-list").write_bytes(b"a b\0c\0")
        (folder / "words").write_bytes(b"a:10\nb:2\na:2\n")
        (folder / "numbers").write_bytes(b"11\n2\n2\n-1\n")
        (folder / "versions").write_bytes(b"v10\nv2\nv1\n")
        (folder / "chatter").write_bytes(b"\x1b[32mready\x1b[0m\n" * 5 + b"error: stop\n")
        (folder / "array.json").write_bytes(b'[{"name":"b","n":2},{"name":"a","n":1}]')
        proc = subprocess.run(
            [exe, "run", "--json", "--no-stdin", "--cwd", folder, "--", script],
            capture_output=True,
            timeout=15,
            env={**os.environ, "FASTSH_NO_METRICS": "1"},
        )
        reply = json.loads(proc.stdout)
        expected = {
            "false": 1,
            "exit 7": 7,
            "seq 1 0 3": 1,
            r"printf '%d\n' 42 08 12bad 9223372036854775808": 1,
            r"printf '%u\n' -1 18446744073709551616": 1,
            "env -i X=one env -u X printenv X": 1,
            "set -o pipefail; false | true": 1,
        }.get(script, 0)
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
        for script in COMMANDS + FEATURES:
            reference = run(opts.baseline.resolve(strict=True), folder, script)
            candidate = run(opts.exe.resolve(strict=True), folder, script)
            if reference != candidate:
                raise ValueError(f"Different CLI output for {script!r}")
    print(f"{len(names)} registered commands and {len(FEATURES)} feature cases matched")


if __name__ == "__main__":
    main()
