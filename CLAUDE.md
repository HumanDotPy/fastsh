# CLAUDE.md

Guidance for **Claude Code** and **Claude Desktop** when using `fastsh` or editing this pure-Blood repo.

- **Batch parallel checks into one `run_batch` call** (`cwd` + `cmds`, default `8,800 B` cap, or `jobs` DAG via `$OUT_<id>` / `$FILE_<id>`).
- **Use zero-spawn built-ins instead of `python -c`:** `rg --counts`, `rg -N -I`, `fd -H --no-ignore -t f`, `outline`, `slice file:A-B`, `awk`, `jq`, `sed`, `diff`, `compact`.
- **Read web docs in 2 steps:** `fetch <url>` for the structural map (1-hour cache), then `--query`, `--section`, `--find`, or `--lines A-B` (< 10 ms; `--fresh` bypasses cache).
- **Use `session`** (`start` / `read` / `write` / `kill`) for background servers and watchers.

For module architecture, invariants, and security boundaries, see [`AGENTS.md`](AGENTS.md). Verify changes locally with Blood `v0.0.26`:

```powershell
Push-Location blood_accel
blood check
blood test
blood lint app index_util.blood status_fast.blood diff_fast.blood rev_fast.blood json_fast.blood win_dirscan.blood lib_tests.blood wc.blood wc_tests.blood
Pop-Location
pwsh -NoProfile -File scripts/build-blood.ps1
pwsh -NoProfile -File scripts/verify-release.ps1 -ExePath target/blood/fastsh.exe -ExpectedArch amd64 -ExpectBlood
```
