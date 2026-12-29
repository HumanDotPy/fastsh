# Fastsh in Blood 0.0.25

## Standalone executable

From a Windows x64 developer shell with Blood 0.0.25, LLVM, the Windows SDK, MSVC build tools and PowerShell 7.2 or later, run

```powershell
Push-Location blood_accel
blood pkg fetch
blood check
blood test
Pop-Location
./scripts/build-blood.ps1
$exe = (Resolve-Path target/blood/fastsh.exe).Path
& $exe doctor
& $exe run 'rg -l "pub fn " src | wc -l'
./scripts/verify-release.ps1 -ExePath $exe -ExpectedArch amd64
python scripts/test-blood.py $exe
python scripts/test-native-dispatch.py $exe
python scripts/parity-blood.py $exe
```

For a side-by-side build use `./scripts/build-blood.ps1 -OutputDirectory target/blood-head`. The output path is relative to the repository root. Set `FASTSH_NATIVE_ONLY=1` and run `python scripts/compare-builtins.py --baseline target/base.exe --exe target/blood-head/fastsh.exe` with a Rust 3.2.0 reference. This checks 66 command examples and 144 additional cases covering date formats, predicates, temporary paths, recursive removal, echo escapes, unified diffs, grouped find expressions, parallel xargs output, byte delimiters, sorting, AWK aggregation, jq projections, fixed-point sequences, printf diagnostics, environment isolation, directory listings and pipeline status.

The native Git dispatch path accepts validated remote-auth/transport `GIT_CONFIG_*` pairs and benign read-only agent variables (`GIT_EDITOR`, `GIT_PAGER`, `GIT_TERMINAL_PROMPT`, `GIT_OPTIONAL_LOCKS`, `GIT_SSH*`, `GIT_ASKPASS`). Standalone queries execute `ls-files`, `branch --show-current`, `status` (`--porcelain`/`-s`/`-sb`/`-b`/`-uno`/`-uall`/`-z`), `diff` (`--stat`/`--name-only`/`--name-status`/`--cached`/`--staged`/tree-to-tree), `rev-parse` (`HEAD`/`--short`/`--short=N`), and `log -n N --oneline [--first-parent]` in-process, including packed and `multi-pack-index` (`MIDX`) repositories, backed by `FindFirstChangeNotificationW` + `GetFileAttributesExW` (`WinMeta`) config-validated caching (`FASTSH_NO_GIT_CACHE=1` bypasses the cache while keeping native execution). Unsupported options, includes, and active worktree/output-affecting config overrides fail closed to Git. The dispatch and profile tests compare live responses with Git across seven configuration states (`70/70` pass) and verify isolated `PATH` native execution.

Direct commands accept a limited PowerShell subset including `$env:NAME`, request-local assignments, `Write-Output`, `Get-Content`, `Test-Path`, `Get-ChildItem -Name`, `Set-Content`, `Add-Content` and file-only `Copy-Item`. Prefer `-LiteralPath` for bracketed names. This parser does not implement general PowerShell pipelines or scripts.

For `find -exec` and `xargs`, simple positional wrappers such as `sh -c 'echo "$1"' _` and `sh -c 'cat "$@"' _` pass arguments directly to native commands. Other shell bodies can still require an external program. The [benchmark notes](../docs/blood-benchmarks.md) describe the comparison.

The build links the Blood compiler's LLVM output with the static CRT, icon and manifest. The executable runs without Cargo, a Rust host or an accelerator DLL. Git for Windows supplies Git and Bash for commands outside the native grammar. Set `FASTSH_NATIVE_ONLY=1` to disable Bash fallback. Set `FASTSH_NO_CACHE=1` to bypass the file and search caches.

Dependent jobs receive their output and file variables through a per-job environment. Sessions can launch a program directly or run a Blood worker for simple interactive command lists. The worker writes each response before the next read. More complex interactive scripts still need Bash.

### Local statistics

Use `fastsh stats --json --window all` to read measured totals, per-client/per-project/per-operation breakdowns, activity charts, alerts, and recent events from the v1 ledger (verified against the Rust host by `scripts/test-blood-metrics.py`), or launch `fastsh ui` to serve the embedded dashboard (`scripts/test-blood-ui.py`). Windows local dates are accepted with `--from` and `--to`. The default location is `%LOCALAPPDATA%\fastsh\metrics.jsonl`. Override it with `FASTSH_METRICS_PATH` or disable recording with `FASTSH_NO_METRICS=1`. Fenced execution skips recording. Blood uses opaque project identifiers and writes only allowlisted operation names.

The [application](app/) implements CLI dispatch, stdio MCP, job dependencies, session I/O, agent configuration and a bounded workspace cache. The file cache validates metadata. Recursive searches and Git HEAD lookups share up to eight directory watches. Each watch closes on invalidation, eviction or shutdown. The [integration test](../scripts/test-blood.py) runs in a disposable profile.

The interpreter for arithmetic, variables, functions and loops has no file or process capabilities. Unsupported scripts can fall back without having applied external side effects. File operations and command pipelines use a separate command planner. Capped MCP output includes a preview and, when space permits outside fenced mode, a temporary file with a read handle. The last 64 handles are available to `cat`, `slice` and search in the same process.

The fixture runner parses the original Rust test cases directly. By default it disables Bash fallback and fails on any unhandled command. CI runs all 55 cases in that mode through both the standalone Python runner and the Rust harness. Use `--group files` to isolate the 17 filesystem fixtures. Some fixtures explicitly invoke other programs such as Windows cmd.exe.

### Web requests

`fetch` uses WinHTTP, validates resolved addresses, checks redirects individually, routes configured HTTP proxies, persists cacheable responses to disk, and revalidates ETags (`scripts/test-web-cache.py`). Use `--fresh` to refresh a page or `-o` for binary downloads.

`websearch` reads provider settings from the environment. The integration test uses a local SearXNG fixture and checks that linked pages cannot trigger loopback requests. Live keyed search providers are unverified.

### Compatibility & Rust reference host

The standalone Blood `v0.0.25` executable is now promoted to `main` for Windows `x86_64`. The Rust host (`src/`, `Cargo.toml`) remains in the repository to build Windows `ARM64` releases (until Blood ships a native Windows ARM64 toolchain) and to power automated cross-engine parity verification (`scripts/compare-builtins.py`, `scripts/test-blood-metrics.py`, `cargo test --locked shell::parity_tests`). Scripts outside the native POSIX/PowerShell grammar continue falling back cleanly to Git Bash unless `FASTSH_NATIVE_ONLY=1` is set.

To compare two executables, pass the reference path as `--baseline` and the Blood path as `--exe` to `scripts/compare-builtins.py` and `scripts/bench-windows.py`. Add `--wc` to the benchmark for the streaming count workload. The shell parity harness reads `FASTSH_PARITY_EXE` when running `cargo test --locked shell::parity_tests`. To run those fixtures without Cargo, use `python scripts/parity-blood.py $exe`. It fails for every case requiring Bash unless you explicitly pass `--allow-bash`.

## Optional DLL for the Rust host

`fastsh_blood.dll` is an optional, zero-Rust-dependency native `cdylib` written in [Blood](https://github.com/anomalyco/blood) (`v0.0.25`). When placed next to `fastsh.exe` (or discovered during local development), `fastsh` loads it dynamically via `LoadLibraryW`/`GetProcAddress` (`src/blood_accel.rs`) and routes eligible Git queries, JSON summaries and streaming word counts in-process — eliminating Windows `git.exe` spawns and per-file `lstat` overhead while keeping authoritative `git.exe` and Rust built-ins as automatic fail-closed fallbacks.

If `fastsh_blood.dll` is absent (e.g., on CI runners or ARM64 builds without Blood), `fastsh.exe` falls back cleanly with zero errors.

## Modules

| File | Responsibility |
| --- | --- |
| `wc.blood` & `wc_tests.blood` | Streaming SIMD word starts, newline counts, UTF-8 character counts and tab-expanded line widths. |
| `win_dirscan.blood` | Bulk Win32 `FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH)` directory statting — 1 kernel call per directory instead of `N` `lstat` calls. |
| `index_util.blood` | Git index reader with `index.skipHash = true` (`feature.manyFiles = true`) support, `.gitconfig` / `.gitattributes` parity guards, and `git ls-files` (including subdir prefix stripping). |
| `status_fast.blood` | Fused sorted index + bulk-dirscan worktree walk, Blood `walk.Ignore` `.gitignore` matching, `O(1)` `TREE` cache-tree diff, and branch upstream ahead/behind header. |
| `diff_fast.blood` | Tree-to-tree, `--cached`/`--staged`, and tracked-directory worktree diffs (`--name-only`, `--name-status`, exact 80-column Git `diff.c::show_stats` `--stat`, and clean `git diff`). |
| `rev_fast.blood` | In-process `git rev-parse` (with prefix uniqueness verification) and `git log -n N --oneline [--first-parent]`. |
| `json_fast.blood` | AVX2 `simd<u8, 32>` zero-DOM streaming RFC 8259 JSON evaluator for `length`, `keys | length`, `keys_unsorted | length`, and `type`. |
| `lib.blood` & `fastsh_blood.h` | Stable C ABI exports (`ABI = 30002`, `fastsh_blood_*`) with `provide { std.sys.Host, WinDirScan }` effect handling and typed error propagation. |
| `lib_tests.blood` | Native Blood unit tests (`blood test`). |

## Building, Testing & Linting (Blood `v0.0.25`)

Ensure `blood` and LLVM (`clang`, `lld-link`) are on `PATH`, then run inside `blood_accel/`:

```powershell
blood pkg fetch
blood check
blood test
blood lint lib.blood index_util.blood status_fast.blood diff_fast.blood rev_fast.blood json_fast.blood win_dirscan.blood lib_tests.blood wc.blood wc_tests.blood
blood build fastsh_blood --release --emit cdylib --emit-header fastsh_blood.h -o fastsh_blood.dll
```

Copy `fastsh_blood.dll` alongside `fastsh.exe` (e.g. `target\release\fastsh_blood.dll` or `%LOCALAPPDATA%\fastsh\fastsh_blood.dll`).

## Comparing streaming counts

The optional `fastsh_blood_wc` symbol extends ABI 30002. The host retains file access, cache lookup, cancellation and formatting. Each call borrows one input chunk. Flags 1, 2 and 4 select words, characters and maximum line width. The previous word bit and column carry across calls. The return value gives bytes consumed, leaving up to three bytes for the host's UTF-8 carry buffer. Older DLLs and trapped calls use the Rust counter.

From the repository root, compare two release builds with the same inputs. The harness checks output equality for each trial across 4 MiB ASCII, mixed UTF-8 and binary files. Warm trials reuse MCP sessions and fresh trials launch the CLI.

```powershell
python scripts/bench-windows.py --wc --baseline target/base.exe --csv target/wc.csv
```

On the Windows x64 development host, both builds produced matching output for all 12 workloads. These are median milliseconds for `wc -lwmcL` compared with commit `3134095`, with 60 warm trials and 11 fresh trials per build. Each trial includes file reads and transport.

| Input | Warm baseline | Warm Blood | Fresh baseline | Fresh Blood |
| --- | ---: | ---: | ---: | ---: |
| ASCII | 11.816 | 3.327 | 28.202 | 21.108 |
| Mixed UTF-8 | 13.487 | 3.464 | 29.714 | 20.376 |
| Binary | 31.108 | 3.487 | 47.802 | 21.261 |

Process startup reduces the relative benefit for fresh calls. For ASCII `wc -L`, the median fell from 22.80 to 20.41 ms while the fresh p95 rose from 25.11 to 27.25 ms. Line-only reads still use the existing cache and newline scanner. Reads below 1 KiB stay on the host.

## Fail-Closed Guarantees & Kill-Switches

- **Authoritative fallback:** Any unsupported flag, custom `GIT_*` env override, CRLF/smudge filter ambiguity, rename detection, submodule, non-UTF-8/quoted path edge case, or Blood trap (`blood_last_trap_code() != 0`) returns a fallback code and transparently delegates to `git_pool` / `git.exe` (or Rust `jq`).
- **Cache validation:** `BloodGitCache` validates entries against `workspace_cache::DirWatcher` mutation sequences and synchronous `.git/{HEAD,index,config,packed-refs,objects/pack,refs/remotes}` stamps, and evicts immediately before mutating Git subcommands.
- **Runtime kill-switches:**
  - `FASTSH_NO_BLOOD=1` — disable `fastsh_blood.dll` completely (instant fallback to `git_pool` + `git.exe` + Rust `jq`).
  - `FASTSH_NO_GIT_CACHE=1` — disable `BloodGitCache` while keeping fresh in-process Blood execution on every call.
