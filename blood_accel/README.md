# Fastsh in Blood 0.0.30

`fastsh` is a pure-Blood standalone Windows `x86_64` executable. Zero Rust, zero Cargo, and zero external accelerator DLLs participate in the build or runtime.

## Building & Testing

From a Windows x64 developer shell with [Blood `v0.0.30`](https://github.com/anomalyco/blood), LLVM (`clang`, `lld-link`, `llvm-rc`), the Windows SDK, MSVC build tools, and PowerShell 7.2+:

```powershell
Push-Location blood_accel
blood pkg fetch
blood check
blood test
blood lint app index_util.blood status_fast.blood diff_fast.blood rev_fast.blood json_fast.blood win_dirscan.blood lib_tests.blood wc.blood wc_tests.blood
Pop-Location

./scripts/build-blood.ps1
$exe = (Resolve-Path target/blood/fastsh.exe).Path
& $exe doctor
& $exe run 'rg -l "priv fn " blood_accel/app | wc -l'

./scripts/verify-release.ps1 -ExePath $exe -ExpectedArch amd64 -ExpectBlood
./scripts/test-git-profile.ps1 -ExePath $exe
python scripts/test-native-dispatch.py $exe
python scripts/test-web-cache.py $exe
python scripts/test-blood.py $exe
python scripts/test-blood-ui.py $exe
python scripts/test-blood-metrics.py $exe
python scripts/parity-blood.py $exe
$env:FASTSH_NATIVE_ONLY = '1'; python scripts/compare-builtins.py --exe $exe
./scripts/test-update-fork.ps1 -ExePath $exe
```

`scripts/build-blood.ps1` compiles Blood LLVM IR with the static CRT (`+crt-static`), embeds `assets/fastsh.ico`, `assets/ui.html`, the Windows `longPathAware` `asInvoker` manifest, and version info, and outputs a single `~4.8 MiB` `target/blood/fastsh.exe`.

## Core Capabilities

- **Native Git acceleration & `WinMeta` config validation (`app/git_native.blood`, `app/git_profile.blood`, `app/head_environment.blood`, `status_fast.blood`, `diff_fast.blood`, `index_util.blood`, `rev_fast.blood`):**
  - Accepts validated remote-auth/transport `GIT_CONFIG_*` pairs and benign read-only agent env vars (`GIT_EDITOR`, `GIT_PAGER`, `GIT_TERMINAL_PROMPT`, `GIT_OPTIONAL_LOCKS`, `GIT_SSH*`, `GIT_ASKPASS`).
  - Executes `ls-files`, `branch --show-current`, `status` (`--porcelain`/`-s`/`-sb`/`-b`/`-uno`/`-uall`/`-z`), `diff` (`--stat`/`--name-only`/`--name-status`/`--cached`/`--staged`/tree-to-tree), `rev-parse` (`HEAD`/`--short`/`--short=N`), and `log -n N --oneline [--first-parent]` in-process, including packed and `multi-pack-index` (`MIDX`) repositories.
  - Backed by `FindFirstChangeNotificationW` + `GetFileAttributesExW` (`WinMeta`) config-validated caching (`70/70` `test-git-profile.ps1` pass across 7 config states). Unsupported options, includes, and active worktree/output-affecting config overrides fail closed to `git.exe`.
- **Parallel `WinDirScan` traversal & built-ins (`win_dirscan.blood`, `app/find.blood`, `app/search*.blood`, `app/jq*.blood`, `json_fast.blood`, `wc.blood`):**
  - Bulk Win32 `FindFirstFileExW(FindExInfoBasic | FIND_FIRST_EX_LARGE_FETCH)` directory statting, parallel BFS frontier `find` via `std.tasks.par_map`, watcher-backed `find`/`rg` tree caching, 8 KiB binary/non-UTF-8 detection, leading-literal regex prefiltering, `FASTSH_FALLBACK_ENCODING`, AVX2 `simd<u8, 32>` `jq` summaries, and SIMD streaming `wc`.
- **MCP server, DAG `run_batch`, `session`, `fetch`/`websearch`, `install`/`uninstall`/`hook`, `stats`, `ui`, `update` (`app/`):**
  - Strictly 3 MCP tools (`run`, `run_batch`, `session`) with zero `anyOf`/`oneOf`, spill handles (`@1..@64`), 24-agent installer, WinHTTP `fetch` with SSRF guard + proxy routing + disk cache + ETag revalidation, loopback `fastsh ui` dashboard (`assets/ui.html`), and SHA-256-verified atomic `fastsh update`.

## Runtime Environment Flags

- `FASTSH_NO_CACHE=1` — disable file, search tree, and Git caches.
- `FASTSH_NO_GIT_CACHE=1` — bypass Git result caching while keeping fresh in-process native Git execution.
- `FASTSH_NATIVE_ONLY=1` — disable Git Bash fallback (fail closed with exit `126` on unsupported scripts).
- `FASTSH_ROOT=<dir>` — restrict built-in file access and `cwd` to a directory fence.
- `FASTSH_NO_METRICS=1` / `FASTSH_METRICS_PATH=<file>` — disable or redirect `metrics.jsonl` recording.
- `FASTSH_FALLBACK_ENCODING=<enc>` — optional fallback code page for non-UTF-8 search files (`cp932`, `gbk`, `utf-16le`, `windows-1252`, etc.).
