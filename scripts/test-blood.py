"""Black-box tests for the Blood executable. All writes use a disposable home."""
import hashlib
import json
from http.server import BaseHTTPRequestHandler, HTTPServer
from threading import Thread
from contextlib import ExitStack
import os
from pathlib import Path
import runpy
import socket
import subprocess
import sys
import tempfile

exe = Path(sys.argv[1]).resolve(strict=True)


def check(home: Path) -> None:
    env = {k: v for k, v in os.environ.items()
           if k.upper() in {"SYSTEMROOT", "WINDIR", "PATH", "COMSPEC", "PROGRAMFILES"}}
    env.update({k: str(home) for k in
                ("USERPROFILE", "HOME", "LOCALAPPDATA", "APPDATA", "TEMP", "TMP")})

    def cli(*args: str, data: str = "") -> str:
        return subprocess.run([exe, *args], cwd=home, env=env, input=data,
                              encoding="utf-8", stdout=subprocess.PIPE,
                              timeout=15, check=True).stdout

    def raw(*args: str, data: bytes = b"") -> bytes:
        return subprocess.run([exe, *args], cwd=home, env=env, input=data,
                              stdout=subprocess.PIPE, timeout=15, check=True).stdout

    profiles = """.cursor .codex .omp/agent .gemini/config Claude devin
        .codeium/windsurf .zcode/cli .dsh/profiles/web .grok hermes .config/opencode
        .config/muse .pi/agent .openclaw .minimax .kimi-code .copilot .codebuddy
        .qoder .strata/data/agent/home/profiles/web .atomcode .config/crush"""
    for directory in profiles.split():
        (home / directory).mkdir(parents=True)
    config = home / ".claude.json"
    original = {"mcpServers": {"other": {"command": "existing"}}, "foo": 4}
    config.write_text(json.dumps(original))
    assert len(cli("install", "--dry-run", "--no-copy").splitlines()) == 24
    assert not (home / ".codex/config.toml").exists()
    assert len(cli("install", "--no-copy").splitlines()) == 24
    assert "fastsh" in json.loads(config.read_bytes())["mcpServers"]
    assert not cli("install", "--no-copy")
    assert len(cli("uninstall").splitlines()) == 24
    assert json.loads(config.read_bytes()) == original
    custom = home / ".cursor/mcp.json"
    contents = b'/* , } */ {"mcpServers":{"other":{"args":["//",]}, // comment\r\n},}'
    custom.write_bytes(contents)
    cli("install", "--no-copy", "--only", "cursor")
    assert b'"fastsh"' in custom.read_bytes()
    cli("uninstall", "--only", "cursor")
    assert custom.read_bytes() == contents
    fenced = home / "root with spaces"
    fenced.mkdir()
    rules = home / ".codex/AGENTS.md"
    rules.write_bytes(b"Existing project conventions.\r\n")
    setup = ("install", "--no-copy", "--root", str(fenced), "--with-rules", "--no-hooks")
    cli(*setup)
    assert json.loads(config.read_bytes())["mcpServers"]["fastsh"]["args"] == [
        "mcp", "--root", str(fenced)]
    assert "run_batch" in rules.read_text(encoding="utf8")
    assert not cli(*setup)
    cli("uninstall")
    assert rules.read_bytes() == b"Existing project conventions.\r\n"
    assert custom.read_bytes() == contents
    assert json.loads(config.read_bytes()) == original
    settings = home / ".claude/settings.json"
    user_hook = {"matcher": "Edit", "hooks": [{"type": "command", "command": "existing"}]}
    settings.write_text(json.dumps({"hooks": {"PreToolUse": [user_hook]}}))
    setup = ("install", "--no-copy", "--with-rules")
    cli(*setup)
    assert not cli(*setup)
    hooks = json.loads(settings.read_bytes())["hooks"]["PreToolUse"]
    assert hooks[0] == user_hook and len(hooks) == 2
    for host in ["antigravity", "claude-code", "atomcode", "zcode", "opencode"]:
        def hook(command: str) -> str:
            payload = {"tool_name": "Bash", "tool_input": {"command": command}}
            if host == "antigravity":
                payload = {"toolCall": {"name": "run_command", "args": {"CommandLine": command}}}
            return cli("hook", host, data=json.dumps(payload))
        assert "allow-shell" in hook("echo hello"), host
        assert "allow-shell" not in hook("echo hello # allow-shell")
    cli("uninstall")
    assert json.loads(settings.read_bytes())["hooks"]["PreToolUse"] == [user_hook]
    assert json.loads(cli("hook", "claude-code", data=json.dumps(
        {"tool_name": "Bash", "tool_input": {"command": "echo hello"}}))) == {}
    cli("install", "--no-mcp")
    assert (home / "fastsh/fastsh.exe").read_bytes() == exe.read_bytes()

    def rpc(*args: str, calls: list[tuple[str, dict]]) -> list[dict]:
        data = "".join(json.dumps(dict(jsonrpc="2.0", id=i, method="tools/call",
                        params=dict(name=name, arguments=opts))) + "\n"
                       for i, (name, opts) in enumerate(calls))
        replies = [json.loads(line) for line in cli("mcp", *args, data=data).splitlines()]
        assert [r["id"] for r in replies] == list(range(len(calls)))
        return [r["result"] for r in replies]

    def output(r: dict) -> str:
        return r["content"][0]["text"]

    assert cli("run", "--stdin", "cat", data="hello\n") == "hello\n"
    env["FASTSH_NATIVE_ONLY"] = "1"
    # SHA inputs span multiple reads. Reusing scratch storage must not leak a tail.
    pieces = {"empty": b"", "large": bytes(range(256)) * 4096 + b"last", "end": b"abc"}
    for filename, body in pieces.items():
        (home / filename).write_bytes(body)
    for algorithm in ("md5", "sha1", "sha256", "sha384", "sha512"):
        expected = "".join(f"{hashlib.new(algorithm, body).hexdigest()}  {filename}\n"
                           for filename, body in pieces.items())
        assert cli("run", f"{algorithm}sum empty large end") == expected
        assert cli("run", "--stdin", f"{algorithm}sum", data="abc") == (
            hashlib.new(algorithm, b"abc").hexdigest() + "  -\n")
    (home / "read-limit").write_text("hello 😀\n" + "middle\n" * 60000 + "end\n", encoding="utf8", newline="")
    reads = rpc(calls=[("run", dict(cmd=cmd)) for cmd in (
        "head -n 1 read-limit", "tail -n 1 read-limit", "head -c 7 read-limit",
        "echo changed >read-limit", "head -n 1 read-limit")])
    assert [output(reads[i]).splitlines()[0] for i in (0, 1, 2, 4)] == [
        "hello 😀", "end", "hello �", "changed"]
    escaped_rpc = rpc(calls=[("run", dict(cmd="echo '\"hello\"'\necho '😀'"))])
    assert output(escaped_rpc[0]).startswith('"hello"\n😀\n')
    # Reuse compiled matcher scratch across lines, files and multiple --counts patterns.
    (home / "header").write_text("x" * 4091 + "😀\nabc\nabcé\n", encoding="utf8", newline="")
    (home / "header2").write_text("x" * 8191 + "😀\nabc\nabcé\n", encoding="utf8", newline="")
    assert cli("run", "rg -co 'abcé?' header header2") == "header:2\nheader2:2\n"
    assert cli("run", "rg --counts -e '^abc' -e 'é$' header header2") == "^abc\t4\né$\t2\n"
    blob = b"\x00\xff\r\nA\x80"
    assert raw("run", "--stdin", "cat", data=blob) == blob
    assert raw("run", "--stdin", "cat | tee blob.bin", data=blob) == blob
    assert (home / "blob.bin").read_bytes() == blob
    escaped = "echo -ne 'A\\x00B\\xff'"
    assert raw("run", "--stdin", escaped) == b"A\x00B\xef\xbf\xbd"
    assert raw("run", "--stdin", escaped + " | cat") == b"A\x00B\xff"
    euro = b"\xe2\x82\xac\x00"
    assert raw("run", "--stdin", "iconv -f WINDOWS-1252 -t UTF-8", data=b"\x80\x00") == euro
    assert raw("run", "--stdin", "iconv -f UTF-8 -t WINDOWS-1252", data=euro) == b"\x80\x00"
    assert raw("run", "--stdin", "tr A B", data=blob) == blob.replace(b"A", b"B")
    for script in ("sleep .02s; sleep 2; touch late", "sleep 2 | tee late"):
        timed = subprocess.run([exe, "run", "--json", "--no-stdin", "--timeout-ms", "60", script],
                               cwd=home, env=env, capture_output=True, timeout=4)
        assert timed.returncode == 124 and json.loads(timed.stdout)["timed_out"], timed
        assert not (home / "late").exists()
    assert cli("run", "seq 6 | head -n -2 | tail -n +3") == "3\n4\n"
    assert cli("run", "printf '123456' | tail -c +3 | head -c -2") == "34"
    assert cli("run", "printf 'a\\nb\\nc\\nd\\n' | grep -A1 'a|c'") == "a\nb\nc\nd\n"
    assert cli("run", "set -e; false || echo ok; echo done") == "ok\ndone\n"
    assert cli("run", "mkdir copydir; echo keep >copydir/f; cp -r copydir copydir/sub "
               '2>/dev/null; echo "$?"; cat copydir/f') == "1\nkeep\n"
    assert not (home / "copydir/sub").exists()
    assert cli("run", "x=(3 7); ((x[1]+=2)); echo $((x[1]**2))") == "81\n"
    assert cli("run", "for ((i=0;i<3;i++)); do [ $i = 1 ] && continue; echo $i; done") == "0\n2\n"
    assert cli("run", "set -e; f() { false; echo yes; }; if f; then echo ok; fi") == "yes\nok\n"
    assert cli("run", "echo K >b; cp -n /dev/null b; cat b; cp -u /dev/null b; cat b; "
               "mkdir d; echo K >d/null; cp -T /dev/null d 2>/dev/null; echo $?; "
               "cat d/null; cp /dev/null b d; echo $?; wc -c <d/null") == "K\nK\n1\nK\n0\n0\n"
    jobs = [dict(id="a", cmd="echo hi"),
            dict(id="b", cmd='echo "$OUT_a"; cat "$FILE_a"', after=["a"])]
    assert "\nhi\nhi\n" in cli("batch", "--stdin", data=json.dumps(jobs))
    batch, cycle, start, write, end, listing = rpc(calls=[
        ("run_batch", dict(jobs=jobs + [dict(id="c", cmd="false"),
            dict(id="d", cmd="touch skipped", after=["c"]),
            dict(id="e", cmd="echo done", after_any=["c"])])),
        ("run_batch", dict(jobs=[dict(id="a", cmd="touch cycle", after=["b"]),
                                 dict(id="b", cmd="true", after=["a"])])),
        ("session", dict(action="start", cmd='read name; echo "greet $name"; sleep 1')),
        ("session", dict(action="write", id="s1", input="Blood\n", wait_for=r"greet [A-Z]\w+")),
        ("session", dict(action="read", id="s1", wait_for="@exit")),
        ("session", dict(action="list"))])
    assert "\nhi\nhi\n" in output(batch) and "\ndone\n" in output(batch)
    assert cycle["isError"] and not any((home / f).exists() for f in ["cycle", "skipped"])
    assert "started" in output(start) and "greet Blood" in output(write)
    assert "exited 0" in output(end) and "no active" in output(listing)
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        port = listener.getsockname()[1]
        bad, ready, killed = rpc(calls=[
            ("session", dict(action="start", cmd="true", wait_for="port:0")),
            ("session", dict(action="start", cmd="sleep 5", wait_for=f"port:{port}")),
            ("session", dict(action="kill", id="s1"))])
        assert bad["isError"] and "running" in output(ready) and "killed" in output(killed)
    payload = "abcdefghijklmnopqrstuvwxyz" * 32
    first, rest = rpc(calls=[
        ("session", dict(action="start", cmd=f"echo {payload}", wait_for="@exit",
                         max_output_bytes=128)),
        ("session", dict(action="read", id="s1", wait_for="@exit"))])
    assert payload in output(first) + output(rest)
    escaped = '"' * 7000
    chunks = rpc(calls=[
        ("session", dict(action="start", cmd=f"echo '{escaped}'", wait_for="@exit")),
        ("session", dict(action="read", id="s1", wait_for="@exit"))])
    assert all(len(json.dumps(output(r), ensure_ascii=False).encode()) - 2 <= 9200 for r in chunks)
    assert sum(output(r).count('"') for r in chunks) == len(escaped)
    del env["FASTSH_NATIVE_ONLY"]
    lines = [f"line{i:03} example data 012345678901234567890123456789\n" for i in range(1000)]
    (home / "sample").write_bytes("".join(lines).encode())
    (home / "quoted").write_bytes(b'"\\' * 4100)
    large, page, batch, quoted = rpc(calls=[
        ("run", dict(cmd="cat sample", max_output_bytes=32768)),
        ("run", dict(cmd="slice @1:10-11")),
        ("run_batch", dict(jobs=[dict(cmd="slice sample:1-12", reserve_output_bytes=900),
                                 dict(cmd="slice sample:13-75")], max_output_bytes=1500)),
        ("run", dict(cmd="cat quoted"))])
    text = output(large)
    assert len(text.encode()) <= 32768 and "line000" in text and "line999" in text
    assert "output capped:" in text and "@1" in text
    saved = Path(text.rsplit("file: ", 1)[1].split("]")[0])
    assert saved.parent.samefile(home) and saved.read_bytes().startswith((home / "sample").read_bytes())
    assert "10: line009" in output(page) and "11: line010" in output(page)
    odd = home / "issue#12,a.txt"
    odd.write_bytes(b"first\r\nsecond\r\nthird\r\n")
    assert cli("run", "slice -N -C 0 issue#12,a.txt:2,1-2,8- /dev/null:1-2") == (
        "==> issue#12,a.txt:2-2 (of 3) <==\nsecond\n\n"
        "==> issue#12,a.txt:1-2 (of 3) <==\nfirst\nsecond\n\n"
        "==> issue#12,a.txt:8-58 (of 3, past EOF) <==\n\n"
        "==> /dev/null:1-2 (of 0, past EOF) <==\n")
    assert "3: third" in cli("run", f"slice -C1 '{odd.as_posix()}:2'")
    (home / "@1").write_text("local file\n")
    local = rpc(calls=[("run", dict(cmd="cat sample", max_output_bytes=1024)),
                       ("run", dict(cmd="cat @1")), ("run", dict(cmd="cat < @1")),
                       ("run", dict(cmd="rm @1")), ("run", dict(cmd="head -n 1 < @1"))])
    assert "@1" in output(local[0])
    assert all(output(r).startswith("local file") for r in local[1:3]), local
    assert output(local[4]).startswith("line000"), local
    assert len(output(batch).encode()) <= 1500
    assert "12: line011" in output(batch) and "13: line012" in output(batch)
    assert len(json.dumps(output(quoted), ensure_ascii=False).encode()) - 2 <= 9200

    ledger = home / "inline.jsonl"
    env.update(FASTSH_METRICS_PATH=str(ledger), FASTSH_NO_METRICS="0")

    def inline(method: str, client: str = "", title: str = "", **params: object) -> dict:
        meta: dict[str, object] = {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                                   "io.modelcontextprotocol/clientCapabilities": {}}
        if client:
            meta["io.modelcontextprotocol/clientInfo"] = dict(name=client, title=title, version="1")
        return dict(jsonrpc="2.0", method=method, params=dict(_meta=meta, **params))

    def send(messages: list[dict]) -> list[dict]:
        data = "".join(json.dumps(dict(m, id=i)) + "\n" for i, m in enumerate(messages))
        return [json.loads(line)["result"] for line in cli("mcp", data=data).splitlines()]

    read = dict(cmd="cat sample")
    discovery, listing, first, small, again, mixed, session = send([
        inline("server/discover", "desktop-app", "Codex Desktop"),
        inline("tools/list"),
        inline("tools/call", name="run", arguments=read),
        inline("tools/call", "agy-cli", "Codex", name="run", arguments=read),
        inline("tools/call", name="run_batch", arguments=dict(cmds=["cat sample"])),
        inline("tools/call", "cursor-vscode", name="run_batch", arguments=dict(cmds=["cat sample", "echo ok"])),
        inline("tools/call", "claude", name="session", arguments=dict(action="list")),
    ])
    assert "2026-07-28" in discovery["supportedVersions"] and "${X/a/b}" in discovery["instructions"]
    assert len(listing["tools"]) == 3 and not session["isError"]
    for reply, limit in [(first, 32768), (small, 8800), (again, 32768), (mixed, 16384)]:
        size = len(output(reply).encode())
        assert limit // 2 < size <= limit, (size, limit)
    clients = [json.loads(line)["client"] for line in ledger.read_bytes().splitlines()]
    assert clients == ["codex", "antigravity", "codex", "cursor", "claude-desktop"], clients
    env["FASTSH_MAX_OUTPUT_BYTES"] = "950"
    limited, unlimited = send([
        inline("tools/call", "codex", name="run", arguments=read),
        inline("tools/call", name="run", arguments=dict(read, max_output_bytes=0)),
    ])
    assert len(output(limited).encode()) <= 950 < 32768 < len(output(unlimited).encode())
    for key in ("FASTSH_MAX_OUTPUT_BYTES", "FASTSH_METRICS_PATH", "FASTSH_NO_METRICS"):
        del env[key]
    requests: list[str] = []

    class Pages(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:
            pass

        def do_GET(self) -> None:
            requests.append(self.path)
            mime = "text/plain"
            body = b"# First\none\ntwo\n# Second\nthree\n"
            if self.path in ("/redirect", "/cross"):
                self.send_response(302)
                location = "/doc" if self.path == "/redirect" else base.replace("127.0.0.1", "localhost") + "/private"
                self.send_header("Location", location)
                self.end_headers()
                return
            if self.path.startswith("/search?"):
                mime = "application/json"
                hit = {"title": "Example", "url": base + "/private", "content": "text  snippet"}
                body = json.dumps({"results": [hit, hit]}).encode()
            elif self.path == "/html":
                mime = "text/html"
                body = b"<main><h1>Title</h1><p>Body</p><script>hidden</script></main>"
            elif self.path == "/binary":
                mime = "application/octet-stream"
                body = bytes(range(256))
            self.send_response(200)
            self.send_header("Content-Type", mime)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with HTTPServer(("127.0.0.1", 0), Pages) as http:
        base = f"http://127.0.0.1:{http.server_port}"
        worker = Thread(target=http.serve_forever, daemon=True)
        worker.start()
        env.update(SEARXNG_URL=base, FASTSH_NATIVE_ONLY="1")
        try:
            calls = [("run", dict(cmd=cmd)) for cmd in [
                f"fetch {base}/doc", f"fetch {base}/doc --lines 2-3",
                f"fetch {base}/doc --section First", f"fetch {base}/doc --find 'tw.'",
                f"fetch {base}/doc --fresh", f"fetch {base}/html",
                f"fetch {base}/binary -o saved.bin", f"fetch {base}/redirect",
                f"fetch {base}/cross", "fetch http://metadata.internal/",
                "websearch 'two words'", "websearch query --fetch 1"]]
            web = rpc(calls=calls)
            assert [i for i, r in enumerate(web) if r["isError"]] == [8, 9], web
            assert output(web[1]).startswith("one\ntwo\n")
            assert "Second" not in output(web[2]) and "two" in output(web[3])
            assert output(web[5]).startswith("# Title\n\nBody") and "hidden" not in output(web[5])
            assert (home / "saved.bin").read_bytes() == bytes(range(256))
            assert requests.count("/doc") == 3 and "/private" not in requests, requests
            assert "/search?q=two%20words&format=json" in requests
            assert output(web[10]).count("text snippet") == 1
            assert "[skipped:" in output(web[11])
        finally:
            del env["SEARXNG_URL"], env["FASTSH_NATIVE_ONLY"]
            http.shutdown()
            worker.join()
    assert cli("run", "--stdin", "rg -in -m 1 '^ab[0-9]+'", data="zz\nAB123\nab4\n") == "2:AB123\n"

    root, other = home / "work", home / "work2"
    root.mkdir()
    other.mkdir()
    (root / "ok").write_text("allowed")
    (other / "secret").write_text("outside")
    subprocess.run(["cmd.exe", "/d", "/c", "mklink", "/J", "work\\link", str(other)],
                   cwd=home, check=True, stdout=subprocess.PIPE)
    commands = ["cat ok", "cat ../work2/secret", "cat link/secret", "touch link/new",
                "echo x; cat ../work2/secret", "rg outside .",
                "slice ok:1-2 ../work2/secret:1-2", "slice link/secret:1-2",
                "rm -rf link/secret", "rm -rf ../work2", "mktemp -p link file.XXXXXX",
                "diff ok link/secret", "test -f link/secret"]
    replies = rpc("--root", str(root), calls=[("run", dict(cmd=c)) for c in commands])
    assert output(replies[0]).startswith("allowed"), replies
    assert all(r["isError"] for r in replies[1:]), replies
    assert [p.name for p in other.iterdir()] == ["secret"]
    assert (other / "secret").read_text() == "outside"
    (root / "@1").write_text("inside")
    ok, redirect = rpc("--root", str(root), calls=[
        ("run", dict(cmd="slice @1:1,1-2")), ("run", dict(cmd="cat < @1"))])
    assert output(ok).count("1: inside") == 2 and output(redirect).startswith("inside")

    old_path = env.get("PATH", "")
    env["FASTSH_NATIVE_ONLY"] = "1"
    env["PATH"] = ""
    env.update(FASTSH_PS_NAME="Ada", fastsh_ps_lower="Case",
               FASTSH_PS_EXISTING="outer")
    env.pop("FASTSH_PS_SCOPED", None)
    try:
        def pwsh(script: str) -> str:
            return cli("run", script)

        assert pwsh("$env:FASTSH_PS_NAME") == "Ada\n"
        assert pwsh("Write-Output hello") == "hello\n"
        assert pwsh("write-output $env:FASTSH_PS_NAME") == "Ada\n"
        assert pwsh("Write-Output $env:fastsh_ps_name") == "Ada\n"
        assert pwsh("Write-Output $env:FASTSH_PS_LOWER") == "Case\n"
        assert pwsh('Write-Output "Hello $env:FASTSH_PS_NAME!"') == "Hello Ada!\n"
        assert pwsh("Write-Output 'Hello $env:FASTSH_PS_NAME!'") == "Hello $env:FASTSH_PS_NAME!\n"
        assert pwsh("$env:FASTSH_PS_SCOPED='kept'; echo $env:FASTSH_PS_SCOPED") == "kept\n"
        assert pwsh('Write-Output "[$env:FASTSH_PS_SCOPED]"') == "[]\n"
        assert pwsh("$env:fastsh_ps_existing='inner'; echo $env:FASTSH_PS_EXISTING") == "inner\n"
        assert pwsh("$env:FASTSH_PS_EXISTING") == "outer\n"

        blob = b"\x00\xff\r\nA\x80"
        (home / "blob.bin").write_bytes(blob)
        assert pwsh("Copy-Item -LiteralPath blob.bin -Destination copy.bin") == ""
        assert (home / "copy.bin").read_bytes() == blob

        (home / "raw.txt").write_bytes(b"unterminated")
        assert pwsh("Get-Content -LiteralPath raw.txt -Raw") == "unterminated"
        assert pwsh("Set-Content -LiteralPath nonewline.txt -Value exact -NoNewline") == ""
        assert (home / "nonewline.txt").read_bytes() == b"exact"

        meta = 'a&b|c<d>e; $env:NOPE (x) "q"'
        assert pwsh(f"Set-Content -LiteralPath meta.txt -Value '{meta}'") == ""
        assert pwsh("Get-Content -LiteralPath meta.txt") == meta + "\n"

        (home / "ps[1].txt").write_bytes(b"alpha\nbeta\ngamma\n")
        assert pwsh("Get-Content -LiteralPath 'ps[1].txt'") == "alpha\nbeta\ngamma\n"
        assert pwsh("get-content -literalpath 'ps[1].txt' -tail 2") == "beta\ngamma\n"

        (home / "leaf.txt").write_bytes(b"leaf\n")
        (home / "psdir").mkdir()
        (home / "psdir/a.txt").write_bytes(b"a")
        (home / "psdir/b.txt").write_bytes(b"b")
        assert pwsh("Test-Path -LiteralPath leaf.txt -PathType Leaf") == "True\n"
        assert pwsh("test-path -literalpath psdir -pathtype leaf") == "False\n"
        assert pwsh("Test-Path -LiteralPath missing.txt -PathType Leaf") == "False\n"
        assert sorted(pwsh("Get-ChildItem -LiteralPath psdir -Name").splitlines()) == [
            "a.txt", "b.txt"]

        assert pwsh("Set-Content -LiteralPath out.txt -Value first") == ""
        assert pwsh("Add-Content -LiteralPath out.txt -Value second") == ""
        assert pwsh("Get-Content -LiteralPath out.txt") == "first\nsecond\n"
        assert pwsh("Set-Content -LiteralPath out.txt -Value reset") == ""
        assert pwsh("Get-Content -LiteralPath out.txt") == "reset\n"

        escapes = [
            "Get-Content -LiteralPath ../work2/secret",
            "Get-Content -LiteralPath link/secret",
            "Set-Content -LiteralPath link/escape -Value denied",
            "Add-Content -LiteralPath ../work2/secret -Value denied",
            "Test-Path -LiteralPath ../work2/secret -PathType Leaf",
            "Get-ChildItem -LiteralPath link -Name",
        ]
        denied = rpc("--root", str(root), calls=[
            ("run", dict(cmd=script)) for script in escapes])
        assert all(r["isError"] for r in denied), denied
        assert not (other / "escape").exists() and not (root / "escape").exists()
        assert (other / "secret").read_text() == "outside"
    finally:
        env["PATH"] = old_path
        del env["FASTSH_NATIVE_ONLY"]
        for key in ("FASTSH_PS_NAME", "fastsh_ps_lower", "FASTSH_PS_SCOPED",
                    "FASTSH_PS_EXISTING"):
            env.pop(key, None)

    session = runpy.run_path(str(Path(__file__).with_name("bench-windows.py")))["Session"]
    with ExitStack() as stack:
        server = session(stack, str(exe))
        def search() -> str:
            opts = dict(cmd="rg -l needle work2", cwd=str(home))
            return output(server.rpc("tools/call", dict(name="run", arguments=opts)))

        source = other / "secret"
        source.write_text("needle")
        assert "secret" in search() and "secret" in search()
        source.write_text("absent")
        assert "secret" not in search()
        source.write_text("needle")
        assert "secret" in search()
        source.rename(other / "renamed")
        assert "renamed" in search() and "secret" not in search()

        repo = home / "repo"
        repo.mkdir()

        def git(*args: str) -> str:
            return subprocess.check_output(
                ["git", "-c", "user.name=Fixture", "-c", "user.email=test@example.invalid",
                 "-c", "commit.gpgsign=false", "-c", "core.hooksPath=NUL", *args],
                cwd=repo, env=env, encoding="utf8", timeout=10).strip()

        def head() -> str:
            args = dict(cmd="git rev-parse HEAD", cwd=str(repo))
            return output(server.rpc("tools/call", dict(name="run", arguments=args))).splitlines()[0]

        git("init", "-q")
        git("commit", "-q", "--allow-empty", "-m", "initial")
        first_head = git("rev-parse", "HEAD")
        assert head() == head() == first_head
        git("commit", "-q", "--allow-empty", "-m", "second")
        assert head() == git("rev-parse", "HEAD") != first_head
        git("update-ref", "HEAD", first_head)
        assert head() == head() == first_head

        # No Git on PATH. Only a safe, complete environment may use the
        # native ref reader. Never print injected values on failure.
        transport = dict(env, PATH="", FASTSH_NATIVE_ONLY="1", GIT_PAGER="cat",
                         GIT_CONFIG_COUNT="1", GIT_CONFIG_KEY_0="http.followRedirects",
                         GIT_CONFIG_VALUE_0="false")

        def isolated_head(settings: dict[str, str]) -> str:
            proc = subprocess.run([exe, "run", "--no-stdin", "--", "git rev-parse HEAD"],
                                  cwd=repo, env=settings, capture_output=True, timeout=10)
            return proc.stdout.decode().strip() if proc.returncode == 0 else ""

        assert isolated_head(transport) == first_head
        assert not isolated_head(dict(transport, GIT_CONFIG_COUNT="2"))
        assert not isolated_head(dict(transport, GIT_CONFIG_KEY_0="core.worktree"))
        assert not isolated_head(dict(transport, GIT_DIR="missing"))
        assert isolated_head(transport) == first_head


with tempfile.TemporaryDirectory() as temp:
    check(Path(temp))
print("Blood CLI, installer, DAG, sessions and root checks passed")
