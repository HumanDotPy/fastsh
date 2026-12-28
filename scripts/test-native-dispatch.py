#!/usr/bin/env python3
from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Sequence

_KEEP = {
    "SYSTEMROOT", "WINDIR", "COMSPEC", "PROGRAMFILES", "PROGRAMFILES(X86)",
    "PROGRAMW6432", "PATHEXT", "SYSTEMDRIVE",
}


def _env(root: Path, path: str | None = None) -> dict[str, str]:
    home, temp = root / "home", root / "temp"
    home.mkdir(parents=True, exist_ok=True)
    temp.mkdir(parents=True, exist_ok=True)
    env = {k: v for k, v in os.environ.items() if k.upper() in _KEEP}
    if path is None:
        path = next((v for k, v in os.environ.items() if k.upper() == "PATH"), "")
    env.update(
        PATH=path, HOME=str(home), USERPROFILE=str(home),
        LOCALAPPDATA=str(home), APPDATA=str(home), TEMP=str(temp),
        TMP=str(temp), LC_ALL="C", LANG="C",
    )
    return env


def _native_env(root: Path) -> dict[str, str]:
    empty = root / "empty-bin"
    empty.mkdir(parents=True, exist_ok=True)
    env = _env(root, str(empty))
    env.update(FASTSH_NATIVE_ONLY="1", FASTSH_NO_METRICS="1")
    if shutil.which("git", path=env["PATH"]) is not None:
        raise AssertionError("isolated PATH contains git")
    return env


def _run(
    argv: Sequence[str],
    cwd: Path,
    env: dict[str, str],
    data: bytes = b"",
) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        list(argv), cwd=cwd, env=env, input=data,
        capture_output=True, timeout=15, check=False,
    )


def _ok(proc: subprocess.CompletedProcess[bytes], label: str) -> str:
    if proc.returncode:
        raise AssertionError(f"{label} failed ({proc.returncode}): {proc.stderr!r}")
    return proc.stdout.decode("utf-8", "replace").replace("\r\n", "\n").replace("\r", "\n")


def _fastsh_proc(
    exe: Path,
    command: str,
    cwd: Path,
    env: dict[str, str],
    data: bytes | None = None,
) -> subprocess.CompletedProcess[bytes]:
    flag = "--stdin" if data is not None else "--no-stdin"
    argv = [str(exe), "run", flag, "--", command]
    return _run(argv, cwd, env, b"" if data is None else data)


def _fastsh(
    exe: Path,
    command: str,
    cwd: Path,
    env: dict[str, str],
    data: bytes | None = None,
) -> str:
    return _ok(_fastsh_proc(exe, command, cwd, env, data), command)


def test_native_git(exe: Path, root: Path) -> None:
    git = shutil.which("git")
    if git is None:
        raise RuntimeError("real git.exe not found on PATH")
    repo = root / "git-repo"
    repo.mkdir()
    cfg = root / "empty.gitconfig"
    cfg.write_bytes(b"")
    env = _env(root)
    env.update(
        GIT_CONFIG_GLOBAL=str(cfg), GIT_CONFIG_SYSTEM=str(cfg),
        GIT_CONFIG_NOSYSTEM="1", GIT_TERMINAL_PROMPT="0", GIT_PAGER="cat",
        PAGER="cat", GIT_AUTHOR_DATE="2020-01-02T03:04:05Z",
        GIT_COMMITTER_DATE="2020-01-02T03:04:05Z",
    )

    def git_run(*args: str) -> str:
        return _ok(_run([git, *args], repo, env), "git " + " ".join(args))

    git_run("-c", "init.defaultBranch=main", "init", "-q")
    for key, value in (
        ("user.name", "Fastsh Test"),
        ("user.email", "fastsh@example.invalid"),
        ("commit.gpgsign", "false"),
        ("core.autocrlf", "false"),
        ("core.safecrlf", "false"),
    ):
        git_run("config", "--local", key, value)
    (repo / "dir").mkdir()
    for name, data in (
        ("a.txt", b"alpha\n"),
        ("dir/b.txt", b"beta\n"),
        ("removed.txt", b"removed\n"),
    ):
        (repo / name).write_bytes(data)
    git_run("add", "--", "a.txt", "dir/b.txt", "removed.txt")
    git_run("commit", "-q", "-m", "initial fixture")
    (repo / "a.txt").write_bytes(b"alpha staged\n")
    git_run("add", "--", "a.txt")
    (repo / "dir/b.txt").write_bytes(b"beta changed\n")
    (repo / "added.txt").write_bytes(b"added staged\n")
    git_run("add", "--", "added.txt")
    (repo / "removed.txt").unlink()
    (repo / "notes.txt").write_bytes(b"untracked\n")
    native = _native_env(root)
    cases = (
        ("git ls-files", ("ls-files",)),
        ("git status --porcelain", ("status", "--porcelain")),
        ("git status -s", ("status", "-s")),
        ("git diff --name-only", ("diff", "--name-only")),
        ("git diff --cached --name-status", ("diff", "--cached", "--name-status")),
        ("git rev-parse --short HEAD", ("rev-parse", "--short", "HEAD")),
        ("git log -1 --oneline", ("log", "-1", "--oneline")),
    )
    for command, args in cases:
        want = _ok(_run([git, *args], repo, env), f"git {args}")
        got = _fastsh(exe, command, repo, native)
        if not want or got != want:
            raise AssertionError(f"{command}: real={want!r} fastsh={got!r}")
    version = _fastsh_proc(exe, "git --version", repo, native)
    if version.returncode == 0:
        raise AssertionError("git --version succeeded without git.exe on PATH")
    override = {
        **native,
        "GIT_CONFIG_COUNT": "1",
        "GIT_CONFIG_KEY_0": "core.abbrev",
        "GIT_CONFIG_VALUE_0": "12",
    }
    negatives = (
        ("git -c core.abbrev=12 rev-parse --short HEAD", native),
        ("git rev-parse --short HEAD", override),
    )
    for command, case_env in negatives:
        proc = _fastsh_proc(exe, command, repo, case_env)
        if proc.returncode == 0:
            raise AssertionError(f"expected fallback failure: {command}")
    expected_head = _ok(
        _run([git, "rev-parse", "--short", "HEAD"], repo, env),
        "git rev-parse --short HEAD",
    )
    restored = _fastsh(exe, "git rev-parse --short HEAD", repo, native)
    if restored != expected_head:
        raise AssertionError(f"head after negative controls: {restored!r}")


def test_find(exe: Path, root: Path) -> None:
    work = root / "find-work"
    (work / "sub").mkdir(parents=True)
    names = [
        "plain.txt", "semi;colon.txt", "amp&and.txt",
        "dollar$(touch${IFS}PWNED).txt", "backtick`id`.txt", "paren(1).txt",
    ]
    for name in names:
        (work / name).write_bytes(b"x\n")
    (work / "sub" / "nested.txt").write_bytes(b"x\n")
    want = sorted([*names, "sub/nested.txt"])
    env = _native_env(root)

    def rel(text: str) -> str:
        path = text.replace("\\", "/")
        return path[2:] if path.startswith("./") else path

    semi = _fastsh(exe, r"find . -type f -exec echo {} \;", work, env)
    if sorted(rel(x) for x in semi.splitlines() if x) != want:
        raise AssertionError(f"find ; output: {semi!r}")
    sh_semi = _fastsh(
        exe,
        "find . -type f -exec sh -c 'echo \"$1\"' _ {} \\;",
        work,
        env,
    )
    if sorted(rel(x) for x in sh_semi.splitlines() if x) != want:
        raise AssertionError(f"find sh ; output: {sh_semi!r}")
    plus = _fastsh(exe, "find . -type f -exec echo {} +", work, env)
    lines = plus.splitlines()
    if len(lines) != 1 or sorted(rel(x) for x in lines[0].split() if x) != want:
        raise AssertionError(f"find + output: {plus!r}")
    if (work / "PWNED").exists():
        raise AssertionError("find executed metacharacters")


def test_xargs_n1(exe: Path, root: Path) -> None:
    work = root / "xargs-n1"
    work.mkdir()
    names = [
        "plain.txt", "semi;echo.txt", "amp&and.txt",
        "dollar$(touch${IFS}PWNED).txt", "backtick`id`.txt", "paren(1).txt",
    ]
    data = ("\n".join(names) + "\n").encode()
    out = _fastsh(
        exe,
        'xargs -n1 sh -c \'echo "$1"\' _',
        work,
        _native_env(root),
        data,
    )
    if out.splitlines() != names or list(work.iterdir()):
        raise AssertionError(f"xargs -n1: {out!r} {list(work.iterdir())!r}")


def test_xargs0_cat(exe: Path, root: Path) -> None:
    work = root / "xargs-0"
    work.mkdir()
    files = {
        "plain.txt": b"one\n",
        "space name.txt": b"two\n",
        "semi;colon & $HOME.txt": b"three\n",
        "dollar$(touch${IFS}PWNED).txt": b"four\n",
        "backtick`id`.txt": b"five\n",
        "quote'single.txt": b"six\n",
    }
    for name, content in files.items():
        (work / name).write_bytes(content)
    data = b"\0".join(name.encode() for name in files) + b"\0"
    out = _fastsh(
        exe,
        'xargs -0 sh -c \'cat "$@"\' _',
        work,
        _native_env(root),
        data,
    )
    want = b"".join(files.values()).decode()
    if out != want or {p.name for p in work.iterdir()} != set(files):
        raise AssertionError(f"xargs -0 mismatch: {out!r}")


def main(argv: list[str]) -> int:
    if len(argv) != 2:
        print("usage: test-native-dispatch.py EXE", file=sys.stderr)
        return 2
    exe = Path(argv[1]).resolve()
    if not exe.is_file():
        print(f"executable not found: {exe}", file=sys.stderr)
        return 2
    with tempfile.TemporaryDirectory(prefix="fastsh-native-") as tmp:
        root = Path(tmp)
        test_native_git(exe, root)
        test_find(exe, root)
        test_xargs_n1(exe, root)
        test_xargs0_cat(exe, root)
    print("native dispatch parity: 4 tests passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
