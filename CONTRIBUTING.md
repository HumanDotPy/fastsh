# Contributing to `fastsh`

Requires Windows 10/11 (`x86_64`), [Blood `v0.0.26`](https://github.com/anomalyco/blood), LLVM (`clang`, `lld-link`, `llvm-rc`), MSVC Build Tools / Windows SDK, and PowerShell 7.2+. No Rust or Cargo toolchain is used.

## Development Loop

```powershell
Push-Location blood_accel
blood pkg fetch
blood check
blood test
blood lint app index_util.blood status_fast.blood diff_fast.blood rev_fast.blood json_fast.blood win_dirscan.blood lib_tests.blood wc.blood wc_tests.blood
Pop-Location

pwsh -NoProfile -File scripts/build-blood.ps1
$exe = (Resolve-Path target/blood/fastsh.exe).Path
& $exe doctor
pwsh -NoProfile -File scripts/verify-release.ps1 -ExePath $exe -ExpectedArch amd64 -ExpectBlood
```

## Full Test & Parity Suite

```powershell
$exe = (Resolve-Path target/blood/fastsh.exe).Path
pwsh -NoProfile -File scripts/test-git-profile.ps1 -ExePath $exe
python scripts/test-native-dispatch.py $exe
python scripts/test-web-cache.py $exe
python scripts/test-blood.py $exe
python scripts/test-blood-ui.py $exe
python scripts/test-blood-metrics.py $exe
python scripts/parity-blood.py $exe
$env:FASTSH_NATIVE_ONLY = '1'; python scripts/compare-builtins.py --exe $exe
pwsh -NoProfile -File scripts/test-update-fork.ps1 -ExePath $exe
```

## Guidelines

1. **Preserve the 3-tool MCP schema:** `fastsh mcp` exposes strictly `run`, `run_batch`, and `session` with `0` `anyOf` and `0` `oneOf` fields. Add new utilities as built-ins, not new MCP tools.
2. **Preserve `--root` & SSRF safety:** Route built-in file operations through `file_allowed`/`stage_allowed`, call `Workspace.reset()` on writes/deletes, and preserve SSRF IP pinning in `blood_accel/app/http.blood`.
3. **Keep Blood code clean and minimal:** Avoid adding unnecessary external dependencies or dynamic CRT imports (`+crt-static` is enforced by `verify-release.ps1`).
4. **Test edge cases:** Cover UTF-8 boundaries, Windows paths, `--root` symlink/junction escapes, Git config precedence, and strict byte caps without personal paths or secrets.
