# `fastsh_blood` — Native Blood `v0.0.22` Accelerator for `fastsh`

`fastsh_blood.dll` is an optional, zero-Rust-dependency native `cdylib` written in [Blood](https://github.com/anomalyco/blood) (`v0.0.22`) plus a minimal Win32 C shim (`c/win_dirscan.c`). When placed next to `fastsh.exe` (or discovered during local development), `fastsh` loads it dynamically via `LoadLibraryW`/`GetProcAddress` (`src/blood_accel.rs`) and routes eligible Git queries, JSON summaries and streaming word counts in-process — eliminating Windows `git.exe` spawns and per-file `lstat` overhead while keeping authoritative `git.exe` and Rust built-ins as automatic fail-closed fallbacks.

If `fastsh_blood.dll` is absent (e.g., on CI runners or ARM64 builds without Blood), `fastsh.exe` falls back cleanly with zero errors.

## Modules

| File | Responsibility |
| --- | --- |
| `wc.blood` & `wc_tests.blood` | Streaming SIMD word starts, newline counts, UTF-8 character counts and tab-expanded line widths. |
| `c/win_dirscan.c` & `win_dirscan.blood` | Bulk Win32 `FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH)` directory statting — 1 kernel call per directory instead of `N` `lstat` calls. |
| `index_util.blood` | Git index reader with `index.skipHash = true` (`feature.manyFiles = true`) support, `.gitconfig` / `.gitattributes` parity guards, and `git ls-files` (including subdir prefix stripping). |
| `status_fast.blood` | Fused sorted index + bulk-dirscan worktree walk, Blood `walk.Ignore` `.gitignore` matching, `O(1)` `TREE` cache-tree diff, and branch upstream ahead/behind header. |
| `diff_fast.blood` | Tree-to-tree, `--cached`/`--staged`, and tracked-directory worktree diffs (`--name-only`, `--name-status`, exact 80-column Git `diff.c::show_stats` `--stat`, and clean `git diff`). |
| `rev_fast.blood` | In-process `git rev-parse` (with prefix uniqueness verification) and `git log -n N --oneline [--first-parent]`. |
| `json_fast.blood` | AVX2 `simd<u8, 32>` zero-DOM streaming RFC 8259 JSON evaluator for `length`, `keys | length`, `keys_unsorted | length`, and `type`. |
| `lib.blood` & `fastsh_blood.h` | Stable C ABI exports (`ABI = 30002`, `fastsh_blood_*`) with `provide { std.sys.Host, WinDirScan }` effect handling and typed error propagation. |
| `lib_tests.blood` | Native Blood unit tests (`blood test`). |

## Building, Testing & Linting (Blood `v0.0.22`)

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
