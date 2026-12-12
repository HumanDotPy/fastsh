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
