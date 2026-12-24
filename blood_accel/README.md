# `fastsh_blood` — Native Blood `v0.0.22` Accelerator for `fastsh`

`fastsh_blood.dll` is an optional, zero-Rust-dependency native `cdylib` written in [Blood](https://github.com/anomalyco/blood) (`v0.0.22`) plus a minimal Win32 C shim (`c/win_dirscan.c`). When placed next to `fastsh.exe` (or discovered during local development), `fastsh` loads it dynamically via `LoadLibraryW`/`GetProcAddress` (`src/blood_accel.rs`) and routes pure read-only Git queries and eligible JSON summary queries in-process — eliminating Windows `git.exe` spawns and per-file `lstat` overhead while keeping authoritative `git.exe` and Rust built-ins as automatic fail-closed fallbacks.

If `fastsh_blood.dll` is absent (e.g., on CI runners or ARM64 builds without Blood), `fastsh.exe` falls back cleanly with zero errors.

## Modules

| File | Responsibility |
| --- | --- |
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
blood lint lib.blood index_util.blood status_fast.blood diff_fast.blood rev_fast.blood json_fast.blood win_dirscan.blood lib_tests.blood
blood build fastsh_blood --release --emit cdylib --emit-header fastsh_blood.h -o fastsh_blood.dll
```

Copy `fastsh_blood.dll` alongside `fastsh.exe` (e.g. `target\release\fastsh_blood.dll` or `%LOCALAPPDATA%\fastsh\fastsh_blood.dll`).

## Fail-Closed Guarantees & Kill-Switches

- **Authoritative fallback:** Any unsupported flag, custom `GIT_*` env override, CRLF/smudge filter ambiguity, rename detection, submodule, non-UTF-8/quoted path edge case, or Blood trap (`blood_last_trap_code() != 0`) returns a fallback code and transparently delegates to `git_pool` / `git.exe` (or Rust `jq`).
- **Cache validation:** `BloodGitCache` validates entries against `workspace_cache::DirWatcher` mutation sequences and synchronous `.git/{HEAD,index,config,packed-refs,objects/pack,refs/remotes}` stamps, and evicts immediately before mutating Git subcommands.
- **Runtime kill-switches:**
  - `FASTSH_NO_BLOOD=1` — disable `fastsh_blood.dll` completely (instant fallback to `git_pool` + `git.exe` + Rust `jq`).
  - `FASTSH_NO_GIT_CACHE=1` — disable `BloodGitCache` while keeping fresh in-process Blood execution on every call.
