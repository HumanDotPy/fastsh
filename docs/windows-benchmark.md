# Fastsh on Windows, December 12, 2026

For interactive work, keep a PowerShell session for its native file commands and Git. Fastsh is useful for repeated searches that would otherwise launch ripgrep, and for isolated commands that need a new shell each time. This fork prioritizes correctness. Small differences relative to upstream should be retested before drawing conclusions about speed.

The test machine ran PowerShell 7.7.0 and Rust 1.100.1 on a Core i7-9700K. Both Fastsh builds used the pinned release profile. Upstream was 768c27c. All engines read the same fork checkout at c1b6727, including 28 files under src. The default rg resolved to a Chocolatey shim. Direct rg used ripgrep 14.1.0 from the same installation.

Each cell shows median / nearest-rank p95 in milliseconds. The harness checked equivalent output, discarded two warm-up rounds, and shuffled execution order each round. The two Fastsh columns use built-in rg across all three single-file search comparisons. PowerShell uses a different search command in each. The tree search counts files containing a fixed pattern, using rg and wc on Fastsh and rg and Count on PowerShell.

Warm trials include a line-oriented PowerShell script loop or a local Fastsh MCP request and response over stdio. Fresh trials launch a process per command with filesystem caches warm. The fresh p95 is the slowest of 15 samples. Timings exclude agent inference and UI latency.

## Warm processes (60 trials each)

| Operation | PowerShell | Fork | Upstream |
|---|---:|---:|---:|
| Return one word | 0.16 / 0.23 | 0.57 / 0.71 | 0.55 / 0.71 |
| First 30 lines | 0.63 / 1.17 | 1.08 / 1.34 | 1.12 / 1.54 |
| Last 30 lines | 0.72 / 1.40 | 1.08 / 1.45 | 1.12 / 1.62 |
| SHA-256 of Cargo.lock | 0.65 / 0.89 | 0.96 / 1.36 | 1.00 / 1.24 |
| Git rev-parse HEAD | 57.37 / 61.79 | 70.81 / 75.02 | 70.77 / 78.35 |
| Count matching lines vs Select-String | 1.98 / 4.47 | 5.65 / 7.37 | 5.37 / 6.74 |
| Count matching lines vs direct rg.exe | 95.23 / 103.53 | 5.66 / 8.90 | 5.60 / 7.49 |
| Count matching lines vs PATH rg | 152.68 / 161.06 | 5.68 / 7.47 | 5.58 / 7.74 |
| Count matching files vs PATH rg | 159.00 / 167.91 | 2.64 / 4.17 | 2.56 / 2.99 |

## Fresh processes (15 trials each)

| Operation | PowerShell | Fork | Upstream |
|---|---:|---:|---:|
| Return one word | 310.17 / 333.85 | 25.31 / 29.07 | 25.71 / 30.18 |
| First 30 lines | 364.50 / 389.40 | 26.18 / 33.13 | 26.23 / 30.60 |
| Last 30 lines | 367.84 / 400.33 | 26.40 / 38.56 | 26.07 / 29.20 |
| SHA-256 of Cargo.lock | 380.00 / 421.23 | 26.46 / 32.06 | 26.69 / 33.29 |
| Git rev-parse HEAD | 365.90 / 390.84 | 100.19 / 108.03 | 104.79 / 118.42 |
| Count matching lines vs Select-String | 388.47 / 437.28 | 31.57 / 35.39 | 31.38 / 34.40 |
| Count matching lines vs direct rg.exe | 394.48 / 426.91 | 32.75 / 49.16 | 31.97 / 37.08 |
| Count matching lines vs PATH rg | 469.46 / 583.63 | 31.04 / 37.38 | 32.61 / 39.93 |
| Count matching files vs PATH rg | 484.70 / 506.08 | 36.24 / 37.97 | 37.42 / 44.53 |

## Reproduce

Build both revisions separately with `cargo build --locked --release`. Copy the original executable to `target/upstream.exe` in the fork and run from the fork root. Pass the direct path to the real ripgrep executable.

```powershell
python scripts/bench-windows.py --baseline target/upstream.exe --rg-exe C:/path/to/rg.exe --warm 60 --fresh 15
```

Raw timings are written to `target/windows-timings.csv`.

---

## v2.1.0 (December 23, 2026) — Reconciled v2.0.3+ & Windows Git/Shim Fast Paths

Measured on the same Core i7-9700K Windows 11 host (`PowerShell 7.7.0`, `Git 2.56.0.windows.3`, `ripgrep 14.1.0`) comparing `pwsh`, the previously installed fork release (`v1.4.3`), and `v2.1.0` (upstream `a7e48b6` + PRs `#252`/`#265`/`#268` + direct `git.exe`/`rg.exe` shim unwrapping + strict `DETACHED_PROCESS` fast path + bounded persistent authoritative `git cat-file` reader pool). All outputs verified byte-equivalent.

### Official `scripts/bench-windows.py` (30 warm / 11 fresh, median / p95 ms)

| Operation | Warm `pwsh` | Warm `v1.4.3` | Warm `v2.1.0` | Fresh `pwsh` | Fresh `v1.4.3` | Fresh `v2.1.0` |
|---|---:|---:|---:|---:|---:|---:|
| Return one word | 0.17 / 0.33 | 0.48 / 0.80 | 0.57 / 0.90 | 336.9 / 452.7 | 20.18 / 24.36 | 20.29 / 30.55 |
| First 30 lines | 0.76 / 1.37 | 0.94 / 1.58 | 1.04 / 2.08 | 391.6 / 503.1 | 20.79 / 31.14 | 21.27 / 24.10 |
| Last 30 lines | 0.85 / 1.92 | 1.01 / 1.21 | 1.04 / 1.55 | 384.2 / 422.4 | 21.37 / 33.73 | 21.06 / 49.13 |
| SHA-256 of Cargo.lock | 0.73 / 1.49 | 0.90 / 1.83 | 0.98 / 1.79 | 419.2 / 451.8 | 20.02 / 25.07 | 22.24 / 30.81 |
| **Git rev-parse HEAD** | 61.68 / 67.92 | 76.16 / 85.64 | **6.88 / 8.43** | 426.0 / 1354.7 | 103.59 / 119.63 | **92.69 / 103.41** |
| Count matching lines vs PATH rg | 179.58 / 193.14 | 5.54 / 7.59 | 5.71 / 8.06 | 526.4 / 577.2 | 25.29 / 33.03 | 28.29 / 45.44 |
| Count matching lines vs direct rg.exe | 128.27 / 139.48 | 5.48 / 7.33 | 5.74 / 7.28 | 466.6 / 751.7 | 27.19 / 37.15 | 26.96 / 31.02 |
| Count matching files vs PATH rg | 190.47 / 202.46 | 2.74 / 4.58 | 3.18 / 4.73 | 553.9 / 625.4 | 32.57 / 62.39 | 38.14 / 42.98 |

### Git & External Tool Ablation (Warm MCP, 25 trials, median / p95 ms)

| Command | `v1.4.3` | `v2.1.0` (`FASTSH_NO_GIT_POOL=1`) | `v2.1.0` (Full) | Speedup |
|---|---:|---:|---:|---:|
| `git rev-parse HEAD` | 74.59 / 89.31 | 46.09 / 50.74 | **6.50 / 8.86** | **11.47×** |
| `git rev-parse --verify HEAD` | 72.53 / 80.32 | 45.39 / 49.40 | **6.71 / 8.01** | **10.81×** |
| `git show HEAD:Cargo.toml` | 76.38 / 86.43 | 48.81 / 61.89 | **6.48 / 8.27** | **11.79×** |
| `git cat-file -t HEAD` | 74.55 / 83.30 | 49.33 / 56.04 | **6.24 / 7.22** | **11.94×** |
| `git status --short --branch` | 81.73 / 89.72 | 53.61 / 59.55 | **51.28 / 55.82** | **1.59×** |
| `git log -n 5 --oneline` | 75.24 / 85.83 | 48.73 / 59.42 | **48.25 / 55.19** | **1.56×** |
| `git diff --stat` | 78.58 / 94.71 | 53.12 / 58.16 | **53.27 / 61.48** | **1.48×** |
| External `rg.exe --version` | 75.04 / 89.54 | 15.07 / 16.44 | **14.82 / 16.16** | **5.06×** |
| 40-op mixed replay (sequential MCP) | 2,158.7 ms | 1,400.9 ms | **742.3 ms** | **2.91×** |
| 40-op mixed replay (`run_batch` 4×10) | 882.4 ms | 532.4 ms | **280.6 ms** | **3.14×** |
