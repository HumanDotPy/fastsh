#!/usr/bin/env python3
"""Standalone loopback integration tests for Fastsh web disk cache parity."""

from __future__ import annotations

import os
import subprocess
import sys
import tempfile
import threading
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import TracebackType
from typing import Callable, Optional, cast


@dataclass
class Hit:
    target: str
    headers: dict[str, str]


@dataclass
class Resp:
    status: int = 200
    body: str = ""
    headers: list[tuple[str, str]] = field(default_factory=list)


def reply(status: int, body: str, *headers: tuple[str, str]) -> Resp:
    hs: list[tuple[str, str]] = []
    if status != 304:
        hs.append(("Content-Type", "text/plain; charset=utf-8"))
    hs.extend(headers)
    return Resp(status, body, hs)


def sequence(responses: list[Resp]) -> Callable[[Hit], Resp]:
    state: list[int] = [0]

    def respond(hit: Hit) -> Resp:
        idx = state[0]
        state[0] += 1
        return responses[idx] if idx < len(responses) else responses[-1]

    return respond


class _Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, format: str, *args: object) -> None:
        pass

    def do_GET(self) -> None:
        app = cast(TestServer, getattr(self.server, "app"))
        headers = {k.lower(): v for k, v in self.headers.items()}
        resp = app.answer(Hit(self.path, headers))
        body = resp.body.encode("utf-8")
        try:
            self.send_response(resp.status)
            for key, value in resp.headers:
                self.send_header(key, value)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if resp.status != 304 and body:
                self.wfile.write(body)
        except OSError:
            pass


class TestServer:
    def __init__(self, responder: Callable[[Hit], Resp]) -> None:
        self.responder = responder
        self.requests: list[Hit] = []
        self._lock = threading.Lock()
        self._httpd = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        setattr(self._httpd, "app", self)
        self.port = int(self._httpd.server_address[1])
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def answer(self, hit: Hit) -> Resp:
        with self._lock:
            self.requests.append(hit)
            return self.responder(hit)

    def __enter__(self) -> TestServer:
        self._thread.start()
        return self

    def __exit__(
        self,
        exc_type: Optional[type[BaseException]],
        exc: Optional[BaseException],
        tb: Optional[TracebackType],
    ) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()
        self._thread.join(timeout=2)


def make_env(root: Path, name: str, proxy_url: str) -> dict[str, str]:
    env = os.environ.copy()
    for key in list(env):
        if key.upper() in {
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "FASTSH_NO_CACHE",
            "FASTSH_SSRF_ALLOW_CIDRS",
        }:
            del env[key]
    local = root / name / "localappdata"
    temp = root / name / "temp"
    local.mkdir(parents=True, exist_ok=True)
    temp.mkdir(parents=True, exist_ok=True)
    env["LOCALAPPDATA"] = str(local)
    env["TEMP"] = str(temp)
    env["TMP"] = str(temp)
    env["TMPDIR"] = str(temp)
    env["HTTP_PROXY"] = proxy_url
    env["HTTPS_PROXY"] = proxy_url
    env["ALL_PROXY"] = proxy_url
    env["NO_PROXY"] = "127.0.0.1,localhost"
    return env


def proxy_env(env: dict[str, str], proxy_url: str, no_proxy: str) -> dict[str, str]:
    out = env.copy()
    out["HTTP_PROXY"] = proxy_url
    out["HTTPS_PROXY"] = proxy_url
    out["ALL_PROXY"] = proxy_url
    out["NO_PROXY"] = no_proxy
    return out


def fetch(
    exe: Path, url: str, env: dict[str, str], fresh: bool = False
) -> subprocess.CompletedProcess[str]:
    args = [
        str(exe),
        "run",
        "--no-stdin",
        f"fetch {url}" + (" --fresh" if fresh else ""),
    ]
    return subprocess.run(
        args,
        env=env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=20,
        check=False,
    )


def expect(proc: subprocess.CompletedProcess[str], body: str, label: str) -> None:
    if proc.returncode != 0 or body not in proc.stdout:
        raise AssertionError(
            f"{label}: rc={proc.returncode} stdout={proc.stdout!r} stderr={proc.stderr!r}"
        )


def header(hit: Hit, name: str) -> str:
    return hit.headers.get(name.lower(), "")


def test_restart_and_fresh(exe: Path, env: dict[str, str]) -> None:
    with TestServer(
        sequence(
            [
                reply(200, "restart-v1", ("ETag", '"a1"')),
                reply(200, "fresh-v2", ("ETag", '"a2"')),
            ]
        )
    ) as srv:
        url = srv.url + "/restart"
        expect(fetch(exe, url, env), "restart-v1", "cold fetch")
        assert len(srv.requests) == 1, f"cold hits={len(srv.requests)}"
        assert header(srv.requests[0], "if-none-match") == "", "cold sent validator"
        expect(fetch(exe, url, env), "restart-v1", "warm fetch")
        assert len(srv.requests) == 1, "fresh process did not reuse disk cache"
        expect(fetch(exe, url, env, fresh=True), "fresh-v2", "--fresh fetch")
        assert len(srv.requests) == 2, "--fresh did not hit network"
        assert header(srv.requests[1], "if-none-match") == "", "--fresh sent validator"
        expect(fetch(exe, url, env), "fresh-v2", "post-fresh fetch")
        assert len(srv.requests) == 2, "--fresh did not write cache"


def test_revalidate_304_then_200(exe: Path, env: dict[str, str]) -> None:
    with TestServer(
        sequence(
            [
                reply(200, "reval-v1", ("ETag", '"r1"'), ("Cache-Control", "no-cache")),
                reply(
                    304,
                    "",
                    ("Location", "/wrong-after-304"),
                    ("ETag", '"r2"'),
                    ("Cache-Control", "no-cache"),
                ),
                reply(200, "reval-v2", ("ETag", '"r3"')),
            ]
        )
    ) as srv:
        url = srv.url + "/reval"
        expect(fetch(exe, url, env), "reval-v1", "initial no-cache")
        expect(fetch(exe, url, env), "reval-v1", "304 cached response")
        assert len(srv.requests) == 2, f"304 hits={len(srv.requests)}"
        assert srv.requests[1].target == "/reval", "304 followed Location"
        assert header(srv.requests[1], "if-none-match") == '"r1"', "wrong initial validator"
        expect(fetch(exe, url, env), "reval-v2", "200 update")
        assert len(srv.requests) == 3, f"200 hits={len(srv.requests)}"
        assert header(srv.requests[2], "if-none-match") == '"r2"', "304 ETag not saved"
        expect(fetch(exe, url, env), "reval-v2", "post-update cache")
        assert len(srv.requests) == 3, "200 update not cached"


def test_no_store(exe: Path, env: dict[str, str]) -> None:
    with TestServer(
        sequence(
            [
                reply(200, "secret-v1", ("ETag", '"s1"'), ("Cache-Control", "no-store")),
                reply(200, "secret-v2", ("ETag", '"s2"'), ("Cache-Control", "no-store")),
            ]
        )
    ) as srv:
        url = srv.url + "/nostore"
        expect(fetch(exe, url, env), "secret-v1", "no-store initial")
        expect(fetch(exe, url, env), "secret-v2", "no-store restart")
        assert len(srv.requests) == 2, "no-store response was cached"
        assert header(srv.requests[1], "if-none-match") == "", "no-store sent validator"


def test_fastsh_no_cache(exe: Path, env: dict[str, str]) -> None:
    with TestServer(
        sequence(
            [
                reply(200, "nocache-v1", ("ETag", '"c1"')),
                reply(200, "nocache-v2", ("ETag", '"c2"')),
            ]
        )
    ) as srv:
        url = srv.url + "/nocache"
        expect(fetch(exe, url, env), "nocache-v1", "warm fetch")
        disabled = env.copy()
        disabled["FASTSH_NO_CACHE"] = "1"
        expect(fetch(exe, url, disabled), "nocache-v2", "FASTSH_NO_CACHE fetch")
        assert len(srv.requests) == 2, "FASTSH_NO_CACHE read cache"
        assert header(srv.requests[1], "if-none-match") == "", "FASTSH_NO_CACHE sent validator"
        expect(fetch(exe, url, env), "nocache-v1", "normal after FASTSH_NO_CACHE")
        assert len(srv.requests) == 2, "FASTSH_NO_CACHE wrote cache"


def test_proxy_absolute_invalid(exe: Path, env: dict[str, str]) -> None:
    target = "http://proxy-only.invalid/proxy-path"
    with TestServer(lambda hit: reply(200, "proxy-body")) as proxy:
        penv = proxy_env(env, proxy.url, "")
        expect(fetch(exe, target, penv), "proxy-body", "proxy .invalid fetch")
        assert len(proxy.requests) == 1, f"proxy hits={len(proxy.requests)}"
        assert proxy.requests[0].target == target, (
            f"proxy did not receive absolute URI: {proxy.requests[0].target!r}"
        )


def test_no_proxy_bypass(exe: Path, env: dict[str, str]) -> None:
    with TestServer(lambda hit: reply(200, "direct-body")) as target:
        url = target.url + "/direct"
        denv = proxy_env(env, env["HTTP_PROXY"], "127.0.0.1")
        expect(fetch(exe, url, denv), "direct-body", "NO_PROXY direct fetch")
        assert len(target.requests) == 1, "NO_PROXY request did not hit target"
        assert target.requests[0].target == "/direct", "NO_PROXY request was rewritten"


def test_blocked_literal_not_proxied(exe: Path, env: dict[str, str]) -> None:
    with TestServer(lambda hit: reply(200, "should-not-reach")) as target:
        url = f"http://[::ffff:127.0.0.1]:{target.port}/secret"
        benv = proxy_env(env, env["HTTP_PROXY"], "")
        proc = fetch(exe, url, benv)
        text = (proc.stdout + proc.stderr).lower()
        assert proc.returncode != 0, f"blocked literal succeeded: {proc.stdout!r}"
        assert "blocked" in text, f"missing blocked diagnostic: {text!r}"
        assert len(target.requests) == 0, f"blocked literal reached target: {target.requests!r}"


def test_redirect_validator_initial_hop(exe: Path, env: dict[str, str]) -> None:
    with TestServer(
        sequence(
            [
                reply(200, "redir-old", ("ETag", '"d1"'), ("Cache-Control", "no-cache")),
                reply(302, "", ("Location", "/next")),
                reply(200, "redir-new", ("ETag", '"d2"')),
            ]
        )
    ) as srv:
        url = srv.url + "/start"
        expect(fetch(exe, url, env), "redir-old", "redirect initial")
        expect(fetch(exe, url, env), "redir-new", "redirect revalidation")
        assert len(srv.requests) == 3, [h.target for h in srv.requests]
        assert srv.requests[1].target == "/start", "revalidation skipped initial URL"
        assert header(srv.requests[1], "if-none-match") == '"d1"', "initial validator missing"
        assert srv.requests[2].target == "/next", "redirect target not fetched"
        assert header(srv.requests[2], "if-none-match") == "", "validator leaked to redirect hop"


def test_weak_etag_age_stale(exe: Path, env: dict[str, str]) -> None:
    stale = (("Cache-Control", "max-age=60"), ("Age", "120"))
    with TestServer(
        sequence(
            [
                reply(200, "weak-v1", ("ETag", 'W/"w1"'), *stale),
                reply(304, "", ("ETag", 'W/"w2"'), *stale),
                reply(200, "weak-v2", ("ETag", 'W/"w3"'), ("Cache-Control", "max-age=60")),
            ]
        )
    ) as srv:
        url = srv.url + "/weak"
        expect(fetch(exe, url, env), "weak-v1", "weak etag initial")
        expect(fetch(exe, url, env), "weak-v1", "weak etag 304")
        assert len(srv.requests) == 2, f"stale Age fetch hits={len(srv.requests)}"
        assert header(srv.requests[1], "if-none-match") == 'W/"w1"', "weak ETag not sent"
        expect(fetch(exe, url, env), "weak-v2", "weak etag update")
        assert len(srv.requests) == 3, "304 stale metadata not revalidated"
        assert header(srv.requests[2], "if-none-match") == 'W/"w2"', "304 weak ETag lost"


def test_oversized_header_no_store(exe: Path, env: dict[str, str]) -> None:
    pad = "x" * 9000
    with TestServer(
        sequence(
            [
                reply(
                    200,
                    "big-v1",
                    ("X-Padding", pad),
                    ("Cache-Control", "no-store"),
                    ("ETag", '"b1"'),
                ),
                reply(200, "big-v2", ("ETag", '"b2"')),
            ]
        )
    ) as srv:
        url = srv.url + "/bigheader"
        expect(fetch(exe, url, env), "big-v1", "oversized header initial")
        expect(fetch(exe, url, env), "big-v2", "oversized header restart")
        assert len(srv.requests) == 2, "no-store hidden after oversized header was cached"
        assert header(srv.requests[1], "if-none-match") == "", "no-store sent validator"


TESTS: list[tuple[str, Callable[[Path, dict[str, str]], None]]] = [
    ("restart_and_fresh", test_restart_and_fresh),
    ("revalidate_304_then_200", test_revalidate_304_then_200),
    ("no_store", test_no_store),
    ("fastsh_no_cache", test_fastsh_no_cache),
    ("proxy_absolute_invalid", test_proxy_absolute_invalid),
    ("no_proxy_bypass", test_no_proxy_bypass),
    ("blocked_literal_not_proxied", test_blocked_literal_not_proxied),
    ("redirect_validator_initial_hop", test_redirect_validator_initial_hop),
    ("weak_etag_age_stale", test_weak_etag_age_stale),
    ("oversized_header_no_store", test_oversized_header_no_store),
]


def main() -> int:
    if len(sys.argv) != 2:
        print(f"usage: {Path(sys.argv[0]).name} <fastsh-exe>", file=sys.stderr)
        return 2
    exe = Path(sys.argv[1])
    if not exe.is_file():
        print(f"not found: {exe}", file=sys.stderr)
        return 2
    with (
        tempfile.TemporaryDirectory(prefix="fastsh-web-cache-") as td,
        TestServer(lambda hit: reply(502, "unexpected proxy")) as sink,
    ):
        root = Path(td)
        for name, test in TESTS:
            env = make_env(root, name, sink.url)
            test(exe, env)
            assert len(sink.requests) == 0, (
                f"{name}: unexpected proxy traffic {[h.target for h in sink.requests]!r}"
            )
    print(f"ok: {len(TESTS)} web-cache tests")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
