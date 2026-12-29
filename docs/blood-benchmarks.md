# Fastsh on Windows with Blood

## Standalone Blood executable

### 22-workload MCP comparison vs Rust v3.2.0 (+ Blood DLL)

Measured on Windows 11 `x86_64` across three real repositories (`fastsh`, `ThothTerminal`, `SpaceRTS`) over persistent stdio MCP sessions (`FASTSH_NO_METRICS=1`, `FASTSH_NO_CACHE=0`, 1 first call + 10 warm calls median per workload). Both clean environments and a 10-entry agent-injected environment (`GIT_EDITOR=false`, `GIT_PAGER=cat`, `GIT_TERMINAL_PROMPT=0`, `GIT_CONFIG_COUNT=10` with `http.*.extraHeader`) were tested back-to-back. Values are milliseconds.

| Suite | Rust v3.2.0 (+ Blood DLL) 1st | Standalone Blood 1st | Rust v3.2.0 Warm | Standalone Blood Warm | Warm Speedup |
| --- | ---: | ---: | ---: | ---: | ---: |
| **Clean env (22 workloads total)** | 320.77 | **234.10** | 30.09 | **17.22** | **1.75×** (`1.37×` cold) |
| **10-entry agent-injected env (22 total)** | 300.77 | **230.07** | 28.09 | **16.94** | **1.66×** (`1.31×` cold) |
| *Prior `blood-port` `5227e08` baseline* | — | *2,924.14* | — | *1,400.80* | *`81.3×` warm / `12.5×` cold vs `5227e08`* |

Per-workload breakdown (clean environment, ms):

| Repo | Command | Rust 1st | Blood 1st | Rust Warm | Blood Warm |
| --- | --- | ---: | ---: | ---: | ---: |
| fastsh | `git ls-files` | 19.57 | **3.21** | 0.75 | 0.77 |
| ThothTerminal | `git ls-files` | 7.27 | **3.46** | 1.47 | 1.52 |
| SpaceRTS | `git ls-files` | 5.58 | **1.94** | 0.79 | 0.87 |
| fastsh | `git status --porcelain=v1 -b` | 8.24 | **5.32** | 0.70 | 0.80 |
| ThothTerminal | `git status --porcelain=v1 -b` | 20.73 | **16.28** | 0.73 | 0.81 |
| SpaceRTS | `git status --porcelain=v1 -b` | 12.22 | **11.37** | 0.72 | 0.73 |
| fastsh | `git status -sb` | 7.63 | **4.47** | 0.77 | **0.74** |
| fastsh | `git diff --stat HEAD~1 HEAD` | 23.94 | **20.08** | 0.85 | **0.82** |
| fastsh | `git diff --name-only HEAD~3 HEAD` | 8.92 | **5.80** | 0.85 | **0.80** |
| fastsh | `git diff --name-status HEAD~3 HEAD` | 8.58 | **5.64** | 0.82 | **0.81** |
| fastsh | `git diff --stat` | 6.72 | **3.42** | 0.85 | **0.74** |
| ThothTerminal | `git log -n 10 --oneline` | 33.81 | **6.81** | 1.03 | **0.93** |
| ThothTerminal | `git branch --show-current` | 0.71 | 1.62 | 0.65 | 0.71 |
| ThothTerminal | `git rev-parse --short HEAD` | 6.47 | **4.74** | 0.73 | 0.77 |
| fastsh | `rg -n "SessionManager" src` | 13.53 | 15.79 | 1.97 | **0.31** |
| ThothTerminal | `rg -n "BaseContainer" native` | 14.65 | 36.18 | 1.66 | **0.32** |
| SpaceRTS | `rg -n "class\s+[A-Z]\w+" sim client` | 27.70 | 31.49 | 7.04 | **0.59** |
| ThothTerminal | `find native -name "*.rs"` | 57.03 | **48.97** | 1.33 | **0.35** |
| SpaceRTS | `find sim client -name "*.cpp"` | 9.54 | **0.75** | 1.06 | **0.29** |
| fastsh | `wc -l src/git_pool.rs src/runner_win.rs ...` | 1.48 | **0.64** | 1.50 | **0.64** |
| ThothTerminal | `jq -r 'keys \| length' ty-baseline.json` | 1.91 | **1.31** | 1.70 | **1.12** |
| fastsh | `git branch --show-current && git rev-parse --short HEAD && git status --porcelain=v1` | 24.55 | **4.80** | 2.15 | **1.77** |
| **TOTAL** | **22 workloads** | **320.77** | **234.10** | **30.09** | **17.22** |

All 21 single-order workloads matched SHA-256 identically; `SpaceRTS rg -n "class\s+[A-Z]\w+" sim client` matched all `96/96` lines identically, with Blood preserving caller argument order (`sim/` then `client/`, matching `rg`) while Rust sorted globally (`client/` then `sim/`).

Key optimizations in the standalone Blood executable that closed the `47.5×` gap from `5227e08`:
- **Agent-safe Git env & config-profile validation (`head_environment.blood`, `git_profile.blood`, `win_dirscan.blood`):** Tolerates benign read-only agent overrides (`GIT_EDITOR`, `GIT_PAGER`, `GIT_TERMINAL_PROMPT`, `GIT_OPTIONAL_LOCKS`, `GIT_SSH*`, `GIT_ASKPASS`, transport/credential `GIT_CONFIG_*`), caches `PATH` Git-install discovery and per-config-file `GetFileAttributesExW` (`WinMeta`) stamps, and validates global/XDG/system/repo/worktree/include configs on every cache hit (`70/70` `test-git-profile.ps1` parity).
- **Full native Git dispatch + `MIDX` v1 parser + watcher-backed `GitCacheEntry` (`git_native.blood`, `workspace.blood`, `watch.blood`):** Wires `status -b/-sb/-uno/-uall/-z`, `diff --stat/--staged/<r1> <r2>`, `branch --show-current`, `rev-parse --short` & `log -n N --oneline` on `multi-pack-index` (`MIDX`) repos, and caches results behind `FindFirstChangeNotificationW` + `WinMeta` stamps (respecting `FASTSH_NO_GIT_CACHE=1`).
- **POSIX double-quote backslash & non-leading `~` parsing (`parse.blood`, `program.blood`):** Keeps `rg -n "class\s+[A-Z]\w+"` and `git diff HEAD~1 HEAD` in-process without Bash fallback.
- **Parallel `WinDirScan` `find`, binary-safe `rg` with leading-literal prefilter & `FASTSH_FALLBACK_ENCODING`, and AVX2 `jq` (`find.blood`, `search.blood`, `search_lines.blood`, `search_walk.blood`, `outline.blood`, `jq.blood`):** Replaces per-entry `Fs.list`/`lstat` with `FindFirstFileExW(FIND_FIRST_EX_LARGE_FETCH)`, parallelizes deep `find` subtrees via `std.tasks.par_map`, adds watcher-backed `find` and multi-path `rg` tree caching, skips binary/non-UTF-8 assets cleanly via an 8 KiB prefix check, prefilters regex lines by leading literal, and routes top-level `jq` summary queries through `json_fast.blood`'s AVX2 `simd<u8, 32>` scanner.

### Full HEAD lookup with injected settings

The Windows suite at `13e3055` matched all eight shell workloads and twelve streaming count workloads against Fastsh 3.2.0. A timing outlier exposed a fallback. Every environment name starting with `GIT_` disabled the native HEAD reader, including agent-provided HTTP transport and credential settings. The fork now validates numbered key/value pairs before consulting the cache and allows a narrow list of transport keys for plain `git rev-parse HEAD`. Unknown or incomplete overrides still go through Git.

The follow-up compared all three x64 binaries together on that query in the same linked worktree, preserving the injected environment. Both Blood builds used 0.0.25. The harness randomized order with seed 73, discarded two warm-ups per engine and verified output on every trial. All runs set `FASTSH_NO_CACHE=0` and `FASTSH_NO_METRICS=1`. Fresh processes shared the operating system file cache. Values are milliseconds.

| Engine | Warm median / p95 (60 MCP calls) | Fresh median / p95 (11 CLI launches) |
| --- | ---: | ---: |
| Rust 3.2.0 | 1.039 / 1.206 | 52.809 / 54.205 |
| Blood at `13e3055` | 54.228 / 61.072 | 69.970 / 78.750 |
| Blood with transport classification | 0.421 / 0.528 | 15.403 / 16.458 |

This isolates the environment check on one command. It does not measure status, diff, log, other Git configurations or a compiler version change. With eleven launches the reported fresh p95 is the longest sample.

### Blood 0.0.25 at `be89755`

Both x64 builds used the same commands and files with `FASTSH_NO_CACHE=0` and `FASTSH_NO_METRICS=1`. The Windows harness randomized engine order, discarded two warm-ups per case and checked each result. Warm runs reused an MCP process for 60 trials. Fresh runs started a CLI process for each of 11 trials and shared the operating system file cache. The last 12 rows use 4 MiB inputs for `wc`. Values are median / p95 in milliseconds. With 11 trials, the fresh p95 is the single longest observation.

| Task | Rust warm | Blood warm | Rust fresh | Blood fresh |
| --- | ---: | ---: | ---: | ---: |
| dispatch | 0.532 / 0.678 | 0.224 / 0.339 | 17.483 / 18.971 | 13.46 / 15.469 |
| head | 1.08 / 1.308 | 0.337 / 0.44 | 18.174 / 18.976 | 13.634 / 14.868 |
| tail | 1.104 / 1.354 | 0.358 / 0.479 | 18.475 / 23.762 | 13.813 / 16.341 |
| select-string | 5.692 / 7.192 | 0.381 / 0.542 | 25.253 / 33.465 | 13.94 / 15.079 |
| search | 5.885 / 6.939 | 0.396 / 0.547 | 24.455 / 26.22 | 13.67 / 14.969 |
| tree | 3.057 / 3.761 | 0.301 / 0.425 | 35.102 / 40.838 | 27.347 / 30.341 |
| hash | 0.937 / 1.147 | 0.543 / 0.672 | 18.076 / 93.772 | 13.875 / 14.666 |
| git | 0.77 / 1.062 | 0.294 / 0.419 | 70.138 / 71.962 | 15.146 / 17.728 |
| ascii-default | 5.624 / 6.475 | 1.685 / 2.112 | 23.352 / 26.801 | 15.062 / 17.66 |
| ascii-m | 4.537 / 5.011 | 1.738 / 2.3 | 22.141 / 22.925 | 14.964 / 17.161 |
| ascii-L | 6.466 / 7.179 | 2.552 / 3.004 | 23.629 / 25.662 | 15.216 / 17.068 |
| ascii-lwmcL | 12.167 / 12.723 | 2.826 / 3.149 | 29.844 / 30.8 | 16.195 / 17.447 |
| mixed-default | 5.586 / 6.315 | 1.668 / 2.099 | 22.668 / 25.812 | 14.53 / 15.022 |
| mixed-m | 5.324 / 6.079 | 1.835 / 2.144 | 22.89 / 23.944 | 14.947 / 18.425 |
| mixed-L | 6.874 / 7.481 | 2.404 / 2.737 | 24.085 / 25.371 | 15.713 / 18.128 |
| mixed-lwmcL | 13.93 / 14.856 | 2.862 / 3.495 | 31.766 / 32.268 | 15.945 / 17.149 |
| binary-default | 5.469 / 5.98 | 1.642 / 1.931 | 23.181 / 23.64 | 14.835 / 16.915 |
| binary-m | 23.221 / 24.569 | 2.495 / 2.893 | 40.913 / 44.052 | 15.893 / 18.099 |
| binary-L | 6.647 / 7.289 | 1.774 / 2.06 | 24.352 / 25.176 | 14.566 / 15.877 |
| binary-lwmcL | 31.879 / 34.049 | 2.866 / 3.433 | 49.669 / 51.989 | 16.134 / 17.007 |

These measurements compare the Rust 3.2.0 reference and the standalone Blood executable. They cannot isolate a compiler version effect. The two search rows use the same Fastsh command. Directory watchers can reuse tree and Git results in warm sessions.

### Earlier measurements

The following Windows x64 measurements compare the standalone implementation at `9b281d1` with the Rust 3.2.0 reference. Each value is a median in milliseconds. The harness checked the output for every trial, with 60 samples per warm MCP workload and 11 per fresh CLI workload. A warm server can reuse cached results. Both file search rows use the same Fastsh command with different PowerShell comparisons.

| Workload | Rust warm | Blood warm | Rust fresh | Blood fresh |
| --- | ---: | ---: | ---: | ---: |
| Dispatch | 0.495 | 0.208 | 17.493 | 9.675 |
| Head | 0.904 | 0.302 | 18.026 | 10.191 |
| Tail | 0.924 | 0.304 | 17.968 | 10.380 |
| File search (select-string) | 5.316 | 0.353 | 24.239 | 10.483 |
| File search (rg) | 5.368 | 0.353 | 24.122 | 10.369 |
| Tree search | 2.687 | 0.277 | 33.722 | 23.051 |
| File hash | 0.851 | 0.461 | 17.984 | 10.114 |
| Git HEAD | 0.695 | 0.258 | 68.436 | 11.021 |

On the same machine, warm `wc -lwmcL` on 4 MiB took 2.646 ms for ASCII, 2.736 ms for mixed UTF-8 and 2.713 ms for binary data. The corresponding Rust medians were 11.955, 13.540 and 31.443 ms. Fresh CLI latency varied. The ASCII `wc -m` p95 was 80.663 ms for Blood and 22.456 ms for Rust, even though Blood had the lower median. With only 11 fresh trials a single slow launch can determine that p95.

The tree and HEAD results use directory change notifications. The first call pays the scan and watch setup costs. The tests cover file edits, renames and two updates to the same Git ref.

Run `python scripts/bench-windows.py --baseline target/base.exe --exe target/blood/fastsh.exe` with a reference executable at the supplied path. Repeat with `--wc --csv target/wc.csv` to measure the counting paths separately.

## Rust host with the accelerator DLL

What happens when a coding agent asks for the same Git information twice? On SpaceRTS, the first `git status --porcelain=v1 -b` in the default configuration took about 12 ms. A repeat took **0.74 ms**. With Git result caching disabled, a warm query still took just **11.50 ms**, down from **50.39 ms** with Blood disabled.

## Why Blood fit

A status query needs directory metadata, the Git index and a comparison of the two. Starting a separate Git process for each request adds overhead before that work begins. [Blood](https://github.com/anomalyco/blood) gave us Git, directory traversal and diff libraries that compile into a native DLL with a C interface. We could keep the Rust MCP server running and pass it the answer directly.

- [Status](../blood_accel/status_fast.blood) merges sorted index entries with a worktree walk. The [Blood scanner](../blood_accel/win_dirscan.blood) gets file metadata in batches from Windows directory listings, saving a separate lookup for each file.
- [JSON summaries](../blood_accel/json_fast.blood) use AVX2 to scan input in 32-byte chunks. Counting top-level keys skips building a full object tree. This query went from 10.99 to 1.83 ms with the Git cache off.
- The [Rust host](../src/blood_accel.rs) checks the DLL interface and falls back to existing Git or Rust paths for unsupported cases. It checks filesystem watcher events and Git metadata before reusing results. Rust also handles search and dispatch. The large `find` gain was already present with Blood disabled.

Thanks to [QwinkleTee and the fastsh contributors](https://github.com/QwinkleTee/fastsh), and to [Kit Langton](https://kitlangton.com/) and the [Blood contributors](https://github.com/anomalyco/blood/graphs/contributors).

## Upstream comparison

Windows 11 Home, Intel Core i7-9700K, NTFS. We compared the checksum-verified [upstream v2.0.3 x64 release](https://github.com/QwinkleTee/fastsh/releases/tag/v2.0.3) with a local [v3.1.0 candidate](https://github.com/HumanDotPy/fastsh/pull/7) and Blood v0.0.22 (ABI 30002). The fastsh checkout was clean at `db0e47a`. The other two repositories were a large application (ThothTerminal) and a C++ game (SpaceRTS).

| Configuration | First calls (ms) | Warm (ms) | Warm speedup vs upstream |
|---|---:|---:|---:|
| Upstream v2.0.3 | 1,375.73 | 1,328.44 | 1.00× |
| Fork v3.1.0, Blood off | 910.60 | 594.00 | 2.24× |
| Fork v3.1.0, Blood on, Git result cache off | 328.84 | 132.60 | 10.02× |
| Fork v3.1.0, default | 345.51 | 31.10 | 42.72× |

**The closest comparison for Blood itself is the middle pair.** Switching on the accelerator with Git result caching disabled reduced warm time by a factor of **4.48**. Enabling result reuse gave another **4.26×** on repeated queries, with a higher first-call total. These numbers measure the implementations, including the Windows helper. They cannot isolate language or compiler speed.

Git dominates this mix (14 Git commands plus one compound command). Repeating each command immediately favors cache hits. File edits, branch changes and different command mixes can change the result substantially. In v3.1.0, a separate shell with injected Git configuration (`GIT_CONFIG_COUNT`) bypassed the Git fast path (532 ms warm versus 1,066 ms upstream); **v3.1.1 fixes that bypass** for `GIT_CONFIG_COUNT=0` and proven remote-auth/transport keys (see [Agent-injected Git configuration (v3.1.1)](#agent-injected-git-configuration-v311) below).

### All 22 workloads

Warm milliseconds per call. Speedup divides the first timing column by the last before rounding. Values below 1 mean a slowdown.

| Repository | Command | Upstream | Blood off | Git cache off | Default | Warm speedup |
|---|---|---:|---:|---:|---:|---:|
| fastsh | <code>git ls-files</code> | 70.25 | 40.10 | 3.87 | 0.81 | 86.7× |
| ThothTerminal | <code>git ls-files</code> | 72.91 | 44.19 | 5.53 | 1.48 | 49.3× |
| SpaceRTS | <code>git ls-files</code> | 69.47 | 40.08 | 4.20 | 0.90 | 77.6× |
| fastsh | <code>git status --porcelain=v1 -b</code> | 75.84 | 46.61 | 6.92 | 0.75 | 101.1× |
| ThothTerminal | <code>git status --porcelain=v1 -b</code> | 90.11 | 58.31 | 21.67 | 0.76 | 119.4× |
| SpaceRTS | <code>git status --porcelain=v1 -b</code> | 81.03 | 50.39 | 11.50 | 0.74 | 110.3× |
| fastsh | <code>git status -sb</code> | 76.52 | 45.95 | 6.90 | 0.69 | 110.9× |
| fastsh | <code>git diff --stat HEAD~1 HEAD</code> | 74.94 | 45.06 | 8.20 | 0.76 | 98.6× |
| fastsh | <code>git diff --name-only HEAD~3 HEAD</code> | 75.35 | 45.40 | 10.67 | 0.66 | 114.2× |
| fastsh | <code>git diff --name-status HEAD~3 HEAD</code> | 74.89 | 44.87 | 10.43 | 0.69 | 109.3× |
| fastsh | <code>git diff --stat</code> | 70.89 | 40.81 | 5.65 | 0.64 | 111.6× |
| ThothTerminal | <code>git log -n 10 --oneline</code> | 76.95 | 7.54 | 8.83 | 1.10 | 70.3× |
| ThothTerminal | <code>git branch --show-current</code> | 71.53 | 0.61 | 0.70 | 0.57 | 125.5× |
| ThothTerminal | <code>git rev-parse --short HEAD</code> | 71.34 | 4.49 | 6.67 | 0.71 | 100.5× |
| fastsh | <code>rg -n "SessionManager" src</code> | 2.20 | 2.20 | 2.27 | 2.31 | 1.0× |
| ThothTerminal | <code>rg -n "BaseContainer" native</code> | 1.85 | 1.96 | 1.71 | 1.83 | 1.0× |
| SpaceRTS | <code>rg -n "class&#92;s+[A-Z]&#92;w+" sim client</code> | 14.96 | 7.54 | 7.65 | 7.91 | 1.9× |
| ThothTerminal | <code>find native -name "&#42;.rs"</code> | 33.99 | 1.46 | 1.46 | 1.50 | 22.6× |
| SpaceRTS | <code>find sim client -name "&#42;.cpp"</code> | 4.58 | 1.10 | 1.18 | 1.21 | 3.8× |
| fastsh | <code>wc -l src/git_pool.rs src/runner_win.rs src/shell/plan.rs</code> | 1.03 | 1.39 | 1.50 | 1.69 | 0.6× |
| ThothTerminal | <code>jq -r 'keys &#124; length' ty-baseline.json</code> | 10.96 | 10.99 | 1.83 | 1.81 | 6.1× |
| fastsh | <code>git branch --show-current && git rev-parse --short HEAD && git ls-files &#124; wc -l</code> | 206.42 | 53.20 | 4.06 | 1.92 | 107.2× |

### Measurement procedure

1. Start a fresh `fastsh mcp` process for each configuration in each round. Use `FASTSH_NO_BLOOD=1` for Blood off or `FASTSH_NO_GIT_CACHE=1` for fresh Git results. Keep workspace search caching enabled. Reverse the configuration order on alternate rounds.
2. Initialize JSON-RPC over stdio. Execute the table in order via `tools/call` → `run`, passing the command, repository working directory and `max_output_bytes: 0`. Time each round trip from the client. First calls share a process and OS caches. Server startup and model time are excluded.
3. For each command, take the first call and the median of five immediate repeats. Round each to 0.01 ms, then sum each column within the round. Report the median of four round totals. Individual rows are medians across rounds and need not add up to the overall median.
4. Check every response for MCP errors, spills and changes between repetitions. Compare SHA-256 hashes of full response text excluding the timing footer across all configurations and rounds. All 22 commands matched across 2,112 calls. This covers the tested inputs only.

| Round | Upstream | Blood off | Git cache off | Default |
|---|---:|---:|---:|---:|
| 1 | 1362.20 / 1327.07 | 923.72 / 595.70 | 330.29 / 141.67 | 328.07 / 30.62 |
| 2 | 1365.78 / 1319.34 | 914.78 / 602.04 | 336.20 / 131.91 | 336.04 / 31.57 |
| 3 | 1394.32 / 1340.49 | 901.29 / 590.84 | 318.28 / 129.32 | 381.52 / 30.20 |
| 4 | 1385.68 / 1329.80 | 906.42 / 592.29 | 327.38 / 133.28 | 354.98 / 33.58 |

Each cell shows first-call total / warm total in milliseconds. To repeat on another machine, substitute local repositories, paths, commit ranges and search terms. Check `fastsh doctor` for an active accelerator on compatible x64 hardware. The original working trees are required for an exact replay.

## Agent-injected Git configuration (v3.1.1)

Coding-agent shells (such as Codex) commonly inject `GIT_CONFIG_COUNT` entries for HTTP headers, credential helpers and URL rewrites. In v3.1.0, any presence of `GIT_CONFIG_COUNT` or `GIT_CONFIG_PARAMETERS` disabled both Blood and `git_pool`. In v3.1.1, a shared fail-closed evaluator tolerates `GIT_CONFIG_COUNT=0` and explicitly enumerated remote-auth/transport keys (plus per-operation scoped rules and non-TTY `-c` flags) while still falling back to `git.exe` on malformed, unknown, repository-affecting or output-affecting entries — and passing all authentication config untouched to external Git commands.

Paired 22-workload MCP comparison (`max_output_bytes: 0`, 5 warm repeats after 1 first call, 1,188 total calls, **0 SHA-256 parity mismatches** across all 9 modes) comparing installed v3.1.0 with v3.1.1 under clean and 10-entry Codex-style injected environments:

| Build & Environment | First calls (ms) | Warm p50 (ms) | Warm speedup vs v3.1.0 injected | `Git accel` (`fastsh doctor`) |
|---|---:|---:|---:|---|
| v3.1.0, clean env, default | 359.58 | 29.72 | — | active (clean) |
| **v3.1.0, 10-entry injected, default** | **1,015.23** | **867.27** | **1.00×** | bypassed (`GIT_CONFIG_COUNT`) |
| v3.1.0, 10-entry injected, Git cache off | 964.48 | 825.37 | 1.05× | bypassed (`GIT_CONFIG_COUNT`) |
| v3.1.1, clean env, Blood off | 980.89 | 610.21 | 1.42× | `git_pool` active |
| v3.1.1, clean env, Git cache off | 335.07 | 133.18 | 6.51× | Blood + `git_pool` active |
| **v3.1.1, clean env, default** | **333.12** | **27.11** | **31.99×** | Blood + `git_pool` active |
| v3.1.1, 10-entry injected, Blood off | 914.24 | 597.94 | 1.45× | `git_pool` active (10 tolerated) |
| **v3.1.1, 10-entry injected, Git cache off** | **330.08** | **129.08** | **6.72×** | Blood + `git_pool` active (10 tolerated) |
| **v3.1.1, 10-entry injected, default** | **338.16** | **28.40** | **30.54×** | Blood + `git_pool` active (10 tolerated) |

Key injected-environment deltas (`v3.1.0` → `v3.1.1` default / uncached Blood):
- `SpaceRTS` `git status --porcelain=v1 -b`: `51.46 ms` → **`0.72 ms`** (`71.5×`) / `10.16 ms` uncached (`5.1×`)
- `ThothTerminal` `git status --porcelain=v1 -b`: `57.40 ms` → **`0.65 ms`** (`88.3×`) / `18.51 ms` uncached (`3.1×`)
- `fastsh` `git ls-files`: `54.67 ms` → **`0.68 ms`** (`80.4×`) / `3.51 ms` uncached (`15.6×`)
- `fastsh` compound Git loop (`branch && rev-parse && ls-files | wc -l`): `159.90 ms` → **`1.99 ms`** (`80.4×`) / `3.70 ms` uncached (`43.2×`)

Run `fastsh doctor` (or `fastsh doctor --json`) inside any agent shell to verify both `Blood: active (ABI 30002, ...)` and `Git accel: active (...)` without exposing credential values or URL subsections.

## Validated disk config & v3.2.0 speedups

Fastsh v3.2.0 adds per-operation disk Git configuration validation (local, worktree, global, XDG, and system files) without slowing down cold or warm queries — and improves both cold and warm totals over v3.1.1 via strict fail-closed native config scanning, Windows `FindFirstChangeNotificationW` global config watching, in-process Git `DEFAULT_ABBREV` with `multi-pack-index` (`MIDX`) support, compiled `RegexMatcher` LRU caching, and scoped `wc -l` watcher pings.

3-round interleaved A/B comparison across the same 22 MCP workloads (`max_output_bytes: 0`, 5 warm repeats after 1 first call, 2,376 total calls, **0 SHA-256 parity mismatches** across all 18 runs):

| Mode | v3.1.1 First calls / Warm p50 (ms) | v3.2.0 First calls / Warm p50 (ms) | Delta (cold / warm) |
|---|---:|---:|---:|
| Clean env, default | 332.80 / 30.00 | **280.72 / 25.53** | **−52.08 ms / −4.47 ms** |
| Clean env, Git cache off (fresh Blood) | 329.13 / 136.03 | **253.21 / 131.65** | **−75.92 ms / −4.38 ms** |
| 10-entry Codex-style injected, default | 345.79 / 32.45 | **271.54 / 26.62** | **−74.25 ms / −5.83 ms** |

Headline per-workload improvements (`v3.1.1` → `v3.2.0`):
- `ThothTerminal` `git log -n 10 --oneline` (cold, `MIDX` repo): `50.05 ms` → **`9.43 ms`** (`5.3×`) | warm: `1.03 ms` → **`0.78 ms`**
- `fastsh` compound Git loop (cold): `42.33 ms` → **`4.74 ms`** (`8.9×`)
- `SpaceRTS` `rg -n "class\s+[A-Z]\w+" sim client` (warm): `7.65 ms` → **`2.93 ms`** (`2.6×`)
- `fastsh` `wc -l src/git_pool.rs src/runner_win.rs src/shell/plan.rs` (warm): `1.73 ms` → **`1.21 ms`** (`1.4×`)
- Overall warm speedup vs upstream `v2.0.3` (`1,328.44 ms`): **`52.0×`** (`25.53 ms`).

## Earlier fork comparison

The original v3.0.0 experiment used this fork’s [v2.3.0](https://github.com/HumanDotPy/fastsh/tree/v2.3.0) as its baseline. It used a dirty fastsh working tree and the default MCP output budget. It recorded a 16-hex-digit SHA-256 prefix for the final normalized response text per workload after stripping footer lines. All 22 matched across modes. Large responses can be truncated under that budget, so this check covers only the text returned to the client.

| Build | First calls (ms) | Warm (ms) | Warm speedup vs fork v2.3.0 |
|---|---:|---:|---:|
| Fork v2.3.0 | 955.58 | 723.05 | 1.00× |
| v3.0.0, Blood off | 958.05 | 626.51 | 1.15× |
| v3.0.0, Blood on, Git result cache off | 355.67 | 154.78 | 4.67× |
| v3.0.0, default | 375.81 | 32.62 | 22.17× |

One run per mode, with five warm calls after each first call. The uncached Git path helped less on small metadata requests. For example, `git rev-parse --short HEAD` went from 3.95 to 6.47 ms before caching brought it down to 0.70 ms. The three-file `wc` command stayed slower even with caching.

| Repository | Command | Fork v2.3.0 | Blood off | Git cache off | Default | Warm speedup |
|---|---|---:|---:|---:|---:|---:|
| fastsh | <code>git ls-files</code> | 39.83 | 43.41 | 3.69 | 0.77 | 51.7× |
| ThothTerminal | <code>git ls-files</code> | 43.71 | 43.30 | 5.52 | 1.89 | 23.1× |
| SpaceRTS | <code>git ls-files</code> | 40.55 | 40.36 | 4.36 | 1.45 | 28.0× |
| fastsh | <code>git status --porcelain=v1 -b</code> | 46.84 | 46.48 | 10.20 | 0.79 | 59.3× |
| ThothTerminal | <code>git status --porcelain=v1 -b</code> | 57.25 | 57.99 | 21.67 | 0.84 | 68.2× |
| SpaceRTS | <code>git status --porcelain=v1 -b</code> | 50.43 | 50.39 | 11.15 | 0.68 | 74.2× |
| fastsh | <code>git status -sb</code> | 46.37 | 47.60 | 10.99 | 0.75 | 61.8× |
| fastsh | <code>git diff --stat HEAD~1 HEAD</code> | 62.52 | 45.70 | 7.95 | 0.81 | 77.2× |
| fastsh | <code>git diff --name-only HEAD~3 HEAD</code> | 59.89 | 45.02 | 9.39 | 0.78 | 76.8× |
| fastsh | <code>git diff --name-status HEAD~3 HEAD</code> | 59.95 | 43.31 | 10.18 | 0.74 | 81.0× |
| fastsh | <code>git diff --stat</code> | 67.57 | 67.47 | 21.66 | 0.70 | 96.5× |
| ThothTerminal | <code>git log -n 10 --oneline</code> | 6.74 | 7.09 | 8.98 | 1.05 | 6.4× |
| ThothTerminal | <code>git branch --show-current</code> | 2.90 | 0.62 | 0.64 | 0.63 | 4.6× |
| ThothTerminal | <code>git rev-parse --short HEAD</code> | 3.95 | 4.26 | 6.47 | 0.70 | 5.6× |
| fastsh | <code>rg -n "SessionManager" src</code> | 2.32 | 2.54 | 2.16 | 2.22 | 1.0× |
| ThothTerminal | <code>rg -n "BaseContainer" native</code> | 1.72 | 2.04 | 1.87 | 1.75 | 1.0× |
| SpaceRTS | <code>rg -n "class&#92;s+[A-Z]&#92;w+" sim client</code> | 13.29 | 8.03 | 8.14 | 7.96 | 1.7× |
| ThothTerminal | <code>find native -name "&#42;.rs"</code> | 33.77 | 1.43 | 1.48 | 1.44 | 23.5× |
| SpaceRTS | <code>find sim client -name "&#42;.cpp"</code> | 4.64 | 1.27 | 1.16 | 1.16 | 4.0× |
| fastsh | <code>wc -l src/git_pool.rs src/runner_win.rs src/shell/plan.rs</code> | 1.13 | 1.51 | 1.34 | 1.75 | 0.6× |
| ThothTerminal | <code>jq -r 'keys &#124; length' ty-baseline.json</code> | 10.84 | 11.64 | 1.78 | 1.78 | 6.1× |
| fastsh | <code>git branch --show-current && git rev-parse --short HEAD && git ls-files &#124; wc -l</code> | 66.84 | 55.05 | 4.00 | 1.98 | 33.8× |
