# AGENTS.md — AI Agent Guide for `fastsh`

Guide for coding agents using `fastsh` MCP or modifying this pure-Blood repository.

---

## 1. Using `fastsh` MCP

Strictly **3 tools** (zero `anyOf`/`oneOf`):

| Tool | Use | Key Parameters & Defaults |
| --- | --- | --- |
| `run` | Single POSIX/bash command | `cmd`, `cwd?`, `timeout_ms?`, `compact?` (`false`), `max_output_bytes?` (`8800` Antigravity/unknown, `16384` Claude/Codex/Cursor) |
| `run_batch` | Parallel (`cmds`) or DAG (`jobs`: `id`, `after`, `after_any`, `reserve_output_bytes`, `$OUT_<id>`, quoted `"$FILE_<id>"`, `fail_fast` skips unstarted non-`after_any` jobs) | Default budget **`8,800 B`** (JSON-escaped wire cap `<= 9,200 B` on Antigravity; `%TEMP%\fastsh-out-*.txt` spill if exceeded) |
| `session` | Background servers, watchers, REPLs | `action` (`start\|read\|write\|kill\|list`), `id?`, `cmd?`, `cwd?`, `input?`, `wait_for?` (regex or `port:<N>`) |

- **Batch independent work in 1 call** (`run_batch` with top-level `cwd` + `cmds`); keep `8,800 B` cap.
- **Prefer zero-spawn built-ins over `python -c` or native PowerShell:** `rg --counts`, `rg -M`, `rg -E cp932`, `rg -N -I`, `fd -H --no-ignore -t f --changed-within`, `find -size -newermt` (incl. `find -exec sh -c '...' _` and `xargs sh -c '...' _` positional wrappers), `sort -V`, `outline --match 'priv fn ' blood_accel/app`, `slice a:1-5,20-40`, `awk`, `jq` (AVX2 fast-path for `length`/`keys | length`/`type`), `sed`, `iconv`, `diff`, `sha256sum`, `compact`, `which`, native read-only Git (`status`, `diff`, `log --oneline`, `ls-files`, `branch --show-current`, `rev-parse` — accelerated even under agent-injected `GIT_CONFIG_*` / `GIT_EDITOR` env), and the direct PowerShell file/env subset (`$env:NAME`, request-local `$env:NAME='...'`, `Write-Output`, `Get-Content` `-Raw`/`-Tail N`/`-LiteralPath`, `Set-Content -NoNewline`, `Add-Content`, `Test-Path -LiteralPath`, `Get-ChildItem -Name`, `Copy-Item`).
- **Two-step `fetch`:** `fetch <url>` (returns full body when it fits; otherwise structural map with 1-hour disk+memory cache + `ETag` `304`), then `--query`, `--section`, `--find`, or `--lines A-B` (`--fresh` bypasses cache).
- **When to use native PowerShell vs `fastsh`:** Run builds/tests (`VAR=1 blood test`), file reads/writes, searches, log tails, and Git through `fastsh` (`run` / `run_batch` / `session`). Reserve native PowerShell strictly for Windows-only `.NET`/`Add-Type`, COM/WMI (`Get-CimInstance`), Registry (`HKCU:`/`HKLM:`), `Get-Process`, or persistent GUI `Start-Process` calls. Scripts outside the native POSIX/PowerShell grammar go to Git Bash before the first command (refused under `--root` or `FASTSH_NATIVE_ONLY=1`).

---

## 2. Source Architecture (Pure Blood `v0.0.30`, Windows `x86_64`, `+crt-static`)

| Path | Responsibility |
| --- | --- |
| `blood_accel/package.blood`, `package.lock` | Blood `v0.0.30` package manifest and locked deps (`cache`, `diff`, `git`, `git.config`, `regex`, `walk`) |
| `blood_accel/win_dirscan.blood` | Bulk Win32 `FindFirstFileExW(FindExInfoBasic | FIND_FIRST_EX_LARGE_FETCH)` & handle-free `GetFileAttributesExW` (`WinMeta`) |
| `blood_accel/index_util.blood`, `status_fast.blood`, `diff_fast.blood`, `rev_fast.blood` | Native Git index (`skipHash=true`), fused worktree status, tree/index/worktree diff (`--stat`/`--name-only`/`--name-status`), `rev-parse`, and `log --oneline` |
| `blood_accel/json_fast.blood`, `wc.blood` | AVX2 `simd<u8, 32>` zero-DOM JSON summaries (`length`, `keys | length`, `type`) and SIMD streaming `wc` |
| `blood_accel/app/main.blood`, `mcp.blood`, `batch.blood`, `graph.blood`, `sessions.blood` | CLI dispatch, stdio JSON-RPC MCP server, parallel DAG `run_batch`, background `session` manager |
| `blood_accel/app/workspace.blood`, `watch.blood` | `Workspace` service: 64 MiB file LRU cache, `FindFirstChangeNotificationW` tree & Git caches, spill handles `@1..@64`, root fence |
| `blood_accel/app/git_native.blood`, `git_profile.blood`, `head_environment.blood` | Native Git dispatch (`MIDX` v1 parser, `branch`, `status`, `diff`, `ls-files`, `rev-parse`, `log`) with agent env allowlist and config validation |
| `blood_accel/app/commands.blood`, `parse.blood`, `program.blood`, `find.blood`, `search*.blood`, `awk_*.blood`, `jq*.blood`, `sed*.blood` | Native shell parser, parallel `WinDirScan` `find`, binary-safe `rg`/`fd`, `awk`, `jq`, `sed`, `outline`, `slice`, `diff`, `sort`, `iconv`, `ps_files` |
| `blood_accel/app/fetch.blood`, `http.blood`, `proxy.blood`, `web_disk.blood`, `websearch.blood` | WinHTTP `fetch` & `websearch`, SSRF pinning, proxy routing, disk cache + ETag revalidation |
| `blood_accel/app/install.blood`, `agents.blood`, `hooks.blood`, `rules.blood`, `update.blood` | 24-agent installer/uninstaller, `PreToolUse` hooks, SHA-256-verified atomic `fastsh update` |
| `blood_accel/app/metrics.blood`, `stats.blood`, `dashboard.blood`, `assets/ui.html` | Privacy-safe `metrics.jsonl`, `fastsh stats`, loopback `fastsh ui` server with CSRF/framing guards |
| `scripts/build-blood.ps1`, `assets/fastsh.ico` | Static CRT Blood + LLVM build with embedded icon, `ui.html`, manifest, and version resource |
| `tests/parity_fixtures.json` | Standalone 55-case POSIX shell parity fixture suite (`scripts/parity-blood.py`) |

---

## 3. Checks & Engineering Invariants

```powershell
Push-Location blood_accel
blood pkg fetch
blood check
blood test
blood lint app index_util.blood status_fast.blood diff_fast.blood rev_fast.blood json_fast.blood win_dirscan.blood lib_tests.blood wc.blood wc_tests.blood
Pop-Location
pwsh -NoProfile -File scripts/build-blood.ps1
pwsh -NoProfile -File scripts/verify-release.ps1 -ExePath target/blood/fastsh.exe -ExpectedArch amd64 -ExpectBlood
```

1. **Keep strictly 3 MCP tools** (`run`, `run_batch`, `session`) with **0** `anyOf`/`oneOf`.
2. **Route all built-in paths through `--root`:** `file_allowed(...)` / `stage_allowed(...)`, and preserve SSRF pinning in `http.blood` / `workspace.blood`.
3. **Invalidate `Workspace.reset()`** on every file-mutating built-in and external fallback.
4. **Never leak Git configuration values** in `doctor`, error messages, or logs; fail closed on unknown `GIT_*` env vars, includes, or unsupported config keys.
5. **Stay 100% pure Blood:** No Rust/Cargo dependencies, no dynamic CRT DLL imports (`+crt-static` verified by `verify-release.ps1`).
