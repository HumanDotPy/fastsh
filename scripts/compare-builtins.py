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
set -o pipefail; false | true
date -u -d @0 '+%Y-%m-%dT%H:%M:%SZ'
date -u -d @0
date -u -d @946684800 '+%Y-%m-%d %H:%M:%S %s'
date -u -d @1234567890 '+%Y-%m-%dT%H:%M:%SZ %s %j %u'
date -u -d '2001-02-03 04:05:06' '+%Y-%m-%d %H:%M:%S %s'
date -u -d 2020-02-29 '+%Y-%m-%d %j %u'
date -u -r ../diff-fixtures/diff-a '+%Y-%m-%dT%H:%M:%SZ'
date -u -d nope +%s
test -s text
test -s empty
test -e missing
test ! -e missing
test abc
test ""
[ -e text -a -f extra ]
[ -e text -o -e missing ]
[ ! -d text ]
[ -d text ]
[ -n abc -a -z '' ]
[ abc = abc -a abc != abd ]
[ abc = abd ]
[ "" = "" ]
[ 7 -eq 7 ]
[ 7 -ne 8 ]
[ 2 -lt 3 ]
[ 2 -le 2 ]
[ 9 -gt 2 ]
[ 3 -ge 3 ]
[ 3 -lt 2 ]
[ -f missing ]
test -f text && echo yes
[ -f text ] && test ! -d text
echo -n one; echo two
echo -n ''
echo -ne 'a\tb'
echo -n -e 'a\tb'
echo -e 'a\tb\nc'
echo -e 'a\cignored'; echo tail
echo -E 'a\tb'
echo 'a\tb'
echo -e 'a\\b'
echo -e 'x\rY'
diff ../diff-fixtures/diff-a ../diff-fixtures/diff-b
diff -u ../diff-fixtures/diff-a ../diff-fixtures/diff-b
diff -u ../diff-fixtures/diff-a ../diff-fixtures/diff-a
set -o pipefail; diff -u ../diff-fixtures/diff-a ../diff-fixtures/diff-b | cat
cat ../diff-fixtures/diff-a | diff - ../diff-fixtures/diff-b
cat ../diff-fixtures/diff-b | diff - ../diff-fixtures/diff-a
cat ../diff-fixtures/diff-a | diff -u - ../diff-fixtures/diff-b
diff -u ../diff-fixtures/diff-a - < ../diff-fixtures/diff-b
p=$(mktemp tmp.XXXXXX) && test -f "$p" && rm "$p" && echo ok
p=$(mktemp tmp.XXXXXX); basename "$p" | grep -q '^tmp\.[A-Za-z0-9][A-Za-z0-9][A-Za-z0-9][A-Za-z0-9][A-Za-z0-9][A-Za-z0-9]$' && test -f "$p" && rm "$p" && echo ok
d=$(mktemp -d tmp.XXXXXX) && test -d "$d" && rm -r "$d" && echo ok
p=$(mktemp -u tmp.XXXXXX) && test ! -e "$p" && echo ok
p=$(mktemp -p . tmp.XXXXXX) && test -f "$p" && rm "$p" && echo ok
rm -f missing && test ! -e missing
rm -f extra missing && test ! -e extra
rm -rf missing && test ! -e missing
mkdir d && touch d/a && rm -r d && test ! -e d
mkdir d && touch d/a && rm -R d && test ! -e d
mkdir d && touch d/a && rm -rf d && test ! -e d
mkdir d && touch d/a && rm -fr d && test ! -e d
mkdir d && touch d/a && rm -r d extra && test ! -e d && test ! -e extra
rm missing
touch ./-dash && rm -- -dash && test ! -e ./-dash
touch 'a b' && rm -f 'a b' && test ! -e 'a b'""".splitlines()


def run(exe: Path, folder: Path, script: str) -> tuple[int, str, str]:
    folder.mkdir()
    fixtures = folder.parent / "diff-fixtures"
    try:
        fixtures.mkdir(exist_ok=True)
        (fixtures / "diff-a").write_bytes(b"l01\nl02\nl03\nl04\nl05\nl06\nl07\nl08\nl09\nl10\nl11\nl12\n")
        (fixtures / "diff-b").write_bytes(b"l01\nL02\nl03\nl04\nl05\nl07\nl08\nl09\nl10\nL11\nextra\nl12\n")
        for name in ("diff-a", "diff-b"):
            os.utime(fixtures / name, (946684800, 946684800))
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
            # The 3.2.0 reference can route date through Git Bash. Pin diagnostic quoting.
            env={**os.environ, "FASTSH_NO_METRICS": "1", "LC_ALL": "C", "LANG": "C"},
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
            "date -u -d nope +%s": 1,
            "test -s empty": 1,
            "test -e missing": 1,
            'test ""': 1,
            "[ -d text ]": 1,
            "[ abc = abd ]": 1,
            "[ 3 -lt 2 ]": 1,
            "[ -f missing ]": 1,
            "diff ../diff-fixtures/diff-a ../diff-fixtures/diff-b": 1,
            "diff -u ../diff-fixtures/diff-a ../diff-fixtures/diff-b": 1,
            "set -o pipefail; diff -u ../diff-fixtures/diff-a ../diff-fixtures/diff-b | cat": 1,
            "cat ../diff-fixtures/diff-a | diff - ../diff-fixtures/diff-b": 1,
            "cat ../diff-fixtures/diff-b | diff - ../diff-fixtures/diff-a": 1,
            "cat ../diff-fixtures/diff-a | diff -u - ../diff-fixtures/diff-b": 1,
            "diff -u ../diff-fixtures/diff-a - < ../diff-fixtures/diff-b": 1,
            "rm missing": 1,
        }.get(script, 0)
        if reply["timed_out"] or proc.returncode != expected or reply["exit_code"] != expected:
            raise RuntimeError(f"{exe.name} failed on {script!r} (expected {expected})")
        return proc.returncode, reply["stdout"], reply["stderr"]
    finally:
        shutil.rmtree(folder)
        shutil.rmtree(fixtures, ignore_errors=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, default=None)
    parser.add_argument("--exe", type=Path, default=Path("target/blood/fastsh.exe"))
    opts = parser.parse_args()
    registry = Path(__file__).resolve().parents[1] / "blood_accel/app/registry.blood"
    match = re.search(r'match name \{\s*(.*?)\s*=> true,', registry.read_text(encoding="utf8"), re.S)
    if not match:
        raise ValueError("Unable to parse registered built-in names from blood_accel/app/registry.blood")
    names = set(re.findall(r'"([^"]+)"', match.group(1))) - {"chmod", "ln"}
    mismatch = names.symmetric_difference(cmd.split()[0] for cmd in COMMANDS)
    if mismatch:
        raise ValueError(f"Update the command examples for {sorted(mismatch)}")
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp) / "case"
        exe = opts.exe.resolve(strict=True)
        baseline = opts.baseline.resolve(strict=True) if opts.baseline is not None else None
        for script in COMMANDS + FEATURES:
            candidate = run(exe, folder, script)
            if baseline is not None:
                reference = run(baseline, folder, script)
                if reference != candidate:
                    raise ValueError(f"Different CLI output for {script!r}")
    mode = "matched baseline" if opts.baseline is not None else "verified natively"
    print(f"{len(names)} registered commands and {len(FEATURES)} feature cases {mode}")


if __name__ == "__main__":
    main()
