# Contributing to `fastsh`

Requires Windows 10/11 (`x86_64-pc-windows-msvc`) and stable Rust (`rustup`, `cargo`, `clippy`). No external C compiler or OpenSSL is needed (`+crt-static`, SChannel TLS).

## Development Loop

```powershell
cargo test --locked
cargo clippy --all-targets -- -D warnings
cargo build --release --locked
.\target\release\fastsh.exe doctor
```

## Testing another executable

Set `FASTSH_PARITY_EXE` to run the same Bash fixtures through a candidate's `run --json` interface. An unset variable runs the in-process tests. Each script gets a fresh directory and must match stdout and exit code exactly.

```powershell
$env:FASTSH_PARITY_EXE = (Resolve-Path target/release/fastsh.exe).Path
try { cargo test --locked shell::parity_tests } finally { Remove-Item Env:FASTSH_PARITY_EXE }
```

For a quick offline comparison, run `python scripts/compare-builtins.py --baseline target/base.exe --exe target/release/fastsh.exe`. This checks one example per registered name, including shell controls. Network commands use their help screens. The comparison covers stdout, stderr and both exit codes. It does not establish how a command was dispatched internally.

## Guidelines

1. **Preserve the 3-tool MCP schema:** `fastsh mcp` exposes strictly `run`, `run_batch`, and `session` with `0` `anyOf` and `0` `oneOf` fields (`mcp_schema_has_zero_anyof_and_keeps_three_tools` must pass). Add new utilities as built-ins, not new MCP tools.
2. **Preserve `--root` & SSRF safety:** Route built-in file operations through `ctx.resolve_path`, call `workspace_cache::global().invalidate_file_mutation` on writes/deletes, and preserve `validate_url_ssrf`.
3. **Keep dependencies minimal:** Avoid adding crates when pure Rust or `windows-sys` suffices, and avoid non-standard native build toolchains.
4. **Test edge cases:** Cover UTF-8 boundaries, Windows path normalization (`/c/...`, `\\?\`, spaces), `--root` symlink/junction escapes, and strict byte caps without personal paths or secrets.

Before opening a PR, confirm `cargo test --locked`, `cargo clippy --all-targets -- -D warnings`, `cargo build --release --locked`, and doc updates (`README.md`, `AGENTS.md`, `llms.txt`) are clean.
