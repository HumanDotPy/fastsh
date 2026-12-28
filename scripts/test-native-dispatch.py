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
        ("lf.txt", b"one\ntwo\nthree\n"),
        ("crlf.txt", b"one\r\ntwo\r\nthree\r\n"),
    ):
        (repo / name).write_bytes(data)
    git_run("add", "--", "a.txt", "dir/b.txt", "removed.txt", "lf.txt", "crlf.txt")
    git_run("commit", "-q", "-m", "initial fixture")
    for day, name in enumerate(("second.txt", "third.txt", "fourth.txt"), 3):
        (repo / name).write_bytes(f"{name}\n".encode())
        git_run("add", "--", name)
        stamp = f"2020-01-{day:02d}T03:04:05Z"
        env["GIT_AUTHOR_DATE"] = env["GIT_COMMITTER_DATE"] = stamp
        git_run("commit", "-q", "-m", f"add {name}")
    (repo / "a.txt").write_bytes(b"alpha staged\n")
    git_run("add", "--", "a.txt")
    (repo / "dir/b.txt").write_bytes(b"beta changed\n")
    (repo / "added.txt").write_bytes(b"added staged\n")
    git_run("add", "--", "added.txt")
    (repo / "removed.txt").unlink()
    (repo / "notes.txt").write_bytes(b"untracked\n")
    (repo / "lf.txt").write_bytes(b"one\ntwo changed\nthree\nfour\n")
    (repo / "crlf.txt").write_bytes(b"one\r\ntwo changed\r\nthree\r\nfour\r\n")
    native = _native_env(root)
    cases = (
        ("git ls-files", ("ls-files",)),
        ("git status --porcelain", ("status", "--porcelain")),
        ("git status -s", ("status", "-s")),
        ("git diff --name-only", ("diff", "--name-only")),
        ("git diff --cached --name-status", ("diff", "--cached", "--name-status")),
        ("git rev-parse --short HEAD", ("rev-parse", "--short", "HEAD")),
        ("git log --oneline", ("log", "--oneline")),
        ("git log -1 --oneline", ("log", "-1", "--oneline")),
        ("git log --oneline -3", ("log", "--oneline", "-3")),
        ("git log --oneline -n 2", ("log", "--oneline", "-n", "2")),
        ("git log --oneline -n2", ("log", "--oneline", "-n2")),
        (
            "git log --oneline --max-count=2 --first-parent HEAD",
            ("log", "--oneline", "--max-count=2", "--first-parent", "HEAD"),
        ),
    )
    for command, args in cases:
        want = _ok(_run([git, *args], repo, env), f"git {args}")
        got = _fastsh(exe, command, repo, native)
        if not want or got != want:
            raise AssertionError(f"{command}: real={want!r} fastsh={got!r}")
    head = git_run("rev-parse", "--short", "HEAD")
    log2 = git_run("log", "--oneline", "-n", "2")
    files = git_run("ls-files")
    names = git_run("diff", "--name-only")
    shell_cases = (
        ("git rev-parse --short HEAD ; git log --oneline -n 2", head + log2),
        (
            "git rev-parse --verify refs/heads/missing ; git rev-parse --short HEAD",
            head,
        ),
        ("git rev-parse --short HEAD && git ls-files", head + files),
        (
            "git rev-parse --short HEAD || git rev-parse --verify refs/heads/missing",
            head,
        ),
        (
            "git rev-parse --verify refs/heads/missing || git rev-parse --short HEAD",
            head,
        ),
        (
            "git rev-parse --short HEAD\ngit log --oneline -n 2\ngit diff --name-only",
            head + log2 + names,
        ),
        (
            "git rev-parse --short HEAD\r\ngit log --oneline -n 2\r\ngit diff --name-only",
            head + log2 + names,
        ),
        ("git ls-files | wc -l", f"{len(files.splitlines())}\n"),
        (
            "git log --oneline | wc -l",
            f"{len(git_run('log', '--oneline').splitlines())}\n",
        ),
        (
            "git status --porcelain | wc -l",
            f"{len(git_run('status', '--porcelain').splitlines())}\n",
        ),
    )
    for command, want in shell_cases:
        got = _fastsh(exe, command, repo, native)
        if got != want:
            raise AssertionError(f"{command}: real={want!r} fastsh={got!r}")
    short_circuit = _fastsh_proc(
        exe,
        "git rev-parse --verify refs/heads/missing && git rev-parse --short HEAD",
        repo,
        native,
    )
    if short_circuit.returncode == 0 or short_circuit.stdout:
        raise AssertionError("&& did not short-circuit")
    fallback = _env(root)
    fallback.update(
        GIT_CONFIG_GLOBAL=str(cfg), GIT_CONFIG_SYSTEM=str(cfg),
        GIT_CONFIG_NOSYSTEM="1", GIT_TERMINAL_PROMPT="0", GIT_PAGER="cat",
        PAGER="cat", FASTSH_NO_METRICS="1",
    )
    if shutil.which("git", path=fallback["PATH"]) is None:
        raise AssertionError("fallback PATH does not contain git")
    git_run("config", "--local", "core.abbrev", "12")
    for command, args in (
        ("git rev-parse --short HEAD", ("rev-parse", "--short", "HEAD")),
        ("git log -1 --oneline", ("log", "-1", "--oneline")),
    ):
        declined = _fastsh_proc(exe, command, repo, native)
        if declined.returncode == 0:
            raise AssertionError(f"native did not decline config mutation: {command}")
        want = git_run(*args)
        got = _fastsh(exe, command, repo, fallback)
        if got != want or len(want.split()[0]) != 12:
            raise AssertionError(f"fallback mismatch after config mutation: {command}")
    git_run("config", "--local", "--unset", "core.abbrev")
    expected_head = git_run("rev-parse", "--short", "HEAD")
    restored = _fastsh(exe, "git rev-parse --short HEAD", repo, native)
    if restored != expected_head:
        raise AssertionError("head mismatch after config reset")
    version = _fastsh_proc(exe, "git --version", repo, native)
    if version.returncode == 0:
        raise AssertionError("git --version succeeded without git.exe on PATH")
    negatives = (
        ("command-config", "git -c core.abbrev=12 rev-parse --short HEAD", native),
        (
            "env-config-count",
            "git rev-parse --short HEAD",
            {
                **native,
                "GIT_CONFIG_COUNT": "1",
                "GIT_CONFIG_KEY_0": "core.abbrev",
                "GIT_CONFIG_VALUE_0": "12",
            },
        ),
        (
            "env-config-parameters",
            "git rev-parse --short HEAD",
            {**native, "GIT_CONFIG_PARAMETERS": "'core.abbrev=12'"},
        ),
        ("git-dir", "git rev-parse --short HEAD", {**native, "GIT_DIR": str(repo / ".git")}),
        ("git-work-tree", "git rev-parse --short HEAD", {**native, "GIT_WORK_TREE": str(repo)}),
        (
            "git-index-file",
            "git rev-parse --short HEAD",
            {**native, "GIT_INDEX_FILE": str(repo / ".git" / "index")},
        ),
    )
    for label, command, case_env in negatives:
        proc = _fastsh_proc(exe, command, repo, case_env)
        if proc.returncode == 0:
            raise AssertionError(f"expected fallback failure: {label}")
    restored = _fastsh(exe, "git rev-parse --short HEAD", repo, native)
    if restored != expected_head:
        raise AssertionError("head mismatch after negative controls")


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
