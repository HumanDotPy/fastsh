# Changelog

All notable changes to the Windows Blood-accelerated `HumanDotPy/fastsh` edition are documented here.

## [3.2.0] - Unreleased

### Git configuration

- Revalidate configuration files before reusing cached Git output or abbreviated commit lengths. Concurrent queries share the first lookup for a worktree and environment.
- Leave unsupported configurations to Git. This includes conditional includes, populated worktree overrides and repository layouts that the native reader cannot safely interpret.
- Treat unspecified line-ending conversion conservatively when comparing CRLF files in Blood.
- Inspect per-command eligibility through `fastsh doctor --json` under `git_acceleration.configuration_policy`.
- Run `scripts/test-git-profile.ps1 -ExePath ./target/release/fastsh.exe` to compare one running server against Git across seven configuration states.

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
