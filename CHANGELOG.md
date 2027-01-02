# Changelog

All notable changes to the Windows Blood-accelerated `HumanDotPy/fastsh` edition are documented here.

## [4.0.1] - 2027-01-01

- Updated the standalone Windows executable and locked packages to Blood 0.0.30.
- Reuse compiled regular expression scratch space and stream file checksums through a shared buffer.
- Copy only the requested prefix or suffix on cached reads. Move rendered output through the cap and write JSON strings into the response buffer.
- Added coverage for UTF-8 boundaries, multiline JSON, cache invalidation and multiple file hashes. The CLI, MCP handshake and PE metadata share a version.

## [4.0.0] - 2026-12-29 — 100% Pure Blood `v0.0.26` (Rust & Cargo Removed)

### Changed — Complete Rust & Cargo Removal + Blood `v0.0.26` Upgrade
- **Upgraded toolchain and locked packages to Blood `v0.0.26`** (`blood_accel/package.blood`, `blood_accel/package.lock`, `diff`, `git`, `git.config`, `regex`, `walk`).
- **Removed Rust, Cargo, and the C-ABI DLL bridge completely:** Deleted `src/`, `Cargo.toml`, `Cargo.lock`, `build.rs`, `rust-toolchain.toml`, `.cargo/`, `blood_accel/lib.blood`, and `blood_accel/fastsh_blood.h`. Moved the embedded dashboard template to `assets/ui.html` and extracted the 55 shell parity fixtures to `tests/parity_fixtures.json`.
- **Pure-Blood CI & Release pipelines (`.github/workflows/ci.yml`, `.github/workflows/release.yml`):** Removed `dtolnay/rust-toolchain`, Cargo builds/tests/clippy, and `fastsh_blood.dll` packaging; CI and releases now run exclusively on SHA-256-verified Blood `v0.0.26` and publish the single static `fastsh-windows-x86_64.exe` (`+crt-static`, `~4.8 MiB`) with `SHA256SUMS.txt` and `THIRD_PARTY_LICENSES.txt`.
- **Decoupled verification, benchmark, and updater scripts:** Updated `verify-release.ps1`, `parity-blood.py`, `compare-builtins.py`, `test-blood-metrics.py`, `bench-windows.py`, `update-fork.ps1`, `test-update-fork.ps1`, and `blood_accel/app/update.blood` to operate standalone against `blood_accel/package.blood` and `fastsh-windows-x86_64.exe` with zero Rust dependency.

### Added & Optimized — Standalone Blood Executable (`blood_accel/app/`)
- **Promoted `blood-port` to `main`:** Single static `~4.8 MiB` Windows `x86_64` Blood `v0.0.25` executable (`+crt-static`, zero Rust runtime, zero DLLs), with the Rust host retained for Windows `ARM64` builds and cross-engine CI parity.
- **Faster than Rust `v3.2.0` (+ Blood DLL) on both cold and warm MCP totals across 22 workloads:**
  - Clean env: **234.10 ms vs 320.77 ms** first-call total (**1.37× faster cold**) and **17.22 ms vs 30.09 ms** warm total (**1.75× faster warm**; **81.3×** faster warm / **12.5×** faster cold than prior `blood-port` `5227e08`).
  - 10-entry agent-injected env (`GIT_EDITOR=false`, `GIT_PAGER=cat`, `GIT_TERMINAL_PROMPT=0`, `GIT_CONFIG_COUNT=10`): **230.07 ms vs 300.77 ms** first-call total and **16.94 ms vs 28.09 ms** warm total.
- **Full native Git dispatch, `MIDX` v1 packs, & `WinMeta`-validated Git cache (`git_native.blood`, `git_profile.blood`, `head_environment.blood`, `workspace.blood`, `watch.blood`):**
  - Added `multi-pack-index` (`MIDX`) v1 `OIDF` + `PNAM` object counting alongside uncovered `.idx` packs for `git rev-parse --short HEAD` and `git log -n N --oneline`.
  - Wired `git branch --show-current`, `git status -b/-sb/-uno/-uall/-z`, `git diff --stat/--staged/<rev1> <rev2>`, and clean `git diff` into native dispatch.
  - Tolerated benign read-only agent env vars (`GIT_EDITOR`, `GIT_TERMINAL_PROMPT`, `GIT_OPTIONAL_LOCKS`, `GIT_SSH`, `GIT_SSH_COMMAND`, `GIT_ASKPASS`) alongside validated remote-auth/transport `GIT_CONFIG_*` entries.
  - Added watcher-backed `GitCacheEntry` (up to 32 entries, honoring `FASTSH_NO_GIT_CACHE=1`) validated on every hit via `FindFirstChangeNotificationW` + `GetFileAttributesExW` (`WinMeta`) stamps and cached global/XDG/system/repo/worktree/include config validation (`70/70` `test-git-profile.ps1` pass).
- **Parallel `WinDirScan` filesystem traversal & search/JSON acceleration (`win_dirscan.blood`, `find.blood`, `search.blood`, `search_lines.blood`, `search_walk.blood`, `outline.blood`, `jq.blood`, `parse.blood`, `program.blood`):**
  - Switched `find`, `rg`/`fd`, and `outline` directory walks to bulk `FindFirstFileExW(FindExInfoBasic | FIND_FIRST_EX_LARGE_FETCH)` (`Workspace.scan_dir`), added parallel BFS frontier expansion (`std.tasks.par_map`) + watcher-backed tree caching + `*.ext` suffix fast-path to `find` (`ThothTerminal find native -name "*.rs"` `201 ms → 48.97 ms` cold, `0.35 ms` warm).
  - Fixed POSIX double-quote backslash handling (preserving `\s`, `\w`, etc.) and non-leading `~` (`HEAD~1`/`HEAD~3`) in `parse.blood`/`program.blood`.
  - Added 8 KiB binary/non-UTF-8 prefix detection, leading-literal regex prefiltering, multi-path watcher caching, and `FASTSH_FALLBACK_ENCODING` support to `rg`/`grep`.
  - Routed top-level `jq` summary queries (`length`, `keys | length`, `keys_unsorted | length`, `type`) through `json_fast.blood`'s AVX2 `simd<u8, 32>` zero-DOM evaluator.
- **Fixes & Diagnostics (`commands.blood`, `doctor.blood`):**
  - Fixed Windows `hostname` built-in to check `COMPUTERNAME` before `HOSTNAME` (`210/210` `compare-builtins.py` parity).
  - Expanded `fastsh doctor` / `doctor --json` with standalone Blood acceleration and credential-safe Git env/profile diagnostics.

## [3.2.0] - 2026-12-24

### Added — Validated Git Configuration Capabilities
- **Per-operation disk Git configuration policy (`src/git_pool/profile.rs`, `src/blood_accel.rs`):**
  - Revalidates repository, worktree, global (`~/.gitconfig`), XDG (`$XDG_CONFIG_HOME/git/config`), and system (`etc/gitconfig`, `%ProgramData%\Git\config`) configuration files before reusing cached Git output or abbreviated commit lengths. Concurrent queries share the first lookup per worktree and environment.
  - Leaves unsupported configurations to `git.exe`, including `include.path`, `includeIf.*.path`, populated `config.worktree` overrides, non-standard repository layouts, and malformed configuration (with negative caching so broken files do not spawn Git repeatedly).
  - Treats unspecified `core.autocrlf` conservatively (`AutoCrlf::Unknown`) when comparing modified CRLF files in Blood (`blood_accel/index_util.blood`), and verifies per-commit short-hash uniqueness via `Store.resolve_prefix` in `blood_accel/rev_fast.blood`.
  - Exposes per-command eligibility in `fastsh doctor --json` under `git_acceleration.configuration_policy`.
  - Added `scripts/test-git-profile.ps1` (run in CI on both Windows `x86_64` and `ARM64`) comparing 70 live MCP responses against `git.exe` across seven configuration states.

### Improved — Performance (`52×` Faster Warm vs Upstream `v2.0.3`; Faster Cold & Warm Than `v3.1.1`)
- **Zero-spawn native Git INI key scanner (`src/git_pool/profile.rs`):** On standard Git for Windows / MSYS2 installations, parses local/user/system config files strictly in-process (~0.15 ms instead of spawning `git config` for ~40 ms per repo), falling back fail-closed to authoritative `git config --null --list --name-only --show-origin --no-includes` on any unknown layout, oversized file, active worktree config, or syntax ambiguity/error.
- **Zero-syscall global config watch validation & inline dispatch (`src/git_pool/profile.rs`, `src/shell/exec.rs`):** Monitors permanent (non-temp, non-symlink) global/system config parent directories with Windows `FindFirstChangeNotificationW` + non-blocking `WaitForMultipleObjects(..., 0)` (~1.5 µs for all global inputs in one syscall), reuses the verified `.git/config` stat inside `BloodGitCache::capture_git_meta_stamp`, avoids env scans/allocations on default process environments, and keeps local non-UNC warm Git hits on the zero-`spawn_blocking` inline fast path.
- **In-process Git `DEFAULT_ABBREV` with `multi-pack-index` (`MIDX`) support (`src/git_pool.rs`):** When `profile` proves `core.abbrev` is unconfigured, computes Git's exact `odb_find_abbrev_len` formula directly from `multi-pack-index` (`PNAM` + `OIDF[255]`) and uncovered `objects/pack/*.idx` `fanout[255]` headers (~0.08 ms instead of spawning `git rev-parse --short HEAD` for ~40 ms per repo), failing closed on alternates or incremental MIDX chains (`git log -n 10 --oneline` cold `50.05 → 9.43 ms`; compound loop cold `42.33 → 4.74 ms`).
- **Compiled `RegexMatcher` LRU cache (`src/shell/search.rs`):** Caches up to 64 compiled `Arc<RegexMatcher>` instances (identical Unicode/CRLF/multiline semantics), avoiding repeated Unicode `\s`/`\w` DFA builds (`rg -n "class\s+[A-Z]\w+" sim client` warm `7.65 → 2.93 ms`).
- **Scoped watcher pings & stat-validated `wc -l` cache (`src/workspace_cache.rs`, `src/shell/fs_ops.rs`):** `batch_get_cached_line_counts` only pings watchers covering the requested paths, and `wc -l` caches stat-validated line counts for larger (> 64 KiB) uncached files (`wc -l` warm `1.73 → 1.21 ms`).

## [3.1.1] - 2026-12-24

### Fixed — Real-World Coding Agent Git Acceleration
- **Eliminated blanket `GIT_CONFIG_COUNT` / `GIT_CONFIG_PARAMETERS` acceleration bypass (`src/git_pool.rs`):**
  - Replaced the blanket presence check with a unified, fail-closed `GitAccelDecision` (`evaluate_git_acceleration`) shared across inline fast-git dispatch, pooled/Blood execution, and `fastsh doctor`.
  - Tolerates `GIT_CONFIG_COUNT=0` and explicitly enumerated remote-auth, HTTP/HTTPS transport, URL-rewrite, protocol, and interactive-only keys (`credential.*`, `http.*`, `https.proxy`, `url.<base>.{insteadOf,pushInsteadOf}`, `protocol.{version,allow}`, `core.{askPass,sshCommand,editor}`), plus non-TTY no-ops (`core.pager=cat`, `color.{ui,status,diff,branch}=false|never|auto`). Unknown keys in any section fail closed to `git.exe`.
  - Parses both modern Git 2.31+/2.56 `GIT_CONFIG_PARAMETERS` (`'key'='value'`, `'key'=`, `'\''`, `'\!'`) and legacy `'key=value'` forms, failing closed on malformed quotes, missing slots, invalid key grammar, or mixed unsafe entries.
  - Added per-operation scoped config rules (e.g., `diff.renames` bypasses `diff`/`status` without blocking `branch --show-current` or `ls-files`; `core.abbrev` bypasses `rev-parse --short` and `log --oneline` without blocking `ls-files` or explicit `--short=N`), preserving exact Git config precedence even over warm `BloodGitCache` entries.
  - All external Git invocations continue receiving the complete untouched environment including authentication and credential helpers.
- **Added CLI `-c` tolerance for proven benign/non-TTY flags** (e.g. `git -c color.ui=never -c core.pager=cat status --porcelain`), while failing closed on output-affecting flags like `-c core.abbrev=12` or `-c color.ui=always`.
- **Scoop Git shim unwrapping (`src/runner_win.rs`):** Safely unwraps verified `<ScoopRoot>\shims\git.exe` + `git.shim` targets under `<ScoopRoot>\apps\` into the underlying real `git.exe`, alongside `<GitRoot>\cmd\git.exe` and `<GitRoot>\bin\git.exe`.
- **Inline fast-git dispatch (`src/shell/exec.rs`):** Stopped gating inline read-only Git dispatch on `FASTSH_NO_BUILTIN`.

### Added
- **Actionable, credential-safe `Git accel:` diagnostics in `fastsh doctor` and `fastsh doctor --json` (`src/session.rs`):** Reports whether Blood and `git_pool` are actually active for Git queries, how many benign injected `GIT_CONFIG_*` entries are tolerated, the resolved `git.exe`, and the exact redacted bypass reason when acceleration falls back (never printing config values or URL subsections).
- **`verify-release.ps1 -ExpectBlood`** now verifies both `Blood: active (ABI 30002)` and `Git accel: active (Blood ABI 30002)` in text and `--json` modes.

## [3.1.0] - 2026-12-24

### Added — Turnkey Blood `v0.0.22` Distribution
- **Zero-dependency embedded Blood DLL (`build.rs`, `src/blood_accel.rs`, `src/install.rs`):** Windows `x86_64` release builds embed `fastsh_blood.dll`; `fastsh install` materializes `%LOCALAPPDATA%\fastsh\fastsh_blood.dll` atomically with SHA-256 idempotency checks from a single standalone `.exe` (no Blood or LLVM runtime required).
- **Runtime x86_64 AVX2 CPU safety guard (`src/blood_accel.rs`):** Checks `is_x86_feature_detected!("avx2")` before loading `fastsh_blood.dll`, falling back cleanly on non-AVX2 CPUs/VMs.
- **`Blood:` diagnostics in `fastsh doctor` and `doctor --json` (`src/session.rs`).**
- **Fork-native `.exe` + `.dll` self-updates (`src/update.rs`, `scripts/update-fork.ps1`, `scripts/test-update-fork.ps1`):** `fastsh update` tracks `HumanDotPy/fastsh` and verifies/swaps both `fastsh.exe` and `fastsh_blood.dll` atomically with dual rollback in `update-fork.ps1`.
- **CI & Release automation (`.github/workflows/{ci,release}.yml`):** Downloads SHA-256-pinned Blood `v0.0.22` on `windows-latest`, runs `blood pkg fetch`/`check`/`test`/`lint`/`build --release`, exercises live Blood Rust tests, and publishes `fastsh-windows-x86_64.exe`, `fastsh_blood-windows-x86_64.dll`, `fastsh-windows-x86_64.zip`, `fastsh-windows-arm64.exe`, `SHA256SUMS.txt`, and `THIRD_PARTY_LICENSES.txt`.
- **Benchmark documentation ([docs/blood-benchmarks.md](docs/blood-benchmarks.md)):** 4-round, 2,112-call upstream `v2.0.3` vs `v3.1.0` comparison (`42.7×` warm, `10.0×` uncached Blood, `0` parity mismatches).

### Fixed
- Unwrapped `<GitRoot>\bin\git.exe` (`44 KB` wrapper, default on GitHub Actions `windows-latest` and many developer `PATH` configs) alongside `<GitRoot>\cmd\git.exe` (`src/runner_win.rs`).

## [3.0.0] - 2026-12-24

### Added — Embedded Blood `v0.0.22` Native Accelerator
- Built [`blood_accel/`](blood_accel/README.md) (`fastsh_blood.dll`, ABI `30002`) with Win32 `FindFirstFileExW` bulk directory statting (`c/win_dirscan.c`), `index.skipHash=true` index reader, fused `git status`, `git ls-files`, `git diff` (`--stat`/`--name-only`/`--name-status`/clean worktree), `git rev-parse`, `git log --oneline`, and AVX2 `simd<u8, 32>` zero-DOM streaming JSON summaries for `jq`.
- Added `DirWatcher` + `.git` metadata-validated `BloodGitCache`, inline zero-`spawn_blocking` fast-git dispatch, multi-root `rg` trigram caching, and `workspace_cache`-backed `find` (`723.05 ms` → `32.62 ms` warm p50, `22.17×` vs `v2.3.0`; `154.78 ms` / `4.67×` pure fresh Blood; `0/22` parity mismatches).
- Added runtime kill-switches `FASTSH_NO_BLOOD=1` and `FASTSH_NO_GIT_CACHE=1`.
